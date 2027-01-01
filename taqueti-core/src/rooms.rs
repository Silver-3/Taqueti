//! Room creation and joining — the `POST /_matrix/client/v3/createRoom`
//! flow element's create-room dialog drives, defaults included, plus the
//! join and public-directory flows element's spotlight covers.

use matrix_sdk::Client;
use ruma::{
    RoomOrAliasId, UInt,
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
}
