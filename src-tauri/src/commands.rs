//! Tauri IPC: the shell's thin commands over `taqueti-core`.
//!
//! Core holds every piece of Matrix logic; commands here only route it to
//! the profile's directories, keyring, and live client, and serialize the
//! results for the UI. Tokens never cross the IPC boundary — the UI learns
//! who is signed in, never with what.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use serde::{Deserialize, Serialize};
use taqueti_core::{
    auth::{self, DEFAULT_DEVICE_NAME},
    client::build_client,
    devices::{self, SessionDevice},
    dms, encryption,
    markdown::MessageContent,
    matrix_sdk::{AuthSession, Client, Room, RoomState, ruma, sync::RoomUpdate},
    media::{MediaQueue, MediaState},
    media_cache::MediaCache,
    members::{self, MemberInfo},
    paths::Paths,
    presence::{self, PresenceCache},
    recovery::{self, BackupStatus},
    room_aliases::{self, RoomAliases},
    room_list,
    room_settings::{self, RoomSettings},
    rooms,
    secrets::{KeyringStore, SecretStore},
    sending::{self, ReplyTarget},
    session::{self, PersistedSession},
    spaces, sync,
    timeline::{
        MediaInfo, PAGE_SIZE, ThreadFilter, ThreadListSnapshot, ThreadListWindow, ThreadSnapshot,
        ThreadWindow, TimelineFetch, TimelineSnapshot, TimelineWindow,
    },
    verification::{self, VerificationHub, VerificationSummary},
};
use tauri::{Emitter, Manager, State};
use tokio::sync::broadcast;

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
/// live client (if signed in), the sync loop driving it, the selected
/// room's live timeline, and the media download queue.
pub struct ShellState {
    secrets: Arc<dyn SecretStore>,
    sdk_store_dir: PathBuf,
    client: Mutex<Option<Client>>,
    /// Who the shell believes is signed in, mirroring the live client:
    /// [`ShellState::set_client`] to `None` clears it, and a resume over
    /// a live session hands it back instead of rebuilding.
    session_info: Mutex<Option<SessionInfo>>,
    sync: sync::SyncService,
    timelines: TimelineHub,
    threads: ThreadHub,
    media: MediaQueue,
    /// Each bundled sticker's uploaded mxc, so a sticker uploads once
    /// per session — in any room, since sticker uploads stay plaintext.
    sticker_cache: Mutex<HashMap<String, ruma::OwnedMxcUri>>,
    /// Presence answers by user ID, shared across member-list reads:
    /// the presence module pulls them, its TTL caches them. A tokio
    /// mutex — the pull awaits while the lock is held.
    presence_cache: tokio::sync::Mutex<PresenceCache>,
    /// Live SAS verification flows; the sink forwards each summary to the
    /// UI as a `verification-update` event.
    verification: Arc<VerificationHub>,
    verification_tx: broadcast::Sender<VerificationSummary>,
}

impl ShellState {
    /// The verification hub plus the sender its sink reports summaries
    /// through; [`ShellState::start_verification_forwarder`] drains the
    /// channel into UI events.
    fn verification_pair() -> (Arc<VerificationHub>, broadcast::Sender<VerificationSummary>) {
        let (verification_tx, _) = broadcast::channel(64);
        let sink_tx = verification_tx.clone();
        let verification = VerificationHub::new(move |summary| {
            let _ = sink_tx.send(summary);
        });
        (verification, verification_tx)
    }

    /// State for a profile, secrets in the OS keyring.
    pub fn new(paths: &Paths, profile: &str, media_cache: MediaCache) -> Self {
        let (verification, verification_tx) = Self::verification_pair();
        Self {
            secrets: Arc::new(KeyringStore::for_profile(profile)),
            sdk_store_dir: paths.sdk_store_dir(profile),
            client: Mutex::new(None),
            session_info: Mutex::new(None),
            sync: sync::SyncService::new(),
            timelines: TimelineHub::default(),
            threads: ThreadHub::default(),
            media: MediaQueue::new(media_cache),
            sticker_cache: Mutex::new(HashMap::new()),
            presence_cache: tokio::sync::Mutex::new(PresenceCache::default()),
            verification,
            verification_tx,
        }
    }

    /// State with an injected secret store — for tests, never real
    /// credentials.
    #[cfg(test)]
    pub fn with_secrets(
        paths: &Paths,
        profile: &str,
        secrets: Arc<dyn SecretStore>,
        media_cache: MediaCache,
    ) -> Self {
        let (verification, verification_tx) = Self::verification_pair();
        Self {
            secrets,
            sdk_store_dir: paths.sdk_store_dir(profile),
            client: Mutex::new(None),
            session_info: Mutex::new(None),
            sync: sync::SyncService::new(),
            timelines: TimelineHub::default(),
            threads: ThreadHub::default(),
            media: MediaQueue::new(media_cache),
            sticker_cache: Mutex::new(HashMap::new()),
            presence_cache: tokio::sync::Mutex::new(PresenceCache::default()),
            verification,
            verification_tx,
        }
    }

    pub fn secrets(&self) -> &dyn SecretStore {
        self.secrets.as_ref()
    }

    pub fn sdk_store_dir(&self) -> &Path {
        &self.sdk_store_dir
    }

    /// Forward media download state to the UI as `media-update` events.
    /// Started once at launch; the task ends when the app drops its
    /// receiver at shutdown.
    pub fn start_media_forwarder(&self, app: &tauri::AppHandle) {
        let mut updates = self.media.subscribe();
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            while let Ok(update) = updates.recv().await {
                let _ = app.emit("media-update", &update);
            }
        });
    }

    /// Forward verification summaries to the UI as `verification-update`
    /// events. Started once at launch; the task ends when the app drops
    /// its receiver at shutdown.
    pub fn start_verification_forwarder(&self, app: &tauri::AppHandle) {
        let mut updates = self.verification_tx.subscribe();
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            loop {
                match updates.recv().await {
                    Ok(summary) => {
                        let _ = app.emit("verification-update", &summary);
                    }
                    // A slow UI must not kill the forwarder: the dropped
                    // summaries are stale snapshots a later one replaces.
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    /// The live client, if signed in. [`Client`] clones are cheap.
    pub fn client(&self) -> Option<Client> {
        self.client.lock().unwrap().clone()
    }

    fn set_client(&self, client: Option<Client>) {
        match client {
            // The hub's event handlers belong to the client they track;
            // a new client means fresh flows.
            Some(client) => {
                self.verification.attach(&client);
                *self.client.lock().unwrap() = Some(client);
            }
            None => {
                self.verification.reset();
                // Forgetting the client forgets the session identity.
                *self.session_info.lock().unwrap() = None;
                *self.client.lock().unwrap() = None;
            }
        }
    }

    /// A fatal sync failure means the session itself is dead: wipe its
    /// local traces the way sign-out does, minus the token invalidation —
    /// the server already rejects it — and forget the live client, so the
    /// UI can land the user back on the login screen. Sync must have
    /// stopped before calling this; the fatal event ends the loop.
    fn end_dead_session(&self) {
        self.timelines.clear();
        self.threads.clear();
        if let Err(source) = session::wipe_local(self.secrets(), self.sdk_store_dir()) {
            tracing::warn!(%source, "could not wipe a dead session's local traces");
        }
        self.set_client(None);
    }

    /// Start the sync loop for the live client and forward its progress to
    /// the UI: `sync-status` on every loop event, plus `room-list-update`
    /// whenever a sync response may have changed room data. Also watches
    /// the device list, emitting `devices-update` on changes. Called when
    /// a client becomes live (sign-in or resume); the tasks end when the
    /// loop does (stop, fatal error, or logout). A fatal error also wipes
    /// the dead session and emits `session-ended` with its reason.
    fn start_sync(&self, app: &tauri::AppHandle, client: Client) {
        let mut events = match self.sync.start_stream(client.clone()) {
            Ok(events) => events,
            Err(source) => {
                tracing::warn!(%source, "could not start the sync loop");
                return;
            }
        };
        // Device-list changes nudge the UI's unverified-session warnings
        // to recompute; the payload carries nothing, the UI refetches.
        // The task ends when the stream does — logout drops the client.
        let devices_app = app.clone();
        let devices_client = client.clone();
        tauri::async_runtime::spawn(async move {
            use futures_util::StreamExt;
            match devices_client.encryption().devices_stream().await {
                Ok(mut stream) => {
                    while stream.next().await.is_some() {
                        let _ = devices_app.emit("devices-update", ());
                    }
                }
                Err(source) => {
                    tracing::debug!(%source, "device update stream unavailable");
                }
            }
        });
        let app = app.clone();
        let sync = self.sync.clone();
        tauri::async_runtime::spawn(async move {
            while let Some(event) = events.recv().await {
                match event {
                    sync::SyncEvent::Updated => match room_list::build_room_list(&client).await {
                        Ok(snapshot) => {
                            let _ = app.emit("room-list-update", &snapshot);
                        }
                        Err(source) => {
                            tracing::warn!(%source, "room list rebuild failed");
                        }
                    },
                    sync::SyncEvent::Fatal { error } => {
                        // The session is dead: wipe it and send the UI
                        // back to the login screen with the reason.
                        let state = app.state::<ShellState>();
                        state.end_dead_session();
                        let _ = app.emit("session-ended", error);
                    }
                    sync::SyncEvent::Started { .. }
                    | sync::SyncEvent::Reconnecting { .. }
                    | sync::SyncEvent::Stopped => {}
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
        attach_session_persistence(
            &client,
            self.secrets.clone(),
            persisted.homeserver_url.clone(),
        )?;
        self.set_client(Some(client));

        let info = SessionInfo::from_persisted(&persisted);
        *self.session_info.lock().unwrap() = Some(info.clone());
        Ok(info)
    }

    /// Restore the stored session, if any — the startup "am I signed in?"
    /// call. A live session wins: a re-run (a webview reload re-runs the
    /// UI's startup effect) hands back the running session instead of
    /// rebuilding from the keyring, whose stored tokens can be stale
    /// while the live ones still work.
    async fn resume(&self) -> Result<Option<SessionInfo>, String> {
        if self.client().is_some() {
            return Ok(self.session_info.lock().unwrap().clone());
        }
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
        attach_session_persistence(
            &client,
            self.secrets.clone(),
            persisted.homeserver_url.clone(),
        )?;
        self.set_client(Some(client));

        let info = SessionInfo::from_persisted(&persisted);
        *self.session_info.lock().unwrap() = Some(info.clone());
        Ok(Some(info))
    }
}

/// Re-persist the client's current session into the keyring — the save
/// half of the SDK's session callbacks.
fn persist_client_session(
    client: &Client,
    secrets: &dyn SecretStore,
    homeserver_url: &str,
) -> Result<(), String> {
    let Some(AuthSession::Matrix(session)) = client.session() else {
        return Err("the client has no Matrix session to persist".to_string());
    };
    session::save(secrets, &PersistedSession::new(homeserver_url, session))
        .map_err(|source| source.to_string())
}

/// Keep the keyring's session copy current. The SDK rotates tokens in
/// memory only — a refresh the keyring never hears about leaves its copy
/// stale, and the next restore dies on it — so `set_session_callbacks`
/// hands the SDK a save hook that fires after every successful refresh.
/// The reload half is never called on the Matrix auth path; it hands
/// back the client's current tokens regardless.
fn attach_session_persistence(
    client: &Client,
    secrets: Arc<dyn SecretStore>,
    homeserver_url: String,
) -> Result<(), String> {
    client
        .set_session_callbacks(
            Box::new(|client: Client| {
                client
                    .session_tokens()
                    .ok_or("the client is not signed in".into())
            }),
            Box::new(move |client: Client| {
                persist_client_session(&client, &*secrets, &homeserver_url).map_err(Into::into)
            }),
        )
        .map_err(|source| source.to_string())
}

/// Who is typing in a room, by display name — the `typing-update`
/// event's payload.
#[derive(Debug, Clone, Serialize)]
pub struct TypingUpdate {
    pub room_id: String,
    pub names: Vec<String>,
}

/// One upload's byte progress — the `upload-update` event's payload.
#[derive(Debug, Clone, Serialize)]
pub struct UploadUpdate {
    pub room_id: String,
    pub filename: String,
    pub received: usize,
    pub total: usize,
}

/// One bundled sticker for the composer's picker: its identity and the
/// art as SVG text.
#[derive(Debug, Clone, Serialize)]
pub struct StickerInfo {
    pub id: String,
    pub name: String,
    pub svg: String,
}

/// The selected room's live timeline: its window plus the signal that
/// ends its observer when the room is deselected.
struct Selection {
    room_id: String,
    window: Arc<tokio::sync::Mutex<TimelineWindow>>,
    cancel: tokio::sync::watch::Sender<bool>,
}

/// The shell's timeline state: the room the UI shows, its window fed by
/// fetches and a live observer, emitted to the UI as `timeline-update`
/// events.
#[derive(Default)]
pub struct TimelineHub {
    selection: Mutex<Option<Arc<Selection>>>,
}

impl TimelineHub {
    /// Select a room: fetch its latest page, mark it read, emit the
    /// snapshot, and start observing live events for it. The previous
    /// room's observer ends.
    async fn select(
        &self,
        app: &tauri::AppHandle,
        client: &Client,
        room_id: &str,
    ) -> Result<TimelineSnapshot, String> {
        let room = Self::room(client, room_id)?;

        // Deselecting ends the previous room's observer.
        if let Some(previous) = self.selection.lock().unwrap().take() {
            let _ = previous.cancel.send(true);
        }

        // Invited rooms carry no readable timeline — element never peeks
        // inside them — so the selection hands back an empty snapshot
        // and the UI replaces the timeline with the invite preview.
        if room.state() == RoomState::Invited {
            return Ok(TimelineSnapshot {
                room_id: room_id.to_string(),
                events: Vec::new(),
                has_more_history: false,
                read_marker_event_id: None,
            });
        }

        let mut window = TimelineWindow::new(room_id);
        if let Some(user) = client.user_id() {
            window.set_own_user(user.to_owned());
        }
        window
            .fetch_page(client, TimelineFetch::latest(PAGE_SIZE))
            .await
            .map_err(|source| source.to_string())?;

        // Opening a room reads it: the fully-read marker moves to the
        // newest event; sending it also clears the marked-unread flag,
        // as element does.
        if let Some(latest) = window.latest_event_id()
            && let Err(source) = sending::send_fully_read(&room, latest).await
        {
            tracing::warn!(%source, "the fully-read marker could not be sent");
        }

        let (cancel, cancel_rx) = tokio::sync::watch::channel(false);
        let selection = Arc::new(Selection {
            room_id: room_id.to_string(),
            window: Arc::new(tokio::sync::Mutex::new(window)),
            cancel,
        });
        let snapshot = Self::emit(app, &selection, &room).await;
        Self::observe(app, room, Arc::clone(&selection), cancel_rx);
        *self.selection.lock().unwrap() = Some(selection);
        Ok(snapshot)
    }

    /// The next page of older events for the selected room.
    async fn load_older(
        &self,
        app: &tauri::AppHandle,
        client: &Client,
    ) -> Result<TimelineSnapshot, String> {
        let selection = self.selected().ok_or("no room is selected")?;
        let room = Self::room(client, &selection.room_id)?;
        {
            let mut window = selection.window.lock().await;
            if window.has_more_history() {
                let token = window
                    .back_token()
                    .map(str::to_string)
                    .ok_or("the window has no pagination token")?;
                window
                    .fetch_page(client, TimelineFetch::older_than(token, PAGE_SIZE))
                    .await
                    .map_err(|source| source.to_string())?;
            }
        }
        Ok(Self::emit(app, &selection, &room).await)
    }

    /// Jump the timeline to an event: an event already loaded needs no
    /// fetch — the UI scrolls to it — otherwise a `/context` page
    /// centred on it replaces the window, as element's permalink jump
    /// does.
    async fn jump_to_event(
        &self,
        app: &tauri::AppHandle,
        client: &Client,
        event_id: &str,
    ) -> Result<(), String> {
        let selection = self.selected().ok_or("no room is selected")?;
        let room = Self::room(client, &selection.room_id)?;
        {
            let mut window = selection.window.lock().await;
            if !window.contains_event(event_id) {
                window
                    .fetch_around(client, event_id)
                    .await
                    .map_err(|source| source.to_string())?;
            }
        }
        Self::emit(app, &selection, &room).await;
        Ok(())
    }

    /// Jump back to the room's live edge: after a context jump the
    /// window no longer ends at the newest event, so the latest page
    /// replaces it.
    async fn jump_to_latest(&self, app: &tauri::AppHandle, client: &Client) -> Result<(), String> {
        let selection = self.selected().ok_or("no room is selected")?;
        let room = Self::room(client, &selection.room_id)?;
        {
            let mut window = selection.window.lock().await;
            window
                .fetch_latest(client)
                .await
                .map_err(|source| source.to_string())?;
        }
        Self::emit(app, &selection, &room).await;
        Ok(())
    }

    /// Send a message in the selected room, optionally as a reply.
    async fn send_message(
        &self,
        app: &tauri::AppHandle,
        client: &Client,
        text: &str,
        reply_to: Option<ReplyTarget<'_>>,
    ) -> Result<(), String> {
        let selection = self.selected().ok_or("no room is selected")?;
        let room = Self::room(client, &selection.room_id)?;
        // The echo lands in the window whether the send succeeds or
        // fails; emit either way so the UI sees the outcome at once.
        let outcome = {
            let mut window = selection.window.lock().await;
            sending::send_text(&mut window, &room, text, reply_to).await
        };
        Self::emit(app, &selection, &room).await;
        outcome.map(|_| ()).map_err(|source| source.to_string())
    }

    /// Send a bundled sticker in the selected room; a cached mxc skips
    /// the upload. The receipt carries a fresh upload's mxc for the
    /// session cache.
    async fn send_sticker(
        &self,
        app: &tauri::AppHandle,
        client: &Client,
        sticker: &taqueti_core::stickers::Sticker,
        cached_mxc: Option<ruma::OwnedMxcUri>,
    ) -> Result<sending::StickerReceipt, String> {
        let selection = self.selected().ok_or("no room is selected")?;
        let room = Self::room(client, &selection.room_id)?;
        // The echo lands in the window whether the send succeeds or
        // fails; emit either way so the UI sees the outcome at once.
        let outcome = {
            let mut window = selection.window.lock().await;
            sending::send_sticker(&mut window, &room, sticker, cached_mxc).await
        };
        Self::emit(app, &selection, &room).await;
        outcome.map_err(|source| source.to_string())
    }

    /// Send a poll in the selected room.
    async fn send_poll(
        &self,
        app: &tauri::AppHandle,
        client: &Client,
        question: &str,
        answers: &[&str],
    ) -> Result<(), String> {
        let selection = self.selected().ok_or("no room is selected")?;
        let room = Self::room(client, &selection.room_id)?;
        let outcome = {
            let mut window = selection.window.lock().await;
            sending::send_poll(&mut window, &room, question, answers).await
        };
        Self::emit(app, &selection, &room).await;
        outcome.map(|_| ()).map_err(|source| source.to_string())
    }

    /// Vote on a poll in the selected room.
    async fn send_poll_vote(
        &self,
        app: &tauri::AppHandle,
        client: &Client,
        target_event_id: &str,
        answer_id: &str,
        answer_text: &str,
    ) -> Result<(), String> {
        let selection = self.selected().ok_or("no room is selected")?;
        let room = Self::room(client, &selection.room_id)?;
        let outcome = {
            let mut window = selection.window.lock().await;
            sending::send_poll_vote(&mut window, &room, target_event_id, answer_id, answer_text)
                .await
        };
        Self::emit(app, &selection, &room).await;
        outcome.map(|_| ()).map_err(|source| source.to_string())
    }

    /// Upload and send one picked file in the selected room, reporting
    /// byte progress through `progress` as the upload leaves.
    async fn send_media(
        &self,
        app: &tauri::AppHandle,
        client: &Client,
        file: sending::MediaFile,
        reply_to: Option<ReplyTarget<'_>>,
        progress: Option<tokio::sync::mpsc::UnboundedSender<sending::UploadProgress>>,
    ) -> Result<(), String> {
        let selection = self.selected().ok_or("no room is selected")?;
        let room = Self::room(client, &selection.room_id)?;
        // The echo lands in the window whether the send succeeds or
        // fails; emit either way so the UI sees the outcome at once.
        let outcome = {
            let mut window = selection.window.lock().await;
            sending::send_media(&mut window, &room, file, reply_to, progress).await
        };
        Self::emit(app, &selection, &room).await;
        outcome.map(|_| ()).map_err(|source| source.to_string())
    }

    /// Retry a failed send under its original transaction ID. A thread
    /// echo's retry re-sends it into the thread: the open thread's
    /// window joins the echo's update when the thread is still open.
    async fn retry_message(
        &self,
        app: &tauri::AppHandle,
        client: &Client,
        echo_event_id: &str,
        thread: Option<&ThreadSelection>,
    ) -> Result<(), String> {
        let selection = self.selected().ok_or("no room is selected")?;
        let room = Self::room(client, &selection.room_id)?;
        let outcome = {
            // The thread's window locks before the room's, as the
            // thread send locks them, so the two never wait on each
            // other in reverse.
            let mut thread_window = match thread {
                Some(thread) => Some(thread.window.lock().await),
                None => None,
            };
            let mut window = selection.window.lock().await;
            sending::retry_send(
                &mut window,
                thread_window.as_deref_mut(),
                &room,
                echo_event_id,
            )
            .await
        };
        Self::emit(app, &selection, &room).await;
        if let Some(thread) = thread {
            ThreadHub::emit(app, thread).await;
        }
        outcome.map(|_| ()).map_err(|source| source.to_string())
    }

    /// Whether a failed echo carries a thread's relation — a thread
    /// echo's retry re-sends it into the thread.
    async fn echo_is_thread_send(&self, echo_event_id: &str) -> bool {
        let Some(selection) = self.selected() else {
            return false;
        };
        let window = selection.window.lock().await;
        window
            .failed_echo(echo_event_id)
            .and_then(|failed| failed.thread)
            .is_some()
    }

    /// End the selection and its observer — sign-out tears the timeline
    /// state down with the client.
    fn clear(&self) {
        if let Some(selection) = self.selection.lock().unwrap().take() {
            let _ = selection.cancel.send(true);
        }
    }

    /// The current selection, if a room is selected.
    fn selected(&self) -> Option<Arc<Selection>> {
        self.selection.lock().unwrap().clone()
    }

    fn room(client: &Client, room_id: &str) -> Result<Room, String> {
        client
            .get_room(&ruma::RoomId::parse(room_id).map_err(|source| source.to_string())?)
            .ok_or_else(|| format!("room {room_id} is not known to the client"))
    }

    /// The window's current snapshot to the UI, at the room's read
    /// marker.
    async fn emit(app: &tauri::AppHandle, selection: &Selection, room: &Room) -> TimelineSnapshot {
        let read_marker = sending::read_marker(room).await.ok().flatten();
        let snapshot = selection
            .window
            .lock()
            .await
            .snapshot(read_marker.as_deref());
        let _ = app.emit("timeline-update", &snapshot);
        snapshot
    }

    /// The live observer: every sync update for the room feeds the
    /// window and the UI — timeline events into the window, typing
    /// notices to the UI — until the room is deselected.
    fn observe(
        app: &tauri::AppHandle,
        room: Room,
        selection: Arc<Selection>,
        mut cancel: tokio::sync::watch::Receiver<bool>,
    ) {
        let mut updates = room.subscribe_to_updates();
        let app = app.clone();
        let window = Arc::clone(&selection.window);
        let own_user = room.own_user_id().to_owned();
        tauri::async_runtime::spawn(async move {
            while !*cancel.borrow_and_update() {
                tokio::select! {
                    received = updates.recv() => {
                        let update = match received {
                            Ok(update) => update,
                            Err(error) => {
                                if matches!(error, broadcast::error::RecvError::Closed) {
                                    break;
                                }
                                // Lagged: a batch was dropped; keep observing.
                                continue;
                            }
                        };
                        let RoomUpdate::Joined { updates, .. } = update else {
                            continue;
                        };
                        {
                            let mut window = window.lock().await;
                            window.absorb_live(&room, &updates.timeline.events).await;
                            window.absorb_receipts(&room, &updates.ephemeral).await;
                        }
                        if let Some(typing) =
                            typing_update(&room, &own_user, &updates.ephemeral).await
                        {
                            let _ = app.emit("typing-update", &typing);
                        }
                        let _ = Self::emit(&app, &selection, &room).await;
                    }
                    _ = cancel.changed() => break,
                }
            }
        });
    }
}

/// The open thread's live panel: its window plus the signal that ends
/// its observer when the thread closes.
struct ThreadSelection {
    window: Arc<tokio::sync::Mutex<ThreadWindow>>,
    cancel: tokio::sync::watch::Sender<bool>,
}

/// The shell's thread state: the thread the UI shows, its window fed by
/// fetches and a live observer, emitted to the UI as `thread-update`
/// events — plus the room's thread list, emitted as `thread-list-update`.
#[derive(Default)]
pub struct ThreadHub {
    selection: Mutex<Option<Arc<ThreadSelection>>>,
    /// The room's open thread list, if the UI shows one. It carries no
    /// observer: the list refreshes when it opens or loads more.
    list: Mutex<Option<Arc<tokio::sync::Mutex<ThreadListWindow>>>>,
}

impl ThreadHub {
    /// Open a thread: seed its window — root first, latest replies below
    /// — emit the snapshot, and start observing live replies for it. The
    /// previous thread's observer ends.
    async fn open(
        &self,
        app: &tauri::AppHandle,
        client: &Client,
        room_id: &str,
        root_event_id: &str,
    ) -> Result<ThreadSnapshot, String> {
        let room = TimelineHub::room(client, room_id)?;
        let root = ruma::EventId::parse(root_event_id).map_err(|source| source.to_string())?;

        // Opening another thread ends the previous one's observer.
        if let Some(previous) = self.selection.lock().unwrap().take() {
            let _ = previous.cancel.send(true);
        }

        let mut window = ThreadWindow::new(room_id, root);
        if let Some(user) = client.user_id() {
            window.set_own_user(user.to_owned());
        }
        window
            .fetch_initial(client)
            .await
            .map_err(|source| source.to_string())?;

        let (cancel, cancel_rx) = tokio::sync::watch::channel(false);
        let selection = Arc::new(ThreadSelection {
            window: Arc::new(tokio::sync::Mutex::new(window)),
            cancel,
        });
        let snapshot = Self::emit(app, &selection).await;
        Self::observe(app, room, Arc::clone(&selection), cancel_rx);
        *self.selection.lock().unwrap() = Some(selection);
        Ok(snapshot)
    }

    /// The next page of older replies for the open thread.
    async fn load_older(
        &self,
        app: &tauri::AppHandle,
        client: &Client,
    ) -> Result<ThreadSnapshot, String> {
        let selection = self.selected().ok_or("no thread is open")?;
        {
            let mut window = selection.window.lock().await;
            if window.has_more_history() {
                window
                    .fetch_older(client)
                    .await
                    .map_err(|source| source.to_string())?;
            }
        }
        Ok(Self::emit(app, &selection).await)
    }

    /// End the open thread and its observer — sign-out tears the thread
    /// state down with the client.
    fn clear(&self) {
        if let Some(selection) = self.selection.lock().unwrap().take() {
            let _ = selection.cancel.send(true);
        }
        self.clear_list();
    }

    fn selected(&self) -> Option<Arc<ThreadSelection>> {
        self.selection.lock().unwrap().clone()
    }

    /// Open a room's thread list: fetch its most recent threads and
    /// emit the snapshot. Opening another list replaces this one — and
    /// the thread behind it ends, since the panel now shows the list.
    async fn open_list(
        &self,
        app: &tauri::AppHandle,
        client: &Client,
        room_id: &str,
        filter: ThreadFilter,
    ) -> Result<ThreadListSnapshot, String> {
        if let Some(previous) = self.selection.lock().unwrap().take() {
            let _ = previous.cancel.send(true);
        }
        self.clear_list();

        let mut window = ThreadListWindow::new(room_id, filter);
        window
            .fetch_initial(client)
            .await
            .map_err(|source| source.to_string())?;
        let window = Arc::new(tokio::sync::Mutex::new(window));
        let snapshot = Self::emit_list(app, &window).await;
        *self.list.lock().unwrap() = Some(window);
        Ok(snapshot)
    }

    /// The next page of older-activity threads for the open list.
    async fn load_more_list(
        &self,
        app: &tauri::AppHandle,
        client: &Client,
    ) -> Result<ThreadListSnapshot, String> {
        let window = self.list_window().ok_or("no thread list is open")?;
        {
            let mut window = window.lock().await;
            if window.has_more_history() {
                window
                    .fetch_older(client)
                    .await
                    .map_err(|source| source.to_string())?;
            }
        }
        Ok(Self::emit_list(app, &window).await)
    }

    /// End the open thread list.
    fn clear_list(&self) {
        *self.list.lock().unwrap() = None;
    }

    fn list_window(&self) -> Option<Arc<tokio::sync::Mutex<ThreadListWindow>>> {
        self.list.lock().unwrap().clone()
    }

    /// The list's current snapshot to the UI.
    async fn emit_list(
        app: &tauri::AppHandle,
        window: &Arc<tokio::sync::Mutex<ThreadListWindow>>,
    ) -> ThreadListSnapshot {
        let snapshot = window.lock().await.snapshot();
        let _ = app.emit("thread-list-update", &snapshot);
        snapshot
    }

    /// The window's current snapshot to the UI.
    async fn emit(app: &tauri::AppHandle, selection: &ThreadSelection) -> ThreadSnapshot {
        let snapshot = selection.window.lock().await.snapshot();
        let _ = app.emit("thread-update", &snapshot);
        snapshot
    }

    /// The live observer: sync updates for the room feed the thread
    /// window — replies to this thread join it — until the thread
    /// closes.
    fn observe(
        app: &tauri::AppHandle,
        room: Room,
        selection: Arc<ThreadSelection>,
        mut cancel: tokio::sync::watch::Receiver<bool>,
    ) {
        let mut updates = room.subscribe_to_updates();
        let app = app.clone();
        let window = Arc::clone(&selection.window);
        tauri::async_runtime::spawn(async move {
            while !*cancel.borrow_and_update() {
                tokio::select! {
                    received = updates.recv() => {
                        let update = match received {
                            Ok(update) => update,
                            Err(error) => {
                                if matches!(error, broadcast::error::RecvError::Closed) {
                                    break;
                                }
                                // Lagged: a batch was dropped; keep observing.
                                continue;
                            }
                        };
                        let RoomUpdate::Joined { updates, .. } = update else {
                            continue;
                        };
                        {
                            let mut window = window.lock().await;
                            window.absorb_live(&room, &updates.timeline.events).await;
                        }
                        // A thread closing while this batch was in
                        // flight ends the emission with it: the UI must
                        // not see a late snapshot of a thread it no
                        // longer shows.
                        if *cancel.borrow() {
                            break;
                        }
                        let _ = Self::emit(&app, &selection).await;
                    }
                    _ = cancel.changed() => break,
                }
            }
        });
    }
}

/// The room's typing notice from a sync update's ephemeral events: the
/// display names of everyone typing but the user. `None` when the
/// update carried no typing event — the UI acts on actual notices only.
async fn typing_update(
    room: &Room,
    own_user: &ruma::UserId,
    ephemeral: &[ruma::serde::Raw<ruma::events::AnySyncEphemeralRoomEvent>],
) -> Option<TypingUpdate> {
    let mut names = Vec::new();
    let mut saw_typing = false;
    for event in ephemeral {
        let Ok(ruma::events::AnySyncEphemeralRoomEvent::Typing(typing)) = event.deserialize()
        else {
            continue;
        };
        saw_typing = true;
        for user_id in &typing.content.user_ids {
            if user_id == own_user {
                continue;
            }
            let name = match room.get_member_no_sync(user_id).await {
                Ok(Some(member)) => member
                    .display_name()
                    .map(str::to_string)
                    .unwrap_or_else(|| user_id.localpart().to_string()),
                _ => user_id.localpart().to_string(),
            };
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    saw_typing.then(|| TypingUpdate {
        room_id: room.room_id().to_string(),
        names,
    })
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
    // Only a fresh restore starts a sync loop; a re-run over the live
    // session keeps its loop running.
    let was_live = state.client().is_some();
    let info = state.resume().await?;
    if !was_live && let (Some(_), Some(client)) = (&info, state.client()) {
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

/// The gates on the unverified-session warnings: whether the account has
/// cross-signing keys and whether this device is trusted itself.
#[tauri::command]
pub async fn security_status(
    state: State<'_, ShellState>,
) -> Result<devices::SecurityStatus, String> {
    let client = state.client().ok_or("not signed in")?;
    Ok(devices::security_status(&client).await)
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

/// Create the account's cross-signing keys, if it lacks them — the password
/// confirms the interactive auth the homeserver requires for the upload.
#[tauri::command]
pub async fn bootstrap_cross_signing(
    state: State<'_, ShellState>,
    password: String,
) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    encryption::bootstrap_cross_signing(&client, &password)
        .await
        .map_err(|source| source.to_string())
}

/// Enable encryption in an existing room — the `m.room.encryption` state
/// event the UI sends after its confirmation, element's security settings
/// flow. Irreversible and forward-only.
#[tauri::command]
pub async fn enable_encryption(
    state: State<'_, ShellState>,
    room_id: String,
) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    encryption::enable_encryption(&client, &room_id)
        .await
        .map_err(|source| source.to_string())
}

/// Create a room from the dialog's fields; the new room's ID comes back
/// so the UI can select it.
#[tauri::command]
pub async fn create_room(
    state: State<'_, ShellState>,
    name: String,
    topic: Option<String>,
    is_public: bool,
    room_alias: Option<String>,
    encrypted: bool,
) -> Result<String, String> {
    let client = state.client().ok_or("not signed in")?;
    rooms::create_room(
        &client,
        &rooms::CreateRoomOptions {
            name,
            topic,
            is_public,
            room_alias,
            encrypted,
        },
    )
    .await
    .map_err(|source| source.to_string())
}

/// Join a room by ID or alias; the room's ID comes back so the UI can
/// select it.
#[tauri::command]
pub async fn join_room(state: State<'_, ShellState>, room: String) -> Result<String, String> {
    let client = state.client().ok_or("not signed in")?;
    rooms::join_room(&client, &room)
        .await
        .map_err(|source| source.to_string())
}

/// Search the homeserver's public room directory — one page of results
/// with the token for the next.
#[tauri::command]
pub async fn search_public_rooms(
    state: State<'_, ShellState>,
    term: String,
    limit: Option<u32>,
    since: Option<String>,
) -> Result<rooms::DirectoryPage, String> {
    let client = state.client().ok_or("not signed in")?;
    rooms::search_public_rooms(&client, &term, limit.unwrap_or(20), since.as_deref())
        .await
        .map_err(|source| source.to_string())
}

/// Resolve the invite preview's details: who invited, and why.
#[tauri::command]
pub async fn invite_details(
    state: State<'_, ShellState>,
    room: String,
) -> Result<rooms::InviteDetails, String> {
    let client = state.client().ok_or("not signed in")?;
    rooms::invite_details(&client, &room)
        .await
        .map_err(|source| source.to_string())
}

/// Accept an invite; the room's ID comes back so the UI can open its
/// now-joined timeline.
#[tauri::command]
pub async fn accept_invite(state: State<'_, ShellState>, room: String) -> Result<String, String> {
    let client = state.client().ok_or("not signed in")?;
    rooms::accept_invite(&client, &room)
        .await
        .map_err(|source| source.to_string())
}

/// Decline an invite — the room is left and forgotten, dropping out of
/// the list.
#[tauri::command]
pub async fn decline_invite(state: State<'_, ShellState>, room: String) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    rooms::decline_invite(&client, &room)
        .await
        .map_err(|source| source.to_string())
}

/// Leave a room — the room list drops it on the next rebuild.
#[tauri::command]
pub async fn leave_room(state: State<'_, ShellState>, room: String) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    rooms::leave_room(&client, &room)
        .await
        .map_err(|source| source.to_string())
}

/// Forget a room you have left — it drops out of the store entirely.
#[tauri::command]
pub async fn forget_room(state: State<'_, ShellState>, room: String) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    rooms::forget_room(&client, &room)
        .await
        .map_err(|source| source.to_string())
}

/// Mark the room unread or read — the `m.marked_unread` room account
/// data, as element's room-menu actions write it.
#[tauri::command]
pub async fn set_marked_unread(
    state: State<'_, ShellState>,
    room: String,
    unread: bool,
) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    rooms::set_marked_unread(&client, &room, unread)
        .await
        .map_err(|source| source.to_string())
}

/// Clear the room's unread state: the flag goes, and — when the store
/// knows the latest event — a read receipt and the fully-read marker
/// acknowledge it.
#[tauri::command]
pub async fn clear_room_unread(state: State<'_, ShellState>, room: String) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    rooms::clear_room_unread(&client, &room)
        .await
        .map_err(|source| source.to_string())
}

/// The room's member list for the People panel, each row stamped with
/// its presence: sliding sync carries no presence channel, so the
/// presence module pulls states from the homeserver, TTL-cached.
#[tauri::command]
pub async fn list_members(
    state: State<'_, ShellState>,
    room: String,
) -> Result<Vec<MemberInfo>, String> {
    let client = state.client().ok_or("not signed in")?;
    let mut members = members::list_members(&client, &room)
        .await
        .map_err(|source| source.to_string())?;
    let mut cache = state.presence_cache.lock().await;
    presence::enrich_members(&client, &mut cache, &mut members).await;
    Ok(members)
}

/// Kick a member — element's "Remove from room", reason optional.
#[tauri::command]
pub async fn kick_member(
    state: State<'_, ShellState>,
    room: String,
    user_id: String,
    reason: Option<String>,
) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    members::kick_member(&client, &room, &user_id, reason.as_deref())
        .await
        .map_err(|source| source.to_string())
}

/// Ban a member, reason optional.
#[tauri::command]
pub async fn ban_member(
    state: State<'_, ShellState>,
    room: String,
    user_id: String,
    reason: Option<String>,
) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    members::ban_member(&client, &room, &user_id, reason.as_deref())
        .await
        .map_err(|source| source.to_string())
}

/// Invite a user by address.
#[tauri::command]
pub async fn invite_member(
    state: State<'_, ShellState>,
    room: String,
    user_id: String,
) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    members::invite_member(&client, &room, &user_id)
        .await
        .map_err(|source| source.to_string())
}

/// Start (or reuse) a DM with the given user; the reply is its room ID.
#[tauri::command]
pub async fn start_dm(state: State<'_, ShellState>, user_id: String) -> Result<String, String> {
    let client = state.client().ok_or("not signed in")?;
    dms::start_dm(&client, &user_id)
        .await
        .map_err(|source| source.to_string())
}

/// The room's settings for the settings dialog.
#[tauri::command]
pub async fn room_settings(
    state: State<'_, ShellState>,
    room: String,
) -> Result<RoomSettings, String> {
    let client = state.client().ok_or("not signed in")?;
    room_settings::read_settings(&client, &room)
        .await
        .map_err(|source| source.to_string())
}

/// Set the room name.
#[tauri::command]
pub async fn set_room_name(
    state: State<'_, ShellState>,
    room: String,
    name: String,
) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    room_settings::set_room_name(&client, &room, &name)
        .await
        .map_err(|source| source.to_string())
}

/// Set the room topic.
#[tauri::command]
pub async fn set_room_topic(
    state: State<'_, ShellState>,
    room: String,
    topic: String,
) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    room_settings::set_room_topic(&client, &room, &topic)
        .await
        .map_err(|source| source.to_string())
}

/// Upload an image as the room avatar: the native picker chooses, the
/// bytes upload, and the avatar state event carries the mxc URL.
#[tauri::command]
pub async fn upload_room_avatar(
    app: tauri::AppHandle,
    state: State<'_, ShellState>,
    room: String,
) -> Result<(), String> {
    use tauri_plugin_dialog::DialogExt;

    let client = state.client().ok_or("not signed in")?;

    // The dialog's answer arrives through a callback; bridge it into
    // this command with a oneshot, as the media upload does.
    let (sender, receiver) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .add_filter("Image", &["png", "jpg", "jpeg", "gif", "webp"])
        .pick_file(move |chosen| {
            let _ = sender.send(chosen);
        });
    let Some(path) = receiver
        .await
        .map_err(|_| "the file dialog failed".to_string())?
    else {
        return Ok(()); // the user cancelled
    };
    let path = path
        .into_path()
        .map_err(|_| "the file dialog failed".to_string())?;
    let filename = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "avatar".to_string());
    let data = std::fs::read(&path).map_err(|source| source.to_string())?;
    room_settings::set_room_avatar(&client, &room, &filename, data)
        .await
        .map_err(|source| source.to_string())
}

/// Remove the room avatar.
#[tauri::command]
pub async fn remove_room_avatar(state: State<'_, ShellState>, room: String) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    room_settings::remove_room_avatar(&client, &room)
        .await
        .map_err(|source| source.to_string())
}

/// Set who can read the room's history.
#[tauri::command]
pub async fn set_history_visibility(
    state: State<'_, ShellState>,
    room: String,
    visibility: String,
) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    room_settings::set_history_visibility(&client, &room, &visibility)
        .await
        .map_err(|source| source.to_string())
}

/// Enable or disable guest access.
#[tauri::command]
pub async fn set_guest_access(
    state: State<'_, ShellState>,
    room: String,
    allowed: bool,
) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    room_settings::set_guest_access(&client, &room, allowed)
        .await
        .map_err(|source| source.to_string())
}

/// The room's addresses for the settings dialog.
#[tauri::command]
pub async fn room_aliases(
    state: State<'_, ShellState>,
    room: String,
) -> Result<RoomAliases, String> {
    let client = state.client().ok_or("not signed in")?;
    room_aliases::read_aliases(&client, &room)
        .await
        .map_err(|source| source.to_string())
}

/// Set the room's canonical (main) address; `None` clears it.
#[tauri::command]
pub async fn set_canonical_alias(
    state: State<'_, ShellState>,
    room: String,
    alias: Option<String>,
) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    room_aliases::set_canonical_alias(&client, &room, alias.as_deref())
        .await
        .map_err(|source| source.to_string())
}

/// Add a local directory address for the room.
#[tauri::command]
pub async fn add_room_alias(
    state: State<'_, ShellState>,
    room: String,
    alias: String,
) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    room_aliases::add_room_alias(&client, &room, &alias)
        .await
        .map_err(|source| source.to_string())
}

/// Remove a local directory address from the room.
#[tauri::command]
pub async fn remove_room_alias(state: State<'_, ShellState>, alias: String) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    room_aliases::remove_room_alias(&client, &alias)
        .await
        .map_err(|source| source.to_string())
}

/// Where the account stands with key backup, for the sessions dialog.
#[tauri::command]
pub async fn backup_status(state: State<'_, ShellState>) -> Result<BackupStatus, String> {
    let client = state.client().ok_or("not signed in")?;
    recovery::backup_status(&client)
        .await
        .map_err(|source| source.to_string())
}

/// Enable key backup and secret storage, returning the account's new
/// recovery key — the one time it is handed out. A passphrase, when given,
/// becomes an alternative way to restore.
#[tauri::command]
pub async fn enable_backup(
    state: State<'_, ShellState>,
    passphrase: Option<String>,
) -> Result<String, String> {
    let client = state.client().ok_or("not signed in")?;
    recovery::enable_backup(&client, passphrase.as_deref())
        .await
        .map_err(|source| source.to_string())
}

/// Restore the account's secrets from the server with a recovery key or
/// passphrase.
#[tauri::command]
pub async fn restore_backup(
    state: State<'_, ShellState>,
    recovery_key: String,
) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    recovery::restore_backup(&client, &recovery_key)
        .await
        .map_err(|source| source.to_string())
}

/// The verification flows still going on, for the sessions dialog and the
/// incoming-request banner.
#[tauri::command]
pub async fn list_verifications(
    state: State<'_, ShellState>,
) -> Result<Vec<VerificationSummary>, String> {
    Ok(state.verification.list())
}

/// Start SAS verification with one of the account's devices — the "verify
/// this session" entry point in the sessions list.
#[tauri::command]
pub async fn start_verification(
    state: State<'_, ShellState>,
    user_id: String,
    device_id: String,
) -> Result<VerificationSummary, String> {
    let client = state.client().ok_or("not signed in")?;
    let user =
        <&ruma::UserId>::try_from(user_id.as_str()).map_err(|_| "that is not a valid user id")?;
    // Device ids carry no syntax the store would reject, so the owned
    // conversion is infallible.
    let device = ruma::OwnedDeviceId::from(device_id.as_str());
    verification::start_verification(&client, &state.verification, user, &device)
        .await
        .map_err(|source| source.to_string())
}

/// Accept an incoming verification request.
#[tauri::command]
pub async fn accept_verification(
    state: State<'_, ShellState>,
    flow_id: String,
) -> Result<(), String> {
    verification::accept_request(&state.verification, &flow_id)
        .await
        .map_err(|source| source.to_string())
}

/// Decline an incoming verification request.
#[tauri::command]
pub async fn decline_verification(
    state: State<'_, ShellState>,
    flow_id: String,
) -> Result<(), String> {
    verification::decline_request(&state.verification, &flow_id)
        .await
        .map_err(|source| source.to_string())
}

/// Start the short-auth-string comparison once both sides are ready.
#[tauri::command]
pub async fn start_sas(state: State<'_, ShellState>, flow_id: String) -> Result<(), String> {
    verification::start_sas(&state.verification, &flow_id)
        .await
        .map_err(|source| source.to_string())
}

/// Confirm that the compared short auth strings match.
#[tauri::command]
pub async fn confirm_sas(state: State<'_, ShellState>, flow_id: String) -> Result<(), String> {
    verification::sas_confirm(&state.verification, &flow_id)
        .await
        .map_err(|source| source.to_string())
}

/// Report that the compared short auth strings do not match, cancelling
/// the flow.
#[tauri::command]
pub async fn mismatch_sas(state: State<'_, ShellState>, flow_id: String) -> Result<(), String> {
    verification::sas_mismatch(&state.verification, &flow_id)
        .await
        .map_err(|source| source.to_string())
}

/// Cancel the short-auth-string comparison.
#[tauri::command]
pub async fn cancel_sas(state: State<'_, ShellState>, flow_id: String) -> Result<(), String> {
    verification::sas_cancel(&state.verification, &flow_id)
        .await
        .map_err(|source| source.to_string())
}

/// Sign out: stop the sync loop, invalidate the token, wipe the local
/// session and SDK store, forget the live client.
#[tauri::command]
pub async fn logout(state: State<'_, ShellState>) -> Result<(), String> {
    state.sync.stop();
    state.timelines.clear();
    state.threads.clear();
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

/// Create a space through element's space dialog values.
#[tauri::command]
pub async fn create_space(
    state: State<'_, ShellState>,
    name: String,
    topic: Option<String>,
    is_public: bool,
    room_alias: Option<String>,
) -> Result<String, String> {
    let client = state.client().ok_or("not signed in")?;
    spaces::create_space(
        &client,
        &spaces::CreateSpaceOptions {
            name,
            topic,
            is_public,
            room_alias,
        },
    )
    .await
    .map_err(|source| source.to_string())
}

/// Advertise a room as a child of the space.
#[tauri::command]
pub async fn add_room_to_space(
    state: State<'_, ShellState>,
    space_id: String,
    child_room_id: String,
) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    spaces::add_room_to_space(&client, &space_id, &child_room_id)
        .await
        .map_err(|source| source.to_string())
}

/// Stop advertising a room as a child of the space.
#[tauri::command]
pub async fn remove_room_from_space(
    state: State<'_, ShellState>,
    space_id: String,
    child_room_id: String,
) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    spaces::remove_room_from_space(&client, &space_id, &child_room_id)
        .await
        .map_err(|source| source.to_string())
}

/// The space's direct children, for the manage dialog.
#[tauri::command]
pub async fn list_space_children(
    state: State<'_, ShellState>,
    space_id: String,
) -> Result<Vec<spaces::SpaceChildInfo>, String> {
    let client = state.client().ok_or("not signed in")?;
    spaces::list_space_children(&client, &space_id)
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

/// Select a room: fetch its timeline, mark it read, and start feeding
/// `timeline-update` events for it.
#[tauri::command]
pub async fn select_room(
    state: State<'_, ShellState>,
    app: tauri::AppHandle,
    room_id: String,
) -> Result<TimelineSnapshot, String> {
    let client = state.client().ok_or("not signed in")?;
    state.timelines.select(&app, &client, &room_id).await
}

/// The next page of older events for the selected room.
#[tauri::command]
pub async fn load_older_messages(
    state: State<'_, ShellState>,
    app: tauri::AppHandle,
) -> Result<TimelineSnapshot, String> {
    let client = state.client().ok_or("not signed in")?;
    state.timelines.load_older(&app, &client).await
}

/// Jump the main timeline to an event: a context page centred on it
/// replaces the window when the event is not loaded, so the UI can
/// centre on it and highlight it.
#[tauri::command]
pub async fn jump_to_event(
    state: State<'_, ShellState>,
    app: tauri::AppHandle,
    event_id: String,
) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    state
        .timelines
        .jump_to_event(&app, &client, &event_id)
        .await
}

/// Jump back to the room's live edge after a context jump: the latest
/// page replaces the window, which no longer ends at the newest event.
#[tauri::command]
pub async fn jump_to_latest(
    state: State<'_, ShellState>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    state.timelines.jump_to_latest(&app, &client).await
}

/// Open a thread beside the timeline: its root event and replies, with a
/// live observer keeping them current.
#[tauri::command]
pub async fn open_thread(
    state: State<'_, ShellState>,
    app: tauri::AppHandle,
    room_id: String,
    root_event_id: String,
) -> Result<ThreadSnapshot, String> {
    let client = state.client().ok_or("not signed in")?;
    state
        .threads
        .open(&app, &client, &room_id, &root_event_id)
        .await
}

/// The next page of older replies for the open thread.
#[tauri::command]
pub async fn load_thread_older(
    state: State<'_, ShellState>,
    app: tauri::AppHandle,
) -> Result<ThreadSnapshot, String> {
    let client = state.client().ok_or("not signed in")?;
    state.threads.load_older(&app, &client).await
}

/// Close the open thread; its observer ends.
#[tauri::command]
pub async fn close_thread(state: State<'_, ShellState>) -> Result<(), String> {
    state.threads.clear();
    Ok(())
}

/// Open the room's thread list beside the timeline: its most recent
/// threads, with the filter the list shows.
#[tauri::command]
pub async fn open_thread_list(
    state: State<'_, ShellState>,
    app: tauri::AppHandle,
    room_id: String,
    filter: ThreadFilter,
) -> Result<ThreadListSnapshot, String> {
    let client = state.client().ok_or("not signed in")?;
    state
        .threads
        .open_list(&app, &client, &room_id, filter)
        .await
}

/// The next page of older-activity threads for the open thread list.
#[tauri::command]
pub async fn load_more_thread_list(
    state: State<'_, ShellState>,
    app: tauri::AppHandle,
) -> Result<ThreadListSnapshot, String> {
    let client = state.client().ok_or("not signed in")?;
    state.threads.load_more_list(&app, &client).await
}

/// Send a message in the selected room. `reply_event_id` and
/// `reply_sender` come in pairs when the message is a reply. With no
/// reply target and `thread_root` set, the message goes into the open
/// thread — the composer's thread mode, as element's thread view
/// composes.
#[tauri::command]
pub async fn send_message(
    state: State<'_, ShellState>,
    app: tauri::AppHandle,
    text: String,
    reply_event_id: Option<String>,
    reply_sender: Option<String>,
    thread_root: Option<String>,
) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    let reply_to = match (&reply_event_id, &reply_sender) {
        (Some(event_id), Some(sender)) => Some(ReplyTarget { event_id, sender }),
        _ => None,
    };
    // A reply target takes precedence — the composer's replies go to
    // the room timeline; otherwise a thread root sends into the open
    // thread.
    if reply_to.is_none()
        && let Some(root) = &thread_root
    {
        return send_thread_message(&state, &app, &client, &text, root).await;
    }
    state
        .timelines
        .send_message(&app, &client, &text, reply_to)
        .await
}

/// Send the composer's text into the open thread: the echo lands in
/// both windows — the panel shows it at once, the room timeline where
/// the server's copy will land — and both emit once the send ends.
async fn send_thread_message(
    state: &State<'_, ShellState>,
    app: &tauri::AppHandle,
    client: &Client,
    text: &str,
    root: &str,
) -> Result<(), String> {
    let thread = state.threads.selected().ok_or("no thread is open")?;
    let room_id = thread.window.lock().await.room_id().to_string();
    let selection = state.timelines.selected().ok_or("no room is selected")?;
    if selection.room_id != room_id {
        return Err(format!("room {room_id} is not the selected one"));
    }
    let room = TimelineHub::room(client, &room_id)?;
    let outcome = {
        // The thread's window locks before the room's, so the thread
        // send and a retry never wait on each other in reverse.
        let mut thread_window = thread.window.lock().await;
        let mut room_window = selection.window.lock().await;
        let fallback = thread_window.fallback_event_id().to_string();
        let thread = sending::ThreadSend {
            root,
            fallback: &fallback,
        };
        sending::send_thread_text(&mut thread_window, &mut room_window, &room, text, thread).await
    };
    TimelineHub::emit(app, &selection, &room).await;
    ThreadHub::emit(app, &thread).await;
    outcome.map(|_| ()).map_err(|source| source.to_string())
}

/// Retry a failed send under its original transaction ID; the echo
/// moves back through `Sending` to its outcome. A thread echo re-sends
/// into its thread — the open thread's window joins it when the thread
/// is still open.
#[tauri::command]
pub async fn retry_message(
    state: State<'_, ShellState>,
    app: tauri::AppHandle,
    echo_event_id: String,
) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    let thread = if state.timelines.echo_is_thread_send(&echo_event_id).await {
        state.threads.selected()
    } else {
        None
    };
    state
        .timelines
        .retry_message(&app, &client, &echo_event_id, thread.as_deref())
        .await
}

/// Pick files and send them as media messages: the native open dialog
/// chooses, each picked file uploads and sends in turn, and the
/// timeline's echoes carry the outcomes. Byte progress goes out as
/// `upload-update` events while the uploads run.
#[tauri::command]
pub async fn upload_media(
    app: tauri::AppHandle,
    state: State<'_, ShellState>,
    reply_event_id: Option<String>,
    reply_sender: Option<String>,
) -> Result<(), String> {
    use tauri_plugin_dialog::DialogExt;

    let client = state.client().ok_or("not signed in")?;
    let selection = state.timelines.selected().ok_or("no room is selected")?;
    let reply_to = match (&reply_event_id, &reply_sender) {
        (Some(event_id), Some(sender)) => Some(ReplyTarget { event_id, sender }),
        _ => None,
    };

    // The dialog's answer arrives through a callback; bridge it into
    // this command with a oneshot, as the save dialog does.
    let (sender, receiver) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .add_filter(
            "Media",
            &[
                "png", "jpg", "jpeg", "gif", "webp", "svg", "mp4", "webm", "mov", "mkv", "ogv",
                "mp3", "ogg", "wav", "m4a", "flac", "aac",
            ],
        )
        .add_filter(
            "Files",
            &[
                "pdf", "zip", "tar", "gz", "bz2", "7z", "txt", "md", "csv", "json", "doc", "docx",
                "xls", "xlsx", "ppt", "pptx", "odt", "ods", "odp", "rtf",
            ],
        )
        .pick_files(move |chosen| {
            let _ = sender.send(chosen);
        });
    let Some(paths) = receiver
        .await
        .map_err(|_| "the file dialog failed".to_string())?
    else {
        return Ok(()); // the user cancelled
    };
    if paths.is_empty() {
        return Ok(());
    }

    // Forward the uploads' byte progress to the UI until they end.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<sending::UploadProgress>();
    let room_id = selection.room_id.clone();
    let app_emit = app.clone();
    let pump = tauri::async_runtime::spawn(async move {
        // The receiver closes once every send has dropped its sender.
        while let Some(update) = rx.recv().await {
            let _ = app_emit.emit(
                "upload-update",
                &UploadUpdate {
                    room_id: room_id.clone(),
                    filename: update.filename,
                    received: update.received,
                    total: update.total,
                },
            );
        }
    });

    // Each picked file uploads and sends on its own; a failure stops
    // the rest — the failed file's echo (or, when the upload itself
    // failed, the command's error) says why.
    let mut outcome = Ok(());
    for chosen in &paths {
        let path = match chosen.clone().into_path() {
            Ok(path) => path,
            Err(source) => {
                outcome = Err(source.to_string());
                break;
            }
        };
        let Some(filename) = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
        else {
            outcome = Err("the picked path has no filename".to_string());
            break;
        };
        let data = match std::fs::read(&path) {
            Ok(data) => data,
            Err(source) => {
                outcome = Err(format!("couldn't read {}: {source}", path.display()));
                break;
            }
        };
        if let Err(source) = state
            .timelines
            .send_media(
                &app,
                &client,
                sending::MediaFile { filename, data },
                reply_to,
                Some(tx.clone()),
            )
            .await
        {
            outcome = Err(source);
            break;
        }
    }
    pump.abort();
    outcome
}

/// One file that came from the webview — pasted into the composer or
/// dropped on the room. The UI holds the bytes but no filesystem path
/// to hand over, so they travel base64-encoded.
#[derive(Debug, Deserialize)]
pub struct WebviewFile {
    filename: String,
    data: String,
}

/// Send files that arrived from the webview as media messages: each
/// file uploads and sends in turn, and the timeline's echoes carry the
/// outcomes. Byte progress goes out as `upload-update` events while the
/// uploads run, as the attach button's uploads do.
#[tauri::command]
pub async fn upload_files(
    app: tauri::AppHandle,
    state: State<'_, ShellState>,
    files: Vec<WebviewFile>,
) -> Result<(), String> {
    use base64::Engine as _;

    let client = state.client().ok_or("not signed in")?;
    let selection = state.timelines.selected().ok_or("no room is selected")?;
    if files.is_empty() {
        return Ok(());
    }

    // Forward the uploads' byte progress to the UI until they end.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<sending::UploadProgress>();
    let room_id = selection.room_id.clone();
    let app_emit = app.clone();
    let pump = tauri::async_runtime::spawn(async move {
        // The receiver closes once every send has dropped its sender.
        while let Some(update) = rx.recv().await {
            let _ = app_emit.emit(
                "upload-update",
                &UploadUpdate {
                    room_id: room_id.clone(),
                    filename: update.filename,
                    received: update.received,
                    total: update.total,
                },
            );
        }
    });

    // Each file uploads and sends on its own; a failure stops the
    // rest — the failed file's echo (or, when the upload itself
    // failed, the command's error) says why.
    let mut outcome = Ok(());
    for file in &files {
        let data = match base64::engine::general_purpose::STANDARD.decode(&file.data) {
            Ok(data) => data,
            Err(source) => {
                outcome = Err(format!("{} did not arrive intact: {source}", file.filename));
                break;
            }
        };
        if let Err(source) = state
            .timelines
            .send_media(
                &app,
                &client,
                sending::MediaFile {
                    filename: file.filename.clone(),
                    data,
                },
                None,
                Some(tx.clone()),
            )
            .await
        {
            outcome = Err(source);
            break;
        }
    }
    pump.abort();
    outcome
}

/// The bundled sticker set for the composer's picker.
#[tauri::command]
pub async fn list_stickers() -> Vec<StickerInfo> {
    taqueti_core::stickers::bundled()
        .iter()
        .map(|sticker| {
            // The picker inlines the art as HTML; the XML declaration
            // would ride along as a bogus comment, so the preview
            // starts at the `<svg` element.
            let svg = String::from_utf8_lossy(sticker.data);
            let svg = match svg.find("<svg") {
                Some(start) => svg[start..].to_string(),
                None => svg.into_owned(),
            };
            StickerInfo {
                id: sticker.id.to_string(),
                name: sticker.name.to_string(),
                svg,
            }
        })
        .collect()
}

/// Send a bundled sticker in the selected room. The shell caches the
/// upload's mxc per sticker, so each sticker uploads once per session.
#[tauri::command]
pub async fn send_sticker(
    app: tauri::AppHandle,
    state: State<'_, ShellState>,
    sticker_id: String,
) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    let sticker = taqueti_core::stickers::find(&sticker_id)
        .ok_or_else(|| format!("no sticker with ID {sticker_id}"))?;
    let cached = state.sticker_cache.lock().unwrap().get(sticker.id).cloned();
    let outcome = state
        .timelines
        .send_sticker(&app, &client, sticker, cached)
        .await;
    // A fresh plaintext upload's mxc goes into the session cache; the
    // failed echo (or the command's error) carries the outcome.
    if let Ok(result) = &outcome
        && let Some(mxc) = &result.uploaded_mxc
    {
        state
            .sticker_cache
            .lock()
            .unwrap()
            .insert(sticker.id.to_string(), mxc.clone());
    }
    outcome.map(|_| ())
}

/// Create a poll in the selected room: a question and its options.
#[tauri::command]
pub async fn create_poll(
    state: State<'_, ShellState>,
    app: tauri::AppHandle,
    question: String,
    answers: Vec<String>,
) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    let answers: Vec<&str> = answers.iter().map(String::as_str).collect();
    state
        .timelines
        .send_poll(&app, &client, &question, &answers)
        .await
}

/// Vote on a poll in the selected room with one answer.
#[tauri::command]
pub async fn vote_poll(
    state: State<'_, ShellState>,
    app: tauri::AppHandle,
    target_event_id: String,
    answer_id: String,
    answer_text: String,
) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    state
        .timelines
        .send_poll_vote(&app, &client, &target_event_id, &answer_id, &answer_text)
        .await
}

/// React to an event in the selected room; the reaction reaches the
/// timeline through sync.
#[tauri::command]
pub async fn react_to_message(
    state: State<'_, ShellState>,
    event_id: String,
    key: String,
) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    let selection = state.timelines.selected().ok_or("no room is selected")?;
    let room = TimelineHub::room(&client, &selection.room_id)?;
    sending::send_reaction(&room, &event_id, &key)
        .await
        .map_err(|source| source.to_string())
}

/// Edit one of the user's own messages; the edit reaches the timeline
/// through sync.
#[tauri::command]
pub async fn edit_message(
    state: State<'_, ShellState>,
    target_event_id: String,
    text: String,
) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    let selection = state.timelines.selected().ok_or("no room is selected")?;
    let room = TimelineHub::room(&client, &selection.room_id)?;
    sending::send_edit(&room, &target_event_id, &text)
        .await
        .map_err(|source| source.to_string())
}

/// Send or clear a typing notice in the selected room; the notice
/// expires server-side after a few seconds.
#[tauri::command]
pub async fn set_typing(state: State<'_, ShellState>, typing: bool) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    let selection = state.timelines.selected().ok_or("no room is selected")?;
    let room = TimelineHub::room(&client, &selection.room_id)?;
    sending::set_typing(&room, typing)
        .await
        .map_err(|source| source.to_string())
}

/// Render composer text the way it will send: the markdown HTML, or the
/// text itself when it carries no markup. The composer's preview shows
/// exactly this.
#[tauri::command]
pub async fn render_markdown(text: String) -> Result<MessageContent, String> {
    Ok(MessageContent::from_markdown(&text))
}

/// Move the selected room's fully-read marker to its newest event —
/// the scroll-to-bottom affordance — and emit the fresh snapshot.
#[tauri::command]
pub async fn mark_room_read(
    state: State<'_, ShellState>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    let client = state.client().ok_or("not signed in")?;
    let selection = state.timelines.selected().ok_or("no room is selected")?;
    let room = TimelineHub::room(&client, &selection.room_id)?;
    let latest = selection
        .window
        .lock()
        .await
        .latest_event_id()
        .map(str::to_string);
    if let Some(latest) = latest {
        sending::send_fully_read(&room, &latest)
            .await
            .map_err(|source| source.to_string())?;
    }
    TimelineHub::emit(&app, &selection, &room).await;
    Ok(())
}

/// What [`request_media`] tells the UI: which URI to track and the
/// download's current state.
#[derive(Debug, Clone, Serialize)]
pub struct RequestedMedia {
    /// The display copy's `mxc://` URI — the thumbnail's when the event
    /// carries one, the full file otherwise.
    pub mxc: String,
    #[serde(rename = "download")]
    pub state: MediaState,
}

/// Ensure one event's media is cached so the UI can render it: the
/// timeline's display copy — the thumbnail when the event carries one,
/// the full file otherwise — or, with `full`, the full file for the
/// lightbox. The UI asks by event ID; the shell resolves the full
/// [`ruma::events::room::MediaSource`] — encrypted key material
/// included — from the selected room's window, keeping crypto out of
/// IPC. Progress and the outcome arrive as `media-update` events.
#[tauri::command]
pub async fn request_media(
    state: State<'_, ShellState>,
    event_id: String,
    full: bool,
) -> Result<RequestedMedia, String> {
    let client = state.client().ok_or("not signed in")?;
    let selection = state.timelines.selected().ok_or("no room is selected")?;

    let (mxc, source, filename) = {
        let window = selection.window.lock().await;
        let media = window
            .media_of(&event_id)
            .ok_or_else(|| format!("event {event_id} has no media"))?;
        let source = if full {
            media.source.as_ref()
        } else {
            // The timeline renders the thumbnail when present; the full
            // file only matters to the lightbox.
            media.thumbnail.as_ref().or(media.source.as_ref())
        }
        .ok_or_else(|| format!("event {event_id} has no media file"))?;
        let mxc = source_mxc(source).ok_or("media source carries no mxc URI")?;
        (mxc.to_string(), source.clone(), cache_filename(&media.info))
    };

    let download = state
        .media
        .request(&client, &mxc, source, filename.as_deref());
    Ok(RequestedMedia {
        mxc,
        state: download,
    })
}

/// Ensure a link preview's image is cached. The UI asks by the event
/// and the preview's matched URL; the shell resolves the image's
/// [`ruma::events::room::MediaSource`] — encrypted key material
/// included — from the selected room's window. Preview banners are
/// small by CSS, so the full file is the download; the queue dedupes
/// against any request already in flight.
#[tauri::command]
pub async fn request_preview_media(
    state: State<'_, ShellState>,
    event_id: String,
    link: String,
) -> Result<RequestedMedia, String> {
    let client = state.client().ok_or("not signed in")?;
    let selection = state.timelines.selected().ok_or("no room is selected")?;

    let (mxc, source) = {
        let window = selection.window.lock().await;
        let image = window
            .preview_image_of(&event_id, &link)
            .ok_or_else(|| format!("event {event_id} has no preview image for {link}"))?;
        let source = &image.source;
        let mxc = source_mxc(source).ok_or("preview image carries no mxc URI")?;
        (mxc.to_string(), source.clone())
    };

    let download = state.media.request(&client, &mxc, source, None);
    Ok(RequestedMedia {
        mxc,
        state: download,
    })
}

/// Save one event's full media file to a location the user picks. A file
/// row's click lands here whether or not the shell has the bytes yet: an
/// uncached file is downloaded first — the queue dedupes against any
/// download already in flight — so one click always ends at the save
/// dialog. The copy reads the cache path the download wrote, re-derived
/// here from the event so no path crosses IPC.
#[tauri::command]
pub async fn download_media(
    app: tauri::AppHandle,
    state: State<'_, ShellState>,
    event_id: String,
) -> Result<(), String> {
    use tauri_plugin_dialog::DialogExt;

    let selection = state.timelines.selected().ok_or("no room is selected")?;
    let (path, default_name, mxc, source, filename) = {
        let window = selection.window.lock().await;
        let media = window
            .media_of(&event_id)
            .ok_or_else(|| format!("event {event_id} has no media"))?;
        let source = media
            .source
            .as_ref()
            .ok_or_else(|| format!("event {event_id} has no media file"))?
            .clone();
        let mxc = source_mxc(&source)
            .ok_or("media source carries no mxc URI")?
            .to_string();
        let filename = cache_filename(&media.info);
        let path = state
            .media
            .cache_path(&mxc, filename.as_deref())
            .map_err(|err| err.to_string())?;
        let default_name = filename.clone().unwrap_or_else(|| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "media".to_string())
        });
        (path, default_name, mxc, source, filename)
    };

    if !path.is_file() {
        let client = state.client().ok_or("not signed in")?;
        state
            .media
            .ensure(&client, &mxc, source, filename.as_deref())
            .await?;
    }
    if !path.is_file() {
        return Err("the media is not cached yet".to_string());
    }

    // The native save dialog hands its answer to a callback; bridge it
    // into this async command with a oneshot.
    let (sender, receiver) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_file_name(&default_name)
        .save_file(move |chosen| {
            let _ = sender.send(chosen);
        });
    let destination = receiver
        .await
        .map_err(|_| "the save dialog failed".to_string())?;
    let Some(destination) = destination else {
        return Ok(()); // the user cancelled
    };
    let destination = destination.into_path().map_err(|err| err.to_string())?;

    std::fs::copy(&path, &destination).map_err(|err| format!("couldn't save the file: {err}"))?;
    Ok(())
}

/// The `mxc://` URI a media source points at, encrypted files included.
fn source_mxc(source: &ruma::events::room::MediaSource) -> Option<&str> {
    match source {
        ruma::events::room::MediaSource::Plain(uri) => Some(uri.as_str()),
        ruma::events::room::MediaSource::Encrypted(file) => Some(file.url.as_str()),
    }
}

/// The filename the cache path takes its extension from: the uploaded
/// filename when it carries one, else a synthetic name from the
/// mimetype. The asset protocol serves content types by extension, and
/// `<img>` rendering plus `<audio>`/`<video>` playback depend on a
/// recognisable one.
fn cache_filename(info: &MediaInfo) -> Option<String> {
    if let Some(name) = &info.filename
        && Path::new(name).extension().is_some()
    {
        return Some(name.clone());
    }
    let extension = match info.mimetype.as_deref() {
        Some("image/jpeg") => "jpg",
        Some("image/png") => "png",
        Some("image/gif") => "gif",
        Some("image/webp") => "webp",
        Some("image/svg+xml") => "svg",
        Some("video/mp4") => "mp4",
        Some("video/webm") => "webm",
        Some("video/ogg") => "ogv",
        Some("video/quicktime") => "mov",
        Some("video/x-matroska") => "mkv",
        Some("audio/mpeg") => "mp3",
        Some("audio/mp4") | Some("audio/m4a") => "m4a",
        Some("audio/ogg") | Some("audio/opus") => "ogg",
        Some("audio/webm") => "webm",
        Some("audio/wav") | Some("audio/x-wav") => "wav",
        Some("audio/flac") => "flac",
        Some("audio/aac") => "aac",
        _ => return None,
    };
    Some(format!("media.{extension}"))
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
        let media_cache = MediaCache::new(paths.media_cache_dir("work"), 0);
        let state = ShellState::with_secrets(
            &paths,
            "work",
            Arc::new(MemorySecretStore::default()),
            media_cache,
        );
        (dir, state)
    }

    #[test]
    fn source_mxc_reads_both_variants() {
        let plain = ruma::events::room::MediaSource::Plain(ruma::OwnedMxcUri::from(
            "mxc://example.org/abc",
        ));
        assert_eq!(
            source_mxc(&plain),
            Some("mxc://example.org/abc"),
            "a plain source's URI is the media ID"
        );

        let encrypted = ruma::events::room::MediaSource::Encrypted(Box::new(
            ruma::events::room::EncryptedFile::new(
                ruma::OwnedMxcUri::from("mxc://example.org/def"),
                ruma::events::room::EncryptedFileInfo::V2(
                    ruma::events::room::V2EncryptedFileInfo::encode([7u8; 32], [3u8; 16]),
                ),
                ruma::events::room::EncryptedFileHashes::with_sha256([9u8; 32]),
            ),
        ));
        assert_eq!(source_mxc(&encrypted), Some("mxc://example.org/def"));
    }

    #[test]
    fn cache_filename_prefers_the_uploaded_name() {
        let named = MediaInfo {
            filename: Some("photo.jpg".to_string()),
            mimetype: Some("image/png".to_string()),
            ..MediaInfo::default()
        };
        assert_eq!(cache_filename(&named).as_deref(), Some("photo.jpg"));

        let bare = MediaInfo {
            mimetype: Some("image/gif".to_string()),
            ..MediaInfo::default()
        };
        assert_eq!(cache_filename(&bare).as_deref(), Some("media.gif"));

        // Playback mimetypes get a recognisable extension too: the asset
        // protocol serves content types by it.
        let voice = MediaInfo {
            mimetype: Some("audio/ogg".to_string()),
            ..MediaInfo::default()
        };
        assert_eq!(cache_filename(&voice).as_deref(), Some("media.ogg"));

        let unknown = MediaInfo::default();
        assert_eq!(cache_filename(&unknown), None);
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

    #[tokio::test]
    async fn end_dead_session_wipes_the_session_and_forgets_the_client() {
        let (_dir, state) = state();
        state.secrets().set("session", STORED_SESSION).unwrap();
        state.resume().await.unwrap().expect("restored");
        let store_dir = state.sdk_store_dir().to_path_buf();
        assert!(store_dir.exists(), "restoring builds the SDK store");
        assert!(state.session_info.lock().unwrap().is_some());

        state.end_dead_session();

        assert!(state.client().is_none());
        assert!(state.session_info.lock().unwrap().is_none());
        assert!(state.secrets().get("session").unwrap().is_none());
        assert!(!store_dir.exists());
    }

    #[tokio::test]
    async fn resume_keeps_a_live_session_instead_of_rebuilding() {
        let (_dir, state) = state();
        state.secrets().set("session", STORED_SESSION).unwrap();
        let first = state.resume().await.unwrap().expect("restored");

        // A webview reload re-runs the UI's startup effect. The second
        // resume must hand back the live session even though the keyring
        // has since become unreadable: rebuilding from it would kill a
        // session that is still working.
        state.secrets().set("session", "not json").unwrap();

        let second = state.resume().await.unwrap().expect("live session");
        assert_eq!(second, first);
        assert!(state.client().is_some());
        assert!(
            state.secrets().get("session").unwrap().is_some(),
            "a live resume leaves the keyring alone"
        );
    }

    /// A client restored offline from [`STORED_SESSION`]; the homeserver
    /// URL is a dead port on purpose — restoring needs no network.
    async fn restored_client(dir: &tempfile::TempDir) -> (PersistedSession, Client) {
        let persisted: PersistedSession = serde_json::from_str(STORED_SESSION).unwrap();
        let client = session::restore_client(&persisted, &dir.path().join("sdk"))
            .await
            .unwrap();
        (persisted, client)
    }

    #[tokio::test]
    async fn persist_client_session_writes_the_clients_current_session() {
        let dir = tempfile::tempdir().unwrap();
        let (persisted, client) = restored_client(&dir).await;
        let secrets = MemorySecretStore::default();

        persist_client_session(&client, &secrets, &persisted.homeserver_url).unwrap();

        assert_eq!(session::load(&secrets).unwrap(), Some(persisted));
    }

    #[tokio::test]
    async fn session_persistence_attaches_once_per_client() {
        let dir = tempfile::tempdir().unwrap();
        let (persisted, client) = restored_client(&dir).await;
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::default());

        attach_session_persistence(&client, secrets.clone(), persisted.homeserver_url.clone())
            .unwrap();
        // The SDK's callback cells are one-shot: a second attach errors.
        assert!(attach_session_persistence(&client, secrets, persisted.homeserver_url).is_err());
    }
}
