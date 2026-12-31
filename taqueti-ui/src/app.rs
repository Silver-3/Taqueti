#![allow(non_snake_case)]

use dioxus::prelude::*;

use crate::ipc::SessionInfo;
use crate::views::login::LoginView;
use crate::views::sessions::SignedInView;

/// What the shell shows: bootstrapping, the login screen, or the
/// signed-in view (phase 3's stand-in for the full app).
#[derive(Clone)]
enum Screen {
    Loading,
    Login,
    SignedIn(SessionInfo),
}

pub fn App() -> Element {
    let mut screen = use_signal(|| Screen::Loading);

    // Startup: a stored session means the signed-in view; anything else
    // (no session, or a shell that cannot be asked) lands on the login
    // screen.
    use_effect(move || {
        wasm_bindgen_futures::spawn_local(async move {
            let next = match crate::ipc::resume_session().await {
                Ok(Some(session)) => Screen::SignedIn(session),
                _ => Screen::Login,
            };
            screen.set(next);
        });
    });

    rsx! {
        link { rel: "stylesheet", href: asset!("/assets/styles.css") }
        main {
            class: "shell",
            h1 { "Taqueti" }
            {
                match screen.read().cloned() {
                    Screen::Loading => rsx! {
                        p { class: "muted", "Checking for a stored session…" }
                    },
                    Screen::Login => rsx! {
                        LoginView {
                            on_signed_in: Callback::new(move |session: SessionInfo| {
                                screen.set(Screen::SignedIn(session))
                            }),
                        }
                    },
                    Screen::SignedIn(session) => rsx! {
                        SignedInView {
                            session,
                            on_signed_out: Callback::new(move |_| screen.set(Screen::Login)),
                        }
                    },
                }
            }
        }
    }
}
