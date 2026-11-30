# Vitrine — consolidated issue register

Derived from `vitrine-debug.log` (run of 2026-07-20 01:36), `Observations.md`, and
direct code/DB verification on 2026-07-20.

> **Logs cited below** (`vitrine-debug_*.log`, `vitrine-soak*.log`, …) were
> compressed on 2026-10-05 into `Troubleshoot/debug-logs-2026-07.tar.xz` (local,
> not in git). `tar -xJf` it in `Troubleshoot/` to read them again.

**Evidence key**
- `MEASURED` — reproduced with numbers against the live 92MB index.
- `CONFIRMED` — read directly in the source; mechanism is unambiguous.
- `OBSERVED` — reported from use, not yet reproduced under instrumentation.
- `UNVERIFIED` — asserted in Observations.md, not yet checked.

---

## Tier 0 — Data loss. Fix before anything else.

### V-01 · Delete in a collection view trashes the real file · `CONFIRMED` · **FIXED**

> **Fixed 2026-07-20.** `Request::RemoveFromCatalog` → `Annotator::remove_from_catalog`
> → worker arm; `Key::Delete` now routes through `delete_or_remove_selection()`,
> which removes from the catalog when browsing one and trashes otherwise. Added a
> **Remove Selection** entry to the collection menu, and relabelled its `Delete` to
> **Delete Collection** (it always deleted the whole collection — the label was
> half the trap). Smart collections are excluded: membership is query-derived, so
> there is nothing to remove from. Regression test:
> `collections::tests::removing_from_a_catalog_keeps_the_file_and_its_annotations`.


`window.rs:463` binds `Key::Delete` → `trash_selected()` with no context check.
`trash_selected()` (`window.rs:2492`) calls `item.file().trash_async(...)` on every
selected item regardless of whether the grid is showing a folder or a collection.

The collection context menu (`show_collection_menu`) offers only **Add Selection**
and **Delete** — where "Delete" deletes the *whole collection*, not a member.

There is therefore **no gesture that removes one image from a collection**. A user
trying to curate a collection reaches for Delete and trashes originals.

The engine already solves this and is not plumbed in:

```
crates/vitrine-engine/src/collections.rs:162
    pub fn remove_from_catalog(&self, id: i64, hashes: &[String]) -> rusqlite::Result<()>
crates/vitrine-engine/src/collections.rs:281
    (unit test — passing)
```

Missing links: `Request::RemoveFromCatalog` variant → `Annotator::remove_from_catalog`
→ worker arm → UI (Delete key branches on collection context; context-menu entry).

Mitigating: `trash_async` is reversible (Trash, never unlink). Still data loss from
the user's point of view, and silent.

---

## Tier 1 — Silent failure. The app asserts things it cannot know.

### V-02 · Success toasts fire unconditionally · `CONFIRMED` · **PARTLY FIXED**

> **2026-07-20.** Tag apply, catalog drop, catalog add and catalog remove now toast
> based on whether the writer *accepted* the write, and say so plainly when it did
> not. Note the honest limit: accepted means **queued, not committed**. A write can
> still be accepted and then land minutes later behind a scan (V-04). Closing that
> gap needs a reply channel from the worker — deliberately not built yet.


Both write paths put the toast *outside* the guard:

```rust
if let Some(indexer) = self.imp().indexer.borrow().as_ref() {
    indexer.annotator().tag(name, &hashes, true);
}
self.toast("Tagged {n} images");        // ← always runs
```

Same shape in the catalog drop handler (`window.rs:2242+`). This is the direct
cause of *"claims to have added them."*

Note: `imp.indexer` is set once (`window.rs:2749`) and never cleared, so the
`if let` rarely fails. The layer that actually matters is V-03.

### V-03 · Every annotator write discards its result · `CONFIRMED` · **FIXED**

> **Fixed 2026-07-20.** All 12 sends now route through `Annotator::send()`, which
> returns acceptance, warns via `g_warning!` on failure, and emits `VDBG-WRITE`
> carrying `op`, `rows`, `queued` and `accepted`. `queued` is the head-of-line
> signal for V-04; `accepted=false` means the writer thread is gone. **This is the
> instrument that tells blocked and dead apart** — the next log will say which.


12 occurrences of `let _ = self.requests.try_send(...)` in `index.rs`. No write
can report failure to the UI.

The channel is **unbounded**, so `try_send` can only fail when the receiver is
dropped — i.e. the worker thread is gone. That makes these discarded `Result`s an
exact, zero-cost liveness detector, currently thrown away.

### V-17 · Rubber-band selection steals the press from item drags · `CONFIRMED` · **FIXED — verified in use** (drag starts 2 → 18)

`window.rs:438` sets `set_enable_rubberband(true)`. The cell's `DragSource` was on
the default bubble phase, so the two gestures raced for the press and rubber-band
usually won — dragging a thumbnail drew a selection rectangle instead.

Probe evidence, session of 2026-07-20 12:37: across a whole session of the user
fighting with drag, `VDBG-DRAG` fired **twice**. Both of those had `hash=true` and
both completed (`VDBG-DROP items=22`, `items=6`). The drop path is healthy; drags
simply almost never *start*.

> **2026-07-20.** Drag source moved to `PropagationPhase::Capture` so the cell sees
> the press first. A drag gesture only claims once the drag threshold is crossed,
> so click-to-select still falls through.
>
> **This is a hypothesis, not a measurement** — GTK gesture arbitration can't be
> driven headlessly. Verify by the `VDBG-DRAG` count: many lines = fixed, still
> ~2 = not. Fallback if it fails: disable rubber-band, which makes drag reliable
> at the cost of rubber-band multi-select. That is a UX trade for the user to make.

### V-22 · Trash failure is silent, and dedup corrupts the index on it · `CONFIRMED` code + `OBSERVED` in test (2026-07-21) · **FIXED — verified in use** (2026-07-21 afternoon pass; the failure-toast wording itself was never seen)

> **Fixed 2026-07-21, same day.** Both paths now count the async results:
> `trash_selected` toasts what actually moved (failures toast their own error;
> zero successes toasts nothing extra), and `trash_duplicate_others` runs
> `mark_missing` + the success toast + the list refresh only over the paths
> whose trash really succeeded. Untested in the app — GIO trash can't be driven
> headlessly; re-run the portal sacrifice test to verify (expected: error toast
> only, file stays listed, no `missing` stamp).

Found by the portal trash verification (see the V-19 update of 2026-07-21).
Trashing a portal-document path fails inside the sandbox — and both trash paths
handle failure badly:

- `trash_selected` (`window.rs:3055`) toasts **"Moved 1 image to Trash"
  unconditionally** before the async result arrives — the V-02 pattern, which
  the V-02 fix covered for tag/catalog writes but not for trash. The error
  branch does toast "Couldn't move to trash: …", but in the live test only the
  success toast was seen (screenshot `Screenshot From 2026-07-21 10-19-48.png`:
  file still in grid and on disk, success toast showing). Whether the error
  toast fired late, was replaced, or never fired is not yet pinned down.
- `trash_duplicate_others` (`window.rs:2370`) is worse: it toasts "Moved N
  copies to Trash" **and calls `mark_missing` on the rows regardless of the
  trash outcome**, then refreshes the list. A failed trash therefore still
  removes the pair from the Duplicates card and stamps `missing` on a row whose
  file is present — the index now asserts something false, and `missing` drives
  reconciliation.

Fix shape: toast on the *result* (the V-02 recipe), and move `mark_missing` into
the trash-success callback. Small, contained, worth doing before Find Duplicates
leaves Experimental.

### V-04 · Single writer thread; large scans block user writes · `CONFIRMED` mechanism — **NOT the reported symptom**

> **2026-07-20 logs rule this out as the cause of "tagging claims to have added
> them".** Every write across both runs: `accepted=true`, `queued=0`. The writer
> was alive and never backlogged, and the tags were confirmed present in the live
> DB (tag count 7 → 9, "Crowns"/"gold" both written). The real cause was V-06 —
> the menu froze for 3+ seconds around the action, which read as failure.
>
> The head-of-line mechanism is still real and still worth fixing eventually; it
> simply was not what the user was hitting. Left open, deprioritised.

> **Update 2026-07-21 — head-of-line observed live; re-prioritised.** `MEASURED`
> during the portal verification test, run of 10:00:
>
> - 10:00:05 — app launched; the startup roots rescan (`window.rs:3331`, ~193k
>   files across roots) took the single worker.
> - ~10:05 — `~/vitrine-portal-test` (**2 files**) opened via the file chooser;
>   its `Request::Scan` enqueued (`window.rs:3485` → `index_folder`). Grid
>   rendered, thumbnails decoded — but nothing indexed.
> - 10:10+ — still no rows; `vitrine-indexer` thread continuously busy; zero DB
>   writes since 10:00:06.
> - 10:11:14 — the two rows finally landed
>   (`/run/user/1000/doc/v_9HXiy51q5svAzp9CSevA/vitrine-portal-test/…`).
>
> **A 2-file scan waited ~5 minutes in queue; the writer was occupied ~11 minutes
> from launch on a session where essentially nothing on disk had changed.** Two
> consequences the deprioritise call missed: (1) *every* launch pays this on a
> library this size, because the roots rescan runs unconditionally at startup;
> (2) any folder opened during that window renders but gets **no hashes stamped**,
> so tagging/drag degrade to "Still indexing this folder…" for minutes.
> `OBSERVED`: this is the likely cause of the `items=0` cluster at t=221–232s
> (see the 2026-07-21 end-of-session note) — same shape, same message.
>
> Candidate fix shapes, deliberately **not** chosen yet: a user-priority queue
> (user-triggered scans and writes preempt root rescans), chunking root scans
> into many small requests, or scans yielding between batches.

> **FIXED (untested) 2026-07-21 — user-priority queue + in-scan checkpoints.**
> The worker now defers scans into a local queue (user-opened folders at the
> front, root rescans at the back) and applies every non-scan request the
> moment it arrives. `scan()` checkpoints on its existing 64-file stride
> (plus once after walk+reconcile): each checkpoint drains the channel —
> annotation writes land immediately, and a *user* folder's scan runs nested
> right then, so opening a folder during the launch rescan stamps hashes in
> seconds, not minutes. Root rescans never nest. `Request::Scan` carries
> `user: bool`; launch roots and Preferences use `request_background()`.
> New probe `VDBG-SCANYIELD` (counted in the `--interact` summary as "scans
> preempted") is the verification instrument: re-run the portal test — the
> 2-file folder should land while the roots rescan is visibly still running,
> with a SCANYIELD line naming it. Known cosmetic: a nested scan's
> Started/Finished briefly retargets the progress banner to the small folder.
> Side effect (intended): enrichment `TakeBatch`/`Enrich` are also serviced
> mid-scan, so enrichment no longer idles during the launch rescan.


`worker()` serializes `Scan`, `Enrich`, and all user writes through one
`recv_blocking` loop. `Request::Scan` covers a whole tree walk plus a blake3 hash
of every changed file — one request, processed atomically. On a 192,860-file index
that occupies the worker for a long time, and tags/drops queue behind it while the
UI toasts success instantly.

Ruled out: enrichment. Batches are capped at 64 (`ENRICH_BATCH`) and awaited before
the next `TakeBatch`, so that backlog stays bounded.

Not yet distinguished: **blocked** vs **dead** worker. Different fixes. V-03 settles it.

### V-05 · Drag silently refuses when `content_hash` is empty · `CONFIRMED` · **FIXED (untested)**

> **FIXED (untested) 2026-10-05 — look the path up at drag time, toast on a miss.**
> `add_drag_source` now takes an `on_missing` callback (wired from
> `build_factory` through a weak window ref → `stamp_for_drag`). When the item
> has no hash, it does one read-only `file_by_path` on the window's read DB: a
> hit stamps the hash onto the item and the drag starts; a miss refuses it with
> a toast — "Still indexing — try again in a moment" while a scan runs,
> otherwise "This image isn't indexed…" (`drag_refused_message`, unit-tested).
> A repeat refusal replaces the toast rather than stacking. No DB writes; the
> hash stays the identity. `VDBG-DRAG` gains `outcome=ready|stamped|refused`.
> This covers the stamped-before-the-scan-reached-it and 3 s restamp-throttle
> cases; a file the indexer never takes (symlink, skipped extension, GVFS path
> with no local path) still can't be dragged, but now says so.
> **Verification:** rebuild, `build-aux/debug-run.sh --interact`, open an
> unindexed USB folder and drag immediately — expect `outcome=refused` + the
> "Still indexing" toast, then a few seconds later (once the scan has hashed it)
> the same drag gives `hash=false outcome=stamped` and lands.

`grid_cell.rs:156` returns `None` from `connect_prepare` when the hash is empty —
the drag simply never starts, with no feedback.

Hashes are stamped by `stamp_annotations`, which early-returns when `current_folder`
is `None` and only covers that folder's subtree. Items can legitimately carry no hash.

Interaction note: on this path *tagging* shows "Select one or more indexed images to
tag" — a different message than the reported symptom. So V-05 likely explains the
drag half of "stops working after a while" but **not** the tagging half. Those may
be two causes, not one.

---

## Tier 2 — Performance. Measured.

### V-06 · `all_tags()` full-scans the files table, once per tag · `MEASURED` · **FIXED**

> **Fixed 2026-07-20.** Migration **v5** adds `idx_file_tags_tag ON file_tags(tag_id)`.
> Applies to a live 92MB index in <0.01s, `integrity_check` clean, plan flips
> `SCAN f` → `SEARCH ft`.
>
> Linear scaling in tag count confirmed against the live DB — cost is tags × files,
> so **every tag the user added slowed the menu for the whole library**:
>
> | tags | query | in-app stall |
> |------|-------|--------------|
> | 7    | 0.41s | ~2.5s        |
> | 9    | 0.54s | ~3.4s        |
>
> (0.54s measured against 0.53s predicted from the 7-tag figure.) Tests
> `tags::tests::tag_counts_are_indexed_not_a_table_scan` asserts the query *plan*,
> so a regression fails the build rather than quietly returning.


`tags.rs:31` uses a correlated subquery. Against the live index SQLite picks:

```
SCAN t USING COVERING INDEX sqlite_autoindex_tags_1
`--CORRELATED SCALAR SUBQUERY 1
   |--SCAN f                     ← full scan, 192,860 rows
   `--SEARCH ft USING ... (content_hash=? AND tag_id=?)
```

`file_tags` PK is `(content_hash, tag_id)`; filtering on `tag_id` alone can't use it
(second column), so SQLite inverts the loop. Cost is tags × files.

Runs **synchronously on the GTK main thread** — `window.rs:1087` (popover
`connect_show`) and `window.rs:1179` (`refresh_tag_filter`).

Log evidence: stalls of 2514 / 2541 / 2525 / 2543 ms in complete probe silence
(decode `+0/s`, `queued=0`, RSS flat), growing to ~4.1s later in the session.

Fix, verified on a copy of the live DB:

```sql
CREATE INDEX idx_file_tags_tag ON file_tags(tag_id);
```

→ plan flips `SCAN f` to `SEARCH ft`; **0.41s → under 10ms**; results byte-identical.
Also fixes `hashes_with_tag()` (the tag *filter* path), likewise a `SCAN`.

Caveat: 0.41s is a warm-page-cache CLI number — a lower bound. It does not by itself
account for the observed 2.5s. Remainder is likely cold pages plus the query firing
twice per interaction. Needs a probe to close.

### V-07 · `refresh_tag_filter` computes counts, then discards them · `CONFIRMED` · **FIXED**

> **Fixed 2026-07-20.** New `Annotator::tag_names()` (`SELECT name FROM tags`)
> replaces the `all_tags()` call in `refresh_tag_filter`.


`window.rs:1179` calls `all_tags()` — paying the full V-06 subquery — then maps to
`t.name` and drops every count. Wants a plain `SELECT name FROM tags ORDER BY name`.

### V-23 · Enriching a large-image folder freezes the app and spikes RSS to ~2 GB · `MEASURED` (2026-07-21 evening logs) · **FIXED · VERIFIED**

> **Verified 2026-07-21, 19:50 run** (rebuilt install, no interaction — the
> leftover queue exercises the fix by itself). The remaining ~700 items,
> including the same large-image folder, drained at 30–45 items/s with the app
> at a flat 60fps: worst stall of the whole run **84ms** (the launch tick
> itself; ≤6ms while enrichment was actually running), worst frame 150ms, peak
> RSS **304MB** — against 3–6s stalls, ~11s frames and 2.2GB the evening
> before. `enrich[live=4]` throughout, queue fully drained
> (`done=1216`, then idle at 60fps/168MB).
>
> **Fixed 2026-07-21, same evening.** Four changes, one commit:
>
> 1. `decode::probe()` routes sources ≥ the heavy threshold through the
>    **heavy lane**, exactly like `thumbnail()` — it was the one decode path
>    that skipped it, so an enrichment batch could fill every decode slot
>    with huge frames at once.
> 2. `enrich_one` **downscales the frame off the main thread**
>    (`downscale_cpu`, which also frees the full-size texture on the worker)
>    *before* any pixel download. glycin's `scale(256)` hint is best-effort;
>    when a loader ignored it, the pHash's `TextureDownloader` pulled the
>    full-size frame through the main context — that was the multi-second
>    stall.
> 3. `run_enrichment` replaces spawn-the-whole-batch with
>    `ENRICH_CONCURRENCY = 4` workers pulling a shared queue, yielding to the
>    foreground **per item**. The old once-per-batch yield let a batch begun
>    while idle compete with the user to its end, and the spawn-all shape let
>    up to 64 decoded frames pile up behind the stalled loop (the ~2 GB).
> 4. The HUD now prints `enrich[live=… done=…]`. Enrichment was invisible to
>    `decode[…]`, which is why three logs read as "frozen with nothing
>    happening".
>
> Side effect, deliberate: pHashes are now computed from the ≤256px frame.
> Equivalent for hamming-distance matching (`phash_rgb8` reduces to its own
> tiny grid regardless of input size), but not bit-identical to hashes stored
> before the fix.
>
> **Verify next run (rebuild + reinstall first):** launch must stay responsive
> while `enrich[live>0]` climbs; RSS in the hundreds of MB, not ~2 GB; scrolling
> mid-enrichment stays smooth (per-item yield). The queue from the large-image
> folder was still draining as of the 19:12 log, so just launching exercises it.

Measured across the 2026-07-21 evening logs. The 17:47 run browsed a folder of
much larger images than the library norm, healthy — until the first tick after
grid decodes went idle: RSS 301→**2024MB**, stall 1456ms (that is
`yield_to_foreground` un-parking the first enrichment batch). The 18:20 and
18:21 runs were killed during launch freezes: repeated 3–6s stalls,
`frame_max` ~11s, RSS 1.9–2.2GB, with `decode[live=0 done=0]` throughout —
the launch mop-up (`setup_indexer` → `start_enrichment`) resumes the same
queue every session until it drains. 18:22 survived the freeze (one 10.9s
frame, then RSS 172MB and 60fps) and stuttered 300–600ms while browsing;
19:12 stalled 200–800ms for its entire run, an hour after the trigger.

Chain: scan `Finished` → enrichment queue fills → 64-item batch spawned all at
once → glycin's scale hint ignored for these files → near-full-size frames →
full-texture pHash downloads on the main context, one per stall, while further
decoded frames accumulate in resolved futures behind the blocked loop.

### V-24 · Fast viewer flipping through large images spikes RSS to ~3 GB · `MEASURED` (2026-07-21, 19:56 log) · **FIXED — VERIFIED (2026-07-21, flip-test)**

> **Fixed 2026-07-21, same evening.** Three changes, one commit:
>
> 1. `decode::full` now routes large sources through the **heavy lane** — it
>    was the last decode path without it (V-23 closed `probe`). At most two
>    near-full-size frames can now be in flight, instead of one per flip.
> 2. **In-flight decode dedup** (`decode_inflight`, keyed by uri+edit-key).
>    A fast flip decoded the same neighbour twice — once as a ±2 prefetch,
>    once on arrival — doubling the transient frames. `load_and_show` and the
>    prefetch path are now one `ensure_loaded`; a decode's texture is applied
>    on landing iff the pane is still waiting on that exact uri (`loading_uri`),
>    which also means landing on a still-loading prefetch now resolves instead
>    of starting a second decode.
> 3. **Grace-period wait spinner** (user asked "would a conditional loading
>    screen help?"): if the full decode hasn't landed 200ms after showing the
>    thumbnail placeholder, a spinner overlays the pane; it never appears for
>    fast decodes. Conditional on *time*, not file size — size is a poor
>    proxy for decode time. Indeterminate only; glycin reports no progress.
>
> **Verify in use:** flip quickly through the large-image folder in the
> viewer. Expect: RSS transient well under 19:56's 3.2GB peak, no stall over
> ~200ms, spinner appears only on the big files and vanishes as each lands
> (placeholder → sharpened image, as before).
>
> **VERIFIED 2026-07-21** via a new `VITRINE_FLIPTEST` hook (mashes Right one
> `step(1)` per interval; pairs with `VITRINE_OPEN`), against a synthetic
> 24×6000×4000 folder — larger than the real files that first showed it, so
> the decode reliably outruns a fast flip.
> - **Bounded memory, no freeze:** 80 flips at 80ms (≈3× through the folder,
>   far past the 4-opens-in-1s that hit 3.2GB) → **peak RSS 737–879MB**,
>   worst stall **61–84ms**, zero stalls ≥500ms, RSS oscillating and
>   recovering to ~432MB rather than climbing. The 3.2GB spike is gone.
> - **Spinner is correct in both directions:** on a slow cold flip
>   (12 @ 600ms, `VITRINE_NOCACHE`) it fires on **10 of 12** waiting landings
>   (>200ms decode); during the fast storm it showed **once** — rapid flips
>   supersede each decode's `loading_uri` before the 200ms grace, so it does
>   not strobe. Exactly the "only when you land and wait" behaviour intended.
>   Confirmed by a new `VDBG-SPINNER shown` probe.

Measured in the 19:56 run — otherwise the log that verified V-23 in use. Four
`VDBG-VIEWER` opens in ~1s (96.0–97.1s into the run) produced RSS
2049→2915→1952→**3208MB** with stalls of 264/221/501ms and one 1464ms frame,
then settled to 480MB. The viewer path was already defensive per-image
(`decode_view` = `full` + worker `downscale_cpu`), but a fast flip held
several best-effort-unscaled frames at once: no heavy lane on `full`, plus
the prefetch/arrival double decode.

### V-25 · Cold grid open decodes off-screen cells before the visible top · `MEASURED` (2026-07-22 A/B) · **FIXED — VERIFIED (2026-07-22, ab-openpos A/B)**

The months-old "sluggish open / feels like it opened in the middle." It is
**not** an open-position bug — the grid provably opens at `vadj=0`
(`VDBG-GRIDHOME`); a `scroll_to(0)`-on-populate fix was written and reverted
as a phantom. See memory `vitrine-decode-openpos-investigation`.

Actual mechanism — **over-bind poisons the decode centre**. On initial
realize `GtkGridView` binds ~225 cells (pos 0–224) for a viewport that truly
shows ~10 (240px icons, 1100×720 window). `flush_pending` set
`visible_center = (lo+hi)/2` of the *bound* range = **112**, and
`pop_best_load` fills nearest-to-centre — so the ~10 actually-visible top
cells sat ~100 away and decoded near-last while the decoder ground through
off-screen cells. Measured hands-off cold A/B (Name sort vs
`script:Largest first`): both open at exactly c112 → sort-independent,
`center` never leaves 112, 225 `visible=true` binds per run.

> **Fixed 2026-07-22** — option (a) of the two candidates: derive the centre
> from the **scroll geometry**, not bound-cell positions. New
> `viewport_center_position()` maps the vadjustment's centre
> (`(value + page/2) / upper`) proportionally onto the model; falls back to
> the bound-range midpoint while geometry isn't ready or everything fits on
> screen. Immune to over-binding by construction, and scroll-follow behaviour
> is unchanged (the vadjustment is current by the time the 90ms flush fires).
>
> **VERIFIED 2026-07-22** with `ab-openpos.sh` (hands-off cold A/B, 7780-file
> folder, VITRINE_NOCACHE): opening centre dropped 112 → **2** in both cases
> (Name sort and `script:Largest first`), and the first 12 completions were
> all pos 0–13 — the visible top fills first. One distinct centre per
> hands-off window (no drift).

Separate open question (not this fix): why GtkGridView over-binds ~225 cells
for a ~10-cell viewport at all — that's wasted bind work regardless of order.

### V-26 · Grid decodes keep competing with the filmstrip while the viewer is open · `MEASURED` (2026-07-22) · **FIXED — VERIFIED (2026-07-22, VITRINE_OPEN A/B + OPENFOLDER resume test)**

The cross-subsystem gap flagged in use ("once in the filmstrip those decodes
should be important"). The filmstrip's own *ordering* was already right (it
centres on the shown image via the hadjustment + `film_center_hint`), but
grid and filmstrip loads funnel into the same `decode_gate()` (4–8 permits,
decode.rs) — and the grid's `pump_loads` kept up to 24 futures in flight
with no "viewer is on top, stand down" signal, while the filmstrip is capped
at 8. Roughly 3:1 of the gate went to cells nobody could see.

Measured: cold run with `VITRINE_OPEN=0` (viewer up from populate, hands-off
12s) → the invisible grid still completed all **289** `GRIDFILL` decodes
while the filmstrip did 205 binds against it.

> **Fixed 2026-07-22:** `pump_loads` returns without spawning while the
> viewer page is on top (`viewer_is_visible()`, nav-stack visible-page tag).
> The queue is kept — nothing is dropped; in-flight futures just drain. A
> `visible_page` notify on the nav view re-pumps when the browser returns.
>
> **VERIFIED 2026-07-22:** same `VITRINE_OPEN=0` run on the fixed build —
> `GRIDFILL` **289 → 0** with the viewer up the whole 12s, `FILMBIND`
> identical (205) both runs, no panics/CRITICALs. Resume path proven with the
> `VITRINE_OPENFOLDER` flow (open dir B while in viewer → pops to browser):
> **97** grid fills after the pop, so the visible-page notify re-pumps.

### V-28 · After a hard fling, the visible cells stay blank for minutes while their thumbnails sit in the RAM cache · `MEASURED` (2026-07-24, 17:27 log) · **FIXED · VERIFIED (2026-07-25, USB HDD + NVMe, ~6 h dogfood)**

The grid twin of the filmstrip's F2 ("cap dropped oldest entries — could be
on-screen", fixed 2026-07-18). `connect_bind` journals every cache-missing bind
into `pending`, capped at the *newest 400*. GridView binds rows ~200 positions
**ahead** of the viewport during a fling, plus rebind churn at settle — so the
on-screen rows are never among the newest binds, and the cap evicted exactly
them. The debounce flush then saw live entries only for the below-fold overbind
block: it painted ~160 cells nobody could see, prefetched a token
`PREFETCH_BEHIND=16` backwards, and never painted the viewport. Cell-less
prefetches from later nudge-scrolls decoded the hole into the RAM cache
(`VDBG-LOAD src=content showing=false`) — cached, applied to nobody. No path
repaints a bound-but-blank cell, so the blanks persist until a real rebind.

Measured (17-27-38 log, fling to pos ≈2924): flush painted `visible=true` only
2931–3094 (below fold); viewport 2870–2930 completed `visible=false` only; then
a **54 s dead window** (zero completions, `queued=0`, textures in RAM) until the
user scrolled at s=66. Diagnosis was cornered by the completion *order*: the
pump drains centre-out, and the centre-most entries were already cell-less —
so the cell requests were gone before the queue was built, not dropped later.

> **Fixed 2026-07-24:** three changes.
> 1. `pending` is deduped **per cell** (a rebind replaces that cell's entry),
>    so the journal is bounded by the cell pool and the count cap is gone —
>    eviction of on-screen binds is structurally impossible.
> 2. `flush_pending` updates `visible_center` *before* enqueuing (the overflow
>    trim in `enqueue_load` ranked against the stale pre-fling centre).
> 3. Latent, found en route: `grid_cell::bind()` looked up the RAM cache
>    without the `edit_key` suffix the loader stores under — rotated/cropped
>    items could never paint from RAM at bind time.
>
> Re-test: fling a >3k folder, stop dead, don't touch — every visible cell
> must paint within ~1–2 s (all content-tier hits); `VDBG-GRIDFILL` for the
> resting viewport must be `visible=true`.
>
> **Verified 2026-07-25:** the fling test held across a USB HDD and the NVMe
> drive over ~6 h of dogfooding — no empty cells. A temporary per-load probe
> (`VDBG-LOAD pos/src/showing/hash`) was implemented to corner the
> `showing=false` starvation quoted above, and has been removed now that the
> completion-order diagnosis is settled and the fix is confirmed.
>
> **Filmstrip follow-up (same day):** the strip had a live latent twin its F2
> fix didn't close — `FILM_QUEUE_CAP=96` is smaller than the strip's ~200-cell
> bind pool, so the distance trim could drop *live* overscan entries; a short
> drag then brought those cells on screen already bound — blank, no re-queue
> path (F2's sweep verification only asserted open-screen and sweep-end rest
> points, where binds are always fresh). `film_queue` is now deduped per cell
> and the count cap is removed; pool size is the bound, `FILM_INFLIGHT=8` and
> centre-first popping are unchanged.

---

### V-30 · Vitrine's "private" thumbnail cache was GNOME's shared cache · `MEASURED` (2026-10-05, inside the sandbox) · **FIXED** — shipped in 0.3.1

`private_dir()` was `glib::user_cache_dir().join("thumbnails")`. Under Flatpak
that is `~/.var/app/io.github.superuser_miguel.Vitrine/cache/thumbnails` — and
the manifest's `--filesystem=xdg-cache/thumbnails:create` makes Flatpak
bind-mount the host's `~/.cache/thumbnails` **there too** (an `xdg-cache/<dir>`
grant is exposed at both the host path and the app's own `$XDG_CACHE_HOME`).
Listed from inside the sandbox, both paths showed the same **147,520 files**.

Consequences, all silent:
- **No private tier existed.** `x-large`/`xx-large` grid thumbnails went into
  GNOME's cache, which is not ours to grow.
- **Every local thumbnail was written twice to the same file** (`roots_for`
  compared the two *paths*, which differ; the directories are one).
- **`prune_private_cache()` LRU-prunes GNOME's shared cache** down to the
  user's `thumbnail-mb` budget, at launch and on Preferences close. Set to
  16,384 MB against a ~9.8 GB cache, so it had **not fired yet** — it would have
  started evicting Nautilus's thumbnails the day the cache crossed 16 GB.

> **Fixed 2026-10-05 (untested in the app):** private tier moved to
> `$XDG_CACHE_HOME/vitrine-thumbnails` (no grant covers that name). The shared
> cache receives only `normal`/`large`, and only for real host paths; a local
> thumbnail is written once (shared at those sizes, private otherwise). The
> prune refuses any dir that is the shared cache by device + inode — a path
> comparison could not have caught the bind mount. Reads still try the shared
> cache first, so existing `x-large`/`xx-large` thumbnails there keep hitting.
>
> **Re-test (rebuild first):** inside the sandbox, `ls` the new
> `~/.var/app/…/cache/vitrine-thumbnails/` after browsing at the largest icon
> size — files appear there, and `~/.cache/thumbnails/x-large` stops growing.
> Thumbnail load times should be unchanged (`VDBG` hit rate the same on a warm
> folder).

---

### V-31 · Thumbnail caches were indexed as library images · `MEASURED` (2026-10-05, in the DB) · **FIXED — VERIFIED** (2026-10-06: the purge ran on the real index via run-dev.sh, 580,090 → 431,683 rows, 148,554 cache rows → 0, tags 35/1,304 intact; backup `index-backup-pre-cache-purge-20261006-124309.sqlite`)

On **2026-07-21** a scan reached `~/.cache/thumbnails/**` and
`~/.var/app/io.github.superuser_miguel.Vitrine/cache/thumbnails/**` and indexed
them: **148,962 `files` rows**, all `missing=0`, none tagged. The scanner had no
notion of a cache directory — any root (or opened folder) above one walked
straight in, and every MD5-named PNG became an "image" that hashes, enriches,
searches and dedups like a photo.

> **Fixed 2026-10-05 (untested in the app):**
> - **The rule** (`vitrine_engine::exclusions::IndexExclusions`, unit-tested):
>   exclude `~/.cache`, the app's `$XDG_CACHE_HOME` (`~/.var/app/<id>/cache`
>   under Flatpak), every `~/.var/app/*/cache`, and — anywhere — a file laid
>   out like a freedesktop thumbnail (`…/thumbnails|.sh_thumbnails/<bucket>/
>   <32 hex>.png`).
> - **Where it applies:** the scanner walk prunes excluded dirs whole (one
>   check, not 147k); `Indexer::request`/`request_background` drop an excluded
>   folder (`VDBG-INDEX skip-cache-folder`); deletion reconcile leaves rows
>   under excluded paths alone (not looked at ≠ gone). **Browsing a cache
>   folder still shows its images** — they are just never indexed, so they
>   can't be tagged/rated there (the existing "needs the image indexed" toast).
> - **The purge:** once per DB (`meta` key `maintenance.cache-rows-purged.v1`),
>   on the writer thread before any scan. It plans first — a cache row is
>   deleted unless its `content_hash` carries an annotation (tag, rating,
>   comment, collection item, orientation, crop) that **no non-cache row also
>   holds** — then takes a `VACUUM INTO` safety copy next to the DB
>   (`index-backup-pre-cache-purge-<YYYYMMDD-HHMMSS>.sqlite`), then deletes in
>   one transaction. Annotation rows are never touched. Backup failure ⇒ no
>   delete, retried next launch. Logged as `VDBG-PURGE` (counts before/after)
>   plus one `g_message`. Tested against temp DBs.
>
> **Re-test (rebuild first):** launch with `VITRINE_DEBUG=1`; expect one
> `VDBG-PURGE … to_delete≈148962` then `deleted=… after=…`, the backup file
> beside `index.sqlite`, and on a second launch no `VDBG-PURGE` line.
> `sqlite3 index.sqlite "SELECT count(*) FROM files WHERE path LIKE '%/.cache/%'
> OR path LIKE '%/.var/app/%/cache/%'"` → 0 (or only annotated anchors).

---

## Tier 3 — UI/UX. Observed in use.

### V-18 · No gesture clears a selection · `CONFIRMED` · **FIXED — verified in use** (user, 2026-10-05: works, has for a while)

`GtkGridView` only clears a selection when another item is picked, so a
multi-selection could only be undone by selecting a single image — there was no
"select nothing" gesture at all. Added two: a click on empty grid background
(hit-tested with `pick()` against `VitrineGridCell`, so item clicks are
unaffected) and Escape.

### V-19 · Portal document paths split the index in two · `MEASURED` · **DEFERRED (not critical)** — see the decision at the end of this file

The index holds the same content under two unrelated path families:

| path prefix | files |
|-------------|-------|
| `/home/definitive_group/Pictures/…` | 78,817 |
| `/run/user/1000/doc/…` (portal documents) | ~114,000 |

17,050 hashes appear under **both**. Folders opened through the file-chooser
portal are indexed under opaque per-session document paths; the same file's real
path is a different string, so anything matching on path misses.

This is what made V-08 return `items=0`. Content-hash resolution works around it
there, and hashing is what keeps tags stable across this split — but every future
path-matching feature will hit it.

**Why the content hash is not itself the fix.** Annotations key on
`content_hash` and are correct already — that layer has no bug. But `files.path`
is `UNIQUE`, so `files` is keyed by *path*: one image reached two ways is two
rows, and anything counting rows double-counts. The hash says *the bytes are
identical*; it cannot say whether that is one file seen twice or two real copies
— and telling those apart is exactly what the Duplicates feature exists for. So
`files` cannot simply be collapsed on `content_hash`. Two questions, two keys:
`content_hash` answers "same content?", a resolved host path answers "same file?".

**Partial fix 2026-07-20:** `all_tags()` now counts `DISTINCT f.content_hash`, so
tag counts stopped double-counting (Ashley Trevort 15 → 7). Free, and no schema
change. It does **not** touch the row duplication: 41,727 hashes still hold
multiple present rows, so the Duplicates feature still reports them.

**Do not run dedup on this library yet.** The dedup card offers "Trash the other
copy". For a portal/real pair those may be the same bytes on disk, so trashing
the "copy" could delete the file the kept row points at. Unverified — the FUSE
mount is not statable from outside the sandbox — but it is the same shape as
V-01 and should be checked before that feature is used at scale.

> **Update 2026-07-21 — the warning above is now too broad.** `c4d62d8` landed
> both safety items: `into_clusters` routes every group through
> `prefer_durable_paths` (`dedup.rs:177`), so a portal/durable pair collapses to
> the durable row and is never reported as a duplicate (tests:
> `one_file_seen_through_the_portal_is_not_a_duplicate`,
> `genuine_duplicates_still_reported_alongside_portal_aliases`), and trashing now
> goes through `confirm_trash_duplicates` (`window.rs:2328`, `adw::AlertDialog`).
>
> **The residual risk is narrower: portal/portal pairs.** The guard keeps all
> portal rows when no durable row shares the hash
> (`portal_only_files_keep_their_rows` — deliberate, nothing else stands for
> them). But two doc IDs *can* be the same host file granted twice, so such a
> pair may still be one file listed against itself, now behind a confirm dialog
> the user can accept on a wrong premise. Two facts decide how bad this is, and
> both were **measured on 2026-07-21** (test folder `~/vitrine-portal-test`,
> 2 files, opened via chooser):
>
> 1. **Doc IDs are reused across sessions.** `MEASURED` — a fresh app session
>    (10:17) with a fresh chooser grant of the same folder produced the *same*
>    doc ID (`v_9HXiy51q5svAzp9CSevA`) as the previous session; portal row count
>    stayed flat (119,541). So portal rows do **not** grow per session, the
>    "opaque per-session document paths" phrasing above is wrong as stated, and
>    the deferral of the structural fix is comfortable. Caveat: proven across an
>    app restart within one boot; across reboots untested.
> 2. **`trash_async` on a `/run/user/…/doc/…` path does not reach the real
>    file.** `MEASURED` — Delete on a portal-only row left the host file intact,
>    nothing in the host Trash, nothing in the sandbox-private data dir, and the
>    item stayed in the grid. So a portal/portal false pair **cannot actually
>    delete real bytes** through the dedup card — GIO refuses. The failure is
>    a silent lie instead: see V-22.
>
> Related (same day): the viewer's Folder row now shows the friendly path
> (`scope_display` — `~`-relative, doc prefix stripped; raw path in the
> tooltip), activates to browse the folder in the grid (`win.browse-folder`),
> and has a Show in Files suffix button (`gtk::FileLauncher`, portal-safe).
> Display-level only — resolving a portal handle to its *real host* folder is
> still the deferred `host_path` work.

**Open decision.** `--filesystem=home` was considered and **rejected**: portals-first
is how a Flatpak should behave, and it matters more once helper binaries
(ImageMagick, ffmpeg) ship as runtime extensions — a wide home grant would extend
to them. The remaining proposal is a `host_path` column resolved via
`org.freedesktop.portal.Documents.Info()` (`ashpd` is already earmarked in
`vitrine-app/Cargo.toml` for the extra-roots chooser), unique so upsert dedupes,
plus a migration collapsing the existing 17,050 pairs. `path` keeps its current
meaning — the path the sandbox can actually open — so nothing breaks. Bonus: the
Properties card could show a real folder instead of `/run/user/1000/doc/…`.

### V-21 · Grid selection is louder than the images · `CONFIRMED` · **FIXED — verified in use** (2026-07-21 afternoon pass)

There was no selection styling at all, so Adwaita's default applied: a selected
`gridview > child` gets the **solid** accent background. Across a multi-selection
adjacent cells abut and merge into one saturated slab with the thumbnails sitting
inside it.

> **Fixed 2026-07-20.** A file-manager-weight wash instead: `alpha(@accent_bg_color,
> 0.25)`, `border-radius: 9px` (clears the cell's own 4px margin so the tint hugs
> the thumbnail rather than the grid track — this is what stops cells merging),
> and `color: inherit` so filenames keep their normal label colour. Focus keeps a
> distinct ring, since it must stay findable inside a selection. Hover left to
> Adwaita.
>
> CSS cannot be verified headlessly — GTK parses it at runtime and skips
> malformed rules with a `Gtk-WARNING`. If the slab persists, check the log for one.

> **NOT fixed — measured 2026-07-21, third attempt made.** Pixel-sampled the
> 10:19 screenshot: the selected cell is **uniform solid accent (46,179,152)**
> — a 16% wash over that dark background could not exceed ~(70,80,70). Two
> facts narrow the cause: the `margin: 16px` rule from the *same file* visibly
> applies (tile gaps measure ~38px ≈ 2×16 + Adwaita's 3px padding), so the
> provider is installed and `gridview > child` matches; and the logs carry no
> CSS parse warning. So only the `:selected` declarations lose — prime suspect
> is the `color-mix(var(--accent-bg-color)…)` syntax failing at *compute* time
> (silent, unlike parse failures). Rewritten to the conservative
> `background: alpha(@accent_bg_color, 0.16)` (shorthand also clears any theme
> background-image) + `border-radius: 9px` + `color: inherit`. Verify by eye
> after a rebuild; if STILL solid, next step is `GTK_DEBUG=interactive` and
> reading the child node's computed style — stop guessing from screenshots.

### V-20 · A collection view doesn't refresh when it gains members · `CONFIRMED` · **FIXED — verified in use** (user, 2026-10-05: works, has for a while)

Dropping onto the catalog you are currently viewing wrote to the index but left
the grid alone — the images only appeared after navigating away and back. A
collection view is a snapshot built by `open_collection()`; `CollectionsChanged`
only refreshed the **sidebar list**, never the grid.

> **Fixed 2026-07-20.** `CollectionsChanged` now carries `gained: Option<i64>`,
> set only by `AddToCatalog`. If the catalog that gained members is the one on
> screen, the grid reloads.
>
> Removals deliberately do *not* set it: `remove_selection_from_catalog` already
> drops those rows from the grid, so reloading would re-query the whole collection
> to learn what the UI knows — and discard the scroll position doing it. Dropping
> into catalog B while viewing catalog A correctly leaves A alone.

### V-08 · Nautilus → Collection never wired · `CONFIRMED` · **FIXED**

> **2026-07-20, two rounds.** First fix declared both `FileList` and `String` on
> the catalog row, so external drops reached the handler. The probe then showed
> `VDBG-DROP payload=files items=0` — accepted, but nothing resolved, because
> resolution matched on **path** and the dropped real path does not match the
> portal path the file was indexed under (see V-19).
>
> Second fix resolves on **content hash**: path lookup first, and any miss falls
> back to hashing the file and checking whether the index holds that content under
> another path. Whole-file I/O, so it runs off the main thread via
> `spawn_blocking` — a large drop cannot freeze the UI.
>
> Verified against the live index on the exact failing case
> (`~/Inkscape_Projects/Screenshot from 2024-12-20 10-39-44.svg`, indexed only
> under `/run/user/1000/doc/…`): `path_hit=false`, hash `55ca8ba74b42…` matches
> the portal row, `present_rows=1`. Path-only resolution returned nothing;
> hash resolution finds it.


`window.rs:2242`: `gtk::DropTarget::new(String::static_type(), COPY)` — accepts
`String` only. Nautilus delivers `GdkFileList` / `text/uri-list`, so the type never
matches and the handler is never called.

The "+" cursor is not the collection accepting; it's almost certainly the
`places_scroller` FileList target (`window.rs:1323`) underneath, which accepts folder
drops for bookmarking.

Not a bug — unimplemented. Needs: accept `FileList`, resolve path → `content_hash`
via the read DB (**no such query exists yet**), then `add_to_catalog`.

### V-09 · No remove-tag flow · `CONFIRMED` · **FIXED — verified in use** (`VDBG-TAG op=remove name="crystal"`)

> **2026-07-20.** Landed as a **Tags group in the viewer's properties card**
> rather than a modifier-click in the grid popover, which draws a cleaner split:
> the popover tags a **selection** (bulk), the card shows **one image** — the
> context where removal is the obvious affordance. An "Add a tag" entry row plus
> a chip cloud; each chip is a pill with an × that removes that tag.
>
> Cheap because the viewer already held `annotator` and `read_db` for the
> rating/comment rows. Chips update **optimistically** — writes queue on the
> writer thread, so re-reading the index immediately would show the pre-edit
> state and flicker. If the writer is gone the chip is not added at all.


`Annotator::tag(name, hashes, add)` already takes an `add: bool` and the worker
handles `false` → `db.remove_tag(...)`. The UI only ever passes `true`
(`apply_tag_to_selection` hardcodes it). Backend is done; only UI is missing.

### V-10 · Tagging / DnD "go stale after a folder change" · `OBSERVED`, cause not confirmed

May be fully explained by V-04 + V-05 rather than being a distinct defect. Do not
fix speculatively — re-test once V-03 instrumentation lands.

### V-11 · No global search · `OBSERVED` · **PARTLY FIXED** — fuzzy find by name + path shipped

> **2026-07-24.** Fuzzy quick-find in the filter bar: cut 1 matches names
> (`adb3409`), cut 2 ranks by score and matches the path too (`a790697`). Search
> by tag / comment / EXIF is still open — the rest of this entry stands.

Originally: only rating + single-tag filter. Wants filename / path / tag / comment / EXIF.
Engine has a `Query` struct to extend. FTS5 if it needs to scale.

### V-12 · Sort lacks Date Taken and Rating · `OBSERVED` · **FIXED** — Rating 2026-07-20; Date Taken later in `c4d62d8` (re-sorts once enrichment stamps it)

> **2026-07-20.** Rating sort added — `rating()` was already on `ImageObject` and
> already stamped at folder-open, so it cost one match arm and one menu entry.
> Note it sorts **highest-first on the Ascending setting**: "sort by rating" means
> the best work at the top, and nobody wants unrated images first.
>
> **Date Taken deliberately not done.** It looks like a peer of Rating but isn't:
> `date_taken` is populated by background *enrichment*, so on a large library the
> column is mostly NULL until enrichment catches up and the sort would silently
> produce near-random order. The groundwork was anticipated —
> `Indexer::start_enrichment(on_done)` is documented as "used to refresh a
> metadata sort once the columns it reads are populated" — and both call sites
> currently pass `|| {}`. Doing it properly means stamping `date_taken` onto
> `ImageObject`, extending `ratings_under`, and wiring that callback to re-sort.

`date_taken` is already indexed (`idx_files_date`), so Date Taken is close to free.

### V-13 · No Clear / Home button · `OBSERVED` · **FIXED — verified in use** (user, 2026-10-05: works, has for a while)

> **2026-07-20.** `home_button` (`go-home-symbolic`) beside Back/Forward,
> insensitive until something is open. There was no route back to "No Folder
> Open" short of restarting — every gesture in the app moves *between* locations.
> `clear_viewport()` also clears history: leaving Back armed to re-enter the
> folder you just closed makes the close read as not having worked.

No way back to the initial "No Folder Open" state without restarting.

### V-14 · Collection polish · `OBSERVED`

Manual reorder within a collection; collection thumbnails in the sidebar.
*(Bulk remove from a collection has since shipped — `remove_selection_from_catalog`; V-01 is fixed.)*

### V-27 · Sidebar underuses its space; tags need discoverability · `OBSERVED` (user, 2026-07-23)

> **User note, down-the-line — captured during soak, not scheduled. Don't fix
> speculatively.** The Folders **tree** in the sidebar feels **bare** — it reads
> more like it belongs in a card than earning its own top-level slot. The idea:
> give that space to **Tags** — a browsable Tags section in the sidebar as a fast
> way to *discover* existing tags. Today the only route to tags is the **Tag
> button**, which the user thinks **needs more work**: it *adds* tags fine, but
> discoverability of what tags already exist is weak. So tags-in-the-sidebar may
> be the better use of the space; the tree is "ok… but bare."

Two threads, related: (1) the sidebar layout — the folder tree may want to be a
card, freeing its slot; (2) tag UX — surfacing existing tags for browse/filter,
not just the add-flow on the Tag button. Touches the shared sidebar (folders /
collections / bookmarks) and relates to [tag UX: V-09 remove-tag, V-11 filter].

---

### V-29 · The window cannot be tiled left/right — fullscreen works · `MEASURED` (2026-08-01, Wayland protocol A/B) · **FIXED — verified in use** (user, 2026-10-05: half-screen tiling works, has for a while)

Reported in use (user, 2026-08-01): snapping to the left/right half of the
screen does nothing; fullscreen is fine. It matters because half-screen tiling
is how you drag-and-drop between Vitrine and a file manager.

A compositor will not tile a window whose **minimum** width exceeds the
half-tile it is asked to occupy — it refuses silently, so Super+←/→ and
drag-to-edge appear dead. Fullscreen is unaffected because it ignores minimum
sizes. That asymmetry *is* the diagnosis.

Measured off the Wayland protocol (`WAYLAND_DEBUG=1`, reading
`xdg_toplevel.set_min_size`), 1920px screen → 960px half-tile:

| build | `set_min_size` | tiles at 960? |
|---|---|---|
| installed 0.2.0 (shipped) | **1021 × 240** | no — 61px over |
| after this fix | **360 × 240** | yes |

Two causes, both in `data/ui/window.blp`, and both invisible in a diff:

1. **No `Adw.Breakpoint` anywhere in the file.** An `AdwNavigationSplitView`
   never collapses without one, so `min-sidebar-width` (180, the default — the
   blp only sets *max*) is permanently added to the window's minimum.
2. **`width-request: 240` on `search_entry`**, added by `adb3409` (V-11 cut 1,
   2026-07-24 01:39). `GtkRevealer`'s slide-down transition collapses **height
   only**, so the hidden filter bar still imposes its full width — that one
   property cost **+254px** of window minimum against **184px** of headroom.

**Why it looked sudden.** It broke on 2026-07-24 and surfaced ~a week later.
A running window keeps the size constraints of the binary it started from, and
the user had not logged out in days — the successfully-tiled window was a
process from before the 2026-07-25 rebuild. The logout swapped the binary and
the regression arrived all at once. Worth remembering when triaging "it worked
yesterday": **the running app is not necessarily the installed app.**

> **Fixed 2026-08-01:** an `Adw.Breakpoint` at `max-width: 800sp` setting
> `split_view.collapsed: true` (800 keeps the uncollapsed layout above its own
> ~776px minimum), and the search entry swapped from `width-request: 240` to
> `hexpand: true` — it claims the row's slack when there is room instead of
> demanding it always. `tag_filter` gave up `hexpand` so the slack lands on the
> entry. Either change alone clears 960; together the minimum is 360px and the
> window is properly adaptive.
>
> **Guard:** `crates/vitrine-app/tests/window_min_width.rs` (in `cargo test
> --all`) asserts the breakpoint exists and that the filter bar declares no more
> than 120px of `width-request`. Both checks were confirmed to **fail** against
> the reintroduced regression before being kept. Static, so it catches a hard
> floor written into the markup — not a widget whose natural minimum is large on
> its own.
>
> **Re-test:** rebuild, **restart the app** (a running instance keeps the old
> constraints), then Super+← and Super+→. The window should take exactly half
> the screen; dragging to a screen edge should tile too.

---

## Code review, 2026-10-06 — the 0.3.2 set

From the three-part review (vault: *Vitrine - Code Review Findings - 2026-10-06*,
34 findings; the rest are scheduled in `ROADMAP.md` §5). Each was traced in the
code; numbers come from a read-only snapshot of the real index.

### V-32 · Save in place moved annotations off a hash that duplicates still share · `CONFIRMED` · **FIXED (untested)**

`rekey_annotations` moved ratings/comments/tags/collection membership from the
old hash to the new with four `UPDATE OR REPLACE`s, no transaction. 53,371 hashes
have more than one present row, so any duplicate lost its annotations; an error
midway left tags moved but ratings not. Its orientation/crop `DELETE`s also
passed two parameters for one placeholder, so every Save logged
`InvalidParameterCount` and never cleared them.
> **Fixed:** one `BEGIN IMMEDIATE` transaction with rollback; if another present
> row (not the saved path) still holds the old hash, annotations are **copied**,
> otherwise moved; orientation/crop cleared only when nothing else uses the old
> hash. Save passes the saved path through the writer, and toasts if the writer
> isn't running. Tests: move, copy-with-duplicate, failure leaves nothing changed.

### V-33 · Save wrote PNG bytes under other extensions and dropped metadata silently · `CONFIRMED` · **FIXED (untested)**

`encode_baked` knew jpeg/png; everything else fell into the PNG arm, so Save on
`.avif/.webp/.heic/.jxl` wrote PNG bytes under the original name. All saves drop
EXIF/XMP/ICC and the dialog didn't say so.
> **Fixed:** the encoder refuses unsupported targets; Save in place only for
> jpg/png (insensitive with a tooltip otherwise); Save As suggests a matching
> name and refuses unsupported extensions with a toast; the confirm dialog adds
> "Embedded metadata (camera, date taken, GPS, colour profile) will not be kept."

### V-34 · Save As onto the original applied the edit twice · `CONFIRMED` · **FIXED (untested)**

No `dest == source` check: a non-atomic write, no rekey, instructions not
cleared. Write failures were only a `g_warning`.
> **Fixed:** the source (same GFile, canonical path, or device+inode; portal
> paths resolved through `user.document-portal.host-path`) routes to Save in
> place. Both paths write atomically via `gio::File::replace_contents` and toast
> on failure. Save in place now evicts every cache key in the image's edit
> history (the old eviction missed edit-suffixed keys). *Portal case unverified.*

### V-35 · Text dragged onto a catalog became a phantom member · `CONFIRMED` · **FIXED (untested)**

The catalog row accepted any `String`; browser text was inserted as a "hash"
and toasted "Added 1 image".
> **Fixed:** a drop is accepted only if it is a well-formed hash that the index
> or a grid item holds; otherwise refused silently.

### V-36 · A failed scan left "Indexing…" up for the rest of the session · `CONFIRMED` · **FIXED (untested)**

Any `?` in `scan()` returned before `Finished`.
> **Fixed:** `scan()` wraps the body and always sends `Finished` with the count
> actually written. Reconcile runs once before the file loop, so a failed scan
> can't mark files missing from partial results. Tests force failures with a
> SQLite trigger.

### V-37 · A hung Lua sort could freeze the main thread · `CONFIRMED` · **FIXED**

`sort_key` held the provider lock across the Lua call; a long C call can't be
interrupted by the instruction hook, and the main thread then blocked on the
next `providers()`.
> **Fixed:** the key `Function` is cloned and the lock dropped before calling.
> A test parks a key and proves `providers()` still returns (fails if the lock
> is held).

### V-38 · Viewer: Undo/Redo followed the last edited image; corrupt neighbours re-decoded · `CONFIRMED` · **FIXED (untested)**

> **Fixed:** `show_position` syncs history buttons; a failed neighbour decode is
> marked failed and skipped by prefetch.

### V-39 · Main-thread and writer queries that scaled with the library · `MEASURED` (snapshot, 432k rows) · **FIXED**

| | Before | After |
|---|---|---|
| Collection counts (`list_collections`, every Delete and drop) | materialised every member row | `count(*)` in SQL |
| Ratings when opening a tag/collection | one query per image | one joined query |
| `rating_min` predicate | 173–176 ms (`SCAN files`) | 0.1–0.4 ms (`IN (…)`) |
| `paths_needing_enrichment`, per 64-file batch | 73–80 ms (`SCAN files`) | 0.03 ms (partial index, schema v6) |


## 0.4 — the index knows "offline" (2026-10-09)

The rest of the review's 0.4 set (`ROADMAP.md` §5), plus what turned up while
fixing it. Numbers come from a read-only copy of the real index (432,534 rows).
All are in `main`; none is released yet.

### V-40 · An unreachable file got the never-retry 0×0 sentinel · `CONFIRMED` · **FIXED (untested)**

Review #1/#4. An unplugged drive or a lapsed portal grant at enrichment time was
treated like a broken file: 0×0, never retried. Snapshot: 63,476 present rows at
0×0, 63,439 of them portal paths.
> **Fixed (schema v7):** enrichment now returns `Enriched` / `Undecodable` /
> `Unreachable`. Unreachable rows keep `width IS NULL` and get
> `files.unreachable_at`; they leave the queue (`idx_files_unenriched` excludes
> them) until a walk lists the file again. A one-time step
> (`maintenance.enrichment-sentinels-requeued.v1`, writer thread, 0.65 s on the
> snapshot) triaged every 0×0 row with one `open` check: all 63,915 were
> unreachable and are parked. Nothing deleted or marked missing.
> Every launch also re-parks rows that a pre-0.4 build re-sentinelled
> (the dev build and the installed app share one index).

### V-41 · A missing file back unchanged was re-hashed from scratch · `CONFIRMED` · **FIXED (untested)**

Review #5. `classify` called every `missing=1` row `Modified`, so a replugged
drive re-hashed its subtree and lost date/camera until re-enriched.
> **Fixed:** a `Reappeared` change clears `missing` and keeps hash and
> enrichment when size and mtime match.

### V-42 · An unmounted drive inside a root read as an emptied folder · `PLAUSIBLE` · **FIXED (untested)**

Review #6. Only the scan root had an "unreadable" guard.
> **Fixed:** the walk records mount points it crosses (`mount_points` table) and
> unreadable directories. Reconcile holds back rows under an unavailable root, an
> unreadable directory, a known mount point that now looks absent, or a mount
> showing a different disk. A plain folder emptied by the owner still reconciles
> as before (decided 2026-10-09: files get moved around a lot, and with V-41 a
> wrong "missing" is cheap to undo). A drive never seen mounted by 0.4 can be
> marked missing once.

### V-43 · Thumbnails were checked by mtime order, not equality · `CONFIRMED` · **FIXED (untested)**

Review #10/#18. A source restored with an older mtime kept a stale thumbnail in
every URI tier; thumbnails were written straight to their final name.
> **Fixed:** `Thumb::MTime`, `Thumb::Size` and `Thumb::URI` are read from the PNG
> header chunks and compared as GLib does (`thumbnail-verify.c`); ordering is the
> fallback only when the chunk is absent. Writes go to a hidden temp and are
> renamed. Cost ~0.1 µs per cache hit.

### V-44 · A file edited elsewhere under the same name showed its old thumbnail · `CONFIRMED` · **FIXED (untested)**

Review #11/#19. RAM key and content tier ignored the file's current mtime; Save in
place left the item's mtime stale.
> **Fixed:** RAM key is `uri@mtime#px`; the index hash is stamped only when the
> row's (size, mtime) match the file's, so a changed file skips the content tier
> until the scan re-hashes it. Visible: such a file shows no stars or tags, and
> can't be dragged, for those few seconds. Save updates the item's mtime and size.

### V-45 · Navigation races and the viewer left over a new location · `CONFIRMED` · **FIXED**

Review #12/#13. Two folder loads in flight: the last to finish won. Opening a tag or
collection under the viewer didn't pop it.
> **Fixed:** `begin_navigation()` pops the viewer and bumps a load generation;
> `populate` drops stale results. Verified headless (1,500-image folder then a
> 1-image folder; fails without the fix). A catalog gaining members while its
> image is in the viewer appends them in place instead.

### V-46 · Revealing the filter bar reset the tag filter · `CONFIRMED` · **FIXED**

Review #14. While browsing a tag, it emptied the grid. Verified headless.

### V-47 · Any scan's end ended "indexing" · `CONFIRMED` · **FIXED (untested)**

Review #8. `Finished` carried no folder: the banner dropped while other roots
were still scanning, and each root restamped the open grid.
> **Fixed:** `Started`/`Finished` name their folder; a counter keeps the banner
> up until the last scan; restamp only when the scan covers the open folder.

### V-48 · Two connections could migrate the schema at once · `CONFIRMED` · **FIXED**

Review #15. Harmless while migrations were `IF NOT EXISTS`, fatal to the indexer
with v7's `ALTER TABLE`. `migrate` now re-reads the version under
`BEGIN IMMEDIATE`.

### V-49 · The viewer's full-size cache ignores mtime · `CONFIRMED` · **FIXED (untested)**

Found with V-44. The viewer's texture and histogram caches are keyed by
`uri + edit` only, so an image edited elsewhere while cached shows stale in the
viewer. Same fix shape as V-44.
> **Fixed 2026-11-18:** keys are `uri@mtime` + edit suffix
> (`thumbnails::view_key`); Save in place evicts under the old and the new mtime.
> Test: `view_key_changes_with_mtime_and_edit`.

### V-50 · ~264k index rows are dead portal handles · `MEASURED` · **FIXED (untested in the app) — owner chose to retire them 2026-11-18**

Every sampled `/run/user/1000/doc/…` path is ENOENT; the document store's 11,227
entries all record another portal path as their host path, so they will never
resolve. 0.4 parks the 63k unenriched ones and leaves the rest. A third of the 63k
have the same content at a real path; 332 carry annotations, which are keyed by
hash and survive any cleanup. Whether to retire them is the owner's call.
> **Retired in 0.4.0 (owner: GO, 2026-11-18).** Re-measured on a snapshot that
> day: 264,309 portal rows across 394 doc ids, **all** ENOENT from the host *and*
> from inside the sandbox (180 of the doc ids still exist in the sandbox's view,
> but empty). One-time maintenance on first launch
> (`maintenance.dead-portal-rows-retired.v1`): only while the portal mount answers;
> a row goes when its path is a portal handle that stats NotFound; a row that is
> the sole anchor of an annotation stays; dated `VACUUM INTO` backup
> (`index-backup-pre-portal-purge-*.sqlite`) first. Dry run on the copy:
> 264,107 deleted, 202 kept as sole anchors, 480,863 → 216,756 rows; every
> annotation table and every non-portal row identical before/after; ~8 s once.
> Test: `dead_portal_purge_keeps_live_real_and_sole_anchors`.

---

### V-51 · "Write Metadata Sidecars" overwrote darktable's sidecars · `CONFIRMED` (by reading the code) · **FIXED** 2026-11-27 (unreleased)

Found 2026-11-27 while reviewing the darktable-cli concept. `sidecar_path`
(`vitrine-engine/src/xmp.rs`) names the file `<full name>.xmp`, e.g.
`DSC_4127.NEF.xmp`: exactly darktable's sidecar name. `write_xmp_sidecars`
(`window.rs`, the main menu's "Write Metadata Sidecars") then writes it with a
plain `std::fs::write`, so it **replaces whatever is there without reading it**.
On RAWs the owner has edited in darktable, that destroys darktable's edit
history (`darktable:history`). Priority 1 (never lose what the user recorded),
even though it only bites when both tools are used on the same files. Not
observed in use. The same write is also non-atomic, and failures are silent.

> **Fix:** `write_sidecar` (`vitrine-engine/src/xmp.rs`) replaces a sidecar
> only when it is an untouched Vitrine packet: Vitrine's toolkit stamp and no
> namespace beyond its own four. Anything else on that path (darktable,
> digiKam, unreadable, a symlink) is left exactly as it is and counted in the
> toast: "Wrote 3 XMP sidecars · left 2 from other apps untouched". Writes go
> through a synced temp file; a new sidecar is placed with a no-replace link,
> so one that appears mid-write also survives. Failures are counted and logged.
> Skipping was chosen over merging: a merge has to rewrite another program's
> file, and darktable stores `xmp:Rating` as an attribute that a text merge
> would get wrong. Merging is a question for the darktable add-on.
> Tests: `a_darktable_sidecar_is_never_touched` and four beside it.

---

## Tier 4 — Open questions.

### V-52 · Colour tools can't read a folder opened through the file chooser · `MEASURED` · **FIXED** in 0.6.0 (2026-11-30; present in 0.5.0) — verified headless through a portal path, owner to confirm on the real folder

Reported by the owner 2026-11-30: Process → Apply on an image in a folder
outside Pictures gave "0 saved, 1 couldn't be read", with magick's `unable to
open image '/run/user/1000/doc/<id>/…/FINAL_4K_jpeg.png': No such file or
directory`. The file name is not involved; every file in such a folder fails.

**Cause.** The helper runs under `flatpak-spawn --sandbox` and is shown its
input with `--sandbox-expose-path-ro=<path>` (`helpers.rs`, `Sandboxed::argv`).
A folder picked in the file chooser is a document-portal path. The helper's
sub-sandbox has no `/run/user/<uid>/doc` (it holds only `.flatpak`,
`flatpak-info`, `p11-kit`), and Flatpak drops the expose request for such a
path without an error. Measured from the installed 0.5.0, Flatpak 1.18.4:

| Given to the helper | `~/Pictures/…` | `/run/user/1000/doc/…` |
|---|---|---|
| `--sandbox-expose-path-ro=<file>` | works | No such file |
| `--sandbox-expose-path-ro=<folder>` | works | No such file |
| `--forward-fd=3 --forward-fd=4`, `magick fd:3 … png:fd:4` | works | works (read, and write into the portal folder) |
| stdin / stdout | works | works |

**Why it shipped.** The preview works on portal folders, because it runs on a
copy in the app's own cache folder. Every automated Apply run used a real path
(`~/Pictures`, or a folder shared with `--filesystem=`), never a portal one.

**Fix.** magick is never handed a path to the user's files. The runner opens
the source and gives it to magick as standard input (`-`); magick writes into
a scratch folder in the app's own cache (`…/cache/vitrine/process-apply`, a
real path, the only thing exposed to the helper); the runner copies the
result to a hidden temp name in the destination and renames it into place, as
before. Measuring (`identify`) and the preview read standard input too.
File descriptors 3/4 (`fd:3`, `png:fd:4`) also worked, but passing them from
`std::process::Command` needs `pre_exec` (unsafe); standard input needs
nothing. All eight formats the helper reads were checked through stdin in its
sandbox (JPEG, PNG, WebP, AVIF, JPEG XL, TIFF, JP2, HEIC).

**Checks.** Engine test `magick_is_never_handed_a_path_to_the_users_files`
(every destination; fails if any argument is an absolute path outside the
scratch folder). `build-aux/headless.sh --portal DIR` opens a folder through
the document portal as the file chooser would; with the Devel build: to a new
folder, 2 of 2 saved; Replace, 2 of 2 saved with byte-identical backups in
`Originals`; a real path still works; no temp files left.

> `flatpak run --file-forwarding` is not usable from the headless script: with
> its private runtime dir Flatpak hands the app the host-side document path,
> which does not exist inside the sandbox. `--portal` exports the folder with
> `flatpak document-export` and passes the in-sandbox path instead.

### V-15 · `Adwaita-CRITICAL: Page 'Viewer' is not in the navigation stack` · `CONFIRMED` · **FIXED — verified in use** (0 CRITICAL across 4 runs)

> **Root cause found 2026-07-20.** `window.rs:2727` branched on
> `nav_view.find_page("viewer")`, but `find_page()` also resolves pages the view
> merely holds a reference to — not only those on the stack. After the viewer was
> popped (which `load_folder` does deliberately when a folder is opened from the
> viewer), `find_page` still found it, so the `else` branch fired `pop_to_tag()`
> for a page that was not there. That is why the CRITICAL clustered around
> folder switching.
>
> Replaced with `nav_stack_contains()`, which walks the actual navigation stack —
> the only thing `pop_to_tag()` consults. The Duplicates page carried the
> identical latent bug and was fixed with it.


Recurs across several runs (23:00–23:11 cluster). Navigation state is getting out of
sync with the nav view. Unrelated to the above as far as I can tell, but it is a
real state bug and worth its own look — nav-state corruption is a plausible
contributor to "after a while, things stop behaving."

### V-16 · The instrumentation cannot see any of Tier 0–1 · `CONFIRMED` · **FIXED**

> **Fixed 2026-07-20.** Four probes added — `VDBG-WRITE`, `VDBG-TAG`, `VDBG-DROP`,
> `VDBG-DRAG` — plus `build-aux/debug-run.sh --interact`, which suppresses the
> fill probes (63,065 `FILMBIND` lines last run) so interaction is readable. The
> run summary now reports dropped writes, peak writer queue, drags refused for a
> missing hash, and drops that resolved nothing, and warns explicitly on a dropped
> write or a queue over 100.


Probe inventory across all 92,375 log lines:

```
VDBG-FILMBIND  63065     VDBG           3552
VDBG-FILL      11767     VDBG-FILM      2296
VDBG-GRIDFILL   9648     VDBG-VIEWER    2038
```

All frame/decode shaped. Zero probes on drag, drop, tag, or DB. `grep -i
"tag\|drag\|drop"` returns nothing. These bugs are invisible by construction — no
amount of re-running the current build will surface them.

Two metric corrections for future reading:
- **`frame_max` is misleading.** The 22,490ms value at line 5142 has `stall=3ms` —
  that is idle gap between redraws, not lag. Read `stall`.
- **`cache_hit=0%` is not a bug.** Those runs used `--cold`, which sets
  `VITRINE_NOCACHE=1` and skips cache reads by design.

---

## Standing design constraint

Keep the Rust core lean; push custom logic (advanced sorts, batch ops) to an
extension layer rather than growing core. This argues against absorbing V-11/V-12
wholesale into `vitrine-engine` — worth deciding the seam before building them.

---

## Decision — 2026-07-20: V-19 deferred, Find Duplicates marked Experimental

**Status: V-19 is no longer critical. Relaxed by agreement.** Recorded verbatim
so the reasoning survives, including the parts still outstanding.

### Assistant position

I agree with you, with one split.

You're right that V-19's structural fix can wait. Nothing daily depends on it now
— tag counts are correct, drops resolve, browsing is fine. A day of ashpd +
host_path + migration buys correctness we're not currently bleeding from. Defer
it.

You're also right that Find Duplicates needs deep testing and that a lot of it is
user logic. Deciding what counts as a duplicate — byte-identical? visually
similar? keep which copy? — is a product judgement I shouldn't make for you, and
it needs your eyes on real results.

But I'd separate three things that are currently sitting in one bucket:

1. **What counts as a duplicate** — genuinely your call, genuinely needs testing.
   Defer, agreed.

2. **"This pair is the same file"** — not a judgement call. A pair where one path
   is `/run/user/*/doc/…` and the other isn't is one file listed against itself.
   That's wrong under any definition of duplicate you might land on. Excluding it
   is a path-prefix check — no host_path, no ashpd, no V-19. Maybe 30 minutes, and
   it cuts a large slice off the 41,727 before you ever start the deep testing.

3. **One click, no confirmation, no undo** — independent of both. A destructive
   action with no confirm step, fed by a list we know is noisy right now.

### User position

Find Duplicates is **Experimental (UI/UX)**. Its usefulness depends on the
*address/location* being part of the presentation — a genuine duplicate implies
the user is storing the same set of images in different places, which the portal
does not fully capture (the file chooser lets them traverse the filesystem to
reach images by other routes). The more it is examined, the less important it
looks for the app *presently*. Deprioritised.

### Still open

Items 2 and 3 above are **not done** and are not blocked by V-19. They stay on
the backlog: the same-file guard is a path-prefix check, and `trash_duplicate_others`
still trashes on click with no confirmation.

> **Update 2026-07-21 — items 2 and 3 are DONE (`c4d62d8`), the paragraph above
> is stale.** The same-file guard shipped as `prefer_durable_paths` applied in
> `into_clusters` (`dedup.rs:177`), with tests for the portal-alias,
> genuine-duplicate and portal-only cases. The confirmation shipped as
> `confirm_trash_duplicates` (`window.rs:2328`). Item 1 — what counts as a
> duplicate — remains deferred by choice, along with the V-19 structural fix
> (`host_path` via ashpd + migration).
>
> **Verification queue — both run 2026-07-21, both answered** (details in the
> V-19 update block above):
>
> 1. **Trash on a portal path** → outcome (b): fails without reaching the real
>    file, and the failure is effectively silent. Portal/portal false pairs
>    cannot delete real bytes; the honesty bug is now **V-22**.
> 2. **Doc-ID stability across sessions** → reused (same id across a fresh
>    session and fresh chooser grant, row count flat). No leak; V-19 deferral
>    stands. As a bonus the same test caught V-04 live — see its 2026-07-21
>    update.


---

## Open at end of session — 2026-07-21

Two things unresolved, recorded so the next session doesn't re-derive them.

**1. `eb0a701` is untested.** Progressive stamping during a scan worked (four
successful tags mid-scan), but the first attempt at it froze the UI: seven
consecutive seconds of ~2.3s stalls, because it called `restamp_store()`, which
re-filters and re-sorts the whole store. Replaced with `stamp_pending_items()`.
**The number to check on the next run is the worst main-loop stall** — it should
be back under ~300ms during indexing. The DB was never the cost (`ratings_under`
over 27,090 rows = 30ms); model invalidation and per-item property notifications
were.

> **VERIFIED 2026-07-21** from the 10:00 log, which ran through the entire
> ~11-minute launch rescan: worst stall **535ms** (once, at t≈457s), next worst
> 368/363ms — both at `fps=0` (window idle/unfocused), everything else under
> ~300ms. Against the pre-fix signature of seven *consecutive* ~2,300ms stalls,
> progressive stamping is confirmed cheap. Closed.

**2. `items=0` returned at t=221s–232s** in the 2026-07-21 00:06 run, five
attempts, well before the stall cluster at t=402s — so it is *not* the freeze.
Most likely a move to another unindexed folder, but unconfirmed. The message text
distinguishes the causes: "Still indexing this folder…" means a scan is in
flight; "Select one or more indexed images to…" means no scan is running and the
items genuinely have no hash. Ask which one appeared.

> **Update 2026-07-21:** likely explained by V-04 head-of-line — a folder opened
> while the launch roots rescan holds the worker gets no hashes stamped for
> minutes (measured: a 2-file scan queued ~5 min). See the V-04 update of
> 2026-07-21.

**Not touched by choice:** Find Duplicates has no scope at all — both entry
points pass `Query::default()`, i.e. the whole library, always. `Query.under`
exists and is indexed, so scoping it is one field. The owner's position, which
settles the design: duplicates are meaningful *within* the drive you are on or a
drive you deliberately chose to compare; copies across backup volumes are a 1-2-3
backup, not waste. Anything cleverer (volume awareness, intent) belongs in the
extension layer, not the core.

> **Done 2026-07-21.** `exact_duplicates`/`near_duplicates` take
> `under: Option<&str>`; `show_duplicates` captures the open folder at entry
> (mode switches keep the scope; no folder = whole library), and the page
> header's subtitle names the scope ("in ~/…" — portal doc prefixes stripped
> for display by `scope_display`). Regression test:
> `dedup::tests::scoping_limits_the_scan_to_one_subtree`. Written up, with the
> whole portal/dedup arc, in `docs/duplicates-that-arent.html`.

---

## Verification pass — 2026-07-21 (afternoon)

**Log-reading trap, newly recorded: `debug-run.sh` runs the *installed*
flatpak, not the working tree.** It never builds. Every "FIXED (untested)"
item stays untestable until `flatpak-builder --user --install --force-clean
build-dir build-aux/io.github.superuser_miguel.Vitrine.yml` is re-run. The
10:00/10:17 sessions ran the 00:25 install — current CSS was in (verified by
extracting `style.css` from the installed gresource), but nothing committed
later that day was.

Closed this pass, from existing evidence: **eb0a701 VERIFIED** (worst stall
535ms across the full launch rescan, vs seven consecutive ~2.3s before);
**V-21 measured NOT fixed** (solid accent by pixel sample; third attempt
landed, see entry); **V-04 FIXED (untested)** — user-priority queue +
in-scan checkpoints, probe `VDBG-SCANYIELD`, see entry.

> **Checklist run 2026-07-21, 12:16 session (rebuilt install, 684s, ~1,230
> decodes, warm mode) — all green per the user, log concurs.**
>
> - **Health:** zero CRITICAL / panic / Gtk-WARNING; worst stall **153ms**
>   across a session with edits, drags, catalog ops and deletes (eb0a701
>   double-confirmed); 23/23 writes accepted, peak writer queue **1** — writes
>   at t=183–189s (minutes into the session, while the launch rescan would
>   still be running) landed with `queued=0/1`, which is the checkpoint drain
>   doing its job (pre-fix they'd have stacked behind the scan).
> - **V-04:** write-half **verified** by the queue numbers above. The
>   `VDBG-SCANYIELD` count was 0 — no *nested* preemption was exercised; note
>   the probe undercounts by design: a user scan arriving *between* root
>   rescans is served front-of-queue without a SCANYIELD line. The nested path
>   still wants one deliberate test: open a never-indexed folder within the
>   first minutes after launch.
> - **Folder row: verified in use** — both exits (browse-in-grid, Nautilus
>   launch) confirmed by the user.
> - **V-21 / V-22 / select-all / delete: verified in use** per the user
>   ("select all works, delete works, everything smooth"); drag→drop→catalog
>   round-trips healthy in the probes (`hash=true`, `items=1/2`,
>   `remove_from_catalog` ops landing).
>
> Remaining untested: the V-04 nested-preemption path (above) and a portal
> sacrifice-file re-test to see V-22's error toast with its exact wording.

**In-app checklist for the next run (rebuild + reinstall FIRST):**

1. **V-04:** launch (roots rescan starts), immediately open a small
   never-indexed folder via the chooser → its images should be taggable
   within seconds; summary line "scans preempted" ≥ 1.
2. **V-22:** portal sacrifice test again → expect an error toast only, file
   stays in grid, no `missing` stamp (`sqlite3` check).
3. **V-21:** select several adjacent images → discrete rounded tiles with a
   light wash, not a merged slab. If still solid: `GTK_DEBUG=interactive`.
4. **Dedup scope:** open a folder → Find Duplicates → header reads "in ~/…"
   and results stay inside it; no folder → "whole library".
5. **Folder row:** viewer → Properties → Folder shows the friendly path;
   row click browses the folder; suffix button opens Files (try a
   portal-opened folder too).
6. **eb0a701 regression watch:** worst stall during indexing stays ≲ 500ms.
