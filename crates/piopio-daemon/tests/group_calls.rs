//! A group call (Muji) between three daemons on the local test server,
//! with real media: one starts it in a private group chat, the others
//! answer the invite, and each talks to each. The test plays all three
//! UIs, one media pipeline each, shared by that person's calls.
//!
//!   tests/server/run.sh cargo test -p piopio-daemon --test group_calls

mod common;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{TestDaemon, test_server, wait_for};
use futures_util::StreamExt;
use piopio_call::{Call, Event, Local, Media, Role};
use piopio_dbus::{CallProxy, GroupCallProxy};
use tokio::sync::mpsc;
use zbus::proxy::CacheProperties;
use zbus::zvariant::OwnedObjectPath;

fn media() -> Media {
    Media {
        audio_source: "audiotestsrc is-live=true wave=sine".into(),
        audio_sink: "fakesink sync=false".into(),
        video_source: "videotestsrc is-live=true".into(),
        video_sink: "fakesink sync=false".into(),
        ..Default::default()
    }
}

async fn group_proxy(d: &TestDaemon, path: OwnedObjectPath) -> GroupCallProxy<'static> {
    GroupCallProxy::builder(&d.connection)
        .path(path)
        .unwrap()
        .cache_properties(CacheProperties::No)
        .build()
        .await
        .unwrap()
}

async fn room(d: &TestDaemon, path: OwnedObjectPath) -> piopio_dbus::RoomProxy<'static> {
    piopio_dbus::RoomProxy::builder(&d.connection)
        .path(path)
        .unwrap()
        .cache_properties(CacheProperties::No)
        .build()
        .await
        .unwrap()
}

async fn wait_joined(r: &piopio_dbus::RoomProxy<'_>) {
    let state = wait_for(20, "joining the room", || async {
        let s = r.state().await.unwrap();
        (s == "joined" || s == "error").then_some(s)
    })
    .await;
    assert_eq!(state, "joined", "{}", r.error().await.unwrap());
}

/// Who one person hears, by the address of the person on each call.
type Heard = Arc<Mutex<HashSet<String>>>;

/// Plays one person's UI in a group call: their media, and a call for
/// each person in the group call as the daemon lists them.
fn group_ui(connection: zbus::Connection, group: GroupCallProxy<'static>) -> Heard {
    let heard: Heard = Arc::default();
    let out = heard.clone();
    let local = Local::new(media(), |_| {}).unwrap();
    tokio::spawn(async move {
        let mut running: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
        loop {
            let Ok(state) = group.state().await else {
                break;
            };
            if state == "ended" {
                break;
            }
            for path in group.calls().await.unwrap_or_default() {
                if running.contains_key(path.as_str()) {
                    continue;
                }
                let proxy = CallProxy::builder(&connection)
                    .path(path.clone())
                    .unwrap()
                    .cache_properties(CacheProperties::No)
                    .build()
                    .await
                    .unwrap();
                let task = tokio::spawn(one_call(proxy, local.clone(), heard.clone()));
                running.insert(path.to_string(), task);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        for (_, task) in running {
            task.abort();
        }
        local.stop();
    });
    out
}

/// One of a group call's calls, until it ends.
async fn one_call(proxy: CallProxy<'static>, local: Arc<Local>, heard: Heard) {
    let incoming = proxy.direction().await.unwrap() == "incoming";
    let peer = proxy.peer().await.unwrap();
    assert_ne!(
        proxy.group().await.unwrap().as_str(),
        "/",
        "part of the group call"
    );
    let (tx, mut rx) = mpsc::unbounded_channel::<Event>();
    let role = if incoming {
        Role::Answerer
    } else {
        Role::Offerer
    };
    let call = Call::join(&local, role, None, &[], move |e| {
        let _ = tx.send(e);
    })
    .unwrap();
    let mut descriptions = proxy.receive_remote_description().await.unwrap();
    let mut candidates = proxy.receive_remote_candidate().await.unwrap();
    let mut tick = tokio::time::interval(Duration::from_millis(300));
    if incoming {
        proxy.accept().await.unwrap();
    }
    loop {
        tokio::select! {
            Some(e) = rx.recv() => match e {
                Event::LocalDescription { kind, sdp } => {
                    let _ = proxy.set_local_description(&kind, &sdp).await;
                }
                Event::LocalCandidate { mline, candidate } => {
                    let _ = proxy.add_local_candidate(mline, &candidate).await;
                }
                Event::AudioFlowing => {
                    heard.lock().unwrap().insert(peer.clone());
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
            _ = tick.tick() => {
                if proxy.state().await.unwrap_or_else(|_| "ended".into()) == "ended" {
                    break;
                }
            }
            else => break,
        }
    }
    heard.lock().unwrap().remove(&peer);
    call.hangup();
}

/// The group call that rings for `d`.
async fn invited(d: &TestDaemon) -> GroupCallProxy<'static> {
    let manager = zbus::fdo::ObjectManagerProxy::builder(&d.connection)
        .destination(piopio_dbus::DAEMON_BUS_NAME)
        .unwrap()
        .path(piopio_dbus::ROOT_PATH)
        .unwrap()
        .build()
        .await
        .unwrap();
    let path = wait_for(20, "an invite to the group call", || async {
        let objects = manager.get_managed_objects().await.ok()?;
        objects.into_iter().find_map(|(path, ifaces)| {
            ifaces
                .keys()
                .any(|k| k.as_str() == "net.dunevent.Piopio.GroupCall")
                .then_some(path)
        })
    })
    .await;
    group_proxy(d, path).await
}

fn hears(heard: &Heard, who: &[&str]) -> bool {
    let h = heard.lock().unwrap();
    h.len() == who.len() && who.iter().all(|w| h.contains(*w))
}

#[tokio::test]
async fn three_people_in_a_group_call() {
    if test_server().is_none() || piopio_call::check().is_err() {
        eprintln!("PIOPIO_TEST_SERVER or GStreamer WebRTC missing; skipping");
        return;
    }
    let jid = "huddle@conference.localhost";
    let vic = TestDaemon::start().await.unwrap();
    let wes = TestDaemon::start().await.unwrap();
    let xia = TestDaemon::start().await.unwrap();
    let (_, vic_account) = vic.add_local("vic").await;
    let (_, wes_account) = wes.add_local("wes").await;
    let (_, xia_account) = xia.add_local("xia").await;

    // A private group chat with the three of them.
    let options = HashMap::from([("private", zbus::zvariant::Value::from(true))]);
    let vic_room_path = vic_account.join_room(jid, "Vic", options).await.unwrap();
    let vic_room = room(&vic, vic_room_path).await;
    wait_joined(&vic_room).await;
    wait_for(20, "the room to be private", || async {
        vic_room.private().await.unwrap().then_some(())
    })
    .await;
    for (name, account, d) in [("wes", &wes_account, &wes), ("xia", &xia_account, &xia)] {
        vic_room
            .invite(&format!("{name}@localhost"), "")
            .await
            .unwrap();
        let path = account.join_room(jid, name, HashMap::new()).await.unwrap();
        wait_joined(&room(d, path).await).await;
    }

    // Vic starts a call there; Wes and Xia are invited.
    let vic_path = vic_account.start_group_call(jid, false).await.unwrap();
    let vic_group = group_proxy(&vic, vic_path).await;
    let vic_heard = group_ui(vic.connection.clone(), vic_group.clone());
    let wes_group = invited(&wes).await;
    let xia_group = invited(&xia).await;
    assert_eq!(wes_group.state().await.unwrap(), "ringing");
    assert_eq!(wes_group.title().await.unwrap(), "huddle");
    assert_eq!(wes_group.direction().await.unwrap(), "incoming");
    assert_eq!(vic_group.state().await.unwrap(), "calling");

    // Wes answers: he and Vic talk.
    let wes_heard = group_ui(wes.connection.clone(), wes_group.clone());
    wes_group.accept().await.unwrap();
    wait_for(30, "Vic and Wes to hear each other", || async {
        (hears(&vic_heard, &["wes@localhost"]) && hears(&wes_heard, &["vic@localhost"]))
            .then_some(())
    })
    .await;
    assert_eq!(vic_group.state().await.unwrap(), "active");

    // Xia answers: everyone hears everyone.
    let xia_heard = group_ui(xia.connection.clone(), xia_group.clone());
    xia_group.accept().await.unwrap();
    wait_for(30, "all three to hear each other", || async {
        (hears(&vic_heard, &["wes@localhost", "xia@localhost"])
            && hears(&wes_heard, &["vic@localhost", "xia@localhost"])
            && hears(&xia_heard, &["vic@localhost", "wes@localhost"]))
        .then_some(())
    })
    .await;
    assert_eq!(xia_group.calls().await.unwrap().len(), 2);

    // Wes leaves: Vic and Xia go on.
    wes_group.hangup().await.unwrap();
    wait_for(20, "Wes's calls to end", || async {
        (vic_group.calls().await.unwrap().len() == 1 && xia_group.calls().await.unwrap().len() == 1)
            .then_some(())
    })
    .await;
    wait_for(10, "Vic to hear only Xia", || async {
        hears(&vic_heard, &["xia@localhost"]).then_some(())
    })
    .await;
    assert_eq!(xia_group.state().await.unwrap(), "active");

    // Vic leaves: Xia's alone, and her call ends.
    vic_group.hangup().await.unwrap();
    wait_for(20, "Xia's call to end", || async {
        (xia_group.state().await.unwrap_or_else(|_| "ended".into()) == "ended").then_some(())
    })
    .await;
}

#[tokio::test]
async fn declining_a_group_call() {
    if test_server().is_none() {
        eprintln!("PIOPIO_TEST_SERVER not set; skipping");
        return;
    }
    let jid = "standup@conference.localhost";
    let tom = TestDaemon::start().await.unwrap();
    let una = TestDaemon::start().await.unwrap();
    let (_, tom_account) = tom.add_local("tom").await;
    let (_, una_account) = una.add_local("una").await;
    let tom_room = room(
        &tom,
        tom_account
            .join_room(jid, "Tom", HashMap::new())
            .await
            .unwrap(),
    )
    .await;
    wait_joined(&tom_room).await;
    let una_room = room(
        &una,
        una_account
            .join_room(jid, "Una", HashMap::new())
            .await
            .unwrap(),
    )
    .await;
    wait_joined(&una_room).await;

    let tom_group = group_proxy(&tom, tom_account.start_group_call(jid, true).await.unwrap()).await;
    let una_group = invited(&una).await;
    assert!(una_group.video().await.unwrap());
    una_group.hangup().await.unwrap();
    assert_eq!(una_group.end_reason().await.unwrap(), "declined");
    // Tom's call waits for others; when he gives up, the invite's
    // withdrawn.
    assert_eq!(tom_group.state().await.unwrap(), "calling");
    tom_group.hangup().await.unwrap();
}
