//! Send a signed transaction and get a definite outcome: landed, failed onchain, or expired.
//!
//! Mainnet drops transactions under load, so the same signed bytes are re-broadcast every 2 s
//! until they confirm or the chain passes their blockhash's last valid block height. Only then is
//! "not landed" certain: an expired transaction can never land, so nothing was spent.

use std::str::FromStr;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use serde_json::json;
use solana_sdk::hash::Hash;
use vett_core::solana::SolanaRpc;
use vett_core::solana::rpc::CallOpts;

/// Re-broadcast interval while waiting.
const REBROADCAST: Duration = Duration::from_secs(2);
/// Hard stop even if block height can't be read (a blockhash lives ~60–90 s).
const MAX_WAIT: Duration = Duration::from_secs(150);

/// The transaction's blockhash expired before it landed: it can never land, nothing was spent.
#[derive(Debug)]
pub struct Expired(pub String);

impl std::fmt::Display for Expired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the network dropped transaction {} before it landed; nothing was spent", self.0)
    }
}

impl std::error::Error for Expired {}

pub fn no_cache() -> CallOpts {
    CallOpts { cache_ttl: None, ..CallOpts::default() }
}

/// Latest blockhash and its last valid block height.
pub async fn latest_blockhash(rpc: &SolanaRpc) -> Result<(Hash, u64)> {
    let bh: serde_json::Value = rpc.call("getLatestBlockhash", json!([{ "commitment": "confirmed" }]), no_cache()).await?;
    let s = bh["value"]["blockhash"].as_str().ok_or_else(|| anyhow!("no blockhash"))?;
    let last_valid = bh["value"]["lastValidBlockHeight"].as_u64().ok_or_else(|| anyhow!("no lastValidBlockHeight"))?;
    Ok((Hash::from_str(s).map_err(|e| anyhow!("blockhash: {e}"))?, last_valid))
}

async fn send_raw(rpc: &SolanaRpc, b64: &str, preflight: bool) -> Result<String> {
    rpc.call(
        "sendTransaction",
        json!([b64, { "encoding": "base64", "skipPreflight": !preflight, "preflightCommitment": "confirmed", "maxRetries": 0 }]),
        CallOpts { max_attempts: Some(1), ..no_cache() },
    )
    .await
    .context("sendTransaction")
}

/// Sends `wire` (first with preflight, so an obviously failing transaction errors right away),
/// re-broadcasts it until it confirms, and returns its signature. Errors with [`Expired`] when
/// the chain passes `last_valid_block_height` without it.
pub async fn send_and_confirm(rpc: &SolanaRpc, wire: &[u8], last_valid_block_height: u64) -> Result<String> {
    let b64 = base64::engine::general_purpose::STANDARD.encode(wire);
    let sig = send_raw(rpc, &b64, true).await?;
    let deadline = tokio::time::Instant::now() + MAX_WAIT;
    loop {
        tokio::time::sleep(REBROADCAST).await;
        let st: serde_json::Value = rpc.call("getSignatureStatuses", json!([[sig]]), no_cache()).await?;
        let s = &st["value"][0];
        if !s.is_null() {
            if !s["err"].is_null() {
                bail!("transaction {sig} failed onchain: {}", s["err"]);
            }
            if matches!(s["confirmationStatus"].as_str(), Some("confirmed" | "finalized")) {
                return Ok(sig);
            }
            continue; // processed: landed, waiting for confirmation; no need to re-send
        }
        let height: Option<u64> = rpc.call("getBlockHeight", json!([{ "commitment": "confirmed" }]), no_cache()).await.ok();
        if height.is_some_and(|h| h > last_valid_block_height) {
            // One last look: it may have landed in the final blocks.
            let st: serde_json::Value =
                rpc.call("getSignatureStatuses", json!([[sig], { "searchTransactionHistory": true }]), no_cache()).await?;
            let s = &st["value"][0];
            if s.is_null() {
                return Err(Expired(sig).into());
            }
            if !s["err"].is_null() {
                bail!("transaction {sig} failed onchain: {}", s["err"]);
            }
            return Ok(sig);
        }
        if tokio::time::Instant::now() > deadline {
            bail!("transaction {sig}: no confirmation and block height unavailable; check it on Solscan before retrying");
        }
        let _ = send_raw(rpc, &b64, false).await; // re-broadcast; errors here are not decisive
    }
}

/// True when `e` means the transaction provably never landed.
pub fn is_expired(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Expired>().is_some()
}
