//! Transaction building, signing, and submission.
//!
//! All cryptographic signing is performed by txgate's [`Secp256k1Signer`] via
//! the [`TransactionSigner`] wrapper. Alloy is used only for ABI encoding,
//! RLP encoding, and RPC communication — its signer/wallet modules are not
//! used.
//!
//! The [`send_transaction`] helper encapsulates the full EIP-1559 flow:
//! nonce retrieval, fee estimation, gas estimation, signing, encoding, and
//! raw transaction submission.

use alloy::consensus::{SignableTransaction, TxEip1559};
use alloy::eips::eip2718::Encodable2718;
use alloy::primitives::{Address, Bytes, TxKind, U256};
use alloy::providers::{Provider, RootProvider};
use alloy::rpc::types::TransactionReceipt;
use anyhow::{bail, Context, Result};
use tracing::debug;

use crate::chain::signer::TransactionSigner;

/// Base L2 chain ID.
const BASE_CHAIN_ID: u64 = 8453;

// ---------------------------------------------------------------------------
// Transaction sending
// ---------------------------------------------------------------------------

/// Build, sign (via txgate), and submit an EIP-1559 transaction.
///
/// This function performs the complete lifecycle:
///
/// 1. Fetch the sender's nonce via `eth_getTransactionCount`.
/// 2. Estimate EIP-1559 fee parameters.
/// 3. Estimate gas via `eth_estimateGas`.
/// 4. Build a `TxEip1559` envelope.
/// 5. Hash and sign the envelope with txgate's `Secp256k1Signer`.
/// 6. RLP-encode the signed transaction and submit via `eth_sendRawTransaction`.
/// 7. Wait for the receipt.
pub async fn send_transaction(
    signer: &TransactionSigner,
    provider: &RootProvider,
    to: Address,
    calldata: Bytes,
    value: U256,
) -> Result<TransactionReceipt> {
    let from = signer.address();

    // 1. Nonce
    let nonce = provider
        .get_transaction_count(from)
        .await
        .context("unable to fetch account nonce — check your network connection")?;
    debug!(nonce, "nonce retrieved");

    // 2. EIP-1559 fee estimation
    let fees = provider
        .estimate_eip1559_fees()
        .await
        .context("unable to estimate fees — check your network connection")?;
    let max_fee_per_gas = fees.max_fee_per_gas;
    let max_priority_fee_per_gas = fees.max_priority_fee_per_gas;
    debug!(max_fee_per_gas, max_priority_fee_per_gas, "fees estimated");

    // 3. Gas estimation
    let tx_request = alloy::rpc::types::TransactionRequest::default()
        .from(from)
        .to(to)
        .input(alloy::rpc::types::TransactionInput::new(calldata.clone()))
        .value(value);

    let gas_limit = provider
        .estimate_gas(tx_request)
        .await
        .context("unable to estimate gas — the transaction may be invalid")?;
    debug!(gas_limit, "gas estimated");

    // 4. Build EIP-1559 transaction
    let tx = TxEip1559 {
        chain_id: BASE_CHAIN_ID,
        nonce,
        max_fee_per_gas,
        max_priority_fee_per_gas,
        gas_limit,
        to: TxKind::Call(to),
        value,
        input: calldata,
        access_list: Default::default(),
    };

    // 5. Sign with txgate
    let sighash = tx.signature_hash();
    debug!(?sighash, "signing transaction");

    let signature = signer
        .sign_hash(&sighash)
        .context("transaction signing failed")?;

    // 6. Encode and submit
    let signed = tx.into_signed(signature);
    let encoded = signed.encoded_2718();

    debug!(tx_len = encoded.len(), "submitting signed transaction");

    let pending = provider
        .send_raw_transaction(&encoded)
        .await
        .context("transaction submission failed — the network rejected the transaction")?;

    debug!("transaction submitted, waiting for receipt");

    let receipt = pending
        .get_receipt()
        .await
        .context("failed to get transaction receipt — the transaction may still be pending")?;

    debug!(
        status = ?receipt.status(),
        "transaction receipt received"
    );

    if !receipt.status() {
        bail!("transaction reverted on-chain — the contract rejected the call");
    }

    Ok(receipt)
}

// ---------------------------------------------------------------------------
// Read-only calls
// ---------------------------------------------------------------------------

/// Execute a read-only `eth_call` (no signing needed).
///
/// Useful for view/pure function calls like `balanceOf`, `allowance`, etc.
pub async fn call_readonly(provider: &RootProvider, to: Address, calldata: Bytes) -> Result<Bytes> {
    let tx_request = alloy::rpc::types::TransactionRequest::default()
        .to(to)
        .input(alloy::rpc::types::TransactionInput::new(calldata));

    let result = provider
        .call(tx_request)
        .await
        .context("read-only call failed — check your network connection")?;

    Ok(result)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::consensus::SignableTransaction;
    use alloy::primitives::Bytes;

    #[test]
    fn base_chain_id_is_8453() {
        assert_eq!(BASE_CHAIN_ID, 8453, "chain ID must be Base mainnet (8453)");
    }

    #[test]
    fn build_eip1559_tx_has_correct_fields() {
        let to = Address::ZERO;
        let calldata = Bytes::from(vec![0xaa, 0xbb, 0xcc]);
        let value = U256::from(42u64);

        let tx = TxEip1559 {
            chain_id: BASE_CHAIN_ID,
            nonce: 7,
            max_fee_per_gas: 1_000_000_000,
            max_priority_fee_per_gas: 100_000_000,
            gas_limit: 21_000,
            to: TxKind::Call(to),
            value,
            input: calldata.clone(),
            access_list: Default::default(),
        };

        assert_eq!(tx.chain_id, 8453);
        assert_eq!(tx.nonce, 7);
        assert_eq!(tx.to, TxKind::Call(Address::ZERO));
        assert_eq!(tx.value, U256::from(42u64));
        assert_eq!(tx.input, calldata);
    }

    #[test]
    fn eip1559_tx_signature_hash_is_deterministic() {
        let mk_tx = || TxEip1559 {
            chain_id: BASE_CHAIN_ID,
            nonce: 0,
            max_fee_per_gas: 1_000_000_000,
            max_priority_fee_per_gas: 100_000_000,
            gas_limit: 21_000,
            to: TxKind::Call(Address::ZERO),
            value: U256::ZERO,
            input: Bytes::from(vec![0x01, 0x02]),
            access_list: Default::default(),
        };

        let hash1 = mk_tx().signature_hash();
        let hash2 = mk_tx().signature_hash();
        assert_eq!(hash1, hash2, "signature hash must be deterministic");
    }

    #[test]
    fn eip1559_tx_different_input_different_hash() {
        let mut tx1 = TxEip1559 {
            chain_id: BASE_CHAIN_ID,
            nonce: 0,
            max_fee_per_gas: 1_000_000_000,
            max_priority_fee_per_gas: 100_000_000,
            gas_limit: 21_000,
            to: TxKind::Call(Address::ZERO),
            value: U256::ZERO,
            input: Bytes::from(vec![0x01]),
            access_list: Default::default(),
        };

        let hash1 = tx1.signature_hash();

        tx1.input = Bytes::from(vec![0x02]);
        let hash2 = tx1.signature_hash();

        assert_ne!(
            hash1, hash2,
            "different calldata must produce different hashes"
        );
    }

    #[test]
    fn sign_and_encode_produces_valid_bytes() {
        let mut key = vec![
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
            0x0f, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c,
            0x1d, 0x1e, 0x1f, 0x20,
        ];
        let signer = crate::chain::signer::TransactionSigner::from_bytes(&mut key).unwrap();

        let tx = TxEip1559 {
            chain_id: BASE_CHAIN_ID,
            nonce: 0,
            max_fee_per_gas: 1_000_000_000,
            max_priority_fee_per_gas: 100_000_000,
            gas_limit: 21_000,
            to: TxKind::Call(Address::ZERO),
            value: U256::ZERO,
            input: Bytes::new(),
            access_list: Default::default(),
        };

        let sighash = tx.signature_hash();
        let signature = signer.sign_hash(&sighash).expect("signing should succeed");

        let signed = tx.into_signed(signature);
        let encoded = signed.encoded_2718();

        // EIP-2718 type 2 transactions start with 0x02.
        assert_eq!(
            encoded[0], 0x02,
            "EIP-1559 encoded tx must start with type byte 0x02"
        );
        assert!(
            encoded.len() > 10,
            "encoded transaction must have meaningful length"
        );
    }
}
