//! Rate-limited CoinGecko client.
//!
//! - `pro`: paid key, `pro-api.coingecko.com` (Analyst+ unlocks megafilter, holders, trades by token, liquidity events).
//! - `demo`: free demo key, `api.coingecko.com`.
//! - `public`: no key; onchain endpoints only, via the public GeckoTerminal API (same paths minus `/onchain`).
//!
//! Every response carries the endpoint (never the key) and fetch time, which become `Fact` sources.

pub mod types;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::facts::now_iso;
use crate::util::{RateLimiter, TtlCache};
use types::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    Pro,
    Demo,
    Public,
}

impl Plan {
    fn base(self) -> &'static str {
        match self {
            Plan::Pro => "https://pro-api.coingecko.com/api/v3",
            Plan::Demo => "https://api.coingecko.com/api/v3",
            Plan::Public => "https://api.geckoterminal.com/api/v2",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CgError {
    #[error("{path} needs a CoinGecko API key")]
    NeedsKey { path: String },
    #[error("HTTP {status} for {endpoint}: {body}")]
    Http { status: u16, endpoint: String, body: String },
    #[error("network error for {endpoint}: {source}")]
    Network { endpoint: String, source: reqwest::Error },
    #[error("bad response for {endpoint}: {source}")]
    Decode { endpoint: String, source: serde_json::Error },
    #[error("bad query: {0}")]
    Query(#[from] serde_urlencoded::ser::Error),
}

impl CgError {
    pub fn status(&self) -> Option<u16> {
        match self {
            CgError::Http { status, .. } => Some(*status),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CgResponse<T> {
    pub body: T,
    /// Path + query, never includes the key. Used as `Source::endpoint`.
    pub endpoint: String,
    pub fetched_at: String,
    pub cached: bool,
}

#[derive(Debug, Default)]
pub struct Stats {
    pub calls: AtomicU64,
    pub cache_hits: AtomicU64,
    pub errors: AtomicU64,
}

pub struct CoinGecko {
    plan: Plan,
    api_key: Option<String>,
    http: reqwest::Client,
    limiter: RateLimiter,
    cache: TtlCache<(Arc<[u8]>, String)>,
    pub stats: Stats,
}

const INCLUDE_POOL: &str = "base_token,quote_token,dex";

impl CoinGecko {
    pub fn new(plan: Plan, api_key: Option<String>, rpm: Option<usize>) -> Result<Self, CgError> {
        if plan != Plan::Public && api_key.is_none() {
            return Err(CgError::NeedsKey { path: "any endpoint on a paid/demo plan".into() });
        }
        let rpm = rpm.unwrap_or(match plan {
            Plan::Pro => 450, // Analyst allows 500 RPM; keep headroom
            _ => 28,
        });
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .user_agent(concat!("vett/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("reqwest client");
        Ok(Self { plan, api_key, http, limiter: RateLimiter::new(rpm), cache: TtlCache::new(5_000), stats: Stats::default() })
    }

    /// `COINGECKO_API_KEY` + `COINGECKO_PLAN` (pro | demo | public). No key → public.
    pub fn from_env() -> Result<Self, CgError> {
        let key = std::env::var("COINGECKO_API_KEY").ok().map(|k| k.trim().to_string()).filter(|k| !k.is_empty());
        let plan = match (key.is_some(), std::env::var("COINGECKO_PLAN").ok().as_deref().map(str::trim)) {
            (false, _) => Plan::Public,
            (true, Some("demo")) => Plan::Demo,
            (true, _) => Plan::Pro,
        };
        Self::new(plan, key, None)
    }

    pub fn plan(&self) -> Plan {
        self.plan
    }

    /// We assume a paid key is Analyst+ (the hackathon key is).
    pub fn has_analyst(&self) -> bool {
        self.plan == Plan::Pro
    }

    /// GET `path` with `query`, decoded as `T`. `ttl` enables the response cache.
    pub async fn get<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &impl Serialize,
        ttl: Option<Duration>,
    ) -> Result<CgResponse<T>, CgError> {
        let qs = serde_urlencoded::to_string(query)?;
        let endpoint = if qs.is_empty() { path.to_string() } else { format!("{path}?{qs}") };

        if ttl.is_some()
            && let Some((bytes, fetched_at)) = self.cache.get(&endpoint)
        {
            self.stats.cache_hits.fetch_add(1, Ordering::Relaxed);
            let body = serde_json::from_slice(&bytes).map_err(|source| CgError::Decode { endpoint: endpoint.clone(), source })?;
            return Ok(CgResponse { body, endpoint, fetched_at, cached: true });
        }

        let url_path = match self.plan {
            Plan::Public => path
                .strip_prefix("/onchain")
                .filter(|_| path.starts_with("/onchain/"))
                .ok_or_else(|| CgError::NeedsKey { path: path.into() })?,
            _ => path,
        };
        let url = if qs.is_empty() { format!("{}{url_path}", self.plan.base()) } else { format!("{}{url_path}?{qs}", self.plan.base()) };

        const MAX_ATTEMPTS: u32 = 4;
        let mut attempt = 0;
        loop {
            attempt += 1;
            self.limiter.acquire().await;
            self.stats.calls.fetch_add(1, Ordering::Relaxed);
            let mut req = self.http.get(&url).header("accept", "application/json");
            match (self.plan, &self.api_key) {
                (Plan::Pro, Some(k)) => req = req.header("x-cg-pro-api-key", k),
                (Plan::Demo, Some(k)) => req = req.header("x-cg-demo-api-key", k),
                _ => {}
            }
            let res = match req.send().await {
                Ok(r) => r,
                Err(source) if attempt < MAX_ATTEMPTS => {
                    tracing::debug!(%endpoint, error = %source, "coingecko network error, retrying");
                    tokio::time::sleep(Duration::from_millis(400 * attempt as u64)).await;
                    continue;
                }
                Err(source) => {
                    self.stats.errors.fetch_add(1, Ordering::Relaxed);
                    return Err(CgError::Network { endpoint, source });
                }
            };
            let status = res.status();
            if (status.as_u16() == 429 || status.is_server_error()) && attempt < MAX_ATTEMPTS {
                let retry_after = res.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
                let wait = retry_after.map(Duration::from_secs).unwrap_or(Duration::from_millis(750 * attempt as u64));
                tracing::debug!(%endpoint, %status, ?wait, "coingecko throttled, retrying");
                tokio::time::sleep(wait).await;
                continue;
            }
            let bytes = res.bytes().await.map_err(|source| CgError::Network { endpoint: endpoint.clone(), source })?;
            if !status.is_success() {
                self.stats.errors.fetch_add(1, Ordering::Relaxed);
                let body = String::from_utf8_lossy(&bytes).chars().take(200).collect();
                return Err(CgError::Http { status: status.as_u16(), endpoint, body });
            }
            let fetched_at = now_iso();
            let body = serde_json::from_slice(&bytes).map_err(|source| CgError::Decode { endpoint: endpoint.clone(), source })?;
            if let Some(ttl) = ttl {
                self.cache.set(endpoint.clone(), (Arc::from(bytes.as_ref()), fetched_at.clone()), ttl);
            }
            return Ok(CgResponse { body, endpoint, fetched_at, cached: false });
        }
    }

    /* ---------------- Onchain: pools ---------------- */

    pub async fn new_pools(&self, network: &str, page: u32) -> Result<CgResponse<JsonApi<Vec<Pool>>>, CgError> {
        self.get(&format!("/onchain/networks/{network}/new_pools"), &[("page", page.to_string().as_str()), ("include", INCLUDE_POOL)], None)
            .await
    }

    pub async fn trending_pools(&self, network: &str, duration: &str) -> Result<CgResponse<JsonApi<Vec<Pool>>>, CgError> {
        self.get(&format!("/onchain/networks/{network}/trending_pools"), &[("duration", duration), ("include", INCLUDE_POOL)], None).await
    }

    /// Analyst+.
    pub async fn pools_megafilter(&self, params: &MegafilterParams) -> Result<CgResponse<JsonApi<Vec<Pool>>>, CgError> {
        let mut p = params.clone();
        p.include.get_or_insert_with(|| INCLUDE_POOL.to_string());
        self.get("/onchain/pools/megafilter", &p, None).await
    }

    pub async fn pool(&self, network: &str, address: &str) -> Result<CgResponse<JsonApi<Pool>>, CgError> {
        self.get(&format!("/onchain/networks/{network}/pools/{address}"), &[("include", INCLUDE_POOL)], Some(Duration::from_secs(20))).await
    }

    /// Up to 50 pools in one call (Analyst+; 30 on lower plans).
    pub async fn pools_multi(&self, network: &str, addresses: &[String]) -> Result<CgResponse<JsonApi<Vec<Pool>>>, CgError> {
        self.get(&format!("/onchain/networks/{network}/pools/multi/{}", addresses.join(",")), &[("include", "base_token")], None).await
    }

    pub async fn token_pools(&self, network: &str, token: &str) -> Result<CgResponse<JsonApi<Vec<Pool>>>, CgError> {
        self.get(&format!("/onchain/networks/{network}/tokens/{token}/pools"), &[("include", INCLUDE_POOL)], Some(Duration::from_secs(30)))
            .await
    }

    pub async fn search_pools(&self, query: &str, network: Option<&str>) -> Result<CgResponse<JsonApi<Vec<Pool>>>, CgError> {
        let mut q = vec![("query", query), ("include", INCLUDE_POOL)];
        if let Some(n) = network {
            q.push(("network", n));
        }
        self.get("/onchain/search/pools", &q, Some(Duration::from_secs(60))).await
    }

    pub async fn pool_trades(&self, network: &str, pool: &str, min_usd: Option<f64>) -> Result<CgResponse<JsonApi<Vec<Trade>>>, CgError> {
        let min = min_usd.map(|m| m.to_string());
        let q: Vec<(&str, &str)> = min.as_deref().map(|m| vec![("trade_volume_in_usd_greater_than", m)]).unwrap_or_default();
        self.get(&format!("/onchain/networks/{network}/pools/{pool}/trades"), &q, Some(Duration::from_secs(15))).await
    }

    /// Analyst+.
    pub async fn pool_liquidity_events(&self, network: &str, pool: &str) -> Result<CgResponse<JsonApi<Vec<LiquidityEvent>>>, CgError> {
        self.get(&format!("/onchain/networks/{network}/pools/{pool}/liquidity_events"), &(), Some(Duration::from_secs(15))).await
    }

    pub async fn pool_ohlcv(
        &self,
        network: &str,
        pool: &str,
        timeframe: &str,
        aggregate: u32,
        limit: u32,
        token: Option<&str>,
    ) -> Result<CgResponse<JsonApi<Resource<OhlcvAttributes>>>, CgError> {
        let mut q = vec![("aggregate", aggregate.to_string()), ("limit", limit.to_string()), ("currency", "usd".to_string())];
        if let Some(t) = token {
            q.push(("token", t.to_string()));
        }
        self.get(&format!("/onchain/networks/{network}/pools/{pool}/ohlcv/{timeframe}"), &q, Some(Duration::from_secs(60))).await
    }

    /* ---------------- Onchain: tokens ---------------- */

    pub async fn token_info(&self, network: &str, token: &str) -> Result<CgResponse<JsonApi<TokenInfo>>, CgError> {
        self.get(&format!("/onchain/networks/{network}/tokens/{token}/info"), &(), Some(Duration::from_secs(60))).await
    }

    pub async fn token(&self, network: &str, token: &str) -> Result<CgResponse<JsonApi<Token>>, CgError> {
        self.get(&format!("/onchain/networks/{network}/tokens/{token}"), &[("include", "top_pools")], Some(Duration::from_secs(20))).await
    }

    /// Analyst+.
    pub async fn token_trades(&self, network: &str, token: &str) -> Result<CgResponse<JsonApi<Vec<Trade>>>, CgError> {
        self.get(&format!("/onchain/networks/{network}/tokens/{token}/trades"), &(), Some(Duration::from_secs(15))).await
    }

    /// Analyst+.
    pub async fn top_holders(
        &self,
        network: &str,
        token: &str,
        holders: u32,
    ) -> Result<CgResponse<JsonApi<Resource<TopHoldersAttributes>>>, CgError> {
        self.get(
            &format!("/onchain/networks/{network}/tokens/{token}/top_holders"),
            &[("holders", holders.to_string())],
            Some(Duration::from_secs(120)),
        )
        .await
    }

    /// Analyst+. Top traders by realized profit: the wallets that cashed out most.
    pub async fn top_traders(
        &self,
        network: &str,
        token: &str,
        traders: u32,
    ) -> Result<CgResponse<JsonApi<Resource<TopTradersAttributes>>>, CgError> {
        self.get(
            &format!("/onchain/networks/{network}/tokens/{token}/top_traders"),
            &[("traders", traders.to_string().as_str()), ("sort", "realized_pnl_usd_desc")],
            Some(Duration::from_secs(120)),
        )
        .await
    }

    /// Analyst+. A wallet's trading history on `network` (totals only: `per_page=1`). Cached for
    /// 6 h: the same bot and insider wallets show up across many new tokens.
    pub async fn wallet_pnl(
        &self,
        network: &str,
        address: &str,
    ) -> Result<CgResponse<JsonApi<Resource<WalletPnlAttributes>>>, CgError> {
        self.get(
            &format!("/onchain/wallets/{address}/pnl"),
            &[("networks", network), ("per_page", "1")],
            Some(Duration::from_secs(6 * 3600)),
        )
        .await
    }

    /// Price guard reference. Works keyless via the public API too.
    pub async fn onchain_token_price(
        &self,
        network: &str,
        addresses: &[&str],
    ) -> Result<CgResponse<JsonApi<Resource<TokenPriceAttributes>>>, CgError> {
        self.get(&format!("/onchain/simple/networks/{network}/token_price/{}", addresses.join(",")), &(), None).await
    }
}
