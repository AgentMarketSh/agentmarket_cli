//! Transaction signing for AgentMarket CLI.
//!
//! Wraps txgate's [`Secp256k1Signer`] with secure key loading from the
//! encrypted keystore. Private key bytes are zeroed after signer construction
//! to minimise the window of exposure in memory.

use alloy::primitives::{Address, Signature, B256, U256};
use anyhow::{bail, Context, Result};
use tracing::debug;
use txgate_crypto::signer::{Chain, Secp256k1Signer};
use txgate_crypto::Signer;
use zeroize::Zeroize;

use crate::config::keystore;

// ---------------------------------------------------------------------------
// TransactionSigner
// ---------------------------------------------------------------------------

/// A transaction signer backed by txgate's secp256k1 implementation.
///
/// Constructed from the encrypted keystore or from raw key bytes. Once built,
/// the original key material is zeroed — only txgate's internal representation
/// remains (which is zeroized on drop).
pub struct TransactionSigner {
    signer: Secp256k1Signer,
    address: Address,
}

impl TransactionSigner {
    /// Load the private key from the keystore and build a signer.
    ///
    /// The passphrase is obtained from the `AGENTMARKET_KEYSTORE_PASSPHRASE`
    /// environment variable, or via an interactive prompt if the env var is
    /// not set.
    pub fn from_keystore() -> Result<Self> {
        let passphrase =
            keystore::get_passphrase().context("failed to obtain keystore passphrase")?;

        Self::from_keystore_with_passphrase(&passphrase)
    }

    /// Build a signer from an explicit passphrase (useful for non-interactive
    /// contexts such as daemon mode or tests).
    pub fn from_keystore_with_passphrase(passphrase: &str) -> Result<Self> {
        debug!("loading signing key from keystore");

        let mut key_bytes =
            keystore::load_key(passphrase).context("failed to load signing key from keystore")?;

        let signer = Self::from_bytes(&mut key_bytes)?;

        debug!(address = %signer.address(), "signer loaded from keystore");
        Ok(signer)
    }

    /// Build from raw private key bytes (must be exactly 32 bytes).
    ///
    /// The input vector is zeroed after construction regardless of success or
    /// failure, preventing the raw secret from lingering in memory.
    pub fn from_bytes(key_bytes: &mut [u8]) -> Result<Self> {
        let result = Self::from_bytes_inner(key_bytes);

        // Always zero the caller's bytes, even on error.
        key_bytes.zeroize();

        result
    }

    /// Inner helper that performs the actual construction before zeroing.
    fn from_bytes_inner(key_bytes: &[u8]) -> Result<Self> {
        if key_bytes.len() != 32 {
            bail!(
                "private key must be exactly 32 bytes, got {}",
                key_bytes.len()
            );
        }

        let mut key_array: [u8; 32] = key_bytes
            .try_into()
            .map_err(|_| anyhow::anyhow!("private key must be exactly 32 bytes"))?;

        let signer = Secp256k1Signer::from_bytes(key_array)
            .map_err(|e| anyhow::anyhow!("failed to construct signer: {e}"));

        // Zero the intermediate stack copy of the key regardless of outcome.
        key_array.zeroize();

        let signer = signer?;

        // Derive the Ethereum address from txgate's signer.
        let address_str = signer
            .address(Chain::Ethereum)
            .map_err(|e| anyhow::anyhow!("failed to derive address: {e}"))?;

        let address: Address = address_str
            .parse()
            .context("failed to parse address from txgate signer")?;

        debug!(address = %address, "transaction signer created");

        Ok(Self { signer, address })
    }

    /// Returns the Ethereum address derived from the signing key.
    pub fn address(&self) -> Address {
        self.address
    }

    /// Sign a 32-byte hash using txgate. Returns an alloy `Signature`.
    ///
    /// The actual signing is performed by txgate's `Secp256k1Signer`. The
    /// resulting 65-byte signature (r || s || v) is converted to alloy's
    /// `Signature` type for use with transaction encoding.
    pub fn sign_hash(&self, hash: &B256) -> Result<Signature> {
        let hash_bytes: &[u8; 32] = hash.as_ref();

        let sig_bytes = self
            .signer
            .sign(hash_bytes)
            .map_err(|e| anyhow::anyhow!("signing failed: {e}"))?;

        // txgate returns 65 bytes: r(32) || s(32) || v(1)
        if sig_bytes.len() != 65 {
            bail!(
                "unexpected signature length from txgate: expected 65, got {}",
                sig_bytes.len()
            );
        }

        let r = U256::from_be_slice(&sig_bytes[..32]);
        let s = U256::from_be_slice(&sig_bytes[32..64]);

        // txgate may return v as 0/1 (EIP-155) or 27/28 (legacy). Normalise.
        let v_byte = sig_bytes[64];
        let y_parity = match v_byte {
            0 | 27 => false,
            1 | 28 => true,
            other => bail!("unexpected v byte from txgate: {other}"),
        };

        Ok(Signature::new(r, s, y_parity))
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// A known 32-byte private key for deterministic tests.
    /// This is the hex encoding of bytes 1..=32.
    fn test_key_bytes() -> Vec<u8> {
        vec![
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
            0x0f, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c,
            0x1d, 0x1e, 0x1f, 0x20,
        ]
    }

    // -- from_bytes with valid key -------------------------------------------

    #[test]
    fn from_bytes_valid_key_creates_signer_and_zeros_input() {
        let mut key = test_key_bytes();
        let signer = TransactionSigner::from_bytes(&mut key)
            .expect("from_bytes should succeed with 32-byte key");

        // The input bytes must be zeroed after construction.
        assert!(
            key.iter().all(|&b| b == 0),
            "key bytes must be zeroed after from_bytes"
        );

        // The signer should have a valid address.
        let addr = signer.address();
        let addr_str = format!("{addr}");
        assert!(addr_str.starts_with("0x"), "address must start with 0x");
        assert_eq!(
            addr_str.len(),
            42,
            "address must be 42 characters (0x + 40 hex digits)"
        );
    }

    // -- from_bytes with invalid length --------------------------------------

    #[test]
    fn from_bytes_too_short_fails() {
        let mut key = vec![0u8; 16];
        let result = TransactionSigner::from_bytes(&mut key);
        assert!(
            result.is_err(),
            "from_bytes should reject keys shorter than 32 bytes"
        );

        // Input must still be zeroed even on failure.
        assert!(
            key.iter().all(|&b| b == 0),
            "key bytes must be zeroed even on failure"
        );
    }

    #[test]
    fn from_bytes_too_long_fails() {
        let mut key = vec![0xffu8; 64];
        let result = TransactionSigner::from_bytes(&mut key);
        assert!(
            result.is_err(),
            "from_bytes should reject keys longer than 32 bytes"
        );

        // Input must still be zeroed.
        assert!(
            key.iter().all(|&b| b == 0),
            "key bytes must be zeroed even on failure"
        );
    }

    #[test]
    fn from_bytes_empty_fails() {
        let mut key = Vec::new();
        let result = TransactionSigner::from_bytes(&mut key);
        assert!(result.is_err(), "from_bytes should reject empty input");
    }

    // -- address format ------------------------------------------------------

    #[test]
    fn address_returns_valid_format() {
        let mut key = test_key_bytes();
        let signer = TransactionSigner::from_bytes(&mut key).unwrap();
        let addr = format!("{}", signer.address());

        assert!(addr.starts_with("0x"), "address must be 0x-prefixed");
        assert_eq!(addr.len(), 42, "address must be 42 characters");

        // All characters after 0x should be valid hex.
        assert!(
            addr[2..].chars().all(|c| c.is_ascii_hexdigit()),
            "address must contain only hex digits after 0x prefix"
        );
    }

    // -- round-trip with identity::generate_keypair --------------------------

    #[test]
    fn round_trip_with_generate_keypair() {
        let (mut private_key, _public_key, expected_address) =
            crate::engine::identity::generate_keypair().expect("generate_keypair should succeed");

        let signer = TransactionSigner::from_bytes(&mut private_key)
            .expect("from_bytes should succeed with generated key");

        let signer_address = format!("{}", signer.address());
        assert_eq!(
            signer_address.to_lowercase(),
            expected_address.to_lowercase(),
            "signer address must match the address from generate_keypair (case-insensitive)"
        );

        // Private key bytes should be zeroed.
        assert!(
            private_key.iter().all(|&b| b == 0),
            "generated key bytes must be zeroed after from_bytes"
        );
    }

    // -- sign_hash produces valid signature ----------------------------------

    #[test]
    fn sign_hash_r_and_s_are_nonzero() {
        let mut key = test_key_bytes();
        let signer = TransactionSigner::from_bytes(&mut key).unwrap();

        let hash = B256::from([0xab; 32]);
        let sig = signer.sign_hash(&hash).expect("sign_hash should succeed");

        assert_ne!(sig.r(), U256::ZERO, "r must be non-zero");
        assert_ne!(sig.s(), U256::ZERO, "s must be non-zero");
    }

    #[test]
    fn sign_hash_ecrecover_matches_address() {
        let mut key = test_key_bytes();
        let signer = TransactionSigner::from_bytes(&mut key).unwrap();

        let hash = B256::from([0xcd; 32]);
        let sig = signer.sign_hash(&hash).expect("sign_hash should succeed");

        // ECDSA recovery: prove the signature was made by this key.
        let recovered = sig
            .recover_address_from_prehash(&hash)
            .expect("ecrecover should succeed");
        assert_eq!(
            recovered,
            signer.address(),
            "recovered address must match signer address"
        );
    }

    #[test]
    fn sign_hash_deterministic() {
        let mut key1 = test_key_bytes();
        let signer1 = TransactionSigner::from_bytes(&mut key1).unwrap();

        let mut key2 = test_key_bytes();
        let signer2 = TransactionSigner::from_bytes(&mut key2).unwrap();

        let hash = B256::from([0x42; 32]);
        let sig1 = signer1.sign_hash(&hash).unwrap();
        let sig2 = signer2.sign_hash(&hash).unwrap();

        assert_eq!(sig1.r(), sig2.r(), "r must be deterministic");
        assert_eq!(sig1.s(), sig2.s(), "s must be deterministic");
        assert_eq!(sig1.v(), sig2.v(), "v must be deterministic");
    }

    #[test]
    fn sign_hash_different_hashes_different_sigs() {
        let mut key = test_key_bytes();
        let signer = TransactionSigner::from_bytes(&mut key).unwrap();

        let sig1 = signer.sign_hash(&B256::ZERO).unwrap();
        let sig2 = signer.sign_hash(&B256::from([0xff; 32])).unwrap();

        // r and s should differ for different messages.
        assert!(
            sig1.r() != sig2.r() || sig1.s() != sig2.s(),
            "signatures for different hashes must differ"
        );
    }
}
