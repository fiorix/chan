-- Envelope-encrypted 256-bit WireGuard preshared keys for enrolled peers.
--
-- Null for rows enrolled before migration 19 until the peer re-enrolls or
-- rotates its key. Sealed in profile-service with ChaCha20-Poly1305 under
-- WIREGUARD_PSK_KEYS and AAD binding the peer row id and public key.
ALTER TABLE wireguard_peers
    ADD COLUMN preshared_key_ciphertext bytea;
