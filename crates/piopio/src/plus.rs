//! What the "+" beside the message box opens: a grid of what can be added.
//! Some of it unfolds into more, between its two rows. After Spoon's.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use crate::format;
use crate::i18n::gettext;
use adw::gtk;
use adw::prelude::*;

/// The most a row has; there are fewer when its longest main row is shorter.
const COLUMNS: i32 = 4;
/// The fewest it has.
const FEWEST: i32 = 3;
/// How long the "+" takes to become an arrow, in milliseconds.
const TURN: u32 = 220;

/// What can be used now.
#[derive(Clone, Copy, PartialEq)]
pub struct Offers {
    pub camera: bool,
    pub microphone: bool,
    pub new_line: bool,
}

/// One row, or several of what unfolds, and whether each is there.
type Cells = Vec<(gtk::Widget, fn(Offers) -> bool)>;

pub struct Plus {
    rows: Vec<(gtk::Grid, Cells)>,
    unfold: Vec<gtk::ToggleButton>,
    offers: Cell<Option<Offers>>,
}

impl Plus {
    pub fn new(button: &gtk::MenuButton) -> Rc<Self> {
        let popover = gtk::Popover::builder().css_classes(["plus"]).build();
        let always: fn(Offers) -> bool = |_| true;
        // Each goes by its action, so it's grayed out when that can't be
        // done (a file with a spoiler, say).
        let one = |icon: &str, label: &str, more: &str, action: &str| {
            let button = gtk::Button::builder()
                .child(&inside(icon, label))
                .tooltip_text(more)
                .action_name(format!("attach.{action}"))
                .css_classes(["flat"])
                .build();
            let popover = popover.downgrade();
            button.connect_clicked(move |_| {
                if let Some(popover) = popover.upgrade() {
                    popover.popdown();
                }
            });
            button.upcast::<gtk::Widget>()
        };
        // On or off, as its action is.
        let spoiler = gtk::ToggleButton::builder()
            .child(&inside("view-conceal-symbolic", &gettext("Spoiler")))
            .tooltip_text(gettext("Send as Spoiler"))
            .action_name("attach.spoiler")
            .css_classes(["flat"])
            .build();
        {
            let popover = popover.downgrade();
            spoiler.connect_clicked(move |_| {
                if let Some(popover) = popover.upgrade() {
                    popover.popdown();
                }
            });
        }
        let parent = |icon: &str, label: &str| {
            let button = gtk::ToggleButton::builder()
                .child(&inside(icon, label))
                .tooltip_text(label)
                .css_classes(["flat"])
                .build();
            button.update_state(&[gtk::accessible::State::Expanded(Some(false))]);
            button
        };
        let formatting = parent("format-text-rich-symbolic", &gettext("Format"));
        let capture = parent("capture-symbolic", &gettext("Capture"));

        // What's used most is at the bottom, next to the thumb.
        let top: Cells = vec![
            (formatting.clone().upcast(), always),
            (spoiler.upcast(), always),
            (
                one(
                    "mark-location-symbolic",
                    &gettext("Location"),
                    &gettext("Send Location"),
                    "location",
                ),
                always,
            ),
        ];
        let bottom: Cells = vec![
            (
                one(
                    "mail-attachment-symbolic",
                    &gettext("File"),
                    &gettext("Choose File"),
                    "file",
                ),
                always,
            ),
            (capture.clone().upcast(), |o| o.camera || o.microphone),
            (
                one(
                    "face-smile-symbolic",
                    &gettext("Emoji"),
                    &gettext("Emoji"),
                    "emoji",
                ),
                always,
            ),
            (
                // For keyboards on the screen, which have no Shift+Enter.
                one(
                    "new-line-symbolic",
                    &gettext("New Line"),
                    &gettext("New Line"),
                    "new-line",
                ),
                |o| o.new_line,
            ),
        ];
        let formats: Cells = format::all()
            .into_iter()
            .map(|(action, typed, _)| {
                let (icon, label) = short(action);
                (one(icon, &label, &typed, action), always)
            })
            .collect();
        let captures: Cells = vec![
            (
                one(
                    "camera-photo-symbolic",
                    &gettext("Photo"),
                    &gettext("Take Photo"),
                    "photo",
                ),
                |o| o.camera,
            ),
            (
                one(
                    "camera-video-symbolic",
                    &gettext("Video"),
                    &gettext("Record Video"),
                    "video",
                ),
                |o| o.camera,
            ),
            (
                one(
                    "audio-input-microphone-symbolic",
                    &gettext("Audio"),
                    &gettext("Record Audio"),
                    "audio",
                ),
                |o| o.microphone,
            ),
        ];

        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        let mut rows = Vec::new();
        let mut row = |cells: Cells| {
            let grid = gtk::Grid::builder()
                .column_homogeneous(true)
                .css_classes(["message-actions", "plus-row"])
                .build();
            rows.push((grid.clone(), cells));
            grid
        };
        content.append(&row(top));
        let unfold = vec![formatting, capture];
        let mut folds = Vec::new();
        for cells in [formats, captures] {
            let grid = row(cells);
            grid.add_css_class("unfolded");
            let fold = gtk::Revealer::builder()
                .child(&grid)
                .transition_type(gtk::RevealerTransitionType::SlideDown)
                .build();
            content.append(&fold);
            folds.push(fold);
        }
        content.append(&row(bottom));
        for (i, parent) in unfold.iter().enumerate() {
            let (fold, other) = (folds[i].clone(), unfold[1 - i].downgrade());
            parent.connect_toggled(move |parent| {
                let open = parent.is_active();
                fold.set_reveal_child(open);
                parent.update_state(&[gtk::accessible::State::Expanded(Some(open))]);
                // One at a time.
                if open && let Some(other) = other.upgrade() {
                    other.set_active(false);
                }
            });
        }
        popover.set_child(Some(&content));

        let this = Rc::new(Self {
            rows,
            unfold,
            offers: Cell::default(),
        });
        let weak = Rc::downgrade(&this);
        popover.connect_closed(move |_| {
            if let Some(this) = weak.upgrade() {
                this.unfold.iter().for_each(|p| p.set_active(false));
            }
        });
        button.set_popover(Some(&popover));
        turn(button);
        this
    }

    /// Shows what there is, without holes.
    pub fn offer(&self, offers: Offers) {
        if self.offers.replace(Some(offers)) == Some(offers) {
            return;
        }
        // As wide as the longest of the rows that are always there: what
        // unfolds wraps to fit.
        let columns = self
            .rows
            .iter()
            .filter(|(grid, _)| !grid.has_css_class("unfolded"))
            .map(|(_, cells)| cells.iter().filter(|(_, there)| there(offers)).count())
            .max()
            .map_or(COLUMNS, |n| i32::try_from(n).unwrap_or(COLUMNS))
            .clamp(FEWEST, COLUMNS);
        for (grid, cells) in &self.rows {
            while let Some(child) = grid.first_child() {
                grid.remove(&child);
            }
            let there = cells.iter().filter(|(_, there)| there(offers));
            let mut count = 0;
            for (cell, _) in there {
                grid.attach(cell, count % columns, count / columns, 1, 1);
                count += 1;
            }
            // All are as wide, however few there are.
            for column in count..columns {
                grid.attach(&gtk::Box::default(), column, 0, 1, 1);
            }
        }
        for (parent, there) in self
            .unfold
            .iter()
            .zip([true, offers.camera || offers.microphone])
        {
            if !there {
                parent.set_active(false);
            }
        }
    }
}

/// The icon and a word for a kind of formatting.
fn short(action: &str) -> (&'static str, String) {
    match action {
        "bold" => ("format-text-bold-symbolic", gettext("Bold")),
        "italics" => ("format-text-italic-symbolic", gettext("Italics")),
        "strikethrough" => ("format-text-strikethrough-symbolic", gettext("Strike")),
        "code" => ("code-symbolic", gettext("Code")),
        "block" => ("utilities-terminal-symbolic", gettext("Block")),
        _ => ("format-indent-more-symbolic", gettext("Quote")),
    }
}

fn inside(icon: &str, label: &str) -> gtk::Box {
    let inside = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(3)
        .valign(gtk::Align::Center)
        .build();
    inside.append(&gtk::Image::from_icon_name(icon));
    inside.append(
        &gtk::Label::builder()
            .label(label)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .max_width_chars(11)
            .build(),
    );
    inside
}

/// The two lines of the "+" fold into an arrow while the menu is open.
fn turn(button: &gtk::MenuButton) {
    // From 0, the "+", to 1.
    let part = Rc::new(Cell::new(0.0));
    let sign = gtk::DrawingArea::builder()
        .content_width(16)
        .content_height(16)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .build();
    let p = part.clone();
    sign.set_draw_func(move |sign, cr, _, _| {
        let color = sign.color();
        cr.set_source_rgba(
            color.red().into(),
            color.green().into(),
            color.blue().into(),
            color.alpha().into(),
        );
        cr.set_line_width(2.0);
        cr.set_line_cap(gtk::cairo::LineCap::Round);
        let between = |from: f64, to: f64| from + (to - from) * p.get();
        // The one across becomes the left half, the other the right one.
        for ends in [
            [((2.0, 8.0), (2.5, 10.8)), ((14.0, 8.0), (8.0, 5.3))],
            [((8.0, 2.0), (8.0, 5.3)), ((8.0, 14.0), (13.5, 10.8))],
        ] {
            for ((x, y), (to_x, to_y)) in ends {
                cr.line_to(between(x, to_x), between(y, to_y));
            }
            let _ = cr.stroke();
        }
    });
    button.set_child(Some(&sign));
    let target = adw::CallbackAnimationTarget::new({
        let (part, sign) = (part.clone(), sign.downgrade());
        move |value| {
            part.set(value);
            if let Some(sign) = sign.upgrade() {
                sign.queue_draw();
            }
        }
    });
    let going: RefCell<Option<adw::TimedAnimation>> = RefCell::default();
    let sign = sign.downgrade();
    button.connect_active_notify(move |button| {
        let Some(sign) = sign.upgrade() else { return };
        if let Some(before) = going.take() {
            before.pause();
        }
        let to = if button.is_active() { 1.0 } else { 0.0 };
        let animation = adw::TimedAnimation::builder()
            .widget(&sign)
            .value_from(part.get())
            .value_to(to)
            .duration(TURN)
            .target(&target)
            .build();
        animation.play();
        going.replace(Some(animation));
    });
}
