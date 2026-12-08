//! Signing keys and ID tokens for the tests of the OpenID Connect provider.
//! The P-256 and Ed25519 keys are generated at run time; ring cannot
//! generate RSA keys, so the RSA key is a committed test-only fixture made
//! with `openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048
//! -outform DER`.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ring::rand::SystemRandom;
use ring::rsa::PublicKeyComponents;
use ring::signature::{
    EcdsaKeyPair, Ed25519KeyPair, KeyPair, RsaKeyPair, ECDSA_P256_SHA256_FIXED_SIGNING,
    RSA_PKCS1_SHA256,
};
use serde_json::{json, Value};

const RSA_PKCS8: &[u8] = include_bytes!("../../../tests/fixtures/oidc-rsa-2048.pk8");

/// base64url without padding, as JWS segments are encoded.
pub fn encode_segment(text: &str) -> String {
    URL_SAFE_NO_PAD.encode(text)
}

fn encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// One signing key of a fake issuer.
pub enum TestKey {
    Rsa(RsaKeyPair),
    P256(EcdsaKeyPair),
    Ed25519(Ed25519KeyPair),
}

impl TestKey {
    /// The committed RSA 2048 key.
    pub fn rsa() -> Self {
        Self::Rsa(RsaKeyPair::from_pkcs8(RSA_PKCS8).expect("the RSA fixture is PKCS#8"))
    }

    /// A fresh P-256 key.
    pub fn p256() -> Self {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
            .expect("generate a P-256 key");
        Self::P256(
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
                .expect("read the P-256 key"),
        )
    }

    /// A fresh Ed25519 key.
    pub fn ed25519() -> Self {
        let pkcs8 =
            Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).expect("generate an Ed25519 key");
        Self::Ed25519(Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("read the Ed25519 key"))
    }

    /// The JWS `alg` this key signs with.
    pub fn alg(&self) -> &'static str {
        match self {
            Self::Rsa(_) => "RS256",
            Self::P256(_) => "ES256",
            Self::Ed25519(_) => "EdDSA",
        }
    }

    /// The public key as a JWK with `kid`, `use: sig` and `alg`.
    pub fn jwk(&self, kid: &str) -> Value {
        let mut jwk = match self {
            Self::Rsa(pair) => {
                let parts = PublicKeyComponents::<Vec<u8>>::from(pair.public());
                json!({ "kty": "RSA", "n": encode(&parts.n), "e": encode(&parts.e) })
            }
            Self::P256(pair) => {
                let point = pair.public_key().as_ref();
                json!({
                    "kty": "EC",
                    "crv": "P-256",
                    "x": encode(&point[1..33]),
                    "y": encode(&point[33..65]),
                })
            }
            Self::Ed25519(pair) => json!({
                "kty": "OKP",
                "crv": "Ed25519",
                "x": encode(pair.public_key().as_ref()),
            }),
        };
        jwk["kid"] = json!(kid);
        jwk["use"] = json!("sig");
        jwk["alg"] = json!(self.alg());
        jwk
    }

    /// [`TestKey::jwk`] with a zero byte before the RSA modulus and
    /// exponent, as some encoders write them. Other keys are unchanged.
    pub fn jwk_with_leading_zeros(&self, kid: &str) -> Value {
        let mut jwk = self.jwk(kid);
        if let Self::Rsa(pair) = self {
            let parts = PublicKeyComponents::<Vec<u8>>::from(pair.public());
            let padded = |bytes: &[u8]| {
                let mut out = vec![0u8];
                out.extend_from_slice(bytes);
                encode(&out)
            };
            jwk["n"] = json!(padded(&parts.n));
            jwk["e"] = json!(padded(&parts.e));
        }
        jwk
    }

    /// A compact JWS of `claims` with the header `{"alg", "kid", "typ"}`.
    pub fn sign(&self, kid: &str, claims: &Value) -> String {
        let header = json!({ "alg": self.alg(), "kid": kid, "typ": "JWT" });
        self.sign_with_header(&header.to_string(), &claims.to_string())
    }

    /// A compact JWS of the exact header and claims text given, for tokens
    /// a JSON serializer would not write (a repeated key, an array).
    pub fn sign_with_header(&self, header: &str, claims: &str) -> String {
        let signing_input = format!("{}.{}", encode_segment(header), encode_segment(claims));
        let signature = self.sign_bytes(signing_input.as_bytes());
        format!("{signing_input}.{}", encode(&signature))
    }

    fn sign_bytes(&self, message: &[u8]) -> Vec<u8> {
        let rng = SystemRandom::new();
        match self {
            Self::Rsa(pair) => {
                let mut signature = vec![0u8; pair.public().modulus_len()];
                pair.sign(&RSA_PKCS1_SHA256, &rng, message, &mut signature)
                    .expect("RSA signing");
                signature
            }
            Self::P256(pair) => pair
                .sign(&rng, message)
                .expect("P-256 signing")
                .as_ref()
                .to_vec(),
            Self::Ed25519(pair) => pair.sign(message).as_ref().to_vec(),
        }
    }
}
