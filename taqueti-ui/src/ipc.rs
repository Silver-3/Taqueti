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

/// The gates on the unverified-session warnings.
pub async fn security_status() -> Result<SecurityStatus, String> {
    call_no_args("security_status").await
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

/// Create the account's cross-signing keys, if it lacks them; the password
/// confirms the interactive auth the homeserver requires for the upload.
pub async fn bootstrap_cross_signing(password: &str) -> Result<(), String> {
    call("bootstrap_cross_signing", &json!({ "password": password })).await
}

/// Enable encryption in an existing room — irreversible and forward-only,
/// so the UI confirms before calling this.
pub async fn enable_encryption(room_id: &str) -> Result<(), String> {
    call("enable_encryption", &json!({ "roomId": room_id })).await
}

/// Create a room from the dialog's fields; the new room's ID comes back.
pub async fn create_room(
    name: &str,
    topic: Option<&str>,
    is_public: bool,
    room_alias: Option<&str>,
    encrypted: bool,
) -> Result<String, String> {
    call(
        "create_room",
        &json!({
            "name": name,
            "topic": topic,
            "isPublic": is_public,
            "roomAlias": room_alias,
            "encrypted": encrypted,
        }),
    )
    .await
}

/// Join a room by ID or alias; the room's ID comes back.
pub async fn join_room(room: &str) -> Result<String, String> {
    call("join_room", &json!({ "room": room })).await
}

/// One page of public-directory results.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DirectoryPage {
    pub rooms: Vec<DirectoryRoom>,
    pub next_batch: Option<String>,
}

/// A room in the public directory.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DirectoryRoom {
    pub room_id: String,
    pub name: Option<String>,
    pub canonical_alias: Option<String>,
    pub topic: Option<String>,
    pub member_count: u64,
}

/// Search the homeserver's public room directory.
pub async fn search_public_rooms(
    term: &str,
    limit: u32,
    since: Option<&str>,
) -> Result<DirectoryPage, String> {
    call(
        "search_public_rooms",
        &json!({ "term": term, "limit": limit, "since": since }),
    )
    .await
}

/// Who invited you to a room, and why.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct InviteDetails {
    pub inviter_id: String,
    pub inviter_name: Option<String>,
    pub reason: Option<String>,
}

/// Resolve the invite preview's details.
pub async fn invite_details(room: &str) -> Result<InviteDetails, String> {
    call("invite_details", &json!({ "room": room })).await
}

/// Accept an invite; the room's ID comes back.
pub async fn accept_invite(room: &str) -> Result<String, String> {
    call("accept_invite", &json!({ "room": room })).await
}

/// Decline an invite — the room is left and forgotten.
pub async fn decline_invite(room: &str) -> Result<(), String> {
    call("decline_invite", &json!({ "room": room })).await
}

/// Leave a room — the list drops it on the next rebuild.
pub async fn leave_room(room: &str) -> Result<(), String> {
    call("leave_room", &json!({ "room": room })).await
}

/// Mark the room unread or read — the `m.marked_unread` room account data.
pub async fn set_marked_unread(room: &str, unread: bool) -> Result<(), String> {
    call(
        "set_marked_unread",
        &json!({ "room": room, "unread": unread }),
    )
    .await
}

/// Clear the room's unread state — flag, read receipt, and read marker.
pub async fn clear_room_unread(room: &str) -> Result<(), String> {
    call("clear_room_unread", &json!({ "room": room })).await
}

/// One member-panel row, gates precomputed by the shell.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct MemberInfo {
    pub user_id: String,
    pub display_name: Option<String>,
    /// Element's badge tier: creator, admin, moderator, or user.
    pub role: String,
    /// The presence state — "online", "unavailable", "offline", or
    /// "unknown" — or `None` when the homeserver gave no answer.
    pub presence: Option<String>,
    pub is_invited: bool,
    pub is_self: bool,
    pub can_kick: bool,
    pub can_ban: bool,
    pub can_invite: bool,
}

/// The room's member list for the People panel.
pub async fn list_members(room: &str) -> Result<Vec<MemberInfo>, String> {
    call("list_members", &json!({ "room": room })).await
}

/// Kick a member — element's "Remove from room", reason optional.
pub async fn kick_member(room: &str, user_id: &str, reason: Option<&str>) -> Result<(), String> {
    call(
        "kick_member",
        &json!({ "room": room, "userId": user_id, "reason": reason }),
    )
    .await
}

/// Ban a member, reason optional.
pub async fn ban_member(room: &str, user_id: &str, reason: Option<&str>) -> Result<(), String> {
    call(
        "ban_member",
        &json!({ "room": room, "userId": user_id, "reason": reason }),
    )
    .await
}

/// Invite a user by address.
pub async fn invite_member(room: &str, user_id: &str) -> Result<(), String> {
    call("invite_member", &json!({ "room": room, "userId": user_id })).await
}

/// Start (or reuse) a DM with the given user; the reply is its room ID.
pub async fn start_dm(user_id: &str) -> Result<String, String> {
    call("start_dm", &json!({ "userId": user_id })).await
}

/// The room's settings as element's dialog shows them.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RoomSettings {
    pub name: Option<String>,
    pub topic: Option<String>,
    pub avatar_url: Option<String>,
    /// One of element's radio values: invited, joined, shared,
    /// world_readable.
    pub history_visibility: String,
    /// Element's "Enable guest access" toggle: true is `can_join`.
    pub guest_access: bool,
}

/// The room's settings for the settings dialog.
pub async fn room_settings(room: &str) -> Result<RoomSettings, String> {
    call("room_settings", &json!({ "room": room })).await
}

/// Set the room name.
pub async fn set_room_name(room: &str, name: &str) -> Result<(), String> {
    call("set_room_name", &json!({ "room": room, "name": name })).await
}

/// Set the room topic.
pub async fn set_room_topic(room: &str, topic: &str) -> Result<(), String> {
    call("set_room_topic", &json!({ "room": room, "topic": topic })).await
}

/// Upload an image as the room avatar; the shell opens the picker.
pub async fn upload_room_avatar(room: &str) -> Result<(), String> {
    call("upload_room_avatar", &json!({ "room": room })).await
}

/// Remove the room avatar.
pub async fn remove_room_avatar(room: &str) -> Result<(), String> {
    call("remove_room_avatar", &json!({ "room": room })).await
}

/// Set who can read the room's history.
pub async fn set_history_visibility(room: &str, visibility: &str) -> Result<(), String> {
    call(
        "set_history_visibility",
        &json!({ "room": room, "visibility": visibility }),
    )
    .await
}

/// Enable or disable guest access.
pub async fn set_guest_access(room: &str, allowed: bool) -> Result<(), String> {
    call(
        "set_guest_access",
        &json!({ "room": room, "allowed": allowed }),
    )
    .await
}

/// The room's addresses as element's settings show them.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RoomAliases {
    /// The canonical (main) address, if one is set.
    pub canonical: Option<String>,
    /// The room's local directory addresses on the homeserver.
    pub local: Vec<String>,
}

/// The room's addresses for the settings dialog.
pub async fn room_aliases(room: &str) -> Result<RoomAliases, String> {
    call("room_aliases", &json!({ "room": room })).await
}

/// Set the room's canonical (main) address; `None` clears it.
pub async fn set_canonical_alias(room: &str, alias: Option<&str>) -> Result<(), String> {
    call(
        "set_canonical_alias",
        &json!({ "room": room, "alias": alias }),
    )
    .await
}

/// Add a local directory address for the room.
pub async fn add_room_alias(room: &str, alias: &str) -> Result<(), String> {
    call("add_room_alias", &json!({ "room": room, "alias": alias })).await
}

/// Remove a local directory address from the room.
pub async fn remove_room_alias(alias: &str) -> Result<(), String> {
    call("remove_room_alias", &json!({ "alias": alias })).await
}

/// Where the account stands with key backup.
pub async fn backup_status() -> Result<KeyBackupStatus, String> {
    call_no_args("backup_status").await
}

/// Enable key backup and secret storage; the reply is the new recovery key,
/// handed out exactly once. A passphrase, when given, becomes an alternative
/// way to restore.
pub async fn enable_backup(passphrase: Option<&str>) -> Result<String, String> {
    call("enable_backup", &json!({ "passphrase": passphrase })).await
}

/// Restore the account's secrets from the server with a recovery key or
/// passphrase.
pub async fn restore_backup(recovery_key: &str) -> Result<(), String> {
    call("restore_backup", &json!({ "recoveryKey": recovery_key })).await
}

/// The verification flows still going on.
pub async fn list_verifications() -> Result<Vec<VerificationSummary>, String> {
    call_no_args("list_verifications").await
}

/// Start SAS verification with one of the account's devices.
pub async fn start_verification(
    user_id: &str,
    device_id: &str,
) -> Result<VerificationSummary, String> {
    call(
        "start_verification",
        &json!({ "userId": user_id, "deviceId": device_id }),
    )
    .await
}

/// Accept an incoming verification request.
pub async fn accept_verification(flow_id: &str) -> Result<(), String> {
    call("accept_verification", &json!({ "flowId": flow_id })).await
}

/// Decline an incoming verification request.
pub async fn decline_verification(flow_id: &str) -> Result<(), String> {
    call("decline_verification", &json!({ "flowId": flow_id })).await
}

/// Start the short-auth-string comparison once both sides are ready.
pub async fn start_sas(flow_id: &str) -> Result<(), String> {
    call("start_sas", &json!({ "flowId": flow_id })).await
}

/// Confirm that the compared short auth strings match.
pub async fn confirm_sas(flow_id: &str) -> Result<(), String> {
    call("confirm_sas", &json!({ "flowId": flow_id })).await
}

/// Report that the compared short auth strings do not match.
pub async fn mismatch_sas(flow_id: &str) -> Result<(), String> {
    call("mismatch_sas", &json!({ "flowId": flow_id })).await
}

/// Cancel the short-auth-string comparison.
pub async fn cancel_sas(flow_id: &str) -> Result<(), String> {
    call("cancel_sas", &json!({ "flowId": flow_id })).await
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

/// Create a space; the reply is its room ID.
pub async fn create_space(
    name: &str,
    topic: Option<&str>,
    is_public: bool,
    room_alias: Option<&str>,
) -> Result<String, String> {
    call(
        "create_space",
        &json!({
            "name": name,
            "topic": topic,
            "isPublic": is_public,
            "roomAlias": room_alias,
        }),
    )
    .await
}

/// Advertise a room as a child of the space.
pub async fn add_room_to_space(space_id: &str, child_room_id: &str) -> Result<(), String> {
    call(
        "add_room_to_space",
        &json!({ "spaceId": space_id, "childRoomId": child_room_id }),
    )
    .await
}

/// Stop advertising a room as a child of the space.
pub async fn remove_room_from_space(space_id: &str, child_room_id: &str) -> Result<(), String> {
    call(
        "remove_room_from_space",
        &json!({ "spaceId": space_id, "childRoomId": child_room_id }),
    )
    .await
}

/// The space's direct children, for the manage dialog.
pub async fn list_space_children(space_id: &str) -> Result<Vec<SpaceChildInfo>, String> {
    call("list_space_children", &json!({ "spaceId": space_id })).await
}

/// Sync loop state, for the status indicator.
pub async fn get_sync_status() -> Result<SyncStatus, String> {
    call_no_args("get_sync_status").await
}

/// Select a room: the shell fetches its timeline and starts feeding
/// `timeline-update` events for it.
pub async fn select_room(room_id: &str) -> Result<TimelineSnapshot, String> {
    call("select_room", &json!({ "roomId": room_id })).await
}

/// The next page of older events for the selected room.
pub async fn load_older_messages() -> Result<TimelineSnapshot, String> {
    call_no_args("load_older_messages").await
}

/// Jump the main timeline to an event: the shell fetches a context
/// page centred on it when the event is not loaded.
pub async fn jump_to_event(event_id: &str) -> Result<(), String> {
    call("jump_to_event", &json!({ "eventId": event_id })).await
}

/// Jump back to the room's live edge after a context jump: the shell
/// replaces the window with the latest page.
pub async fn jump_to_latest() -> Result<(), String> {
    call_no_args("jump_to_latest").await
}

/// Open a thread beside the timeline: its root event and replies.
pub async fn open_thread(room_id: &str, root_event_id: &str) -> Result<ThreadSnapshot, String> {
    call(
        "open_thread",
        &json!({ "roomId": room_id, "rootEventId": root_event_id }),
    )
    .await
}

/// The next page of older replies for the open thread.
pub async fn load_thread_older() -> Result<ThreadSnapshot, String> {
    call_no_args("load_thread_older").await
}

/// Close the open thread; its observer ends.
pub async fn close_thread() -> Result<(), String> {
    call_no_args("close_thread").await
}

/// Open the room's thread list beside the timeline: its most recent
/// threads, with the filter the list shows.
pub async fn open_thread_list(
    room_id: &str,
    filter: ThreadFilter,
) -> Result<ThreadListSnapshot, String> {
    call(
        "open_thread_list",
        &json!({ "roomId": room_id, "filter": filter }),
    )
    .await
}

/// The next page of older-activity threads for the open thread list.
pub async fn load_more_thread_list() -> Result<ThreadListSnapshot, String> {
    call_no_args("load_more_thread_list").await
}

/// Move the selected room's read marker to its newest event.
pub async fn mark_room_read() -> Result<(), String> {
    call_no_args("mark_room_read").await
}

/// Ensure one event's media is cached, downloading it when it is not.
/// `full` asks for the full file (the lightbox); the default display
/// copy is the thumbnail when the event carries one. The reply names
/// the URI to track and the download's current state; progress and the
/// outcome arrive as `media-update` events.
pub async fn request_media(event_id: &str, full: bool) -> Result<RequestedMedia, String> {
    call(
        "request_media",
        &json!({ "eventId": event_id, "full": full }),
    )
    .await
}

/// Ensure a link preview's image is cached, downloading it when it is
/// not. The UI asks by the event and the preview's matched URL; the
/// reply and the `media-update` events work as for [`request_media`].
pub async fn request_preview_media(event_id: &str, link: &str) -> Result<RequestedMedia, String> {
    call(
        "request_preview_media",
        &json!({ "eventId": event_id, "link": link }),
    )
    .await
}

/// Save one event's full media file to a location the user picks, via
/// the shell's native save dialog.
pub async fn download_media(event_id: &str) -> Result<(), String> {
    call("download_media", &json!({ "eventId": event_id })).await
}

/// Pick files and send them as media messages, via the shell's native
/// open dialog. A reply carries the target event's ID and sender as a
/// pair. The upload's byte progress arrives as `upload-update` events
/// while it runs; the sent messages' echoes arrive through the
/// timeline.
pub async fn upload_media(
    reply_event_id: Option<&str>,
    reply_sender: Option<&str>,
) -> Result<(), String> {
    call(
        "upload_media",
        &json!({
            "replyEventId": reply_event_id,
            "replySender": reply_sender,
        }),
    )
    .await
}

/// One webview file for `upload_files`: its name, and its bytes
/// base64-encoded.
#[derive(Serialize)]
pub struct UploadedFile {
    pub filename: String,
    pub data: String,
}

/// Send files that arrived from the webview — pasted into the composer
/// or dropped on the room — as media messages. The shell holds no
/// filesystem path to read, so the bytes travel base64-encoded; the
/// upload's byte progress arrives as `upload-update` events while it
/// runs, and the sent messages' echoes arrive through the timeline.
pub async fn upload_files(files: &[UploadedFile]) -> Result<(), String> {
    call("upload_files", &json!({ "files": files })).await
}

/// The webview URL for a cached file: the shell's asset protocol, whose
/// scope covers the profile's media cache. The encoding matches the
/// runtime's `convertFileSrc` — `encodeURIComponent` over the whole
/// path — so the hand-rolled form also serves a plain browser dev
/// session without the Tauri globals.
pub fn asset_url(path: &str) -> String {
    let mut encoded = String::with_capacity(path.len());
    for byte in path.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => encoded.push(byte as char),
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    format!("asset://localhost/{encoded}")
}

/// Send composer text to the selected room. A reply carries the target
/// event's ID and sender as a pair.
pub async fn send_message(
    text: &str,
    reply_event_id: Option<&str>,
    reply_sender: Option<&str>,
    thread_root: Option<&str>,
) -> Result<(), String> {
    call(
        "send_message",
        &json!({
            "text": text,
            "replyEventId": reply_event_id,
            "replySender": reply_sender,
            "threadRoot": thread_root,
        }),
    )
    .await
}

/// Retry a failed send under its original transaction ID.
pub async fn retry_message(echo_event_id: &str) -> Result<(), String> {
    call("retry_message", &json!({ "echoEventId": echo_event_id })).await
}

/// React to an event with an emoji key.
pub async fn react_to_message(event_id: &str, key: &str) -> Result<(), String> {
    call(
        "react_to_message",
        &json!({ "eventId": event_id, "key": key }),
    )
    .await
}

/// Edit one of the user's own messages.
pub async fn edit_message(target_event_id: &str, text: &str) -> Result<(), String> {
    call(
        "edit_message",
        &json!({ "targetEventId": target_event_id, "text": text }),
    )
    .await
}

/// Send or clear the typing notice for the selected room.
pub async fn set_typing(typing: bool) -> Result<(), String> {
    call("set_typing", &json!({ "typing": typing })).await
}

/// Render composer text the way it will send, for the preview.
pub async fn render_markdown(text: &str) -> Result<MessageContent, String> {
    call("render_markdown", &json!({ "text": text })).await
}

/// Open a link in the user's default browser through the shell's opener
/// plugin; links never navigate the app window itself.
pub async fn open_url(url: &str) -> Result<(), String> {
    let args = to_value(&json!({ "url": url })).map_err(|source| source.to_string())?;
    invoke_raw("plugin:opener|open_url", args)
        .await
        .map(|_| ())
        .map_err(|source| js_to_string(&source))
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

/// A direct child of a space. Mirrors `taqueti_core::spaces::SpaceChildInfo`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SpaceChildInfo {
    pub room_id: String,
    pub name: String,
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
    /// Cross-signing verification, `None` when the crypto store has never
    /// seen the device — mirrors `taqueti_core::devices::SessionDevice`.
    pub is_verified: Option<bool>,
}

/// Where the account stands on the security warnings' gates. Mirrors
/// `taqueti_core::devices::SecurityStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct SecurityStatus {
    pub cross_signing_ready: bool,
    pub current_device_trusted: bool,
}

/// Where the account stands with key backup. Mirrors
/// `taqueti_core::recovery::BackupStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyBackupStatus {
    Active,
    NoRecovery,
    ServerBackupDisabled,
    None,
}

/// The stage a verification flow is at. Mirrors
/// `taqueti_core::verification::VerificationPhase`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationPhase {
    WaitingForAcceptance,
    AwaitingDecision,
    Ready,
    SasPending,
    Compare,
    AwaitingPartner,
    Verified,
    Cancelled,
}

/// One emoji of the short auth string. Mirrors
/// `taqueti_core::verification::SasEmojiEntry`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SasEmojiEntry {
    pub symbol: String,
    pub description: String,
}

/// Everything the UI knows about one verification flow. Mirrors
/// `taqueti_core::verification::VerificationSummary`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct VerificationSummary {
    pub flow_id: String,
    pub other_user_id: String,
    pub device_id: Option<String>,
    pub phase: VerificationPhase,
    pub we_started: bool,
    pub is_self_verification: bool,
    pub emojis: Option<Vec<SasEmojiEntry>>,
    pub decimals: Option<[u16; 3]>,
    pub cancel_reason: Option<String>,
}

/// A timeline ready to render. Mirrors
/// `taqueti_core::timeline::TimelineSnapshot`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct TimelineSnapshot {
    pub room_id: String,
    pub events: Vec<DisplayEvent>,
    pub has_more_history: bool,
    pub read_marker_event_id: Option<String>,
}

/// A thread ready to render: the root event first, then its replies.
/// Mirrors `taqueti_core::timeline::ThreadSnapshot`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ThreadSnapshot {
    pub room_id: String,
    pub root_event_id: String,
    pub events: Vec<DisplayEvent>,
    pub has_more_history: bool,
}

/// Which threads a list fetch includes — element's "Show" filter over a
/// room's threads. Mirrors `taqueti_core::timeline::ThreadFilter`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ThreadFilter {
    /// Every thread in the room.
    All,
    /// Only threads the signed-in user participated in.
    Participated,
}

/// A room's thread list ready to render: its thread roots, ordered by
/// most recent activity. Mirrors `taqueti_core::timeline::ThreadListSnapshot`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ThreadListSnapshot {
    pub room_id: String,
    pub events: Vec<DisplayEvent>,
    pub has_more_history: bool,
}

/// One reader of an event, as the read-receipt row under it shows.
/// Mirrors `taqueti_core::timeline::ReadReceipt`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ReadReceipt {
    pub user_id: String,
    pub name: String,
    /// Milliseconds since the epoch.
    pub ts: u64,
}

/// One renderable timeline event. Mirrors
/// `taqueti_core::timeline::DisplayEvent`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct DisplayEvent {
    pub event_id: String,
    pub sender: String,
    pub sender_name: String,
    pub sender_avatar_url: Option<String>,
    /// Milliseconds since the epoch.
    pub ts: u64,
    pub category: EventCategory,
    pub content: Option<DisplayContent>,
    pub reply_to: Option<ReplyPreview>,
    /// Mirrors `taqueti_core::timeline::ThreadSummary`.
    pub thread_summary: Option<ThreadSummary>,
    pub reactions: Vec<Reaction>,
    pub read_receipts: Vec<ReadReceipt>,
    pub is_edited: bool,
    pub send_state: Option<SendState>,
    pub date_separator: Option<String>,
    pub show_sender: bool,
    /// Mirrors `taqueti_core::timeline::ShieldBadge`.
    pub shield: Option<ShieldBadge>,
}

/// An encrypted message's authenticity badge. Mirrors
/// `taqueti_core::timeline::ShieldBadge`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ShieldBadge {
    /// Which problem the shield flags.
    pub code: ShieldCode,
    /// Red when the message's authenticity is in doubt, grey when it is
    /// merely unproven.
    pub tone: ShieldTone,
    /// The human-readable reason — the tooltip text.
    pub message: String,
}

/// How loudly a shield warns. Mirrors `taqueti_core::timeline::ShieldTone`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShieldTone {
    Red,
    Grey,
}

/// Which authenticity problem a shield flags. Mirrors
/// `taqueti_core::timeline::ShieldCode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShieldCode {
    AuthenticityNotGuaranteed,
    UnknownDevice,
    UnsignedDevice,
    UnverifiedIdentity,
    VerificationViolation,
    MismatchedSender,
}

/// What kind of thing an event is. Mirrors
/// `taqueti_core::timeline::EventCategory`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventCategory {
    Message,
    System,
    Unknown,
}

/// The renderable content of an event. Mirrors
/// `taqueti_core::timeline::DisplayContent`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DisplayContent {
    Message {
        msgtype: String,
        body: String,
        formatted_body: Option<String>,
        format: Option<String>,
        /// The message's media attachment, for media msgtypes.
        media: Option<DisplayMedia>,
        /// The content-embedded link previews below the message.
        url_previews: Vec<DisplayUrlPreview>,
    },
    System {
        summary: String,
    },
    /// A poll: the question and answers, plus the compiled tally.
    Poll {
        question: String,
        answers: Vec<PollAnswer>,
        disclosed: bool,
        max_selections: u64,
        ended: bool,
        total_votes: usize,
        my_answers: Vec<String>,
        results: Vec<PollResult>,
    },
    Unknown {
        event_type: String,
        /// The event's wire JSON, pretty-printed for element's
        /// "Event source" view, when the event carries one.
        raw_json: Option<String>,
    },
    /// An encrypted event this device could not decrypt.
    UnableToDecrypt,
}

/// One answer option of a poll. Mirrors
/// `taqueti_core::timeline::PollAnswer`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PollAnswer {
    pub id: String,
    pub text: String,
}

/// One answer's tally. Mirrors `taqueti_core::timeline::PollResult`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PollResult {
    pub answer_id: String,
    pub votes: usize,
}

/// A message's media attachment as the UI sees it. Mirrors
/// `taqueti_core::timeline::DisplayMedia`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct DisplayMedia {
    /// The file's `mxc://` URI, when unencrypted.
    pub url: Option<String>,
    /// True when the file is end-to-end encrypted.
    pub encrypted: bool,
    /// The thumbnail's `mxc://` URI, when unencrypted and present.
    pub thumbnail_url: Option<String>,
    pub width: Option<u64>,
    pub height: Option<u64>,
    pub mimetype: Option<String>,
    pub size: Option<u64>,
    /// Playback duration in milliseconds (audio, video).
    pub duration_ms: Option<u64>,
    /// Blurhash placeholder (MSC2448).
    pub blurhash: Option<String>,
    /// The file is an animation (GIF).
    pub animated: bool,
    /// The audio message is a voice message (the MSC3245 marker key).
    pub voice: bool,
    /// Voice-message waveform peaks, each 0–1024 (MSC3245).
    pub waveform: Option<Vec<u16>>,
    /// The uploaded file's name.
    pub filename: Option<String>,
    /// A location message's `geo:` URI.
    pub geo_uri: Option<String>,
    /// The location's coordinates, parsed from the geo URI when it
    /// parses; both `None` together when it does not.
    pub geo_lat: Option<f64>,
    pub geo_lon: Option<f64>,
}

/// A content-embedded link preview as the UI sees it. Mirrors
/// `taqueti_core::timeline::DisplayUrlPreview`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct DisplayUrlPreview {
    /// The URL the preview is for — the card's click target.
    pub link: String,
    pub title: String,
    pub site_name: String,
    pub description: Option<String>,
    pub image: Option<DisplayPreviewImage>,
}

/// A preview card's image. Mirrors
/// `taqueti_core::timeline::DisplayPreviewImage`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct DisplayPreviewImage {
    /// The image's `mxc://` URI, when unencrypted.
    pub url: Option<String>,
    /// True when the image is end-to-end encrypted.
    pub encrypted: bool,
    pub width: Option<u64>,
    pub height: Option<u64>,
}

/// What a media download is doing. Mirrors
/// `taqueti_core::media::MediaState`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum MediaState {
    /// The download is in flight; `total` stays 0 until the server's
    /// content length is known.
    Downloading { received: u64, total: u64 },
    /// The file is cached at `path`.
    Ready { path: String },
    /// The download failed; the error is safe to show.
    Failed { error: String },
}

/// A media state change for one URI — the shell's `media-update`
/// payload. Mirrors `taqueti_core::media::MediaUpdate`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct MediaUpdate {
    pub mxc: String,
    pub state: MediaState,
}

/// What [`request_media`] replies: the URI to track and the download's
/// current state. Mirrors the shell's `RequestedMedia`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RequestedMedia {
    pub mxc: String,
    #[serde(rename = "download")]
    pub state: MediaState,
}

/// A quote of the event being replied to. Mirrors
/// `taqueti_core::timeline::ReplyPreview`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ReplyPreview {
    pub event_id: String,
    pub sender_name: Option<String>,
    pub body: Option<String>,
}

/// A thread root's summary. Mirrors
/// `taqueti_core::timeline::ThreadSummary`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ThreadSummary {
    /// Replies in the thread, root excluded.
    pub reply_count: u64,
    /// True when the signed-in user replied in this thread.
    pub participated: bool,
    /// The thread's latest message-like event, when the server bundled
    /// it; the target of "jump to latest" affordances.
    pub latest_event_id: Option<String>,
    /// Its plain-text body, for the chip's preview.
    pub latest_body: Option<String>,
}

/// One reaction emoji on an event, with everyone who reacted. Mirrors
/// `taqueti_core::timeline::Reaction`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Reaction {
    pub key: String,
    pub senders: Vec<String>,
}

/// Local-echo delivery state of an event this client sent. Mirrors
/// `taqueti_core::timeline::SendState`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SendState {
    Sending,
    Sent,
    Failed { error: String },
}

/// Who is typing in a room — the shell's `typing-update` payload.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TypingUpdate {
    pub room_id: String,
    pub names: Vec<String>,
}

/// One upload's byte progress — the shell's `upload-update` payload.
/// Mirrors the shell's `UploadUpdate`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct UploadUpdate {
    pub room_id: String,
    pub filename: String,
    pub received: usize,
    pub total: usize,
}

/// One bundled sticker for the picker — mirrors the shell's
/// `StickerInfo`. The art is SVG text the picker renders inline.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct StickerInfo {
    pub id: String,
    pub name: String,
    pub svg: String,
}

/// The bundled sticker set for the composer's picker.
pub async fn list_stickers() -> Result<Vec<StickerInfo>, String> {
    call("list_stickers", &json!({})).await
}

/// Send a bundled sticker in the selected room, by its ID. The shell
/// uploads it once per session; the sticker's echo arrives through the
/// timeline.
pub async fn send_sticker(sticker_id: &str) -> Result<(), String> {
    call("send_sticker", &json!({ "stickerId": sticker_id })).await
}

/// Create a poll in the selected room: a question and its options.
pub async fn create_poll(question: &str, answers: &[String]) -> Result<(), String> {
    call(
        "create_poll",
        &json!({ "question": question, "answers": answers }),
    )
    .await
}

/// Vote on a poll in the selected room with one answer.
pub async fn vote_poll(
    target_event_id: &str,
    answer_id: &str,
    answer_text: &str,
) -> Result<(), String> {
    call(
        "vote_poll",
        &json!({
            "targetEventId": target_event_id,
            "answerId": answer_id,
            "answerText": answer_text,
        }),
    )
    .await
}

/// Composer text as the shell renders it. Mirrors
/// `taqueti_core::markdown::MessageContent`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct MessageContent {
    /// The message text as typed — every client's fallback.
    pub body: String,
    /// The HTML rendering, with format `org.matrix.custom.html`; `None`
    /// when the text renders identically to plain escaped text.
    pub formatted_body: Option<String>,
    pub format: Option<String>,
}
