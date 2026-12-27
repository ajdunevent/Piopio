//! Call media for Piopio: one WebRTC peer connection in GStreamer's
//! webrtcbin, with Opus audio (and VP8 video when asked).
//!
//! It lives in the UI process (a call only exists while someone is looking
//! at it). Signalling goes through the daemon, which turns the SDP and ICE
//! candidates this produces into Jingle and back.
//!
//! Events are delivered on GStreamer's threads; the caller moves them to
//! its main loop.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, anyhow};
pub use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_sdp as gst_sdp;
use gstreamer_video as gst_video;
use gstreamer_webrtc as gst_webrtc;

/// Whether this side writes the offer or the answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Offerer,
    Answerer,
}

/// Where media comes from and goes to, as GStreamer bin descriptions.
#[derive(Clone, Debug)]
pub struct Media {
    pub audio_source: String,
    pub audio_sink: String,
    pub video: bool,
    pub video_source: String,
    /// The element the other side's video goes to (named "video"); the
    /// UI takes the paintable from gtk4paintablesink.
    pub video_sink: String,
}

impl Default for Media {
    fn default() -> Self {
        Self {
            audio_source: "autoaudiosrc".into(),
            audio_sink: "autoaudiosink".into(),
            video: false,
            video_source: "autovideosrc".into(),
            video_sink: "gtk4paintablesink".into(),
        }
    }
}

/// Something the other side needs to hear about, or the call's progress.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// Our offer or answer ("offer" or "answer", SDP text).
    LocalDescription { kind: String, sdp: String },
    /// One of our ICE candidates ("candidate:…" for media line `mline`).
    LocalCandidate { mline: u32, candidate: String },
    /// new, checking, connected, completed, failed, disconnected or closed.
    Connection(String),
    /// Audio from the other side is arriving.
    AudioFlowing,
    /// A video stream arrived: the paintable sink element to show it, and
    /// its media line's id (the Jingle content's name), which says which of
    /// theirs it is when they send more than one.
    RemoteVideo {
        sink: gst::Element,
        mid: Option<String>,
    },
    /// How loud the other side is now, in decibels (0 at the loudest), ten
    /// times a second.
    Loudness(f64),
    /// The microphone from [`Local::set_microphone`] stopped working: it's
    /// the usual one again.
    MicrophoneLost,
    /// Our own video is being sent; the sink element showing it to us.
    /// From now on [`Call::switch_camera`] can change its camera.
    LocalVideo(gst::Element),
    /// Something went wrong (the text says what).
    Error(String),
}

type Handler = Arc<dyn Fn(Event) + Send + Sync>;

/// What we send, once for however many calls: the microphone and the
/// camera, each encoded once, with what we see of ourselves. A call has
/// one to itself; in a group call every person's call shares it.
pub struct Local {
    pipeline: gst::Pipeline,
    media: Media,
    /// Where [`Event::LocalVideo`] and errors go.
    events: Handler,
    /// The microphone, encoded, into a tee each call takes from.
    audio: Mutex<Option<Audio>>,
    /// The microphone to use, when not the usual one.
    microphone: Mutex<Option<String>>,
    /// Who's told how loud what they receive is, by the name of the
    /// element that measures it.
    listeners: Mutex<std::collections::HashMap<String, Handler>>,
    camera: Mutex<Camera>,
}

/// Our sound: its source, which can change during the call, and what it
/// feeds.
struct Audio {
    source: gst::Element,
    /// It's the usual microphone.
    usual: bool,
    /// Everything after the source, up to the encoder.
    rest: gst::Element,
    tee: gst::Element,
    /// Counts sources, for unique names.
    made: u32,
}

/// What a microphone's source is named after.
const MICROPHONE: &str = "piopio-microphone-";

/// Our video's source, which can change during the call, and what it
/// feeds.
#[derive(Default)]
struct Camera {
    /// The source in use.
    source: Option<gst::Element>,
    /// Everything after the source: preview and encoder.
    rest: Option<gst::Element>,
    /// The encoded picture, which each call takes from.
    out: Option<gst::Element>,
    /// Counts sources, for unique names.
    made: u32,
}

impl Local {
    /// A pipeline for our media; nothing starts until a call wants it.
    pub fn new(
        media: Media,
        events: impl Fn(Event) + Send + Sync + 'static,
    ) -> anyhow::Result<Arc<Self>> {
        Self::with_handler(media, Arc::new(events))
    }

    fn with_handler(media: Media, events: Handler) -> anyhow::Result<Arc<Self>> {
        gst::init()?;
        let local = Arc::new(Self {
            pipeline: gst::Pipeline::new(),
            media,
            events,
            audio: Mutex::default(),
            microphone: Mutex::default(),
            listeners: Mutex::default(),
            camera: Mutex::default(),
        });
        let bus = local.pipeline.bus().context("a pipeline has a bus")?;
        let weak = Arc::downgrade(&local);
        bus.set_sync_handler(move |_, msg| {
            if let gst::MessageView::Element(e) = msg.view()
                && let Some(s) = e.structure().filter(|s| s.name() == "level")
                && let Some(local) = weak.upgrade()
                && let Some(src) = msg.src()
                && let Some(told) = local
                    .listeners
                    .lock()
                    .expect("lock")
                    .get(src.name().as_str())
                    .cloned()
            {
                // The loudest channel.
                let rms = s.get::<gst::glib::ValueArray>("rms").ok().and_then(|a| {
                    a.iter()
                        .filter_map(|v| v.get::<f64>().ok())
                        .reduce(f64::max)
                });
                if let Some(db) = rms {
                    told(Event::Loudness(db));
                }
            }
            if let gst::MessageView::Error(e) = msg.view()
                && let Some(local) = weak.upgrade()
            {
                if local.chosen_microphone_failed(msg) {
                    // The usual one again, off the bus's thread.
                    std::thread::spawn(move || {
                        if local.set_microphone(None).is_ok() {
                            (local.events)(Event::MicrophoneLost);
                        }
                    });
                } else if local.concerns_call(msg) {
                    (local.events)(Event::Error(e.error().to_string()));
                }
            }
            gst::BusSyncReply::Drop
        });
        local.pipeline.set_state(gst::State::Playing)?;
        Ok(local)
    }

    /// The tee the microphone's Opus comes out of, started on first use.
    fn audio_out(&self) -> anyhow::Result<gst::Element> {
        let mut audio = self.audio.lock().expect("lock");
        if let Some(a) = &*audio {
            return Ok(a.tee.clone());
        }
        let rest = gst::parse::bin_from_description(
            "queue leaky=downstream max-size-time=500000000 ! audioconvert ! audioresample \
             ! volume name=microphone ! opusenc",
            true,
        )?
        .upcast::<gst::Element>();
        // A microphone that fails says nothing more will come, but another
        // may take its place: the call goes on.
        if let Some(entry) = rest.static_pad("sink") {
            entry.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, |_, info| {
                match info.event().map(|e| e.type_()) {
                    Some(gst::EventType::Eos) => gst::PadProbeReturn::Drop,
                    _ => gst::PadProbeReturn::Ok,
                }
            });
        }
        let tee = gst::ElementFactory::make("tee")
            .property("allow-not-linked", true)
            .build()?;
        self.pipeline.add_many([&rest, &tee])?;
        rest.link(&tee)?;
        tee.sync_state_with_parent()?;
        rest.sync_state_with_parent()?;
        let chosen = self.microphone.lock().expect("lock").clone();
        let (source, usual) = match chosen.as_deref().map(|d| self.plug_microphone(&rest, d, 1)) {
            Some(Ok(source)) => (source, false),
            _ => (
                self.plug_microphone(&rest, &self.media.audio_source, 1)?,
                true,
            ),
        };
        *audio = Some(Audio {
            source,
            usual,
            rest,
            tee: tee.clone(),
            made: 1,
        });
        Ok(tee)
    }

    /// A microphone, started, sending to `rest`.
    fn plug_microphone(
        &self,
        rest: &gst::Element,
        description: &str,
        number: u32,
    ) -> anyhow::Result<gst::Element> {
        let source = gst::parse::bin_from_description_with_name(
            description,
            true,
            &format!("{MICROPHONE}{number}"),
        )?
        .upcast::<gst::Element>();
        self.pipeline.add(&source)?;
        let started = source
            .link(rest)
            .map_err(anyhow::Error::from)
            .and_then(|()| Ok(source.sync_state_with_parent()?));
        if let Err(e) = started {
            let _ = source.set_state(gst::State::Null);
            let _ = self.pipeline.remove(&source);
            return Err(e);
        }
        Ok(source)
    }

    /// Listens to another microphone (a GStreamer description), or the
    /// usual one again with `None`. If it can't be used, it's the usual
    /// one, and the error says why.
    pub fn set_microphone(&self, description: Option<&str>) -> anyhow::Result<()> {
        *self.microphone.lock().expect("lock") = description.map(str::to_owned);
        let mut audio = self.audio.lock().expect("lock");
        // Not started yet: it starts with that one.
        let Some(a) = audio.as_mut() else {
            return Ok(());
        };
        // Let go of first: some can only be used by one at a time.
        let _ = a.source.set_state(gst::State::Null);
        let _ = self.pipeline.remove(&a.source);
        a.made += 1;
        let wanted = description.unwrap_or(&self.media.audio_source);
        match self.plug_microphone(&a.rest, wanted, a.made) {
            Ok(source) => {
                a.source = source;
                a.usual = description.is_none();
                Ok(())
            }
            Err(e) => {
                *self.microphone.lock().expect("lock") = None;
                a.made += 1;
                a.source = self.plug_microphone(&a.rest, &self.media.audio_source, a.made)?;
                a.usual = true;
                Err(e)
            }
        }
    }

    /// Whether an error is from a microphone chosen in place of the usual
    /// one (which then takes over again).
    fn chosen_microphone_failed(&self, msg: &gst::Message) -> bool {
        let Some(src) = msg.src() else { return false };
        if !src.path_string().contains(MICROPHONE) {
            return false;
        }
        // Being changed just now: that's seen to there.
        let Ok(audio) = self.audio.try_lock() else {
            return false;
        };
        audio.as_ref().is_some_and(|a| {
            !a.usual
                && src
                    .path_string()
                    .split('/')
                    .any(|p| p == a.source.name().as_str())
        })
    }

    /// The tee our VP8 comes out of, started on first use: the source on
    /// its own, so it can be swapped; after it, what we see of ourselves
    /// and the encoder.
    fn video_out(&self) -> anyhow::Result<gst::Element> {
        if let Some(out) = self.camera.lock().expect("lock").out.clone() {
            return Ok(out);
        }
        // Without the sink that shows it, we don't see ourselves, but the
        // call goes on.
        let preview = match self.media.video_sink.split_whitespace().next() {
            Some(e) if gst::ElementFactory::find(e).is_some() => self.media.video_sink.as_str(),
            _ => "fakesink sync=false",
        };
        // The encoder starts afresh when a new camera's picture has another
        // size. The preview doesn't wait to preroll: added to a playing
        // pipeline, it would hold up what's sent. Both queues drop rather
        // than wait, so a camera is never stuck pushing (webrtcbin holds
        // its input until the call connects) and can always be stopped;
        // nor is a new camera stuck asking them how to allocate, which
        // they'd only answer once their frames are taken.
        let rest = gst::parse::bin_from_description(
            &format!(
                "videoconvert ! videoflip name=rotate method=none ! videoconvert ! videoscale ! videorate \
                 ! video/x-raw,width=[1,1280],height=[1,1280],framerate=[1/1,30/1],pixel-aspect-ratio=1/1 \
                 ! identity drop-allocation=true ! tee name=own \
                 own. ! queue leaky=downstream max-size-buffers=2 ! videoconvert ! vp8enc deadline=1 target-bitrate=800000 keyframe-max-dist=60 \
                 own. ! queue leaky=downstream max-size-buffers=1 ! videoconvert ! {preview} name=preview async=false",
            ),
            true,
        )?;
        let preview = rest.by_name("preview");
        let rest = rest.upcast::<gst::Element>();
        let out = gst::ElementFactory::make("tee")
            .property("allow-not-linked", true)
            .build()?;
        let source = self.new_source(&self.media.video_source)?;
        self.pipeline.add_many([&rest, &source, &out])?;
        source.link(&rest)?;
        rest.link(&out)?;
        out.sync_state_with_parent()?;
        rest.sync_state_with_parent()?;
        source.sync_state_with_parent()?;
        {
            let mut camera = self.camera.lock().expect("lock");
            camera.source = Some(source);
            camera.rest = Some(rest);
            camera.out = Some(out.clone());
        }
        if let Some(preview) = preview {
            (self.events)(Event::LocalVideo(preview));
        }
        Ok(out)
    }

    /// Starts our video (black until a camera's put in place), before any
    /// call sends it: [`Event::LocalVideo`] follows, once.
    pub fn start_video(&self) -> anyhow::Result<()> {
        self.video_out().map(|_| ())
    }

    /// What turns our picture (a `videoflip`, kept across cameras), to keep
    /// it upright as the phone turns.
    pub fn rotator(&self) -> Option<gst::Element> {
        let rest = self.camera.lock().ok()?.rest.clone()?;
        rest.downcast::<gst::Bin>().ok()?.by_name("rotate")
    }

    /// Whether our video has started (perhaps black, while the camera's
    /// off).
    pub fn has_video(&self) -> bool {
        self.camera.lock().is_ok_and(|c| c.rest.is_some())
    }

    /// Mutes or unmutes our microphone (sending silence, so the streams
    /// stay alive).
    pub fn set_muted(&self, muted: bool) {
        if let Some(volume) = self.pipeline.by_name("microphone") {
            volume.set_property("mute", muted);
        }
    }

    /// Stops everything.
    pub fn stop(&self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }

    /// A source from its description, named as a camera.
    fn new_source(&self, description: &str) -> anyhow::Result<gst::Element> {
        // Something after it, as a description may end in caps, which
        // can't stand last.
        let bin = gst::parse::bin_from_description(&format!("{description} ! identity"), true)?;
        let mut camera = self.camera.lock().expect("lock");
        camera.made += 1;
        bin.set_property("name", format!("{CAMERA}{}", camera.made));
        Ok(bin.upcast())
    }

    /// Whether an error is the call's: not from a camera being tried or
    /// let go.
    fn concerns_call(&self, msg: &gst::Message) -> bool {
        let Some(src) = msg.src() else { return true };
        let path = src.path_string();
        // A microphone let go of, or one failing as it's changed (which
        // is seen to there), isn't the call's concern.
        if path.contains(MICROPHONE) {
            let Ok(audio) = self.audio.try_lock() else {
                return false;
            };
            return audio
                .as_ref()
                .is_some_and(|a| path.split('/').any(|p| p == a.source.name().as_str()));
        }
        let Some(at) = path.find(CAMERA) else {
            return true;
        };
        let name: String = path[at..].chars().take_while(|c| *c != '/').collect();
        let current = self
            .camera
            .lock()
            .ok()
            .and_then(|c| c.source.as_ref().map(|s| s.name().to_string()));
        current.as_deref() == Some(name.as_str())
    }

    /// Changes the camera we send, without stopping the call: the new
    /// source is started on its own and put in place once its first frame
    /// comes, within `wait`; if it doesn't come, the call keeps the one it
    /// had. The old one is stopped first when `release` (a phone can't
    /// run two cameras at once); it isn't restarted if the new one fails.
    ///
    /// Blocks while the camera starts, so call it off the main thread.
    pub fn switch_camera(
        &self,
        description: &str,
        wait: std::time::Duration,
        release: bool,
    ) -> anyhow::Result<()> {
        let rest = self
            .camera
            .lock()
            .expect("lock")
            .rest
            .clone()
            .context("no video yet")?;
        let new = self.new_source(description)?;
        let trial = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .property("async", false)
            .build()?;
        self.pipeline.add_many([&new, &trial])?;
        let cleanup = |pipeline: &gst::Pipeline, new: &gst::Element, trial: &gst::Element| {
            let _ = new.set_state(gst::State::Null);
            let _ = trial.set_state(gst::State::Null);
            let _ = pipeline.remove_many([new, trial]);
        };
        if release {
            let old = self.camera.lock().expect("lock").source.take();
            if let Some(old) = old {
                old.unlink(&rest);
                let _ = old.set_state(gst::State::Null);
                let _ = self.pipeline.remove(&old);
            }
        }
        if let Err(e) = new.link(&trial) {
            cleanup(&self.pipeline, &new, &trial);
            return Err(e.into());
        }
        let pad = new.static_pad("src").context("the source has no output")?;
        let (first_tx, first_rx) = std::sync::mpsc::channel();
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            let _ = first_tx.send(());
            gst::PadProbeReturn::Remove
        });
        let _ = trial.sync_state_with_parent();
        if new.sync_state_with_parent().is_err() || first_rx.recv_timeout(wait).is_err() {
            cleanup(&self.pipeline, &new, &trial);
            return Err(anyhow!("the camera didn't start"));
        }
        // In place, between two of its frames: the old source goes, the
        // new one feeds what the old one did.
        let rest_sink = rest.static_pad("sink").context("no input for video")?;
        let trial_sink = trial.static_pad("sink").context("no input on the trial")?;
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let old = self.camera.lock().expect("lock").source.take();
        {
            let old = old.clone();
            pad.add_probe(gst::PadProbeType::BLOCK_DOWNSTREAM, move |pad, _| {
                if let Some(old) = &old {
                    let _ = old.set_state(gst::State::Null);
                    if let Some(old_pad) = old.static_pad("src") {
                        let _ = old_pad.unlink(&rest_sink);
                    }
                }
                let _ = pad.unlink(&trial_sink);
                let linked = pad.link(&rest_sink).is_ok();
                let _ = done_tx.send(linked);
                gst::PadProbeReturn::Remove
            });
        }
        let linked = done_rx.recv_timeout(wait).unwrap_or(false);
        let _ = trial.set_state(gst::State::Null);
        let _ = self.pipeline.remove(&trial);
        if let Some(old) = old {
            let _ = old.set_state(gst::State::Null);
            let _ = self.pipeline.remove(&old);
        }
        if !linked {
            let _ = new.set_state(gst::State::Null);
            let _ = self.pipeline.remove(&new);
            return Err(anyhow!("the camera couldn't be put in place"));
        }
        self.camera.lock().expect("lock").source = Some(new);
        Ok(())
    }
}

/// The media line of `media` in an offer that the offerer would receive
/// (sendrecv or recvonly), so we'd send it.
fn wants_us_to_send(offer: &gst_sdp::SDPMessage, media: &str) -> Option<u32> {
    offer
        .medias()
        .position(|m| {
            m.media() == Some(media)
                && !m
                    .attributes()
                    .any(|a| matches!(a.key(), "sendonly" | "inactive"))
        })
        .map(|i| i as u32)
}

/// The payload type `offer` uses for a codec, else `default`.
fn pt_for(offer: Option<&gst_sdp::SDPMessage>, media: &str, codec: &str, default: u32) -> u32 {
    offer
        .and_then(|o| {
            o.medias().find(|m| m.media() == Some(media)).and_then(|m| {
                m.attributes().find_map(|a| {
                    let v = a.value()?;
                    (a.key() == "rtpmap" && v.to_uppercase().contains(codec))
                        .then(|| v.split(' ').next()?.parse().ok())
                        .flatten()
                })
            })
        })
        .unwrap_or(default)
}

/// Sources are named so; errors from one that isn't the one in use (one
/// being tried, or one let go) don't concern the call.
const CAMERA: &str = "camera-";

/// Checks that the GStreamer elements calls need are installed.
pub fn check() -> anyhow::Result<()> {
    gst::init()?;
    for e in [
        "webrtcbin",
        "nicesrc",
        "dtlssrtpenc",
        "srtpenc",
        "opusenc",
        "opusdec",
        "rtpopuspay",
    ] {
        if gst::ElementFactory::find(e).is_none() {
            return Err(anyhow!("the GStreamer element {e} is missing"));
        }
    }
    Ok(())
}

pub struct Call {
    local: Arc<Local>,
    /// The local media is this call's alone (stopped with it).
    alone: bool,
    webrtc: gst::Element,
    role: Role,
    events: Handler,
    sending: Mutex<bool>,
    /// What this call adds to the pipeline: the branches it takes from
    /// our audio and video (with the tee pads they hang from), and the
    /// decoders and sinks for what it receives.
    audio_branch: Mutex<Option<(gst::Element, gst::Pad)>>,
    video_branch: Mutex<Option<(gst::Element, gst::Pad)>>,
    received: Mutex<Vec<gst::Element>>,
    /// What measures how loud they are, by name.
    listening: Mutex<Vec<String>>,
    /// Branches made before webrtcbin runs, started once it does.
    pending: Mutex<Vec<(gst::Element, gst::Pad)>>,
    /// The first offer and answer are done: offers from now on add to the
    /// call.
    negotiated: AtomicBool,
    /// We added video and want to offer it.
    wants_offer: AtomicBool,
    /// The first offer is made (it's asked for more than once).
    offered: AtomicBool,
}

impl Call {
    /// Sets up a peer connection with media of its own. An offerer creates
    /// its offer right away; an answerer waits for
    /// [`Call::set_remote_description`].
    pub fn new(
        role: Role,
        media: Media,
        stun: Option<&str>,
        turn: &[String],
        events: impl Fn(Event) + Send + Sync + 'static,
    ) -> anyhow::Result<Arc<Self>> {
        let events: Handler = Arc::new(events);
        let local = Local::with_handler(media, events.clone())?;
        Self::make(local, true, role, stun, turn, events)
    }

    /// Sets up a peer connection sending `local`'s media, shared with other
    /// calls (one to each person in a group call). [`Event::LocalVideo`]
    /// and errors go to `local`'s handler.
    pub fn join(
        local: &Arc<Local>,
        role: Role,
        stun: Option<&str>,
        turn: &[String],
        events: impl Fn(Event) + Send + Sync + 'static,
    ) -> anyhow::Result<Arc<Self>> {
        Self::make(local.clone(), false, role, stun, turn, Arc::new(events))
    }

    fn make(
        local: Arc<Local>,
        alone: bool,
        role: Role,
        stun: Option<&str>,
        turn: &[String],
        events: Handler,
    ) -> anyhow::Result<Arc<Self>> {
        let webrtc = gst::ElementFactory::make("webrtcbin")
            .property_from_str("bundle-policy", "max-bundle")
            .build()
            .context("webrtcbin")?;
        if let Some(stun) = stun {
            webrtc.set_property("stun-server", stun);
        }
        for t in turn {
            let _: bool = webrtc.emit_by_name("add-turn-server", &[t]);
        }
        local.pipeline.add(&webrtc)?;
        let call = Arc::new(Self {
            local,
            alone,
            webrtc,
            role,
            events,
            sending: Mutex::new(false),
            audio_branch: Mutex::default(),
            video_branch: Mutex::default(),
            received: Mutex::default(),
            listening: Mutex::default(),
            pending: Mutex::default(),
            negotiated: AtomicBool::new(false),
            wants_offer: AtomicBool::new(false),
            offered: AtomicBool::new(false),
        });

        let weak = Arc::downgrade(&call);
        call.webrtc
            .connect("on-ice-candidate", false, move |values| {
                let mline = values[1].get::<u32>().ok()?;
                let candidate = values[2].get::<String>().ok()?;
                if let Some(call) = weak.upgrade()
                    && !candidate.is_empty()
                {
                    (call.events)(Event::LocalCandidate { mline, candidate });
                }
                None
            });
        let weak = Arc::downgrade(&call);
        call.webrtc
            .connect_notify(Some("ice-connection-state"), move |webrtc, _| {
                let state =
                    webrtc.property::<gst_webrtc::WebRTCICEConnectionState>("ice-connection-state");
                let name = match state {
                    gst_webrtc::WebRTCICEConnectionState::New => "new",
                    gst_webrtc::WebRTCICEConnectionState::Checking => "checking",
                    gst_webrtc::WebRTCICEConnectionState::Connected => "connected",
                    gst_webrtc::WebRTCICEConnectionState::Completed => "completed",
                    gst_webrtc::WebRTCICEConnectionState::Failed => "failed",
                    gst_webrtc::WebRTCICEConnectionState::Disconnected => "disconnected",
                    gst_webrtc::WebRTCICEConnectionState::Closed => "closed",
                    _ => "unknown",
                };
                if let Some(call) = weak.upgrade() {
                    (call.events)(Event::Connection(name.into()));
                }
            });
        let weak = Arc::downgrade(&call);
        call.webrtc.connect_pad_added(move |_, pad| {
            if let Some(call) = weak.upgrade()
                && pad.direction() == gst::PadDirection::Src
                && let Err(e) = call.receive(pad)
            {
                (call.events)(Event::Error(format!("{e:#}")));
            }
        });

        // The first offer, from the offerer; later, one that adds what we
        // asked to add, from either side.
        let weak = Arc::downgrade(&call);
        call.webrtc
            .connect("on-negotiation-needed", false, move |_| {
                if let Some(call) = weak.upgrade() {
                    // Asked for more than once.
                    let first = call.role == Role::Offerer
                        && !call.negotiated.load(Ordering::SeqCst)
                        && !call.offered.swap(true, Ordering::SeqCst);
                    let more = call.negotiated.load(Ordering::SeqCst)
                        && call.wants_offer.swap(false, Ordering::SeqCst);
                    if first || more {
                        call.create("create-offer");
                    }
                }
                None
            });
        // What we send is in it before it runs, so its first offer has it;
        // only then does it flow from our tees, so it doesn't meet webrtcbin
        // stopped.
        if role == Role::Offerer {
            call.add_senders(None)?;
        }
        call.webrtc.sync_state_with_parent()?;
        for (bin, pad) in std::mem::take(&mut *call.pending.lock().expect("lock")) {
            bin.sync_state_with_parent()?;
            pad.link(&bin.static_pad("sink").context("the branch has no input")?)?;
        }
        Ok(call)
    }

    /// The media this call sends.
    pub fn local(&self) -> &Arc<Local> {
        &self.local
    }

    /// A branch from one of our tees, as a new bin: its output is linked
    /// by `link` and it's started before it hangs from the tee, so what
    /// already flows there never meets it stopped or unlinked.
    fn branch(
        &self,
        tee: &gst::Element,
        description: &str,
        link: impl FnOnce(&gst::Element) -> anyhow::Result<()>,
    ) -> anyhow::Result<(gst::Element, gst::Pad)> {
        let bin = gst::parse::bin_from_description(description, true)?.upcast::<gst::Element>();
        self.local.pipeline.add(&bin)?;
        if let Err(e) = link(&bin) {
            let _ = self.local.pipeline.remove(&bin);
            return Err(e);
        }
        let pad = tee
            .request_pad_simple("src_%u")
            .context("no output on our media")?;
        if self.webrtc.current_state() == gst::State::Null {
            self.pending
                .lock()
                .expect("lock")
                .push((bin.clone(), pad.clone()));
        } else {
            bin.sync_state_with_parent()?;
            pad.link(&bin.static_pad("sink").context("the branch has no input")?)?;
        }
        Ok((bin, pad))
    }

    /// Our outgoing streams. `offer` is the remote offer, to reuse its
    /// payload types when answering.
    fn add_senders(&self, offer: Option<&gst_sdp::SDPMessage>) -> anyhow::Result<()> {
        let mut sending = self.sending.lock().expect("lock");
        if *sending {
            return Ok(());
        }
        *sending = true;
        let audio_pt = pt_for(offer, "audio", "OPUS", 111);
        let tee = self.local.audio_out()?;
        // Dropped rather than held while webrtcbin waits to connect, so
        // other calls from the same tee aren't held up.
        let (audio, pad) = self.branch(
            &tee,
            &format!(
                "queue leaky=downstream max-size-buffers=10 ! rtpopuspay pt={audio_pt} ! \
                 capsfilter caps=application/x-rtp,media=audio,encoding-name=OPUS,payload={audio_pt}"
            ),
            |audio| Ok(audio.link(&self.webrtc)?),
        )?;
        *self.audio_branch.lock().expect("lock") = Some((audio, pad));
        let wants_video = match offer {
            Some(o) => o.medias().any(|m| m.media() == Some("video")),
            // Video once it's started (another call in a group call added
            // it), though it wasn't to begin with.
            None => self.local.media.video || self.local.has_video(),
        };
        if wants_video {
            self.add_video_sender(pt_for(offer, "video", "VP8", 96), None)?;
        }
        Ok(())
    }

    /// Our video, to this call. `mline`: the media line of their offer it
    /// answers, whose transceiver it then sends on (one they added to the
    /// call); else a new one.
    fn add_video_sender(&self, pt: u32, mline: Option<u32>) -> anyhow::Result<()> {
        if self.sends_video() {
            return Ok(());
        }
        let tee = self.local.video_out()?;
        let (video, pad) = self.branch(
            &tee,
            &format!(
                "queue leaky=downstream max-size-buffers=10 ! rtpvp8pay pt={pt} ! \
                 capsfilter caps=application/x-rtp,media=video,encoding-name=VP8,payload={pt}"
            ),
            |video| {
                let out = video.static_pad("src").context("video has no output")?;
                match mline {
                    Some(mline) => {
                        let sink = self
                            .webrtc
                            .request_pad_simple(&format!("sink_{mline}"))
                            .context("no input for their video")?;
                        out.link(&sink)?;
                        if let Some(t) = self
                            .webrtc
                            .emit_by_name::<Option<gst_webrtc::WebRTCRTPTransceiver>>(
                                "get-transceiver",
                                &[&(mline as i32)],
                            )
                        {
                            t.set_property(
                                "direction",
                                gst_webrtc::WebRTCRTPTransceiverDirection::Sendrecv,
                            );
                        }
                    }
                    None => video.link(&self.webrtc)?,
                }
                Ok(())
            },
        )?;
        *self.video_branch.lock().expect("lock") = Some((video, pad));
        // A new receiver needs a whole picture to start from.
        if let Some(encoder_side) = tee.static_pad("sink") {
            let _ = encoder_side.push_event(
                gst_video::UpstreamForceKeyUnitEvent::builder()
                    .all_headers(true)
                    .build(),
            );
        }
        Ok(())
    }

    /// What turns our picture; see [`Local::rotator`].
    pub fn rotator(&self) -> Option<gst::Element> {
        self.local.rotator()
    }

    /// Whether we send video (perhaps black, while the camera's off).
    pub fn sends_video(&self) -> bool {
        self.video_branch.lock().is_ok_and(|v| v.is_some())
    }

    /// Adds our video to a call that had none: a new offer follows (as a
    /// LocalDescription), for the other side to accept, then
    /// [`Event::LocalVideo`] (to the local media's handler) if our video
    /// hadn't started.
    pub fn add_video(self: &Arc<Self>) -> anyhow::Result<()> {
        if self.sends_video() {
            return Ok(());
        }
        self.wants_offer.store(true, Ordering::SeqCst);
        self.add_video_sender(96, None)?;
        // Should webrtcbin not ask for negotiation by itself.
        let weak = Arc::downgrade(self);
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(1500));
            if let Some(call) = weak.upgrade()
                && call.wants_offer.swap(false, Ordering::SeqCst)
            {
                call.create("create-offer");
            }
        });
        Ok(())
    }

    /// Changes the camera; see [`Local::switch_camera`].
    pub fn switch_camera(
        &self,
        description: &str,
        wait: std::time::Duration,
        release: bool,
    ) -> anyhow::Result<()> {
        self.local.switch_camera(description, wait, release)
    }

    /// Plays what the other side sends: webrtcbin's RTP goes through a
    /// decodebin, whose decoded output goes to the sink.
    fn receive(&self, pad: &gst::Pad) -> anyhow::Result<()> {
        let caps = pad.current_caps().context("caps on the new pad")?;
        let video = caps
            .structure(0)
            .and_then(|s| s.get::<String>("media").ok())
            .is_some_and(|m| m == "video");
        let mid = pad
            .find_property("transceiver")
            .and_then(|_| pad.property::<Option<gst_webrtc::WebRTCRTPTransceiver>>("transceiver"))
            .and_then(|t| t.property::<Option<String>>("mid"));
        let decode = gst::ElementFactory::make("decodebin").build()?;
        self.local.pipeline.add(&decode)?;
        self.received.lock().expect("lock").push(decode.clone());
        decode.sync_state_with_parent()?;
        pad.link(&decode.static_pad("sink").context("decodebin's sink")?)?;

        let pipeline = self.local.pipeline.clone();
        let events = self.events.clone();
        // Without the sink that shows it, their video isn't seen, but the
        // call goes on.
        let video_sink = match self.local.media.video_sink.split_whitespace().next() {
            Some(e) if gst::ElementFactory::find(e).is_some() => {
                self.local.media.video_sink.as_str()
            }
            _ => "fakesink sync=false",
        };
        // How loud they are, measured on the way.
        static HEARD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let heard = format!("heard{}", HEARD.fetch_add(1, Ordering::SeqCst));
        let sink_description = if video {
            format!("videoconvert ! {video_sink} name=video")
        } else {
            self.local
                .listeners
                .lock()
                .expect("lock")
                .insert(heard.clone(), self.events.clone());
            self.listening.lock().expect("lock").push(heard.clone());
            format!(
                "audioconvert ! level name={heard} interval=100000000 post-messages=true \
                 ! audioconvert ! audioresample ! {}",
                self.local.media.audio_sink
            )
        };
        decode.connect_pad_added(move |_, decoded| {
            let result = (|| -> anyhow::Result<()> {
                let out = gst::parse::bin_from_description(&sink_description, true)?;
                pipeline.add(&out)?;
                out.sync_state_with_parent()?;
                decoded.link(&out.static_pad("sink").context("the output's sink")?)?;
                if video {
                    if let Some(sink) = out.by_name("video") {
                        events(Event::RemoteVideo {
                            sink,
                            mid: mid.clone(),
                        });
                    }
                } else {
                    let events = events.clone();
                    let told = std::sync::atomic::AtomicBool::new(false);
                    decoded.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                        if !told.swap(true, std::sync::atomic::Ordering::SeqCst) {
                            events(Event::AudioFlowing);
                        }
                        gst::PadProbeReturn::Ok
                    });
                }
                Ok(())
            })();
            if let Err(e) = result {
                events(Event::Error(format!("{e:#}")));
            }
        });
        Ok(())
    }

    /// Creates an offer or answer and tells the caller (as a LocalDescription).
    fn create(self: &Arc<Self>, what: &str) {
        let weak = Arc::downgrade(self);
        let kind = if what == "create-offer" {
            "offer"
        } else {
            "answer"
        };
        let promise = gst::Promise::with_change_func(move |reply| {
            let Some(call) = weak.upgrade() else { return };
            let description = reply
                .ok()
                .flatten()
                .and_then(|s| s.get::<gst_webrtc::WebRTCSessionDescription>(kind).ok());
            let Some(description) = description else {
                (call.events)(Event::Error(format!("no {kind} was created")));
                return;
            };
            call.webrtc.emit_by_name::<()>(
                "set-local-description",
                &[&description, &None::<gst::Promise>],
            );
            if kind == "answer" {
                call.negotiated.store(true, Ordering::SeqCst);
            }
            let sdp = description.sdp().as_text().unwrap_or_default();
            (call.events)(Event::LocalDescription {
                kind: kind.into(),
                sdp,
            });
        });
        self.webrtc
            .emit_by_name::<()>(what, &[&None::<gst::Structure>, &promise]);
    }

    /// The other side's offer (we then answer) or answer.
    pub fn set_remote_description(self: &Arc<Self>, kind: &str, sdp: &str) -> anyhow::Result<()> {
        let message = gst_sdp::SDPMessage::parse_buffer(sdp.as_bytes())
            .map_err(|_| anyhow!("the remote description isn't valid SDP"))?;
        let sdp_type = if kind == "offer" {
            gst_webrtc::WebRTCSDPType::Offer
        } else {
            gst_webrtc::WebRTCSDPType::Answer
        };
        let negotiated = self.negotiated.load(Ordering::SeqCst);
        if self.role == Role::Answerer && kind == "offer" && !negotiated {
            self.add_senders(Some(&message))?;
        }
        // They add video and would see ours: we send it too (black while
        // the camera's off), so it can come on without another offer. On
        // the transceiver their offer makes, once it's made.
        let send_video = (kind == "offer" && negotiated && !self.sends_video())
            .then(|| wants_us_to_send(&message, "video"))
            .flatten()
            .map(|mline| (pt_for(Some(&message), "video", "VP8", 96), mline));
        let description = gst_webrtc::WebRTCSessionDescription::new(sdp_type, message);
        let weak = Arc::downgrade(self);
        let answer = kind == "offer";
        let promise = gst::Promise::with_change_func(move |_| {
            let Some(call) = weak.upgrade() else { return };
            if let Some((pt, mline)) = send_video
                && let Err(e) = call.add_video_sender(pt, Some(mline))
            {
                (call.events)(Event::Error(format!("{e:#}")));
            }
            if answer {
                call.create("create-answer");
            } else {
                call.negotiated.store(true, Ordering::SeqCst);
            }
        });
        self.webrtc
            .emit_by_name::<()>("set-remote-description", &[&description, &promise]);
        Ok(())
    }

    /// One of the other side's ICE candidates.
    pub fn add_remote_candidate(&self, mline: u32, candidate: &str) {
        let line = if candidate.starts_with("candidate:") || candidate.starts_with("a=") {
            candidate.trim_start_matches("a=").to_owned()
        } else {
            format!("candidate:{candidate}")
        };
        self.webrtc
            .emit_by_name::<()>("add-ice-candidate", &[&mline, &line]);
    }

    /// Mutes or unmutes our microphone; see [`Local::set_muted`].
    pub fn set_muted(&self, muted: bool) {
        self.local.set_muted(muted);
    }

    /// Ends the call: its media stops if it was its own, else what it
    /// added goes (the others' calls go on).
    pub fn hangup(&self) {
        {
            let mut listeners = self.local.listeners.lock().expect("lock");
            for name in self.listening.lock().expect("lock").drain(..) {
                listeners.remove(&name);
            }
        }
        if self.alone {
            self.local.stop();
            return;
        }
        let pipeline = &self.local.pipeline;
        for branch in [&self.audio_branch, &self.video_branch] {
            if let Some((bin, pad)) = branch.lock().expect("lock").take() {
                if let Some(tee) = pad.parent_element() {
                    if let Some(peer) = pad.peer() {
                        let _ = pad.unlink(&peer);
                    }
                    tee.release_request_pad(&pad);
                }
                let _ = bin.set_state(gst::State::Null);
                let _ = pipeline.remove(&bin);
            }
        }
        let _ = self.webrtc.set_state(gst::State::Null);
        let _ = pipeline.remove(&self.webrtc);
        for e in self.received.lock().expect("lock").drain(..) {
            let _ = e.set_state(gst::State::Null);
            let _ = pipeline.remove(&e);
        }
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        self.hangup();
    }
}

impl Drop for Local {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}
