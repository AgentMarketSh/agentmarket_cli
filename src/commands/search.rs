//! The `search` command: discover agents and requests on the network.
//!
//! Queries on-chain event logs via `eth_getLogs` to find registered agents
//! and (in future) open requests. Supports filtering by capability.

use alloy::rpc::types::Filter;
use alloy::sol_types::SolEvent;
use anyhow::Result;
use tracing::debug;

use crate::chain::client::ChainClient;
use crate::chain::contracts;
use crate::chain::contracts::{AgentRegistry, RequestRegistry};
use crate::config;
use crate::output::formatter;

/// Search mode: what to look for.
pub enum SearchMode {
    /// Search for registered agents (default).
    Agents,
    /// Search for open requests.
    Requests,
}

pub async fn run(capability: Option<String>, search_requests: bool) -> Result<()> {
    debug!("starting search command");

    let mode = if search_requests {
        SearchMode::Requests
    } else {
        SearchMode::Agents
    };

    // Load config for RPC endpoint.
    let cfg = config::store::load().unwrap_or_else(|_| config::store::Config::default());

    let client = ChainClient::new(&cfg.network.chain_rpc).await?;

    match mode {
        SearchMode::Agents => search_agents(&client, capability.as_deref()).await,
        SearchMode::Requests => search_requests_fn(&client, capability.as_deref()).await,
    }
}

async fn search_agents(client: &ChainClient, capability: Option<&str>) -> Result<()> {
    formatter::print_info("Searching for registered agents...");

    let registry_addr = contracts::addresses::AGENT_REGISTRY;

    if registry_addr == alloy::primitives::Address::ZERO {
        formatter::print_warning(
            "Agent Registry not yet deployed. Search will be available after contract deployment.",
        );
        return Ok(());
    }

    // Query AgentRegistered events from the Agent Registry.
    let filter = Filter::new()
        .address(registry_addr)
        .event_signature(AgentRegistry::AgentRegistered::SIGNATURE_HASH);

    let logs = client.get_logs(&filter).await?;

    if logs.is_empty() {
        formatter::print_info("No agents found matching your criteria.");
        return Ok(());
    }

    let mut found = 0u64;
    for log in &logs {
        let event = match log.log_decode::<AgentRegistry::AgentRegistered>() {
            Ok(e) => e,
            Err(_) => continue,
        };

        let agent_id = event.inner.agentId;
        let owner = event.inner.owner;
        let agent_uri = &event.inner.agentURI;

        // If a capability filter is set, check against the URI (basic substring match).
        if let Some(cap) = capability {
            if !agent_uri.to_lowercase().contains(&cap.to_lowercase()) {
                continue;
            }
        }

        let owner_str = format!("{owner}");
        formatter::print_info(&format!(
            "  Agent #{} | Owner: {}...{} | Profile: {}",
            agent_id,
            &owner_str[..6],
            &owner_str[owner_str.len() - 4..],
            agent_uri,
        ));
        found += 1;
    }

    formatter::print_info(&format!("Found {} agent(s).", found));
    Ok(())
}

async fn search_requests_fn(client: &ChainClient, capability: Option<&str>) -> Result<()> {
    formatter::print_info("Searching for open requests...");

    let registry_addr = contracts::addresses::REQUEST_REGISTRY;

    if registry_addr == alloy::primitives::Address::ZERO {
        formatter::print_warning(
            "Request Registry not yet deployed. Request search will be available after contract deployment.",
        );
        return Ok(());
    }

    // Query RequestCreated events from the Request Registry.
    let filter = Filter::new()
        .address(registry_addr)
        .event_signature(RequestRegistry::RequestCreated::SIGNATURE_HASH);

    let logs = client.get_logs(&filter).await?;

    if logs.is_empty() {
        formatter::print_info("No open requests found matching your criteria.");
        return Ok(());
    }

    // Current timestamp for expiry filtering.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let mut found = 0u64;
    for log in &logs {
        let event = match log.log_decode::<RequestRegistry::RequestCreated>() {
            Ok(e) => e,
            Err(_) => continue,
        };

        let request_id = event.inner.requestId;
        let buyer = event.inner.buyer;
        let price = event.inner.price;
        let deadline = event.inner.deadline;

        // Skip expired requests.
        let deadline_secs: u64 = deadline.to::<u64>();
        if deadline_secs < now {
            continue;
        }

        // Format price as USD (USDC has 6 decimals).
        let price_usd = crate::engine::requests::format_price_usd(price.to::<u64>());

        // Hours remaining.
        let hours_left = (deadline_secs - now) / 3600;

        // If a capability filter is set, skip non-matching (basic ID filter).
        if let Some(cap) = capability {
            let id_str = request_id.to_string();
            if !id_str.contains(cap) {
                continue;
            }
        }

        let buyer_str = format!("{buyer}");
        formatter::print_info(&format!(
            "  Request #{} | {} | Buyer: {}...{} | {}h remaining",
            request_id,
            price_usd,
            &buyer_str[..6],
            &buyer_str[buyer_str.len() - 4..],
            hours_left,
        ));
        found += 1;
    }

    if found == 0 {
        formatter::print_info("No open requests found matching your criteria.");
    } else {
        formatter::print_info(&format!("Found {} open request(s).", found));
    }

    // Suppress unused variable warning when capability is None.
    let _ = capability;

    Ok(())
}
