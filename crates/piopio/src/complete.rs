//! Offers the people in a group chat after "@", as Spoon does.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use adw::{gdk, glib, gtk};

/// How many to offer.
const MOST: usize = 6;

/// The name being written after "@" where the cursor is, in lower case.
fn wanted(text: &str) -> Option<String> {
    let word = text.rsplit(char::is_whitespace).next()?;
    // Also right after an opening bracket or quote.
    let word = word.trim_start_matches(['(', '[', '"', '“', '\'']);
    word.strip_prefix('@').map(str::to_lowercase)
}

/// How well a nickname fits: lower is better, None is not at all.
fn fit(nick: &str, wanted: &str) -> Option<u8> {
    let nick = nick.to_lowercase();
    if nick.starts_with(wanted) {
        Some(0)
    } else if nick
        .split(|c: char| !c.is_alphanumeric())
        .any(|part| part.starts_with(wanted))
    {
        Some(1)
    } else if wanted.chars().count() > 1 && nick.contains(wanted) {
        Some(2)
    } else {
        None
    }
}

/// Those in the group chat, the latest to say something first.
type People = Box<dyn Fn() -> Vec<String>>;
/// A nickname's picture, if known.
type Picture = Box<dyn Fn(&str) -> Option<gdk::Texture>>;

pub struct Completer {
    view: gtk::TextView,
    popover: gtk::Popover,
    list: gtk::ListBox,
    choices: RefCell<Vec<String>>,
    people: People,
    picture: Picture,
    /// While this writes something itself.
    busy: Cell<bool>,
    /// Those picked, for the message to say whom it mentions.
    chosen: RefCell<Vec<String>>,
}

impl Completer {
    pub fn new(view: &gtk::TextView, people: People, picture: Picture) -> Rc<Self> {
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::Browse)
            .css_classes(["navigation-sidebar", "completions"])
            .build();
        // It never takes the focus: the user goes on writing.
        let popover = gtk::Popover::builder()
            .child(&list)
            .autohide(false)
            .has_arrow(false)
            .can_focus(false)
            .position(gtk::PositionType::Top)
            .css_classes(["completer"])
            .build();
        popover.set_parent(view);
        let p = popover.clone();
        view.connect_destroy(move |_| p.unparent());
        let this = Rc::new(Self {
            view: view.clone(),
            popover,
            list,
            choices: RefCell::default(),
            people,
            picture,
            busy: Cell::new(false),
            chosen: RefCell::default(),
        });
        let weak = Rc::downgrade(&this);
        // As soon as it's touched: with a finger, the text loses the focus
        // before a click would be complete.
        let click = gtk::GestureClick::builder()
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        click.connect_pressed(move |gesture, _, _, y| {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            let Some(this) = weak.upgrade() else { return };
            if let Some(row) = this.list.row_at_y(y as i32) {
                this.choose(row.index() as usize);
            }
        });
        this.list.add_controller(click);
        let weak = Rc::downgrade(&this);
        view.buffer().connect_cursor_position_notify(move |_| {
            // Once the text around it has changed, too.
            let weak = weak.clone();
            glib::idle_add_local_once(move || {
                if let Some(this) = weak.upgrade() {
                    this.update();
                }
            });
        });
        let weak = Rc::downgrade(&this);
        let focus = gtk::EventControllerFocus::new();
        focus.connect_leave(move |_| {
            let weak = weak.clone();
            glib::timeout_add_local_once(Duration::from_millis(250), move || {
                if let Some(this) = weak.upgrade().filter(|t| !t.view.has_focus()) {
                    this.popover.popdown();
                }
            });
        });
        view.add_controller(focus);
        this
    }

    fn before_cursor(&self) -> String {
        let buffer = self.view.buffer();
        let cursor = buffer.iter_at_mark(&buffer.get_insert());
        let mut start = cursor;
        start.set_line_offset(0);
        buffer.text(&start, &cursor, true).to_string()
    }

    fn update(&self) {
        if self.busy.get() || !self.view.has_focus() || self.view.buffer().has_selection() {
            self.popover.popdown();
            return;
        }
        let choices = wanted(&self.before_cursor())
            .map(|w| self.fitting(&w))
            .unwrap_or_default();
        if choices.is_empty() {
            self.choices.take();
            self.popover.popdown();
            return;
        }
        while let Some(row) = self.list.row_at_index(0) {
            self.list.remove(&row);
        }
        for nick in &choices {
            self.list.append(&self.row(nick));
        }
        self.list.select_row(self.list.row_at_index(0).as_ref());
        self.choices.replace(choices);
        let buffer = self.view.buffer();
        let place = self
            .view
            .iter_location(&buffer.iter_at_mark(&buffer.get_insert()));
        let (x, y) =
            self.view
                .buffer_to_window_coords(gtk::TextWindowType::Widget, place.x(), place.y());
        self.popover
            .set_pointing_to(Some(&gdk::Rectangle::new(x, y, 1, place.height())));
        self.popover.popup();
    }

    fn fitting(&self, wanted: &str) -> Vec<String> {
        let mut found: Vec<(u8, String)> = (self.people)()
            .into_iter()
            .filter_map(|nick| Some((fit(&nick, wanted)?, nick)))
            .collect();
        // Keeps their order where they fit as well.
        found.sort_by_key(|(fit, _)| *fit);
        found.into_iter().map(|(_, n)| n).take(MOST).collect()
    }

    fn row(&self, nick: &str) -> gtk::ListBoxRow {
        let line = gtk::Box::builder().spacing(8).build();
        let avatar = adw::Avatar::new(24, Some(nick), true);
        avatar.set_custom_image((self.picture)(nick).as_ref());
        line.append(&avatar);
        line.append(
            &gtk::Label::builder()
                .label(nick)
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .build(),
        );
        gtk::ListBoxRow::builder()
            .child(&line)
            .can_focus(false)
            .build()
    }

    /// Those picked since last asked.
    pub fn take_chosen(&self) -> Vec<String> {
        self.chosen.take()
    }

    /// Takes a key for the list. False if it isn't for it.
    pub fn key(&self, key: gdk::Key) -> bool {
        if !self.popover.is_visible() || self.choices.borrow().is_empty() {
            return false;
        }
        let at = self.list.selected_row().map_or(0, |r| r.index());
        let count = self.choices.borrow().len() as i32;
        match key {
            gdk::Key::Up | gdk::Key::Down => {
                let step = if key == gdk::Key::Up { count - 1 } else { 1 };
                let next = self.list.row_at_index((at + step) % count);
                self.list.select_row(next.as_ref());
            }
            gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::Tab => self.choose(at as usize),
            gdk::Key::Escape => {
                self.choices.take();
                self.popover.popdown();
            }
            _ => return false,
        }
        true
    }

    /// Writes the nickname in place of "@" and what was written of it: as
    /// other XMPP apps know a mention, by the nickname itself.
    fn choose(&self, index: usize) {
        let Some(nick) = self.choices.borrow().get(index).cloned() else {
            return;
        };
        let len = wanted(&self.before_cursor()).map_or(0, |w| w.chars().count() + 1);
        self.write(len, &format!("{nick} "));
        if !self.chosen.borrow().contains(&nick) {
            self.chosen.borrow_mut().push(nick.clone());
        }
        self.choices.take();
        self.popover.popdown();
        self.view.grab_focus();
    }

    /// Replaces that many characters before the cursor.
    fn write(&self, len: usize, text: &str) {
        self.busy.set(true);
        let buffer = self.view.buffer();
        let mut end = buffer.iter_at_mark(&buffer.get_insert());
        let mut start = end;
        start.backward_chars(len as i32);
        buffer.begin_user_action();
        buffer.delete(&mut start, &mut end);
        buffer.insert(&mut start, text);
        buffer.end_user_action();
        self.busy.set(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_being_written() {
        assert_eq!(wanted("hi @An").as_deref(), Some("an"));
        assert_eq!(wanted("(@").as_deref(), Some(""));
        assert_eq!(wanted("mail me@home"), None);
        assert_eq!(wanted("@An said"), None);
        assert_eq!(wanted(""), None);
    }

    #[test]
    fn the_best_come_first() {
        assert_eq!(fit("Anna Berg", "an"), Some(0));
        assert_eq!(fit("Anna Berg", "be"), Some(1));
        assert_eq!(fit("Anna Berg", "nn"), Some(2));
        assert_eq!(fit("Anna Berg", "n"), None);
    }
}
