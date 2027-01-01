//! Session persistence: what a logged-in profile remembers across restarts.
//!
//! element-web keeps tokens in IndexedDB (optionally pickle-key encrypted)
//! and the session variables in localStorage. Taqueti keeps one JSON blob
//! per profile in the OS keyring — never plaintext on disk — rebuilds the
//! client from it at startup, and wipes it together with the SDK store on
//! sign-out.

use std::path::{Path, PathBuf};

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

/// Sign out: invalidate the token at the server, then wipe every local trace
/// of the session.
///
/// Element-web semantics — signing out locally always succeeds. An
/// unreachable server means the token cannot be invalidated right now; the
/// local data is still wiped, and the token dies whenever the server next
/// sees it (or the user revokes it from another session).
///
/// The caller should stop any sync it runs before calling this: deleting
/// the store from under a running sync is not supported.
pub async fn logout(
    client: &Client,
    secrets: &dyn SecretStore,
    sdk_store_dir: &Path,
) -> Result<(), LogoutError> {
    // Best effort: a failed invalidation must not block the local wipe.
    let _ = client.logout().await;

    // The store holds the bulky private data — event cache, state, crypto —
    // so it goes before the credentials: a half-done sign-out then leaves
    // no event data behind.
    remove_store(sdk_store_dir)?;
    clear(secrets)?;
    Ok(())
}

/// Wipe the session's local traces without touching the server: the SDK
/// store first, then the credentials. A session the server already
/// rejects cannot be invalidated over the network — element-web's soft
/// logout is purely local — so this skips the token round-trip.
pub fn wipe_local(secrets: &dyn SecretStore, sdk_store_dir: &Path) -> Result<(), LogoutError> {
    remove_store(sdk_store_dir)?;
    clear(secrets)?;
    Ok(())
}

fn remove_store(dir: &Path) -> Result<(), LogoutError> {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        // A profile that never built a store has nothing to wipe.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(LogoutError::WipeStore {
            path: dir.to_path_buf(),
            source,
        }),
    }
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

#[derive(Debug, Error)]
pub enum LogoutError {
    #[error(transparent)]
    Secrets(#[from] SecretsError),
    #[error("could not wipe the SDK store at {}: {source}", .path.display())]
    WipeStore {
        path: PathBuf,
        source: std::io::Error,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_hs::MockHomeserver;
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

    /// A store directory with one canned file in it, as a used profile has.
    fn used_store_dir() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("sdk");
        std::fs::create_dir_all(&store_dir).unwrap();
        std::fs::write(store_dir.join("store.db"), b"cached events").unwrap();
        (dir, store_dir)
    }

    #[tokio::test]
    async fn logout_invalidates_the_token_and_wipes_local_data() {
        let mock = MockHomeserver::start();
        mock.route("/_matrix/client/v3/logout", 200, "{}");
        let client = crate::mock_hs::signed_in_client(&mock.base_url()).await;

        let (_dir, store_dir) = used_store_dir();
        let secrets = MemorySecretStore::default();
        save(&secrets, &fixture_session()).unwrap();

        logout(&client, &secrets, &store_dir).await.unwrap();

        let logouts = mock.requests_for("/_matrix/client/v3/logout");
        assert_eq!(logouts.len(), 1);
        assert_eq!(logouts[0].method, "POST");
        assert!(load(&secrets).unwrap().is_none());
        assert!(!store_dir.exists());
    }

    #[test]
    fn wipe_local_clears_the_store_and_credentials_without_network() {
        let (_dir, store_dir) = used_store_dir();
        let secrets = MemorySecretStore::default();
        save(&secrets, &fixture_session()).unwrap();

        wipe_local(&secrets, &store_dir).unwrap();

        assert!(load(&secrets).unwrap().is_none());
        assert!(!store_dir.exists());
    }

    #[tokio::test]
    async fn logout_wipes_local_data_even_when_the_server_is_unreachable() {
        // Element-web semantics: signing out locally always succeeds; an
        // unreachable server just means the token lives on until it expires
        // or gets revoked elsewhere.
        let client = crate::mock_hs::signed_in_client("http://127.0.0.1:1").await;

        let (_dir, store_dir) = used_store_dir();
        let secrets = MemorySecretStore::default();
        save(&secrets, &fixture_session()).unwrap();

        logout(&client, &secrets, &store_dir).await.unwrap();

        assert!(load(&secrets).unwrap().is_none());
        assert!(!store_dir.exists());
    }
}
