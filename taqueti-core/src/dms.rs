//! Direct messages: element's reuse-or-create flow, which keeps the
//! `m.direct` account data current.

use matrix_sdk::Client;
use ruma::{
    UserId,
    api::client::room::create_room::v3::{Request as CreateRoomRequest, RoomPreset},
    events::AnyInitialStateEvent,
    serde::Raw,
};
use serde_json::{Value, json};

/// Start a DM with the given user, reusing the existing DM room when
/// there is one — element shows no dialog for this. The SDK's
/// `create_room` writes the `m.direct` account data itself when the
/// request is `is_direct` with an invite; the room list flips the room's
/// DM flag on the next sync once the account data lands.
pub async fn start_dm(client: &Client, user_id: &str) -> Result<String, DmError> {
    let uid =
        UserId::parse(user_id).map_err(|source| DmError::InvalidUserId(source.to_string()))?;

    // Reuse the existing DM room. Element's finder is looser — it also
    // counts two-person rooms missing from `m.direct` — but the account
    // data is the canonical marker, and taqueti's DMs always carry it.
    if let Some(room) = client.get_dm_room(&uid) {
        return Ok(room.room_id().to_string());
    }

    // Element's DM defaults: the trusted-private preset with private
    // visibility, the other user invited, guests allowed, invited
    // history, and encryption. Element checks device keys before
    // deciding on encryption; taqueti encrypts DMs the way its room
    // dialog defaults to.
    let mut request = CreateRoomRequest::new();
    request.preset = Some(RoomPreset::TrustedPrivateChat);
    request.invite = vec![uid.to_owned()];
    request.is_direct = true;
    request.initial_state = vec![
        raw_event(json!({
            "type": "m.room.guest_access",
            "state_key": "",
            "content": {"guest_access": "can_join"},
        })),
        raw_event(json!({
            "type": "m.room.encryption",
            "state_key": "",
            "content": {"algorithm": "m.megolm.v1.aes-sha2"},
        })),
        raw_event(json!({
            "type": "m.room.history_visibility",
            "state_key": "",
            "content": {"history_visibility": "invited"},
        })),
    ];

    let room = client
        .create_room(request)
        .await
        .map_err(|source| DmError::Server(source.to_string()))?;
    Ok(room.room_id().to_string())
}

/// Why starting a DM failed.
#[derive(Debug, thiserror::Error)]
pub enum DmError {
    #[error("that user ID is not valid: {0}")]
    InvalidUserId(String),
    #[error("the server could not create the DM room: {0}")]
    Server(String),
}

fn raw_event(event: Value) -> Raw<AnyInitialStateEvent> {
    Raw::from_json_string(event.to_string()).expect("initial state event serializes")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_hs::{MockHomeserver, signed_in_client};
    use matrix_sdk::config::SyncSettings;

    const CREATE_PATH: &str = "/_matrix/client/v3/createRoom";
    const DIRECT_PATH: &str = "/_matrix/client/v3/user/@alice:example.org/account_data/m.direct";

    /// The one createRoom request the mock saw, parsed.
    fn create_request_body(mock: &MockHomeserver) -> Value {
        let requests = mock.requests_for(CREATE_PATH);
        assert_eq!(requests.len(), 1);
        serde_json::from_str(&requests[0].body).expect("JSON request body")
    }

    #[tokio::test]
    async fn start_dm_creates_the_room_and_marks_it_direct() {
        let mock = MockHomeserver::start();
        mock.route(CREATE_PATH, 200, r#"{"room_id":"!dm:example.org"}"#);
        // The first DM: no `m.direct` on the server yet, so the fetch
        // 404s and the SDK writes a fresh one. mark_as_dm fetches
        // before it writes, so the sequence runs GET → PUT.
        mock.route_sequence(
            DIRECT_PATH,
            vec![
                (
                    404,
                    r#"{"errcode":"M_NOT_FOUND","error":"not found"}"#.to_string(),
                ),
                (200, "{}".to_string()),
            ],
        );
        let client = signed_in_client(&mock.base_url()).await;

        let room_id = start_dm(&client, "@bob:example.org").await.unwrap();
        assert_eq!(room_id, "!dm:example.org");

        let body = create_request_body(&mock);
        assert_eq!(body["preset"], "trusted_private_chat");
        assert_eq!(body["is_direct"], true);
        assert_eq!(body["invite"], serde_json::json!(["@bob:example.org"]));
        // Private visibility is the request's default and rides only
        // when it differs.
        assert!(body["visibility"].is_null());

        let types: Vec<String> = body["initial_state"]
            .as_array()
            .expect("initial_state array")
            .iter()
            .map(|event| event["type"].as_str().expect("event type").to_string())
            .collect();
        assert!(types.contains(&"m.room.encryption".to_string()));
        assert!(types.contains(&"m.room.guest_access".to_string()));
        assert!(types.contains(&"m.room.history_visibility".to_string()));

        // The SDK's automatic DM marking appended the room to `m.direct`.
        let writes = mock.requests_for(DIRECT_PATH);
        let put = writes
            .iter()
            .find(|request| request.method == "PUT")
            .expect("m.direct write");
        let content: Value = serde_json::from_str(&put.body).unwrap();
        assert_eq!(
            content,
            serde_json::json!({"@bob:example.org": ["!dm:example.org"]})
        );
    }

    #[tokio::test]
    async fn start_dm_reuses_the_existing_room() {
        let mock = MockHomeserver::start();
        // A joined room `m.direct` already marks as the DM with Bob.
        let sync = r##"{
            "next_batch": "s1",
            "rooms": {
                "join": {
                    "!dm:example.org": {
                        "state": {"events": [
                            {"type": "m.room.create", "state_key": "", "sender": "@bob:example.org",
                             "content": {"creator": "@bob:example.org", "room_version": "10"},
                             "event_id": "$dc", "origin_server_ts": 2000},
                            {"type": "m.room.member", "state_key": "@alice:example.org",
                             "sender": "@alice:example.org",
                             "content": {"membership": "join"},
                             "event_id": "$dm1", "origin_server_ts": 2001},
                            {"type": "m.room.member", "state_key": "@bob:example.org",
                             "sender": "@bob:example.org",
                             "content": {"membership": "join", "displayname": "Bob"},
                             "event_id": "$dm2", "origin_server_ts": 2002}
                        ]},
                        "timeline": {"events": [], "limited": false}
                    }
                }
            },
            "account_data": {"events": [
                {"type": "m.direct", "content": {"@bob:example.org": ["!dm:example.org"]}}
            ]}
        }"##;
        mock.route("/_matrix/client/v3/sync", 200, sync);
        let client = signed_in_client(&mock.base_url()).await;
        client.sync_once(SyncSettings::default()).await.unwrap();

        let room_id = start_dm(&client, "@bob:example.org").await.unwrap();
        assert_eq!(room_id, "!dm:example.org");
        // Reuse means no creation and no account-data write.
        assert!(mock.requests_for(CREATE_PATH).is_empty());
        assert!(mock.requests_for(DIRECT_PATH).is_empty());
    }

    #[tokio::test]
    async fn start_dm_rejects_an_invalid_user_id() {
        let mock = MockHomeserver::start();
        let client = signed_in_client(&mock.base_url()).await;

        assert!(matches!(
            start_dm(&client, "not-a-user-id").await.unwrap_err(),
            DmError::InvalidUserId(_)
        ));
        assert!(mock.requests_for(CREATE_PATH).is_empty());
    }
}
