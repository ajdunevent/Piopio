//! Names a message mentions, picked out with a rounded highlight behind
//! them, in the accent colour. Pango can only draw square backgrounds, so
//! the highlight is drawn here, under the label.

use std::cell::RefCell;

use adw::prelude::*;
use adw::subclass::prelude::*;
use adw::{gdk, glib, gtk};
use gtk::{graphene, gsk};

/// How strong the highlight is: on others' messages and ours in light
/// mode, and on any in dark mode.
const LIGHT: f32 = 0.3;
const LIGHT_OURS: f32 = 0.4;
const DARK: f32 = 0.6;
/// How far it reaches past the name, and how round it is.
const PAD: f32 = 2.0;
const RADIUS: f32 = 4.0;

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Marked {
        pub label: RefCell<Option<gtk::Label>>,
        pub names: RefCell<Vec<String>>,
        pub ours: std::cell::Cell<bool>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Marked {
        const NAME: &'static str = "PiopioMarked";
        type Type = super::Marked;
        type ParentType = gtk::Widget;

        fn class_init(klass: &mut Self::Class) {
            klass.set_layout_manager_type::<gtk::BinLayout>();
        }
    }

    impl ObjectImpl for Marked {
        fn dispose(&self) {
            if let Some(label) = self.label.take() {
                label.unparent();
            }
        }
    }

    impl WidgetImpl for Marked {
        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let Some(label) = self.label.borrow().clone() else {
                return;
            };
            let obj = self.obj();
            let color = tint(self.ours.get());
            let origin = label
                .compute_point(&*obj, &graphene::Point::new(0.0, 0.0))
                .unwrap_or_else(|| graphene::Point::new(0.0, 0.0));
            let (ox, oy) = label.layout_offsets();
            let (ox, oy) = (origin.x() + ox as f32, origin.y() + oy as f32);
            let layout = label.layout();
            let text = layout.text().to_string();
            let px = |units: i32| units as f32 / gtk::pango::SCALE as f32;
            for name in self.names.borrow().iter() {
                for (start, end) in whole_words(&text, name) {
                    let a = layout.index_to_pos(start as i32);
                    let b = layout.index_to_pos(end as i32);
                    // A name broken over two lines: a piece on each.
                    let pieces = if a.y() == b.y() {
                        vec![(a.x(), b.x(), a.y(), a.height())]
                    } else {
                        vec![
                            (
                                a.x(),
                                layout
                                    .width()
                                    .max(layout.pixel_size().0 * gtk::pango::SCALE),
                                a.y(),
                                a.height(),
                            ),
                            (0, b.x(), b.y(), b.height()),
                        ]
                    };
                    for (x0, x1, y, h) in pieces {
                        let rect = graphene::Rect::new(
                            ox + px(x0.min(x1)) - PAD,
                            oy + px(y),
                            px((x1 - x0).abs()) + 2.0 * PAD,
                            px(h),
                        );
                        let round = gsk::RoundedRect::from_rect(rect, RADIUS);
                        snapshot.push_rounded_clip(&round);
                        snapshot.append_color(&color, &rect);
                        snapshot.pop();
                    }
                }
            }
            obj.snapshot_child(&label, snapshot);
        }
    }
}

glib::wrapper! {
    pub struct Marked(ObjectSubclass<imp::Marked>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

/// `label` with each whole-word one of `names` highlighted; `ours`: in our
/// own message (a stronger highlight on its accent bubble).
pub fn marked(label: &gtk::Label, names: Vec<String>, ours: bool) -> gtk::Widget {
    if names.is_empty() {
        return label.clone().upcast();
    }
    let this: Marked = glib::Object::new();
    label.set_parent(&this);
    let imp = this.imp();
    imp.label.replace(Some(label.clone()));
    imp.names.replace(names);
    imp.ours.set(ours);
    this.upcast()
}

/// The highlight: the accent colour, as strong as fits the mode.
fn tint(ours: bool) -> gdk::RGBA {
    let style = adw::StyleManager::default();
    #[cfg(feature = "gnome-51")]
    let accent = style.accent_color_rgba();
    #[cfg(not(feature = "gnome-51"))]
    let accent = gdk::RGBA::parse("#3584e4").expect("a colour");
    let alpha = if style.is_dark() {
        DARK
    } else if ours {
        LIGHT_OURS
    } else {
        LIGHT
    };
    accent.with_alpha(alpha)
}

/// Where `name` is in `text` as a whole word, in any case: byte ranges.
pub fn whole_words(text: &str, name: &str) -> Vec<(usize, usize)> {
    let lower = text.to_lowercase();
    let wanted = name.to_lowercase();
    // Lowercasing kept the byte positions only if it kept the length.
    if wanted.is_empty() || lower.len() != text.len() {
        return Vec::new();
    }
    let wordy = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    lower
        .match_indices(&wanted)
        .filter(|(at, _)| {
            !wordy(text[..*at].chars().next_back())
                && !wordy(text[at + wanted.len()..].chars().next())
        })
        .map(|(at, _)| (at, at + wanted.len()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_as_whole_words() {
        assert_eq!(whole_words("Thanks rosa, Rosalynn", "Rosa"), [(7, 11)]);
        assert_eq!(
            whole_words("Ana Li and ana li", "Ana Li"),
            [(0, 6), (11, 17)]
        );
        assert!(whole_words("x_rosa", "rosa").is_empty());
    }
}
