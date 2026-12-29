//! All emoji to choose from, above the message box: Spoon's panel, with
//! emoji only (XMPP has no packs of pictures or stickers).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use adw::prelude::*;
use adw::{gdk, gio, glib, gtk};
use emojis::Group;

use crate::i18n::gettext;

/// What to do with the one chosen.
type Picked = Rc<dyn Fn(&'static str)>;

/// How wide each one's place is, at least.
const EMOJI: i32 = 52;

enum Line {
    Title(String),
    Cells(Vec<&'static emojis::Emoji>),
}

pub struct Panel {
    pub widget: gtk::Revealer,
    pub clamp: adw::Clamp,
    search: gtk::SearchEntry,
    stack: gtk::Stack,
    lines: gio::ListStore,
    list: gtk::ListView,
    width: Cell<i32>,
    /// Whether there's a picture for each of the newest emoji.
    shown: RefCell<HashMap<&'static str, bool>>,
    picked: RefCell<Option<Picked>>,
}

fn group_name(group: Group) -> String {
    match group {
        Group::SmileysAndEmotion | Group::PeopleAndBody => gettext("Smileys & People"),
        Group::AnimalsAndNature => gettext("Animals & Nature"),
        Group::FoodAndDrink => gettext("Food & Drink"),
        Group::TravelAndPlaces => gettext("Travel & Places"),
        Group::Activities => gettext("Activities"),
        Group::Objects => gettext("Objects"),
        Group::Symbols => gettext("Symbols"),
        Group::Flags => gettext("Flags"),
    }
}

impl Panel {
    pub fn new() -> Rc<Self> {
        let search = gtk::SearchEntry::builder()
            .placeholder_text(gettext("Search"))
            .hexpand(true)
            .build();
        let close = gtk::Button::builder()
            .icon_name("window-close-symbolic")
            .tooltip_text(gettext("Close"))
            .css_classes(["flat", "circular"])
            .build();
        let line = gtk::Box::builder().spacing(6).build();
        line.append(&search);
        line.append(&close);
        let lines = gio::ListStore::new::<glib::BoxedAnyObject>();
        let list = gtk::ListView::builder()
            .model(&gtk::NoSelection::new(Some(lines.clone())))
            .css_classes(["panel-list"])
            .build();
        let scrolled = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&list)
            .build();
        let nothing = gtk::Label::builder()
            .label(gettext("Nothing found"))
            .css_classes(["dim-label"])
            .build();
        let stack = gtk::Stack::builder().vexpand(true).build();
        stack.add_named(&scrolled, Some("list"));
        stack.add_named(&nothing, Some("nothing"));
        // Has no height, but tells the width.
        let ruler = gtk::DrawingArea::builder().hexpand(true).build();
        let body = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(8)
            .height_request(180)
            .css_classes(["emoji-panel"])
            .build();
        body.append(&ruler);
        body.append(&line);
        body.append(&stack);
        let clamp = adw::Clamp::builder().maximum_size(800).child(&body).build();
        let widget = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideUp)
            .child(&clamp)
            .visible(false)
            .build();
        let this = Rc::new(Self {
            widget,
            clamp: clamp.clone(),
            search: search.clone(),
            stack,
            lines,
            list: list.clone(),
            width: Cell::new(336),
            shown: RefCell::default(),
            picked: RefCell::default(),
        });
        list.set_factory(Some(&this.factory()));
        let weak = Rc::downgrade(&this);
        ruler.connect_resize(move |_, width, _| {
            let weak = weak.clone();
            // Not while things get their sizes.
            glib::idle_add_local_once(move || {
                if let Some(this) = weak.upgrade() {
                    let before = this.columns();
                    this.width.set(width);
                    if this.columns() != before {
                        this.fill();
                    }
                }
            });
        });
        let weak = Rc::downgrade(&this);
        search.connect_search_changed(move |_| {
            if let Some(this) = weak.upgrade() {
                this.fill();
            }
        });
        // Typing searches, but the entry doesn't call up a phone's keyboard
        // before it's touched.
        search.set_key_capture_widget(Some(&body));
        // Before anything else that it would leave.
        let keys = gtk::EventControllerKey::builder()
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        let weak = Rc::downgrade(&this);
        keys.connect_key_pressed(move |_, key, _, _| match weak.upgrade() {
            Some(this) if key == gdk::Key::Escape => {
                this.close();
                glib::Propagation::Stop
            }
            _ => glib::Propagation::Proceed,
        });
        body.add_controller(keys);
        let weak = Rc::downgrade(&this);
        search.connect_stop_search(move |_| {
            if let Some(this) = weak.upgrade() {
                this.close();
            }
        });
        let weak = Rc::downgrade(&this);
        close.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.close();
            }
        });
        let weak = Rc::downgrade(&this);
        this.widget.connect_child_revealed_notify(move |r| {
            // Otherwise a line of it would stay.
            if !r.reveals_child() {
                r.set_visible(false);
                if let Some(this) = weak.upgrade() {
                    this.lines.remove_all();
                }
            }
        });
        this
    }

    pub fn open(&self, picked: impl Fn(&'static str) + 'static) {
        self.picked.replace(Some(Rc::new(picked)));
        self.search.set_text("");
        self.fill();
        self.widget.set_visible(true);
        self.widget.set_reveal_child(true);
        self.list.child_focus(gtk::DirectionType::TabForward);
    }

    pub fn close(&self) {
        self.widget.set_reveal_child(false);
        // Nothing would say when it's done if it isn't even shown.
        if !self.widget.is_mapped() {
            self.widget.set_visible(false);
        }
    }

    pub fn is_open(&self) -> bool {
        self.widget.reveals_child()
    }

    fn columns(&self) -> usize {
        usize::try_from(self.width.get() / EMOJI).map_or(1, |n| n.clamp(1, 16))
    }

    fn fill(&self) {
        let wanted = self.search.text().trim().to_lowercase();
        let wanted = wanted.trim_matches(':');
        let mut parts: Vec<(String, Vec<&'static emojis::Emoji>)> = Vec::new();
        for one in emojis::iter() {
            let fits = one.name().to_lowercase().contains(wanted)
                || one.shortcodes().any(|code| code.contains(wanted));
            if !fits || !self.can_show(one) {
                continue;
            }
            let name = group_name(one.group());
            match parts.last_mut() {
                Some((last, cells)) if *last == name => cells.push(one),
                _ => parts.push((name, vec![one])),
            }
        }
        let columns = self.columns();
        let mut lines = Vec::new();
        for (name, cells) in parts {
            lines.push(glib::BoxedAnyObject::new(Line::Title(name)));
            for some in cells.chunks(columns) {
                lines.push(glib::BoxedAnyObject::new(Line::Cells(some.to_vec())));
            }
        }
        let shown = if lines.is_empty() { "nothing" } else { "list" };
        self.stack.set_visible_child_name(shown);
        self.lines.splice(0, self.lines.n_items(), &lines);
        if !lines.is_empty()
            && let Some(place) = self.list.vadjustment()
        {
            place.set_value(0.0);
        }
    }

    /// Fonts don't have the newest ones at first.
    fn can_show(&self, emoji: &'static emojis::Emoji) -> bool {
        if emoji.unicode_version().major() < 14 {
            return true;
        }
        *self
            .shown
            .borrow_mut()
            .entry(emoji.as_str())
            .or_insert_with(|| drawn(&self.list, emoji.as_str()))
    }

    fn factory(self: &Rc<Self>) -> gtk::SignalListItemFactory {
        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(|_, item| {
            if let Some(item) = item.downcast_ref::<gtk::ListItem>() {
                item.set_activatable(false);
                // Since GTK 4.12.
                if item.find_property("focusable").is_some() {
                    item.set_property("focusable", false);
                }
                item.set_child(Some(&gtk::Box::builder().homogeneous(true).build()));
            }
        });
        let weak = Rc::downgrade(self);
        factory.connect_bind(move |_, item| {
            let (Some(this), Some(item)) = (weak.upgrade(), item.downcast_ref::<gtk::ListItem>())
            else {
                return;
            };
            let line = item.item().and_downcast::<glib::BoxedAnyObject>();
            let row = item.child().and_downcast::<gtk::Box>();
            let (Some(line), Some(row)) = (line, row) else {
                return;
            };
            while let Some(child) = row.first_child() {
                row.remove(&child);
            }
            match &*line.borrow::<Line>() {
                Line::Title(name) => row.append(
                    &gtk::Label::builder()
                        .label(name)
                        .xalign(0.0)
                        .ellipsize(gtk::pango::EllipsizeMode::End)
                        .css_classes(["panel-title"])
                        .build(),
                ),
                Line::Cells(cells) => {
                    for emoji in cells {
                        row.append(&this.button(emoji));
                    }
                    // The others stay in line with those above.
                    for _ in cells.len()..this.columns() {
                        row.append(&gtk::Box::new(gtk::Orientation::Horizontal, 0));
                    }
                }
            }
        });
        factory
    }

    fn pick(&self, emoji: &'static str) {
        let picked = self.picked.borrow().clone();
        if let Some(picked) = picked {
            picked(emoji);
        }
    }

    fn button(self: &Rc<Self>, emoji: &'static emojis::Emoji) -> gtk::Button {
        // One a font lacks shows as a wide box of digits: cut short, it
        // can't widen every cell (they're all alike) past the panel.
        let label = gtk::Label::builder()
            .label(emoji.as_str())
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        let button = gtk::Button::builder()
            .child(&label)
            .tooltip_text(emoji.name())
            .css_classes(["flat", "panel-cell"])
            .build();
        let weak = Rc::downgrade(self);
        button.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.pick(emoji.as_str());
            }
        });
        self.offer_tones(&button, emoji);
        button
    }

    /// A long press or a right click offers the skin tones, if it has any.
    fn offer_tones(self: &Rc<Self>, button: &gtk::Button, emoji: &'static emojis::Emoji) {
        if emoji.skin_tones().is_none() {
            return;
        }
        let show = {
            let (weak, button) = (Rc::downgrade(self), button.downgrade());
            move || {
                let (Some(this), Some(button)) = (weak.upgrade(), button.upgrade()) else {
                    return;
                };
                let grid = gtk::Grid::new();
                let popover = gtk::Popover::builder().child(&grid).build();
                // Two people have many: every mix of tones.
                for (i, tone) in (0..).zip(emoji.skin_tones().into_iter().flatten()) {
                    let one = gtk::Button::builder()
                        .label(tone.as_str())
                        .css_classes(["flat", "panel-cell"])
                        .build();
                    let (weak, p) = (Rc::downgrade(&this), popover.downgrade());
                    one.connect_clicked(move |_| {
                        if let Some(p) = p.upgrade() {
                            p.popdown();
                        }
                        if let Some(this) = weak.upgrade() {
                            this.pick(tone.as_str());
                        }
                    });
                    grid.attach(&one, i % 6, i / 6, 1, 1);
                }
                popover.set_parent(&button);
                popover.connect_closed(|p| {
                    let p = p.clone();
                    glib::idle_add_local_once(move || p.unparent());
                });
                popover.popup();
            }
        };
        let press = gtk::GestureLongPress::builder()
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        let f = show.clone();
        press.connect_pressed(move |g, _, _| {
            g.set_state(gtk::EventSequenceState::Claimed);
            f();
        });
        button.add_controller(press);
        let click = gtk::GestureClick::builder()
            .button(gdk::BUTTON_SECONDARY)
            .build();
        click.connect_pressed(move |g, _, _, _| {
            g.set_state(gtk::EventSequenceState::Claimed);
            show();
        });
        button.add_controller(click);
    }
}

/// Whether it shows as one picture of the emoji font. Where that lacks one,
/// another font may stand in: with a box of digits, or in black and white,
/// and Pango counts nothing missing. Those made of several fall apart into
/// them. As Spoon's agent found.
fn drawn(list: &gtk::ListView, emoji: &str) -> bool {
    let look = |text: &str| {
        let layout = list.create_pango_layout(Some(text));
        let mut fonts = Vec::new();
        let mut runs = layout.iter();
        loop {
            if let Some(run) = runs.run_readonly() {
                fonts.push(run.item().analysis().font().describe().family());
            }
            if !runs.next_run() {
                break;
            }
        }
        (layout.unknown_glyphs_count(), fonts, layout.pixel_size().0)
    };
    let (_, known, usual) = look("😀");
    let (missing, fonts, width) = look(emoji);
    missing == 0 && fonts.iter().all(|f| known.contains(f)) && width * 2 < usual * 3
}
