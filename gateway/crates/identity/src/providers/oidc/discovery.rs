//! The issuer's discovery document and key set, fetched lazily and cached.
//!
//! Nothing is fetched at startup, so an unreachable issuer never stops the
//! service: only this provider's sign-in waits for discovery to succeed. A
//! good discovery copy is served until it is older than the maximum age,
//! then served while one background task refreshes it, and never once it is
//! older than the ceiling, when the next reader fetches in line. Readers
//! take only a short synchronous lock; fetches are single-flight behind
//! their own async locks. After a failed fetch with no good copy to serve,
//! sign-in answers unavailable at once for the failure period instead of
//! queueing another fetch behind every request.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::Deserialize;
use url::Url;

use super::fetch::{FetchError, Outbound};
use super::jws::{from_object, KeySet};
use super::{Issuer, OidcTuning, Transport};

const DISCOVERY_PATH: &str = "/.well-known/openid-configuration";
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);
const DISCOVERY_CAP: usize = 64 * 1024;
const JWKS_TIMEOUT: Duration = Duration::from_secs(3);
const JWKS_CAP: usize = 256 * 1024;

/// How the token request authenticates the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClientAuth {
    /// HTTP Basic with the form-encoded id and secret (RFC 6749 2.3.1).
    Basic,
    /// `client_id` and `client_secret` in the form body.
    Post,
}

/// A validated discovery document.
#[derive(Debug)]
pub(super) struct Discovery {
    pub(super) authorization_endpoint: Url,
    pub(super) token_endpoint: Url,
    pub(super) jwks_uri: Url,
    pub(super) userinfo_endpoint: Option<Url>,
    pub(super) client_auth: ClientAuth,
    fetched_at: Instant,
}

#[derive(Deserialize)]
struct DiscoveryDocument {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
    #[serde(default)]
    userinfo_endpoint: Option<String>,
    #[serde(default)]
    token_endpoint_auth_methods_supported: Option<Vec<String>>,
}

/// Why a discovery document was not used, logged by its code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DiscoveryRefusal {
    Unreadable,
    IssuerMismatch,
    EndpointNotHttps,
    EndpointInvalid,
    NoSupportedClientAuth,
}

impl DiscoveryRefusal {
    fn code(self) -> &'static str {
        match self {
            Self::Unreadable => "document_unreadable",
            Self::IssuerMismatch => "issuer_mismatch",
            Self::EndpointNotHttps => "endpoint_not_https",
            Self::EndpointInvalid => "endpoint_invalid",
            Self::NoSupportedClientAuth => "no_supported_client_auth",
        }
    }

    fn detail(self) -> &'static str {
        match self {
            Self::Unreadable => "the discovery document is not a JSON object with the required endpoints",
            Self::IssuerMismatch => "the discovery document names another issuer than OIDC_ISSUER",
            Self::EndpointNotHttps => "an endpoint in the discovery document is not https",
            Self::EndpointInvalid => {
                "an endpoint in the discovery document is not a URL with a host and no credentials or fragment"
            }
            Self::NoSupportedClientAuth => {
                "the issuer lists neither client_secret_basic nor client_secret_post as a token endpoint auth method"
            }
        }
    }
}

/// Read and validate a discovery document for `issuer`.
pub(super) fn validate(
    body: &[u8],
    issuer: &Issuer,
    transport: Transport,
) -> Result<Discovery, DiscoveryRefusal> {
    let document: DiscoveryDocument = from_object(body).ok_or(DiscoveryRefusal::Unreadable)?;
    if document.issuer != issuer.as_str() {
        return Err(DiscoveryRefusal::IssuerMismatch);
    }
    let endpoint = |raw: &str| -> Result<Url, DiscoveryRefusal> {
        let url = Url::parse(raw).map_err(|_| DiscoveryRefusal::EndpointInvalid)?;
        if !transport.allows(&url) {
            return Err(DiscoveryRefusal::EndpointNotHttps);
        }
        if url.host_str().is_none_or(str::is_empty)
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(DiscoveryRefusal::EndpointInvalid);
        }
        Ok(url)
    };
    let authorization_endpoint = endpoint(&document.authorization_endpoint)?;
    let token_endpoint = endpoint(&document.token_endpoint)?;
    let jwks_uri = endpoint(&document.jwks_uri)?;
    let userinfo_endpoint = document
        .userinfo_endpoint
        .as_deref()
        .map(endpoint)
        .transpose()?;
    // Absent means client_secret_basic (OpenID Connect Discovery 1.0,
    // section 3); otherwise Basic when listed, else the form body.
    let client_auth = match document.token_endpoint_auth_methods_supported.as_deref() {
        None => ClientAuth::Basic,
        Some(methods) if methods.iter().any(|m| m == "client_secret_basic") => ClientAuth::Basic,
        Some(methods) if methods.iter().any(|m| m == "client_secret_post") => ClientAuth::Post,
        Some(_) => return Err(DiscoveryRefusal::NoSupportedClientAuth),
    };
    Ok(Discovery {
        authorization_endpoint,
        token_endpoint,
        jwks_uri,
        userinfo_endpoint,
        client_auth,
        fetched_at: Instant::now(),
    })
}

/// The issuer's key set as last fetched.
#[derive(Debug)]
pub(super) struct Keys {
    pub(super) set: KeySet,
    jwks_uri: Url,
    fetched_at: Instant,
}

/// A key set fetch that failed; the reason is already logged.
#[derive(Debug)]
pub(super) struct KeysUnavailable;

#[derive(Default)]
struct Cache {
    discovery: Option<Arc<Discovery>>,
    discovery_failed_at: Option<Instant>,
    refreshing: bool,
    keys: Option<Arc<Keys>>,
    keys_attempted_at: Option<Instant>,
}

impl Cache {
    fn discovery_failed_within(&self, period: Duration) -> bool {
        self.discovery_failed_at
            .is_some_and(|at| at.elapsed() < period)
    }
}

/// A raised `refreshing`, owned by the refresh task. A task that ends
/// without storing its outcome, cancelled or unwound by a panic, lowers the
/// flag as it drops, so a later stale read can start another refresh.
struct RefreshFlag(Option<Arc<IssuerState>>);

impl RefreshFlag {
    /// Lower the flag in a critical section the caller holds.
    fn lower(mut self, cache: &mut Cache) {
        cache.refreshing = false;
        self.0 = None;
    }
}

impl Drop for RefreshFlag {
    fn drop(&mut self) {
        if let Some(state) = self.0.take() {
            state.cache().refreshing = false;
        }
    }
}

/// One issuer's fetch state, shared with the background refresh.
pub(super) struct IssuerState {
    pub(super) issuer: Issuer,
    pub(super) transport: Transport,
    pub(super) tuning: OidcTuning,
    pub(super) outbound: Outbound,
    cache: Mutex<Cache>,
    discovery_fetch: tokio::sync::Mutex<()>,
    keys_fetch: tokio::sync::Mutex<()>,
}

impl IssuerState {
    pub(super) fn new(
        issuer: Issuer,
        transport: Transport,
        tuning: OidcTuning,
        outbound: Outbound,
    ) -> Self {
        Self {
            issuer,
            transport,
            tuning,
            outbound,
            cache: Mutex::default(),
            discovery_fetch: tokio::sync::Mutex::new(()),
            keys_fetch: tokio::sync::Mutex::new(()),
        }
    }

    fn cache(&self) -> MutexGuard<'_, Cache> {
        // The guarded sections only copy and replace fields, so a panic
        // inside one cannot leave the cache half-written.
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The discovery document to use now, or `None` when there is no good
    /// copy and none could be fetched; the reason is logged.
    pub(super) async fn discovery(self: &Arc<Self>) -> Option<Arc<Discovery>> {
        let asked_at = Instant::now();
        let cached = {
            let mut cache = self.cache();
            // Past the ceiling the copy is dropped, so every path below
            // treats the issuer as never read: the first fetch is in line,
            // and its failure answers unavailable.
            if cache.discovery.as_ref().is_some_and(|current| {
                current.fetched_at.elapsed() >= self.tuning.discovery_ceiling
            }) {
                cache.discovery = None;
            }
            match cache.discovery.clone() {
                Some(current) => {
                    let refresh = current.fetched_at.elapsed() >= self.tuning.discovery_max_age
                        && !cache.refreshing
                        && !cache.discovery_failed_within(self.tuning.failure_period);
                    cache.refreshing |= refresh;
                    Some((current, refresh))
                }
                None if cache.discovery_failed_within(self.tuning.failure_period) => {
                    return None;
                }
                None => None,
            }
        };
        if let Some((current, refresh)) = cached {
            if refresh {
                self.spawn_refresh();
            }
            return Some(current);
        }
        let _flight = self.discovery_fetch.lock().await;
        {
            let cache = self.cache();
            if let Some(current) = &cache.discovery {
                return Some(Arc::clone(current));
            }
            // The fetch this request waited on failed: share its answer.
            if cache.discovery_failed_at.is_some_and(|at| at >= asked_at)
                || cache.discovery_failed_within(self.tuning.failure_period)
            {
                return None;
            }
        }
        let fetched = self.fetch_discovery().await;
        self.store_discovery(fetched, None)
    }

    /// Refresh the copy in the background; the caller has set `refreshing`.
    /// The task is bounded by the discovery timeout, owns a reference to the
    /// state and ends with the fetch.
    fn spawn_refresh(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let flag = RefreshFlag(Some(Arc::clone(self)));
        tokio::spawn(Arc::clone(self).refresh_discovery(flag))
    }

    async fn refresh_discovery(self: Arc<Self>, flag: RefreshFlag) {
        let fetched = {
            let _flight = self.discovery_fetch.lock().await;
            self.fetch_discovery().await
        };
        // A failed refresh keeps the good copy and only records the time,
        // so the next refresh waits out the failure period.
        self.store_discovery(fetched, Some(flag));
    }

    /// Store a fetch's outcome. A refresh's flag is lowered in the same
    /// critical section, so no reader sees it lowered beside the old copy
    /// and no failure time, and starts a second refresh.
    fn store_discovery(
        &self,
        fetched: Option<Discovery>,
        refresh: Option<RefreshFlag>,
    ) -> Option<Arc<Discovery>> {
        let mut cache = self.cache();
        if let Some(flag) = refresh {
            flag.lower(&mut cache);
        }
        match fetched {
            Some(discovery) => {
                let discovery = Arc::new(discovery);
                cache.discovery = Some(Arc::clone(&discovery));
                cache.discovery_failed_at = None;
                // The key set ages out with the document that named it.
                cache.keys = None;
                Some(discovery)
            }
            None => {
                cache.discovery_failed_at = Some(Instant::now());
                cache.discovery.clone()
            }
        }
    }

    async fn fetch_discovery(&self) -> Option<Discovery> {
        let raw = self.issuer.as_str();
        let base = raw.strip_suffix('/').unwrap_or(raw);
        let Ok(url) = Url::parse(&format!("{base}{DISCOVERY_PATH}")) else {
            tracing::warn!(reason = %"url_invalid", "oidc discovery failed");
            return None;
        };
        let fetched = match self
            .outbound
            .get_json(&url, None, DISCOVERY_TIMEOUT, DISCOVERY_CAP)
            .await
        {
            Ok(fetched) => fetched,
            Err(error) => {
                log_fetch_failure("oidc discovery failed", error);
                return None;
            }
        };
        match validate(&fetched.body, &self.issuer, self.transport) {
            Ok(discovery) => Some(discovery),
            Err(refusal) => {
                tracing::warn!(
                    reason = %refusal.code(),
                    detail = %refusal.detail(),
                    "oidc discovery failed"
                );
                None
            }
        }
    }

    /// The key set for `discovery`, and whether it was fetched for this
    /// call (so a missing key does not fetch it again).
    pub(super) async fn keys(
        &self,
        discovery: &Discovery,
    ) -> Result<(Arc<Keys>, bool), KeysUnavailable> {
        {
            let cache = self.cache();
            if let Some(keys) = cache.keys.as_ref().filter(|keys| {
                keys.jwks_uri == discovery.jwks_uri
                    && keys.fetched_at.elapsed() < self.tuning.discovery_max_age
            }) {
                return Ok((Arc::clone(keys), false));
            }
        }
        match self.fetch_keys(discovery, false).await? {
            Some(keys) => Ok((keys, true)),
            None => Err(KeysUnavailable),
        }
    }

    /// Fetch the key set again after a key was not found, unless the last
    /// attempt is younger than the minimum refetch period; `None` then.
    /// Attempts count, not successes, so a failing endpoint is not hit on
    /// every sign-in.
    pub(super) async fn refetch_keys(
        &self,
        discovery: &Discovery,
    ) -> Result<Option<Arc<Keys>>, KeysUnavailable> {
        self.fetch_keys(discovery, true).await
    }

    async fn fetch_keys(
        &self,
        discovery: &Discovery,
        limited: bool,
    ) -> Result<Option<Arc<Keys>>, KeysUnavailable> {
        let asked_at = Instant::now();
        let _flight = self.keys_fetch.lock().await;
        {
            let mut cache = self.cache();
            // Another verification fetched the set while this one waited.
            if let Some(keys) = cache
                .keys
                .as_ref()
                .filter(|keys| keys.jwks_uri == discovery.jwks_uri && keys.fetched_at >= asked_at)
            {
                return Ok(Some(Arc::clone(keys)));
            }
            if limited
                && cache
                    .keys_attempted_at
                    .is_some_and(|at| at.elapsed() < self.tuning.jwks_min_refetch)
            {
                return Ok(None);
            }
            cache.keys_attempted_at = Some(Instant::now());
        }
        let fetched = self
            .outbound
            .get_json(&discovery.jwks_uri, None, JWKS_TIMEOUT, JWKS_CAP)
            .await
            .map_err(|error| {
                log_fetch_failure("oidc key set fetch failed", error);
                KeysUnavailable
            })?;
        let set = KeySet::parse(&fetched.body).ok_or_else(|| {
            tracing::warn!(reason = %"document_unreadable", "oidc key set fetch failed");
            KeysUnavailable
        })?;
        let keys = Arc::new(Keys {
            set,
            jwks_uri: discovery.jwks_uri.clone(),
            fetched_at: Instant::now(),
        });
        self.cache().keys = Some(Arc::clone(&keys));
        Ok(Some(keys))
    }
}

/// Log a failed call to the issuer by its code. A TLS failure is logged at
/// its own message, apart from a timeout: a legacy appliance in front of an
/// issuer may drop a hybrid post-quantum ClientHello, which spans two
/// packets, and that needs another fix than a slow issuer.
pub(super) fn log_fetch_failure(message: &'static str, error: FetchError) {
    match error {
        FetchError::Tls => tracing::warn!(
            reason = %error.code(),
            "{message}: the TLS handshake with the issuer failed (an untrusted certificate, or a peer that refused the ClientHello)"
        ),
        FetchError::Status(status) => {
            tracing::warn!(reason = %error.code(), status = status.as_u16(), "{message}");
        }
        _ => tracing::warn!(reason = %error.code(), "{message}"),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::*;

    const ISSUER: &str = "https://idp.example.test/realms/chan";

    fn issuer() -> Issuer {
        Issuer::parse(ISSUER).unwrap()
    }

    fn document() -> Value {
        json!({
            "issuer": ISSUER,
            "authorization_endpoint": format!("{ISSUER}/protocol/openid-connect/auth"),
            "token_endpoint": format!("{ISSUER}/protocol/openid-connect/token"),
            "jwks_uri": format!("{ISSUER}/protocol/openid-connect/certs"),
            "userinfo_endpoint": format!("{ISSUER}/protocol/openid-connect/userinfo"),
            "response_types_supported": ["code"],
        })
    }

    fn check(document: &Value) -> Result<Discovery, DiscoveryRefusal> {
        validate(
            document.to_string().as_bytes(),
            &issuer(),
            Transport::HTTPS_ONLY,
        )
    }

    fn with(mut document: Value, name: &str, value: Value) -> Value {
        document[name] = value;
        document
    }

    /// A state for the loopback `issuer` with a copy of its discovery that
    /// is stale at once.
    fn stale_state(issuer: &str) -> Arc<IssuerState> {
        let tuning = OidcTuning {
            discovery_max_age: Duration::ZERO,
            ..OidcTuning::default()
        };
        state_with_copy(issuer, tuning)
    }

    fn state_with_copy(issuer: &str, tuning: OidcTuning) -> Arc<IssuerState> {
        let transport = Transport {
            loopback_http: true,
        };
        let issuer = Issuer::parse_with(issuer, transport).unwrap();
        let base = issuer.as_str().to_owned();
        let document = json!({
            "issuer": base,
            "authorization_endpoint": format!("{base}/authorize"),
            "token_endpoint": format!("{base}/token"),
            "jwks_uri": format!("{base}/jwks"),
        });
        let copy = validate(document.to_string().as_bytes(), &issuer, transport).unwrap();
        let state = Arc::new(IssuerState::new(
            issuer,
            transport,
            tuning,
            Outbound::new().unwrap(),
        ));
        state.cache().discovery = Some(Arc::new(copy));
        state
    }

    #[tokio::test]
    async fn a_refresh_that_ends_without_storing_lowers_its_flag() {
        // Accepts connections and never answers, so the refresh waits.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let state = stale_state(&format!("http://{}", silent.local_addr().unwrap()));
        state.cache().refreshing = true;
        let task = state.spawn_refresh();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(!state.cache().refreshing);

        // So a later stale read starts another refresh.
        assert!(state.discovery().await.is_some());
        assert!(state.cache().refreshing);
    }

    #[tokio::test]
    async fn a_copy_past_the_ceiling_is_not_served_and_discovery_is_fetched_in_line() {
        // Bound but not listening, so a connection is refused at once.
        let refused = tokio::net::TcpSocket::new_v4().unwrap();
        refused.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let issuer = format!("http://{}", refused.local_addr().unwrap());

        // Stale but under the ceiling: the copy serves and a refresh starts.
        let state = stale_state(&issuer);
        assert!(state.discovery().await.is_some());

        let state = state_with_copy(
            &issuer,
            OidcTuning {
                discovery_max_age: Duration::ZERO,
                discovery_ceiling: Duration::ZERO,
                ..OidcTuning::default()
            },
        );
        assert!(state.discovery().await.is_none());
        let cache = state.cache();
        assert!(cache.discovery.is_none());
        assert!(cache.discovery_failed_at.is_some());
        assert!(
            !cache.refreshing,
            "the fetch ran in line, not in the background"
        );
    }

    #[test]
    fn a_complete_document_validates() {
        let discovery = check(&document()).unwrap();
        assert_eq!(
            discovery.token_endpoint.as_str(),
            "https://idp.example.test/realms/chan/protocol/openid-connect/token"
        );
        assert!(discovery.userinfo_endpoint.is_some());
        assert_eq!(discovery.client_auth, ClientAuth::Basic);
        let mut without_userinfo = document();
        without_userinfo
            .as_object_mut()
            .unwrap()
            .remove("userinfo_endpoint");
        assert!(check(&without_userinfo)
            .unwrap()
            .userinfo_endpoint
            .is_none());
    }

    #[test]
    fn the_issuer_must_match_exactly() {
        for other in [
            "https://idp.example.test/realms/chan/",
            "https://IDP.example.test/realms/chan",
            "https://idp.example.test/realms/cha",
            "https://idp.example.test:443/realms/chan",
        ] {
            assert_eq!(
                check(&with(document(), "issuer", json!(other))).err(),
                Some(DiscoveryRefusal::IssuerMismatch),
                "{other}"
            );
        }
    }

    #[test]
    fn every_endpoint_must_be_https() {
        for name in [
            "authorization_endpoint",
            "token_endpoint",
            "jwks_uri",
            "userinfo_endpoint",
        ] {
            for url in [
                "http://idp.example.test/x",
                "http://127.0.0.1:8080/x",
                "ftp://idp.example.test/x",
            ] {
                assert_eq!(
                    check(&with(document(), name, json!(url))).err(),
                    Some(DiscoveryRefusal::EndpointNotHttps),
                    "{name} {url}"
                );
            }
            for url in [
                "not a url",
                "https://user:pass@idp.example.test/x",
                "https://idp.example.test/x#frag",
            ] {
                assert_eq!(
                    check(&with(document(), name, json!(url))).err(),
                    Some(DiscoveryRefusal::EndpointInvalid),
                    "{name} {url}"
                );
            }
        }
    }

    #[test]
    fn loopback_http_is_allowed_only_to_tests() {
        let transport = Transport {
            loopback_http: true,
        };
        let issuer = Issuer::parse_with("http://127.0.0.1:8080", transport).unwrap();
        let document = json!({
            "issuer": "http://127.0.0.1:8080",
            "authorization_endpoint": "http://127.0.0.1:8080/auth",
            "token_endpoint": "http://127.0.0.1:8080/token",
            "jwks_uri": "http://127.0.0.1:8080/jwks",
        });
        let body = document.to_string();
        assert!(validate(body.as_bytes(), &issuer, transport).is_ok());
        assert_eq!(
            validate(body.as_bytes(), &issuer, Transport::HTTPS_ONLY).err(),
            Some(DiscoveryRefusal::EndpointNotHttps)
        );
        let named = with(
            document,
            "token_endpoint",
            json!("http://localhost:8080/token"),
        );
        assert_eq!(
            validate(named.to_string().as_bytes(), &issuer, transport).err(),
            Some(DiscoveryRefusal::EndpointNotHttps)
        );
    }

    #[test]
    fn client_authentication_follows_the_listed_methods() {
        let methods = |list: Value| {
            check(&with(
                document(),
                "token_endpoint_auth_methods_supported",
                list,
            ))
        };
        assert_eq!(
            methods(json!(["client_secret_basic"])).unwrap().client_auth,
            ClientAuth::Basic
        );
        assert_eq!(
            methods(json!(["client_secret_post", "client_secret_basic"]))
                .unwrap()
                .client_auth,
            ClientAuth::Basic
        );
        assert_eq!(
            methods(json!(["client_secret_post"])).unwrap().client_auth,
            ClientAuth::Post
        );
        assert_eq!(
            methods(json!(["private_key_jwt", "client_secret_post"]))
                .unwrap()
                .client_auth,
            ClientAuth::Post
        );
        for neither in [json!([]), json!(["private_key_jwt"]), json!(["none"])] {
            assert_eq!(
                methods(neither.clone()).err(),
                Some(DiscoveryRefusal::NoSupportedClientAuth),
                "{neither}"
            );
        }
    }

    #[test]
    fn an_unreadable_document_refuses() {
        let mut missing = document();
        missing.as_object_mut().unwrap().remove("jwks_uri");
        for body in [
            missing.to_string(),
            "[]".to_string(),
            "not json".to_string(),
            with(document(), "token_endpoint", json!(42)).to_string(),
            format!(
                r#"{{"issuer":"https://evil.example",{}"#,
                &document().to_string()[1..]
            ),
        ] {
            assert_eq!(
                validate(body.as_bytes(), &issuer(), Transport::HTTPS_ONLY).err(),
                Some(DiscoveryRefusal::Unreadable),
                "{body}"
            );
        }
    }
}
