//! Vitrine's stored edits as ImageMagick arguments (colour-tools groundwork G5).
//!
//! Save today decodes with glycin (which applies the file's own EXIF orientation),
//! then [`orient_rgba`](crate::orient_rgba) applies the user's composed orientation
//! (1–8) and [`crop_rgba`](crate::crop_rgba) the normalized crop, in that order and
//! in display space. [`edit_args`] says the same thing to `magick`, so a helper run
//! starts from exactly the pixels Save would bake:
//!
//! ```text
//! magick IN -auto-orient <orientation op> +repage -crop WxH+X+Y +repage … OUT
//! ```
//!
//! The crop's pixel rectangle comes from [`crop_pixels`](crate::crop_pixels), the
//! same function `crop_rgba` uses, so the two paths cannot round differently. The
//! tests run the real `magick` and compare pixels with the Save path exactly.

use crate::resize::crop_pixels;

/// The ImageMagick operator for an EXIF orientation code, as `orient_rgba` maps
/// pixels: 2 mirror, 3 half turn, 4 flip, 5 transpose, 6 quarter turn clockwise,
/// 7 transverse, 8 quarter turn anticlockwise. Identity (1) and bad codes: none.
pub fn orientation_args(orientation: i64) -> &'static [&'static str] {
    match orientation {
        2 => &["-flop"],
        3 => &["-rotate", "180"],
        4 => &["-flip"],
        5 => &["-transpose"],
        6 => &["-rotate", "90"],
        7 => &["-transverse"],
        8 => &["-rotate", "270"],
        _ => &[],
    }
}

/// Arguments that reproduce Save's geometry: `-auto-orient` (glycin's own EXIF
/// handling), the user's `orientation`, then the `crop`.
///
/// `display_width`/`display_height` are the image's size as glycin shows it,
/// i.e. AFTER its EXIF orientation and BEFORE the user's; they are needed to turn
/// the normalized crop into the same whole pixels Save picks. `None` when the
/// crop would be empty (Save refuses that too).
pub fn edit_args(
    display_width: u32,
    display_height: u32,
    orientation: i64,
    crop: Option<(f64, f64, f64, f64)>,
) -> Option<Vec<String>> {
    let mut args = vec!["-auto-orient".to_string()];
    args.extend(orientation_args(orientation).iter().map(|s| s.to_string()));
    if let Some(rect) = crop {
        // the crop is in the frame AFTER the user's orientation: 5–8 swap the sides
        let (w, h) = if (5..=8).contains(&orientation) {
            (display_height, display_width)
        } else {
            (display_width, display_height)
        };
        let (x, y, cw, ch) = crop_pixels(w, h, rect)?;
        // +repage first: -transverse (7) leaves a page offset behind and -crop measures
        // from it (a 12x22 crop came out 1x1 before this)
        args.extend([
            "+repage".to_string(),
            "-crop".to_string(),
            format!("{cw}x{ch}+{x}+{y}"),
            "+repage".to_string(),
        ]);
    }
    Some(args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{crop_rgba, orient_rgba};
    use std::path::{Path, PathBuf};
    use std::process::Command;

    #[test]
    fn args_shape() {
        assert_eq!(edit_args(10, 20, 1, None).unwrap(), ["-auto-orient"]);
        assert_eq!(
            edit_args(10, 20, 6, None).unwrap(),
            ["-auto-orient", "-rotate", "90"]
        );
        // crop measured after the quarter turn: 20 wide, 10 tall
        assert_eq!(
            edit_args(10, 20, 6, Some((0.5, 0.0, 0.5, 1.0))).unwrap(),
            [
                "-auto-orient",
                "-rotate",
                "90",
                "+repage",
                "-crop",
                "10x10+10+0",
                "+repage"
            ]
        );
        assert!(edit_args(10, 20, 1, Some((0.5, 0.5, 0.0, 0.5))).is_none());
    }

    // ---- against the real magick --------------------------------------------

    /// `magick` to test with: $VITRINE_MAGICK, else the one on PATH.
    fn magick() -> Option<PathBuf> {
        if let Some(p) = std::env::var_os("VITRINE_MAGICK") {
            return Some(PathBuf::from(p));
        }
        let ok = Command::new("magick")
            .arg("-version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        ok.then(|| PathBuf::from("magick"))
    }

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vitrine-g5-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Deterministic noise: every pixel distinct enough that any mapping slip shows.
    fn fixture(w: u32, h: u32) -> Vec<u8> {
        let mut x: u32 = 0x9e37_79b9;
        (0..w * h * 4)
            .map(|i| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                if i % 4 == 3 {
                    255
                } else {
                    (x >> 24) as u8
                }
            })
            .collect()
    }

    fn write_png(path: &Path, rgba: &[u8], w: u32, h: u32) {
        image::RgbaImage::from_raw(w, h, rgba.to_vec())
            .unwrap()
            .save(path)
            .unwrap();
    }

    fn read_png(path: &Path) -> (Vec<u8>, u32, u32) {
        let im = image::open(path).unwrap().to_rgba8();
        let (w, h) = im.dimensions();
        (im.into_raw(), w, h)
    }

    /// Save's geometry: orientation then crop, on display-space pixels.
    fn save_path(
        rgba: &[u8],
        w: u32,
        h: u32,
        orientation: i64,
        crop: Option<(f64, f64, f64, f64)>,
    ) -> (Vec<u8>, u32, u32) {
        let (px, w, h) =
            orient_rgba(rgba, w, h, w * 4, orientation).unwrap_or((rgba.to_vec(), w, h));
        match crop {
            Some(r) => crop_rgba(&px, w, h, w * 4, r).unwrap(),
            None => (px, w, h),
        }
    }

    fn run_magick(m: &Path, input: &Path, args: &[String], out: &Path) {
        let st = Command::new(m)
            .arg(input)
            .args(args)
            .arg(out)
            .status()
            .unwrap();
        assert!(st.success(), "magick failed: {args:?}");
    }

    const CROPS: [Option<(f64, f64, f64, f64)>; 5] = [
        None,
        Some((0.1, 0.2, 0.5, 0.6)),
        Some((1.0 / 3.0, 1.0 / 3.0, 1.0 / 3.0, 1.0 / 3.0)), // .5 rounding on odd sizes
        Some((0.0, 0.0, 1.0, 1.0)),
        Some((0.7, 0.05, 0.9, 0.9)), // runs off the edge: clamped
    ];

    /// Every user orientation × crops, odd sizes, plain PNG: magick == Save, exactly.
    #[test]
    fn magick_matches_save_for_every_orientation_and_crop() {
        let Some(m) = magick() else {
            eprintln!("SKIPPED: no magick (set VITRINE_MAGICK or install ImageMagick)");
            return;
        };
        let dir = scratch("plain");
        for &(w, h) in &[(37u32, 23u32), (8, 13)] {
            let src = fixture(w, h);
            let input = dir.join(format!("in_{w}x{h}.png"));
            write_png(&input, &src, w, h);
            for o in 1..=8 {
                for (ci, crop) in CROPS.iter().enumerate() {
                    let want = save_path(&src, w, h, o, *crop);
                    let out = dir.join(format!("out_{w}_{o}_{ci}.png"));
                    run_magick(&m, &input, &edit_args(w, h, o, *crop).unwrap(), &out);
                    let got = read_png(&out);
                    assert_eq!(
                        (got.1, got.2),
                        (want.1, want.2),
                        "size: {w}x{h} o{o} crop{ci}"
                    );
                    assert!(got.0 == want.0, "pixels differ: {w}x{h} o{o} crop{ci}");
                }
            }
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A file carrying its own EXIF orientation: `-auto-orient` must turn it the way
    /// glycin does (taken as `orient_rgba`), BEFORE the user's orientation and crop.
    /// TIFF keeps the tag losslessly.
    #[test]
    fn magick_applies_the_files_own_orientation_first() {
        let Some(m) = magick() else {
            eprintln!("SKIPPED: no magick (set VITRINE_MAGICK or install ImageMagick)");
            return;
        };
        let dir = scratch("exif");
        let (w, h) = (11u32, 7u32);
        let stored = fixture(w, h);
        let base = dir.join("stored.png");
        write_png(&base, &stored, w, h);
        let names = [
            "",
            "TopLeft",
            "TopRight",
            "BottomRight",
            "BottomLeft",
            "LeftTop",
            "RightTop",
            "RightBottom",
            "LeftBottom",
        ];
        for tag in 2..=8i64 {
            let tagged = dir.join(format!("tag{tag}.tif"));
            let st = Command::new(&m)
                .arg(&base)
                .args(["-orient", names[tag as usize]])
                .arg(&tagged)
                .status()
                .unwrap();
            assert!(st.success());
            // what the viewer shows: the stored pixels turned by the file's tag
            let (shown, sw, sh) = orient_rgba(&stored, w, h, w * 4, tag).unwrap();
            for o in [1i64, 3, 6, 7] {
                for crop in [None, Some((0.2, 0.1, 0.6, 0.7))] {
                    let want = save_path(&shown, sw, sh, o, crop);
                    let out = dir.join(format!("t{tag}_o{o}.png"));
                    run_magick(&m, &tagged, &edit_args(sw, sh, o, crop).unwrap(), &out);
                    let got = read_png(&out);
                    assert_eq!(
                        (got.1, got.2),
                        (want.1, want.2),
                        "size: tag{tag} o{o} {crop:?}"
                    );
                    assert!(got.0 == want.0, "pixels differ: tag{tag} o{o} {crop:?}");
                }
            }
        }
        std::fs::remove_dir_all(&dir).ok();
    }
}
