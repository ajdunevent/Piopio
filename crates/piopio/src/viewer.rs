//! A picture on its own, to look at closely, on dark as in GNOME's own
//! viewer: pinch, turn the mouse's wheel or double-click to zoom, and drag
//! to move about. From Spoon.

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;

use adw::prelude::*;
use adw::{gdk, glib, gtk};

use crate::i18n::gettext;

/// How far a double click goes in, and how far one can go at all.
const CLOSER: f64 = 2.5;
const MOST: f64 = 10.0;

pub struct Viewer {
    scroll: gtk::ScrolledWindow,
    picture: gtk::Picture,
    /// 1 is all of it in view.
    zoom: Cell<f64>,
}

impl Viewer {
    fn new(picture: gtk::Picture) -> Rc<Self> {
        picture.set_content_fit(gtk::ContentFit::ScaleDown);
        picture.set_can_shrink(true);
        picture.set_size_request(-1, -1);
        picture.remove_css_class("attachment-picture");
        let scroll = gtk::ScrolledWindow::builder()
            .child(&picture)
            .hexpand(true)
            .vexpand(true)
            .build();
        let this = Rc::new(Self {
            scroll,
            picture,
            zoom: Cell::new(1.0),
        });
        this.connect();
        this
    }

    fn connect(self: &Rc<Self>) {
        // They hold the widgets; the widgets mustn't hold them.
        let pinch = gtk::GestureZoom::builder()
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        let before = Rc::new(Cell::new(1.0));
        let (weak, b) = (Rc::downgrade(self), before.clone());
        pinch.connect_begin(move |g, _| {
            if let Some(this) = weak.upgrade() {
                b.set(this.zoom.get());
                // Two fingers zoom; they don't scroll as well.
                g.set_state(gtk::EventSequenceState::Claimed);
            }
        });
        let weak = Rc::downgrade(self);
        pinch.connect_scale_changed(move |g, scale| {
            if let Some(this) = weak.upgrade() {
                let at = g.bounding_box_center().unwrap_or_else(|| this.center());
                this.zoom_to(before.get() * scale, at);
            }
        });
        self.scroll.add_controller(pinch);

        let double = gtk::GestureClick::new();
        let weak = Rc::downgrade(self);
        double.connect_pressed(move |_, n, x, y| {
            if let Some(this) = weak.upgrade().filter(|_| n == 2) {
                let to = if this.zoom.get() > 1.0 { 1.0 } else { CLOSER };
                this.zoom_to(to, (x, y));
            }
        });
        self.scroll.add_controller(double);

        let wheel = gtk::EventControllerScroll::builder()
            .flags(gtk::EventControllerScrollFlags::VERTICAL)
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        let pointer = Rc::new(Cell::new(None));
        let motion = gtk::EventControllerMotion::new();
        let p = pointer.clone();
        motion.connect_motion(move |_, x, y| p.set(Some((x, y))));
        self.scroll.add_controller(motion);
        let weak = Rc::downgrade(self);
        wheel.connect_scroll(move |c, _, dy| {
            // Two fingers on a touchpad move about, as in GNOME's own viewer.
            let ctrl = c
                .current_event_state()
                .contains(gdk::ModifierType::CONTROL_MASK);
            let zooms = ctrl || c.unit() == gdk::ScrollUnit::Wheel;
            match weak.upgrade().filter(|_| zooms) {
                Some(this) => {
                    let at = pointer.get().unwrap_or_else(|| this.center());
                    this.zoom_to(this.zoom.get() * 1.2_f64.powf(-dy), at);
                    glib::Propagation::Stop
                }
                None => glib::Propagation::Proceed,
            }
        });
        self.scroll.add_controller(wheel);

        // Fingers scroll already; this is for the mouse.
        let drag = gtk::GestureDrag::new();
        let from = Rc::new(Cell::new((0.0, 0.0)));
        let (weak, f) = (Rc::downgrade(self), from.clone());
        drag.connect_drag_begin(move |g, _, _| {
            let touch = g.current_event_device().map(|d| d.source());
            if touch == Some(gdk::InputSource::Touchscreen) {
                g.set_state(gtk::EventSequenceState::Denied);
            } else if let Some(this) = weak.upgrade() {
                let (h, v) = (this.scroll.hadjustment(), this.scroll.vadjustment());
                f.set((h.value(), v.value()));
            }
        });
        let weak = Rc::downgrade(self);
        drag.connect_drag_update(move |_, dx, dy| {
            if let Some(this) = weak.upgrade() {
                let (h, v) = from.get();
                this.scroll.hadjustment().set_value(h - dx);
                this.scroll.vadjustment().set_value(v - dy);
            }
        });
        self.scroll.add_controller(drag);
    }

    fn center(&self) -> (f64, f64) {
        let (w, h) = (self.scroll.width(), self.scroll.height());
        (f64::from(w) / 2.0, f64::from(h) / 2.0)
    }

    /// Zooms, leaving what's at a point where it is.
    fn zoom_to(&self, zoom: f64, (x, y): (f64, f64)) {
        let Some(shown) = self.picture.paintable() else {
            return;
        };
        let zoom = zoom.clamp(1.0, MOST);
        let before = self.zoom.replace(zoom);
        let size = (
            f64::from(shown.intrinsic_width()),
            f64::from(shown.intrinsic_height()),
        );
        let view = (
            f64::from(self.scroll.width()),
            f64::from(self.scroll.height()),
        );
        if size.0 <= 0.0 || size.1 <= 0.0 || view.0 <= 0.0 || view.1 <= 0.0 {
            return;
        }
        let fit = (view.0 / size.0).min(view.1 / size.1).min(1.0);
        if zoom <= 1.0 {
            self.picture.set_content_fit(gtk::ContentFit::ScaleDown);
            self.picture.set_size_request(-1, -1);
            return;
        }
        self.picture.set_content_fit(gtk::ContentFit::Contain);
        let (w, h) = (size.0 * fit * zoom, size.1 * fit * zoom);
        self.picture.set_size_request(w as i32, h as i32);
        let place = |bar: &gtk::Adjustment, size: f64, view: f64, at: f64| {
            let value = moved(
                bar.value(),
                at,
                view,
                size * fit * before,
                size * fit * zoom,
            );
            // The new size comes with the next frame; the place needs it now.
            bar.set_upper((size * fit * zoom).max(view));
            bar.set_page_size(view);
            bar.set_value(value);
        };
        place(&self.scroll.hadjustment(), size.0, view.0, x);
        place(&self.scroll.vadjustment(), size.1, view.1, y);
    }
}

/// What can be done with the picture from the viewer's header.
/// What can be done with what's shown, beside looking.
pub struct Actions {
    /// Save it elsewhere, by its name.
    pub save: bool,
    /// Put the picture itself on the clipboard.
    pub copy: bool,
}

/// A picture file as a texture. GTK reads PNG and JPEG itself; others, in
/// a Flatpak, go to a helper that doesn't start everywhere, so WebP and GIF
/// are read here (as Spoon does), turned the way their camera says.
pub fn texture(path: &Path) -> Option<gdk::Texture> {
    use image::ImageFormat::{Gif, WebP};
    let bytes = std::fs::read(path).ok()?;
    // Whoever reads it, GTK or this, not if it claims more than BUDGET.
    if !within_budget(&bytes) {
        return None;
    }
    if matches!(image::guess_format(&bytes), Ok(Gif | WebP))
        && let Some(texture) = decode_here(&bytes)
    {
        return Some(texture);
    }
    gdk::Texture::from_bytes(&glib::Bytes::from_owned(bytes)).ok()
}

/// Whether a picture fits in BUDGET once decoded, by the size its header
/// claims: read before anything is set aside for it. Formats this can't
/// read are left to GTK, which in a Flatpak hands them to a sandboxed
/// helper with its own limits; the ones GTK reads itself (PNG, JPEG, TIFF)
/// are all read here.
fn within_budget(bytes: &[u8]) -> bool {
    let Ok(reader) = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format()
    else {
        return true;
    };
    if reader.format().is_none() {
        return true;
    }
    match reader.into_dimensions() {
        Ok((w, h)) => u64::from(w) * u64::from(h) * 4 <= BUDGET,
        // A header it can't make sense of: not handed on either.
        Err(_) => false,
    }
}

/// The most memory a picture may take once decoded: a 128-megapixel photo.
/// A small file can claim to be far larger than it is; such a one is
/// refused before anything is set aside for it.
pub const BUDGET: u64 = 512 * 1024 * 1024;

/// A decoder for a picture, if it fits in `budget` once decoded.
pub fn decoder_within<'a, R: std::io::BufRead + std::io::Seek + 'a>(
    reader: image::ImageReader<R>,
    budget: u64,
) -> Option<impl image::ImageDecoder + 'a> {
    use image::ImageDecoder;
    let mut reader = reader.with_guessed_format().ok()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(budget);
    reader.limits(limits);
    let decoder = reader.into_decoder().ok()?;
    (decoder.total_bytes() <= budget).then_some(decoder)
}

fn decode_here(bytes: &[u8]) -> Option<gdk::Texture> {
    use image::{DynamicImage, ImageDecoder, ImageReader};
    let reader = ImageReader::new(std::io::Cursor::new(bytes));
    let mut decoder = decoder_within(reader, BUDGET)?;
    let turn = decoder.orientation().ok()?;
    let mut picture = DynamicImage::from_decoder(decoder).ok()?;
    picture.apply_orientation(turn);
    let picture = picture.into_rgba8();
    let (width, height) = picture.dimensions();
    let texture = gdk::MemoryTexture::new(
        i32::try_from(width).ok()?,
        i32::try_from(height).ok()?,
        gdk::MemoryFormat::R8g8b8a8,
        &glib::Bytes::from_owned(picture.into_raw()),
        width as usize * 4,
    );
    Some(texture.upcast())
}

/// The window for what's looked at, where there's room for one: always
/// the same one, made when first needed. What it shows is kept with it, for
/// the gestures.
struct Shown {
    window: adw::Window,
    toasts: adw::ToastOverlay,
    viewer: RefCell<Option<Rc<Viewer>>>,
}

thread_local! {
    static SHOWN: RefCell<Option<Rc<Shown>>> = const { RefCell::new(None) };
    /// The main window whose closing closes this one too.
    static HOOKED: RefCell<glib::WeakRef<gtk::Window>> = RefCell::default();
}

impl Shown {
    fn get(main: Option<gtk::Window>) -> Rc<Self> {
        if let Some(shown) = SHOWN.with_borrow(Clone::clone) {
            return shown;
        }
        let toasts = adw::ToastOverlay::new();
        let window = adw::Window::builder()
            .default_width(1000)
            .default_height(800)
            .width_request(360)
            .height_request(294)
            .content(&toasts)
            .css_classes(["viewer"])
            .build();
        if let Some(main) = &main {
            window.set_application(main.application().as_ref());
            // It isn't there without the other. On closing, not on destroy:
            // that only comes once nothing holds a window, and this is held.
            if HOOKED.with_borrow(|h| h.upgrade().as_ref() != Some(main)) {
                HOOKED.with_borrow(|h| h.set(Some(main)));
                main.connect_close_request(|_| {
                    if let Some(shown) = SHOWN.with_borrow_mut(Option::take) {
                        shown.viewer.take();
                        shown.window.destroy();
                    }
                    glib::Propagation::Proceed
                });
            }
        }
        let keys = gtk::ShortcutController::new();
        keys.set_scope(gtk::ShortcutScope::Global);
        keys.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("Escape"),
            Some(gtk::NamedAction::new("window.close")),
        ));
        window.add_controller(keys);
        let shown = Rc::new(Self {
            window,
            toasts,
            viewer: RefCell::default(),
        });
        // Closed, it's let go of with what it showed (a moving picture
        // stops), and the next picture gets a new one: a window once
        // destroyed can't be shown again.
        shown.window.connect_close_request(|_| {
            if let Some(shown) = SHOWN.with_borrow_mut(Option::take) {
                shown.viewer.take();
                shown.toasts.set_child(gtk::Widget::NONE);
            }
            glib::Propagation::Proceed
        });
        SHOWN.with_borrow_mut(|s| *s = Some(shown.clone()));
        shown
    }
}

/// Shows the picture at `path`: in a window of its own, always the same one,
/// or on a narrow screen as a page that fills the window there is (as in
/// Spoon). Saving and copying work on their own, whatever the chat does
/// meanwhile.
pub fn show(parent: &impl IsA<gtk::Widget>, name: &str, path: &Path, actions: Actions) {
    let picture = if crate::animation::is_animated(path) {
        crate::animation::looping(path)
    } else {
        // Read away from the window's thread.
        let picture = gtk::Picture::new();
        let (p, file) = (picture.downgrade(), path.to_owned());
        glib::spawn_future_local(async move {
            let read = gtk::gio::spawn_blocking(move || texture(&file)).await;
            if let (Some(p), Ok(Some(t))) = (p.upgrade(), read) {
                p.set_paintable(Some(&t));
            }
        });
        picture
    };
    let viewer = Viewer::new(picture);
    let header = adw::HeaderBar::new();
    if actions.save {
        let button = gtk::Button::builder()
            .icon_name("floppy-symbolic")
            .tooltip_text(gettext("Save As…"))
            .build();
        let (path, name) = (path.to_owned(), name.to_owned());
        button.connect_clicked(move |b| save(b, &path, &name));
        header.pack_start(&button);
    }
    if actions.copy {
        let button = gtk::Button::builder()
            .icon_name("edit-copy-symbolic")
            .tooltip_text(gettext("Copy Image"))
            .build();
        let path = path.to_owned();
        button.connect_clicked(move |b| copy(b, &path));
        header.pack_start(&button);
    }
    let view = adw::ToolbarView::new();
    view.add_top_bar(&header);
    view.set_content(Some(&viewer.scroll));
    if let Some(pages) = narrow_pages(parent.upcast_ref()) {
        // What the gestures are about has to last as long as it's shown.
        let keep = RefCell::new(Some(viewer));
        let page = adw::NavigationPage::builder()
            .title(name)
            .child(&view)
            .css_classes(["viewer"])
            .build();
        page.connect_hidden(move |_| {
            keep.take();
        });
        pages.push(&page);
        return;
    }
    let main = parent.root().and_downcast::<gtk::Window>();
    let shown = Shown::get(main);
    shown.viewer.replace(Some(viewer));
    shown.window.set_title(Some(name));
    shown.toasts.set_child(Some(&view));
    shown.window.present();
}

/// Says something in the window `widget` is in.
fn toast(widget: &impl IsA<gtk::Widget>, text: &str) {
    let mut at = widget.parent();
    while let Some(w) = at {
        if let Some(toasts) = w.downcast_ref::<adw::ToastOverlay>() {
            toasts.add_toast(adw::Toast::new(text));
            return;
        }
        at = w.parent();
    }
}

/// Asks where to save the file at `path`, and copies it there.
fn save(button: &gtk::Button, path: &Path, name: &str) {
    let dialog = gtk::FileDialog::builder()
        .title(gettext("Save File"))
        .modal(true)
        .initial_name(name)
        .build();
    let source = gtk::gio::File::for_path(path);
    let over = button.root().and_downcast::<gtk::Window>();
    let button = button.downgrade();
    dialog.save(over.as_ref(), gtk::gio::Cancellable::NONE, move |chosen| {
        let Ok(dest) = chosen else { return };
        glib::spawn_future_local(async move {
            let copied = source
                .copy_future(
                    &dest,
                    gtk::gio::FileCopyFlags::OVERWRITE,
                    glib::Priority::DEFAULT,
                )
                .0
                .await;
            let Some(button) = button.upgrade() else {
                return;
            };
            match copied {
                Ok(()) => toast(&button, &gettext("Saved")),
                Err(e) => toast(
                    &button,
                    &crate::i18n::fill(
                        &gettext("Couldn’t save the file: {error}"),
                        &[("error", e.message())],
                    ),
                ),
            }
        });
    });
}

/// Puts the picture itself on the clipboard (the first frame, if it moves).
fn copy(button: &gtk::Button, path: &Path) {
    match texture(path) {
        Some(texture) => button.clipboard().set_texture(&texture),
        None => toast(button, &gettext("Couldn’t copy the picture")),
    }
}

/// The window's pages, on a narrow screen (where the chat list and a chat
/// don't fit side by side); None where a dialog has room.
fn narrow_pages(widget: &gtk::Widget) -> Option<adw::NavigationView> {
    let mut at = widget.parent();
    let mut narrow = false;
    while let Some(w) = at {
        if let Some(split) = w.downcast_ref::<adw::NavigationSplitView>() {
            narrow = split.is_collapsed();
        }
        if w.widget_name() == "pages"
            && let Some(pages) = w.downcast_ref::<adw::NavigationView>()
        {
            return narrow.then(|| pages.clone());
        }
        at = w.parent();
    }
    None
}

/// Where to scroll to so that what's at a point stays there, as the picture
/// goes from one size to another. It's centered while smaller than the view.
fn moved(value: f64, at: f64, view: f64, before: f64, after: f64) -> f64 {
    let edge = |size: f64| ((view - size) / 2.0).max(0.0);
    let part = (value + at - edge(before)) / before;
    (edge(after) + part * after - at).clamp(0.0, (after - view).max(0.0))
}

#[cfg(test)]
mod tests {
    use super::moved;
    use adw::prelude::*;

    #[test]
    fn webp_is_read_here() {
        // What GTK would hand to a helper that may not start.
        let path = std::env::temp_dir().join(format!("piopio-{}.webp", std::process::id()));
        image::RgbaImage::from_pixel(6, 4, image::Rgba([200, 90, 40, 255]))
            .save_with_format(&path, image::ImageFormat::WebP)
            .unwrap();
        let texture = super::texture(&path).expect("a texture");
        assert_eq!((texture.width(), texture.height()), (6, 4));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn zooming_stays_put() {
        // All in view, twice as large around the middle.
        assert_eq!(moved(0.0, 50.0, 100.0, 100.0, 200.0), 50.0);
        // At the edge, it stays at the edge.
        assert_eq!(moved(0.0, 0.0, 100.0, 100.0, 200.0), 0.0);
        assert_eq!(moved(0.0, 100.0, 100.0, 100.0, 200.0), 100.0);
        // Narrower than the view, before and after.
        assert_eq!(moved(0.0, 50.0, 100.0, 20.0, 40.0), 0.0);
        // Further in, and back out again.
        let there = moved(50.0, 30.0, 100.0, 200.0, 400.0);
        assert_eq!(moved(there, 30.0, 100.0, 400.0, 200.0), 50.0);
    }

    #[test]
    fn a_picture_claiming_too_much_is_refused() {
        use image::ImageDecoder;
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(4, 4, image::Rgba([1, 2, 3, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let read = |png: &[u8]| {
            let reader = image::ImageReader::new(std::io::Cursor::new(png.to_vec()));
            super::decoder_within(reader, super::BUDGET).map(|d| d.dimensions())
        };
        assert_eq!(read(&png), Some((4, 4)));
        // The header says 40,000 × 40,000, its checksum made right again.
        png[16..20].copy_from_slice(&40_000u32.to_be_bytes());
        png[20..24].copy_from_slice(&40_000u32.to_be_bytes());
        let mut c = 0xffff_ffffu32;
        for b in &png[12..29] {
            c ^= u32::from(*b);
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xedb8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
        }
        png[29..33].copy_from_slice(&(!c).to_be_bytes());
        assert_eq!(read(&png), None);
        // Nor does GTK get it.
        assert!(!super::within_budget(&png));
    }

    #[test]
    fn a_jpeg_claiming_too_much_never_reaches_gtk() {
        let mut jpeg = Vec::new();
        image::RgbImage::from_pixel(8, 8, image::Rgb([1, 2, 3]))
            .write_to(
                &mut std::io::Cursor::new(&mut jpeg),
                image::ImageFormat::Jpeg,
            )
            .unwrap();
        assert!(super::within_budget(&jpeg));
        // The frame header: FF C0, length, precision, then height and width.
        let at = jpeg
            .windows(2)
            .position(|w| w == [0xff, 0xc0])
            .expect("a baseline frame header");
        jpeg[at + 5..at + 7].copy_from_slice(&20_000u16.to_be_bytes());
        jpeg[at + 7..at + 9].copy_from_slice(&20_000u16.to_be_bytes());
        assert!(jpeg.len() < 1000);
        assert!(!super::within_budget(&jpeg));
    }
}
