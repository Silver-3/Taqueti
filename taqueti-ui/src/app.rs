#![allow(non_snake_case)]

use dioxus::prelude::*;

use crate::ipc::{
    self, MediaUpdate, RoomListSnapshot, SessionInfo, SyncStatus, ThreadListSnapshot,
    ThreadSnapshot, TimelineSnapshot, TypingUpdate, UploadUpdate, VerificationSummary,
};
use crate::store::AppData;
use crate::views::login::LoginView;
use crate::views::sessions::SignedInView;

/// What the shell shows: bootstrapping, the login screen (optionally
/// with the reason the previous session ended), or the signed-in app.
#[derive(Clone)]
enum Screen {
    Loading,
    Login(Option<String>),
    SignedIn(SessionInfo),
}

pub fn App() -> Element {
    let mut screen = use_signal(|| Screen::Loading);
    let data = use_context_provider(AppData::default);

    // Copies for the closures below; AppData is a bag of Copy signals.
    let events_data = data;
    let mut login_data = data;
    let mut session_screen = screen;

    // Keep the sidebar's data current while the shell syncs. The
    // listeners live for the app's lifetime.
    use_effect(move || {
        let mut data = events_data;
        wasm_bindgen_futures::spawn_local(async move {
            let mut rooms_data = data;
            ipc::listen_event("room-list-update", move |snapshot: RoomListSnapshot| {
                // FnMut: mutate the captured store, never move out of the
                // event payload.
                rooms_data.rooms.set(snapshot.rooms.clone());
                let rooms_data = rooms_data;
                wasm_bindgen_futures::spawn_local(async move {
                    let mut data = rooms_data;
                    data.reload_spaces().await;
                });
            })
            .await;
            let mut timeline_data = data;
            ipc::listen_event("timeline-update", move |snapshot: TimelineSnapshot| {
                // The shell emits for the selected room only; a late
                // event from a room the user already left must not
                // overwrite the current timeline.
                let selected = timeline_data.selected_room.read().clone();
                if selected.as_deref() == Some(snapshot.room_id.as_str()) {
                    timeline_data.timeline.set(Some(snapshot));
                }
            })
            .await;
            ipc::listen_event("typing-update", move |update: TypingUpdate| {
                let selected = timeline_data.selected_room.read().clone();
                if selected.as_deref() == Some(update.room_id.as_str()) {
                    timeline_data.typing_names.set(update.names);
                }
            })
            .await;
            let mut thread_data = data;
            ipc::listen_event("thread-update", move |snapshot: ThreadSnapshot| {
                // The shell emits for the open thread only; a late
                // event from a room the user already left must not
                // overwrite the panel. The view drops snapshots whose
                // root no longer matches the open thread.
                let selected = thread_data.selected_room.read().clone();
                if selected.as_deref() == Some(snapshot.room_id.as_str()) {
                    thread_data.thread.set(Some(snapshot));
                }
            })
            .await;
            let mut thread_list_data = data;
            ipc::listen_event("thread-list-update", move |snapshot: ThreadListSnapshot| {
                // A late event from a room the user already left must
                // not overwrite the list.
                let selected = thread_list_data.selected_room.read().clone();
                if selected.as_deref() == Some(snapshot.room_id.as_str()) {
                    thread_list_data.thread_list.set(Some(snapshot));
                }
            })
            .await;
            ipc::listen_event("sync-status", move |status: SyncStatus| {
                data.sync_status.set(status);
            })
            .await;
            ipc::listen_event("session-ended", move |reason: String| {
                // The shell wiped a dead session; land on the login
                // screen with the reason the sync loop gave up.
                session_screen.set(Screen::Login(Some(reason)));
            })
            .await;
            let mut media_data = data;
            ipc::listen_event("media-update", move |update: MediaUpdate| {
                media_data.record_media_update(&update.mxc, update.state);
            })
            .await;
            let mut upload_data = data;
            ipc::listen_event("upload-update", move |update: UploadUpdate| {
                // Progress for a room the user already left is dropped.
                let selected = upload_data.selected_room.read().clone();
                if selected.as_deref() == Some(update.room_id.as_str()) {
                    upload_data.upload.set(Some(update));
                }
            })
            .await;
            let verification_data = data;
            ipc::listen_event(
                "verification-update",
                move |summary: VerificationSummary| {
                    verification_data.record_verification(summary);
                },
            )
            .await;
            let mut security_data = data;
            ipc::listen_event("devices-update", move |_: ()| {
                // The payload carries nothing; the warnings recompute
                // from a fresh device fetch.
                let next = *security_data.security_recheck.read() + 1;
                security_data.security_recheck.set(next);
            })
            .await;
        });
    });

    // Startup: a stored session means the signed-in view; anything else
    // (no session, or a shell that cannot be asked) lands on the login
    // screen.
    use_effect(move || {
        wasm_bindgen_futures::spawn_local(async move {
            let next = match crate::ipc::resume_session().await {
                Ok(Some(session)) => Screen::SignedIn(session),
                _ => Screen::Login(None),
            };
            screen.set(next);
        });
    });

    rsx! {
        link { rel: "stylesheet", href: asset!("/assets/styles.css") }
        match screen.read().cloned() {
            Screen::Loading => rsx! {
                main { class: "shell",
                    h1 { "Taqueti" }
                    p { class: "muted", "Checking for a stored session…" }
                }
            },
            Screen::Login(notice) => rsx! {
                main { class: "shell",
                    h1 { "Taqueti" }
                    if let Some(reason) = notice {
                        p { class: "banner error", "Session ended — {reason}" }
                    }
                    LoginView {
                        on_signed_in: Callback::new(move |session: SessionInfo| {
                            // A fresh session starts from a clean slate.
                            login_data.reset();
                            screen.set(Screen::SignedIn(session))
                        }),
                    }
                }
            },
            Screen::SignedIn(session) => rsx! {
                SignedInView {
                    session,
                    on_signed_out: Callback::new(move |_| screen.set(Screen::Login(None))),
                }
            },
        }
    }
}
