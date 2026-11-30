# PLAN.md — how Vitrine is built

*The rules Vitrine is built by, how it is put together, and the decisions that
shaped it. Rewritten from the code on 2026-11-19; the original design journal
(July–October 2026) is archived verbatim in
[`docs/history/PLAN-2026-07.md`](docs/history/PLAN-2026-07.md), and any
"PLAN §N" reference in code or older docs points there.*

| Document | Its one job |
|---|---|
| `README.md` | What Vitrine is, how to install it |
| **`PLAN.md`** (this file) | How it is built and why |
| `ROADMAP.md` | What comes next |
| `Troubleshoot/ISSUES.md` | The problem register (V-01…) |
| `docs/history/` | Superseded documents, frozen |

When a change alters something below, the change updates this file in the same
commit.

---

## 1. What Vitrine is for

**Browse images that happen to be files, and never lose what you recorded about
them.** A fast front door to a large library on GNOME: Nautilus's grid and
selection, Loupe's viewer, and a tag/rating/collection layer keyed by content so
it survives renames, moves, unplugged drives and restored backups.

**North star:** browsing stays fluid at library scale (the owner's index: ~217k
files after 0.4) where Nautilus, Loupe and gThumb slow down. Judged by hand,
held with numbers (§8).

**Priorities, in order** — when two conflict, the higher wins:

1. **Never lose what the user recorded.** Annotations keyed by content hash,
   written by one thread, backed up before anything deletes. Offline is not
   deleted.
2. **Never get slower.** A change ships only if the grid feels the same. The
   browse geometry (grid scheduling, viewport ordering) is the most protected
   code in the app.
3. **Small core, grow at the seam.** Anything that isn't browsing, reviewing or
   organising goes in an extension (§3.9).
4. **Be a good GNOME citizen.** libadwaita, portals, the shared thumbnail cache
   at standard sizes only, never `--filesystem=host`.

**Not building:** web albums, contact sheets, import wizards, slideshows,
hand-rolled GPU rendering, in-process plugins (`.so`), Tracker, gdk-pixbuf
decoding. Not darktable or digiKam: heavy editing is handed off. Not on
Flathub: Vitrine ships from its own signed repo.

---

## 2. House rules

1. **New screens are Blueprint.** The window, viewer and grid cell live in
   `data/ui/*.blp`. In practice ~135 widgets are still built in Rust (the
   Preferences dialog, most popovers and dialogs); new screens go in Blueprint,
   and moving the existing ones belongs to the 1.0 `window.rs` split.
2. **The engine crate is UI-free.** `vitrine-engine` has no GTK, GLib,
   libadwaita or portal dependency (`checks.sh` enforces it) and declares
   `forbid(unsafe_code)`.
3. **One named `unsafe`.** The app declares `deny(unsafe_code)`; the single
   exception is `pin_mmap_threshold()` in `main.rs` (§7).
4. **Never link C++ or image codecs in-process.** Decoding goes through glycin's
   sandboxed loaders; heavy tools are subprocess helpers (§3.9).
5. **Portals first.** Static permissions are the set in §4 and nothing else.
6. **Offline builds.** Every crate is vendored in
   `build-aux/cargo-sources.json`; the release manifest builds with networking
   off. Regenerate it whenever `Cargo.lock`'s external crates change.
7. **The main loop never blocks.** No file I/O, hashing or database writes on
   it; decode, hashing, enrichment and Lua run on workers.
8. **One writer.** Every database write goes through the index writer thread
   (§3.2). A UI write returns *accepted*, not *committed*, and the UI says so.
9. **Every bug found in use gets a regression test**, or, when it can't be
   automated, a line on the owner's soak checklist.
10. **Signed commits and tags; no AI attribution lines** in commits or PRs.

---

## 3. Architecture

### 3.1 Crates and modules

| Crate | Module | Owns |
|---|---|---|
| `vitrine-engine` | `db`, `schema` | SQLite connection, forward-only migrations (schema **v7**) |
| | `scanner`, `files` | Walk, classify (new / unchanged / reappeared / modified), reconcile, enrichment queue, offline parking |
| | `annotations`, `tags`, `collections` | Ratings, comments, orientation, crop, tags, catalogs and smart collections, rekey after Save |
| | `query` | Sort and filter (`Query`), missing rows always excluded |
| | `dedup` | Exact (hash) and near (pHash, BK-tree) duplicate clusters |
| | `thumbnail_cache`, `png_meta`, `thumb_cleanup`, `cache_evict`, `lru` | freedesktop cache keys and freshness, cleanup rules, eviction |
| | `exclusions`, `backup` | Cache-root exclusions, one-time purges, `VACUUM INTO` backups, JSON export |
| | `hash`, `exif`, `xmp`, `resize` | BLAKE3 and pHash, EXIF, XMP sidecars, pixel ops and `encode_baked` |
| `vitrine-app` | `window` | Main window: navigation, grid, sidebar, filter bar, drag and drop, toasts |
| | `viewer`, `histogram` | Viewer, filmstrip, edit card, Save / Save As, histogram |
| | `thumbnails`, `decode` | Thumbnail tiers, the load scheduler, decode limits |
| | `index` | The writer thread, scan queue, enrichment driver, one-time maintenance |
| | `navigation`, `settings`, `preferences` | History, `settings.ini`, the Preferences dialog |
| | `script` | The Lua host (E1) |
| | `helpers` | Add-on detection (§3.9) |
| | `debug` | `VITRINE_DEBUG` HUD and probes (§8) |

### 3.2 Threads

| Thread | Does | Rule |
|---|---|---|
| Main (GTK) | UI, binding, scheduling | Never blocks (§2.7) |
| Index writer | Every DB write; scans; one-time maintenance | Writes apply as they arrive. Scans queue: folders the user opened go first, library roots last; a scan checkpoints every 64 files to apply writes and run user scans. Every scan ends with `Finished`, even on error. |
| Enrichment (4 workers) | EXIF, size, pHash, disk-thumbnail warming | Waits until no interactive decode for 150 ms; batches of 64 |
| Decode | glycin loads | At most CPU count, clamped 4–8; files ≥ 2 MiB also need a slot in a 2-wide heavy lane |
| Lua worker | Sort keys | Keys memoised by path; the comparator never calls Lua |

### 3.3 Where data lives

All inside the sandbox's per-app directories (`~/.var/app/io.github.superuser_miguel.Vitrine/`).

| Data | Path | Notes |
|---|---|---|
| Index | `data/vitrine/index.sqlite` | WAL. Dated `index-backup-pre-*.sqlite` beside it before any purge |
| Settings | `config/vitrine/settings.ini` | Roots, cache budgets, sort, icon size, bookmarks |
| Lua scripts | `data/vitrine/scripts/*.lua` | Hot-reloaded |
| Private thumbnails | `cache/vitrine-thumbnails` | Large grid sizes; budget 8 GB |
| Removable-drive thumbnails | `cache/removable-thumbnails` | Survive unplugging; budget 8 GB |
| Content-keyed thumbnails | `cache/content-thumbnails` | Keyed by content hash, reused across mounts; budget 4 GB |
| GNOME's shared cache | `~/.cache/thumbnails` | `normal` and `large` only; portal files never write to it |

### 3.4 Identity: content, not path

A file's identity is the **BLAKE3 hash of its bytes**. Tags, ratings, comments,
collection membership, orientation and crop all key on that hash, so they
follow a file through renames and moves and attach to every copy. Saving an
edited image changes its bytes, so Save **rekeys** in one transaction: the
annotations are copied if another copy still holds the old hash, moved if not.
Rotation and crop instructions are never carried to the new hash (they're
baked in).

### 3.5 The index

- **Schema v7:** `files`, `tags`, `file_tags`, `ratings`, `comments`,
  `collections`, `collection_items`, `orientations`, `crops`, `mount_points`,
  `meta`. Migrations are forward-only and run under one `BEGIN IMMEDIATE`, so
  two openers never both migrate.
- **One-time maintenance** follows one pattern: plan, back up with `VACUUM
  INTO`, delete in one transaction, set a `meta` key so it never runs again.
  A row that is the *only* anchor of an annotation is always kept.
- **A `files` row is never the only copy of anything the user made**; deleting
  rows never touches annotation tables.

### 3.6 The offline model

| State | Meaning | How it's set | Effect |
|---|---|---|---|
| present | The walk saw it | Scan | Listed, enriched |
| `missing` | Verified gone | A complete walk of a readable folder didn't find it | Hidden from queries; annotations kept; comes back as **reappeared** (hash and enrichment kept) |
| `unreachable_at` | Can't be opened right now | Enrichment failed to open it | Parked: not retried until a walk sees it again |
| 0×0 | Opens but won't decode | Enrichment | Never retried |

Reconcile **holds back** instead of marking missing when the root is
unreadable, a subfolder is unreadable, a remembered mount point looks absent,
or a different disk sits on it. A folder the owner emptied still reconciles
(files get moved around a lot, and a wrong "missing" is cheap to undo).

### 3.7 Thumbnails and decode

- **Lookup order:** RAM → content-hash tier → URI tiers → decode. A cached
  thumbnail is fresh only if its URI, size and mtime match the source (as GLib
  checks them); writes go to a temp name and are renamed.
- **The grid loads what's on screen first,** nearest the viewport centre,
  nothing while flinging (90 ms quiet), at most 24 in flight, and pauses while
  the viewer is up.
- **The viewer** decodes with the long edge capped at 4096, caches 256 MB keyed
  by `uri@mtime` + edit state, shows the grid thumbnail as a placeholder, and
  prefetches two neighbours each side.

### 3.8 Edits

Rotate, flip and crop are **instructions stored by content hash**, applied on
the fly everywhere (grid, filmstrip, viewer), with per-image undo. Nothing
touches the file until **Save**: in place for JPEG and PNG only, always
confirmed, atomic, then rehash and rekey (§3.4). Save As writes a new file and
refuses formats it can't write.

**Proposed rule for helper tools (colour tools wireframe, 2026-11-18):**
anything a helper does produces a new file at Apply; it is never applied on
the fly to thumbnails, which would break priority 2.

### 3.9 Extensions

| Tier | What | Trust | Status |
|---|---|---|---|
| **E1 — Lua scripts** | `register_sort`; `register_filter` (colour-tool recipes, G7). A recipe declares its controls and the host draws them: `float`, `int`, `enum`, `bool`, and `region` (an ellipse or rectangle dragged on the Process preview, handed to `args` as shares of the picture). `vitrine.in_region(region, args, options)` applies any magick arguments only inside or outside that shape | Trusted user configuration, like a shell alias. Guardrails, not armour: text chunks only, no `io`/`os`/`load`/`require`, ~1M instructions and 64 MiB per call | Shipped |
| **E2 — Helpers** | External tools as Flatpak extensions `…Vitrine.Helper.<name>`, mounted at `/app/helpers/<name>`, built and signed into `vitrine-repo` beside the app | Contained: a `policy.xml` allow-list plus `flatpak-spawn --sandbox` per job (no network, and no view of the user's files: the picture arrives on standard input and the result is written to a scratch folder in the app's cache, V-52) | Slot shipped in 0.4.1; ImageMagick published |
| **E3 — Colour tools** | gThumb's Enhance / Adjust / Equalize as ImageMagick recipes in a Process view | As E2 | Shipped. 0.5.0: the Process view, the batch runner, `register_filter`, seven recipes. 0.6.0: the `region` control and `vitrine.in_region`, three more recipes (Local contrast, Reduce noise, Blur background) |
| **E4 — WASM** | Untrusted or compute-heavy plugins (auto-tagging, embeddings) | The only tier for code from strangers | Not scheduled |

A missing helper means its feature never appears: no error, no dialog. The
ImageMagick helper's build, policy and test results are in
`build-aux/helpers/magick/README.md`.

---

## 4. Sandbox and distribution

**Static permissions, complete:**

```
--share=ipc  --socket=fallback-x11  --socket=wayland  --device=dri
--filesystem=xdg-pictures
--filesystem=xdg-cache/thumbnails:create
```

Other folders come through the FileChooser portal (as `/run/user/<uid>/doc/…`
paths). `--talk-name=org.freedesktop.Flatpak` is **never** granted: it is a
full sandbox escape. `flatpak-spawn --sandbox` (fewer permissions than the app)
needs no permission at all.

**Distribution:** the signed OSTree repo `vitrine-repo` on GitHub Pages
(`flatpak update` tracks it), plus an offline `.flatpak` bundle on each GitHub
Release. `build-aux/release.sh` drives a release (`bump`, `check --full`,
`pin`, `steps`); `build-aux/publish-repo.sh` builds the app and every helper
into a fresh signed repo and force-pushes it as one commit. A release is done
when the public URL verifies.

**Dev builds are never installed.** `build-aux/run-dev.sh` runs the tree from
`build-dir`; it shares the real index with the installed app.

---

## 5. Tech stack

| Concern | Choice |
|---|---|
| UI | Rust, gtk4-rs 0.11 (GTK ≥ 4.14), libadwaita 0.9 (≥ 1.5), Blueprint |
| Decode | glycin 3.1 (sandboxed loaders) |
| Rendering | GSK via `GtkPicture` / `GdkPaintable` |
| Grid | `GtkGridView`, `GtkMultiSelection` |
| Index | SQLite via rusqlite 0.37 (bundled) |
| Hashes | `blake3` (identity), `image_hasher` (pHash, similarity) |
| EXIF | `kamadak-exif` |
| Scripting | `mlua` 0.12, Lua 5.4, vendored |
| Fuzzy find | `fuzzy-matcher` |
| Pixel ops / encode | `image` 0.25 (PNG, JPEG only) |
| Runtime | `org.gnome.Platform` 50 |
| Build | Meson + Cargo, blueprint-compiler, flatpak-builder |
| Helper | ImageMagick 7.1.2 (Q16-HDRI), as a Flatpak extension |

---

## 6. Decisions

One line each; the reasoning is in the archived PLAN or the named note.

| Date | Decision |
|---|---|
| 2026-07-16 | Tech stack settled (§5); no tokio: async-channel + GLib main context + worker threads |
| 2026-07-18 | Edits are non-destructive instructions keyed by content hash; Save is explicit |
| 2026-07-18 | Performance sprint closed: viewport-ordered decode, heavy lane, enrichment yields to browsing |
| 2026-07-20 | Find Duplicates is experimental; scoped to the open folder; trashing asks first |
| 2026-07-21 | Extension seam: Lua (trusted config) → helpers as Flatpak extensions → WASM later (archive §16) |
| 2026-07-22 | A long soak before the next public release (ended 2026-10-05) |
| 2026-10-05 | Own signed repo, not Flathub; signed commits and tags from 0.3.0 |
| 2026-10-06 | Tagging gets a UI/UX redesign track rather than incremental fixes; gallery-dl belongs in the helper tier |
| 2026-10-09 | An emptied folder still reconciles; only unavailable roots, unreadable folders and known mounts are held |
| 2026-11-18 | Dead document-portal rows retired once (V-50), with a backup |
| 2026-11-19 | The add-on slot ships in a release before any helper (Flatpak only builds an extension against an installed app that declares it) |
| 2026-11-19 | PLAN.md rewritten from the code; the journal archived |

---

## 7. Lessons learned

- **glycin loaders are subprocesses** kept warm ~30 s. The grid prefers cache
  reads plus async fan-out; only the viewer decodes at full resolution.
- **glibc's mmap threshold must be pinned** (`mallopt`, 1 MB): left adaptive,
  freed multi-MB image buffers stay in per-thread arenas (+444 MB retained RSS
  measured). A Rust global allocator can't fix it: GDK allocates them.
- **freedesktop thumbnail keys are MD5 of the URI.** Portal paths give
  different URIs than the host, so portal files never share GNOME's cache.
- **Hash the bytes for identity, the oriented pixels for similarity,** never
  the other way round.
- **Never do sync I/O in a `GtkGridView` bind;** bind a placeholder and guard
  against recycled cells with a generation token.
- **`ContentFit::Fill` in a scroller squashes aspect;** use `Contain`.
- **The disk cache doesn't warm during a fast scroll** (writes are dropped
  under load); enrichment's warming pass is the only durable path.
- **`frame_max` lies during idle;** trust `stall` for main-loop blocks.
- **Flatpak extension builds keep debug info** unless the manifest says
  `strip: true` and `no-debuginfo: true` (21 MB vs 5.9 MB for ImageMagick).
- **An extension point needs its mount folder shipped in the app;** Flatpak
  can't create it inside the read-only `/app`.

---

## 8. Measuring

- **`VITRINE_DEBUG=1`** prints a `VDBG` line every second (fps, worst stall,
  decodes, queue depth, cache hit rate, RSS) plus tagged probes (`VDBG-GRIDFILL`,
  `-SCANYIELD`, `-WRITE`, `-PURGE`, `-HELPERS`, …).
  `build-aux/debug-run.sh [--dev] [--cold] [--interact]` wraps it with a log.
- **`VITRINE_SOAK=dir1:dir2:…`** drives a scripted journey (two laps, back,
  quit) for before/after comparisons; run it headless on a copy of the index.
- **One-time maintenance gets a dry run** on a copy of the real index before
  release (0.4.0: plan, apply and verify every annotation table).
- **Reference numbers:** worst decode stall 1,957 → 72 ms (0.1); memory settles
  near 330 MB after bursts; headless soak 100 % cache hits; colour-tool
  previews 43–92 ms on a 1024 px copy.
