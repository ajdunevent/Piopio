//! Who is typing, and how that shows at the end of the conversation.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use adw::prelude::*;
use adw::{gdk, gtk};

use crate::i18n::{fill, gettext, ngettext};

/// Someone who stopped typing has often just sent it, and the message comes
/// a moment later. This long they still show, for it to take their place.
pub const HOLD: Duration = Duration::from_secs(3);
const TRANSITION: u32 = 200;
/// Pictures in a group chat: as large as beside a message, how far apart
/// when several, and how many.
pub const PICTURE: i32 = 32;
const STEP: i32 = 6;
const MAX: usize = 4;

/// Those typing, first come first: nicknames in a group chat, or the one
/// peer.
#[derive(Default)]
pub struct Typers {
    /// As the daemon had it last.
    told: Vec<String>,
    /// And until when, for those who stopped.
    shown: Vec<(String, Option<Instant>)>,
    /// Their message came before the word that they stopped.
    wrote: HashSet<String>,
}

impl Typers {
    pub fn tell(&mut self, ids: Vec<String>, now: Instant) {
        self.wrote.retain(|id| ids.contains(id));
        for (id, until) in &mut self.shown {
            if ids.contains(id) {
                *until = None;
            } else if until.is_none() {
                *until = Some(now + HOLD);
            }
        }
        for id in &ids {
            if !self.wrote.contains(id) && !self.shown.iter().any(|(s, _)| s == id) {
                self.shown.push((id.clone(), None));
            }
        }
        self.told = ids;
    }

    /// A message of theirs came. Whether they showed as typing.
    pub fn wrote(&mut self, id: &str) -> bool {
        let before = self.shown.len();
        self.shown.retain(|(s, _)| s != id);
        let showed = self.shown.len() < before;
        if showed && self.told.iter().any(|t| t == id) {
            self.wrote.insert(id.to_owned());
        }
        showed
    }

    /// Lets go of those who stopped a while ago. How long until the next.
    pub fn expire(&mut self, now: Instant) -> Option<Duration> {
        self.shown.retain(|(_, u)| u.is_none_or(|u| u > now));
        let next = self.shown.iter().filter_map(|(_, u)| *u).min();
        next.map(|next| next.saturating_duration_since(now))
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.shown.is_empty()
    }

    pub fn ids(&self) -> Vec<String> {
        self.shown.iter().map(|(id, _)| id.clone()).collect()
    }
}

/// The dots in a bubble, where the message will be.
pub struct TypingRow {
    pub widget: gtk::Revealer,
    content: gtk::Box,
}

impl TypingRow {
    pub fn new() -> Self {
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        // Sliding, so its space opens and closes with it; and not even there
        // once closed, so it never leaves a gap under the last message.
        let widget = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideUp)
            .transition_duration(TRANSITION)
            .visible(false)
            .child(&content)
            .css_classes(["message-row"])
            .build();
        widget.connect_child_revealed_notify(|r| {
            if !r.reveals_child() && !r.is_child_revealed() {
                r.set_visible(false);
            }
        });
        Self { widget, content }
    }

    /// `names` of those typing in a group chat, none in a chat with one
    /// person. Going on from the last message's sender (`grouped`), there's
    /// no name, just as with the message.
    /// `picture` gives each one's picture, where known.
    pub fn show(
        &self,
        names: &[String],
        grouped: bool,
        picture: &dyn Fn(&str) -> Option<gdk::Texture>,
    ) {
        while let Some(child) = self.content.first_child() {
            self.content.remove(&child);
        }
        self.content.append(&row(names, grouped, picture));
        if !self.widget.reveals_child() {
            self.widget.set_transition_duration(TRANSITION);
        }
        self.widget.set_visible(true);
        self.widget.set_reveal_child(true);
    }

    /// Slides away.
    pub fn close(&self) {
        self.widget.set_transition_duration(TRANSITION);
        self.widget.set_reveal_child(false);
    }

    /// Gone at once: a message has its place.
    pub fn give_way(&self) {
        self.widget.set_transition_duration(0);
        self.widget.set_reveal_child(false);
        self.widget.set_visible(false);
    }

    pub fn is_shown(&self) -> bool {
        self.widget.reveals_child()
    }
}

fn row(
    names: &[String],
    grouped: bool,
    picture: &dyn Fn(&str) -> Option<gdk::Texture>,
) -> gtk::Box {
    // As tall as a message of one line and its time, so that little moves
    // when that comes, at any text size.
    let space = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(2)
        .width_request(36)
        .build();
    space.append(&gtk::Label::new(None));
    space.append(&gtk::Label::builder().css_classes(["caption"]).build());
    let dots = crate::chat::typing_dots();
    dots.set_halign(gtk::Align::Center);
    let inside = gtk::Overlay::builder().child(&space).build();
    inside.add_overlay(&dots);
    let bubble = gtk::Box::builder()
        .halign(gtk::Align::Start)
        .css_classes(["bubble", "incoming"])
        .tooltip_text(gettext("Typing…"))
        .build();
    bubble.append(&inside);
    // As a message's: the name above the bubble.
    let column = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(2)
        .halign(gtk::Align::Start)
        .build();
    if !names.is_empty() && !grouped {
        column.append(&names_line(names));
    }
    column.append(&bubble);
    let line = gtk::Box::builder()
        .spacing(6)
        .halign(gtk::Align::Start)
        .css_classes(["message", "incoming"])
        .build();
    // In a group chat, pictures where the message will have one.
    if !names.is_empty() {
        if grouped {
            line.append(&gtk::Box::builder().width_request(PICTURE).build());
        } else {
            line.append(&pictures(names, picture));
        }
    }
    line.append(&column);
    line.set_margin_top(if grouped { 0 } else { 6 });
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .build();
    row.append(&line);
    row
}

/// One picture where the message has it. Several in a stack, the first in
/// front at the bottom and each one behind a bit higher; a gray circle with
/// dots last if there are more.
fn pictures(names: &[String], picture: &dyn Fn(&str) -> Option<gdk::Texture>) -> gtk::Widget {
    if let [one] = names {
        let avatar = adw::Avatar::new(PICTURE, Some(one), true);
        avatar.set_custom_image(picture(one).as_ref());
        avatar.set_valign(gtk::Align::Start);
        return avatar.upcast();
    }
    let shown = names.len().min(MAX);
    let stack = gtk::Fixed::builder()
        .width_request(PICTURE)
        .height_request(PICTURE + STEP * (shown as i32 - 1))
        .valign(gtk::Align::End)
        .css_classes(["typers"])
        .build();
    for (i, name) in names.iter().take(shown).enumerate().rev() {
        let y = f64::from(STEP) * (shown - 1 - i) as f64;
        if i == MAX - 1 && names.len() > MAX {
            crate::readers::put_more(&stack, PICTURE, y, STEP);
            continue;
        }
        let avatar = adw::Avatar::new(PICTURE, Some(name), true);
        avatar.set_custom_image(picture(name).as_ref());
        if i > 0 {
            avatar.add_css_class("under");
        }
        stack.put(&avatar, 0.0, y);
    }
    stack.upcast()
}

/// The first two by name, and how many more there are, which always shows.
fn names_line(names: &[String]) -> gtk::Box {
    let (shown, more) = match names {
        [] => (String::new(), 0),
        [one] => (one.clone(), 0),
        [one, two] => (
            fill(
                &gettext("{who} and {other}"),
                &[("who", one), ("other", two)],
            ),
            0,
        ),
        [one, two, more @ ..] => (format!("{one}, {two}"), more.len()),
    };
    let line = gtk::Box::builder().css_classes(["message-sender"]).build();
    line.append(
        &gtk::Label::builder()
            .label(shown)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build(),
    );
    if more > 0 {
        let n = u32::try_from(more).unwrap_or(u32::MAX);
        // Translators: after two names, as in "Ana, Bo, and 2 others".
        let rest = ngettext(", and {n} other", ", and {n} others", n);
        line.append(&gtk::Label::new(Some(&fill(
            &rest,
            &[("n", &n.to_string())],
        ))));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    fn some(ids: &[&str]) -> Vec<String> {
        ids.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn shown_until_the_message_is_there() {
        let now = Instant::now();
        let soon = now + Duration::from_secs(1);
        let mut typers = Typers::default();
        typers.tell(some(&["b"]), now);
        typers.tell(some(&["a", "b"]), now);
        assert_eq!(typers.ids(), ["b", "a"], "first come first");

        // Stopping first, then the message.
        typers.tell(some(&["a"]), now);
        assert_eq!(typers.expire(soon), Some(Duration::from_secs(2)));
        assert_eq!(typers.ids(), ["b", "a"]);
        assert!(typers.wrote("b"));
        assert_eq!(typers.ids(), ["a"]);

        // The message first, then stopping.
        assert!(typers.wrote("a"));
        assert!(!typers.wrote("a"));
        typers.tell(some(&["a", "b"]), soon);
        assert_eq!(typers.ids(), ["b"], "not back before they stopped");
        typers.tell(some(&["b"]), soon);
        typers.tell(some(&["b", "a"]), soon);
        assert_eq!(typers.ids(), ["b", "a"], "typing another");

        // No message.
        typers.tell(some(&[]), soon);
        assert_eq!(typers.expire(soon + HOLD), None);
        assert!(typers.is_empty());

        // A pause isn't stopping.
        typers.tell(some(&["a"]), now);
        typers.tell(some(&[]), now);
        typers.tell(some(&["a"]), soon);
        assert_eq!(typers.expire(now + HOLD * 9), None);
        assert_eq!(typers.ids(), ["a"]);
    }
}
