//! One open conversation: its history and the box to write in.
//!
//! The send button is always there, attached to the box, so sending works
//! the same with an on-screen keyboard as with Enter; it turns red with an
//! open lock when messages would go out unencrypted. A message's menu (right click or long
//! press) replies, reacts, edits or deletes; Up in an empty box edits the
//! last message sent.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use adw::prelude::*;
use adw::{gdk, glib, gtk};
use futures_util::StreamExt;
use piopio_dbus::{ConversationProxy, Dict, RoomProxy};
use zbus::zvariant::{OwnedValue, Value};

use crate::client::{self, run};
use crate::i18n::{fill, gettext, ngettext};
use crate::window::Window;
use crate::{attach, capture};

const PAGE: u32 = 50;
/// The reactions offered in a message's menu.
const QUICK_REACTIONS: &[&str] = &["👍", "❤️", "😂", "😮", "😢", "🙏"];

type MenuAction = Box<dyn Fn(&Rc<ChatPage>)>;
/// The button back to the newest messages: how far from the bottom and the
/// side, and how far its count reaches from its middle (from where it
/// starts, rightward).
const TO_NEWEST_MARGIN: i32 = 12;
const TO_NEWEST_EDGE: i32 = 20;
const TO_NEWEST_INTO: i32 = 8;

/// Puts the count of new messages with its left edge a little right of the
/// button's middle, its width taking it rightward, and off the window's
/// edge.
fn place_count(count: &gtk::Label, button: &gtk::Button) {
    // Hidden, it measures nothing, and its own margin would be counted
    // again each time.
    if !count.is_visible() {
        return;
    }
    // What they ask for includes their margins.
    let width = |w: &gtk::Widget| {
        w.measure(gtk::Orientation::Horizontal, -1).1 - w.margin_start() - w.margin_end()
    };
    let left = TO_NEWEST_EDGE + width(button.upcast_ref()) / 2 - TO_NEWEST_INTO;
    count.set_margin_end((left - width(count.upcast_ref())).max(4));
}

/// How many things to do with a message go side by side in its menu.
const ACTIONS: i32 = 5;

/// How wide the conversation is with this much room: all of it up to 800
/// pixels, and in a wider window two thirds of it, in the middle (as Spoon
/// has it).
pub fn content_width(room: i32) -> i32 {
    const FULL_WIDTH: i32 = 800;
    room.min((room * 2 / 3).max(FULL_WIDTH))
}

/// The one typing in a chat with one person, to Typers.
const PEER: &str = "peer";

/// Three dots bouncing in turn (see style.css): the peer is typing.
pub fn typing_dots() -> gtk::Box {
    let dots = gtk::Box::builder()
        .spacing(4)
        .valign(gtk::Align::Center)
        .build();
    for nth in ["first", "second", "third"] {
        dots.append(
            &gtk::Box::builder()
                .valign(gtk::Align::Center)
                .css_classes(["typing-dot", nth])
                .build(),
        );
    }
    dots
}

/// What the composer is doing besides writing a new message.
#[derive(Clone, Default, PartialEq)]
enum Mode {
    #[default]
    New,
    /// Replying to the message with this id.
    Reply(String),
    /// Correcting our message with this id.
    Edit(String),
}

pub struct ChatPage {
    pub page: adw::NavigationPage,
    /// A call that rings, or goes on: here on a phone, where the
    /// sidebar's don't show.
    pub call_bars: crate::callbar::CallBars,
    proxy: ConversationProxy<'static>,
    window: std::rc::Weak<Window>,
    own_jid: String,
    send: gtk::Button,
    /// Shows whether messages go encrypted; its menu switches it.
    lock: gtk::MenuButton,
    lock_menu: gtk::Box,
    title: HeaderTitle,
    /// The account this conversation belongs to (its object path).
    account: String,
    /// Shown while the peer is blocked, with Unblock.
    blocked_banner: adw::Banner,
    composer: gtk::Widget,
    /// In the box's place once a group chat put us out, saying why.
    removed_bar: gtk::Box,
    /// Emoji to choose from, over the box.
    panel: Rc<crate::panel::Panel>,
    /// Someone has put the cursor in the box (since it was last empty):
    /// what's added goes there, otherwise at the end.
    cursor_placed: Cell<bool>,
    removed_label: gtk::Label,
    /// Under that, for someone removed (not banned).
    join_again: gtk::Button,
    /// Put out of the group chat: only what still works is offered.
    out: Cell<bool>,
    /// Each message's name and picture in a group chat, shown only on the
    /// first of a run.
    decorations: RefCell<HashMap<String, (gtk::Label, adw::Avatar)>>,
    /// How far each person has read a group chat (see Room.Readers).
    readers: RefCell<Vec<(String, String, String, i64)>>,
    /// Where each message's readers go, down the right side.
    reader_slots: RefCell<HashMap<String, gtk::Box>>,
    /// The group chat, and whether we can remove others' messages there.
    room: RefCell<Option<RoomProxy<'static>>>,
    can_moderate: Cell<bool>,
    /// Who is in the group chat now, by nickname, but us.
    nicks: RefCell<Vec<String>>,
    /// Offers them after "@".
    completer: RefCell<Option<Rc<crate::complete::Completer>>>,
    /// People's pictures in a group chat, by nickname (Room.Pictures),
    /// and those loaded, by file.
    pictures: RefCell<HashMap<String, String>>,
    textures: RefCell<HashMap<String, gdk::Texture>>,
    /// What the peer's apps support; empty while unknown.
    peer_features: RefCell<Vec<String>>,
    /// Files that go with the next message, above the box.
    tray: Rc<attach::Tray>,
    attach: gtk::MenuButton,
    /// Who is in a group chat, and leaving or rejoining it.
    people: gtk::MenuButton,
    is_room: Cell<bool>,
    /// The call button (hidden in group chats).
    call_button: RefCell<Option<gtk::MenuButton>>,
    /// Who we are here: our JID, or room@service/nick in a group chat.
    me: RefCell<String>,
    messages: gtk::Box,
    scroller: gtk::ScrolledWindow,
    /// Back to the newest messages, when they're well out of sight, with how
    /// many came in meanwhile (as in Spoon).
    to_newest: gtk::Button,
    to_newest_count: gtk::Label,
    arrived: Cell<u32>,
    entry: Composer,
    /// Shown above the box while replying or editing.
    mode_bar: gtk::Box,
    mode_label: gtk::Label,
    mode: RefCell<Mode>,
    /// Whether the next message goes as a spoiler (XEP-0382), from the
    /// + menu; a line above the box says so.
    spoiler: gtk::gio::SimpleAction,
    /// What a spoiler is about, if the writer says.
    spoiler_subject: gtk::Entry,
    /// What adds a file or sends something else, which a spoiler can't
    /// carry.
    file_actions: RefCell<Vec<gtk::gio::SimpleAction>>,
    /// The draft as last kept by the daemon, and the pending save while
    /// typing; while restoring it, typing isn't announced.
    draft: RefCell<String>,
    draft_timer: RefCell<Option<glib::SourceId>>,
    restoring: Cell<bool>,
    /// Rows and their messages by message id, to update them in place.
    rows: RefCell<HashMap<String, (gtk::Box, Dict)>>,
    /// Names over replies' quotes, by the address they stand for, to
    /// follow the contact's name.
    reply_names: RefCell<Vec<(glib::WeakRef<gtk::Label>, String)>>,
    /// Spoilers opened here, by message id: they stay open when redrawn.
    opened: RefCell<HashSet<String>>,
    /// Each message's "replied to" badge, shown when a reply to it is in
    /// the loaded history; and those replies, oldest first.
    reply_badges: RefCell<HashMap<String, gtk::Button>>,
    replies: RefCell<HashMap<String, Vec<String>>>,
    oldest: RefCell<String>,
    /// Ends "typing" after a pause.
    typing_timer: RefCell<Option<glib::SourceId>>,
    /// Three bouncing dots at the end of the history while someone types.
    typing: crate::typing::TypingRow,
    /// Who, and who stopped a moment ago.
    typers: RefCell<crate::typing::Typers>,
    /// Lets go of those who stopped, unless their message comes first.
    typing_hold: RefCell<Option<glib::SourceId>>,
    /// Hides the dots if the peer never says they stopped.
    typing_expiry: RefCell<Option<glib::SourceId>>,
    /// Someone is typing (whether or not the dots are in sight).
    peer_typing: Cell<bool>,
    /// The next move to the end goes smoothly (a message taking the
    /// dots' place), and the move doing so.
    ease_next: Cell<bool>,
    easing: RefCell<Option<adw::TimedAnimation>>,
    /// Moves the history down while it eases up (see ease_up): a style for
    /// this chat's history only.
    ease_css: gtk::CssProvider,
    ease_class: String,
    loading: Cell<bool>,
    /// The view is at the end and follows new messages (see stick_to_end).
    stuck: Cell<bool>,
    /// Set while the view moves itself, so that isn't taken as the user's.
    following: Cell<bool>,
    at_start: Cell<bool>,
    /// Searching this conversation: the bar under the header, and what
    /// shows in place of the history while there's something to find.
    search_bar: gtk::SearchBar,
    search_entry: gtk::SearchEntry,
    content: gtk::Stack,
    results: gtk::ListBox,
    /// Counts searches, so a slow answer to an older one is dropped.
    search_serial: Cell<u32>,
    /// Pictures and videos shown, each with its thumbnail's size, sized
    /// again when the conversation's width changes; and that width.
    thumbs: RefCell<Vec<Thumb>>,
    width: Cell<i32>,
}

impl Drop for ChatPage {
    fn drop(&mut self) {
        // Its style for easing goes with it.
        if let Some(display) = gdk::Display::default() {
            gtk::style_context_remove_provider_for_display(&display, &self.ease_css);
        }
    }
}

impl ChatPage {
    pub fn new(
        window: &Rc<Window>,
        proxy: ConversationProxy<'static>,
        own_jid: String,
    ) -> Rc<Self> {
        let title = HeaderTitle::new();
        // Their picture and name open the conversation's details.
        {
            let click = gtk::GestureClick::new();
            let widget = title.widget.clone();
            click.connect_released(move |gesture, n, _, _| {
                if n == 1 {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                    let _ = widget.activate_action("chat.details", None);
                }
            });
            title.widget.add_controller(click);
            title.widget.set_cursor_from_name(Some("pointer"));
            title
                .widget
                .set_tooltip_text(Some(&gettext("Conversation Details")));
        }
        let people = gtk::MenuButton::builder()
            .icon_name("system-users-symbolic")
            .tooltip_text(gettext("Occupants"))
            .visible(false)
            .build();
        // Picture, name and address at the start, left-aligned.
        let header = adw::HeaderBar::builder().show_title(false).build();
        header.pack_start(&title.widget);
        let menu = gtk::gio::Menu::new();
        menu.append(
            Some(&gettext("Conversation _Details…")),
            Some("chat.details"),
        );
        menu.append(Some(&gettext("_Delete Conversation…")), Some("chat.delete"));
        let more = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text(gettext("Conversation Menu"))
            .menu_model(&menu)
            .build();
        header.pack_end(&more);
        let search_button = gtk::ToggleButton::builder()
            .icon_name("system-search-symbolic")
            .tooltip_text(gettext("Search Conversation"))
            .build();
        header.pack_end(&search_button);
        // A Call menu (voice, video), shown once the peer's apps are known
        // to take calls; it offers only the kinds they support.
        let call = gtk::MenuButton::builder()
            .icon_name("call-start-symbolic")
            .tooltip_text(gettext("Call"))
            .visible(false)
            .build();
        header.pack_end(&call);
        header.pack_end(&people);

        // A plain box, as in Sanctum's Assist: a ListBox laid its rows out
        // taller than it measured them, so the newest spilled past the end
        // of the scroll range.
        let messages = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .valign(gtk::Align::End)
            .css_classes(["chat-history"])
            .build();
        // Always the last child of the history (see append).
        let typing = crate::typing::TypingRow::new();
        messages.append(&typing.widget);
        static CHATS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let ease_class = format!(
            "history-{}",
            CHATS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        messages.add_css_class(&ease_class);
        let ease_css = gtk::CssProvider::new();
        gtk::style_context_add_provider_for_display(
            &gdk::Display::default().expect("a display"),
            &ease_css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
        );
        let history_clamp = adw::Clamp::builder()
            .maximum_size(800)
            .tightening_threshold(800)
            .child(&messages)
            .build();
        let clamp = history_clamp.clone();
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&clamp)
            .build();
        // The history at its natural height: at its minimum, pictures
        // (which may shrink) got smaller as the box to write in grew,
        // instead of the history scrolling.
        if let Some(viewport) = scroller.child().and_downcast::<gtk::Viewport>() {
            viewport.set_vscroll_policy(gtk::ScrollablePolicy::Natural);
        }

        let mode_label = gtk::Label::builder()
            .hexpand(true)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["caption"])
            .build();
        let mode_cancel = gtk::Button::builder()
            .icon_name("window-close-symbolic")
            .tooltip_text(gettext("Cancel"))
            .css_classes(["flat", "circular"])
            .build();
        let mode_bar = gtk::Box::builder()
            .spacing(6)
            .margin_start(12)
            .margin_end(6)
            .margin_top(4)
            .visible(false)
            .css_classes(["composer-mode"])
            .build();
        mode_bar.append(&mode_label);
        mode_bar.append(&mode_cancel);
        let spoiler = gtk::gio::SimpleAction::new_stateful("spoiler", None, &false.to_variant());
        let spoiler_line = gtk::Box::builder()
            .spacing(6)
            .margin_start(12)
            .margin_end(6)
            .margin_top(4)
            .css_classes(["composer-mode"])
            .build();
        spoiler_line.append(
            &gtk::Label::builder()
                .label(gettext("Sending as a spoiler, hidden until opened"))
                .hexpand(true)
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .css_classes(["caption"])
                .build(),
        );
        let spoiler_cancel = gtk::Button::builder()
            .icon_name("window-close-symbolic")
            .tooltip_text(gettext("Don’t Send as a Spoiler"))
            .css_classes(["flat", "circular"])
            .build();
        spoiler_line.append(&spoiler_cancel);
        let spoiler_subject = gtk::Entry::builder()
            .placeholder_text(gettext("Optional spoiler subject"))
            .margin_start(8)
            .margin_end(8)
            .margin_top(4)
            .css_classes(["spoiler-subject"])
            .build();
        let spoiler_bar = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .visible(false)
            .build();
        spoiler_bar.append(&spoiler_line);
        spoiler_bar.append(&spoiler_subject);
        {
            let spoiler = spoiler.clone();
            spoiler_cancel.connect_clicked(move |_| spoiler.change_state(&false.to_variant()));
        }
        {
            let (bar, subject) = (spoiler_bar.clone(), spoiler_subject.clone());
            spoiler.connect_change_state(move |a, state| {
                if let Some(state) = state {
                    a.set_state(state);
                    let on = state.get::<bool>().unwrap_or(false);
                    bar.set_visible(on);
                    if !on {
                        subject.set_text("");
                    }
                }
            });
        }

        let entry = Composer::new();
        // One rounded box: Share on the left, then the text, the lock (and
        // its menu) and a round Send, which stay on the bottom line as the
        // text grows.
        let send = gtk::Button::builder()
            .icon_name("send-arrow-symbolic")
            .tooltip_text(gettext("Send"))
            .sensitive(false)
            .valign(gtk::Align::End)
            .css_classes(["suggested-action", "circular", "send"])
            .build();
        let lock_menu = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .css_classes(["encryption-menu"])
            .build();
        let lock = gtk::MenuButton::builder()
            .icon_name("padlock-closed-symbolic")
            .tooltip_text(gettext("Encrypted"))
            .direction(gtk::ArrowType::Up)
            .popover(
                &gtk::Popover::builder()
                    .child(&lock_menu)
                    .css_classes(["menu"])
                    .build(),
            )
            .valign(gtk::Align::End)
            .css_classes(["flat", "circular", "composer-button", "encryption", "on"])
            .build();
        // Photo and video only where there's a camera, audio only with a
        // microphone (filled in below).
        let attach_menu = gtk::gio::Menu::new();
        fill_attach_menu(&attach_menu, (false, false, true));
        let attach = gtk::MenuButton::builder()
            .icon_name("list-add-symbolic")
            .tooltip_text(gettext("Add"))
            .menu_model(&attach_menu)
            .direction(gtk::ArrowType::Up)
            .css_classes(["flat", "circular", "composer-button"])
            .valign(gtk::Align::End)
            .build();
        let line = gtk::Box::builder().spacing(2).build();
        // The + hugs the text after it.
        attach.add_css_class("add-button");
        line.append(&attach);
        line.append(&entry.widget);
        line.append(&lock);
        line.append(&send);
        // Over the text, in the box, files that go with it (as in Spoon).
        let tray = attach::Tray::new(window, proxy.inner().connection().clone());
        let unified = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .hexpand(true)
            .css_classes(["composer"])
            .build();
        unified.append(&tray.widget);
        unified.append(&line);
        let row = gtk::Box::builder()
            .margin_start(8)
            .margin_end(8)
            .margin_top(8)
            .margin_bottom(8)
            .build();
        row.append(&unified);
        let composer = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        composer.append(&mode_bar);
        composer.append(&spoiler_bar);
        composer.append(&tray.note);
        composer.append(&row);
        composer.append(&tray.compress);
        // The bar spans the conversation; the box in it stays readable.
        let clamp = adw::Clamp::builder()
            .maximum_size(800)
            .tightening_threshold(800)
            .child(&composer)
            .build();
        let composer_clamp = clamp.clone();
        let composer = gtk::Box::builder().css_classes(["composer-bar"]).build();
        clamp.set_hexpand(true);
        composer.append(&clamp);

        // In its place once a group chat has put us out: why, and for
        // someone removed (not banned), a way back in.
        let removed_label = gtk::Label::builder()
            .wrap(true)
            .justify(gtk::Justification::Center)
            .css_classes(["dim-label"])
            .build();
        let join_again = gtk::Button::builder()
            .label(gettext("_Join Again"))
            .use_underline(true)
            .halign(gtk::Align::Center)
            .css_classes(["pill", "suggested-action"])
            .visible(false)
            .build();
        let removed_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_top(18)
            .margin_bottom(18)
            .margin_start(12)
            .margin_end(12)
            .build();
        removed_box.append(&removed_label);
        removed_box.append(&join_again);
        let removed_bar = gtk::Box::builder()
            .css_classes(["composer-bar"])
            .visible(false)
            .build();
        removed_box.set_hexpand(true);
        removed_bar.append(&removed_box);

        let blocked_banner = adw::Banner::builder()
            .title(gettext(
                "You blocked this contact. Their messages don’t reach you.",
            ))
            .button_label(gettext("_Unblock"))
            .build();
        let view = adw::ToolbarView::builder()
            .top_bar_style(adw::ToolbarStyle::Raised)
            .build();
        let search_entry = gtk::SearchEntry::builder()
            .placeholder_text(gettext("Search Conversation"))
            .hexpand(true)
            .build();
        let search_clamp = adw::Clamp::builder()
            .maximum_size(500)
            .child(&search_entry)
            .build();
        let search_bar = gtk::SearchBar::builder()
            .child(&search_clamp)
            .show_close_button(false)
            .build();
        search_bar.connect_entry(&search_entry);
        search_button
            .bind_property("active", &search_bar, "search-mode-enabled")
            .bidirectional()
            .sync_create()
            .build();
        let results = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .valign(gtk::Align::Start)
            .margin_top(12)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .css_classes(["boxed-list"])
            .build();
        let results_clamp = adw::Clamp::builder()
            .maximum_size(800)
            .tightening_threshold(800)
            .child(&results)
            .build();
        let results_scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&results_clamp)
            .build();
        let nothing = adw::StatusPage::builder()
            .icon_name("system-search-symbolic")
            .title(gettext("No Results"))
            .description(gettext("Only messages on this device are searched"))
            .build();
        // The count sits on the button's lower right, its bottom in line
        // with the button's (see update_to_newest).
        let to_newest_count = gtk::Label::builder()
            .css_classes(["to-newest-count"])
            .halign(gtk::Align::End)
            .valign(gtk::Align::End)
            .margin_bottom(TO_NEWEST_MARGIN)
            .can_target(false)
            .visible(false)
            .build();
        let to_newest = gtk::Button::builder()
            .icon_name("go-bottom-symbolic")
            .tooltip_text(gettext("Newest Messages"))
            .css_classes(["circular", "osd", "to-newest"])
            .build();
        to_newest.set_halign(gtk::Align::End);
        to_newest.set_valign(gtk::Align::End);
        to_newest.set_margin_bottom(TO_NEWEST_MARGIN);
        to_newest.set_margin_end(TO_NEWEST_EDGE);
        to_newest.set_visible(false);
        let shown = gtk::Overlay::builder().child(&scroller).build();
        shown.add_overlay(&to_newest);
        shown.add_overlay(&to_newest_count);
        let content = gtk::Stack::new();
        content.add_named(&shown, Some("history"));
        content.add_named(&results_scroller, Some("results"));
        content.add_named(&nothing, Some("nothing"));
        content.set_visible_child_name("history");

        let call_bars = crate::callbar::CallBars::new();
        call_bars.widget.set_visible(false);
        view.add_top_bar(&header);
        view.add_top_bar(&call_bars.widget);
        view.add_top_bar(&search_bar);
        view.add_top_bar(&blocked_banner);
        // The box to write in goes under the history rather than in a
        // bottom bar: bars are window handles, so pressing or dragging in
        // the box could move or maximise the window instead of selecting.
        content.set_vexpand(true);
        let body = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        // Has no height, but tells the width: the conversation, the box and
        // the panel all take as much of it as Spoon's do.
        let ruler = gtk::DrawingArea::builder().hexpand(true).build();
        body.append(&ruler);
        // Emoji to choose from, sliding up over the conversation.
        let panel = crate::panel::Panel::new(&content);
        body.append(&panel.widget);
        {
            let clamps = [history_clamp, composer_clamp, results_clamp];
            let clamps = Rc::new(clamps);
            ruler.connect_resize(move |_, width, _| {
                let clamps = clamps.clone();
                // Not while things get their sizes.
                glib::idle_add_local_once(move || {
                    let wide = content_width(width);
                    for clamp in clamps.iter() {
                        if clamp.maximum_size() != wide {
                            clamp.set_maximum_size(wide);
                            clamp.set_tightening_threshold(wide);
                        }
                    }
                });
            });
        }
        body.append(&composer);
        body.append(&removed_bar);
        view.set_content(Some(&body));
        let page = adw::NavigationPage::new(&view, "Chat");

        let me = own_jid.clone();
        let account = proxy
            .inner()
            .path()
            .as_str()
            .rsplit_once("/conversation/")
            .map(|(a, _)| a.to_owned())
            .unwrap_or_default();
        let this = Rc::new(Self {
            page,
            call_bars,
            proxy: proxy.clone(),
            window: Rc::downgrade(window),
            own_jid,
            send: send.clone(),
            lock: lock.clone(),
            lock_menu: lock_menu.clone(),
            title: title.clone(),
            account,
            blocked_banner: blocked_banner.clone(),
            composer: composer.clone().upcast(),
            removed_bar,
            panel,
            cursor_placed: Cell::new(false),
            removed_label,
            join_again,
            out: Cell::new(false),
            decorations: RefCell::default(),
            readers: RefCell::default(),
            reader_slots: RefCell::default(),
            pictures: RefCell::default(),
            textures: RefCell::default(),
            nicks: RefCell::default(),
            completer: RefCell::default(),
            room: RefCell::default(),
            can_moderate: Cell::new(false),
            peer_features: RefCell::default(),
            tray: tray.clone(),
            attach: attach.clone(),
            people,
            is_room: Cell::new(false),
            me: RefCell::new(me),
            call_button: RefCell::default(),
            messages,
            scroller,
            to_newest,
            to_newest_count,
            arrived: Cell::new(0),
            entry: entry.clone(),
            mode_bar,
            spoiler,
            spoiler_subject,
            file_actions: RefCell::default(),
            mode_label,
            mode: RefCell::default(),
            draft: RefCell::default(),
            draft_timer: RefCell::default(),
            restoring: Cell::new(false),
            rows: RefCell::default(),
            reply_names: RefCell::default(),
            opened: RefCell::default(),
            reply_badges: RefCell::default(),
            replies: RefCell::default(),
            oldest: RefCell::default(),
            typing_timer: RefCell::default(),
            typing,
            typers: RefCell::default(),
            typing_hold: RefCell::default(),
            typing_expiry: RefCell::default(),
            peer_typing: Cell::new(false),
            ease_next: Cell::new(false),
            easing: RefCell::default(),
            ease_css,
            ease_class,
            loading: Cell::new(false),
            stuck: Cell::new(true),
            following: Cell::new(false),
            at_start: Cell::new(false),
            search_bar: search_bar.clone(),
            search_entry: search_entry.clone(),
            content,
            results: results.clone(),
            search_serial: Cell::new(0),
            thumbs: RefCell::default(),
            width: Cell::new(0),
        });
        this.install_to_newest();
        // Pictures take their room from the conversation's width.
        {
            let weak = Rc::downgrade(&this);
            this.scroller
                .hadjustment()
                .connect_page_size_notify(move |_| {
                    let weak = weak.clone();
                    // Once the history has its new width.
                    glib::idle_add_local_once(move || {
                        if let Some(this) = weak.upgrade() {
                            this.refit();
                        }
                    });
                });
        }
        this.connect_search();

        let weak = Rc::downgrade(&this);
        entry.connect_changed(move |text| {
            if let Some(this) = weak.upgrade()
                && !this.restoring.get()
            {
                this.typed(!text.is_empty());
                this.draft_soon();
            }
        });
        // Send only with something to send.
        let weak = Rc::downgrade(&this);
        entry.connect_changed(move |_| {
            if let Some(this) = weak.upgrade() {
                this.update_send();
            }
        });
        let weak = Rc::downgrade(&this);
        tray.connect_changed(move || {
            if let Some(this) = weak.upgrade() {
                this.update_send();
                this.update_spoiler();
            }
        });
        // What waited with the draft, once it's known whose chat this is.
        {
            let (weak, proxy) = (Rc::downgrade(&this), proxy.clone());
            glib::spawn_future_local(async move {
                if let Ok(peer) = run(async move { proxy.peer().await }).await
                    && let Some(this) = weak.upgrade()
                {
                    let own = this.own_jid.clone();
                    this.tray.open(&own, &peer);
                }
            });
        }
        this.restore_draft();
        let weak = Rc::downgrade(&this);
        let do_send = move || {
            if let Some(this) = weak.upgrade() {
                this.send();
            }
        };
        // Pasting a picture (raw image data, as from a screenshot) offers
        // to send it, as Dino does.
        let weak = Rc::downgrade(&this);
        // Copied files are offered as they are, and a moving picture keeps
        // its own format rather than becoming a still PNG.
        entry.view.connect_paste_clipboard(move |view| {
            let clipboard = view.clipboard();
            let formats = clipboard.formats();
            let files = formats.contains_type(gdk::FileList::static_type());
            let moving = ["image/gif", "image/webp", "image/apng"]
                .into_iter()
                .find(|m| formats.contain_mime_type(m));
            if !files && moving.is_none() && !formats.contains_type(gdk::Texture::static_type()) {
                return;
            }
            view.stop_signal_emission_by_name("paste-clipboard");
            let weak = weak.clone();
            glib::spawn_future_local(async move {
                if files
                    && let Ok(value) = clipboard
                        .read_value_future(gdk::FileList::static_type(), glib::Priority::DEFAULT)
                        .await
                    && let Ok(list) = value.get::<gdk::FileList>()
                {
                    let paths: Vec<_> = list.files().iter().filter_map(|f| f.path()).collect();
                    if !paths.is_empty()
                        && let Some(this) = weak.upgrade()
                    {
                        this.offer_files(paths);
                        return;
                    }
                }
                if let Some(mime) = moving
                    && let Some(bytes) = read_clipboard(&clipboard, mime).await
                    && let Some(this) = weak.upgrade()
                    && let Some(window) = this.window.upgrade()
                {
                    let _ = window;
                    let ext = mime.trim_start_matches("image/");
                    this.offer_bytes(bytes, ext);
                    return;
                }
                if let Ok(Some(texture)) = clipboard.read_texture_future().await
                    && let Some(this) = weak.upgrade()
                {
                    this.offer_image(texture);
                }
            });
        });
        // Files (or a picture, as from a browser) dropped on the
        // conversation offer to send them.
        let drop = gtk::DropTarget::new(glib::Type::INVALID, gdk::DragAction::COPY);
        drop.set_types(&[gdk::FileList::static_type(), gdk::Texture::static_type()]);
        let weak = Rc::downgrade(&this);
        drop.connect_drop(move |_, value, _, _| {
            let Some(this) = weak.upgrade() else {
                return false;
            };
            // Only where sharing files is possible at all.
            if !this.attach.is_visible() || !this.attach.is_sensitive() {
                return false;
            }
            if let Ok(list) = value.get::<gdk::FileList>() {
                let paths: Vec<std::path::PathBuf> =
                    list.files().iter().filter_map(|f| f.path()).collect();
                if paths.is_empty() {
                    return false;
                }
                this.offer_files(paths);
                return true;
            }
            if let Ok(texture) = value.get::<gdk::Texture>() {
                this.offer_image(texture);
                return true;
            }
            false
        });
        this.page.add_controller(drop);
        let weak = Rc::downgrade(&this);
        entry.connect_activate(
            move || weak.upgrade().is_some_and(|this| this.enter_new_line()),
            {
                let do_send = do_send.clone();
                move || do_send()
            },
        );
        send.connect_clicked(move |_| do_send());

        this.install_attach_actions();
        // Whether there's a camera and a microphone: looked at now, and
        // again whenever the menu opens (a webcam or headset plugged in
        // meanwhile). Audio stays when it can't be told.
        {
            let menu = attach_menu.clone();
            let shown: Rc<Cell<(bool, bool, bool)>> = Rc::new(Cell::new((false, false, true)));
            let weak = Rc::downgrade(&this);
            let check = move || {
                let (menu, shown) = (menu.clone(), shown.clone());
                let sends = !weak.upgrade().is_some_and(|this| this.enter_new_line());
                glib::spawn_future_local(async move {
                    let camera = capture::has_camera().await;
                    let microphone = capture::has_microphone().await != Some(false);
                    let now = (camera, microphone, sends);
                    if shown.get() != now {
                        shown.set(now);
                        fill_attach_menu(&menu, now);
                    }
                });
            };
            check();
            attach.connect_active_notify(move |b| {
                if b.is_active() {
                    check();
                }
            });
        }

        let weak = Rc::downgrade(&this);
        mode_cancel.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.set_mode(Mode::New);
            }
        });

        // Up in an empty box edits the last message we sent; Escape cancels.
        let keys = gtk::EventControllerKey::new();
        let weak = Rc::downgrade(&this);
        keys.connect_key_pressed(move |_, key, _, _| {
            let Some(this) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            match key {
                gdk::Key::Up
                    if this.entry.text().is_empty()
                        && this.peer_supports("urn:xmpp:message-correct:0") =>
                {
                    if let Some(id) = this.last_own_message() {
                        this.set_mode(Mode::Edit(id));
                        return glib::Propagation::Stop;
                    }
                }
                gdk::Key::Escape if *this.mode.borrow() != Mode::New => {
                    this.set_mode(Mode::New);
                    return glib::Propagation::Stop;
                }
                _ => {}
            }
            glib::Propagation::Proceed
        });
        entry.add_controller(keys);

        let weak = Rc::downgrade(&this);
        blocked_banner.connect_button_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.set_blocked(false);
            }
        });

        this.install_actions();
        let calls = gtk::gio::SimpleActionGroup::new();
        for (name, video) in [("voice", false), ("video", true)] {
            let action = gtk::gio::SimpleAction::new(name, None);
            let weak = Rc::downgrade(&this);
            action.connect_activate(move |_, _| {
                if let Some(this) = weak.upgrade() {
                    glib::spawn_future_local(async move { this.start_call(video).await });
                }
            });
            calls.add_action(&action);
        }
        this.page.insert_action_group("call", Some(&calls));
        this.call_button.replace(Some(call));

        // Load older messages when scrolled to the top.
        let weak = Rc::downgrade(&this);
        this.stick_to_end();
        this.scroller.connect_edge_reached(move |_, edge| {
            if edge == gtk::PositionType::Top
                && let Some(this) = weak.upgrade()
            {
                glib::spawn_future_local(async move { this.load_older().await });
            }
        });

        // Title, history, live updates.
        let weak = Rc::downgrade(&this);
        glib::spawn_future_local(async move {
            let Some(this) = weak.upgrade() else { return };
            let proxy = this.proxy.clone();
            if let Ok((name, peer, kind)) = run(async move {
                Ok::<_, zbus::Error>((
                    proxy.title().await?,
                    proxy.peer().await?,
                    proxy.kind().await?,
                ))
            })
            .await
            {
                title.set_title(&name);
                this.refresh_reply_names();
                let subtitle = if name == peer { "" } else { &peer };
                title.set_subtitle(subtitle);
                this.page.set_title(&name);
                if kind == "room" {
                    this.is_room.set(true);
                    this.setup_room().await;
                }
            }
            this.follow_encryption();
            this.follow_server_features();
            if !this.is_room.get() {
                this.follow_typing();
                this.follow_blocked();
                this.follow_peer_features();
            } else if let Some(b) = this.call_button.borrow().as_ref() {
                // A group call, which the room's server hosts.
                let menu = gtk::gio::Menu::new();
                menu.append(Some(&gettext("_Voice Call")), Some("call.voice"));
                menu.append(Some(&gettext("V_ideo Call")), Some("call.video"));
                b.set_menu_model(Some(&menu));
                b.set_visible(true);
            }
            this.load_pictures().await;
            this.load_older().await;
            this.scroll_to_end();
            let proxy = this.proxy.clone();
            let _ = run(async move { proxy.mark_read().await }).await;
            this.entry.grab_focus();
            this.follow();
        });
        this
    }

    fn follow(self: &Rc<Self>) {
        let events = {
            let proxy = self.proxy.clone();
            client::forward(move || async move {
                let added = proxy.receive_message_added().await.ok()?;
                let changed = proxy.receive_message_changed().await.ok()?;
                Some(futures_util::stream::select(
                    added.filter_map(|s| async move {
                        s.args()
                            .ok()
                            .map(|a| (true, String::new(), a.message().clone()))
                    }),
                    changed.filter_map(|s| async move {
                        s.args()
                            .ok()
                            .map(|a| (false, a.id().to_string(), a.changes().clone()))
                    }),
                ))
            })
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok((added, id, dict)) = events.recv().await {
                let Some(this) = weak.upgrade() else { break };
                if added {
                    // Followed by the view if it's at the end (see stick).
                    this.append(&dict);
                } else {
                    this.update(&id, dict);
                }
            }
        });
    }

    fn room_jid(&self) -> Result<String, ()> {
        self.proxy.cached_peer().ok().flatten().ok_or(())
    }

    /// The group chat parts: subject or state under the title, and the
    /// people popover with Leave or Join.
    async fn setup_room(self: &Rc<Self>) {
        let Ok(bus) = client::bus().await else { return };
        let path = self.proxy.inner().path().to_owned();
        let Ok(room) = run(async move { RoomProxy::builder(&bus).path(path)?.build().await }).await
        else {
            return;
        };
        self.follow_room_typing(&room);
        self.offer_names();
        self.room.replace(Some(room.clone()));
        self.follow_moderation(&room);
        self.follow_pictures(&room);
        self.follow_readers(&room);
        self.people.set_visible(true);
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        let leave = gtk::Button::builder()
            .label(gettext("Leave"))
            .css_classes(["destructive-action"])
            .build();
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_top(6)
            .margin_bottom(6)
            .margin_start(6)
            .margin_end(6)
            .width_request(240)
            .build();
        let heading = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(2)
            .build();
        heading.append(
            &gtk::Label::builder()
                .label(gettext("Occupants"))
                .css_classes(["heading"])
                .build(),
        );
        let online_now = gtk::Label::builder()
            .css_classes(["caption", "dim-label"])
            .build();
        heading.append(&online_now);
        content.append(&heading);
        content.append(
            &gtk::ScrolledWindow::builder()
                .child(&list)
                .propagate_natural_height(true)
                .max_content_height(360)
                .hscrollbar_policy(gtk::PolicyType::Never)
                .build(),
        );
        // Conversation Details at People.
        let all_members = gtk::Button::builder()
            .label(gettext("View People"))
            .css_classes(["flat"])
            .build();
        content.append(&all_members);
        {
            let weak = Rc::downgrade(self);
            all_members.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade()
                    && let Some(window) = this.window.upgrade()
                {
                    this.people.popdown();
                    crate::details::show_members(&window, &this);
                }
            });
        }
        content.append(&leave);
        self.people
            .set_popover(Some(&gtk::Popover::builder().child(&content).build()));

        let state: Rc<RefCell<String>> = Rc::default();
        {
            let (room, state, window) = (room.clone(), state.clone(), self.window.clone());
            leave.connect_clicked(move |_| {
                let (room, joined, window) =
                    (room.clone(), *state.borrow() == "joined", window.clone());
                glib::spawn_future_local(async move {
                    let result = run(async move {
                        if joined {
                            room.leave().await
                        } else {
                            room.join("", "").await
                        }
                    })
                    .await;
                    if let (Err(e), Some(w)) = (result, window.upgrade()) {
                        w.toast(&client::explain(&e));
                    }
                });
            });
        }

        {
            let (room, window) = (room.clone(), self.window.clone());
            self.join_again.connect_clicked(move |b| {
                b.set_sensitive(false);
                let (room, window, b) = (room.clone(), window.clone(), b.clone());
                glib::spawn_future_local(async move {
                    let result = run(async move { room.join("", "").await }).await;
                    b.set_sensitive(true);
                    if let (Err(e), Some(w)) = (result, window.upgrade()) {
                        w.toast(&client::explain(&e));
                    }
                });
            });
        }

        // Anything changing: redraw the subtitle, the list and the button.
        let events = {
            let room = room.clone();
            client::forward(move || async move {
                let occupants = room.receive_occupants_changed().await.ok()?;
                let state = room.receive_state_changed().await;
                let removed = room.receive_removed_changed().await;
                let subject = room.receive_subject_changed().await;
                let standing = room.receive_affiliation_changed().await;
                Some(
                    futures_util::stream::once(async {}).chain(futures_util::stream::select(
                        futures_util::stream::select(occupants.map(|_| ()), standing.map(|_| ())),
                        futures_util::stream::select(
                            futures_util::stream::select(state.map(|_| ()), removed.map(|_| ())),
                            subject.map(|_| ()),
                        ),
                    )),
                )
            })
        };
        let weak = Rc::downgrade(self);
        // Whether an ordinary member may read the member list: asked once.
        let members_shown: Rc<std::cell::Cell<Option<bool>>> = Rc::default();
        glib::spawn_future_local(async move {
            while events.recv().await.is_ok() {
                let Some(this) = weak.upgrade() else { break };
                let r = room.clone();
                let asked = members_shown.get();
                let Ok((now, subject, error, occupants, nick, standing, shown, removed)) =
                    run(async move {
                        let standing = r.affiliation().await.unwrap_or_default();
                        let manager = standing == "owner" || standing == "admin";
                        let joined = r.state().await? == "joined";
                        let shown = if manager {
                            Some(true)
                        } else if asked.is_none() && joined {
                            Some(r.get_members().await.is_ok())
                        } else {
                            asked
                        };
                        Ok::<_, zbus::Error>((
                            r.state().await?,
                            r.subject().await?,
                            r.error().await?,
                            r.get_occupants().await?,
                            r.nick().await?,
                            standing,
                            shown,
                            // An older daemon doesn't say.
                            r.removed().await.unwrap_or_default(),
                        ))
                    })
                    .await
                else {
                    continue;
                };
                this.nicks.replace(
                    occupants
                        .iter()
                        .map(|o| text(o, "nick"))
                        .filter(|n| !n.is_empty() && *n != nick)
                        .collect(),
                );
                if let Ok(room_jid) = this.room_jid() {
                    let me = format!("{room_jid}/{nick}");
                    // Known only now, or new: messages naming us stand out
                    // by it.
                    if *this.me.borrow() != me {
                        *this.me.borrow_mut() = me;
                        this.redraw();
                    }
                }
                this.title.set_subtitle(&match now.as_str() {
                    "joined" => subject.lines().next().unwrap_or("").to_owned(),
                    "joining" => gettext("Joining…"),
                    // Said in full where the box was.
                    "error" if !removed.is_empty() => String::new(),
                    "error" => error,
                    _ => gettext("You left this group chat"),
                });
                this.show_removed(if now == "error" { &removed } else { "" });
                leave.set_label(&if now == "joined" {
                    gettext("Leave")
                } else {
                    gettext("Join")
                });
                if now == "joined" {
                    leave.add_css_class("destructive-action");
                    leave.remove_css_class("suggested-action");
                } else {
                    leave.add_css_class("suggested-action");
                    leave.remove_css_class("destructive-action");
                }
                online_now.set_label(&fill(
                    &ngettext(
                        "{count} online now",
                        "{count} online now",
                        occupants.len() as u32,
                    ),
                    &[("count", &occupants.len().to_string())],
                ));
                if standing == "owner" || standing == "admin" {
                    members_shown.set(Some(true));
                } else if members_shown.get().is_none() && shown.is_some() {
                    members_shown.set(shown);
                }
                // The People page always opens; it lists everyone where the
                // room shows us its members.
                all_members.set_label(&if shown == Some(true) {
                    gettext("View All Members")
                } else {
                    gettext("View People")
                });
                while let Some(child) = list.first_child() {
                    list.remove(&child);
                }
                for o in &occupants {
                    let row = adw::ActionRow::builder()
                        .title(glib::markup_escape_text(&text(o, "nick")).as_str())
                        .subtitle(glib::markup_escape_text(&text(o, "jid")).as_str())
                        .build();
                    let role = text(o, "affiliation");
                    if role == "owner" || role == "admin" {
                        row.add_suffix(
                            &gtk::Label::builder()
                                .label(if role == "owner" {
                                    gettext("Owner")
                                } else {
                                    gettext("Admin")
                                })
                                .css_classes(["caption", "dim-label"])
                                .build(),
                        );
                    }
                    list.append(&row);
                }
                *state.borrow_mut() = now;
            }
        });
    }

    /// Once a group chat has put us out (`why`: kicked, banned, shutdown or
    /// membership), says so where the box was, with Join Again after a
    /// kick, and hides what can't work there now. Empty: back to normal.
    fn show_removed(self: &Rc<Self>, why: &str) {
        let out = !why.is_empty();
        if out {
            self.panel.close();
        }
        if out {
            self.removed_label.set_label(&match why {
                "kicked" => gettext("You were removed from this group chat"),
                "banned" => gettext("You were banned from this group chat"),
                "shutdown" => gettext("This group chat was shut down"),
                "membership" => gettext("You’re no longer a member of this group chat"),
                _ => gettext("You’re no longer in this group chat"),
            });
            if self.out.get() != out {
                self.set_mode(Mode::New);
            }
        }
        self.join_again.set_visible(why == "kicked");
        self.removed_bar.set_visible(out);
        self.composer.set_visible(!out);
        if let Some(b) = self.call_button.borrow().as_ref() {
            b.set_visible(!out);
        }
        self.out.set(out);
    }

    /// Calls the peer, or starts a group call in a room: through the
    /// account that owns this conversation.
    async fn start_call(self: &Rc<Self>, video: bool) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let path = self.proxy.inner().path().to_string();
        let account = path
            .rsplit_once("/conversation/")
            .map(|(a, _)| a.to_owned())
            .unwrap_or_default();
        let Some(info) = window
            .accounts
            .borrow()
            .iter()
            .find(|a| a.path.as_str() == account)
            .cloned()
        else {
            return;
        };
        let proxy = info.proxy.clone();
        let peer = self.proxy.clone();
        let room = self.is_room.get();
        let started = run(async move {
            let jid = peer.peer().await?;
            if room {
                proxy.start_group_call(&jid, video).await
            } else {
                proxy.start_call(&jid, video).await
            }
        })
        .await;
        match started {
            Ok(path) => window.calling(path),
            Err(e) => window.toast(&fill(
                &gettext("Couldn’t call: {error}"),
                &[("error", &client::explain(&e))],
            )),
        }
    }

    /// Whether the peer's apps support `feature`. Unknown (no answer yet,
    /// or a group chat) counts as yes, except for calls, which need it known.
    fn peer_supports(&self, feature: &str) -> bool {
        let features = self.peer_features.borrow();
        features.is_empty() || features.iter().any(|f| f == feature)
    }

    /// Call buttons for peers whose apps take Jingle calls (rung with
    /// XEP-0353), and whatever else depends on their features.
    fn follow_peer_features(self: &Rc<Self>) {
        let changes = {
            let proxy = self.proxy.clone();
            client::forward(move || async move {
                // Subscribed before reading, so no change slips between.
                let later = proxy.receive_peer_features_changed().await;
                let first = proxy.peer_features().await.unwrap_or_default();
                Some(
                    futures_util::stream::once(async move { first })
                        .chain(later.filter_map(|c| async move { c.get().await.ok() })),
                )
            })
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(features) = changes.recv().await {
                let Some(this) = weak.upgrade() else { break };
                let has = |f: &str| features.iter().any(|x| x == f);
                let rings = has("urn:xmpp:jingle-message:0") && has("urn:xmpp:jingle:1");
                let voice = rings && has("urn:xmpp:jingle:apps:rtp:audio");
                let video = rings && has("urn:xmpp:jingle:apps:rtp:video");
                if let Some(b) = this.call_button.borrow().as_ref() {
                    let menu = gtk::gio::Menu::new();
                    if voice {
                        menu.append(Some(&gettext("_Voice Call")), Some("call.voice"));
                    }
                    if video {
                        menu.append(Some(&gettext("V_ideo Call")), Some("call.video"));
                    }
                    b.set_menu_model(Some(&menu));
                    b.set_visible(voice || video);
                }
                *this.peer_features.borrow_mut() = features;
            }
        });
    }

    /// Hides Share a File when the server has no upload service.
    fn follow_server_features(self: &Rc<Self>) {
        let Some(account) = self.window.upgrade().and_then(|w| {
            w.accounts
                .borrow()
                .iter()
                .find(|a| a.path.as_str() == self.account)
                .map(|a| a.proxy.clone())
        }) else {
            return;
        };
        let changes = client::forward(move || async move {
            let later = account.receive_server_features_changed().await;
            let first = account.server_features().await.unwrap_or_default();
            Some(
                futures_util::stream::once(async move { first })
                    .chain(later.filter_map(|c| async move { c.get().await.ok() })),
            )
        });
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(features) = changes.recv().await {
                let Some(this) = weak.upgrade() else { break };
                // Unknown (empty) until the server answers: keep it.
                this.attach.set_visible(
                    features.is_empty() || features.iter().any(|f| f == "urn:xmpp:http:upload:0"),
                );
            }
        });
    }

    /// Details and delete, for the conversation menu.
    fn install_actions(self: &Rc<Self>) {
        let group = gtk::gio::SimpleActionGroup::new();
        let details = gtk::gio::SimpleAction::new("details", None);
        let delete = gtk::gio::SimpleAction::new("delete", None);
        {
            let weak = Rc::downgrade(self);
            details.connect_activate(move |_, _| {
                if let Some(this) = weak.upgrade()
                    && let Some(window) = this.window.upgrade()
                {
                    crate::details::show(&window, &this);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            delete.connect_activate(move |_, _| {
                if let Some(this) = weak.upgrade() {
                    this.confirm_delete();
                }
            });
        }
        group.add_action(&details);
        group.add_action(&delete);
        self.page.insert_action_group("chat", Some(&group));
    }

    pub fn proxy(&self) -> &ConversationProxy<'static> {
        &self.proxy
    }

    pub fn window(&self) -> Option<std::rc::Weak<Window>> {
        Some(self.window.clone())
    }

    pub fn account_path(&self) -> &str {
        &self.account
    }

    /// Blocks or unblocks the peer, through the account.
    pub fn set_blocked(self: &Rc<Self>, blocked: bool) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let Some(account) = window
            .accounts
            .borrow()
            .iter()
            .find(|a| a.path.as_str() == self.account)
            .map(|a| a.proxy.clone())
        else {
            return;
        };
        let Ok(peer) = self.room_jid() else { return };
        let w = Rc::downgrade(&window);
        glib::spawn_future_local(async move {
            let done = run(async move {
                if blocked {
                    account.block(&peer).await
                } else {
                    account.unblock(&peer).await
                }
            })
            .await;
            if let Err(e) = done
                && let Some(w) = w.upgrade()
            {
                w.toast(&client::explain(&e));
            }
        });
    }

    /// Shows the banner and turns off the box while the peer is blocked.
    fn follow_blocked(self: &Rc<Self>) {
        let changes = {
            let proxy = self.proxy.clone();
            client::forward(move || async move {
                let later = proxy.receive_blocked_changed().await;
                let first = proxy.blocked().await.unwrap_or(false);
                Some(
                    futures_util::stream::once(async move { first })
                        .chain(later.filter_map(|c| async move { c.get().await.ok() })),
                )
            })
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(blocked) = changes.recv().await {
                let Some(this) = weak.upgrade() else { break };
                this.blocked_banner.set_revealed(blocked);
                this.composer.set_sensitive(!blocked);
            }
        });
    }

    /// The peer's picture in the header, kept current with the name.
    async fn load_pictures(self: &Rc<Self>) {
        let proxy = self.proxy.clone();
        let picture = run(async move { proxy.avatar().await.unwrap_or_default() }).await;
        self.title
            .avatar
            .set_custom_image(texture(&picture).as_ref());
        let changes = {
            let proxy = self.proxy.clone();
            client::forward(move || async move {
                let picture = proxy.receive_avatar_changed().await;
                let title = proxy.receive_title_changed().await;
                Some(futures_util::stream::select(
                    picture.filter_map(|c| async move { c.get().await.ok().map(|p| (true, p)) }),
                    title.filter_map(|c| async move { c.get().await.ok().map(|t| (false, t)) }),
                ))
            })
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok((is_picture, value)) = changes.recv().await {
                let Some(this) = weak.upgrade() else { break };
                if is_picture {
                    this.title.avatar.set_custom_image(texture(&value).as_ref());
                } else {
                    this.title.set_title(&value);
                    this.page.set_title(&value);
                    this.refresh_reply_names();
                }
            }
        });
    }

    pub fn confirm_delete(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let room = self.is_room.get();
        let ask = adw::AlertDialog::new(
            Some(&if room {
                gettext("Leave and Delete Group Chat?")
            } else {
                gettext("Delete Conversation?")
            }),
            Some(&if room {
                gettext(
                    "You leave the group chat, it is removed from your other devices’ bookmarks, and its history is deleted from this computer.",
                )
            } else {
                gettext(
                    "Its history is deleted from this computer. It comes back if they write again.",
                )
            }),
        );
        ask.add_responses(&[
            ("cancel", &gettext("_Cancel")),
            ("delete", &gettext("_Delete")),
        ]);
        ask.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
        let proxy = self.proxy.clone();
        let w = Rc::downgrade(&window);
        ask.connect_response(None, move |_, response| {
            if response != "delete" {
                return;
            }
            let (proxy, w) = (proxy.clone(), w.clone());
            glib::spawn_future_local(async move {
                if let Err(e) = run(async move { proxy.delete().await }).await
                    && let Some(w) = w.upgrade()
                {
                    w.toast(&client::explain(&e));
                }
            });
        });
        ask.present(Some(&window.window));
    }

    /// Tells the peer (or the group chat) we're typing, and that we paused
    /// after 5 seconds.
    fn typed(self: &Rc<Self>, has_text: bool) {
        if let Some(timer) = self.typing_timer.borrow_mut().take() {
            timer.remove();
        }
        self.chat_state(if has_text { "composing" } else { "active" });
        if has_text {
            let weak = Rc::downgrade(self);
            let id = glib::timeout_add_seconds_local_once(5, move || {
                if let Some(this) = weak.upgrade() {
                    this.typing_timer.borrow_mut().take();
                    this.chat_state("paused");
                }
            });
            *self.typing_timer.borrow_mut() = Some(id);
        }
    }

    fn chat_state(&self, state: &'static str) {
        let proxy = self.proxy.clone();
        glib::spawn_future_local(async move {
            let _ = run(async move { proxy.set_chat_state(state).await }).await;
        });
    }

    /// Follows whether the peer is typing.
    fn follow_typing(self: &Rc<Self>) {
        let changes = {
            let proxy = self.proxy.clone();
            client::forward(move || async move {
                let later = proxy.receive_peer_state_changed().await;
                Some(later.filter_map(|c| async move { c.get().await.ok() }))
            })
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(state) = changes.recv().await {
                let Some(this) = weak.upgrade() else { break };
                let typing = if state == "composing" {
                    vec![PEER.to_owned()]
                } else {
                    Vec::new()
                };
                this.tell_typing(typing);
            }
        });
    }

    /// Follows who is typing in a group chat.
    fn follow_room_typing(self: &Rc<Self>, room: &RoomProxy<'static>) {
        let changes = {
            let room = room.clone();
            client::forward(move || async move {
                let now = room.typing().await.unwrap_or_default();
                let later = room.receive_typing_changed().await;
                Some(
                    futures_util::stream::once(async move { now })
                        .chain(later.filter_map(|c| async move { c.get().await.ok() })),
                )
            })
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(typing) = changes.recv().await {
                let Some(this) = weak.upgrade() else { break };
                this.tell_typing(typing);
            }
        });
    }

    /// Who is typing now, as the daemon says. Those who stopped stay a
    /// moment, for their message to take their place (see Typers).
    fn tell_typing(self: &Rc<Self>, typing: Vec<String>) {
        /// How long the dots stay without a word from the peer's app, which
        /// says "paused" after a few seconds without typing.
        const EXPIRY: std::time::Duration = std::time::Duration::from_secs(30);
        if let Some(timer) = self.typing_expiry.borrow_mut().take() {
            timer.remove();
        }
        let anyone = !typing.is_empty();
        self.typers
            .borrow_mut()
            .tell(typing, std::time::Instant::now());
        self.show_typing(true);
        if anyone {
            let weak = Rc::downgrade(self);
            let id = glib::timeout_add_local_once(EXPIRY, move || {
                if let Some(this) = weak.upgrade() {
                    this.typing_expiry.borrow_mut().take();
                    this.typers.borrow_mut().clear();
                    this.show_typing(true);
                }
            });
            *self.typing_expiry.borrow_mut() = Some(id);
        }
    }

    /// Shows the dots for those typing, or takes them away: sliding
    /// (`animate`), or at once when a message takes their place.
    fn show_typing(self: &Rc<Self>, animate: bool) {
        let wait = self.typers.borrow_mut().expire(std::time::Instant::now());
        if let Some(old) = self.typing_hold.borrow_mut().take() {
            old.remove();
        }
        if let Some(wait) = wait {
            let weak = Rc::downgrade(self);
            // A little more, to be past it.
            let wait = wait + std::time::Duration::from_millis(5);
            let id = glib::timeout_add_local_once(wait, move || {
                if let Some(this) = weak.upgrade() {
                    this.typing_hold.borrow_mut().take();
                    this.show_typing(true);
                }
            });
            *self.typing_hold.borrow_mut() = Some(id);
        }
        let ids = self.typers.borrow().ids();
        self.peer_typing.set(!ids.is_empty());
        self.update_header_typing();
        if ids.is_empty() {
            if animate {
                self.typing.close();
            } else {
                self.typing.give_way();
            }
            return;
        }
        let was = self.typing.is_shown();
        let names = if self.is_room.get() { ids } else { Vec::new() };
        self.typing
            .show(&names, self.typing_grouped(&names), &|n| self.picture_of(n));
        if !was && self.stuck.get() {
            self.scroll_to_end();
        }
    }

    /// Whether the dots go on from the last message: one person typing,
    /// whose message that was, a short while ago.
    fn typing_grouped(&self, names: &[String]) -> bool {
        const GAP_MS: i64 = 5 * 60 * 1000;
        let Some(last) = self.typing.widget.prev_sibling() else {
            return false;
        };
        let rows = self.rows.borrow();
        let Some((_, m)) = rows.get(last.widget_name().as_str()) else {
            return false;
        };
        if flag(m, "outgoing") || names.len() > 1 {
            return false;
        }
        let by = names.first().is_none_or(|n| self.typer_id(m) == *n);
        let at = m
            .get("timestamp")
            .and_then(|v| i64::try_from(v).ok())
            .unwrap_or(0);
        by && glib::DateTime::now_utc().is_ok_and(|now| now.to_unix() * 1000 - at < GAP_MS)
    }

    /// Who wrote a message, as Typers knows them: the nickname in a group
    /// chat, the peer in a chat with one person.
    fn typer_id(&self, m: &Dict) -> String {
        if self.is_room.get() {
            let sender = text(m, "sender");
            sender
                .split_once('/')
                .map(|(_, nick)| nick.to_owned())
                .unwrap_or(sender)
        } else {
            PEER.to_owned()
        }
    }

    /// Keeps the lock and its menu in step with Encryption (what new
    /// messages get) and EncryptionWanted (the setting).
    fn follow_encryption(self: &Rc<Self>) {
        let changes = {
            let proxy = self.proxy.clone();
            client::forward(move || async move {
                let encryption = proxy.receive_encryption_changed().await.map(|_| ());
                let wanted = proxy.receive_encryption_wanted_changed().await.map(|_| ());
                Some(
                    futures_util::stream::once(async {})
                        .chain(futures_util::stream::select(encryption, wanted))
                        .then(move |()| {
                            let proxy = proxy.clone();
                            async move {
                                (
                                    proxy.encryption().await.unwrap_or_default(),
                                    proxy.encryption_wanted().await.unwrap_or(true),
                                )
                            }
                        }),
                )
            })
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok((encryption, wanted)) = changes.recv().await {
                let Some(this) = weak.upgrade() else { break };
                let encrypted = encryption == "omemo" || encryption == "omemo2";
                this.show_encryption(encrypted, wanted);
            }
        });
    }

    fn show_encryption(self: &Rc<Self>, encrypted: bool, wanted: bool) {
        // Encrypted is the usual case: a quiet lock. Not encrypted: a red
        // open lock with an exclamation mark.
        if encrypted {
            self.lock.set_icon_name("padlock-closed-symbolic");
            self.lock.set_tooltip_text(Some(&gettext("Encrypted")));
            self.lock
                .set_css_classes(&["flat", "circular", "composer-button", "encryption", "on"]);
        } else {
            self.lock.set_icon_name(UNENCRYPTED_ICON);
            self.lock.set_tooltip_text(Some(&gettext("Not Encrypted")));
            self.lock.set_css_classes(&[
                "flat",
                "circular",
                "composer-button",
                "encryption",
                "off",
            ]);
        }
        while let Some(child) = self.lock_menu.first_child() {
            self.lock_menu.remove(&child);
        }
        if !encrypted && wanted {
            // Wanted but not possible: say why instead of offering a choice.
            let why = if self.is_room.get() {
                gettext(
                    "Only private group chats can be encrypted. Everyone in this one can read messages without a key.",
                )
            } else {
                gettext("Their apps don’t support OMEMO, so messages can’t be encrypted.")
            };
            let note = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .spacing(6)
                .margin_start(10)
                .margin_end(10)
                .margin_top(8)
                .margin_bottom(8)
                .width_request(240)
                .build();
            note.append(
                &gtk::Label::builder()
                    .label(gettext("Not Encrypted"))
                    .xalign(0.0)
                    .css_classes(["heading"])
                    .build(),
            );
            note.append(
                &gtk::Label::builder()
                    .label(why)
                    .xalign(0.0)
                    .wrap(true)
                    .max_width_chars(30)
                    .css_classes(["dim-label"])
                    .build(),
            );
            self.lock_menu.append(&note);
            return;
        }
        for (on, label, icon) in [
            (true, gettext("Encrypted"), "padlock-closed-symbolic"),
            (false, gettext("Not Encrypted"), UNENCRYPTED_ICON),
        ] {
            let content = gtk::Box::builder().spacing(10).build();
            let image = gtk::Image::from_icon_name(icon);
            if !on {
                image.add_css_class("error");
            }
            content.append(&image);
            content.append(
                &gtk::Label::builder()
                    .label(&label)
                    .xalign(0.0)
                    .hexpand(true)
                    .build(),
            );
            let check = gtk::Image::from_icon_name("object-select-symbolic");
            check.set_opacity(if on == wanted { 1.0 } else { 0.0 });
            content.append(&check);
            let item = gtk::Button::builder()
                .child(&content)
                .css_classes(["flat"])
                .build();
            let weak = Rc::downgrade(self);
            item.connect_clicked(move |_| {
                let Some(this) = weak.upgrade() else { return };
                this.lock.popdown();
                let proxy = this.proxy.clone();
                glib::spawn_future_local(async move {
                    let _ = run(async move { proxy.set_encryption_wanted(on).await }).await;
                });
            });
            self.lock_menu.append(&item);
        }
    }

    fn connect_search(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.search_entry.connect_search_changed(move |_| {
            if let Some(this) = weak.upgrade() {
                this.search();
            }
        });
        // Enter goes to the newest match.
        let weak = Rc::downgrade(self);
        self.search_entry.connect_activate(move |_| {
            if let Some(this) = weak.upgrade()
                && this.content.visible_child_name().as_deref() == Some("results")
                && let Some(row) = this.results.row_at_index(0)
            {
                this.found(row.widget_name().to_string());
            }
        });
        let weak = Rc::downgrade(self);
        self.results.connect_row_activated(move |_, row| {
            if let Some(this) = weak.upgrade() {
                this.found(row.widget_name().to_string());
            }
        });
        let weak = Rc::downgrade(self);
        self.search_bar
            .connect_search_mode_enabled_notify(move |bar| {
                let Some(this) = weak.upgrade() else { return };
                if bar.is_search_mode() {
                    this.search_entry.grab_focus();
                } else {
                    this.search_entry.set_text("");
                    this.content.set_visible_child_name("history");
                    // Not to a message, which would select its text.
                    this.entry.grab_focus();
                }
            });
        // Ctrl+F opens it from anywhere in the conversation.
        let shortcuts = gtk::ShortcutController::new();
        // Before the focused widget (a message's text, the box) sees it.
        shortcuts.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        shortcuts.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("<Control>f"),
            Some(gtk::CallbackAction::new(move |_, _| {
                if let Some(this) = weak.upgrade() {
                    this.search_bar.set_search_mode(true);
                    this.search_entry.grab_focus();
                }
                glib::Propagation::Stop
            })),
        ));
        self.page.add_controller(shortcuts);
    }

    /// Looks for what's in the search box; an empty box shows the history.
    fn search(self: &Rc<Self>) {
        let query = self.search_entry.text().trim().to_owned();
        let serial = self.search_serial.get().wrapping_add(1);
        self.search_serial.set(serial);
        if query.is_empty() {
            self.content.set_visible_child_name("history");
            return;
        }
        let proxy = self.proxy.clone();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let q = query.clone();
            let found = run(async move { proxy.search_messages(&q, 200).await }).await;
            let Some(this) = weak.upgrade() else { return };
            if this.search_serial.get() != serial {
                return;
            }
            let found = found.unwrap_or_default();
            while let Some(row) = this.results.row_at_index(0) {
                this.results.remove(&row);
            }
            let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
            for m in &found {
                this.results.append(&this.result_row(m, &words));
            }
            this.content.set_visible_child_name(if found.is_empty() {
                "nothing"
            } else {
                "results"
            });
        });
    }

    fn result_row(&self, m: &Dict, words: &[String]) -> adw::ActionRow {
        let who = if flag(m, "outgoing") {
            gettext("You")
        } else if self.is_room.get() {
            let sender = text(m, "sender");
            sender
                .split_once('/')
                .map(|(_, n)| n.to_owned())
                .unwrap_or(sender)
        } else {
            self.title.title.label().to_string()
        };
        let name = text(m, "file-name");
        let body = if let Some(hint) = m.get("spoiler").and_then(|v| <&str>::try_from(v).ok()) {
            spoiler_line(hint)
        } else if name.is_empty() {
            text(m, "body")
        } else {
            name
        };
        let row = adw::ActionRow::builder()
            .title(glib::markup_escape_text(&format!("{who} · {}", time_of(m))))
            .subtitle(highlighted(&snippet(&body, words), words))
            .subtitle_lines(3)
            .activatable(true)
            .css_classes(["search-result"])
            .build();
        row.set_widget_name(&text(m, "id"));
        row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        row
    }

    /// Closes the search and shows the message, loading older history
    /// until it's there.
    fn found(self: &Rc<Self>, id: String) {
        self.search_bar.set_search_mode(false);
        // Not following new messages to the end while going back.
        self.stuck.set(false);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            loop {
                let Some(this) = weak.upgrade() else { return };
                if this.rows.borrow().contains_key(&id) || this.at_start.get() {
                    break;
                }
                if this.loading.get() {
                    glib::timeout_future(std::time::Duration::from_millis(50)).await;
                } else {
                    this.load_older().await;
                }
            }
            // Once the loaded history is laid out; and again in case laying
            // out pictures moved it.
            for wait in [100, 300] {
                glib::timeout_future(std::time::Duration::from_millis(wait)).await;
                let Some(this) = weak.upgrade() else { return };
                this.scroll_to_message(&id, wait == 100);
            }
        });
    }

    fn scroll_to_message(self: &Rc<Self>, id: &str, light: bool) {
        let Some((row, _)) = self.rows.borrow().get(id).cloned() else {
            return;
        };
        let Some(top) = row.compute_point(&self.messages, &gtk::graphene::Point::zero()) else {
            return;
        };
        let adj = self.scroller.vadjustment();
        // A little above the middle, where the eye goes.
        let target = top.y() as f64 - (adj.page_size() - row.height() as f64) / 3.0;
        self.stuck.set(false);
        self.following.set(true);
        adj.set_value(target.clamp(0.0, adj.upper() - adj.page_size()));
        self.following.set(false);
        if !light {
            return;
        }
        row.add_css_class("found");
        glib::timeout_add_local_once(std::time::Duration::from_millis(1600), move || {
            row.remove_css_class("found");
        });
    }

    async fn load_older(self: &Rc<Self>) {
        if self.loading.get() || self.at_start.get() {
            return;
        }
        self.loading.set(true);
        let before = self.oldest.borrow().clone();
        let proxy = self.proxy.clone();
        let page = run(async move { proxy.get_messages(&before, PAGE).await }).await;
        if let Ok(page) = page {
            if (page.len() as u32) < PAGE {
                self.at_start.set(true);
            }
            if let Some(first) = page.first() {
                *self.oldest.borrow_mut() = text(first, "id");
            }
            // Prepend, keeping the view where it was.
            let adj = self.scroller.vadjustment();
            let from_bottom = adj.upper() - adj.value();
            for m in page.iter().rev() {
                let row = self.row(m);
                self.messages.prepend(&row);
            }
            self.regroup();
            let scroller = self.scroller.clone();
            glib::idle_add_local_once(move || {
                let adj = scroller.vadjustment();
                adj.set_value(adj.upper() - from_bottom);
            });
        }
        self.loading.set(false);
    }

    fn append(self: &Rc<Self>, m: &Dict) {
        // Counted on the way back to the newest, if they're out of sight.
        if !flag(m, "outgoing") && self.far_from_end() {
            self.arrived.set(self.arrived.get() + 1);
            self.update_to_newest();
        }
        let row = self.row(m);
        self.messages.append(&row);
        self.messages
            .reorder_child_after(&self.typing.widget, Some(&row));
        // Their message takes the dots' place, in the same turn: no frame
        // shows neither.
        if !flag(m, "outgoing") && self.typers.borrow_mut().wrote(&self.typer_id(m)) {
            let (bubble, width) = (self.typing.widget.height(), self.typing.widget.width());
            self.ease_next.set(true);
            self.show_typing(false);
            self.regroup();
            // All of it fits: nothing scrolls, the history just grows
            // upward. That comes in smoothly too.
            let adj = self.scroller.vadjustment();
            let taller = row.measure(gtk::Orientation::Vertical, width).1 - bubble;
            // (The range is at least a page: the history's own height
            // tells.)
            let tall = f64::from(self.messages.height());
            if taller > 0 && tall + f64::from(taller) <= adj.page_size() {
                self.ease_next.set(false);
                self.ease_up(taller);
            }
            return;
        }
        self.regroup();
    }

    /// The history, grown by `by` at the bottom, starts out where it was
    /// (that much lower, what's new below the edge) and moves up.
    fn ease_up(self: &Rc<Self>, by: i32) {
        let class = self.ease_class.clone();
        let css = self.ease_css.clone();
        let target = adw::CallbackAnimationTarget::new(move |lag| {
            let style = format!(".chat-history.{class} {{ margin-bottom: -{lag:.1}px; }}");
            #[cfg(feature = "gnome-51")]
            css.load_from_string(&style);
            #[cfg(not(feature = "gnome-51"))]
            css.load_from_data(&style);
        });
        let easing = adw::TimedAnimation::new(&self.messages, f64::from(by), 0.0, 200, target);
        easing.play();
        if let Some(old) = self.easing.replace(Some(easing)) {
            old.skip();
        }
    }

    /// Shows the picture and name only on the first message of a run: the
    /// same sender, each within five minutes of the one before.
    /// Who wrote a message, as the chat names them: our name, the
    /// contact's, or the nickname in a group chat.
    fn sender_name(&self, m: &Dict) -> String {
        if self.is_room.get() {
            let sender = if flag(m, "outgoing") {
                self.me.borrow().clone()
            } else {
                text(m, "sender")
            };
            return sender
                .split_once('/')
                .map(|(_, nick)| nick.to_owned())
                .unwrap_or(sender);
        }
        if flag(m, "outgoing") {
            let own = self.own_jid.split('@').next().unwrap_or(&self.own_jid);
            own.to_owned()
        } else {
            self.title.title.label().to_string()
        }
    }

    /// Whether a group chat message names us: our nickname as a whole word,
    /// in any case.
    fn mentions_us(&self, m: &Dict, body: &str) -> bool {
        // As the message says, if it does (XEP-0372).
        match text(m, "mentioned").as_str() {
            "us" => return true,
            "others" => return false,
            _ => {}
        }
        let me = self.me.borrow();
        let Some((_, nick)) = me.split_once('/') else {
            return false;
        };
        crate::styling::contains_word(body, nick)
    }

    /// The names to pick out in a group message: in ours, those it says it
    /// mentions, or if it says none, those here it names; in theirs, our
    /// own where it mentions us.
    fn marked_names(&self, m: &Dict, body: &str) -> Vec<String> {
        if !self.is_room.get() {
            return Vec::new();
        }
        if flag(m, "outgoing") {
            let said: Vec<String> = m
                .get("mentions")
                .and_then(|v| v.try_clone().ok())
                .and_then(|v| v.try_into().ok())
                .unwrap_or_default();
            if !said.is_empty() {
                return said;
            }
            return self
                .nicks
                .borrow()
                .iter()
                .filter(|n| crate::styling::contains_word(body, n))
                .cloned()
                .collect();
        }
        if self.mentions_us(m, body) {
            vec![self.own_nick()]
        } else {
            Vec::new()
        }
    }

    /// Who a reply answers, as the chat names them: gettext("You"), the contact's
    /// name, or the nickname in a group chat.
    fn reply_name(&self, sender: &str) -> String {
        let bare = sender.split('/').next().unwrap_or(sender);
        if self.is_room.get() {
            return sender
                .split_once('/')
                .map(|(_, nick)| nick.to_owned())
                .unwrap_or_else(|| sender.to_owned());
        }
        if bare == self.own_jid {
            gettext("You")
        } else {
            self.title.title.label().to_string()
        }
    }

    /// The names over replies' quotes again, after the contact's changed.
    fn refresh_reply_names(&self) {
        let mut names = self.reply_names.borrow_mut();
        names.retain(|(label, _)| label.upgrade().is_some());
        for (label, sender) in names.iter() {
            if let Some(label) = label.upgrade() {
                label.set_label(&self.reply_name(sender));
            }
        }
    }

    /// The loaded message an origin or server id refers to.
    fn by_reference(&self, reference: &str) -> Option<String> {
        self.rows.borrow().iter().find_map(|(id, (_, m))| {
            (text(m, "origin-id") == reference || text(m, "server-id") == reference)
                .then(|| id.clone())
        })
    }

    /// Shows the message a reply answers, loading older history until it's
    /// there.
    fn go_to_reference(self: &Rc<Self>, reference: String) {
        self.stuck.set(false);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let id = loop {
                let Some(this) = weak.upgrade() else { return };
                if let Some(id) = this.by_reference(&reference) {
                    break id;
                }
                if this.at_start.get() {
                    if let Some(window) = this.window.upgrade() {
                        window.toast(&gettext(
                            "The message replied to isn’t in this chat’s history",
                        ));
                    }
                    return;
                }
                if this.loading.get() {
                    glib::timeout_future(std::time::Duration::from_millis(50)).await;
                } else {
                    this.load_older().await;
                }
            };
            for wait in [100, 300] {
                glib::timeout_future(std::time::Duration::from_millis(wait)).await;
                let Some(this) = weak.upgrade() else { return };
                this.scroll_to_message(&id, wait == 100);
            }
        });
    }

    /// Shows the "replied to" badge on each message a loaded reply answers.
    fn update_reply_badges(&self) {
        let rows = self.rows.borrow();
        let mut by_reference: HashMap<String, String> = HashMap::new();
        for (id, (_, m)) in rows.iter() {
            for key in ["origin-id", "server-id"] {
                let reference = text(m, key);
                if !reference.is_empty() {
                    by_reference.insert(reference, id.clone());
                }
            }
        }
        let mut replies: HashMap<String, Vec<(i64, String)>> = HashMap::new();
        for (id, (_, m)) in rows.iter() {
            let reference = text(m, "reply-to");
            if reference.is_empty() || flag(m, "retracted") {
                continue;
            }
            if let Some(target) = by_reference.get(&reference) {
                let at = m
                    .get("timestamp")
                    .and_then(|v| i64::try_from(v).ok())
                    .unwrap_or(0);
                replies
                    .entry(target.clone())
                    .or_default()
                    .push((at, id.clone()));
            }
        }
        let replies: HashMap<String, Vec<String>> = replies
            .into_iter()
            .map(|(target, mut r)| {
                r.sort();
                (target, r.into_iter().map(|(_, id)| id).collect())
            })
            .collect();
        let mut badges = self.reply_badges.borrow_mut();
        badges.retain(|id, _| rows.contains_key(id));
        for (id, badge) in badges.iter() {
            let count = replies.get(id).map_or(0, Vec::len);
            badge.set_visible(count > 0);
            badge.set_tooltip_text(Some(&if count > 1 {
                gettext("Go to the First Reply")
            } else {
                gettext("Go to Reply")
            }));
        }
        *self.replies.borrow_mut() = replies;
    }

    fn regroup(&self) {
        const GAP_MS: i64 = 5 * 60 * 1000;
        let rows = self.rows.borrow();
        let decorations = self.decorations.borrow();
        let mut previous: Option<(String, i64)> = None;
        let mut child = self.messages.first_child();
        while let Some(widget) = child {
            child = widget.next_sibling();
            let id = widget.widget_name();
            let Some((_, m)) = rows.get(id.as_str()) else {
                continue;
            };
            let sender = if flag(m, "outgoing") {
                String::new()
            } else if self.is_room.get() {
                text(m, "sender")
            } else {
                // Any of the peer's devices.
                text(m, "sender").split('/').next().unwrap_or("").to_owned()
            };
            let at = m
                .get("timestamp")
                .and_then(|v| i64::try_from(v).ok())
                .unwrap_or(0);
            let first = previous
                .as_ref()
                .is_none_or(|(s, t)| *s != sender || at - t > GAP_MS);
            if let Some((label, picture)) = decorations.get(id.as_str()) {
                label.set_visible(first);
                // Its room kept, so the run's bubbles line up.
                picture.set_opacity(if first { 1.0 } else { 0.0 });
            }
            // Space above a run, none within it. Margins rather than CSS
            // padding: the list doesn't re-measure rows when a class
            // changes their padding, and they'd spill past their space.
            if let Some(line) = widget.first_child() {
                line.set_margin_top(if first { 6 } else { 0 });
            }
            previous = Some((sender, at));
        }
        drop((rows, decorations));
        self.update_reply_badges();
    }

    fn row(self: &Rc<Self>, m: &Dict) -> gtk::Box {
        let row = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .css_classes(["message-row"])
            .name(text(m, "id"))
            .build();
        set_child(&row, &self.message(m));
        self.rows
            .borrow_mut()
            .insert(text(m, "id"), (row.clone(), m.clone()));
        row
    }

    /// Applies a MessageChanged: merges the changes and redraws the bubble.
    /// Draws every message again (after a display preference changed).
    pub fn redraw(self: &Rc<Self>) {
        let rows: Vec<_> = self.rows.borrow().values().cloned().collect();
        for (row, m) in rows {
            set_child(&row, &self.message(&m));
        }
        self.regroup();
    }

    /// Whether a message's picture is hidden: by hand, or else by the Hide
    /// Images preference.
    fn picture_hidden(&self, m: &Dict) -> bool {
        match text(m, "file-hidden").as_str() {
            "hidden" => true,
            "shown" => false,
            _ => self.window.upgrade().is_some_and(|w| w.hide_images.get()),
        }
    }

    fn set_picture_hidden(self: &Rc<Self>, id: &str, hidden: bool) {
        let (proxy, id, window) = (self.proxy.clone(), id.to_owned(), self.window.clone());
        glib::spawn_future_local(async move {
            let result = run(async move { proxy.set_hidden(&id, hidden).await }).await;
            if let (Err(e), Some(w)) = (result, window.upgrade()) {
                w.toast(&client::explain(&e));
            }
        });
    }

    fn update(self: &Rc<Self>, id: &str, changes: Dict) {
        let found = self.rows.borrow().get(id).cloned();
        let Some((row, mut m)) = found else { return };
        for (k, v) in changes {
            m.insert(k, v);
        }
        set_child(&row, &self.message(&m));
        self.rows.borrow_mut().insert(id.to_owned(), (row, m));
        self.regroup();
    }

    /// A message with its menu beside it. Group chats also show the
    /// sender's picture and name (on the first message of a run), and who
    /// has read up to it; a chat with one person doesn't need to.
    fn message(self: &Rc<Self>, m: &Dict) -> gtk::Widget {
        let outgoing = flag(m, "outgoing");
        let column = self.bubble(m);
        let mut picture = None;
        if self.is_room.get() && !outgoing {
            let sender = text(m, "sender");
            let nick = sender
                .split_once('/')
                .map(|(_, n)| n.to_owned())
                .unwrap_or(sender);
            let label = gtk::Label::builder()
                .label(&nick)
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .css_classes(["message-sender"])
                .build();
            if let Some(column) = column.downcast_ref::<gtk::Box>() {
                column.prepend(&label);
            }
            let avatar = adw::Avatar::builder()
                .size(crate::typing::PICTURE)
                .text(&nick)
                .show_initials(true)
                .valign(gtk::Align::Start)
                .tooltip_text(&nick)
                .build();
            avatar.set_custom_image(self.picture_of(&nick).as_ref());
            self.decorations
                .borrow_mut()
                .insert(text(m, "id"), (label, avatar.clone()));
            picture = Some(avatar);
        }
        let line = gtk::Box::builder()
            .spacing(6)
            .halign(if outgoing {
                gtk::Align::End
            } else {
                gtk::Align::Start
            })
            .css_classes(["message", if outgoing { "outgoing" } else { "incoming" }])
            .build();
        // The message's menu, on the side away from the sender.
        let dots = gtk::Button::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text(gettext("Message Menu"))
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular", "message-menu"])
            .visible(!flag(m, "retracted") && text(m, "encryption") != "omemo-failed")
            .build();
        let (weak, id) = (Rc::downgrade(self), text(m, "id"));
        dots.connect_clicked(move |b| {
            if let Some(this) = weak.upgrade() {
                this.menu(b.upcast_ref(), &id, outgoing, None);
            }
        });
        if outgoing {
            line.append(&dots);
            line.append(&column);
        } else {
            if let Some(picture) = &picture {
                line.append(picture);
            }
            line.append(&column);
            line.append(&dots);
        }
        if !self.is_room.get() {
            return line.upcast();
        }
        // Who has read up to here, down the right side.
        let id = text(m, "id");
        let slot = gtk::Box::builder()
            .width_request(crate::readers::SIZE)
            .valign(gtk::Align::End)
            .build();
        // The room kept clear of the scrollbar goes around the slot: what a
        // widget asks for includes its margins, which would otherwise eat
        // into an empty slot and not a full one, and the messages wouldn't
        // line up.
        let place = gtk::Box::builder()
            .valign(gtk::Align::End)
            .css_classes(["readers-place"])
            .build();
        place.append(&slot);
        line.set_hexpand(true);
        let all = gtk::Box::builder().spacing(4).build();
        all.append(&line);
        all.append(&place);
        self.reader_slots.borrow_mut().insert(id.clone(), slot);
        self.fill_readers(&id);
        all.upcast()
    }

    /// Follows whether we can remove others' messages.
    fn follow_moderation(self: &Rc<Self>, room: &RoomProxy<'static>) {
        let changes = {
            let room = room.clone();
            client::forward(move || async move {
                // An older daemon doesn't say.
                let now = room.can_moderate().await.unwrap_or(false);
                let later = room.receive_can_moderate_changed().await;
                Some(
                    futures_util::stream::once(async move { now })
                        .chain(later.filter_map(|c| async move { c.get().await.ok() })),
                )
            })
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(can) = changes.recv().await {
                let Some(this) = weak.upgrade() else { break };
                this.can_moderate.set(can);
            }
        });
    }

    /// Offers people's names after "@" in the box: those who wrote last
    /// first, then everyone else here.
    fn offer_names(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        let people = Box::new(move || {
            let Some(this) = weak.upgrade() else {
                return Vec::new();
            };
            let me = this.own_nick();
            let mut names: Vec<String> = Vec::new();
            let rows = this.rows.borrow();
            let mut child = this.messages.last_child();
            while let Some(widget) = child {
                child = widget.prev_sibling();
                if let Some((_, m)) = rows.get(widget.widget_name().as_str())
                    && !flag(m, "outgoing")
                {
                    let nick = this.typer_id(m);
                    if nick != me && !names.contains(&nick) {
                        names.push(nick);
                    }
                }
                if names.len() >= 50 {
                    break;
                }
            }
            let mut rest: Vec<String> = this
                .nicks
                .borrow()
                .iter()
                .filter(|n| !names.contains(n))
                .cloned()
                .collect();
            rest.sort_by_key(|n| n.to_lowercase());
            names.extend(rest);
            names
        });
        let weak = Rc::downgrade(self);
        let picture = Box::new(move |nick: &str| weak.upgrade()?.picture_of(nick));
        let completer = crate::complete::Completer::new(&self.entry.view, people, picture);
        let c = Rc::downgrade(&completer);
        *self.entry.intercept.borrow_mut() =
            Some(Box::new(move |key| c.upgrade().is_some_and(|c| c.key(key))));
        self.completer.replace(Some(completer));
    }

    /// Our nickname in this group chat.
    fn own_nick(&self) -> String {
        let me = self.me.borrow();
        me.split_once('/')
            .map_or_else(String::new, |(_, n)| n.to_owned())
    }

    /// `nick`'s picture in this group chat, if known.
    fn picture_of(&self, nick: &str) -> Option<gdk::Texture> {
        let path = self.pictures.borrow().get(nick).cloned()?;
        if let Some(t) = self.textures.borrow().get(&path) {
            return Some(t.clone());
        }
        let t = texture(&path)?;
        self.textures.borrow_mut().insert(path, t.clone());
        Some(t)
    }

    /// Follows people's pictures in the group chat, and shows them where
    /// they already are.
    fn follow_pictures(self: &Rc<Self>, room: &RoomProxy<'static>) {
        let changes = {
            let room = room.clone();
            client::forward(move || async move {
                let now = room.pictures().await.unwrap_or_default();
                let later = room.receive_pictures_changed().await;
                Some(
                    futures_util::stream::once(async move { now })
                        .chain(later.filter_map(|c| async move { c.get().await.ok() })),
                )
            })
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(pictures) = changes.recv().await {
                let Some(this) = weak.upgrade() else { break };
                if *this.pictures.borrow() == pictures {
                    continue;
                }
                this.pictures.replace(pictures);
                let shown: Vec<adw::Avatar> = this
                    .decorations
                    .borrow()
                    .values()
                    .map(|(_, a)| a.clone())
                    .collect();
                for avatar in shown {
                    let nick = avatar.text().map(|t| t.to_string()).unwrap_or_default();
                    avatar.set_custom_image(this.picture_of(&nick).as_ref());
                }
                let ids: Vec<String> = this.reader_slots.borrow().keys().cloned().collect();
                for id in ids {
                    this.fill_readers(&id);
                }
                if this.typing.is_shown() {
                    this.show_typing(true);
                }
            }
        });
    }

    /// Follows how far each person has read the group chat.
    fn follow_readers(self: &Rc<Self>, room: &RoomProxy<'static>) {
        let changes = {
            let room = room.clone();
            client::forward(move || async move {
                let now = room.readers().await.unwrap_or_default();
                let later = room.receive_readers_changed().await;
                Some(
                    futures_util::stream::once(async move { now })
                        .chain(later.filter_map(|c| async move { c.get().await.ok() })),
                )
            })
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(readers) = changes.recv().await {
                let Some(this) = weak.upgrade() else { break };
                this.readers.replace(readers);
                let ids: Vec<String> = this.reader_slots.borrow().keys().cloned().collect();
                for id in ids {
                    this.fill_readers(&id);
                }
            }
        });
    }

    /// Puts the pictures of those who've read up to message `id` (and no
    /// further) beside it.
    fn fill_readers(self: &Rc<Self>, id: &str) {
        let Some(slot) = self.reader_slots.borrow().get(id).cloned() else {
            return;
        };
        while let Some(child) = slot.first_child() {
            slot.remove(&child);
        }
        let people: Vec<(String, i64)> = self
            .readers
            .borrow()
            .iter()
            .filter(|(_, _, message, _)| message == id)
            .map(|(_, name, _, at)| (name.clone(), *at))
            .collect();
        if !people.is_empty() {
            slot.append(&crate::readers::stack(&people, &|n| self.picture_of(n)));
        }
    }

    fn bubble(self: &Rc<Self>, m: &Dict) -> gtk::Widget {
        let id = text(m, "id");
        let outgoing = flag(m, "outgoing");
        let retracted = flag(m, "retracted");
        let encryption = text(m, "encryption");
        let undecryptable = encryption == "omemo-failed";

        let bubble = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(2)
            .css_classes(["bubble", if outgoing { "outgoing" } else { "incoming" }])
            .build();

        let reference = text(m, "reply-to");
        if !reference.is_empty() && !retracted {
            let sender = text(m, "reply-to-sender");
            let name = gtk::Label::builder()
                .label(self.reply_name(&sender))
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .css_classes(["caption-heading"])
                .build();
            self.reply_names
                .borrow_mut()
                .push((name.downgrade(), sender));
            let preview = gtk::Label::builder()
                .label(text(m, "reply-preview"))
                .xalign(0.0)
                .wrap(true)
                .wrap_mode(gtk::pango::WrapMode::WordChar)
                .lines(3)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .build();
            let quote = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .css_classes(["quote", "caption"])
                .tooltip_text(gettext("Go to Message"))
                .cursor(&gdk::Cursor::from_name("pointer", None).expect("a standard cursor"))
                .build();
            quote.append(&name);
            quote.append(&preview);
            let click = gtk::GestureClick::new();
            let weak = Rc::downgrade(self);
            click.connect_released(move |g, _, _, _| {
                g.set_state(gtk::EventSequenceState::Claimed);
                if let Some(this) = weak.upgrade() {
                    this.go_to_reference(reference.clone());
                }
            });
            quote.add_controller(click);
            bubble.append(&quote);
        }

        // A spoiler: what it says (and any file) behind a cover until
        // opened.
        let spoiler = m
            .get("spoiler")
            .and_then(|v| <&str>::try_from(v).ok())
            .filter(|_| !retracted && !undecryptable)
            .map(str::to_owned);
        let outer = bubble.clone();
        let bubble = if spoiler.is_some() {
            gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .spacing(2)
                .build()
        } else {
            outer.clone()
        };
        let (body_text, dimmed) = if retracted {
            (gettext("This message was deleted"), true)
        } else if undecryptable {
            (
                gettext("This message was encrypted for other devices and can’t be read here."),
                true,
            )
        } else {
            (text(m, "body"), false)
        };
        let file_state = text(m, "file-state");
        let has_file = !file_state.is_empty() && !retracted;
        if has_file {
            bubble.append(&self.attachment(m));
        }
        // A file's message is only its link: don't show that too.
        if !(has_file && (body_text.is_empty() || body_text == text(m, "file-url"))) {
            let label = |text: &str, markup: bool| {
                gtk::Label::builder()
                    .label(text)
                    .use_markup(markup)
                    .wrap(true)
                    .wrap_mode(gtk::pango::WrapMode::WordChar)
                    // A drag on the conversation always scrolls: text is
                    // selected from the menu's Select instead (as phones do).
                    .selectable(false)
                    .xalign(0.0)
                    .build()
            };
            if dimmed {
                let body = label(&body_text, false);
                body.add_css_class("undecryptable");
                bubble.append(&body);
            } else if let Some(place) = crate::styling::location_only(&body_text) {
                bubble.append(&location_card(&place, body_text.trim()));
            } else if let Some(count) = crate::styling::emoji_only(&body_text)
                && count <= 3
            {
                // A few emoji on their own: shown large.
                let body = label(&glib::markup_escape_text(body_text.trim()), true);
                body.add_css_class("emoji-only");
                bubble.append(&body);
            } else {
                // "/me waves": the sender's name in its place.
                let (action, shown) = match body_text.strip_prefix("/me ") {
                    Some(rest) => (Some(self.sender_name(m)), rest),
                    None => (None, body_text.as_str()),
                };
                // Quotes drawn as a reply's quote is, one bar per level.
                let mut runs = crate::styling::blocks(shown);
                if let Some(name) = action {
                    let name = format!("<b><i>{}</i></b>", glib::markup_escape_text(&name));
                    match runs.first_mut() {
                        Some((0, first)) => *first = format!("{name} {first}"),
                        _ => runs.insert(0, (0, name)),
                    }
                }
                let names = self.marked_names(m, &body_text);
                quote_tree(&bubble, &runs, 0, &|markup| {
                    crate::marks::marked(&label(markup, true), names.clone(), outgoing)
                });
            }
        }
        // Opened and closed by the eye across from the time, as a picture
        // is, or by clicking the cover.
        let spoiler_toggle = spoiler.as_ref().map(|hint| {
            let cover = spoiler_cover(hint);
            let toggle = gtk::Button::builder()
                .valign(gtk::Align::Center)
                .css_classes(["flat", "circular", "picture-toggle"])
                .build();
            let set_open: Rc<dyn Fn(bool)> = {
                let (weak, id) = (Rc::downgrade(self), id.clone());
                let (cover, content, toggle) = (cover.clone(), bubble.clone(), toggle.clone());
                Rc::new(move |open: bool| {
                    cover.set_visible(!open);
                    content.set_visible(open);
                    let label = if open {
                        gettext("Hide Spoiler")
                    } else {
                        gettext("Show Spoiler")
                    };
                    toggle.set_icon_name(if open {
                        "view-conceal-symbolic"
                    } else {
                        "view-reveal-symbolic"
                    });
                    toggle.set_tooltip_text(Some(&label));
                    toggle.update_property(&[gtk::accessible::Property::Label(&label)]);
                    if let Some(this) = weak.upgrade() {
                        let mut opened = this.opened.borrow_mut();
                        if open {
                            opened.insert(id.clone());
                        } else {
                            opened.remove(&id);
                        }
                    }
                })
            };
            let open = self.opened.borrow().contains(&id);
            set_open(open);
            {
                let set_open = set_open.clone();
                cover.connect_clicked(move |_| set_open(true));
            }
            {
                let content = bubble.clone();
                toggle.connect_clicked(move |_| set_open(!content.is_visible()));
            }
            outer.append(&cover);
            outer.append(&bubble);
            toggle
        });
        let bubble = outer;
        // In a group chat, a message naming us stands out.
        if self.is_room.get() && !outgoing && !dimmed && self.mentions_us(m, &body_text) {
            bubble.add_css_class("mention");
        }

        // Under their messages on the left, under ours on the right.
        let meta = gtk::Box::builder()
            .spacing(4)
            .halign(if outgoing {
                gtk::Align::End
            } else {
                gtk::Align::Start
            })
            .build();
        // Shown once a reply to this message is in the loaded history.
        let badge = gtk::Button::builder()
            .child(
                // Down and toward the reply: right under theirs, left
                // under ours.
                &gtk::Image::builder()
                    .icon_name(if outgoing {
                        "replied-ours-symbolic"
                    } else {
                        "replied-symbolic"
                    })
                    .pixel_size(12)
                    .build(),
            )
            .tooltip_text(gettext("Go to Reply"))
            .valign(gtk::Align::Center)
            .visible(false)
            .css_classes(["reply-badge", "pill"])
            .build();
        {
            let (weak, id) = (Rc::downgrade(self), id.clone());
            badge.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    let first = this
                        .replies
                        .borrow()
                        .get(&id)
                        .and_then(|r| r.first().cloned());
                    if let Some(reply) = first {
                        this.scroll_to_message(&reply, true);
                    }
                }
            });
        }
        self.reply_badges
            .borrow_mut()
            .insert(id.clone(), badge.clone());
        if outgoing {
            meta.append(&badge);
        }
        if flag(m, "edited") && !retracted {
            meta.append(
                &gtk::Label::builder()
                    .label(gettext("edited"))
                    .css_classes(["caption", "dim-label"])
                    .build(),
            );
        }
        if encryption == "omemo-untrusted" {
            meta.append(
                &gtk::Image::builder()
                    .icon_name("dialog-warning-symbolic")
                    .tooltip_text(gettext("Sent from a device you haven’t trusted"))
                    .pixel_size(12)
                    .build(),
            );
        }
        // Not encrypted: an open red padlock on the outer side of the time.
        let unencrypted = (encryption == "none" && !retracted).then(|| {
            gtk::Image::builder()
                .icon_name("changes-allow-symbolic")
                .tooltip_text(gettext("Not encrypted"))
                .pixel_size(12)
                .css_classes(["message-unencrypted"])
                .build()
        });
        if !outgoing && let Some(lock) = &unencrypted {
            meta.append(lock);
        }
        meta.append(
            &gtk::Label::builder()
                .label(time_of(m))
                .css_classes(["caption", "dim-label"])
                .build(),
        );
        if outgoing && let Some(lock) = &unencrypted {
            // Ours: between the time and the checks.
            meta.append(lock);
        }
        if !outgoing {
            meta.append(&badge);
        }
        if outgoing {
            let state = text(m, "state");
            // Dimmed until the server has it; then a check once delivered
            // and two once read.
            if state == "pending" {
                bubble.add_css_class("pending");
                bubble.set_tooltip_text(Some(&state_name(&state)));
            }
            let icon = state_icon(&state);
            if !icon.is_empty() {
                meta.append(
                    &gtk::Image::builder()
                        .icon_name(icon)
                        .tooltip_text(state_name(&state))
                        .pixel_size(16)
                        .css_classes(["message-state"])
                        .build(),
                );
            }
        }
        // A picture can be hidden or shown from right here, opposite the
        // time: no menu, and the same for touch and mouse.
        let picture =
            has_file && !text(m, "file-thumbnail").is_empty() && !text(m, "file-path").is_empty();
        if let Some(toggle) = spoiler_toggle {
            let footer = gtk::CenterBox::new();
            if outgoing {
                footer.set_start_widget(Some(&toggle));
                footer.set_end_widget(Some(&meta));
            } else {
                footer.set_start_widget(Some(&meta));
                footer.set_end_widget(Some(&toggle));
            }
            bubble.append(&footer);
        } else if picture {
            let hidden = self.picture_hidden(m);
            let kind = shown_kind(m);
            let (icon, label) = if hidden {
                ("view-reveal-symbolic", picture_action(kind, true))
            } else {
                ("view-conceal-symbolic", picture_action(kind, false))
            };
            let label = label.as_str();
            let toggle = gtk::Button::builder()
                .icon_name(icon)
                .tooltip_text(label)
                .valign(gtk::Align::Center)
                .css_classes(["flat", "circular", "picture-toggle"])
                .build();
            toggle.update_property(&[gtk::accessible::Property::Label(label)]);
            let (weak, id) = (Rc::downgrade(self), id.clone());
            toggle.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.set_picture_hidden(&id, !hidden);
                }
            });
            // At either end without asking for more width (an expanding
            // gap would stretch the picture's height to the window's width).
            let footer = gtk::CenterBox::new();
            if outgoing {
                footer.set_start_widget(Some(&toggle));
                footer.set_end_widget(Some(&meta));
            } else {
                footer.set_start_widget(Some(&meta));
                footer.set_end_widget(Some(&toggle));
            }
            bubble.append(&footer);
        } else {
            bubble.append(&meta);
        }

        let column = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(2)
            .halign(if outgoing {
                gtk::Align::End
            } else {
                gtk::Align::Start
            })
            .css_classes([if outgoing { "outgoing" } else { "incoming" }])
            .build();
        column.append(&bubble);
        let all = reactions(m);
        if !all.is_empty() {
            column.append(&self.reaction_bar(&id, &all, outgoing));
        }

        if !retracted && !undecryptable {
            self.attach_menu(&bubble, &id, outgoing);
        }
        column.upcast()
    }

    /// The conversation's width, as the history has it.
    fn room(&self) -> i32 {
        match self.messages.width() {
            w if w > 0 => w,
            _ => 360,
        }
    }

    /// How large a thumbnail of `size` shows: its own shape, no wider than
    /// half the conversation's width nor taller than two thirds of it, and
    /// never larger than it is.
    fn fit(&self, (w, h): (i32, i32)) -> (i32, i32) {
        let room = self.room() as f64;
        let (w, h) = (w.max(1) as f64, h.max(1) as f64);
        let scale = (room * 0.5 / w).min(room * 0.66 / h).min(1.0);
        ((w * scale).round() as i32, (h * scale).round() as i32)
    }

    /// The thumbnail's own size, read from its file's header.
    fn thumb_size(thumbnail: &str) -> (i32, i32) {
        image::image_dimensions(thumbnail)
            .map(|(w, h)| (w as i32, h as i32))
            .unwrap_or((4, 3))
    }

    /// A picture (or what holds one) limited to its fitted width; its
    /// height follows from its shape.
    fn sized(self: &Rc<Self>, child: &impl IsA<gtk::Widget>, size: (i32, i32)) -> gtk::Widget {
        let (w, _) = self.fit(size);
        let clamp = adw::Clamp::builder()
            .maximum_size(w)
            .tightening_threshold(w)
            .child(child)
            .halign(gtk::Align::Start)
            .build();
        self.thumbs
            .borrow_mut()
            .push((clamp.upcast_ref::<gtk::Widget>().downgrade(), size));
        clamp.upcast()
    }

    /// Fits every picture again, after the width changed.
    fn refit(self: &Rc<Self>) {
        let room = self.room();
        if room == self.width.replace(room) {
            return;
        }
        self.thumbs
            .borrow_mut()
            .retain(|(w, _)| w.upgrade().is_some());
        let thumbs = self.thumbs.borrow().clone();
        for (widget, size) in thumbs {
            let Some(widget) = widget.upgrade() else {
                continue;
            };
            let (w, h) = self.fit(size);
            if let Some(clamp) = widget.downcast_ref::<adw::Clamp>() {
                clamp.set_maximum_size(w);
                clamp.set_tightening_threshold(w);
            } else {
                widget.set_size_request(w.max(HIDDEN_MIN.0), h.max(HIDDEN_MIN.1));
            }
        }
    }

    /// A shared file: the picture's thumbnail, or a row with the file's
    /// name and a button to download or open it.
    fn attachment(self: &Rc<Self>, m: &Dict) -> gtk::Widget {
        let id = text(m, "id");
        let state = text(m, "file-state");
        let path = text(m, "file-path");
        let thumbnail = text(m, "file-thumbnail");
        let name = text(m, "file-name");
        let size = Self::thumb_size(&thumbnail);
        if !thumbnail.is_empty() && !path.is_empty() && self.picture_hidden(m) {
            return self.hidden_picture(&id, &name, shown_kind(m), size);
        }
        // A frame from the video, with a play button; it plays in the
        // video player.
        if !thumbnail.is_empty() && !path.is_empty() && text(m, "file-mime").starts_with("video/") {
            let picture = gtk::Picture::for_filename(&thumbnail);
            picture.set_can_shrink(true);
            picture.set_content_fit(gtk::ContentFit::Cover);
            picture.add_css_class("attachment-picture");
            let play = gtk::Button::builder()
                .icon_name("media-playback-start-symbolic")
                .tooltip_text(gettext("Play Video"))
                .halign(gtk::Align::Center)
                .valign(gtk::Align::Center)
                .css_classes(["osd", "circular", "large-button"])
                .build();
            let overlay = gtk::Overlay::builder().child(&picture).build();
            overlay.add_overlay(&play);
            overlay.set_tooltip_text(Some(&name));
            let p = path.clone();
            play.connect_clicked(move |_| open_file(&p));
            let click = gtk::GestureClick::new();
            let p = path.clone();
            click.connect_released(move |_, _, _, _| open_file(&p));
            picture.add_controller(click);
            return self.sized(&overlay, size);
        }
        if !thumbnail.is_empty() && !path.is_empty() && flag(m, "file-animated") {
            let (weak, p, n) = (Rc::downgrade(self), path.clone(), name.clone());
            let player = crate::animation::player(&thumbnail, &path, move || {
                if let Some(this) = weak.upgrade() {
                    this.view_picture(&p, &n);
                }
            });
            player.set_tooltip_text(Some(&name));
            return self.sized(&player, size);
        }
        if !thumbnail.is_empty() {
            let picture = gtk::Picture::for_filename(&thumbnail);
            picture.set_can_shrink(true);
            picture.set_content_fit(gtk::ContentFit::Cover);
            picture.add_css_class("attachment-picture");
            picture.set_tooltip_text(Some(&name));
            let click = gtk::GestureClick::new();
            let (weak, p, n) = (Rc::downgrade(self), path.clone(), name.clone());
            click.connect_released(move |_, _, _, _| {
                // A picture opens in the viewer; anything else (still
                // downloading, say) in its app, as before.
                match weak.upgrade() {
                    Some(this) if !p.is_empty() => this.view_picture(&p, &n),
                    _ => open_file(&p),
                }
            });
            picture.add_controller(click);
            return self.sized(&picture, size);
        }
        let row = gtk::Box::builder()
            .spacing(8)
            .css_classes(["attachment"])
            .build();
        let icon = if text(m, "file-mime").starts_with("image/") {
            "image-x-generic-symbolic"
        } else {
            "text-x-generic-symbolic"
        };
        row.append(&gtk::Image::builder().icon_name(icon).pixel_size(24).build());
        let size = m
            .get("file-size")
            .and_then(|v| i64::try_from(v).ok())
            .filter(|s| *s >= 0)
            .map(|s| glib::format_size(s as u64).to_string())
            .unwrap_or_default();
        let labels = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .hexpand(true)
            .build();
        labels.append(
            &gtk::Label::builder()
                .label(&name)
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::Middle)
                .max_width_chars(28)
                .build(),
        );
        let detail = match state.as_str() {
            "uploading" => gettext("Uploading…"),
            "downloading" => gettext("Downloading…"),
            "failed" => gettext("Couldn’t transfer the file"),
            _ => size,
        };
        if !detail.is_empty() {
            labels.append(
                &gtk::Label::builder()
                    .label(detail)
                    .xalign(0.0)
                    .css_classes(["caption", "dim-label"])
                    .build(),
            );
        }
        row.append(&labels);
        match state.as_str() {
            "uploading" | "downloading" => row.append(&crate::spinner()),
            "done" if !path.is_empty() => {
                let open = gtk::Button::builder()
                    .icon_name("document-open-symbolic")
                    .tooltip_text(gettext("Open"))
                    .valign(gtk::Align::Center)
                    .css_classes(["flat", "circular"])
                    .build();
                open.connect_clicked(move |_| open_file(&path));
                row.append(&open);
            }
            "remote" | "failed" => {
                let get = gtk::Button::builder()
                    .icon_name("folder-download-symbolic")
                    .tooltip_text(gettext("Download"))
                    .valign(gtk::Align::Center)
                    .css_classes(["flat", "circular"])
                    .build();
                let (proxy, window) = (self.proxy.clone(), self.window.clone());
                get.connect_clicked(move |_| {
                    let (proxy, id, window) = (proxy.clone(), id.clone(), window.clone());
                    glib::spawn_future_local(async move {
                        let result = run(async move { proxy.download_file(&id).await }).await;
                        if let (Err(e), Some(w)) = (result, window.upgrade()) {
                            w.toast(&client::explain(&e));
                        }
                    });
                });
                row.append(&get);
            }
            _ => {}
        }
        row.upcast()
    }

    /// A hidden picture's stand-in; a click shows the picture (it doesn't
    /// open it).
    fn hidden_picture(
        self: &Rc<Self>,
        id: &str,
        name: &str,
        kind: &str,
        size: (i32, i32),
    ) -> gtk::Widget {
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .valign(gtk::Align::Center)
            .build();
        content.append(
            &gtk::Image::builder()
                .icon_name("view-conceal-symbolic")
                .pixel_size(32)
                .build(),
        );
        content.append(
            &gtk::Label::builder()
                .label(if kind == "Video" {
                    gettext("Hidden Video")
                } else {
                    gettext("Hidden Image")
                })
                .css_classes(["caption-heading"])
                .build(),
        );
        content.append(
            &gtk::Label::builder()
                .label(gettext("Click to show"))
                .css_classes(["caption", "dim-label"])
                .build(),
        );
        let button = gtk::Button::builder()
            .child(&content)
            .tooltip_text(name)
            .css_classes(["hidden-picture"])
            .halign(gtk::Align::Start)
            .build();
        // The room the picture takes, so hiding it moves nothing (but
        // enough for its words).
        let (w, h) = self.fit(size);
        button.set_size_request(w.max(HIDDEN_MIN.0), h.max(HIDDEN_MIN.1));
        self.thumbs
            .borrow_mut()
            .push((button.upcast_ref::<gtk::Widget>().downgrade(), size));
        let (weak, id) = (Rc::downgrade(self), id.to_owned());
        button.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.set_picture_hidden(&id, false);
            }
        });
        button.upcast()
    }

    /// What the share menu offers: a file, or something made now.
    fn install_attach_actions(self: &Rc<Self>) {
        let group = gtk::gio::SimpleActionGroup::new();
        let add = |name: &str, f: fn(&Rc<Self>)| {
            let action = gtk::gio::SimpleAction::new(name, None);
            let weak = Rc::downgrade(self);
            action.connect_activate(move |_, _| {
                if let Some(this) = weak.upgrade() {
                    f(&this);
                }
            });
            group.add_action(&action);
        };
        add("file", |this| this.pick_file());
        add("photo", |this| this.capture(Some(capture::Mode::Photo)));
        add("video", |this| this.capture(Some(capture::Mode::Video)));
        add("audio", |this| this.capture(None));
        add("location", |this| this.share_location());
        *self.file_actions.borrow_mut() = ["file", "photo", "video", "audio", "location"]
            .into_iter()
            .filter_map(|n| group.lookup_action(n)?.downcast().ok())
            .collect();
        add("emoji", |this| {
            let weak = Rc::downgrade(this);
            // Once the menu has closed, which gives the focus back to the +.
            glib::idle_add_local_once(move || {
                if let Some(this) = weak.upgrade() {
                    this.show_panel();
                }
            });
        });
        add("new-line", |this| {
            let weak = Rc::downgrade(this);
            // Once the menu has closed.
            glib::idle_add_local_once(move || {
                if let Some(this) = weak.upgrade() {
                    this.add_text("\n");
                    this.entry.grab_focus();
                }
            });
        });
        for (name, _, kind) in crate::format::all() {
            let action = gtk::gio::SimpleAction::new(name, None);
            let weak = Rc::downgrade(self);
            action.connect_activate(move |_, _| {
                if let Some(this) = weak.upgrade() {
                    this.format(kind);
                }
            });
            group.add_action(&action);
        }
        // On and off, and back to writing once the menu has closed.
        let weak = Rc::downgrade(self);
        self.spoiler.connect_activate(move |action, _| {
            let on = action.state().and_then(|s| s.get::<bool>()) == Some(true);
            action.change_state(&(!on).to_variant());
            let weak = weak.clone();
            glib::idle_add_local_once(move || {
                if let Some(this) = weak.upgrade() {
                    this.entry.grab_focus();
                }
            });
        });
        let weak = Rc::downgrade(self);
        self.spoiler.connect_state_notify(move |_| {
            if let Some(this) = weak.upgrade() {
                this.update_spoiler();
            }
        });
        // Its subject, then on to what it says.
        let weak = Rc::downgrade(self);
        self.spoiler_subject.connect_activate(move |_| {
            if let Some(this) = weak.upgrade() {
                this.entry.grab_focus();
            }
        });
        group.add_action(&self.spoiler);
        self.update_spoiler();
        self.page.insert_action_group("attach", Some(&group));
        // Where what's added goes; a phone's keyboard takes the panel's
        // place.
        let focus = gtk::EventControllerFocus::new();
        let weak = Rc::downgrade(self);
        focus.connect_enter(move |_| {
            if let Some(this) = weak.upgrade() {
                this.cursor_placed.set(true);
                if this.panel.is_open() {
                    this.panel.close();
                }
            }
        });
        self.entry.view.add_controller(focus);
        let weak = Rc::downgrade(self);
        self.entry.view.buffer().connect_changed(move |b| {
            if let Some(this) = weak.upgrade()
                && b.char_count() == 0
                && !this.entry.view.has_focus()
            {
                this.cursor_placed.set(false);
            }
        });
    }

    /// All emoji, over the box; one chosen goes in where the cursor is, or
    /// at the end if it was never put in the box.
    /// The Enter Key preference.
    fn enter_new_line(&self) -> bool {
        self.window()
            .and_then(|w| w.upgrade())
            .is_some_and(|w| w.enter_new_line.get())
    }

    /// Whether the next message goes as a spoiler.
    fn spoiler_on(&self) -> bool {
        self.spoiler.state().and_then(|s| s.get::<bool>()) == Some(true)
    }

    /// A spoiler or files, not both: a spoiler can't carry a file, and
    /// only new messages become spoilers.
    fn update_spoiler(&self) {
        let editing = matches!(*self.mode.borrow(), Mode::Edit(_));
        self.spoiler.set_enabled(!editing && self.tray.is_empty());
        let on = self.spoiler_on();
        for action in self.file_actions.borrow().iter() {
            action.set_enabled(!on);
        }
    }

    /// Formats what's selected in the box, or makes a place to write in,
    /// and goes on there: once the menu has closed, which gives the focus
    /// back to the +.
    fn format(self: &Rc<Self>, kind: crate::format::Kind) {
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(this) = weak.upgrade() {
                this.entry.format(kind);
                this.entry.grab_focus();
            }
        });
    }

    fn show_panel(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.panel.set_used(self.used_emoji());
        self.panel.open(true, move |emoji| {
            if let Some(this) = weak.upgrade() {
                this.add_text(emoji);
                this.count_emoji(emoji);
            }
        });
    }

    /// The emoji used most on this device, the most first.
    fn used_emoji(&self) -> Vec<String> {
        let window = self.window.upgrade();
        window.map_or_else(Vec::new, |w| w.used_emoji.borrow().clone())
    }

    /// One more use of `emoji`, for those used most.
    fn count_emoji(&self, emoji: &str) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let (weak, emoji) = (Rc::downgrade(&window), emoji.to_owned());
        glib::spawn_future_local(async move {
            let Ok(bus) = client::bus().await else { return };
            let used = run(async move {
                piopio_dbus::DaemonProxy::new(&bus)
                    .await?
                    .count_emoji(&emoji)
                    .await
            })
            .await;
            if let (Ok(used), Some(window)) = (used, weak.upgrade()) {
                window.used_emoji.replace(used);
            }
        });
    }

    /// Puts `text` in the box: in place of what's selected, where the cursor
    /// is, or (if it was never put there) at the end.
    fn add_text(&self, text: &str) {
        let buffer = self.entry.view.buffer();
        if !self.cursor_placed.get() {
            buffer.place_cursor(&buffer.end_iter());
            self.cursor_placed.set(true);
        }
        buffer.begin_user_action();
        buffer.delete_selection(true, true);
        buffer.insert_at_cursor(text);
        buffer.end_user_action();
    }

    /// Finds where you are and sends it as a place.
    fn share_location(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let (proxy, weak) = (self.proxy.clone(), self.window.clone());
        crate::location::share(&window, move |body| {
            let (proxy, weak) = (proxy.clone(), weak.clone());
            glib::spawn_future_local(async move {
                let sent = run(async move { proxy.send(&body, HashMap::new()).await }).await;
                if let Err(e) = sent
                    && let Some(window) = weak.upgrade()
                {
                    window.toast(&fill(
                        &gettext("Not sent: {error}"),
                        &[("error", &client::explain(&e))],
                    ));
                }
            });
        });
    }

    /// Takes a photo or records (video, or a voice message with no mode),
    /// then asks before sending it.
    fn capture(self: &Rc<Self>, mode: Option<capture::Mode>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let weak = Rc::downgrade(self);
        let send = move |file: attach::Outgoing| {
            if let Some(this) = weak.upgrade() {
                this.offer(vec![file]);
            }
        };
        match mode {
            Some(mode) => capture::camera(&window, mode, send),
            None => capture::voice(&window, send),
        }
    }

    /// A pasted or dropped picture, attached like a file (as PNG).
    fn offer_image(self: &Rc<Self>, texture: gdk::Texture) {
        self.offer_bytes(texture.save_to_png_bytes().to_vec(), "png");
    }

    /// A pasted picture as it came (`ext` names its format), attached.
    fn offer_bytes(self: &Rc<Self>, data: Vec<u8>, ext: &str) {
        let (weak, ext) = (Rc::downgrade(self), ext.to_owned());
        glib::spawn_future_local(async move {
            let written = attach::write_temporary(data, &ext).await;
            let Some(this) = weak.upgrade() else { return };
            match written {
                Ok(file) => this.offer(vec![file]),
                Err(e) => this.tray.toast(&fill(
                    &gettext("Can’t keep the image: {error}"),
                    &[("error", &e)],
                )),
            }
        });
    }

    /// Asks for files to share.
    fn pick_file(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let dialog = gtk::FileDialog::builder()
            .title(gettext("Share Files"))
            .modal(true)
            .build();
        let weak = Rc::downgrade(self);
        dialog.open_multiple(
            Some(&window.window),
            gtk::gio::Cancellable::NONE,
            move |result| {
                let Ok(list) = result else { return };
                let paths = list
                    .iter::<gtk::gio::File>()
                    .filter_map(|f| f.ok()?.path())
                    .collect();
                if let Some(this) = weak.upgrade() {
                    this.offer_files(paths);
                }
            },
        );
    }

    /// Attaches chosen or dropped files to the message being written.
    fn offer_files(self: &Rc<Self>, paths: Vec<std::path::PathBuf>) {
        self.offer(paths.into_iter().map(attach::Outgoing::chosen).collect());
    }

    /// Puts files in the tray, to go with the next message; not while
    /// editing, as a correction can't carry a file.
    fn offer(self: &Rc<Self>, files: Vec<attach::Outgoing>) {
        if matches!(*self.mode.borrow(), Mode::Edit(_)) {
            files.iter().for_each(attach::Outgoing::discard);
            self.tray.toast(&gettext("Files can’t be added to an edit"));
            return;
        }
        if self.spoiler_on() {
            files.iter().for_each(attach::Outgoing::discard);
            self.tray
                .toast(&gettext("Files can’t be sent as a spoiler"));
            return;
        }
        self.tray.add(files);
    }

    /// Send is there to press with text, or files, to send.
    fn update_send(&self) {
        let text = !self.entry.text().trim().is_empty();
        let editing = matches!(*self.mode.borrow(), Mode::Edit(_));
        self.tray.set_with_text(text);
        self.send
            .set_sensitive(text || (!editing && !self.tray.is_empty()));
    }

    /// Reaction chips under a message; tapping one adds or removes ours.
    fn reaction_bar(
        self: &Rc<Self>,
        id: &str,
        all: &HashMap<String, Vec<String>>,
        outgoing: bool,
    ) -> gtk::Box {
        // Count each emoji, in a stable order.
        let mut counts: Vec<(String, usize, bool)> = Vec::new();
        let mut senders: Vec<&String> = all.keys().collect();
        senders.sort();
        for sender in senders {
            for emoji in &all[sender] {
                let mine = **sender == *self.me.borrow();
                match counts.iter_mut().find(|(e, _, _)| e == emoji) {
                    Some(entry) => {
                        entry.1 += 1;
                        entry.2 |= mine;
                    }
                    None => counts.push((emoji.clone(), 1, mine)),
                }
            }
        }
        let bar = gtk::Box::builder()
            .spacing(4)
            .halign(if outgoing {
                gtk::Align::End
            } else {
                gtk::Align::Start
            })
            .css_classes(["reactions"])
            .build();
        for (emoji, count, mine) in counts {
            let chip = gtk::ToggleButton::builder()
                .label(format!("{emoji} {count}"))
                .active(mine)
                // No tooltip: resting on it lists who reacted (see below).
                .css_classes(["reaction"])
                .build();
            let weak = Rc::downgrade(self);
            let id = id.to_owned();
            let who = {
                let (weak, id, emoji) = (weak.clone(), id.clone(), emoji.clone());
                move |anchor: &gtk::Widget| {
                    let this = weak.upgrade()?;
                    let people = this.reactors(&id, &emoji);
                    (!people.is_empty()).then(|| crate::readers::list(anchor, &people))
                }
            };
            chip.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.toggle_reaction(&id, &emoji);
                }
            });
            // Who reacted so: resting the pointer on it, a long press or a
            // right click.
            crate::readers::tell(&chip, who);
            bar.append(&chip);
        }
        bar
    }

    /// Those who reacted to message `id` with `emoji`, as the chat names
    /// them, with their pictures where known.
    fn reactors(&self, id: &str, emoji: &str) -> Vec<(String, i64, Option<gdk::Texture>)> {
        let rows = self.rows.borrow();
        let Some((_, m)) = rows.get(id) else {
            return Vec::new();
        };
        let all: HashMap<String, Vec<String>> = m
            .get("reactions")
            .and_then(|v| v.try_clone().ok())
            .and_then(|v| v.try_into().ok())
            .unwrap_or_default();
        let me = self.me.borrow().clone();
        let mut senders: Vec<&String> = all
            .iter()
            .filter(|(_, emojis)| emojis.iter().any(|e| e == emoji))
            .map(|(sender, _)| sender)
            .collect();
        senders.sort();
        senders
            .into_iter()
            .map(|sender| {
                if *sender == me {
                    (gettext("You"), 0, None)
                } else if self.is_room.get() {
                    let nick = sender.split_once('/').map_or(sender.as_str(), |(_, n)| n);
                    (nick.to_owned(), 0, self.picture_of(nick))
                } else {
                    let name = self.title.title.label().to_string();
                    (
                        name,
                        0,
                        self.title
                            .avatar
                            .custom_image()
                            .and_downcast::<gdk::Texture>(),
                    )
                }
            })
            .collect()
    }

    /// Right-click and long-press open the message's menu. Its text isn't
    /// selectable (Select in the menu is for that), so nothing in it takes
    /// a press first.
    fn attach_menu(self: &Rc<Self>, bubble: &gtk::Box, id: &str, outgoing: bool) {
        let open = {
            let weak = Rc::downgrade(self);
            let bubble = bubble.clone();
            let id = id.to_owned();
            move |x: f64, y: f64| {
                if let Some(this) = weak.upgrade() {
                    this.menu(bubble.upcast_ref(), &id, outgoing, Some((x, y)));
                }
            }
        };
        let click = gtk::GestureClick::builder()
            .button(gdk::BUTTON_SECONDARY)
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        let open2 = open.clone();
        click.connect_pressed(move |g, _, x, y| {
            g.set_state(gtk::EventSequenceState::Claimed);
            open2(x, y);
        });
        bubble.add_controller(click);
        let press = gtk::GestureLongPress::builder()
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        press.connect_pressed(move |g, x, y| {
            g.set_state(gtk::EventSequenceState::Claimed);
            open(x, y);
        });
        bubble.add_controller(press);
    }

    /// The message's menu: reactions, Reply and Copy, and for our own
    /// messages Edit and Delete for Everyone. Points at `at` within
    /// `parent`, or at all of it.
    fn menu(
        self: &Rc<Self>,
        parent: &gtk::Widget,
        id: &str,
        outgoing: bool,
        at: Option<(f64, f64)>,
    ) {
        let popover = gtk::Popover::builder()
            .css_classes(["message-menu"])
            .build();
        // Attached to the message's row, which stays while the message is
        // redrawn (a receipt arriving, say), not to the button or bubble
        // inside it, which a redraw destroys with the menu still on it.
        let row: Option<gtk::Widget> = self.rows.borrow().get(id).map(|(r, _)| r.clone().upcast());
        let anchor = row.unwrap_or_else(|| parent.clone());
        let bounds = parent.compute_bounds(&anchor);
        let (ox, oy) = bounds.map_or((0.0, 0.0), |b| (b.x() as f64, b.y() as f64));
        let rect = match (at, bounds) {
            (Some((x, y)), _) => gdk::Rectangle::new((ox + x) as i32, (oy + y) as i32, 1, 1),
            (None, Some(b)) => gdk::Rectangle::new(
                b.x() as i32,
                b.y() as i32,
                b.width().max(1.0) as i32,
                b.height().max(1.0) as i32,
            ),
            (None, None) => gdk::Rectangle::new(0, 0, 1, 1),
        };
        popover.set_pointing_to(Some(&rect));
        popover.set_parent(&anchor);
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(2)
            .build();

        // For selected text, only what applies to that text.
        // Put out of a group chat, nothing more can be sent there.
        let out = self.out.get();
        let can_react = !out && self.peer_supports("urn:xmpp:reactions:0");
        let can_edit = !out && self.peer_supports("urn:xmpp:message-correct:0");
        let can_retract = !out
            && (self.peer_supports("urn:xmpp:message-retract:1")
                || self.peer_supports("urn:xmpp:message-retract:0"));
        let emojis = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(2)
            .visible(can_react)
            .build();
        let line = || gtk::Box::builder().spacing(2).homogeneous(true).build();
        let quick = |emoji: String| {
            let b = gtk::Button::builder()
                .label(&emoji)
                .tooltip_text(gettext("React"))
                .css_classes(["flat", "circular"])
                .build();
            let (weak, id, p) = (Rc::downgrade(self), id.to_owned(), popover.clone());
            b.connect_clicked(move |_| {
                p.popdown();
                if let Some(this) = weak.upgrade() {
                    this.toggle_reaction(&id, &emoji);
                }
            });
            b
        };
        let first = line();
        for emoji in QUICK_REACTIONS {
            first.append(&quick((*emoji).to_owned()));
        }
        emojis.append(&first);
        // Below, those used most here, and at its end all others.
        let bare = |e: &str| e.trim_end_matches('\u{fe0f}').to_owned();
        let liked: Vec<String> = self
            .panel
            .known(&self.used_emoji())
            .into_iter()
            .map(|e| e.as_str().to_owned())
            .filter(|e| !QUICK_REACTIONS.iter().any(|q| bare(q) == bare(e)))
            .take(QUICK_REACTIONS.len() - 1)
            .collect();
        let second = (!liked.is_empty()).then(|| {
            let second = line();
            for emoji in &liked {
                second.append(&quick(emoji.clone()));
            }
            for _ in liked.len()..QUICK_REACTIONS.len() - 1 {
                second.append(&gtk::Box::new(gtk::Orientation::Horizontal, 0));
            }
            emojis.append(&second);
            second
        });
        // Any other emoji, from the panel over the box (as in Spoon).
        let more = gtk::Button::builder()
            .icon_name("list-add-symbolic")
            .tooltip_text(gettext("More Reactions"))
            .css_classes(["flat", "circular"])
            .build();
        {
            let (weak, id, p) = (Rc::downgrade(self), id.to_owned(), popover.clone());
            more.connect_clicked(move |_| {
                p.popdown();
                let (weak, id) = (weak.clone(), id.clone());
                // Once the menu is gone and the focus is back where it was
                // (the box's focus closes the panel).
                glib::idle_add_local_once(move || {
                    let Some(this) = weak.upgrade() else { return };
                    let (weak, id) = (weak.clone(), id.clone());
                    this.panel.set_used(this.used_emoji());
                    this.panel.open(false, move |emoji| {
                        if let Some(this) = weak.upgrade() {
                            this.panel.close();
                            // Chosen here, it's added, never taken back.
                            let me = this.me.borrow().clone();
                            let already = this.rows.borrow().get(&id).is_some_and(|(_, m)| {
                                reactions(m)
                                    .get(&me)
                                    .is_some_and(|r| r.iter().any(|e| e == emoji))
                            });
                            if !already {
                                this.toggle_reaction(&id, emoji);
                            }
                        }
                    });
                });
            });
        }
        second.as_ref().unwrap_or(&first).append(&more);
        content.append(&emojis);

        // What can be done with it: an icon each, with a word under it (a
        // finger can't hover to find out what an icon is).
        let grid = gtk::Grid::builder()
            .column_homogeneous(true)
            .css_classes(["message-actions"])
            .build();
        let count = Cell::new(0);
        // `more` says it in full where a word doesn't.
        let add = |icon: &str, label: String, more: String, action: MenuAction| {
            let inside = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .spacing(3)
                .valign(gtk::Align::Center)
                .build();
            inside.append(&gtk::Image::from_icon_name(icon));
            inside.append(
                &gtk::Label::builder()
                    .label(&label)
                    .ellipsize(gtk::pango::EllipsizeMode::End)
                    .max_width_chars(11)
                    .build(),
            );
            let b = gtk::Button::builder()
                .child(&inside)
                .tooltip_text(if more.is_empty() { &label } else { &more })
                .css_classes(["flat"])
                .build();
            let (weak, p) = (Rc::downgrade(self), popover.clone());
            b.connect_clicked(move |_| {
                p.popdown();
                if let Some(this) = weak.upgrade() {
                    action(&this);
                }
            });
            let at = count.replace(count.get() + 1);
            grid.attach(&b, at % ACTIONS, at / ACTIONS, 1, 1);
        };
        let finish = |content: &gtk::Box| {
            if count.get() > 0 {
                if content.first_child().is_some() {
                    content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
                }
                content.append(&grid);
            }
        };
        if !out {
            let reply_id = id.to_owned();
            add(
                "mail-reply-sender-symbolic",
                gettext("Reply"),
                String::new(),
                Box::new(move |this| this.set_mode(Mode::Reply(reply_id.clone()))),
            );
        }
        let message = self.rows.borrow().get(id).map(|(_, m)| m.clone());
        // A file's message is its link: nothing to quote or copy as text.
        let has_file = message
            .as_ref()
            .is_some_and(|m| !text(m, "file-state").is_empty());
        let body = message
            .as_ref()
            .filter(|m| !has_file && !flag(m, "retracted"))
            .map(|m| text(m, "body"))
            .filter(|b| !b.trim().is_empty());
        if out {
            // Quoting goes into the box, which is gone.
        } else if let Some(body) = body.clone() {
            add(
                "quotation-symbolic",
                gettext("Quote"),
                String::new(),
                Box::new(move |this| this.quote(&body)),
            );
        }
        let file = message.as_ref().and_then(|m| {
            let path = text(m, "file-path");
            (text(m, "file-state") == "done" && !path.is_empty()).then(|| {
                (
                    path,
                    text(m, "file-name"),
                    text(m, "file-mime").starts_with("image/"),
                )
            })
        });
        // Copy: the picture, or the text; a file's link isn't worth it.
        match (&file, body) {
            (Some((path, _, true)), _) => {
                let path = path.clone();
                add(
                    "edit-copy-symbolic",
                    gettext("Copy"),
                    gettext("Copy Image"),
                    Box::new(move |this| this.copy_image(&path)),
                );
            }
            (None, Some(body)) if !has_file => {
                let all = body.clone();
                add(
                    "edit-copy-symbolic",
                    gettext("Copy"),
                    gettext("Copy Text"),
                    Box::new(move |this| this.entry.clipboard().set_text(&all)),
                );
                add(
                    "edit-select-all-symbolic",
                    gettext("Select"),
                    gettext("Select Text"),
                    Box::new(move |this| this.select_text(&body)),
                );
            }
            _ => {}
        }
        let picture = message
            .as_ref()
            .filter(|m| !text(m, "file-thumbnail").is_empty() && !text(m, "file-path").is_empty())
            .map(|m| (self.picture_hidden(m), shown_kind(m)));
        if let Some((hidden, kind)) = picture {
            let target = id.to_owned();
            let (icon, label) = match hidden {
                true => ("view-reveal-symbolic", gettext("Show")),
                false => ("view-conceal-symbolic", gettext("Hide")),
            };
            add(
                icon,
                label,
                picture_action(kind, hidden),
                Box::new(move |this| this.set_picture_hidden(&target, !hidden)),
            );
        }
        if let Some((path, name, _)) = file {
            add(
                "floppy-symbolic",
                gettext("Save"),
                gettext("Save As…"),
                Box::new(move |this| this.save_file(&path, &name)),
            );
        }
        if outgoing && can_edit {
            let edit_id = id.to_owned();
            add(
                "document-edit-symbolic",
                gettext("Edit"),
                String::new(),
                Box::new(move |this| this.set_mode(Mode::Edit(edit_id.clone()))),
            );
        }
        if outgoing && can_retract {
            let delete_id = id.to_owned();
            add(
                "user-trash-symbolic",
                gettext("Delete"),
                gettext("Delete for Everyone"),
                Box::new(move |this| this.confirm_retract(delete_id.clone())),
            );
        } else if !outgoing && !out && self.can_moderate.get() {
            // A moderator's: someone else's, for everyone.
            let delete_id = id.to_owned();
            add(
                "user-trash-symbolic",
                gettext("Delete"),
                gettext("Delete for Everyone"),
                Box::new(move |this| this.confirm_moderate(delete_id.clone())),
            );
        }
        finish(&content);
        self.show_menu(&popover, &content);
    }

    fn show_menu(self: &Rc<Self>, popover: &gtk::Popover, content: &gtk::Box) {
        popover.set_child(Some(content));
        // Focus back to the box to write in: left to itself, it lands on
        // the message's text and selects all of it.
        let weak = Rc::downgrade(self);
        popover.connect_closed(move |p| {
            let p = p.clone();
            let weak = weak.clone();
            glib::idle_add_local_once(move || {
                p.unparent();
                if let Some(this) = weak.upgrade() {
                    this.entry.grab_focus();
                }
            });
        });
        popover.popup();
    }

    /// Shows a downloaded picture on its own, with Save and Copy.
    fn view_picture(self: &Rc<Self>, path: &str, name: &str) {
        let actions = crate::viewer::Actions {
            save: true,
            copy: true,
        };
        crate::viewer::show(&self.page, name, std::path::Path::new(path), actions);
    }

    /// Puts a picture itself on the clipboard (the first frame, if it
    /// moves).
    fn copy_image(self: &Rc<Self>, path: &str) {
        match crate::viewer::texture(std::path::Path::new(path)) {
            Some(texture) => self.entry.clipboard().set_texture(&texture),
            None => {
                if let Some(w) = self.window.upgrade() {
                    w.toast(&gettext("Couldn’t copy the picture"));
                }
            }
        }
    }

    /// Asks where to save a received or sent file, and copies it there.
    fn save_file(self: &Rc<Self>, path: &str, name: &str) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let dialog = gtk::FileDialog::builder()
            .title(gettext("Save File"))
            .modal(true)
            .initial_name(name)
            .build();
        let source = gtk::gio::File::for_path(path);
        let w = Rc::downgrade(&window);
        dialog.save(
            Some(&window.window),
            gtk::gio::Cancellable::NONE,
            move |chosen| {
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
                    if let Some(w) = w.upgrade() {
                        match copied {
                            Ok(()) => w.toast(&gettext("Saved")),
                            Err(e) => w.toast(&fill(
                                &gettext("Couldn’t save the file: {error}"),
                                &[("error", e.message())],
                            )),
                        }
                    }
                });
            },
        );
    }

    fn set_mode(self: &Rc<Self>, mode: Mode) {
        let message = |id: &str| self.rows.borrow().get(id).map(|(_, m)| m.clone());
        match &mode {
            Mode::New => {
                if matches!(*self.mode.borrow(), Mode::Edit(_)) {
                    self.entry.set_text("");
                }
                self.mode_bar.set_visible(false);
            }
            Mode::Reply(id) => {
                let Some(m) = message(id) else { return };
                let first = match m.get("spoiler").and_then(|v| <&str>::try_from(v).ok()) {
                    Some(hint) => spoiler_line(hint),
                    None => text(&m, "body").lines().next().unwrap_or("").to_owned(),
                };
                self.mode_label.set_label(&fill(
                    &gettext("Replying to “{message}”"),
                    &[("message", &first)],
                ));
                self.mode_bar.set_visible(true);
            }
            Mode::Edit(id) => {
                let Some(m) = message(id) else { return };
                self.entry.set_text(&text(&m, "body"));
                self.mode_label.set_label(&gettext("Editing message"));
                self.mode_bar.set_visible(true);
            }
        }
        // A correction can't carry files: those attached wait meanwhile.
        let editing = matches!(mode, Mode::Edit(_));
        self.tray.set_hidden(editing);
        self.attach.set_sensitive(!editing);
        // A correction keeps what the message was; only new ones can be
        // made spoilers.
        let editing = matches!(mode, Mode::Edit(_));
        if editing {
            self.spoiler.change_state(&false.to_variant());
        }
        *self.mode.borrow_mut() = mode;
        self.update_spoiler();
        self.update_send();
        self.entry.grab_focus();
    }

    /// Puts `quoted` in the box as a quote ("> " before each line) of the
    /// writer's own, to edit freely, with the cursor on the line after it.
    /// The message's text on its own, to select some of it, with a finger
    /// too, and copy or quote that.
    fn select_text(self: &Rc<Self>, body: &str) {
        let buffer = gtk::TextBuffer::new(None);
        buffer.set_text(body);
        let view = gtk::TextView::builder()
            .buffer(&buffer)
            .editable(false)
            .cursor_visible(false)
            .wrap_mode(gtk::WrapMode::WordChar)
            .top_margin(12)
            .bottom_margin(12)
            .left_margin(12)
            .right_margin(12)
            .css_classes(["select-text"])
            .build();
        const MOST: i32 = 480;
        let scrolled = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .max_content_height(MOST)
            .child(&view)
            .build();
        // A text view only knows how tall it is once its lines are laid
        // out, after it's asked: until then it would say a line or so, and
        // a short message would scroll. As tall as its text, up to MOST.
        {
            let s = scrolled.clone();
            scrolled.vadjustment().connect_upper_notify(move |adj| {
                let tall = (adj.upper().ceil() as i32).min(MOST);
                if s.min_content_height() != tall {
                    s.set_min_content_height(tall);
                }
            });
        }
        let copy = gtk::Button::builder()
            .icon_name("edit-copy-symbolic")
            .tooltip_text(gettext("Copy Selected Text"))
            .build();
        let quote = gtk::Button::builder()
            .icon_name("quotation-symbolic")
            .tooltip_text(gettext("Quote Selected Text"))
            .visible(!self.out.get())
            .build();
        let header = adw::HeaderBar::new();
        header.pack_start(&copy);
        header.pack_start(&quote);
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&scrolled));
        let dialog = adw::Dialog::builder()
            .title(gettext("Select Text"))
            .content_width(480)
            .child(&toolbar)
            .build();
        let selected = {
            let buffer = buffer.clone();
            move || {
                buffer
                    .selection_bounds()
                    .map(|(a, b)| buffer.text(&a, &b, false).to_string())
                    .filter(|t| !t.is_empty())
            }
        };
        // Only what's selected: all of it at first.
        let update = {
            let (copy, quote, selected) = (copy.clone(), quote.clone(), selected.clone());
            move || {
                let some = selected().is_some();
                copy.set_sensitive(some);
                quote.set_sensitive(some);
            }
        };
        buffer.connect_has_selection_notify(move |_| update());
        let (start, end) = buffer.bounds();
        buffer.select_range(&start, &end);
        {
            let (selected, view, d) = (selected.clone(), view.clone(), dialog.clone());
            copy.connect_clicked(move |_| {
                if let Some(text) = selected() {
                    view.clipboard().set_text(&text);
                    d.close();
                }
            });
        }
        {
            let (weak, d) = (Rc::downgrade(self), dialog.clone());
            quote.connect_clicked(move |_| {
                if let (Some(text), Some(this)) = (selected(), weak.upgrade()) {
                    d.close();
                    this.quote(&text);
                }
            });
        }
        dialog.present(Some(&self.page));
        view.grab_focus();
    }

    fn quote(self: &Rc<Self>, quoted: &str) {
        let quote: String = quoted
            .trim_end()
            .lines()
            .map(|line| {
                // A quote within it nests: ">>" as Conversations writes it.
                if line.starts_with('>') {
                    format!(">{line}\n")
                } else {
                    format!("> {line}\n")
                }
            })
            .collect();
        self.entry.insert_at_cursor(&quote);
        self.entry.grab_focus();
    }

    /// The newest message we sent that can still be edited.
    fn last_own_message(&self) -> Option<String> {
        let rows = self.rows.borrow();
        rows.values()
            .filter(|(_, m)| flag(m, "outgoing") && !flag(m, "retracted"))
            .max_by_key(|(_, m)| {
                (
                    m.get("timestamp")
                        .and_then(|v| i64::try_from(v).ok())
                        .unwrap_or(0),
                    text(m, "id").parse::<i64>().unwrap_or(0),
                )
            })
            .map(|(_, m)| text(m, "id"))
    }

    fn toggle_reaction(self: &Rc<Self>, id: &str, emoji: &str) {
        if self.out.get() {
            return;
        }
        let Some((_, m)) = self.rows.borrow().get(id).cloned() else {
            return;
        };
        let me = self.me.borrow().clone();
        let mut mine = reactions(&m).remove(&me).unwrap_or_default();
        if let Some(i) = mine.iter().position(|e| e == emoji) {
            mine.remove(i);
        } else {
            mine.push(emoji.to_owned());
            self.count_emoji(emoji);
        }
        let (proxy, id) = (self.proxy.clone(), id.to_owned());
        let window = self.window.clone();
        glib::spawn_future_local(async move {
            let result = run(async move {
                let refs: Vec<&str> = mine.iter().map(String::as_str).collect();
                proxy.react(&id, &refs).await
            })
            .await;
            if let (Err(e), Some(w)) = (result, window.upgrade()) {
                w.toast(&fill(
                    &gettext("Reaction not sent: {error}"),
                    &[("error", &client::explain(&e))],
                ));
            }
        });
    }

    fn confirm_retract(self: &Rc<Self>, id: String) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let ask = adw::AlertDialog::new(
            Some(&gettext("Delete for Everyone?")),
            Some(&gettext(
                "The message is removed here and for everyone whose app supports it. Others may already have read it.",
            )),
        );
        ask.add_responses(&[
            ("cancel", &gettext("_Cancel")),
            ("delete", &gettext("_Delete")),
        ]);
        ask.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
        let proxy = self.proxy.clone();
        let w = Rc::downgrade(&window);
        ask.connect_response(None, move |_, response| {
            if response != "delete" {
                return;
            }
            let (proxy, id, w) = (proxy.clone(), id.clone(), w.clone());
            glib::spawn_future_local(async move {
                let result = run(async move { proxy.retract(&id).await }).await;
                if let (Err(e), Some(w)) = (result, w.upgrade()) {
                    w.toast(&fill(
                        &gettext("Not deleted: {error}"),
                        &[("error", &client::explain(&e))],
                    ));
                }
            });
        });
        ask.present(Some(&window.window));
    }

    /// As a moderator, removes someone else's message for everyone.
    fn confirm_moderate(self: &Rc<Self>, id: String) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let Some(room) = self.room.borrow().clone() else {
            return;
        };
        let sender = self
            .rows
            .borrow()
            .get(&id)
            .map(|(_, m)| self.typer_id(m))
            .unwrap_or_default();
        let ask = adw::AlertDialog::new(
            Some(&gettext("Delete for Everyone?")),
            Some(&fill(
                &gettext(
                    "As a moderator, you remove this message from {name} for everyone in the group chat.",
                ),
                &[("name", &sender)],
            )),
        );
        ask.add_responses(&[
            ("cancel", &gettext("_Cancel")),
            ("delete", &gettext("_Delete")),
        ]);
        ask.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
        let w = Rc::downgrade(&window);
        ask.connect_response(None, move |_, response| {
            if response != "delete" {
                return;
            }
            let (room, id, w) = (room.clone(), id.clone(), w.clone());
            glib::spawn_future_local(async move {
                let result = run(async move { room.moderate(&id, "").await }).await;
                if let (Err(e), Some(w)) = (result, w.upgrade()) {
                    w.toast(&fill(
                        &gettext("Not deleted: {error}"),
                        &[("error", &client::explain(&e))],
                    ));
                }
            });
        });
        ask.present(Some(&window.window));
    }

    /// Keeps the view at the end while it's there: whenever the history
    /// grows (a message from either side, a picture loading, an edit) or
    /// the view shrinks, it follows. Scrolling up lets go; scrolling back
    /// down to the end holds on again.
    fn stick_to_end(self: &Rc<Self>) {
        let adj = self.scroller.vadjustment();
        // The size the view had when the user last scrolled: a value change
        // that comes with a new size is layout, not the user.
        let size = Rc::new(Cell::new((adj.upper(), adj.page_size())));
        let follow = {
            let weak = Rc::downgrade(self);
            let size = size.clone();
            move |adj: &gtk::Adjustment| {
                let Some(this) = weak.upgrade() else { return };
                size.set((adj.upper(), adj.page_size()));
                // Only once layout has settled (as Sanctum's Assist does): a
                // value set during layout is ignored by the view, and setting
                // the same value again later doesn't move it.
                if this.stuck.get() && !this.loading.get() {
                    this.scroll_to_end();
                }
            }
        };
        let weak = Rc::downgrade(self);
        let (f, size2) = (follow.clone(), size.clone());
        adj.connect_value_changed(move |adj| {
            let Some(this) = weak.upgrade() else { return };
            this.update_header_typing();
            if this.following.get() {
                return;
            }
            if size2.get() != (adj.upper(), adj.page_size()) {
                f(adj);
            } else {
                this.stuck.set(this.near_end());
            }
        });
        let weak = Rc::downgrade(self);
        adj.connect_changed(move |a| {
            follow(a);
            if let Some(this) = weak.upgrade() {
                this.update_header_typing();
            }
        });
    }

    /// Dots in the header while the peer types and the ones at the end of
    /// the history are scrolled out of sight.
    fn update_header_typing(&self) {
        self.title
            .show_typing(self.peer_typing.get() && !self.near_end());
    }

    /// More than half a screen from the newest messages.
    fn far_from_end(&self) -> bool {
        let adj = self.scroller.vadjustment();
        adj.upper() - adj.page_size() - adj.value() > adj.page_size() / 2.0
    }

    fn install_to_newest(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.to_newest.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.go_to_newest();
            }
        });
        // While the history still glides from a flick, GTK passes the
        // pointer's motion over it, which ends a tap: this listens to
        // fingers alone (as Spoon found).
        let tap = gtk::GestureClick::builder().touch_only(true).build();
        tap.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        tap.connect_released(move |tap, _, x, y| {
            if tap.widget().is_some_and(|b| b.contains(x, y)) {
                tap.set_state(gtk::EventSequenceState::Claimed);
                if let Some(this) = weak.upgrade() {
                    this.go_to_newest();
                }
            }
        });
        self.to_newest.add_controller(tap);
        let adj = self.scroller.vadjustment();
        let weak = Rc::downgrade(self);
        adj.connect_value_changed(move |_| {
            if let Some(this) = weak.upgrade() {
                this.update_to_newest();
            }
        });
        let weak = Rc::downgrade(self);
        adj.connect_changed(move |_| {
            if let Some(this) = weak.upgrade() {
                this.update_to_newest();
            }
        });
    }

    /// The button shows well away from the newest messages; back near them,
    /// those that came in count as seen.
    fn update_to_newest(&self) {
        let away = self.far_from_end();
        self.to_newest.set_visible(away);
        if !away {
            self.arrived.set(0);
        }
        let count = self.arrived.get();
        let label = match count {
            0 => String::new(),
            1..100 => count.to_string(),
            _ => "99+".to_owned(),
        };
        self.to_newest_count.set_label(&label);
        self.to_newest_count.set_visible(away && count > 0);
        self.place_count();
    }

    fn place_count(&self) {
        place_count(&self.to_newest_count, &self.to_newest);
    }

    fn go_to_newest(self: &Rc<Self>) {
        // A flick still gliding would go on from where it was.
        self.scroller.set_kinetic_scrolling(false);
        self.scroller.set_kinetic_scrolling(true);
        self.arrived.set(0);
        self.scroll_to_end();
        self.update_to_newest();
    }

    fn near_end(&self) -> bool {
        let adj = self.scroller.vadjustment();
        adj.upper() - adj.page_size() - adj.value() < 80.0
    }

    fn scroll_to_end(self: &Rc<Self>) {
        self.stuck.set(true);
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            let Some(this) = weak.upgrade() else { return };
            let adj = this.scroller.vadjustment();
            let end = adj.upper() - adj.page_size();
            // Already on its way there: it goes on, to the new end.
            if let Some(easing) = this.easing.borrow().as_ref()
                && easing.state() == adw::AnimationState::Playing
            {
                easing.set_value_to(end);
                return;
            }
            let from = adj.value();
            if this.ease_next.take() && end > from && end - from < adj.page_size() {
                let weak = Rc::downgrade(&this);
                let target = adw::CallbackAnimationTarget::new(move |value| {
                    if let Some(this) = weak.upgrade() {
                        this.following.set(true);
                        this.scroller.vadjustment().set_value(value);
                        this.following.set(false);
                    }
                });
                let easing = adw::TimedAnimation::new(&this.scroller, from, end, 200, target);
                easing.play();
                this.easing.replace(Some(easing));
                return;
            }
            this.following.set(true);
            adj.set_value(end);
            this.following.set(false);
        });
    }

    /// On a phone the box grows less before it scrolls.
    pub fn set_narrow(&self, narrow: bool) {
        self.entry.set_narrow(narrow);
        if narrow {
            self.messages.add_css_class("narrow");
        } else {
            self.messages.remove_css_class("narrow");
        }
        self.call_bars.widget.set_visible(narrow);
    }

    /// Puts the conversation's draft back in the box, unless something is
    /// already being written there.
    fn restore_draft(self: &Rc<Self>) {
        let (proxy, weak) = (self.proxy.clone(), Rc::downgrade(self));
        glib::spawn_future_local(async move {
            let Ok(draft) = run(async move { proxy.draft().await }).await else {
                return;
            };
            let Some(this) = weak.upgrade() else { return };
            *this.draft.borrow_mut() = draft.clone();
            if draft.is_empty() || !this.entry.text().is_empty() {
                return;
            }
            this.restoring.set(true);
            this.entry.set_text(&draft);
            this.restoring.set(false);
        });
    }

    /// Keeps the draft a moment after typing stops.
    fn draft_soon(self: &Rc<Self>) {
        if let Some(id) = self.draft_timer.take() {
            id.remove();
        }
        let weak = Rc::downgrade(self);
        let id = glib::timeout_add_local_once(std::time::Duration::from_secs(1), move || {
            if let Some(this) = weak.upgrade() {
                this.draft_timer.take();
                this.save_draft();
            }
        });
        *self.draft_timer.borrow_mut() = Some(id);
    }

    /// Keeps what's in the box as this conversation's draft, now: when
    /// switching chats or sending. A correction being written isn't a
    /// draft.
    pub fn save_draft(&self) {
        self.keep_draft(false);
    }

    /// As save_draft, waiting until it's kept: the window is closing.
    pub fn save_draft_and_wait(&self) {
        self.keep_draft(true);
    }

    fn keep_draft(&self, wait: bool) {
        if let Some(id) = self.draft_timer.take() {
            id.remove();
        }
        if matches!(*self.mode.borrow(), Mode::Edit(_)) {
            return;
        }
        let text = self.entry.text();
        let text = if text.trim().is_empty() {
            String::new()
        } else {
            text
        };
        if *self.draft.borrow() == text {
            return;
        }
        *self.draft.borrow_mut() = text.clone();
        let proxy = self.proxy.clone();
        if wait {
            let _ = client::runtime().block_on(async move {
                tokio::time::timeout(std::time::Duration::from_secs(2), proxy.set_draft(&text))
                    .await
            });
            return;
        }
        glib::spawn_future_local(async move {
            let _ = run(async move { proxy.set_draft(&text).await }).await;
        });
    }

    fn send(self: &Rc<Self>) {
        let body = self.entry.text().to_string();
        let mode = self.mode.borrow().clone();
        let editing = matches!(mode, Mode::Edit(_));
        if body.trim().is_empty() && (editing || self.tray.is_empty()) {
            return;
        }
        // Done with the emoji for this one; one chosen to react stays.
        if self.panel.is_for_writing() {
            self.panel.close();
        }
        // Files first, each a message of its own, then the text.
        let (files, compress) = if editing {
            (Vec::new(), false)
        } else {
            self.tray.take()
        };
        // Those picked after "@" and still named in it, to say so.
        let mentions: Vec<String> = self
            .completer
            .borrow()
            .as_ref()
            .map(|c| c.take_chosen())
            .unwrap_or_default()
            .into_iter()
            .filter(|nick| crate::styling::contains_word(&body, nick))
            .collect();
        let spoiler =
            (!editing && self.spoiler_on()).then(|| self.spoiler_subject.text().trim().to_owned());
        self.spoiler.change_state(&false.to_variant());
        self.entry.set_text("");
        // Sent: no longer a draft.
        self.save_draft();
        self.set_mode(Mode::New);
        // Keep typing after tapping Send, as with Enter.
        self.entry.grab_focus();
        let proxy = self.proxy.clone();
        let window = self.window.clone();
        let entry = self.entry.clone();
        let tray = self.tray.clone();
        glib::spawn_future_local(async move {
            let mut files = files.into_iter();
            while let Some(file) = files.next() {
                match attach::send(&proxy, &file, compress).await {
                    Ok(()) => tray.sent(&file),
                    Err(e) => {
                        tray.toast(&fill(
                            &gettext("Not sent: {error}"),
                            &[("error", &client::explain(&e))],
                        ));
                        // What's left waits again, and so does the text.
                        let mut back = vec![file];
                        back.extend(files);
                        tray.put_back(back);
                        if entry.text().is_empty() {
                            entry.set_text(&body);
                        }
                        return;
                    }
                }
            }
            if body.trim().is_empty() {
                return;
            }
            let text = body.clone();
            let sent = run(async move {
                match mode {
                    Mode::Edit(id) => proxy.correct(&id, &text).await,
                    Mode::Reply(id) => {
                        let mut options = HashMap::from([("reply-to", Value::from(id.as_str()))]);
                        if !mentions.is_empty() {
                            options.insert("mentions", Value::from(mentions));
                        }
                        if let Some(subject) = &spoiler {
                            options.insert("spoiler", Value::from(subject.as_str()));
                        }
                        proxy.send(&text, options).await.map(|_| ())
                    }
                    Mode::New => {
                        let mut options = HashMap::new();
                        if !mentions.is_empty() {
                            options.insert("mentions", Value::from(mentions));
                        }
                        if let Some(subject) = &spoiler {
                            options.insert("spoiler", Value::from(subject.as_str()));
                        }
                        proxy.send(&text, options).await.map(|_| ())
                    }
                }
            })
            .await;
            if let Err(e) = sent {
                if let Some(window) = window.upgrade() {
                    window.toast(&fill(
                        &gettext("Not sent: {error}"),
                        &[("error", &client::explain(&e))],
                    ));
                }
                // Give the text back rather than lose it.
                if entry.text().is_empty() {
                    entry.set_text(&body);
                }
            }
        });
        // Down to it only from about the newest messages, where it will
        // show: someone scrolled back to read stays there. A third of a
        // screen allows for a wheel that scrolls at a touch.
        let adj = self.scroller.vadjustment();
        let from_end = adj.upper() - adj.page_size() - adj.value();
        if self.stuck.get() || from_end < (adj.page_size() / 3.0).max(80.0) {
            self.scroll_to_end();
        }
    }
}

/// A shared location: a pin, its coordinates, and buttons to open it in
/// the maps app or copy it. Nothing is fetched to draw it.
fn location_card(place: &crate::styling::Geo, link: &str) -> gtk::Widget {
    let card = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(8)
        .css_classes(["location"])
        .build();
    let top = gtk::Box::builder().spacing(12).build();
    top.append(
        &gtk::Image::builder()
            .icon_name("mark-location-symbolic")
            .pixel_size(20)
            .valign(gtk::Align::Center)
            .css_classes(["location-pin"])
            .build(),
    );
    let words = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .valign(gtk::Align::Center)
        .build();
    words.append(
        &gtk::Label::builder()
            .label(gettext("Location"))
            .xalign(0.0)
            .css_classes(["heading"])
            .build(),
    );
    let mut detail = place.degrees();
    if let Some(u) = place.uncertainty {
        detail.push('\n');
        detail.push_str(&fill(
            &gettext("Within {metres} m"),
            &[("metres", &u.round().to_string())],
        ));
    }
    words.append(
        &gtk::Label::builder()
            .label(&detail)
            .xalign(0.0)
            .selectable(false)
            .css_classes(["caption", "dim-label"])
            .build(),
    );
    top.append(&words);
    card.append(&top);

    let buttons = gtk::Box::builder().spacing(6).build();
    let open = gtk::Button::builder()
        .child(
            &adw::ButtonContent::builder()
                .icon_name("mark-location-symbolic")
                .label(gettext("Open in Maps"))
                .build(),
        )
        .hexpand(true)
        .build();
    let link = link.to_owned();
    open.connect_clicked(move |b| {
        let window = b.root().and_downcast::<gtk::Window>();
        gtk::UriLauncher::new(&link).launch(window.as_ref(), gtk::gio::Cancellable::NONE, |_| {});
    });
    buttons.append(&open);
    let copy = gtk::Button::builder()
        .icon_name("edit-copy-symbolic")
        .tooltip_text(gettext("Copy Coordinates"))
        .build();
    let coordinates = format!("{:.5}, {:.5}", place.latitude, place.longitude);
    copy.connect_clicked(move |b| b.clipboard().set_text(&coordinates));
    buttons.append(&copy);
    card.append(&buttons);
    card.upcast()
}

/// Lays out runs of a message's text into `into`, those quoted deeper
/// than `level` inside a quote box: consecutive quoted runs share one box,
/// so its bar runs unbroken past the deeper quotes within it.
fn quote_tree(
    into: &gtk::Box,
    runs: &[(usize, String)],
    level: usize,
    label: &dyn Fn(&str) -> gtk::Widget,
) {
    let mut i = 0;
    while i < runs.len() {
        if runs[i].0 <= level {
            into.append(&label(&runs[i].1));
            i += 1;
            continue;
        }
        let end = runs[i..]
            .iter()
            .position(|(depth, _)| *depth <= level)
            .map_or(runs.len(), |n| i + n);
        let quote = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .css_classes(["quote", "caption"])
            .build();
        quote_tree(&quote, &runs[i..end], level + 1, label);
        into.append(&quote);
        i = end;
    }
}

/// What a spoiler shows until it's opened: that it is one, what it's
/// about if it says, and that it opens.
fn spoiler_cover(hint: &str) -> gtk::Button {
    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .build();
    content.append(
        &gtk::Label::builder()
            .label(spoiler_line(hint))
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .css_classes(["heading"])
            .build(),
    );
    content.append(
        &gtk::Label::builder()
            .label(gettext("Click to show"))
            .xalign(0.0)
            .css_classes(["caption", "dim-label"])
            .build(),
    );
    gtk::Button::builder()
        .child(&content)
        .halign(gtk::Align::Start)
        .css_classes(["spoiler-cover"])
        .build()
}

/// What a spoiler says in place of what it says.
pub fn spoiler_line(hint: &str) -> String {
    if hint.trim().is_empty() {
        gettext("Spoiler")
    } else {
        fill(&gettext("Spoiler: {subject}"), &[("subject", hint.trim())])
    }
}

/// The share menu: a file always, a photo and video with a camera, audio
/// with a microphone, and where you are.
/// What the + offers: whether there's a camera and a microphone, and
/// whether Enter sends.
fn fill_attach_menu(menu: &gtk::gio::Menu, (camera, microphone, sends): (bool, bool, bool)) {
    menu.remove_all();
    menu.append(Some(&gettext("Choose _File…")), Some("attach.file"));
    menu.append(Some(&gettext("_Emoji…")), Some("attach.emoji"));
    if sends {
        // For keyboards on the screen, which have no Shift+Enter.
        menu.append(Some(&gettext("_New Line")), Some("attach.new-line"));
    }
    let kinds = gtk::gio::Menu::new();
    for (action, label, _) in crate::format::all() {
        // Shown as written: an underscore here is no mnemonic.
        let label = label.replace('_', "__");
        kinds.append(Some(&label), Some(&format!("attach.{action}")));
    }
    menu.append_submenu(Some(&gettext("Fo_rmatting")), &kinds);
    menu.append(Some(&gettext("Send as _Spoiler")), Some("attach.spoiler"));
    if camera {
        menu.append(Some(&gettext("Take _Photo…")), Some("attach.photo"));
    }
    if microphone {
        menu.append(Some(&gettext("Record _Audio…")), Some("attach.audio"));
    }
    if camera {
        menu.append(Some(&gettext("Record _Video…")), Some("attach.video"));
    }
    menu.append(Some(&gettext("_Location…")), Some("attach.location"));
}

/// The clipboard's contents in one format, as bytes.
async fn read_clipboard(clipboard: &gdk::Clipboard, mime: &str) -> Option<Vec<u8>> {
    let (stream, _) = clipboard
        .read_future(&[mime], glib::Priority::DEFAULT)
        .await
        .ok()?;
    let mut out = Vec::new();
    loop {
        let chunk = stream
            .read_bytes_future(64 * 1024, glib::Priority::DEFAULT)
            .await
            .ok()?;
        if chunk.is_empty() {
            break;
        }
        out.extend_from_slice(&chunk);
        // No more than any server takes.
        if out.len() > 100 * 1024 * 1024 {
            return None;
        }
    }
    Some(out)
}

/// Opens a downloaded file with the app the user chose for its type.
pub(crate) fn open_file(path: &str) {
    if path.is_empty() {
        return;
    }
    let file = gtk::gio::File::for_path(path);
    gtk::FileLauncher::new(Some(&file)).launch(
        None::<&gtk::Window>,
        gtk::gio::Cancellable::NONE,
        |_| {},
    );
}

/// What a message with a thumbnail shows, for saying so: "Video" or
/// "Image".
/// "Show Image", "Hide Video" and the like, for a picture's toggle.
fn picture_action(kind: &str, show: bool) -> String {
    match (kind, show) {
        ("Video", true) => gettext("Show Video"),
        ("Video", false) => gettext("Hide Video"),
        (_, true) => gettext("Show Image"),
        (_, false) => gettext("Hide Image"),
    }
}

/// Which kind of picture a message shows: "Video" or "Image" (not shown
/// as such; see picture_action).
fn shown_kind(m: &Dict) -> &'static str {
    if text(m, "file-mime").starts_with("video/") {
        "Video"
    } else {
        "Image"
    }
}

/// A picture or video shown, and its thumbnail's size.
type Thumb = (glib::WeakRef<gtk::Widget>, (i32, i32));

/// The least room a hidden picture's placeholder takes, for its words.
const HIDDEN_MIN: (i32, i32) = (130, 100);

fn text(dict: &Dict, key: &str) -> String {
    dict.get(key)
        .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
        .unwrap_or_default()
}

fn flag(dict: &Dict, key: &str) -> bool {
    dict.get(key)
        .and_then(|v| bool::try_from(v).ok())
        .unwrap_or(false)
}

fn reactions(dict: &Dict) -> HashMap<String, Vec<String>> {
    dict.get("reactions")
        .and_then(|v: &OwnedValue| {
            HashMap::<String, Vec<String>>::try_from(v.try_clone().ok()?).ok()
        })
        .unwrap_or_default()
}

/// The chat's title in the header: the peer's picture with their name and
/// address beside it, left-aligned.
#[derive(Clone)]
struct HeaderTitle {
    widget: gtk::Box,
    avatar: adw::Avatar,
    title: gtk::Label,
    subtitle: gtk::Label,
    /// The subtitle, or typing dots in its place.
    under: gtk::Stack,
}

impl HeaderTitle {
    fn new() -> Self {
        let avatar = adw::Avatar::new(32, None, true);
        let title = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["title"])
            .build();
        let subtitle = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["subtitle"])
            .build();
        let dots = typing_dots();
        dots.set_halign(gtk::Align::Start);
        dots.set_tooltip_text(Some(&gettext("Typing…")));
        dots.add_css_class("typing");
        let under = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .visible(false)
            .build();
        under.add_named(&subtitle, Some("subtitle"));
        under.add_named(&dots, Some("typing"));
        let labels = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .valign(gtk::Align::Center)
            .build();
        labels.append(&title);
        labels.append(&under);
        let widget = gtk::Box::builder()
            .spacing(10)
            .margin_start(4)
            .css_classes(["chat-title"])
            .build();
        widget.append(&avatar);
        widget.append(&labels);
        Self {
            widget,
            avatar,
            title,
            subtitle,
            under,
        }
    }

    fn set_title(&self, title: &str) {
        self.title.set_label(title);
        self.avatar.set_text(Some(title));
    }

    fn set_subtitle(&self, subtitle: &str) {
        self.subtitle.set_label(subtitle);
        self.update_under();
    }

    fn show_typing(&self, on: bool) {
        let name = if on { "typing" } else { "subtitle" };
        if self.under.visible_child_name().as_deref() != Some(name) {
            self.under.set_visible_child_name(name);
        }
        self.update_under();
    }

    /// The line under the name only when there's something on it.
    fn update_under(&self) {
        let typing = self.under.visible_child_name().as_deref() == Some("typing");
        self.under
            .set_visible(typing || !self.subtitle.label().is_empty());
    }
}

/// The box to write in: grows with what's written (up to a few lines, then
/// scrolls), Enter sends and Shift+Enter starts a new line.
#[derive(Clone)]
struct Composer {
    widget: gtk::Widget,
    view: gtk::TextView,
    placeholder: gtk::Label,
    scroller: gtk::ScrolledWindow,
    /// How many lines the box grows to before it scrolls: fewer on a phone.
    max_lines: Rc<Cell<i32>>,
    /// Underlines misspelt words and offers corrections in the context
    /// menu. Kept here so it lives as long as the box.
    _spelling: libspelling::TextBufferAdapter,
    /// Sees keys before Enter sends: a list of names being offered takes
    /// Enter, Tab, the arrows and Escape (true when it did).
    intercept: Rc<RefCell<Option<KeyFilter>>>,
}

/// Takes a key, or lets it go on (false).
type KeyFilter = Box<dyn Fn(gdk::Key) -> bool>;

/// The lock shown when messages go out unencrypted.
const UNENCRYPTED_ICON: &str = "padlock-exclamation-symbolic";

impl Composer {
    /// Lines before the box scrolls, on a desktop and on a phone.
    const DESKTOP_LINES: i32 = 10;
    const PHONE_LINES: i32 = 6;

    fn new() -> Self {
        // A GtkSourceView buffer only because libspelling needs one: no
        // syntax highlighting, and no style scheme so the box keeps the
        // app's own colours.
        let buffer = sourceview5::Buffer::builder()
            .highlight_syntax(false)
            .highlight_matching_brackets(false)
            .build();
        sourceview5::prelude::BufferExt::set_style_scheme(
            &buffer,
            None::<&sourceview5::StyleScheme>,
        );
        let spelling =
            libspelling::TextBufferAdapter::new(&buffer, &libspelling::Checker::default());
        spelling.set_enabled(true);
        let view = sourceview5::View::builder()
            .buffer(&buffer)
            .wrap_mode(gtk::WrapMode::WordChar)
            .accepts_tab(false)
            .input_hints(gtk::InputHints::SPELLCHECK | gtk::InputHints::EMOJI)
            .top_margin(8)
            .bottom_margin(8)
            // Close to the + before it.
            .left_margin(0)
            .right_margin(6)
            .css_classes(["composer-text"])
            .extra_menu(&spelling.menu_model())
            .build();
        view.insert_action_group("spelling", Some(&spelling));
        let view: gtk::TextView = view.upcast();
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::External)
            .propagate_natural_height(true)
            .hexpand(true)
            .child(&view)
            .build();
        let placeholder = gtk::Label::builder()
            .label(gettext("Message"))
            .xalign(0.0)
            .halign(gtk::Align::Start)
            .valign(gtk::Align::Start)
            .margin_start(1)
            .margin_top(8)
            .can_target(false)
            .css_classes(["dim-label"])
            .build();
        let overlay = gtk::Overlay::builder()
            .child(&scroller)
            .hexpand(true)
            .css_classes(["composer-box"])
            .build();
        overlay.add_overlay(&placeholder);
        let composer = Self {
            widget: overlay.upcast(),
            view,
            placeholder,
            scroller,
            max_lines: Rc::new(Cell::new(Self::DESKTOP_LINES)),
            _spelling: spelling,
            intercept: Rc::default(),
        };
        let placeholder = composer.placeholder.clone();
        let this = composer.clone();
        composer.view.buffer().connect_changed(move |b| {
            placeholder.set_visible(b.char_count() == 0);
            let this = this.clone();
            glib::idle_add_local_once(move || this.fit());
        });
        // While the text fits there is nothing to scroll, but the text
        // view still scrolls to the cursor when a line is added, before the
        // box has grown to take it, and stays there once it has: the first
        // line slides out of sight and a gap opens below the last.
        let scroller = composer.scroller.clone();
        let adj = composer.scroller.vadjustment();
        let settle = move |adj: &gtk::Adjustment| {
            if scroller.vscrollbar_policy() == gtk::PolicyType::External && adj.value() != 0.0 {
                adj.set_value(0.0);
            }
        };
        adj.connect_value_changed(settle.clone());
        adj.connect_changed(settle);
        composer.fit();
        // Once it shows, with a width to break lines at: a long draft put
        // back before then gets its scrollbar.
        let this = composer.clone();
        composer.view.connect_map(move |_| {
            let this = this.clone();
            glib::idle_add_local_once(move || this.fit());
        });
        composer
    }

    /// Phone or desktop: how far the box grows before it scrolls.
    fn set_narrow(&self, narrow: bool) {
        self.max_lines.set(if narrow {
            Self::PHONE_LINES
        } else {
            Self::DESKTOP_LINES
        });
        self.fit();
    }

    /// Grows the box with the text up to its lines, then scrolls; no
    /// scrollbar until then, since even unused it makes the box taller.
    fn fit(&self) {
        let (_, line) = self.view.create_pango_layout(Some("X")).pixel_size();
        let line = if line > 0 { line } else { 20 };
        let most = line * self.max_lines.get() + self.view.top_margin() + self.view.bottom_margin();
        self.scroller.set_max_content_height(most);
        // Not on the screen yet: there's no telling where lines break. (It's
        // measured again once it shows.)
        if self.view.width() == 0 {
            return;
        }
        let (_, natural, _, _) = self
            .view
            .measure(gtk::Orientation::Vertical, self.view.width());
        self.scroller.set_vscrollbar_policy(if natural > most {
            gtk::PolicyType::Automatic
        } else {
            gtk::PolicyType::External
        });
    }

    fn text(&self) -> String {
        let buffer = self.view.buffer();
        buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), false)
            .to_string()
    }

    /// Replaces the text, leaving the cursor at its end.
    fn set_text(&self, text: &str) {
        let buffer = self.view.buffer();
        buffer.set_text(text);
        buffer.place_cursor(&buffer.end_iter());
    }

    /// Inserts whole lines at the cursor, starting a new line first if the
    /// cursor is within one, and leaves the cursor after them.
    fn insert_at_cursor(&self, lines: &str) {
        let buffer = self.view.buffer();
        let cursor = buffer.iter_at_mark(&buffer.get_insert());
        if !cursor.starts_line() {
            buffer.insert_at_cursor("\n");
        }
        buffer.insert_at_cursor(lines);
        self.view.scroll_mark_onscreen(&buffer.get_insert());
    }

    fn grab_focus(&self) {
        self.view.grab_focus();
    }

    /// Formats what's selected, or makes a place to write in.
    fn format(&self, kind: crate::format::Kind) {
        let buffer = self.view.buffer();
        let (from, to) = match buffer.selection_bounds() {
            Some((a, b)) => (a.offset(), b.offset()),
            None => {
                let at = buffer.iter_at_mark(&buffer.get_insert()).offset();
                (at, at)
            }
        };
        let count = |n: i32| usize::try_from(n).unwrap_or(0);
        let change = crate::format::change(&self.text(), count(from), count(to), kind);
        let iter = |at: usize| buffer.iter_at_offset(i32::try_from(at).unwrap_or(i32::MAX));
        // Undone all at once.
        buffer.begin_user_action();
        let (mut from, mut to) = (iter(change.part.0), iter(change.part.1));
        buffer.delete(&mut from, &mut to);
        buffer.insert(&mut from, &change.text);
        buffer.end_user_action();
        buffer.select_range(&iter(change.select.1), &iter(change.select.0));
        self.view.scroll_mark_onscreen(&buffer.get_insert());
    }

    fn clipboard(&self) -> gdk::Clipboard {
        self.view.clipboard()
    }

    fn connect_changed(&self, f: impl Fn(&str) + 'static) {
        let this = self.clone();
        self.view.buffer().connect_changed(move |_| f(&this.text()));
    }

    /// Enter (without Shift) sends, or only with Ctrl if `new_line`.
    fn connect_activate(&self, new_line: impl Fn() -> bool + 'static, f: impl Fn() + 'static) {
        let keys = gtk::EventControllerKey::builder()
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        let intercept = self.intercept.clone();
        keys.connect_key_pressed(move |_, key, _, state| {
            if intercept.borrow().as_ref().is_some_and(|f| f(key)) {
                return glib::Propagation::Stop;
            }
            let enter = matches!(key, gdk::Key::Return | gdk::Key::KP_Enter);
            let sends = !state.contains(gdk::ModifierType::SHIFT_MASK)
                && (state.contains(gdk::ModifierType::CONTROL_MASK) || !new_line());
            if enter && sends {
                f();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        self.view.add_controller(keys);
    }

    fn add_controller(&self, controller: impl IsA<gtk::EventController>) {
        self.view.add_controller(controller);
    }
}

/// Replaces a message row's only child.
fn set_child(row: &gtk::Box, child: &gtk::Widget) {
    while let Some(old) = row.first_child() {
        row.remove(&old);
    }
    row.append(child);
}

/// Part of a long message around the first word searched for.
fn snippet(body: &str, words: &[String]) -> String {
    const BEFORE: usize = 40;
    let lower = body.to_lowercase();
    // Lowercasing kept the byte positions only if it kept the length.
    let at = if lower.len() == body.len() {
        words.iter().filter_map(|w| lower.find(w.as_str())).min()
    } else {
        None
    };
    let flat: String = match at {
        Some(at) if body[..at].chars().count() > BEFORE => {
            let start = body[..at]
                .char_indices()
                .rev()
                .nth(BEFORE - 1)
                .map_or(0, |(i, _)| i);
            // From the start of a word.
            let start = body[start..at]
                .find(char::is_whitespace)
                .map_or(start, |i| start + i + 1);
            format!("…{}", &body[start..])
        }
        _ => body.to_owned(),
    };
    flat.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The text as markup, with the words searched for in bold.
fn highlighted(body: &str, words: &[String]) -> String {
    let lower = body.to_lowercase();
    if lower.len() != body.len() {
        return glib::markup_escape_text(body).to_string();
    }
    let mut marks = vec![false; body.len()];
    for w in words.iter().filter(|w| !w.is_empty()) {
        let mut from = 0;
        while let Some(i) = lower[from..].find(w.as_str()) {
            let start = from + i;
            marks[start..start + w.len()]
                .iter_mut()
                .for_each(|m| *m = true);
            from = start + w.len();
        }
    }
    let mut out = String::new();
    let mut bold = false;
    for (i, c) in body.char_indices() {
        if marks[i] != bold {
            out.push_str(if marks[i] { "<b>" } else { "</b>" });
            bold = marks[i];
        }
        out.push_str(&glib::markup_escape_text(c.encode_utf8(&mut [0; 4])));
    }
    if bold {
        out.push_str("</b>");
    }
    out
}

fn time_of(m: &Dict) -> String {
    let ms = m
        .get("timestamp")
        .and_then(|v| i64::try_from(v).ok())
        .unwrap_or(0);
    crate::timefmt::message(ms)
}

/// A picture file as a texture for an avatar, or None.
fn texture(path: &str) -> Option<gdk::Texture> {
    (!path.is_empty())
        .then(|| gdk::Texture::from_filename(path).ok())
        .flatten()
}

/// Delivered: one check; read: two, overlapping (Dino's). Sending shows
/// as a dimmed bubble instead, and sent to the server needs no mark.
fn state_icon(state: &str) -> &'static str {
    match state {
        "received" => "message-delivered-symbolic",
        "displayed" => "message-read-symbolic",
        "failed" => "dialog-warning-symbolic",
        _ => "",
    }
}

fn state_name(state: &str) -> String {
    match state {
        "pending" => gettext("Sending"),
        "sent" => gettext("Sent to the server"),
        "received" => gettext("Delivered"),
        "displayed" => gettext("Read"),
        "failed" => gettext("Not sent"),
        _ => String::new(),
    }
}
