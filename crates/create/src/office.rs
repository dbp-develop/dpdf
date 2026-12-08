//! Create a PDF from an Office document.
//!
//! Layout-preserving conversion uses a LibreOffice/`soffice` sidecar when it is on `PATH`
//! (AGPL runs only as an external process). When it is not, `.docx` falls back to a built-in
//! OOXML reader that keeps paragraphs, basic tables and embedded images in reading order.

use crate::zip_read::{Entry, read_zip};
use crate::{CreateError, LETTER, add_image, add_page, embed, set_title};
use pdfcraft_cos::{Dict, Document, Object};
use pdfcraft_fonts::{literal, wrap};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Extensions Create accepts as Office input (converted via LibreOffice when available;
/// `.docx` also has a built-in fallback).
pub const OFFICE_EXTENSIONS: &[&str] = &["docx", "doc", "odt", "xlsx", "xls", "ods", "pptx", "ppt", "odp"];

/// Whether `name` looks like an Office document Create can try to convert.
pub fn is_office_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    OFFICE_EXTENSIONS.iter().any(|e| lower.ends_with(&format!(".{e}")))
}

/// Convert Office bytes named `name` into a PDF document.
pub fn from_office(name: &str, bytes: &[u8]) -> Result<Document, CreateError> {
    if bytes.is_empty() {
        return Err(CreateError::Invalid(format!("{name}: the file is empty")));
    }
    // Prefer LibreOffice when present: it keeps layout for Word, Excel and PowerPoint.
    if let Some(pdf) = libreoffice_pdf(name, bytes)? {
        return Document::open(std::sync::Arc::new(pdf))
            .map_err(|e| CreateError::Invalid(format!("{name}: LibreOffice wrote a PDF that could not be opened ({e})")));
    }
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".docx") {
        return from_docx(name, bytes);
    }
    Err(CreateError::Invalid(format!("{name}: install LibreOffice (soffice on PATH) to convert this Office file, or use a .docx")))
}

/// PDF bytes from LibreOffice, or `Ok(None)` when the sidecar is not installed.
fn libreoffice_pdf(name: &str, bytes: &[u8]) -> Result<Option<Vec<u8>>, CreateError> {
    let Some(cmd) = find_libreoffice() else {
        return Ok(None);
    };
    let ext = name.rsplit('.').next().unwrap_or("bin").to_ascii_lowercase();
    let ext = if OFFICE_EXTENSIONS.contains(&ext.as_str()) { ext } else { "docx".into() };
    let dir = unique_temp_dir("office")?;
    let input = dir.join(format!("in.{ext}"));
    std::fs::write(&input, bytes).map_err(|e| CreateError::Invalid(format!("{name}: could not stage the file ({e})")))?;
    let status = std::process::Command::new(&cmd)
        .args(["--headless", "--norestore", "--convert-to", "pdf", "--outdir"])
        .arg(&dir)
        .arg(&input)
        .status()
        .map_err(|e| CreateError::Invalid(format!("{name}: could not start LibreOffice ({e})")))?;
    if !status.success() {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(CreateError::Invalid(format!("{name}: LibreOffice could not convert this file")));
    }
    let pdf_path = dir.join("in.pdf");
    let pdf = match std::fs::read(&pdf_path) {
        Ok(p) => p,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(CreateError::Invalid(format!("{name}: LibreOffice did not write a PDF ({e})")));
        }
    };
    let _ = std::fs::remove_dir_all(&dir);
    if !pdf.windows(5).any(|w| w == b"%PDF-") {
        return Err(CreateError::Invalid(format!("{name}: LibreOffice wrote something that is not a PDF")));
    }
    Ok(Some(pdf))
}

fn find_libreoffice() -> Option<PathBuf> {
    for name in ["soffice", "libreoffice"] {
        if let Ok(path) = which(name) {
            return Some(path);
        }
    }
    None
}

/// Resolve `program` on `PATH` without spawning it (presence only).
fn which(program: &str) -> Result<PathBuf, ()> {
    let path = std::env::var_os("PATH").ok_or(())?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(program);
        if candidate.is_file() {
            return Ok(candidate);
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{program}.exe"));
            if exe.is_file() {
                return Ok(exe);
            }
        }
    }
    Err(())
}

fn unique_temp_dir(tag: &str) -> Result<PathBuf, CreateError> {
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("pdfcraft-{tag}-{}-{n}-{}", std::process::id(), secs));
    std::fs::create_dir_all(&dir).map_err(|e| CreateError::Invalid(format!("could not create a temporary directory ({e})")))?;
    Ok(dir)
}

// ── built-in .docx → PDF ─────────────────────────────────────────────────────

#[derive(Clone, Debug)]
enum Flow {
    Para { text: String, size: f64, bold: bool },
    Table(Vec<Vec<String>>),
    Image(Vec<u8>),
}

/// Built-in Word Open XML → PDF: paragraphs, Heading 1/2, basic tables and PNG/JPEG images.
fn from_docx(name: &str, bytes: &[u8]) -> Result<Document, CreateError> {
    let entries = read_zip(bytes);
    if entries.is_empty() {
        return Err(CreateError::Invalid(format!("{name}: not a valid Word (.docx) package")));
    }
    let doc_xml = entries
        .iter()
        .find(|e| e.name == "word/document.xml" || e.name.ends_with("/word/document.xml"))
        .ok_or_else(|| CreateError::Invalid(format!("{name}: the Word package has no document.xml")))?;
    let rels = entries
        .iter()
        .find(|e| e.name == "word/_rels/document.xml.rels" || e.name.ends_with("/word/_rels/document.xml.rels"))
        .map(|e| parse_rels(&e.data))
        .unwrap_or_default();
    let media: BTreeMap<String, &Entry> = entries
        .iter()
        .filter(|e| e.name.contains("word/media/"))
        .map(|e| (e.name.rsplit('/').next().unwrap_or(e.name.as_str()).to_string(), e))
        .collect();
    let flow = parse_document_xml(&doc_xml.data, &rels, &media);
    if flow.is_empty() {
        return Err(CreateError::Invalid(format!("{name}: the Word document has no readable content")));
    }
    layout_flow(name, &flow)
}

fn parse_rels(bytes: &[u8]) -> BTreeMap<String, String> {
    let text = String::from_utf8_lossy(bytes);
    let mut map = BTreeMap::new();
    for chunk in text.split("<Relationship ") {
        let id = attr(chunk, "Id").unwrap_or_default();
        let target = attr(chunk, "Target").unwrap_or_default();
        if !id.is_empty() && !target.is_empty() {
            let file = target.rsplit('/').next().unwrap_or(target.as_str()).to_string();
            map.insert(id, file);
        }
    }
    map
}

fn attr(chunk: &str, name: &str) -> Option<String> {
    let key = format!("{name}=\"");
    let start = chunk.find(&key)? + key.len();
    let rest = chunk.get(start..)?;
    let end = rest.find('"')?;
    Some(rest.get(..end)?.to_string())
}

/// Offset of the next `<w:p` or `<w:tbl` element start in `rest`, ignoring longer names such as
/// `<w:pPr` / `<w:pStyle` / `<w:tblPr`. Returns `(offset, is_table)`.
fn next_block(rest: &str) -> Option<(usize, bool)> {
    let mut p_at = None;
    let mut search = rest;
    let mut base = 0usize;
    while let Some(at) = search.find("<w:p") {
        let abs = base + at;
        let after = rest.get(abs + 4..).unwrap_or_default();
        // A real paragraph: `<w:p>`, `<w:p …` or `<w:p/`.
        if after.starts_with('>') || after.starts_with(|c: char| c.is_whitespace()) || after.starts_with('/') {
            p_at = Some(abs);
            break;
        }
        base = base.saturating_add(at.saturating_add(4));
        search = rest.get(base..).unwrap_or_default();
    }
    let mut t_at = None;
    if let Some(t) = rest.find("<w:tbl") {
        let after = rest.get(t + 6..).unwrap_or_default();
        if after.starts_with('>') || after.starts_with(|c: char| c.is_whitespace()) || after.starts_with('/') {
            t_at = Some(t);
        }
    }
    match (p_at, t_at) {
        (Some(p), Some(t)) if p < t => Some((p, false)),
        (Some(p), None) => Some((p, false)),
        (_, Some(t)) => Some((t, true)),
        (None, None) => None,
    }
}

fn parse_document_xml(bytes: &[u8], rels: &BTreeMap<String, String>, media: &BTreeMap<String, &Entry>) -> Vec<Flow> {
    let xml = String::from_utf8_lossy(bytes);
    let mut flow = Vec::new();
    let mut i = 0usize;
    while i < xml.len() && flow.len() < 20_000 {
        let rest = xml.get(i..).unwrap_or_default();
        let Some((at, is_table)) = next_block(rest) else { break };
        if is_table {
            if let Some((table, end)) = take_table(&xml, i + at) {
                flow.push(Flow::Table(table));
                i = end;
            } else {
                i = i.saturating_add(at).saturating_add(6);
            }
        } else if let Some((item, end)) = take_paragraph(&xml, i + at, rels, media) {
            flow.push(item);
            i = end;
        } else {
            i = i.saturating_add(at).saturating_add(4);
        }
    }
    flow.into_iter()
        .filter(|f| match f {
            Flow::Para { text, .. } => !text.trim().is_empty(),
            Flow::Table(rows) => rows.iter().any(|r| r.iter().any(|c| !c.trim().is_empty())),
            Flow::Image(b) => !b.is_empty(),
        })
        .collect()
}

fn take_paragraph(xml: &str, start: usize, rels: &BTreeMap<String, String>, media: &BTreeMap<String, &Entry>) -> Option<(Flow, usize)> {
    let end_tag = "</w:p>";
    let end = xml.get(start..)?.find(end_tag).map(|o| start + o + end_tag.len())?;
    let chunk = xml.get(start..end)?;
    if let Some(embed_at) = chunk.find("r:embed=\"") {
        let id = attr(chunk.get(embed_at..).unwrap_or_default(), "r:embed")?;
        if let Some(file) = rels.get(&id) {
            let entry = media.get(file.as_str()).copied().or_else(|| media.values().copied().find(|e| e.name.ends_with(file.as_str())));
            if let Some(entry) = entry {
                return Some((Flow::Image(entry.data.clone()), end));
            }
        }
    }
    let heading = if chunk.contains("w:val=\"Heading1\"") || chunk.contains("w:val=\"Title\"") {
        1u8
    } else if chunk.contains("w:val=\"Heading2\"") || chunk.contains("w:val=\"Subtitle\"") {
        2
    } else {
        0
    };
    let bold = chunk.contains("<w:b/>") || chunk.contains("<w:b ") || heading > 0;
    let size = run_size(chunk).unwrap_or(match heading {
        1 => 24.0,
        2 => 14.0,
        _ => 11.0,
    });
    let text = paragraph_text(chunk);
    Some((Flow::Para { text, size, bold }, end))
}

fn run_size(chunk: &str) -> Option<f64> {
    let key = "w:sz w:val=\"";
    let start = chunk.find(key)? + key.len();
    let rest = chunk.get(start..)?;
    let end = rest.find('"')?;
    let half: f64 = rest.get(..end)?.parse().ok()?;
    Some((half / 2.0).clamp(4.0, 72.0))
}

fn is_tag_end(after_name: &str) -> bool {
    after_name.starts_with('>') || after_name.starts_with(|c: char| c.is_whitespace()) || after_name.starts_with('/')
}

fn paragraph_text(chunk: &str) -> String {
    let mut out = String::new();
    let mut rest = chunk;
    while let Some(at) = rest.find("<w:t") {
        let after = rest.get(at + 4..).unwrap_or_default();
        // `<w:t` is also the prefix of `<w:tc` / `<w:tr` / `<w:tbl`; require a real text tag.
        if !is_tag_end(after) {
            rest = after;
            continue;
        }
        let tagged = rest.get(at..).unwrap_or_default();
        let Some(gt) = tagged.find('>') else { break };
        let body = tagged.get(gt + 1..).unwrap_or_default();
        let Some(end) = body.find("</w:t>") else { break };
        let text = body.get(..end).unwrap_or_default();
        out.push_str(&xml_decode(text));
        rest = body.get(end + 6..).unwrap_or_default();
    }
    out.replace('\n', " ")
}

fn xml_decode(s: &str) -> String {
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&").replace("&quot;", "\"").replace("&apos;", "'")
}

fn take_table(xml: &str, start: usize) -> Option<(Vec<Vec<String>>, usize)> {
    let end_tag = "</w:tbl>";
    let end = xml.get(start..)?.find(end_tag).map(|o| start + o + end_tag.len())?;
    let chunk = xml.get(start..end)?;
    let mut rows = Vec::new();
    let mut rest = chunk;
    while let Some(tr) = rest.find("<w:tr") {
        let after = rest.get(tr..)?;
        let tr_end = after.find("</w:tr>")? + "</w:tr>".len();
        let row_xml = after.get(..tr_end)?;
        let mut cells = Vec::new();
        let mut cell_base = row_xml;
        while let Some(tc) = cell_base.find("<w:tc") {
            let after_name = cell_base.get(tc + 5..).unwrap_or_default();
            if !is_tag_end(after_name) {
                cell_base = after_name;
                continue;
            }
            let after_tc = cell_base.get(tc..)?;
            let tc_end = after_tc.find("</w:tc>")? + "</w:tc>".len();
            let cell_xml = after_tc.get(..tc_end)?;
            cells.push(paragraph_text(cell_xml));
            cell_base = after_tc.get(tc_end..).unwrap_or_default();
            if cells.len() >= 63 {
                break;
            }
        }
        if !cells.is_empty() {
            rows.push(cells);
        }
        rest = after.get(tr_end..).unwrap_or_default();
        if rows.len() >= 500 {
            break;
        }
    }
    Some((rows, end))
}

struct PageBuilder {
    content: Vec<u8>,
    xobject: Dict,
    y: f64,
    pages: Vec<(Vec<u8>, Dict)>,
    fr: pdfcraft_cos::ObjRef,
    fbold: pdfcraft_cos::ObjRef,
    h: f64,
    margin: f64,
}

impl PageBuilder {
    fn flush(&mut self) {
        if self.content.is_empty() && self.xobject.is_empty() {
            return;
        }
        let mut fonts = Dict::new();
        fonts.set(b"F1".to_vec(), Object::Ref(self.fr));
        fonts.set(b"F2".to_vec(), Object::Ref(self.fbold));
        let mut res = Dict::new();
        res.set(b"Font".to_vec(), Object::Dict(fonts));
        if !self.xobject.is_empty() {
            res.set(b"XObject".to_vec(), Object::Dict(std::mem::take(&mut self.xobject)));
        }
        self.pages.push((std::mem::take(&mut self.content), res));
        self.y = self.h - self.margin;
    }

    fn ensure(&mut self, need: f64) {
        if self.y - need < self.margin {
            self.flush();
        }
    }
}

fn layout_flow(name: &str, flow: &[Flow]) -> Result<Document, CreateError> {
    let (w, h) = LETTER;
    let margin = 72.0;
    let width = (w - 2.0 * margin).max(36.0);
    let mut doc = Document::new_empty();
    let mut font = Dict::new();
    font.set(b"Type".to_vec(), Object::name("Font"));
    font.set(b"Subtype".to_vec(), Object::name("Type1"));
    font.set(b"BaseFont".to_vec(), Object::name("Helvetica"));
    font.set(b"Encoding".to_vec(), Object::name("WinAnsiEncoding"));
    let fr = doc.add(font);
    let mut bold_font = Dict::new();
    bold_font.set(b"Type".to_vec(), Object::name("Font"));
    bold_font.set(b"Subtype".to_vec(), Object::name("Type1"));
    bold_font.set(b"BaseFont".to_vec(), Object::name("Helvetica-Bold"));
    bold_font.set(b"Encoding".to_vec(), Object::name("WinAnsiEncoding"));
    let fbold = doc.add(bold_font);

    let mut pb = PageBuilder { content: Vec::new(), xobject: Dict::new(), y: h - margin, pages: Vec::new(), fr, fbold, h, margin };
    let mut image_n = 0usize;
    let mut profiles = Vec::new();

    for item in flow {
        match item {
            Flow::Para { text, size, bold } => {
                let size = if size.is_finite() { size.clamp(4.0, 72.0) } else { 11.0 };
                let line_h = size * 1.25;
                let drawn = escape_undrawable(text);
                let lines = wrap(&drawn, size, width);
                let need = line_h * lines.len().max(1) as f64;
                pb.ensure(need);
                let font_name = if *bold { "F2" } else { "F1" };
                let _ = writeln!(&mut pb.content, "BT /{font_name} {size} Tf {line_h:.3} TL {margin} {:.3} Td", pb.y - size);
                for (i, line) in lines.iter().enumerate() {
                    if i > 0 {
                        pb.content.extend_from_slice(b"T*\n");
                    }
                    pb.content.extend(literal(&pdfcraft_fonts::win_ansi(line)));
                    pb.content.extend_from_slice(b" Tj\n");
                }
                pb.content.extend_from_slice(b"ET\n");
                pb.y -= need + size * 0.35;
            }
            Flow::Table(rows) => {
                let cols = rows.iter().map(|r| r.len()).max().unwrap_or(0).clamp(1, 63);
                let size = 10.0;
                let line_h = size * 1.3;
                let col_w = width / cols as f64;
                for row in rows {
                    pb.ensure(line_h);
                    let _ = writeln!(&mut pb.content, "BT /F1 {size} Tf {margin} {:.3} Td", pb.y - size);
                    for (ci, cell) in row.iter().take(cols).enumerate() {
                        let cell = escape_undrawable(cell);
                        let clipped = wrap(&cell, size, col_w - 4.0).into_iter().next().unwrap_or_default();
                        if ci > 0 {
                            let _ = writeln!(&mut pb.content, "{col_w:.3} 0 Td");
                        }
                        pb.content.extend(literal(&pdfcraft_fonts::win_ansi(&clipped)));
                        pb.content.extend_from_slice(b" Tj\n");
                    }
                    pb.content.extend_from_slice(b"ET\n");
                    pb.y -= line_h;
                }
                pb.y -= 8.0;
            }
            Flow::Image(img_bytes) => {
                image_n = image_n.saturating_add(1);
                if image_n > 100 {
                    continue;
                }
                let img_name = format!("img{image_n}");
                let Ok(embedded) = embed(&img_name, img_bytes) else {
                    continue;
                };
                for img in embedded {
                    let (mut iw, mut ih) = (img.px.0 as f64 * 72.0 / img.dpi.0, img.px.1 as f64 * 72.0 / img.dpi.1);
                    let scale = (width / iw.max(1.0)).min(1.0).min((h - 2.0 * margin) / ih.max(1.0));
                    iw *= scale;
                    ih *= scale;
                    pb.ensure(ih + 8.0);
                    let xr = add_image(&mut doc, img, &mut profiles);
                    let xname = format!("Im{image_n}");
                    pb.xobject.set(xname.as_bytes().to_vec(), Object::Ref(xr));
                    let _ = writeln!(&mut pb.content, "q {iw:.3} 0 0 {ih:.3} {margin:.3} {:.3} cm /{xname} Do Q", pb.y - ih);
                    pb.y -= ih + 8.0;
                }
            }
        }
    }
    pb.flush();
    if pb.pages.is_empty() {
        add_page(&mut doc, w, h, Dict::new(), None)?;
    } else {
        for (c, res) in pb.pages {
            add_page(&mut doc, w, h, res, Some(c))?;
        }
    }
    let title = name.rsplit_once('.').map_or(name, |(s, _)| s);
    set_title(&mut doc, title);
    Ok(doc)
}

fn escape_undrawable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '\n' | '\r' | '\t') || pdfcraft_fonts::first_undrawable(c.encode_utf8(&mut [0; 4])).is_none() {
            if c == '\t' {
                out.push_str("    ");
            } else if c != '\r' {
                out.push(c);
            }
        } else {
            out.push_str(&format!("[U+{:04X}]", u32::from(c)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdfcraft_cos::{Object, SaveOptions, write_full};
    use std::sync::Arc;

    fn crc32(data: &[u8]) -> u32 {
        let mut c = 0xFFFF_FFFFu32;
        for b in data {
            c ^= u32::from(*b);
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
        }
        c ^ 0xFFFF_FFFF
    }

    fn store_entry(out: &mut Vec<u8>, central: &mut Vec<u8>, name: &str, data: &[u8]) {
        let crc = crc32(data);
        let offset = out.len() as u32;
        out.extend(0x0403_4b50u32.to_le_bytes());
        out.extend(20u16.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend([0, 0, 0x21, 0]);
        out.extend(crc.to_le_bytes());
        out.extend((data.len() as u32).to_le_bytes());
        out.extend((data.len() as u32).to_le_bytes());
        out.extend((name.len() as u16).to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(name.as_bytes());
        out.extend(data);
        central.extend(0x0201_4b50u32.to_le_bytes());
        central.extend(20u16.to_le_bytes());
        central.extend(20u16.to_le_bytes());
        central.extend(0u16.to_le_bytes());
        central.extend(0u16.to_le_bytes());
        central.extend([0, 0, 0x21, 0]);
        central.extend(crc.to_le_bytes());
        central.extend((data.len() as u32).to_le_bytes());
        central.extend((data.len() as u32).to_le_bytes());
        central.extend((name.len() as u16).to_le_bytes());
        central.extend(0u16.to_le_bytes());
        central.extend(0u16.to_le_bytes());
        central.extend(0u16.to_le_bytes());
        central.extend(0u16.to_le_bytes());
        central.extend(0u32.to_le_bytes());
        central.extend(offset.to_le_bytes());
        central.extend(name.as_bytes());
    }

    fn docx_package(document_xml: &str) -> Vec<u8> {
        let content_types = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
<Default Extension="xml" ContentType="application/xml"/>
<Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
</Types>"#;
        let rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
</Relationships>"#;
        let mut out = Vec::new();
        let mut central = Vec::new();
        store_entry(&mut out, &mut central, "[Content_Types].xml", content_types.as_bytes());
        store_entry(&mut out, &mut central, "_rels/.rels", rels.as_bytes());
        store_entry(&mut out, &mut central, "word/document.xml", document_xml.as_bytes());
        let start = out.len() as u32;
        let size = central.len() as u32;
        let count = 3u16;
        out.append(&mut central);
        out.extend(0x0605_4b50u32.to_le_bytes());
        out.extend([0u8; 4]);
        out.extend(count.to_le_bytes());
        out.extend(count.to_le_bytes());
        out.extend(size.to_le_bytes());
        out.extend(start.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out
    }

    #[test]
    fn docx_with_paragraphs_and_a_table_becomes_a_pdf() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
<w:body>
<w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:rPr><w:b/><w:sz w:val="48"/></w:rPr><w:t>Invoice</w:t></w:r></w:p>
<w:p><w:r><w:t>Hello from Word &amp; friends</w:t></w:r></w:p>
<w:tbl>
<w:tr><w:tc><w:p><w:r><w:t>Item</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Qty</w:t></w:r></w:p></w:tc></w:tr>
<w:tr><w:tc><w:p><w:r><w:t>Widgets</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>3</w:t></w:r></w:p></w:tc></w:tr>
</w:tbl>
<w:sectPr/>
</w:body></w:document>"#;
        let bytes = docx_package(xml);
        let flow = parse_document_xml(xml.as_bytes(), &BTreeMap::new(), &BTreeMap::new());
        assert!(matches!(&flow[0], Flow::Para { text, bold: true, .. } if text == "Invoice"));
        assert!(matches!(&flow[1], Flow::Para { text, .. } if text == "Hello from Word & friends"));
        assert!(matches!(&flow[2], Flow::Table(rows) if rows[1][0] == "Widgets"));
        let doc = from_docx("invoice.docx", &bytes).expect("converts");
        let pdf = write_full(&doc, &SaveOptions::default()).unwrap();
        assert!(pdf.windows(5).any(|w| w == b"%PDF-"));
        let reopened = Document::open(Arc::new(pdf)).unwrap();
        let pages = reopened.root().and_then(|r| reopened.get(r).as_dict()?.reference(b"Pages")).unwrap();
        let count = reopened.get(pages).as_dict().and_then(|d| d.get(b"Count")?.as_int()).unwrap();
        assert!(count >= 1, "at least one page");
        // Inflate the first content stream and check the drawn strings.
        let kids = reopened.get(pages).as_dict().and_then(|d| d.get(b"Kids")?.as_array().cloned()).unwrap();
        let page_obj = reopened.resolve(kids.first().unwrap());
        let page = page_obj.as_dict().unwrap();
        let Object::Stream(stream) = &*reopened.resolve(page.get(b"Contents").unwrap()) else {
            panic!("expected a content stream");
        };
        let text = String::from_utf8_lossy(&stream.decoded().unwrap()).into_owned();
        assert!(text.contains("(Invoice)"), "{text}");
        assert!(text.contains("(Hello from Word"), "{text}");
        assert!(text.contains("(Widgets)"), "{text}");
    }

    #[test]
    fn broken_docx_is_refused_clearly() {
        let err = from_docx("report.docx", b"PK\x03\x04").unwrap_err();
        assert!(matches!(err, CreateError::Invalid(ref m) if m.contains("not a valid Word")), "{err}");
    }

    #[test]
    fn office_name_detection() {
        assert!(is_office_name("a.DOCX"));
        assert!(is_office_name("sheet.xlsx"));
        assert!(is_office_name("deck.pptx"));
        assert!(!is_office_name("a.pdf"));
        assert!(!is_office_name("notes.txt"));
    }
}
