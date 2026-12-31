//! The signed-in view: the left panel (sidebar) plus the main area.
//! Phase 4's scope — the main area is a placeholder until phase 5's
//! timeline. Session/device management lives in the account menu's
//! dialog (see `views::sidebar`).

use dioxus::prelude::*;

use crate::ipc::SessionInfo;
use crate::store::AppData;
use crate::views::sidebar::{SessionsDialog, Sidebar};

#[component]
pub fn SignedInView(session: SessionInfo, on_signed_out: Callback) -> Element {
    let data = use_context::<AppData>();
    let mut sessions_open = use_signal(|| false);

    let sync_status = data.sync_status.read().clone();
    let selected_room = data.selected_room.read().clone();
    let rooms = data.rooms.read().clone();

    // The selected room's name, for the placeholder header.
    let selected_name = match &selected_room {
        Some(room_id) => Some(
            rooms
                .iter()
                .find(|room| &room.room_id == room_id)
                .map(|room| room.name.clone())
                .unwrap_or_else(|| room_id.clone()),
        ),
        None => None,
    };
    let reconnect_text = format!("Reconnecting… (attempt {})", sync_status.attempt);

    rsx! {
        div { class: "app",
            Sidebar {
                session: session.clone(),
                on_signed_out,
                on_open_sessions: Callback::new(move |_| sessions_open.set(true)),
            }
            main { class: "content",
                if sync_status.reconnecting {
                    p { class: "banner", "{reconnect_text}" }
                } else if let Some(message) = &sync_status.last_error {
                    p { class: "banner error", "{message}" }
                }
                if let Some(name) = &selected_name {
                    div { class: "welcome",
                        h1 { "{name}" }
                        p { class: "muted", "The timeline arrives in phase 5." }
                    }
                } else {
                    div { class: "welcome",
                        h1 { "Taqueti" }
                        p { class: "muted", "Signed in as {session.user_id}" }
                        p { class: "muted",
                            "Pick a room — timeline and messaging arrive in phase 5."
                        }
                    }
                }
            }
        }
        if *sessions_open.read() {
            SessionsDialog {
                on_close: Callback::new(move |_| sessions_open.set(false)),
            }
        }
    }
}