//! Jupiter Swap API (v1). Keyless lite host by default; `JUPITER_API_KEY` switches to the keyed host.
//! Free organizations get 1 request every 2 s, so every call waits its turn
//! (`JUPITER_MIN_INTERVAL_MS`, default 2000; lower it on a paid plan).

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::util::MinInterval;

pub const SOL_MINT: &str = "So11111111111111111111111111111111111111112";
pub const USDC_MINT: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";

#[derive(Debug, thiserror::Error)]
pub enum JupiterError {
    #[error("Jupiter HTTP {status}: {body}")]
    Http { status: u16, body: String },
    #[error("Jupiter request failed: {0}")]
    Network(#[from] reqwest::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwapInfo {
    pub amm_key: String,
    pub label: Option<String>,
    pub input_mint: String,
    pub output_mint: String,
    pub in_amount: String,
    pub out_amount: String,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutePlan {
    pub swap_info: SwapInfo,
    pub percent: Option<u32>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// A quote. Unknown fields are kept so the quote can be sent back to `/swap` unchanged.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Quote {
    pub input_mint: String,
    pub output_mint: String,
    pub in_amount: String,
    pub out_amount: String,
    pub other_amount_threshold: String,
    pub slippage_bps: u32,
    pub price_impact_pct: String,
    pub route_plan: Vec<RoutePlan>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Quote {
    pub fn in_amount_u64(&self) -> u64 {
        self.in_amount.parse().unwrap_or(0)
    }
    pub fn out_amount_u64(&self) -> u64 {
        self.out_amount.parse().unwrap_or(0)
    }
    /// Price impact as a fraction (0.01 = 1%).
    pub fn price_impact(&self) -> f64 {
        self.price_impact_pct.parse().unwrap_or(0.0)
    }
    pub fn route_labels(&self) -> Vec<&str> {
        self.route_plan.iter().map(|r| r.swap_info.label.as_deref().unwrap_or("?")).collect()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwapTx {
    /// Base64 versioned transaction for the user to sign.
    pub swap_transaction: String,
    pub last_valid_block_height: u64,
}

pub struct Jupiter {
    base: &'static str,
    api_key: Option<String>,
    http: reqwest::Client,
    throttle: MinInterval,
}

pub const DEFAULT_MIN_INTERVAL: Duration = Duration::from_millis(2_000);

impl Jupiter {
    pub fn new(api_key: Option<String>, min_interval: Duration) -> Self {
        let base = if api_key.is_some() { "https://api.jup.ag/swap/v1" } else { "https://lite-api.jup.ag/swap/v1" };
        let http = reqwest::Client::builder().timeout(Duration::from_secs(15)).build().expect("reqwest client");
        Self { base, api_key, http, throttle: MinInterval::new(min_interval) }
    }

    /// `JUPITER_API_KEY`, `JUPITER_MIN_INTERVAL_MS`.
    pub fn from_env() -> Self {
        let key = std::env::var("JUPITER_API_KEY").ok().map(|k| k.trim().to_string()).filter(|k| !k.is_empty());
        let interval = std::env::var("JUPITER_MIN_INTERVAL_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(Duration::from_millis)
            .unwrap_or(DEFAULT_MIN_INTERVAL);
        Self::new(key, interval)
    }

    fn req(&self, rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.api_key {
            Some(k) => rb.header("x-api-key", k),
            None => rb,
        }
    }

    async fn check(res: reqwest::Response) -> Result<reqwest::Response, JupiterError> {
        if res.status().is_success() {
            return Ok(res);
        }
        let status = res.status().as_u16();
        let body = res.text().await.unwrap_or_default().chars().take(200).collect();
        Err(JupiterError::Http { status, body })
    }

    pub async fn quote(&self, input_mint: &str, output_mint: &str, amount: u64, slippage_bps: u32) -> Result<Quote, JupiterError> {
        let qs = serde_urlencoded::to_string([
            ("inputMint", input_mint),
            ("outputMint", output_mint),
            ("amount", &amount.to_string()),
            ("slippageBps", &slippage_bps.to_string()),
        ])
        .expect("static query");
        self.throttle.acquire().await;
        let res = self.req(self.http.get(format!("{}/quote?{qs}", self.base))).send().await?;
        Ok(Self::check(res).await?.json().await?)
    }

    /// Unsigned swap transaction for `user_pubkey`.
    pub async fn swap_transaction(&self, quote: &Quote, user_pubkey: &str) -> Result<SwapTx, JupiterError> {
        let body = serde_json::json!({
            "quoteResponse": quote,
            "userPublicKey": user_pubkey,
            "dynamicComputeUnitLimit": true,
            "prioritizationFeeLamports": { "priorityLevelWithMaxLamports": { "maxLamports": 1_000_000, "priorityLevel": "high" } },
        });
        self.throttle.acquire().await;
        let res = self.req(self.http.post(format!("{}/swap", self.base))).json(&body).send().await?;
        Ok(Self::check(res).await?.json().await?)
    }
}
