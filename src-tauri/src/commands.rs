//! Tauri IPC: the shell's thin commands over `taqueti-core`.
//!
//! Core holds every piece of Matrix logic; commands here only route it to
//! the profile's directories, keyring, and live client, and serialize the
//! results for the UI. Tokens never cross the IPC boundary — the UI learns
//! who is signed in, never with what.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use serde::Serialize;
use taqueti_core::{
    auth::{self, DEFAULT_DEVICE_NAME},
    client::build_client,
    devices::{self, SessionDevice},
    matrix_sdk::Client,
    paths::Paths,
    room_list,
    secrets::{KeyringStore, SecretStore},
    session::{self, PersistedSession},
    spaces, sync,
};
use tauri::{Emitter, State};

/// Who the shell believes is signed in — everything the UI may know.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionInfo {
    pub homeserver_url: String,
    pub user_id: String,
    pub device_id: String,
}

impl SessionInfo {
    fn from_persisted(persisted: &PersistedSession) -> Self {
        Self {
            homeserver_url: persisted.homeserver_url.clone(),
            user_id: persisted.session.meta.user_id.to_string(),
            device_id: persisted.session.meta.device_id.to_string(),
        }
    }
}

/// What the commands share: one profile's keyring, SDK store directory,
/// live client (if signed in), and the sync loop driving it.
pub struct ShellState {
    secrets: Arc<dyn SecretStore>,
    sdk_store_dir: PathBuf,
    client: Mutex<Option<Client>>,
    sync: sync::SyncService,
}

impl ShellState {
    /// State for a profile, secrets in the OS keyring.
    pub fn new(paths: &Paths, profile: &str) -> Self {
        Self {
            secrets: Arc::new(KeyringStore::for_profile(profile)),
            sdk_store_dir: paths.sdk_store_dir(profile),
            client: Mutex::new(None),
            sync: sync::SyncService::new(),
        }
    }

    /// State with an injected secret store — for tests, never real
    /// credentials.
    #[cfg(test)]
    pub fn with_secrets(paths: &Paths, profile: &str, secrets: Arc<dyn SecretStore>) -> Self {
        Self {
            secrets,
            sdk_store_dir: paths.sdk_store_dir(profile),
            client: Mutex::new(None),
            sync: sync::SyncService::new(),
        }
    }

    pub fn secrets(&self) -> &dyn SecretStore {
        self.secrets.as_ref()
    }

    pub fn sdk_store_dir(&self) -> &Path {
        &self.sdk_store_dir
    }

    /// The live client, if signed in. [`Client`] clones are cheap.
    pub fn client(&self) -> Option<Client> {
        self.client.lock().unwrap().clone()
    }

    fn set_client(&self, client: Option<Client>) {
        *self.client.lock().unwrap() = client;
    }

    /// Start the sync loop for the live client and forward its progress to
    /// the UI: `sync-status` on every loop event, plus `room-list-update`
    /// whenever a sync response may have changed room data. Called when a
    /// client becomes live (sign-in or resume); the drain task ends when
    /// the loop does (stop, fatal error, or logout).
    fn start_sync(&self, app: &tauri::AppHandle, client: Client) {
        let mut events = match self.sync.start_stream(client.clone()) {
            Ok(events) => events,
            Err(source) => {
                tracing::warn!(%source, "could not start the sync loop");
                return;
            }
        };
        let app = app.clone();
        let sync = self.sync.clone();
        tauri::async_runtime::spawn(async move {
            while let Some(event) = events.recv().await {
                if matches!(event, sync::SyncEvent::Updated) {
                    match room_list::build_room_list(&client).await {
                        Ok(snapshot) => {
                            let _ = app.emit("room-list-update", &snapshot);
                        }
                        Err(source) => {
                            tracing::warn!(%source, "room list rebuild failed");
                        }
                    }
                }
                let _ = app.emit("sync-status", sync.status());
            }
        });
    }

    /// Resolve `homeserver`, build the profile's store-backed client for
    /// it, and hand it to `login`, which performs the actual sign-in. On
    /// success the session is persisted and the client becomes the live
    /// one.
    async fn sign_in<F, Fut>(&self, homeserver: &str, login: F) -> Result<SessionInfo, String>
    where
        F: FnOnce(Client) -> Fut,
        Fut: std::future::Future<Output = Result<PersistedSession, auth::LoginError>>,
    {
        let info = auth::probe_homeserver(homeserver)
            .await
            .map_err(|source| source.to_string())?;
        let client = build_client(&info.homeserver_url, &self.sdk_store_dir)
            .await
            .map_err(|source| source.to_string())?;

        let persisted = login(client.clone())
            .await
            .map_err(|source| source.to_string())?;
        session::save(self.secrets(), &persisted).map_err(|source| source.to_string())?;
        self.set_client(Some(client));

        Ok(SessionInfo::from_persisted(&persisted))
    }

    /// Restore the stored session, if any — the startup "am I signed in?"
    /// call.
    async fn resume(&self) -> Result<Option<SessionInfo>, String> {
        let stored = match session::load(self.secrets()) {
            Ok(stored) => stored,
            // A stored session that no longer parses is unusable: drop it
            // and start from the login screen, the way element-web treats
            // corrupt local storage.
            Err(session::SessionError::Codec(source)) => {
                tracing::warn!(%source, "dropping an unreadable stored session");
                session::clear(self.secrets()).map_err(|source| source.to_string())?;
                None
            }
            Err(source) => return Err(source.to_string()),
        };
        let Some(persisted) = stored else {
            return Ok(None);
        };

        // Restoring is offline-safe; whether the token still works is for
        // the first real request to find out (element-web does no startup
        // whoami round-trip either).
        let client = session::restore_client(&persisted, self.sdk_store_dir())
            .await
            .map_err(|source| source.to_string())?;
        self.set_client(Some(client));

        Ok(Some(SessionInfo::from_persisted(&persisted)))
    }
}

/// Resolve a homeserver input and report the login flows it offers.
#[tauri::command]
pub async fn probe_homeserver(homeserver: String) -> Result<auth::HomeserverInfo, String> {
    auth::probe_homeserver(&homeserver)
        .await
        .map_err(|source| source.to_string())
}

/// Sign in with a username (or full user ID) and password.
#[tauri::command]
pub async fn login_password(
    state: State<'_, ShellState>,
    app: tauri::AppHandle,
    homeserver: String,
    user: String,
    password: String,
) -> Result<SessionInfo, String> {
    let info = state
        .sign_in(&homeserver, move |client| async move {
            auth::login_password(&client, &user, &password, DEFAULT_DEVICE_NAME).await
        })
        .await?;
    if let Some(client) = state.client() {
        state.start_sync(&app, client);
    }
    Ok(info)
}

/// Sign in through the homeserver's SSO identity provider: the system
/// browser opens the redirect URL, and the call blocks until the flow
/// ends.
#[tauri::command]
pub async fn login_sso(
    state: State<'_, ShellState>,
    app: tauri::AppHandle,
    homeserver: String,
    idp_id: Option<String>,
) -> Result<SessionInfo, String> {
    let info = state
        .sign_in(&homeserver, move |client| async move {
            auth::login_sso(
                &client,
                DEFAULT_DEVICE_NAME,
                idp_id.as_deref(),
                open_in_browser,
            )
            .await
        })
        .await?;
    if let Some(client) = state.client() {
        state.start_sync(&app, client);
    }
    Ok(info)
}

/// The startup "am I signed in?" call: restore the stored session, if any.
#[tauri::command]
pub async fn resume_session(
    state: State<'_, ShellState>,
    app: tauri::AppHandle,
) -> Result<Option<SessionInfo>, String> {
    let info = state.resume().await?;
    if let (Some(_), Some(client)) = (&info, state.client()) {
        state.start_sync(&app, client);
    }
    Ok(info)
}

/// Every device the account is signed in on.
#[tauri::command]
pub async fn list_devices(state: State<'_, ShellState>) -> Result<Vec<SessionDevice>, String> {
    let client = state.client().ok_or("not signed in")?;
    devices::list_devices(&client)
        .await
        .map_err(|source| source.to_string())
}

/// Sign out of ("delete") the given devices — the password confirms the
/// interactive auth the homeserver requires.
#[tauri::command]
pub async fn delete_devices(
    state: State<'_, ShellState>,
    password: String,
    device_ids: Vec<String>,
) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    devices::delete_devices(&client, &password, &device_ids)
        .await
        .map_err(|source| source.to_string())
}

/// Sign out: stop the sync loop, invalidate the token, wipe the local
/// session and SDK store, forget the live client.
#[tauri::command]
pub async fn logout(state: State<'_, ShellState>) -> Result<(), String> {
    state.sync.stop();
    let client = state.client().ok_or("not signed in")?;
    session::logout(&client, state.secrets(), state.sdk_store_dir())
        .await
        .map_err(|source| source.to_string())?;
    state.set_client(None);
    Ok(())
}

/// The room list for the sidebar, in display order. Read it after sign-in
/// (from the local cache) and refresh on `room-list-update` events.
#[tauri::command]
pub async fn get_room_list(
    state: State<'_, ShellState>,
) -> Result<room_list::RoomListSnapshot, String> {
    let client = state.client().ok_or("not signed in")?;
    room_list::build_room_list(&client)
        .await
        .map_err(|source| source.to_string())
}

/// The space tree for the sidebar; spaces act as folders over the room
/// list.
#[tauri::command]
pub async fn get_space_tree(
    state: State<'_, ShellState>,
) -> Result<Vec<spaces::SpaceNode>, String> {
    let client = state.client().ok_or("not signed in")?;
    spaces::build_space_tree(&client)
        .await
        .map_err(|source| source.to_string())
}

/// Room IDs beneath the given space at any depth — the room-list filter
/// for a selected space. An empty `space_id` (or the "home" view) means
/// no filter.
#[tauri::command]
pub async fn get_space_rooms(
    state: State<'_, ShellState>,
    space_id: String,
) -> Result<Vec<String>, String> {
    let client = state.client().ok_or("not signed in")?;
    if space_id.is_empty() {
        return Ok(Vec::new());
    }
    let room_id = taqueti_core::matrix_sdk::ruma::RoomId::parse(&space_id)
        .map_err(|source| source.to_string())?;
    spaces::rooms_in_space(&client, &room_id)
        .await
        .map_err(|source| source.to_string())
}

/// Sync loop state, for the status indicator.
#[tauri::command]
pub async fn get_sync_status(state: State<'_, ShellState>) -> Result<sync::SyncStatus, String> {
    Ok(state.sync.status())
}

/// Open the system browser — how the shell shows the user the SSO redirect.
async fn open_in_browser(url: String) -> taqueti_core::matrix_sdk::Result<()> {
    open::that(&url)
        .map_err(|source| taqueti_core::matrix_sdk::Error::Io(std::io::Error::other(source)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use taqueti_core::secrets::MemorySecretStore;

    /// A session blob as it sits in the keyring: flat, tokens included.
    const STORED_SESSION: &str = r#"{"homeserver_url":"http://127.0.0.1:1/","user_id":"@alice:example.org","device_id":"DEV1","access_token":"s3cret"}"#;

    /// A state over throwaway directories, so resume's store building has
    /// somewhere to live.
    fn state() -> (tempfile::TempDir, ShellState) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().join("cfg"), dir.path().join("data"));
        let state =
            ShellState::with_secrets(&paths, "work", Arc::new(MemorySecretStore::default()));
        (dir, state)
    }

    #[test]
    fn session_info_never_carries_tokens() {
        let persisted: PersistedSession = serde_json::from_str(STORED_SESSION).unwrap();

        let info = SessionInfo::from_persisted(&persisted);
        assert_eq!(info.homeserver_url, "http://127.0.0.1:1/");
        assert_eq!(info.user_id, "@alice:example.org");
        assert_eq!(info.device_id, "DEV1");

        let json = serde_json::to_string(&info).unwrap();
        assert!(!json.contains("s3cret"), "the token leaked into {json}");
    }

    #[tokio::test]
    async fn resume_without_a_stored_session_is_none() {
        let (_dir, state) = state();

        assert_eq!(state.resume().await.unwrap(), None);
        assert!(state.client().is_none());
    }

    #[tokio::test]
    async fn resume_restores_a_stored_session() {
        let (_dir, state) = state();
        state.secrets().set("session", STORED_SESSION).unwrap();

        let info = state.resume().await.unwrap().expect("restored");
        assert_eq!(info.user_id, "@alice:example.org");
        assert_eq!(info.device_id, "DEV1");
        assert!(state.client().is_some());
        // Restoring must not consume the stored session.
        assert!(state.secrets().get("session").unwrap().is_some());
    }

    #[tokio::test]
    async fn resume_drops_an_unreadable_session() {
        let (_dir, state) = state();
        state.secrets().set("session", "not json").unwrap();

        assert_eq!(state.resume().await.unwrap(), None);
        assert!(state.secrets().get("session").unwrap().is_none());
        assert!(state.client().is_none());
    }
}
