//! Add-on helpers (PLAN §16.1 decision 3): external tools shipped as Flatpak
//! extensions of Vitrine through `vitrine-repo`, each mounted by the
//! `io.github.superuser_miguel.Vitrine.Helper` extension point at
//! `/app/helpers/<name>/`. Core only detects them: a helper that isn't
//! installed means its feature never appears — no error, no dialog.
//!
//! The first helper is ImageMagick (`…Vitrine.Helper.magick`, see
//! `build-aux/helpers/magick/`), for the colour tools. Detection shipped first
//! (groundwork G2); [`Sandboxed`] is how the batch runner starts it (G6).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

/// Where the extension point mounts helpers (`directory: helpers` in the
/// manifest, relative to `/app`).
pub const HELPERS_ROOT: &str = "/app/helpers";

/// The ImageMagick add-on's id in the software catalogue (its metainfo, in
/// `build-aux/helpers/magick/`).
pub const MAGICK_ADDON_ID: &str = "io.github.superuser_miguel.Vitrine.Helper.magick";

/// The helpers found at launch.
#[derive(Debug, Default)]
pub struct Helpers {
    /// The `magick` binary, if the ImageMagick helper is installed.
    pub magick: Option<PathBuf>,
}

/// The helpers installed for this run, detected once. Flatpak mounts
/// extensions at startup, so the answer can't change while the app runs.
pub fn get() -> &'static Helpers {
    static HELPERS: OnceLock<Helpers> = OnceLock::new();
    HELPERS.get_or_init(|| {
        // Dev aid: VITRINE_NO_HELPERS shows the app as it is without add-ons.
        if std::env::var_os("VITRINE_NO_HELPERS").is_some() {
            return Helpers::default();
        }
        detect(Path::new(HELPERS_ROOT))
    })
}

/// Look for each known helper under `root`.
pub fn detect(root: &Path) -> Helpers {
    Helpers {
        magick: executable(&root.join("magick/bin/magick")),
    }
}

/// Starts a helper in its own sandbox, one per run (PLAN §3.9, E2): through the
/// Flatpak portal, with no network, the input exposed read-only and only the
/// output folder writable. Everything else the user owns stays out of reach,
/// whatever a recipe or a crafted file asks for (G4 verified this from the
/// installed app; policy.xml limits what magick itself will do).
#[allow(dead_code)] // groundwork G6: the colour tools start it once their UI lands
pub struct Sandboxed {
    pub binary: PathBuf,
}

#[allow(dead_code)]
impl Sandboxed {
    /// The ImageMagick helper, if installed.
    pub fn magick() -> Option<Self> {
        get().magick.clone().map(|binary| Sandboxed { binary })
    }

    /// The full argv, program first (tested; [`Spawn::command`] builds it).
    pub fn argv(&self, args: &[OsString], input: &Path, outdir: Option<&Path>) -> Vec<OsString> {
        let mut v: Vec<OsString> = vec![
            "flatpak-spawn".into(),
            "--sandbox".into(),
            "--no-network".into(),
            // The app's own working directory is not in the helper's sandbox
            // (bwrap: "Can't chdir"); every path handed over is absolute.
            "--directory=/".into(),
        ];
        let mut ro = OsString::from("--sandbox-expose-path-ro=");
        ro.push(input);
        v.push(ro);
        if let Some(out) = outdir {
            let mut rw = OsString::from("--sandbox-expose-path=");
            rw.push(out);
            v.push(rw);
        }
        v.push(self.binary.clone().into());
        v.extend(args.iter().cloned());
        v
    }
}

impl vitrine_engine::batch::Spawn for Sandboxed {
    fn command(&self, args: &[OsString], input: &Path, outdir: Option<&Path>) -> Command {
        let argv = self.argv(args, input, outdir);
        let mut c = Command::new(&argv[0]);
        c.args(&argv[1..]);
        c
    }
}

/// `path` if it is a regular file someone may execute.
fn executable(path: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(path).ok()?;
    (meta.is_file() && meta.permissions().mode() & 0o111 != 0).then(|| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn sandboxed_exposes_only_the_input_and_the_output_folder() {
        let s = Sandboxed {
            binary: PathBuf::from("/app/helpers/magick/bin/magick"),
        };
        let a: Vec<OsString> = vec![
            "/p/a b.jpg".into(),
            "-auto-orient".into(),
            "/out/x.jpg".into(),
        ];
        let v: Vec<String> = s
            .argv(&a, Path::new("/p/a b.jpg"), Some(Path::new("/out")))
            .iter()
            .map(|o| o.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            v,
            [
                "flatpak-spawn",
                "--sandbox",
                "--no-network",
                "--directory=/",
                "--sandbox-expose-path-ro=/p/a b.jpg",
                "--sandbox-expose-path=/out",
                "/app/helpers/magick/bin/magick",
                "/p/a b.jpg",
                "-auto-orient",
                "/out/x.jpg"
            ]
        );
        // measuring: nothing writable
        let v = s.argv(&a[..1], Path::new("/p/a b.jpg"), None);
        assert!(!v
            .iter()
            .any(|o| o.to_string_lossy().starts_with("--sandbox-expose-path=")));
    }

    #[test]
    fn magick_is_found_only_when_installed_and_executable() {
        let root = std::env::temp_dir().join(format!("vitrine-helpers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        // No helpers directory at all: nothing found.
        assert!(detect(&root).magick.is_none());

        // Present but not executable: not a usable helper.
        let bin = root.join("magick/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let magick = bin.join("magick");
        std::fs::write(&magick, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&magick, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(detect(&root).magick.is_none());

        // Executable: found, at its full path.
        std::fs::set_permissions(&magick, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(detect(&root).magick.as_deref(), Some(magick.as_path()));

        // A directory with the right name is not a binary.
        std::fs::remove_file(&magick).unwrap();
        std::fs::create_dir(&magick).unwrap();
        assert!(detect(&root).magick.is_none());

        std::fs::remove_dir_all(&root).unwrap();
    }
}
