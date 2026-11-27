//! The Process view (colour tools, PLAN E3): one full page, pushed over the
//! grid like Duplicates, where a recipe is chosen, previewed and applied to
//! the images that were selected when it opened.
//!
//! It exists only when the ImageMagick add-on is installed
//! ([`crate::helpers`]); without it nothing in the window leads here and
//! Preferences says where to get it.
//!
//! This is the shell: the page, its header (Back comes with the navigation
//! view), the count of images it holds and its own toasts. The window's toast
//! overlay belongs to the grid page and is covered while this one is on top.

use std::cell::RefCell;
use std::path::PathBuf;

/// The navigation tag of the page.
pub const TAG: &str = "process";

/// One image the view will work on, as it was when the view opened: later
/// changes to the grid's selection don't reach in here.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // read by the preview and Apply as they land
pub struct Target {
    pub path: PathBuf,
    /// Empty until the indexer has reached the file.
    pub content_hash: String,
    /// The stored rotate/flip (EXIF numbering, 1 = none) and crop, which the
    /// preview and the results carry.
    pub orientation: i32,
    pub crop: Option<(f64, f64, f64, f64)>,
}

/// The Process page and the state behind it.
pub struct ProcessView {
    page: adw::NavigationPage,
    title: adw::WindowTitle,
    toasts: adw::ToastOverlay,
    placeholder: adw::StatusPage,
    targets: RefCell<Vec<Target>>,
}

impl ProcessView {
    pub fn new() -> Self {
        let title = adw::WindowTitle::new(&gettextrs::gettext("Process"), "");
        let header = adw::HeaderBar::new();
        header.set_title_widget(Some(&title));

        let placeholder = adw::StatusPage::builder()
            .icon_name("applications-graphics-symbolic")
            .vexpand(true)
            .build();
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&placeholder));

        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&toasts));

        let page = adw::NavigationPage::builder()
            .title(gettextrs::gettext("Process"))
            .tag(TAG)
            .child(&toolbar)
            .build();
        ProcessView {
            page,
            title,
            toasts,
            placeholder,
            targets: RefCell::new(Vec::new()),
        }
    }

    pub fn page(&self) -> &adw::NavigationPage {
        &self.page
    }

    /// Replace what the view works on.
    pub fn set_targets(&self, targets: Vec<Target>) {
        let summary = selection_summary(targets.len());
        self.title.set_subtitle(&summary);
        self.placeholder.set_title(&summary);
        *self.targets.borrow_mut() = targets;
    }

    /// How many images the view holds.
    pub fn len(&self) -> usize {
        self.targets.borrow().len()
    }

    #[allow(dead_code)] // first used by the recipe notices
    pub fn toast(&self, message: &str) {
        self.toasts.add_toast(adw::Toast::new(message));
    }
}

/// "1 image selected" / "12 images selected".
pub fn selection_summary(count: usize) -> String {
    gettextrs::ngettext("{} image selected", "{} images selected", count as u32)
        .replace("{}", &count.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_summary_counts_in_singular_and_plural() {
        assert_eq!(selection_summary(1), "1 image selected");
        assert_eq!(selection_summary(12), "12 images selected");
    }
}
