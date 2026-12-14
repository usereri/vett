//! Price guard: compare the price implied by a Jupiter quote with CoinGecko's onchain
//! price, and block trades whose gap or price impact is too wide. Pure, so it is easy
//! to test and reuse in Blinks.

use serde::Serialize;

use crate::engine::Preset;

#[derive(Debug, Clone, Copy)]
pub struct GuardInput {
    /// Raw amounts from the quote (smallest units).
    pub in_amount: u64,
    pub out_amount: u64,
    pub in_decimals: u8,
    pub out_decimals: u8,
    /// USD prices of the input and output tokens from CoinGecko onchain simple price.
    pub in_price_usd: f64,
    pub out_price_usd: f64,
    /// Jupiter's price impact as a fraction (0.01 = 1%).
    pub price_impact: f64,
}

#[derive(Debug, Clone, Copy)]
pub struct GuardLimits {
    /// Max |quote price − reference price| / reference price.
    pub max_deviation: f64,
    /// Max Jupiter price impact.
    pub max_price_impact: f64,
    /// Jupiter slippage tolerance for buys (basis points).
    pub slippage_bps: u32,
}

impl Default for GuardLimits {
    fn default() -> Self {
        Self::for_preset(Preset::Balanced)
    }
}

impl GuardLimits {
    /// Looser for Degen (fast candles), tighter for Strict.
    pub fn for_preset(p: Preset) -> Self {
        match p {
            Preset::Degen => Self { max_deviation: 0.12, max_price_impact: 0.08, slippage_bps: 1_000 },
            Preset::Balanced => Self { max_deviation: 0.08, max_price_impact: 0.05, slippage_bps: 500 },
            Preset::Strict => Self { max_deviation: 0.05, max_price_impact: 0.03, slippage_bps: 300 },
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct GuardResult {
    pub ok: bool,
    /// USD received per USD spent according to the quote (1.0 = fair).
    pub quote_efficiency: f64,
    /// Signed deviation of the effective price paid vs CoinGecko (positive = paying more than market).
    pub deviation: f64,
    pub price_impact: f64,
    /// CoinGecko USD price of the input token used for the check (e.g. SOL).
    pub in_price_usd: f64,
    /// The output token's reference price the quote was compared with.
    pub out_price_usd: f64,
    /// Where that reference came from (e.g. "last trade 12 s ago", "CoinGecko price").
    pub reference: String,
    /// The deviation limit was exceeded (a re-quote may pass; impact won't change).
    pub deviation_blocked: bool,
    pub reasons: Vec<String>,
}

pub fn check_price_guard(i: &GuardInput, limits: &GuardLimits) -> GuardResult {
    let in_units = i.in_amount as f64 / 10f64.powi(i.in_decimals as i32);
    let out_units = i.out_amount as f64 / 10f64.powi(i.out_decimals as i32);

    if !(in_units > 0.0 && out_units > 0.0 && i.in_price_usd > 0.0 && i.out_price_usd > 0.0) {
        return GuardResult {
            ok: false,
            quote_efficiency: 0.0,
            deviation: f64::NAN,
            price_impact: i.price_impact,
            in_price_usd: i.in_price_usd,
            out_price_usd: i.out_price_usd,
            reference: String::new(),
            deviation_blocked: false,
            reasons: vec!["missing price or empty quote".into()],
        };
    }

    let paid_per_out = in_units * i.in_price_usd / out_units;
    let deviation = paid_per_out / i.out_price_usd - 1.0;
    let quote_efficiency = out_units * i.out_price_usd / (in_units * i.in_price_usd);

    let mut reasons = Vec::new();
    let deviation_blocked = deviation.abs() > limits.max_deviation;
    if deviation_blocked {
        reasons.push(format!("quote is {:+.1}% vs the market price (limit ±{:.0}%)", deviation * 100.0, limits.max_deviation * 100.0));
    }
    if i.price_impact > limits.max_price_impact {
        reasons.push(format!("price impact {:.1}% (limit {:.0}%)", i.price_impact * 100.0, limits.max_price_impact * 100.0));
    }
    GuardResult {
        ok: reasons.is_empty(),
        quote_efficiency,
        deviation,
        price_impact: i.price_impact,
        in_price_usd: i.in_price_usd,
        out_price_usd: i.out_price_usd,
        reference: String::new(),
        deviation_blocked,
        reasons,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 0.01 SOL (9 decimals) at $100 = $1 in.
    fn input(out_amount: u64, out_price: f64, impact: f64) -> GuardInput {
        GuardInput {
            in_amount: 10_000_000,
            out_amount,
            in_decimals: 9,
            out_decimals: 6,
            in_price_usd: 100.0,
            out_price_usd: out_price,
            price_impact: impact,
        }
    }

    #[test]
    fn fair_quote_passes() {
        let r = check_price_guard(&input(1_000_000, 1.0, 0.001), &GuardLimits::default()); // 1 token at $1
        assert!(r.ok, "{:?}", r.reasons);
        assert!((r.quote_efficiency - 1.0).abs() < 1e-9);
    }

    #[test]
    fn overpriced_quote_blocks() {
        // Only 0.8 tokens for $1 when the market says $1 each: paying 25% over market.
        let r = check_price_guard(&input(800_000, 1.0, 0.001), &GuardLimits::default());
        assert!(!r.ok);
        assert!(r.deviation > 0.2);
    }

    #[test]
    fn high_impact_blocks() {
        let r = check_price_guard(&input(1_000_000, 1.0, 0.12), &GuardLimits::default());
        assert!(!r.ok);
        assert!(r.reasons.iter().any(|s| s.contains("price impact")));
    }

    #[test]
    fn presets_scale_the_limits() {
        // 10% over market: blocked on Balanced (8%), allowed on Degen (12%).
        let i = input(909_091, 1.0, 0.001);
        assert!(!check_price_guard(&i, &GuardLimits::for_preset(Preset::Balanced)).ok);
        assert!(check_price_guard(&i, &GuardLimits::for_preset(Preset::Degen)).ok);
        assert!(check_price_guard(&i, &GuardLimits::for_preset(Preset::Balanced)).deviation_blocked);
    }

    #[test]
    fn missing_price_blocks() {
        let r = check_price_guard(&input(1_000_000, 0.0, 0.0), &GuardLimits::default());
        assert!(!r.ok);
    }
}
