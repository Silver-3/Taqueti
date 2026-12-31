//! Session persistence: what a logged-in profile remembers across restarts.
//!
//! element-web keeps tokens in IndexedDB (optionally pickle-key encrypted)
//! and the session variables in localStorage. Taqueti keeps one JSON blob
//! per profile in the OS keyring — never plaintext on disk — and rebuilds
//! the client from it at startup.

use std::path::Path;

use matrix_sdk::{Client, authentication::matrix::MatrixSession};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{
    client::{self, ClientError},
    secrets::{SecretStore, SecretsError},
};

/// The keyring key holding the profile's session.
const SESSION_KEY: &str = "session";

/// One profile's logged-in identity: where the homeserver is and what the
/// server issued at login.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedSession {
    /// Resolved homeserver base URL — restoring needs no discovery round.
    pub homeserver_url: String,
    /// User, device, and tokens as the SDK models them.
    #[serde(flatten)]
    pub session: MatrixSession,
}

impl PersistedSession {
    /// A session ready to store, from what a login returned and the
    /// homeserver the client settled on.
    pub fn new(homeserver_url: &str, session: MatrixSession) -> Self {
        Self {
            homeserver_url: homeserver_url.to_owned(),
            session,
        }
    }

    /// The session to hand to `Client::restore_session`.
    pub fn to_matrix_session(&self) -> MatrixSession {
        self.session.clone()
    }
}

/// Store the profile's session in the OS keyring, replacing any previous one.
pub fn save(secrets: &dyn SecretStore, session: &PersistedSession) -> Result<(), SessionError> {
    let body = serde_json::to_string(session).map_err(SessionError::Codec)?;
    secrets.set(SESSION_KEY, &body)?;
    Ok(())
}

/// The stored session, if there is one.
pub fn load(secrets: &dyn SecretStore) -> Result<Option<PersistedSession>, SessionError> {
    match secrets.get(SESSION_KEY)? {
        Some(body) => Ok(Some(
            serde_json::from_str(&body).map_err(SessionError::Codec)?,
        )),
        None => Ok(None),
    }
}

/// Forget the stored session. Clearing a profile that never logged in is fine.
pub fn clear(secrets: &dyn SecretStore) -> Result<(), SecretsError> {
    secrets.delete(SESSION_KEY)
}

/// Rebuild the client for a stored session and restore it.
///
/// The client talks to the persisted homeserver URL directly — no discovery
/// round-trip. Restoring is offline-safe; whether the token still works is
/// for the caller to decide (the first real request will find out).
pub async fn restore_client(
    session: &PersistedSession,
    sdk_store_dir: &Path,
) -> Result<Client, RestoreError> {
    let client = client::build_client(&session.homeserver_url, sdk_store_dir).await?;
    client.restore_session(session.to_matrix_session()).await?;
    Ok(client)
}

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("session store codec failed: {0}")]
    Codec(#[from] serde_json::Error),
    #[error(transparent)]
    Secrets(#[from] SecretsError),
}

#[derive(Debug, Error)]
pub enum RestoreError {
    #[error(transparent)]
    Build(#[from] ClientError),
    #[error("restoring the stored session: {0}")]
    Restore(#[from] matrix_sdk::Error),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::MemorySecretStore;
    use matrix_sdk::{SessionMeta, SessionTokens};
    use ruma::{owned_device_id, owned_user_id};

    fn session_with(access_token: &str, refresh_token: Option<&str>) -> PersistedSession {
        PersistedSession::new(
            "http://127.0.0.1:1234/",
            MatrixSession {
                meta: SessionMeta {
                    user_id: owned_user_id!("@alice:example.org"),
                    device_id: owned_device_id!("DEV1"),
                },
                tokens: SessionTokens {
                    access_token: access_token.to_string(),
                    refresh_token: refresh_token.map(str::to_string),
                },
            },
        )
    }

    fn fixture_session() -> PersistedSession {
        session_with("s3cret", Some("r3fr3sh"))
    }

    #[test]
    fn save_load_round_trip() {
        let secrets = MemorySecretStore::default();
        let session = fixture_session();

        assert!(load(&secrets).unwrap().is_none());
        save(&secrets, &session).unwrap();

        assert_eq!(load(&secrets).unwrap(), Some(session));
    }

    #[test]
    fn save_replaces_a_previous_session() {
        let secrets = MemorySecretStore::default();
        save(&secrets, &fixture_session()).unwrap();

        let replaced = session_with("new-token", None);
        save(&secrets, &replaced).unwrap();

        assert_eq!(load(&secrets).unwrap(), Some(replaced));
    }

    #[test]
    fn clear_removes_the_session() {
        let secrets = MemorySecretStore::default();
        save(&secrets, &fixture_session()).unwrap();

        clear(&secrets).unwrap();
        assert!(load(&secrets).unwrap().is_none());
        // Clearing a profile that has no stored session is fine.
        clear(&secrets).unwrap();
    }

    #[test]
    fn a_corrupt_stored_session_is_an_error() {
        let secrets = MemorySecretStore::default();
        secrets.set(SESSION_KEY, "not json").unwrap();

        assert!(matches!(load(&secrets), Err(SessionError::Codec(_))));
    }

    #[tokio::test]
    async fn restore_client_rebuilds_a_logged_in_client() {
        let dir = tempfile::tempdir().unwrap();
        let session = fixture_session();

        // The homeserver URL points at a dead port on purpose: restoring is
        // a local operation and must not need the network.
        let client = restore_client(&session, &dir.path().join("sdk"))
            .await
            .unwrap();

        assert_eq!(
            client.user_id().map(|id| id.as_str()),
            Some("@alice:example.org")
        );
        assert_eq!(client.device_id().map(|id| id.as_str()), Some("DEV1"));
        assert_eq!(client.access_token().as_deref(), Some("s3cret"));
    }
}
