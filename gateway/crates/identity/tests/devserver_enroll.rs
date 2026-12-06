//! Integration tests for `POST /devserver/v1/wireguard/enroll`.
//!
//! Each test gets a throwaway Postgres schema and a wiremock stand-in for
//! profile-service, pinning tunnel-scope auth, enrollment-off refusal,
//! key validation, `replace` propagation, response headers and error mapping.

#[path = "../../../tests-shared/identity_config.rs"]
mod identity_config;
#[path = "../../../tests-shared/identity_db.rs"]
mod test_db;

use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use base64::Engine;
use gateway_common::wireguard::Ingress;
use serde_json::{json, Value};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;
use wiremock::matchers::{header as has_header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use identity::api_tokens::{ApiTokenService, NewToken, RequestMeta, TokenOrigin};
use identity::config::Config;
use identity::devserver_control_client::DevserverControlClient;
use identity::http;
use identity::profile_client::ProfileClient;
use identity::providers::github::GitHubProvider;
use identity::token_throttle::TokenThrottle;
use identity::wireguard::WireguardEnrollment;

const PROFILE_TOKEN: &str = "test-profile-token";

fn key(byte: u8) -> String {
    base64::engine::general_purpose::STANDARD.encode([byte; 32])
}

fn enrollment() -> WireguardEnrollment {
    let ingress = |id: &str, byte: u8| Ingress {
        id: id.into(),
        endpoint: format!("{id}.proxy.example.test:51820"),
        public_key: key(byte),
    };
    WireguardEnrollment::new(
        vec![ingress("p1", 9), ingress("p2", 10)],
        "proxy.example.test",
        &["10.7.0.1".parse().unwrap(), "fd00:7::1".parse().unwrap()],
        vec!["10.7.0.1/32".into(), "fd00:7::1/128".into()],
        Some(25),
    )
    .unwrap()
}

struct TestApp {
    router: Router,
    api_tokens: ApiTokenService,
    schema: String,
    admin_url: String,
    pool: PgPool,
    profile: MockServer,
}

impl TestApp {
    async fn with_wireguard(wireguard: Option<WireguardEnrollment>) -> Self {
        let (url, schema, pool, store) =
            test_db::create_schema(test_db::MigrationOrder::GatewayFirst).await;
        let profile = MockServer::start().await;
        let profile_client =
            ProfileClient::new(profile.uri().parse().unwrap(), PROFILE_TOKEN.into())
                .expect("profile client");
        let provider = GitHubProvider::new("client".into(), "secret".into()).expect("gh");
        let api_tokens = ApiTokenService::new(pool.clone());
        let cfg = Arc::new(Config {
            devserver_proxy_origin: "https://proxy.example.test".parse().unwrap(),
            devserver_tunnel_origin: "https://proxy.example.test".parse().unwrap(),
            wireguard,
            workspace_admin: DevserverControlClient::new(
                profile.uri().parse().unwrap(),
                "test-admin".into(),
            )
            .unwrap(),
            providers: vec![Arc::new(provider)],
            ..identity_config::test_config(&url, profile_client)
        });
        let router = http::router(cfg, store, api_tokens.clone(), TokenThrottle::new());
        Self {
            router,
            api_tokens,
            schema,
            admin_url: url,
            pool,
            profile,
        }
    }

    async fn insert_user(&self, email: &str, username: &str) -> Uuid {
        let uid = Uuid::new_v4();
        sqlx::query("INSERT INTO users (id, email, username) VALUES ($1, $2, $3)")
            .bind(uid)
            .bind(email)
            .bind(username)
            .execute(&self.pool)
            .await
            .unwrap();
        uid
    }

    async fn mint_pat(&self, user_id: Uuid, scopes: &[&str]) -> (Uuid, String) {
        let scopes: Vec<String> = scopes.iter().map(|s| (*s).to_string()).collect();
        let created = self
            .api_tokens
            .create(
                NewToken {
                    user_id,
                    label: "box-1",
                    expires_at: None,
                    scopes: &scopes,
                    origin: TokenOrigin::Spa,
                },
                &RequestMeta::default(),
            )
            .await
            .unwrap();
        (created.token.id, created.secret)
    }

    async fn post_enroll(
        &self,
        bearer: Option<&str>,
        body: Value,
    ) -> (StatusCode, axum::http::HeaderMap, Value) {
        let mut req = Request::builder()
            .method(Method::POST)
            .uri("/devserver/v1/wireguard/enroll")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(bearer) = bearer {
            req = req.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
        }
        let response = self
            .router
            .clone()
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, headers, json)
    }

    async fn cleanup(self) {
        self.pool.close().await;
        test_db::pg::drop_schema(&self.admin_url, &self.schema).await;
    }
}

#[tokio::test]
async fn enrolls_tunnel_pat_and_returns_tunnel_url_ingress_addresses_and_parameters() {
    let app = TestApp::with_wireguard(Some(enrollment())).await;
    let uid = app.insert_user("dev@example.com", "alice").await;
    let (token_id, secret) = app.mint_pat(uid, &["tunnel"]).await;

    Mock::given(method("POST"))
        .and(path(format!("/v1/users/{uid}/wireguard/peers")))
        .and(has_header(
            "authorization",
            format!("Bearer {PROFILE_TOKEN}"),
        ))
        .respond_with(move |request: &wiremock::Request| {
            let body: Value = request.body_json().unwrap();
            assert_eq!(body["token_id"], token_id.to_string());
            assert_eq!(body["public_key"], key(7));
            assert_eq!(body["host"], "p1");
            assert!(body.get("replace").is_none());
            ResponseTemplate::new(201).set_body_json(json!({
                "id": Uuid::new_v4(),
                "user_id": uid,
                "token_id": token_id,
                "host": "p1",
                "public_key": key(7),
                "addresses": ["10.7.0.23/32", "fd00:7::23/128"],
                "preshared_key": key(77),
                "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:00Z",
            }))
        })
        .expect(1)
        .mount(&app.profile)
        .await;

    let (status, headers, body) = app
        .post_enroll(Some(&secret), json!({"wireguard_public_key": key(7)}))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(headers[header::REFERRER_POLICY], "no-referrer");
    assert_eq!(body["tunnel_url"], "https://proxy.example.test/v1/tunnel");
    assert_eq!(body["ingress_addresses"], json!(["10.7.0.1", "fd00:7::1"]));
    assert_eq!(
        body["wireguard"]["addresses"],
        json!(["10.7.0.23/32", "fd00:7::23/128"])
    );
    assert_eq!(body["wireguard"]["server_public_key"], key(9));
    assert_eq!(body["wireguard"]["preshared_key"], key(77));
    assert_eq!(body["wireguard"]["ingresses"].as_array().unwrap().len(), 2);

    // Non-tunnel PATs are refused with 401.
    let (_, desktop_secret) = app.mint_pat(uid, &["desktop.account"]).await;
    let (_, mobile_secret) = app.mint_pat(uid, &["mobile.account"]).await;
    for wrong in [desktop_secret, mobile_secret] {
        let (status, _, _) = app
            .post_enroll(Some(&wrong), json!({"wireguard_public_key": key(8)}))
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    // Invalid key answers 400 before calling profile.
    let (status, _, err) = app
        .post_enroll(Some(&secret), json!({"wireguard_public_key": "not-a-key"}))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err["error"], "invalid wireguard_public_key");

    // replace: true is forwarded to profile; profile's 409 surfaces as 409.
    app.profile.verify().await;
    app.profile.reset().await;
    Mock::given(method("POST"))
        .and(path(format!("/v1/users/{uid}/wireguard/peers")))
        .respond_with(move |request: &wiremock::Request| {
            let body: Value = request.body_json().unwrap();
            assert_eq!(body["replace"], true);
            ResponseTemplate::new(409).set_body_json(json!({"error": "wireguard key in use"}))
        })
        .expect(1)
        .mount(&app.profile)
        .await;
    let (status, _, err) = app
        .post_enroll(
            Some(&secret),
            json!({"wireguard_public_key": key(8), "replace": true}),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{err}");
    assert_eq!(err["error"], "wireguard key in use");
    app.profile.verify().await;

    app.cleanup().await;
}

#[tokio::test]
async fn enroll_refuses_when_wireguard_is_not_configured() {
    let app = TestApp::with_wireguard(None).await;
    let uid = app.insert_user("off@example.com", "bob").await;
    let (_, secret) = app.mint_pat(uid, &["tunnel"]).await;
    let (status, _, body) = app
        .post_enroll(Some(&secret), json!({"wireguard_public_key": key(7)}))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "wireguard enrollment not offered");
    app.cleanup().await;
}
