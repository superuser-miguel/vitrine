//! The main application window: the browser grid and folder-open flow.
//!
//! Phase 1 browser. Opening a folder enumerates its images asynchronously into
//! a `gio::ListStore` of [`ImageObject`]s, shown in a virtualized `GtkGridView`
//! with `GtkMultiSelection` (rubber-band + Ctrl/Shift ranges). Thumbnails decode
//! lazily per visible cell (see [`crate::grid_cell`]). Activating a cell pushes
//! the [`crate::viewer`] page onto the `AdwNavigationView`, sharing the store.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use adw::prelude::*;
use adw::subclass::prelude::*;
use gtk::{gio, glib, CompositeTemplate};

use vitrine_engine::Db;

use crate::grid_cell::VitrineGridCell;
use crate::image_object::ImageObject;
use crate::index::{IndexProgress, Indexer};
use crate::viewer::VitrineViewer;

/// A sort criterion — the filesystem facts every item carries, so sorting is
/// instant and never waits on the background index (this is the Nautilus model).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SortField {
    Name,
    Size,
    Modified,
    Type,
    Rating,
    DateTaken,
    /// A sort order supplied by a Lua script (PLAN §16.2).
    ///
    /// Carries the provider's *index* rather than its name so `SortState`
    /// stays `Copy` and can keep living in a `Cell`. The index is only valid
    /// against the provider list of the moment, so it is never persisted:
    /// settings store the provider's name (`script:<name>`), which survives a
    /// reload that reorders registrations, and it is resolved back to an index
    /// at startup by `sort_field_from_id`.
    Script(u32),
}

/// Settings prefix marking a persisted script sort, distinguishing it from the
/// built-in ids without risking a collision with one.
const SCRIPT_SORT_PREFIX: &str = "script:";

impl SortField {
    /// The menu-action target string ↔ built-in field. Script sorts do not
    /// round-trip through here — they need the provider list, so the window's
    /// `sort_field_from_id` handles them.
    fn from_builtin_id(id: &str) -> SortField {
        match id {
            "size" => SortField::Size,
            "modified" => SortField::Modified,
            "type" => SortField::Type,
            "rating" => SortField::Rating,
            "date-taken" => SortField::DateTaken,
            _ => SortField::Name,
        }
    }

    /// The stable id for a built-in. `Script` has none — it is named, not
    /// enumerated — so callers must go through the window.
    fn builtin_id(self) -> &'static str {
        match self {
            SortField::Name => "name",
            SortField::Size => "size",
            SortField::Modified => "modified",
            SortField::Type => "type",
            SortField::Rating => "rating",
            SortField::DateTaken => "date-taken",
            // Unreachable through `sort_field_id`, which special-cases Script
            // before consulting this; falling back to the default sort is the
            // safe answer if some future caller forgets.
            SortField::Script(_) => "name",
        }
    }
}

/// The active sort: a field plus direction. `Copy` so it lives in a `Cell` the
/// sorter closure reads on every comparison.
#[derive(Clone, Copy)]
pub struct SortState {
    field: SortField,
    descending: bool,
}

impl Default for SortState {
    fn default() -> Self {
        SortState {
            field: SortField::Name,
            descending: false,
        }
    }
}

/// A browsable location — for back-navigation history (a folder or a collection).
#[derive(Clone, PartialEq, Eq)]
pub enum Location {
    Folder(PathBuf),
    Collection(i64),
    /// Every image carrying one tag, library-wide — not a place on disk.
    Tag(String),
}

/// The browser filter bar's live state, read by the grid's `CustomFilter`.
#[derive(Default)]
pub struct FilterState {
    /// Minimum star rating (0 = any).
    min_rating: i32,
    /// If set, only items whose content hash is in this set pass (one tag).
    tag_hashes: Option<HashSet<String>>,
    /// The selected tag's name (for building a smart-collection predicate).
    tag_name: Option<String>,
    /// Fuzzy quick-find term (V-11), matched against each item's display name.
    /// View-only — deliberately not persisted into smart collections.
    fuzzy: Option<String>,
}

/// Gio attributes fetched per child when enumerating a folder.
const ENUMERATE_ATTRS: &str = "standard::name,standard::display-name,standard::content-type,\
     standard::type,standard::size,time::modified";

/// Thumbnail display sizes (px) the +/- control steps through. Chosen so a
/// typical window spans ~1 column (largest) to ~6 (smallest) — below that is
/// uselessly tiny, so max-columns is also capped (see `setup_grid`).
const ICON_SIZES: &[u32] = &[128, 176, 240, 320, 448, 640];
/// Default icon-size index into `ICON_SIZES`.
const DEFAULT_ICON: usize = 2;

/// The `ICON_SIZES` step closest to a remembered pixel size (ties go to the
/// smaller step). Settings store pixels, so a later change to the list lands
/// people on the nearest size rather than whatever now sits at their old index.
fn nearest_icon_index(px: u32) -> usize {
    (0..ICON_SIZES.len())
        .min_by_key(|&i| ICON_SIZES[i].abs_diff(px))
        .unwrap_or(DEFAULT_ICON)
}
/// Never show more than this many columns, however wide the window / small the
/// icons (user preference: more than this is useless).
const MAX_COLUMNS: u32 = 7;

/// When scrolling settles, prefetch this many items past the last visible one
/// (and a few before) into the RAM cache, so resuming the scroll shows loaded
/// thumbnails instead of blanks.
const PREFETCH_AHEAD: u32 = 64;
const PREFETCH_BEHIND: u32 = 16;

/// A pending thumbnail load for the bounded scheduler. `cell = None` is a
/// prefetch (load into cache only); `Some` is a visible cell to paint when done.
pub struct LoadRequest {
    pub cell: Option<glib::WeakRef<VitrineGridCell>>,
    pub item: ImageObject,
    pub position: u32,
    pub load_size: u32,
}

/// Cap on queued (not-yet-started) load requests; farthest-from-viewport dropped.
const LOAD_QUEUE_CAP: usize = 512;

/// Max in-flight load futures — the bound that stops a fling from spawning
/// thousands of decode futures (the large-folder freeze). Override via
/// `VITRINE_LOAD_LIMIT`.
fn max_load_inflight() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("VITRINE_LOAD_LIMIT")
            .ok()
            .and_then(|s| s.parse().ok())
            .filter(|&n| n > 0)
            .unwrap_or(24)
    })
}

mod imp {
    use super::*;
    use std::cell::RefCell;

    #[derive(CompositeTemplate)]
    #[template(resource = "/io/github/superuser_miguel/Vitrine/window.ui")]
    pub struct VitrineWindow {
        #[template_child]
        pub content_stack: TemplateChild<gtk::Stack>,
        #[template_child]
        pub grid_scroller: TemplateChild<gtk::ScrolledWindow>,
        #[template_child]
        pub places_scroller: TemplateChild<gtk::ScrolledWindow>,
        #[template_child]
        pub places_list: TemplateChild<gtk::ListBox>,
        #[template_child]
        pub new_collection_button: TemplateChild<gtk::Button>,
        #[template_child]
        pub collections_list: TemplateChild<gtk::ListBox>,
        #[template_child]
        pub bookmarks_heading: TemplateChild<gtk::Label>,
        #[template_child]
        pub bookmarks_list: TemplateChild<gtk::ListBox>,
        #[template_child]
        pub folder_tree: TemplateChild<gtk::ListView>,
        #[template_child]
        pub back_button: TemplateChild<gtk::Button>,
        #[template_child]
        pub forward_button: TemplateChild<gtk::Button>,
        #[template_child]
        pub home_button: TemplateChild<gtk::Button>,
        /// Collection ids parallel to `collections_list` rows (by index).
        pub collection_ids: RefCell<Vec<i64>>,
        /// Bookmarks parallel to `bookmarks_list` rows (by index) — the UI's
        /// source of truth, synced to settings on every change.
        pub bookmarks: RefCell<Vec<crate::settings::Bookmark>>,
        /// Back-navigation history of visited locations (the current one excluded).
        pub history: RefCell<Vec<Location>>,
        /// Forward stack: locations we backed out of, re-reachable with Forward.
        pub forward: RefCell<Vec<Location>>,
        /// Where we are now (folder or collection), for history recording.
        pub current_location: RefCell<Option<Location>>,
        /// True while navigating via Back/Forward, so it doesn't re-record history.
        pub navigating_back: Cell<bool>,
        /// True while any scan is running (see `scans`). Items only carry a
        /// content hash once they are indexed, so this is what separates
        /// "nothing selected" from "not indexed *yet*" in user-facing messages.
        pub scanning: Cell<bool>,
        /// Running scans, counted by Started/Finished pairs: one scan ending
        /// while another (a queued root, or the outer scan of a nested user
        /// folder) is still going must not hide the banner (#8).
        pub scans: crate::navigation::ScanTracker,
        /// Bumped by every navigation (`begin_navigation`); async loads carry
        /// the value they started with and drop their result if it moved on.
        pub load_generation: crate::navigation::LoadGeneration,
        /// Set while `refresh_tag_filter` swaps the dropdown's model, so the
        /// selection reset that `set_model` causes is not taken as a choice.
        pub refreshing_tag_filter: Cell<bool>,
        /// Throttle for progressive re-stamping during a long scan.
        pub last_restamp: Cell<Option<std::time::Instant>>,
        /// The last "can't drag this" toast, so repeated attempts replace it
        /// instead of stacking a queue of identical toasts.
        pub drag_toast: RefCell<Option<adw::Toast>>,
        /// The lazily-built "Duplicates" page + its content box (rebuilt per scan).
        pub duplicates_page: RefCell<Option<adw::NavigationPage>>,
        pub duplicates_content: RefCell<Option<gtk::Box>>,
        /// The lazily-built Process page (colour tools; add-on only).
        pub process_view: RefCell<Option<Rc<crate::process::ProcessView>>>,
        /// Duplicate mode: false = exact (byte-identical), true = near (pHash).
        pub dedup_near: Cell<bool>,
        /// Bumped on every dedup scan so a slow off-thread result that finishes
        /// after the user switched modes (or left) is discarded, not rendered.
        pub dedup_generation: Cell<u64>,
        /// Subtree the dedup scan is limited to (the folder open when the page
        /// was entered; `None` = whole library). Captured at entry so switching
        /// Exact/Similar keeps the same scope.
        pub dedup_scope: RefCell<Option<std::path::PathBuf>>,
        /// The Duplicates header title, so refreshes can show the scope.
        pub dedup_title: RefCell<Option<adw::WindowTitle>>,
        #[template_child]
        pub nav_view: TemplateChild<adw::NavigationView>,
        #[template_child]
        pub toast_overlay: TemplateChild<adw::ToastOverlay>,
        /// The Sort By menu button — its menu model gains a script section
        /// at runtime (`rebuild_script_sort_menu`).
        #[template_child]
        pub sort_button: TemplateChild<gtk::MenuButton>,
        #[template_child]
        pub icon_smaller: TemplateChild<gtk::Button>,
        #[template_child]
        pub icon_larger: TemplateChild<gtk::Button>,
        #[template_child]
        pub index_banner: TemplateChild<adw::Banner>,
        #[template_child]
        pub tag_button: TemplateChild<gtk::MenuButton>,
        #[template_child]
        pub filter_button: TemplateChild<gtk::ToggleButton>,
        #[template_child]
        pub filter_revealer: TemplateChild<gtk::Revealer>,
        #[template_child]
        pub rating_filter: TemplateChild<gtk::DropDown>,
        #[template_child]
        pub tag_filter: TemplateChild<gtk::DropDown>,
        #[template_child]
        pub filter_clear: TemplateChild<gtk::Button>,
        #[template_child]
        pub filter_save: TemplateChild<gtk::Button>,
        #[template_child]
        pub search_entry: TemplateChild<gtk::SearchEntry>,

        /// The grid filter (min-rating + tag); `changed()` re-runs it.
        pub filter: RefCell<Option<gtk::CustomFilter>>,
        /// Live filter criteria the `CustomFilter` reads.
        pub filter_state: Rc<RefCell<FilterState>>,
        /// Tag names parallel to `tag_filter` rows (offset by the "All tags" row).
        pub tag_names: RefCell<Vec<String>>,

        /// The tag popover's entry + existing-tag chip box (rebuilt on open).
        pub tag_entry: RefCell<Option<gtk::Entry>>,
        pub tag_flowbox: RefCell<Option<gtk::FlowBox>>,
        /// Tag popover mode: false = add tag to selection, true = remove from it.
        pub tag_remove_mode: std::cell::Cell<bool>,

        /// Background library indexer (created in `constructed`). Owns the one
        /// writer `Db`; the UI only enqueues folders and reads progress.
        pub indexer: RefCell<Option<Indexer>>,
        /// Read-only index connection, opened lazily to stamp the grid's items
        /// with their content hash + rating.
        pub read_db: RefCell<Option<Db>>,
        /// Local path of the folder currently shown (to scope the rating stamp).
        pub current_folder: RefCell<Option<PathBuf>>,

        /// Backing model for the grid (one row per image file); the mutation
        /// source (populate/trash act here).
        pub store: gio::ListStore,
        /// A sorted view of `store` — this is what the selection/grid show, so
        /// re-sorting is live and preserves selection/scroll.
        pub sort_model: RefCell<Option<gtk::SortListModel>>,
        /// The grid's sorter; `changed()` re-sorts when the criterion changes.
        pub sorter: RefCell<Option<gtk::CustomSorter>>,
        /// Active sort, shared with the sorter closure.
        pub sort_state: Rc<Cell<SortState>>,
        /// The Lua host (PLAN §16, security model §16.7), or `None` if the VM
        /// could not be created. `Arc` because key computation runs on a
        /// worker — §16.2 keeps scripts off the main loop.
        pub script_host: RefCell<Option<Arc<crate::script::ScriptHost>>>,
        /// Memoised script sort keys for the active script sort, shared with
        /// the sorter closure so the comparator stays native.
        ///
        /// **Keyed by path, deliberately not by content hash.** A content hash
        /// identifies *bytes*, and two copies of one image under different
        /// names share it — but a key function reading `item.name` (the
        /// natural-sort case, E1's own acceptance criterion) must yield a
        /// different key for each. Path is the identity of the *item as the
        /// script sees it*, and we cannot know which facts a given key
        /// function read. Hash-keying here would silently mis-order duplicates.
        pub script_keys: Rc<RefCell<HashMap<String, crate::script::SortKey>>>,
        /// Which provider `script_keys` was computed for, so a stale memo from
        /// a previous sort is never read as if it belonged to this one.
        pub script_keys_for: Rc<Cell<Option<u32>>>,
        /// Keeps the scripts-directory monitor alive — dropping it ends the
        /// hot-reload watch. `None` if the directory could not be watched.
        pub scripts_monitor: RefCell<Option<gio::FileMonitor>>,
        /// Debounce generation for reloads: an editor emits a burst of events
        /// per save, so each event bumps this and schedules a delayed reload
        /// that fires only if it is still the latest (§16.6 hot reload).
        pub scripts_reload_gen: Rc<Cell<u64>>,
        /// Precomputed fuzzy quick-find scores (path key → best score across the
        /// item's name and path), rebuilt on each query change. Read by the grid
        /// filter (match iff present) and the sorter (rank by score), so neither
        /// calls the matcher in its hot path — the script-key memo pattern.
        pub fuzzy_scores: Rc<RefCell<HashMap<String, i64>>>,
        /// Selection model the grid renders.
        pub selection: RefCell<Option<gtk::MultiSelection>>,
        /// The grid view (its factory is rebuilt when the icon size changes).
        pub grid_view: RefCell<Option<gtk::GridView>>,
        /// Current icon-size index into `ICON_SIZES`.
        pub icon_index: std::cell::Cell<usize>,
        /// The viewer page, created lazily on first activation.
        pub viewer: RefCell<Option<VitrineViewer>>,
        /// Bounded RAM thumbnail cache, shared by the grid and the filmstrip.
        pub thumb_cache: crate::thumbnails::ThumbCache,
        /// Cells bound while scrolling that still need a thumbnail load (with the
        /// item's position); drained when scrolling settles so fast scroll doesn't
        /// spawn a load per cell.
        pub pending: RefCell<Vec<(glib::WeakRef<VitrineGridCell>, ImageObject, u32)>>,
        /// Bounded load scheduler: the priority queue of pending decode requests,
        /// the count of in-flight load futures, and the viewport-centre position
        /// (from the last flush) that orders the queue visible-first.
        pub load_queue: RefCell<Vec<LoadRequest>>,
        pub load_inflight: Cell<usize>,
        pub visible_center: Cell<u32>,
        /// Debounce timer for flushing `pending` after scrolling stops.
        pub flush_source: RefCell<Option<glib::SourceId>>,
    }

    impl Default for VitrineWindow {
        fn default() -> Self {
            Self {
                content_stack: Default::default(),
                grid_scroller: Default::default(),
                places_scroller: Default::default(),
                places_list: Default::default(),
                new_collection_button: Default::default(),
                collections_list: Default::default(),
                bookmarks_heading: Default::default(),
                bookmarks_list: Default::default(),
                folder_tree: Default::default(),
                back_button: Default::default(),
                forward_button: Default::default(),
                home_button: Default::default(),
                collection_ids: RefCell::new(Vec::new()),
                bookmarks: RefCell::new(Vec::new()),
                history: RefCell::new(Vec::new()),
                forward: RefCell::new(Vec::new()),
                current_location: RefCell::new(None),
                navigating_back: Cell::new(false),
                scanning: Cell::new(false),
                scans: Default::default(),
                load_generation: Default::default(),
                refreshing_tag_filter: Cell::new(false),
                last_restamp: Cell::new(None),
                drag_toast: RefCell::new(None),
                duplicates_page: RefCell::new(None),
                duplicates_content: RefCell::new(None),
                process_view: RefCell::new(None),
                dedup_near: Cell::new(false),
                dedup_generation: Cell::new(0),
                dedup_scope: RefCell::new(None),
                dedup_title: RefCell::new(None),
                nav_view: Default::default(),
                toast_overlay: Default::default(),
                sort_button: Default::default(),
                icon_smaller: Default::default(),
                icon_larger: Default::default(),
                index_banner: Default::default(),
                tag_button: Default::default(),
                filter_button: Default::default(),
                filter_revealer: Default::default(),
                rating_filter: Default::default(),
                tag_filter: Default::default(),
                filter_clear: Default::default(),
                filter_save: Default::default(),
                search_entry: Default::default(),
                filter: RefCell::new(None),
                filter_state: Rc::new(RefCell::new(FilterState::default())),
                tag_names: RefCell::new(Vec::new()),
                tag_entry: RefCell::new(None),
                tag_flowbox: RefCell::new(None),
                tag_remove_mode: std::cell::Cell::new(false),
                indexer: RefCell::new(None),
                read_db: RefCell::new(None),
                current_folder: RefCell::new(None),
                store: gio::ListStore::new::<ImageObject>(),
                sort_model: RefCell::new(None),
                sorter: RefCell::new(None),
                sort_state: Rc::new(Cell::new(SortState::default())),
                script_host: RefCell::new(None),
                script_keys: Rc::new(RefCell::new(HashMap::new())),
                script_keys_for: Rc::new(Cell::new(None)),
                scripts_monitor: RefCell::new(None),
                scripts_reload_gen: Rc::new(Cell::new(0)),
                fuzzy_scores: Rc::new(RefCell::new(HashMap::new())),
                selection: RefCell::new(None),
                grid_view: RefCell::new(None),
                icon_index: std::cell::Cell::new(DEFAULT_ICON),
                viewer: RefCell::new(None),
                thumb_cache: crate::thumbnails::new_ram_cache(),
                pending: RefCell::new(Vec::new()),
                load_queue: RefCell::new(Vec::new()),
                load_inflight: Cell::new(0),
                visible_center: Cell::new(0),
                flush_source: RefCell::new(None),
            }
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for VitrineWindow {
        const NAME: &'static str = "VitrineWindow";
        type Type = super::VitrineWindow;
        type ParentType = adw::ApplicationWindow;

        fn class_init(klass: &mut Self::Class) {
            VitrineGridCell::ensure_type();
            klass.bind_template();
        }

        fn instance_init(obj: &glib::subclass::InitializingObject<Self>) {
            obj.init_template();
        }
    }

    impl ObjectImpl for VitrineWindow {
        fn constructed(&self) {
            self.parent_constructed();
            if crate::config::PROFILE == "Devel" {
                self.obj().add_css_class("devel");
            }
            self.obj().setup_grid();
            self.obj().setup_actions();
            self.obj().setup_indexer();
            self.obj().setup_tagging();
            self.obj().setup_collections();
            self.obj().setup_filtering();
            self.obj().setup_navigation();
            self.obj().setup_debug_hud();
            self.obj().maybe_soak();
            self.obj().maybe_openfolder_test();
            self.obj().maybe_cycle();
            self.obj().maybe_prefs();
        }
    }

    impl WidgetImpl for VitrineWindow {}
    impl WindowImpl for VitrineWindow {}
    impl ApplicationWindowImpl for VitrineWindow {}
    impl AdwApplicationWindowImpl for VitrineWindow {}
}

glib::wrapper! {
    pub struct VitrineWindow(ObjectSubclass<imp::VitrineWindow>)
        @extends adw::ApplicationWindow, gtk::ApplicationWindow, gtk::Window, gtk::Widget,
        @implements gio::ActionGroup, gio::ActionMap, gtk::Accessible, gtk::Buildable,
                    gtk::ConstraintTarget, gtk::Native, gtk::Root, gtk::ShortcutManager;
}

impl VitrineWindow {
    pub fn new(app: &adw::Application) -> Self {
        glib::Object::builder().property("application", app).build()
    }

    /// Build the grid: a `GtkGridView` + `GtkMultiSelection` whose factory is
    /// (re)built per icon size.
    fn setup_grid(&self) {
        let imp = self.imp();

        // Restore the remembered icon size before the first factory is built,
        // so the grid never flashes at the default size first.
        if let Some(px) = crate::settings::Settings::load().icon_px() {
            imp.icon_index.set(nearest_icon_index(px));
        }
        // Dev aid: VITRINE_ICON=<index> sets the initial icon-size level.
        if let Some(idx) = std::env::var("VITRINE_ICON")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
        {
            imp.icon_index.set(idx.min(ICON_SIZES.len() - 1));
        }

        // A live sorter over the store: comparisons read `sort_state`, so
        // changing the criterion is a `sorter.changed()` away — GTK re-sorts in
        // place, keeping selection and scroll (no rebuild). Sorting uses only
        // per-item filesystem facts, so it's instant and index-independent.
        // Filter (min-rating + tag) closest to the store, then sort. Both read
        // per-item facts already stamped onto the item — no DB hit per item.
        let filter_state = imp.filter_state.clone();
        // Fuzzy matches are precomputed into `fuzzy_scores` on query change, so
        // this filter reads plain data (a match iff the item is scored) instead
        // of calling the matcher per item — the same pattern as script keys.
        let fuzzy_scores = imp.fuzzy_scores.clone();
        let filter = gtk::CustomFilter::new(move |obj| {
            let Some(item) = obj.downcast_ref::<ImageObject>() else {
                return true;
            };
            let state = filter_state.borrow();
            if item.rating() < state.min_rating {
                return false;
            }
            if let Some(hashes) = &state.tag_hashes {
                if !hashes.contains(&item.content_hash()) {
                    return false;
                }
            }
            // Query active but this item unscored → not a match.
            if state.fuzzy.is_some() && !fuzzy_scores.borrow().contains_key(&script_memo_key(item))
            {
                return false;
            }
            true
        });
        let filter_model = gtk::FilterListModel::new(Some(imp.store.clone()), Some(filter.clone()));

        let state = imp.sort_state.clone();
        // Script keys are precomputed on a worker and read here as plain data
        // (§16.2: the comparator never enters Lua).
        let script_keys = imp.script_keys.clone();
        let script_keys_for = imp.script_keys_for.clone();
        // A fuzzy query overrides the chosen sort with best-match-first ranking.
        let sort_filter_state = imp.filter_state.clone();
        let sort_fuzzy_scores = imp.fuzzy_scores.clone();
        let sorter = gtk::CustomSorter::new(move |a, b| {
            let a = a.downcast_ref::<ImageObject>().unwrap();
            let b = b.downcast_ref::<ImageObject>().unwrap();
            if sort_filter_state.borrow().fuzzy.is_some() {
                return compare_by_fuzzy_score(a, b, &sort_fuzzy_scores.borrow());
            }
            let state = state.get();
            if let SortField::Script(idx) = state.field {
                // A memo belonging to a different provider is not an answer to
                // this question; fall back rather than order by the wrong key.
                if script_keys_for.get() == Some(idx) {
                    return compare_by_script_key(a, b, state, &script_keys.borrow());
                }
            }
            compare_images(a, b, state)
        });
        let sort_model = gtk::SortListModel::new(Some(filter_model), Some(sorter.clone()));
        *imp.filter.borrow_mut() = Some(filter);

        let selection = gtk::MultiSelection::new(Some(sort_model.clone()));
        let grid_view =
            gtk::GridView::new(Some(selection.clone()), None::<gtk::SignalListItemFactory>);
        // Columns flow from cell width; cap the max (do NOT raise it high — a
        // high cap makes GtkGridView realize a working set that scales with the
        // *folder* size, e.g. 800 cells for 800 images). 1..MAX_COLUMNS gives
        // the user's desired range with a constant, bounded working set.
        grid_view.set_min_columns(1);
        grid_view.set_max_columns(MAX_COLUMNS);
        grid_view.set_enable_rubberband(true);
        grid_view.set_vexpand(true);
        grid_view.set_factory(Some(&self.build_factory()));

        // Click the empty space around the cells to drop the selection.
        // GtkGridView only clears a selection when another item is picked, so
        // without this a multi-selection can only be undone by selecting a single
        // image — there is no "none" gesture at all.
        let clear_click = gtk::GestureClick::new();
        clear_click.set_button(gtk::gdk::BUTTON_PRIMARY);
        clear_click.connect_pressed(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |gesture, _, x, y| {
                let Some(view) = gesture.widget() else { return };
                // Anything under the pointer that lives inside a cell is a normal
                // item click; only bare grid background clears.
                let on_cell = view
                    .pick(x, y, gtk::PickFlags::DEFAULT)
                    .map(|w| {
                        w.type_() == VitrineGridCell::static_type()
                            || w.ancestor(VitrineGridCell::static_type()).is_some()
                    })
                    .unwrap_or(false);
                if !on_cell {
                    window.clear_selection();
                }
            }
        ));
        grid_view.add_controller(clear_click);

        // Right-click an image → its menu. Like a file manager: a click on an
        // image outside the selection selects just that one first, a click
        // inside the selection keeps it.
        let menu_click = gtk::GestureClick::new();
        menu_click.set_button(gtk::gdk::BUTTON_SECONDARY);
        menu_click.connect_pressed(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |gesture, _, x, y| {
                let Some(view) = gesture.widget() else { return };
                let cell = view.pick(x, y, gtk::PickFlags::DEFAULT).and_then(|w| {
                    w.clone()
                        .downcast::<VitrineGridCell>()
                        .ok()
                        .or_else(|| w.ancestor(VitrineGridCell::static_type()).and_downcast())
                });
                let Some(item) = cell.and_then(|c| c.item()) else {
                    return;
                };
                if window.show_image_menu(&item, &view, x, y) {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                }
            }
        ));
        grid_view.add_controller(menu_click);

        // "Process…" needs something selected.
        selection.connect_selection_changed(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_, _, _| window.update_process_action()
        ));
        selection.connect_items_changed(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_, _, _, _| window.update_process_action()
        ));

        // Enter / double-click opens the viewer at that image.
        grid_view.connect_activate(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_, position| window.open_viewer(position)
        ));

        // Delete trashes, Space previews, Ctrl +/-/0 changes icon size.
        let keys = gtk::EventControllerKey::new();
        keys.connect_key_pressed(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_, key, _, mods| {
                use gtk::gdk::Key;
                let ctrl = mods.contains(gtk::gdk::ModifierType::CONTROL_MASK);
                match (ctrl, key) {
                    (true, Key::plus | Key::equal | Key::KP_Add) => window.change_icon(1),
                    (true, Key::minus | Key::KP_Subtract) => window.change_icon(-1),
                    (true, Key::_0 | Key::KP_0) => window.reset_icon(),
                    // Quick-find (V-11): reveal the filter bar, focus the search box.
                    (true, Key::f) => window.focus_search(),
                    (false, Key::slash) => window.focus_search(),
                    (_, Key::Delete) => window.delete_or_remove_selection(),
                    // The keyboard route to "select nothing".
                    (_, Key::Escape) => window.clear_selection(),
                    (_, Key::space | Key::KP_Space) => window.preview_selected(),
                    // Number keys rate the selection (no zoom in the grid, so 0–5
                    // are free); 0 clears.
                    (false, Key::_0 | Key::KP_0) => window.rate_selection(0),
                    (false, Key::_1 | Key::KP_1) => window.rate_selection(1),
                    (false, Key::_2 | Key::KP_2) => window.rate_selection(2),
                    (false, Key::_3 | Key::KP_3) => window.rate_selection(3),
                    (false, Key::_4 | Key::KP_4) => window.rate_selection(4),
                    (false, Key::_5 | Key::KP_5) => window.rate_selection(5),
                    _ => return glib::Propagation::Proceed,
                }
                glib::Propagation::Stop
            }
        ));
        grid_view.add_controller(keys);

        // Ctrl+scroll on the grid zooms icon size.
        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        scroll.connect_scroll(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |ctrl, _, dy| {
                if !ctrl
                    .current_event_state()
                    .contains(gtk::gdk::ModifierType::CONTROL_MASK)
                {
                    return glib::Propagation::Proceed;
                }
                window.change_icon(if dy < 0.0 { 1 } else { -1 });
                glib::Propagation::Stop
            }
        ));
        imp.grid_scroller.add_controller(scroll);

        imp.grid_scroller.set_child(Some(&grid_view));
        *imp.selection.borrow_mut() = Some(selection);
        *imp.grid_view.borrow_mut() = Some(grid_view);
        *imp.sort_model.borrow_mut() = Some(sort_model);
        *imp.sorter.borrow_mut() = Some(sorter);

        imp.icon_smaller.connect_clicked(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| window.change_icon(-1)
        ));
        imp.icon_larger.connect_clicked(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| window.change_icon(1)
        ));
        // A restored size may sit at either end of the range.
        self.update_icon_buttons();
    }

    /// (Re)start the debounce that flushes queued thumbnail loads. Every cell
    /// bind calls this, so during continuous scrolling the timer keeps resetting
    /// and nothing loads until scrolling pauses — keeping the main loop free.
    fn schedule_flush(&self) {
        let imp = self.imp();
        if let Some(id) = imp.flush_source.borrow_mut().take() {
            id.remove();
        }
        let id = glib::timeout_add_local_once(
            std::time::Duration::from_millis(90),
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                move || {
                    window.imp().flush_source.replace(None);
                    window.flush_pending();
                }
            ),
        );
        imp.flush_source.replace(Some(id));
    }

    /// Load thumbnails for the cells queued since the last flush that are still
    /// showing the item they were queued for (scrolled-past cells are skipped),
    /// then prefetch a margin around the visible range so resuming the scroll
    /// shows loaded thumbnails.
    fn flush_pending(&self) {
        let imp = self.imp();
        let pending: Vec<_> = imp.pending.borrow_mut().drain(..).collect();
        let load_size = self.icon_px().max(256);
        // Skip cells that recycled to a different item while we debounced.
        let live: Vec<_> = pending
            .into_iter()
            .filter(|(weak_cell, item, _)| {
                weak_cell
                    .upgrade()
                    .is_some_and(|c| c.item().as_ref() == Some(item))
            })
            .collect();
        let (mut lo, mut hi) = (u32::MAX, 0u32);
        for (_, _, position) in &live {
            lo = lo.min(*position);
            hi = hi.max(*position);
        }
        // Update the viewport centre *before* enqueuing: enqueue_load's overflow
        // trim ranks by distance to it, and the pre-fling value would rank the
        // just-bound visible cells farthest and drop them first.
        if lo <= hi {
            imp.visible_center
                .set(self.viewport_center_position(lo, hi));
        }
        for (weak_cell, item, position) in live {
            self.enqueue_load(LoadRequest {
                cell: Some(weak_cell),
                item,
                position,
                load_size,
            });
        }
        if lo <= hi {
            self.prefetch_range(lo, hi);
        }
        self.pump_loads();
    }

    /// Estimate the model position at the centre of the *on-screen* viewport.
    /// GtkGridView binds far more cells than fit on screen on first realize
    /// (~225 for a ~10-cell viewport, V-25), so the midpoint of the bound range
    /// can sit ~100 positions below the fold — and decode order would chase it,
    /// filling off-screen cells while the visible top stays blank. The
    /// vadjustment tracks what is actually on screen, so map its centre
    /// proportionally onto the model; fall back to the bound-range midpoint
    /// while the scroll geometry isn't ready.
    fn viewport_center_position(&self, lo: u32, hi: u32) -> u32 {
        let bound_mid = (lo + hi) / 2;
        let Some(n) = self.model().map(|m| m.n_items()).filter(|&n| n > 0) else {
            return bound_mid;
        };
        let adj = self.imp().grid_scroller.vadjustment();
        let (upper, page) = (adj.upper(), adj.page_size());
        if page <= 0.0 || upper <= page {
            // Geometry not ready, or everything fits on screen anyway.
            return bound_mid;
        }
        let frac = ((adj.value() + page / 2.0) / upper).clamp(0.0, 1.0);
        ((frac * n as f64) as u32).min(n - 1)
    }

    /// Add a load request to the bounded scheduler's queue (coalescing re-binds of
    /// the same slot; a prefetch never clobbers a visible-cell request). Caller
    /// pumps when the batch is enqueued.
    fn enqueue_load(&self, req: LoadRequest) {
        let imp = self.imp();
        let mut q = imp.load_queue.borrow_mut();
        if let Some(existing) = q.iter_mut().find(|r| r.position == req.position) {
            if req.cell.is_some() || existing.cell.is_none() {
                *existing = req;
            }
        } else {
            q.push(req);
        }
        // Cap the queue: drop the farthest-from-viewport requests.
        if q.len() > LOAD_QUEUE_CAP {
            let center = imp.visible_center.get() as i64;
            q.sort_by_key(|r| (r.position as i64 - center).unsigned_abs());
            q.truncate(LOAD_QUEUE_CAP);
        }
    }

    /// Whether the single-image viewer is the page on top right now. While it
    /// is, the grid is invisible — its decodes shouldn't compete for the shared
    /// decode gate with the filmstrip and the viewer's own full-image loads.
    fn viewer_is_visible(&self) -> bool {
        self.imp()
            .nav_view
            .visible_page()
            .and_then(|p| p.tag())
            .is_some_and(|t| t == "viewer")
    }

    /// Spawn load futures up to the in-flight bound, each pulling the queued
    /// request nearest the viewport (visible-first fill). This is what keeps a
    /// fling from spawning thousands of decode futures.
    ///
    /// Stands down while the viewer page is on top: the grid can't be seen, and
    /// its up-to-24 in-flight futures would otherwise keep crowding the 4–8
    /// decode-gate permits the filmstrip (8 in flight) is waiting on. The queue
    /// is kept; the visible-page notify re-pumps on return to the browser.
    fn pump_loads(&self) {
        let imp = self.imp();
        if self.viewer_is_visible() {
            return;
        }
        while imp.load_inflight.get() < max_load_inflight() {
            let Some(req) = self.pop_best_load() else {
                break;
            };
            imp.load_inflight.set(imp.load_inflight.get() + 1);
            glib::spawn_future_local(glib::clone!(
                #[weak(rename_to = window)]
                self,
                async move {
                    window.run_load(req).await;
                    let imp = window.imp();
                    imp.load_inflight
                        .set(imp.load_inflight.get().saturating_sub(1));
                    window.pump_loads();
                }
            ));
        }
    }

    /// Remove and return the queued request nearest the current viewport centre.
    fn pop_best_load(&self) -> Option<LoadRequest> {
        let imp = self.imp();
        let mut q = imp.load_queue.borrow_mut();
        let center = imp.visible_center.get() as i64;
        let idx = q
            .iter()
            .enumerate()
            .min_by_key(|(_, r)| (r.position as i64 - center).unsigned_abs())
            .map(|(i, _)| i)?;
        Some(q.swap_remove(idx))
    }

    /// Load one request: decode (or reuse cache), store, and paint the cell if it
    /// is still showing the item.
    async fn run_load(&self, req: LoadRequest) {
        // Skip if the cell recycled to another item before its turn came up.
        if let Some(w) = &req.cell {
            match w.upgrade() {
                Some(c) if c.is_showing(&req.item) => {}
                _ => return,
            }
        }
        let cache = self.imp().thumb_cache.clone();
        let orientation = req.item.orientation();
        let crop = req.item.crop();
        let key =
            crate::thumbnails::ram_key(&req.item.file().uri(), req.item.mtime(), req.load_size)
                + &crate::thumbnails::edit_key(orientation, crop);
        let cached = cache.borrow_mut().get(&key).cloned();
        let cached_hit = cached.is_some();
        let result = if cached_hit {
            cached
        } else {
            // Content-hash tier (Flavor 2): an as-decoded thumbnail keyed by
            // BLAKE3, valid regardless of path / mtime / drive. Miss → the URI
            // waterfall + decode, then back-fill the content tier from the result.
            let hash = req.item.content_hash();
            let base = match crate::thumbnails::read_content(&hash, req.load_size).await {
                Some(tex) => Some(tex),
                None => {
                    let renderer = crate::thumbnails::renderer_source(self);
                    let loaded = crate::thumbnails::load(
                        req.item.file(),
                        req.item.mtime(),
                        req.load_size,
                        req.item.size(),
                        renderer,
                    )
                    .await;
                    if let Some(tex) = &loaded {
                        crate::thumbnails::store_content(&hash, req.load_size, tex);
                    }
                    loaded
                }
            };
            let loaded = match base {
                Some(tex) => crate::thumbnails::transform_cpu(tex, orientation, crop).await,
                None => None,
            };
            match &loaded {
                Some(tex) => {
                    cache
                        .borrow_mut()
                        .put(key, tex.clone(), crate::thumbnails::texture_cost(tex))
                }
                None => req.item.mark_failed(),
            }
            loaded
        };
        if let Some(w) = &req.cell {
            if let Some(c) = w.upgrade() {
                c.apply(&req.item, result.as_ref());
            }
        }
        // Fill-order metric (§13.3): each completion's position vs the viewport
        // centre at that moment, plus whether it was a visible cell or prefetch
        // and whether it came from cache. Lets a test assert viewport-first fill.
        if crate::debug::enabled() && result.is_some() {
            eprintln!(
                "VDBG-GRIDFILL ms={} pos={} center={} visible={} hit={}",
                crate::debug::since_start_ms(),
                req.position,
                self.imp().visible_center.get(),
                req.cell.is_some(),
                cached_hit
            );
        }
    }

    /// The sorted model backing the grid. Positions from grid callbacks (bind,
    /// activate, selection) index *this*, not the raw store.
    fn model(&self) -> Option<gtk::SortListModel> {
        self.imp().sort_model.borrow().clone()
    }

    /// VITRINE_DEBUG: a MangoHUD-style readout of the thumbnail pipeline. Samples
    /// render frame time, worst main-loop stall, decode throughput, cache hit
    /// rate, pending-queue depth, and RSS, and logs a `VDBG` line to stderr each
    /// second (forward with `2>> file`). Pure observation — no behaviour change.
    fn setup_debug_hud(&self) {
        if !crate::debug::enabled() {
            return;
        }
        use std::cell::Cell;
        use std::rc::Rc;
        use std::time::{Duration, Instant};

        // Rolling render frame-time (from the widget's frame clock).
        let last_frame = Rc::new(Cell::new(0i64)); // frame_clock time, microseconds
        let frame_max = Rc::new(Cell::new(0i64));
        let frame_count = Rc::new(Cell::new(0u32));
        self.add_tick_callback(glib::clone!(
            #[strong]
            last_frame,
            #[strong]
            frame_max,
            #[strong]
            frame_count,
            move |_, clock| {
                let now = clock.frame_time();
                let prev = last_frame.replace(now);
                if prev != 0 {
                    let dt = now - prev;
                    if dt > frame_max.get() {
                        frame_max.set(dt);
                    }
                    frame_count.set(frame_count.get() + 1);
                }
                glib::ControlFlow::Continue
            }
        ));

        // Worst main-loop stall: a 16ms heartbeat measuring its own lateness.
        let stall_max = Rc::new(Cell::new(0u128));
        let last_beat = Rc::new(Cell::new(Instant::now()));
        glib::timeout_add_local(
            Duration::from_millis(16),
            glib::clone!(
                #[strong]
                stall_max,
                #[strong]
                last_beat,
                move || {
                    let interval = last_beat.replace(Instant::now()).elapsed().as_millis();
                    let late = interval.saturating_sub(16);
                    if late > stall_max.get() {
                        stall_max.set(late);
                    }
                    glib::ControlFlow::Continue
                }
            ),
        );

        // Per-second stats line to stderr (+ reset the rolling maxes).
        let last_done = Rc::new(Cell::new(0u64));
        let last_log = Rc::new(Cell::new(Instant::now()));
        glib::timeout_add_seconds_local(
            1,
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                #[strong]
                frame_max,
                #[strong]
                frame_count,
                #[strong]
                stall_max,
                #[strong]
                last_done,
                #[strong]
                last_log,
                #[upgrade_or]
                glib::ControlFlow::Break,
                move || {
                    let c = crate::debug::snapshot();
                    let secs = last_log
                        .replace(Instant::now())
                        .elapsed()
                        .as_secs_f64()
                        .max(0.001);
                    let fps = (frame_count.replace(0) as f64 / secs).round() as u32;
                    let fmax_ms = (frame_max.replace(0) as f64 / 1000.0).round() as i64;
                    let stall = stall_max.replace(0);
                    let done_delta = c.done.saturating_sub(last_done.replace(c.done));
                    let rate = (done_delta as f64 / secs).round() as u64;
                    let cache_total = c.hits + c.misses;
                    let hit = if cache_total > 0 {
                        c.hits * 100 / cache_total
                    } else {
                        0
                    };
                    let queued = window.imp().pending.borrow().len();
                    let (cache_mb, cache_n) = {
                        let cache = window.imp().thumb_cache.borrow();
                        (cache.used_bytes() / (1024 * 1024), cache.len())
                    };
                    eprintln!(
                        "VDBG fps={fps} frame_max={fmax_ms}ms stall={stall}ms \
                         decode[live={} done={} +{rate}/s] enrich[live={} done={}] \
                         queued={queued} cache_hit={hit}% \
                         ram_cache={cache_mb}MB/{cache_n} rss={}MB",
                        c.inflight,
                        c.done,
                        c.enrich_inflight,
                        c.enrich_done,
                        crate::debug::rss_mb()
                    );
                    glib::ControlFlow::Continue
                }
            ),
        );
    }

    /// Prefetch the items just outside `[lo, hi]` into the RAM cache.
    fn prefetch_range(&self, lo: u32, hi: u32) {
        let n = self.model().map_or(0, |m| m.n_items());
        let start = lo.saturating_sub(PREFETCH_BEHIND);
        let end = hi.saturating_add(PREFETCH_AHEAD).min(n.saturating_sub(1));
        let load_size = self.icon_px().max(256);
        for pos in start..=end {
            if pos >= lo && pos <= hi {
                continue; // already handled as a visible cell
            }
            self.prefetch_one(pos, load_size);
        }
    }

    /// Load one item's thumbnail into the RAM cache (no cell), gated.
    fn prefetch_one(&self, position: u32, load_size: u32) {
        let imp = self.imp();
        let Some(item) = self
            .model()
            .and_then(|m| m.item(position))
            .and_downcast::<ImageObject>()
        else {
            return;
        };
        if item.has_failed() {
            return;
        }
        let key = crate::thumbnails::ram_key(&item.file().uri(), item.mtime(), load_size)
            + &crate::thumbnails::edit_key(item.orientation(), item.crop());
        if imp.thumb_cache.borrow().contains(&key) {
            return;
        }
        self.enqueue_load(LoadRequest {
            cell: None,
            item,
            position,
            load_size,
        });
    }

    /// The current thumbnail display size in pixels.
    fn icon_px(&self) -> u32 {
        ICON_SIZES[self.imp().icon_index.get()]
    }

    /// A factory whose cells are sized to the current icon size and load the
    /// resolution appropriate for it.
    fn build_factory(&self) -> gtk::SignalListItemFactory {
        let icon_px = self.icon_px();
        let cache = self.imp().thumb_cache.clone();
        let on_missing: Rc<dyn Fn(&ImageObject) -> bool> = Rc::new(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[upgrade_or]
            false,
            move |item: &ImageObject| window.stamp_for_drag(item)
        ));

        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(move |_, list_item| {
            let list_item = list_item.downcast_ref::<gtk::ListItem>().unwrap();
            let cell = VitrineGridCell::default();
            cell.set_icon_size(icon_px);
            cell.add_drag_source(on_missing.clone());
            list_item.set_child(Some(&cell));
        });
        factory.connect_bind(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_, list_item| {
                let list_item = list_item.downcast_ref::<gtk::ListItem>().unwrap();
                let cell = list_item.child().and_downcast::<VitrineGridCell>().unwrap();
                let item = list_item.item().and_downcast::<ImageObject>().unwrap();
                window.bind_cell(&cell, item, list_item.position(), &cache);
            }
        ));
        factory.connect_unbind(|_, list_item| {
            let list_item = list_item.downcast_ref::<gtk::ListItem>().unwrap();
            if let Some(cell) = list_item.child().and_downcast::<VitrineGridCell>() {
                cell.unbind();
            }
        });
        factory
    }

    /// Display `item` in `cell` synchronously; queue the load (spawned when
    /// scrolling settles) only if the thumbnail isn't already cached.
    fn bind_cell(
        &self,
        cell: &VitrineGridCell,
        item: ImageObject,
        position: u32,
        cache: &crate::thumbnails::ThumbCache,
    ) {
        if cell.bind(&item, cache) {
            let mut pending = self.imp().pending.borrow_mut();
            // One journal entry per cell: a rebind replaces that cell's
            // previous entry, so the journal is bounded by the cell pool
            // and stays small without a count cap. The old newest-400 cap
            // evicted exactly the on-screen rows after a fling — GridView
            // binds ~200 positions ahead of the viewport, so the visible
            // rows are never the newest binds — leaving them permanently
            // blank while their thumbnails sat in the RAM cache (V-28).
            let entry = (cell.downgrade(), item, position);
            match pending
                .iter_mut()
                .find(|(w, _, _)| w.upgrade().is_some_and(|c| &c == cell))
            {
                Some(slot) => *slot = entry,
                None => pending.push(entry),
            }
            drop(pending);
            self.schedule_flush();
        }
    }

    /// Step the icon size by `delta` levels (clamped) and rebuild the factory.
    fn change_icon(&self, delta: i32) {
        let imp = self.imp();
        let new = (imp.icon_index.get() as i32 + delta).clamp(0, ICON_SIZES.len() as i32 - 1);
        if new as usize == imp.icon_index.get() {
            return;
        }
        imp.icon_index.set(new as usize);
        self.apply_icon_size();
        crate::settings::Settings::load().set_icon_px(self.icon_px());
    }

    fn reset_icon(&self) {
        let imp = self.imp();
        if imp.icon_index.get() != DEFAULT_ICON {
            imp.icon_index.set(DEFAULT_ICON);
            self.apply_icon_size();
            crate::settings::Settings::load().set_icon_px(self.icon_px());
        }
    }

    /// Rebuild the grid factory at the current icon size (recreates visible
    /// cells) and update the +/- buttons' sensitivity.
    fn apply_icon_size(&self) {
        if let Some(grid_view) = self.imp().grid_view.borrow().as_ref() {
            grid_view.set_factory(Some(&self.build_factory()));
        }
        self.update_icon_buttons();
    }

    /// Grey out +/- at the ends of the size range.
    fn update_icon_buttons(&self) {
        let imp = self.imp();
        let idx = imp.icon_index.get();
        imp.icon_smaller.set_sensitive(idx > 0);
        imp.icon_larger.set_sensitive(idx < ICON_SIZES.len() - 1);
    }

    /// Positions currently selected in the grid, ascending (into the sorted model).
    fn selected_positions(&self) -> Vec<u32> {
        let Some(selection) = self.imp().selection.borrow().clone() else {
            return Vec::new();
        };
        let n = self.model().map_or(0, |m| m.n_items());
        (0..n).filter(|&pos| selection.is_selected(pos)).collect()
    }

    /// Space: quick-preview the first selected image in the viewer.
    fn preview_selected(&self) {
        if let Some(&pos) = self.selected_positions().first() {
            self.open_viewer(pos);
        }
    }

    /// Number keys 0–5: rate every selected image (0 clears). Updates the items'
    /// `rating` property (so the star overlays repaint at once) and persists via
    /// the annotator, keyed on the content hash stamped from the index.
    fn rate_selection(&self, rating: i32) {
        let Some(model) = self.model() else { return };
        let annotator = self
            .imp()
            .indexer
            .borrow()
            .as_ref()
            .map(|indexer| indexer.annotator());
        let mut rated = 0;
        for pos in self.selected_positions() {
            let Some(item) = model.item(pos).and_downcast::<ImageObject>() else {
                continue;
            };
            item.set_rating(rating);
            let hash = item.content_hash();
            if !hash.is_empty() {
                if let Some(annotator) = &annotator {
                    annotator.set_rating(
                        &hash,
                        if rating == 0 {
                            None
                        } else {
                            Some(rating as i64)
                        },
                    );
                }
                rated += 1;
            }
        }
        if rated == 0 {
            self.toast("Rating needs the image indexed — try again in a moment");
        }
        self.refilter(); // ratings changed → re-evaluate a rating filter
    }

    // --- tagging -------------------------------------------------------------

    /// Build the "Tag Selection" popover: a new-tag entry plus a chip cloud of
    /// existing tags (click to apply), live-filtered by what you type.
    fn setup_tagging(&self) {
        let imp = self.imp();

        let popover = gtk::Popover::new();
        popover.set_width_request(260);
        let content = gtk::Box::new(gtk::Orientation::Vertical, 8);

        let entry = gtk::Entry::builder()
            .placeholder_text(gettextrs::gettext("Tag selection… (Enter)"))
            .build();

        // Add / Remove segmented toggle. The mode decides whether Enter and a
        // chip-click apply the tag to the selection or strip it from it — the
        // one place tags can be taken off en masse (the sidebar does one image).
        let mode_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        mode_box.add_css_class("linked");
        mode_box.set_halign(gtk::Align::Center);
        let add_toggle = gtk::ToggleButton::builder()
            .label(gettextrs::gettext("Add"))
            .active(true)
            .build();
        let remove_toggle = gtk::ToggleButton::builder()
            .label(gettextrs::gettext("Remove"))
            .group(&add_toggle)
            .build();
        mode_box.append(&add_toggle);
        mode_box.append(&remove_toggle);
        content.append(&mode_box);
        content.append(&entry);

        remove_toggle.connect_toggled(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[weak]
            entry,
            move |btn| {
                let remove = btn.is_active();
                window.imp().tag_remove_mode.set(remove);
                entry.set_placeholder_text(Some(&if remove {
                    gettextrs::gettext("Remove tag from selection… (Enter)")
                } else {
                    gettextrs::gettext("Tag selection… (Enter)")
                }));
            }
        ));

        let flowbox = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .column_spacing(4)
            .row_spacing(4)
            .max_children_per_line(4)
            .build();
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .max_content_height(220)
            .propagate_natural_height(true)
            .child(&flowbox)
            .build();
        content.append(&scroller);
        popover.set_child(Some(&content));
        imp.tag_button.set_popover(Some(&popover));

        // Enter applies (or removes) the typed tag, per the current mode.
        entry.connect_activate(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |entry| {
                let add = !window.imp().tag_remove_mode.get();
                window.tag_selection(&entry.text(), add);
                entry.set_text("");
            }
        ));
        // Typing filters the existing-tag chips (case-insensitive substring).
        let filter = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
        flowbox.set_filter_func(glib::clone!(
            #[strong]
            filter,
            move |child| {
                let needle = filter.borrow();
                if needle.is_empty() {
                    return true;
                }
                child
                    .child()
                    .and_downcast::<gtk::Button>()
                    .and_then(|b| b.label())
                    .map(|l| l.to_lowercase().contains(needle.as_str()))
                    .unwrap_or(false)
            }
        ));
        entry.connect_changed(glib::clone!(
            #[weak]
            flowbox,
            move |entry| {
                *filter.borrow_mut() = entry.text().to_lowercase();
                flowbox.invalidate_filter();
            }
        ));
        // Rebuild the chips (with fresh counts) each time the popover opens, and
        // reset to Add mode so a remove is always a deliberate per-open choice.
        popover.connect_show(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[weak]
            entry,
            #[weak]
            add_toggle,
            move |_| {
                entry.set_text("");
                add_toggle.set_active(true);
                window.rebuild_tag_chips();
                entry.grab_focus();
            }
        ));

        *imp.tag_entry.borrow_mut() = Some(entry);
        *imp.tag_flowbox.borrow_mut() = Some(flowbox);
    }

    /// Repopulate the tag chip cloud from the index (existing tags + counts).
    fn rebuild_tag_chips(&self) {
        let Some(flowbox) = self.imp().tag_flowbox.borrow().clone() else {
            return;
        };
        while let Some(child) = flowbox.first_child() {
            flowbox.remove(&child);
        }
        self.ensure_read_db();
        let db = self.imp().read_db.borrow();
        let Some(db) = db.as_ref() else { return };
        for tag in db.all_tags().unwrap_or_default() {
            let chip = gtk::Button::builder()
                .label(&tag.name)
                .tooltip_text(format!("{} image(s)", tag.count))
                .css_classes(["pill"])
                .build();
            let name = tag.name.clone();
            chip.connect_clicked(glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |_| {
                    let add = !window.imp().tag_remove_mode.get();
                    window.tag_selection(&name, add);
                }
            ));
            flowbox.insert(&chip, -1);
        }
    }

    /// Add (`add = true`) or remove (`add = false`) `name` on the current grid
    /// selection — one batched write on the writer thread. Removal is scoped to
    /// the selection, so it never touches the tag's use on other images.
    fn tag_selection(&self, name: &str, add: bool) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        let hashes = self.selected_hashes();
        crate::debug::tag_action(if add { "add" } else { "remove" }, name, hashes.len());
        if hashes.is_empty() {
            self.toast(&self.no_hashes_message("tag"));
            return;
        }
        let accepted = match self.imp().indexer.borrow().as_ref() {
            Some(indexer) => indexer.annotator().tag(name, &hashes, add),
            None => false,
        };
        self.toast(&if !accepted {
            if add {
                "Couldn’t tag — the index writer isn’t running".to_string()
            } else {
                "Couldn’t remove tag — the index writer isn’t running".to_string()
            }
        } else if add {
            match hashes.len() {
                1 => format!("Tagged 1 image “{name}”"),
                n => format!("Tagged {n} images “{name}”"),
            }
        } else {
            match hashes.len() {
                1 => format!("Removed “{name}” from 1 image"),
                n => format!("Removed “{name}” from {n} images"),
            }
        });
        self.imp().tag_button.popdown();
    }

    // --- filter bar ----------------------------------------------------------

    /// Wire the filter bar: min-rating + tag dropdowns and a clear button. The
    /// bar's visibility is bound to the header toggle in Blueprint.
    fn setup_filtering(&self) {
        let imp = self.imp();

        imp.rating_filter.connect_selected_notify(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |dropdown| {
                window.imp().filter_state.borrow_mut().min_rating = dropdown.selected() as i32;
                window.refilter();
            }
        ));
        imp.tag_filter.connect_selected_notify(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |dropdown| window.apply_tag_filter(dropdown.selected())
        ));
        imp.filter_clear.connect_clicked(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| {
                let imp = window.imp();
                imp.rating_filter.set_selected(0);
                imp.tag_filter.set_selected(0);
                imp.search_entry.set_text("");
            }
        ));
        imp.filter_save.connect_clicked(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| window.save_filter_as_collection()
        ));
        // Fuzzy quick-find (V-11): live-filter the grid by name as you type.
        imp.search_entry.connect_search_changed(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |entry| {
                let text = entry.text();
                let term = text.trim();
                window.imp().filter_state.borrow_mut().fuzzy =
                    (!term.is_empty()).then(|| term.to_string());
                // Rescore, refilter, then re-sort: a query ranks by match score;
                // clearing it restores the chosen sort.
                window.recompute_fuzzy_scores(term);
                window.refilter();
                window.apply_sort_state(window.imp().sort_state.get());
            }
        ));
        // Esc in the entry clears the term and closes the bar, back to the grid.
        imp.search_entry.connect_stop_search(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |entry| {
                entry.set_text("");
                window.imp().filter_button.set_active(false);
                if let Some(grid) = window.imp().grid_view.borrow().as_ref() {
                    grid.grab_focus();
                }
            }
        ));
        // Refresh the tag list from the index whenever the bar is opened.
        imp.filter_revealer
            .connect_reveal_child_notify(glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |revealer| {
                    if revealer.reveals_child() {
                        window.refresh_tag_filter();
                    }
                }
            ));
    }

    /// Rebuild the tag dropdown from the index (an "All tags" row + each tag).
    fn refresh_tag_filter(&self) {
        let imp = self.imp();
        self.ensure_read_db();
        let tags: Vec<String> = {
            let db = imp.read_db.borrow();
            match db.as_ref() {
                // Names only: the dropdown shows no counts, so paying for the
                // per-tag count subquery here would be pure waste.
                Some(db) => db.tag_names().unwrap_or_default(),
                None => Vec::new(),
            }
        };
        let mut labels = vec![gettextrs::gettext("All tags")];
        labels.extend(tags.iter().cloned());
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();

        // This runs on every reveal of the bar, so it must not change what is
        // shown. `set_model` resets the selection to row 0 ("All tags"), and
        // taking that as a choice cleared the tag filter — or, while browsing a
        // tag, emptied the grid outright (#14). So swap the model with the
        // notify handler muted and put the applied tag back.
        let applied = imp.filter_state.borrow().tag_name.clone();
        let row = applied
            .as_ref()
            .and_then(|name| tags.iter().position(|t| t == name))
            .map(|i| i as u32 + 1);
        *imp.tag_names.borrow_mut() = tags;
        imp.refreshing_tag_filter.set(true);
        imp.tag_filter.set_model(Some(&gtk::StringList::new(&refs)));
        imp.tag_filter.set_selected(row.unwrap_or(0));
        imp.refreshing_tag_filter.set(false);
        // The applied tag no longer exists (removed from every image): fall
        // back to "All tags" for real, as picking it would.
        if applied.is_some() && row.is_none() {
            self.apply_tag_filter(0);
        }
    }

    /// Apply the tag dropdown selection (0 = All tags → no tag filter).
    fn apply_tag_filter(&self, selected: u32) {
        let imp = self.imp();
        if imp.refreshing_tag_filter.get() {
            return;
        }
        let name = if selected == 0 {
            None
        } else {
            imp.tag_names.borrow().get((selected - 1) as usize).cloned()
        };
        let hashes = name.as_ref().map(|name| {
            self.ensure_read_db();
            let db = imp.read_db.borrow();
            db.as_ref()
                .and_then(|db| db.hashes_with_tag(name).ok())
                .unwrap_or_default()
                .into_iter()
                .collect::<HashSet<String>>()
        });
        {
            let mut state = imp.filter_state.borrow_mut();
            state.tag_hashes = hashes;
            state.tag_name = name.clone();
        }

        // The filter narrows what is already loaded. With nothing open there is
        // nothing to narrow, and picking a tag used to leave the empty state
        // sitting there — so in that case fetch the tag library-wide instead.
        // Once a tag browse *is* the open location, changing the tag re-fetches.
        let browsing_a_tag = matches!(
            *imp.current_location.borrow(),
            Some(Location::Tag(_)) | None
        );
        if browsing_a_tag {
            match name {
                Some(name) => self.open_tag(&name),
                // "All tags" → nothing to show. Empty the grid but keep history:
                // this is a filter change, not closing a folder, so Back should
                // still return to wherever you came from.
                None => {
                    // Still a move away from what was shown: a slower load
                    // must not land in the emptied grid.
                    self.begin_navigation();
                    imp.store.remove_all();
                    imp.content_stack.set_visible_child_name("empty");
                    imp.current_location.borrow_mut().take();
                    self.update_nav_sensitivity();
                }
            }
            return;
        }
        self.refilter();
    }

    /// Load every image carrying `name` into the grid — a library-wide tag browse.
    ///
    /// This is the fetch half of the tag filter: the filter bar can only narrow a
    /// loaded folder, so from the launch state a tag had nothing to act on.
    fn open_tag(&self, name: &str) {
        self.ensure_read_db();
        let items: Vec<ImageObject> = {
            let db = self.imp().read_db.borrow();
            let Some(db) = db.as_ref() else { return };
            let query = vitrine_engine::Query {
                tags_any: vec![name.to_string()],
                ..Default::default()
            };
            // A stale document-portal handle renders as a broken cell while the
            // real file sits right there — prefer the durable path.
            // Prefer the durable path, then drop anything still unreachable —
            // an unplugged drive is offline, not deleted, so the rows stay in the
            // index but have nothing to render.
            let rows = vitrine_engine::drop_unreachable(vitrine_engine::prefer_durable_paths(
                db.query(&query).unwrap_or_default(),
            ));
            let ratings = ratings_for(db, &rows);
            rows.iter()
                .map(|record| {
                    let item = indexed_item(record, &ratings);
                    item.set_date_taken(record.date_taken);
                    item
                })
                .collect()
        };

        self.begin_navigation();
        self.set_location(Location::Tag(name.to_string()));
        let imp = self.imp();
        // Spans folders, so the folder-scoped annotation stamp does not apply.
        *imp.current_folder.borrow_mut() = None;
        imp.store.remove_all();
        imp.store.extend_from_slice(&items);
        imp.content_stack
            .set_visible_child_name(if items.is_empty() { "empty" } else { "grid" });
        if items.is_empty() {
            self.toast(&format!("No images tagged “{name}”"));
        }
    }

    /// Re-run the grid filter (after criteria or ratings change).
    /// Reveal the filter bar and focus the fuzzy quick-find entry (Ctrl+F, `/`).
    fn focus_search(&self) {
        let imp = self.imp();
        imp.filter_button.set_active(true); // filter_revealer's reveal-child binds to this
        imp.search_entry.grab_focus();
    }

    fn refilter(&self) {
        if let Some(filter) = self.imp().filter.borrow().as_ref() {
            filter.changed(gtk::FilterChange::Different);
        }
    }

    /// Precompute fuzzy scores for every item against `term` (empty clears),
    /// matching name and path and keeping the higher score, memoised by path.
    /// The grid filter and sorter then read plain data. Runs on the main thread
    /// — a few ms over ~7k items, and GtkSearchEntry already debounces; offload
    /// to a worker like `recompute_script_keys` if it ever stalls on a very
    /// large library.
    fn recompute_fuzzy_scores(&self, term: &str) {
        use fuzzy_matcher::FuzzyMatcher;
        let imp = self.imp();
        let mut scores = imp.fuzzy_scores.borrow_mut();
        scores.clear();
        let term = term.trim();
        if term.is_empty() {
            return;
        }
        let matcher = fuzzy_matcher::skim::SkimMatcherV2::default();
        for i in 0..imp.store.n_items() {
            let Some(obj) = imp.store.item(i).and_downcast::<ImageObject>() else {
                continue;
            };
            let name_score = matcher.fuzzy_match(&obj.display_name(), term);
            let path = obj.file().path().map(|p| p.to_string_lossy().into_owned());
            let path_score = path.as_deref().and_then(|p| matcher.fuzzy_match(p, term));
            if let Some(best) = name_score.into_iter().chain(path_score).max() {
                scores.insert(script_memo_key(&obj), best);
            }
        }
    }

    /// The current filter bar state as a smart-collection predicate (library-wide;
    /// the filter's per-view tag hash-set becomes a `tags_any` name).
    fn current_filter_query(&self) -> Option<vitrine_engine::Query> {
        let state = self.imp().filter_state.borrow();
        if state.min_rating <= 0 && state.tag_name.is_none() {
            return None; // nothing to save
        }
        let mut query = vitrine_engine::Query::default();
        if state.min_rating > 0 {
            query.rating_min = Some(state.min_rating as i64);
        }
        if let Some(name) = &state.tag_name {
            query.tags_any = vec![name.clone()];
        }
        Some(query)
    }

    /// Save the current filter as a named smart collection.
    fn save_filter_as_collection(&self) {
        let Some(query) = self.current_filter_query() else {
            self.toast("Set a rating or tag filter first");
            return;
        };
        let entry = gtk::Entry::builder()
            .placeholder_text(gettextrs::gettext("Collection name"))
            .activates_default(true)
            .build();
        let dialog = adw::AlertDialog::new(Some(&gettextrs::gettext("Save as Collection")), None);
        dialog.set_body(&gettextrs::gettext(
            "A smart collection updates automatically as images match this filter.",
        ));
        dialog.set_extra_child(Some(&entry));
        dialog.add_response("cancel", &gettextrs::gettext("Cancel"));
        dialog.add_response("save", &gettextrs::gettext("Save"));
        dialog.set_response_appearance("save", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("save"));
        dialog.set_close_response("cancel");
        dialog.connect_response(
            None,
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                #[weak]
                entry,
                move |_, response| {
                    if response != "save" {
                        return;
                    }
                    let name = entry.text().trim().to_string();
                    if name.is_empty() {
                        return;
                    }
                    if let Some(indexer) = window.imp().indexer.borrow().as_ref() {
                        indexer
                            .annotator()
                            .create_smart_collection(&name, query.clone());
                    }
                    window.toast(&gettextrs::gettext("Smart collection saved"));
                }
            ),
        );
        dialog.present(Some(self));
    }

    // --- navigation: bookmarks, folder tree, back button ---------------------

    fn setup_navigation(&self) {
        let imp = self.imp();

        // Resume the grid's load pump when the viewer is popped — pump_loads
        // stands down while the viewer page is on top (filmstrip priority),
        // and nothing else re-pumps until a new cell binds.
        imp.nav_view.connect_visible_page_notify(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| {
                if !window.viewer_is_visible() {
                    window.pump_loads();
                }
            }
        ));

        imp.back_button.connect_clicked(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| window.go_back()
        ));

        imp.forward_button.connect_clicked(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| window.go_forward()
        ));

        imp.home_button.connect_clicked(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| window.clear_viewport()
        ));

        // Bookmarks: click to open.
        imp.bookmarks_list.connect_row_activated(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_, row| {
                let idx = row.index();
                if let Some(bookmark) = window.imp().bookmarks.borrow().get(idx as usize).cloned() {
                    window.open_location(gio::File::for_path(&bookmark.path));
                }
            }
        ));

        // Drop folders onto the bookmarks list to add them (Nautilus gesture).
        // Drop folders anywhere on the Places pane (a ListBox only spans its own
        // rows, so target the whole scroller as the drop zone).
        let drop = gtk::DropTarget::new(
            gtk::gdk::FileList::static_type(),
            gtk::gdk::DragAction::COPY | gtk::gdk::DragAction::MOVE,
        );
        drop.connect_drop(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[upgrade_or]
            false,
            move |_, value, _, _| {
                let Ok(list) = value.get::<gtk::gdk::FileList>() else {
                    return false;
                };
                let settings = crate::settings::Settings::load();
                let mut added = false;
                for file in list.files() {
                    if let Some(path) = file.path() {
                        if path.is_dir() && settings.add_bookmark(&path) {
                            added = true;
                        }
                    }
                }
                if added {
                    window.refresh_bookmarks();
                    window.toast("Folder bookmarked");
                }
                added
            }
        ));
        imp.places_scroller.add_controller(drop);

        // Drop onto the viewport itself, not just the sidebar row.
        //
        // A collection row is a ~30px strip; the grid is the whole content area
        // and is where the gesture naturally aims — you drag images *into the
        // collection you are looking at*. Dropping a folder while no catalog is
        // open opens it, which also gives the empty "No Folder Open" state
        // something to accept.
        let content_drop = gtk::DropTarget::new(glib::Type::INVALID, gtk::gdk::DragAction::COPY);
        content_drop.set_types(&[gtk::gdk::FileList::static_type()]);
        content_drop.connect_drop(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[upgrade_or]
            false,
            move |_, value, _, _| {
                let Ok(list) = value.get::<gtk::gdk::FileList>() else {
                    crate::debug::drop_event("viewport", "unhandled", 0);
                    return false;
                };
                let files = list.files();

                // Looking at a catalog → the drop means "add these to it".
                if let Some(id) = window.current_catalog_id() {
                    crate::debug::drop_event("viewport", "files", files.len());
                    window.add_dropped_files_to_catalog(id, files);
                    return true;
                }

                // Otherwise a dropped folder is a request to browse it.
                if let Some(dir) = files
                    .iter()
                    .find(|f| f.path().map(|p| p.is_dir()).unwrap_or(false))
                {
                    crate::debug::drop_event("viewport", "folder", 1);
                    window.open_location(dir.clone());
                    return true;
                }

                crate::debug::drop_event("viewport", "no-target", files.len());
                window.toast("Open a catalog to drop images into it");
                false
            }
        ));
        imp.content_stack.add_controller(content_drop);

        // Reorder bookmarks: a list-level drop target lands the dragged bookmark
        // wherever you drop it (the row under the cursor, or the end).
        let reorder = gtk::DropTarget::new(i32::static_type(), gtk::gdk::DragAction::MOVE);
        // Show a drop-line at the insert position as you drag over the list.
        reorder.connect_motion(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[upgrade_or]
            gtk::gdk::DragAction::empty(),
            move |_, _, y| {
                window.highlight_bookmark_drop(y);
                gtk::gdk::DragAction::MOVE
            }
        ));
        reorder.connect_leave(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| window.clear_bookmark_drop()
        ));
        reorder.connect_drop(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[upgrade_or]
            false,
            move |_, value, _, y| {
                window.clear_bookmark_drop();
                let Ok(from) = value.get::<i32>() else {
                    return false;
                };
                // The row under the cursor (or the end if dropped past the last).
                let to = match window.imp().bookmarks_list.row_at_y(y as i32) {
                    Some(row) => row.index() as usize,
                    None => window.imp().bookmarks.borrow().len(),
                };
                window.reorder_bookmark(from as usize, to);
                true
            }
        ));
        imp.bookmarks_list.add_controller(reorder);

        // Ctrl+D bookmarks the current folder.
        let bookmark = gio::SimpleAction::new("bookmark-current", None);
        bookmark.connect_activate(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_, _| window.bookmark_current()
        ));
        self.add_action(&bookmark);

        self.refresh_bookmarks();
        self.setup_folder_tree();

        // Live offline/online bookmark state: any mount change re-evaluates the
        // rows, so an unplugged USB greys out and auto-revives on reconnect
        // (§14.2 first cut — the VolumeMonitor is a process-lifetime singleton,
        // so the handlers stay connected without storing it).
        let monitor = gio::VolumeMonitor::get();
        monitor.connect_mount_added(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_, _| window.refresh_bookmarks()
        ));
        monitor.connect_mount_removed(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_, _| window.refresh_bookmarks()
        ));
    }

    /// Every navigation that replaces the grid's contents starts here (#13).
    ///
    /// - Returns to the grid if the viewer is open. The viewer shows the grid's
    ///   own model, so swapping the store under it left it on the *old*
    ///   location's image and Properties with a half-swapped filmstrip; the
    ///   sidebar stays clickable under the viewer, so this was easy to reach.
    ///   Re-entering the viewer reopens it fresh on the new location.
    /// - Bumps the load generation, so an async load from an earlier navigation
    ///   that finishes late is dropped (#12). Returns the new token for loads
    ///   that are themselves async.
    fn begin_navigation(&self) -> u64 {
        let imp = self.imp();
        // The Process view holds images of the location being left.
        if self.nav_stack_contains("viewer") || self.nav_stack_contains(crate::process::TAG) {
            imp.nav_view.pop_to_tag("browser");
        }
        imp.load_generation.bump()
    }

    /// Move to `new`, pushing the current location onto the Back history (unless
    /// we're navigating via Back/Forward). A fresh navigation invalidates the
    /// Forward stack, as in a web browser. No-op if it's where we already are.
    fn set_location(&self, new: Location) {
        let imp = self.imp();
        let previous = imp.current_location.borrow().clone();
        if previous.as_ref() == Some(&new) {
            return;
        }
        // A new location resets quick-find — its scores are per-view; a stale
        // query would filter the new view against the old folder's names.
        imp.search_entry.set_text("");
        if !imp.navigating_back.get() {
            if let Some(previous) = previous {
                imp.history.borrow_mut().push(previous);
            }
            imp.forward.borrow_mut().clear();
        }
        *imp.current_location.borrow_mut() = Some(new);
        self.update_nav_sensitivity();
    }

    /// Go to the previously-visited location, banking the current one on Forward.
    fn go_back(&self) {
        let Some(previous) = self.imp().history.borrow_mut().pop() else {
            return;
        };
        if let Some(current) = self.imp().current_location.borrow().clone() {
            self.imp().forward.borrow_mut().push(current);
        }
        self.navigate_to(previous);
    }

    /// Go to the location we last backed out of, banking the current one on Back.
    fn go_forward(&self) {
        let Some(next) = self.imp().forward.borrow_mut().pop() else {
            return;
        };
        if let Some(current) = self.imp().current_location.borrow().clone() {
            self.imp().history.borrow_mut().push(current);
        }
        self.navigate_to(next);
    }

    /// Load `target` without recording history (used by Back/Forward, which
    /// manage the stacks themselves).
    fn navigate_to(&self, target: Location) {
        self.imp().navigating_back.set(true);
        match &target {
            Location::Folder(path) => self.load_folder(gio::File::for_path(path)),
            Location::Collection(id) => self.open_collection(*id),
            Location::Tag(name) => self.open_tag(&name.clone()),
        }
        *self.imp().current_location.borrow_mut() = Some(target);
        self.imp().navigating_back.set(false);
        self.update_nav_sensitivity();
    }

    fn update_nav_sensitivity(&self) {
        let imp = self.imp();
        imp.back_button
            .set_sensitive(!imp.history.borrow().is_empty());
        imp.forward_button
            .set_sensitive(!imp.forward.borrow().is_empty());
        imp.home_button
            .set_sensitive(imp.current_location.borrow().is_some());
    }

    /// Close whatever is open and return to the launch state.
    ///
    /// There was no way back to "No Folder Open" short of restarting: every
    /// gesture in the app moves *between* locations. Clears history too — it
    /// describes a session that is over, and leaving Back armed to re-enter a
    /// folder you just closed reads as the close not having worked.
    fn clear_viewport(&self) {
        let imp = self.imp();
        self.begin_navigation();
        imp.store.remove_all();
        imp.content_stack.set_visible_child_name("empty");
        imp.current_location.borrow_mut().take();
        imp.current_folder.borrow_mut().take();
        imp.history.borrow_mut().clear();
        imp.forward.borrow_mut().clear();
        self.clear_selection();
        self.update_nav_sensitivity();
    }

    /// Bookmark the folder currently shown.
    fn bookmark_current(&self) {
        let Some(folder) = self.imp().current_folder.borrow().clone() else {
            self.toast("Open a folder to bookmark it");
            return;
        };
        if crate::settings::Settings::load().add_bookmark(&folder) {
            self.refresh_bookmarks();
            self.toast("Bookmarked");
        } else {
            self.toast("Already bookmarked");
        }
    }

    /// Rebuild the bookmarks list from settings.
    fn refresh_bookmarks(&self) {
        let imp = self.imp();
        while let Some(row) = imp.bookmarks_list.row_at_index(0) {
            imp.bookmarks_list.remove(&row);
        }

        let bookmarks = crate::settings::Settings::load().bookmarks();
        imp.bookmarks_heading.set_visible(!bookmarks.is_empty());
        for (index, bookmark) in bookmarks.iter().enumerate() {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            row.set_margin_start(6);
            row.set_margin_end(6);
            row.set_margin_top(6);
            row.set_margin_bottom(6);
            // §14.2 (first cut): a bookmark whose folder is gone renders greyed
            // instead of opening a broken grid. Removable-media paths get the
            // drive icon so "offline USB" reads differently from "deleted".
            let available = bookmark.path.exists();
            let removable =
                bookmark.path.starts_with("/run/media") || bookmark.path.starts_with("/media");
            let icon = if available {
                "folder-symbolic"
            } else if removable {
                "drive-removable-media-symbolic"
            } else {
                "folder-symbolic"
            };
            row.append(&gtk::Image::from_icon_name(icon));
            row.append(
                &gtk::Label::builder()
                    .label(&bookmark.name)
                    .halign(gtk::Align::Start)
                    .hexpand(true)
                    .ellipsize(gtk::pango::EllipsizeMode::End)
                    .build(),
            );
            if !available {
                row.set_sensitive(false);
                row.set_tooltip_text(Some(&if removable {
                    gettextrs::gettext("Drive not connected")
                } else {
                    gettextrs::gettext("Folder not found")
                }));
            }

            // Right-click → context menu (rename / remove / move), Nautilus-style.
            let menu = gtk::GestureClick::new();
            menu.set_button(gtk::gdk::BUTTON_SECONDARY);
            menu.connect_pressed(glib::clone!(
                #[weak(rename_to = window)]
                self,
                #[weak]
                row,
                move |gesture, _, x, y| {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                    window.show_bookmark_menu(index, row.upcast_ref(), x, y);
                }
            ));
            row.add_controller(menu);

            // Drag to reorder: the source carries this row's index; the drop is
            // handled at the list level (see setup_navigation) so you can drop
            // anywhere to land the bookmark there.
            let source = gtk::DragSource::new();
            source.set_actions(gtk::gdk::DragAction::MOVE);
            source.connect_prepare(move |_, _, _| {
                Some(gtk::gdk::ContentProvider::for_value(
                    &(index as i32).to_value(),
                ))
            });
            // Drag the row's own image as the cursor icon.
            source.connect_drag_begin(glib::clone!(
                #[weak]
                row,
                move |source, _| {
                    let paintable = gtk::WidgetPaintable::new(Some(&row)).current_image();
                    source.set_icon(Some(&paintable), 0, 0);
                }
            ));
            row.add_controller(source);

            imp.bookmarks_list.append(&row);
        }
        *imp.bookmarks.borrow_mut() = bookmarks;
    }

    /// Show a drop-line at the row the cursor is over (where a reordered
    /// bookmark would land), or at the bottom of the last row past the end.
    fn highlight_bookmark_drop(&self, y: f64) {
        self.clear_bookmark_drop();
        let list = &self.imp().bookmarks_list;
        if let Some(row) = list.row_at_y(y as i32) {
            row.add_css_class("drop-before");
        } else {
            // Below the last row → indicate an append.
            let mut last = None;
            let mut i = 0;
            while let Some(row) = list.row_at_index(i) {
                last = Some(row);
                i += 1;
            }
            if let Some(row) = last {
                row.add_css_class("drop-after");
            }
        }
    }

    /// Clear the reorder drop-line from every bookmark row.
    fn clear_bookmark_drop(&self) {
        let list = &self.imp().bookmarks_list;
        let mut i = 0;
        while let Some(row) = list.row_at_index(i) {
            row.remove_css_class("drop-before");
            row.remove_css_class("drop-after");
            i += 1;
        }
    }

    /// Right-click menu for a bookmark: open, rename, remove, move up/down.
    fn show_bookmark_menu(&self, index: usize, anchor: &gtk::Widget, x: f64, y: f64) {
        let popover = gtk::Popover::new();
        popover.set_parent(anchor);
        popover.set_has_arrow(false);
        popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        popover.connect_closed(|popover| popover.unparent());

        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let count = self.imp().bookmarks.borrow().len();
        let entries: &[(&str, i64)] = &[
            ("Open", 0),
            ("Rename…", 1),
            ("Remove", 2),
            ("Move Up", 3),
            ("Move Down", 4),
        ];
        for (label, action) in entries {
            // Move Up/Down only when there's somewhere to move.
            if (*action == 3 && index == 0) || (*action == 4 && index + 1 >= count) {
                continue;
            }
            let button = gtk::Button::builder()
                .label(gettextrs::gettext(*label))
                .css_classes(["flat"])
                .build();
            if let Some(child) = button.child().and_downcast::<gtk::Label>() {
                child.set_xalign(0.0);
            }
            let action = *action;
            button.connect_clicked(glib::clone!(
                #[weak(rename_to = window)]
                self,
                #[weak]
                popover,
                move |_| {
                    window.bookmark_action(index, action);
                    popover.popdown();
                }
            ));
            content.append(&button);
        }
        popover.set_child(Some(&content));
        popover.popup();
    }

    fn bookmark_action(&self, index: usize, action: i64) {
        let bookmark = match self.imp().bookmarks.borrow().get(index).cloned() {
            Some(b) => b,
            None => return,
        };
        match action {
            0 => self.open_location(gio::File::for_path(&bookmark.path)),
            1 => self.rename_bookmark_dialog(index),
            2 => {
                crate::settings::Settings::load().remove_bookmark(&bookmark.path);
                self.refresh_bookmarks();
            }
            3 => self.move_bookmark(index, -1),
            4 => self.move_bookmark(index, 1),
            _ => {}
        }
    }

    /// Move a bookmark up (`-1`) or down (`+1`) one position.
    fn move_bookmark(&self, index: usize, delta: i32) {
        let mut list = self.imp().bookmarks.borrow().clone();
        let target = index as i32 + delta;
        if target < 0 || target as usize >= list.len() {
            return;
        }
        list.swap(index, target as usize);
        crate::settings::Settings::load().set_bookmarks(&list);
        self.refresh_bookmarks();
    }

    /// Move the bookmark at `from` to sit at position `to` (drag reorder).
    fn reorder_bookmark(&self, from: usize, to: usize) {
        let mut list = self.imp().bookmarks.borrow().clone();
        if from >= list.len() || from == to {
            return;
        }
        let bookmark = list.remove(from);
        let dest = if from < to { to.saturating_sub(1) } else { to };
        list.insert(dest.min(list.len()), bookmark);
        crate::settings::Settings::load().set_bookmarks(&list);
        self.refresh_bookmarks();
    }

    /// Rename a bookmark's display name (its target folder is unchanged).
    fn rename_bookmark_dialog(&self, index: usize) {
        let Some(bookmark) = self.imp().bookmarks.borrow().get(index).cloned() else {
            return;
        };
        let entry = gtk::Entry::builder()
            .text(&bookmark.name)
            .activates_default(true)
            .build();
        let dialog = adw::AlertDialog::new(Some(&gettextrs::gettext("Rename Bookmark")), None);
        dialog.set_extra_child(Some(&entry));
        dialog.add_response("cancel", &gettextrs::gettext("Cancel"));
        dialog.add_response("rename", &gettextrs::gettext("Rename"));
        dialog.set_response_appearance("rename", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("rename"));
        dialog.set_close_response("cancel");
        dialog.connect_response(
            None,
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                #[weak]
                entry,
                move |_, response| {
                    if response != "rename" {
                        return;
                    }
                    let name = entry.text().trim().to_string();
                    if name.is_empty() {
                        return;
                    }
                    let mut list = window.imp().bookmarks.borrow().clone();
                    if let Some(bookmark) = list.get_mut(index) {
                        bookmark.name = name;
                        crate::settings::Settings::load().set_bookmarks(&list);
                        window.refresh_bookmarks();
                    }
                }
            ),
        );
        dialog.present(Some(self));
    }

    /// The folders the sandbox can browse (Pictures + library roots), deduped.
    fn accessible_roots(&self) -> Vec<gio::File> {
        let mut roots = Vec::new();
        let mut seen = HashSet::new();
        let mut push = |path: PathBuf| {
            if seen.insert(path.clone()) {
                roots.push(gio::File::for_path(path));
            }
        };
        if let Some(pictures) = glib::user_special_dir(glib::UserDirectory::Pictures) {
            push(pictures);
        }
        for root in crate::settings::Settings::load().roots() {
            push(root);
        }
        roots
    }

    /// Build the lazy directory tree (rooted at the accessible locations — the
    /// sandbox can't see a full host tree, §4).
    fn setup_folder_tree(&self) {
        let root_store = gio::ListStore::new::<gio::File>();
        for root in self.accessible_roots() {
            root_store.append(&root);
        }
        let tree = gtk::TreeListModel::new(root_store, false, false, |item| {
            item.downcast_ref::<gio::File>().and_then(dir_children)
        });
        let selection = gtk::SingleSelection::new(Some(tree));

        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(|_, list_item| {
            let list_item = list_item.downcast_ref::<gtk::ListItem>().unwrap();
            let content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            content.append(&gtk::Image::from_icon_name("folder-symbolic"));
            content.append(
                &gtk::Label::builder()
                    .ellipsize(gtk::pango::EllipsizeMode::End)
                    .build(),
            );
            let expander = gtk::TreeExpander::new();
            expander.set_child(Some(&content));
            list_item.set_child(Some(&expander));
        });
        factory.connect_bind(|_, list_item| {
            let list_item = list_item.downcast_ref::<gtk::ListItem>().unwrap();
            let Some(expander) = list_item.child().and_downcast::<gtk::TreeExpander>() else {
                return;
            };
            let Some(row) = list_item.item().and_downcast::<gtk::TreeListRow>() else {
                return;
            };
            expander.set_list_row(Some(&row));
            if let Some(file) = row.item().and_downcast::<gio::File>() {
                if let Some(label) = expander
                    .child()
                    .and_downcast::<gtk::Box>()
                    .and_then(|b| b.last_child())
                    .and_downcast::<gtk::Label>()
                {
                    let name = file
                        .basename()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    label.set_text(&name);
                }
            }
        });

        let listview = &self.imp().folder_tree;
        listview.set_model(Some(&selection));
        listview.set_factory(Some(&factory));
        listview.connect_activate(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[strong]
            selection,
            move |_, pos| {
                if let Some(file) = selection
                    .item(pos)
                    .and_downcast::<gtk::TreeListRow>()
                    .and_then(|r| r.item())
                    .and_downcast::<gio::File>()
                {
                    window.open_location(file);
                }
            }
        ));
    }

    // --- rotate / flip the selection -----------------------------------------

    /// Compose `op` onto every selected image's non-destructive orientation
    /// (content-hash keyed, files untouched, exactly like the viewer's edit
    /// card), repaint their cells, and offer the whole batch as one Undo.
    fn orient_selection(&self, op: vitrine_engine::OrientOp) -> Rc<OrientBatch> {
        let Some(model) = self.model() else {
            return Rc::default();
        };
        let mut changes = Vec::new(); // (item, before, after)
        let mut skipped = 0;
        for pos in self.selected_positions() {
            let Some(item) = model.item(pos).and_downcast::<ImageObject>() else {
                continue;
            };
            if item.content_hash().is_empty() {
                skipped += 1;
                continue;
            }
            let before = item.orientation();
            let after = vitrine_engine::compose_orientation(before as i64, op) as i32;
            changes.push((item, before, after));
        }
        if changes.is_empty() {
            if skipped > 0 {
                self.toast("Rotating needs the images indexed — try again in a moment");
            }
            return Rc::default();
        }
        let states: Vec<_> = changes.iter().map(|(i, _, a)| (i.clone(), *a)).collect();
        self.write_orientations(&states);

        let n = changes.len();
        let verb = match op {
            vitrine_engine::OrientOp::RotateCw | vitrine_engine::OrientOp::RotateCcw => "Rotated",
            _ => "Flipped",
        };
        let mut title = if n == 1 {
            format!("{verb} 1 image")
        } else {
            format!("{verb} {n} images")
        };
        if skipped > 0 {
            title.push_str(&format!(" ({skipped} not indexed yet, skipped)"));
        }
        let toast = adw::Toast::builder()
            .title(title)
            .button_label("_Undo")
            .use_markup(false)
            .build();
        let changes = Rc::new(changes);
        toast.connect_button_clicked(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[strong]
            changes,
            move |_| window.undo_orientations(&changes)
        ));
        self.imp().toast_overlay.add_toast(toast);
        changes
    }

    /// Undo one rotate/flip batch — only for images still in the state it
    /// left them in: anything turned again since keeps its newer orientation.
    fn undo_orientations(&self, changes: &OrientBatch) {
        let undo: Vec<_> = changes
            .iter()
            .filter(|(item, _, after)| item.orientation() == *after)
            .map(|(item, before, _)| (item.clone(), *before))
            .collect();
        self.write_orientations(&undo);
    }

    /// Set and persist each item's orientation, then repaint the grid cells
    /// showing them. The viewer's per-image undo history for these images is
    /// dropped: its states predate this change and would undo past it.
    fn write_orientations(&self, states: &[(ImageObject, i32)]) {
        let imp = self.imp();
        let annotator = imp.indexer.borrow().as_ref().map(|i| i.annotator());
        for (item, orientation) in states {
            item.set_orientation(*orientation);
            if let Some(annotator) = &annotator {
                annotator.set_orientation(&item.content_hash(), *orientation as i64);
            }
            if let Some(viewer) = imp.viewer.borrow().as_ref() {
                viewer.forget_edit_history(&item.file().uri());
            }
        }
        self.refresh_cells(states.iter().map(|(item, _)| item));
    }

    /// Rebind the grid cells currently showing any of `items`, so a changed
    /// orientation (a new thumbnail cache key) paints from RAM or reloads.
    /// Rebinding the cells directly keeps the selection — emitting
    /// items-changed on the model would drop it.
    fn refresh_cells<'a>(&self, items: impl Iterator<Item = &'a ImageObject>) {
        let imp = self.imp();
        let Some(grid_view) = imp.grid_view.borrow().clone() else {
            return;
        };
        let Some(model) = self.model() else { return };
        let wanted: Vec<&ImageObject> = items.collect();
        let mut cells = Vec::new();
        collect_cells(grid_view.upcast_ref(), &mut cells);
        for cell in cells {
            let Some(item) = cell.item() else { continue };
            if !wanted.contains(&&item) {
                continue;
            }
            let position = (0..model.n_items())
                .find(|&p| {
                    model
                        .item(p)
                        .is_some_and(|o| &o == item.upcast_ref::<glib::Object>())
                })
                .unwrap_or(0);
            self.bind_cell(&cell, item, position, &imp.thumb_cache);
        }
    }

    // --- process (colour tools) ----------------------------------------------

    /// "Process…" is offered while at least one image is selected.
    fn update_process_action(&self) {
        let Some(action) = self
            .lookup_action("process")
            .and_downcast::<gio::SimpleAction>()
        else {
            return;
        };
        let any = self
            .imp()
            .selection
            .borrow()
            .as_ref()
            .is_some_and(|s| !s.selection().is_empty());
        action.set_enabled(any);
    }

    /// The right-click menu of a grid image. With two or more images selected
    /// it starts with a row of four icon buttons that rotate or flip the whole
    /// selection (one image is turned in the viewer, which has undo and redo
    /// for it); "Process…" follows when the ImageMagick add-on is installed.
    /// Returns false when there is nothing to offer, leaving the click alone.
    fn show_image_menu(&self, item: &ImageObject, anchor: &gtk::Widget, x: f64, y: f64) -> bool {
        let (Some(selection), Some(model)) = (self.imp().selection.borrow().clone(), self.model())
        else {
            return false;
        };
        let Some(position) = (0..model.n_items()).find(|&pos| {
            model
                .item(pos)
                .is_some_and(|o| &o == item.upcast_ref::<glib::Object>())
        }) else {
            return false;
        };
        if !selection.is_selected(position) {
            selection.select_item(position, true);
        }
        let several = selection.selection().size() >= 2;
        let process = self.lookup_action("process").is_some();
        if !several && !process {
            return false;
        }

        let menu = gio::Menu::new();
        if several {
            // The viewer's edit card uses the same four icons.
            let row = gio::Menu::new();
            for (label, target, icon) in [
                ("Rotate Left", "ccw", "object-rotate-left-symbolic"),
                ("Rotate Right", "cw", "object-rotate-right-symbolic"),
                ("Flip Horizontally", "h", "object-flip-horizontal-symbolic"),
                ("Flip Vertically", "v", "object-flip-vertical-symbolic"),
            ] {
                let item = gio::MenuItem::new(
                    Some(&gettextrs::gettext(label)),
                    Some(&format!("win.orient-selection::{target}")),
                );
                item.set_attribute_value("verb-icon", Some(&icon.to_variant()));
                row.append_item(&item);
            }
            let section = gio::MenuItem::new_section(None, &row);
            section.set_attribute_value("display-hint", Some(&"horizontal-buttons".to_variant()));
            menu.append_item(&section);
        }
        if process {
            let section = gio::Menu::new();
            section.append(Some(&gettextrs::gettext("_Process…")), Some("win.process"));
            menu.append_section(None, &section);
        }
        let popover = gtk::PopoverMenu::from_model(Some(&menu));
        popover.set_parent(anchor);
        popover.set_has_arrow(false);
        popover.set_halign(gtk::Align::Start);
        popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        popover.connect_closed(|popover| {
            // Unparent after the click has been delivered: the item's action
            // fires as the popover closes.
            let popover = popover.clone();
            glib::idle_add_local_once(move || popover.unparent());
        });
        // Popped up on the next turn of the loop, not here: a menu with
        // sections shown in the same turn it was built is given less height
        // than it needs (short by its separator), and then scrolls with its
        // first row cut off.
        let size = selection.selection().size();
        glib::idle_add_local_once(move || {
            popover.popup();
            if crate::debug::enabled() {
                glib::timeout_add_local_once(std::time::Duration::from_millis(300), move || {
                    let (_, natural, _, _) = popover.measure(gtk::Orientation::Vertical, -1);
                    eprintln!(
                        "VDBG-MENU position={position} selected={size} rotate_row={several} \
                         height={} natural={natural} fits={}",
                        popover.height(),
                        popover.height() >= natural
                    );
                });
            }
        });
        true
    }

    /// Open the Process view on the images selected in the grid.
    fn show_process(&self) {
        // The shortcut works window-wide; this way in starts from the grid.
        let on_grid = self
            .imp()
            .nav_view
            .visible_page()
            .and_then(|page| page.tag())
            .is_some_and(|tag| tag == "browser");
        let Some(model) = self.model() else { return };
        if !on_grid {
            return;
        }
        let items = self
            .selected_positions()
            .into_iter()
            .filter_map(|pos| model.item(pos).and_downcast::<ImageObject>())
            .collect();
        self.open_process(items);
    }

    /// Open the Process view on the one image the viewer is showing (the edit
    /// card's "Adjust Colours…"); Back returns to the viewer.
    fn show_process_for_viewed(&self) {
        let imp = self.imp();
        let in_viewer = imp
            .nav_view
            .visible_page()
            .and_then(|page| page.tag())
            .is_some_and(|tag| tag == "viewer");
        let item = imp.viewer.borrow().as_ref().and_then(|v| v.current_item());
        if let (true, Some(item)) = (in_viewer, item) {
            self.open_process(vec![item]);
        }
    }

    /// Push the Process view holding `items` as they are now.
    fn open_process(&self, items: Vec<ImageObject>) {
        let imp = self.imp();
        // The grid's own thumbnails, where they are in memory, for the strip.
        let load_px = self.icon_px().max(crate::grid_cell::MIN_LOAD_PX);
        let cache = imp.thumb_cache.clone();
        let targets: Vec<crate::process::Target> = items
            .into_iter()
            .filter_map(|item| {
                Some(crate::process::Target {
                    path: item.file().path()?,
                    byte_size: item.size(),
                    content_hash: item.content_hash(),
                    orientation: item.orientation(),
                    crop: item.crop(),
                    thumbnail: cache
                        .borrow_mut()
                        .get(
                            &(crate::thumbnails::ram_key(
                                &item.file().uri(),
                                item.mtime(),
                                load_px,
                            ) + &crate::thumbnails::edit_key(item.orientation(), item.crop())),
                        )
                        .cloned(),
                })
            })
            .collect();
        if targets.is_empty() {
            return;
        }
        let view = imp
            .process_view
            .borrow_mut()
            .get_or_insert_with(|| {
                let view = crate::process::ProcessView::new();
                view.set_hooks(crate::process::Hooks {
                    record: Box::new(glib::clone!(
                        #[weak(rename_to = window)]
                        self,
                        #[upgrade_or_default]
                        move |outcomes, replaced, tag| {
                            let indexer = window.imp().indexer.borrow();
                            let Some(indexer) = indexer.as_ref() else {
                                return Default::default();
                            };
                            let annotator = indexer.annotator();
                            crate::colour_tools::record(
                                outcomes,
                                replaced,
                                tag,
                                &crate::colour_tools::Index {
                                    indexer,
                                    annotator: &annotator,
                                },
                            )
                        }
                    )),
                    replaced: Box::new(glib::clone!(
                        #[weak(rename_to = window)]
                        self,
                        move |summary| {
                            // Reloading the location leaves the Process view
                            // and rebuilds the grid's items from disk, so no
                            // thumbnail or hash of a replaced file survives.
                            let here = window.imp().current_location.borrow().clone();
                            match here {
                                Some(location) => window.navigate_to(location),
                                None => {
                                    window.imp().nav_view.pop_to_tag("browser");
                                }
                            }
                            window.toast(summary);
                        }
                    )),
                });
                view
            })
            .clone();
        view.set_targets(targets);
        if let Some(host) = imp.script_host.borrow().clone() {
            view.set_host(host);
        }
        // Dev aid: VITRINE_RECIPE=<name>[:key=value,…] chooses a recipe.
        if let Ok(spec) = std::env::var("VITRINE_RECIPE") {
            view.choose_for_dev(&spec);
        }
        if let Some(index) = std::env::var("VITRINE_STRIP")
            .ok()
            .and_then(|s| s.parse().ok())
        {
            view.choose_target_for_dev(index);
        }
        // Dev aid: VITRINE_APPLY=dialog|folder|beside|replace, once the recipe
        // has had time to answer.
        if let Ok(what) = std::env::var("VITRINE_APPLY") {
            let view = view.clone();
            glib::timeout_add_seconds_local_once(2, move || view.apply_for_dev(&what));
        }
        if crate::debug::enabled() {
            eprintln!("VDBG-PROCESS open images={}", view.len());
        }
        imp.nav_view.push(view.page());
    }

    // --- duplicates ----------------------------------------------------------

    /// Open (or refresh) the Duplicates page and push it onto the nav view.
    fn show_duplicates(&self) {
        let imp = self.imp();
        if imp.duplicates_page.borrow().is_none() {
            self.build_duplicates_page();
        }
        // Duplicates are meaningful within the tree you are looking at (copies
        // across backup volumes are a backup, not waste), so scope the scan to
        // the folder open at entry; nothing open scans the whole library.
        *imp.dedup_scope.borrow_mut() = imp.current_folder.borrow().clone();
        self.refresh_duplicates();
        // Same stack-vs-pool distinction as the viewer — see `nav_stack_contains`.
        if self.nav_stack_contains("duplicates") {
            imp.nav_view.pop_to_tag("duplicates");
        } else if let Some(page) = imp.duplicates_page.borrow().as_ref() {
            imp.nav_view.push(page);
        }
    }

    /// Build the Duplicates page shell: a header with an Exact/Similar switch and
    /// a scrollable content box (filled by `refresh_duplicates`).
    fn build_duplicates_page(&self) {
        let imp = self.imp();
        let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
        content.set_margin_top(12);
        content.set_margin_bottom(12);
        content.set_margin_start(12);
        content.set_margin_end(12);
        let scroller = gtk::ScrolledWindow::builder()
            .hexpand(true)
            .vexpand(true)
            .child(&content)
            .build();

        let mode = gtk::DropDown::from_strings(&[
            &gettextrs::gettext("Exact"),
            &gettextrs::gettext("Similar"),
        ]);
        mode.set_tooltip_text(Some(&gettextrs::gettext(
            "Exact: byte-identical · Similar: visually alike (perceptual hash)",
        )));
        mode.connect_selected_notify(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |dropdown| {
                window.imp().dedup_near.set(dropdown.selected() == 1);
                window.refresh_duplicates();
            }
        ));

        let header = adw::HeaderBar::new();
        header.pack_end(&mode);
        let title = adw::WindowTitle::new(&gettextrs::gettext("Duplicates"), "");
        header.set_title_widget(Some(&title));
        *imp.dedup_title.borrow_mut() = Some(title);
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&scroller));

        let page = adw::NavigationPage::builder()
            .title(gettextrs::gettext("Duplicates"))
            .tag("duplicates")
            .child(&toolbar)
            .build();
        *imp.duplicates_page.borrow_mut() = Some(page);
        *imp.duplicates_content.borrow_mut() = Some(content);
    }

    /// Run the dedup scan and rebuild the cluster cards.
    /// Cap on how many cluster cards we render — a loose "Similar" scan over a
    /// large library can produce thousands of clusters, and building a card (with
    /// thumbnails) for each will exhaust memory/FDs. Show the worst offenders.
    const DEDUP_MAX_CLUSTERS: usize = 200;

    fn refresh_duplicates(&self) {
        let imp = self.imp();
        let Some(content) = imp.duplicates_content.borrow().clone() else {
            return;
        };
        while let Some(child) = content.first_child() {
            content.remove(&child);
        }

        let near = imp.dedup_near.get();
        let under = imp
            .dedup_scope
            .borrow()
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned());
        if let Some(title) = imp.dedup_title.borrow().as_ref() {
            title.set_subtitle(&match imp.dedup_scope.borrow().as_ref() {
                Some(scope) => format!("in {}", scope_display(scope)),
                None => gettextrs::gettext("whole library"),
            });
        }

        // The scan is bounded work but not main-thread work — seconds on a big
        // library — so run it off the main thread behind a spinner
        // instead of freezing (and eventually crashing) the UI.
        let spinner = gtk::Spinner::new();
        spinner.set_size_request(32, 32);
        spinner.start();
        let status = adw::StatusPage::builder()
            .title(if near {
                gettextrs::gettext("Scanning for similar images…")
            } else {
                gettextrs::gettext("Scanning for duplicates…")
            })
            .child(&spinner)
            .vexpand(true)
            .build();
        content.append(&status);

        let generation = imp.dedup_generation.get().wrapping_add(1);
        imp.dedup_generation.set(generation);
        let db_path = crate::index::index_db_path();

        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                let clusters = gio::spawn_blocking(move || {
                    let Ok(db) = vitrine_engine::Db::open(db_path) else {
                        return Vec::new();
                    };
                    if near {
                        db.near_duplicates(8, under.as_deref())
                    } else {
                        db.exact_duplicates(under.as_deref())
                    }
                    .unwrap_or_default()
                })
                .await
                .unwrap_or_default();

                // Discard if the user changed mode or left while we scanned.
                if window.imp().dedup_generation.get() != generation {
                    return;
                }
                window.render_duplicates(&clusters, near);
            }
        ));
    }

    /// Render the scan results into the duplicates content box (capped).
    fn render_duplicates(&self, clusters: &[vitrine_engine::DuplicateCluster], near: bool) {
        let Some(content) = self.imp().duplicates_content.borrow().clone() else {
            return;
        };
        while let Some(child) = content.first_child() {
            content.remove(&child);
        }

        if clusters.is_empty() {
            content.append(
                &adw::StatusPage::builder()
                    .icon_name("edit-copy-symbolic")
                    .title(gettextrs::gettext("No Duplicates Found"))
                    .description(if near {
                        gettextrs::gettext("No visually-similar images in the index yet.")
                    } else {
                        gettextrs::gettext("No byte-identical images in the index yet.")
                    })
                    .vexpand(true)
                    .build(),
            );
            return;
        }

        if clusters.len() > Self::DEDUP_MAX_CLUSTERS {
            content.append(
                &gtk::Label::builder()
                    .label(format!(
                        "Showing the {} largest of {} duplicate groups.",
                        Self::DEDUP_MAX_CLUSTERS,
                        clusters.len()
                    ))
                    .halign(gtk::Align::Start)
                    .css_classes(["dim-label"])
                    .build(),
            );
        }
        for cluster in clusters.iter().take(Self::DEDUP_MAX_CLUSTERS) {
            content.append(&self.build_cluster_card(cluster));
        }
    }

    /// One card per duplicate cluster: reclaimable size, the images (keeper
    /// first), and a button to trash the extra copies.
    fn build_cluster_card(&self, cluster: &vitrine_engine::DuplicateCluster) -> gtk::Widget {
        let card = gtk::Box::new(gtk::Orientation::Vertical, 8);
        card.add_css_class("card");
        card.set_margin_bottom(4);

        let reclaimable: i64 = cluster.files.iter().skip(1).map(|f| f.size).sum();
        let heading = gtk::Label::builder()
            .label(format!(
                "{} copies · {} reclaimable",
                cluster.files.len(),
                glib::format_size(reclaimable.max(0) as u64)
            ))
            .halign(gtk::Align::Start)
            .css_classes(["heading"])
            .margin_start(10)
            .margin_top(10)
            .build();
        card.append(&heading);

        // Cap thumbnails per card: a near-dup group can chain into hundreds of
        // members, and each thumbnail spawns a decode. The trash button still
        // acts on the whole group; the strip just previews the first few.
        const DEDUP_MAX_THUMBS: usize = 12;
        let strip = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        strip.set_margin_start(10);
        strip.set_margin_end(10);
        for (i, file) in cluster.files.iter().take(DEDUP_MAX_THUMBS).enumerate() {
            let picture = gtk::Picture::builder()
                .content_fit(gtk::ContentFit::Cover)
                .width_request(96)
                .height_request(96)
                .tooltip_text(&file.path)
                .css_classes(if i == 0 {
                    vec!["card", "dedup-keeper"]
                } else {
                    vec!["card"]
                })
                .build();
            self.load_dedup_thumb(&picture, &file.path, file.mtime);
            strip.append(&picture);
        }
        if cluster.files.len() > DEDUP_MAX_THUMBS {
            strip.append(
                &gtk::Label::builder()
                    .label(format!("+{}", cluster.files.len() - DEDUP_MAX_THUMBS))
                    .css_classes(["dim-label", "title-2"])
                    .valign(gtk::Align::Center)
                    .build(),
            );
        }
        card.append(&strip);

        let others: Vec<String> = cluster
            .files
            .iter()
            .skip(1)
            .map(|f| f.path.clone())
            .collect();
        let trash = gtk::Button::builder()
            .label(match others.len() {
                1 => gettextrs::gettext("Trash the other copy (keep largest)"),
                n => format!("Trash the other {n} copies (keep largest)"),
            })
            .halign(gtk::Align::Start)
            .css_classes(["destructive-action"])
            .margin_start(10)
            .margin_bottom(10)
            .build();
        trash.connect_clicked(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| window.confirm_trash_duplicates(&others)
        ));
        card.append(&trash);
        card.upcast()
    }

    /// Load a thumbnail for a path into a `Picture` (dedup cards, size 128).
    fn load_dedup_thumb(&self, picture: &gtk::Picture, path: &str, mtime: i64) {
        let file = gio::File::for_path(path);
        let key = crate::thumbnails::ram_key(&file.uri(), mtime, 128);
        let cache = self.imp().thumb_cache.clone();
        if let Some(texture) = cache.borrow_mut().get(&key).cloned() {
            picture.set_paintable(Some(&texture));
            return;
        }
        let renderer = crate::thumbnails::renderer_source(picture);
        let weak = picture.downgrade();
        glib::spawn_future_local(async move {
            let _permit = crate::thumbnails::load_gate().acquire().await;
            if let Some(texture) = crate::thumbnails::load(file, mtime, 128, 0, renderer).await {
                cache.borrow_mut().put(
                    key,
                    texture.clone(),
                    crate::thumbnails::texture_cost(&texture),
                );
                if let Some(picture) = weak.upgrade() {
                    picture.set_paintable(Some(&texture));
                }
            }
        });
    }

    /// Trash the non-keeper copies of a cluster, drop them from the index, and
    /// refresh the page.
    /// Confirm before trashing duplicate copies.
    ///
    /// This was a single click with no confirmation and no undo prompt, on a list
    /// produced by heuristics — near-duplicate mode groups by perceptual hash, so
    /// "duplicate" there is a judgement, not a fact. The dialog names the count
    /// and lists the paths, because *which* copies are going is the part worth
    /// checking.
    fn confirm_trash_duplicates(&self, paths: &[String]) {
        if paths.is_empty() {
            return;
        }
        let body = {
            let mut lines: Vec<String> = paths.iter().take(10).cloned().collect();
            if paths.len() > 10 {
                lines.push(format!("… and {} more", paths.len() - 10));
            }
            lines.join("\n")
        };
        let dialog = adw::AlertDialog::new(
            Some(&match paths.len() {
                1 => gettextrs::gettext("Move 1 copy to Trash?"),
                n => format!("Move {n} copies to Trash?"),
            }),
            Some(&body),
        );
        dialog.add_responses(&[
            ("cancel", &gettextrs::gettext("Cancel")),
            ("trash", &gettextrs::gettext("Move to Trash")),
        ]);
        dialog.set_response_appearance("trash", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");

        let paths = paths.to_vec();
        dialog.connect_response(
            None,
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |_, response| {
                    if response == "trash" {
                        window.trash_duplicate_others(&paths);
                    }
                }
            ),
        );
        dialog.present(Some(self));
    }

    fn trash_duplicate_others(&self, paths: &[String]) {
        // Toast on the results and mark rows missing only for trashes that
        // really happened (V-22). A portal document path refuses to trash;
        // marking it missing anyway stamps the index with a false fact and
        // hides the pair from the list while both files still exist.
        let remaining = Rc::new(Cell::new(paths.len()));
        let moved = Rc::new(RefCell::new(Vec::<String>::new()));
        for path in paths {
            let path = path.clone();
            gio::File::for_path(&path).trash_async(
                glib::Priority::DEFAULT,
                gio::Cancellable::NONE,
                glib::clone!(
                    #[weak(rename_to = window)]
                    self,
                    #[strong]
                    remaining,
                    #[strong]
                    moved,
                    move |result| {
                        match result {
                            Ok(()) => moved.borrow_mut().push(path.clone()),
                            Err(err) => {
                                window.toast(&format!("Couldn’t move to trash: {}", err.message()))
                            }
                        }
                        remaining.set(remaining.get() - 1);
                        if remaining.get() != 0 {
                            return;
                        }
                        let moved = moved.borrow();
                        if moved.is_empty() {
                            return; // nothing changed; failures toasted above
                        }
                        if let Some(indexer) = window.imp().indexer.borrow().as_ref() {
                            indexer.annotator().mark_missing(&moved);
                        }
                        window.toast(&match moved.len() {
                            1 => "Moved 1 copy to Trash".to_string(),
                            n => format!("Moved {n} copies to Trash"),
                        });
                        // Give the writer a beat to mark them missing, then
                        // rebuild the list.
                        glib::timeout_add_seconds_local_once(
                            1,
                            glib::clone!(
                                #[weak(rename_to = window)]
                                window,
                                move || window.refresh_duplicates()
                            ),
                        );
                    }
                ),
            );
        }
    }

    // --- collections ---------------------------------------------------------

    /// Wire the sidebar collections list + "new catalog" button, and do an
    /// initial populate from the index.
    fn setup_collections(&self) {
        let imp = self.imp();

        imp.new_collection_button.connect_clicked(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| window.new_catalog_dialog()
        ));

        imp.collections_list.connect_row_activated(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_, row| {
                let idx = row.index();
                if let Some(&id) = window.imp().collection_ids.borrow().get(idx as usize) {
                    window.open_collection(id);
                }
            }
        ));

        self.refresh_collections();
    }

    /// Rebuild the sidebar collections list from the index.
    fn refresh_collections(&self) {
        let imp = self.imp();
        let list = &imp.collections_list;
        while let Some(row) = list.row_at_index(0) {
            list.remove(&row);
        }
        imp.collection_ids.borrow_mut().clear();

        self.ensure_read_db();
        let collections = {
            let db = imp.read_db.borrow();
            match db.as_ref() {
                Some(db) => db.list_collections().unwrap_or_default(),
                None => return,
            }
        };

        for collection in collections {
            let icon = match collection.kind {
                vitrine_engine::CollectionKind::Smart => "folder-saved-search-symbolic",
                vitrine_engine::CollectionKind::Catalog => "view-list-symbolic",
            };
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            row.set_margin_start(6);
            row.set_margin_end(6);
            row.set_margin_top(8);
            row.set_margin_bottom(8);
            row.append(&gtk::Image::from_icon_name(icon));
            let name = gtk::Label::builder()
                .label(&collection.name)
                .halign(gtk::Align::Start)
                .hexpand(true)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .build();
            row.append(&name);
            row.append(
                &gtk::Label::builder()
                    .label(collection.count.to_string())
                    .css_classes(["dim-label", "caption"])
                    .build(),
            );

            // Right-click → delete (+ add-selection for catalogs).
            let is_catalog = collection.kind == vitrine_engine::CollectionKind::Catalog;
            let id = collection.id;
            let menu = gtk::GestureClick::new();
            menu.set_button(gtk::gdk::BUTTON_SECONDARY);
            menu.connect_pressed(glib::clone!(
                #[weak(rename_to = window)]
                self,
                #[weak]
                row,
                move |gesture, _, x, y| {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                    window.show_collection_menu(id, is_catalog, row.upcast_ref(), x, y);
                }
            ));
            row.add_controller(menu);

            // Drag an image onto a catalog to add it — from the grid (which
            // carries a content hash) or from a file manager (which carries a
            // file list). Both are declared, or the external drop is refused on
            // type alone and the handler never runs.
            if is_catalog {
                let drop = gtk::DropTarget::new(glib::Type::INVALID, gtk::gdk::DragAction::COPY);
                drop.set_types(&[gtk::gdk::FileList::static_type(), String::static_type()]);
                drop.connect_drop(glib::clone!(
                    #[weak(rename_to = window)]
                    self,
                    #[upgrade_or]
                    false,
                    move |_, value, _, _| {
                        // External drop (Nautilus &c): resolve paths through the
                        // index, since a catalog holds content hashes, not paths.
                        if let Ok(list) = value.get::<gtk::gdk::FileList>() {
                            let files = list.files();
                            crate::debug::drop_event("catalog", "files", files.len());
                            window.add_dropped_files_to_catalog(id, files);
                            return true;
                        }

                        let Ok(hash) = value.get::<String>() else {
                            crate::debug::drop_event("catalog", "unhandled", 0);
                            return false;
                        };
                        // Text dragged in from anywhere else (a browser, an
                        // editor) also arrives as a String. Only a hash the
                        // index knows may key a member; anything else is
                        // refused, not stored as a phantom image.
                        if !hash.is_empty() && !window.is_indexed_hash(&hash) {
                            crate::debug::drop_event("catalog", "foreign-text", 0);
                            return false;
                        }
                        // Dragging one of a multi-selection adds the whole
                        // selection (file-manager behaviour); otherwise just it.
                        let selected = window.selected_hashes();
                        let hashes = if selected.contains(&hash) && selected.len() > 1 {
                            selected
                        } else if !hash.is_empty() {
                            vec![hash]
                        } else {
                            crate::debug::drop_event("catalog", "hash", 0);
                            return true;
                        };
                        crate::debug::drop_event("catalog", "hash", hashes.len());
                        let accepted = match window.imp().indexer.borrow().as_ref() {
                            Some(indexer) => indexer.annotator().add_to_catalog(id, &hashes),
                            None => false,
                        };
                        window.toast(&if !accepted {
                            "Couldn’t add — the index writer isn’t running".to_string()
                        } else {
                            match hashes.len() {
                                1 => "Added 1 image to catalog".to_string(),
                                n => format!("Added {n} images to catalog"),
                            }
                        });
                        true
                    }
                ));
                row.add_controller(drop);
            }

            list.append(&row);
            imp.collection_ids.borrow_mut().push(collection.id);
        }
    }

    /// Load a collection's files into the grid (spanning folders; not a folder
    /// browse, so the folder-scoped rating stamp is skipped — items are stamped
    /// inline from the index instead).
    fn open_collection(&self, id: i64) {
        let Some(items) = self.collection_items(id) else {
            return;
        };

        self.begin_navigation();
        // Record the collection as a location so Back returns to the folder you
        // were in (and to it, if you navigate on).
        self.set_location(Location::Collection(id));
        let imp = self.imp();
        *imp.current_folder.borrow_mut() = None; // multi-folder; no folder stamp
        imp.store.remove_all();
        imp.store.extend_from_slice(&items);
        imp.content_stack
            .set_visible_child_name(if items.is_empty() { "empty" } else { "grid" });
    }

    /// A collection's reachable members as grid items, stamped from the index
    /// (`None` when the index can't be read).
    fn collection_items(&self, id: i64) -> Option<Vec<ImageObject>> {
        self.ensure_read_db();
        let db = self.imp().read_db.borrow();
        let db = db.as_ref()?;
        let rows = vitrine_engine::drop_unreachable(vitrine_engine::prefer_durable_paths(
            db.collection_files(id).unwrap_or_default(),
        ));
        let ratings = ratings_for(db, &rows);
        Some(
            rows.iter()
                .map(|record| indexed_item(record, &ratings))
                .collect(),
        )
    }

    /// Add a catalog's new members to the open view of it, leaving everything
    /// already there — including the image the viewer is showing — in place.
    ///
    /// Used when the catalog on screen gains members while the viewer is up.
    /// A full `open_collection` would empty the store under the viewer (its
    /// model is the grid's), and popping the viewer to rebuild would throw the
    /// user out of the image they were looking at for having added others.
    /// `gained` only ever reports additions, so nothing on screen can have
    /// left the catalog; appending is the whole change.
    fn merge_collection_members(&self, id: i64) {
        let Some(items) = self.collection_items(id) else {
            return;
        };
        let imp = self.imp();
        let shown: HashSet<String> = (0..imp.store.n_items())
            .filter_map(|i| imp.store.item(i).and_downcast::<ImageObject>())
            .filter_map(|item| item.file().path())
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        let new: Vec<ImageObject> = items
            .into_iter()
            .filter(|item| {
                item.file()
                    .path()
                    .is_none_or(|path| !shown.contains(path.to_string_lossy().as_ref()))
            })
            .collect();
        if new.is_empty() {
            return;
        }
        imp.store.extend_from_slice(&new);
        imp.content_stack.set_visible_child_name("grid");
    }

    /// Show the right-click menu for a collection row: delete, and for catalogs
    /// "Add Selection".
    fn show_collection_menu(
        &self,
        id: i64,
        is_catalog: bool,
        anchor: &gtk::Widget,
        x: f64,
        y: f64,
    ) {
        let popover = gtk::Popover::new();
        popover.set_parent(anchor);
        popover.set_has_arrow(false);
        popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        popover.connect_closed(|popover| popover.unparent());

        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        if is_catalog {
            let add = gtk::Button::builder()
                .label(gettextrs::gettext("Add Selection"))
                .css_classes(["flat"])
                .build();
            add.connect_clicked(glib::clone!(
                #[weak(rename_to = window)]
                self,
                #[weak]
                popover,
                move |_| {
                    let hashes = window.selected_hashes();
                    if hashes.is_empty() {
                        window.toast(&window.no_hashes_message("add"));
                    } else {
                        let accepted = match window.imp().indexer.borrow().as_ref() {
                            Some(indexer) => indexer.annotator().add_to_catalog(id, &hashes),
                            None => false,
                        };
                        window.toast(&if accepted {
                            format!("Added {} to catalog", hashes.len())
                        } else {
                            "Couldn’t add — the index writer isn’t running".to_string()
                        });
                    }
                    popover.popdown();
                }
            ));
            content.append(&add);

            // The counterpart to Add: curation, not deletion. Without this the
            // only removal gesture in a collection was Delete, which trashed the
            // original file.
            let remove = gtk::Button::builder()
                .label(gettextrs::gettext("Remove Selection"))
                .css_classes(["flat"])
                .build();
            remove.connect_clicked(glib::clone!(
                #[weak(rename_to = window)]
                self,
                #[weak]
                popover,
                move |_| {
                    window.remove_selection_from_catalog(id);
                    popover.popdown();
                }
            ));
            content.append(&remove);
        }
        // Names the whole collection, not the selection — the old "Delete" label
        // read as "delete these images" in a view full of images.
        let delete = gtk::Button::builder()
            .label(gettextrs::gettext("Delete Collection"))
            .css_classes(["flat"])
            .build();
        delete.connect_clicked(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[weak]
            popover,
            move |_| {
                if let Some(indexer) = window.imp().indexer.borrow().as_ref() {
                    indexer.annotator().delete_collection(id);
                }
                popover.popdown();
            }
        ));
        content.append(&delete);
        popover.set_child(Some(&content));
        popover.popup();
    }

    /// Prompt for a name and create a catalog seeded with the current selection.
    fn new_catalog_dialog(&self) {
        let hashes = self.selected_hashes();
        let entry = gtk::Entry::builder()
            .placeholder_text(gettextrs::gettext("Catalog name"))
            .activates_default(true)
            .build();
        let dialog = adw::AlertDialog::new(Some(&gettextrs::gettext("New Catalog")), None);
        dialog.set_body(&match hashes.len() {
            0 => gettextrs::gettext("Create an empty catalog."),
            1 => gettextrs::gettext("Create a catalog with the selected image."),
            n => format!("Create a catalog with the {n} selected images."),
        });
        dialog.set_extra_child(Some(&entry));
        dialog.add_response("cancel", &gettextrs::gettext("Cancel"));
        dialog.add_response("create", &gettextrs::gettext("Create"));
        dialog.set_response_appearance("create", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("create"));
        dialog.set_close_response("cancel");
        dialog.connect_response(
            None,
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                #[weak]
                entry,
                move |_, response| {
                    if response != "create" {
                        return;
                    }
                    let name = entry.text().trim().to_string();
                    if name.is_empty() {
                        return;
                    }
                    if let Some(indexer) = window.imp().indexer.borrow().as_ref() {
                        indexer.annotator().create_catalog(&name, &hashes);
                    }
                    window.toast(&gettextrs::gettext("Catalog created"));
                }
            ),
        );
        dialog.present(Some(self));
    }

    /// Content hashes of the selected items that are indexed (have a hash).
    fn selected_hashes(&self) -> Vec<String> {
        let Some(model) = self.model() else {
            return Vec::new();
        };
        self.selected_positions()
            .into_iter()
            .filter_map(|pos| model.item(pos).and_downcast::<ImageObject>())
            .map(|item| item.content_hash())
            .filter(|h| !h.is_empty())
            .collect()
    }

    /// Whether a dropped string is a content hash Vitrine knows: shaped like one,
    /// and either keyed to at least one index row (an offline row counts —
    /// offline is not deleted) or carried by an item in the grid (a just-saved
    /// image holds its new hash before the rescan indexes it). If the index
    /// can't be asked, the shape alone decides.
    fn is_indexed_hash(&self, hash: &str) -> bool {
        if !vitrine_engine::is_content_hash(hash) {
            return false;
        }
        self.ensure_read_db();
        let indexed = match self.imp().read_db.borrow().as_ref() {
            Some(db) => match db.files_by_hash(hash) {
                Ok(rows) => !rows.is_empty(),
                Err(_) => return true,
            },
            None => return true,
        };
        let store = &self.imp().store;
        indexed
            || (0..store.n_items())
                .filter_map(|i| store.item(i).and_downcast::<ImageObject>())
                .any(|item| item.content_hash() == hash)
    }

    /// Stamp each item with its content hash + rating from the index, so cell
    /// overlays and rating writes need no per-cell database hit. Best-effort:
    /// items the index hasn't caught up on stay unstamped until the re-stamp on
    /// scan completion.
    fn stamp_annotations(&self, items: &[ImageObject]) {
        let Some(folder) = self.imp().current_folder.borrow().clone() else {
            return;
        };
        self.ensure_read_db();
        let db = self.imp().read_db.borrow();
        let Some(db) = db.as_ref() else { return };
        let map: std::collections::HashMap<String, vitrine_engine::FolderStamp> = db
            .ratings_under(&folder.to_string_lossy())
            .unwrap_or_default()
            .into_iter()
            .map(|row| (row.path.clone(), row))
            .collect();
        for item in items {
            if let Some(path) = item.file().path() {
                if let Some(row) = map.get(&path.to_string_lossy().into_owned()) {
                    // Skipped when the file changed since it was hashed (#11).
                    item.stamp_from_index(row);
                }
            }
        }
    }

    /// Re-stamp once background enrichment has drained.
    ///
    /// `date_taken` is written by enrichment, not by the identity scan, so a
    /// Date Taken sort set up beforehand was ordering on values that did not
    /// exist yet. Re-stamping fills them in and re-runs the sort; for any other
    /// sort field this is a cheap no-op refresh.
    fn restamp_after_enrichment(&self) {
        self.restamp_store();
        let imp = self.imp();
        if imp.sort_state.get().field == SortField::DateTaken {
            if let Some(sorter) = imp.sorter.borrow().as_ref() {
                sorter.changed(gtk::SorterChange::Different);
            }
        }
    }

    /// Re-stamp the items currently in the store (after indexing catches up).
    fn restamp_store(&self) {
        let items: Vec<ImageObject> = (0..self.imp().store.n_items())
            .filter_map(|i| self.imp().store.item(i).and_downcast::<ImageObject>())
            .collect();
        self.stamp_annotations(&items);
        self.refilter(); // freshly-stamped ratings may change a rating filter
    }

    /// Stamp only the items still waiting for a content hash — the progressive
    /// pass run while a scan is in flight.
    ///
    /// Deliberately not `restamp_store`. That one re-stamps every item and then
    /// calls `refilter()`, which invalidates the filter and makes the sort model
    /// re-sort the whole store; at a few tens of thousands of items that costs
    /// over two seconds, and running it every few seconds during a scan froze
    /// the UI for most of the scan. The DB query is not the expensive part
    /// (~30ms for 27k rows) — the model invalidation and the property
    /// notifications are.
    ///
    /// So: skip entirely when nothing is waiting, touch only the items that are,
    /// and leave filter and sort alone. `Finished` still does the full pass.
    fn stamp_pending_items(&self) {
        let imp = self.imp();
        let pending: Vec<ImageObject> = (0..imp.store.n_items())
            .filter_map(|i| imp.store.item(i).and_downcast::<ImageObject>())
            .filter(|item| item.content_hash().is_empty())
            .collect();
        if pending.is_empty() {
            return;
        }
        self.stamp_annotations(&pending);
    }

    fn ensure_read_db(&self) {
        let imp = self.imp();
        if imp.read_db.borrow().is_none() {
            match Db::open(crate::index::index_db_path()) {
                Ok(db) => *imp.read_db.borrow_mut() = Some(db),
                Err(e) => glib::g_warning!("vitrine", "window read db: {e}"),
            }
        }
    }

    /// Why a selection produced no content hashes.
    ///
    /// An item only carries a hash once the indexer has reached it, so during a
    /// scan the grid is full of images that cannot yet be annotated. Saying
    /// "select one or more indexed images" then is true but reads as *you picked
    /// the wrong thing*, when the honest answer is *not yet*.
    fn no_hashes_message(&self, verb: &str) -> String {
        if self.imp().scanning.get() {
            gettextrs::gettext("Still indexing this folder — it can be tagged once that finishes")
        } else {
            format!(
                "{} {}",
                gettextrs::gettext("Select one or more indexed images to"),
                verb
            )
        }
    }

    /// A drag started on an item that carries no content hash yet (V-05).
    ///
    /// The index often already has it — the progressive restamp is throttled to
    /// every few seconds, and an item bound before the scan reached it stays
    /// unstamped until then. So look the one path up (read-only; the writer
    /// stays the only writer) and stamp it: the drag then goes ahead. Only when
    /// the index really doesn't know the file is the drag refused, with a toast
    /// saying why instead of nothing at all.
    fn stamp_for_drag(&self, item: &ImageObject) -> bool {
        let record = item.file().path().and_then(|path| {
            self.ensure_read_db();
            let db = self.imp().read_db.borrow();
            db.as_ref()?
                .file_by_path(&path.to_string_lossy())
                .ok()
                .flatten()
        });
        match record {
            Some(r)
                if !r.missing
                    && !r.content_hash.is_empty()
                    && crate::thumbnails::row_matches_file(
                        r.size,
                        r.mtime,
                        item.size(),
                        item.mtime(),
                    ) =>
            {
                item.set_content_hash(&r.content_hash);
                true
            }
            _ => {
                let message = drag_refused_message(self.imp().scanning.get());
                let toast = adw::Toast::new(&message);
                if let Some(old) = self.imp().drag_toast.replace(Some(toast.clone())) {
                    old.dismiss();
                }
                self.imp().toast_overlay.add_toast(toast);
                false
            }
        }
    }

    /// Drop the whole selection (Escape, or a click on empty grid background).
    fn clear_selection(&self) {
        if let Some(selection) = self.imp().selection.borrow().as_ref() {
            selection.unselect_all();
        }
    }

    /// Resolve dropped files to indexed content hashes, then add them to catalog
    /// `id`.
    ///
    /// Matching on path alone is not enough. A folder opened through the
    /// file-chooser portal is indexed under an opaque `/run/user/…/doc/…` path,
    /// while a file manager hands over the same file's *real* path — so the two
    /// strings differ for identical bytes and a path lookup misses. Paths that
    /// miss therefore fall back to hashing the file, which is what the index is
    /// keyed on in the first place.
    ///
    /// Hashing is I/O over whole files, so the whole resolution runs off the main
    /// thread and the catalog write follows when it lands.
    fn add_dropped_files_to_catalog(&self, id: i64, files: Vec<gio::File>) {
        let paths: Vec<std::path::PathBuf> = files.iter().filter_map(|file| file.path()).collect();
        if paths.is_empty() {
            return;
        }

        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                let resolved = gio::spawn_blocking(move || {
                    // Own connection: this runs off the main thread, so it cannot
                    // borrow the window's read handle.
                    let db = match Db::open(crate::index::index_db_path()) {
                        Ok(db) => db,
                        // Never swallow this: "could not open the index" and
                        // "these files are not indexed" both end in an empty
                        // result, and only one of them is the user's fault.
                        Err(e) => return Err(format!("index open: {e}")),
                    };
                    // Expand a dropped folder one level — dropping a folder out of
                    // a file manager is the same gesture as dropping its contents.
                    let mut candidates = Vec::new();
                    for path in paths {
                        if path.is_dir() {
                            if let Ok(entries) = std::fs::read_dir(&path) {
                                candidates.extend(
                                    entries.flatten().map(|e| e.path()).filter(|p| p.is_file()),
                                );
                            }
                        } else {
                            candidates.push(path);
                        }
                    }

                    // Why each unresolved file failed, so an empty result can say
                    // which of several very different causes it was.
                    let seen = candidates.len();
                    let (mut by_path, mut by_hash, mut unhashable, mut unknown) = (0, 0, 0, 0);
                    let mut hashes: Vec<String> = Vec::new();
                    for path in candidates {
                        let name = path.to_string_lossy();
                        let hash = match db.file_by_path(&name) {
                            Ok(Some(record)) if !record.content_hash.is_empty() => {
                                by_path += 1;
                                Some(record.content_hash)
                            }
                            // Path unknown: hash the bytes and see whether the
                            // index already holds this content under another path.
                            _ => match vitrine_engine::blake3_file(&path) {
                                Err(_) => {
                                    unhashable += 1;
                                    None
                                }
                                Ok(hash) => {
                                    let known = db
                                        .files_by_hash(&hash)
                                        .map(|files| files.iter().any(|f| !f.missing))
                                        .unwrap_or(false);
                                    if known {
                                        by_hash += 1;
                                        Some(hash)
                                    } else {
                                        unknown += 1;
                                        None
                                    }
                                }
                            },
                        };
                        if let Some(hash) = hash {
                            if !hashes.contains(&hash) {
                                hashes.push(hash);
                            }
                        }
                    }
                    Ok((hashes, seen, by_path, by_hash, unhashable, unknown))
                })
                .await;

                // spawn_blocking itself can fail (panic in the closure).
                let outcome = match resolved {
                    Ok(outcome) => outcome,
                    Err(_) => Err("resolver thread panicked".to_string()),
                };
                let (hashes, seen, by_path, by_hash, unhashable, unknown) = match outcome {
                    Ok(v) => v,
                    Err(reason) => {
                        glib::g_warning!("vitrine", "catalog drop: {reason}");
                        crate::debug::drop_event("catalog", "files-error", 0);
                        window.toast("Couldn’t add — the index could not be opened");
                        return;
                    }
                };
                crate::debug::drop_resolution(hashes.len(), by_path, by_hash, unhashable, unknown);
                if hashes.is_empty() {
                    window.toast(if unhashable > 0 {
                        "Nothing added — those files could not be read"
                    } else {
                        "Nothing added — drop images from a folder Vitrine has indexed"
                    });
                    return;
                }
                let accepted = match window.imp().indexer.borrow().as_ref() {
                    Some(indexer) => indexer.annotator().add_to_catalog(id, &hashes),
                    None => false,
                };
                window.toast(&if !accepted {
                    "Couldn’t add — the index writer isn’t running".to_string()
                } else {
                    let n = hashes.len();
                    match seen.saturating_sub(n) {
                        0 => format!("Added {n} to catalog"),
                        skipped => format!("Added {n} to catalog ({skipped} not indexed)"),
                    }
                });
            }
        ));
    }

    /// The id of the catalog currently being browsed, if any.
    ///
    /// Only catalogs qualify: a smart collection's membership is derived from its
    /// query, so there is nothing to remove an item *from*.
    fn current_catalog_id(&self) -> Option<i64> {
        let Some(Location::Collection(id)) = self.imp().current_location.borrow().clone() else {
            return None;
        };
        self.ensure_read_db();
        let db = self.imp().read_db.borrow();
        let kind = db.as_ref()?.collection_kind(id).ok()??;
        (kind == vitrine_engine::CollectionKind::Catalog).then_some(id)
    }

    /// What Delete does depends on where you are.
    ///
    /// In a catalog, Delete removes the selection *from that catalog* — a
    /// collection is curation, not storage, so Delete there must never touch the
    /// file. Anywhere else it means the usual move-to-Trash.
    fn delete_or_remove_selection(&self) {
        match self.current_catalog_id() {
            Some(id) => self.remove_selection_from_catalog(id),
            None => self.trash_selected(),
        }
    }

    /// Drop the selection from catalog `id`, leaving the files alone.
    fn remove_selection_from_catalog(&self, id: i64) {
        let model = self.model();
        let items: Vec<ImageObject> = self
            .selected_positions()
            .into_iter()
            .filter_map(|pos| model.as_ref()?.item(pos).and_downcast::<ImageObject>())
            .filter(|item| !item.content_hash().is_empty())
            .collect();
        if items.is_empty() {
            self.toast(&self.no_hashes_message("remove"));
            return;
        }
        let hashes: Vec<String> = items.iter().map(|item| item.content_hash()).collect();

        let accepted = match self.imp().indexer.borrow().as_ref() {
            Some(indexer) => indexer.annotator().remove_from_catalog(id, &hashes),
            None => false,
        };
        if !accepted {
            self.toast("Couldn’t remove — the index writer isn’t running");
            return;
        }

        let total = items.len();
        for item in &items {
            self.remove_item(item);
        }
        self.toast(&match total {
            1 => "Removed 1 image from the collection".to_string(),
            n => format!("Removed {n} images from the collection"),
        });
    }

    /// Delete: move the selected images to the trash (reversible — never unlink),
    /// dropping each from the grid as it is trashed.
    fn trash_selected(&self) {
        let model = self.model();
        let items: Vec<ImageObject> = self
            .selected_positions()
            .into_iter()
            .filter_map(|pos| model.as_ref()?.item(pos).and_downcast::<ImageObject>())
            .collect();
        if items.is_empty() {
            return;
        }
        // Toast on the results, not the attempt (V-22). Trash can refuse — a
        // portal document path never reaches the real file — so count the async
        // outcomes and report only what actually moved.
        let remaining = Rc::new(Cell::new(items.len()));
        let moved = Rc::new(Cell::new(0usize));
        for item in items {
            let file = item.file();
            file.trash_async(
                glib::Priority::DEFAULT,
                gio::Cancellable::NONE,
                glib::clone!(
                    #[weak(rename_to = window)]
                    self,
                    #[strong]
                    item,
                    #[strong]
                    remaining,
                    #[strong]
                    moved,
                    move |result| {
                        match result {
                            Ok(()) => {
                                moved.set(moved.get() + 1);
                                window.remove_item(&item);
                            }
                            Err(err) => {
                                window.toast(&format!("Couldn’t move to trash: {}", err.message()))
                            }
                        }
                        remaining.set(remaining.get() - 1);
                        if remaining.get() == 0 {
                            match moved.get() {
                                0 => {} // every failure toasted its own error
                                1 => window.toast("Moved 1 image to Trash"),
                                n => window.toast(&format!("Moved {n} images to Trash")),
                            }
                        }
                    }
                ),
            );
        }
    }

    fn remove_item(&self, item: &ImageObject) {
        let imp = self.imp();
        if let Some(pos) = imp.store.find(item) {
            imp.store.remove(pos);
        }
        if imp.store.n_items() == 0 {
            imp.content_stack.set_visible_child_name("empty");
        }
    }

    fn toast(&self, message: &str) {
        self.imp().toast_overlay.add_toast(adw::Toast::new(message));
    }

    /// Push the viewer page showing the image at `position`.
    fn open_viewer(&self, position: u32) {
        let imp = self.imp();
        let viewer = imp
            .viewer
            .borrow_mut()
            .get_or_insert_with(VitrineViewer::new)
            .clone();
        if let Some(indexer) = imp.indexer.borrow().as_ref() {
            viewer.set_annotator(indexer.annotator());
        }
        let Some(model) = self.model() else { return };
        viewer.open(model.upcast(), position, imp.thumb_cache.clone());
        if self.nav_stack_contains("viewer") {
            imp.nav_view.pop_to_tag("viewer");
        } else {
            imp.nav_view.push(&viewer);
        }
    }

    /// Whether a tagged page is on the navigation stack *right now*.
    ///
    /// `find_page()` also resolves pages the view is merely holding a reference
    /// to, so branching on it can send `pop_to_tag()` after a page has already
    /// been popped — which is where the recurring
    /// `Page 'Viewer' is not in the navigation stack` CRITICAL came from. The
    /// stack model is the only thing `pop_to_tag()` actually looks at.
    fn nav_stack_contains(&self, tag: &str) -> bool {
        let stack = self.imp().nav_view.navigation_stack();
        (0..stack.n_items())
            .filter_map(|i| stack.item(i))
            .filter_map(|page| page.downcast::<adw::NavigationPage>().ok())
            .any(|page| page.tag().is_some_and(|t| t == tag))
    }

    fn setup_actions(&self) {
        let imp = self.imp();

        imp.places_list.connect_row_activated(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_, _| window.open_folder_dialog()
        ));

        // Two independent stateful actions — field and direction — exactly like
        // Nautilus (pick what to sort by, then flip the order). Both restore
        // from settings so the choice is remembered across sessions.
        let saved = crate::settings::Settings::load();
        // Scripts load before the saved sort is resolved, so a persisted
        // `script:<name>` can find its provider instead of silently reverting.
        self.setup_scripts();
        let state = SortState {
            field: self.sort_field_from_id(&saved.sort_field()),
            descending: saved.sort_descending(),
        };
        self.imp().sort_state.set(state);
        if let SortField::Script(i) = state.field {
            self.recompute_script_keys(i);
        }

        let field = gio::SimpleAction::new_stateful(
            "sort-field",
            Some(glib::VariantTy::STRING),
            &self.sort_field_id(state.field).to_variant(),
        );
        field.connect_activate(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |action, param| {
                if let Some(id) = param.and_then(|v| v.str()) {
                    action.set_state(&id.to_variant());
                    let field = window.sort_field_from_id(id);
                    window.set_sort_field(field);
                }
            }
        ));
        self.add_action(&field);

        let direction = gio::SimpleAction::new_stateful(
            "sort-direction",
            Some(glib::VariantTy::STRING),
            &direction_id(state.descending).to_variant(),
        );
        direction.connect_activate(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |action, param| {
                if let Some(id) = param.and_then(|v| v.str()) {
                    action.set_state(&id.to_variant());
                    window.set_sort_descending(id == "descending");
                }
            }
        ));
        self.add_action(&direction);

        let preferences = gio::SimpleAction::new("preferences", None);
        preferences.connect_activate(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_, _| crate::preferences::present(&window)
        ));
        self.add_action(&preferences);

        let find_duplicates = gio::SimpleAction::new("find-duplicates", None);
        find_duplicates.connect_activate(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_, _| window.show_duplicates()
        ));
        self.add_action(&find_duplicates);

        // Rotate/flip every selected image (the grid's right-click menu).
        let orient = gio::SimpleAction::new("orient-selection", Some(glib::VariantTy::STRING));
        orient.connect_activate(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_, param| {
                let op = match param.and_then(|p| p.str()) {
                    Some("cw") => vitrine_engine::OrientOp::RotateCw,
                    Some("ccw") => vitrine_engine::OrientOp::RotateCcw,
                    Some("h") => vitrine_engine::OrientOp::FlipH,
                    Some("v") => vitrine_engine::OrientOp::FlipV,
                    _ => return,
                };
                let _ = window.orient_selection(op);
            }
        ));
        self.add_action(&orient);

        // Colour tools: the action exists only with the ImageMagick add-on, so
        // its menu item (hidden-when action-missing), the right-click entry and
        // the shortcut all vanish without it.
        if crate::helpers::get().magick.is_some() {
            let process = gio::SimpleAction::new("process", None);
            process.set_enabled(false);
            process.connect_activate(glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |_, _| window.show_process()
            ));
            self.add_action(&process);
            self.update_process_action();

            let viewed = gio::SimpleAction::new("process-viewed", None);
            viewed.connect_activate(glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |_, _| window.show_process_for_viewed()
            ));
            self.add_action(&viewed);
        }

        // Browse a folder by path — the viewer's Folder row activates this to
        // jump from an image to its containing folder in the grid.
        let browse_folder = gio::SimpleAction::new("browse-folder", Some(glib::VariantTy::STRING));
        browse_folder.connect_activate(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_, param| {
                if let Some(path) = param.and_then(|p| p.str()) {
                    window.load_folder(gio::File::for_path(path));
                }
            }
        ));
        self.add_action(&browse_folder);

        let write_xmp = gio::SimpleAction::new("write-xmp", None);
        write_xmp.connect_activate(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_, _| window.write_xmp_sidecars()
        ));
        self.add_action(&write_xmp);
    }

    /// Write XMP sidecar files (`photo.jpg.xmp`) for the current selection — or
    /// the whole visible grid if nothing is selected — so other photo tools can
    /// read Vitrine's ratings, comments, and tags. Non-destructive: originals
    /// are never touched, and neither is a sidecar another program wrote
    /// (darktable keeps its edit history under the same name, V-51).
    fn write_xmp_sidecars(&self) {
        use vitrine_engine::{write_sidecar, SidecarOutcome};

        // The images to export: the selection, or everything if none is selected.
        let items: Vec<(String, PathBuf)> = {
            let selected = self.selected_positions();
            let positions: Vec<u32> = if selected.is_empty() {
                self.model()
                    .map(|m| (0..m.n_items()).collect())
                    .unwrap_or_default()
            } else {
                selected
            };
            let Some(model) = self.model() else {
                return;
            };
            positions
                .into_iter()
                .filter_map(|pos| model.item(pos).and_downcast::<ImageObject>())
                .filter_map(|item| {
                    let hash = item.content_hash();
                    let path = item.file().path()?;
                    (!hash.is_empty()).then_some((hash, path))
                })
                .collect()
        };

        if items.is_empty() {
            self.toast("Nothing to export");
            return;
        }

        // A short-lived read connection; the index may not have spawned yet.
        let Ok(db) = Db::open(crate::index::index_db_path()) else {
            self.toast("Could not open the catalog");
            return;
        };

        let mut written = 0usize;
        let mut kept = 0usize;
        let mut failed = 0usize;
        for (hash, path) in &items {
            let Ok(meta) = db.xmp_for_hash(hash) else {
                failed += 1;
                continue;
            };
            if meta.is_empty() {
                continue;
            }
            match write_sidecar(path, &meta) {
                Ok(SidecarOutcome::Written) => written += 1,
                Ok(SidecarOutcome::KeptForeign) => kept += 1,
                Err(e) => {
                    failed += 1;
                    glib::g_warning!("vitrine", "XMP sidecar for {}: {e}", path.display());
                }
            }
        }

        self.toast(&sidecar_summary(written, kept, failed));
    }

    /// Enqueue a library root for background indexing (used by Preferences).
    pub fn index_root(&self, path: PathBuf) {
        if let Some(indexer) = self.imp().indexer.borrow().as_ref() {
            indexer.request_background(path);
        }
    }

    /// Where user scripts live: the app's own data dir, so no sandbox
    /// permission is involved (PLAN §16.1 decision 4 — scripts are data).
    fn scripts_dir() -> PathBuf {
        glib::user_data_dir().join("vitrine").join("scripts")
    }

    /// Create the Lua host and load whatever is in the scripts directory.
    ///
    /// Every failure here is non-fatal: no scripts, an unreadable directory, a
    /// broken script, even a VM that refuses to start all degrade to "the
    /// script sorts are not in the menu", never to an error dialog.
    fn setup_scripts(&self) {
        let host = match crate::script::ScriptHost::new() {
            Ok(h) => Arc::new(h),
            Err(e) => {
                // Worth a line in the log, but not worth interrupting someone
                // who never asked for scripting.
                eprintln!("VDBG-SCRIPT host unavailable: {e}");
                return;
            }
        };
        // The built-in recipes first, so a user's script can sit beside or
        // replace one of them.
        let mut errors = host.load_starter();
        errors.extend(host.load_dir(&Self::scripts_dir()));
        *self.imp().script_host.borrow_mut() = Some(host);

        self.report_script_load_errors(errors);
        self.rebuild_script_sort_menu();

        // E1's last acceptance criterion: editing a script re-sorts without a
        // restart. Set up once, here; the monitor lives on `imp`.
        self.watch_scripts_dir();
    }

    /// §16.6: a script error surfaces as a toast naming the script, never a
    /// crash. Capped so a directory of broken scripts cannot bury the user in
    /// toasts. Shared by the initial load and every hot reload.
    fn report_script_load_errors(&self, errors: Vec<crate::script::ScriptError>) {
        for e in errors.iter().take(3) {
            self.toast(&format!("Script “{}” failed: {}", e.script, e.message));
        }
        if errors.len() > 3 {
            self.toast(&format!("{} more scripts failed to load", errors.len() - 3));
        }
    }

    /// Watch the scripts directory so an edit re-sorts without a restart
    /// (§16.6). Called once from `setup_scripts`; the monitor is stored on
    /// `imp` to stay alive for the window's lifetime.
    fn watch_scripts_dir(&self) {
        let dir = Self::scripts_dir();
        // Create it if absent: it gives the monitor something to watch and,
        // incidentally, shows the user where scripts go. No portal is needed —
        // this is our own data dir (§16.1 decision 4).
        let _ = std::fs::create_dir_all(&dir);

        let monitor = match gio::File::for_path(&dir)
            .monitor_directory(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE)
        {
            Ok(m) => m,
            Err(e) => {
                eprintln!("VDBG-SCRIPT scripts dir not watchable: {e}");
                return;
            }
        };

        monitor.connect_changed(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_, _, _, event| {
                use gio::FileMonitorEvent as Ev;
                // React once a change has settled, or a file has appeared or
                // vanished; ignore in-progress writes and attribute touches so
                // one save becomes one reload.
                if !matches!(
                    event,
                    Ev::ChangesDoneHint
                        | Ev::Created
                        | Ev::Deleted
                        | Ev::Renamed
                        | Ev::MovedIn
                        | Ev::MovedOut
                ) {
                    return;
                }
                // Coalesce the editor's burst: bump the generation and let only
                // the last event's delayed reload survive the guard below.
                let generation = window.imp().scripts_reload_gen.get().wrapping_add(1);
                window.imp().scripts_reload_gen.set(generation);
                glib::timeout_add_local_once(
                    std::time::Duration::from_millis(250),
                    glib::clone!(
                        #[weak]
                        window,
                        move || {
                            if window.imp().scripts_reload_gen.get() == generation {
                                window.reload_scripts();
                            }
                        }
                    ),
                );
            }
        ));

        *self.imp().scripts_monitor.borrow_mut() = Some(monitor);
    }

    /// Rebuild the script tier from disk after the scripts directory changed.
    ///
    /// A *fresh* host is built rather than reloading into the old one, so a
    /// deleted script's sort order actually disappears — `load_dir` only
    /// replaces same-named registrations and cannot know a file is gone.
    fn reload_scripts(&self) {
        let imp = self.imp();

        // The active script sort is remembered by *name*, resolved against the
        // old host before it is swapped out: a reload may renumber providers,
        // and the file backing the current sort may even be the one that went.
        let active_name = match imp.sort_state.get().field {
            SortField::Script(i) => self.script_provider_name(i),
            _ => None,
        };

        let host = match crate::script::ScriptHost::new() {
            Ok(h) => Arc::new(h),
            Err(e) => {
                eprintln!("VDBG-SCRIPT host unavailable on reload: {e}");
                return;
            }
        };
        let mut errors = host.load_starter();
        errors.extend(host.load_dir(&Self::scripts_dir()));
        *imp.script_host.borrow_mut() = Some(host.clone());
        self.report_script_load_errors(errors);
        // An open Process view takes the new recipes at once.
        if let Some(view) = imp.process_view.borrow().as_ref() {
            view.set_host(host);
        }
        self.rebuild_script_sort_menu();

        if crate::debug::enabled() {
            let n = imp
                .script_host
                .borrow()
                .as_ref()
                .map_or(0, |h| h.providers().len());
            eprintln!("VDBG-SCRIPT reloaded: {n} provider(s)");
        }

        // The memo held keys computed by the *old* key functions — the very
        // thing a reload changes. Drop it so a stale key is never compared
        // against a freshly computed one.
        imp.script_keys.borrow_mut().clear();
        imp.script_keys_for.set(None);

        let Some(name) = active_name else {
            // A built-in sort is active; the menu refresh is all that is due.
            return;
        };
        match self.script_index_by_name(&name) {
            // Re-resolve by name (the index may have moved) and re-sort. This
            // recomputes even when the index is unchanged — the point is that
            // the key function itself may now compute differently.
            Some(idx) => self.set_sort_field(SortField::Script(idx)),
            // The active sort's script is gone — fall back rather than leaving
            // the grid pinned to a provider that no longer exists.
            None => {
                self.toast(&format!("Sort “{name}” is gone — sorted by name"));
                self.set_sort_field(SortField::Name);
            }
        }
    }

    /// Append a section of script-provided sort orders to the Sort By menu,
    /// replacing any previously appended one. No providers, no section.
    fn rebuild_script_sort_menu(&self) {
        let imp = self.imp();
        let Some(model) = imp.sort_button.menu_model() else {
            return;
        };
        let Ok(menu) = model.downcast::<gio::Menu>() else {
            return;
        };

        // The blueprint contributes two sections (fields, direction); ours is
        // any third one, removed before re-adding so a hot reload does not
        // stack duplicates.
        const BUILTIN_SECTIONS: i32 = 2;
        while menu.n_items() > BUILTIN_SECTIONS {
            menu.remove(menu.n_items() - 1);
        }

        let Some(host) = imp.script_host.borrow().clone() else {
            return;
        };
        let providers = host.providers();
        if providers.is_empty() {
            return;
        }
        let section = gio::Menu::new();
        for p in providers.iter() {
            let item = gio::MenuItem::new(Some(&p.name), None);
            item.set_action_and_target_value(
                Some("win.sort-field"),
                Some(&format!("{SCRIPT_SORT_PREFIX}{}", p.name).to_variant()),
            );
            section.append_item(&item);
        }
        menu.append_section(Some(&gettextrs::gettext("From Scripts")), &section);
    }

    /// The provider index registered under `name`, if any.
    fn script_index_by_name(&self, name: &str) -> Option<u32> {
        let host = self.imp().script_host.borrow().clone()?;
        let providers = host.providers();
        providers
            .iter()
            .position(|p| p.name == name)
            .map(|i| i as u32)
    }

    /// The provider name at `index`, if it still exists.
    fn script_provider_name(&self, index: u32) -> Option<String> {
        let host = self.imp().script_host.borrow().clone()?;
        let providers = host.providers();
        providers.get(index as usize).map(|p| p.name.clone())
    }

    /// The settings/menu id for a field. Script sorts persist by *name*, so a
    /// reload that reorders registrations does not silently change the sort.
    fn sort_field_id(&self, field: SortField) -> String {
        match field {
            SortField::Script(i) => self
                .script_provider_name(i)
                .map(|n| format!("{SCRIPT_SORT_PREFIX}{n}"))
                .unwrap_or_else(|| SortField::Name.builtin_id().to_string()),
            other => other.builtin_id().to_string(),
        }
    }

    /// Resolve a persisted or menu id back to a field. A `script:` id whose
    /// provider is gone (script deleted or renamed between sessions) falls
    /// back to Name rather than leaving the grid in an unsortable state.
    fn sort_field_from_id(&self, id: &str) -> SortField {
        match id.strip_prefix(SCRIPT_SORT_PREFIX) {
            Some(name) => self
                .script_index_by_name(name)
                .map(SortField::Script)
                .unwrap_or(SortField::Name),
            None => SortField::from_builtin_id(id),
        }
    }

    /// Compute this script sort's keys for every item currently in the store,
    /// off the main loop (§16.2), then re-sort.
    ///
    /// The whole pass is one worker hop: facts are cheap GObject reads done on
    /// the main thread, the Lua calls happen on the worker, and only plain
    /// data crosses back. The comparator never enters Lua.
    fn recompute_script_keys(&self, index: u32) {
        let imp = self.imp();
        let Some(host) = imp.script_host.borrow().clone() else {
            return;
        };

        let mut facts = Vec::with_capacity(imp.store.n_items() as usize);
        for i in 0..imp.store.n_items() {
            let Some(obj) = imp.store.item(i).and_downcast::<ImageObject>() else {
                continue;
            };
            facts.push((
                script_memo_key(&obj),
                crate::script::ItemFacts {
                    name: obj.display_name(),
                    path: obj
                        .file()
                        .path()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    size: obj.size(),
                    mtime: obj.mtime(),
                    content_type: obj.content_type(),
                    content_hash: obj.content_hash(),
                    rating: obj.rating(),
                    orientation: obj.orientation(),
                    date_taken: obj.date_taken(),
                },
            ));
        }

        let (tx, rx) = async_channel::bounded(1);
        gio::spawn_blocking(move || {
            let mut keys = HashMap::with_capacity(facts.len());
            let mut failure = None;
            for (memo, f) in facts {
                match host.sort_key(index as usize, &f) {
                    Ok(k) => {
                        keys.insert(memo, k);
                    }
                    Err(e) => {
                        // One bad item is one bad script: stop rather than run
                        // the same failing call thousands more times.
                        failure = Some(e);
                        break;
                    }
                }
            }
            let _ = tx.send_blocking((keys, failure));
        });

        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                let Ok((keys, failure)) = rx.recv().await else {
                    return;
                };
                let imp = window.imp();
                if let Some(e) = failure {
                    window.toast(&format!("Sort script “{}” failed: {}", e.script, e.message));
                    // Leave the grid in a state the user can reason about.
                    imp.script_keys.borrow_mut().clear();
                    imp.script_keys_for.set(None);
                    window.set_sort_field(SortField::Name);
                    return;
                }
                *imp.script_keys.borrow_mut() = keys;
                imp.script_keys_for.set(Some(index));
                window.apply_sort_state(imp.sort_state.get());
            }
        ));
    }

    /// Change the sort field (and persist it), re-sorting the grid live.
    fn set_sort_field(&self, field: SortField) {
        let mut state = self.imp().sort_state.get();
        state.field = field;
        self.apply_sort_state(state);
        crate::settings::Settings::load().set_sort_field(&self.sort_field_id(field));
        if let SortField::Script(i) = field {
            self.recompute_script_keys(i);
        }
    }

    /// Flip ascending/descending (and persist it), re-sorting the grid live.
    fn set_sort_descending(&self, descending: bool) {
        let mut state = self.imp().sort_state.get();
        state.descending = descending;
        self.apply_sort_state(state);
        crate::settings::Settings::load().set_sort_descending(descending);
    }

    /// Store the new sort state and tell the sorter to re-run — GTK reorders the
    /// model in place, so the grid keeps its selection and scroll position.
    fn apply_sort_state(&self, state: SortState) {
        let imp = self.imp();
        imp.sort_state.set(state);
        if let Some(sorter) = imp.sorter.borrow().as_ref() {
            sorter.changed(gtk::SorterChange::Different);
        }
    }

    /// Spawn the background indexer and start draining its progress into the
    /// banner on the main context. The index lives in the app's private data
    /// dir (per-app under Flatpak), so it never touches the browsed folders.
    fn setup_indexer(&self) {
        let indexer = Indexer::spawn(crate::index::index_db_path());
        let progress = indexer.progress.clone();
        // Drain any files left un-enriched by a previous session, then re-stamp:
        // date_taken only exists after enrichment, so a Date Taken sort started
        // before this finishes is sorting on absent data.
        indexer.start_enrichment(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move || window.restamp_after_enrichment()
        ));
        // Index the persistent library roots in the background at launch, so the
        // index covers them even before (or without) browsing. Background
        // priority: a folder the user opens must never wait behind these (V-04).
        for root in crate::settings::Settings::load().roots() {
            indexer.request_background(root);
        }
        *self.imp().indexer.borrow_mut() = Some(indexer);

        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                while let Ok(msg) = progress.recv().await {
                    window.on_index_progress(msg);
                }
            }
        ));
    }

    /// Reflect indexer progress in the banner (a transient status line; browsing
    /// is unaffected either way).
    fn on_index_progress(&self, msg: IndexProgress) {
        let banner = &self.imp().index_banner;
        match msg {
            IndexProgress::Started { total, .. } => {
                self.imp().scans.started();
                self.imp().scanning.set(true);
                if total > 0 {
                    banner.set_title(&gettextrs::gettext("Indexing library…"));
                    banner.set_revealed(true);
                }
            }
            IndexProgress::Advanced { done, total } => {
                banner.set_title(&format!(
                    "{} ({done} / {total})",
                    gettextrs::gettext("Indexing library…")
                ));
                // Stamp what has landed so far instead of waiting for the whole
                // scan. A folder of a few thousand images on external storage
                // takes minutes to hash, and until an item has its content hash
                // it cannot be tagged or rated — so the grid would sit there
                // looking ready while every annotation silently did nothing.
                // Throttled, because each pass re-queries the folder subtree.
                let imp = self.imp();
                let due = imp
                    .last_restamp
                    .get()
                    .is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(3));
                if due {
                    imp.last_restamp.set(Some(std::time::Instant::now()));
                    self.stamp_pending_items();
                }
            }
            IndexProgress::Finished { folder, .. } => {
                let imp = self.imp();
                // One scan ending is not indexing ending: the launch roots run
                // one after another and a user folder nests inside a root scan.
                // Every `Finished` used to drop the banner and the flag (#8).
                if imp.scans.finished() {
                    imp.scanning.set(false);
                    imp.last_restamp.set(None);
                    banner.set_revealed(false);
                }
                // Identity rows exist now → stamp the grid's items with their
                // content hash + rating (star overlays appear; keyboard rating
                // can key writes). Only when this scan covers the folder on
                // screen: the full pass re-sorts the whole store, and three
                // roots used to buy three of them (plus enrichment's) for a
                // grid none of them touched. Then backfill dimensions/EXIF/pHash.
                let covers =
                    crate::navigation::scan_covers(&folder, imp.current_folder.borrow().as_deref());
                if covers {
                    self.restamp_store();
                }
                if let Some(indexer) = self.imp().indexer.borrow().as_ref() {
                    indexer.start_enrichment(glib::clone!(
                        #[weak(rename_to = window)]
                        self,
                        move || window.restamp_after_enrichment()
                    ));
                }
            }
            IndexProgress::CollectionsChanged { gained } => {
                self.refresh_collections();
                // A collection view is a snapshot taken when it was opened, so a
                // catalog that just gained members has to be rebuilt while it is
                // on screen — otherwise a drop lands in the index but not in the
                // grid, and only shows up after leaving and returning.
                // With the viewer up, add the new members in place instead:
                // see `merge_collection_members`.
                if let (Some(gained), Some(Location::Collection(open))) =
                    (gained, self.imp().current_location.borrow().clone())
                {
                    if gained == open {
                        if self.nav_stack_contains("viewer") {
                            self.merge_collection_members(open);
                        } else {
                            self.open_collection(open);
                        }
                    }
                }
            }
        }
    }

    /// Enqueue a just-opened folder for indexing, if it has a local path — at
    /// user priority, so it preempts any running root rescan (V-04). Portal
    /// document paths are indexed as-is; content-hash keying keeps tags stable
    /// even as those opaque paths churn across sessions.
    fn index_folder(&self, folder: &gio::File) {
        if let Some(path) = folder.path() {
            if let Some(indexer) = self.imp().indexer.borrow().as_ref() {
                indexer.request(path);
            }
        }
    }

    fn open_folder_dialog(&self) {
        let dialog = gtk::FileDialog::builder()
            .title(gettextrs::gettext("Open Folder"))
            .modal(true)
            .build();

        dialog.select_folder(
            Some(self),
            gio::Cancellable::NONE,
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |result| match result {
                    Ok(folder) => window.load_folder(folder),
                    Err(err) => {
                        if !err.matches(gtk::DialogError::Dismissed) {
                            eprintln!("open folder: {err}");
                        }
                    }
                }
            ),
        );
    }

    /// Open a location from the file manager / command line: a folder is loaded
    /// directly; a file loads its parent folder.
    pub fn open_location(&self, file: gio::File) {
        let folder =
            match file.query_file_type(gio::FileQueryInfoFlags::NONE, gio::Cancellable::NONE) {
                gio::FileType::Directory => file,
                _ => match file.parent() {
                    Some(parent) => parent,
                    None => return,
                },
            };
        self.load_folder(folder);
    }

    /// Enumerate `folder`'s image children asynchronously and populate the grid.
    fn load_folder(&self, folder: gio::File) {
        let generation = self.begin_navigation();

        let new_path = folder.path();
        // Record the move (for Back) and remember the folder (for the rating
        // stamp scope).
        if let Some(path) = &new_path {
            self.set_location(Location::Folder(path.clone()));
        }
        *self.imp().current_folder.borrow_mut() = new_path;
        // Kick off background indexing in parallel — the grid never waits on it.
        self.index_folder(&folder);
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                match collect_images(&folder).await {
                    Ok(items) => window.populate(generation, items),
                    Err(err) => eprintln!("enumerate {}: {err}", folder.uri()),
                }
            }
        ));
    }

    /// Show a finished folder enumeration — unless the user has navigated on
    /// since it started (#12). Two enumerations can be in flight at once (a
    /// slow USB folder, then a fast bookmark), and without this the *last to
    /// finish* won: the grid showed the USB folder while the location, Back and
    /// the delete scope all said bookmark.
    fn populate(&self, generation: u64, items: Vec<ImageObject>) {
        let imp = self.imp();
        if !imp.load_generation.is_current(generation) {
            return;
        }
        // Stamp hash + rating before the items are shown, so cells paint their
        // star overlay on first bind (a re-stamp follows once indexing catches up).
        self.stamp_annotations(&items);
        // A new folder invalidates any queued/debounced loads from the old one.
        imp.pending.borrow_mut().clear();
        imp.load_queue.borrow_mut().clear();
        imp.store.remove_all();
        imp.store.extend_from_slice(&items);
        imp.content_stack
            .set_visible_child_name(if items.is_empty() { "empty" } else { "grid" });
        // The grid's SortListModel orders items live per the active sort — no
        // manual reordering needed here.
        // Dev aid: VITRINE_OPEN=<index> auto-opens the viewer (for screenshots).
        if let Some(idx) = std::env::var("VITRINE_OPEN")
            .ok()
            .and_then(|s| s.parse().ok())
        {
            if idx < self.imp().store.n_items() {
                self.open_viewer(idx);
                // Dev aid: VITRINE_FLIPTEST=<count>[:<interval_ms>] mashes Right
                // through the viewer to reproduce V-24 (flipping faster than a
                // large image decodes). Default 60 flips at 120ms.
                if let Some(spec) = std::env::var_os("VITRINE_FLIPTEST") {
                    let spec = spec.to_string_lossy();
                    let mut parts = spec.split(':');
                    let count: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(60);
                    let interval: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(120);
                    if let Some(viewer) = self.imp().viewer.borrow().as_ref() {
                        viewer.flip_test(count, interval);
                    }
                }
            }
        }
        self.maybe_screenshot();
        self.maybe_scrolltest();
        self.maybe_loadtest();
        self.maybe_sorttest();
        self.maybe_tagtest();
        self.maybe_filtertest();
        // Dev aid: VITRINE_PREFS opens Preferences.
        if std::env::var_os("VITRINE_PREFS").is_some() {
            glib::timeout_add_seconds_local_once(
                1,
                glib::clone!(
                    #[weak(rename_to = window)]
                    self,
                    move || crate::preferences::present(&window)
                ),
            );
        }
        // Dev aid: VITRINE_PROCESS=<n> selects the first n images and opens the
        // Process view; VITRINE_PROCESS=menu (two selected) or menu1 (one) opens
        // the right-click menu instead.
        if let Ok(what) = std::env::var("VITRINE_PROCESS") {
            glib::timeout_add_seconds_local_once(
                1,
                glib::clone!(
                    #[weak(rename_to = window)]
                    self,
                    move || window.process_dev_aid(&what)
                ),
            );
        }
        if std::env::var_os("VITRINE_DUPES").is_some() {
            glib::timeout_add_seconds_local_once(
                1,
                glib::clone!(
                    #[weak(rename_to = window)]
                    self,
                    move || window.show_duplicates()
                ),
            );
        }
    }

    /// Dev aid: if `VITRINE_FILTER=<n>` is set, reveal the filter bar and apply a
    /// minimum-rating filter of `n` — for verifying grid filtering.
    fn maybe_filtertest(&self) {
        let Some(spec) = std::env::var_os("VITRINE_FILTER") else {
            return;
        };
        let min: u32 = spec.to_string_lossy().parse().unwrap_or(0);
        glib::timeout_add_seconds_local_once(
            1,
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                move || {
                    let imp = window.imp();
                    imp.filter_button.set_active(true);
                    imp.rating_filter.set_selected(min);
                    let shown = window.model().map_or(0, |m| m.n_items());
                    eprintln!("VITRINE_FILTER min={min} → {shown} visible");
                }
            ),
        );
    }

    /// Dev aid: if `VITRINE_TAG=<name>` is set, select all, apply that tag to the
    /// selection, and reveal the tag popover — for verifying tagging end-to-end.
    fn maybe_tagtest(&self) {
        let Some(name) = std::env::var_os("VITRINE_TAG") else {
            return;
        };
        let name = name.to_string_lossy().into_owned();
        glib::timeout_add_seconds_local_once(
            1,
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                move || {
                    if let Some(sel) = window.imp().selection.borrow().as_ref() {
                        sel.select_all();
                    }
                    let hashes = window.selected_hashes();
                    if let Some(indexer) = window.imp().indexer.borrow().as_ref() {
                        indexer.annotator().tag(&name, &hashes, true);
                    }
                    eprintln!("VITRINE_TAG applied '{name}' to {} images", hashes.len());
                    window.imp().tag_button.popup();
                }
            ),
        );
    }

    /// Dev aid: if `VITRINE_PREFS` is set, open Preferences after a beat (for
    /// screenshots of the settings dialog).
    fn maybe_prefs(&self) {
        if std::env::var_os("VITRINE_PREFS").is_none() {
            return;
        }
        glib::timeout_add_seconds_local_once(
            1,
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                move || crate::preferences::present(&window)
            ),
        );
    }

    /// Dev aid: if `VITRINE_SORT=<field>[:desc]` is set, apply that sort, print
    /// the resulting top order, and quit — for verifying grid sorting end-to-end.
    fn maybe_sorttest(&self) {
        let Some(spec) = std::env::var_os("VITRINE_SORT") else {
            return;
        };
        let spec = spec.to_string_lossy().into_owned();
        let (field, descending) = match spec.split_once(':') {
            Some((f, dir)) => (f.to_string(), dir == "desc"),
            None => (spec.clone(), false),
        };
        glib::timeout_add_seconds_local_once(
            1,
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                move || {
                    let field = window.sort_field_from_id(&field);
                    window.set_sort_field(field);
                    window.set_sort_descending(descending);
                    let top: Vec<String> = window
                        .model()
                        .map(|m| {
                            (0..m.n_items().min(6))
                                .filter_map(|i| m.item(i).and_downcast::<ImageObject>())
                                .map(|o| o.display_name().to_string())
                                .collect()
                        })
                        .unwrap_or_default();
                    eprintln!("VITRINE_SORT[{spec}] top: {}", top.join(", "));
                    if let Some(app) = window.application() {
                        app.quit();
                    }
                }
            ),
        );
    }

    /// Dev aid: if `VITRINE_CYCLE=/a:/b:/c` is set, open each folder in turn every
    /// ~2.5s, looping — to reproduce leaks from repeated folder switching.
    fn maybe_cycle(&self) {
        let Some(spec) = std::env::var_os("VITRINE_CYCLE") else {
            return;
        };
        let dirs: Vec<String> = spec
            .to_string_lossy()
            .split(':')
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect();
        if dirs.is_empty() {
            return;
        }
        let idx = std::rc::Rc::new(std::cell::Cell::new(0usize));
        glib::timeout_add_seconds_local(
            2,
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                #[upgrade_or]
                glib::ControlFlow::Break,
                move || {
                    let i = idx.get();
                    idx.set(i + 1);
                    let dir = &dirs[i % dirs.len()];
                    window.open_location(gio::File::for_path(dir));
                    glib::ControlFlow::Continue
                }
            ),
        );
    }

    /// Dev aid: if `VITRINE_LOADTEST` is set, sit still while thumbnails load and
    /// report the worst main-loop stall (a 16ms heartbeat measures its own
    /// lateness) — this is what "sluggish while populating" feels like.
    fn maybe_loadtest(&self) {
        if std::env::var_os("VITRINE_LOADTEST").is_none() {
            return;
        }
        use std::time::Instant;
        let last = std::rc::Rc::new(std::cell::Cell::new(Instant::now()));
        let max_ms = std::rc::Rc::new(std::cell::Cell::new(0u128));
        let start = Instant::now();
        glib::timeout_add_local(
            std::time::Duration::from_millis(16),
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                #[upgrade_or]
                glib::ControlFlow::Break,
                move || {
                    let now = Instant::now();
                    let gap = now.saturating_duration_since(last.get()).as_millis();
                    if gap > max_ms.get() {
                        max_ms.set(gap);
                    }
                    last.set(now);
                    if start.elapsed().as_secs() >= 10 {
                        eprintln!("LOADTEST max main-loop stall = {} ms", max_ms.get());
                        if let Some(app) = window.application() {
                            app.quit();
                        }
                        glib::ControlFlow::Break
                    } else {
                        glib::ControlFlow::Continue
                    }
                }
            ),
        );
    }

    /// VITRINE_SOAK=<dir1:dir2:...>: a scripted UI journey for soak-testing (pair
    /// with VITRINE_DEBUG / VITRINE_NOCACHE). Per dir: open, scroll the grid, open
    /// the viewer, toggle Properties (2s each way), scroll the filmstrip, back out.
    /// Two laps, then a back-button pass, then quit. `SOAK` phase markers interleave
    /// with the `VDBG` stats so they can be correlated.
    fn maybe_soak(&self) {
        let Some(spec) = std::env::var_os("VITRINE_SOAK") else {
            return;
        };
        let dirs: Vec<PathBuf> = spec
            .to_string_lossy()
            .split(':')
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .collect();
        if dirs.is_empty() {
            return;
        }
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = win)]
            self,
            async move {
                use std::time::Duration;
                // Let the window map before we start driving it.
                glib::timeout_future(Duration::from_millis(1500)).await;
                for lap in 0..2 {
                    eprintln!("SOAK ===== lap {lap} =====");
                    for dir in &dirs {
                        eprintln!("SOAK open-dir {}", dir.display());
                        win.open_location(gio::File::for_path(dir));
                        glib::timeout_future(Duration::from_millis(1000)).await;

                        eprintln!("SOAK scroll-grid");
                        win.soak_scroll_grid().await;

                        let n = win.model().map_or(0, |m| m.n_items());
                        if n == 0 {
                            continue;
                        }
                        eprintln!("SOAK open-viewer");
                        win.open_viewer(n / 2);
                        glib::timeout_future(Duration::from_millis(700)).await;

                        let viewer = win.imp().viewer.borrow().as_ref().cloned();
                        if let Some(v) = viewer {
                            eprintln!("SOAK properties-on");
                            v.set_properties_shown(true);
                            glib::timeout_future(Duration::from_secs(2)).await;
                            eprintln!("SOAK properties-off");
                            v.set_properties_shown(false);
                            glib::timeout_future(Duration::from_millis(500)).await;
                        }

                        eprintln!("SOAK scroll-filmstrip");
                        win.soak_scroll_filmstrip().await;

                        eprintln!("SOAK back-to-grid");
                        win.imp().nav_view.pop();
                        glib::timeout_future(Duration::from_millis(600)).await;
                    }
                }
                eprintln!("SOAK ===== back-button pass =====");
                for _ in 0..dirs.len().saturating_sub(1) {
                    win.go_back();
                    glib::timeout_future(Duration::from_millis(700)).await;
                }
                eprintln!("SOAK done");
                if let Some(app) = win.application() {
                    app.quit();
                }
            }
        ));
    }

    /// VITRINE_OPENFOLDER=<dirA>:<dirB>: reproduce "open a folder while in the
    /// viewer". Open A → viewer → Properties → open B *while the viewer is up* →
    /// check we returned to the grid on B (not stranded stale) → re-enter the
    /// viewer on B and scroll the filmstrip (loads should register). Logs OFTEST
    /// markers (pair with VITRINE_DEBUG to watch decode activity).
    fn maybe_openfolder_test(&self) {
        let Some(spec) = std::env::var_os("VITRINE_OPENFOLDER") else {
            return;
        };
        let dirs: Vec<PathBuf> = spec
            .to_string_lossy()
            .split(':')
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .collect();
        if dirs.len() < 2 {
            return;
        }
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = win)]
            self,
            async move {
                use std::time::Duration;
                glib::timeout_future(Duration::from_millis(1500)).await;
                eprintln!("OFTEST open dir A: {}", dirs[0].display());
                win.open_location(gio::File::for_path(&dirs[0]));
                glib::timeout_future(Duration::from_secs(2)).await;
                let na = win.model().map_or(0, |m| m.n_items());
                eprintln!("OFTEST dir A items={na}");
                eprintln!("OFTEST open viewer + properties");
                win.open_viewer(0);
                glib::timeout_future(Duration::from_millis(1000)).await;
                if let Some(v) = win.imp().viewer.borrow().as_ref().cloned() {
                    v.set_properties_shown(true);
                }
                glib::timeout_future(Duration::from_millis(1500)).await;
                eprintln!(
                    "OFTEST *** open dir B WHILE IN VIEWER: {}",
                    dirs[1].display()
                );
                win.open_location(gio::File::for_path(&dirs[1]));
                glib::timeout_future(Duration::from_secs(2)).await;
                let page = win
                    .imp()
                    .nav_view
                    .visible_page()
                    .and_then(|p| p.tag())
                    .map(|t| t.to_string())
                    .unwrap_or_default();
                let nb = win.model().map_or(0, |m| m.n_items());
                eprintln!("OFTEST after open-B: visible_page={page:?} grid_items={nb} (want browser + B's count)");
                eprintln!("OFTEST re-enter viewer on B + scroll filmstrip (loads should register)");
                win.open_viewer(nb / 2);
                glib::timeout_future(Duration::from_millis(800)).await;
                win.soak_scroll_filmstrip().await;
                glib::timeout_future(Duration::from_millis(1500)).await;
                eprintln!("OFTEST done");
                if let Some(app) = win.application() {
                    app.quit();
                }
            }
        ));
    }

    /// Fling the grid top→bottom in steps (VITRINE_SOAK).
    async fn soak_scroll_grid(&self) {
        use std::time::Duration;
        let adj = self.imp().grid_scroller.vadjustment();
        let span = (adj.upper() - adj.page_size() - adj.lower()).max(0.0);
        for i in 0..=24 {
            adj.set_value(adj.lower() + span * (i as f64 / 24.0));
            glib::timeout_future(Duration::from_millis(60)).await;
        }
    }

    /// Scroll the current viewer's filmstrip end-to-end (VITRINE_SOAK).
    async fn soak_scroll_filmstrip(&self) {
        use std::time::Duration;
        let viewer = self.imp().viewer.borrow().as_ref().cloned();
        let Some(viewer) = viewer else {
            return;
        };
        for i in 0..=15 {
            viewer.soak_scroll_filmstrip_to(i as f64 / 15.0);
            glib::timeout_future(Duration::from_millis(70)).await;
        }
    }

    /// Dev aid: if `VITRINE_SCROLLTEST` is set, fast-scroll the grid top→bottom
    /// (churning thousands of cells) then quit — for verifying bounded memory.
    fn maybe_scrolltest(&self) {
        if std::env::var_os("VITRINE_SCROLLTEST").is_none() {
            return;
        }
        let step = std::rc::Rc::new(std::cell::Cell::new(0u32));
        let scroller = self.imp().grid_scroller.clone();
        glib::timeout_add_local(
            std::time::Duration::from_millis(15),
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                #[upgrade_or]
                glib::ControlFlow::Break,
                move || {
                    let adj = scroller.vadjustment();
                    let s = step.get();
                    step.set(s + 1);
                    let span = (adj.upper() - adj.page_size() - adj.lower()).max(0.0);
                    let frac = (s as f64 / 600.0).min(1.0);
                    adj.set_value(adj.lower() + frac * span);
                    if s >= 600 {
                        if let Some(app) = window.application() {
                            app.quit();
                        }
                        glib::ControlFlow::Break
                    } else {
                        glib::ControlFlow::Continue
                    }
                }
            ),
        );
    }

    fn process_dev_aid(&self, what: &str) {
        let (Some(selection), Some(view)) = (
            self.imp().selection.borrow().clone(),
            self.imp().grid_view.borrow().clone(),
        ) else {
            return;
        };
        if what == "viewer" || what == "editcard" {
            // The viewer's way in: open the first image, show the edit card,
            // and (for "viewer") press its Adjust Colours… row.
            self.open_viewer(0);
            let what = what.to_string();
            glib::timeout_add_seconds_local_once(
                1,
                glib::clone!(
                    #[weak(rename_to = window)]
                    self,
                    move || {
                        if let Some(viewer) = window.imp().viewer.borrow().as_ref() {
                            viewer.show_edit_card_for_dev();
                        }
                        if what == "viewer" {
                            gtk::prelude::ActionGroupExt::activate_action(
                                &window,
                                "process-viewed",
                                None,
                            );
                        }
                    }
                ),
            );
            return;
        }
        if let Some(rest) = what.strip_prefix("orient") {
            // VITRINE_PROCESS=orient: rotate the first two images right through
            // the menu's action; orient-undo then undoes the batch as its
            // toast's Undo button would.
            selection.select_range(0, 2, true);
            let batch = self.orient_selection(vitrine_engine::OrientOp::RotateCw);
            eprintln!("VDBG-ORIENT rotated={}", batch.len());
            if rest == "-undo" {
                glib::timeout_add_seconds_local_once(
                    1,
                    glib::clone!(
                        #[weak(rename_to = window)]
                        self,
                        move || {
                            window.undo_orientations(&batch);
                            eprintln!("VDBG-ORIENT undone");
                        }
                    ),
                );
            }
            return;
        }
        if what == "menu" || what == "menu1" {
            // "menu": the second image, with the first two selected (a click
            // inside the selection must keep both; the rotate row is offered).
            // "menu1": one image, which gets no rotate row.
            let on = if what == "menu" {
                selection.select_range(0, 2, true);
                1
            } else {
                selection.select_item(0, true);
                0
            };
            let item = selection.item(on).and_downcast::<ImageObject>();
            let shown =
                item.is_some_and(|item| self.show_image_menu(&item, view.upcast_ref(), 60.0, 60.0));
            eprintln!("VDBG-PROCESS menu shown={shown}");
            return;
        }
        let n = what
            .parse::<u32>()
            .unwrap_or(u32::MAX)
            .min(selection.n_items());
        if n > 0 {
            selection.select_range(0, n, true);
        }
        let enabled = self.lookup_action("process").map(|a| a.is_enabled());
        eprintln!("VDBG-PROCESS action={enabled:?} selected={n}");
        gtk::prelude::ActionGroupExt::activate_action(self, "process", None);
    }

    /// Dev aid: if `VITRINE_SHOT=/path.png` is set, snapshot the window (after a
    /// beat, so thumbnails decode) and quit. Renders through GTK's own GSK
    /// renderer, so it needs no external screenshot tool or compositor.
    fn maybe_screenshot(&self) {
        let Some(path) = std::env::var_os("VITRINE_SHOT") else {
            return;
        };
        // VITRINE_SHOT_DELAY=<seconds> for runs that need longer than the beat.
        let delay = std::env::var("VITRINE_SHOT_DELAY")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(3);
        glib::timeout_add_seconds_local_once(
            delay,
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                move || {
                    if let Some(texture) = window.snapshot_to_texture() {
                        if let Err(e) = texture.save_to_png(&path) {
                            eprintln!("screenshot: {e}");
                        }
                    }
                    if let Some(app) = window.application() {
                        app.quit();
                    }
                }
            ),
        );
    }

    fn snapshot_to_texture(&self) -> Option<gtk::gdk::Texture> {
        let renderer = self.native()?.renderer()?;
        let paintable = gtk::WidgetPaintable::new(Some(self));
        let (w, h) = (self.width() as f64, self.height() as f64);
        let snapshot = gtk::Snapshot::new();
        paintable.snapshot(snapshot.upcast_ref::<gtk::gdk::Snapshot>(), w, h);
        let node = snapshot.to_node()?;
        Some(renderer.render_texture(node, None))
    }
}

/// The menu-action target string for a direction.
/// A folder path as the user thinks of it: home-relative with `~`, and portal
/// document paths stripped to the part after the opaque doc id — the sandbox
/// prefix means nothing to anyone. Used by the dedup header and the viewer's
/// Folder row.
pub(crate) fn scope_display(path: &std::path::Path) -> String {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix("/run/user/") {
        let mut parts = rest.splitn(4, '/');
        if let (Some(_uid), Some("doc"), Some(_id), Some(tail)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        {
            return tail.to_string();
        }
    }
    if let Some(home) = glib::home_dir().to_str() {
        if let Some(rest) = s.strip_prefix(home) {
            return format!("~{rest}");
        }
    }
    s.into_owned()
}

/// The star ratings of `rows`, fetched in one query rather than one per row.
/// A failed lookup reads as unrated, as the per-row lookup it replaces did.
fn ratings_for(db: &Db, rows: &[vitrine_engine::FileRecord]) -> HashMap<String, i64> {
    let hashes: Vec<String> = rows.iter().map(|r| r.content_hash.clone()).collect();
    db.ratings_for_hashes(&hashes).unwrap_or_default()
}

/// A grid item for an indexed row in a view that spans folders (a tag, a
/// collection). The folder-scoped annotation stamp doesn't apply there, so the
/// hash and rating are stamped inline from the index.
fn indexed_item(
    record: &vitrine_engine::FileRecord,
    ratings: &HashMap<String, i64>,
) -> ImageObject {
    let file = gio::File::for_path(&record.path);
    let name = std::path::Path::new(&record.path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| record.path.clone());
    let content_type = record.format.clone().unwrap_or_default();
    let item = ImageObject::new(file, &name, record.mtime, record.size, &content_type);
    item.set_content_hash(&record.content_hash);
    let rating = ratings.get(&record.content_hash).copied().unwrap_or(0);
    item.set_rating(rating as i32);
    item
}

fn direction_id(descending: bool) -> &'static str {
    if descending {
        "descending"
    } else {
        "ascending"
    }
}

/// Why a grid drag was refused: the item isn't in the index. During a scan
/// that is almost always "not *yet*", so say so rather than implying the
/// image can never be dragged.
fn drag_refused_message(scanning: bool) -> String {
    if scanning {
        gettextrs::gettext("Still indexing — try again in a moment")
    } else {
        gettextrs::gettext("This image isn't indexed, so it can't be dragged to a catalog")
    }
}

/// The memo key identifying one item's script sort key.
///
/// Path, not content hash — see the `script_keys` field comment: a hash
/// identifies bytes, and a key function reading `item.name` must distinguish
/// two identically-encoded files with different names.
fn script_memo_key(o: &ImageObject) -> String {
    o.file()
        .path()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| o.display_name())
}

/// Order by a precomputed script key, falling back to the name tiebreak.
///
/// Items with no key yet — a folder that gained files after the precompute —
/// sort *after* everything keyed, deterministically, rather than clumping at
/// the top. That mirrors the Date Taken treatment of un-enriched files: a
/// partially-computed sort degrades into "keyed ones first, rest after"
/// instead of looking randomly ordered.
fn compare_by_script_key(
    a: &ImageObject,
    b: &ImageObject,
    state: SortState,
    keys: &HashMap<String, crate::script::SortKey>,
) -> gtk::Ordering {
    use std::cmp::Ordering;
    let by_name = || {
        a.display_name()
            .to_lowercase()
            .cmp(&b.display_name().to_lowercase())
    };
    let ka = keys.get(&script_memo_key(a));
    let kb = keys.get(&script_memo_key(b));
    let primary = match (ka, kb) {
        (Some(x), Some(y)) => x.cmp_key(y),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    };
    let ord = primary.then_with(by_name);
    let ord = if state.descending { ord.reverse() } else { ord };
    match ord {
        Ordering::Less => gtk::Ordering::Smaller,
        Ordering::Equal => gtk::Ordering::Equal,
        Ordering::Greater => gtk::Ordering::Larger,
    }
}

/// Compare two items for the grid sorter: the chosen field, then a case-folded
/// name tiebreak for a stable order, all reversed together when descending.
/// Order by precomputed fuzzy score — best (highest) first, name tiebreak. An
/// unscored item sorts last (the filter removes non-matches, so this only guards
/// a race where the store changed under an active query).
fn compare_by_fuzzy_score(
    a: &ImageObject,
    b: &ImageObject,
    scores: &HashMap<String, i64>,
) -> gtk::Ordering {
    use std::cmp::Ordering;
    let sa = scores.get(&script_memo_key(a)).copied().unwrap_or(i64::MIN);
    let sb = scores.get(&script_memo_key(b)).copied().unwrap_or(i64::MIN);
    let ord = sb.cmp(&sa).then_with(|| {
        a.display_name()
            .to_lowercase()
            .cmp(&b.display_name().to_lowercase())
    });
    match ord {
        Ordering::Less => gtk::Ordering::Smaller,
        Ordering::Equal => gtk::Ordering::Equal,
        Ordering::Greater => gtk::Ordering::Larger,
    }
}

fn compare_images(a: &ImageObject, b: &ImageObject, state: SortState) -> gtk::Ordering {
    use std::cmp::Ordering;
    let by_name = || {
        a.display_name()
            .to_lowercase()
            .cmp(&b.display_name().to_lowercase())
    };
    let primary = match state.field {
        SortField::Name => Ordering::Equal,
        SortField::Size => a.size().cmp(&b.size()),
        SortField::Modified => a.mtime().cmp(&b.mtime()),
        SortField::Type => a
            .content_type()
            .to_lowercase()
            .cmp(&b.content_type().to_lowercase()),
        // Highest first on the *ascending* setting: "sort by rating" means the
        // best work at the top, which is the opposite of ascending by number.
        SortField::Rating => b.rating().cmp(&a.rating()),
        // Newest first on "ascending", like Rating — and un-enriched files sort
        // last rather than clumping at the top as a block of equal nulls, so a
        // partially-enriched library degrades into "dated ones first, rest
        // after" instead of looking randomly ordered.
        SortField::DateTaken => match (a.date_taken(), b.date_taken()) {
            (Some(x), Some(y)) => y.cmp(&x),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        },
        // Reached only when a script sort is active but its keys are not ready
        // (or belong to another provider) — the sorter routes to
        // `compare_by_script_key` otherwise. Ordering by name meanwhile is a
        // calm, explicable placeholder rather than an arbitrary one.
        SortField::Script(_) => Ordering::Equal,
    };
    let ord = primary.then_with(by_name);
    let ord = if state.descending { ord.reverse() } else { ord };
    match ord {
        Ordering::Less => gtk::Ordering::Smaller,
        Ordering::Equal => gtk::Ordering::Equal,
        Ordering::Greater => gtk::Ordering::Larger,
    }
}

/// The sub-directories of `dir` as a `ListModel` of `gio::File` for the folder
/// tree, or `None` if it has none (so the tree shows no expander). Hidden dirs
/// are skipped; enumerated synchronously (only on user expand).
fn dir_children(dir: &gio::File) -> Option<gio::ListModel> {
    let enumerator = dir
        .enumerate_children(
            "standard::name,standard::type",
            gio::FileQueryInfoFlags::NONE,
            gio::Cancellable::NONE,
        )
        .ok()?;
    let mut dirs: Vec<gio::File> = Vec::new();
    while let Ok(Some(info)) = enumerator.next_file(gio::Cancellable::NONE) {
        if info.file_type() == gio::FileType::Directory
            && !info.name().to_string_lossy().starts_with('.')
        {
            dirs.push(enumerator.child(&info));
        }
    }
    if dirs.is_empty() {
        return None;
    }
    dirs.sort_by_key(|f| {
        f.basename()
            .map(|p| p.to_string_lossy().to_lowercase())
            .unwrap_or_default()
    });
    let store = gio::ListStore::new::<gio::File>();
    store.extend_from_slice(&dirs);
    Some(store.upcast())
}

/// Async-enumerate `folder`, returning its browsable images sorted by name.
async fn collect_images(folder: &gio::File) -> Result<Vec<ImageObject>, glib::Error> {
    let enumerator = folder
        .enumerate_children_future(
            ENUMERATE_ATTRS,
            gio::FileQueryInfoFlags::NONE,
            glib::Priority::DEFAULT,
        )
        .await?;

    let mut items: Vec<ImageObject> = Vec::new();
    loop {
        let infos = enumerator
            .next_files_future(64, glib::Priority::DEFAULT)
            .await?;
        if infos.is_empty() {
            break;
        }
        for info in infos {
            if info.file_type() != gio::FileType::Regular {
                continue;
            }
            let Some(content_type) = info.content_type() else {
                continue;
            };
            if !crate::decode::is_supported_image(&content_type) {
                continue;
            }
            let child = enumerator.child(&info);
            let display = info.display_name();
            let mtime = info.attribute_uint64("time::modified") as i64;
            let size = info.size();
            items.push(ImageObject::new(
                child,
                &display,
                mtime,
                size,
                &content_type,
            ));
        }
    }

    items.sort_by(|a, b| {
        a.display_name()
            .to_lowercase()
            .cmp(&b.display_name().to_lowercase())
    });
    Ok(items)
}

/// The toast after "Write Metadata Sidecars": what was written, what was left
/// alone because another program owns it, and what failed.
fn sidecar_summary(written: usize, kept: usize, failed: usize) -> String {
    let mut parts = Vec::new();
    match written {
        0 => {}
        1 => parts.push("Wrote 1 XMP sidecar".to_string()),
        n => parts.push(format!("Wrote {n} XMP sidecars")),
    }
    match kept {
        0 => {}
        1 => parts.push("left 1 from another app untouched".to_string()),
        n => parts.push(format!("left {n} from other apps untouched")),
    }
    if failed > 0 {
        parts.push(format!("{failed} failed"));
    }
    if parts.is_empty() {
        return "No ratings, comments, or tags to export".to_string();
    }
    let mut text = parts.join(" · ");
    if let Some(first) = text.get_mut(0..1) {
        first.make_ascii_uppercase();
    }
    text
}

/// One rotate/flip batch from the grid: (item, orientation before, after).
type OrientBatch = Vec<(ImageObject, i32, i32)>;

/// Every `VitrineGridCell` under `widget` (the grid's realised cells).
fn collect_cells(widget: &gtk::Widget, out: &mut Vec<VitrineGridCell>) {
    let mut child = widget.first_child();
    while let Some(w) = child {
        match w.clone().downcast::<VitrineGridCell>() {
            Ok(cell) => out.push(cell),
            Err(w) => collect_cells(&w, out),
        }
        child = w.next_sibling();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// V-05: a refused drag is never silent, and during a scan it says "not yet"
    /// rather than "never".
    #[test]
    fn drag_refused_message_is_scan_aware() {
        let scanning = drag_refused_message(true);
        let idle = drag_refused_message(false);
        assert!(scanning.contains("Still indexing"), "{scanning}");
        assert!(idle.contains("isn't indexed"), "{idle}");
        assert_ne!(scanning, idle);
    }

    /// A remembered pixel size snaps to the nearest step; exact sizes round-trip.
    #[test]
    fn nearest_icon_index_snaps() {
        for (i, &px) in ICON_SIZES.iter().enumerate() {
            assert_eq!(nearest_icon_index(px), i, "exact {px}");
        }
        assert_eq!(nearest_icon_index(0), 0, "below the range");
        assert_eq!(nearest_icon_index(10_000), ICON_SIZES.len() - 1, "above");
        assert_eq!(nearest_icon_index(200), 1, "176 is closer than 240");
        assert_eq!(nearest_icon_index(230), 2, "240 is closer than 176");
        assert_eq!(
            nearest_icon_index(152),
            0,
            "tie between 128/176 goes smaller"
        );
    }

    #[test]
    fn sidecar_summary_says_what_was_left_alone() {
        assert_eq!(
            sidecar_summary(0, 0, 0),
            "No ratings, comments, or tags to export"
        );
        assert_eq!(sidecar_summary(1, 0, 0), "Wrote 1 XMP sidecar");
        assert_eq!(
            sidecar_summary(3, 2, 0),
            "Wrote 3 XMP sidecars · left 2 from other apps untouched"
        );
        assert_eq!(
            sidecar_summary(0, 1, 0),
            "Left 1 from another app untouched"
        );
        assert_eq!(sidecar_summary(0, 0, 2), "2 failed");
    }
}
