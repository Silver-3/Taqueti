//! The selected room's timeline: rendering, scroll behaviour, and the
//! typing indicator.
//!
//! The shell owns the window and feeds `timeline-update` events; this
//! view is a pure renderer of the shared snapshot plus the scroll UX
//! around it — bottom-anchored reads, back-pagination with a preserved
//! position, a jump-to-latest counter, and the read marker.

use dioxus::html::DragEvent;
use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use crate::html::render_message_html;
use crate::ipc::{
    self, DisplayContent, DisplayEvent, DisplayMedia, DisplayUrlPreview, EventCategory, MediaState,
    PollAnswer, Reaction, ReadReceipt, ReplyPreview, SendState, ShieldTone, ThreadFilter,
};
use crate::store::{AppData, ComposerTarget, EventMedia, Lightbox};
use crate::views::composer::{ComposerView, quick_reactions, webview_file};
use crate::views::member_panel::MemberPanel;
use crate::views::room_settings::RoomSettingsDialog;
use crate::views::sidebar::initials;

/// Distance from the bottom that still counts as "at the bottom".
const BOTTOM_EDGE_PX: i32 = 48;
/// Distance from the top that triggers the older-page fetch.
const TOP_EDGE_PX: i32 = 96;
/// The Matrix HTML format senders advertise for `formatted_body`.
const MATRIX_HTML_FORMAT: &str = "org.matrix.custom.html";

/// What a message row can ask the view to do, plus the row's display
/// context: whose messages are editable, and which event's reaction
/// picker is open.
#[derive(Clone)]
struct RowContext {
    own_user: String,
    picker_open: Signal<Option<String>>,
    on_reply: Callback<DisplayEvent>,
    on_edit: Callback<DisplayEvent>,
    on_react: Callback<(String, String)>,
    on_retry: Callback<String>,
    on_open_thread: Callback<DisplayEvent>,
    on_quote: Callback<String>,
    highlighted: Signal<Option<String>>,
}

/// The thread panel's mode: the room's thread list, or one open
/// thread. The flag says whether the thread opened from the list, so
/// the panel can offer the way back to it.
#[derive(Clone)]
enum ThreadPanelMode {
    List,
    Thread {
        root_event_id: String,
        from_list: bool,
    },
}

#[component]
pub fn TimelineView(own_user: String) -> Element {
    let data = use_context::<AppData>();

    // Scroll bookkeeping. Inside the timeline effect below only the
    // snapshot is read reactively; everything else is peeked, so writing
    // it never re-triggers the effect.
    let mut at_bottom = use_signal(|| true);
    let mut new_messages = use_signal(|| 0u32);
    let mut seen_ids = use_signal(Vec::<String>::new);
    // (scroll_height, scroll_top) captured before an older-page fetch.
    let mut anchor = use_signal(|| None::<(i32, i32)>);
    let mut loading_older = use_signal(|| false);
    // The event whose reaction picker is open, if any.
    let mut picker_open = use_signal(|| None::<String>);
    // The event a quote click asked to jump to: while it is set, the
    // timeline waits for the shell's context page, then centres on it.
    let mut pending_jump = use_signal(|| None::<String>);
    // The event a jump highlighted; it ends when the reader jumps to
    // the latest message, as element's highlight does.
    let mut highlighted = use_signal(|| None::<String>);
    // Whether a context jump replaced the window: jumping to latest
    // then refetches the live edge instead of just scrolling.
    let mut context_jumped = use_signal(|| false);
    // Whether the People panel sits beside the timeline.
    let mut members_open = use_signal(|| false);
    // The open thread panel: the room's thread list, or one thread.
    let mut thread_panel = use_signal(|| None::<ThreadPanelMode>);
    // Whether the room settings dialog is open.
    let mut settings_open = use_signal(|| false);
    // Switching rooms closes the settings dialog and the thread panel,
    // so neither shows one room's content under another room's header.
    let mut last_settings_room = use_signal(|| None::<String>);
    // Drag-and-drop upload state (element's FileDropTarget): the counter
    // tracks the pointer as it crosses nested children — the overlay
    // stays up until the leave that ends the drag — and only a drag
    // carrying files shows it.
    let mut drag_counter = use_signal(|| 0usize);
    let mut dragging_files = use_signal(|| false);
    use_effect(move || {
        let room = data.selected_room.read().clone();
        if last_settings_room.peek().as_deref() != room.as_deref() {
            last_settings_room.set(room);
            settings_open.set(false);
            thread_panel.set(None);
        }
    });
    // The panel's absence ends the UI's thread state too: a late
    // emission from a closing thread must not keep the composer in
    // thread mode, nor leave a list behind a closed panel. The panel
    // state reads reactively, so the effect re-runs when it changes.
    let mut panel_state = data;
    use_effect(move || {
        let panel_open = thread_panel.read().is_some();
        if !panel_open
            && (panel_state.thread.peek().is_some() || panel_state.thread_list.peek().is_some())
        {
            panel_state.thread.set(None);
            panel_state.thread_list.set(None);
        }
    });

    // Row actions: reply and edit hand the target to the composer, react
    // and retry go straight to the shell.
    let mut reply_data = data;
    let on_reply = Callback::new(move |event: DisplayEvent| {
        reply_data.reply_target.set(Some(ComposerTarget {
            event_id: event.event_id.clone(),
            sender: event.sender.clone(),
            sender_name: event.sender_name.clone(),
            body: message_body(&event),
        }));
        reply_data.edit_target.set(None);
        picker_open.set(None);
    });
    let mut edit_data = data;
    let on_edit = Callback::new(move |event: DisplayEvent| {
        edit_data.edit_target.set(Some(ComposerTarget {
            event_id: event.event_id.clone(),
            sender: event.sender.clone(),
            sender_name: event.sender_name.clone(),
            body: edit_body(&event),
        }));
        edit_data.reply_target.set(None);
        picker_open.set(None);
    });
    let on_react = Callback::new(move |(event_id, key): (String, String)| {
        picker_open.set(None);
        wasm_bindgen_futures::spawn_local(async move {
            if let Err(message) = ipc::react_to_message(&event_id, &key).await {
                tracing::warn!(%message, "reaction could not be sent");
            }
        });
    });
    let on_retry = Callback::new(move |event_id: String| {
        wasm_bindgen_futures::spawn_local(async move {
            if let Err(message) = ipc::retry_message(&event_id).await {
                tracing::warn!(%message, "retry could not be sent");
            }
        });
    });
    // The thread chip opens the thread panel beside the timeline; it
    // takes the right-panel slot, so the People panel closes.
    let thread_data = data;
    let on_open_thread = Callback::new(move |event: DisplayEvent| {
        let Some(room_id) = thread_data.selected_room.read().clone() else {
            return;
        };
        let root_event_id = event.event_id.clone();
        thread_panel.set(Some(ThreadPanelMode::Thread {
            root_event_id: root_event_id.clone(),
            from_list: false,
        }));
        members_open.set(false);
        let mut data = thread_data;
        wasm_bindgen_futures::spawn_local(async move {
            if !data.open_thread(&room_id, &root_event_id).await {
                // The shell could not open it, or the user already moved
                // on: the panel closes again.
                thread_panel.set(None);
            }
        });
    });
    // A list row opens its thread; the list stays behind it, so the
    // thread offers the way back.
    let list_thread_data = data;
    let on_open_thread_from_list = Callback::new(move |root_event_id: String| {
        let Some(room_id) = list_thread_data.selected_room.read().clone() else {
            return;
        };
        thread_panel.set(Some(ThreadPanelMode::Thread {
            root_event_id: root_event_id.clone(),
            from_list: true,
        }));
        let mut data = list_thread_data;
        wasm_bindgen_futures::spawn_local(async move {
            if !data.open_thread(&room_id, &root_event_id).await {
                // The shell could not open it: back to the list.
                thread_panel.set(Some(ThreadPanelMode::List));
            }
        });
    });
    // The way back from a thread to the list behind it.
    let on_back_to_list = Callback::new(move |_| {
        thread_panel.set(Some(ThreadPanelMode::List));
    });
    // The settings dialog appends the account's domain to bare local
    // aliases, the way element does.
    let local_domain = own_user
        .split_once(':')
        .map(|(_, domain)| domain.to_string())
        .unwrap_or_default();
    // A quote click: the quoted event is centred and highlighted, as
    // element's reply-tile jump does. A rendered event needs no fetch;
    // otherwise the shell fetches a context page around it.
    let on_quote = Callback::new(move |target: String| {
        if let Some(element) = scroll_element()
            && centre_row(&element, &format!("event-{target}"))
        {
            highlighted.set(Some(target));
            return;
        }
        pending_jump.set(Some(target.clone()));
        context_jumped.set(true);
        let mut pending_jump = pending_jump;
        wasm_bindgen_futures::spawn_local(async move {
            if let Err(message) = ipc::jump_to_event(&target).await {
                tracing::warn!(%message, "event jump failed");
                pending_jump.set(None);
            }
        });
    });
    // The thread panel's quote click: a reply the panel has loaded
    // centres in the panel; anything else falls through to the main
    // timeline's jump.
    let panel_quote_data = data;
    let on_panel_quote = Callback::new(move |target: String| {
        let loaded = panel_quote_data
            .thread
            .peek()
            .as_ref()
            .is_some_and(|snapshot| snapshot.events.iter().any(|event| event.event_id == target));
        if loaded {
            if let Some(element) = thread_scroll_element() {
                centre_row(&element, &format!("thread-event-{target}"));
            }
            highlighted.set(Some(target));
        } else {
            on_quote.call(target);
        }
    });
    let row_context = RowContext {
        own_user,
        picker_open,
        on_reply,
        on_edit,
        on_react,
        on_retry,
        on_open_thread,
        on_quote,
        highlighted,
    };

    // Selecting a room loads its timeline; the store drops replies from
    // rooms the user already left.
    let selection_data = data;
    use_effect(move || {
        let selected = selection_data.selected_room.read().clone();
        let Some(room) = selected else {
            return;
        };
        let mut data = selection_data;
        wasm_bindgen_futures::spawn_local(async move {
            data.select_room(&room).await;
        });
    });

    // Every snapshot lands here: a fresh room starts at the bottom, an
    // older page restores the position it displaced, and events arriving
    // while the reader is up the timeline feed the counter.
    let timeline_data = data;
    use_effect(move || {
        let snapshot = timeline_data.timeline.read().clone();
        let Some(snapshot) = snapshot else {
            // The room changed: everything about the old timeline goes.
            seen_ids.write().clear();
            new_messages.set(0);
            at_bottom.set(true);
            anchor.set(None);
            loading_older.set(false);
            pending_jump.set(None);
            highlighted.set(None);
            context_jumped.set(false);
            return;
        };
        let ids: Vec<String> = snapshot
            .events
            .iter()
            .map(|event| event.event_id.clone())
            .collect();
        // A context jump's page replaces the window: the pending-jump
        // effect centres the reader on the jumped-to event, and the
        // page is not messages that arrived.
        if pending_jump.peek().is_some() {
            anchor.set(None);
            loading_older.set(false);
            seen_ids.set(ids);
            return;
        }
        let element = scroll_element();

        // Bound before the `if let`: the peeked reference would live
        // through the body and block the mutation below.
        let anchored = *anchor.peek();
        if let Some((anchor_height, anchor_top)) = anchored {
            // The older page rendered: keep the reader's place.
            if let Some(element) = &element {
                let delta = element.scroll_height() - anchor_height;
                if delta > 0 {
                    element.set_scroll_top(anchor_top + delta);
                }
            }
            anchor.set(None);
            loading_older.set(false);
        } else if *at_bottom.peek() {
            if let Some(element) = &element {
                element.set_scroll_top(element.scroll_height());
            }
            new_messages.set(0);
        } else {
            // Count the messages that arrived while the reader was away
            // from the bottom.
            let seen = seen_ids.peek().clone();
            let arrived = snapshot
                .events
                .iter()
                .filter(|event| !seen.contains(&event.event_id))
                .filter(|event| matches!(event.category, EventCategory::Message))
                .count();
            if arrived > 0 {
                let current = *new_messages.peek();
                new_messages.set(current + arrived as u32);
            }
        }
        seen_ids.set(ids);
    });

    // A fetched jump's landing: once the snapshot carries the
    // jumped-to event, centre on it and highlight it, as element's
    // permalink jump does.
    let jump_data = data;
    use_effect(move || {
        let _snapshot = jump_data.timeline.read().clone();
        let Some(target) = pending_jump.peek().clone() else {
            return;
        };
        if let Some(element) = scroll_element()
            && centre_row(&element, &format!("event-{target}"))
        {
            highlighted.set(Some(target));
            pending_jump.set(None);
        }
    });

    // Media messages ask the shell to cache what they render the first
    // time they appear: the display copy — the thumbnail when the event
    // carries one — for images, stickers, and video posters, plus the
    // full file for the media that plays. Audio has no display copy at
    // all; videos play from the full file; animated images swap to it
    // on hover. Progress and the outcome arrive as `media-update`
    // events. File rows stay text until their click asks for the file.
    let mut media_data = data;
    use_effect(move || {
        let Some(snapshot) = media_data.timeline.read().clone() else {
            // The room changed: nothing from the old timeline is asked
            // for again.
            media_data.media.write().clear();
            media_data.media_full.write().clear();
            media_data.preview_media.write().clear();
            return;
        };
        // (event id, full-file flag) pairs the snapshot has not asked
        // for yet, in timeline order.
        let mut requests: Vec<(String, bool)> = Vec::new();
        // Preview images the snapshot has not asked for yet, as
        // (event id, matched URL) pairs.
        let mut preview_requests: Vec<(String, String)> = Vec::new();
        {
            let mut media = media_data.media.write();
            let mut media_full = media_data.media_full.write();
            let mut preview_media = media_data.preview_media.write();
            for event in &snapshot.events {
                let Some(DisplayContent::Message {
                    msgtype,
                    media: attachment,
                    url_previews,
                    ..
                }) = &event.content
                else {
                    continue;
                };
                for preview in url_previews {
                    if preview.image.is_none() {
                        continue;
                    }
                    let entry = preview_media
                        .entry(preview_key(&event.event_id, &preview.link))
                        .or_default();
                    if !entry.requested {
                        entry.requested = true;
                        preview_requests.push((event.event_id.clone(), preview.link.clone()));
                    }
                }
                let Some(meta) = attachment.as_ref() else {
                    continue;
                };
                if matches!(msgtype.as_str(), "m.image" | "m.sticker" | "m.video") {
                    let entry = media.entry(event.event_id.clone()).or_default();
                    if !entry.requested {
                        entry.requested = true;
                        requests.push((event.event_id.clone(), false));
                    }
                }
                let wants_full = matches!(msgtype.as_str(), "m.video" | "m.audio")
                    || (msgtype == "m.image" && meta.animated);
                if wants_full {
                    let entry = media_full.entry(event.event_id.clone()).or_default();
                    if !entry.requested {
                        entry.requested = true;
                        requests.push((event.event_id.clone(), true));
                    }
                }
            }
        }
        for (event_id, full) in requests {
            spawn_media_request(media_data, event_id, full);
        }
        for (event_id, link) in preview_requests {
            spawn_preview_request(media_data, event_id, link);
        }
    });

    // Scrolling: track the bottom edge — reaching it counts as reading —
    // and fetch the next older page when the reader reaches the top.
    let scroll_data = data;
    let on_scroll = move |_| {
        let Some(element) = scroll_element() else {
            return;
        };
        let top = element.scroll_top();
        let at_bottom_now =
            element.scroll_height() - top - element.client_height() <= BOTTOM_EDGE_PX;
        at_bottom.set(at_bottom_now);
        if at_bottom_now {
            // Reaching the newest message counts as reading it.
            new_messages.set(0);
        }
        let has_more = scroll_data
            .timeline
            .peek()
            .as_ref()
            .is_some_and(|snapshot| snapshot.has_more_history);
        if top <= TOP_EDGE_PX && has_more && !*loading_older.peek() {
            loading_older.set(true);
            anchor.set(Some((element.scroll_height(), top)));
            let room = scroll_data.selected_room.peek().clone();
            let mut data = scroll_data;
            wasm_bindgen_futures::spawn_local(async move {
                match ipc::load_older_messages().await {
                    Ok(snapshot) => {
                        // A room switch during the fetch makes this
                        // reply stale.
                        let selected = data.selected_room.peek().clone();
                        if selected.as_deref() == room.as_deref() {
                            data.timeline.set(Some(snapshot));
                        }
                    }
                    Err(message) => {
                        tracing::warn!(%message, "older messages could not load");
                        loading_older.set(false);
                        anchor.set(None);
                    }
                }
            });
        }
    };

    // Landing on the newest message marks the room read. After a
    // context jump the window no longer ends at the live edge, so the
    // latest page refetches it; the jump's highlight ends with the
    // trip.
    let on_jump = move |_| {
        if let Some(element) = scroll_element() {
            element.set_scroll_top(element.scroll_height());
        }
        at_bottom.set(true);
        new_messages.set(0);
        highlighted.set(None);
        if *context_jumped.peek() {
            context_jumped.set(false);
            wasm_bindgen_futures::spawn_local(async move {
                if let Err(message) = ipc::jump_to_latest().await {
                    tracing::warn!(%message, "jump to latest failed");
                }
            });
        }
        wasm_bindgen_futures::spawn_local(async move {
            if let Err(message) = ipc::mark_room_read().await {
                tracing::warn!(%message, "read marker could not be sent");
            }
        });
    };

    let snapshot = data.timeline.read().clone();
    let typing = data.typing_names.read().clone();
    let error = data.timeline_error.read().clone();
    let unread = *new_messages.read();
    let jump_label = match unread {
        0 => "Jump to latest".to_string(),
        1 => "1 new message".to_string(),
        count => format!("{count} new messages"),
    };
    let room_id = data.selected_room.read().clone();
    let rooms = data.rooms.read().clone();
    let selected = room_id
        .as_ref()
        .and_then(|id| rooms.iter().find(|room| &room.room_id == id));
    let room_name = selected.map_or_else(
        || room_id.clone().unwrap_or_default(),
        |room| room.name.clone(),
    );
    let is_encrypted = selected.is_some_and(|room| room.is_encrypted);
    // Invited rooms get the invite preview instead of the timeline, so
    // they never reach the intro warning; element's version skips public
    // rooms too.
    let is_invite = selected.is_some_and(|room| room.is_invite);
    let encrypt_prompt = selected
        .filter(|room| !room.is_encrypted && !room.is_public)
        .and_then(|_| room_id.clone());
    // Element hides the People entry point for DMs.
    let is_people = selected.is_some_and(|room| !room.is_dm);
    let member_count = selected.map_or(0, |room| room.member_count);
    let members_open_now = *members_open.read();
    let thread_panel_now = thread_panel.read().clone();
    let settings_open_now = *settings_open.read();
    // The dialog needs the room id; closing it clears the flag.
    let close_settings = Callback::new(move |_| settings_open.set(false));
    // Closing the thread panel ends the thread and its list in the
    // shell: the ✕ closes the whole right-panel area. The UI's thread
    // state ends with it, so the composer's thread mode does too.
    let close_thread_panel = Callback::new(move |_| {
        thread_panel.set(None);
        let mut data = data;
        data.thread.set(None);
        data.thread_list.set(None);
        wasm_bindgen_futures::spawn_local(async move {
            if let Err(message) = ipc::close_thread().await {
                tracing::warn!(%message, "thread close failed");
            }
        });
    });

    // Files dropped on the room area upload straight through the shell,
    // as pasted ones do.
    let on_drag_enter = {
        move |event: DragEvent| {
            event.prevent_default();
            // The counter moves for every drag, files or not, so it
            // stays in sync as the pointer crosses nested children.
            let current = *drag_counter.peek();
            drag_counter.set(current + 1);
            if drag_carries_files(&event) {
                dragging_files.set(true);
            }
        }
    };
    let on_drag_leave = move |event: DragEvent| {
        event.prevent_default();
        let current = *drag_counter.peek();
        let next = current.saturating_sub(1);
        if next == 0 {
            dragging_files.set(false);
        }
        drag_counter.set(next);
    };
    let on_drag_over = move |event: DragEvent| {
        event.prevent_default();
        // The cursor promises what the drop will take: element sets
        // "copy" for files, "none" for everything else.
        let effect = if drag_carries_files(&event) {
            "copy"
        } else {
            "none"
        };
        if let Some(transfer) = event
            .data
            .downcast::<web_sys::DragEvent>()
            .and_then(|drag| drag.data_transfer())
        {
            transfer.set_drop_effect(effect);
        }
    };
    let on_drop = move |event: DragEvent| {
        event.prevent_default();
        drag_counter.set(0);
        dragging_files.set(false);
        let Some(transfer) = event
            .data
            .downcast::<web_sys::DragEvent>()
            .and_then(|drag| drag.data_transfer())
        else {
            return;
        };
        let Some(file_list) = transfer.files() else {
            return;
        };
        let mut files = Vec::with_capacity(file_list.length() as usize);
        for index in 0..file_list.length() {
            if let Some(file) = file_list.item(index) {
                files.push(file);
            }
        }
        if files.is_empty() {
            return;
        }
        let mut data = data;
        // The row appears with the read; the shell's first progress
        // event fills in the filename.
        data.upload.set(Some(ipc::UploadUpdate {
            room_id: String::new(),
            filename: String::new(),
            received: 0,
            total: 0,
        }));
        wasm_bindgen_futures::spawn_local(async move {
            let mut payloads = Vec::new();
            let mut outcome = Ok(());
            for file in &files {
                match webview_file(file).await {
                    Ok(payload) => payloads.push(payload),
                    Err(message) => {
                        outcome = Err(message);
                        break;
                    }
                }
            }
            if outcome.is_ok() && !payloads.is_empty() {
                outcome = ipc::upload_files(&payloads).await;
            }
            data.upload.set(None);
            if let Err(message) = outcome {
                tracing::warn!(%message, "dropped file could not be sent");
                data.composer_error.set(Some(message));
            }
        });
    };

    rsx! {
        div {
            class: "timeline-area",
            ondragenter: on_drag_enter,
            ondragleave: on_drag_leave,
            ondragover: on_drag_over,
            ondrop: on_drop,
            div { class: "timeline",
                div { class: "room-header",
                    h1 { "{room_name}" }
                    if is_encrypted {
                        span { class: "badge enc", title: "Encrypted", "🔒" }
                    }
                    div { class: "header-actions",
                        if is_people {
                            button {
                                class: "member-count",
                                title: "People",
                                onclick: move |_| {
                                    let open = *members_open.peek();
                                    members_open.set(!open);
                                },
                                "{member_count}"
                            }
                        }
                        if room_id.is_some() {
                            button {
                                class: "header-threads",
                                title: "Threads",
                                onclick: {
                                    let threads_data = data;
                                    move |_| {
                                        let is_list =
                                            matches!(*thread_panel.peek(), Some(ThreadPanelMode::List));
                                        if is_list {
                                            close_thread_panel.call(());
                                        } else {
                                            let Some(room_id) =
                                                threads_data.selected_room.read().clone()
                                            else {
                                                return;
                                            };
                                            thread_panel.set(Some(ThreadPanelMode::List));
                                            members_open.set(false);
                                            let mut data = threads_data;
                                            wasm_bindgen_futures::spawn_local(async move {
                                                if !data
                                                    .open_thread_list(
                                                        &room_id,
                                                        ThreadFilter::All,
                                                    )
                                                    .await
                                                {
                                                    // The shell could not open it, or the
                                                    // user already moved on: the panel
                                                    // closes again.
                                                    thread_panel.set(None);
                                                }
                                            });
                                        }
                                    }
                                },
                                "🧵"
                            }
                        }
                        if room_id.is_some() {
                            button {
                                class: "header-gear",
                                title: "Settings",
                                onclick: move |_| {
                                    let open = *settings_open.peek();
                                    settings_open.set(!open);
                                },
                                "⚙"
                            }
                        }
                    }
                }
                if let Some(message) = error {
                    p { class: "banner error", "{message}" }
                }
                if let Some(room_id) = encrypt_prompt {
                    EncryptionPrompt { room_id }
                }
                if is_invite {
                    InvitePreview {}
                } else {
                    div {
                        id: "timeline-scroll",
                        class: "timeline-scroll",
                        onscroll: on_scroll,
                        match snapshot {
                            None => rsx! {
                                p { class: "empty-note muted", "Loading timeline…" }
                            },
                            Some(snapshot) if snapshot.events.is_empty() => rsx! {
                                p { class: "empty-note muted", "No messages yet" }
                            },
                            Some(snapshot) => rsx! {
                                for (index, event) in snapshot.events.iter().enumerate() {
                                    if let Some(label) = &event.date_separator {
                                        div { class: "date-separator",
                                            span { "{label}" }
                                        }
                                    }
                                    // Element's unread divider sits above the
                                    // first event past the read marker.
                                    if snapshot.read_marker_event_id.as_deref() == Some(event.event_id.as_str()) {
                                        if index + 1 < snapshot.events.len() {
                                            div { class: "read-marker",
                                                span { "New messages" }
                                            }
                                        }
                                    }
                                    match &event.content {
                                        Some(DisplayContent::System { summary }) => rsx! {
                                            div { class: "system-line", "{summary}" }
                                        },
                                        Some(DisplayContent::Unknown {
                                            event_type,
                                            raw_json,
                                        }) => rsx! {
                                            UnknownEventTile {
                                                event_type: event_type.clone(),
                                                raw_json: raw_json.clone(),
                                            }
                                        },
                                        _ => MessageRow(event, &row_context),
                                    }
                                }
                            },
                        }
                    }
                    div { class: "typing-row", "{typing_text(&typing)}" }
                    ComposerView {}
                    if !*at_bottom.read() {
                        button {
                            class: "jump-latest",
                            onclick: on_jump,
                            "{jump_label}"
                        }
                    }
                }
            }
            if members_open_now && is_people {
                MemberPanel {}
            }
            if let Some(mode) = thread_panel_now {
                match mode {
                    ThreadPanelMode::List => rsx! {
                        ThreadListPanel {
                            on_open_thread: on_open_thread_from_list,
                            on_close: close_thread_panel,
                        }
                    },
                    ThreadPanelMode::Thread {
                        root_event_id,
                        from_list,
                    } => rsx! {
                        ThreadPanelView {
                            root_event_id,
                            from_list,
                            on_back: on_back_to_list,
                            on_close: close_thread_panel,
                            on_retry,
                            on_quote: on_panel_quote,
                            highlighted,
                        }
                    },
                }
            }
            if settings_open_now {
                if let Some(room_id) = room_id.clone() {
                    RoomSettingsDialog {
                        room_id,
                        local_domain: local_domain.clone(),
                        on_close: close_settings,
                    }
                }
            }
            if *dragging_files.read() {
                div { class: "drop-overlay",
                    svg { view_box: "0 0 24 24",
                        path { d: "M9 16h6v-6h4l-7-7-7 7h4v6zm-4 2h14v2H5v-2z" }
                    }
                    span { "Drop file here to upload" }
                }
            }
        }
    }
}

/// Whether a drag carries files, element's check: the DataTransfer's
/// types name files as `Files`, or `application/x-moz-file` on
/// Firefox.
fn drag_carries_files(event: &DragEvent) -> bool {
    let Some(transfer) = event
        .data
        .downcast::<web_sys::DragEvent>()
        .and_then(|drag| drag.data_transfer())
    else {
        return false;
    };
    transfer.types().iter().any(|kind| {
        matches!(
            kind.as_string().as_deref(),
            Some("Files") | Some("application/x-moz-file")
        )
    })
}

/// Element's unencrypted-room warning: the bubble that nags rooms without
/// end-to-end encryption. The link opens element's irreversible
/// confirmation — once enabled, encryption cannot be disabled, and only
/// messages sent afterwards get encrypted.
#[component]
fn EncryptionPrompt(room_id: String) -> Element {
    let mut confirming = use_signal(|| false);
    let busy = use_signal(|| false);
    let mut error = use_signal(|| None::<String>);

    let confirm_room = room_id.clone();
    let on_confirm = Callback::new(move |_| {
        let room_id = confirm_room.clone();
        let mut busy = busy;
        let mut confirming = confirming;
        let mut error = error;
        busy.set(true);
        wasm_bindgen_futures::spawn_local(async move {
            match ipc::enable_encryption(&room_id).await {
                Ok(()) => {
                    // The room list flips the encryption flag on the next
                    // sync; the bubble clears itself then.
                    confirming.set(false);
                }
                Err(message) => error.set(Some(message)),
            }
            busy.set(false);
        });
    });

    rsx! {
        div { class: "encrypt-prompt",
            div { class: "encrypt-prompt-text",
                span { class: "encrypt-prompt-title", "End-to-end encryption isn't enabled" }
                span {
                    class: "encrypt-prompt-desc",
                    "Your private messages are normally encrypted, but this room isn't. Usually this is due to an unsupported device or method being used, like email invites. "
                    button {
                        class: "link",
                        onclick: move |_| {
                            error.set(None);
                            confirming.set(true);
                        },
                        "Enable encryption"
                    }
                }
            }
        }
        if *confirming.read() {
            div {
                class: "overlay",
                onclick: move |_| confirming.set(false),
                div {
                    class: "dialog",
                    onclick: move |evt| evt.stop_propagation(),
                    h2 { "Enable encryption?" }
                    p {
                        "Once enabled, encryption for a room cannot be disabled. Messages sent in an encrypted room cannot be seen by the server, only by the participants of the room. Enabling encryption may prevent many bots and bridges from working correctly."
                    }
                    if let Some(message) = &*error.read() {
                        p { class: "error", "{message}" }
                    }
                    div { class: "dialog-actions",
                        button {
                            onclick: on_confirm,
                            disabled: *busy.read(),
                            "OK"
                        }
                        button {
                            class: "link",
                            onclick: move |_| {
                                confirming.set(false);
                                error.set(None);
                            },
                            "Cancel"
                        }
                    }
                }
            }
        }
    }
}

/// One chat row: avatar column, sender header, reply quote, bubble,
/// reactions, a hover action bar, and the echo's delivery state.
fn MessageRow(event: &DisplayEvent, ctx: &RowContext) -> Element {
    // Echoes are this client's own sends: they carry the retry button
    // instead of the action bar.
    let is_echo = event.event_id.starts_with("txn:");
    // Read, not peek: opening the picker re-renders the rows.
    let picker_open = ctx.picker_open.read().as_deref() == Some(event.event_id.as_str());
    // A jump's highlight stays until the reader jumps to latest.
    let highlighted = ctx.highlighted.read().as_deref() == Some(event.event_id.as_str());
    let base_class = if event.show_sender {
        "event-row"
    } else {
        "event-row grouped"
    };
    let row_class = if highlighted {
        format!("{base_class} highlighted")
    } else {
        base_class.to_string()
    };
    rsx! {
        div {
            id: "event-{event.event_id}",
            class: "{row_class}",
            div { class: "event-avatar",
                if event.show_sender {
                    div { class: "avatar", "{initials(&event.sender_name)}" }
                }
            }
            div { class: "event-main",
                if event.show_sender {
                    div { class: "event-header",
                        span { class: "sender-name", "{event.sender_name}" }
                        span { class: "event-time", "{format_time(event.ts)}" }
                        {E2eHeaderGlyph(event)}
                    }
                }
                if let Some(reply) = &event.reply_to {
                    div {
                        class: "reply-quote",
                        title: "Jump to the quoted message",
                        onclick: {
                            let target = reply.event_id.clone();
                            let on_quote = ctx.on_quote;
                            move |_| on_quote.call(target.clone())
                        },
                        span { class: "reply-sender", "{reply_sender_name(reply)}" }
                        if let Some(body) = &reply.body {
                            span { class: "reply-body", "{quote_snippet(body)}" }
                        }
                    }
                }
                {MessageBody(event)}
                if !event.reactions.is_empty() {
                    div { class: "reactions",
                        for reaction in &event.reactions {
                            span {
                                class: "reaction-chip",
                                title: "{reaction_senders(reaction)}",
                                "{reaction.key}"
                                if reaction.senders.len() > 1 {
                                    span { class: "reaction-count", " {reaction.senders.len()}" }
                                }
                            }
                        }
                    }
                }
                // The thread chip: element shows it on a root once the
                // server has bundled the thread's aggregation. Clicking
                // it opens the thread panel beside the timeline.
                if let Some(summary) = &event.thread_summary
                    && summary.reply_count > 0
                {
                    div {
                        class: "thread-chip",
                        title: "Open thread",
                        onclick: {
                            let ctx = ctx.clone();
                            let event = event.clone();
                            move |_| ctx.on_open_thread.call(event.clone())
                        },
                        span { class: "thread-count", "{reply_count_label(summary.reply_count)}" }
                        if let Some(body) = &summary.latest_body {
                            span { class: "thread-preview", "{quote_snippet(body)}" }
                        }
                    }
                }
                if let Some(SendState::Failed { error }) = &event.send_state {
                    div { class: "send-state failed",
                        span { "Failed to send: {error}" }
                        button {
                            class: "retry-button",
                            title: "Retry this send",
                            onclick: {
                                let ctx = ctx.clone();
                                let event_id = event.event_id.clone();
                                move |_| ctx.on_retry.call(event_id.clone())
                            },
                            "Retry"
                        }
                    }
                } else if matches!(event.send_state, Some(SendState::Sending)) {
                    div { class: "send-state", "Sending…" }
                }
                {ReadReceiptRow(&event.read_receipts)}
            }
            if !is_echo {
                div { class: "event-actions",
                    button {
                        class: "event-action",
                        title: "Reply",
                        onclick: {
                            let ctx = ctx.clone();
                            let event = event.clone();
                            move |_| ctx.on_reply.call(event.clone())
                        },
                        "💬"
                    }
                    button {
                        class: "event-action",
                        title: "React",
                        onclick: {
                            let mut ctx = ctx.clone();
                            let event_id = event.event_id.clone();
                            move |_| {
                                let open = ctx
                                    .picker_open
                                    .peek()
                                    .as_deref()
                                    == Some(event_id.as_str());
                                ctx.picker_open
                                    .set(if open { None } else { Some(event_id.clone()) });
                            }
                        },
                        "🙂"
                    }
                    if event.sender == ctx.own_user {
                        button {
                            class: "event-action",
                            title: "Edit",
                            onclick: {
                                let ctx = ctx.clone();
                                let event = event.clone();
                                move |_| ctx.on_edit.call(event.clone())
                            },
                            "✏️"
                        }
                    }
                }
                if picker_open {
                    div { class: "reaction-picker",
                        for (name, character) in quick_reactions() {
                            button {
                                class: "reaction-option",
                                title: ":{name}:",
                                onclick: {
                                    let ctx = ctx.clone();
                                    let event_id = event.event_id.clone();
                                    let character = character.to_string();
                                    move |_| {
                                        ctx.on_react.call((event_id.clone(), character.clone()))
                                    }
                                },
                                "{character}"
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The reader row under an event: element's `ReadReceiptGroup` —
/// overlapping reader initials, newest receipt first. Four or fewer
/// readers show all; more show three plus a "+N" chip.
fn ReadReceiptRow(receipts: &[ReadReceipt]) -> Element {
    if receipts.is_empty() {
        return rsx! {};
    }
    let (shown, extra) = if receipts.len() > 4 {
        (&receipts[..3], Some(receipts.len() - 3))
    } else {
        (receipts, None)
    };
    let names = receipts
        .iter()
        .map(|receipt| receipt.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    rsx! {
        div { class: "read-receipts", title: "{names} read this",
            for receipt in shown {
                div { class: "read-receipt", "{initials(&receipt.name)}" }
            }
            if let Some(extra) = extra {
                div { class: "read-receipt", "+{extra}" }
            }
        }
    }
}

/// The thread panel beside the timeline: the root event first — element
/// always shows the message the thread grew from — then its replies.
/// Read-only for now; replying in a thread lands with the composer.
/// Scrolling up loads older replies, as the timeline does.
#[component]
fn ThreadPanelView(
    root_event_id: String,
    from_list: bool,
    on_back: Callback,
    on_close: Callback,
    on_retry: Callback<String>,
    on_quote: Callback<String>,
    highlighted: Signal<Option<String>>,
) -> Element {
    let data = use_context::<AppData>();

    // (scroll_height, scroll_top) captured before an older-page fetch.
    let mut anchor = use_signal(|| None::<(i32, i32)>);
    let mut loading_older = use_signal(|| false);

    // Every snapshot lands here: an older page restores the position it
    // displaced, the way the timeline's does.
    let thread_data = data;
    use_effect(move || {
        let _snapshot = thread_data.thread.read().clone();
        let Some((anchor_height, anchor_top)) = *anchor.peek() else {
            return;
        };
        if let Some(element) = thread_scroll_element() {
            let delta = element.scroll_height() - anchor_height;
            if delta > 0 {
                element.set_scroll_top(anchor_top + delta);
            }
        }
        anchor.set(None);
        loading_older.set(false);
    });

    // Older replies load when the reader scrolls to the top.
    let scroll_root = root_event_id.clone();
    let on_scroll = move |_| {
        let Some(element) = thread_scroll_element() else {
            return;
        };
        let top = element.scroll_top();
        let has_more = data
            .thread
            .peek()
            .as_ref()
            .is_some_and(|snapshot| snapshot.has_more_history);
        if top <= TOP_EDGE_PX && has_more && !*loading_older.peek() {
            loading_older.set(true);
            anchor.set(Some((element.scroll_height(), top)));
            let mut data = data;
            let scroll_root = scroll_root.clone();
            wasm_bindgen_futures::spawn_local(async move {
                match ipc::load_thread_older().await {
                    Ok(snapshot) => {
                        // A thread switch during the fetch makes this
                        // reply stale.
                        let still_open = data
                            .thread
                            .peek()
                            .as_ref()
                            .is_some_and(|open| open.root_event_id == scroll_root);
                        if still_open {
                            data.thread.set(Some(snapshot));
                        }
                    }
                    Err(message) => {
                        tracing::warn!(%message, "older thread replies could not load");
                    }
                }
            });
        }
    };

    // Only this thread's snapshot renders: a late event from another
    // thread or room stays out. While the shell fetches, the panel
    // shows its loading note.
    let selected_room = data.selected_room.read().clone();
    let snapshot = data.thread.read().clone().filter(|snapshot| {
        snapshot.root_event_id == root_event_id
            && selected_room.as_deref() == Some(snapshot.room_id.as_str())
    });
    let loading_older_now = *loading_older.read();

    let body: Element = match snapshot {
        None => rsx! {
            p { class: "empty-note muted", "Loading thread…" }
        },
        Some(snapshot) => rsx! {
            div {
                id: "thread-scroll",
                class: "thread-scroll",
                onscroll: on_scroll,
                if loading_older_now {
                    p { class: "empty-note muted", "Loading older replies…" }
                }
                if snapshot.events.is_empty() {
                    p { class: "empty-note muted", "No replies yet" }
                }
                for event in snapshot.events.iter() {
                    {ThreadRow(event, &on_retry, &on_quote, &highlighted)}
                }
            }
        },
    };

    rsx! {
        div { class: "thread-panel",
            div { class: "thread-header",
                if from_list {
                    button {
                        class: "thread-back",
                        title: "Back to thread",
                        onclick: move |_| on_back.call(()),
                        "←"
                    }
                }
                h2 { "Thread" }
                button {
                    class: "thread-close",
                    title: "Close thread",
                    onclick: move |_| on_close.call(()),
                    "✕"
                }
            }
            {body}
        }
    }
}

/// The room's thread list beside the timeline: element's thread panel
/// list — the room's threads, most recent activity first, under the
/// "Show" filter. Clicking a row opens its thread; the bottom pages in
/// older-activity threads.
#[component]
fn ThreadListPanel(on_open_thread: Callback<String>, on_close: Callback) -> Element {
    let data = use_context::<AppData>();
    // The filter the list shows; switching it refetches.
    let mut filter = use_signal(|| ThreadFilter::All);
    let mut loading_older = use_signal(|| false);

    // The filter tabs refetch the list with their filter.
    let filter_data = data;
    let on_filter = Callback::new(move |next: ThreadFilter| {
        filter.set(next);
        let Some(room_id) = filter_data.selected_room.read().clone() else {
            return;
        };
        let mut data = filter_data;
        wasm_bindgen_futures::spawn_local(async move {
            data.open_thread_list(&room_id, next).await;
        });
    });

    // Older-activity threads page in at the bottom; appending shifts
    // nothing above, so no position needs restoring.
    let on_scroll = move |_| {
        let Some(element) = thread_list_scroll_element() else {
            return;
        };
        let from_bottom = element.scroll_height() - element.scroll_top() - element.client_height();
        let has_more = data
            .thread_list
            .peek()
            .as_ref()
            .is_some_and(|snapshot| snapshot.has_more_history);
        if from_bottom <= BOTTOM_EDGE_PX && has_more && !*loading_older.peek() {
            loading_older.set(true);
            let mut data = data;
            wasm_bindgen_futures::spawn_local(async move {
                let result = ipc::load_more_thread_list().await;
                loading_older.set(false);
                match result {
                    Ok(snapshot) => {
                        // A room switch during the fetch makes this
                        // reply stale.
                        let selected = data.selected_room.peek().clone();
                        if selected.as_deref() == Some(snapshot.room_id.as_str()) {
                            data.thread_list.set(Some(snapshot));
                        }
                    }
                    Err(message) => {
                        tracing::warn!(%message, "older threads could not load");
                    }
                }
            });
        }
    };

    // Only this room's list renders: a late event from another room
    // stays out. While the shell fetches, the panel shows its loading
    // note.
    let selected_room = data.selected_room.read().clone();
    let snapshot = data
        .thread_list
        .read()
        .clone()
        .filter(|snapshot| selected_room.as_deref() == Some(snapshot.room_id.as_str()));
    let loading_older_now = *loading_older.read();
    let all_active = *filter.read() == ThreadFilter::All;
    let my_active = *filter.read() == ThreadFilter::Participated;

    let body: Element = match snapshot {
        None => rsx! {
            p { class: "empty-note muted", "Loading threads…" }
        },
        Some(snapshot) if snapshot.events.is_empty() => rsx! {
            div { class: "thread-empty",
                p { class: "empty-note", "Threads help keep your conversations on-topic and easy to track." }
                p { class: "empty-note muted", "Use “Reply in thread” when hovering over a message." }
            }
        },
        Some(snapshot) => rsx! {
            div {
                id: "thread-list-scroll",
                class: "thread-list-scroll",
                onscroll: on_scroll,
                if loading_older_now {
                    p { class: "empty-note muted", "Loading older threads…" }
                }
                for event in snapshot.events.iter() {
                    {ThreadListRow(event, &on_open_thread)}
                }
            }
        },
    };

    rsx! {
        div { class: "thread-panel",
            div { class: "thread-header",
                h2 { "Threads" }
                button {
                    class: "thread-close",
                    title: "Close",
                    onclick: move |_| on_close.call(()),
                    "✕"
                }
            }
            div { class: "thread-filter-row",
                span { class: "muted", "Show:" }
                button {
                    class: if all_active { "thread-filter active" } else { "thread-filter" },
                    onclick: move |_| on_filter.call(ThreadFilter::All),
                    "All threads"
                }
                button {
                    class: if my_active { "thread-filter active" } else { "thread-filter" },
                    onclick: move |_| on_filter.call(ThreadFilter::Participated),
                    "My threads"
                }
            }
            {body}
        }
    }
}

/// One thread-list row: the root event with its thread chip — element's
/// list renders roots as event tiles with their summary, no action bar.
/// Clicking it opens the thread.
fn ThreadListRow(event: &DisplayEvent, on_open: &Callback<String>) -> Element {
    rsx! {
        div {
            class: "thread-list-row",
            onclick: {
                let event_id = event.event_id.clone();
                let on_open = *on_open;
                move |_| on_open.call(event_id.clone())
            },
            div { class: "event-header",
                span { class: "sender-name", "{event.sender_name}" }
                span { class: "event-time", "{format_time(event.ts)}" }
            }
            {MessageBody(event)}
            if let Some(summary) = &event.thread_summary
                && summary.reply_count > 0
            {
                div { class: "thread-chip",
                    span { class: "thread-count", "{reply_count_label(summary.reply_count)}" }
                    if let Some(body) = &summary.latest_body {
                        span { class: "thread-preview", "{quote_snippet(body)}" }
                    }
                }
            }
        }
    }
}

/// One thread row: the sender header, the message body, its reactions,
/// and its quote tile. Element's thread view renders replies like
/// timeline rows; the row action bar waits on reply-within-thread. A
/// local echo shows its delivery state, as a timeline row does.
fn ThreadRow(
    event: &DisplayEvent,
    on_retry: &Callback<String>,
    on_quote: &Callback<String>,
    highlighted: &Signal<Option<String>>,
) -> Element {
    let highlighted = highlighted.read().as_deref() == Some(event.event_id.as_str());
    let base_class = if event.show_sender {
        "event-row"
    } else {
        "event-row grouped"
    };
    let row_class = if highlighted {
        format!("{base_class} highlighted")
    } else {
        base_class.to_string()
    };
    rsx! {
        div {
            // The panel's own anchor: the same event renders in the
            // main timeline beside it, and IDs must not collide.
            id: "thread-event-{event.event_id}",
            class: "{row_class}",
            div { class: "event-avatar",
                if event.show_sender {
                    div { class: "avatar", "{initials(&event.sender_name)}" }
                }
            }
            div { class: "event-main",
                if event.show_sender {
                    div { class: "event-header",
                        span { class: "sender-name", "{event.sender_name}" }
                        span { class: "event-time", "{format_time(event.ts)}" }
                        {E2eHeaderGlyph(event)}
                    }
                }
                if let Some(reply) = &event.reply_to {
                    div {
                        class: "reply-quote",
                        title: "Jump to the quoted message",
                        onclick: {
                            let target = reply.event_id.clone();
                            let on_quote = *on_quote;
                            move |_| on_quote.call(target.clone())
                        },
                        span { class: "reply-sender", "{reply_sender_name(reply)}" }
                        if let Some(body) = &reply.body {
                            span { class: "reply-body", "{quote_snippet(body)}" }
                        }
                    }
                }
                {MessageBody(event)}
                if !event.reactions.is_empty() {
                    div { class: "reactions",
                        for reaction in &event.reactions {
                            span {
                                class: "reaction-chip",
                                title: "{reaction_senders(reaction)}",
                                "{reaction.key}"
                                if reaction.senders.len() > 1 {
                                    span { class: "reaction-count", " {reaction.senders.len()}" }
                                }
                            }
                        }
                    }
                }
                if let Some(SendState::Failed { error }) = &event.send_state {
                    div { class: "send-state failed",
                        span { "Failed to send: {error}" }
                        button {
                            class: "retry-button",
                            title: "Retry this send",
                            onclick: {
                                let on_retry = *on_retry;
                                let event_id = event.event_id.clone();
                                move |_| on_retry.call(event_id.clone())
                            },
                            "Retry"
                        }
                    }
                } else if matches!(event.send_state, Some(SendState::Sending)) {
                    div { class: "send-state", "Sending…" }
                }
            }
        }
    }
}

/// The sender line's encryption glyph: the padlock for events this
/// device could not decrypt, or the verification shield when the
/// sender device's state flags a problem. Element parks its padlock in
/// the same spot.
fn E2eHeaderGlyph(event: &DisplayEvent) -> Element {
    if matches!(event.content, Some(DisplayContent::UnableToDecrypt)) {
        return rsx! {
            span {
                class: "e2e-glyph undecryptable",
                title: "This message could not be decrypted",
                svg { view_box: "0 0 24 24",
                    path {
                        d: "M18 8h-1V6c0-2.76-2.24-5-5-5S7 3.24 7 6v2H6c-1.1 0-2 .9-2 2v10c0 1.1.9 2 2 2h12c1.1 0 2-.9 2-2V10c0-1.1-.9-2-2-2zm-6 9c-1.1 0-2-.9-2-2s.9-2 2-2 2 .9 2 2-.9 2-2 2zm3.1-9H8.9V6c0-1.71 1.39-3.1 3.1-3.1 1.71 0 3.1 1.39 3.1 3.1v2z",
                    }
                }
            }
        };
    }
    match event.shield.clone() {
        Some(shield) => {
            let class = if shield.tone == ShieldTone::Red {
                "e2e-glyph shield red"
            } else {
                "e2e-glyph shield grey"
            };
            rsx! {
                span {
                    class: "{class}",
                    title: "{shield.message}",
                    svg { view_box: "0 0 24 24",
                        path {
                            d: "M12 1L3 5v6c0 5.55 3.84 10.74 9 12 5.16-1.26 9-6.45 9-12V5l-9-4z",
                        }
                    }
                }
            }
        }
        None => rsx! {},
    }
}

/// The bubble: Matrix HTML when the sender provided it, the plain body
/// otherwise; emotes read as "* name action".
fn MessageBody(event: &DisplayEvent) -> Element {
    match &event.content {
        Some(DisplayContent::Message {
            msgtype,
            body,
            formatted_body,
            format,
            media,
            url_previews,
        }) => {
            if msgtype == "m.emote" {
                return rsx! {
                    div { class: "bubble emote",
                        span { class: "muted", "* {event.sender_name} " }
                        span { class: "emote-text", "{body}" }
                    }
                };
            }
            // Images and stickers render as media tiles; their body is
            // the filename, which the tile carries as alt text. Without
            // an attachment the text fallback stands.
            if (msgtype == "m.image" || msgtype == "m.sticker")
                && let Some(media) = media
            {
                let sticker = msgtype == "m.sticker";
                return rsx! {
                    ImageTile {
                        event: event.clone(),
                        media: media.clone(),
                        sticker,
                    }
                };
            }
            // Videos, audio, and files render as their own faces; the
            // body is the filename, which the face carries.
            if msgtype == "m.video"
                && let Some(media) = media
            {
                return rsx! {
                    VideoMessage {
                        event: event.clone(),
                        media: media.clone(),
                    }
                };
            }
            if msgtype == "m.audio"
                && let Some(media) = media
            {
                return rsx! {
                    AudioMessage {
                        event: event.clone(),
                        media: media.clone(),
                    }
                };
            }
            if msgtype == "m.file" {
                return rsx! {
                    FileRow {
                        event: event.clone(),
                        media: media.clone(),
                    }
                };
            }
            // A location message renders as a pin tile opening the spot
            // on OpenStreetMap; an unparseable geo URI falls through to
            // the plain-text bubble carrying the raw body.
            if msgtype == "m.location"
                && let Some(media) = media
                && let (Some(lat), Some(lon)) = (media.geo_lat, media.geo_lon)
            {
                return rsx! { LocationTile { lat, lon } };
            }
            // Sender-provided Matrix HTML renders as markup; everything
            // else stays plain text.
            let html = formatted_body
                .as_deref()
                .filter(|_| format.as_deref() == Some(MATRIX_HTML_FORMAT));
            rsx! {
                match html {
                    Some(html) => rsx! {
                        div { class: "bubble", {render_message_html(html)} }
                    },
                    None => rsx! { div { class: "bubble plain", "{body}" } },
                }
                if event.is_edited {
                    span { class: "edited-note", " (edited)" }
                }
                // Content-embedded link previews render below the text,
                // element's placement.
                for preview in url_previews {
                    UrlPreviewCard {
                        event_id: event.event_id.clone(),
                        preview: preview.clone(),
                    }
                }
            }
        }
        Some(DisplayContent::Poll { .. }) => rsx! {
            PollTile { event: event.clone() }
        },
        Some(DisplayContent::UnableToDecrypt) => rsx! {
            div { class: "bubble plain undecryptable", "Unable to decrypt message" }
        },
        _ => rsx! {},
    }
}

/// One poll: element's rules — a disclosed poll shows its tally once
/// the viewer has voted, an undisclosed one only once the poll has
/// ended; clicking an answer votes with it, and clicking the current
/// choice sends nothing. Votes after the poll ended never send.
#[component]
fn PollTile(event: DisplayEvent) -> Element {
    let Some(DisplayContent::Poll {
        question,
        answers,
        disclosed,
        ended,
        total_votes,
        my_answers,
        results,
        ..
    }) = event.content.clone()
    else {
        return rsx! {};
    };

    let show_results = ended || (disclosed && !my_answers.is_empty());
    let win_count = results.iter().map(|result| result.votes).max().unwrap_or(0);
    let summary = if ended {
        format!("Final result based on {}", votes_label(total_votes))
    } else if disclosed {
        if my_answers.is_empty() {
            if total_votes == 0 {
                "No votes cast".to_string()
            } else {
                format!("{} cast. Vote to see the results", votes_label(total_votes))
            }
        } else {
            format!("Based on {}", votes_label(total_votes))
        }
    } else {
        "Results will be visible when the poll is ended".to_string()
    };
    // The per-row tally lookup, collected before the rsx loop.
    let rows: Vec<(PollAnswer, usize)> = answers
        .iter()
        .map(|answer| {
            let votes = results
                .iter()
                .find(|result| result.answer_id == answer.id)
                .map_or(0, |result| result.votes);
            (answer.clone(), votes)
        })
        .collect();

    rsx! {
        div { class: "poll-tile",
            div { class: "poll-question", "{question}" }
            div { class: "poll-summary muted", "{summary}" }
            for (answer, answer_votes) in &rows {
                PollOptionRow {
                    answer: answer.clone(),
                    votes: *answer_votes,
                    total_votes,
                    show_results,
                    checked: (!ended && my_answers.iter().any(|selected| selected == &answer.id))
                        || (ended && win_count > 0 && *answer_votes == win_count),
                    winner: ended && win_count > 0 && *answer_votes == win_count,
                    ended,
                    event_id: event.event_id.clone(),
                }
            }
        }
    }
}

/// One answer row: the text, the tally bar and count once results show,
/// the winner trophy on a closed poll's top answers, and the click that
/// votes with it.
#[component]
fn PollOptionRow(
    answer: PollAnswer,
    votes: usize,
    total_votes: usize,
    show_results: bool,
    checked: bool,
    winner: bool,
    ended: bool,
    event_id: String,
) -> Element {
    let data = use_context::<AppData>();
    let percent = if show_results && total_votes > 0 {
        ((votes as f64 * 100.0) / total_votes as f64).round() as u32
    } else {
        0
    };
    let onclick = {
        let event_id = event_id.clone();
        let answer_id = answer.id.clone();
        let answer_text = answer.text.clone();
        move |_: Event<MouseData>| {
            // A closed poll takes no votes, and clicking the current
            // choice sends nothing — element's rules.
            if ended || checked {
                return;
            }
            let mut data = data;
            let event_id = event_id.clone();
            let answer_id = answer_id.clone();
            let answer_text = answer_text.clone();
            wasm_bindgen_futures::spawn_local(async move {
                if let Err(message) = ipc::vote_poll(&event_id, &answer_id, &answer_text).await {
                    tracing::warn!(%message, "poll vote could not be sent");
                    data.composer_error.set(Some(message));
                }
            });
        }
    };
    rsx! {
        button {
            class: if checked { "poll-option selected" } else { "poll-option" },
            disabled: ended,
            onclick,
            if show_results {
                span { class: "poll-option-bar", style: "width: {percent}%" }
            }
            span { class: "poll-option-text", "{answer.text}" }
            if winner {
                span { class: "poll-winner", "🏆" }
            }
            if show_results {
                span { class: "poll-option-count", "{votes_label(votes)}" }
            }
        }
    }
}

/// The pluralized vote count element displays on poll options.
fn votes_label(count: usize) -> String {
    if count == 1 {
        "1 vote".to_string()
    } else {
        format!("{count} votes")
    }
}

/// A location message: element renders a Leaflet map with a marker in
/// the bubble; Taqueti carries no map library, so the tile is a static
/// pin whose click opens the spot on OpenStreetMap.
#[component]
fn LocationTile(lat: f64, lon: f64) -> Element {
    let onclick = move |_| {
        let url = map_link(lat, lon);
        wasm_bindgen_futures::spawn_local(async move {
            if let Err(message) = ipc::open_url(&url).await {
                tracing::warn!(%message, "map link could not be opened");
            }
        });
    };
    rsx! {
        button {
            class: "location-tile",
            title: "Open in OpenStreetMap",
            onclick,
            span { class: "location-pin", "📍" }
            span { class: "location-coords", "{lat:.4}, {lon:.4}" }
        }
    }
}

/// element's makeMapSiteLink: the OpenStreetMap view centered on the
/// coordinates at map zoom 16.
fn map_link(lat: f64, lon: f64) -> String {
    format!("https://www.openstreetmap.org/?mlat={lat}&mlon={lon}#map=16/{lat}/{lon}")
}

/// One content-embedded link preview: element's media-preview tile —
/// the banner image on top once cached, a link icon beside the title
/// and description below, and the title opening the link in a new tab.
/// The body line falls back to the site name, element's rule.
#[component]
fn UrlPreviewCard(event_id: String, preview: DisplayUrlPreview) -> Element {
    let data = use_context::<AppData>();
    // Read, not peek: download progress re-renders the card.
    let entry = data
        .preview_media
        .read()
        .get(&preview_key(&event_id, &preview.link))
        .cloned();
    let banner = entry.as_ref().and_then(|entry| ready_path(Some(entry)));
    let link = preview.link.clone();
    let on_open = move |_| {
        let link = link.clone();
        wasm_bindgen_futures::spawn_local(async move {
            if let Err(message) = ipc::open_url(&link).await {
                tracing::warn!(%message, "preview link could not be opened");
            }
        });
    };
    let body_line = preview
        .description
        .as_deref()
        .filter(|description| !description.is_empty())
        .unwrap_or(preview.site_name.as_str());
    rsx! {
        div { class: "url-preview-card",
            if let Some(path) = banner {
                img {
                    class: "url-preview-banner",
                    src: "{ipc::asset_url(path)}",
                    alt: "{preview.title}",
                }
            }
            div { class: "url-preview-row",
                span { class: "url-preview-icon",
                    svg { view_box: "0 0 24 24",
                        path {
                            d: "M3.9 12c0-1.71 1.39-3.1 3.1-3.1h4V7H7c-2.76 0-5 2.24-5 5s2.24 5 5 5h4v-1.9H7c-1.71 0-3.1-1.39-3.1-3.1zM8 13h8v-2H8v2zm9-6h-4v1.9h4c1.71 0 3.1 1.39 3.1 3.1s-1.39 3.1-3.1 3.1h-4V17h4c2.76 0 5-2.24 5-5s-2.24-5-5-5z",
                        }
                    }
                }
                div { class: "url-preview-text",
                    button {
                        class: "url-preview-title",
                        title: "{preview.link}",
                        onclick: on_open,
                        "{preview.title}"
                    }
                    div { class: "url-preview-body", "{body_line}" }
                }
            }
        }
    }
}

/// An event type this client does not know: element hides such events
/// behind a developer toggle, Taqueti always shows the row — with
/// element's "Event source" toggle revealing the pretty-printed wire
/// JSON when the event carries one.
#[component]
fn UnknownEventTile(event_type: String, raw_json: Option<String>) -> Element {
    let mut expanded = use_signal(|| false);
    let toggle_label = if *expanded.read() {
        "Hide event source"
    } else {
        "Event source"
    };
    rsx! {
        div { class: "unknown-event",
            div { class: "unknown-event-line", "Unsupported event: {event_type}" }
            if let Some(json) = raw_json {
                button {
                    class: "unknown-event-toggle",
                    onclick: move |_| expanded.toggle(),
                    "{toggle_label}"
                }
                if *expanded.read() {
                    pre { class: "event-source", "{json}" }
                }
            }
        }
    }
}

/// One image or sticker message: the cached file once the shell has it,
/// its blurhash placeholder until then, download progress and errors
/// along the way. Every image carries element's hover banner — its
/// filename with the size — and animated images add the GIF badge,
/// swapping to the full file while hovered: Taqueti has no GIF setting
/// yet, so animations never play on their own.
#[component]
fn ImageTile(event: DisplayEvent, media: DisplayMedia, sticker: bool) -> Element {
    let data = use_context::<AppData>();
    // Read, not peek: download progress re-renders the tile.
    let entry = data.media.read().get(&event.event_id).cloned();
    // The animated file the hover swap shows; only animated images ask
    // for it.
    let gif = media.animated && !sticker;
    let full = if gif {
        data.media_full.read().get(&event.event_id).cloned()
    } else {
        None
    };
    let mut hover = use_signal(|| false);

    let ready = matches!(
        entry.as_ref().and_then(|entry| entry.state.as_ref()),
        Some(MediaState::Ready { .. })
    );
    let sizing = frame_sizing(&media, ready);
    let tile_class = if sticker {
        "m-image-tile sticker"
    } else {
        "m-image-tile"
    };
    let alt = message_body(&event);
    let label = file_label(&media, &alt);

    // The hover swap needs the full file cached; until then the
    // thumbnail stands.
    let hovered = *hover.read();
    let animated_src = ready_path(full.as_ref());
    let show_full = hovered && gif && animated_src.is_some();

    // Clicking an image opens the lightbox on it; stickers stay put.
    let click_data = data;
    let click_event = event.clone();
    let on_click = move |_: Event<MouseData>| {
        if !sticker {
            open_lightbox_from(&click_data, &click_event);
        }
    };
    let on_enter = move |_: Event<MouseData>| hover.set(true);
    let on_leave = move |_: Event<MouseData>| hover.set(false);

    let (state_class, content) = match entry.as_ref().and_then(|entry| entry.state.as_ref()) {
        Some(MediaState::Ready { path }) => {
            let src = match (show_full, animated_src) {
                (true, Some(animated)) => animated,
                _ => path.as_str(),
            };
            (
                "",
                rsx! {
                    img {
                        class: "m-image",
                        src: "{ipc::asset_url(src)}",
                        alt: "{alt}",
                        title: "{alt}",
                    }
                },
            )
        }
        Some(MediaState::Failed { error }) => (
            " failed",
            rsx! {
                span { class: "media-error", "Couldn't load media: {error}" }
                {media_retry_button(data, event.event_id.clone(), false)}
            },
        ),
        Some(MediaState::Downloading { received, total }) => (
            "",
            rsx! {
                {placeholder(&media)}
                span { class: "media-progress", "{progress_label(*received, *total)}" }
            },
        ),
        // No state yet: the request is in flight or about to be sent.
        None => ("", rsx! { {placeholder(&media)} }),
    };

    rsx! {
        div {
            class: "{tile_class}{state_class}",
            style: "{sizing}",
            onclick: on_click,
            onmouseenter: on_enter,
            onmouseleave: on_leave,
            {content}
            if gif && !hovered && ready {
                span { class: "gif-badge", "GIF" }
            }
            if hovered && ready {
                span { class: "m-image-banner", "{label}" }
            }
        }
    }
}

/// One file message: the classic pill — a clip, the file's name with
/// its size — whose click downloads it. Element's desktop-only
/// open-with and reveal-in-folder actions have no web counterpart, so
/// the row is download-only.
#[component]
fn FileRow(event: DisplayEvent, media: Option<DisplayMedia>) -> Element {
    let data = use_context::<AppData>();
    let name = media
        .as_ref()
        .and_then(|media| media.filename.clone())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| message_body(&event));
    // The size's parenthesised label, when the event carries one.
    let size_label = media
        .as_ref()
        .and_then(|media| media.size)
        .map(|size| format!("({})", format_jedec(size)));
    // Read, not peek: the click's download progress re-renders the row.
    let entry = data.media_full.read().get(&event.event_id).cloned();
    let progress = match entry.as_ref().and_then(|entry| entry.state.as_ref()) {
        Some(MediaState::Downloading { received, total }) => {
            Some(progress_label(*received, *total))
        }
        _ => None,
    };

    let on_click = {
        let event_id = event.event_id.clone();
        move |_| {
            let event_id = event_id.clone();
            wasm_bindgen_futures::spawn_local(async move {
                // Ask for the file first so the row can show the
                // download's progress; the shell's save step dedupes
                // against it and waits for the bytes.
                request_media_into(&data, &event_id, true).await;
                if let Err(message) = ipc::download_media(&event_id).await {
                    tracing::warn!(%message, event_id, "the file could not be downloaded");
                }
            });
        }
    };

    rsx! {
        button {
            class: "m-file-row",
            title: "{name}",
            onclick: on_click,
            span { class: "m-file-icon", "📎" }
            span { class: "m-file-name", "{name}" }
            if let Some(size_label) = size_label {
                span { class: "m-file-size", "{size_label}" }
            }
            if let Some(progress) = progress {
                span { class: "m-file-progress", "{progress}" }
            }
            span { class: "m-file-download", "⬇" }
        }
    }
}

/// One audio message: element's player face — the file's name, a
/// play/pause button, a seek bar, and elapsed over total time — with
/// the voice message's waveform above. The media element itself stays
/// hidden and the room plays one audio message at a time. Nothing
/// autoplays.
#[component]
fn AudioMessage(event: DisplayEvent, media: DisplayMedia) -> Element {
    let data = use_context::<AppData>();
    // Read, not peek: download progress and playback re-render the row.
    let entry = data.media_full.read().get(&event.event_id).cloned();
    let mut playing = use_signal(|| false);
    let mut position_ms = use_signal(|| 0u64);
    let mut dragging = use_signal(|| false);
    // The event's advertised duration stands in until the element
    // reports the real one.
    let duration_ms = use_signal(move || media.duration_ms.unwrap_or(0));

    let audio_id = format!("audio-{}", event.event_id);
    let seek_id = format!("seek-{}", event.event_id);
    let src = ready_path(entry.as_ref()).map(ipc::asset_url);
    let label = file_label(&media, &message_body(&event));

    // The hidden element's events drive the player's face.
    let on_play = {
        let mut data = data;
        let event_id = event.event_id.clone();
        move |_| {
            // The room plays one audio message at a time: pausing the
            // previous player fires its own pause handler.
            if let Some(previous) = data
                .now_playing
                .peek()
                .clone()
                .filter(|previous| *previous != event_id)
            {
                pause_media(&format!("audio-{previous}"));
            }
            data.now_playing.set(Some(event_id.clone()));
            playing.set(true);
        }
    };
    let on_pause = move |_| playing.set(false);
    let on_time = {
        let audio_id = audio_id.clone();
        move |_| {
            if let Some(element) = media_element(&audio_id) {
                position_ms.set((element.current_time() * 1000.0) as u64);
            }
        }
    };
    // Two slots, two closures: a handler that captures the id moves
    // into whichever slot takes it first.
    let on_loaded = {
        let audio_id = audio_id.clone();
        move |_| audio_duration(&audio_id, duration_ms)
    };
    let on_duration = {
        let audio_id = audio_id.clone();
        move |_| audio_duration(&audio_id, duration_ms)
    };
    let on_ended = move |_| {
        playing.set(false);
        position_ms.set(0);
    };

    let toggle = {
        let audio_id = audio_id.clone();
        move |_| {
            if let Some(element) = media_element(&audio_id) {
                if element.paused() {
                    let _ = element.play();
                } else {
                    let _ = element.pause();
                }
            }
        }
    };

    // Seeking: the pointer's position across the bar, clamped to the
    // file's length.
    let on_seek_down = {
        let audio_id = audio_id.clone();
        let seek_id = seek_id.clone();
        move |evt: Event<MouseData>| {
            dragging.set(true);
            if let Some(fraction) = pointer_fraction(&evt, &seek_id) {
                seek_media(&audio_id, position_ms, fraction);
            }
        }
    };
    let on_seek_move = {
        let audio_id = audio_id.clone();
        let seek_id = seek_id.clone();
        move |evt: Event<MouseData>| {
            if *dragging.peek()
                && let Some(fraction) = pointer_fraction(&evt, &seek_id)
            {
                seek_media(&audio_id, position_ms, fraction);
            }
        }
    };
    let on_seek_up = move |_| dragging.set(false);

    let total = *duration_ms.read();
    let position = (*position_ms.read()).min(total);
    let fraction = if total > 0 {
        position as f64 / total as f64
    } else {
        0.0
    };
    let play_title = if *playing.read() { "Pause" } else { "Play" };
    // The waveform's bars: the peaks scaled to heights — a floor keeps
    // silent peaks visible — each with the class its position earns.
    let bars: Vec<(u32, String)> = media
        .waveform
        .as_deref()
        .map(|peaks| {
            let peaks = waveform_bars(peaks);
            let count = peaks.len();
            peaks
                .iter()
                .enumerate()
                .map(|(index, peak)| {
                    let played = (index as f64) / (count as f64) < fraction;
                    (
                        (u32::from(*peak) * 100 / 1024).max(4),
                        if played {
                            "m-audio-bar played".to_string()
                        } else {
                            "m-audio-bar".to_string()
                        },
                    )
                })
                .collect()
        })
        .unwrap_or_default();

    rsx! {
        div {
            class: "m-audio",
            // The hidden element does the playing; the face above is
            // the player's controls.
            if let Some(src) = &src {
                audio {
                    id: "{audio_id}",
                    class: "m-audio-element",
                    src: "{src}",
                    "preload": "metadata",
                    onplay: on_play,
                    onpause: on_pause,
                    ontimeupdate: on_time,
                    onloadedmetadata: on_loaded,
                    ondurationchange: on_duration,
                    onended: on_ended,
                }
            }
            span { class: "m-audio-name", "{label}" }
            match entry.as_ref().and_then(|entry| entry.state.as_ref()) {
                Some(MediaState::Ready { .. }) => rsx! {
                    if !bars.is_empty() {
                        div {
                            class: "m-audio-waveform",
                            for (height, class) in &bars {
                                div {
                                    class: "{class}",
                                    style: "height: {height}%",
                                }
                            }
                        }
                    }
                    div {
                        class: "m-audio-controls",
                        button {
                            class: "m-audio-play",
                            title: "{play_title}",
                            onclick: toggle,
                            if *playing.read() { "⏸" } else { "▶" }
                        }
                        div {
                            id: "{seek_id}",
                            class: "m-audio-seek",
                            onmousedown: on_seek_down,
                            onmousemove: on_seek_move,
                            onmouseup: on_seek_up,
                            onmouseleave: on_seek_up,
                            div {
                                class: "m-audio-seek-fill",
                                style: "width: {(fraction * 100.0) as u32}%",
                            }
                        }
                        span {
                            class: "m-audio-time",
                            "{format_duration(position)} / {format_duration(total)}"
                        }
                    }
                },
                Some(MediaState::Failed { error }) => rsx! {
                    span { class: "media-error", "Couldn't load audio: {error}" }
                    {media_retry_button(data, event.event_id.clone(), true)}
                },
                Some(MediaState::Downloading { received, total }) => rsx! {
                    span { class: "media-progress", "{progress_label(*received, *total)}" }
                },
                // No state yet: the request is in flight or about to
                // be sent; the name alone stands.
                None => rsx! {},
            }
        }
    }
}

/// One video message: the poster while the shell fetches the file, then
/// the video with native controls. Nothing autoplays.
#[component]
fn VideoMessage(event: DisplayEvent, media: DisplayMedia) -> Element {
    let data = use_context::<AppData>();
    // Read, not peek: download progress re-renders the video.
    let display = data.media.read().get(&event.event_id).cloned();
    let full = data.media_full.read().get(&event.event_id).cloned();
    let sizing = tile_sizing(&media);

    // The poster is the display copy — but only when it is a file of
    // its own: a thumbnail-less event's display copy is the video.
    let poster = ready_path(display.as_ref()).filter(|_| {
        display.as_ref().and_then(|entry| entry.mxc.as_deref())
            != full.as_ref().and_then(|entry| entry.mxc.as_deref())
    });

    let face = match full.as_ref().and_then(|entry| entry.state.as_ref()) {
        Some(MediaState::Ready { path }) => {
            let url = ipc::asset_url(path);
            match poster {
                Some(poster) => rsx! {
                    video {
                        class: "m-video-element",
                        controls: true,
                        src: "{url}",
                        poster: "{ipc::asset_url(poster)}",
                        "preload": "metadata",
                    }
                },
                None => rsx! {
                    video {
                        class: "m-video-element",
                        controls: true,
                        src: "{url}",
                        "preload": "metadata",
                    }
                },
            }
        }
        Some(MediaState::Failed { error }) => rsx! {
            span { class: "media-error", "Couldn't load video: {error}" }
            {media_retry_button(data, event.event_id.clone(), true)}
        },
        Some(MediaState::Downloading { received, total }) => rsx! {
            {poster_face(&media, poster)}
            span { class: "media-progress", "{progress_label(*received, *total)}" }
        },
        // No state yet: the request is in flight or about to be sent.
        None => rsx! { {poster_face(&media, poster)} },
    };

    let failed = matches!(
        full.as_ref().and_then(|entry| entry.state.as_ref()),
        Some(MediaState::Failed { .. })
    );
    rsx! {
        div {
            class: if failed { "m-video failed" } else { "m-video" },
            style: "{sizing}",
            {face}
        }
    }
}

/// The video's face before its file lands: the cached poster, or the
/// blurhash placeholder without one.
fn poster_face(media: &DisplayMedia, poster: Option<&str>) -> Element {
    match poster {
        Some(path) => rsx! {
            img {
                class: "m-video-poster",
                src: "{ipc::asset_url(path)}",
            }
        },
        None => rsx! { {placeholder(media)} },
    }
}

/// The download failure's retry button: re-asks the shell for this
/// event's media, into the map `full` selects.
fn media_retry_button(data: AppData, event_id: String, full: bool) -> Element {
    rsx! {
        button {
            class: "retry-button",
            title: "Retry the download",
            onclick: {
                move |evt: Event<MouseData>| {
                    // The retry is not the media's own click action.
                    evt.stop_propagation();
                    spawn_media_request(data, event_id.clone(), full)
                }
            },
            "Retry"
        }
    }
}

/// Ask the shell to cache one event's media and record the reply in the
/// map the request targets: the display copy in `media`, the full file
/// in `media_full`.
async fn request_media_into(data: &AppData, event_id: &str, full: bool) {
    let result = ipc::request_media(event_id, full).await;
    let mut signal = if full { data.media_full } else { data.media };
    let mut media = signal.write();
    match result {
        Ok(requested) => {
            if let Some(entry) = media.get_mut(event_id) {
                entry.mxc = Some(requested.mxc.clone());
                entry.state = Some(requested.state);
            }
        }
        Err(message) => {
            tracing::warn!(%message, event_id, "media request failed");
            if let Some(entry) = media.get_mut(event_id) {
                entry.state = Some(MediaState::Failed { error: message });
            }
        }
    }
}

/// The same request, spawned: the timeline effect and the media faces
/// fire and forget.
fn spawn_media_request(data: AppData, event_id: String, full: bool) {
    wasm_bindgen_futures::spawn_local(async move {
        request_media_into(&data, &event_id, full).await;
    });
}

/// The preview bookkeeping key: one message can carry several preview
/// images, so the event ID alone does not identify one.
fn preview_key(event_id: &str, link: &str) -> String {
    format!("{event_id}|{link}")
}

async fn request_preview_into(data: &AppData, event_id: &str, link: &str) {
    let key = preview_key(event_id, link);
    let result = ipc::request_preview_media(event_id, link).await;
    let mut signal = data.preview_media;
    let mut media = signal.write();
    match result {
        Ok(requested) => {
            if let Some(entry) = media.get_mut(&key) {
                entry.mxc = Some(requested.mxc.clone());
                entry.state = Some(requested.state);
            }
        }
        Err(message) => {
            tracing::warn!(%message, event_id, link, "preview image request failed");
            if let Some(entry) = media.get_mut(&key) {
                entry.state = Some(MediaState::Failed { error: message });
            }
        }
    }
}

/// The preview request, spawned: the timeline effect fires and forgets.
fn spawn_preview_request(data: AppData, event_id: String, link: String) {
    wasm_bindgen_futures::spawn_local(async move {
        request_preview_into(&data, &event_id, &link).await;
    });
}

/// The cached file's path, when the shell reports the entry ready.
fn ready_path(entry: Option<&EventMedia>) -> Option<&str> {
    match entry?.state.as_ref() {
        Some(MediaState::Ready { path }) => Some(path.as_str()),
        _ => None,
    }
}

/// The page's media element by id, for driving playback from the
/// player's controls.
fn media_element(id: &str) -> Option<web_sys::HtmlMediaElement> {
    web_sys::window()?
        .document()?
        .get_element_by_id(id)?
        .dyn_into::<web_sys::HtmlMediaElement>()
        .ok()
}

/// Pause the element with this id, if it exists.
fn pause_media(id: &str) {
    if let Some(element) = media_element(id) {
        let _ = element.pause();
    }
}

/// The element's duration, once it reports one.
fn audio_duration(audio_id: &str, mut duration_ms: Signal<u64>) {
    if let Some(element) = media_element(audio_id) {
        let duration = element.duration();
        if duration.is_finite() && duration > 0.0 {
            duration_ms.set((duration * 1000.0) as u64);
        }
    }
}

/// Move the element's playhead to a fraction of its length, keeping
/// the player's clock in step.
fn seek_media(audio_id: &str, mut position: Signal<u64>, fraction: f64) {
    if let Some(element) = media_element(audio_id) {
        let duration = element.duration();
        if duration.is_finite() && duration > 0.0 {
            element.set_current_time((fraction * duration).clamp(0.0, duration));
            position.set((fraction * duration * 1000.0) as u64);
        }
    }
}

/// The pointer's position across an element as a 0–1 fraction — the
/// seek bar's click and drag anchor.
fn pointer_fraction(evt: &Event<MouseData>, id: &str) -> Option<f64> {
    let element = web_sys::window()?.document()?.get_element_by_id(id)?;
    let rect = element.get_bounding_client_rect();
    let width = rect.width();
    if width <= 0.0 {
        return None;
    }
    let point = evt.data.client_coordinates();
    Some(((point.x - rect.left()) / width).clamp(0.0, 1.0))
}

/// The waveform's bars: the event's peaks, aggregated down to at most
/// 48 columns so a dense peaks list stays readable.
fn waveform_bars(peaks: &[u16]) -> Vec<u16> {
    const MAX_BARS: usize = 48;
    if peaks.len() <= MAX_BARS {
        return peaks.to_vec();
    }
    let bucket = peaks.len().div_ceil(MAX_BARS);
    peaks
        .chunks(bucket)
        .map(|chunk| chunk.iter().copied().max().unwrap_or(0))
        .collect()
}

/// A playback position as `m:ss`, the player's clock face.
fn format_duration(ms: u64) -> String {
    let seconds = ms / 1000;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// A file's presentable label: its name with the size in parentheses —
/// element's `presentableTextForFile`.
fn file_label(media: &DisplayMedia, fallback: &str) -> String {
    let name = media
        .filename
        .as_deref()
        .filter(|name| !name.is_empty())
        .unwrap_or(fallback);
    match media.size {
        Some(size) => format!("{name} ({})", format_jedec(size)),
        None => name.to_string(),
    }
}

/// Element's file-size label: base-2 units spelled `KB`/`MB`/`GB`, two
/// decimal places with trailing zeros stripped — `20.35 KB`, `1.5 KB`,
/// `5 MB`.
fn format_jedec(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        return format!("{bytes} B");
    }
    // Two decimals, then a value that rounded up into the next unit
    // climbs into it — `1023.9995 KB` shows as `1 MB`.
    let mut rounded = (value * 100.0).round() / 100.0;
    if rounded >= 1024.0 && unit + 1 < UNITS.len() {
        rounded /= 1024.0;
        unit += 1;
    }
    let text = format!("{rounded:.2}");
    let trimmed = text.trim_end_matches('0').trim_end_matches('.');
    format!("{trimmed} {}", UNITS[unit])
}

/// Open the lightbox on `clicked`: the navigable set is the timeline's
/// image messages, oldest first, with the clicked event as the start.
fn open_lightbox_from(data: &AppData, clicked: &DisplayEvent) {
    let Some(snapshot) = data.timeline.read().clone() else {
        return;
    };
    let events: Vec<DisplayEvent> = snapshot
        .events
        .into_iter()
        .filter(|event| {
            matches!(
                &event.content,
                Some(DisplayContent::Message { msgtype, .. }) if msgtype == "m.image"
            )
        })
        .collect();
    let Some(index) = events
        .iter()
        .position(|event| event.event_id == clicked.event_id)
    else {
        return;
    };
    // The signal is `Copy`; pulling the handle out lets a shared `AppData`
    // still drive the update through the signal's interior mutability.
    let mut lightbox = data.lightbox;
    lightbox.set(Some(Lightbox { events, index }));
}

/// The tile's frame for a loading state: unknown dimensions get the
/// placeholder's 4:3.
pub(crate) fn tile_sizing(media: &DisplayMedia) -> String {
    frame_sizing(media, false)
}

/// The tile's frame: element's `suggestedSize` at the default
/// preference — the event's proportions inside a 324×324 (landscape) or
/// 183×324 (portrait) box. Unknown dimensions get the placeholder's 4:3
/// — unless the image has loaded (`loaded`), in which case it keeps its
/// natural proportions: forcing the placeholder's frame on a loaded
/// image crops anything that isn't 4:3, and element forces no ratio
/// here at all.
fn frame_sizing(media: &DisplayMedia, loaded: bool) -> String {
    let Some((width, height)) = tile_dimensions(media) else {
        return if loaded {
            "width: min(100%, 320px);".to_string()
        } else {
            "width: min(100%, 320px); aspect-ratio: 4/3;".to_string()
        };
    };
    let aspect = width as f64 / height as f64;
    let (max_width, max_height) = if aspect < 1.0 { (183, 324) } else { (324, 324) };
    let constrained_w = width.min(max_width);
    let constrained_h = height.min(max_height);
    let (w, _) = if constrained_h as f64 * aspect < constrained_w as f64 {
        (
            (constrained_h as f64 * aspect).floor() as u64,
            constrained_h,
        )
    } else {
        (
            constrained_w,
            (constrained_w as f64 / aspect).floor() as u64,
        )
    };
    format!("width: min(100%, {w}px); aspect-ratio: {width}/{height};")
}

/// The event's dimensions when they're usable for sizing a tile.
fn tile_dimensions(media: &DisplayMedia) -> Option<(u64, u64)> {
    match (media.width, media.height) {
        (Some(width), Some(height)) if width > 0 && height > 0 => Some((width, height)),
        _ => None,
    }
}

/// The tile's pre-load face: the event's blurhash decoded to a tiny SVG
/// the browser stretches into a blur, or a flat panel without one. An
/// invalid hash renders the panel too.
pub(crate) fn placeholder(media: &DisplayMedia) -> Element {
    let Some(hash) = media.blurhash.as_deref() else {
        return rsx! { div { class: "blurhash-fallback" } };
    };
    let (width, height) = placeholder_pixels(media);
    let Ok(rgba) = blurhash::decode(hash, width, height, 1.0) else {
        return rsx! { div { class: "blurhash-fallback" } };
    };
    let cells: Vec<Element> = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .enumerate()
        .map(|(index, pixel)| {
            let (x, y) = (index as u32 % width, index as u32 / width);
            let (r, g, b) = (pixel[0], pixel[1], pixel[2]);
            rsx! {
                rect {
                    x: "{x}",
                    y: "{y}",
                    width: "1",
                    height: "1",
                    fill: "rgb({r}, {g}, {b})",
                }
            }
        })
        .collect();
    rsx! {
        svg {
            class: "blurhash",
            view_box: "0 0 {width} {height}",
            preserve_aspect_ratio: "none",
            {cells.into_iter()}
        }
    }
}

/// The blurhash decode size: the event's proportions at a size too
/// small to matter — the browser's stretch is the blur.
fn placeholder_pixels(media: &DisplayMedia) -> (u32, u32) {
    const LONGEST: u32 = 16;
    match tile_dimensions(media) {
        Some((width, height)) => {
            let scale = f64::from(LONGEST) / u64::max(width, height) as f64;
            let scaled = |value: u64| ((value as f64 * scale).round().max(1.0)) as u32;
            (scaled(width), scaled(height))
        }
        None => (4, 3),
    }
}

/// The download's progress: a percentage once the server's content
/// length is known, bytes until then.
pub(crate) fn progress_label(received: u64, total: u64) -> String {
    if total > 0 {
        format!(
            "Downloading… {:.0}%",
            received as f64 / total as f64 * 100.0
        )
    } else {
        format!("Downloading… {}", format_bytes(received))
    }
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.0} KB", bytes as f64 / KB)
    } else {
        format!("{:.1} MB", bytes as f64 / (KB * KB))
    }
}

/// The timeline's scroll container, for measuring and moving the scroll.
fn scroll_element() -> Option<web_sys::Element> {
    scroll_element_by_id("timeline-scroll")
}

/// The thread panel's scroll container.
fn thread_scroll_element() -> Option<web_sys::Element> {
    scroll_element_by_id("thread-scroll")
}

/// The thread list's scroll container.
fn thread_list_scroll_element() -> Option<web_sys::Element> {
    scroll_element_by_id("thread-list-scroll")
}

fn scroll_element_by_id(id: &str) -> Option<web_sys::Element> {
    web_sys::window()?.document()?.get_element_by_id(id)
}

/// Centre a row in its scroll container — element's permalink jump
/// lands the reader mid-window — when the row exists.
fn centre_row(element: &web_sys::Element, row_id: &str) -> bool {
    let Some(row) = scroll_element_by_id(row_id) else {
        return false;
    };
    let row_rect = row.get_bounding_client_rect();
    let element_rect = element.get_bounding_client_rect();
    let view_centre = element_rect.top() + element.client_height() as f64 / 2.0;
    let row_centre = row_rect.top() + row_rect.height() / 2.0;
    let next = element.scroll_top() as f64 + (row_centre - view_centre);
    element.set_scroll_top(next.max(0.0) as i32);
    true
}

/// A message's timestamp as the local HH:MM element shows next to the
/// sender name.
fn format_time(ts_ms: u64) -> String {
    let date = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(ts_ms as f64));
    format!("{:02}:{:02}", date.get_hours(), date.get_minutes())
}

/// The quoted sender's name; the shell could not resolve it.
fn reply_sender_name(reply: &ReplyPreview) -> &str {
    reply.sender_name.as_deref().unwrap_or("Unknown user")
}

/// Everyone who reacted with a key, for the chip's tooltip.
fn reaction_senders(reaction: &Reaction) -> String {
    reaction.senders.join(", ")
}

/// The message's plain body, for the composer's reply quote.
fn message_body(event: &DisplayEvent) -> String {
    match &event.content {
        Some(DisplayContent::Message { body, .. }) => body.clone(),
        _ => String::new(),
    }
}

/// The message's body for the composer's edit mode: an emote carries
/// the `/me ` prefix back, so saving the edit keeps the emote msgtype
/// (element loads emotes for editing the same way).
fn edit_body(event: &DisplayEvent) -> String {
    match &event.content {
        Some(DisplayContent::Message { msgtype, body, .. }) if msgtype == "m.emote" => {
            format!("/me {body}")
        }
        _ => message_body(event),
    }
}

/// A reply quote's body: one line, trimmed to what fits.
pub(crate) fn quote_snippet(body: &str) -> String {
    let collapsed = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() > 140 {
        format!("{}…", collapsed.chars().take(140).collect::<String>())
    } else {
        collapsed
    }
}

/// Element's thread chip label: "1 reply" / "N replies".
fn reply_count_label(count: u64) -> String {
    if count == 1 {
        "1 reply".to_string()
    } else {
        format!("{count} replies")
    }
}

/// The typing row's sentence, in element's words.
fn typing_text(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => format!("{one} is typing…"),
        [first, second] => format!("{first} and {second} are typing…"),
        _ => "Several people are typing…".to_string(),
    }
}

/// Element's invite preview: element never peeks inside an invited room
/// (a spam vector), so the invite replaces the timeline — who invited
/// you, their reason behind a toggle, and the accept/decline buttons.
/// Accepting refreshes the list and opens the now-joined timeline;
/// declining heads home, as element does.
#[component]
fn InvitePreview() -> Element {
    let data = use_context::<AppData>();
    let mut details = use_signal(|| None::<ipc::InviteDetails>);
    // The in-flight operation's label: "Joining…" or "Rejecting invite…".
    let mut busy = use_signal(|| None::<String>);
    let mut error = use_signal(|| None::<String>);
    // Element hides the inviter's reason behind a toggle.
    let mut show_reason = use_signal(|| false);
    // Only the latest room's details land.
    let mut fetch_seq = use_signal(|| 0u64);

    // The selection drives the preview: switching rooms refetches.
    let fetch_data = data;
    use_effect(move || {
        let seq = *fetch_seq.peek() + 1;
        fetch_seq.set(seq);
        let Some(room) = fetch_data.selected_room.read().clone() else {
            return;
        };
        details.set(None);
        error.set(None);
        show_reason.set(false);
        wasm_bindgen_futures::spawn_local(async move {
            let result = ipc::invite_details(&room).await;
            if *fetch_seq.peek() != seq {
                return;
            }
            match result {
                Ok(resolved) => details.set(Some(resolved)),
                Err(message) => error.set(Some(message)),
            }
        });
    });

    let mut accept_data = data;
    let on_accept = Callback::new(move |_| {
        let Some(room) = accept_data.selected_room.read().clone() else {
            return;
        };
        busy.set(Some("Joining…".to_string()));
        error.set(None);
        wasm_bindgen_futures::spawn_local(async move {
            match ipc::accept_invite(&room).await {
                Ok(_) => {
                    // The room flips to joined; refresh the list and
                    // open its timeline.
                    accept_data.reload().await;
                    accept_data.select_room(&room).await;
                }
                Err(message) => {
                    error.set(Some(message));
                    busy.set(None);
                }
            }
        });
    });

    let mut decline_data = data;
    let on_decline = Callback::new(move |_| {
        let Some(room) = decline_data.selected_room.read().clone() else {
            return;
        };
        busy.set(Some("Rejecting invite…".to_string()));
        error.set(None);
        wasm_bindgen_futures::spawn_local(async move {
            match ipc::decline_invite(&room).await {
                Ok(()) => {
                    // Element heads home; the refresh drops the room
                    // from the list.
                    decline_data.selected_room.set(None);
                    decline_data.reload().await;
                }
                Err(message) => {
                    error.set(Some(message));
                    busy.set(None);
                }
            }
        });
    });

    let details_now = details.read().clone();
    let busy_now = busy.read().clone();
    let error_now = error.read().clone();
    let show_reason_now = *show_reason.read();
    let room_name = data.selected_room.read().clone().and_then(|id| {
        data.rooms
            .read()
            .iter()
            .find(|room| room.room_id == id)
            .map(|room| room.name.clone())
    });
    let title = match &room_name {
        Some(name) => format!("Do you want to join {name}?"),
        None => "Do you want to join this room?".to_string(),
    };

    rsx! {
        div { class: "invite-preview",
            h2 { "{title}" }
            if let Some(resolved) = &details_now {
                p {
                    class: "muted",
                    "Invited by {resolved.inviter_name.as_deref().unwrap_or(resolved.inviter_id.as_str())}"
                }
                p { class: "muted invite-inviter-id", "{resolved.inviter_id}" }
                if let Some(reason) = &resolved.reason {
                    if show_reason_now {
                        p { class: "invite-reason", "{reason}" }
                    } else {
                        button {
                            class: "link",
                            onclick: move |_| show_reason.set(true),
                            "View message"
                        }
                    }
                }
            }
            if let Some(message) = &error_now {
                p { class: "error", "{message}" }
            }
            div { class: "invite-actions",
                button {
                    disabled: busy_now.is_some(),
                    onclick: on_accept,
                    if busy_now.as_deref() == Some("Joining…") { "Joining…" } else { "Accept" }
                }
                button {
                    disabled: busy_now.is_some(),
                    onclick: on_decline,
                    if busy_now.as_deref() == Some("Rejecting invite…") {
                        "Rejecting invite…"
                    } else {
                        "Decline"
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn media(width: Option<u64>, height: Option<u64>) -> DisplayMedia {
        DisplayMedia {
            url: None,
            encrypted: false,
            thumbnail_url: None,
            width,
            height,
            mimetype: None,
            size: None,
            duration_ms: None,
            blurhash: None,
            animated: false,
            voice: false,
            waveform: None,
            filename: None,
            geo_uri: None,
            geo_lat: None,
            geo_lon: None,
        }
    }

    #[test]
    fn known_dimensions_size_the_event_proportions() {
        assert_eq!(
            frame_sizing(&media(Some(640), Some(480)), false),
            "width: min(100%, 324px); aspect-ratio: 640/480;"
        );
    }

    #[test]
    fn unknown_dimensions_reserve_the_placeholder_frame_while_loading() {
        assert_eq!(
            frame_sizing(&media(None, None), false),
            "width: min(100%, 320px); aspect-ratio: 4/3;"
        );
        // Zero dimensions are unknown ones.
        assert_eq!(
            frame_sizing(&media(Some(0), Some(0)), false),
            "width: min(100%, 320px); aspect-ratio: 4/3;"
        );
    }

    #[test]
    fn a_loaded_image_without_dimensions_keeps_natural_proportions() {
        // The placeholder's 4:3 frame would crop anything that isn't
        // 4:3 once the image is on screen.
        assert_eq!(
            frame_sizing(&media(None, None), true),
            "width: min(100%, 320px);"
        );
    }
}
