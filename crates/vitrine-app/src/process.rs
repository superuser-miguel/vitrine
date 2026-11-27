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
//! to. The page has its own toasts: the window's overlay belongs to the grid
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

use crate::recipes::{self, Param, ParamKind, ParamValue};
use crate::script::{FilterInfo, ScriptHost, STARTER_PREFIX};

/// The navigation tag of the page.
pub const TAG: &str = "process";

/// Width of the recipe list and of the controls panel, as drawn.
const LIST_WIDTH: i32 = 220;
const PANEL_WIDTH: i32 = 360;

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
    placeholder: adw::StatusPage,
    reset: gtk::Button,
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

        // Middle: the image area (the preview arrives with the next step).
        let placeholder = adw::StatusPage::builder()
            .icon_name("applications-graphics-symbolic")
            .hexpand(true)
            .vexpand(true)
            .build();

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
        body.append(&placeholder);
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
            placeholder,
            reset,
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
        let weak = Rc::downgrade(&view);
        view.reset.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.reset_current();
            }
        });
        view.show_no_recipe();
        view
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

    #[allow(dead_code)] // first used by Apply's result
    pub fn toast(&self, message: &str) {
        self.toasts.add_toast(adw::Toast::new(message));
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
    /// and set some of its controls, as if by hand.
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
                _ => v
                    .parse::<f64>()
                    .map(ParamValue::Num)
                    .unwrap_or_else(|_| ParamValue::Text(v.to_string())),
            };
            given.insert(k.to_string(), value);
        }
        self.values.borrow_mut().insert(key_of(&info), given);
        *self.current.borrow_mut() = None;
        self.list
            .select_row(self.list.row_at_index(position as i32).as_ref());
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
        self.command.set_label("");
        self.reset.set_sensitive(false);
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
        }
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
                }
                Ok(Err(e)) => {
                    // The recipe's own mistake, said where its command would be.
                    view.command.add_css_class("error");
                    view.command.set_label(&e.message);
                    *view.args.borrow_mut() = None;
                }
                Err(_) => {
                    view.command.add_css_class("error");
                    view.command
                        .set_label(&gettextrs::gettext("The recipe stopped unexpectedly."));
                    *view.args.borrow_mut() = None;
                }
            }
        });
    }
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
