//! Who has read up to a message in a group chat: a small stack of their
//! pictures beside it, and a list of them with when.

use adw::prelude::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use adw::{gdk, glib, gtk};

use crate::i18n::{fill, gettext};

/// How wide the pictures are, how far apart, and how many show.
pub const SIZE: i32 = 18;
const STEP: i32 = 9;
const MAX: usize = 4;

/// `people` (name, when in milliseconds), first to read first. The first in
/// front at the bottom, later ones behind, each a bit higher; dots in the
/// last place if there are more. A click lists them all.
pub fn stack(
    people: &[(String, i64)],
    picture: &dyn Fn(&str) -> Option<gdk::Texture>,
) -> gtk::Widget {
    let shown = people.len().min(MAX);
    let more = people.len() > MAX;
    let pictures = gtk::Fixed::builder()
        .width_request(SIZE)
        .height_request(SIZE + STEP * (shown as i32 - 1))
        .build();
    for (i, (name, _)) in people.iter().take(shown).enumerate().rev() {
        let y = f64::from(STEP) * (shown - 1 - i) as f64;
        if more && i == MAX - 1 {
            put_more(&pictures, SIZE, y, STEP);
            continue;
        }
        let avatar = adw::Avatar::new(SIZE, Some(name), i == 0);
        avatar.set_custom_image(picture(name).as_ref());
        if i > 0 {
            avatar.add_css_class("under");
        }
        pictures.put(&avatar, 0.0, y);
    }
    let names: Vec<&str> = people.iter().take(8).map(|(n, _)| n.as_str()).collect();
    let mut names = names.join(", ");
    if people.len() > 8 {
        names.push('…');
    }
    let button = gtk::Button::builder()
        .child(&pictures)
        .valign(gtk::Align::End)
        .css_classes(["flat", "readers"])
        .build();
    // Said to screen readers; to everyone else, resting on it lists them.
    button.update_property(&[gtk::accessible::Property::Label(&fill(
        &gettext("Read by {names}"),
        &[("names", &names)],
    ))]);
    let people: Vec<(String, i64, Option<gdk::Texture>)> = people
        .iter()
        .map(|(name, at)| (name.clone(), *at, picture(name)))
        .collect();
    let shown = people.clone();
    button.connect_clicked(move |button| list(button.upcast_ref(), &shown).popup());
    tell(&button, move |button| Some(list(button, &people)));
    button.upcast()
}

/// How long the pointer rests on something before its list opens, and how
/// long the list stays once the pointer leaves.
const REST: Duration = Duration::from_millis(500);
const AWAY: Duration = Duration::from_millis(300);

/// Something to do later, or nothing: setting it again replaces it.
#[derive(Default)]
struct Later(Rc<RefCell<Option<glib::SourceId>>>);

impl Later {
    fn set(&self, wait: Option<Duration>, f: impl FnOnce() + 'static) {
        if let Some(old) = self.0.take() {
            old.remove();
        }
        if let Some(wait) = wait {
            let slot = self.0.clone();
            let id = glib::timeout_add_local_once(wait, move || {
                slot.take();
                f();
            });
            self.0.replace(Some(id));
        }
    }
}

impl Drop for Later {
    fn drop(&mut self) {
        if let Some(old) = self.0.take() {
            old.remove();
        }
    }
}

/// The list of people `list` makes for `button` opens when the pointer
/// rests on it, until it goes elsewhere; also on a long press or a right
/// click, until dismissed. As in Spoon.
pub fn tell(
    button: &impl IsA<gtk::Widget>,
    list: impl Fn(&gtk::Widget) -> Option<gtk::Popover> + Clone + 'static,
) {
    let button = button.upcast_ref::<gtk::Widget>();
    let press = gtk::GestureLongPress::builder()
        .propagation_phase(gtk::PropagationPhase::Capture)
        .build();
    let f = list.clone();
    press.connect_pressed(move |g, _, _| {
        // Or the button would act as well.
        g.set_state(gtk::EventSequenceState::Claimed);
        if let Some(w) = g.widget()
            && let Some(list) = f(&w)
        {
            list.popup();
        }
    });
    button.add_controller(press);
    let click = gtk::GestureClick::builder()
        .button(gdk::BUTTON_SECONDARY)
        .build();
    let f = list.clone();
    click.connect_pressed(move |g, _, _, _| {
        g.set_state(gtk::EventSequenceState::Claimed);
        if let Some(w) = g.widget()
            && let Some(list) = f(&w)
        {
            list.popup();
        }
    });
    button.add_controller(click);

    // Opening it, or closing it: whichever is next.
    let next = Rc::new(Later::default());
    let shown: Rc<glib::WeakRef<gtk::Popover>> = Rc::default();
    let close = {
        let (next, shown) = (Rc::downgrade(&next), shown.clone());
        move || {
            let Some(next) = next.upgrade() else { return };
            let shown = shown.clone();
            next.set(Some(AWAY), move || {
                if let Some(list) = shown.upgrade() {
                    list.popdown();
                }
            });
        }
    };
    let open = {
        let (weak, shown, close) = (Rc::downgrade(&next), shown.clone(), close.clone());
        let button = button.downgrade();
        move || {
            let Some(button) = button.upgrade() else {
                return;
            };
            let Some(list) = list(&button) else { return };
            // What it's on can still be clicked.
            list.set_autohide(false);
            let motion = gtk::EventControllerMotion::new();
            let next = weak.clone();
            motion.connect_enter(move |_, _, _| {
                if let Some(next) = next.upgrade() {
                    next.set(None, || ());
                }
            });
            let close = close.clone();
            motion.connect_leave(move |_| close());
            list.add_controller(motion);
            shown.set(Some(&list));
            list.popup();
        }
    };
    let motion = gtk::EventControllerMotion::new();
    let at = Cell::new(None);
    let (f, was) = (next.clone(), shown.clone());
    motion.connect_motion(move |c, x, y| {
        let finger = c
            .current_event_device()
            .is_some_and(|d| d.source() == gdk::InputSource::Touchscreen);
        // Coming under a pointer that's still isn't resting it there.
        let still = at.replace(Some((x, y))).is_none_or(|was| was == (x, y));
        if finger || still {
            return;
        }
        if was.upgrade().is_some_and(|list| list.is_visible()) {
            f.set(None, || ());
        } else {
            f.set(Some(REST), open.clone());
        }
    });
    let f = next.clone();
    motion.connect_leave(move |_| match shown.upgrade() {
        Some(_) => close(),
        None => f.set(None, || ()),
    });
    button.add_controller(motion);
    if let Some(b) = button.downcast_ref::<gtk::Button>() {
        b.connect_clicked(move |_| next.set(None, || ()));
    }
}

/// A gray circle with dots, in the last place of a full stack, put in
/// `stack` at `y`. Only its top shows, `strip` tall: the dots go there.
pub fn put_more(stack: &gtk::Fixed, size: i32, y: f64, strip: i32) {
    let circle = gtk::Box::builder()
        .width_request(size)
        .height_request(size)
        .css_classes(["readers-more"])
        .build();
    stack.put(&circle, 0.0, y);
    let dots = gtk::Image::builder()
        .icon_name("view-more-horizontal-symbolic")
        .pixel_size(12)
        .build();
    // The icon's dots are in its middle: there, in the middle of the strip.
    stack.put(
        &dots,
        f64::from(size - 12) / 2.0,
        y + f64::from(strip) / 2.0 - 6.0,
    );
}

/// People, each with their picture and, if known, when, at `anchor`.
pub fn list(anchor: &gtk::Widget, people: &[(String, i64, Option<gdk::Texture>)]) -> gtk::Popover {
    let rows = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .margin_top(6)
        .margin_bottom(6)
        .margin_start(6)
        .margin_end(6)
        .build();
    for (name, at, picture) in people.iter().take(100) {
        let line = gtk::Box::builder().spacing(8).build();
        let avatar = adw::Avatar::new(24, Some(name), true);
        avatar.set_custom_image(picture.as_ref());
        line.append(&avatar);
        line.append(
            &gtk::Label::builder()
                .label(name)
                .xalign(0.0)
                .hexpand(true)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .max_width_chars(28)
                .build(),
        );
        if *at > 0 {
            line.append(
                &gtk::Label::builder()
                    .label(crate::timefmt::message(*at))
                    .css_classes(["caption", "dim-label"])
                    .build(),
            );
        }
        rows.append(&line);
    }
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .propagate_natural_width(true)
        .max_content_height(360)
        .child(&rows)
        .build();
    let popover = gtk::Popover::builder().child(&scroller).build();
    popover.set_parent(anchor);
    popover.connect_closed(|p| {
        let p = p.clone();
        gtk::glib::idle_add_local_once(move || p.unparent());
    });
    popover
}
