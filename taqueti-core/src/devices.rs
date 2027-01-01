//! The account's sessions — the devices it is signed in on — and signing
//! out of them.
//!
//! Mirrors element-web's Sessions settings tab: the device list comes from
//! the homeserver (`GET /devices`), each device is enriched with whether it
//! is cross-signing verified (element's `isDeviceVerified`), and removing
//! devices ("sign out other sessions") goes through interactive auth — the
//! homeserver asks for the account password before it lets a session go.

use std::{collections::HashMap, time::SystemTime};

use matrix_sdk::Client;
use ruma::{
    OwnedDeviceId,
    api::client::{
        device::get_devices::v3::Request as GetDevicesRequest,
        uiaa::{AuthData, MatrixUserIdentifier, Password, UserIdentifier},
    },
};
use serde::Serialize;
use thiserror::Error;

/// One session the account is signed in on, as the homeserver reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionDevice {
    pub device_id: String,
    /// The name the device registered at login, if the server knows it.
    pub display_name: Option<String>,
    /// Where and when the session was last active, if the server reports it.
    pub last_seen_ip: Option<String>,
    pub last_seen_ts: Option<SystemTime>,
    /// The device Taqueti is running on right now.
    pub is_current: bool,
    /// Whether the device is cross-signed by a cross-signing key the user
    /// trusts — element's "verified session" flag. `None` when the crypto
    /// store has never seen the device (it published no encryption keys),
    /// which element renders as unverifiable rather than unverified.
    pub is_verified: Option<bool>,
}

/// List every device the account is signed in on.
pub async fn list_devices(client: &Client) -> Result<Vec<SessionDevice>, ListDevicesError> {
    let response = client
        .send(GetDevicesRequest::new())
        .await
        .map_err(|error| ListDevicesError::from_http(&error))?;

    let trust = device_trust(client).await;
    let current = client.device_id().map(|id| id.as_str());
    Ok(response
        .devices
        .into_iter()
        .map(|device| {
            let device_id = device.device_id.to_string();
            let is_current = current == Some(device.device_id.as_str());
            SessionDevice {
                device_id,
                display_name: device.display_name,
                last_seen_ip: device.last_seen_ip,
                last_seen_ts: device.last_seen_ts.and_then(|ts| ts.to_system_time()),
                is_current,
                is_verified: trust.get(device.device_id.as_str()).copied(),
            }
        })
        .collect())
}

/// The cross-signing verification status of every device the crypto store
/// knows about, keyed by device id.
///
/// Best-effort, like element: a client without crypto — or a store that
/// cannot be read — leaves every device unverifiable instead of failing the
/// whole list. The homeserver's device list is the primary data; the crypto
/// state only annotates it.
async fn device_trust(client: &Client) -> HashMap<String, bool> {
    let Some(user) = client.user_id() else {
        return HashMap::new();
    };
    let Ok(devices) = client.encryption().get_user_devices(user).await else {
        return HashMap::new();
    };
    devices
        .devices()
        .map(|device| {
            (
                device.device_id().to_string(),
                device.is_verified_with_cross_signing(),
            )
        })
        .collect()
}

/// Where the account stands on the two questions element's
/// unverified-session warnings gate on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SecurityStatus {
    /// The account's cross-signing keys are all present — without them
    /// there is nothing to verify devices against, and element shows no
    /// warnings at all.
    pub cross_signing_ready: bool,
    /// This device is itself cross-signing verified — warning an
    /// untrusted device about untrusted devices is noise, so element
    /// suppresses the bulk warning until this holds.
    pub current_device_trusted: bool,
}

/// The gates on the unverified-session warnings, mirroring
/// element's `DeviceListenerOtherDevices.recheck`.
pub async fn security_status(client: &Client) -> SecurityStatus {
    let cross_signing_ready = client
        .encryption()
        .cross_signing_status()
        .await
        .is_some_and(|status| status.is_complete());
    let current_device_trusted = match client.device_id() {
        Some(device) => device_trust(client)
            .await
            .get(device.as_str())
            .copied()
            .unwrap_or(false),
        None => false,
    };
    SecurityStatus {
        cross_signing_ready,
        current_device_trusted,
    }
}

/// Delete ("sign out of") the given devices.
///
/// Homeservers almost always require interactive auth for this: the first
/// attempt comes back 401 with the flows it accepts, and this retries with
/// the account password. A second 401 means the password did not satisfy
/// the server.
///
/// Only the password stage is handled — a server demanding captcha or email
/// for device deletion is beyond what Taqueti asks for now.
pub async fn delete_devices(
    client: &Client,
    password: &str,
    device_ids: &[String],
) -> Result<(), DeleteDevicesError> {
    let user = client.user_id().ok_or(DeleteDevicesError::NotLoggedIn)?;
    let ids: Vec<OwnedDeviceId> = device_ids
        .iter()
        .map(|id| OwnedDeviceId::from(id.as_str()))
        .collect();

    match client.delete_devices(&ids, None).await {
        Ok(_) => Ok(()),
        Err(error) => match error.as_uiaa_response() {
            Some(info) => {
                let mut auth = Password::new(
                    UserIdentifier::Matrix(MatrixUserIdentifier::new(user.as_str().to_owned())),
                    password.to_owned(),
                );
                auth.session = info.session.clone();

                client
                    .delete_devices(&ids, Some(AuthData::Password(auth)))
                    .await
                    .map_err(|rejected| match rejected.as_uiaa_response() {
                        // The server asked again: the password was wrong.
                        Some(_) => DeleteDevicesError::IncorrectPassword,
                        None => DeleteDevicesError::from_http(&rejected),
                    })?;
                Ok(())
            }
            None => Err(DeleteDevicesError::from_http(&error)),
        },
    }
}

#[derive(Debug, Error)]
pub enum ListDevicesError {
    #[error("could not reach the homeserver: {0}")]
    Unreachable(String),
    #[error("listing devices failed: {0}")]
    Server(String),
}

impl ListDevicesError {
    fn from_http(error: &matrix_sdk::HttpError) -> Self {
        match error {
            // The lazy versions probe caches its failure; look through it
            // so a transport error still counts as unreachable.
            matrix_sdk::HttpError::Cached(inner) => Self::from_http(inner),
            matrix_sdk::HttpError::Reqwest(_) => Self::Unreachable(error.to_string()),
            _ => Self::Server(error.to_string()),
        }
    }
}

#[derive(Debug, Error)]
pub enum DeleteDevicesError {
    #[error("the client is not signed in")]
    NotLoggedIn,
    #[error("incorrect password")]
    IncorrectPassword,
    #[error("could not reach the homeserver: {0}")]
    Unreachable(String),
    #[error("deleting devices failed: {0}")]
    Server(String),
}

impl DeleteDevicesError {
    fn from_http(error: &matrix_sdk::HttpError) -> Self {
        match error {
            // The lazy versions probe caches its failure; look through it
            // so a transport error still counts as unreachable.
            matrix_sdk::HttpError::Cached(inner) => Self::from_http(inner),
            matrix_sdk::HttpError::Reqwest(_) => Self::Unreachable(error.to_string()),
            _ => Self::Server(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_hs::{self, MockHomeserver};

    const DEVICES_OK: &str = r#"{"devices":[
        {"device_id":"DEV1","display_name":"Taqueti Desktop",
         "last_seen_ip":"203.0.113.9","last_seen_ts":1700000000000},
        {"device_id":"DEV2"}
    ]}"#;
    const UIA_PASSWORD: &str = r#"{"session":"uiaa-1","flows":[{"stages":["m.login.password"]}]}"#;

    #[tokio::test]
    async fn list_devices_reports_the_servers_session_list() {
        let mock = MockHomeserver::start();
        mock.route("/_matrix/client/v3/devices", 200, DEVICES_OK);
        let client = mock_hs::signed_in_client(&mock.base_url()).await;

        let devices = list_devices(&client).await.unwrap();

        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].device_id, "DEV1");
        assert_eq!(devices[0].display_name.as_deref(), Some("Taqueti Desktop"));
        assert_eq!(devices[0].last_seen_ip.as_deref(), Some("203.0.113.9"));
        assert!(devices[0].last_seen_ts.is_some());
        assert!(devices[0].is_current);
        assert_eq!(devices[1].device_id, "DEV2");
        assert_eq!(devices[1].display_name, None);
        assert!(!devices[1].is_current);
    }

    #[tokio::test]
    async fn list_devices_marks_verification_from_the_crypto_store() {
        let mock = MockHomeserver::start();
        mock.route("/_matrix/client/v3/devices", 200, DEVICES_OK);
        let client = mock_hs::signed_in_client(&mock.base_url()).await;

        let devices = list_devices(&client).await.unwrap();

        // The own device is in the crypto store, but without cross-signing
        // nothing is cross-signed yet — unverified, like element shows before
        // the account sets up cross-signing. (After a real bootstrap the
        // device signature only arrives with the next key query, which a
        // mock homeserver cannot produce — the real-server smoke run covers
        // the verified state.)
        assert_eq!(devices[0].is_verified, Some(false));
        // DEV2 never published encryption keys, so the store cannot tell.
        assert_eq!(devices[1].is_verified, None);
    }

    #[tokio::test]
    async fn security_status_gates_on_cross_signing_and_device_trust() {
        let mock = MockHomeserver::start();
        let client = mock_hs::signed_in_client(&mock.base_url()).await;

        // A fresh account has no cross-signing keys, and its own device
        // is not trusted yet: element shows no unverified-session
        // warnings until the account bootstraps cross-signing.
        let status = security_status(&client).await;
        assert!(!status.cross_signing_ready);
        assert!(!status.current_device_trusted);
    }

    #[tokio::test]
    async fn security_status_sees_a_bootstrapped_account() {
        let mock = MockHomeserver::start();
        mock.route(
            "/_matrix/client/v3/keys/query",
            200,
            r#"{"device_keys":{},"master_keys":{}}"#,
        );
        mock.route(
            "/_matrix/client/v3/keys/upload",
            200,
            r#"{"one_time_key_counts":{}}"#,
        );
        mock.route("/_matrix/client/v3/keys/signatures/upload", 200, "{}");
        // The device signing-key upload is the interactive-auth step.
        mock.route_sequence(
            "/_matrix/client/v3/keys/device_signing/upload",
            vec![(401, UIA_PASSWORD.to_string()), (200, "{}".to_string())],
        );
        let client = mock_hs::signed_in_client(&mock.base_url()).await;

        crate::encryption::bootstrap_cross_signing(&client, "w0rdpass")
            .await
            .unwrap();

        let status = security_status(&client).await;
        assert!(status.cross_signing_ready);
        // The device signature that would make this device trusted only
        // arrives with the key query bootstrap triggers, and the mock
        // answers it empty — the trusted state is covered by the
        // real-server smoke run, like the sessions list's flag.
        assert!(!status.current_device_trusted);
    }

    #[tokio::test]
    async fn delete_devices_succeeds_without_interactive_auth() {
        let mock = MockHomeserver::start();
        mock.route("/_matrix/client/v3/delete_devices", 200, "{}");
        let client = mock_hs::signed_in_client(&mock.base_url()).await;

        delete_devices(&client, "w0rdpass", &["DEV2".to_string()])
            .await
            .unwrap();

        let deletes = mock.requests_for("/_matrix/client/v3/delete_devices");
        assert_eq!(deletes.len(), 1);
        assert_eq!(deletes[0].method, "POST");
        assert!(deletes[0].body.contains("DEV2"));
    }

    #[tokio::test]
    async fn delete_devices_completes_the_password_uia_flow() {
        let mock = MockHomeserver::start();
        mock.route_sequence(
            "/_matrix/client/v3/delete_devices",
            vec![(401, UIA_PASSWORD.to_string()), (200, "{}".to_string())],
        );
        let client = mock_hs::signed_in_client(&mock.base_url()).await;

        delete_devices(&client, "w0rdpass", &["DEV2".to_string()])
            .await
            .unwrap();

        let deletes = mock.requests_for("/_matrix/client/v3/delete_devices");
        assert_eq!(deletes.len(), 2);
        // The retry carries the password and the UIA session the server handed out.
        assert!(deletes[1].body.contains("w0rdpass"));
        assert!(deletes[1].body.contains("uiaa-1"));
    }

    #[tokio::test]
    async fn delete_devices_rejects_a_wrong_password() {
        let mock = MockHomeserver::start();
        mock.route_sequence(
            "/_matrix/client/v3/delete_devices",
            vec![
                (401, UIA_PASSWORD.to_string()),
                (
                    401,
                    r#"{"session":"uiaa-1","flows":[{"stages":["m.login.password"]}],"errcode":"M_FORBIDDEN","error":"Incorrect password"}"#
                        .to_string(),
                ),
            ],
        );
        let client = mock_hs::signed_in_client(&mock.base_url()).await;

        let err = delete_devices(&client, "wrong", &["DEV2".to_string()])
            .await
            .unwrap_err();
        assert!(
            matches!(err, DeleteDevicesError::IncorrectPassword),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn delete_devices_reports_an_unreachable_homeserver() {
        let client = mock_hs::signed_in_client("http://127.0.0.1:1").await;

        let err = delete_devices(&client, "w0rdpass", &["DEV2".to_string()])
            .await
            .unwrap_err();
        assert!(matches!(err, DeleteDevicesError::Unreachable(_)), "{err:?}");
    }
}
