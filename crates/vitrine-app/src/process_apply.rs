//! Apply, for the Process view (colour tools, PLAN E3): the dialog that asks
//! where the results go, and the one that shows the run.
//!
//! The run itself is the engine's batch runner ([`vitrine_engine::batch`]) on a
//! worker, two files at a time, each in the add-on's sandbox; what it did to
//! the index afterwards is [`crate::colour_tools::record`]. This module is only
//! the two dialogs and the choices between them.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use adw::prelude::*;
use gtk::{glib, pango};
use vitrine_engine::batch::{Backups, Destination, Format, Outcome, BACKUP_FOLDER};

/// The folder "In a new folder" makes, beside the first selected image.
pub const NEW_FOLDER: &str = "Processed";

/// The tag offered for "Tag the results"; clear the field for none.
const DEFAULT_TAG: &str = "processed";

/// What the Apply dialog was left at.
#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub destination: Destination,
    pub format: Format,
    pub include_edits: bool,
    pub keep_metadata: bool,
    /// "Tag the results": `None` for no tag.
    pub tag: Option<String>,
}

/// Where the three destinations would put things, for this selection.
#[derive(Clone, Debug, PartialEq)]
pub struct Places {
    /// `<first image's folder>/Processed`.
    pub new_folder: PathBuf,
    /// `-adjust-colours`.
    pub suffix: String,
    /// `beach.jpg → beach-adjust-colours.jpg`, from the first image.
    pub beside_example: String,
    /// The first image's name split at its extension (`beach`, `.jpg`).
    first_stem: String,
    first_ext: String,
}

impl Places {
    pub fn of(recipe: &str, first: &Path) -> Places {
        let suffix = suffix_for(recipe);
        let stem = first
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let ext = first
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy()))
            .unwrap_or_default();
        Places {
            new_folder: first.parent().unwrap_or(Path::new("/")).join(NEW_FOLDER),
            beside_example: format!("{stem}{ext} → {stem}{suffix}{ext}"),
            suffix,
            first_stem: stem,
            first_ext: ext,
        }
    }

    /// The "next to the originals" example for Format-list row `format`:
    /// `beach.jpg → beach-convert.avif` once a format is chosen.
    pub fn beside_example_as(&self, format: u32) -> String {
        let ext = match format {
            1 => ".jpg",
            2 => ".png",
            3 => ".webp",
            4 => ".avif",
            5 => ".jxl",
            _ => self.first_ext.as_str(),
        };
        format!(
            "{}{} → {}{}{ext}",
            self.first_stem, self.first_ext, self.first_stem, self.suffix
        )
    }
}

/// The filename suffix "Next to the originals" uses, from the recipe's name:
/// `Adjust colours` → `-adjust-colours`. Anything that isn't a letter or digit
/// becomes a single dash; a name with neither falls back to `-processed`.
pub fn suffix_for(recipe: &str) -> String {
    let mut slug = String::new();
    for c in recipe.chars() {
        if c.is_alphanumeric() {
            slug.extend(c.to_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        "-processed".into()
    } else {
        format!("-{slug}")
    }
}

/// The dialog's choices as the runner's terms. `destination`: 0 new folder,
/// 1 next to the originals, 2 replace. `format` is the row of the Format list:
/// keep, JPEG, PNG, WebP, AVIF, JPEG XL (all formats the add-on writes and
/// Vitrine itself shows). Replacing always includes the stored
/// rotations and crops: the index drops those instructions when a file is
/// replaced, so leaving them out of the pixels would lose them.
pub fn choice(
    places: &Places,
    destination: u32,
    format: u32,
    include_edits: bool,
    keep_metadata: bool,
    tag: &str,
) -> Choice {
    let replace = destination == 2;
    Choice {
        destination: match destination {
            0 => Destination::Folder(places.new_folder.clone()),
            1 => Destination::Beside {
                suffix: places.suffix.clone(),
            },
            _ => Destination::Replace {
                backups: Backups::Beside,
            },
        },
        format: match format {
            1 => Format::Jpeg,
            2 => Format::Png,
            3 => Format::Webp,
            4 => Format::Avif,
            5 => Format::Jxl,
            _ => Format::Keep,
        },
        include_edits: include_edits || replace,
        keep_metadata,
        tag: Some(tag.trim().to_string()).filter(|t| !t.is_empty()),
    }
}

/// Ask where the results go. `on_apply` gets the answer when Apply is pressed;
/// Cancel, Escape or closing the dialog does nothing.
pub fn present_options(
    parent: &impl IsA<gtk::Widget>,
    recipe: &str,
    count: usize,
    first: &Path,
    on_apply: impl Fn(Choice) + 'static,
) {
    let places = Places::of(recipe, first);
    let title = gettextrs::ngettext(
        "Apply {recipe} to {n} image",
        "Apply {recipe} to {n} images",
        count as u32,
    )
    .replace("{recipe}", recipe)
    .replace("{n}", &count.to_string());

    // Save the results: three radio rows.
    let where_group = adw::PreferencesGroup::builder()
        .title(gettextrs::gettext("Save the Results"))
        .description(gettextrs::gettext(
            "Your originals stay as they are unless you choose to replace them.",
        ))
        .build();
    let rows = [
        (
            gettextrs::gettext("In a New Folder"),
            format!(
                "{} · {}",
                crate::window::scope_display(&places.new_folder),
                gettextrs::gettext("recommended")
            ),
        ),
        (
            gettextrs::gettext("Next to the Originals"),
            places.beside_example.clone(),
        ),
        (
            gettextrs::gettext("Replace the Originals"),
            gettextrs::gettext(
                "A copy of each original is kept first, in an “{}” folder beside it. \
                 Tags and ratings move to the new version.",
            )
            .replace("{}", BACKUP_FOLDER),
        ),
    ];
    let mut radios: Vec<gtk::CheckButton> = Vec::new();
    let mut beside_row: Option<adw::ActionRow> = None;
    for (row_title, subtitle) in rows {
        let radio = gtk::CheckButton::builder()
            .valign(gtk::Align::Center)
            .build();
        match radios.first() {
            Some(first) => radio.set_group(Some(first)),
            None => radio.set_active(true),
        }
        let row = adw::ActionRow::builder()
            .title(row_title)
            .subtitle(subtitle)
            .activatable_widget(&radio)
            .build();
        row.add_prefix(&radio);
        where_group.add(&row);
        if radios.len() == 1 {
            beside_row = Some(row);
        }
        radios.push(radio);
    }

    let how_group = adw::PreferencesGroup::new();
    let format = adw::ComboRow::builder()
        .title(gettextrs::gettext("Format"))
        .model(&gtk::StringList::new(&[
            &gettextrs::gettext("Keep each file’s format"),
            "JPEG",
            "PNG",
            "WebP",
            "AVIF",
            "JPEG XL",
        ]))
        .build();
    let edits = adw::SwitchRow::builder()
        .title(gettextrs::gettext("Include My Rotations and Crops"))
        .active(true)
        .build();
    let metadata = adw::SwitchRow::builder()
        .title(gettextrs::gettext("Keep Camera Details (EXIF)"))
        .active(true)
        .build();
    let tag = adw::EntryRow::builder()
        .title(gettextrs::gettext("Tag the results (empty for no tag)"))
        .text(DEFAULT_TAG)
        .build();
    // The example under "Next to the Originals" follows the chosen format.
    if let Some(row) = beside_row {
        let places = places.clone();
        format.connect_selected_notify(move |format| {
            row.set_subtitle(&places.beside_example_as(format.selected()));
        });
    }
    how_group.add(&format);
    how_group.add(&edits);
    how_group.add(&metadata);
    how_group.add(&tag);

    // Replacing always bakes the rotations and crops in (see `choice`).
    radios[2].connect_toggled(glib::clone!(
        #[weak]
        edits,
        move |replace| {
            if replace.is_active() {
                edits.set_active(true);
            }
            edits.set_sensitive(!replace.is_active());
            edits.set_subtitle(&if replace.is_active() {
                gettextrs::gettext("Always included when replacing")
            } else {
                String::new()
            });
        }
    ));

    let page = adw::PreferencesPage::new();
    page.add(&where_group);
    page.add(&how_group);

    let cancel = gtk::Button::with_mnemonic(&gettextrs::gettext("_Cancel"));
    let apply = gtk::Button::builder()
        .label(gettextrs::gettext("_Apply"))
        .use_underline(true)
        .css_classes(["suggested-action"])
        .build();
    let header = adw::HeaderBar::builder()
        .show_start_title_buttons(false)
        .show_end_title_buttons(false)
        .build();
    header.pack_start(&cancel);
    header.pack_end(&apply);
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&page));

    let dialog = adw::Dialog::builder()
        .title(title)
        .content_width(520)
        .child(&toolbar)
        .default_widget(&apply)
        .build();
    cancel.connect_clicked(glib::clone!(
        #[weak]
        dialog,
        move |_| {
            dialog.close();
        }
    ));
    apply.connect_clicked(glib::clone!(
        #[weak]
        dialog,
        move |_| {
            let destination = radios.iter().position(|r| r.is_active()).unwrap_or(0) as u32;
            let chosen = choice(
                &places,
                destination,
                format.selected(),
                edits.is_active(),
                metadata.is_active(),
                &tag.text(),
            );
            dialog.close();
            on_apply(chosen);
        }
    ));
    dialog.present(Some(parent));
}

/// The dialog shown while a run is going, and after it if anything failed.
pub struct Progress {
    dialog: adw::Dialog,
    heading: gtk::Label,
    bar: gtk::ProgressBar,
    statuses: Vec<gtk::Label>,
    reasons: Vec<gtk::Label>,
    button: gtk::Button,
    total: usize,
    done: Cell<usize>,
    finished: Cell<bool>,
    /// Set by Cancel; the runner starts no further file once it is.
    pub cancel: Arc<AtomicBool>,
    /// The per-file list is drawn for at most this many files.
    listed: usize,
    closed: RefCell<Option<Box<dyn Fn()>>>,
}

/// Longest per-file list the progress dialog draws; a bigger run shows the
/// count and the bar, and its failures in the finished summary.
const LIST_MAX: usize = 300;

impl Progress {
    pub fn present(parent: &impl IsA<gtk::Widget>, sources: &[PathBuf]) -> Rc<Progress> {
        let total = sources.len();
        let heading = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .css_classes(["title-3"])
            .build();
        let bar = gtk::ProgressBar::new();
        let list = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let mut statuses = Vec::new();
        let mut reasons = Vec::new();
        for source in sources.iter().take(LIST_MAX) {
            let name = gtk::Label::builder()
                .label(
                    source
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                )
                .xalign(0.0)
                .hexpand(true)
                .ellipsize(pango::EllipsizeMode::Middle)
                .build();
            let status = gtk::Label::builder()
                .label(gettextrs::gettext("Waiting"))
                .css_classes(["dim-label"])
                .build();
            let line = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            line.append(&name);
            line.append(&status);
            let reason = gtk::Label::builder()
                .xalign(0.0)
                .wrap(true)
                .visible(false)
                .css_classes(["dim-label", "caption"])
                .build();
            let entry = gtk::Box::new(gtk::Orientation::Vertical, 2);
            entry.append(&line);
            entry.append(&reason);
            list.append(&entry);
            statuses.push(status);
            reasons.push(reason);
        }
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .max_content_height(280)
            .child(&list)
            .build();
        let note = gtk::Label::builder()
            .label(gettextrs::gettext(
                "Two files at a time. Cancel stops after the current files: \
                 what finished stays, and nothing is left half-written.",
            ))
            .xalign(0.0)
            .wrap(true)
            .css_classes(["dim-label", "caption"])
            .build();
        let button = gtk::Button::builder()
            .label(gettextrs::gettext("_Cancel"))
            .use_underline(true)
            .halign(gtk::Align::End)
            .build();
        let content = gtk::Box::new(gtk::Orientation::Vertical, 14);
        content.set_margin_top(22);
        content.set_margin_bottom(22);
        content.set_margin_start(24);
        content.set_margin_end(24);
        content.append(&heading);
        content.append(&bar);
        content.append(&scroller);
        content.append(&note);
        content.append(&button);

        let dialog = adw::Dialog::builder()
            .content_width(440)
            .child(&content)
            .can_close(false)
            .build();
        let progress = Rc::new(Progress {
            dialog,
            heading,
            bar,
            statuses,
            reasons,
            button,
            total,
            done: Cell::new(0),
            finished: Cell::new(false),
            cancel: Arc::new(AtomicBool::new(false)),
            listed: total.min(LIST_MAX),
            closed: RefCell::new(None),
        });
        progress.show_count();
        let weak = Rc::downgrade(&progress);
        progress.button.connect_clicked(move |button| {
            let Some(progress) = weak.upgrade() else {
                return;
            };
            if progress.finished.get() {
                progress.close();
            } else {
                progress.cancel.store(true, Ordering::SeqCst);
                button.set_sensitive(false);
                button.set_label(&gettextrs::gettext("Stopping…"));
            }
        });
        progress.dialog.present(Some(parent));
        progress
    }

    fn show_count(&self) {
        let done = self.done.get();
        self.heading.set_label(
            &gettextrs::gettext("Applying… {done} of {total}")
                .replace("{done}", &done.to_string())
                .replace("{total}", &self.total.to_string()),
        );
        self.bar
            .set_fraction(done as f64 / self.total.max(1) as f64);
    }

    /// File `index` finished with `outcome`.
    pub fn update(&self, index: usize, outcome: &Outcome) {
        self.done.set(self.done.get() + 1);
        self.show_count();
        if index >= self.listed {
            return;
        }
        let (text, class, reason) = match outcome {
            Outcome::Done { .. } => (gettextrs::gettext("Done"), "success", None),
            Outcome::CouldntRead { reason, .. } => (
                gettextrs::gettext("Couldn’t read"),
                "error",
                Some(reason.clone()),
            ),
            Outcome::CouldntWrite { reason, .. } => (
                gettextrs::gettext("Couldn’t write"),
                "error",
                Some(reason.clone()),
            ),
            Outcome::Cancelled { .. } => (gettextrs::gettext("Not started"), "dim-label", None),
        };
        let status = &self.statuses[index];
        status.set_label(&text);
        status.set_css_classes(&[class]);
        if let Some(reason) = reason {
            self.reasons[index].set_label(&reason);
            self.reasons[index].set_visible(true);
        }
    }

    /// The run is over. With nothing to read (every file done) the dialog
    /// goes away by itself; otherwise it stays, under `summary`, until closed.
    pub fn finish(&self, summary: &str, all_done: bool, on_closed: impl Fn() + 'static) {
        self.finished.set(true);
        *self.closed.borrow_mut() = Some(Box::new(on_closed));
        if all_done {
            self.close();
            return;
        }
        self.heading.set_label(summary);
        self.bar.set_fraction(1.0);
        self.button.set_sensitive(true);
        self.button.set_label(&gettextrs::gettext("_Close"));
        self.dialog.set_can_close(true);
        let closed = self.closed.borrow_mut().take();
        self.dialog.connect_closed(move |_| {
            if let Some(closed) = &closed {
                closed();
            }
        });
    }

    fn close(&self) {
        self.dialog.set_can_close(true);
        // Closing by button after a failed run goes through `connect_closed`;
        // an all-done run never connected it.
        let closed = self.closed.borrow_mut().take();
        self.dialog.close();
        if let Some(closed) = closed {
            closed();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_suffix_comes_from_the_recipe_name() {
        assert_eq!(suffix_for("Adjust colours"), "-adjust-colours");
        assert_eq!(
            suffix_for("Sharpen · my-warm-film.lua"),
            "-sharpen-my-warm-film-lua"
        );
        assert_eq!(suffix_for("  Équalize!! "), "-équalize");
        assert_eq!(suffix_for("···"), "-processed");
    }

    #[test]
    fn places_follow_the_first_image() {
        let p = Places::of(
            "Adjust colours",
            Path::new("/photos/Holiday 2026/beach.jpg"),
        );
        assert_eq!(p.new_folder, Path::new("/photos/Holiday 2026/Processed"));
        assert_eq!(p.beside_example, "beach.jpg → beach-adjust-colours.jpg");
        let bare = Places::of("Levels", Path::new("/x/scan"));
        assert_eq!(bare.beside_example, "scan → scan-levels");
        // the example follows the chosen format; "keep" is the file's own
        assert_eq!(p.beside_example_as(0), p.beside_example);
        assert_eq!(
            p.beside_example_as(4),
            "beach.jpg → beach-adjust-colours.avif"
        );
        assert_eq!(
            p.beside_example_as(5),
            "beach.jpg → beach-adjust-colours.jxl"
        );
    }

    #[test]
    fn the_dialog_maps_onto_the_runner() {
        let p = Places::of("Levels", Path::new("/a/b.png"));
        let c = choice(&p, 0, 0, true, true, " processed ");
        assert_eq!(c.destination, Destination::Folder("/a/Processed".into()));
        assert_eq!(c.format, Format::Keep);
        assert_eq!(c.tag.as_deref(), Some("processed"));

        let c = choice(&p, 1, 3, false, false, "  ");
        assert_eq!(
            c.destination,
            Destination::Beside {
                suffix: "-levels".into()
            }
        );
        assert_eq!(c.format, Format::Webp);
        assert_eq!(choice(&p, 0, 4, true, true, "").format, Format::Avif);
        assert_eq!(choice(&p, 0, 5, true, true, "").format, Format::Jxl);
        assert!(!c.include_edits && !c.keep_metadata);
        assert_eq!(c.tag, None);
    }

    #[test]
    fn replacing_always_includes_the_stored_edits() {
        let p = Places::of("Levels", Path::new("/a/b.png"));
        // even if the switch somehow says no
        let c = choice(&p, 2, 1, false, true, "");
        assert_eq!(
            c.destination,
            Destination::Replace {
                backups: Backups::Beside
            }
        );
        assert!(c.include_edits);
        assert_eq!(c.format, Format::Jpeg);
    }
}
