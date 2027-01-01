//! Room addresses — element's "Room Addresses" controls: the canonical
//! (main) address and the room's local directory addresses. The legacy
//! published (`alt_aliases`) tier has no taqueti counterpart, but the
//! field is carried over untouched when the canonical alias is rewritten.

use matrix_sdk::{Client, Room};
use ruma::{
    OwnedRoomAliasId, RoomAliasId, RoomId, api::client::room::aliases,
    events::room::canonical_alias::RoomCanonicalAliasEventContent,
};
use serde::Serialize;
use thiserror::Error;

/// The room's addresses as element's settings show them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RoomAliases {
    /// The canonical (main) address, if one is set.
    pub canonical: Option<String>,
    /// The room's local directory addresses on the homeserver.
    pub local: Vec<String>,
}

/// Why reading or changing a room's addresses failed.
#[derive(Debug, Error)]
pub enum RoomAliasesError {
    #[error("that room ID is not valid: {0}")]
    InvalidRoomId(String),
    #[error("that address is not valid: {0}")]
    InvalidAlias(String),
    #[error("unknown room")]
    UnknownRoom,
    #[error("you don't have permission to change this room's addresses")]
    NoPermission,
    #[error("the address change failed: {0}")]
    Server(String),
}

/// Read the room's canonical and local addresses. The canonical comes
/// from local state; the local list is the homeserver's directory.
pub async fn read_aliases(client: &Client, room_id: &str) -> Result<RoomAliases, RoomAliasesError> {
    let id = RoomId::parse(room_id)
        .map_err(|source| RoomAliasesError::InvalidRoomId(source.to_string()))?;
    let room = client.get_room(&id).ok_or(RoomAliasesError::UnknownRoom)?;
    let canonical = room.canonical_alias().map(|alias| alias.to_string());
    let response = client
        .send(aliases::v3::Request::new(id))
        .await
        .map_err(classify_aliases)?;
    let local = response
        .aliases
        .iter()
        .map(|alias| alias.to_string())
        .collect();
    Ok(RoomAliases { canonical, local })
}

/// Set the room's canonical (main) address. `None` clears it, which the
/// state event serializes as empty content — element treats a missing
/// alias the same as no canonical address.
pub async fn set_canonical_alias(
    client: &Client,
    room_id: &str,
    alias: Option<&str>,
) -> Result<(), RoomAliasesError> {
    let room = aliases_room(client, room_id).await?;
    let parsed = match alias {
        Some(value) => Some(parse_alias(value)?),
        None => None,
    };
    // Element keeps the legacy alt_aliases field when it rewrites the
    // canonical address, so carry the current ones over.
    let alt_aliases = current_alt_aliases(&room).await;
    let mut content = RoomCanonicalAliasEventContent::new();
    content.alias = parsed;
    content.alt_aliases = alt_aliases;
    room.send_state_event(content)
        .await
        .map_err(classify_aliases)?;
    Ok(())
}

/// Add a local directory address for the room.
pub async fn add_room_alias(
    client: &Client,
    room_id: &str,
    alias: &str,
) -> Result<(), RoomAliasesError> {
    let id = RoomId::parse(room_id)
        .map_err(|source| RoomAliasesError::InvalidRoomId(source.to_string()))?;
    let alias = parse_alias(alias)?;
    client
        .create_room_alias(&alias, &id)
        .await
        .map_err(classify_aliases)?;
    Ok(())
}

/// Remove a local directory address from the room. The directory
/// endpoint is keyed by the alias alone, so no room id is needed.
pub async fn remove_room_alias(client: &Client, alias: &str) -> Result<(), RoomAliasesError> {
    let alias = parse_alias(alias)?;
    client
        .remove_room_alias(&alias)
        .await
        .map_err(classify_aliases)?;
    Ok(())
}

fn parse_alias(value: &str) -> Result<OwnedRoomAliasId, RoomAliasesError> {
    RoomAliasId::parse(value).map_err(|source| RoomAliasesError::InvalidAlias(source.to_string()))
}

/// The room's current `alt_aliases`, empty when it carries no canonical
/// state event or the event is stripped/redacted.
async fn current_alt_aliases(room: &Room) -> Vec<OwnedRoomAliasId> {
    let Ok(Some(raw)) = room
        .get_state_event_static::<RoomCanonicalAliasEventContent>()
        .await
    else {
        return Vec::new();
    };
    let Ok(state) = raw.deserialize() else {
        return Vec::new();
    };
    state
        .as_sync()
        .and_then(|event| event.as_original())
        .map(|event| event.content.alt_aliases.clone())
        .unwrap_or_default()
}

fn classify_aliases<E: Into<matrix_sdk::Error>>(error: E) -> RoomAliasesError {
    let error: matrix_sdk::Error = error.into();
    let matrix_sdk::Error::Http(http) = &error else {
        return RoomAliasesError::Server(error.to_string());
    };
    // Element gates the address controls on power levels; the
    // homeserver has the final say regardless, so the send plus the 403
    // mapping covers both paths.
    let forbidden = http
        .as_client_api_error()
        .is_some_and(|api_error| api_error.status_code.as_u16() == 403);
    if forbidden {
        return RoomAliasesError::NoPermission;
    }
    RoomAliasesError::Server(error.to_string())
}

async fn aliases_room(client: &Client, room_id: &str) -> Result<Room, RoomAliasesError> {
    let id = RoomId::parse(room_id)
        .map_err(|source| RoomAliasesError::InvalidRoomId(source.to_string()))?;
    client.get_room(&id).ok_or(RoomAliasesError::UnknownRoom)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_hs::{self, MockHomeserver};
    use serde_json::Value;

    const SYNC_PATH: &str = "/_matrix/client/v3/sync";
    const ROOM: &str = "!general:example.org";
    const ROOM_STATE: &str = "/_matrix/client/v3/rooms/!general:example.org/state/";
    const LOCAL_ALIASES_PATH: &str = "/_matrix/client/v3/rooms/!general:example.org/aliases";

    /// "!general:example.org" carrying a canonical address event.
    const ALIASES_SYNC: &str = r##"{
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
                        {"type": "m.room.canonical_alias", "state_key": "", "sender": "@alice:example.org",
                         "content": {"alias": "#general:example.org", "alt_aliases": ["#old:example.org"]},
                         "event_id": "$ca", "origin_server_ts": 3}
                    ]},
                    "timeline": {"events": [], "limited": false}
                }
            },
            "invite": {}
        }
    }"##;

    async fn synced_client(mock: &MockHomeserver) -> matrix_sdk::Client {
        mock.route(SYNC_PATH, 200, ALIASES_SYNC);
        let client = mock_hs::signed_in_client(&mock.base_url()).await;
        client
            .sync_once(matrix_sdk::config::SyncSettings::default())
            .await
            .unwrap();
        client
    }

    fn route_local_aliases(mock: &MockHomeserver, body: &str) {
        mock.route(LOCAL_ALIASES_PATH, 200, body);
    }

    #[tokio::test]
    async fn read_aliases_returns_the_canonical_and_local_addresses() {
        let mock = MockHomeserver::start();
        let client = synced_client(&mock).await;
        route_local_aliases(
            &mock,
            r##"{"aliases":["#general:example.org","#chat:example.org"]}"##,
        );

        let aliases = read_aliases(&client, ROOM).await.unwrap();
        assert_eq!(aliases.canonical.as_deref(), Some("#general:example.org"));
        assert_eq!(
            aliases.local,
            vec!["#general:example.org", "#chat:example.org"]
        );
    }

    #[tokio::test]
    async fn set_canonical_alias_sends_the_event_and_keeps_alt_aliases() {
        let mock = MockHomeserver::start();
        let client = synced_client(&mock).await;
        mock.route(
            &format!("{ROOM_STATE}m.room.canonical_alias/"),
            200,
            r#"{"event_id":"$x"}"#,
        );

        set_canonical_alias(&client, ROOM, Some("#new:example.org"))
            .await
            .unwrap();

        let requests = mock.requests_for(ROOM_STATE);
        assert_eq!(requests.len(), 1);
        let body: Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body["alias"], "#new:example.org");
        // The legacy alt_aliases ride along untouched.
        assert_eq!(body["alt_aliases"], serde_json::json!(["#old:example.org"]));
    }

    #[tokio::test]
    async fn set_canonical_alias_clears_with_empty_content() {
        let mock = MockHomeserver::start();
        let client = synced_client(&mock).await;
        mock.route(
            &format!("{ROOM_STATE}m.room.canonical_alias/"),
            200,
            r#"{"event_id":"$x"}"#,
        );

        set_canonical_alias(&client, ROOM, None).await.unwrap();

        let requests = mock.requests_for(ROOM_STATE);
        assert_eq!(requests.len(), 1);
        // A cleared canonical serializes without an alias key.
        let body: Value = serde_json::from_str(&requests[0].body).unwrap();
        assert!(body.get("alias").is_none(), "{}", requests[0].body);
    }

    #[tokio::test]
    async fn a_forbidden_send_maps_to_no_permission() {
        let mock = MockHomeserver::start();
        let client = synced_client(&mock).await;
        mock.route(
            &format!("{ROOM_STATE}m.room.canonical_alias/"),
            403,
            r#"{"errcode":"M_FORBIDDEN","error":"You don't have permission"}"#,
        );

        let err = set_canonical_alias(&client, ROOM, Some("#nope:example.org"))
            .await
            .unwrap_err();
        assert!(matches!(err, RoomAliasesError::NoPermission), "{err:?}");
    }

    #[tokio::test]
    async fn bad_room_and_alias_are_rejected() {
        let mock = MockHomeserver::start();
        let client = synced_client(&mock).await;

        assert!(matches!(
            read_aliases(&client, "!unknown:example.org")
                .await
                .unwrap_err(),
            RoomAliasesError::UnknownRoom
        ));
        assert!(matches!(
            add_room_alias(&client, ROOM, "not-an-alias")
                .await
                .unwrap_err(),
            RoomAliasesError::InvalidAlias(_)
        ));
        assert!(matches!(
            remove_room_alias(&client, "not-an-alias")
                .await
                .unwrap_err(),
            RoomAliasesError::InvalidAlias(_)
        ));
    }
}
