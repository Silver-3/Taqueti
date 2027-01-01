//! Media: the deduplicated download queue behind the timeline's media
//! rendering.
//!
//! The UI asks for media by its `mxc://` URI; [`MediaQueue`] dedupes by
//! URI, downloads through the SDK's media API — which handles
//! authenticated media and encrypted files — reports byte-level progress
//! over a broadcast channel, and caches results under the profile's media
//! cache directory. Files already on disk answer without a network
//! round-trip, so the cache directory is the single source of truth.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use matrix_sdk::Client;
use matrix_sdk::media::{MediaFormat, MediaRequestParameters};
use ruma::{MxcUri, events::room::MediaSource};
use serde::Serialize;
use tokio::sync::{broadcast, watch};

use crate::media_cache::MediaCache;

/// What a media download is doing — the state [`MediaQueue`] reports to
/// the UI, both in [`MediaQueue::request`] replies and on every change
/// through [`MediaQueue::subscribe`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum MediaState {
    /// The download is in flight; `total` stays 0 until the server's
    /// content length is known.
    Downloading { received: u64, total: u64 },
    /// The file is cached at `path`.
    Ready { path: String },
    /// The download failed; the error is safe to show.
    Failed { error: String },
}

/// A state change for one media URI.
#[derive(Debug, Clone, Serialize)]
pub struct MediaUpdate {
    pub mxc: String,
    pub state: MediaState,
}

#[derive(Debug, thiserror::Error)]
pub enum MediaQueueError {
    #[error("{0} is not a valid mxc URI")]
    InvalidMxc(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// One queued download's bookkeeping: its latest state and the signal
/// that aborts its in-flight request.
struct Entry {
    state: MediaState,
    cancel: watch::Sender<bool>,
}

/// The profile's media downloads: one deduplicated queue.
pub struct MediaQueue {
    cache: MediaCache,
    entries: Arc<Mutex<HashMap<String, Entry>>>,
    updates: broadcast::Sender<MediaUpdate>,
}

impl MediaQueue {
    /// A queue over `cache`; state changes go to [`MediaQueue::subscribe`]
    /// receivers.
    pub fn new(cache: MediaCache) -> Self {
        let (updates, _) = broadcast::channel(64);
        Self {
            cache,
            entries: Arc::new(Mutex::new(HashMap::new())),
            updates,
        }
    }

    /// The cache path `mxc` maps to: `<media-cache>/<server>/<media_id>`,
    /// taking `filename`'s extension when the URI carries none.
    pub fn cache_path(
        &self,
        mxc: &str,
        filename: Option<&str>,
    ) -> Result<PathBuf, MediaQueueError> {
        let uri = <&MxcUri>::from(mxc);
        let (server, media_id) = uri
            .parts()
            .map_err(|_| MediaQueueError::InvalidMxc(mxc.to_string()))?;
        let mut path = self
            .cache
            .dir()
            .join(server.to_string())
            .join(sanitize(media_id));
        if path.extension().is_none()
            && let Some(extension) = filename
                .and_then(|name| Path::new(name).extension())
                .and_then(|ext| ext.to_str())
        {
            path = path.with_extension(sanitize(extension));
        }
        Ok(path)
    }

    /// The latest state recorded for `mxc`, if the queue knows it.
    pub fn state(&self, mxc: &str) -> Option<MediaState> {
        self.entries
            .lock()
            .unwrap()
            .get(mxc)
            .map(|entry| entry.state.clone())
    }

    /// Ensure `mxc` is cached, downloading it when it is not.
    ///
    /// A file already on disk is `Ready` without a network round-trip; an
    /// in-flight download is deduplicated (its current progress returned);
    /// anything else — including a retry after [`MediaState::Failed`] —
    /// starts a download whose progress and outcome arrive on
    /// [`MediaQueue::subscribe`].
    pub fn request(
        &self,
        client: &Client,
        mxc: &str,
        source: MediaSource,
        filename: Option<&str>,
    ) -> MediaState {
        let path = match self.cache_path(mxc, filename) {
            Ok(path) => path,
            Err(source) => {
                let state = MediaState::Failed {
                    error: source.to_string(),
                };
                self.record(mxc, state.clone());
                return state;
            }
        };

        // Disk is the cache: a previous session's file (or an earlier
        // download of the same URI) answers without the network.
        if path.is_file() {
            let state = MediaState::Ready {
                path: path.to_string_lossy().into_owned(),
            };
            self.record(mxc, state.clone());
            return state;
        }

        let (cancel, cancel_rx) = watch::channel(false);
        {
            let mut entries = self.entries.lock().unwrap();
            // Dedupe: an in-flight download answers with its progress
            // instead of starting a second one.
            if let Some(entry) = entries.get(mxc)
                && matches!(entry.state, MediaState::Downloading { .. })
            {
                return entry.state.clone();
            }
            entries.insert(
                mxc.to_string(),
                Entry {
                    state: MediaState::Downloading {
                        received: 0,
                        total: 0,
                    },
                    cancel,
                },
            );
        }

        let start = MediaState::Downloading {
            received: 0,
            total: 0,
        };
        self.record(mxc, start.clone());
        self.spawn(client.clone(), mxc.to_string(), source, path, cancel_rx);
        start
    }

    /// Ensure `mxc` is cached, waiting out a download that is still in
    /// flight: this starts (or dedupes against) the download like
    /// [`MediaQueue::request`], then awaits the outcome on the queue's
    /// channel. A click that lands before the bytes are on disk still
    /// ends with the file cached — or with the download's error.
    pub async fn ensure(
        &self,
        client: &Client,
        mxc: &str,
        source: MediaSource,
        filename: Option<&str>,
    ) -> Result<(), String> {
        // Subscribe before requesting so the outcome cannot slip past the
        // receiver between the two.
        let mut updates = self.subscribe();
        match self.request(client, mxc, source, filename) {
            MediaState::Ready { .. } => return Ok(()),
            MediaState::Failed { error } => return Err(error),
            MediaState::Downloading { .. } => {}
        }
        loop {
            match updates.recv().await {
                Ok(update) if update.mxc == mxc => match update.state {
                    MediaState::Ready { .. } => return Ok(()),
                    MediaState::Failed { error } => return Err(error),
                    MediaState::Downloading { .. } => {}
                },
                // A lagged receiver skips updates; the queue's recorded
                // state is the ground truth.
                Err(broadcast::error::RecvError::Lagged(_)) => match self.state(mxc) {
                    Some(MediaState::Ready { .. }) => return Ok(()),
                    Some(MediaState::Failed { error }) => return Err(error),
                    _ => {}
                },
                // The sender outlives every borrow of the queue, so a
                // closed channel means the queue itself is gone.
                Err(_) => {
                    return Err("the media queue closed".to_string());
                }
                Ok(_) => {}
            }
        }
    }

    /// Abort an in-flight download; the entry goes away, so a later
    /// [`MediaQueue::request`] starts over. A `Ready` or unknown URI is a
    /// no-op.
    pub fn cancel(&self, mxc: &str) {
        let mut entries = self.entries.lock().unwrap();
        if let Some(entry) = entries.get(mxc)
            && matches!(entry.state, MediaState::Downloading { .. })
        {
            let _ = entry.cancel.send(true);
            entries.remove(mxc);
        }
    }

    /// Subscribe to state changes: every transition the queue makes.
    pub fn subscribe(&self) -> broadcast::Receiver<MediaUpdate> {
        self.updates.subscribe()
    }

    /// Record `state` for `mxc` and announce it to subscribers.
    fn record(&self, mxc: &str, state: MediaState) {
        record(&self.entries, &self.updates, mxc, state);
    }

    /// Run one download to completion, reporting progress and outcome on
    /// the queue's channel. A cancelled download leaves no trace.
    fn spawn(
        &self,
        client: Client,
        mxc: String,
        source: MediaSource,
        path: PathBuf,
        mut cancel: watch::Receiver<bool>,
    ) {
        let updates = self.updates.clone();
        let entries = Arc::clone(&self.entries);
        tokio::spawn(async move {
            let outcome = tokio::select! {
                result = download(&client, &mxc, &source, &path, &updates) => result,
                // Cancelled: dropping the download future drops its
                // HTTP connection; the cache file never lands.
                _ = cancel.changed() => return,
            };
            let state = match outcome {
                Ok(()) => MediaState::Ready {
                    path: path.to_string_lossy().into_owned(),
                },
                Err(error) => MediaState::Failed { error },
            };
            record(&entries, &updates, &mxc, state);
        });
    }
}

/// Record `state` for `mxc` in `entries` and announce it on `updates`.
fn record(
    entries: &Mutex<HashMap<String, Entry>>,
    updates: &broadcast::Sender<MediaUpdate>,
    mxc: &str,
    state: MediaState,
) {
    {
        let mut entries = entries.lock().unwrap();
        match entries.get_mut(mxc) {
            Some(entry) => entry.state = state.clone(),
            None => {
                let (cancel, _) = watch::channel(false);
                entries.insert(
                    mxc.to_string(),
                    Entry {
                        state: state.clone(),
                        cancel,
                    },
                );
            }
        }
    }
    let _ = updates.send(MediaUpdate {
        mxc: mxc.to_string(),
        state,
    });
}

/// Download `source` into `path`, forwarding byte-level progress.
async fn download(
    client: &Client,
    mxc: &str,
    source: &MediaSource,
    path: &Path,
    updates: &broadcast::Sender<MediaUpdate>,
) -> Result<(), String> {
    let params = MediaRequestParameters {
        source: source.clone(),
        format: MediaFormat::File,
    };
    let media = client.media();
    let mut request = media.get_media_content(&params, false);
    let mut progress = request.subscribe_to_recv_progress();

    // The SDK reports progress through an observable; forward it while
    // the download runs.
    let forwarder = tokio::spawn({
        let updates = updates.clone();
        let mxc = mxc.to_string();
        async move {
            while let Some(progress) = progress.next().await {
                let update = MediaUpdate {
                    mxc: mxc.clone(),
                    state: MediaState::Downloading {
                        received: progress.current as u64,
                        total: progress.total as u64,
                    },
                };
                let _ = updates.send(update);
            }
        }
    });

    let bytes = request.await.map_err(|error| error.to_string())?;
    forwarder.abort();

    write_atomic(path, &bytes).map_err(|error| error.to_string())
}

/// Write `bytes` to `path` atomically: a `.part` file in the same
/// directory, renamed into place, so an interrupted download never leaves
/// a half-written cache file.
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut part = path.as_os_str().to_os_string();
    part.push(".part");
    match fs::write(Path::new(&part), bytes).and_then(|_| fs::rename(Path::new(&part), path)) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(Path::new(&part));
            Err(error)
        }
    }
}

/// Media IDs and server names are URL-safe in practice; anything else
/// becomes `_` so a hostile URI cannot escape the cache directory. An
/// all-dots component would still traverse, so it becomes `media`.
fn sanitize(component: &str) -> String {
    let sanitized: String = component
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() || sanitized.chars().all(|c| c == '.') {
        "media".to_string()
    } else {
        sanitized
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_hs::{MockHomeserver, signed_in_client};
    use ruma::OwnedMxcUri;
    use std::time::Duration;

    const MXC: &str = "mxc://example.org/media123";
    // The SDK prefers the authenticated media endpoint (MSC3916) when the
    // server's version list supports it; the legacy path stays as fallback.
    const DOWNLOAD_PATH: &str = "/_matrix/client/v1/media/download/example.org/media123";
    const LEGACY_DOWNLOAD_PATH: &str = "/_matrix/media/v3/download/example.org/media123";

    /// A queue over a throwaway cache directory, plus a signed-in client.
    async fn setup() -> (MockHomeserver, Client, MediaQueue, tempfile::TempDir) {
        let mock = MockHomeserver::start();
        let client = signed_in_client(&mock.base_url()).await;
        let dir = tempfile::tempdir().unwrap();
        let cache = MediaCache::new(dir.path().join("media-cache"), 64 * 1024 * 1024);
        (mock, client, MediaQueue::new(cache), dir)
    }

    fn source() -> MediaSource {
        MediaSource::Plain(OwnedMxcUri::from(<&MxcUri>::from(MXC)))
    }

    /// The next update whose state matches `predicate`, within a timeout.
    async fn next_update_matching(
        updates: &mut broadcast::Receiver<MediaUpdate>,
        predicate: impl Fn(&MediaState) -> bool,
    ) -> MediaUpdate {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let update = updates.recv().await.expect("queue update");
                if predicate(&update.state) {
                    return update;
                }
            }
        })
        .await
        .expect("update within the timeout")
    }

    #[tokio::test]
    async fn download_caches_the_file_and_reports_ready() {
        let (mock, client, queue, dir) = setup().await;
        mock.route(DOWNLOAD_PATH, 200, "image bytes");
        mock.route(LEGACY_DOWNLOAD_PATH, 200, "image bytes");
        let mut updates = queue.subscribe();

        let state = queue.request(&client, MXC, source(), Some("photo.jpg"));
        assert_eq!(
            state,
            MediaState::Downloading {
                received: 0,
                total: 0
            }
        );

        let update = next_update_matching(&mut updates, |state| {
            matches!(state, MediaState::Ready { .. })
        })
        .await;
        match &update.state {
            MediaState::Ready { path } => {
                assert_eq!(
                    Path::new(path),
                    dir.path().join("media-cache/example.org/media123.jpg")
                );
                assert_eq!(fs::read(path).unwrap(), b"image bytes");
            }
            other => panic!("expected Ready, got {other:?}"),
        }

        // The same URI answers again from disk, without the network.
        assert!(matches!(
            queue.request(&client, MXC, source(), Some("photo.jpg")),
            MediaState::Ready { .. }
        ));
        assert_eq!(mock.requests_for(DOWNLOAD_PATH).len(), 1);
    }

    #[tokio::test]
    async fn failed_download_reports_the_error_and_can_retry() {
        let (mock, client, queue, _dir) = setup().await;
        mock.route(
            DOWNLOAD_PATH,
            404,
            r#"{"errcode":"M_NOT_FOUND","error":"not found"}"#,
        );
        mock.route(
            LEGACY_DOWNLOAD_PATH,
            404,
            r#"{"errcode":"M_NOT_FOUND","error":"not found"}"#,
        );
        let mut updates = queue.subscribe();

        queue.request(&client, MXC, source(), None);
        let update = next_update_matching(&mut updates, |state| {
            matches!(state, MediaState::Failed { .. })
        })
        .await;
        match update.state {
            MediaState::Failed { error } => assert!(!error.is_empty()),
            other => panic!("expected Failed, got {other:?}"),
        }

        // A retry after failure starts over rather than sticking.
        let state = queue.request(&client, MXC, source(), None);
        assert!(matches!(state, MediaState::Downloading { .. }));
    }

    #[tokio::test]
    async fn a_cached_file_answers_without_the_network() {
        let (mock, client, queue, dir) = setup().await;
        let cached = dir.path().join("media-cache/example.org/media123");
        fs::create_dir_all(cached.parent().unwrap()).unwrap();
        fs::write(&cached, b"already here").unwrap();

        match queue.request(&client, MXC, source(), None) {
            MediaState::Ready { path } => assert_eq!(Path::new(&path), cached),
            other => panic!("expected Ready, got {other:?}"),
        }
        assert!(mock.requests_for(DOWNLOAD_PATH).is_empty());
        assert!(mock.requests_for(LEGACY_DOWNLOAD_PATH).is_empty());
    }

    #[tokio::test]
    async fn cancel_of_a_finished_or_unknown_download_is_a_no_op() {
        let (mock, client, queue, _dir) = setup().await;
        mock.route(DOWNLOAD_PATH, 200, "image bytes");
        mock.route(LEGACY_DOWNLOAD_PATH, 200, "image bytes");
        let mut updates = queue.subscribe();

        // An unknown URI has nothing to cancel.
        queue.cancel("mxc://example.org/never-started");

        queue.request(&client, MXC, source(), None);
        next_update_matching(&mut updates, |state| {
            matches!(state, MediaState::Ready { .. })
        })
        .await;
        queue.cancel(MXC);
        assert!(matches!(queue.state(MXC), Some(MediaState::Ready { .. })));
    }

    #[tokio::test]
    async fn ensure_waits_out_a_download_already_in_flight() {
        let (mock, client, queue, _dir) = setup().await;
        mock.route(DOWNLOAD_PATH, 200, "image bytes");
        mock.route(LEGACY_DOWNLOAD_PATH, 200, "image bytes");

        // Kick the download off without waiting for it.
        let started = queue.request(&client, MXC, source(), Some("photo.jpg"));
        assert!(matches!(started, MediaState::Downloading { .. }));

        // `ensure` dedupes against the in-flight download and waits for
        // its outcome.
        queue
            .ensure(&client, MXC, source(), Some("photo.jpg"))
            .await
            .unwrap();
        let path = queue.cache_path(MXC, Some("photo.jpg")).unwrap();
        assert_eq!(fs::read(path).unwrap(), b"image bytes");
    }

    #[tokio::test]
    async fn ensure_reports_a_failed_download() {
        let (mock, client, queue, _dir) = setup().await;
        mock.route(
            DOWNLOAD_PATH,
            404,
            r#"{"errcode":"M_NOT_FOUND","error":"not found"}"#,
        );
        mock.route(
            LEGACY_DOWNLOAD_PATH,
            404,
            r#"{"errcode":"M_NOT_FOUND","error":"not found"}"#,
        );

        let error = queue
            .ensure(&client, MXC, source(), None)
            .await
            .unwrap_err();
        assert!(!error.is_empty());
    }

    #[test]
    fn hostile_components_stay_inside_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let queue = MediaQueue::new(MediaCache::new(dir.path(), 0));

        // Malformed media IDs (dots, slashes) never parse, let alone
        // traverse.
        assert!(matches!(
            queue.cache_path("mxc://example.org/..", None),
            Err(MediaQueueError::InvalidMxc(_))
        ));

        // A filename hint cannot smuggle a path into the cache location.
        let path = queue.cache_path(MXC, Some("../../etc/passwd")).unwrap();
        assert_eq!(path, dir.path().join("example.org").join("media123"));

        assert!(matches!(
            queue.cache_path("not-an-mxc", None),
            Err(MediaQueueError::InvalidMxc(_))
        ));
    }
}
