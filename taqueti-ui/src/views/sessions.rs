//! The signed-in view: the left panel (sidebar) plus the main area.
//! The main area shows the selected room's timeline; session/device
//! management lives in the account menu's dialog (see `views::sidebar`).

use dioxus::prelude::*;

use crate::ipc::{self, SessionInfo};
use crate::store::AppData;
use crate::views::lightbox::LightboxView;
use crate::views::security::SecurityWarnings;
use crate::views::sidebar::{SessionsDialog, Sidebar};
use crate::views::timeline::TimelineView;
use crate::views::verification::{IncomingVerificationBanner, VerificationDialog};

#[component]
pub fn SignedInView(session: SessionInfo, on_signed_out: Callback) -> Element {
    let mut data = use_context::<AppData>();
    let mut sessions_open = use_signal(|| false);

    // Flows already in flight at sign-in never repeat as events (the
    // to-device requests landed before the UI's listeners attached), so
    // pull the shell's current list once.
    use_effect(move || {
        wasm_bindgen_futures::spawn_local(async move {
            if let Ok(flows) = ipc::list_verifications().await {
                for summary in flows {
                    data.record_verification(summary);
                }
            }
        });
    });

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
        IncomingVerificationBanner {}
        SecurityWarnings {
            on_review: Callback::new(move |_| sessions_open.set(true)),
        }
        if *sessions_open.read() {
            SessionsDialog {
                user_id: session.user_id.clone(),
                on_close: Callback::new(move |_| {
                    sessions_open.set(false);
                    // Trust may have changed in the dialog — a device
                    // verified or deleted — so the warnings recompute.
                    let next = *data.security_recheck.read() + 1;
                    data.security_recheck.set(next);
                }),
            }
        }
        if data.open_verification.read().is_some() {
            VerificationDialog {}
        }
        if let Some(lightbox) = data.lightbox.read().clone() {
            LightboxView { lightbox }
        }
    }
}
