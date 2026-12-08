//! Keyboard-only navigation of the app chrome (gap 11 / `a11y.keyboard-only`).
//!
//! F6 / Shift+F6 cycle focus among major regions, as in Acrobat: the document page box, the
//! right-rail Tags and Accessibility buttons, the open right panel, the mode-bar Home control,
//! and the left tools panel when it is showing. Tab and Enter/Space still move and activate
//! within a region through egui's ordinary focus order.

use crate::docking::Panel as DockPanel;
use crate::{LeftPanel, Mode, PdfCraftApp};

/// Where the next frame should place keyboard focus after F6 / Shift+F6.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyboardLanding {
    /// The page-number field in the right rail (`view.focus_page_input`).
    DocumentPage,
    /// The Tags button on the right rail.
    RightRailTags,
    /// The Accessibility Checker button on the right rail (only when a check exists).
    RightRailAccessibility,
    /// The first interactive control in the open right panel.
    RightPanel,
    /// The Home button in the tab strip / mode chrome.
    ChromeHome,
    /// The first focusable control in the left tools panel.
    LeftTools,
}

impl PdfCraftApp {
    /// Regions whose widgets are actually drawn this frame, in forward F6 order.
    pub(crate) fn keyboard_regions(&self) -> Vec<KeyboardLanding> {
        let mut regions = Vec::with_capacity(6);
        // Full screen draws only the page: no chrome, rail or panels to land on.
        if self.full_screen && self.active.is_some() {
            return regions;
        }
        if self.active_ids().is_some() {
            regions.push(KeyboardLanding::DocumentPage);
            regions.push(KeyboardLanding::RightRailTags);
            if self.a11y.report.as_ref().is_some_and(|(id, _)| self.active_ids().is_some_and(|(_, active)| *id == active)) {
                regions.push(KeyboardLanding::RightRailAccessibility);
            }
            if self.right_panel_is_drawn() {
                regions.push(KeyboardLanding::RightPanel);
            }
        }
        regions.push(KeyboardLanding::ChromeHome);
        if self.left_tools_are_drawn() {
            regions.push(KeyboardLanding::LeftTools);
        }
        regions
    }

    /// Right inspector body: Read mode owns its own panel; otherwise docking must expose it.
    fn right_panel_is_drawn(&self) -> bool {
        self.right.is_some() && (self.mode == Mode::Read || self.docking.exposed(DockPanel::Inspector))
    }

    /// Left tools: absent in Read mode and while Organize Pages replaces the tools body.
    fn left_tools_are_drawn(&self) -> bool {
        self.active_ids().is_some()
            && self.mode != Mode::Read
            && self.left_open
            && self.docking.exposed(DockPanel::Tools)
            && !crate::organize_panel::showing(self)
            && matches!(self.left, LeftPanel::AllTools | LeftPanel::Tool(_))
    }

    /// Drop a pending landing or remembered region that is no longer drawn.
    pub(crate) fn prune_keyboard_focus(&mut self) {
        let regions = self.keyboard_regions();
        if self.keyboard_landing.is_some_and(|landing| !regions.contains(&landing)) {
            self.keyboard_landing = None;
        }
        if self.keyboard_region.is_some_and(|region| !regions.contains(&region)) {
            self.keyboard_region = None;
        }
    }

    /// Advance (or reverse) the keyboard region and request focus on the next landing.
    pub(crate) fn focus_keyboard_region(&mut self, forward: bool) {
        self.prune_keyboard_focus();
        let regions = self.keyboard_regions();
        let Some(first) = regions.first().copied() else {
            self.keyboard_landing = None;
            return;
        };
        let current = self.keyboard_region;
        let next = if forward {
            match current.and_then(|c| regions.iter().position(|&r| r == c)) {
                Some(i) => regions.get(i + 1).copied().unwrap_or(first),
                None => first,
            }
        } else {
            match current.and_then(|c| regions.iter().position(|&r| r == c)) {
                Some(0) => regions.last().copied().unwrap_or(first),
                Some(i) => regions.get(i - 1).copied().unwrap_or(first),
                None => regions.last().copied().unwrap_or(first),
            }
        };
        self.keyboard_region = Some(next);
        if next == KeyboardLanding::DocumentPage {
            // Focus immediately through the existing page-box path; no paint-time landing.
            self.keyboard_landing = None;
            let _ = self.execute("view.focus_page_input");
        } else {
            self.keyboard_landing = Some(next);
        }
    }

    /// Take a pending landing once, so the next matching widget can request focus.
    pub(crate) fn take_keyboard_landing(&mut self, want: KeyboardLanding) -> bool {
        if self.keyboard_landing == Some(want) {
            self.keyboard_landing = None;
            true
        } else {
            false
        }
    }
}

/// Apply a pending landing to a freshly drawn response.
pub(crate) fn land(response: &egui::Response, app: &mut PdfCraftApp, want: KeyboardLanding) {
    if app.take_keyboard_landing(want) {
        response.request_focus();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RightPanel;

    #[test]
    fn regions_include_only_home_without_a_document() {
        let app = PdfCraftApp::new();
        assert_eq!(app.keyboard_regions(), vec![KeyboardLanding::ChromeHome]);
    }

    #[test]
    fn cycling_wraps_when_home_is_alone() {
        let mut app = PdfCraftApp::new();
        app.keyboard_region = Some(KeyboardLanding::ChromeHome);
        app.focus_keyboard_region(true);
        assert_eq!(app.keyboard_region, Some(KeyboardLanding::ChromeHome));
        assert_eq!(app.keyboard_landing, Some(KeyboardLanding::ChromeHome));
        app.focus_keyboard_region(false);
        assert_eq!(app.keyboard_region, Some(KeyboardLanding::ChromeHome));
    }

    #[test]
    fn open_tags_panel_adds_the_panel_region() {
        let mut app = PdfCraftApp::new();
        app.right = Some(RightPanel::Tags);
        // Still no document: Tags panel alone does not add document regions.
        assert_eq!(app.keyboard_regions(), vec![KeyboardLanding::ChromeHome]);
    }

    const FIXTURE: &[u8] = b"%PDF-1.7
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj
2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 200 100] >> endobj
3 0 obj << /Type /Page /Parent 2 0 R >> endobj
trailer << /Root 1 0 R >>
%%EOF";

    fn with_doc() -> PdfCraftApp {
        let mut app = PdfCraftApp::new();
        app.open_bytes("notes.pdf", None, FIXTURE.to_vec()).expect("open fixture");
        app
    }

    #[test]
    fn full_screen_with_a_document_omits_every_region() {
        let mut app = with_doc();
        app.full_screen = true;
        app.keyboard_landing = Some(KeyboardLanding::RightRailTags);
        app.keyboard_region = Some(KeyboardLanding::DocumentPage);
        assert!(app.keyboard_regions().is_empty());
        app.prune_keyboard_focus();
        assert!(app.keyboard_landing.is_none());
        assert!(app.keyboard_region.is_none());
    }

    #[test]
    fn read_mode_omits_left_tools_even_when_left_open() {
        let mut app = with_doc();
        app.mode = Mode::Read;
        app.left_open = true;
        app.keyboard_landing = Some(KeyboardLanding::LeftTools);
        assert!(!app.left_tools_are_drawn());
        assert!(!app.keyboard_regions().contains(&KeyboardLanding::LeftTools));
        app.prune_keyboard_focus();
        assert!(app.keyboard_landing.is_none(), "Read mode drops a pending LeftTools landing");
    }

    #[test]
    fn organize_pages_omits_left_tools_landing() {
        let mut app = with_doc();
        app.mode = Mode::AllTools;
        app.left = LeftPanel::Tool("organize");
        app.left_open = true;
        assert!(!app.left_tools_are_drawn());
        assert!(!app.keyboard_regions().contains(&KeyboardLanding::LeftTools));
    }

    #[test]
    fn right_panel_needs_read_mode_or_exposed_inspector() {
        let mut app = with_doc();
        app.right = Some(RightPanel::Tags);
        app.mode = Mode::AllTools;
        app.docking.set_visible(DockPanel::Inspector, false).expect("hide inspector");
        assert!(!app.right_panel_is_drawn());
        assert!(!app.keyboard_regions().contains(&KeyboardLanding::RightPanel));
        app.mode = Mode::Read;
        assert!(app.right_panel_is_drawn());
        assert!(app.keyboard_regions().contains(&KeyboardLanding::RightPanel));
    }
}
