<p align="center">
  <img src="logo.png" alt="Taqueti logo" width="240">
</p>

<h1 align="center">Taqueti</h1>

<p align="center">🌮 A Matrix client inspired by <a href="https://element.io">Element</a>, written in Rust.</p>

Desktop Matrix client: a Tauri v2 shell, a Dioxus frontend rendered in the webview, and `matrix-rust-sdk` behind a UI-agnostic core. Linux only for now — see `PLAN.md` for the roadmap and `docs/architecture.md` for the decisions.

## What works today

Sign in to a homeserver: type its address and the app discovers the login
flows it offers, then sign in with a password or the server's SSO provider
(the system browser handles the redirect). Sessions survive restarts —
tokens live in the OS keyring, never in plaintext. The signed-in view lists
every device you are signed in on with last-seen info and whether it is
cross-signing verified, signs out individual
sessions (password-confirmed, as the homeserver requires), sets up
cross-signing so your devices can verify each other, and verifies a
session with the emoji-comparison flow element uses — an incoming request
raises a banner, and the comparison dialog walks you through matching
emojis and decimals. Unverified sessions raise element's warnings: a bulk
"You have unverified devices" toast when old ones exist (Review opens the
sessions dialog, Later snoozes a week) and a "New login. Was this you?"
toast when a device appears mid-session. Rooms that aren't encrypted get
element's warning and a confirmation for the irreversible choice to
enable encryption in place. Key backup guards the room keys themselves:
enabling it from the sessions dialog hands you a recovery key exactly once,
and a new device can restore the backup with that key — or your passphrase —
to decrypt history again. Signing out of Taqueti itself wipes local data.
After sign-in the app syncs (sliding sync where the homeserver supports
it, sync v2 otherwise) and shows the
room list: invites, favourites, DMs, spaces as folders, unread and mention
counts. The sidebar's + button creates a room through element's dialog —
name, topic, public or private with an alias, and end-to-end encryption on
by default — and selects it right away. The search button finds rooms:
paste an address (`#alias:domain` or `!roomid:domain`) to join it, or type
a term to search the public directory with paginated results. Invited
rooms open element's invite preview — who invited you and why — with
Accept and Decline. The room header's member count opens element's
People panel: roles, search, and power-level-gated remove, ban, and
invite actions. The gear beside it opens room settings — swap the
avatar, rename the room or set its topic, choose who can read the
history and whether guests may join, and manage the room's addresses.
Spaces organize the room list into folders: the + in the Spaces section
creates a public or private space, and a space row's ⋯ button manages
which rooms it lists. A member's Message button starts — or reuses — a
direct message with them. A joined room's ⋯ button marks it unread or
read, or leaves it after a confirming question.

Chatting works: open a room and the timeline loads with message grouping,
day separators, an unread divider, and reply quotes. Threaded messages
carry a reply-count chip under their root, kept fresh as replies arrive;
clicking the chip opens the thread in a panel beside the timeline — the
root pinned first, its replies below — the composer sends into the open
thread while it's open, and the room header's Threads button lists the
room's threads under an All/My filter. Clicking a reply quote jumps to
the quoted message, centred and highlighted; jumping to latest brings
the live edge back. Send messages with
markdown (a preview shows exactly what will send), `/me` emotes, reply,
edit, and react with emoji; your own sends show local echoes with
sending/failed states and a retry button. Images and stickers render as
media tiles: they download into a size-capped local cache behind a
blurhash placeholder, with download progress and a retry button on
failure. Clicking an image
opens a full-screen lightbox: pan, zoom, rotate, arrow-key navigation
across the room's images, and saving through the native file dialog.
Videos play with native controls behind a poster, audio and voice
messages get a player with a seek bar and waveform, animated images
carry the GIF badge and animate on hover, and file messages download
with one click into the native save dialog. The composer's attach
button uploads picked files behind a progress row; they land in the
timeline like any other media message. The sticker button opens a
picker with search and recents — pick one and it sends as a sticker
message, uploading once per session. The poll button creates a poll —
question and options — and poll tiles show vote bars once you've voted
or the poll has ended. Location messages show a pin you can click to
open the spot on OpenStreetMap. Messages carrying content-embedded link
previews show them as cards — banner image, title, and description —
below the text; the title opens the link. Event types this client does
not know show an unsupported-event line with a toggle for the raw event
source.
Typing notices go
out while you type, the room is marked read when you open it and when you
scroll to the bottom, and unsent drafts persist per room. Encrypted rooms
decrypt transparently: a message this device cannot decrypt — a missing
room key, say — stays in the timeline as an "unable to decrypt" row that
still carries its sender, and a shield beside the sender's name marks the
messages element warns about, with the reason in its tooltip.

## Workspace

| Crate | Role |
| --- | --- |
| `taqueti-core` | UI-agnostic Matrix core — all protocol logic; no Tauri/Dioxus deps |
| `taqueti-ui` | Dioxus frontend (wasm32), rendered in the webview |
| `src-tauri` | Tauri shell: window, menu, logging, IPC bridge |
| `taqueti-cli` | Headless debug binary |

## Prerequisites

- Rust via [rustup](https://rustup.rs), with the `wasm32-unknown-unknown` target
- Dioxus CLI: `cargo install dioxus-cli --version 0.7.10 --locked` (must match the `dioxus` crate version — dx rejects mismatched patch versions)
- Tauri CLI: `cargo install tauri-cli --version 2.13.1 --locked`
- Linux webview deps: `webkit2gtk-4.1`, `libsoup-3.0`, `javascriptcoregtk-4.1` (Arch: the `webkit2gtk-4.1` package)

## Build & run

```sh
cargo build                 # workspace: core, shell, cli
cargo test                  # workspace tests

cargo tauri dev             # desktop app with hot reload (dx serve + webview)
cargo tauri build           # release bundle

cargo run -p taqueti-cli    # headless debug binary
```

Logs rotate daily into `<data dir>/dev.taqueti/profiles/<profile>/logs/taqueti.log` — on Linux `~/.local/share/dev.taqueti/profiles/default/logs/` (or `$XDG_DATA_HOME/dev.taqueti/...`). `RUST_LOG` controls verbosity; the config's `logging.level` is the fallback when it is unset.

## Config & data

- Config file: `~/.config/dev.taqueti/config.toml` (or `$XDG_CONFIG_HOME/dev.taqueti/config.toml`) — written with defaults on first run; selects the profile, the media cache cap, and the fallback log level.
- Per-profile data: `~/.local/share/dev.taqueti/profiles/<profile>/` — logs, the app database, the media cache, and the SDK's SQLite store. Deleting that directory wipes the profile.