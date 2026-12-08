//! Provider trait and implementations.
//!
//! Each provider knows how to:
//! 1. produce an authorize URL with state + PKCE,
//! 2. exchange the callback code for a verified user info record.
//!
//! Wired providers: GitHub, Google, GitLab at fixed endpoints, and one
//! generic OpenID Connect issuer the operator configures ([`oidc`]).
//! Adding another provider is one new file or module plus wiring in
//! `Config::from_env`. Microsoft and Apple are intentionally excluded --
//! Microsoft because tenant admins can mint unverified-email accounts
//! that would defeat our email-as-link key, Apple because the OAuth setup
//! (signing key, team id, key id, JWT client secret rotation) is
//! high-touch for the value it adds at this scale. A generic issuer is
//! different from Microsoft because the operator chooses it, and so
//! vouches for the emails it marks verified.

use async_trait::async_trait;
use oauth2::basic::BasicClient;
use oauth2::{
    AuthUrl, ClientId, ClientSecret, CsrfToken, EndpointNotSet, EndpointSet, PkceCodeVerifier,
    RedirectUrl, TokenUrl,
};
use url::Url;

use crate::error::Result;

pub mod github;
pub mod gitlab;
pub mod google;
pub mod oidc;

/// Hard ceiling on a single token-exchange request. The outer `auth_callback`
/// is bounded at 15s; this 8s ceiling leaves room for userinfo reads inside
/// the callback budget.
pub(crate) const OAUTH_EXCHANGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

pub(crate) type ConfiguredOAuthClient =
    BasicClient<EndpointSet, EndpointNotSet, EndpointNotSet, EndpointNotSet, EndpointSet>;

pub(crate) fn build_oauth_client(
    client_id: &ClientId,
    client_secret: &ClientSecret,
    auth_url: &str,
    token_url: &str,
    redirect_uri: &Url,
) -> anyhow::Result<ConfiguredOAuthClient> {
    Ok(BasicClient::new(client_id.clone())
        .set_client_secret(client_secret.clone())
        .set_auth_uri(AuthUrl::new(auth_url.to_owned())?)
        .set_token_uri(TokenUrl::new(token_url.to_owned())?)
        .set_redirect_uri(RedirectUrl::new(redirect_uri.to_string())?))
}

/// Shared shape for the OAuth token-exchange HTTP client: installs the PQ
/// rustls provider, refuses redirects so token requests cannot be redirected
/// cross-origin, and bounds connect and total request time.
pub(crate) fn build_token_http_client(user_agent: Option<&str>) -> anyhow::Result<reqwest::Client> {
    chan_tls::install_default_provider();
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(OAUTH_EXCHANGE_TIMEOUT)
        .connect_timeout(std::time::Duration::from_secs(2));
    if let Some(ua) = user_agent {
        builder = builder.user_agent(ua);
    }
    Ok(builder.build()?)
}

#[derive(Debug, Clone)]
pub struct UserInfo {
    /// Stable per-provider user identifier. For GitHub: numeric id
    /// (not the username, which can be renamed).
    pub provider_subject: String,
    /// Provider-verified email; we don't run our own verification.
    /// May be `None` if the user hides email and has no verified
    /// fallback.
    pub email: Option<String>,
    pub display_name: Option<String>,
    /// Provider-hosted avatar URL. GitHub: `avatar_url`. Google:
    /// `picture`. GitLab: `avatar_url`. The browser fetches the URL
    /// directly; we never proxy or cache.
    pub picture_url: Option<String>,
}

/// What `/auth/{provider}` needs to start one sign-in: the provider's
/// authorize URL and the per-flow secrets the callback checks. The caller
/// stashes `csrf`, `verifier` and `nonce` in the session and redirects the
/// browser to `url`.
pub struct AuthRequest {
    pub url: Url,
    pub csrf: CsrfToken,
    pub verifier: PkceCodeVerifier,
    /// The OpenID Connect `nonce` the ID token must echo; `None` for a
    /// provider that issues no ID token.
    pub nonce: Option<String>,
}

#[async_trait]
pub trait Provider: Send + Sync {
    fn name(&self) -> &'static str;

    /// The button text the sign-in page shows instead of its own name for
    /// this provider; `None` keeps the page's name.
    fn label(&self) -> Option<&str> {
        None
    }

    /// The `provider_subject` a sign-in stores for the account this
    /// provider calls `subject`. The OAuth providers store it as given; a
    /// provider configured by issuer qualifies it with the issuer.
    fn stored_subject(&self, subject: &str) -> String {
        subject.to_owned()
    }

    /// Start one sign-in. Async because a provider configured by issuer
    /// learns its authorize endpoint from discovery; fallible because that
    /// discovery, or the URL parsing behind any provider's endpoints, can
    /// fail.
    async fn authorize(&self, redirect_uri: &Url) -> Result<AuthRequest>;

    /// Exchange the auth code for tokens, then fetch user info. `nonce` is
    /// the value [`Provider::authorize`] returned for this flow, read back
    /// from the session.
    async fn exchange(
        &self,
        code: &str,
        verifier: PkceCodeVerifier,
        redirect_uri: &Url,
        nonce: Option<&str>,
    ) -> Result<UserInfo>;
}

#[cfg(test)]
mod tests {
    use chan_tls::rustls::NamedGroup;
    use chan_tls::testing::Sink;

    use super::*;
    use crate::providers::github::{GitHubEndpoints, GitHubProvider};

    #[tokio::test]
    async fn oauth_token_exchange_offers_x25519mlkem768_first() {
        let sink = Sink::start();
        let base = format!("https://{}", sink.addr);
        let provider = GitHubProvider::with_endpoints(
            "client-id".into(),
            "client-secret".into(),
            GitHubEndpoints {
                auth: format!("{base}/authorize"),
                token: format!("{base}/token"),
                user: format!("{base}/user"),
                emails: format!("{base}/emails"),
            },
        )
        .unwrap();
        let redirect = Url::parse("https://gw.example.com/auth/github/callback").unwrap();
        let request = provider.authorize(&redirect).await.unwrap();
        let _ = provider
            .exchange("test-code", request.verifier, &redirect, None)
            .await;

        let groups = sink.supported_groups_offers();
        assert_eq!(groups.len(), 1);
        assert_eq!(
            groups[0].first().copied(),
            Some(NamedGroup::X25519MLKEM768),
            "OAuth token exchange must lead with X25519MLKEM768: {groups:?}"
        );
        assert_eq!(
            sink.key_share_offers(),
            [[
                (NamedGroup::X25519MLKEM768, 1184 + 32),
                (NamedGroup::X25519, 32),
            ]],
        );
    }
}
