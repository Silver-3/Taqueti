//! App-level state for the signed-in view: what the shell reports about
//! rooms, spaces and sync, plus the user's selection and filter.
//!
//! Provided once at app start; the shell's `room-list-update` and
//! `sync-status` events (wired in [`crate::app`]) keep it current while
//! the sync loop runs.

use dioxus::prelude::*;

use crate::ipc::{self, RoomListItem, SpaceNode, SyncStatus, TimelineSnapshot};

/// What the composer is replying to or editing: enough to quote the
/// message and carry its reply relation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposerTarget {
    pub event_id: String,
    pub sender: String,
    pub sender_name: String,
    pub body: String,
}

#[derive(Clone)]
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
            typing_names: Signal::new(Vec::new()),
            timeline_error: Signal::new(None),
            draft: Signal::new(String::new()),
            reply_target: Signal::new(None),
            edit_target: Signal::new(None),
            composer_error: Signal::new(None),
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
        self.typing_names.set(Vec::new());
        self.timeline_error.set(None);
        self.draft.set(String::new());
        self.reply_target.set(None);
        self.edit_target.set(None);
        self.composer_error.set(None);
    }
}
