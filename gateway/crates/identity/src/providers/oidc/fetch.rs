//! The one HTTP client the OpenID Connect provider reaches its issuer with:
//! discovery, the key set, the token endpoint and userinfo.
//!
//! It verifies the issuer with chan-tls's trust decision, so an issuer
//! behind a private CA verifies once that CA is in the system store or in
//! the bundle `SSL_CERT_FILE` names, and its handshakes lead with
//! X25519MLKEM768. It follows no redirect, bounds every call by a timeout
//! that covers the body, and stops reading a body at a size cap.

use std::time::Duration;

use reqwest::header::{HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use reqwest::{redirect, RequestBuilder, StatusCode};
use url::Url;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const USER_AGENT: &str = "chan-gateway-identity";

/// A response read in full within its cap.
pub(super) struct Fetched {
    pub(super) status: StatusCode,
    pub(super) content_type: Option<String>,
    pub(super) body: Vec<u8>,
}

/// Why a call to the issuer failed, logged by [`FetchError::code`]. None of
/// these carry a URL, a header or a body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FetchError {
    /// The call did not finish within its timeout.
    Timeout,
    /// The TLS handshake with the issuer failed: an untrusted certificate,
    /// or a server or appliance that refused the ClientHello.
    Tls,
    /// No connection: refused, unreachable, or a name that does not resolve.
    Connect,
    /// The body grew past the cap.
    TooLarge,
    /// The issuer answered with a status this call does not accept.
    Status(StatusCode),
    /// Anything else in transport, such as a connection cut mid-body.
    Transport,
}

impl FetchError {
    /// The reason code; a status is logged beside it in its own field.
    pub(super) fn code(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Tls => "tls_handshake_failed",
            Self::Connect => "connect_failed",
            Self::TooLarge => "response_too_large",
            Self::Status(_) => "http_status",
            Self::Transport => "transport_error",
        }
    }

    fn from_reqwest(error: &reqwest::Error) -> Self {
        if is_tls_failure(error) {
            Self::Tls
        } else if error.is_timeout() {
            Self::Timeout
        } else if error.is_connect() {
            Self::Connect
        } else {
            Self::Transport
        }
    }
}

/// True when a rustls error sits anywhere in `error`'s chain. The TLS
/// connector reports a failed handshake as an `io::Error` wrapping the
/// rustls error, and `io::Error::source` skips the error it wraps, so the
/// walk looks inside each `io::Error` as well.
fn is_tls_failure(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut next = Some(error);
    while let Some(current) = next {
        if current.is::<chan_tls::rustls::Error>() {
            return true;
        }
        if let Some(inner) = current
            .downcast_ref::<std::io::Error>()
            .and_then(|io| io.get_ref())
        {
            if is_tls_failure(inner) {
                return true;
            }
        }
        next = current.source();
    }
    false
}

/// The issuer client. Cheap to clone.
#[derive(Clone)]
pub(super) struct Outbound {
    client: reqwest::Client,
}

impl Outbound {
    pub(super) fn new() -> anyhow::Result<Self> {
        let mut tls = chan_tls::client_config()
            .map_err(|e| anyhow::anyhow!("building the TLS trust for the OIDC issuer: {e}"))?;
        // reqwest uses a preconfigured config as it is, ALPN included, and
        // this build has no HTTP/2.
        tls.alpn_protocols = vec![b"http/1.1".to_vec()];
        let client = reqwest::Client::builder()
            .use_preconfigured_tls(tls)
            .connect_timeout(CONNECT_TIMEOUT)
            // A redirect would carry the code, the client secret or the
            // access token to wherever the answer points.
            .redirect(redirect::Policy::none())
            .user_agent(USER_AGENT)
            .build()?;
        Ok(Self { client })
    }

    /// `GET url` for a JSON document, with a bearer when given. Any status
    /// but 200 is an error.
    pub(super) async fn get_json(
        &self,
        url: &Url,
        bearer: Option<&str>,
        timeout: Duration,
        cap: usize,
    ) -> Result<Fetched, FetchError> {
        let mut request = self
            .client
            .get(url.clone())
            .header(ACCEPT, "application/json");
        if let Some(token) = bearer {
            let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|_| FetchError::Transport)?;
            value.set_sensitive(true);
            request = request.header(AUTHORIZATION, value);
        }
        let fetched = send(request, timeout, cap).await?;
        if fetched.status != StatusCode::OK {
            return Err(FetchError::Status(fetched.status));
        }
        Ok(fetched)
    }

    /// `POST url` with a form body and an optional `Authorization` value.
    /// The answer is returned whatever its status, so the caller can read
    /// an OAuth error code from it.
    pub(super) async fn post_form(
        &self,
        url: &Url,
        form: String,
        authorization: Option<HeaderValue>,
        timeout: Duration,
        cap: usize,
    ) -> Result<Fetched, FetchError> {
        let mut request = self
            .client
            .post(url.clone())
            .header(ACCEPT, "application/json")
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(form);
        if let Some(value) = authorization {
            request = request.header(AUTHORIZATION, value);
        }
        send(request, timeout, cap).await
    }
}

async fn send(
    request: RequestBuilder,
    timeout: Duration,
    cap: usize,
) -> Result<Fetched, FetchError> {
    let call = async {
        let mut response = request
            .send()
            .await
            .map_err(|e| FetchError::from_reqwest(&e))?;
        if response
            .content_length()
            .is_some_and(|length| length > cap as u64)
        {
            return Err(FetchError::TooLarge);
        }
        let status = response.status();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| FetchError::from_reqwest(&e))?
        {
            if body.len() + chunk.len() > cap {
                return Err(FetchError::TooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        Ok(Fetched {
            status,
            content_type,
            body,
        })
    };
    tokio::time::timeout(timeout, call)
        .await
        .map_err(|_| FetchError::Timeout)?
}
