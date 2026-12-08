//! Prepare for accessibility ▸ Check for accessibility in the real shell (egui_kittest): the
//! options dialog, the results panel, Fix, Skip Rule and the report.

use egui::accesskit::Role;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use pdfcraft_engine::a11y::{Rule, Status};
use pdfcraft_ui_egui::{Dialog, PdfCraftApp, RightPanel};

const FIXTURE: &[u8] = b"%PDF-1.7
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj
2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 200 100] >> endobj
3 0 obj << /Type /Page /Parent 2 0 R /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >> endobj
4 0 obj << /Length 37 >> stream
BT /F1 12 Tf 20 50 Td (Hello) Tj ET
endstream endobj
5 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> endobj
trailer << /Root 1 0 R >>
%%EOF";

const FORM_FIXTURE: &[u8] = b"%PDF-1.7
1 0 obj << /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R] >> >> endobj
2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj
3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Annots [4 0 R] >> endobj
4 0 obj << /Type /Annot /Subtype /Widget /FT /Tx /T (Name) /Rect [20 40 120 60] /P 3 0 R >> endobj
trailer << /Root 1 0 R >>
%%EOF";

fn status(h: &Harness<'static, PdfCraftApp>, rule: Rule) -> Status {
    h.state().a11y.report.as_ref().unwrap().1.result(rule).unwrap().status
}

fn right_click(h: &mut Harness<'static, PdfCraftApp>, label: &str) {
    let at = h.get_by_label(label).rect().center();
    h.hover_at(at);
    h.run_steps(1);
    h.event(egui::Event::PointerButton { pos: at, button: egui::PointerButton::Secondary, pressed: true, modifiers: Default::default() });
    h.event(egui::Event::PointerButton { pos: at, button: egui::PointerButton::Secondary, pressed: false, modifiers: Default::default() });
    h.run_steps(2);
}

#[test]
fn automatic_text_tagging_opens_reviewable_tags() {
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |_cc| {
        let mut app = PdfCraftApp::new();
        app.set_option("language", "en").unwrap();
        app.open_bytes("notes.pdf", None, FIXTURE.to_vec()).unwrap();
        app
    });
    h.run_steps(3);
    assert!(h.state_mut().execute("a11y.autotag"));
    h.run_steps(2);
    assert_eq!(h.state().right, Some(RightPanel::Tags));
    let doc = h.state().session.get(h.state().views[h.state().active.unwrap()].id).unwrap();
    let tags = doc.tags();
    assert_eq!(tags.len(), 2);
    assert_eq!(tags[1].kind, "P");
    assert_eq!(doc.accessibility_check(&Default::default()).unwrap().result(Rule::TaggedPdf).unwrap().status, Status::Passed);
}

#[test]
fn checking_fixing_skipping_and_reporting() {
    let dir = std::env::temp_dir().join(format!("pdfcraft-a11y-ui-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let d = dir.clone();
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |_cc| {
        let mut app = PdfCraftApp::new();
        app.set_option("language", "en").unwrap();
        app.open_bytes("notes.pdf", None, FIXTURE.to_vec()).unwrap();
        app.export_dir_override = Some(d.to_string_lossy().into_owned());
        app
    });
    h.run_steps(4);
    assert!(h.state_mut().execute("a11y.check"));
    h.run_steps(2);
    h.get_by_label("Accessibility Checker Options");
    h.get_by_label_contains("31 of 32");
    h.get_by_label("Document title is showing in title bar");
    h.get_by_label("Start Checking").click();
    h.run_steps(3);
    assert_eq!(h.state().dialog, None);
    assert_eq!(h.state().right, Some(RightPanel::Accessibility));
    h.get_by_label("Document (3 issues)");
    h.get_by_label("Title - Failed");
    h.get_by_label("Color contrast - Skipped");
    // Fix the title: the file name becomes the title and it shows; the description opens to edit it.
    right_click(&mut h, "Title - Failed");
    h.get_by_label("Fix").click();
    h.run_steps(3);
    assert_eq!(status(&h, Rule::Title), Status::Passed);
    assert_eq!(h.state().a11y.previous.as_ref().unwrap().1.result(Rule::Title).unwrap().status, Status::Failed);
    assert!(matches!(h.state().dialog, Some(Dialog::Properties(_))));
    assert_eq!(h.state().window_title, "notes — PdfCraft");
    h.state_mut().dialog = None;
    h.run_steps(2);
    h.get_by_label("Compare");
    h.get_by_label_contains("Title: Failed (2) → Passed (0)");
    // Skip a rule; it stays skipped when checking again.
    right_click(&mut h, "Tagged PDF - Failed");
    h.get_by_label("Skip Rule").click();
    h.run_steps(2);
    h.get_by_label("Check again").click();
    h.run_steps(3);
    assert_eq!(status(&h, Rule::TaggedPdf), Status::Skipped);
    h.get_by_label("Document (1 issue)");
    // Explain shows why the rule matters; findings list the problems.
    right_click(&mut h, "Primary language - Failed");
    h.get_by_label("Explain").click();
    h.run_steps(2);
    h.get_by_label_contains("Screen readers choose their voice");
    h.get_by_label("Primary language - Failed").click();
    h.run_steps(2);
    h.get_by_label("No document language is set");
    // The report.
    h.get_by_label("Report").click();
    h.run_steps(2);
    let html = std::fs::read_to_string(dir.join("notes Accessibility Report.html")).unwrap();
    assert!(html.contains("Accessibility Report") && html.contains("Skipped"));
}

/// #1301: a rule skipped by hand is skipped for that document only. Another document checked
/// without the options dialog reports its own result, and the first keeps its skip, even after
/// the other is checked again through the dialog.
#[test]
fn a_rule_skipped_in_one_document_is_not_skipped_in_another() {
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |_cc| {
        let mut app = PdfCraftApp::new();
        app.set_option("language", "en").unwrap();
        app.open_bytes("a.pdf", None, FIXTURE.to_vec()).unwrap();
        app.open_bytes("b.pdf", None, FIXTURE.to_vec()).unwrap();
        app.active = Some(0);
        app.a11y_options.show_dialog = false;
        app
    });
    h.run_steps(4);
    let tagged = |h: &Harness<'static, PdfCraftApp>| {
        let (id, report) = h.state().a11y.report.as_ref().unwrap();
        assert_eq!(Some(*id), h.state().active_ids().map(|(_, id)| id), "the report is the active document's");
        let r = report.result(Rule::TaggedPdf).unwrap();
        (r.status, r.findings.len())
    };
    assert!(h.state_mut().execute("a11y.check"));
    h.run_steps(3);
    assert_eq!(h.state().dialog, None);
    right_click(&mut h, "Tagged PDF - Failed");
    h.get_by_label("Skip Rule").click();
    h.run_steps(2);
    assert_eq!(tagged(&h), (Status::Skipped, 0));

    h.state_mut().active = Some(1);
    h.run_steps(2);
    assert!(h.state_mut().execute("a11y.check"));
    h.run_steps(3);
    assert_eq!(h.state().dialog, None);
    assert_eq!(tagged(&h), (Status::Failed, 2), "b.pdf's own result");
    // Starting again from the options dialog forgets b.pdf's skips, not a.pdf's.
    right_click(&mut h, "Tagged PDF - Failed");
    h.get_by_label("Skip Rule").click();
    h.run_steps(2);
    assert_eq!(tagged(&h), (Status::Skipped, 0));
    h.state_mut().a11y_options.show_dialog = true;
    assert!(h.state_mut().execute("a11y.check"));
    h.run_steps(2);
    h.get_by_label("Start Checking").click();
    h.run_steps(3);
    assert_eq!(tagged(&h), (Status::Failed, 2));

    h.state_mut().active = Some(0);
    h.run_steps(2);
    h.state_mut().run_accessibility_check();
    h.run_steps(2);
    assert_eq!(tagged(&h), (Status::Skipped, 0), "a.pdf keeps its skip");
}

#[test]
fn checker_summary_does_not_hide_manual_review() {
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |_cc| {
        let mut app = PdfCraftApp::new();
        app.set_option("language", "en").unwrap();
        app.open_bytes("notes.pdf", None, FIXTURE.to_vec()).unwrap();
        app
    });
    h.run_steps(3);
    h.state_mut().run_accessibility_check();
    let report = &mut h.state_mut().a11y.report.as_mut().unwrap().1;
    for result in &mut report.results {
        result.status = Status::Passed;
        result.findings.clear();
    }
    report.results[0].status = Status::Manual;
    h.run_steps(2);
    h.get_by_label("Needs manual check: 1");
    assert!(h.query_by_label("No issues found").is_none());
    // Every rule passing keeps the plain success wording.
    h.state_mut().a11y.report.as_mut().unwrap().1.results[0].status = Status::Passed;
    h.run_steps(2);
    h.get_by_label("No issues found");
}

#[test]
fn a_saved_page_range_past_the_document_still_checks_its_pages() {
    // A range picked on a longer document survives into this one-page document when the options
    // dialog is turned off. Unclamped, it selected no page, and the page rules came out Passed
    // without having looked at the untagged text (#1300).
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |_cc| {
        let mut app = PdfCraftApp::new();
        app.set_option("language", "en").unwrap();
        app.open_bytes("notes.pdf", None, FIXTURE.to_vec()).unwrap();
        app
    });
    h.run_steps(3);
    let o = &mut h.state_mut().a11y_options;
    (o.show_dialog, o.all_pages, o.from, o.to) = (false, false, 2, 2);
    assert!(h.state_mut().execute("a11y.check"));
    h.run_steps(2);
    assert_eq!(status(&h, Rule::TaggedContent), Status::Failed);
    assert_eq!(h.state().a11y.options.as_ref().and_then(|o| o.pages.clone()), Some(vec![0]));
}

#[test]
fn tagging_form_fields_opens_the_tags_panel() {
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |_cc| {
        let mut app = PdfCraftApp::new();
        app.set_option("language", "en").unwrap();
        app.open_bytes("form.pdf", None, FORM_FIXTURE.to_vec()).unwrap();
        app
    });
    h.run_steps(3);
    assert!(h.state_mut().execute("a11y.autotag_fields"));
    h.run_steps(3);
    assert_eq!(h.state().right, Some(RightPanel::Tags));
    let id = h.state().views[0].id;
    let report = h
        .state()
        .session
        .get(id)
        .unwrap()
        .accessibility_check(&pdfcraft_engine::a11y::Options { rules: [Rule::TaggedFormFields].into(), pages: None });
    assert_eq!(report.unwrap().result(Rule::TaggedFormFields).unwrap().status, Status::Passed);
}

/// Two tagged figures: an image without alternate text and a bar (role-mapped Photo) with.
const FIGURES: &[u8] = b"%PDF-1.7
1 0 obj << /Type /Catalog /Pages 2 0 R /MarkInfo << /Marked true >> /StructTreeRoot 5 0 R >> endobj
2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj
3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R /StructParents 0 /Resources << /XObject << /Im 10 0 R >> >> >> endobj
4 0 obj << /Length 97 >> stream
/Figure << /MCID 0 >> BDC q 40 0 0 20 10 150 cm /Im Do Q EMC /Photo << /MCID 1 >> BDC 100 100 50 30 re f EMC
endstream endobj
5 0 obj << /Type /StructTreeRoot /K 6 0 R /ParentTree 9 0 R /RoleMap << /Photo /Figure >> >> endobj
6 0 obj << /S /Document /P 5 0 R /K [7 0 R 8 0 R] >> endobj
7 0 obj << /S /Figure /P 6 0 R /Pg 3 0 R /K 0 >> endobj
8 0 obj << /S /Photo /P 6 0 R /Pg 3 0 R /Alt (A bar) /K 1 >> endobj
9 0 obj << /Nums [0 [7 0 R 8 0 R]] >> endobj
10 0 obj << /Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8 /Length 1 >> stream
\x00
endstream endobj
trailer << /Root 1 0 R >>
%%EOF";

#[test]
fn checker_shows_a_figure_finding_on_its_page() {
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |_cc| {
        let mut app = PdfCraftApp::new();
        app.set_option("language", "en").unwrap();
        app.open_bytes("figures.pdf", None, FIGURES.to_vec()).unwrap();
        app
    });
    h.run_steps(4);
    h.state_mut().run_accessibility_check();
    h.run_steps(3);
    h.get_by_label("Figures alternate text - Failed").click();
    h.run_steps(2);
    h.get_by_label_contains("Figure element on page 1: no alternate text").click();
    h.run_steps(1);
    let flash = h.state().views[0].flash.map(|(page, rect, _)| (page, rect));
    assert_eq!(flash, Some((0, [10.0, 150.0, 50.0, 170.0])));
}

#[test]
fn setting_alternate_text_figure_by_figure() {
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |_cc| {
        let mut app = PdfCraftApp::new();
        app.set_option("language", "en").unwrap();
        app.open_bytes("figures.pdf", None, FIGURES.to_vec()).unwrap();
        app
    });
    h.run_steps(4);
    assert!(h.state_mut().execute("a11y.alt_text"));
    h.run_steps(2);
    h.get_by_label("Set Alternate Text");
    h.get_by_label("Figure 1 of 2 on page 1");
    h.state_mut().alt_draft.texts[0] = "A grey square".into();
    h.run_steps(2);
    h.get_by_label("Next figure").click();
    h.run_steps(2);
    h.get_by_label("Figure 2 of 2 on page 1");
    h.get_by_label("Decorative figure").click();
    h.run_steps(1);
    h.get_by_label("Save & Close").click();
    h.run_steps(3);
    let s = h.state();
    let doc = s.session.get(s.views[0].id).unwrap();
    assert_eq!(doc.can_undo(), Some("Set alternate text"));
    let f = doc.figures();
    assert_eq!(f.len(), 1, "the decorative one left the tags");
    assert_eq!(f[0].alt.as_deref(), Some("A grey square"));
}

#[test]
fn tags_panel_edits_a_tag_property_and_undoes_it() {
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |_cc| {
        let mut app = PdfCraftApp::new();
        app.set_option("language", "en").unwrap();
        app.open_bytes("figures.pdf", None, FIGURES.to_vec()).unwrap();
        app
    });
    h.run_steps(4);
    assert!(h.state_mut().execute("a11y.tags"));
    h.run_steps(2);
    assert_eq!(h.state().right, Some(RightPanel::Tags));
    h.get_by_label("Collapse tag").click();
    h.run_steps(2);
    assert!(h.query_by_label("Figure · 7").is_none());
    h.get_by_label("Expand tag").click();
    h.run_steps(2);
    h.get_by_label("Figure · 7").click();
    h.run_steps(2);
    h.get_by_label("MCID 0 · Go to page 1");
    let title = h.get_by_role_and_label(Role::TextInput, "Title");
    title.focus();
    title.type_text("First figure");
    h.run_steps(1);
    h.get_by_label("Save tag properties").click();
    h.run_steps(3);
    let s = h.state();
    let doc = s.session.get(s.views[0].id).unwrap();
    assert_eq!(doc.tags()[1].title.as_deref(), Some("First figure"));
    assert_eq!(doc.can_undo(), Some("Change tag properties"));
    let search = h.get_by_role_and_label(Role::TextInput, "Find a tag");
    search.focus();
    search.type_text("Photo");
    h.run_steps(2);
    h.get_by_label("Document · 6");
    h.get_by_label("Photo · 8");
    assert!(h.query_by_label("First figure · 7").is_none());
}

#[test]
fn tags_panel_moves_a_tag_within_its_siblings() {
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |_cc| {
        let mut app = PdfCraftApp::new();
        app.set_option("language", "en").unwrap();
        app.open_bytes("figures.pdf", None, FIGURES.to_vec()).unwrap();
        app
    });
    h.run_steps(4);
    assert!(h.state_mut().execute("a11y.tags"));
    h.run_steps(2);
    h.get_by_label("Photo · 8").click();
    h.run_steps(1);
    h.get_by_label("Move tag earlier").click();
    h.run_steps(3);
    let s = h.state();
    let doc = s.session.get(s.views[0].id).unwrap();
    assert_eq!(doc.tags().into_iter().map(|tag| tag.object.num).collect::<Vec<_>>(), [6, 8, 7]);
    assert_eq!(doc.can_undo(), Some("Move object"));
}

#[test]
fn tags_panel_marks_a_leaf_tag_as_an_artifact() {
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |_cc| {
        let mut app = PdfCraftApp::new();
        app.set_option("language", "en").unwrap();
        app.open_bytes("figures.pdf", None, FIGURES.to_vec()).unwrap();
        app
    });
    h.run_steps(4);
    assert!(h.state_mut().execute("a11y.tags"));
    h.run_steps(2);
    h.get_by_label("Figure · 7").click();
    h.run_steps(1);
    h.get_by_label("Mark as artifact").click();
    h.run_steps(3);
    let s = h.state();
    let doc = s.session.get(s.views[0].id).unwrap();
    assert_eq!(doc.tags().into_iter().map(|tag| tag.object.num).collect::<Vec<_>>(), [6, 8]);
    assert_eq!(doc.can_undo(), Some("Mark content as artifact"));
}

#[test]
fn checker_finding_opens_its_structure_tag() {
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |_cc| {
        let mut app = PdfCraftApp::new();
        app.set_option("language", "en").unwrap();
        app.open_bytes("figures.pdf", None, FIGURES.to_vec()).unwrap();
        app
    });
    h.run_steps(4);
    h.state_mut().run_accessibility_check();
    h.state_mut().a11y.expanded.insert(Rule::FiguresAltText);
    h.run_steps(3);
    let finding = h.state().a11y.report.as_ref().unwrap().1.result(Rule::FiguresAltText).unwrap().findings[0].clone();
    assert_eq!(finding.object.map(|o| o.num), Some(7));
    h.get_by_label(&finding.message).click();
    h.run_steps(3);
    assert_eq!(h.state().right, Some(RightPanel::Tags));
    h.get_by_label("7 0 R");
    let title = h.get_by_role_and_label(Role::TextInput, "Title");
    title.focus();
    title.type_text("Unsaved title");
    h.run_steps(1);
    h.state_mut().right = Some(RightPanel::Accessibility);
    h.run_steps(2);
    h.get_by_label(&finding.message).click();
    h.run_steps(2);
    assert_eq!(h.state().right, Some(RightPanel::Accessibility), "an unfinished tag edit is preserved");
}

#[test]
fn finding_untagged_content_shows_the_focused_accessibility_results() {
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |_cc| {
        let mut app = PdfCraftApp::new();
        app.set_option("language", "en").unwrap();
        app.open_bytes("notes.pdf", None, FIXTURE.to_vec()).unwrap();
        app
    });
    h.run_steps(3);
    assert!(h.state_mut().execute("a11y.find_untagged"));
    h.run_steps(2);
    assert_eq!(h.state().right, Some(RightPanel::Accessibility));
    let report = &h.state().a11y.report.as_ref().unwrap().1;
    let active: Vec<Rule> = report.results.iter().filter(|result| result.status != Status::Skipped).map(|result| result.rule).collect();
    assert_eq!(active, [Rule::TaggedContent, Rule::TaggedAnnotations, Rule::TaggedFormFields]);
}

#[test]
fn f6_focuses_the_tags_rail_and_enter_opens_the_panel() {
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |_cc| {
        let mut app = PdfCraftApp::new();
        app.set_option("language", "en").unwrap();
        app.open_bytes("notes.pdf", None, FIXTURE.to_vec()).unwrap();
        app
    });
    h.run_steps(4);
    // F6: Document page → Tags rail.
    assert!(h.state_mut().execute("view.focus_next_region"));
    h.run_steps(2);
    assert!(h.state_mut().execute("view.focus_next_region"));
    h.run_steps(3);
    let tags = h.get_by_label("Tags");
    assert!(tags.is_focused(), "F6 lands on the Tags rail button");
    h.key_press(egui::Key::Enter);
    h.run_steps(3);
    assert_eq!(h.state().right, Some(RightPanel::Tags));
}

#[test]
fn f6_then_shift_f6_returns_to_the_document_page_box() {
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |_cc| {
        let mut app = PdfCraftApp::new();
        app.set_option("language", "en").unwrap();
        app.open_bytes("notes.pdf", None, FIXTURE.to_vec()).unwrap();
        app
    });
    h.run_steps(4);
    assert!(h.state_mut().execute("view.focus_next_region")); // Document
    h.run_steps(2);
    assert!(h.state_mut().execute("view.focus_next_region")); // Tags
    h.run_steps(2);
    assert!(h.state_mut().execute("view.focus_previous_region")); // back to Document
    h.run_steps(3);
    assert!(page_input_focused(&h), "Shift+F6 returns to the page box");
}

#[test]
fn f6_key_still_cycles_while_the_page_input_text_edit_has_focus() {
    // Registry shortcuts skip in_text:false commands while a TextEdit is focused. DocumentPage
    // lands in page-input, so F6 must be registered with in_text:true or navigation sticks.
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |_cc| {
        let mut app = PdfCraftApp::new();
        app.set_option("language", "en").unwrap();
        app.open_bytes("notes.pdf", None, FIXTURE.to_vec()).unwrap();
        app
    });
    h.run_steps(4);
    assert!(h.state_mut().execute("view.focus_next_region"));
    h.run_steps(3);
    assert!(page_input_focused(&h));
    assert!(h.ctx.text_edit_focused(), "page-input is a TextEdit");
    // Real key path through registry_shortcuts, not execute().
    h.key_press(egui::Key::F6);
    h.run_steps(4);
    assert!(h.get_by_label("Tags").is_focused(), "F6 leaves the page box for the Tags rail");
}

fn page_input_focused(h: &Harness<'static, PdfCraftApp>) -> bool {
    let focused = h.ctx.memory(|m| m.focused());
    let view_id = h.state().views[0].id.0;
    focused == Some(egui::Id::new(("page-input", view_id))) || focused == Some(egui::Id::new("page-input"))
}

#[test]
fn alt_arrows_reorder_tags_while_a_tag_row_button_keeps_focus() {
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |_cc| {
        let mut app = PdfCraftApp::new();
        app.set_option("language", "en").unwrap();
        app.open_bytes("figures.pdf", None, FIGURES.to_vec()).unwrap();
        app
    });
    h.run_steps(4);
    assert!(h.state_mut().execute("a11y.tags"));
    h.run_steps(2);
    let row = h.get_by_label("Photo · 8");
    row.click();
    h.run_steps(2);
    // Keep the selectable tag-row button focused: that is the real keyboard path. Surrendering
    // focus (or focusing a TextEdit) would miss the egui_wants_keyboard_input / button case.
    let row = h.get_by_label("Photo · 8");
    row.focus();
    h.run_steps(2);
    assert!(h.get_by_label("Photo · 8").is_focused());
    assert!(!h.ctx.text_edit_focused(), "a tag row is not a TextEdit");
    assert!(h.ctx.egui_wants_keyboard_input(), "any focused widget makes egui want the keyboard");
    h.key_press_modifiers(egui::Modifiers::ALT, egui::Key::ArrowUp);
    h.run_steps(3);
    let s = h.state();
    let doc = s.session.get(s.views[0].id).unwrap();
    assert_eq!(doc.tags().into_iter().map(|tag| tag.object.num).collect::<Vec<_>>(), [6, 8, 7]);
    assert_eq!(doc.can_undo(), Some("Move object"));
}

#[test]
fn alt_arrows_do_not_reorder_tags_behind_a_dialog_or_with_extra_modifiers() {
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |_cc| {
        let mut app = PdfCraftApp::new();
        app.set_option("language", "en").unwrap();
        app.open_bytes("figures.pdf", None, FIGURES.to_vec()).unwrap();
        app
    });
    h.run_steps(4);
    assert!(h.state_mut().execute("a11y.tags"));
    h.run_steps(2);
    h.get_by_label("Photo · 8").click();
    h.run_steps(2);
    h.get_by_label("Photo · 8").focus();
    h.run_steps(2);
    let before = {
        let s = h.state();
        let doc = s.session.get(s.views[0].id).unwrap();
        doc.tags().into_iter().map(|tag| tag.object.num).collect::<Vec<_>>()
    };
    assert_eq!(before, [6, 7, 8]);

    // A dialog owns the keyboard: Alt+↑ must not reorder tags underneath.
    h.state_mut().dialog = Some(Dialog::About);
    h.run_steps(2);
    assert!(h.state().dialog.is_some());
    h.key_press_modifiers(egui::Modifiers::ALT, egui::Key::ArrowUp);
    h.run_steps(3);
    {
        let s = h.state();
        let doc = s.session.get(s.views[0].id).unwrap();
        assert_eq!(doc.tags().into_iter().map(|tag| tag.object.num).collect::<Vec<_>>(), before);
        assert_eq!(doc.can_undo(), None, "no MoveTag behind a dialog");
    }

    h.state_mut().dialog = None;
    h.run_steps(2);
    // Command palette owns the keyboard the same way.
    h.state_mut().palette_open = true;
    h.run_steps(2);
    h.key_press_modifiers(egui::Modifiers::ALT, egui::Key::ArrowUp);
    h.run_steps(3);
    {
        let s = h.state();
        let doc = s.session.get(s.views[0].id).unwrap();
        assert_eq!(doc.tags().into_iter().map(|tag| tag.object.num).collect::<Vec<_>>(), before);
        assert_eq!(doc.can_undo(), None, "no MoveTag behind the command palette");
    }
    h.state_mut().palette_open = false;
    h.run_steps(2);
    // Extra modifiers must not match: matches_exact(ALT) rejects Shift/Ctrl/Cmd+Alt.
    h.key_press_modifiers(egui::Modifiers::ALT | egui::Modifiers::SHIFT, egui::Key::ArrowUp);
    h.run_steps(3);
    {
        let s = h.state();
        let doc = s.session.get(s.views[0].id).unwrap();
        assert_eq!(doc.tags().into_iter().map(|tag| tag.object.num).collect::<Vec<_>>(), before);
        assert_eq!(doc.can_undo(), None, "Shift+Alt+↑ must not reorder");
    }
}
