<p align="center">
  <img src="logo.png" alt="Taqueti logo" width="240">
</p>

<h1 align="center">Taqueti</h1>

<p align="center">🌮 A Matrix client inspired by <a href="https://element.io">Element</a>, written in Rust.</p>

Desktop Matrix client: a Tauri v2 shell, a Dioxus frontend rendered in the webview, and `matrix-rust-sdk` behind a UI-agnostic core. Linux only for now — see `PLAN.md` for the roadmap and `docs/architecture.md` for the decisions.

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

If the window renders blank on Linux while the app runs, WebKitGTK's DMA-BUF renderer may have failed to allocate GPU buffers (`Failed to create GBM buffer ... Invalid argument` in the log). The shell disables it itself on NVIDIA machines; elsewhere (VMs, unusual drivers), run with `WEBKIT_DISABLE_DMABUF_RENDERER=1`.

Logs rotate daily into `<data dir>/dev.taqueti/profiles/<profile>/logs/taqueti.log` — on Linux `~/.local/share/dev.taqueti/profiles/default/logs/` (or `$XDG_DATA_HOME/dev.taqueti/...`). `RUST_LOG` controls verbosity; the config's `logging.level` is the fallback when it is unset.

## Config & data

- Config file: `~/.config/dev.taqueti/config.toml` (or `$XDG_CONFIG_HOME/dev.taqueti/config.toml`) — written with defaults on first run; selects the profile, the media cache cap, and the fallback log level.
- Per-profile data: `~/.local/share/dev.taqueti/profiles/<profile>/` — logs, the app database, the media cache, and the SDK's SQLite store. Deleting that directory wipes the profile.