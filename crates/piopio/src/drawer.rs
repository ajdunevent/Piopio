//! Something above which a panel can slide in from below.
//!
//! A revealer changes the height of what's in it from frame to frame, and one
//! that wants as much room as there is gets some of it at once. Here the panel
//! always has the height it will have in the end, and only moves.

use std::cell::{Cell, OnceCell, RefCell};

use adw::prelude::*;
use adw::subclass::prelude::*;
use adw::{glib, gtk};

use crate::chat::content_width;

/// How long it takes, in milliseconds.
const TIME: u32 = 250;
/// How much more than half of the height the panel gets.
const MORE: i32 = 62;

/// Beside the messages. See style.css.
const EDGE: i32 = 12;

/// How wide the panel is with this much room.
pub fn panel_width(room: i32) -> i32 {
    content_width((room - 2 * EDGE).max(0))
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Drawer {
        pub(super) main: OnceCell<gtk::Widget>,
        pub(super) panel: OnceCell<gtk::Widget>,
        pub(super) open: Cell<bool>,
        /// How much of the panel shows, from 0 to 1.
        pub(super) part: Cell<f64>,
        pub(super) moving: RefCell<Option<adw::TimedAnimation>>,
        pub(super) closed: RefCell<Option<Box<dyn Fn()>>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Drawer {
        const NAME: &'static str = "PiopioDrawer";
        type Type = super::Drawer;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for Drawer {
        fn dispose(&self) {
            for child in [self.main.get(), self.panel.get()].into_iter().flatten() {
                child.unparent();
            }
        }
    }

    impl WidgetImpl for Drawer {
        fn request_mode(&self) -> gtk::SizeRequestMode {
            gtk::SizeRequestMode::HeightForWidth
        }

        fn measure(&self, orientation: gtk::Orientation, size: i32) -> (i32, i32, i32, i32) {
            let (Some(main), Some(panel)) = (self.main.get(), self.panel.get()) else {
                return (0, 0, -1, -1);
            };
            let (min, natural, ..) = main.measure(orientation, size);
            // The panel makes do with the height there is.
            let least = match orientation {
                gtk::Orientation::Horizontal if panel.is_visible() => {
                    panel.measure(orientation, -1).0
                }
                _ => 0,
            };
            (min.max(least), natural.max(least), -1, -1)
        }

        fn size_allocate(&self, width: i32, height: i32, _: i32) {
            let (Some(main), Some(panel)) = (self.main.get(), self.panel.get()) else {
                return;
            };
            let mut shows = 0;
            if panel.is_visible() {
                // As wide as the messages.
                let wide = panel_width(width);
                let least = panel.measure(gtk::Orientation::Vertical, wide).0;
                let tall = (height / 2 + MORE).min(height).max(least);
                shows = (f64::from(tall) * self.part.get()).round() as i32;
                let at = gtk::gdk::Rectangle::new((width - wide) / 2, height - shows, wide, tall);
                panel.size_allocate(&at, -1);
            }
            let least = main.measure(gtk::Orientation::Vertical, width).0;
            let at = gtk::gdk::Rectangle::new(0, 0, width, (height - shows).max(least));
            main.size_allocate(&at, -1);
        }
    }
}

glib::wrapper! {
    pub struct Drawer(ObjectSubclass<imp::Drawer>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Drawer {
    /// `closed`: called when the panel is gone.
    pub fn new(
        main: &impl IsA<gtk::Widget>,
        panel: &impl IsA<gtk::Widget>,
        closed: impl Fn() + 'static,
    ) -> Self {
        let this: Self = glib::Object::new();
        this.set_overflow(gtk::Overflow::Hidden);
        this.set_vexpand(true);
        let imp = this.imp();
        main.set_parent(&this);
        let _ = imp.main.set(main.clone().upcast());
        panel.set_visible(false);
        panel.set_parent(&this);
        let _ = imp.panel.set(panel.clone().upcast());
        imp.closed.replace(Some(Box::new(closed)));
        this
    }

    pub fn is_open(&self) -> bool {
        self.imp().open.get()
    }

    pub fn set_open(&self, open: bool) {
        let imp = self.imp();
        if imp.open.replace(open) == open {
            return;
        }
        if open && let Some(panel) = imp.panel.get() {
            panel.set_visible(true);
        }
        let weak = self.downgrade();
        let move_to = adw::CallbackAnimationTarget::new(move |part| {
            if let Some(this) = weak.upgrade() {
                this.imp().part.set(part);
                this.queue_allocate();
            }
        });
        let to = if open { 1.0 } else { 0.0 };
        let moving = adw::TimedAnimation::new(self, imp.part.get(), to, TIME, move_to);
        let weak = self.downgrade();
        moving.connect_done(move |_| {
            let Some(this) = weak.upgrade().filter(|t| !t.is_open()) else {
                return;
            };
            if let Some(panel) = this.imp().panel.get() {
                panel.set_visible(false);
            }
            if let Some(f) = &*this.imp().closed.borrow() {
                f();
            }
        });
        if let Some(before) = imp.moving.replace(Some(moving.clone())) {
            before.pause();
        }
        moving.play();
    }
}
