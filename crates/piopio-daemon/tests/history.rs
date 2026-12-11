//! The first sync of a new account.

mod common;

use std::collections::HashMap;

use common::{TestDaemon, test_server, text, wait_for};

/// A new device of an account already in use: more than one page of
/// history from the archive arrives, and none of it counts as unread.
#[tokio::test]
async fn first_sync_goes_back_more_than_a_page() {
    if test_server().is_none() {
        eprintln!("PIOPIO_TEST_SERVER not set; skipping");
        return;
    }
    // Quinn's phone is online, so nothing waits as an offline message.
    let phone = TestDaemon::start().await.unwrap();
    let (phone_path, _) = phone.add_local("quinn").await;
    let pat = TestDaemon::start().await.unwrap();
    let (_, pat_account) = pat.add_local("pat").await;
    let chat = pat
        .conversation(pat_account.start_chat("quinn@localhost").await.unwrap())
        .await;
    for i in 0..150 {
        chat.send(&format!("message {i}"), HashMap::new())
            .await
            .unwrap();
    }
    wait_for(30, "everything sent", || async {
        let m = chat.get_messages("", 200).await.unwrap();
        m.iter()
            .all(|m| text(m, "state") != "pending")
            .then_some(())
    })
    .await;

    let on_phone = wait_for(30, "the phone's conversation", || async {
        phone.conversation_with(&phone_path, "pat@localhost").await
    })
    .await;
    let on_phone = phone.conversation(on_phone).await;
    wait_for(30, "the phone to get everything", || async {
        (on_phone.get_messages("", 200).await.unwrap().len() >= 150).then_some(())
    })
    .await;

    // A new laptop signs in to Quinn's account.
    let quinn = TestDaemon::start().await.unwrap();
    let (quinn_path, _) = quinn.add_local("quinn").await;
    let theirs = wait_for(30, "Quinn's conversation with Pat", || async {
        quinn.conversation_with(&quinn_path, "pat@localhost").await
    })
    .await;
    let theirs = quinn.conversation(theirs).await;
    wait_for(30, "all 150 messages", || async {
        let m = theirs.get_messages("", 200).await.unwrap();
        // Encrypted for the phone only, so the laptop can't read them; it
        // still has every one.
        (m.len() >= 150).then_some(())
    })
    .await;
    assert_eq!(theirs.unread().await.unwrap(), 0, "history isn't unread");
}

/// A contact's conversation that came from the roster (nothing sent or
/// started yet) shows their encryption once it's looked at.
#[tokio::test]
async fn roster_conversation_learns_encryption() {
    if test_server().is_none() {
        eprintln!("PIOPIO_TEST_SERVER not set; skipping");
        return;
    }
    let sam = TestDaemon::start().await.unwrap();
    let (sam_path, _) = sam.add_local("sam").await;
    sam.wait_published(&sam_path).await;

    let phone = TestDaemon::start().await.unwrap();
    let (phone_path, _) = phone.add_local("rae").await;
    phone
        .roster(phone_path)
        .await
        .add_contact("sam@localhost", "Sam", &[])
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

    let laptop = TestDaemon::start().await.unwrap();
    let (laptop_path, _) = laptop.add_local("rae").await;
    let chat = wait_for(30, "the roster's conversation with Sam", || async {
        laptop
            .conversation_with(&laptop_path, "sam@localhost")
            .await
    })
    .await;
    let chat = laptop.conversation(chat).await;
    wait_for(20, "OMEMO 2 without sending anything", || async {
        (chat.encryption().await.unwrap() == "omemo2").then_some(())
    })
    .await;
}

/// Searching a conversation finds messages with every word, in any case,
/// newest first, and skips deleted ones.
#[tokio::test]
async fn search_in_a_conversation() {
    if test_server().is_none() {
        eprintln!("PIOPIO_TEST_SERVER not set; skipping");
        return;
    }
    let d = TestDaemon::start().await.unwrap();
    let (_, account) = d.add_local("bea").await;
    let chat = d
        .conversation(account.start_chat("cal@localhost").await.unwrap())
        .await;
    let mut ids = vec![];
    for body in [
        "Bring BOOTS, it's muddy",
        "coffee at nine",
        "boots and gaiters",
        "the muddy bridge",
        "Muddy boots again",
    ] {
        ids.push(chat.send(body, HashMap::new()).await.unwrap());
    }
    let found = chat.search_messages("muddy boots", 50).await.unwrap();
    let bodies: Vec<String> = found.iter().map(|m| text(m, "body")).collect();
    assert_eq!(bodies, ["Muddy boots again", "Bring BOOTS, it's muddy"]);

    chat.retract(&ids[4]).await.unwrap();
    let found = chat.search_messages("boots", 50).await.unwrap();
    let bodies: Vec<String> = found.iter().map(|m| text(m, "body")).collect();
    assert_eq!(bodies, ["boots and gaiters", "Bring BOOTS, it's muddy"]);

    assert!(chat.search_messages("  ", 50).await.unwrap().is_empty());
    assert_eq!(chat.search_messages("boots", 1).await.unwrap().len(), 1);
}

/// ListConversations gives every conversation's row at once: what the
/// properties say, and the newest message.
#[tokio::test]
async fn conversations_at_once() {
    if test_server().is_none() {
        eprintln!("PIOPIO_TEST_SERVER not set; skipping");
        return;
    }
    let d = TestDaemon::start().await.unwrap();
    let (_, account) = d.add_local("jon").await;
    let quiet = account.start_chat("cal@localhost").await.unwrap();
    let busy = account.start_chat("bea@localhost").await.unwrap();
    let chat = d.conversation(busy.clone()).await;
    chat.send("see you at the trailhead", HashMap::new())
        .await
        .unwrap();
    chat.set_pinned(true).await.unwrap();

    let list = d.daemon().await.list_conversations().await.unwrap();
    let row = |path: &zbus::zvariant::OwnedObjectPath| {
        list.iter()
            .find(|(p, _, _)| p == path)
            .cloned()
            .expect("listed")
    };
    let (_, summary, newest) = row(&busy);
    assert_eq!(text(&summary, "title"), "bea@localhost");
    assert_eq!(text(&summary, "kind"), "chat");
    assert!(bool::try_from(&summary["pinned"]).unwrap());
    assert_eq!(
        i64::try_from(&summary["last-activity"]).unwrap(),
        chat.last_activity().await.unwrap()
    );
    assert_eq!(text(&newest, "body"), "see you at the trailhead");
    let (_, summary, newest) = row(&quiet);
    assert_eq!(u32::try_from(&summary["unread"]).unwrap(), 0);
    assert!(newest.is_empty(), "no messages yet");
}

/// Messages written quickly to someone new arrive in the order they were
/// written, though encrypting the first takes longer (it starts the session).
#[tokio::test]
async fn sent_in_order() {
    if test_server().is_none() {
        eprintln!("PIOPIO_TEST_SERVER not set; skipping");
        return;
    }
    let ray = TestDaemon::start().await.unwrap();
    let sue = TestDaemon::start().await.unwrap();
    let (ray_path, ray_account) = ray.add_local("ray").await;
    let (sue_path, _) = sue.add_local("sue").await;
    ray.wait_published(&ray_path).await;
    sue.wait_published(&sue_path).await;
    let chat = ray
        .conversation(ray_account.start_chat("sue@localhost").await.unwrap())
        .await;
    let written: Vec<String> = (1..=8).map(|i| format!("in order {i}")).collect();
    for body in &written {
        chat.send(body, HashMap::new()).await.unwrap();
    }
    let theirs = wait_for(30, "Sue's conversation", || async {
        sue.conversation_with(&sue_path, "ray@localhost").await
    })
    .await;
    let theirs = sue.conversation(theirs).await;
    let arrived = wait_for(30, "all eight messages", || async {
        let m = theirs.get_messages("", 50).await.unwrap();
        let bodies: Vec<String> = m
            .iter()
            .map(|m| text(m, "body"))
            .filter(|b| b.starts_with("in order "))
            .collect();
        (bodies.len() == written.len()).then_some(bodies)
    })
    .await;
    assert_eq!(arrived, written);
}
