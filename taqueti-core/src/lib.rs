//! Taqueti's UI-agnostic core: every piece of Matrix logic — client, sync,
//! store, settings, secrets — lives here. The crate has no Tauri or Dioxus
//! dependencies: the shell (`src-tauri`) hosts it natively, the CLI
//! (`taqueti-cli`) drives it headless, and the frontend only renders state
//! and sends commands.

pub mod auth;
pub mod client;
pub mod config;
pub mod db;
pub mod devices;
pub mod dms;
pub mod encryption;
pub mod markdown;
pub mod media;
pub mod media_cache;
pub mod members;
pub mod paths;
pub mod presence;
pub mod recovery;
pub mod room_aliases;
pub mod room_list;
pub mod room_settings;
pub mod rooms;
pub mod secrets;
pub mod sending;
pub mod session;
pub mod spaces;
pub mod stickers;
pub mod storage;
pub mod sync;
pub mod timeline;
pub mod verification;

#[cfg(test)]
mod mock_hs;

/// The Matrix SDK this core is built on. Re-exported because `taqueti-core`
/// owns the SDK dependency — the shell and CLI reach SDK types through here.
pub use matrix_sdk;

/// Tauri identifier behind bundle IDs and per-OS config/data directories.
pub const APP_IDENTIFIER: &str = "dev.taqueti";

/// Deep-link scheme for SSO/OIDC redirects (`taqueti://`).
pub const DEEP_LINK_SCHEME: &str = "taqueti";

/// Core crate version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_constants() {
        assert_eq!(APP_IDENTIFIER, "dev.taqueti");
        assert_eq!(DEEP_LINK_SCHEME, "taqueti");
        assert!(!VERSION.is_empty());
    }
}
