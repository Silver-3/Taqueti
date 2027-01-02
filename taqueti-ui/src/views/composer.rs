//! The message composer: draft text with markdown, reply and edit
//! banners, emoji autocomplete, a markdown preview, and the typing
//! notice. Drafts persist per room in localStorage.

use dioxus::html::{ClipboardEvent, Key, Modifiers};
use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use crate::html::render_message_html;
use crate::ipc::{self, MessageContent};
use crate::store::AppData;
use crate::views::timeline::quote_snippet;

/// How long the composer's text stays "typing" before the notice is
/// re-sent while the user keeps typing; the homeserver expires notices
/// after a few seconds either way.
const TYPING_RESEND_MS: f64 = 5_000.0;
/// localStorage key prefix for per-room drafts.
const DRAFT_KEY_PREFIX: &str = "taqueti-draft:";
/// How many autocomplete suggestions to show.
const MAX_SUGGESTIONS: usize = 8;

/// The emoji the `:name:` autocomplete offers — a curated set of the
/// shortcodes people type most; element-web ships the full Unicode
/// dataset here.
const EMOJI: [(&str, &str); 60] = [
    ("grinning", "😀"),
    ("smiley", "😃"),
    ("smile", "😄"),
    ("grin", "😁"),
    ("joy", "😂"),
    ("blush", "😊"),
    ("wink", "😉"),
    ("heart_eyes", "😍"),
    ("thinking", "🤔"),
    ("neutral", "😐"),
    ("unamused", "😒"),
    ("roll_eyes", "🙄"),
    ("smirk", "😏"),
    ("relieved", "😌"),
    ("sweat_smile", "😅"),
    ("weary", "😩"),
    ("cry", "😢"),
    ("sob", "😭"),
    ("scream", "😱"),
    ("flushed", "😳"),
    ("star_struck", "🤩"),
    ("fire", "🔥"),
    ("thumbsup", "👍"),
    ("thumbsdown", "👎"),
    ("ok_hand", "👌"),
    ("pray", "🙏"),
    ("wave", "👋"),
    ("clap", "👏"),
    ("eyes", "👀"),
    ("brain", "🧠"),
    ("muscle", "💪"),
    ("handshake", "🤝"),
    ("heart", "❤️"),
    ("broken_heart", "💔"),
    ("sparkling_heart", "💖"),
    ("star", "⭐"),
    ("sparkles", "✨"),
    ("zap", "⚡"),
    ("rainbow", "🌈"),
    ("sunny", "☀️"),
    ("moon", "🌙"),
    ("coffee", "☕"),
    ("beer", "🍺"),
    ("pizza", "🍕"),
    ("taco", "🌮"),
    ("cake", "🍰"),
    ("birthday", "🎂"),
    ("tada", "🎉"),
    ("gift", "🎁"),
    ("rocket", "🚀"),
    ("bug", "🐛"),
    ("robot", "🤖"),
    ("alien", "👽"),
    ("check_mark_button", "✅"),
    ("cross_mark", "❌"),
    ("warning", "⚠️"),
    ("question", "❓"),
    ("exclamation", "❗"),
    ("lock", "🔒"),
    ("dog", "🐶"),
];

/// The quick reactions the timeline's react button offers: the first
/// entries of the autocomplete set.
pub(crate) fn quick_reactions() -> &'static [(&'static str, &'static str)] {
    &EMOJI[..12]
}

/// Read one file that came from the webview — pasted or dropped — for
/// the shell: the file lives only in the browser, with no filesystem
/// path to hand over, so the bytes travel base64-encoded.
pub(crate) async fn webview_file(file: &web_sys::File) -> Result<ipc::UploadedFile, String> {
    use base64::Engine as _;

    let blob = file
        .dyn_ref::<web_sys::Blob>()
        .ok_or_else(|| format!("{} could not be read", file.name()))?;
    let buffer = wasm_bindgen_futures::JsFuture::from(blob.array_buffer())
        .await
        .map_err(|source| source.as_string().unwrap_or_else(|| format!("{source:?}")))?;
    Ok(ipc::UploadedFile {
        filename: file.name(),
        data: base64::engine::general_purpose::STANDARD
            .encode(js_sys::Uint8Array::new(&buffer).to_vec()),
    })
}

#[component]
pub fn ComposerView() -> Element {
    let mut data = use_context::<AppData>();

    // The `:word:` being typed at the cursor, and which suggestion it
    // highlights.
    let mut emoji_query = use_signal(|| None::<String>);
    let mut emoji_selected = use_signal(|| 0usize);
    // Markdown preview state.
    let mut preview_on = use_signal(|| false);
    let preview_html = use_signal(|| None::<String>);
    // The draft as it was before entering edit mode, to restore on
    // cancel.
    let mut pre_edit_draft = use_signal(|| None::<String>);
    // Sticker picker state: whether the popover is open, the bundled
    // list (fetched on first open), the search query, and the recents
    // the picker sorts first.
    let mut sticker_picker_open = use_signal(|| false);
    let stickers = use_signal(Vec::<ipc::StickerInfo>::new);
    let mut sticker_query = use_signal(String::new);
    let sticker_recents = use_signal(load_sticker_recents);
    // Poll creation state: whether the popover is open, the question,
    // and the option inputs — element's dialog allows 2 to 20.
    let mut poll_open = use_signal(|| false);
    let mut poll_question = use_signal(String::new);
    let mut poll_options = use_signal(|| vec![String::new(), String::new()]);
    // When the last typing notice went out, for the resend throttle.
    let typing_last_sent = use_signal(|| 0f64);
    // The room the draft belongs to, for the load/save on switches.
    let mut draft_room = use_signal(|| None::<String>);

    // A room switch swaps the draft in and drops any reply/edit target.
    use_effect(move || {
        let room = data.selected_room.read().clone();
        if draft_room.peek().as_ref() == room.as_ref() {
            return;
        }
        draft_room.set(room.clone());
        data.reply_target.set(None);
        data.edit_target.set(None);
        pre_edit_draft.set(None);
        let draft = load_draft(room.as_deref());
        data.draft.set(draft.clone());
        if let Some(element) = composer_element() {
            element.set_value(&draft);
        }
    });

    // Entering edit mode preloads the message's text.
    use_effect(move || {
        let Some(target) = data.edit_target.read().clone() else {
            return;
        };
        pre_edit_draft.set(Some(data.draft.peek().clone()));
        data.draft.set(target.body.clone());
        if let Some(element) = composer_element() {
            element.set_value(&target.body);
        }
    });

    let on_input = {
        let mut data = data;
        move |event: FormEvent| {
            let text = event.value();
            data.draft.set(text.clone());
            data.composer_error.set(None);
            save_draft(data.selected_room.peek().as_deref(), &text);
            detect_emoji(emoji_query, emoji_selected, &text);
            if *preview_on.peek() {
                refresh_preview(preview_html, &text);
            }
            notice_typing(typing_last_sent);
        }
    };

    let on_keydown = {
        let data = data;
        move |event: KeyboardEvent| {
            let query = emoji_query.peek().clone();
            let suggestions = query.as_deref().map(emoji_matches).unwrap_or_default();
            if !suggestions.is_empty() {
                let count = suggestions.len();
                match event.key() {
                    Key::ArrowDown => {
                        event.prevent_default();
                        let current = *emoji_selected.peek();
                        emoji_selected.set((current + 1) % count);
                    }
                    Key::ArrowUp => {
                        event.prevent_default();
                        let current = *emoji_selected.peek();
                        emoji_selected.set(if current == 0 { count - 1 } else { current - 1 });
                    }
                    Key::Enter | Key::Tab => {
                        event.prevent_default();
                        complete_selection(data, emoji_query, *emoji_selected.peek());
                    }
                    Key::Escape => {
                        event.prevent_default();
                        emoji_query.set(None);
                    }
                    _ => {}
                }
            } else if matches!(event.key(), Key::Enter)
                && !event.modifiers().contains(Modifiers::SHIFT)
            {
                event.prevent_default();
                send(data, pre_edit_draft, typing_last_sent);
            }
        }
    };

    let on_send_click = {
        let data = data;
        move |_| {
            send(data, pre_edit_draft, typing_last_sent);
        }
    };

    let on_attach = {
        let data = data;
        move |_| {
            let reply = data.reply_target.peek().clone();
            let mut data = data;
            // The row appears with the dialog; the shell's first
            // progress event fills in the filename.
            data.upload.set(Some(ipc::UploadUpdate {
                room_id: String::new(),
                filename: String::new(),
                received: 0,
                total: 0,
            }));
            wasm_bindgen_futures::spawn_local(async move {
                let outcome = ipc::upload_media(
                    reply.as_ref().map(|target| target.event_id.as_str()),
                    reply.as_ref().map(|target| target.sender.as_str()),
                )
                .await;
                data.upload.set(None);
                if let Err(message) = outcome {
                    tracing::warn!(%message, "upload could not be sent");
                    data.composer_error.set(Some(message));
                }
            });
        }
    };

    let on_paste = {
        let data = data;
        move |event: ClipboardEvent| {
            // Element's rule: clipboard files win over text unless RTF
            // is on the clipboard — Office on macOS puts a bitmap
            // beside the text it copies, and file managers put the
            // filename in as plain text.
            let Some(raw) = event.data.downcast::<web_sys::Event>() else {
                return;
            };
            let Some(clipboard) = raw.dyn_ref::<web_sys::ClipboardEvent>() else {
                return;
            };
            let Some(transfer) = clipboard.clipboard_data() else {
                return;
            };
            let Some(files) = transfer.files() else {
                return;
            };
            let has_rtf = transfer
                .types()
                .iter()
                .any(|kind| kind.as_string().as_deref() == Some("text/rtf"));
            if files.length() == 0 || has_rtf {
                return; // a text paste: the browser inserts it
            }
            event.prevent_default();
            // The row appears with the read; the shell's first
            // progress event fills in the filename.
            let mut data = data;
            data.upload.set(Some(ipc::UploadUpdate {
                room_id: String::new(),
                filename: String::new(),
                received: 0,
                total: 0,
            }));
            wasm_bindgen_futures::spawn_local(async move {
                let mut payloads = Vec::new();
                let mut outcome = Ok(());
                for index in 0..files.length() {
                    let Some(file) = files.item(index) else {
                        continue;
                    };
                    match webview_file(&file).await {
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
                    tracing::warn!(%message, "pasted file could not be sent");
                    data.composer_error.set(Some(message));
                }
            });
        }
    };

    // Toggling the picker fetches the bundled list on first open; the
    // search resets each time it opens.
    let toggle_sticker_picker = move |_| {
        let open = !*sticker_picker_open.peek();
        sticker_picker_open.set(open);
        sticker_query.set(String::new());
        if open && stickers.peek().is_empty() {
            let mut stickers = stickers;
            wasm_bindgen_futures::spawn_local(async move {
                match ipc::list_stickers().await {
                    Ok(list) => stickers.set(list),
                    Err(message) => {
                        tracing::warn!(%message, "sticker list could not be loaded");
                    }
                }
            });
        }
    };

    // Opening the poll popover resets it; element's dialog starts from
    // a blank question and two options.
    let toggle_poll_create = move |_| {
        let open = !*poll_open.peek();
        poll_open.set(open);
        if open {
            poll_question.set(String::new());
            poll_options.set(vec![String::new(), String::new()]);
        }
    };

    let toggle_preview = move |_| {
        let on = !*preview_on.peek();
        preview_on.set(on);
        if on {
            refresh_preview(preview_html, &data.draft.peek());
        }
    };

    let cancel_reply = move |_| data.reply_target.set(None);
    let cancel_edit = move |_| {
        if let Some(draft) = pre_edit_draft.peek().clone() {
            data.draft.set(draft.clone());
            if let Some(element) = composer_element() {
                element.set_value(&draft);
            }
        }
        data.edit_target.set(None);
        pre_edit_draft.set(None);
    };

    let draft = data.draft.read().clone();
    let reply = data.reply_target.read().clone();
    let edit = data.edit_target.read().clone();
    // Thread mode: while a thread is open the composer composes into
    // the thread — element's thread view composes — unless a reply or
    // edit target takes precedence. The thread signal reads
    // reactively, so the banner follows the panel.
    let in_thread = data.thread.read().is_some() && reply.is_none() && edit.is_none();
    let preview = preview_html.read().clone();
    let query = emoji_query.read().clone();
    let selected = *emoji_selected.read();
    let suggestions = query.as_deref().map(emoji_matches).unwrap_or_default();
    let error = data.composer_error.read().clone();
    let upload = data.upload.read().clone();
    // The upload row's label and fill: the filename arrives with the
    // first progress event; before that, no total exists to show.
    let upload_row = upload.as_ref().map(|upload| {
        let label = if upload.filename.is_empty() {
            "Uploading…".to_string()
        } else {
            format!("Uploading {}", upload.filename)
        };
        let percent = if upload.total > 0 {
            ((upload.received as f64 / upload.total as f64) * 100.0).min(100.0) as u32
        } else {
            0
        };
        (label, percent, upload.total > 0)
    });
    // The row's destructure below moves `upload_row`; the button's
    // disabled state reads the flag first.
    let uploading = upload_row.is_some();
    let can_send = !draft.trim().is_empty();
    // The picker's grid: recents first, then the rest of the set,
    // filtered by the search.
    let sticker_grid = sticker_grid(
        &stickers.read().clone(),
        &sticker_recents.read().clone(),
        &sticker_query.read().clone(),
    );
    let sticker_query_value = sticker_query.read().clone();
    // The poll popover's controlled inputs and its create gate: a
    // question plus at least two non-empty options.
    let poll_question_value = poll_question.read().clone();
    let poll_option_values = poll_options.read().clone();
    let poll_valid = !poll_question_value.trim().is_empty()
        && poll_option_values
            .iter()
            .filter(|option| !option.trim().is_empty())
            .count()
            >= 2;

    rsx! {
        div { class: "composer",
            if let Some(target) = reply {
                div { class: "composer-banner",
                    span { class: "composer-banner-text",
                        "Replying to {target.sender_name}: {quote_snippet(&target.body)}"
                    }
                    button {
                        class: "composer-banner-close",
                        title: "Cancel reply",
                        onclick: cancel_reply,
                        "✕"
                    }
                }
            }
            if let Some(target) = edit {
                div { class: "composer-banner editing",
                    span { class: "composer-banner-text",
                        "Editing your message: {quote_snippet(&target.body)}"
                    }
                    button {
                        class: "composer-banner-close",
                        title: "Cancel edit",
                        onclick: cancel_edit,
                        "✕"
                    }
                }
            }
            if in_thread {
                div { class: "composer-banner thread",
                    span { class: "composer-banner-text", "Replying in thread" }
                }
            }
            if *preview_on.read() {
                div { class: "composer-preview",
                    match preview {
                        Some(html) => rsx! { {render_message_html(&html)} },
                        None => rsx! { div { class: "bubble plain", "{draft}" } },
                    }
                }
            } else {
                textarea {
                    id: "composer-input",
                    class: "composer-input",
                    placeholder: "Send a message…",
                    rows: 1,
                    // Bound, so toggling the preview off (which
                    // unmounts the textarea) restores the draft
                    // instead of remounting an empty box.
                    value: "{draft}",
                    oninput: on_input,
                    onkeydown: on_keydown,
                    onpaste: on_paste,
                }
            }
            if !suggestions.is_empty() {
                div { class: "emoji-suggestions",
                    for (index, (name, character)) in suggestions.iter().enumerate() {
                        button {
                            class: if index == selected {
                                "emoji-option selected"
                            } else {
                                "emoji-option"
                            },
                            onclick: {
                                let data = data;
                                move |_| {
                                    complete_selection(data, emoji_query, index);
                                }
                            },
                            span { class: "emoji-character", "{character}" }
                            span { class: "emoji-name", ":{name}:" }
                        }
                    }
                }
            }
            if *sticker_picker_open.read() {
                div { class: "sticker-picker",
                    input {
                        class: "sticker-search",
                        r#type: "text",
                        placeholder: "Search stickers",
                        value: "{sticker_query_value}",
                        oninput: {
                            let mut sticker_query = sticker_query;
                            move |evt: FormEvent| sticker_query.set(evt.data.value())
                        },
                    }
                    div { class: "sticker-grid",
                        for sticker in sticker_grid {
                            button {
                                class: "sticker-tile",
                                title: "{sticker.name}",
                                onclick: {
                                    let mut data = data;
                                    let sticker_id = sticker.id.clone();
                                    move |_| {
                                        record_sticker_recent(sticker_recents, &sticker_id);
                                        sticker_picker_open.set(false);
                                        let sticker_id = sticker_id.clone();
                                        wasm_bindgen_futures::spawn_local(async move {
                                            if let Err(message) = ipc::send_sticker(&sticker_id).await {
                                                tracing::warn!(%message, "sticker could not be sent");
                                                data.composer_error.set(Some(message));
                                            }
                                        });
                                    }
                                },
                                span {
                                    class: "sticker-art",
                                    dangerous_inner_html: "{sticker.svg}",
                                }
                            }
                        }
                    }
                }
            }
            if *poll_open.read() {
                div { class: "poll-create",
                    input {
                        class: "poll-create-question",
                        r#type: "text",
                        placeholder: "Question",
                        value: "{poll_question_value}",
                        oninput: {
                            let mut poll_question = poll_question;
                            move |evt: FormEvent| poll_question.set(evt.data.value())
                        },
                    }
                    for (index, option) in poll_option_values.iter().enumerate() {
                        div { class: "poll-create-row",
                            input {
                                class: "poll-create-option",
                                r#type: "text",
                                placeholder: "Option {index + 1}",
                                value: "{option}",
                                oninput: {
                                    let mut poll_options = poll_options;
                                    move |evt: FormEvent| {
                                        let value = evt.data.value();
                                        let mut options = poll_options.write();
                                        if let Some(slot) = options.get_mut(index) {
                                            *slot = value;
                                        }
                                    }
                                },
                            }
                            if poll_option_values.len() > 2 {
                                button {
                                    class: "poll-create-remove",
                                    title: "Remove this option",
                                    onclick: {
                                        let mut poll_options = poll_options;
                                        move |_| {
                                            poll_options.write().remove(index);
                                        }
                                    },
                                    "✕"
                                }
                            }
                        }
                    }
                    div { class: "poll-create-actions",
                        if poll_option_values.len() < 20 {
                            button {
                                class: "poll-create-add",
                                title: "Add another option",
                                onclick: {
                                    let mut poll_options = poll_options;
                                    move |_| {
                                        poll_options.write().push(String::new());
                                    }
                                },
                                "+ Add option"
                            }
                        }
                        button {
                            class: "primary",
                            disabled: !poll_valid,
                            onclick: {
                                let mut poll_open = poll_open;
                                let poll_question = poll_question;
                                let poll_options = poll_options;
                                let data = data;
                                move |_| {
                                    let question = poll_question.read().trim().to_string();
                                    let answers: Vec<String> = poll_options
                                        .read()
                                        .iter()
                                        .map(|option| option.trim().to_string())
                                        .filter(|option| !option.is_empty())
                                        .collect();
                                    poll_open.set(false);
                                    let mut data = data;
                                    wasm_bindgen_futures::spawn_local(async move {
                                        if let Err(message) =
                                            ipc::create_poll(&question, &answers).await
                                        {
                                            tracing::warn!(%message, "poll could not be sent");
                                            data.composer_error.set(Some(message));
                                        }
                                    });
                                }
                            },
                            "Create poll"
                        }
                    }
                }
            }
            if let Some((label, percent, show_percent)) = upload_row {
                div { class: "composer-upload",
                    span { class: "composer-upload-label", "{label}" }
                    div { class: "composer-upload-track",
                        div {
                            class: "composer-upload-fill",
                            style: "width: {percent}%",
                        }
                    }
                    if show_percent {
                        span { class: "composer-upload-pct", "{percent}%" }
                    }
                }
            }
            div { class: "composer-actions",
                button {
                    class: if *poll_open.read() { "composer-button active" } else { "composer-button" },
                    title: "Create a poll",
                    onclick: toggle_poll_create,
                    "📊"
                }
                button {
                    class: if *sticker_picker_open.read() { "composer-button active" } else { "composer-button" },
                    title: "Stickers",
                    onclick: toggle_sticker_picker,
                    "🌟"
                }
                button {
                    class: "composer-button",
                    title: "Attach a file",
                    disabled: uploading,
                    onclick: on_attach,
                    "📎"
                }
                button {
                    class: if *preview_on.read() { "composer-button active" } else { "composer-button" },
                    title: if *preview_on.read() { "Edit" } else { "Preview markdown" },
                    onclick: toggle_preview,
                    if *preview_on.read() { "✏️" } else { "👁" }
                }
                if let Some(message) = error {
                    p { class: "composer-error", "{message}" }
                }
                button {
                    class: "composer-button send",
                    title: "Send (Enter)",
                    disabled: !can_send,
                    onclick: on_send_click,
                    "Send"
                }
            }
        }
    }
}
/// The composer's textarea, for reading the cursor and writing text.
fn composer_element() -> Option<web_sys::HtmlTextAreaElement> {
    let document = web_sys::window()?.document()?;
    document
        .get_element_by_id("composer-input")?
        .dyn_ref::<web_sys::HtmlTextAreaElement>()
        .cloned()
}

// -- Draft persistence --------------------------------------------------------

fn draft_key(room_id: &str) -> String {
    format!("{DRAFT_KEY_PREFIX}{room_id}")
}

fn local_storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok().flatten()
}

/// The room's saved draft, if any.
fn load_draft(room_id: Option<&str>) -> String {
    let Some(room_id) = room_id else {
        return String::new();
    };
    let Some(storage) = local_storage() else {
        return String::new();
    };
    storage
        .get_item(&draft_key(room_id))
        .ok()
        .flatten()
        .unwrap_or_default()
}

/// Persist (or, when empty, remove) the room's draft.
fn save_draft(room_id: Option<&str>, text: &str) {
    let Some(room_id) = room_id else {
        return;
    };
    let Some(storage) = local_storage() else {
        return;
    };
    let key = draft_key(room_id);
    let result = if text.is_empty() {
        storage.remove_item(&key)
    } else {
        storage.set_item(&key, text)
    };
    if let Err(source) = result {
        tracing::warn!(error = ?source, "draft could not be saved");
    }
}

// -- Sticker picker -----------------------------------------------------------

/// localStorage key for the picker's recents.
const STICKER_RECENTS_KEY: &str = "taqueti-sticker-recents";
/// How many recents the picker remembers.
const MAX_STICKER_RECENTS: usize = 24;

/// The picker's grid: recents first, then the rest of the set, filtered
/// by the search query.
fn sticker_grid(
    stickers: &[ipc::StickerInfo],
    recents: &[String],
    query: &str,
) -> Vec<ipc::StickerInfo> {
    let query = query.trim().to_lowercase();
    let mut ordered: Vec<ipc::StickerInfo> = Vec::new();
    for id in recents {
        if let Some(sticker) = stickers.iter().find(|sticker| &sticker.id == id) {
            ordered.push(sticker.clone());
        }
    }
    for sticker in stickers {
        if !recents.iter().any(|id| id == &sticker.id) {
            ordered.push(sticker.clone());
        }
    }
    if query.is_empty() {
        return ordered;
    }
    ordered
        .into_iter()
        .filter(|sticker| {
            sticker.name.to_lowercase().contains(&query)
                || sticker.id.to_lowercase().contains(&query)
        })
        .collect()
}

/// Record a sent sticker as the most recent, persisting the list.
fn record_sticker_recent(mut recents: Signal<Vec<String>>, id: &str) {
    recents.write().retain(|existing| existing != id);
    recents.write().insert(0, id.to_string());
    recents.write().truncate(MAX_STICKER_RECENTS);
    let recents = recents.read().clone();
    let Some(storage) = local_storage() else {
        return;
    };
    if let Ok(raw) = serde_json::to_string(&recents) {
        let _ = storage.set_item(STICKER_RECENTS_KEY, &raw);
    }
}

fn load_sticker_recents() -> Vec<String> {
    let Some(storage) = local_storage() else {
        return Vec::new();
    };
    let Some(raw) = storage.get_item(STICKER_RECENTS_KEY).ok().flatten() else {
        return Vec::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

// -- Emoji autocomplete -------------------------------------------------------

/// The `:word:` being typed at the cursor, if any: the colon must start
/// a token, and the word after it must be shortcode characters.
fn emoji_trigger(text: &str, cursor: usize) -> Option<String> {
    let before = before_cursor(text, cursor);
    let colon = before.rfind(':')?;
    if colon > 0
        && !before[..colon]
            .chars()
            .next_back()
            .is_some_and(char::is_whitespace)
    {
        return None;
    }
    let word = &before[colon + 1..];
    if word.is_empty()
        || !word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '+' || c == '-')
    {
        return None;
    }
    Some(word.to_string())
}

/// Track the `:word:` trigger in the current text and cursor position.
fn detect_emoji(mut query: Signal<Option<String>>, mut selected: Signal<usize>, text: &str) {
    let cursor = composer_element()
        .and_then(|element| element.selection_start().ok().flatten())
        .map(|start| start as usize)
        .unwrap_or_else(|| utf16_len(text));
    match emoji_trigger(text, cursor) {
        Some(word) => {
            query.set(Some(word));
            selected.set(0);
        }
        None => query.set(None),
    }
}

/// Suggestions for the trigger word, in dataset order.
fn emoji_matches(query: &str) -> Vec<(&'static str, &'static str)> {
    let lowered = query.to_ascii_lowercase();
    EMOJI
        .iter()
        .filter(|(name, _)| name.contains(&lowered))
        .take(MAX_SUGGESTIONS)
        .copied()
        .collect()
}

/// Replace the `:word:` at the cursor with the suggestion's emoji, and
/// report where the cursor lands after it — in UTF-16 code units, which
/// is what the DOM counts.
fn complete_selection(mut data: AppData, mut query: Signal<Option<String>>, index: usize) {
    let Some(current) = query.peek().clone() else {
        return;
    };
    let suggestions = emoji_matches(&current);
    let Some((_, character)) = suggestions.get(index) else {
        return;
    };
    let character = character.to_string();
    let element = composer_element();
    let text = element
        .as_ref()
        .map(|element| element.value())
        .unwrap_or_else(|| data.draft.peek().clone());
    let cursor = element
        .as_ref()
        .and_then(|element| element.selection_start().ok().flatten())
        .map(|start| start as usize)
        .unwrap_or_else(|| utf16_len(&text));
    let Some((updated, cursor)) = apply_completion(&text, cursor, &character) else {
        return;
    };
    data.draft.set(updated.clone());
    data.composer_error.set(None);
    save_draft(data.selected_room.peek().as_deref(), &updated);
    if let Some(element) = composer_element() {
        element.set_value(&updated);
        let _ = element.set_selection_start(Some(cursor as u32));
        let _ = element.focus();
    }
    query.set(None);
}

/// The text with the trigger's `:word:` replaced by `character`.
fn apply_completion(text: &str, cursor: usize, character: &str) -> Option<(String, usize)> {
    let before = before_cursor(text, cursor);
    let colon = before.rfind(':')?;
    let prefix = &text[..colon];
    let updated = format!("{prefix}{character} {}", &text[before.len()..]);
    let cursor = utf16_len(prefix) + utf16_len(character) + 1;
    Some((updated, cursor))
}

/// The text up to a DOM cursor offset: the DOM counts UTF-16 code
/// units, Rust strings count bytes.
fn before_cursor(text: &str, cursor_utf16: usize) -> &str {
    let mut seen = 0;
    for (offset, character) in text.char_indices() {
        if seen + character.len_utf16() > cursor_utf16 {
            return &text[..offset];
        }
        seen += character.len_utf16();
    }
    text
}

/// A string's length in UTF-16 code units.
fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

// -- Typing notice ------------------------------------------------------------

/// Sent on the first keystroke of a session and re-sent while the user
/// keeps typing; the homeserver expires it once they stop.
fn notice_typing(mut last_sent: Signal<f64>) {
    let now = js_sys::Date::now();
    if now - *last_sent.peek() < TYPING_RESEND_MS {
        return;
    }
    last_sent.set(now);
    wasm_bindgen_futures::spawn_local(async move {
        if let Err(message) = ipc::set_typing(true).await {
            tracing::warn!(%message, "typing notice could not be sent");
        }
    });
}

// -- Preview -------------------------------------------------------------------

/// Render the draft through the shell's markdown path — the same
/// rendering the send uses.
fn refresh_preview(mut preview: Signal<Option<String>>, text: &str) {
    let text = text.to_string();
    wasm_bindgen_futures::spawn_local(async move {
        match ipc::render_markdown(&text).await {
            Ok(MessageContent { formatted_body, .. }) => preview.set(formatted_body),
            Err(message) => tracing::warn!(%message, "markdown preview could not render"),
        }
    });
}

// -- Sending -------------------------------------------------------------------

/// Send the draft: an edit replaces the target message, anything else
/// posts (optionally as a reply). A failed send leaves its echo in the
/// timeline with a retry button, as in element — the composer clears;
/// an edit has no echo to fall back on, so its text comes back.
fn send(
    mut data: AppData,
    mut pre_edit: Signal<Option<String>>,
    mut typing_last_sent: Signal<f64>,
) {
    let text = data.draft.peek().clone();
    if text.trim().is_empty() {
        return;
    }
    let room = data.selected_room.peek().clone();
    let edit = data.edit_target.peek().clone();
    let reply = data.reply_target.peek().clone();
    // Thread mode: a reply or edit target takes precedence — those
    // compose against the room timeline — otherwise the message goes
    // into the open thread, as element's thread view composes.
    let thread_root = if edit.is_none() && reply.is_none() {
        data.thread
            .peek()
            .as_ref()
            .map(|thread| thread.root_event_id.clone())
    } else {
        None
    };

    data.draft.set(String::new());
    data.reply_target.set(None);
    data.edit_target.set(None);
    data.composer_error.set(None);
    pre_edit.set(None);
    typing_last_sent.set(0.0);
    if let Some(element) = composer_element() {
        element.set_value("");
    }
    save_draft(room.as_deref(), "");

    // The notice stops with the message.
    wasm_bindgen_futures::spawn_local(async move {
        if let Err(message) = ipc::set_typing(false).await {
            tracing::warn!(%message, "typing notice could not be cleared");
        }
    });

    let mut data = data;
    wasm_bindgen_futures::spawn_local(async move {
        let outcome = match &edit {
            Some(target) => ipc::edit_message(&target.event_id, &text).await,
            None => {
                ipc::send_message(
                    &text,
                    reply.as_ref().map(|target| target.event_id.as_str()),
                    reply.as_ref().map(|target| target.sender.as_str()),
                    thread_root.as_deref(),
                )
                .await
            }
        };
        if let Err(message) = outcome {
            tracing::warn!(%message, "message could not be sent");
            if edit.is_some() {
                // No echo carries an edit's text: put it back for retry.
                data.draft.set(text.clone());
                if let Some(element) = composer_element() {
                    element.set_value(&text);
                }
                save_draft(room.as_deref(), &text);
                data.composer_error.set(Some(message));
            }
        }
    });
}
