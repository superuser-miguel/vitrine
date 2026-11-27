//! Colour tools, app side (groundwork G6): what happens in the index after a
//! batch run of a helper ([`vitrine_engine::batch`]). No UI yet: the Process view
//! and Apply dialog call this once they exist.
//!
//! - every folder that received a result is rescanned (folders the user opened
//!   go first, as for any scan);
//! - on Replace, tags, ratings, comments and collections move to the new content
//!   hash through the index writer's rekey, exactly as Save does;
//! - "Tag the results" tags every new file;
//! - a [`Report`] gives the finished toast: "11 saved to Processed, 1 couldn't be read".
#![allow(dead_code)] // groundwork: the Process view and Apply dialog call this (after G7)

use std::collections::BTreeSet;
use std::path::PathBuf;
use vitrine_engine::batch::Outcome;

/// The index writer, as the runner's results need it. Implemented for the real
/// [`crate::index::Indexer`] + [`crate::index::Annotator`]; a fake in the tests.
pub trait IndexSink {
    fn rescan(&self, folder: PathBuf);
    fn rekey(&self, path: &str, old: &str, new: &str) -> bool;
    fn tag(&self, name: &str, hashes: &[String]) -> bool;
}

pub struct Index<'a> {
    pub indexer: &'a crate::index::Indexer,
    pub annotator: &'a crate::index::Annotator,
}

impl IndexSink for Index<'_> {
    fn rescan(&self, folder: PathBuf) {
        self.indexer.request(folder);
    }
    fn rekey(&self, path: &str, old: &str, new: &str) -> bool {
        self.annotator.rekey(path, old, new)
    }
    fn tag(&self, name: &str, hashes: &[String]) -> bool {
        self.annotator.tag(name, hashes, true)
    }
}

/// What a run came to, for the toast and the per-file list.
#[derive(Debug, Default, PartialEq)]
pub struct Report {
    pub saved: usize,
    /// The folder results went to, when they all went to one.
    pub folder: Option<PathBuf>,
    pub couldnt_read: Vec<(PathBuf, String)>,
    pub couldnt_write: Vec<(PathBuf, String)>,
    pub cancelled: usize,
    /// Replaced files whose tags and ratings could not be carried over.
    pub annotations_not_moved: Vec<PathBuf>,
}

impl Report {
    /// The finished toast, e.g. "11 saved to Processed, 1 couldn't be read".
    pub fn summary(&self) -> String {
        let mut parts = vec![match (&self.folder, self.saved) {
            (Some(f), n) if n > 0 => format!(
                "{n} saved to {}",
                f.file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| f.display().to_string())
            ),
            (_, n) => format!("{n} saved"),
        }];
        if !self.couldnt_read.is_empty() {
            parts.push(format!("{} couldn’t be read", self.couldnt_read.len()));
        }
        if !self.couldnt_write.is_empty() {
            parts.push(format!("{} couldn’t be written", self.couldnt_write.len()));
        }
        if self.cancelled > 0 {
            parts.push(format!("{} not started (cancelled)", self.cancelled));
        }
        if !self.annotations_not_moved.is_empty() {
            parts.push(format!(
                "{} kept their tags only on the original",
                self.annotations_not_moved.len()
            ));
        }
        parts.join(", ")
    }
}

/// Feed a finished run to the index and summarise it. `replaced` = the run used
/// [`Destination::Replace`](vitrine_engine::batch::Destination::Replace);
/// `tag` = "Tag the results" (None or empty = off).
pub fn record(
    outcomes: &[Outcome],
    replaced: bool,
    tag: Option<&str>,
    index: &dyn IndexSink,
) -> Report {
    let mut report = Report::default();
    let mut folders: BTreeSet<PathBuf> = BTreeSet::new();
    let mut new_hashes = vec![];
    for o in outcomes {
        match o {
            Outcome::Done {
                source,
                output,
                old_hash,
                new_hash,
                ..
            } => {
                report.saved += 1;
                if let Some(dir) = output.parent() {
                    folders.insert(dir.to_path_buf());
                }
                // a replace with a new format leaves the original's folder changed too
                if let Some(dir) = source.parent() {
                    if replaced {
                        folders.insert(dir.to_path_buf());
                    }
                }
                if let Some(new) = new_hash {
                    if replaced && !old_hash.is_empty() && new != old_hash {
                        let path = output.to_string_lossy();
                        if !index.rekey(&path, old_hash, new) {
                            report.annotations_not_moved.push(source.clone());
                        }
                    }
                    new_hashes.push(new.clone());
                } else if replaced && !old_hash.is_empty() {
                    report.annotations_not_moved.push(source.clone());
                }
            }
            Outcome::CouldntRead { source, reason } => {
                report.couldnt_read.push((source.clone(), reason.clone()))
            }
            Outcome::CouldntWrite { source, reason } => {
                report.couldnt_write.push((source.clone(), reason.clone()))
            }
            Outcome::Cancelled { .. } => report.cancelled += 1,
        }
    }
    if let Some(name) = tag.map(str::trim).filter(|n| !n.is_empty()) {
        if !new_hashes.is_empty() {
            index.tag(name, &new_hashes);
        }
    }
    if folders.len() == 1 && !replaced {
        report.folder = folders.iter().next().cloned();
    }
    for f in folders {
        index.rescan(f);
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Fake {
        rescans: RefCell<Vec<PathBuf>>,
        rekeys: RefCell<Vec<(String, String, String)>>,
        tags: RefCell<Vec<(String, Vec<String>)>>,
        refuse_rekey: bool,
    }
    impl IndexSink for Fake {
        fn rescan(&self, folder: PathBuf) {
            self.rescans.borrow_mut().push(folder);
        }
        fn rekey(&self, path: &str, old: &str, new: &str) -> bool {
            self.rekeys
                .borrow_mut()
                .push((path.into(), old.into(), new.into()));
            !self.refuse_rekey
        }
        fn tag(&self, name: &str, hashes: &[String]) -> bool {
            self.tags.borrow_mut().push((name.into(), hashes.to_vec()));
            true
        }
    }

    fn done(src: &str, out: &str, old: &str, new: Option<&str>) -> Outcome {
        Outcome::Done {
            source: src.into(),
            output: out.into(),
            old_hash: old.into(),
            new_hash: new.map(Into::into),
            backup: None,
        }
    }

    #[test]
    fn new_folder_run_rescans_once_tags_and_summarises() {
        let f = Fake::default();
        let outcomes = vec![
            done("/h/a.jpg", "/h/Processed/a.jpg", "h1", Some("n1")),
            done("/h/b.jpg", "/h/Processed/b.jpg", "h2", Some("n2")),
            Outcome::CouldntRead {
                source: "/h/c.avif".into(),
                reason: "improper image header".into(),
            },
        ];
        let r = record(&outcomes, false, Some(" processed "), &f);
        assert_eq!(*f.rescans.borrow(), [PathBuf::from("/h/Processed")]);
        assert!(
            f.rekeys.borrow().is_empty(),
            "new files: the originals keep their tags"
        );
        assert_eq!(
            *f.tags.borrow(),
            [(
                "processed".to_string(),
                vec!["n1".to_string(), "n2".to_string()]
            )]
        );
        assert_eq!(r.summary(), "2 saved to Processed, 1 couldn’t be read");
    }

    #[test]
    fn replace_moves_annotations_like_save() {
        let f = Fake::default();
        let outcomes = vec![
            done("/h/a.jpg", "/h/a.jpg", "h1", Some("n1")),
            done("/h/b.png", "/h/b.jpg", "h2", Some("n2")), // new format beside it
            done("/h/c.jpg", "/h/c.jpg", "h3", None),       // on disk, hash unreadable
        ];
        let r = record(&outcomes, true, None, &f);
        assert_eq!(
            *f.rekeys.borrow(),
            [
                ("/h/a.jpg".into(), "h1".into(), "n1".into()),
                ("/h/b.jpg".into(), "h2".into(), "n2".into())
            ]
        );
        assert_eq!(r.annotations_not_moved, [PathBuf::from("/h/c.jpg")]);
        assert_eq!(*f.rescans.borrow(), [PathBuf::from("/h")]);
        assert_eq!(
            r.summary(),
            "3 saved, 1 kept their tags only on the original"
        );
    }

    #[test]
    fn refused_rekey_is_reported_and_cancel_counted() {
        let f = Fake {
            refuse_rekey: true,
            ..Default::default()
        };
        let outcomes = vec![
            done("/h/a.jpg", "/h/a.jpg", "h1", Some("n1")),
            Outcome::Cancelled {
                source: "/h/b.jpg".into(),
            },
        ];
        let r = record(&outcomes, true, Some(""), &f);
        assert_eq!(r.annotations_not_moved.len(), 1);
        assert!(f.tags.borrow().is_empty(), "empty tag name = off");
        assert_eq!(
            r.summary(),
            "1 saved, 1 not started (cancelled), 1 kept their tags only on the original"
        );
    }
}
