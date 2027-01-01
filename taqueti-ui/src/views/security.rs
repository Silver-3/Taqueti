//! Unverified-session warnings: element's bulk "You have unverified
//! devices" toast and the per-device "New login. Was this you?" toast,
//! gated the way element's device listener gates them — no warnings at
//! all until the account has cross-signing keys, and the bulk toast
//! additionally needs this device trusted and the reminder unsnoozed.
//! Checks run at mount, on device-list changes, and after the sessions
//! dialog closes (trust may have changed there).

use dioxus::prelude::*;

use crate::ipc::{self, SessionDevice};
use crate::store::AppData;

/// What to warn about, recomputed by every check.
#[derive(Clone, PartialEq)]
struct WarningState {
    /// The bulk toast: unverified devices that were there since launch.
    bulk: bool,
    /// Those devices — what the bulk toast's Review and Later act on.
    old_ids: Vec<String>,
    /// Unverified devices that appeared since launch, each with its own
    /// "was this you?" toast.
    new_devices: Vec<SessionDevice>,
}

/// Element snoozes the bulk reminder for a week, in localStorage.
const SNOOZE_KEY: &str = "taqueti_snooze_bulk_unverified";
const SNOOZE_PERIOD_MS: f64 = 7.0 * 24.0 * 60.0 * 60.0 * 1000.0;

/// The warning toasts, stacked in the corner. `on_review` opens the
/// sessions dialog — element's Review and No both lead there.
#[component]
pub fn SecurityWarnings(on_review: Callback) -> Element {
    let data = use_context::<AppData>();
    // Device ids as of the first successful fetch: "old" means it was
    // there when the app started, element's split.
    let devices_at_start = use_signal(|| None::<Vec<String>>);
    // Devices the user waved through during this run.
    let dismissed = use_signal(Vec::<String>::new);
    let warning = use_signal(|| None::<WarningState>);

    // Mount: the first check, which also takes the launch snapshot.
    use_effect(move || {
        wasm_bindgen_futures::spawn_local(async move {
            run_check(devices_at_start, dismissed, warning).await;
        });
    });

    // The sessions dialog's close and device-list changes bump the
    // counter; every bump recomputes from a fresh fetch. The mount run
    // (counter still zero) belongs to the effect above.
    use_effect(move || {
        if *data.security_recheck.read() == 0 {
            return;
        }
        wasm_bindgen_futures::spawn_local(async move {
            run_check(devices_at_start, dismissed, warning).await;
        });
    });

    let Some(state) = warning.read().clone() else {
        return rsx! {};
    };
    if !state.bulk && state.new_devices.is_empty() {
        return rsx! {};
    }

    rsx! {
        div { class: "security-toasts",
            if state.bulk {
                div { class: "security-toast",
                    div { class: "security-toast-text",
                        span { class: "security-toast-title", "You have unverified devices" }
                        span { class: "security-toast-desc", "Review to ensure your account is safe" }
                    }
                    div { class: "dialog-actions",
                        button {
                            onclick: {
                                let old_ids = state.old_ids.clone();
                                move |_| {
                                    dismiss(dismissed, &old_ids);
                                    wasm_bindgen_futures::spawn_local(async move {
                                        run_check(devices_at_start, dismissed, warning).await;
                                    });
                                    on_review.call(());
                                }
                            },
                            "Review"
                        }
                        button {
                            class: "link",
                            onclick: {
                                let old_ids = state.old_ids.clone();
                                move |_| {
                                    dismiss(dismissed, &old_ids);
                                    snooze();
                                    wasm_bindgen_futures::spawn_local(async move {
                                        run_check(devices_at_start, dismissed, warning).await;
                                    });
                                }
                            },
                            "Later"
                        }
                    }
                }
            }
            for device in &state.new_devices {
                div { class: "security-toast",
                    div { class: "security-toast-text",
                        span { class: "security-toast-title", "New login. Was this you?" }
                        span {
                            class: "security-toast-desc",
                            "{device.display_name.as_deref().unwrap_or(device.device_id.as_str())}"
                        }
                    }
                    div { class: "dialog-actions",
                        button {
                            onclick: {
                                let device_id = device.device_id.clone();
                                move |_| {
                                    dismiss(dismissed, std::slice::from_ref(&device_id));
                                    wasm_bindgen_futures::spawn_local(async move {
                                        run_check(devices_at_start, dismissed, warning).await;
                                    });
                                }
                            },
                            "Yes, it was me"
                        }
                        button {
                            class: "link",
                            onclick: {
                                let device_id = device.device_id.clone();
                                move |_| {
                                    dismiss(dismissed, std::slice::from_ref(&device_id));
                                    wasm_bindgen_futures::spawn_local(async move {
                                        run_check(devices_at_start, dismissed, warning).await;
                                    });
                                    on_review.call(());
                                }
                            },
                            "No"
                        }
                    }
                }
            }
        }
    }
}

/// Fetch the devices and the gates, split the unverified ones into old
/// (there at launch) and new (appeared since), and set the warning.
async fn run_check(
    mut devices_at_start: Signal<Option<Vec<String>>>,
    dismissed: Signal<Vec<String>>,
    mut warning: Signal<Option<WarningState>>,
) {
    let Ok(devices) = ipc::list_devices().await else {
        return;
    };
    let Ok(gates) = ipc::security_status().await else {
        return;
    };
    if devices_at_start.read().is_none() {
        devices_at_start.set(Some(devices.iter().map(|d| d.device_id.clone()).collect()));
    }
    let snapshot = devices_at_start.read().clone().unwrap_or_default();
    let dismissed_now = dismissed.read().clone();
    // Until cross-signing is ready there is nothing to verify devices
    // against, and element shows no warnings at all.
    let (old_ids, new_devices) = if gates.cross_signing_ready {
        let unverified: Vec<SessionDevice> = devices
            .iter()
            .filter(|device| {
                !device.is_current
                    && device.is_verified != Some(true)
                    && !dismissed_now.contains(&device.device_id)
            })
            .cloned()
            .collect();
        (
            unverified
                .iter()
                .filter(|device| snapshot.contains(&device.device_id))
                .map(|device| device.device_id.clone())
                .collect(),
            unverified
                .iter()
                .filter(|device| !snapshot.contains(&device.device_id))
                .cloned()
                .collect(),
        )
    } else {
        (Vec::new(), Vec::new())
    };
    // The bulk warning stays quiet while this device is itself
    // untrusted — and while the reminder is snoozed.
    let bulk = !old_ids.is_empty() && gates.current_device_trusted && !snoozed();
    warning.set(Some(WarningState {
        bulk,
        old_ids,
        new_devices,
    }));
}

/// Wave devices through: they stop warning for this run.
fn dismiss(mut dismissed: Signal<Vec<String>>, device_ids: &[String]) {
    dismissed.write().extend(device_ids.iter().cloned());
}

/// Whether the bulk reminder is snoozed — element's week-long
/// localStorage stamp.
fn snoozed() -> bool {
    let Some(storage) = local_storage() else {
        return false;
    };
    let Ok(Some(stamped)) = storage.get_item(SNOOZE_KEY) else {
        return false;
    };
    stamped
        .parse::<f64>()
        .map(|ts| ts + SNOOZE_PERIOD_MS > js_sys::Date::now())
        .unwrap_or(false)
}

fn snooze() {
    if let Some(storage) = local_storage() {
        let _ = storage.set_item(SNOOZE_KEY, &js_sys::Date::now().to_string());
    }
}

fn local_storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok().flatten()
}
