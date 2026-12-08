//! PDF/UA-1 structural verification (ISO 14289-1), from the object graph.
//!
//! Checks identification, MarkInfo, structure tree, document language, DisplayDocTitle and
//! encryption. Deeper reading-order, alternate-text and table rules belong to the Accessibility
//! Checker — this verifier only decides whether the file is shaped as a tagged PDF/UA-1 candidate.

use pdfcraft_cos::Document;

use crate::{Issue, catalog, metadata, xmp};

/// PDF/UA part this verifier covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PdfuaLevel {
    /// PDF/UA-1 (ISO 14289-1).
    Ua1,
}

impl PdfuaLevel {
    pub fn label(self) -> &'static str {
        match self {
            PdfuaLevel::Ua1 => "PDF/UA-1",
        }
    }

    pub fn part(self) -> u8 {
        match self {
            PdfuaLevel::Ua1 => 1,
        }
    }

    pub fn from_id(id: &str) -> Option<PdfuaLevel> {
        match id.to_ascii_lowercase().replace(['/', '-', ' '], "").as_str() {
            "pdfua1" | "ua1" | "1" => Some(PdfuaLevel::Ua1),
            _ => None,
        }
    }
}

/// Wordings [`verify_pdfua`] can report.
pub const PDFUA_WORDINGS: &[&str] = &[
    "The metadata doesn't identify the file as {}",
    "The document is not marked as tagged",
    "The document has no structure tree",
    "The structure tree has no root kids",
    "The document has no language",
    "The viewer preferences don't display the document title",
    "The document is encrypted",
];

/// Check `doc` against PDF/UA-1 structural rules.
pub fn verify_pdfua(doc: &Document, level: PdfuaLevel) -> Vec<Issue> {
    let mut out = Vec::new();
    let mut issue = |clause: &'static str, pattern: &'static str, value: Option<String>, page: Option<usize>, fixable: bool| {
        let message = match &value {
            Some(v) => pattern.replacen("{}", v, 1),
            None => pattern.to_owned(),
        };
        out.push(Issue { clause, message, pattern, value, page, fixable });
    };

    match metadata(doc) {
        None => issue("7.1", "The metadata doesn't identify the file as {}", Some(level.label().to_owned()), None, false),
        Some(x) => {
            let part = xmp::identifier(&x, xmp::PDFUA_ID, "part");
            if part.as_deref() != Some(&level.part().to_string()) {
                issue("7.1", "The metadata doesn't identify the file as {}", Some(level.label().to_owned()), None, false);
            }
        }
    }

    let cat = catalog(doc);
    let bool_true =
        |d: &pdfcraft_cos::Dict, key: &[u8]| d.get(key).map(|v| doc.resolve(v)).is_some_and(|v| matches!(&*v, pdfcraft_cos::Object::Bool(true)));
    let marked = cat.get(b"MarkInfo").map(|m| doc.resolve(m)).and_then(|m| m.as_dict().cloned()).is_some_and(|m| bool_true(&m, b"Marked"));
    if !marked {
        issue("7.1", "The document is not marked as tagged", None, None, false);
    }

    match cat.get(b"StructTreeRoot").map(|r| doc.resolve(r)).and_then(|r| r.as_dict().cloned()) {
        None => issue("7.1", "The document has no structure tree", None, None, false),
        Some(root) => {
            let empty = match root.get(b"K") {
                None => true,
                Some(k) => match &*doc.resolve(k) {
                    pdfcraft_cos::Object::Array(a) => a.is_empty(),
                    pdfcraft_cos::Object::Null => true,
                    _ => false,
                },
            };
            if empty {
                issue("7.1", "The structure tree has no root kids", None, None, false);
            }
        }
    }

    let lang = cat.get(b"Lang").map(|l| doc.resolve(l)).and_then(|l| l.as_string().map(|s| s.to_text())).filter(|s| !s.trim().is_empty());
    if lang.is_none() {
        issue("7.2", "The document has no language", None, None, false);
    }

    let display_title =
        cat.get(b"ViewerPreferences").map(|v| doc.resolve(v)).and_then(|v| v.as_dict().cloned()).is_some_and(|v| bool_true(&v, b"DisplayDocTitle"));
    if !display_title {
        issue("7.1", "The viewer preferences don't display the document title", None, None, false);
    }

    if doc.trailer().get(b"Encrypt").is_some() {
        issue("7.3", "The document is encrypted", None, None, true);
    }

    let mut seen = std::collections::HashSet::new();
    out.retain(|i| seen.insert((i.clause, i.message.clone(), i.page)));
    out
}
