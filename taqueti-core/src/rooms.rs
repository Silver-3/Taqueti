//! Room creation — the `POST /_matrix/client/v3/createRoom` flow element's
//! create-room dialog drives, defaults included.

use matrix_sdk::Client;
use ruma::{
    api::client::room::{
        Visibility,
        create_room::v3::{Request as CreateRoomRequest, RoomPreset},
    },
    events::AnyInitialStateEvent,
    serde::Raw,
};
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
}
