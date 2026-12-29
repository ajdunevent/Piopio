//! The main window: the conversation list beside the open chat.
//!
//! On narrow screens the split view collapses into one page at a time, so the
//! same window works on a phone.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use adw::prelude::*;
use adw::{glib, gtk};
use futures_util::StreamExt;
use piopio_dbus::{AccountProxy, ConversationProxy, DaemonProxy, Dict, RosterProxy};
use zbus::zvariant::OwnedObjectPath;

use crate::chat::ChatPage;
use crate::client::{self, run};
use crate::dialogs;
use crate::i18n::{fill, gettext};

/// One row in the conversation list: picture, name, when, the newest
/// message and the unread count, as Dino shows them.
struct Entry {
    account: String,
    proxy: ConversationProxy<'static>,
    row: gtk::ListBoxRow,
    name: gtk::Label,
    time: gtk::Label,
    preview: gtk::Label,
    /// The preview, or bouncing dots while the peer types.
    preview_stack: gtk::Stack,
    pin: gtk::Image,
    mute: gtk::Image,
    badge: gtk::Label,
    avatar: adw::Avatar,
    last_activity: i64,
    pinned: bool,
    /// The newest message's preview.
    preview_text: String,
    /// What's being written here and not yet sent, shown in place of the
    /// preview while the chat isn't on screen.
    draft: String,
    /// The peer is typing: dots in place of the preview, unless the chat
    /// is on screen and shows them itself.
    typing: bool,
    /// The newest message, so an edit or deletion of it shows here too.
    newest: Option<Dict>,
    unread: u32,
}

/// Which chats the list shows, chosen from the menu in its title.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Kind {
    #[default]
    All,
    Unread,
    Pinned,
}

impl Kind {
    const ALL: [Self; 3] = [Self::All, Self::Unread, Self::Pinned];

    fn id(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Unread => "unread",
            Self::Pinned => "pinned",
        }
    }

    fn name(self) -> String {
        match self {
            Self::All => gettext("All Chats"),
            Self::Unread => gettext("Unread"),
            Self::Pinned => gettext("Pinned"),
        }
    }

    fn has(self, entry: &Entry) -> bool {
        match self {
            Self::All => true,
            Self::Unread => entry.unread > 0,
            Self::Pinned => entry.pinned,
        }
    }
}

/// What the window shows about an account.
pub struct AccountInfo {
    pub path: OwnedObjectPath,
    pub jid: String,
    pub proxy: AccountProxy<'static>,
    pub roster: RosterProxy<'static>,
}

/// How long a connection problem lasts before the banner shows it.
const BANNER_DELAY: std::time::Duration = std::time::Duration::from_secs(4);

pub struct Window {
    pub window: adw::ApplicationWindow,
    split: adw::NavigationSplitView,
    list: gtk::ListBox,
    sidebar_stack: gtk::Stack,
    banner: adw::Banner,
    /// Bumped on every banner check, so a delayed reveal can tell it
    /// has been overtaken.
    banner_check: Cell<u64>,
    /// A delayed reveal is already counting down.
    banner_waiting: Cell<bool>,
    toasts: adw::ToastOverlay,
    entries: RefCell<HashMap<String, Entry>>,
    pub accounts: RefCell<Vec<Rc<AccountInfo>>>,
    open: RefCell<Option<(String, Rc<ChatPage>)>>,
    /// The Hide Images preference: pictures wait for a click.
    pub hide_images: Cell<bool>,
    /// The Enter Key preference: Enter starts a new line, sending only
    /// with Ctrl.
    pub enter_new_line: Cell<bool>,
    /// The emoji used most on this device, the most first.
    pub used_emoji: RefCell<Vec<String>>,
    /// Whether the conversations have been loaded: until then the list
    /// shows its loading page, not "No Chats Yet" for a moment.
    loaded: Cell<bool>,
    /// What the daemon was last told the user is reading.
    viewing: RefCell<String>,
    /// Shown when no conversation is open.
    placeholder: adw::NavigationPage,
    /// The service's objects are being watched (once: the watch follows
    /// a service that takes over).
    watching: Cell<bool>,
    /// The call that rings, and the one we're in.
    call_bars: crate::callbar::CallBars,
    ringing: RefCell<Option<Ringing>>,
    call: RefCell<Option<Rc<crate::calls::CallView>>>,
    /// Which chats the list shows, and from which account ("" for all).
    kind: Cell<Kind>,
    only_account: RefCell<String>,
    /// The title: a menu to choose them.
    filter_label: gtk::Label,
    filter_menu: gtk::MenuButton,
    /// Shown when none of the chats is among those chosen.
    nothing: adw::StatusPage,
}

/// A call that rings.
struct Ringing {
    path: OwnedObjectPath,
    shown: crate::callbar::Ringing,
}

/// What a ringing call or group call shows, and how it stands.
async fn ringing_call(
    bus: zbus::Connection,
    path: OwnedObjectPath,
) -> zbus::Result<(
    crate::callbar::Ringing,
    futures_util::stream::BoxStream<'static, String>,
    String,
)> {
    use futures_util::StreamExt;
    if crate::calls::is_group(path.as_str()) {
        let proxy = piopio_dbus::GroupCallProxy::builder(&bus)
            .path(path)?
            .build()
            .await?;
        let name = proxy.title().await?;
        let video = proxy.video().await?;
        let state = proxy.state().await?;
        let changes = proxy
            .receive_state_changed()
            .await
            .filter_map(|c| async move { c.get().await.ok() })
            .boxed();
        Ok((
            crate::callbar::Ringing {
                name,
                video,
                group: true,
            },
            changes,
            state,
        ))
    } else {
        let proxy = piopio_dbus::CallProxy::builder(&bus)
            .path(path)?
            .build()
            .await?;
        let name = proxy.peer_name().await.or(proxy.peer().await)?;
        let video = proxy.video().await?;
        let state = proxy.state().await?;
        let changes = proxy
            .receive_state_changed()
            .await
            .filter_map(|c| async move { c.get().await.ok() })
            .boxed();
        Ok((
            crate::callbar::Ringing {
                name,
                video,
                group: false,
            },
            changes,
            state,
        ))
    }
}

/// Declines or hangs up the call or group call at `path`.
async fn hang_up_at(bus: zbus::Connection, path: OwnedObjectPath) -> zbus::Result<()> {
    if crate::calls::is_group(path.as_str()) {
        piopio_dbus::GroupCallProxy::builder(&bus)
            .path(path)?
            .build()
            .await?
            .hangup()
            .await
    } else {
        piopio_dbus::CallProxy::builder(&bus)
            .path(path)?
            .build()
            .await?
            .hangup()
            .await
    }
}

impl Window {
    pub fn new(app: &adw::Application) -> Rc<Self> {
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::Single)
            .css_classes(["navigation-sidebar", "conversation-list"])
            .build();
        list.set_sort_func(sort_rows);

        let empty = adw::StatusPage::builder()
            .icon_name(piopio_dbus::APP_ID)
            .title(gettext("Welcome to Piopio"))
            .description(gettext("Add your XMPP account to start chatting."))
            .build();
        let add_button = gtk::Button::builder()
            .label(gettext("Add Account"))
            .halign(gtk::Align::Center)
            .css_classes(["pill", "suggested-action"])
            .action_name("app.add-account")
            .build();
        empty.set_child(Some(&add_button));

        let no_chats = adw::StatusPage::builder()
            .icon_name("chat-message-new-symbolic")
            .title(gettext("No Chats Yet"))
            .description(gettext("Start one with the + button."))
            .build();

        let sidebar_stack = gtk::Stack::new();
        let loading = crate::spinner();
        loading.set_halign(gtk::Align::Center);
        // Shown only when loading takes a while: a quick load shouldn't
        // flash a spinner either.
        loading.set_opacity(0.0);
        {
            let loading = loading.downgrade();
            glib::timeout_add_local_once(std::time::Duration::from_millis(600), move || {
                if let Some(l) = loading.upgrade() {
                    l.set_opacity(1.0);
                }
            });
        }
        loading.set_valign(gtk::Align::Center);
        loading.set_size_request(32, 32);
        sidebar_stack.add_named(&loading, Some("loading"));
        sidebar_stack.add_named(&empty, Some("welcome"));
        sidebar_stack.add_named(&no_chats, Some("empty"));
        let nothing = adw::StatusPage::new();
        sidebar_stack.add_named(&nothing, Some("nothing"));
        sidebar_stack.add_named(
            &gtk::ScrolledWindow::builder()
                .hscrollbar_policy(gtk::PolicyType::Never)
                .child(&list)
                .vexpand(true)
                .build(),
            Some("list"),
        );
        sidebar_stack.set_visible_child_name("loading");

        let menu = gtk::gio::Menu::new();
        let main = gtk::gio::Menu::new();
        main.append(Some(&gettext("_Preferences")), Some("app.preferences"));
        main.append(Some(&gettext("_Accounts")), Some("app.accounts"));
        main.append(Some(&gettext("_About Piopio")), Some("app.about"));
        menu.append_section(None, &main);
        let quit = gtk::gio::Menu::new();
        quit.append(Some(&gettext("_Quit")), Some("app.quit-fully"));
        menu.append_section(None, &quit);
        let new = gtk::gio::Menu::new();
        new.append(Some(&gettext("_New Chat…")), Some("app.new-chat"));
        new.append(Some(&gettext("_Join Group Chat…")), Some("app.join-room"));
        let header = adw::HeaderBar::new();
        // The title chooses which chats the list shows.
        let filter_label = gtk::Label::builder()
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .width_chars(3)
            .max_width_chars(24)
            .css_classes(["title"])
            .build();
        let inside = gtk::Box::builder().spacing(4).build();
        inside.append(&filter_label);
        inside.append(&gtk::Image::from_icon_name("pan-down-symbolic"));
        let filter_menu = gtk::MenuButton::builder()
            .child(&inside)
            .tooltip_text(gettext("Choose Chats"))
            .css_classes(["flat"])
            .build();
        header.set_title_widget(Some(&filter_menu));
        // Beside a chat, in the header; with the list alone (on a phone),
        // floating over it, within a thumb's reach. As in Spoon.
        let add_above = gtk::MenuButton::builder()
            .icon_name("list-add-symbolic")
            .tooltip_text(gettext("New"))
            .menu_model(&new)
            .build();
        header.pack_start(&add_above);
        let add_float = gtk::MenuButton::builder()
            .icon_name("list-add-symbolic")
            .direction(gtk::ArrowType::Up)
            .tooltip_text(gettext("New"))
            .menu_model(&new)
            .halign(gtk::Align::End)
            .valign(gtk::Align::End)
            .margin_end(18)
            .margin_bottom(18)
            .visible(false)
            .css_classes(["circular", "suggested-action", "add-float"])
            .build();
        header.pack_end(
            &gtk::MenuButton::builder()
                .icon_name("open-menu-symbolic")
                .tooltip_text(gettext("Main Menu"))
                .menu_model(&menu)
                .primary(true)
                .build(),
        );
        let banner = adw::Banner::new("");
        banner.set_revealed(false);

        // The sidebar's header is flat, the same grey as the list under it;
        // the content side's headers stand out from the page.
        let call_bars = crate::callbar::CallBars::new();
        let sidebar = adw::ToolbarView::new();
        sidebar.add_top_bar(&header);
        sidebar.add_top_bar(&call_bars.widget);
        sidebar.add_top_bar(&banner);
        let under = gtk::Overlay::builder().child(&sidebar_stack).build();
        under.add_overlay(&add_float);
        sidebar.set_content(Some(&under));

        let placeholder = adw::ToolbarView::builder()
            .top_bar_style(adw::ToolbarStyle::Raised)
            .build();
        placeholder.add_top_bar(&adw::HeaderBar::builder().show_title(false).build());
        placeholder.set_content(Some(
            &adw::StatusPage::builder()
                .icon_name("chat-message-new-symbolic")
                .title(gettext("No Chat Selected"))
                .build(),
        ));

        let placeholder = adw::NavigationPage::new(&placeholder, "Chat");
        let split = adw::NavigationSplitView::builder()
            .sidebar(&adw::NavigationPage::new(&sidebar, "Piopio"))
            .content(&placeholder)
            .min_sidebar_width(280.0)
            .max_sidebar_width(420.0)
            .sidebar_width_fraction(0.32)
            .build();

        let place_add = {
            let (stack, split) = (sidebar_stack.clone(), split.downgrade());
            move || {
                let alone = split.upgrade().is_some_and(|s| s.is_collapsed());
                // Where there are chats, or could be.
                let page = stack.visible_child_name();
                let float = alone && matches!(page.as_deref(), Some("list" | "empty" | "nothing"));
                add_float.set_visible(float);
                add_above.set_visible(!alone);
                // Room under the last chat, so the button never covers it.
                match float {
                    true => under.add_css_class("with-float"),
                    false => under.remove_css_class("with-float"),
                }
            }
        };
        let place_add = Rc::new(place_add);
        place_add();
        let place = place_add.clone();
        split.connect_collapsed_notify(move |_| place());
        sidebar_stack.connect_visible_child_name_notify(move |_| place_add());

        // Over it all, pages that fill the window on a phone (a picture on
        // its own, say); the chats are the first.
        let pages = adw::NavigationView::builder().name("pages").build();
        pages.add(&adw::NavigationPage::new(&split, &gettext("Piopio")));
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&pages));

        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title(gettext("Piopio"))
            .default_width(900)
            .default_height(640)
            .width_request(360)
            .height_request(294)
            .content(&toasts)
            .build();
        let breakpoint = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
            adw::BreakpointConditionLengthType::MaxWidth,
            600.0,
            adw::LengthUnit::Sp,
        ));
        breakpoint.add_setter(&split, "collapsed", Some(&true.to_value()));
        window.add_breakpoint(breakpoint);

        let this = Rc::new(Self {
            window,
            split,
            list,
            sidebar_stack,
            banner,
            banner_check: Cell::new(0),
            banner_waiting: Cell::new(false),
            toasts,
            entries: RefCell::new(HashMap::new()),
            accounts: RefCell::new(Vec::new()),
            hide_images: Cell::new(false),
            enter_new_line: Cell::new(false),
            used_emoji: RefCell::default(),
            loaded: Cell::new(false),
            open: RefCell::new(None),
            viewing: RefCell::default(),
            placeholder,
            watching: Cell::new(false),
            call_bars,
            ringing: RefCell::default(),
            call: RefCell::default(),
            kind: Cell::default(),
            only_account: RefCell::default(),
            filter_label,
            filter_menu,
            nothing,
        });
        this.install_call_actions();
        this.install_filters();

        // Coming back to the window, or to the chat on a narrow one, reads
        // what arrived meanwhile.
        let weak = Rc::downgrade(&this);
        this.window.connect_is_active_notify(move |_| {
            if let Some(this) = weak.upgrade() {
                this.read_open_conversation();
            }
        });
        let weak = Rc::downgrade(&this);
        this.split.connect_show_content_notify(move |split| {
            if let Some(this) = weak.upgrade() {
                // Back to the list on a phone: the draft shows there now.
                if split.is_collapsed()
                    && !split.shows_content()
                    && let Some((_, page)) = this.open.borrow().as_ref()
                {
                    page.save_draft();
                }
                this.read_open_conversation();
                this.update_typing_rows();
                this.refilter();
            }
        });
        // Closing: what's being written is kept before the window goes.
        let weak = Rc::downgrade(&this);
        this.window.connect_close_request(move |_| {
            if let Some(this) = weak.upgrade()
                && let Some((_, page)) = this.open.borrow().as_ref()
            {
                page.save_draft_and_wait();
            }
            glib::Propagation::Proceed
        });
        let weak = Rc::downgrade(&this);
        this.split.connect_collapsed_notify(move |split| {
            if let Some(this) = weak.upgrade()
                && let Some((_, page)) = this.open.borrow().as_ref()
            {
                page.set_narrow(split.is_collapsed());
            }
        });
        let weak = Rc::downgrade(&this);
        this.split.connect_collapsed_notify(move |_| {
            if let Some(this) = weak.upgrade() {
                this.update_typing_rows();
            }
        });
        let weak = Rc::downgrade(&this);
        crate::timefmt::on_change(move || {
            if let Some(this) = weak.upgrade() {
                for entry in this.entries.borrow().values() {
                    entry
                        .time
                        .set_label(&crate::timefmt::short(entry.last_activity));
                }
            }
        });

        let weak = Rc::downgrade(&this);
        this.list.connect_row_activated(move |_, row| {
            if let Some(this) = weak.upgrade() {
                let path = row.widget_name().to_string();
                this.open_conversation(&path);
            }
        });

        let weak = Rc::downgrade(&this);
        glib::spawn_future_local(async move {
            if let Some(this) = weak.upgrade() {
                this.load().await;
                crate::service_link::replace_outdated(&this);
                this.follow_service();
            }
        });
        this
    }

    /// Whether the conversation `key` is in front of the user: open, its
    /// chat on screen (not hidden behind the list on a narrow window), and
    /// the window focused.
    fn reading(&self, key: &str) -> bool {
        let open = self.open.borrow().as_ref().is_some_and(|(k, _)| k == key);
        open && self.window.is_active()
            && (!self.split.is_collapsed() || self.split.shows_content())
    }

    /// Whether the conversation `key` is shown: open, and its chat not
    /// hidden behind the list on a narrow window. Focus doesn't matter.
    fn on_screen(&self, key: &str) -> bool {
        self.open.borrow().as_ref().is_some_and(|(k, _)| k == key)
            && (!self.split.is_collapsed() || self.split.shows_content())
    }

    /// Typing dots in the list only for chats that aren't shown: a shown
    /// one has them in its history or header.
    fn update_typing_rows(&self) {
        for (key, entry) in self.entries.borrow().iter() {
            entry
                .preview
                .set_markup(&shown_preview(entry, self.on_screen(key)));
            let dots = entry.typing && !self.on_screen(key);
            entry
                .preview_stack
                .set_visible_child_name(if dots { "typing" } else { "preview" });
        }
    }

    /// Tells the daemon which conversation is in front of the user, so it
    /// notifies for every other one (and for this one once it isn't).
    fn report_viewing(&self) {
        self.update_typing_rows();
        let key = self
            .open
            .borrow()
            .as_ref()
            .map(|(k, _)| k.clone())
            .filter(|k| self.reading(k))
            .unwrap_or_default();
        if *self.viewing.borrow() == key {
            return;
        }
        self.viewing.replace(key.clone());
        glib::spawn_future_local(async move {
            let _ = run(async move {
                let bus = client::bus().await?;
                piopio_dbus::DaemonProxy::new(&bus)
                    .await?
                    .set_viewing(&key)
                    .await
            })
            .await;
        });
    }

    /// Marks the open conversation read if it has just come into view.
    fn read_open_conversation(&self) {
        self.report_viewing();
        let Some(key) = self.open.borrow().as_ref().map(|(k, _)| k.clone()) else {
            return;
        };
        if !self.reading(&key) {
            return;
        }
        let mut entries = self.entries.borrow_mut();
        let Some(entry) = entries.get_mut(&key) else {
            return;
        };
        if entry.unread == 0 {
            return;
        }
        set_unread(&entry.badge, &entry.row, 0);
        let proxy = entry.proxy.clone();
        glib::spawn_future_local(async move {
            let _ = run(async move { proxy.mark_read().await }).await;
        });
    }

    /// Follows a change of the Hide Images preference in the open chat.
    pub fn set_hide_images(&self, on: bool) {
        self.hide_images.set(on);
        if let Some((_, page)) = &*self.open.borrow() {
            page.redraw();
        }
    }

    // --- Calls -----------------------------------------------------------------

    /// The window's call actions, for the call bars' buttons.
    fn install_call_actions(self: &Rc<Self>) {
        for name in [
            "answer-call",
            "answer-voice",
            "decline-call",
            "show-call",
            "hang-up",
        ] {
            let action = gtk::gio::SimpleAction::new(name, None);
            let weak = Rc::downgrade(self);
            action.connect_activate(move |a, _| {
                let Some(this) = weak.upgrade() else { return };
                match a.name().as_str() {
                    "answer-call" => this.answer(None, true),
                    "answer-voice" => this.answer(None, false),
                    "decline-call" => this.decline(None),
                    "show-call" => {
                        if let Some(call) = this.call.borrow().as_ref() {
                            call.present(&this);
                        }
                        this.show_call_bars();
                    }
                    _ => {
                        if let Some(call) = this.call.borrow().as_ref() {
                            call.hang_up();
                        }
                    }
                }
            });
            self.window.add_action(&action);
        }
    }

    /// A call rings: it shows in the call bars, until it's answered, or
    /// stops ringing (declined, missed, answered on another device).
    pub async fn ring(self: &Rc<Self>, path: OwnedObjectPath) {
        if self
            .ringing
            .borrow()
            .as_ref()
            .is_some_and(|r| r.path == path)
        {
            return;
        }
        let Ok(bus) = client::bus().await else { return };
        let p = path.clone();
        let (tx, rx) = async_channel::bounded(1);
        // Its state changes come on the D-Bus runtime.
        client::runtime().spawn(async move {
            use futures_util::StreamExt;
            match ringing_call(bus, p).await {
                Ok((shown, mut changes, state)) => {
                    let (states_tx, states_rx) = async_channel::unbounded();
                    let _ = tx.send(Some((shown, state, states_rx))).await;
                    while let Some(s) = changes.next().await {
                        if states_tx.send(s).await.is_err() {
                            break;
                        }
                    }
                }
                Err(_) => {
                    let _ = tx.send(None).await;
                }
            }
        });
        let Ok(Some((shown, state, changes))) = rx.recv().await else {
            return;
        };
        if state != "ringing" {
            return;
        }
        let weak = Rc::downgrade(self);
        let watched = path.clone();
        glib::spawn_future_local(async move {
            while let Ok(state) = changes.recv().await {
                if state != "ringing" {
                    break;
                }
            }
            if let Some(this) = weak.upgrade() {
                this.stop_ringing(&watched);
            }
        });
        *self.ringing.borrow_mut() = Some(Ringing { path, shown });
        self.show_call_bars();
    }

    fn stop_ringing(&self, path: &OwnedObjectPath) {
        let mut ringing = self.ringing.borrow_mut();
        if ringing.as_ref().is_some_and(|r| r.path == *path) {
            ringing.take();
        }
        drop(ringing);
        self.show_call_bars();
    }

    /// Answers the call that rings (or the one at `path`, from a
    /// notification), with the camera on or off.
    pub fn answer(self: &Rc<Self>, path: Option<OwnedObjectPath>, camera: bool) {
        let path = match path {
            Some(p) => p,
            None => match self.ringing.borrow().as_ref() {
                Some(r) => r.path.clone(),
                None => return,
            },
        };
        self.stop_ringing(&path);
        self.window.present();
        // One call at a time: the one going on ends.
        if let Some(call) = self.call.borrow_mut().take() {
            call.hang_up();
        }
        let this = self.clone();
        glib::spawn_future_local(async move {
            let view =
                crate::calls::open(&this, path, crate::calls::Start::Answer { camera }).await;
            this.call.replace(view);
            this.show_call_bars();
        });
    }

    /// Declines the call that rings, or the one at `path`.
    pub fn decline(&self, path: Option<OwnedObjectPath>) {
        let path = path.or_else(|| self.ringing.borrow().as_ref().map(|r| r.path.clone()));
        let Some(path) = path else { return };
        self.stop_ringing(&path);
        glib::spawn_future_local(async move {
            let Ok(bus) = client::bus().await else { return };
            let _ = run(hang_up_at(bus, path)).await;
        });
    }

    /// Calls someone: the call's view opens.
    pub fn calling(self: &Rc<Self>, path: OwnedObjectPath) {
        if let Some(call) = self.call.borrow_mut().take() {
            call.hang_up();
        }
        let this = self.clone();
        glib::spawn_future_local(async move {
            let view = crate::calls::open(&this, path, crate::calls::Start::Outgoing).await;
            this.call.replace(view);
            this.show_call_bars();
        });
    }

    /// The call is over: no more bar for it.
    pub fn call_ended(&self, call: &crate::calls::CallView) {
        let mut current = self.call.borrow_mut();
        if current.as_ref().is_some_and(|c| std::ptr::eq(&**c, call)) {
            current.take();
        }
        drop(current);
        self.show_call_bars();
    }

    /// The call bars, in the sidebar and in the open chat (on a phone,
    /// where the sidebar doesn't show).
    pub fn show_call_bars(&self) {
        let ringing = self.ringing.borrow();
        let ringing = ringing.as_ref().map(|r| &r.shown);
        let call = self.call.borrow();
        let going_on = call
            .as_ref()
            .filter(|c| !c.is_open() && !c.is_over())
            .map(|c| (c.name.clone(), c.standing()));
        let going_on = going_on.as_ref().map(|(n, s)| (n.as_str(), s.as_str()));
        self.call_bars.show_ringing(ringing);
        self.call_bars.show_call(going_on);
        if let Some((_, page)) = &*self.open.borrow() {
            page.call_bars.show_ringing(ringing);
            page.call_bars.show_call(going_on);
        }
    }

    pub fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::new(text));
    }

    /// A toast that stays until it's dismissed, for something that matters.
    pub fn toast_until_dismissed(&self, text: &str) {
        self.toasts
            .add_toast(adw::Toast::builder().title(text).timeout(0).build());
    }

    /// Connects to the daemon (starting it if needed) and fills the window.
    async fn load(self: &Rc<Self>) {
        self.load_with(true).await;
    }

    /// `first`: when the window opens (not when a newer service took over),
    /// which is also when to check the background permission.
    async fn load_with(self: &Rc<Self>, first: bool) {
        let bus = match client::bus().await {
            Ok(bus) => bus,
            Err(e) => return self.unreachable(&e),
        };
        // The daemon holds its name from the start but only answers once
        // its accounts are loaded (after the keyring opens, at login).
        let mut paths;
        let mut waited = 0;
        loop {
            paths = {
                let bus = bus.clone();
                run(async move { DaemonProxy::new(&bus).await?.list_accounts().await }).await
            };
            let starting = matches!(
                &paths,
                Err(zbus::Error::MethodError(name, _, _))
                    if name.as_str() == "org.freedesktop.DBus.Error.UnknownObject"
                        || name.as_str() == "org.freedesktop.DBus.Error.UnknownMethod"
            );
            if !starting || waited >= 600 {
                break;
            }
            waited += 1;
            glib::timeout_future(std::time::Duration::from_millis(500)).await;
        }
        let paths = match paths {
            Ok(paths) => paths,
            Err(e) => return self.unreachable(&e),
        };
        for path in paths {
            self.add_account_info(path).await;
        }
        {
            let bus = bus.clone();
            let hide = run(async move { DaemonProxy::new(&bus).await?.hide_images().await }).await;
            self.hide_images.set(hide.unwrap_or(false));
        }
        {
            let bus = bus.clone();
            let new_line =
                run(async move { DaemonProxy::new(&bus).await?.enter_new_line().await }).await;
            self.enter_new_line.set(new_line.unwrap_or(false));
        }
        {
            let bus = bus.clone();
            let used = run(async move { DaemonProxy::new(&bus).await?.used_emoji().await }).await;
            self.used_emoji.replace(used.unwrap_or_default());
        }
        self.watch_objects(bus.clone());
        self.load_conversations(&bus).await;
        self.loaded.set(true);
        self.update_sidebar();
        if !first {
            return;
        }
        // With Run in Background on, make sure the desktop allows it.
        let settings = run(async move {
            let d = DaemonProxy::new(&bus).await?;
            Ok::<_, zbus::Error>((d.run_in_background().await?, d.start_at_login().await?))
        })
        .await;
        if let Ok((background, login)) = settings
            && background
        {
            crate::background::ask(self, background, login);
        }
    }

    fn unreachable(&self, error: &zbus::Error) {
        let page = adw::StatusPage::builder()
            .icon_name("network-offline-symbolic")
            .title(gettext("Can't Reach the Piopio Service"))
            .description(glib::markup_escape_text(&client::explain(error)).as_str())
            .build();
        self.sidebar_stack.add_named(&page, Some("unreachable"));
        self.sidebar_stack.set_visible_child_name("unreachable");
    }

    /// Learns about an account and follows its connection state.
    pub async fn add_account_info(self: &Rc<Self>, path: OwnedObjectPath) {
        if self.accounts.borrow().iter().any(|a| a.path == path) {
            return;
        }
        let Ok(bus) = client::bus().await else { return };
        let made = {
            let (bus, path) = (bus.clone(), path.clone());
            run(async move {
                let proxy = AccountProxy::builder(&bus)
                    .path(path.clone())?
                    .build()
                    .await?;
                let roster = RosterProxy::builder(&bus).path(path)?.build().await?;
                let jid = proxy.jid().await?;
                Ok::<_, zbus::Error>((proxy, roster, jid))
            })
            .await
        };
        let Ok((proxy, roster, jid)) = made else {
            return;
        };
        let info = Rc::new(AccountInfo {
            path,
            jid,
            proxy: proxy.clone(),
            roster: roster.clone(),
        });
        self.accounts.borrow_mut().push(info.clone());
        self.show_filters();

        // Invitations to group chats → a toast with Join.
        let invitations = {
            let proxy = proxy.clone();
            client::forward(move || async move {
                let s = proxy.receive_room_invitation().await.ok()?;
                Some(s.filter_map(|i| async move {
                    let a = i.args().ok()?;
                    Some((
                        a.room().to_string(),
                        a.from().to_string(),
                        a.password().to_string(),
                    ))
                }))
            })
        };
        let weak = Rc::downgrade(self);
        let account = proxy.clone();
        glib::spawn_future_local(async move {
            while let Ok((room, from, password)) = invitations.recv().await {
                let Some(this) = weak.upgrade() else { break };
                let toast = adw::Toast::builder()
                    .title(
                        glib::markup_escape_text(&fill(
                            &gettext("{who} invited you to {room}"),
                            &[("who", &from), ("room", &room)],
                        ))
                        .as_str(),
                    )
                    .button_label(gettext("Join"))
                    .timeout(0)
                    .build();
                let (account, w) = (account.clone(), Rc::downgrade(&this));
                toast.connect_button_clicked(move |_| {
                    let (account, room, password, w) =
                        (account.clone(), room.clone(), password.clone(), w.clone());
                    glib::spawn_future_local(async move {
                        let result = run(async move {
                            let mut options = HashMap::new();
                            if !password.is_empty() {
                                options.insert("password", zbus::zvariant::Value::from(password));
                            }
                            account.join_room(&room, "", options).await
                        })
                        .await;
                        let Some(w) = w.upgrade() else { return };
                        match result {
                            Ok(path) => {
                                w.add_conversation(path.clone()).await;
                                w.open_conversation(path.as_str());
                            }
                            Err(e) => w.toast(&client::explain(&e)),
                        }
                    });
                });
                this.toasts.add_toast(toast);
            }
        });

        // Connection state → banner.
        let changes = {
            let proxy = proxy.clone();
            client::forward(move || async move {
                let state = proxy.receive_state_changed().await;
                let error = proxy.receive_error_changed().await;
                Some(futures_util::stream::select(
                    state.map(|_| ()),
                    error.map(|_| ()),
                ))
            })
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            if let Some(this) = weak.upgrade() {
                this.update_banner().await;
            }
            while changes.recv().await.is_ok() {
                let Some(this) = weak.upgrade() else { break };
                this.update_banner().await;
            }
        });

        // Subscription requests → a question.
        let requests = {
            let roster = roster.clone();
            client::forward(move || async move { roster.receive_subscription_request().await.ok() })
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(signal) = requests.recv().await {
                let Some(this) = weak.upgrade() else { break };
                if let Ok(args) = signal.args() {
                    dialogs::subscription_request(&this, &info, args.jid().to_string());
                }
            }
        });
        self.update_sidebar();
    }

    /// Connection problems show only once they've lasted a few seconds:
    /// logging in on start-up, or a quick reconnect, would otherwise
    /// flash a banner too briefly to read and bounce the list.
    async fn update_banner(self: &Rc<Self>) {
        let check = self.banner_check.get() + 1;
        self.banner_check.set(check);
        let problems = self.connection_problems().await;
        if self.banner_check.get() != check {
            return;
        }
        if problems.is_empty() {
            self.banner.set_revealed(false);
            return;
        }
        if self.banner.is_revealed() {
            self.show_problems(&problems);
            return;
        }
        if self.banner_waiting.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(BANNER_DELAY, move || {
            let Some(this) = weak.upgrade() else { return };
            this.banner_waiting.set(false);
            glib::spawn_future_local(async move {
                let check = this.banner_check.get() + 1;
                this.banner_check.set(check);
                let problems = this.connection_problems().await;
                if this.banner_check.get() == check && !problems.is_empty() {
                    this.show_problems(&problems);
                }
            });
        });
    }

    fn show_problems(&self, problems: &[String]) {
        self.banner
            .set_title(&glib::markup_escape_text(&problems.join("\n")));
        self.banner.set_revealed(true);
    }

    async fn connection_problems(&self) -> Vec<String> {
        let accounts: Vec<Rc<AccountInfo>> = self.accounts.borrow().clone();
        let mut problems = Vec::new();
        for account in accounts {
            let proxy = account.proxy.clone();
            let status = run(async move {
                let enabled = proxy.enabled().await.unwrap_or(false);
                let state = proxy.state().await.unwrap_or_default();
                let error = proxy.error().await.unwrap_or_default();
                (enabled, state, error)
            })
            .await;
            match status {
                (false, _, _) => {}
                (true, state, _) if state == "connected" => {}
                (true, state, error) if state == "error" => {
                    problems.push(format!("{}: {error}", account.jid));
                }
                (true, _, error) if !error.is_empty() => {
                    problems.push(format!("{}: {error}", account.jid));
                }
                (true, _, _) => problems.push(fill(
                    &gettext("Connecting {address}…"),
                    &[("address", &account.jid)],
                )),
            }
        }
        problems
    }

    /// When another service takes over (a newer version after an update),
    /// shows what it has.
    fn follow_service(self: &Rc<Self>) {
        let owners = client::forward(move || async move {
            use futures_util::StreamExt;
            let bus = client::bus().await.ok()?;
            let daemon = DaemonProxy::new(&bus).await.ok()?;
            let changes = daemon.inner().receive_owner_changed().await.ok()?;
            Some(changes.map(|owner| owner.map(|o| o.to_string())))
        });
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(owner) = owners.recv().await {
                let Some(this) = weak.upgrade() else { break };
                if owner.is_some() {
                    this.reload().await;
                }
            }
        });
    }

    /// Shows the service's state afresh, keeping the open conversation
    /// (and what's being written there).
    pub async fn reload(self: &Rc<Self>) {
        let open = self.open.borrow_mut().take();
        if let Some((_, page)) = &open {
            page.save_draft();
        }
        for (_, entry) in self.entries.borrow_mut().drain() {
            self.list.remove(&entry.row);
        }
        self.accounts.borrow_mut().clear();
        self.show_filters();
        self.loaded.set(false);
        self.update_sidebar();
        self.load_with(false).await;
        if let Some((key, page)) = open {
            // The draft just saved comes back with the conversation.
            drop(page);
            self.open_conversation(&key);
        }
    }

    fn watch_objects(self: &Rc<Self>, bus: zbus::Connection) {
        if self.watching.replace(true) {
            return;
        }
        let added = {
            let bus = bus.clone();
            client::forward(move || async move {
                let manager = zbus::fdo::ObjectManagerProxy::builder(&bus)
                    .destination(piopio_dbus::DAEMON_BUS_NAME)
                    .ok()?
                    .path(piopio_dbus::ROOT_PATH)
                    .ok()?
                    .build()
                    .await
                    .ok()?;
                let added = manager.receive_interfaces_added().await.ok()?;
                let removed = manager.receive_interfaces_removed().await.ok()?;
                Some(futures_util::stream::select(
                    added.filter_map(|s| async move {
                        let args = s.args().ok()?;
                        let interfaces: Vec<String> = args
                            .interfaces_and_properties()
                            .keys()
                            .map(|k| k.to_string())
                            .collect();
                        Some((true, args.object_path().to_owned().into(), interfaces))
                    }),
                    removed.filter_map(|s| async move {
                        let args = s.args().ok()?;
                        let interfaces: Vec<String> =
                            args.interfaces().iter().map(|k| k.to_string()).collect();
                        Some((false, args.object_path().to_owned().into(), interfaces))
                    }),
                ))
            })
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok((is_added, path, interfaces)) = added.recv().await {
                let Some(this) = weak.upgrade() else { break };
                let path: OwnedObjectPath = path;
                let has = |name: &str| interfaces.iter().any(|i| i == name);
                if is_added && crate::calls::is_call(&interfaces) {
                    // Only what rings shows by itself (ring() looks): our
                    // own calls are opened where they start, and a group
                    // call's connections join its view.
                    this.ring(path).await;
                } else if is_added && has("net.dunevent.Piopio.Conversation") {
                    this.add_conversation(path).await;
                } else if is_added && has("net.dunevent.Piopio.Account") {
                    this.add_account_info(path).await;
                } else if !is_added && has("net.dunevent.Piopio.Conversation") {
                    this.remove_conversation(path.as_str());
                } else if !is_added && has("net.dunevent.Piopio.Account") {
                    this.accounts.borrow_mut().retain(|a| a.path != path);
                    this.show_filters();
                    this.update_sidebar();
                    this.update_banner().await;
                }
            }
        });
    }

    async fn load_conversations(self: &Rc<Self>, bus: &zbus::Connection) {
        // All at once: one call for every row, and proxies that fetch their
        // properties only when first needed (to follow changes), so the
        // list opens complete instead of filling in row by row.
        let batch = {
            let bus = bus.clone();
            run(async move {
                let list = DaemonProxy::new(&bus).await?.list_conversations().await?;
                let mut rows = Vec::with_capacity(list.len());
                for (path, summary, newest) in list {
                    let proxy = ConversationProxy::builder(&bus)
                        .path(path.clone())?
                        .cache_properties(zbus::proxy::CacheProperties::Lazily)
                        .build()
                        .await?;
                    rows.push((path, proxy, Summary::from_dicts(&summary, newest)));
                }
                Ok::<_, zbus::Error>(rows)
            })
            .await
        };
        match batch {
            Ok(rows) => {
                for (path, proxy, summary) in rows {
                    self.add_row(path, proxy, summary);
                }
            }
            // An older daemon: one conversation at a time.
            Err(_) => self.load_conversations_one_by_one(bus).await,
        }
    }

    async fn load_conversations_one_by_one(self: &Rc<Self>, bus: &zbus::Connection) {
        let bus = bus.clone();
        let paths = run(async move {
            let manager = zbus::fdo::ObjectManagerProxy::builder(&bus)
                .destination(piopio_dbus::DAEMON_BUS_NAME)?
                .path(piopio_dbus::ROOT_PATH)?
                .build()
                .await?;
            let objects = manager.get_managed_objects().await?;
            Ok::<_, zbus::Error>(
                objects
                    .into_iter()
                    .filter(|(_, ifaces)| {
                        ifaces
                            .keys()
                            .any(|k| k.as_str() == "net.dunevent.Piopio.Conversation")
                    })
                    .map(|(p, _)| p)
                    .collect::<Vec<_>>(),
            )
        })
        .await
        .unwrap_or_default();
        for path in paths {
            self.add_conversation(path).await;
        }
    }

    /// Adds a row for a conversation and keeps it current.
    pub async fn add_conversation(self: &Rc<Self>, path: OwnedObjectPath) {
        let key = path.as_str().to_owned();
        if self.entries.borrow().contains_key(&key) {
            return;
        }
        let Ok(bus) = client::bus().await else { return };
        let loaded = {
            let path = path.clone();
            run(async move {
                let proxy = ConversationProxy::builder(&bus).path(path)?.build().await?;
                let summary = Summary {
                    title: proxy.title().await?,
                    unread: proxy.unread().await?,
                    last: proxy.last_activity().await?,
                    pinned: proxy.pinned().await?,
                    muted: proxy.muted().await.unwrap_or_default(),
                    kind: proxy.kind().await.unwrap_or_default(),
                    newest: proxy.get_messages("", 1).await?.into_iter().next(),
                    picture: proxy.avatar().await.unwrap_or_default(),
                    draft: proxy.draft().await.unwrap_or_default(),
                };
                Ok::<_, zbus::Error>((proxy, summary))
            })
            .await
        };
        let Ok((proxy, summary)) = loaded else {
            return;
        };
        self.add_row(path, proxy, summary);
    }

    /// The row for a conversation, from what's known of it, kept current
    /// from then on.
    fn add_row(
        self: &Rc<Self>,
        path: OwnedObjectPath,
        proxy: ConversationProxy<'static>,
        summary: Summary,
    ) {
        let key = path.as_str().to_owned();
        if self.entries.borrow().contains_key(&key) {
            return;
        }
        let Summary {
            title,
            unread,
            last,
            pinned,
            muted,
            kind,
            newest,
            picture,
            draft,
        } = summary;
        let room = kind == "room";

        let avatar = adw::Avatar::new(40, Some(&title), true);
        set_avatar_image(&avatar, &picture);
        let name = gtk::Label::builder()
            .label(&title)
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["name"])
            .build();
        let flag = |icon: &str, tip: &str| {
            gtk::Image::builder()
                .icon_name(icon)
                .tooltip_text(tip)
                .pixel_size(12)
                .css_classes(["flag"])
                .build()
        };
        let mute = flag("notifications-disabled-symbolic", &gettext("Muted"));
        mute.set_visible(muted == "always");
        let pin = flag("view-pin-symbolic", &gettext("Pinned"));
        pin.set_visible(pinned);
        let time = gtk::Label::builder()
            .label(crate::timefmt::short(last))
            .css_classes(["time", "dim-label"])
            .build();
        let top = gtk::Box::builder().spacing(6).build();
        top.append(&name);
        top.append(&mute);
        top.append(&pin);
        top.append(&time);

        let preview_text = newest
            .as_ref()
            .map(|m| preview(m, room))
            .unwrap_or_default();
        let preview_label = gtk::Label::builder()
            .label(&preview_text)
            .use_markup(true)
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .single_line_mode(true)
            .css_classes(["preview"])
            .build();
        let badge = gtk::Label::builder()
            .css_classes(["unread-badge"])
            .valign(gtk::Align::Center)
            .build();
        // Crossfading, and as tall as the preview, so the row never jumps.
        let preview_stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .hexpand(true)
            .build();
        preview_stack.add_named(&preview_label, Some("preview"));
        let dots = crate::chat::typing_dots();
        dots.set_halign(gtk::Align::Start);
        dots.add_css_class("typing");
        dots.set_tooltip_text(Some(&gettext("Typing…")));
        preview_stack.add_named(&dots, Some("typing"));
        let bottom = gtk::Box::builder().spacing(6).build();
        bottom.append(&preview_stack);
        bottom.append(&badge);

        let text = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(2)
            .valign(gtk::Align::Center)
            .hexpand(true)
            .build();
        text.append(&top);
        text.append(&bottom);
        let content = gtk::Box::builder()
            .spacing(10)
            .css_classes(["conversation-row"])
            .build();
        content.append(&avatar);
        content.append(&text);
        let row = gtk::ListBoxRow::builder()
            .child(&content)
            .activatable(true)
            .name(key.as_str())
            .build();
        set_unread(&badge, &row, unread);
        let account = key.split("/conversation/").next().unwrap_or("").to_owned();
        self.list.append(&row);
        self.entries.borrow_mut().insert(
            key.clone(),
            Entry {
                account,
                proxy: proxy.clone(),
                row: row.clone(),
                name,
                time,
                preview: preview_label,
                preview_stack,
                pin,
                mute,
                badge,
                avatar,
                last_activity: last,
                pinned,
                preview_text,
                draft,
                typing: false,
                newest,
                unread,
            },
        );
        if let Some(entry) = self.entries.borrow().get(&key) {
            entry
                .preview
                .set_markup(&shown_preview(entry, self.on_screen(&key)));
        }
        store_sort_keys(&row, last, pinned);
        store_sort_name(&row, &title);
        self.list.invalidate_sort();
        self.refilter();

        // Follow new messages, unread count, title, picture and flags.
        let events = {
            let proxy = proxy.clone();
            client::forward(move || async move {
                let added = proxy.receive_message_added().await.ok()?;
                let changed = proxy.receive_message_changed().await.ok()?;
                let unread = proxy.receive_unread_changed().await;
                let title = proxy.receive_title_changed().await;
                let last = proxy.receive_last_activity_changed().await;
                let picture = proxy.receive_avatar_changed().await;
                let pinned = proxy.receive_pinned_changed().await;
                let muted = proxy.receive_muted_changed().await;
                let typing = proxy.receive_peer_state_changed().await;
                let draft = proxy.receive_draft_changed().await;
                Some(futures_util::stream::select_all([
                    pinned
                        .filter_map(|c| async move { c.get().await.ok().map(RowEvent::Pinned) })
                        .boxed(),
                    muted
                        .filter_map(|c| async move { c.get().await.ok().map(RowEvent::Muted) })
                        .boxed(),
                    typing
                        .filter_map(|c| async move { c.get().await.ok().map(RowEvent::Typing) })
                        .boxed(),
                    draft
                        .filter_map(|c| async move { c.get().await.ok().map(RowEvent::Draft) })
                        .boxed(),
                    picture
                        .filter_map(|c| async move { c.get().await.ok().map(RowEvent::Avatar) })
                        .boxed(),
                    added
                        .filter_map(|s| async move {
                            s.args()
                                .ok()
                                .map(|a| RowEvent::Message(a.message().clone()))
                        })
                        .boxed(),
                    changed
                        .filter_map(|s| async move {
                            s.args()
                                .ok()
                                .map(|a| RowEvent::Changed(a.id().to_string(), a.changes().clone()))
                        })
                        .boxed(),
                    unread
                        .filter_map(|c| async move { c.get().await.ok().map(RowEvent::Unread) })
                        .boxed(),
                    title
                        .filter_map(|c| async move { c.get().await.ok().map(RowEvent::Title) })
                        .boxed(),
                    last.filter_map(|c| async move { c.get().await.ok().map(RowEvent::Activity) })
                        .boxed(),
                ]))
            })
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(event) = events.recv().await {
                let Some(this) = weak.upgrade() else { break };
                this.row_event(&key, event, room);
            }
        });
    }

    fn row_event(&self, key: &str, event: RowEvent, room: bool) {
        let mut entries = self.entries.borrow_mut();
        let Some(entry) = entries.get_mut(key) else {
            return;
        };
        match event {
            RowEvent::Message(m) => {
                entry.preview_text = preview(&m, room);
                entry
                    .preview
                    .set_markup(&shown_preview(entry, self.on_screen(key)));
                entry.typing = false;
                entry.preview_stack.set_visible_child_name("preview");
                entry.newest = Some(m);
            }
            // Only the newest message shows here.
            RowEvent::Changed(id, changes) => {
                let Some(newest) = entry.newest.as_mut() else {
                    return;
                };
                if text(newest, "id") != id {
                    return;
                }
                newest.extend(changes);
                entry.preview_text = preview(newest, room);
                entry
                    .preview
                    .set_markup(&shown_preview(entry, self.on_screen(key)));
            }
            RowEvent::Draft(draft) => {
                entry.draft = draft;
                entry
                    .preview
                    .set_markup(&shown_preview(entry, self.on_screen(key)));
            }
            RowEvent::Typing(state) => {
                entry.typing = state == "composing";
                let dots = entry.typing && !self.on_screen(key);
                entry
                    .preview_stack
                    .set_visible_child_name(if dots { "typing" } else { "preview" });
            }
            RowEvent::Unread(n) => {
                entry.unread = n;
                if n > 0 && self.reading(key) {
                    // On screen right now: read, so never shown as new.
                    let proxy = entry.proxy.clone();
                    glib::spawn_future_local(async move {
                        let _ = run(async move { proxy.mark_read().await }).await;
                    });
                    set_unread(&entry.badge, &entry.row, 0);
                } else {
                    set_unread(&entry.badge, &entry.row, n);
                }
                drop(entries);
                self.refilter();
            }
            RowEvent::Title(t) => {
                entry.name.set_label(&t);
                entry.avatar.set_text(Some(&t));
                store_sort_name(&entry.row, &t);
            }
            RowEvent::Avatar(path) => set_avatar_image(&entry.avatar, &path),
            RowEvent::Muted(m) => entry.mute.set_visible(m == "always"),
            RowEvent::Pinned(p) => {
                entry.pinned = p;
                entry.pin.set_visible(p);
                store_sort_keys(&entry.row, entry.last_activity, p);
                drop(entries);
                self.list.invalidate_sort();
                self.refilter();
            }
            RowEvent::Activity(t) => {
                entry.last_activity = t;
                entry.time.set_label(&crate::timefmt::short(t));
                store_sort_keys(&entry.row, t, entry.pinned);
                drop(entries);
                self.list.invalidate_sort();
            }
        }
    }

    fn remove_conversation(&self, key: &str) {
        // Not in the condition, which would hold on to the list while the
        // row goes (as Spoon found).
        let entry = self.entries.borrow_mut().remove(key);
        if let Some(entry) = entry {
            self.list.remove(&entry.row);
        }
        let was_open = self.open.borrow().as_ref().is_some_and(|(k, _)| k == key);
        if was_open {
            self.open.borrow_mut().take();
            self.report_viewing();
            self.split.set_content(Some(&self.placeholder));
            self.split.set_show_content(false);
        }
        self.update_sidebar();
    }

    fn update_sidebar(&self) {
        if !self.loaded.get() {
            return;
        }
        let name = if self.accounts.borrow().is_empty() {
            "welcome"
        } else if self.entries.borrow().is_empty() {
            "empty"
        } else if !self.entries.borrow().iter().any(|(k, e)| self.listed(k, e)) {
            "nothing"
        } else {
            "list"
        };
        if self.sidebar_stack.visible_child_name().as_deref() != Some("unreachable") {
            self.sidebar_stack.set_visible_child_name(name);
        }
    }

    /// The menu in the list's title: which chats, and with more than one
    /// account, whose.
    fn install_filters(self: &Rc<Self>) {
        let kind = gtk::gio::SimpleAction::new_stateful(
            "kind",
            Some(glib::VariantTy::STRING),
            &Kind::default().id().to_variant(),
        );
        let weak = Rc::downgrade(self);
        kind.connect_activate(move |action, id| {
            let id = id.and_then(|i| i.get::<String>()).unwrap_or_default();
            let kind = Kind::ALL.into_iter().find(|k| k.id() == id);
            if let (Some(this), Some(kind)) = (weak.upgrade(), kind) {
                action.set_state(&id.to_variant());
                this.kind.set(kind);
                this.show_filters();
            }
        });
        self.window.add_action(&kind);
        let account = gtk::gio::SimpleAction::new_stateful(
            "account",
            Some(glib::VariantTy::STRING),
            &"".to_variant(),
        );
        let weak = Rc::downgrade(self);
        account.connect_activate(move |action, path| {
            let path = path.and_then(|p| p.get::<String>()).unwrap_or_default();
            if let Some(this) = weak.upgrade() {
                action.set_state(&path.to_variant());
                this.only_account.replace(path);
                this.show_filters();
            }
        });
        self.window.add_action(&account);
        let weak = Rc::downgrade(self);
        self.list.set_filter_func(move |row| {
            let Some(this) = weak.upgrade() else {
                return true;
            };
            let Ok(entries) = this.entries.try_borrow() else {
                return true;
            };
            let key = row.widget_name();
            entries
                .get(key.as_str())
                .is_none_or(|e| this.listed(key.as_str(), e))
        });
        self.show_filters();
    }

    /// Updates the menu and the title, then the list.
    fn show_filters(&self) {
        let accounts = self.accounts.borrow();
        let chosen = self.only_account.borrow().clone();
        let account = accounts.iter().find(|a| a.path.as_str() == chosen);
        if account.is_none() && !chosen.is_empty() {
            // Gone, or only one left: all of them again.
            self.only_account.take();
            if let Some(action) = self.window.lookup_action("account") {
                action.change_state(&"".to_variant());
            }
        }
        let menu = gtk::gio::Menu::new();
        let kinds = gtk::gio::Menu::new();
        for kind in Kind::ALL {
            let item = gtk::gio::MenuItem::new(Some(&kind.name()), None);
            item.set_action_and_target_value(Some("win.kind"), Some(&kind.id().to_variant()));
            kinds.append_item(&item);
        }
        menu.append_section(None, &kinds);
        if accounts.len() > 1 {
            let section = gtk::gio::Menu::new();
            let item = |name: &str, path: &str| {
                let item = gtk::gio::MenuItem::new(Some(&name.replace('_', "__")), None);
                item.set_action_and_target_value(Some("win.account"), Some(&path.to_variant()));
                section.append_item(&item);
            };
            item(&gettext("All Accounts"), "");
            for a in accounts.iter() {
                item(&a.jid, a.path.as_str());
            }
            menu.append_section(Some(&gettext("Accounts")), &section);
        }
        self.filter_menu.set_menu_model(Some(&menu));
        let kind = self.kind.get();
        self.filter_label.set_label(&match account {
            None => kind.name(),
            Some(a) if kind == Kind::All => a.jid.clone(),
            // Translators: which chats the list shows, from which account.
            Some(a) => fill(
                &gettext("{chats} · {account}"),
                &[("chats", &kind.name()), ("account", &a.jid)],
            ),
        });
        drop(accounts);
        self.refilter();
    }

    /// Whether the list shows a conversation: among the chats chosen, or
    /// open and on screen (it stays while it's read).
    fn listed(&self, key: &str, entry: &Entry) -> bool {
        let only = self.only_account.borrow();
        (only.is_empty() || entry.account == *only)
            && (self.kind.get().has(entry) || self.on_screen(key))
    }

    /// Looks again which chats the list shows.
    fn refilter(&self) {
        let (icon, title) = match self.kind.get() {
            Kind::Unread => ("object-select-symbolic", gettext("No Unread Chats")),
            Kind::Pinned => ("view-pin-symbolic", gettext("No Pinned Chats")),
            Kind::All => ("chat-message-new-symbolic", gettext("No Chats")),
        };
        self.nothing.set_icon_name(Some(icon));
        self.nothing.set_title(&title);
        self.nothing.set_description(
            (self.kind.get() == Kind::All)
                .then(|| gettext("Start one with the + button."))
                .as_deref(),
        );
        self.list.invalidate_filter();
        self.update_sidebar();
    }

    /// Shows a conversation (from the list, a notification or a new chat).
    pub fn open_conversation(self: &Rc<Self>, path: &str) {
        let Some((proxy, account)) = self
            .entries
            .borrow()
            .get(path)
            .map(|e| (e.proxy.clone(), e.account.clone()))
        else {
            // It may not be listed yet (just created); try again shortly.
            let (weak, path) = (Rc::downgrade(self), path.to_owned());
            glib::spawn_future_local(async move {
                let Some(this) = weak.upgrade() else { return };
                if let Ok(p) = OwnedObjectPath::try_from(path.clone()) {
                    this.add_conversation(p).await;
                }
                if this.entries.borrow().contains_key(&path) {
                    this.open_conversation(&path);
                }
            });
            return;
        };
        let jid = self
            .accounts
            .borrow()
            .iter()
            .find(|a| a.path.as_str() == account)
            .map(|a| a.jid.clone())
            .unwrap_or_default();
        // What was being written in the chat we leave stays with it.
        if let Some((_, old)) = self.open.borrow().as_ref() {
            old.save_draft();
        }
        let page = ChatPage::new(self, proxy, jid);
        page.set_narrow(self.split.is_collapsed());
        self.split.set_content(Some(&page.page));
        self.split.set_show_content(true);
        if let Some(entry) = self.entries.borrow().get(path) {
            self.list.select_row(Some(&entry.row));
        }
        *self.open.borrow_mut() = Some((path.to_owned(), page));
        self.show_call_bars();
        self.report_viewing();
        self.refilter();
    }
}

/// What a conversation's row shows.
pub struct Summary {
    title: String,
    unread: u32,
    last: i64,
    pinned: bool,
    muted: String,
    kind: String,
    newest: Option<Dict>,
    picture: String,
    draft: String,
}

impl Summary {
    /// From the daemon's ListConversations.
    fn from_dicts(d: &Dict, newest: Dict) -> Self {
        let num = |k: &str| d.get(k).and_then(|v| i64::try_from(v).ok());
        Self {
            title: text(d, "title"),
            unread: d
                .get("unread")
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(0),
            last: num("last-activity").unwrap_or(0),
            pinned: d
                .get("pinned")
                .and_then(|v| bool::try_from(v).ok())
                .unwrap_or(false),
            muted: text(d, "muted"),
            kind: text(d, "kind"),
            newest: (!newest.is_empty()).then_some(newest),
            picture: text(d, "avatar"),
            draft: text(d, "draft"),
        }
    }
}

enum RowEvent {
    Message(Dict),
    /// A message's id and what changed in it.
    Changed(String, Dict),
    Unread(u32),
    Title(String),
    Activity(i64),
    Avatar(String),
    Pinned(bool),
    Muted(String),
    Typing(String),
    Draft(String),
}

/// Shows a picture file in an avatar (or the initials when there's none).
pub fn set_avatar_image(avatar: &adw::Avatar, path: &str) {
    let texture = (!path.is_empty())
        .then(|| gtk::gdk::Texture::from_filename(path).ok())
        .flatten();
    avatar.set_custom_image(texture.as_ref());
}

fn text(dict: &Dict, key: &str) -> String {
    dict.get(key)
        .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
        .unwrap_or_default()
}

/// A row's line: the draft while there is one and the chat isn't on
/// screen, else the newest message.
fn shown_preview(entry: &Entry, on_screen: bool) -> String {
    let draft = entry
        .draft
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("");
    if draft.is_empty() || on_screen {
        return entry.preview_text.clone();
    }
    // In italics, as an unsent line (as in Spoon).
    format!(
        "<i><span weight=\"bold\">{}</span> {}</i>",
        glib::markup_escape_text(&gettext("Draft:")),
        glib::markup_escape_text(draft)
    )
}

/// The conversation list's line about the newest message, as Pango markup:
/// the first line of text, or what kind of file was shared, in italics.
fn preview(m: &Dict, room: bool) -> String {
    let esc = |s: &str| glib::markup_escape_text(s).to_string();
    let flag = |k: &str| {
        m.get(k)
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false)
    };
    let body = text(m, "body");
    let first_line = body.lines().next().unwrap_or("").to_owned();
    let is_link = first_line.starts_with("aesgcm://")
        || first_line.starts_with("https://")
        || first_line.starts_with("http://");
    // A file: one being sent (no link yet, only its state), an encrypted
    // file link, a link the daemon knows as a file, or a message that is
    // only a link to a picture, video or sound.
    let ext_of = |s: &str| {
        let path = s.split(['?', '#']).next().unwrap_or("");
        let last = path.rsplit('/').next().unwrap_or("");
        last.rsplit_once('.')
            .map(|(_, e)| e.to_lowercase())
            .unwrap_or_default()
    };
    let media_ext = |e: &str| {
        matches!(
            e,
            "jpg"
                | "jpeg"
                | "png"
                | "gif"
                | "webp"
                | "apng"
                | "heic"
                | "avif"
                | "mp4"
                | "webm"
                | "mkv"
                | "mov"
                | "ogg"
                | "opus"
                | "mp3"
                | "m4a"
                | "aac"
                | "wav"
        )
    };
    let only_a_link =
        is_link && !first_line.contains(char::is_whitespace) && body.lines().count() == 1;
    let is_file = !text(m, "file-state").is_empty()
        || first_line.starts_with("aesgcm://")
        || (is_link && !text(m, "file-name").is_empty())
        || (only_a_link && media_ext(&ext_of(&first_line)));
    let line = if flag("retracted") {
        format!("<i>{}</i>", esc(&gettext("Message deleted")))
    } else if text(m, "encryption") == "omemo-failed" {
        format!("<i>{}</i>", esc(&gettext("Encrypted message")))
    } else if let Some(hint) = m.get("spoiler").and_then(|v| <&str>::try_from(v).ok()) {
        format!("<i>{}</i>", esc(&crate::chat::spoiler_line(hint)))
    } else if is_file {
        let mime = text(m, "file-mime");
        let name = text(m, "file-name");
        let ext = if name.is_empty() {
            ext_of(&first_line)
        } else {
            ext_of(&name)
        };
        let ext = ext.as_str();
        let kind = if mime.starts_with("image/")
            || matches!(
                ext,
                "jpg" | "jpeg" | "png" | "gif" | "webp" | "apng" | "heic"
            ) {
            gettext("Image")
        } else if mime.starts_with("video/") || matches!(ext, "mp4" | "webm" | "mkv" | "mov") {
            gettext("Video")
        } else if mime.starts_with("audio/")
            || matches!(ext, "ogg" | "opus" | "mp3" | "m4a" | "aac" | "wav")
        {
            gettext("Audio")
        } else {
            gettext("File")
        };
        format!("<i>{}</i>", esc(&kind))
    } else if crate::styling::location_only(&body).is_some() {
        format!("<i>{}</i>", esc(&gettext("Location")))
    } else if let Some(action) = first_line.strip_prefix("/me ") {
        // "/me waves": who did it is the row's name or the prefix below.
        format!("<i>{}</i>", esc(action))
    } else {
        esc(&first_line)
    };
    if flag("outgoing") {
        fill(&gettext("Me: {message}"), &[("message", &line)])
    } else if room {
        let sender = text(m, "sender");
        let nick = sender.rsplit_once('/').map(|(_, n)| n).unwrap_or("");
        if nick.is_empty() {
            line
        } else {
            format!("{}: {line}", esc(nick))
        }
    } else {
        line
    }
}

fn set_unread(badge: &gtk::Label, row: &gtk::ListBoxRow, unread: u32) {
    badge.set_visible(unread > 0);
    badge.set_label(&unread.to_string());
    if unread > 0 {
        row.add_css_class("unread");
    } else {
        row.remove_css_class("unread");
    }
}

// Rows sort pinned first, then by last activity, newest first. The keys
// live on the row itself so the sort function needs no window access.
fn store_sort_keys(row: &gtk::ListBoxRow, last_activity: i64, pinned: bool) {
    unsafe {
        row.set_data("piopio-last", last_activity);
        row.set_data("piopio-pinned", pinned);
    }
}

fn sort_keys(row: &gtk::ListBoxRow) -> (bool, i64) {
    unsafe {
        let last = row
            .data::<i64>("piopio-last")
            .map(|p| *p.as_ref())
            .unwrap_or(0);
        let pinned = row
            .data::<bool>("piopio-pinned")
            .map(|p| *p.as_ref())
            .unwrap_or(false);
        (pinned, last)
    }
}

/// Pinned first, then the most recently active, then by name (as Dino).
fn sort_rows(a: &gtk::ListBoxRow, b: &gtk::ListBoxRow) -> gtk::Ordering {
    let (pa, la) = sort_keys(a);
    let (pb, lb) = sort_keys(b);
    (pb, lb)
        .cmp(&(pa, la))
        .then_with(|| sort_name(a).cmp(&sort_name(b)))
        .into()
}

fn store_sort_name(row: &gtk::ListBoxRow, name: &str) {
    unsafe {
        row.set_data("piopio-name", name.to_lowercase());
    }
}

fn sort_name(row: &gtk::ListBoxRow) -> String {
    unsafe {
        row.data::<String>("piopio-name")
            .map(|p| p.as_ref().clone())
            .unwrap_or_default()
    }
}
