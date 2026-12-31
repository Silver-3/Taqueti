//! The selected room's timeline: rendering, scroll behaviour, and the
//! typing indicator.
//!
//! The shell owns the window and feeds `timeline-update` events; this
//! view is a pure renderer of the shared snapshot plus the scroll UX
//! around it — bottom-anchored reads, back-pagination with a preserved
//! position, a jump-to-latest counter, and the read marker.

use dioxus::prelude::*;

use crate::ipc::{
    self, DisplayContent, DisplayEvent, EventCategory, Reaction, ReplyPreview, SendState,
};
use crate::store::AppData;
use crate::views::sidebar::initials;

/// Distance from the bottom that still counts as "at the bottom".
const BOTTOM_EDGE_PX: i32 = 48;
/// Distance from the top that triggers the older-page fetch.
const TOP_EDGE_PX: i32 = 96;
/// The Matrix HTML format senders advertise for `formatted_body`.
const MATRIX_HTML_FORMAT: &str = "org.matrix.custom.html";

#[component]
pub fn TimelineView() -> Element {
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
                                _ => MessageRow(event),
                            }
                        }
                    },
                }
            }
            div { class: "typing-row", "{typing_text(&typing)}" }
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
/// reactions, and the echo's delivery state.
fn MessageRow(event: &DisplayEvent) -> Element {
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
                    div { class: "send-state failed", "Failed to send: {error}" }
                } else if matches!(event.send_state, Some(SendState::Sending)) {
                    div { class: "send-state", "Sending…" }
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

/// A reply quote's body: one line, trimmed to what fits.
fn quote_snippet(body: &str) -> String {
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

/// Hand a link to the shell's opener plugin: it opens in the user's
/// default browser, never inside the app window.
fn open_link(url: String) {
    wasm_bindgen_futures::spawn_local(async move {
        if let Err(message) = ipc::open_url(&url).await {
            tracing::warn!(%message, "link could not be opened");
        }
    });
}

// -- Matrix HTML subset ----------------------------------------------------

/// A parsed node of a message's HTML: text or a supported element.
enum HtmlNode {
    Text(String),
    Element {
        tag: String,
        href: Option<String>,
        children: Vec<HtmlNode>,
    },
}

/// One `<…>` the parser recognized.
enum Tag {
    Close(String),
    Open(String, Option<String>),
    /// `<br>` and friends: no content and no closing tag.
    Void(String),
}

impl Tag {
    /// Parse the tag text right after `<`; the remainder starts after
    /// the closing `>`.
    fn parse(input: &str) -> Option<(Self, &str)> {
        let closing = input.starts_with('/');
        let body = input.strip_prefix('/').unwrap_or(input);
        let end = body.find('>')?;
        let head = body[..end].trim_end();
        let head = head.strip_suffix('/').unwrap_or(head).trim_end();
        let mut parts = head.splitn(2, char::is_whitespace);
        let name = parts.next()?.to_ascii_lowercase();
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric()) {
            return None;
        }
        let tag = if closing {
            Tag::Close(name)
        } else if name == "br" || name == "img" {
            Tag::Void(name)
        } else {
            let href = parts
                .next()
                .and_then(|attrs| attr_value(attrs, "href"))
                .and_then(|url| safe_url(&url));
            Tag::Open(name, href)
        };
        Some((tag, &body[end + 1..]))
    }
}

/// Parse message HTML into renderable nodes. The parser is lenient: an
/// unmatched close is ignored, unclosed elements close at the end, and
/// unknown tags render their children — element's sanitizer drops
/// disallowed tags but keeps their content.
fn parse_html(html: &str) -> Vec<HtmlNode> {
    let mut nodes: Vec<HtmlNode> = Vec::new();
    // Open elements, innermost last: (tag, href, children).
    let mut stack: Vec<(String, Option<String>, Vec<HtmlNode>)> = Vec::new();
    let mut text = String::new();
    let mut rest = html;

    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("<!--") {
            rest = match after.find("-->") {
                Some(end) => &after[end + 3..],
                None => "",
            };
            continue;
        }
        if let Some(after) = rest.strip_prefix('<') {
            match Tag::parse(after) {
                Some((Tag::Close(tag), remainder)) => {
                    flush_text(&mut stack, &mut nodes, &mut text);
                    close_up_to(&mut stack, &mut nodes, &tag);
                    rest = remainder;
                }
                Some((Tag::Open(tag, href), remainder)) => {
                    flush_text(&mut stack, &mut nodes, &mut text);
                    stack.push((tag, href, Vec::new()));
                    rest = remainder;
                }
                Some((Tag::Void(tag), remainder)) => {
                    flush_text(&mut stack, &mut nodes, &mut text);
                    // `<img>` and friends need the media pipeline; they
                    // stay out of the timeline for now.
                    if tag == "br" {
                        push_node(
                            &mut stack,
                            &mut nodes,
                            HtmlNode::Element {
                                tag,
                                href: None,
                                children: Vec::new(),
                            },
                        );
                    }
                    rest = remainder;
                }
                // A `<` that opens no known tag is literal text.
                None => {
                    text.push('<');
                    rest = after;
                }
            }
            continue;
        }
        let ch = rest.chars().next().expect("non-empty");
        text.push(ch);
        rest = &rest[ch.len_utf8()..];
    }

    flush_text(&mut stack, &mut nodes, &mut text);
    // Unclosed elements close at the end of the message, like a browser.
    let mut pending: Option<HtmlNode> = None;
    while let Some((tag, href, mut children)) = stack.pop() {
        if let Some(node) = pending.take() {
            children.push(node);
        }
        pending = Some(HtmlNode::Element {
            tag,
            href,
            children,
        });
    }
    if let Some(node) = pending {
        nodes.push(node);
    }
    nodes
}

/// Append a node to the innermost open element, or to the document.
fn push_node(
    stack: &mut [(String, Option<String>, Vec<HtmlNode>)],
    nodes: &mut Vec<HtmlNode>,
    node: HtmlNode,
) {
    match stack.last_mut() {
        Some((_, _, children)) => children.push(node),
        None => nodes.push(node),
    }
}

fn flush_text(
    stack: &mut [(String, Option<String>, Vec<HtmlNode>)],
    nodes: &mut Vec<HtmlNode>,
    text: &mut String,
) {
    if text.is_empty() {
        return;
    }
    let taken = std::mem::take(text);
    let decoded = decode_entities(&taken);
    push_node(stack, nodes, HtmlNode::Text(decoded));
}

/// Close the innermost element matching `tag`, nesting any unclosed
/// elements above it inside, like a browser's lenient parsing.
fn close_up_to(
    stack: &mut Vec<(String, Option<String>, Vec<HtmlNode>)>,
    nodes: &mut Vec<HtmlNode>,
    tag: &str,
) {
    let Some(position) = stack.iter().rposition(|(open, _, _)| open.as_str() == tag) else {
        return; // An unmatched close is ignored.
    };
    let mut nested = Vec::new();
    while stack.len() > position + 1 {
        let (tag, href, children) = stack.pop().expect("length checked");
        nested.push(HtmlNode::Element {
            tag,
            href,
            children,
        });
    }
    let (tag, href, mut children) = stack.pop().expect("position in range");
    children.extend(nested);
    push_node(
        stack,
        nodes,
        HtmlNode::Element {
            tag,
            href,
            children,
        },
    );
}

/// One attribute's value from a tag's attribute text.
fn attr_value(attrs: &str, name: &str) -> Option<String> {
    attrs.split_whitespace().find_map(|token| {
        token
            .split_once('=')
            .filter(|(key, _)| *key == name)
            .map(|(_, value)| value.trim_matches(|c| c == '"' || c == '\'').to_string())
    })
}

/// Link targets the client can open; anything else loses its URL.
fn safe_url(url: &str) -> Option<String> {
    let lowered = url.to_ascii_lowercase();
    if lowered.starts_with("https://")
        || lowered.starts_with("http://")
        || lowered.starts_with("mailto:")
    {
        Some(url.to_string())
    } else {
        None
    }
}

/// Decode the entities the Matrix HTML subset uses; anything else stays
/// literal.
fn decode_entities(text: &str) -> String {
    let mut decoded = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(position) = rest.find('&') {
        decoded.push_str(&rest[..position]);
        let after = &rest[position + 1..];
        let Some(end) = after.find(';') else {
            decoded.push('&');
            rest = after;
            continue;
        };
        let entity = &after[..end];
        let character = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some('\u{a0}'),
            _ => {
                // Numeric references: `&#65;` and `&#x41;`.
                let code = entity
                    .strip_prefix("#x")
                    .or(entity.strip_prefix("#X"))
                    .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                    .or_else(|| {
                        entity
                            .strip_prefix('#')
                            .and_then(|digits| digits.parse().ok())
                    });
                code.and_then(char::from_u32)
                    .filter(|c| !c.is_ascii_control())
            }
        };
        match character {
            Some(character) => decoded.push(character),
            // Unknown entity: keep it literal.
            None => {
                decoded.push('&');
                decoded.push_str(entity);
                decoded.push(';');
            }
        }
        rest = &after[end + 1..];
    }
    decoded.push_str(rest);
    decoded
}

fn render_message_html(html: &str) -> Element {
    render_nodes(&parse_html(html))
}

fn render_nodes(nodes: &[HtmlNode]) -> Element {
    rsx! { {nodes.iter().map(render_node)} }
}

fn render_node(node: &HtmlNode) -> Element {
    match node {
        HtmlNode::Text(text) => rsx! { "{text}" },
        HtmlNode::Element {
            tag,
            href,
            children,
        } => match tag.as_str() {
            "strong" | "b" => rsx! { strong {{render_nodes(children)}} },
            "em" | "i" => rsx! { em {{render_nodes(children)}} },
            "u" => rsx! { u {{render_nodes(children)}} },
            "del" | "s" | "strike" => rsx! { del {{render_nodes(children)}} },
            "code" => rsx! { code {{render_nodes(children)}} },
            "pre" => rsx! { pre {{render_nodes(children)}} },
            "blockquote" => rsx! { blockquote {{render_nodes(children)}} },
            "ul" => rsx! { ul {{render_nodes(children)}} },
            "ol" => rsx! { ol {{render_nodes(children)}} },
            "li" => rsx! { li {{render_nodes(children)}} },
            "p" => rsx! { p {{render_nodes(children)}} },
            "h1" => rsx! { h1 {{render_nodes(children)}} },
            "h2" => rsx! { h2 {{render_nodes(children)}} },
            "h3" => rsx! { h3 {{render_nodes(children)}} },
            "h4" => rsx! { h4 {{render_nodes(children)}} },
            "h5" => rsx! { h5 {{render_nodes(children)}} },
            "h6" => rsx! { h6 {{render_nodes(children)}} },
            "br" => rsx! { br {} },
            "a" => {
                let href = href.clone();
                match href {
                    Some(href) => rsx! {
                        a {
                            href: "{href}",
                            onclick: move |event| {
                                event.prevent_default();
                                open_link(href.clone());
                            },
                            {render_nodes(children)},
                        }
                    },
                    // A link with an unsafe scheme renders as plain text.
                    None => rsx! { span {{render_nodes(children)}} },
                }
            }
            // Unknown tags render their content, like element's sanitizer.
            _ => render_nodes(children),
        },
    }
}
