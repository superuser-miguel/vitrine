//! `VitrineCompareView` — one picture drawn twice, split by a divider: left of
//! it the image as it is ("before"), right of it the processed one ("after").
//! Drag the divider, click anywhere to move it there, or use the arrow keys.
//!
//! Both textures are drawn into the same rectangle (fitted inside the widget,
//! never enlarged), so the two halves line up pixel for pixel. With no "after"
//! the "before" fills both sides: an unchanged picture, not an empty half.

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, glib, graphene, gsk};

/// How far an arrow key moves the divider.
const KEY_STEP: f64 = 0.02;
/// Diameter of the round handle on the divider.
const HANDLE: f32 = 28.0;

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
    }

    impl Default for VitrineCompareView {
        fn default() -> Self {
            Self {
                before: RefCell::new(None),
                after: RefCell::new(None),
                split: Cell::new(0.5),
                drag_from: Cell::new(0.5),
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
                move |_, x, _| {
                    obj.grab_focus();
                    // A press moves the divider there, then the drag carries it.
                    if let Some(fraction) = obj.fraction_at(x) {
                        obj.set_split(fraction);
                    }
                    obj.imp().drag_from.set(x);
                }
            ));
            drag.connect_drag_update(glib::clone!(
                #[weak]
                obj,
                move |_, dx, _| {
                    let x = obj.imp().drag_from.get() + dx;
                    if let Some(fraction) = obj.fraction_at(x) {
                        obj.set_split(fraction);
                    }
                }
            ));
            obj.add_controller(drag);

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

#[cfg(test)]
mod tests {
    use super::fit;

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
