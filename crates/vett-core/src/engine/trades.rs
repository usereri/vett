//! Pure trade analysis over recent pool trades (numbers stay in code, never in Jev).

use std::collections::{HashMap, HashSet};

use serde::Serialize;

use crate::coingecko::types::{TradeAttributes, TradeKind, num};

/// Buys smaller than this (USD) are dust: bots spray them from many wallets to fake activity.
pub const DUST_USD: f64 = 1.0;

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct TradeStats {
    pub trades: usize,
    pub buys: usize,
    pub sells: usize,
    pub unique_buyers: usize,
    pub unique_sellers: usize,
    pub unique_wallets: usize,
    /// Share of trades made by the 3 busiest wallets (0..1).
    pub top3_wallet_share: f64,
    /// At least one sell by a wallet other than the developer: the token can be sold.
    pub sell_by_non_dev: bool,
    pub buy_volume_usd: f64,
    pub sell_volume_usd: f64,
    pub largest_sell_usd: f64,
    /// Buys under [`DUST_USD`].
    pub dust_buys: usize,
    /// Share of buys that are dust (0..1).
    pub dust_buy_share: f64,
    /// Seconds between the oldest and newest trade in the sample.
    pub window_secs: i64,
}

pub fn analyze(trades: &[TradeAttributes], developer: Option<&str>) -> TradeStats {
    let mut s = TradeStats { trades: trades.len(), ..Default::default() };
    if trades.is_empty() {
        return s;
    }
    let mut buyers = HashSet::new();
    let mut sellers = HashSet::new();
    let mut per_wallet: HashMap<&str, usize> = HashMap::new();
    let mut times = Vec::with_capacity(trades.len());

    for t in trades.iter().filter(|t| !t.is_anomalous) {
        let usd = num(t.volume_in_usd.as_ref()).unwrap_or(0.0);
        *per_wallet.entry(t.tx_from_address.as_str()).or_default() += 1;
        match t.kind {
            TradeKind::Buy => {
                s.buys += 1;
                s.buy_volume_usd += usd;
                if usd < DUST_USD {
                    s.dust_buys += 1;
                }
                buyers.insert(t.tx_from_address.as_str());
            }
            TradeKind::Sell => {
                s.sells += 1;
                s.sell_volume_usd += usd;
                s.largest_sell_usd = s.largest_sell_usd.max(usd);
                sellers.insert(t.tx_from_address.as_str());
                if developer != Some(t.tx_from_address.as_str()) {
                    s.sell_by_non_dev = true;
                }
            }
        }
        if let Ok(ts) = chrono::DateTime::parse_from_rfc3339(&t.block_timestamp) {
            times.push(ts.timestamp());
        }
    }
    if s.buys > 0 {
        s.dust_buy_share = s.dust_buys as f64 / s.buys as f64;
    }
    s.unique_buyers = buyers.len();
    s.unique_sellers = sellers.len();
    s.unique_wallets = per_wallet.len();
    let counted = s.buys + s.sells;
    if counted > 0 {
        let mut counts: Vec<usize> = per_wallet.into_values().collect();
        counts.sort_unstable_by(|a, b| b.cmp(a));
        s.top3_wallet_share = counts.iter().take(3).sum::<usize>() as f64 / counted as f64;
    }
    if let (Some(min), Some(max)) = (times.iter().min(), times.iter().max()) {
        s.window_secs = max - min;
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(wallet: &str, kind: TradeKind, usd: f64, ts: &str) -> TradeAttributes {
        TradeAttributes {
            block_number: 1,
            block_timestamp: ts.into(),
            tx_hash: "h".into(),
            tx_from_address: wallet.into(),
            kind,
            volume_in_usd: Some(usd.to_string()),
            from_token_address: "a".into(),
            to_token_address: "b".into(),
            from_token_amount: None,
            to_token_amount: None,
            price_from_in_usd: None,
            price_to_in_usd: None,
            is_anomalous: false,
        }
    }

    #[test]
    fn counts_wallets_and_sellability() {
        let trades = vec![
            t("a", TradeKind::Buy, 10.0, "2026-12-11T10:00:00Z"),
            t("b", TradeKind::Buy, 20.0, "2026-12-11T10:01:00Z"),
            t("c", TradeKind::Sell, 5.0, "2026-12-11T10:02:00Z"),
            t("a", TradeKind::Buy, 10.0, "2026-12-11T10:03:00Z"),
        ];
        let s = analyze(&trades, Some("dev"));
        assert_eq!((s.buys, s.sells, s.unique_buyers, s.unique_wallets), (3, 1, 2, 3));
        assert!(s.sell_by_non_dev);
        assert_eq!(s.window_secs, 180);
        assert!((s.top3_wallet_share - 1.0).abs() < 1e-9);
        assert_eq!(s.dust_buys, 0);
    }

    #[test]
    fn counts_dust_buys() {
        let mut trades: Vec<_> = (0..6).map(|i| t(&format!("bot{i}"), TradeKind::Buy, 0.03, "2026-12-11T10:00:00Z")).collect();
        trades.push(t("x", TradeKind::Buy, 25.0, "2026-12-11T10:00:00Z"));
        trades.push(t("y", TradeKind::Buy, 40.0, "2026-12-11T10:00:00Z"));
        let s = analyze(&trades, None);
        assert_eq!(s.dust_buys, 6);
        assert!((s.dust_buy_share - 0.75).abs() < 1e-9);
    }

    #[test]
    fn dev_only_sells_do_not_prove_sellability() {
        let trades = vec![t("dev", TradeKind::Sell, 50.0, "2026-12-11T10:00:00Z"), t("x", TradeKind::Buy, 5.0, "2026-12-11T10:00:10Z")];
        assert!(!analyze(&trades, Some("dev")).sell_by_non_dev);
    }

    #[test]
    fn wash_pattern_shows_in_top3_share() {
        let mut trades = Vec::new();
        for i in 0..18 {
            trades.push(t(["w1", "w2", "w3"][i % 3], TradeKind::Buy, 1.0, "2026-12-11T10:00:00Z"));
        }
        trades.push(t("x", TradeKind::Buy, 1.0, "2026-12-11T10:00:00Z"));
        trades.push(t("y", TradeKind::Sell, 1.0, "2026-12-11T10:00:00Z"));
        assert!(analyze(&trades, None).top3_wallet_share > 0.85);
    }
}
