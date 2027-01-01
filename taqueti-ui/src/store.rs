//! App-level state for the signed-in view: what the shell reports about
//! rooms, spaces and sync, plus the user's selection and filter.
//!
//! Provided once at app start; the shell's `room-list-update` and
//! `sync-status` events (wired in [`crate::app`]) keep it current while
//! the sync loop runs.

use std::collections::HashMap;

use dioxus::prelude::*;

use crate::ipc::{
    self, MediaState, RoomListItem, SpaceNode, SyncStatus, TimelineSnapshot, VerificationPhase,
    VerificationSummary,
};

/// What the composer is replying to or editing: enough to quote the
/// message and carry its reply relation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposerTarget {
    pub event_id: String,
    pub sender: String,
    pub sender_name: String,
    pub body: String,
}

/// One event's media bookkeeping: the URI its display copy resolved to
/// and the download's latest state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EventMedia {
    /// The display copy's mxc URI — the thumbnail's when the event
    /// carries one — which the shell resolves on the first request.
    pub mxc: Option<String>,
    pub state: Option<MediaState>,
    /// A request to the shell has already been made.
    pub requested: bool,
}

/// What the lightbox shows: the navigable image events of the timeline
/// it was opened from (oldest first), and which one is current.
#[derive(Debug, Clone, PartialEq)]
pub struct Lightbox {
    pub events: Vec<ipc::DisplayEvent>,
    pub index: usize,
}

#[derive(Clone, Copy)]
pub struct AppData {
    /// The room list, in display order.
    pub rooms: Signal<Vec<RoomListItem>>,
    /// The space tree; roots first.
    pub space_tree: Signal<Vec<SpaceNode>>,
    /// The selected space folder; `None` is Home (no space filter).
    pub selected_space: Signal<Option<String>>,
    /// Room IDs beneath the selected space (hierarchical); empty on Home.
    pub space_rooms: Signal<Vec<String>>,
    /// The room selected in the list, for the main area.
    pub selected_room: Signal<Option<String>>,
    /// Client-side name filter.
    pub filter: Signal<String>,
    pub sync_status: Signal<SyncStatus>,
    /// The selected room's timeline; `None` while it loads.
    pub timeline: Signal<Option<TimelineSnapshot>>,
    /// The thread panel beside the timeline: its root and replies, or
    /// `None` when no thread is open.
    pub thread: Signal<Option<ipc::ThreadSnapshot>>,
    /// The room's thread list beside the timeline: its roots, or `None`
    /// when no list is open.
    pub thread_list: Signal<Option<ipc::ThreadListSnapshot>>,
    /// Display names of everyone typing in the selected room.
    pub typing_names: Signal<Vec<String>>,
    /// Why the timeline could not load, if it could not.
    pub timeline_error: Signal<Option<String>>,
    /// The selected room's unsent composer text.
    pub draft: Signal<String>,
    /// The message the composer is replying to, if any.
    pub reply_target: Signal<Option<ComposerTarget>>,
    /// The user's own message the composer is editing, if any.
    pub edit_target: Signal<Option<ComposerTarget>>,
    /// Why the last composer send failed, if it did.
    pub composer_error: Signal<Option<String>>,
    /// Media download bookkeeping, keyed by event ID.
    pub media: Signal<HashMap<String, EventMedia>>,
    /// The same for the full files the lightbox downloads.
    pub media_full: Signal<HashMap<String, EventMedia>>,
    /// The same for link-preview images, keyed by "{event_id}|{link}"
    /// — one message can carry several previews.
    pub preview_media: Signal<HashMap<String, EventMedia>>,
    /// The open lightbox, if any.
    pub lightbox: Signal<Option<Lightbox>>,
    /// The event whose audio player holds the room's playback slot; the
    /// room plays one audio message at a time.
    pub now_playing: Signal<Option<String>>,
    /// The upload in flight, if any — the composer's upload row. The
    /// filename arrives with the first byte-progress event.
    pub upload: Signal<Option<ipc::UploadUpdate>>,
    /// The verification flows still going on, mirrored from the shell's
    /// `verification-update` events.
    pub verifications: Signal<Vec<VerificationSummary>>,
    /// The flow the verification dialog is showing, if any.
    pub open_verification: Signal<Option<String>>,
    /// Bumped whenever the unverified-session warnings should recompute:
    /// on device-list changes and after the sessions dialog closes.
    pub security_recheck: Signal<u64>,
}

impl Default for AppData {
    fn default() -> Self {
        Self {
            rooms: Signal::new(Vec::new()),
            space_tree: Signal::new(Vec::new()),
            selected_space: Signal::new(None),
            space_rooms: Signal::new(Vec::new()),
            selected_room: Signal::new(None),
            filter: Signal::new(String::new()),
            sync_status: Signal::new(SyncStatus::default()),
            timeline: Signal::new(None),
            thread: Signal::new(None),
            thread_list: Signal::new(None),
            typing_names: Signal::new(Vec::new()),
            timeline_error: Signal::new(None),
            draft: Signal::new(String::new()),
            reply_target: Signal::new(None),
            edit_target: Signal::new(None),
            composer_error: Signal::new(None),
            media: Signal::new(HashMap::new()),
            media_full: Signal::new(HashMap::new()),
            preview_media: Signal::new(HashMap::new()),
            lightbox: Signal::new(None),
            now_playing: Signal::new(None),
            upload: Signal::new(None),
            verifications: Signal::new(Vec::new()),
            open_verification: Signal::new(None),
            security_recheck: Signal::new(0),
        }
    }
}

impl AppData {
    /// (Re)load the room list and space tree from the shell.
    pub async fn reload(&mut self) {
        match ipc::get_room_list().await {
            Ok(snapshot) => self.rooms.set(snapshot.rooms),
            Err(message) => tracing::warn!(%message, "room list load failed"),
        }
        self.reload_spaces().await;
    }

    /// Reload the space tree, keeping the selected space's room filter
    /// consistent with it.
    pub async fn reload_spaces(&mut self) {
        match ipc::get_space_tree().await {
            Ok(tree) => self.space_tree.set(tree),
            Err(message) => tracing::warn!(%message, "space tree load failed"),
        }
        // Read outside the `if let`: a temporary in the condition would
        // live through the body and block the mutable borrow.
        let selected_space = self.selected_space.read().clone();
        if let Some(space_id) = selected_space {
            self.load_space_rooms(&space_id).await;
        }
    }

    /// Select a space folder (`None` is Home) and load its room filter.
    pub async fn select_space(&mut self, space_id: Option<String>) {
        self.selected_space.set(space_id.clone());
        match space_id {
            Some(space_id) => self.load_space_rooms(&space_id).await,
            None => self.space_rooms.set(Vec::new()),
        }
    }

    /// Select a room and load its timeline. A reply that lands after the
    /// user already moved on is dropped.
    pub async fn select_room(&mut self, room_id: &str) {
        self.timeline.set(None);
        self.typing_names.set(Vec::new());
        self.timeline_error.set(None);
        // Switching rooms closes the thread panel and its list: they
        // belong to the room being left. The shell's thread teardown
        // ends the thread's observer and the list with it.
        self.thread.set(None);
        self.thread_list.set(None);
        if let Err(message) = ipc::close_thread().await {
            tracing::warn!(%message, "thread close failed");
        }
        match ipc::select_room(room_id).await {
            Ok(snapshot) => {
                // Read outside the `if`: a temporary in the condition
                // would live through the body and block the borrow.
                let selected = self.selected_room.read().clone();
                if selected.as_deref() == Some(room_id) {
                    self.timeline.set(Some(snapshot));
                }
            }
            Err(message) => {
                tracing::warn!(%message, "timeline load failed");
                let selected = self.selected_room.read().clone();
                if selected.as_deref() == Some(room_id) {
                    self.timeline_error.set(Some(message));
                }
            }
        }
    }

    /// Open a thread beside the timeline. A reply that lands after the
    /// user already moved to another room is dropped, like the timeline's.
    /// Returns whether the thread opened and still belongs on screen.
    pub async fn open_thread(&mut self, room_id: &str, root_event_id: &str) -> bool {
        match ipc::open_thread(room_id, root_event_id).await {
            Ok(snapshot) => {
                let selected = self.selected_room.read().clone();
                if selected.as_deref() == Some(room_id) {
                    self.thread.set(Some(snapshot));
                    true
                } else {
                    false
                }
            }
            Err(message) => {
                tracing::warn!(%message, "thread open failed");
                false
            }
        }
    }

    /// Open the room's thread list beside the timeline. A reply that
    /// lands after the user already moved to another room is dropped,
    /// like the timeline's. Returns whether the list opened and still
    /// belongs on screen.
    pub async fn open_thread_list(&mut self, room_id: &str, filter: ipc::ThreadFilter) -> bool {
        match ipc::open_thread_list(room_id, filter).await {
            Ok(snapshot) => {
                let selected = self.selected_room.read().clone();
                if selected.as_deref() == Some(room_id) {
                    self.thread_list.set(Some(snapshot));
                    // The shell ended the thread behind the list, so
                    // the composer's thread mode ends with it.
                    self.thread.set(None);
                    true
                } else {
                    false
                }
            }
            Err(message) => {
                tracing::warn!(%message, "thread list open failed");
                false
            }
        }
    }

    async fn load_space_rooms(&mut self, space_id: &str) {
        match ipc::get_space_rooms(space_id).await {
            Ok(room_ids) => self.space_rooms.set(room_ids),
            Err(message) => {
                tracing::warn!(%message, "space room load failed");
                self.space_rooms.set(Vec::new());
            }
        }
    }

    /// Initial sync status read; events keep it current afterwards.
    pub async fn load_sync_status(&mut self) {
        if let Ok(status) = ipc::get_sync_status().await {
            self.sync_status.set(status);
        }
    }

    /// Record a media state change for every event tracking `mxc`, in
    /// the display-copy, full-file, and preview bookkeeping. The shell
    /// broadcasts downloads by URI; events learn their URI with the
    /// first [`ipc::request_media`] reply.
    pub fn record_media_update(&mut self, mxc: &str, state: MediaState) {
        for mut media in [
            self.media.write(),
            self.media_full.write(),
            self.preview_media.write(),
        ] {
            for entry in media.values_mut() {
                if entry.mxc.as_deref() == Some(mxc) {
                    entry.state = Some(state.clone());
                }
            }
        }
    }

    /// Track a verification flow's latest summary: upsert by flow id. A
    /// concluded flow leaves the mirror at once unless the dialog is
    /// showing it — the dialog renders the result, then closes.
    pub fn record_verification(&self, summary: VerificationSummary) {
        let concluded = matches!(
            summary.phase,
            VerificationPhase::Verified | VerificationPhase::Cancelled
        );
        let mut verifications = self.verifications;
        let open_verification = self.open_verification;
        {
            let mut flows = verifications.write();
            match flows
                .iter_mut()
                .position(|flow| flow.flow_id == summary.flow_id)
            {
                Some(index) => flows[index] = summary.clone(),
                None => flows.push(summary.clone()),
            }
        }
        if concluded && open_verification.read().as_deref() != Some(summary.flow_id.as_str()) {
            verifications
                .write()
                .retain(|flow| flow.flow_id != summary.flow_id);
        }
    }

    /// Show the verification dialog for `flow_id`.
    pub fn show_verification(&self, flow_id: String) {
        let mut open_verification = self.open_verification;
        open_verification.set(Some(flow_id));
    }

    /// Drop a verification flow from the mirror without concluding it —
    /// the banner's "Ignore" path, where the decline already went through
    /// the shell and the mirror just stops showing the request.
    pub fn drop_verification(&self, flow_id: &str) {
        let mut verifications = self.verifications;
        verifications.write().retain(|flow| flow.flow_id != flow_id);
    }

    /// Close the verification dialog; a concluded flow it was showing
    /// leaves the mirror with it.
    pub fn close_verification(&self) {
        let mut open_verification = self.open_verification;
        let mut verifications = self.verifications;
        if let Some(flow_id) = open_verification.read().clone() {
            let concluded = verifications.read().iter().any(|flow| {
                flow.flow_id == flow_id
                    && matches!(
                        flow.phase,
                        VerificationPhase::Verified | VerificationPhase::Cancelled
                    )
            });
            if concluded {
                verifications.write().retain(|flow| flow.flow_id != flow_id);
            }
        }
        open_verification.set(None);
    }

    /// Wipe session data (sign-out, or a fresh sign-in) so nothing from a
    /// previous session lingers on screen.
    pub fn reset(&mut self) {
        self.rooms.set(Vec::new());
        self.space_tree.set(Vec::new());
        self.selected_space.set(None);
        self.space_rooms.set(Vec::new());
        self.selected_room.set(None);
        self.filter.set(String::new());
        self.sync_status.set(SyncStatus::default());
        self.timeline.set(None);
        self.thread.set(None);
        self.thread_list.set(None);
        self.typing_names.set(Vec::new());
        self.timeline_error.set(None);
        self.draft.set(String::new());
        self.reply_target.set(None);
        self.edit_target.set(None);
        self.composer_error.set(None);
        self.media.set(HashMap::new());
        self.media_full.set(HashMap::new());
        self.preview_media.set(HashMap::new());
        self.lightbox.set(None);
        self.now_playing.set(None);
        self.upload.set(None);
        self.verifications.set(Vec::new());
        self.open_verification.set(None);
        self.security_recheck.set(0);
    }
}
