//! Room settings — the profile controls (name, topic, avatar) and the
//! security choices (history visibility, guest access) from element's
//! room-settings dialog.

use matrix_sdk::{Client, Room};
use ruma::{
    RoomId,
    events::room::{
        avatar::RoomAvatarEventContent,
        guest_access::{GuestAccess, RoomGuestAccessEventContent},
        history_visibility::{HistoryVisibility, RoomHistoryVisibilityEventContent},
        name::RoomNameEventContent,
        topic::RoomTopicEventContent,
    },
};
use serde::Serialize;
use thiserror::Error;

/// The room's settings as element's dialog shows them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RoomSettings {
    pub name: Option<String>,
    pub topic: Option<String>,
    pub avatar_url: Option<String>,
    /// One of element's radio values: invited, joined, shared,
    /// world_readable.
    pub history_visibility: String,
    /// Element's "Enable guest access" toggle: true is `can_join`.
    pub guest_access: bool,
}

/// Why reading or changing a room's settings failed.
#[derive(Debug, Error)]
pub enum RoomSettingsError {
    #[error("that room ID is not valid: {0}")]
    InvalidRoomId(String),
    #[error("unknown room")]
    UnknownRoom,
    #[error("you don't have permission to change this room's settings")]
    NoPermission,
    #[error("that value is not one of the allowed settings: {0}")]
    InvalidValue(String),
    #[error("the room settings change failed: {0}")]
    Server(String),
}

/// Read the room's current settings. Missing state events fall back to
/// the defaults element's security tab pulls from: shared history,
/// guests forbidden.
pub async fn read_settings(
    client: &Client,
    room_id: &str,
) -> Result<RoomSettings, RoomSettingsError> {
    let room = settings_room(client, room_id).await?;
    let history = room
        .get_state_event_static::<RoomHistoryVisibilityEventContent>()
        .await
        .map_err(|source| RoomSettingsError::Server(source.to_string()))?;
    let guest = room
        .get_state_event_static::<RoomGuestAccessEventContent>()
        .await
        .map_err(|source| RoomSettingsError::Server(source.to_string()))?;

    // A joined room's state event deserializes to its original content;
    // a stripped (invited) or redacted event carries nothing to read, so
    // element's defaults stand: shared history, guests forbidden.
    let history_visibility = history
        .and_then(|raw| raw.deserialize().ok())
        .and_then(|state| {
            state
                .as_sync()
                .and_then(|event| event.as_original())
                .map(|event| event.content.history_visibility.clone())
        })
        .map(|visibility| history_to_str(&visibility).to_string())
        .unwrap_or_else(|| "shared".to_string());
    let guest_access = guest
        .and_then(|raw| raw.deserialize().ok())
        .and_then(|state| {
            state
                .as_sync()
                .and_then(|event| event.as_original())
                .map(|event| event.content.guest_access.clone())
        })
        .is_some_and(|access| matches!(access, GuestAccess::CanJoin));

    Ok(RoomSettings {
        name: room.name(),
        topic: room.topic(),
        avatar_url: room.avatar_url().map(|url| url.to_string()),
        history_visibility,
        guest_access,
    })
}

/// Set the room name — element trims it before sending.
pub async fn set_room_name(
    client: &Client,
    room_id: &str,
    name: &str,
) -> Result<(), RoomSettingsError> {
    let room = settings_room(client, room_id).await?;
    room.send_state_event(RoomNameEventContent::new(name.trim().to_owned()))
        .await
        .map_err(classify_settings)?;
    Ok(())
}

/// Set the room topic. Element deliberately sends an empty string for an
/// empty topic — the homeserver still requires a string here.
pub async fn set_room_topic(
    client: &Client,
    room_id: &str,
    topic: &str,
) -> Result<(), RoomSettingsError> {
    let room = settings_room(client, room_id).await?;
    room.send_state_event(RoomTopicEventContent::new(topic.to_owned()))
        .await
        .map_err(classify_settings)?;
    Ok(())
}

/// Upload an image and set it as the room avatar. Element uploads room
/// avatars unencrypted even in encrypted rooms — an avatar is public
/// state, not message content.
pub async fn set_room_avatar(
    client: &Client,
    room_id: &str,
    filename: &str,
    data: Vec<u8>,
) -> Result<(), RoomSettingsError> {
    let room = settings_room(client, room_id).await?;
    let mimetype = mime_guess::from_path(filename).first_or_octet_stream();
    let response = client
        .media()
        .upload(&mimetype, data, None)
        .await
        .map_err(classify_settings)?;
    let mut content = RoomAvatarEventContent::new();
    content.url = Some(response.content_uri);
    room.send_state_event(content)
        .await
        .map_err(classify_settings)?;
    Ok(())
}

/// Remove the room avatar.
pub async fn remove_room_avatar(client: &Client, room_id: &str) -> Result<(), RoomSettingsError> {
    let room = settings_room(client, room_id).await?;
    // Element clears the avatar by sending empty content; the typed
    // content would serialize a null url instead of `{}`.
    room.send_state_event_raw("m.room.avatar", "", serde_json::json!({}))
        .await
        .map_err(classify_settings)?;
    Ok(())
}

/// Set who can read the room's history — element's "Who can read
/// history?" radio. Changes only affect messages sent afterwards.
pub async fn set_history_visibility(
    client: &Client,
    room_id: &str,
    visibility: &str,
) -> Result<(), RoomSettingsError> {
    let room = settings_room(client, room_id).await?;
    let visibility = parse_history_visibility(visibility)?;
    room.send_state_event(RoomHistoryVisibilityEventContent::new(visibility))
        .await
        .map_err(classify_settings)?;
    Ok(())
}

/// Enable or disable guest access — element's "Enable guest access"
/// toggle.
pub async fn set_guest_access(
    client: &Client,
    room_id: &str,
    allowed: bool,
) -> Result<(), RoomSettingsError> {
    let room = settings_room(client, room_id).await?;
    let access = if allowed {
        GuestAccess::CanJoin
    } else {
        GuestAccess::Forbidden
    };
    room.send_state_event(RoomGuestAccessEventContent::new(access))
        .await
        .map_err(classify_settings)?;
    Ok(())
}

fn history_to_str(visibility: &HistoryVisibility) -> &'static str {
    match visibility {
        HistoryVisibility::Invited => "invited",
        HistoryVisibility::Joined => "joined",
        HistoryVisibility::Shared => "shared",
        HistoryVisibility::WorldReadable => "world_readable",
        // A server-sent custom value; element falls back to its default.
        _ => "shared",
    }
}

fn parse_history_visibility(value: &str) -> Result<HistoryVisibility, RoomSettingsError> {
    match value {
        "invited" => Ok(HistoryVisibility::Invited),
        "joined" => Ok(HistoryVisibility::Joined),
        "shared" => Ok(HistoryVisibility::Shared),
        "world_readable" => Ok(HistoryVisibility::WorldReadable),
        other => Err(RoomSettingsError::InvalidValue(other.to_string())),
    }
}

fn classify_settings(error: matrix_sdk::Error) -> RoomSettingsError {
    let matrix_sdk::Error::Http(http) = &error else {
        return RoomSettingsError::Server(error.to_string());
    };
    // Element gates its settings controls on power levels; the
    // homeserver has the final say regardless, so the send plus the 403
    // mapping covers both paths.
    let forbidden = http
        .as_client_api_error()
        .is_some_and(|api_error| api_error.status_code.as_u16() == 403);
    if forbidden {
        return RoomSettingsError::NoPermission;
    }
    RoomSettingsError::Server(error.to_string())
}

async fn settings_room(client: &Client, room_id: &str) -> Result<Room, RoomSettingsError> {
    let id = RoomId::parse(room_id)
        .map_err(|source| RoomSettingsError::InvalidRoomId(source.to_string()))?;
    client.get_room(&id).ok_or(RoomSettingsError::UnknownRoom)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_hs::{self, MockHomeserver};
    use serde_json::Value;

    const SYNC_PATH: &str = "/_matrix/client/v3/sync";
    const ROOM_STATE: &str = "/_matrix/client/v3/rooms/!general:example.org/state/";
    const MEDIA_CONFIG_PATH: &str = "/_matrix/client/v1/media/config";
    const MEDIA_UPLOAD_PATH: &str = "/_matrix/media/v3/upload";

    /// "!general:example.org" with a full profile and security state.
    const SETTINGS_SYNC: &str = r#"{
        "next_batch": "s1",
        "rooms": {
            "join": {
                "!general:example.org": {
                    "state": { "events": [
                        {"type": "m.room.create", "state_key": "", "sender": "@alice:example.org",
                         "content": {"creator": "@alice:example.org", "room_version": "10"},
                         "event_id": "$c", "origin_server_ts": 1},
                        {"type": "m.room.member", "state_key": "@alice:example.org",
                         "sender": "@alice:example.org",
                         "content": {"membership": "join"},
                         "event_id": "$ma", "origin_server_ts": 2},
                        {"type": "m.room.name", "state_key": "", "sender": "@alice:example.org",
                         "content": {"name": "General"},
                         "event_id": "$n", "origin_server_ts": 3},
                        {"type": "m.room.topic", "state_key": "", "sender": "@alice:example.org",
                         "content": {"topic": "Talk about anything"},
                         "event_id": "$t", "origin_server_ts": 4},
                        {"type": "m.room.avatar", "state_key": "", "sender": "@alice:example.org",
                         "content": {"url": "mxc://example.org/avatar1"},
                         "event_id": "$av", "origin_server_ts": 5},
                        {"type": "m.room.history_visibility", "state_key": "", "sender": "@alice:example.org",
                         "content": {"history_visibility": "shared"},
                         "event_id": "$hv", "origin_server_ts": 6},
                        {"type": "m.room.guest_access", "state_key": "", "sender": "@alice:example.org",
                         "content": {"guest_access": "can_join"},
                         "event_id": "$ga", "origin_server_ts": 7}
                    ]},
                    "timeline": {"events": [], "limited": false}
                }
            },
            "invite": {}
        }
    }"#;

    async fn synced_client(mock: &MockHomeserver) -> matrix_sdk::Client {
        mock.route(SYNC_PATH, 200, SETTINGS_SYNC);
        let client = mock_hs::signed_in_client(&mock.base_url()).await;
        client
            .sync_once(matrix_sdk::config::SyncSettings::default())
            .await
            .unwrap();
        client
    }

    fn route_state(mock: &MockHomeserver, event_type: &str) {
        mock.route(
            &format!("{ROOM_STATE}{event_type}/"),
            200,
            r#"{"event_id":"$x"}"#,
        );
    }

    #[tokio::test]
    async fn read_settings_returns_the_current_profile_and_security() {
        let mock = MockHomeserver::start();
        let client = synced_client(&mock).await;

        let settings = read_settings(&client, "!general:example.org")
            .await
            .unwrap();
        assert_eq!(settings.name.as_deref(), Some("General"));
        assert_eq!(settings.topic.as_deref(), Some("Talk about anything"));
        assert_eq!(
            settings.avatar_url.as_deref(),
            Some("mxc://example.org/avatar1")
        );
        assert_eq!(settings.history_visibility, "shared");
        assert!(settings.guest_access);
    }

    #[tokio::test]
    async fn set_room_name_trims_before_sending() {
        let mock = MockHomeserver::start();
        let client = synced_client(&mock).await;
        route_state(&mock, "m.room.name");

        set_room_name(&client, "!general:example.org", "  New Name  ")
            .await
            .unwrap();

        let requests = mock.requests_for(ROOM_STATE);
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0].path.ends_with("/state/m.room.name/"),
            "{}",
            requests[0].path
        );
        let body: Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body["name"], "New Name");
    }

    #[tokio::test]
    async fn set_room_topic_sends_even_an_empty_string() {
        let mock = MockHomeserver::start();
        let client = synced_client(&mock).await;
        route_state(&mock, "m.room.topic");

        set_room_topic(&client, "!general:example.org", "")
            .await
            .unwrap();

        let requests = mock.requests_for(ROOM_STATE);
        assert_eq!(requests.len(), 1);
        let body: Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body["topic"], "");
    }

    #[tokio::test]
    async fn set_history_visibility_sends_the_choice() {
        let mock = MockHomeserver::start();
        let client = synced_client(&mock).await;
        route_state(&mock, "m.room.history_visibility");

        set_history_visibility(&client, "!general:example.org", "world_readable")
            .await
            .unwrap();

        let requests = mock.requests_for(ROOM_STATE);
        assert_eq!(requests.len(), 1);
        let body: Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body["history_visibility"], "world_readable");
    }

    #[tokio::test]
    async fn set_guest_access_maps_the_toggle() {
        let mock = MockHomeserver::start();
        let client = synced_client(&mock).await;
        route_state(&mock, "m.room.guest_access");

        set_guest_access(&client, "!general:example.org", false)
            .await
            .unwrap();

        let requests = mock.requests_for(ROOM_STATE);
        assert_eq!(requests.len(), 1);
        let body: Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body["guest_access"], "forbidden");
    }

    #[tokio::test]
    async fn set_room_avatar_uploads_then_sends_the_mxc_url() {
        let mock = MockHomeserver::start();
        let client = synced_client(&mock).await;
        mock.route(MEDIA_CONFIG_PATH, 200, r#"{"m.upload.size":10485760}"#);
        mock.route(
            MEDIA_UPLOAD_PATH,
            200,
            r#"{"content_uri":"mxc://example.org/newavatar"}"#,
        );
        route_state(&mock, "m.room.avatar");

        set_room_avatar(&client, "!general:example.org", "face.png", vec![1, 2, 3])
            .await
            .unwrap();

        let requests = mock.requests_for(ROOM_STATE);
        assert_eq!(requests.len(), 1);
        let body: Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body["url"], "mxc://example.org/newavatar");
    }

    #[tokio::test]
    async fn remove_room_avatar_sends_empty_content() {
        let mock = MockHomeserver::start();
        let client = synced_client(&mock).await;
        route_state(&mock, "m.room.avatar");

        remove_room_avatar(&client, "!general:example.org")
            .await
            .unwrap();

        let requests = mock.requests_for(ROOM_STATE);
        assert_eq!(requests.len(), 1);
        let body: Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body, serde_json::json!({}));
    }

    #[tokio::test]
    async fn a_forbidden_send_maps_to_no_permission() {
        let mock = MockHomeserver::start();
        let client = synced_client(&mock).await;
        mock.route(
            &format!("{ROOM_STATE}m.room.name/"),
            403,
            r#"{"errcode":"M_FORBIDDEN","error":"You don't have permission"}"#,
        );

        let err = set_room_name(&client, "!general:example.org", "Nope")
            .await
            .unwrap_err();
        assert!(matches!(err, RoomSettingsError::NoPermission), "{err:?}");
    }

    #[tokio::test]
    async fn bad_room_and_value_are_rejected() {
        let mock = MockHomeserver::start();
        let client = synced_client(&mock).await;

        assert!(matches!(
            read_settings(&client, "!unknown:example.org")
                .await
                .unwrap_err(),
            RoomSettingsError::UnknownRoom
        ));
        assert!(matches!(
            set_history_visibility(&client, "!general:example.org", "nonsense")
                .await
                .unwrap_err(),
            RoomSettingsError::InvalidValue(_)
        ));
    }
}
