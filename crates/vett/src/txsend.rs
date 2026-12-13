//! Send a signed transaction through our JSON-RPC client and wait for confirmation.

use std::str::FromStr;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use serde_json::json;
use solana_sdk::hash::Hash;
use vett_core::solana::SolanaRpc;
use vett_core::solana::rpc::CallOpts;

pub fn no_cache() -> CallOpts {
    CallOpts { cache_ttl: None, ..CallOpts::default() }
}

pub async fn latest_blockhash(rpc: &SolanaRpc) -> Result<Hash> {
    let bh: serde_json::Value = rpc.call("getLatestBlockhash", json!([{ "commitment": "confirmed" }]), no_cache()).await?;
    let s = bh["value"]["blockhash"].as_str().ok_or_else(|| anyhow!("no blockhash"))?;
    Hash::from_str(s).map_err(|e| anyhow!("blockhash: {e}"))
}

/// Sends serialized transaction bytes (one attempt, with preflight) and waits up to `wait` for
/// `confirmed`. A transaction that lands with an error is reported as one.
pub async fn send_and_confirm(rpc: &SolanaRpc, wire: &[u8], wait: Duration) -> Result<String> {
    let b64 = base64::engine::general_purpose::STANDARD.encode(wire);
    let sig: String = rpc
        .call(
            "sendTransaction",
            json!([b64, { "encoding": "base64", "preflightCommitment": "confirmed", "maxRetries": 5 }]),
            CallOpts { max_attempts: Some(1), ..no_cache() },
        )
        .await
        .context("sendTransaction")?;
    let deadline = tokio::time::Instant::now() + wait;
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let st: serde_json::Value = rpc.call("getSignatureStatuses", json!([[sig]]), no_cache()).await?;
        let s = &st["value"][0];
        if !s.is_null() {
            if !s["err"].is_null() {
                bail!("transaction {sig} failed: {}", s["err"]);
            }
            if matches!(s["confirmationStatus"].as_str(), Some("confirmed" | "finalized")) {
                return Ok(sig);
            }
        }
    }
    bail!("transaction {sig} not confirmed in time")
}
