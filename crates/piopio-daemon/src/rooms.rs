//! Group chats (XEP-0045), their history from the room's archive
//! (XEP-0313) and the bookmarks that say which ones to join (XEP-0402).
//!
//! A room is a conversation of kind "room" whose peer is the room's JID.
//! Besides `net.dunevent.Piopio.Conversation` it carries
//! `net.dunevent.Piopio.Room`: our nickname, the subject, whether we are in,
//! and who else is.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::Ordering;

use tokio::sync::Mutex;
use tokio_xmpp::jid::{BareJid, Jid};
use tokio_xmpp::minidom::Element;
use tokio_xmpp::parsers::iq::Iq;
use tokio_xmpp::parsers::mam;
use tokio_xmpp::parsers::muc::Muc;
use tokio_xmpp::parsers::muc::muc::History;
use tokio_xmpp::parsers::muc::user::Status;
use tokio_xmpp::parsers::ns;
use tokio_xmpp::parsers::presence::{Presence, Type as PresenceType};
use tokio_xmpp::parsers::rsm::SetQuery;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Str};

use crate::access;
use crate::i18n::gettext;
use crate::pep::n;
use crate::session::{Session, Shared, new_id};
use crate::store::RoomRow;

pub const BOOKMARKS: &str = "urn:xmpp:bookmarks:1";
const ROOM_API_VERSION: u32 = 1;
/// Messages fetched from a room's archive when we first join it.
const FIRST_JOIN_MESSAGES: usize = 50;
const MAX_CATCH_UP_PAGES: usize = 20;

#[derive(Clone, Debug, Default)]
pub struct Occupant {
    /// The occupant's real JID, when the room shows it to us.
    pub jid: String,
    pub role: String,
    pub affiliation: String,
    pub show: String,
}

/// A room as it is right now (not stored).
#[derive(Clone, Debug, Default)]
pub struct Live {
    pub conversation: i64,
    pub path: Option<OwnedObjectPath>,
    pub nick: String,
    /// joining, joined, error or left.
    pub state: String,
    pub error: String,
    /// Why the room put us out, when it did: kicked, banned, shutdown or
    /// membership (lost it); otherwise empty.
    pub removed: String,
    pub subject: String,
    pub occupants: BTreeMap<String, Occupant>,
    /// Whether joining was already retried (see presence errors).
    pub retried: bool,
    /// Members-only and non-anonymous: messages can be OMEMO encrypted.
    pub private: bool,
    /// Only members can join.
    pub members_only: bool,
    /// Everyone affiliated with a private room (they get our keys).
    pub members: Vec<BareJid>,
    /// If we create this room, make it private (members only, real JIDs
    /// visible to members), as needed for OMEMO.
    pub create_private: bool,
}

/// The account's rooms, by room JID.
#[derive(Default)]
pub struct Rooms {
    live: Mutex<HashMap<String, Live>>,
}

impl Rooms {
    pub async fn get(&self, room: &str) -> Option<Live> {
        self.live.lock().await.get(room).cloned()
    }

    /// Our nickname in `room`, if it is one of our rooms.
    pub async fn nick(&self, room: &str) -> Option<String> {
        self.live.lock().await.get(room).map(|l| l.nick.clone())
    }

    /// A new XMPP session: nobody is in any room until joined again.
    pub async fn new_session(&self) {
        for live in self.live.lock().await.values_mut() {
            live.occupants.clear();
            if live.state == "joined" {
                live.state = "joining".into();
            }
        }
    }

    /// The private rooms `jid` is a member of.
    pub async fn private_with(&self, jid: &BareJid) -> Vec<BareJid> {
        self.live
            .lock()
            .await
            .iter()
            .filter(|(_, l)| l.private && l.members.contains(jid))
            .filter_map(|(room, _)| room.parse().ok())
            .collect()
    }

    pub async fn is_room(&self, room: &str) -> bool {
        self.live.lock().await.contains_key(room)
    }

    async fn update<R>(&self, room: &str, f: impl FnOnce(&mut Live) -> R) -> Option<R> {
        self.live.lock().await.get_mut(room).map(f)
    }
}

fn str_value(s: impl Into<String>) -> OwnedValue {
    OwnedValue::from(Str::from(s.into()))
}

fn lower(debug: impl std::fmt::Debug) -> String {
    format!("{debug:?}").to_lowercase()
}

/// Exports a stored room on the bus (at startup, or when first joined).
pub async fn export(session: &Session, conversation: i64, path: OwnedObjectPath, peer: &str) {
    let room = session.store.room(conversation).await.ok().flatten();
    let nick = room
        .as_ref()
        .map(|r| r.nick.clone())
        .unwrap_or_else(|| default_nick(session));
    let state = if room.as_ref().is_some_and(|r| r.autojoin) {
        "joining"
    } else {
        "left"
    };
    session.rooms.live.lock().await.insert(
        peer.to_owned(),
        Live {
            conversation,
            path: Some(path.clone()),
            nick,
            state: state.into(),
            ..Default::default()
        },
    );
    let object = RoomObject {
        session: session.clone(),
        room: peer.to_owned(),
    };
    let _ = session.bus.object_server().at(&path, object).await;
}

pub async fn unexport(session: &Shared, path: &OwnedObjectPath) {
    let _ = session
        .bus
        .object_server()
        .remove::<RoomObject, _>(path)
        .await;
}

fn default_nick(session: &Shared) -> String {
    session
        .jid
        .node()
        .map(|n| n.to_string())
        .unwrap_or_else(|| "piopio".into())
}

/// Joins `room` (creating its conversation), remembers it and bookmarks it.
pub async fn join(
    session: &Session,
    room: &BareJid,
    nick: Option<String>,
    password: String,
) -> anyhow::Result<OwnedObjectPath> {
    join_with(session, room, nick, password, false).await
}

/// Like `join`; `private` makes a room we create members-only and
/// non-anonymous, so it can be encrypted.
pub async fn join_with(
    session: &Session,
    room: &BareJid,
    nick: Option<String>,
    password: String,
    private: bool,
) -> anyhow::Result<OwnedObjectPath> {
    let (conversation, path) = session
        .conversations
        .get_kind(session, room, "room")
        .await?;
    session
        .rooms
        .update(room.as_str(), |l| l.create_private = private)
        .await;
    let mut row = session
        .store
        .room(conversation)
        .await?
        .unwrap_or_else(|| RoomRow {
            conversation_id: conversation,
            nick: default_nick(session),
            password: String::new(),
            name: String::new(),
            autojoin: true,
            mam_last_id: None,
            room_name: String::new(),
        });
    if let Some(nick) = nick.filter(|n| !n.trim().is_empty()) {
        row.nick = nick.trim().to_owned();
    }
    if !password.is_empty() {
        row.password = password;
    }
    row.autojoin = true;
    session.store.set_room(row.clone()).await?;
    let nick = row.nick.clone();
    session
        .rooms
        .update(room.as_str(), |l| {
            l.nick = nick;
            l.state = "joining".into();
            l.error.clear();
            l.removed.clear();
        })
        .await;
    room_changed(session, room.as_str()).await;
    send_join(session, room, &row).await;
    let s = session.clone();
    let bookmark = row.clone();
    let room = room.clone();
    tokio::spawn(async move { publish_bookmark(&s, &room, &bookmark).await });
    Ok(path)
}

async fn send_join(session: &Shared, room: &BareJid, row: &RoomRow) {
    if !session.is_online() {
        return;
    }
    let Ok(to) = format!("{room}/{}", row.nick).parse::<Jid>() else {
        set_error(session, room.as_str(), "That nickname can't be used").await;
        return;
    };
    // History comes from the room's archive, so ask for none here.
    let muc = Muc {
        password: (!row.password.is_empty()).then(|| row.password.clone()),
        history: Some(History {
            maxchars: Some(0),
            maxstanzas: None,
            seconds: None,
            since: None,
        }),
    };
    let presence = Presence::available().with_to(to).with_payload(muc);
    session.send(presence).await;
}

/// Leaves `room`; it stays in the list with its history, and its bookmark
/// stops joining it automatically.
pub async fn leave(session: &Session, room: &BareJid) {
    let Some(live) = session.rooms.get(room.as_str()).await else {
        return;
    };
    if let Ok(Some(mut row)) = session.store.room(live.conversation).await {
        row.autojoin = false;
        let _ = session.store.set_room(row.clone()).await;
        let s = session.clone();
        let room2 = room.clone();
        tokio::spawn(async move { publish_bookmark(&s, &room2, &row).await });
    }
    leave_here(session, room).await;
}

/// Leaves on this device only, the bookmark as it is: another device of
/// ours left (or removed the bookmark), so this one follows.
async fn leave_here(session: &Session, room: &BareJid) {
    let Some(live) = session.rooms.get(room.as_str()).await else {
        return;
    };
    if let Ok(Some(mut row)) = session.store.room(live.conversation).await
        && row.autojoin
    {
        row.autojoin = false;
        let _ = session.store.set_room(row).await;
    }
    if let Ok(to) = format!("{room}/{}", live.nick).parse::<Jid>() {
        session.send(Presence::unavailable().with_to(to)).await;
    }
    session
        .rooms
        .update(room.as_str(), |l| {
            l.state = "left".into();
            l.occupants.clear();
        })
        .await;
    room_changed(session, room.as_str()).await;
}

/// Leaves a room for good: out of the room, bookmark removed, forgotten.
pub async fn forget(session: &Session, room: &BareJid) {
    if let Some(live) = session.rooms.get(room.as_str()).await
        && live.state == "joined"
        && let Ok(to) = format!("{room}/{}", live.nick).parse::<Jid>()
    {
        session.send(Presence::unavailable().with_to(to)).await;
    }
    session.rooms.live.lock().await.remove(room.as_str());
    let retract = Element::builder("retract", ns::PUBSUB)
        .attr(n("node"), BOOKMARKS)
        .attr(n("notify"), "true")
        .append(
            Element::builder("item", ns::PUBSUB)
                .attr(n("id"), room.as_str())
                .build(),
        )
        .build();
    let _ = session
        .iq(crate::pep::set(None, crate::pep::pubsub(retract)))
        .await;
}

/// After every login: learn the bookmarks and join the rooms to join.
pub async fn online(session: &Session) {
    let pep = session.features.server_has(crate::features::PEP);
    if pep && let Some(items) = crate::pep::fetch_all(session, BOOKMARKS).await {
        for (id, conference) in items {
            bookmark_learned(session, &id, &conference).await;
        }
    }
    let rooms: Vec<(String, i64)> = session
        .rooms
        .live
        .lock()
        .await
        .iter()
        .map(|(k, v)| (k.clone(), v.conversation))
        .collect();
    for (room, conversation) in rooms {
        let Ok(Some(row)) = session.store.room(conversation).await else {
            continue;
        };
        let Ok(jid) = room.parse::<BareJid>() else {
            continue;
        };
        let joined = session
            .rooms
            .get(&room)
            .await
            .is_some_and(|l| l.state == "joined");
        if row.autojoin && !joined {
            send_join(session, &jid, &row).await;
        }
    }
}

/// A bookmark from the list or a notification: join the room if it says so.
async fn bookmark_learned(session: &Session, id: &str, conference: &Element) {
    if !conference.is("conference", BOOKMARKS) {
        return;
    }
    let Ok(room) = id.parse::<BareJid>() else {
        return;
    };
    let autojoin = matches!(conference.attr("autojoin"), Some("true" | "1"));
    let nick = conference
        .get_child("nick", BOOKMARKS)
        .map(|n| n.text())
        .filter(|n| !n.is_empty());
    let password = conference
        .get_child("password", BOOKMARKS)
        .map(|p| p.text())
        .unwrap_or_default();
    let name = conference.attr("name").unwrap_or("").to_owned();
    let known = session.rooms.get(room.as_str()).await;
    match (&known, autojoin) {
        (None, false) => {}
        (None, true) => {
            if let Err(e) = join_quietly(session, &room, nick, password, name).await {
                tracing::warn!(%room, "joining a bookmarked room: {e:#}");
            }
        }
        (Some(live), _) => {
            if let Ok(Some(mut row)) = session.store.room(live.conversation).await {
                let changed = row.autojoin != autojoin || (!name.is_empty() && row.name != name);
                row.autojoin = autojoin;
                if !name.is_empty() {
                    row.name = name;
                }
                if changed {
                    let _ = session.store.set_room(row.clone()).await;
                    retitle(session, room.as_str()).await;
                }
                if !autojoin && live.state != "left" {
                    // Left on another of our devices.
                    leave_here(session, &room).await;
                } else if autojoin && live.state == "left" {
                    send_join(session, &room, &row).await;
                    session
                        .rooms
                        .update(room.as_str(), |l| l.state = "joining".into())
                        .await;
                    room_changed(session, room.as_str()).await;
                }
            }
        }
    }
}

/// Joins without publishing a bookmark (it came from one).
async fn join_quietly(
    session: &Session,
    room: &BareJid,
    nick: Option<String>,
    password: String,
    name: String,
) -> anyhow::Result<()> {
    let (conversation, _) = session
        .conversations
        .get_kind(session, room, "room")
        .await?;
    let known = session.store.room(conversation).await?;
    let row = RoomRow {
        conversation_id: conversation,
        nick: nick.unwrap_or_else(|| default_nick(session)),
        password,
        name,
        autojoin: true,
        mam_last_id: known.as_ref().and_then(|r| r.mam_last_id.clone()),
        room_name: known.map(|r| r.room_name).unwrap_or_default(),
    };
    session.store.set_room(row.clone()).await?;
    let nick = row.nick.clone();
    session
        .rooms
        .update(room.as_str(), |l| {
            l.nick = nick;
            l.state = "joining".into();
        })
        .await;
    send_join(session, room, &row).await;
    Ok(())
}

async fn publish_bookmark(session: &Shared, room: &BareJid, row: &RoomRow) {
    let mut conference = Element::builder("conference", BOOKMARKS)
        .attr(n("autojoin"), if row.autojoin { "true" } else { "false" })
        .append(
            Element::builder("nick", BOOKMARKS)
                .append(row.nick.as_str())
                .build(),
        );
    if !row.name.is_empty() {
        conference = conference.attr(n("name"), row.name.as_str());
    }
    if !row.password.is_empty() {
        conference = conference.append(
            Element::builder("password", BOOKMARKS)
                .append(row.password.as_str())
                .build(),
        );
    }
    crate::pep::publish(
        session,
        BOOKMARKS,
        room.as_str(),
        conference.build(),
        crate::pep::PRIVATE_LIST,
    )
    .await;
}

/// A bookmarks notification from our own account. Returns true if handled.
pub async fn bookmark_event(session: &Session, from: Option<&Jid>, items: &Element) -> bool {
    if items.attr("node") != Some(BOOKMARKS) {
        return false;
    }
    if !session.is_own(from) {
        return true;
    }
    for retracted in items
        .children()
        .filter(|c| c.is("retract", ns::PUBSUB_EVENT))
    {
        if let Some(id) = retracted.attr("id")
            && let Ok(room) = id.parse::<BareJid>()
            && let Some(live) = session.rooms.get(room.as_str()).await
            && live.state != "left"
        {
            leave_here(session, &room).await;
        }
    }
    for item in items.children() {
        if item.is("item", ns::PUBSUB_EVENT)
            && let (Some(id), Some(conference)) = (item.attr("id"), item.children().next())
        {
            bookmark_learned(session, id, conference).await;
        }
    }
    true
}

async fn set_error(session: &Shared, room: &str, error: &str) {
    session
        .rooms
        .update(room, |l| {
            l.state = "error".into();
            l.error = error.to_owned();
        })
        .await;
    room_changed(session, room).await;
}

/// Handles presence from a room's occupants. Returns false if `presence`
/// isn't from one of our rooms.
pub async fn presence(session: &Session, presence: &Presence) -> bool {
    let Some(from) = &presence.from else {
        return false;
    };
    let room = from.to_bare();
    let Some(live) = session.rooms.get(room.as_str()).await else {
        return false;
    };
    let Some(nick) = from.resource().map(|r| r.to_string()) else {
        // Presence from the room itself (errors to a join without a nick).
        if presence.type_ == PresenceType::Error {
            set_error(
                session,
                room.as_str(),
                &gettext("The group chat refused to let you in"),
            )
            .await;
        }
        return true;
    };
    let user = presence
        .payloads
        .iter()
        .find(|p| p.is("x", ns::MUC_USER))
        .map(MucPresence::read)
        .unwrap_or_default();
    let statuses = &user.statuses;
    let is_self = statuses.contains(&Status::SelfPresence) || nick == live.nick;
    tracing::debug!(%room, %nick, kind = ?presence.type_, ?statuses, is_self, "room presence");

    match presence.type_ {
        PresenceType::Error => {
            if is_self {
                let why = presence
                    .payloads
                    .iter()
                    .find(|p| p.is("error", ns::DEFAULT_NS))
                    .and_then(|e| e.children().next().map(|c| c.name().to_owned()))
                    .unwrap_or_default();
                // A room someone is creating stays locked for a moment:
                // try once more before giving up.
                if why == "item-not-found"
                    && session
                        .rooms
                        .update(room.as_str(), |l| !std::mem::replace(&mut l.retried, true))
                        .await
                        == Some(true)
                {
                    let s = session.clone();
                    let room = room.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                        if let Some(live) = s.rooms.get(room.as_str()).await
                            && let Ok(Some(row)) = s.store.room(live.conversation).await
                        {
                            send_join(&s, &room, &row).await;
                        }
                    });
                    return true;
                }
                let text = match why.as_str() {
                    "conflict" => gettext("Someone in the group chat already uses that nickname"),
                    "not-authorized" => gettext("The group chat needs a password"),
                    "registration-required" => gettext("Only members can join this group chat"),
                    "forbidden" => gettext("You are banned from this group chat"),
                    "item-not-found" => gettext("The group chat doesn’t exist"),
                    "not-allowed" => gettext("The group chat can’t be created"),
                    "service-unavailable" => gettext("The group chat is full"),
                    _ => gettext("The group chat refused to let you in"),
                };
                set_error(session, room.as_str(), &text).await;
                if why == "forbidden" {
                    session
                        .rooms
                        .update(room.as_str(), |l| l.removed = "banned".into())
                        .await;
                    room_changed(session, room.as_str()).await;
                }
            }
        }
        PresenceType::Unavailable => {
            let new_nick = user
                .nick
                .clone()
                .filter(|_| statuses.contains(&Status::NewNick));
            session
                .rooms
                .update(room.as_str(), |l| {
                    let old = l.occupants.remove(&nick);
                    if let (Some(new), Some(old)) = (&new_nick, old) {
                        l.occupants.insert(new.clone(), old);
                    }
                })
                .await;
            if statuses.contains(&Status::SelfPresence) {
                if let Some(new) = new_nick {
                    session.rooms.update(room.as_str(), |l| l.nick = new).await;
                } else {
                    // Put out of the room: why, for the window to say.
                    let removed = if statuses.contains(&Status::Banned) {
                        "banned"
                    } else if statuses.contains(&Status::Kicked) {
                        "kicked"
                    } else if statuses.contains(&Status::ServiceShutdown) {
                        "shutdown"
                    } else if statuses.contains(&Status::RemovalFromRoom)
                        || statuses.contains(&Status::ConfigMembersOnly)
                    {
                        "membership"
                    } else {
                        ""
                    };
                    let error = match removed {
                        "banned" => gettext("You were banned from this group chat"),
                        "kicked" => gettext("You were removed from this group chat"),
                        "shutdown" => gettext("This group chat was shut down"),
                        "membership" => gettext("You’re no longer a member of this group chat"),
                        _ => String::new(),
                    };
                    // Not joined again by itself when we come back online,
                    // here; other devices keep their own bookmark.
                    if !removed.is_empty()
                        && let Ok(Some(mut row)) = session.store.room(live.conversation).await
                        && row.autojoin
                    {
                        row.autojoin = false;
                        let _ = session.store.set_room(row).await;
                    }
                    session
                        .rooms
                        .update(room.as_str(), |l| {
                            l.occupants.clear();
                            l.removed = removed.into();
                            if error.is_empty() {
                                l.state = "left".into();
                            } else {
                                l.state = "error".into();
                                l.error = error;
                            }
                        })
                        .await;
                }
                room_changed(session, room.as_str()).await;
            }
            occupants_changed(session, room.as_str()).await;
        }
        PresenceType::None => {
            let occupant = Occupant {
                jid: user.jid.clone(),
                role: user.role.clone(),
                affiliation: user.affiliation.clone(),
                show: presence
                    .show
                    .as_ref()
                    .map(lower)
                    .unwrap_or_else(|| "available".into()),
            };
            let joined_now = statuses.contains(&Status::SelfPresence) && live.state != "joined";
            session
                .rooms
                .update(room.as_str(), |l| {
                    l.occupants.insert(nick.clone(), occupant);
                    if statuses.contains(&Status::SelfPresence) {
                        // The room may have changed our nickname (210).
                        l.nick = nick.clone();
                        l.state = "joined".into();
                        l.error.clear();
                        l.removed.clear();
                        l.retried = false;
                    }
                })
                .await;
            if statuses.contains(&Status::RoomHasBeenCreated) {
                // We created it: accept the default configuration ("instant
                // room"), or nobody else can enter.
                let mut form = Element::builder("x", "jabber:x:data").attr(n("type"), "submit");
                if live.create_private {
                    let field = |var: &str, value: &str| {
                        Element::builder("field", "jabber:x:data")
                            .attr(n("var"), var)
                            .append(
                                Element::builder("value", "jabber:x:data")
                                    .append(value)
                                    .build(),
                            )
                            .build()
                    };
                    form = form
                        .append(field(
                            "FORM_TYPE",
                            "http://jabber.org/protocol/muc#roomconfig",
                        ))
                        .append(field("muc#roomconfig_membersonly", "1"))
                        .append(field("muc#roomconfig_whois", "anyone"))
                        .append(field("muc#roomconfig_persistentroom", "1"))
                        .append(field("muc#roomconfig_publicroom", "0"));
                }
                let form = form.build();
                let query = Element::builder("query", "http://jabber.org/protocol/muc#owner")
                    .append(form)
                    .build();
                let iq = crate::pep::set(Some(Jid::from(room.clone())), query);
                if let Err(e) = session.iq(iq).await {
                    tracing::warn!(%room, "unlocking the new room: {e}");
                }
            }
            if joined_now {
                if let Ok(Some(mut row)) = session.store.room(live.conversation).await
                    && row.nick != nick
                {
                    row.nick = nick.clone();
                    let _ = session.store.set_room(row).await;
                }
                room_changed(session, room.as_str()).await;
                let s = session.clone();
                tokio::spawn(async move {
                    learn(&s, &room).await;
                    catch_up(&s, &room).await
                });
            }
            if is_self && !joined_now {
                // Our affiliation or role may have changed.
                room_changed(session, from.to_bare().as_str()).await;
            }
            occupants_changed(session, from.to_bare().as_str()).await;
        }
        _ => {}
    }
    true
}

/// What a room's presence says in its muc#user element. Read by hand,
/// leniently: servers add attributes and children that a strict parser
/// rejects, and then we'd miss our own join.
#[derive(Default)]
struct MucPresence {
    statuses: Vec<Status>,
    /// The occupant's real bare JID, when the room shows it.
    jid: String,
    role: String,
    affiliation: String,
    /// A new nickname (with status 303).
    nick: Option<String>,
}

impl MucPresence {
    fn read(x: &Element) -> Self {
        let statuses = x
            .children()
            .filter(|c| c.is("status", ns::MUC_USER))
            .filter_map(|c| c.attr("code")?.parse::<u16>().ok())
            .filter_map(|code| {
                Some(match code {
                    110 => Status::SelfPresence,
                    201 => Status::RoomHasBeenCreated,
                    210 => Status::AssignedNick,
                    301 => Status::Banned,
                    303 => Status::NewNick,
                    307 => Status::Kicked,
                    321 => Status::RemovalFromRoom,
                    322 => Status::ConfigMembersOnly,
                    332 => Status::ServiceShutdown,
                    _ => return None,
                })
            })
            .collect();
        let item = x.get_child("item", ns::MUC_USER);
        let attr = |name: &str| {
            item.and_then(|i| i.attr(name))
                .map(|v| v.trim().to_lowercase())
                .unwrap_or_default()
        };
        Self {
            statuses,
            jid: item
                .and_then(|i| i.attr("jid"))
                .and_then(|j| j.parse::<Jid>().ok())
                .map(|j| j.to_bare().to_string())
                .unwrap_or_default(),
            role: attr("role"),
            affiliation: attr("affiliation"),
            nick: item.and_then(|i| i.attr("nick")).map(str::to_owned),
        }
    }
}

/// Finds out whether a room is private, and if so who its members are.
async fn learn(session: &Session, room: &BareJid) {
    let to = Some(Jid::from(room.clone()));
    let info = crate::pep::get(
        to.clone(),
        Element::builder("query", ns::DISCO_INFO).build(),
    );
    let (features, name): (Vec<String>, Option<String>) = match session.iq(info).await {
        Ok(Some(reply)) => (
            reply
                .children()
                .filter(|c| c.is("feature", ns::DISCO_INFO))
                .filter_map(|c| c.attr("var").map(str::to_owned))
                .collect(),
            Some(room_name_in(&reply, room)),
        ),
        _ => (vec![], None),
    };
    let members_only = features.iter().any(|f| f == "muc_membersonly");
    let private = features.iter().any(|f| f == "muc_nonanonymous") && members_only;
    if let Some(name) = name
        && let Some(live) = session.rooms.get(room.as_str()).await
        && let Ok(Some(mut row)) = session.store.room(live.conversation).await
        && row.room_name != name
    {
        row.room_name = name;
        let _ = session.store.set_room(row).await;
        retitle(session, room.as_str()).await;
    }
    let mut members: Vec<BareJid> = Vec::new();
    if private {
        for affiliation in ["owner", "admin", "member"] {
            let query = Element::builder("query", "http://jabber.org/protocol/muc#admin")
                .append(
                    Element::builder("item", "http://jabber.org/protocol/muc#admin")
                        .attr(n("affiliation"), affiliation)
                        .build(),
                )
                .build();
            if let Ok(Some(reply)) = session.iq(crate::pep::get(to.clone(), query)).await {
                for item in reply.children() {
                    if let Some(jid) = item.attr("jid").and_then(|j| j.parse::<Jid>().ok()) {
                        let bare = jid.to_bare();
                        if !members.contains(&bare) {
                            members.push(bare);
                        }
                    }
                }
            }
        }
        // Occupants we can see count too (an admin list may be hidden).
        if let Some(live) = session.rooms.get(room.as_str()).await {
            for o in live.occupants.values() {
                if let Ok(j) = o.jid.parse::<BareJid>()
                    && !members.contains(&j)
                {
                    members.push(j);
                }
            }
        }
    }
    session
        .rooms
        .update(room.as_str(), |l| {
            l.private = private;
            l.members_only = members_only;
            l.members = members;
        })
        .await;
    room_changed(session, room.as_str()).await;
    session
        .conversations
        .encryption_changed(session, room)
        .await;
}

/// The name a room gives itself in its disco#info: the identity's name, or
/// the muc#roominfo form's, unless it's just the room's address or local part.
fn room_name_in(info: &Element, room: &BareJid) -> String {
    let identity = info
        .children()
        .filter(|c| c.is("identity", ns::DISCO_INFO))
        .find(|c| c.attr("category") == Some("conference"))
        .and_then(|c| c.attr("name"));
    let form = || {
        info.children()
            .filter(|c| c.is("x", "jabber:x:data"))
            .flat_map(|x| x.children())
            .find(|f| f.attr("var") == Some("muc#roomconfig_roomname"))
            .and_then(|f| f.get_child("value", "jabber:x:data"))
            .map(|v| v.text())
    };
    let name = identity
        .map(str::to_owned)
        .or_else(form)
        .unwrap_or_default()
        .trim()
        .to_owned();
    let local = room.node().map(|n| n.as_str()).unwrap_or_default();
    if name == room.as_str() || name == local {
        String::new()
    } else {
        name
    }
}

/// What a room is called: our bookmark's name, else the room's own name,
/// else its address's local part.
pub fn title_of(row: Option<&RoomRow>, peer: &str) -> String {
    if let Some(row) = row {
        for name in [&row.name, &row.room_name] {
            if !name.trim().is_empty() {
                return name.trim().to_owned();
            }
        }
    }
    peer.split('@')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(peer)
        .to_owned()
}

/// What one of our rooms is called (see [`title_of`]).
pub async fn title(session: &Shared, room: &BareJid) -> String {
    let row = match session.rooms.get(room.as_str()).await {
        Some(live) => session.store.room(live.conversation).await.ok().flatten(),
        None => None,
    };
    title_of(row.as_ref(), room.as_str())
}

/// Tells the room's conversation its title may have changed.
async fn retitle(session: &Shared, room: &str) {
    let Some(live) = session.rooms.get(room).await else {
        return;
    };
    let row = session.store.room(live.conversation).await.ok().flatten();
    let title = title_of(row.as_ref(), room);
    session
        .conversations
        .contact_renamed(session, room, &title)
        .await;
}

const MUC_ADMIN: &str = "http://jabber.org/protocol/muc#admin";

/// Our own affiliation and role in the room, while we're in it.
fn ours(live: &Live) -> (String, String) {
    live.occupants
        .get(&live.nick)
        .map(|o| (o.affiliation.clone(), o.role.clone()))
        .unwrap_or_default()
}

/// A plain account of a refused room request.
fn refused(e: &crate::session::IqError) -> anyhow::Error {
    use tokio_xmpp::parsers::stanza_error::DefinedCondition as C;
    if let crate::session::IqError::Error(err) = e {
        if let Some(text) = err.texts.values().next().filter(|t| !t.is_empty()) {
            return anyhow::anyhow!("{text}");
        }
        match err.defined_condition {
            C::Forbidden | C::NotAllowed => {
                return anyhow::anyhow!(gettext(
                    "You aren’t allowed to do that in this group chat"
                ));
            }
            C::Conflict | C::NotAcceptable => {
                return anyhow::anyhow!(gettext("A group chat needs at least one owner"));
            }
            _ => {}
        }
    }
    anyhow::anyhow!(crate::i18n::fill(
        &gettext("The group chat refused: {error}"),
        &[("error", &e.to_string())]
    ))
}

/// Everyone in the room's records: owners, admins, members and the banned.
/// Fails when the room won't show us its members.
pub async fn members(
    session: &Session,
    room: &BareJid,
) -> anyhow::Result<Vec<(String, String, String)>> {
    let to = Some(Jid::from(room.clone()));
    let mut out: Vec<(String, String, String)> = Vec::new();
    for affiliation in ["owner", "admin", "member", "outcast"] {
        let query = Element::builder("query", MUC_ADMIN)
            .append(
                Element::builder("item", MUC_ADMIN)
                    .attr(n("affiliation"), affiliation)
                    .build(),
            )
            .build();
        match session.iq(crate::pep::get(to.clone(), query)).await {
            Ok(Some(reply)) => {
                for item in reply.children().filter(|c| c.is("item", MUC_ADMIN)) {
                    let Some(jid) = item.attr("jid").and_then(|j| j.parse::<Jid>().ok()) else {
                        continue;
                    };
                    let jid = jid.to_bare().to_string();
                    if out.iter().any(|(j, _, _)| *j == jid) {
                        continue;
                    }
                    let nick = item.attr("nick").unwrap_or_default().to_owned();
                    out.push((jid, affiliation.to_owned(), nick));
                }
            }
            Ok(None) => {}
            // Only the member list decides: the banned are for admins,
            // and some rooms hide their owners and admins.
            Err(e) if affiliation == "member" => return Err(refused(&e)),
            Err(_) => {}
        }
    }
    Ok(out)
}

/// Puts someone out of the room for now.
pub async fn kick(session: &Session, room: &BareJid, nick: &str) -> anyhow::Result<()> {
    let query = Element::builder("query", MUC_ADMIN)
        .append(
            Element::builder("item", MUC_ADMIN)
                .attr(n("nick"), nick)
                .attr(n("role"), "none")
                .build(),
        )
        .build();
    session
        .iq(crate::pep::set(Some(Jid::from(room.clone())), query))
        .await
        .map_err(|e| refused(&e))?;
    Ok(())
}

/// Changes someone's standing: owner, admin, member, none (no longer a
/// member) or outcast (banned).
pub async fn set_affiliation(
    session: &Session,
    room: &BareJid,
    who: &BareJid,
    affiliation: &str,
) -> anyhow::Result<()> {
    if !["owner", "admin", "member", "none", "outcast"].contains(&affiliation) {
        anyhow::bail!("not an affiliation: {affiliation}");
    }
    let query = Element::builder("query", MUC_ADMIN)
        .append(
            Element::builder("item", MUC_ADMIN)
                .attr(n("affiliation"), affiliation)
                .attr(n("jid"), who.as_str())
                .build(),
        )
        .build();
    session
        .iq(crate::pep::set(Some(Jid::from(room.clone())), query))
        .await
        .map_err(|e| refused(&e))?;
    // Who gets our keys in a private room follows its members.
    learn(session, room).await;
    members_changed(session, room.as_str()).await;
    Ok(())
}

async fn members_changed(session: &Shared, room: &str) {
    let Some(path) = session.rooms.get(room).await.and_then(|l| l.path) else {
        return;
    };
    if let Ok(emitter) = SignalEmitter::new(&session.bus, path) {
        let _ = RoomObject::members_changed(&emitter).await;
    }
}

/// Whether we own the room (only owners change its name).
fn we_own(live: &Live) -> bool {
    live.occupants
        .get(&live.nick)
        .is_some_and(|o| o.affiliation == "owner")
}

/// Renames the room: owners change the room's own name for everyone and
/// drop their bookmark's name; anyone else names their bookmark.
pub async fn rename(session: &Session, room: &BareJid, name: &str) -> anyhow::Result<()> {
    let live = session
        .rooms
        .get(room.as_str())
        .await
        .ok_or_else(|| anyhow::anyhow!("not one of our rooms"))?;
    let mut row = session
        .store
        .room(live.conversation)
        .await?
        .ok_or_else(|| anyhow::anyhow!("not one of our rooms"))?;
    let name = name.trim().to_owned();
    if we_own(&live) {
        set_room_name(session, room, &name).await?;
        row.room_name = name;
        row.name.clear();
    } else {
        row.name = name;
    }
    session.store.set_room(row.clone()).await?;
    retitle(session, room.as_str()).await;
    publish_bookmark(session, room, &row).await;
    Ok(())
}

/// Changes the room's configured name: fetches the configuration form and
/// sends it back with the new name.
async fn set_room_name(session: &Session, room: &BareJid, name: &str) -> anyhow::Result<()> {
    const OWNER: &str = "http://jabber.org/protocol/muc#owner";
    const DATA: &str = "jabber:x:data";
    let to = Some(Jid::from(room.clone()));
    let reply = session
        .iq(crate::pep::get(
            to.clone(),
            Element::builder("query", OWNER).build(),
        ))
        .await
        .map_err(|e| anyhow::anyhow!("the room didn't show us its settings: {e}"))?
        .ok_or_else(|| anyhow::anyhow!("the room didn't show us its settings"))?;
    let form = reply
        .get_child("x", DATA)
        .ok_or_else(|| anyhow::anyhow!("the room didn't show us its settings"))?;
    let mut submit = Element::builder("x", DATA).attr(n("type"), "submit");
    let mut named = false;
    for field in form.children().filter(|c| c.is("field", DATA)) {
        let Some(var) = field.attr("var") else {
            continue;
        };
        if field.attr("type") == Some("fixed") {
            continue;
        }
        let values: Vec<String> = if var == "muc#roomconfig_roomname" {
            named = true;
            vec![name.to_owned()]
        } else {
            field
                .children()
                .filter(|c| c.is("value", DATA))
                .map(|v| v.text())
                .collect()
        };
        let mut out = Element::builder("field", DATA).attr(n("var"), var);
        for v in values {
            out = out.append(Element::builder("value", DATA).append(v).build());
        }
        submit = submit.append(out.build());
    }
    if !named {
        anyhow::bail!("the room's name can't be changed");
    }
    let query = Element::builder("query", OWNER)
        .append(submit.build())
        .build();
    session
        .iq(crate::pep::set(to, query))
        .await
        .map_err(|e| anyhow::anyhow!("the room didn't take the new name: {e}"))?;
    Ok(())
}

/// The room's settings changed (status 104): its name may have.
pub async fn config_changed(session: &Session, room: &BareJid) {
    learn(session, room).await;
}

/// Invites someone: in a members-only room they become a member first.
pub async fn invite(
    session: &Session,
    room: &BareJid,
    who: &BareJid,
    reason: &str,
) -> anyhow::Result<()> {
    let live = session
        .rooms
        .get(room.as_str())
        .await
        .ok_or_else(|| anyhow::anyhow!("not one of our rooms"))?;
    if live.private {
        let query = Element::builder("query", "http://jabber.org/protocol/muc#admin")
            .append(
                Element::builder("item", "http://jabber.org/protocol/muc#admin")
                    .attr(n("affiliation"), "member")
                    .attr(n("jid"), who.as_str())
                    .build(),
            )
            .build();
        session
            .iq(crate::pep::set(Some(Jid::from(room.clone())), query))
            .await
            .map_err(|e| anyhow::anyhow!("the room didn't let us add {who}: {e}"))?;
        session
            .rooms
            .update(room.as_str(), |l| {
                if !l.members.contains(who) {
                    l.members.push(who.clone());
                }
            })
            .await;
    }
    // A direct invitation (XEP-0249), which every client understands.
    let mut x = Element::builder("x", "jabber:x:conference").attr(n("jid"), room.as_str());
    if !reason.is_empty() {
        x = x.attr(n("reason"), reason);
    }
    let mut message = tokio_xmpp::parsers::message::Message::new(Some(Jid::from(who.clone())));
    message.payloads.push(x.build());
    session.send(message).await;
    Ok(())
}

/// A subject change from the room.
pub async fn subject(session: &Shared, room: &str, subject: String) {
    session.rooms.update(room, |l| l.subject = subject).await;
    room_changed(session, room).await;
}

/// Fetches what the room said while we were away from its archive.
async fn catch_up(session: &Session, room: &BareJid) {
    let Some(live) = session.rooms.get(room.as_str()).await else {
        return;
    };
    let Ok(Some(row)) = session.store.room(live.conversation).await else {
        return;
    };
    let first = row.mam_last_id.is_none();
    let mut after = row.mam_last_id.clone();
    for _ in 0..MAX_CATCH_UP_PAGES {
        let set = if first {
            SetQuery {
                max: Some(FIRST_JOIN_MESSAGES),
                after: None,
                before: Some(String::new()),
                index: None,
            }
        } else {
            SetQuery {
                max: Some(100),
                after: after.clone(),
                before: None,
                index: None,
            }
        };
        let prefix = if first { "first" } else { "catchup" };
        let query = mam::Query {
            queryid: Some(mam::QueryId(format!("{prefix}-room-{}", new_id()))),
            node: None,
            form: None,
            set: Some(set),
            flip_page: false,
        };
        let iq = Iq::from_set("", query).with_to(Jid::from(room.clone()));
        let fin = match session.iq(iq).await {
            Ok(Some(payload)) => match mam::Fin::try_from(payload) {
                Ok(fin) => fin,
                Err(_) => break,
            },
            Ok(None) => break,
            Err(e) => {
                tracing::info!(%room, "the room's archive: {e}");
                break;
            }
        };
        if let Some(newest) = fin.set.last.clone() {
            if let Ok(Some(mut row)) = session.store.room(live.conversation).await {
                row.mam_last_id = Some(newest.clone());
                let _ = session.store.set_room(row).await;
            }
            after = Some(newest);
        }
        if first || fin.complete || fin.set.last.is_none() {
            break;
        }
    }
    let _ = session.caught_up.load(Ordering::SeqCst);
}

/// Remembers the newest live archive id, so the next catch-up starts there.
pub async fn saw_archive_id(session: &Shared, room: &str, id: String) {
    if let Some(live) = session.rooms.get(room).await
        && live.state == "joined"
        && let Ok(Some(mut row)) = session.store.room(live.conversation).await
    {
        row.mam_last_id = Some(id);
        let _ = session.store.set_room(row).await;
    }
}

async fn room_changed(session: &Shared, room: &str) {
    let Some(path) = session.rooms.get(room).await.and_then(|l| l.path) else {
        return;
    };
    if let Ok(iface) = session
        .bus
        .object_server()
        .interface::<_, RoomObject>(&path)
        .await
    {
        let object = iface.get().await;
        let e = iface.signal_emitter();
        let _ = object.state_changed(e).await;
        let _ = object.error_changed(e).await;
        let _ = object.removed_changed(e).await;
        let _ = object.nick_changed(e).await;
        let _ = object.subject_changed(e).await;
        let _ = object.owner_changed(e).await;
        let _ = object.affiliation_changed(e).await;
        let _ = object.role_changed(e).await;
        let _ = object.members_only_changed(e).await;
    }
}

async fn occupants_changed(session: &Shared, room: &str) {
    let Some(path) = session.rooms.get(room).await.and_then(|l| l.path) else {
        return;
    };
    if let Ok(emitter) = SignalEmitter::new(&session.bus, path) {
        let _ = RoomObject::occupants_changed(&emitter).await;
    }
}

/// `net.dunevent.Piopio.Room`, beside the Conversation interface of rooms.
pub struct RoomObject {
    session: Session,
    room: String,
}

impl RoomObject {
    async fn live(&self) -> Live {
        self.session.rooms.get(&self.room).await.unwrap_or_default()
    }
}

#[zbus::interface(name = "net.dunevent.Piopio.Room")]
impl RoomObject {
    /// Our nickname in the room.
    #[zbus(property)]
    async fn nick(&self) -> String {
        self.live().await.nick
    }

    #[zbus(property)]
    async fn subject(&self) -> String {
        self.live().await.subject
    }

    /// joining, joined, error or left.
    #[zbus(property)]
    async fn state(&self) -> String {
        self.live().await.state
    }

    /// Why joining failed or we had to leave, when State is error.
    #[zbus(property)]
    async fn error(&self) -> String {
        self.live().await.error
    }

    /// Why the room put us out, if it did: kicked, banned, shutdown or
    /// membership.
    #[zbus(property)]
    async fn removed(&self) -> String {
        self.live().await.removed
    }

    #[zbus(property)]
    fn api_version(&self) -> u32 {
        ROOM_API_VERSION
    }

    /// Who is in the room: nick, jid (when visible), role, affiliation, show.
    async fn get_occupants(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<Vec<HashMap<String, OwnedValue>>> {
        access::check(&header)?;
        Ok(self
            .live()
            .await
            .occupants
            .into_iter()
            .map(|(nick, o)| {
                HashMap::from([
                    ("nick".to_owned(), str_value(nick)),
                    ("jid".to_owned(), str_value(o.jid)),
                    ("role".to_owned(), str_value(o.role)),
                    ("affiliation".to_owned(), str_value(o.affiliation)),
                    ("show".to_owned(), str_value(o.show)),
                ])
            })
            .collect())
    }

    /// Joins again (after leaving or an error), optionally with another
    /// nickname or a password.
    async fn join(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        nick: &str,
        password: &str,
    ) -> zbus::fdo::Result<()> {
        access::check(&header)?;
        let room: BareJid = self
            .room
            .parse()
            .map_err(|_| zbus::fdo::Error::Failed(gettext("not a room")))?;
        join(
            &self.session,
            &room,
            Some(nick.to_owned()),
            password.to_owned(),
        )
        .await
        .map(drop)
        .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
    }

    /// Invites someone (making them a member of a members-only room).
    async fn invite(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        jid: &str,
        reason: &str,
    ) -> zbus::fdo::Result<()> {
        access::check(&header)?;
        let room: BareJid = self
            .room
            .parse()
            .map_err(|_| zbus::fdo::Error::Failed(gettext("not a room")))?;
        let who: BareJid = jid
            .parse()
            .map_err(|_| zbus::fdo::Error::InvalidArgs(gettext("not a valid JID")))?;
        invite(&self.session, &room, &who, reason)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(format!("{e:#}")))
    }

    /// Members-only and non-anonymous, so messages are encrypted.
    #[zbus(property)]
    async fn private(&self) -> bool {
        self.live().await.private
    }

    /// Only members can join.
    #[zbus(property)]
    async fn members_only(&self) -> bool {
        self.live().await.members_only
    }

    /// We own the room: Rename changes its name for everyone.
    #[zbus(property)]
    async fn owner(&self) -> bool {
        we_own(&self.live().await)
    }

    /// Renames the room. Owners change its name for everyone (and drop
    /// their own name for it); others name it for themselves, on all their
    /// devices. An empty name goes back to the room's own.
    async fn rename(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        name: &str,
    ) -> zbus::fdo::Result<()> {
        access::check(&header)?;
        let room: BareJid = self
            .room
            .parse()
            .map_err(|_| zbus::fdo::Error::Failed(gettext("not a room")))?;
        rename(&self.session, &room, name)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(format!("{e:#}")))
    }

    /// Our standing in the room: owner, admin, member or none.
    #[zbus(property)]
    async fn affiliation(&self) -> String {
        ours(&self.live().await).0
    }

    /// Our role while in it: moderator, participant or visitor.
    #[zbus(property)]
    async fn role(&self) -> String {
        ours(&self.live().await).1
    }

    /// Everyone in the room's records. Keys: jid, affiliation (owner,
    /// admin, member or outcast), nick (reserved, may be empty). Fails when
    /// the room doesn't show its members to us.
    async fn get_members(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<Vec<HashMap<String, OwnedValue>>> {
        access::check(&header)?;
        let room: BareJid = self
            .room
            .parse()
            .map_err(|_| zbus::fdo::Error::Failed(gettext("not a room")))?;
        let list = members(&self.session, &room)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(format!("{e:#}")))?;
        Ok(list
            .into_iter()
            .map(|(jid, affiliation, nick)| {
                HashMap::from([
                    ("jid".to_owned(), str_value(jid)),
                    ("affiliation".to_owned(), str_value(affiliation)),
                    ("nick".to_owned(), str_value(nick)),
                ])
            })
            .collect())
    }

    /// Puts an occupant out of the room for now (moderators).
    async fn kick(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        nick: &str,
    ) -> zbus::fdo::Result<()> {
        access::check(&header)?;
        let room: BareJid = self
            .room
            .parse()
            .map_err(|_| zbus::fdo::Error::Failed(gettext("not a room")))?;
        kick(&self.session, &room, nick)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(format!("{e:#}")))
    }

    /// Changes someone's standing: owner, admin, member, none (removes
    /// their membership) or outcast (bans them).
    async fn set_affiliation(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        jid: &str,
        affiliation: &str,
    ) -> zbus::fdo::Result<()> {
        access::check(&header)?;
        let room: BareJid = self
            .room
            .parse()
            .map_err(|_| zbus::fdo::Error::Failed(gettext("not a room")))?;
        let who: BareJid = jid
            .parse()
            .map_err(|_| zbus::fdo::Error::InvalidArgs(gettext("not a valid JID")))?;
        set_affiliation(&self.session, &room, &who, affiliation)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(format!("{e:#}")))
    }

    /// The room's records changed through us (GetMembers again).
    #[zbus(signal)]
    async fn members_changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    /// Leaves the room. Its history stays.
    async fn leave(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        access::check(&header)?;
        let room: BareJid = self
            .room
            .parse()
            .map_err(|_| zbus::fdo::Error::Failed(gettext("not a room")))?;
        leave(&self.session, &room).await;
        Ok(())
    }

    /// People came, went or changed.
    #[zbus(signal)]
    async fn occupants_changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

#[cfg(test)]
mod lenient_tests {
    use super::*;

    #[test]
    fn reads_what_a_strict_parser_rejects() {
        let x: Element = "<x xmlns='http://jabber.org/protocol/muc#user'>\
            <item affiliation='member' role='participant' jid='Lou@Example.org/phone' \
                  nick='lou' extra='yes'><something xmlns='urn:example'/></item>\
            <status code='110'/><status code='210'/><status code='999'/>\
            <unknown xmlns='urn:example'/></x>"
            .parse()
            .unwrap();
        let p = MucPresence::read(&x);
        assert_eq!(p.statuses, [Status::SelfPresence, Status::AssignedNick]);
        assert_eq!(p.jid, "lou@example.org");
        assert_eq!(
            (p.role.as_str(), p.affiliation.as_str()),
            ("participant", "member")
        );
        assert_eq!(p.nick.as_deref(), Some("lou"));
    }
}
