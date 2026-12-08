//! Sign-in through a generic OpenID Connect issuer, against a fake issuer
//! on wiremock and the real profile service on the test's own schema, so
//! creating, reusing and attaching accounts runs the production SQL.
//!
//! Set `TEST_DATABASE_URL` as for the other identity tests.

#[path = "../../../tests-shared/identity_config.rs"]
mod identity_config;
#[path = "../../../tests-shared/log_capture.rs"]
mod log_capture;
#[path = "../../../tests-shared/oidc_issuer.rs"]
mod oidc_issuer;
#[path = "../../../tests-shared/identity_db.rs"]
mod test_db;

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use serde_json::{json, Value};
use sqlx::PgPool;
use tower::ServiceExt;
use tracing::instrument::WithSubscriber;
use url::Url;
use uuid::Uuid;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use identity::config::Config;
use identity::http;
use identity::profile_client::ProfileClient;
use identity::providers::oidc::testing::{encode_segment, TestKey};
use identity::providers::oidc::{OidcProvider, OidcTuning};
use identity::providers::Provider;
use oidc_issuer::{
    now, query_value, FakeIssuer, CLIENT_ID, CLIENT_SECRET, DISCOVERY_PATH, JWKS_PATH, KID, LABEL,
    TOKEN_PATH, USERINFO_PATH,
};

const PROFILE_TOKEN: &str = "test-profile-token";
const PROFILE_ADMIN_TOKEN: &str = "test-profile-admin-token";
const ADMIN_TOKEN: &str = "test-identity-admin-token";
const REDIRECT_URI: &str = "http://localhost:7000/auth/oidc/callback";
const REFUSED: &str = "sign-in could not be verified";
const UNAVAILABLE: &str = "sign-in with this provider is unavailable right now";

struct TestApp {
    router: Router,
    pool: PgPool,
    schema: String,
    admin_url: String,
    issuer: FakeIssuer,
    provider: Arc<OidcProvider>,
    profile: ProfileClient,
    /// devserver-control's admin API, for the access revoke composite.
    control: MockServer,
    stop_profile: tokio::sync::oneshot::Sender<()>,
    profile_server: tokio::task::JoinHandle<()>,
}

impl TestApp {
    async fn new() -> Self {
        Self::with(FakeIssuer::start().await, OidcTuning::default()).await
    }

    async fn with(issuer: FakeIssuer, tuning: OidcTuning) -> Self {
        let provider = Arc::new(issuer.provider(tuning));
        Self::with_provider(issuer, provider).await
    }

    async fn with_provider(issuer: FakeIssuer, provider: Arc<OidcProvider>) -> Self {
        Self::assemble(issuer, provider, true).await
    }

    /// An app whose only provider is GitHub's, so no OIDC issuer is set.
    async fn without_oidc() -> Self {
        let issuer = FakeIssuer::start().await;
        let provider = Arc::new(issuer.provider(OidcTuning::default()));
        Self::assemble(issuer, provider, false).await
    }

    async fn assemble(issuer: FakeIssuer, provider: Arc<OidcProvider>, oidc: bool) -> Self {
        let (url, schema, pool, store) =
            test_db::create_schema(test_db::MigrationOrder::SessionsFirst).await;
        // A fresh deploy admits nobody; these tests are about the provider.
        sqlx::query("UPDATE feature_flags SET default_enabled = true WHERE key = 'oauth_login'")
            .execute(&pool)
            .await
            .expect("admit every user");

        let profile_app = profile::http::app(profile::http::AppState {
            pool: pool.clone(),
            auth_token: PROFILE_TOKEN.into(),
            admin_token: Some(PROFILE_ADMIN_TOKEN.into()),
            wireguard: profile::wireguard::Config::default(),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop_profile, stopped) = tokio::sync::oneshot::channel::<()>();
        let profile_server = tokio::spawn(async move {
            axum::serve(listener, profile_app)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await
                .unwrap();
        });
        let profile_url: Url = format!("http://{address}").parse().unwrap();
        let profile = ProfileClient::new(profile_url, PROFILE_TOKEN.into())
            .unwrap()
            .with_admin_token(PROFILE_ADMIN_TOKEN.into())
            .unwrap();
        let control = MockServer::start().await;

        let providers: Vec<Arc<dyn Provider>> = if oidc {
            vec![provider.clone()]
        } else {
            let github = identity::providers::github::GitHubProvider::new(
                "github-client".into(),
                "github-secret".into(),
            )
            .unwrap();
            vec![Arc::new(github)]
        };
        let cfg = Arc::new(Config {
            providers,
            identity_admin_token: ADMIN_TOKEN.into(),
            workspace_admin: gateway_common::devserver_control_client::DevserverControlClient::new(
                control.uri().parse().unwrap(),
                "test-control-token".into(),
            )
            .unwrap(),
            ..identity_config::test_config(&url, profile.clone())
        });
        let router = http::router(
            cfg,
            store,
            identity::api_tokens::ApiTokenService::new(pool.clone()),
            identity::token_throttle::TokenThrottle::new(),
        );
        Self {
            router,
            pool,
            schema,
            admin_url: url,
            issuer,
            provider,
            profile,
            control,
            stop_profile,
            profile_server,
        }
    }

    async fn cleanup(self) {
        self.stop_profile.send(()).unwrap();
        self.profile_server.await.unwrap();
        self.pool.close().await;
        test_db::pg::drop_schema(&self.admin_url, &self.schema).await;
    }

    async fn user_count(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM users")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    /// `(user_id, provider, provider_subject, email)` of every identity.
    async fn identities(&self) -> Vec<(Uuid, String, String, Option<String>)> {
        sqlx::query_as(
            "SELECT user_id, provider, provider_subject, email FROM identities \
             ORDER BY created_at, provider",
        )
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    fn subject(&self, sub: &str) -> String {
        format!("{} {sub}", self.issuer.issuer())
    }
}

struct Sent {
    status: StatusCode,
    location: String,
    body: Value,
}

/// Keeps the session cookie between calls.
struct Client<'a> {
    app: &'a TestApp,
    cookie: Option<String>,
}

impl<'a> Client<'a> {
    fn new(app: &'a TestApp) -> Self {
        Self { app, cookie: None }
    }

    async fn get(&mut self, uri: &str) -> Sent {
        let mut request = Request::builder().method(Method::GET).uri(uri);
        if let Some(cookie) = &self.cookie {
            request = request.header(header::COOKIE, cookie.clone());
        }
        let response = self
            .app
            .router
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        if let Some(set_cookie) = response
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|value| value.to_str().ok())
        {
            self.cookie = Some(set_cookie.split(';').next().unwrap_or("").to_string());
        }
        let status = response.status();
        let location = response
            .headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        Sent {
            status,
            location,
            body,
        }
    }

    /// `GET /auth/oidc`, which must bounce to the issuer; its `state` and
    /// `nonce`.
    async fn start(&mut self) -> (String, String) {
        let sent = self.get("/auth/oidc").await;
        assert_eq!(sent.status, StatusCode::SEE_OTHER, "{:?}", sent.body);
        (
            query_value(&sent.location, "state"),
            query_value(&sent.location, "nonce"),
        )
    }

    /// One whole sign-in: start, have the issuer answer `code` with the
    /// token `token` makes from the nonce, then the callback.
    async fn sign_in(&mut self, code: &str, token: impl FnOnce(&str) -> String) -> Sent {
        let (state, nonce) = self.start().await;
        self.app.issuer.answer_code(code, &token(&nonce)).await;
        self.get(&format!("/auth/oidc/callback?code={code}&state={state}"))
            .await
    }

    async fn me(&mut self) -> Sent {
        self.get("/api/me").await
    }
}

/// The plain-text log lines `run` writes, beside its output.
async fn logged<F: std::future::Future>(run: F) -> (F::Output, String) {
    let (subscriber, output) = log_capture::capture_logs();
    let result = run.with_subscriber(subscriber).await;
    let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
    (result, text)
}

fn signed(issuer: &FakeIssuer, claims: &Value) -> String {
    issuer.key.sign(KID, claims)
}

/// The client holds no session and the app still has `users` accounts.
async fn assert_no_session(app: &TestApp, client: &mut Client<'_>, users: i64) {
    assert_eq!(client.me().await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(app.user_count().await, users);
}

/// The fixed 400, the reason in the log, and no account or session.
async fn assert_refused(
    app: &TestApp,
    client: &mut Client<'_>,
    sent: Sent,
    logs: &str,
    reason: &str,
    users: i64,
) {
    assert_eq!(
        sent.status,
        StatusCode::BAD_REQUEST,
        "{reason}: {:?}",
        sent.body
    );
    assert_eq!(sent.body, json!({ "error": REFUSED }), "{reason}");
    assert!(
        logs.contains("oidc sign-in refused") && logs.contains(&format!("reason={reason}")),
        "{reason}: {logs}"
    );
    assert_no_session(app, client, users).await;
}

#[tokio::test]
async fn a_first_sign_in_creates_the_user_and_the_second_reuses_it() {
    let app = TestApp::new().await;
    let email = "olivia@example.test";

    let mut first = Client::new(&app);
    let (state, nonce) = first.start().await;
    let token = signed(&app.issuer, &app.issuer.claims(&nonce, "olivia-1", email));
    app.issuer.answer_code("code-first", &token).await;
    let (sent, logs) = logged(first.get(&format!(
        "/auth/oidc/callback?code=code-first&state={state}"
    )))
    .await;
    assert_eq!(sent.status, StatusCode::SEE_OTHER, "{:?} {logs}", sent.body);
    assert_eq!(sent.location, "/");
    let me = first.me().await;
    assert_eq!(me.status, StatusCode::OK);
    let user_id: Uuid = me.body["user"]["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(me.body["user"]["email"], email);
    assert_eq!(
        app.identities().await,
        [(
            user_id,
            "oidc".to_string(),
            app.subject("olivia-1"),
            Some(email.to_string())
        )]
    );
    // Neither the code, the tokens, the nonce, the state nor the secret
    // reaches the log.
    for secret in [
        "code-first",
        token.as_str(),
        "access-code-first",
        nonce.as_str(),
        state.as_str(),
        CLIENT_SECRET,
    ] {
        assert!(!logs.contains(secret), "{secret} in {logs}");
    }

    let mut second = Client::new(&app);
    let sent = second
        .sign_in("code-second", |nonce| {
            signed(&app.issuer, &app.issuer.claims(nonce, "olivia-1", email))
        })
        .await;
    assert_eq!(sent.status, StatusCode::SEE_OTHER);
    let me = second.me().await;
    assert_eq!(me.body["user"]["id"], user_id.to_string());
    assert_eq!(app.user_count().await, 1);
    assert_eq!(app.identities().await.len(), 1);
    app.cleanup().await;
}

#[tokio::test]
async fn the_authorize_and_token_requests_follow_the_code_flow_with_pkce() {
    let app = TestApp::new().await;
    let mut client = Client::new(&app);
    let sent = client.get("/auth/oidc").await;
    assert_eq!(sent.status, StatusCode::SEE_OTHER);
    let authorize = Url::parse(&sent.location).unwrap();
    assert_eq!(
        authorize.as_str().split('?').next(),
        Some(app.issuer.url("/authorize").as_str())
    );
    let param = |name: &str| query_value(&sent.location, name);
    assert_eq!(param("response_type"), "code");
    assert_eq!(param("client_id"), CLIENT_ID);
    assert_eq!(param("redirect_uri"), REDIRECT_URI);
    assert_eq!(param("scope"), "openid email profile");
    assert_eq!(param("code_challenge_method"), "S256");
    let challenge = param("code_challenge");
    let (state, nonce) = (param("state"), param("nonce"));
    assert!(nonce.len() >= 43, "{nonce}");
    // Every start draws a fresh nonce.
    let (_, other_nonce) = Client::new(&app).start().await;
    assert_ne!(nonce, other_nonce);

    let token = signed(
        &app.issuer,
        &app.issuer.claims(&nonce, "pkce-1", "pkce@example.test"),
    );
    app.issuer.answer_code("code-pkce", &token).await;
    let sent = client
        .get(&format!("/auth/oidc/callback?code=code-pkce&state={state}"))
        .await;
    assert_eq!(sent.status, StatusCode::SEE_OTHER, "{:?}", sent.body);

    let requests = app.issuer.received(TOKEN_PATH).await;
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    let header = |name: &str| {
        request
            .headers
            .get(name)
            .map(|value| value.to_str().unwrap().to_owned())
    };
    assert_eq!(header("accept").as_deref(), Some("application/json"));
    assert_eq!(
        header("content-type").as_deref(),
        Some("application/x-www-form-urlencoded")
    );
    // RFC 6749 2.3.1: each half form-encoded, then base64.
    let expected = format!(
        "Basic {}",
        STANDARD.encode("chan+gateway%3A1:oidc-secret%3A%2F%2B%3D%25sentinel")
    );
    assert_eq!(header("authorization"), Some(expected));
    let form: Vec<(String, String)> = url::form_urlencoded::parse(&request.body)
        .into_owned()
        .collect();
    let field = |name: &str| {
        form.iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    };
    assert_eq!(field("grant_type").as_deref(), Some("authorization_code"));
    assert_eq!(field("code").as_deref(), Some("code-pkce"));
    assert_eq!(field("redirect_uri").as_deref(), Some(REDIRECT_URI));
    assert_eq!(field("client_secret"), None);
    assert_eq!(field("client_id"), None);
    let verifier = field("code_verifier").expect("a PKCE verifier");
    let digest = ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes());
    assert_eq!(URL_SAFE_NO_PAD.encode(digest.as_ref()), challenge);
    app.cleanup().await;
}

#[tokio::test]
async fn client_secret_post_sends_the_credentials_in_the_body() {
    let issuer = FakeIssuer::bare(MockServer::start().await, TestKey::ed25519());
    let mut document = issuer.discovery();
    document["token_endpoint_auth_methods_supported"] = json!(["client_secret_post"]);
    issuer.mount_discovery(document).await;
    issuer.mount_jwks(vec![issuer.key.jwk(KID)]).await;
    let app = TestApp::with(issuer, OidcTuning::default()).await;

    let mut client = Client::new(&app);
    let sent = client
        .sign_in("code-post", |nonce| {
            signed(
                &app.issuer,
                &app.issuer.claims(nonce, "post-1", "post@example.test"),
            )
        })
        .await;
    assert_eq!(sent.status, StatusCode::SEE_OTHER, "{:?}", sent.body);
    let request = &app.issuer.received(TOKEN_PATH).await[0];
    assert!(request.headers.get("authorization").is_none());
    let body = String::from_utf8(request.body.clone()).unwrap();
    assert!(body.contains("&client_id=chan+gateway%3A1"), "{body}");
    assert!(
        body.contains("&client_secret=oidc-secret%3A%2F%2B%3D%25sentinel"),
        "{body}"
    );
    app.cleanup().await;
}

#[tokio::test]
async fn a_github_user_with_the_same_verified_email_is_attached() {
    let app = TestApp::new().await;
    let email = "dana@example.test";
    let github = app
        .profile
        .upsert_by_identity("github", "999", Some(email), Some("Dana"), None)
        .await
        .unwrap();
    let user_id = github.user.id;

    let mut client = Client::new(&app);
    let sent = client
        .sign_in("code-attach", |nonce| {
            signed(
                &app.issuer,
                &app.issuer.claims(nonce, "dana-1", "Dana@Example.test"),
            )
        })
        .await;
    assert_eq!(sent.status, StatusCode::SEE_OTHER, "{:?}", sent.body);
    assert_eq!(client.me().await.body["user"]["id"], user_id.to_string());
    assert_eq!(app.user_count().await, 1);
    let identities = app.identities().await;
    assert_eq!(identities.len(), 2, "{identities:?}");
    assert!(identities.iter().all(|identity| identity.0 == user_id));
    assert_eq!(identities[1].1, "oidc");
    assert_eq!(identities[1].2, app.subject("dana-1"));
    app.cleanup().await;
}

#[tokio::test]
async fn an_unverified_email_is_not_passed_so_nothing_attaches() {
    let app = TestApp::new().await;
    let email = "erin@example.test";
    let github = app
        .profile
        .upsert_by_identity("github", "1000", Some(email), Some("Erin"), None)
        .await
        .unwrap();
    for (code, verified) in [
        ("code-unverified", json!(false)),
        ("code-string", json!("true")),
        ("code-absent", Value::Null),
    ] {
        let mut client = Client::new(&app);
        let sent = client
            .sign_in(code, |nonce| {
                let mut claims = app.issuer.claims(nonce, "erin-1", email);
                claims["email_verified"] = verified.clone();
                signed(&app.issuer, &claims)
            })
            .await;
        // Profile refuses a new identity without an email: no account is
        // created and none is attached.
        assert_eq!(sent.status, StatusCode::BAD_REQUEST, "{code}");
        assert_ne!(sent.body, json!({ "error": REFUSED }), "{code}");
        assert_eq!(client.me().await.status, StatusCode::UNAUTHORIZED, "{code}");
    }
    assert_eq!(app.user_count().await, 1);
    let identities = app.identities().await;
    assert_eq!(identities.len(), 1);
    assert_eq!(identities[0].0, github.user.id);
    app.cleanup().await;
}

/// Makes an ID token from the nonce of the sign-in it answers.
type Make<'a> = Box<dyn Fn(&str) -> String + 'a>;

/// A token whose header is `header` and claims `claims`, both written as
/// given, signed by `key`.
fn raw_token(key: &TestKey, header: Value, claims: &str) -> String {
    key.sign_with_header(&header.to_string(), claims)
}

#[tokio::test]
async fn each_invalid_id_token_refuses_without_a_session() {
    let app = TestApp::new().await;
    let issuer = app.issuer.issuer();
    let other = TestKey::ed25519();
    let other_key = &other;
    let header = json!({ "alg": "EdDSA", "kid": KID });
    let fake = &app.issuer;
    let claims = move |nonce: &str| fake.claims(nonce, "refused-1", "refused@example.test");
    let with = move |name: &'static str, value: Value| -> Make<'_> {
        Box::new(move |nonce: &str| {
            let mut claims = claims(nonce);
            claims[name] = value.clone();
            signed(fake, &claims)
        })
    };
    let without = move |name: &'static str| -> Make<'_> {
        Box::new(move |nonce: &str| {
            let mut claims = claims(nonce);
            claims.as_object_mut().unwrap().remove(name);
            signed(fake, &claims)
        })
    };
    let cases: Vec<(&str, &str, Make<'_>)> = vec![
        (
            "wrong iss",
            "iss_mismatch",
            with("iss", json!("https://evil.example.test")),
        ),
        (
            "iss with a slash added",
            "iss_mismatch",
            with("iss", json!(format!("{issuer}/"))),
        ),
        (
            "wrong aud",
            "aud_mismatch",
            with("aud", json!("another-client")),
        ),
        (
            "aud list without the client",
            "aud_mismatch",
            with("aud", json!(["a", "b"])),
        ),
        (
            "azp mismatch with several audiences",
            "azp_mismatch",
            Box::new(move |nonce: &str| {
                let mut claims = claims(nonce);
                claims["aud"] = json!([CLIENT_ID, "another-client"]);
                claims["azp"] = json!("another-client");
                signed(fake, &claims)
            }),
        ),
        (
            "several audiences and no azp",
            "azp_mismatch",
            with("aud", json!([CLIENT_ID, "another-client"])),
        ),
        (
            "azp mismatch with one audience",
            "azp_mismatch",
            with("azp", json!("another-client")),
        ),
        ("expired", "expired", with("exp", json!(now() - 1))),
        (
            "iat ahead",
            "iat_in_future",
            with("iat", json!(now() + 120)),
        ),
        (
            "nbf ahead",
            "nbf_in_future",
            with("nbf", json!(now() + 120)),
        ),
        (
            "nonce mismatch",
            "nonce_mismatch",
            with("nonce", json!("another-nonce")),
        ),
        ("no nonce claim", "nonce_missing", without("nonce")),
        ("empty sub", "sub_invalid", with("sub", json!(""))),
        (
            "bad signature",
            "signature_invalid",
            Box::new(move |nonce: &str| other_key.sign(KID, &claims(nonce))),
        ),
        (
            "payload swapped",
            "signature_invalid",
            Box::new(move |nonce: &str| {
                let good = signed(fake, &claims(nonce));
                let mut forged = claims(nonce);
                forged["sub"] = json!("someone-else");
                let parts: Vec<&str> = good.split('.').collect();
                format!(
                    "{}.{}.{}",
                    parts[0],
                    encode_segment(&forged.to_string()),
                    parts[2]
                )
            }),
        ),
        (
            "alg none",
            "alg_not_allowed",
            Box::new(move |nonce: &str| {
                let header = json!({ "alg": "none", "kid": KID });
                format!(
                    "{}.{}.",
                    encode_segment(&header.to_string()),
                    encode_segment(&claims(nonce).to_string())
                )
            }),
        ),
        (
            "HS256 keyed with the public key",
            "alg_not_allowed",
            Box::new(move |nonce: &str| {
                let header = json!({ "alg": "HS256", "kid": KID });
                let input = format!(
                    "{}.{}",
                    encode_segment(&header.to_string()),
                    encode_segment(&claims(nonce).to_string())
                );
                let public = fake.key.jwk(KID)["x"].as_str().unwrap().to_owned();
                let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, public.as_bytes());
                let tag = ring::hmac::sign(&key, input.as_bytes());
                format!("{input}.{}", URL_SAFE_NO_PAD.encode(tag.as_ref()))
            }),
        ),
        (
            "crit",
            "crit_present",
            Box::new(move |nonce: &str| {
                let header = json!({ "alg": "EdDSA", "kid": KID, "crit": ["exp"] });
                raw_token(&fake.key, header, &claims(nonce).to_string())
            }),
        ),
        (
            "a repeated claim",
            "claims_unreadable",
            Box::new(move |nonce: &str| {
                let text = claims(nonce).to_string();
                let repeated = format!(r#"{{"sub":"someone-else",{}"#, &text[1..]);
                raw_token(&fake.key, header.clone(), &repeated)
            }),
        ),
        (
            "an unknown kid",
            "no_usable_key",
            Box::new(move |nonce: &str| other_key.sign("key-unknown", &claims(nonce))),
        ),
        (
            "not a JWS",
            "malformed_token",
            Box::new(|_: &str| "not-a-token".to_string()),
        ),
    ];
    for (index, (case, reason, make)) in cases.into_iter().enumerate() {
        let mut client = Client::new(&app);
        let code = format!("code-refused-{index}");
        let (state, nonce) = client.start().await;
        let token = make(&nonce);
        app.issuer.answer_code(&code, &token).await;
        let (sent, logs) =
            logged(client.get(&format!("/auth/oidc/callback?code={code}&state={state}"))).await;
        assert!(!logs.contains(&token), "{case}: the token is logged");
        assert_refused(&app, &mut client, sent, &logs, reason, 0).await;
    }
    // The fixed set was fetched once for all of them.
    assert_eq!(app.issuer.received(JWKS_PATH).await.len(), 1);
    app.cleanup().await;
}

#[tokio::test]
async fn a_session_without_a_nonce_is_refused() {
    let app = TestApp::new().await;
    let redirect = Url::parse(REDIRECT_URI).unwrap();
    let (result, logs) = logged(app.provider.exchange(
        "code",
        oauth2::PkceCodeVerifier::new("verifier".into()),
        &redirect,
        None,
    ))
    .await;
    match result {
        Err(identity::error::Error::BadRequest(message)) => assert_eq!(message, REFUSED),
        Err(other) => panic!("unexpected error {other:?}"),
        Ok(_) => panic!("a sign-in without a nonce succeeded"),
    }
    assert!(logs.contains("reason=nonce_missing_in_session"), "{logs}");
    // Refused before any call to the issuer.
    assert!(app
        .issuer
        .server
        .received_requests()
        .await
        .unwrap()
        .is_empty());
    app.cleanup().await;
}

#[tokio::test]
async fn every_algorithm_and_tolerated_key_forms_are_accepted() {
    let rsa = TestKey::rsa();
    let p256 = TestKey::p256();
    let ed25519 = TestKey::ed25519();
    let issuer = FakeIssuer::bare(MockServer::start().await, TestKey::ed25519());
    issuer.mount_discovery(issuer.discovery()).await;
    issuer
        .mount_jwks(vec![
            // Unusable entries beside the good ones are skipped.
            json!({ "kty": "RSA", "kid": "rsa", "n": "!!", "e": "AQAB" }),
            json!({ "kty": "OKP", "crv": "Ed448", "kid": "ed", "x": "AAAA" }),
            json!({ "kty": "EC", "crv": "P-256", "kid": "p256", "use": "enc", "x": "AA", "y": "AA" }),
            json!("not an object"),
            json!({ "kid": "no-kty" }),
            rsa.jwk_with_leading_zeros("rsa"),
            p256.jwk("p256"),
            ed25519.jwk("ed"),
        ])
        .await;
    let app = TestApp::with(issuer, OidcTuning::default()).await;
    for (index, (kid, key)) in [("rsa", &rsa), ("p256", &p256), ("ed", &ed25519)]
        .into_iter()
        .enumerate()
    {
        let mut client = Client::new(&app);
        let sent = client
            .sign_in(&format!("code-alg-{index}"), |nonce| {
                let mut claims =
                    app.issuer
                        .claims(nonce, &format!("alg-{kid}"), &format!("{kid}@example.test"));
                // A float expiry is a number like any other.
                claims["exp"] = json!(now() as f64 + 300.5);
                key.sign(kid, &claims)
            })
            .await;
        assert_eq!(sent.status, StatusCode::SEE_OTHER, "{kid}: {:?}", sent.body);
        assert_eq!(client.me().await.status, StatusCode::OK, "{kid}");
    }
    assert_eq!(app.user_count().await, 3);
    app.cleanup().await;
}

fn fast_tuning() -> OidcTuning {
    OidcTuning {
        failure_period: Duration::from_millis(300),
        jwks_min_refetch: Duration::ZERO,
        ..OidcTuning::default()
    }
}

#[tokio::test]
async fn an_unknown_kid_fetches_the_set_once_more_then_refuses_or_rotates() {
    let app = TestApp::with(FakeIssuer::start().await, fast_tuning()).await;
    let ok = Client::new(&app)
        .sign_in("code-kid-0", |nonce| {
            signed(
                &app.issuer,
                &app.issuer.claims(nonce, "kid-1", "kid@example.test"),
            )
        })
        .await;
    assert_eq!(ok.status, StatusCode::SEE_OTHER);
    assert_eq!(app.issuer.received(JWKS_PATH).await.len(), 1);

    // A key the cached set lacks: one refetch, still absent, refused.
    let rotated = TestKey::p256();
    let mut client = Client::new(&app);
    let (state, nonce) = client.start().await;
    let claims = app.issuer.claims(&nonce, "kid-1", "kid@example.test");
    app.issuer
        .answer_code("code-kid-1", &rotated.sign("key-2", &claims))
        .await;
    let (sent, logs) = logged(client.get(&format!(
        "/auth/oidc/callback?code=code-kid-1&state={state}"
    )))
    .await;
    assert_eq!(sent.status, StatusCode::BAD_REQUEST);
    assert!(logs.contains("reason=no_usable_key"), "{logs}");
    assert_eq!(app.issuer.received(JWKS_PATH).await.len(), 2);

    // The issuer rotates: the refetch finds the new key.
    app.issuer.server.reset().await;
    app.issuer.mount_discovery(app.issuer.discovery()).await;
    app.issuer.mount_jwks(vec![rotated.jwk("key-2")]).await;
    let sent = Client::new(&app)
        .sign_in("code-kid-2", |nonce| {
            rotated.sign(
                "key-2",
                &app.issuer.claims(nonce, "kid-1", "kid@example.test"),
            )
        })
        .await;
    assert_eq!(sent.status, StatusCode::SEE_OTHER, "{:?}", sent.body);
    assert_eq!(app.issuer.received(JWKS_PATH).await.len(), 1);
    app.cleanup().await;
}

#[tokio::test]
async fn a_set_fetched_for_this_token_or_lately_is_not_fetched_again() {
    // The first verification fetches the set: a missing key then refuses
    // with no second fetch, whatever the period.
    let app = TestApp::with(FakeIssuer::start().await, fast_tuning()).await;
    let mut client = Client::new(&app);
    let sent = client
        .sign_in("code-fresh", |nonce| {
            TestKey::ed25519().sign(
                "key-unknown",
                &app.issuer.claims(nonce, "f-1", "f@example.test"),
            )
        })
        .await;
    assert_eq!(sent.status, StatusCode::BAD_REQUEST);
    assert_eq!(app.issuer.received(JWKS_PATH).await.len(), 1);
    app.cleanup().await;

    // Within the minimum period the cached set is not fetched again.
    let app = TestApp::with(FakeIssuer::start().await, OidcTuning::default()).await;
    let ok = Client::new(&app)
        .sign_in("code-period-0", |nonce| {
            signed(
                &app.issuer,
                &app.issuer.claims(nonce, "p-1", "p@example.test"),
            )
        })
        .await;
    assert_eq!(ok.status, StatusCode::SEE_OTHER);
    for index in 1..=3 {
        let mut client = Client::new(&app);
        let (state, nonce) = client.start().await;
        let token = TestKey::ed25519().sign(
            "key-unknown",
            &app.issuer.claims(&nonce, "p-1", "p@example.test"),
        );
        app.issuer
            .answer_code(&format!("code-period-{index}"), &token)
            .await;
        let (sent, logs) = logged(client.get(&format!(
            "/auth/oidc/callback?code=code-period-{index}&state={state}"
        )))
        .await;
        assert_refused(&app, &mut client, sent, &logs, "no_usable_key", 1).await;
    }
    assert_eq!(app.issuer.received(JWKS_PATH).await.len(), 1);
    app.cleanup().await;
}

#[tokio::test]
async fn an_unusable_discovery_answers_unavailable() {
    let oversized = "x".repeat(64 * 1024);
    type Document = Box<dyn Fn(&FakeIssuer) -> Value>;
    let cases: Vec<(&str, Document)> = vec![
        (
            "issuer_mismatch",
            Box::new(|issuer| {
                let mut document = issuer.discovery();
                document["issuer"] = json!(format!("{}/", issuer.issuer()));
                document
            }),
        ),
        (
            "endpoint_not_https",
            Box::new(|issuer| {
                let mut document = issuer.discovery();
                document["token_endpoint"] = json!("http://idp.example.test/token");
                document
            }),
        ),
        (
            "endpoint_not_https",
            Box::new(|issuer| {
                let mut document = issuer.discovery();
                document["jwks_uri"] = json!("http://localhost/jwks");
                document
            }),
        ),
        (
            "no_supported_client_auth",
            Box::new(|issuer| {
                let mut document = issuer.discovery();
                document["token_endpoint_auth_methods_supported"] = json!(["private_key_jwt"]);
                document
            }),
        ),
        (
            "response_too_large",
            Box::new(move |issuer| {
                let mut document = issuer.discovery();
                document["padding"] = json!(oversized.clone());
                document
            }),
        ),
    ];
    for (reason, document) in cases {
        let issuer = FakeIssuer::bare(MockServer::start().await, TestKey::ed25519());
        issuer.mount_discovery(document(&issuer)).await;
        let app = TestApp::with(issuer, OidcTuning::default()).await;
        let mut client = Client::new(&app);
        let (sent, logs) = logged(client.get("/auth/oidc")).await;
        assert_eq!(sent.status, StatusCode::SERVICE_UNAVAILABLE, "{reason}");
        assert_eq!(sent.body, json!({ "error": UNAVAILABLE }), "{reason}");
        assert!(!sent.body.to_string().contains(LABEL));
        assert!(
            logs.contains("oidc discovery failed") && logs.contains(&format!("reason={reason}")),
            "{reason}: {logs}"
        );
        assert!(app.issuer.received(TOKEN_PATH).await.is_empty());
        assert_no_session(&app, &mut client, 0).await;
        app.cleanup().await;
    }
}

#[tokio::test]
async fn an_unreachable_issuer_leaves_the_rest_serving_and_recovers_without_a_restart() {
    // A port held but not listening, so a connection is refused, until the
    // issuer comes up on it; no other test can take it in between.
    let reserved = tokio::net::TcpSocket::new_v4().unwrap();
    reserved.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let address = reserved.local_addr().unwrap();
    let tuning = OidcTuning {
        failure_period: Duration::from_millis(500),
        ..OidcTuning::default()
    };
    let key = TestKey::ed25519();
    let provider = Arc::new(
        OidcProvider::for_tests(
            &format!("http://{address}"),
            CLIENT_ID,
            CLIENT_SECRET,
            LABEL,
            tuning,
        )
        .unwrap(),
    );
    // The app starts without reaching the issuer.
    let pending_issuer = FakeIssuer::bare(MockServer::start().await, TestKey::ed25519());
    let app = TestApp::with_provider(pending_issuer, provider).await;
    let mut client = Client::new(&app);
    assert_eq!(client.get("/healthz").await.status, StatusCode::OK);
    let providers = client.get("/api/providers").await;
    assert_eq!(
        providers.body,
        json!({ "providers": ["oidc"], "labels": { "oidc": LABEL } })
    );

    let (sent, logs) = logged(client.get("/auth/oidc")).await;
    assert_eq!(sent.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(sent.body, json!({ "error": UNAVAILABLE }));
    assert!(logs.contains("reason=connect_failed"), "{logs}");

    // The issuer comes up; within the failure period the gateway still
    // answers at once, without asking it.
    let listener = reserved
        .listen(1024)
        .and_then(|listener| listener.into_std())
        .expect("listen on the held port");
    let server = MockServer::builder().listener(listener).start().await;
    let issuer = FakeIssuer::bare(server, key);
    issuer.mount_discovery(issuer.discovery()).await;
    issuer.mount_jwks(vec![issuer.key.jwk(KID)]).await;
    let sent = client.get("/auth/oidc").await;
    assert_eq!(sent.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(issuer.server.received_requests().await.unwrap().is_empty());

    tokio::time::sleep(Duration::from_millis(600)).await;
    let (state, nonce) = client.start().await;
    let token = issuer
        .key
        .sign(KID, &issuer.claims(&nonce, "back-1", "back@example.test"));
    issuer.answer_code("code-back", &token).await;
    let sent = client
        .get(&format!("/auth/oidc/callback?code=code-back&state={state}"))
        .await;
    assert_eq!(sent.status, StatusCode::SEE_OTHER, "{:?}", sent.body);
    assert_eq!(client.me().await.status, StatusCode::OK);
    assert_eq!(issuer.received(DISCOVERY_PATH).await.len(), 1);
    app.cleanup().await;
}

#[tokio::test]
async fn concurrent_first_sign_ins_fetch_discovery_once() {
    let issuer = FakeIssuer::bare(MockServer::start().await, TestKey::ed25519());
    Mock::given(method("GET"))
        .and(path(DISCOVERY_PATH))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(issuer.discovery())
                .set_delay(Duration::from_millis(300)),
        )
        .mount(&issuer.server)
        .await;
    let app = TestApp::with(issuer, OidcTuning::default()).await;
    let mut starts = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let router = app.router.clone();
        starts.spawn(async move {
            let request = Request::get("/auth/oidc").body(Body::empty()).unwrap();
            router.oneshot(request).await.unwrap().status()
        });
    }
    let statuses = starts.join_all().await;
    assert!(
        statuses
            .iter()
            .all(|status| *status == StatusCode::SEE_OTHER),
        "{statuses:?}"
    );
    assert_eq!(app.issuer.received(DISCOVERY_PATH).await.len(), 1);
    app.cleanup().await;
}

#[tokio::test]
async fn a_stale_discovery_keeps_serving_while_one_task_refreshes_it() {
    let tuning = OidcTuning {
        discovery_max_age: Duration::from_millis(200),
        ..OidcTuning::default()
    };
    let app = TestApp::with(FakeIssuer::start().await, tuning).await;
    let first = Client::new(&app).get("/auth/oidc").await;
    assert!(first.location.starts_with(&app.issuer.url("/authorize?")));

    // The issuer moves its authorize endpoint and answers slowly, though
    // within the 3 s discovery timeout.
    app.issuer.server.reset().await;
    let mut moved = app.issuer.discovery();
    moved["authorization_endpoint"] = json!(app.issuer.url("/authorize-moved"));
    Mock::given(method("GET"))
        .and(path(DISCOVERY_PATH))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(moved)
                .set_delay(Duration::from_secs(2)),
        )
        .mount(&app.issuer.server)
        .await;
    tokio::time::sleep(Duration::from_millis(250)).await;

    let started = Instant::now();
    for _ in 0..3 {
        let sent = Client::new(&app).get("/auth/oidc").await;
        assert!(
            sent.location.starts_with(&app.issuer.url("/authorize?")),
            "the stale copy serves: {}",
            sent.location
        );
    }
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "{:?}",
        started.elapsed()
    );

    // One refresh served the three stale reads; once it lands, the moved
    // endpoint serves.
    tokio::time::sleep_until((started + Duration::from_secs(4)).into()).await;
    assert_eq!(app.issuer.received(DISCOVERY_PATH).await.len(), 1);
    let sent = Client::new(&app).get("/auth/oidc").await;
    assert!(
        sent.location
            .starts_with(&app.issuer.url("/authorize-moved?")),
        "{}",
        sent.location
    );
    app.cleanup().await;
}

#[tokio::test]
async fn a_failing_refresh_serves_the_copy_until_the_ceiling_then_recovers() {
    // Every period here is at least 400 ms, so a stall of a few hundred
    // milliseconds moves no step across another.
    let failure_period = Duration::from_millis(1600);
    let ceiling = Duration::from_millis(6000);
    let tuning = OidcTuning {
        discovery_max_age: Duration::from_millis(400),
        discovery_ceiling: ceiling,
        failure_period,
        ..OidcTuning::default()
    };
    let app = TestApp::with(FakeIssuer::start().await, tuning).await;
    let fetched = Instant::now();
    let first = Client::new(&app).get("/auth/oidc").await;
    assert!(first.location.starts_with(&app.issuer.url("/authorize?")));

    // Discovery fails from here on; the reset also clears the recorded
    // requests, so each one counted below is a refresh attempt.
    app.issuer.server.reset().await;
    Mock::given(method("GET"))
        .and(path(DISCOVERY_PATH))
        .respond_with(ResponseTemplate::new(500))
        .mount(&app.issuer.server)
        .await;
    tokio::time::sleep(Duration::from_millis(600)).await;

    // Every stale read is served from the copy, and the refreshes behind
    // them start at least a failure period apart: at most three in 3.6 s.
    let window = Instant::now() + Duration::from_millis(3600);
    let mut reads = 0;
    while Instant::now() < window {
        let sent = Client::new(&app).get("/auth/oidc").await;
        assert_eq!(sent.status, StatusCode::SEE_OTHER, "{:?}", sent.body);
        assert!(sent.location.starts_with(&app.issuer.url("/authorize?")));
        reads += 1;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The last read's refresh lands; no read starts another meanwhile.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let attempts = app.issuer.received(DISCOVERY_PATH).await.len();
    assert!(
        (2..=3).contains(&attempts),
        "{attempts} refreshes behind {reads} reads"
    );

    // Past the ceiling, and past the last failure's period, the copy is
    // not served: the read fetches in line and answers unavailable.
    let past = (fetched + ceiling + Duration::from_millis(400))
        .max(Instant::now() + failure_period + Duration::from_millis(400));
    tokio::time::sleep_until(past.into()).await;
    let sent = Client::new(&app).get("/auth/oidc").await;
    assert_eq!(sent.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(sent.body, json!({ "error": UNAVAILABLE }));
    assert_eq!(
        app.issuer.received(DISCOVERY_PATH).await.len(),
        attempts + 1
    );
    // Within the failure period that answer repeats without a fetch.
    let sent = Client::new(&app).get("/auth/oidc").await;
    assert_eq!(sent.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        app.issuer.received(DISCOVERY_PATH).await.len(),
        attempts + 1
    );

    // The issuer comes back; after the failure period sign-in works again.
    app.issuer.server.reset().await;
    app.issuer.mount_discovery(app.issuer.discovery()).await;
    app.issuer.mount_jwks(vec![app.issuer.key.jwk(KID)]).await;
    tokio::time::sleep(failure_period + Duration::from_millis(400)).await;
    let sent = Client::new(&app).get("/auth/oidc").await;
    assert_eq!(sent.status, StatusCode::SEE_OTHER, "{:?}", sent.body);
    assert!(sent.location.starts_with(&app.issuer.url("/authorize?")));
    assert_eq!(app.issuer.received(DISCOVERY_PATH).await.len(), 1);
    app.cleanup().await;
}

#[tokio::test]
async fn an_exchange_past_the_deadline_answers_bad_gateway() {
    let tuning = OidcTuning {
        deadline: Duration::from_millis(300),
        ..OidcTuning::default()
    };
    let app = TestApp::with(FakeIssuer::start().await, tuning).await;
    let mut client = Client::new(&app);
    let (state, nonce) = client.start().await;
    let token = signed(
        &app.issuer,
        &app.issuer.claims(&nonce, "slow-1", "slow@example.test"),
    );
    app.issuer
        .answer_code_with(
            "code-slow",
            ResponseTemplate::new(200)
                .set_body_json(json!({ "id_token": token, "access_token": "a" }))
                .set_delay(Duration::from_secs(8)),
        )
        .await;
    let started = Instant::now();
    let (sent, logs) =
        logged(client.get(&format!("/auth/oidc/callback?code=code-slow&state={state}"))).await;
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(sent.status, StatusCode::BAD_GATEWAY);
    assert!(logs.contains("reason=deadline"), "{logs}");
    assert_no_session(&app, &mut client, 0).await;
    app.cleanup().await;
}

#[tokio::test]
async fn a_refused_token_request_logs_only_its_status_and_error_code() {
    let app = TestApp::new().await;
    let mut client = Client::new(&app);
    let (state, _) = client.start().await;
    app.issuer
        .answer_code_with(
            "code-denied",
            ResponseTemplate::new(400).set_body_json(json!({
                "error": "invalid_grant",
                "error_description": "DESCRIPTION-SENTINEL for code-denied",
            })),
        )
        .await;
    let (sent, logs) = logged(client.get(&format!(
        "/auth/oidc/callback?code=code-denied&state={state}"
    )))
    .await;
    assert_eq!(sent.status, StatusCode::BAD_GATEWAY);
    assert_eq!(sent.body, json!({ "error": "upstream unreachable" }));
    assert!(logs.contains("oidc token request refused"), "{logs}");
    assert!(
        logs.contains("status=400") && logs.contains("error=invalid_grant"),
        "{logs}"
    );
    assert!(!logs.contains("DESCRIPTION-SENTINEL"), "{logs}");
    assert!(!logs.contains("code-denied"), "{logs}");
    assert_no_session(&app, &mut client, 0).await;
    app.cleanup().await;
}

#[tokio::test]
async fn oversized_answers_from_the_issuer_fail_the_sign_in() {
    let padding = "x".repeat(64 * 1024);

    // A token answer past 64 KiB.
    let app = TestApp::new().await;
    let mut client = Client::new(&app);
    let (state, nonce) = client.start().await;
    let token = signed(
        &app.issuer,
        &app.issuer.claims(&nonce, "big-1", "big@example.test"),
    );
    app.issuer
        .answer_code_with(
            "code-big",
            ResponseTemplate::new(200)
                .set_body_json(json!({ "id_token": token, "padding": padding })),
        )
        .await;
    let (sent, logs) =
        logged(client.get(&format!("/auth/oidc/callback?code=code-big&state={state}"))).await;
    assert_eq!(sent.status, StatusCode::BAD_GATEWAY);
    assert!(
        logs.contains("oidc token request failed") && logs.contains("reason=response_too_large"),
        "{logs}"
    );
    assert_no_session(&app, &mut client, 0).await;
    app.cleanup().await;

    // A key set past 256 KiB.
    let issuer = FakeIssuer::bare(MockServer::start().await, TestKey::ed25519());
    issuer.mount_discovery(issuer.discovery()).await;
    let mut keys = vec![issuer.key.jwk(KID)];
    keys.extend((0..5).map(|_| json!({ "kty": "oct", "k": padding.clone() })));
    issuer.mount_jwks(keys).await;
    let app = TestApp::with(issuer, OidcTuning::default()).await;
    let mut client = Client::new(&app);
    let (state, nonce) = client.start().await;
    let token = signed(
        &app.issuer,
        &app.issuer.claims(&nonce, "big-2", "big@example.test"),
    );
    app.issuer.answer_code("code-big-keys", &token).await;
    let (sent, logs) = logged(client.get(&format!(
        "/auth/oidc/callback?code=code-big-keys&state={state}"
    )))
    .await;
    assert_eq!(sent.status, StatusCode::BAD_GATEWAY);
    assert!(
        logs.contains("oidc key set fetch failed") && logs.contains("reason=response_too_large"),
        "{logs}"
    );
    assert_no_session(&app, &mut client, 0).await;
    app.cleanup().await;
}

/// Mount userinfo answering the access token of `code` with `answer`.
async fn mount_userinfo(issuer: &FakeIssuer, code: &str, answer: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path(USERINFO_PATH))
        .and(wiremock::matchers::header(
            "authorization",
            format!("Bearer access-{code}").as_str(),
        ))
        .and(wiremock::matchers::header("accept", "application/json"))
        .respond_with(answer)
        .mount(&issuer.server)
        .await;
}

/// Claims without an email, so the gateway asks userinfo.
fn claims_without_email(issuer: &FakeIssuer, nonce: &str, sub: &str) -> Value {
    let mut claims = issuer.claims(nonce, sub, "unused@example.test");
    let object = claims.as_object_mut().unwrap();
    object.remove("email");
    object.remove("email_verified");
    object.remove("name");
    claims
}

#[tokio::test]
async fn userinfo_supplies_a_verified_email_the_id_token_lacks() {
    let app = TestApp::new().await;
    mount_userinfo(
        &app.issuer,
        "code-ui",
        ResponseTemplate::new(200).set_body_json(json!({
            "sub": "ui-1",
            "email": "uma@example.test",
            "email_verified": true,
            "name": "Uma",
            "preferred_username": "uma",
        })),
    )
    .await;
    let mut client = Client::new(&app);
    let sent = client
        .sign_in("code-ui", |nonce| {
            signed(
                &app.issuer,
                &claims_without_email(&app.issuer, nonce, "ui-1"),
            )
        })
        .await;
    assert_eq!(sent.status, StatusCode::SEE_OTHER, "{:?}", sent.body);
    let me = client.me().await;
    assert_eq!(me.body["user"]["email"], "uma@example.test");
    assert_eq!(me.body["user"]["display_name"], "Uma");
    assert_eq!(app.issuer.received(USERINFO_PATH).await.len(), 1);
    app.cleanup().await;
}

#[tokio::test]
async fn userinfo_answers_that_fail_the_sign_in() {
    let app = TestApp::new().await;
    let cases: Vec<(&str, ResponseTemplate, StatusCode, &str)> = vec![
        (
            "code-ui-sub",
            ResponseTemplate::new(200).set_body_json(json!({
                "sub": "someone-else",
                "email": "uma@example.test",
                "email_verified": true,
            })),
            StatusCode::BAD_REQUEST,
            "reason=userinfo_sub_mismatch",
        ),
        (
            "code-ui-jwt",
            ResponseTemplate::new(200)
                .set_body_raw("eyJhbGciOiJFZERTQSJ9.e30.sig", "application/jwt"),
            StatusCode::BAD_GATEWAY,
            "reason=userinfo_jwt",
        ),
        (
            "code-ui-500",
            ResponseTemplate::new(500),
            StatusCode::BAD_GATEWAY,
            "reason=http_status status=500",
        ),
        (
            "code-ui-big",
            ResponseTemplate::new(200).set_body_json(json!({
                "sub": "ui-2",
                "padding": "x".repeat(64 * 1024),
            })),
            StatusCode::BAD_GATEWAY,
            "reason=response_too_large",
        ),
        (
            "code-ui-string",
            ResponseTemplate::new(200).set_body_json(json!({
                "sub": "ui-2",
                "email": "uma@example.test",
                "email_verified": "true",
            })),
            // No verified email: profile refuses a new identity.
            StatusCode::BAD_REQUEST,
            "",
        ),
    ];
    for (code, answer, status, reason) in cases {
        mount_userinfo(&app.issuer, code, answer).await;
        let mut client = Client::new(&app);
        let (sent, logs) = logged(client.sign_in(code, |nonce| {
            signed(
                &app.issuer,
                &claims_without_email(&app.issuer, nonce, "ui-2"),
            )
        }))
        .await;
        assert_eq!(sent.status, status, "{code}: {:?} {logs}", sent.body);
        assert!(logs.contains(reason), "{code}: {logs}");
        assert!(!logs.contains(&format!("access-{code}")), "{code}: {logs}");
        assert_no_session(&app, &mut client, 0).await;
    }
    app.cleanup().await;
}

#[tokio::test]
async fn no_email_and_no_userinfo_endpoint_creates_no_account() {
    let issuer = FakeIssuer::bare(MockServer::start().await, TestKey::ed25519());
    let mut document = issuer.discovery();
    document
        .as_object_mut()
        .unwrap()
        .remove("userinfo_endpoint");
    issuer.mount_discovery(document).await;
    issuer.mount_jwks(vec![issuer.key.jwk(KID)]).await;
    let app = TestApp::with(issuer, OidcTuning::default()).await;
    let mut client = Client::new(&app);
    let sent = client
        .sign_in("code-no-ui", |nonce| {
            signed(
                &app.issuer,
                &claims_without_email(&app.issuer, nonce, "nu-1"),
            )
        })
        .await;
    assert_eq!(sent.status, StatusCode::BAD_REQUEST);
    assert!(app.issuer.received(USERINFO_PATH).await.is_empty());
    assert_no_session(&app, &mut client, 0).await;
    app.cleanup().await;
}

#[tokio::test]
async fn a_bad_return_to_refuses_before_the_issuer_is_asked() {
    let app = TestApp::new().await;
    let mut client = Client::new(&app);
    for return_to in ["https%3A%2F%2Fevil.example%2F", "%2F%2Fevil.example%2Fx"] {
        let sent = client
            .get(&format!("/auth/oidc?return_to={return_to}"))
            .await;
        assert_eq!(sent.status, StatusCode::BAD_REQUEST, "{return_to}");
    }
    // Starting the sign-in would have fetched discovery.
    assert!(app
        .issuer
        .server
        .received_requests()
        .await
        .unwrap()
        .is_empty());
    // Without it, the same start reaches the issuer.
    client.start().await;
    assert_eq!(app.issuer.received(DISCOVERY_PATH).await.len(), 1);
    app.cleanup().await;
}

#[tokio::test]
async fn redirects_from_the_issuer_are_not_followed() {
    // Discovery answers 302 to a valid document elsewhere.
    let issuer = FakeIssuer::bare(MockServer::start().await, TestKey::ed25519());
    let moved = "/moved/openid-configuration";
    Mock::given(method("GET"))
        .and(path(DISCOVERY_PATH))
        .respond_with(ResponseTemplate::new(302).insert_header("location", issuer.url(moved)))
        .mount(&issuer.server)
        .await;
    Mock::given(method("GET"))
        .and(path(moved))
        .respond_with(ResponseTemplate::new(200).set_body_json(issuer.discovery()))
        .mount(&issuer.server)
        .await;
    let app = TestApp::with(issuer, OidcTuning::default()).await;
    let mut client = Client::new(&app);
    let (sent, logs) = logged(client.get("/auth/oidc")).await;
    assert_eq!(sent.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        logs.contains("oidc discovery failed") && logs.contains("reason=http_status status=302"),
        "{logs}"
    );
    assert!(app.issuer.received(moved).await.is_empty());
    app.cleanup().await;

    // The token endpoint answers 307 to one that would redeem the code: a
    // followed 307 would post the code and the verifier there again.
    let app = TestApp::new().await;
    let mut client = Client::new(&app);
    let (state, nonce) = client.start().await;
    let token = signed(
        &app.issuer,
        &app.issuer.claims(&nonce, "moved-1", "moved@example.test"),
    );
    Mock::given(method("POST"))
        .and(path("/token-moved"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "id_token": token, "access_token": "a" })),
        )
        .mount(&app.issuer.server)
        .await;
    app.issuer
        .answer_code_with(
            "code-moved",
            ResponseTemplate::new(307).insert_header("location", app.issuer.url("/token-moved")),
        )
        .await;
    let (sent, logs) = logged(client.get(&format!(
        "/auth/oidc/callback?code=code-moved&state={state}"
    )))
    .await;
    assert_eq!(sent.status, StatusCode::BAD_GATEWAY);
    assert!(
        logs.contains("oidc token request refused") && logs.contains("status=307"),
        "{logs}"
    );
    assert!(app.issuer.received("/token-moved").await.is_empty());
    assert_no_session(&app, &mut client, 0).await;
    app.cleanup().await;
}

#[tokio::test]
async fn an_issuer_with_a_path_is_matched_as_written_with_or_without_its_slash() {
    for (written, other) in [
        ("/realms/chan", "/realms/chan/"),
        ("/realms/chan/", "/realms/chan"),
    ] {
        let fake = FakeIssuer::bare(MockServer::start().await, TestKey::ed25519());
        let raw = fake.url(written);
        let mut document = fake.discovery();
        document["issuer"] = json!(raw);
        // One trailing slash is dropped before the well-known path.
        Mock::given(method("GET"))
            .and(path("/realms/chan/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(document))
            .mount(&fake.server)
            .await;
        fake.mount_jwks(vec![fake.key.jwk(KID)]).await;
        let provider = Arc::new(
            OidcProvider::for_tests(&raw, CLIENT_ID, CLIENT_SECRET, LABEL, OidcTuning::default())
                .unwrap(),
        );
        let app = TestApp::with_provider(fake, provider).await;
        let fake = &app.issuer;
        let token_from = |iss: String| {
            move |nonce: &str| {
                let mut claims = fake.claims(nonce, "path-1", "path@example.test");
                claims["iss"] = json!(iss);
                signed(fake, &claims)
            }
        };

        // The other spelling of the issuer is another issuer.
        let mut client = Client::new(&app);
        let (sent, logs) =
            logged(client.sign_in("code-other", token_from(app.issuer.url(other)))).await;
        assert_refused(&app, &mut client, sent, &logs, "iss_mismatch", 0).await;

        let mut client = Client::new(&app);
        let sent = client.sign_in("code-path", token_from(raw.clone())).await;
        assert_eq!(
            sent.status,
            StatusCode::SEE_OTHER,
            "{written}: {:?}",
            sent.body
        );
        let identities = app.identities().await;
        assert_eq!(identities.len(), 1, "{written}");
        assert_eq!(identities[0].2, format!("{raw} path-1"), "{written}");
        app.cleanup().await;
    }
}

#[tokio::test]
async fn an_issuer_that_signs_with_es256_alone_is_accepted() {
    let issuer = FakeIssuer::bare(MockServer::start().await, TestKey::p256());
    let mut document = issuer.discovery();
    document["id_token_signing_alg_values_supported"] = json!(["ES256"]);
    issuer.mount_discovery(document).await;
    issuer.mount_jwks(vec![issuer.key.jwk(KID)]).await;
    let app = TestApp::with(issuer, OidcTuning::default()).await;
    let mut client = Client::new(&app);
    let sent = client
        .sign_in("code-es256", |nonce| {
            signed(
                &app.issuer,
                &app.issuer.claims(nonce, "es-1", "es@example.test"),
            )
        })
        .await;
    assert_eq!(sent.status, StatusCode::SEE_OTHER, "{:?}", sent.body);
    assert_eq!(client.me().await.status, StatusCode::OK);
    let identities = app.identities().await;
    assert_eq!(identities.len(), 1);
    assert_eq!(identities[0].2, app.subject("es-1"));
    app.cleanup().await;
}

/// Call an `/admin/v1` route with the operator bearer.
async fn admin(
    app: &TestApp,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {ADMIN_TOKEN}"));
    let body = match body {
        Some(value) => {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(&value).unwrap())
        }
        None => Body::empty(),
    };
    let response = app
        .router
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// `GET /admin/v1/users/by-oidc-subject` for `sub`, encoded as a query
/// value the way the admin tool sends it.
async fn user_by_oidc_subject(app: &TestApp, sub: &str) -> (StatusCode, Value) {
    let mut uri = Url::parse("http://localhost/admin/v1/users/by-oidc-subject").unwrap();
    uri.query_pairs_mut().append_pair("sub", sub);
    let path_and_query = format!("{}?{}", uri.path(), uri.query().unwrap());
    admin(app, Method::GET, &path_and_query, None).await
}

#[tokio::test]
async fn an_oidc_subject_finds_its_user_and_access_revoke_through_it_ends_its_access() {
    let app = TestApp::new().await;
    // A subject with the characters a query value must carry encoded, the
    // `#` that would end the query unencoded, a non-ASCII character, and
    // the `@` an email-shaped subject has.
    let sub = "a b@c/d?e&f=g+h%i#j\u{e9}";
    let email = "member@example.test";
    let mut client = Client::new(&app);
    let sent = client
        .sign_in("code-member", |nonce| {
            signed(&app.issuer, &app.issuer.claims(nonce, sub, email))
        })
        .await;
    assert_eq!(sent.status, StatusCode::SEE_OTHER, "{:?}", sent.body);
    let user_id = client.me().await.body["user"]["id"].clone();

    let (status, found) = user_by_oidc_subject(&app, sub).await;
    assert_eq!(status, StatusCode::OK, "{found:?}");
    assert_eq!(found["id"], user_id);
    assert_eq!(found["email"], email);
    // The stored subject names the issuer, so neither the raw `sub` nor a
    // near miss is linked to anyone.
    for other in [
        &app.subject(sub),
        "a b@c/d?e&f=g+h%i#j",
        "a b@c/d?e&f=g+h%i#je",
        "A b@c/d?e&f=g+h%i#j\u{e9}",
    ] {
        let (status, body) = user_by_oidc_subject(&app, other).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{other}: {body:?}");
        assert_eq!(body, json!({ "error": "not found" }));
    }

    // A token minted for the member, then the access revoke the lookup
    // leads to.
    let (status, minted) = admin(
        &app,
        Method::POST,
        "/admin/v1/tokens",
        Some(json!({ "email": email })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{minted:?}");
    let user_id: Uuid = user_id.as_str().unwrap().parse().unwrap();
    Mock::given(method("POST"))
        .and(path("/admin/v1/sessions/revoke"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "revoked": 1,
            "tenant_sessions_revoked": 1,
            "proxies_confirmed": 1,
            "proxies_expected": 1,
        })))
        .expect(1)
        .mount(&app.control)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/admin/v1/owners/{user_id}/tunnels/kill")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "killed": 0 })))
        .expect(1)
        .mount(&app.control)
        .await;
    let (status, report) = admin(
        &app,
        Method::POST,
        &format!("/admin/v1/users/{user_id}/access/revoke"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{report:?}");
    assert_eq!(report["pats_revoked"], 1);
    assert_eq!(report["oauth_sessions_revoked"], 1);
    app.control.verify().await;

    // The session and the token are gone; the member is not blocked and
    // the lookup still finds them, so a later sign-in works.
    assert_eq!(client.me().await.status, StatusCode::UNAUTHORIZED);
    let live: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM api_tokens WHERE user_id = $1 AND revoked_at IS NULL",
    )
    .bind(user_id)
    .fetch_one(&app.pool)
    .await
    .unwrap();
    assert_eq!(live, 0);
    let (status, found) = user_by_oidc_subject(&app, sub).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(found["blocked_at"], Value::Null);
    let mut again = Client::new(&app);
    let sent = again
        .sign_in("code-member-again", |nonce| {
            signed(&app.issuer, &app.issuer.claims(nonce, sub, email))
        })
        .await;
    assert_eq!(sent.status, StatusCode::SEE_OTHER, "{:?}", sent.body);
    assert_eq!(again.me().await.body["user"]["id"], user_id.to_string());
    app.cleanup().await;
}

#[tokio::test]
async fn a_user_the_admin_created_signs_in_through_oidc_as_itself() {
    let app = TestApp::new().await;
    let email = "early@example.test";
    // The profile route `chan-gateway-admin user create --email` calls.
    let created = app.profile.create_user(email, None, None).await.unwrap();

    let mut client = Client::new(&app);
    let sent = client
        .sign_in("code-early", |nonce| {
            signed(
                &app.issuer,
                &app.issuer.claims(nonce, "early-1", "Early@Example.test"),
            )
        })
        .await;
    assert_eq!(sent.status, StatusCode::SEE_OTHER, "{:?}", sent.body);
    assert_eq!(client.me().await.body["user"]["id"], created.id.to_string());
    assert_eq!(app.user_count().await, 1);
    let (status, found) = user_by_oidc_subject(&app, "early-1").await;
    assert_eq!(status, StatusCode::OK, "{found:?}");
    assert_eq!(found["id"], created.id.to_string());
    app.cleanup().await;
}

#[tokio::test]
async fn the_subject_lookup_refuses_without_an_issuer_or_a_subject() {
    let app = TestApp::without_oidc().await;
    let (status, body) = user_by_oidc_subject(&app, "anyone").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        body,
        json!({ "error": "no OpenID Connect issuer is configured" })
    );
    app.cleanup().await;

    let app = TestApp::new().await;
    for uri in [
        "/admin/v1/users/by-oidc-subject",
        "/admin/v1/users/by-oidc-subject?sub=",
    ] {
        let (status, body) = admin(&app, Method::GET, uri, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body:?}");
        assert_eq!(body, json!({ "error": "sub is required" }));
    }
    // Behind the operator bearer like its neighbours.
    let request = Request::get("/admin/v1/users/by-oidc-subject?sub=x")
        .header(header::AUTHORIZATION, "Bearer wrong")
        .body(Body::empty())
        .unwrap();
    let response = app.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    app.cleanup().await;
}
