//! Handing over to a newer version: the service starts the newest build
//! (here, outside a Flatpak, the binary named by PIOPIO_REPLACE_COMMAND),
//! which waits for the name, and steps aside once nothing would be cut
//! short.

mod common;

use std::collections::HashMap;
use std::time::Duration;

use common::{TestDaemon, test_server, text, wait_for};
use piopio_dbus::{DAEMON_BUS_NAME, DaemonProxy};
use zbus::proxy::CacheProperties;

async fn owner(d: &TestDaemon) -> Option<String> {
    let dbus = zbus::fdo::DBusProxy::new(&d.connection).await.unwrap();
    let name: zbus::names::BusName<'_> = DAEMON_BUS_NAME.try_into().unwrap();
    dbus.get_name_owner(name).await.ok().map(|o| o.to_string())
}

async fn daemon(d: &TestDaemon) -> DaemonProxy<'static> {
    DaemonProxy::builder(&d.connection)
        .cache_properties(CacheProperties::No)
        .build()
        .await
        .unwrap()
}

/// Stops whichever service holds the name now (the new one isn't the
/// test's child, so nothing else would).
async fn quit_service(d: &TestDaemon) {
    let _ = daemon(d).await.quit().await;
    let _ = wait_for(10, "the service to quit", || async {
        owner(d).await.is_none().then_some(())
    })
    .await;
}

fn replacing_env(extra: &[(&'static str, &'static str)]) -> Vec<(&'static str, &'static str)> {
    let mut env = vec![(
        "PIOPIO_REPLACE_COMMAND",
        env!("CARGO_BIN_EXE_piopio-daemon"),
    )];
    env.extend_from_slice(extra);
    env
}

/// The service reports its build, waits out a call, then hands over: the
/// new one has the name, the data and the account, and the old one is gone.
#[tokio::test]
async fn hands_over_once_the_call_ends() {
    if test_server().is_none() {
        eprintln!("PIOPIO_TEST_SERVER not set; skipping");
        return;
    }
    let data = std::sync::Arc::new(tempfile::tempdir().unwrap());
    let mut kai = TestDaemon::start_with_env(data, &replacing_env(&[]))
        .await
        .unwrap();
    let lou = TestDaemon::start().await.unwrap();
    let (_, kai_account) = kai.add_local("kai").await;
    let (_, _) = lou.add_local("lou").await;

    let version = daemon(&kai).await.version().await.unwrap();
    assert!(version.starts_with(env!("CARGO_PKG_VERSION")), "{version}");
    let before = owner(&kai).await.expect("the old service has the name");

    // A call is under way: no handover.
    let call = kai_account
        .start_call("lou@localhost", false)
        .await
        .unwrap();
    let call = piopio_dbus::CallProxy::builder(&kai.connection)
        .path(call)
        .unwrap()
        .cache_properties(CacheProperties::No)
        .build()
        .await
        .unwrap();
    daemon(&kai).await.replace_when_safe().await.unwrap();
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert_eq!(
        owner(&kai).await.as_deref(),
        Some(before.as_str()),
        "not during a call"
    );

    // The call ends: the newer one takes over.
    call.hangup().await.unwrap();
    let after = wait_for(40, "the new service to take over", || async {
        owner(&kai).await.filter(|o| *o != before)
    })
    .await;
    assert_ne!(after, before);
    let mut exited = false;
    for _ in 0..100 {
        if kai.child.try_wait().ok().flatten().is_some() {
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(exited, "the old service exits");
    // The same data and account, connected again.
    let accounts = wait_for(20, "the new service to answer", || async {
        daemon(&kai).await.list_accounts().await.ok()
    })
    .await;
    assert_eq!(accounts.len(), 1);
    let account = kai.account(accounts[0].clone()).await;
    wait_for(30, "the account to reconnect", || async {
        (account.state().await.ok()? == "connected").then_some(())
    })
    .await;
    quit_service(&kai).await;
}

/// A message sent in the moment of handing over isn't lost or doubled: the
/// old service keeps it, and the new one sends it.
#[tokio::test]
async fn a_message_sent_while_handing_over_arrives_once() {
    if test_server().is_none() {
        eprintln!("PIOPIO_TEST_SERVER not set; skipping");
        return;
    }
    let data = std::sync::Arc::new(tempfile::tempdir().unwrap());
    let kai = TestDaemon::start_with_env(
        data,
        &replacing_env(&[("PIOPIO_TEST_HANDOVER_PAUSE_MS", "5000")]),
    )
    .await
    .unwrap();
    let lou = TestDaemon::start().await.unwrap();
    let (_, kai_account) = kai.add_local("kai").await;
    let (_, lou_account) = lou.add_local("lou").await;
    let chat_path = kai_account.start_chat("lou@localhost").await.unwrap();
    let chat = kai.conversation(chat_path.clone()).await;
    let before = owner(&kai).await.unwrap();

    // Idle for five seconds, then the handover begins and pauses (test
    // hook): send right in that moment.
    daemon(&kai).await.replace_when_safe().await.unwrap();
    tokio::time::sleep(Duration::from_millis(7500)).await;
    assert_eq!(
        owner(&kai).await.as_deref(),
        Some(before.as_str()),
        "still handing over"
    );
    let body = "Sent while Piopio was handing over";
    chat.send(body, HashMap::new()).await.unwrap();

    wait_for(40, "the new service to take over", || async {
        owner(&kai).await.filter(|o| *o != before)
    })
    .await;
    // Lou gets it, once.
    let lou_chat_path = lou_account.start_chat("kai@localhost").await.unwrap();
    let lou_chat = lou.conversation(lou_chat_path).await;
    wait_for(40, "the message to arrive", || async {
        let messages = lou_chat.get_messages("", 50).await.ok()?;
        (messages.iter().filter(|m| text(m, "body") == body).count() >= 1).then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let messages = lou_chat.get_messages("", 50).await.unwrap();
    assert_eq!(
        messages.iter().filter(|m| text(m, "body") == body).count(),
        1
    );
    // And it's no longer pending on Kai's side.
    let chat = kai.conversation(chat_path).await;
    wait_for(20, "the message to be sent", || async {
        let messages = chat.get_messages("", 50).await.ok()?;
        let ours = messages.iter().find(|m| text(m, "body") == body)?;
        (text(ours, "state") != "pending").then_some(())
    })
    .await;
    quit_service(&kai).await;
}

#[derive(Clone, Default)]
struct Portal {
    shown: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

#[zbus::interface(name = "org.freedesktop.portal.Notification")]
impl Portal {
    fn add_notification(
        &self,
        _id: String,
        notification: HashMap<String, zbus::zvariant::OwnedValue>,
    ) {
        let body = notification
            .get("body")
            .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
            .unwrap_or_default();
        self.shown.lock().unwrap().push(body);
    }

    fn remove_notification(&self, _id: String) {}

    #[zbus(property)]
    fn version(&self) -> u32 {
        2
    }
}

impl Portal {
    fn times(&self, text: &str) -> usize {
        self.shown
            .lock()
            .unwrap()
            .iter()
            .filter(|b| b.contains(text))
            .count()
    }
}

/// The new service doesn't notify again for what the old one already did,
/// and notifies for what comes after.
#[tokio::test]
async fn no_repeated_notifications_after_handing_over() {
    if test_server().is_none() {
        eprintln!("PIOPIO_TEST_SERVER not set; skipping");
        return;
    }
    // Accounts only this test uses.
    let data = std::sync::Arc::new(tempfile::tempdir().unwrap());
    let tom = TestDaemon::start_with_env(data, &replacing_env(&[]))
        .await
        .unwrap();
    let una = TestDaemon::start().await.unwrap();
    let portal = Portal::default();
    tom.connection
        .object_server()
        .at("/org/freedesktop/portal/desktop", portal.clone())
        .await
        .unwrap();
    tom.connection
        .request_name("org.freedesktop.portal.Desktop")
        .await
        .unwrap();
    let (_, _) = tom.add_local("tom").await;
    let (_, una_account) = una.add_local("una").await;
    let chat = una
        .conversation(una_account.start_chat("tom@localhost").await.unwrap())
        .await;
    chat.set_encryption_wanted(false).await.unwrap();

    chat.send("Before the update", HashMap::new())
        .await
        .unwrap();
    wait_for(30, "the first notification", || async {
        (portal.times("Before the update") > 0).then_some(())
    })
    .await;
    let before = owner(&tom).await.unwrap();
    daemon(&tom).await.replace_when_safe().await.unwrap();
    wait_for(40, "the new service to take over", || async {
        owner(&tom).await.filter(|o| *o != before)
    })
    .await;
    let accounts = wait_for(20, "the new service to answer", || async {
        daemon(&tom).await.list_accounts().await.ok()
    })
    .await;
    let account = tom.account(accounts[0].clone()).await;
    wait_for(30, "the account to reconnect", || async {
        (account.state().await.ok()? == "connected").then_some(())
    })
    .await;
    // Catching up, and a little more.
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert_eq!(portal.times("Before the update"), 1, "not notified again");

    chat.send("After the update", HashMap::new()).await.unwrap();
    wait_for(30, "a notification from the new service", || async {
        (portal.times("After the update") > 0).then_some(())
    })
    .await;
    quit_service(&tom).await;
}
