//! Wallet intelligence: who actually holds and trades a new token.
//!
//! - Each large holder's trading history comes from CoinGecko's wallet PnL. A wallet that has
//!   traded almost nothing else is a fresh wallet, typically a team or bundle allocation dressed
//!   up as independent holders.
//! - Several top holders with near-identical history sizes look like wallets created and run
//!   together (a bundle).
//! - [`WalletBook`] is Vett's own memory: wallets that profited early on tokens Vett later saw
//!   rugged. It is filled from recorded verdicts and outcomes, outside this crate.

use std::collections::HashMap;
use std::sync::RwLock;

use serde::Serialize;

/// Holders below this share of supply aren't profiled.
pub const MIN_HOLDER_PCT: f64 = 0.5;
/// At most this many holders are profiled per token (one wallet PnL call each).
pub const MAX_PROFILED: usize = 8;
/// A wallet that has traded at most this many tokens is fresh.
pub const FRESH_MAX_TOKENS: u64 = 3;
/// A wallet that has traded at least this many tokens is a bot or router.
pub const BOT_MIN_TOKENS: u64 = 5_000;
/// Look-alike wallets: history sizes within this ratio of each other.
const CLUSTER_SPREAD: f64 = 1.15;
const CLUSTER_MIN_TOKENS: u64 = 8;
pub const CLUSTER_MIN_WALLETS: usize = 3;

/// One large holder and its trading history.
#[derive(Debug, Clone, Serialize)]
pub struct HolderWallet {
    pub address: String,
    /// Share of supply, percent.
    pub pct: f64,
    /// Distinct tokens ever traded on a DEX. `None` if the lookup failed.
    pub tokens_traded: Option<u64>,
    pub realized_pnl_usd: Option<f64>,
}

impl HolderWallet {
    pub fn is_fresh(&self) -> bool {
        self.tokens_traded.is_some_and(|n| n <= FRESH_MAX_TOKENS)
    }
    pub fn is_bot(&self) -> bool {
        self.tokens_traded.is_some_and(|n| n >= BOT_MIN_TOKENS)
    }
}

/// A wallet on this token that Vett has seen profit before earlier rugs.
#[derive(Debug, Clone, Serialize)]
pub struct RepeatHit {
    pub address: String,
    pub role: &'static str,
    pub rugged: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct WalletIntel {
    pub profiled: Vec<HolderWallet>,
    pub fresh: usize,
    pub fresh_pct: f64,
    pub bots: usize,
    pub bot_pct: f64,
    /// Largest group of look-alike holders: (wallets, smallest and largest history size).
    pub cluster: Option<(usize, u64, u64)>,
    pub repeat: Vec<RepeatHit>,
    /// Whether Vett's wallet memory was consulted (the scout has one; one-off checks don't).
    pub memory_checked: bool,
}

impl WalletIntel {
    pub fn from_profiles(profiled: Vec<HolderWallet>) -> Self {
        let fresh: Vec<&HolderWallet> = profiled.iter().filter(|w| w.is_fresh()).collect();
        let bots: Vec<&HolderWallet> = profiled.iter().filter(|w| w.is_bot()).collect();
        Self {
            fresh: fresh.len(),
            fresh_pct: fresh.iter().fold(0.0, |a, w| a + w.pct),
            bots: bots.len(),
            bot_pct: bots.iter().fold(0.0, |a, w| a + w.pct),
            cluster: cluster(&profiled),
            profiled,
            repeat: Vec::new(),
            memory_checked: false,
        }
    }
}

/// The largest set of holders whose history sizes lie within [`CLUSTER_SPREAD`] of each other.
pub fn cluster(ws: &[HolderWallet]) -> Option<(usize, u64, u64)> {
    let mut n: Vec<u64> = ws
        .iter()
        .filter_map(|w| w.tokens_traded)
        .filter(|&t| (CLUSTER_MIN_TOKENS..BOT_MIN_TOKENS).contains(&t))
        .collect();
    n.sort_unstable();
    let mut best: Option<(usize, u64, u64)> = None;
    let mut lo = 0;
    for hi in 0..n.len() {
        while n[hi] as f64 > n[lo] as f64 * CLUSTER_SPREAD {
            lo += 1;
        }
        let size = hi - lo + 1;
        if size >= CLUSTER_MIN_WALLETS && best.is_none_or(|b| size > b.0) {
            best = Some((size, n[lo], n[hi]));
        }
    }
    best
}

/// Wallets that profited early on tokens later rugged, with those tokens' symbols.
#[derive(Default)]
pub struct WalletBook {
    inner: RwLock<HashMap<String, Vec<String>>>,
}

impl WalletBook {
    pub fn replace(&self, map: HashMap<String, Vec<String>>) {
        if let Ok(mut g) = self.inner.write() {
            *g = map;
        }
    }

    pub fn len(&self) -> usize {
        self.inner.read().map(|g| g.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn lookup(&self, address: &str) -> Option<Vec<String>> {
        self.inner.read().ok()?.get(address).cloned()
    }
}

/// A wallet recorded with a verdict, so later outcomes can be tied back to it.
#[derive(Debug, Clone, Serialize)]
pub struct WalletSeen {
    pub address: String,
    /// `holder` or `trader`.
    pub role: &'static str,
    pub pct: Option<f64>,
    pub pnl_usd: Option<f64>,
    pub tokens_traded: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(t: Option<u64>, pct: f64) -> HolderWallet {
        HolderWallet { address: format!("w{t:?}{pct}"), pct, tokens_traded: t, realized_pnl_usd: None }
    }

    #[test]
    fn finds_look_alike_holders() {
        let ws = [w(Some(52), 2.0), w(Some(54), 1.9), w(Some(56), 1.5), w(Some(2074), 0.6), w(Some(88), 0.6)];
        assert_eq!(cluster(&ws), Some((3, 52, 56)));
        let spread = [w(Some(10), 1.0), w(Some(40), 1.0), w(Some(200), 1.0)];
        assert_eq!(cluster(&spread), None);
    }

    #[test]
    fn fresh_and_bot_shares() {
        let i = WalletIntel::from_profiles(vec![w(Some(0), 10.0), w(Some(2), 5.0), w(Some(900_000), 1.0), w(None, 3.0)]);
        assert_eq!((i.fresh, i.bots), (2, 1));
        assert!((i.fresh_pct - 15.0).abs() < 1e-9);
    }
}
