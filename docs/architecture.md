# Taqueti — Architecture & Stack Decisions

> Status: **decided** — Phase 0 of `PLAN.md`, 2026-12-31.
> Reference: element-web trunk clone in `reference/` (git-ignored) @ `483f34012c`.
> This file records the decisions Phase 1+ must follow. Change a decision here first, then in code.

## 1. Goal & ground rules

Re-create element-web as a desktop Matrix client written in Rust, UI-agnostic core, parity over novelty, ship in phases (see `PLAN.md`).

One structural insight from the reference survey: **element-web is web-first — "Element Desktop" is only an Electron shell around the same web code** (`reference/apps/desktop/`). There is no native desktop UI to copy; Taqueti ports the web app's *architecture* (root state machine → page router → per-room panels; store layer fed by sync events; layered settings) and replaces web-specific plumbing with native Rust equivalents. Because our UI renders in a real webview (Dioxus → HTML/CSS), many web techniques carry over more directly than they would for a native-widget UI: DOM-based composer, iframe widgets, and CSS all remain available.

## 2. Decision A — Desktop UI: Tauri v2 + Dioxus (WASM in webview) ✅

**Decision: Tauri 2.13.x shell + Dioxus 0.7.x frontend compiled to WASM, hosted in Tauri's webview.** This is the shape of the official `create-tauri-app` dioxus template (updated to Dioxus 0.7 in v4.7.0, Jan 2026).

Verified versions (Dec 2026, crates.io/official sites):

| Component | Pin | Notes |
|---|---|---|
| `tauri` | 2.13.x (latest 2.13.1) | 3.0 is alpha — don't adopt. MSRV 1.92. Tray, notifications, updater, plugins live here |
| `dioxus` | 0.7.x (latest 0.7.10), `web` feature | 0.8 is alpha (facade crates, pointer capture) — watch for stable, don't build on it |
| `create-tauri-app` | ≥ 4.7.0 | Ships the maintained dioxus template |

### Why not the alternatives

| Option | Verdict | Reason |
|---|---|---|
| Tauri + TS/React frontend | 🟡 escape hatch | Fastest parity (matrix-js-sdk + React *is* element's stack) but the UI isn't Rust — violates the project goal. Keep as fallback only if parity speed becomes dominant |
| Slint 1.19 | ❌ | Rich text is a read-only markdown subset (`StyledText`); no bottom-anchored chat list built-in (open PR #15072); editable rich text still missing; GPL/royalty-free/commercial tri-license |
| iced 0.14 | ❌ | No stable release in ~12 months; no virtualized list; everything hand-rolled. Wrong tool for dense chat UIs |

### Integration pattern (Phase 1 scaffold shape)

There is no `tauri` feature on `dioxus` and no first-party typed binding. The maintained pattern: Dioxus compiled to `wasm32-unknown-unknown` inside Tauri's webview, two crates in one workspace:

- `tauri.conf.json`: `beforeDevCommand: cd taqueti-ui && dx serve --port 1420 --interactive false`, `devUrl: http://localhost:1420`, `beforeBuildCommand: cd taqueti-ui && dx bundle --release`, `frontendDist: ../taqueti-ui/dist/public` (`dx bundle` copies the web build into `<ui>/dist/public`; `dx build` alone only writes the internal `target/dx/` tree), **`withGlobalTauri: true` (mandatory in v2 — `window.__TAURI__` is otherwise undefined and WASM panics are silent)**. Note: `tauri dev/build` runs `beforeDevCommand` from the repo root (frontend dir fallback — no `package.json` here), hence the `cd taqueti-ui`.
- IPC: hand-rolled `wasm-bindgen` externs over `window.__TAURI__.core.invoke`, payloads via `serde-wasm-bindgen`. Keep the shim thin and typed on both sides.
- `dx serve --hot-reload` for rsx hot reload; wry devtools in debug builds.

### Ecosystem gaps to budget for (not framework problems)

| Need | Status | Plan |
|---|---|---|
| Virtualized message list | 🟡 new primitives | `dioxus-components` `VirtualList`/`RecycleList` (dynamic heights, scroll anchoring; stabilization debt into 2026) or `dioxus-virtual-window` (chat demo with sticky-bottom). Budget stabilization time |
| Markdown rendering | 🔴 DIY | No maintained crate (`DioxusLabs/markdown` is alpha). `pulldown-cmark`/`comrak` → HTML → `dangerous_inner_html`, plus custom rsx for Matrix specifics (pills, `m.mentions`, `formatted_body`) |
| Emoji picker | 🔴 DIY (under MIT) | Taqueti is MIT (§11), so GPL-3.0-or-later `dioxus_emoji_picker` is off-limits — copyleft would force the whole distributed app GPL. Build our own Dioxus picker on Unicode emoji data (free to use), or embed a small JS picker in the webview |
| Drag & drop | ✅ | HTML5 dnd in webview + Tauri window drag-drop events for OS files |
| Tray / notifications / deep links | ✅ via Tauri | `TrayIconBuilder`, `tauri-plugin-notification`, `tauri-plugin-deep-link` (SSO redirect, §8) |

### Known pitfalls

1. **Webview engine divergence is the #1 cost**: WebView2 (Windows), WKWebView (macOS), WebKitGTK (Linux — weak leg; NVIDIA/DMABUF blank-window issues, `WEBKIT_DISABLE_DMABUF_RENDERER=1` workaround; `webkit2gtk-4.1` distro deps). Test CSS/JS on all three — though the Linux-only target (§9) means WebKitGTK is the only engine under test until Windows/macOS land.
2. **IPC size limits**: JSON payloads are slow for big data (~8 s for a 23 MB image). Use Tauri channels/raw payloads for bulk, and the **asset protocol** (`convertFileSrc`) for media — never IPC. Asset protocol needs `protocol-asset` feature + `app.security.assetProtocol` enabled; dot-directories blocked by default on Unix (`requireLiteralLeadingDot: false`).
3. Stale `devUrl` from scaffolding yields a blank window in debug builds.
4. Template fragility around `dx` patch versions (broke with dx 0.7.3, fixed by disabling interactive mode in create-tauri-app 4.7.0). Pin `dx`, re-test after upgrades.
5. Combo-level issues are community-maintained, not first-party (e.g. tauri#14389 macOS terminal freeze). None blocking; re-check when scaffolding.

## 3. Decision B — State layer: matrix-rust-sdk + `taqueti-core` store ✅

**Decision: `matrix-rust-sdk` (≥ 0.21.0) drives everything; `taqueti-core` holds the app-level store, consumes SDK reactions/streams, and emits UI events. The UI layer only renders state and sends commands.**

- SDK: `matrix-sdk` 0.21.0 (Apache-2.0, MSRV Rust 1.96 — local toolchain 1.101 ✅), ruma 0.18, vodozemac 0.12, reqwest 0.13 (rustls-only; `native-tls` was removed in 0.17). **Pin ≥ 0.21.0** — the 0.20.1/0.21 crypto line shipped four critical advisories (MATRIXSEC-2026-1882/1897/1903/1894); track advisories.
- Feature flags: defaults on are `e2e-encryption`, `automatic-room-key-forwarding` (MSC4268), `sqlite`, `rustls-aws-lc-rs`. We additionally enable `qrcode` (QR verification/login) and opt into `experimental-search`, `experimental-widgets`, `sso-login`+`local-server` when the relevant phases land.
- **`image-proc` no longer exists** in the SDK (gone since the 2026 releases) — thumbnail generation is app-side. PLAN.md Phase 1 updated accordingly.
- **`matrix-sdk-ui` 0.21** is adopted as a complement, not a replacement: `Timeline` (polls/edits/reactions aggregation), `RoomListService`, `SpaceService`, `notification_client`, `unable_to_decrypt_hook`. It's "experimental" but backs Element X, and the SDK README names `matrix-sdk`/`matrix-sdk-ui`/`matrix-sdk-crypto` as the only intended direct deps. Wrap its types behind `taqueti-core` traits so UI churn doesn't leak.
- Element-web pattern mapping (what we port vs replace):

| element-web | Taqueti equivalent |
|---|---|
| `Views.ts` root state machine (LOADING → LOGIN → COMPLETE_SECURITY → LOGGED_IN, soft-logout, lock) | Rust enum state machine in `taqueti-core` driving the root view |
| `MatrixChat.onAction` + Flux dispatcher + ~40 singleton stores | Commands (UI → core) + store events (core → UI); no global singletons |
| `MatrixClientPeg` global client | Client lives in `taqueti-core`, injected via commands |
| `SettingsStore` layered handlers (device/account/room/config) | Layered settings store in `taqueti-core` (Phase 12) |
| `SlidingSyncManager` | SDK `sliding_sync` module (§3.1) |
| MVVM view-models (`shared-components/core/viewmodel`) | Dioxus components reading core-emitted state snapshots |

### 3.1 Sync strategy: Sliding Sync (MSC4186) primary, sync v2 fallback ✅

Decides the open question from PLAN.md (Phase 4 item "sync version strategy").

- **MSC3575 (old proxy) is dead**: SDK support removed (PR #4531, Feb 2025), `matrix-org/sliding-sync` proxy repo archived. Never build against it.
- **MSC4186 "Simplified Sliding Sync"** is the native replacement, implemented in Synapse/homeservers; the SDK's `sliding_sync` module is its client (lists with Selective/Paging/Growing modes, room subscriptions, E2EE/to-device extensions, on-disk caching). Stable v4 landed in Matrix 1.20 (Dec 2026), flag `org.matrix.simplified_msc3575.stable`. element-web itself ships `SlidingSyncManager` — parity implies sliding sync.
- **Plan**: detect with `VersionBuilder::Discover`/`DiscoverStable` (+ `Client::available_sliding_sync_versions`), run sliding sync with a selective "active rooms" list + growing/paging full list + room subscriptions; keep a sync v2 fallback (`Client::sync`) for homeservers without MSC4186. Phase 4 implemented a simpler shape than planned — one growing list; see §4.3.
- **Caveats**: the SDK is mid-migration to stable v4 (meta issue #7465; 0.21 already broke `SlidingSyncMode::Selective`, PR #7522) — expect API churn here through 2027. Sticky events in the widget driver require sliding sync (PR #7508). Unread counts live in the EventCache and work with either mode.

## 4. Decision C — Storage: SQLite (SDK-native) + OS keyring ✅

- **Events/state/media store**: the SDK's native SQLite store (`sqlite` feature → `matrix-sdk-sqlite`: state-store + event-cache-store + media-store; `bundled-sqlite` vendors SQLite). No custom event cache in Phase 2.
- **Tokens/secrets**: OS keyring via the `keyring` crate — never plaintext. The SDK supports this pattern: `OAuthSession` gained `Serialize/Deserialize` + `OAuth::restore_session` in 0.20 (PR #7316); bots pair `keyring` with persisted sessions. Optional hardening: `matrix-sdk-store-encryption` (passphrase/key-derived encryption of the SQLite store).
- **Media cache**: SDK media store + app-level size cap and eviction (Phase 2). Serve to the UI via the Tauri asset protocol (§2), not IPC.
- **Local search index**: `matrix-sdk-search` (`experimental-search`) — on-disk index + EventCache search index + backfill sweep. Mirrors element-web's IndexedDB `EventIndex` design (`indexing/EventIndex.ts`, background-worker build) with a native backend.
- **Versioned migrations**: SDK store migrations are upstream; Taqueti-owned tables (settings, drafts, cache metadata) get their own versioned migration scheme (Phase 2; see `migration-safety` skill).

### 4.1 Phase 2 implementation — layout & schemes

Everything resolves through `taqueti_core::paths` (XDG roots, `$HOME` fallbacks), so shell and CLI agree:

```
~/.config/dev.taqueti/config.toml        # profile, media cache cap, log level
~/.local/share/dev.taqueti/profiles/<profile>/
├── logs/taqueti.log                     # daily rotation
├── taqueti.db                           # Taqueti-owned app database
├── media-cache/                         # size-capped, trimmed at startup
└── sdk/                                 # matrix-sdk-{state,event-cache,media,crypto}.sqlite3
```

- **Config** (`taqueti_core::config`): TOML, unknown keys rejected, profile names validated (they become directory names); defaults are written on first run so there is something to edit.
- **App database** (`taqueti_core::db`): immutable `MIGRATIONS` list tracked by `PRAGMA user_version`, one transaction per migration, databases newer than the build are rejected. First table: `app_meta` key-value; settings/drafts arrive as new migrations in later phases.
- **Secrets** (`taqueti_core::secrets`): `SecretStore` trait; keyring backend keeps one entry per key under service `dev.taqueti.<profile>`; in-memory double for tests. Store encryption (passphrase) stays off — revisit with the Phase 7 crypto UX.
- **Media cache** (`taqueti_core::media_cache`): cap from config (`media_cache_max_size_mib`, default 512, `0` empties); startup trim evicts oldest-modified first (path tie-break), symlinks untouched.
- **SDK store** (`taqueti_core::client::build_client`): points the client at `<profile>/sdk/`; building is offline-safe (no `.well-known` or `/versions` call with an explicit homeserver URL).
- **Startup order** (shell + CLI): resolve paths → load/write config → init logging → `Storage::init` (directories, DB migration, cache trim).

### 4.2 Phase 3 implementation — login & sessions

The auth path, end to end. Facts later phases build on:

- **Discovery & probing** (`taqueti_core::auth`): `probe_homeserver` resolves `.well-known` (falling back to the typed URL as the homeserver) and reads `GET /_matrix/client/v3/login`, so the UI renders exactly the flows the server offers: password form, per-IdP SSO buttons, or a single default IdP.
- **Login** runs through `client.matrix_auth()` (SDK 0.21's `MatrixAuth` builder — there is no `AuthenticationService`): `login_password` (user ID or localpart + password, refresh token requested) and `login_sso` (SDK `sso-login` feature: the shell injects how the redirect URL is opened — the system browser — and the SDK's loopback server catches the IdP's `loginToken` redirect). Failures map to `LoginError`: 401/403 → incorrect credentials, `M_USER_DEACTIVATED` → deactivated, transport → unreachable.
- **Interactive auth** is password-stage and shared by device deletion and cross-signing bootstrap: first attempt without auth data, retry carrying the UIA session the server handed out; a second UIA prompt means the password was wrong. Login-time UIA (captcha, email) is still open (PLAN.md Phase 3).
- **Session persistence** (`taqueti_core::session`): one flat JSON blob in the keyring (homeserver URL, user ID, device ID, access + refresh tokens) under the profile's service name. Resume on startup is offline-safe. Tokens never cross IPC: the shell hands the UI `SessionInfo { homeserver_url, user_id, device_id }`, never the `PersistedSession`.
- **Devices** (`taqueti_core::devices`): the list comes from HTTP `GET /_matrix/client/v3/devices` — what element's `useOwnDevices` does — and each device carries element's tri-state verification flag (`is_verified`: cross-signing verified from the crypto store, `None` when the store never saw the device, which element renders as unverified in the row). Enrichment is best-effort: no crypto or a store error leaves every device unverifiable instead of failing the list. The shell watches the SDK's `devices_stream` and emits `devices-update` on changes, which drives the unverified-session warnings (below); the sessions dialog itself reloads each time it opens. Bulk deletion is `POST /_matrix/client/v3/delete_devices`.
- **Cross-signing** (`taqueti_core::encryption`, Phase 7): bootstrapping creates the account's master / self-signing / user-signing keys through the SDK's `bootstrap_cross_signing_if_needed` — a no-op when the account already has them — and the homeserver's usual interactive auth for the signing-key upload is retried with the password, the same UIA pattern as device deletion. It mirrors element's `createCrossSigning`. Bootstrapping also self-verifies the account: the device, master, and subkey signatures are created and uploaded in the same step, and the SDK's post-upload key query propagates the trust locally, so no separate verification pass is needed. The trigger is a button in the sessions dialog until a dedicated security screen exists.
- **Session verification** (`taqueti_core::verification`, Phase 7): SAS — emoji + decimal comparison — the "verify this session" half of element's flow. matrix-sdk keeps pending requests in memory with no public enumeration, so the hub tracks flows itself: to-device event handlers register incoming `m.key.verification.request` (and bare `m.key.verification.start`) events, and one forwarder task per flow follows the request's — then the SAS's — state stream, forwarding flattened `VerificationSummary`s to a sink the shell emits to the UI. Subscriptions are taken synchronously at track time: eyeball subscribers only report updates after they subscribe, so a lazily subscribed stream would miss updates that land before the task's first poll. Trust marking is entirely the SDK's — confirming uploads the self-verification signatures — so the hub never sets trust; QR transitions simply stop tracking (SAS only for now). Flow ops: start (SasV1-only), accept, decline, start-SAS, confirm, mismatch, cancel; concluded flows leave the registry after their final summary. Shell commands wrap the ops plus `list_verifications`; the shell forwards summaries over a broadcast channel as `verification-update` events, and the signed-in view pulls the list once at mount — the UI's listener attaches after sync starts, so in-flight flows at sign-in would otherwise be missed. The UI mirrors flows by flow id: an incoming request no dialog shows raises a banner (element's accept/ignore copy), the sessions dialog's Verify button starts self-verification with another device, and the SAS dialog walks the phases with element's copy; a concluded flow leaves the mirror when the dialog showing it closes.
- **Key backup** (`taqueti_core::recovery`, Phase 7): element's recovery story — a server-side Megolm backup of room keys guarded by secret storage. The status read mirrors `useKeyBackupStatus`: a backup this device is connected to first checks secret storage; an unconnected one asks the server whether a backup exists at all. Enabling creates the backup and the secret store in one step (the SDK's `Recovery::enable`, waiting for the room keys to upload first) and hands back the recovery key exactly once; a passphrase becomes an alternative unlock. Restoring opens the secret store with a recovery key or passphrase and imports the secrets — including the backup decryption key — again. Shell commands: `backup_status`, `enable_backup`, `restore_backup`; the sessions dialog carries the status line, the setup prompt (optional passphrase), the one-time key display, and the restore prompt.
- **Timeline E2E display** (Phase 7, `taqueti_core::timeline`): decryption happens inside the SDK's `/messages` and sync paths, so the window only sees outcomes. An event this device cannot decrypt stays a row — encryption hides the content, not the sender — carrying element's failure copy ("Unable to decrypt message") and a padlock glyph in the sender line. A decrypted event carries the SDK's lax shield state (`to_shield_state_lax`: an identity the user never showed interest in draws no badge, an insecure key source greys, everything else reddens) flattened into a badge whose message is the tooltip; element's words replace the SDK's for the identity reset and the mismatched sender. The UI draws the glyph beside the sender's name, where element parks its padlock.
- **Unverified-session warnings** (Phase 7, `taqueti_core::devices::security_status` + `taqueti-ui/src/views/security.rs`): element's `DeviceListenerOtherDevices.recheck` story. The core answers the two gates — cross-signing ready (`CrossSigningStatus::is_complete`) and this device trusted — and the UI splits the unverified devices into ones present at launch (the bulk "You have unverified devices" toast, which additionally needs this device trusted and the week-long localStorage snooze unsnoozed) and ones that appeared since (a per-device "New login. Was this you?" toast). Review and No open the sessions dialog; dismissal lasts the run, the snooze survives restarts. Checks run at mount, on the shell's `devices-update` events (the `devices_stream` watch), and after the sessions dialog closes, since trust can change there.
- **Enabling encryption in existing rooms** (Phase 7, `taqueti_core::encryption::enable_encryption` + the `EncryptionPrompt` bubble in `taqueti-ui/src/views/timeline.rs`): element's room-security-settings flow, minus the settings dialog. A selected, joined, non-public room without encryption shows element's intro bubble ("End-to-end encryption isn't enabled" + the usual private-message copy); its "Enable encryption" link opens element's irreversible confirmation (cannot be disabled, the server cannot see messages, bots and bridges may break) and confirming sends the `m.room.encryption` state event with Megolm. Element gates its toggle on power levels; the SDK exposes no such check, so the homeserver is the final say and a 403 maps to a permission error. Invited rooms cannot send state, so they get the bubble without the button. The bubble clears when the room list's encryption flag flips on the next sync. Element's public-room pre-warning has no taqueti counterpart yet — public rooms skip the bubble entirely, matching element's intro gating.
- **Logout** follows element-web: best-effort `client.logout()` (a network failure never blocks signing out locally), then wipe the SDK store directory and clear the keyring blob. Stopping sync joins this call in Phase 4.
- **Shell IPC** (`src-tauri/src/commands.rs`): `probe_homeserver`, `login_password`, `login_sso`, `resume_session`, `list_devices`, `delete_devices`, `logout`. Tauri delivers command arguments as camelCase keys; every command returns `Result<T, String>` so the UI renders errors as text and never sees a panic.
- **UI** (`taqueti-ui`): a typed invoke layer over `window.__TAURI__.core.invoke` (`src/ipc.rs`, promise-based with `serde-wasm-bindgen` payloads), a two-step login screen (probe → SSO/password), and the signed-in sessions view — device list with last-seen info, per-device sign-out with password confirm, logout confirm. Superseded as the app frame by Phase 4's `SignedInView`.

### 4.3 Phase 4 implementation — sync & room list

The data path behind the left panel. Facts later phases build on:

- **SyncService** (`taqueti_core::sync`): a manual `sync_once()` loop the shell starts after sign-in/resume and stops before logout — the SDK's `sync()` stream is a thin wrapper, and owning the loop keeps reconnect policy in our hands. Protocol detection reads `Client::available_sliding_sync_versions()`: non-empty → sliding sync (first version, stable preferred), empty → sync v2. The sliding-sync session is one growing list (`"rooms"`, batch 50, `timeline_limit(1)`) whose required state mirrors element's `REQUIRED_STATE_LIST` (create/name/topic/alias/avatar/join_rules/encryption/tombstone/self member/space child/parent), with the `account_data`, `e2ee`, and `to_device` extensions enabled — `account_data` is what delivers `m.tag` (favourite/low-priority) and `m.direct` (DM markers), while `e2ee`/`to_device` are what make encryption work over sliding sync: they flush the SDK's outgoing olm requests and deliver Megolm room keys and device-list updates (typing/receipts/sticky stay off). Reconnects use exponential backoff with jitter (1s base, 30s cap); auth failures (401/403, unknown/missing token, deactivated) are fatal — the loop stops and reports instead of retrying. `M_UNKNOWN_POS` resets the sliding-sync session rather than failing. A generation counter guarantees superseded or stopped loops can't write status over their replacement, and `start` aborts any previous loop.
- **Room list** (`taqueti_core::room_list`): `build_room_list(&Client)` reads the local store after a sync update — no network. Visibility mirrors element-web: left/banned rooms, spaces (they live in the space tree) and tombstoned rooms are hidden. Badges: highlight/notification counts are server-side (`unread_notification_counts`) and work in both sync modes; client-computed event-cache counters are unreliable under sliding sync with `timeline_limit(1)`, so unread messages come from the store's own counters. Name resolution: canonical alias > `m.room.name` > DM peer display name > room ID. Member counts read local joined membership — rooms whose members were never synced under-report until the timeline/room-header work refreshes them. Order: sections (invites > favourites > people/DMs > rooms > low priority), then recency within a section, room ID as the stable tie-break.
- **Spaces** (`taqueti_core::spaces`): the tree comes from `m.space.child` state events. Roots are parentless joined spaces; a multi-homed space appears once, under its lexicographically smallest parent; adversarial child data can't loop (cycle guard). `rooms_in_space` returns every room beneath a space at any depth — element-web shows a room under any of its ancestor spaces — and sub-spaces are tree nodes, not rooms.
- **Shell wiring** (`src-tauri/src/commands.rs`): `ShellState` owns the `SyncService`. Sign-in and resume start the loop for the live client; a drain task forwards loop events to the UI — `sync-status` on every event, `room-list-update` (a rebuilt room-list snapshot) after each applied sync response. Logout stops the loop first. New commands: `get_room_list`, `get_space_tree`, `get_space_rooms` (hierarchical filter), `get_sync_status`.
- **UI** (`taqueti-ui`): `SignedInView` is the app frame — sidebar plus a placeholder main area (timeline is Phase 5). An app-level store (`src/store.rs`, provided as Dioxus context) is fed by Tauri events via `window.__TAURI__.event.listen` (`src/ipc.rs`): room list, space tree, selection, filter and sync status. The left panel: account switcher (avatar initials; sessions dialog and sign-out moved from the Phase 3 view), client-side name filter bar, Home + collapsible space tree, room rows with initials avatars (mxc media is Phase 6) and mention/notification/encryption badges. The add-room button opens the create-room dialog (Phase 8).

### 4.4 Phase 5 implementation — timeline & messaging

The chat path, end to end. Facts later phases build on:

- **Markdown** (`taqueti_core::markdown`): comrak renders composer text to the Matrix HTML format (`org.matrix.custom.html`); `formatted_body` is only set when markdown actually changed something, so plain text sends as plain. Comrak's safe defaults keep raw HTML and dangerous link schemes out of the output, and literal `<…>` text is escaped rather than dropped. The shell exposes it as `render_markdown` so the composer's preview is byte-identical to what sends.
- **Timeline window** (`taqueti_core::timeline`): one `TimelineWindow` per selected room — the latest page plus back-pagination by token, capped at `WINDOW_LIMIT` events (oldest trimmed; no DOM virtualization yet). `absorb_live` merges a sync chunk: new events append, echoes are replaced when the server's copy arrives (matched by `unsigned.transaction_id`), edits swap `m.replace` content in place, reactions aggregate from `m.annotation`. `snapshot(read_marker)` produces `DisplayEvent`s ready to render: same-sender grouping, day separators, the unread divider position, reply previews, resolved display names, and per-msgtype HTML (media msgtypes fall back to their plain body).
- **Echoes & retry** (`taqueti_core::sending`): a send inserts its local echo first (`txn:<transaction id>`), in `Sending` state, including the reply quote; the request then moves it to `Sent` or `Failed { error }`. `retry_send` re-posts under the **original** transaction ID, so the server's confirmation replaces the echo instead of duplicating it. Failed sends also emit their snapshot — the UI sees the failed echo immediately, with a Retry button. Edits have no echo to fall back on, so a failed edit puts its text back in the composer.
- **Sending module** (`taqueti_core::sending`): `send_text` (with optional `m.in_reply_to` relation — echo-time senders are known; live events can't carry them, ruma's `InReplyTo` has only `event_id`), `send_edit`, `send_reaction`, `set_typing`, `send_read_receipt`/`send_fully_read`, and `read_marker`. Threads are not forwarded (`ForwardThread::No`) until Phase 9. The composer's command prefixes resolve as in element: `/me <action>` sends an `m.emote` (the prefix is stripped; a bare `/me` is text), and a leading `//` escapes one slash. Edits keep their msgtype the same way — the composer loads emotes with the `/me ` prefix back, and the edit strips it.
- **Shell wiring** (`src-tauri/src/commands.rs`): `TimelineHub` owns the selection — `select_room` fetches the latest page, sends the fully-read marker (opening a room reads it, as element does), and starts a live observer that merges room updates into the window and turns typing ephemerals into `typing-update` events; every merge emits a `timeline-update` snapshot. Commands: `select_room`, `load_older_messages`, `send_message`, `retry_message`, `react_to_message`, `edit_message`, `set_typing`, `render_markdown`, `mark_room_read` (scroll-to-bottom sends the fully-read marker and re-emits).
- **UI** (`taqueti-ui`): `TimelineView` is a pure renderer of the shared snapshot plus the scroll UX — bottom-anchored reads, back-pagination with a preserved position, a jump-to-latest counter, the read marker, and a typing row. `html.rs` renders the Matrix HTML subset (format, bold/italic/strike/code/quote/lists/links/mentions/pills) for both timeline bubbles and the composer preview. Rows carry a hover action bar (reply, react, edit — edit only for your own messages), a quick-reaction picker, and the echo's delivery state. `ComposerView`: uncontrolled textarea (Enter sends, Shift+Enter newline), per-room drafts in localStorage, `:emoji:` autocomplete with keyboard navigation, reply/edit banners, markdown preview, and throttled typing notices. Drafts, reply/edit targets, and errors live in the app store (`store.rs`).
- **Deviations from element (recorded for the parity audit):** no DOM virtualization (windowed list instead), receipts sent on room-open and scroll-to-bottom rather than continuously, presence not implemented, drag-and-drop upload not implemented (the composer's attach button covers uploads), emoji autocomplete is a curated shortcode set, reaction removal/toggle deferred (needs redaction).

### 4.5 Phase 6 implementation — rich events & media

Media and rich-event support, built up in order. Facts later phases build on:

- **Media download queue** (`taqueti_core::media`): one `MediaQueue` per shell, deduplicating downloads by `mxc://` URI. The UI asks for media by URI; the queue checks the profile's `media-cache/` directory first (the cache is the single source of truth — a hit answers without a network round-trip), then downloads through the SDK's media API, which handles authenticated media (MSC3916) and encrypted sources. Byte-level progress goes out on a broadcast channel (`MediaUpdate`), cancel runs through a watch channel + `tokio::select!`, and finished files land via atomic `.part`+rename writes. Cache paths are `media-cache/<server>/<media_id>[.ext]` — both components are validated/sanitized so neither the URI nor a filename hint can escape the cache directory. Element has no global queue (it downloads lazily per tile); Taqueti's queue is the equivalent.
- **Timeline media metadata** (`taqueti_core::timeline`): message content resolves `m.image`, `m.video`, `m.audio`, `m.file`, `m.location` and the `m.sticker` event type into a media attachment. The window side (`WindowMedia`) keeps the full ruma `MediaSource` — including encrypted-file key material — so the shell can resolve downloads by event ID later; the snapshot flattens it into `DisplayMedia` (plain `mxc://` URI or an `encrypted` flag, thumbnail URI, dimensions, mimetype, size, duration, blurhash (MSC2448), `is_animated`, voice flag + waveform peaks (MSC3245 marker / MSC1767 audio block), filename, location `geo:` URI plus the coordinates parsed from it). Crypto material never crosses IPC: the UI requests encrypted media by event ID and the shell resolves the source from its own window. Stickers resolve as message bubbles whose body is the alt text.
- **Media rendering** (shell + UI): the Tauri asset protocol (`protocol-asset`, scope `$APPDATA/profiles/*/media-cache/**`) serves cached files to the webview. The `request_media` command takes an event ID; the shell resolves the event's display copy — thumbnail when present, full file otherwise — from the selected room's window, queues it, and replies with the URI and current `MediaState`; progress and outcomes stream on as `media-update` events. Cache files get a recognisable extension (the uploaded filename's, or one inferred from the mimetype) because the asset protocol serves content types by extension. The UI turns `m.image`/`m.sticker` messages into tiles: element's `suggestedSize` frame (324×324 landscape / 183×324 portrait, aspect-preserving), a blurhash placeholder decoded to a tiny stretched SVG until the file lands, a download-progress label, and a retryable failure state. Cached paths become `asset://localhost/<encodeURIComponent>` URLs, mirroring the runtime's `convertFileSrc`.
- **Image lightbox** (UI + shell): clicking an image tile opens a full-screen viewer over the room's `m.image` messages, oldest first, navigated with ←/→ or side buttons. It asks for the full file — `request_media`'s `full` flag, tracked in its own `media_full` map — so encrypted sources still resolve shell-side. The image fits the viewport and transforms with `translate/scale/rotate`: wheel zoom anchors to the cursor, a clean click toggles zoom, dragging pans, and a focused stage owns the keys (Escape closes, Ctrl/⌘+S saves). Saving runs through the `download_media` command, which re-derives the cache path from the event and hands the chosen destination to `tauri-plugin-dialog`'s native save dialog — no path crosses IPC. The options menu and pagination are deferred.
- **File rows & players** (UI + core + shell): `m.file` messages render as element's pill — clip, filename, JEDEC size label (`20.35 KB`: base-2, two decimals, trailing zeros stripped) — and the click downloads: the UI asks for the full file first so the row can show progress, then `download_media` runs, waiting out an uncached file through `MediaQueue::ensure` (subscribe-then-request, deduping against in-flight downloads) so one click always ends at the native save dialog. Element's desktop-only open-with / reveal-in-folder actions have no web counterpart, so rows are download-only. Audio messages get a custom player over a hidden `<audio>` element: play/pause, a drag-to-seek bar, elapsed/total time, and — for voice messages — DOM waveform bars scaled from the MSC1767 peaks (÷1024); the room plays one audio message at a time (the store's `now_playing` slot pauses the previous player) and nothing autoplays. Video messages ask for the display copy (poster) and the full file at render: a poster plus progress until the file lands, then native controls — Taqueti's cache model downloads the whole file where element streams by range. Animated images carry element's GIF behavior: badge while still, and on hover the badge hides, the filename banner appears, and the tile swaps to the full animated file; with no settings store yet, GIFs are always treated as autoplay-off. Cache filenames infer playback mimetypes too (mp3/ogg/wav/…, mov/mkv) so the asset protocol serves the right content type to `<audio>`/`<video>`.
- **Upload pipeline** (`taqueti_core::sending` + shell + UI): the composer's attach button runs the shell's `upload_media` command — the native open dialog picks files, and each uploads and sends in turn. The filename's extension picks the mimetype (`mime_guess`) and the mimetype the msgtype (image/video/audio types map to their kind, everything else is `m.file`); the body is the filename (body-as-caption, MSC2530), with the mimetype and size in the info block. The room's encryption state picks the upload path: plaintext rooms upload through the media API, encrypted rooms an AES-CTR encrypted copy (`Client::upload_encrypted_file`) — the same split element's attachment send makes. Once the upload lands, the local echo enters the window carrying the source and info — so the timeline renders it like the server's copy will — and the message sends under a transaction ID. Byte progress rides the SDK's progress observables out as `upload-update` events; the composer's upload row shows filename, bar, and percentage. A failed media echo's retry re-sends the same attachment under the same transaction without re-uploading. Element shows upload progress in the composer's attachment area and puts no optimistic tile in the timeline; Taqueti matches — the echo appears when the upload completes. Canceling a mid-flight upload is deferred.
- **Stickers** (`taqueti_core::stickers` + sending + shell + UI): element delegates its sticker picker to a widget; Taqueti bundles its own set instead — simple hand-drawn SVGs embedded with `include_bytes!`, listed by `stickers::bundled()`. `send_sticker` uploads the art (the same encryption-state split as media sends; encrypted copies upload per send), echoes it as an `m.sticker` message under a transaction ID, and a failed echo's retry re-sends the stored source without re-uploading. The shell caches each sticker's plaintext mxc for the session, so a sticker uploads once per session; the receipt hands the fresh URI back for the cache. The composer's sticker button opens a picker popover with a search field and a recents-first grid (recents persist in localStorage); picker previews render the bundled SVG inline. Stickers send as standalone events with no reply target — element's widget sends them the same way.
- **Polls** (`taqueti_core::timeline` + sending + shell + UI): Taqueti accepts all six poll event names — the stable `m.poll.start`/`.response`/`.end` and MSC3381's unstable `org.matrix.msc3381.poll.*` — but sends the unstable names element sends, with the msc1767 question/answer text fields and element's fallback string. Start events flatten into window polls; votes are separate events referencing the start through `m.reference` and aggregate per snapshot: one vote per user (the latest wins), a selection naming an unknown answer spoils the ballot, extra selections truncate to the poll's cap, and votes after an end event are dropped — element's aggregation rules, which ruma's poll helper encodes too. The composer's poll button opens a create popover (question plus 2–20 options, element's dialog limits); sent polls are disclosed, since Taqueti has no end-poll flow for undisclosed ones to close under. The tile follows element's visibility rule — a disclosed poll shows its tally once the viewer has voted, an undisclosed one only once ended — with per-option bars sized by share of votes, the pluralized vote count, and a trophy on a closed poll's winners; clicking an answer votes with it, clicking the current choice sends nothing, and a closed poll takes no votes. Votes send under a transaction ID with a local echo; a failed vote echo stays in the timeline as its own row carrying the retry. Poll edits (`m.replace` on a start) resolve through the replacement relation, but the create popover is the only editing surface so far; ending a poll needs redaction power over the start and is out of scope.
- **Location pins** (`taqueti_core::timeline` + UI): both location shapes resolve to the same window message — the legacy `m.location` msgtype with `geo_uri`, and MSC3488's standalone `m.location` event (ruma's `unstable-msc3488`, on through matrix-sdk's feature unification), whose msc1767 text stands as the body with the URI as fallback. The snapshot parses the `geo:` URI into latitude/longitude with element's parseGeoUri rules — parseFloat-style leniency, so trailing query junk like `?z=14` does not defeat the coordinates and `;u=` uncertainty is ignored. The UI renders a parseable location as a static pin tile whose click opens the spot on OpenStreetMap through element's makeMapSiteLink URL; element embeds a Leaflet map there, and Taqueti carries no map library. An unparseable URI falls back to the plain-text bubble with the raw body. Sending locations is out of scope.
- **Link previews** (`taqueti_core::timeline` + shell + UI): content-embedded bundles only — the stable MSC4095 `m.url_previews` and beeper's `com.beeper.linkpreviews`, both arrays of OpenGraph entries. ruma drops these unknown content keys, so the parse reads the raw event JSON at resolve time and attaches the cards to `m.text` messages. element's rules carry over minus the server-fetch path: the matched URL must appear in the body, an entry with nothing but its matched URL drops (no `preview_url` fetch fills it in), the title falls back og:title → og:description → hostname → link, a description equal to the site name drops, favicon-sized (< 96px or < 8192 bytes) and non-mxc images drop, and at most two cards show. Preview images ride the same `MediaQueue` as event media — `request_preview_media` resolves the source by event ID and matched URL, so encrypted bundle images (`matrix:image:encrypted` / `beeper:image:encryption`) decrypt for free. The UI renders each card below the bubble — element's media-preview tile: banner image over a link-icon row, the title opening the link in a new tab. Server-side `preview_url` fetching, the previews settings stack, and per-event hiding are out of scope.
- **Unknown events** (`taqueti_core::timeline` + UI): event types this client does not know resolve to a fallback row. element hides them behind the `showHiddenEventsInTimeline` developer toggle and offers a `ViewSourceEventView` — a collapsed `{ "type": … }` line, an "Event source" toggle, and the full event JSON at four-space indent when expanded. Taqueti keeps the row always visible (a placeholder, never noise to debug with) and carries the same toggle: the resolve step pretty-prints the event's wire JSON — `serde_json` runs with `preserve_order` so keys stay in wire order, as `JSON.stringify` does — and the tile shows it in a monospace block. Reactions and redactions ride relations and never render, so they carry no source copy.

### 4.6 Phase 8 implementation — rooms, spaces & people

The room lifecycle beyond joining, built up in order.

- **Room creation** (`taqueti_core::rooms` + shell + UI): the sidebar's "+" opens element's create-room dialog — name (required), topic, the public toggle with its alias field, and the encryption checkbox that defaults on with its "can't disable this later" warning. The core builds element's `createRoom` defaults: private preset and visibility for private rooms, the public preset for public ones, guests allowed (a private room needs an invite anyway), Megolm encryption when asked, and invited history visibility for non-public rooms. Only the alias's local part travels — the server appends its own domain. The new room's ID comes back and the UI selects it; the room list gains the room on the next sync. Element's video-room power-level overrides and Element Call member-event permissions have no taqueti counterpart yet.
- **Directory search & join by alias** (`taqueti_core::rooms` + shell + UI): the sidebar's search button opens element's spotlight-style finder — one input drives both halves. A pasted `#alias:domain` or `!roomid:domain` rides straight to `POST /_matrix/client/v3/join/{address}` (the SDK resolves the alias through `GET /_matrix/client/v3/directory/room/{alias}` first, so no via servers travel — the homeserver's own well-known and federation decide). Anything else searches `POST /_matrix/client/v3/publicRooms` with a `generic_search_term` filter, twenty rows per page behind a "Load more" button carrying the `next_batch` token; a sequence counter keeps only the latest search's results from landing. Element's network dropdown (remote-network browsing) has no taqueti counterpart.
- **Invites** (`taqueti_core::rooms` + shell + UI): selecting an invited room never fetches its timeline — element doesn't peek inside invites (a spam vector) — the shell hands back an empty snapshot and the UI replaces the timeline with element's invite preview: "Do you want to join {room}?", "Invited by {name}" with the inviter's user ID beneath, and the inviter's reason hidden behind element's "View message" toggle. Accept joins (`POST /_matrix/client/v3/rooms/{id}/join` — the room the client already knows joins through its own endpoint, not the address join), refreshes the room list, and opens the now-joined timeline. Decline leaves (`POST /_matrix/client/v3/rooms/{id}/leave`) — the SDK auto-forgets rooms declined from the invite state — and the selection heads home, as element does. Element's "Decline and block" (ignore + report) waits on ignore-list and report plumbing taqueti doesn't have; element sends no reason when declining, so the PLAN bullet's "decline with reason" is the preview showing the inviter's.
- **Member panel** (`taqueti_core::members` + shell + UI): the room header's member-count button (hidden for DMs, as element does) opens element's People panel beside the timeline. The core lists joined and invited members sorted power level descending then name, and precomputes each row's gates the way element's viewmodels do — `canKick`/`canBan`/`canInvite` from ruma's power-level rules (`acting ≥ threshold && target < acting`, never self) — so the UI only renders. Rows carry element's badge tiers (Owner/Admin/Moderator, "Invited" for pending invites); the search filter is always shown (element gates it at ≥ 20 members). Moderation rides element's confirm dialogs — "Remove from {room}" / "Disinvite from {room}" / "Ban from {room}" with a Reason field for join-kicks and bans — hitting `POST /_matrix/client/v3/rooms/{id}/{kick|ban|invite}`; membership changes land with the next sync tick, which refreshes the panel. The SDK does no client-side power checks, so the homeserver has the final say (403s surface as errors), mirroring taqueti's encryption precedent. Unban and the banned-users list live in element's Roles settings tab and wait on room settings; promote/demote sliders and presence are deferred.

## 5. Logging & error conventions ✅

- **Logging**: `tracing` everywhere; `tracing-subscriber` with fmt + rotating file appender (`tracing-appender`) initialized in the Tauri shell and the CLI (Phase 1). Never log tokens, access tokens, or message bodies at default levels.
- **Errors**: `thiserror` for error enums in library crates (`taqueti-core` exposes typed errors); `anyhow` for binary/shell glue (Tauri commands, CLI). Errors crossing the IPC boundary serialize as structured strings/enums — the UI renders them, never sees a panic.
- **Panics**: must not cross the wasm/IPC boundary; shell-side command handlers catch and convert to error events.

## 6. SDK gaps vs matrix-js-sdk (verified Dec 2026) ✅

| Feature | matrix-js-sdk | matrix-rust-sdk 0.21 | Taqueti mitigation |
|---|---|---|---|
| Widgets / Jitsi embeds | Full `WidgetApi`, first-class Jitsi | ⚠️ `experimental-widgets`; `WidgetMachine` driver; MSC4039 partial, MSC4407 sticky events | Host a webview, drive `WidgetMachine` events/actions; write the plumbing element's `WidgetApi` gives free (Phase 13) |
| Calls (VoIP) | `CallHandler`, widget calls | ❌ Not in SDK core — lives in `element-hq/matrix-rust-rtc` (LiveKit, MSC4195, E2EE SFU); SDK has transport discovery + `rtc_livekit_get_token` | Two routes: matrix-rust-rtc (pulls libwebrtc) or Jitsi/LiveKit via embedded widget. **Biggest parity lift** — stretch (Phase 13), shippable without in v1.0 |
| Message search | Server `/search` + UI | ⚠️ Local-only index (`matrix-sdk-search`, `experimental-search`) | Local index for room/global search; raw `Client::send` + ruma types if server-side needed (Phase 10) |
| Exotic state events | Rich per-type handling | ✅ Core state + spaces (`SpaceService`), pins, retention, invite-permission config; unknown events survive as raw ruma events | Ruma covers most typed events; custom handlers for `org.matrix.*`/MSCs we care about |
| Read receipts / typing | Built in | ✅ Built in (thread-aware receipts, typing notices, unread counts) | None |
| Polls | Full UI | ⚠️ ruma `m.poll.*` types; `PollState` aggregation lives in matrix-sdk-ui | Use ruma types; port `PollState` logic if not using matrix-sdk-ui timeline (Phase 6) |
| Threads | Thread panels | ✅ EventCache `ThreadInfo`, threaded timelines, threaded receipts, thread subscriptions (capability-gated) | Prefer matrix-sdk-ui timelines (Phase 9) |
| DMs / `m.direct` | `getDmRooms` | ✅ `DmRoomDefinition`, `get_dm_rooms`, `is_dm`, sliding-sync filters | None (Phase 8) |
| Auth | password/token + SSO | ✅ Matrix auth, OAuth 2.0, QR login (MSC4108/4388), SSO via local server, device-code login | None (Phase 3) |
| E2EE | rust crypto in WASM | ✅ **Native**: cross-signing (+reset), device tracking, key backup/recovery, SAS emoji + QR, MSC4268 history sharing — a genuine advantage over element-web | App work = the crypto *UX* (SSSS passphrase, backup setup/recovery, verification dialogs, trust pinning — Phase 7) |

## 7. Feature-surface catalog (what we replicate)

Main reference paths (all under `reference/apps/web/src/` unless noted):

| Feature | element-web implementation | Taqueti phase |
|---|---|---|
| Login/auth | `components/structures/auth/`, `Login.tsx`, `Registration.tsx`, `InteractiveAuth.tsx`, `vector/routing.ts` | 3 |
| Session mgmt | `MatrixClientPeg.ts`, `Lifecycle.ts`, `utils/tokens/`, `BasePlatform.ts` (lock, soft logout) | 3 |
| Timeline | `structures/TimelinePanel.tsx`, `MessagePanel.tsx`, `ScrollPanel.tsx`, `grouper/`, `views/messages/` | 5 |
| Composer | `views/messages/` (composer), `editor/`, `slash-commands/`, `autocomplete/`, `emojipicker/` | 5 |
| E2EE / verification | `views/verification/`, `CreateCrossSigning.ts`, `structures/auth/CompleteSecurity.tsx`, `E2eSetup.tsx` | 7 |
| Spaces | `stores/spaces/SpaceStore.ts`, `structures/SpaceRoomView.tsx`, `SpaceHierarchy.tsx`, `views/spaces/` | 4, 8 |
| Threads | `structures/ThreadPanel.tsx`, `ThreadView.tsx` | 9 |
| Search | `structures/SearchBox.tsx`, `RoomSearchView.tsx`, `indexing/EventIndex.ts` | 10 |
| Notifications | `stores/notifications/`, `Notifier.ts`, `toasts/`, `favicon.ts` (+ `reference/apps/desktop/src/badge.ts` for dock badges) | 11 |
| Settings | `settings/SettingsStore.ts` + `settings/handlers/`, `views/settings/`, `UIFeature.ts` (labs) | 12 |
| i18n | `i18n/`, `languageHandler.ts`, `i18n/strings/en_EN.json` | 12 |
| Widgets | `widgets/`, `stores/WidgetStore.ts`, `structures/EmbeddedPage.tsx`, `reference/packages/module-api` (widget API) | 13 |
| Calls | `components/views/voip/`, `LegacyCallHandler.tsx`, `stores/CallStore.ts` | 13 (stretch) |
| Rich events/media | `views/messages/` (image/video/file/audio bodies), `BlurhashEncoder.ts`, `ContentMessages.ts`, `structures/FilePanel.tsx` | 6 |
| Room mgmt | `createRoom.ts`, `views/directory/`, `RoomInvite.tsx`, member/role panels | 8 |
| Misc worth triaging | polls (`views/polls/`), location/beacon, pinned messages, `KeyBindingsManager.ts`, room directory, moderation (`mjolnir/`) | 6, 8, 10 |

Not replicated (web-only): service worker push/decrypt pipeline (replaced by native push handling decision in Phase 11), dynamic ESM module loading (`packages/module-api` — JS-specific; config becomes bundled), browser tab-coordination/session-lock (becomes single-instance lock), PostHog/Sentry analytics (opt-in crash reporting only, Phase 14).

## 8. Web-platform substitutions

| element-web dependency | Taqueti replacement |
|---|---|
| Service worker (authed media cache, push decrypt) | Native HTTP caching + native push handling (Phase 11) |
| IndexedDB (`indexing/`, pickled tokens, `StorageAccess`) | SQLite via SDK store + `keyring` (§4) |
| localStorage (settings, drafts, SSO keys) | Native settings store (Phase 12) / keyring / config file (Phase 2) |
| WebCrypto (JWT signing, token pickling) | Native Rust crypto — matrix-sdk-crypto runs natively, not WASM |
| Web Workers (blurhash, index build) | Native threads / in-process (`taqueti-core`) |
| Contenteditable composer | HTML composer inside the Dioxus webview — DOM APIs remain available |
| iframe + postMessage widgets | Webview iframes driven by SDK `WidgetMachine` (§6) |
| Notification API / favicon badge | `tauri-plugin-notification` + dock/taskbar badge (cf. Electron `badge.ts`) |
| Browser-redirect SSO/OIDC | System browser launch (the shell injects the opener); the SDK `sso-login` loopback server catches the IdP redirect (§4.2) |
| fetch-based `config.json` | Bundled config + TOML config file (Phase 2) |

## 9. Workspace & crate layout (Phase 1 input)

```
taqueti/
├── Cargo.toml          # workspace
├── taqueti-core/       # library — ALL Matrix logic, UI-agnostic: client, sync,
│                       #   store, settings, secrets. No tauri/dioxus deps.
├── taqueti-ui/         # Dioxus frontend crate (wasm32-unknown-unknown):
│                       #   renders core state, sends commands. No matrix-sdk deps.
├── src-tauri/          # Tauri shell: window, tray, notifications, updater, deep
│                       #   links; hosts taqueti-core natively; IPC bridge to UI
└── taqueti-cli/        # optional — headless debug binary reusing taqueti-core
```

Data flow: `matrix-rust-sdk` (in `taqueti-core`) → core store events → Tauri IPC → `taqueti-ui` (wasm) renders; UI actions → IPC commands → core. This keeps the UI-agnostic core promise: swapping the webview UI (or testing headless via the CLI) never touches Matrix logic.

### Platform, identity & CI

- **Target platform: Linux only for now** — Windows/macOS later, once parity is proven. Consequences: WebKitGTK is the only webview engine under test (§2 pitfalls), and Dioxus 0.8's Windows 7 drop is irrelevant for now.
- **App identifier: `dev.taqueti`** — the Tauri `identifier` behind bundle IDs and per-OS config/data directories.
- **Deep-link scheme: `taqueti://`** — registered via `tauri-plugin-deep-link` for redirect flows; SSO landed on the SDK's loopback server instead (§4.2), so the scheme is reserved for future redirects (e.g. QR login).
- **CI: GitHub Actions on `ubuntu-latest`** — `fmt` + `clippy` + tests on every push; extended with the Dioxus frontend build once the scaffold exists (Phase 1). A 3-OS matrix comes only with Windows/macOS targets.

## 10. Version pins (as of Phase 0)

| Crate | Pin | Why |
|---|---|---|
| `matrix-sdk` | ≥ 0.21.0 | Security fixes in 0.20.1/0.21 crypto line; MSRV 1.96 |
| `matrix-sdk-ui` | 0.21.x (lockstep) | Experimental — wrap behind core traits, pin exactly |
| `tauri` | 2.13.x | Stable line; tray/fixes landed in 2.13.1 |
| `dioxus` | 0.7.x (0.7.10) | 0.8 alpha in flight — migrate when stable |
| `dx` (CLI) | 0.7.10 | Must match the `dioxus` crate version exactly — dx errors on mismatched patch versions; `--interactive false` keeps `dx serve` non-interactive in `tauri dev` |
| `tauri-cli` | 2.13.1 | Matches the `tauri` pin; `cargo tauri dev/build/icon` |
| Rust toolchain | ≥ 1.96 (local: rustup stable 1.101) | matrix-sdk MSRV |

## 11. Risks & open questions (updated from PLAN.md)

- **Sliding-sync v4 churn**: SDK migration is in progress (meta #7465) — expect breaking API changes in `sliding_sync` through 2027. Mitigation: isolate behind `taqueti-core`; pin SDK versions.
- **Webview engine divergence**: Linux-only target for now means WebKitGTK is the sole engine — know the DMABUF workaround and the distro `webkit2gtk-4.1` dep. A 3-OS test matrix arrives with Windows/macOS targets.
- **Calls are the riskiest parity item** (confirmed): matrix-rust-rtc pulls libwebrtc, or embed widgets. Acceptable to ship v1.0 without.
- **Widget plumbing is DIY**: SDK gives `WidgetMachine`, not element's `WidgetApi` ergonomics.
- **Crypto UX volume**: the SDK does the protocol; the dialogs (SSSS, backup, verification, cross-signing reset, trust pinning) are all ours.
- **License: MIT — decided.** Verified Dec 2026 against crates.io: every planned dep is MIT/Apache-2.0/BSD/public-domain (`matrix-sdk`/`vodozemac` Apache-2.0, `ruma` MIT, `tauri`/`wry`/`dioxus`/`keyring` MIT-or-Apache, `comrak` BSD-2, SQLite public domain). Consequence: **no GPL deps in the distributed app** — e.g. `dioxus_emoji_picker` (GPL-3.0-or-later) is excluded; the picker is DIY on Unicode data (§2). element-web's AGPL doesn't apply: Taqueti reimplements behavior from the git-ignored `reference/` clone without copying code. Still to verify when Phase 13 lands: `matrix-rust-rtc` repo license (not on crates.io).
- **Open: matrix-sdk-ui adoption depth.** Phase 5 shipped without it — the core's own `TimelineWindow` (§4.4) covers grouping, echoes, reactions and edits; the experimental `Timeline` stays on the shelf until threads (Phase 9) or poll aggregation (`PollState`) justify the churn.
- **i18n volume**: plan for community contribution rather than full coverage day one (unchanged).
- **UI-agnostic core keeps a rewrite viable**: if webview performance disappoints, the core survives a native-UI rewrite (unchanged, now backed by the crate split in §9).
