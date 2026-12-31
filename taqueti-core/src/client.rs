//! Building the Matrix client on the SDK's native SQLite store.

use std::path::Path;

use matrix_sdk::Client;
use thiserror::Error;

/// Build a [`Client`] whose state, event cache, media, and crypto data live
/// in the SDK-native SQLite store under `sdk_store_dir`.
///
/// Nothing here talks to the homeserver — login and sync (phases 3–4) drive
/// the returned client. Token refreshing is on: when the server issues
/// refresh tokens, the SDK exchanges them automatically and reports the
/// rotation through session changes. Store encryption is not enabled yet.
pub async fn build_client(
    homeserver_url: &str,
    sdk_store_dir: &Path,
) -> Result<Client, ClientError> {
    std::fs::create_dir_all(sdk_store_dir).map_err(|source| ClientError::CreateDir {
        path: sdk_store_dir.to_path_buf(),
        source,
    })?;

    let client = Client::builder()
        .homeserver_url(homeserver_url)
        .sqlite_store(sdk_store_dir, None)
        .handle_refresh_tokens()
        .build()
        .await?;
    Ok(client)
}

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("creating SDK store directory {path}: {source}")]
    CreateDir {
        path: std::path::PathBuf,
        source: std::io::Error,
    },
    #[error("building Matrix client: {0}")]
    Build(#[from] matrix_sdk::ClientBuildError),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Building a client is offline-safe: the SDK opens its store databases
    /// during build, which is what this verifies. The URL is never contacted.
    /// Run locally: `cargo test -- --ignored`.
    #[ignore]
    #[tokio::test]
    async fn sdk_store_databases_are_created() {
        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("sdk");

        let _client = build_client("http://127.0.0.1:9", &store_dir)
            .await
            .unwrap();

        for name in [
            "matrix-sdk-state.sqlite3",
            "matrix-sdk-event-cache.sqlite3",
            "matrix-sdk-media.sqlite3",
            "matrix-sdk-crypto.sqlite3",
        ] {
            assert!(
                store_dir.join(name).exists(),
                "missing store database {name}"
            );
        }
    }
}
