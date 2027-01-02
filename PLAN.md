# Taqueti — Development Plan

> **Status:** Phases 0–9 complete — **Milestone 1: usable chat** and **Milestone 2: private by default** reached. Stack & decisions in `docs/architecture.md`; smoke-test findings in `docs/smoke-tests.md`. Next: Phase 10.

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
- [x] **Decision A — desktop UI framework:** Tauri v2 + Dioxus (Rust UI in a webview) ← chosen; alternatives (TS/React frontend, Slint, iced) considered and ruled out
- [x] **Decision B — state layer:** `matrix-rust-sdk` (≥0.21) sync + an app-level store in `taqueti-core` that emits events to the UI; `matrix-sdk-ui` adopted as complement behind core traits
- [x] **Decision C — storage:** SQLite via the SDK's native store for events/state; OS keyring for tokens
- [x] Decide logging/error conventions (`tracing` + rotating files; `thiserror` in libs, `anyhow` in binaries)
- [x] Verify matrix-rust-sdk feature gaps vs matrix-js-sdk (widgets, calls, exotic state events) and record them — see `docs/architecture.md` §6
- [x] Write `docs/architecture.md` recording all decisions

## Phase 1 — Workspace & scaffolding

- [x] Toolchain setup: rustup + `wasm32-unknown-unknown` target; pinned `dioxus-cli` + `tauri-cli`; `webkit2gtk`/`libsoup`/`javascriptcoregtk` dev deps
- [x] Cargo workspace: `taqueti-core`, `taqueti-ui` (Dioxus frontend — wasm-only, excluded from the root workspace), `src-tauri` (Tauri shell), `taqueti-cli` for debugging — layout in `docs/architecture.md` §9
- [x] `matrix-sdk` 0.21.0 with features: e2e-encryption, sqlite, qrcode
- [x] UI framework set up: window (1000×700), File→Quit menu, devtools; hot reload via `dx serve`
- [x] CI: `fmt` + `clippy` + tests + wasm frontend build on every push (GitHub Actions, `ubuntu-latest`)
- [x] App identity: identifier `dev.taqueti`, deep links `taqueti://`, icon generated from `logo.png`, product name Taqueti, per-OS app-data directories
- [x] Structured logging with rotating log files (`tracing` + `tracing-appender`, daily rotation; shell + CLI)

## Phase 2 — Config, storage, secrets

- [x] Config file (TOML) with sane defaults; per-profile data directory
- [x] SQLite event/state cache via the SDK's native store
- [x] Tokens and keys in the OS keyring (`keyring` crate) — never plaintext
- [x] Media cache directory with size cap and eviction
- [x] Versioned schema migrations for future upgrades

## Phase 3 — Login & sessions

- [x] Homeserver input + `.well-known` discovery
- [x] Password login via the SDK's `MatrixAuth`
- [x] SSO login (browser-based OIDC flow) — reference: `reference/apps/web/src/components/structures/auth/`
- [ ] Interactive auth steps (captcha, email) in the login flow
- [x] Session persistence and resume on startup
- [x] Device list UI + "sign out other sessions" (per-device, password-confirmed)
- [x] Logout cleanup: token invalidation + SDK store and keyring wipe
- [x] Reference: `LoggedInView.tsx`, `auth/`

## Phase 4 — Sync & room list

- [x] Bootstrap `SyncService`: initial sync, incremental sync, reconnect with backoff
- [x] Implement sync version strategy (sliding sync MSC4186 primary, sync v2 fallback) — `docs/architecture.md` §3.1
- [x] Room list model: recency, unread/mention/notification counts, tags (favourite, low-priority), DM markers
- [x] Space tree in the sidebar (spaces as folders) with per-space room filtering
- [x] Room summary: name, avatar, topic, member count, encryption badge
- [x] Left panel UI: account switcher, room list, add-room button, filter bar
- [x] Reference: `LeftPanel.tsx`, `HomePage.tsx`

## Phase 5 — Timeline & messaging 🎯 *Milestone 1: usable chat*

- [x] Timeline with back-pagination on scroll
- [x] Event grouping: same-sender windows, day separators — reference: `grouper/`, `DateSeparatorWrapper.tsx`
- [x] Send text with markdown (`formatted_body`), local echo, queued/sent/failed states + retry
- [x] Replies (`m.in_reply_to`), edits (`m.replace`), reactions (`m.annotation`) with emoji picker
- [ ] Read receipts, typing notifications, presence (best effort)
- [x] Scroll UX: jump-to-latest, "N new messages" pill, unread divider
- [ ] Composer: draft persistence, markdown preview, emoji autocomplete, drag-and-drop target — reference: `FileDropTarget.tsx`, `AutocompleteInput.tsx`
- [ ] Timestamps, avatars, resolved display names, delivery indicators

## Phase 6 — Rich events & media

- [x] Image viewer with lightbox + blurhash placeholders
- [x] Upload/download queue with progress
- [x] Media handling: cache management
- [x] Audio playback; voice-message waveform metadata
- [x] Video playback, GIF autoplay behavior
- [x] Stickers and emotes
- [x] Polls (`m.poll`)
- [x] Location pins
- [x] Link previews (OpenGraph) and embeds
- [x] Fallback rendering for unknown event types (raw JSON view)

## Phase 7 — End-to-end encryption 🎯 *Milestone 2: private by default*

- [x] Enable crypto on the account; device tracking
- [x] Cross-signing: create keys, self-verify — reference: `CreateCrossSigning.ts`
- [x] Session verification: emoji decimal + verification request send/receive
- [x] Key backup: enable (recovery key + passphrase), restore, status checks — reference: `hooks/useKeyBackupStatus.ts`
- [x] Transparent encrypt/decrypt in the timeline; verified/unverified identity badges
- [x] Unverified-session warnings + "review all sessions" flow — reference: `hooks/useEncryptionStatus.ts`
- [x] Encrypted-room indicators; prompt to upgrade existing rooms

## Phase 8 — Rooms, spaces & people

- [x] Create room (public/private, encrypted-by-default, name/topic/alias) — reference: `createRoom.ts`
- [x] Room directory search + join by alias
- [x] Invites: accept/decline, preview inviter, decline with reason
- [x] Member panel: list, roles, power levels; moderation (kick/ban/invite/remove) gated by power level
- [x] Room settings: name, topic, avatar, history visibility, guest access, aliases
- [x] Space creation + hierarchy editing
- [x] DM flow: start DM from a user/profile, maintain `m.direct` account data
- [x] Leave/forget room, reject invite, mark unread/dm

## Phase 9 — Threads

- [x] Thread model: `m.thread` relations, root summaries (reply count, participants, latest activity)
- [x] Thread panel view (element's thread panel UX)
- [x] "All threads" view + per-room thread filter
- [x] Reply-in-thread from the composer (thread-mode toggle)
- [ ] Thread subscriptions/notifications
- [x] Jump between thread reply and original event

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