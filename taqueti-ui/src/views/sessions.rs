//! The signed-in view: the left panel (sidebar) plus the main area.
//! The main area shows the selected room's timeline; session/device
//! management lives in the account menu's dialog (see `views::sidebar`).

use dioxus::prelude::*;

use crate::ipc::SessionInfo;
use crate::store::AppData;
use crate::views::lightbox::LightboxView;
use crate::views::sidebar::{SessionsDialog, Sidebar};
use crate::views::timeline::TimelineView;

#[component]
pub fn SignedInView(session: SessionInfo, on_signed_out: Callback) -> Element {
    let data = use_context::<AppData>();
    let mut sessions_open = use_signal(|| false);

    let sync_status = data.sync_status.read().clone();
    let has_room = data.selected_room.read().is_some();
    let reconnect_text = format!("Reconnecting… (attempt {})", sync_status.attempt);

    rsx! {
        div { class: "app",
            Sidebar {
                session: session.clone(),
                on_signed_out,
                on_open_sessions: Callback::new(move |_| sessions_open.set(true)),
            }
            main {
                class: if has_room { "content chat" } else { "content" },
                if sync_status.reconnecting {
                    p { class: "banner", "{reconnect_text}" }
                } else if let Some(message) = &sync_status.last_error {
                    p { class: "banner error", "{message}" }
                }
                if has_room {
                    TimelineView {
                        own_user: session.user_id.clone(),
                    }
                } else {
                    div { class: "welcome",
                        h1 { "Taqueti" }
                        p { class: "muted", "Signed in as {session.user_id}" }
                        p { class: "muted", "Pick a room to start chatting." }
                    }
                }
            }
        }
        if *sessions_open.read() {
            SessionsDialog {
                on_close: Callback::new(move |_| sessions_open.set(false)),
            }
        }
        if let Some(lightbox) = data.lightbox.read().clone() {
            LightboxView { lightbox }
        }
    }
}
