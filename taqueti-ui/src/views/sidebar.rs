//! The left panel — element-web's `LeftPanel` at phase 4's scope: the
//! account switcher, a filter bar, the space tree (spaces as folders) and
//! the room list. Room selection only highlights here; the timeline is
//! phase 5.

use std::time::UNIX_EPOCH;

use dioxus::prelude::*;

use crate::ipc::{self, KeyBackupStatus, RoomListItem, SessionDevice, SessionInfo, SpaceNode};
use crate::store::AppData;

#[component]
pub fn Sidebar(
    session: SessionInfo,
    on_signed_out: Callback,
    on_open_sessions: Callback,
) -> Element {
    let data = use_context::<AppData>();
    let mut menu_open = use_signal(|| false);
    let mut confirm_logout = use_signal(|| false);
    let mut busy = use_signal(|| false);
    let mut error = use_signal(|| None::<String>);
    let mut creating_room = use_signal(|| false);
    let mut finding_room = use_signal(|| false);
    let mut creating_space = use_signal(|| false);
    // The space whose rooms are being managed: its ID and display name.
    let mut managing_space = use_signal(|| None::<(String, String)>);
    // The room whose ⋯ menu is open, and the room the leave dialog
    // targets: ID, display name, member count.
    let mut room_menu = use_signal(|| None::<String>);
    let mut leaving_room = use_signal(|| None::<(String, String, u64)>);
    let expanded_spaces = use_signal(Vec::<String>::new);

    // AppData is a bag of Copy signals, so the closures below get their
    // own copies; the `mut` bindings inside them serve the store's
    // `&mut self` helpers.
    let mount_data = data;
    let select_data = data;
    let logout_data = data;
    let space_data = data;
    let manage_data = data;
    let read_data = data;
    let left_data = data;
    let mut filter = data.filter;
    let mut selected_room = data.selected_room;

    // Load rooms, spaces and the sync state on mount; the shell's events
    // (wired in `App`) keep them current afterwards.
    use_effect(move || {
        let mut data = mount_data;
        wasm_bindgen_futures::spawn_local(async move {
            data.reload().await;
            data.load_sync_status().await;
        });
    });

    let rooms = data.rooms.read().clone();
    let space_tree = data.space_tree.read().clone();
    let selected_space_signal = data.selected_space;
    let selected_space = selected_space_signal.read().clone();
    let space_rooms = data.space_rooms.read().clone();
    let selected_room_now = selected_room.read().clone();
    let filter_value = filter.read().to_string();
    let filter_lower = filter_value.to_lowercase();
    let menu_open_now = *menu_open.read();
    let confirm_logout_now = *confirm_logout.read();
    let busy_now = *busy.read();
    let error_now = error.read().clone();
    let creating_space_now = *creating_space.read();
    let managing_now = managing_space.read().clone();
    let room_menu_now = room_menu.read().clone();
    let leaving_now = leaving_room.read().clone();

    // The visible slice of the room list: the selected space's rooms,
    // then the name filter.
    let visible: Vec<RoomListItem> = rooms
        .iter()
        .filter(|room| space_rooms.is_empty() || space_rooms.contains(&room.room_id))
        .filter(|room| filter_lower.is_empty() || room.name.to_lowercase().contains(&filter_lower))
        .cloned()
        .collect();

    let on_select_space = Callback::new(move |space_id: Option<String>| {
        let mut data = select_data;
        wasm_bindgen_futures::spawn_local(async move {
            data.select_space(space_id).await;
        });
    });
    let on_select_room = Callback::new(move |room_id: String| {
        selected_room.set(Some(room_id));
    });
    let on_manage_space = Callback::new(move |space: (String, String)| {
        managing_space.set(Some(space));
    });

    // The room menus: the ⋯ button toggles one row's popover (and closes
    // the account menu, so only one floats at a time). A successful action
    // closes the menu; an error keeps it open so the message shows beside
    // the retry.
    let on_room_menu = Callback::new(move |room_id: String| {
        menu_open.set(false);
        error.set(None);
        let open = room_menu.read().clone();
        if open.as_deref() == Some(room_id.as_str()) {
            room_menu.set(None);
        } else {
            room_menu.set(Some(room_id));
        }
    });

    let on_read_action = Callback::new(move |(room_id, mark_read): (String, bool)| {
        if *busy.read() {
            return;
        }
        busy.set(true);
        error.set(None);
        wasm_bindgen_futures::spawn_local(async move {
            let result = if mark_read {
                ipc::clear_room_unread(&room_id).await
            } else {
                ipc::set_marked_unread(&room_id, true).await
            };
            busy.set(false);
            match result {
                Ok(()) => {
                    room_menu.set(None);
                    let mut data = read_data;
                    data.reload().await;
                }
                Err(message) => error.set(Some(message)),
            }
        });
    });

    let on_leave = Callback::new(
        move |(room_id, name, member_count): (String, String, u64)| {
            room_menu.set(None);
            leaving_room.set(Some((room_id, name, member_count)));
        },
    );

    let on_left = Callback::new(move |room_id: String| {
        leaving_room.set(None);
        let mut data = left_data;
        wasm_bindgen_futures::spawn_local(async move {
            // Leaving the room on screen lands on the empty view; the
            // list drops the room on the rebuild.
            let selected = data.selected_room.read().clone();
            if selected.as_deref() == Some(room_id.as_str()) {
                data.selected_room.set(None);
            }
            data.reload().await;
        });
    });

    // Rows with their selection flag precomputed: rsx bodies don't allow
    // `let` bindings, and the row's click closure needs an owned room ID.
    let visible_rows: Vec<(String, RoomListItem, bool)> = visible
        .iter()
        .map(|room| {
            (
                room.room_id.clone(),
                room.clone(),
                selected_room_now.as_deref() == Some(room.room_id.as_str()),
            )
        })
        .collect();

    let empty_text = if !filter_lower.is_empty() {
        format!("No rooms match \"{filter_value}\"")
    } else if selected_space.is_some() {
        "No rooms in this space".to_string()
    } else {
        "No rooms yet".to_string()
    };

    rsx! {
        aside { class: "sidebar",
            div { class: "account",
                button {
                    class: "account-main",
                    onclick: move |_| {
                        menu_open.toggle();
                        confirm_logout.set(false);
                        room_menu.set(None);
                    },
                    div { class: "avatar", "{initials(&session.user_id)}" }
                    div { class: "account-text",
                        span { class: "account-user", "{session.user_id}" }
                        span { class: "account-server", "{session.homeserver_url}" }
                    }
                    span { class: "caret", "▾" }
                }
                if menu_open_now {
                    div { class: "menu",
                        button {
                            class: "menu-item",
                            onclick: move |_| {
                                menu_open.set(false);
                                on_open_sessions.call(());
                            },
                            "Sessions & devices"
                        }
                        if confirm_logout_now {
                            p { class: "menu-note",
                                "Sign out of Taqueti? This device's local data will be wiped."
                            }
                            button {
                                class: "menu-item danger",
                                disabled: busy_now,
                                onclick: move |_| {
                                    if *busy.read() {
                                        return;
                                    }
                                    busy.set(true);
                                    error.set(None);
                                    let mut data = logout_data;
                                    wasm_bindgen_futures::spawn_local(async move {
                                        match ipc::logout().await {
                                            // The shell wiped everything; the app
                                            // goes back to the login screen.
                                            Ok(()) => {
                                                data.reset();
                                                on_signed_out.call(());
                                            }
                                            Err(message) => {
                                                error.set(Some(message));
                                                busy.set(false);
                                            }
                                        }
                                    });
                                },
                                if busy_now { "Signing out…" } else { "Sign out" }
                            }
                            button {
                                class: "menu-item",
                                onclick: move |_| confirm_logout.set(false),
                                "Cancel"
                            }
                        } else {
                            button {
                                class: "menu-item danger",
                                onclick: move |_| confirm_logout.set(true),
                                "Sign out of Taqueti"
                            }
                        }
                        if let Some(message) = &error_now {
                            p { class: "error menu-note", "{message}" }
                        }
                    }
                }
            }

            div { class: "filter-bar",
                input {
                    class: "text",
                    r#type: "text",
                    placeholder: "Search rooms",
                    value: "{filter_value}",
                    oninput: move |evt| filter.set(evt.data.value()),
                }
                // Element's "+" opens its create-room dialog; the search
                // button opens element's spotlight-style room finder.
                button {
                    class: "add-room",
                    title: "Create a room",
                    onclick: move |_| creating_room.set(true),
                    "+",
                }
                button {
                    class: "add-room",
                    title: "Find a room",
                    onclick: move |_| finding_room.set(true),
                    "🔍",
                }
            }

            nav { class: "spaces",
                div { class: "spaces-header",
                    span { class: "spaces-title muted", "Spaces" }
                    // Element's space panel carries its own create button;
                    // the room filter bar's "+" stays for rooms.
                    button {
                        class: "add-space",
                        title: "Create a space",
                        onclick: move |_| creating_space.set(true),
                        "+",
                    }
                }
                button {
                    class: if selected_space.is_none() { "space-row selected" } else { "space-row" },
                    onclick: move |_| on_select_space.call(None),
                    "Home"
                }
                for node in space_tree {
                    SpaceBranch {
                        key: "{node.space_id}",
                        node,
                        depth: 0,
                        expanded: expanded_spaces,
                        selected_space: selected_space_signal,
                        on_select: on_select_space,
                        on_manage: on_manage_space,
                    }
                }
            }

            div { class: "room-list",
                if visible.is_empty() {
                    p { class: "muted empty", "{empty_text}" }
                }
                for (room_id, room, is_selected) in visible_rows {
                    RoomRow {
                        key: "{room_id}",
                        room,
                        is_selected,
                        menu_open: room_menu_now.as_deref() == Some(room_id.as_str()),
                        menu_error: if room_menu_now.as_deref() == Some(room_id.as_str()) {
                            error_now.clone()
                        } else {
                            None
                        },
                        on_select: on_select_room,
                        on_menu: on_room_menu,
                        on_read_action: on_read_action,
                        on_leave: on_leave,
                    }
                }
            }
        }
        if *creating_room.read() {
            CreateRoomDialog {
                on_close: Callback::new(move |_| creating_room.set(false)),
                on_created: Callback::new(move |room_id: String| {
                    creating_room.set(false);
                    // The room list gains the new room on the next
                    // sync; selecting it now loads its timeline.
                    selected_room.set(Some(room_id));
                }),
            }
        }
        if *finding_room.read() {
            FindRoomDialog {
                on_close: Callback::new(move |_| finding_room.set(false)),
                on_joined: Callback::new(move |room_id: String| {
                    finding_room.set(false);
                    // The room list gains the room on the next sync;
                    // selecting it now loads its timeline.
                    selected_room.set(Some(room_id));
                }),
            }
        }
        if creating_space_now {
            CreateSpaceDialog {
                on_close: Callback::new(move |_| creating_space.set(false)),
                on_created: Callback::new(move |space_id: String| {
                    creating_space.set(false);
                    let mut data = space_data;
                    wasm_bindgen_futures::spawn_local(async move {
                        // The shell's store already holds the joined
                        // space, so the tree shows it right away;
                        // selecting it mirrors element's and-view.
                        data.reload_spaces().await;
                        data.select_space(Some(space_id)).await;
                    });
                }),
            }
        }
        if let Some((space_id, space_name)) = managing_now {
            ManageSpaceDialog {
                space_id,
                space_name,
                on_close: Callback::new(move |_| managing_space.set(None)),
                on_changed: Callback::new(move |_| {
                    let mut data = manage_data;
                    wasm_bindgen_futures::spawn_local(async move {
                        // Children feed the room-list filter, so the
                        // tree and filter reload together.
                        data.reload_spaces().await;
                    });
                }),
            }
        }
        if let Some((room_id, room_name, member_count)) = leaving_now {
            LeaveRoomDialog {
                key: "{room_id}",
                room_id,
                room_name,
                member_count,
                on_close: Callback::new(move |_| leaving_room.set(None)),
                on_left: on_left,
            }
        }
    }
}

/// Element's leave confirmation — "Leave 'X'?" — with its only-person
/// warning when the leaver is the room's last member. The server has the
/// final say: a Forbidden leave counts as already left.
#[component]
fn LeaveRoomDialog(
    room_id: String,
    room_name: String,
    member_count: u64,
    on_close: Callback,
    on_left: Callback<String>,
) -> Element {
    let mut busy = use_signal(|| false);
    let mut error = use_signal(|| None::<String>);

    let busy_now = *busy.read();
    let alone = member_count <= 1;

    let on_confirm = Callback::new(move |_| {
        if *busy.read() {
            return;
        }
        busy.set(true);
        error.set(None);
        // The outer closure is FnMut, so the async block gets its own
        // copy of the room ID rather than moving the prop out.
        let room = room_id.clone();
        wasm_bindgen_futures::spawn_local(async move {
            match ipc::leave_room(&room).await {
                Ok(()) => on_left.call(room),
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
                h2 { "Leave '{room_name}'?" }
                if alone {
                    p { class: "menu-note",
                        "You are the only person here. If you leave, no one will be able to join in the future, including you."
                    }
                }
                if let Some(message) = &*error.read() {
                    p { class: "error", "{message}" }
                }
                div { class: "dialog-actions",
                    button {
                        class: if alone { "danger" } else { "" },
                        disabled: busy_now,
                        onclick: on_confirm,
                        if busy_now { "Leaving…" } else { "Leave room" }
                    }
                    button {
                        class: "link",
                        onclick: move |_| on_close.call(()),
                        "Cancel"
                    }
                }
            }
        }
    }
}

/// Element's room finder: one input drives both halves — a pasted
/// address (`#alias:domain` or `!roomid:domain`) joins directly, anything
/// else searches the public directory with paginated results. Joining
/// selects the room; the list catches up on the next sync.
#[component]
pub fn FindRoomDialog(on_close: Callback, on_joined: Callback<String>) -> Element {
    let mut term = use_signal(String::new);
    let mut page = use_signal(|| None::<ipc::DirectoryPage>);
    let mut loading = use_signal(|| false);
    let mut joining = use_signal(|| false);
    let mut error = use_signal(|| None::<String>);
    // Only the latest search's results land.
    let mut search_seq = use_signal(|| 0u64);

    let term_now = term.read().to_string();
    let trimmed_now = term_now.trim().to_string();
    let page_now = page.read().clone();
    let loading_now = *loading.peek();
    let joining_now = *joining.peek();
    // An address rides straight to the join; anything else searches.
    let is_address = trimmed_now.starts_with('#') || trimmed_now.starts_with('!');

    // Every term change searches the directory. The sequence is bumped
    // on every run so an in-flight search's results can no longer land
    // once the term moves on; it's peeked, never read: reading it here
    // would re-trigger the effect and loop.
    use_effect(move || {
        let seq = *search_seq.peek() + 1;
        search_seq.set(seq);
        let trimmed = term.read().trim().to_string();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('!') {
            page.set(None);
            loading.set(false);
            return;
        }
        loading.set(true);
        wasm_bindgen_futures::spawn_local(async move {
            let result = ipc::search_public_rooms(&trimmed, 20, None).await.ok();
            if *search_seq.peek() == seq {
                page.set(result);
                loading.set(false);
            }
        });
    });

    let on_load_more = Callback::new(move |_| {
        if *loading.peek() {
            return;
        }
        let Some(current) = page.read().clone() else {
            return;
        };
        let Some(since) = current.next_batch.clone() else {
            return;
        };
        let term = term.read().trim().to_string();
        let seq = *search_seq.peek() + 1;
        search_seq.set(seq);
        loading.set(true);
        wasm_bindgen_futures::spawn_local(async move {
            let result = ipc::search_public_rooms(&term, 20, Some(&since)).await.ok();
            if *search_seq.peek() != seq {
                return;
            }
            loading.set(false);
            if let Some(more) = result {
                let mut merged = page.read().clone().unwrap_or(current);
                merged.rooms.extend(more.rooms);
                merged.next_batch = more.next_batch;
                page.set(Some(merged));
            }
        });
    });

    let join_address = Callback::new(move |address: String| {
        if *joining.peek() {
            return;
        }
        joining.set(true);
        error.set(None);
        wasm_bindgen_futures::spawn_local(async move {
            match ipc::join_room(&address).await {
                Ok(room_id) => on_joined.call(room_id),
                Err(message) => {
                    error.set(Some(message));
                    joining.set(false);
                }
            }
        });
    });

    // Rows with their labels precomputed: the row's join closure needs an
    // owned room ID, and rsx bodies don't allow `let` bindings.
    let rows: Vec<(String, String, Option<String>, String)> = page_now
        .as_ref()
        .map(|page| {
            page.rooms
                .iter()
                .map(|room| {
                    (
                        room.room_id.clone(),
                        directory_room_label(room),
                        room.topic.clone(),
                        member_label(room.member_count),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let has_more = page_now
        .as_ref()
        .is_some_and(|page| page.next_batch.is_some());

    rsx! {
        div {
            class: "overlay",
            onclick: move |_| on_close.call(()),
            div {
                class: "dialog",
                onclick: move |evt| evt.stop_propagation(),
                h2 { "Find a room" }
                input {
                    class: "text",
                    r#type: "text",
                    placeholder: "Search public rooms, or paste a room address",
                    value: "{term_now}",
                    oninput: move |evt| term.set(evt.data.value()),
                }
                if let Some(message) = &*error.read() {
                    p { class: "error", "{message}" }
                }
                if is_address {
                    div { class: "directory-row",
                        div { class: "directory-main",
                            span { class: "directory-name", "{trimmed_now}" }
                            span { class: "directory-meta muted", "Room address" }
                        }
                        button {
                            disabled: joining_now,
                            onclick: {
                                let address = trimmed_now.clone();
                                move |_| join_address.call(address.clone())
                            },
                            if joining_now { "Joining…" } else { "Join" }
                        }
                    }
                } else if loading_now {
                    p { class: "muted", "Searching…" }
                } else if rows.is_empty() {
                    if !trimmed_now.is_empty() {
                        p { class: "muted", "No results found" }
                    }
                } else {
                    for (room_id, label, topic, members) in rows {
                        div { class: "directory-row",
                            div { class: "directory-main",
                                span { class: "directory-name", "{label}" }
                                if let Some(topic) = &topic {
                                    span { class: "directory-topic muted", "{topic}" }
                                }
                                span { class: "directory-meta muted", "{members}" }
                            }
                            button {
                                disabled: joining_now,
                                onclick: {
                                    move |_| join_address.call(room_id.clone())
                                },
                                if joining_now { "Joining…" } else { "Join" }
                            }
                        }
                    }
                    if has_more {
                        div { class: "dialog-actions",
                            button {
                                disabled: loading_now,
                                onclick: on_load_more,
                                "Load more"
                            }
                        }
                    }
                }
            }
        }
    }
}

/// A directory row's name: the room's name, else its alias, else its ID.
fn directory_room_label(room: &ipc::DirectoryRoom) -> String {
    room.name
        .clone()
        .or_else(|| room.canonical_alias.clone())
        .unwrap_or_else(|| room.room_id.clone())
}

fn member_label(count: u64) -> String {
    if count == 1 {
        "1 member".to_string()
    } else {
        format!("{count} members")
    }
}

/// Element's create-room dialog: name (required), topic, the public
/// toggle with its alias field, and the encryption checkbox that defaults
/// on with its "can't disable this later" warning. Creating selects the
/// new room; the title flips with the public toggle, as element's does.
#[component]
pub fn CreateRoomDialog(on_close: Callback, on_created: Callback<String>) -> Element {
    let mut name = use_signal(String::new);
    let mut topic = use_signal(String::new);
    let mut is_public = use_signal(|| false);
    let mut room_alias = use_signal(String::new);
    let mut encrypted = use_signal(|| true);
    let mut busy = use_signal(|| false);
    let mut error = use_signal(|| None::<String>);

    let name_now = name.read().to_string();
    let topic_now = topic.read().to_string();
    let alias_now = room_alias.read().to_string();
    let public_now = *is_public.read();
    let encrypted_now = *encrypted.read();
    let busy_now = *busy.read();
    let can_create = !name_now.trim().is_empty() && !busy_now;

    let on_create = Callback::new(move |_| {
        if *busy.read() {
            return;
        }
        let name = name.read().trim().to_string();
        if name.is_empty() {
            return;
        }
        let topic = topic.read().trim().to_string();
        let alias = room_alias.read().trim().to_string();
        let is_public = *is_public.read();
        let encrypted = *encrypted.read();
        busy.set(true);
        error.set(None);
        wasm_bindgen_futures::spawn_local(async move {
            match ipc::create_room(
                &name,
                if topic.is_empty() {
                    None
                } else {
                    Some(topic.as_str())
                },
                is_public,
                if alias.is_empty() {
                    None
                } else {
                    Some(alias.as_str())
                },
                encrypted,
            )
            .await
            {
                Ok(room_id) => on_created.call(room_id),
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
                h2 {
                    if public_now { "Create a public room" } else { "Create a private room" }
                }
                label { class: "field",
                    span { "Room name" }
                    input {
                        class: "text",
                        r#type: "text",
                        placeholder: "Room name",
                        value: "{name_now}",
                        oninput: move |evt| name.set(evt.data.value()),
                    }
                }
                label { class: "field",
                    span { "Topic (optional)" }
                    input {
                        class: "text",
                        r#type: "text",
                        placeholder: "Topic (optional)",
                        value: "{topic_now}",
                        oninput: move |evt| topic.set(evt.data.value()),
                    }
                }
                label { class: "field-check",
                    input {
                        r#type: "checkbox",
                        checked: public_now,
                        onchange: move |evt| is_public.set(evt.data.checked()),
                    }
                    "Make this room public"
                }
                if public_now {
                    label { class: "field",
                        span { "Room alias" }
                        input {
                            class: "text",
                            r#type: "text",
                            placeholder: "#room-name",
                            value: "{alias_now}",
                            oninput: move |evt| room_alias.set(evt.data.value()),
                        }
                        span { class: "muted", "Anyone can join, including people outside your organisation. You can change this at any time from room settings." }
                    }
                }
                label { class: "field-check",
                    input {
                        r#type: "checkbox",
                        checked: encrypted_now,
                        onchange: move |evt| encrypted.set(evt.data.checked()),
                    }
                    "Enable end-to-end encryption"
                }
                if encrypted_now {
                    p { class: "muted", "You can't disable this later. Bridges & most bots won't work yet." }
                }
                if let Some(message) = &*error.read() {
                    p { class: "error", "{message}" }
                }
                div { class: "dialog-actions",
                    button {
                        disabled: !can_create,
                        onclick: on_create,
                        if busy_now { "Creating…" } else { "Create room" }
                    }
                    button {
                        class: "link",
                        onclick: move |_| on_close.call(()),
                        "Cancel"
                    }
                }
            }
        }
    }
}

/// Element's space creation flow: name (required), description, and the
/// public toggle with its alias field. Spaces never encrypt, so the room
/// dialog's encryption option has no counterpart here. Creating selects
/// the new space — the shell's store already holds the joined room, so
/// the tree shows it without waiting for a sync.
#[component]
pub fn CreateSpaceDialog(on_close: Callback, on_created: Callback<String>) -> Element {
    let mut name = use_signal(String::new);
    let mut topic = use_signal(String::new);
    let mut is_public = use_signal(|| false);
    let mut room_alias = use_signal(String::new);
    let mut busy = use_signal(|| false);
    let mut error = use_signal(|| None::<String>);

    let name_now = name.read().to_string();
    let topic_now = topic.read().to_string();
    let alias_now = room_alias.read().to_string();
    let public_now = *is_public.read();
    let busy_now = *busy.read();
    let can_create = !name_now.trim().is_empty() && !busy_now;

    let on_create = Callback::new(move |_| {
        if *busy.read() {
            return;
        }
        let name = name.read().trim().to_string();
        if name.is_empty() {
            return;
        }
        let topic = topic.read().trim().to_string();
        let alias = room_alias.read().trim().to_string();
        let is_public = *is_public.read();
        busy.set(true);
        error.set(None);
        wasm_bindgen_futures::spawn_local(async move {
            match ipc::create_space(
                &name,
                if topic.is_empty() {
                    None
                } else {
                    Some(topic.as_str())
                },
                is_public,
                if alias.is_empty() {
                    None
                } else {
                    Some(alias.as_str())
                },
            )
            .await
            {
                Ok(space_id) => on_created.call(space_id),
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
                h2 {
                    if public_now { "Create a public space" } else { "Create a private space" }
                }
                p { class: "muted",
                    if public_now {
                        "Anyone can join, including people outside your organisation. Best for communities"
                    } else {
                        "Invite only, personal or for your team"
                    }
                }
                label { class: "field",
                    span { "Space name" }
                    input {
                        class: "text",
                        r#type: "text",
                        placeholder: "Space name",
                        value: "{name_now}",
                        oninput: move |evt| name.set(evt.data.value()),
                    }
                }
                label { class: "field",
                    span { "Description (optional)" }
                    input {
                        class: "text",
                        r#type: "text",
                        placeholder: "Description (optional)",
                        value: "{topic_now}",
                        oninput: move |evt| topic.set(evt.data.value()),
                    }
                }
                label { class: "field-check",
                    input {
                        r#type: "checkbox",
                        checked: public_now,
                        onchange: move |evt| is_public.set(evt.data.checked()),
                    }
                    "Make this space public"
                }
                if public_now {
                    label { class: "field",
                        span { "Address" }
                        input {
                            class: "text",
                            r#type: "text",
                            placeholder: "e.g. my-space",
                            value: "{alias_now}",
                            oninput: move |evt| room_alias.set(evt.data.value()),
                        }
                    }
                }
                if let Some(message) = &*error.read() {
                    p { class: "error", "{message}" }
                }
                div { class: "dialog-actions",
                    button {
                        disabled: !can_create,
                        onclick: on_create,
                        if busy_now { "Creating…" } else { "Create space" }
                    }
                    button {
                        class: "link",
                        onclick: move |_| on_close.call(()),
                        "Cancel"
                    }
                }
            }
        }
    }
}

/// The space's room hierarchy: its children with a remove action, plus a
/// picker of rooms that aren't children yet. Element splits this across
/// the space landing view and the hierarchy manager; both halves live
/// here until taqueti grows a space view of its own.
#[component]
pub fn ManageSpaceDialog(
    space_id: String,
    space_name: String,
    on_close: Callback,
    on_changed: Callback,
) -> Element {
    let data = use_context::<AppData>();
    let children = use_signal(Vec::<ipc::SpaceChildInfo>::new);
    // The rooms ticked for addition, as element's picker does.
    let mut selected = use_signal(Vec::<String>::new);
    let mut busy = use_signal(|| false);
    let mut error = use_signal(|| None::<String>);

    let effect_space_id = space_id.clone();
    use_effect(move || {
        let space_id = effect_space_id.clone();
        wasm_bindgen_futures::spawn_local(async move {
            reload_space_children(&space_id, children, error).await;
        });
    });

    let children_now = children.read().clone();
    let selected_now = selected.read().clone();
    let busy_now = *busy.read();
    let error_now = error.read().clone();

    // Rooms that could join: everything in the room list that isn't a
    // child yet; invites aren't joined rooms, so they're out.
    let rooms = data.rooms.read().clone();
    let child_rows: Vec<(String, String)> = children_now
        .iter()
        .map(|child| (child.room_id.clone(), child.name.clone()))
        .collect();
    let candidate_rows: Vec<(String, String, bool)> = rooms
        .iter()
        .filter(|room| !room.is_invite)
        .filter(|room| {
            !children_now
                .iter()
                .any(|child| child.room_id == room.room_id)
        })
        .map(|room| {
            (
                room.room_id.clone(),
                room.name.clone(),
                selected_now.contains(&room.room_id),
            )
        })
        .collect();
    let has_candidates = !candidate_rows.is_empty();

    // Each action closure gets its own copy of the space ID: the two
    // `move` closures cannot share one capture.
    let add_space_id = space_id.clone();
    let remove_space_id = space_id.clone();

    let on_add = Callback::new(move |_| {
        if *busy.read() {
            return;
        }
        let picks = selected.read().clone();
        if picks.is_empty() {
            return;
        }
        busy.set(true);
        error.set(None);
        let space_id = add_space_id.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let mut failure = None;
            let mut added = 0;
            for room_id in &picks {
                match ipc::add_room_to_space(&space_id, room_id).await {
                    Ok(()) => added += 1,
                    Err(message) => failure = Some(message),
                }
            }
            if let Some(message) = failure {
                error.set(Some(message));
            }
            busy.set(false);
            // Only an all-failed batch keeps the picks, so the user can
            // retry without re-ticking them.
            if added > 0 {
                selected.set(Vec::new());
            }
            reload_space_children(&space_id, children, error).await;
            on_changed.call(());
        });
    });

    let on_remove = Callback::new(move |room_id: String| {
        if *busy.read() {
            return;
        }
        busy.set(true);
        error.set(None);
        let space_id = remove_space_id.clone();
        wasm_bindgen_futures::spawn_local(async move {
            match ipc::remove_room_from_space(&space_id, &room_id).await {
                Ok(()) => {
                    reload_space_children(&space_id, children, error).await;
                    on_changed.call(());
                }
                Err(message) => error.set(Some(message)),
            }
            busy.set(false);
        });
    });

    rsx! {
        div {
            class: "overlay",
            onclick: move |_| on_close.call(()),
            div {
                class: "dialog",
                onclick: move |evt| evt.stop_propagation(),
                h2 { "Rooms in {space_name}" }
                if let Some(message) = &error_now {
                    p { class: "error", "{message}" }
                }
                p { class: "manage-heading", "In this space" }
                if child_rows.is_empty() {
                    p { class: "muted", "No rooms in this space yet" }
                }
                for (room_id, name) in child_rows {
                    div { class: "directory-row",
                        div { class: "directory-main",
                            span { class: "directory-name", "{name}" }
                            span { class: "directory-meta muted", "{room_id}" }
                        }
                        button {
                            disabled: busy_now,
                            onclick: move |_| on_remove.call(room_id.clone()),
                            "Remove"
                        }
                    }
                }
                p { class: "manage-heading", "Add existing rooms" }
                if candidate_rows.is_empty() {
                    p { class: "muted", "No rooms left to add" }
                }
                for (room_id, name, is_checked) in candidate_rows {
                    label { class: "field-check",
                        input {
                            r#type: "checkbox",
                            checked: is_checked,
                            onchange: {
                                let id = room_id.clone();
                                move |evt| {
                                    let checked = evt.data.checked();
                                    let mut picks = selected.write();
                                    if checked {
                                        if !picks.contains(&id) {
                                            picks.push(id.clone());
                                        }
                                    } else {
                                        picks.retain(|pick| pick != &id);
                                    }
                                }
                            },
                        }
                        span { "{name}" }
                        span { class: "muted directory-meta", "{room_id}" }
                    }
                }
                div { class: "dialog-actions",
                    if has_candidates {
                        button {
                            disabled: busy_now,
                            onclick: on_add,
                            if busy_now { "Adding…" } else { "Add" }
                        }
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

/// (Re)load a space's children after an add or remove.
async fn reload_space_children(
    space_id: &str,
    mut children: Signal<Vec<ipc::SpaceChildInfo>>,
    mut error: Signal<Option<String>>,
) {
    match ipc::list_space_children(space_id).await {
        Ok(list) => children.set(list),
        Err(message) => error.set(Some(message)),
    }
}

/// One room row in the list: the select button, the hover ⋯ button with
/// its menu popover (joined rooms only — invites are handled by the
/// timeline's banner), and the marked-unread dot.
#[component]
fn RoomRow(
    room: RoomListItem,
    is_selected: bool,
    menu_open: bool,
    menu_error: Option<String>,
    on_select: Callback<String>,
    on_menu: Callback<String>,
    on_read_action: Callback<(String, bool)>,
    on_leave: Callback<(String, String, u64)>,
) -> Element {
    // Each closure gets its own owned copy of the row's data.
    let room_id = room.room_id.clone();
    let menu_id = room.room_id.clone();
    let read_id = room.room_id.clone();
    let leave_id = room.room_id.clone();
    let leave_name = room.name.clone();
    let leave_members = room.member_count;
    // Element offers "mark as read" while the room holds unread state —
    // notifications, mentions, or the unread flag — and "mark as unread"
    // otherwise.
    let has_unread = room.is_marked_unread || room.mention_count > 0 || room.notification_count > 0;
    let read_label = if has_unread {
        "Mark as read"
    } else {
        "Mark as unread"
    };
    let mark_read = has_unread;
    let row_class = if is_selected && menu_open {
        "room-row selected menu-open"
    } else if is_selected {
        "room-row selected"
    } else if menu_open {
        "room-row menu-open"
    } else {
        "room-row"
    };

    rsx! {
        div { class: row_class,
            button {
                class: "room-select",
                onclick: move |_| on_select.call(room_id.clone()),
                div { class: "avatar small", "{initials(&room.name)}" }
                div { class: "room-main",
                    span { class: "room-name", "{room.name}" }
                    if room.is_invite {
                        span { class: "badge", "invite" }
                    }
                }
                div { class: "room-badges",
                    if room.is_encrypted {
                        span { class: "badge enc", title: "Encrypted", "🔒" }
                    }
                    if room.mention_count > 0 {
                        span { class: "badge mention", "{room.mention_count}" }
                    } else if room.notification_count > 0 {
                        span { class: "badge", "{room.notification_count}" }
                    } else if room.is_marked_unread {
                        span { class: "badge dot", title: "Marked as unread" }
                    }
                }
            }
            if !room.is_invite {
                button {
                    class: "room-menu-btn",
                    title: "Room options",
                    onclick: move |_| on_menu.call(menu_id.clone()),
                    "⋯"
                }
                if menu_open {
                    div { class: "menu room-menu",
                        button {
                            class: "menu-item",
                            onclick: move |_| on_read_action.call((read_id.clone(), mark_read)),
                            "{read_label}"
                        }
                        button {
                            class: "menu-item danger",
                            onclick: move |_| {
                                on_leave.call((leave_id.clone(), leave_name.clone(), leave_members))
                            },
                            "Leave room"
                        }
                        if let Some(message) = &menu_error {
                            p { class: "error menu-note", "{message}" }
                        }
                    }
                }
            }
        }
    }
}

/// One space node and its sub-spaces, rendered recursively; clicking the
/// name filters the room list, the caret expands or collapses children,
/// and the hover button opens the room-hierarchy manager.
#[component]
fn SpaceBranch(
    node: SpaceNode,
    depth: u32,
    expanded: Signal<Vec<String>>,
    selected_space: Signal<Option<String>>,
    on_select: Callback<Option<String>>,
    on_manage: Callback<(String, String)>,
) -> Element {
    let space_id = node.space_id.clone();
    let is_open = expanded.read().contains(&space_id);
    let is_selected = selected_space.read().as_deref() == Some(space_id.as_str());
    let indent = format!("padding-left: {:.2}rem", 0.5 + f64::from(depth) * 0.75);
    // The caret, the name and the manage button each need their own
    // owned copy of the ID.
    let toggle_id = space_id.clone();
    let manage_id = space_id.clone();
    let manage_name = node.name.clone();

    rsx! {
        div { class: "space-branch",
            div {
                class: if is_selected { "space-row selected" } else { "space-row" },
                style: "{indent}",
                if node.children.is_empty() {
                    span { class: "disclosure blank", "·" }
                } else {
                    button {
                        class: "disclosure",
                        onclick: move |_| {
                            let mut ids = expanded.write();
                            if let Some(position) = ids.iter().position(|id| id == &toggle_id) {
                                ids.remove(position);
                            } else {
                                ids.push(toggle_id.clone());
                            }
                        },
                        if is_open { "▾" } else { "▸" }
                    }
                }
                button {
                    class: "space-name",
                    onclick: move |_| on_select.call(Some(space_id.clone())),
                    "{node.name}"
                }
                button {
                    class: "space-manage",
                    title: "Manage rooms",
                    onclick: move |_| on_manage.call((manage_id.clone(), manage_name.clone())),
                    "⋯"
                }
            }
            if is_open {
                for child in &node.children {
                    SpaceBranch {
                        key: "{child.space_id}",
                        node: child.clone(),
                        depth: depth + 1,
                        expanded,
                        selected_space,
                        on_select,
                        on_manage,
                    }
                }
            }
        }
    }
}

/// The session/device management dialog, opened from the account menu.
/// `user_id` is the signed-in account — the one a device verification
/// request targets.
#[component]
pub fn SessionsDialog(user_id: String, on_close: Callback) -> Element {
    let devices = use_signal(Vec::<SessionDevice>::new);
    let devices_error = use_signal(|| None::<String>);
    // The device whose sign-out is being confirmed, if any.
    let mut confirming = use_signal(|| None::<String>);
    let mut confirm_password = use_signal(String::new);
    let mut busy = use_signal(|| false);
    let mut error = use_signal(|| None::<String>);
    // Cross-signing setup: its own password prompt, kept apart from the
    // sign-out confirmation so the two never share a field.
    let mut cross_signing_prompt = use_signal(|| false);
    let mut cross_signing_password = use_signal(String::new);
    let mut cross_signing_done = use_signal(|| false);
    // Key backup: the status line plus the enable/restore prompts, kept
    // apart from the other prompts the same way. The recovery key itself
    // only ever lives here, between creation and the user dismissing it.
    let mut backup_status = use_signal(|| None::<KeyBackupStatus>);
    let mut backup_setup = use_signal(|| false);
    let mut backup_restore = use_signal(|| false);
    let mut backup_passphrase = use_signal(String::new);
    let mut backup_restore_key = use_signal(String::new);
    let mut backup_key = use_signal(|| None::<String>);

    use_effect(move || {
        wasm_bindgen_futures::spawn_local(load_devices(devices, devices_error));
        wasm_bindgen_futures::spawn_local(async move {
            match ipc::backup_status().await {
                Ok(status) => backup_status.set(Some(status)),
                Err(message) => error.set(Some(message)),
            }
        });
    });

    // Pair each device with its id so the row gets a stable key without
    // borrowing the device it moves into the component.
    let device_rows: Vec<(String, SessionDevice)> = devices
        .read()
        .clone()
        .into_iter()
        .map(|device| (device.device_id.clone(), device))
        .collect();
    let devices_error_now = devices_error.read().cloned();
    let confirming_now = confirming.read().cloned();
    let confirm_password_value = confirm_password.read().to_string();
    let busy_now = *busy.read();
    let error_now = error.read().clone();
    let cross_signing_prompt_now = *cross_signing_prompt.read();
    let cross_signing_password_now = cross_signing_password.read().to_string();
    let cross_signing_done_now = *cross_signing_done.read();
    let backup_status_now = *backup_status.read();
    let backup_setup_now = *backup_setup.read();
    let backup_restore_now = *backup_restore.read();
    let backup_passphrase_now = backup_passphrase.read().to_string();
    let backup_restore_key_now = backup_restore_key.read().to_string();
    let backup_key_now = backup_key.read().clone();
    let backup_status_text = match backup_status_now {
        Some(KeyBackupStatus::Active) => "Key backup is on — your encrypted chats are backed up.",
        Some(KeyBackupStatus::NoRecovery) => "Key backup is on, but this device cannot restore it.",
        Some(KeyBackupStatus::ServerBackupDisabled) => {
            "A key backup exists on the server, but this device is not connected to it."
        }
        Some(KeyBackupStatus::None) => "No key backup yet.",
        None => "Checking key backup…",
    };
    let backup_can_restore = matches!(
        backup_status_now,
        Some(KeyBackupStatus::NoRecovery) | Some(KeyBackupStatus::ServerBackupDisabled)
    );
    let backup_can_act = backup_status_now == Some(KeyBackupStatus::None) || backup_can_restore;

    rsx! {
        div {
            class: "overlay",
            onclick: move |_| on_close.call(()),
            div {
                class: "dialog",
                onclick: move |evt| evt.stop_propagation(),
                h2 { "Sessions & devices" }
                if let Some(message) = &devices_error_now {
                    p { class: "error", "{message}" }
                }
                if device_rows.is_empty() && devices_error_now.is_none() {
                    p { class: "muted", "Loading sessions…" }
                }
                for (device_id, device) in device_rows {
                    DeviceRow {
                        key: "{device_id}",
                        device,
                        user_id: user_id.clone(),
                        confirming,
                        confirm_password,
                        cross_signing_prompt,
                        error,
                        on_close,
                    }
                }

                // Account-level encryption: cross-signing lets the user's
                // devices verify one another. element walks this right after
                // login; Taqueti offers it here until a security screen exists.
                div { class: "cross-signing-setup",
                    if cross_signing_done_now {
                        p { class: "muted", "Cross-signing is set up — your devices can verify each other." }
                    } else if cross_signing_prompt_now {
                        div { class: "confirm",
                            p { "Set up cross-signing so your devices can verify each other. Enter your password to confirm." }
                            input {
                                class: "text",
                                r#type: "password",
                                placeholder: "Your password",
                                value: "{cross_signing_password_now}",
                                oninput: move |evt| cross_signing_password.set(evt.data.value()),
                            }
                            button {
                                disabled: busy_now,
                                onclick: move |_| {
                                    if *busy.read() {
                                        return;
                                    }
                                    let password = cross_signing_password.read().to_string();
                                    busy.set(true);
                                    error.set(None);
                                    wasm_bindgen_futures::spawn_local(async move {
                                        match ipc::bootstrap_cross_signing(&password).await {
                                            Ok(()) => {
                                                cross_signing_prompt.set(false);
                                                cross_signing_done.set(true);
                                            }
                                            Err(message) => error.set(Some(message)),
                                        }
                                        busy.set(false);
                                    });
                                },
                                if busy_now { "Setting up…" } else { "Set up" }
                            }
                            button {
                                class: "link",
                                onclick: move |_| cross_signing_prompt.set(false),
                                "Cancel"
                            }
                        }
                    } else {
                        button {
                            class: "link",
                            onclick: move |_| {
                                confirming.set(None);
                                cross_signing_done.set(false);
                                cross_signing_password.set(String::new());
                                backup_setup.set(false);
                                backup_restore.set(false);
                                backup_key.set(None);
                                error.set(None);
                                cross_signing_prompt.set(true);
                            },
                            "Set up cross-signing"
                        }
                    }
                }

                // Key backup: element's recovery story — a server-side
                // backup of room keys guarded by a recovery key. The key
                // is handed out once, at creation; the prompts stay apart
                // like the cross-signing ones above.
                div { class: "key-backup-setup",
                    p { class: "muted", "{backup_status_text}" }
                    if let Some(recovery_key) = backup_key_now.clone() {
                        div { class: "confirm confirm-stacked",
                            p { "Save your recovery key somewhere safe" }
                            p {
                                class: "muted",
                                "Write down this recovery key somewhere safe, like a password manager, encrypted note, or a physical safe. Make sure nobody can see this screen!"
                            }
                            p { class: "recovery-key", "{recovery_key}" }
                            div { class: "dialog-actions",
                                button {
                                    onclick: move |_| {
                                        backup_key.set(None);
                                        wasm_bindgen_futures::spawn_local(async move {
                                            if let Ok(status) = ipc::backup_status().await {
                                                backup_status.set(Some(status));
                                            }
                                        });
                                    },
                                    "Done"
                                }
                            }
                        }
                    } else if backup_setup_now {
                        div { class: "confirm confirm-stacked",
                            p {
                                "Your chats are automatically backed up with end-to-end encryption. To restore this backup and retain your digital identity when you lose access to all your devices, you will need your recovery key."
                            }
                            input {
                                class: "text",
                                placeholder: "Passphrase (optional)",
                                value: "{backup_passphrase_now}",
                                oninput: move |evt| backup_passphrase.set(evt.data.value()),
                            }
                            div { class: "dialog-actions",
                                button {
                                    disabled: busy_now,
                                    onclick: move |_| {
                                        if *busy.read() {
                                            return;
                                        }
                                        let passphrase = backup_passphrase.read().to_string();
                                        let passphrase = (!passphrase.is_empty()).then_some(passphrase);
                                        busy.set(true);
                                        error.set(None);
                                        wasm_bindgen_futures::spawn_local(async move {
                                            match ipc::enable_backup(passphrase.as_deref()).await {
                                                Ok(key) => {
                                                    backup_setup.set(false);
                                                    backup_key.set(Some(key));
                                                }
                                                Err(message) => error.set(Some(message)),
                                            }
                                            if let Ok(status) = ipc::backup_status().await {
                                                backup_status.set(Some(status));
                                            }
                                            busy.set(false);
                                        });
                                    },
                                    if busy_now { "Creating…" } else { "Create recovery key" }
                                }
                                button {
                                    class: "link",
                                    onclick: move |_| {
                                        backup_setup.set(false);
                                        backup_passphrase.set(String::new());
                                    },
                                    "Cancel"
                                }
                            }
                        }
                    } else if backup_restore_now {
                        div { class: "confirm confirm-stacked",
                            p {
                                "Access your secure message history and set up secure messaging by entering your recovery key."
                            }
                            input {
                                class: "text",
                                placeholder: "Recovery key",
                                value: "{backup_restore_key_now}",
                                oninput: move |evt| backup_restore_key.set(evt.data.value()),
                            }
                            div { class: "dialog-actions",
                                button {
                                    disabled: busy_now,
                                    onclick: move |_| {
                                        if *busy.read() {
                                            return;
                                        }
                                        let recovery_key = backup_restore_key.read().to_string();
                                        busy.set(true);
                                        error.set(None);
                                        wasm_bindgen_futures::spawn_local(async move {
                                            match ipc::restore_backup(&recovery_key).await {
                                                Ok(()) => {
                                                    backup_restore.set(false);
                                                    backup_restore_key.set(String::new());
                                                }
                                                Err(message) => error.set(Some(message)),
                                            }
                                            if let Ok(status) = ipc::backup_status().await {
                                                backup_status.set(Some(status));
                                            }
                                            busy.set(false);
                                        });
                                    },
                                    if busy_now { "Restoring…" } else { "Restore" }
                                }
                                button {
                                    class: "link",
                                    onclick: move |_| {
                                        backup_restore.set(false);
                                        backup_restore_key.set(String::new());
                                    },
                                    "Cancel"
                                }
                            }
                        }
                    } else if backup_can_act {
                        div { class: "dialog-actions",
                            if backup_status_now == Some(KeyBackupStatus::None) {
                                button {
                                    class: "link",
                                    onclick: move |_| {
                                        confirming.set(None);
                                        cross_signing_prompt.set(false);
                                        backup_restore.set(false);
                                        error.set(None);
                                        backup_setup.set(true);
                                    },
                                    "Set up backup"
                                }
                            }
                            if backup_can_restore {
                                button {
                                    class: "link",
                                    onclick: move |_| {
                                        confirming.set(None);
                                        cross_signing_prompt.set(false);
                                        backup_setup.set(false);
                                        error.set(None);
                                        backup_restore.set(true);
                                    },
                                    "Restore"
                                }
                            }
                        }
                    }
                }

                if let Some(device_id) = &confirming_now {
                    div { class: "confirm",
                        p { "Sign out of {device_id}? Enter your password to confirm." }
                        input {
                            class: "text",
                            r#type: "password",
                            placeholder: "Your password",
                            value: "{confirm_password_value}",
                            oninput: move |evt| confirm_password.set(evt.data.value()),
                        }
                        button {
                            class: "danger",
                            disabled: busy_now,
                            onclick: move |_| {
                                if *busy.read() {
                                    return;
                                }
                                let Some(device_id) = confirming.read().cloned() else {
                                    return;
                                };
                                let password = confirm_password.read().to_string();
                                busy.set(true);
                                error.set(None);
                                wasm_bindgen_futures::spawn_local(async move {
                                    match ipc::delete_devices(&password, &[device_id]).await {
                                        Ok(()) => {
                                            confirming.set(None);
                                            load_devices(devices, devices_error).await;
                                        }
                                        Err(message) => error.set(Some(message)),
                                    }
                                    busy.set(false);
                                });
                            },
                            if busy_now { "Signing out…" } else { "Sign out" }
                        }
                        button {
                            class: "link",
                            onclick: move |_| confirming.set(None),
                            "Cancel"
                        }
                    }
                }

                if let Some(message) = &error_now {
                    p { class: "error", "{message}" }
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

/// One session/device row: identity, trust state, and the actions for the
/// devices the user does not operate — verification start and sign-out.
/// Each button gets its own id binding: two `move` closures cannot share
/// one capture.
#[component]
fn DeviceRow(
    device: SessionDevice,
    user_id: String,
    mut confirming: Signal<Option<String>>,
    mut confirm_password: Signal<String>,
    mut cross_signing_prompt: Signal<bool>,
    mut error: Signal<Option<String>>,
    on_close: Callback,
) -> Element {
    let data = use_context::<AppData>();
    let mut verifying = use_signal(|| false);

    let signout_id = device.device_id.clone();
    let verify_id = device.device_id.clone();

    let is_current = device.is_current;
    // Element flattens the tri-state here: a device the crypto store has
    // never seen counts as unverified, so it can be verified too.
    let show_verify = device.is_verified != Some(true);
    let name = device
        .display_name
        .clone()
        .unwrap_or(device.device_id.clone());
    let meta = format!(
        "{} · {}",
        verification_text(&device),
        last_seen_text(&device)
    );
    let verifying_now = *verifying.read();

    rsx! {
        div { class: "device",
            div { class: "device-main",
                span { class: "device-name", "{name}" }
                if is_current {
                    span { class: "badge", "This device" }
                }
            }
            span { class: "device-meta", "{meta}" }
            if !is_current {
                div { class: "device-actions",
                    if show_verify {
                        button {
                            class: "link",
                            disabled: verifying_now,
                            onclick: move |_| {
                                if *verifying.read() {
                                    return;
                                }
                                verifying.set(true);
                                let user = user_id.clone();
                                let device_id = verify_id.clone();
                                wasm_bindgen_futures::spawn_local(async move {
                                    match ipc::start_verification(&user, &device_id).await {
                                        Ok(summary) => {
                                            let flow_id = summary.flow_id.clone();
                                            data.record_verification(summary);
                                            data.show_verification(flow_id);
                                            // The verification flow takes over the screen.
                                            on_close.call(());
                                        }
                                        Err(message) => error.set(Some(message)),
                                    }
                                    verifying.set(false);
                                });
                            },
                            if verifying_now { "Starting…" } else { "Verify" }
                        }
                    }
                    button {
                        class: "link danger",
                        onclick: move |_| {
                            cross_signing_prompt.set(false);
                            confirming.set(Some(signout_id.clone()));
                            confirm_password.set(String::new());
                            error.set(None);
                        },
                        "Sign out"
                    }
                }
            }
        }
    }
}

/// (Re)load the session list from the shell.
async fn load_devices(mut devices: Signal<Vec<SessionDevice>>, mut error: Signal<Option<String>>) {
    match ipc::list_devices().await {
        Ok(list) => {
            devices.set(list);
            error.set(None);
        }
        Err(message) => error.set(Some(message)),
    }
}

/// Avatar initials for a name (image avatars arrive with the mxc media
/// pipeline in phase 6): up to two words' first letters.
pub(crate) fn initials(name: &str) -> String {
    let mut initials = String::new();
    for word in name.split_whitespace() {
        if let Some(first) = word.chars().next() {
            initials.extend(first.to_uppercase());
            if initials.chars().count() >= 2 {
                break;
            }
        }
    }
    if initials.is_empty() {
        initials.push('#');
    }
    initials
}

/// The verification word for a device row. Element flattens the tri-state
/// here — a device the crypto store has never seen counts as unverified in
/// the list; the "unverifiable" distinction lives in the expanded view.
fn verification_text(device: &SessionDevice) -> &'static str {
    if device.is_verified == Some(true) {
        "Verified"
    } else {
        "Unverified"
    }
}

/// How long ago the session was last active, in the words the server's
/// data allows.
fn last_seen_text(device: &SessionDevice) -> String {
    let when = match device
        .last_seen_ts
        .and_then(|ts| ts.duration_since(UNIX_EPOCH).ok())
    {
        Some(age) if age.as_secs() < 60 => "just now".to_string(),
        Some(age) if age.as_secs() < 3_600 => format!("{} min ago", age.as_secs() / 60),
        Some(age) if age.as_secs() < 86_400 => format!("{} h ago", age.as_secs() / 3_600),
        Some(age) => format!("{} d ago", age.as_secs() / 86_400),
        // No timestamp — or the server's clock runs ahead of ours.
        None => "at an unknown time".to_string(),
    };
    match &device.last_seen_ip {
        Some(ip) => format!("Last active {when} from {ip}"),
        None => format!("Last active {when}"),
    }
}
