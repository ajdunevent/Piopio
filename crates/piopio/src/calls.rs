//! The call view: who's there, how they look, the camera, hanging up.
//!
//! A call that rings shows in the window's call bars (callbar.rs); this
//! view opens once it's answered, or for a call we make. It can be closed
//! while the call goes on: the bars then lead back to it.
//!
//! A call is with one person, or a group call with several: one
//! connection to each, all sending our one camera and microphone
//! (piopio-call's Local). Each person has a tile, all as large, in as many
//! columns as suit the view's shape; tapping one gives them the most room,
//! the others in a strip, until it's tapped again. Each person shows one
//! video: the newest they send that isn't paused (someone may share their
//! screen beside their camera), else their avatar.
//!
//! Our video is the camera's, or a screen or window we share in its
//! place (share.rs). The microphone and camera each have an arrow to
//! choose another, where there are several.
//!
//! Media runs here (piopio-call); the daemon only signals. Events from
//! GStreamer's threads come to the main loop through a channel.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;

use adw::prelude::*;
use adw::subclass::prelude::*;
use adw::{glib, gtk};
use futures_util::StreamExt;
use piopio_call::{Event, Local, Media, Role};
use piopio_dbus::{CallProxy, GroupCallProxy};
use zbus::zvariant::OwnedObjectPath;

use crate::capture::{self, Camera, Chosen, Microphone, Microphones};
use crate::client::{self, run};
use crate::i18n::{fill, gettext};
use crate::share::{self, Asked, Share};
use crate::window::Window;

/// Sent in place of the camera: before one starts, and while it's off.
const NO_CAMERA: &str =
    "videotestsrc is-live=true pattern=black ! video/x-raw,width=640,height=480,framerate=30/1";
/// Between the tiles, and around them.
const GAP: i32 = 6;

mod imp {
    use super::*;

    /// Shares the room out evenly, in as many columns as suit its shape.
    /// Beside the one in focus (the first), the others only get a strip.
    #[derive(Default)]
    pub struct Even {
        size: Cell<(i32, i32)>,
        /// How much there is for all.
        pub(super) room: Cell<(i32, i32)>,
        /// The first has the focus.
        pub(super) focused: Cell<bool>,
        /// Our own picture needs a place in the strip.
        pub(super) own: Cell<bool>,
        /// Told when they have become larger or smaller.
        pub(super) resized: RefCell<Option<Rc<dyn Fn()>>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Even {
        const NAME: &'static str = "PiopioEven";
        type Type = super::Even;
        type ParentType = gtk::LayoutManager;
    }

    impl ObjectImpl for Even {}

    impl LayoutManagerImpl for Even {
        fn measure(&self, _: &gtk::Widget, _: gtk::Orientation, _: i32) -> (i32, i32, i32, i32) {
            (100, 300, -1, -1)
        }

        fn allocate(&self, widget: &gtk::Widget, width: i32, height: i32, _: i32) {
            let all: Vec<_> =
                std::iter::successors(widget.first_child(), WidgetExt::next_sibling).collect();
            self.room.set((width, height));
            let focused = self.focused.get() && !all.is_empty();
            let places = super::places(
                focused,
                all.len() - usize::from(focused),
                self.own.get(),
                width,
                height,
            );
            for (child, (x, y, wide, tall)) in all.iter().zip(&places) {
                // What was large a moment ago may not have shrunk yet.
                let least = |o| child.measure(o, -1).0;
                let w = (*wide).max(least(gtk::Orientation::Horizontal));
                let h = (*tall).max(least(gtk::Orientation::Vertical));
                child.size_allocate(&gtk::Allocation::new(*x, *y, w, h), -1);
            }
            // The last is a person, or us.
            let Some(&(.., wide, tall)) = places.last() else {
                return;
            };
            if self.size.replace((wide, tall)) != (wide, tall)
                && let Some(resized) = self.resized.borrow().clone()
            {
                // Before the next frame, however many there are.
                glib::idle_add_local_full(glib::Priority::HIGH, move || {
                    resized();
                    glib::ControlFlow::Break
                });
            }
        }
    }
}

glib::wrapper! {
    pub struct Even(ObjectSubclass<imp::Even>)
        @extends gtk::LayoutManager;
}

type Place = (i32, i32, i32, i32);

/// Where the tiles go: left, top, width and height of each. With `focus`,
/// the first gets most of the room and the `others` a strip, below when
/// the room is upright, else beside; with `own`, there's one more in the
/// strip, for our own picture, in the last corner.
fn places(focus: bool, others: usize, own: bool, width: i32, height: i32) -> Vec<Place> {
    let count = |n: usize| i32::try_from(n).unwrap_or(i32::MAX);
    if !focus {
        return even(count(others), width, height);
    }
    let strip = count(others + usize::from(own));
    if strip == 0 {
        return even(1, width, height);
    }
    // There, all is the other way around: "along" is down.
    let upright = height >= width;
    let (along, across) = if upright {
        (width, height)
    } else {
        (height, width)
    };
    // Four to three, in the direction of the strip or the other way.
    let deep = (across / 6).clamp(72, 160);
    let long = if upright { deep * 4 / 3 } else { deep * 3 / 4 };
    let in_row = ((along + GAP) / (long + GAP)).max(1);
    // Many get smaller, rather than more than two rows.
    let rows = ((strip + in_row - 1) / in_row).min(2);
    let in_row = in_row.max((strip + rows - 1) / rows);
    let long = long.min((along - (in_row - 1) * GAP) / in_row).max(1);
    let taken = rows * (deep + GAP);
    let turn = |(x, y, w, h): Place| if upright { (x, y, w, h) } else { (y, x, h, w) };
    let main = (across - taken).max(1);
    let mut all = match upright {
        true => even(1, width, main),
        false => even(1, main, height),
    };
    for i in 0..strip {
        let (row, place) = (i / in_row, i % in_row);
        let here = in_row.min(strip - row * in_row);
        let free = along - here * long - (here - 1) * GAP;
        let start = if own { free } else { free / 2 };
        all.push(turn((
            start + place * (long + GAP),
            main + GAP + row * (deep + GAP),
            long,
            deep,
        )));
    }
    all
}

/// All as large, in as many columns as suit.
fn even(count: i32, width: i32, height: i32) -> Vec<Place> {
    let columns = columns(count, width, height);
    let (wide, tall) = share_out(count.max(1), columns, width, height);
    let place = |i| {
        let (row, column) = (i / columns, i % columns);
        // The last row may not be full.
        let here = columns.min(count - row * columns);
        let start = (width - here * wide - (here - 1) * GAP) / 2;
        (
            start + column * (wide + GAP),
            row * (tall + GAP),
            wide,
            tall,
        )
    };
    (0..count).map(place).collect()
}

/// How large each of them is, in this many columns.
fn share_out(count: i32, columns: i32, width: i32, height: i32) -> (i32, i32) {
    let rows = (count + columns - 1) / columns;
    let part = |room: i32, n: i32| ((room - (n - 1) * GAP) / n).max(1);
    (part(width, columns), part(height, rows))
}

/// The number of columns that leaves each of them the most room for a face.
fn columns(count: i32, width: i32, height: i32) -> i32 {
    let room = |columns: i32| {
        let (w, h) = share_out(count, columns, width, height);
        w.min(h)
    };
    // The first of several that are as good.
    (1..=count).rev().max_by_key(|c| room(*c)).unwrap_or(1)
}

fn avatar_size(width: i32, height: i32) -> i32 {
    (width.min(height) / 2).clamp(24, 128)
}

/// What the daemon tells the window about one of our connections.
enum Signal {
    State(String),
    Description(String, String),
    Candidate(u32, String),
    /// All their video is paused.
    AllMuted(bool),
    /// Which of their videos are paused, by media line id.
    Muted(Vec<String>),
    /// Their microphone is muted.
    AudioMuted(bool),
}

/// What the daemon tells the window about a group call.
enum GroupSignal {
    State(String),
    Calls(Vec<OwnedObjectPath>),
}

/// How a view opens.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// A call we make.
    Outgoing,
    /// A call that rang, answered with the camera on or off.
    Answer { camera: bool },
}

/// What the call is, to the daemon.
enum Target {
    One(CallProxy<'static>),
    Group(GroupCallProxy<'static>),
}

/// Whether `path` is a group call's.
pub fn is_group(path: &str) -> bool {
    path.contains("/groupcall/")
}

/// Someone's tile: their avatar, or a video of theirs, with their name,
/// and whether they've muted their microphone.
struct Tile {
    widget: gtk::Overlay,
    avatar: adw::Avatar,
    /// Holds the picture shown, when there is one.
    screen: adw::Bin,
    muted: gtk::Image,
}

/// Louder than this, someone's talking.
const TALKING_DB: f64 = -45.0;
/// And still is this long after.
const TALKING_HOLD: std::time::Duration = std::time::Duration::from_millis(600);

impl Tile {
    fn new(name: &str) -> Self {
        let avatar = adw::Avatar::builder()
            .size(64)
            .text(name)
            .show_initials(true)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .build();
        let screen = adw::Bin::new();
        let muted = gtk::Image::builder()
            .icon_name("microphone-disabled-symbolic")
            .tooltip_text(gettext("Muted"))
            .pixel_size(14)
            .visible(false)
            .build();
        let label = gtk::Label::builder()
            .label(name)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        let line = gtk::Box::builder()
            .spacing(6)
            .halign(gtk::Align::Start)
            .valign(gtk::Align::End)
            .css_classes(["call-name"])
            .build();
        line.append(&muted);
        line.append(&label);
        let widget = gtk::Overlay::builder()
            .child(&avatar)
            .overflow(gtk::Overflow::Hidden)
            .css_classes(["call-tile"])
            .build();
        widget.add_overlay(&screen);
        widget.add_overlay(&line);
        Self {
            widget,
            avatar,
            screen,
            muted,
        }
    }
}

/// Someone in the call: our connection with them, and their tile.
struct Peer {
    path: String,
    proxy: CallProxy<'static>,
    media: Arc<piopio_call::Call>,
    tile: Tile,
    /// Their videos, in the order they came, by media line id.
    videos: RefCell<Vec<(Option<String>, gtk::Picture)>>,
    /// Those paused.
    muted: RefCell<Vec<String>>,
    /// All of them are.
    all_muted: Cell<bool>,
    /// The connection is up.
    connected: Cell<bool>,
    /// When they were last heard talking.
    talked: Cell<Option<std::time::Instant>>,
}

impl Peer {
    /// The video to show.
    fn shown(&self) -> Option<gtk::Picture> {
        newest_unpaused(
            &self.videos.borrow(),
            &self.muted.borrow(),
            self.all_muted.get(),
        )
        .cloned()
    }
}

/// Of someone's videos (by media line id, in the order they came), the
/// newest not paused: a screen they share beside their camera while it
/// goes on, else the camera.
fn newest_unpaused<'a, T>(
    videos: &'a [(Option<String>, T)],
    muted: &[String],
    all_muted: bool,
) -> Option<&'a T> {
    if all_muted {
        return None;
    }
    videos
        .iter()
        .rev()
        .find(|(mid, _)| mid.as_ref().is_none_or(|m| !muted.contains(m)))
        .map(|(_, v)| v)
}

pub struct CallView {
    window: Weak<Window>,
    dialog: adw::Dialog,
    toasts: adw::ToastOverlay,
    target: Target,
    pub name: String,
    /// The name, and how the call stands.
    title: adw::WindowTitle,
    /// Alone, or the tiles.
    stack: gtk::Stack,
    /// How it stands, while alone.
    status: gtk::Label,
    grid: gtk::Box,
    even: Even,
    /// The one with the most room, by path.
    focused: RefCell<Option<String>>,
    /// Our own picture, in its corner or in the strip.
    own: gtk::Picture,
    corner: gtk::Overlay,
    mute: gtk::ToggleButton,
    /// Beside it: which microphone, where there are several.
    microphone: gtk::MenuButton,
    which_microphone: gtk::gio::SimpleAction,
    /// Our camera, on or off; in a voice call, turning it on adds video.
    camera: gtk::Button,
    /// Beside it: which camera, where there are several.
    lenses: gtk::MenuButton,
    which_camera: gtk::gio::SimpleAction,
    /// Shares a screen or window in place of the camera, where the desktop
    /// can.
    share: gtk::Button,
    /// Tells that the screen is shared.
    sharing_line: gtk::Revealer,
    /// What's shared now.
    sharing: RefCell<Option<Share>>,
    microphones: RefCell<Option<Microphones>>,
    /// Another than the usual microphone: its source.
    chosen_microphone: RefCell<Option<String>>,
    /// The call has video, either way.
    video: Cell<bool>,
    /// Ours is on (or should be, once a camera starts).
    camera_on: Cell<bool>,
    local: RefCell<Option<Arc<Local>>>,
    peers: RefCell<Vec<Rc<Peer>>>,
    state: RefCell<String>,
    end_reason: RefCell<String>,
    started: Cell<Option<std::time::Instant>>,
    ended: Cell<bool>,
    /// The cameras there are, which is in use, and how to reach them.
    cameras: RefCell<Arc<Vec<Vec<Camera>>>>,
    chosen: Cell<Option<Chosen>>,
    portal: RefCell<Arc<Option<std::os::fd::OwnedFd>>>,
    /// A camera is being started or stopped.
    busy: Cell<bool>,
    /// What keeps the device awake, and how.
    awake: Cell<Option<(u32, gtk::ApplicationInhibitFlags)>>,
}

/// Opens the view for the call at `path`: one we just made, or one that
/// rang and is answered now. A group call's too.
pub async fn open(
    window: &Rc<Window>,
    path: OwnedObjectPath,
    start: Start,
) -> Option<Rc<CallView>> {
    if is_group(path.as_str()) {
        return open_group(window, path, start).await;
    }
    let bus = client::bus().await.ok()?;
    let p = path.clone();
    let loaded = run(async move {
        let proxy = CallProxy::builder(&bus).path(p)?.build().await?;
        let name = proxy.peer_name().await.or(proxy.peer().await)?;
        let state = proxy.state().await?;
        let video = proxy.video().await?;
        Ok::<_, zbus::Error>((proxy, name, state, video))
    })
    .await;
    let (proxy, name, state, video) = loaded.ok()?;
    if state == "ended" {
        return None;
    }
    let camera = match start {
        Start::Outgoing => video,
        Start::Answer { camera } => camera && video,
    };
    let view = CallView::new(
        window,
        Target::One(proxy.clone()),
        name.clone(),
        video,
        camera,
        state,
    );
    view.follow_one();
    view.start_local();
    let role = match start {
        Start::Outgoing => Role::Offerer,
        Start::Answer { .. } => {
            view.state.replace("connecting".into());
            Role::Answerer
        }
    };
    // Media first, so the offer finds us ready.
    view.add_peer(path.to_string(), proxy.clone(), name, role);
    if role == Role::Answerer {
        glib::spawn_future_local(async move {
            let _ = run(async move { proxy.accept().await }).await;
        });
    }
    view.say();
    Some(view)
}

async fn open_group(
    window: &Rc<Window>,
    path: OwnedObjectPath,
    start: Start,
) -> Option<Rc<CallView>> {
    let bus = client::bus().await.ok()?;
    let loaded = run(async move {
        let proxy = GroupCallProxy::builder(&bus).path(path)?.build().await?;
        let title = proxy.title().await?;
        let state = proxy.state().await?;
        let video = proxy.video().await?;
        Ok::<_, zbus::Error>((proxy, title, state, video))
    })
    .await;
    let (proxy, title, state, video) = loaded.ok()?;
    if state == "ended" {
        return None;
    }
    let camera = match start {
        Start::Outgoing => video,
        Start::Answer { camera } => camera && video,
    };
    let view = CallView::new(
        window,
        Target::Group(proxy.clone()),
        title,
        video,
        camera,
        state,
    );
    view.start_local();
    view.follow_group();
    if let Start::Answer { .. } = start {
        glib::spawn_future_local(async move {
            let _ = run(async move { proxy.accept().await }).await;
        });
    }
    Some(view)
}

/// What an arrow offers, and which one it is now. Alone, there's nothing to
/// choose.
fn choose(
    arrow: &gtk::MenuButton,
    action: &gtk::gio::SimpleAction,
    names: &[String],
    now: Option<usize>,
) {
    let menu = gtk::gio::Menu::new();
    for (i, name) in (0i32..).zip(names) {
        let item = gtk::gio::MenuItem::new(Some(name), None);
        let action = format!("call.{}", action.name());
        item.set_action_and_target_value(Some(&action), Some(&i.to_variant()));
        menu.append_item(&item);
    }
    let now = now.and_then(|n| i32::try_from(n).ok()).unwrap_or(-1);
    action.set_state(&now.to_variant());
    arrow.set_menu_model(Some(&menu));
    arrow.set_visible(names.len() > 1);
}

impl CallView {
    fn new(
        window: &Rc<Window>,
        target: Target,
        name: String,
        video: bool,
        camera_on: bool,
        state: String,
    ) -> Rc<Self> {
        let hide = gtk::Button::builder()
            .icon_name("go-down-symbolic")
            .tooltip_text(gettext("Back to Chats"))
            .build();
        let title = adw::WindowTitle::new(&name, &gettext("Calling…"));
        let header = adw::HeaderBar::builder()
            .show_start_title_buttons(false)
            .show_end_title_buttons(false)
            .title_widget(&title)
            .build();
        header.pack_start(&hide);

        // Until someone else is there.
        let avatar = adw::Avatar::new(112, Some(&name), true);
        let status = gtk::Label::builder()
            .wrap(true)
            .justify(gtk::Justification::Center)
            .css_classes(["title-4"])
            .build();
        let alone = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(18)
            .valign(gtk::Align::Center)
            .margin_start(24)
            .margin_end(24)
            .build();
        alone.append(&avatar);
        alone.append(&status);
        let grid = gtk::Box::builder().hexpand(true).vexpand(true).build();
        let even: Even = glib::Object::new();
        grid.set_layout_manager(Some(even.clone()));
        let stack = gtk::Stack::builder().hexpand(true).vexpand(true).build();
        stack.add_named(&alone, Some("alone"));
        stack.add_named(&grid, Some("grid"));
        let own = gtk::Picture::builder()
            .can_shrink(true)
            .alternative_text(gettext("What your camera sees"))
            .build();
        // By itself, it would be as large as the picture is.
        let corner = gtk::Overlay::builder()
            .child(&gtk::Box::builder().build())
            .halign(gtk::Align::End)
            .valign(gtk::Align::End)
            .can_target(false)
            .overflow(gtk::Overflow::Hidden)
            .css_classes(["call-own"])
            .visible(false)
            .build();
        corner.add_overlay(&own);
        let shown = gtk::Overlay::builder()
            .child(&stack)
            .margin_top(GAP / 2)
            .margin_start(GAP)
            .margin_end(GAP)
            .build();
        shown.add_overlay(&corner);

        let mute = gtk::ToggleButton::builder()
            .icon_name("microphone-sensitivity-high-symbolic")
            .tooltip_text(gettext("Mute"))
            .build();
        let plain = |icon: &str, tip: String| {
            gtk::Button::builder()
                .icon_name(icon)
                .tooltip_text(tip)
                .css_classes(["call-button"])
                .hexpand(true)
                .build()
        };
        let camera = plain("camera-video-symbolic", gettext("Turn Camera Off"));
        let arrow = |tip: String| {
            gtk::MenuButton::builder()
                .icon_name("pan-up-symbolic")
                .tooltip_text(tip)
                .direction(gtk::ArrowType::Up)
                .css_classes(["call-arrow"])
                .visible(false)
                .build()
        };
        let (microphone, lenses) = (
            arrow(gettext("Choose Microphone")),
            arrow(gettext("Choose Camera")),
        );
        // A button and its arrow, as one.
        let both = |button: &gtk::Widget, arrow: &gtk::MenuButton| {
            let both = gtk::Box::builder()
                .hexpand(true)
                .overflow(gtk::Overflow::Hidden)
                .css_classes(["call-both"])
                .build();
            button.add_css_class("call-button");
            button.set_hexpand(true);
            both.append(button);
            both.append(arrow);
            both
        };
        let share = plain("screen-shared-symbolic", gettext("Share Screen"));
        share.set_visible(false);
        let hangup = plain("call-stop-symbolic", gettext("Hang Up"));
        hangup.add_css_class("destructive-action");
        let buttons = gtk::Box::builder()
            .spacing(8)
            .margin_top(4)
            .margin_bottom(18)
            .margin_start(12)
            .margin_end(12)
            .build();
        buttons.append(&both(mute.upcast_ref(), &microphone));
        buttons.append(&both(camera.upcast_ref(), &lenses));
        buttons.append(&share);
        buttons.append(&hangup);
        let buttons = adw::Clamp::builder()
            .maximum_size(440)
            .tightening_threshold(440)
            .child(&buttons)
            .build();

        let stop_sharing = gtk::Button::builder()
            .label(gettext("_Stop"))
            .use_underline(true)
            .valign(gtk::Align::Center)
            .build();
        let line = gtk::Box::builder()
            .spacing(12)
            .css_classes(["call-sharing"])
            .build();
        line.append(
            &gtk::Label::builder()
                .label(gettext("You’re sharing your screen"))
                .hexpand(true)
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .css_classes(["heading"])
                .build(),
        );
        line.append(&stop_sharing);
        let sharing_line = gtk::Revealer::builder().child(&line).build();
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        content.append(&sharing_line);
        content.append(&shown);
        let view = adw::ToolbarView::builder().content(&content).build();
        view.add_top_bar(&header);
        view.add_bottom_bar(&buttons);
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&view));
        // Closing it doesn't hang up: the call bars lead back.
        let dialog = adw::Dialog::builder()
            .title(&name)
            .content_width(800)
            .content_height(2000)
            .css_classes(["call-view"])
            .child(&toasts)
            .build();

        let which = |name: &str| {
            let kind = Some(glib::VariantTy::INT32);
            gtk::gio::SimpleAction::new_stateful(name, kind, &(-1).to_variant())
        };
        let this = Rc::new(Self {
            window: Rc::downgrade(window),
            dialog: dialog.clone(),
            toasts,
            target,
            name,
            title,
            stack,
            status,
            grid,
            even: even.clone(),
            focused: RefCell::default(),
            own,
            corner,
            mute: mute.clone(),
            microphone,
            which_microphone: which("microphone"),
            camera: camera.clone(),
            lenses,
            which_camera: which("camera"),
            share: share.clone(),
            sharing_line,
            sharing: RefCell::default(),
            microphones: RefCell::default(),
            chosen_microphone: RefCell::default(),
            video: Cell::new(video),
            camera_on: Cell::new(camera_on),
            local: RefCell::default(),
            peers: RefCell::default(),
            state: RefCell::new(state),
            end_reason: RefCell::default(),
            started: Cell::new(None),
            ended: Cell::new(false),
            cameras: RefCell::default(),
            chosen: Cell::new(None),
            portal: RefCell::default(),
            busy: Cell::new(false),
            awake: Cell::new(None),
        });
        let weak = Rc::downgrade(&this);
        even.imp().resized.replace(Some(Rc::new(move || {
            if let Some(this) = weak.upgrade() {
                this.resize();
            }
        })));
        this.show_camera_button();

        let weak = Rc::downgrade(&this);
        hide.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.dialog.close();
            }
        });
        let weak = Rc::downgrade(&this);
        hangup.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.hang_up();
            }
        });
        let weak = Rc::downgrade(&this);
        mute.connect_toggled(move |b| {
            let (icon, tip) = if b.is_active() {
                ("microphone-disabled-symbolic", gettext("Unmute"))
            } else {
                ("microphone-sensitivity-high-symbolic", gettext("Mute"))
            };
            b.set_icon_name(icon);
            b.set_tooltip_text(Some(&tip));
            if let Some(this) = weak.upgrade()
                && let Some(local) = this.local.borrow().as_ref()
            {
                local.set_muted(b.is_active());
                this.tell_microphone(b.is_active());
            }
        });
        let weak = Rc::downgrade(&this);
        camera.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.toggle_camera();
            }
        });
        let weak = Rc::downgrade(&this);
        this.which_camera.connect_activate(move |action, which| {
            let which = which.and_then(|w| w.get::<i32>()).unwrap_or(-1);
            if let Some(this) = weak.upgrade()
                && action.state().and_then(|s| s.get::<i32>()) != Some(which)
                && let Ok(which) = usize::try_from(which)
            {
                this.pick_camera(which);
            }
        });
        let weak = Rc::downgrade(&this);
        this.which_microphone
            .connect_activate(move |action, which| {
                let which = which.and_then(|w| w.get::<i32>()).unwrap_or(-1);
                if let Some(this) = weak.upgrade()
                    && action.state().and_then(|s| s.get::<i32>()) != Some(which)
                {
                    let which = usize::try_from(which).ok();
                    let source = which.and_then(|w| this.microphone_list().get(w).cloned());
                    this.listen_to(source);
                }
            });
        let actions = gtk::gio::SimpleActionGroup::new();
        actions.add_action(&this.which_camera);
        actions.add_action(&this.which_microphone);
        dialog.insert_action_group("call", Some(&actions));
        let weak = Rc::downgrade(&this);
        share.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.toggle_share();
            }
        });
        let weak = Rc::downgrade(&this);
        stop_sharing.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.stop_sharing();
            }
        });
        // Offered only where the desktop can share.
        let weak = Rc::downgrade(&this);
        glib::spawn_future_local(async move {
            if share::available().await
                && let Some(this) = weak.upgrade()
            {
                this.share.set_visible(true);
            }
        });
        let weak = Rc::downgrade(&this);
        dialog.connect_closed(move |_| {
            if let Some(this) = weak.upgrade()
                && let Some(w) = this.window.upgrade()
            {
                w.show_call_bars();
            }
        });
        this.watch_microphones();

        // The time since it connected, in the title and in the bars.
        let weak = Rc::downgrade(&this);
        glib::timeout_add_seconds_local(1, move || {
            let Some(this) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if this.ended.get() {
                return glib::ControlFlow::Break;
            }
            this.say();
            if !this.is_open()
                && let Some(w) = this.window.upgrade()
            {
                w.show_call_bars();
            }
            glib::ControlFlow::Continue
        });
        this.say();
        this.present(window);
        this
    }

    pub fn present(&self, window: &Window) {
        self.dialog.present(Some(&window.window));
    }

    /// Whether the view shows (else the call goes on behind the bars).
    pub fn is_open(&self) -> bool {
        self.dialog.parent().is_some()
    }

    pub fn is_over(&self) -> bool {
        self.ended.get()
    }

    fn is_group(&self) -> bool {
        matches!(self.target, Target::Group(_))
    }

    fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::new(text));
    }

    /// How the call stands, in a few words.
    pub fn standing(&self) -> String {
        if self.ended.get() {
            return match self.end_reason.borrow().as_str() {
                "" | "hung up" => gettext("Call ended"),
                "declined" => gettext("Declined"),
                "missed" => gettext("Missed call"),
                "answered elsewhere" => gettext("Answered on another device"),
                "full" => gettext("The call is full"),
                other => fill(&gettext("Call ended: {reason}"), &[("reason", other)]),
            };
        }
        if let Some(start) = self.started.get() {
            let s = start.elapsed().as_secs();
            return format!("{}:{:02}", s / 60, s % 60);
        }
        match self.state.borrow().as_str() {
            "calling" if self.is_group() => gettext("Waiting for others…"),
            "calling" => gettext("Calling…"),
            "joining" => gettext("Joining…"),
            _ => gettext("Connecting…"),
        }
    }

    /// Shows how it stands.
    fn say(&self) {
        let standing = self.standing();
        self.title.set_subtitle(&standing);
        let alone = self.started.get().is_some() && self.peers.borrow().is_empty();
        self.status.set_label(&if alone && !self.ended.get() {
            gettext("Nobody else is here")
        } else {
            standing
        });
    }

    pub fn hang_up(&self) {
        match &self.target {
            Target::One(proxy) => {
                let proxy = proxy.clone();
                glib::spawn_future_local(async move {
                    let _ = run(async move { proxy.hangup().await }).await;
                });
            }
            Target::Group(proxy) => {
                let proxy = proxy.clone();
                glib::spawn_future_local(async move {
                    let _ = run(async move { proxy.hangup().await }).await;
                });
            }
        }
    }

    /// Follows a call with one person: how it stands.
    fn follow_one(self: &Rc<Self>) {
        let Target::One(proxy) = &self.target else {
            return;
        };
        let states = {
            let proxy = proxy.clone();
            client::forward(move || async move {
                let s = proxy.receive_state_changed().await;
                Some(s.filter_map(|c| async move { c.get().await.ok() }))
            })
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(state) = states.recv().await {
                let Some(this) = weak.upgrade() else { break };
                let reason = if state == "ended" {
                    let Target::One(proxy) = &this.target else {
                        break;
                    };
                    let proxy = proxy.clone();
                    run(async move { proxy.end_reason().await.unwrap_or_default() }).await
                } else {
                    String::new()
                };
                this.state_changed(&state, reason);
            }
        });
    }

    /// Follows a group call: how it stands, and who's in it.
    fn follow_group(self: &Rc<Self>) {
        let Target::Group(proxy) = &self.target else {
            return;
        };
        let signals = {
            let proxy = proxy.clone();
            client::forward(move || async move {
                let states = proxy.receive_state_changed().await;
                let calls = proxy.receive_calls_changed().await;
                // Who's in it already, as the first news.
                let first = proxy.calls().await.unwrap_or_default();
                Some(futures_util::stream::select(
                    futures_util::stream::once(async move { GroupSignal::Calls(first) }).chain(
                        calls.filter_map(
                            |c| async move { c.get().await.ok().map(GroupSignal::Calls) },
                        ),
                    ),
                    states
                        .filter_map(|c| async move { c.get().await.ok().map(GroupSignal::State) }),
                ))
            })
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(signal) = signals.recv().await {
                let Some(this) = weak.upgrade() else { break };
                match signal {
                    GroupSignal::State(state) => {
                        let reason = if state == "ended" {
                            let Target::Group(proxy) = &this.target else {
                                break;
                            };
                            let proxy = proxy.clone();
                            run(async move { proxy.end_reason().await.unwrap_or_default() }).await
                        } else {
                            String::new()
                        };
                        this.state_changed(&state, reason);
                    }
                    GroupSignal::Calls(paths) => this.calls_changed(paths).await,
                }
            }
        });
    }

    /// Who's in the group call changed: a connection to each newcomer,
    /// and the leavers' tiles go.
    async fn calls_changed(self: &Rc<Self>, paths: Vec<OwnedObjectPath>) {
        if self.ended.get() {
            return;
        }
        let gone: Vec<Rc<Peer>> = self
            .peers
            .borrow()
            .iter()
            .filter(|p| !paths.iter().any(|q| q.as_str() == p.path))
            .cloned()
            .collect();
        for peer in gone {
            self.remove_peer(&peer.path);
        }
        let Ok(bus) = client::bus().await else { return };
        for path in paths {
            if self.peers.borrow().iter().any(|p| p.path == path.as_str()) {
                continue;
            }
            let b = bus.clone();
            let p = path.clone();
            let loaded = run(async move {
                let proxy = CallProxy::builder(&b).path(p)?.build().await?;
                let name = proxy.peer_name().await.or(proxy.peer().await)?;
                let incoming = proxy.direction().await? == "incoming";
                Ok::<_, zbus::Error>((proxy, name, incoming))
            })
            .await;
            let Ok((proxy, name, incoming)) = loaded else {
                continue;
            };
            // Loaded meanwhile.
            if self.ended.get() || self.peers.borrow().iter().any(|p| p.path == path.as_str()) {
                continue;
            }
            let role = if incoming {
                Role::Answerer
            } else {
                Role::Offerer
            };
            self.add_peer(path.to_string(), proxy.clone(), name, role);
            if incoming {
                // Asks for their offer, now that the media's ready.
                glib::spawn_future_local(async move {
                    let _ = run(async move { proxy.accept().await }).await;
                });
            }
        }
    }

    fn state_changed(self: &Rc<Self>, state: &str, reason: String) {
        self.state.replace(state.to_owned());
        if state != "ended" {
            self.say();
            return;
        }
        if self.ended.replace(true) {
            return;
        }
        self.end_reason.replace(reason);
        for peer in self.peers.borrow_mut().drain(..) {
            peer.media.hangup();
        }
        if let Some(local) = self.local.borrow_mut().take() {
            local.stop();
        }
        if let Some(share) = self.sharing.borrow_mut().take() {
            glib::spawn_future_local(share.stop());
        }
        self.microphones.take();
        self.say();
        self.show_videos();
        if let Some(w) = self.window.upgrade() {
            w.call_ended(self);
        }
        let dialog = self.dialog.clone();
        glib::timeout_add_seconds_local_once(2, move || {
            dialog.close();
        });
    }

    /// Our media: the microphone, and the camera once there's video.
    fn start_local(self: &Rc<Self>) {
        let (tx, rx) = async_channel::unbounded::<Event>();
        // Black until a camera starts, which is then put in its place: the
        // call needn't wait for it, nor fail without one.
        let wanted = Media {
            audio_source: capture::audio_source(),
            video: self.video.get() && (!self.is_group() || self.camera_on.get()),
            video_source: NO_CAMERA.into(),
            ..Media::default()
        };
        let local = match Local::new(wanted, move |e| {
            let _ = tx.send_blocking(e);
        }) {
            Ok(l) => l,
            Err(e) => {
                self.status.set_label(&fill(
                    &gettext("Calls don’t work here: {error}"),
                    &[("error", &format!("{e:#}"))],
                ));
                self.hang_up();
                return;
            }
        };
        if let Some(chosen) = self.chosen_microphone.borrow().as_deref() {
            let _ = local.set_microphone(Some(chosen));
        }
        // A group call's own video shows while waiting for others.
        if self.is_group()
            && self.camera_on.get()
            && let Err(e) = local.start_video()
        {
            glib::g_warning!("piopio", "couldn't start our video: {e:#}");
        }
        *self.local.borrow_mut() = Some(local);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(event) = rx.recv().await {
                let Some(this) = weak.upgrade() else { break };
                match event {
                    Event::LocalVideo(sink) => {
                        this.own.set_paintable(Some(&paintable(&sink)));
                        this.has_video();
                        // Upright as the phone turns, as in the camera
                        // dialog.
                        if let Some(rotate) = this.local.borrow().as_ref().and_then(|m| m.rotator())
                        {
                            capture::keep_upright(&rotate);
                        }
                        if this.sharing.borrow().is_some() {
                            this.show_share();
                        } else if this.camera_on.get() {
                            this.start_camera();
                        } else {
                            this.tell_camera(false);
                        }
                    }
                    Event::MicrophoneLost => {
                        this.chosen_microphone.take();
                        this.toast(&gettext(
                            "That microphone stopped working; using the usual one",
                        ));
                        this.show_microphones();
                    }
                    Event::Error(e) => {
                        glib::g_message!("piopio", "call media: {e}");
                        if !this.is_group() {
                            this.toast(&e);
                        }
                    }
                    _ => {}
                }
            }
        });
    }

    /// A connection to someone in the call, wired to the daemon, with a
    /// tile.
    fn add_peer(
        self: &Rc<Self>,
        path: String,
        proxy: CallProxy<'static>,
        name: String,
        role: Role,
    ) {
        let Some(local) = self.local.borrow().clone() else {
            return;
        };
        let (tx, rx) = async_channel::unbounded::<Event>();
        let media = match piopio_call::Call::join(&local, role, None, &[], move |e| {
            let _ = tx.send_blocking(e);
        }) {
            Ok(m) => m,
            Err(e) => {
                glib::g_warning!("piopio", "a call's connection: {e:#}");
                if !self.is_group() {
                    self.hang_up();
                }
                return;
            }
        };
        let tile = Tile::new(&name);
        self.grid.append(&tile.widget);
        let peer = Rc::new(Peer {
            path,
            proxy: proxy.clone(),
            media,
            tile,
            videos: RefCell::default(),
            muted: RefCell::default(),
            all_muted: Cell::new(false),
            connected: Cell::new(false),
            talked: Cell::new(None),
        });
        // A tap gives them the focus, or takes it back.
        let click = gtk::GestureClick::new();
        let weak = Rc::downgrade(self);
        let path = peer.path.clone();
        click.connect_released(move |_, _, _, _| {
            if let Some(this) = weak.upgrade() {
                this.focus(&path);
            }
        });
        peer.tile.widget.add_controller(click);
        self.peers.borrow_mut().push(peer.clone());
        // Our microphone muted, for those who come later.
        if self.mute.is_active() {
            let proxy = proxy.clone();
            glib::spawn_future_local(async move {
                let _ = run(async move { proxy.set_audio_muted(true).await }).await;
            });
        }
        // Whether our camera's on, for those who come later.
        if self.is_group() && local.has_video() {
            let on = self.sharing.borrow().is_some()
                || (self.camera_on.get() && self.chosen.get().is_some());
            glib::spawn_future_local(async move {
                let _ = run(async move { proxy.set_video_muted(!on).await }).await;
            });
        }
        self.follow_peer(&peer);
        let weak = Rc::downgrade(self);
        let weak_peer = Rc::downgrade(&peer);
        glib::spawn_future_local(async move {
            while let Ok(event) = rx.recv().await {
                let (Some(this), Some(peer)) = (weak.upgrade(), weak_peer.upgrade()) else {
                    break;
                };
                let proxy = peer.proxy.clone();
                match event {
                    Event::LocalDescription { kind, sdp } => {
                        let _ = run(async move { proxy.set_local_description(&kind, &sdp).await })
                            .await;
                    }
                    Event::LocalCandidate { mline, candidate } => {
                        let _ =
                            run(async move { proxy.add_local_candidate(mline, &candidate).await })
                                .await;
                    }
                    Event::Connection(s) if s == "connected" || s == "completed" => {
                        if this.started.get().is_none() {
                            this.started.set(Some(std::time::Instant::now()));
                        }
                        peer.connected.set(true);
                        // Our video, to someone whose offer had none.
                        if this.is_group()
                            && this.local.borrow().as_ref().is_some_and(|l| l.has_video())
                            && !peer.media.sends_video()
                            && let Err(e) = peer.media.add_video()
                        {
                            glib::g_warning!("piopio", "couldn't add video: {e:#}");
                        }
                        this.show_videos();
                        this.say();
                    }
                    Event::Connection(s) if s == "failed" => {
                        if this.is_group() {
                            glib::g_message!("piopio", "a group call connection failed");
                            let _ = run(async move { proxy.hangup().await }).await;
                        } else {
                            this.toast(&gettext("The connection failed"));
                            this.hang_up();
                        }
                    }
                    Event::Loudness(db) => {
                        let now = std::time::Instant::now();
                        if db > TALKING_DB && !peer.tile.muted.is_visible() {
                            peer.talked.set(Some(now));
                        }
                        let talking = peer
                            .talked
                            .get()
                            .is_some_and(|t| now.duration_since(t) < TALKING_HOLD);
                        match talking {
                            true => peer.tile.widget.add_css_class("speaking"),
                            false => peer.tile.widget.remove_css_class("speaking"),
                        }
                    }
                    Event::RemoteVideo { sink, mid } => {
                        let picture = gtk::Picture::builder()
                            .can_shrink(true)
                            .paintable(&paintable(&sink))
                            .build();
                        peer.videos.borrow_mut().push((mid, picture));
                        this.has_video();
                    }
                    Event::Error(e) => {
                        glib::g_message!("piopio", "call connection: {e}");
                        if !this.is_group() {
                            this.toast(&e);
                        }
                    }
                    _ => {}
                }
            }
        });
        self.show_videos();
    }

    /// Follows the daemon for one connection: its state, the other side's
    /// SDP, candidates and which of their videos are paused.
    fn follow_peer(self: &Rc<Self>, peer: &Rc<Peer>) {
        let signals = {
            let proxy = peer.proxy.clone();
            client::forward(move || async move {
                let state = proxy.receive_state_changed().await;
                let all = proxy.receive_peer_video_muted_changed().await;
                let muted = proxy.receive_peer_muted_videos_changed().await;
                let sound = proxy.receive_peer_audio_muted_changed().await;
                let descriptions = proxy.receive_remote_description().await.ok()?;
                let candidates = proxy.receive_remote_candidate().await.ok()?;
                Some(futures_util::stream::select_all([
                    state
                        .filter_map(|c| async move { c.get().await.ok().map(Signal::State) })
                        .boxed(),
                    all.filter_map(|c| async move { c.get().await.ok().map(Signal::AllMuted) })
                        .boxed(),
                    muted
                        .filter_map(|c| async move { c.get().await.ok().map(Signal::Muted) })
                        .boxed(),
                    sound
                        .filter_map(|c| async move { c.get().await.ok().map(Signal::AudioMuted) })
                        .boxed(),
                    descriptions
                        .filter_map(|d| async move {
                            let a = d.args().ok()?;
                            Some(Signal::Description(
                                a.kind().to_string(),
                                a.description().to_string(),
                            ))
                        })
                        .boxed(),
                    candidates
                        .filter_map(|c| async move {
                            let a = c.args().ok()?;
                            Some(Signal::Candidate(*a.mline(), a.candidate().to_string()))
                        })
                        .boxed(),
                ]))
            })
        };
        let weak = Rc::downgrade(self);
        let weak_peer = Rc::downgrade(peer);
        glib::spawn_future_local(async move {
            while let Ok(signal) = signals.recv().await {
                let (Some(this), Some(peer)) = (weak.upgrade(), weak_peer.upgrade()) else {
                    break;
                };
                match signal {
                    // A group call's connection ending: they left. (A call
                    // with one person follows the call's own state.)
                    Signal::State(s) if s == "ended" && this.is_group() => {
                        this.remove_peer(&peer.path);
                        break;
                    }
                    Signal::State(_) => {}
                    Signal::AllMuted(all) => {
                        peer.all_muted.set(all);
                        this.show_videos();
                    }
                    Signal::Muted(muted) => {
                        peer.muted.replace(muted);
                        this.show_videos();
                    }
                    Signal::AudioMuted(muted) => {
                        peer.tile.muted.set_visible(muted);
                        if muted {
                            peer.talked.set(None);
                            peer.tile.widget.remove_css_class("speaking");
                        }
                    }
                    Signal::Description(kind, sdp) => {
                        if let Err(e) = peer.media.set_remote_description(&kind, &sdp) {
                            this.toast(&format!("{e:#}"));
                        }
                    }
                    Signal::Candidate(mline, c) => {
                        peer.media.add_remote_candidate(mline, &c);
                    }
                }
            }
        });
    }

    /// Someone left the group call.
    fn remove_peer(&self, path: &str) {
        let peer = {
            let mut peers = self.peers.borrow_mut();
            let Some(i) = peers.iter().position(|p| p.path == path) else {
                return;
            };
            peers.remove(i)
        };
        peer.media.hangup();
        peer.tile.screen.set_child(gtk::Widget::NONE);
        self.grid.remove(&peer.tile.widget);
        if self.focused.borrow().as_deref() == Some(path) {
            self.focused.take();
        }
        self.show_videos();
        self.say();
    }

    /// Gives someone the most room, or takes it back from them (equal
    /// tiles again). With only one person there, there's nothing to give.
    fn focus(&self, path: &str) {
        if self.peers.borrow().len() < 2 {
            return;
        }
        let mut focused = self.focused.borrow_mut();
        if focused.as_deref() == Some(path) {
            *focused = None;
        } else {
            *focused = Some(path.to_owned());
        }
        drop(focused);
        self.show_videos();
    }

    /// The call has video now (from the start, or added during it).
    fn has_video(&self) {
        self.video.set(true);
        self.show_videos();
    }

    /// The tiles as they should be: each person's video, else their
    /// avatar; the one in focus first; ours in its corner, or in the
    /// strip, while our camera's on.
    fn show_videos(&self) {
        let peers = self.peers.borrow();
        let focused = self.focused.borrow().clone();
        let count = peers.len();
        let mut before: Option<gtk::Widget> = None;
        // The one in focus first: the layout gives the first the room.
        let mut order: Vec<&Rc<Peer>> = peers.iter().collect();
        order.sort_by_key(|p| Some(&p.path) != focused.as_ref());
        for peer in order {
            let tile = &peer.tile;
            let picture = peer.shown();
            if let Some(picture) = &picture {
                // Alone or in focus, all of it is worth seeing.
                let whole = count == 1 || Some(&peer.path) == focused.as_ref();
                picture.set_content_fit(if whole {
                    gtk::ContentFit::Contain
                } else {
                    gtk::ContentFit::Cover
                });
            }
            tile.avatar.set_visible(picture.is_none());
            if tile.screen.child().as_ref() != picture.as_ref().map(|p| p.upcast_ref()) {
                tile.screen.set_child(picture.as_ref());
            }
            match Some(&peer.path) == focused.as_ref() {
                true => tile.widget.add_css_class("focused"),
                false => tile.widget.remove_css_class("focused"),
            }
            let widget = tile.widget.clone().upcast::<gtk::Widget>();
            self.grid.reorder_child_after(&widget, before.as_ref());
            before = Some(widget);
        }
        drop(peers);
        let shown = self.peers.borrow().iter().any(|p| p.connected.get());
        self.stack
            .set_visible_child_name(if shown { "grid" } else { "alone" });
        // Ours.
        let shared = self.sharing.borrow().is_some();
        let ours =
            !self.ended.get() && (shared || (self.camera_on.get() && self.chosen.get().is_some()));
        let even = self.even.imp();
        even.focused.set(focused.is_some());
        if self.corner.is_visible() != ours || even.own.get() != ours {
            self.corner.set_visible(ours);
            even.own.set(ours);
        }
        self.sharing_line.set_reveal_child(shared);
        self.even.layout_changed();
        self.resize();
        self.show_camera_button();
        self.stay_awake();
    }

    /// Fits the avatars, and our own picture, to the room there is.
    fn resize(&self) {
        let even = self.even.imp();
        let (width, height) = even.room.get();
        let focused = even.focused.get();
        let count = self.peers.borrow().len();
        let places = places(
            focused,
            count.saturating_sub(usize::from(focused)),
            even.own.get(),
            width,
            height,
        );
        let (w, h) = match places.last() {
            Some((.., w, h)) if width > 0 => (*w, *h),
            _ => (0, 0),
        };
        if w > 0 {
            // The one in focus has its own size; the others, the strip's.
            let first = places.first().map(|(.., w, h)| avatar_size(*w, *h));
            let focus = self.focused.borrow().clone();
            for peer in self.peers.borrow().iter() {
                match (&focus, first) {
                    (Some(f), Some(size)) if *f == peer.path => peer.tile.avatar.set_size(size),
                    _ => peer.tile.avatar.set_size(avatar_size(w, h)),
                }
            }
        }
        // Its place in the strip, or a size of its own over the others.
        if focused {
            self.corner.add_css_class("in-strip");
            self.own.set_content_fit(gtk::ContentFit::Cover);
            self.corner.set_size_request(w, h);
        } else {
            self.corner.remove_css_class("in-strip");
            self.own.set_content_fit(gtk::ContentFit::Contain);
            let (pw, ph) = self
                .own
                .paintable()
                .map(|p| (p.intrinsic_width(), p.intrinsic_height()))
                .filter(|(w, h)| *w > 0 && *h > 0)
                .unwrap_or((4, 3));
            let longest = 128;
            let (cw, ch) = if pw > ph {
                (longest, longest * ph / pw)
            } else {
                (longest * pw / ph, longest)
            };
            self.corner.set_size_request(cw, ch);
        }
    }

    /// The buttons as they should be.
    fn show_camera_button(&self) {
        let on = self.camera_on.get();
        self.camera.set_icon_name(if on {
            "camera-video-symbolic"
        } else {
            "camera-disabled-symbolic"
        });
        self.camera.set_tooltip_text(Some(&if on {
            gettext("Turn Camera Off")
        } else {
            gettext("Turn Camera On")
        }));
        let shared = self.sharing.borrow().is_some();
        let free = !self.busy.get() && !self.ended.get();
        // The screen stands in for the camera until sharing stops.
        self.camera.set_sensitive(free && !shared);
        self.lenses.set_sensitive(free && !shared);
        match shared {
            true => self.share.add_css_class("lit"),
            false => self.share.remove_css_class("lit"),
        }
        self.share.set_tooltip_text(Some(&if shared {
            gettext("Stop Sharing")
        } else {
            gettext("Share Screen")
        }));
        self.share.set_sensitive(free);
        self.mute.set_sensitive(!self.ended.get());
        // Those reached the same way as the one in use.
        match self.chosen.get() {
            Some(chosen) => {
                let cameras = self.cameras.borrow();
                let way = cameras.get(chosen.way).map_or(&[][..], Vec::as_slice);
                let names = capture::camera_names(way);
                choose(
                    &self.lenses,
                    &self.which_camera,
                    &names,
                    (on && !shared).then_some(chosen.camera),
                );
            }
            None => self.lenses.set_visible(false),
        }
    }

    /// Tells the others whether our microphone is muted.
    fn tell_microphone(&self, muted: bool) {
        for peer in self.peers.borrow().iter() {
            let proxy = peer.proxy.clone();
            glib::spawn_future_local(async move {
                let _ = run(async move { proxy.set_audio_muted(muted).await }).await;
            });
        }
    }

    /// Keeps the computer or phone from sleeping during the call, and its
    /// screen on while there's video to see.
    fn stay_awake(&self) {
        let Some(app) = self.window.upgrade().and_then(|w| w.window.application()) else {
            return;
        };
        let seen = self.own.is_visible()
            || self.corner.is_visible()
            || self
                .peers
                .borrow()
                .iter()
                .any(|p| p.tile.screen.child().is_some());
        let mut kept = gtk::ApplicationInhibitFlags::SUSPEND;
        if seen {
            kept |= gtk::ApplicationInhibitFlags::IDLE;
        }
        // Only when that changes.
        let wanted = if self.ended.get() { None } else { Some(kept) };
        if self.awake.get().map(|(_, k)| k) == wanted {
            return;
        }
        let cookie = wanted.map(|kept| {
            let window = self.window.upgrade().map(|w| w.window.clone());
            (
                app.inhibit(window.as_ref(), kept, Some(&gettext("In a call"))),
                kept,
            )
        });
        if let Some((before, _)) = self.awake.replace(cookie) {
            app.uninhibit(before);
        }
    }

    /// Tells the others whether our camera is on.
    fn tell_camera(&self, on: bool) {
        for peer in self.peers.borrow().iter() {
            let proxy = peer.proxy.clone();
            glib::spawn_future_local(async move {
                let _ = run(async move { proxy.set_video_muted(!on).await }).await;
            });
        }
    }

    /// Adds our video to a call that had none: to each connection.
    fn add_video(&self) -> anyhow::Result<()> {
        let local = self
            .local
            .borrow()
            .clone()
            .ok_or_else(|| anyhow::anyhow!("no media"))?;
        if self.peers.borrow().is_empty() {
            return local.start_video();
        }
        for peer in self.peers.borrow().iter() {
            peer.media.add_video()?;
        }
        Ok(())
    }

    fn microphone_list(&self) -> Vec<Microphone> {
        let known = self.microphones.borrow();
        known.as_ref().map(Microphones::all).unwrap_or_default()
    }

    /// Microphones can come and go during a call.
    fn watch_microphones(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let (tx, changed) = async_channel::bounded(1);
            let known = Microphones::new(move || {
                let _ = tx.try_send(());
            })
            .await;
            if let Some(this) = weak.upgrade().filter(|t| !t.ended.get()) {
                this.microphones.replace(Some(known));
                this.show_microphones();
            }
            while changed.recv().await.is_ok() {
                // Several often change together.
                glib::timeout_future(std::time::Duration::from_millis(200)).await;
                let Some(this) = weak.upgrade().filter(|t| !t.ended.get()) else {
                    break;
                };
                this.show_microphones();
            }
        });
    }

    fn show_microphones(&self) {
        let all = self.microphone_list();
        let chosen = self.chosen_microphone.borrow().clone();
        let now = match &chosen {
            Some(chosen) => all.iter().position(|m| m.source == *chosen),
            None => all.iter().position(|m| m.usual),
        };
        let names: Vec<_> = all.iter().map(|m| m.name.clone()).collect();
        choose(&self.microphone, &self.which_microphone, &names, now);
        // It was unplugged.
        if chosen.is_some() && now.is_none() {
            self.chosen_microphone.take();
            if let Some(local) = self.local.borrow().clone() {
                glib::spawn_future_local(async move {
                    let _ = gtk::gio::spawn_blocking(move || local.set_microphone(None)).await;
                });
            }
        }
    }

    /// Listens to this microphone until the call is over, or to the usual
    /// one.
    fn listen_to(self: &Rc<Self>, which: Option<Microphone>) {
        let source = which.filter(|m| !m.usual).map(|m| m.source);
        glib::g_message!("piopio", "call microphone: {source:?}");
        self.chosen_microphone.replace(source.clone());
        let Some(local) = self.local.borrow().clone() else {
            self.show_microphones();
            return;
        };
        self.microphone.set_sensitive(false);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let changed =
                gtk::gio::spawn_blocking(move || local.set_microphone(source.as_deref())).await;
            let Some(this) = weak.upgrade() else { return };
            if let Ok(Err(e)) = changed {
                glib::g_warning!("piopio", "couldn't change the microphone: {e:#}");
                this.chosen_microphone.take();
                this.toast(&gettext("Couldn’t use that microphone"));
            }
            this.microphone.set_sensitive(true);
            this.show_microphones();
        });
    }

    /// Changes to one of the cameras reached the same way as the one in
    /// use (back to that one if it doesn't start); with the camera off,
    /// turns it on with that one.
    fn pick_camera(self: &Rc<Self>, which: usize) {
        if self.busy.get() || self.sharing.borrow().is_some() {
            return;
        }
        let (Some(media), Some(from)) = (self.local.borrow().clone(), self.chosen.get()) else {
            return;
        };
        let was_on = self.camera_on.get();
        self.camera_on.set(true);
        let ways = self.cameras.borrow().clone();
        let portal = self.portal.borrow().clone();
        self.busy.set(true);
        self.show_camera_button();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let chosen = gtk::gio::spawn_blocking(move || {
                let mut order = vec![Chosen {
                    way: from.way,
                    camera: which,
                }];
                order.push(from);
                // A phone can't run two cameras at once: the one in use
                // stops first. From black, there's nothing to let go of.
                try_cameras(&media, &ways, &order, (*portal).as_ref(), was_on)
            })
            .await
            .ok()
            .flatten();
            let Some(this) = weak.upgrade() else { return };
            this.busy.set(false);
            this.camera_started(chosen);
        });
    }

    /// Turns our camera off (the camera stops; they see black), or on
    /// (the one in use before, else the first that starts). In a call
    /// without video, adds it.
    fn toggle_camera(self: &Rc<Self>) {
        if self.busy.get() {
            return;
        }
        let Some(media) = self.local.borrow().clone() else {
            self.show_camera_button();
            return;
        };
        if self.camera_on.get() {
            self.camera_on.set(false);
            self.to_black(media);
            return;
        }
        self.camera_on.set(true);
        if !media.has_video() {
            // Added to the call; the camera starts once its video is there.
            if let Err(e) = self.add_video() {
                glib::g_warning!("piopio", "couldn't add video: {e:#}");
                self.camera_on.set(false);
            }
            self.show_videos();
            return;
        }
        self.restart_camera(media);
    }

    /// Black in place of what we sent; they're told our camera's off.
    fn to_black(self: &Rc<Self>, media: Arc<Local>) {
        self.tell_camera(false);
        self.busy.set(true);
        self.show_videos();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let _ = gtk::gio::spawn_blocking(move || {
                media.switch_camera(NO_CAMERA, std::time::Duration::from_secs(5), true)
            })
            .await;
            if let Some(this) = weak.upgrade() {
                this.busy.set(false);
                this.show_videos();
            }
        });
    }

    /// The camera back on: the one in use before, else the first that
    /// starts.
    fn restart_camera(self: &Rc<Self>, media: Arc<Local>) {
        if self.cameras.borrow().is_empty() {
            self.start_camera();
            return;
        }
        let ways = self.cameras.borrow().clone();
        let portal = self.portal.borrow().clone();
        let from = self.chosen.get();
        self.busy.set(true);
        self.show_videos();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let chosen = gtk::gio::spawn_blocking(move || {
                // The one used before first.
                let mut order = capture::try_order(&ways, from, true);
                order.rotate_right(1);
                if from.is_none() {
                    order = capture::try_order(&ways, None, true);
                }
                // From black: nothing to let go of first.
                try_cameras(&media, &ways, &order, (*portal).as_ref(), false)
            })
            .await
            .ok()
            .flatten();
            let Some(this) = weak.upgrade() else { return };
            this.busy.set(false);
            this.camera_started(chosen);
        });
    }

    /// A camera started, or none did.
    fn camera_started(self: &Rc<Self>, chosen: Option<Chosen>) {
        if chosen.is_some() {
            self.chosen.set(chosen);
        } else {
            self.camera_on.set(false);
            // Black, rather than whatever was there (a shared screen).
            if let Some(media) = self.local.borrow().clone()
                && media.has_video()
            {
                self.to_black(media);
            }
            if let Some(w) = self.window.upgrade() {
                w.toast(&gettext("The camera couldn't be started"));
            }
        }
        self.tell_camera(chosen.is_some());
        self.show_videos();
    }

    /// Finds a camera that works and puts it in place of the black
    /// picture the call started with.
    fn start_camera(self: &Rc<Self>) {
        let Some(media) = self.local.borrow().clone() else {
            return;
        };
        self.busy.set(true);
        self.show_camera_button();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let has = |n: &str| {
                piopio_call::gst::init().is_ok()
                    && piopio_call::gst::ElementFactory::find(n).is_some()
            };
            // As for the camera dialog: the portal asks the user, and isn't
            // needed where the phone's own camera source is there.
            let portal = if std::env::var("PIOPIO_CAMERA_SOURCE").is_err()
                && !has("droidcamsrc")
                && has("pipewiresrc")
            {
                run(async { capture::portal_camera().await }).await
            } else {
                None
            };
            let portal = Arc::new(portal);
            let p = portal.clone();
            let found = gtk::gio::spawn_blocking(move || {
                let ways = capture::camera_ways((*p).as_ref());
                let order = capture::try_order(&ways, None, true);
                // The black picture keeps going until a camera takes over.
                let chosen = try_cameras(&media, &ways, &order, (*p).as_ref(), false);
                (ways, chosen)
            })
            .await;
            let (Some(this), Ok((ways, chosen))) = (weak.upgrade(), found) else {
                return;
            };
            *this.cameras.borrow_mut() = Arc::new(ways);
            *this.portal.borrow_mut() = portal;
            this.busy.set(false);
            // Turned off meanwhile: back to black.
            if !this.camera_on.get() {
                if let Some(media) = this.local.borrow().clone() {
                    glib::spawn_future_local(async move {
                        let _ = gtk::gio::spawn_blocking(move || {
                            media.switch_camera(NO_CAMERA, std::time::Duration::from_secs(5), true)
                        })
                        .await;
                    });
                }
                this.chosen.set(chosen);
                this.show_videos();
                return;
            }
            this.camera_started(chosen);
        });
    }

    /// Shares a screen or window (the desktop asks which), or stops.
    fn toggle_share(self: &Rc<Self>) {
        if self.busy.get() {
            self.show_camera_button();
            return;
        }
        if self.sharing.borrow().is_some() {
            self.stop_sharing();
            return;
        }
        self.busy.set(true);
        self.show_camera_button();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let asked = share::ask().await;
            let Some(this) = weak.upgrade() else {
                if let Asked::Shared(share) = asked {
                    share.stop().await;
                }
                return;
            };
            this.busy.set(false);
            let share = match asked {
                Asked::Shared(share) if !this.ended.get() => share,
                Asked::Shared(share) => {
                    share.stop().await;
                    return;
                }
                Asked::Cancelled => {
                    this.show_camera_button();
                    return;
                }
                Asked::Failed(e) => {
                    glib::g_message!("piopio", "screen sharing: {e}");
                    this.show_camera_button();
                    if let Some(w) = this.window.upgrade() {
                        w.toast(&gettext("The screen couldn't be shared"));
                    }
                    return;
                }
            };
            // Stopped from the desktop's side.
            let closed = share.closed();
            let weak = Rc::downgrade(&this);
            glib::spawn_future_local(async move {
                if closed.recv().await.is_ok()
                    && let Some(this) = weak.upgrade()
                    && this.sharing.borrow().is_some()
                {
                    this.stop_sharing();
                }
            });
            this.sharing.replace(Some(share));
            let Some(media) = this.local.borrow().clone() else {
                this.stop_sharing();
                return;
            };
            if media.has_video() {
                this.show_share();
            } else if let Err(e) = this.add_video() {
                // Shown once the video's added (as LocalVideo).
                glib::g_warning!("piopio", "couldn't add video: {e:#}");
                this.stop_sharing();
            } else {
                this.show_camera_button();
            }
        });
    }

    /// Puts what's shared in place of the camera.
    fn show_share(self: &Rc<Self>) {
        let (Some(media), Some(description)) = (
            self.local.borrow().clone(),
            self.sharing.borrow().as_ref().and_then(Share::describe),
        ) else {
            return;
        };
        self.busy.set(true);
        self.show_videos();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            // The camera goes once the screen's first frame is there.
            let shown = gtk::gio::spawn_blocking(move || {
                media.switch_camera(&description, std::time::Duration::from_secs(10), false)
            })
            .await;
            let Some(this) = weak.upgrade() else { return };
            this.busy.set(false);
            match shown {
                Ok(Ok(())) => {
                    glib::g_message!("piopio", "call shares the screen");
                    capture::hold_still(true);
                    this.tell_camera(true);
                    this.show_videos();
                }
                Ok(Err(e)) => {
                    glib::g_message!("piopio", "the shared screen didn't start: {e:#}");
                    if let Some(w) = this.window.upgrade() {
                        w.toast(&gettext("The screen couldn't be shared"));
                    }
                    this.stop_sharing();
                }
                Err(_) => this.stop_sharing(),
            }
        });
    }

    /// Stops sharing: the camera comes back if it was on, else black.
    fn stop_sharing(self: &Rc<Self>) {
        let Some(share) = self.sharing.borrow_mut().take() else {
            return;
        };
        capture::hold_still(false);
        let media = self.local.borrow().clone();
        // What's shared goes once something takes its place.
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let Some(this) = weak.upgrade() else {
                share.stop().await;
                return;
            };
            match media {
                Some(media) if media.has_video() && !this.ended.get() => {
                    if this.camera_on.get() {
                        this.restart_camera(media);
                    } else {
                        this.to_black(media);
                    }
                }
                _ => this.show_videos(),
            }
            drop(this);
            share.stop().await;
        });
    }
}

/// Puts the first camera in `order` that starts in the call's place;
/// `release` stops the one in use first.
fn try_cameras(
    media: &Local,
    ways: &[Vec<Camera>],
    order: &[Chosen],
    portal: Option<&std::os::fd::OwnedFd>,
    mut release: bool,
) -> Option<Chosen> {
    for &chosen in order {
        let Some(camera) = ways.get(chosen.way).and_then(|w| w.get(chosen.camera)) else {
            continue;
        };
        for source in &camera.sources {
            let Some(description) = source.describe(portal) else {
                continue;
            };
            match media.switch_camera(&description, std::time::Duration::from_secs(10), release) {
                Ok(()) => {
                    glib::g_message!("piopio", "call camera: {description}");
                    return Some(chosen);
                }
                Err(e) => {
                    glib::g_message!("piopio", "call camera {description} didn't start: {e:#}");
                    // Already let go of.
                    release = false;
                }
            }
        }
    }
    None
}

/// What a sink shows, to put in a picture.
fn paintable(sink: &piopio_call::gst::Element) -> gtk::gdk::Paintable {
    use piopio_call::gst::prelude::ObjectExt;
    if sink.find_property("paintable").is_some() {
        sink.property::<gtk::gdk::Paintable>("paintable")
    } else {
        // Where it can't be shown (no gtk4paintablesink): nothing.
        gtk::gdk::Paintable::new_empty(0, 0)
    }
}

/// Watches for incoming calls (new Call or GroupCall objects that ring).
pub fn is_call(interfaces: &[String]) -> bool {
    interfaces
        .iter()
        .any(|i| i == "net.dunevent.Piopio.Call" || i == "net.dunevent.Piopio.GroupCall")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn as_many_columns_as_suit() {
        assert_eq!(columns(1, 800, 600), 1);
        assert_eq!(columns(2, 800, 400), 2);
        assert_eq!(columns(2, 400, 800), 1);
        assert_eq!(columns(4, 800, 600), 2);
    }

    #[test]
    fn the_newest_video_not_paused_shows() {
        let videos = vec![
            (Some("1".to_owned()), "camera"),
            (Some("3".to_owned()), "screen"),
        ];
        let muted = |m: &[&str]| m.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // Sharing beside the camera.
        assert_eq!(newest_unpaused(&videos, &[], false), Some(&"screen"));
        // Stopped sharing: the camera again.
        assert_eq!(
            newest_unpaused(&videos, &muted(&["3"]), false),
            Some(&"camera")
        );
        // Camera off, still sharing.
        assert_eq!(
            newest_unpaused(&videos, &muted(&["1"]), false),
            Some(&"screen")
        );
        // Neither: their avatar.
        assert_eq!(newest_unpaused(&videos, &muted(&["1", "3"]), false), None);
        assert_eq!(newest_unpaused(&videos, &[], true), None);
    }

    #[test]
    fn the_focus_gets_the_most_room() {
        // Upright: the strip below.
        let all = places(true, 2, false, 400, 800);
        assert_eq!(all.len(), 3);
        let (_, _, w, h) = all[0];
        assert!(
            all[1..]
                .iter()
                .all(|(_, y, ww, hh)| *y > h && ww * hh < w * h)
        );
        // Wide: beside.
        let all = places(true, 2, true, 900, 500);
        assert_eq!(all.len(), 4, "with a place for our own");
        let (_, _, w, _) = all[0];
        assert!(all[1..].iter().all(|(x, ..)| *x > w));
        // Without the focus, all alike.
        let all = places(false, 3, true, 800, 600);
        assert!(all.windows(2).all(|p| p[0].2 == p[1].2 && p[0].3 == p[1].3));
    }
}
