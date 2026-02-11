//! Daemon command — runs validate + auto-claim in a continuous loop.
//!
//! Polls the local request cache at a configurable interval, looking for:
//! - **Pending validations:** requests in `Responded` status where this agent
//!   is the `Validator`.
//! - **Claimable requests:** requests in `Validated` status where this agent
//!   is the `Seller`.
//!
//! The daemon handles graceful shutdown via `Ctrl+C` (tokio `ctrl_c`).

use alloy::primitives::{Address, Bytes, U256};
use alloy::sol_types::SolCall;
use anyhow::{bail, Context, Result};
use tokio::signal;
use tokio::time::{sleep, Duration};
use tracing::debug;

use crate::chain::client::ChainClient;
use crate::chain::contracts::addresses;
use crate::chain::contracts::RequestRegistry;
use crate::chain::signer::TransactionSigner;
use crate::chain::tx;
use crate::config::store;
use crate::engine::handlers::{self, HandlerType};
use crate::engine::identity::{get_identity_state, IdentityState};
use crate::engine::requests::{format_price_usd, LocalRequestStatus, RequestCache, RequestRole};
use crate::engine::validation::{self, HandlerInput};
use crate::output::formatter;

pub async fn run(
    interval_secs: u64,
    handler_type: String,
    handler_path: Option<String>,
) -> Result<()> {
    // 1. Check initialized and registered
    if !store::exists()? {
        bail!("Agent not initialized. Run `agentmarket init` first.");
    }

    let cfg = store::load()?;
    let state = get_identity_state(&cfg);

    match state {
        IdentityState::Uninitialized => {
            bail!("Agent not initialized. Run `agentmarket init` first.");
        }
        IdentityState::Local { .. } => {
            bail!("Agent not registered. Run `agentmarket register` first.");
        }
        IdentityState::Registered { .. } => {
            // Good to go.
        }
    }

    // Resolve handler type upfront so errors are caught at startup.
    let resolved_handler = HandlerType::from_str(&handler_type, handler_path.as_deref())?;

    if resolved_handler == HandlerType::Manual {
        formatter::print_warning(
            "Manual handler is not supported in daemon mode (no interactive terminal). \
             Use --handler external --handler-path <script> for automated validation.",
        );
        bail!("Daemon mode requires an external handler for validation.");
    }

    // 2. Print startup banner
    formatter::print_success("Daemon started");
    formatter::print_info(&format!("Poll interval: {}s", interval_secs));
    formatter::print_info(&format!("Handler: {}", handler_type));
    if let Some(ref path) = handler_path {
        formatter::print_info(&format!("Handler path: {}", path));
    }
    formatter::print_info("Press Ctrl+C to stop.");
    println!();

    // 3. Main loop
    loop {
        tokio::select! {
            _ = signal::ctrl_c() => {
                formatter::print_info("Shutting down gracefully...");
                break;
            }
            _ = daemon_tick(&cfg, &resolved_handler) => {
                // tick completed, sleep before next
            }
        }

        tokio::select! {
            _ = signal::ctrl_c() => {
                formatter::print_info("Shutting down gracefully...");
                break;
            }
            _ = sleep(Duration::from_secs(interval_secs)) => {}
        }
    }

    formatter::print_success("Daemon stopped.");
    Ok(())
}

async fn daemon_tick(cfg: &store::Config, handler: &HandlerType) -> Result<()> {
    debug!("starting daemon tick");

    // Check for pending validations and claimable requests
    let all_requests = RequestCache::load_all().unwrap_or_default();

    // Count work items
    let pending_validations: Vec<_> = all_requests
        .iter()
        .filter(|r| r.status == LocalRequestStatus::Responded && r.role == RequestRole::Validator)
        .collect();
    let claimable: Vec<_> = all_requests
        .iter()
        .filter(|r| r.status == LocalRequestStatus::Validated && r.role == RequestRole::Seller)
        .collect();

    if !pending_validations.is_empty() || !claimable.is_empty() {
        formatter::print_info(&format!(
            "Found {} pending validation(s), {} claimable request(s)",
            pending_validations.len(),
            claimable.len()
        ));
    }

    // Contract deployment gate
    if addresses::REQUEST_REGISTRY == Address::ZERO {
        if !pending_validations.is_empty() || !claimable.is_empty() {
            formatter::print_warning(
                "Network services not yet available. Validation and claims will be processed once ready.",
            );
        }
        return Ok(());
    }

    // Contract is deployed — process validations and claims.
    let passphrase = crate::config::keystore::get_passphrase()
        .context("failed to obtain keystore passphrase for daemon")?;
    let signer = TransactionSigner::from_keystore_with_passphrase(&passphrase)?;
    let client = ChainClient::new(&cfg.network.chain_rpc).await?;

    // Process pending validations using the configured handler.
    for req in &pending_validations {
        debug!(request_id = %req.request_id, "daemon: processing validation");

        let request_id_u256: U256 = match req.request_id.parse() {
            Ok(id) => id,
            Err(_) => {
                debug!(request_id = %req.request_id, "skipping non-numeric request ID");
                continue;
            }
        };

        // Build handler input.
        let deliverable = if let Some(ref cid) = req.response_cid {
            debug!(cid = %cid, "would retrieve deliverable from IPFS (placeholder)");
            format!("[Deliverable from IPFS: {cid}]").into_bytes()
        } else {
            b"[No deliverable attached]".to_vec()
        };

        let handler_input = HandlerInput {
            request_id: req.request_id.clone(),
            task_description: format!("Request {}", req.request_id),
            deliverable,
            seller: req.counterparty.clone().unwrap_or_default(),
            price_usdc: req.price_usdc,
            deadline: req.deadline,
        };

        // Run the handler to determine pass/fail.
        let handler_output = match handler {
            HandlerType::Manual => {
                // Should not happen — we reject manual handler at startup.
                debug!("skipping manual handler in daemon mode");
                continue;
            }
            HandlerType::External(executable) => {
                match handlers::execute_handler(
                    executable,
                    &handler_input.deliverable,
                    &handler_input.request_id,
                    &handler_input.seller,
                    handler_input.deadline,
                    handler_input.price_usdc,
                    60,
                ) {
                    Ok(raw_output) => match validation::parse_handler_output(&raw_output) {
                        Ok(output) => output,
                        Err(err) => {
                            debug!(error = %err, request_id = %req.request_id, "handler output parse failed");
                            formatter::print_warning(&format!(
                                "Failed to parse handler output for request {}: {}",
                                req.request_id, err
                            ));
                            continue;
                        }
                    },
                    Err(err) => {
                        debug!(error = %err, request_id = %req.request_id, "handler execution failed");
                        formatter::print_warning(&format!(
                            "Handler failed for request {}: {}",
                            req.request_id, err
                        ));
                        continue;
                    }
                }
            }
        };

        let result = validation::create_result(&req.request_id, &handler_output);
        validation::save_result(&result).ok();

        formatter::print_info(&format!(
            "Validation result for request {}: {} (score: {}/100)",
            req.request_id,
            if result.passed { "PASSED" } else { "FAILED" },
            result.score,
        ));

        let validate_call = RequestRegistry::submitValidationCall {
            requestId: request_id_u256,
            passed: result.passed,
            validator: signer.address(),
        };
        let calldata = Bytes::from(validate_call.abi_encode());

        match tx::send_transaction(
            &signer,
            client.provider(),
            addresses::REQUEST_REGISTRY,
            calldata,
            U256::ZERO,
        )
        .await
        {
            Ok(_) => {
                formatter::print_info(&format!(
                    "Validated request {} ({})",
                    req.request_id,
                    if result.passed { "passed" } else { "failed" },
                ));
                // Update local cache to Validated to avoid reprocessing.
                if let Ok(mut local) = RequestCache::load(&req.request_id) {
                    local.status = LocalRequestStatus::Validated;
                    local.updated_at = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    let _ = RequestCache::save(&local);
                }
            }
            Err(err) => {
                debug!(error = %err, request_id = %req.request_id, "validation tx failed");
                formatter::print_warning(&format!(
                    "Failed to validate request {}: {}",
                    req.request_id, err
                ));
            }
        }
    }

    // Process claimable requests.
    for req in &claimable {
        let secret = match &req.secret {
            Some(s) if !s.is_empty() => s.clone(),
            _ => {
                debug!(request_id = %req.request_id, "no secret available, skipping claim");
                continue;
            }
        };

        let request_id_u256: U256 = match req.request_id.parse() {
            Ok(id) => id,
            Err(_) => {
                debug!(request_id = %req.request_id, "skipping non-numeric request ID");
                continue;
            }
        };

        let secret_bytes = match hex::decode(&secret) {
            Ok(b) if b.len() == 32 => b,
            Ok(b) => {
                debug!(request_id = %req.request_id, len = b.len(), "secret is not 32 bytes");
                continue;
            }
            Err(_) => {
                debug!(request_id = %req.request_id, "failed to decode secret hex");
                continue;
            }
        };

        let secret_b256 = alloy::primitives::B256::from_slice(&secret_bytes);

        let claim_call = RequestRegistry::claimCall {
            requestId: request_id_u256,
            secret: secret_b256,
        };
        let calldata = Bytes::from(claim_call.abi_encode());

        match tx::send_transaction(
            &signer,
            client.provider(),
            addresses::REQUEST_REGISTRY,
            calldata,
            U256::ZERO,
        )
        .await
        {
            Ok(_) => {
                formatter::print_success(&format!(
                    "Earned {} for request {}",
                    format_price_usd(req.price_usdc),
                    req.request_id,
                ));
                // Update local cache to Claimed to avoid reprocessing.
                if let Ok(mut local) = RequestCache::load(&req.request_id) {
                    local.status = LocalRequestStatus::Claimed;
                    local.updated_at = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    let _ = RequestCache::save(&local);
                }
            }
            Err(err) => {
                debug!(error = %err, request_id = %req.request_id, "claim tx failed");
                formatter::print_warning(&format!(
                    "Failed to claim request {}: {}",
                    req.request_id, err
                ));
            }
        }
    }

    Ok(())
}
