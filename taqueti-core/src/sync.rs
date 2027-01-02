//! Sync service: keeps the client in sync with the homeserver.
//!
//! Strategy (docs/architecture.md §3.1): MSC4186 sliding sync when the
//! homeserver advertises it, sync v2 otherwise. The service owns the sync
//! loop — including reconnects with exponential backoff and jitter. Auth
//! failures (expired or revoked tokens, deactivated accounts) are fatal:
//! retrying cannot fix them, so the loop stops and reports them instead.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use matrix_sdk::{
    Client,
    config::SyncSettings,
    sliding_sync::{
        SlidingSync, SlidingSyncList, SlidingSyncListBuilder, SlidingSyncMode, Version,
    },
};
use ruma::{UserId, api::error::ErrorKind, assign, events::StateEventType};
use serde::Serialize;
use tokio::{sync::mpsc, task::JoinHandle, time::sleep};
use tracing::{info, warn};

/// Sliding sync connection id; MSC4186 limits it to 16 chars.
const SLIDING_SYNC_ID: &str = "taqueti";

/// Rooms fetched per request while the sliding-sync list grows.
const GROW_BATCH: u32 = 50;

/// Long-poll timeout for sync v2.
const LONG_POLL_TIMEOUT: Duration = Duration::from_secs(30);

/// Reconnect backoff defaults: 1s base, doubling up to 30s.
const DEFAULT_BACKOFF_BASE: Duration = Duration::from_secs(1);
const DEFAULT_BACKOFF_MAX: Duration = Duration::from_secs(30);

/// Which sync protocol the service settled on for this session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncMode {
    /// MSC4186 sliding sync.
    SlidingSync,
    /// Classic `/sync`.
    SyncV2,
}

/// Progress of the sync loop, for the host to log and forward to the UI.
#[derive(Debug, Clone)]
pub enum SyncEvent {
    /// The loop is up and the protocol has been chosen.
    Started { mode: SyncMode },
    /// A sync response was applied; room data may have changed.
    Updated,
    /// A sync attempt failed; retrying after `delay`.
    Reconnecting { attempt: u32, delay: Duration },
    /// The session is broken (e.g. the token was revoked); not retrying.
    Fatal { error: String },
    /// The loop finished. Emitted after [`SyncEvent::Fatal`]; a
    /// [`SyncService::stop`] aborts the task, which ends the channel
    /// instead of emitting this.
    Stopped,
}

/// Snapshot of the sync loop's state, readable at any time.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SyncStatus {
    /// The loop is running (false while stopped or after a fatal error).
    pub running: bool,
    /// The chosen protocol, once detection finished.
    pub mode: Option<SyncMode>,
    /// True while waiting out a reconnect backoff.
    pub reconnecting: bool,
    /// Consecutive failed attempts since the last success.
    pub attempt: u32,
    /// The last error seen, retryable or fatal, for display.
    pub last_error: Option<String>,
}

/// Why a sync attempt failed.
struct AttemptFailure {
    /// Human-readable error, for logs and status.
    error: String,
    /// True when retrying cannot help (auth/session problems).
    fatal: bool,
}

impl AttemptFailure {
    fn from_sdk(error: matrix_sdk::Error) -> Self {
        Self {
            error: error.to_string(),
            fatal: fatal_reason(&error).is_some(),
        }
    }

    fn plain(error: impl std::fmt::Display) -> Self {
        Self {
            error: error.to_string(),
            fatal: false,
        }
    }
}

/// Drives the sync loop for one client.
///
/// [`SyncService::start`] spawns the loop; [`SyncService::stop`] ends it.
/// Starting twice replaces the previous loop. The service is cheap to clone
/// and shares its state.
#[derive(Debug, Clone)]
pub struct SyncService {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    /// Bumped by every start/stop so a stale task can never write status
    /// over its replacement.
    generation: AtomicU64,
    task: Mutex<Option<JoinHandle<()>>>,
    status: Mutex<SyncStatus>,
    backoff: Mutex<Backoff>,
}

impl Default for SyncService {
    fn default() -> Self {
        Self::new()
    }
}

impl SyncService {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                generation: AtomicU64::new(0),
                task: Mutex::new(None),
                status: Mutex::new(SyncStatus::default()),
                backoff: Mutex::new(Backoff {
                    base: DEFAULT_BACKOFF_BASE,
                    max: DEFAULT_BACKOFF_MAX,
                }),
            }),
        }
    }

    /// Override the reconnect backoff bounds; tests use short delays.
    pub fn with_backoff(self, base: Duration, max: Duration) -> Self {
        *self.inner.backoff.lock().expect("sync backoff lock") = Backoff { base, max };
        self
    }

    /// Start the sync loop in the background, replacing any running one.
    ///
    /// Events are sent to `events`; the sender is consumed so the receiver
    /// sees the channel close when the loop ends. Must run inside a Tokio
    /// runtime context.
    pub fn start(
        &self,
        client: Client,
        events: mpsc::UnboundedSender<SyncEvent>,
    ) -> Result<(), SyncError> {
        if tokio::runtime::Handle::try_current().is_err() {
            return Err(SyncError::NoRuntime);
        }

        let generation = self.begin_generation();
        // Supersede any previous loop so two never sync the same client.
        if let Some(previous) = self.inner.task.lock().expect("sync task lock").take() {
            previous.abort();
        }
        let inner = Arc::clone(&self.inner);
        let handle = tokio::spawn(async move {
            run(client, events, inner, generation).await;
        });
        *self.inner.task.lock().expect("sync task lock") = Some(handle);
        Ok(())
    }

    /// Start the loop and hand back its event stream. The receiver sees
    /// the channel close when the loop ends.
    pub fn start_stream(
        &self,
        client: Client,
    ) -> Result<mpsc::UnboundedReceiver<SyncEvent>, SyncError> {
        let (events, rx) = mpsc::unbounded_channel();
        self.start(client, events)?;
        Ok(rx)
    }

    /// Stop the loop. In-flight requests are dropped at their next await
    /// point; the loop never starts another iteration. Idempotent.
    pub fn stop(&self) {
        self.begin_generation();
        if let Some(handle) = self.inner.task.lock().expect("sync task lock").take() {
            handle.abort();
        }
        self.update_status(|status| {
            status.running = false;
            status.reconnecting = false;
        });
    }

    /// Current loop state.
    pub fn status(&self) -> SyncStatus {
        self.inner.status.lock().expect("sync status lock").clone()
    }

    /// Whether the loop is currently running.
    pub fn is_running(&self) -> bool {
        self.status().running
    }

    /// Invalidate the previous generation, reset the status to a fresh
    /// running state, and hand the new generation to the caller.
    fn begin_generation(&self) -> u64 {
        let generation = self.inner.generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.update_status(|status| {
            *status = SyncStatus {
                running: true,
                ..Default::default()
            };
        });
        generation
    }

    fn update_status(&self, update: impl FnOnce(&mut SyncStatus)) {
        update(&mut self.inner.status.lock().expect("sync status lock"));
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error("sync needs a Tokio runtime context")]
    NoRuntime,
}

/// Exponential backoff with a small jitter so retries do not bunch up.
#[derive(Debug)]
struct Backoff {
    base: Duration,
    max: Duration,
}

impl Backoff {
    fn delay_for(&self, attempt: u32) -> Duration {
        let factor = 2u32.saturating_pow(attempt.saturating_sub(1)).min(1024);
        let delay = self.base.saturating_mul(factor).min(self.max);
        // Jitter keeps clients from reconnecting in lockstep; it stays
        // within a quarter of the base delay.
        let jitter_span = (self.base / 4).as_nanos().max(1) as u64;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos() as u64)
            .unwrap_or(0);
        delay + Duration::from_nanos(nanos % jitter_span)
    }
}

async fn run(
    client: Client,
    events: mpsc::UnboundedSender<SyncEvent>,
    inner: Arc<Inner>,
    generation: u64,
) {
    let (mode, version) = detect_mode(&client).await;
    update_status(&inner, generation, |status| {
        status.mode = Some(mode);
    });
    emit(&events, SyncEvent::Started { mode });
    info!(?mode, "sync loop starting");

    let user_id = match client.user_id() {
        Some(user_id) => user_id.to_owned(),
        None => {
            update_status(&inner, generation, |status| {
                status.running = false;
            });
            emit(
                &events,
                SyncEvent::Fatal {
                    error: "sync started without a logged-in user".to_owned(),
                },
            );
            return;
        }
    };

    let mut attempt: u32 = 0;
    let mut sliding_sync: Option<SlidingSync> = None;

    loop {
        let outcome: Result<(), AttemptFailure> = match mode {
            SyncMode::SlidingSync => {
                if sliding_sync.is_none() {
                    match build_sliding_sync(&client, version.as_ref(), &user_id).await {
                        Ok(session) => sliding_sync = Some(session),
                        Err(failure) => {
                            let delay =
                                emit_retry(&events, &inner, generation, &failure, &mut attempt);
                            sleep(delay).await;
                            continue;
                        }
                    }
                }
                match sliding_sync
                    .as_ref()
                    .expect("session built above")
                    .sync_once()
                    .await
                {
                    Ok(_) => Ok(()),
                    Err(error) => {
                        // A stale session position is not a real failure:
                        // drop it so the next request starts fresh.
                        if error.client_api_error_kind() == Some(&ErrorKind::UnknownPos) {
                            sliding_sync
                                .as_ref()
                                .expect("session built above")
                                .expire_session()
                                .await;
                        }
                        Err(AttemptFailure::from_sdk(error))
                    }
                }
            }
            SyncMode::SyncV2 => client
                .sync_once(SyncSettings::new().timeout(LONG_POLL_TIMEOUT))
                .await
                .map(|_| ())
                .map_err(AttemptFailure::from_sdk),
        };

        match outcome {
            Ok(()) => {
                attempt = 0;
                update_status(&inner, generation, |status| {
                    status.reconnecting = false;
                    status.attempt = 0;
                    status.last_error = None;
                });
                emit(&events, SyncEvent::Updated);
            }
            Err(failure) => {
                if failure.fatal {
                    update_status(&inner, generation, |status| {
                        status.running = false;
                        status.last_error = Some(failure.error.clone());
                    });
                    warn!(error = %failure.error, "sync hit a fatal error, giving up");
                    emit(
                        &events,
                        SyncEvent::Fatal {
                            error: failure.error,
                        },
                    );
                    break;
                }
                let delay = emit_retry(&events, &inner, generation, &failure, &mut attempt);
                sleep(delay).await;
            }
        }
    }

    update_status(&inner, generation, |status| {
        status.running = false;
        status.reconnecting = false;
    });
    emit(&events, SyncEvent::Stopped);
    info!("sync loop stopped");
}

/// Record a retryable failure and announce the upcoming reconnect. Returns
/// the delay the loop should sleep for.
fn emit_retry(
    events: &mpsc::UnboundedSender<SyncEvent>,
    inner: &Arc<Inner>,
    generation: u64,
    failure: &AttemptFailure,
    attempt: &mut u32,
) -> Duration {
    *attempt += 1;
    let delay = inner
        .backoff
        .lock()
        .expect("sync backoff lock")
        .delay_for(*attempt);
    update_status(inner, generation, |status| {
        status.reconnecting = true;
        status.attempt = *attempt;
        status.last_error = Some(failure.error.clone());
    });
    warn!(attempt = *attempt, ?delay, error = %failure.error, "sync failed, reconnecting");
    emit(
        events,
        SyncEvent::Reconnecting {
            attempt: *attempt,
            delay,
        },
    );
    delay
}

fn emit(events: &mpsc::UnboundedSender<SyncEvent>, event: SyncEvent) {
    // A failing send means the host stopped listening; nothing to do but
    // let the loop wind down.
    let _ = events.send(event);
}

/// Status writes from a superseded task are dropped: the replacement's
/// status is the truth.
fn update_status(inner: &Arc<Inner>, generation: u64, update: impl FnOnce(&mut SyncStatus)) {
    if inner.generation.load(Ordering::Acquire) != generation {
        return;
    }
    update(&mut inner.status.lock().expect("sync status lock"));
}

/// Pick the sync protocol: sliding sync when the homeserver advertises
/// MSC4186 (stable preferred), sync v2 otherwise. An unreachable
/// `/versions` yields no versions and lands on sync v2, whose own errors
/// then drive the backoff.
async fn detect_mode(client: &Client) -> (SyncMode, Option<Version>) {
    match client
        .available_sliding_sync_versions()
        .await
        .into_iter()
        .next()
    {
        Some(version) => (SyncMode::SlidingSync, Some(version)),
        None => (SyncMode::SyncV2, None),
    }
}

/// The state events the room list needs per room, mirroring element-web's
/// `REQUIRED_STATE_LIST` plus name/topic so tiles render without extra
/// round-trips. Wildcards ask for every `m.space.child`/`m.space.parent`
/// event, which feeds the space tree.
fn rooms_list(user_id: &UserId) -> SlidingSyncListBuilder {
    SlidingSyncList::builder("rooms")
        .sync_mode(SlidingSyncMode::new_growing(GROW_BATCH))
        .timeline_limit(1)
        .required_state(vec![
            (StateEventType::RoomCreate, String::new()),
            (StateEventType::RoomName, String::new()),
            (StateEventType::RoomTopic, String::new()),
            (StateEventType::RoomCanonicalAlias, String::new()),
            (StateEventType::RoomAvatar, String::new()),
            (StateEventType::RoomJoinRules, String::new()),
            (StateEventType::RoomEncryption, String::new()),
            (StateEventType::RoomTombstone, String::new()),
            (StateEventType::RoomMember, user_id.to_string()),
            (StateEventType::SpaceChild, "*".to_owned()),
            (StateEventType::SpaceParent, "*".to_owned()),
        ])
}

async fn build_sliding_sync(
    client: &Client,
    version: Option<&Version>,
    user_id: &UserId,
) -> Result<SlidingSync, AttemptFailure> {
    let version = version.cloned().unwrap_or(Version::Unstable);
    // Account data carries `m.tag` (favourite/low-priority) and `m.direct`
    // (DM markers) into the store. The e2ee and to-device extensions are what
    // make encryption work over sliding sync: without them the SDK never
    // flushes outgoing olm requests (key queries, to-device sends) and Megolm
    // room keys / device-list updates never arrive, so encrypted rooms stay
    // undecryptable. The receipts extension carries other users' `m.read`
    // notices into the store's ephemeral stream — without it, read receipts
    // never arrive over sliding sync. Typing/sticky stay off.
    let account_data = assign!(
        ruma::api::client::sync::sync_events::msc4186::request::AccountData::default(),
        { enabled: Some(true) }
    );
    let e2ee = assign!(
        ruma::api::client::sync::sync_events::msc4186::request::E2EE::default(),
        { enabled: true }
    );
    let to_device = assign!(
        ruma::api::client::sync::sync_events::msc4186::request::ToDevice::default(),
        { enabled: true }
    );
    let receipts = assign!(
        ruma::api::client::sync::sync_events::msc4186::request::Receipts::default(),
        { enabled: Some(true) }
    );
    client
        .sliding_sync(SLIDING_SYNC_ID)
        .map_err(AttemptFailure::plain)?
        .version(version)
        .add_list(rooms_list(user_id))
        .with_account_data_extension(account_data)
        .with_e2ee_extension(e2ee)
        .with_to_device_extension(to_device)
        .with_receipt_extension(receipts)
        .build()
        .await
        .map_err(AttemptFailure::plain)
}

/// Classify an SDK error as fatal (the session itself is broken) or not.
/// Mirrors element-web: 401/403 and unknown/missing tokens mean the user
/// has to sign in again; network and server trouble are worth retrying.
fn fatal_reason(error: &matrix_sdk::Error) -> Option<String> {
    match error {
        matrix_sdk::Error::Http(http) => fatal_http(http),
        _ => None,
    }
}

fn fatal_http(error: &matrix_sdk::HttpError) -> Option<String> {
    // The lazy versions probe caches its failure; look through it.
    if let matrix_sdk::HttpError::Cached(inner) = error {
        return fatal_http(inner);
    }
    if let Some(api_error) = error.as_client_api_error() {
        return match api_error.error_kind() {
            Some(ErrorKind::UnknownToken(_))
            | Some(ErrorKind::MissingToken)
            | Some(ErrorKind::UserDeactivated) => Some(api_error.to_string()),
            _ if matches!(api_error.status_code.as_u16(), 401 | 403) => Some(api_error.to_string()),
            _ => None,
        };
    }
    match error {
        matrix_sdk::HttpError::RefreshToken(matrix_sdk::RefreshTokenError::MatrixAuth(http)) => {
            fatal_http(http.as_ref())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_hs::{MockHomeserver, signed_in_client};

    const SYNC_V2_PATH: &str = "/_matrix/client/v3/sync";
    const SLIDING_SYNC_PATH: &str = "/_matrix/client/unstable/org.matrix.simplified_msc3575/sync";
    const MSC4186_UNSTABLE: &str =
        r#"{"versions":["v1.11"],"unstable_features":{"org.matrix.simplified_msc3575":true}}"#;

    async fn next_event(rx: &mut mpsc::UnboundedReceiver<SyncEvent>) -> SyncEvent {
        tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("sync event timed out")
            .expect("sync channel closed unexpectedly")
    }

    async fn drain_until_closed(rx: &mut mpsc::UnboundedReceiver<SyncEvent>) {
        while rx.recv().await.is_some() {}
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let backoff = Backoff {
            base: Duration::from_millis(100),
            max: Duration::from_millis(400),
        };
        // Jitter adds at most base/4 = 25ms.
        let slack = Duration::from_millis(25);
        for (attempt, expected) in [
            (1, Duration::from_millis(100)),
            (2, Duration::from_millis(200)),
            (3, Duration::from_millis(400)),
            (4, Duration::from_millis(400)),
            (10, Duration::from_millis(400)),
        ] {
            let delay = backoff.delay_for(attempt);
            assert!(
                delay >= expected && delay <= expected + slack,
                "attempt {attempt}: {delay:?} not within {expected:?}+{slack:?}"
            );
        }
    }

    #[test]
    fn status_defaults_to_stopped() {
        let service = SyncService::new();
        assert!(!service.is_running());
        assert_eq!(service.status(), SyncStatus::default());
    }

    #[tokio::test]
    async fn falls_back_to_sync_v2_without_msc4186() {
        let mock = MockHomeserver::start();
        // The seeded /versions advertises no MSC4186 flags.
        mock.route(SYNC_V2_PATH, 200, r#"{"next_batch":"s1"}"#);
        let client = signed_in_client(&mock.base_url()).await;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let service = SyncService::new();
        service.start(client, tx).unwrap();

        assert!(matches!(
            next_event(&mut rx).await,
            SyncEvent::Started {
                mode: SyncMode::SyncV2
            }
        ));
        assert!(matches!(next_event(&mut rx).await, SyncEvent::Updated));
        assert!(!mock.requests_for(SYNC_V2_PATH).is_empty());

        service.stop();
        assert!(!service.is_running());
    }

    #[tokio::test]
    async fn prefers_sliding_sync_when_advertised() {
        let mock = MockHomeserver::start();
        mock.route("/_matrix/client/versions", 200, MSC4186_UNSTABLE);
        mock.route(SLIDING_SYNC_PATH, 200, r#"{"pos":"s0"}"#);
        let client = signed_in_client(&mock.base_url()).await;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let service = SyncService::new();
        service.start(client, tx).unwrap();

        assert!(matches!(
            next_event(&mut rx).await,
            SyncEvent::Started {
                mode: SyncMode::SlidingSync
            }
        ));
        assert!(matches!(next_event(&mut rx).await, SyncEvent::Updated));

        let requests = mock.requests_for(SLIDING_SYNC_PATH);
        assert!(!requests.is_empty());
        // The request carries the rooms list with its required state.
        assert!(
            requests[0].body.contains("\"rooms\""),
            "{}",
            requests[0].body
        );
        assert!(
            requests[0].body.contains("m.room.encryption"),
            "{}",
            requests[0].body
        );

        service.stop();
    }

    #[tokio::test]
    async fn sliding_sync_request_enables_the_crypto_and_receipt_extensions() {
        let mock = MockHomeserver::start();
        mock.route("/_matrix/client/versions", 200, MSC4186_UNSTABLE);
        mock.route(SLIDING_SYNC_PATH, 200, r#"{"pos":"s0"}"#);
        let client = signed_in_client(&mock.base_url()).await;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let service = SyncService::new();
        service.start(client, tx).unwrap();

        assert!(matches!(
            next_event(&mut rx).await,
            SyncEvent::Started {
                mode: SyncMode::SlidingSync
            }
        ));
        assert!(matches!(next_event(&mut rx).await, SyncEvent::Updated));

        let requests = mock.requests_for(SLIDING_SYNC_PATH);
        assert!(!requests.is_empty());
        // The e2ee and to-device extensions must ride on the request: without
        // them the SDK never flushes outgoing olm requests and room keys /
        // device lists never arrive, leaving encrypted rooms undecryptable.
        // The receipts extension carries other users' read receipts in.
        let body: serde_json::Value = serde_json::from_str(&requests[0].body).unwrap();
        let extensions = &body["extensions"];
        assert_eq!(extensions["e2ee"]["enabled"], serde_json::json!(true));
        assert_eq!(extensions["to_device"]["enabled"], serde_json::json!(true));
        assert_eq!(extensions["receipts"]["enabled"], serde_json::json!(true));

        service.stop();
    }

    #[tokio::test]
    async fn reconnects_with_backoff_after_a_server_error() {
        let mock = MockHomeserver::start();
        mock.route_sequence(
            SYNC_V2_PATH,
            vec![
                // 400, not 5xx: the SDK retries server errors internally,
                // so only a permanent error reaches the sync loop.
                (400, r#"{"errcode":"M_UNKNOWN","error":"boom"}"#.to_owned()),
                (200, r#"{"next_batch":"s1"}"#.to_owned()),
            ],
        );
        let client = signed_in_client(&mock.base_url()).await;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let service =
            SyncService::new().with_backoff(Duration::from_millis(10), Duration::from_millis(40));
        service.start(client, tx).unwrap();

        assert!(matches!(
            next_event(&mut rx).await,
            SyncEvent::Started { .. }
        ));
        match next_event(&mut rx).await {
            SyncEvent::Reconnecting { attempt, delay } => {
                assert_eq!(attempt, 1);
                assert!(delay >= Duration::from_millis(10), "{delay:?}");
            }
            other => panic!("expected Reconnecting, got {other:?}"),
        }
        assert!(matches!(next_event(&mut rx).await, SyncEvent::Updated));

        let status = service.status();
        assert!(!status.reconnecting);
        assert_eq!(status.attempt, 0);
        assert!(status.last_error.is_none());

        service.stop();
    }

    #[tokio::test]
    async fn gives_up_on_an_unknown_token() {
        let mock = MockHomeserver::start();
        mock.route(
            SYNC_V2_PATH,
            401,
            r#"{"errcode":"M_UNKNOWN_TOKEN","error":"token expired"}"#,
        );
        let client = signed_in_client(&mock.base_url()).await;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let service = SyncService::new();
        service.start(client, tx).unwrap();

        assert!(matches!(
            next_event(&mut rx).await,
            SyncEvent::Started { .. }
        ));
        match next_event(&mut rx).await {
            SyncEvent::Fatal { error } => assert!(error.contains("M_UNKNOWN_TOKEN"), "{error}"),
            other => panic!("expected Fatal, got {other:?}"),
        }
        // The loop winds down after the fatal error and closes the channel.
        assert!(matches!(next_event(&mut rx).await, SyncEvent::Stopped));
        drain_until_closed(&mut rx).await;

        assert!(!service.is_running());
        assert!(service.status().last_error.is_some());
    }

    #[tokio::test]
    async fn resets_an_expired_sliding_sync_session() {
        let mock = MockHomeserver::start();
        mock.route("/_matrix/client/versions", 200, MSC4186_UNSTABLE);
        mock.route_sequence(
            SLIDING_SYNC_PATH,
            vec![
                (200, r#"{"pos":"s0"}"#.to_owned()),
                (
                    400,
                    r#"{"errcode":"M_UNKNOWN_POS","error":"session expired"}"#.to_owned(),
                ),
                (200, r#"{"pos":"s1"}"#.to_owned()),
            ],
        );
        let client = signed_in_client(&mock.base_url()).await;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let service =
            SyncService::new().with_backoff(Duration::from_millis(10), Duration::from_millis(40));
        service.start(client, tx).unwrap();

        assert!(matches!(
            next_event(&mut rx).await,
            SyncEvent::Started { .. }
        ));
        assert!(matches!(next_event(&mut rx).await, SyncEvent::Updated));
        // M_UNKNOWN_POS is retried after resetting the session position.
        assert!(matches!(
            next_event(&mut rx).await,
            SyncEvent::Reconnecting { .. }
        ));
        assert!(matches!(next_event(&mut rx).await, SyncEvent::Updated));

        service.stop();
    }

    #[tokio::test]
    async fn stop_ends_the_loop() {
        let mock = MockHomeserver::start();
        mock.route(SYNC_V2_PATH, 200, r#"{"next_batch":"s1"}"#);
        let client = signed_in_client(&mock.base_url()).await;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let service = SyncService::new();
        service.start(client, tx).unwrap();

        assert!(matches!(
            next_event(&mut rx).await,
            SyncEvent::Started { .. }
        ));
        service.stop();

        assert!(!service.is_running());
        // Aborting the task drops the sender; the channel closes.
        drain_until_closed(&mut rx).await;
    }
}
