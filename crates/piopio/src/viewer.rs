//! A picture on its own, to look at closely, on dark as in GNOME's own
//! viewer: pinch, turn the mouse's wheel or double-click to zoom, and drag
//! to move about. From Spoon.

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;

use adw::prelude::*;
use adw::{gdk, glib, gtk};

use crate::i18n::gettext;

/// How far a double click goes in, and how far one can go at all.
const CLOSER: f64 = 2.5;
const MOST: f64 = 10.0;

pub struct Viewer {
    scroll: gtk::ScrolledWindow,
    picture: gtk::Picture,
    /// 1 is all of it in view.
    zoom: Cell<f64>,
}

impl Viewer {
    fn new(picture: gtk::Picture) -> Rc<Self> {
        picture.set_content_fit(gtk::ContentFit::ScaleDown);
        picture.set_can_shrink(true);
        picture.set_size_request(-1, -1);
        picture.remove_css_class("attachment-picture");
        let scroll = gtk::ScrolledWindow::builder()
            .child(&picture)
            .hexpand(true)
            .vexpand(true)
            .build();
        let this = Rc::new(Self {
            scroll,
            picture,
            zoom: Cell::new(1.0),
        });
        this.connect();
        this
    }

    fn connect(self: &Rc<Self>) {
        // They hold the widgets; the widgets mustn't hold them.
        let pinch = gtk::GestureZoom::builder()
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        let before = Rc::new(Cell::new(1.0));
        let (weak, b) = (Rc::downgrade(self), before.clone());
        pinch.connect_begin(move |g, _| {
            if let Some(this) = weak.upgrade() {
                b.set(this.zoom.get());
                // Two fingers zoom; they don't scroll as well.
                g.set_state(gtk::EventSequenceState::Claimed);
            }
        });
        let weak = Rc::downgrade(self);
        pinch.connect_scale_changed(move |g, scale| {
            if let Some(this) = weak.upgrade() {
                let at = g.bounding_box_center().unwrap_or_else(|| this.center());
                this.zoom_to(before.get() * scale, at);
            }
        });
        self.scroll.add_controller(pinch);

        let double = gtk::GestureClick::new();
        let weak = Rc::downgrade(self);
        double.connect_pressed(move |_, n, x, y| {
            if let Some(this) = weak.upgrade().filter(|_| n == 2) {
                let to = if this.zoom.get() > 1.0 { 1.0 } else { CLOSER };
                this.zoom_to(to, (x, y));
            }
        });
        self.scroll.add_controller(double);

        let wheel = gtk::EventControllerScroll::builder()
            .flags(gtk::EventControllerScrollFlags::VERTICAL)
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        let pointer = Rc::new(Cell::new(None));
        let motion = gtk::EventControllerMotion::new();
        let p = pointer.clone();
        motion.connect_motion(move |_, x, y| p.set(Some((x, y))));
        self.scroll.add_controller(motion);
        let weak = Rc::downgrade(self);
        wheel.connect_scroll(move |c, _, dy| {
            // Two fingers on a touchpad move about, as in GNOME's own viewer.
            let ctrl = c
                .current_event_state()
                .contains(gdk::ModifierType::CONTROL_MASK);
            let zooms = ctrl || c.unit() == gdk::ScrollUnit::Wheel;
            match weak.upgrade().filter(|_| zooms) {
                Some(this) => {
                    let at = pointer.get().unwrap_or_else(|| this.center());
                    this.zoom_to(this.zoom.get() * 1.2_f64.powf(-dy), at);
                    glib::Propagation::Stop
                }
                None => glib::Propagation::Proceed,
            }
        });
        self.scroll.add_controller(wheel);

        // Fingers scroll already; this is for the mouse.
        let drag = gtk::GestureDrag::new();
        let from = Rc::new(Cell::new((0.0, 0.0)));
        let (weak, f) = (Rc::downgrade(self), from.clone());
        drag.connect_drag_begin(move |g, _, _| {
            let touch = g.current_event_device().map(|d| d.source());
            if touch == Some(gdk::InputSource::Touchscreen) {
                g.set_state(gtk::EventSequenceState::Denied);
            } else if let Some(this) = weak.upgrade() {
                let (h, v) = (this.scroll.hadjustment(), this.scroll.vadjustment());
                f.set((h.value(), v.value()));
            }
        });
        let weak = Rc::downgrade(self);
        drag.connect_drag_update(move |_, dx, dy| {
            if let Some(this) = weak.upgrade() {
                let (h, v) = from.get();
                this.scroll.hadjustment().set_value(h - dx);
                this.scroll.vadjustment().set_value(v - dy);
            }
        });
        self.scroll.add_controller(drag);
    }

    fn center(&self) -> (f64, f64) {
        let (w, h) = (self.scroll.width(), self.scroll.height());
        (f64::from(w) / 2.0, f64::from(h) / 2.0)
    }

    /// Zooms, leaving what's at a point where it is.
    fn zoom_to(&self, zoom: f64, (x, y): (f64, f64)) {
        let Some(shown) = self.picture.paintable() else {
            return;
        };
        let zoom = zoom.clamp(1.0, MOST);
        let before = self.zoom.replace(zoom);
        let size = (
            f64::from(shown.intrinsic_width()),
            f64::from(shown.intrinsic_height()),
        );
        let view = (
            f64::from(self.scroll.width()),
            f64::from(self.scroll.height()),
        );
        if size.0 <= 0.0 || size.1 <= 0.0 || view.0 <= 0.0 || view.1 <= 0.0 {
            return;
        }
        let fit = (view.0 / size.0).min(view.1 / size.1).min(1.0);
        if zoom <= 1.0 {
            self.picture.set_content_fit(gtk::ContentFit::ScaleDown);
            self.picture.set_size_request(-1, -1);
            return;
        }
        self.picture.set_content_fit(gtk::ContentFit::Contain);
        let (w, h) = (size.0 * fit * zoom, size.1 * fit * zoom);
        self.picture.set_size_request(w as i32, h as i32);
        let place = |bar: &gtk::Adjustment, size: f64, view: f64, at: f64| {
            let value = moved(
                bar.value(),
                at,
                view,
                size * fit * before,
                size * fit * zoom,
            );
            // The new size comes with the next frame; the place needs it now.
            bar.set_upper((size * fit * zoom).max(view));
            bar.set_page_size(view);
            bar.set_value(value);
        };
        place(&self.scroll.hadjustment(), size.0, view.0, x);
        place(&self.scroll.vadjustment(), size.1, view.1, y);
    }
}

/// What can be done with the picture from the viewer's header.
pub struct Actions {
    pub save: Option<Box<dyn Fn()>>,
    pub copy: Option<Box<dyn Fn()>>,
}

/// Shows the picture at `path` over `parent`'s window.
pub fn show(parent: &impl IsA<gtk::Widget>, name: &str, path: &Path, actions: Actions) {
    let picture = if crate::animation::is_animated(path) {
        crate::animation::looping(path)
    } else {
        gtk::Picture::for_filename(path)
    };
    let viewer = Viewer::new(picture);
    let header = adw::HeaderBar::new();
    if let Some(save) = actions.save {
        let button = gtk::Button::builder()
            .icon_name("floppy-symbolic")
            .tooltip_text(gettext("Save As…"))
            .build();
        button.connect_clicked(move |_| save());
        header.pack_start(&button);
    }
    if let Some(copy) = actions.copy {
        let button = gtk::Button::builder()
            .icon_name("edit-copy-symbolic")
            .tooltip_text(gettext("Copy Image"))
            .build();
        button.connect_clicked(move |_| copy());
        header.pack_start(&button);
    }
    let view = adw::ToolbarView::new();
    view.add_top_bar(&header);
    view.set_content(Some(&viewer.scroll));
    let dialog = adw::Dialog::builder()
        .title(name)
        .content_width(1000)
        .content_height(800)
        .child(&view)
        .css_classes(["viewer"])
        .build();
    dialog.present(Some(parent));
    // What the gestures are about has to last as long as the dialog.
    let keep = RefCell::new(Some(viewer));
    dialog.connect_closed(move |_| {
        keep.take();
    });
}

/// Where to scroll to so that what's at a point stays there, as the picture
/// goes from one size to another. It's centered while smaller than the view.
fn moved(value: f64, at: f64, view: f64, before: f64, after: f64) -> f64 {
    let edge = |size: f64| ((view - size) / 2.0).max(0.0);
    let part = (value + at - edge(before)) / before;
    (edge(after) + part * after - at).clamp(0.0, (after - view).max(0.0))
}

#[cfg(test)]
mod tests {
    use super::moved;

    #[test]
    fn zooming_stays_put() {
        // All in view, twice as large around the middle.
        assert_eq!(moved(0.0, 50.0, 100.0, 100.0, 200.0), 50.0);
        // At the edge, it stays at the edge.
        assert_eq!(moved(0.0, 0.0, 100.0, 100.0, 200.0), 0.0);
        assert_eq!(moved(0.0, 100.0, 100.0, 100.0, 200.0), 100.0);
        // Narrower than the view, before and after.
        assert_eq!(moved(0.0, 50.0, 100.0, 20.0, 40.0), 0.0);
        // Further in, and back out again.
        let there = moved(50.0, 30.0, 100.0, 200.0, 400.0);
        assert_eq!(moved(there, 30.0, 100.0, 400.0, 200.0), 50.0);
    }
}
