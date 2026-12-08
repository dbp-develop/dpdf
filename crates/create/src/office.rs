//! Create a PDF from an Office document.
//!
//! Layout-preserving conversion uses a LibreOffice/`soffice` sidecar when it is on `PATH`
//! (AGPL runs only as an external process). The sidecar is confined: private exclusive temp
//! dir (mode `0700` on Unix), isolated `UserInstallation` profile, macros disabled via
//! registry, process timeout, and ZIP-based packages scrubbed of external `file://` / OLE /
//! linked-image relationships before conversion. Legacy binary `.doc`/`.xls`/`.ppt` are not
//! sent to LibreOffice (OLE cannot be scrubbed safely without an OS jail). When a safe
//! sidecar cannot be used, `.docx` falls back to a built-in OOXML reader that keeps
//! paragraphs, basic tables and embedded images in reading order.

use crate::zip_read::{Entry, read_zip};
use crate::{CreateError, LETTER, add_image, add_page, embed, set_title};
use pdfcraft_cos::{Dict, Document, Object};
use pdfcraft_fonts::{literal, wrap};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
#[cfg(not(unix))]
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Extensions Create accepts as Office input (converted via LibreOffice when available;
/// `.docx` also has a built-in fallback).
pub const OFFICE_EXTENSIONS: &[&str] = &["docx", "doc", "odt", "xlsx", "xls", "ods", "pptx", "ppt", "odp"];

/// ZIP-based Office packages we can scrub before handing to LibreOffice.
const SCRUBBABLE_EXTENSIONS: &[&str] = &["docx", "xlsx", "pptx", "odt", "ods", "odp"];

/// How long a LibreOffice child may run before it is killed.
const LIBREOFFICE_TIMEOUT: Duration = Duration::from_secs(60);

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
    let lower = name.to_ascii_lowercase();
    // Prefer a confined LibreOffice sidecar when it can be configured safely.
    match libreoffice_pdf(name, bytes) {
        Ok(Some(pdf)) => {
            return Document::open(std::sync::Arc::new(pdf))
                .map_err(|e| CreateError::Invalid(format!("{name}: LibreOffice wrote a PDF that could not be opened ({e})")));
        }
        Ok(None) => {}
        Err(e) => {
            // Sidecar misbehaved: prefer the built-in .docx path over failing hard.
            if !lower.ends_with(".docx") {
                return Err(e);
            }
        }
    }
    if lower.ends_with(".docx") {
        return from_docx(name, bytes);
    }
    Err(CreateError::Invalid(format!(
        "{name}: install LibreOffice (soffice on PATH) to convert scrubbed Open XML / OpenDocument files, or use a .docx"
    )))
}

/// PDF bytes from LibreOffice, or `Ok(None)` when the sidecar is absent or cannot be run safely.
fn libreoffice_pdf(name: &str, bytes: &[u8]) -> Result<Option<Vec<u8>>, CreateError> {
    let Some(cmd) = find_libreoffice() else {
        return Ok(None);
    };
    let ext = name.rsplit('.').next().unwrap_or("bin").to_ascii_lowercase();
    let ext = if OFFICE_EXTENSIONS.contains(&ext.as_str()) { ext } else { "docx".into() };
    // Legacy OLE binaries can pull arbitrary filesystem paths; refuse the sidecar without an OS jail.
    if !SCRUBBABLE_EXTENSIONS.contains(&ext.as_str()) {
        return Ok(None);
    }
    let staged = match scrub_office_package(bytes) {
        Some(clean) => clean,
        None => {
            // Unreadable as a ZIP package — do not hand opaque bytes to LibreOffice.
            return Ok(None);
        }
    };

    let dir = match PrivateTempDir::new("office") {
        Ok(d) => d,
        Err(_) => return Ok(None),
    };
    let profile = dir.path().join("profile");
    if prepare_libreoffice_profile(&profile).is_err() {
        return Ok(None);
    }
    let Ok(profile_url) = user_installation_url(&profile) else {
        return Ok(None);
    };

    let input = dir.path().join(format!("in.{ext}"));
    if std::fs::write(&input, &staged).is_err() {
        return Ok(None);
    }

    let user_install = format!("-env:UserInstallation={profile_url}");
    let mut child = match std::process::Command::new(&cmd)
        .arg(&user_install)
        .args(["--headless", "--nologo", "--nolockcheck", "--norestore", "--nodefault", "--nofirststartwizard", "--convert-to", "pdf", "--outdir"])
        .arg(dir.path())
        .arg(&input)
        .env("OOO_DISABLE_RECOVERY", "1")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return Ok(None),
    };

    let status = match wait_with_timeout(&mut child, LIBREOFFICE_TIMEOUT) {
        Ok(status) => status,
        Err(WaitErr::Timeout) => {
            return Err(CreateError::Invalid(format!("{name}: LibreOffice timed out converting this file")));
        }
        Err(WaitErr::Io(e)) => {
            return Err(CreateError::Invalid(format!("{name}: could not wait for LibreOffice ({e})")));
        }
    };
    if !status.success() {
        return Err(CreateError::Invalid(format!("{name}: LibreOffice could not convert this file")));
    }
    let pdf_path = dir.path().join("in.pdf");
    let pdf = std::fs::read(&pdf_path).map_err(|e| CreateError::Invalid(format!("{name}: LibreOffice did not write a PDF ({e})")))?;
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

/// Private staging directory: random name, exclusive create, mode `0700` on Unix.
struct PrivateTempDir(PathBuf);

impl PrivateTempDir {
    fn new(tag: &str) -> Result<Self, CreateError> {
        let parent = std::env::temp_dir();
        for _ in 0..64 {
            let suffix = random_hex_16()?;
            let path = parent.join(format!("pdfcraft-{tag}-{suffix}"));
            match create_private_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(CreateError::Invalid(format!("could not create a private temporary directory ({e})")));
                }
            }
        }
        Err(CreateError::Invalid("could not create a private temporary directory".into()))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for PrivateTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(not(unix))]
    {
        // Exclusive create (fails if the path already exists); ACLs differ by platform.
        std::fs::create_dir(path)
    }
}

fn random_hex_16() -> Result<String, CreateError> {
    let mut buf = [0u8; 16];
    fill_random(&mut buf)?;
    let mut out = String::with_capacity(32);
    for b in buf {
        out.push_str(&format!("{b:02x}"));
    }
    Ok(out)
}

fn fill_random(buf: &mut [u8]) -> Result<(), CreateError> {
    #[cfg(unix)]
    {
        let mut f = std::fs::File::open("/dev/urandom").map_err(|e| CreateError::Invalid(format!("could not read randomness ({e})")))?;
        f.read_exact(buf).map_err(|e| CreateError::Invalid(format!("could not read randomness ({e})")))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        // Exclusive directory creation is the TOCTOU fix; mix process entropy for the name.
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let t = Instant::now();
        let seed = (std::process::id() as u64)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .wrapping_add(n.wrapping_mul(0xBF58_476D_1CE4_E5B9))
            .wrapping_add(t.elapsed().as_nanos() as u64);
        let mut state = seed | 1;
        for slot in buf.iter_mut() {
            state = state.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(1);
            *slot = (state >> 56) as u8;
        }
        Ok(())
    }
}

fn prepare_libreoffice_profile(profile: &Path) -> Result<(), CreateError> {
    let user = profile.join("user");
    create_private_dir(profile).map_err(|e| CreateError::Invalid(format!("could not create LibreOffice profile ({e})")))?;
    create_private_dir(&user).map_err(|e| CreateError::Invalid(format!("could not create LibreOffice profile ({e})")))?;
    // MacroSecurityLevel 3 = Very High (macros from trusted locations only; none are trusted here).
    // Also refuse to update linked fields/documents from the network or filesystem.
    let xcu = r#"<?xml version="1.0" encoding="UTF-8"?>
<oor:items xmlns:oor="http://openoffice.org/2001/registry" xmlns:xs="http://www.w3.org/2001/XMLSchema" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
<item oor:path="/org.openoffice.Office.Common/Security/Scripting"><prop oor:name="MacroSecurityLevel" oor:op="fuse"><value>3</value></prop></item>
<item oor:path="/org.openoffice.Office.Common/Security/Scripting"><prop oor:name="WarningObjects" oor:op="fuse"><value>true</value></prop></item>
<item oor:path="/org.openoffice.Office.Writer/Content/Update"><prop oor:name="Link" oor:op="fuse"><value>1</value></prop></item>
<item oor:path="/org.openoffice.Office.Calc/Content/Update"><prop oor:name="Link" oor:op="fuse"><value>1</value></prop></item>
</oor:items>
"#;
    std::fs::write(user.join("registrymodifications.xcu"), xcu)
        .map_err(|e| CreateError::Invalid(format!("could not write LibreOffice profile ({e})")))?;
    Ok(())
}

fn user_installation_url(profile: &Path) -> Result<String, CreateError> {
    let abs = if profile.is_absolute() {
        profile.to_path_buf()
    } else {
        std::env::current_dir().map_err(|e| CreateError::Invalid(format!("could not resolve LibreOffice profile ({e})")))?.join(profile)
    };
    // LibreOffice wants a file: URL; encode spaces and non-ASCII path segments.
    let mut url = String::from("file://");
    #[cfg(windows)]
    {
        let s = abs.to_string_lossy();
        url.push('/');
        for c in s.chars() {
            match c {
                '\\' => url.push('/'),
                ' ' => url.push_str("%20"),
                c if c.is_ascii_alphanumeric() || matches!(c, '/' | ':' | '-' | '_' | '.' | '~') => url.push(c),
                c => {
                    for b in c.to_string().into_bytes() {
                        url.push_str(&format!("%{b:02X}"));
                    }
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        let s = abs.to_string_lossy();
        for c in s.chars() {
            match c {
                ' ' => url.push_str("%20"),
                c if c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.' | '~') => url.push(c),
                c => {
                    for b in c.to_string().into_bytes() {
                        url.push_str(&format!("%{b:02X}"));
                    }
                }
            }
        }
    }
    Ok(url)
}

enum WaitErr {
    Timeout,
    Io(std::io::Error),
}

fn wait_with_timeout(child: &mut std::process::Child, limit: Duration) -> Result<std::process::ExitStatus, WaitErr> {
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(WaitErr::Timeout);
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(WaitErr::Io(e)),
        }
    }
}

/// Rewrite a ZIP Office package without external targets.
/// `None` if it is not a usable ZIP, or if scrubbing cannot guarantee safety (fail closed).
fn scrub_office_package(bytes: &[u8]) -> Option<Vec<u8>> {
    let entries = read_zip(bytes);
    if entries.is_empty() {
        return None;
    }
    let mut cleaned = Vec::with_capacity(entries.len());
    for entry in entries {
        let name_lower = entry.name.to_ascii_lowercase();
        let data = if name_lower.ends_with(".rels") {
            scrub_rels_xml(&String::from_utf8_lossy(&entry.data)).into_bytes()
        } else if name_lower.ends_with(".xml") || name_lower.ends_with(".rdf") {
            scrub_xml_external_urls(&String::from_utf8_lossy(&entry.data)).into_bytes()
        } else {
            entry.data
        };
        // Fail closed: refuse the LibreOffice path if a residual escape survives scrubbing.
        if (name_lower.ends_with(".rels") || name_lower.ends_with(".xml") || name_lower.ends_with(".rdf"))
            && package_text_still_dangerous(&String::from_utf8_lossy(&data))
        {
            return None;
        }
        cleaned.push(Entry { name: entry.name, data });
    }
    Some(write_zip_store(&cleaned))
}

/// True when scrubbed XML/rels still look able to reach outside the package.
fn package_text_still_dangerous(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.contains("file:") || lower.contains("smb:") || lower.contains("targetmode=\"external\"") || lower.contains("targetmode='external'") {
        return true;
    }
    // Absolute or parent-segment href/Target values that escaped the attribute scrubber.
    for key in ["href=", "target=", "xlink:href="] {
        let mut rest = lower.as_str();
        while let Some(at) = rest.find(key) {
            let after = rest.get(at + key.len()..).unwrap_or_default();
            let quote = after.chars().next();
            if quote != Some('"') && quote != Some('\'') {
                rest = after;
                continue;
            }
            let q = quote.unwrap_or('"');
            let body = after.get(1..).unwrap_or_default();
            let Some(end) = body.find(q) else {
                return true;
            };
            let value = body.get(..end).unwrap_or_default();
            if filesystem_url(value) || target_is_external(value) {
                return true;
            }
            rest = body.get(end + 1..).unwrap_or_default();
        }
    }
    false
}

fn scrub_rels_xml(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    while let Some(start) = find_relationship_element_start(rest) {
        out.push_str(rest.get(..start).unwrap_or_default());
        let from = rest.get(start..).unwrap_or_default();
        let (elem, next) = match split_relationship_element(from) {
            Some(pair) => pair,
            None => {
                // Malformed remainder: drop it rather than keep an external target.
                break;
            }
        };
        if !relationship_is_external(elem) {
            out.push_str(elem);
        }
        rest = next;
    }
    out.push_str(rest);
    out
}

/// Start of a `Relationship` element: `<Relationship` then whitespace, `/`, or `>`.
fn find_relationship_element_start(rest: &str) -> Option<usize> {
    let mut search = rest;
    let mut base = 0usize;
    while let Some(at) = search.find("<Relationship") {
        let abs = base.saturating_add(at);
        let after = rest.get(abs.saturating_add("<Relationship".len())..).unwrap_or_default();
        if after.starts_with(|c: char| c.is_whitespace()) || after.starts_with('/') || after.starts_with('>') {
            return Some(abs);
        }
        base = abs.saturating_add("<Relationship".len());
        search = rest.get(base..).unwrap_or_default();
    }
    None
}

fn split_relationship_element(from: &str) -> Option<(&str, &str)> {
    if let Some(end) = from.find("/>") {
        let end = end.saturating_add(2);
        return Some((from.get(..end)?, from.get(end..)?));
    }
    // Allow whitespace before the final `>` of a closing tag: `</Relationship >`.
    let close = "</Relationship";
    let at = from.find(close)?;
    let after = from.get(at + close.len()..)?;
    let gt = after.find('>')?;
    let end = at.saturating_add(close.len()).saturating_add(gt).saturating_add(1);
    Some((from.get(..end)?, from.get(end..)?))
}

fn relationship_is_external(elem: &str) -> bool {
    let lower = elem.to_ascii_lowercase();
    if lower.contains("targetmode=\"external\"") || lower.contains("targetmode='external'") {
        return true;
    }
    let Some(target) = attr(elem, "Target") else {
        return false;
    };
    target_is_external(&target)
}

fn target_is_external(target: &str) -> bool {
    let t = target.trim();
    if t.is_empty() {
        return false;
    }
    let lower = t.to_ascii_lowercase();
    if lower.contains("://")
        || lower.starts_with("file:")
        || lower.starts_with("smb:")
        || lower.starts_with("ftp:")
        || lower.starts_with("mailto:")
        || lower.starts_with("\\\\")
        || lower.starts_with("//")
    {
        return true;
    }
    if path_escapes_package(&lower) {
        return true;
    }
    false
}

/// Absolute paths, drive letters, UNC, or any `..` segment (fail closed on package escapes).
fn path_escapes_package(lower: &str) -> bool {
    if lower.starts_with('/') || lower.starts_with("\\\\") {
        return true;
    }
    let bytes = lower.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && (bytes[2] == b'\\' || bytes[2] == b'/') {
        return true;
    }
    lower.split(['/', '\\']).any(|seg| seg == "..")
}

fn scrub_xml_external_urls(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    // Blank double- or single-quoted attribute values that escape the package. Leave bare
    // `http(s):` xmlns values alone unless they are also path escapes (they are not).
    while let Some((eq_at, quote)) = find_next_attr_quote(rest) {
        let after_eq = rest.get(eq_at + 2..).unwrap_or_default();
        let Some(end) = after_eq.find(quote) else {
            out.push_str(rest);
            return out;
        };
        let value = after_eq.get(..end).unwrap_or_default();
        out.push_str(rest.get(..eq_at + 2).unwrap_or_default());
        if filesystem_url(value) {
            // Drop the value so LibreOffice cannot follow it.
        } else {
            out.push_str(value);
        }
        out.push(quote);
        rest = after_eq.get(end + 1..).unwrap_or_default();
    }
    out.push_str(rest);
    out
}

fn find_next_attr_quote(rest: &str) -> Option<(usize, char)> {
    let d = rest.find("=\"");
    let s = rest.find("='");
    match (d, s) {
        (Some(a), Some(b)) if a <= b => Some((a, '"')),
        (Some(_), Some(b)) => Some((b, '\'')),
        (Some(a), None) => Some((a, '"')),
        (None, Some(b)) => Some((b, '\'')),
        (None, None) => None,
    }
}

/// Filesystem / package-escape targets (aligned with [`target_is_external`] path rules).
/// Does not treat plain `http(s):` as dangerous so OOXML `xmlns` survives.
fn filesystem_url(value: &str) -> bool {
    let lower = value.trim().to_ascii_lowercase();
    if lower.starts_with("file:") || lower.starts_with("smb:") || lower.starts_with("ftp:") {
        return true;
    }
    // http(s) with a host is not a local filesystem escape; xmlns uses these.
    if lower.starts_with("http:") || lower.starts_with("https:") || lower.starts_with("mailto:") {
        return false;
    }
    path_escapes_package(&lower) || lower.starts_with("//")
}

fn write_zip_store(entries: &[Entry]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    let mut count = 0u16;
    for entry in entries {
        if count == u16::MAX {
            break;
        }
        let name = entry.name.as_bytes();
        if name.len() > 1_024 {
            continue;
        }
        let data = &entry.data;
        let crc = crc32_ieee(data);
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
        out.extend(name);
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
        central.extend(name);
        count = count.saturating_add(1);
    }
    let start = out.len() as u32;
    let size = central.len() as u32;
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

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for b in data {
        c ^= u32::from(*b);
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
        }
    }
    c ^ 0xFFFF_FFFF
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
    let mut rest = text.as_ref();
    while let Some(start) = find_relationship_element_start(rest) {
        let from = rest.get(start..).unwrap_or_default();
        let Some((elem, next)) = split_relationship_element(from) else {
            break;
        };
        let id = attr(elem, "Id").unwrap_or_default();
        let target = attr(elem, "Target").unwrap_or_default();
        if !id.is_empty() && !target.is_empty() && !target_is_external(&target) {
            let file = target.rsplit('/').next().unwrap_or(target.as_str()).to_string();
            map.insert(id, file);
        }
        rest = next;
    }
    map
}

fn attr(chunk: &str, name: &str) -> Option<String> {
    for quote in ['"', '\''] {
        let key = format!("{name}={quote}");
        if let Some(at) = chunk.find(&key) {
            let start = at.saturating_add(key.len());
            let rest = chunk.get(start..)?;
            let end = rest.find(quote)?;
            return Some(rest.get(..end)?.to_string());
        }
    }
    None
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

    #[test]
    fn private_temp_dir_is_exclusive_and_owner_only() {
        let a = PrivateTempDir::new("office-test").expect("temp a");
        let b = PrivateTempDir::new("office-test").expect("temp b");
        assert_ne!(a.path(), b.path());
        assert!(a.path().is_dir());
        // Exclusive create: a second create_dir on the same path must fail.
        assert!(create_private_dir(a.path()).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(a.path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "expected owner-only mode, got {mode:#o}");
        }
    }

    #[test]
    fn scrub_drops_external_relationships_and_file_urls() {
        let rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/image1.png"/>
<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="file:///etc/passwd" TargetMode="External"/>
<Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/oleObject" Target="C:\secret\payload.bin" TargetMode="External"/>
<Relationship Id="rId4" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://example.com/x" TargetMode="External"/>
</Relationships>"#;
        let scrubbed = scrub_rels_xml(rels);
        assert!(scrubbed.contains("media/image1.png"), "{scrubbed}");
        assert!(!scrubbed.contains("file:///etc/passwd"), "{scrubbed}");
        assert!(!scrubbed.contains("secret"), "{scrubbed}");
        assert!(!scrubbed.contains("example.com"), "{scrubbed}");
        assert!(!scrubbed.contains("rId2"), "{scrubbed}");
        assert!(!scrubbed.contains("TargetMode=\"External\""), "{scrubbed}");

        let xml = r#"<draw href="file:///tmp/evil.png" xlink:href="file:///home/me/secret.docx" keep="ok.png"/>"#;
        let scrubbed_xml = scrub_xml_external_urls(xml);
        assert!(!scrubbed_xml.contains("/tmp/evil"), "{scrubbed_xml}");
        assert!(!scrubbed_xml.contains("/home/me"), "{scrubbed_xml}");
        assert!(scrubbed_xml.contains("keep=\"ok.png\""), "{scrubbed_xml}");
        assert!(!package_text_still_dangerous(&scrubbed_xml), "{scrubbed_xml}");
    }

    #[test]
    fn scrub_catches_newline_and_single_quoted_relationship_bypasses() {
        // Review bypass: `<Relationship` + newline instead of a space, and single-quoted Target.
        let rels = r#"<?xml version="1.0"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship
 Id="rIdEvil" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target='file:///etc/passwd'/>
<Relationship
	Id="rIdAbs" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="/etc/hosts"/>
<Relationship Id="rIdOk" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/ok.png"/>
</Relationships>"#;
        let scrubbed = scrub_rels_xml(rels);
        assert!(scrubbed.contains("media/ok.png"), "{scrubbed}");
        assert!(!scrubbed.contains("file:"), "{scrubbed}");
        assert!(!scrubbed.contains("/etc/"), "{scrubbed}");
        assert!(!scrubbed.contains("rIdEvil"), "{scrubbed}");
        assert!(!scrubbed.contains("rIdAbs"), "{scrubbed}");
        assert!(!package_text_still_dangerous(&scrubbed), "{scrubbed}");
    }

    #[test]
    fn scrub_xml_blanks_absolute_posix_and_parent_escapes_in_either_quote_style() {
        let xml =
            r#"<draw xlink:href="/etc/passwd" href='../../../../etc/shadow' keep="Pictures/ok.png" xmlns:xlink="http://www.w3.org/1999/xlink"/>"#;
        let scrubbed = scrub_xml_external_urls(xml);
        assert!(!scrubbed.contains("/etc/passwd"), "{scrubbed}");
        assert!(!scrubbed.contains("etc/shadow"), "{scrubbed}");
        assert!(scrubbed.contains("keep=\"Pictures/ok.png\""), "{scrubbed}");
        assert!(scrubbed.contains("xmlns:xlink=\"http://www.w3.org/1999/xlink\""), "{scrubbed}");
        assert!(!package_text_still_dangerous(&scrubbed), "{scrubbed}");
    }

    #[test]
    fn scrub_fails_closed_when_external_target_cannot_be_stripped() {
        // A non-element `file:` residue after a malformed Relationship keeps the package unsafe.
        let rels = r#"<?xml version="1.0"?>
<Relationships>
file:///etc/passwd
<Relationship Id="rId1" Type="http://example/rel" Target="media/a.png"/>
</Relationships>"#;
        let scrubbed = scrub_rels_xml(rels);
        assert!(package_text_still_dangerous(&scrubbed), "{scrubbed}");
        let mut out = Vec::new();
        let mut central = Vec::new();
        store_entry(&mut out, &mut central, "word/_rels/document.xml.rels", scrubbed.as_bytes());
        let start = out.len() as u32;
        let size = central.len() as u32;
        out.append(&mut central);
        out.extend(0x0605_4b50u32.to_le_bytes());
        out.extend([0u8; 4]);
        out.extend(1u16.to_le_bytes());
        out.extend(1u16.to_le_bytes());
        out.extend(size.to_le_bytes());
        out.extend(start.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        assert!(scrub_office_package(&out).is_none(), "must skip LibreOffice when scrub cannot guarantee safety");
    }

    #[test]
    fn scrub_office_package_round_trips_and_strips_external_targets() {
        let document = r#"<?xml version="1.0"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>
<w:p><w:r><w:t>Safe</w:t></w:r></w:p>
</w:body></w:document>"#;
        let rels = r#"<?xml version="1.0"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/a.png"/>
<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="file:///etc/hosts" TargetMode="External"/>
</Relationships>"#;
        let mut out = Vec::new();
        let mut central = Vec::new();
        store_entry(&mut out, &mut central, "word/document.xml", document.as_bytes());
        store_entry(&mut out, &mut central, "word/_rels/document.xml.rels", rels.as_bytes());
        let start = out.len() as u32;
        let size = central.len() as u32;
        out.append(&mut central);
        out.extend(0x0605_4b50u32.to_le_bytes());
        out.extend([0u8; 4]);
        out.extend(2u16.to_le_bytes());
        out.extend(2u16.to_le_bytes());
        out.extend(size.to_le_bytes());
        out.extend(start.to_le_bytes());
        out.extend(0u16.to_le_bytes());

        let cleaned = scrub_office_package(&out).expect("scrubbed package");
        let entries = read_zip(&cleaned);
        let rel_entry = entries.iter().find(|e| e.name.ends_with("document.xml.rels")).unwrap();
        let rel_text = String::from_utf8_lossy(&rel_entry.data);
        assert!(rel_text.contains("media/a.png"), "{rel_text}");
        assert!(!rel_text.contains("file:///etc/hosts"), "{rel_text}");
        assert!(!rel_text.contains("TargetMode"), "{rel_text}");
    }

    #[test]
    fn legacy_ole_extensions_are_not_scrubbable_for_sidecar() {
        assert!(SCRUBBABLE_EXTENSIONS.contains(&"docx"));
        assert!(SCRUBBABLE_EXTENSIONS.contains(&"xlsx"));
        assert!(!SCRUBBABLE_EXTENSIONS.contains(&"doc"));
        assert!(!SCRUBBABLE_EXTENSIONS.contains(&"xls"));
        assert!(!SCRUBBABLE_EXTENSIONS.contains(&"ppt"));
    }

    #[test]
    fn target_is_external_detects_schemes_and_absolute_paths() {
        assert!(target_is_external("file:///etc/passwd"));
        assert!(target_is_external("https://evil.example/x"));
        assert!(target_is_external(r"C:\Windows\system32\cmd.exe"));
        assert!(target_is_external("/etc/passwd"));
        assert!(target_is_external(r"\\server\share\file"));
        assert!(target_is_external("../embeddings/oleObject1.bin"));
        assert!(target_is_external("foo/../../etc/passwd"));
        assert!(!target_is_external("media/image1.png"));
        assert!(filesystem_url("/etc/passwd"));
        assert!(filesystem_url("../escape.bin"));
        assert!(filesystem_url("file:///tmp/x"));
        assert!(!filesystem_url("http://schemas.openxmlformats.org/package/2006/relationships"));
        assert!(!filesystem_url("Pictures/image.png"));
    }
}
