//! Minimal Solana JSON-RPC client over reqwest.
//! - Endpoints from `SOLANA_RPC_URLS` (comma separated) or public defaults.
//! - Rotates endpoints and retries with backoff on 429 / 5xx.
//! - Short in-memory cache for repeated reads.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use base64::Engine;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::util::TtlCache;

const DEFAULT_ENDPOINTS: &[&str] = &["https://api.mainnet-beta.solana.com", "https://solana-rpc.publicnode.com"];

#[derive(Debug, thiserror::Error)]
pub enum RpcError {
    #[error("RPC error from node: {0}")]
    Node(String),
    #[error("all Solana RPC endpoints failed for {method}: {last}")]
    Exhausted { method: String, last: String },
    #[error("bad RPC response: {0}")]
    Decode(String),
}

pub struct SolanaRpc {
    endpoints: Vec<String>,
    http: reqwest::Client,
    cache: TtlCache<Value>,
    rotation: AtomicUsize,
}

#[derive(Debug, Clone, Copy)]
pub struct CallOpts {
    pub cache_ttl: Option<Duration>,
    pub max_attempts: Option<usize>,
    pub timeout: Duration,
}

impl Default for CallOpts {
    fn default() -> Self {
        Self { cache_ttl: Some(Duration::from_secs(45)), max_attempts: None, timeout: Duration::from_secs(12) }
    }
}

#[derive(Debug, Clone)]
pub struct AccountInfo {
    pub lamports: u64,
    pub owner: String,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LargestAccount {
    pub address: String,
    pub amount: String,
    pub decimals: u8,
    pub ui_amount: Option<f64>,
}

impl SolanaRpc {
    pub fn new(endpoints: Vec<String>) -> Self {
        let endpoints = if endpoints.is_empty() { DEFAULT_ENDPOINTS.iter().map(|s| s.to_string()).collect() } else { endpoints };
        Self { endpoints, http: reqwest::Client::new(), cache: TtlCache::new(5_000), rotation: AtomicUsize::new(0) }
    }

    /// Mainnet endpoints from `SOLANA_RPC_URLS`.
    pub fn from_env() -> Self {
        let eps = std::env::var("SOLANA_RPC_URLS")
            .ok()
            .map(|v| v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
            .unwrap_or_default();
        Self::new(eps)
    }

    pub fn endpoint_count(&self) -> usize {
        self.endpoints.len()
    }

    pub async fn call<T: DeserializeOwned>(&self, method: &str, params: Value, opts: CallOpts) -> Result<T, RpcError> {
        let cache_key = format!("{method}:{params}");
        if opts.cache_ttl.is_some()
            && let Some(v) = self.cache.get(&cache_key)
        {
            return serde_json::from_value(v).map_err(|e| RpcError::Decode(e.to_string()));
        }
        let n = self.endpoints.len();
        let max_attempts = opts.max_attempts.unwrap_or(n * 2);
        let start = self.rotation.load(Ordering::Relaxed);
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let mut last = String::from("no attempt");

        for attempt in 0..max_attempts {
            let url = &self.endpoints[(start + attempt) % n];
            let res = self.http.post(url).json(&body).timeout(opts.timeout).send().await;
            let res = match res {
                Ok(r) => r,
                Err(e) => {
                    last = e.to_string();
                    tokio::time::sleep(Duration::from_millis(200 * (attempt as u64 + 1))).await;
                    continue;
                }
            };
            let status = res.status();
            if status.as_u16() == 429 || status.is_server_error() {
                last = format!("HTTP {status}");
                tokio::time::sleep(Duration::from_millis(500 * (attempt as u64 + 1))).await;
                continue;
            }
            let v: Value = match res.json().await {
                Ok(v) => v,
                Err(e) => {
                    last = e.to_string();
                    continue;
                }
            };
            if let Some(err) = v.get("error") {
                // Node-level errors (bad params, unsupported method) won't improve on retry elsewhere,
                // except "method not allowed" style refusals from free tiers: try the next endpoint.
                let msg = err.get("message").and_then(Value::as_str).unwrap_or("unknown").to_string();
                last = msg.clone();
                if attempt + 1 < max_attempts && n > 1 {
                    continue;
                }
                return Err(RpcError::Node(msg));
            }
            let Some(result) = v.get("result").cloned() else {
                last = "no result".into();
                continue;
            };
            self.rotation.store((start + attempt + 1) % n, Ordering::Relaxed);
            if let Some(ttl) = opts.cache_ttl {
                self.cache.set(cache_key, result.clone(), ttl);
            }
            return serde_json::from_value(result).map_err(|e| RpcError::Decode(e.to_string()));
        }
        Err(RpcError::Exhausted { method: method.into(), last })
    }

    pub async fn get_account_info(&self, address: &str) -> Result<Option<AccountInfo>, RpcError> {
        #[derive(Deserialize)]
        struct Raw {
            lamports: u64,
            owner: String,
            data: (String, String),
        }
        #[derive(Deserialize)]
        struct Resp {
            value: Option<Raw>,
        }
        let r: Resp =
            self.call("getAccountInfo", json!([address, { "encoding": "base64", "commitment": "confirmed" }]), CallOpts::default()).await?;
        let Some(raw) = r.value else { return Ok(None) };
        let data = base64::engine::general_purpose::STANDARD.decode(raw.data.0).map_err(|e| RpcError::Decode(e.to_string()))?;
        Ok(Some(AccountInfo { lamports: raw.lamports, owner: raw.owner, data }))
    }

    /// Refused by most free public RPCs: callers must treat failure as "unknown", never as 0%.
    pub async fn get_token_largest_accounts(&self, mint: &str) -> Result<Vec<LargestAccount>, RpcError> {
        #[derive(Deserialize)]
        struct Resp {
            value: Vec<LargestAccount>,
        }
        // Heavy method: free tiers throttle it, so allow a second pass with longer backoff.
        let opts = CallOpts { max_attempts: Some(self.endpoints.len() * 2), timeout: Duration::from_secs(8), ..CallOpts::default() };
        let r: Resp = self.call("getTokenLargestAccounts", json!([mint, { "commitment": "confirmed" }]), opts).await?;
        Ok(r.value)
    }
}
