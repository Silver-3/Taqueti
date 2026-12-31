//! Homeserver discovery and the login flows a server offers.
//!
//! Mirrors element-web's login screen: the user supplies a homeserver — a
//! server name like `matrix.org` or a full URL — Taqueti resolves it through
//! `.well-known` (falling back to treating the input as a homeserver URL),
//! then asks which login flows it supports. The flows decide what the login
//! screen offers: a password form, SSO buttons, or both.

use ruma::api::client::session::get_login_types::v3::{LoginType, Response as LoginTypesResponse};
use serde::{Deserialize, Serialize};
use thiserror::Error;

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_hs::MockHomeserver;

    const PASSWORD_ONLY: &str = r#"{"flows":[{"type":"m.login.password"}]}"#;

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
}
