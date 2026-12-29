//! Group chats between daemons on the local test server: joining,
//! talking, history from the room's archive, bookmarks across devices,
//! reactions and corrections in a room, and leaving.
//!
//!   tests/server/run.sh cargo test -p piopio-daemon --test rooms

mod common;

use std::collections::HashMap;

use common::{TestDaemon, test_server, text, wait_for, wait_until_connected};
use zbus::proxy::CacheProperties;

async fn room(
    d: &TestDaemon,
    path: zbus::zvariant::OwnedObjectPath,
) -> piopio_dbus::RoomProxy<'static> {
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

#[tokio::test]
async fn group_chat() {
    if test_server().is_none() {
        eprintln!("PIOPIO_TEST_SERVER not set; skipping");
        return;
    }
    let jid = "lunch@conference.localhost";
    let erin = TestDaemon::start().await.unwrap();
    let frank = TestDaemon::start().await.unwrap();
    let (_, erin_account) = erin.add_local("erin").await;
    let (frank_path, frank_account) = frank.add_local("frank").await;

    let erin_room_path = erin_account
        .join_room(jid, "Erin", HashMap::new())
        .await
        .unwrap();
    let erin_room = room(&erin, erin_room_path.clone()).await;
    wait_joined(&erin_room).await;
    let erin_chat = erin.conversation(erin_room_path).await;
    assert_eq!(erin_chat.kind().await.unwrap(), "room");
    assert_eq!(erin_chat.title().await.unwrap(), "lunch");
    assert_eq!(erin_chat.encryption().await.unwrap(), "none");
    erin_chat
        .send("Before Frank arrives", HashMap::new())
        .await
        .unwrap();
    wait_for(20, "the room to reflect Erin's message", || async {
        let m = erin_chat.get_messages("", 10).await.unwrap();
        m.iter()
            .any(|m| text(m, "state") == "received" && !text(m, "server-id").is_empty())
            .then_some(())
    })
    .await;

    // Frank joins with the account's name and gets the history.
    let frank_room_path = frank_account
        .join_room(jid, "", HashMap::new())
        .await
        .unwrap();
    let frank_room = room(&frank, frank_room_path.clone()).await;
    wait_joined(&frank_room).await;
    assert_eq!(frank_room.nick().await.unwrap(), "frank");
    let frank_chat = frank.conversation(frank_room_path.clone()).await;
    let early = wait_for(20, "the room's history", || async {
        frank_chat
            .get_messages("", 10)
            .await
            .unwrap()
            .into_iter()
            .next()
    })
    .await;
    assert_eq!(text(&early, "body"), "Before Frank arrives");
    assert_eq!(text(&early, "sender"), format!("{jid}/Erin"));
    assert_eq!(
        frank_chat.unread().await.unwrap(),
        0,
        "history is not unread"
    );

    // Both see each other.
    wait_for(20, "Erin to see Frank", || async {
        let o = erin_room.get_occupants().await.unwrap();
        o.iter().any(|o| text(o, "nick") == "frank").then_some(())
    })
    .await;

    // Frank has read up to Erin's message, and Erin sees it (XEP-0333).
    frank_chat.mark_read().await.unwrap();
    let read = wait_for(20, "Frank's read marker", || async {
        erin_room
            .readers()
            .await
            .unwrap()
            .into_iter()
            .find(|(_, name, _, _)| name == "frank")
    })
    .await;
    assert_eq!(read.0, "frank@localhost");
    let erins = erin_chat.get_messages("", 10).await.unwrap();
    let before = erins
        .iter()
        .find(|m| text(m, "body") == "Before Frank arrives")
        .unwrap();
    assert_eq!(read.2, text(before, "id"));

    // A message saying whom it mentions (XEP-0372), and one only naming.
    erin_chat
        .send(
            "frank, lunch?",
            HashMap::from([("mentions", zbus::zvariant::Value::from(vec!["frank"]))]),
        )
        .await
        .unwrap();
    erin_chat.send("Ask frank", HashMap::new()).await.unwrap();
    let said = wait_for(20, "Frank to get both", || async {
        let m = frank_chat.get_messages("", 20).await.unwrap();
        let said = m
            .iter()
            .find(|m| text(m, "body") == "frank, lunch?")
            .cloned()?;
        let named = m.iter().find(|m| text(m, "body") == "Ask frank").cloned()?;
        Some((said, named))
    })
    .await;
    assert_eq!(text(&said.0, "mentioned"), "us");
    assert_eq!(text(&said.1, "mentioned"), "");

    // Live messages, a reaction and a correction.
    frank_chat.send("Hi Erin!", HashMap::new()).await.unwrap();
    let got = wait_for(20, "Erin to get Frank's message", || async {
        let m = erin_chat.get_messages("", 10).await.unwrap();
        m.into_iter().find(|m| text(m, "body") == "Hi Erin!")
    })
    .await;
    assert_eq!(erin_chat.unread().await.unwrap(), 1);
    erin_chat.react(&text(&got, "id"), &["👋"]).await.unwrap();
    wait_for(20, "Frank to see the reaction", || async {
        let m = frank_chat.get_messages("", 10).await.unwrap();
        let mine = m.into_iter().find(|m| text(m, "body") == "Hi Erin!")?;
        let r = mine
            .get("reactions")
            .and_then(|v| HashMap::<String, Vec<String>>::try_from(v.try_clone().ok()?).ok())?;
        (r.get(&format!("{jid}/Erin")) == Some(&vec!["👋".to_owned()])).then_some(())
    })
    .await;
    let mine = frank_chat
        .get_messages("", 10)
        .await
        .unwrap()
        .into_iter()
        .find(|m| text(m, "body") == "Hi Erin!")
        .unwrap();
    frank_chat
        .correct(&text(&mine, "id"), "Hi Erin! 👋")
        .await
        .unwrap();
    wait_for(20, "Erin to see the correction", || async {
        let m = erin_chat.get_messages("", 10).await.unwrap();
        m.iter()
            .any(|m| text(m, "body") == "Hi Erin! 👋")
            .then_some(())
    })
    .await;

    // Frank's second device joins by itself, from his bookmarks.
    let tablet = TestDaemon::start().await.unwrap();
    let (tablet_path, _) = tablet.add_local("frank").await;
    let tablet_room = wait_for(20, "the bookmarked room on the tablet", || async {
        tablet
            .conversation_with(&tablet_path, "lunch@conference.localhost")
            .await
    })
    .await;
    let tablet_room = room(&tablet, tablet_room).await;
    wait_joined(&tablet_room).await;

    // Frank leaves on his first device: the room stays, with its history.
    frank_room.leave().await.unwrap();
    wait_for(20, "Frank to be out", || async {
        (frank_room.state().await.unwrap() == "left").then_some(())
    })
    .await;
    assert!(
        frank_chat
            .send("Am I still here?", HashMap::new())
            .await
            .is_err()
    );
    assert!(!frank_chat.get_messages("", 10).await.unwrap().is_empty());
    // His tablet follows: leaving on one device leaves on all.
    wait_for(20, "the tablet to leave too", || async {
        (tablet_room.state().await.unwrap() == "left").then_some(())
    })
    .await;
    // And rejoining on the tablet brings the first device back.
    tablet_room.join("", "").await.unwrap();
    wait_joined(&tablet_room).await;
    wait_joined(&frank_room).await;
    let _ = frank_path;
}

/// A private room (members only, real JIDs visible) is OMEMO encrypted;
/// an invitation makes someone a member and reaches them as a signal. With
/// every member reading OMEMO 2, the room uses it.
#[tokio::test]
async fn private_room_is_encrypted() {
    // Accounts no other test uses: devices other tests leave on the server
    // (an original-OMEMO-only one keeps a room off OMEMO 2) get in the way.
    private_room("secret@conference.localhost", "kai", "lou", false).await;
}

/// One member whose client only speaks the original OMEMO keeps the whole
/// room on it: the two are never mixed.
#[tokio::test]
async fn private_room_with_a_legacy_member() {
    private_room("oldsecret@conference.localhost", "oli", "pia", true).await;
}

async fn private_room(jid: &str, first: &str, second: &str, legacy_second: bool) {
    if test_server().is_none() {
        eprintln!("PIOPIO_TEST_SERVER not set; skipping");
        return;
    }
    use futures_util::StreamExt;
    let expected = if legacy_second { "omemo" } else { "omemo2" };
    let carol = TestDaemon::start().await.unwrap();
    let dave = if legacy_second {
        TestDaemon::start_legacy_only().await.unwrap()
    } else {
        TestDaemon::start().await.unwrap()
    };
    let (carol_path, carol_account) = carol.add_local(first).await;
    let (dave_path, dave_account) = dave.add_local(second).await;
    carol.wait_published(&carol_path).await;
    dave.wait_published(&dave_path).await;

    let options = HashMap::from([("private", zbus::zvariant::Value::from(true))]);
    let carol_room_path = carol_account
        .join_room(jid, "Carol", options)
        .await
        .unwrap();
    let carol_room = room(&carol, carol_room_path.clone()).await;
    wait_joined(&carol_room).await;
    wait_for(20, "the room to be private", || async {
        carol_room.private().await.unwrap().then_some(())
    })
    .await;

    let mut invitations = dave_account.receive_room_invitation().await.unwrap();
    carol_room
        .invite(&format!("{second}@localhost"), "Plans")
        .await
        .unwrap();
    let invitation = tokio::time::timeout(std::time::Duration::from_secs(20), invitations.next())
        .await
        .unwrap()
        .unwrap();
    let args = invitation.args().unwrap();
    assert_eq!(*args.room(), jid);
    assert_eq!(*args.from(), format!("{first}@localhost"));
    assert_eq!(*args.reason(), "Plans");

    let dave_room_path = dave_account
        .join_room(jid, "Dave", HashMap::new())
        .await
        .unwrap();
    let dave_room = room(&dave, dave_room_path.clone()).await;
    wait_joined(&dave_room).await;
    let dave_chat = dave.conversation(dave_room_path).await;
    wait_for(20, "Dave's side to be encrypted", || async {
        (dave_chat.encryption().await.unwrap() == expected).then_some(())
    })
    .await;
    let carol_chat = carol.conversation(carol_room_path).await;
    // Carol learns Dave is a member when inviting him.
    wait_for(20, "Carol's side to be encrypted", || async {
        (carol_chat.encryption().await.unwrap() == expected).then_some(())
    })
    .await;

    carol_chat
        .send("Only members read this", HashMap::new())
        .await
        .unwrap();
    let got = wait_for(20, "Dave to read Carol's message", || async {
        let m = dave_chat.get_messages("", 20).await.unwrap();
        m.into_iter()
            .find(|m| text(m, "body") == "Only members read this")
    })
    .await;
    assert_eq!(text(&got, "encryption"), expected);
    dave_chat.send("Agreed", HashMap::new()).await.unwrap();
    let back = wait_for(20, "Carol to read Dave's answer", || async {
        let m = carol_chat.get_messages("", 20).await.unwrap();
        m.into_iter().find(|m| text(m, "body") == "Agreed")
    })
    .await;
    assert_eq!(text(&back, "encryption"), expected);
    let mine = carol_chat.get_messages("", 20).await.unwrap();
    let mine = mine
        .iter()
        .find(|m| text(m, "body") == "Only members read this")
        .unwrap();
    assert_eq!(text(mine, "encryption"), expected);
    // Our own message, reflected by the room, shows as delivered.
    wait_for(20, "Carol's message to be reflected", || async {
        let m = carol_chat.get_messages("", 20).await.unwrap();
        m.iter()
            .any(|m| text(m, "body") == "Only members read this" && text(m, "state") == "received")
            .then_some(())
    })
    .await;
}

/// A room's title: our bookmark's name, else the room's own, else its
/// address's local part. Owners rename the room for everyone; others name
/// it for themselves.
#[tokio::test]
async fn room_names() {
    if test_server().is_none() {
        eprintln!("PIOPIO_TEST_SERVER not set; skipping");
        return;
    }
    let jid = "names@conference.localhost";
    let kai = TestDaemon::start().await.unwrap();
    let lou = TestDaemon::start().await.unwrap();
    let (_, kai_account) = kai.add_local("kai").await;
    let (_, lou_account) = lou.add_local("lou").await;

    let kai_path = kai_account
        .join_room(jid, "Kai", HashMap::new())
        .await
        .unwrap();
    let kai_room = room(&kai, kai_path.clone()).await;
    wait_joined(&kai_room).await;
    let kai_chat = kai.conversation(kai_path).await;
    assert_eq!(kai_chat.title().await.unwrap(), "names");
    wait_for(20, "Kai to own the room", || async {
        kai_room.owner().await.unwrap().then_some(())
    })
    .await;

    let lou_path = lou_account
        .join_room(jid, "Lou", HashMap::new())
        .await
        .unwrap();
    let lou_room = room(&lou, lou_path.clone()).await;
    wait_joined(&lou_room).await;
    let lou_chat = lou.conversation(lou_path).await;
    assert_eq!(lou_chat.title().await.unwrap(), "names");
    assert!(!lou_room.owner().await.unwrap());

    let title_is = |chat: &piopio_dbus::ConversationProxy<'static>, want: &'static str| {
        let chat = chat.clone();
        async move {
            wait_for(20, want, || async {
                (chat.title().await.unwrap() == want).then_some(())
            })
            .await
        }
    };

    // The owner renames the room for everyone.
    kai_room.rename("Book Club").await.unwrap();
    title_is(&kai_chat, "Book Club").await;
    title_is(&lou_chat, "Book Club").await;

    // Anyone else names it for themselves only.
    lou_room.rename("Kai's books").await.unwrap();
    title_is(&lou_chat, "Kai's books").await;
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert_eq!(kai_chat.title().await.unwrap(), "Book Club");

    // Without a name of their own, the room's own name is back.
    lou_room.rename("").await.unwrap();
    title_is(&lou_chat, "Book Club").await;
}

/// The room's records, and what owners and admins do with them: members,
/// kicking, removing, banning and changing someone's standing.
#[tokio::test]
async fn members_and_moderation() {
    if test_server().is_none() {
        eprintln!("PIOPIO_TEST_SERVER not set; skipping");
        return;
    }
    let jid = "club@conference.localhost";
    let oli = TestDaemon::start().await.unwrap();
    let pia = TestDaemon::start().await.unwrap();
    let (_, oli_account) = oli.add_local("oli").await;
    let (_, pia_account) = pia.add_local("pia").await;

    let options = HashMap::from([("private", zbus::zvariant::Value::from(true))]);
    let oli_path = oli_account.join_room(jid, "Oli", options).await.unwrap();
    let oli_room = room(&oli, oli_path).await;
    wait_joined(&oli_room).await;
    wait_for(20, "the room to be private", || async {
        oli_room.private().await.unwrap().then_some(())
    })
    .await;
    assert_eq!(oli_room.affiliation().await.unwrap(), "owner");
    assert_eq!(oli_room.role().await.unwrap(), "moderator");

    let affiliation_of = |list: &[piopio_dbus::Dict], who: &str| {
        list.iter()
            .find(|m| text(m, "jid") == who)
            .map(|m| text(m, "affiliation"))
    };
    oli_room.invite("pia@localhost", "").await.unwrap();
    let members = oli_room.get_members().await.unwrap();
    assert_eq!(
        affiliation_of(&members, "oli@localhost").as_deref(),
        Some("owner")
    );
    assert_eq!(
        affiliation_of(&members, "pia@localhost").as_deref(),
        Some("member")
    );

    // A member may or may not see the list (Prosody shows it); either way
    // they don't get to change it.
    let pia_path = pia_account
        .join_room(jid, "Pia", HashMap::new())
        .await
        .unwrap();
    let pia_conversation = pia.conversation(pia_path.clone()).await;
    let pia_room = room(&pia, pia_path).await;
    wait_joined(&pia_room).await;
    assert_eq!(pia_room.affiliation().await.unwrap(), "member");

    // Typing shows to the others, and stops.
    pia_conversation.set_chat_state("composing").await.unwrap();
    wait_for(20, "Pia typing", || async {
        (oli_room.typing().await.unwrap() == ["Pia"]).then_some(())
    })
    .await;
    pia_conversation.set_chat_state("active").await.unwrap();
    wait_for(20, "Pia not typing", || async {
        oli_room.typing().await.unwrap().is_empty().then_some(())
    })
    .await;
    assert!(
        pia_room
            .set_affiliation("oli@localhost", "outcast")
            .await
            .is_err()
    );

    // Kicked: out for now, still a member.
    oli_room.kick("Pia").await.unwrap();
    wait_for(20, "Pia to be out", || async {
        (pia_room.state().await.unwrap() == "error").then_some(())
    })
    .await;
    assert_eq!(pia_room.removed().await.unwrap(), "kicked");
    let members = oli_room.get_members().await.unwrap();
    assert_eq!(
        affiliation_of(&members, "pia@localhost").as_deref(),
        Some("member")
    );
    pia_room.join("", "").await.unwrap();
    wait_joined(&pia_room).await;
    assert_eq!(pia_room.removed().await.unwrap(), "");

    // Admin, and back.
    oli_room
        .set_affiliation("pia@localhost", "admin")
        .await
        .unwrap();
    wait_for(20, "Pia to be an admin", || async {
        (pia_room.affiliation().await.unwrap() == "admin").then_some(())
    })
    .await;
    oli_room
        .set_affiliation("pia@localhost", "member")
        .await
        .unwrap();

    // Banned: out, and listed as banned until unbanned.
    oli_room
        .set_affiliation("pia@localhost", "outcast")
        .await
        .unwrap();
    wait_for(20, "Pia to be banned", || async {
        (pia_room.state().await.unwrap() == "error").then_some(())
    })
    .await;
    assert_eq!(pia_room.removed().await.unwrap(), "banned");
    let members = oli_room.get_members().await.unwrap();
    assert_eq!(
        affiliation_of(&members, "pia@localhost").as_deref(),
        Some("outcast")
    );
    oli_room
        .set_affiliation("pia@localhost", "none")
        .await
        .unwrap();
    let members = oli_room.get_members().await.unwrap();
    assert_eq!(affiliation_of(&members, "pia@localhost"), None);

    // The last owner stays.
    assert!(
        oli_room
            .set_affiliation("oli@localhost", "member")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn removal_is_remembered() {
    if test_server().is_none() {
        eprintln!("PIOPIO_TEST_SERVER not set; skipping");
        return;
    }
    let jid = "porch@conference.localhost";
    let quinn = TestDaemon::start().await.unwrap();
    let rae = TestDaemon::start().await.unwrap();
    let (_, quinn_account) = quinn.add_local("quinn").await;
    let (_, rae_account) = rae.add_local("rae").await;
    let quinn_path = quinn_account
        .join_room(jid, "Quinn", HashMap::new())
        .await
        .unwrap();
    let quinn_room = room(&quinn, quinn_path).await;
    wait_joined(&quinn_room).await;
    let rae_path = rae_account
        .join_room(jid, "Rae", HashMap::new())
        .await
        .unwrap();
    let rae_room = room(&rae, rae_path.clone()).await;
    wait_joined(&rae_room).await;

    quinn_room.kick("Rae").await.unwrap();
    wait_for(20, "Rae to be out", || async {
        (rae_room.state().await.unwrap() == "error").then_some(())
    })
    .await;

    // After a restart, still out, and why.
    let data = rae.data.clone();
    rae.daemon().await.quit().await.unwrap();
    drop(rae_room);
    drop(rae);
    let rae = TestDaemon::start_with(data).await.unwrap();
    let accounts = rae.daemon().await.list_accounts().await.unwrap();
    wait_until_connected(&rae.account(accounts[0].clone()).await).await;
    let rae_room = room(&rae, rae_path).await;
    assert_eq!(rae_room.state().await.unwrap(), "error");
    assert_eq!(rae_room.removed().await.unwrap(), "kicked");

    // Joining again forgets it.
    rae_room.join("", "").await.unwrap();
    wait_joined(&rae_room).await;
    assert_eq!(rae_room.removed().await.unwrap(), "");
}
