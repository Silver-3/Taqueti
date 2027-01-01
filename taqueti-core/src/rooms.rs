//! Room lifecycle — creation, joining and the directory search (the flows
//! element's create-room dialog and spotlight drive), the invite preview's
//! accept/decline, leaving and forgetting, and the unread flag with the
//! read-marking that clears it.

use matrix_sdk::{Client, Room, RoomState};
use ruma::{
    RoomId, RoomOrAliasId, UInt,
    api::client::{
        directory::get_public_rooms_filtered,
        room::{
            Visibility,
            create_room::v3::{Request as CreateRoomRequest, RoomPreset},
        },
    },
    directory::Filter,
    events::AnyInitialStateEvent,
    serde::Raw,
};
use serde::Serialize;
use serde_json::{Value, json};
use thiserror::Error;

/// What the create-room dialog asks for.
#[derive(Debug, Clone, Default)]
pub struct CreateRoomOptions {
    /// The room name — required; element trims it and validates.
    pub name: String,
    /// The topic, if the dialog got one.
    pub topic: Option<String>,
    /// Public rooms carry a local alias part and appear in the directory;
    /// private rooms are invite-only.
    pub is_public: bool,
    /// Full room alias as typed (`#local:domain`); only the local part
    /// travels — the server appends its own domain.
    pub room_alias: Option<String>,
    /// Encryption on by default, as element's dialog defaults it; the
    /// "can't disable this later" warning travels with the checkbox.
    pub encrypted: bool,
}

/// Why room creation failed.
#[derive(Debug, Error)]
pub enum CreateRoomError {
    #[error("the server could not create the room: {0}")]
    Server(String),
}

/// Create the room element's dialog describes. The defaults mirror
/// element's `createRoom`: private preset and visibility for private
/// rooms, the public preset for public ones, guests allowed (a private
/// room needs an invite anyway), Megolm encryption when asked, and
/// invited history visibility for non-public rooms.
pub async fn create_room(
    client: &Client,
    opts: &CreateRoomOptions,
) -> Result<String, CreateRoomError> {
    let mut request = CreateRoomRequest::new();
    request.name = Some(opts.name.trim().to_owned());
    if let Some(topic) = opts
        .topic
        .as_deref()
        .map(str::trim)
        .filter(|topic| !topic.is_empty())
    {
        request.topic = Some(topic.to_owned());
    }
    request.preset = Some(if opts.is_public {
        RoomPreset::PublicChat
    } else {
        RoomPreset::PrivateChat
    });
    request.visibility = if opts.is_public {
        Visibility::Public
    } else {
        Visibility::Private
    };
    if let Some(alias) = opts
        .room_alias
        .as_deref()
        .map(str::trim)
        .filter(|alias| !alias.is_empty())
    {
        // `#local:domain` — the local part is all that travels; a local
        // part cannot contain a colon, so the cut is always right.
        let local = alias.trim_start_matches('#');
        request.room_alias_name = Some(local.split(':').next().unwrap_or(local).to_owned());
    }

    let mut initial_state: Vec<Raw<AnyInitialStateEvent>> = Vec::new();
    // Element lets guests in by default: a private room needs an invite
    // anyway, so an invite email can drop the guest straight in.
    initial_state.push(raw_event(json!({
        "type": "m.room.guest_access",
        "state_key": "",
        "content": {"guest_access": "can_join"},
    })));
    if opts.encrypted {
        initial_state.push(raw_event(json!({
            "type": "m.room.encryption",
            "state_key": "",
            "content": {"algorithm": "m.megolm.v1.aes-sha2"},
        })));
    }
    // Element sets history visibility to invited for non-public rooms;
    // public rooms keep their preset's default.
    if !opts.is_public {
        initial_state.push(raw_event(json!({
            "type": "m.room.history_visibility",
            "state_key": "",
            "content": {"history_visibility": "invited"},
        })));
    }
    request.initial_state = initial_state;

    let room = client
        .create_room(request)
        .await
        .map_err(|source| CreateRoomError::Server(source.to_string()))?;
    Ok(room.room_id().to_string())
}

fn raw_event(event: Value) -> Raw<AnyInitialStateEvent> {
    Raw::from_json_string(event.to_string()).expect("initial state event serializes")
}

/// A room in the homeserver's public directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DirectoryRoom {
    pub room_id: String,
    pub name: Option<String>,
    pub canonical_alias: Option<String>,
    pub topic: Option<String>,
    pub member_count: u64,
}

/// One page of directory results, with the token for the next.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DirectoryPage {
    pub rooms: Vec<DirectoryRoom>,
    pub next_batch: Option<String>,
}

/// Why a directory search failed.
#[derive(Debug, Error)]
pub enum DirectoryError {
    #[error("the directory search failed: {0}")]
    Server(String),
}

/// Search the homeserver's public room directory — element's spotlight
/// "public rooms" tab. The term matches room metadata server-side; an
/// empty term lists the directory's first page. `since` is the previous
/// page's `next_batch`.
pub async fn search_public_rooms(
    client: &Client,
    term: &str,
    limit: u32,
    since: Option<&str>,
) -> Result<DirectoryPage, DirectoryError> {
    let mut request = get_public_rooms_filtered::v3::Request::default();
    request.limit = Some(UInt::from(limit));
    request.since = since.map(str::to_owned);
    let term = term.trim();
    let mut filter = Filter::new();
    if !term.is_empty() {
        filter.generic_search_term = Some(term.to_owned());
    }
    request.filter = filter;
    let response = client
        .public_rooms_filtered(request)
        .await
        .map_err(|source| DirectoryError::Server(source.to_string()))?;
    Ok(DirectoryPage {
        rooms: response
            .chunk
            .iter()
            .map(|chunk| DirectoryRoom {
                room_id: chunk.room_id.to_string(),
                name: chunk.name.clone(),
                canonical_alias: chunk
                    .canonical_alias
                    .as_ref()
                    .map(|alias| alias.to_string()),
                topic: chunk.topic.clone(),
                member_count: chunk.num_joined_members.into(),
            })
            .collect(),
        next_batch: response.next_batch.clone(),
    })
}

/// Why joining a room failed.
#[derive(Debug, Error)]
pub enum JoinRoomError {
    #[error("that is not a room address or ID")]
    InvalidAddress(String),
    #[error("could not join the room: {0}")]
    Server(String),
}

/// Join a room by ID or alias — element joins whatever address the user
/// pastes or the route carries. The homeserver resolves the alias; no via
/// servers travel, so its own well-known and federation decide.
pub async fn join_room(client: &Client, room_or_alias: &str) -> Result<String, JoinRoomError> {
    let address = <&RoomOrAliasId>::try_from(room_or_alias.trim())
        .map_err(|source| JoinRoomError::InvalidAddress(source.to_string()))?;
    let room = client
        .join_room_by_id_or_alias(address, &[])
        .await
        .map_err(|source| JoinRoomError::Server(source.to_string()))?;
    Ok(room.room_id().to_string())
}

/// Why an invite operation failed.
#[derive(Debug, Error)]
pub enum InviteError {
    #[error("that room is not an invitation")]
    NotInvited,
    #[error("the invite operation failed: {0}")]
    Server(String),
}

/// What the invite preview shows: who sent the invite and, when the
/// membership event carries one, why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InviteDetails {
    pub inviter_id: String,
    pub inviter_name: Option<String>,
    pub reason: Option<String>,
}

/// Resolve what element's invite preview reads: the inviter — display
/// name when their member event is known locally, else the user ID — and
/// the reason carried by the invite membership event.
pub async fn invite_details(client: &Client, room_id: &str) -> Result<InviteDetails, InviteError> {
    let room = invited_room(client, room_id).await?;
    let invite = room
        .invite_details()
        .await
        .map_err(|source| InviteError::Server(source.to_string()))?;
    Ok(InviteDetails {
        inviter_id: invite.inviter_id.to_string(),
        inviter_name: invite
            .inviter
            .as_ref()
            .and_then(|inviter| inviter.display_name().map(str::to_owned)),
        reason: invite.invitee.event().reason().map(str::to_owned),
    })
}

/// Accept an invite — element's Accept button drives the join.
pub async fn accept_invite(client: &Client, room_id: &str) -> Result<String, InviteError> {
    let room = invited_room(client, room_id).await?;
    room.join()
        .await
        .map_err(|source| InviteError::Server(source.to_string()))?;
    Ok(room.room_id().to_string())
}

/// Decline an invite — element's Decline button leaves the room, and the
/// SDK forgets rooms declined from the invite state, so the room drops
/// out of the list.
pub async fn decline_invite(client: &Client, room_id: &str) -> Result<(), InviteError> {
    let room = invited_room(client, room_id).await?;
    room.leave()
        .await
        .map_err(|source| InviteError::Server(source.to_string()))?;
    Ok(())
}

async fn invited_room(client: &Client, room_id: &str) -> Result<Room, InviteError> {
    let id = RoomId::parse(room_id).map_err(|_| InviteError::NotInvited)?;
    let room = client.get_room(&id).ok_or(InviteError::NotInvited)?;
    if room.state() != RoomState::Invited {
        return Err(InviteError::NotInvited);
    }
    Ok(room)
}

/// Why leaving a room failed.
#[derive(Debug, Error)]
pub enum LeaveRoomError {
    #[error("that room is not one you are in")]
    NotInRoom,
    #[error("the server could not leave the room: {0}")]
    Server(String),
}

/// Leave a room. Element's leave dialog confirms first, and the SDK
/// treats a Forbidden answer as already left; a room declined from the
/// invite state is forgotten on the way out, so the list drops it.
pub async fn leave_room(client: &Client, room_id: &str) -> Result<(), LeaveRoomError> {
    let id = RoomId::parse(room_id).map_err(|_| LeaveRoomError::NotInRoom)?;
    let room = client.get_room(&id).ok_or(LeaveRoomError::NotInRoom)?;
    if !matches!(
        room.state(),
        RoomState::Joined | RoomState::Invited | RoomState::Knocked
    ) {
        return Err(LeaveRoomError::NotInRoom);
    }
    room.leave()
        .await
        .map_err(|source| LeaveRoomError::Server(source.to_string()))?;
    Ok(())
}

/// Why forgetting a room failed.
#[derive(Debug, Error)]
pub enum ForgetRoomError {
    #[error("you can only forget a room you have left")]
    NotLeft,
    #[error("the server could not forget the room: {0}")]
    Server(String),
}

/// Forget a room you have left or been banned from — it drops out of the
/// store, and a DM room leaves the `m.direct` account data with it.
pub async fn forget_room(client: &Client, room_id: &str) -> Result<(), ForgetRoomError> {
    let id = RoomId::parse(room_id).map_err(|_| ForgetRoomError::NotLeft)?;
    let room = client.get_room(&id).ok_or(ForgetRoomError::NotLeft)?;
    if !matches!(room.state(), RoomState::Left | RoomState::Banned) {
        return Err(ForgetRoomError::NotLeft);
    }
    room.forget()
        .await
        .map_err(|source| ForgetRoomError::Server(source.to_string()))?;
    Ok(())
}

/// Why updating a room's unread state failed.
#[derive(Debug, Error)]
pub enum UnreadError {
    #[error("that room is not one you have joined")]
    NotJoined,
    #[error("the server could not update the room's unread state: {0}")]
    Server(String),
}

/// Mark the room unread or read — element's `setMarkedUnreadState` writes
/// the `m.marked_unread` room account data, and the SDK skips the write
/// when the flag already holds the asked value.
pub async fn set_marked_unread(
    client: &Client,
    room_id: &str,
    unread: bool,
) -> Result<(), UnreadError> {
    let room = joined_room(client, room_id)?;
    room.set_unread_flag(unread)
        .await
        .map_err(|source| UnreadError::Server(source.to_string()))?;
    Ok(())
}

/// Clear the room's unread state — element's `clearRoomNotification`:
/// the unread flag goes first, then the latest event is acknowledged
/// with a read receipt and the fully-read marker moves onto it, so
/// "jump to first unread" lands past the conversation.
pub async fn clear_room_unread(client: &Client, room_id: &str) -> Result<(), UnreadError> {
    let room = joined_room(client, room_id)?;
    room.set_unread_flag(false)
        .await
        .map_err(|source| UnreadError::Server(source.to_string()))?;
    if let Some(latest) = room.latest_event().event_id() {
        let latest = latest.as_str();
        crate::sending::send_read_receipt(&room, latest)
            .await
            .map_err(|source| UnreadError::Server(source.to_string()))?;
        crate::sending::send_fully_read(&room, latest)
            .await
            .map_err(|source| UnreadError::Server(source.to_string()))?;
    }
    Ok(())
}

fn joined_room(client: &Client, room_id: &str) -> Result<Room, UnreadError> {
    let id = RoomId::parse(room_id).map_err(|_| UnreadError::NotJoined)?;
    let room = client.get_room(&id).ok_or(UnreadError::NotJoined)?;
    if room.state() != RoomState::Joined {
        return Err(UnreadError::NotJoined);
    }
    Ok(room)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_hs::{self, MockHomeserver};

    const CREATE_PATH: &str = "/_matrix/client/v3/createRoom";

    fn route_created(mock: &MockHomeserver) {
        mock.route(CREATE_PATH, 200, r#"{"room_id":"!new:example.org"}"#);
    }

    /// The one createRoom request the mock saw, parsed.
    fn request_body(mock: &MockHomeserver) -> Value {
        let requests = mock.requests_for(CREATE_PATH);
        assert_eq!(requests.len(), 1);
        serde_json::from_str(&requests[0].body).expect("JSON request body")
    }

    /// The event types in the request's initial state.
    fn state_types(body: &Value) -> Vec<String> {
        body["initial_state"]
            .as_array()
            .expect("initial_state array")
            .iter()
            .map(|event| event["type"].as_str().expect("event type").to_string())
            .collect()
    }

    #[tokio::test]
    async fn create_room_sends_the_dialog_fields_and_defaults() {
        let mock = MockHomeserver::start();
        route_created(&mock);
        let client = mock_hs::signed_in_client(&mock.base_url()).await;

        let room_id = create_room(
            &client,
            &CreateRoomOptions {
                name: "General".to_string(),
                topic: Some("Everything".to_string()),
                is_public: false,
                room_alias: None,
                encrypted: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(room_id, "!new:example.org");

        let body = request_body(&mock);
        assert_eq!(body["name"], "General");
        assert_eq!(body["topic"], "Everything");
        assert_eq!(body["preset"], "private_chat");
        // Private visibility and is_direct=false are the request's
        // defaults — the fields ride only when they differ.
        assert!(body["visibility"].is_null());
        assert!(body["is_direct"].is_null());
        assert!(body["room_alias_name"].is_null());

        let types = state_types(&body);
        assert!(types.contains(&"m.room.encryption".to_string()));
        assert!(types.contains(&"m.room.guest_access".to_string()));
        // Private rooms get invited history visibility, element's rule.
        assert!(types.contains(&"m.room.history_visibility".to_string()));
        let history = body["initial_state"]
            .as_array()
            .unwrap()
            .iter()
            .find(|event| event["type"] == "m.room.history_visibility")
            .expect("history visibility event");
        assert_eq!(history["content"]["history_visibility"], "invited");
        let encryption = body["initial_state"]
            .as_array()
            .unwrap()
            .iter()
            .find(|event| event["type"] == "m.room.encryption")
            .expect("encryption event");
        assert_eq!(encryption["content"]["algorithm"], "m.megolm.v1.aes-sha2");
    }

    #[tokio::test]
    async fn create_room_public_uses_the_public_preset_and_alias() {
        let mock = MockHomeserver::start();
        route_created(&mock);
        let client = mock_hs::signed_in_client(&mock.base_url()).await;

        create_room(
            &client,
            &CreateRoomOptions {
                name: "General".to_string(),
                topic: None,
                is_public: true,
                room_alias: Some("#general:example.org".to_string()),
                encrypted: false,
            },
        )
        .await
        .unwrap();

        let body = request_body(&mock);
        assert_eq!(body["preset"], "public_chat");
        assert_eq!(body["visibility"], "public");
        // The server appends its own domain; only the local part travels.
        assert_eq!(body["room_alias_name"], "general");
        assert!(body["topic"].is_null());

        let types = state_types(&body);
        assert!(!types.contains(&"m.room.encryption".to_string()));
        // Public rooms keep their preset's history visibility.
        assert!(!types.contains(&"m.room.history_visibility".to_string()));
        assert!(types.contains(&"m.room.guest_access".to_string()));
    }

    #[tokio::test]
    async fn create_room_reports_server_errors() {
        let mock = MockHomeserver::start();
        mock.route(
            CREATE_PATH,
            400,
            r#"{"errcode":"M_UNKNOWN","error":"bad request"}"#,
        );
        let client = mock_hs::signed_in_client(&mock.base_url()).await;

        let err = create_room(
            &client,
            &CreateRoomOptions {
                name: "General".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CreateRoomError::Server(_)), "{err:?}");
    }

    #[tokio::test]
    async fn join_room_resolves_the_alias_then_joins() {
        let mock = MockHomeserver::start();
        // The directory resolves the alias; the join carries it onward.
        mock.route_prefix(
            "/_matrix/client/v3/directory/room/",
            200,
            r#"{"room_id":"!general:example.org","servers":["example.org"]}"#,
        );
        mock.route_prefix(
            "/_matrix/client/v3/join/",
            200,
            r#"{"room_id":"!general:example.org"}"#,
        );
        let client = mock_hs::signed_in_client(&mock.base_url()).await;

        let room_id = join_room(&client, "#general:example.org").await.unwrap();
        assert_eq!(room_id, "!general:example.org");

        let resolved = mock.requests_for("/_matrix/client/v3/directory/room/");
        assert_eq!(resolved.len(), 1);
        let joined = mock.requests_for("/_matrix/client/v3/join/");
        assert_eq!(joined.len(), 1);
        assert!(joined[0].path.contains("general"), "{}", joined[0].path);
    }

    #[tokio::test]
    async fn join_room_accepts_a_room_id_without_resolving() {
        let mock = MockHomeserver::start();
        mock.route_prefix(
            "/_matrix/client/v3/join/",
            200,
            r#"{"room_id":"!general:example.org"}"#,
        );
        let client = mock_hs::signed_in_client(&mock.base_url()).await;

        let room_id = join_room(&client, "!general:example.org").await.unwrap();
        assert_eq!(room_id, "!general:example.org");
        assert_eq!(mock.requests_for("/_matrix/client/v3/join/").len(), 1);
        assert!(
            mock.requests_for("/_matrix/client/v3/directory/room/")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn join_room_rejects_addresses_without_a_sigil() {
        let mock = MockHomeserver::start();
        let client = mock_hs::signed_in_client(&mock.base_url()).await;

        let err = join_room(&client, "general:example.org").await.unwrap_err();
        assert!(matches!(err, JoinRoomError::InvalidAddress(_)), "{err:?}");
    }

    #[tokio::test]
    async fn search_public_rooms_sends_the_term_and_flattens_the_page() {
        let mock = MockHomeserver::start();
        mock.route(
            "/_matrix/client/v3/publicRooms",
            200,
            r##"{"chunk":[{"room_id":"!a:example.org","name":"Alpha","topic":"First","num_joined_members":7,"canonical_alias":"#alpha:example.org","world_readable":true,"guest_can_join":false}],"next_batch":"p2"}"##,
        );
        let client = mock_hs::signed_in_client(&mock.base_url()).await;

        let page = search_public_rooms(&client, "alpha", 20, None)
            .await
            .unwrap();
        assert_eq!(page.rooms.len(), 1);
        let room = &page.rooms[0];
        assert_eq!(room.room_id, "!a:example.org");
        assert_eq!(room.name.as_deref(), Some("Alpha"));
        assert_eq!(room.canonical_alias.as_deref(), Some("#alpha:example.org"));
        assert_eq!(room.topic.as_deref(), Some("First"));
        assert_eq!(room.member_count, 7);
        assert_eq!(page.next_batch.as_deref(), Some("p2"));

        let requests = mock.requests_for("/_matrix/client/v3/publicRooms");
        assert_eq!(requests.len(), 1);
        let body: Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body["filter"]["generic_search_term"], "alpha");
        assert_eq!(body["since"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn search_public_rooms_pagination_carries_the_token() {
        let mock = MockHomeserver::start();
        mock.route("/_matrix/client/v3/publicRooms", 200, r#"{"chunk":[]}"#);
        let client = mock_hs::signed_in_client(&mock.base_url()).await;

        let page = search_public_rooms(&client, "", 10, Some("p1"))
            .await
            .unwrap();
        assert!(page.rooms.is_empty());
        assert!(page.next_batch.is_none());

        let requests = mock.requests_for("/_matrix/client/v3/publicRooms");
        let body: Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body["since"], "p1");
        // An empty term sends no filter at all.
        assert!(body["filter"].is_null());
    }

    const SYNC_PATH: &str = "/_matrix/client/v3/sync";

    /// Bob invites Alice to "Party" with a reason; his join event in the
    /// invite state carries the display name the preview resolves.
    const INVITE_SYNC: &str = r#"{
        "next_batch": "s1",
        "rooms": {
            "join": {},
            "invite": {
                "!party:example.org": {
                    "invite_state": { "events": [
                        {"type": "m.room.create", "state_key": "", "sender": "@bob:example.org",
                         "content": {"creator": "@bob:example.org", "room_version": "10"},
                         "event_id": "$icreate", "origin_server_ts": 2000},
                        {"type": "m.room.name", "state_key": "", "sender": "@bob:example.org",
                         "content": {"name": "Party"},
                         "event_id": "$iname", "origin_server_ts": 2001},
                        {"type": "m.room.member", "state_key": "@bob:example.org",
                         "sender": "@bob:example.org",
                         "content": {"membership": "join", "displayname": "Bob"},
                         "event_id": "$im2", "origin_server_ts": 2002},
                        {"type": "m.room.member", "state_key": "@alice:example.org",
                         "sender": "@bob:example.org",
                         "content": {"membership": "invite", "reason": "You should come!"},
                         "event_id": "$im1", "origin_server_ts": 2003}
                    ]}
                }
            }
        }
    }"#;

    async fn invite_synced_client(mock: &MockHomeserver) -> matrix_sdk::Client {
        mock.route(SYNC_PATH, 200, INVITE_SYNC);
        let client = mock_hs::signed_in_client(&mock.base_url()).await;
        client
            .sync_once(matrix_sdk::config::SyncSettings::default())
            .await
            .unwrap();
        client
    }

    #[tokio::test]
    async fn invite_details_resolves_the_inviter_and_reason() {
        let mock = MockHomeserver::start();
        let client = invite_synced_client(&mock).await;

        let details = invite_details(&client, "!party:example.org").await.unwrap();
        assert_eq!(details.inviter_id, "@bob:example.org");
        assert_eq!(details.inviter_name.as_deref(), Some("Bob"));
        assert_eq!(details.reason.as_deref(), Some("You should come!"));
    }

    #[tokio::test]
    async fn invite_operations_reject_rooms_that_are_not_invites() {
        let mock = MockHomeserver::start();
        // A joined room only — no invite anywhere in the sync.
        mock.route(
            SYNC_PATH,
            200,
            r#"{"next_batch":"s1","rooms":{"join":{"!general:example.org":{
                "state":{"events":[
                    {"type":"m.room.create","state_key":"","sender":"@alice:example.org",
                     "content":{"creator":"@alice:example.org","room_version":"10"},
                     "event_id":"$c","origin_server_ts":1}
                ]},
                "timeline":{"events":[],"limited":false}}}}}"#,
        );
        let client = mock_hs::signed_in_client(&mock.base_url()).await;
        client
            .sync_once(matrix_sdk::config::SyncSettings::default())
            .await
            .unwrap();

        assert!(matches!(
            invite_details(&client, "!general:example.org")
                .await
                .unwrap_err(),
            InviteError::NotInvited
        ));
        assert!(matches!(
            accept_invite(&client, "!general:example.org")
                .await
                .unwrap_err(),
            InviteError::NotInvited
        ));
        // An unknown room rejects the same way.
        assert!(matches!(
            decline_invite(&client, "!unknown:example.org")
                .await
                .unwrap_err(),
            InviteError::NotInvited
        ));
    }

    #[tokio::test]
    async fn accept_invite_joins_the_room() {
        let mock = MockHomeserver::start();
        let client = invite_synced_client(&mock).await;
        // A room the client already knows joins through its own
        // /rooms endpoint, not the address join.
        mock.route_prefix(
            "/_matrix/client/v3/rooms/",
            200,
            r#"{"room_id":"!party:example.org"}"#,
        );

        let room_id = accept_invite(&client, "!party:example.org").await.unwrap();
        assert_eq!(room_id, "!party:example.org");

        let joined = mock.requests_for("/_matrix/client/v3/rooms/");
        assert_eq!(joined.len(), 1);
        assert!(joined[0].path.ends_with("/join"), "{}", joined[0].path);
    }

    #[tokio::test]
    async fn decline_invite_leaves_and_forgets_the_room() {
        let mock = MockHomeserver::start();
        let client = invite_synced_client(&mock).await;
        mock.route_prefix("/_matrix/client/v3/rooms/", 200, "{}");

        decline_invite(&client, "!party:example.org").await.unwrap();

        let requests = mock.requests_for("/_matrix/client/v3/rooms/");
        assert_eq!(requests.len(), 2);
        assert!(requests[0].path.ends_with("/leave"), "{}", requests[0].path);
        assert!(
            requests[1].path.ends_with("/forget"),
            "{}",
            requests[1].path
        );
    }

    /// A joined room, optionally carrying room account data (the unread
    /// flag rides the sync's per-room account data).
    const JOINED_SYNC: &str = r##"{
        "next_batch": "s1",
        "rooms": {
            "join": {
                "!leave:example.org": {
                    "state": {"events": [
                        {"type": "m.room.create", "state_key": "", "sender": "@alice:example.org",
                         "content": {"creator": "@alice:example.org", "room_version": "10"},
                         "event_id": "$lc", "origin_server_ts": 1000},
                        {"type": "m.room.member", "state_key": "@alice:example.org",
                         "sender": "@alice:example.org",
                         "content": {"membership": "join"},
                         "event_id": "$lm1", "origin_server_ts": 1001}
                    ]},
                    "timeline": {"events": [], "limited": false}
                }
            }
        }
    }"##;

    async fn joined_synced_client(mock: &MockHomeserver, room_id: &str) -> matrix_sdk::Client {
        let sync = JOINED_SYNC.replace("!leave:example.org", room_id);
        mock.route(SYNC_PATH, 200, &sync);
        let client = mock_hs::signed_in_client(&mock.base_url()).await;
        client
            .sync_once(matrix_sdk::config::SyncSettings::default())
            .await
            .unwrap();
        client
    }

    #[tokio::test]
    async fn leave_room_leaves_a_joined_room() {
        let mock = MockHomeserver::start();
        let client = joined_synced_client(&mock, "!leave:example.org").await;
        mock.route(
            "/_matrix/client/v3/rooms/!leave:example.org/leave",
            200,
            "{}",
        );

        leave_room(&client, "!leave:example.org").await.unwrap();

        let requests = mock.requests_for("/_matrix/client/v3/rooms/!leave:example.org/leave");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
    }

    #[tokio::test]
    async fn leave_room_rejects_rooms_you_are_not_in() {
        let mock = MockHomeserver::start();
        let client = joined_synced_client(&mock, "!leave:example.org").await;
        mock.route(
            "/_matrix/client/v3/rooms/!leave:example.org/leave",
            200,
            "{}",
        );

        // Unknown room and a malformed ID never reach the server.
        assert!(matches!(
            leave_room(&client, "!unknown:example.org")
                .await
                .unwrap_err(),
            LeaveRoomError::NotInRoom
        ));
        assert!(matches!(
            leave_room(&client, "not-a-room-id").await.unwrap_err(),
            LeaveRoomError::NotInRoom
        ));

        leave_room(&client, "!leave:example.org").await.unwrap();
        // The store now holds the room as left; leaving again is refused.
        assert!(matches!(
            leave_room(&client, "!leave:example.org").await.unwrap_err(),
            LeaveRoomError::NotInRoom
        ));
        assert_eq!(
            mock.requests_for("/_matrix/client/v3/rooms/!leave:example.org/leave")
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn forget_room_needs_a_room_you_have_left() {
        let mock = MockHomeserver::start();
        let client = joined_synced_client(&mock, "!leave:example.org").await;
        mock.route_prefix("/_matrix/client/v3/rooms/", 200, "{}");

        // Still joined: forgetting is refused without a request.
        assert!(matches!(
            forget_room(&client, "!leave:example.org")
                .await
                .unwrap_err(),
            ForgetRoomError::NotLeft
        ));
        assert!(
            mock.requests_for("/_matrix/client/v3/rooms/!leave:example.org/forget")
                .is_empty()
        );

        leave_room(&client, "!leave:example.org").await.unwrap();
        forget_room(&client, "!leave:example.org").await.unwrap();

        let requests = mock.requests_for("/_matrix/client/v3/rooms/!leave:example.org/forget");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
    }

    #[tokio::test]
    async fn set_marked_unread_writes_the_account_data_flag() {
        let mock = MockHomeserver::start();
        let client = joined_synced_client(&mock, "!unread:example.org").await;
        let flag_path = "/_matrix/client/v3/user/@alice:example.org/rooms/!unread:example.org/account_data/m.marked_unread";
        mock.route(flag_path, 200, "{}");

        // The room carries no flag, so asking for "read" is a no-op.
        set_marked_unread(&client, "!unread:example.org", false)
            .await
            .unwrap();
        assert!(mock.requests_for(flag_path).is_empty());

        set_marked_unread(&client, "!unread:example.org", true)
            .await
            .unwrap();
        let requests = mock.requests_for(flag_path);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "PUT");
        let body: Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body, json!({"unread": true}));
    }

    #[tokio::test]
    async fn unread_operations_reject_rooms_you_have_not_joined() {
        let mock = MockHomeserver::start();
        let client = joined_synced_client(&mock, "!unread:example.org").await;

        assert!(matches!(
            set_marked_unread(&client, "!unknown:example.org", true)
                .await
                .unwrap_err(),
            UnreadError::NotJoined
        ));
    }

    /// A joined room whose account data already marks it unread, with no
    /// timeline events — the store holds no latest event to acknowledge.
    const MARKED_SYNC: &str = r##"{
        "next_batch": "s1",
        "rooms": {
            "join": {
                "!read:example.org": {
                    "state": {"events": [
                        {"type": "m.room.create", "state_key": "", "sender": "@alice:example.org",
                         "content": {"creator": "@alice:example.org", "room_version": "10"},
                         "event_id": "$rc", "origin_server_ts": 1000},
                        {"type": "m.room.member", "state_key": "@alice:example.org",
                         "sender": "@alice:example.org",
                         "content": {"membership": "join"},
                         "event_id": "$rm1", "origin_server_ts": 1001}
                    ]},
                    "timeline": {"events": [], "limited": false},
                    "account_data": {"events": [
                        {"type": "m.marked_unread", "content": {"unread": true}}
                    ]}
                }
            }
        }
    }"##;

    #[tokio::test]
    async fn clear_room_unread_clears_the_flag_and_stops_at_the_flag() {
        let mock = MockHomeserver::start();
        mock.route(SYNC_PATH, 200, MARKED_SYNC);
        let flag_path = "/_matrix/client/v3/user/@alice:example.org/rooms/!read:example.org/account_data/m.marked_unread";
        mock.route(flag_path, 200, "{}");
        mock.route_prefix(
            "/_matrix/client/v3/rooms/!read:example.org/receipt/",
            200,
            "{}",
        );
        let client = mock_hs::signed_in_client(&mock.base_url()).await;
        client
            .sync_once(matrix_sdk::config::SyncSettings::default())
            .await
            .unwrap();

        clear_room_unread(&client, "!read:example.org")
            .await
            .unwrap();

        let requests = mock.requests_for(flag_path);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "PUT");
        let body: Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body, json!({"unread": false}));
        // No timeline event means nothing to acknowledge with a receipt.
        assert!(
            mock.requests_for("/_matrix/client/v3/rooms/!read:example.org/receipt/")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn clear_room_unread_is_a_noop_when_the_flag_is_absent() {
        let mock = MockHomeserver::start();
        let client = joined_synced_client(&mock, "!quiet:example.org").await;
        mock.route_prefix("/_matrix/client/v3/rooms/", 200, "{}");

        clear_room_unread(&client, "!quiet:example.org")
            .await
            .unwrap();

        // The flag already reads "read" and the store holds no latest
        // event, so no request leaves the client.
        assert!(mock.requests_for("/_matrix/client/v3/rooms/").is_empty());
    }
}
