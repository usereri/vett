//! Response shapes for the CoinGecko onchain (GeckoTerminal) endpoints Vett uses.
//! JSON:API style `{ data, included, meta }`; numbers arrive as strings.
//! Only fields Vett reads are typed. Unknown fields are ignored.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize)]
pub struct JsonApi<D> {
    pub data: D,
    #[serde(default)]
    pub included: Vec<Resource<serde_json::Value>>,
    #[serde(default)]
    pub meta: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Resource<A> {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub attributes: A,
    #[serde(default)]
    pub relationships: HashMap<String, Relationship>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Relationship {
    pub data: Option<RelRef>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RelRef {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
}

impl<A> Resource<A> {
    /// Id of a related resource, e.g. `rel_id("base_token")` → `solana_<mint>`.
    pub fn rel_id(&self, name: &str) -> Option<&str> {
        self.relationships.get(name)?.data.as_ref().map(|r| r.id.as_str())
    }

    /// Address part of a related resource id.
    pub fn rel_address(&self, name: &str) -> Option<&str> {
        self.rel_id(name).map(|id| split_id(id).1)
    }
}

impl<D> JsonApi<D> {
    /// Finds an included resource by id (e.g. a base token for a pool).
    pub fn included(&self, id: &str) -> Option<&Resource<serde_json::Value>> {
        self.included.iter().find(|r| r.id == id)
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Windowed<T> {
    pub m5: Option<T>,
    pub m15: Option<T>,
    pub m30: Option<T>,
    pub h1: Option<T>,
    pub h6: Option<T>,
    pub h24: Option<T>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct TxCounts {
    #[serde(default)]
    pub buys: u64,
    #[serde(default)]
    pub sells: u64,
    pub buyers: Option<u64>,
    pub sellers: Option<u64>,
    pub unique_traders: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PoolAttributes {
    pub address: String,
    #[serde(default)]
    pub name: String,
    pub pool_created_at: Option<String>,
    pub base_token_price_usd: Option<String>,
    pub quote_token_price_usd: Option<String>,
    pub fdv_usd: Option<String>,
    pub market_cap_usd: Option<String>,
    pub reserve_in_usd: Option<String>,
    #[serde(default)]
    pub price_change_percentage: Windowed<String>,
    #[serde(default)]
    pub transactions: Windowed<TxCounts>,
    #[serde(default)]
    pub volume_usd: Windowed<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Holders {
    pub count: Option<u64>,
    /// Solana keys: `top_10`, `11_20`, `21_40`, `rest`. Values may be strings or numbers.
    pub distribution_percentage: Option<HashMap<String, serde_json::Value>>,
    pub last_updated: Option<String>,
}

impl Holders {
    pub fn top10_pct(&self) -> Option<f64> {
        self.distribution_percentage.as_ref()?.get("top_10").and_then(json_num)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct LaunchpadDetails {
    pub graduation_percentage: Option<f64>,
    #[serde(default)]
    pub completed: bool,
    pub completed_at: Option<String>,
    pub migrated_destination_pool_address: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TokenInfoAttributes {
    pub address: String,
    pub name: Option<String>,
    pub symbol: Option<String>,
    pub decimals: Option<u8>,
    pub image_url: Option<String>,
    pub coingecko_coin_id: Option<String>,
    #[serde(default)]
    pub websites: Vec<String>,
    pub discord_url: Option<String>,
    pub telegram_handle: Option<String>,
    pub twitter_handle: Option<String>,
    pub description: Option<String>,
    pub gt_score: Option<f64>,
    pub gt_score_details: Option<HashMap<String, f64>>,
    #[serde(default)]
    pub gt_verified: bool,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub gt_category_ids: Vec<String>,
    pub holders: Option<Holders>,
    /// `"yes"` / `"no"`, or null when not yet known (common for brand-new tokens).
    pub mint_authority: Option<String>,
    pub freeze_authority: Option<String>,
    pub is_honeypot: Option<serde_json::Value>,
    #[serde(default)]
    pub is_nsfw: bool,
    pub developer_address: Option<String>,
    pub developer_holding_percentage: Option<String>,
    pub launchpad_details: Option<LaunchpadDetails>,
}

impl TokenInfoAttributes {
    pub fn has_socials(&self) -> bool {
        !self.websites.is_empty() || self.twitter_handle.is_some() || self.telegram_handle.is_some() || self.discord_url.is_some()
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct TokenAttributes {
    pub address: String,
    pub name: Option<String>,
    pub symbol: Option<String>,
    pub decimals: Option<u8>,
    pub total_supply: Option<String>,
    pub price_usd: Option<String>,
    pub fdv_usd: Option<String>,
    pub total_reserve_in_usd: Option<String>,
    pub market_cap_usd: Option<String>,
    #[serde(default)]
    pub volume_usd: Windowed<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TradeKind {
    Buy,
    Sell,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TradeAttributes {
    pub block_number: u64,
    pub block_timestamp: String,
    pub tx_hash: String,
    pub tx_from_address: String,
    pub kind: TradeKind,
    pub volume_in_usd: Option<String>,
    pub from_token_address: String,
    pub to_token_address: String,
    pub from_token_amount: Option<String>,
    pub to_token_amount: Option<String>,
    pub price_from_in_usd: Option<String>,
    pub price_to_in_usd: Option<String>,
    #[serde(default)]
    pub is_anomalous: bool,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LiquidityKind {
    Add,
    Remove,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LiquidityEventAttributes {
    pub block_number: u64,
    pub block_timestamp: String,
    pub tx_hash: String,
    pub tx_from_address: String,
    pub kind: LiquidityKind,
    pub base_token_address: String,
    pub base_token_amount: Option<String>,
    pub quote_token_address: String,
    pub quote_token_amount: Option<String>,
    pub volume_in_usd: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TopHolder {
    pub rank: u32,
    pub address: String,
    pub label: Option<String>,
    pub amount: Option<String>,
    pub percentage: Option<String>,
    pub value: Option<String>,
    pub explorer_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TopHoldersAttributes {
    pub last_updated_at: Option<String>,
    #[serde(default)]
    pub holders: Vec<TopHolder>,
}

/// One wallet from `/top_traders`. Amounts are UI units; buys on the pump.fun bonding curve
/// and transfers in are not counted as buys.
#[derive(Debug, Clone, Deserialize)]
pub struct TopTrader {
    pub address: String,
    pub realized_pnl_usd: Option<String>,
    pub total_buy_count: Option<u64>,
    pub total_sell_count: Option<u64>,
    pub total_buy_token_amount: Option<String>,
    pub total_sell_token_amount: Option<String>,
    pub total_buy_usd: Option<String>,
    pub total_sell_usd: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TopTradersAttributes {
    #[serde(default)]
    pub traders: Vec<TopTrader>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TokenPriceAttributes {
    #[serde(default)]
    pub token_prices: HashMap<String, Option<String>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OhlcvAttributes {
    #[serde(default)]
    pub ohlcv_list: Vec<[f64; 6]>,
}

/// `/onchain/wallets/{address}/pnl`: a wallet's whole trading history, summed.
#[derive(Debug, Clone, Deserialize)]
pub struct WalletPnlAttributes {
    pub wallet_address: Option<String>,
    /// A string, or the number `0` for wallets with no history.
    #[serde(default)]
    pub total_realized_pnl_usd: serde_json::Value,
    #[serde(default)]
    pub total_unrealized_pnl_usd: serde_json::Value,
    /// Distinct tokens this wallet ever traded on a DEX.
    pub total_tokens: Option<u64>,
}

pub type Pool = Resource<PoolAttributes>;
pub type TokenInfo = Resource<TokenInfoAttributes>;
pub type Token = Resource<TokenAttributes>;
pub type Trade = Resource<TradeAttributes>;
pub type LiquidityEvent = Resource<LiquidityEventAttributes>;

/// Query params for `/onchain/pools/megafilter` (subset Vett uses).
#[derive(Debug, Clone, Default, Serialize)]
pub struct MegafilterParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub networks: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dexes: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fdv_usd_min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fdv_usd_max: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reserve_in_usd_min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reserve_in_usd_max: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub h24_volume_usd_min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pool_created_hour_min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pool_created_hour_max: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tx_count_min: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tx_count_duration: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buys_min: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buys_duration: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sells_min: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sells_duration: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holder_count_min: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_10_holders_percentage_max: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checks: Option<String>,
}

/// Splits a JSON:API id like `solana_<address>` into `(network, address)`.
pub fn split_id(id: &str) -> (&str, &str) {
    id.split_once('_').unwrap_or(("", id))
}

/// Parses a numeric string field.
pub fn num(v: Option<&String>) -> Option<f64> {
    v.and_then(|s| s.parse::<f64>().ok()).filter(|n| n.is_finite())
}

pub fn json_num(v: &serde_json::Value) -> Option<f64> {
    match v {
        serde_json::Value::Number(n) => n.as_f64(),
        serde_json::Value::String(s) => s.parse().ok(),
        _ => None,
    }
}
