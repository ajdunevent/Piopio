//! Group calls: Muji (XEP-0272) with Call Invites (XEP-0482), as Dino and
//! Movim make them.
//!
//! A group call has a room of its own: a fresh, temporary room on the
//! group chat's server, which the call's participants join (under a
//! nickname of no meaning) with a `<muji/>` element in their presence.
//! Whoever joins calls everyone already there, one Jingle session each
//! (jingle.rs, each a Call object of the group), and is called by whoever
//! comes later. An invite in the group chat says which room.
//!
//! Every participant sends to everyone else, so a call is kept small.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use tokio::sync::{Mutex, Notify};
use tokio_xmpp::jid::{BareJid, Jid};
use tokio_xmpp::minidom::Element;
use tokio_xmpp::parsers::message::{Message, MessageType};
use tokio_xmpp::parsers::presence::{Presence, Type as PresenceType};
use zbus::zvariant::OwnedObjectPath;

use crate::access;
use crate::i18n::gettext;
use crate::jingle::Direction;
use crate::jingle_sdp::{JINGLE, RTP};
use crate::pep::n;
use crate::session::{Session, Shared};

pub const MUJI: &str = "urn:xmpp:jingle:muji:0";
pub const INVITES: &str = "urn:xmpp:call-invites:0";
/// What Dino sent before Call Invites, and still sends beside them.
const LEGACY: &str = "urn:xmpp:call-message:1";
const MUC: &str = "http://jabber.org/protocol/muc";
const MUC_USER: &str = "http://jabber.org/protocol/muc#user";
const MUC_OWNER: &str = "http://jabber.org/protocol/muc#owner";
const DATA: &str = "jabber:x:data";
const HINTS: &str = "urn:xmpp:hints";
const GROUP_CALL_API_VERSION: u32 = 1;
/// Others in a call at most, as each sends to each: more doesn't work well.
pub const MAX_OTHERS: usize = 4;
/// An invite stops ringing after this long.
const RING_TIMEOUT: Duration = Duration::from_secs(60);
/// How long joining the call's room, and others getting ready, may take.
const JOIN_TIMEOUT: Duration = Duration::from_secs(15);

/// A payload type a participant lists for one of the call's media.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Payload {
    media: String,
    id: u8,
    name: String,
    clockrate: u32,
    channels: u32,
}

/// Someone in the call's room.
#[derive(Clone, Debug, Default)]
struct Occupant {
    /// Their real address, which their Jingle session comes from.
    real: Option<Jid>,
    /// In the call (their presence has `<muji/>`).
    muji: bool,
    /// Still getting ready to join.
    preparing: bool,
    payloads: Vec<Payload>,
}

/// One group call's state.
pub struct Group {
    /// The invite's id.
    pub id: String,
    /// The call's room.
    pub room: BareJid,
    nick: String,
    /// Where the invite came from or went: a group chat, or a contact
    /// (Dino makes a call with one person into a group call so).
    pub chat: BareJid,
    chat_is_room: bool,
    pub direction: Direction,
    /// ringing (an invite, not answered), calling (ours, nobody in yet),
    /// joining, active or ended.
    pub state: String,
    pub end_reason: String,
    pub video: bool,
    pub path: OwnedObjectPath,
    /// Our presence came back from the room.
    joined: bool,
    /// We created the room.
    created: bool,
    /// We told the room what we send (and called those there).
    ready: bool,
    /// Someone else was in the call at some point.
    had_others: bool,
    occupants: HashMap<String, Occupant>,
    /// Told of every change in the room.
    changed: Arc<Notify>,
    _busy: crate::busy::Busy,
}

#[derive(Default)]
pub struct Groups {
    groups: Mutex<HashMap<String, Arc<Mutex<Group>>>>,
    next: AtomicU32,
}

impl Groups {
    async fn get(&self, id: &str) -> Option<Arc<Mutex<Group>>> {
        self.groups.lock().await.get(id).cloned()
    }

    /// The group call held in `room`.
    async fn in_room(&self, room: &BareJid) -> Option<Arc<Mutex<Group>>> {
        for g in self.groups.lock().await.values() {
            if g.lock().await.room == *room {
                return Some(g.clone());
            }
        }
        None
    }
}

fn random_hex(bytes: usize) -> String {
    let mut raw = vec![0u8; bytes];
    getrandom::fill(&mut raw).expect("randomness");
    raw.iter().map(|b| format!("{b:02x}")).collect()
}

async fn new_group(
    session: &Session,
    id: String,
    room: BareJid,
    chat: BareJid,
    chat_is_room: bool,
    direction: Direction,
    video: bool,
) -> anyhow::Result<Arc<Mutex<Group>>> {
    let number = session.groups.next.fetch_add(1, Ordering::SeqCst) + 1;
    let path = OwnedObjectPath::try_from(format!("{}/groupcall/{number}", session.path))?;
    let group = Arc::new(Mutex::new(Group {
        id: id.clone(),
        room,
        nick: random_hex(4),
        chat,
        chat_is_room,
        direction,
        state: match direction {
            Direction::Incoming => "ringing",
            Direction::Outgoing => "calling",
        }
        .into(),
        end_reason: String::new(),
        video,
        path: path.clone(),
        joined: false,
        created: false,
        ready: false,
        had_others: false,
        occupants: HashMap::new(),
        changed: Arc::new(Notify::new()),
        _busy: crate::busy::Busy::start("a group call"),
    }));
    session
        .groups
        .groups
        .lock()
        .await
        .insert(id.clone(), group.clone());
    session
        .bus
        .object_server()
        .at(
            &path,
            GroupCallObject {
                session: session.clone(),
                id,
            },
        )
        .await?;
    Ok(group)
}

/// What the chat is called, for the call's title.
async fn chat_title(session: &Shared, chat: &BareJid, is_room: bool) -> String {
    if is_room {
        crate::rooms::title(session, chat).await
    } else {
        crate::roster::display_name(session, chat.as_str()).await
    }
}

// --- Starting, inviting, answering ------------------------------------------------

/// Starts a group call in a group chat we're in: a room for it, then an
/// invite in the chat.
pub async fn start(
    session: &Session,
    chat: BareJid,
    video: bool,
) -> anyhow::Result<OwnedObjectPath> {
    if !session.is_online() {
        anyhow::bail!("not connected");
    }
    if crate::busy::handing_over() {
        anyhow::bail!(gettext(
            "Piopio is restarting after an update; try again in a moment"
        ));
    }
    let Some(live) = session.rooms.get(chat.as_str()).await else {
        anyhow::bail!(gettext("group calls are made in group chats"));
    };
    if live.state != "joined" {
        anyhow::bail!(gettext("you aren’t in this group chat"));
    }
    // On the group chat's own server, which hosts rooms.
    let room: BareJid = format!("{}@{}", random_hex(8), chat.domain()).parse()?;
    let group = new_group(
        session,
        crate::session::new_id(),
        room,
        chat,
        true,
        Direction::Outgoing,
        video,
    )
    .await?;
    let path = group.lock().await.path.clone();
    let s = session.clone();
    tokio::spawn(async move {
        if !join(&s, &group).await {
            return;
        }
        let (id, room, chat, video) = {
            let g = group.lock().await;
            (g.id.clone(), g.room.clone(), g.chat.clone(), g.video)
        };
        let invite = Element::builder("invite", INVITES)
            .attr(n("id"), id.as_str())
            .attr(n("video"), video.to_string())
            .attr(n("multi"), "true")
            .append(muji_element(&room))
            .build();
        let legacy = Element::builder("propose", LEGACY)
            .attr(n("id"), id.as_str())
            .attr(n("video"), video.to_string())
            .attr(n("multi"), "true")
            .append(muji_element(&room))
            .build();
        tracing::debug!(%chat, %room, "inviting to a group call");
        s.send(invite_message(&chat, true, vec![invite, legacy]))
            .await;
    });
    Ok(path)
}

fn muji_element(room: &BareJid) -> Element {
    Element::builder("muji", MUJI)
        .attr(n("room"), room.as_str())
        .build()
}

fn invite_message(chat: &BareJid, is_room: bool, payloads: Vec<Element>) -> Message {
    let kind = if is_room {
        MessageType::Groupchat
    } else {
        MessageType::Chat
    };
    let mut m = Message::new_with_type(kind, Some(Jid::from(chat.clone())));
    m.payloads.extend(payloads);
    m.payloads.push(Element::builder("store", HINTS).build());
    m
}

/// Tells the chat about the call: accept, reject, retract or left.
async fn tell_chat(session: &Session, group: &Arc<Mutex<Group>>, action: &str) {
    let (chat, is_room, id, room) = {
        let g = group.lock().await;
        (g.chat.clone(), g.chat_is_room, g.id.clone(), g.room.clone())
    };
    let mut new = Element::builder(action, INVITES).attr(n("id"), id.as_str());
    // Dino's older protocol calls leaving "finish".
    let mut legacy = Element::builder(if action == "left" { "finish" } else { action }, LEGACY)
        .attr(n("id"), id.as_str());
    if action == "accept" {
        new = new.append(muji_element(&room));
        legacy = legacy.append(muji_element(&room));
    }
    session
        .send(invite_message(
            &chat,
            is_room,
            vec![new.build(), legacy.build()],
        ))
        .await;
}

/// Handles a call invite, or news of one (accepted, declined, withdrawn).
/// Returns true if `message` was one.
pub async fn message(session: &Session, message: &Message, outgoing: bool) -> bool {
    let Some(el) = message
        .payloads
        .iter()
        .find(|p| p.ns() == INVITES)
        .or_else(|| message.payloads.iter().find(|p| p.ns() == LEGACY))
    else {
        return false;
    };
    // Only as it happens: an old invite rings no more.
    if message
        .payloads
        .iter()
        .any(|p| p.is("delay", "urn:xmpp:delay"))
    {
        return true;
    }
    let Some(id) = el.attr("id").map(str::to_owned) else {
        return true;
    };
    tracing::debug!(from = ?message.from, kind = el.name(), %id, "group call message");
    let Some(from) = message.from.clone() else {
        return true;
    };
    let is_room = message.type_ == MessageType::Groupchat;
    let chat = from.to_bare();
    // Ours, back from the group chat, or from one of our devices.
    let ours = if is_room {
        let nick = session.rooms.nick(chat.as_str()).await;
        nick.is_some() && from.resource().map(|r| r.as_str()) == nick.as_deref()
    } else {
        outgoing || chat == session.jid
    };
    let existing = session.groups.get(&id).await;
    match el.name() {
        "invite" | "propose" => {
            if ours || existing.is_some() {
                return true;
            }
            let Some(room) = el
                .get_child("muji", MUJI)
                .and_then(|m| m.attr("room"))
                .and_then(|r| r.parse::<BareJid>().ok())
            else {
                // Another way to join (a one-to-one call, a meeting link):
                // not ours to answer.
                return true;
            };
            let video = el.attr("video") == Some("true");
            match new_group(
                session,
                id.clone(),
                room,
                chat.clone(),
                is_room,
                Direction::Incoming,
                video,
            )
            .await
            {
                Ok(group) => {
                    let path = group.lock().await.path.clone();
                    let title = chat_title(session, &chat, is_room).await;
                    crate::notify::incoming_group_call(session, &title, video, &path).await;
                    let s = session.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(RING_TIMEOUT).await;
                        if group.lock().await.state == "ringing" {
                            finish(&s, &group, "missed").await;
                        }
                    });
                }
                Err(e) => tracing::error!("a group call: {e:#}"),
            }
        }
        "retract" => {
            if let Some(group) = existing
                && group.lock().await.state == "ringing"
            {
                finish(session, &group, "cancelled").await;
            }
        }
        // We answered or declined on another device.
        "accept" | "reject" if ours => {
            if let Some(group) = existing
                && group.lock().await.state == "ringing"
            {
                finish(session, &group, "answered elsewhere").await;
            }
        }
        // Who joins and leaves shows in the call's room.
        _ => {}
    }
    true
}

/// Joins the call's room and calls everyone in it. False if that failed
/// (the call is then over).
async fn join(session: &Session, group: &Arc<Mutex<Group>>) -> bool {
    let (to, changed) = {
        let g = group.lock().await;
        let Ok(to) = format!("{}/{}", g.room, g.nick).parse::<Jid>() else {
            return false;
        };
        (to, g.changed.clone())
    };
    let mut presence = Presence::available().with_to(to.clone());
    presence.payloads.push(
        Element::builder("x", MUC)
            .append(
                Element::builder("history", MUC)
                    .attr(n("maxstanzas"), "0")
                    .build(),
            )
            .build(),
    );
    presence.payloads.push(
        Element::builder("muji", MUJI)
            .append(Element::builder("preparing", MUJI).build())
            .build(),
    );
    tracing::debug!(%to, "joining a group call's room");
    session.send(presence).await;
    // In the room, and nobody else still getting ready.
    let deadline = tokio::time::Instant::now() + JOIN_TIMEOUT;
    loop {
        let wait = changed.notified();
        let (joined, ended, preparing) = {
            let g = group.lock().await;
            (
                g.joined,
                g.state == "ended",
                g.occupants.values().any(|o| o.muji && o.preparing),
            )
        };
        if ended {
            return false;
        }
        if joined && !preparing {
            break;
        }
        if tokio::time::timeout_at(deadline, wait).await.is_err() {
            if joined {
                // Someone's stuck getting ready: go on without them.
                break;
            }
            tracing::warn!("couldn't join a group call's room");
            hang_up(session, group, "failed").await;
            return false;
        }
    }
    if group.lock().await.created {
        set_up_room(session, group).await;
    }
    // Who's in the call now: we call them. Those who come later call us.
    let (others, contents) = {
        let g = group.lock().await;
        let others: Vec<Jid> = g
            .occupants
            .values()
            .filter(|o| o.muji && !o.preparing)
            .filter_map(|o| o.real.clone())
            .collect();
        (others, our_contents(&g))
    };
    if others.len() > MAX_OTHERS {
        hang_up(session, group, "full").await;
        return false;
    }
    let mut muji = Element::builder("muji", MUJI);
    for c in contents {
        muji = muji.append(c);
    }
    let mut presence = Presence::available().with_to(to);
    presence.payloads.push(muji.build());
    session.send(presence).await;
    let (path, room, video) = {
        let mut g = group.lock().await;
        g.ready = true;
        if !others.is_empty() {
            g.had_others = true;
        }
        if g.state != "calling" || !others.is_empty() {
            g.state = "active".into();
        }
        (g.path.clone(), g.room.clone(), g.video)
    };
    state_changed(session, &path).await;
    for peer in others {
        if let Err(e) = crate::jingle::start_in_group(session, peer, video, &room, &path).await {
            tracing::warn!("calling someone in a group call: {e:#}");
        }
    }
    calls_changed(session, &path).await;
    true
}

/// The contents we send, with payload types as the others already define
/// them (Muji wants one definition of each per call).
fn our_contents(g: &Group) -> Vec<Element> {
    let mut media = vec![("audio", "opus", 48000u32, 2u32, 111u8)];
    if g.video {
        media.push(("video", "VP8", 90000, 0, 96));
    }
    media
        .into_iter()
        .map(|(kind, name, clockrate, channels, default)| {
            let id = g
                .occupants
                .values()
                .flat_map(|o| o.payloads.iter())
                .find(|p| {
                    p.media == kind && p.name.eq_ignore_ascii_case(name) && p.clockrate == clockrate
                })
                .map(|p| p.id)
                .unwrap_or(default);
            let mut payload = Element::builder("payload-type", RTP)
                .attr(n("id"), id.to_string())
                .attr(n("name"), name)
                .attr(n("clockrate"), clockrate.to_string());
            if channels > 0 {
                payload = payload.attr(n("channels"), channels.to_string());
            }
            Element::builder("content", JINGLE)
                .attr(n("creator"), "initiator")
                .attr(n("name"), kind)
                .append(
                    Element::builder("description", RTP)
                        .attr(n("media"), kind)
                        .append(payload.build())
                        .build(),
                )
                .build()
        })
        .collect()
}

/// A room we just made for a call: temporary, with real addresses shown
/// (Jingle needs them), and in a private group chat only for its members.
async fn set_up_room(session: &Session, group: &Arc<Mutex<Group>>) {
    let (room, chat) = {
        let g = group.lock().await;
        (g.room.clone(), g.chat.clone())
    };
    let live = session.rooms.get(chat.as_str()).await.unwrap_or_default();
    let to = Some(Jid::from(room.clone()));
    let form = match session
        .iq(crate::pep::get(
            to.clone(),
            Element::builder("query", MUC_OWNER).build(),
        ))
        .await
    {
        Ok(Some(reply)) => reply.get_child("x", DATA).cloned(),
        _ => None,
    };
    let wanted: &[(&str, &str)] = &[
        ("muc#roomconfig_persistentroom", "0"),
        ("muc#roomconfig_publicroom", "0"),
        ("muc#roomconfig_whois", "anyone"),
        ("muc#roomconfig_allowinvites", "1"),
        (
            "muc#roomconfig_membersonly",
            if live.private { "1" } else { "0" },
        ),
    ];
    let mut submit = Element::builder("x", DATA).attr(n("type"), "submit");
    match form {
        Some(form) => {
            for field in form.children().filter(|c| c.is("field", DATA)) {
                let Some(var) = field.attr("var") else {
                    continue;
                };
                if field.attr("type") == Some("fixed") {
                    continue;
                }
                let values: Vec<String> = match wanted.iter().find(|(v, _)| *v == var) {
                    Some((_, value)) => vec![(*value).to_owned()],
                    None => field
                        .children()
                        .filter(|c| c.is("value", DATA))
                        .map(|v| v.text())
                        .collect(),
                };
                let mut out = Element::builder("field", DATA).attr(n("var"), var);
                for v in values {
                    out = out.append(Element::builder("value", DATA).append(v).build());
                }
                submit = submit.append(out.build());
            }
        }
        None => {
            // The room showed no form: the default ("instant room") lets
            // people in at least.
        }
    }
    let query = Element::builder("query", MUC_OWNER)
        .append(submit.build())
        .build();
    if let Err(e) = session.iq(crate::pep::set(to, query)).await {
        tracing::warn!(%room, "setting up a group call's room: {e}");
    }
    if live.private {
        // Members of the group chat may come in.
        let mut members: Vec<BareJid> = live.members.clone();
        for o in live.occupants.values() {
            if let Ok(j) = o.jid.parse::<BareJid>()
                && !members.contains(&j)
            {
                members.push(j);
            }
        }
        for member in members.into_iter().filter(|m| *m != session.jid) {
            if let Err(e) = crate::rooms::set_affiliation(session, &room, &member, "member").await {
                tracing::warn!(%room, %member, "letting someone into a group call: {e:#}");
            }
        }
    }
}

/// Answers an invite: joins the call.
async fn accept(session: &Session, group: &Arc<Mutex<Group>>) -> zbus::fdo::Result<()> {
    let path = {
        let mut g = group.lock().await;
        if g.state != "ringing" {
            return Err(zbus::fdo::Error::Failed(gettext(
                "there is nothing to answer",
            )));
        }
        g.state = "joining".into();
        g.path.clone()
    };
    crate::notify::withdraw_call(session, &path).await;
    state_changed(session, &path).await;
    tell_chat(session, group, "accept").await;
    let s = session.clone();
    let group = group.clone();
    tokio::spawn(async move {
        join(&s, &group).await;
    });
    Ok(())
}

/// Declines, cancels or leaves the call.
async fn hang_up(session: &Session, group: &Arc<Mutex<Group>>, reason: &str) {
    let (state, direction, to, path) = {
        let g = group.lock().await;
        (
            g.state.clone(),
            g.direction,
            format!("{}/{}", g.room, g.nick).parse::<Jid>().ok(),
            g.path.clone(),
        )
    };
    match state.as_str() {
        "ended" => return,
        "ringing" => tell_chat(session, group, "reject").await,
        _ => {
            // Out of the room first, so nobody new calls us meanwhile.
            if let Some(to) = to {
                session
                    .send(Presence::new(PresenceType::Unavailable).with_to(to))
                    .await;
            }
            crate::jingle::end_group(session, &path).await;
            let nobody_came = direction == Direction::Outgoing && !group.lock().await.had_others;
            tell_chat(session, group, if nobody_came { "retract" } else { "left" }).await;
        }
    }
    finish(session, group, reason).await;
}

/// Ends the call here and takes it off the bus a little later.
async fn finish(session: &Session, group: &Arc<Mutex<Group>>, reason: &str) {
    let (id, path, rang) = {
        let mut g = group.lock().await;
        if g.state == "ended" {
            return;
        }
        let rang = g.state == "ringing";
        g.state = "ended".into();
        g.end_reason = reason.to_owned();
        g.changed.notify_waiters();
        (g.id.clone(), g.path.clone(), rang)
    };
    if rang {
        crate::notify::withdraw_call(session, &path).await;
    }
    state_changed(session, &path).await;
    let session = session.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        session.groups.groups.lock().await.remove(&id);
        let _ = session
            .bus
            .object_server()
            .remove::<GroupCallObject, _>(&path)
            .await;
    });
}

/// Our account went offline: every group call ends.
pub async fn offline(session: &Session) {
    let groups: Vec<_> = session
        .groups
        .groups
        .lock()
        .await
        .values()
        .cloned()
        .collect();
    for group in groups {
        finish(session, &group, "connection lost").await;
    }
}

// --- The call's room ---------------------------------------------------------------

/// Presence from a group call's room. Returns true if it was one.
pub async fn presence(session: &Session, presence: &Presence) -> bool {
    let Some(from) = &presence.from else {
        return false;
    };
    let room = from.to_bare();
    let Some(group) = session.groups.in_room(&room).await else {
        return false;
    };
    let Some(nick) = from.resource().map(|r| r.to_string()) else {
        return true;
    };
    let user = presence.payloads.iter().find(|p| p.is("x", MUC_USER));
    let codes: Vec<&str> = user
        .map(|x| {
            x.children()
                .filter(|c| c.is("status", MUC_USER))
                .filter_map(|c| c.attr("code"))
                .collect()
        })
        .unwrap_or_default();
    let mut g = group.lock().await;
    let is_self = codes.contains(&"110") || nick == g.nick;
    tracing::debug!(%room, %nick, kind = ?presence.type_, ?codes, is_self, "group call room presence");
    match presence.type_ {
        PresenceType::Error => {
            if is_self {
                tracing::warn!(%room, "a group call's room refused us");
                g.state_error();
            }
        }
        PresenceType::Unavailable => {
            if is_self {
                return true;
            }
            let gone = g.occupants.remove(&nick);
            let path = g.path.clone();
            let alone = g.ready && g.had_others && !g.occupants.values().any(|o| o.muji);
            g.changed.notify_waiters();
            drop(g);
            if let Some(real) = gone.and_then(|o| o.real) {
                crate::jingle::end_peer(session, &path, &real).await;
            }
            if alone {
                // Everyone else left.
                hang_up(session, &group, "hung up").await;
            }
        }
        _ => {
            if is_self {
                g.joined = true;
                if codes.contains(&"201") {
                    g.created = true;
                }
                g.changed.notify_waiters();
                return true;
            }
            let real = user
                .and_then(|x| x.get_child("item", MUC_USER))
                .and_then(|i| i.attr("jid"))
                .and_then(|j| j.parse::<Jid>().ok())
                .filter(|j| j.resource().is_some());
            let muji = presence.payloads.iter().find(|p| p.is("muji", MUJI));
            let occupant = Occupant {
                real,
                muji: muji.is_some(),
                preparing: muji.is_some_and(|m| m.has_child("preparing", MUJI)),
                payloads: muji.map(payloads_in).unwrap_or_default(),
            };
            if occupant.muji && !occupant.preparing {
                g.had_others = true;
                if g.state == "calling" {
                    g.state = "active".into();
                    let path = g.path.clone();
                    g.occupants.insert(nick, occupant);
                    g.changed.notify_waiters();
                    drop(g);
                    state_changed(session, &path).await;
                    return true;
                }
            }
            g.occupants.insert(nick, occupant);
            g.changed.notify_waiters();
        }
    }
    true
}

impl Group {
    fn state_error(&mut self) {
        // join() sees it end.
        self.state = "ended".into();
        self.end_reason = "failed".into();
        self.changed.notify_waiters();
    }
}

fn payloads_in(muji: &Element) -> Vec<Payload> {
    let mut out = vec![];
    for content in muji.children().filter(|c| c.is("content", JINGLE)) {
        let Some(d) = content.get_child("description", RTP) else {
            continue;
        };
        let media = d.attr("media").unwrap_or_default().to_owned();
        for p in d.children().filter(|c| c.is("payload-type", RTP)) {
            let (Some(id), Some(name)) =
                (p.attr("id").and_then(|i| i.parse().ok()), p.attr("name"))
            else {
                continue;
            };
            out.push(Payload {
                media: media.clone(),
                id,
                name: name.to_owned(),
                clockrate: p
                    .attr("clockrate")
                    .and_then(|c| c.parse().ok())
                    .unwrap_or(0),
                channels: p.attr("channels").and_then(|c| c.parse().ok()).unwrap_or(1),
            });
        }
    }
    out
}

/// Whether a Jingle session that names `room` is from someone in that
/// group call (or about to be: their presence may come after it). The
/// group's path if so.
pub async fn admits(session: &Session, room: &BareJid, from: &Jid) -> Option<OwnedObjectPath> {
    let group = session.groups.in_room(room).await?;
    let g = group.lock().await;
    if g.state == "ended" || !g.ready {
        return None;
    }
    let known = g.occupants.values().any(|o| o.real.as_ref() == Some(from));
    if !known {
        tracing::debug!(%room, %from, "a group call session before its presence");
    }
    Some(g.path.clone())
}

/// One of the call's sessions came or went.
pub async fn calls_changed(session: &Shared, path: &OwnedObjectPath) {
    if let Ok(iface) = session
        .bus
        .object_server()
        .interface::<_, GroupCallObject>(path)
        .await
    {
        let o = iface.get().await;
        let _ = o.calls_changed(iface.signal_emitter()).await;
    }
}

async fn state_changed(session: &Shared, path: &OwnedObjectPath) {
    if let Ok(iface) = session
        .bus
        .object_server()
        .interface::<_, GroupCallObject>(path)
        .await
    {
        let o = iface.get().await;
        let _ = o.state_changed(iface.signal_emitter()).await;
        let _ = o.end_reason_changed(iface.signal_emitter()).await;
    }
}

// --- D-Bus -------------------------------------------------------------------------

/// `net.dunevent.Piopio.GroupCall`, at `<account>/groupcall/<n>`.
pub struct GroupCallObject {
    session: Session,
    id: String,
}

impl GroupCallObject {
    async fn group(&self) -> zbus::fdo::Result<Arc<Mutex<Group>>> {
        self.session
            .groups
            .get(&self.id)
            .await
            .ok_or_else(|| zbus::fdo::Error::Failed(gettext("the call is over")))
    }
}

#[zbus::interface(name = "net.dunevent.Piopio.GroupCall")]
impl GroupCallObject {
    /// The group chat (or contact) the call is with.
    #[zbus(property)]
    async fn chat(&self) -> String {
        match self.group().await {
            Ok(g) => g.lock().await.chat.to_string(),
            Err(_) => String::new(),
        }
    }

    /// What the group chat is called.
    #[zbus(property)]
    async fn title(&self) -> String {
        let Ok(g) = self.group().await else {
            return String::new();
        };
        let (chat, is_room) = {
            let g = g.lock().await;
            (g.chat.clone(), g.chat_is_room)
        };
        chat_title(&self.session, &chat, is_room).await
    }

    /// incoming or outgoing.
    #[zbus(property)]
    async fn direction(&self) -> String {
        match self.group().await {
            Ok(g) if g.lock().await.direction == Direction::Incoming => "incoming".into(),
            _ => "outgoing".into(),
        }
    }

    /// ringing, calling, joining, active or ended.
    #[zbus(property)]
    async fn state(&self) -> String {
        match self.group().await {
            Ok(g) => g.lock().await.state.clone(),
            Err(_) => "ended".into(),
        }
    }

    /// Why it ended: hung up, declined, cancelled, missed, full, answered
    /// elsewhere, connection lost or failed.
    #[zbus(property)]
    async fn end_reason(&self) -> String {
        match self.group().await {
            Ok(g) => g.lock().await.end_reason.clone(),
            Err(_) => String::new(),
        }
    }

    #[zbus(property)]
    async fn video(&self) -> bool {
        match self.group().await {
            Ok(g) => g.lock().await.video,
            Err(_) => false,
        }
    }

    /// The call with each person in it (`net.dunevent.Piopio.Call`
    /// objects, which need no answering).
    #[zbus(property)]
    async fn calls(&self) -> Vec<OwnedObjectPath> {
        let Ok(g) = self.group().await else {
            return vec![];
        };
        let path = g.lock().await.path.clone();
        crate::jingle::calls_in_group(&self.session, &path).await
    }

    #[zbus(property)]
    fn api_version(&self) -> u32 {
        GROUP_CALL_API_VERSION
    }

    /// Joins the call (an invite).
    async fn accept(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        access::check(&header)?;
        let group = self.group().await?;
        accept(&self.session, &group).await
    }

    /// Declines, or leaves the call.
    async fn hangup(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        access::check(&header)?;
        let group = self.group().await?;
        let reason = if group.lock().await.state == "ringing" {
            "declined"
        } else {
            "hung up"
        };
        hang_up(&self.session, &group, reason).await;
        Ok(())
    }
}
