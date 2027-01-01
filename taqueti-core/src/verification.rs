//! Interactive verification — the emoji-and-decimal comparison that proves
//! two devices belong to the same account (or that two accounts trust each
//! other), the SAS half of element-web's session verification.
//!
//! matrix-sdk keeps pending verification requests in an in-memory map with
//! no public enumeration, so this module tracks flows itself: a to-device
//! event handler registers every incoming request as it arrives, and one
//! task per flow forwards its state changes to a sink — the shell emits
//! those to the UI, the way element-web turns `VerificationRequestReceived`
//! into a toast and the SAS states into dialog phases.
//!
//! The short-auth-string comparison itself is two-sided: both devices derive
//! the same emoji/decimal list from the exchanged keys, and the user reads
//! them out loud. Once both sides confirm, the SDK marks the device verified
//! on its own — nothing here needs to set trust.

use std::collections::HashMap;

use futures_util::StreamExt;
use matrix_sdk::{
    Client,
    encryption::verification::{
        CancelInfo, SasState, SasVerification, Verification, VerificationRequest,
        VerificationRequestState,
    },
};
use ruma::{
    DeviceId, UserId,
    events::key::verification::{
        VerificationMethod, request::ToDeviceKeyVerificationRequestEvent,
        start::ToDeviceKeyVerificationStartEvent,
    },
};
use serde::Serialize;
use thiserror::Error;

/// The stage a verification flow is at, flattened for the UI: element-web
/// derives its dialog phases from the request and SAS states the same way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationPhase {
    /// We sent the request; waiting for the other device to accept it.
    WaitingForAcceptance,
    /// The other device sent a request; waiting for us to accept or decline.
    AwaitingDecision,
    /// Both sides accepted the request; the comparison can start.
    Ready,
    /// The SAS flow is being negotiated; the comparison is not shown yet.
    SasPending,
    /// The short auth string is ready — compare it with the other device.
    Compare,
    /// We confirmed the comparison; waiting for the other device to agree.
    AwaitingPartner,
    /// The verification concluded successfully.
    Verified,
    /// Either side cancelled.
    Cancelled,
}

/// One emoji of the short auth string, as the spec's table describes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SasEmojiEntry {
    pub symbol: String,
    pub description: String,
}

/// What a verification stage contributes to a summary: the phase, the short
/// auth string once keys are exchanged, and any cancellation reason.
type StageInfo = (
    VerificationPhase,
    Option<Vec<SasEmojiEntry>>,
    Option<[u16; 3]>,
    Option<String>,
);

/// Everything the UI needs about one verification flow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VerificationSummary {
    pub flow_id: String,
    pub other_user_id: String,
    /// The device on the other side, when it is known.
    pub device_id: Option<String>,
    pub phase: VerificationPhase,
    pub we_started: bool,
    /// Verifying another device of our own account.
    pub is_self_verification: bool,
    /// The short auth string, once both sides have exchanged keys.
    pub emojis: Option<Vec<SasEmojiEntry>>,
    pub decimals: Option<[u16; 3]>,
    /// Why the flow was cancelled, if it was.
    pub cancel_reason: Option<String>,
}

/// The verification flows a client is part of, keyed by flow id.
///
/// Flows live here from the moment a request arrives (or we send one) until
/// they conclude — the final summary is emitted, then the flow leaves the
/// registry, so the list only ever shows what is still going on.
pub struct VerificationHub {
    sink: std::sync::Arc<dyn Fn(VerificationSummary) + Send + Sync>,
    flows: std::sync::Mutex<HashMap<String, TrackedFlow>>,
}

struct TrackedFlow {
    request: Option<VerificationRequest>,
    sas: Option<SasVerification>,
    other_user_id: String,
    device_id: Option<String>,
}

impl VerificationHub {
    /// Build a hub that reports every flow update to `sink`.
    pub fn new(sink: impl Fn(VerificationSummary) + Send + Sync + 'static) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            sink: std::sync::Arc::new(sink),
            flows: std::sync::Mutex::new(HashMap::new()),
        })
    }

    /// Start tracking the client's verification flows. Incoming requests and
    /// SAS verifications that arrive over to-device messaging are registered
    /// here, and their state changes are forwarded to the sink. Register
    /// once per client, before syncing starts — the requests themselves live
    /// only in the SDK's memory, so a restart forgets unfinished flows the
    /// same way element-web's toasts vanish.
    pub fn attach(self: &std::sync::Arc<Self>, client: &Client) {
        {
            let handler_client = client.clone();
            let hub = std::sync::Arc::clone(self);
            client.add_event_handler(move |ev: ToDeviceKeyVerificationRequestEvent| {
                let client = handler_client.clone();
                let hub = std::sync::Arc::clone(&hub);
                async move {
                    // The SDK has already processed the event by now, so the
                    // request object exists — unless the sender's device is
                    // unknown to the crypto store or the timestamp is out of
                    // window, in which case there is nothing to track.
                    let flow_id = ev.content.transaction_id.to_string();
                    if let Some(request) = client
                        .encryption()
                        .get_verification_request(&ev.sender, flow_id.as_str())
                        .await
                    {
                        hub.track_request(
                            flow_id,
                            request,
                            ev.sender.to_string(),
                            Some(ev.content.from_device.to_string()),
                        );
                    }
                }
            });
        }

        // A bare SAS start without a prior request (the deprecated direct
        // start) creates the verification itself rather than a request.
        {
            let handler_client = client.clone();
            let hub = std::sync::Arc::clone(self);
            client.add_event_handler(move |ev: ToDeviceKeyVerificationStartEvent| {
                let client = handler_client.clone();
                let hub = std::sync::Arc::clone(&hub);
                async move {
                    let flow_id = ev.content.transaction_id.to_string();
                    if let Some(Verification::SasV1(sas)) = client
                        .encryption()
                        .get_verification(&ev.sender, flow_id.as_str())
                        .await
                    {
                        hub.track_sas(flow_id, sas, ev.sender.to_string(), None);
                    }
                }
            });
        }
    }

    /// The current snapshot of one flow, if it is still tracked.
    pub fn summary(&self, flow_id: &str) -> Option<VerificationSummary> {
        let flows = self.flows.lock().unwrap();
        let flow = flows.get(flow_id)?;
        Some(self.describe(flow_id, flow))
    }

    /// Every flow still going on.
    pub fn list(&self) -> Vec<VerificationSummary> {
        let flows = self.flows.lock().unwrap();
        flows
            .iter()
            .map(|(flow_id, flow)| self.describe(flow_id, flow))
            .collect()
    }

    /// Forget every flow without reporting them — the client they belong
    /// to is going away (logout), and the next sign-in starts clean.
    pub fn reset(&self) {
        self.flows.lock().unwrap().clear();
    }

    fn request(&self, flow_id: &str) -> Option<VerificationRequest> {
        let flows = self.flows.lock().unwrap();
        flows.get(flow_id)?.request.clone()
    }

    fn sas(&self, flow_id: &str) -> Option<SasVerification> {
        let flows = self.flows.lock().unwrap();
        flows.get(flow_id)?.sas.clone()
    }

    /// Register a request that arrived over to-device messaging.
    fn track_request(
        self: &std::sync::Arc<Self>,
        flow_id: String,
        request: VerificationRequest,
        other_user_id: String,
        device_id: Option<String>,
    ) {
        {
            let mut flows = self.flows.lock().unwrap();
            // The same request can surface more than once; it is tracked once.
            if flows.contains_key(&flow_id) {
                return;
            }
            flows.insert(
                flow_id.clone(),
                TrackedFlow {
                    request: Some(request.clone()),
                    sas: None,
                    other_user_id,
                    device_id,
                },
            );
        }
        self.emit(&flow_id);
        // Subscribe before spawning: the subscriber only reports updates
        // after it subscribed, so an update landing before the task's first
        // poll would otherwise be missed for good.
        let mut states = request.changes();
        let hub = std::sync::Arc::clone(self);
        tokio::spawn(async move {
            while let Some(state) = states.next().await {
                match state {
                    VerificationRequestState::Transitioned { verification } => {
                        // Only SAS is in scope; a QR transition simply stops
                        // the tracking here.
                        if let Some(sas) = verification.sas() {
                            hub.set_sas(&flow_id, sas);
                        }
                        return;
                    }
                    VerificationRequestState::Done | VerificationRequestState::Cancelled(_) => {
                        hub.emit(&flow_id);
                        return;
                    }
                    _ => hub.emit(&flow_id),
                }
            }
            hub.emit(&flow_id);
        });
    }

    /// Register a SAS verification that arrived without a prior request.
    fn track_sas(
        self: &std::sync::Arc<Self>,
        flow_id: String,
        sas: SasVerification,
        other_user_id: String,
        device_id: Option<String>,
    ) {
        {
            let mut flows = self.flows.lock().unwrap();
            if flows.contains_key(&flow_id) {
                return;
            }
            flows.insert(
                flow_id.clone(),
                TrackedFlow {
                    request: None,
                    sas: Some(sas.clone()),
                    other_user_id,
                    device_id,
                },
            );
        }
        self.emit(&flow_id);
        let mut states = sas.changes();
        let hub = std::sync::Arc::clone(self);
        tokio::spawn(async move {
            while let Some(state) = states.next().await {
                match state {
                    SasState::Done { .. } | SasState::Cancelled(_) => {
                        hub.emit(&flow_id);
                        return;
                    }
                    _ => hub.emit(&flow_id),
                }
            }
            hub.emit(&flow_id);
        });
    }

    /// Attach the SAS object a request transitioned into, report the new
    /// stage, and keep tracking it. Called by the request forwarder.
    fn set_sas(self: &std::sync::Arc<Self>, flow_id: &str, sas: SasVerification) {
        if let Some(flow) = self.flows.lock().unwrap().get_mut(flow_id) {
            flow.sas = Some(sas.clone());
        }
        // The SAS may already be past its first stage by now — snapshot the
        // current state instead of waiting for the next update.
        self.emit(flow_id);
        let flow_id = flow_id.to_string();
        let mut states = sas.changes();
        let hub = std::sync::Arc::clone(self);
        tokio::spawn(async move {
            while let Some(state) = states.next().await {
                match state {
                    SasState::Done { .. } | SasState::Cancelled(_) => {
                        hub.emit(&flow_id);
                        return;
                    }
                    _ => hub.emit(&flow_id),
                }
            }
            hub.emit(&flow_id);
        });
    }

    /// Snapshot the flow and hand it to the sink; drop the flow once it has
    /// concluded, so the list only shows live verifications.
    fn emit(self: &std::sync::Arc<Self>, flow_id: &str) {
        let (summary, concluded) = {
            let flows = self.flows.lock().unwrap();
            let Some(flow) = flows.get(flow_id) else {
                return;
            };
            let summary = self.describe(flow_id, flow);
            let concluded = matches!(
                summary.phase,
                VerificationPhase::Verified | VerificationPhase::Cancelled
            );
            (summary, concluded)
        };
        if concluded {
            self.flows.lock().unwrap().remove(flow_id);
        }
        (self.sink)(summary);
    }

    fn describe(&self, flow_id: &str, flow: &TrackedFlow) -> VerificationSummary {
        let (phase, emojis, decimals, cancel_reason) = if let Some(sas) = &flow.sas {
            sas_stage(sas.state())
        } else if let Some(request) = &flow.request {
            request_stage(request.state())
        } else {
            (VerificationPhase::SasPending, None, None, None)
        };

        let (we_started, is_self_verification) = match (&flow.sas, &flow.request) {
            (Some(sas), _) => (sas.we_started(), sas.is_self_verification()),
            (None, Some(request)) => (request.we_started(), request.is_self_verification()),
            (None, None) => (false, false),
        };

        VerificationSummary {
            flow_id: flow_id.to_string(),
            other_user_id: flow.other_user_id.clone(),
            device_id: flow.device_id.clone(),
            phase,
            we_started,
            is_self_verification,
            emojis,
            decimals,
            cancel_reason,
        }
    }
}

/// Start SAS verification with one of the account's devices — element-web's
/// "verify this session" from the devices list. Only the SAS method is
/// offered; QR verification is a later step.
pub async fn start_verification(
    client: &Client,
    hub: &std::sync::Arc<VerificationHub>,
    user_id: &UserId,
    device_id: &DeviceId,
) -> Result<VerificationSummary, VerificationError> {
    let device = client
        .encryption()
        .get_device(user_id, device_id)
        .await
        .map_err(|source| VerificationError::Server(source.to_string()))?
        .ok_or(VerificationError::UnknownDevice)?;

    let request = device
        .request_verification_with_methods(vec![VerificationMethod::SasV1])
        .await
        .map_err(|error| VerificationError::from_sdk(&error))?;

    let flow_id = request.flow_id().to_string();
    hub.track_request(
        flow_id.clone(),
        request,
        user_id.to_string(),
        Some(device_id.to_string()),
    );
    hub.summary(&flow_id).ok_or(VerificationError::UnknownFlow)
}

/// Accept an incoming verification request.
pub async fn accept_request(hub: &VerificationHub, flow_id: &str) -> Result<(), VerificationError> {
    let request = hub.request(flow_id).ok_or(VerificationError::UnknownFlow)?;
    request
        .accept()
        .await
        .map_err(|error| VerificationError::from_sdk(&error))
}

/// Decline an incoming verification request.
pub async fn decline_request(
    hub: &VerificationHub,
    flow_id: &str,
) -> Result<(), VerificationError> {
    let request = hub.request(flow_id).ok_or(VerificationError::UnknownFlow)?;
    request
        .cancel()
        .await
        .map_err(|error| VerificationError::from_sdk(&error))
}

/// Start the SAS comparison once both sides are ready.
pub async fn start_sas(hub: &VerificationHub, flow_id: &str) -> Result<(), VerificationError> {
    let request = hub.request(flow_id).ok_or(VerificationError::UnknownFlow)?;
    request
        .start_sas()
        .await
        .map_err(|error| VerificationError::from_sdk(&error))?;
    Ok(())
}

/// Confirm that the compared short auth strings match.
pub async fn sas_confirm(hub: &VerificationHub, flow_id: &str) -> Result<(), VerificationError> {
    let sas = hub.sas(flow_id).ok_or(VerificationError::UnknownFlow)?;
    sas.confirm()
        .await
        .map_err(|error| VerificationError::from_sdk(&error))
}

/// Report that the compared short auth strings do not match — this cancels
/// the flow, as element-web does.
pub async fn sas_mismatch(hub: &VerificationHub, flow_id: &str) -> Result<(), VerificationError> {
    let sas = hub.sas(flow_id).ok_or(VerificationError::UnknownFlow)?;
    sas.mismatch()
        .await
        .map_err(|error| VerificationError::from_sdk(&error))
}

/// Cancel the SAS comparison.
pub async fn sas_cancel(hub: &VerificationHub, flow_id: &str) -> Result<(), VerificationError> {
    let sas = hub.sas(flow_id).ok_or(VerificationError::UnknownFlow)?;
    sas.cancel()
        .await
        .map_err(|error| VerificationError::from_sdk(&error))
}

/// The request-level stage, for flows that have not reached a SAS yet.
fn request_stage(state: VerificationRequestState) -> StageInfo {
    match state {
        VerificationRequestState::Created { .. } => {
            (VerificationPhase::WaitingForAcceptance, None, None, None)
        }
        VerificationRequestState::Requested { .. } => {
            (VerificationPhase::AwaitingDecision, None, None, None)
        }
        VerificationRequestState::Ready { .. } => (VerificationPhase::Ready, None, None, None),
        // Transitioned without a tracked SAS (a QR flow, out of scope): the
        // comparison cannot be shown, so it stays in the negotiating stage.
        VerificationRequestState::Transitioned { .. } => {
            (VerificationPhase::SasPending, None, None, None)
        }
        VerificationRequestState::Done => (VerificationPhase::Verified, None, None, None),
        VerificationRequestState::Cancelled(info) => (
            VerificationPhase::Cancelled,
            None,
            None,
            Some(cancel_reason(&info)),
        ),
    }
}

/// The SAS stage: when the keys are exchanged, the short auth string is
/// ready to compare.
fn sas_stage(state: SasState) -> StageInfo {
    match state {
        SasState::Created { .. } | SasState::Started { .. } | SasState::Accepted { .. } => {
            (VerificationPhase::SasPending, None, None, None)
        }
        SasState::KeysExchanged { emojis, decimals } => {
            let entries = emojis.map(|auth| {
                auth.emojis
                    .iter()
                    .map(|emoji| SasEmojiEntry {
                        symbol: emoji.symbol.to_string(),
                        description: emoji.description.to_string(),
                    })
                    .collect()
            });
            (
                VerificationPhase::Compare,
                entries,
                Some([decimals.0, decimals.1, decimals.2]),
                None,
            )
        }
        SasState::Confirmed => (VerificationPhase::AwaitingPartner, None, None, None),
        SasState::Done { .. } => (VerificationPhase::Verified, None, None, None),
        SasState::Cancelled(info) => (
            VerificationPhase::Cancelled,
            None,
            None,
            Some(cancel_reason(&info)),
        ),
    }
}

fn cancel_reason(info: &CancelInfo) -> String {
    info.reason().to_string()
}

#[derive(Debug, Error)]
pub enum VerificationError {
    #[error("that device is not known to the crypto store")]
    UnknownDevice,
    #[error("no verification flow with that id")]
    UnknownFlow,
    #[error("could not reach the homeserver: {0}")]
    Unreachable(String),
    #[error("verification failed: {0}")]
    Server(String),
}

impl VerificationError {
    fn from_sdk(error: &matrix_sdk::Error) -> Self {
        match error {
            matrix_sdk::Error::Http(http) => Self::from_http(http),
            _ => Self::Server(error.to_string()),
        }
    }

    fn from_http(error: &matrix_sdk::HttpError) -> Self {
        match error {
            // The lazy versions probe caches its failure; look through it
            // so a transport error still counts as unreachable.
            matrix_sdk::HttpError::Cached(inner) => Self::from_http(inner),
            matrix_sdk::HttpError::Reqwest(_) => Self::Unreachable(error.to_string()),
            _ => Self::Server(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_hs::{self, MockHomeserver};
    use matrix_sdk::encryption::verification::Emoji;

    /// A sink that collects every summary it receives.
    fn collecting_sink() -> (
        std::sync::Arc<std::sync::Mutex<Vec<VerificationSummary>>>,
        impl Fn(VerificationSummary) + Send + Sync + 'static,
    ) {
        let collected = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink_collected = std::sync::Arc::clone(&collected);
        (collected, move |summary| {
            sink_collected.lock().unwrap().push(summary)
        })
    }

    /// Wait until `check` succeeds, polling briefly — the forwarder tasks
    /// run asynchronously, so summaries land a tick after the cause.
    async fn wait_until(mut check: impl FnMut() -> bool) {
        for _ in 0..100 {
            if check() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("the verification state never reached the expected point");
    }

    #[tokio::test]
    async fn start_verification_sends_a_sas_request() {
        let mock = MockHomeserver::start();
        mock.route_prefix("/_matrix/client/v3/sendToDevice/", 200, "{}");
        let client = mock_hs::signed_in_client(&mock.base_url()).await;
        let (collected, sink) = collecting_sink();
        let hub = VerificationHub::new(sink);
        hub.attach(&client);

        let summary = start_verification(
            &client,
            &hub,
            client.user_id().unwrap(),
            &ruma::owned_device_id!("DEV1"),
        )
        .await
        .unwrap();

        assert_eq!(summary.phase, VerificationPhase::WaitingForAcceptance);
        assert!(summary.we_started);
        assert!(summary.is_self_verification);
        assert_eq!(summary.other_user_id, "@alice:example.org");
        assert_eq!(summary.device_id.as_deref(), Some("DEV1"));
        assert_eq!(hub.list().len(), 1);

        // Tracking the flow reports its first state to the sink.
        let emitted = collected.lock().unwrap();
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].flow_id, summary.flow_id);
        assert_eq!(emitted[0].phase, VerificationPhase::WaitingForAcceptance);
        drop(emitted);

        // The request event went out over to-device messaging, carrying the
        // SAS method and the flow's transaction id.
        let sends =
            mock.requests_for("/_matrix/client/v3/sendToDevice/m.key.verification.request/");
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0].method, "PUT");
        assert!(sends[0].body.contains("m.sas.v1"), "{}", sends[0].body);
        assert!(
            sends[0].body.contains(&summary.flow_id),
            "{}",
            sends[0].body
        );
    }

    #[tokio::test]
    async fn declining_a_flow_cancels_it_and_leaves_the_registry() {
        let mock = MockHomeserver::start();
        mock.route_prefix("/_matrix/client/v3/sendToDevice/", 200, "{}");
        let client = mock_hs::signed_in_client(&mock.base_url()).await;
        let (collected, sink) = collecting_sink();
        let hub = VerificationHub::new(sink);
        hub.attach(&client);

        let summary = start_verification(
            &client,
            &hub,
            client.user_id().unwrap(),
            &ruma::owned_device_id!("DEV1"),
        )
        .await
        .unwrap();
        let flow_id = summary.flow_id.clone();

        decline_request(&hub, &flow_id).await.unwrap();

        // The cancel leaves the flow; the final summary reports it.
        wait_until(|| hub.summary(&flow_id).is_none()).await;
        wait_until(|| {
            collected.lock().unwrap().iter().any(|summary| {
                summary.flow_id == flow_id && summary.phase == VerificationPhase::Cancelled
            })
        })
        .await;
        let cancels =
            mock.requests_for("/_matrix/client/v3/sendToDevice/m.key.verification.cancel/");
        assert_eq!(cancels.len(), 1);
    }

    #[tokio::test]
    async fn reset_forgets_flows_without_reporting_them() {
        let mock = MockHomeserver::start();
        mock.route_prefix("/_matrix/client/v3/sendToDevice/", 200, "{}");
        let client = mock_hs::signed_in_client(&mock.base_url()).await;
        let (collected, sink) = collecting_sink();
        let hub = VerificationHub::new(sink);
        hub.attach(&client);

        let summary = start_verification(
            &client,
            &hub,
            client.user_id().unwrap(),
            &ruma::owned_device_id!("DEV1"),
        )
        .await
        .unwrap();
        assert_eq!(hub.list().len(), 1);

        hub.reset();

        assert!(hub.list().is_empty());
        assert!(hub.summary(&summary.flow_id).is_none());
        // The reset is silent: only the tracking summary reached the sink.
        assert_eq!(collected.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_short_auth_string_is_summarized_for_comparison() {
        let state = SasState::KeysExchanged {
            emojis: Some(matrix_sdk::encryption::verification::EmojiShortAuthString {
                indices: [1, 2, 3, 4, 5, 6, 7],
                emojis: [
                    Emoji {
                        symbol: "🐶",
                        description: "Dog",
                    },
                    Emoji {
                        symbol: "🐈",
                        description: "Cat",
                    },
                    Emoji {
                        symbol: "🦁",
                        description: "Lion",
                    },
                    Emoji {
                        symbol: "🐘",
                        description: "Elephant",
                    },
                    Emoji {
                        symbol: "🐎",
                        description: "Horse",
                    },
                    Emoji {
                        symbol: "🦄",
                        description: "Unicorn",
                    },
                    Emoji {
                        symbol: "🐔",
                        description: "Chicken",
                    },
                ],
            }),
            decimals: (1234, 5678, 9012),
        };

        let (phase, emojis, decimals, reason) = sas_stage(state);

        assert_eq!(phase, VerificationPhase::Compare);
        assert_eq!(reason, None);
        let emojis = emojis.unwrap();
        assert_eq!(emojis.len(), 7);
        assert_eq!(emojis[0].symbol, "🐶");
        assert_eq!(emojis[0].description, "Dog");
        assert_eq!(decimals, Some([1234, 5678, 9012]));
    }
}
