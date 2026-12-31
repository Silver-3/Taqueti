//! The selected room's timeline: rendering, scroll behaviour, and the
//! typing indicator.
//!
//! The shell owns the window and feeds `timeline-update` events; this
//! view is a pure renderer of the shared snapshot plus the scroll UX
//! around it — bottom-anchored reads, back-pagination with a preserved
//! position, a jump-to-latest counter, and the read marker.

use dioxus::prelude::*;

use crate::html::render_message_html;
use crate::ipc::{
    self, DisplayContent, DisplayEvent, EventCategory, Reaction, ReplyPreview, SendState,
};
use crate::store::{AppData, ComposerTarget};
use crate::views::composer::{ComposerView, quick_reactions};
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

    // Row actions: reply and edit hand the target to the composer, react
    // and retry go straight to the shell.
    let mut reply_data = data.clone();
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
    let mut edit_data = data.clone();
    let on_edit = Callback::new(move |event: DisplayEvent| {
        edit_data.edit_target.set(Some(ComposerTarget {
            event_id: event.event_id.clone(),
            sender: event.sender.clone(),
            sender_name: event.sender_name.clone(),
            body: message_body(&event),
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
    let row_context = RowContext {
        own_user,
        picker_open,
        on_reply,
        on_edit,
        on_react,
        on_retry,
    };

    // Selecting a room loads its timeline; the store drops replies from
    // rooms the user already left.
    let selection_data = data.clone();
    use_effect(move || {
        let selected = selection_data.selected_room.read().clone();
        let Some(room) = selected else {
            return;
        };
        let mut data = selection_data.clone();
        wasm_bindgen_futures::spawn_local(async move {
            data.select_room(&room).await;
        });
    });

    // Every snapshot lands here: a fresh room starts at the bottom, an
    // older page restores the position it displaced, and events arriving
    // while the reader is up the timeline feed the counter.
    let timeline_data = data.clone();
    use_effect(move || {
        let snapshot = timeline_data.timeline.read().clone();
        let Some(snapshot) = snapshot else {
            // The room changed: everything about the old timeline goes.
            seen_ids.write().clear();
            new_messages.set(0);
            at_bottom.set(true);
            anchor.set(None);
            loading_older.set(false);
            return;
        };
        let ids: Vec<String> = snapshot
            .events
            .iter()
            .map(|event| event.event_id.clone())
            .collect();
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

    // Scrolling: track the bottom edge — reaching it counts as reading —
    // and fetch the next older page when the reader reaches the top.
    let scroll_data = data.clone();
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
            let mut data = scroll_data.clone();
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

    // Landing on the newest message marks the room read.
    let on_jump = move |_| {
        if let Some(element) = scroll_element() {
            element.set_scroll_top(element.scroll_height());
        }
        at_bottom.set(true);
        new_messages.set(0);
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
    let (room_name, is_encrypted) = room_id.as_ref().map_or_else(
        || (String::new(), false),
        |id| {
            rooms.iter().find(|room| &room.room_id == id).map_or_else(
                || (id.clone(), false),
                |room| (room.name.clone(), room.is_encrypted),
            )
        },
    );

    rsx! {
        div { class: "timeline",
            div { class: "room-header",
                h1 { "{room_name}" }
                if is_encrypted {
                    span { class: "badge enc", title: "Encrypted", "🔒" }
                }
            }
            if let Some(message) = error {
                p { class: "banner error", "{message}" }
            }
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
                                Some(DisplayContent::Unknown { event_type }) => rsx! {
                                    div { class: "system-line muted",
                                        "Unsupported event: {event_type}"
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
}
/// One chat row: avatar column, sender header, reply quote, bubble,
/// reactions, a hover action bar, and the echo's delivery state.
fn MessageRow(event: &DisplayEvent, ctx: &RowContext) -> Element {
    // Echoes are this client's own sends: they carry the retry button
    // instead of the action bar.
    let is_echo = event.event_id.starts_with("txn:");
    // Read, not peek: opening the picker re-renders the rows.
    let picker_open = ctx.picker_open.read().as_deref() == Some(event.event_id.as_str());
    rsx! {
        div {
            class: if event.show_sender { "event-row" } else { "event-row grouped" },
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
                    }
                }
                if let Some(reply) = &event.reply_to {
                    div { class: "reply-quote",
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

/// The bubble: Matrix HTML when the sender provided it, the plain body
/// otherwise; emotes read as "* name action".
fn MessageBody(event: &DisplayEvent) -> Element {
    match &event.content {
        Some(DisplayContent::Message {
            msgtype,
            body,
            formatted_body,
            format,
        }) => {
            if msgtype == "m.emote" {
                return rsx! {
                    div { class: "bubble emote",
                        span { class: "muted", "* {event.sender_name} " }
                        span { class: "emote-text", "{body}" }
                    }
                };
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
            }
        }
        _ => rsx! {},
    }
}

/// The timeline's scroll container, for measuring and moving the scroll.
fn scroll_element() -> Option<web_sys::Element> {
    web_sys::window()?
        .document()?
        .get_element_by_id("timeline-scroll")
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

/// A reply quote's body: one line, trimmed to what fits.
pub(crate) fn quote_snippet(body: &str) -> String {
    let collapsed = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() > 140 {
        format!("{}…", collapsed.chars().take(140).collect::<String>())
    } else {
        collapsed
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
