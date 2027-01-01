//! The room settings dialog: element's room settings sheet, profile
//! half plus the security half. Name and topic save together via the
//! button; avatar and security changes apply immediately, as element's
//! do. The shell maps permission failures to a readable error, so the
//! dialog needs no power-level gating of its own.

use dioxus::prelude::*;

use crate::ipc::{self, RoomSettings};
use crate::store::AppData;
use crate::views::sidebar::initials;

/// Element folds the legacy "joined" visibility into the "invited"
/// option for display, so a joined room shows invited selected.
fn display_history(history: &str) -> &str {
    if history == "joined" {
        "invited"
    } else {
        history
    }
}

/// Whether a profile field differs from what the room carries. An empty
/// field matches a room with no name or topic, so clearing it counts as
/// a change only when the room carried something.
fn profile_field_changed(loaded: Option<&str>, current: &str) -> bool {
    loaded.unwrap_or("") != current
}

#[component]
pub fn RoomSettingsDialog(room_id: String, on_close: Callback) -> Element {
    // Several callbacks share the room id; an Rc lets each take a cheap
    // handle without moving the single String out of component scope.
    let room_id = std::rc::Rc::new(room_id);
    let data = use_context::<AppData>();
    let mut settings = use_signal(|| None::<RoomSettings>);
    // Editable copies of the profile fields.
    let mut name = use_signal(String::new);
    let mut topic = use_signal(String::new);
    // Security selections; each change applies immediately.
    let mut history = use_signal(String::new);
    let mut guests = use_signal(|| false);
    let mut error = use_signal(|| None::<String>);
    // The dialog opens mid-fetch, so it starts busy and clears once the
    // first read lands.
    let mut busy = use_signal(|| true);

    // One fetch per opening; the dialog remounts when it opens again.
    let rid = room_id.clone();
    use_effect(move || {
        let room = (*rid).clone();
        wasm_bindgen_futures::spawn_local(async move {
            match ipc::room_settings(&room).await {
                Ok(loaded) => {
                    name.set(loaded.name.clone().unwrap_or_default());
                    topic.set(loaded.topic.clone().unwrap_or_default());
                    history.set(loaded.history_visibility.clone());
                    guests.set(loaded.guest_access);
                    settings.set(Some(loaded));
                }
                Err(message) => error.set(Some(message)),
            }
            busy.set(false);
        });
    });

    // The join rule and encryption state decide which history options
    // element offers; both live on the room list row.
    let row = data
        .rooms
        .read()
        .iter()
        .find(|room| room.room_id == *room_id)
        .cloned();
    let is_public = row.as_ref().is_some_and(|room| room.is_public);
    let is_encrypted = row.as_ref().is_some_and(|room| room.is_encrypted);

    let settings_now = settings.read().clone();
    let name_now = name.read().to_string();
    let topic_now = topic.read().to_string();
    let history_now = history.read().to_string();
    let guests_now = *guests.read();
    let error_now = error.read().clone();
    let busy_now = *busy.read();

    // Element shows invited unless the room is public and unencrypted
    // and history is neither invited-like nor joined; world_readable
    // only for public unencrypted rooms or when already selected.
    let show_invited =
        !is_public || is_encrypted || history_now == "invited" || history_now == "joined";
    let show_world = (is_public && !is_encrypted) || history_now == "world_readable";
    let display_history = display_history(&history_now).to_string();

    // Save sends only the profile fields that actually changed.
    let name_trimmed = name_now.trim();
    let topic_trimmed = topic_now.trim();
    let can_save = !busy_now
        && !name_trimmed.is_empty()
        && settings_now.as_ref().is_some_and(|loaded| {
            profile_field_changed(loaded.name.as_deref(), name_trimmed)
                || profile_field_changed(loaded.topic.as_deref(), topic_trimmed)
        });

    let rid = room_id.clone();
    let on_save = Callback::new(move |_| {
        if *busy.read() {
            return;
        }
        let name_value = name.read().trim().to_string();
        let topic_value = topic.read().trim().to_string();
        let original = settings.read().clone();
        let room = (*rid).clone();
        busy.set(true);
        error.set(None);
        wasm_bindgen_futures::spawn_local(async move {
            // Element saves only the profile fields that changed.
            let (orig_name, orig_topic) = match &original {
                Some(loaded) => (loaded.name.as_deref(), loaded.topic.as_deref()),
                None => (None, None),
            };
            if profile_field_changed(orig_name, &name_value)
                && let Err(message) = ipc::set_room_name(&room, &name_value).await
            {
                error.set(Some(message));
                busy.set(false);
                return;
            }
            if profile_field_changed(orig_topic, &topic_value)
                && let Err(message) = ipc::set_room_topic(&room, &topic_value).await
            {
                error.set(Some(message));
                busy.set(false);
                return;
            }
            // Refresh the baseline so the next save compares against the
            // server's copy; stay busy until it lands.
            match ipc::room_settings(&room).await {
                Ok(loaded) => {
                    name.set(loaded.name.clone().unwrap_or_default());
                    topic.set(loaded.topic.clone().unwrap_or_default());
                    history.set(loaded.history_visibility.clone());
                    guests.set(loaded.guest_access);
                    settings.set(Some(loaded));
                }
                Err(message) => error.set(Some(message)),
            }
            busy.set(false);
        });
    });

    let rid = room_id.clone();
    let on_history = Callback::new(move |value: String| {
        if *busy.read() {
            return;
        }
        let room = (*rid).clone();
        busy.set(true);
        error.set(None);
        wasm_bindgen_futures::spawn_local(async move {
            match ipc::set_history_visibility(&room, &value).await {
                Ok(()) => {
                    history.set(value);
                    busy.set(false);
                }
                Err(message) => {
                    error.set(Some(message));
                    busy.set(false);
                }
            }
        });
    });

    let rid = room_id.clone();
    let on_guests = Callback::new(move |allowed: bool| {
        if *busy.read() {
            return;
        }
        let room = (*rid).clone();
        busy.set(true);
        error.set(None);
        wasm_bindgen_futures::spawn_local(async move {
            match ipc::set_guest_access(&room, allowed).await {
                Ok(()) => {
                    guests.set(allowed);
                    busy.set(false);
                }
                Err(message) => {
                    error.set(Some(message));
                    busy.set(false);
                }
            }
        });
    });

    let rid = room_id.clone();
    let on_change_avatar = Callback::new(move |_| {
        if *busy.read() {
            return;
        }
        let room = (*rid).clone();
        busy.set(true);
        error.set(None);
        wasm_bindgen_futures::spawn_local(async move {
            // The picker lives in the shell; a cancelled pick is not an
            // error, and a successful upload refreshes the view.
            match ipc::upload_room_avatar(&room).await {
                Ok(()) => {
                    if let Ok(loaded) = ipc::room_settings(&room).await {
                        settings.set(Some(loaded));
                    }
                    busy.set(false);
                }
                Err(message) => {
                    error.set(Some(message));
                    busy.set(false);
                }
            }
        });
    });

    let rid = room_id.clone();
    let on_remove_avatar = Callback::new(move |_| {
        if *busy.read() {
            return;
        }
        let room = (*rid).clone();
        busy.set(true);
        error.set(None);
        wasm_bindgen_futures::spawn_local(async move {
            match ipc::remove_room_avatar(&room).await {
                Ok(()) => {
                    if let Ok(loaded) = ipc::room_settings(&room).await {
                        settings.set(Some(loaded));
                    }
                    busy.set(false);
                }
                Err(message) => {
                    error.set(Some(message));
                    busy.set(false);
                }
            }
        });
    });

    rsx! {
        div {
            class: "overlay",
            onclick: move |_| on_close.call(()),
            div {
                class: "dialog",
                onclick: move |evt| evt.stop_propagation(),
                h2 { "Room settings" }
                match &settings_now {
                    None => rsx! {
                        p { class: "muted", if busy_now { "Loading…" } else { "Settings unavailable" } }
                    },
                    Some(loaded) => rsx! {
                        div { class: "avatar-row",
                            div { class: "avatar", "{initials(&name_now)}" }
                            button {
                                disabled: busy_now,
                                onclick: on_change_avatar,
                                "Change…"
                            }
                            if loaded.avatar_url.is_some() {
                                button {
                                    class: "link",
                                    disabled: busy_now,
                                    onclick: on_remove_avatar,
                                    "Remove"
                                }
                            }
                        }
                        label { class: "field",
                            span { "Room Name" }
                            input {
                                class: "text",
                                r#type: "text",
                                placeholder: "Room Name",
                                value: "{name_now}",
                                oninput: move |evt| name.set(evt.data.value()),
                            }
                        }
                        label { class: "field",
                            span { "Room Topic" }
                            input {
                                class: "text",
                                r#type: "text",
                                placeholder: "Room Topic",
                                value: "{topic_now}",
                                oninput: move |evt| topic.set(evt.data.value()),
                            }
                        }
                        div { class: "field",
                            span { "Who can read history?" }
                            if show_invited {
                                label { class: "field-check",
                                    input {
                                        r#type: "radio",
                                        name: "history-visibility",
                                        checked: display_history == "invited",
                                        disabled: busy_now,
                                        onchange: move |_| on_history.call("invited".to_string()),
                                    }
                                    span { "Members since invited" }
                                }
                            }
                            label { class: "field-check",
                                input {
                                    r#type: "radio",
                                    name: "history-visibility",
                                    checked: display_history == "shared",
                                    disabled: busy_now,
                                    onchange: move |_| on_history.call("shared".to_string()),
                                }
                                span { "Members (full history)" }
                            }
                            if show_world {
                                label { class: "field-check",
                                    input {
                                        r#type: "radio",
                                        name: "history-visibility",
                                        checked: display_history == "world_readable",
                                        disabled: busy_now,
                                        onchange: move |_| on_history.call("world_readable".to_string()),
                                    }
                                    span { "Anyone (history is public)" }
                                }
                            }
                            p { class: "muted", "Changes won't affect past messages, only new ones." }
                        }
                        label { class: "field-check",
                            input {
                                r#type: "checkbox",
                                checked: guests_now,
                                disabled: busy_now,
                                onchange: move |evt| on_guests.call(evt.data.checked()),
                            }
                            span { "Enable guest access" }
                        }
                        p { class: "muted", "People with supported clients will be able to join the room without having a registered account." }
                    },
                }
                if let Some(message) = &error_now {
                    p { class: "error", "{message}" }
                }
                div { class: "dialog-actions",
                    button {
                        disabled: !can_save,
                        onclick: on_save,
                        "Save Changes"
                    }
                    button {
                        class: "link",
                        onclick: move |_| on_close.call(()),
                        "Close"
                    }
                }
            }
        }
    }
}
