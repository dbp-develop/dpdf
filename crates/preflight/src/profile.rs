//! Built-in Preflight profiles: named bundles of structural checks.
//!
//! Profiles are verification-only. Fixups for PDF/A stay on [`crate::convert`]; there is no
//! droplet, custom-profile editor or report export yet.

use pdfcraft_cos::Document;

use crate::{Issue, Level, PdfuaLevel, PdfxLevel, verify, verify_pdfua, verify_pdfx};

/// A built-in preflight profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Profile {
    pub id: &'static str,
    pub title: &'static str,
    /// One sentence: what the profile decides.
    pub summary: &'static str,
}

/// The built-in profiles, in the order an interface should list them.
pub const PROFILES: &[Profile] = &[
    Profile { id: "pdfa-2b", title: "PDF/A-2b", summary: "ISO 19005-2 level B structural rules (archive)." },
    Profile { id: "pdfa-3b", title: "PDF/A-3b", summary: "ISO 19005-3 level B structural rules (archive with attachments)." },
    Profile { id: "pdfx-4", title: "PDF/X-4", summary: "ISO 15930-7 structural rules for print exchange." },
    Profile { id: "pdfua-1", title: "PDF/UA-1", summary: "ISO 14289-1 structural tagging and identification rules." },
    Profile {
        id: "online-publishing",
        title: "Online publishing",
        summary: "Common publishing hygiene: no encryption, embedded fonts, no LZW or external streams.",
    },
];

/// Result of running one profile.
#[derive(Clone, Debug, PartialEq)]
pub struct ProfileReport {
    pub profile: Profile,
    /// True when nothing was reported.
    pub passed: bool,
    pub issues: Vec<Issue>,
}

/// Look up a built-in profile by id (`pdfa-2b`, `pdfx-4`, …).
pub fn profile(id: &str) -> Option<Profile> {
    let key = id.trim().to_ascii_lowercase();
    PROFILES.iter().copied().find(|p| p.id == key)
}

/// Every built-in profile.
pub fn profiles() -> &'static [Profile] {
    PROFILES
}

/// Run a built-in profile against `doc`.
pub fn run(doc: &Document, id: &str) -> Result<ProfileReport, String> {
    let profile = profile(id).ok_or_else(|| {
        let known: Vec<&str> = PROFILES.iter().map(|p| p.id).collect();
        format!("unknown preflight profile {id:?} (known: {})", known.join(", "))
    })?;
    let issues = match profile.id {
        "pdfa-2b" => verify(doc, Level::A2b),
        "pdfa-3b" => verify(doc, Level::A3b),
        "pdfx-4" => verify_pdfx(doc, PdfxLevel::X4),
        "pdfua-1" => verify_pdfua(doc, PdfuaLevel::Ua1),
        "online-publishing" => online_publishing(doc),
        _ => return Err(format!("unknown preflight profile {:?}", profile.id)),
    };
    Ok(ProfileReport { profile, passed: issues.is_empty(), issues })
}

/// A light publishing profile: encryption, fonts, LZW and external streams only.
fn online_publishing(doc: &Document) -> Vec<Issue> {
    // Reuse the PDF/A-2b rules that match the summary, then keep only those patterns.
    // Profiles are verification-only — clear PDF/A's convert `fixable` flags.
    let keep = [
        "The document is encrypted",
        "The font {} isn't embedded",
        "A font isn't embedded",
        "A stream uses LZW compression",
        "A stream refers to an external file",
    ];
    verify(doc, Level::A2b)
        .into_iter()
        .filter(|i| keep.contains(&i.pattern))
        .map(|mut i| {
            i.fixable = false;
            i
        })
        .collect()
}
