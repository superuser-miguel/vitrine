//! The batch runner for helper tools (colour-tools groundwork G6), with no UI.
//!
//! A [`Job`] is a list of files, the `magick` arguments of a recipe, where the
//! results go and in what format. [`run`] works through it a few files at a time
//! off the caller's thread and returns one [`Outcome`] per file, in input order:
//!
//! - **Nothing is ever half-written.** `magick` writes to a hidden temp name in
//!   the destination folder; only a finished, non-empty file is renamed into place.
//! - **Cancel** stops *starting* files: the ones running finish, the rest report
//!   [`Outcome::Cancelled`], and no temp file is left behind.
//! - **Replace** copies each original into a backup folder before anything else
//!   touches it, then renames the result over the original.
//! - Every outcome carries the old and new content hash, so the app's index
//!   writer can rescan and, on Replace, carry tags and ratings over with
//!   [`Db::rekey_annotations_from`](crate::Db::rekey_annotations_from), exactly as
//!   Save does. The runner never touches the database itself (one writer, PLAN §2).
//!
//! How `magick` is started is the caller's business ([`Spawn`]): the tests run the
//! host binary, the app wraps it in `flatpak-spawn --sandbox`.
//!
//! **`magick` is never handed a path to one of the user's files** (V-52). A
//! folder picked in the file chooser is a document-portal path, which a helper's
//! sub-sandbox cannot see and Flatpak will not expose to it, silently. So the
//! runner opens the source itself and gives it to magick as standard input, has
//! magick write into a scratch folder of the caller's ([`Job::scratch`], a real
//! path), and then copies the result into the destination itself.

use crate::hash::blake3_file;
use crate::magick::edit_args;
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

/// Where results are written.
#[derive(Clone, Debug, PartialEq)]
pub enum Destination {
    /// All results in one folder, under their original names (recommended).
    Folder(PathBuf),
    /// Next to each original: `beach.jpg` → `beach<suffix>.jpg`.
    Beside { suffix: String },
    /// Over each original. A byte copy of every original is kept first.
    Replace { backups: Backups },
}

/// Where Replace keeps the originals.
#[derive(Clone, Debug, PartialEq)]
pub enum Backups {
    /// In an `Originals` folder next to each original (the owner's choice,
    /// 2026-11-27: easy to find, easy to delete, one per source folder).
    /// The next rescan indexes them like any other file.
    Beside,
    /// All in one folder the user picked.
    In(PathBuf),
}

/// The folder [`Backups::Beside`] uses inside each original's folder.
pub const BACKUP_FOLDER: &str = "Originals";

/// Output format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Keep,
    Jpeg,
    Png,
    Webp,
    Avif,
    Jxl,
}

impl Format {
    fn ext(self, source_ext: &str) -> &str {
        match self {
            Format::Keep => source_ext,
            Format::Jpeg => "jpg",
            Format::Png => "png",
            Format::Webp => "webp",
            Format::Avif => "avif",
            Format::Jxl => "jxl",
        }
    }
}

/// One file to process, with the edit instructions Vitrine stores for it.
#[derive(Clone, Debug)]
pub struct Item {
    pub source: PathBuf,
    /// The source's content hash (empty if unknown); handed back in the outcome.
    pub content_hash: String,
    /// User orientation 1–8 (1 = none).
    pub orientation: i64,
    pub crop: Option<(f64, f64, f64, f64)>,
}

#[derive(Clone, Debug)]
pub struct Job {
    pub items: Vec<Item>,
    /// The recipe's own arguments, applied after rotations and crops.
    pub recipe: Vec<String>,
    pub destination: Destination,
    pub format: Format,
    /// Apply the stored rotations and crops first (PLAN: on by default).
    pub include_edits: bool,
    /// Keep camera details (EXIF etc.); off = `-strip`.
    pub keep_metadata: bool,
    /// Files processed at once (the wireframe: two).
    pub workers: usize,
    /// A folder of the caller's own that magick may write (the app's cache):
    /// each result is written here first and then copied into the destination.
    pub scratch: PathBuf,
}

/// What happened to one file.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    Done {
        source: PathBuf,
        output: PathBuf,
        old_hash: String,
        /// `None` if the result is on disk but couldn't be read back just now.
        new_hash: Option<String>,
        /// Replace only: where the original's bytes were kept.
        backup: Option<PathBuf>,
    },
    /// The source isn't an image magick could read (or is missing).
    CouldntRead { source: PathBuf, reason: String },
    /// Read fine, but the result couldn't be written or kept.
    CouldntWrite { source: PathBuf, reason: String },
    /// Not started: the job was cancelled first.
    Cancelled { source: PathBuf },
}

impl Outcome {
    pub fn source(&self) -> &Path {
        match self {
            Outcome::Done { source, .. }
            | Outcome::CouldntRead { source, .. }
            | Outcome::CouldntWrite { source, .. }
            | Outcome::Cancelled { source } => source,
        }
    }
}

/// How to start `magick`. `args` is everything after the program name.
pub trait Spawn: Sync {
    /// The picture to read arrives on the command's standard input (`-` in
    /// `args`), never as a path. `writable`, if any, is the one folder magick
    /// writes into; a sandboxing spawner exposes that and nothing else.
    fn command(&self, args: &[OsString], writable: Option<&Path>) -> Command;
}

/// Run a `magick` binary directly (tests, or a host without Flatpak).
pub struct Direct(pub PathBuf);

impl Spawn for Direct {
    fn command(&self, args: &[OsString], _writable: Option<&Path>) -> Command {
        let mut c = Command::new(&self.0);
        c.args(args);
        c
    }
}

const TEMP_PREFIX: &str = ".vitrine-partial-";

/// magick's name for "read the picture from standard input".
const STDIN: &str = "-";

/// Is `name` one of the runner's temp files (for cleanup and for scans to skip)?
pub fn is_temp_name(name: &str) -> bool {
    name.starts_with(TEMP_PREFIX)
}

fn split_name(path: &Path) -> (String, String) {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = path
        .extension()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    (stem, ext)
}

/// Reserve a free name `stem.ext`, `stem-2.ext`, … in `dir`, against the disk and
/// against names already handed out in this job (two `IMG_1.jpg` from different
/// folders into one destination).
fn free_name(
    dir: &Path,
    stem: &str,
    ext: &str,
    taken: &Mutex<HashSet<PathBuf>>,
    allow: Option<&Path>,
) -> PathBuf {
    let mut taken = taken.lock().unwrap();
    for n in 1.. {
        let name = if n == 1 {
            format!("{stem}.{ext}")
        } else {
            format!("{stem}-{n}.{ext}")
        };
        let p = dir.join(name);
        let mine = allow == Some(p.as_path());
        if !taken.contains(&p) && (mine || !p.exists()) {
            taken.insert(p.clone());
            return p;
        }
    }
    unreachable!()
}

/// The display size glycin would show: magick's size, sides swapped for EXIF 5–8.
fn display_size(spawn: &dyn Spawn, source: &Path) -> Result<(u32, u32), String> {
    let args: Vec<OsString> = vec![
        "identify".into(),
        "-format".into(),
        "%w %h %[orientation]\\n".into(),
        STDIN.into(),
    ];
    let file = File::open(source).map_err(|e| format!("couldn't open it: {e}"))?;
    let out = spawn
        .command(&args, None) // measuring only: nothing writable
        .stdin(Stdio::from(file))
        .output()
        .map_err(|e| format!("couldn't start magick: {e}"))?;
    if !out.status.success() {
        return Err(first_line(&out.stderr));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut it = text.lines().next().unwrap_or("").split_whitespace();
    let (w, h): (u32, u32) = match (
        it.next().and_then(|v| v.parse().ok()),
        it.next().and_then(|v| v.parse().ok()),
    ) {
        (Some(w), Some(h)) => (w, h),
        _ => return Err("no size reported".into()),
    };
    let turned = matches!(
        it.next(),
        Some("LeftTop" | "RightTop" | "RightBottom" | "LeftBottom")
    );
    Ok(if turned { (h, w) } else { (w, h) })
}

fn first_line(stderr: &[u8]) -> String {
    let s = String::from_utf8_lossy(stderr);
    // magick's own lines read "magick: <reason> `file' @ error/…" (or "identify: …").
    // Prefer those: run through Flatpak, stderr can start with Flatpak's notices
    // ("F: Not sharing …"), which once got reported as the reason.
    let lines: Vec<&str> = s.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let line = lines
        .iter()
        .find(|l| l.starts_with("magick:") || l.starts_with("identify:"))
        .or_else(|| {
            lines
                .iter()
                .find(|l| !(l.starts_with("F: ") || l.starts_with("W: ")))
        })
        .copied()
        .unwrap_or("magick failed");
    let line = line
        .strip_prefix("magick:")
        .or_else(|| line.strip_prefix("identify:"))
        .unwrap_or(line)
        .trim();
    line.split(" `").next().unwrap_or(line).to_string()
}

/// Run a recipe once for the Process view's preview: `magick - <recipe…>
/// <output>` with `input` on standard input, nothing else. `input` is the small copy the view already shows
/// (the stored rotation and crop are in its pixels), so no geometry is added.
/// `output` must be a `.png` in a folder the spawner may write; it is written
/// with fast compression, which changes the file's size and never its pixels.
///
/// Blocks until magick ends. `Err` carries magick's own reason, as the batch
/// runner reports it; the output is accepted only if it is on the real disk
/// and non-empty (a sandboxed write to an unexposed path exits 0 into nowhere).
pub fn preview(
    spawn: &dyn Spawn,
    input: &Path,
    recipe: &[String],
    output: &Path,
) -> Result<(), String> {
    let mut args: Vec<OsString> = vec![STDIN.into()];
    args.extend(recipe.iter().map(OsString::from));
    args.push("-define".into());
    args.push("png:compression-level=1".into());
    args.push(output.as_os_str().into());
    let _ = std::fs::remove_file(output);
    let file = File::open(input).map_err(|e| format!("couldn't open the preview copy: {e}"))?;
    let out = spawn
        .command(&args, output.parent())
        .stdin(Stdio::from(file))
        .output()
        .map_err(|e| format!("couldn't start magick: {e}"))?;
    if !out.status.success() {
        let _ = std::fs::remove_file(output);
        return Err(first_line(&out.stderr));
    }
    match std::fs::metadata(output) {
        Ok(m) if m.len() > 0 => Ok(()),
        _ => {
            let _ = std::fs::remove_file(output);
            Err("magick wrote no result".into())
        }
    }
}

/// magick's warning that the source is damaged, if it gave one: the run
/// "succeeded", but on a file whose data ended early or didn't decode cleanly.
/// Only warnings that say so count. The many harmless ones (an odd colour
/// profile, an unknown tag, a deprecated option) leave the result alone.
fn damage_warning(stderr: &[u8]) -> Option<String> {
    const DAMAGE: &[&str] = &[
        "premature end",
        "corrupt",
        "truncated",
        "unexpected end",
        "extraneous bytes",
        "not enough image data",
        "insufficient image data",
        "read error",
        "bad huffman",
        "invalid sos",
        "crc error",
    ];
    let text = String::from_utf8_lossy(stderr);
    text.lines()
        .map(str::trim)
        .filter(|l| l.contains("@ warning/"))
        .find(|l| {
            let lower = l.to_ascii_lowercase();
            DAMAGE.iter().any(|k| lower.contains(k))
        })
        .map(|l| first_line(l.as_bytes()))
}

fn process(
    job: &Job,
    item: &Item,
    spawn: &dyn Spawn,
    taken: &Mutex<HashSet<PathBuf>>,
    seq: usize,
) -> Outcome {
    let src = &item.source;
    let read_err = |reason: String| Outcome::CouldntRead {
        source: src.clone(),
        reason,
    };
    let write_err = |reason: String| Outcome::CouldntWrite {
        source: src.clone(),
        reason,
    };
    if !src.is_file() {
        return read_err("not found".into());
    }
    // Opened here, by the caller's own process: magick reads it as its
    // standard input and never sees where it lives.
    let source_file = match File::open(src) {
        Ok(f) => f,
        Err(e) => return read_err(format!("couldn't open it: {e}")),
    };
    let (stem, src_ext) = split_name(src);
    let ext = job.format.ext(&src_ext).to_ascii_lowercase();
    let src_dir = src.parent().unwrap_or(Path::new(".")).to_path_buf();

    // geometry first: a file magick can't even measure is a read failure
    let mut args: Vec<OsString> = vec![STDIN.into()];
    let geometry = if job.include_edits && (item.orientation != 1 || item.crop.is_some()) {
        let (w, h) = match display_size(spawn, src) {
            Ok(d) => d,
            Err(e) => return read_err(e),
        };
        match edit_args(w, h, item.orientation, item.crop) {
            Some(a) => a,
            None => return read_err("the stored crop is empty".into()),
        }
    } else {
        vec!["-auto-orient".to_string()]
    };
    args.extend(geometry.into_iter().map(OsString::from));
    args.extend(job.recipe.iter().map(OsString::from));
    if !job.keep_metadata {
        args.push("-strip".into());
    }

    // where it goes
    let (out_dir, final_path, backup) = match &job.destination {
        Destination::Folder(dir) => {
            if let Err(e) = std::fs::create_dir_all(dir) {
                return write_err(format!("couldn't create {}: {e}", dir.display()));
            }
            (dir.clone(), free_name(dir, &stem, &ext, taken, None), None)
        }
        Destination::Beside { suffix } => (
            src_dir.clone(),
            free_name(&src_dir, &format!("{stem}{suffix}"), &ext, taken, None),
            None,
        ),
        Destination::Replace { backups } => {
            let backup_dir = match backups {
                Backups::Beside => src_dir.join(BACKUP_FOLDER),
                Backups::In(dir) => dir.clone(),
            };
            let backup_dir = &backup_dir;
            if let Err(e) = std::fs::create_dir_all(backup_dir) {
                return write_err(format!("couldn't create {}: {e}", backup_dir.display()));
            }
            let b = free_name(backup_dir, &stem, &src_ext, taken, None);
            if let Err(e) = std::fs::copy(src, &b) {
                std::fs::remove_file(&b).ok();
                return write_err(format!("couldn't back up the original: {e}"));
            }
            // same name when the format stays; else the new extension beside it
            let target = src_dir.join(format!("{stem}.{ext}"));
            let target = if target == *src {
                target
            } else {
                free_name(&src_dir, &stem, &ext, taken, None)
            };
            (src_dir.clone(), target, Some(b))
        }
    };
    // magick writes into the scratch folder; the finished result is then
    // copied to a hidden temp name in the destination and renamed into place.
    let temp_name = format!("{TEMP_PREFIX}{}-{seq}-{stem}.{ext}", std::process::id());
    let scratch = job.scratch.join(&temp_name);
    let temp = out_dir.join(&temp_name);
    if let Err(e) = std::fs::create_dir_all(&job.scratch) {
        if let Some(b) = &backup {
            std::fs::remove_file(b).ok();
        }
        return write_err(format!("couldn't create the working folder: {e}"));
    }
    args.push(scratch.as_os_str().into());

    let result = spawn
        .command(&args, Some(&job.scratch))
        .stdin(Stdio::from(source_file))
        .output();
    let cleanup = |reason: String, read: bool| {
        std::fs::remove_file(&scratch).ok();
        std::fs::remove_file(&temp).ok();
        // The original is still in place, so its copy would only be clutter.
        if let Some(b) = &backup {
            std::fs::remove_file(b).ok();
        }
        if read {
            read_err(reason)
        } else {
            write_err(reason)
        }
    };
    match result {
        Err(e) => return cleanup(format!("couldn't start magick: {e}"), false),
        Ok(out) if !out.status.success() => {
            let reason = first_line(&out.stderr);
            let l = reason.to_ascii_lowercase();
            let is_read = [
                "decode",
                "header",
                "insufficient",
                "corrupt",
                "premature",
                "unable to open image",
                "not a jpeg",
                "improper",
                "no images defined",
                "policy",
            ]
            .iter()
            .any(|k| l.contains(k));
            return cleanup(reason, is_read);
        }
        // magick decodes what it can of a damaged file, warns, and exits 0 with a
        // picture that is partly grey or noise. That is not a result to keep.
        Ok(out) => {
            if let Some(reason) = damage_warning(&out.stderr) {
                return cleanup(reason, true);
            }
        }
    }
    match std::fs::metadata(&scratch) {
        Ok(m) if m.len() > 0 => {}
        _ => return cleanup("magick wrote nothing".into(), false),
    }
    // Into the destination under the hidden name first, so the real name only
    // ever appears on a complete file. (A rename can't do this step: the
    // scratch folder and a portal folder are different mounts.)
    if let Err(e) = std::fs::copy(&scratch, &temp) {
        return cleanup(format!("couldn't write the result: {e}"), false);
    }
    std::fs::remove_file(&scratch).ok();
    if let Err(e) = std::fs::rename(&temp, &final_path) {
        return cleanup(format!("couldn't move the result into place: {e}"), false);
    }
    // Replace with a new format: the result sits beside the original; the original
    // goes only now (its bytes are in the backup)
    if let Destination::Replace { .. } = job.destination {
        if final_path != *src {
            if let Err(e) = std::fs::remove_file(src) {
                return Outcome::CouldntWrite {
                    source: src.clone(),
                    reason: format!(
                        "result saved as {}, but the original couldn't be removed: {e}",
                        final_path.display()
                    ),
                };
            }
        }
    }
    Outcome::Done {
        source: src.clone(),
        new_hash: blake3_file(&final_path).ok(),
        output: final_path,
        old_hash: item.content_hash.clone(),
        backup,
    }
}

/// Run `job`. `cancel` may be set from any thread; `progress(index, &outcome)` is
/// called as each file finishes (from a worker thread). Returns every outcome in
/// input order.
pub fn run(
    job: &Job,
    spawn: &dyn Spawn,
    cancel: &AtomicBool,
    progress: &(dyn Fn(usize, &Outcome) + Sync),
) -> Vec<Outcome> {
    let n = job.items.len();
    let next = AtomicUsize::new(0);
    let taken = Mutex::new(HashSet::new());
    let slots: Vec<Mutex<Option<Outcome>>> = (0..n).map(|_| Mutex::new(None)).collect();
    std::thread::scope(|s| {
        for _ in 0..job.workers.clamp(1, 8).min(n.max(1)) {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                if i >= n {
                    break;
                }
                let item = &job.items[i];
                let outcome = if cancel.load(Ordering::SeqCst) {
                    Outcome::Cancelled {
                        source: item.source.clone(),
                    }
                } else {
                    process(job, item, spawn, &taken, i)
                };
                progress(i, &outcome);
                *slots[i].lock().unwrap() = Some(outcome);
            });
        }
    });
    slots
        .into_iter()
        .map(|m| m.into_inner().unwrap().expect("every item ran"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    fn magick() -> Option<PathBuf> {
        if let Some(p) = std::env::var_os("VITRINE_MAGICK") {
            return Some(PathBuf::from(p));
        }
        Command::new("magick")
            .arg("-version")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|_| PathBuf::from("magick"))
    }

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vitrine-g6-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn image(path: &Path, w: u32, h: u32, seed: u8) {
        let mut im = image::RgbImage::new(w, h);
        for (x, y, p) in im.enumerate_pixels_mut() {
            *p = image::Rgb([(x * 7) as u8 ^ seed, (y * 5) as u8, seed.wrapping_mul(3)]);
        }
        im.save(path).unwrap();
    }

    fn item(p: &Path) -> Item {
        Item {
            source: p.to_path_buf(),
            content_hash: blake3_file(p).unwrap_or_default(),
            orientation: 1,
            crop: None,
        }
    }

    fn job(items: Vec<Item>, dest: Destination) -> Job {
        Job {
            items,
            recipe: vec!["-modulate".into(), "110,120".into()],
            destination: dest,
            format: Format::Keep,
            include_edits: true,
            keep_metadata: true,
            workers: 2,
            scratch: work_folder(),
        }
    }

    /// The folder magick writes into, one per test process.
    fn work_folder() -> PathBuf {
        std::env::temp_dir().join(format!("vitrine-g6-work-{}", std::process::id()))
    }

    /// Starts magick like [`Direct`], and keeps what it was asked to run.
    struct Recording(PathBuf, Mutex<Vec<Vec<String>>>);

    impl Spawn for Recording {
        fn command(&self, args: &[OsString], writable: Option<&Path>) -> Command {
            let mut line: Vec<String> = args
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            line.push(format!(
                "writable={}",
                writable
                    .map(|w| w.display().to_string())
                    .unwrap_or_default()
            ));
            self.1.lock().unwrap().push(line);
            Direct(self.0.clone()).command(args, writable)
        }
    }

    /// V-52: a helper in its own sandbox cannot see a folder the user picked in
    /// the file chooser, so magick must never be given a path to the source or
    /// the destination: the source arrives on standard input and the only
    /// folder it writes is the caller's scratch one.
    #[test]
    fn magick_is_never_handed_a_path_to_the_users_files() {
        let Some(m) = magick() else {
            eprintln!("SKIPPED: no magick");
            return;
        };
        let dir = scratch("nopaths");
        let src = dir.join("pictures");
        std::fs::create_dir_all(&src).unwrap();
        let a = src.join("a.jpg");
        image(&a, 64, 48, 3);
        let mut turned = item(&a);
        turned.orientation = 6; // also measured first, with `identify`
        let work = dir.join("work");
        for destination in [
            Destination::Folder(dir.join("out")),
            Destination::Beside {
                suffix: "-edit".into(),
            },
            Destination::Replace {
                backups: Backups::Beside,
            },
        ] {
            let mut j = job(vec![turned.clone()], destination.clone());
            j.scratch = work.clone();
            let spawn = Recording(m.clone(), Mutex::new(Vec::new()));
            let out = run(&j, &spawn, &AtomicBool::new(false), &|_, _| {});
            assert!(
                matches!(out[0], Outcome::Done { .. }),
                "{destination:?}: {:?}",
                out[0]
            );
            let lines = spawn.1.lock().unwrap();
            assert_eq!(lines.len(), 2, "identify, then the run");
            for line in lines.iter() {
                let (writable, args) = line.split_last().unwrap();
                assert!(
                    args.iter().any(|a| a == "-"),
                    "reads standard input: {args:?}"
                );
                for arg in args {
                    let p = Path::new(arg);
                    assert!(
                        !p.is_absolute() || p.starts_with(&work),
                        "{destination:?}: magick was handed {arg}"
                    );
                }
                assert!(
                    *writable == "writable=" || *writable == format!("writable={}", work.display()),
                    "{writable}"
                );
            }
            // nothing is left in the scratch folder, nor a temp anywhere
            assert_eq!(std::fs::read_dir(&work).unwrap().count(), 0);
            assert!(temps_left(&dir).is_empty());
        }
    }

    fn temps_left(dir: &Path) -> Vec<String> {
        walkdir::WalkDir::new(dir)
            .into_iter()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| is_temp_name(n))
            .collect()
    }

    #[test]
    fn only_warnings_about_damage_count() {
        let w = |s: &str| damage_warning(s.as_bytes());
        assert_eq!(
            w("magick: Premature end of JPEG file `/a/b.jpg' @ warning/jpeg.c/JPEGWarningHandler/670.\n"),
            Some("Premature end of JPEG file".into())
        );
        assert_eq!(
            w("F: Not sharing \"/x\" with sandbox\nmagick: Corrupt JPEG data: 500 extraneous bytes before marker 0xd9 `/a/b.jpg' @ warning/jpeg.c/JPEGWarningHandler/670.\n"),
            Some("Corrupt JPEG data: 500 extraneous bytes before marker 0xd9".into())
        );
        // harmless warnings leave the result alone
        assert_eq!(
            w("magick: iCCP: known incorrect sRGB profile `/a/b.png' @ warning/png.c/MagickPNGWarningHandler/1526.\n"),
            None
        );
        assert_eq!(
            w("magick: Unknown field with tag 59932 (0xea1c) encountered. `TIFFReadDirectory' @ warning/tiff.c/TIFFWarnings/960.\n"),
            None
        );
        // an error line is the failing exit status's business, not this check's
        assert_eq!(
            w("magick: corrupt image `/a/b.png' @ error/png.c/ReadPNGImage/4000.\n"),
            None
        );
        assert_eq!(w(""), None);
    }

    /// A damaged file magick still "converts" is a failure, and leaves nothing.
    #[test]
    fn a_damaged_file_magick_tolerates_is_not_saved() {
        let Some(m) = magick() else {
            eprintln!("SKIPPED: no magick");
            return;
        };
        let dir = scratch("damaged");
        let src = dir.join("in");
        std::fs::create_dir_all(&src).unwrap();
        let good = src.join("good.jpg");
        image(&good, 320, 240, 5);
        // the picture's second half is missing: decodes, with a warning
        let cut = src.join("cut.jpg");
        image(&cut, 320, 240, 7);
        let bytes = std::fs::read(&cut).unwrap();
        std::fs::write(&cut, &bytes[..bytes.len() / 2]).unwrap();
        // a real header, then noise
        let noise = src.join("noise.jpg");
        let mut b = bytes[..bytes.len() / 3].to_vec();
        b.extend((0..2000u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8));
        std::fs::write(&noise, &b).unwrap();

        for destination in [
            Destination::Folder(dir.join("out")),
            Destination::Replace {
                backups: Backups::Beside,
            },
        ] {
            let before: Vec<Vec<u8>> = [&good, &cut, &noise]
                .iter()
                .map(|p| std::fs::read(p).unwrap())
                .collect();
            let job = Job {
                items: vec![item(&good), item(&cut), item(&noise)],
                recipe: vec!["-modulate".into(), "110,120,100".into()],
                destination: destination.clone(),
                format: Format::Keep,
                include_edits: true,
                keep_metadata: true,
                workers: 2,
                scratch: work_folder(),
            };
            let out = run(
                &job,
                &Direct(m.clone()),
                &AtomicBool::new(false),
                &|_, _| {},
            );
            assert!(matches!(out[0], Outcome::Done { .. }), "{:?}", out[0]);
            for o in &out[1..] {
                assert!(matches!(o, Outcome::CouldntRead { .. }), "{o:?}");
            }
            // the damaged originals are byte for byte what they were
            assert_eq!(std::fs::read(&cut).unwrap(), before[1]);
            assert_eq!(std::fs::read(&noise).unwrap(), before[2]);
            match destination {
                Destination::Folder(out_dir) => {
                    let names: Vec<_> = std::fs::read_dir(&out_dir)
                        .unwrap()
                        .map(|e| e.unwrap().file_name().into_string().unwrap())
                        .collect();
                    assert_eq!(names, ["good.jpg"], "only the good file has a result");
                }
                _ => {
                    // replaced the good one; backed up only what it replaced
                    assert_ne!(std::fs::read(&good).unwrap(), before[0]);
                    let names: Vec<_> = std::fs::read_dir(src.join(BACKUP_FOLDER))
                        .unwrap()
                        .map(|e| e.unwrap().file_name().into_string().unwrap())
                        .collect();
                    assert_eq!(names, ["good.jpg"]);
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every format Apply offers comes out as that format, under its extension.
    #[test]
    fn each_offered_format_is_really_written() {
        let Some(m) = magick() else {
            eprintln!("SKIPPED: no magick");
            return;
        };
        let dir = scratch("formats");
        let a = dir.join("beach.jpg");
        image(&a, 64, 48, 3);
        for (format, ext, magick_name) in [
            (Format::Jpeg, "jpg", "JPEG"),
            (Format::Png, "png", "PNG"),
            (Format::Webp, "webp", "WEBP"),
            (Format::Avif, "avif", "AVIF"),
            (Format::Jxl, "jxl", "JXL"),
        ] {
            let mut j = job(vec![item(&a)], Destination::Folder(dir.join(ext)));
            j.format = format;
            j.recipe = vec!["-quality".into(), "90".into()];
            let res = run(&j, &Direct(m.clone()), &AtomicBool::new(false), &|_, _| {});
            let Outcome::Done { output, .. } = &res[0] else {
                panic!("{format:?}: {res:?}")
            };
            assert_eq!(
                output.file_name().unwrap().to_string_lossy(),
                format!("beach.{ext}")
            );
            // what the file is, read from its bytes rather than its name
            let named = dir.join(format!("as-{ext}"));
            std::fs::copy(output, &named).unwrap();
            let id = Command::new(&m)
                .args(["identify", "-format", "%m %w %h"])
                .arg(&named)
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&id.stdout).trim(),
                format!("{magick_name} 64 48"),
                "{format:?}: {}",
                String::from_utf8_lossy(&id.stderr)
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The preview's pixels are the pixels of the same command typed by hand.
    #[test]
    fn preview_matches_the_command_run_directly() {
        let Some(m) = magick() else {
            eprintln!("SKIPPED: no magick");
            return;
        };
        let dir = scratch("preview");
        let input = dir.join("proxy.png");
        image(&input, 64, 48, 9);
        let recipe: Vec<String> = ["-modulate", "110,125,100", "-gamma", "1.1"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let out = dir.join("out.png");
        preview(&Direct(m.clone()), &input, &recipe, &out).unwrap();

        let by_hand = dir.join("by-hand.png");
        let ok = Command::new(&m)
            .arg(&input)
            .args(&recipe)
            .arg(&by_hand)
            .status()
            .unwrap();
        assert!(ok.success());
        let a = image::open(&out).unwrap().to_rgba8();
        let b = image::open(&by_hand).unwrap().to_rgba8();
        assert_eq!(a.dimensions(), b.dimensions());
        assert!(a.as_raw() == b.as_raw(), "pixels differ");
        // and the recipe did something
        assert!(a.as_raw() != image::open(&input).unwrap().to_rgba8().as_raw());

        // an empty recipe is a plain copy
        preview(&Direct(m.clone()), &input, &[], &out).unwrap();
        assert!(
            image::open(&out).unwrap().to_rgba8().as_raw()
                == image::open(&input).unwrap().to_rgba8().as_raw()
        );

        // a failure is magick's reason, and leaves nothing behind
        let bad = vec!["-no-such-operator".to_string()];
        let err = preview(&Direct(m), &input, &bad, &out).unwrap_err();
        assert!(err.contains("unrecognized option"), "{err}");
        assert!(!out.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// PLAN's test: 100 files, every failure reported, nothing half-written.
    #[test]
    fn hundred_files_every_failure_reported() {
        let Some(m) = magick() else {
            eprintln!("SKIPPED: no magick");
            return;
        };
        let dir = scratch("100");
        let src = dir.join("in");
        std::fs::create_dir_all(&src).unwrap();
        let mut items = vec![];
        let mut bad = HashSet::new();
        for i in 0..100u32 {
            let p = match i % 10 {
                0 => src.join(format!("p{i:03}.png")),
                _ => src.join(format!("j{i:03}.jpg")),
            };
            image(&p, 40 + i % 7, 30 + i % 5, i as u8);
            match i {
                13 | 47 | 81 => {
                    // truncated JPEG: the header survives, the data doesn't
                    let b = std::fs::read(&p).unwrap();
                    std::fs::write(&p, &b[..b.len() / 8]).unwrap();
                    bad.insert(p.clone());
                }
                22 | 66 => {
                    std::fs::write(&p, b"this is not an image\n").unwrap();
                    bad.insert(p.clone());
                }
                90 => {
                    std::fs::write(&p, b"").unwrap();
                    bad.insert(p.clone());
                }
                _ => {}
            }
            items.push(item(&p));
        }
        // and one that vanished between choosing and applying
        let gone = src.join("gone.jpg");
        items.push(Item {
            source: gone.clone(),
            content_hash: String::new(),
            orientation: 1,
            crop: None,
        });
        bad.insert(gone);

        let out = dir.join("Processed");
        let count = AtomicUsize::new(0);
        let res = run(
            &job(items, Destination::Folder(out.clone())),
            &Direct(m),
            &AtomicBool::new(false),
            &|_, _| {
                count.fetch_add(1, Ordering::SeqCst);
            },
        );
        assert_eq!(res.len(), 101);
        assert_eq!(count.load(Ordering::SeqCst), 101, "progress for every file");
        let mut done = 0;
        for o in &res {
            match o {
                Outcome::Done {
                    source,
                    output,
                    new_hash,
                    ..
                } => {
                    assert!(
                        !bad.contains(source),
                        "a bad file came out Done: {source:?}"
                    );
                    assert_eq!(
                        output.file_name(),
                        source.file_name(),
                        "name kept in a new folder"
                    );
                    assert!(new_hash.is_some());
                    image::open(output).expect("result decodes");
                    done += 1;
                }
                Outcome::CouldntRead { source, reason } => {
                    eprintln!(
                        "reported: {} - couldn't read: {reason}",
                        source.file_name().unwrap().to_string_lossy()
                    );
                    assert!(
                        bad.contains(source),
                        "a good file failed: {source:?}: {reason}"
                    );
                    assert!(!reason.is_empty());
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(done, 94);
        assert_eq!(
            std::fs::read_dir(&out).unwrap().count(),
            94,
            "only finished results in the folder"
        );
        assert!(
            temps_left(&dir).is_empty(),
            "temp files left: {:?}",
            temps_left(&dir)
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn failure_reason_skips_flatpak_notices() {
        let e = b"F: Not sharing \"/usr/share/themes\" with sandbox\nmagick: Premature end of JPEG file `/x/a.jpg' @ warning/jpeg.c/1\n";
        assert_eq!(first_line(e), "Premature end of JPEG file");
        assert_eq!(
            first_line(b"identify: improper image header `/x/b.png' @ error\n"),
            "improper image header"
        );
        assert_eq!(first_line(b""), "magick failed");
    }

    #[test]
    fn beside_names_never_overwrite() {
        let Some(m) = magick() else {
            eprintln!("SKIPPED: no magick");
            return;
        };
        let dir = scratch("beside");
        let a = dir.join("beach.jpg");
        image(&a, 20, 10, 1);
        std::fs::write(dir.join("beach-adjusted.jpg"), b"someone else's file").unwrap();
        let mut j = job(
            vec![item(&a)],
            Destination::Beside {
                suffix: "-adjusted".into(),
            },
        );
        j.format = Format::Webp;
        let res = run(&j, &Direct(m.clone()), &AtomicBool::new(false), &|_, _| {});
        // webp: a different extension, so the existing .jpg is no clash
        let Outcome::Done { output, .. } = &res[0] else {
            panic!("{res:?}")
        };
        assert_eq!(output.file_name().unwrap(), "beach-adjusted.webp");
        let res = run(
            &job(
                vec![item(&a)],
                Destination::Beside {
                    suffix: "-adjusted".into(),
                },
            ),
            &Direct(m),
            &AtomicBool::new(false),
            &|_, _| {},
        );
        let Outcome::Done { output, .. } = &res[0] else {
            panic!("{res:?}")
        };
        assert_eq!(output.file_name().unwrap(), "beach-adjusted-2.jpg");
        assert_eq!(
            std::fs::read(dir.join("beach-adjusted.jpg")).unwrap(),
            b"someone else's file"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn same_names_from_two_folders_into_one() {
        let Some(m) = magick() else {
            eprintln!("SKIPPED: no magick");
            return;
        };
        let dir = scratch("dupes");
        for d in ["a", "b"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
            image(&dir.join(d).join("IMG_1.png"), 9, 9, d.as_bytes()[0]);
        }
        let items = vec![
            item(&dir.join("a/IMG_1.png")),
            item(&dir.join("b/IMG_1.png")),
        ];
        let res = run(
            &job(items, Destination::Folder(dir.join("out"))),
            &Direct(m),
            &AtomicBool::new(false),
            &|_, _| {},
        );
        let mut names: Vec<_> = res
            .iter()
            .map(|o| match o {
                Outcome::Done { output, .. } => {
                    output.file_name().unwrap().to_string_lossy().into_owned()
                }
                o => panic!("{o:?}"),
            })
            .collect();
        names.sort();
        assert_eq!(names, ["IMG_1-2.png", "IMG_1.png"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Replace keeps the original's bytes, then the annotations follow the new hash.
    #[test]
    fn replace_backs_up_then_tags_follow() {
        let Some(m) = magick() else {
            eprintln!("SKIPPED: no magick");
            return;
        };
        let dir = scratch("replace");
        let a = dir.join("pier.png");
        image(&a, 30, 20, 9);
        let before = std::fs::read(&a).unwrap();
        let it = item(&a);
        let res = run(
            &job(
                vec![it.clone()],
                Destination::Replace {
                    backups: Backups::Beside,
                },
            ),
            &Direct(m),
            &AtomicBool::new(false),
            &|_, _| {},
        );
        let Outcome::Done {
            output,
            old_hash,
            new_hash,
            backup,
            ..
        } = &res[0]
        else {
            panic!("{res:?}")
        };
        assert_eq!(output, &a, "same name, same place");
        assert_eq!(
            std::fs::read(backup.as_ref().unwrap()).unwrap(),
            before,
            "backup is the original, byte for byte"
        );
        let new_hash = new_hash.clone().unwrap();
        assert_ne!(&new_hash, old_hash);

        // the contract with the index writer: Save's rekey moves the tags
        let db = crate::Db::open_in_memory().unwrap();
        db.set_rating(old_hash, 4).unwrap();
        db.apply_tag("beach", std::slice::from_ref(old_hash))
            .unwrap();
        db.rekey_annotations_from(&a.to_string_lossy(), old_hash, &new_hash)
            .unwrap();
        assert_eq!(db.rating(&new_hash).unwrap(), Some(4));
        assert_eq!(db.rating(old_hash).unwrap(), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn backups_go_next_to_each_original() {
        let Some(m) = magick() else {
            eprintln!("SKIPPED: no magick");
            return;
        };
        let dir = scratch("backups");
        for d in ["a", "b"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
            image(&dir.join(d).join("x.png"), 8, 8, d.as_bytes()[0]);
        }
        let items = vec![item(&dir.join("a/x.png")), item(&dir.join("b/x.png"))];
        let res = run(
            &job(
                items.clone(),
                Destination::Replace {
                    backups: Backups::Beside,
                },
            ),
            &Direct(m.clone()),
            &AtomicBool::new(false),
            &|_, _| {},
        );
        for (o, d) in res.iter().zip(["a", "b"]) {
            let Outcome::Done { backup, .. } = o else {
                panic!("{o:?}")
            };
            assert_eq!(
                backup.as_deref(),
                Some(dir.join(d).join("Originals/x.png").as_path())
            );
        }
        // a chosen folder: both in it, the second renamed
        let res = run(
            &job(
                items,
                Destination::Replace {
                    backups: Backups::In(dir.join("kept")),
                },
            ),
            &Direct(m),
            &AtomicBool::new(false),
            &|_, _| {},
        );
        let names: Vec<_> = res
            .iter()
            .map(|o| match o {
                Outcome::Done { backup, .. } => backup
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
                o => panic!("{o:?}"),
            })
            .collect();
        assert_eq!(names, ["x.png", "x-2.png"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn replace_with_a_new_format() {
        let Some(m) = magick() else {
            eprintln!("SKIPPED: no magick");
            return;
        };
        let dir = scratch("replace-fmt");
        let a = dir.join("dunes.png");
        image(&a, 12, 12, 3);
        let mut j = job(
            vec![item(&a)],
            Destination::Replace {
                backups: Backups::Beside,
            },
        );
        j.format = Format::Jpeg;
        let res = run(&j, &Direct(m), &AtomicBool::new(false), &|_, _| {});
        let Outcome::Done { output, backup, .. } = &res[0] else {
            panic!("{res:?}")
        };
        assert_eq!(output.file_name().unwrap(), "dunes.jpg");
        assert!(!a.exists(), "the original goes once the result is in place");
        assert!(backup.as_ref().unwrap().exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Cancel: what's running finishes, the rest is Cancelled, nothing half-written.
    #[test]
    fn cancel_stops_starting_files() {
        let Some(m) = magick() else {
            eprintln!("SKIPPED: no magick");
            return;
        };
        let dir = scratch("cancel");
        let items: Vec<_> = (0..20)
            .map(|i| {
                let p = dir.join(format!("c{i:02}.png"));
                image(&p, 64, 64, i as u8);
                item(&p)
            })
            .collect();
        let cancel = AtomicBool::new(false);
        let res = run(
            &job(items, Destination::Folder(dir.join("out"))),
            &Direct(m),
            &cancel,
            &|_, _| {
                cancel.store(true, Ordering::SeqCst);
            },
        );
        let done = res
            .iter()
            .filter(|o| matches!(o, Outcome::Done { .. }))
            .count();
        let cancelled = res
            .iter()
            .filter(|o| matches!(o, Outcome::Cancelled { .. }))
            .count();
        assert!(
            (1..=2).contains(&done),
            "only the files already running finish (2 workers): {done}"
        );
        assert_eq!(done + cancelled, 20);
        assert_eq!(std::fs::read_dir(dir.join("out")).unwrap().count(), done);
        assert!(temps_left(&dir).is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Edits included: a quarter turn and a crop reach the result (G5's arguments).
    #[test]
    fn stored_edits_are_applied() {
        let Some(m) = magick() else {
            eprintln!("SKIPPED: no magick");
            return;
        };
        let dir = scratch("edits");
        let a = dir.join("e.png");
        image(&a, 40, 20, 5);
        let mut it = item(&a);
        it.orientation = 6;
        it.crop = Some((0.0, 0.0, 1.0, 0.5));
        let mut j = job(vec![it.clone()], Destination::Folder(dir.join("out")));
        j.recipe.clear();
        let res = run(&j, &Direct(m.clone()), &AtomicBool::new(false), &|_, _| {});
        let Outcome::Done { output, .. } = &res[0] else {
            panic!("{res:?}")
        };
        assert_eq!(
            image::image_dimensions(output).unwrap(),
            (20, 20),
            "turned to 20x40, top half kept"
        );
        // and without them, the file as it is
        j.include_edits = false;
        j.destination = Destination::Folder(dir.join("out2"));
        let res = run(&j, &Direct(m), &AtomicBool::new(false), &|_, _| {});
        let Outcome::Done { output, .. } = &res[0] else {
            panic!("{res:?}")
        };
        assert_eq!(image::image_dimensions(output).unwrap(), (40, 20));
        std::fs::remove_dir_all(&dir).ok();
    }
}
