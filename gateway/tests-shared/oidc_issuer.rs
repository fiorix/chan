//! A fake OpenID Connect issuer on wiremock for identity's integration
//! tests: discovery, a key set, a token endpoint that answers one code
//! with one ID token, and userinfo.

#![allow(
    dead_code,
    reason = "each integration test binary uses part of the fake issuer"
)]

use std::time::{SystemTime, UNIX_EPOCH};

use identity::providers::oidc::testing::TestKey;
use identity::providers::oidc::{OidcProvider, OidcTuning};
use serde_json::{json, Value};
use url::Url;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Characters a careless encoder would pass through raw, so the tests see
/// whether Basic credentials are form-encoded first.
pub(crate) const CLIENT_ID: &str = "chan gateway:1";
pub(crate) const CLIENT_SECRET: &str = "oidc-secret:/+=%sentinel";
pub(crate) const LABEL: &str = "Acme SSO";
pub(crate) const KID: &str = "key-1";
pub(crate) const DISCOVERY_PATH: &str = "/.well-known/openid-configuration";
pub(crate) const JWKS_PATH: &str = "/jwks";
pub(crate) const TOKEN_PATH: &str = "/token";
pub(crate) const USERINFO_PATH: &str = "/userinfo";

pub(crate) struct FakeIssuer {
    pub(crate) server: MockServer,
    pub(crate) key: TestKey,
}

impl FakeIssuer {
    /// An issuer with an Ed25519 key, its discovery document and key set
    /// mounted.
    pub(crate) async fn start() -> Self {
        Self::start_with(TestKey::ed25519()).await
    }

    pub(crate) async fn start_with(key: TestKey) -> Self {
        let issuer = Self::bare(MockServer::start().await, key);
        issuer.mount_discovery(issuer.discovery()).await;
        issuer.mount_jwks(vec![issuer.key.jwk(KID)]).await;
        issuer
    }

    /// An issuer on `server` with nothing mounted.
    pub(crate) fn bare(server: MockServer, key: TestKey) -> Self {
        Self { server, key }
    }

    /// The configured issuer: the server's root, `http://127.0.0.1:<port>`.
    pub(crate) fn issuer(&self) -> String {
        self.server.uri()
    }

    pub(crate) fn url(&self, path: &str) -> String {
        format!("{}{path}", self.server.uri())
    }

    pub(crate) fn provider(&self, tuning: OidcTuning) -> OidcProvider {
        OidcProvider::for_tests(&self.issuer(), CLIENT_ID, CLIENT_SECRET, LABEL, tuning)
            .expect("the fake issuer is a valid issuer")
    }

    /// A discovery document naming this issuer's endpoints, with userinfo
    /// and no client authentication list (so Basic).
    pub(crate) fn discovery(&self) -> Value {
        json!({
            "issuer": self.issuer(),
            "authorization_endpoint": self.url("/authorize"),
            "token_endpoint": self.url(TOKEN_PATH),
            "jwks_uri": self.url(JWKS_PATH),
            "userinfo_endpoint": self.url(USERINFO_PATH),
            "response_types_supported": ["code"],
            "subject_types_supported": ["public"],
            "id_token_signing_alg_values_supported": ["RS256", "ES256", "EdDSA"],
        })
    }

    pub(crate) async fn mount_discovery(&self, document: Value) {
        Mock::given(method("GET"))
            .and(path(DISCOVERY_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(document))
            .mount(&self.server)
            .await;
    }

    pub(crate) async fn mount_jwks(&self, keys: Vec<Value>) {
        Mock::given(method("GET"))
            .and(path(JWKS_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "keys": keys })))
            .mount(&self.server)
            .await;
    }

    /// Claims the gateway accepts for `nonce`: this issuer, the client as
    /// the one audience, valid for five minutes, a verified email.
    pub(crate) fn claims(&self, nonce: &str, sub: &str, email: &str) -> Value {
        let now = now();
        json!({
            "iss": self.issuer(),
            "aud": CLIENT_ID,
            "sub": sub,
            "exp": now + 300,
            "iat": now,
            "nonce": nonce,
            "email": email,
            "email_verified": true,
            "name": "Olivia Issuer",
        })
    }

    /// The token endpoint answers `code`, and only it, with `id_token`.
    pub(crate) async fn answer_code(&self, code: &str, id_token: &str) {
        self.answer_code_with(
            code,
            ResponseTemplate::new(200).set_body_json(json!({
                "access_token": format!("access-{code}"),
                "token_type": "Bearer",
                "expires_in": 300,
                "id_token": id_token,
            })),
        )
        .await;
    }

    pub(crate) async fn answer_code_with(&self, code: &str, answer: ResponseTemplate) {
        Mock::given(method("POST"))
            .and(path(TOKEN_PATH))
            .and(body_string_contains(format!("code={code}&")))
            .respond_with(answer)
            .mount(&self.server)
            .await;
    }

    /// Requests the issuer received at `path`.
    pub(crate) async fn received(&self, at: &str) -> Vec<wiremock::Request> {
        self.server
            .received_requests()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|request| request.url.path() == at)
            .collect()
    }
}

pub(crate) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// The value of query parameter `name` in `url`.
pub(crate) fn query_value(url: &str, name: &str) -> String {
    Url::parse(url)
        .unwrap()
        .query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
        .unwrap_or_else(|| panic!("{name} in {url}"))
}
