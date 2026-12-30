//! Sharing files in a conversation: what's about to be sent, shown in the
//! box to write in, over the text (the tray), and sending.
//!
//! Files wait in the tray with the draft: those made for sending, and
//! chosen ones up to [`KEEP_UP_TO`], are copied to a folder of the
//! conversation's own, so they're still there after Piopio closes. Each is
//! sent as a message of its own, and the text after them, as every XMPP
//! app understands that.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use adw::prelude::*;
use adw::{gdk, glib, gtk};
use piopio_dbus::{ConversationProxy, DaemonProxy};
use zbus::zvariant::Value;

use crate::client::run;

/// Runs slow file work (reading, decoding) on a worker thread, not the
/// window's or the D-Bus one.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    gtk::gio::spawn_blocking(f).await.ok()
}
use crate::i18n::gettext;
use crate::window::Window;

/// Pictures over this size offer to be shrunk before sending.
const COMPRESS_OVER: u64 = 1_000_000;
/// The longest side of a picture's preview in the tray.
const PREVIEW_SIDE: u32 = 360;
/// Chosen files up to this size are copied to wait with the draft.
const KEEP_UP_TO: u64 = 50_000_000;
/// How high a picture is in the tray, alone and beside others.
const HIGH: i32 = 128;
const LOW: i32 = 96;
/// How wide anything else is.
const WIDE: i32 = 220;

/// A file about to be sent.
#[derive(Clone, Debug)]
pub struct Outgoing {
    pub path: PathBuf,
    /// What it's called in the conversation.
    pub name: String,
    /// Made for sending (pasted, just taken or recorded), so ours to
    /// remove once sent or not wanted.
    pub temporary: bool,
    /// What it is, for asking about something just made ("Photo").
    pub what: Option<&'static str>,
}

impl Outgoing {
    /// A file the user chose: sent under its own name, and left alone.
    pub fn chosen(path: PathBuf) -> Self {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());
        Self {
            path,
            name,
            temporary: false,
            what: None,
        }
    }

    fn kind(&self) -> Kind {
        let ext = Path::new(&self.name)
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        match ext.as_str() {
            "jpg" | "jpeg" | "png" | "webp" => Kind::Photo,
            "gif" | "apng" => Kind::Picture,
            "mp4" | "m4v" | "webm" | "mov" | "mkv" => Kind::Video,
            "ogg" | "oga" | "opus" | "mp3" | "m4a" | "aac" | "wav" | "flac" => Kind::Audio,
            _ => Kind::Other,
        }
    }

    /// Its kind, looking inside a picture to see whether it moves (reads
    /// the file: not on the window's thread).
    fn sniffed_kind(&self) -> Kind {
        match self.kind() {
            Kind::Photo | Kind::Picture if crate::animation::is_animated(&self.path) => {
                Kind::Moving
            }
            kind => kind,
        }
    }

    fn size(&self) -> u64 {
        std::fs::metadata(&self.path).map_or(0, |m| m.len())
    }

    pub fn discard(&self) {
        if self.temporary {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A still picture that shrinking helps.
    Photo,
    /// A picture that may move, by its name ([`Kind::Moving`] if it does,
    /// once looked at); never shrunk.
    Picture,
    /// A picture that moves: shown moving, never shrunk.
    Moving,
    Video,
    Audio,
    Other,
}

/// A new file in the temporary folder, named for when it was made, as
/// `<what>-YYYYMMDD-HHMMSS.<ext>` (lowercase). The folder is the sandbox's
/// own.
pub fn new_temporary(what: &'static str, ext: &str) -> Outgoing {
    let stamp = glib::DateTime::now_local()
        .ok()
        .and_then(|d| d.format("%Y%m%d-%H%M%S").ok())
        .map(|s| s.to_string())
        .unwrap_or_default();
    let name = format!("{}-{stamp}.{ext}", what.to_lowercase());
    let dir = glib::tmp_dir().join(format!("piopio-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    Outgoing {
        path: dir.join(format!("{}-{name}", glib::monotonic_time())),
        name,
        temporary: true,
        what: Some(what),
    }
}

fn stop_media(widget: &gtk::Widget) {
    if let Some(video) = widget.downcast_ref::<gtk::Video>()
        && let Some(stream) = video.media_stream()
    {
        stream.pause();
    }
    if let Some(controls) = widget.downcast_ref::<gtk::MediaControls>()
        && let Some(stream) = controls.media_stream()
    {
        stream.pause();
    }
    let mut child = widget.first_child();
    while let Some(c) = child {
        stop_media(&c);
        child = c.next_sibling();
    }
}

/// The picture, decoded away from the window's thread (a phone's photo
/// takes a while) and shown once it's ready.
fn picture_preview(path: &Path) -> gtk::Picture {
    let picture = gtk::Picture::builder()
        .can_shrink(true)
        .content_fit(gtk::ContentFit::Contain)
        .height_request(220)
        .css_classes(["attachment-picture"])
        .build();
    let path = path.to_owned();
    let weak = picture.downgrade();
    glib::spawn_future_local(async move {
        let decoded = blocking(move || decode_preview(&path)).await.flatten();
        if let (Some((w, h, rgba)), Some(picture)) = (decoded, weak.upgrade()) {
            let texture = gdk::MemoryTexture::new(
                w as i32,
                h as i32,
                gdk::MemoryFormat::R8g8b8a8,
                &glib::Bytes::from_owned(rgba),
                w as usize * 4,
            );
            picture.set_paintable(Some(&texture));
        }
    });
    picture
}

/// The picture, the right way up and small, as RGBA.
fn decode_preview(path: &Path) -> Option<(u32, u32, Vec<u8>)> {
    use image::ImageDecoder;
    let reader = image::ImageReader::open(path).ok()?;
    let mut decoder = crate::viewer::decoder_within(reader, crate::viewer::BUDGET)?;
    let orientation = decoder.orientation().ok()?;
    let mut image = image::DynamicImage::from_decoder(decoder).ok()?;
    image.apply_orientation(orientation);
    let small = image.thumbnail(PREVIEW_SIDE, PREVIEW_SIDE).to_rgba8();
    Some((small.width(), small.height(), small.into_raw()))
}

/// Sends a file as a message of its own.
pub async fn send(
    proxy: &ConversationProxy<'static>,
    file: &Outgoing,
    compress: bool,
) -> zbus::Result<()> {
    let path = file.path.clone();
    let opened = blocking(move || std::fs::File::open(path))
        .await
        .unwrap_or_else(|| Err(std::io::Error::other("stopped")));
    let proxy = proxy.clone();
    let name = file.name.clone();
    run(async move {
        let f = opened.map_err(|e| zbus::Error::Failure(format!("can't read the file: {e}")))?;
        let mut options = HashMap::new();
        if compress {
            options.insert("compress", Value::from(true));
        }
        proxy
            .send_file(zbus::zvariant::Fd::from(&f), &name, options)
            .await
            .map(drop)
    })
    .await
}

/// Writes a pasted or dropped picture to a file of its own, to attach;
/// `ext` names its format.
pub async fn write_temporary(data: Vec<u8>, ext: &str) -> Result<Outgoing, String> {
    let file = new_temporary("Image", ext);
    let path = file.path.clone();
    blocking(move || std::fs::write(&path, &data))
        .await
        .unwrap_or_else(|| Err(std::io::Error::other("stopped")))
        .map_err(|e| e.to_string())?;
    Ok(file)
}

/// A file in the tray, and what it looks like there.
struct Held {
    file: Outgoing,
    kind: Kind,
    size: u64,
    /// Copied into the conversation's folder: it stays with the draft.
    kept: bool,
    /// A picture's width over its height, for its tile.
    aspect: f64,
}

/// A picture's width over its height (1 when it can't be told).
fn aspect(path: &Path) -> f64 {
    image::image_dimensions(path)
        .ok()
        .filter(|&(_, h)| h > 0)
        .map_or(1.0, |(w, h)| f64::from(w) / f64::from(h))
}

/// Files that go with the next message, in the box to write in, over the
/// text. As in Spoon.
pub struct Tray {
    /// The files, side by side: goes in the box, over the text.
    pub widget: gtk::ScrolledWindow,
    /// How they'll be sent: goes above the box.
    pub note: gtk::Label,
    row: gtk::Box,
    /// Shrinks large photos; shown when there's one. Goes under the box.
    pub compress: gtk::CheckButton,
    held: RefCell<Vec<Held>>,
    /// Taken to be sent, and not sent yet: still in the folder, and in its
    /// index, until each is.
    sending: RefCell<Vec<Held>>,
    /// Where files wait with the draft; None until the conversation is
    /// known.
    folder: RefCell<Option<PathBuf>>,
    /// Text is being written too (the note says where it goes).
    with_text: Cell<bool>,
    /// A message is being edited: the files wait out of sight.
    hidden: Cell<bool>,
    changed: RefCell<Option<Box<dyn Fn()>>>,
    window: Weak<Window>,
}

impl Tray {
    pub fn new(window: &Rc<Window>, bus: zbus::Connection) -> Rc<Self> {
        let note = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .visible(false)
            .css_classes(["caption", "dim-label"])
            .margin_top(8)
            .margin_start(20)
            .margin_end(20)
            .build();
        let row = gtk::Box::builder().spacing(8).build();
        let widget = gtk::ScrolledWindow::builder()
            .child(&row)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .hscrollbar_policy(gtk::PolicyType::External)
            .propagate_natural_height(true)
            .margin_top(4)
            .margin_bottom(4)
            .margin_start(4)
            .margin_end(4)
            .visible(false)
            .build();
        let compress = gtk::CheckButton::builder()
            .label(gettext("_Compress photos"))
            .use_underline(true)
            .halign(gtk::Align::Start)
            .margin_start(12)
            .margin_bottom(4)
            .visible(false)
            .build();
        let this = Rc::new(Self {
            widget,
            note,
            row,
            compress,
            held: RefCell::default(),
            sending: RefCell::default(),
            folder: RefCell::default(),
            with_text: Cell::new(false),
            hidden: Cell::new(false),
            changed: RefCell::default(),
            window: Rc::downgrade(window),
        });
        // The choice is remembered for next time, as before.
        let check = this.compress.clone();
        glib::spawn_future_local({
            let bus = bus.clone();
            async move {
                let b = bus.clone();
                let on = run(async move { DaemonProxy::new(&b).await?.compress_images().await })
                    .await
                    .unwrap_or(true);
                check.set_active(on);
                check.connect_toggled(move |c| {
                    let (bus, on) = (bus.clone(), c.is_active());
                    glib::spawn_future_local(async move {
                        let _ = run(async move {
                            DaemonProxy::new(&bus).await?.set_compress_images(on).await
                        })
                        .await;
                    });
                });
            }
        });
        this
    }

    pub fn is_empty(&self) -> bool {
        self.held.borrow().is_empty()
    }

    pub fn connect_changed(&self, f: impl Fn() + 'static) {
        self.changed.replace(Some(Box::new(f)));
    }

    /// Hides the files while a message is edited, and shows them after.
    pub fn set_hidden(&self, on: bool) {
        self.hidden.set(on);
        self.place();
    }

    fn place(&self) {
        let held = self.held.borrow();
        let shown = !self.hidden.get();
        self.widget.set_visible(shown && !held.is_empty());
        self.compress
            .set_visible(shown && held.iter().any(shrinkable));
        drop(held);
        self.show_note();
    }

    /// Whether text goes with the files, for the note.
    pub fn set_with_text(&self, on: bool) {
        if self.with_text.replace(on) != on {
            self.show_note();
        }
    }

    /// The conversation's own folder, for `own`'s chat with `peer`; what
    /// waited there with the draft comes back.
    pub fn open(self: &Rc<Self>, own: &str, peer: &str) {
        let safe = |s: &str| s.replace(['/', '\\'], "_");
        let folder = glib::user_data_dir()
            .join("piopio")
            .join("attached")
            .join(safe(own))
            .join(safe(peer));
        self.folder.replace(Some(folder.clone()));
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let found = blocking(move || {
                let index = std::fs::read_to_string(folder.join("index")).unwrap_or_default();
                index
                    .lines()
                    .filter_map(|l| l.split_once('\t'))
                    .map(|(stored, name)| Outgoing {
                        path: folder.join(stored),
                        name: name.to_owned(),
                        temporary: true,
                        what: None,
                    })
                    .filter(|f| f.path.exists())
                    .map(|f| {
                        let (kind, size, aspect) = (f.sniffed_kind(), f.size(), aspect(&f.path));
                        Held {
                            file: f,
                            kind,
                            size,
                            kept: true,
                            aspect,
                        }
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .unwrap_or_default();
            if let Some(this) = weak.upgrade()
                && !found.is_empty()
            {
                this.held.borrow_mut().extend(found);
                this.redraw();
            }
        });
    }

    /// Adds files: copied to wait with the draft where they can be.
    pub fn add(self: &Rc<Self>, files: Vec<Outgoing>) {
        let folder = self.folder.borrow().clone();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let held = blocking(move || {
                files
                    .into_iter()
                    .map(|f| {
                        let (kind, size, aspect) = (f.sniffed_kind(), f.size(), aspect(&f.path));
                        match folder.as_ref().and_then(|d| keep(d, &f, size)) {
                            Some(kept) => Held {
                                file: kept,
                                kind,
                                size,
                                kept: true,
                                aspect,
                            },
                            None => Held {
                                file: f,
                                kind,
                                size,
                                kept: false,
                                aspect,
                            },
                        }
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .unwrap_or_default();
            if let Some(this) = weak.upgrade() {
                this.held.borrow_mut().extend(held);
                this.save_index();
                this.redraw();
            }
        });
    }

    /// The files to send now, in order, and whether to shrink photos; the
    /// tray empties.
    pub fn take(self: &Rc<Self>) -> (Vec<Outgoing>, bool) {
        let held: Vec<Held> = self.held.borrow_mut().drain(..).collect();
        let shrink = held.iter().any(shrinkable) && self.compress.is_active();
        let files = held.iter().map(|h| h.file.clone()).collect();
        self.sending.borrow_mut().extend(held);
        self.redraw();
        (files, shrink)
    }

    /// Done with a sent file: its copy goes, and the index without it.
    pub fn sent(&self, file: &Outgoing) {
        self.sending
            .borrow_mut()
            .retain(|h| h.file.path != file.path);
        file.discard();
        self.save_index();
    }

    /// Files that couldn't be sent go back in the tray, as they were.
    pub fn put_back(self: &Rc<Self>, files: Vec<Outgoing>) {
        let back: Vec<Held> = {
            let mut sending = self.sending.borrow_mut();
            files
                .iter()
                .filter_map(|f| {
                    let at = sending.iter().position(|h| h.file.path == f.path)?;
                    Some(sending.remove(at))
                })
                .collect()
        };
        self.held.borrow_mut().extend(back);
        self.save_index();
        self.redraw();
    }

    fn remove(self: &Rc<Self>, at: usize) {
        let gone = {
            let mut held = self.held.borrow_mut();
            (at < held.len()).then(|| held.remove(at))
        };
        if let Some(h) = gone {
            if h.kept {
                h.file.discard();
            }
            self.save_index();
            self.redraw();
        }
    }

    /// Lists what's kept in the folder, for next time: what waits, and
    /// what's still being sent. The folder goes once nothing is left in it.
    /// Right away, not later: a later one could undo a newer one, or take
    /// away files that came meanwhile.
    fn save_index(&self) {
        let Some(folder) = self.folder.borrow().clone() else {
            return;
        };
        let mut index = String::new();
        let (held, sending) = (self.held.borrow(), self.sending.borrow());
        for h in held.iter().chain(sending.iter()).filter(|h| h.kept) {
            if let Some(stored) = h.file.path.file_name() {
                index.push_str(&format!("{}\t{}\n", stored.to_string_lossy(), h.file.name));
            }
        }
        if index.is_empty() {
            let _ = std::fs::remove_dir_all(&folder);
        } else {
            let _ = std::fs::create_dir_all(&folder);
            let _ = std::fs::write(folder.join("index"), index);
        }
    }

    fn show_note(&self) {
        let held = self.held.borrow();
        let text = self.with_text.get();
        let mut lines = Vec::new();
        match (held.len(), text) {
            (0, _) | (1, false) => {}
            (1, true) => lines.push(gettext("Your text will be sent after the file.")),
            (_, false) => lines.push(gettext("Files will be sent individually.")),
            (_, true) => lines.push(gettext(
                "Files will be sent individually, with your text after them.",
            )),
        }
        if held.iter().any(|h| !h.kept) {
            lines.push(gettext("Too big to keep if you close Piopio."));
        }
        self.note.set_label(&lines.join(" "));
        self.note
            .set_visible(!lines.is_empty() && !self.hidden.get());
    }

    fn redraw(self: &Rc<Self>) {
        while let Some(child) = self.row.first_child() {
            stop_media(&child);
            self.row.remove(&child);
        }
        let held = self.held.borrow();
        let alone = held.len() == 1;
        for (at, h) in held.iter().enumerate() {
            self.row.append(&self.tile(at, h, alone));
        }
        drop(held);
        self.place();
        self.show_note();
        if let Some(changed) = self.changed.borrow().as_ref() {
            changed();
        }
    }

    fn tile(self: &Rc<Self>, at: usize, h: &Held, alone: bool) -> gtk::Widget {
        let high = if alone { HIGH } else { LOW };
        let inside: gtk::Widget = match h.kind {
            Kind::Photo | Kind::Picture | Kind::Moving => {
                let picture = if h.kind == Kind::Moving {
                    crate::animation::looping(&h.file.path)
                } else {
                    picture_preview(&h.file.path)
                };
                // As it is, but not very narrow or wide; side by side, square.
                let wide = match alone {
                    true => (f64::from(high) * h.aspect).clamp(72.0, 260.0) as i32,
                    false => LOW,
                };
                picture.set_content_fit(gtk::ContentFit::Cover);
                picture.set_can_shrink(true);
                picture.set_size_request(-1, -1);
                picture.set_alternative_text(Some(&h.file.name));
                // Or it would take as much room as the picture has.
                let clamp = adw::Clamp::builder()
                    .maximum_size(wide)
                    .tightening_threshold(wide)
                    .child(&picture)
                    .build();
                let look = gtk::Button::builder()
                    .child(&clamp)
                    .tooltip_text(&h.file.name)
                    .css_classes(["flat", "tray-picture"])
                    .build();
                let (path, name) = (h.file.path.clone(), h.file.name.clone());
                look.connect_clicked(move |b| {
                    let none = crate::viewer::Actions {
                        save: false,
                        copy: false,
                    };
                    crate::viewer::show(b, &name, &path, none);
                });
                let frame = gtk::Overlay::builder()
                    .child(&look)
                    .width_request(wide)
                    .height_request(high)
                    .valign(gtk::Align::Start)
                    .overflow(gtk::Overflow::Hidden)
                    .css_classes(["tray-frame"])
                    .build();
                frame.upcast()
            }
            Kind::Video => {
                let video = gtk::Video::for_filename(Some(&h.file.path));
                video.set_autoplay(false);
                let frame = gtk::Overlay::builder()
                    .child(&video)
                    .width_request(high * 16 / 9)
                    .height_request(high)
                    .valign(gtk::Align::Start)
                    .overflow(gtk::Overflow::Hidden)
                    .css_classes(["tray-frame"])
                    .build();
                frame.upcast()
            }
            Kind::Audio | Kind::Other => {
                let card = gtk::Box::builder()
                    .spacing(10)
                    .width_request(WIDE)
                    .hexpand(false)
                    .halign(gtk::Align::Start)
                    .valign(gtk::Align::Start)
                    .height_request(LOW / 2 + 8)
                    .css_classes(["card", "tray-file"])
                    .build();
                if h.kind == Kind::Audio {
                    let media = gtk::MediaFile::for_filename(&h.file.path);
                    let play = gtk::Button::builder()
                        .icon_name("media-playback-start-symbolic")
                        .tooltip_text(gettext("Play"))
                        .valign(gtk::Align::Center)
                        .margin_start(8)
                        .css_classes(["circular", "flat"])
                        .build();
                    let m = media.clone();
                    play.connect_clicked(move |b| {
                        if m.is_playing() {
                            m.pause();
                            b.set_icon_name("media-playback-start-symbolic");
                            b.set_tooltip_text(Some(&gettext("Play")));
                        } else {
                            m.play();
                            b.set_icon_name("media-playback-pause-symbolic");
                            b.set_tooltip_text(Some(&gettext("Pause")));
                        }
                    });
                    let b = play.clone();
                    media.connect_ended_notify(move |m| {
                        if m.is_ended() {
                            b.set_icon_name("media-playback-start-symbolic");
                        }
                    });
                    // The controls hold the stream, so it stops with them.
                    let controls = gtk::MediaControls::new(Some(&media));
                    controls.set_visible(false);
                    card.append(&controls);
                    card.append(&play);
                } else {
                    card.append(
                        &gtk::Image::builder()
                            .icon_name("text-x-generic-symbolic")
                            .pixel_size(24)
                            .margin_start(12)
                            .build(),
                    );
                }
                let words = gtk::Box::builder()
                    .orientation(gtk::Orientation::Vertical)
                    .valign(gtk::Align::Center)
                    .hexpand(true)
                    .margin_end(36)
                    .build();
                words.append(
                    &gtk::Label::builder()
                        .label(&h.file.name)
                        .xalign(0.0)
                        .ellipsize(gtk::pango::EllipsizeMode::Middle)
                        .build(),
                );
                words.append(
                    &gtk::Label::builder()
                        .label(glib::format_size(h.size).as_str())
                        .xalign(0.0)
                        .css_classes(["caption", "dim-label"])
                        .build(),
                );
                card.append(&words);
                card.upcast()
            }
        };
        let remove = gtk::Button::builder()
            .icon_name("window-close-symbolic")
            .tooltip_text(gettext("Remove"))
            .halign(gtk::Align::End)
            .valign(gtk::Align::Start)
            .margin_top(4)
            .margin_end(4)
            .css_classes(["osd", "circular", "tray-remove"])
            .build();
        let weak = Rc::downgrade(self);
        remove.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.remove(at);
            }
        });
        let overlay = gtk::Overlay::builder()
            .child(&inside)
            .halign(gtk::Align::Start)
            .valign(gtk::Align::Start)
            .build();
        overlay.add_overlay(&remove);
        overlay.upcast()
    }

    /// Something went wrong with the files: said as a toast.
    pub fn toast(&self, text: &str) {
        if let Some(w) = self.window.upgrade() {
            w.toast(text);
        }
    }
}

/// A photo that shrinking helps.
fn shrinkable(h: &Held) -> bool {
    h.kind == Kind::Photo && h.size > COMPRESS_OVER
}

/// Copies (or moves, if it's ours) a file into the folder, to wait with
/// the draft; None if it's too big or can't be.
fn keep(folder: &Path, file: &Outgoing, size: u64) -> Option<Outgoing> {
    if !file.temporary && size > KEEP_UP_TO {
        return None;
    }
    std::fs::create_dir_all(folder).ok()?;
    let stored = folder.join(format!(
        "{}-{}",
        glib::monotonic_time(),
        file.name.replace('/', "_")
    ));
    if !file.temporary || std::fs::rename(&file.path, &stored).is_err() {
        std::fs::copy(&file.path, &stored).ok()?;
        file.discard();
    }
    Some(Outgoing {
        path: stored,
        name: file.name.clone(),
        temporary: true,
        what: file.what,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_by_name() {
        let f = |n: &str| Outgoing::chosen(PathBuf::from(n)).kind();
        assert!(f("a.JPG") == Kind::Photo);
        assert!(f("a.gif") == Kind::Picture);
        assert!(f("clip.webm") == Kind::Video);
        assert!(f("voice.oga") == Kind::Audio);
        assert!(f("notes.pdf") == Kind::Other);
    }
}
