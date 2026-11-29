//! The Lua scripting host — PLAN §16.2 (the contract) and §16.7 (what
//! "sandboxed" means here).
//!
//! **Scripts are trusted user configuration, not untrusted plugins**
//! (§16.7.1). A script runs in-process with the app's full authority, and the
//! author-facing docs say so plainly. Nothing in this module is armour against
//! a hostile script; it is all guardrail against a well-meaning author's
//! mistake. What the guardrails buy is that the reachable accidents — an
//! infinite loop, a runaway allocation, a syntax error, a stray `os.execute` —
//! surface as a toast naming the script instead of hanging the sort worker or
//! taking the process down with it.
//!
//! Three limits, all required by §16.6's E1 acceptance criteria:
//!
//! 1. **The standard library is opted *into*, not stripped out.** §16.2
//!    describes the sandbox as "subtractive" — deleting `os`, `io`, `require`
//!    and friends from globals. Declining to *load* them is strictly stronger:
//!    a deleted global can still be reached through an upvalue or the registry,
//!    whereas an unloaded library has no table to find. We load `table`,
//!    `string` and `math` and nothing else. The base library is always present
//!    (Lua has no flag for it), so its loaders are removed explicitly below —
//!    that part really is subtractive, and it is the weakest link here.
//! 2. **Text chunks only** (`ChunkMode::Text`). Lua's VM does not validate
//!    bytecode; loading a crafted binary chunk is a known escape hatch. Even
//!    for trusted scripts this is worth refusing, because a *binary* file in
//!    the scripts directory is far more likely to be an accident than an
//!    intention.
//! 3. **Instruction and memory ceilings.** `while true do end` in a sort key
//!    is reachable by a competent author having a bad afternoon; without the
//!    instruction hook it hangs the worker forever with no diagnostic.
//!
//! The comparator stays native (§16.2): a script supplies a *key function*,
//! called once per item and memoised by the caller, never a comparator called
//! O(n log n) times.

use mlua::chunk::ChunkMode;
use mlua::{Function, HookTriggers, Lua, LuaOptions, StdLib, Table, Value, VmState};
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, MutexGuard};

/// The API version handed to scripts as `vitrine.api_version` (§16.2).
/// Additions are fine without a bump; removals and behaviour changes are not.
pub const API_VERSION: u32 = 1;

/// VM instructions between hook firings. The hook itself is cheap but not
/// free, and mlua warns that a low stride "can incur a very high overhead" —
/// this is coarse enough to stay off the profile and fine enough that a
/// runaway loop dies in milliseconds, not seconds.
const HOOK_STRIDE: u32 = 20_000;

/// How many times the hook may fire within one script call before we call it a
/// runaway. 50 × 20_000 = one million instructions, which is lavish for a sort
/// key over a single item and still bounded.
const MAX_HOOK_FIRES: u32 = 50;

/// Ceiling on the Lua heap. Generous for key functions and memo tables; small
/// enough that a runaway allocation errors instead of pushing the app into
/// swap. This is a *guardrail* number, not a tuned one.
const MEMORY_LIMIT: usize = 64 * 1024 * 1024;

/// A failure attributable to one script, carrying enough to name it in a toast
/// (§16.6: "a script error surfaces as a toast naming the script, never a
/// crash").
#[derive(Debug, Clone)]
pub struct ScriptError {
    /// The script's file stem, e.g. `natural-sort`.
    pub script: String,
    pub message: String,
}

impl std::fmt::Display for ScriptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.script, self.message)
    }
}

/// The facts a script may read about one item (§16.2's read side). Plain data,
/// assembled by the caller from an `ImageObject` — nothing here requires I/O at
/// call time, which is what lets a key function stay off the hot path.
///
/// `width`/`height`/`camera` from §16.2 are not yet carried by `ImageObject`;
/// they arrive with the enrichment callback that also unblocks Date Taken
/// (V-12) and are additive when they do.
#[derive(Debug, Clone, Default)]
pub struct ItemFacts {
    pub name: String,
    pub path: String,
    pub size: i64,
    pub mtime: i64,
    pub content_type: String,
    pub content_hash: String,
    pub rating: i32,
    pub orientation: i32,
    pub date_taken: Option<i64>,
}

/// What a key function may return. Anything else is a script error, reported
/// with the script's name rather than silently coerced — a key that
/// accidentally returns `nil` should be loud, not sort everything equal.
#[derive(Debug, Clone, PartialEq)]
pub enum SortKey {
    Num(f64),
    Str(String),
}

impl SortKey {
    /// Total order across both variants. Numbers sort before strings so a
    /// script that returns mixed types still produces a *stable, explicable*
    /// order instead of an arbitrary one; NaN sorts last for the same reason.
    pub fn cmp_key(&self, other: &SortKey) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (self, other) {
            (SortKey::Num(a), SortKey::Num(b)) => a.partial_cmp(b).unwrap_or_else(|| {
                // NaN: push it to the end rather than declaring equality,
                // which would make the sort unstable.
                match (a.is_nan(), b.is_nan()) {
                    (true, false) => Ordering::Greater,
                    (false, true) => Ordering::Less,
                    _ => Ordering::Equal,
                }
            }),
            (SortKey::Str(a), SortKey::Str(b)) => a.cmp(b),
            (SortKey::Num(_), SortKey::Str(_)) => Ordering::Less,
            (SortKey::Str(_), SortKey::Num(_)) => Ordering::Greater,
        }
    }
}

/// A sort order registered by a script via `vitrine.register_sort`.
pub struct SortProvider {
    /// User-visible label for the Sort By menu.
    pub name: String,
    /// The script that registered it — for error attribution and for unloading
    /// every provider belonging to one file on reload.
    pub script: String,
    key: Function,
}

/// A colour-tool recipe registered via `vitrine.register_filter` (§16.2, §16.4).
pub struct FilterProvider {
    /// The recipe's name in the Process view.
    pub name: String,
    pub description: String,
    /// The script that registered it (`starter:<stem>` for the built-in set).
    pub script: String,
    /// Checked declarations, in the order the controls appear.
    pub params: Vec<crate::recipes::Param>,
    /// `replaces = "<built-in name>"`: hide that built-in recipe. The only way a
    /// recipe replaces another; without it a same-named recipe is listed beside it.
    pub replaces: Option<String>,
    args: Function,
}

/// What the Process view lists. A built-in recipe is hidden only by a script
/// that says `replaces = "<its name>"`; same-named recipes otherwise stay side
/// by side, told apart by their file. `index` addresses [`ScriptHost::filter_args`].
#[derive(Clone, Debug)]
pub struct FilterInfo {
    pub index: usize,
    pub name: String,
    /// What the list shows: the name, plus ` · <file>.lua` for a script's recipe
    /// whose name is also used by another listed recipe.
    pub label: String,
    pub description: String,
    pub script: String,
    pub params: Vec<crate::recipes::Param>,
}

/// Script names the starter recipes load under.
pub const STARTER_PREFIX: &str = "starter:";

/// The Lua host. Owns one VM and is `Send`, so it can be handed to a worker —
/// §16.2 forbids scripts from running anywhere near the main loop.
///
/// `Send` costs mlua's `send` feature (a pure `cfg` flag, no extra crates).
/// Without it `Lua` is emphatically *not* `Send`, whatever docs.rs suggests —
/// docs.rs builds with all features enabled. The price of the feature is that
/// every callback registered into Lua must be `Send`, which is why the hook
/// counter is an atomic and the provider list is a `Mutex` rather than the
/// `Cell`/`RefCell` this would otherwise want.
///
/// None of that is on the hot path: the comparator never enters Lua at all
/// (§16.2 — key functions, computed once per item and memoised by the caller).
pub struct ScriptHost {
    lua: Lua,
    /// Hook firings within the current call. Reset before every entry into
    /// Lua; read by the hook to decide when a call has run away.
    fires: Arc<AtomicU32>,
    providers: Arc<Mutex<Vec<SortProvider>>>,
    filters: Arc<Mutex<Vec<FilterProvider>>>,
}

impl ScriptHost {
    /// Build a VM with the sandbox in place. Fails only if Lua itself cannot
    /// be initialised.
    pub fn new() -> Result<ScriptHost, ScriptError> {
        let err = |e: mlua::Error| ScriptError {
            script: "<host>".into(),
            message: e.to_string(),
        };

        // Limit 1: opt in. No IO, no OS, no PACKAGE (hence no `require`
        // machinery), no DEBUG (which can reach upvalues and defeat the rest),
        // no COROUTINE (a key function has no use for it, and it complicates
        // the instruction budget by giving a script more than one stack).
        let libs = StdLib::TABLE | StdLib::STRING | StdLib::MATH;
        let lua = Lua::new_with(libs, LuaOptions::default()).map_err(err)?;

        // Limit 3a: memory.
        lua.set_memory_limit(MEMORY_LIMIT).map_err(err)?;

        // Limit 3b: instructions. The hook is per-VM and stays installed; the
        // budget is per-call, reset by `enter`.
        let fires = Arc::new(AtomicU32::new(0));
        {
            let fires = fires.clone();
            lua.set_hook(
                HookTriggers {
                    every_nth_instruction: Some(HOOK_STRIDE),
                    ..Default::default()
                },
                move |_lua, _debug| {
                    let n = fires.fetch_add(1, AtomicOrdering::Relaxed) + 1;
                    if n > MAX_HOOK_FIRES {
                        // Surfaces as a normal Lua error, so it travels the
                        // same path as a syntax error and lands in a toast.
                        Err(mlua::Error::runtime(
                            "script ran too long (instruction budget exhausted) \
                             — check for an unbounded loop",
                        ))
                    } else {
                        Ok(VmState::Continue)
                    }
                },
            )
            .map_err(err)?;
        }

        // The base library is always loaded and has no StdLib flag, so its
        // code loaders are removed by hand. This is the one genuinely
        // subtractive step and therefore the weakest part of the sandbox —
        // which is precisely why §16.7 declines to call any of this a security
        // boundary.
        let globals = lua.globals();
        for name in [
            "load",
            "loadstring",
            "loadfile",
            "dofile",
            "require",
            "collectgarbage",
        ] {
            globals.set(name, Value::Nil).map_err(err)?;
        }

        let providers = Arc::new(Mutex::new(Vec::<SortProvider>::new()));

        // The `vitrine` table — the world, per §16.2.
        let vitrine = lua.create_table().map_err(err)?;
        vitrine.set("api_version", API_VERSION).map_err(err)?;
        globals.set("vitrine", &vitrine).map_err(err)?;
        globals.set("_G", Value::Nil).map_err(err)?;
        // The helpers written in Lua (`vitrine.in_region`).
        lua.load(include_str!("prelude.lua"))
            .set_name("=vitrine")
            .exec()
            .map_err(err)?;

        Ok(ScriptHost {
            lua,
            fires,
            providers,
            filters: Arc::new(Mutex::new(Vec::new())),
        })
    }

    /// Reset the per-call instruction budget. Every entry into Lua goes
    /// through this, so one runaway call cannot poison the next.
    fn enter(&self) {
        self.fires.store(0, AtomicOrdering::Relaxed);
    }

    /// The provider list, recovering from a poisoned lock instead of
    /// panicking. Poisoning means some earlier call panicked while holding it;
    /// propagating that would turn one bad script into a permanently dead
    /// scripting tier, which is exactly the "never a crash" §16.6 rules out.
    /// The data behind the lock is a plain `Vec` with no invariant a panic
    /// could have left half-broken, so taking it back is safe.
    fn lock(&self) -> MutexGuard<'_, Vec<SortProvider>> {
        self.providers.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Load one script's source. `name` is the file stem, used for error
    /// attribution and to scope its registrations.
    ///
    /// Registrations made by a previous load of the same name are dropped
    /// first, which is what makes hot reload idempotent rather than
    /// accumulating a duplicate menu entry per save.
    pub fn load_str(&self, name: &str, src: &str) -> Result<(), ScriptError> {
        self.lock().retain(|p| p.script != name);
        self.lock_filters().retain(|f| f.script != name);

        let err = |e: mlua::Error| ScriptError {
            script: name.to_string(),
            message: e.to_string(),
        };

        // `register_sort` is rebound per load so it can attribute providers to
        // the script currently executing without the script naming itself.
        let vitrine: Table = self.lua.globals().get("vitrine").map_err(err)?;
        let providers = self.providers.clone();
        let owner = name.to_string();
        let register = self
            .lua
            .create_function(move |_, spec: Table| {
                let name: String = spec.get("name")?;
                let key: Function = spec.get("key")?;
                if name.trim().is_empty() {
                    return Err(mlua::Error::runtime(
                        "register_sort: `name` must be a non-empty string",
                    ));
                }
                providers
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(SortProvider {
                        name,
                        script: owner.clone(),
                        key,
                    });
                Ok(())
            })
            .map_err(err)?;
        vitrine.set("register_sort", register).map_err(err)?;

        let filters = self.filters.clone();
        let owner = name.to_string();
        let register_filter = self
            .lua
            .create_function(move |_, spec: Table| {
                let fname: String = spec.get("name")?;
                if fname.trim().is_empty() {
                    return Err(mlua::Error::runtime(
                        "register_filter: `name` must be a non-empty string",
                    ));
                }
                let args: Function = spec.get("args").map_err(|_| {
                    mlua::Error::runtime(format!(
                        "register_filter `{fname}`: `args` must be a function"
                    ))
                })?;
                let description: Option<String> = spec.get("description")?;
                let replaces: Option<String> = spec
                    .get::<Option<String>>("replaces")?
                    .map(|r| r.trim().to_string())
                    .filter(|r| !r.is_empty());
                let raw = match spec.get::<Option<Table>>("params")? {
                    Some(t) => read_params(&t)?,
                    None => Vec::new(),
                };
                let params = crate::recipes::check_params(raw)
                    .map_err(|e| mlua::Error::runtime(format!("register_filter `{fname}`: {e}")))?;
                filters
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(FilterProvider {
                        name: fname,
                        description: description.unwrap_or_default(),
                        script: owner.clone(),
                        params,
                        replaces,
                        args,
                    });
                Ok(())
            })
            .map_err(err)?;
        vitrine
            .set("register_filter", register_filter)
            .map_err(err)?;

        self.enter();
        // Limit 2: text only.
        self.lua
            .load(src)
            .set_name(name)
            .set_mode(ChunkMode::Text)
            .exec()
            .map_err(err)?;
        Ok(())
    }

    /// Load every `*.lua` in `dir`, newest errors and all. A bad script does
    /// not prevent the others from loading — one broken file should cost its
    /// own sort order, not the whole tier.
    ///
    /// A missing directory is not an error: no scripts is the normal state.
    pub fn load_dir(&self, dir: &Path) -> Vec<ScriptError> {
        let mut errors = Vec::new();
        let entries = match std::fs::read_dir(dir) {
            Ok(e) => e,
            Err(_) => return errors,
        };
        let mut paths: Vec<_> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "lua"))
            .collect();
        // Deterministic order so two scripts registering the same label always
        // resolve the same way across launches.
        paths.sort();

        for path in paths {
            let name = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "<unnamed>".into());
            match std::fs::read_to_string(&path) {
                Ok(src) => {
                    if let Err(e) = self.load_str(&name, &src) {
                        errors.push(e);
                    }
                }
                Err(e) => errors.push(ScriptError {
                    script: name,
                    message: format!("could not be read: {e}"),
                }),
            }
        }
        errors
    }

    fn lock_filters(&self) -> MutexGuard<'_, Vec<FilterProvider>> {
        self.filters.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Load the built-in recipes ([`crate::recipes::STARTER`]). Call before the
    /// user's scripts; a user recipe with the same name shadows one of these.
    pub fn load_starter(&self) -> Vec<ScriptError> {
        crate::recipes::STARTER
            .iter()
            .filter_map(|(stem, src)| self.load_str(&format!("{STARTER_PREFIX}{stem}"), src).err())
            .collect()
    }

    /// The recipes to offer, in registration order, a starter recipe hidden
    /// when a user script registers the same name.
    pub fn filters(&self) -> Vec<FilterInfo> {
        let all = self.lock_filters();
        let is_starter = |f: &FilterProvider| f.script.starts_with(STARTER_PREFIX);
        let visible: Vec<(usize, &FilterProvider)> = all
            .iter()
            .enumerate()
            .filter(|(_, f)| {
                !(is_starter(f)
                    && all
                        .iter()
                        .any(|g| !is_starter(g) && g.replaces.as_deref() == Some(f.name.as_str())))
            })
            .collect();
        visible
            .iter()
            .map(|(index, f)| {
                let shared = visible.iter().filter(|(_, g)| g.name == f.name).count() > 1;
                FilterInfo {
                    index: *index,
                    name: f.name.clone(),
                    label: if shared && !is_starter(f) {
                        format!("{} · {}.lua", f.name, f.script)
                    } else {
                        f.name.clone()
                    },
                    description: f.description.clone(),
                    script: f.script.clone(),
                    params: f.params.clone(),
                }
            })
            .collect()
    }

    /// Plain-language notices about recipe names, for the same channel as script
    /// errors. Stable text, so the caller can show only the ones it hasn't shown
    /// before ([`crate::recipes::fresh_notices`]): once per change, not per reload.
    pub fn filter_notices(&self) -> Vec<String> {
        let all = self.lock_filters();
        let is_starter = |f: &FilterProvider| f.script.starts_with(STARTER_PREFIX);
        let mut out = Vec::new();
        for f in all.iter().filter(|f| !is_starter(f)) {
            if let Some(r) = &f.replaces {
                if !all.iter().any(|g| is_starter(g) && &g.name == r) {
                    out.push(format!(
                        "{}.lua: `replaces = \"{r}\"` matches no built-in recipe; both stay listed",
                        f.script
                    ));
                }
                continue;
            }
            // compare with what is listed: a built-in some script replaces is hidden
            let hidden = |g: &FilterProvider| {
                is_starter(g)
                    && all
                        .iter()
                        .any(|h| !is_starter(h) && h.replaces.as_deref() == Some(g.name.as_str()))
            };
            if let Some(g) = all
                .iter()
                .find(|g| g.name == f.name && !std::ptr::eq(*g, f) && !hidden(g))
            {
                let other = if is_starter(g) {
                    "a built-in recipe".to_string()
                } else {
                    format!("{}.lua", g.script)
                };
                let hint = if is_starter(g) {
                    format!(
                        " — rename it in the file, or add `replaces = \"{}\"` to use yours instead",
                        f.name
                    )
                } else {
                    " — rename one of them in its file".to_string()
                };
                out.push(format!(
                    "{}.lua calls its recipe \u{201c}{}\u{201d}, like {other}; both are listed{hint}",
                    f.script, f.name
                ));
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// The `magick` arguments recipe `index` gives for `values` (whatever the UI
    /// holds: coerced into the declared ranges first, see [`crate::recipes::coerce`]),
    /// checked before they are handed back.
    pub fn filter_args(
        &self,
        index: usize,
        values: &std::collections::HashMap<String, crate::recipes::ParamValue>,
    ) -> Result<Vec<String>, ScriptError> {
        use crate::recipes::ParamValue;
        let (script, name, params, args) = {
            let all = self.lock_filters();
            let f = all.get(index).ok_or_else(|| ScriptError {
                script: "<host>".into(),
                message: format!("no recipe at index {index}"),
            })?;
            (
                f.script.clone(),
                f.name.clone(),
                f.params.clone(),
                f.args.clone(),
            )
        };
        let err = |m: String| ScriptError {
            script: script.clone(),
            message: format!("{name}: {m}"),
        };
        let table = self.lua.create_table().map_err(|e| err(e.to_string()))?;
        for (key, v) in crate::recipes::coerce(&params, values) {
            let r = match v {
                ParamValue::Num(n) => table.set(key, n),
                ParamValue::Int(i) => table.set(key, i),
                ParamValue::Text(t) => table.set(key, t),
                ParamValue::Bool(b) => table.set(key, b),
                // { x, y, w, h, shape }: shares of the picture, and its shape
                ParamValue::Region(region) => self.lua.create_table().and_then(|t| {
                    t.set("x", region.x)?;
                    t.set("y", region.y)?;
                    t.set("w", region.w)?;
                    t.set("h", region.h)?;
                    t.set("shape", region.shape())?;
                    table.set(key, t)
                }),
            };
            r.map_err(|e| err(e.to_string()))?;
        }
        self.enter();
        let out: Value = args.call(table).map_err(|e| err(e.to_string()))?;
        let Value::Table(list) = out else {
            return Err(err(format!(
                "args returned {}, expected a list of arguments",
                out.type_name()
            )));
        };
        let raw = list
            .sequence_values::<Value>()
            .map(|v| match v {
                Ok(Value::String(s)) => Ok(s.to_string_lossy().to_string()),
                Ok(Value::Integer(i)) => Ok(i.to_string()),
                Ok(Value::Number(n)) => Ok(crate::recipes::fmt_num(n)),
                Ok(other) => Err(other.type_name().to_string()),
                Err(e) => Err(e.to_string()),
            })
            .collect();
        crate::recipes::check_args(raw).map_err(err)
    }

    /// Every registered sort order, in registration order.
    pub fn providers(&self) -> MutexGuard<'_, Vec<SortProvider>> {
        self.lock()
    }

    /// Compute one item's sort key. Called once per item by the worker and
    /// memoised there; the comparator never reaches Lua.
    ///
    /// The provider lock is released *before* entering Lua. The instruction
    /// hook cannot interrupt one long C call (a pathological pattern match),
    /// so a hung key holding the lock would block the main thread on its next
    /// [`ScriptHost::providers`] — the Sort By menu rebuild — forever. Cloning
    /// the `Function` is a registry refcount bump and needs no Lua lock.
    pub fn sort_key(&self, index: usize, facts: &ItemFacts) -> Result<SortKey, ScriptError> {
        let (script, key) = {
            let providers = self.lock();
            let provider = providers.get(index).ok_or_else(|| ScriptError {
                script: "<host>".into(),
                message: format!("no sort provider at index {index}"),
            })?;
            (provider.script.clone(), provider.key.clone())
        };
        let err = |e: mlua::Error| ScriptError {
            script: script.clone(),
            message: e.to_string(),
        };

        let table = self.facts_table(facts).map_err(err)?;
        self.enter();
        let value: Value = key.call(table).map_err(err)?;
        match value {
            Value::Integer(i) => Ok(SortKey::Num(i as f64)),
            Value::Number(n) => Ok(SortKey::Num(n)),
            Value::String(s) => Ok(SortKey::Str(s.to_string_lossy().to_string())),
            other => Err(ScriptError {
                script,
                message: format!(
                    "sort key returned {}, expected a number or a string",
                    other.type_name()
                ),
            }),
        }
    }

    fn facts_table(&self, facts: &ItemFacts) -> Result<Table, mlua::Error> {
        let t = self.lua.create_table()?;
        t.set("name", facts.name.as_str())?;
        t.set("path", facts.path.as_str())?;
        t.set("size", facts.size)?;
        t.set("mtime", facts.mtime)?;
        t.set("content_type", facts.content_type.as_str())?;
        t.set("content_hash", facts.content_hash.as_str())?;
        t.set("rating", facts.rating)?;
        t.set("orientation", facts.orientation)?;
        match facts.date_taken {
            Some(d) => t.set("date_taken", d)?,
            None => t.set("date_taken", Value::Nil)?,
        }
        Ok(t)
    }
}

/// `params = { {key=, label=, type=, min=, max=, step=, default=, options=}, … }`
/// as plain data; [`crate::recipes::check_params`] judges it.
fn read_params(t: &Table) -> mlua::Result<Vec<crate::recipes::RawParam>> {
    use crate::recipes::{ParamValue, RawParam};
    let mut out = Vec::new();
    for (i, v) in t.sequence_values::<Value>().enumerate() {
        let Value::Table(p) = v? else {
            return Err(mlua::Error::runtime(format!(
                "register_filter: param {} must be a table",
                i + 1
            )));
        };
        let num = |k: &str| -> mlua::Result<Option<f64>> {
            Ok(match p.get::<Value>(k)? {
                Value::Integer(n) => Some(n as f64),
                Value::Number(n) => Some(n),
                _ => None,
            })
        };
        let mut region = None;
        let default = match p.get::<Value>("default")? {
            Value::Integer(n) => Some(ParamValue::Int(n)),
            Value::Number(n) => Some(ParamValue::Num(n)),
            Value::String(s) => Some(ParamValue::Text(s.to_string_lossy().to_string())),
            Value::Boolean(b) => Some(ParamValue::Bool(b)),
            // a region's default: { x =, y =, w =, h = }; a missing or
            // non-numeric field becomes NaN, which the check refuses
            Value::Table(d) => {
                let field = |k: &str| -> mlua::Result<f64> {
                    Ok(match d.get::<Value>(k)? {
                        Value::Integer(n) => n as f64,
                        Value::Number(n) => n,
                        _ => f64::NAN,
                    })
                };
                region = Some((field("x")?, field("y")?, field("w")?, field("h")?));
                None
            }
            _ => None,
        };
        let mut options = Vec::new();
        if let Some(opts) = p.get::<Option<Table>>("options")? {
            for o in opts.sequence_values::<Value>() {
                match o? {
                    Value::String(s) => {
                        let s = s.to_string_lossy().to_string();
                        options.push((s.clone(), s));
                    }
                    Value::Table(o) => {
                        let value: String = o.get("value")?;
                        let label: Option<String> = o.get("label")?;
                        options.push((value.clone(), label.unwrap_or(value)));
                    }
                    _ => {
                        return Err(mlua::Error::runtime(
                            "register_filter: an option is a string or {value=, label=}",
                        ))
                    }
                }
            }
        }
        out.push(RawParam {
            key: p.get("key")?,
            label: p.get("label")?,
            kind: p.get("type")?,
            min: num("min")?,
            max: num("max")?,
            step: num("step")?,
            default,
            options,
            shape: p.get("shape")?,
            region,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(name: &str) -> ItemFacts {
        ItemFacts {
            name: name.to_string(),
            path: format!("/photos/{name}"),
            ..Default::default()
        }
    }

    fn host_with(src: &str) -> ScriptHost {
        let host = ScriptHost::new().expect("host");
        host.load_str("test", src).expect("load");
        host
    }

    /// Load one shipped example from `docs/scripts/` into a fresh host, so a
    /// test can pin the order it exists to produce. Mirrors the path in
    /// `the_shipped_example_script_works` — editing a file without re-checking
    /// its order then fails here rather than shipping a broken copy-paste.
    fn load_shipped(file: &str) -> ScriptHost {
        let path = format!("{}/../../docs/scripts/{}", env!("CARGO_MANIFEST_DIR"), file);
        let src = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("shipped script {file} is missing: {e}"));
        let stem = file.strip_suffix(".lua").unwrap_or(file);
        let host = ScriptHost::new().expect("host");
        host.load_str(stem, &src)
            .unwrap_or_else(|e| panic!("shipped script {file} must load: {e}"));
        host
    }

    /// E1's headline acceptance criterion (§16.6): a natural-sort script must
    /// order `img_2` before `img_10`, which plain lexicographic ordering gets
    /// backwards.
    #[test]
    fn natural_sort_orders_img_2_before_img_10() {
        let host = host_with(
            r#"
            vitrine.register_sort {
              name = "Natural",
              key = function(item)
                return (item.name:gsub("%d+", function(d)
                  return string.format("%08d", tonumber(d))
                end))
              end,
            }
            "#,
        );
        assert_eq!(host.providers().len(), 1);
        assert_eq!(host.providers()[0].name, "Natural");

        let two = host.sort_key(0, &facts("img_2.jpg")).unwrap();
        let ten = host.sort_key(0, &facts("img_10.jpg")).unwrap();
        assert_eq!(two.cmp_key(&ten), std::cmp::Ordering::Less);

        // The bug the script exists to fix, stated as the control.
        assert!("img_10.jpg" < "img_2.jpg");
    }

    /// §16.6: an unbounded loop must error, not hang the worker.
    #[test]
    fn runaway_loop_errors_instead_of_hanging() {
        let host = host_with(
            r#"
            vitrine.register_sort {
              name = "Spin",
              key = function(item) while true do end end,
            }
            "#,
        );
        let err = host.sort_key(0, &facts("a.jpg")).unwrap_err();
        assert_eq!(err.script, "test", "error must name the script");
        assert!(
            err.message.contains("too long"),
            "unexpected message: {}",
            err.message
        );
    }

    /// A runaway call must not poison the next one — the budget is per-call.
    #[test]
    fn budget_resets_between_calls() {
        let host = host_with(
            r#"
            vitrine.register_sort {
              name = "Spin",
              key = function(item) while true do end end,
            }
            vitrine.register_sort {
              name = "Fine",
              key = function(item) return item.name end,
            }
            "#,
        );
        assert!(host.sort_key(0, &facts("a.jpg")).is_err());
        assert_eq!(
            host.sort_key(1, &facts("a.jpg")).unwrap(),
            SortKey::Str("a.jpg".into())
        );
    }

    /// §16.7.2 limit 1: the dangerous libraries are absent, not merely hidden.
    #[test]
    fn dangerous_stdlib_is_not_loaded() {
        let host = ScriptHost::new().unwrap();
        for expr in ["os", "io", "package", "debug", "require", "load", "dofile"] {
            let err = host
                .load_str("probe", &format!("return {expr}.anything"))
                .unwrap_err();
            assert!(
                err.message.contains("nil"),
                "`{expr}` should be nil, got: {}",
                err.message
            );
        }
    }

    /// §16.7.2 limit 2: binary chunks are refused.
    #[test]
    fn binary_chunks_are_refused() {
        let host = ScriptHost::new().unwrap();
        // Lua bytecode starts with the ESC "Lua" signature.
        let err = host.load_str("evil", "\x1bLua\x54\x00").unwrap_err();
        assert_eq!(err.script, "evil");
        assert!(
            err.message.to_lowercase().contains("binary"),
            "unexpected message: {}",
            err.message
        );
    }

    /// A syntax error names its script and does not take the host down.
    #[test]
    fn syntax_error_is_attributed_and_survivable() {
        let host = ScriptHost::new().unwrap();
        let err = host.load_str("broken", "this is not lua").unwrap_err();
        assert_eq!(err.script, "broken");
        // The host still works afterwards.
        host.load_str(
            "ok",
            r#"vitrine.register_sort{name="X", key=function() return 1 end}"#,
        )
        .unwrap();
        assert_eq!(host.providers().len(), 1);
    }

    /// Reloading a script replaces its registrations rather than duplicating
    /// them — the property hot reload depends on.
    #[test]
    fn reload_replaces_rather_than_accumulates() {
        let host = ScriptHost::new().unwrap();
        let src = r#"vitrine.register_sort{name="One", key=function() return 1 end}"#;
        host.load_str("s", src).unwrap();
        host.load_str("s", src).unwrap();
        assert_eq!(host.providers().len(), 1);

        // A different script contributes its own, and is unaffected by s.
        host.load_str(
            "t",
            r#"vitrine.register_sort{name="Two", key=function() return 2 end}"#,
        )
        .unwrap();
        host.load_str("s", src).unwrap();
        assert_eq!(host.providers().len(), 2);
    }

    // ---- register_filter (§16.2, §16.4; groundwork G7) -------------------------

    use crate::recipes::{ParamKind, ParamValue};
    use std::collections::HashMap;

    fn vals(v: &[(&str, ParamValue)]) -> HashMap<String, ParamValue> {
        v.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
    }

    #[test]
    fn a_recipe_registers_and_builds_arguments() {
        let host = host_with(
            r#"
            vitrine.register_filter {
              name = "Mod",
              description = "test",
              params = {
                { key = "b", label = "Brightness", type = "int", min = 0, max = 200, default = 100 },
                { key = "g", type = "float", min = 0.2, max = 5, default = 1 },
                { key = "m", type = "enum", options = { "x", { value = "y", label = "Why" } }, default = "y" },
                { key = "on", type = "bool", default = true },
              },
              args = function(p)
                return { "-modulate", string.format("%d", p.b), "-gamma", p.g, p.m, tostring(p.on) }
              end,
            }
            "#,
        );
        let f = host.filters();
        assert_eq!(
            (f.len(), f[0].name.as_str(), f[0].params.len()),
            (1, "Mod", 4)
        );
        assert_eq!(f[0].params[0].label, "Brightness");
        assert!(
            matches!(&f[0].params[2].kind, ParamKind::Enum { options } if options[1] == ("y".into(), "Why".into()))
        );
        // defaults
        assert_eq!(
            host.filter_args(0, &HashMap::new()).unwrap(),
            ["-modulate", "100", "-gamma", "1", "y", "true"]
        );
        // whatever the UI holds is brought into range first
        let a = host
            .filter_args(
                0,
                &vals(&[
                    ("b", ParamValue::Num(250.4)),
                    ("g", ParamValue::Num(0.5)),
                    ("m", ParamValue::Text("x".into())),
                ]),
            )
            .unwrap();
        assert_eq!(a, ["-modulate", "200", "-gamma", "0.5", "x", "true"]);
    }

    /// A region parameter reaches `args` as `{ x, y, w, h, shape }`, and
    /// `vitrine.in_region` turns it into a masked blend of the given arguments.
    #[test]
    fn a_region_reaches_the_script_and_in_region_masks_with_it() {
        let host = host_with(
            r#"
            vitrine.register_filter {
              name = "Spot",
              params = {
                { key = "area", type = "region", shape = "rect", default = { x = 0.1, y = 0.2, w = 0.3, h = 0.4 } },
                { key = "out", type = "bool", default = false },
                { key = "soft", type = "float", min = 0, max = 50, default = 0 },
              },
              args = function(p)
                local a = p.area
                if p.soft == 50 then
                  return { string.format("%g %g %g %g %s", a.x, a.y, a.w, a.h, a.shape) }
                end
                return vitrine.in_region(a, { "-negate" }, { outside = p.out, feather = p.soft })
              end,
            }
            "#,
        );
        use crate::recipes::Region;
        // the declared default, as plain numbers and a shape name
        assert_eq!(
            host.filter_args(0, &vals(&[("soft", ParamValue::Num(50.0))]))
                .unwrap(),
            ["0.1 0.2 0.3 0.4 rect"]
        );
        // inside a rectangle, hard edge: white where the change shows
        let a = host.filter_args(0, &HashMap::new()).unwrap();
        let text = a.join(" ");
        assert!(text.starts_with(
            "-set option:vitrine:w %w -set option:vitrine:h %h ( +clone -negate ) ( -clone 0"
        ));
        assert!(text.contains(
            "-fill black -colorize 100 -fill white -draw rectangle %[fx:w*0.1],%[fx:h*0.2] %[fx:w*0.4],%[fx:h*0.6] -alpha off -resize"
        ));
        assert!(text.ends_with("-resize %[vitrine:w]x%[vitrine:h]! ) -compose over -composite"));
        assert!(!text.contains("-blur"), "no feather, no blur");
        // outside an ellipse the user dragged, soft edge
        let a = host
            .filter_args(
                0,
                &vals(&[
                    (
                        "area",
                        ParamValue::Region(Region {
                            x: 0.5,
                            y: 0.0,
                            w: 0.5,
                            h: 1.0,
                            ellipse: true,
                        }),
                    ),
                    ("out", ParamValue::Bool(true)),
                    ("soft", ParamValue::Num(5.0)),
                ]),
            )
            .unwrap()
            .join(" ");
        assert!(a.contains(
            "-fill white -colorize 100 -fill black -draw ellipse %[fx:w*0.75],%[fx:h*0.5] %[fx:w*0.25],%[fx:h*0.5] 0,360 -alpha off -blur 0x%[fx:min(w,h)*0.05]"
        ));
    }

    /// A misuse of `in_region` is reported as the recipe's own mistake.
    #[test]
    fn in_region_refuses_what_is_not_a_region_or_a_list() {
        for (call, want) in [
            ("vitrine.in_region(0.5, {})", "region parameter's value"),
            (
                "vitrine.in_region({ x = 0, y = 0, w = 2, h = 1 }, {})",
                "region parameter's value",
            ),
            ("vitrine.in_region(R, '-blur')", "list of magick arguments"),
            ("vitrine.in_region(R, {}, { feather = -1 })", "from 0 to 50"),
            ("vitrine.in_region(R, {}, 3)", "table of options"),
        ] {
            let host = host_with(&format!(
                r#"local R = {{ x = 0, y = 0, w = 1, h = 1 }}
                   vitrine.register_filter {{ name = "Bad", args = function() return {call} end }}"#
            ));
            let e = host.filter_args(0, &HashMap::new()).unwrap_err();
            assert!(e.message.contains(want), "{call}: {}", e.message);
        }
    }

    #[test]
    fn bad_declarations_name_the_script_and_recipe() {
        let host = ScriptHost::new().unwrap();
        let e = host
            .load_str(
                "mine",
                r#"vitrine.register_filter{ name = "Bad", params = {{ key = "x", type = "float", min = 5, max = 1, default = 2 }}, args = function() return {} end }"#,
            )
            .unwrap_err();
        assert_eq!(e.script, "mine");
        assert!(
            e.message.contains("`Bad`") && e.message.contains("below"),
            "{}",
            e.message
        );
        let e = host
            .load_str("mine", r#"vitrine.register_filter{ name = "NoArgs" }"#)
            .unwrap_err();
        assert!(
            e.message.contains("`args` must be a function"),
            "{}",
            e.message
        );
        assert!(host.filters().is_empty());
    }

    #[test]
    fn what_a_recipe_returns_is_checked() {
        let host = host_with(
            r#"
            vitrine.register_filter{ name = "Writes", args = function() return { "-write", "/tmp/x.png" } end }
            vitrine.register_filter{ name = "Table", args = function() return { {} } end }
            vitrine.register_filter{ name = "Nil", args = function() end }
            vitrine.register_filter{ name = "Spin", args = function() while true do end end }
            vitrine.register_filter{ name = "Empty", args = function() return {} end }
            "#,
        );
        let msg = |i| host.filter_args(i, &HashMap::new()).unwrap_err().message;
        assert!(msg(0).contains("not allowed"), "{}", msg(0));
        assert!(msg(1).contains("argument 1 is a table"), "{}", msg(1));
        assert!(msg(2).contains("expected a list"), "{}", msg(2));
        assert!(msg(3).contains("too long"), "{}", msg(3));
        assert!(host.filter_args(4, &HashMap::new()).unwrap().is_empty());
        assert_eq!(
            host.filter_args(0, &HashMap::new()).unwrap_err().script,
            "test"
        );
    }

    #[test]
    fn reload_replaces_filters_and_same_names_are_listed_side_by_side() {
        let host = ScriptHost::new().unwrap();
        assert!(host.load_starter().is_empty(), "every starter recipe loads");
        let starters = host.filters().len();
        assert_eq!(starters, crate::recipes::STARTER.len());
        assert!(host.filter_notices().is_empty());

        let src = r#"vitrine.register_filter{ name = "Sharpen", args = function() return { "-sharpen", "0x2" } end }"#;
        host.load_str("my-sharpen", src).unwrap();
        host.load_str("my-sharpen", src).unwrap(); // reload: still one
        let f = host.filters();
        assert_eq!(f.len(), starters + 1, "nothing is replaced unless asked");
        let labels: Vec<_> = f
            .iter()
            .filter(|i| i.name == "Sharpen")
            .map(|i| i.label.as_str())
            .collect();
        assert_eq!(labels, ["Sharpen", "Sharpen · my-sharpen.lua"]);
        assert_eq!(
            host.filter_notices(),
            ["my-sharpen.lua calls its recipe \u{201c}Sharpen\u{201d}, like a built-in recipe; both are listed \
              — rename it in the file, or add `replaces = \"Sharpen\"` to use yours instead"]
        );
    }

    #[test]
    fn replaces_hides_the_built_in_quietly() {
        let host = ScriptHost::new().unwrap();
        assert!(host.load_starter().is_empty());
        let starters = host.filters().len();
        host.load_str(
            "my-sharpen",
            r#"vitrine.register_filter{ name = "Sharpen", replaces = "Sharpen", args = function() return { "-sharpen", "0x2" } end }"#,
        )
        .unwrap();
        let f = host.filters();
        assert_eq!(f.len(), starters);
        let s = f.iter().find(|i| i.name == "Sharpen").unwrap();
        assert_eq!(
            (s.label.as_str(), s.script.as_str()),
            ("Sharpen", "my-sharpen")
        );
        assert_eq!(
            host.filter_args(s.index, &HashMap::new()).unwrap(),
            ["-sharpen", "0x2"]
        );
        assert!(
            host.filter_notices().is_empty(),
            "asked for, so nothing to say"
        );

        // under its own name it can still replace a built-in
        host.load_str(
            "crisp",
            r#"vitrine.register_filter{ name = "Crisp", replaces = "Grayscale", args = function() return {} end }"#,
        )
        .unwrap();
        assert!(!host.filters().iter().any(|i| i.name == "Grayscale"));

        // a typo is reported, and hides nothing
        host.load_str(
            "typo",
            r#"vitrine.register_filter{ name = "Mine", replaces = "Sharpn", args = function() return {} end }"#,
        )
        .unwrap();
        assert_eq!(
            host.filter_notices(),
            ["typo.lua: `replaces = \"Sharpn\"` matches no built-in recipe; both stay listed"]
        );
    }

    #[test]
    fn two_scripts_with_one_name_are_both_labelled() {
        let host = ScriptHost::new().unwrap();
        for s in ["a", "b"] {
            host.load_str(
                s,
                r#"vitrine.register_filter{ name = "Warm", args = function() return {} end }"#,
            )
            .unwrap();
        }
        let labels: Vec<_> = host.filters().into_iter().map(|i| i.label).collect();
        assert_eq!(labels, ["Warm · a.lua", "Warm · b.lua"]);
        let n = host.filter_notices();
        assert_eq!(n.len(), 2);
        assert!(
            n[0].contains("like b.lua") && n[0].ends_with("rename one of them in its file"),
            "{}",
            n[0]
        );
    }

    /// The starter set: each recipe's default arguments, pinned.
    #[test]
    fn starter_recipes_default_arguments() {
        let host = ScriptHost::new().unwrap();
        assert!(host.load_starter().is_empty());
        let got: Vec<(String, Vec<String>)> = host
            .filters()
            .iter()
            .map(|f| {
                (
                    f.name.clone(),
                    host.filter_args(f.index, &HashMap::new()).unwrap(),
                )
            })
            .collect();
        let want: Vec<(&str, Vec<&str>)> = vec![
            ("Enhance", vec!["-auto-level"]),
            ("Adjust colours", vec![]),
            ("Levels", vec!["-level", "0%,100%,1"]),
            (
                "Equalize",
                vec![
                    "-colorspace",
                    "Lab",
                    "-channel",
                    "R",
                    "-equalize",
                    "+channel",
                    "-colorspace",
                    "sRGB",
                ],
            ),
            (
                "Local contrast",
                vec![
                    "-colorspace",
                    "Lab",
                    "-channel",
                    "R",
                    "-clahe",
                    "20x20%+128+2",
                    "+channel",
                    "-colorspace",
                    "sRGB",
                ],
            ),
            ("Reduce noise", vec!["-wavelet-denoise", "5%"]),
            ("Sharpen", vec!["-unsharp", "0x1+1+0.02"]),
            (
                "Blur background",
                vec![
                    "-set",
                    "option:vitrine:w",
                    "%w",
                    "-set",
                    "option:vitrine:h",
                    "%h",
                    "(",
                    "+clone",
                    "-resize",
                    "%[fx:min(w,h)>1500?25:100]%",
                    "-blur",
                    "0x%[fx:min(w,h)*0.008]",
                    "-resize",
                    "%[vitrine:w]x%[vitrine:h]!",
                    ")",
                    "(",
                    "-clone",
                    "0",
                    "-resize",
                    "%[fx:min(w,h)>1500?25:100]%",
                    "-fill",
                    "white",
                    "-colorize",
                    "100",
                    "-fill",
                    "black",
                    "-draw",
                    "ellipse %[fx:w*0.5],%[fx:h*0.5] %[fx:w*0.25],%[fx:h*0.3] 0,360",
                    "-alpha",
                    "off",
                    "-blur",
                    "0x%[fx:min(w,h)*0.04]",
                    "-resize",
                    "%[vitrine:w]x%[vitrine:h]!",
                    ")",
                    "-compose",
                    "over",
                    "-composite",
                ],
            ),
            ("Grayscale", vec!["-grayscale", "Rec709Luma"]),
            ("Convert", vec!["-quality", "90"]),
        ];
        assert_eq!(got.len(), want.len());
        for ((gn, ga), (wn, wa)) in got.iter().zip(&want) {
            assert_eq!(
                (
                    gn.as_str(),
                    ga.iter().map(String::as_str).collect::<Vec<_>>()
                ),
                (*wn, wa.clone())
            );
        }
    }

    /// Every starter recipe, at its defaults and at both ends of every control,
    /// gives arguments the real magick accepts and turns into a picture.
    #[test]
    fn starter_recipes_run_in_magick() {
        let magick = std::env::var_os("VITRINE_MAGICK")
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::process::Command::new("magick")
                    .arg("-version")
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .map(|_| "magick".into())
            });
        let Some(magick) = magick else {
            eprintln!("SKIPPED: no magick");
            return;
        };
        let dir = std::env::temp_dir().join(format!("vitrine-g7-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("in.png");
        // a real PNG (not magick's gradient: generator, which the helper's policy
        // refuses: it allows image files only), a red-to-blue ramp
        let (w, h) = (48u32, 32u32);
        let rgba: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                let t = ((i % w) * 255 / (w - 1)) as u8;
                [255 - t, 40, t, 255]
            })
            .collect();
        std::fs::write(
            &input,
            vitrine_engine::encode_baked(&rgba, w, h, "png").unwrap(),
        )
        .unwrap();
        let host = ScriptHost::new().unwrap();
        assert!(host.load_starter().is_empty());
        let mut runs = 0;
        for f in host.filters() {
            let mut cases: Vec<HashMap<String, ParamValue>> = vec![HashMap::new()];
            for p in &f.params {
                match &p.kind {
                    ParamKind::Float { min, max, .. } => {
                        cases.push(vals(&[(&p.key, ParamValue::Num(*min))]));
                        cases.push(vals(&[(&p.key, ParamValue::Num(*max))]));
                    }
                    ParamKind::Int { min, max } => {
                        cases.push(vals(&[(&p.key, ParamValue::Int(*min))]));
                        cases.push(vals(&[(&p.key, ParamValue::Int(*max))]));
                    }
                    ParamKind::Enum { options } => {
                        for (v, _) in options {
                            cases.push(vals(&[(&p.key, ParamValue::Text(v.clone()))]));
                        }
                    }
                    ParamKind::Bool => {
                        cases.push(vals(&[(&p.key, ParamValue::Bool(true))]));
                        cases.push(vals(&[(&p.key, ParamValue::Bool(false))]));
                    }
                    ParamKind::Region => {
                        // both shapes; the whole picture and the smallest corner
                        for (x, y, w, h, ellipse) in [
                            (0.0, 0.0, 1.0, 1.0, true),
                            (0.0, 0.0, 1.0, 1.0, false),
                            (0.98, 0.98, 0.02, 0.02, true),
                            (0.98, 0.98, 0.02, 0.02, false),
                        ] {
                            cases.push(vals(&[(
                                &p.key,
                                ParamValue::Region(crate::recipes::Region {
                                    x,
                                    y,
                                    w,
                                    h,
                                    ellipse,
                                }),
                            )]));
                        }
                    }
                }
            }
            for (i, c) in cases.iter().enumerate() {
                let args = host.filter_args(f.index, c).unwrap();
                let out = dir.join(format!("{}-{i}.jpg", f.name.replace(' ', "_")));
                let st = std::process::Command::new(&magick)
                    .arg(&input)
                    .args(&args)
                    .arg(&out)
                    .output()
                    .unwrap();
                assert!(
                    st.status.success(),
                    "{} {args:?}: {}",
                    f.name,
                    String::from_utf8_lossy(&st.stderr)
                );
                assert!(
                    std::fs::metadata(&out)
                        .map(|m| m.len() > 0)
                        .unwrap_or(false),
                    "{} {args:?} wrote nothing",
                    f.name
                );
                runs += 1;
            }
        }
        assert!(runs >= 30, "only {runs} runs");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A key returning something uncomparable is an error, not a silent
    /// "everything sorts equal".
    #[test]
    fn non_scalar_key_is_an_error() {
        let host = host_with(r#"vitrine.register_sort{name="Bad", key=function() return {} end}"#);
        let err = host.sort_key(0, &facts("a.jpg")).unwrap_err();
        assert!(
            err.message.contains("expected a number or a string"),
            "unexpected: {}",
            err.message
        );
    }

    /// Mixed key types still produce a total, explicable order.
    #[test]
    fn mixed_key_types_have_a_total_order() {
        use std::cmp::Ordering;
        let n = SortKey::Num(1.0);
        let s = SortKey::Str("a".into());
        assert_eq!(n.cmp_key(&s), Ordering::Less);
        assert_eq!(s.cmp_key(&n), Ordering::Greater);
        assert_eq!(
            SortKey::Num(f64::NAN).cmp_key(&SortKey::Num(1.0)),
            Ordering::Greater
        );
    }

    /// The example we ship must actually work — otherwise the first thing a
    /// script author copies is broken. Loads the real file from `docs/`, so
    /// editing it without re-checking fails the gate.
    #[test]
    fn the_shipped_example_script_works() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/scripts/natural-sort.lua"
        );
        let src = std::fs::read_to_string(path).expect("shipped example is missing");
        let host = ScriptHost::new().unwrap();
        host.load_str("natural-sort", &src)
            .expect("shipped example must load");

        let names: Vec<String> = host.providers().iter().map(|p| p.name.clone()).collect();
        assert_eq!(names, vec!["Name (natural)", "Oldest first"]);

        // The order it exists to produce.
        let two = host.sort_key(0, &facts("IMG_2.jpg")).unwrap();
        let ten = host.sort_key(0, &facts("img_10.jpg")).unwrap();
        assert_eq!(two.cmp_key(&ten), std::cmp::Ordering::Less);

        // The gsub-returns-two-values trap the file warns about: a key must be
        // one value, and a string here rather than a number.
        assert!(matches!(two, SortKey::Str(_)));

        // `date_taken or mtime` must yield a number even when unenriched.
        let unenriched = ItemFacts {
            mtime: 1234,
            date_taken: None,
            ..Default::default()
        };
        assert_eq!(host.sort_key(1, &unenriched).unwrap(), SortKey::Num(1234.0));
    }

    /// Every `*.lua` we ship in `docs/scripts/` must load and every order it
    /// registers must return a usable key. Unlike the per-script tests below,
    /// this sweeps the directory, so a newly added example is covered against
    /// syntax errors, `nil`/non-scalar keys and runaway loops the moment it
    /// lands — without anyone remembering to write a test for it.
    #[test]
    fn every_shipped_script_loads_and_keys() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/scripts");
        let mut files: Vec<_> = std::fs::read_dir(dir)
            .expect("docs/scripts is missing")
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "lua"))
            .collect();
        files.sort();
        // Guard against a glob that silently matches nothing — the starter pack
        // is natural-sort plus four, so anything less means the pack moved and
        // this test is now testing air.
        assert!(
            files.len() >= 5,
            "expected the shipped starter pack, found {} script(s)",
            files.len()
        );

        // One item that touches every fact a shipped key may read, enriched so
        // even `date_taken`-reading keys take their real branch.
        let sample = ItemFacts {
            name: "img_2.jpg".into(),
            path: "/albums/trip/img_2.jpg".into(),
            size: 4096,
            mtime: 1_700_000_000,
            content_type: "image/jpeg".into(),
            content_hash: "abc".into(),
            rating: 4,
            orientation: 1,
            date_taken: Some(1_699_000_000),
        };

        for path in files {
            let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
            let src = std::fs::read_to_string(&path).unwrap();
            let host = ScriptHost::new().unwrap();
            host.load_str(&stem, &src)
                .unwrap_or_else(|e| panic!("{stem} failed to load: {e}"));
            let n = host.providers().len();
            assert!(n > 0, "{stem} registered no sort order");
            for i in 0..n {
                host.sort_key(i, &sample)
                    .unwrap_or_else(|e| panic!("{stem} produced an unusable key: {e}"));
            }
        }
    }

    /// The four starter sort orders each produce the ordering they exist for.
    /// The sweep above proves they *run*; this pins what they *mean*, so an
    /// edit that quietly inverts or flattens one fails here.
    #[test]
    fn starter_scripts_produce_their_intended_order() {
        use std::cmp::Ordering::Less;

        let with_type = |ct: &str, name: &str| ItemFacts {
            name: name.into(),
            path: format!("/x/{name}"),
            content_type: ct.into(),
            ..Default::default()
        };
        let at_path = |p: &str| ItemFacts {
            name: p.rsplit('/').next().unwrap().into(),
            path: p.into(),
            ..Default::default()
        };
        let sized = |s: i64| ItemFacts {
            size: s,
            ..Default::default()
        };
        let rated = |r: i32, name: &str| ItemFacts {
            name: name.into(),
            path: format!("/x/{name}"),
            rating: r,
            ..Default::default()
        };
        // Compare two facts through one provider's key.
        let order = |h: &ScriptHost, a: &ItemFacts, b: &ItemFacts| {
            h.sort_key(0, a)
                .unwrap()
                .cmp_key(&h.sort_key(0, b).unwrap())
        };

        // by-type: content type groups, natural name within the group.
        let h = load_shipped("by-type.lua");
        assert_eq!(
            order(
                &h,
                &with_type("image/jpeg", "b_10.jpg"),
                &with_type("image/png", "a_2.png")
            ),
            Less,
            "the jpeg group precedes the png group regardless of filename",
        );
        assert_eq!(
            order(
                &h,
                &with_type("image/png", "img_2.png"),
                &with_type("image/png", "img_10.png")
            ),
            Less,
            "natural order within one type",
        );

        // by-folder: the folder dominates, natural name within it.
        let h = load_shipped("by-folder.lua");
        assert_eq!(
            order(&h, &at_path("/a/z_1.jpg"), &at_path("/b/a_1.jpg")),
            Less,
            "folder a precedes folder b whatever the filenames",
        );
        assert_eq!(
            order(&h, &at_path("/a/img_2.jpg"), &at_path("/a/img_10.jpg")),
            Less,
            "natural order within one folder",
        );

        // largest-first: the bigger file sorts earlier.
        let h = load_shipped("largest-first.lua");
        assert_eq!(
            order(&h, &sized(9000), &sized(100)),
            Less,
            "9000 before 100 bytes"
        );

        // best-rated-first: rating descends, name breaks ties, unrated sinks.
        let h = load_shipped("best-rated-first.lua");
        assert_eq!(
            order(&h, &rated(5, "z.jpg"), &rated(3, "a.jpg")),
            Less,
            "5 stars before 3 stars regardless of name",
        );
        assert_eq!(
            order(&h, &rated(3, "a.jpg"), &rated(0, "a.jpg")),
            Less,
            "rated before unrated",
        );
        assert_eq!(
            order(&h, &rated(5, "img_2.jpg"), &rated(5, "img_10.jpg")),
            Less,
            "equal rating falls back to natural name",
        );
    }

    /// The whole point of mlua's `send` feature: the host must be movable to a
    /// worker, because §16.2 forbids scripts anywhere near the main loop. This
    /// is a compile-time assertion — if the feature is ever dropped from
    /// Cargo.toml, this test fails to build rather than silently pinning the
    /// scripting tier to the main thread.
    #[test]
    fn host_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<ScriptHost>();
    }

    /// Scripts see the documented API version.
    #[test]
    fn api_version_is_exposed() {
        let host = host_with(&format!(
            r#"
            assert(vitrine.api_version == {API_VERSION})
            vitrine.register_sort{{name="V", key=function() return 1 end}}
            "#
        ));
        assert_eq!(host.providers().len(), 1);
    }

    /// The facts table carries what §16.2 promises.
    #[test]
    fn item_facts_reach_the_script() {
        let host = host_with(
            r#"
            vitrine.register_sort {
              name = "Facts",
              key = function(item)
                return item.name .. "|" .. item.size .. "|" .. item.rating
                    .. "|" .. tostring(item.date_taken)
              end,
            }
            "#,
        );
        let f = ItemFacts {
            name: "a.jpg".into(),
            size: 42,
            rating: 3,
            date_taken: None,
            ..Default::default()
        };
        assert_eq!(
            host.sort_key(0, &f).unwrap(),
            SortKey::Str("a.jpg|42|3|nil".into())
        );
    }

    /// A key stuck inside one long C call (the hook can't interrupt it) must
    /// not hold the provider lock: the main thread's next `providers()` — the
    /// Sort By menu rebuild — would block forever. The stuck call is modelled
    /// by a test-only Rust function that parks until released, so the timing
    /// is deterministic rather than a race against the instruction budget.
    #[test]
    fn stuck_key_does_not_block_providers() {
        use std::sync::mpsc;
        use std::time::Duration;

        let host = Arc::new(host_with(
            r#"
            vitrine.register_sort {
              name = "Stuck",
              key = function(item) park() return 1 end,
            }
            "#,
        ));
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let park = host
            .lua
            .create_function(move |_, ()| {
                let _ = entered_tx.send(());
                let _ = release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10));
                Ok(())
            })
            .unwrap();
        host.lua.globals().set("park", park).unwrap();

        let worker = {
            let host = host.clone();
            std::thread::spawn(move || host.sort_key(0, &facts("a.jpg")))
        };
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("key never ran");

        let (read_tx, read_rx) = mpsc::channel();
        {
            let host = host.clone();
            std::thread::spawn(move || {
                let _ = read_tx.send(host.providers().len());
            });
        }
        let read = read_rx.recv_timeout(Duration::from_secs(2));

        let _ = release_tx.send(());
        assert_eq!(worker.join().unwrap().unwrap(), SortKey::Num(1.0));
        assert_eq!(read, Ok(1), "providers() blocked behind a running key");
    }
}
