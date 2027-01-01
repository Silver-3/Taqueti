//! Sending: outgoing messages, edits, reactions, typing notices and
//! receipts.
//!
//! Message sends go through a local echo: the shell's [`TimelineWindow`]
//! gets the message under the ID `txn:<transaction id>` before the
//! request goes out, and the echo moves to `Sent` or `Failed` when the
//! request completes. The server's copy arrives through sync carrying the
//! same transaction ID and replaces the echo (see
//! [`TimelineWindow::append_live`]).

use matrix_sdk::{Room, room::Receipts, room::edit::EditedContent};
use ruma::{
    EventId, OwnedTransactionId, TransactionId, UserId,
    api::client::receipt::create_receipt::v3::ReceiptType,
    events::{
        fully_read::FullyReadEventContent,
        reaction::ReactionEventContent,
        receipt::ReceiptThread,
        relation::Annotation,
        room::message::{
            AddMentions, ForwardThread, ReplyMetadata, RoomMessageEventContent,
            RoomMessageEventContentWithoutRelation,
        },
    },
};

use crate::markdown::MessageContent;
use crate::timeline::{
    EchoState, TimelineWindow, WindowContent, WindowEvent, WindowRelation, echo_id, now_millis,
};

#[derive(Debug, thiserror::Error)]
pub enum SendError {
    #[error(transparent)]
    Sdk(#[from] matrix_sdk::Error),
    #[error(transparent)]
    Edit(#[from] matrix_sdk::room::edit::EditError),
    #[error("invalid event ID: {0}")]
    InvalidEventId(String),
    #[error("{0} is not a failed send")]
    UnknownEcho(String),
}

/// What a completed message send produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendReceipt {
    /// The transaction ID; the echo lives under `txn:<this>` until the
    /// server's sync copy replaces it.
    pub txn_id: String,
    /// The event ID the server assigned.
    pub event_id: String,
}

/// The event a message replies to. The composer knows both fields from
/// the timeline it is replying in.
#[derive(Debug, Clone, Copy)]
pub struct ReplyTarget<'a> {
    pub event_id: &'a str,
    pub sender: &'a str,
}

/// Send composer text as a message, optionally as a reply.
///
/// Puts the local echo into the window first, then sends; the echo ends
/// up `Sent` or `Failed { error }` once the request completes.
pub async fn send_text(
    window: &mut TimelineWindow,
    room: &Room,
    text: &str,
    reply_to: Option<ReplyTarget<'_>>,
) -> Result<SendReceipt, SendError> {
    let txn_id = TransactionId::new();
    let txn_str = txn_id.to_string();
    let markdown = MessageContent::from_markdown(text);
    let content = build_message_content(&markdown, reply_to)?;

    insert_echo(window, room, &txn_str, &markdown, reply_to).await;

    match room.send(content).with_transaction_id(txn_id).await {
        Ok(result) => {
            window.set_echo_state(&txn_str, EchoState::Sent);
            Ok(SendReceipt {
                txn_id: txn_str,
                event_id: result.response.event_id.to_string(),
            })
        }
        Err(error) => {
            window.set_echo_state(
                &txn_str,
                EchoState::Failed {
                    error: error.to_string(),
                },
            );
            Err(SendError::Sdk(error))
        }
    }
}

/// Retry a failed send under its original transaction ID: the server's
/// confirmation arrives with the same ID and replaces the echo, so the
/// timeline shows one message, not two.
pub async fn retry_send(
    window: &mut TimelineWindow,
    room: &Room,
    echo_event_id: &str,
) -> Result<SendReceipt, SendError> {
    let failed = window
        .failed_echo(echo_event_id)
        .ok_or_else(|| SendError::UnknownEcho(echo_event_id.to_string()))?;
    // The same text as typed renders the same message: re-render through
    // the markdown path rather than reuse the stored HTML.
    let markdown = MessageContent::from_markdown(&failed.body);
    let reply_to = failed
        .reply
        .as_ref()
        .map(|(event_id, sender)| ReplyTarget { event_id, sender });
    let content = build_message_content(&markdown, reply_to)?;
    let txn_id: OwnedTransactionId = failed.txn_id.as_str().into();

    window.set_echo_state(&failed.txn_id, EchoState::Sending);
    match room.send(content).with_transaction_id(txn_id).await {
        Ok(result) => {
            window.set_echo_state(&failed.txn_id, EchoState::Sent);
            Ok(SendReceipt {
                txn_id: failed.txn_id,
                event_id: result.response.event_id.to_string(),
            })
        }
        Err(error) => {
            window.set_echo_state(
                &failed.txn_id,
                EchoState::Failed {
                    error: error.to_string(),
                },
            );
            Err(SendError::Sdk(error))
        }
    }
}

/// The event content for composer text: plain or HTML depending on
/// whether markdown changed anything, plus the reply relation when
/// replying.
fn build_message_content(
    markdown: &MessageContent,
    reply_to: Option<ReplyTarget<'_>>,
) -> Result<RoomMessageEventContent, SendError> {
    let mut content = match markdown.formatted_body.as_deref() {
        Some(html) => RoomMessageEventContent::text_html(&markdown.body, html),
        None => RoomMessageEventContent::text_plain(&markdown.body),
    };
    if let Some(target) = reply_to {
        let event_id = parse_event_id(target.event_id)?;
        let sender = UserId::parse(target.sender)
            .map_err(|error| SendError::InvalidEventId(error.to_string()))?;
        // Threads are not rendered yet, so the original's thread relation
        // is not forwarded; the reply relation carries no mention, as in
        // element.
        content = content.make_reply_to(
            ReplyMetadata::new(&event_id, &sender, None),
            ForwardThread::No,
            AddMentions::No,
        );
    }
    Ok(content)
}

/// The local echo: the message as typed, under the echo ID, in `Sending`
/// state — including the reply quote, so the echo renders like the real
/// event will.
async fn insert_echo(
    window: &mut TimelineWindow,
    room: &Room,
    txn_str: &str,
    markdown: &MessageContent,
    reply_to: Option<ReplyTarget<'_>>,
) {
    let (sender, sender_name, sender_avatar_url) = echo_sender(room).await;
    let relation = reply_to.map(|target| WindowRelation::Reply {
        target: target.event_id.to_string(),
        // The echo knows who it replies to; a retry needs both halves.
        sender: Some(target.sender.to_string()),
    });
    window.append_live(
        WindowEvent {
            event_id: echo_id(txn_str),
            sender,
            sender_name,
            sender_avatar_url,
            ts: now_millis(),
            content: WindowContent::Message {
                msgtype: "m.text".to_string(),
                body: markdown.body.clone(),
                formatted_body: markdown.formatted_body.clone(),
                format: markdown.format.map(str::to_string),
                media: None,
            },
            relation,
            echo: Some(EchoState::Sending),
        },
        None,
    );
}

/// The logged-in user as the timeline shows them: display name and avatar
/// from their membership in the room, localpart as fallback.
async fn echo_sender(room: &Room) -> (String, String, Option<String>) {
    let own_user = room.own_user_id();
    let (sender_name, sender_avatar_url) = match room.get_member_no_sync(own_user).await {
        Ok(Some(member)) => (
            member
                .display_name()
                .map(str::to_string)
                .unwrap_or_else(|| own_user.localpart().to_string()),
            member.avatar_url().map(|url| url.to_string()),
        ),
        _ => (own_user.localpart().to_string(), None),
    };
    (own_user.to_string(), sender_name, sender_avatar_url)
}

/// Send an edit replacing a message's content.
///
/// The SDK reads the target from the store to carry its mentions over, so
/// the target must be the logged-in user's own message and already known
/// to the client.
pub async fn send_edit(room: &Room, target_event_id: &str, text: &str) -> Result<(), SendError> {
    let target = parse_event_id(target_event_id)?;
    let markdown = MessageContent::from_markdown(text);
    let new_content = match markdown.formatted_body.as_deref() {
        Some(html) => RoomMessageEventContentWithoutRelation::text_html(&markdown.body, html),
        None => RoomMessageEventContentWithoutRelation::text_plain(&markdown.body),
    };
    let edit = room
        .make_edit_event(&target, EditedContent::RoomMessage(new_content))
        .await?;
    room.send(edit).await?;
    Ok(())
}

/// React to an event with an emoji key.
pub async fn send_reaction(room: &Room, target_event_id: &str, key: &str) -> Result<(), SendError> {
    let target = parse_event_id(target_event_id)?;
    let content = ReactionEventContent::new(Annotation::new(target, key.to_string()));
    room.send(content).await?;
    Ok(())
}

/// Send (or clear) a typing notice. The homeserver expires it after a few
/// seconds; the UI re-sends while the user keeps typing.
pub async fn set_typing(room: &Room, typing: bool) -> Result<(), SendError> {
    room.typing_notice(typing).await?;
    Ok(())
}

/// Acknowledge an event with a read receipt (`m.read`).
pub async fn send_read_receipt(room: &Room, event_id: &str) -> Result<(), SendError> {
    let event_id = parse_event_id(event_id)?;
    room.send_single_receipt(ReceiptType::Read, ReceiptThread::Unthreaded, event_id)
        .await?;
    Ok(())
}

/// Move the room's fully-read marker (`m.fully_read` room account data).
pub async fn send_fully_read(room: &Room, event_id: &str) -> Result<(), SendError> {
    let event_id = parse_event_id(event_id)?;
    room.send_multiple_receipts(Receipts::new().fully_read_marker(event_id))
        .await?;
    Ok(())
}

/// The event the room's fully-read marker sits at, if it is set. The
/// timeline renders its "new messages" divider from this.
pub async fn read_marker(room: &Room) -> Result<Option<String>, SendError> {
    Ok(room
        .account_data_static::<FullyReadEventContent>()
        .await?
        .and_then(|raw| raw.deserialize().ok())
        .map(|event| event.content.event_id.to_string()))
}

fn parse_event_id(event_id: &str) -> Result<ruma::OwnedEventId, SendError> {
    EventId::parse(event_id).map_err(|error| SendError::InvalidEventId(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_hs::{MockHomeserver, signed_in_client};
    use crate::timeline::{SendState, echo_id};
    use matrix_sdk::config::SyncSettings;

    const SYNC_PATH: &str = "/_matrix/client/v3/sync";
    const SEND_PREFIX: &str = "/_matrix/client/v3/rooms/!general:example.org/send/";
    const TYPING_PREFIX: &str = "/_matrix/client/v3/rooms/!general:example.org/typing/";
    const RECEIPT_PREFIX: &str = "/_matrix/client/v3/rooms/!general:example.org/receipt/";
    const READ_MARKERS_PATH: &str = "/_matrix/client/v3/rooms/!general:example.org/read_markers";

    /// A joined room with the logged-in user alice and bob.
    const ROOM_SYNC: &str = r#"{
        "next_batch": "s1",
        "rooms": {
            "join": {
                "!general:example.org": {
                    "state": {"events": [
                        {"type": "m.room.create", "state_key": "", "sender": "@alice:example.org",
                         "content": {"creator": "@alice:example.org", "room_version": "10"},
                         "event_id": "$create", "origin_server_ts": 1000},
                        {"type": "m.room.member", "state_key": "@alice:example.org",
                         "sender": "@alice:example.org",
                         "content": {"membership": "join"},
                         "event_id": "$ma", "origin_server_ts": 1001},
                        {"type": "m.room.member", "state_key": "@bob:example.org",
                         "sender": "@bob:example.org",
                         "content": {"membership": "join", "displayname": "Bob"},
                         "event_id": "$mb", "origin_server_ts": 1002}
                    ]},
                    "timeline": {"events": [], "limited": false},
                    "unread_notifications": {"highlight_count": 0, "notification_count": 0}
                }
            }
        }
    }"#;

    /// The room synced and fetched, plus the window the shell would own.
    async fn synced_room(
        mock: &MockHomeserver,
    ) -> (matrix_sdk::Client, matrix_sdk::Room, TimelineWindow) {
        mock.route(SYNC_PATH, 200, ROOM_SYNC);
        route_plaintext(mock, "!general:example.org");
        let client = signed_in_client(&mock.base_url()).await;
        client.sync_once(SyncSettings::default()).await.unwrap();
        let room = client
            .get_room(&ruma::RoomId::parse("!general:example.org").unwrap())
            .unwrap();
        let window = TimelineWindow::new("!general:example.org");
        (client, room, window)
    }

    /// The echo's display state from the window's snapshot.
    fn echo_display(window: &TimelineWindow, txn: &str) -> Option<SendState> {
        let id = echo_id(txn);
        window
            .snapshot(None)
            .events
            .into_iter()
            .find(|event| event.event_id == id)
            .and_then(|event| event.send_state)
    }

    fn json_body(request: &crate::mock_hs::RecordedRequest) -> serde_json::Value {
        serde_json::from_str(&request.body).expect("JSON request body")
    }

    #[tokio::test]
    async fn send_text_posts_the_message_and_moves_the_echo() {
        let mock = MockHomeserver::start();
        mock.route_prefix(SEND_PREFIX, 200, r#"{"event_id":"$sent1"}"#);
        let (_client, room, mut window) = synced_room(&mock).await;

        let receipt = send_text(&mut window, &room, "hello", None).await.unwrap();
        assert_eq!(receipt.event_id, "$sent1");
        assert!(!receipt.txn_id.is_empty());

        // The request went to the send endpoint, carrying the transaction
        // ID so the server echoes it back through sync.
        let requests = mock.requests_for(SEND_PREFIX);
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.method, "PUT");
        assert!(request.path.ends_with(&receipt.txn_id), "{}", request.path);
        let body = json_body(request);
        assert_eq!(body["msgtype"], "m.text");
        assert_eq!(body["body"], "hello");
        assert!(body.get("formatted_body").is_none());

        // The echo sits in the window, now Sent.
        assert_eq!(
            echo_display(&window, &receipt.txn_id),
            Some(SendState::Sent)
        );
        let snapshot = window.snapshot(None);
        let echo = snapshot
            .events
            .iter()
            .find(|event| event.event_id == echo_id(&receipt.txn_id));
        let echo = echo.expect("echo in snapshot");
        assert_eq!(echo.sender, "@alice:example.org");
        assert_eq!(echo.sender_name, "alice");
        assert_eq!(
            echo.content,
            Some(crate::timeline::DisplayContent::Message {
                msgtype: "m.text".to_string(),
                body: "hello".to_string(),
                formatted_body: None,
                format: None,
                media: None,
            })
        );
    }

    #[tokio::test]
    async fn send_text_failure_marks_the_echo_failed() {
        let mock = MockHomeserver::start();
        // A permanent error, not a 5xx: the SDK retries those with
        // backoff for minutes, which would hang the test.
        mock.route_prefix(
            SEND_PREFIX,
            403,
            r#"{"errcode":"M_FORBIDDEN","error":"nope"}"#,
        );
        let (_client, room, mut window) = synced_room(&mock).await;

        let error = send_text(&mut window, &room, "hello", None)
            .await
            .unwrap_err();
        assert!(matches!(error, SendError::Sdk(_)));
        match echo_display(&window, &echo_txn_of(&mock)) {
            Some(SendState::Failed { error }) => assert!(!error.is_empty()),
            other => panic!("expected a failed echo, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn retry_reposts_a_failed_message_under_the_same_transaction() {
        let mock = MockHomeserver::start();
        mock.route_prefix(
            SEND_PREFIX,
            403,
            r#"{"errcode":"M_FORBIDDEN","error":"nope"}"#,
        );
        let (_client, room, mut window) = synced_room(&mock).await;

        send_text(&mut window, &room, "hello", None)
            .await
            .unwrap_err();
        let txn = echo_txn_of(&mock);

        // The server recovers: the most recently registered prefix wins.
        mock.route_prefix(SEND_PREFIX, 200, r#"{"event_id":"$retried"}"#);
        let receipt = retry_send(&mut window, &room, &echo_id(&txn))
            .await
            .unwrap();

        // Both requests carry the same transaction ID, so the server's
        // copy replaces the one echo.
        let requests = mock.requests_for(SEND_PREFIX);
        assert_eq!(requests.len(), 2);
        assert!(requests[1].path.ends_with(&txn), "{}", requests[1].path);
        assert_eq!(receipt.event_id, "$retried");
        assert_eq!(echo_display(&window, &txn), Some(SendState::Sent));
    }

    #[tokio::test]
    async fn retry_of_a_reply_keeps_the_relation() {
        let mock = MockHomeserver::start();
        mock.route_prefix(
            SEND_PREFIX,
            403,
            r#"{"errcode":"M_FORBIDDEN","error":"nope"}"#,
        );
        let (_client, room, mut window) = synced_room(&mock).await;

        send_text(
            &mut window,
            &room,
            "reply text",
            Some(ReplyTarget {
                event_id: "$target1",
                sender: "@bob:example.org",
            }),
        )
        .await
        .unwrap_err();
        let txn = echo_txn_of(&mock);

        mock.route_prefix(SEND_PREFIX, 200, r#"{"event_id":"$retried2"}"#);
        retry_send(&mut window, &room, &echo_id(&txn))
            .await
            .unwrap();

        let body = json_body(&mock.requests_for(SEND_PREFIX)[1]);
        assert_eq!(body["body"], "reply text");
        assert_eq!(
            body["m.relates_to"]["m.in_reply_to"]["event_id"],
            "$target1"
        );
    }

    #[tokio::test]
    async fn retry_rejects_an_echo_that_is_not_failed() {
        let mock = MockHomeserver::start();
        let (_client, room, mut window) = synced_room(&mock).await;

        // No echo lives under that ID at all.
        let error = retry_send(&mut window, &room, "$not-an-echo")
            .await
            .unwrap_err();
        assert!(matches!(error, SendError::UnknownEcho(_)));
    }

    #[tokio::test]
    async fn send_text_with_reply_carries_the_relation_only() {
        let mock = MockHomeserver::start();
        mock.route_prefix(SEND_PREFIX, 200, r#"{"event_id":"$sent2"}"#);
        let (_client, room, mut window) = synced_room(&mock).await;

        let receipt = send_text(
            &mut window,
            &room,
            "hi",
            Some(ReplyTarget {
                event_id: "$target1",
                sender: "@bob:example.org",
            }),
        )
        .await
        .unwrap();

        let requests = mock.requests_for(SEND_PREFIX);
        let body = json_body(&requests[0]);
        assert_eq!(
            body["m.relates_to"]["m.in_reply_to"]["event_id"],
            "$target1"
        );
        // Element merges the reply relation without mentioning the person
        // replied to.
        assert!(body.get("m.mentions").is_none());

        // The echo quotes the target immediately.
        let snapshot = window.snapshot(None);
        let echo = snapshot
            .events
            .iter()
            .find(|event| event.event_id == echo_id(&receipt.txn_id))
            .expect("echo in snapshot");
        let reply = echo.reply_to.as_ref().expect("reply quote");
        assert_eq!(reply.event_id, "$target1");
    }

    #[tokio::test]
    async fn send_text_with_markup_sends_formatted_body() {
        let mock = MockHomeserver::start();
        mock.route_prefix(SEND_PREFIX, 200, r#"{"event_id":"$sent3"}"#);
        let (_client, room, mut window) = synced_room(&mock).await;

        send_text(&mut window, &room, "**bold**", None)
            .await
            .unwrap();

        let requests = mock.requests_for(SEND_PREFIX);
        let body = json_body(&requests[0]);
        assert_eq!(body["body"], "**bold**");
        assert_eq!(body["format"], "org.matrix.custom.html");
        assert_eq!(body["formatted_body"], "<strong>bold</strong>");
    }

    #[tokio::test]
    async fn send_reaction_posts_the_annotation() {
        let mock = MockHomeserver::start();
        mock.route_prefix(SEND_PREFIX, 200, r#"{"event_id":"$react1"}"#);
        let (_client, room, _window) = synced_room(&mock).await;

        send_reaction(&room, "$target1", "👍").await.unwrap();

        let requests = mock.requests_for(SEND_PREFIX);
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0].path.contains("/send/m.reaction/"),
            "{}",
            requests[0].path
        );
        let body = json_body(&requests[0]);
        assert_eq!(body["m.relates_to"]["rel_type"], "m.annotation");
        assert_eq!(body["m.relates_to"]["event_id"], "$target1");
        assert_eq!(body["m.relates_to"]["key"], "👍");
    }

    #[tokio::test]
    async fn send_edit_replaces_the_target() {
        let mock = MockHomeserver::start();
        mock.route(SYNC_PATH, 200, EDIT_SYNC);
        mock.route_prefix(SEND_PREFIX, 200, r#"{"event_id":"$edit1"}"#);
        route_plaintext(&mock, "!general:example.org");
        let client = signed_in_client(&mock.base_url()).await;
        client.sync_once(SyncSettings::default()).await.unwrap();
        let room = client
            .get_room(&ruma::RoomId::parse("!general:example.org").unwrap())
            .unwrap();

        send_edit(&room, "$orig1", "edited **text**").await.unwrap();

        let requests = mock.requests_for(SEND_PREFIX);
        assert_eq!(requests.len(), 1);
        let body = json_body(&requests[0]);
        assert_eq!(body["m.relates_to"]["rel_type"], "m.replace");
        assert_eq!(body["m.relates_to"]["event_id"], "$orig1");
        // The replacement content sits next to the relation, per spec.
        let new_content = &body["m.new_content"];
        assert_eq!(new_content["msgtype"], "m.text");
        assert_eq!(new_content["body"], "edited **text**");
        assert_eq!(
            new_content["formatted_body"],
            "edited <strong>text</strong>"
        );
    }

    /// The target of an edit must be the logged-in user's own message,
    /// already in the store.
    const EDIT_SYNC: &str = r#"{
        "next_batch": "s1",
        "rooms": {
            "join": {
                "!general:example.org": {
                    "state": {"events": [
                        {"type": "m.room.create", "state_key": "", "sender": "@alice:example.org",
                         "content": {"creator": "@alice:example.org", "room_version": "10"},
                         "event_id": "$create", "origin_server_ts": 1000},
                        {"type": "m.room.member", "state_key": "@alice:example.org",
                         "sender": "@alice:example.org",
                         "content": {"membership": "join"},
                         "event_id": "$ma", "origin_server_ts": 1001}
                    ]},
                    "timeline": {"events": [
                        {"type": "m.room.message",
                         "content": {"msgtype": "m.text", "body": "original"},
                         "event_id": "$orig1", "sender": "@alice:example.org",
                         "origin_server_ts": 2000}
                    ], "limited": false},
                    "unread_notifications": {"highlight_count": 0, "notification_count": 0}
                }
            }
        }
    }"#;

    #[tokio::test]
    async fn typing_notice_hits_the_typing_endpoint() {
        let mock = MockHomeserver::start();
        mock.route_prefix(TYPING_PREFIX, 200, "{}");
        let (_client, room, _window) = synced_room(&mock).await;

        set_typing(&room, true).await.unwrap();

        let requests = mock.requests_for(TYPING_PREFIX);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "PUT");
        assert!(
            requests[0].path.contains("/typing/@alice:example.org"),
            "{}",
            requests[0].path
        );
        assert_eq!(json_body(&requests[0])["typing"], true);
    }

    #[tokio::test]
    async fn receipts_hit_their_endpoints() {
        let mock = MockHomeserver::start();
        mock.route_prefix(RECEIPT_PREFIX, 200, "{}");
        mock.route(READ_MARKERS_PATH, 200, "{}");
        let (_client, room, _window) = synced_room(&mock).await;

        send_read_receipt(&room, "$ev1").await.unwrap();
        send_fully_read(&room, "$ev2").await.unwrap();

        let receipt_requests = mock.requests_for(RECEIPT_PREFIX);
        assert_eq!(receipt_requests.len(), 1);
        assert!(
            receipt_requests[0].path.contains("/receipt/m.read/$ev1"),
            "{}",
            receipt_requests[0].path
        );

        let marker_requests = mock.requests_for(READ_MARKERS_PATH);
        assert_eq!(marker_requests.len(), 1);
        assert_eq!(marker_requests[0].method, "POST");
        assert_eq!(json_body(&marker_requests[0])["m.fully_read"], "$ev2");
    }

    #[tokio::test]
    async fn read_marker_returns_the_stored_fully_read() {
        let mock = MockHomeserver::start();
        mock.route(SYNC_PATH, 200, MARKER_SYNC);
        let client = signed_in_client(&mock.base_url()).await;
        client.sync_once(SyncSettings::default()).await.unwrap();
        let general = client
            .get_room(&ruma::RoomId::parse("!general:example.org").unwrap())
            .unwrap();
        let party = client
            .get_room(&ruma::RoomId::parse("!party:example.org").unwrap())
            .unwrap();

        assert_eq!(
            read_marker(&general).await.unwrap().as_deref(),
            Some("$marker1")
        );
        // A room without the marker has none.
        assert_eq!(read_marker(&party).await.unwrap(), None);
    }

    const MARKER_SYNC: &str = r#"{
        "next_batch": "s1",
        "rooms": {
            "join": {
                "!general:example.org": {
                    "state": {"events": [
                        {"type": "m.room.create", "state_key": "", "sender": "@alice:example.org",
                         "content": {"creator": "@alice:example.org", "room_version": "10"},
                         "event_id": "$create", "origin_server_ts": 1000},
                        {"type": "m.room.member", "state_key": "@alice:example.org",
                         "sender": "@alice:example.org",
                         "content": {"membership": "join"},
                         "event_id": "$ma", "origin_server_ts": 1001}
                    ]},
                    "timeline": {"events": [], "limited": false},
                    "account_data": {"events": [
                        {"type": "m.fully_read", "content": {"event_id": "$marker1"}}
                    ]},
                    "unread_notifications": {"highlight_count": 0, "notification_count": 0}
                },
                "!party:example.org": {
                    "state": {"events": [
                        {"type": "m.room.create", "state_key": "", "sender": "@alice:example.org",
                         "content": {"creator": "@alice:example.org", "room_version": "10"},
                         "event_id": "$create2", "origin_server_ts": 1000}
                    ]},
                    "timeline": {"events": [], "limited": false},
                    "unread_notifications": {"highlight_count": 0, "notification_count": 0}
                }
            }
        }
    }"#;

    /// The transaction ID of the one send request the mock saw.
    fn echo_txn_of(mock: &MockHomeserver) -> String {
        let path = &mock.requests_for(SEND_PREFIX)[0].path;
        path.rsplit('/')
            .next()
            .expect("path ends with the txn ID")
            .to_string()
    }

    /// Every send first probes the room's encryption state; the mock's
    /// fallback 404 (`M_UNRECOGNIZED`) would abort the send, so answer the
    /// probe the way a plaintext room's server does — `M_NOT_FOUND`.
    fn route_plaintext(mock: &MockHomeserver, room_id: &str) {
        mock.route(
            &format!("/_matrix/client/v3/rooms/{room_id}/state/m.room.encryption/"),
            404,
            r#"{"errcode":"M_NOT_FOUND","error":"No state found"}"#,
        );
    }
}
