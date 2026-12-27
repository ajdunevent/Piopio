//! Two peer connections in one process, wired to each other directly:
//! offer, answer and candidates cross over, ICE connects on the loopback
//! interface, and Opus audio (and VP8 video) arrives on both sides.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use piopio_call::gst::prelude::*;
use piopio_call::{Call, Event, Local, Media, Role, gst};

fn test_media(video: bool) -> Media {
    Media {
        audio_source: "audiotestsrc is-live=true wave=sine".into(),
        audio_sink: "fakesink sync=false".into(),
        video,
        video_source: "videotestsrc is-live=true".into(),
        video_sink: "fakesink sync=false".into(),
    }
}

#[test]
fn two_peers_talk() {
    talk(false);
}

#[test]
fn two_peers_see_each_other() {
    talk(true);
}

#[test]
fn cameras_switch_mid_call() {
    talk_and_switch();
}

fn talk(video: bool) {
    talk_with(video, false);
}

fn talk_and_switch() {
    talk_with(true, true);
}

fn talk_with(video: bool, switch: bool) {
    if piopio_call::check().is_err() {
        eprintln!("GStreamer WebRTC elements missing; skipping");
        return;
    }
    let (a_tx, a_rx) = mpsc::channel::<Event>();
    let (b_tx, b_rx) = mpsc::channel::<Event>();
    let a_tx = std::sync::Mutex::new(a_tx);
    let b_tx = std::sync::Mutex::new(b_tx);
    let alice = Call::new(Role::Offerer, test_media(video), None, &[], move |e| {
        let _ = a_tx.lock().unwrap().send(e);
    })
    .unwrap();
    let bob = Call::new(Role::Answerer, test_media(video), None, &[], move |e| {
        let _ = b_tx.lock().unwrap().send(e);
    })
    .unwrap();

    let bob_frames = Arc::new(AtomicUsize::new(0));
    let deadline = Instant::now() + Duration::from_secs(20);
    let (mut alice_audio, mut bob_audio) = (false, false);
    let (mut alice_connected, mut bob_connected) = (false, false);
    let (mut alice_video, mut bob_video) = (!video, !video);
    while Instant::now() < deadline
        && !(alice_audio
            && bob_audio
            && alice_connected
            && bob_connected
            && alice_video
            && bob_video)
    {
        while let Ok(e) = a_rx.try_recv() {
            match e {
                Event::LocalDescription { kind, sdp } => {
                    assert_eq!(kind, "offer");
                    bob.set_remote_description("offer", &sdp).unwrap();
                }
                Event::LocalCandidate { mline, candidate } => {
                    bob.add_remote_candidate(mline, &candidate)
                }
                Event::Connection(s) if s == "connected" || s == "completed" => {
                    alice_connected = true
                }
                Event::AudioFlowing => alice_audio = true,
                Event::RemoteVideo { .. } => alice_video = true,
                Event::Error(e) => panic!("alice: {e}"),
                _ => {}
            }
        }
        while let Ok(e) = b_rx.try_recv() {
            match e {
                Event::LocalDescription { kind, sdp } => {
                    assert_eq!(kind, "answer");
                    alice.set_remote_description("answer", &sdp).unwrap();
                }
                Event::LocalCandidate { mline, candidate } => {
                    alice.add_remote_candidate(mline, &candidate)
                }
                Event::Connection(s) if s == "connected" || s == "completed" => {
                    bob_connected = true
                }
                Event::AudioFlowing => bob_audio = true,
                Event::RemoteVideo { sink, .. } => {
                    bob_video = true;
                    let frames = bob_frames.clone();
                    if let Some(pad) = sink.static_pad("sink") {
                        pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                            frames.fetch_add(1, Ordering::SeqCst);
                            gst::PadProbeReturn::Ok
                        });
                    }
                }
                Event::Error(e) => panic!("bob: {e}"),
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(alice_connected && bob_connected, "ICE connected");
    assert!(alice_audio && bob_audio, "audio both ways");
    assert!(
        alice_video && bob_video,
        "video both ways: alice {alice_video}, bob {bob_video}"
    );
    if switch {
        let errors = |rx: &mpsc::Receiver<Event>, who: &str| {
            while let Ok(e) = rx.try_recv() {
                if let Event::Error(e) = e {
                    panic!("{who}: {e}");
                }
            }
        };
        let flowing = |what: &str| {
            let before = bob_frames.load(Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(1500));
            assert!(
                bob_frames.load(Ordering::SeqCst) > before + 5,
                "video still arrives {what}"
            );
        };
        flowing("before switching");
        // Another camera, of another size, in place of the first.
        alice
            .switch_camera(
                "videotestsrc is-live=true pattern=ball ! video/x-raw,width=320,height=240",
                Duration::from_secs(5),
                false,
            )
            .expect("switched");
        flowing("after switching");
        // Turned with the phone: the picture's shape changes mid-call.
        alice
            .rotator()
            .expect("a rotator")
            .set_property_from_str("method", "clockwise");
        flowing("after turning");
        // A camera that isn't there: the call keeps the one it has, and
        // its error isn't the call's.
        assert!(
            alice
                .switch_camera(
                    "v4l2src device=/dev/no-such-camera",
                    Duration::from_secs(3),
                    false
                )
                .is_err()
        );
        flowing("after a camera that failed");
        // The phone's way: the old one stops first.
        alice
            .switch_camera(
                "videotestsrc is-live=true pattern=snow",
                Duration::from_secs(5),
                true,
            )
            .expect("switched, letting go first");
        flowing("after switching, letting go first");
        errors(&a_rx, "alice");
        errors(&b_rx, "bob");
    }
    alice.set_muted(true);
    alice.hangup();
    bob.hangup();
}

/// What one side saw.
#[derive(Default)]
struct Seen {
    connected: bool,
    audio: bool,
    remote_video: bool,
    local_video: bool,
    offers: usize,
    /// Frames of their video that arrived.
    frames: Arc<AtomicUsize>,
    /// The loudest they were heard, in decibels.
    loudest: Option<f64>,
}

/// Passes one side's events to the other, whatever the direction of the
/// offer, until `done` or the deadline.
fn pump(
    a: (&Arc<Call>, &mpsc::Receiver<Event>, &mut Seen),
    b: (&Arc<Call>, &mpsc::Receiver<Event>, &mut Seen),
    seconds: u64,
    done: impl Fn(&Seen, &Seen) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let (alice, a_rx, a_seen) = a;
    let (bob, b_rx, b_seen) = b;
    while Instant::now() < deadline && !done(a_seen, b_seen) {
        for (rx, seen, other, who) in [
            (a_rx, &mut *a_seen, bob, "alice"),
            (b_rx, &mut *b_seen, alice, "bob"),
        ] {
            while let Ok(e) = rx.try_recv() {
                match e {
                    Event::LocalDescription { kind, sdp } => {
                        if kind == "offer" {
                            seen.offers += 1;
                        }
                        if std::env::var("SHOW_SDP").is_ok() {
                            eprintln!("--- {who} {kind}\n{sdp}");
                        }
                        other.set_remote_description(&kind, &sdp).unwrap();
                    }
                    Event::LocalCandidate { mline, candidate } => {
                        other.add_remote_candidate(mline, &candidate)
                    }
                    Event::Connection(s) if s == "connected" || s == "completed" => {
                        seen.connected = true
                    }
                    Event::AudioFlowing => seen.audio = true,
                    Event::RemoteVideo { sink, .. } => {
                        seen.remote_video = true;
                        let frames = seen.frames.clone();
                        if let Some(pad) = sink.static_pad("sink") {
                            pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                                frames.fetch_add(1, Ordering::SeqCst);
                                gst::PadProbeReturn::Ok
                            });
                        }
                    }
                    Event::LocalVideo(_) => seen.local_video = true,
                    Event::Loudness(db) => {
                        seen.loudest = Some(seen.loudest.map_or(db, |l: f64| l.max(db)));
                    }
                    Event::Error(e) => panic!("{who}: {e}"),
                    _ => {}
                }
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A voice call that one side adds video to: a second offer and answer,
/// and then video both ways (the other side sends black until its camera
/// comes on).
#[test]
fn video_added_to_a_voice_call() {
    if piopio_call::check().is_err() {
        eprintln!("GStreamer WebRTC elements missing; skipping");
        return;
    }
    for adder in ["offerer", "answerer"] {
        let (a_tx, a_rx) = mpsc::channel::<Event>();
        let (b_tx, b_rx) = mpsc::channel::<Event>();
        let a_tx = std::sync::Mutex::new(a_tx);
        let b_tx = std::sync::Mutex::new(b_tx);
        let alice = Call::new(Role::Offerer, test_media(false), None, &[], move |e| {
            let _ = a_tx.lock().unwrap().send(e);
        })
        .unwrap();
        let bob = Call::new(Role::Answerer, test_media(false), None, &[], move |e| {
            let _ = b_tx.lock().unwrap().send(e);
        })
        .unwrap();
        let (mut a, mut b) = (Seen::default(), Seen::default());
        pump(
            (&alice, &a_rx, &mut a),
            (&bob, &b_rx, &mut b),
            20,
            |a, b| a.connected && b.connected && a.audio && b.audio,
        );
        assert!(a.audio && b.audio, "{adder}: a voice call first");
        assert!(!alice.sends_video() && !bob.sends_video());

        let (adding, other) = if adder == "offerer" {
            (&alice, &bob)
        } else {
            (&bob, &alice)
        };
        adding.add_video().expect("video added");
        pump(
            (&alice, &a_rx, &mut a),
            (&bob, &b_rx, &mut b),
            20,
            |a, b| a.remote_video && b.remote_video,
        );
        assert!(
            a.remote_video && b.remote_video,
            "{adder} adds video: alice sees {}, bob sees {}",
            a.remote_video,
            b.remote_video
        );
        assert!(a.local_video && b.local_video, "both send video");
        assert!(other.sends_video());
        let offers = if adder == "offerer" {
            a.offers
        } else {
            b.offers
        };
        assert_eq!(
            offers,
            if adder == "offerer" { 2 } else { 1 },
            "one more offer"
        );
        alice.hangup();
        bob.hangup();
    }
}

/// A group call as Muji makes it: one call to each other person, all
/// sending the same camera and microphone. One of them hanging up leaves
/// the others' going.
#[test]
fn three_people_share_one_camera() {
    if piopio_call::check().is_err() {
        eprintln!("GStreamer WebRTC elements missing; skipping");
        return;
    }
    let (local_tx, local_rx) = mpsc::channel::<Event>();
    let local_tx = std::sync::Mutex::new(local_tx);
    let ours = Local::new(test_media(true), move |e| {
        let _ = local_tx.lock().unwrap().send(e);
    })
    .unwrap();
    let mut peers = vec![];
    for _ in ["bob", "carol"] {
        let (a_tx, a_rx) = mpsc::channel::<Event>();
        let (b_tx, b_rx) = mpsc::channel::<Event>();
        let a_tx = std::sync::Mutex::new(a_tx);
        let b_tx = std::sync::Mutex::new(b_tx);
        let to_them = Call::join(&ours, Role::Offerer, None, &[], move |e| {
            let _ = a_tx.lock().unwrap().send(e);
        })
        .unwrap();
        let them = Call::new(Role::Answerer, test_media(true), None, &[], move |e| {
            let _ = b_tx.lock().unwrap().send(e);
        })
        .unwrap();
        peers.push((to_them, a_rx, them, b_rx, Seen::default(), Seen::default()));
    }
    for (to_them, a_rx, them, b_rx, a, b) in &mut peers {
        pump((to_them, a_rx, a), (them, b_rx, b), 20, |a, b| {
            a.connected && b.connected && a.remote_video && b.remote_video && a.audio && b.audio
        });
        assert!(a.connected && b.connected, "connected");
        assert!(a.audio && b.audio, "audio both ways");
        assert!(a.remote_video && b.remote_video, "video both ways");
    }
    let previews = local_rx
        .try_iter()
        .filter(|e| matches!(e, Event::LocalVideo(_)))
        .count();
    assert_eq!(previews, 1, "one camera, seen once");

    // Bob hangs up; Carol still sees us.
    let (to_bob, ..) = peers.remove(0);
    to_bob.hangup();
    drop(to_bob);
    let (to_carol, a_rx, carol, b_rx, mut a, mut b) = peers.remove(0);
    let before = b.frames.load(Ordering::SeqCst);
    pump(
        (&to_carol, &a_rx, &mut a),
        (&carol, &b_rx, &mut b),
        2,
        |_, _| false,
    );
    let after = b.frames.load(Ordering::SeqCst);
    assert!(
        after > before + 10,
        "carol still sees us: {before} then {after}"
    );
    to_carol.hangup();
    carol.hangup();
}

/// Another microphone mid-call; one that can't be used leaves the usual
/// one in place. The call goes on either way.
#[test]
fn microphone_changes_mid_call() {
    if piopio_call::check().is_err() {
        eprintln!("GStreamer WebRTC elements missing; skipping");
        return;
    }
    let (a_tx, a_rx) = mpsc::channel::<Event>();
    let (b_tx, b_rx) = mpsc::channel::<Event>();
    let a_tx = std::sync::Mutex::new(a_tx);
    let b_tx = std::sync::Mutex::new(b_tx);
    let alice = Call::new(Role::Offerer, test_media(false), None, &[], move |e| {
        let _ = a_tx.lock().unwrap().send(e);
    })
    .unwrap();
    let bob = Call::new(Role::Answerer, test_media(false), None, &[], move |e| {
        let _ = b_tx.lock().unwrap().send(e);
    })
    .unwrap();
    let (mut a, mut b) = (Seen::default(), Seen::default());
    pump(
        (&alice, &a_rx, &mut a),
        (&bob, &b_rx, &mut b),
        20,
        |a, b| a.connected && b.connected && a.audio && b.audio,
    );
    assert!(b.audio, "bob hears alice");
    alice
        .local()
        .set_microphone(Some("audiotestsrc is-live=true wave=square"))
        .unwrap();
    assert!(
        alice
            .local()
            .set_microphone(Some("filesrc location=/nonexistent ! decodebin"))
            .is_err(),
        "a microphone that can't start"
    );
    alice.local().set_microphone(None).unwrap();
    // No errors meanwhile (pump panics on one), and still connected.
    pump((&alice, &a_rx, &mut a), (&bob, &b_rx, &mut b), 2, |_, _| {
        false
    });
    alice.hangup();
    bob.hangup();
}
