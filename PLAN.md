# Taqueti — Development Plan

> **Status:** Phases 0–6 complete (2027-01-01) — **Milestone 1: usable chat** reached; Phase 6 adds rich events & media: image lightbox + blurhash, upload/download queue, audio/video/GIF playback, stickers, polls, location pins, content-embedded link previews, and the unknown-event fallback. Stack decided in `docs/architecture.md`, scaffolding built and smoke-tested (workspace, Tauri shell, Dioxus UI, CI), config/storage/secrets in `taqueti-core` (§4.1), login & sessions end-to-end (§4.2), sync + room list + left panel (§4.3), timeline + messaging (§4.4). Next: Phase 7. Don't redo Phase 0–6 work.

> **Goal:** re-create [element-web](https://github.com/element-hq/element-web) as a desktop Matrix client written in Rust.
>
> **Reference:** `reference/` holds a clone of element-hq/element-web (git-ignored). It is the source of truth for behavior, UI, and feature coverage — check it before inventing anything.

## Ground rules

- **UI-agnostic core:** all Matrix logic lives in `taqueti-core`; the UI layer only renders state and sends commands.
- **Parity over novelty:** every feature is first defined by "what does element-web do here?"
- **Ship in phases:** each phase ends with a buildable, demoable app.

---

## Phase 0 — Research & stack decisions

- [x] Study element-web's structure: `reference/apps/web/src/components/structures/` (`MatrixChat.tsx`, `LoggedInView.tsx`, `LeftPanel.tsx`), `reference/packages/` (`module-api`, `shared-components`), `reference/modules/`
- [x] Catalog the feature surface to replicate (login, timeline, E2EE, spaces, threads, widgets, calls, settings, i18n)
- [x] **Decision A — desktop UI framework:**
  - [x] **Tauri v2 + Dioxus (Rust UI in a webview)** ← chosen: Rust-only codebase, web rendering for element parity (Tauri 2.13.x + Dioxus 0.7.x WASM, create-tauri-app dioxus-template shape)
  - [x] Alternative: Tauri v2 + TS/React frontend — fastest parity, but the UI is not Rust (kept as escape hatch)
  - [x] Alternative: Slint — ruled out: read-only rich text, no bottom-anchored chat list
  - [x] Alternative: iced — ruled out: no stable release in ~12 months, everything hand-rolled
- [x] **Decision B — state layer:** `matrix-rust-sdk` (≥0.21) sync + an app-level store in `taqueti-core` that emits events to the UI; `matrix-sdk-ui` adopted as complement behind core traits
- [x] **Decision C — storage:** SQLite via the SDK's native store for events/state; OS keyring for tokens
- [x] Decide logging/error conventions (`tracing` + rotating files; `thiserror` in libs, `anyhow` in binaries)
- [x] Verify matrix-rust-sdk feature gaps vs matrix-js-sdk (widgets, calls, exotic state events) and record them — see `docs/architecture.md` §6; sync strategy decided: sliding sync (MSC4186) primary, sync v2 fallback (§3.1)
- [x] Write `docs/architecture.md` recording all decisions

## Phase 1 — Workspace & scaffolding

- [x] Toolchain setup: rustup + `wasm32-unknown-unknown` target; pinned `dioxus-cli` 0.7.10 (dx rejects mismatched patch versions against the `dioxus` crate) + `tauri-cli` 2.13.1; `webkit2gtk-4.1`/`libsoup-3.0`/`javascriptcoregtk-4.1` dev deps were already installed
- [x] Cargo workspace: `taqueti-core`, `taqueti-ui` (Dioxus frontend — wasm-only, excluded from the root workspace), `src-tauri` (Tauri shell), `taqueti-cli` for debugging — layout in `docs/architecture.md` §9; replaces the hello-world root package
- [x] `matrix-sdk` 0.21.0 with features: e2e-encryption, sqlite, qrcode — note: `image-proc` was removed from the SDK; thumbnails are app-side
- [x] UI framework set up: window (1000×700), File→Quit menu, devtools (`tauri/devtools` feature); hot reload via `dx serve`
- [x] CI: `fmt` + `clippy` + tests + wasm frontend build on every push (GitHub Actions, `ubuntu-latest`; Linux-only target, `docs/architecture.md` §9)
- [x] App identity: identifier `dev.taqueti`, deep links `taqueti://` (`tauri-plugin-deep-link`), icon generated from `logo.png` (`cargo tauri icon`), product name Taqueti, per-OS app-data directories (`docs/architecture.md` §9)
- [x] Structured logging with rotating log files (`tracing` + `tracing-appender`, daily rotation; shell + CLI)

## Phase 2 — Config, storage, secrets

- [x] Config file (TOML) with sane defaults; per-profile data directory
- [x] SQLite event/state cache via the SDK's native store
- [x] Tokens and keys in the OS keyring (`keyring` crate) — never plaintext
- [x] Media cache directory with size cap and eviction
- [x] Versioned schema migrations for future upgrades

## Phase 3 — Login & sessions

- [x] Homeserver input + `.well-known` discovery
- [x] Password login via the SDK's `MatrixAuth` (`client.matrix_auth()` — 0.21 has no `AuthenticationService`)
- [x] SSO login (browser-based OIDC flow) — reference: `reference/apps/web/src/components/structures/auth/`
- [ ] Interactive auth steps (captcha, email) in the login flow — UIA is implemented for device deletion (password stage) only; login-time UIA is still open
- [x] Session persistence and resume on startup
- [x] Device list UI + "sign out other sessions" (per-device, password-confirmed)
- [x] Logout cleanup: token invalidation + SDK store and keyring wipe (stopping sync joins the logout call in Phase 4, once a SyncService exists)
- [x] Reference: `LoggedInView.tsx`, `auth/`

> Phase 3 testing note: core logic is unit-tested against a mock homeserver; the shell commands, the login screen, and the SSO browser round-trip have no headless test yet — smoke-test them with `cargo tauri dev` against a real homeserver.

## Phase 4 — Sync & room list

- [x] Bootstrap `SyncService`: initial sync, incremental sync, reconnect with backoff
- [x] Implement sync version strategy (decided in Phase 0: sliding sync MSC4186 primary via `VersionBuilder::Discover`, sync v2 fallback — `docs/architecture.md` §3.1)
- [x] Room list model: recency, unread/mention/notification counts, tags (favourite, low-priority), DM markers
- [x] Space tree in the sidebar (spaces as folders) with per-space room filtering
- [x] Room summary: name, avatar, topic, member count, encryption badge
- [x] Left panel UI: account switcher, room list, add-room button, filter bar
- [x] Reference: `LeftPanel.tsx`, `HomePage.tsx`

> Phase 4 testing note: sync (both modes, reconnect, fatal auth, session reset), room list and space tree are unit-tested against a mock homeserver; the shell's sync wiring (events, drain task) and the left panel UI have no headless test yet — smoke-test them with `cargo tauri dev` against a real homeserver. A Phase 4 smoke run against a real MSC4186 server confirmed sliding-sync negotiation and the room list; findings and expected log noise are in `docs/smoke-tests.md`.

## Phase 5 — Timeline & messaging 🎯 *Milestone 1: usable chat*

- [x] Timeline with back-pagination on scroll — windowed (`WINDOW_LIMIT` cap), not DOM-virtualized; revisit if long rooms lag
- [x] Event grouping: same-sender windows, day separators — reference: `grouper/`, `DateSeparatorWrapper.tsx`
- [x] Send text with markdown (`formatted_body`), local echo, queued/sent/failed states + retry
- [x] Replies (`m.in_reply_to`), edits (`m.replace`), reactions (`m.annotation`) with emoji picker — reaction removal/toggle deferred (needs redaction; aggregated senders are display names, not IDs)
- [x] Read receipts, typing notifications, presence (best effort) — fully-read marker + read receipts sent; presence not implemented
- [x] Scroll UX: jump-to-latest, "N new messages" pill, unread divider
- [x] Composer: draft persistence, markdown preview, emoji autocomplete, drag-and-drop target — reference: `FileDropTarget.tsx`, `AutocompleteInput.tsx` — DnD deferred to Phase 6 (no upload pipeline yet); autocomplete is a curated shortcode set, not the full Unicode dataset
- [x] Timestamps, avatars, resolved display names, delivery indicators

> Phase 5 testing note: markdown rendering, the timeline window (grouping, echoes, retry, reactions, replies, edits), and the send path are unit-tested against a mock homeserver; the shell's timeline hub (observers, live-event merge) and the timeline/composer UI have no headless test yet — smoke-test them with `cargo tauri dev` against a real homeserver.

## Phase 6 — Rich events & media

- [x] Image viewer with lightbox + blurhash placeholders
- [x] Upload/download queue with progress — cancel deferred
- [x] Media handling: cache management; open-with / reveal-in-folder are element's desktop-only actions with no web counterpart (rows are download-only)
- [x] Audio playback; voice-message waveform metadata
- [x] Video playback, GIF autoplay behavior
- [x] Stickers and emotes — bundled hand-drawn SVG set with an upload-once picker
- [x] Polls (`m.poll`) — send/disclose/vote/tally
- [x] Location pins — static pin tile opening OpenStreetMap (no embedded map)
- [x] Link previews (OpenGraph) and embeds — content-embedded bundles (MSC4095 + beeper); server `preview_url` fetching out of scope
- [x] Fallback rendering for unknown event types (raw JSON view) — element hides unknown events behind a dev toggle; Taqueti always shows the row with an "Event source" toggle

## Phase 7 — End-to-end encryption 🎯 *Milestone 2: private by default*

- [x] Enable crypto on the account; device tracking — `e2ee` + `to_device` extensions in sliding sync; the sessions list carries element's tri-state cross-signing verification flag from the crypto store
- [x] Cross-signing: create keys, self-verify — reference: `CreateCrossSigning.ts` — bootstrap via the SDK's `bootstrap_cross_signing_if_needed` with the password UIA retry; trigger is a sessions-dialog button until a security screen exists
- [x] Session verification: emoji decimal + verification request send/receive — flow registry, to-device discovery, and SAS ops in `taqueti-core/src/verification.rs`; shell commands plus the incoming-request banner, the sessions-dialog Verify button, and the SAS dialog in the UI (QR transitions stop tracking — SAS only for now)
- [x] Key backup: enable (recovery key + passphrase), restore, status checks — status/enable/restore in `taqueti-core/src/recovery.rs` mirroring element's `useKeyBackupStatus`; the sessions dialog carries the setup and restore prompts and shows the recovery key once
- [x] Transparent encrypt/decrypt in the timeline; verified/unverified identity badges — undecryptable events stay as a sender row carrying element's failure copy, and decrypted events carry the SDK's lax shield state (element's tooltip copy) beside the sender's name
- [x] Unverified-session warnings + "review all sessions" flow — reference: `device-listener/DeviceListenerOtherDevices.ts` — bulk "You have unverified devices" and per-new-device "New login. Was this you?" toasts, gated on cross-signing readiness and this device's trust; Review/No open the sessions dialog, Later snoozes a week
- [x] Encrypted-room indicators; prompt to upgrade existing rooms — the room list lock badge was already in; the prompt is the timeline bubble ("End-to-end encryption isn't enabled") with element's irreversible confirmation, sending `m.room.encryption` (Megolm); public rooms skip the bubble, invites get no button

## Phase 8 — Rooms, spaces & people

- [x] Create room (public/private, encrypted-by-default, name/topic/alias) — reference: `createRoom.ts` — element's dialog copy and defaults (private preset, guests allowed, invited history visibility for private rooms); joining by alias arrives with the directory bullet
- [x] Room directory search + join by alias — element's spotlight's public-rooms tab: `POST /publicRooms` with a `generic_search_term` filter, paginated; join rides `POST /join/{roomIdOrAlias}` after the directory resolves an alias
- [x] Invites: accept/decline, preview inviter — element's decline sends no reason, so "decline with reason" is the preview showing the inviter's reason behind element's View-message toggle
- [x] Member panel: list, roles, power levels; moderation (kick/ban/invite/remove) gated by power level — element's People panel: joined+invited list sorted by power level, role badges, search, power-gated kick/ban/invite dialogs; unban and the banned-users list wait on the Roles settings tab
- [x] Room settings: name, topic, avatar, history visibility, guest access, aliases — profile (avatar, name, topic) + security (history visibility, guest access) + addresses (canonical + local directory) land via the room-header gear; name/topic save on the button, avatar, security, and addresses apply immediately
- [x] Space creation + hierarchy editing — element's dedicated space flow (`createSpace` in `createRoom.ts` + `SpaceCreateMenu.tsx`): `creation_content.type = "m.space"` (no top-level room_type), admins-only timeline writes (`events_default: 100`), invites admin-only when private / open when public, world_readable history for public + invited for private, never encrypted; children via `m.space.child` state events (removal sends empty content — a `via`-less event stops being a child), hierarchy edited from a per-space manage dialog; the `/hierarchy` manage view, order/suggested, `m.space.parent` reciprocity, and the creation wizard are deferred
- [x] DM flow: start DM from a user/profile, maintain `m.direct` account data — element's `startDm` shows no dialog: reuse the `m.direct`-marked room or create one (trusted-private preset, private visibility, the user invited, `is_direct`, guests allowed, invited history, encrypted); the SDK's `create_room` writes `m.direct` itself when the request is direct with an invite; the entry is a per-member "Message" action in the People panel; element's device-key encryption check and the user-profile entry point are deferred
- [x] Leave/forget room, reject invite, mark unread/dm — element's room-menu lifecycle: leave behind element's "Leave 'X'?" confirmation (only-person warning included) via the SDK, which counts a Forbidden answer as already left; forget for left/banned rooms (core + shell; its entry waits on a left-rooms surface — the list only shows joined/invited/knocked rooms); reject invite via the timeline banner's Decline (the SDK auto-forgets declined invites); mark unread/read via the `m.marked_unread` room account data — mark as read is element's `clearRoomNotification`, whose receipt + fully-read-marker half activates when the event cache's latest-event feed lands — plus a marked-unread dot in the row badges; element's admin/moderator leave warnings and the rejoin warning are deferred

## Phase 9 — Threads

- [x] Thread model: `m.thread` relations, root summaries (reply count, participants, latest activity) — `m.thread` relations resolve to timeline relations (the thread's root plus its `m.in_reply_to` fallback; the legacy `io.element.thread` wire form lands on the same variant), and replies render inline as element shows them; the root summary — reply count, the signed-in user's participation, the latest message's ID and body — reads the server's bundled aggregation (`unsigned["m.relations"]["m.thread"]`), with element's reply-count chip ("1 reply" / "N replies" + preview) under the root bubble; taqueti has no event cache, so live replies re-derive the count in the window — the server does not re-emit roots already delivered — and a root outside the window keeps its fetched count until re-fetch
- [x] Thread panel view (element's thread panel UX) — clicking a root's chip opens the thread in a panel beside the timeline: the root event pinned first, its replies below (backward pagination like the room timeline, reactions and edits included), live replies joining through a shell-side thread observer; read-only for now — the composer and the "Reply in thread" action land with the reply-in-thread bullet
- [x] "All threads" view + per-room thread filter — the room header's Threads button opens the room's thread list in the side panel: roots in most-recent-activity order under element's "Show: All threads / My threads" filter (the SDK's `list_threads` include filter), rows carrying the root's reply chip, a click opening the thread with the way back to the list, and bottom pagination paging in older-activity threads
- [x] Reply-in-thread from the composer (thread-mode toggle) — with the thread panel open, the composer sends into the thread: element's thread-composer wire shape (`m.thread` relation, the thread's latest event as the `m.in_reply_to` fallback, `is_falling_back` set), the echo lands in both windows so the panel shows it at once, and a failed send retries back into the thread; a reply target takes precedence and composes against the room timeline
- [ ] Thread subscriptions/notifications — deferred to Phase 11: element has no per-thread subscription UI to be parity with (its thread notifications are MSC3773 room badges and the Threads Activity Centre, both blocked on unread metadata rust-sdk 0.21 doesn't expose), and a subscription toggle would write server state nothing reads until notifications exist; matrix-sdk 0.21 does expose MSC4306 subscriptions (`Room::subscribe_thread`/`unsubscribe_thread`, capability-gated on `ThreadingSupport` and the server's `org.matrix.msc4306` flag) — adopt them with Phase 11's notification routing, where they finally have an effect
- [x] Jump between thread reply and original event — clicking a quote tile jumps to the quoted message, element's reply-tile permalink: the event centres in the timeline and carries a highlight that stays until the reader jumps to latest — which then refetches the live edge, element's jump-to-live; an unloaded event fetches a `/context` page (twenty events each side) that replaces the window, re-anchoring pagination; the thread panel centres a loaded reply in the panel, anything else jumps in the main timeline; and the fallback relation (`is_falling_back`) never renders a quote, element's `shouldDisplayReply` rule — only genuine in-thread replies quote

## Phase 10 — Search, pins & navigation

- [ ] In-room message search (SDK search + local index)
- [ ] Global quick switcher (Ctrl+K): rooms, people, messages
- [ ] Pinned messages: add/remove, panel, jump-to-event
- [ ] Context menus on events: reply, edit, copy, permalink, report — reference: `ContextMenu.tsx`
- [ ] `matrix.to` permalink handling: open links in the app
- [ ] Keyboard shortcut map (parity pass against element's shortcuts)

## Phase 11 — Notifications & desktop integration

- [ ] Desktop notifications (`notify` crate) with per-rule config (mentions, keywords, members, rooms)
- [ ] Unread/mention counts → taskbar/dock badge; tray icon with overlays
- [ ] Notification sounds (send/receive/keyword) + per-room mute
- [ ] Do-not-disturb / notifications-off mode
- [ ] Focus behavior: raise window on notification click without stealing focus
- [ ] Launch at login (opt-in)
- [ ] Global notifications panel (parity: element's notification list)

## Phase 12 — Settings, themes & i18n

- [ ] Settings store with per-level overrides (user, device, room, account) — reference: `reference/apps/web/src/settings/` (`SettingsStore.ts`, `SettingLevel.ts`)
- [ ] Settings pages: appearance (light/dark/system, custom colors, timeline density), chat (font size, send-on-enter), privacy, sidebar, labs/feature flags
- [ ] Theme engine with dark-mode parity
- [ ] i18n: pick a Rust i18n approach, extract strings, ship `en` first, structure for community translations
- [ ] Profile editing: display name, avatar upload, about
- [ ] Account settings: devices, 3PIDs (email/phone), per-room notification settings
- [ ] About page: version, licenses
- [ ] Widgets directory awareness — reference: `reference/apps/web/src/widgets/`, `modules/widget-lifecycle`

## Phase 13 — Calls & widgets *(stretch)*

- [ ] Evaluate approach: Jitsi widget embed vs native WebRTC (`webrtc` crate / matrix-sdk-rtc)
- [ ] 1:1 voice/video calls: ring, accept/decline, mute, camera toggle, hang up
- [ ] `m.call.*` events in the timeline, ringtone, busy handling — reference: `hooks/useCall.ts`
- [ ] Group calls via Jitsi widget (parity: element uses widgets for conferences)
- [ ] Widget API foundation: iframe embedding, permissions, lifecycle

## Phase 14 — Packaging, release & auto-update

- [ ] Bundle config: Linux (AppImage, deb, rpm), Windows (msi/nsis), macOS (dmg)
- [ ] Platform icons generated from `logo.png`
- [ ] CHANGELOG.md + versioning discipline
- [ ] CI release pipeline: tag → build → GitHub Release artifacts
- [ ] Auto-update via the framework's updater
- [ ] Code signing / notarization where certificates allow
- [ ] Opt-in, privacy-respecting crash reporting

## Phase 15 — QA, performance & parity audit 🎯 *Milestone 3: v1.0*

- [ ] Unit tests: grouping, tags, notification rules, media queue
- [ ] Integration tests against a local Synapse (docker-compose in-repo)
- [ ] E2E smoke test: login → join → send → receive
- [ ] Performance pass: 10k-event room scroll, startup < 2s, memory budget
- [ ] Accessibility: keyboard navigation, screen-reader labels, contrast, font scaling
- [ ] Parity audit: walk every element-web settings page and room menu; log gaps
- [ ] Security review: token storage, webview CSP, media sandboxing
- [ ] Docs: README with screenshots, user guide, CONTRIBUTING
- [ ] Tag and publish v1.0.0

---

## Milestones

| Milestone | Gate | Phases |
|---|---|---|
| M1 — Usable chat | login, room list, timeline, send/receive | 0–5 |
| M2 — Private by default | E2EE with verification + key backup | 6–7 |
| M3 — Element parity core | spaces, threads, search, notifications, settings | 8–12 |
| M4 — v1.0 | calls/widgets (stretch), packaging, QA | 13–15 |

## Risks & open questions

- **SDK gaps:** verified in Phase 0 (`docs/architecture.md` §6) — widgets need DIY plumbing over `WidgetMachine`; calls live in `matrix-rust-rtc`, not the SDK; search is local-index-only. Defer where noted.
- **Sync strategy:** decided in Phase 0 — sliding sync (MSC4186) primary, sync v2 fallback; expect SDK API churn during the stable-v4 migration.
- **Calls** are the riskiest parity item — acceptable to ship v1.0 without them.
- **i18n volume:** element-web has dozens of locales; plan for community contribution rather than full coverage day one.
- **UI framework choice** (Decision A: Tauri v2 + Dioxus) is load-bearing: if webview performance disappoints, the UI-agnostic core keeps a native-UI rewrite viable.
- **License: MIT** (decided) — all planned deps verified compatible (crates.io, Dec 2026); no GPL deps in the distributed app, so the emoji picker is DIY on Unicode data (`docs/architecture.md` §11).
