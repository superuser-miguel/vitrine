//! XMP metadata generation for interop with other photo tools.
//!
//! Vitrine keeps annotations in its own content-hash-keyed index, but the rest
//! of the ecosystem (digiKam, darktable, Lightroom, XnView, …) speaks XMP. This
//! module renders a Vitrine record into a standard XMP packet so those tools can
//! pick up its ratings, comments, and tags.
//!
//! The packet is written as an `.xmp` **sidecar** next to the image
//! (`photo.jpg` → `photo.jpg.xmp`, the digiKam/darktable convention). That is a
//! non-destructive interop path: it never rewrites the original file's bytes, so
//! nothing can corrupt an irreplaceable original. Embedding the packet directly
//! into JPEG/PNG containers is a later refinement on top of this same generator.
//!
//! Mapping: rating → `xmp:Rating`, comment → `dc:description`, tags →
//! `dc:subject`.
//!
//! **The sidecar name is shared.** darktable keeps its whole edit history in
//! `photo.NEF.xmp`, the same file. So [`write_sidecar`] only ever replaces a
//! sidecar Vitrine wrote itself; anything else on that path is left alone and
//! reported as [`SidecarOutcome::KeptForeign`] (V-51).

use crate::Db;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// The annotations for one image, ready to render as an XMP packet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct XmpMetadata {
    /// 0–5 star rating, if set.
    pub rating: Option<i64>,
    /// Free-text comment, if set.
    pub comment: Option<String>,
    /// Tags applied to the image.
    pub tags: Vec<String>,
}

impl XmpMetadata {
    /// True when there is nothing worth writing (no rating, comment, or tags).
    pub fn is_empty(&self) -> bool {
        self.rating.is_none()
            && self.comment.as_deref().unwrap_or("").is_empty()
            && self.tags.is_empty()
    }

    /// Render a complete, standards-compliant XMP sidecar packet.
    pub fn to_packet(&self) -> String {
        let mut props = String::new();

        if let Some(rating) = self.rating {
            props.push_str(&format!(
                "   <xmp:Rating>{}</xmp:Rating>\n",
                rating.clamp(0, 5)
            ));
        }

        if let Some(comment) = self.comment.as_deref().filter(|c| !c.is_empty()) {
            props.push_str(&format!(
                "   <dc:description>\n    <rdf:Alt>\n     \
                 <rdf:li xml:lang=\"x-default\">{}</rdf:li>\n    \
                 </rdf:Alt>\n   </dc:description>\n",
                escape(comment)
            ));
        }

        if !self.tags.is_empty() {
            props.push_str("   <dc:subject>\n    <rdf:Bag>\n");
            for tag in &self.tags {
                props.push_str(&format!("     <rdf:li>{}</rdf:li>\n", escape(tag)));
            }
            props.push_str("    </rdf:Bag>\n   </dc:subject>\n");
        }

        format!(
            "<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\n\
             <x:xmpmeta xmlns:x=\"adobe:ns:meta/\" x:xmptk=\"Vitrine\">\n \
             <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\n  \
             <rdf:Description rdf:about=\"\"\n    \
             xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\"\n    \
             xmlns:dc=\"http://purl.org/dc/elements/1.1/\">\n\
             {props}  \
             </rdf:Description>\n \
             </rdf:RDF>\n\
             </x:xmpmeta>\n\
             <?xpacket end=\"w\"?>\n"
        )
    }
}

impl Db {
    /// Gather the annotations for `content_hash` into an [`XmpMetadata`].
    pub fn xmp_for_hash(&self, content_hash: &str) -> rusqlite::Result<XmpMetadata> {
        Ok(XmpMetadata {
            rating: self.rating(content_hash)?,
            comment: self.comment(content_hash)?,
            tags: self.tags_for_hash(content_hash)?,
        })
    }
}

/// The XMP sidecar path for an image: append `.xmp` to the full filename
/// (`photo.jpg` → `photo.jpg.xmp`), the digiKam/darktable convention.
pub fn sidecar_path(image: &Path) -> PathBuf {
    let mut name = image
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".xmp");
    image.with_file_name(name)
}

/// What [`write_sidecar`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidecarOutcome {
    /// The sidecar was created, or a previous Vitrine sidecar was replaced.
    Written,
    /// A sidecar from another program (or one Vitrine can't vouch for) is
    /// already there. It was not touched.
    KeptForeign,
}

/// The marker [`XmpMetadata::to_packet`] stamps on every packet.
const OWN_TOOLKIT: &str = "x:xmptk=\"Vitrine\"";
/// The only namespaces a Vitrine packet declares.
const OWN_NAMESPACES: [&str; 4] = ["x", "rdf", "xmp", "dc"];
/// A Vitrine sidecar is a few hundred bytes plus tags; anything far beyond
/// that is not ours, and isn't worth reading to find out.
const OWN_MAX_BYTES: u64 = 1 << 20;

/// True when `packet` is one Vitrine wrote and nobody has added to: it carries
/// Vitrine's toolkit stamp and declares no namespace beyond Vitrine's four.
///
/// The namespace test is what protects other tools' data. darktable, digiKam
/// and friends rewrite the stamp when they save, but even if one kept it, its
/// own data (`xmlns:darktable`, `xmlns:digiKam`, `xmlns:lr`, …) would show.
fn is_own_packet(packet: &str) -> bool {
    if !packet.contains(OWN_TOOLKIT) {
        return false;
    }
    packet.split("xmlns:").skip(1).all(|rest| {
        let prefix = rest.split('=').next().unwrap_or("").trim();
        OWN_NAMESPACES.contains(&prefix)
    })
}

/// True when the file at `sidecar` may be replaced: it is a regular file that
/// reads back as an untouched Vitrine packet. Unreadable, oversized, non-UTF-8
/// or non-regular (symlink, directory) all count as not ours.
fn is_own_sidecar(sidecar: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(sidecar) else {
        return false;
    };
    if !meta.is_file() || meta.len() > OWN_MAX_BYTES {
        return false;
    }
    std::fs::read_to_string(sidecar).is_ok_and(|packet| is_own_packet(&packet))
}

/// Write `meta` as the sidecar of `image`, never destroying another program's
/// sidecar.
///
/// * No sidecar yet: it is created.
/// * A sidecar Vitrine wrote: it is replaced, atomically (temp file in the
///   same directory, synced, then renamed over it), so a crash or a full disk
///   can't leave half a file.
/// * Anything else on that path: left exactly as it is, and
///   [`SidecarOutcome::KeptForeign`] is returned.
pub fn write_sidecar(image: &Path, meta: &XmpMetadata) -> io::Result<SidecarOutcome> {
    let sidecar = sidecar_path(image);
    let exists = std::fs::symlink_metadata(&sidecar).is_ok();
    if exists && !is_own_sidecar(&sidecar) {
        return Ok(SidecarOutcome::KeptForeign);
    }

    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(sidecar.file_name().unwrap_or_default());
    tmp_name.push(format!(".vitrine-{}.tmp", std::process::id()));
    let tmp = sidecar.with_file_name(tmp_name);

    let packet = meta.to_packet();
    let stage = || -> io::Result<()> {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(packet.as_bytes())?;
        file.sync_all()
    };
    let placed = stage().and_then(|()| {
        if exists {
            // Replacing our own previous sidecar.
            return std::fs::rename(&tmp, &sidecar);
        }
        // Nothing was there when we looked. `hard_link` refuses to replace,
        // so a sidecar another program created in the meantime survives
        // (rename would silently overwrite it).
        match std::fs::hard_link(&tmp, &sidecar) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => create_new(&sidecar, &packet),
            other => other,
        }
    });
    let _ = std::fs::remove_file(&tmp);
    match placed {
        Ok(()) => Ok(SidecarOutcome::Written),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(SidecarOutcome::KeptForeign),
        Err(e) => Err(e),
    }
}

/// Create `sidecar` directly, failing if anything is already there. The
/// fallback for filesystems without hard links (FAT and exFAT USB drives). A
/// half-written file from a failed write is removed, since we created it.
fn create_new(sidecar: &Path, packet: &str) -> io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(sidecar)?;
    let written = file
        .write_all(packet.as_bytes())
        .and_then(|()| file.sync_all());
    if written.is_err() {
        drop(file);
        let _ = std::fs::remove_file(sidecar);
    }
    written
}

/// Escape XML text content (`&`, `<`, `>`).
fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_metadata_is_empty() {
        assert!(XmpMetadata::default().is_empty());
        assert!(XmpMetadata {
            comment: Some(String::new()),
            ..Default::default()
        }
        .is_empty());
    }

    #[test]
    fn rating_is_clamped_and_rendered() {
        let packet = XmpMetadata {
            rating: Some(9),
            ..Default::default()
        }
        .to_packet();
        assert!(packet.contains("<xmp:Rating>5</xmp:Rating>"), "{packet}");
        assert!(packet.contains("W5M0MpCehiHzreSzNTczkc9d"));
        assert!(packet.contains("<?xpacket end=\"w\"?>"));
    }

    #[test]
    fn comment_is_xml_escaped() {
        let packet = XmpMetadata {
            comment: Some("a < b & c".into()),
            ..Default::default()
        }
        .to_packet();
        assert!(packet.contains("a &lt; b &amp; c"), "{packet}");
        assert!(!packet.contains("a < b & c"));
        assert!(packet.contains("xml:lang=\"x-default\""));
    }

    #[test]
    fn tags_become_a_bag() {
        let packet = XmpMetadata {
            tags: vec!["sunset".into(), "beach".into()],
            ..Default::default()
        }
        .to_packet();
        assert!(packet.contains("<dc:subject>"));
        assert!(packet.contains("<rdf:li>sunset</rdf:li>"));
        assert!(packet.contains("<rdf:li>beach</rdf:li>"));
    }

    #[test]
    fn sidecar_appends_extension() {
        assert_eq!(
            sidecar_path(Path::new("/a/b/photo.jpg")),
            PathBuf::from("/a/b/photo.jpg.xmp")
        );
        assert_eq!(
            sidecar_path(Path::new("/a/b/image.tar.avif")),
            PathBuf::from("/a/b/image.tar.avif.xmp")
        );
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("vitrine-xmp-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn rated(n: i64) -> XmpMetadata {
        XmpMetadata {
            rating: Some(n),
            tags: vec!["a & b".into()],
            ..Default::default()
        }
    }

    /// What darktable really writes: its own stamp, attribute-form rating, and
    /// the edit history Vitrine must never destroy.
    const DARKTABLE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/" x:xmptk="XMP Core 4.4.0-Exiv2">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about=""
    xmlns:xmp="http://ns.adobe.com/xap/1.0/"
    xmlns:darktable="http://darktable.sf.net/"
   xmp:Rating="1" darktable:history_end="3">
   <darktable:history><rdf:Seq><rdf:li darktable:operation="exposure"/></rdf:Seq></darktable:history>
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>
"#;

    #[test]
    fn sidecar_is_created_then_replaced_when_ours() {
        let dir = scratch("own");
        let image = dir.join("photo.NEF");
        assert_eq!(
            write_sidecar(&image, &rated(3)).unwrap(),
            SidecarOutcome::Written
        );
        assert_eq!(
            write_sidecar(&image, &rated(5)).unwrap(),
            SidecarOutcome::Written
        );
        let on_disk = std::fs::read_to_string(sidecar_path(&image)).unwrap();
        assert_eq!(on_disk, rated(5).to_packet());
        // No temp file left behind.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_darktable_sidecar_is_never_touched() {
        let dir = scratch("darktable");
        let image = dir.join("photo.NEF");
        std::fs::write(sidecar_path(&image), DARKTABLE).unwrap();
        assert_eq!(
            write_sidecar(&image, &rated(5)).unwrap(),
            SidecarOutcome::KeptForeign
        );
        assert_eq!(
            std::fs::read_to_string(sidecar_path(&image)).unwrap(),
            DARKTABLE
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_an_untouched_vitrine_packet_counts_as_ours() {
        let ours = rated(4).to_packet();
        assert!(is_own_packet(&ours));
        assert!(is_own_packet(&XmpMetadata::default().to_packet()));
        assert!(!is_own_packet(DARKTABLE));
        assert!(!is_own_packet(""));
        assert!(!is_own_packet("not xml at all"));
        // Our stamp kept, but another tool's data added: no longer ours.
        let adopted = ours.replace(
            "xmlns:dc=",
            "xmlns:darktable=\"http://darktable.sf.net/\"\n    xmlns:dc=",
        );
        assert!(adopted.contains(OWN_TOOLKIT));
        assert!(!is_own_packet(&adopted));
    }

    #[test]
    fn unreadable_or_odd_sidecars_are_kept() {
        let dir = scratch("odd");
        // Not UTF-8.
        let binary = dir.join("a.jpg");
        std::fs::write(sidecar_path(&binary), [0xff, 0xfe, 0x00, 0x9f]).unwrap();
        assert_eq!(
            write_sidecar(&binary, &rated(1)).unwrap(),
            SidecarOutcome::KeptForeign
        );
        // A directory on the sidecar's path.
        let blocked = dir.join("b.jpg");
        std::fs::create_dir(sidecar_path(&blocked)).unwrap();
        assert_eq!(
            write_sidecar(&blocked, &rated(1)).unwrap(),
            SidecarOutcome::KeptForeign
        );
        // A symlink to one of our own packets: still not replaced through.
        let target = dir.join("elsewhere.xmp");
        std::fs::write(&target, rated(2).to_packet()).unwrap();
        let linked = dir.join("c.jpg");
        std::os::unix::fs::symlink(&target, sidecar_path(&linked)).unwrap();
        assert_eq!(
            write_sidecar(&linked, &rated(1)).unwrap(),
            SidecarOutcome::KeptForeign
        );
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            rated(2).to_packet()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_new_refuses_to_replace() {
        let dir = scratch("createnew");
        let sidecar = dir.join("photo.jpg.xmp");
        create_new(&sidecar, "first").unwrap();
        let err = create_new(&sidecar, "second").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&sidecar).unwrap(), "first");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_write_is_an_error_not_a_silent_skip() {
        let dir = scratch("missing");
        let image = dir.join("no-such-folder").join("photo.jpg");
        assert!(write_sidecar(&image, &rated(1)).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
