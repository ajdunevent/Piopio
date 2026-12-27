//! Calls: Jingle Message Initiation (XEP-0353) to ring every device, then
//! a Jingle RTP session (XEP-0166/0167) with ICE and DTLS-SRTP, as
//! Conversations, Dino and Monal do it.
//!
//! The daemon only signals. Media runs in the UI (piopio-call), which
//! hands us SDP and ICE candidates through the `net.dunevent.Piopio.Call`
//! object; we turn them into Jingle and back.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use tokio::sync::Mutex;
use tokio_xmpp::jid::{BareJid, Jid};
use tokio_xmpp::minidom::Element;
use tokio_xmpp::parsers::iq::Iq;
use tokio_xmpp::parsers::message::{Message, MessageType};
use zbus::object_server::SignalEmitter;
use zbus::zvariant::OwnedObjectPath;

use crate::access;
use crate::i18n::gettext;
use crate::jingle_sdp::{self as sdp, Description, JINGLE};
use crate::pep::n;
use crate::session::{Session, Shared, new_id};

pub const JMI: &str = "urn:xmpp:jingle-message:0";
/// XEP-0167's informational messages: a camera or microphone off and on.
const RTP_INFO: &str = "urn:xmpp:jingle:apps:rtp:info:1";
const HINTS: &str = "urn:xmpp:hints";
const CALL_API_VERSION: u32 = 4;
/// An unanswered incoming call stops ringing after this long.
const RING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Incoming,
    Outgoing,
}

/// One call's signalling state.
pub struct CallState {
    pub sid: String,
    pub peer: BareJid,
    /// The device of the peer we are talking to, once known.
    pub peer_full: Option<Jid>,
    pub direction: Direction,
    /// ringing (incoming, not answered), calling (outgoing, not answered),
    /// connecting, active or ended.
    pub state: String,
    pub end_reason: String,
    pub video: bool,
    pub path: OwnedObjectPath,
    /// Our side, from the UI's SDP.
    local: Option<Description>,
    /// Their side, from Jingle.
    remote: Option<Description>,
    /// session-initiate sent (outgoing) or received (incoming).
    initiated: bool,
    /// The user answered (incoming).
    answered: bool,
    /// Counts as work in progress until the call is gone: no update
    /// restarts the service in the middle of it.
    _busy: crate::busy::Busy,
    /// Our candidates (by media line) that arrived before they could be sent.
    queued: Vec<(u32, sdp::Candidate)>,
    /// Our camera is off (we send no picture), as the other side is told.
    video_muted: bool,
    /// Our microphone is muted, as the other side is told.
    audio_muted: bool,
    /// Their contents they've muted (video and audio), by name.
    peer_muted: std::collections::BTreeSet<String>,
    /// Part of a group call: its room and object.
    group: Option<(BareJid, OwnedObjectPath)>,
}

impl CallState {
    /// Whether the Jingle session is under way, so session-info can go.
    fn established(&self) -> bool {
        match self.direction {
            Direction::Outgoing => self.initiated,
            Direction::Incoming => self.state == "active",
        }
    }
}

#[derive(Default)]
pub struct Calls {
    calls: Mutex<HashMap<String, Arc<Mutex<CallState>>>>,
    next: AtomicU32,
}

impl Calls {
    async fn get(&self, sid: &str) -> Option<Arc<Mutex<CallState>>> {
        self.calls.lock().await.get(sid).cloned()
    }
}

fn jmi(name: &str, sid: &str) -> Element {
    Element::builder(name, JMI).attr(n("id"), sid).build()
}

/// A JMI message with a store hint, so it reaches offline devices' archives.
fn jmi_message(to: Jid, payload: Element) -> Message {
    let mut m = Message::new_with_type(MessageType::Chat, Some(to));
    m.payloads.push(payload);
    m.payloads.push(Element::builder("store", HINTS).build());
    m
}

async fn new_call(
    session: &Session,
    sid: String,
    peer: BareJid,
    peer_full: Option<Jid>,
    direction: Direction,
    video: bool,
) -> anyhow::Result<Arc<Mutex<CallState>>> {
    new_call_in(session, sid, peer, peer_full, direction, video, None).await
}

/// A call, perhaps one of a group call's (which connects at once: the
/// group call was answered).
async fn new_call_in(
    session: &Session,
    sid: String,
    peer: BareJid,
    peer_full: Option<Jid>,
    direction: Direction,
    video: bool,
    group: Option<(BareJid, OwnedObjectPath)>,
) -> anyhow::Result<Arc<Mutex<CallState>>> {
    let number = session.calls.next.fetch_add(1, Ordering::SeqCst) + 1;
    let path = OwnedObjectPath::try_from(format!("{}/call/{number}", session.path))?;
    let state = Arc::new(Mutex::new(CallState {
        sid: sid.clone(),
        peer,
        peer_full,
        direction,
        state: if group.is_some() {
            "connecting"
        } else if direction == Direction::Incoming {
            "ringing"
        } else {
            "calling"
        }
        .into(),
        end_reason: String::new(),
        video,
        path: path.clone(),
        local: None,
        remote: None,
        initiated: false,
        answered: false,
        queued: vec![],
        video_muted: false,
        peer_muted: Default::default(),
        audio_muted: false,
        group,
        _busy: crate::busy::Busy::start("a call"),
    }));
    session
        .calls
        .calls
        .lock()
        .await
        .insert(sid.clone(), state.clone());
    session
        .bus
        .object_server()
        .at(
            &path,
            CallObject {
                session: session.clone(),
                sid,
            },
        )
        .await?;
    Ok(state)
}

/// Starts a call: rings all of `peer`'s devices.
pub async fn start(
    session: &Session,
    peer: BareJid,
    video: bool,
) -> anyhow::Result<OwnedObjectPath> {
    if !session.is_online() {
        anyhow::bail!("not connected");
    }
    if crate::busy::handing_over() {
        anyhow::bail!(crate::i18n::gettext(
            "Piopio is restarting after an update; try again in a moment"
        ));
    }
    let sid = new_id();
    let call = new_call(
        session,
        sid.clone(),
        peer.clone(),
        None,
        Direction::Outgoing,
        video,
    )
    .await?;
    let mut propose = Element::builder("propose", JMI).attr(n("id"), sid.as_str());
    propose = propose.append(
        Element::builder("description", sdp::RTP)
            .attr(n("media"), "audio")
            .build(),
    );
    if video {
        propose = propose.append(
            Element::builder("description", sdp::RTP)
                .attr(n("media"), "video")
                .build(),
        );
    }
    session
        .send(jmi_message(Jid::from(peer), propose.build()))
        .await;
    let path = call.lock().await.path.clone();
    Ok(path)
}

/// Calls someone in a group call (`room`, at `group`): straight to Jingle,
/// as they're expecting it. The media then offers.
pub async fn start_in_group(
    session: &Session,
    peer: Jid,
    video: bool,
    room: &BareJid,
    group: &OwnedObjectPath,
) -> anyhow::Result<()> {
    new_call_in(
        session,
        new_id(),
        peer.to_bare(),
        Some(peer),
        Direction::Outgoing,
        video,
        Some((room.clone(), group.clone())),
    )
    .await?;
    Ok(())
}

/// The calls of the group call at `group` that go on.
pub async fn calls_in_group(session: &Shared, group: &OwnedObjectPath) -> Vec<OwnedObjectPath> {
    let calls: Vec<_> = session.calls.calls.lock().await.values().cloned().collect();
    let mut out = vec![];
    for call in calls {
        let c = call.lock().await;
        if c.state != "ended" && c.group.as_ref().is_some_and(|(_, p)| p == group) {
            out.push(c.path.clone());
        }
    }
    out
}

/// Hangs up a group call's calls: all, or the one with `peer`.
async fn end_in_group(session: &Session, group: &OwnedObjectPath, peer: Option<&Jid>) {
    let calls: Vec<_> = session.calls.calls.lock().await.values().cloned().collect();
    for call in calls {
        let (ours, initiated) = {
            let c = call.lock().await;
            (
                c.state != "ended"
                    && c.group.as_ref().is_some_and(|(_, p)| p == group)
                    && peer.is_none_or(|p| c.peer_full.as_ref() == Some(p)),
                c.initiated,
            )
        };
        if ours {
            if initiated {
                send_terminate(session, &call, "success").await;
            }
            finish(session, &call, "hung up").await;
        }
    }
}

/// We leave a group call: every call of it ends.
pub async fn end_group(session: &Session, group: &OwnedObjectPath) {
    end_in_group(session, group, None).await;
}

/// Someone left a group call: our call with them ends.
pub async fn end_peer(session: &Session, group: &OwnedObjectPath, peer: &Jid) {
    end_in_group(session, group, Some(peer)).await;
}

async fn set_state(session: &Shared, call: &Arc<Mutex<CallState>>, state: &str, reason: &str) {
    let (path, rang) = {
        let mut c = call.lock().await;
        if c.state == "ended" || c.state == state {
            return;
        }
        let rang = c.state == "ringing";
        c.state = state.to_owned();
        if !reason.is_empty() {
            c.end_reason = reason.to_owned();
        }
        (c.path.clone(), rang)
    };
    if rang {
        crate::notify::withdraw_call(session, &path).await;
    }
    if let Ok(iface) = session
        .bus
        .object_server()
        .interface::<_, CallObject>(&path)
        .await
    {
        let o = iface.get().await;
        let _ = o.state_changed(iface.signal_emitter()).await;
        let _ = o.end_reason_changed(iface.signal_emitter()).await;
    }
}

/// Ends a call locally and takes it off the bus a little later, so the UI
/// sees how it ended.
async fn finish(session: &Session, call: &Arc<Mutex<CallState>>, reason: &str) {
    set_state(session, call, "ended", reason).await;
    let (sid, path, group) = {
        let c = call.lock().await;
        (c.sid.clone(), c.path.clone(), c.group.clone())
    };
    if let Some((_, group)) = group {
        crate::groupcall::calls_changed(session, &group).await;
    }
    let session = session.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        session.calls.calls.lock().await.remove(&sid);
        let _ = session
            .bus
            .object_server()
            .remove::<CallObject, _>(&path)
            .await;
    });
}

async fn emitter(session: &Shared, path: &OwnedObjectPath) -> Option<SignalEmitter<'static>> {
    SignalEmitter::new(&session.bus, path.clone())
        .ok()
        .map(|e| e.into_owned())
}

// --- JMI messages ----------------------------------------------------------------

/// Handles a Jingle Message Initiation element. Returns true if `message`
/// was one.
pub async fn message(session: &Session, message: &Message, outgoing: bool) -> bool {
    let Some(el) = message.payloads.iter().find(|p| p.ns() == JMI) else {
        return false;
    };
    let Some(sid) = el.attr("id").map(str::to_owned) else {
        return true;
    };
    let from = message.from.clone();
    let existing = session.calls.get(&sid).await;
    match (el.name(), outgoing) {
        ("propose", false) => {
            if existing.is_some() {
                return true;
            }
            let Some(from) = from.filter(|f| f.resource().is_some()) else {
                return true;
            };
            let video = el
                .children()
                .any(|d| d.is("description", sdp::RTP) && d.attr("media") == Some("video"));
            let peer = from.to_bare();
            match new_call(
                session,
                sid.clone(),
                peer.clone(),
                Some(from.clone()),
                Direction::Incoming,
                video,
            )
            .await
            {
                Ok(call) => {
                    // Tell the caller we are ringing.
                    session.send(jmi_message(from, jmi("ringing", &sid))).await;
                    crate::notify::incoming_call(session, &peer, video, &call.lock().await.path)
                        .await;
                    let s = session.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(RING_TIMEOUT).await;
                        if let Some(call) = s.calls.get(&sid).await
                            && call.lock().await.state == "ringing"
                        {
                            finish(&s, &call, "missed").await;
                        }
                    });
                }
                Err(e) => tracing::error!("creating a call: {e:#}"),
            }
        }
        ("proceed", false) => {
            let Some(call) = existing else { return true };
            let ready = {
                let mut c = call.lock().await;
                if c.direction != Direction::Outgoing || c.peer_full.is_some() {
                    return true;
                }
                c.peer_full = from.clone();
                c.local.is_some()
            };
            set_state(session, &call, "connecting", "").await;
            if ready {
                send_initiate(session, &call).await;
            }
        }
        ("ringing", false) => {}
        ("reject", false) | ("retract", false) => {
            if let Some(call) = existing {
                let reason = if el.name() == "reject" {
                    "declined"
                } else {
                    "cancelled"
                };
                finish(session, &call, reason).await;
            }
        }
        // One of our other devices answered or declined.
        ("accept", _) | ("proceed", true) | ("reject", true) => {
            if let Some(call) = existing {
                let mine = call.lock().await.direction == Direction::Incoming
                    && !call.lock().await.answered;
                if mine {
                    finish(session, &call, "answered elsewhere").await;
                }
            }
        }
        _ => {}
    }
    true
}

// --- Jingle IQs ------------------------------------------------------------------

fn jingle(action: &str, sid: &str) -> tokio_xmpp::minidom::ElementBuilder {
    Element::builder("jingle", JINGLE)
        .attr(n("action"), action)
        .attr(n("sid"), sid)
}

async fn send_initiate(session: &Session, call: &Arc<Mutex<CallState>>) {
    let (to, el) = {
        let mut c = call.lock().await;
        let (Some(to), Some(local)) = (c.peer_full.clone(), c.local.clone()) else {
            return;
        };
        let initiator = session
            .bound
            .lock()
            .await
            .clone()
            .map(|j| j.to_string())
            .unwrap_or_default();
        let mut j = jingle("session-initiate", &c.sid).attr(n("initiator"), initiator);
        for content in &local.contents {
            j = j.append(sdp::content_element(content, true));
        }
        if let Some(g) = sdp::group_element(&local) {
            j = j.append(g);
        }
        // Which group call it's in.
        if let Some((room, _)) = &c.group {
            j = j.append(
                Element::builder("muji", crate::groupcall::MUJI)
                    .attr(n("room"), room.as_str())
                    .build(),
            );
        }
        c.initiated = true;
        c.queued.clear(); // already in the contents
        (to, j.build())
    };
    let iq = crate::pep::set(Some(to), el);
    if let Err(e) = session.iq(iq).await {
        tracing::warn!("session-initiate refused: {e}");
        finish(session, call, "failed").await;
        return;
    }
    let told = {
        let c = call.lock().await;
        c.video_muted || c.audio_muted
    };
    if told {
        send_video_muted(session, call).await;
    }
}

async fn send_accept(session: &Session, call: &Arc<Mutex<CallState>>) {
    let (to, el, queued) = {
        let mut c = call.lock().await;
        let (Some(to), Some(local)) = (c.peer_full.clone(), c.local.clone()) else {
            return;
        };
        let responder = session
            .bound
            .lock()
            .await
            .clone()
            .map(|j| j.to_string())
            .unwrap_or_default();
        let mut j = jingle("session-accept", &c.sid).attr(n("responder"), responder);
        for content in &local.contents {
            j = j.append(sdp::content_element(content, true));
        }
        if let Some(g) = sdp::group_element(&local) {
            j = j.append(g);
        }
        (to, j.build(), std::mem::take(&mut c.queued))
    };
    let iq = crate::pep::set(Some(to), el);
    if let Err(e) = session.iq(iq).await {
        tracing::warn!("session-accept refused: {e}");
        finish(session, call, "failed").await;
        return;
    }
    set_state(session, call, "active", "").await;
    let told = {
        let c = call.lock().await;
        c.video_muted || c.audio_muted
    };
    if told {
        send_video_muted(session, call).await;
    }
    for (mline, candidate) in queued {
        let name = call
            .lock()
            .await
            .local
            .as_ref()
            .and_then(|d| d.contents.get(mline as usize))
            .map(|x| x.name.clone());
        if let Some(name) = name {
            send_candidate(session, call, &name, candidate).await;
        }
    }
}

async fn send_candidate(
    session: &Session,
    call: &Arc<Mutex<CallState>>,
    content: &str,
    candidate: sdp::Candidate,
) {
    let (to, el) = {
        let c = call.lock().await;
        let Some(to) = c.peer_full.clone() else {
            return;
        };
        let Some(local) = &c.local else { return };
        let Some(content_desc) = local.contents.iter().find(|x| x.name == content) else {
            return;
        };
        let mut transport = content_desc.clone();
        transport.candidates = vec![candidate];
        let el = jingle("transport-info", &c.sid)
            .append(
                Element::builder("content", JINGLE)
                    .attr(n("creator"), content_desc.creator.as_str())
                    .attr(n("name"), content)
                    .append(sdp::transport_element(&transport, true))
                    .build(),
            )
            .build();
        (to, el)
    };
    let _ = session.iq(crate::pep::set(Some(to), el)).await;
}

/// Our role in the session.
fn role(c: &CallState) -> &'static str {
    match c.direction {
        Direction::Outgoing => "initiator",
        Direction::Incoming => "responder",
    }
}

/// Contents in `new` not yet in `old`, by name, as ours to add.
fn added(old: Option<&Description>, new: &Description, creator: &str) -> Vec<sdp::Content> {
    new.contents
        .iter()
        .filter(|x| !old.is_some_and(|o| o.contents.iter().any(|y| y.name == x.name)))
        .map(|x| sdp::Content {
            creator: creator.to_owned(),
            ..x.clone()
        })
        .collect()
}

/// A new offer from our media during the call: what it adds (video, to a
/// voice call) goes to the other side as content-add (XEP-0166), as Dino
/// and Conversations do it.
async fn add_contents(session: &Session, call: &Arc<Mutex<CallState>>, description: &str) {
    let (to, el) = {
        let mut c = call.lock().await;
        let Some(to) = c.peer_full.clone() else {
            return;
        };
        let role = role(&c);
        let d = sdp::from_sdp(description, role);
        let new = added(c.local.as_ref(), &d, role);
        if new.is_empty() {
            return;
        }
        let mut j = jingle("content-add", &c.sid);
        for content in &new {
            j = j.append(sdp::content_element(content, true));
        }
        if let Some(g) = sdp::group_element(&d) {
            j = j.append(g);
        }
        // The added contents keep their creator: it names them from now on.
        let mut local = c.local.clone().unwrap_or_default();
        local.contents.extend(new);
        local.bundle = d.bundle;
        c.local = Some(local);
        (to, j.build())
    };
    if let Err(e) = session.iq(crate::pep::set(Some(to), el)).await {
        tracing::warn!("content-add refused: {e}");
        return;
    }
    let told = {
        let c = call.lock().await;
        c.video_muted || c.audio_muted
    };
    if told {
        send_video_muted(session, call).await;
    }
}

/// Our media's answer to content they added: content-accept, with ours.
async fn accept_contents(session: &Session, call: &Arc<Mutex<CallState>>, description: &str) {
    let (to, el, video) = {
        let mut c = call.lock().await;
        let Some(to) = c.peer_full.clone() else {
            return;
        };
        let role = role(&c);
        let d = sdp::from_sdp(description, role);
        let mut new = added(c.local.as_ref(), &d, role);
        if new.is_empty() {
            return;
        }
        // Named and created as they added them.
        for content in &mut new {
            if let Some(theirs) = c
                .remote
                .as_ref()
                .and_then(|r| r.contents.iter().find(|x| x.name == content.name))
            {
                content.creator = theirs.creator.clone();
            }
        }
        let mut j = jingle("content-accept", &c.sid);
        for content in &new {
            j = j.append(sdp::content_element(content, true));
        }
        if let Some(g) = sdp::group_element(&d) {
            j = j.append(g);
        }
        let video = new.iter().any(|x| x.media == "video");
        let mut local = c.local.clone().unwrap_or_default();
        local.contents.extend(new);
        local.bundle = d.bundle;
        c.local = Some(local);
        (to, j.build(), video)
    };
    if let Err(e) = session.iq(crate::pep::set(Some(to), el)).await {
        tracing::warn!("content-accept refused: {e}");
    }
    if video {
        video_added(session, call).await;
        // Our camera may be off already (as it is, for video they add):
        // now there's video to say it of.
        if call.lock().await.video_muted {
            send_video_muted(session, call).await;
        }
    }
}

/// The call has video now.
async fn video_added(session: &Shared, call: &Arc<Mutex<CallState>>) {
    let path = {
        let mut c = call.lock().await;
        if c.video {
            return;
        }
        c.video = true;
        c.path.clone()
    };
    if let Ok(iface) = session
        .bus
        .object_server()
        .interface::<_, CallObject>(&path)
        .await
    {
        let _ = iface
            .get()
            .await
            .video_changed(iface.signal_emitter())
            .await;
    }
}

/// Tells the other side whether our camera is off (XEP-0167 mute and
/// unmute, for our video content), as Dino and Conversations show it.
async fn send_video_muted(session: &Session, call: &Arc<Mutex<CallState>>) {
    send_muted(session, call, "video").await;
    // Our microphone too, if it's muted: told once there's a session.
    if call.lock().await.audio_muted {
        send_muted(session, call, "audio").await;
    }
}

/// Tells the other side our camera (`video`) or microphone (`audio`) is
/// muted, or not any more.
async fn send_muted(session: &Session, call: &Arc<Mutex<CallState>>, media: &str) {
    let (to, el) = {
        let c = call.lock().await;
        let Some(to) = c.peer_full.clone() else {
            return;
        };
        let Some(content) = c
            .local
            .as_ref()
            .and_then(|d| d.contents.iter().find(|x| x.media == media))
        else {
            return;
        };
        let muted = if media == "video" {
            c.video_muted
        } else {
            c.audio_muted
        };
        let what = if muted { "mute" } else { "unmute" };
        let el = jingle("session-info", &c.sid)
            .append(
                Element::builder(what, RTP_INFO)
                    .attr(n("creator"), content.creator.as_str())
                    .attr(n("name"), content.name.as_str())
                    .build(),
            )
            .build();
        (to, el)
    };
    let _ = session.iq(crate::pep::set(Some(to), el)).await;
}

/// The other side's camera went off or on.
/// Their video contents, by name.
fn peer_videos(c: &CallState) -> Vec<String> {
    contents_of(c, "video")
}

/// The call's contents of one kind (`audio`, `video`), by name.
fn contents_of(c: &CallState, media: &str) -> Vec<String> {
    let mut names: Vec<String> = vec![];
    for x in c
        .remote
        .iter()
        .chain(c.local.iter())
        .flat_map(|d| d.contents.iter())
        .filter(|x| x.media == media)
    {
        if !names.contains(&x.name) {
            names.push(x.name.clone());
        }
    }
    names
}

/// Whether all their video is muted (their camera's off, and they share
/// nothing).
fn all_muted(c: &CallState) -> bool {
    let videos = peer_videos(c);
    !videos.is_empty() && videos.iter().all(|v| c.peer_muted.contains(v))
}

/// Whether their microphone is muted (all their sound).
fn audio_muted(c: &CallState) -> bool {
    let sound = contents_of(c, "audio");
    !sound.is_empty() && sound.iter().all(|v| c.peer_muted.contains(v))
}

/// They muted or unmuted one of their contents (`name`: a camera, a
/// screen beside it, their microphone), or all (`None`).
async fn peer_video_muted(
    session: &Shared,
    call: &Arc<Mutex<CallState>>,
    name: Option<&str>,
    muted: bool,
) {
    let (path, all_before, all_after, sound_before, sound_after) = {
        let mut c = call.lock().await;
        let mut theirs = peer_videos(&c);
        theirs.extend(contents_of(&c, "audio"));
        let named: Vec<String> = match name {
            Some(n) if theirs.iter().any(|v| v == n) => vec![n.to_owned()],
            Some(_) => return,
            None => theirs,
        };
        let before = all_muted(&c);
        let sound_before = audio_muted(&c);
        let mut changed = false;
        for n in named {
            changed |= if muted {
                c.peer_muted.insert(n)
            } else {
                c.peer_muted.remove(&n)
            };
        }
        if !changed {
            return;
        }
        (
            c.path.clone(),
            before,
            all_muted(&c),
            sound_before,
            audio_muted(&c),
        )
    };
    if let Ok(iface) = session
        .bus
        .object_server()
        .interface::<_, CallObject>(&path)
        .await
    {
        let o = iface.get().await;
        let _ = o.peer_muted_videos_changed(iface.signal_emitter()).await;
        if all_before != all_after {
            let _ = o.peer_video_muted_changed(iface.signal_emitter()).await;
        }
        if sound_before != sound_after {
            let _ = o.peer_audio_muted_changed(iface.signal_emitter()).await;
        }
    }
}

async fn send_terminate(session: &Session, call: &Arc<Mutex<CallState>>, reason: &str) {
    let (to, sid) = {
        let c = call.lock().await;
        let Some(to) = c.peer_full.clone() else {
            return;
        };
        (to, c.sid.clone())
    };
    let el = jingle("session-terminate", &sid)
        .append(
            Element::builder("reason", JINGLE)
                .append(Element::builder(reason, JINGLE).build())
                .build(),
        )
        .build();
    let _ = session.iq(crate::pep::set(Some(to), el)).await;
}

/// Handles a Jingle IQ set. Returns the answer to send.
pub async fn iq(session: &Session, from: Option<Jid>, id: String, payload: Element) -> Iq {
    use tokio_xmpp::parsers::stanza_error::DefinedCondition;
    let reply_ok = crate::session::result(from.clone(), id.clone());
    let unknown = crate::session::error(from.clone(), id.clone(), DefinedCondition::ItemNotFound);
    let Some(from) = from else { return unknown };
    let Some(sid) = payload.attr("sid").map(str::to_owned) else {
        return crate::session::error(Some(from), id, DefinedCondition::BadRequest);
    };
    let action = payload.attr("action").unwrap_or("").to_owned();
    let call = session.calls.get(&sid).await;
    // Only the device we talk to may act on a session.
    if let Some(call) = &call {
        let c = call.lock().await;
        if let Some(full) = &c.peer_full
            && *full != from
        {
            return unknown;
        }
    }
    match action.as_str() {
        "session-initiate" => {
            let call = match call {
                Some(call) => call,
                None => {
                    // Someone in a group call we're in, calling us as they
                    // join: no ringing.
                    if let Some(room) = payload
                        .get_child("muji", crate::groupcall::MUJI)
                        .and_then(|m| m.attr("room"))
                    {
                        let Ok(room) = room.parse::<BareJid>() else {
                            return unknown;
                        };
                        let Some(group) = crate::groupcall::admits(session, &room, &from).await
                        else {
                            return crate::session::error(
                                Some(from),
                                id,
                                DefinedCondition::NotAcceptable,
                            );
                        };
                        let description = sdp::parse_description(&payload);
                        let video = description.contents.iter().any(|c| c.media == "video");
                        let Ok(call) = new_call_in(
                            session,
                            sid.clone(),
                            from.to_bare(),
                            Some(from.clone()),
                            Direction::Incoming,
                            video,
                            Some((room, group.clone())),
                        )
                        .await
                        else {
                            return unknown;
                        };
                        {
                            let mut c = call.lock().await;
                            c.remote = Some(description);
                            c.initiated = true;
                        }
                        crate::groupcall::calls_changed(session, &group).await;
                        return reply_ok;
                    }
                    // Called without a JMI proposal first (older Dino):
                    // ring now.
                    let description = sdp::parse_description(&payload);
                    let video = description.contents.iter().any(|c| c.media == "video");
                    match new_call(
                        session,
                        sid.clone(),
                        from.to_bare(),
                        Some(from.clone()),
                        Direction::Incoming,
                        video,
                    )
                    .await
                    {
                        Ok(call) => {
                            crate::notify::incoming_call(
                                session,
                                &from.to_bare(),
                                video,
                                &call.lock().await.path,
                            )
                            .await;
                            call
                        }
                        Err(_) => return unknown,
                    }
                }
            };
            let answered = {
                let mut c = call.lock().await;
                if c.direction != Direction::Incoming || c.initiated {
                    return crate::session::error(
                        Some(from),
                        id,
                        DefinedCondition::UnexpectedRequest,
                    );
                }
                c.peer_full = Some(from.clone());
                c.remote = Some(sdp::parse_description(&payload));
                c.initiated = true;
                c.answered
            };
            if answered {
                offer_to_ui(session, &call).await;
            }
            reply_ok
        }
        "session-accept" => {
            let Some(call) = call else { return unknown };
            let (path, answer) = {
                let mut c = call.lock().await;
                let d = sdp::parse_description(&payload);
                let answer = sdp::to_sdp(&d, "initiator");
                c.remote = Some(d);
                (c.path.clone(), answer)
            };
            set_state(session, &call, "active", "").await;
            if let Some(e) = emitter(session, &path).await {
                let _ = CallObject::remote_description(&e, "answer", &answer).await;
            }
            reply_ok
        }
        "transport-info" => {
            let Some(call) = call else { return unknown };
            let (path, lines) = {
                let c = call.lock().await;
                let names = |d: Option<&Description>| -> Vec<String> {
                    d.map(|d| d.contents.iter().map(|x| x.name.clone()).collect())
                        .unwrap_or_default()
                };
                let (ours, theirs) = (names(c.local.as_ref()), names(c.remote.as_ref()));
                let mut lines = vec![];
                for content in payload.children().filter(|x| x.is("content", JINGLE)) {
                    let name = content.attr("name").unwrap_or("");
                    // A content they just added isn't in ours until we answer.
                    let mline = ours
                        .iter()
                        .position(|x| x == name)
                        .or_else(|| theirs.iter().position(|x| x == name))
                        .unwrap_or(0) as u32;
                    if let Some(t) = content.get_child("transport", sdp::ICE) {
                        for cand in t.children().filter_map(sdp::parse_candidate) {
                            lines.push((mline, sdp::candidate_to_sdp(&cand)));
                        }
                    }
                }
                (c.path.clone(), lines)
            };
            if let Some(e) = emitter(session, &path).await {
                for (mline, line) in lines {
                    let _ = CallObject::remote_candidate(&e, mline, &line).await;
                }
            }
            reply_ok
        }
        "session-terminate" => {
            if let Some(call) = call {
                let reason = payload
                    .get_child("reason", JINGLE)
                    .and_then(|r| r.children().next())
                    .map(|r| r.name().to_owned())
                    .unwrap_or_else(|| "success".into());
                let reason = match reason.as_str() {
                    "decline" => "declined",
                    "busy" => "busy",
                    "success" => "hung up",
                    _ => "failed",
                };
                finish(session, &call, reason).await;
            }
            reply_ok
        }
        "content-add" => {
            // They add content (video, to a voice call): it goes to our
            // media as a new offer, whose answer becomes content-accept.
            let Some(call) = call else { return unknown };
            let (path, offer) = {
                let mut c = call.lock().await;
                if !c.established() {
                    return crate::session::error(
                        Some(from),
                        id,
                        DefinedCondition::UnexpectedRequest,
                    );
                }
                let added = sdp::parse_description(&payload);
                let mut remote = c.remote.clone().unwrap_or_default();
                for content in added.contents {
                    if !remote.contents.iter().any(|x| x.name == content.name) {
                        remote.contents.push(content);
                    }
                }
                if !added.bundle.is_empty() {
                    remote.bundle = added.bundle;
                }
                let offer = sdp::to_sdp(&remote, role(&c));
                c.remote = Some(remote);
                (c.path.clone(), offer)
            };
            if let Some(e) = emitter(session, &path).await {
                let _ = CallObject::remote_description(&e, "offer", &offer).await;
            }
            reply_ok
        }
        "content-accept" => {
            // Our added content, accepted: their side of it is the answer.
            let Some(call) = call else { return unknown };
            let (path, answer, video) = {
                let mut c = call.lock().await;
                let accepted = sdp::parse_description(&payload);
                let mut remote = c.remote.clone().unwrap_or_default();
                let mut video = false;
                for content in accepted.contents {
                    video |= content.media == "video";
                    match remote.contents.iter_mut().find(|x| x.name == content.name) {
                        Some(x) => *x = content,
                        None => remote.contents.push(content),
                    }
                }
                if !accepted.bundle.is_empty() {
                    remote.bundle = accepted.bundle;
                }
                // In the order of our offer.
                if let Some(local) = &c.local {
                    let order: Vec<&str> = local.contents.iter().map(|x| x.name.as_str()).collect();
                    remote.contents.sort_by_key(|x| {
                        order
                            .iter()
                            .position(|n| *n == x.name)
                            .unwrap_or(usize::MAX)
                    });
                }
                let answer = sdp::to_sdp(&remote, role(&c));
                c.remote = Some(remote);
                (c.path.clone(), answer, video)
            };
            if let Some(e) = emitter(session, &path).await {
                let _ = CallObject::remote_description(&e, "answer", &answer).await;
            }
            if video {
                video_added(session, &call).await;
            }
            reply_ok
        }
        "content-modify" => {
            // Who sends on a content changes (Dino makes video it's given
            // one-way): kept, for the answer that follows.
            let Some(call) = call else { return unknown };
            let mut guard = call.lock().await;
            let c = &mut *guard;
            for changed in payload.children().filter(|x| x.is("content", JINGLE)) {
                let (Some(name), Some(senders)) = (changed.attr("name"), changed.attr("senders"))
                else {
                    continue;
                };
                for d in [c.local.as_mut(), c.remote.as_mut()].into_iter().flatten() {
                    if let Some(x) = d.contents.iter_mut().find(|x| x.name == name) {
                        x.senders = senders.to_owned();
                    }
                }
            }
            reply_ok
        }
        "content-reject" | "content-remove" => {
            // Not taken, or taken away: our media is told it's off.
            let Some(call) = call else { return unknown };
            let (path, answer) = {
                let mut c = call.lock().await;
                let names: Vec<String> = payload
                    .children()
                    .filter(|x| x.is("content", JINGLE))
                    .filter_map(|x| x.attr("name").map(str::to_owned))
                    .collect();
                let Some(mut remote) = c.remote.clone() else {
                    return reply_ok;
                };
                let Some(local) = c.local.clone() else {
                    return reply_ok;
                };
                // Each one rejected answers as inactive, on the transport
                // of their first content.
                let transport = remote.contents.first().cloned();
                for name in &names {
                    let Some(ours) = local.contents.iter().find(|x| x.name == *name) else {
                        continue;
                    };
                    let mut off = transport.clone().unwrap_or_default();
                    off.name = ours.name.clone();
                    off.media = ours.media.clone();
                    off.payloads = ours.payloads.clone();
                    off.creator = ours.creator.clone();
                    off.senders = "none".into();
                    off.candidates.clear();
                    match remote.contents.iter_mut().find(|x| x.name == *name) {
                        Some(x) => x.senders = "none".into(),
                        None => remote.contents.push(off),
                    }
                }
                let order: Vec<&str> = local.contents.iter().map(|x| x.name.as_str()).collect();
                remote.contents.sort_by_key(|x| {
                    order
                        .iter()
                        .position(|n| *n == x.name)
                        .unwrap_or(usize::MAX)
                });
                let answer = sdp::to_sdp(&remote, role(&c));
                c.remote = Some(remote);
                (c.path.clone(), answer)
            };
            if action == "content-reject"
                && let Some(e) = emitter(session, &path).await
            {
                let _ = CallObject::remote_description(&e, "answer", &answer).await;
            }
            reply_ok
        }
        "session-info" => {
            let Some(call) = call else { return unknown };
            let Some(info) = payload.children().next() else {
                // Empty: a ping.
                return reply_ok;
            };
            if info.ns() != RTP_INFO {
                return crate::session::error(
                    Some(from),
                    id,
                    DefinedCondition::FeatureNotImplemented,
                );
            }
            match info.name() {
                "mute" | "unmute" => {
                    // One of their videos (a camera, or a screen shared
                    // beside it), or all of them when unnamed. Their sound
                    // is theirs to mute: nothing to show.
                    peer_video_muted(session, &call, info.attr("name"), info.name() == "mute")
                        .await;
                }
                // active, hold, unhold, ringing: nothing to show.
                _ => {}
            }
            reply_ok
        }
        // Content changes and the like are not supported yet; say so.
        _ => crate::session::error(Some(from), id, DefinedCondition::FeatureNotImplemented),
    }
}

/// Hands the remote offer to the UI (once the user answered and it came).
async fn offer_to_ui(session: &Shared, call: &Arc<Mutex<CallState>>) {
    let (path, offer) = {
        let c = call.lock().await;
        let Some(remote) = &c.remote else { return };
        (c.path.clone(), sdp::to_sdp(remote, "responder"))
    };
    if let Some(e) = emitter(session, &path).await {
        let _ = CallObject::remote_description(&e, "offer", &offer).await;
    }
}

/// Our account went offline: every call ends.
pub async fn offline(session: &Session) {
    let calls: Vec<_> = session.calls.calls.lock().await.values().cloned().collect();
    for call in calls {
        finish(session, &call, "connection lost").await;
    }
}

// --- D-Bus -------------------------------------------------------------------------

/// `net.dunevent.Piopio.Call`, at `<account>/call/<n>`.
pub struct CallObject {
    session: Session,
    sid: String,
}

impl CallObject {
    async fn call(&self) -> zbus::fdo::Result<Arc<Mutex<CallState>>> {
        self.session
            .calls
            .get(&self.sid)
            .await
            .ok_or_else(|| zbus::fdo::Error::Failed(gettext("the call is over")))
    }
}

#[zbus::interface(name = "net.dunevent.Piopio.Call")]
impl CallObject {
    #[zbus(property)]
    async fn peer(&self) -> String {
        match self.call().await {
            Ok(c) => c.lock().await.peer.to_string(),
            Err(_) => String::new(),
        }
    }

    /// The name the other side has in the roster, else their address.
    #[zbus(property)]
    async fn peer_name(&self) -> String {
        let Ok(c) = self.call().await else {
            return String::new();
        };
        let peer = c.lock().await.peer.to_string();
        crate::roster::display_name(&self.session, &peer).await
    }

    /// incoming or outgoing.
    #[zbus(property)]
    async fn direction(&self) -> String {
        match self.call().await {
            Ok(c) if c.lock().await.direction == Direction::Incoming => "incoming".into(),
            _ => "outgoing".into(),
        }
    }

    /// ringing, calling, connecting, active or ended.
    #[zbus(property)]
    async fn state(&self) -> String {
        match self.call().await {
            Ok(c) => c.lock().await.state.clone(),
            Err(_) => "ended".into(),
        }
    }

    /// Why it ended: hung up, declined, cancelled, missed, busy,
    /// answered elsewhere, connection lost or failed.
    #[zbus(property)]
    async fn end_reason(&self) -> String {
        match self.call().await {
            Ok(c) => c.lock().await.end_reason.clone(),
            Err(_) => String::new(),
        }
    }

    #[zbus(property)]
    async fn video(&self) -> bool {
        match self.call().await {
            Ok(c) => c.lock().await.video,
            Err(_) => false,
        }
    }

    #[zbus(property)]
    fn api_version(&self) -> u32 {
        CALL_API_VERSION
    }

    /// The group call it's one of (`net.dunevent.Piopio.GroupCall`), else
    /// "/".
    #[zbus(property)]
    async fn group(&self) -> OwnedObjectPath {
        let fallback = || OwnedObjectPath::try_from("/").expect("a valid path");
        match self.call().await {
            Ok(c) => c
                .lock()
                .await
                .group
                .as_ref()
                .map(|(_, p)| p.clone())
                .unwrap_or_else(fallback),
            Err(_) => fallback(),
        }
    }

    /// The other side's camera is off.
    #[zbus(property)]
    async fn peer_video_muted(&self) -> bool {
        match self.call().await {
            Ok(c) => all_muted(&*c.lock().await),
            Err(_) => false,
        }
    }

    /// Those of their videos they've muted, by Jingle content name (the
    /// media line's id): when they send more than one (a screen beside
    /// their camera), which are paused.
    #[zbus(property)]
    async fn peer_muted_videos(&self) -> Vec<String> {
        match self.call().await {
            Ok(c) => {
                let c = c.lock().await;
                let videos = peer_videos(&c);
                c.peer_muted
                    .iter()
                    .filter(|m| videos.contains(m))
                    .cloned()
                    .collect()
            }
            Err(_) => vec![],
        }
    }

    /// Their microphone is muted.
    #[zbus(property)]
    async fn peer_audio_muted(&self) -> bool {
        match self.call().await {
            Ok(c) => audio_muted(&*c.lock().await),
            Err(_) => false,
        }
    }

    /// Our microphone is muted, or not any more; the other side is told.
    async fn set_audio_muted(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        muted: bool,
    ) -> zbus::fdo::Result<()> {
        access::check(&header)?;
        let call = self.call().await?;
        let now = {
            let mut c = call.lock().await;
            if c.audio_muted == muted {
                return Ok(());
            }
            c.audio_muted = muted;
            c.established()
        };
        if now {
            send_muted(&self.session, &call, "audio").await;
        }
        Ok(())
    }

    /// Our camera is off, or on again: the other side is told, now or once
    /// the session is under way.
    async fn set_video_muted(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        muted: bool,
    ) -> zbus::fdo::Result<()> {
        access::check(&header)?;
        let call = self.call().await?;
        let now = {
            let mut c = call.lock().await;
            if c.video_muted == muted {
                return Ok(());
            }
            c.video_muted = muted;
            c.established()
        };
        if now {
            send_video_muted(&self.session, &call).await;
        }
        Ok(())
    }

    /// Answers an incoming call. The offer then arrives as RemoteDescription.
    async fn accept(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        access::check(&header)?;
        let call = self.call().await?;
        let (to, sid, initiated, grouped) = {
            let mut c = call.lock().await;
            let grouped = c.group.is_some();
            // A group call's sessions need no answering: this asks for
            // the offer.
            let waiting = if grouped {
                !c.answered && c.state == "connecting"
            } else {
                c.state == "ringing"
            };
            if c.direction != Direction::Incoming || !waiting {
                return Err(zbus::fdo::Error::Failed(gettext(
                    "there is nothing to answer",
                )));
            }
            c.answered = true;
            (c.peer_full.clone(), c.sid.clone(), c.initiated, grouped)
        };
        if grouped {
            if initiated {
                offer_to_ui(&self.session, &call).await;
            }
            return Ok(());
        }
        // Other devices stop ringing; the caller goes ahead with us.
        let own = Jid::from(self.session.jid.clone());
        self.session
            .send(jmi_message(own, jmi("accept", &sid)))
            .await;
        if let Some(to) = to {
            self.session
                .send(jmi_message(to, jmi("proceed", &sid)))
                .await;
        }
        set_state(&self.session, &call, "connecting", "").await;
        if initiated {
            offer_to_ui(&self.session, &call).await;
        }
        Ok(())
    }

    /// Declines, cancels or hangs up.
    async fn hangup(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        access::check(&header)?;
        let call = self.call().await?;
        let (direction, state, initiated, sid, peer, peer_full) = {
            let c = call.lock().await;
            (
                c.direction,
                c.state.clone(),
                c.initiated,
                c.sid.clone(),
                c.peer.clone(),
                c.peer_full.clone(),
            )
        };
        let reason = match (direction, state.as_str()) {
            (_, "ended") => return Ok(()),
            (Direction::Incoming, "ringing") => {
                // Decline, and stop our other devices ringing too.
                if let Some(to) = &peer_full {
                    self.session
                        .send(jmi_message(to.clone(), jmi("reject", &sid)))
                        .await;
                }
                let own = Jid::from(self.session.jid.clone());
                self.session
                    .send(jmi_message(own, jmi("reject", &sid)))
                    .await;
                if initiated {
                    send_terminate(&self.session, &call, "decline").await;
                }
                "declined"
            }
            (Direction::Outgoing, "calling") => {
                self.session
                    .send(jmi_message(Jid::from(peer), jmi("retract", &sid)))
                    .await;
                "cancelled"
            }
            _ => {
                if initiated {
                    send_terminate(&self.session, &call, "success").await;
                } else if let Some(to) = peer_full {
                    self.session
                        .send(jmi_message(to, jmi("retract", &sid)))
                        .await;
                }
                "hung up"
            }
        };
        finish(&self.session, &call, reason).await;
        Ok(())
    }

    /// Our offer (outgoing) or answer (incoming), as SDP from WebRTC.
    async fn set_local_description(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        kind: &str,
        description: &str,
    ) -> zbus::fdo::Result<()> {
        access::check(&header)?;
        let call = self.call().await?;
        // Once the session is under way, a new offer adds content (video
        // to a voice call), and an answer accepts content they added.
        if call.lock().await.established() {
            return match kind {
                "offer" => {
                    add_contents(&self.session, &call, description).await;
                    Ok(())
                }
                _ => {
                    accept_contents(&self.session, &call, description).await;
                    Ok(())
                }
            };
        }
        let (direction, ready) = {
            let mut c = call.lock().await;
            let author = if c.direction == Direction::Outgoing {
                "initiator"
            } else {
                "responder"
            };
            if (kind == "offer") != (c.direction == Direction::Outgoing) {
                return Err(zbus::fdo::Error::InvalidArgs(
                    "an outgoing call offers, an incoming one answers".into(),
                ));
            }
            let mut d = sdp::from_sdp(description, author);
            // Candidates that came before the description.
            if c.direction == Direction::Outgoing {
                for (mline, cand) in std::mem::take(&mut c.queued) {
                    if let Some(x) = d.contents.get_mut(mline as usize) {
                        x.candidates.push(cand);
                    }
                }
            }
            c.local = Some(d);
            (c.direction, c.peer_full.is_some())
        };
        match direction {
            Direction::Outgoing if ready => send_initiate(&self.session, &call).await,
            Direction::Incoming => send_accept(&self.session, &call).await,
            _ => {}
        }
        Ok(())
    }

    /// One of our ICE candidates ("candidate:…") for media line `mline`.
    async fn add_local_candidate(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        mline: u32,
        candidate: &str,
    ) -> zbus::fdo::Result<()> {
        access::check(&header)?;
        let call = self.call().await?;
        let Some(cand) = sdp::candidate_from_sdp(candidate) else {
            return Err(zbus::fdo::Error::InvalidArgs(gettext(
                "not an ICE candidate",
            )));
        };
        let send_now = {
            let mut c = call.lock().await;
            let content = c
                .local
                .as_ref()
                .and_then(|d| d.contents.get(mline as usize))
                .map(|x| x.name.clone());
            let sent = match c.direction {
                Direction::Outgoing => c.initiated,
                Direction::Incoming => c.state == "active",
            };
            match (content, sent, c.direction) {
                (Some(name), true, _) => Some(name),
                // Not offered yet: it goes into the session-initiate.
                (Some(_), false, Direction::Outgoing) => {
                    if let Some(x) = c
                        .local
                        .as_mut()
                        .and_then(|d| d.contents.get_mut(mline as usize))
                    {
                        x.candidates.push(cand.clone());
                    }
                    None
                }
                _ => {
                    c.queued.push((mline, cand.clone()));
                    None
                }
            }
        };
        if let Some(name) = send_now {
            send_candidate(&self.session, &call, &name, cand).await;
        }
        Ok(())
    }

    /// The other side's offer or answer, for WebRTC.
    #[zbus(signal)]
    async fn remote_description(
        emitter: &SignalEmitter<'_>,
        kind: &str,
        description: &str,
    ) -> zbus::Result<()>;

    /// One of the other side's ICE candidates.
    #[zbus(signal)]
    async fn remote_candidate(
        emitter: &SignalEmitter<'_>,
        mline: u32,
        candidate: &str,
    ) -> zbus::Result<()>;
}
