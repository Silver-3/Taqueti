//! The signed-in view — phase 3's stand-in for the full app: who you are,
//! the sessions you are signed in on, and the ways out.

use std::time::UNIX_EPOCH;

use dioxus::prelude::*;

use crate::ipc::{self, SessionDevice, SessionInfo};

#[component]
pub fn SignedInView(session: SessionInfo, on_signed_out: Callback) -> Element {
    let devices = use_signal(Vec::<SessionDevice>::new);
    let devices_error = use_signal(|| None::<String>);
    // The device whose sign-out is being confirmed, if any.
    let mut confirming = use_signal(|| None::<String>);
    let mut confirm_password = use_signal(String::new);
    let mut confirm_logout = use_signal(|| false);
    let mut busy = use_signal(|| false);
    let mut error = use_signal(|| None::<String>);

    // Load the session list on mount.
    use_effect(move || {
        wasm_bindgen_futures::spawn_local(load_devices(devices, devices_error));
    });

    let devices_now = devices.read().cloned();
    let devices_error_now = devices_error.read().cloned();
    let confirming_now = confirming.read().cloned();
    let confirm_password_value = confirm_password.read().to_string();
    let busy_now = *busy.read();
    let error_now = error.read().cloned();

    rsx! {
        section { class: "sessions",
            p { class: "lead", "Signed in as {session.user_id}" }
            p { class: "muted",
                "{session.homeserver_url} · this device: {session.device_id}"
            }

            h2 { "Sessions" }
            if let Some(message) = &devices_error_now {
                p { class: "error", "{message}" }
            }
            if devices_now.is_empty() && devices_error_now.is_none() {
                p { class: "muted", "Loading sessions…" }
            }
            for device in devices_now {
                div { key: "{device.device_id}", class: "device",
                    div { class: "device-main",
                        span { class: "device-name",
                            {
                                device.display_name.clone()
                                    .unwrap_or(device.device_id.clone())
                            }
                        }
                        if device.is_current {
                            span { class: "badge", "This device" }
                        }
                    }
                    span { class: "device-meta", "{last_seen_text(&device)}" }
                    if !device.is_current {
                        button {
                            class: "link danger",
                            onclick: move |_| {
                                let device_id = device.device_id.clone();
                                confirming.set(Some(device_id));
                                confirm_password.set(String::new());
                                error.set(None);
                            },
                            "Sign out"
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

            div { class: "logout",
                if *confirm_logout.read() {
                    p { "Sign out of Taqueti? This device's local data will be wiped." }
                    button {
                        class: "danger",
                        disabled: busy_now,
                        onclick: move |_| {
                            if *busy.read() {
                                return;
                            }
                            busy.set(true);
                            error.set(None);
                            wasm_bindgen_futures::spawn_local(async move {
                                match ipc::logout().await {
                                    // The shell wiped everything; the app
                                    // goes back to the login screen.
                                    Ok(()) => on_signed_out.call(()),
                                    Err(message) => {
                                        error.set(Some(message));
                                        busy.set(false);
                                    }
                                }
                            });
                        },
                        "Sign out"
                    }
                    button {
                        class: "link",
                        onclick: move |_| confirm_logout.set(false),
                        "Cancel"
                    }
                } else {
                    button {
                        class: "link danger",
                        onclick: move |_| confirm_logout.set(true),
                        "Sign out of Taqueti"
                    }
                }
            }
            if let Some(message) = &error_now {
                p { class: "error", "{message}" }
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
