//! Create a PDF from an Office document.
//!
//! Layout-preserving conversion uses a LibreOffice/`soffice` sidecar when it is on `PATH`
//! (AGPL runs only as an external process). The sidecar is confined: private exclusive temp
//! dir (mode `0700` on Unix), isolated `UserInstallation` profile, macros disabled via
//! registry, link updates set to Never, process-tree kill on timeout, and scrubbed `.docx` /
//! `.xlsx` / `.pptx` packages (central-directory ZIP read so data-descriptor archives work).
//! Legacy `.doc`/`.xls`/`.ppt` and OpenDocument are refused for the sidecar (no OS jail).
//! When a safe sidecar cannot be used, `.docx` falls back to a built-in OOXML reader.

use crate::zip_read::{Entry, read_zip};
use crate::{CreateError, LETTER, add_image, add_page, embed, set_title};
use pdfcraft_cos::{Dict, Document, Object};
use pdfcraft_fonts::{literal, wrap};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
#[cfg(not(unix))]
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Extensions Create accepts as Office input (converted via LibreOffice when available;
/// `.docx` also has a built-in fallback).
pub const OFFICE_EXTENSIONS: &[&str] = &["docx", "doc", "odt", "xlsx", "xls", "ods", "pptx", "ppt", "odp"];

/// OOXML packages we attempt to scrub before LibreOffice. OpenDocument is refused for the
/// sidecar (links live in `content.xml` without `.rels`; string scrubbing cannot guarantee safety
/// without an OS jail).
const SCRUBBABLE_EXTENSIONS: &[&str] = &["docx", "xlsx", "pptx"];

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
        Ok(Some(pdf)) => Document::open(std::sync::Arc::new(pdf))
            .map_err(|e| CreateError::Invalid(format!("{name}: LibreOffice wrote a PDF that could not be opened ({e})"))),
        Ok(None) => {
            // LibreOffice binary missing.
            if lower.ends_with(".docx") {
                from_docx(name, bytes)
            } else {
                Err(CreateError::Invalid(format!("{name}: install LibreOffice (soffice on PATH) to convert .docx/.xlsx/.pptx, or use a .docx")))
            }
        }
        Err(e) => {
            // Sidecar refused or failed: prefer the built-in .docx path over failing hard.
            if lower.ends_with(".docx") { from_docx(name, bytes) } else { Err(e) }
        }
    }
}

/// PDF bytes from LibreOffice.
/// `Ok(None)` only when the binary is absent; refusals and failures are `Err` with a clear reason.
fn libreoffice_pdf(name: &str, bytes: &[u8]) -> Result<Option<Vec<u8>>, CreateError> {
    let ext = name.rsplit('.').next().unwrap_or("bin").to_ascii_lowercase();
    let ext = if OFFICE_EXTENSIONS.contains(&ext.as_str()) { ext } else { "docx".into() };
    // Refuse unsafe formats before probing PATH so errors do not say "install LibreOffice".
    if matches!(ext.as_str(), "doc" | "xls" | "ppt") {
        return Err(CreateError::Invalid(format!(
            "{name}: legacy .{ext} cannot be converted safely without an OS-level LibreOffice jail; save as .docx/.xlsx/.pptx or use a .docx"
        )));
    }
    if matches!(ext.as_str(), "odt" | "ods" | "odp") {
        return Err(CreateError::Invalid(format!(
            "{name}: OpenDocument .{ext} is not converted via LibreOffice here (external links cannot be scrubbed safely); export as .docx/.xlsx/.pptx or use a .docx"
        )));
    }
    if !SCRUBBABLE_EXTENSIONS.contains(&ext.as_str()) {
        return Err(CreateError::Invalid(format!("{name}: this Office format is not supported for conversion")));
    }
    let Some(cmd) = find_libreoffice() else {
        return Ok(None);
    };
    let staged = scrub_office_package(bytes)
        .ok_or_else(|| CreateError::Invalid(format!("{name}: the Office package could not be read or scrubbed safely for LibreOffice conversion")))?;

    let dir =
        PrivateTempDir::new("office").map_err(|e| CreateError::Invalid(format!("{name}: could not create a private staging directory ({e})")))?;
    let profile = dir.path().join("profile");
    prepare_libreoffice_profile(&profile)?;
    let profile_url = user_installation_url(&profile)?;

    let input = dir.path().join(format!("in.{ext}"));
    std::fs::write(&input, &staged).map_err(|e| CreateError::Invalid(format!("{name}: could not stage the file ({e})")))?;

    let user_install = format!("-env:UserInstallation={profile_url}");
    let mut child = std::process::Command::new(&cmd)
        .arg(&user_install)
        .args(["--headless", "--nologo", "--nolockcheck", "--norestore", "--nodefault", "--nofirststartwizard", "--convert-to", "pdf", "--outdir"])
        .arg(dir.path())
        .arg(&input)
        .env("OOO_DISABLE_RECOVERY", "1")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| CreateError::Invalid(format!("{name}: could not start LibreOffice ({e})")))?;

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
    // MacroSecurityLevel 3 = Very High; Link 0 = Never update links; block untrusted referers.
    let xcu = r#"<?xml version="1.0" encoding="UTF-8"?>
<oor:items xmlns:oor="http://openoffice.org/2001/registry" xmlns:xs="http://www.w3.org/2001/XMLSchema" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
<item oor:path="/org.openoffice.Office.Common/Security/Scripting"><prop oor:name="MacroSecurityLevel" oor:op="fuse"><value>3</value></prop></item>
<item oor:path="/org.openoffice.Office.Common/Security/Scripting"><prop oor:name="DisableMacrosExecution" oor:op="fuse"><value>true</value></prop></item>
<item oor:path="/org.openoffice.Office.Common/Security/Scripting"><prop oor:name="BlockUntrustedRefererLinks" oor:op="fuse"><value>true</value></prop></item>
<item oor:path="/org.openoffice.Office.Writer/Content/Update"><prop oor:name="Link" oor:op="fuse"><value>0</value></prop></item>
<item oor:path="/org.openoffice.Office.Calc/Content/Update"><prop oor:name="Link" oor:op="fuse"><value>0</value></prop></item>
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
                kill_libreoffice_tree(child);
                let _ = child.wait();
                return Err(WaitErr::Timeout);
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(WaitErr::Io(e)),
        }
    }
}

/// Kill the soffice wrapper and any `soffice.bin` children (Unix process tree via /proc).
fn kill_libreoffice_tree(child: &mut std::process::Child) {
    let pid = child.id();
    #[cfg(unix)]
    {
        kill_unix_descendants(pid);
        let _ = std::process::Command::new("kill").args(["-KILL", &pid.to_string()]).status();
    }
    let _ = child.kill();
}

#[cfg(unix)]
fn kill_unix_descendants(root: u32) {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return;
    };
    let mut children = Vec::new();
    for ent in entries.flatten() {
        let name = ent.file_name();
        let Some(pid_str) = name.to_str() else { continue };
        if !pid_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = pid_str.parse::<u32>() else { continue };
        if pid == root {
            continue;
        }
        let stat_path = format!("/proc/{pid}/stat");
        let Ok(stat) = std::fs::read_to_string(&stat_path) else { continue };
        // `/proc/pid/stat`: after the comm in parentheses, fields are "state ppid ..."
        let Some(close) = stat.rfind(')') else { continue };
        let after = stat.get(close + 1..).unwrap_or_default().trim_start();
        let mut fields = after.split_whitespace();
        let _state = fields.next();
        let Some(ppid_s) = fields.next() else { continue };
        let Ok(ppid) = ppid_s.parse::<u32>() else { continue };
        if ppid == root {
            children.push(pid);
        }
    }
    for child_pid in children {
        kill_unix_descendants(child_pid);
        let _ = std::process::Command::new("kill").args(["-KILL", &child_pid.to_string()]).status();
    }
}

/// Rewrite a ZIP Office package without external targets.
/// `None` if it is not a usable ZIP, or if scrubbing cannot guarantee safety (fail closed).
fn scrub_office_package(bytes: &[u8]) -> Option<Vec<u8>> {
    let entries = read_zip(bytes);
    if entries.is_empty() {
        return None;
    }
    // Relationship Targets may omit `.xml`; collect them so extensionless markup is still scanned.
    let mut markup_targets = BTreeSet::new();
    for entry in &entries {
        let name_lower = entry.name.to_ascii_lowercase().replace('\\', "/");
        if !name_lower.ends_with(".rels") {
            continue;
        }
        let text = decode_markup_text(&entry.data)?;
        collect_relationship_targets(&text, &mut markup_targets);
    }

    let mut cleaned = Vec::with_capacity(entries.len());
    for entry in entries {
        let name_lower = entry.name.to_ascii_lowercase().replace('\\', "/");
        // Nested OLE/ActiveX/VBA/HTML/MHT/SVG parts cannot be scrubbed safely — refuse soffice.
        if part_is_unsafe_for_sidecar(&name_lower) {
            return None;
        }
        let is_markup = part_is_markup(&name_lower, &entry.data, &markup_targets);
        if !is_markup {
            // Nested Office ZIP parts (altChunk .docx, etc.) are opaque to the scrubber — refuse.
            if part_looks_like_nested_office_package(&name_lower, &entry.data) {
                return None;
            }
            cleaned.push(Entry { name: entry.name, data: entry.data });
            continue;
        }
        // Fail closed: UTF-16 / invalid markup encoding that we cannot scan.
        let text = decode_markup_text(&entry.data)?;
        if xml_has_unsafe_markup(&text) {
            return None;
        }
        let is_rels = name_lower.ends_with(".rels") || name_lower.ends_with("/.rels");
        if is_rels && rels_has_unsafe_ole_or_control_type(&text) {
            return None;
        }
        let is_content_types = name_lower.ends_with("[content_types].xml");
        if is_content_types && content_types_declare_nested_office_package(&text) {
            return None;
        }
        if !is_rels && xml_has_unsafe_external_content(&text) {
            return None;
        }
        // Scrub to UTF-8 (valid OOXML encoding); original may have been UTF-16.
        let scrubbed = if is_rels { scrub_rels_xml(&text) } else { scrub_xml_external_urls(&text) };
        let scrubbed = normalize_xml_declaration_encoding_to_utf8(&scrubbed);
        let data = scrubbed.into_bytes();
        if package_text_still_dangerous(&String::from_utf8_lossy(&data)) {
            return None;
        }
        cleaned.push(Entry { name: entry.name, data });
    }
    Some(write_zip_store(&cleaned))
}

/// Rewrite any `encoding="UTF-16…"` in the XML declaration so rewritten UTF-8 bytes match.
fn normalize_xml_declaration_encoding_to_utf8(xml: &str) -> String {
    let bom_trimmed = xml.trim_start_matches(['\u{feff}', '\u{fffe}']);
    let prefix_len = xml.len().saturating_sub(bom_trimmed.len());
    let Some(after_pi) = bom_trimmed.strip_prefix("<?xml") else {
        return xml.to_owned();
    };
    let Some(decl_end) = after_pi.find("?>") else {
        return xml.to_owned();
    };
    let decl_body = after_pi.get(..decl_end).unwrap_or_default();
    let tail = after_pi.get(decl_end.saturating_add(2)..).unwrap_or_default();
    let Some(rewritten) = rewrite_utf16_encoding_attr(decl_body) else {
        return xml.to_owned();
    };
    let mut out = String::with_capacity(xml.len());
    out.push_str(xml.get(..prefix_len).unwrap_or_default());
    out.push_str("<?xml");
    out.push_str(&rewritten);
    out.push_str("?>");
    out.push_str(tail);
    out
}

/// Returns `Some` rewritten declaration body when a UTF-16 encoding attr was replaced with UTF-8.
fn rewrite_utf16_encoding_attr(decl_body: &str) -> Option<String> {
    let lower = decl_body.to_ascii_lowercase();
    let mut search = 0usize;
    while let Some(rel) = lower.get(search..)?.find("encoding") {
        let name_at = search.saturating_add(rel);
        // Word-boundary: previous char must not be name-continue.
        if name_at > 0 {
            let prev = decl_body.get(name_at.saturating_sub(1)..name_at)?.chars().next()?;
            if prev.is_ascii_alphanumeric() || prev == '_' || prev == ':' || prev == '-' {
                search = name_at.saturating_add(8);
                continue;
            }
        }
        // Walk `encoding` + optional space + `=` + optional space + quote + value + quote.
        let mut idx = name_at.saturating_add(8);
        while decl_body.as_bytes().get(idx).copied() == Some(b' ') || decl_body.as_bytes().get(idx).copied() == Some(b'\t') {
            idx = idx.saturating_add(1);
        }
        if decl_body.as_bytes().get(idx).copied() != Some(b'=') {
            search = name_at.saturating_add(8);
            continue;
        }
        idx = idx.saturating_add(1);
        while decl_body.as_bytes().get(idx).copied() == Some(b' ') || decl_body.as_bytes().get(idx).copied() == Some(b'\t') {
            idx = idx.saturating_add(1);
        }
        let quote = match decl_body.as_bytes().get(idx).copied() {
            Some(b'"') => '"',
            Some(b'\'') => '\'',
            _ => {
                search = name_at.saturating_add(8);
                continue;
            }
        };
        let value_start = idx.saturating_add(1);
        let after_open = decl_body.get(value_start..)?;
        let value_len = after_open.find(quote)?;
        let value = after_open.get(..value_len)?;
        if !value_is_utf16_encoding(value) {
            return None;
        }
        let value_end = value_start.saturating_add(value_len);
        let mut out = String::with_capacity(decl_body.len());
        out.push_str(decl_body.get(..value_start)?);
        out.push_str("UTF-8");
        out.push_str(decl_body.get(value_end..)?);
        return Some(out);
    }
    None
}

fn value_is_utf16_encoding(value: &str) -> bool {
    let v = value.trim().to_ascii_lowercase().replace(['-', '_'], "");
    matches!(v.as_str(), "utf16" | "utf16le" | "utf16be" | "ucs2" | "unicode")
}

/// Decode OOXML markup as UTF-8 or UTF-16. Returns `None` when the part cannot be scanned safely.
fn decode_markup_text(data: &[u8]) -> Option<String> {
    if data.is_empty() {
        return Some(String::new());
    }
    if data.starts_with(&[0xFF, 0xFE]) {
        return decode_utf16_units(&data[2..], true);
    }
    if data.starts_with(&[0xFE, 0xFF]) {
        return decode_utf16_units(&data[2..], false);
    }
    if looks_like_utf16_le(data) {
        return decode_utf16_units(data, true);
    }
    if looks_like_utf16_be(data) {
        return decode_utf16_units(data, false);
    }
    if data.contains(&0) {
        // NULs without a UTF-16 shape — unscannable as UTF-8 markup.
        return None;
    }
    std::str::from_utf8(data).map(str::to_owned).ok()
}

fn decode_utf16_units(data: &[u8], little_endian: bool) -> Option<String> {
    if !data.len().is_multiple_of(2) {
        return None;
    }
    let mut units = Vec::with_capacity(data.len() / 2);
    for chunk in data.chunks_exact(2) {
        let b0 = *chunk.first()?;
        let b1 = *chunk.get(1)?;
        units.push(if little_endian { u16::from_le_bytes([b0, b1]) } else { u16::from_be_bytes([b0, b1]) });
    }
    String::from_utf16(&units).ok()
}

fn looks_like_utf16_le(data: &[u8]) -> bool {
    utf16_nul_bias(data, true)
}

fn looks_like_utf16_be(data: &[u8]) -> bool {
    utf16_nul_bias(data, false)
}

fn utf16_nul_bias(data: &[u8], little_endian: bool) -> bool {
    let sample = data.get(..data.len().min(128)).unwrap_or(data);
    if sample.len() < 8 {
        return false;
    }
    let pairs = sample.len() / 2;
    if pairs == 0 {
        return false;
    }
    let mut nul_on_high = 0usize;
    for chunk in sample.chunks_exact(2) {
        let high = if little_endian { chunk.get(1) } else { chunk.first() };
        if high == Some(&0) {
            nul_on_high = nul_on_high.saturating_add(1);
        }
    }
    // ASCII XML in UTF-16 has NULs on the high byte of most code units.
    nul_on_high.saturating_mul(2) >= pairs
}

/// True when this ZIP member should be treated as XML/rels markup for scrubbing.
fn part_is_markup(name_lower: &str, data: &[u8], markup_targets: &BTreeSet<String>) -> bool {
    if name_has_markup_extension(name_lower) {
        return true;
    }
    let path = name_lower.trim_start_matches('/');
    if path.is_empty() {
        return markup_bytes_sniff(data);
    }
    let base = path.rsplit('/').next().unwrap_or(path);
    // Exact path/basename hits from filtered relationship Targets force a markup scan
    // (decode failure → refuse). Never treat an empty target as a hit.
    let listed = (!base.is_empty() && markup_targets.contains(base)) || (!path.is_empty() && markup_targets.contains(path));
    if listed {
        return true;
    }
    markup_bytes_sniff(data)
}

fn name_has_markup_extension(name_lower: &str) -> bool {
    name_lower.ends_with(".rels")
        || name_lower.ends_with(".xml")
        || name_lower.ends_with(".rdf")
        || name_lower.ends_with(".vml")
        || name_lower.ends_with("[content_types].xml")
}

fn markup_bytes_sniff(data: &[u8]) -> bool {
    if data.starts_with(&[0xFF, 0xFE]) || data.starts_with(&[0xFE, 0xFF]) {
        return true;
    }
    let data = skip_utf8_bom_and_ascii_ws(data);
    if data.starts_with(b"<?xml") || data.starts_with(b"<Types") || data.starts_with(b"<Relationships") || data.starts_with(b"<") {
        return true;
    }
    // UTF-16LE `<` / UTF-16BE `<`
    if data.len() >= 2 && ((data[0] == b'<' && data[1] == 0) || (data[0] == 0 && data[1] == b'<')) {
        return true;
    }
    false
}

fn skip_utf8_bom_and_ascii_ws(data: &[u8]) -> &[u8] {
    let mut i = 0usize;
    if data.len().saturating_sub(i) >= 3
        && data.get(i).copied() == Some(0xEF)
        && data.get(i.saturating_add(1)).copied() == Some(0xBB)
        && data.get(i.saturating_add(2)).copied() == Some(0xBF)
    {
        i = i.saturating_add(3);
    }
    while matches!(data.get(i).copied(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
        i = i.saturating_add(1);
    }
    data.get(i..).unwrap_or(&[])
}

fn collect_relationship_targets(rels_xml: &str, out: &mut BTreeSet<String>) {
    let _ = for_each_start_tag(rels_xml, |tag| {
        let lower = tag.to_ascii_lowercase();
        if !(lower.contains("<relationship") || lower.contains(":relationship")) {
            return false;
        }
        let ty = attr(tag, "Type").map(|t| decode_xml_char_refs(&t));
        let Some(target) = attr(tag, "Target") else {
            return false;
        };
        let t = decode_xml_char_refs(&target).replace('\\', "/");
        let trimmed = t.trim().trim_start_matches('/');
        // Never insert "" (a trailing `/` Target) — `ends_with("")` would mark every part.
        if trimmed.is_empty() {
            return false;
        }
        if !relationship_target_should_be_scanned_as_markup(trimmed, ty.as_deref()) {
            return false;
        }
        out.insert(trimmed.to_ascii_lowercase());
        if let Some(base) = trimmed.rsplit('/').next()
            && !base.is_empty()
        {
            out.insert(base.to_ascii_lowercase());
        }
        false
    });
}

/// Only officeDocument / worksheet / theme / … markup Targets — not image/font/binary media.
fn relationship_target_should_be_scanned_as_markup(target: &str, ty: Option<&str>) -> bool {
    if let Some(ty) = ty {
        let leaf = ty.rsplit('/').next().unwrap_or(ty).to_ascii_lowercase();
        if relationship_type_is_binary_or_non_markup(&leaf) {
            return false;
        }
    }
    let base = target.rsplit('/').next().unwrap_or(target).to_ascii_lowercase();
    if base.is_empty() {
        return false;
    }
    if name_has_binary_media_extension(&base) {
        return false;
    }
    // Markup extensions, or extensionless part names (e.g. Target="word/document").
    name_has_markup_extension(&base) || !base.contains('.')
}

fn relationship_type_is_binary_or_non_markup(type_leaf: &str) -> bool {
    matches!(
        type_leaf,
        "image"
            | "font"
            | "audio"
            | "video"
            | "movie"
            | "hyperlink"
            | "oleobject"
            | "oleobjectlink"
            | "package"
            | "control"
            | "activexcontrol"
            | "vbaproject"
            | "vbadata"
            | "printersettings"
            | "thumbnail"
            | "chartusershapes"
            | "media"
            | "afchunk"
            | "altchunk"
    ) || type_leaf.contains("activex")
}

fn name_has_binary_media_extension(name_lower: &str) -> bool {
    matches!(
        name_lower.rsplit('.').next().unwrap_or(""),
        "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "bmp"
            | "tif"
            | "tiff"
            | "emf"
            | "wmf"
            | "bin"
            | "exe"
            | "dll"
            | "so"
            | "dylib"
            | "ttf"
            | "otf"
            | "woff"
            | "woff2"
            | "mp3"
            | "mp4"
            | "wav"
            | "avi"
            | "mov"
            | "pdf"
            | "zip"
    )
}

/// OLE/ActiveX/VBA/HTML/MHT/SVG/nested Office packages — not only under `/embeddings/`.
fn part_is_unsafe_for_sidecar(name: &str) -> bool {
    // Normalize `\` so Windows-style ZIP names cannot bypass segment checks.
    let name_lower = name.to_ascii_lowercase().replace('\\', "/");
    let name = name_lower.trim_start_matches('/');
    if name.split('/').any(|seg| seg == "embeddings" || seg == "activex") {
        return true;
    }
    let base = name.rsplit('/').next().unwrap_or(name);
    if base.contains("oleobject") || base.contains("vbaproject") || base.contains("activex") || base.contains("afchunk") {
        return true;
    }
    name_lower.ends_with(".html")
        || name_lower.ends_with(".htm")
        || name_lower.ends_with(".mht")
        || name_lower.ends_with(".mhtml")
        || name_lower.ends_with(".svg")
        || name_has_nested_office_package_extension(&name_lower)
}

fn name_has_nested_office_package_extension(name_lower: &str) -> bool {
    matches!(
        name_lower.rsplit('.').next().unwrap_or(""),
        "docx" | "dotx" | "docm" | "dotm" | "xlsx" | "xlsm" | "xltx" | "xltm" | "pptx" | "pptm" | "potx" | "potm" | "ppsx" | "ppsm"
    )
}

/// Non-markup ZIP member that is itself an Office package (altChunk payload, etc.).
fn part_looks_like_nested_office_package(name_lower: &str, data: &[u8]) -> bool {
    if name_has_nested_office_package_extension(name_lower) {
        return true;
    }
    let base = name_lower.rsplit('/').next().unwrap_or(name_lower);
    if base.contains("afchunk") || base.contains("altchunk") {
        return true;
    }
    looks_like_ooxml_zip_bytes(data)
}

fn is_zip_local_or_eocd_signature(data: &[u8]) -> bool {
    data.starts_with(b"PK\x03\x04") || data.starts_with(b"PK\x05\x06") || data.starts_with(b"PK\x07\x08")
}

/// Cap how many ZIP entry names we inspect when sniffing nested OOXML.
const MAX_NESTED_ZIP_NAMES: usize = 512;

/// Nested PK part classification for the LibreOffice scrubber.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum NestedZipOpcScan {
    /// Central directory lists an OPC root — refuse.
    HasOpc,
    /// Central directory fully enumerated with no OPC roots — allow (not nested Office).
    ProvenNonOffice,
    /// Missing/decoy EOCD, truncated central dir, name cap, or incomplete local walk — refuse.
    Incomplete,
}

fn looks_like_ooxml_zip_bytes(data: &[u8]) -> bool {
    if data.len() < 4 || !is_zip_local_or_eocd_signature(data) {
        return false;
    }
    // Positive OPC hits from a successful inflate path still refuse immediately.
    let entries = read_zip(data);
    for (i, entry) in entries.iter().enumerate() {
        if i >= MAX_NESTED_ZIP_NAMES {
            return true;
        }
        if zip_entry_name_looks_like_opc_root(&entry.name) {
            return true;
        }
    }
    if entries.len() > MAX_NESTED_ZIP_NAMES {
        return true;
    }
    // Only "proven non-Office" may return false. Any incomplete central-directory parse
    // (decoy EOCD, data-descriptor-only local walk, cap) fails closed as nested Office.
    match zip_central_opc_scan(data) {
        NestedZipOpcScan::HasOpc | NestedZipOpcScan::Incomplete => true,
        NestedZipOpcScan::ProvenNonOffice => false,
    }
}

/// Fully parse the central directory. Local-header walks are never proof of non-Office.
fn zip_central_opc_scan(bytes: &[u8]) -> NestedZipOpcScan {
    let Some(eocd) = find_zip_eocd(bytes) else {
        return NestedZipOpcScan::Incomplete;
    };
    // EOCD must account for the entire trailing comment — reject decoy signatures that leave junk.
    let Some(comment_len) = u16_from_le(bytes, eocd.saturating_add(20)) else {
        return NestedZipOpcScan::Incomplete;
    };
    let eocd_end = eocd.saturating_add(22).saturating_add(usize::from(comment_len));
    if eocd_end != bytes.len() {
        return NestedZipOpcScan::Incomplete;
    }
    let Some(total) = u16_from_le(bytes, eocd.saturating_add(10)).map(usize::from) else {
        return NestedZipOpcScan::Incomplete;
    };
    let Some(central_size) = u32_from_le(bytes, eocd.saturating_add(12)).map(|n| n as usize) else {
        return NestedZipOpcScan::Incomplete;
    };
    let Some(central_off) = u32_from_le(bytes, eocd.saturating_add(16)).map(|n| n as usize) else {
        return NestedZipOpcScan::Incomplete;
    };
    if total == 0 || central_off >= bytes.len() {
        return NestedZipOpcScan::Incomplete;
    }
    if central_off.saturating_add(central_size) > bytes.len() {
        return NestedZipOpcScan::Incomplete;
    }
    if total > MAX_NESTED_ZIP_NAMES {
        return NestedZipOpcScan::Incomplete;
    }
    let mut at = central_off;
    let mut seen = 0usize;
    for _ in 0..total {
        if at.saturating_add(46) > bytes.len() {
            return NestedZipOpcScan::Incomplete;
        }
        if bytes.get(at..at.saturating_add(4)) != Some(&[0x50, 0x4b, 0x01, 0x02]) {
            return NestedZipOpcScan::Incomplete;
        }
        let Some(name_len) = u16_from_le(bytes, at.saturating_add(28)).map(usize::from) else {
            return NestedZipOpcScan::Incomplete;
        };
        let Some(extra_len) = u16_from_le(bytes, at.saturating_add(30)).map(usize::from) else {
            return NestedZipOpcScan::Incomplete;
        };
        let Some(comment_len) = u16_from_le(bytes, at.saturating_add(32)).map(usize::from) else {
            return NestedZipOpcScan::Incomplete;
        };
        let name_at = at.saturating_add(46);
        let next = name_at.saturating_add(name_len).saturating_add(extra_len).saturating_add(comment_len);
        if name_len > 1_024 || next > bytes.len() {
            return NestedZipOpcScan::Incomplete;
        }
        let Some(name_bytes) = bytes.get(name_at..name_at.saturating_add(name_len)) else {
            return NestedZipOpcScan::Incomplete;
        };
        let name = String::from_utf8_lossy(name_bytes);
        if zip_entry_name_looks_like_opc_root(&name) {
            return NestedZipOpcScan::HasOpc;
        }
        at = next;
        seen = seen.saturating_add(1);
    }
    if seen != total || at != central_off.saturating_add(central_size) {
        return NestedZipOpcScan::Incomplete;
    }
    NestedZipOpcScan::ProvenNonOffice
}

fn zip_entry_name_looks_like_opc_root(name: &str) -> bool {
    let lower = name.to_ascii_lowercase().replace('\\', "/");
    let trim = lower.trim_start_matches('/');
    trim == "[content_types].xml"
        || trim.starts_with("word/")
        || trim.starts_with("xl/")
        || trim.starts_with("ppt/")
        || trim == "_rels/.rels"
        || trim.starts_with("_rels/")
}

fn find_zip_eocd(bytes: &[u8]) -> Option<usize> {
    // EOCD is at least 22 bytes; comment may extend it. Scan from the end with a cap.
    let min = 22usize;
    if bytes.len() < min {
        return None;
    }
    let scan_from = bytes.len().saturating_sub(65_535 + min);
    let mut i = bytes.len().saturating_sub(min);
    while i >= scan_from {
        if bytes.get(i..i.saturating_add(4)) == Some(&[0x50, 0x4b, 0x05, 0x06]) {
            return Some(i);
        }
        if i == 0 {
            break;
        }
        i = i.saturating_sub(1);
    }
    None
}

fn u16_from_le(bytes: &[u8], at: usize) -> Option<u16> {
    let b = bytes.get(at..at.saturating_add(2))?;
    Some(u16::from_le_bytes([*b.first()?, *b.get(1)?]))
}

fn u32_from_le(bytes: &[u8], at: usize) -> Option<u32> {
    let b = bytes.get(at..at.saturating_add(4))?;
    Some(u32::from_le_bytes([*b.first()?, *b.get(1)?, *b.get(2)?, *b.get(3)?]))
}

/// `[Content_Types].xml` advertising nested Office packages (Default Extension or Override).
fn content_types_declare_nested_office_package(text: &str) -> bool {
    for_each_start_tag(text, |tag| {
        let local = local_element_name(tag);
        if local == "default" {
            if let Some(ext) = attr(tag, "Extension").or_else(|| attr(tag, "extension")) {
                let ext = decode_xml_char_refs(&ext).trim().to_ascii_lowercase();
                if name_has_nested_office_package_extension(&format!("x.{ext}")) {
                    return true;
                }
            }
            // Default may map a non-Office extension onto a package MIME type.
            if let Some(ct) = attr(tag, "ContentType").or_else(|| attr(tag, "contenttype")) {
                let ct = decode_xml_char_refs(&ct).to_ascii_lowercase();
                if content_type_is_nested_office_package(&ct) {
                    return true;
                }
            }
        }
        if local == "override" {
            if let Some(ct) = attr(tag, "ContentType").or_else(|| attr(tag, "contenttype")) {
                let ct = decode_xml_char_refs(&ct).to_ascii_lowercase();
                if content_type_is_nested_office_package(&ct) {
                    return true;
                }
            }
            if let Some(part) = attr(tag, "PartName").or_else(|| attr(tag, "partname")) {
                let part = decode_xml_char_refs(&part).to_ascii_lowercase().replace('\\', "/");
                if name_has_nested_office_package_extension(&part) || part.contains("afchunk") || part.contains("altchunk") {
                    return true;
                }
            }
        }
        false
    })
}

fn content_type_is_nested_office_package(ct: &str) -> bool {
    // Package-level types (not the host `*.main+xml` part) and explicit altChunk MIME.
    if ct.contains("afchunk") || ct.contains("altchunk") {
        return true;
    }
    let package_types = [
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.template",
        "application/vnd.ms-word.document.macroenabled.12",
        "application/vnd.ms-word.template.macroenabled.12",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.template",
        "application/vnd.ms-excel.sheet.macroenabled.12",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "application/vnd.openxmlformats-officedocument.presentationml.template",
        "application/vnd.ms-powerpoint.presentation.macroenabled.12",
    ];
    for pkg in package_types {
        if ct == pkg {
            return true;
        }
    }
    false
}

/// Relationship Type URIs that mean nested OLE / ActiveX / VBA / altChunk / embedded package.
fn rels_has_unsafe_ole_or_control_type(text: &str) -> bool {
    for_each_start_tag(text, |tag| {
        let lower = tag.to_ascii_lowercase();
        if !(lower.contains("<relationship") || lower.contains(":relationship")) {
            return false;
        }
        let Some(ty) = attr(tag, "Type") else {
            return false;
        };
        let ty = decode_xml_char_refs(&ty).to_ascii_lowercase();
        relationship_type_is_unsafe_ole_or_control(&ty)
    })
}

fn relationship_type_is_unsafe_ole_or_control(ty: &str) -> bool {
    // Match the OPC leaf name so Relationship xmlns URIs / mixed-case aFChunk are irrelevant.
    let ty_lower = ty.to_ascii_lowercase();
    let leaf = ty_lower.rsplit('/').next().unwrap_or(ty_lower.as_str());
    matches!(leaf, "oleobject" | "oleobjectlink" | "package" | "control" | "vbaproject" | "vbadata" | "activexcontrol" | "afchunk" | "altchunk")
        || ty_lower.contains("activex")
        || ty_lower.contains("afchunk")
        || ty_lower.contains("altchunk")
}

/// Field/DDE/WEBSERVICE content in element text, CDATA, and field-instruction attributes.
fn xml_has_unsafe_external_content(text: &str) -> bool {
    // Decode char refs so `&#87;EBSERVICE` / `&#68;DEAUTO` cannot bypass substring checks.
    let body = decode_xml_char_refs(&xml_character_data(text));
    if text_has_unique_external_field_markers(&body) || classic_excel_dde_formula(&body.to_ascii_uppercase()) {
        return true;
    }
    // Complex fields: LINK/DDE/… opcodes live in `w:instrText`, not in ordinary `w:t` prose.
    if field_instruction_element_text_is_unsafe(text) {
        return true;
    }
    // Word `w:fldSimple w:instr="…"`, Excel formula attrs, etc.
    field_instruction_attrs_are_unsafe(text)
}

/// Cap nested `w:fldChar` depth so hostile markup cannot grow the stack without bound.
const MAX_FIELD_NESTING: usize = 64;

/// True when `w:instrText` (or similar) element text carries external field opcodes.
///
/// Adjacent runs inside one complex field are concatenated with no inserted spaces
/// (so `LI`+`NK` still matches). A stack of buffers tracks nesting: `begin` pushes,
/// `end` pops/checks, `separate` clears only the current depth — so an inner field
/// cannot discard an outer prefix (`LI` … nested PAGE … `NK` still yields `LINK`).
fn field_instruction_element_text_is_unsafe(xml: &str) -> bool {
    // Index 0 is the root buffer for instrText outside any fldChar / after pop-to-root.
    let mut stack: Vec<String> = vec![String::new()];
    let mut rest = xml;
    while let Some(lt) = rest.find('<') {
        let after = rest.get(lt..).unwrap_or_default();
        if after.starts_with("<!--") {
            let end = after.find("-->").map(|i| i.saturating_add(3)).unwrap_or(after.len());
            rest = after.get(end..).unwrap_or_default();
            continue;
        }
        if after.starts_with("<?") {
            let end = after.find("?>").map(|i| i.saturating_add(2)).unwrap_or(after.len());
            rest = after.get(end..).unwrap_or_default();
            continue;
        }
        if after.starts_with("<![CDATA[") {
            let end = after.find("]]>").map(|i| i.saturating_add(3)).unwrap_or(after.len());
            rest = after.get(end..).unwrap_or_default();
            continue;
        }
        if after.starts_with("</") {
            let end = after.find('>').map(|i| i.saturating_add(1)).unwrap_or(after.len());
            rest = after.get(end..).unwrap_or_default();
            continue;
        }
        if after.starts_with("<!") {
            return true;
        }
        let Some(tag_end) = end_of_start_tag(after) else {
            return true;
        };
        let tag = after.get(..tag_end).unwrap_or_default();
        if is_fld_char_element_start(tag) {
            if apply_fld_char_to_instr_stack(&mut stack, fld_char_type(tag)) {
                return true;
            }
            rest = after.get(tag_end..).unwrap_or_default();
            continue;
        }
        if is_field_instruction_element_start(tag) {
            if is_self_closing_start(tag) {
                rest = after.get(tag_end..).unwrap_or_default();
                continue;
            }
            let following = after.get(tag_end..).unwrap_or_default();
            match split_field_instruction_element_body(following) {
                Some((inner, next)) => {
                    // Within one field, OOXML concatenates runs with no inserted whitespace.
                    if let Some(top) = stack.last_mut() {
                        top.push_str(&decode_xml_char_refs(&xml_character_data(inner)));
                    }
                    rest = next;
                    continue;
                }
                None => {
                    // Unclosed instrText — treat remainder as instruction text (fail closed).
                    if let Some(top) = stack.last_mut() {
                        top.push_str(&decode_xml_char_refs(&xml_character_data(following)));
                    }
                    break;
                }
            }
        }
        rest = after.get(tag_end..).unwrap_or_default();
    }
    stack.iter().any(|instr| field_instruction_buffer_is_unsafe(instr))
}

/// Apply a `w:fldChar` to the nesting stack. Returns true when an unsafe instruction is found.
fn apply_fld_char_to_instr_stack(stack: &mut Vec<String>, kind: FldCharType) -> bool {
    match kind {
        FldCharType::Begin => {
            if stack.len() >= MAX_FIELD_NESTING {
                // Fail closed: hostile nesting deeper than we track.
                return true;
            }
            stack.push(String::new());
            false
        }
        FldCharType::Separate => {
            // Instruction ends; keep the field frame for the result region.
            let unsafe_now = stack.last().is_some_and(|s| field_instruction_buffer_is_unsafe(s));
            if let Some(top) = stack.last_mut() {
                top.clear();
            }
            unsafe_now
        }
        FldCharType::End => {
            let unsafe_now = stack.last().is_some_and(|s| field_instruction_buffer_is_unsafe(s));
            if stack.len() > 1 {
                stack.pop();
            } else if let Some(top) = stack.last_mut() {
                top.clear();
            }
            unsafe_now
        }
        FldCharType::Unknown => {
            // Unrecognized fldCharType cannot be applied safely — fail closed.
            true
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FldCharType {
    Begin,
    Separate,
    End,
    Unknown,
}

fn fld_char_type(tag: &str) -> FldCharType {
    let raw = attr(tag, "fldCharType").or_else(|| attr(tag, "w:fldCharType")).map(|v| decode_xml_char_refs(&v)).unwrap_or_default();
    match raw.trim().to_ascii_lowercase().as_str() {
        "begin" => FldCharType::Begin,
        "separate" => FldCharType::Separate,
        "end" => FldCharType::End,
        _ => FldCharType::Unknown,
    }
}

fn field_instruction_buffer_is_unsafe(instr: &str) -> bool {
    !instr.is_empty() && field_instruction_value_is_unsafe(instr)
}

fn local_element_name(tag: &str) -> String {
    let lower = tag.to_ascii_lowercase();
    let after_lt = lower.strip_prefix('<').unwrap_or(lower.as_str());
    let name_end = after_lt.find(|c: char| c.is_whitespace() || c == '/' || c == '>').unwrap_or(after_lt.len());
    let qname = after_lt.get(..name_end).unwrap_or("");
    qname.rsplit(':').next().unwrap_or(qname).to_owned()
}

fn is_field_instruction_element_start(tag: &str) -> bool {
    local_element_name(tag) == "instrtext"
}

fn is_fld_char_element_start(tag: &str) -> bool {
    local_element_name(tag) == "fldchar"
}

/// Body of an `instrText` element and the remainder after its end tag.
fn split_field_instruction_element_body(following: &str) -> Option<(&str, &str)> {
    let lower = following.to_ascii_lowercase();
    let mut search = 0usize;
    while let Some(rel) = lower.get(search..)?.find("instrtext") {
        let abs = search.saturating_add(rel);
        let before = following.get(..abs).unwrap_or_default();
        let Some(lt) = before.rfind("</") else {
            search = abs.saturating_add(9);
            continue;
        };
        let between = before.get(lt.saturating_add(2)..).unwrap_or_default();
        let prefix_ok = between.is_empty()
            || (between.ends_with(':')
                && between
                    .get(..between.len().saturating_sub(1))
                    .unwrap_or_default()
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')));
        if !prefix_ok {
            search = abs.saturating_add(9);
            continue;
        }
        let after_name = following.get(abs.saturating_add("instrtext".len())..)?;
        if let Some(gt) = after_name.find('>') {
            let end = abs.saturating_add("instrtext".len()).saturating_add(gt).saturating_add(1);
            return Some((following.get(..lt)?, following.get(end..)?));
        }
        search = abs.saturating_add(9);
    }
    None
}

/// Markers that are field/formula names, not ordinary English prose.
fn text_has_unique_external_field_markers(text: &str) -> bool {
    let upper = text.to_ascii_uppercase();
    upper.contains("WEBSERVICE")
        || upper.contains("INCLUDETEXT")
        || upper.contains("INCLUDEPICTURE")
        || upper.contains("DDEAUTO")
        || upper.contains("DDE(")
        || upper.contains("|DDE")
}

/// Scan `instr` / formula attribute values for external field instructions (fldSimple, etc.).
fn field_instruction_attrs_are_unsafe(xml: &str) -> bool {
    for_each_start_tag(xml, |tag| {
        let mut rest = tag;
        while let Some((eq_at, quote)) = find_next_attr_assignment(rest) {
            let name = attr_name_before(rest, eq_at).to_ascii_lowercase();
            let after_eq = rest.get(eq_at..).unwrap_or_default();
            let value_start = after_eq.find(quote).map(|i| i.saturating_add(1)).unwrap_or(1);
            let body = after_eq.get(value_start..).unwrap_or_default();
            let Some(end) = body.find(quote) else {
                return true;
            };
            let raw = body.get(..end).unwrap_or_default();
            let decoded = decode_xml_char_refs(raw);
            if is_field_instruction_attr(&name) && field_instruction_value_is_unsafe(&decoded) {
                return true;
            }
            rest = body.get(end.saturating_add(1)..).unwrap_or_default();
        }
        false
    })
}

fn is_field_instruction_attr(name: &str) -> bool {
    name == "instr" || name.ends_with(":instr") || name == "w:instr" || name == "formula" || name.ends_with(":formula")
}

fn field_instruction_value_is_unsafe(value: &str) -> bool {
    let upper = value.to_ascii_uppercase();
    if text_has_unique_external_field_markers(value) || classic_excel_dde_formula(&upper) {
        return true;
    }
    // Scoped to instruction attrs only — LINK/IMPORT/DDE/HYPERLINK here are field opcodes.
    field_name_token(&upper, "DDE") || field_name_token(&upper, "LINK") || field_name_token(&upper, "IMPORT") || field_name_token(&upper, "HYPERLINK")
}

/// Refuse DOCTYPE/ENTITY, dangerous PIs, and unclosed tags (fail closed for XXE / scrub skips).
fn xml_has_unsafe_markup(xml: &str) -> bool {
    let mut rest = xml;
    while let Some(lt) = rest.find('<') {
        let after = rest.get(lt..).unwrap_or_default();
        if after.starts_with("<!--") {
            let end = after.find("-->").map(|i| i.saturating_add(3)).unwrap_or(after.len());
            if end == after.len() && !after.contains("-->") {
                return true;
            }
            rest = after.get(end..).unwrap_or_default();
            continue;
        }
        if after.starts_with("<?") {
            let end = after.find("?>").map(|i| i.saturating_add(2)).unwrap_or(after.len());
            if end == after.len() && !after.contains("?>") {
                return true;
            }
            let pi = after.get(..end).unwrap_or_default();
            if processing_instruction_is_unsafe(pi) {
                return true;
            }
            rest = after.get(end..).unwrap_or_default();
            continue;
        }
        if after.starts_with("<![CDATA[") {
            let end = after.find("]]>").map(|i| i.saturating_add(3)).unwrap_or(after.len());
            if end == after.len() && !after.contains("]]>") {
                return true;
            }
            rest = after.get(end..).unwrap_or_default();
            continue;
        }
        if after.starts_with("<!") {
            // DOCTYPE / ENTITY / conditional sections — refuse (external subset / XXE).
            return true;
        }
        if after.starts_with("</") {
            let end = after.find('>').map(|i| i.saturating_add(1)).unwrap_or(after.len());
            if end == after.len() && !after.contains('>') {
                return true;
            }
            rest = after.get(end..).unwrap_or_default();
            continue;
        }
        let Some(end) = end_of_start_tag(after) else {
            return true;
        };
        rest = after.get(end..).unwrap_or_default();
    }
    false
}

fn processing_instruction_is_unsafe(pi: &str) -> bool {
    let lower = pi.to_ascii_lowercase();
    // Keep the XML declaration; refuse stylesheet and any PI with an external reference.
    if lower.starts_with("<?xml") && !lower.starts_with("<?xml-stylesheet") {
        let after_xml = lower.get(5..).unwrap_or_default();
        if after_xml.starts_with(|c: char| c.is_whitespace() || c == '?') {
            return false;
        }
    }
    if lower.starts_with("<?xml-stylesheet") {
        return true;
    }
    lower.contains("href=") || lower.contains("file:") || lower.contains("http:") || lower.contains("https:")
}

/// Concatenate character data and CDATA so tag names like `w:hyperlink` are not scanned.
fn xml_character_data(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    while let Some(lt) = rest.find('<') {
        out.push_str(rest.get(..lt).unwrap_or_default());
        let after = rest.get(lt..).unwrap_or_default();
        if after.starts_with("<!--") {
            let end = after.find("-->").map(|i| i.saturating_add(3)).unwrap_or(after.len());
            rest = after.get(end..).unwrap_or_default();
            continue;
        }
        if after.starts_with("<?") {
            let end = after.find("?>").map(|i| i.saturating_add(2)).unwrap_or(after.len());
            rest = after.get(end..).unwrap_or_default();
            continue;
        }
        if after.starts_with("<![CDATA[") {
            let start = "<![CDATA[".len();
            let body = after.get(start..).unwrap_or_default();
            if let Some(end) = body.find("]]>") {
                out.push_str(body.get(..end).unwrap_or_default());
                rest = body.get(end.saturating_add(3)..).unwrap_or_default();
            } else {
                out.push_str(body);
                return out;
            }
            continue;
        }
        let end = after.find('>').map(|i| i.saturating_add(1)).unwrap_or(after.len());
        rest = after.get(end..).unwrap_or_default();
    }
    out.push_str(rest);
    out
}

/// Word field instruction token (` DDE `, start-of-string `LINK `, etc.).
fn field_name_token(upper: &str, name: &str) -> bool {
    let bytes = upper.as_bytes();
    let needle = name.as_bytes();
    if needle.is_empty() {
        return false;
    }
    let mut i = 0usize;
    while let Some(rest) = bytes.get(i..) {
        let Some(rel) = rest.windows(needle.len()).position(|w| w == needle) else {
            return false;
        };
        let at = i.saturating_add(rel);
        let before_ok = at == 0 || bytes.get(at.saturating_sub(1)).is_some_and(|b| !b.is_ascii_alphanumeric());
        let after = at.saturating_add(needle.len());
        let after_ok = bytes.get(after).is_none_or(|b| !b.is_ascii_alphanumeric());
        if before_ok && after_ok {
            return true;
        }
        i = at.saturating_add(1);
    }
    false
}

/// Classic Excel DDE: `CMD|'/C …'!A0` / `APP|topic!item`. Checks every `|`, not only the first.
fn classic_excel_dde_formula(upper: &str) -> bool {
    let bytes = upper.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = upper.get(from..).and_then(|rest| rest.find('|')) {
        let pipe = from.saturating_add(rel);
        let before = upper.get(..pipe).unwrap_or_default();
        let after = upper.get(pipe.saturating_add(1)..).unwrap_or_default();
        if after.contains('!') {
            let app = before.rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).next().unwrap_or_default();
            if !app.is_empty()
                && app.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && (after.starts_with('\'') || after.starts_with('"') || after.starts_with(|c: char| c.is_ascii_alphanumeric()))
            {
                return true;
            }
        }
        from = pipe.saturating_add(1);
        if from >= bytes.len() {
            break;
        }
    }
    false
}

/// True when scrubbed XML still has external link attributes inside tags.
fn package_text_still_dangerous(text: &str) -> bool {
    if xml_has_unsafe_markup(text) {
        return true;
    }
    for_each_start_tag(text, |tag| {
        if relationship_element_still_external(tag) {
            return true;
        }
        let mut rest = tag;
        while let Some((eq_at, quote)) = find_next_attr_assignment(rest) {
            let name = attr_name_before(rest, eq_at).to_ascii_lowercase();
            let after_eq = rest.get(eq_at..).unwrap_or_default();
            let value_start = after_eq.find(quote).map(|i| i + 1).unwrap_or(1);
            let body = after_eq.get(value_start..).unwrap_or_default();
            let Some(end) = body.find(quote) else {
                return true;
            };
            let value = decode_xml_char_refs(body.get(..end).unwrap_or_default());
            if attr_value_is_dangerous(&name, &value) {
                return true;
            }
            rest = body.get(end + 1..).unwrap_or_default();
        }
        false
    })
}

fn relationship_element_still_external(tag: &str) -> bool {
    let lower = tag.to_ascii_lowercase();
    if !(lower.contains("<relationship") || lower.contains(":relationship")) {
        return false;
    }
    if let Some(mode) = attr(tag, "TargetMode")
        && decode_xml_char_refs(&mode).eq_ignore_ascii_case("External")
    {
        return true;
    }
    if let Some(target) = attr(tag, "Target") {
        return target_is_external(&decode_xml_char_refs(&target));
    }
    false
}

fn attr_value_is_dangerous(name: &str, value: &str) -> bool {
    if is_preserved_attr(name) {
        return false;
    }
    if name == "targetmode" {
        return value.eq_ignore_ascii_case("External");
    }
    // Relationship Target allows package-relative `../`; document href/src do not.
    if name == "target" || name.ends_with(":target") {
        return target_is_external(value);
    }
    if is_linkish_attr(name) {
        return href_is_external(value);
    }
    // Word fldSimple `w:instr` and similar carry field opcodes, not just URL schemes.
    if is_field_instruction_attr(name) {
        return field_instruction_value_is_unsafe(value);
    }
    // Non-link attrs: only scheme/UNC/drive filesystem URLs (not OPC PartName paths).
    // Case-fold so `FILE:` / `SmB:` cannot bypass scrubbing.
    filesystem_scheme_or_drive(&value.to_ascii_lowercase())
}

fn is_linkish_attr(name: &str) -> bool {
    name == "href" || name.ends_with(":href") || name == "src" || name.ends_with(":src")
}

fn is_xmlns_attr(name: &str) -> bool {
    name == "xmlns" || name.starts_with("xmlns:")
}

fn is_preserved_attr(name: &str) -> bool {
    is_xmlns_attr(name) || name == "partname" || name == "contenttype" || name == "extension"
}

fn http_url(value: &str) -> bool {
    let lower = value.trim().to_ascii_lowercase();
    lower.starts_with("http:") || lower.starts_with("https:")
}

/// Walk start tags only (skip text, comments, safe PIs, end tags). Returns true if `f` ever returns true.
/// DOCTYPE/ENTITY/dangerous PIs/unclosed tags are treated as dangerous (return true).
fn for_each_start_tag(xml: &str, mut f: impl FnMut(&str) -> bool) -> bool {
    if xml_has_unsafe_markup(xml) {
        return true;
    }
    let mut rest = xml;
    while let Some(lt) = rest.find('<') {
        let after = rest.get(lt..).unwrap_or_default();
        if after.starts_with("<!--") {
            let end = after.find("-->").map(|i| i + 3).unwrap_or(after.len());
            rest = after.get(end..).unwrap_or_default();
            continue;
        }
        if after.starts_with("<?") {
            let end = after.find("?>").map(|i| i + 2).unwrap_or(after.len());
            rest = after.get(end..).unwrap_or_default();
            continue;
        }
        if after.starts_with("<![CDATA[") {
            let end = after.find("]]>").map(|i| i + 3).unwrap_or(after.len());
            rest = after.get(end..).unwrap_or_default();
            continue;
        }
        if after.starts_with("</") {
            let end = after.find('>').map(|i| i + 1).unwrap_or(after.len());
            rest = after.get(end..).unwrap_or_default();
            continue;
        }
        let Some(end) = end_of_start_tag(after) else {
            return true;
        };
        let tag = after.get(..end).unwrap_or_default();
        if f(tag) {
            return true;
        }
        rest = after.get(end..).unwrap_or_default();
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
                // Malformed remainder: drop everything from here (do not append `rest`).
                return out;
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

/// Start of a `Relationship` / `prefix:Relationship` element.
fn find_relationship_element_start(rest: &str) -> Option<usize> {
    let mut search = rest;
    let mut base = 0usize;
    while let Some(at) = search.find("Relationship") {
        let abs = base.saturating_add(at);
        let before = rest.get(..abs).unwrap_or_default();
        let tag_start = if before.ends_with('<') {
            abs.saturating_sub(1)
        } else if let Some(colon_at) = before.rfind(':') {
            let prefix = before.get(colon_at + 1..).unwrap_or_default();
            if !prefix.is_empty() {
                base = abs.saturating_add(12);
                search = rest.get(base..).unwrap_or_default();
                continue;
            }
            let head = before.get(..colon_at).unwrap_or_default();
            let Some(lt) = head.rfind('<') else {
                base = abs.saturating_add(12);
                search = rest.get(base..).unwrap_or_default();
                continue;
            };
            let name = head.get(lt + 1..).unwrap_or_default();
            if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.') {
                base = abs.saturating_add(12);
                search = rest.get(base..).unwrap_or_default();
                continue;
            }
            lt
        } else {
            base = abs.saturating_add(12);
            search = rest.get(base..).unwrap_or_default();
            continue;
        };
        let after = rest.get(abs.saturating_add("Relationship".len())..).unwrap_or_default();
        if after.starts_with(|c: char| c.is_whitespace()) || after.starts_with('/') || after.starts_with('>') {
            return Some(tag_start);
        }
        base = abs.saturating_add("Relationship".len());
        search = rest.get(base..).unwrap_or_default();
    }
    None
}

fn split_relationship_element(from: &str) -> Option<(&str, &str)> {
    let end_start = end_of_start_tag(from)?;
    let head = from.get(..end_start)?;
    if is_self_closing_start(head) {
        return Some((head, from.get(end_start..)?));
    }
    // Find `</…Relationship…>` allowing an optional namespace prefix.
    let mut search_from = end_start;
    while let Some(rel_at) = from.get(search_from..)?.find("Relationship") {
        let abs = search_from.saturating_add(rel_at);
        let before = from.get(..abs).unwrap_or_default();
        if let Some(lt) = before.rfind("</") {
            let between = before.get(lt + 2..).unwrap_or_default();
            let prefix_ok = between.is_empty()
                || (between.ends_with(':')
                    && between
                        .get(..between.len().saturating_sub(1))
                        .unwrap_or_default()
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')));
            if prefix_ok {
                let after = from.get(abs + "Relationship".len()..)?;
                if let Some(gt) = after.find('>') {
                    let end = abs.saturating_add("Relationship".len()).saturating_add(gt).saturating_add(1);
                    return Some((from.get(..end)?, from.get(end..)?));
                }
            }
        }
        search_from = abs.saturating_add("Relationship".len());
    }
    None
}

fn is_self_closing_start(head: &str) -> bool {
    let mut in_quote: Option<char> = None;
    let bytes = head.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let c = *bytes.get(i).unwrap_or(&0) as char;
        if let Some(q) = in_quote {
            if c == q {
                in_quote = None;
            }
            i = i.saturating_add(1);
            continue;
        }
        match c {
            '"' | '\'' => {
                in_quote = Some(c);
                i = i.saturating_add(1);
            }
            '/' if bytes.get(i + 1) == Some(&b'>') => return true,
            _ => i = i.saturating_add(1),
        }
    }
    false
}

/// Index just past the end of the start tag, respecting quotes (so `/>` inside values is ignored).
fn end_of_start_tag(from: &str) -> Option<usize> {
    let mut in_quote: Option<char> = None;
    let bytes = from.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let c = *bytes.get(i)? as char;
        if let Some(q) = in_quote {
            if c == q {
                in_quote = None;
            }
            i = i.saturating_add(1);
            continue;
        }
        match c {
            '"' | '\'' => {
                in_quote = Some(c);
                i = i.saturating_add(1);
            }
            '/' if bytes.get(i + 1) == Some(&b'>') => return Some(i.saturating_add(2)),
            '>' => return Some(i.saturating_add(1)),
            _ => i = i.saturating_add(1),
        }
    }
    None
}

fn relationship_is_external(elem: &str) -> bool {
    if let Some(mode) = attr(elem, "TargetMode")
        && decode_xml_char_refs(&mode).eq_ignore_ascii_case("External")
    {
        return true;
    }
    let Some(target) = attr(elem, "Target") else {
        return false;
    };
    target_is_external(&decode_xml_char_refs(&target))
}

/// External Target for `.rels`: URL schemes / UNC / drive letters, or absolute paths that are not OPC parts.
/// Package-relative `../` and OPC root paths like `/ppt/slides/slide1.xml` are kept.
fn target_is_external(target: &str) -> bool {
    let t = target.trim();
    if t.is_empty() {
        return false;
    }
    let lower = t.to_ascii_lowercase();
    if filesystem_scheme_or_drive(&lower) || http_url(&lower) || lower.contains("://") {
        return true;
    }
    if lower.starts_with('/') && !is_opc_package_path(&lower) {
        return true;
    }
    false
}

/// `href`/`src` external check: schemes, UNC, drive, non-OPC absolute paths, or `..` segments.
fn href_is_external(value: &str) -> bool {
    let lower = value.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    if http_url(&lower) || filesystem_scheme_or_drive(&lower) {
        return true;
    }
    if lower.starts_with('/') && !is_opc_package_path(&lower) {
        return true;
    }
    // Parent segments in document hrefs are not reliable package refs — fail closed.
    lower.split(['/', '\\']).any(|seg| seg == "..")
}

fn filesystem_scheme_or_drive(value: &str) -> bool {
    let lower = value.trim().to_ascii_lowercase();
    // Do not treat generic `http(s)://` here — OOXML `Type` / `ContentType` / `xmlns` use those.
    if lower.starts_with("file:")
        || lower.starts_with("smb:")
        || lower.starts_with("ftp:")
        || lower.starts_with("mailto:")
        || lower.starts_with("\\\\")
        || lower.starts_with("//")
    {
        return true;
    }
    let bytes = lower.as_bytes();
    bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && (bytes[2] == b'\\' || bytes[2] == b'/')
}

/// OPC part names (`/word/...`, `/ppt/...`) — legal leading `/`, not host filesystem paths.
fn is_opc_package_path(path: &str) -> bool {
    // Treat `\` like `/` so `/word\..\..\etc\passwd` is not accepted as OPC.
    let lower = path.trim().to_ascii_lowercase().replace('\\', "/");
    if !lower.starts_with('/') || lower.contains("://") {
        return false;
    }
    if lower.split('/').any(|seg| seg == "..") {
        return false;
    }
    let first = lower.trim_start_matches('/').split('/').next().unwrap_or("");
    matches!(
        first,
        "word"
            | "ppt"
            | "xl"
            | "docprops"
            | "_rels"
            | "customxml"
            | "theme"
            | "media"
            | "embeddings"
            | "drawings"
            | "slidelayouts"
            | "slidemasters"
            | "notemasters"
            | "noteslides"
            | "handoutmasters"
            | "charts"
            | "diagrams"
            | "glossaries"
            | "tags"
            | "people"
            | "comments"
            | "threadedcomments"
            | "webextensions"
            | "ctrlprops"
            | "printersettings"
            | "jsa"
    )
}

fn scrub_xml_external_urls(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    while let Some(lt) = rest.find('<') {
        out.push_str(rest.get(..lt).unwrap_or_default());
        let after = rest.get(lt..).unwrap_or_default();
        if after.starts_with("<!--") {
            let end = after.find("-->").map(|i| i + 3).unwrap_or(after.len());
            out.push_str(after.get(..end).unwrap_or_default());
            rest = after.get(end..).unwrap_or_default();
            continue;
        }
        if after.starts_with("<?") {
            let end = after.find("?>").map(|i| i + 2).unwrap_or(after.len());
            out.push_str(after.get(..end).unwrap_or_default());
            rest = after.get(end..).unwrap_or_default();
            continue;
        }
        if after.starts_with("<![CDATA[") {
            let end = after.find("]]>").map(|i| i + 3).unwrap_or(after.len());
            out.push_str(after.get(..end).unwrap_or_default());
            rest = after.get(end..).unwrap_or_default();
            continue;
        }
        if after.starts_with("</") {
            let end = after.find('>').map(|i| i + 1).unwrap_or(after.len());
            out.push_str(after.get(..end).unwrap_or_default());
            rest = after.get(end..).unwrap_or_default();
            continue;
        }
        if after.starts_with("<!") {
            // Caller should have refused via `xml_has_unsafe_markup`; drop the rest.
            return out;
        }
        let Some(end) = end_of_start_tag(after) else {
            // Unclosed start tag: do not append the remainder (fail closed).
            return out;
        };
        let tag = after.get(..end).unwrap_or_default();
        out.push_str(&scrub_attrs_in_start_tag(tag));
        rest = after.get(end..).unwrap_or_default();
    }
    out.push_str(rest);
    out
}

fn scrub_attrs_in_start_tag(tag: &str) -> String {
    let mut out = String::with_capacity(tag.len());
    let mut rest = tag;
    while let Some((eq_at, quote)) = find_next_attr_assignment(rest) {
        let name = attr_name_before(rest, eq_at);
        let after = rest.get(eq_at..).unwrap_or_default();
        let Some(qpos) = after.find(quote) else {
            out.push_str(rest);
            return out;
        };
        let body = after.get(qpos + 1..).unwrap_or_default();
        let Some(end) = body.find(quote) else {
            out.push_str(rest);
            return out;
        };
        let raw_value = body.get(..end).unwrap_or_default();
        let decoded = decode_xml_char_refs(raw_value);
        out.push_str(rest.get(..eq_at.saturating_add(qpos).saturating_add(1)).unwrap_or_default());
        let name_l = name.to_ascii_lowercase();
        if !attr_value_is_dangerous(&name_l, &decoded) {
            out.push_str(raw_value);
        }
        out.push(quote);
        rest = body.get(end + 1..).unwrap_or_default();
    }
    out.push_str(rest);
    out
}

/// Next `=` that begins a quoted attribute value inside a start tag fragment.
fn find_next_attr_assignment(rest: &str) -> Option<(usize, char)> {
    let mut i = 0usize;
    while i < rest.len() {
        let eq_rel = rest.get(i..)?.find('=')?;
        let eq_at = i.saturating_add(eq_rel);
        let after = rest.get(eq_at + 1..).unwrap_or_default().trim_start();
        let quote = after.chars().next()?;
        if (quote == '"' || quote == '\'') && !attr_name_before(rest, eq_at).is_empty() {
            return Some((eq_at, quote));
        }
        i = eq_at.saturating_add(1);
    }
    None
}

fn attr_name_before(rest: &str, eq_at: usize) -> &str {
    let before = rest.get(..eq_at).unwrap_or_default();
    let trimmed = before.trim_end_matches(|c: char| c.is_whitespace());
    let start = trimmed.rfind(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'))).map(|i| i + 1).unwrap_or(0);
    trimmed.get(start..).unwrap_or_default()
}

/// Decode `&#…;`, `&#x…;`, and the five built-in XML entities in attribute values.
fn decode_xml_char_refs(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(rest.get(..amp).unwrap_or_default());
        let after = rest.get(amp..).unwrap_or_default();
        if let Some(semi) = after.find(';') {
            let entity = after.get(..semi + 1).unwrap_or_default();
            if let Some(ch) = decode_one_entity(entity) {
                out.push(ch);
                rest = after.get(semi + 1..).unwrap_or_default();
                continue;
            }
        }
        out.push('&');
        rest = after.get(1..).unwrap_or_default();
    }
    out.push_str(rest);
    out
}

fn decode_one_entity(entity: &str) -> Option<char> {
    match entity {
        "&amp;" => Some('&'),
        "&lt;" => Some('<'),
        "&gt;" => Some('>'),
        "&quot;" => Some('"'),
        "&apos;" => Some('\''),
        _ if entity.starts_with("&#x") || entity.starts_with("&#X") => {
            let hex = entity.get(3..entity.len().saturating_sub(1))?;
            let code = u32::from_str_radix(hex, 16).ok()?;
            char::from_u32(code)
        }
        _ if entity.starts_with("&#") => {
            let num = entity.get(2..entity.len().saturating_sub(1))?;
            let code = num.parse::<u32>().ok()?;
            char::from_u32(code)
        }
        _ => None,
    }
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
    let mut search = chunk;
    let mut base = 0usize;
    while let Some(at) = search.find(name) {
        let abs = base.saturating_add(at);
        let before_ok = abs == 0 || chunk.as_bytes().get(abs.saturating_sub(1)).is_some_and(|b| b.is_ascii_whitespace() || *b == b'<' || *b == b':');
        let after_name = chunk.get(abs + name.len()..)?;
        if before_ok {
            let trimmed = after_name.trim_start_matches(|c: char| c.is_whitespace());
            if let Some(rest) = trimmed.strip_prefix('=') {
                let rest = rest.trim_start_matches(|c: char| c.is_whitespace());
                let quote = rest.chars().next()?;
                if quote == '"' || quote == '\'' {
                    let body = rest.get(1..)?;
                    let end = body.find(quote)?;
                    return Some(body.get(..end)?.to_string());
                }
            }
        }
        base = abs.saturating_add(name.len());
        search = chunk.get(base..).unwrap_or_default();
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
    fn body_text_mentioning_file_is_not_treated_as_dangerous() {
        // Fail-closed checks are attribute-scoped; prose like "see file: notes" must not reject.
        let xml = r#"<w:t>Please open the profile: settings and the file: notes.docx</w:t>"#;
        assert!(!package_text_still_dangerous(xml), "{xml}");
        let with_entity = r#"<w:t>He said &quot;file:///etc/passwd&quot; as a joke</w:t>"#;
        assert!(!package_text_still_dangerous(with_entity), "{with_entity}");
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
        assert!(SCRUBBABLE_EXTENSIONS.contains(&"pptx"));
        assert!(!SCRUBBABLE_EXTENSIONS.contains(&"doc"));
        assert!(!SCRUBBABLE_EXTENSIONS.contains(&"xls"));
        assert!(!SCRUBBABLE_EXTENSIONS.contains(&"ppt"));
        assert!(!SCRUBBABLE_EXTENSIONS.contains(&"odt"));
    }

    #[test]
    fn target_is_external_detects_schemes_and_host_paths_not_opc() {
        assert!(target_is_external("file:///etc/passwd"));
        assert!(target_is_external("https://evil.example/x"));
        assert!(target_is_external(r"C:\Windows\system32\cmd.exe"));
        assert!(target_is_external("/etc/passwd"));
        assert!(target_is_external(r"\\server\share\file"));
        // Package-relative targets (including .. and OPC root paths) are kept.
        assert!(!target_is_external("../slideLayouts/slideLayout1.xml"));
        assert!(!target_is_external("/ppt/slides/slide1.xml"));
        assert!(!target_is_external("/word/media/image1.png"));
        assert!(!target_is_external("media/image1.png"));
        assert!(href_is_external("/etc/passwd"));
        assert!(href_is_external("../escape.bin"));
        assert!(href_is_external("https://evil.example/x"));
        assert!(!href_is_external("Pictures/image.png"));
        assert!(filesystem_scheme_or_drive("file:///tmp/x"));
        assert!(filesystem_scheme_or_drive(r"c:\tmp\x"));
        assert!(!filesystem_scheme_or_drive("/word/document.xml"));
        assert!(!filesystem_scheme_or_drive("Pictures/image.png"));
        assert!(!attr_value_is_dangerous("partname", "/word/document.xml"));
        assert!(attr_value_is_dangerous("href", "/etc/passwd"));
    }

    #[test]
    fn scrub_preserves_content_types_and_package_relative_rels() {
        let types = r#"<?xml version="1.0"?><Types>
<Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
<Override PartName="/ppt/slides/slide1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slide+xml"/>
</Types>"#;
        let scrubbed_types = scrub_xml_external_urls(types);
        assert!(scrubbed_types.contains("PartName=\"/word/document.xml\""), "{scrubbed_types}");
        assert!(scrubbed_types.contains("PartName=\"/ppt/slides/slide1.xml\""), "{scrubbed_types}");
        assert!(!package_text_still_dangerous(&scrubbed_types), "{scrubbed_types}");

        let rels = r#"<?xml version="1.0"?>
<Relationships>
<Relationship Id="rId1" Type="http://example/slideLayout" Target="../slideLayouts/slideLayout1.xml"/>
<Relationship Id="rId2" Type="http://example/theme" Target="/ppt/theme/theme1.xml"/>
<Relationship Id="rId3" Type="http://example/media" Target="../media/image1.png"/>
</Relationships>"#;
        let scrubbed = scrub_rels_xml(rels);
        assert!(scrubbed.contains("../slideLayouts/slideLayout1.xml"), "{scrubbed}");
        assert!(scrubbed.contains("/ppt/theme/theme1.xml"), "{scrubbed}");
        assert!(scrubbed.contains("../media/image1.png"), "{scrubbed}");
        assert!(!package_text_still_dangerous(&scrubbed), "{scrubbed}");
    }

    #[test]
    fn scrub_ignores_equals_quotes_in_text_when_finding_attrs() {
        // Quotes in text must not make the scrubber skip a later external href.
        let xml = r#"<w:t>He said = "hello"</w:t><a href="file:///etc/passwd"/>"#;
        let scrubbed = scrub_xml_external_urls(xml);
        assert!(scrubbed.contains("He said = \"hello\""), "{scrubbed}");
        assert!(!scrubbed.contains("file:///etc/passwd"), "{scrubbed}");
        assert!(!package_text_still_dangerous(&scrubbed), "{scrubbed}");
    }

    #[test]
    fn targetmode_with_whitespace_around_equals_is_external() {
        let elem = r#"<Relationship Id="rId1" Target="media/a.png" TargetMode = "External"/>"#;
        assert!(relationship_is_external(elem));
        let scrubbed = scrub_rels_xml(&format!(r#"<?xml version="1.0"?><Relationships>{elem}</Relationships>"#));
        assert!(!scrubbed.contains("rId1"), "{scrubbed}");
        assert!(!scrubbed.contains("TargetMode"), "{scrubbed}");
    }

    #[test]
    fn targetmode_entity_encoded_external_is_detected() {
        // Entity form of External must not evade the TargetMode check.
        let elem = r#"<Relationship Id="rId1" Target="media/a.png" TargetMode="&#69;xternal"/>"#;
        assert!(relationship_is_external(elem));
        let scrubbed = scrub_rels_xml(&format!(r#"<?xml version="1.0"?><Relationships>{elem}</Relationships>"#));
        assert!(!scrubbed.contains("rId1"), "{scrubbed}");
        assert!(!package_text_still_dangerous(&scrubbed), "{scrubbed}");
    }

    fn finish_zip(out: &mut Vec<u8>, central: &mut Vec<u8>, count: u16) -> Vec<u8> {
        let start = out.len() as u32;
        let size = central.len() as u32;
        out.append(central);
        out.extend(0x0605_4b50u32.to_le_bytes());
        out.extend([0u8; 4]);
        out.extend(count.to_le_bytes());
        out.extend(count.to_le_bytes());
        out.extend(size.to_le_bytes());
        out.extend(start.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.clone()
    }

    #[test]
    fn package_with_embeddings_or_webservice_is_refused() {
        let mut out = Vec::new();
        let mut central = Vec::new();
        store_entry(&mut out, &mut central, "word/document.xml", b"<w:document/>");
        store_entry(&mut out, &mut central, "word/embeddings/oleObject1.bin", b"OLE");
        let zip = finish_zip(&mut out, &mut central, 2);
        assert!(scrub_office_package(&zip).is_none());

        let mut out2 = Vec::new();
        let mut central2 = Vec::new();
        store_entry(&mut out2, &mut central2, "xl/worksheets/sheet1.xml", b"<c><f>WEBSERVICE(\"http://evil\")</f></c>");
        let zip2 = finish_zip(&mut out2, &mut central2, 1);
        assert!(scrub_office_package(&zip2).is_none());
    }

    #[test]
    fn ole_object_outside_embeddings_path_is_refused() {
        // OPC can place OLE beside media or at package root without `/embeddings/`.
        assert!(part_is_unsafe_for_sidecar("word/oleobject1.bin"));
        assert!(part_is_unsafe_for_sidecar("word/media/oleObject1.bin"));
        assert!(part_is_unsafe_for_sidecar("embeddings/oleObject1.bin"));
        assert!(part_is_unsafe_for_sidecar(r"embeddings\oleObject1.bin"));
        assert!(part_is_unsafe_for_sidecar(r"activex\control1.xml"));
        assert!(!part_is_unsafe_for_sidecar("word/media/image1.png"));

        let mut out = Vec::new();
        let mut central = Vec::new();
        store_entry(&mut out, &mut central, "word/document.xml", b"<w:document/>");
        store_entry(&mut out, &mut central, "word/media/oleObject1.bin", b"OLE");
        let zip = finish_zip(&mut out, &mut central, 2);
        assert!(scrub_office_package(&zip).is_none());

        let mut out2 = Vec::new();
        let mut central2 = Vec::new();
        store_entry(&mut out2, &mut central2, "word/document.xml", b"<w:document/>");
        store_entry(
            &mut out2,
            &mut central2,
            "word/_rels/document.xml.rels",
            br#"<?xml version="1.0"?><Relationships>
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/oleObject" Target="media/payload.bin"/>
</Relationships>"#,
        );
        store_entry(&mut out2, &mut central2, "word/media/payload.bin", b"OLE");
        let zip2 = finish_zip(&mut out2, &mut central2, 3);
        assert!(scrub_office_package(&zip2).is_none());

        // Ordinary images still scrub cleanly.
        let mut out3 = Vec::new();
        let mut central3 = Vec::new();
        store_entry(&mut out3, &mut central3, "word/document.xml", b"<w:document/>");
        store_entry(&mut out3, &mut central3, "word/media/image1.png", &[0x89, b'P', b'N', b'G']);
        let zip3 = finish_zip(&mut out3, &mut central3, 2);
        assert!(scrub_office_package(&zip3).is_some());
    }

    #[test]
    fn ooxml_zip_sniff_finds_opc_roots_past_large_leading_entry() {
        // A >16KiB first entry must not hide later OPC roots from the sniff.
        let padding = vec![0u8; 20_000];
        let mut out = Vec::new();
        let mut central = Vec::new();
        store_entry(&mut out, &mut central, "padding.bin", &padding);
        store_entry(
            &mut out,
            &mut central,
            "[Content_Types].xml",
            br#"<?xml version="1.0"?><Types><Default Extension="xml" ContentType="application/xml"/></Types>"#,
        );
        store_entry(&mut out, &mut central, "word/document.xml", br#"<?xml version="1.0"?><w:document/>"#);
        let zip = finish_zip(&mut out, &mut central, 3);
        assert!(zip.len() > 16_384, "fixture must exceed the old 16KiB window");
        assert!(looks_like_ooxml_zip_bytes(&zip));
        assert!(part_looks_like_nested_office_package("word/afchunk_hidden", &zip));

        let mut outer = Vec::new();
        let mut outer_central = Vec::new();
        store_entry(&mut outer, &mut outer_central, "word/document.xml", br#"<?xml version="1.0"?><w:document/>"#);
        store_entry(&mut outer, &mut outer_central, "word/afchunk_hidden", &zip);
        let outer_zip = finish_zip(&mut outer, &mut outer_central, 2);
        assert!(scrub_office_package(&outer_zip).is_none());
    }

    fn push_zip_local(out: &mut Vec<u8>, name: &str, data: &[u8], data_descriptor: bool) {
        let crc = crc32(data);
        out.extend(0x0403_4b50u32.to_le_bytes());
        out.extend(20u16.to_le_bytes());
        let flags: u16 = if data_descriptor { 1 << 3 } else { 0 };
        out.extend(flags.to_le_bytes());
        out.extend(0u16.to_le_bytes()); // store
        out.extend([0, 0, 0x21, 0]);
        if data_descriptor {
            out.extend(0u32.to_le_bytes()); // crc
            out.extend(0u32.to_le_bytes()); // comp
            out.extend(0u32.to_le_bytes()); // uncomp
        } else {
            out.extend(crc.to_le_bytes());
            out.extend((data.len() as u32).to_le_bytes());
            out.extend((data.len() as u32).to_le_bytes());
        }
        out.extend((name.len() as u16).to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(name.as_bytes());
        out.extend(data);
        if data_descriptor {
            out.extend(0x0807_4b50u32.to_le_bytes());
            out.extend(crc.to_le_bytes());
            out.extend((data.len() as u32).to_le_bytes());
            out.extend((data.len() as u32).to_le_bytes());
        }
    }

    #[test]
    fn ooxml_zip_sniff_fails_closed_on_decoy_eocd_and_data_descriptor() {
        // Leading data-descriptor entry + later OPC locals, without a reliable central directory.
        let mut zip = Vec::new();
        push_zip_local(&mut zip, "pad.bin", b"benign-payload", true);
        push_zip_local(
            &mut zip,
            "[Content_Types].xml",
            br#"<?xml version="1.0"?><Types><Default Extension="xml" ContentType="application/xml"/></Types>"#,
            false,
        );
        push_zip_local(&mut zip, "word/document.xml", br#"<?xml version="1.0"?><w:document/>"#, false);
        // Decoy EOCD: signature present but comment_len leaves trailing junk → incomplete.
        zip.extend(0x0605_4b50u32.to_le_bytes());
        zip.extend(0u16.to_le_bytes()); // disk
        zip.extend(0u16.to_le_bytes()); // start disk
        zip.extend(1u16.to_le_bytes()); // entries on disk
        zip.extend(1u16.to_le_bytes()); // total entries
        zip.extend(0u32.to_le_bytes()); // central size
        zip.extend(0u32.to_le_bytes()); // central offset
        zip.extend(0u16.to_le_bytes()); // comment len
        zip.push(0xEE); // trailing junk so EOCD does not consume the file

        assert_eq!(zip_central_opc_scan(&zip), NestedZipOpcScan::Incomplete);
        assert!(looks_like_ooxml_zip_bytes(&zip));
        assert!(part_looks_like_nested_office_package("word/afchunk_ambiguous", &zip));

        let mut outer = Vec::new();
        let mut outer_central = Vec::new();
        store_entry(&mut outer, &mut outer_central, "word/document.xml", br#"<?xml version="1.0"?><w:document/>"#);
        store_entry(&mut outer, &mut outer_central, "word/afchunk_ambiguous", &zip);
        let outer_zip = finish_zip(&mut outer, &mut outer_central, 2);
        assert!(scrub_office_package(&outer_zip).is_none());

        // Missing EOCD entirely is also incomplete / refuse.
        let mut no_eocd = Vec::new();
        push_zip_local(&mut no_eocd, "pad.bin", b"x", true);
        push_zip_local(&mut no_eocd, "word/document.xml", br#"<?xml version="1.0"?><w:document/>"#, false);
        assert_eq!(zip_central_opc_scan(&no_eocd), NestedZipOpcScan::Incomplete);
        assert!(looks_like_ooxml_zip_bytes(&no_eocd));
    }

    #[test]
    fn ooxml_zip_sniff_fails_closed_when_name_cap_hides_opc_roots() {
        // 512 benign names then Content_Types — the capped scan must refuse, not allow.
        let mut out = Vec::new();
        let mut central = Vec::new();
        let mut count = 0u16;
        for i in 0..MAX_NESTED_ZIP_NAMES {
            store_entry(&mut out, &mut central, &format!("pad/p{i}.bin"), b"x");
            count = count.saturating_add(1);
        }
        store_entry(
            &mut out,
            &mut central,
            "[Content_Types].xml",
            br#"<?xml version="1.0"?><Types><Default Extension="xml" ContentType="application/xml"/></Types>"#,
        );
        count = count.saturating_add(1);
        store_entry(&mut out, &mut central, "word/document.xml", br#"<?xml version="1.0"?><w:document/>"#);
        count = count.saturating_add(1);
        let zip = finish_zip(&mut out, &mut central, count);
        assert!(looks_like_ooxml_zip_bytes(&zip), "cap without OPC match must fail closed");
        assert!(part_looks_like_nested_office_package("word/afchunk_many", &zip));

        let mut outer = Vec::new();
        let mut outer_central = Vec::new();
        store_entry(&mut outer, &mut outer_central, "word/document.xml", br#"<?xml version="1.0"?><w:document/>"#);
        store_entry(&mut outer, &mut outer_central, "word/afchunk_many", &zip);
        let outer_zip = finish_zip(&mut outer, &mut outer_central, 2);
        assert!(scrub_office_package(&outer_zip).is_none());
    }

    #[test]
    fn content_types_detects_prefixed_default_and_package_mime() {
        let prefixed = r#"<?xml version="1.0"?>
<Types xmlns:ct="http://schemas.openxmlformats.org/package/2006/content-types">
<ct:Default Extension="bin" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document"/>
<ct:Override PartName="/word/afchunk1.bin" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document"/>
</Types>"#;
        assert!(content_types_declare_nested_office_package(prefixed));

        let default_mime_only = r#"<?xml version="1.0"?><Types>
<Default Extension="bin" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document"/>
</Types>"#;
        assert!(content_types_declare_nested_office_package(default_mime_only));

        let benign = r#"<?xml version="1.0"?><Types>
<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
<Default Extension="xml" ContentType="application/xml"/>
<Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
</Types>"#;
        assert!(!content_types_declare_nested_office_package(benign));

        let mut out = Vec::new();
        let mut central = Vec::new();
        store_entry(&mut out, &mut central, "[Content_Types].xml", prefixed.as_bytes());
        store_entry(&mut out, &mut central, "word/document.xml", br#"<?xml version="1.0"?><w:document/>"#);
        let zip = finish_zip(&mut out, &mut central, 2);
        assert!(scrub_office_package(&zip).is_none());
    }

    #[test]
    fn nested_altchunk_office_package_is_refused() {
        // Inner OOXML ZIP carrying LINK — outer markup is clean, but altChunk must fail closed.
        let inner_doc =
            br#"<?xml version="1.0"?><w:document><w:instrText> LINK Excel.Sheet.8 "C:\secret.xlsx" "Sheet1!R1C1" </w:instrText></w:document>"#;
        let mut inner_out = Vec::new();
        let mut inner_central = Vec::new();
        store_entry(
            &mut inner_out,
            &mut inner_central,
            "[Content_Types].xml",
            br#"<?xml version="1.0"?><Types>
<Default Extension="xml" ContentType="application/xml"/>
<Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
</Types>"#,
        );
        store_entry(&mut inner_out, &mut inner_central, "word/document.xml", inner_doc);
        let inner_docx = finish_zip(&mut inner_out, &mut inner_central, 2);
        assert!(looks_like_ooxml_zip_bytes(&inner_docx));
        assert!(part_looks_like_nested_office_package("word/afchunk1.docx", &inner_docx));
        assert!(relationship_type_is_unsafe_ole_or_control("http://schemas.openxmlformats.org/officeDocument/2006/relationships/aFChunk"));

        let outer_types = br#"<?xml version="1.0"?><Types>
<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
<Default Extension="xml" ContentType="application/xml"/>
<Default Extension="docx" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document"/>
<Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
<Override PartName="/word/afchunk1.docx" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document"/>
</Types>"#;
        assert!(content_types_declare_nested_office_package(&String::from_utf8_lossy(outer_types)));

        let mut out = Vec::new();
        let mut central = Vec::new();
        store_entry(&mut out, &mut central, "[Content_Types].xml", outer_types);
        store_entry(
            &mut out,
            &mut central,
            "word/document.xml",
            br#"<?xml version="1.0"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:altChunk r:id="rIdAf"/></w:body></w:document>"#,
        );
        store_entry(
            &mut out,
            &mut central,
            "word/_rels/document.xml.rels",
            br#"<?xml version="1.0"?><Relationships>
<Relationship Id="rIdAf" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/aFChunk" Target="afchunk1.docx"/>
</Relationships>"#,
        );
        store_entry(&mut out, &mut central, "word/afchunk1.docx", &inner_docx);
        let zip = finish_zip(&mut out, &mut central, 4);
        assert!(scrub_office_package(&zip).is_none(), "altChunk nested docx must refuse soffice");

        // Extensionless afChunk part that still sniffs as OOXML ZIP.
        let mut out2 = Vec::new();
        let mut central2 = Vec::new();
        store_entry(&mut out2, &mut central2, "word/document.xml", br#"<?xml version="1.0"?><w:document/>"#);
        store_entry(
            &mut out2,
            &mut central2,
            "word/_rels/document.xml.rels",
            br#"<?xml version="1.0"?><Relationships>
<Relationship Id="rIdAf" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/aFChunk" Target="afchunk1"/>
</Relationships>"#,
        );
        store_entry(&mut out2, &mut central2, "word/afchunk1", &inner_docx);
        let zip2 = finish_zip(&mut out2, &mut central2, 3);
        assert!(scrub_office_package(&zip2).is_none());
    }

    #[test]
    fn instr_text_includetext_and_excel_dde_body_are_refused() {
        assert!(xml_has_unsafe_external_content(r#"<w:instrText xml:space="preserve"> INCLUDETEXT "C:\\secret.txt" </w:instrText>"#));
        assert!(xml_has_unsafe_external_content(r#"<w:instrText> INCLUDEPICTURE "\\\\server\\share\\x.png" </w:instrText>"#));
        assert!(xml_has_unsafe_external_content(r#"<f>CMD|'/C calc.exe'!A0</f>"#));
        assert!(!xml_has_unsafe_external_content(r#"<w:t>Please open the profile: settings and the file: notes.docx</w:t>"#));

        let mut out = Vec::new();
        let mut central = Vec::new();
        store_entry(
            &mut out,
            &mut central,
            "word/document.xml",
            br#"<?xml version="1.0"?><w:document><w:instrText> INCLUDETEXT "C:\secret.txt" </w:instrText></w:document>"#,
        );
        let zip = finish_zip(&mut out, &mut central, 1);
        assert!(scrub_office_package(&zip).is_none());

        let mut out2 = Vec::new();
        let mut central2 = Vec::new();
        store_entry(&mut out2, &mut central2, "xl/worksheets/sheet1.xml", b"<c><f>CMD|'/C calc.exe'!A0</f></c>");
        let zip2 = finish_zip(&mut out2, &mut central2, 1);
        assert!(scrub_office_package(&zip2).is_none());
    }

    #[test]
    fn fldsimple_instr_attr_includetext_is_refused() {
        let xml = r#"<w:fldSimple w:instr=" INCLUDETEXT &quot;C:\\secret.txt&quot; "/><w:t>ok</w:t>"#;
        assert!(xml_has_unsafe_external_content(xml));
        assert!(field_instruction_attrs_are_unsafe(xml));
        let mut out = Vec::new();
        let mut central = Vec::new();
        store_entry(&mut out, &mut central, "word/document.xml", format!(r#"<?xml version="1.0"?><w:document>{xml}</w:document>"#).as_bytes());
        let zip = finish_zip(&mut out, &mut central, 1);
        assert!(scrub_office_package(&zip).is_none());
    }

    #[test]
    fn prose_with_link_or_import_words_is_not_refused() {
        let prose = r#"<w:t>Please link the import checklist and review the hyperlink style guide about DDE.</w:t>"#;
        assert!(!xml_has_unsafe_external_content(prose));
        let mut out = Vec::new();
        let mut central = Vec::new();
        store_entry(&mut out, &mut central, "word/document.xml", format!(r#"<?xml version="1.0"?><w:document>{prose}</w:document>"#).as_bytes());
        let zip = finish_zip(&mut out, &mut central, 1);
        assert!(scrub_office_package(&zip).is_some());
    }

    #[test]
    fn instr_text_link_and_dde_opcodes_are_refused() {
        let link = r#"<w:instrText xml:space="preserve"> LINK Excel.Sheet.8 "C:\\secret.xlsx" "Sheet1!R1C1" </w:instrText>"#;
        let dde = r#"<w:instrText> DDE MSExcel|C:\\Book1.xlsx!R1C1 </w:instrText>"#;
        assert!(xml_has_unsafe_external_content(link));
        assert!(xml_has_unsafe_external_content(dde));
        assert!(field_instruction_element_text_is_unsafe(link));
        assert!(!field_instruction_element_text_is_unsafe(r#"<w:t>Please link the import checklist about DDE.</w:t>"#));

        let mut out = Vec::new();
        let mut central = Vec::new();
        store_entry(&mut out, &mut central, "word/document.xml", format!(r#"<?xml version="1.0"?><w:document>{link}</w:document>"#).as_bytes());
        let zip = finish_zip(&mut out, &mut central, 1);
        assert!(scrub_office_package(&zip).is_none());

        let mut out2 = Vec::new();
        let mut central2 = Vec::new();
        store_entry(&mut out2, &mut central2, "word/document.xml", format!(r#"<?xml version="1.0"?><w:document>{dde}</w:document>"#).as_bytes());
        let zip2 = finish_zip(&mut out2, &mut central2, 1);
        assert!(scrub_office_package(&zip2).is_none());
    }

    #[test]
    fn classic_excel_dde_checks_every_pipe_not_only_first() {
        // An earlier benign `|` must not hide a later DDE formula.
        let xml = r#"<c><f>notes: a|b</f></c><c><f>CMD|'/C calc.exe'!A0</f></c>"#;
        assert!(classic_excel_dde_formula(&xml.to_ascii_uppercase()));
        assert!(xml_has_unsafe_external_content(xml));
        assert!(!classic_excel_dde_formula("NOTES: A|B AND C|D WITHOUT BANG"));
    }

    fn utf16_le_xml(xml: &str) -> Vec<u8> {
        let mut out = vec![0xFF, 0xFE];
        for unit in xml.encode_utf16() {
            out.extend(unit.to_le_bytes());
        }
        out
    }

    #[test]
    fn utf16_markup_with_includetext_is_refused_or_scrubbed() {
        let xml = r#"<?xml version="1.0"?><w:document><w:instrText> INCLUDETEXT "C:\secret.txt" </w:instrText></w:document>"#;
        let utf16 = utf16_le_xml(xml);
        assert!(decode_markup_text(&utf16).is_some());
        assert!(decode_markup_text(&utf16).unwrap().contains("INCLUDETEXT"));
        // from_utf8_lossy would not see INCLUDETEXT as a contiguous token.
        assert!(!String::from_utf8_lossy(&utf16).contains("INCLUDETEXT"));

        let mut out = Vec::new();
        let mut central = Vec::new();
        store_entry(&mut out, &mut central, "word/document.xml", &utf16);
        let zip = finish_zip(&mut out, &mut central, 1);
        assert!(scrub_office_package(&zip).is_none());
    }

    #[test]
    fn utf16_benign_markup_rewritten_with_utf8_declaration() {
        let xml = r#"<?xml version="1.0" encoding="UTF-16" standalone="yes"?><w:document><w:t>Hello</w:t></w:document>"#;
        assert_eq!(
            normalize_xml_declaration_encoding_to_utf8(xml),
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><w:document><w:t>Hello</w:t></w:document>"#
        );
        assert_eq!(
            normalize_xml_declaration_encoding_to_utf8(r#"<?xml version='1.0' encoding='utf-16le'?><a/>"#),
            r#"<?xml version='1.0' encoding='UTF-8'?><a/>"#
        );

        let utf16 = utf16_le_xml(xml);
        let mut out = Vec::new();
        let mut central = Vec::new();
        store_entry(&mut out, &mut central, "word/document.xml", &utf16);
        let zip = finish_zip(&mut out, &mut central, 1);
        let scrubbed = scrub_office_package(&zip).expect("benign UTF-16 markup must scrub");
        let entries = read_zip(&scrubbed);
        let doc = entries.iter().find(|e| e.name == "word/document.xml").expect("document.xml");
        let text = std::str::from_utf8(&doc.data).expect("rewritten as UTF-8");
        assert!(text.starts_with(r#"<?xml version="1.0" encoding="UTF-8""#), "{text}");
        assert!(!text.to_ascii_lowercase().contains("utf-16"), "{text}");
        assert!(text.contains("Hello"), "{text}");
        assert!(!doc.data.starts_with(&[0xFF, 0xFE]), "must not keep UTF-16 BOM");
    }

    #[test]
    fn split_instr_text_runs_concatenate_without_spaces() {
        // OOXML may split an opcode across runs with no whitespace between them.
        let split_link = r#"<w:instrText>LI</w:instrText><w:instrText>NK Excel.Sheet.8 "C:\\secret.xlsx" "Sheet1!R1C1"</w:instrText>"#;
        let split_dde = r#"<w:instrText>D</w:instrText><w:instrText>DE MSExcel|C:\\Book1.xlsx!R1C1</w:instrText>"#;
        let split_import = r#"<w:instrText>IMPO</w:instrText><w:instrText>RT "C:\\secret.txt"</w:instrText>"#;
        assert!(field_instruction_element_text_is_unsafe(split_link));
        assert!(field_instruction_element_text_is_unsafe(split_dde));
        assert!(field_instruction_element_text_is_unsafe(split_import));
        assert!(xml_has_unsafe_external_content(&format!("<w:document>{split_link}</w:document>")));

        let mut out = Vec::new();
        let mut central = Vec::new();
        store_entry(&mut out, &mut central, "word/document.xml", format!(r#"<?xml version="1.0"?><w:document>{split_link}</w:document>"#).as_bytes());
        let zip = finish_zip(&mut out, &mut central, 1);
        assert!(scrub_office_package(&zip).is_none());
    }

    #[test]
    fn fld_char_boundaries_reset_instr_text_concatenation() {
        // A prior PAGE field must not merge into LINK as PAGELINK across fldChar.
        let page_then_link = r#"
<w:fldChar w:fldCharType="begin"/>
<w:instrText>PAGE</w:instrText>
<w:fldChar w:fldCharType="separate"/>
<w:fldChar w:fldCharType="end"/>
<w:fldChar w:fldCharType="begin"/>
<w:instrText>LI</w:instrText><w:instrText>NK Excel.Sheet.8 "C:\\secret.xlsx" "Sheet1!R1C1"</w:instrText>
<w:fldChar w:fldCharType="end"/>
"#;
        assert!(field_instruction_element_text_is_unsafe(page_then_link));
        assert!(xml_has_unsafe_external_content(&format!("<w:document>{page_then_link}</w:document>")));

        // Benign PAGE alone must stay allowed.
        let page_only = r#"
<w:fldChar w:fldCharType="begin"/>
<w:instrText>PAGE</w:instrText>
<w:fldChar w:fldCharType="end"/>
"#;
        assert!(!field_instruction_element_text_is_unsafe(page_only));

        let mut out = Vec::new();
        let mut central = Vec::new();
        store_entry(
            &mut out,
            &mut central,
            "word/document.xml",
            format!(r#"<?xml version="1.0"?><w:document>{page_then_link}</w:document>"#).as_bytes(),
        );
        let zip = finish_zip(&mut out, &mut central, 1);
        assert!(scrub_office_package(&zip).is_none());
    }

    #[test]
    fn nested_fld_char_does_not_discard_outer_split_opcode() {
        // Inner begin/end between split runs must not drop the outer "LI" prefix.
        let nested = r#"
<w:fldChar w:fldCharType="begin"/>
<w:instrText>LI</w:instrText>
<w:fldChar w:fldCharType="begin"/>
<w:instrText>PAGE</w:instrText>
<w:fldChar w:fldCharType="end"/>
<w:instrText>NK Excel.Sheet.8 "C:\\secret.xlsx" "Sheet1!R1C1"</w:instrText>
<w:fldChar w:fldCharType="end"/>
"#;
        assert!(field_instruction_element_text_is_unsafe(nested));
        assert!(xml_has_unsafe_external_content(&format!("<w:document>{nested}</w:document>")));

        let nested_dde = r#"
<w:fldChar w:fldCharType="begin"/>
<w:instrText>D</w:instrText>
<w:fldChar w:fldCharType="begin"/>
<w:instrText>DATE</w:instrText>
<w:fldChar w:fldCharType="separate"/>
<w:fldChar w:fldCharType="end"/>
<w:instrText>DE MSExcel|C:\\Book1.xlsx!R1C1</w:instrText>
<w:fldChar w:fldCharType="end"/>
"#;
        assert!(field_instruction_element_text_is_unsafe(nested_dde));

        let mut out = Vec::new();
        let mut central = Vec::new();
        store_entry(&mut out, &mut central, "word/document.xml", format!(r#"<?xml version="1.0"?><w:document>{nested}</w:document>"#).as_bytes());
        let zip = finish_zip(&mut out, &mut central, 1);
        assert!(scrub_office_package(&zip).is_none());
    }

    #[test]
    fn extensionless_markup_part_is_scanned() {
        let doc = br#"<?xml version="1.0"?><w:document><w:instrText> INCLUDETEXT "C:\secret.txt" </w:instrText></w:document>"#;
        let rels = br#"<?xml version="1.0"?><Relationships>
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document"/>
</Relationships>"#;
        assert!(part_is_markup("word/document", doc, &BTreeSet::from(["word/document".into(), "document".into()])));
        assert!(markup_bytes_sniff(doc));

        let mut out = Vec::new();
        let mut central = Vec::new();
        store_entry(&mut out, &mut central, "_rels/.rels", rels);
        store_entry(&mut out, &mut central, "word/document", doc);
        let zip = finish_zip(&mut out, &mut central, 2);
        assert!(scrub_office_package(&zip).is_none());

        // Ordinary image bytes without a markup sniff stay allowed.
        let mut out2 = Vec::new();
        let mut central2 = Vec::new();
        store_entry(&mut out2, &mut central2, "word/media/image1.png", &[0x89, b'P', b'N', b'G']);
        let zip2 = finish_zip(&mut out2, &mut central2, 1);
        assert!(scrub_office_package(&zip2).is_some());
    }

    #[test]
    fn listed_targets_force_markup_and_sniff_accepts_bom_ws() {
        let targets = BTreeSet::from(["word/document".into(), "document".into()]);
        // Listed relationship Targets force markup even when bytes do not sniff as XML.
        assert!(part_is_markup("word/document", b"not-xml-but-listed", &targets));
        assert!(!markup_bytes_sniff(b"not-xml-but-listed"));

        // UTF-8 BOM and leading whitespace before <?xml / < must still sniff as markup.
        let bom_xml = {
            let mut v = vec![0xEF, 0xBB, 0xBF];
            v.extend(b"  \n<?xml version=\"1.0\"?><w:document><w:t>Hi</w:t></w:document>");
            v
        };
        assert!(markup_bytes_sniff(&bom_xml));
        assert!(part_is_markup("word/document", &bom_xml, &targets));

        let ws_only = b"\r\n\t<a/>";
        assert!(markup_bytes_sniff(ws_only));

        // Extensionless related part with BOM + INCLUDETEXT must be scrubbed/refused.
        let mut dangerous = vec![0xEF, 0xBB, 0xBF, b' ', b'\n'];
        dangerous.extend(br#"<?xml version="1.0"?><w:document><w:instrText> INCLUDETEXT "C:\secret.txt" </w:instrText></w:document>"#);
        let rels = br#"<?xml version="1.0"?><Relationships>
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document"/>
</Relationships>"#;
        let mut out = Vec::new();
        let mut central = Vec::new();
        store_entry(&mut out, &mut central, "_rels/.rels", rels);
        store_entry(&mut out, &mut central, "word/document", &dangerous);
        let zip = finish_zip(&mut out, &mut central, 2);
        assert!(scrub_office_package(&zip).is_none());

        // Benign BOM-prefixed extensionless markup still scrubs cleanly.
        let mut out2 = Vec::new();
        let mut central2 = Vec::new();
        store_entry(&mut out2, &mut central2, "_rels/.rels", rels);
        store_entry(&mut out2, &mut central2, "word/document", &bom_xml);
        let zip2 = finish_zip(&mut out2, &mut central2, 2);
        assert!(scrub_office_package(&zip2).is_some());
    }

    #[test]
    fn image_relationship_targets_are_not_collected_as_markup() {
        let mut targets = BTreeSet::new();
        collect_relationship_targets(
            r#"<?xml version="1.0"?><Relationships>
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/image1.png"/>
<Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/font" Target="fonts/font1.ttf"/>
<Relationship Id="rId4" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/"/>
</Relationships>"#,
            &mut targets,
        );
        assert!(targets.contains("word/document.xml"), "{targets:?}");
        assert!(targets.contains("document.xml"), "{targets:?}");
        assert!(!targets.contains("media/image1.png"), "{targets:?}");
        assert!(!targets.contains("image1.png"), "{targets:?}");
        assert!(!targets.contains("fonts/font1.ttf"), "{targets:?}");
        assert!(!targets.contains(""), "{targets:?}");
        assert!(!targets.iter().any(|t| t.is_empty()), "{targets:?}");

        // A package with a PNG related from document.xml.rels must scrub, not refuse.
        let doc = br#"<?xml version="1.0"?><w:document><w:t>Hi</w:t></w:document>"#;
        let doc_rels = br#"<?xml version="1.0"?><Relationships>
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/image1.png"/>
</Relationships>"#;
        let png = [0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        let mut out = Vec::new();
        let mut central = Vec::new();
        store_entry(&mut out, &mut central, "word/document.xml", doc);
        store_entry(&mut out, &mut central, "word/_rels/document.xml.rels", doc_rels);
        store_entry(&mut out, &mut central, "word/media/image1.png", &png);
        let zip = finish_zip(&mut out, &mut central, 3);
        assert!(scrub_office_package(&zip).is_some(), "valid package with image must scrub");

        // Empty-string markup target must not mark every ZIP member as markup.
        let empty: BTreeSet<String> = BTreeSet::from([String::new()]);
        assert!(!part_is_markup("word/media/image1.png", &png, &empty));
    }

    #[test]
    fn scrub_drops_malformed_relationship_remainder() {
        let rels = r#"<?xml version="1.0"?>
<Relationships>
<Relationship Id="rId1" Type="http://example/rel" Target="media/ok.png"/>
<Relationship Id="rIdBroken" Target="file:///etc/passwd"
</Relationships>"#;
        let scrubbed = scrub_rels_xml(rels);
        assert!(scrubbed.contains("media/ok.png"), "{scrubbed}");
        assert!(!scrubbed.contains("file:"), "{scrubbed}");
        assert!(!scrubbed.contains("rIdBroken"), "{scrubbed}");
    }

    #[test]
    fn scrub_handles_namespaced_relationship_and_char_refs() {
        let rels = r#"<?xml version="1.0"?>
<Relationships xmlns:r="http://schemas.openxmlformats.org/package/2006/relationships">
<r:Relationship Id="rId1" Type="http://example/rel" Target="media/ok.png"/>
<r:Relationship Id="rId2" Type="http://example/rel" Target="&#x2f;etc&#x2f;passwd"/>
</Relationships>"#;
        let scrubbed = scrub_rels_xml(rels);
        assert!(scrubbed.contains("media/ok.png"), "{scrubbed}");
        assert!(!scrubbed.contains("passwd"), "{scrubbed}");
        assert!(!scrubbed.contains("rId2"), "{scrubbed}");
    }

    #[test]
    fn scrub_xml_blanks_href_http_but_keeps_xmlns() {
        let xml = r#"<draw xmlns:xlink="http://www.w3.org/1999/xlink" xlink:href="https://evil.example/x" keep="Pictures/ok.png"/>"#;
        let scrubbed = scrub_xml_external_urls(xml);
        assert!(scrubbed.contains("xmlns:xlink=\"http://www.w3.org/1999/xlink\""), "{scrubbed}");
        assert!(!scrubbed.contains("evil.example"), "{scrubbed}");
        assert!(scrubbed.contains("keep=\"Pictures/ok.png\""), "{scrubbed}");
    }

    #[test]
    fn attr_allows_whitespace_around_equals_and_single_quotes() {
        let elem = r#"<Relationship Id = 'rId1' Target = "/etc/passwd" />"#;
        assert_eq!(attr(elem, "Id").as_deref(), Some("rId1"));
        assert_eq!(attr(elem, "Target").as_deref(), Some("/etc/passwd"));
        assert!(relationship_is_external(elem));
    }

    #[test]
    fn legacy_ole_error_does_not_say_install_libreoffice() {
        let err = from_office("legacy.doc", b"not a zip").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("legacy"), "{msg}");
        assert!(msg.contains("jail") || msg.contains("docx"), "{msg}");
        assert!(!msg.to_ascii_lowercase().contains("install libreoffice"), "{msg}");
    }

    #[test]
    fn opendocument_error_does_not_say_install_libreoffice() {
        let err = from_office("note.odt", b"PK\x03\x04").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("OpenDocument") || msg.contains("odt"), "{msg}");
        assert!(!msg.to_ascii_lowercase().contains("install libreoffice"), "{msg}");
    }

    #[test]
    fn mixed_case_file_scheme_in_non_link_attr_is_dangerous() {
        assert!(filesystem_scheme_or_drive("FILE:///etc/passwd"));
        assert!(filesystem_scheme_or_drive("SmB://server/share"));
        assert!(attr_value_is_dangerous("alt", "FILE:///tmp/x"));
        let xml = r#"<draw alt="FILE:///etc/passwd" keep="ok.png"/>"#;
        let scrubbed = scrub_xml_external_urls(xml);
        assert!(!scrubbed.contains("FILE:///etc/passwd"), "{scrubbed}");
        assert!(!scrubbed.contains("/etc/passwd"), "{scrubbed}");
        assert!(scrubbed.contains("keep=\"ok.png\""), "{scrubbed}");
        assert!(!package_text_still_dangerous(&scrubbed), "{scrubbed}");
    }

    #[test]
    fn doctype_stylesheet_and_unclosed_tags_are_refused() {
        assert!(xml_has_unsafe_markup(r#"<!DOCTYPE foo [<!ENTITY x SYSTEM "file:///etc/passwd">]><a/>"#));
        assert!(xml_has_unsafe_markup(r#"<?xml-stylesheet type="text/xsl" href="file:///evil.xsl"?><a/>"#));
        assert!(xml_has_unsafe_markup(r#"<a href="file:///etc/passwd""#));
        assert!(!xml_has_unsafe_markup(r#"<?xml version="1.0"?><a href="media/ok.png"/>"#));
        assert!(package_text_still_dangerous(r#"<!DOCTYPE foo [<!ENTITY x SYSTEM "file:///etc/passwd">]><a/>"#));

        let mut out = Vec::new();
        let mut central = Vec::new();
        store_entry(&mut out, &mut central, "word/document.xml", br#"<!DOCTYPE foo [<!ENTITY x SYSTEM "file:///etc/passwd">]><w:document/>"#);
        let zip = finish_zip(&mut out, &mut central, 1);
        assert!(scrub_office_package(&zip).is_none());
    }

    #[test]
    fn entity_encoded_webservice_and_dde_are_detected() {
        assert!(xml_has_unsafe_external_content(r#"<f>&#87;EBSERVICE("http://evil")</f>"#));
        assert!(xml_has_unsafe_external_content(r#"<f>&#68;DEAUTO</f>"#));
        assert!(xml_has_unsafe_external_content(r#"<w:instrText>&#73;NCLUDETEXT "C:\secret.txt"</w:instrText>"#));
    }

    #[test]
    fn opc_path_rejects_backslash_parent_segments() {
        assert!(!is_opc_package_path(r"/word\..\..\etc\passwd"));
        assert!(target_is_external(r"/word\..\..\etc\passwd"));
        assert!(!is_opc_package_path("/word/../etc/passwd"));
        assert!(is_opc_package_path("/word/media/image1.png"));
    }

    #[test]
    fn writer_profile_sets_link_update_never() {
        let dir = PrivateTempDir::new("profile-test").unwrap();
        let profile = dir.path().join("lo");
        prepare_libreoffice_profile(&profile).unwrap();
        let xcu = std::fs::read_to_string(profile.join("user/registrymodifications.xcu")).unwrap();
        assert!(xcu.contains("MacroSecurityLevel"));
        assert!(xcu.contains("DisableMacrosExecution"));
        assert!(xcu.contains("/org.openoffice.Office.Common/Security/Scripting") && xcu.contains("BlockUntrustedRefererLinks"), "{xcu}");
        assert!(!xcu.contains("Security/Net"), "{xcu}");
        assert!(xcu.contains("<value>0</value>"), "Link must be Never (0): {xcu}");
        assert!(!xcu.contains("WarningObjects"), "{xcu}");
    }
}
