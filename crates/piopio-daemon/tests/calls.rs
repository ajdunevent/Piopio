//! A call between two daemons on the local test server, with real media:
//! the test plays both UIs, running piopio-call (webrtcbin) on each side
//! and passing SDP and candidates through the daemons, which carry them
//! over XMPP as Jingle Message Initiation and a Jingle RTP session.
//!
//!   tests/server/run.sh cargo test -p piopio-daemon --test calls

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{TestDaemon, test_server, wait_for};
use futures_util::StreamExt;
use piopio_call::{Call, Event, Media, Role};
use piopio_dbus::CallProxy;
use tokio::sync::mpsc;
use zbus::proxy::CacheProperties;

fn media() -> Media {
    Media {
        audio_source: "audiotestsrc is-live=true wave=sine".into(),
        audio_sink: "fakesink sync=false".into(),
        video_source: "videotestsrc is-live=true".into(),
        video_sink: "fakesink sync=false".into(),
        ..Default::default()
    }
}

async fn call_proxy(d: &TestDaemon, path: zbus::zvariant::OwnedObjectPath) -> CallProxy<'static> {
    CallProxy::builder(&d.connection)
        .path(path)
        .unwrap()
        .cache_properties(CacheProperties::No)
        .build()
        .await
        .unwrap()
}

/// Plays the UI's part: media events go to the daemon, and the daemon's
/// signals go to the media. Returns when audio flows (true) or it ends.
async fn run_side(proxy: CallProxy<'static>, role: Role) -> bool {
    let (tx, mut rx) = mpsc::unbounded_channel::<Event>();
    let call: Arc<Call> = Call::new(role, media(), None, &[], move |e| {
        let _ = tx.send(e);
    })
    .unwrap();
    let mut descriptions = proxy.receive_remote_description().await.unwrap();
    let mut candidates = proxy.receive_remote_candidate().await.unwrap();
    let mut audio = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => break,
            Some(e) = rx.recv() => match e {
                Event::LocalDescription { kind, sdp } => {
                    proxy.set_local_description(&kind, &sdp).await.unwrap();
                }
                Event::LocalCandidate { mline, candidate } => {
                    let _ = proxy.add_local_candidate(mline, &candidate).await;
                }
                Event::AudioFlowing => {
                    audio = true;
                    break;
                }
                Event::Error(e) => panic!("media: {e}"),
                _ => {}
            },
            Some(d) = descriptions.next() => {
                let a = d.args().unwrap();
                call.set_remote_description(a.kind(), a.description()).unwrap();
            }
            Some(c) = candidates.next() => {
                let a = c.args().unwrap();
                call.add_remote_candidate(*a.mline(), a.candidate());
            }
        }
    }
    // Keep the media alive briefly so the other side's audio flows too.
    tokio::time::sleep(Duration::from_secs(2)).await;
    call.hangup();
    audio
}

#[tokio::test]
async fn audio_call() {
    if test_server().is_none() || piopio_call::check().is_err() {
        eprintln!("PIOPIO_TEST_SERVER or GStreamer WebRTC missing; skipping");
        return;
    }
    let grace = TestDaemon::start().await.unwrap();
    let heidi = TestDaemon::start().await.unwrap();
    let (_, grace_account) = grace.add_local("grace").await;
    let (_, _) = heidi.add_local("heidi").await;

    // Frank's UI waits for a call object to appear.
    let manager = zbus::fdo::ObjectManagerProxy::builder(&heidi.connection)
        .destination(piopio_dbus::DAEMON_BUS_NAME)
        .unwrap()
        .path(piopio_dbus::ROOT_PATH)
        .unwrap()
        .build()
        .await
        .unwrap();
    let mut added = manager.receive_interfaces_added().await.unwrap();

    let grace_call = grace_account
        .start_call("heidi@localhost", false)
        .await
        .unwrap();
    let grace_call = call_proxy(&grace, grace_call).await;
    assert_eq!(grace_call.state().await.unwrap(), "calling");

    let heidi_path = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let s = added.next().await.unwrap();
            let a = s.args().unwrap();
            if a.interfaces_and_properties()
                .keys()
                .any(|k| k.as_str() == "net.dunevent.Piopio.Call")
            {
                return a.object_path().to_owned();
            }
        }
    })
    .await
    .expect("Frank's phone rings");
    let heidi_call = call_proxy(&heidi, heidi_path.into()).await;
    assert_eq!(heidi_call.state().await.unwrap(), "ringing");
    assert_eq!(heidi_call.peer().await.unwrap(), "grace@localhost");
    assert_eq!(heidi_call.direction().await.unwrap(), "incoming");

    let heidi_side = tokio::spawn(run_side(heidi_call.clone(), Role::Answerer));
    heidi_call.accept().await.unwrap();
    let grace_side = tokio::spawn(run_side(grace_call.clone(), Role::Offerer));
    let (grace_audio, heidi_audio) = (grace_side.await.unwrap(), heidi_side.await.unwrap());
    assert!(grace_audio, "Erin hears Frank");
    assert!(heidi_audio, "Frank hears Erin");
    assert_eq!(grace_call.state().await.unwrap(), "active");

    grace_call.hangup().await.unwrap();
    wait_for(20, "Frank's side to end", || async {
        (heidi_call.state().await.unwrap_or_else(|_| "ended".into()) == "ended").then_some(())
    })
    .await;
}

/// What one side's media saw.
#[derive(Default, Debug)]
struct Saw {
    audio: bool,
    video: bool,
}

/// Plays a UI that stays in the call: media events go to the daemon, the
/// daemon's signals to the media, until told to stop. `add_video` adds our
/// video once audio flows.
fn stay(
    proxy: CallProxy<'static>,
    role: Role,
    add_video: Arc<tokio::sync::Notify>,
) -> (
    tokio::sync::watch::Receiver<(bool, bool)>,
    tokio::task::JoinHandle<()>,
    Arc<tokio::sync::Notify>,
) {
    let (seen_tx, seen_rx) = tokio::sync::watch::channel((false, false));
    let stop = Arc::new(tokio::sync::Notify::new());
    let stop2 = stop.clone();
    let task = tokio::spawn(async move {
        let (tx, mut rx) = mpsc::unbounded_channel::<Event>();
        let call: Arc<Call> = Call::new(role, media(), None, &[], move |e| {
            let _ = tx.send(e);
        })
        .unwrap();
        let mut descriptions = proxy.receive_remote_description().await.unwrap();
        let mut candidates = proxy.receive_remote_candidate().await.unwrap();
        let mut saw = Saw::default();
        loop {
            tokio::select! {
                _ = stop2.notified() => break,
                _ = add_video.notified() => call.add_video().unwrap(),
                Some(e) = rx.recv() => match e {
                    Event::LocalDescription { kind, sdp } => {
                        proxy.set_local_description(&kind, &sdp).await.unwrap();
                    }
                    Event::LocalCandidate { mline, candidate } => {
                        let _ = proxy.add_local_candidate(mline, &candidate).await;
                    }
                    Event::AudioFlowing => saw.audio = true,
                    Event::RemoteVideo { .. } => saw.video = true,
                    Event::Error(e) => panic!("media: {e}"),
                    _ => {}
                },
                Some(d) = descriptions.next() => {
                    let a = d.args().unwrap();
                    call.set_remote_description(a.kind(), a.description()).unwrap();
                }
                Some(c) = candidates.next() => {
                    let a = c.args().unwrap();
                    call.add_remote_candidate(*a.mline(), a.candidate());
                }
            }
            let _ = seen_tx.send((saw.audio, saw.video));
        }
        call.hangup();
    });
    (seen_rx, task, stop)
}

/// A voice call that the caller adds video to (content-add and
/// content-accept between the daemons), then the callee's camera goes off
/// and on (session-info mute and unmute).
#[tokio::test]
async fn video_added_and_camera_off() {
    added_video("ivan", "judy", false).await;
}

/// The same, with the callee adding video.
#[tokio::test]
async fn video_added_by_the_callee() {
    added_video("kim", "leo", true).await;
}

async fn added_video(caller: &str, callee: &str, callee_adds: bool) {
    if test_server().is_none() || piopio_call::check().is_err() {
        eprintln!("PIOPIO_TEST_SERVER or GStreamer WebRTC missing; skipping");
        return;
    }
    let ivan = TestDaemon::start().await.unwrap();
    let judy = TestDaemon::start().await.unwrap();
    let (_, ivan_account) = ivan.add_local(caller).await;
    let (_, _) = judy.add_local(callee).await;
    let manager = zbus::fdo::ObjectManagerProxy::builder(&judy.connection)
        .destination(piopio_dbus::DAEMON_BUS_NAME)
        .unwrap()
        .path(piopio_dbus::ROOT_PATH)
        .unwrap()
        .build()
        .await
        .unwrap();
    let mut added = manager.receive_interfaces_added().await.unwrap();
    let ivan_call = ivan_account
        .start_call(&format!("{callee}@localhost"), false)
        .await
        .unwrap();
    let ivan_call = call_proxy(&ivan, ivan_call).await;
    let judy_path = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let s = added.next().await.unwrap();
            let a = s.args().unwrap();
            if a.interfaces_and_properties()
                .keys()
                .any(|k| k.as_str() == "net.dunevent.Piopio.Call")
            {
                return a.object_path().to_owned();
            }
        }
    })
    .await
    .expect("Judy's phone rings");
    let judy_call = call_proxy(&judy, judy_path.into()).await;
    assert!(!judy_call.video().await.unwrap());

    let (ivan_add, judy_add) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let (mut judy_saw, judy_task, judy_stop) =
        stay(judy_call.clone(), Role::Answerer, judy_add.clone());
    judy_call.accept().await.unwrap();
    let (mut ivan_saw, ivan_task, ivan_stop) =
        stay(ivan_call.clone(), Role::Offerer, ivan_add.clone());
    let both = |want: fn(&(bool, bool)) -> bool| {
        let (mut a, mut b) = (ivan_saw.clone(), judy_saw.clone());
        async move {
            tokio::time::timeout(Duration::from_secs(30), async {
                a.wait_for(want).await.unwrap();
                b.wait_for(want).await.unwrap();
            })
            .await
        }
    };
    both(|s| s.0).await.expect("they hear each other");
    assert!(!ivan_saw.borrow().1 && !judy_saw.borrow().1, "no video yet");

    if callee_adds {
        judy_add.notify_one();
    } else {
        ivan_add.notify_one();
    }
    both(|s| s.1)
        .await
        .expect("video both ways once it's added");
    assert!(ivan_call.video().await.unwrap() && judy_call.video().await.unwrap());

    // Judy's camera off, then on: Ivan's daemon hears it.
    judy_call.set_video_muted(true).await.unwrap();
    wait_for(20, "Judy's camera to show as off", || async {
        ivan_call.peer_video_muted().await.unwrap().then_some(())
    })
    .await;
    judy_call.set_video_muted(false).await.unwrap();
    wait_for(20, "Judy's camera to show as on", || async {
        (!ivan_call.peer_video_muted().await.unwrap()).then_some(())
    })
    .await;
    assert!(
        ivan_call.peer_muted_videos().await.unwrap().is_empty(),
        "none of her videos paused"
    );

    // Judy's microphone muted, then not: only that shows.
    judy_call.set_audio_muted(true).await.unwrap();
    wait_for(20, "Judy's microphone to show as muted", || async {
        ivan_call.peer_audio_muted().await.unwrap().then_some(())
    })
    .await;
    assert!(
        !ivan_call.peer_video_muted().await.unwrap(),
        "her camera's still on"
    );
    judy_call.set_audio_muted(false).await.unwrap();
    wait_for(20, "Judy's microphone to show as on", || async {
        (!ivan_call.peer_audio_muted().await.unwrap()).then_some(())
    })
    .await;

    let _ = (&mut ivan_saw, &mut judy_saw);
    ivan_call.hangup().await.unwrap();
    ivan_stop.notify_one();
    judy_stop.notify_one();
    let _ = (ivan_task.await, judy_task.await);
}
