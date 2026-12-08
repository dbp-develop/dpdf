//! PDF/X-4 structural verification (ISO 15930-7), from the object graph.
//!
//! Checks identification, output intent, trapping, encryption, embedded fonts, stream filters,
//! external files and a small set of forbidden interactive features. Not covered: colour
//! conversions, transparency flattening details, overprint, total area coverage, or full
//! annotation placement against the BleedBox.

use pdfcraft_cos::{Document, Object};

use crate::{FORBIDDEN_ANNOTS, Issue, catalog, check_font, dict_of, info, is_action, metadata, objects, xmp};

/// PDF/X part this verifier covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PdfxLevel {
    /// PDF/X-4 (ISO 15930-7).
    X4,
}

impl PdfxLevel {
    pub fn label(self) -> &'static str {
        match self {
            PdfxLevel::X4 => "PDF/X-4",
        }
    }

    pub fn from_id(id: &str) -> Option<PdfxLevel> {
        match id.to_ascii_lowercase().replace(['/', '-', ' '], "").as_str() {
            "pdfx4" | "x4" | "4" => Some(PdfxLevel::X4),
            _ => None,
        }
    }
}

/// Wordings [`verify_pdfx`] can report. Kept beside PDF/A's list so interfaces can translate them.
pub const PDFX_WORDINGS: &[&str] = &[
    "The document does not identify itself as {}",
    "The document has no PDF/X output intent",
    "A PDF/X output intent has no destination profile",
    "The document does not say whether it is trapped",
    "The document is encrypted",
    "The document has document-level JavaScript",
    "A {} action isn't allowed",
    "{} annotations aren't allowed",
    "The font {} isn't embedded",
    "A font isn't embedded",
    "A stream uses LZW compression",
    "A stream refers to an external file",
];

/// Check `doc` against PDF/X-4 structural rules.
pub fn verify_pdfx(doc: &Document, level: PdfxLevel) -> Vec<Issue> {
    let mut out = Vec::new();
    let mut issue = |clause: &'static str, pattern: &'static str, value: Option<String>, page: Option<usize>, fixable: bool| {
        let message = match &value {
            Some(v) => pattern.replacen("{}", v, 1),
            None => pattern.to_owned(),
        };
        out.push(Issue { clause, message, pattern, value, page, fixable });
    };

    let want = level.label();
    let version = pdfx_version(doc);
    if version.as_deref() != Some(want) {
        issue("4", "The document does not identify itself as {}", Some(want.to_owned()), None, false);
    }

    match pdfx_intent(doc) {
        None => issue("6.2.3", "The document has no PDF/X output intent", None, None, false),
        Some(false) => issue("6.2.3", "A PDF/X output intent has no destination profile", None, None, false),
        Some(true) => {}
    }

    if trapped(doc).is_none() {
        issue("6.1.4", "The document does not say whether it is trapped", None, None, false);
    }

    // Verification-only: there is no PDF/X convert/fixup path yet, so nothing is fixable.
    if doc.trailer().get(b"Encrypt").is_some() {
        issue("6.1.3", "The document is encrypted", None, None, false);
    }

    let cat = catalog(doc);
    if let Some(names) = cat.get(b"Names").map(|n| doc.resolve(n))
        && names.as_dict().is_some_and(|n| n.get(b"JavaScript").is_some())
    {
        issue("6.6.1", "The document has document-level JavaScript", None, None, false);
    }

    let objs = objects(doc);
    for (_, o) in &objs {
        let Some(d) = dict_of(o) else { continue };
        let ty = d.name(b"Type");
        let sub = d.name(b"Subtype");
        if let Some(s) = d.name(b"S")
            && matches!(s, b"JavaScript" | b"Launch" | b"Sound" | b"Movie" | b"Rendition" | b"GoTo3DView")
            && is_action(d)
        {
            issue("6.6.1", "A {} action isn't allowed", Some(String::from_utf8_lossy(s).into_owned()), None, false);
        }
        if (ty == Some(b"Annot") || (sub.is_some() && d.get(b"Rect").is_some() && d.get(b"P").is_some()))
            && sub.is_some_and(|s| FORBIDDEN_ANNOTS.contains(&s))
        {
            let name = sub.map(|s| String::from_utf8_lossy(s).into_owned()).unwrap_or_default();
            issue("6.5", "{} annotations aren't allowed", Some(name), None, false);
        }
        if ty == Some(b"Font") || (d.get(b"BaseFont").is_some() && sub.is_some()) {
            check_font(doc, d, "6.3", &mut issue);
        }
        if let Object::Stream(s) = &**o {
            let filters: Vec<Vec<u8>> = match s.dict.get(b"Filter").map(|f| doc.resolve(f)) {
                Some(f) => match &*f {
                    Object::Name(n) => vec![n.clone()],
                    Object::Array(a) => a.iter().filter_map(|x| x.as_name().map(<[u8]>::to_vec)).collect(),
                    _ => Vec::new(),
                },
                None => Vec::new(),
            };
            if filters.iter().any(|f| f == b"LZWDecode") {
                issue("6.1.7", "A stream uses LZW compression", None, None, false);
            }
            if s.dict.get(b"F").is_some() || s.dict.get(b"FFilter").is_some() {
                issue("6.1.7", "A stream refers to an external file", None, None, false);
            }
        }
    }

    let mut seen = std::collections::HashSet::new();
    out.retain(|i| seen.insert((i.clause, i.message.clone(), i.page)));
    out
}

/// `GTS_PDFXVersion` from the info dictionary or XMP.
pub(crate) fn pdfx_version(doc: &Document) -> Option<String> {
    if let Some(v) = info(doc, "GTS_PDFXVersion").map(|v| v.trim().to_owned()).filter(|v| !v.is_empty()) {
        return Some(v);
    }
    metadata(doc).and_then(|x| xmp::identifier(&x, xmp::PDFX_ID, "GTS_PDFXVersion")).map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

/// Whether a PDF/X output intent exists, and whether it has a destination profile.
/// `None` = no PDF/X intent; `Some(false)` = intent without profile; `Some(true)` = usable.
fn pdfx_intent(doc: &Document) -> Option<bool> {
    let cat = catalog(doc);
    let list = cat.get(b"OutputIntents").map(|o| doc.resolve(o)).and_then(|o| o.as_array().cloned()).unwrap_or_default();
    let mut found = None;
    for oi in list {
        let Some(d) = doc.resolve(&oi).as_dict().cloned() else { continue };
        if d.name(b"S") != Some(b"GTS_PDFX") {
            continue;
        }
        let has_profile = d.get(b"DestOutputProfile").map(|p| doc.resolve(p)).is_some_and(|p| matches!(&*p, Object::Stream(_)));
        if has_profile {
            return Some(true);
        }
        found = Some(false);
    }
    found
}

/// PDF/X-4 requires `/Trapped` to be `True` or `False` (ISO 15930-7). `Unknown` does not conform.
fn trapped(doc: &Document) -> Option<&'static str> {
    let info = doc.resolve(doc.trailer().get(b"Info")?);
    let v = doc.resolve(info.as_dict()?.get(b"Trapped")?);
    match &*v {
        Object::Name(n) => match n.as_slice() {
            b"True" => Some("True"),
            b"False" => Some("False"),
            _ => None,
        },
        Object::String(s) => match s.bytes.as_slice() {
            b"True" => Some("True"),
            b"False" => Some("False"),
            _ => None,
        },
        _ => None,
    }
}
