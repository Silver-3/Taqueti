//! The account's cross-signing identity — the master, self-signing, and
//! user-signing keys that let the user's devices verify one another — and
//! bootstrapping it.
//!
//! Mirrors element-web's `createCrossSigning`: the keys are created locally
//! and uploaded, and the homeserver usually demands interactive auth for the
//! signing-key upload, so the first attempt goes out unauthenticated and is
//! retried with the account password. Bootstrapping also self-verifies the
//! account — the signature chain is created and trusted in the same step.

use matrix_sdk::Client;
use ruma::api::client::uiaa::{AuthData, MatrixUserIdentifier, Password, UserIdentifier};
use thiserror::Error;

/// Create the account's cross-signing keys, if it does not have them yet.
///
/// An account that already bootstrapped cross-signing is left untouched: the
/// SDK only creates keys when the user never did. Homeservers almost always
/// require interactive auth for the signing-key upload: the first attempt
/// comes back 401 with the flows it accepts, and this retries with the account
/// password. A second 401 means the password did not satisfy the server.
///
/// Only the password stage is handled — a server demanding captcha or email
/// is beyond what Taqueti asks for now.
pub async fn bootstrap_cross_signing(
    client: &Client,
    password: &str,
) -> Result<(), CrossSigningError> {
    let user = client.user_id().ok_or(CrossSigningError::NotLoggedIn)?;

    match client
        .encryption()
        .bootstrap_cross_signing_if_needed(None)
        .await
    {
        Ok(()) => Ok(()),
        Err(error) => match error.as_uiaa_response() {
            Some(info) => {
                let mut auth = Password::new(
                    UserIdentifier::Matrix(MatrixUserIdentifier::new(user.as_str().to_owned())),
                    password.to_owned(),
                );
                auth.session = info.session.clone();

                // Retry directly rather than through `..._if_needed`: the
                // existence check already ran, and re-running it would only
                // repeat the key query.
                client
                    .encryption()
                    .bootstrap_cross_signing(Some(AuthData::Password(auth)))
                    .await
                    .map_err(|rejected| match rejected.as_uiaa_response() {
                        // The server asked again: the password was wrong.
                        Some(_) => CrossSigningError::IncorrectPassword,
                        None => CrossSigningError::from_sdk(&rejected),
                    })?;
                Ok(())
            }
            None => Err(CrossSigningError::from_sdk(&error)),
        },
    }
}

#[derive(Debug, Error)]
pub enum CrossSigningError {
    #[error("the client is not signed in")]
    NotLoggedIn,
    #[error("incorrect password")]
    IncorrectPassword,
    #[error("could not reach the homeserver: {0}")]
    Unreachable(String),
    #[error("cross-signing setup failed: {0}")]
    Server(String),
}

impl CrossSigningError {
    fn from_sdk(error: &matrix_sdk::Error) -> Self {
        match error {
            matrix_sdk::Error::Http(http) => Self::from_http(http),
            _ => Self::Server(error.to_string()),
        }
    }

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

    const UIA_PASSWORD: &str = r#"{"session":"uiaa-1","flows":[{"stages":["m.login.password"]}]}"#;
    const KEYS_UPLOAD_OK: &str = r#"{"one_time_key_counts":{}}"#;
    const KEYS_QUERY_EMPTY: &str = r#"{"device_keys":{},"master_keys":{}}"#;

    /// Routes the homeserver side of a cross-signing bootstrap: an empty key
    /// query (so the account has no identity yet and bootstrap is needed), a
    /// device-key upload, and succeed-everything answers for the two signing
    /// uploads. Tests that exercise interactive auth sequence the device
    /// signing-key upload (`/keys/device_signing/upload`) themselves.
    fn bootstrap_mock() -> MockHomeserver {
        let mock = MockHomeserver::start();
        mock.route("/_matrix/client/v3/keys/query", 200, KEYS_QUERY_EMPTY);
        mock.route("/_matrix/client/v3/keys/upload", 200, KEYS_UPLOAD_OK);
        mock.route("/_matrix/client/v3/keys/device_signing/upload", 200, "{}");
        mock.route("/_matrix/client/v3/keys/signatures/upload", 200, "{}");
        mock
    }

    #[tokio::test]
    async fn bootstrap_cross_signing_completes_the_password_uia_flow() {
        let mock = bootstrap_mock();
        // The device signing-key upload is the interactive-auth step: the
        // first attempt (no auth) is rejected, the password retry succeeds.
        mock.route_sequence(
            "/_matrix/client/v3/keys/device_signing/upload",
            vec![(401, UIA_PASSWORD.to_string()), (200, "{}".to_string())],
        );
        let client = mock_hs::signed_in_client(&mock.base_url()).await;

        bootstrap_cross_signing(&client, "w0rdpass").await.unwrap();

        let uploads = mock.requests_for("/_matrix/client/v3/keys/device_signing/upload");
        assert_eq!(
            uploads.len(),
            2,
            "{:?}",
            uploads.iter().map(|r| &r.body).collect::<Vec<_>>()
        );
        // The retry carried the password and the UIA session the server handed out.
        assert!(uploads[1].body.contains("w0rdpass"), "{}", uploads[1].body);
        assert!(uploads[1].body.contains("uiaa-1"), "{}", uploads[1].body);
    }

    #[tokio::test]
    async fn bootstrap_cross_signing_rejects_a_wrong_password() {
        let mock = bootstrap_mock();
        mock.route_sequence(
            "/_matrix/client/v3/keys/device_signing/upload",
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

        let err = bootstrap_cross_signing(&client, "wrong").await.unwrap_err();
        assert!(
            matches!(err, CrossSigningError::IncorrectPassword),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn bootstrap_cross_signing_reports_an_unreachable_homeserver() {
        let client = mock_hs::signed_in_client("http://127.0.0.1:1").await;

        let err = bootstrap_cross_signing(&client, "w0rdpass")
            .await
            .unwrap_err();
        assert!(matches!(err, CrossSigningError::Unreachable(_)), "{err:?}");
    }

    #[tokio::test]
    async fn bootstrap_cross_signing_requires_a_signed_in_client() {
        let mock = MockHomeserver::start();
        // A bare client with no restored session has no user id.
        let client = matrix_sdk::Client::builder()
            .homeserver_url(mock.base_url())
            .build()
            .await
            .unwrap();

        let err = bootstrap_cross_signing(&client, "w0rdpass")
            .await
            .unwrap_err();
        assert!(matches!(err, CrossSigningError::NotLoggedIn), "{err:?}");
    }
}
