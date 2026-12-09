//! Standards ▸ PDF/A, Preflight profiles, PDF/X and PDF/UA verification.

use egui::{Align, Layout};
use pdfcraft_engine::pdfa::{Issue, Level, Profile, ProfileReport, profiles};

use crate::theme::{self, Tokens};
use crate::{PdfCraftApp, widgets};

/// The dialog's state: the chosen level and the last result.
#[derive(Clone, Debug, PartialEq)]
pub struct PdfaState {
    pub level: Level,
    pub issues: Option<Vec<Issue>>,
    pub fixed: Vec<String>,
}

impl Default for PdfaState {
    fn default() -> Self {
        PdfaState { level: Level::A2b, issues: None, fixed: Vec::new() }
    }
}

/// Preflight dialog: which built-in profile is selected and the last run.
#[derive(Clone, Debug, PartialEq)]
pub struct PreflightState {
    pub profile_id: String,
    pub report: Option<ProfileReport>,
}

impl Default for PreflightState {
    fn default() -> Self {
        PreflightState { profile_id: "pdfa-2b".into(), report: None }
    }
}

impl PdfCraftApp {
    pub fn pdfa_verify(&mut self) {
        let Some((_, id)) = self.active_ids() else { return };
        let level = self.pdfa.level;
        self.pdfa.issues = self.session.get(id).map(|d| d.pdfa_verify(level));
        self.pdfa.fixed.clear();
    }

    pub fn pdfa_convert(&mut self) {
        let level = self.pdfa.level;
        if self.apply_edit(pdfcraft_engine::Edit::ConvertPdfA { level }) {
            self.pdfa_verify();
            let left = self.pdfa.issues.as_ref().map_or(0, Vec::len);
            self.notify(if left == 0 {
                crate::i18n::fmt(tl!("The document now conforms to {level}; save it to keep the changes"), &[("level", level.label())])
            } else if left == 1 {
                crate::i18n::fmt(tl!("Fixed what could be fixed; 1 problem remains"), &[])
            } else {
                crate::i18n::fmt(tl!("Fixed what could be fixed; {n} problems remain"), &[("n", &left.to_string())])
            });
        }
    }

    /// Open Preflight on a built-in profile id (`pdfa-2b`, `pdfx-4`, …).
    pub fn open_preflight(&mut self, profile_id: &str) {
        if profiles().iter().any(|p| p.id == profile_id) {
            self.preflight.profile_id = profile_id.to_owned();
        }
        self.preflight.report = None;
        self.dialog = Some(crate::Dialog::Preflight);
    }

    pub fn preflight_run_selected(&mut self) {
        let Some((_, id)) = self.active_ids() else {
            self.preflight.report = None;
            self.notify_tr("Open a document first");
            return;
        };
        // Same id the dialog shows: unknown stored ids fall back to the first built-in.
        let profile = selected_profile(self);
        self.preflight.profile_id = profile.id.to_owned();
        match self.session.get(id).map(|d| d.preflight_run(profile.id)) {
            Some(Ok(report)) => self.preflight.report = Some(report),
            Some(Err(err)) => {
                self.preflight.report = None;
                self.notify(err);
            }
            None => {
                self.preflight.report = None;
                self.notify_tr("Open a document first");
            }
        }
    }
}

/// Returns `true` to close.
pub(crate) fn body(ui: &mut egui::Ui, app: &mut PdfCraftApp, t: &Tokens) -> bool {
    ui.label(egui::RichText::new("PDF/A").font(theme::semibold(18.0)));
    ui.add_space(6.0);
    let declared = app.active_ids().and_then(|(_, id)| app.session.get(id)).map(|d| d.standards()).unwrap_or_default();
    let mut standards: Vec<String> = declared.pdfa.iter().map(|(p, c)| format!("PDF/A-{p}{}", c.to_lowercase())).collect();
    standards.extend(declared.pdfx.clone());
    standards.extend(declared.pdfua.map(|p| format!("PDF/UA-{p}")));
    let shown = if standards.is_empty() { tl!("none").to_string() } else { standards.join(", ") };
    ui.label(crate::i18n::fmt(tl!("Declared conformance: {shown}"), &[("shown", &shown)]));
    if !declared.output_intents.is_empty() {
        ui.label(
            egui::RichText::new(crate::i18n::fmt(tl!("Output intent: {list}"), &[("list", &declared.output_intents.join(", "))])).color(t.text_muted),
        );
    }
    ui.add_space(6.0);
    let before = app.pdfa.level;
    ui.horizontal(|ui| {
        ui.label(tl!("Conformance level:"));
        egui::ComboBox::from_id_salt("pdfa-level").selected_text(app.pdfa.level.label()).show_ui(ui, |ui| {
            for l in [Level::A2b, Level::A3b] {
                ui.selectable_value(&mut app.pdfa.level, l, l.label());
            }
        });
    });
    if app.pdfa.level != before {
        app.pdfa.issues = None;
    }
    ui.add_space(6.0);
    egui::Frame::new().fill(t.hover).corner_radius(egui::CornerRadius::same(6)).inner_margin(egui::Margin::same(8)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
            ui.set_min_height(120.0);
            match &app.pdfa.issues {
                None => {
                    ui.label(egui::RichText::new(tl!("Verify to see what the document needs.")).color(t.text_muted));
                }
                Some(v) if v.is_empty() => {
                    ui.label(crate::i18n::fmt(tl!("No problems found: the document conforms to {level}."), &[("level", app.pdfa.level.label())]));
                }
                Some(v) => {
                    for i in v {
                        let page = i.page.map(|p| crate::i18n::fmt(tl!(" (page {p})"), &[("p", &(p + 1).to_string())])).unwrap_or_default();
                        let fix = if i.fixable { String::new() } else { tl!("  · not fixable here").to_string() };
                        // The verifier hands the wording over whole, with the document's own name
                        // apart from it, so the problem reads in this language and the name as it is.
                        ui.label(format!("{}{page}", i.said(&crate::i18n::words)));
                        ui.label(egui::RichText::new(format!("ISO 19005 {}{fix}", i.clause)).small().color(t.text_muted));
                    }
                }
            }
        });
    });
    ui.add_space(10.0);
    let mut close = false;
    let mut action = None;
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if widgets::pill_button(ui, tl!("Save as PDF/A"), true).clicked() {
                action = Some(true);
            }
            if widgets::pill_button(ui, tl!("Verify"), false).clicked() {
                action = Some(false);
            }
            if widgets::pill_button(ui, tl!("Close"), false).clicked() {
                close = true;
            }
        });
    });
    match action {
        Some(true) => app.pdfa_convert(),
        Some(false) => app.pdfa_verify(),
        None => {}
    }
    close
}

fn selected_profile(app: &PdfCraftApp) -> Profile {
    // Falls back to PDF/A-2b when the stored id is unknown (older settings).
    const FALLBACK: Profile = Profile { id: "pdfa-2b", title: "PDF/A-2b", summary: "ISO 19005-2 level B structural rules (archive)." };
    profiles().iter().copied().find(|p| p.id == app.preflight.profile_id).unwrap_or(FALLBACK)
}

/// Preflight: choose a built-in profile and run it (verification only).
pub(crate) fn preflight_body(ui: &mut egui::Ui, app: &mut PdfCraftApp, t: &Tokens) -> bool {
    ui.label(egui::RichText::new(tl!("Preflight")).font(theme::semibold(18.0)));
    ui.add_space(6.0);
    let declared = app.active_ids().and_then(|(_, id)| app.session.get(id)).map(|d| d.standards()).unwrap_or_default();
    let mut standards: Vec<String> = declared.pdfa.iter().map(|(p, c)| format!("PDF/A-{p}{}", c.to_lowercase())).collect();
    standards.extend(declared.pdfx.clone());
    standards.extend(declared.pdfua.map(|p| format!("PDF/UA-{p}")));
    let shown = if standards.is_empty() { tl!("none").to_string() } else { standards.join(", ") };
    ui.label(crate::i18n::fmt(tl!("Declared conformance: {shown}"), &[("shown", &shown)]));
    ui.add_space(6.0);
    let before = app.preflight.profile_id.clone();
    let current = selected_profile(app);
    ui.horizontal(|ui| {
        ui.label(tl!("Conformance level:"));
        egui::ComboBox::from_id_salt("preflight-profile").selected_text(current.title).show_ui(ui, |ui| {
            for p in profiles() {
                ui.selectable_value(&mut app.preflight.profile_id, p.id.to_owned(), p.title);
            }
        });
    });
    ui.label(egui::RichText::new(selected_profile(app).summary).color(t.text_muted));
    if app.preflight.profile_id != before {
        app.preflight.report = None;
    }
    ui.add_space(6.0);
    egui::Frame::new().fill(t.hover).corner_radius(egui::CornerRadius::same(6)).inner_margin(egui::Margin::same(8)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
            ui.set_min_height(120.0);
            match &app.preflight.report {
                None => {
                    ui.label(egui::RichText::new(tl!("Verify to see what the document needs.")).color(t.text_muted));
                }
                Some(r) if r.passed => {
                    ui.label(crate::i18n::fmt(tl!("No problems found: the document conforms to {level}."), &[("level", r.profile.title)]));
                }
                Some(r) => {
                    for i in &r.issues {
                        let page = i.page.map(|p| crate::i18n::fmt(tl!(" (page {p})"), &[("p", &(p + 1).to_string())])).unwrap_or_default();
                        ui.label(format!("{}{page}", i.said(&crate::i18n::words)));
                        ui.label(egui::RichText::new(format!("{} {}", r.profile.title, i.clause)).small().color(t.text_muted));
                    }
                }
            }
        });
    });
    ui.add_space(10.0);
    let mut close = false;
    let mut run = false;
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if widgets::pill_button(ui, tl!("Verify"), true).clicked() {
                run = true;
            }
            if widgets::pill_button(ui, tl!("Close"), false).clicked() {
                close = true;
            }
        });
    });
    if run {
        app.preflight_run_selected();
    }
    close
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Vec<u8> {
        let objs = [
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 200 300] >>",
            "<< /Type /Page /Parent 2 0 R /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>",
            "<< /Length 20 >>\nstream\nBT /F1 12 Tf (x) Tj ET\nendstream",
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        ];
        let mut out = b"%PDF-1.7\n".to_vec();
        let mut offsets = Vec::new();
        for (i, o) in objs.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{o}\nendobj\n", i + 1).as_bytes());
        }
        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
        for o in offsets {
            out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objs.len() + 1).as_bytes());
        out
    }

    /// Unknown stored profile ids must resolve like the combo box, and empty docs must toast
    /// instead of silently clearing the report with `.ok()`.
    #[test]
    fn preflight_run_uses_resolved_profile_and_surfaces_missing_doc() {
        let mut empty = PdfCraftApp::default();
        empty.preflight.profile_id = "stale".into();
        empty.preflight_run_selected();
        assert!(empty.preflight.report.is_none());
        assert!(empty.toast.as_ref().is_some_and(|(m, _)| m.contains("Open a document")), "{:?}", empty.toast);

        let mut app = PdfCraftApp::default();
        app.open_bytes("check.pdf", None, fixture()).expect("opens");
        app.preflight.profile_id = "no-such-profile".into();
        app.preflight_run_selected();
        assert_eq!(app.preflight.profile_id, "pdfa-2b", "unknown id falls back to the dialog's profile");
        let report = app.preflight.report.as_ref().expect("run produces a report");
        assert_eq!(report.profile.id, "pdfa-2b");
        assert!(!report.passed, "a plain Helvetica page is not PDF/A-2b");
    }
}
