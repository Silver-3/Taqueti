//! Key backup and secret storage — the recovery method element calls it: a
//! server-side Megolm backup of room keys, guarded by a recovery key (or a
//! passphrase) kept in secret storage.
//!
//! The status read mirrors element-web's `useKeyBackupStatus`; the
//! operations are the SDK's `Recovery` facade. Enabling creates the backup
//! and the secret store in one step and hands back the recovery key exactly
//! once — a passphrase may additionally unlock restoration. Restoring
//! opens the store with a recovery key or passphrase and imports the
//! secrets, including the backup decryption key, again.

use matrix_sdk::{
    Client,
    encryption::{
        recovery::{RecoveryError, RecoveryState},
        secret_storage::SecretStorageError,
    },
};
use thiserror::Error;

/// Where the account stands with key backup. Element's `BackupStatus` minus
/// the variants Taqueti does not need: crypto is always on here, and the UI
/// shows its own loading state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BackupStatus {
    /// The backup is active and secret storage is set up.
    Active,
    /// The backup is active, but this device cannot restore the secrets.
    NoRecovery,
    /// The server holds a backup this device is not connected to.
    ServerBackupDisabled,
    /// Neither this device nor the server has a backup yet.
    None,
}

/// Report where the account stands with key backup, the way element does:
/// a backup this device is connected to first checks secret storage; an
/// unconnected device asks the server whether a backup exists at all.
pub async fn backup_status(client: &Client) -> Result<BackupStatus, BackupError> {
    let encryption = client.encryption();

    if encryption.backups().are_enabled().await {
        return Ok(match encryption.recovery().state() {
            RecoveryState::Enabled => BackupStatus::Active,
            _ => BackupStatus::NoRecovery,
        });
    }

    let exists = encryption
        .backups()
        .fetch_exists_on_server()
        .await
        .map_err(|error| BackupError::from_sdk(&error))?;
    Ok(if exists {
        BackupStatus::ServerBackupDisabled
    } else {
        BackupStatus::None
    })
}

/// Enable key backup and secret storage in one step, waiting for every room
/// key to reach the backup first. Returns the account's new recovery key —
/// the one and only time it is handed out. A passphrase, when given, becomes
/// an alternative to the key for [`restore_backup`].
pub async fn enable_backup(
    client: &Client,
    passphrase: Option<&str>,
) -> Result<String, BackupError> {
    let recovery = client.encryption().recovery();
    let enable = recovery.enable().wait_for_backups_to_upload();
    let enable = match passphrase {
        Some(passphrase) => enable.with_passphrase(passphrase),
        None => enable,
    };
    enable.await.map_err(BackupError::from_recovery)
}

/// Restore the account's secrets from the server with a recovery key or
/// passphrase — the way a device that never set up recovery gets its room
/// keys back.
pub async fn restore_backup(client: &Client, recovery_key: &str) -> Result<(), BackupError> {
    client
        .encryption()
        .recovery()
        .recover(recovery_key)
        .await
        .map_err(BackupError::from_recovery)
}

#[derive(Debug, Error)]
pub enum BackupError {
    #[error(
        "a key backup already exists on the server — restore it with your recovery key instead"
    )]
    BackupExists,
    #[error("this account has no secret storage to restore from")]
    NoSecretStorage,
    #[error("incorrect recovery key or passphrase")]
    IncorrectKey,
    #[error("could not reach the homeserver: {0}")]
    Unreachable(String),
    #[error("key backup failed: {0}")]
    Server(String),
}

impl BackupError {
    fn from_recovery(error: RecoveryError) -> Self {
        match error {
            RecoveryError::BackupExistsOnServer => Self::BackupExists,
            RecoveryError::SecretStorage(error) => match error {
                // The key could not be decoded or verified against the
                // account's stored key info: wrong key or passphrase.
                SecretStorageError::SecretStorageKey(_) => Self::IncorrectKey,
                SecretStorageError::MissingKeyInfo { .. } => Self::NoSecretStorage,
                other => Self::Server(other.to_string()),
            },
            RecoveryError::Sdk(error) => Self::from_sdk(&error),
        }
    }

    fn from_sdk(error: &matrix_sdk::Error) -> Self {
        match error {
            matrix_sdk::Error::Http(http) => Self::from_http(http),
            _ => Self::Server(error.to_string()),
        }
    }

    fn from_http(error: &matrix_sdk::HttpError) -> Self {
        match error {
            matrix_sdk::HttpError::Reqwest(_) => Self::Unreachable(error.to_string()),
            _ => Self::Server(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_hs::MockHomeserver;

    const NOT_FOUND: &str = r#"{"errcode":"M_NOT_FOUND","error":"backup not found"}"#;
    /// The version endpoint's wire format carries the backup's auth data
    /// alongside the algorithm, count, etag, and version.
    const BACKUP_INFO: &str = r#"{"algorithm":"m.megolm.v1.aes-sha2","auth_data":{"public_key":"mockbackupkey"},"count":0,"etag":"mock-etag","version":"1"}"#;
    /// Every secret-storage and backup account-data write lands under the
    /// user's account-data prefix.
    const ACCOUNT_DATA: &str = "/_matrix/client/v3/user/@alice:example.org/account_data/";

    #[tokio::test]
    async fn status_is_none_when_no_backup_exists_anywhere() {
        let mock = MockHomeserver::start();
        mock.route("/_matrix/client/v3/room_keys/version", 404, NOT_FOUND);
        let client = crate::mock_hs::signed_in_client(&mock.base_url()).await;

        assert_eq!(backup_status(&client).await.unwrap(), BackupStatus::None);
    }

    #[tokio::test]
    async fn status_reports_a_server_backup_this_device_is_not_connected_to() {
        let mock = MockHomeserver::start();
        mock.route("/_matrix/client/v3/room_keys/version", 200, BACKUP_INFO);
        let client = crate::mock_hs::signed_in_client(&mock.base_url()).await;

        assert_eq!(
            backup_status(&client).await.unwrap(),
            BackupStatus::ServerBackupDisabled
        );
    }

    #[tokio::test]
    async fn enable_creates_the_backup_and_returns_a_recovery_key() {
        let mock = MockHomeserver::start();
        // The existence check (GET) precedes the creation (POST) on the
        // same path, and the mock routes on path alone.
        mock.route_sequence(
            "/_matrix/client/v3/room_keys/version",
            vec![
                (404, NOT_FOUND.to_string()),
                (200, r#"{"version":"1"}"#.to_string()),
            ],
        );
        mock.route_prefix(ACCOUNT_DATA, 200, "{}");
        let client = crate::mock_hs::signed_in_client(&mock.base_url()).await;

        let key = enable_backup(&client, Some("w0rdpass")).await.unwrap();
        assert!(!key.is_empty());

        let versions = mock.requests_for("/_matrix/client/v3/room_keys/version");
        assert!(
            versions.iter().any(|request| request.method == "POST"
                && request
                    .body
                    .contains("m.megolm_backup.v1.curve25519-aes-sha2")),
            "{versions:?}"
        );
    }

    #[tokio::test]
    async fn enable_refuses_when_a_backup_already_exists() {
        let mock = MockHomeserver::start();
        mock.route("/_matrix/client/v3/room_keys/version", 200, BACKUP_INFO);
        let client = crate::mock_hs::signed_in_client(&mock.base_url()).await;

        let err = enable_backup(&client, None).await.unwrap_err();
        assert!(matches!(err, BackupError::BackupExists), "{err:?}");
    }

    #[tokio::test]
    async fn restore_reports_an_account_without_secret_storage() {
        let mock = MockHomeserver::start();
        mock.route_prefix(ACCOUNT_DATA, 404, NOT_FOUND);
        let client = crate::mock_hs::signed_in_client(&mock.base_url()).await;

        let err = restore_backup(&client, "EsDc SomeRecoveryKey")
            .await
            .unwrap_err();
        assert!(matches!(err, BackupError::NoSecretStorage), "{err:?}");
    }
}
