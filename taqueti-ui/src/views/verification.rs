//! SAS (emoji-and-decimal) verification UI: the comparison dialog and the
//! incoming-request banner. The copy and the phase flow mirror
//! element-web's verification dialogs; the shell drives the state through
//! `verification-update` events.

use dioxus::prelude::*;

use crate::ipc::{self, VerificationPhase};
use crate::store::AppData;

/// The SAS comparison dialog for the flow in [`AppData::open_verification`].
/// The signed-in view renders it whenever a flow is open; every action runs
/// through [`run_verification`], which reads the flow id from that same
/// signal, so the handlers only ever pass `Copy` state.
#[component]
pub fn VerificationDialog() -> Element {
    let data = use_context::<AppData>();
    let busy = use_signal(|| false);
    let error = use_signal(|| None::<String>);

    let open_id = data.open_verification.read().clone();
    let flow = open_id.as_deref().and_then(|id| {
        data.verifications
            .read()
            .iter()
            .find(|candidate| candidate.flow_id == id)
            .cloned()
    });

    // Concluded flows stay in the mirror while the dialog shows them, so
    // this is only reached if the flow was pruned out from under us.
    let Some(flow) = flow else {
        return rsx! {};
    };

    let is_self = flow.is_self_verification;
    let phase = flow.phase;
    let other_user = flow.other_user_id.clone();
    let device_id = flow.device_id.clone();
    let emojis = flow.emojis.clone();
    let decimals = flow.decimals;
    // Owned before the rsx: interpolated text must not borrow a local the
    // template only holds for the duration of one expression.
    let cancel_text = match flow.cancel_reason.as_deref() {
        Some(reason) => reason.to_string(),
        None => cancelled_text().to_string(),
    };
    let busy_now = *busy.read();
    let error_now = error.read().clone();

    rsx! {
        div {
            class: "overlay",
            div {
                class: "dialog verification-dialog",
                h2 { "{dialog_title(phase, is_self)}" }

                if let Some(message) = &error_now {
                    p { class: "error", "{message}" }
                }

                match phase {
                    VerificationPhase::WaitingForAcceptance => rsx! {
                        p { class: "muted", "{waiting_text(is_self, device_id.as_deref())}" }
                        div { class: "dialog-actions",
                            button {
                                class: "link",
                                disabled: busy_now,
                                onclick: move |_| {
                                    run_verification(data, busy, error, true, |flow_id| {
                                        async move { ipc::decline_verification(&flow_id).await }
                                    });
                                },
                                "Cancel"
                            }
                        }
                    },
                    VerificationPhase::AwaitingDecision => rsx! {
                        p { class: "muted", "{request_text(is_self, &other_user, device_id.as_deref())}" }
                        div { class: "dialog-actions",
                            button {
                                disabled: busy_now,
                                onclick: move |_| {
                                    run_verification(data, busy, error, false, |flow_id| {
                                        async move { ipc::accept_verification(&flow_id).await }
                                    });
                                },
                                if is_self { "Start Verification" } else { "Verify User" }
                            }
                            button {
                                class: "link",
                                disabled: busy_now,
                                onclick: move |_| {
                                    run_verification(data, busy, error, true, |flow_id| {
                                        async move { ipc::decline_verification(&flow_id).await }
                                    });
                                },
                                "Ignore"
                            }
                        }
                    },
                    VerificationPhase::Ready => rsx! {
                        p { class: "muted", "Verify by comparing unique emoji." }
                        div { class: "dialog-actions",
                            button {
                                disabled: busy_now,
                                onclick: move |_| {
                                    run_verification(data, busy, error, false, |flow_id| {
                                        async move { ipc::start_sas(&flow_id).await }
                                    });
                                },
                                "Verify by emoji"
                            }
                            button {
                                class: "link",
                                disabled: busy_now,
                                onclick: move |_| {
                                    run_verification(data, busy, error, true, |flow_id| {
                                        async move { ipc::decline_verification(&flow_id).await }
                                    });
                                },
                                "Cancel"
                            }
                        }
                    },
                    VerificationPhase::SasPending => rsx! {
                        p { class: "muted", "Preparing the comparison…" }
                    },
                    VerificationPhase::Compare => rsx! {
                        p { class: "muted", "{compare_caption(is_self)}" }
                        if let Some(emojis) = &emojis {
                            div { class: "sas-emojis",
                                for emoji in emojis {
                                    div { key: "{emoji.description}", class: "sas-emoji",
                                        span { class: "sas-emoji-symbol", "{emoji.symbol}" }
                                        span { class: "sas-emoji-name muted", "{emoji.description}" }
                                    }
                                }
                            }
                        }
                        if let Some(decimals) = decimals {
                            p { class: "muted", "{decimal_caption(is_self)}" }
                            div { class: "sas-decimals",
                                for number in decimals {
                                    span { key: "{number}", "{number}" }
                                }
                            }
                        }
                        div { class: "dialog-actions",
                            button {
                                disabled: busy_now,
                                onclick: move |_| {
                                    run_verification(data, busy, error, false, |flow_id| {
                                        async move { ipc::confirm_sas(&flow_id).await }
                                    });
                                },
                                "They match"
                            }
                            button {
                                class: "danger",
                                disabled: busy_now,
                                onclick: move |_| {
                                    run_verification(data, busy, error, false, |flow_id| {
                                        async move { ipc::mismatch_sas(&flow_id).await }
                                    });
                                },
                                "They don't match"
                            }
                        }
                    },
                    VerificationPhase::AwaitingPartner => rsx! {
                        p { class: "muted", "{waiting_text(is_self, device_id.as_deref())}" }
                        div { class: "dialog-actions",
                            button {
                                class: "link",
                                disabled: busy_now,
                                onclick: move |_| {
                                    run_verification(data, busy, error, true, |flow_id| {
                                        async move { ipc::cancel_sas(&flow_id).await }
                                    });
                                },
                                "Cancel"
                            }
                        }
                    },
                    VerificationPhase::Verified => rsx! {
                        p { "{verified_description(is_self)}" }
                        div { class: "dialog-actions",
                            button {
                                onclick: move |_| data.close_verification(),
                                "Got it"
                            }
                        }
                    },
                    VerificationPhase::Cancelled => rsx! {
                        p { "{cancel_text}" }
                        div { class: "dialog-actions",
                            button {
                                onclick: move |_| data.close_verification(),
                                "OK"
                            }
                        }
                    },
                }
            }
        }
    }
}

/// The banner shown when another device (or user) requests verification and
/// no dialog is open for it yet. Its handlers recompute the target flow id
/// from the store at click time, so they only capture `Copy` state.
#[component]
pub fn IncomingVerificationBanner() -> Element {
    let data = use_context::<AppData>();
    let busy = use_signal(|| false);

    let incoming = incoming_flow(&data);
    let Some(flow) = incoming else {
        return rsx! {};
    };

    let is_self = flow.is_self_verification;
    let other_user = flow.other_user_id.clone();
    let device_id = flow.device_id.clone();
    let busy_now = *busy.read();

    rsx! {
        div { class: "verify-banner",
            span { "{request_text(is_self, &other_user, device_id.as_deref())}" }
            div { class: "dialog-actions",
                button {
                    disabled: busy_now,
                    onclick: move |_| {
                        if let Some(flow_id) = incoming_flow_id(&data) {
                            run_banner_verification(data, busy, flow_id, false, |flow_id| {
                                async move { ipc::accept_verification(&flow_id).await }
                            });
                        }
                    },
                    if is_self { "Start Verification" } else { "Verify User" }
                }
                button {
                    class: "link",
                    disabled: busy_now,
                    onclick: move |_| {
                        if let Some(flow_id) = incoming_flow_id(&data) {
                            run_banner_verification(data, busy, flow_id, true, |flow_id| {
                                async move { ipc::decline_verification(&flow_id).await }
                            });
                        }
                    },
                    "Ignore"
                }
            }
        }
    }
}

/// The first incoming request no dialog has open, if any.
fn incoming_flow(data: &AppData) -> Option<crate::ipc::VerificationSummary> {
    let open_id = data.open_verification.read().clone();
    data.verifications
        .read()
        .iter()
        .find(|flow| {
            !flow.we_started
                && flow.phase == VerificationPhase::AwaitingDecision
                && open_id.as_deref() != Some(flow.flow_id.as_str())
        })
        .cloned()
}

/// The id of the flow the banner is acting on, read at click time so the
/// handlers stay `Copy`.
fn incoming_flow_id(data: &AppData) -> Option<String> {
    incoming_flow(data).map(|flow| flow.flow_id)
}

/// Run one verification action against the flow the dialog has open. The
/// flow id comes from [`AppData::open_verification`], so callers only pass
/// `Copy` state. `close_after` decides whether a successful action also
/// closes the dialog (declining/cancelling do; advancing the SAS does not).
fn run_verification<F, Fut>(
    data: AppData,
    mut busy: Signal<bool>,
    mut error: Signal<Option<String>>,
    close_after: bool,
    action: F,
) where
    F: FnOnce(String) -> Fut + 'static,
    Fut: std::future::Future<Output = Result<(), String>> + 'static,
{
    if *busy.read() {
        return;
    }
    let Some(flow_id) = data.open_verification.read().clone() else {
        return;
    };
    busy.set(true);
    error.set(None);
    wasm_bindgen_futures::spawn_local(async move {
        match action(flow_id).await {
            Ok(()) => {
                if close_after {
                    data.close_verification();
                }
            }
            Err(message) => error.set(Some(message)),
        }
        busy.set(false);
    });
}

/// The banner's variant: it acts on a flow that is not open yet. Accepting
/// opens the dialog for it; ignoring declines and drops the flow so the
/// banner does not linger.
fn run_banner_verification<F, Fut>(
    data: AppData,
    mut busy: Signal<bool>,
    flow_id: String,
    ignore: bool,
    action: F,
) where
    F: FnOnce(String) -> Fut + 'static,
    Fut: std::future::Future<Output = Result<(), String>> + 'static,
{
    if *busy.read() {
        return;
    }
    busy.set(true);
    wasm_bindgen_futures::spawn_local(async move {
        let accepted = action(flow_id.clone()).await.is_ok();
        if ignore {
            data.drop_verification(&flow_id);
        } else if accepted {
            data.show_verification(flow_id);
        }
        busy.set(false);
    });
}

/// The dialog's heading: element splits self-verification ("Compare emojis")
/// from user verification ("Verification Request").
fn dialog_title(phase: VerificationPhase, is_self: bool) -> &'static str {
    match phase {
        VerificationPhase::Verified if is_self => "Device verified",
        VerificationPhase::Verified => "Verified!",
        VerificationPhase::Cancelled => "Verification failed",
        _ if is_self => "Compare emojis",
        _ => "Verification Request",
    }
}

/// The waiting line, with the target device when it is known.
fn waiting_text(is_self: bool, device_id: Option<&str>) -> String {
    if !is_self {
        return "Waiting for the other party to verify…".to_string();
    }
    match device_id {
        Some(device_id) => {
            format!("Waiting for you to verify on your other device, {device_id}…")
        }
        None => "Waiting for you to verify on your other device…".to_string(),
    }
}

/// The incoming request's one-line description.
fn request_text(is_self: bool, other_user: &str, device_id: Option<&str>) -> String {
    if is_self {
        match device_id {
            Some(device_id) => format!("{device_id} wants to verify this session"),
            None => "Another session wants to verify this one".to_string(),
        }
    } else {
        format!("{other_user} wants to verify you")
    }
}

fn compare_caption(is_self: bool) -> &'static str {
    if is_self {
        "Confirm that the emojis below match those shown on your other device."
    } else {
        "Verify this user by confirming the following emoji appear on their screen."
    }
}

fn decimal_caption(is_self: bool) -> &'static str {
    if is_self {
        "Verify this device by confirming the following number appears on its screen."
    } else {
        "Verify this user by confirming the following number appears on their screen."
    }
}

fn verified_description(is_self: bool) -> &'static str {
    if is_self {
        "Now you can read or send messages securely, and anyone you chat with can also trust this device."
    } else {
        "You've successfully verified this user."
    }
}

fn cancelled_text() -> &'static str {
    "Either the request timed out, the request was denied, or there was a verification mismatch."
}
