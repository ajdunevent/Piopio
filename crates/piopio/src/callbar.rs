//! Under the header bar: a call that rings, to answer or decline, and the
//! call that's going on while its view is closed, to go back to or hang
//! up. The sidebar has a pair, and a chat page on a phone, where the
//! sidebar doesn't show.

use adw::gtk;
use adw::prelude::*;

use crate::i18n::gettext;

/// A call that rings, as the bars show it.
pub struct Ringing {
    pub name: String,
    pub video: bool,
    /// A group call (the name is the group chat's).
    pub group: bool,
}

pub struct CallBars {
    pub widget: gtk::Box,
    ringing: gtk::Revealer,
    avatar: adw::Avatar,
    who: gtk::Label,
    kind: gtk::Label,
    kind_icon: gtk::Image,
    answer: gtk::Button,
    /// For a video call: answer by voice or with video.
    answer_how: gtk::MenuButton,
    now: gtk::Revealer,
    words: gtk::Label,
}

impl CallBars {
    pub fn new() -> Self {
        let widget = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        let button = |icon: &str, tip: String, class: &str, action: &str| {
            gtk::Button::builder()
                .icon_name(icon)
                .tooltip_text(tip)
                .valign(gtk::Align::Center)
                .css_classes(["circular", class, "call-choice"])
                .action_name(action)
                .build()
        };

        // The call that rings.
        let avatar = adw::Avatar::new(40, None, true);
        let label = |class: &str| {
            gtk::Label::builder()
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .css_classes([class])
                .build()
        };
        let (who, kind) = (label("heading"), label("caption"));
        let kind_icon = gtk::Image::builder().pixel_size(14).build();
        let below = gtk::Box::builder().spacing(4).build();
        below.append(&kind_icon);
        below.append(&kind);
        let column = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .valign(gtk::Align::Center)
            .hexpand(true)
            .build();
        column.append(&who);
        column.append(&below);
        let decline = button(
            "call-stop-symbolic",
            gettext("Decline"),
            "destructive-action",
            "win.decline-call",
        );
        let answer = button(
            "call-start-symbolic",
            gettext("Answer"),
            "call-answer",
            "win.answer-call",
        );
        // The two ways to answer a video call, one above the other, each as
        // large as the button they come from.
        let how = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .build();
        let popover = gtk::Popover::builder()
            .child(&how)
            .css_classes(["call-how"])
            .build();
        for (icon, tip, action) in [
            (
                "microphone-sensitivity-high-symbolic",
                gettext("Voice"),
                "win.answer-voice",
            ),
            ("camera-video-symbolic", gettext("Video"), "win.answer-call"),
        ] {
            let choice = button(icon, tip, "call-answer", action);
            let weak = popover.downgrade();
            choice.connect_clicked(move |_| {
                if let Some(popover) = weak.upgrade() {
                    popover.popdown();
                }
            });
            how.append(&choice);
        }
        let answer_how = gtk::MenuButton::builder()
            .icon_name("call-start-symbolic")
            .tooltip_text(gettext("Answer"))
            .valign(gtk::Align::Center)
            .css_classes(["circular", "call-answer", "call-choice"])
            .popover(&popover)
            .build();
        let line = gtk::Box::builder()
            .spacing(12)
            .css_classes(["call-bar", "ringing"])
            .build();
        line.append(&avatar);
        line.append(&column);
        line.append(&decline);
        line.append(&answer);
        line.append(&answer_how);
        let ringing = gtk::Revealer::builder().child(&line).build();

        // The call that's going on.
        let words = gtk::Label::builder()
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["numeric"])
            .build();
        let inside = gtk::Box::builder()
            .spacing(8)
            .halign(gtk::Align::Center)
            .build();
        inside.append(&gtk::Image::from_icon_name("call-start-symbolic"));
        inside.append(&words);
        let back = gtk::Button::builder()
            .child(&inside)
            .tooltip_text(gettext("Back to the Call"))
            .hexpand(true)
            .css_classes(["flat"])
            .action_name("win.show-call")
            .build();
        let hang_up = gtk::Button::builder()
            .icon_name("call-stop-symbolic")
            .tooltip_text(gettext("Hang Up"))
            .valign(gtk::Align::Center)
            .css_classes(["circular", "destructive-action"])
            .action_name("win.hang-up")
            .build();
        let line = gtk::Box::builder()
            .spacing(6)
            .css_classes(["call-bar"])
            .build();
        line.append(&back);
        line.append(&hang_up);
        let now = gtk::Revealer::builder().child(&line).build();

        widget.append(&ringing);
        widget.append(&now);
        Self {
            widget,
            ringing,
            avatar,
            who,
            kind,
            kind_icon,
            answer,
            answer_how,
            now,
            words,
        }
    }

    /// The call that rings, or none.
    pub fn show_ringing(&self, ringing: Option<&Ringing>) {
        if let Some(r) = ringing {
            self.avatar.set_text(Some(&r.name));
            self.who.set_label(&r.name);
            self.kind.set_label(&match (r.group, r.video) {
                (false, false) => gettext("Call"),
                (false, true) => gettext("Video call"),
                (true, false) => gettext("Group call"),
                (true, true) => gettext("Group video call"),
            });
            self.kind_icon.set_icon_name(Some(if r.video {
                "camera-video-symbolic"
            } else {
                "call-start-symbolic"
            }));
            self.answer.set_visible(!r.video);
            self.answer_how.set_visible(r.video);
        } else {
            self.answer_how.popdown();
        }
        self.ringing.set_reveal_child(ringing.is_some());
    }

    /// The call that's going on while its view is closed: who, and how it
    /// stands; or none.
    pub fn show_call(&self, call: Option<(&str, &str)>) {
        if let Some((name, standing)) = call {
            self.words.set_label(&format!("{name} · {standing}"));
        }
        self.now.set_reveal_child(call.is_some());
    }
}
