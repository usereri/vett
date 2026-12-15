//! The vetting engine.
//!
//! - Stage 1 (screen, 2 CoinGecko calls): token info + pool → cheap checks. With
//!   `early_exit`, a hard fail stops here (no RPC, no Jev, no extra calls).
//! - Stage 2 (deep): trades, LP events, top holders, onchain mint, Jev judgments.
//! - Then all checks, the score, and the decision truth table.

pub mod checks;
pub mod decide;
pub mod early;
pub mod gather;
pub mod rules;
pub mod trades;
pub mod wallets;

use std::sync::Arc;

use serde::Serialize;

use crate::coingecko::CoinGecko;
use crate::facts::{FactSet, now_iso};
use crate::jev::Jev;
use crate::judgments::TokenJudgments;
use crate::solana::SolanaRpc;
pub use checks::{CheckResult, Status};
pub use decide::{Action, Decision};
pub use gather::Evidence;
pub use rules::{Preset, Rules};
pub use trades::TradeStats;
pub use wallets::{WalletBook, WalletIntel, WalletSeen};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    /// Stopped after the cheap screen (a hard check failed).
    Screened,
    /// Full evidence gathered.
    Full,
}

#[derive(Debug, Clone, Serialize)]
pub struct Vetting {
    pub mint: String,
    pub symbol: Option<String>,
    pub name: Option<String>,
    pub pool_address: Option<String>,
    pub dex: Option<String>,
    pub stage: Stage,
    pub score: i32,
    pub decision: Decision,
    pub checks: Vec<CheckResult>,
    pub judgments: Option<TokenJudgments>,
    pub trade_stats: Option<TradeStats>,
    pub facts: FactSet,
    /// Large holders and top traders, kept so later outcomes can be tied back to wallets.
    #[serde(skip)]
    pub wallets: Vec<WalletSeen>,
    pub errors: Vec<String>,
    pub preset: Preset,
    pub vetted_at: String,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct VetOpts {
    /// Stop after stage 1 when a hard check fails (the scout uses this to save calls).
    pub early_exit: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("CoinGecko has no data for {mint} yet: {details}")]
    NoData { mint: String, details: String },
}

#[derive(Clone)]
pub struct Engine {
    pub cg: Arc<CoinGecko>,
    pub rpc: Arc<SolanaRpc>,
    pub jev: Option<Arc<Jev>>,
    pub wallet_book: Option<Arc<WalletBook>>,
}

impl Engine {
    pub fn new(cg: Arc<CoinGecko>, rpc: Arc<SolanaRpc>, jev: Option<Arc<Jev>>) -> Self {
        Self { cg, rpc, jev, wallet_book: None }
    }

    /// Lets the engine recognise wallets that profited before earlier rugs.
    pub fn with_wallet_book(mut self, book: Arc<WalletBook>) -> Self {
        self.wallet_book = Some(book);
        self
    }

    /// Gathers evidence once and judges it with `rules`.
    pub async fn vet(&self, mint: &str, pool: Option<&str>, rules: &Rules, opts: VetOpts) -> Result<Vetting, EngineError> {
        let (ev, stage) = self.gather(mint, pool, rules, opts).await?;
        Ok(judge(&ev, stage, rules))
    }

    /// Collects evidence. With `early_exit`, stops after the cheap screen when `screen_rules`
    /// already hard-fail the token. Screen with the loosest rules you'll judge with, then call
    /// [`judge`] once per rule set: judging is pure and makes no API calls.
    pub async fn gather(
        &self,
        mint: &str,
        pool: Option<&str>,
        screen_rules: &Rules,
        opts: VetOpts,
    ) -> Result<(Evidence, Stage), EngineError> {
        let mut ev = Evidence::new(mint.trim());
        ev.load_info(&self.cg).await;
        // A graduated launchpad token trades in its destination pool; the launchpad pool is drained
        // by the migration (which would otherwise look like a liquidity pull).
        let migrated = ev
            .info
            .as_ref()
            .and_then(|i| i.launchpad_details.as_ref())
            .filter(|l| l.completed)
            .and_then(|l| l.migrated_destination_pool_address.clone());
        let pool = match (&migrated, pool) {
            (Some(dest), Some(given)) if dest != given => Some(dest.as_str()),
            (Some(dest), None) => Some(dest.as_str()),
            _ => pool,
        };
        ev.load_pool(&self.cg, pool).await;
        if ev.pool.is_none() && pool.is_some() {
            // The given/destination pool may not be indexed yet: fall back to the token's deepest pool.
            ev.load_pool(&self.cg, None).await;
        }
        if ev.info.is_none() && ev.pool.is_none() {
            return Err(EngineError::NoData { mint: mint.into(), details: ev.errors.join("; ") });
        }
        if opts.early_exit && checks::run_checks(&ev, screen_rules).iter().any(|c| c.hard) {
            return Ok((ev, Stage::Screened));
        }
        ev.load_deep(&self.cg, &self.rpc, self.jev.as_deref()).await;
        ev.load_wallets(&self.cg, self.wallet_book.as_deref()).await;
        Ok((ev, Stage::Full))
    }
}

/// Judges gathered evidence with `rules`: checks, score, decision. Pure (no I/O).
pub fn judge(ev: &Evidence, stage: Stage, rules: &Rules) -> Vetting {
    let checks = checks::run_checks(ev, rules);
    let score = checks::score(&checks);
    let decision = decide::decide(&checks, score, ev.judgments.as_ref(), rules);
    Vetting {
        mint: ev.mint.clone(),
        symbol: ev.symbol().map(str::to_string).or_else(|| ev.onchain.as_ref().and_then(|m| m.metadata.symbol.clone())),
        name: ev.info.as_ref().and_then(|i| i.name.clone()).or_else(|| ev.onchain.as_ref().and_then(|m| m.metadata.name.clone())),
        pool_address: ev.pool_address.clone(),
        dex: ev.dex.clone(),
        stage,
        score,
        decision,
        checks,
        judgments: ev.judgments.clone(),
        trade_stats: ev.trade_stats.clone(),
        facts: ev.facts.clone(),
        wallets: ev.wallets_seen(),
        errors: ev.errors.clone(),
        preset: rules.preset,
        vetted_at: now_iso(),
    }
}
