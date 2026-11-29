//! `VitrineCompareView` — one picture drawn twice, split by a divider: left of
//! it the image as it is ("before"), right of it the processed one ("after").
//! Drag the divider, click anywhere to move it there, or use the arrow keys.
//!
//! Both textures are drawn into the same rectangle (fitted inside the widget,
//! never enlarged), so the two halves line up pixel for pixel. With no "after"
//! the "before" fills both sides: an unchanged picture, not an empty half.
//!
//! A recipe with a region parameter also puts a **shape** on the picture (an
//! ellipse or a rectangle, [`Region`]): drag inside it to move it, drag one of
//! its eight handles to resize it. The divider keeps its round handle and a
//! strip along its line, and any press outside the shape, so both can be
//! reached wherever they overlap.

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, glib, graphene, gsk};

use crate::recipes::Region;

/// How far an arrow key moves the divider.
const KEY_STEP: f64 = 0.02;
/// Diameter of the round handle on the divider.
const HANDLE: f32 = 28.0;
/// How close (px) a press must be to the divider's line to take the divider
/// when it lies over the shape.
const DIVIDER_GRAB: f64 = 8.0;
/// Side of a shape handle as drawn, and how close (px) a press must be to
/// its centre to take it.
const GRIP: f32 = 9.0;
const GRIP_GRAB: f64 = 12.0;

/// Called with the shape each time the user moves or resizes it.
type RegionChanged = Box<dyn Fn(Region)>;

/// What a press on the picture takes hold of.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Grab {
    Divider,
    /// The whole shape.
    Move,
    /// One of the shape's eight handles: which edges it carries, per axis
    /// (-1 the left/top edge, 1 the right/bottom edge, 0 neither).
    Resize(i8, i8),
}

mod imp {
    use super::*;
    use std::cell::{Cell, RefCell};

    pub struct VitrineCompareView {
        pub before: RefCell<Option<gdk::Texture>>,
        pub after: RefCell<Option<gdk::Texture>>,
        /// Where the divider is, 0 (all "after") to 1 (all "before").
        pub split: Cell<f64>,
        /// The divider's position when a drag began.
        pub drag_from: Cell<f64>,
        /// The shape a recipe's region parameter puts on the picture.
        pub region: Cell<Option<Region>>,
        /// What the drag in progress holds, and the shape as it began.
        pub grab: Cell<Grab>,
        pub region_from: Cell<Option<Region>>,
        /// Told each time the user moves or resizes the shape.
        pub region_changed: RefCell<Option<RegionChanged>>,
    }

    impl Default for VitrineCompareView {
        fn default() -> Self {
            Self {
                before: RefCell::new(None),
                after: RefCell::new(None),
                split: Cell::new(0.5),
                drag_from: Cell::new(0.5),
                region: Cell::new(None),
                grab: Cell::new(Grab::Divider),
                region_from: Cell::new(None),
                region_changed: RefCell::new(None),
            }
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for VitrineCompareView {
        const NAME: &'static str = "VitrineCompareView";
        type Type = super::VitrineCompareView;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for VitrineCompareView {
        fn constructed(&self) {
            self.parent_constructed();
            let obj = self.obj();
            obj.set_focusable(true);
            obj.set_cursor_from_name(Some("col-resize"));
            obj.set_hexpand(true);
            obj.set_vexpand(true);

            let drag = gtk::GestureDrag::new();
            drag.connect_drag_begin(glib::clone!(
                #[weak]
                obj,
                move |_, x, y| {
                    obj.grab_focus();
                    let imp = obj.imp();
                    let grab = obj.grab_at(x, y);
                    imp.grab.set(grab);
                    imp.region_from.set(imp.region.get());
                    if grab == Grab::Divider {
                        // A press moves the divider there, then the drag carries it.
                        if let Some(fraction) = obj.fraction_at(x) {
                            obj.set_split(fraction);
                        }
                    }
                    imp.drag_from.set(x);
                }
            ));
            drag.connect_drag_update(glib::clone!(
                #[weak]
                obj,
                move |_, dx, dy| {
                    let imp = obj.imp();
                    let grab = imp.grab.get();
                    if grab == Grab::Divider {
                        let x = imp.drag_from.get() + dx;
                        if let Some(fraction) = obj.fraction_at(x) {
                            obj.set_split(fraction);
                        }
                        return;
                    }
                    let (Some(from), Some(area)) = (imp.region_from.get(), obj.picture_area())
                    else {
                        return;
                    };
                    let to = dragged(
                        from,
                        grab,
                        dx / area.width() as f64,
                        dy / area.height() as f64,
                    );
                    if imp.region.get() != Some(to) {
                        imp.region.set(Some(to));
                        obj.queue_draw();
                        if let Some(changed) = imp.region_changed.borrow().as_ref() {
                            changed(to);
                        }
                    }
                }
            ));
            obj.add_controller(drag);

            // The pointer says what a press here would take.
            let motion = gtk::EventControllerMotion::new();
            motion.connect_motion(glib::clone!(
                #[weak]
                obj,
                move |_, x, y| {
                    obj.set_cursor_from_name(Some(match obj.grab_at(x, y) {
                        Grab::Divider => "col-resize",
                        Grab::Move => "move",
                        Grab::Resize(-1, -1) | Grab::Resize(1, 1) => "nwse-resize",
                        Grab::Resize(1, -1) | Grab::Resize(-1, 1) => "nesw-resize",
                        Grab::Resize(_, 0) => "ew-resize",
                        Grab::Resize(..) => "ns-resize",
                    }));
                }
            ));
            obj.add_controller(motion);

            let keys = gtk::EventControllerKey::new();
            keys.connect_key_pressed(glib::clone!(
                #[weak]
                obj,
                #[upgrade_or]
                glib::Propagation::Proceed,
                move |_, key, _, _| {
                    use gdk::Key;
                    let split = obj.split();
                    let to = match key {
                        Key::Left | Key::KP_Left => split - KEY_STEP,
                        Key::Right | Key::KP_Right => split + KEY_STEP,
                        Key::Home | Key::KP_Home => 0.0,
                        Key::End | Key::KP_End => 1.0,
                        _ => return glib::Propagation::Proceed,
                    };
                    obj.set_split(to);
                    glib::Propagation::Stop
                }
            ));
            obj.add_controller(keys);
        }
    }

    impl WidgetImpl for VitrineCompareView {
        fn measure(&self, _orientation: gtk::Orientation, _for_size: i32) -> (i32, i32, i32, i32) {
            // No minimum of its own: it takes what the page gives it.
            (0, 240, -1, -1)
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let obj = self.obj();
            let before = self.before.borrow();
            let Some(before) = before.as_ref() else {
                return;
            };
            let Some(area) = obj.picture_area() else {
                return;
            };
            let after = self.after.borrow();
            let after = after.as_ref().unwrap_or(before);
            let (x, y, w, h) = (area.x(), area.y(), area.width(), area.height());
            let divider = x + (self.split.get() as f32 * w).round();

            snapshot.push_clip(&graphene::Rect::new(x, y, divider - x, h));
            snapshot.append_texture(before, &area);
            snapshot.pop();
            snapshot.push_clip(&graphene::Rect::new(divider, y, x + w - divider, h));
            snapshot.append_texture(after, &area);
            snapshot.pop();

            // The divider: a white line with a dark edge, readable on any picture.
            let dark = gdk::RGBA::new(0.0, 0.0, 0.0, 0.45);
            let light = gdk::RGBA::new(1.0, 1.0, 1.0, 1.0);
            snapshot.append_color(&dark, &graphene::Rect::new(divider - 2.0, y, 4.0, h));
            snapshot.append_color(&light, &graphene::Rect::new(divider - 1.0, y, 2.0, h));
            let centre = y + h / 2.0;
            for (colour, size) in [(dark, HANDLE + 2.0), (light, HANDLE)] {
                let circle =
                    graphene::Rect::new(divider - size / 2.0, centre - size / 2.0, size, size);
                snapshot.push_rounded_clip(&gsk::RoundedRect::from_rect(circle, size / 2.0));
                snapshot.append_color(&colour, &circle);
                snapshot.pop();
            }
            // Two small arrowheads on the handle: it moves sideways.
            let grip = gdk::RGBA::new(0.0, 0.0, 0.0, 0.7);
            for side in [-1.0f32, 1.0] {
                for (i, half) in [4.0f32, 3.0, 2.0, 1.0].into_iter().enumerate() {
                    let px = divider + side * (4.0 + i as f32) - 0.5;
                    snapshot.append_color(
                        &grip,
                        &graphene::Rect::new(px, centre - half, 1.0, half * 2.0),
                    );
                }
            }

            // The shape, over both halves: its outline (and, for an ellipse,
            // the box its handles sit on), white with a dark edge.
            let Some(region) = self.region.get() else {
                return;
            };
            let frame = graphene::Rect::new(
                x + region.x as f32 * w,
                y + region.y as f32 * h,
                region.w as f32 * w,
                region.h as f32 * h,
            );
            let outline = gsk::PathBuilder::new();
            if region.ellipse {
                // a rounded rectangle whose corners are half its size
                let radius = graphene::Size::new(frame.width() / 2.0, frame.height() / 2.0);
                outline.add_rounded_rect(&gsk::RoundedRect::new(
                    frame, radius, radius, radius, radius,
                ));
                let faint = gsk::PathBuilder::new();
                faint.add_rect(&frame);
                snapshot.append_stroke(
                    &faint.to_path(),
                    &gsk::Stroke::new(1.0),
                    &gdk::RGBA::new(1.0, 1.0, 1.0, 0.45),
                );
            } else {
                outline.add_rect(&frame);
            }
            let outline = outline.to_path();
            snapshot.append_stroke(&outline, &gsk::Stroke::new(4.0), &dark);
            snapshot.append_stroke(&outline, &gsk::Stroke::new(2.0), &light);
            for (hx, hy) in HANDLES {
                let cx = frame.x() + frame.width() * (hx as f32 + 1.0) / 2.0;
                let cy = frame.y() + frame.height() * (hy as f32 + 1.0) / 2.0;
                for (colour, size) in [(dark, GRIP + 2.0), (light, GRIP)] {
                    snapshot.append_color(
                        &colour,
                        &graphene::Rect::new(cx - size / 2.0, cy - size / 2.0, size, size),
                    );
                }
            }
        }
    }
}

glib::wrapper! {
    pub struct VitrineCompareView(ObjectSubclass<imp::VitrineCompareView>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Default for VitrineCompareView {
    fn default() -> Self {
        glib::Object::new()
    }
}

impl VitrineCompareView {
    /// Show `before`, and `after` right of the divider (`None`: unchanged).
    pub fn set_textures(&self, before: Option<gdk::Texture>, after: Option<gdk::Texture>) {
        *self.imp().before.borrow_mut() = before;
        *self.imp().after.borrow_mut() = after;
        self.queue_draw();
    }

    /// Replace only the processed side.
    pub fn set_after(&self, after: Option<gdk::Texture>) {
        *self.imp().after.borrow_mut() = after;
        self.queue_draw();
    }

    pub fn split(&self) -> f64 {
        self.imp().split.get()
    }

    pub fn set_split(&self, fraction: f64) {
        let fraction = fraction.clamp(0.0, 1.0);
        if (fraction - self.imp().split.get()).abs() > f64::EPSILON {
            self.imp().split.set(fraction);
            self.queue_draw();
        }
    }

    /// Put a shape on the picture (`None`: no shape). Does not report a change.
    pub fn set_region(&self, region: Option<Region>) {
        if self.imp().region.get() != region {
            self.imp().region.set(region);
            self.queue_draw();
        }
    }

    /// Call `changed` each time the user moves or resizes the shape.
    pub fn connect_region_changed(&self, changed: impl Fn(Region) + 'static) {
        *self.imp().region_changed.borrow_mut() = Some(Box::new(changed));
    }

    /// What a press at widget position (`x`, `y`) takes hold of.
    fn grab_at(&self, x: f64, y: f64) -> Grab {
        let (Some(region), Some(area)) = (self.imp().region.get(), self.picture_area()) else {
            return Grab::Divider;
        };
        grab(
            region,
            (
                area.x() as f64,
                area.y() as f64,
                area.width() as f64,
                area.height() as f64,
            ),
            self.split(),
            x,
            y,
        )
    }

    /// Where the picture is drawn: fitted inside the widget, centred, never
    /// enlarged past its own pixels.
    fn picture_area(&self) -> Option<graphene::Rect> {
        let before = self.imp().before.borrow();
        let texture = before.as_ref()?;
        let (x, y, w, h) = fit(
            texture.width() as f64,
            texture.height() as f64,
            self.width() as f64,
            self.height() as f64,
        )?;
        Some(graphene::Rect::new(x as f32, y as f32, w as f32, h as f32))
    }

    /// The divider position a pointer at widget-x `x` asks for.
    fn fraction_at(&self, x: f64) -> Option<f64> {
        let area = self.picture_area()?;
        Some(((x - area.x() as f64) / area.width() as f64).clamp(0.0, 1.0))
    }
}

/// Fit a `tw`×`th` picture inside `w`×`h`: `(x, y, width, height)`, centred,
/// aspect kept, scaled down if needed and never up. `None` if either is empty.
pub fn fit(tw: f64, th: f64, w: f64, h: f64) -> Option<(f64, f64, f64, f64)> {
    if tw <= 0.0 || th <= 0.0 || w <= 0.0 || h <= 0.0 {
        return None;
    }
    let scale = (w / tw).min(h / th).min(1.0);
    let (dw, dh) = ((tw * scale).round(), (th * scale).round());
    Some((((w - dw) / 2.0).round(), ((h - dh) / 2.0).round(), dw, dh))
}

/// The shape's eight handles: corners and the middle of each side.
const HANDLES: [(i8, i8); 8] = [
    (-1, -1),
    (0, -1),
    (1, -1),
    (-1, 0),
    (1, 0),
    (-1, 1),
    (0, 1),
    (1, 1),
];

/// What a press at (`px`, `py`) takes, for `region` on a picture drawn at
/// `area` (x, y, width, height) with the divider at `split`: a handle first,
/// then the divider (its round handle, or a strip along its line), then the
/// shape itself; anywhere else moves the divider there.
pub fn grab(region: Region, area: (f64, f64, f64, f64), split: f64, px: f64, py: f64) -> Grab {
    let (ax, ay, aw, ah) = area;
    let (left, top) = (ax + region.x * aw, ay + region.y * ah);
    let (width, height) = (region.w * aw, region.h * ah);
    for (hx, hy) in HANDLES {
        let cx = left + width * (hx as f64 + 1.0) / 2.0;
        let cy = top + height * (hy as f64 + 1.0) / 2.0;
        if (px - cx).abs() <= GRIP_GRAB && (py - cy).abs() <= GRIP_GRAB {
            return Grab::Resize(hx, hy);
        }
    }
    let divider = ax + split * aw;
    let on_handle = (px - divider).hypot(py - (ay + ah / 2.0)) <= HANDLE as f64 / 2.0 + 2.0;
    if on_handle || (px - divider).abs() <= DIVIDER_GRAB {
        return Grab::Divider;
    }
    let inside = px >= left && px <= left + width && py >= top && py <= top + height;
    if inside {
        Grab::Move
    } else {
        Grab::Divider
    }
}

/// The shape `from` after a drag of (`dx`, `dy`) shares of the picture holding
/// `grab`. Moving keeps the size and stops at the picture's edges; a handle
/// carries its edges, stopping at the picture's edge and at the smallest size
/// short of the opposite edge.
pub fn dragged(from: Region, grab: Grab, dx: f64, dy: f64) -> Region {
    let edge = |lo: f64, size: f64, which: i8, d: f64| -> (f64, f64) {
        let hi = lo + size;
        match which {
            -1 => {
                let lo = (lo + d).clamp(0.0, hi - Region::MIN);
                (lo, hi - lo)
            }
            1 => {
                let hi = (hi + d).clamp(lo + Region::MIN, 1.0);
                (lo, hi - lo)
            }
            _ => (lo, size),
        }
    };
    match grab {
        Grab::Divider => from,
        Grab::Move => Region {
            x: (from.x + dx).clamp(0.0, 1.0 - from.w),
            y: (from.y + dy).clamp(0.0, 1.0 - from.h),
            ..from
        },
        Grab::Resize(hx, hy) => {
            let (x, w) = edge(from.x, from.w, hx, dx);
            let (y, h) = edge(from.y, from.h, hy, dy);
            Region { x, y, w, h, ..from }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{dragged, fit, grab, Grab};
    use crate::recipes::Region;

    const SHAPE: Region = Region {
        x: 0.25,
        y: 0.25,
        w: 0.5,
        h: 0.5,
        ellipse: true,
    };

    #[test]
    fn a_press_takes_a_handle_then_the_divider_then_the_shape() {
        // a 400×200 picture drawn at (100, 50); the shape is 200..400 × 100..200
        let area = (100.0, 50.0, 400.0, 200.0);
        let at = |split: f64, x: f64, y: f64| grab(SHAPE, area, split, x, y);
        assert_eq!(at(0.1, 200.0, 100.0), Grab::Resize(-1, -1));
        assert_eq!(at(0.1, 405.0, 150.0), Grab::Resize(1, 0));
        assert_eq!(at(0.1, 300.0, 196.0), Grab::Resize(0, 1));
        assert_eq!(at(0.1, 300.0, 150.0), Grab::Move);
        assert_eq!(at(0.1, 150.0, 150.0), Grab::Divider, "outside the shape");
        // the divider through the middle of the shape: its line and its round
        // handle win there, the shape beside them, and a handle over the line
        assert_eq!(at(0.5, 303.0, 120.0), Grab::Divider);
        assert_eq!(at(0.5, 312.0, 150.0), Grab::Divider, "the round handle");
        assert_eq!(at(0.5, 330.0, 120.0), Grab::Move);
        assert_eq!(at(0.5, 300.0, 100.0), Grab::Resize(0, -1));
    }

    #[test]
    fn dragging_moves_or_resizes_inside_the_picture() {
        let near = |a: f64, b: f64| (a - b).abs() < 1e-9;
        let moved = dragged(SHAPE, Grab::Move, 0.1, -0.1);
        assert!(near(moved.x, 0.35) && near(moved.y, 0.15) && near(moved.w, 0.5));
        let stopped = dragged(SHAPE, Grab::Move, 5.0, -5.0);
        assert!(
            near(stopped.x, 0.5) && near(stopped.y, 0.0),
            "stops at the edges"
        );

        // the right-bottom corner carries two edges, the left side one
        let grown = dragged(SHAPE, Grab::Resize(1, 1), 0.1, 0.2);
        assert!(near(grown.x, 0.25) && near(grown.w, 0.6) && near(grown.h, 0.7));
        let left = dragged(SHAPE, Grab::Resize(-1, 0), -0.1, 0.3);
        assert!(near(left.x, 0.15) && near(left.w, 0.6) && near(left.y, 0.25) && near(left.h, 0.5));
        // past the opposite edge: the smallest size, the far edge unmoved
        let crossed = dragged(SHAPE, Grab::Resize(-1, -1), 0.9, 0.9);
        assert!(near(crossed.w, Region::MIN) && near(crossed.x + crossed.w, 0.75));
        // past the picture's edge: stops there
        let out = dragged(SHAPE, Grab::Resize(1, 1), 2.0, 2.0);
        assert!(near(out.x + out.w, 1.0) && near(out.y + out.h, 1.0));
        assert!(moved.ellipse && grown.ellipse, "the shape is kept");
    }

    #[test]
    fn the_picture_is_fitted_centred_and_never_enlarged() {
        // wider than the space: width-bound, centred vertically
        assert_eq!(
            fit(1024.0, 512.0, 512.0, 512.0),
            Some((0.0, 128.0, 512.0, 256.0))
        );
        // taller than the space: height-bound, centred horizontally
        assert_eq!(
            fit(500.0, 1000.0, 600.0, 500.0),
            Some((175.0, 0.0, 250.0, 500.0))
        );
        // smaller than the space: its own size, centred
        assert_eq!(
            fit(100.0, 50.0, 400.0, 300.0),
            Some((150.0, 125.0, 100.0, 50.0))
        );
        // nothing to draw into, or nothing to draw
        assert_eq!(fit(100.0, 50.0, 0.0, 300.0), None);
        assert_eq!(fit(0.0, 50.0, 400.0, 300.0), None);
    }
}
