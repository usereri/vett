//! Early holders cashing out: tokens that top traders sold beyond what GeckoTerminal saw them buy
//! on a DEX. They got those tokens before the pool existed: a pump.fun bonding-curve buy, the
//! creator's allocation, or a transfer from another wallet. Selling them into the pool is what
//! drains it, whoever the wallets belong to, so this measures cash-out pressure, not identity.

use serde::Serialize;

use crate::coingecko::types::{TopTrader, num};

/// A trader counts when it sold at least this much more than it bought (rounding and fees aside).
const OVERSELL: f64 = 1.05;

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct EarlySelling {
    /// Traders that sold more than they bought on a DEX.
    pub wallets: usize,
    /// Tokens sold beyond DEX buys (UI units).
    pub tokens: f64,
    /// USD received for those tokens.
    pub usd: f64,
}

/// `exclude`: pool and pool-authority addresses, which are not people.
pub fn early_selling(traders: &[TopTrader], exclude: &[&str]) -> EarlySelling {
    let mut out = EarlySelling::default();
    for t in traders.iter().filter(|t| !exclude.contains(&t.address.as_str())) {
        let bought = num(t.total_buy_token_amount.as_ref()).unwrap_or(0.0);
        let sold = num(t.total_sell_token_amount.as_ref()).unwrap_or(0.0);
        if sold <= 0.0 || sold <= bought * OVERSELL {
            continue;
        }
        let excess = sold - bought;
        out.wallets += 1;
        out.tokens += excess;
        out.usd += num(t.total_sell_usd.as_ref()).unwrap_or(0.0) * excess / sold;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(addr: &str, bought: f64, sold: f64, sold_usd: f64) -> TopTrader {
        TopTrader {
            address: addr.into(),
            realized_pnl_usd: None,
            total_buy_count: None,
            total_sell_count: None,
            total_buy_token_amount: Some(bought.to_string()),
            total_sell_token_amount: Some(sold.to_string()),
            total_buy_usd: None,
            total_sell_usd: Some(sold_usd.to_string()),
        }
    }

    #[test]
    fn counts_only_tokens_sold_beyond_dex_buys() {
        let traders = vec![
            t("early", 1_000.0, 80_000_000.0, 8_000.0), // the UEI pattern: bought ~0 on DEX, sold 80M
            t("normal", 500.0, 500.0, 60.0),            // round trip
            t("holder", 900.0, 0.0, 0.0),               // still holding
            t("pool", 0.0, 1_000_000.0, 100.0),         // excluded
        ];
        let e = early_selling(&traders, &["pool"]);
        assert_eq!(e.wallets, 1);
        assert!((e.tokens - 79_999_000.0).abs() < 1e-6);
        assert!((e.usd - 8_000.0 * 79_999_000.0 / 80_000_000.0).abs() < 1e-6);
    }
}
