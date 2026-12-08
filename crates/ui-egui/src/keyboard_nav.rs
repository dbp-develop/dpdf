//! Keyboard-only navigation of the app chrome (gap 11 / `a11y.keyboard-only`).
//!
//! F6 / Shift+F6 cycle focus among major regions, as in Acrobat: the document page box, the
//! right-rail Tags and Accessibility buttons, the open right panel, the mode-bar Home control,
//! and the left tools panel when it is showing. Tab and Enter/Space still move and activate
//! within a region through egui's ordinary focus order.

use crate::{LeftPanel, PdfCraftApp};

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
    /// Regions available for F6, in forward order for the current shell state.
    pub(crate) fn keyboard_regions(&self) -> Vec<KeyboardLanding> {
        let mut regions = Vec::with_capacity(6);
        if self.active_ids().is_some() {
            regions.push(KeyboardLanding::DocumentPage);
            regions.push(KeyboardLanding::RightRailTags);
            if self.a11y.report.as_ref().is_some_and(|(id, _)| self.active_ids().is_some_and(|(_, active)| *id == active)) {
                regions.push(KeyboardLanding::RightRailAccessibility);
            }
            if self.right.is_some() {
                regions.push(KeyboardLanding::RightPanel);
            }
        }
        regions.push(KeyboardLanding::ChromeHome);
        if self.active_ids().is_some() && matches!(self.left, LeftPanel::AllTools | LeftPanel::Tool(_)) && self.left_open {
            regions.push(KeyboardLanding::LeftTools);
        }
        regions
    }

    /// Advance (or reverse) the keyboard region and request focus on the next landing.
    pub(crate) fn focus_keyboard_region(&mut self, forward: bool) {
        let regions = self.keyboard_regions();
        let Some(first) = regions.first().copied() else { return };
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
}
