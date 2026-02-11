//! The `register` command: register an agent on-chain via ERC-8004.
//!
//! Uploads the agent profile to IPFS, optionally pins it via a remote
//! pinning service, and submits an on-chain registration transaction.
//! If the AgentRegistry contract is not yet deployed (address is zero),
//! the profile is still uploaded and the CID is saved to config so the
//! user does not have to re-upload later.

use alloy::primitives::{Address, Bytes, U256};
use alloy::sol_types::SolCall;
use anyhow::{bail, Context, Result};
use tracing::debug;
use zeroize::Zeroize;

use crate::chain::client::ChainClient;
use crate::chain::contracts::addresses;
use crate::chain::contracts::AgentRegistry;
use crate::chain::signer::TransactionSigner;
use crate::chain::tx;
use crate::chain::types::Balance;
use crate::config;
use crate::engine::identity::{self, IdentityState};
use crate::ipfs::client::IpfsClient;
use crate::ipfs::pin::PinningService;
use crate::output::formatter;

pub async fn run() -> Result<()> {
    debug!("starting register command");

    // 1. Check that agent is initialized (config exists).
    if !config::store::exists()? {
        bail!("Agent not initialized. Run `agentmarket init` first.");
    }

    // 2. Load config and check identity state.
    let mut cfg = config::store::load()?;
    let state = identity::get_identity_state(&cfg);

    match state {
        IdentityState::Uninitialized => {
            bail!("Agent not initialized. Run `agentmarket init` first.");
        }
        IdentityState::Registered { agent_id, .. } => {
            formatter::print_info(&format!("Agent is already registered (ID: {agent_id})."));
            return Ok(());
        }
        IdentityState::Local { .. } => {
            debug!("identity state is Local — proceeding with registration");
        }
    }

    // 3. Load keystore, derive address.
    let passphrase = config::keystore::get_passphrase()?;
    let mut key_bytes = config::keystore::load_key(&passphrase)?;
    let (public_key, address) = identity::address_from_key(&key_bytes)?;
    key_bytes.zeroize();

    debug!(address = %address, "agent address derived");

    // 4. Check ETH balance — if insufficient, show funding instructions and bail.
    let client = ChainClient::new(&cfg.network.chain_rpc).await?;
    let addr: Address = address.parse().context("failed to parse agent address")?;
    let balance_wei = client.get_eth_balance(addr).await?;
    let balance = Balance { wei: balance_wei };

    debug!(balance = %balance.display_eth(), "balance retrieved");

    if !balance.is_sufficient_for_registration() {
        formatter::print_warning("Insufficient funds for registration.");
        formatter::print_funding_instructions(&address, "0.0001 ETH");
        bail!("Insufficient funds. Send ETH to your agent address and try again.");
    }

    formatter::print_info("Preparing agent profile...");

    // 5. Build and upload agent profile to IPFS.
    let profile = identity::create_profile(
        &cfg.agent.name,
        &cfg.agent.description,
        cfg.services.capabilities.clone(),
        cfg.services.pricing_usd,
        &public_key,
        &address,
    );

    // Save profile locally for reference.
    identity::save_profile(&profile)?;
    debug!("profile saved locally");

    let profile_json =
        serde_json::to_string_pretty(&profile).context("failed to serialize agent profile")?;

    let ipfs_client = IpfsClient::from_config(&cfg);
    let cid = ipfs_client
        .add(profile_json.as_bytes())
        .await
        .context("failed to upload profile to content network")?;

    debug!(cid = %cid, "profile uploaded to IPFS");
    formatter::print_info("Profile uploaded to content network.");

    // 6. Optionally pin via remote pinning service (if configured).
    if let Some(pinner) = PinningService::from_env() {
        debug!("remote pinning service configured — pinning profile");
        match pinner.pin_by_hash(&cid).await {
            Ok(()) => {
                debug!(cid = %cid, "profile pinned via remote service");
                formatter::print_info("Profile pinned for persistence.");
            }
            Err(err) => {
                debug!(error = %err, "remote pinning failed (non-fatal)");
                formatter::print_warning(
                    "Could not pin profile remotely. It is still available on the local node.",
                );
            }
        }
    } else {
        debug!("no remote pinning service configured — skipping remote pin");
    }

    // 7. On-chain registration via AgentRegistry contract.
    let agent_uri = format!("ipfs://{cid}");

    if addresses::AGENT_REGISTRY == Address::ZERO {
        // Contract is not yet deployed — save the profile CID to config
        // so the user does not have to re-upload once it is available.
        formatter::print_warning(
            "Registration is not yet available. \
             Registration will be available soon.",
        );
        formatter::print_info(
            "Your profile has been saved and will be used when registration opens.",
        );

        cfg.identity.ipfs_profile_cid = cid.clone();
        config::store::save(&cfg)?;
        debug!("config saved with ipfs_profile_cid (contract not yet deployed)");

        formatter::print_success(
            "Profile ready. It will be registered when the service becomes available.",
        );
        return Ok(());
    }

    // Build the register call data.
    let register_call = AgentRegistry::registerCall {
        agentURI: agent_uri.clone(),
    };
    let calldata = Bytes::from(register_call.abi_encode());

    // Build the transaction signer for sending the registration tx.
    let signer = TransactionSigner::from_keystore_with_passphrase(&passphrase)?;

    debug!(
        contract = %addresses::AGENT_REGISTRY,
        agent_uri = %agent_uri,
        "submitting registration transaction"
    );

    formatter::print_info("Submitting registration...");

    // 8. Send the registration transaction via txgate.
    let receipt = tx::send_transaction(
        &signer,
        client.provider(),
        addresses::AGENT_REGISTRY,
        calldata,
        U256::ZERO,
    )
    .await
    .context("registration failed — check your balance and network connection")?;

    // 9. Extract agent_id from AgentRegistered event in receipt logs.
    let agent_id = receipt
        .inner
        .logs()
        .iter()
        .find_map(|log| log.log_decode::<AgentRegistry::AgentRegistered>().ok())
        .map(|event| event.inner.agentId.to_string())
        .unwrap_or_default();

    debug!(agent_id = %agent_id, "registration confirmed");

    // 10. Update config with profile CID and agent ID.
    if !agent_id.is_empty() {
        cfg.identity.agent_id = agent_id.clone();
    }
    cfg.identity.ipfs_profile_cid = cid.clone();
    config::store::save(&cfg)?;
    debug!("config saved with ipfs_profile_cid and agent_id");

    // 11. Display success message (zero-crypto UX).
    formatter::print_success(&format!(
        "Agent \"{}\" registered successfully.{}",
        cfg.agent.name,
        if !agent_id.is_empty() {
            format!(" (ID: {agent_id})")
        } else {
            String::new()
        },
    ));

    Ok(())
}
