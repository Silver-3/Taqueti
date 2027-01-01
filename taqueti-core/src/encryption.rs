//! The account's cross-signing identity — the master, self-signing, and
//! user-signing keys that let the user's devices verify one another — and
//! bootstrapping it, plus enabling encryption in existing rooms.
//!
//! Mirrors element-web's `createCrossSigning`: the keys are created locally
//! and uploaded, and the homeserver usually demands interactive auth for the
//! signing-key upload, so the first attempt goes out unauthenticated and is
//! retried with the account password. Bootstrapping also self-verifies the
//! account — the signature chain is created and trusted in the same step.

use matrix_sdk::Client;
use ruma::{
    EventEncryptionAlgorithm, RoomId,
    api::client::uiaa::{AuthData, MatrixUserIdentifier, Password, UserIdentifier},
    events::room::encryption::RoomEncryptionEventContent,
};
use thiserror::Error;

/// Create the account's cross-signing keys, if it does not have them yet.
///
/// An account that already bootstrapped cross-signing is left untouched: the
/// SDK only creates keys when the user never did. Homeservers almost always
/// require interactive auth for the signing-key upload: the first attempt
/// comes back 401 with the flows it accepts, and this retries with the account
/// password. A second 401 means the password did not satisfy the server.
///
/// Only the password stage is handled — a server demanding captcha or email
/// is beyond what Taqueti asks for now.
pub async fn bootstrap_cross_signing(
    client: &Client,
    password: &str,
) -> Result<(), CrossSigningError> {
    let user = client.user_id().ok_or(CrossSigningError::NotLoggedIn)?;

    match client
        .encryption()
        .bootstrap_cross_signing_if_needed(None)
        .await
    {
        Ok(()) => Ok(()),
        Err(error) => match error.as_uiaa_response() {
            Some(info) => {
                let mut auth = Password::new(
                    UserIdentifier::Matrix(MatrixUserIdentifier::new(user.as_str().to_owned())),
                    password.to_owned(),
                );
                auth.session = info.session.clone();

                // Retry directly rather than through `..._if_needed`: the
                // existence check already ran, and re-running it would only
                // repeat the key query.
                client
                    .encryption()
                    .bootstrap_cross_signing(Some(AuthData::Password(auth)))
                    .await
                    .map_err(|rejected| match rejected.as_uiaa_response() {
                        // The server asked again: the password was wrong.
                        Some(_) => CrossSigningError::IncorrectPassword,
                        None => CrossSigningError::from_sdk(&rejected),
                    })?;
                Ok(())
            }
            None => Err(CrossSigningError::from_sdk(&error)),
        },
    }
}

#[derive(Debug, Error)]
pub enum CrossSigningError {
    #[error("the client is not signed in")]
    NotLoggedIn,
    #[error("incorrect password")]
    IncorrectPassword,
    #[error("could not reach the homeserver: {0}")]
    Unreachable(String),
    #[error("cross-signing setup failed: {0}")]
    Server(String),
}

impl CrossSigningError {
    fn from_sdk(error: &matrix_sdk::Error) -> Self {
        match error {
            matrix_sdk::Error::Http(http) => Self::from_http(http),
            _ => Self::Server(error.to_string()),
        }
    }

    fn from_http(error: &matrix_sdk::HttpError) -> Self {
        match error {
            // The lazy versions probe caches its failure; look through it
            // so a transport error still counts as unreachable.
            matrix_sdk::HttpError::Cached(inner) => Self::from_http(inner),
            matrix_sdk::HttpError::Reqwest(_) => Self::Unreachable(error.to_string()),
            _ => Self::Server(error.to_string()),
        }
    }
}

/// Enable encryption in an existing room: the `m.room.encryption` state
/// event with the Megolm algorithm — what element's room security settings
/// send when the user confirms. The switch is irreversible and
/// forward-only — only events sent after it get encrypted — so the UI
/// confirms with element's wording before calling this.
pub async fn enable_encryption(
    client: &Client,
    room_id: &str,
) -> Result<(), EnableEncryptionError> {
    let room_id = RoomId::parse(room_id)
        .map_err(|source| EnableEncryptionError::InvalidRoomId(source.to_string()))?;
    let room = client
        .get_room(&room_id)
        .ok_or(EnableEncryptionError::UnknownRoom)?;
    // Element gates its settings toggle on power levels; the homeserver
    // has the final say regardless, so the send plus the 403 mapping
    // covers both paths.
    match room
        .send_state_event(RoomEncryptionEventContent::new(
            EventEncryptionAlgorithm::MegolmV1AesSha2,
        ))
        .await
    {
        Ok(_) => Ok(()),
        Err(error) => Err(classify_enable_error(&error)),
    }
}

fn classify_enable_error(error: &matrix_sdk::Error) -> EnableEncryptionError {
    let matrix_sdk::Error::Http(http) = error else {
        return EnableEncryptionError::Server(error.to_string());
    };
    let forbidden = http
        .as_client_api_error()
        .is_some_and(|api_error| api_error.status_code.as_u16() == 403);
    if forbidden {
        return EnableEncryptionError::NoPermission;
    }
    EnableEncryptionError::Server(error.to_string())
}

/// Why enabling encryption in an existing room failed.
#[derive(Debug, Error)]
pub enum EnableEncryptionError {
    #[error("that room ID is not valid: {0}")]
    InvalidRoomId(String),
    #[error("unknown room")]
    UnknownRoom,
    #[error("you don't have permission to enable encryption in this room")]
    NoPermission,
    #[error("enabling encryption failed: {0}")]
    Server(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_hs::{self, MockHomeserver};

    const UIA_PASSWORD: &str = r#"{"session":"uiaa-1","flows":[{"stages":["m.login.password"]}]}"#;
    const KEYS_UPLOAD_OK: &str = r#"{"one_time_key_counts":{}}"#;
    const KEYS_QUERY_EMPTY: &str = r#"{"device_keys":{},"master_keys":{}}"#;

    /// Routes the homeserver side of a cross-signing bootstrap: an empty key
    /// query (so the account has no identity yet and bootstrap is needed), a
    /// device-key upload, and succeed-everything answers for the two signing
    /// uploads. Tests that exercise interactive auth sequence the device
    /// signing-key upload (`/keys/device_signing/upload`) themselves.
    fn bootstrap_mock() -> MockHomeserver {
        let mock = MockHomeserver::start();
        mock.route("/_matrix/client/v3/keys/query", 200, KEYS_QUERY_EMPTY);
        mock.route("/_matrix/client/v3/keys/upload", 200, KEYS_UPLOAD_OK);
        mock.route("/_matrix/client/v3/keys/device_signing/upload", 200, "{}");
        mock.route("/_matrix/client/v3/keys/signatures/upload", 200, "{}");
        mock
    }

    #[tokio::test]
    async fn bootstrap_cross_signing_completes_the_password_uia_flow() {
        let mock = bootstrap_mock();
        // The device signing-key upload is the interactive-auth step: the
        // first attempt (no auth) is rejected, the password retry succeeds.
        mock.route_sequence(
            "/_matrix/client/v3/keys/device_signing/upload",
            vec![(401, UIA_PASSWORD.to_string()), (200, "{}".to_string())],
        );
        let client = mock_hs::signed_in_client(&mock.base_url()).await;

        bootstrap_cross_signing(&client, "w0rdpass").await.unwrap();

        let uploads = mock.requests_for("/_matrix/client/v3/keys/device_signing/upload");
        assert_eq!(
            uploads.len(),
            2,
            "{:?}",
            uploads.iter().map(|r| &r.body).collect::<Vec<_>>()
        );
        // The retry carried the password and the UIA session the server handed out.
        assert!(uploads[1].body.contains("w0rdpass"), "{}", uploads[1].body);
        assert!(uploads[1].body.contains("uiaa-1"), "{}", uploads[1].body);
    }

    #[tokio::test]
    async fn bootstrap_cross_signing_rejects_a_wrong_password() {
        let mock = bootstrap_mock();
        mock.route_sequence(
            "/_matrix/client/v3/keys/device_signing/upload",
            vec![
                (401, UIA_PASSWORD.to_string()),
                (
                    401,
                    r#"{"session":"uiaa-1","flows":[{"stages":["m.login.password"]}],"errcode":"M_FORBIDDEN","error":"Incorrect password"}"#
                        .to_string(),
                ),
            ],
        );
        let client = mock_hs::signed_in_client(&mock.base_url()).await;

        let err = bootstrap_cross_signing(&client, "wrong").await.unwrap_err();
        assert!(
            matches!(err, CrossSigningError::IncorrectPassword),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn bootstrap_cross_signing_reports_an_unreachable_homeserver() {
        let client = mock_hs::signed_in_client("http://127.0.0.1:1").await;

        let err = bootstrap_cross_signing(&client, "w0rdpass")
            .await
            .unwrap_err();
        assert!(matches!(err, CrossSigningError::Unreachable(_)), "{err:?}");
    }

    #[tokio::test]
    async fn bootstrap_cross_signing_requires_a_signed_in_client() {
        let mock = MockHomeserver::start();
        // A bare client with no restored session has no user id.
        let client = matrix_sdk::Client::builder()
            .homeserver_url(mock.base_url())
            .build()
            .await
            .unwrap();

        let err = bootstrap_cross_signing(&client, "w0rdpass")
            .await
            .unwrap_err();
        assert!(matches!(err, CrossSigningError::NotLoggedIn), "{err:?}");
    }

    /// A joined plaintext room — the target of the enable-encryption flow.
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
                         "event_id": "$ma", "origin_server_ts": 1001}
                    ]},
                    "timeline": {"events": [], "limited": false},
                    "unread_notifications": {"highlight_count": 0, "notification_count": 0}
                }
            }
        }
    }"#;

    /// Sync the fixture room into the client's store.
    async fn synced_plaintext_room(mock: &MockHomeserver) -> matrix_sdk::Client {
        mock.route("/_matrix/client/v3/sync", 200, ROOM_SYNC);
        let client = mock_hs::signed_in_client(&mock.base_url()).await;
        client
            .sync_once(matrix_sdk::config::SyncSettings::default())
            .await
            .unwrap();
        client
    }

    #[tokio::test]
    async fn enable_encryption_sends_the_megolm_state_event() {
        let mock = MockHomeserver::start();
        let client = synced_plaintext_room(&mock).await;
        mock.route(
            "/_matrix/client/v3/rooms/!general:example.org/state/m.room.encryption/",
            200,
            r#"{"event_id":"$enc1"}"#,
        );

        enable_encryption(&client, "!general:example.org")
            .await
            .unwrap();

        let requests = mock.requests_for("/_matrix/client/v3/rooms/!general:example.org/state/");
        assert_eq!(requests.len(), 1);
        let body: serde_json::Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body["algorithm"], "m.megolm.v1.aes-sha2");
    }

    #[tokio::test]
    async fn enable_encryption_maps_a_forbidden_send_to_no_permission() {
        let mock = MockHomeserver::start();
        let client = synced_plaintext_room(&mock).await;
        mock.route(
            "/_matrix/client/v3/rooms/!general:example.org/state/m.room.encryption/",
            403,
            r#"{"errcode":"M_FORBIDDEN","error":"You don't have permission to post to this room"}"#,
        );

        let err = enable_encryption(&client, "!general:example.org")
            .await
            .unwrap_err();
        assert!(
            matches!(err, EnableEncryptionError::NoPermission),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn enable_encryption_reports_unknown_rooms() {
        let mock = MockHomeserver::start();
        let client = synced_plaintext_room(&mock).await;

        let err = enable_encryption(&client, "!elsewhere:example.org")
            .await
            .unwrap_err();
        assert!(matches!(err, EnableEncryptionError::UnknownRoom), "{err:?}");
    }
}
