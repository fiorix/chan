//! End-to-end tests against a real Postgres.
//!
//! Set `TEST_DATABASE_URL` to a database the test process can create
//! schemas in. Each test gets its own throwaway schema, so tests are
//! independent and can run in parallel.

#[path = "../../../tests-shared/pg.rs"]
mod test_db;

use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

const TOKEN: &str = "test-token";
const ADMIN_TOKEN: &str = "test-admin-token";

type OptionalTimestamp = Option<chrono::DateTime<chrono::Utc>>;
type RevocationScheduleRow = (
    String,
    OptionalTimestamp,
    OptionalTimestamp,
    OptionalTimestamp,
);
type RevocationGenerationRow = (
    String,
    OptionalTimestamp,
    OptionalTimestamp,
    OptionalTimestamp,
    i64,
);

struct TestApp {
    router: Router,
    schema: String,
    admin_url: String,
    pool: PgPool,
}

impl TestApp {
    async fn new() -> Self {
        let mut app = Self::new_database().await;
        app.router = profile::http::app(app.state());
        app
    }

    fn state(&self) -> profile::http::AppState {
        profile::http::AppState {
            pool: self.pool.clone(),
            auth_token: TOKEN.to_string(),
            admin_token: Some(ADMIN_TOKEN.to_string()),
            wireguard: profile::wireguard::Config::default(),
        }
    }

    async fn new_database() -> Self {
        let (url, schema, pool) = test_db::create_schema().await;
        test_db::migrate(&pool).await;

        Self {
            router: Router::new(),
            schema,
            admin_url: url,
            pool,
        }
    }

    async fn cleanup(self) {
        // Close the per-test pool first so the admin connection
        // doesn't have to wait behind it.
        self.pool.close().await;
        test_db::drop_schema(&self.admin_url, &self.schema).await;
    }

    async fn req(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        self.req_as(TOKEN, method, path, body).await
    }

    async fn admin(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        self.req_as(ADMIN_TOKEN, method, path, body).await
    }

    async fn req_as(
        &self,
        token: &str,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        let body = match body {
            Some(v) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Body::from(serde_json::to_vec(&v).unwrap())
            }
            None => Body::empty(),
        };
        let req = builder.body(body).unwrap();
        let res = self.router.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
        let json = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        (status, json)
    }
}

const TEST_PSK_KEY: &str = "0101010101010101010101010101010101010101010101010101010101010101";

async fn wireguard_app(v4: &str, v6: Option<&str>, reserved: Option<&str>) -> TestApp {
    let mut app = TestApp::new().await;
    let mut state = app.state();
    state.wireguard =
        profile::wireguard::Config::parse(Some(v4), v6, reserved, None, Some(TEST_PSK_KEY))
            .unwrap();
    app.router = profile::http::app(state);
    app
}

fn wireguard_key(index: u8) -> String {
    format!("{}{}=", char::from(b'A' + index), "A".repeat(42))
}

async fn enroll_peer(app: &TestApp, owner: &str, index: u8) -> (StatusCode, Value) {
    enroll_peer_body(app, owner, index, json!({})).await
}

/// Enroll as identity does, naming an ingress host in the body.
async fn enroll_peer_naming(
    app: &TestApp,
    owner: &str,
    index: u8,
    host: &str,
) -> (StatusCode, Value) {
    enroll_peer_body(app, owner, index, json!({"host": host})).await
}

async fn enroll_peer_body(
    app: &TestApp,
    owner: &str,
    index: u8,
    mut body: Value,
) -> (StatusCode, Value) {
    let token = insert_api_token(&app.pool, owner.parse().unwrap(), &format!("peer-{index}")).await;
    body["token_id"] = json!(token);
    body["public_key"] = json!(wireguard_key(index));
    app.req(
        Method::POST,
        &format!("/v1/users/{owner}/wireguard/peers"),
        Some(body),
    )
    .await
}

async fn peer_list(app: &TestApp, host: &str, etag: Option<&str>) -> (StatusCode, String, Vec<u8>) {
    let mut request = Request::builder()
        .uri(format!("/v1/wireguard/peers?host={host}"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
    if let Some(etag) = etag {
        request = request.header(header::IF_NONE_MATCH, etag);
    }
    let response = app
        .router
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let etag = response
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let body = to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap()
        .to_vec();
    (status, etag, body)
}

#[tokio::test]
async fn wireguard_enroll_allocates_moves_and_refuses() {
    let app = wireguard_app("10.7.0.0/24", Some("fd00:7::/64"), None).await;
    let owner = mk_user(&app, "wireguard@example.com").await;
    let owner_id: Uuid = owner.parse().unwrap();
    let token = insert_api_token(&app.pool, owner_id, "wireguard").await;
    let key = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
    let (status, row) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/wireguard/peers"),
            Some(json!({"token_id": token, "public_key": key, "host": "p1"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{row}");
    assert_eq!(row["addresses"], json!(["10.7.0.2/32", "fd00:7::2/128"]));
    // The host an enrollment names is echoed and selects nothing: the key has
    // one peer, so naming another host, or none, moves that peer's token.
    assert_eq!(row["host"], "p1");
    let replacement = insert_api_token(&app.pool, owner_id, "wireguard-replacement").await;
    let (status, moved) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/wireguard/peers"),
            Some(json!({"token_id": replacement, "public_key": key, "host": "p2"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    assert_eq!(moved["id"], row["id"]);
    assert_eq!(moved["addresses"], row["addresses"]);
    assert_eq!(moved["token_id"], replacement.to_string());
    assert_eq!(moved["host"], "p2");
    let unnamed = insert_api_token(&app.pool, owner_id, "wireguard-unnamed").await;
    let (status, moved) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/wireguard/peers"),
            Some(json!({"token_id": unnamed, "public_key": key})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    assert_eq!(moved["id"], row["id"]);
    assert_eq!(moved["addresses"], row["addresses"]);
    assert_eq!(moved["token_id"], unnamed.to_string());
    assert!(moved.get("host").is_none(), "{moved}");
    let stranger = mk_user(&app, "wireguard-stranger@example.com").await;
    let stranger_token = insert_api_token(&app.pool, stranger.parse().unwrap(), "stranger").await;
    for body in [
        json!({"token_id": stranger_token, "public_key": key, "host": "p3"}),
        json!({"token_id": stranger_token, "public_key": key}),
    ] {
        let (status, error) = app
            .req(
                Method::POST,
                &format!("/v1/users/{stranger}/wireguard/peers"),
                Some(body),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error["error"], "wireguard key in use");
    }
    // One peer per PAT: a second key on the token that holds the peer is
    // refused, and the counts below show nothing of the attempt is kept.
    let (status, error) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/wireguard/peers"),
            Some(json!({"token_id": unnamed, "public_key": wireguard_key(1)})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{error}");
    assert_eq!(error["error"], "conflict");
    let peers: i64 = sqlx::query_scalar("SELECT count(*) FROM wireguard_peers")
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(peers, 1);
    let rows: Vec<(Uuid, String)> = sqlx::query_as("SELECT token_id, action FROM api_token_audit WHERE action = 'wireguard_enrolled' ORDER BY id")
        .fetch_all(&app.pool).await.unwrap();
    assert_eq!(
        rows,
        vec![
            (token, "wireguard_enrolled".into()),
            (replacement, "wireguard_enrolled".into()),
            (unnamed, "wireguard_enrolled".into())
        ]
    );
    app.cleanup().await;
}

#[tokio::test]
async fn wireguard_enroll_replace_rekeys_same_token_and_keeps_addresses() {
    let app = wireguard_app("10.7.0.0/24", Some("fd00:7::/64"), None).await;
    let owner = mk_user(&app, "rekey@example.com").await;
    let owner_id: Uuid = owner.parse().unwrap();
    let token_a = insert_api_token(&app.pool, owner_id, "devserver-a").await;
    let key_a = wireguard_key(1);
    let key_b = wireguard_key(2);

    let (status, initial) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/wireguard/peers"),
            Some(json!({"token_id": token_a, "public_key": key_a, "host": "p1"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{initial}");

    // Same token + same key is idempotent even without replace.
    let (status, same) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/wireguard/peers"),
            Some(json!({"token_id": token_a, "public_key": key_a, "host": "p1"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{same}");
    assert_eq!(same["id"], initial["id"]);
    assert_eq!(same["addresses"], initial["addresses"]);

    // With replace=true, a new key for the same token updates in place and keeps its addresses.
    let (status, rotated) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/wireguard/peers"),
            Some(json!({"token_id": token_a, "public_key": key_b, "host": "p1", "replace": true})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{rotated}");
    assert_eq!(rotated["id"], initial["id"]);
    assert_eq!(rotated["addresses"], initial["addresses"]);
    assert_eq!(rotated["public_key"], key_b);
    assert_eq!(rotated["token_id"], token_a.to_string());

    // Another user's key is still rejected even when replace=true.
    let stranger = mk_user(&app, "rekey-stranger@example.com").await;
    let stranger_token = insert_api_token(&app.pool, stranger.parse().unwrap(), "stranger").await;
    let (status, error) = app
        .req(
            Method::POST,
            &format!("/v1/users/{stranger}/wireguard/peers"),
            Some(json!({"token_id": stranger_token, "public_key": key_b, "replace": true})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{error}");
    assert_eq!(error["error"], "wireguard key in use");

    // Moving a same-user key from token_b onto token_a while replace=true
    // displaces token_a's prior peer cleanly without a unique violation.
    let token_b = insert_api_token(&app.pool, owner_id, "devserver-b").await;
    let key_c = wireguard_key(3);
    let (status, second) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/wireguard/peers"),
            Some(json!({"token_id": token_b, "public_key": key_c})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    let (status, moved) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/wireguard/peers"),
            Some(json!({"token_id": token_a, "public_key": key_c, "replace": true})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    assert_eq!(moved["id"], second["id"]);
    assert_eq!(moved["addresses"], second["addresses"]);
    assert_eq!(moved["token_id"], token_a.to_string());

    let peers: i64 = sqlx::query_scalar("SELECT count(*) FROM wireguard_peers")
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(peers, 1);
    app.cleanup().await;
}

#[tokio::test]
async fn wireguard_pool_exhaustion_is_409() {
    let app = wireguard_app("10.7.0.0/30", None, None).await;
    let owner = mk_user(&app, "pool@example.com").await;
    let (status, first) = enroll_peer_naming(&app, &owner, 0, "p1").await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    assert_eq!(first["addresses"], json!(["10.7.0.2/32"]));
    let (status, error) = enroll_peer_naming(&app, &owner, 1, "p1").await;
    assert_eq!(status, StatusCode::CONFLICT, "{error}");
    assert_eq!(error["error"], "wireguard pool exhausted");
    // The pool is the gateway's: naming another host finds no second address.
    let (status, error) = enroll_peer_naming(&app, &owner, 2, "p2").await;
    assert_eq!(status, StatusCode::CONFLICT, "{error}");
    assert_eq!(error["error"], "wireguard pool exhausted");
    app.cleanup().await;
}

/// Pins "profile never hands one address to two peers": enrollments racing
/// across the gateway, whatever host each names, each get their own addresses.
#[tokio::test]
async fn wireguard_never_hands_one_address_to_two_peers() {
    // 13 IPv4 addresses (.2 to .14) and 14 IPv6 (::2 to ::f).
    let app = wireguard_app("10.7.0.0/28", Some("fd00:7::/124"), None).await;
    let mut owners = Vec::new();
    for i in 0..14 {
        owners.push(mk_user(&app, &format!("unique-{i}@example.com")).await);
    }
    let mut racing = Vec::new();
    for (i, owner) in owners.iter().take(12).enumerate() {
        let token = insert_api_token(&app.pool, owner.parse().unwrap(), "racing").await;
        let mut body = json!({"token_id": token, "public_key": wireguard_key(i as u8)});
        if let Some(host) = [Some("p1"), Some("p2"), None][i % 3] {
            body["host"] = json!(host);
        }
        let request = Request::builder()
            .method(Method::POST)
            .uri(format!("/v1/users/{owner}/wireguard/peers"))
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let router = app.router.clone();
        racing.push(tokio::spawn(async move {
            let response = router.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
            (
                status,
                serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
            )
        }));
    }
    let mut v4 = std::collections::BTreeSet::new();
    let mut v6 = std::collections::BTreeSet::new();
    for enrollment in racing {
        let (status, row) = enrollment.await.unwrap();
        assert_eq!(status, StatusCode::CREATED, "{row}");
        let addresses = row["addresses"].as_array().unwrap();
        assert_eq!(addresses.len(), 2, "{row}");
        assert!(v4.insert(addresses[0].to_string()), "{row} repeats {v4:?}");
        assert!(v6.insert(addresses[1].to_string()), "{row} repeats {v6:?}");
    }
    let (rows, distinct_v4, distinct_v6): (i64, i64, i64) = sqlx::query_as(
        "SELECT count(*), count(DISTINCT address_v4), count(DISTINCT address_v6) \
         FROM wireguard_peers",
    )
    .fetch_one(&app.pool)
    .await
    .unwrap();
    assert_eq!((rows, distinct_v4, distinct_v6), (12, 12, 12));
    let (status, last) = enroll_peer_naming(&app, &owners[12], 12, "p2").await;
    assert_eq!(status, StatusCode::CREATED, "{last}");
    assert_eq!(last["addresses"], json!(["10.7.0.14/32", "fd00:7::e/128"]));
    let (status, error) = enroll_peer_naming(&app, &owners[13], 13, "p3").await;
    assert_eq!(status, StatusCode::CONFLICT, "{error}");
    assert_eq!(error["error"], "wireguard pool exhausted");
    app.cleanup().await;
}

/// Pins the reserved list: each pool hands out its lowest address that is
/// neither held nor reserved, whatever host an enrollment names, and is
/// exhausted while reserved addresses are all that is left.
#[tokio::test]
async fn wireguard_pool_skips_reserved_addresses() {
    let app = wireguard_app(
        "10.7.0.0/29",
        Some("fd00:7::/125"),
        Some("10.7.0.2,10.7.0.4,fd00:7::2,fd00:7::4"),
    )
    .await;
    let owner = mk_user(&app, "reserved-a@example.com").await;
    let other = mk_user(&app, "reserved-b@example.com").await;
    let (status, first) = enroll_peer_naming(&app, &owner, 0, "p1").await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    assert_eq!(first["addresses"], json!(["10.7.0.3/32", "fd00:7::3/128"]));
    let (status, second) = enroll_peer_naming(&app, &other, 1, "p2").await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    assert_eq!(second["addresses"], json!(["10.7.0.5/32", "fd00:7::5/128"]));
    let (status, last) = enroll_peer(&app, &owner, 2).await;
    assert_eq!(status, StatusCode::CREATED, "{last}");
    assert_eq!(last["addresses"], json!(["10.7.0.6/32", "fd00:7::6/128"]));
    let (status, error) = enroll_peer(&app, &owner, 3).await;
    assert_eq!(status, StatusCode::CONFLICT, "{error}");
    assert_eq!(error["error"], "wireguard pool exhausted");
    app.cleanup().await;
}

#[tokio::test]
async fn wireguard_enrollment_validates_owner_key_host_and_pool() {
    let app = wireguard_app("10.7.0.0/24", None, None).await;
    let owner = mk_user(&app, "validation@example.com").await;
    let token = insert_api_token(&app.pool, owner.parse().unwrap(), "validation").await;
    let path = format!("/v1/users/{owner}/wireguard/peers");
    for (key, host) in [
        ("bad".to_string(), "p1"),
        (wireguard_key(0), "P1"),
        (wireguard_key(0), "bad.host"),
    ] {
        assert_eq!(
            app.req(
                Method::POST,
                &path,
                Some(json!({"token_id":token, "public_key":key, "host":host}))
            )
            .await
            .0,
            StatusCode::BAD_REQUEST
        );
    }
    let body = json!({"token_id":token, "public_key":wireguard_key(0), "host":"p1"});
    assert_eq!(
        app.req_as("wrong", Method::POST, &path, Some(body.clone()))
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        app.req_as("wrong", Method::GET, "/v1/wireguard/peers?host=p1", None)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let stranger = mk_user(&app, "validation-stranger@example.com").await;
    for user in [stranger, Uuid::new_v4().to_string()] {
        assert_eq!(
            app.req(
                Method::POST,
                &format!("/v1/users/{user}/wireguard/peers"),
                Some(body.clone())
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
    }
    let unknown = json!({"token_id":Uuid::new_v4(), "public_key":wireguard_key(0), "host":"p1"});
    assert_eq!(
        app.req(Method::POST, &path, Some(unknown)).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        app.req(Method::GET, "/v1/wireguard/peers?host=Bad", None)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    // `?host=` is required: a list that names no host is refused.
    assert_eq!(
        app.req(Method::GET, "/v1/wireguard/peers", None).await.0,
        StatusCode::BAD_REQUEST
    );
    let unconfigured = profile::http::app(app.state());
    let response = unconfigured
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(&path)
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap()).unwrap();
    assert_eq!(body["error"], "wireguard pool not configured");
    // A null host is an absent one: the key enrolls and the answer names none.
    let (status, row) = app
        .req(
            Method::POST,
            &path,
            Some(json!({"token_id":token, "public_key":wireguard_key(0), "host":null})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{row}");
    assert!(row.get("host").is_none(), "{row}");
    app.cleanup().await;
}

/// Pins the list half of "one peer per key, gateway-wide" and profile's side of
/// revoke: every host id reads every active peer under its own echoed id, and a
/// revoked or expired token or a blocked owner leaves every host's list at once.
#[tokio::test]
async fn wireguard_peers_list_drops_revoked_expired_and_blocked() {
    let app = wireguard_app("10.7.0.0/24", Some("fd00:7::/64"), None).await;
    let mut enrolled = Vec::new();
    for i in 0..4 {
        let owner = mk_user(&app, &format!("active-{i}@example.com")).await;
        let (status, row) = match i % 3 {
            0 => enroll_peer_naming(&app, &owner, 3 - i, "p1").await,
            1 => enroll_peer_naming(&app, &owner, 3 - i, "p2").await,
            _ => enroll_peer(&app, &owner, 3 - i).await,
        };
        assert_eq!(status, StatusCode::CREATED, "{row}");
        enrolled.push(row);
    }
    let expected: Vec<Value> = enrolled
        .iter()
        .rev()
        .map(|row| {
            json!({
                "public_key": row["public_key"],
                "allowed_ips": row["addresses"],
                "preshared_key": row["preshared_key"],
            })
        })
        .collect();
    let mut previous_etags = Vec::new();
    for host in ["p1", "p2"] {
        let (status, original_etag, body) = peer_list(&app, host, None).await;
        assert_eq!(status, StatusCode::OK);
        let list: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(list["host"], host);
        assert_eq!(list["peers"], json!(expected));
        let (status, etag, empty) = peer_list(&app, host, Some(&original_etag)).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED);
        assert_eq!(etag, original_etag);
        assert!(empty.is_empty());
        previous_etags.push((host, original_etag));
    }
    for (i, row) in enrolled.iter().take(3).enumerate() {
        let token: Uuid = row["token_id"].as_str().unwrap().parse().unwrap();
        let user: Uuid = row["user_id"].as_str().unwrap().parse().unwrap();
        match i {
            0 => {
                sqlx::query("UPDATE api_tokens SET revoked_at = now() WHERE id = $1")
                    .bind(token)
                    .execute(&app.pool)
                    .await
                    .unwrap();
            }
            1 => {
                sqlx::query(
                    "UPDATE api_tokens SET expires_at = now() - interval '1 second' WHERE id = $1",
                )
                .bind(token)
                .execute(&app.pool)
                .await
                .unwrap();
            }
            _ => {
                sqlx::query("UPDATE users SET blocked_at = now() WHERE id = $1")
                    .bind(user)
                    .execute(&app.pool)
                    .await
                    .unwrap();
            }
        }
        for (host, previous_etag) in &mut previous_etags {
            let (status, etag, body) = peer_list(&app, host, Some(previous_etag)).await;
            assert_eq!(status, StatusCode::OK);
            assert_ne!(etag, *previous_etag);
            let list: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(list["host"], *host);
            assert_eq!(list["peers"].as_array().unwrap().len(), 3 - i);
            assert!(!list["peers"]
                .as_array()
                .unwrap()
                .iter()
                .any(|peer| peer["public_key"] == row["public_key"]));
            *previous_etag = etag;
        }
    }
    // Profile knows no ingress ids, so any label reads the same set under its
    // own name; which labels are ingresses is identity's to check.
    let (_, _, body) = peer_list(&app, "unknown", None).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"host":"unknown", "peers":[expected[0]]})
    );
    app.cleanup().await;
}

/// Pins the list's validator to the echoed host: agents with different host
/// ids poll the same peers, an agent refuses a body naming another host, and a
/// 304 stands for the body the request would have got. So another host's
/// validator never earns a 304, and a host's own one does while nothing changes.
#[tokio::test]
async fn wireguard_peer_list_validator_covers_the_echoed_host() {
    let app = wireguard_app("10.7.0.0/24", None, None).await;
    let owner = mk_user(&app, "validator@example.com").await;
    let (status, first) = enroll_peer(&app, &owner, 0).await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    assert_eq!(enroll_peer(&app, &owner, 1).await.0, StatusCode::CREATED);
    let (status, p1_etag, p1_body) = peer_list(&app, "p1", None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, p2_etag, p2_body) = peer_list(&app, "p2", None).await;
    assert_eq!(status, StatusCode::OK);
    let p1: Value = serde_json::from_slice(&p1_body).unwrap();
    let p2: Value = serde_json::from_slice(&p2_body).unwrap();
    assert_eq!((&p1["host"], &p2["host"]), (&json!("p1"), &json!("p2")));
    assert_eq!(p1["peers"].as_array().unwrap().len(), 2);
    assert_eq!(p1["peers"], p2["peers"]);
    let (status, etag, body) = peer_list(&app, "p2", Some(&p1_etag)).await;
    assert_eq!(status, StatusCode::OK, "p1's validator must not match p2");
    assert_eq!(etag, p2_etag);
    assert_eq!(body, p2_body);
    assert_ne!(p1_etag, p2_etag);
    for (host, own) in [("p1", &p1_etag), ("p2", &p2_etag)] {
        let (status, etag, body) = peer_list(&app, host, Some(own)).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED, "{host}");
        assert_eq!(&etag, own);
        assert!(body.is_empty());
    }
    let token: Uuid = first["token_id"].as_str().unwrap().parse().unwrap();
    sqlx::query("UPDATE api_tokens SET revoked_at = now() WHERE id = $1")
        .bind(token)
        .execute(&app.pool)
        .await
        .unwrap();
    for (host, stale) in [("p1", &p1_etag), ("p2", &p2_etag)] {
        let (status, etag, body) = peer_list(&app, host, Some(stale)).await;
        assert_eq!(status, StatusCode::OK, "{host}");
        assert_ne!(&etag, stale);
        let list: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(list["host"], host);
        assert_eq!(list["peers"].as_array().unwrap().len(), 1);
    }
    app.cleanup().await;
}

#[tokio::test]
async fn wireguard_release_frees_an_address_only_after_the_grace() {
    let app = wireguard_app("10.7.0.0/30", None, None).await;
    let owner = mk_user(&app, "release@example.com").await;
    let (status, row) = enroll_peer(&app, &owner, 0).await;
    assert_eq!(status, StatusCode::CREATED, "{row}");
    let token: Uuid = row["token_id"].as_str().unwrap().parse().unwrap();
    sqlx::query("UPDATE wireguard_peers SET updated_at = now() - interval '1 day'")
        .execute(&app.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE api_tokens SET revoked_at = now() WHERE id = $1")
        .bind(token)
        .execute(&app.pool)
        .await
        .unwrap();
    let grace = std::time::Duration::from_secs(300);
    assert_eq!(
        profile::wireguard::release_once(&app.pool, grace)
            .await
            .unwrap(),
        0
    );
    assert_eq!(enroll_peer(&app, &owner, 1).await.0, StatusCode::CONFLICT);
    sqlx::query("UPDATE api_tokens SET revoked_at = now() - interval '6 minutes' WHERE id = $1")
        .bind(token)
        .execute(&app.pool)
        .await
        .unwrap();
    assert_eq!(
        profile::wireguard::release_once(&app.pool, grace)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        profile::wireguard::release_once(&app.pool, grace)
            .await
            .unwrap(),
        0
    );
    let audits: i64 = sqlx::query_scalar("SELECT count(*) FROM api_token_audit WHERE token_id = $1 AND action = 'wireguard_released'").bind(token).fetch_one(&app.pool).await.unwrap();
    assert_eq!(audits, 1);
    let (status, replacement) = enroll_peer(&app, &owner, 2).await;
    assert_eq!(status, StatusCode::CREATED, "{replacement}");
    assert_eq!(replacement["addresses"], row["addresses"]);
    app.cleanup().await;
}

#[tokio::test]
async fn wireguard_release_preserves_an_active_peer_older_than_the_grace() {
    let app = wireguard_app("10.7.0.0/30", None, None).await;
    let owner = mk_user(&app, "active-old-peer@example.com").await;
    let (status, row) = enroll_peer(&app, &owner, 0).await;
    assert_eq!(status, StatusCode::CREATED, "{row}");
    let token: Uuid = row["token_id"].as_str().unwrap().parse().unwrap();
    sqlx::query(
        "UPDATE wireguard_peers SET updated_at = now() - interval '1 day' WHERE token_id = $1",
    )
    .bind(token)
    .execute(&app.pool)
    .await
    .unwrap();
    assert_eq!(
        profile::wireguard::release_once(&app.pool, std::time::Duration::from_secs(300))
            .await
            .unwrap(),
        0
    );
    let address: String =
        sqlx::query_scalar("SELECT address_v4 FROM wireguard_peers WHERE token_id = $1")
            .bind(token)
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert_eq!(format!("{address}/32"), row["addresses"][0]);
    let audits: i64 = sqlx::query_scalar("SELECT count(*) FROM api_token_audit WHERE token_id = $1 AND action = 'wireguard_released'")
        .bind(token)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(audits, 0);
    assert_eq!(enroll_peer(&app, &owner, 1).await.0, StatusCode::CONFLICT);
    app.cleanup().await;
}

#[tokio::test]
async fn wireguard_release_uses_each_denial_and_preserves_recent_enrollment() {
    let app = wireguard_app("10.7.0.0/24", None, None).await;
    let mut rows = Vec::new();
    for i in 0..4 {
        let owner = mk_user(&app, &format!("release-{i}@example.com")).await;
        // One sweep covers the gateway, whatever host each enrollment named.
        let (status, row) = enroll_peer_naming(&app, &owner, i, ["p1", "p2"][i as usize % 2]).await;
        assert_eq!(status, StatusCode::CREATED, "{row}");
        rows.push(row);
    }
    sqlx::query("UPDATE wireguard_peers SET updated_at = now() - interval '1 day'")
        .execute(&app.pool)
        .await
        .unwrap();
    let token = |i: usize| {
        rows[i]["token_id"]
            .as_str()
            .unwrap()
            .parse::<Uuid>()
            .unwrap()
    };
    let user = rows[1]["user_id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    sqlx::query("UPDATE api_tokens SET expires_at = now() - interval '6 minutes' WHERE id = $1")
        .bind(token(0))
        .execute(&app.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE users SET blocked_at = now() - interval '6 minutes' WHERE id = $1")
        .bind(user)
        .execute(&app.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE api_tokens SET expires_at = now() - interval '6 minutes', revoked_at = now() WHERE id = $1").bind(token(2)).execute(&app.pool).await.unwrap();
    sqlx::query("UPDATE api_tokens SET revoked_at = now() - interval '6 minutes' WHERE id = $1")
        .bind(token(3))
        .execute(&app.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE wireguard_peers SET updated_at = now() WHERE token_id = $1")
        .bind(token(3))
        .execute(&app.pool)
        .await
        .unwrap();
    assert_eq!(
        profile::wireguard::release_once(&app.pool, std::time::Duration::from_secs(300))
            .await
            .unwrap(),
        3
    );
    let remaining: Vec<Uuid> = sqlx::query_scalar("SELECT token_id FROM wireguard_peers")
        .fetch_all(&app.pool)
        .await
        .unwrap();
    assert_eq!(remaining, vec![token(3)]);
    app.cleanup().await;
}

#[tokio::test]
async fn wireguard_sweeper_releases_without_registry_retention_or_control() {
    let app = wireguard_app("10.7.0.0/30", None, None).await;
    let owner = mk_user(&app, "sweeper@example.com").await;
    assert_eq!(enroll_peer(&app, &owner, 0).await.0, StatusCode::CREATED);
    sqlx::query("UPDATE api_tokens SET revoked_at = now() - interval '6 minutes'")
        .execute(&app.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE wireguard_peers SET updated_at = now() - interval '1 day'")
        .execute(&app.pool)
        .await
        .unwrap();
    let control = gateway_common::devserver_control_client::DevserverControlClient::new(
        "http://127.0.0.1:1".parse().unwrap(),
        "unused-test-control".into(),
    )
    .unwrap();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(profile::sweeper::run(
        app.pool.clone(),
        control,
        None,
        std::time::Duration::from_secs(300),
        stopped,
    ));
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let released: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM api_token_audit WHERE action = 'wireguard_released'",
            )
            .fetch_one(&app.pool)
            .await
            .unwrap();
            if released == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("peer release runs without the controller");
    stop.send(true).unwrap();
    worker.await.unwrap();
    app.cleanup().await;
}

/// Wait until `waiting` of the backends in `pids` wait on a lock, at least
/// one of them on a lock `holder` holds.
async fn lock_waiters(pool: &PgPool, pids: &[i32], holder: i32, waiting: i64) {
    let reached = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let (all, behind_holder): (i64, i64) = sqlx::query_as(
                "SELECT count(*), count(*) FILTER (WHERE $2 = ANY(pg_blocking_pids(pid))) \
                 FROM pg_stat_activity WHERE pid = ANY($1) AND wait_event_type = 'Lock'",
            )
            .bind(pids)
            .bind(holder)
            .fetch_one(pool)
            .await
            .unwrap();
            if all == waiting && behind_holder >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(
        reached.is_ok(),
        "{waiting} backend(s) never waited on a lock"
    );
}

/// Runs a release against an enrollment that moves the same denied peer to a
/// new token, both in flight at once, in each order. The test holds the
/// peer's row lock until both wait, then lets them go. Either way one peer is
/// left and the new token holds it: a release that comes second spares the
/// moved row, and an enrollment that comes second finds no row and allocates
/// again.
#[tokio::test]
async fn wireguard_release_racing_a_replacement_leaves_the_new_tokens_peer() {
    for release_first in [false, true] {
        let app = wireguard_app("10.7.0.0/30", None, None).await;
        let owner = mk_user(&app, "race@example.com").await;
        let (status, row) = enroll_peer(&app, &owner, 0).await;
        assert_eq!(status, StatusCode::CREATED, "{row}");
        let peer: Uuid = row["id"].as_str().unwrap().parse().unwrap();
        let denied: Uuid = row["token_id"].as_str().unwrap().parse().unwrap();
        // Past its grace, so a release deletes the peer unless it has moved.
        sqlx::query("UPDATE wireguard_peers SET updated_at = now() - interval '1 day'")
            .execute(&app.pool)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE api_tokens SET revoked_at = now() - interval '6 minutes' WHERE id = $1",
        )
        .bind(denied)
        .execute(&app.pool)
        .await
        .unwrap();
        let replacement = insert_api_token(&app.pool, owner.parse().unwrap(), "replacement").await;

        // The pool's own backends, to tell their lock waits from another
        // test's: the pool lock is one per database.
        let mut connections = Vec::new();
        for _ in 0..app.pool.options().get_max_connections() {
            connections.push(app.pool.acquire().await.unwrap());
        }
        let mut pids = Vec::new();
        for connection in &mut connections {
            let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut **connection)
                .await
                .unwrap();
            pids.push(pid);
        }
        drop(connections);

        let mut hold = app.pool.begin().await.unwrap();
        let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *hold)
            .await
            .unwrap();
        sqlx::query("SELECT id FROM wireguard_peers WHERE id = $1 FOR UPDATE")
            .bind(peer)
            .execute(&mut *hold)
            .await
            .unwrap();

        let request = Request::builder()
            .method(Method::POST)
            .uri(format!("/v1/users/{owner}/wireguard/peers"))
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({"token_id": replacement, "public_key": wireguard_key(0)}).to_string(),
            ))
            .unwrap();
        let router = app.router.clone();
        let enroll = async move {
            let response = router.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
            (status, serde_json::from_slice::<Value>(&bytes).unwrap())
        };
        let pool = app.pool.clone();
        let release = async move {
            profile::wireguard::release_once(&pool, std::time::Duration::from_secs(300))
                .await
                .unwrap()
        };
        // The first to start waits for the held row; the second waits behind it.
        let (enrollment, released) = if release_first {
            let released = tokio::spawn(release);
            lock_waiters(&app.pool, &pids, holder, 1).await;
            (tokio::spawn(enroll), released)
        } else {
            let enrollment = tokio::spawn(enroll);
            lock_waiters(&app.pool, &pids, holder, 1).await;
            (enrollment, tokio::spawn(release))
        };
        lock_waiters(&app.pool, &pids, holder, 2).await;
        hold.commit().await.unwrap();
        let (status, answer) = enrollment.await.unwrap();
        let released = released.await.unwrap();

        let audits: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM api_token_audit \
             WHERE token_id = $1 AND action = 'wireguard_released'",
        )
        .bind(denied)
        .fetch_one(&app.pool)
        .await
        .unwrap();
        if release_first {
            assert_eq!(released, 1);
            assert_eq!(audits, 1);
            assert_eq!(status, StatusCode::CREATED, "{answer}");
            assert_ne!(answer["id"], row["id"]);
        } else {
            assert_eq!(status, StatusCode::OK, "{answer}");
            assert_eq!(answer["id"], row["id"]);
            assert_eq!(released, 0, "the release deleted a moved peer");
            assert_eq!(audits, 0);
        }
        assert_eq!(answer["addresses"], row["addresses"]);
        let left: Vec<(Uuid, Uuid)> = sqlx::query_as("SELECT id, token_id FROM wireguard_peers")
            .fetch_all(&app.pool)
            .await
            .unwrap();
        let id: Uuid = answer["id"].as_str().unwrap().parse().unwrap();
        assert_eq!(left, [(id, replacement)]);
        app.cleanup().await;
    }
}

#[tokio::test]
async fn wireguard_profile_client_preserves_conditional_responses() {
    use gateway_common::profile_client::{ProfileClient, ProfileError};
    use gateway_common::wireguard::PeerListResponse;

    let app = wireguard_app("10.7.0.0/24", None, None).await;
    let owner: Uuid = mk_user(&app, "client@example.com").await.parse().unwrap();
    let token = insert_api_token(&app.pool, owner, "client").await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let router = app.router.clone();
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let client = ProfileClient::new(url, TOKEN.into())
        .unwrap()
        .with_admin_token("wrong-admin-token".into())
        .unwrap();
    let enrolled = client
        .enroll_wireguard_peer(owner, token, &wireguard_key(0), "p1")
        .await
        .unwrap();
    assert_eq!(enrolled.addresses, ["10.7.0.2/32"]);
    // The client names the host in the body, which a profile one release
    // behind requires, and profile echoes it.
    assert_eq!(enrolled.host.as_deref(), Some("p1"));
    let PeerListResponse::Modified { body, etag } =
        client.list_wireguard_peers("p1", None).await.unwrap()
    else {
        panic!("first fetch must have a body");
    };
    let (_, direct_etag, direct_body) = peer_list(&app, "p1", None).await;
    assert_eq!(body, direct_body);
    assert_eq!(etag, direct_etag);
    let PeerListResponse::Modified { body: other, .. } =
        client.list_wireguard_peers("p2", None).await.unwrap()
    else {
        panic!("another host's fetch must have a body");
    };
    assert_eq!(
        serde_json::from_slice::<Value>(&other).unwrap(),
        json!({"host": "p2", "peers": [
            {
                "public_key": wireguard_key(0),
                "allowed_ips": ["10.7.0.2/32"],
                "preshared_key": enrolled.preshared_key,
            }
        ]})
    );
    let PeerListResponse::NotModified { etag: unchanged } = client
        .list_wireguard_peers("p1", Some(&etag))
        .await
        .unwrap()
    else {
        panic!("conditional fetch must return 304");
    };
    assert_eq!(unchanged, etag);
    assert!(matches!(
        client
            .enroll_wireguard_peer(owner, Uuid::new_v4(), &wireguard_key(0), "p1")
            .await,
        Err(ProfileError::NotFound)
    ));
    assert!(matches!(
        client
            .enroll_wireguard_peer(owner, token, "bad", "p1")
            .await,
        Err(ProfileError::BadRequest(_))
    ));
    let stranger: Uuid = mk_user(&app, "client-stranger@example.com")
        .await
        .parse()
        .unwrap();
    let token = insert_api_token(&app.pool, stranger, "stranger").await;
    assert!(matches!(
        client
            .enroll_wireguard_peer(stranger, token, &wireguard_key(0), "p1")
            .await,
        Err(ProfileError::Conflict(_))
    ));
    server.abort();
    let _ = server.await;
    assert!(client.list_wireguard_peers("p1", None).await.is_err());
    app.cleanup().await;
}

#[tokio::test]
async fn wireguard_preshared_keys_seal_in_db_rotate_on_reenroll_handle_legacy_null_and_fail_closed_on_tamper(
) {
    use base64::Engine;

    let app = wireguard_app("10.7.0.0/24", None, None).await;
    let owner = mk_user(&app, "psk-db@example.com").await;
    let (status, first) = enroll_peer(&app, &owner, 0).await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    let psk_1 = first["preshared_key"]
        .as_str()
        .expect("enrollment must mint a preshared_key");
    let raw_1 = gateway_common::wireguard::canonical_preshared_key(psk_1)
        .expect("minted preshared_key must be canonical non-zero 32-byte base64");
    assert_ne!(raw_1, [0u8; 32]);

    let peer_id: Uuid = first["id"].as_str().unwrap().parse().unwrap();
    let stored_ct: Vec<u8> =
        sqlx::query_scalar("SELECT preshared_key_ciphertext FROM wireguard_peers WHERE id = $1")
            .bind(peer_id)
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert_eq!(
        stored_ct.len(),
        61,
        "v1 ChaCha20-Poly1305 envelope is 61 bytes"
    );
    assert_eq!(stored_ct[0], 1, "envelope version byte must be 0x01");
    assert!(
        !stored_ct.windows(32).any(|w| w == raw_1),
        "raw preshared key bytes must never appear in database ciphertext"
    );
    assert!(
        !String::from_utf8_lossy(&stored_ct).contains(psk_1),
        "base64 preshared key must never appear in database ciphertext"
    );

    // Same-key re-enrollment rotates the preshared key and updates the active list.
    let token_id: Uuid = first["token_id"].as_str().unwrap().parse().unwrap();
    let (status, rotated) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/wireguard/peers"),
            Some(json!({"token_id": token_id, "public_key": wireguard_key(0)})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{rotated}");
    let psk_2 = rotated["preshared_key"].as_str().unwrap();
    assert_ne!(psk_2, psk_1, "re-enrollment must rotate preshared_key");
    let (status, _, list_body) = peer_list(&app, "p1", None).await;
    assert_eq!(status, StatusCode::OK);
    let listed: Value = serde_json::from_slice(&list_body).unwrap();
    assert_eq!(listed["peers"][0]["preshared_key"], psk_2);

    // Pre-migration 19 rows with NULL ciphertext list cleanly with preshared_key omitted.
    sqlx::query("UPDATE wireguard_peers SET preshared_key_ciphertext = NULL WHERE id = $1")
        .bind(peer_id)
        .execute(&app.pool)
        .await
        .unwrap();
    let (status, _, legacy_body) = peer_list(&app, "p1", None).await;
    assert_eq!(status, StatusCode::OK);
    let legacy_listed: Value = serde_json::from_slice(&legacy_body).unwrap();
    assert!(legacy_listed["peers"][0].get("preshared_key").is_none());

    // Tampered ciphertext fails closed with 500 instead of silently dropping the PSK.
    let mut tampered = stored_ct.clone();
    tampered[20] ^= 0xff;
    sqlx::query("UPDATE wireguard_peers SET preshared_key_ciphertext = $2 WHERE id = $1")
        .bind(peer_id)
        .bind(&tampered)
        .execute(&app.pool)
        .await
        .unwrap();
    let bad_resp = app
        .req(Method::GET, "/v1/wireguard/peers?host=p1", None)
        .await;
    assert_eq!(bad_resp.0, StatusCode::INTERNAL_SERVER_ERROR);
    let _ = base64::engine::general_purpose::STANDARD.encode(raw_1);
    app.cleanup().await;
}

/// The embedded migrations up to and including one version, so a fixture can
/// hold the schema an earlier release left behind.
#[derive(Debug)]
struct MigrationsThrough(i64);

impl sqlx::migrate::MigrationSource<'static> for MigrationsThrough {
    fn resolve(
        self,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<Vec<sqlx::migrate::Migration>, sqlx::error::BoxDynError>,
                > + Send,
        >,
    > {
        Box::pin(async move {
            Ok(sqlx::migrate!("../../migrations")
                .iter()
                .filter(|migration| migration.version <= self.0)
                .cloned()
                .collect())
        })
    }
}

/// Apply the embedded migrations through `version` and no further.
async fn migrate_through(pool: &PgPool, version: i64) {
    sqlx::migrate::Migrator::new(MigrationsThrough(version))
        .await
        .unwrap()
        .run(pool)
        .await
        .unwrap_or_else(|error| panic!("migrate through {version}: {error}"));
    let applied: i64 = sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(applied, version);
}

/// One `wireguard_peers` row as migration 17 stores it, and whether migration
/// 18 keeps it.
struct FixturePeer {
    name: &'static str,
    host: &'static str,
    key: u8,
    v4: &'static str,
    v6: Option<&'static str>,
    /// `updated_at`, in seconds after the fixture's epoch.
    second: i32,
    stays: bool,
}

fn fixture_peer(
    name: &'static str,
    host: &'static str,
    key: u8,
    v4: &'static str,
    v6: Option<&'static str>,
    second: i32,
    stays: bool,
) -> FixturePeer {
    FixturePeer {
        name,
        host,
        key,
        v4,
        v6,
        second,
        stays,
    }
}

/// Pins migration 18's dedupe against rows written at migration 17, where a
/// key or an address could be held once per host: of each duplicate the row
/// enrolled last stays, by `updated_at` and then `id`, whichever row was
/// created first; each row that goes leaves one `wireguard_released` audit
/// row; unrelated rows are untouched, and the gateway-wide unique constraints
/// hold afterwards.
#[tokio::test]
async fn wireguard_migration_18_keeps_the_later_row_of_each_duplicate() {
    let (url, schema, pool) = test_db::create_schema().await;
    migrate_through(&pool, 17).await;
    let user: Uuid = sqlx::query_scalar(
        "INSERT INTO users (email, username) VALUES ('dedupe@example.com', 'dedupe') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    // The address each IPv6 pair shares.
    let v6 = ["fd00:7::a", "fd00:7::b", "fd00:7::c"].map(Some);
    // Rows get their id and created_at in the order listed. The key and each
    // address have three pairs: one listed in updated_at order; one listed
    // later row first, as when the row created first enrolled again after the
    // other host's row, so id and created_at order oppose updated_at; and one
    // with equal updated_at, where the greater id stays so the pair still
    // shrinks.
    let fixture = [
        // One key on two hosts.
        fixture_peer("key-earlier", "p1", 0, "10.7.0.2", None, 1, false),
        fixture_peer("key-later", "p2", 0, "10.7.0.3", None, 2, true),
        fixture_peer("key-renewed", "p1", 1, "10.7.0.4", None, 2, true),
        fixture_peer("key-stale", "p2", 1, "10.7.0.5", None, 1, false),
        fixture_peer("key-tie-lesser-id", "p1", 2, "10.7.0.6", None, 5, false),
        fixture_peer("key-tie-greater-id", "p2", 2, "10.7.0.7", None, 5, true),
        // One IPv4 address on two hosts.
        fixture_peer("v4-earlier", "p1", 3, "10.7.0.10", None, 1, false),
        fixture_peer("v4-later", "p2", 4, "10.7.0.10", None, 2, true),
        fixture_peer("v4-renewed", "p1", 5, "10.7.0.11", None, 2, true),
        fixture_peer("v4-stale", "p2", 6, "10.7.0.11", None, 1, false),
        fixture_peer("v4-tie-lesser-id", "p1", 7, "10.7.0.12", None, 5, false),
        fixture_peer("v4-tie-greater-id", "p2", 8, "10.7.0.12", None, 5, true),
        // One IPv6 address on two hosts.
        fixture_peer("v6-earlier", "p1", 9, "10.7.0.20", v6[0], 1, false),
        fixture_peer("v6-later", "p2", 10, "10.7.0.21", v6[0], 2, true),
        fixture_peer("v6-renewed", "p1", 11, "10.7.0.22", v6[1], 2, true),
        fixture_peer("v6-stale", "p2", 12, "10.7.0.23", v6[1], 1, false),
        fixture_peer("v6-tie-lesser-id", "p1", 13, "10.7.0.24", v6[2], 5, false),
        fixture_peer("v6-tie-greater-id", "p2", 14, "10.7.0.25", v6[2], 5, true),
        // A row in both sets: the later holder of its key and the earlier
        // holder of its address. It goes, and so does the row it replaced.
        fixture_peer("chain-first", "p1", 15, "10.7.0.40", None, 1, false),
        fixture_peer("chain-middle", "p2", 15, "10.7.0.41", None, 2, false),
        fixture_peer("chain-last", "p1", 16, "10.7.0.41", None, 3, true),
        // A row that loses its key to one later row and its address to another.
        fixture_peer("both-earlier", "p1", 17, "10.7.0.50", None, 1, false),
        fixture_peer("both-key-later", "p2", 17, "10.7.0.51", None, 2, true),
        fixture_peer("both-v4-later", "p2", 18, "10.7.0.50", None, 3, true),
        // No IPv6 address is not a shared address.
        fixture_peer("alone-on-p1", "p1", 19, "10.7.0.70", None, 1, true),
        fixture_peer("alone-on-p2", "p2", 20, "10.7.0.71", None, 1, true),
    ];
    for (index, peer) in fixture.iter().enumerate() {
        let token = insert_api_token(&pool, user, peer.name).await;
        sqlx::query(
            "INSERT INTO wireguard_peers \
             (id, user_id, token_id, host, public_key, address_v4, address_v6, \
              created_at, updated_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, \
                     timestamptz '2025-12-31 00:00:00+00' + make_interval(secs => $8), \
                     timestamptz '2026-01-01 00:00:00+00' + make_interval(secs => $9))",
        )
        .bind(Uuid::from_u128(index as u128 + 1))
        .bind(user)
        .bind(token)
        .bind(peer.host)
        .bind(wireguard_key(peer.key))
        .bind(peer.v4)
        .bind(peer.v6)
        .bind(index as f64)
        .bind(f64::from(peer.second))
        .execute(&pool)
        .await
        .unwrap_or_else(|error| panic!("{} is a valid row at migration 17: {error}", peer.name));
    }
    type Row = (
        Uuid,
        Uuid,
        Uuid,
        String,
        String,
        Option<String>,
        chrono::DateTime<chrono::Utc>,
        chrono::DateTime<chrono::Utc>,
    );
    const ROWS: &str = "SELECT id, user_id, token_id, public_key, address_v4, address_v6, \
                        created_at, updated_at FROM wireguard_peers ORDER BY id";
    let before: Vec<Row> = sqlx::query_as(ROWS).fetch_all(&pool).await.unwrap();
    assert_eq!(before.len(), fixture.len());

    migrate_through(&pool, 18).await;

    let expected: Vec<Row> = before
        .into_iter()
        .zip(&fixture)
        .filter(|(_, peer)| peer.stays)
        .map(|(row, _)| row)
        .collect();
    let after: Vec<Row> = sqlx::query_as(ROWS).fetch_all(&pool).await.unwrap();
    let names = |rows: &[Row]| -> Vec<&str> {
        rows.iter()
            .map(|row| fixture[row.0.as_u128() as usize - 1].name)
            .collect()
    };
    assert_eq!(names(&after), names(&expected));
    assert_eq!(after, expected, "a row that stays is not rewritten");

    // Each deleted enrollment has the audit row a sweep writes on release,
    // stamped with the time migration 18 was installed. A row two joins find
    // (both-earlier) has one, and a row that stays has none.
    let mut released: Vec<(String, String, bool)> = fixture
        .iter()
        .filter(|peer| !peer.stays)
        .map(|peer| {
            (
                peer.name.to_string(),
                "wireguard_released".to_string(),
                true,
            )
        })
        .collect();
    released.sort();
    let audited: Vec<(String, String, bool)> = sqlx::query_as(
        "SELECT t.label, a.action, a.ts = m.installed_on \
         FROM api_token_audit a JOIN api_tokens t ON t.id = a.token_id \
         JOIN _sqlx_migrations m ON m.version = 18 ORDER BY t.label COLLATE \"C\"",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(audited, released);

    let host_columns: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM information_schema.columns WHERE table_schema = current_schema() \
         AND table_name = 'wireguard_peers' AND column_name = 'host'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(host_columns, 0);
    let uniques: Vec<String> = sqlx::query_scalar(
        "SELECT pg_get_constraintdef(oid) FROM pg_constraint \
         WHERE conrelid = 'wireguard_peers'::regclass AND contype = 'u' ORDER BY 1",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        uniques,
        [
            "UNIQUE (address_v4)",
            "UNIQUE (address_v6)",
            "UNIQUE (public_key)",
            "UNIQUE (token_id)"
        ]
    );
    // Each constraint refuses a second holder; a second row without an IPv6
    // address is not one.
    for (key, v4, v6, constraint) in [
        (
            0,
            "10.7.0.100",
            None,
            Some("wireguard_peers_public_key_key"),
        ),
        (23, "10.7.0.3", None, Some("wireguard_peers_address_v4_key")),
        (
            24,
            "10.7.0.101",
            v6[0],
            Some("wireguard_peers_address_v6_key"),
        ),
        (25, "10.7.0.102", None, None),
    ] {
        let token = insert_api_token(&pool, user, "second-holder").await;
        let inserted = sqlx::query(
            "INSERT INTO wireguard_peers (user_id, token_id, public_key, address_v4, address_v6) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(user)
        .bind(token)
        .bind(wireguard_key(key))
        .bind(v4)
        .bind(v6)
        .execute(&pool)
        .await;
        let refused = inserted.as_ref().err().map(|error| {
            let error = error.as_database_error().expect("a database error");
            assert_eq!(error.code().as_deref(), Some("23505"));
            error.constraint().expect("a named constraint").to_string()
        });
        assert_eq!(refused.as_deref(), constraint);
    }
    pool.close().await;
    test_db::drop_schema(&url, &schema).await;
}

#[tokio::test]
async fn control_plane_migration_seeds_and_constrains_policy() {
    let app = TestApp::new().await;
    let admissions_enabled: bool = sqlx::query_scalar(
        "SELECT admissions_enabled FROM devserver_fleet_policy WHERE singleton = true",
    )
    .fetch_one(&app.pool)
    .await
    .unwrap();
    assert!(admissions_enabled);
    let singleton_violation = sqlx::query(
        "INSERT INTO devserver_fleet_policy (singleton, admissions_enabled) VALUES (false, true)",
    )
    .execute(&app.pool)
    .await
    .unwrap_err();
    assert_eq!(
        singleton_violation
            .as_database_error()
            .and_then(|error| error.code())
            .as_deref(),
        Some("23514")
    );
    app.cleanup().await;
}

#[tokio::test]
async fn admin_user_policy_is_idempotent_bounded_and_user_scoped() {
    let app = TestApp::new().await;
    let (_, user) = app
        .req(
            Method::POST,
            "/v1/users",
            Some(json!({"email": "policy@example.com"})),
        )
        .await;
    let user_id = user["id"].as_str().unwrap();
    let path = format!("/v1/admin/users/{user_id}/devserver-policy");

    assert_eq!(
        app.admin(Method::GET, &path, None).await.0,
        StatusCode::NOT_FOUND
    );
    let body = json!({"enabled": true, "max_connected_devservers": 3});
    let (status, first) = app.admin(Method::PUT, &path, Some(body.clone())).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["max_connected_devservers"], 3);
    let (_, second) = app.admin(Method::PUT, &path, Some(body)).await;
    assert_eq!(second["user_id"], first["user_id"]);
    assert_eq!(app.admin(Method::GET, &path, None).await.1["enabled"], true);

    let (status, _) = app
        .admin(
            Method::PUT,
            &path,
            Some(json!({"enabled": true, "max_connected_devservers": 0})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = app
        .admin(
            Method::PUT,
            &format!("/v1/admin/users/{}/devserver-policy", Uuid::new_v4()),
            Some(json!({"enabled": true, "max_connected_devservers": 3})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    app.cleanup().await;
}

#[tokio::test]
async fn concurrent_user_policy_upserts_serialize_and_leave_one_valid_row() {
    let app = TestApp::new().await;
    let (_, user) = app
        .req(
            Method::POST,
            "/v1/users",
            Some(json!({"email": "policy-race@example.com"})),
        )
        .await;
    let user_id = user["id"].as_str().unwrap();
    let path = format!("/v1/admin/users/{user_id}/devserver-policy");

    let first = app.admin(
        Method::PUT,
        &path,
        Some(json!({"enabled": false, "max_connected_devservers": 1})),
    );
    let second = app.admin(
        Method::PUT,
        &path,
        Some(json!({"enabled": true, "max_connected_devservers": 7})),
    );
    let (first, second) = tokio::join!(first, second);
    assert_eq!(first.0, StatusCode::OK);
    assert_eq!(second.0, StatusCode::OK);

    let rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM devserver_user_policies WHERE user_id = $1")
            .bind(Uuid::parse_str(user_id).unwrap())
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert_eq!(rows, 1);
    let (_, persisted) = app.admin(Method::GET, &path, None).await;
    assert!(
        (persisted["enabled"] == false && persisted["max_connected_devservers"] == 1)
            || (persisted["enabled"] == true && persisted["max_connected_devservers"] == 7)
    );
    app.cleanup().await;
}

#[tokio::test]
async fn admin_fleet_policy_persists_pause_and_resume() {
    let app = TestApp::new().await;
    let path = "/v1/admin/devserver-policy";
    assert_eq!(
        app.admin(Method::GET, path, None).await.1["admissions_enabled"],
        true
    );
    let (status, paused) = app
        .admin(
            Method::PUT,
            path,
            Some(json!({"admissions_enabled": false})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(paused["admissions_enabled"], false);
    assert_eq!(
        app.admin(Method::GET, path, None).await.1["admissions_enabled"],
        false
    );
    assert_eq!(
        app.admin(Method::PUT, path, Some(json!({"admissions_enabled": true})))
            .await
            .1["admissions_enabled"],
        true
    );
    app.cleanup().await;
}

#[tokio::test]
async fn global_auth_audit_filters_order_and_overview_are_bounded() {
    let app = TestApp::new().await;
    let (_, first) = app
        .req(
            Method::POST,
            "/v1/users",
            Some(json!({"email": "audit-a@example.com"})),
        )
        .await;
    let (_, second) = app
        .req(
            Method::POST,
            "/v1/users",
            Some(json!({"email": "audit-b@example.com"})),
        )
        .await;
    let first_id = first["id"].as_str().unwrap();
    let second_id = second["id"].as_str().unwrap();
    for (user_id, action) in [
        (first_id, "login"),
        (first_id, "login"),
        (second_id, "logout"),
    ] {
        assert_eq!(
            app.req(
                Method::POST,
                "/v1/auth-audit",
                Some(json!({
                    "user_id": user_id,
                    "action": action,
                    "ip": null,
                    "user_agent": null,
                    "note": null
                }))
            )
            .await
            .0,
            StatusCode::NO_CONTENT
        );
    }

    let (_, login_rows) = app
        .admin(
            Method::GET,
            &format!("/v1/admin/auth-audit?user_id={first_id}&action=login&limit=1&offset=1"),
            None,
        )
        .await;
    assert_eq!(login_rows.as_array().unwrap().len(), 1);
    assert_eq!(login_rows[0]["user_id"], first_id);
    let (status, _) = app
        .admin(Method::GET, "/v1/admin/auth-audit?limit=501", None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let since = (chrono::Utc::now() - chrono::Duration::minutes(1))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let (status, overview) = app
        .admin(
            Method::GET,
            &format!("/v1/admin/overview?since={since}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(overview["users_total"], 2);
    assert_eq!(overview["users_active"], 2);
    assert_eq!(overview["users_blocked"], 0);
    assert_eq!(overview["users_logged_in_since"], 1);
    assert_eq!(overview["login_events_since"], 2);
    app.cleanup().await;
}

#[tokio::test]
async fn auth_required() {
    let app = TestApp::new().await;
    let req = Request::builder()
        .method(Method::POST)
        .uri("/v1/users")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"email":"a@b"}"#))
        .unwrap();
    let res = app.router.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    app.cleanup().await;
}

#[tokio::test]
async fn user_crud() {
    let app = TestApp::new().await;

    let (s, v) = app
        .req(
            Method::POST,
            "/v1/users",
            Some(json!({"email": "a@b.com", "display_name": "A"})),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    let id = v["id"].as_str().unwrap().to_string();
    assert_eq!(v["email"], "a@b.com");

    let (s, v) = app.req(Method::GET, &format!("/v1/users/{id}"), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["display_name"], "A");

    let (s, v) = app
        .req(
            Method::PATCH,
            &format!("/v1/users/{id}"),
            Some(json!({"display_name": "B"})),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["display_name"], "B");

    let (s, _) = app
        .req(Method::DELETE, &format!("/v1/users/{id}"), None)
        .await;
    assert_eq!(s, StatusCode::ACCEPTED);

    let (s, user) = app.req(Method::GET, &format!("/v1/users/{id}"), None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(user["blocked_at"].is_string());
    assert_eq!(user["block_reason"], "account deletion pending");

    app.cleanup().await;
}

#[tokio::test]
async fn identity_link_and_lookup() {
    let app = TestApp::new().await;

    let (_, u) = app
        .req(Method::POST, "/v1/users", Some(json!({"email": "x@y.com"})))
        .await;
    let uid = u["id"].as_str().unwrap();

    let (s, _) = app
        .req(
            Method::POST,
            &format!("/v1/users/{uid}/identities"),
            Some(json!({
                "provider": "github",
                "provider_subject": "12345",
                "email": "x@y.com",
            })),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);

    let (s, v) = app
        .req(
            Method::GET,
            "/v1/users/by-identity?provider=github&subject=12345",
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["id"].as_str().unwrap(), uid);

    // Re-linking the same provider+subject must conflict.
    let (s, _) = app
        .req(
            Method::POST,
            &format!("/v1/users/{uid}/identities"),
            Some(json!({"provider": "github", "provider_subject": "12345"})),
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT);

    // by-identity miss is 404, not 500.
    let (s, _) = app
        .req(
            Method::GET,
            "/v1/users/by-identity?provider=github&subject=nope",
            None,
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    app.cleanup().await;
}

#[tokio::test]
async fn username_backfill_rename_and_cap() {
    let app = TestApp::new().await;

    // New users get the deterministic 'u<hex>' placeholder; edit
    // counter starts at 0 so callers have the full budget.
    let (_, u) = app
        .req(Method::POST, "/v1/users", Some(json!({"email": "n@m.com"})))
        .await;
    let uid = u["id"].as_str().unwrap().to_string();
    let initial = u["username"].as_str().unwrap().to_string();
    assert!(initial.starts_with('u'));
    assert_eq!(u["username_edits"].as_i64().unwrap(), 0);

    // Reject malformed handles before SQL ever sees them.
    let (s, _) = app
        .req(
            Method::PATCH,
            &format!("/v1/users/{uid}/username"),
            Some(json!({"username": "ab"})),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = app
        .req(
            Method::PATCH,
            &format!("/v1/users/{uid}/username"),
            Some(json!({"username": "-leading"})),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // Successful rename increments the counter.
    let (s, v) = app
        .req(
            Method::PATCH,
            &format!("/v1/users/{uid}/username"),
            Some(json!({"username": "alice"})),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["username"], "alice");
    assert_eq!(v["username_edits"].as_i64().unwrap(), 1);

    // Renaming to the same handle (case-insensitive) is a no-op,
    // not an edit -- caller can re-submit a form without burning a
    // slot.
    let (s, v) = app
        .req(
            Method::PATCH,
            &format!("/v1/users/{uid}/username"),
            Some(json!({"username": "ALICE"})),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["username_edits"].as_i64().unwrap(), 1);

    // Three more renames to exhaust the cap (4 total).
    for name in ["bob", "carol", "dave"] {
        let (s, _) = app
            .req(
                Method::PATCH,
                &format!("/v1/users/{uid}/username"),
                Some(json!({"username": name})),
            )
            .await;
        assert_eq!(s, StatusCode::OK);
    }

    // Cap reached: the next rename is rejected.
    let (s, _) = app
        .req(
            Method::PATCH,
            &format!("/v1/users/{uid}/username"),
            Some(json!({"username": "eve"})),
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT);

    // Uniqueness enforced across users (case-insensitive).
    let (_, u2) = app
        .req(
            Method::POST,
            "/v1/users",
            Some(json!({"email": "n2@m.com"})),
        )
        .await;
    let uid2 = u2["id"].as_str().unwrap().to_string();
    let (s, _) = app
        .req(
            Method::PATCH,
            &format!("/v1/users/{uid2}/username"),
            Some(json!({"username": "Dave"})),
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT);

    app.cleanup().await;
}

/// Helper: insert an api_token row (skips the hashing layer; we
/// only care about state transitions in profile-side admin tests).
async fn insert_api_token(pool: &PgPool, user_id: Uuid, label: &str) -> Uuid {
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO api_tokens (user_id, label, token_hash) \
         VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(user_id)
    .bind(label)
    .bind(format!("hash-{}", Uuid::new_v4()))
    .fetch_one(pool)
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn admin_token_gating() {
    let app = TestApp::new().await;
    // Wrong bearer (the regular service token) is not enough for
    // /v1/admin: rotation independence requires this stays separate.
    let (s, _) = app.req(Method::GET, "/v1/admin/users", None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    // Missing bearer entirely: same.
    let req = Request::builder()
        .method(Method::GET)
        .uri("/v1/admin/users")
        .body(Body::empty())
        .unwrap();
    let res = app.router.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    // Admin bearer works.
    let (s, _) = app.admin(Method::GET, "/v1/admin/users", None).await;
    assert_eq!(s, StatusCode::OK);
    app.cleanup().await;
}

#[tokio::test]
async fn admin_list_users_filters() {
    let app = TestApp::new().await;
    app.req(
        Method::POST,
        "/v1/users",
        Some(json!({"email": "alice@example.com"})),
    )
    .await;
    let (_, b) = app
        .req(
            Method::POST,
            "/v1/users",
            Some(json!({"email": "bob@other.com"})),
        )
        .await;
    let bob_id = b["id"].as_str().unwrap().to_string();

    // Substring filter (case-insensitive).
    let (s, v) = app
        .admin(Method::GET, "/v1/admin/users?email=EXAMPLE", None)
        .await;
    assert_eq!(s, StatusCode::OK);
    let arr = v.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["email"], "alice@example.com");

    // Block bob, then filter.
    app.admin(
        Method::POST,
        &format!("/v1/admin/users/{bob_id}/block"),
        Some(json!({"reason": "spam"})),
    )
    .await;
    let (_, only_blocked) = app
        .admin(Method::GET, "/v1/admin/users?blocked=true", None)
        .await;
    assert_eq!(only_blocked.as_array().unwrap().len(), 1);
    assert_eq!(only_blocked[0]["id"], bob_id);

    let (_, only_active) = app
        .admin(Method::GET, "/v1/admin/users?blocked=false", None)
        .await;
    assert_eq!(only_active.as_array().unwrap().len(), 1);
    assert_eq!(only_active[0]["email"], "alice@example.com");

    app.cleanup().await;
}

#[tokio::test]
async fn admin_block_revokes_tokens_and_audits() {
    let app = TestApp::new().await;
    let (_, u) = app
        .req(Method::POST, "/v1/users", Some(json!({"email": "z@z.com"})))
        .await;
    let uid: Uuid = u["id"].as_str().unwrap().parse().unwrap();
    let t1 = insert_api_token(&app.pool, uid, "t1").await;
    let t2 = insert_api_token(&app.pool, uid, "t2").await;

    // Pre-block: the regular GET still resolves the user, with
    // blocked_at null on the wire.
    let (_, before) = app
        .req(Method::GET, &format!("/v1/users/{uid}"), None)
        .await;
    assert!(before["blocked_at"].is_null());

    let (s, blocked) = app
        .admin(
            Method::POST,
            &format!("/v1/admin/users/{uid}/block"),
            Some(json!({"reason": "abuse"})),
        )
        .await;
    assert_eq!(s, StatusCode::ACCEPTED);
    assert!(!blocked["blocked_at"].is_null());
    assert_eq!(blocked["block_reason"], "abuse");

    // Both tokens auto-revoked.
    let revoked: Vec<bool> = sqlx::query_scalar(
        "SELECT revoked_at IS NOT NULL FROM api_tokens \
         WHERE id IN ($1, $2) ORDER BY id",
    )
    .bind(t1)
    .bind(t2)
    .fetch_all(&app.pool)
    .await
    .unwrap();
    assert_eq!(revoked, vec![true, true]);

    // auth_audit row written with the reason.
    let (_, audit) = app
        .admin(
            Method::GET,
            &format!("/v1/admin/users/{uid}/auth-audit"),
            None,
        )
        .await;
    let arr = audit.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["action"], "blocked");
    assert_eq!(arr[0]["note"], "abuse");

    // Re-block keeps the original blocked_at (idempotent timestamp,
    // updated reason). Issue another block with a fresh reason.
    let original_blocked_at = blocked["blocked_at"].clone();
    let (s, reblocked) = app
        .admin(
            Method::POST,
            &format!("/v1/admin/users/{uid}/block"),
            Some(json!({"reason": "still bad"})),
        )
        .await;
    assert_eq!(s, StatusCode::ACCEPTED);
    assert_eq!(reblocked["blocked_at"], original_blocked_at);
    assert_eq!(reblocked["block_reason"], "still bad");

    // Unblock clears flags but does NOT un-revoke tokens.
    let (s, unblocked) = app
        .admin(
            Method::POST,
            &format!("/v1/admin/users/{uid}/unblock"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert!(unblocked["blocked_at"].is_null());
    assert!(unblocked["block_reason"].is_null());
    let still_revoked: bool = sqlx::query_scalar(
        "SELECT bool_and(revoked_at IS NOT NULL) FROM api_tokens WHERE user_id = $1",
    )
    .bind(uid)
    .fetch_one(&app.pool)
    .await
    .unwrap();
    assert!(still_revoked);

    app.cleanup().await;
}

#[tokio::test]
async fn admin_block_preserves_the_pending_deletion_reason() {
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        let app = TestApp::new().await;
        let uid: Uuid = mk_user(&app, "pending-delete-block@x.com")
            .await
            .parse()
            .unwrap();
        assert_eq!(
            app.req(Method::DELETE, &format!("/v1/users/{uid}"), None)
                .await
                .0,
            StatusCode::ACCEPTED
        );
        let (_, user) = app
            .req(Method::GET, &format!("/v1/users/{uid}"), None)
            .await;
        assert_eq!(user["block_reason"], "account deletion pending");
        let mut reasons = Vec::new();
        for reason in [Some("abuse"), None] {
            let (status, user) = app
                .admin(
                    Method::POST,
                    &format!("/v1/admin/users/{uid}/block"),
                    Some(json!({"reason": reason})),
                )
                .await;
            assert_eq!(status, StatusCode::ACCEPTED);
            reasons.push(user["block_reason"].clone());
            let (kind, generation): (String, i64) = sqlx::query_as(
                "SELECT kind, generation FROM control_revocation_jobs WHERE job_key = $1",
            )
            .bind(format!("subject:{uid}"))
            .fetch_one(&app.pool)
            .await
            .unwrap();
            assert_eq!(kind, "account_delete");
            assert_eq!(
                generation,
                reasons.len() as i64,
                "block still reserves a fresh revocation generation"
            );
            assert_eq!(
                app.admin(
                    Method::POST,
                    &format!("/v1/admin/users/{uid}/unblock"),
                    None
                )
                .await
                .0,
                StatusCode::CONFLICT
            );
        }
        let stored: Option<String> =
            sqlx::query_scalar("SELECT block_reason FROM users WHERE id = $1")
                .bind(uid)
                .fetch_one(&app.pool)
                .await
                .unwrap();
        let notes: Vec<Option<String>> = sqlx::query_scalar(
            "SELECT note FROM auth_audit WHERE user_id = $1 AND action = 'blocked' ORDER BY id",
        )
        .bind(uid)
        .fetch_all(&app.pool)
        .await
        .unwrap();
        eprintln!("block responses={reasons:?}, stored reason={stored:?}, audit notes={notes:?}");
        app.cleanup().await;
        assert_eq!(notes, vec![Some("abuse".into()), None]);
        assert_eq!(reasons, vec![json!("account deletion pending"); 2]);
        assert_eq!(stored.as_deref(), Some("account deletion pending"));
    })
    .await
    .expect("pending deletion block test timed out");
}

#[tokio::test]
async fn user_delete_preserves_existing_admin_block_reason() {
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        let app = TestApp::new().await;
        for (email, reason) in [
            ("blocked-delete-reason@x.com", Some("abuse")),
            ("blocked-delete-null@x.com", None),
        ] {
            let uid: Uuid = mk_user(&app, email).await.parse().unwrap();
            let (status, blocked) = app
                .admin(
                    Method::POST,
                    &format!("/v1/admin/users/{uid}/block"),
                    Some(json!({"reason": reason})),
                )
                .await;
            assert_eq!(status, StatusCode::ACCEPTED);
            match reason {
                Some(reason) => assert_eq!(blocked["block_reason"], reason),
                None => assert!(blocked["block_reason"].is_null()),
            }
            let original_blocked_at = blocked["blocked_at"].clone();
            let original_blocked_at_value: chrono::DateTime<chrono::Utc> =
                original_blocked_at.as_str().unwrap().parse().unwrap();

            assert_eq!(
                app.req(Method::DELETE, &format!("/v1/users/{uid}"), None)
                    .await
                    .0,
                StatusCode::ACCEPTED
            );
            let (_, user) = app
                .req(Method::GET, &format!("/v1/users/{uid}"), None)
                .await;
            assert_eq!(user["blocked_at"], original_blocked_at);
            match reason {
                Some(reason) => assert_eq!(user["block_reason"], reason),
                None => assert!(user["block_reason"].is_null()),
            }

            let (stored_blocked_at, stored_reason): (
                Option<chrono::DateTime<chrono::Utc>>,
                Option<String>,
            ) = sqlx::query_as("SELECT blocked_at, block_reason FROM users WHERE id = $1")
                .bind(uid)
                .fetch_one(&app.pool)
                .await
                .unwrap();
            assert_eq!(stored_blocked_at, Some(original_blocked_at_value));
            assert_eq!(stored_reason.as_deref(), reason);

            let job_kind: String =
                sqlx::query_scalar("SELECT kind FROM control_revocation_jobs WHERE job_key = $1")
                    .bind(format!("subject:{uid}"))
                    .fetch_one(&app.pool)
                    .await
                    .unwrap();
            assert_eq!(job_kind, "account_delete");
            assert_eq!(
                app.admin(
                    Method::POST,
                    &format!("/v1/admin/users/{uid}/unblock"),
                    None
                )
                .await
                .0,
                StatusCode::CONFLICT
            );
        }
        app.cleanup().await;
    })
    .await
    .expect("blocked account deletion test timed out");
}

#[tokio::test]
async fn admin_token_revoke_and_audit() {
    let app = TestApp::new().await;
    let (_, u) = app
        .req(Method::POST, "/v1/users", Some(json!({"email": "k@k.com"})))
        .await;
    let uid: Uuid = u["id"].as_str().unwrap().parse().unwrap();
    let tid = insert_api_token(&app.pool, uid, "cli").await;

    // List by user.
    let (s, list) = app
        .admin(Method::GET, &format!("/v1/admin/users/{uid}/tokens"), None)
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["id"], tid.to_string());
    assert!(list[0]["revoked_at"].is_null());

    // Revoke writes an audit row.
    let (s, _) = app
        .admin(
            Method::POST,
            &format!("/v1/admin/tokens/{tid}/revoke"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::ACCEPTED);

    let (s, audit) = app
        .admin(Method::GET, &format!("/v1/admin/tokens/{tid}/audit"), None)
        .await;
    assert_eq!(s, StatusCode::OK);
    let arr = audit.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["action"], "revoked_via_admin");

    // Second revoke is a clean no-op (no audit duplicate).
    let (s, _) = app
        .admin(
            Method::POST,
            &format!("/v1/admin/tokens/{tid}/revoke"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::ACCEPTED);
    let (_, audit2) = app
        .admin(Method::GET, &format!("/v1/admin/tokens/{tid}/audit"), None)
        .await;
    assert_eq!(audit2.as_array().unwrap().len(), 1);

    // Unknown token: 404.
    let (s, _) = app
        .admin(
            Method::POST,
            &format!("/v1/admin/tokens/{}/revoke", Uuid::new_v4()),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    app.cleanup().await;
}

#[tokio::test]
async fn identity_pat_revoke_atomically_denies_audits_and_reserves() {
    let app = TestApp::new().await;
    let alice: Uuid = mk_user(&app, "pat-alice@x.com").await.parse().unwrap();
    let bob: Uuid = mk_user(&app, "pat-bob@x.com").await.parse().unwrap();
    let alice_token = insert_api_token(&app.pool, alice, "desktop").await;
    let bob_token = insert_api_token(&app.pool, bob, "desktop").await;

    let (status, _) = app
        .req(
            Method::POST,
            &format!("/v1/users/{alice}/tokens/{alice_token}/revoke"),
            Some(json!({"ip": "192.0.2.4", "user_agent": "chan-test/1"})),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (revoked, action, ip, user_agent, kind, phase): (
        bool,
        String,
        Option<String>,
        Option<String>,
        String,
        String,
    ) = sqlx::query_as(
        "SELECT t.revoked_at IS NOT NULL, a.action, a.ip, a.user_agent, j.kind, j.phase \
         FROM api_tokens t \
         JOIN api_token_audit a ON a.token_id = t.id \
         JOIN control_revocation_jobs j ON j.subject_user_id = t.user_id \
         WHERE t.id = $1",
    )
    .bind(alice_token)
    .fetch_one(&app.pool)
    .await
    .unwrap();
    assert!(revoked);
    assert_eq!(action, "revoked");
    assert_eq!(ip.as_deref(), Some("192.0.2.4"));
    assert_eq!(user_agent.as_deref(), Some("chan-test/1"));
    assert_eq!(kind, "subject");
    assert_eq!(phase, "pending_first_cut");

    let (status, _) = app
        .req(
            Method::POST,
            &format!("/v1/users/{alice}/tokens/{bob_token}/revoke"),
            Some(json!({"ip": null, "user_agent": null})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let bob_active: bool =
        sqlx::query_scalar("SELECT revoked_at IS NULL FROM api_tokens WHERE id = $1")
            .bind(bob_token)
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert!(bob_active);

    // Idempotent retry restarts settlement but does not duplicate the audit.
    let (status, _) = app
        .req(
            Method::POST,
            &format!("/v1/users/{alice}/tokens/{alice_token}/revoke"),
            Some(json!({"ip": "192.0.2.4", "user_agent": "chan-test/1"})),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let audits: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM api_token_audit WHERE token_id = $1")
            .bind(alice_token)
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert_eq!(audits, 1);

    app.cleanup().await;
}

#[tokio::test]
async fn admin_access_revoke_atomically_denies_audits_and_reserves() {
    let app = TestApp::new().await;
    let uid: Uuid = mk_user(&app, "access-revoke@x.com").await.parse().unwrap();
    let token = insert_api_token(&app.pool, uid, "desktop").await;
    let (status, body) = app
        .admin(
            Method::POST,
            &format!("/v1/admin/users/{uid}/access/revoke"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["pats_revoked"], 1);
    let revoked: bool =
        sqlx::query_scalar("SELECT revoked_at IS NOT NULL FROM api_tokens WHERE id = $1")
            .bind(token)
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert!(revoked);
    let audits: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM auth_audit WHERE user_id = $1 AND action = 'access_revoked'",
    )
    .bind(uid)
    .fetch_one(&app.pool)
    .await
    .unwrap();
    assert_eq!(audits, 1);
    let kind: Option<String> =
        sqlx::query_scalar("SELECT kind FROM control_revocation_jobs WHERE job_key = $1")
            .bind(format!("subject:{uid}"))
            .fetch_optional(&app.pool)
            .await
            .unwrap();
    assert_eq!(
        kind.as_deref(),
        Some("subject"),
        "durable subject cut is reserved"
    );
    app.cleanup().await;
}

#[tokio::test]
async fn write_auth_audit_round_trip() {
    let app = TestApp::new().await;
    let (_, u) = app
        .req(Method::POST, "/v1/users", Some(json!({"email": "a@a.com"})))
        .await;
    let uid = u["id"].as_str().unwrap().to_string();

    let (s, _) = app
        .req(
            Method::POST,
            "/v1/auth-audit",
            Some(json!({
                "user_id": uid,
                "action": "login",
                "ip": "10.0.0.1",
                "user_agent": "test/1.0",
                "note": "github",
            })),
        )
        .await;
    assert_eq!(s, StatusCode::NO_CONTENT);

    let (_, audit) = app
        .admin(
            Method::GET,
            &format!("/v1/admin/users/{uid}/auth-audit"),
            None,
        )
        .await;
    let arr = audit.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["action"], "login");
    assert_eq!(arr[0]["ip"], "10.0.0.1");
    assert_eq!(arr[0]["note"], "github");

    // Empty action rejected.
    let (s, _) = app
        .req(
            Method::POST,
            "/v1/auth-audit",
            Some(json!({"user_id": uid, "action": ""})),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // Audit for unknown user is 404 (FK is enforced via the WHERE
    // EXISTS guard so we get a clean error, not a 500).
    let (s, _) = app
        .req(
            Method::POST,
            "/v1/auth-audit",
            Some(json!({"user_id": Uuid::new_v4(), "action": "login"})),
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    app.cleanup().await;
}

// ---------------------------------------------------------------
// upsert_by_identity (single-tx find-or-create)
// ---------------------------------------------------------------

#[tokio::test]
async fn upsert_first_time_creates_user_and_identity() {
    let app = TestApp::new().await;
    let (s, v) = app
        .req(
            Method::POST,
            "/v1/users/upsert-by-identity",
            Some(json!({
                "provider": "github",
                "provider_subject": "1001",
                "email": "alice@example.com",
                "display_name": "Alice",
                "avatar_url": "https://gh/a.png",
            })),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["user_created"], true);
    assert_eq!(v["identity_created"], true);
    assert_eq!(v["user"]["email"], "alice@example.com");
    assert_eq!(v["user"]["avatar_url"], "https://gh/a.png");

    // by-identity lookup now resolves to the same user.
    let (s, by_id) = app
        .req(
            Method::GET,
            "/v1/users/by-identity?provider=github&subject=1001",
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(by_id["id"], v["user"]["id"]);
    app.cleanup().await;
}

#[tokio::test]
async fn upsert_existing_identity_returns_same_user() {
    let app = TestApp::new().await;
    let (_, first) = app
        .req(
            Method::POST,
            "/v1/users/upsert-by-identity",
            Some(json!({
                "provider": "github",
                "provider_subject": "2002",
                "email": "bob@example.com",
            })),
        )
        .await;
    let uid = first["user"]["id"].clone();

    // Second call with the same (provider, subject) returns the
    // same user; no new identity row written.
    let (s, second) = app
        .req(
            Method::POST,
            "/v1/users/upsert-by-identity",
            Some(json!({
                "provider": "github",
                "provider_subject": "2002",
                "email": "bob@example.com",
            })),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(second["user_created"], false);
    assert_eq!(second["identity_created"], false);
    assert_eq!(second["user"]["id"], uid);
    app.cleanup().await;
}

#[tokio::test]
async fn upsert_existing_email_links_identity_to_existing_user() {
    // The migration 0001 contract: a second provider with a verified
    // email matching an existing user attaches to that user, not a
    // new one.
    let app = TestApp::new().await;
    let (_, gh) = app
        .req(
            Method::POST,
            "/v1/users/upsert-by-identity",
            Some(json!({
                "provider": "github",
                "provider_subject": "3003",
                "email": "carol@example.com",
            })),
        )
        .await;
    let uid = gh["user"]["id"].clone();

    let (s, google) = app
        .req(
            Method::POST,
            "/v1/users/upsert-by-identity",
            Some(json!({
                "provider": "google",
                "provider_subject": "g-3003",
                "email": "Carol@Example.COM",  // case-insensitive match
            })),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(google["user_created"], false);
    assert_eq!(google["identity_created"], true);
    assert_eq!(google["user"]["id"], uid, "should link to existing user");

    // Both identities resolve to the same user.
    let (_, by_gh) = app
        .req(
            Method::GET,
            "/v1/users/by-identity?provider=github&subject=3003",
            None,
        )
        .await;
    let (_, by_google) = app
        .req(
            Method::GET,
            "/v1/users/by-identity?provider=google&subject=g-3003",
            None,
        )
        .await;
    assert_eq!(by_gh["id"], by_google["id"]);
    app.cleanup().await;
}

#[tokio::test]
async fn upsert_oidc_identity_keyed_by_issuer_and_subject_attaches_by_email() {
    // A generic OpenID Connect issuer's subject is the raw issuer, one
    // space, then `sub`: two issuers may hand out the same `sub`.
    const SUBJECT: &str = "https://idp.example.test/realms/chan 248289761001";
    let app = TestApp::new().await;
    let (_, gh) = app
        .req(
            Method::POST,
            "/v1/users/upsert-by-identity",
            Some(json!({
                "provider": "github",
                "provider_subject": "4004",
                "email": "dana@example.com",
            })),
        )
        .await;
    let uid = gh["user"]["id"].clone();

    let upsert = |subject: &'static str, email: Option<&'static str>| {
        app.req(
            Method::POST,
            "/v1/users/upsert-by-identity",
            Some(json!({
                "provider": "oidc",
                "provider_subject": subject,
                "email": email,
                "display_name": "Dana",
            })),
        )
    };
    let (s, oidc) = upsert(SUBJECT, Some("dana@example.com")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(oidc["user_created"], false);
    assert_eq!(oidc["identity_created"], true);
    assert_eq!(oidc["user"]["id"], uid, "should attach to the GitHub user");

    // The next sign-in finds the identity itself, email or not.
    let (s, again) = upsert(SUBJECT, None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(again["identity_created"], false);
    assert_eq!(again["user"]["id"], uid);
    let (s, by_subject) = app
        .req(
            Method::GET,
            "/v1/users/by-identity?provider=oidc&subject=https%3A%2F%2Fidp.example.test%2Frealms%2Fchan%20248289761001",
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(by_subject["id"], uid);

    // The same `sub` from another issuer is another identity: with no
    // verified email it is refused, not matched to Dana.
    let (s, _) = upsert("https://other.example.test 248289761001", None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = app
        .req(
            Method::GET,
            "/v1/users/by-identity?provider=oidc&subject=248289761001",
            None,
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    app.cleanup().await;
}

#[tokio::test]
async fn upsert_missing_email_for_unknown_user_is_400() {
    let app = TestApp::new().await;
    let (s, _) = app
        .req(
            Method::POST,
            "/v1/users/upsert-by-identity",
            Some(json!({
                "provider": "github",
                "provider_subject": "4004",
                // no email
            })),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    app.cleanup().await;
}

#[tokio::test]
async fn upsert_existing_identity_without_email_still_succeeds() {
    // Re-auth for an already-linked identity must not require email
    // (provider may stop returning it after first consent).
    let app = TestApp::new().await;
    app.req(
        Method::POST,
        "/v1/users/upsert-by-identity",
        Some(json!({
            "provider": "github",
            "provider_subject": "5005",
            "email": "dan@example.com",
        })),
    )
    .await;
    let (s, v) = app
        .req(
            Method::POST,
            "/v1/users/upsert-by-identity",
            Some(json!({
                "provider": "github",
                "provider_subject": "5005",
                // no email
            })),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["user_created"], false);
    assert_eq!(v["identity_created"], false);
    app.cleanup().await;
}

#[tokio::test]
async fn upsert_refreshes_avatar_when_changed() {
    let app = TestApp::new().await;
    app.req(
        Method::POST,
        "/v1/users/upsert-by-identity",
        Some(json!({
            "provider": "github",
            "provider_subject": "6006",
            "email": "eve@example.com",
            "avatar_url": "https://gh/old.png",
        })),
    )
    .await;
    let (_, v) = app
        .req(
            Method::POST,
            "/v1/users/upsert-by-identity",
            Some(json!({
                "provider": "github",
                "provider_subject": "6006",
                "avatar_url": "https://gh/new.png",
            })),
        )
        .await;
    assert_eq!(v["user"]["avatar_url"], "https://gh/new.png");

    // Same avatar -> no spurious updated_at churn (we don't observe
    // updated_at directly; just confirm the field stayed).
    let (_, v2) = app
        .req(
            Method::POST,
            "/v1/users/upsert-by-identity",
            Some(json!({
                "provider": "github",
                "provider_subject": "6006",
                "avatar_url": "https://gh/new.png",
            })),
        )
        .await;
    assert_eq!(v2["user"]["avatar_url"], "https://gh/new.png");
    app.cleanup().await;
}

#[tokio::test]
async fn upsert_concurrent_first_time_no_orphans() {
    // Concurrent first-time signups for the same (provider, subject) must
    // converge on a single user row, not leave orphans behind. Runs N
    // parallel upserts and asserts they all return the same user id and no
    // extra users were created with that email.
    let app = TestApp::new().await;
    let router = std::sync::Arc::new(app.router.clone());
    let mut handles = Vec::new();
    for _ in 0..5 {
        let r = router.clone();
        handles.push(tokio::spawn(async move {
            let req = Request::builder()
                .method(Method::POST)
                .uri("/v1/users/upsert-by-identity")
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "provider": "github",
                        "provider_subject": "race-7007",
                        "email": "race@example.com",
                    }))
                    .unwrap(),
                ))
                .unwrap();
            let res = (*r).clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK, "concurrent upsert failed");
            let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
            let v: Value = serde_json::from_slice(&bytes).unwrap();
            v["user"]["id"].as_str().unwrap().to_string()
        }));
    }

    let mut ids = Vec::new();
    for h in handles {
        ids.push(h.await.unwrap());
    }
    let first = &ids[0];
    assert!(
        ids.iter().all(|x| x == first),
        "all concurrent upserts must converge on one user id, got {ids:?}"
    );

    // Exactly one user row carries this email.
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE email = $1")
        .bind("race@example.com")
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(count, 1, "no orphans");
    app.cleanup().await;
}

#[tokio::test]
async fn pending_user_delete_preserves_identity_until_settlement() {
    let app = TestApp::new().await;

    let (_, u) = app
        .req(Method::POST, "/v1/users", Some(json!({"email": "c@d.com"})))
        .await;
    let uid = u["id"].as_str().unwrap();

    app.req(
        Method::POST,
        &format!("/v1/users/{uid}/identities"),
        Some(json!({"provider": "google", "provider_subject": "g1"})),
    )
    .await;

    let (s, _) = app
        .req(Method::DELETE, &format!("/v1/users/{uid}"), None)
        .await;
    assert_eq!(s, StatusCode::ACCEPTED);

    let (s, _) = app
        .req(
            Method::GET,
            "/v1/users/by-identity?provider=google&subject=g1",
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK);

    app.cleanup().await;
}

// ---------------------------------------------------------------------------
// devserver_grants
// ---------------------------------------------------------------------------

async fn mk_user(app: &TestApp, email: &str) -> String {
    let (_, v) = app
        .req(Method::POST, "/v1/users", Some(json!({"email": email})))
        .await;
    v["id"].as_str().unwrap().to_string()
}

/// A syntactically-valid devserver id: 64 lowercase hex chars. The real
/// id is SHA-256(PAT); tests only need the right shape and distinct,
/// lexicographically-sortable values, so one repeated hex digit suffices.
fn ds(hex_digit: &str) -> String {
    hex_digit.repeat(64)
}

#[tokio::test]
async fn grant_create_resolves_existing_user() {
    let app = TestApp::new().await;
    let owner = mk_user(&app, "owner@x.com").await;
    let alice = mk_user(&app, "alice@x.com").await;
    let dsid = ds("a");

    let (s, v) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/devservers/{dsid}/grants"),
            Some(json!({"grantee_email": "alice@x.com"})),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(v["grantee_user_id"], alice);
    assert!(v.get("role").is_none());
    assert_eq!(v["devserver_id"], dsid);
    assert!(v["accepted_at"].is_string());

    app.cleanup().await;
}

#[tokio::test]
async fn grant_create_pending_for_unknown_email() {
    let app = TestApp::new().await;
    let owner = mk_user(&app, "owner@x.com").await;
    let dsid = ds("a");

    let (s, v) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/devservers/{dsid}/grants"),
            Some(json!({"grantee_email": "future@x.com"})),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    assert!(v["grantee_user_id"].is_null());
    assert!(v["accepted_at"].is_null());

    app.cleanup().await;
}

#[tokio::test]
async fn grant_create_validates_inputs() {
    let app = TestApp::new().await;
    let owner = mk_user(&app, "owner@x.com").await;
    let dsid = ds("a");

    // Role-bearing clients must fail the binary-access cutover instead of
    // silently creating broader shell-equivalent authority.
    let (s, _) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/devservers/{dsid}/grants"),
            Some(json!({"grantee_email": "a@b.com", "role": "viewer"})),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);

    // Bad email.
    let (s, _) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/devservers/{dsid}/grants"),
            Some(json!({"grantee_email": "nope"})),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // Bad devserver id (non-hex char at the right length).
    let bad = "g".repeat(64);
    let (s, _) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/devservers/{bad}/grants"),
            Some(json!({"grantee_email": "a@b.com"})),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // Bad devserver id (too short).
    let short = "a".repeat(63);
    let (s, _) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/devservers/{short}/grants"),
            Some(json!({"grantee_email": "a@b.com"})),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // Unknown owner.
    let ghost = Uuid::new_v4();
    let (s, _) = app
        .req(
            Method::POST,
            &format!("/v1/users/{ghost}/devservers/{dsid}/grants"),
            Some(json!({"grantee_email": "a@b.com"})),
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    app.cleanup().await;
}

#[tokio::test]
async fn grant_role_column_is_absent_after_migrations() {
    let app = TestApp::new().await;
    let role_columns = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM information_schema.columns \
         WHERE table_schema = current_schema() \
           AND table_name = 'devserver_grants' \
           AND column_name = 'role'",
    )
    .fetch_one(&app.pool)
    .await
    .expect("inspect migrated devserver_grants shape");
    assert_eq!(role_columns, 0, "legacy role column survived migration");
    app.cleanup().await;
}

#[tokio::test]
async fn grant_create_is_idempotent_case_insensitively() {
    let app = TestApp::new().await;
    let owner = mk_user(&app, "owner@x.com").await;
    let _alice = mk_user(&app, "alice@x.com").await;
    let dsid = ds("a");

    let (s, v1) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/devservers/{dsid}/grants"),
            Some(json!({"grantee_email": "alice@x.com"})),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);

    let (s, v2) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/devservers/{dsid}/grants"),
            Some(json!({"grantee_email": "ALICE@x.com"})),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(v1["id"], v2["id"], "same row");
    assert!(v2.get("role").is_none());
    assert_eq!(v1["created_at"], v2["created_at"], "created_at preserved");

    app.cleanup().await;
}

#[tokio::test]
async fn grant_list_and_delete() {
    let app = TestApp::new().await;
    let owner = mk_user(&app, "owner@x.com").await;
    mk_user(&app, "alice@x.com").await;
    mk_user(&app, "bob@x.com").await;
    let dsid = ds("a");

    app.req(
        Method::POST,
        &format!("/v1/users/{owner}/devservers/{dsid}/grants"),
        Some(json!({"grantee_email": "alice@x.com"})),
    )
    .await;
    let (_, b) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/devservers/{dsid}/grants"),
            Some(json!({"grantee_email": "bob@x.com"})),
        )
        .await;
    let bid = b["id"].as_str().unwrap().to_string();

    let (s, v) = app
        .req(
            Method::GET,
            &format!("/v1/users/{owner}/devservers/{dsid}/grants"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v.as_array().unwrap().len(), 2);

    let (s, _) = app
        .req(
            Method::DELETE,
            &format!("/v1/users/{owner}/grants/{bid}"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::ACCEPTED);

    let (_, v) = app
        .req(
            Method::GET,
            &format!("/v1/users/{owner}/devservers/{dsid}/grants"),
            None,
        )
        .await;
    assert_eq!(v.as_array().unwrap().len(), 1);

    // Wrong-owner delete is 404 (defense-in-depth).
    let other = mk_user(&app, "other@x.com").await;
    let (_, again) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/devservers/{dsid}/grants"),
            Some(json!({"grantee_email": "bob@x.com"})),
        )
        .await;
    let gid = again["id"].as_str().unwrap();
    let (s, _) = app
        .req(
            Method::DELETE,
            &format!("/v1/users/{other}/grants/{gid}"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    app.cleanup().await;
}

#[tokio::test]
async fn devserver_access_owner_grantee_and_stranger() {
    let app = TestApp::new().await;
    let owner = mk_user(&app, "owner@x.com").await;
    let alice = mk_user(&app, "alice@x.com").await;
    let stranger = mk_user(&app, "s@x.com").await;
    let dsid = ds("a");
    let other_ds = ds("b");

    app.req(
        Method::POST,
        &format!("/v1/users/{owner}/devservers/{dsid}/grants"),
        Some(json!({"grantee_email": "alice@x.com"})),
    )
    .await;

    // Owner.
    let (s, v) = app
        .req(
            Method::GET,
            &format!("/v1/users/{owner}/devservers/{dsid}/access?as={owner}"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["access"], true);

    // Grantee.
    let (s, v) = app
        .req(
            Method::GET,
            &format!("/v1/users/{owner}/devservers/{dsid}/access?as={alice}"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["access"], true);

    // Stranger: 404, not 403 (no enumeration).
    let (s, _) = app
        .req(
            Method::GET,
            &format!("/v1/users/{owner}/devservers/{dsid}/access?as={stranger}"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // Different devserver of the same owner: grantee has no grant on it,
    // so 404 (same shape). Proves the grant is scoped to its devserver.
    let (s, _) = app
        .req(
            Method::GET,
            &format!("/v1/users/{owner}/devservers/{other_ds}/access?as={alice}"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    app.cleanup().await;
}

#[tokio::test]
async fn claim_sweep_fills_pending_grants() {
    let app = TestApp::new().await;
    let owner = mk_user(&app, "owner@x.com").await;
    let dsid = ds("a");

    // Pre-seed a grant for an email that doesn't exist yet.
    app.req(
        Method::POST,
        &format!("/v1/users/{owner}/devservers/{dsid}/grants"),
        Some(json!({"grantee_email": "late@x.com"})),
    )
    .await;

    // Now the user signs up.
    let late = mk_user(&app, "late@x.com").await;

    // Sweep with the user's verified emails.
    let (s, v) = app
        .req(
            Method::POST,
            &format!("/v1/users/{late}/grants/claim"),
            Some(json!({"emails": ["LATE@x.com", "alt@x.com"]})),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["claimed"], 1);

    // Access now resolves.
    let (s, v) = app
        .req(
            Method::GET,
            &format!("/v1/users/{owner}/devservers/{dsid}/access?as={late}"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["access"], true);

    // Second sweep is a no-op.
    let (_, v) = app
        .req(
            Method::POST,
            &format!("/v1/users/{late}/grants/claim"),
            Some(json!({"emails": ["late@x.com"]})),
        )
        .await;
    assert_eq!(v["claimed"], 0);

    app.cleanup().await;
}

/// Access follows the grant through its life: a grant whose email no
/// sign-in has claimed yet admits nobody, the claim admits its grantee, and
/// the owner's revoke takes that away again. Both refusals are the 404 a
/// stranger gets, so identity's landings cannot tell the three apart.
#[tokio::test]
async fn devserver_access_follows_the_grant_through_claim_and_revoke() {
    let app = TestApp::new().await;
    let owner = mk_user(&app, "owner@x.com").await;
    let stranger = mk_user(&app, "s@x.com").await;
    let dsid = ds("a");
    let (_, grant) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/devservers/{dsid}/grants"),
            Some(json!({"grantee_email": "late@x.com"})),
        )
        .await;
    let grant_id = grant["id"].as_str().unwrap().to_string();
    // The account exists, but no sign-in has claimed the grant yet.
    let late = mk_user(&app, "late@x.com").await;
    let access = |caller: &str| format!("/v1/users/{owner}/devservers/{dsid}/access?as={caller}");
    let refusal = app.req(Method::GET, &access(&stranger), None).await;
    assert_eq!(refusal.0, StatusCode::NOT_FOUND);

    assert_eq!(
        app.req(Method::GET, &access(&late), None).await,
        refusal,
        "a grant not yet accepted"
    );

    let (_, v) = app
        .req(
            Method::POST,
            &format!("/v1/users/{late}/grants/claim"),
            Some(json!({"emails": ["late@x.com"]})),
        )
        .await;
    assert_eq!(v["claimed"], 1);
    let (s, v) = app.req(Method::GET, &access(&late), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["access"], true);

    let (s, _) = app
        .req(
            Method::DELETE,
            &format!("/v1/users/{owner}/grants/{grant_id}"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::ACCEPTED);
    assert_eq!(
        app.req(Method::GET, &access(&late), None).await,
        refusal,
        "a revoked grant"
    );

    app.cleanup().await;
}

#[tokio::test]
async fn list_owned_and_incoming() {
    let app = TestApp::new().await;
    let owner = mk_user(&app, "owner@x.com").await;
    let alice = mk_user(&app, "alice@x.com").await;
    let ds_a = ds("a");
    let ds_b = ds("b");

    app.req(
        Method::POST,
        &format!("/v1/users/{owner}/devservers/{ds_a}/grants"),
        Some(json!({"grantee_email": "alice@x.com"})),
    )
    .await;
    app.req(
        Method::POST,
        &format!("/v1/users/{owner}/devservers/{ds_a}/grants"),
        Some(json!({"grantee_email": "ghost@x.com"})),
    )
    .await;
    app.req(
        Method::POST,
        &format!("/v1/users/{owner}/devservers/{ds_b}/grants"),
        Some(json!({"grantee_email": "alice@x.com"})),
    )
    .await;

    let (s, v) = app
        .req(
            Method::GET,
            &format!("/v1/users/{owner}/grants/owned"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let arr = v.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    assert!(arr.iter().all(|row| row["owner_user_id"] == owner));
    // Ordered by devserver_id, so ds_a ("aaaa...") precedes ds_b.
    assert_eq!(arr[0]["devserver_id"], ds_a);
    assert_eq!(arr[0]["grant_count"], 2);
    assert_eq!(arr[1]["devserver_id"], ds_b);
    assert_eq!(arr[1]["grant_count"], 1);

    let (s, v) = app
        .req(
            Method::GET,
            &format!("/v1/users/{alice}/grants/incoming"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let arr = v.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    // Both rows show this owner and carry a devserver_id + label.
    for row in arr {
        assert_eq!(row["owner_user_id"], owner);
        assert!(row["devserver_id"].is_string());
        assert!(row["label"].is_string());
        assert!(row["accepted_at"].is_string());
    }

    app.cleanup().await;
}

#[tokio::test]
async fn pending_user_delete_preserves_grants_until_settlement() {
    let app = TestApp::new().await;
    let owner = mk_user(&app, "owner@x.com").await;
    let alice = mk_user(&app, "alice@x.com").await;
    let dsid = ds("a");

    app.req(
        Method::POST,
        &format!("/v1/users/{owner}/devservers/{dsid}/grants"),
        Some(json!({"grantee_email": "alice@x.com"})),
    )
    .await;

    // The owner and dependent grants stay durable until the outbox confirms
    // the second data-plane cut.
    let (status, _) = app
        .req(Method::DELETE, &format!("/v1/users/{owner}"), None)
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (_, v) = app
        .req(
            Method::GET,
            &format!("/v1/users/{alice}/grants/incoming"),
            None,
        )
        .await;
    assert_eq!(v.as_array().unwrap().len(), 1);

    app.cleanup().await;
}

// ---------------------------------------------------------------------------
// devservers (first-class entity)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn devserver_create_idempotent() {
    let app = TestApp::new().await;
    let owner = mk_user(&app, "owner@x.com").await;
    let dsid = ds("a");
    let upper = "A".repeat(64); // same id, uppercase: normalizes to dsid

    let (s, v1) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/devservers"),
            Some(json!({"devserver_id": dsid, "label": "laptop"})),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(v1["devserver_id"], dsid);
    assert_eq!(v1["label"], "laptop");

    let (s, v2) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/devservers"),
            Some(json!({"devserver_id": upper})),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "re-create returns 200, not 201");
    assert_eq!(v1["id"], v2["id"], "same row");
    assert_eq!(
        v2["label"], "laptop",
        "blank label leaves the name untouched"
    );

    app.cleanup().await;
}

/// The row's transaction-id stamp. Postgres writes a fresh tuple
/// version on every UPDATE, even one that assigns a column to itself,
/// so an unchanged `xmin` is proof that a request performed no row
/// write.
async fn row_version(app: &TestApp, owner: &str, devserver_id: &str) -> String {
    sqlx::query_scalar::<_, String>(
        "SELECT xmin::text FROM devservers WHERE owner_user_id = $1 AND devserver_id = $2",
    )
    .bind(Uuid::parse_str(owner).unwrap())
    .bind(devserver_id)
    .fetch_one(&app.pool)
    .await
    .expect("devserver row")
}

#[tokio::test]
async fn devserver_create_with_a_blank_label_performs_no_row_write() {
    // A live tunnel revalidates on every lease refresh, about once a
    // minute, and each validate ensures this row with no label. The
    // conflict path must therefore cost nothing: assigning the label
    // to itself would churn a dead tuple per minute per devserver.
    let app = TestApp::new().await;
    let owner = mk_user(&app, "owner@x.com").await;
    let dsid = ds("a");

    let (s, _) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/devservers"),
            Some(json!({"devserver_id": dsid, "label": "laptop"})),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    let before = row_version(&app, &owner, &dsid).await;

    let (s, v) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/devservers"),
            Some(json!({"devserver_id": dsid, "label": ""})),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["label"], "laptop", "a blank label never blanks a name");
    assert_eq!(
        row_version(&app, &owner, &dsid).await,
        before,
        "the blank-label conflict path rewrote the row"
    );

    // A named create still writes: the pin above measures a skipped
    // write, not a blind spot in `xmin`.
    let (s, v) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/devservers"),
            Some(json!({"devserver_id": dsid, "label": "desk"})),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["label"], "desk");
    assert_ne!(row_version(&app, &owner, &dsid).await, before);

    app.cleanup().await;
}

#[tokio::test]
async fn devserver_create_with_a_blank_label_inserts_a_label_less_row() {
    // The row a nameless dial gets must be the one the grant-create
    // bootstrap already inserts: present, and labelled with the empty
    // string rather than a deduped placeholder.
    let app = TestApp::new().await;
    let owner = mk_user(&app, "owner@x.com").await;
    let dsid = ds("a");

    let (s, v) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/devservers"),
            Some(json!({"devserver_id": dsid, "label": ""})),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(v["devserver_id"], dsid);
    assert_eq!(v["label"], "");

    let (s, v) = app
        .req(Method::GET, &format!("/v1/users/{owner}/devservers"), None)
        .await;
    assert_eq!(s, StatusCode::OK);
    let rows = v.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["label"], "");

    app.cleanup().await;
}

#[tokio::test]
async fn devserver_access_for_the_owner_survives_registry_changes() {
    // Registry creation and sweeping must not interrupt owner access.
    let app = TestApp::new().await;
    let owner = mk_user(&app, "owner@x.com").await;
    let dsid = ds("a");
    let access = format!("/v1/users/{owner}/devservers/{dsid}/access?as={owner}");

    let (s, _) = app.req(Method::GET, &access, None).await;
    assert_eq!(s, StatusCode::OK, "owner access precedes registry creation");

    let (s, _) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/devservers"),
            Some(json!({"devserver_id": dsid, "label": ""})),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);

    let (s, v) = app.req(Method::GET, &access, None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["access"], true);

    sqlx::query("DELETE FROM devservers WHERE owner_user_id = $1")
        .bind(owner.parse::<Uuid>().unwrap())
        .execute(&app.pool)
        .await
        .unwrap();
    assert_eq!(app.req(Method::GET, &access, None).await.0, StatusCode::OK);

    app.cleanup().await;
}

#[tokio::test]
async fn devserver_create_validates_id() {
    let app = TestApp::new().await;
    let owner = mk_user(&app, "owner@x.com").await;

    let too_short = "a".repeat(63);
    let too_long = "a".repeat(65);
    let non_hex = "g".repeat(64);
    for bad in ["", "Has Space", &too_short, &too_long, &non_hex] {
        let (s, _) = app
            .req(
                Method::POST,
                &format!("/v1/users/{owner}/devservers"),
                Some(json!({"devserver_id": bad})),
            )
            .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "should reject {bad:?}");
    }
    app.cleanup().await;
}

#[tokio::test]
async fn devserver_label_dedups_within_owner_only() {
    let app = TestApp::new().await;
    let owner = mk_user(&app, "owner@x.com").await;
    let other = mk_user(&app, "other@x.com").await;
    let ds_a = ds("a");
    let ds_b = ds("b");
    let ds_c = ds("c");

    // First taker keeps the label.
    let (s, v) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/devservers"),
            Some(json!({"devserver_id": ds_a, "label": "laptop"})),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(v["label"], "laptop");

    // A second devserver of the SAME owner announcing the same label
    // gets the -2 suffix; a third gets -3.
    let (s, v) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/devservers"),
            Some(json!({"devserver_id": ds_b, "label": "laptop"})),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(v["label"], "laptop-2");
    let (s, v) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/devservers"),
            Some(json!({"devserver_id": ds_c, "label": "laptop"})),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(v["label"], "laptop-3");

    // Re-announcing the label a row already holds is idempotent: the
    // row's own label is excluded from the taken set (no suffix creep
    // on reconnect).
    let (s, v) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/devservers"),
            Some(json!({"devserver_id": ds_b, "label": "laptop-2"})),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["label"], "laptop-2");
    // Same for the plain name on the first row.
    let (s, v) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/devservers"),
            Some(json!({"devserver_id": ds_a, "label": "laptop"})),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["label"], "laptop");

    // The dedup is owner-scoped: another owner takes "laptop" untouched.
    let (s, v) = app
        .req(
            Method::POST,
            &format!("/v1/users/{other}/devservers"),
            Some(json!({"devserver_id": ds_a, "label": "laptop"})),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(v["label"], "laptop");

    app.cleanup().await;
}

#[tokio::test]
async fn devserver_label_dedup_serializes_concurrent_first_dials() {
    let app = TestApp::new().await;
    let owner = mk_user(&app, "owner@x.com").await;

    // Three first dials race the same label for one owner. The
    // per-owner advisory lock serializes the dedup-then-upsert, so
    // the labels come out {laptop, laptop-2, laptop-3} in some order
    // -- never two rows holding the same name.
    let mk = |dsid: String| {
        let app = &app;
        let owner = &owner;
        async move {
            app.req(
                Method::POST,
                &format!("/v1/users/{owner}/devservers"),
                Some(json!({"devserver_id": dsid, "label": "laptop"})),
            )
            .await
        }
    };
    let ((sa, va), (sb, vb), (sc, vc)) = tokio::join!(mk(ds("a")), mk(ds("b")), mk(ds("c")));
    for s in [sa, sb, sc] {
        assert_eq!(s, StatusCode::CREATED);
    }
    let mut labels: Vec<String> = [&va, &vb, &vc]
        .iter()
        .map(|v| v["label"].as_str().unwrap().to_string())
        .collect();
    labels.sort();
    assert_eq!(labels, ["laptop", "laptop-2", "laptop-3"]);

    app.cleanup().await;
}

#[tokio::test]
async fn devserver_delete_refuses_to_cascade_grants() {
    let app = TestApp::new().await;
    let owner = mk_user(&app, "owner@x.com").await;
    mk_user(&app, "alice@x.com").await;
    let ds_a = ds("a");
    let ds_b = ds("b");

    app.req(
        Method::POST,
        &format!("/v1/users/{owner}/devservers"),
        Some(json!({"devserver_id": ds_a})),
    )
    .await;
    let (_, grant) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/devservers/{ds_a}/grants"),
            Some(json!({"grantee_email": "alice@x.com"})),
        )
        .await;
    app.req(
        Method::POST,
        &format!("/v1/users/{owner}/devservers"),
        Some(json!({"devserver_id": ds_b})),
    )
    .await;

    let (s, v) = app
        .req(Method::GET, &format!("/v1/users/{owner}/devservers"), None)
        .await;
    assert_eq!(s, StatusCode::OK);
    let arr = v.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["devserver_id"], ds_a);
    assert_eq!(arr[1]["devserver_id"], ds_b);

    let (s, _) = app
        .req(
            Method::DELETE,
            &format!("/v1/users/{owner}/devservers/{ds_a}"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT);

    // Neither the registry row nor its grant was cascaded.
    let (_, v) = app
        .req(Method::GET, &format!("/v1/users/{owner}/devservers"), None)
        .await;
    assert_eq!(v.as_array().unwrap().len(), 2);

    let (_, v) = app
        .req(
            Method::GET,
            &format!("/v1/users/{owner}/devservers/{ds_a}/grants"),
            None,
        )
        .await;
    assert_eq!(v.as_array().unwrap().len(), 1);

    // Explicit grant revocation is the only safe route to deletion.
    let grant_id = grant["id"].as_str().unwrap();
    let (s, _) = app
        .req(
            Method::DELETE,
            &format!("/v1/users/{owner}/grants/{grant_id}"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::ACCEPTED);
    let (s, _) = app
        .req(
            Method::DELETE,
            &format!("/v1/users/{owner}/devservers/{ds_a}"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::NO_CONTENT);

    app.cleanup().await;
}

#[tokio::test]
async fn owned_includes_grantless() {
    // A brand-new devserver with zero grants must still appear in
    // /grants/owned with grant_count = 0 so the dashboard can render it.
    let app = TestApp::new().await;
    let owner = mk_user(&app, "owner@x.com").await;
    let dsid = ds("a");

    app.req(
        Method::POST,
        &format!("/v1/users/{owner}/devservers"),
        Some(json!({"devserver_id": dsid, "label": "desktop"})),
    )
    .await;

    let (s, v) = app
        .req(
            Method::GET,
            &format!("/v1/users/{owner}/grants/owned"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let arr = v.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["devserver_id"], dsid);
    assert_eq!(arr[0]["label"], "desktop");
    assert_eq!(arr[0]["grant_count"], 0);

    app.cleanup().await;
}

#[tokio::test]
async fn grant_create_autocreates_devserver() {
    // POST /v1/users/{o}/devservers/{d}/grants must work even if the
    // owner has not POSTed the devserver first: the grant handler
    // upserts the devservers row in the same transaction, so a caller
    // that pre-seeds a grant before the devserver registers still
    // produces a valid graph and the FK never fires.
    let app = TestApp::new().await;
    let owner = mk_user(&app, "owner@x.com").await;
    mk_user(&app, "alice@x.com").await;
    let dsid = ds("c");

    let (s, _) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/devservers/{dsid}/grants"),
            Some(json!({"grantee_email": "alice@x.com"})),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);

    let (_, v) = app
        .req(Method::GET, &format!("/v1/users/{owner}/devservers"), None)
        .await;
    let arr = v.as_array().unwrap();
    assert!(arr.iter().any(|r| r["devserver_id"] == dsid));

    app.cleanup().await;
}

// ---------------------------------------------------------------------------
// feature_flags
// ---------------------------------------------------------------------------

#[tokio::test]
async fn flags_seeded_oauth_login_and_share_workspaces() {
    let app = TestApp::new().await;
    let (s, v) = app.admin(Method::GET, "/v1/admin/flags", None).await;
    assert_eq!(s, StatusCode::OK);
    let arr = v.as_array().unwrap();
    let keys: Vec<&str> = arr.iter().map(|r| r["key"].as_str().unwrap()).collect();
    assert!(keys.contains(&"oauth_login"));
    assert!(keys.contains(&"share_workspaces"));
    for r in arr {
        if r["key"] == "oauth_login" || r["key"] == "share_workspaces" {
            assert_eq!(r["default_enabled"], false);
        }
    }
    app.cleanup().await;
}

#[tokio::test]
async fn flag_upsert_then_delete() {
    let app = TestApp::new().await;
    let (s, v) = app
        .admin(
            Method::POST,
            "/v1/admin/flags",
            Some(json!({
                "key": "experimental",
                "description": "internal canary",
                "default_enabled": true,
            })),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["default_enabled"], true);
    // Re-upsert flips default.
    let (_, v) = app
        .admin(
            Method::POST,
            "/v1/admin/flags",
            Some(json!({
                "key": "experimental",
                "default_enabled": false,
            })),
        )
        .await;
    assert_eq!(v["default_enabled"], false);
    assert_eq!(
        v["description"], "internal canary",
        "preserved on partial upsert"
    );

    let (s, _) = app
        .admin(Method::DELETE, "/v1/admin/flags/experimental", None)
        .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = app
        .admin(Method::DELETE, "/v1/admin/flags/experimental", None)
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    app.cleanup().await;
}

#[tokio::test]
async fn flag_override_resolution() {
    let app = TestApp::new().await;
    let alice = mk_user(&app, "alice@x.com").await;
    let bob = mk_user(&app, "bob@x.com").await;

    // oauth_login is seeded default=false. Resolve for alice -> false.
    let (s, v) = app
        .req(Method::GET, &format!("/v1/users/{alice}/flags"), None)
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["oauth_login"], false);

    // Grant oauth_login to alice via override.
    let (s, _) = app
        .admin(
            Method::POST,
            "/v1/admin/flags/oauth_login/overrides",
            Some(json!({"user_id": alice, "enabled": true})),
        )
        .await;
    assert_eq!(s, StatusCode::OK);

    let (_, v) = app
        .req(Method::GET, &format!("/v1/users/{alice}/flags"), None)
        .await;
    assert_eq!(v["oauth_login"], true);

    // Bob still defaults to false.
    let (_, v) = app
        .req(Method::GET, &format!("/v1/users/{bob}/flags"), None)
        .await;
    assert_eq!(v["oauth_login"], false);

    // Revoke alice's override; resolution falls back to default.
    let (s, _) = app
        .admin(
            Method::DELETE,
            &format!("/v1/admin/flags/oauth_login/overrides/{alice}"),
            None,
        )
        .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (_, v) = app
        .req(Method::GET, &format!("/v1/users/{alice}/flags"), None)
        .await;
    assert_eq!(v["oauth_login"], false);
    app.cleanup().await;
}

#[tokio::test]
async fn flag_override_idempotent_and_lists() {
    let app = TestApp::new().await;
    let alice = mk_user(&app, "alice@x.com").await;

    app.admin(
        Method::POST,
        "/v1/admin/flags/share_workspaces/overrides",
        Some(json!({"user_id": alice, "enabled": true})),
    )
    .await;
    app.admin(
        Method::POST,
        "/v1/admin/flags/share_workspaces/overrides",
        Some(json!({"user_id": alice, "enabled": false})),
    )
    .await;
    let (s, v) = app
        .admin(
            Method::GET,
            "/v1/admin/flags/share_workspaces/overrides",
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let arr = v.as_array().unwrap();
    assert_eq!(arr.len(), 1, "upsert collapses to one row");
    assert_eq!(arr[0]["enabled"], false);
    app.cleanup().await;
}

#[tokio::test]
async fn flag_override_on_unknown_flag_or_user_is_404() {
    let app = TestApp::new().await;
    let alice = mk_user(&app, "alice@x.com").await;
    let ghost = Uuid::new_v4();

    let (s, _) = app
        .admin(
            Method::POST,
            "/v1/admin/flags/nope/overrides",
            Some(json!({"user_id": alice, "enabled": true})),
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    let (s, _) = app
        .admin(
            Method::POST,
            "/v1/admin/flags/oauth_login/overrides",
            Some(json!({"user_id": ghost, "enabled": true})),
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    app.cleanup().await;
}

#[tokio::test]
async fn flag_delete_cascades_overrides() {
    let app = TestApp::new().await;
    let alice = mk_user(&app, "alice@x.com").await;
    // Make a throwaway flag we can delete (seeded ones stick around).
    app.admin(
        Method::POST,
        "/v1/admin/flags",
        Some(json!({"key": "tmp", "default_enabled": false})),
    )
    .await;
    app.admin(
        Method::POST,
        "/v1/admin/flags/tmp/overrides",
        Some(json!({"user_id": alice, "enabled": true})),
    )
    .await;
    app.admin(Method::DELETE, "/v1/admin/flags/tmp", None).await;
    let (_, v) = app
        .req(Method::GET, &format!("/v1/users/{alice}/flags"), None)
        .await;
    assert!(v.get("tmp").is_none(), "tmp flag is gone");
    app.cleanup().await;
}

// ---------------------------------------------------------------------------
// devserver registry sweeper
// ---------------------------------------------------------------------------

const RETENTION: std::time::Duration = std::time::Duration::from_secs(15 * 60);

async fn username_of(app: &TestApp, user_id: &str) -> String {
    sqlx::query_scalar("SELECT username FROM users WHERE id = $1")
        .bind(Uuid::parse_str(user_id).unwrap())
        .fetch_one(&app.pool)
        .await
        .expect("user has a username")
}

async fn seed_devserver(app: &TestApp, owner_id: &str, dsid: &str) {
    sqlx::query("INSERT INTO devservers (owner_user_id, devserver_id) VALUES ($1, $2)")
        .bind(Uuid::parse_str(owner_id).unwrap())
        .bind(dsid)
        .execute(&app.pool)
        .await
        .expect("seed devserver row");
}

/// Backdate a row's liveness evidence: `created_min` minutes ago for
/// created_at, and last_seen_at = `seen_min` minutes ago (None keeps
/// it NULL, the never-marked state).
async fn backdate_devserver(app: &TestApp, dsid: &str, created_min: f64, seen_min: Option<f64>) {
    // make_interval's only double-precision named arg is secs.
    sqlx::query(
        "UPDATE devservers SET \
             created_at = now() - make_interval(secs => $2 * 60.0), \
             last_seen_at = CASE WHEN $3::double precision IS NULL THEN NULL \
                                 ELSE now() - make_interval(secs => $3 * 60.0) END \
         WHERE devserver_id = $1",
    )
    .bind(dsid)
    .bind(created_min)
    .bind(seen_min)
    .execute(&app.pool)
    .await
    .expect("backdate devserver row");
}

async fn devserver_ids(app: &TestApp) -> Vec<String> {
    sqlx::query_scalar("SELECT devserver_id FROM devservers ORDER BY devserver_id")
        .fetch_all(&app.pool)
        .await
        .expect("list devserver rows")
}

async fn grant_count(app: &TestApp, dsid: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM devserver_grants WHERE devserver_id = $1")
        .bind(dsid)
        .fetch_one(&app.pool)
        .await
        .expect("count grants")
}

#[tokio::test]
async fn sweep_preserves_shared_rows_and_marks_live_ones() {
    let app = TestApp::new().await;
    let owner = mk_user(&app, "owner@x.com").await;
    mk_user(&app, "friend@x.com").await;
    let stale = ds("a");
    let live = ds("b");

    // A stale row carrying a grant remains until the grant has completed its
    // exact-revocation path; the sweeper must never cascade authorization.
    let (s, _) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/devservers/{stale}/grants"),
            Some(json!({"grantee_email": "friend@x.com"})),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED);
    seed_devserver(&app, &owner, &live).await;

    // Both rows are older than the retention and never marked; only
    // the live one appears in the snapshot.
    backdate_devserver(&app, &stale, 30.0, None).await;
    backdate_devserver(&app, &live, 30.0, None).await;

    let snapshot = vec![(owner.parse().unwrap(), live.clone())];
    let stats = profile::sweeper::sweep_once(&app.pool, &snapshot, RETENTION)
        .await
        .expect("sweep runs");
    assert_eq!(stats.marked, 1, "the live row is stamped");
    assert_eq!(stats.deleted, 0, "the shared stale row is preserved");

    assert_eq!(devserver_ids(&app).await, vec![stale.clone(), live.clone()]);
    assert_eq!(
        grant_count(&app, &stale).await,
        1,
        "shared authorization remains explicit"
    );
    let seen: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT last_seen_at FROM devservers WHERE devserver_id = $1")
            .bind(&live)
            .fetch_one(&app.pool)
            .await
            .expect("live row remains");
    let seen = seen.expect("mark stamped last_seen_at");
    assert!(chrono::Utc::now() - seen < chrono::Duration::seconds(60));

    app.cleanup().await;
}

#[tokio::test]
async fn sweep_evaluates_the_longest_accepted_retention_but_not_an_unbounded_one() {
    let app = TestApp::new().await;
    let owner = mk_user(&app, "owner@x.com").await;
    let row = ds("a");
    seed_devserver(&app, &owner, &row).await;
    backdate_devserver(&app, &row, 40.0, Some(30.0)).await;

    let stats = profile::sweeper::sweep_once(&app.pool, &[], profile::sweeper::MAX_RETENTION)
        .await
        .expect("the longest accepted retention is in timestamp range");
    assert_eq!(stats.deleted, 0);
    assert_eq!(devserver_ids(&app).await, vec![row.clone()]);

    // Past the bound the query itself fails: the largest whole-minute
    // duration a u64 holds is far outside the interval and timestamp range,
    // which is why config rejects it at startup instead of here every tick.
    let beyond = std::time::Duration::from_secs(u64::MAX / 60 * 60);
    let error = profile::sweeper::sweep_once(&app.pool, &[], beyond)
        .await
        .expect_err("a retention past the bound fails the sweep")
        .to_string();
    assert!(error.contains("out of range"), "{error}");

    app.cleanup().await;
}

#[tokio::test]
async fn sweep_spares_young_rows_whether_marked_or_never_seen() {
    let app = TestApp::new().await;
    let owner = mk_user(&app, "owner@x.com").await;
    let never_seen_young = ds("c");
    let seen_recently = ds("d");
    let seen_long_ago = ds("e");
    for dsid in [&never_seen_young, &seen_recently, &seen_long_ago] {
        seed_devserver(&app, &owner, dsid).await;
    }
    // Freshly registered, never dialed: COALESCE falls back to
    // created_at, which is inside the retention.
    backdate_devserver(&app, &never_seen_young, 5.0, None).await;
    // Offline but recently seen: inside the retention.
    backdate_devserver(&app, &seen_recently, 30.0, Some(5.0)).await;
    // Offline past the retention: the one that goes.
    backdate_devserver(&app, &seen_long_ago, 40.0, Some(30.0)).await;

    // Nothing is live; an empty snapshot is a valid successful fetch.
    let stats = profile::sweeper::sweep_once(&app.pool, &[], RETENTION)
        .await
        .expect("sweep runs");
    assert_eq!(stats.marked, 0);
    assert_eq!(stats.deleted, 1);
    assert_eq!(
        devserver_ids(&app).await,
        vec![never_seen_young.clone(), seen_recently.clone()],
    );

    app.cleanup().await;
}

#[tokio::test]
async fn sweep_is_idempotent_across_ticks() {
    let app = TestApp::new().await;
    let owner = mk_user(&app, "owner@x.com").await;
    let stale = ds("a");
    let live = ds("b");
    seed_devserver(&app, &owner, &stale).await;
    seed_devserver(&app, &owner, &live).await;
    backdate_devserver(&app, &stale, 30.0, None).await;
    backdate_devserver(&app, &live, 30.0, None).await;

    let snapshot = vec![(owner.parse().unwrap(), live.clone())];
    let first = profile::sweeper::sweep_once(&app.pool, &snapshot, RETENTION)
        .await
        .expect("first sweep");
    assert_eq!((first.marked, first.deleted), (1, 1));

    // Same snapshot again: the live row re-marks, nothing new dies.
    let second = profile::sweeper::sweep_once(&app.pool, &snapshot, RETENTION)
        .await
        .expect("second sweep");
    assert_eq!((second.marked, second.deleted), (1, 0));
    assert_eq!(devserver_ids(&app).await, vec![live.clone()]);

    // A snapshot naming a user with no rows marks nothing and is
    // harmless (the proxy can know tunnels profile has no row for).
    let stranger = vec![(Uuid::new_v4(), ds("f"))];
    let third = profile::sweeper::sweep_once(&app.pool, &stranger, RETENTION)
        .await
        .expect("third sweep");
    assert_eq!(third.marked, 0);

    app.cleanup().await;
}

#[tokio::test]
async fn sweep_owner_uuid_survives_username_rename_and_reclaim() {
    let app = TestApp::new().await;
    let owner = mk_user(&app, "owner@x.com").await;
    let reclaimer = mk_user(&app, "reclaimer@x.com").await;
    let old_username = username_of(&app, &owner).await;

    let (status, _) = app
        .req(
            Method::PATCH,
            &format!("/v1/users/{owner}/username"),
            Some(json!({"username": "renamed-owner"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = app
        .req(
            Method::PATCH,
            &format!("/v1/users/{reclaimer}/username"),
            Some(json!({"username": old_username})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "retired handle can be reclaimed");

    // Both accounts have the same devserver identifier. Only the immutable
    // UUID in the live snapshot decides which row is marked and retained.
    let devserver_id = ds("a");
    seed_devserver(&app, &owner, &devserver_id).await;
    seed_devserver(&app, &reclaimer, &devserver_id).await;
    backdate_devserver(&app, &devserver_id, 30.0, None).await;

    let snapshot = vec![(owner.parse().unwrap(), devserver_id.clone())];
    let stats = profile::sweeper::sweep_once(&app.pool, &snapshot, RETENTION)
        .await
        .expect("sweep runs");
    assert_eq!((stats.marked, stats.deleted), (1, 1));

    let survivors: Vec<Uuid> =
        sqlx::query_scalar("SELECT owner_user_id FROM devservers WHERE devserver_id = $1")
            .bind(&devserver_id)
            .fetch_all(&app.pool)
            .await
            .expect("list surviving owners");
    assert_eq!(survivors, vec![owner.parse::<Uuid>().unwrap()]);

    app.cleanup().await;
}

#[tokio::test]
async fn revocation_reservation_has_no_precommit_settlement_clock() {
    let app = TestApp::new().await;
    let user_id: Uuid = mk_user(&app, "restart@x.com").await.parse().unwrap();
    let job = profile::revocation::RevocationJob::Subject(user_id);
    let mut tx = app.pool.begin().await.unwrap();
    profile::revocation::reserve_tx(&mut tx, &job)
        .await
        .expect("transactional reservation");
    let (phase, first_cut, settle, deadline): RevocationScheduleRow = sqlx::query_as(
        "SELECT phase, first_cut_confirmed_at, settle_not_before, deadline \
         FROM control_revocation_jobs WHERE job_key = $1",
    )
    .bind(format!("subject:{user_id}"))
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(phase, "pending_first_cut");
    assert!(first_cut.is_none());
    assert!(settle.is_none());
    assert!(deadline.is_none());
    tx.commit().await.unwrap();
    app.cleanup().await;
}

#[tokio::test]
async fn admin_delete_atomically_persists_dominant_outbox_job() {
    let app = TestApp::new().await;
    let user_id = mk_user(&app, "delete@x.com").await;
    let (status, _) = app
        .req(Method::DELETE, &format!("/v1/users/{user_id}"), None)
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);

    let (blocked, kind, phase, settle): (
        bool,
        String,
        String,
        Option<chrono::DateTime<chrono::Utc>>,
    ) = sqlx::query_as(
        "SELECT u.blocked_at IS NOT NULL, j.kind, j.phase, j.settle_not_before \
         FROM users u JOIN control_revocation_jobs j ON j.subject_user_id = u.id \
         WHERE u.id = $1",
    )
    .bind(user_id.parse::<Uuid>().unwrap())
    .fetch_one(&app.pool)
    .await
    .expect("denial and outbox commit together");
    assert!(blocked);
    assert_eq!(kind, "account_delete");
    assert_eq!(phase, "pending_first_cut");
    assert!(settle.is_none());

    let (status, _) = app
        .admin(
            Method::POST,
            &format!("/v1/admin/users/{user_id}/unblock"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let blocked: bool =
        sqlx::query_scalar("SELECT blocked_at IS NOT NULL FROM users WHERE id = $1")
            .bind(user_id.parse::<Uuid>().unwrap())
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert!(blocked, "pending deletion cannot reopen authorization");
    app.cleanup().await;
}

#[tokio::test]
async fn admin_delete_finalizes_only_after_confirmed_settlement() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let control = axum::Router::new()
        .route(
            "/admin/v1/owners/{owner_id}/tunnels/kill",
            axum::routing::post(|| async { axum::Json(json!({"killed": 0})) }),
        )
        .route(
            "/admin/v1/sessions/revoke",
            axum::routing::post(|| async {
                axum::Json(json!({
                    "revoked": 0,
                    "proxies_confirmed": 1,
                    "proxies_expected": 1
                }))
            }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, control).await.unwrap() });
    let control_url = format!("http://{addr}");
    let app = TestApp::new().await;
    let user_id: Uuid = mk_user(&app, "finalize@x.com").await.parse().unwrap();
    app.req(
        Method::POST,
        &format!("/v1/users/{user_id}/identities"),
        Some(json!({"provider": "google", "provider_subject": "finalize-sub"})),
    )
    .await;

    let (status, _) = app
        .req(Method::DELETE, &format!("/v1/users/{user_id}"), None)
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let users: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(
        users, 1,
        "the first cut must not delete durable identity state"
    );

    let client = gateway_common::devserver_control_client::DevserverControlClient::new(
        control_url.parse().unwrap(),
        "test-profile-admin-token".into(),
    )
    .unwrap();
    // The first successful post-commit cut only starts the quiet window.
    profile::revocation::process_once(&app.pool, &client)
        .await
        .unwrap();
    let (phase, settle): (String, chrono::DateTime<chrono::Utc>) = sqlx::query_as(
        "SELECT phase, settle_not_before FROM control_revocation_jobs WHERE job_key = $1",
    )
    .bind(format!("subject:{user_id}"))
    .fetch_one(&app.pool)
    .await
    .unwrap();
    assert_eq!(phase, "settling");
    assert!(settle >= chrono::Utc::now() + chrono::Duration::seconds(39));
    let users: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(users, 1);

    sqlx::query(
        "UPDATE control_revocation_jobs SET \
           settle_not_before = now() - interval '1 second', next_attempt_at = now() \
         WHERE job_key = $1",
    )
    .bind(format!("subject:{user_id}"))
    .execute(&app.pool)
    .await
    .unwrap();
    for _ in 0..10 {
        profile::revocation::process_once(&app.pool, &client)
            .await
            .unwrap();
        let users: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_one(&app.pool)
            .await
            .unwrap();
        if users == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let users: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    let identities: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM identities WHERE user_id = $1")
        .bind(user_id)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(users, 0, "confirmed second cut finalizes the account");
    assert_eq!(identities, 0, "finalization applies dependent-row cascades");

    app.cleanup().await;
    server.abort();
}

#[tokio::test]
async fn exhausted_account_delete_rearms_and_finalizes_after_recovery() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let healthy = Arc::new(AtomicBool::new(false));
    let control_health = healthy.clone();
    let control = Router::new().fallback(move || {
        let healthy = control_health.clone();
        async move {
            let status = if healthy.load(Ordering::SeqCst) {
                StatusCode::OK
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            };
            (
                status,
                axum::Json(json!({
                    "killed": 0,
                    "revoked": 0,
                    "proxies_confirmed": 1,
                    "proxies_expected": 1,
                })),
            )
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let control_url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, control).await.unwrap() });
    let app = TestApp::new().await;
    let uid: Uuid = mk_user(&app, "exhausted-delete@x.com")
        .await
        .parse()
        .unwrap();
    let token = insert_api_token(&app.pool, uid, "desktop").await;
    let (status, _) = app
        .req(Method::DELETE, &format!("/v1/users/{uid}"), None)
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);

    let key = format!("subject:{uid}");
    let generation: i64 = sqlx::query_scalar(
        "UPDATE control_revocation_jobs SET phase = 'settling', \
         first_cut_confirmed_at = now() - interval '2 minutes', \
         settle_not_before = now() - interval '1 minute', \
         deadline = now() - interval '1 second', next_attempt_at = now(), attempts = 7 \
         WHERE job_key = $1 RETURNING generation",
    )
    .bind(&key)
    .fetch_one(&app.pool)
    .await
    .unwrap();
    let client = gateway_common::devserver_control_client::DevserverControlClient::new(
        control_url.parse().unwrap(),
        "test-profile-admin-token".into(),
    )
    .unwrap();
    profile::revocation::process_once(&app.pool, &client)
        .await
        .unwrap();

    let row: Option<(String, i32, i64, bool)> = sqlx::query_as(
        "SELECT phase, attempts, generation, \
         kind = 'account_delete' AND deadline IS NULL \
         AND first_cut_confirmed_at IS NULL AND settle_not_before IS NULL \
         AND next_attempt_at = updated_at + interval '60 seconds' \
         FROM control_revocation_jobs WHERE job_key = $1",
    )
    .bind(&key)
    .fetch_optional(&app.pool)
    .await
    .unwrap();
    let audits: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM auth_audit WHERE user_id = $1 AND action = 'session_revoke_failed'",
    )
    .bind(uid)
    .fetch_one(&app.pool)
    .await
    .unwrap();
    let (unblock, _) = app
        .admin(
            Method::POST,
            &format!("/v1/admin/users/{uid}/unblock"),
            None,
        )
        .await;
    eprintln!("after exhaustion: job={row:?}, exhaustion_audits={audits}, unblock={unblock}");
    assert_eq!(audits, 1);
    assert_eq!(unblock, StatusCode::CONFLICT);
    assert_eq!(
        row,
        Some(("pending_first_cut".into(), 0, generation + 1, true))
    );
    let blocked: bool =
        sqlx::query_scalar("SELECT blocked_at IS NOT NULL FROM users WHERE id = $1")
            .bind(uid)
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert!(blocked);
    assert_eq!(
        profile::revocation::process_once(&app.pool, &client)
            .await
            .unwrap(),
        0
    );
    let audits: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM auth_audit WHERE user_id = $1 AND action = 'session_revoke_failed'",
    )
    .bind(uid)
    .fetch_one(&app.pool)
    .await
    .unwrap();
    assert_eq!(audits, 1, "the re-armed job waits without auditing again");

    healthy.store(true, Ordering::SeqCst);
    sqlx::query("UPDATE control_revocation_jobs SET next_attempt_at = now() WHERE job_key = $1")
        .bind(&key)
        .execute(&app.pool)
        .await
        .unwrap();
    profile::revocation::process_once(&app.pool, &client)
        .await
        .unwrap();
    let (phase, first_cut, settle, deadline): RevocationScheduleRow = sqlx::query_as(
        "SELECT phase, first_cut_confirmed_at, settle_not_before, deadline \
         FROM control_revocation_jobs WHERE job_key = $1",
    )
    .bind(&key)
    .fetch_one(&app.pool)
    .await
    .unwrap();
    assert_eq!(phase, "settling");
    assert_eq!(
        settle.unwrap() - first_cut.unwrap(),
        chrono::Duration::seconds(40)
    );
    assert!(deadline.unwrap() > first_cut.unwrap());
    assert_eq!(
        app.req(Method::GET, &format!("/v1/users/{uid}"), None)
            .await
            .0,
        StatusCode::OK
    );

    sqlx::query(
        "UPDATE control_revocation_jobs SET settle_not_before = now() - interval '1 second', \
         next_attempt_at = now() WHERE job_key = $1",
    )
    .bind(&key)
    .execute(&app.pool)
    .await
    .unwrap();
    profile::revocation::process_once(&app.pool, &client)
        .await
        .unwrap();
    assert_eq!(
        app.req(Method::GET, &format!("/v1/users/{uid}"), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let tokens: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM api_tokens WHERE id = $1")
        .bind(token)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(tokens, 0, "confirmed deletion cascades to the PAT");
    let jobs: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM control_revocation_jobs WHERE job_key = $1")
            .bind(&key)
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert_eq!(jobs, 0);
    app.cleanup().await;
    server.abort();
}

#[tokio::test]
async fn coalesced_reservation_resets_a_due_generation_to_first_cut_phase() {
    let app = TestApp::new().await;
    let user_id: Uuid = mk_user(&app, "supersede@x.com").await.parse().unwrap();
    let job = profile::revocation::RevocationJob::Subject(user_id);
    profile::revocation::reserve(&app.pool, &job)
        .await
        .expect("initial reservation");
    sqlx::query(
        "UPDATE control_revocation_jobs SET \
           phase = 'settling', first_cut_confirmed_at = now() - interval '41 seconds', \
           settle_not_before = now() - interval '1 second', \
           deadline = now() + interval '5 minutes', next_attempt_at = now() - interval '1 second' \
         WHERE job_key = $1",
    )
    .bind(format!("subject:{user_id}"))
    .execute(&app.pool)
    .await
    .unwrap();
    let old_generation: i64 =
        sqlx::query_scalar("SELECT generation FROM control_revocation_jobs WHERE job_key = $1")
            .bind(format!("subject:{user_id}"))
            .fetch_one(&app.pool)
            .await
            .unwrap();

    profile::revocation::reserve(&app.pool, &job)
        .await
        .expect("new denial supersedes the due generation");
    let (phase, first_cut, settle, deadline, generation): RevocationGenerationRow = sqlx::query_as(
        "SELECT phase, first_cut_confirmed_at, settle_not_before, deadline, generation \
         FROM control_revocation_jobs WHERE job_key = $1",
    )
    .bind(format!("subject:{user_id}"))
    .fetch_one(&app.pool)
    .await
    .unwrap();
    assert_eq!(phase, "pending_first_cut");
    assert!(first_cut.is_none());
    assert!(settle.is_none());
    assert!(deadline.is_none());
    assert!(generation > old_generation);
    app.cleanup().await;
}

#[tokio::test]
async fn settling_cut_gets_a_fresh_retry_window_after_a_late_first_cut() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        let healthy = Arc::new(AtomicBool::new(true));
        let control_health = healthy.clone();
        let control = Router::new().fallback(move || {
            let healthy = control_health.clone();
            async move {
                let status = if healthy.load(Ordering::SeqCst) { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE };
                (status, axum::Json(json!({"killed": 0, "revoked": 0, "proxies_confirmed": 1, "proxies_expected": 1})))
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let control_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, control).await.unwrap() });
        // This test owns every claim, so the background worker must not race process_once.
        let app = TestApp::new_database().await;
        let uid: Uuid = sqlx::query_scalar("INSERT INTO users (email, username) VALUES ('late-cut@x.com', 'late-cut') RETURNING id")
            .fetch_one(&app.pool).await.unwrap();
        profile::revocation::reserve(&app.pool, &profile::revocation::RevocationJob::Subject(uid)).await.unwrap();
        let key = format!("subject:{uid}");
        sqlx::query("UPDATE control_revocation_jobs SET deadline = now() - interval '1 second', next_attempt_at = now() WHERE job_key = $1")
            .bind(&key).execute(&app.pool).await.unwrap();
        let client = gateway_common::devserver_control_client::DevserverControlClient::new(control_url.parse().unwrap(), "test-profile-admin-token".into()).unwrap();
        assert_eq!(profile::revocation::process_once(&app.pool, &client).await.unwrap(), 1);
        let (phase, first_cut, settle, deadline): RevocationScheduleRow = sqlx::query_as("SELECT phase, first_cut_confirmed_at, settle_not_before, deadline FROM control_revocation_jobs WHERE job_key = $1")
            .bind(&key).fetch_one(&app.pool).await.unwrap();
        assert_eq!(phase, "settling");
        let retry_window = deadline.unwrap() - settle.unwrap();
        assert_eq!(settle.unwrap() - first_cut.unwrap(), chrono::Duration::seconds(40));

        healthy.store(false, Ordering::SeqCst);
        sqlx::query("UPDATE control_revocation_jobs SET settle_not_before = now(), next_attempt_at = now() WHERE job_key = $1")
            .bind(&key).execute(&app.pool).await.unwrap();
        assert_eq!(profile::revocation::process_once(&app.pool, &client).await.unwrap(), 1);
        let row: Option<(String, i32)> = sqlx::query_as("SELECT phase, attempts FROM control_revocation_jobs WHERE job_key = $1")
            .bind(&key).fetch_optional(&app.pool).await.unwrap();
        let audits: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM auth_audit WHERE user_id = $1 AND action = 'session_revoke_failed'")
            .bind(uid).fetch_one(&app.pool).await.unwrap();
        eprintln!("late first cut: retry_window={retry_window}, after transient second-cut failure job={row:?}, exhaustion_audits={audits}");
        app.cleanup().await;
        server.abort();
        assert_eq!(row, Some(("settling".into(), 1)));
        assert_eq!(audits, 0);
        assert_eq!(retry_window, chrono::Duration::minutes(5));
    }).await.expect("revocation retry-window test timed out");
}

#[tokio::test]
async fn revocation_worker_starts_with_the_service_and_stops_with_it() {
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        let control = Router::new().fallback(|| async {
            axum::Json(json!({
                "killed": 0,
                "revoked": 0,
                "proxies_confirmed": 1,
                "proxies_expected": 1
            }))
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let control_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, control).await.unwrap() });
        // This test never calls process_once, so only the worker the service
        // started can confirm the first cut.
        let app = TestApp::new_database().await;
        let control = gateway_common::devserver_control_client::DevserverControlClient::new(
            control_url.parse().unwrap(),
            "test-profile-admin-token".into(),
        )
        .unwrap();
        let service_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (stop_service, stopped) = tokio::sync::oneshot::channel::<()>();
        let service = tokio::spawn(profile::http::serve(
            service_listener,
            app.state(),
            control,
            None,
            async move {
                let _ = stopped.await;
            },
        ));
        let mut observed = None;
        let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let uid: Uuid = sqlx::query_scalar(
                "INSERT INTO users (email, username) VALUES ('worker-start@x.com', 'worker-start') RETURNING id",
            )
            .fetch_one(&app.pool)
            .await?;
            profile::revocation::reserve(&app.pool, &profile::revocation::RevocationJob::Subject(uid))
                .await?;
            let key = format!("subject:{uid}");

            // A fresh reservation has no deadline; the worker's claim sets one,
            // and the confirmed first cut moves the row to settling.
            loop {
                let row: (String, i32, bool) = sqlx::query_as(
                    "SELECT phase, attempts, deadline IS NOT NULL \
                     FROM control_revocation_jobs WHERE job_key = $1",
                )
                .bind(&key)
                .fetch_one(&app.pool)
                .await?;
                let settled = row.0 == "settling";
                observed = Some(row);
                if settled {
                    return Ok::<(), sqlx::Error>(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        })
        .await;

        // Shutdown joins the worker: serve returns well inside the drain
        // bound, and a job reserved afterwards is never claimed.
        stop_service.send(()).unwrap();
        let stopping = std::time::Instant::now();
        tokio::time::timeout(profile::http::WORKER_DRAIN, service)
            .await
            .expect("serve returned within the worker drain bound")
            .expect("serve task joined")
            .expect("serve shut down cleanly");
        let stop_took = stopping.elapsed();
        let late: Uuid = sqlx::query_scalar(
            "INSERT INTO users (email, username) VALUES ('after-stop@x.com', 'after-stop') RETURNING id",
        )
        .fetch_one(&app.pool)
        .await
        .unwrap();
        profile::revocation::reserve(&app.pool, &profile::revocation::RevocationJob::Subject(late))
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        let late_claimed: bool = sqlx::query_scalar(
            "SELECT deadline IS NOT NULL FROM control_revocation_jobs WHERE job_key = $1",
        )
        .bind(format!("subject:{late}"))
        .fetch_one(&app.pool)
        .await
        .unwrap();
        server.abort();
        app.cleanup().await;
        result
            .unwrap_or_else(|_| panic!("worker never settled the job: last (phase, attempts, claimed)={observed:?}"))
            .expect("reserve and observe the revocation job");
        assert!(
            stop_took < std::time::Duration::from_secs(3),
            "an idle worker stops at once, took {stop_took:?}"
        );
        assert!(!late_claimed, "a stopped service's worker claimed a job");
    })
    .await
    .expect("revocation worker lifecycle test timed out");
}

#[tokio::test]
async fn owner_access_does_not_depend_on_a_registry_row() {
    let app = TestApp::new().await;
    let owner = mk_user(&app, "owner@x.com").await;
    let stranger = mk_user(&app, "stranger@x.com").await;
    let dsid = ds("a");
    for (caller, expected) in [(&owner, StatusCode::OK), (&stranger, StatusCode::NOT_FOUND)] {
        let (status, body) = app
            .req(
                Method::GET,
                &format!("/v1/users/{owner}/devservers/{dsid}/access?as={caller}"),
                None,
            )
            .await;
        assert_eq!(status, expected);
        if status == StatusCode::OK {
            assert_eq!(body["access"], true);
        }
    }
    app.cleanup().await;
}

#[tokio::test]
async fn unicode_email_claim_and_admin_filter_use_database_case_folding() {
    let app = TestApp::new().await;
    let owner = mk_user(&app, "owner@x.com").await;
    let dsid = ds("a");
    let (status, _) = app
        .req(
            Method::POST,
            &format!("/v1/users/{owner}/devservers/{dsid}/grants"),
            Some(json!({"grantee_email":"émile@x.com"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let user = mk_user(&app, "émile@x.com").await;
    let (status, body) = app
        .req(
            Method::POST,
            &format!("/v1/users/{user}/grants/claim"),
            Some(json!({"emails":[" ÉMILE@X.COM "]})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["claimed"], 1);
    let (status, body) = app
        .admin(Method::GET, "/v1/admin/users?email=%C3%89MILE", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_array().unwrap().len(), 1);
    assert_eq!(body[0]["id"], user);
    app.cleanup().await;
}

#[tokio::test]
async fn admin_user_pages_have_a_unique_order_for_tied_timestamps() {
    let app = TestApp::new().await;
    for n in 1..=4 {
        sqlx::query("INSERT INTO users (id, email, username, created_at) VALUES ($1, $2, $3, '2026-01-01T00:00:00Z')")
            .bind(Uuid::from_u128(n)).bind(format!("tie{n}@example.com"))
            .bind(format!("tie-{n}")).execute(&app.pool).await.unwrap();
    }
    let mut ids = Vec::new();
    for offset in [0, 2] {
        let (status, body) = app
            .admin(
                Method::GET,
                &format!("/v1/admin/users?limit=2&offset={offset}"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        ids.extend(
            body.as_array()
                .unwrap()
                .iter()
                .map(|row| row["id"].as_str().unwrap().to_owned()),
        );
    }
    let expected = (1..=4)
        .rev()
        .map(|n| Uuid::from_u128(n).to_string())
        .collect::<Vec<_>>();
    assert_eq!(ids, expected);
    app.cleanup().await;
}

#[tokio::test]
async fn a_test_router_starts_no_revocation_worker() {
    let app = TestApp::new().await;
    let uid: Uuid = sqlx::query_scalar(
        "INSERT INTO users (email, username) VALUES ('no-worker@x.com', 'no-worker') RETURNING id",
    )
    .fetch_one(&app.pool)
    .await
    .unwrap();
    profile::revocation::reserve(&app.pool, &profile::revocation::RevocationJob::Subject(uid))
        .await
        .unwrap();
    // A worker ticks once a second and its claim stamps a deadline on a due
    // row; three seconds without one means nothing is polling this schema.
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    let claimed: bool = sqlx::query_scalar(
        "SELECT deadline IS NOT NULL FROM control_revocation_jobs WHERE job_key = $1",
    )
    .bind(format!("subject:{uid}"))
    .fetch_one(&app.pool)
    .await
    .unwrap();
    app.cleanup().await;
    assert!(!claimed, "building a router claimed a revocation job");
}

/// The service lifecycle under interruption: the real `profile-service`
/// binary is stopped by SIGINT or SIGKILL at a named point of its
/// background work, then started again against the same schema. Each case
/// asserts that the restarted service comes up and serves the data, that
/// the revocation the first process was working on lands, and that the
/// sweeper runs again. Process logs go to `PROFILE_LIFECYCLE_LOG_DIR`, or to
/// `profile-lifecycle/` under Cargo's test tmpdir.
mod interruption {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Where the first process is stopped.
    #[derive(Clone, Copy, Debug)]
    enum Point {
        /// The worker has claimed a job and its cut is in flight: the
        /// claim is written, the outcome is not.
        ClaimedCut,
        /// The worker is inside the account-delete settlement transaction,
        /// its audit row inserted and its `DELETE FROM users` waiting on a
        /// row lock the test holds.
        SettlementWrite,
        /// The sweeper's mark `UPDATE` has committed and its `DELETE` is
        /// waiting on a row lock the test holds on a stale row: the gap
        /// between the sweep's two statements.
        Sweep,
    }

    #[derive(Clone, Copy, Debug)]
    enum Signal {
        Int,
        Kill,
    }

    /// A devserver-control stand-in: counts cut and sweep requests, and
    /// holds cut requests open while `hold_cuts` is set.
    #[derive(Clone, Default)]
    struct Control {
        hold_cuts: Arc<AtomicBool>,
        cuts: Arc<AtomicUsize>,
        live: Arc<Mutex<Vec<(Uuid, String)>>>,
    }

    impl Control {
        async fn start(&self) -> (String, tokio::task::JoinHandle<()>) {
            let cut = {
                let control = self.clone();
                move || {
                    let control = control.clone();
                    async move {
                        control.cuts.fetch_add(1, SeqCst);
                        if control.hold_cuts.load(SeqCst) {
                            std::future::pending::<()>().await;
                        }
                        axum::Json(json!({
                            "killed": 0,
                            "revoked": 0,
                            "proxies_confirmed": 1,
                            "proxies_expected": 1
                        }))
                    }
                }
            };
            let tunnels = {
                let control = self.clone();
                move || {
                    let control = control.clone();
                    async move {
                        let live = control.live.lock().unwrap().clone();
                        let now = chrono::Utc::now();
                        axum::Json(
                            live.into_iter()
                                .map(|(owner_user_id, devserver_id)| {
                                    json!({
                                        "registration_id": Uuid::new_v4(),
                                        "owner_user_id": owner_user_id,
                                        "user": "owner",
                                        "devserver_id": devserver_id,
                                        "max_connected_devservers": 4,
                                        "peer_addr": null,
                                        "connected_at": now,
                                        "proxy_id": "proxy-a",
                                        "proxy_base_url": "https://proxy-a.example",
                                        "admission_lease": "lease",
                                        "admission_lease_expires_at": now + chrono::Duration::hours(1),
                                    })
                                })
                                .collect::<Vec<_>>(),
                        )
                    }
                }
            };
            let router = Router::new()
                .route("/admin/v1/tunnels", axum::routing::get(tunnels))
                .route(
                    "/admin/v1/owners/{owner}/tunnels/kill",
                    axum::routing::post(cut.clone()),
                )
                .route("/admin/v1/sessions/revoke", axum::routing::post(cut));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            (url, server)
        }
    }

    /// A running `profile-service` child, killed if a test fails with it
    /// still up.
    struct Service {
        child: std::process::Child,
        port: u16,
        log: PathBuf,
    }

    impl Drop for Service {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    impl Service {
        async fn start(database_url: &str, control_url: &str, log: PathBuf) -> Self {
            let port = std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let output = std::fs::File::create(&log).unwrap();
            let child = std::process::Command::new(env!("CARGO_BIN_EXE_profile-service"))
                .env_clear()
                .env("CHAN_GATEWAY_MIGRATIONS", "external")
                .env("BIND_ADDR", format!("127.0.0.1:{port}"))
                .env("DATABASE_URL", database_url)
                .env("PROFILE_AUTH_TOKEN", TOKEN)
                .env("DEVSERVER_ADMIN_URL", control_url)
                .env("DEVSERVER_PROFILE_ADMIN_TOKEN", "test-profile-admin-token")
                .env("DEVSERVER_RETENTION_MINUTES", "1")
                .env("RUST_LOG", "info")
                .stdout(output.try_clone().unwrap())
                .stderr(output)
                .spawn()
                .unwrap();
            let mut service = Self { child, port, log };
            let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
            loop {
                if let Some(status) = service.child.try_wait().unwrap() {
                    panic!(
                        "profile-service exited at startup with {status}; log {}",
                        service.log.display()
                    );
                }
                if matches!(service.get("/healthz").await, Some((200, _))) {
                    return service;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "profile-service never answered /healthz; log {}",
                    service.log.display()
                );
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }

        async fn get(&self, path: &str) -> Option<(u16, String)> {
            let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", self.port))
                .await
                .ok()?;
            let request = format!(
                "GET {path} HTTP/1.1\r\nHost: profile\r\nAuthorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(request.as_bytes()).await.ok()?;
            let mut response = String::new();
            stream.read_to_string(&mut response).await.ok()?;
            let status = response.split(' ').nth(1)?.parse().ok()?;
            Some((status, response))
        }

        fn signal(&mut self, signal: Signal) {
            match signal {
                Signal::Int => {
                    let sent = std::process::Command::new("kill")
                        .args(["-s", "INT", &self.child.id().to_string()])
                        .status()
                        .unwrap();
                    assert!(sent.success(), "kill -s INT failed");
                }
                Signal::Kill => self.child.kill().unwrap(),
            }
        }

        async fn exit_status(&mut self, bound: Duration) -> std::process::ExitStatus {
            let deadline = tokio::time::Instant::now() + bound;
            loop {
                if let Some(status) = self.child.try_wait().unwrap() {
                    return status;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "profile-service did not exit within {bound:?}; log {}",
                    self.log.display()
                );
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }

    fn log_dir() -> PathBuf {
        let dir = std::env::var_os("PROFILE_LIFECYCLE_LOG_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| Path::new(env!("CARGO_TARGET_TMPDIR")).join("profile-lifecycle"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn eventually<F, Fut>(what: &str, bound: Duration, mut check: F)
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        let deadline = tokio::time::Instant::now() + bound;
        while !check().await {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{what} did not happen within {bound:?}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn insert_user(pool: &PgPool, name: &str) -> Uuid {
        sqlx::query_scalar("INSERT INTO users (email, username) VALUES ($1, $2) RETURNING id")
            .bind(format!("{name}@x.com"))
            .bind(name)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn insert_stale_devserver(pool: &PgPool, owner: Uuid, devserver_id: &str) {
        sqlx::query(
            "INSERT INTO devservers (owner_user_id, devserver_id, created_at) \
             VALUES ($1, $2, now() - interval '1 day')",
        )
        .bind(owner)
        .bind(devserver_id)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn waiting_on_lock(pool: &PgPool, application_name: &str, statement: &str) -> bool {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_stat_activity \
             WHERE application_name = $1 AND wait_event_type = 'Lock' \
               AND starts_with(query, $2))",
        )
        .bind(application_name)
        .bind(statement)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn interrupt_and_restart(point: Point, signal: Signal) {
        let app = TestApp::new_database().await;
        let case = format!("{point:?}-{signal:?}").to_lowercase();
        let application_name = format!("profile-{}", app.schema);
        let separator = if app.admin_url.contains('?') {
            '&'
        } else {
            '?'
        };
        let database_url = format!(
            "{}{separator}options=-c%20search_path%3D{}&application_name={application_name}",
            app.admin_url, app.schema
        );
        let pool = app.pool.clone();

        // One owner with a live and a stale registry row, and one user whose
        // revocation job the first process is working on when it stops.
        let owner = insert_user(&pool, "owner").await;
        let (live, stale, stale_later) = (ds("b"), ds("c"), ds("d"));
        insert_stale_devserver(&pool, owner, &live).await;
        insert_stale_devserver(&pool, owner, &stale).await;
        let subject = insert_user(&pool, "subject").await;
        let job = match point {
            Point::ClaimedCut | Point::Sweep => {
                profile::revocation::RevocationJob::Subject(subject)
            }
            Point::SettlementWrite => profile::revocation::RevocationJob::AccountDelete(subject),
        };
        profile::revocation::reserve(&pool, &job).await.unwrap();
        let job_key = format!("subject:{subject}");
        if let Point::SettlementWrite = point {
            // Skip ahead to a job whose quiet window has elapsed, so the
            // next claim runs the settlement transaction.
            sqlx::query(
                "UPDATE control_revocation_jobs SET phase = 'settling', \
                 first_cut_confirmed_at = now() - interval '41 seconds', \
                 settle_not_before = now() - interval '1 second', \
                 deadline = now() + interval '5 minutes', next_attempt_at = now() \
                 WHERE job_key = $1",
            )
            .bind(&job_key)
            .execute(&pool)
            .await
            .unwrap();
        }

        let control = Control::default();
        control.live.lock().unwrap().push((owner, live.clone()));
        control
            .hold_cuts
            .store(matches!(point, Point::ClaimedCut), SeqCst);
        let (control_url, control_server) = control.start().await;

        let mut lock = pool.begin().await.unwrap();
        match point {
            Point::ClaimedCut => {}
            Point::SettlementWrite => {
                sqlx::query("SELECT 1 FROM users WHERE id = $1 FOR SHARE")
                    .bind(subject)
                    .execute(&mut *lock)
                    .await
                    .unwrap();
            }
            Point::Sweep => {
                sqlx::query("SELECT 1 FROM devservers WHERE devserver_id = $1 FOR SHARE")
                    .bind(&stale)
                    .execute(&mut *lock)
                    .await
                    .unwrap();
            }
        }

        let logs = log_dir();
        let mut first = Service::start(
            &database_url,
            &control_url,
            logs.join(format!("{case}-first.log")),
        )
        .await;
        let reached = Duration::from_secs(20);
        match point {
            Point::ClaimedCut => {
                eventually("a held cut request", reached, || async {
                    control.cuts.load(SeqCst) > 0
                })
                .await;
            }
            Point::SettlementWrite => {
                eventually("a settlement DELETE waiting on the lock", reached, || {
                    waiting_on_lock(&pool, &application_name, "DELETE FROM users")
                })
                .await;
            }
            Point::Sweep => {
                eventually("a sweep delete waiting on the lock", reached, || {
                    waiting_on_lock(&pool, &application_name, "DELETE FROM devservers")
                })
                .await;
                let marked: bool = sqlx::query_scalar(
                    "SELECT last_seen_at IS NOT NULL FROM devservers WHERE devserver_id = $1",
                )
                .bind(&live)
                .fetch_one(&pool)
                .await
                .unwrap();
                assert!(marked, "the mark committed before the delete");
            }
        }
        let at_stop: (String, i32, Option<chrono::DateTime<chrono::Utc>>) = sqlx::query_as(
            "SELECT phase, attempts, deadline FROM control_revocation_jobs WHERE job_key = $1",
        )
        .bind(&job_key)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(
            at_stop.2.is_some(),
            "the job is claimed when the process stops"
        );

        first.signal(signal);
        let status = first.exit_status(Duration::from_secs(30)).await;
        match signal {
            Signal::Int => assert!(
                status.success(),
                "SIGINT exit {status}; log {}",
                first.log.display()
            ),
            Signal::Kill => assert_eq!(status.signal(), Some(9), "SIGKILL exit {status}"),
        }
        drop(first);
        lock.rollback().await.unwrap();

        let after_stop: Option<(String, i32)> = sqlx::query_as(
            "SELECT phase, attempts FROM control_revocation_jobs WHERE job_key = $1",
        )
        .bind(&job_key)
        .fetch_optional(&pool)
        .await
        .unwrap();
        let subject_left: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users WHERE id = $1)")
                .bind(subject)
                .fetch_one(&pool)
                .await
                .unwrap();
        eprintln!(
            "{case}: at stop job (phase, attempts, deadline)={at_stop:?}; after exit job={after_stop:?} subject_present={subject_left} exit={status}"
        );

        // Only a sweep in the restarted process can remove a row added now.
        insert_stale_devserver(&pool, owner, &stale_later).await;
        let restarted_at: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT now()")
            .fetch_one(&pool)
            .await
            .unwrap();
        control.hold_cuts.store(false, SeqCst);
        let cuts_before_restart = control.cuts.load(SeqCst);
        let mut second = Service::start(
            &database_url,
            &control_url,
            logs.join(format!("{case}-restart.log")),
        )
        .await;

        let (status, body) = second
            .get(&format!("/v1/users/{owner}"))
            .await
            .expect("the restarted service answers");
        assert_eq!(
            status, 200,
            "the owner's record loads after restart: {body}"
        );
        assert!(body.contains("owner@x.com"));

        // The claim lease is 15 seconds, and the worker ticks once a second.
        let lands = Duration::from_secs(45);
        match point {
            Point::ClaimedCut | Point::Sweep => {
                eventually("the revocation's first cut", lands, || async {
                    let phase: String = sqlx::query_scalar(
                        "SELECT phase FROM control_revocation_jobs WHERE job_key = $1",
                    )
                    .bind(&job_key)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                    phase == "settling"
                })
                .await;
            }
            Point::SettlementWrite => {
                eventually("the account deletion", lands, || async {
                    !sqlx::query_scalar::<_, bool>(
                        "SELECT EXISTS (SELECT 1 FROM users WHERE id = $1)",
                    )
                    .bind(subject)
                    .fetch_one(&pool)
                    .await
                    .unwrap()
                })
                .await;
                let job_left: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM control_revocation_jobs WHERE job_key = $1)",
                )
                .bind(&job_key)
                .fetch_one(&pool)
                .await
                .unwrap();
                assert!(!job_left, "the settled job leaves with its account");
            }
        }
        if let Point::ClaimedCut = point {
            assert!(
                control.cuts.load(SeqCst) > cuts_before_restart,
                "the restarted process made the cut"
            );
        }

        eventually("the restarted sweeper's tick", lands, || async {
            let rows: Vec<(String, Option<chrono::DateTime<chrono::Utc>>)> = sqlx::query_as(
                "SELECT devserver_id, last_seen_at FROM devservers \
                 WHERE owner_user_id = $1 ORDER BY devserver_id",
            )
            .bind(owner)
            .fetch_all(&pool)
            .await
            .unwrap();
            rows.len() == 1
                && rows[0].0 == live
                && rows[0].1.is_some_and(|seen| seen >= restarted_at)
        })
        .await;
        let owner_left: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users WHERE id = $1)")
                .bind(owner)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(owner_left, "the owner's account survives");

        second.signal(Signal::Int);
        let status = second.exit_status(Duration::from_secs(30)).await;
        assert!(status.success(), "restarted service stop {status}");
        drop(second);
        control_server.abort();
        app.cleanup().await;
    }

    #[tokio::test]
    async fn sigint_between_a_claim_and_its_outcome_resumes() {
        interrupt_and_restart(Point::ClaimedCut, Signal::Int).await;
    }

    #[tokio::test]
    async fn sigkill_between_a_claim_and_its_outcome_resumes() {
        interrupt_and_restart(Point::ClaimedCut, Signal::Kill).await;
    }

    #[tokio::test]
    async fn sigint_inside_the_settlement_transaction_resumes() {
        interrupt_and_restart(Point::SettlementWrite, Signal::Int).await;
    }

    #[tokio::test]
    async fn sigkill_inside_the_settlement_transaction_resumes() {
        interrupt_and_restart(Point::SettlementWrite, Signal::Kill).await;
    }

    #[tokio::test]
    async fn sigint_mid_sweep_resumes() {
        interrupt_and_restart(Point::Sweep, Signal::Int).await;
    }

    #[tokio::test]
    async fn sigkill_mid_sweep_resumes() {
        interrupt_and_restart(Point::Sweep, Signal::Kill).await;
    }
}
