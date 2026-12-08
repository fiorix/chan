//! ID token verification on ring: the JWS compact form, the issuer's key
//! set, and the claims a relying party of the authorization code flow
//! checks.
//!
//! The header and the claims are typed structs without `flatten`, so a key
//! that appears twice is a parse error rather than the last value winning.
//! Every refusal is a [`Refusal`], logged by its code; nothing here keeps or
//! formats token content or a parser's message, which can quote the value it
//! choked on.
//!
//! Left out on purpose: `typ` (no other JWT reaches this code), `at_hash`
//! and `c_hash` (the token is read over TLS from the token endpoint, not
//! from the browser), `auth_time` and `acr` (no `max_age` or ACR is asked
//! for), and the RFC 9207 `iss` callback parameter (each provider has its
//! own redirect URI and the callback checks the pending provider, which is
//! the mix-up defence).

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ring::signature::{self, RsaPublicKeyComponents, UnparsedPublicKey};
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Deserializer};
use subtle::ConstantTimeEq;

/// How far ahead of this host's clock `iat` and `nbf` may be: the issuer's
/// clock may run a little fast. `exp` gets no allowance.
const CLOCK_SKEW_SECS: f64 = 60.0;

/// The longest `sub` kept: it becomes part of the stored identity key, whose
/// unique index entry should stay small.
const MAX_SUB_BYTES: usize = 255;

/// The shortest RSA modulus ring's RS256 verification accepts, measured as
/// ring measures it: in whole bytes, so a 2048-bit floor rounded up.
const MIN_RSA_MODULUS_BYTES: usize = 256;

/// Why an ID token was refused, logged by [`Refusal::code`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Refusal {
    /// Not three base64url segments without padding.
    Malformed,
    /// The header is not a JSON object of the expected shape.
    HeaderUnreadable,
    /// `alg` is not RS256, ES256 or EdDSA (`none` and every HMAC included).
    AlgNotAllowed,
    /// The header names critical extensions, none of which are understood.
    CritPresent,
    /// No key in the set fits the header.
    NoUsableKey,
    /// More than one key in the set fits the header.
    AmbiguousKey,
    SignatureInvalid,
    /// The claims are not a JSON object of the expected shape.
    ClaimsUnreadable,
    IssMismatch,
    AudMismatch,
    AzpMismatch,
    Expired,
    IssuedInFuture,
    NotYetValid,
    NonceMissing,
    NonceMismatch,
    SubInvalid,
}

impl Refusal {
    pub(super) fn code(self) -> &'static str {
        match self {
            Self::Malformed => "malformed_token",
            Self::HeaderUnreadable => "header_unreadable",
            Self::AlgNotAllowed => "alg_not_allowed",
            Self::CritPresent => "crit_present",
            Self::NoUsableKey => "no_usable_key",
            Self::AmbiguousKey => "ambiguous_key",
            Self::SignatureInvalid => "signature_invalid",
            Self::ClaimsUnreadable => "claims_unreadable",
            Self::IssMismatch => "iss_mismatch",
            Self::AudMismatch => "aud_mismatch",
            Self::AzpMismatch => "azp_mismatch",
            Self::Expired => "expired",
            Self::IssuedInFuture => "iat_in_future",
            Self::NotYetValid => "nbf_in_future",
            Self::NonceMissing => "nonce_missing",
            Self::NonceMismatch => "nonce_mismatch",
            Self::SubInvalid => "sub_invalid",
        }
    }
}

/// The signature algorithms accepted. An HMAC algorithm has no variant, so
/// a token cannot steer verification onto a shared secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Alg {
    Rs256,
    Es256,
    EdDsa,
}

impl Alg {
    fn parse(name: &str) -> Option<Self> {
        match name {
            "RS256" => Some(Self::Rs256),
            "ES256" => Some(Self::Es256),
            "EdDSA" => Some(Self::EdDsa),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Rs256 => "RS256",
            Self::Es256 => "ES256",
            Self::EdDsa => "EdDSA",
        }
    }
}

/// Deserialize a JSON object into `T`, or `None`. serde would also fill a
/// struct from a JSON array by position, and JOSE headers, claims sets and
/// the issuer's documents are objects. The parser's error is dropped: it can
/// quote the value it refused.
pub(super) fn from_object<T: DeserializeOwned>(bytes: &[u8]) -> Option<T> {
    let first = bytes.iter().find(|b| !b.is_ascii_whitespace())?;
    if *first != b'{' {
        return None;
    }
    serde_json::from_slice(bytes).ok()
}

/// True for a field that is present with any value, `null` included.
fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    IgnoredAny::deserialize(deserializer)?;
    Ok(true)
}

#[derive(Deserialize)]
struct Header {
    alg: String,
    #[serde(default)]
    kid: Option<String>,
    #[serde(default, deserialize_with = "present")]
    crit: bool,
}

/// A compact JWS split and decoded, with an acceptable header and a
/// signature not yet checked. Its claims are read only from the
/// [`Verified`] that [`Compact::verify_signature`] returns.
pub(super) struct Compact<'a> {
    pub(super) alg: Alg,
    pub(super) kid: Option<String>,
    signing_input: &'a [u8],
    payload: Vec<u8>,
    signature: Vec<u8>,
}

impl<'a> Compact<'a> {
    /// Split `token` into its three segments and read the header. `jku`,
    /// `jwk`, `x5u` and `x5c` are never read: keys come only from the
    /// issuer's advertised set.
    pub(super) fn parse(token: &'a str) -> Result<Self, Refusal> {
        let mut segments = token.split('.');
        let (Some(header), Some(payload), Some(signature), None) = (
            segments.next(),
            segments.next(),
            segments.next(),
            segments.next(),
        ) else {
            return Err(Refusal::Malformed);
        };
        // URL_SAFE_NO_PAD refuses padding and non-canonical trailing bits.
        let decode = |segment: &str| {
            URL_SAFE_NO_PAD
                .decode(segment)
                .map_err(|_| Refusal::Malformed)
        };
        let header_json = decode(header)?;
        let payload_json = decode(payload)?;
        let signature_bytes = decode(signature)?;
        let parsed: Header = from_object(&header_json).ok_or(Refusal::HeaderUnreadable)?;
        let alg = Alg::parse(&parsed.alg).ok_or(Refusal::AlgNotAllowed)?;
        if parsed.crit {
            return Err(Refusal::CritPresent);
        }
        // The signing input is the first two segments as sent, with the dot
        // between them.
        let signing_input = &token.as_bytes()[..header.len() + 1 + payload.len()];
        Ok(Self {
            alg,
            kid: parsed.kid,
            signing_input,
            payload: payload_json,
            signature: signature_bytes,
        })
    }

    /// Check the signature with `key`, which [`KeySet::select`] chose for
    /// this header, and hand over the payload it covers.
    pub(super) fn verify_signature(self, key: &Jwk) -> Result<Verified, Refusal> {
        // Selection binds the key's type to the header's algorithm; checking
        // again here keeps a caller that skipped selection from verifying an
        // RS256 header with an Ed25519 key.
        if !key.material.fits(self.alg) {
            return Err(Refusal::SignatureInvalid);
        }
        let verified = match &key.material {
            Material::Rsa { n, e } => RsaPublicKeyComponents { n, e }
                .verify(
                    &signature::RSA_PKCS1_2048_8192_SHA256,
                    self.signing_input,
                    &self.signature,
                )
                .is_ok(),
            Material::P256 { point } => {
                UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_FIXED, point)
                    .verify(self.signing_input, &self.signature)
                    .is_ok()
            }
            Material::Ed25519 { x } => UnparsedPublicKey::new(&signature::ED25519, x)
                .verify(self.signing_input, &self.signature)
                .is_ok(),
        };
        if verified {
            Ok(Verified {
                payload: self.payload,
            })
        } else {
            Err(Refusal::SignatureInvalid)
        }
    }
}

/// The payload of a token whose signature checked out: the only way to its
/// claims.
pub(super) struct Verified {
    payload: Vec<u8>,
}

impl Verified {
    /// Read and check the claims.
    pub(super) fn claims(&self, expected: &Expected<'_>) -> Result<IdClaims, Refusal> {
        let claims: RawClaims = from_object(&self.payload).ok_or(Refusal::ClaimsUnreadable)?;
        claims.check(expected)
    }
}

/// One usable public key from the issuer's set.
#[derive(Debug)]
pub(super) struct Jwk {
    kid: Option<String>,
    use_: Option<String>,
    key_ops: Option<Vec<String>>,
    alg: Option<String>,
    material: Material,
}

#[derive(Debug)]
enum Material {
    /// Big-endian modulus and exponent with leading zero bytes stripped:
    /// ring refuses a component that has them, and some encoders write one.
    Rsa {
        n: Vec<u8>,
        e: Vec<u8>,
    },
    /// The uncompressed point `0x04 || x || y`.
    P256 {
        point: Vec<u8>,
    },
    Ed25519 {
        x: Vec<u8>,
    },
}

impl Material {
    fn fits(&self, alg: Alg) -> bool {
        matches!(
            (self, alg),
            (Self::Rsa { .. }, Alg::Rs256)
                | (Self::P256 { .. }, Alg::Es256)
                | (Self::Ed25519 { .. }, Alg::EdDsa)
        )
    }
}

#[derive(Deserialize)]
struct RawJwk {
    kty: String,
    #[serde(default)]
    kid: Option<String>,
    #[serde(default, rename = "use")]
    use_: Option<String>,
    #[serde(default)]
    key_ops: Option<Vec<String>>,
    #[serde(default)]
    alg: Option<String>,
    #[serde(default)]
    crv: Option<String>,
    #[serde(default)]
    n: Option<String>,
    #[serde(default)]
    e: Option<String>,
    #[serde(default)]
    x: Option<String>,
    #[serde(default)]
    y: Option<String>,
}

impl RawJwk {
    /// The key this entry describes, or `None` for one this code cannot use:
    /// another key type or curve (Ed448 and P-384 included), a missing or
    /// badly encoded component, a coordinate of the wrong length.
    fn usable(self) -> Option<Jwk> {
        let decode = |value: Option<String>| URL_SAFE_NO_PAD.decode(value?).ok();
        let material = match (self.kty.as_str(), self.crv.as_deref()) {
            ("RSA", _) => {
                let n = strip_leading_zeros(decode(self.n)?);
                let e = strip_leading_zeros(decode(self.e)?);
                // ring rounds a modulus up to whole bytes and verifies none
                // shorter than 256 of them, so a shorter key reads as no
                // usable key and not as a bad signature. A 256-byte modulus
                // with its top bit clear is one ring verifies, so it stays.
                if n.len() < MIN_RSA_MODULUS_BYTES || e.is_empty() {
                    return None;
                }
                Material::Rsa { n, e }
            }
            ("EC", Some("P-256")) => {
                let (x, y) = (decode(self.x)?, decode(self.y)?);
                if x.len() != 32 || y.len() != 32 {
                    return None;
                }
                let mut point = Vec::with_capacity(65);
                point.push(0x04);
                point.extend_from_slice(&x);
                point.extend_from_slice(&y);
                Material::P256 { point }
            }
            ("OKP", Some("Ed25519")) => {
                let x = decode(self.x)?;
                if x.len() != 32 {
                    return None;
                }
                Material::Ed25519 { x }
            }
            _ => return None,
        };
        Some(Jwk {
            kid: self.kid,
            use_: self.use_,
            key_ops: self.key_ops,
            alg: self.alg,
            material,
        })
    }
}

fn strip_leading_zeros(mut bytes: Vec<u8>) -> Vec<u8> {
    let zeros = bytes.iter().take_while(|b| **b == 0).count();
    bytes.drain(..zeros);
    bytes
}

impl Jwk {
    fn fits(&self, alg: Alg, kid: Option<&str>) -> bool {
        kid.is_none_or(|kid| self.kid.as_deref() == Some(kid))
            && self.material.fits(alg)
            && self.use_.as_deref().is_none_or(|use_| use_ == "sig")
            && self
                .key_ops
                .as_ref()
                .is_none_or(|ops| ops.iter().any(|op| op == "verify"))
            && self.alg.as_deref().is_none_or(|name| name == alg.name())
    }
}

/// The issuer's signing keys, as far as this code can use them.
#[derive(Debug)]
pub(super) struct KeySet {
    keys: Vec<Jwk>,
}

#[derive(Deserialize)]
struct RawKeySet {
    keys: Vec<serde_json::Value>,
}

impl KeySet {
    /// Read a JWK Set document. An entry that does not parse or that this
    /// code cannot use is skipped (RFC 7517 section 5), so one encryption
    /// key or unsupported curve does not sink the set; `None` only when the
    /// document itself is not a key set.
    pub(super) fn parse(document: &[u8]) -> Option<Self> {
        let raw: RawKeySet = from_object(document)?;
        let keys = raw
            .keys
            .into_iter()
            .filter_map(|entry| serde_json::from_value::<RawJwk>(entry).ok()?.usable())
            .collect();
        Some(Self { keys })
    }

    /// The one key that fits the header: its `kid` when the header names
    /// one, a type and curve for the algorithm, `use` absent or `sig`,
    /// `key_ops` absent or with `verify`, `alg` absent or the header's.
    pub(super) fn select(&self, alg: Alg, kid: Option<&str>) -> Result<&Jwk, Refusal> {
        let mut fitting = self.keys.iter().filter(|key| key.fits(alg, kid));
        match (fitting.next(), fitting.next()) {
            (Some(key), None) => Ok(key),
            (None, _) => Err(Refusal::NoUsableKey),
            (Some(_), Some(_)) => Err(Refusal::AmbiguousKey),
        }
    }
}

/// What the claims must match.
pub(super) struct Expected<'a> {
    /// The configured issuer, compared as the raw string.
    pub(super) issuer: &'a str,
    pub(super) client_id: &'a str,
    /// The nonce stored with this flow's pending sign-in.
    pub(super) nonce: &'a str,
    /// Seconds since the Unix epoch.
    pub(super) now: f64,
}

/// The claims a verified ID token carries for the sign-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct IdClaims {
    pub(super) sub: String,
    pub(super) email: Option<String>,
    /// True only for the JSON value `true`.
    pub(super) email_verified: bool,
    pub(super) name: Option<String>,
    pub(super) preferred_username: Option<String>,
    pub(super) picture: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Audience {
    One(String),
    Many(Vec<String>),
}

/// The claims as sent. A NumericDate is a JSON number, integer or not
/// (RFC 7519 section 2), so the dates read as `f64` and a string refuses.
/// `email` must be a string, `null` or absent, so another type refuses the
/// token; the other profile claims are read as any JSON value, so a stray
/// type there only drops that claim.
#[derive(Deserialize)]
struct RawClaims {
    iss: String,
    sub: String,
    aud: Audience,
    #[serde(default)]
    azp: Option<String>,
    exp: f64,
    iat: f64,
    #[serde(default)]
    nbf: Option<f64>,
    #[serde(default)]
    nonce: Option<String>,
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

impl RawClaims {
    fn check(self, expected: &Expected<'_>) -> Result<IdClaims, Refusal> {
        if self.iss != expected.issuer {
            return Err(Refusal::IssMismatch);
        }
        let audiences = match &self.aud {
            Audience::One(aud) => std::slice::from_ref(aud),
            Audience::Many(auds) => auds.as_slice(),
        };
        if !audiences.iter().any(|aud| aud == expected.client_id) {
            return Err(Refusal::AudMismatch);
        }
        // With several audiences the token must say it was issued to this
        // client, and an `azp` naming another party refuses at any count.
        match self.azp.as_deref() {
            Some(azp) if azp != expected.client_id => return Err(Refusal::AzpMismatch),
            None if audiences.len() > 1 => return Err(Refusal::AzpMismatch),
            _ => {}
        }
        if self.exp <= expected.now {
            return Err(Refusal::Expired);
        }
        if self.iat > expected.now + CLOCK_SKEW_SECS {
            return Err(Refusal::IssuedInFuture);
        }
        if self
            .nbf
            .is_some_and(|nbf| nbf > expected.now + CLOCK_SKEW_SECS)
        {
            return Err(Refusal::NotYetValid);
        }
        let nonce = self.nonce.ok_or(Refusal::NonceMissing)?;
        if !bool::from(nonce.as_bytes().ct_eq(expected.nonce.as_bytes())) {
            return Err(Refusal::NonceMismatch);
        }
        if self.sub.is_empty() || self.sub.len() > MAX_SUB_BYTES {
            return Err(Refusal::SubInvalid);
        }
        Ok(IdClaims {
            sub: self.sub,
            email: self.email,
            email_verified: is_true(self.email_verified.as_ref()),
            name: string_claim(self.name),
            preferred_username: string_claim(self.preferred_username),
            picture: string_claim(self.picture),
        })
    }
}

/// True only for the JSON value `true`: a string "true" or an absent flag
/// leaves the email unverified.
pub(super) fn is_true(value: Option<&serde_json::Value>) -> bool {
    matches!(value, Some(serde_json::Value::Bool(true)))
}

/// A profile claim's string value; another type reads as absent.
pub(super) fn string_claim(value: Option<serde_json::Value>) -> Option<String> {
    match value {
        Some(serde_json::Value::String(text)) => Some(text),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::*;
    use crate::providers::oidc::testing::{encode_segment, TestKey};

    const ISSUER: &str = "https://idp.example.test/realms/chan";
    const CLIENT: &str = "chan-gateway";
    const NONCE: &str = "n-0S6_WzA2Mj";
    const NOW: f64 = 1_800_000_000.0;

    fn expected() -> Expected<'static> {
        Expected {
            issuer: ISSUER,
            client_id: CLIENT,
            nonce: NONCE,
            now: NOW,
        }
    }

    fn claims() -> Value {
        json!({
            "iss": ISSUER,
            "sub": "248289761001",
            "aud": CLIENT,
            "exp": NOW + 300.0,
            "iat": NOW,
            "nonce": NONCE,
            "email": "olivia@example.test",
            "email_verified": true,
            "name": "Olivia",
        })
    }

    fn set(keys: &[Value]) -> KeySet {
        KeySet::parse(json!({ "keys": keys }).to_string().as_bytes()).expect("a key set")
    }

    /// Verify `token` against `keys` the way the provider does.
    fn verify(token: &str, keys: &KeySet) -> Result<IdClaims, Refusal> {
        let compact = Compact::parse(token)?;
        let key = keys.select(compact.alg, compact.kid.as_deref())?;
        compact.verify_signature(key)?.claims(&expected())
    }

    fn with(mut claims: Value, name: &str, value: Value) -> Value {
        claims[name] = value;
        claims
    }

    fn without(mut claims: Value, name: &str) -> Value {
        claims.as_object_mut().unwrap().remove(name);
        claims
    }

    #[test]
    fn each_algorithm_verifies_with_its_key() {
        for key in [TestKey::rsa(), TestKey::p256(), TestKey::ed25519()] {
            let keys = set(&[key.jwk("k1")]);
            let token = key.sign("k1", &claims());
            let verified = verify(&token, &keys).unwrap_or_else(|r| panic!("{}: {r:?}", key.alg()));
            assert_eq!(verified.sub, "248289761001");
            assert_eq!(verified.email.as_deref(), Some("olivia@example.test"));
            assert!(verified.email_verified);
            assert_eq!(verified.name.as_deref(), Some("Olivia"));
        }
    }

    #[test]
    fn an_rsa_key_with_leading_zero_bytes_verifies() {
        let key = TestKey::rsa();
        let keys = set(&[key.jwk_with_leading_zeros("k1")]);
        assert!(verify(&key.sign("k1", &claims()), &keys).is_ok());
    }

    #[test]
    fn an_rsa_modulus_under_256_bytes_is_no_usable_key() {
        let key = TestKey::rsa();
        let token = key.sign("k1", &claims());
        let modulus = |jwk: &Value| URL_SAFE_NO_PAD.decode(jwk["n"].as_str().unwrap()).unwrap();
        let full = key.jwk("k1");
        let n = modulus(&full);
        assert_eq!(n.len(), 256);
        let with_modulus = |n: &[u8]| {
            let mut jwk = full.clone();
            jwk["n"] = json!(URL_SAFE_NO_PAD.encode(n));
            jwk
        };
        // 255 and 128 bytes: shorter than any modulus ring verifies.
        for short in [&n[1..], &n[128..]] {
            let keys = set(&[with_modulus(short)]);
            assert_eq!(verify(&token, &keys), Err(Refusal::NoUsableKey), "{keys:?}");
        }
        // 256 bytes with the top bit clear, 2047 bits: ring verifies such a
        // modulus, so the key is used and only this token's signature,
        // made by another modulus, fails.
        let mut top_bit_clear = n.clone();
        top_bit_clear[0] &= 0x7f;
        let keys = set(&[with_modulus(&top_bit_clear)]);
        assert_eq!(verify(&token, &keys), Err(Refusal::SignatureInvalid));
        assert_eq!(verify(&token, &set(&[full])).map(|_| ()), Ok(()));
    }

    #[test]
    fn a_tampered_payload_or_signature_refuses() {
        let key = TestKey::ed25519();
        let keys = set(&[key.jwk("k1")]);
        let token = key.sign("k1", &claims());
        let (head, signature) = token.rsplit_once('.').unwrap();
        let (header, _) = head.split_once('.').unwrap();
        let forged = format!(
            "{header}.{}.{signature}",
            encode_segment(&with(claims(), "sub", json!("someone-else")).to_string())
        );
        assert_eq!(verify(&forged, &keys), Err(Refusal::SignatureInvalid));

        let other = TestKey::ed25519().sign("k1", &claims());
        let (_, foreign_signature) = other.rsplit_once('.').unwrap();
        assert_eq!(
            verify(&format!("{head}.{foreign_signature}"), &keys),
            Err(Refusal::SignatureInvalid)
        );
    }

    #[test]
    fn a_token_signed_by_another_key_with_the_same_kid_refuses() {
        let keys = set(&[TestKey::p256().jwk("k1")]);
        let token = TestKey::p256().sign("k1", &claims());
        assert_eq!(verify(&token, &keys), Err(Refusal::SignatureInvalid));
    }

    #[test]
    fn none_and_hmac_algorithms_refuse_before_any_key_is_read() {
        let key = TestKey::ed25519();
        let payload = encode_segment(&claims().to_string());
        for alg in [
            "none", "HS256", "HS384", "HS512", "RS384", "PS256", "ES384", "Ed25519", "",
        ] {
            let header = encode_segment(&json!({ "alg": alg, "kid": "k1" }).to_string());
            for signature in ["", "c2lnbmF0dXJl"] {
                let token = format!("{header}.{payload}.{signature}");
                assert_eq!(
                    Compact::parse(&token).err(),
                    Some(Refusal::AlgNotAllowed),
                    "{alg}"
                );
            }
        }
        // An HS256 token keyed with the public key's bytes, the classic
        // confusion, refuses on the algorithm.
        let header = encode_segment(&json!({ "alg": "HS256" }).to_string());
        let signing_input = format!("{header}.{payload}");
        let mac = ring::hmac::sign(
            &ring::hmac::Key::new(
                ring::hmac::HMAC_SHA256,
                key.jwk("k1").to_string().as_bytes(),
            ),
            signing_input.as_bytes(),
        );
        let token = format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(mac.as_ref()));
        assert_eq!(Compact::parse(&token).err(), Some(Refusal::AlgNotAllowed));
    }

    #[test]
    fn a_crit_header_refuses_whatever_its_value() {
        let key = TestKey::ed25519();
        for crit in [json!(["exp"]), json!([]), Value::Null] {
            let token = key.sign_with_header(
                &json!({ "alg": "EdDSA", "kid": "k1", "crit": crit }).to_string(),
                &claims().to_string(),
            );
            assert_eq!(
                Compact::parse(&token).err(),
                Some(Refusal::CritPresent),
                "{crit}"
            );
        }
    }

    #[test]
    fn header_keys_that_name_other_keys_are_never_used() {
        // A `jwk` in the header names an attacker's key; verification still
        // uses only the set, so the attacker's signature refuses.
        let attacker = TestKey::ed25519();
        let keys = set(&[TestKey::ed25519().jwk("k1")]);
        let token = attacker.sign_with_header(
            &json!({
                "alg": "EdDSA",
                "kid": "k1",
                "jwk": attacker.jwk("k1"),
                "jku": "https://attacker.example/jwks",
                "x5u": "https://attacker.example/x5u",
                "x5c": ["AAAA"],
            })
            .to_string(),
            &claims().to_string(),
        );
        assert_eq!(verify(&token, &keys), Err(Refusal::SignatureInvalid));
    }

    #[test]
    fn malformed_compact_forms_refuse() {
        let key = TestKey::ed25519();
        let token = key.sign("k1", &claims());
        let padded = {
            let (head, signature) = token.rsplit_once('.').unwrap();
            format!("{head}.{signature}==")
        };
        for bad in [
            String::new(),
            "a.b".to_string(),
            format!("{token}.extra"),
            token.replacen('.', "..", 1),
            padded,
            format!("+{token}"),
            format!("{} {}", &token[..10], &token[10..]),
        ] {
            assert!(
                matches!(
                    Compact::parse(&bad).err(),
                    Some(Refusal::Malformed | Refusal::HeaderUnreadable)
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn header_and_claims_must_be_json_objects_without_repeated_keys() {
        let key = TestKey::ed25519();
        let keys = set(&[key.jwk("k1")]);
        let token = key.sign_with_header(r#"["EdDSA", "k1"]"#, &claims().to_string());
        assert_eq!(
            Compact::parse(&token).err(),
            Some(Refusal::HeaderUnreadable)
        );
        let token = key.sign_with_header(
            r#"{"alg":"RS256","alg":"EdDSA","kid":"k1"}"#,
            &claims().to_string(),
        );
        assert_eq!(
            Compact::parse(&token).err(),
            Some(Refusal::HeaderUnreadable)
        );

        // A repeated claim key refuses even though the signature is good:
        // a reader that kept the last value would see the second `sub`.
        let body = claims().to_string();
        let duplicated = format!(r#"{{"sub":"victim",{}"#, &body[1..]);
        let token = key.sign_with_header(r#"{"alg":"EdDSA","kid":"k1"}"#, &duplicated);
        assert_eq!(verify(&token, &keys), Err(Refusal::ClaimsUnreadable));
        let token = key.sign_with_header(r#"{"alg":"EdDSA","kid":"k1"}"#, r#"["x"]"#);
        assert_eq!(verify(&token, &keys), Err(Refusal::ClaimsUnreadable));
    }

    #[test]
    fn each_claim_rule_refuses() {
        let key = TestKey::ed25519();
        let keys = set(&[key.jwk("k1")]);
        let check = |claims: Value| verify(&key.sign("k1", &claims), &keys);
        let cases = [
            (
                with(
                    claims(),
                    "iss",
                    json!("https://idp.example.test/realms/chan/"),
                ),
                Refusal::IssMismatch,
            ),
            (
                with(
                    claims(),
                    "iss",
                    json!("https://evil.example.test/realms/chan"),
                ),
                Refusal::IssMismatch,
            ),
            (
                with(claims(), "aud", json!("another-client")),
                Refusal::AudMismatch,
            ),
            (with(claims(), "aud", json!([])), Refusal::AudMismatch),
            (
                with(claims(), "aud", json!(["another-client", "third"])),
                Refusal::AudMismatch,
            ),
            (
                with(claims(), "aud", json!([CLIENT, "another-client"])),
                Refusal::AzpMismatch,
            ),
            (
                with(
                    with(claims(), "aud", json!([CLIENT, "another-client"])),
                    "azp",
                    json!("another-client"),
                ),
                Refusal::AzpMismatch,
            ),
            (
                with(claims(), "azp", json!("another-client")),
                Refusal::AzpMismatch,
            ),
            (with(claims(), "exp", json!(NOW)), Refusal::Expired),
            (with(claims(), "exp", json!(NOW - 0.5)), Refusal::Expired),
            (
                with(claims(), "exp", json!("1900000000")),
                Refusal::ClaimsUnreadable,
            ),
            (without(claims(), "exp"), Refusal::ClaimsUnreadable),
            (
                with(claims(), "iat", json!(NOW + 61.0)),
                Refusal::IssuedInFuture,
            ),
            (without(claims(), "iat"), Refusal::ClaimsUnreadable),
            (
                with(claims(), "nbf", json!(NOW + 61.0)),
                Refusal::NotYetValid,
            ),
            (without(claims(), "nonce"), Refusal::NonceMissing),
            (with(claims(), "nonce", Value::Null), Refusal::NonceMissing),
            (
                with(claims(), "nonce", json!("n-0S6_WzA2Mk")),
                Refusal::NonceMismatch,
            ),
            (with(claims(), "nonce", json!("")), Refusal::NonceMismatch),
            (with(claims(), "sub", json!("")), Refusal::SubInvalid),
            (
                with(claims(), "sub", json!("x".repeat(256))),
                Refusal::SubInvalid,
            ),
            (
                with(claims(), "sub", json!(248289761001u64)),
                Refusal::ClaimsUnreadable,
            ),
            (without(claims(), "sub"), Refusal::ClaimsUnreadable),
            (without(claims(), "iss"), Refusal::ClaimsUnreadable),
            (without(claims(), "aud"), Refusal::ClaimsUnreadable),
            // An email of another type fails closed rather than dropping.
            (
                with(claims(), "email", json!(["olivia@example.test"])),
                Refusal::ClaimsUnreadable,
            ),
        ];
        for (claims, refusal) in cases {
            assert_eq!(check(claims.clone()), Err(refusal), "{claims}");
        }
    }

    #[test]
    fn claim_rules_accept_their_boundaries() {
        let key = TestKey::ed25519();
        let keys = set(&[key.jwk("k1")]);
        let check = |claims: Value| verify(&key.sign("k1", &claims), &keys);
        for claims in [
            with(claims(), "exp", json!(NOW + 0.25)),
            with(claims(), "exp", json!(1_800_000_300u64)),
            with(claims(), "iat", json!(NOW + 60.0)),
            with(claims(), "nbf", json!(NOW + 60.0)),
            with(claims(), "nbf", json!(NOW - 3600.0)),
            with(claims(), "aud", json!([CLIENT])),
            with(
                with(claims(), "aud", json!([CLIENT, "other"])),
                "azp",
                json!(CLIENT),
            ),
            with(claims(), "azp", json!(CLIENT)),
            with(claims(), "sub", json!("x".repeat(255))),
            with(claims(), "sub", json!(" padded ")),
        ] {
            assert!(check(claims.clone()).is_ok(), "{claims}");
        }
        assert_eq!(
            check(with(claims(), "sub", json!(" padded "))).unwrap().sub,
            " padded ",
            "sub is kept untrimmed"
        );
    }

    #[test]
    fn only_a_json_true_verifies_the_email() {
        let key = TestKey::ed25519();
        let keys = set(&[key.jwk("k1")]);
        let check = |claims: Value| verify(&key.sign("k1", &claims), &keys).unwrap();
        assert!(check(claims()).email_verified);
        for flag in [json!(false), json!("true"), json!(1), Value::Null] {
            assert!(
                !check(with(claims(), "email_verified", flag.clone())).email_verified,
                "{flag}"
            );
        }
        assert!(!check(without(claims(), "email_verified")).email_verified);
        // A stray type on a profile claim drops that claim only.
        let verified = check(with(claims(), "name", json!(42)));
        assert_eq!(verified.name, None);
        assert_eq!(verified.sub, "248289761001");
    }

    #[test]
    fn key_selection_filters_by_kid_type_use_ops_and_alg() {
        let ed = TestKey::ed25519();
        let p256 = TestKey::p256();
        let rsa = TestKey::rsa();
        let with_key = |mut jwk: Value, name: &str, value: Value| {
            jwk[name] = value;
            jwk
        };
        // An unusable key beside the good one is skipped, not fatal.
        let keys = set(&[
            json!({ "kty": "OKP", "crv": "Ed448", "x": "AAAA", "kid": "k1" }),
            json!({ "kty": "EC", "crv": "P-384", "x": "AAAA", "y": "AAAA", "kid": "k1" }),
            json!({ "kty": "oct", "k": "c2VjcmV0", "kid": "k1" }),
            with_key(p256.jwk("k1"), "x", json!("AAAA")),
            json!("not an object"),
            json!({ "kid": "k1" }),
            with_key(ed.jwk("k1"), "use", json!("enc")),
            ed.jwk("k1"),
        ]);
        assert!(verify(&ed.sign("k1", &claims()), &keys).is_ok());

        // Without a kid in the header, exactly one fitting key is required.
        let token = ed.sign_with_header(r#"{"alg":"EdDSA"}"#, &claims().to_string());
        assert!(verify(&token, &set(&[ed.jwk("k1"), p256.jwk("k2")])).is_ok());
        assert_eq!(
            verify(&token, &set(&[ed.jwk("k1"), TestKey::ed25519().jwk("k2")])),
            Err(Refusal::AmbiguousKey)
        );

        let token = ed.sign("k1", &claims());
        for (keys, refusal) in [
            (set(&[ed.jwk("k2")]), Refusal::NoUsableKey),
            (set(&[]), Refusal::NoUsableKey),
            (
                set(&[with_key(ed.jwk("k1"), "use", json!("enc"))]),
                Refusal::NoUsableKey,
            ),
            (
                set(&[with_key(ed.jwk("k1"), "key_ops", json!(["sign"]))]),
                Refusal::NoUsableKey,
            ),
            (
                set(&[with_key(ed.jwk("k1"), "alg", json!("ES256"))]),
                Refusal::NoUsableKey,
            ),
            (
                set(&[with_key(rsa.jwk("k1"), "alg", Value::Null)]),
                Refusal::NoUsableKey,
            ),
            (set(&[ed.jwk("k1"), ed.jwk("k1")]), Refusal::AmbiguousKey),
        ] {
            assert_eq!(verify(&token, &keys), Err(refusal), "{keys:?}");
        }
        for keys in [
            set(&[with_key(ed.jwk("k1"), "key_ops", json!(["verify", "sign"]))]),
            set(&[without(ed.jwk("k1"), "alg")]),
            set(&[without(ed.jwk("k1"), "use")]),
        ] {
            assert!(verify(&token, &keys).is_ok(), "{keys:?}");
        }
    }

    #[test]
    fn a_key_set_document_must_hold_a_keys_array() {
        assert!(KeySet::parse(br#"{"keys":[]}"#).is_some());
        for bad in [
            &b""[..],
            b"[]",
            br#"{"keys":{}}"#,
            br#"{"key":[]}"#,
            b"not json",
        ] {
            assert!(
                KeySet::parse(bad).is_none(),
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn verify_signature_refuses_a_key_of_another_type() {
        let ed = TestKey::ed25519();
        let keys = set(&[TestKey::p256().jwk("k1")]);
        let compact_token = ed.sign("k1", &claims());
        let compact = Compact::parse(&compact_token).unwrap();
        let p256_key = keys.select(Alg::Es256, Some("k1")).unwrap();
        assert_eq!(
            compact.verify_signature(p256_key).err(),
            Some(Refusal::SignatureInvalid)
        );
    }
}
