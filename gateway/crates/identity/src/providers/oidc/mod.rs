//! A generic OpenID Connect provider: one issuer the operator configures.
//!
//! The operator chooses the issuer, so the operator vouches for the emails
//! it marks verified. That is the difference from the excluded Microsoft,
//! whose tenant admins can mint accounts with unverified emails no gateway
//! operator vouches for.
//!
//! The flow is the authorization code flow with PKCE S256, the session's
//! `state` and a fresh `nonce`, scopes `openid email profile`. The issuer's
//! discovery document and key set are fetched on first use and cached (see
//! the `discovery` module); the token request is written here rather than
//! through oauth2's client so its answer keeps the ID token, is read under
//! a size cap and never lands in a log; the ID token is verified on ring
//! (see the `jws` module). When the ID token carries no email, the
//! advertised userinfo endpoint supplies it.
//!
//! The stored subject is the raw issuer, one space, then `sub`: `sub` is
//! unique only within its issuer, and a validated issuer holds no space, so
//! a changed `OIDC_ISSUER` never matches another issuer's people.

mod discovery;
mod fetch;
mod jws;
#[cfg(feature = "test-util")]
pub mod testing;

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use oauth2::{ClientId, ClientSecret, CsrfToken, PkceCodeChallenge, PkceCodeVerifier, Scope};
use rand::rngs::OsRng;
use rand::RngCore;
use reqwest::header::HeaderValue;
use serde::Deserialize;
use url::{form_urlencoded, Host, Url};

use self::discovery::{log_fetch_failure, ClientAuth, Discovery, IssuerState};
use self::fetch::Outbound;
use self::jws::{from_object, is_true, string_claim, Compact, Expected, IdClaims, Refusal};
use crate::error::{Error, Result};
use crate::providers::{
    build_oauth_client, AuthRequest, Provider, UserInfo, OAUTH_EXCHANGE_TIMEOUT,
};

/// The 503 body while the issuer's discovery is unusable. Fixed, and it
/// names no label: the variant carries a static message.
const UNAVAILABLE: &str = "sign-in with this provider is unavailable right now";

/// The 400 body for every ID token or userinfo validation failure; the
/// reason is only in the log.
const REFUSED: &str = "sign-in could not be verified";

/// The 502 detail for an issuer error or an overrun.
const UPSTREAM: &str = "oidc issuer";

const TOKEN_CAP: usize = 64 * 1024;
const USERINFO_CAP: usize = 64 * 1024;
const USERINFO_TIMEOUT: Duration = Duration::from_secs(3);

/// The longest accepted `OIDC_ISSUER`, in bytes.
const MAX_ISSUER_BYTES: usize = 512;
/// The longest accepted `OIDC_LABEL`, in characters.
const MAX_LABEL_CHARS: usize = 64;

/// The periods behind the provider's caches and its deadline. Tests shorten
/// them instead of pausing the clock, which would fire the client timeouts
/// against a real socket.
#[derive(Debug, Clone)]
pub struct OidcTuning {
    /// After this age a discovery copy is refreshed in the background while
    /// it keeps serving; the key set is fetched again at the same age.
    pub discovery_max_age: Duration,
    /// A discovery copy this old is no longer served, however its refreshes
    /// fail: the next sign-in fetches discovery in line, so an issuer that
    /// stays down for this long makes sign-in unavailable.
    pub discovery_ceiling: Duration,
    /// After a failed discovery fetch with no copy to serve, sign-in
    /// answers unavailable at once for this long.
    pub failure_period: Duration,
    /// The shortest time between key set fetches attempted for a key the
    /// set lacks.
    pub jwks_min_refetch: Duration,
    /// The bound on one callback's whole exchange with the issuer
    /// (discovery, token, keys, userinfo), inside the callback's own 15 s.
    pub deadline: Duration,
}

impl Default for OidcTuning {
    fn default() -> Self {
        Self {
            discovery_max_age: Duration::from_secs(3600),
            discovery_ceiling: Duration::from_secs(24 * 3600),
            failure_period: Duration::from_secs(10),
            jwks_min_refetch: Duration::from_secs(60),
            deadline: Duration::from_secs(12),
        }
    }
}

/// Which URLs the provider may call: https only, and in tests also plain
/// http to 127.0.0.1, where the fake issuer listens.
#[derive(Debug, Clone, Copy)]
struct Transport {
    loopback_http: bool,
}

impl Transport {
    const HTTPS_ONLY: Self = Self {
        loopback_http: false,
    };

    fn allows(self, url: &Url) -> bool {
        match url.scheme() {
            "https" => true,
            "http" => {
                self.loopback_http && url.host() == Some(Host::Ipv4(std::net::Ipv4Addr::LOCALHOST))
            }
            _ => false,
        }
    }
}

/// `OIDC_ISSUER`, validated and kept as the raw string: the ID token's
/// `iss` and the discovery document's `issuer` must equal it byte for byte,
/// and `Url`'s serialization would add a `/` to an issuer written without
/// one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issuer(String);

impl Issuer {
    /// Validate a trimmed `OIDC_ISSUER`. The error says what is wrong and
    /// never quotes the value.
    pub fn parse(raw: &str) -> std::result::Result<Self, &'static str> {
        Self::parse_with(raw, Transport::HTTPS_ONLY)
    }

    fn parse_with(raw: &str, transport: Transport) -> std::result::Result<Self, &'static str> {
        const RULE: &str = "must be an https URL of at most 512 ASCII characters, with a host, \
                            no whitespace or control characters, and no '@', backslash, query \
                            or fragment";
        // Checked on the raw string: the URL parser trims and drops tabs and
        // newlines, so a value it accepts can differ from what is compared.
        if raw.is_empty()
            || raw.len() > MAX_ISSUER_BYTES
            || !raw.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(RULE);
        }
        let Some(rest) = raw.strip_prefix("https://").or_else(|| {
            raw.strip_prefix("http://")
                .filter(|_| transport.loopback_http)
        }) else {
            return Err(RULE);
        };
        // Refused on the raw string because the parser accepts them: it reads
        // `https:///host` as a host, a backslash as a slash, and an empty
        // userinfo before `@` as none. It still rewrites dot segments, a
        // default port, the host's case and numeric IPv4 forms; those pass
        // here and fail at discovery, whose `issuer` must equal the raw value.
        if rest.starts_with('/') || raw.contains(['\\', '@']) {
            return Err(RULE);
        }
        let url = Url::parse(raw).map_err(|_| RULE)?;
        if !transport.allows(&url)
            || url.host_str().is_none_or(str::is_empty)
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(RULE);
        }
        Ok(Self(raw.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The subject stored for `sub` at this issuer: the raw issuer, one
    /// space, then `sub`, so another issuer's same `sub` never matches.
    pub fn subject(&self, sub: &str) -> String {
        format!("{} {sub}", self.0)
    }
}

/// `OIDC_LABEL`, the sign-in button's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label(String);

impl Label {
    /// Validate a trimmed `OIDC_LABEL`: 1 to 64 characters with no control
    /// character and none of the invisible or reordering code points a
    /// devserver name is cleaned of. The error never quotes the value.
    pub fn parse(raw: &str) -> std::result::Result<Self, &'static str> {
        const RULE: &str = "must be 1 to 64 characters with no control or invisible characters";
        let count = raw.chars().count();
        if count == 0
            || count > MAX_LABEL_CHARS
            || raw
                .chars()
                .any(|c| c.is_control() || crate::http::is_invisible_char(c))
        {
            return Err(RULE);
        }
        Ok(Self(raw.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Everything `OIDC_*` configures, validated.
pub struct OidcSettings {
    pub issuer: Issuer,
    pub client_id: String,
    pub client_secret: String,
    pub label: Label,
}

/// The OpenID Connect provider, named `oidc`.
pub struct OidcProvider {
    state: Arc<IssuerState>,
    client_id: ClientId,
    client_secret: ClientSecret,
    label: Label,
}

impl OidcProvider {
    /// The provider for a production issuer: https only, default periods.
    /// Nothing is fetched until the first sign-in.
    pub fn new(settings: OidcSettings) -> anyhow::Result<Self> {
        Self::build(settings, Transport::HTTPS_ONLY, OidcTuning::default())
    }

    /// A provider for in-process tests: the issuer and its endpoints may
    /// also be plain http on 127.0.0.1, and `tuning` sets the periods.
    #[cfg(feature = "test-util")]
    pub fn for_tests(
        issuer: &str,
        client_id: &str,
        client_secret: &str,
        label: &str,
        tuning: OidcTuning,
    ) -> anyhow::Result<Self> {
        let transport = Transport {
            loopback_http: true,
        };
        let settings = OidcSettings {
            issuer: Issuer::parse_with(issuer, transport)
                .map_err(|e| anyhow::anyhow!("issuer {e}"))?,
            client_id: client_id.to_owned(),
            client_secret: client_secret.to_owned(),
            label: Label::parse(label).map_err(|e| anyhow::anyhow!("label {e}"))?,
        };
        Self::build(settings, transport, tuning)
    }

    fn build(
        settings: OidcSettings,
        transport: Transport,
        tuning: OidcTuning,
    ) -> anyhow::Result<Self> {
        let outbound = Outbound::new()?;
        Ok(Self {
            state: Arc::new(IssuerState::new(
                settings.issuer,
                transport,
                tuning,
                outbound,
            )),
            client_id: ClientId::new(settings.client_id),
            client_secret: ClientSecret::new(settings.client_secret),
            label: settings.label,
        })
    }

    async fn discovery(&self) -> Result<Arc<Discovery>> {
        self.state
            .discovery()
            .await
            .ok_or(Error::Unavailable(UNAVAILABLE))
    }

    async fn exchange_within_deadline(
        &self,
        code: &str,
        verifier: PkceCodeVerifier,
        redirect_uri: &Url,
        nonce: &str,
    ) -> Result<UserInfo> {
        let discovery = self.discovery().await?;
        let tokens = self
            .redeem_code(&discovery, code, &verifier, redirect_uri)
            .await?;
        let claims = self
            .verify_id_token(&discovery, &tokens.id_token, nonce)
            .await?;
        let profile = match (&claims.email, &discovery.userinfo_endpoint) {
            (None, Some(endpoint)) => {
                let Some(access_token) = tokens.access_token.as_deref() else {
                    tracing::warn!(
                        reason = %"access_token_missing",
                        "oidc token answer has no access token for userinfo"
                    );
                    return Err(Error::Upstream(UPSTREAM.into()));
                };
                let userinfo = self.userinfo(endpoint, access_token).await?;
                if userinfo.sub != claims.sub {
                    return Err(refused("userinfo_sub_mismatch"));
                }
                Profile::merged(claims, userinfo)
            }
            _ => Profile::from_claims(claims),
        };
        Ok(profile.into_user_info(&self.state.issuer))
    }

    /// The token request (RFC 6749 4.1.3), answered by a JSON object with
    /// an ID token.
    async fn redeem_code(
        &self,
        discovery: &Discovery,
        code: &str,
        verifier: &PkceCodeVerifier,
        redirect_uri: &Url,
    ) -> Result<TokenAnswer> {
        // The serializer is not Send, so it lives in this block only.
        let (body, authorization) = {
            let mut form = form_urlencoded::Serializer::new(String::new());
            form.append_pair("grant_type", "authorization_code")
                .append_pair("code", code)
                .append_pair("redirect_uri", redirect_uri.as_str())
                .append_pair("code_verifier", verifier.secret());
            let authorization = match discovery.client_auth {
                ClientAuth::Basic => Some(basic_credentials(&self.client_id, &self.client_secret)?),
                ClientAuth::Post => {
                    form.append_pair("client_id", self.client_id.as_str())
                        .append_pair("client_secret", self.client_secret.secret());
                    None
                }
            };
            (form.finish(), authorization)
        };
        let fetched = self
            .state
            .outbound
            .post_form(
                &discovery.token_endpoint,
                body,
                authorization,
                OAUTH_EXCHANGE_TIMEOUT,
                TOKEN_CAP,
            )
            .await
            .map_err(|error| {
                log_fetch_failure("oidc token request failed", error);
                Error::Upstream(UPSTREAM.into())
            })?;
        if !fetched.status.is_success() {
            tracing::warn!(
                status = fetched.status.as_u16(),
                error = %oauth_error_code(&fetched.body),
                "oidc token request refused"
            );
            return Err(Error::Upstream(UPSTREAM.into()));
        }
        from_object::<TokenAnswer>(&fetched.body).ok_or_else(|| {
            tracing::warn!(reason = %"answer_unreadable", "oidc token request failed");
            Error::Upstream(UPSTREAM.into())
        })
    }

    /// Verify the ID token against the issuer's keys, fetching the set again
    /// once when it lacks the token's key and was not fetched for this call.
    async fn verify_id_token(
        &self,
        discovery: &Discovery,
        id_token: &str,
        nonce: &str,
    ) -> Result<IdClaims> {
        let compact = Compact::parse(id_token).map_err(|r| refused(r.code()))?;
        let unavailable = |_| Error::Upstream(UPSTREAM.into());
        let (mut keys, fetched_now) = self.state.keys(discovery).await.map_err(unavailable)?;
        let first = keys.set.select(compact.alg, compact.kid.as_deref()).err();
        if first == Some(Refusal::NoUsableKey) && !fetched_now {
            if let Some(newer) = self
                .state
                .refetch_keys(discovery)
                .await
                .map_err(unavailable)?
            {
                keys = newer;
            }
        }
        let key = keys
            .set
            .select(compact.alg, compact.kid.as_deref())
            .map_err(|r| refused(r.code()))?;
        let verified = compact
            .verify_signature(key)
            .map_err(|r| refused(r.code()))?;
        let expected = Expected {
            issuer: self.state.issuer.as_str(),
            client_id: self.client_id.as_str(),
            nonce,
            now: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.as_secs_f64())
                .unwrap_or(0.0),
        };
        verified.claims(&expected).map_err(|r| refused(r.code()))
    }

    async fn userinfo(&self, endpoint: &Url, access_token: &str) -> Result<UserinfoDocument> {
        let fetched = self
            .state
            .outbound
            .get_json(endpoint, Some(access_token), USERINFO_TIMEOUT, USERINFO_CAP)
            .await
            .map_err(|error| {
                log_fetch_failure("oidc userinfo request failed", error);
                Error::Upstream(UPSTREAM.into())
            })?;
        // A signed or encrypted userinfo answer would need its own
        // verification; only the JSON form is read.
        let is_jwt = fetched.content_type.as_deref().is_some_and(|value| {
            value
                .split(';')
                .next()
                .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/jwt"))
        });
        if is_jwt {
            tracing::warn!(reason = %"userinfo_jwt", "oidc userinfo request failed");
            return Err(Error::Upstream(UPSTREAM.into()));
        }
        from_object(&fetched.body).ok_or_else(|| {
            tracing::warn!(reason = %"answer_unreadable", "oidc userinfo request failed");
            Error::Upstream(UPSTREAM.into())
        })
    }
}

#[async_trait]
impl Provider for OidcProvider {
    fn name(&self) -> &'static str {
        "oidc"
    }

    fn label(&self) -> Option<&str> {
        Some(self.label.as_str())
    }

    fn stored_subject(&self, subject: &str) -> String {
        self.state.issuer.subject(subject)
    }

    async fn authorize(&self, redirect_uri: &Url) -> Result<AuthRequest> {
        let discovery = self.discovery().await?;
        let client = build_oauth_client(
            &self.client_id,
            &self.client_secret,
            discovery.authorization_endpoint.as_str(),
            discovery.token_endpoint.as_str(),
            redirect_uri,
        )
        .map_err(Error::Anyhow)?;
        let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
        let nonce = random_nonce();
        let (url, csrf) = client
            .authorize_url(CsrfToken::new_random)
            .add_scope(Scope::new("openid".into()))
            .add_scope(Scope::new("email".into()))
            .add_scope(Scope::new("profile".into()))
            .add_extra_param("nonce", nonce.clone())
            .set_pkce_challenge(challenge)
            .url();
        Ok(AuthRequest {
            url,
            csrf,
            verifier,
            nonce: Some(nonce),
        })
    }

    async fn exchange(
        &self,
        code: &str,
        verifier: PkceCodeVerifier,
        redirect_uri: &Url,
        nonce: Option<&str>,
    ) -> Result<UserInfo> {
        // A pending sign-in without a nonce was started before this provider
        // existed or was tampered with; either way no ID token can bind to it.
        let Some(nonce) = nonce else {
            return Err(refused("nonce_missing_in_session"));
        };
        tokio::time::timeout(
            self.state.tuning.deadline,
            self.exchange_within_deadline(code, verifier, redirect_uri, nonce),
        )
        .await
        .unwrap_or_else(|_| {
            tracing::warn!(reason = %"deadline", "oidc sign-in exceeded its deadline");
            Err(Error::Upstream(UPSTREAM.into()))
        })
    }
}

/// Log a validation failure by its code and answer the fixed 400.
fn refused(code: &'static str) -> Error {
    tracing::warn!(reason = %code, "oidc sign-in refused");
    Error::BadRequest(REFUSED.into())
}

/// 32 random bytes, base64url: the nonce the ID token must echo.
fn random_nonce() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// `Basic` with the client id and secret each form-encoded first, as RFC
/// 6749 section 2.3.1 requires and plain Basic does not do.
fn basic_credentials(id: &ClientId, secret: &ClientSecret) -> Result<HeaderValue> {
    let id: String = form_urlencoded::byte_serialize(id.as_str().as_bytes()).collect();
    let secret: String = form_urlencoded::byte_serialize(secret.secret().as_bytes()).collect();
    let mut value = HeaderValue::from_str(&format!(
        "Basic {}",
        STANDARD.encode(format!("{id}:{secret}"))
    ))
    .map_err(|_| Error::Anyhow(anyhow::anyhow!("client credentials do not fit a header")))?;
    value.set_sensitive(true);
    Ok(value)
}

/// The OAuth `error` code of a refused token request, when it is a plain
/// token; nothing else of the answer is logged.
fn oauth_error_code(body: &[u8]) -> &'static str {
    #[derive(Deserialize)]
    struct OAuthError {
        error: String,
    }
    const KNOWN: [&str; 6] = [
        "invalid_request",
        "invalid_client",
        "invalid_grant",
        "unauthorized_client",
        "unsupported_grant_type",
        "invalid_scope",
    ];
    match from_object::<OAuthError>(body) {
        Some(answer) => KNOWN
            .into_iter()
            .find(|known| *known == answer.error)
            .unwrap_or("other"),
        None => "none",
    }
}

/// The token answer: the ID token and the access token for userinfo. The
/// other fields, `expires_in` among them, are not read, so an issuer that
/// writes one as a string does not fail the sign-in.
#[derive(Deserialize)]
struct TokenAnswer {
    id_token: String,
    #[serde(default)]
    access_token: Option<String>,
}

impl std::fmt::Debug for TokenAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenAnswer")
            .field("id_token", &"[redacted]")
            .field(
                "access_token",
                &self.access_token.as_ref().map(|_| "[redacted]"),
            )
            .finish()
    }
}

#[derive(Deserialize)]
struct UserinfoDocument {
    sub: String,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    email_verified: Option<serde_json::Value>,
    #[serde(default)]
    name: Option<serde_json::Value>,
    #[serde(default)]
    preferred_username: Option<serde_json::Value>,
    #[serde(default)]
    picture: Option<serde_json::Value>,
}

/// What the sign-in maps to a user, from the ID token and, when it carried
/// no email, from userinfo.
struct Profile {
    sub: String,
    email: Option<String>,
    email_verified: bool,
    name: Option<String>,
    preferred_username: Option<String>,
    picture: Option<String>,
}

impl Profile {
    fn from_claims(claims: IdClaims) -> Self {
        Self {
            sub: claims.sub,
            email: claims.email,
            email_verified: claims.email_verified,
            name: claims.name,
            preferred_username: claims.preferred_username,
            picture: claims.picture,
        }
    }

    /// The email and its flag come from userinfo together, never one from
    /// each document; the profile claims fill only what the ID token lacks.
    fn merged(claims: IdClaims, userinfo: UserinfoDocument) -> Self {
        Self {
            sub: claims.sub,
            email: userinfo.email,
            email_verified: is_true(userinfo.email_verified.as_ref()),
            name: claims.name.or(string_claim(userinfo.name)),
            preferred_username: claims
                .preferred_username
                .or(string_claim(userinfo.preferred_username)),
            picture: claims.picture.or(string_claim(userinfo.picture)),
        }
    }

    fn into_user_info(self, issuer: &Issuer) -> UserInfo {
        let present = |value: Option<String>| value.filter(|text| !text.trim().is_empty());
        UserInfo {
            provider_subject: issuer.subject(&self.sub),
            email: self.email.filter(|_| self.email_verified),
            display_name: present(self.name).or(present(self.preferred_username)),
            picture_url: self
                .picture
                .filter(|picture| Url::parse(picture).is_ok_and(|url| url.scheme() == "https")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, TcpListener};
    use std::sync::Arc;
    use std::time::Duration;

    use chan_tls::rustls::NamedGroup;
    use chan_tls::testing::{pki, Sink};
    use serde_json::json;

    use super::fetch::FetchError;
    use super::*;

    #[test]
    fn an_issuer_is_an_https_url_kept_as_written() {
        for good in [
            "https://idp.example.test",
            "https://idp.example.test/",
            "https://idp.example.test/realms/chan",
            "https://idp.example.test:8443/application/o/chan/",
            "https://127.0.0.1:17835",
        ] {
            assert_eq!(Issuer::parse(good).unwrap().as_str(), good);
        }
        let long_path = format!("https://idp.example.test/{}", "a".repeat(512 - 25));
        assert_eq!(long_path.len(), 512);
        assert!(Issuer::parse(&long_path).is_ok());
        for bad in [
            String::new(),
            "http://idp.example.test".into(),
            "HTTPS://idp.example.test".into(),
            "idp.example.test".into(),
            "https://".into(),
            "https:///path".into(),
            "https://idp.example.test\\realms".into(),
            "https:/idp.example.test".into(),
            "https://idp.example.test/realms chan".into(),
            "https://idp.example.test/\trealms".into(),
            "https://idp.example.test/\nrealms".into(),
            "https://idp.example.test/r\u{e9}alms".into(),
            "https://user@idp.example.test".into(),
            "https://user:pw@idp.example.test".into(),
            "https://@idp.example.test".into(),
            "https://:@idp.example.test".into(),
            "https://idp.example.test/@chan".into(),
            "https://idp.example.test/?realm=chan".into(),
            "https://idp.example.test/#chan".into(),
            format!("{long_path}a"),
            "http://127.0.0.1:8080".into(),
        ] {
            assert!(Issuer::parse(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn tests_alone_may_use_a_loopback_http_issuer() {
        let loopback = Transport {
            loopback_http: true,
        };
        assert!(Issuer::parse_with("http://127.0.0.1:8080", loopback).is_ok());
        for bad in [
            "http://localhost:8080",
            "http://10.0.0.1",
            "http://[::1]:8080",
        ] {
            assert!(Issuer::parse_with(bad, loopback).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_label_is_short_visible_text() {
        for good in [
            "Acme SSO",
            "E2E Issuer",
            "a",
            "Sign in at caf\u{e9} \u{6771}\u{4eac}",
            &"x".repeat(64),
        ] {
            assert_eq!(Label::parse(good).unwrap().as_str(), good);
        }
        // 64 characters, more than 64 bytes.
        assert!(Label::parse(&"\u{e9}".repeat(64)).is_ok());
        for bad in [
            String::new(),
            "x".repeat(65),
            "Acme\nSSO".into(),
            "Acme\u{1b}[31mSSO".into(),
            "Acme\u{200B}SSO".into(),
            "Acme\u{202E}OSS".into(),
            "Acme\u{2066}SSO\u{2069}".into(),
            "\u{feff}Acme".into(),
            "Acme\u{7f}".into(),
        ] {
            assert!(Label::parse(&bad).is_err(), "{bad:?}");
        }
    }

    fn claims() -> IdClaims {
        IdClaims {
            sub: "248289761001".into(),
            email: Some("olivia@example.test".into()),
            email_verified: true,
            name: Some("Olivia".into()),
            preferred_username: Some("olivia".into()),
            picture: Some("https://cdn.example.test/olivia.png".into()),
        }
    }

    fn issuer() -> Issuer {
        Issuer::parse("https://idp.example.test/realms/chan").unwrap()
    }

    #[test]
    fn the_subject_is_qualified_by_the_raw_issuer() {
        let info = Profile::from_claims(claims()).into_user_info(&issuer());
        assert_eq!(
            info.provider_subject,
            "https://idp.example.test/realms/chan 248289761001"
        );
        assert_eq!(info.email.as_deref(), Some("olivia@example.test"));
        assert_eq!(info.display_name.as_deref(), Some("Olivia"));
        assert_eq!(
            info.picture_url.as_deref(),
            Some("https://cdn.example.test/olivia.png")
        );
    }

    #[test]
    fn an_unverified_email_is_dropped() {
        let info = Profile::from_claims(IdClaims {
            email_verified: false,
            ..claims()
        })
        .into_user_info(&issuer());
        assert_eq!(info.email, None);
    }

    #[test]
    fn names_fall_back_and_pictures_must_be_https() {
        let info = Profile::from_claims(IdClaims {
            name: Some("  ".into()),
            picture: Some("http://cdn.example.test/olivia.png".into()),
            ..claims()
        })
        .into_user_info(&issuer());
        assert_eq!(info.display_name.as_deref(), Some("olivia"));
        assert_eq!(info.picture_url, None);
        let info = Profile::from_claims(IdClaims {
            name: None,
            preferred_username: None,
            picture: Some("javascript:alert(1)".into()),
            ..claims()
        })
        .into_user_info(&issuer());
        assert_eq!(info.display_name, None);
        assert_eq!(info.picture_url, None);
    }

    #[test]
    fn userinfo_supplies_the_email_and_flag_together_and_fills_missing_claims() {
        let id_token = IdClaims {
            email: None,
            email_verified: true,
            name: None,
            preferred_username: Some("from-id-token".into()),
            picture: None,
            ..claims()
        };
        let userinfo: UserinfoDocument = serde_json::from_value(json!({
            "sub": "248289761001",
            "email": "olivia@example.test",
            "email_verified": "true",
            "name": "Olivia",
            "preferred_username": "from-userinfo",
            "picture": "https://cdn.example.test/u.png",
        }))
        .unwrap();
        let profile = Profile::merged(id_token, userinfo);
        // The ID token's flag does not verify userinfo's email; userinfo's
        // string "true" is not a verification.
        assert!(!profile.email_verified);
        assert_eq!(profile.name.as_deref(), Some("Olivia"));
        assert_eq!(profile.preferred_username.as_deref(), Some("from-id-token"));
        assert_eq!(
            profile.picture.as_deref(),
            Some("https://cdn.example.test/u.png")
        );
        assert_eq!(profile.into_user_info(&issuer()).email, None);
    }

    #[test]
    fn basic_credentials_form_encode_the_id_and_secret_first() {
        let value = basic_credentials(
            &ClientId::new("chan gateway:1".into()),
            &ClientSecret::new("s3cr:et/+=%".into()),
        )
        .unwrap();
        assert!(value.is_sensitive());
        let encoded = value.to_str().unwrap().strip_prefix("Basic ").unwrap();
        let decoded = String::from_utf8(STANDARD.decode(encoded).unwrap()).unwrap();
        assert_eq!(decoded, "chan+gateway%3A1:s3cr%3Aet%2F%2B%3D%25");
    }

    #[test]
    fn a_refused_token_request_logs_only_a_known_error_code() {
        assert_eq!(
            oauth_error_code(br#"{"error":"invalid_grant"}"#),
            "invalid_grant"
        );
        assert_eq!(
            oauth_error_code(br#"{"error":"invalid_grant","error_description":"code abc123"}"#),
            "invalid_grant"
        );
        assert_eq!(
            oauth_error_code(br#"{"error":"eyJhbGciOi.secret"}"#),
            "other"
        );
        assert_eq!(oauth_error_code(b"<html>oops</html>"), "none");
        assert_eq!(oauth_error_code(b""), "none");
    }

    #[test]
    fn the_token_answer_debug_redacts_both_tokens() {
        let answer: TokenAnswer = from_object(
            br#"{"id_token":"eyJ.secret-id.token","access_token":"secret-access","expires_in":"3600"}"#,
        )
        .expect("a string expires_in is not read");
        let debug = format!("{answer:?}");
        assert!(!debug.contains("secret"), "{debug}");
        assert!(from_object::<TokenAnswer>(br#"{"access_token":"a"}"#).is_none());
    }

    fn provider_at(issuer: &str) -> OidcProvider {
        OidcProvider::new(OidcSettings {
            issuer: Issuer::parse(issuer).unwrap(),
            client_id: "client-id".into(),
            client_secret: "client-secret".into(),
            label: Label::parse("Example").unwrap(),
        })
        .unwrap()
    }

    fn discovery_at(base: &str) -> Discovery {
        let document = json!({
            "issuer": base,
            "authorization_endpoint": format!("{base}/authorize"),
            "token_endpoint": format!("{base}/token"),
            "jwks_uri": format!("{base}/jwks"),
            "userinfo_endpoint": format!("{base}/userinfo"),
        });
        discovery::validate(
            document.to_string().as_bytes(),
            &Issuer::parse(base).unwrap(),
            Transport::HTTPS_ONLY,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn every_call_to_the_issuer_offers_x25519mlkem768_first() {
        let sink = Sink::start();
        let base = format!("https://{}", sink.addr);
        let provider = provider_at(&base);
        let discovery = discovery_at(&base);
        let redirect = Url::parse("https://gw.example.test/auth/oidc/callback").unwrap();

        assert!(provider.state.discovery().await.is_none());
        assert!(provider.state.keys(&discovery).await.is_err());
        assert!(provider
            .redeem_code(
                &discovery,
                "code",
                &PkceCodeVerifier::new("verifier".into()),
                &redirect
            )
            .await
            .is_err());
        assert!(provider
            .userinfo(discovery.userinfo_endpoint.as_ref().unwrap(), "access")
            .await
            .is_err());

        let groups = sink.supported_groups_offers();
        assert_eq!(groups.len(), 4, "one ClientHello per call: {groups:?}");
        for offer in &groups {
            assert_eq!(
                offer.first(),
                Some(&NamedGroup::X25519MLKEM768),
                "{groups:?}"
            );
        }
        assert_eq!(
            sink.key_share_offers(),
            vec![
                vec![
                    (NamedGroup::X25519MLKEM768, 1184 + 32),
                    (NamedGroup::X25519, 32)
                ];
                4
            ]
        );
        assert_eq!(sink.alpn_offers(), vec![vec!["http/1.1".to_string()]; 4]);
    }

    /// A loopback TLS server presenting a leaf under a CA no store holds.
    fn untrusted_tls_server() -> std::net::SocketAddr {
        use chan_tls::rustls;
        let ca = pki::ca("untrusted test CA");
        let leaf = pki::leaf(&ca);
        let config = Arc::new(
            rustls::ServerConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![leaf.cert.clone()], leaf.key.clone_key())
            .unwrap(),
        );
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut tcp) = stream else { continue };
                let mut connection = rustls::ServerConnection::new(Arc::clone(&config)).unwrap();
                while connection.is_handshaking() {
                    if connection.complete_io(&mut tcp).is_err() {
                        break;
                    }
                }
            }
        });
        addr
    }

    /// A plain-HTTP server that answers every request with a chunked body
    /// that never ends, so no length is known before the body is read.
    fn endless_chunked_server() -> std::net::SocketAddr {
        use std::io::{Read, Write};
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut tcp) = stream else { continue };
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && tcp.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
                }
                let _ = tcp.write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                      transfer-encoding: chunked\r\n\r\n",
                );
                let chunk = format!("400\r\n{}\r\n", " ".repeat(0x400));
                // Ends when the client hangs up.
                while tcp.write_all(chunk.as_bytes()).is_ok() {}
            }
        });
        addr
    }

    #[tokio::test]
    async fn a_chunked_body_is_cut_off_at_the_cap() {
        let addr = endless_chunked_server();
        let outbound = Outbound::new().unwrap();
        let fetched = outbound
            .get_json(
                &Url::parse(&format!("http://{addr}/jwks")).unwrap(),
                None,
                Duration::from_secs(5),
                4096,
            )
            .await;
        assert_eq!(fetched.err(), Some(FetchError::TooLarge));
    }

    #[tokio::test]
    async fn a_tls_failure_is_told_apart_from_a_timeout_and_a_refused_connection() {
        let outbound = Outbound::new().unwrap();
        let get = |url: String, timeout: Duration| {
            let outbound = outbound.clone();
            async move {
                outbound
                    .get_json(&Url::parse(&url).unwrap(), None, timeout, 1024)
                    .await
                    .err()
            }
        };

        let tls = untrusted_tls_server();
        assert_eq!(
            get(format!("https://{tls}/x"), Duration::from_secs(5)).await,
            Some(FetchError::Tls)
        );

        // Accepts and never answers.
        let silent = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let silent_addr = silent.local_addr().unwrap();
        assert_eq!(
            get(
                format!("https://{silent_addr}/x"),
                Duration::from_millis(300)
            )
            .await,
            Some(FetchError::Timeout)
        );
        drop(silent);

        // Nothing listens.
        let closed = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let closed_addr = closed.local_addr().unwrap();
        drop(closed);
        assert_eq!(
            get(format!("https://{closed_addr}/x"), Duration::from_secs(5)).await,
            Some(FetchError::Connect)
        );
    }
}
