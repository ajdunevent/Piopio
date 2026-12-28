//! A file shared with text beside it, the newer ways (Stateless File
//! Sharing, SIMS), arrives as the file and then the text, each a message,
//! as Piopio sends them.

mod common;

use common::*;
use futures_util::StreamExt;
use tokio_xmpp::connect::DnsConfig;
use tokio_xmpp::jid::BareJid;
use tokio_xmpp::minidom::Element;
use tokio_xmpp::parsers::message::Message;

#[tokio::test]
async fn a_caption_arrives_as_its_own_message() {
    let Some(server) = test_server() else {
        eprintln!("PIOPIO_TEST_SERVER not set; skipping");
        return;
    };
    let me = TestDaemon::start().await.unwrap();
    let (path, _) = me.add_local("zoe").await;

    // Another app, as a bare client.
    let mut other = tokio_xmpp::Client::new_plaintext(
        BareJid::new("abe@localhost").unwrap(),
        "password",
        DnsConfig::addr(&server),
        Default::default(),
    );
    while let Some(event) = other.next().await {
        if event.is_online() {
            break;
        }
    }
    let id = format!("sfs-{}", std::process::id());
    let xml = format!(
        "<message xmlns='jabber:client' to='zoe@localhost' type='chat' id='{id}'>\
         <body>The view from the top https://example.org/up/top.jpg</body>\
         <file-sharing xmlns='urn:xmpp:sfs:0'>\
         <file xmlns='urn:xmpp:file:metadata:0'><media-type>image/jpeg</media-type><name>top.jpg</name></file>\
         <sources><url-data xmlns='http://jabber.org/protocol/url-data' target='https://example.org/up/top.jpg'/></sources>\
         </file-sharing>\
         <fallback xmlns='urn:xmpp:fallback:0' for='urn:xmpp:sfs:0'><body start='22' end='52'/></fallback>\
         </message>"
    );
    let message = Message::try_from(xml.parse::<Element>().unwrap()).unwrap();
    other.send_stanza(message.into()).await.unwrap();

    let chat = wait_for(30, "the conversation", || async {
        me.conversation_with(&path, "abe@localhost").await
    })
    .await;
    let chat = me.conversation(chat).await;
    let ours = |all: Vec<piopio_dbus::Dict>| {
        all.into_iter()
            .filter(|m| text(m, "origin-id").starts_with(&id))
            .collect::<Vec<_>>()
    };
    let found = wait_for(30, "the file and its caption", || async {
        let all = ours(chat.get_messages("", 50).await.unwrap_or_default());
        (all.len() == 2).then_some(all)
    })
    .await;
    // The file first, its link alone; then the text.
    assert_eq!(text(&found[0], "body"), "https://example.org/up/top.jpg");
    assert!(
        !text(&found[0], "file-state").is_empty(),
        "a file: {:?}",
        found[0]
    );
    assert_eq!(text(&found[1], "body"), "The view from the top");
    assert!(text(&found[1], "file-state").is_empty());
    let _ = other.send_end().await;
}
