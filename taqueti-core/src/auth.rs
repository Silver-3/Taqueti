//! Homeserver discovery and the login flows a server offers.
//!
//! Mirrors element-web's login screen: the user supplies a homeserver — a
//! server name like `matrix.org` or a full URL — Taqueti resolves it through
//! `.well-known` (falling back to treating the input as a homeserver URL),
//! then asks which login flows it supports. The flows decide what the login
//! screen offers: a password form, SSO buttons, or both.

use std::future::Future;

use matrix_sdk::{Client, authentication::matrix::MatrixSession};
use ruma::api::client::session::get_login_types::v3::{LoginType, Response as LoginTypesResponse};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::session::PersistedSession;

/// Device display name Taqueti registers at login unless told otherwise.
pub const DEFAULT_DEVICE_NAME: &str = "Taqueti Desktop";

/// An identity provider the homeserver offers for SSO login.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityProvider {
    pub id: String,
    pub name: String,
}

/// What SSO login looks like on this homeserver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SsoFlows {
    /// Configured providers; empty means the server runs a single default one.
    pub identity_providers: Vec<IdentityProvider>,
    /// The server asks OAuth-aware clients to offer only SSO (MSC3824).
    pub preferred: bool,
}

/// The login flows a homeserver supports (`GET /_matrix/client/v3/login`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LoginFlows {
    pub password: bool,
    /// `m.login.token` completes SSO and QR handoffs; it is never typed.
    pub token: bool,
    pub sso: Option<SsoFlows>,
}

impl LoginFlows {
    fn from_response(response: &LoginTypesResponse) -> Self {
        let mut flows = Self::default();
        for flow in &response.flows {
            match flow {
                LoginType::Password(_) => flows.password = true,
                LoginType::Token(_) => flows.token = true,
                LoginType::Sso(sso) => {
                    flows.sso = Some(SsoFlows {
                        identity_providers: sso
                            .identity_providers
                            .iter()
                            .map(|idp| IdentityProvider {
                                id: idp.id.clone(),
                                name: idp.name.clone(),
                            })
                            .collect(),
                        preferred: sso.oauth_aware_preferred,
                    });
                }
                // Application services and custom flows are not user logins.
                _ => {}
            }
        }
        flows
    }
}

/// A resolved homeserver: everything the login screen needs to render itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HomeserverInfo {
    /// Resolved base URL — the well-known `m.homeserver.base_url`, or the
    /// input itself when it pointed at a homeserver directly.
    pub homeserver_url: String,
    pub flows: LoginFlows,
}

/// Resolve a user-supplied homeserver and probe its login flows.
///
/// The discovery client keeps everything in memory, so probing never touches
/// the profile's on-disk SDK store.
pub async fn probe_homeserver(input: &str) -> Result<HomeserverInfo, DiscoveryError> {
    let client = matrix_sdk::Client::builder()
        .server_name_or_homeserver_url(input)
        .build()
        .await
        .map_err(|source| DiscoveryError::Unreachable {
            input: input.to_owned(),
            source,
        })?;

    let homeserver_url = client.homeserver().to_string();
    let types = client.matrix_auth().get_login_types().await?;

    Ok(HomeserverInfo {
        homeserver_url,
        flows: LoginFlows::from_response(&types),
    })
}

#[derive(Debug, Error)]
pub enum DiscoveryError {
    #[error("could not discover a homeserver at {input:?}: {source}")]
    Unreachable {
        input: String,
        source: matrix_sdk::ClientBuildError,
    },
    #[error("asking the homeserver which login flows it supports: {0}")]
    LoginFlows(#[from] matrix_sdk::HttpError),
}

/// Log in with a username (or full user ID) and password.
///
/// The returned [`PersistedSession`] carries the homeserver the client
/// actually ended up talking to: a login response's `well_known` can move
/// the client to a different base URL than the one it was built with.
pub async fn login_password(
    client: &Client,
    user: &str,
    password: &str,
    device_name: &str,
) -> Result<PersistedSession, LoginError> {
    let response = client
        .matrix_auth()
        .login_username(user, password)
        .initial_device_display_name(device_name)
        .request_refresh_token()
        .send()
        .await
        .map_err(LoginError::from_sdk)?;

    Ok(PersistedSession::new(
        client.homeserver().as_str(),
        MatrixSession::from(&response),
    ))
}

/// Why a login attempt failed, in the terms the login screen shows.
#[derive(Debug, Error)]
pub enum LoginError {
    #[error("incorrect username or password")]
    IncorrectCredentials,
    #[error("this account has been deactivated")]
    Deactivated,
    #[error("could not reach the homeserver: {0}")]
    Unreachable(String),
    #[error("login failed: {0}")]
    Other(String),
}

impl LoginError {
    fn from_sdk(error: matrix_sdk::Error) -> Self {
        match &error {
            matrix_sdk::Error::Http(http) => classify_http(http),
            _ => Self::Other(error.to_string()),
        }
    }
}

fn classify_http(error: &matrix_sdk::HttpError) -> LoginError {
    // The lazy versions probe caches its failure; look through it so the
    // checks below see the real error.
    if let matrix_sdk::HttpError::Cached(inner) = error {
        return classify_http(inner);
    }
    if let Some(api_error) = error.as_client_api_error() {
        // element-web treats 401 and 403 alike for login: Synapse answers a
        // wrong password with either, depending on version and configuration.
        return match api_error.error_kind() {
            Some(ruma::api::error::ErrorKind::UserDeactivated) => LoginError::Deactivated,
            _ if matches!(api_error.status_code.as_u16(), 401 | 403) => {
                LoginError::IncorrectCredentials
            }
            _ => LoginError::Other(api_error.to_string()),
        };
    }
    match error {
        matrix_sdk::HttpError::Reqwest(_) => LoginError::Unreachable(error.to_string()),
        _ => LoginError::Other(error.to_string()),
    }
}

/// Log in through the homeserver's SSO identity provider.
///
/// `open_url` receives the homeserver's SSO redirect URL and shows it to the
/// user — the shell opens the system browser, tests substitute a fake. The
/// SDK waits on a local loopback server for the identity provider's redirect
/// carrying the `loginToken`, then completes the login, so this call blocks
/// until the browser flow ends. Run it off the UI thread.
pub async fn login_sso<F, Fut>(
    client: &Client,
    device_name: &str,
    idp_id: Option<&str>,
    open_url: F,
) -> Result<PersistedSession, LoginError>
where
    F: FnOnce(String) -> Fut + Send,
    Fut: Future<Output = matrix_sdk::Result<()>> + Send,
{
    let mut builder = client
        .matrix_auth()
        .login_sso(open_url)
        .initial_device_display_name(device_name)
        .request_refresh_token();
    if let Some(idp_id) = idp_id {
        builder = builder.identity_provider_id(idp_id);
    }

    let response = builder.send().await.map_err(LoginError::from_sdk)?;

    Ok(PersistedSession::new(
        client.homeserver().as_str(),
        MatrixSession::from(&response),
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::mock_hs::MockHomeserver;
    use ruma::{owned_device_id, owned_user_id};

    const PASSWORD_ONLY: &str = r#"{"flows":[{"type":"m.login.password"}]}"#;
    const LOGIN_OK: &str = r#"{"user_id":"@alice:example.org","access_token":"s3cret","device_id":"DEV1","refresh_token":"r3fr3sh"}"#;

    /// The SDK normalizes the homeserver URL, so it always carries a trailing
    /// slash.
    fn normalized(url: &str) -> String {
        format!("{url}/")
    }

    #[tokio::test]
    async fn probe_resolves_the_well_known_homeserver() {
        let mock = MockHomeserver::start();
        mock.route(
            "/.well-known/matrix/client",
            200,
            &format!(r#"{{"m.homeserver":{{"base_url":"{}"}}}}"#, mock.base_url()),
        );
        mock.route("/_matrix/client/v3/login", 200, PASSWORD_ONLY);

        let info = probe_homeserver(&mock.base_url()).await.unwrap();

        assert_eq!(info.homeserver_url, normalized(&mock.base_url()));
        assert!(info.flows.password);
        assert!(
            mock.requests_for("/.well-known/matrix/client")
                .iter()
                .any(|request| request.method == "GET")
        );
    }

    #[tokio::test]
    async fn probe_follows_a_delegating_well_known() {
        let target = MockHomeserver::start();
        target.route("/_matrix/client/v3/login", 200, PASSWORD_ONLY);

        let entry = MockHomeserver::start();
        entry.route(
            "/.well-known/matrix/client",
            200,
            &format!(
                r#"{{"m.homeserver":{{"base_url":"{}"}}}}"#,
                target.base_url()
            ),
        );

        // The entry server delegates; the client must end up talking to the
        // target, not the input.
        let info = probe_homeserver(&entry.base_url()).await.unwrap();

        assert_eq!(info.homeserver_url, normalized(&target.base_url()));
        assert!(info.flows.password);
        assert!(!target.requests_for("/_matrix/client/v3/login").is_empty());
    }

    #[tokio::test]
    async fn probe_falls_back_to_the_input_as_homeserver_url() {
        let mock = MockHomeserver::start();
        // No well-known route: the 404 default sends discovery down the URL
        // fallback, which validates against /versions.
        mock.route("/_matrix/client/v3/login", 200, PASSWORD_ONLY);

        let info = probe_homeserver(&mock.base_url()).await.unwrap();

        assert_eq!(info.homeserver_url, normalized(&mock.base_url()));
        assert!(!mock.requests_for("/_matrix/client/versions").is_empty());
    }

    #[tokio::test]
    async fn probe_parses_sso_and_token_flows() {
        let mock = MockHomeserver::start();
        mock.route(
            "/_matrix/client/v3/login",
            200,
            r#"{"flows":[
                {"type":"m.login.token"},
                {"type":"m.login.sso",
                 "identity_providers":[{"id":"sso-id","name":"Company SSO"}],
                 "oauth_aware_preferred":true}
            ]}"#,
        );

        let info = probe_homeserver(&mock.base_url()).await.unwrap();

        assert!(!info.flows.password);
        assert!(info.flows.token);
        let sso = info.flows.sso.expect("sso flow");
        assert_eq!(sso.identity_providers.len(), 1);
        assert_eq!(sso.identity_providers[0].id, "sso-id");
        assert_eq!(sso.identity_providers[0].name, "Company SSO");
        assert!(sso.preferred);
    }

    #[tokio::test]
    async fn probe_reports_an_unreachable_homeserver() {
        // Port 1 on localhost: nothing listens, the connection is refused.
        let err = probe_homeserver("http://127.0.0.1:1").await.unwrap_err();
        assert!(matches!(err, DiscoveryError::Unreachable { .. }), "{err:?}");
    }

    /// A client for the login paths: explicit URL, so building is offline.
    async fn login_client(base_url: &str) -> Client {
        matrix_sdk::Client::builder()
            .homeserver_url(base_url)
            .build()
            .await
            .expect("build login client")
    }

    #[tokio::test]
    async fn login_password_returns_a_persistable_session() {
        let mock = MockHomeserver::start();
        mock.route("/_matrix/client/v3/login", 200, LOGIN_OK);
        let client = login_client(&mock.base_url()).await;

        let persisted = login_password(&client, "alice", "w0rdpass", DEFAULT_DEVICE_NAME)
            .await
            .unwrap();

        assert_eq!(persisted.homeserver_url, normalized(&mock.base_url()));
        assert_eq!(
            persisted.session.meta.user_id,
            owned_user_id!("@alice:example.org")
        );
        assert_eq!(persisted.session.meta.device_id, owned_device_id!("DEV1"));
        assert_eq!(persisted.session.tokens.access_token, "s3cret");
        assert_eq!(
            persisted.session.tokens.refresh_token.as_deref(),
            Some("r3fr3sh")
        );

        let logins = mock.requests_for("/_matrix/client/v3/login");
        assert_eq!(logins.len(), 1);
        assert_eq!(logins[0].method, "POST");
        assert!(logins[0].body.contains("w0rdpass"));
        assert!(logins[0].body.contains(DEFAULT_DEVICE_NAME));
    }

    #[tokio::test]
    async fn login_password_maps_incorrect_credentials() {
        let mock = MockHomeserver::start();
        mock.route(
            "/_matrix/client/v3/login",
            403,
            r#"{"errcode":"M_FORBIDDEN","error":"Incorrect password"}"#,
        );
        let client = login_client(&mock.base_url()).await;

        let err = login_password(&client, "alice", "wrong", DEFAULT_DEVICE_NAME)
            .await
            .unwrap_err();
        assert!(matches!(err, LoginError::IncorrectCredentials), "{err:?}");
    }

    #[tokio::test]
    async fn login_password_maps_a_deactivated_account() {
        let mock = MockHomeserver::start();
        mock.route(
            "/_matrix/client/v3/login",
            403,
            r#"{"errcode":"M_USER_DEACTIVATED","error":"This account has been deactivated"}"#,
        );
        let client = login_client(&mock.base_url()).await;

        let err = login_password(&client, "alice", "w0rdpass", DEFAULT_DEVICE_NAME)
            .await
            .unwrap_err();
        assert!(matches!(err, LoginError::Deactivated), "{err:?}");
    }

    #[tokio::test]
    async fn login_password_reports_an_unreachable_homeserver() {
        let client = login_client("http://127.0.0.1:1").await;

        let err = login_password(&client, "alice", "w0rdpass", DEFAULT_DEVICE_NAME)
            .await
            .unwrap_err();
        assert!(matches!(err, LoginError::Unreachable(_)), "{err:?}");
    }

    #[tokio::test]
    async fn login_sso_completes_through_the_browser_redirect() {
        let mock = MockHomeserver::start();
        mock.route("/_matrix/client/v3/login", 200, LOGIN_OK);
        let client = login_client(&mock.base_url()).await;

        // A fake browser: record the SSO URL, then play the identity
        // provider and send the user back with a login token.
        let seen_urls = Arc::new(Mutex::new(Vec::new()));
        let recorded = seen_urls.clone();

        let persisted = login_sso(
            &client,
            DEFAULT_DEVICE_NAME,
            Some("company"),
            move |url: String| {
                let recorded = recorded.clone();
                async move {
                    recorded.lock().unwrap().push(url.clone());
                    crate::mock_hs::complete_sso_redirect(&url, "sso-token-123")
                        .await
                        .map_err(matrix_sdk::Error::from)
                }
            },
        )
        .await
        .unwrap();

        assert_eq!(persisted.homeserver_url, normalized(&mock.base_url()));
        assert_eq!(persisted.session.tokens.access_token, "s3cret");
        assert_eq!(
            persisted.session.tokens.refresh_token.as_deref(),
            Some("r3fr3sh")
        );

        let urls = seen_urls.lock().unwrap();
        assert_eq!(urls.len(), 1);
        // The chosen identity provider appears in the redirect path.
        assert!(
            urls[0].contains("/login/sso/redirect/company?"),
            "unexpected SSO URL: {}",
            urls[0]
        );

        // The token login reached the homeserver with the captured token.
        let logins = mock.requests_for("/_matrix/client/v3/login");
        let token_login = logins
            .iter()
            .find(|request| request.method == "POST")
            .expect("token login POST");
        assert!(token_login.body.contains("sso-token-123"));
        assert!(token_login.body.contains(DEFAULT_DEVICE_NAME));
    }

    #[tokio::test]
    async fn login_sso_propagates_a_browser_failure() {
        let mock = MockHomeserver::start();
        let client = login_client(&mock.base_url()).await;

        let err = login_sso(&client, DEFAULT_DEVICE_NAME, None, |_url: String| async {
            Err(matrix_sdk::Error::Io(std::io::Error::other(
                "no browser available",
            )))
        })
        .await
        .unwrap_err();
        assert!(matches!(err, LoginError::Other(_)), "{err:?}");
    }
}
