//! Post-quantum hybrid key exchange (`X25519MLKEM768`) over `ring` and `ml-kem`.
//!
//! `ring` has no ML-KEM implementation, while switching `rustls` to a second C
//! crypto provider would link two native crypto libraries alongside crates that
//! pin `rustls/ring`. Implementing `SupportedKxGroup` for `X25519MLKEM768`
//! (`draft-ietf-tls-ecdhe-mlkem`) in pure Rust over `ml-kem` (FIPS 203) and
//! `ring`'s `X25519` keeps one native crypto library and builds identically on
//! every target.

use ml_kem::kem::{Decapsulate, Key, KeyExport};
use ml_kem::{DecapsulationKey768, EncapsulationKey768, Seed, B32};
use ring::rand::{SecureRandom, SystemRandom};
use rustls::crypto::ring::kx_group::X25519;
use rustls::crypto::{ActiveKeyExchange, CompletedKeyExchange, SharedSecret, SupportedKxGroup};
use rustls::ffdhe_groups::FfdheGroup;
use rustls::{Error, NamedGroup, PeerMisbehaved, ProtocolVersion};
use zeroize::Zeroize;

const X25519_LEN: usize = 32;
const MLKEM768_ENCAP_LEN: usize = 1184;
const MLKEM768_CIPHERTEXT_LEN: usize = 1088;
const CLIENT_SHARE_LEN: usize = MLKEM768_ENCAP_LEN + X25519_LEN;
const SERVER_SHARE_LEN: usize = MLKEM768_CIPHERTEXT_LEN + X25519_LEN;
const COMBINED_SECRET_LEN: usize = 64;

const INVALID_KEY_SHARE: Error = Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare);

/// Hybrid `X25519MLKEM768` (`0x11ec`) TLS 1.3 key exchange group.
///
/// Unlike `secp256r1MLKEM768`, `X25519MLKEM768` places the ML-KEM-768 share and
/// shared secret ahead of the X25519 share and shared secret on the wire.
pub(crate) static X25519MLKEM768: &dyn SupportedKxGroup = &X25519MlKem768;

#[derive(Debug)]
struct X25519MlKem768;

impl SupportedKxGroup for X25519MlKem768 {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let classical = X25519.start()?;
        let mut seed_bytes = [0u8; 64];
        SystemRandom::new()
            .fill(&mut seed_bytes)
            .map_err(|_| Error::General("CSPRNG failed during ML-KEM-768 key generation".into()))?;
        let mut seed = Seed::from(seed_bytes);
        seed_bytes.zeroize();
        let decaps_key = Box::new(DecapsulationKey768::from_seed(seed));
        seed.zeroize();

        let encaps_bytes = decaps_key.encapsulation_key().to_bytes();
        let mut combined_pub_key = Vec::with_capacity(CLIENT_SHARE_LEN);
        combined_pub_key.extend_from_slice(encaps_bytes.as_slice());
        combined_pub_key.extend_from_slice(classical.pub_key());

        Ok(Box::new(ActiveHybrid {
            classical,
            decaps_key,
            combined_pub_key,
        }))
    }

    fn start_and_complete(&self, client_share: &[u8]) -> Result<CompletedKeyExchange, Error> {
        if client_share.len() != CLIENT_SHARE_LEN {
            return Err(INVALID_KEY_SHARE);
        }
        let (pq_share, classical_share) = client_share.split_at(MLKEM768_ENCAP_LEN);

        let encaps_array: &Key<EncapsulationKey768> =
            pq_share.try_into().map_err(|_| INVALID_KEY_SHARE)?;
        let encaps_key = EncapsulationKey768::new(encaps_array).map_err(|_| INVALID_KEY_SHARE)?;
        let classical = X25519.start_and_complete(classical_share)?;

        let mut m_bytes = [0u8; 32];
        SystemRandom::new()
            .fill(&mut m_bytes)
            .map_err(|_| Error::General("CSPRNG failed during ML-KEM-768 encapsulation".into()))?;
        let mut m = B32::from(m_bytes);
        m_bytes.zeroize();
        let (ciphertext, mut pq_secret) = encaps_key.encapsulate_deterministic(&m);
        m.zeroize();

        let mut combined_pub_key = Vec::with_capacity(SERVER_SHARE_LEN);
        combined_pub_key.extend_from_slice(ciphertext.as_slice());
        combined_pub_key.extend_from_slice(&classical.pub_key);

        let mut combined_secret = Vec::with_capacity(COMBINED_SECRET_LEN);
        combined_secret.extend_from_slice(pq_secret.as_slice());
        pq_secret.zeroize();
        combined_secret.extend_from_slice(classical.secret.secret_bytes());

        Ok(CompletedKeyExchange {
            group: NamedGroup::X25519MLKEM768,
            pub_key: combined_pub_key,
            secret: SharedSecret::from(combined_secret),
        })
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }

    fn usable_for_version(&self, version: ProtocolVersion) -> bool {
        version == ProtocolVersion::TLSv1_3
    }
}

struct ActiveHybrid {
    classical: Box<dyn ActiveKeyExchange>,
    decaps_key: Box<DecapsulationKey768>,
    combined_pub_key: Vec<u8>,
}

impl ActiveKeyExchange for ActiveHybrid {
    fn complete(self: Box<Self>, peer_pub_key: &[u8]) -> Result<SharedSecret, Error> {
        if peer_pub_key.len() != SERVER_SHARE_LEN {
            return Err(INVALID_KEY_SHARE);
        }
        let (pq_ciphertext, classical_share) = peer_pub_key.split_at(MLKEM768_CIPHERTEXT_LEN);
        let ct: &ml_kem::ml_kem_768::Ciphertext =
            pq_ciphertext.try_into().map_err(|_| INVALID_KEY_SHARE)?;

        let classical_secret = self.classical.complete(classical_share)?;
        let mut pq_secret = self.decaps_key.decapsulate(ct);

        let mut combined_secret = Vec::with_capacity(COMBINED_SECRET_LEN);
        combined_secret.extend_from_slice(pq_secret.as_slice());
        pq_secret.zeroize();
        combined_secret.extend_from_slice(classical_secret.secret_bytes());
        Ok(SharedSecret::from(combined_secret))
    }

    fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
        Some((self.classical.group(), self.classical.pub_key()))
    }

    fn complete_hybrid_component(
        self: Box<Self>,
        peer_pub_key: &[u8],
    ) -> Result<SharedSecret, Error> {
        self.classical.complete(peer_pub_key)
    }

    fn pub_key(&self) -> &[u8] {
        &self.combined_pub_key
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::sync::Arc;

    use rustls::crypto::CryptoProvider;
    use rustls::pki_types::ServerName;
    use rustls::RootCertStore;

    use super::*;
    use crate::testing::pki;

    #[test]
    fn key_exchange_round_trips_and_places_mlkem_before_x25519() {
        let client = X25519MLKEM768.start().unwrap();
        assert_eq!(client.group(), NamedGroup::X25519MLKEM768);
        assert_eq!(client.pub_key().len(), CLIENT_SHARE_LEN);

        let (component_group, component_share) = client
            .hybrid_component()
            .expect("classical fallback share is exposed");
        assert_eq!(component_group, NamedGroup::X25519);
        assert_eq!(component_share.len(), X25519_LEN);
        assert_eq!(&client.pub_key()[MLKEM768_ENCAP_LEN..], component_share);

        let server = X25519MLKEM768.start_and_complete(client.pub_key()).unwrap();
        assert_eq!(server.group, NamedGroup::X25519MLKEM768);
        assert_eq!(server.pub_key.len(), SERVER_SHARE_LEN);
        assert_eq!(server.secret.secret_bytes().len(), COMBINED_SECRET_LEN);

        let client_secret = client.complete(&server.pub_key).unwrap();
        assert_eq!(
            client_secret.secret_bytes(),
            server.secret.secret_bytes(),
            "both sides derive the identical 64-byte hybrid secret"
        );
    }

    #[test]
    fn malformed_and_out_of_range_shares_are_rejected() {
        for bad_len in [
            0,
            32,
            MLKEM768_ENCAP_LEN,
            CLIENT_SHARE_LEN - 1,
            CLIENT_SHARE_LEN + 1,
        ] {
            let err = X25519MLKEM768
                .start_and_complete(&vec![0u8; bad_len])
                .err()
                .expect("wrong client share length must fail");
            assert_eq!(err, INVALID_KEY_SHARE);
        }

        // FIPS 203 encapsulation key modulus check: 0xFF coefficients exceed q = 3329.
        let mut unreduced = vec![0xffu8; CLIENT_SHARE_LEN];
        unreduced[MLKEM768_ENCAP_LEN..].copy_from_slice(&[9u8; X25519_LEN]);
        let err = X25519MLKEM768
            .start_and_complete(&unreduced)
            .err()
            .expect("unreduced ML-KEM encapsulation key must fail modulus check");
        assert_eq!(err, INVALID_KEY_SHARE);

        // Wrong server share lengths must fail on client completion.
        for bad_len in [
            0,
            32,
            MLKEM768_CIPHERTEXT_LEN,
            SERVER_SHARE_LEN - 1,
            SERVER_SHARE_LEN + 1,
        ] {
            let client = X25519MLKEM768.start().unwrap();
            let err = client
                .complete(&vec![0u8; bad_len])
                .err()
                .expect("wrong server share length must fail");
            assert_eq!(err, INVALID_KEY_SHARE);
        }

        // All-zero X25519 peer public key (low-order point) must be rejected.
        let client = X25519MLKEM768.start().unwrap();
        let mut server = X25519MLKEM768.start_and_complete(client.pub_key()).unwrap();
        server.pub_key[MLKEM768_CIPHERTEXT_LEN..].fill(0);
        assert!(client.complete(&server.pub_key).is_err());

        // Tampered ML-KEM ciphertext triggers FIPS 203 implicit rejection (different secret).
        let client = X25519MLKEM768.start().unwrap();
        let mut server = X25519MLKEM768.start_and_complete(client.pub_key()).unwrap();
        server.pub_key[0] ^= 0x01;
        let client_secret = client.complete(&server.pub_key).unwrap();
        assert_ne!(
            client_secret.secret_bytes()[..32],
            server.secret.secret_bytes()[..32],
            "tampered ciphertext must implicitly reject to an unrelated PQ secret"
        );
    }

    #[test]
    fn group_is_tls13_only() {
        assert!(X25519MLKEM768.usable_for_version(ProtocolVersion::TLSv1_3));
        assert!(!X25519MLKEM768.usable_for_version(ProtocolVersion::TLSv1_2));
    }

    fn run_handshake_with_server_provider(
        server_provider: Arc<CryptoProvider>,
    ) -> (Option<NamedGroup>, Vec<u8>) {
        let ca = pki::ca("chan-tls pq handshake CA");
        let leaf = pki::leaf(&ca);

        let mut store = RootCertStore::empty();
        store.add(ca.cert.clone()).unwrap();
        let client_config = rustls::ClientConfig::builder_with_provider(crate::default_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(store)
            .with_no_client_auth();

        let server_config = rustls::ServerConfig::builder_with_provider(server_provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![leaf.cert.clone()], leaf.key.clone_key())
            .unwrap();

        let mut client = rustls::ClientConnection::new(
            Arc::new(client_config),
            ServerName::try_from("localhost").unwrap(),
        )
        .unwrap();
        let mut server = rustls::ServerConnection::new(Arc::new(server_config)).unwrap();

        for _ in 0..16 {
            let mut buf = Vec::new();
            while client.wants_write() {
                client.write_tls(&mut buf).unwrap();
            }
            if !buf.is_empty() {
                let mut slice = buf.as_slice();
                while !slice.is_empty() {
                    server.read_tls(&mut slice).unwrap();
                }
                server.process_new_packets().unwrap();
            }
            buf.clear();
            while server.wants_write() {
                server.write_tls(&mut buf).unwrap();
            }
            if !buf.is_empty() {
                let mut slice = buf.as_slice();
                while !slice.is_empty() {
                    client.read_tls(&mut slice).unwrap();
                }
                client.process_new_packets().unwrap();
            }
            if !client.is_handshaking() && !server.is_handshaking() {
                break;
            }
        }
        assert!(!client.is_handshaking() && !server.is_handshaking());
        client.writer().write_all(b"ping over pq tls").unwrap();
        let mut wire = Vec::new();
        while client.wants_write() {
            client.write_tls(&mut wire).unwrap();
        }
        let mut slice = wire.as_slice();
        while !slice.is_empty() {
            server.read_tls(&mut slice).unwrap();
        }
        server.process_new_packets().unwrap();
        let mut received = vec![0u8; 16];
        server.reader().read_exact(&mut received).unwrap();

        (
            client.negotiated_key_exchange_group().map(|kx| kx.name()),
            received,
        )
    }

    #[test]
    fn tls13_negotiates_x25519mlkem768_with_pq_server_and_falls_back_to_x25519() {
        let (pq_group, pq_payload) = run_handshake_with_server_provider(crate::default_provider());
        assert_eq!(pq_group, Some(NamedGroup::X25519MLKEM768));
        assert_eq!(pq_payload, b"ping over pq tls");

        let classical_server = Arc::new(rustls::crypto::ring::default_provider());
        let (fallback_group, fallback_payload) =
            run_handshake_with_server_provider(classical_server);
        assert_eq!(fallback_group, Some(NamedGroup::X25519));
        assert_eq!(fallback_payload, b"ping over pq tls");
    }
}
