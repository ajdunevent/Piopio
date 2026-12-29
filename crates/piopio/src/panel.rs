//! All emoji to choose from, above the message box: Spoon's panel, with
//! emoji only (XMPP has no packs of pictures or stickers).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use adw::{gdk, gio, glib, gtk};
use emojis::Group;

use crate::drawer::{Drawer, panel_width};
use crate::i18n::gettext;

/// What to do with the one chosen.
type Picked = Rc<dyn Fn(&'static str)>;

/// How wide each one's place is, at least.
const EMOJI: i32 = 52;
/// How tall a line is.
const EMOJI_LINE: i32 = 48;
/// What's beside them, both sides together. See style.css.
const EDGES: i32 = 24;
/// How many lines have their buttons at once, about those that show at first.
const AT_ONCE: u32 = 8;
/// How long making more may take in each frame.
const A_WHILE: Duration = Duration::from_millis(4);
/// How long after a change of the width another belongs to it.
const HOLD: Duration = Duration::from_secs(1);

type One = &'static emojis::Emoji;

enum Line {
    Title(String),
    Cells(Vec<One>),
}

pub struct Panel {
    /// The messages, and this below them.
    pub widget: Drawer,
    search: gtk::SearchEntry,
    stack: gtk::Stack,
    lines: gio::ListStore,
    list: gtk::ListView,
    width: Cell<i32>,
    /// Lines whose buttons are still to be made: there are too many to make
    /// them all before anything shows.
    waiting: RefCell<Vec<(gtk::ListItem, gtk::Box, Vec<One>)>>,
    making: Cell<bool>,
    /// What there is with the current search, and the most used, of which
    /// only as many show as fit into a line.
    parts: RefCell<Vec<(String, Vec<One>)>>,
    used: RefCell<Vec<One>>,
    used_emoji: RefCell<Vec<String>>,
    /// The line that's at the top at first.
    first: Cell<u32>,
    /// Which one stays at the top while the width changes, and since when.
    top: Cell<Option<(usize, Instant)>>,
    /// Open for what's being written, not to react to something.
    writing: Cell<bool>,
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
    /// `above`: what makes room for it.
    pub fn new(above: &impl IsA<gtk::Widget>) -> Rc<Self> {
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
        let l = lines.clone();
        let widget = Drawer::new(above, &body, move || l.remove_all());
        let this = Rc::new(Self {
            widget,
            search: search.clone(),
            stack,
            lines,
            list: list.clone(),
            width: Cell::new(336),
            waiting: RefCell::default(),
            making: Cell::default(),
            parts: RefCell::default(),
            used: RefCell::default(),
            used_emoji: RefCell::default(),
            first: Cell::default(),
            top: Cell::default(),
            writing: Cell::default(),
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
                        this.lay_out(true);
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
        if let Some(place) = this.list.vadjustment() {
            let weak = Rc::downgrade(&this);
            let more = move |_: &gtk::Adjustment| {
                if let Some(this) = weak.upgrade() {
                    this.make_more();
                }
            };
            place.connect_changed(more.clone());
            place.connect_value_changed(more);
        }
        this
    }

    /// The most used first, for the next time this opens: while it's open
    /// nothing in it moves.
    pub fn set_used(&self, emoji: Vec<String>) {
        self.used_emoji.replace(emoji);
    }

    /// `writing`: for what's being written, rather than to react.
    pub fn open(&self, writing: bool, picked: impl Fn(&'static str) + 'static) {
        self.picked.replace(Some(Rc::new(picked)));
        self.writing.set(writing);
        self.search.set_text("");
        // Before it's known from the ruler, which hasn't been shown yet.
        let room = panel_width(self.widget.width());
        if room > EDGES {
            self.width.set(room - EDGES);
        }
        self.fill();
        self.widget.set_open(true);
        // Its buttons are only made as it's laid out: into the first once
        // there is one, so that Escape and the arrow keys work there.
        let tries = Cell::new(0);
        self.list.add_tick_callback(move |list, _| {
            tries.set(tries.get() + 1);
            let first = first_button(list.upcast_ref());
            if let Some(first) = &first {
                first.grab_focus();
            }
            match first.is_some() || tries.get() > 10 {
                true => glib::ControlFlow::Break,
                false => glib::ControlFlow::Continue,
            }
        });
    }

    pub fn close(&self) {
        self.widget.set_open(false);
    }

    /// Open for what's being written, not to react to something.
    pub fn is_for_writing(&self) -> bool {
        self.is_open() && self.writing.get()
    }

    pub fn is_open(&self) -> bool {
        self.widget.is_open()
    }

    fn columns(&self) -> usize {
        usize::try_from(self.width.get() / EMOJI).map_or(1, |n| n.clamp(1, 16))
    }

    fn fill(&self) {
        let wanted = self.search.text().trim().to_lowercase();
        let wanted = wanted.trim_matches(':');
        let mut parts: Vec<(String, Vec<One>)> = Vec::new();
        for one in emojis::iter() {
            let fits = wanted.is_empty()
                || one.name().to_lowercase().contains(wanted)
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
        let used = match wanted.is_empty() {
            true => self.known(&self.used_emoji.borrow()),
            false => Vec::new(),
        };
        self.used.replace(used);
        parts.retain(|(_, cells)| !cells.is_empty());
        self.parts.replace(parts);
        self.lay_out(false);
    }

    /// `stay`: with what's at the top now still there, in other columns.
    fn lay_out(&self, stay: bool) {
        let columns = self.columns();
        let place = self.list.vadjustment();
        // By their number, those of the lines above.
        let count = |line: &glib::Object| match line.downcast_ref::<glib::BoxedAnyObject>() {
            Some(line) => match &*line.borrow::<Line>() {
                Line::Cells(cells) => cells.len(),
                Line::Title(_) => 0,
            },
            None => 0,
        };
        // The most used have the first line, and there's a title above it.
        let own = if self.used.borrow().is_empty() { 0 } else { 2 };
        let (mut above, mut page) = (0, 0.0);
        if let Some(place) = place.as_ref().filter(|p| stay && p.value() > 0.0) {
            let line = place.upper() / f64::from(self.lines.n_items().max(1));
            page = place.page_size() / line;
            // One change after another would move it bit by bit.
            let known = self.top.get().filter(|(_, at)| at.elapsed() < HOLD);
            above = known.map_or_else(
                || {
                    let first = (place.value() / line).round() as u32;
                    let lines = (own..first).filter_map(|i| self.lines.item(i));
                    lines.map(|l| count(&l)).sum()
                },
                |(top, _)| top,
            );
        }
        self.top.set((above > 0).then(|| (above, Instant::now())));
        let mut lines = Vec::new();
        let mut add = |name: &str, cells: &[One]| {
            lines.push(glib::BoxedAnyObject::new(Line::Title(name.to_owned())));
            for some in cells.chunks(columns) {
                lines.push(glib::BoxedAnyObject::new(Line::Cells(some.to_vec())));
            }
        };
        let used = self.used.borrow();
        let parts = self.parts.borrow();
        if !used.is_empty() && !parts.is_empty() {
            let shown = &used[..used.len().min(columns)];
            add(&gettext("Frequently Used"), shown);
        }
        for (name, cells) in parts.iter() {
            add(name, cells);
        }
        let mut before = 0;
        let first = lines.iter().enumerate().position(|(i, l)| {
            if i >= own as usize {
                before += count(l.upcast_ref());
            }
            above > 0 && before > above
        });
        let first = first.unwrap_or(0) as u32;
        self.first.set(first);
        let shown = if lines.is_empty() { "nothing" } else { "list" };
        self.stack.set_visible_child_name(shown);
        let was = place.as_ref().map_or(0.0, gtk::Adjustment::value);
        self.lines.splice(0, self.lines.n_items(), &lines);
        let (false, Some(place)) = (lines.is_empty(), place) else {
            return;
        };
        if first == 0 {
            place.set_value(0.0);
            return;
        }
        // Coming from above, it's put at the bottom, so that has to be the
        // last one of the page.
        let to = match f64::from(first * EMOJI_LINE as u32) < was {
            true => first,
            false => (first + (page as u32).saturating_sub(1)).min(self.lines.n_items() - 1),
        };
        let _ = self
            .list
            .activate_action("list.scroll-to-item", Some(&to.to_variant()));
    }

    /// Those that are there to react with, each once: emoji that can be
    /// shown.
    pub fn known(&self, all: &[String]) -> Vec<One> {
        let mut known: Vec<One> = Vec::new();
        for one in all {
            let found = emojis::get(one).filter(|e| self.can_show(e));
            known.extend(found.filter(|f| !known.contains(f)));
        }
        known
    }

    /// Fonts don't have the newest ones at first.
    fn can_show(&self, emoji: One) -> bool {
        if emoji.unicode_version().major() < 14 {
            return true;
        }
        // The same in every chat.
        thread_local! {
            static KNOWN: RefCell<HashMap<&'static str, bool>> = RefCell::default();
        }
        KNOWN.with_borrow_mut(|known| {
            *known
                .entry(emoji.as_str())
                .or_insert_with(|| drawn(&self.list, emoji.as_str()))
        })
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
                    row.set_height_request(EMOJI_LINE);
                    // Those that show at first.
                    let at = item.position().saturating_add(1);
                    if (this.first.get()..this.first.get() + AT_ONCE).contains(&at) {
                        this.make(&row, cells);
                    } else {
                        this.waiting
                            .borrow_mut()
                            .push((item.clone(), row, cells.clone()));
                        this.make_more();
                    }
                }
            }
        });
        let weak = Rc::downgrade(self);
        factory.connect_unbind(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>();
            let row = item.and_then(|i| i.child().and_downcast::<gtk::Box>());
            let (Some(this), Some(row)) = (weak.upgrade(), row) else {
                return;
            };
            this.waiting.borrow_mut().retain(|(_, r, _)| *r != row);
            while let Some(child) = row.first_child() {
                row.remove(&child);
            }
            row.set_height_request(-1);
        });
        factory
    }

    fn make(self: &Rc<Self>, row: &gtk::Box, cells: &[One]) {
        for cell in cells {
            row.append(&self.button(cell));
        }
        // The others stay in line with those above.
        for _ in cells.len()..self.columns() {
            row.append(&gtk::Box::new(gtk::Orientation::Horizontal, 0));
        }
    }

    /// Makes the buttons of lines that show or soon may, a few in each frame.
    fn make_more(self: &Rc<Self>) {
        if self.making.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        self.list.add_tick_callback(move |list, _| {
            let Some(this) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let place = list.vadjustment().filter(|p| p.upper() > 0.0);
            let Some(place) = place.filter(|_| !this.waiting.borrow().is_empty()) else {
                // Nothing to do, or nothing is laid out yet.
                let done = this.waiting.borrow().is_empty();
                this.making.set(!done);
                return match done {
                    true => glib::ControlFlow::Break,
                    false => glib::ControlFlow::Continue,
                };
            };
            // Which lines show. About: titles aren't as tall as the others.
            let line = place.upper() / f64::from(this.lines.n_items().max(1));
            let (first, page) = (place.value() / line, place.page_size() / line);
            let from = Instant::now();
            while from.elapsed() < A_WHILE {
                let nearest = {
                    let waiting = this.waiting.borrow();
                    let far = waiting.iter().enumerate().map(|(i, (item, ..))| {
                        let at = f64::from(item.position());
                        (i, (first - at).max(at - first - page).max(0.0))
                    });
                    far.min_by(|a, b| a.1.total_cmp(&b.1))
                };
                let Some((i, _)) = nearest.filter(|(_, far)| *far <= page + 1.0) else {
                    // Again when it's scrolled.
                    this.making.set(false);
                    return glib::ControlFlow::Break;
                };
                let (_, row, cells) = this.waiting.borrow_mut().swap_remove(i);
                this.make(&row, &cells);
            }
            glib::ControlFlow::Continue
        });
    }

    fn pick(&self, pick: &'static str) {
        let picked = self.picked.borrow().clone();
        if let Some(picked) = picked {
            picked(pick);
        }
    }

    fn button(self: &Rc<Self>, emoji: One) -> gtk::Button {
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

/// The first button in `list` as it shows: rows aren't kept in order.
fn first_button(list: &gtk::Widget) -> Option<gtk::Button> {
    fn all(widget: &gtk::Widget, found: &mut Vec<gtk::Button>) {
        let mut child = widget.first_child();
        while let Some(c) = child {
            match c.downcast_ref::<gtk::Button>() {
                Some(button) => found.push(button.clone()),
                None => all(&c, found),
            }
            child = c.next_sibling();
        }
    }
    let mut found = Vec::new();
    all(list, &mut found);
    let at = |b: &gtk::Button| {
        let p = b.compute_point(list, &gtk::graphene::Point::new(0.0, 0.0));
        p.map_or((f32::MAX, f32::MAX), |p| (p.y(), p.x()))
    };
    found.into_iter().filter(|b| b.is_mapped()).min_by(|a, b| {
        at(a)
            .partial_cmp(&at(b))
            .unwrap_or(std::cmp::Ordering::Equal)
    })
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
