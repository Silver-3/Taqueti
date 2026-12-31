//! Typed wrappers around the shell's Tauri commands.
//!
//! The UI never talks to a homeserver itself — every call goes through
//! `window.__TAURI__.core.invoke` to the shell, which routes it to
//! `taqueti-core`. Command arguments are camelCase JSON objects; a
//! rejected command carries its error as a string.

use std::time::SystemTime;

use js_sys::Promise;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;
use serde_wasm_bindgen::{from_value, to_value};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

#[wasm_bindgen]
unsafe extern "C" {
    #[wasm_bindgen(js_namespace = ["window", "__TAURI__", "core"], js_name = invoke)]
    fn invoke_promise(cmd: &str, args: JsValue) -> Promise;
}

/// Invoke a shell command: the promise resolves with the reply, or
/// rejects with the command's error as a string.
async fn invoke_raw(cmd: &str, args: JsValue) -> Result<JsValue, JsValue> {
    JsFuture::from(invoke_promise(cmd, args)).await
}

/// Call a command with JSON arguments and deserialize its reply.
async fn call<A: Serialize, R: DeserializeOwned>(cmd: &str, args: A) -> Result<R, String> {
    let args = to_value(&args).map_err(|source| source.to_string())?;
    let reply = invoke_raw(cmd, args)
        .await
        .map_err(|source| js_to_string(&source))?;
    from_value(reply).map_err(|source| source.to_string())
}

/// Call a command that takes no arguments.
async fn call_no_args<R: DeserializeOwned>(cmd: &str) -> Result<R, String> {
    let reply = invoke_raw(cmd, JsValue::NULL)
        .await
        .map_err(|source| js_to_string(&source))?;
    from_value(reply).map_err(|source| source.to_string())
}

fn js_to_string(value: &JsValue) -> String {
    value.as_string().unwrap_or_else(|| format!("{value:?}"))
}

/// Resolve a homeserver input and report the login flows it offers.
pub async fn probe_homeserver(homeserver: &str) -> Result<HomeserverInfo, String> {
    call("probe_homeserver", &json!({ "homeserver": homeserver })).await
}

/// Sign in with a username (or full user ID) and password.
pub async fn login_password(
    homeserver: &str,
    user: &str,
    password: &str,
) -> Result<SessionInfo, String> {
    call(
        "login_password",
        &json!({ "homeserver": homeserver, "user": user, "password": password }),
    )
    .await
}

/// Sign in through the homeserver's SSO identity provider; `None` picks
/// the server's default one.
pub async fn login_sso(homeserver: &str, idp_id: Option<&str>) -> Result<SessionInfo, String> {
    call(
        "login_sso",
        &json!({ "homeserver": homeserver, "idpId": idp_id }),
    )
    .await
}

/// Restore the stored session, if any — the startup check.
pub async fn resume_session() -> Result<Option<SessionInfo>, String> {
    call_no_args("resume_session").await
}

/// Every device the account is signed in on.
pub async fn list_devices() -> Result<Vec<SessionDevice>, String> {
    call_no_args("list_devices").await
}

/// Sign out of the given devices; the password confirms the interactive
/// auth the homeserver requires.
pub async fn delete_devices(password: &str, device_ids: &[String]) -> Result<(), String> {
    call(
        "delete_devices",
        &json!({ "password": password, "deviceIds": device_ids }),
    )
    .await
}

/// Sign out: invalidate the token and wipe the local session.
pub async fn logout() -> Result<(), String> {
    call_no_args("logout").await
}

/// The room list for the sidebar, in display order.
pub async fn get_room_list() -> Result<RoomListSnapshot, String> {
    call_no_args("get_room_list").await
}

/// The space tree for the sidebar.
pub async fn get_space_tree() -> Result<Vec<SpaceNode>, String> {
    call_no_args("get_space_tree").await
}

/// Room IDs beneath a space at any depth — the room-list filter.
pub async fn get_space_rooms(space_id: &str) -> Result<Vec<String>, String> {
    call("get_space_rooms", &json!({ "spaceId": space_id })).await
}

/// Sync loop state, for the status indicator.
pub async fn get_sync_status() -> Result<SyncStatus, String> {
    call_no_args("get_sync_status").await
}

#[wasm_bindgen]
unsafe extern "C" {
    #[wasm_bindgen(js_namespace = ["window", "__TAURI__", "event"], js_name = listen)]
    fn listen_promise(event: &str, handler: &Closure<dyn FnMut(JsValue)>) -> Promise;
}

/// Listen for a shell event. The handler is intentionally kept alive for
/// the app's lifetime: Tauri holds it until `unlisten`, which the app
/// never calls. The payload arrives as the event object's `payload`.
pub async fn listen_event<E: DeserializeOwned + 'static>(
    event: &str,
    mut callback: impl FnMut(E) + 'static,
) {
    let handler = Closure::wrap(Box::new(move |raw: JsValue| {
        let Ok(payload) = js_sys::Reflect::get(&raw, &JsValue::from_str("payload")) else {
            return;
        };
        if let Ok(value) = from_value::<E>(payload) {
            callback(value);
        }
    }) as Box<dyn FnMut(JsValue)>);

    match JsFuture::from(listen_promise(event, &handler)).await {
        Ok(_) => handler.forget(),
        Err(source) => {
            tracing::warn!(event, error = %js_to_string(&source), "event listener registration failed");
        }
    }
}

/// One room in the sidebar's room list, resolved for display. Mirrors
/// `taqueti_core::room_list::RoomListItem`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RoomListItem {
    pub room_id: String,
    pub name: String,
    pub avatar_url: Option<String>,
    pub topic: Option<String>,
    pub member_count: u64,
    pub is_encrypted: bool,
    pub is_dm: bool,
    pub is_favourite: bool,
    pub is_low_priority: bool,
    pub is_invite: bool,
    pub is_public: bool,
    pub mention_count: u64,
    pub notification_count: u64,
    pub unread_count: u64,
    pub is_marked_unread: bool,
    pub latest_event_ts: Option<u64>,
}

/// The room list in display order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct RoomListSnapshot {
    pub rooms: Vec<RoomListItem>,
}

/// A space in the sidebar's space tree. Mirrors
/// `taqueti_core::spaces::SpaceNode`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SpaceNode {
    pub space_id: String,
    pub name: String,
    pub avatar_url: Option<String>,
    pub children: Vec<SpaceNode>,
}

/// Sync loop state. Mirrors `taqueti_core::sync::SyncStatus`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct SyncStatus {
    pub running: bool,
    pub mode: Option<SyncMode>,
    pub reconnecting: bool,
    pub attempt: u32,
    pub last_error: Option<String>,
}

/// Which sync protocol the shell settled on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncMode {
    SlidingSync,
    SyncV2,
}

/// A resolved homeserver and the login flows it offers.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct HomeserverInfo {
    pub homeserver_url: String,
    pub flows: LoginFlows,
}

/// The login flows a homeserver supports.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct LoginFlows {
    pub password: bool,
    /// `m.login.token` completes SSO and QR handoffs; it is never typed.
    pub token: bool,
    pub sso: Option<SsoFlows>,
}

/// What SSO login looks like on this homeserver.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SsoFlows {
    /// Configured providers; empty means the server runs a single default one.
    pub identity_providers: Vec<IdentityProvider>,
    pub preferred: bool,
}

/// An identity provider the homeserver offers for SSO login.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct IdentityProvider {
    pub id: String,
    pub name: String,
}

/// Who is signed in — the shell's session, without any token.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SessionInfo {
    pub homeserver_url: String,
    pub user_id: String,
    pub device_id: String,
}

/// One session the account is signed in on, as the homeserver reports it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SessionDevice {
    pub device_id: String,
    pub display_name: Option<String>,
    pub last_seen_ip: Option<String>,
    pub last_seen_ts: Option<SystemTime>,
    pub is_current: bool,
}
