//! The login screen: name a homeserver, then sign in the way it offers —
//! SSO or password — mirroring element-web's login flow.

use dioxus::prelude::*;

use crate::ipc::{self, HomeserverInfo, SessionInfo};

#[component]
pub fn LoginView(on_signed_in: Callback<SessionInfo>) -> Element {
    let mut server = use_signal(String::new);
    // The resolved server and its flows, once probing succeeded.
    let mut resolved = use_signal(|| None::<HomeserverInfo>);
    // The resolved URL on its own, so login handlers capture a Copy
    // signal instead of moving the String around.
    let homeserver_url = use_signal(String::new);
    let mut user = use_signal(String::new);
    let mut password = use_signal(String::new);
    let mut busy = use_signal(|| false);
    let mut error = use_signal(|| None::<String>);

    let server_value = server.read().to_string();
    let user_value = user.read().to_string();
    let password_value = password.read().to_string();
    let busy_now = *busy.read();
    let error_now = error.read().cloned();

    rsx! {
        section { class: "login",
            match resolved.read().cloned() {
                // Step one: which homeserver?
                None => rsx! {
                    p { class: "lead", "Sign in to your homeserver" }
                    input {
                        class: "text",
                        r#type: "text",
                        placeholder: "matrix.org",
                        value: "{server_value}",
                        oninput: move |evt| server.set(evt.data.value()),
                    }
                    button {
                        class: "primary",
                        disabled: busy_now,
                        onclick: move |_| {
                            if *busy.read() {
                                return;
                            }
                            let server = server.read().trim().to_string();
                            wasm_bindgen_futures::spawn_local(probe(
                                server,
                                resolved,
                                homeserver_url,
                                error,
                                busy,
                            ));
                        },
                        if busy_now { "Checking…" } else { "Continue" }
                    }
                },
                // Step two: sign in the way the server offers.
                Some(info) => rsx! {
                    p { class: "lead", "Sign in to {info.homeserver_url}" }

                    if let Some(sso) = info.flows.sso.as_ref() {
                        if sso.identity_providers.is_empty() {
                            button {
                                class: "primary",
                                disabled: busy_now,
                                onclick: move |_| {
                                    if *busy.read() {
                                        return;
                                    }
                                    let url = homeserver_url.read().to_string();
                                    wasm_bindgen_futures::spawn_local(async move {
                                        busy.set(true);
                                        error.set(None);
                                        match ipc::login_sso(&url, None).await {
                                            Ok(session) => on_signed_in.call(session),
                                            Err(message) => {
                                                error.set(Some(message));
                                                busy.set(false);
                                            }
                                        }
                                    });
                                },
                                if busy_now { "Signing in…" } else { "Sign in with SSO" }
                            }
                        }
                        for idp in sso.identity_providers.clone() {
                            button {
                                key: "{idp.id}",
                                class: "primary",
                                disabled: busy_now,
                                onclick: move |_| {
                                    if *busy.read() {
                                        return;
                                    }
                                    let url = homeserver_url.read().to_string();
                                    let idp_id = idp.id.clone();
                                    wasm_bindgen_futures::spawn_local(async move {
                                        busy.set(true);
                                        error.set(None);
                                        match ipc::login_sso(&url, Some(&idp_id)).await {
                                            Ok(session) => on_signed_in.call(session),
                                            Err(message) => {
                                                error.set(Some(message));
                                                busy.set(false);
                                            }
                                        }
                                    });
                                },
                                "Sign in with {idp.name}"
                            }
                        }
                    }

                    if info.flows.password {
                        div { class: "password",
                            if info.flows.sso.is_some() {
                                p { class: "muted", "Or sign in with your password" }
                            }
                            input {
                                class: "text",
                                r#type: "text",
                                placeholder: "Username or user ID",
                                value: "{user_value}",
                                oninput: move |evt| user.set(evt.data.value()),
                            }
                            input {
                                class: "text",
                                r#type: "password",
                                placeholder: "Password",
                                value: "{password_value}",
                                oninput: move |evt| password.set(evt.data.value()),
                            }
                            button {
                                class: "primary",
                                disabled: busy_now,
                                onclick: move |_| {
                                    if *busy.read() {
                                        return;
                                    }
                                    let url = homeserver_url.read().to_string();
                                    let user = user.read().to_string();
                                    let password = password.read().to_string();
                                    wasm_bindgen_futures::spawn_local(async move {
                                        busy.set(true);
                                        error.set(None);
                                        match ipc::login_password(&url, &user, &password).await {
                                            Ok(session) => on_signed_in.call(session),
                                            Err(message) => {
                                                error.set(Some(message));
                                                busy.set(false);
                                            }
                                        }
                                    });
                                },
                                if busy_now { "Signing in…" } else { "Sign in" }
                            }
                        }
                    }

                    button {
                        class: "link",
                        onclick: move |_| {
                            resolved.set(None);
                            error.set(None);
                        },
                        "Use a different server"
                    }
                }
            }
            if let Some(message) = error_now {
                p { class: "error", "{message}" }
            }
        }
    }
}

/// Ask the shell which login flows the typed server offers.
async fn probe(
    server: String,
    mut resolved: Signal<Option<HomeserverInfo>>,
    mut homeserver_url: Signal<String>,
    mut error: Signal<Option<String>>,
    mut busy: Signal<bool>,
) {
    busy.set(true);
    error.set(None);
    match ipc::probe_homeserver(&server).await {
        Ok(info) => {
            homeserver_url.set(info.homeserver_url.clone());
            resolved.set(Some(info));
        }
        Err(message) => error.set(Some(message)),
    }
    busy.set(false);
}
