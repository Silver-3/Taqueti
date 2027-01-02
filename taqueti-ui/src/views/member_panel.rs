//! The People panel: element's room-header member list — roles, the
//! search filter, and the power-level-gated moderation actions. The
//! shell precomputes every row's gates, so the panel only renders.

use dioxus::prelude::*;

use crate::ipc::{self, MemberInfo};
use crate::store::AppData;
use crate::views::sidebar::initials;

/// The moderation confirmation the panel has open: the member and the
/// action element's confirm dialog would carry.
#[derive(Clone)]
enum Moderation {
    Kick { member: MemberInfo },
    Ban { member: MemberInfo },
}

/// A member row's display name: the display name, else the user ID.
fn member_name(member: &MemberInfo) -> &str {
    member.display_name.as_deref().unwrap_or(&member.user_id)
}

/// Element's badge tier copy; invited rows carry "Invited" instead.
fn role_badge(member: &MemberInfo) -> &'static str {
    match member.role.as_str() {
        "creator" => "Owner",
        "admin" => "Admin",
        "moderator" => "Moderator",
        _ => "",
    }
}

/// Element's tooltip copy for the presence states.
fn presence_label(state: &str) -> &'static str {
    match state {
        "online" => "Online",
        "unavailable" => "Away",
        "offline" => "Offline",
        _ => "Unknown",
    }
}

/// The row's avatar, with element's presence dot on its edge: a
/// homeserver without presence leaves the row dotless.
fn member_avatar(member: &MemberInfo) -> Element {
    rsx! {
        div { class: "avatar small",
            "{initials(member_name(member))}"
            if let Some(presence) = &member.presence {
                span {
                    class: "presence-dot {presence}",
                    title: "{presence_label(presence)}",
                }
            }
        }
    }
}

#[component]
pub fn MemberPanel() -> Element {
    let data = use_context::<AppData>();
    let mut members = use_signal(Vec::<MemberInfo>::new);
    let mut filter = use_signal(String::new);
    let mut error = use_signal(|| None::<String>);
    let mut busy = use_signal(|| false);
    // The confirmation the panel has open, if any.
    let mut pending = use_signal(|| None::<Moderation>);
    let mut reason = use_signal(String::new);
    // The invite dialog's open flag and address field.
    let mut invite_open = use_signal(|| false);
    let mut invite_user = use_signal(String::new);

    // The selection drives the list, and the room list refreshes on
    // every sync tick — membership changes land in the store with it —
    // so the panel re-reads then. The sequence keeps only the latest
    // fetch's results.
    let fetch_data = data;
    let mut fetch_seq = use_signal(|| 0u64);
    use_effect(move || {
        let seq = *fetch_seq.peek() + 1;
        fetch_seq.set(seq);
        let _rooms = fetch_data.rooms.read();
        let Some(room) = fetch_data.selected_room.read().clone() else {
            return;
        };
        wasm_bindgen_futures::spawn_local(async move {
            let result = ipc::list_members(&room).await;
            if *fetch_seq.peek() != seq {
                return;
            }
            match result {
                Ok(list) => members.set(list),
                Err(message) => error.set(Some(message)),
            }
        });
    });

    // The dialogs share the busy/error signals; each open resets them.
    let open_kick = Callback::new(move |member: MemberInfo| {
        error.set(None);
        reason.set(String::new());
        pending.set(Some(Moderation::Kick { member }));
    });
    let open_ban = Callback::new(move |member: MemberInfo| {
        error.set(None);
        reason.set(String::new());
        pending.set(Some(Moderation::Ban { member }));
    });
    let close_pending: Callback = Callback::new(move |_| {
        pending.set(None);
        reason.set(String::new());
    });

    let confirm_data = data;
    let on_confirm = Callback::new(move |_| {
        let Some(action) = pending.read().clone() else {
            return;
        };
        let Some(room) = confirm_data.selected_room.read().clone() else {
            return;
        };
        busy.set(true);
        error.set(None);
        let reason_text = reason.read().to_string();
        wasm_bindgen_futures::spawn_local(async move {
            // Element asks a reason for kicking a joiner and for bans;
            // a disinvite sends none.
            let reason_arg = if reason_text.trim().is_empty() {
                None
            } else {
                Some(reason_text.as_str())
            };
            let result = match action {
                Moderation::Kick { member } => {
                    ipc::kick_member(&room, &member.user_id, reason_arg).await
                }
                Moderation::Ban { member } => {
                    ipc::ban_member(&room, &member.user_id, reason_arg).await
                }
            };
            busy.set(false);
            match result {
                // The membership change lands with the next sync tick,
                // which refreshes the list.
                Ok(()) => {
                    pending.set(None);
                    reason.set(String::new());
                }
                Err(message) => error.set(Some(message)),
            }
        });
    });

    let open_invite = Callback::new(move |_| {
        error.set(None);
        invite_user.set(String::new());
        invite_open.set(true);
    });
    let close_invite: Callback = Callback::new(move |_| {
        invite_open.set(false);
        invite_user.set(String::new());
    });

    let invite_data = data;
    let on_invite = Callback::new(move |_| {
        let Some(room) = invite_data.selected_room.read().clone() else {
            return;
        };
        let user = invite_user.read().to_string();
        if user.trim().is_empty() {
            return;
        }
        busy.set(true);
        error.set(None);
        wasm_bindgen_futures::spawn_local(async move {
            let result = ipc::invite_member(&room, user.trim()).await;
            busy.set(false);
            match result {
                Ok(()) => {
                    invite_open.set(false);
                    invite_user.set(String::new());
                }
                Err(message) => error.set(Some(message)),
            }
        });
    });

    // Element's DM flow shows no dialog: an existing room is viewed as
    // is, otherwise one is created — then the conversation opens.
    let dm_data = data;
    let on_message = Callback::new(move |user_id: String| {
        if *busy.read() {
            return;
        }
        busy.set(true);
        error.set(None);
        wasm_bindgen_futures::spawn_local(async move {
            let result = ipc::start_dm(&user_id).await;
            busy.set(false);
            match result {
                Ok(room_id) => {
                    // The shell's store already holds the joined DM
                    // room, so the reload picks it up right away.
                    let mut data = dm_data;
                    data.reload().await;
                    data.select_room(&room_id).await;
                }
                Err(message) => error.set(Some(message)),
            }
        });
    });

    let members_now = members.read().clone();
    let error_now = error.read().clone();
    let busy_now = *busy.read();
    let filter_now = filter.read().to_lowercase();
    let reason_value = reason.read().to_string();
    let pending_now = pending.read().clone();
    let invite_open_now = *invite_open.read();
    let invite_value = invite_user.read().to_string();
    // Element's invite button gates on the viewer's invite permission —
    // the same value on every row.
    let can_invite = members_now.first().is_some_and(|member| member.can_invite);

    let matches_filter = |member: &MemberInfo| {
        filter_now.is_empty()
            || member.user_id.to_lowercase().contains(&filter_now)
            || member_name(member).to_lowercase().contains(&filter_now)
    };
    let joined: Vec<MemberInfo> = members_now
        .iter()
        .filter(|member| !member.is_invited && matches_filter(member))
        .cloned()
        .collect();
    let invited: Vec<MemberInfo> = members_now
        .iter()
        .filter(|member| member.is_invited && matches_filter(member))
        .cloned()
        .collect();

    // The room's name for the dialogs' titles, as element resolves it.
    let room_label = data
        .selected_room
        .read()
        .clone()
        .and_then(|id| {
            data.rooms
                .read()
                .iter()
                .find(|room| room.room_id == id)
                .map(|room| room.name.clone())
        })
        .unwrap_or_else(|| "Unnamed Room".to_string());

    // The confirmation's copy: element's dialog titles and primary
    // buttons, with the reason field for join-kicks and bans.
    let moderation_copy = pending_now.as_ref().map(|action| match action {
        Moderation::Kick { member } => {
            let title = if member.is_invited {
                format!("Disinvite from {room_label}")
            } else {
                format!("Remove from {room_label}")
            };
            (
                title,
                if member.is_invited {
                    "Disinvite from room"
                } else {
                    "Remove from room"
                }
                .to_string(),
                !member.is_invited,
                member.clone(),
            )
        }
        Moderation::Ban { member } => (
            format!("Ban from {room_label}"),
            "Ban from room".to_string(),
            true,
            member.clone(),
        ),
    });

    let count_label = match joined.len() + invited.len() {
        0 => "No matches".to_string(),
        1 => "1 Member".to_string(),
        count => format!("{count} Members"),
    };
    let has_separator = !joined.is_empty() && !invited.is_empty();

    rsx! {
        div { class: "member-panel",
            div { class: "member-header",
                h2 { "People" }
                span { class: "muted", "{count_label}" }
            }
            input {
                class: "text",
                r#type: "text",
                placeholder: "Search room members",
                value: "{filter_now}",
                oninput: move |evt| filter.set(evt.data.value()),
            }
            button {
                class: "member-invite",
                disabled: !can_invite,
                title: if can_invite {
                    "Invite"
                } else {
                    "You do not have permission to invite users"
                },
                onclick: open_invite,
                "Invite"
            }
            if let Some(message) = &error_now {
                p { class: "error", "{message}" }
            }
            for member in joined {
                div { class: "member-row",
                    {member_avatar(&member)}
                    div { class: "member-main",
                        div { class: "member-name-line",
                            span { class: "member-name", "{member_name(&member)}" }
                            if !role_badge(&member).is_empty() {
                                span { class: "member-badge", "{role_badge(&member)}" }
                            }
                        }
                        span { class: "member-id muted", "{member.user_id}" }
                        if !member.is_self {
                            div { class: "member-actions",
                                button {
                                    class: "member-action",
                                    title: "Message",
                                    disabled: busy_now,
                                    onclick: {
                                        let user_id = member.user_id.clone();
                                        move |_| on_message.call(user_id.clone())
                                    },
                                    "Message"
                                }
                                if member.can_kick {
                                    button {
                                        class: "member-action",
                                        title: if member.is_invited {
                                            "Disinvite from room"
                                        } else {
                                            "Remove from room"
                                        },
                                        onclick: {
                                            let member = member.clone();
                                            move |_| open_kick.call(member.clone())
                                        },
                                        if member.is_invited { "Disinvite" } else { "Remove" }
                                    }
                                }
                                if member.can_ban {
                                    button {
                                        class: "member-action",
                                        title: "Ban from room",
                                        onclick: {
                                            let member = member.clone();
                                            move |_| open_ban.call(member.clone())
                                        },
                                        "Ban"
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if has_separator {
                div { class: "member-separator" }
            }
            for member in invited {
                div { class: "member-row",
                    {member_avatar(&member)}
                    div { class: "member-main",
                        div { class: "member-name-line",
                            span { class: "member-name", "{member_name(&member)}" }
                            span { class: "member-badge", "Invited" }
                        }
                        span { class: "member-id muted", "{member.user_id}" }
                        if !member.is_self && (member.can_kick || member.can_ban) {
                            div { class: "member-actions",
                                if member.can_kick {
                                    button {
                                        class: "member-action",
                                        title: "Disinvite from room",
                                        onclick: {
                                            let member = member.clone();
                                            move |_| open_kick.call(member.clone())
                                        },
                                        "Disinvite"
                                    }
                                }
                                if member.can_ban {
                                    button {
                                        class: "member-action",
                                        title: "Ban from room",
                                        onclick: {
                                            let member = member.clone();
                                            move |_| open_ban.call(member.clone())
                                        },
                                        "Ban"
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        if let Some((title, primary, asks_reason, member)) = &moderation_copy {
            div {
                class: "overlay",
                onclick: move |_| close_pending.call(()),
                div {
                    class: "dialog",
                    onclick: move |evt| evt.stop_propagation(),
                    h2 { "{title}" }
                    div { class: "member-row",
                        div { class: "avatar small", "{initials(member_name(member))}" }
                        div { class: "member-main",
                            span { class: "member-name", "{member_name(member)}" }
                            span { class: "member-id muted", "{member.user_id}" }
                        }
                    }
                    if *asks_reason {
                        div { class: "field",
                            span { "Reason" }
                            input {
                                class: "text",
                                r#type: "text",
                                value: "{reason_value}",
                                oninput: move |evt| reason.set(evt.data.value()),
                            }
                        }
                    }
                    if let Some(message) = &error_now {
                        p { class: "error", "{message}" }
                    }
                    div { class: "dialog-actions",
                        button {
                            class: "danger",
                            disabled: busy_now,
                            onclick: on_confirm,
                            "{primary}"
                        }
                        button {
                            class: "link",
                            onclick: move |_| close_pending.call(()),
                            "Cancel"
                        }
                    }
                }
            }
        }
        if invite_open_now {
            div {
                class: "overlay",
                onclick: move |_| close_invite.call(()),
                div {
                    class: "dialog",
                    onclick: move |evt| evt.stop_propagation(),
                    h2 { "Invite to {room_label}" }
                    div { class: "field",
                        span { "User address" }
                        input {
                            class: "text",
                            r#type: "text",
                            placeholder: "@user:server",
                            value: "{invite_value}",
                            oninput: move |evt| invite_user.set(evt.data.value()),
                        }
                    }
                    if let Some(message) = &error_now {
                        p { class: "error", "{message}" }
                    }
                    div { class: "dialog-actions",
                        button {
                            disabled: busy_now || invite_value.trim().is_empty(),
                            onclick: on_invite,
                            "Invite"
                        }
                        button {
                            class: "link",
                            onclick: move |_| close_invite.call(()),
                            "Cancel"
                        }
                    }
                }
            }
        }
    }
}
