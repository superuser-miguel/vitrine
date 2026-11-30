//! The Process view (colour tools, PLAN E3): one full page, pushed over the
//! grid like Duplicates, where a recipe is chosen, previewed and applied to
//! the images that were selected when it opened.
//!
//! It exists only when the ImageMagick add-on is installed
//! ([`crate::helpers`]); without it nothing in the window leads here and
//! Preferences says where to get it.
//!
//! Layout: the recipes on the left (built-in first, then the user's scripts),
//! the image area in the middle, and on the right the chosen recipe's controls,
//! drawn from what it declared, above the exact `magick` command they amount
//! to. The image area shows the first selected image twice, before and after,
//! on a copy no larger than [`PREVIEW_MAX`] px with its stored rotation and
//! crop already in the pixels; the recipe runs on that copy in the add-on's
//! sandbox, on a worker, one run at a time, always ending on the latest
//! settings. Nothing the preview does touches the user's files. The page has
//! its own toasts: the window's overlay belongs to the grid
//! page and is covered while this one is on top.
//!
//! A recipe's `args` function is Lua, so it never runs on the main loop
//! (PLAN §16.2): every change of a control asks a worker, and only the answer
//! to the latest question is used.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use adw::prelude::*;
use gtk::{gio, glib, pango};
use vitrine_engine::batch::{self, Destination, Outcome};

use crate::compare::VitrineCompareView;
use crate::process_apply::{self, Choice, Progress};
use crate::recipes::{self, Param, ParamKind, ParamValue};
use crate::script::{FilterInfo, ScriptHost, STARTER_PREFIX};

/// The navigation tag of the page.
pub const TAG: &str = "process";

/// Width of the recipe list and of the controls panel, as drawn.
const LIST_WIDTH: i32 = 220;
const PANEL_WIDTH: i32 = 360;

/// The strip under the preview shows at most this many of the selection; the
/// rest are counted ("+88 more"). Any of the shown ones can be previewed.
const STRIP_MAX: usize = 24;
/// Size of a strip thumbnail, and the resolution it is decoded at when the
/// grid's cache doesn't already hold it.
const STRIP_W: i32 = 72;
const STRIP_H: i32 = 54;
const STRIP_LOAD_PX: u32 = 256;

/// Longest edge of the copy the preview works on.
pub const PREVIEW_MAX: u32 = 1024;

/// One image the view will work on, as it was when the view opened: later
/// changes to the grid's selection don't reach in here.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub path: PathBuf,
    /// The file's size, which decides the decode lane (0 = unknown).
    pub byte_size: i64,
    /// Empty until the indexer has reached the file.
    pub content_hash: String,
    /// The stored rotate/flip (EXIF numbering, 1 = none) and crop, which the
    /// preview and the results carry.
    pub orientation: i32,
    pub crop: Option<(f64, f64, f64, f64)>,
    /// The grid's thumbnail, if it was in memory when the view opened.
    pub thumbnail: Option<gtk::gdk::Texture>,
}

/// `(outcomes, replaced, tag) -> report`.
pub type RecordFn = Box<dyn Fn(&[Outcome], bool, Option<&str>) -> crate::colour_tools::Report>;

/// What the view needs from the window once a run has finished.
pub struct Hooks {
    /// Tell the index what the run did (rescans, moved annotations, the tag)
    /// and get the summary back: [`crate::colour_tools::record`].
    pub record: RecordFn,
    /// Originals were replaced: the view's images are no longer what is on
    /// disk. The window goes back to the grid, reloads it so nothing stale is
    /// shown, and says `summary` there.
    pub replaced: Box<dyn Fn(&str)>,
}

/// What identifies a recipe across script reloads: the script that registered
/// it and its name. The host's index is only good for one load.
type RecipeKey = (String, String);

fn key_of(info: &FilterInfo) -> RecipeKey {
    (info.script.clone(), info.name.clone())
}

fn is_builtin(info: &FilterInfo) -> bool {
    info.script.starts_with(STARTER_PREFIX)
}

/// The Process page and the state behind it.
pub struct ProcessView {
    page: adw::NavigationPage,
    title: adw::WindowTitle,
    toasts: adw::ToastOverlay,
    /// Name clashes between recipes: too long for a toast, and they ask for
    /// an edit, so they stay until acknowledged.
    notices: adw::Banner,
    /// The image area: "loading", "preview" or "message".
    stage: gtk::Stack,
    message: adw::StatusPage,
    compare: VitrineCompareView,
    /// Spins over the preview while a run is in flight.
    busy: gtk::Spinner,
    /// Why the last preview run failed, under the picture.
    preview_error: gtk::Label,
    /// The selected images, under the preview; hidden for a single image.
    strip: gtk::Box,
    strip_row: gtk::Box,
    strip_note: gtk::Label,
    /// Bumped when the strip is rebuilt, so late thumbnails are dropped.
    strip_generation: Cell<u64>,
    reset: gtk::Button,
    apply: gtk::Button,
    /// A run is going: no second one, and the view stays as it is.
    applying: Cell<bool>,
    hooks: RefCell<Option<Hooks>>,
    list: gtk::ListBox,
    panel_title: gtk::Label,
    panel_description: gtk::Label,
    controls: gtk::Box,
    command: gtk::Label,

    targets: RefCell<Vec<Target>>,
    host: RefCell<Option<Arc<ScriptHost>>>,
    recipes: RefCell<Vec<FilterInfo>>,
    current: RefCell<Option<RecipeKey>>,
    /// What each recipe's controls were left at, kept while the app runs so
    /// switching recipes (or reopening the view) doesn't lose a setting.
    values: RefCell<HashMap<RecipeKey, HashMap<String, ParamValue>>>,
    /// The current recipe's arguments at the current settings, once the worker
    /// has answered; `None` while unknown or when the recipe failed.
    args: RefCell<Option<Vec<String>>>,
    /// Bumped for every question put to the worker; an answer to an older
    /// question is dropped.
    args_generation: Cell<u64>,
    /// Where the preview's files live: the app's own cache, wiped at start.
    preview_dir: PathBuf,
    /// The copy the preview works on, once decoded and written.
    proxy: RefCell<Option<PathBuf>>,
    /// Bumped whenever another image becomes the previewed one; work for an
    /// earlier image is dropped when it comes back.
    proxy_generation: Cell<u64>,
    /// One preview run at a time; a change meanwhile asks for one more.
    running: Cell<bool>,
    rerun: Cell<bool>,
    /// Numbers the output files, so a late run can't overwrite a newer one's.
    run_serial: Cell<u64>,
    /// Name notices already shown, so each appears once per change.
    shown_notices: RefCell<Vec<String>>,
    /// Set while the list is rebuilt, when selection signals are our own doing.
    rebuilding: Cell<bool>,
}

impl ProcessView {
    pub fn new() -> Rc<Self> {
        let title = adw::WindowTitle::new(&gettextrs::gettext("Process"), "");
        let header = adw::HeaderBar::new();
        header.set_title_widget(Some(&title));
        let reset = gtk::Button::builder()
            .label(gettextrs::gettext("Reset"))
            .tooltip_text(gettextrs::gettext(
                "Put this recipe's controls back to their defaults",
            ))
            .sensitive(false)
            .build();
        let apply = gtk::Button::builder()
            .css_classes(["suggested-action"])
            .sensitive(false)
            .build();
        header.pack_end(&apply);
        header.pack_end(&reset);

        // Left: the recipes.
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::Browse)
            .css_classes(["navigation-sidebar"])
            .build();
        list.update_property(&[gtk::accessible::Property::Label(&gettextrs::gettext(
            "Recipes",
        ))]);
        let list_scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .width_request(LIST_WIDTH)
            .child(&list)
            .build();

        // Middle: the image area.
        let compare = VitrineCompareView::default();
        compare.set_tooltip_text(Some(&gettextrs::gettext(
            "Drag the divider, or use the arrow keys, to compare",
        )));
        compare.update_property(&[gtk::accessible::Property::Label(&gettextrs::gettext(
            "Before and after",
        ))]);
        let corner = |text: String, align: gtk::Align| {
            gtk::Label::builder()
                .label(text)
                .halign(align)
                .valign(gtk::Align::End)
                .margin_start(12)
                .margin_end(12)
                .margin_bottom(12)
                .can_target(false)
                .css_classes(["osd", "caption-heading", "preview-corner"])
                .build()
        };
        let busy = gtk::Spinner::builder()
            .halign(gtk::Align::End)
            .valign(gtk::Align::Start)
            .margin_top(12)
            .margin_end(12)
            .can_target(false)
            .visible(false)
            .build();
        let picture = gtk::Overlay::new();
        picture.set_child(Some(&compare));
        picture.add_overlay(&corner(gettextrs::gettext("Before"), gtk::Align::Start));
        picture.add_overlay(&corner(gettextrs::gettext("After"), gtk::Align::End));
        picture.add_overlay(&busy);
        let preview_error = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .max_width_chars(10)
            .visible(false)
            .css_classes(["error", "caption"])
            .build();
        let preview_page = gtk::Box::new(gtk::Orientation::Vertical, 8);
        preview_page.set_margin_top(12);
        preview_page.set_margin_bottom(12);
        preview_page.set_margin_start(12);
        preview_page.set_margin_end(12);
        preview_page.append(&picture);
        preview_page.append(&preview_error);
        let loading = gtk::Spinner::builder()
            .spinning(true)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .width_request(32)
            .height_request(32)
            .build();
        let message = adw::StatusPage::builder()
            .icon_name("image-missing-symbolic")
            .build();
        let stage = gtk::Stack::builder().hexpand(true).vexpand(true).build();
        stage.add_named(&loading, Some("loading"));
        stage.add_named(&preview_page, Some("preview"));
        stage.add_named(&message, Some("message"));

        // Right: the chosen recipe.
        let panel_title = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .max_width_chars(10)
            .css_classes(["title-4"])
            .build();
        let panel_description = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .max_width_chars(10)
            .css_classes(["dim-label", "caption"])
            .build();
        let controls = gtk::Box::new(gtk::Orientation::Vertical, 18);
        let command_caption = gtk::Label::builder()
            .label(gettextrs::gettext("The command"))
            .xalign(0.0)
            .css_classes(["dim-label", "caption-heading"])
            .build();
        let command = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .max_width_chars(10)
            .selectable(true)
            .css_classes(["monospace", "caption"])
            .build();
        let command_card = gtk::Box::new(gtk::Orientation::Vertical, 6);
        command_card.add_css_class("card");
        for edge in [&command_caption, &command] {
            edge.set_margin_start(12);
            edge.set_margin_end(12);
        }
        command_caption.set_margin_top(12);
        command.set_margin_bottom(12);
        command_card.append(&command_caption);
        command_card.append(&command);

        let heading = gtk::Box::new(gtk::Orientation::Vertical, 4);
        heading.append(&panel_title);
        heading.append(&panel_description);
        let panel = gtk::Box::new(gtk::Orientation::Vertical, 18);
        panel.set_margin_top(18);
        panel.set_margin_bottom(18);
        panel.set_margin_start(18);
        panel.set_margin_end(18);
        panel.append(&heading);
        panel.append(&controls);
        panel.append(&command_card);
        let panel_scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .width_request(PANEL_WIDTH)
            .child(&panel)
            .build();

        let body = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        body.append(&list_scroller);
        body.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        // Under it: the selection. Click one to preview it.
        let strip = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let strip_scroller = gtk::ScrolledWindow::builder()
            .vscrollbar_policy(gtk::PolicyType::Never)
            .hexpand(true)
            .child(&strip)
            .build();
        let strip_note = gtk::Label::builder()
            .xalign(0.0)
            .css_classes(["dim-label", "caption"])
            .build();
        let strip_row = gtk::Box::new(gtk::Orientation::Vertical, 6);
        strip_row.set_margin_start(12);
        strip_row.set_margin_end(12);
        strip_row.set_margin_bottom(12);
        strip_row.append(&strip_scroller);
        strip_row.append(&strip_note);
        let centre = gtk::Box::new(gtk::Orientation::Vertical, 0);
        centre.append(&stage);
        centre.append(&strip_row);
        body.append(&centre);
        body.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        body.append(&panel_scroller);
        // The three columns have a real minimum width. Inside a scroller the
        // page itself has none, so the window can still be tiled narrow (V-29);
        // a narrow window scrolls sideways.
        let body_scroller = gtk::ScrolledWindow::builder()
            .vscrollbar_policy(gtk::PolicyType::Never)
            .child(&body)
            .build();

        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&body_scroller));
        let notices = adw::Banner::builder()
            .button_label(gettextrs::gettext("_OK"))
            .build();
        notices.connect_button_clicked(|banner| banner.set_revealed(false));
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.add_top_bar(&notices);
        toolbar.set_content(Some(&toasts));

        let page = adw::NavigationPage::builder()
            .title(gettextrs::gettext("Process"))
            .tag(TAG)
            .child(&toolbar)
            .build();

        let view = Rc::new(ProcessView {
            page,
            title,
            toasts,
            notices,
            stage,
            message,
            compare,
            busy,
            preview_error,
            strip,
            strip_row,
            strip_note,
            strip_generation: Cell::new(0),
            reset,
            apply,
            applying: Cell::new(false),
            hooks: RefCell::new(None),
            list,
            panel_title,
            panel_description,
            controls,
            command,
            targets: RefCell::new(Vec::new()),
            host: RefCell::new(None),
            recipes: RefCell::new(Vec::new()),
            current: RefCell::new(None),
            values: RefCell::new(HashMap::new()),
            args: RefCell::new(None),
            args_generation: Cell::new(0),
            preview_dir: preview_dir(),
            proxy: RefCell::new(None),
            proxy_generation: Cell::new(0),
            running: Cell::new(false),
            rerun: Cell::new(false),
            run_serial: Cell::new(0),
            shown_notices: RefCell::new(Vec::new()),
            rebuilding: Cell::new(false),
        });

        let weak = Rc::downgrade(&view);
        view.list.connect_row_selected(move |_, row| {
            let (Some(view), Some(row)) = (weak.upgrade(), row) else {
                return;
            };
            if view.rebuilding.get() {
                return;
            }
            let key = view.recipes.borrow().get(row.index() as usize).map(key_of);
            if let Some(key) = key {
                view.show_recipe(key);
            }
        });
        // "Recipes" above the built-in ones, "From scripts" above the user's.
        let weak = Rc::downgrade(&view);
        view.list.set_header_func(move |row, before| {
            let Some(view) = weak.upgrade() else { return };
            let recipes = view.recipes.borrow();
            let builtin = |r: &gtk::ListBoxRow| recipes.get(r.index() as usize).map(is_builtin);
            let text = match (before.and_then(builtin), builtin(row)) {
                (None, Some(true)) => Some(gettextrs::gettext("Recipes")),
                (None | Some(true), Some(false)) => Some(gettextrs::gettext("From scripts")),
                _ => None,
            };
            let header = text.map(|text| {
                gtk::Label::builder()
                    .label(text)
                    .xalign(0.0)
                    .margin_top(12)
                    .margin_bottom(6)
                    .margin_start(12)
                    .margin_end(12)
                    .css_classes(["dim-label", "caption-heading"])
                    .build()
            });
            row.set_header(header.as_ref());
        });
        // The shape on the picture was moved or resized: that is the current
        // recipe's region control changing, like a slider.
        let weak = Rc::downgrade(&view);
        view.compare.connect_region_changed(move |region| {
            let Some(view) = weak.upgrade() else { return };
            let Some(info) = view.current_info() else {
                return;
            };
            let Some(param) = info.params.iter().find(|p| p.kind == ParamKind::Region) else {
                return;
            };
            view.values
                .borrow_mut()
                .entry(key_of(&info))
                .or_default()
                .insert(param.key.clone(), ParamValue::Region(region));
            view.settings_changed();
        });

        let weak = Rc::downgrade(&view);
        view.reset.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.reset_current();
            }
        });
        let weak = Rc::downgrade(&view);
        view.apply.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.ask_and_apply();
            }
        });
        view.show_no_recipe();
        view
    }

    pub fn set_hooks(&self, hooks: Hooks) {
        *self.hooks.borrow_mut() = Some(hooks);
    }

    /// Apply is offered once the recipe has answered with its arguments (an
    /// empty answer still applies: rotations, crops or a new format), and not
    /// during a run.
    fn update_apply(&self) {
        self.apply
            .set_sensitive(self.args.borrow().is_some() && !self.applying.get());
    }

    /// The Apply dialog, then the run.
    fn ask_and_apply(self: &Rc<Self>) {
        let (Some(info), Some(first)) = (
            self.current_info(),
            self.targets.borrow().first().map(|t| t.path.clone()),
        ) else {
            return;
        };
        let weak = Rc::downgrade(self);
        process_apply::present_options(
            &self.page,
            &info.name,
            self.targets.borrow().len(),
            &first,
            move |choice| {
                if let Some(view) = weak.upgrade() {
                    view.run(choice);
                }
            },
        );
    }

    /// Run the current recipe at the current settings over every image the
    /// view holds, as `choice` says, then tell the index and say what happened.
    fn run(self: &Rc<Self>, choice: Choice) {
        let (Some(recipe), Some(magick)) = (
            self.args.borrow().clone(),
            crate::helpers::Sandboxed::magick(),
        ) else {
            return;
        };
        if self.applying.replace(true) {
            return;
        }
        self.update_apply();
        let targets = self.targets.borrow().clone();
        let replaced = matches!(choice.destination, Destination::Replace { .. });
        // One run at a time (`applying`), so whatever is in the scratch folder
        // is what an interrupted earlier run left.
        let _ = std::fs::remove_dir_all(apply_dir());
        let job = batch::Job {
            items: targets
                .iter()
                .map(|t| batch::Item {
                    source: t.path.clone(),
                    content_hash: t.content_hash.clone(),
                    orientation: t.orientation as i64,
                    crop: t.crop,
                })
                .collect(),
            recipe,
            destination: choice.destination.clone(),
            format: choice.format,
            include_edits: choice.include_edits,
            keep_metadata: choice.keep_metadata,
            workers: 2,
            // Beside the preview's folder, not in it: that one is emptied
            // whenever another image is previewed.
            scratch: apply_dir(),
        };
        let sources: Vec<PathBuf> = targets.iter().map(|t| t.path.clone()).collect();
        let progress = Progress::present(&self.page, &sources);
        let cancel = progress.cancel.clone();
        let (sender, receiver) = async_channel::unbounded::<(usize, Outcome)>();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let started = std::time::Instant::now();
            let worker = gio::spawn_blocking(move || {
                batch::run(&job, &magick, &cancel, &|index, outcome| {
                    let _ = sender.send_blocking((index, outcome.clone()));
                })
            });
            // Ends when the runner has returned and dropped its sender.
            while let Ok((index, outcome)) = receiver.recv().await {
                progress.update(index, &outcome);
            }
            let outcomes = worker.await.unwrap_or_default();
            let Some(view) = weak.upgrade() else { return };
            view.applying.set(false);
            view.update_apply();

            let report = match view.hooks.borrow().as_ref() {
                Some(hooks) => (hooks.record)(&outcomes, replaced, choice.tag.as_deref()),
                None => crate::colour_tools::Report::default(),
            };
            let summary = report.summary();
            if crate::debug::enabled() {
                eprintln!(
                    "VDBG-PROCESS applied files={} ms={} summary={summary:?}",
                    outcomes.len(),
                    started.elapsed().as_millis()
                );
            }
            let all_done =
                !outcomes.is_empty() && outcomes.iter().all(|o| matches!(o, Outcome::Done { .. }));
            let folder = report.folder.clone();
            let weak = Rc::downgrade(&view);
            progress.finish(&summary.clone(), all_done, move || {
                let Some(view) = weak.upgrade() else { return };
                if replaced && report.saved > 0 {
                    if let Some(hooks) = view.hooks.borrow().as_ref() {
                        (hooks.replaced)(&summary);
                    }
                    return;
                }
                let toast = adw::Toast::new(&summary);
                if let Some(folder) = folder.as_ref().and_then(|f| f.to_str()) {
                    toast.set_button_label(Some(&gettextrs::gettext("Show")));
                    let folder = folder.to_string();
                    let weak = Rc::downgrade(&view);
                    toast.connect_button_clicked(move |_| {
                        if let Some(view) = weak.upgrade() {
                            let _ = view
                                .page
                                .activate_action("win.browse-folder", Some(&folder.to_variant()));
                        }
                    });
                }
                view.toasts.add_toast(toast);
            });
        });
    }

    /// Dev aid (`VITRINE_APPLY=dialog|folder|beside|replace`): open the Apply
    /// dialog, or run with that destination and the dialog's other defaults.
    pub fn apply_for_dev(self: &Rc<Self>, what: &str) {
        let destination = match what {
            "dialog" => return self.ask_and_apply(),
            "beside" => 1,
            "replace" => 2,
            _ => 0,
        };
        let (Some(info), Some(first)) = (
            self.current_info(),
            self.targets.borrow().first().map(|t| t.path.clone()),
        ) else {
            return;
        };
        let places = process_apply::Places::of(&info.name, &first);
        self.run(process_apply::choice(
            &places,
            destination,
            0,
            true,
            true,
            "processed",
        ));
    }

    pub fn page(&self) -> &adw::NavigationPage {
        &self.page
    }

    /// Replace what the view works on.
    pub fn set_targets(self: &Rc<Self>, targets: Vec<Target>) {
        // "12 images selected · preview on a 1024 px copy"
        self.title.set_subtitle(&format!(
            "{} · {}",
            selection_summary(targets.len()),
            gettextrs::gettext("preview on a {} px copy").replace("{}", &PREVIEW_MAX.to_string())
        ));
        // "Apply to 12…"
        self.apply.set_label(
            &gettextrs::ngettext("Apply to {}…", "Apply to {}…", targets.len() as u32)
                .replace("{}", &targets.len().to_string()),
        );
        *self.targets.borrow_mut() = targets;
        self.build_strip();
        self.show_target(0);
    }

    /// One small picture per selected image (the first [`STRIP_MAX`]); the
    /// chosen one is the image in the preview.
    fn build_strip(self: &Rc<Self>) {
        let generation = self.strip_generation.get() + 1;
        self.strip_generation.set(generation);
        clear(&self.strip);
        let targets = self.targets.borrow().clone();
        self.strip_row.set_visible(targets.len() > 1);
        if targets.len() < 2 {
            return;
        }
        self.strip_note
            .set_label(&strip_note(targets.len(), STRIP_MAX));

        let mut first: Option<gtk::ToggleButton> = None;
        let mut waiting = Vec::new();
        for (index, target) in targets.iter().take(STRIP_MAX).enumerate() {
            let picture = gtk::Picture::builder()
                .content_fit(gtk::ContentFit::Cover)
                .can_shrink(true)
                .width_request(STRIP_W)
                .height_request(STRIP_H)
                .build();
            let name = target
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let button = gtk::ToggleButton::builder()
                .child(&picture)
                .tooltip_text(&name)
                .css_classes(["flat", "strip-thumb"])
                .overflow(gtk::Overflow::Hidden)
                .build();
            button.update_property(&[gtk::accessible::Property::Label(&name)]);
            match &first {
                Some(group) => button.set_group(Some(group)),
                None => {
                    button.set_active(true);
                    first = Some(button.clone());
                }
            }
            let weak = Rc::downgrade(self);
            button.connect_toggled(move |button| {
                if !button.is_active() {
                    return;
                }
                if let Some(view) = weak.upgrade() {
                    view.show_target(index);
                }
            });
            match &target.thumbnail {
                Some(texture) => picture.set_paintable(Some(texture)),
                None => waiting.push((picture.downgrade(), target.clone())),
            }
            self.strip.append(&button);
        }

        // Whatever the grid didn't have in memory is decoded here, one at a
        // time behind the same gates as every other thumbnail.
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            for (picture, target) in waiting {
                let current = weak
                    .upgrade()
                    .is_some_and(|view| view.strip_generation.get() == generation);
                if !current {
                    return;
                }
                let file = gio::File::for_path(&target.path);
                let Ok(texture) =
                    crate::decode::thumbnail(&file, STRIP_LOAD_PX, target.byte_size).await
                else {
                    continue;
                };
                let texture =
                    crate::thumbnails::transform_cpu(texture, target.orientation, target.crop)
                        .await;
                if let (Some(picture), Some(texture)) = (picture.upgrade(), texture) {
                    picture.set_paintable(Some(&texture));
                }
            }
        });
    }

    /// Make target `index` the previewed image: decode it at preview size with
    /// its stored rotation and crop, show it, and write the copy magick reads.
    fn show_target(self: &Rc<Self>, index: usize) {
        let generation = self.proxy_generation.get() + 1;
        self.proxy_generation.set(generation);
        *self.proxy.borrow_mut() = None;
        self.compare.set_textures(None, None);
        self.preview_error.set_visible(false);
        self.stage.set_visible_child_name("loading");
        let Some(target) = self.targets.borrow().get(index).cloned() else {
            return;
        };
        let path = self.preview_dir.join(format!("proxy-{generation}.png"));
        let dir = self.preview_dir.clone();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let started = std::time::Instant::now();
            let file = gio::File::for_path(&target.path);
            let texture = crate::decode::full(&file, PREVIEW_MAX, target.byte_size)
                .await
                .ok();
            let texture = match texture {
                Some(t) => crate::thumbnails::downscale_cpu(t, PREVIEW_MAX).await,
                None => None,
            };
            let texture = match texture {
                Some(t) => {
                    crate::thumbnails::transform_cpu(t, target.orientation, target.crop).await
                }
                None => None,
            };
            // The copy on disk: the same pixels the left half shows.
            let written = match texture.clone() {
                Some(texture) => {
                    let path = path.clone();
                    gio::spawn_blocking(move || {
                        std::fs::create_dir_all(&dir)?;
                        // Earlier images' copies are of no use any more.
                        for old in std::fs::read_dir(&dir)?.flatten() {
                            let _ = std::fs::remove_file(old.path());
                        }
                        std::fs::write(&path, texture.save_to_png_bytes())
                    })
                    .await
                    .is_ok_and(|r| r.is_ok())
                }
                None => false,
            };
            let Some(view) = weak.upgrade() else { return };
            if view.proxy_generation.get() != generation {
                return; // another image was chosen meanwhile
            }
            let (Some(texture), true) = (texture, written) else {
                view.message
                    .set_title(&gettextrs::gettext("Couldn’t Read This Image"));
                view.message.set_description(Some(
                    &target
                        .path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                ));
                view.stage.set_visible_child_name("message");
                return;
            };
            if crate::debug::enabled() {
                eprintln!(
                    "VDBG-PROCESS proxy {}x{} ms={}",
                    texture.width(),
                    texture.height(),
                    started.elapsed().as_millis()
                );
            }
            view.compare.set_textures(Some(texture), None);
            *view.proxy.borrow_mut() = Some(path);
            view.stage.set_visible_child_name("preview");
            view.request_preview();
        });
    }

    /// Bring the "after" side up to date with the current arguments. One run
    /// at a time: a request during a run is remembered and served when it
    /// ends, from whatever the settings are by then.
    fn request_preview(self: &Rc<Self>) {
        let Some(proxy) = self.proxy.borrow().clone() else {
            return; // the copy isn't ready; its arrival asks again
        };
        let args = self.args.borrow().clone();
        let Some(args) = args.filter(|a| !a.is_empty()) else {
            // Nothing to run (no change, or the recipe failed): show the image
            // as it is. A run still in flight is for settings since left.
            self.compare.set_after(None);
            self.preview_error.set_visible(false);
            self.rerun.set(false);
            return;
        };
        if self.running.get() {
            self.rerun.set(true);
            return;
        }
        let Some(magick) = crate::helpers::Sandboxed::magick() else {
            return; // the view is only reachable with the add-on
        };
        self.running.set(true);
        self.busy.set_visible(true);
        self.busy.set_spinning(true);
        let serial = self.run_serial.get() + 1;
        self.run_serial.set(serial);
        let output = self.preview_dir.join(format!("after-{serial}.png"));
        let generation = self.proxy_generation.get();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let started = std::time::Instant::now();
            let ran_args = args.clone();
            let proxy_used = proxy.clone();
            let result = gio::spawn_blocking(move || {
                vitrine_engine::batch::preview(&magick, &proxy, &args, &output)?;
                let bytes = std::fs::read(&output).map_err(|e| e.to_string());
                let _ = std::fs::remove_file(&output);
                gtk::gdk::Texture::from_bytes(&glib::Bytes::from_owned(bytes?))
                    .map_err(|e| e.to_string())
            })
            .await
            .unwrap_or_else(|_| Err("the preview stopped unexpectedly".into()));
            let Some(view) = weak.upgrade() else { return };
            view.running.set(false);
            let again = view.rerun.replace(false);
            let stale_image = view.proxy_generation.get() != generation;
            // A run the settings have since left as "no change" is not shown.
            let wanted = again
                || view
                    .args
                    .borrow()
                    .as_ref()
                    .is_some_and(|now| *now == ran_args);
            if !stale_image && wanted {
                match result {
                    Ok(texture) => {
                        if crate::debug::enabled() {
                            eprintln!(
                                "VDBG-PROCESS preview ms={} {}",
                                started.elapsed().as_millis(),
                                command_line(&ran_args)
                            );
                        }
                        dump_for_dev(&proxy_used, &texture, &ran_args);
                        view.compare.set_after(Some(texture));
                        view.preview_error.set_visible(false);
                    }
                    Err(reason) => {
                        view.compare.set_after(None);
                        view.preview_error.set_label(
                            &gettextrs::gettext("The preview failed: {}").replace("{}", &reason),
                        );
                        view.preview_error.set_visible(true);
                    }
                }
            }
            if again {
                view.request_preview();
            } else {
                view.busy.set_spinning(false);
                view.busy.set_visible(false);
            }
        });
    }

    /// How many images the view holds.
    pub fn len(&self) -> usize {
        self.targets.borrow().len()
    }

    /// Take the recipes of `host` (at open, and again whenever the scripts were
    /// reloaded). The chosen recipe and every setting survive if the recipe is
    /// still there; settings a recipe no longer declares fall away.
    pub fn set_host(self: &Rc<Self>, host: Arc<ScriptHost>) {
        let same = self
            .host
            .borrow()
            .as_ref()
            .is_some_and(|old| Arc::ptr_eq(old, &host));
        if same {
            return;
        }
        let recipes = host.filters();
        let notices = host.filter_notices();
        *self.host.borrow_mut() = Some(host);

        self.rebuilding.set(true);
        self.list.remove_all();
        for info in &recipes {
            let label = gtk::Label::builder()
                .label(&info.label)
                .xalign(0.0)
                .ellipsize(pango::EllipsizeMode::End)
                .build();
            let row = gtk::ListBoxRow::builder().child(&label).build();
            row.set_tooltip_text(Some(&if info.description.is_empty() {
                info.label.clone()
            } else {
                format!("{}\n{}", info.label, info.description)
            }));
            self.list.append(&row);
        }
        *self.recipes.borrow_mut() = recipes;
        self.list.invalidate_headers();

        // Stay on the chosen recipe, else start on the first.
        let wanted = self.current.borrow().clone();
        let position = {
            let recipes = self.recipes.borrow();
            wanted
                .and_then(|key| recipes.iter().position(|r| key_of(r) == key))
                .or(if recipes.is_empty() { None } else { Some(0) })
        };
        match position {
            Some(position) => {
                self.list
                    .select_row(self.list.row_at_index(position as i32).as_ref());
                let key = key_of(&self.recipes.borrow()[position]);
                self.rebuilding.set(false);
                self.show_recipe(key);
            }
            None => {
                self.rebuilding.set(false);
                self.show_no_recipe();
            }
        }

        // Name clashes are said once per change, here, where recipes are used.
        let fresh = recipes::fresh_notices(&self.shown_notices.borrow(), &notices);
        if !fresh.is_empty() {
            self.notices.set_title(&fresh.join("\n"));
            self.notices.set_revealed(true);
        } else if notices.is_empty() {
            self.notices.set_revealed(false);
        }
        *self.shown_notices.borrow_mut() = notices;
    }

    /// Dev aid (`VITRINE_RECIPE=<name>[:key=value,…]`): choose a recipe by name
    /// and set some of its controls, as if by hand. A region is written
    /// `x/y/w/h` or `x/y/w/h/rect`.
    pub fn choose_for_dev(self: &Rc<Self>, spec: &str) {
        let (name, settings) = spec.split_once(':').unwrap_or((spec, ""));
        let found = {
            let recipes = self.recipes.borrow();
            recipes
                .iter()
                .position(|r| r.label == name)
                .map(|i| (i, recipes[i].clone()))
        };
        let Some((position, info)) = found else {
            eprintln!("VDBG-PROCESS no recipe named {name:?}");
            return;
        };
        let mut given = HashMap::new();
        for pair in settings.split(',').filter(|s| !s.is_empty()) {
            let Some((k, v)) = pair.split_once('=') else {
                continue;
            };
            let value = match v {
                "true" => ParamValue::Bool(true),
                "false" => ParamValue::Bool(false),
                _ => region_for_dev(v).unwrap_or_else(|| {
                    v.parse::<f64>()
                        .map(ParamValue::Num)
                        .unwrap_or_else(|_| ParamValue::Text(v.to_string()))
                }),
            };
            given.insert(k.to_string(), value);
        }
        let key = key_of(&info);
        self.values.borrow_mut().insert(key.clone(), given);
        *self.current.borrow_mut() = None;
        self.list
            .select_row(self.list.row_at_index(position as i32).as_ref());
        // Selecting the row that is already selected says nothing: show it here.
        if self.current.borrow().is_none() {
            self.show_recipe(key);
        }
    }

    /// Dev aid (`VITRINE_STRIP=<n>`): preview the n-th image of the strip
    /// (0-based), as if it had been clicked.
    pub fn choose_target_for_dev(&self, index: usize) {
        let mut child = self.strip.first_child();
        for _ in 0..index {
            child = child.and_then(|c| c.next_sibling());
        }
        if let Some(button) = child.and_downcast::<gtk::ToggleButton>() {
            button.set_active(true);
        }
    }

    fn current_info(&self) -> Option<FilterInfo> {
        let key = self.current.borrow().clone()?;
        self.recipes
            .borrow()
            .iter()
            .find(|r| key_of(r) == key)
            .cloned()
    }

    /// The current recipe's settings, every declared control once, in range.
    fn settings(&self, info: &FilterInfo) -> Vec<(String, ParamValue)> {
        let values = self.values.borrow();
        let empty = HashMap::new();
        recipes::coerce(&info.params, values.get(&key_of(info)).unwrap_or(&empty))
    }

    fn show_no_recipe(&self) {
        *self.current.borrow_mut() = None;
        *self.args.borrow_mut() = None;
        self.args_generation.set(self.args_generation.get() + 1);
        self.panel_title
            .set_label(&gettextrs::gettext("No recipes"));
        self.panel_description.set_label(&gettextrs::gettext(
            "The built-in recipes could not be loaded.",
        ));
        clear(&self.controls);
        self.compare.set_region(None);
        self.command.set_label("");
        self.reset.set_sensitive(false);
        self.update_apply();
    }

    /// Put recipe `key` in the panel: its name, what it does, one control per
    /// declared parameter at its remembered setting.
    fn show_recipe(self: &Rc<Self>, key: RecipeKey) {
        *self.current.borrow_mut() = Some(key);
        let Some(info) = self.current_info() else {
            self.show_no_recipe();
            return;
        };
        self.panel_title.set_label(&info.label);
        self.panel_description.set_label(&info.description);
        self.panel_description
            .set_visible(!info.description.is_empty());

        clear(&self.controls);
        let settings = self.settings(&info);
        // A region control is also the shape on the picture.
        self.compare
            .set_region(settings.iter().find_map(|(_, value)| match value {
                ParamValue::Region(region) => Some(*region),
                _ => None,
            }));
        for (param, (_, value)) in info.params.iter().zip(settings) {
            self.controls.append(&self.control_for(&info, param, value));
        }
        self.controls.set_visible(!info.params.is_empty());
        self.settings_changed();
    }

    /// One labelled control for `param`, starting at `value`.
    fn control_for(
        self: &Rc<Self>,
        info: &FilterInfo,
        param: &Param,
        value: ParamValue,
    ) -> gtk::Widget {
        let recipe = key_of(info);
        let name = gtk::Label::builder()
            .label(&param.label)
            .xalign(0.0)
            .hexpand(true)
            .build();
        // Stores a control's new value and recomputes the command.
        let store = {
            let weak = Rc::downgrade(self);
            let param_key = param.key.clone();
            move |value: ParamValue| {
                let Some(view) = weak.upgrade() else { return };
                view.values
                    .borrow_mut()
                    .entry(recipe.clone())
                    .or_default()
                    .insert(param_key.clone(), value);
                view.settings_changed();
            }
        };

        match &param.kind {
            ParamKind::Float { .. } | ParamKind::Int { .. } => {
                let (min, max, step) = match param.kind {
                    ParamKind::Float { min, max, step } => (min, max, step),
                    ParamKind::Int { min, max } => (min as f64, max as f64, 1.0),
                    _ => unreachable!(),
                };
                let whole = matches!(param.kind, ParamKind::Int { .. });
                let start = match value {
                    ParamValue::Num(v) => v,
                    ParamValue::Int(v) => v as f64,
                    _ => min,
                };
                let default = match param.default {
                    ParamValue::Num(v) => v,
                    ParamValue::Int(v) => v as f64,
                    _ => min,
                };
                let shown = gtk::Label::builder()
                    .label(number_label(start, min, step))
                    .css_classes(["dim-label", "numeric"])
                    .build();
                let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, min, max, step);
                scale.set_draw_value(false);
                scale.set_increments(step, step * 10.0);
                // A notch at the default, so "unchanged" is easy to find again.
                scale.add_mark(default, gtk::PositionType::Bottom, None);
                scale.set_value(start);
                scale.update_relation(&[gtk::accessible::Relation::LabelledBy(&[
                    name.upcast_ref()
                ])]);
                scale.connect_value_changed(glib::clone!(
                    #[weak]
                    shown,
                    move |scale| {
                        let v = scale.value();
                        shown.set_label(&number_label(v, min, step));
                        store(if whole {
                            ParamValue::Int(v.round() as i64)
                        } else {
                            ParamValue::Num(v)
                        });
                    }
                ));
                let top = gtk::Box::new(gtk::Orientation::Horizontal, 12);
                top.append(&name);
                top.append(&shown);
                let column = gtk::Box::new(gtk::Orientation::Vertical, 2);
                column.append(&top);
                column.append(&scale);
                column.upcast()
            }
            ParamKind::Enum { options } => {
                let labels: Vec<&str> = options.iter().map(|(_, label)| label.as_str()).collect();
                let dropdown = gtk::DropDown::from_strings(&labels);
                let chosen = match &value {
                    ParamValue::Text(v) => options.iter().position(|(o, _)| o == v),
                    _ => None,
                };
                dropdown.set_selected(chosen.unwrap_or(0) as u32);
                dropdown.update_relation(&[gtk::accessible::Relation::LabelledBy(&[
                    name.upcast_ref()
                ])]);
                let options = options.clone();
                dropdown.connect_selected_notify(move |dropdown| {
                    if let Some((value, _)) = options.get(dropdown.selected() as usize) {
                        store(ParamValue::Text(value.clone()));
                    }
                });
                let column = gtk::Box::new(gtk::Orientation::Vertical, 6);
                column.append(&name);
                column.append(&dropdown);
                column.upcast()
            }
            ParamKind::Bool => {
                let switch = gtk::Switch::builder()
                    .active(matches!(value, ParamValue::Bool(true)))
                    .valign(gtk::Align::Center)
                    .build();
                switch.update_relation(&[gtk::accessible::Relation::LabelledBy(&[
                    name.upcast_ref()
                ])]);
                switch.connect_active_notify(move |switch| {
                    store(ParamValue::Bool(switch.is_active()));
                });
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
                row.append(&name);
                row.append(&switch);
                row.upcast()
            }
            ParamKind::Region => {
                // The shape itself is on the picture; here, which shape it is.
                let ellipse = !matches!(value, ParamValue::Region(r) if !r.ellipse);
                let dropdown = gtk::DropDown::from_strings(&[
                    &gettextrs::gettext("Ellipse"),
                    &gettextrs::gettext("Rectangle"),
                ]);
                dropdown.set_selected(if ellipse { 0 } else { 1 });
                dropdown.set_valign(gtk::Align::Center);
                dropdown.update_relation(&[gtk::accessible::Relation::LabelledBy(&[
                    name.upcast_ref()
                ])]);
                let weak = Rc::downgrade(self);
                dropdown.connect_selected_notify(move |dropdown| {
                    let Some(view) = weak.upgrade() else { return };
                    // The shape as it is now on the picture, in the other form.
                    let Some(region) = view.current_region() else {
                        return;
                    };
                    let region = recipes::Region {
                        ellipse: dropdown.selected() == 0,
                        ..region
                    };
                    view.compare.set_region(Some(region));
                    store(ParamValue::Region(region));
                });
                let hint = gtk::Label::builder()
                    .label(gettextrs::gettext(
                        "Drag the shape on the picture to move it, or one of its handles to resize it.",
                    ))
                    .xalign(0.0)
                    .wrap(true)
                    .css_classes(["dim-label", "caption"])
                    .build();
                let top = gtk::Box::new(gtk::Orientation::Horizontal, 12);
                top.append(&name);
                top.append(&dropdown);
                let column = gtk::Box::new(gtk::Orientation::Vertical, 6);
                column.append(&top);
                column.append(&hint);
                column.upcast()
            }
        }
    }

    /// The current recipe's region, where its control stands now.
    fn current_region(&self) -> Option<recipes::Region> {
        let info = self.current_info()?;
        self.settings(&info)
            .into_iter()
            .find_map(|(_, value)| match value {
                ParamValue::Region(region) => Some(region),
                _ => None,
            })
    }

    /// Reset: the current recipe's controls back to what it declared.
    fn reset_current(self: &Rc<Self>) {
        let Some(key) = self.current.borrow().clone() else {
            return;
        };
        self.values.borrow_mut().remove(&key);
        self.show_recipe(key);
    }

    /// A control moved (or the recipe changed): Reset is offered only away
    /// from the defaults, and the worker is asked for the new arguments.
    fn settings_changed(self: &Rc<Self>) {
        let Some(info) = self.current_info() else {
            return;
        };
        let settings = self.settings(&info);
        let at_defaults = info
            .params
            .iter()
            .zip(&settings)
            .all(|(param, (_, value))| same_value(&param.default, value));
        self.reset.set_sensitive(!at_defaults);

        let generation = self.args_generation.get() + 1;
        self.args_generation.set(generation);
        let Some(host) = self.host.borrow().clone() else {
            return;
        };
        let values: HashMap<String, ParamValue> = settings.into_iter().collect();
        let index = info.index;
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let answer = gio::spawn_blocking(move || host.filter_args(index, &values)).await;
            let Some(view) = weak.upgrade() else { return };
            if view.args_generation.get() != generation {
                return; // a newer setting is already being asked about
            }
            match answer {
                Ok(Ok(args)) => {
                    view.command.remove_css_class("error");
                    view.command.set_label(&if args.is_empty() {
                        gettextrs::gettext("Nothing changes at these settings.")
                    } else {
                        command_line(&args)
                    });
                    if crate::debug::enabled() {
                        eprintln!("VDBG-PROCESS command={}", command_line(&args));
                    }
                    *view.args.borrow_mut() = Some(args);
                    view.update_apply();
                    view.request_preview();
                }
                Ok(Err(e)) => {
                    // The recipe's own mistake, said where its command would be.
                    view.command.add_css_class("error");
                    view.command.set_label(&e.message);
                    *view.args.borrow_mut() = None;
                    view.update_apply();
                    view.request_preview();
                }
                Err(_) => {
                    view.command.add_css_class("error");
                    view.command
                        .set_label(&gettextrs::gettext("The recipe stopped unexpectedly."));
                    *view.args.borrow_mut() = None;
                    view.update_apply();
                    view.request_preview();
                }
            }
        });
    }
}

/// The preview's working folder, in the app's own cache: the copy of the
/// previewed image and, briefly, each run's result.
fn preview_dir() -> PathBuf {
    glib::user_cache_dir()
        .join("vitrine")
        .join("process-preview")
}

/// Where a run's results are written before they are copied into place: the
/// app's own cache, a real path the helper's sandbox can be shown. The
/// destination itself may be a portal folder, which it cannot (V-52).
fn apply_dir() -> PathBuf {
    glib::user_cache_dir().join("vitrine").join("process-apply")
}

/// Dev aid: with `VITRINE_PREVIEW_DUMP=<dir>`, keep each shown preview's
/// input, result and arguments there, to check the pixels against the same
/// command run by hand.
fn dump_for_dev(proxy: &std::path::Path, after: &gtk::gdk::Texture, args: &[String]) {
    let Some(dir) = std::env::var_os("VITRINE_PREVIEW_DUMP").map(PathBuf::from) else {
        return;
    };
    let _ = std::fs::copy(proxy, dir.join("proxy.png"));
    let _ = after.save_to_png(dir.join("after.png"));
    let _ = std::fs::write(dir.join("args.txt"), args.join("\n"));
}

/// A region as the dev aid writes it: `x/y/w/h`, an ellipse, or `x/y/w/h/rect`.
fn region_for_dev(text: &str) -> Option<ParamValue> {
    let parts: Vec<&str> = text.split('/').collect();
    let ellipse = match parts.as_slice() {
        [_, _, _, _] => true,
        [_, _, _, _, shape] => *shape != "rect",
        _ => return None,
    };
    let n: Vec<f64> = parts[..4].iter().filter_map(|p| p.parse().ok()).collect();
    (n.len() == 4).then(|| {
        ParamValue::Region(recipes::Region {
            x: n[0],
            y: n[1],
            w: n[2],
            h: n[3],
            ellipse,
        })
    })
}

fn clear(container: &gtk::Box) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}

fn same_value(a: &ParamValue, b: &ParamValue) -> bool {
    let number = |v: &ParamValue| match v {
        ParamValue::Num(n) => Some(*n),
        ParamValue::Int(i) => Some(*i as f64),
        _ => None,
    };
    match (number(a), number(b)) {
        (Some(x), Some(y)) => (x - y).abs() < 1e-9,
        _ => a == b,
    }
}

/// "1 image selected" / "12 images selected".
pub fn selection_summary(count: usize) -> String {
    gettextrs::ngettext("{} image selected", "{} images selected", count as u32)
        .replace("{}", &count.to_string())
}

/// The line under the strip: how many aren't shown, and that one set of
/// settings covers them all.
pub fn strip_note(count: usize, shown_max: usize) -> String {
    let all = gettextrs::ngettext(
        "the same settings apply to the {} image",
        "the same settings apply to all {}",
        count as u32,
    )
    .replace("{}", &count.to_string());
    if count > shown_max {
        let more = gettextrs::gettext("+{} more").replace("{}", &(count - shown_max).to_string());
        format!("{more} · {all}")
    } else {
        // Sentence case when it stands alone.
        let mut chars = all.chars();
        match chars.next() {
            Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
            None => all,
        }
    }
}

/// What a slider shows beside its label: as many decimals as its step has,
/// and a sign when the range runs both ways (`+15`), so zero reads as neutral.
pub fn number_label(value: f64, min: f64, step: f64) -> String {
    let step_text = recipes::fmt_num(step);
    let decimals = step_text.split_once('.').map_or(0, |(_, d)| d.len()).min(4);
    let text = format!("{value:.decimals$}");
    // "-0.00" is what a hair below zero rounds to.
    let text = match text.strip_prefix('-') {
        Some(rest) if rest.chars().all(|c| c == '0' || c == '.') => rest.to_string(),
        _ => text,
    };
    let positive = text.chars().any(|c| c.is_ascii_digit() && c != '0') && !text.starts_with('-');
    if min < 0.0 && positive {
        format!("+{text}")
    } else {
        text
    }
}

/// The command as it could be typed: `magick in.png <args> out.png`, with any
/// argument a shell would split or expand put in quotes.
pub fn command_line(args: &[String]) -> String {
    let mut line = String::from("magick in.png");
    for arg in args {
        line.push(' ');
        let plain = !arg.is_empty()
            && arg
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_+=:,./%@".contains(c));
        if plain {
            line.push_str(arg);
        } else {
            line.push('\'');
            line.push_str(&arg.replace('\'', "'\\''"));
            line.push('\'');
        }
    }
    line.push_str(" out.png");
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_summary_counts_in_singular_and_plural() {
        assert_eq!(selection_summary(1), "1 image selected");
        assert_eq!(selection_summary(12), "12 images selected");
    }

    #[test]
    fn the_strip_note_counts_what_is_not_shown() {
        assert_eq!(strip_note(12, 24), "The same settings apply to all 12");
        assert_eq!(
            strip_note(112, 24),
            "+88 more · the same settings apply to all 112"
        );
    }

    #[test]
    fn slider_labels_follow_the_step_and_sign_two_way_ranges() {
        // whole steps: no decimals; a range through zero gets a sign
        assert_eq!(number_label(15.0, -100.0, 1.0), "+15");
        assert_eq!(number_label(-15.0, -100.0, 1.0), "-15");
        assert_eq!(number_label(0.0, -100.0, 1.0), "0");
        // one-way ranges are plain
        assert_eq!(number_label(125.0, 0.0, 1.0), "125");
        // decimals come from the step
        assert_eq!(number_label(1.1, 0.2, 0.05), "1.10");
        assert_eq!(number_label(0.5, 0.0, 0.1), "0.5");
        // a hair below zero is zero, not "-0.0"
        assert_eq!(number_label(-0.0001, -1.0, 0.1), "0.0");
    }

    #[test]
    fn the_command_reads_as_it_would_be_typed() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            command_line(&args(&[
                "-modulate",
                "110,125,100",
                "-brightness-contrast",
                "0x15"
            ])),
            "magick in.png -modulate 110,125,100 -brightness-contrast 0x15 out.png"
        );
        assert_eq!(command_line(&[]), "magick in.png out.png");
        // anything a shell would split or expand is quoted
        assert_eq!(
            command_line(&args(&["-level", "5%,95%,1.2", "-fill", "light blue"])),
            "magick in.png -level 5%,95%,1.2 -fill 'light blue' out.png"
        );
        assert_eq!(
            command_line(&args(&["-set", "it's", "$(x)"])),
            "magick in.png -set 'it'\\''s' '$(x)' out.png"
        );
    }

    #[test]
    fn numbers_compare_across_int_and_float() {
        assert!(same_value(&ParamValue::Int(100), &ParamValue::Num(100.0)));
        assert!(!same_value(&ParamValue::Int(100), &ParamValue::Num(100.5)));
        assert!(same_value(
            &ParamValue::Text("a".into()),
            &ParamValue::Text("a".into())
        ));
    }
}
