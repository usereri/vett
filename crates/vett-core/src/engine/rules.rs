//! User rules: thresholds for hard drops and the buy gate, with three presets.
//! Rules map onto megafilter params (server-side screening) and stage-1 checks.

use serde::{Deserialize, Serialize};

use crate::coingecko::types::MegafilterParams;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Preset {
    Degen,
    Balanced,
    Strict,
}

impl std::str::FromStr for Preset {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "degen" => Ok(Self::Degen),
            "balanced" => Ok(Self::Balanced),
            "strict" => Ok(Self::Strict),
            other => Err(format!("unknown preset {other:?} (degen | balanced | strict)")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Rules {
    pub preset: Preset,
    /// Hard drop if the mint authority is still live.
    pub require_mint_revoked: bool,
    /// Hard drop if the freeze authority is still live.
    pub require_freeze_revoked: bool,
    /// Hard drop below this pool liquidity (USD).
    pub min_liquidity_usd: f64,
    /// Hard drop above this top-10 holder share (% of supply, pool vaults excluded where known).
    pub max_top10_pct: f64,
    /// Hard drop above this developer holding (% of supply).
    pub max_dev_holding_pct: f64,
    /// Warn below this many transactions in the last hour.
    pub min_tx_1h: u64,
    /// Warn below this GeckoTerminal score (null scores are "unknown", not a fail).
    pub min_gt_score: f64,
    /// Share of recent trades made by the 3 busiest wallets above which trading looks washed.
    pub max_top3_wallet_trade_share: f64,
    /// Hard drop when more than this share of recent buys are dust (under $1): bot-sprayed fake activity.
    pub max_dust_buy_share: f64,
    /// Hard drop for NSFW names.
    pub block_nsfw: bool,
    /// Minimum token age (minutes) before the scout vets a token from the new-token stream.
    pub min_age_minutes: u32,
    /// Maximum pool age (hours) for the scout's megafilter screen.
    pub max_pool_age_hours: f64,
    /// Buy-eligible only at or above this score.
    pub min_buy_score: i32,
    /// A GeckoTerminal trust score below `min_gt_score` drops the token (instead of only warning).
    pub gt_score_hard: bool,
    /// Hard drop for tokens launched on pump.fun (a per-chat toggle, off in every preset).
    pub block_pumpfun: bool,
}

impl Rules {
    /// Presets, from fastest to most conservative. Even Degen waits an hour and wants deep
    /// liquidity: most brand-new pools are rugged within minutes (see the Signals tab), so Vett
    /// doesn't chase the first minutes of a launch. Strict looks only at tokens that have
    /// survived for days.
    pub fn preset(p: Preset) -> Self {
        match p {
            Preset::Degen => Self {
                preset: p,
                require_mint_revoked: true,
                require_freeze_revoked: true,
                min_liquidity_usd: 25_000.0,
                max_top10_pct: 30.0,
                max_dev_holding_pct: 3.0,
                min_tx_1h: 100,
                min_gt_score: 50.0,
                max_top3_wallet_trade_share: 0.35,
                max_dust_buy_share: 0.25,
                block_nsfw: true,
                min_age_minutes: 60,
                max_pool_age_hours: 72.0,
                min_buy_score: 80,
                gt_score_hard: false,
                block_pumpfun: false,
            },
            Preset::Balanced => Self {
                preset: p,
                require_mint_revoked: true,
                require_freeze_revoked: true,
                min_liquidity_usd: 50_000.0,
                max_top10_pct: 25.0,
                max_dev_holding_pct: 2.0,
                min_tx_1h: 60,
                min_gt_score: 50.0,
                max_top3_wallet_trade_share: 0.35,
                max_dust_buy_share: 0.25,
                block_nsfw: true,
                min_age_minutes: 6 * 60,
                max_pool_age_hours: 7.0 * 24.0,
                min_buy_score: 85,
                gt_score_hard: false,
                block_pumpfun: false,
            },
            Preset::Strict => Self {
                preset: p,
                require_mint_revoked: true,
                require_freeze_revoked: true,
                min_liquidity_usd: 150_000.0,
                max_top10_pct: 20.0,
                max_dev_holding_pct: 1.0,
                min_tx_1h: 30,
                min_gt_score: 60.0,
                max_top3_wallet_trade_share: 0.3,
                max_dust_buy_share: 0.2,
                block_nsfw: true,
                min_age_minutes: 3 * 24 * 60,
                max_pool_age_hours: 30.0 * 24.0,
                min_buy_score: 90,
                // Off: low-rated new tokens haven't done worse in Vett's outcome data.
                gt_score_hard: false,
                block_pumpfun: false,
            },
        }
    }

    /// Server-side screen for the scout: only pools that could pass stage 1 come back.
    pub fn to_megafilter(&self, network: &str) -> MegafilterParams {
        MegafilterParams {
            networks: Some(network.into()),
            sort: Some("pool_created_at_desc".into()),
            pool_created_hour_max: Some(self.max_pool_age_hours),
            reserve_in_usd_min: Some(self.min_liquidity_usd),
            tx_count_min: Some(self.min_tx_1h),
            tx_count_duration: Some("1h".into()),
            top_10_holders_percentage_max: Some(self.max_top10_pct),
            ..Default::default()
        }
    }
}

impl Default for Rules {
    fn default() -> Self {
        Self::preset(Preset::Balanced)
    }
}
