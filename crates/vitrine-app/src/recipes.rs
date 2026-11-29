//! Colour-tool recipes (PLAN §16.2 `register_filter`, §16.4; groundwork G7): the
//! Lua-free half. A recipe declares typed parameters (the host draws the controls
//! from them) and an `args(params)` function that turns their values into
//! `magick` arguments. This module owns the types, checks every declaration when
//! it is registered, coerces whatever the UI hands back into range before the
//! script sees it, and checks what the script returns before anything runs.
//!
//! Names: a recipe never silently replaces another. Same-named recipes are listed
//! side by side (a script's labelled with its file) with a one-time notice; a
//! script that means to replace a built-in says so with `replaces = "<name>"`.
//!
//! The armour is elsewhere (the helper's own sandbox and policy.xml, G4/G6);
//! these are guardrails that turn an author's mistake into a message naming the
//! script, and keep a recipe from stepping around the runner's
//! temp-file-and-rename (`-write`).
use std::collections::HashMap;

/// The starter set (§16.4: gThumb's Enhance / Adjust Colours / Equalize, plus
/// levels, local contrast, noise reduction, sharpen, blur background, grayscale
/// and convert). Compiled in, so the colour tools are
/// useful with zero scripting; a user recipe with the same `name` replaces one.
pub const STARTER: &[(&str, &str)] = &[
    ("enhance", include_str!("../../../data/recipes/enhance.lua")),
    (
        "adjust-colours",
        include_str!("../../../data/recipes/adjust-colours.lua"),
    ),
    ("levels", include_str!("../../../data/recipes/levels.lua")),
    (
        "equalize",
        include_str!("../../../data/recipes/equalize.lua"),
    ),
    (
        "local-contrast",
        include_str!("../../../data/recipes/local-contrast.lua"),
    ),
    (
        "reduce-noise",
        include_str!("../../../data/recipes/reduce-noise.lua"),
    ),
    ("sharpen", include_str!("../../../data/recipes/sharpen.lua")),
    (
        "blur-background",
        include_str!("../../../data/recipes/blur-background.lua"),
    ),
    (
        "grayscale",
        include_str!("../../../data/recipes/grayscale.lua"),
    ),
    ("convert", include_str!("../../../data/recipes/convert.lua")),
];

/// Most arguments a recipe may return, and the longest one.
pub const MAX_ARGS: usize = 64;
pub const MAX_ARG_LEN: usize = 256;

/// Options that would let a recipe write somewhere other than the result the
/// runner checks and renames, or run magick's own scripting.
const REFUSED: &[&str] = &["-write", "+write", "-script", "-path"];

#[derive(Clone, Debug, PartialEq)]
pub enum ParamKind {
    Float {
        min: f64,
        max: f64,
        step: f64,
    },
    Int {
        min: i64,
        max: i64,
    },
    /// `(value, label)` pairs; the value is what `args` sees.
    Enum {
        options: Vec<(String, String)>,
    },
    Bool,
    /// A shape the user drags on the preview picture. The default (a
    /// [`ParamValue::Region`]) carries where it starts and its shape.
    Region,
}

/// A shape on the picture: left, top, width and height as shares (0–1) of the
/// picture as the recipe sees it (stored rotation and crop already applied),
/// so the same region means the same place on the preview copy and the
/// full-size file.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Region {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    /// An ellipse inscribed in the box; otherwise the box itself.
    pub ellipse: bool,
}

impl Region {
    /// The smallest side a region may have, as a share of the picture.
    pub const MIN: f64 = 0.02;

    /// The name scripts see and declare: `"ellipse"` or `"rect"`.
    pub fn shape(&self) -> &'static str {
        if self.ellipse {
            "ellipse"
        } else {
            "rect"
        }
    }

    /// Whether every number is usable and the box lies inside the picture.
    pub fn is_inside(&self) -> bool {
        let ok = |v: f64| v.is_finite() && (0.0..=1.0).contains(&v);
        ok(self.x)
            && ok(self.y)
            && ok(self.w)
            && ok(self.h)
            && self.w > 0.0
            && self.h > 0.0
            && self.x + self.w <= 1.0 + 1e-9
            && self.y + self.h <= 1.0 + 1e-9
    }

    /// The nearest region that lies inside the picture and is at least
    /// [`Region::MIN`] on a side: the size is clamped first, then the box is
    /// pushed back in. `None` if a number is not finite.
    pub fn clamped(self) -> Option<Region> {
        if ![self.x, self.y, self.w, self.h]
            .iter()
            .all(|v| v.is_finite())
        {
            return None;
        }
        let w = self.w.clamp(Self::MIN, 1.0);
        let h = self.h.clamp(Self::MIN, 1.0);
        Some(Region {
            x: self.x.clamp(0.0, 1.0 - w),
            y: self.y.clamp(0.0, 1.0 - h),
            w,
            h,
            ellipse: self.ellipse,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ParamValue {
    Num(f64),
    Int(i64),
    Text(String),
    Bool(bool),
    Region(Region),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Param {
    /// The name `args` reads it by (`params.brightness`).
    pub key: String,
    /// The control's label.
    pub label: String,
    pub kind: ParamKind,
    pub default: ParamValue,
}

/// A declared parameter, before checking: what the Lua glue read from the table.
#[derive(Clone, Debug, Default)]
pub struct RawParam {
    pub key: Option<String>,
    pub label: Option<String>,
    pub kind: Option<String>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub step: Option<f64>,
    pub default: Option<ParamValue>,
    pub options: Vec<(String, String)>,
    /// A region's `shape = "ellipse" | "rect"`.
    pub shape: Option<String>,
    /// A region's `default = { x =, y =, w =, h = }`.
    pub region: Option<(f64, f64, f64, f64)>,
}

fn is_key(s: &str) -> bool {
    let mut c = s.chars();
    c.next()
        .is_some_and(|f| f.is_ascii_alphabetic() || f == '_')
        && c.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Check one recipe's parameter list. Errors read as the author would fix them.
pub fn check_params(raw: Vec<RawParam>) -> Result<Vec<Param>, String> {
    let mut out: Vec<Param> = Vec::with_capacity(raw.len());
    for (i, r) in raw.into_iter().enumerate() {
        let n = i + 1;
        let key = r.key.ok_or(format!("param {n}: `key` is missing"))?;
        if !is_key(&key) {
            return Err(format!(
                "param {n}: key `{key}` must be a plain name (letters, digits, _)"
            ));
        }
        if out.iter().any(|p| p.key == key) {
            return Err(format!("param `{key}` is declared twice"));
        }
        let label = r
            .label
            .filter(|l| !l.trim().is_empty())
            .unwrap_or_else(|| key.clone());
        let kind_name = r.kind.ok_or(format!(
            "param `{key}`: `type` is missing (float, int, enum, bool or region)"
        ))?;
        let (kind, default) = match kind_name.as_str() {
            "float" | "int" => {
                let (min, max) = match (r.min, r.max) {
                    (Some(a), Some(b)) if a.is_finite() && b.is_finite() && a < b => (a, b),
                    (Some(_), Some(_)) => {
                        return Err(format!("param `{key}`: `min` must be below `max`"))
                    }
                    _ => {
                        return Err(format!(
                            "param `{key}`: a {kind_name} needs `min` and `max`"
                        ))
                    }
                };
                let d = match r.default {
                    Some(ParamValue::Num(v)) => v,
                    Some(ParamValue::Int(v)) => v as f64,
                    None => return Err(format!("param `{key}`: `default` is missing")),
                    Some(_) => return Err(format!("param `{key}`: `default` must be a number")),
                };
                if !(min..=max).contains(&d) {
                    return Err(format!(
                        "param `{key}`: default {d} is outside {min}..{max}"
                    ));
                }
                if kind_name == "int" {
                    if min.fract() != 0.0 || max.fract() != 0.0 || d.fract() != 0.0 {
                        return Err(format!(
                            "param `{key}`: an int's min, max and default must be whole numbers"
                        ));
                    }
                    (
                        ParamKind::Int {
                            min: min as i64,
                            max: max as i64,
                        },
                        ParamValue::Int(d as i64),
                    )
                } else {
                    let step = r.step.filter(|s| *s > 0.0).unwrap_or((max - min) / 100.0);
                    (ParamKind::Float { min, max, step }, ParamValue::Num(d))
                }
            }
            "enum" => {
                if r.options.is_empty() {
                    return Err(format!("param `{key}`: an enum needs `options`"));
                }
                let d = match r.default {
                    Some(ParamValue::Text(v)) => v,
                    None => r.options[0].0.clone(),
                    Some(_) => {
                        return Err(format!(
                            "param `{key}`: `default` must be one of the option values"
                        ))
                    }
                };
                if !r.options.iter().any(|(v, _)| *v == d) {
                    return Err(format!(
                        "param `{key}`: default `{d}` is not one of its options"
                    ));
                }
                (ParamKind::Enum { options: r.options }, ParamValue::Text(d))
            }
            "bool" => {
                let d = match r.default {
                    Some(ParamValue::Bool(b)) => b,
                    None => false,
                    Some(_) => {
                        return Err(format!("param `{key}`: `default` must be true or false"))
                    }
                };
                (ParamKind::Bool, ParamValue::Bool(d))
            }
            "region" => {
                if out.iter().any(|p| p.kind == ParamKind::Region) {
                    return Err(format!(
                        "param `{key}`: a recipe can have one region for now"
                    ));
                }
                let ellipse = match r.shape.as_deref() {
                    None | Some("ellipse") => true,
                    Some("rect") => false,
                    Some(other) => {
                        return Err(format!(
                            "param `{key}`: unknown shape `{other}` (ellipse or rect)"
                        ))
                    }
                };
                if r.default.is_some() {
                    return Err(format!(
                        "param `{key}`: a region's `default` is {{ x =, y =, w =, h = }}"
                    ));
                }
                let (x, y, w, h) = r.region.unwrap_or((0.25, 0.25, 0.5, 0.5));
                let region = Region {
                    x,
                    y,
                    w,
                    h,
                    ellipse,
                };
                if !region.is_inside() || w < Region::MIN || h < Region::MIN {
                    return Err(format!(
                        "param `{key}`: the default region must lie inside the picture \
                         (x, y, w, h are shares from 0 to 1, at least {} wide and high)",
                        Region::MIN
                    ));
                }
                (ParamKind::Region, ParamValue::Region(region))
            }
            other => {
                return Err(format!(
                    "param `{key}`: unknown type `{other}` (float, int, enum, bool or region)"
                ))
            }
        };
        out.push(Param {
            key,
            label,
            kind,
            default,
        });
    }
    Ok(out)
}

/// The values `args` will see: every declared parameter exactly once, in range.
/// Missing or wrong-typed values fall back to the default; numbers are clamped,
/// ints rounded, unknown enum values replaced by the default, regions pushed
/// back inside the picture. The UI can hand in
/// anything and the script still gets something it declared.
pub fn coerce(params: &[Param], given: &HashMap<String, ParamValue>) -> Vec<(String, ParamValue)> {
    params
        .iter()
        .map(|p| {
            let g = given.get(&p.key);
            let v = match (&p.kind, g) {
                (ParamKind::Float { min, max, .. }, Some(ParamValue::Num(v))) if v.is_finite() => {
                    ParamValue::Num(v.clamp(*min, *max))
                }
                (ParamKind::Float { min, max, .. }, Some(ParamValue::Int(v))) => {
                    ParamValue::Num((*v as f64).clamp(*min, *max))
                }
                (ParamKind::Int { min, max }, Some(ParamValue::Int(v))) => {
                    ParamValue::Int((*v).clamp(*min, *max))
                }
                (ParamKind::Int { min, max }, Some(ParamValue::Num(v))) if v.is_finite() => {
                    ParamValue::Int((v.round() as i64).clamp(*min, *max))
                }
                (ParamKind::Enum { options }, Some(ParamValue::Text(v)))
                    if options.iter().any(|(o, _)| o == v) =>
                {
                    ParamValue::Text(v.clone())
                }
                (ParamKind::Bool, Some(ParamValue::Bool(b))) => ParamValue::Bool(*b),
                (ParamKind::Region, Some(ParamValue::Region(r))) => match r.clamped() {
                    Some(r) => ParamValue::Region(r),
                    None => p.default.clone(),
                },
                _ => p.default.clone(),
            };
            (p.key.clone(), v)
        })
        .collect()
}

/// A number as magick reads it: `110`, not `110.0`; `0.5`, not `0.50000001`.
pub fn fmt_num(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        let s = format!("{:.6}", n);
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

/// Check what a recipe's `args` returned. `None` entries are what the Lua glue
/// found where a string or number should have been (named by position).
pub fn check_args(args: Vec<Result<String, String>>) -> Result<Vec<String>, String> {
    if args.len() > MAX_ARGS {
        return Err(format!(
            "args returned {} arguments; the most is {MAX_ARGS}",
            args.len()
        ));
    }
    let mut out = Vec::with_capacity(args.len());
    for (i, a) in args.into_iter().enumerate() {
        let n = i + 1;
        let a = a.map_err(|t| format!("argument {n} is a {t}; expected a string or a number"))?;
        if a.is_empty() {
            return Err(format!("argument {n} is empty"));
        }
        if a.len() > MAX_ARG_LEN {
            return Err(format!(
                "argument {n} is longer than {MAX_ARG_LEN} characters"
            ));
        }
        if a.starts_with('@') {
            return Err(format!(
                "argument {n} (`{a}`) reads a file; recipes only describe the edit"
            ));
        }
        if REFUSED.contains(&a.as_str()) {
            return Err(format!(
                "argument {n} (`{a}`) is not allowed: the host writes the result"
            ));
        }
        out.push(a);
    }
    Ok(out)
}

/// The notices in `now` that were not in `shown` (show these, then remember
/// `now`). A notice that goes away and comes back is shown again.
pub fn fresh_notices(shown: &[String], now: &[String]) -> Vec<String> {
    now.iter().filter(|n| !shown.contains(n)).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn float(key: &str, min: f64, max: f64, d: f64) -> RawParam {
        RawParam {
            key: Some(key.into()),
            kind: Some("float".into()),
            min: Some(min),
            max: Some(max),
            default: Some(ParamValue::Num(d)),
            ..Default::default()
        }
    }

    #[test]
    fn declarations_are_checked() {
        let ok = check_params(vec![float("gamma", 0.2, 5.0, 1.0)]).unwrap();
        assert_eq!(ok[0].label, "gamma", "label defaults to the key");
        assert!(matches!(ok[0].kind, ParamKind::Float { step, .. } if (step - 0.048).abs() < 1e-9));

        let err = |r: Vec<RawParam>| check_params(r).unwrap_err();
        assert!(err(vec![float("g", 5.0, 1.0, 2.0)]).contains("below"));
        assert!(err(vec![float("g", 0.0, 1.0, 2.0)]).contains("outside"));
        assert!(err(vec![float("g", 0.0, 1.0, 0.5), float("g", 0.0, 1.0, 0.5)]).contains("twice"));
        assert!(err(vec![float("two words", 0.0, 1.0, 0.5)]).contains("plain name"));
        let mut bad = float("g", 0.0, 1.0, 0.5);
        bad.kind = Some("colour".into());
        assert!(err(vec![bad]).contains("unknown type"));
        let mut i = float("n", 0.0, 10.0, 2.5);
        i.kind = Some("int".into());
        assert!(err(vec![i]).contains("whole"));
        let e = RawParam {
            key: Some("m".into()),
            kind: Some("enum".into()),
            options: vec![("a".into(), "A".into())],
            default: Some(ParamValue::Text("b".into())),
            ..Default::default()
        };
        assert!(err(vec![e]).contains("not one of"));
    }

    #[test]
    fn values_are_coerced_into_what_was_declared() {
        let p = check_params(vec![
            float("gamma", 0.2, 5.0, 1.0),
            RawParam {
                key: Some("sat".into()),
                kind: Some("int".into()),
                min: Some(0.0),
                max: Some(200.0),
                default: Some(ParamValue::Int(100)),
                ..Default::default()
            },
            RawParam {
                key: Some("mode".into()),
                kind: Some("enum".into()),
                options: vec![("a".into(), "A".into()), ("b".into(), "B".into())],
                ..Default::default()
            },
        ])
        .unwrap();
        let given: HashMap<_, _> = [
            ("gamma".to_string(), ParamValue::Num(99.0)),
            ("sat".to_string(), ParamValue::Num(150.6)),
            ("mode".to_string(), ParamValue::Text("zzz".into())),
            ("extra".to_string(), ParamValue::Bool(true)),
        ]
        .into();
        assert_eq!(
            coerce(&p, &given),
            [
                ("gamma".to_string(), ParamValue::Num(5.0)),
                ("sat".to_string(), ParamValue::Int(151)),
                ("mode".to_string(), ParamValue::Text("a".into())),
            ]
        );
        assert_eq!(
            coerce(&p, &HashMap::new())[1].1,
            ParamValue::Int(100),
            "missing = default"
        );
    }

    fn region(key: &str) -> RawParam {
        RawParam {
            key: Some(key.into()),
            kind: Some("region".into()),
            ..Default::default()
        }
    }

    #[test]
    fn a_region_is_declared_checked_and_kept_inside_the_picture() {
        // no shape, no default: an ellipse over the middle
        let p = check_params(vec![region("area")]).unwrap();
        assert_eq!(p[0].kind, ParamKind::Region);
        assert_eq!(
            p[0].default,
            ParamValue::Region(Region {
                x: 0.25,
                y: 0.25,
                w: 0.5,
                h: 0.5,
                ellipse: true
            })
        );
        let mut rect = region("area");
        rect.shape = Some("rect".into());
        rect.region = Some((0.0, 0.5, 1.0, 0.5));
        let p = check_params(vec![rect]).unwrap();
        assert!(matches!(p[0].default, ParamValue::Region(r) if !r.ellipse && r.y == 0.5));

        let err = |r: RawParam| check_params(vec![r]).unwrap_err();
        let mut bad = region("a");
        bad.shape = Some("star".into());
        assert!(err(bad).contains("unknown shape"));
        let mut bad = region("a");
        bad.region = Some((0.8, 0.0, 0.5, 0.5));
        assert!(err(bad).contains("inside the picture"));
        let mut bad = region("a");
        bad.region = Some((0.1, 0.1, f64::NAN, 0.5));
        assert!(err(bad).contains("inside the picture"));
        let mut bad = region("a");
        bad.default = Some(ParamValue::Num(1.0));
        assert!(err(bad).contains("x =, y =, w =, h ="));
        assert!(check_params(vec![region("a"), region("b")])
            .unwrap_err()
            .contains("one region"));

        // whatever the UI hands back is pushed inside; nonsense is the default
        let given = |r: Region| {
            let g: HashMap<_, _> = [("area".to_string(), ParamValue::Region(r))].into();
            match coerce(&p, &g)[0].1 {
                ParamValue::Region(r) => r,
                _ => unreachable!(),
            }
        };
        let dragged_off = given(Region {
            x: 0.9,
            y: -0.2,
            w: 0.4,
            h: 0.001,
            ellipse: true,
        });
        assert_eq!(
            (dragged_off.x, dragged_off.y, dragged_off.w, dragged_off.h),
            (0.6, 0.0, 0.4, Region::MIN)
        );
        assert!(dragged_off.ellipse, "the shape the user chose is kept");
        let nonsense = given(Region {
            x: f64::NAN,
            y: 0.0,
            w: 0.5,
            h: 0.5,
            ellipse: true,
        });
        assert!(
            !nonsense.ellipse && nonsense.y == 0.5,
            "falls back to the default"
        );
    }

    #[test]
    fn notices_are_shown_once_per_change() {
        let a = vec!["one".to_string()];
        let ab = vec!["one".to_string(), "two".to_string()];
        assert_eq!(fresh_notices(&[], &a), ["one"]);
        assert!(fresh_notices(&a, &a).is_empty(), "a reload repeats nothing");
        assert_eq!(fresh_notices(&a, &ab), ["two"]);
    }

    #[test]
    fn numbers_read_as_magick_expects() {
        assert_eq!(fmt_num(110.0), "110");
        assert_eq!(fmt_num(0.5), "0.5");
        assert_eq!(fmt_num(1.0 / 3.0), "0.333333");
        assert_eq!(fmt_num(-12.0), "-12");
    }

    #[test]
    fn returned_args_are_checked() {
        let ok = |v: &[&str]| v.iter().map(|s| Ok(s.to_string())).collect::<Vec<_>>();
        assert_eq!(
            check_args(ok(&["-modulate", "110,100,100"])).unwrap(),
            ["-modulate", "110,100,100"]
        );
        assert!(check_args(ok(&["-write", "/tmp/x.png"]))
            .unwrap_err()
            .contains("not allowed"));
        assert!(check_args(ok(&["@/etc/passwd"]))
            .unwrap_err()
            .contains("reads a file"));
        assert!(check_args(ok(&[""])).unwrap_err().contains("empty"));
        assert!(check_args(vec![Err("table".into())])
            .unwrap_err()
            .contains("argument 1 is a table"));
        assert!(check_args(ok(&vec!["-x"; 65]))
            .unwrap_err()
            .contains("the most is"));
        assert!(
            check_args(vec![]).unwrap().is_empty(),
            "no arguments = no change, allowed"
        );
    }
}
