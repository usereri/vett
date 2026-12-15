//! Autopilot: per-chat agent wallets that buy BUY-ELIGIBLE alerts, live on mainnet with small
//! amounts, or in paper mode.
//!
//! - **Live:** the user deposits SOL into their agent wallet; the balance is the hard cap.
//!   **Paper:** a virtual SOL balance takes the fills; quotes are real, nothing is signed or sent.
//!   Per-trade size, a rolling 24 h spend cap and a max number of open positions apply to both.
//! - Every buy goes Jupiter quote → price guard (quote vs the pool's latest trade price, or
//!   CoinGecko's price when there's no recent trade; price impact) → swap signed by the agent
//!   wallet. A guard block on the price gap gets one re-quote 15 s later; a final block is
//!   recorded with the market price, so the report card can show whether the guard was right.
//! - The exit engine ([`Autopilot::check_exits`]) checks every open position's pool and sells by
//!   the wallet's exit profile: steps of profit ("trims"), a breakeven stop after the first trim,
//!   a trailing stop on the remainder, stop-loss, liquidity pulled, max hold. Sells are never
//!   blocked by the guard: getting out matters more than the price.
//! - Keys are sealed at rest (see [`keys`]); one lock serializes all wallet transactions.

pub mod keys;

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use serde_json::json;
use solana_sdk::instruction::{AccountMeta, Instruction};
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::{Keypair, Signer};
use solana_sdk::transaction::{Transaction, VersionedTransaction};
use sqlx::Row;
use tokio::sync::Mutex;
use vett_core::autopilot::exits::{self, PROFILES};
use vett_core::autopilot::{
    ExitAction, ExitTrigger, GuardInput, GuardLimits, GuardResult, ProfitCheck, Snapshot, check_price_guard, check_profit, next_exit,
};
use vett_core::coingecko::CoinGecko;
use vett_core::coingecko::types::num;
use vett_core::engine::{Preset, Vetting};
use vett_core::jupiter::{Jupiter, Quote, SOL_MINT};
use vett_core::solana::SolanaRpc;

use crate::store::{Store, now};
use crate::txsend::{is_expired, latest_blockhash, no_cache, send_and_confirm};
use keys::MasterKey;

pub const LAMPORTS_PER_SOL: u64 = 1_000_000_000;
/// Kept in the wallet for network fees and the token account's rent on each buy.
pub const FEE_RESERVE: u64 = 5_000_000;
/// Paper mode's starting (and reset) balance.
pub const PAPER_START: u64 = LAMPORTS_PER_SOL;
/// Smallest balance a system account may keep (rent exemption for 0 data bytes).
const RENT_EXEMPT_MIN: u64 = 890_880;
/// Exits accept more slippage: a sell that fails to land is worse than a worse price.
const SELL_SLIPPAGE_BPS: u32 = 1_500;
const SYSTEM_PROGRAM: &str = "11111111111111111111111111111111";
/// A guard block on the price gap is re-quoted once, this much later.
const REQUOTE_AFTER: Duration = Duration::from_secs(15);
/// The pool's latest trade counts as the market price if it's at most this old.
const TRADE_FRESH_SECS: i64 = 120;
/// Trades smaller than this (USD) are ignored for the reference price (dust can print odd prices).
const REFERENCE_MIN_TRADE_USD: f64 = 5.0;

pub const TRADE_CHOICES: [u64; 3] = [5_000_000, 10_000_000, 20_000_000];
pub const CAP_CHOICES: [u64; 3] = [20_000_000, 50_000_000, 100_000_000];
pub const MAX_POS_CHOICES: [i64; 3] = [1, 2, 3];

#[derive(Debug, Clone)]
pub struct AgentWallet {
    pub chat_id: i64,
    pub pubkey: String,
    pub enabled: bool,
    pub trade_lamports: u64,
    pub daily_cap_lamports: u64,
    pub max_positions: i64,
    pub exit_profile: String,
    /// Paper mode: virtual balance, nothing signed or sent.
    pub paper: bool,
    pub paper_lamports: u64,
}

#[derive(Debug, Clone)]
pub struct Position {
    pub id: i64,
    pub chat_id: i64,
    pub paper: bool,
    pub pool_address: Option<String>,
    pub mint: String,
    pub symbol: Option<String>,
    pub status: String,
    pub opened_at: i64,
    pub sol_in_lamports: u64,
    /// Effective price paid (SOL in × SOL price ÷ tokens received).
    pub entry_price_usd: Option<f64>,
    pub entry_reserve_usd: Option<f64>,
    pub last_price_usd: Option<f64>,
    pub peak_price_usd: Option<f64>,
    /// Tokens bought (raw units) and still held.
    pub tokens_raw: u64,
    pub tokens_left: u64,
    pub trims_done: usize,
    pub exit_attempts: i64,
    /// After a failed sale: don't retry before this time.
    pub next_exit_at: Option<i64>,
    pub buy_sig: Option<String>,
    /// SOL received so far (trims included).
    pub sol_out_lamports: u64,
    pub exit_reason: Option<String>,
}

/// What the exit engine did for one position.
#[derive(Debug)]
pub struct ExitEvent {
    pub position: Position,
    pub trigger: String,
    pub result: Result<SellOutcome, String>,
}

/// Autopilot results for a chat since some time: closed trades in SOL, open ones as a % move.
#[derive(Debug, Default)]
pub struct Pnl {
    pub closed: usize,
    pub wins: usize,
    pub sol_in: u64,
    pub sol_out: u64,
    /// Exit rule → count (stop-loss, take-profit, liquidity pulled, max hold, manual /sell, ...).
    pub exits: std::collections::BTreeMap<String, usize>,
    pub open: usize,
    pub open_sol_in: u64,
    /// SOL already taken from open positions by trims.
    pub open_taken: u64,
    /// Size-weighted price move of open positions vs entry (from the exit engine's last check).
    pub open_change: Option<f64>,
}

/// Buys the guard blocked since some time, and what the price did 1 h later.
#[derive(Debug, Default)]
pub struct BlockedReport {
    pub count: usize,
    /// Price change 1 h after the block (−1.0 when the liquidity was pulled).
    pub changes: Vec<f64>,
    pub pulled: usize,
}

#[derive(Debug)]
pub enum BuyOutcome {
    Bought { position: Box<Position>, guard: GuardResult },
    /// Not attempted: off, cap reached, guard blocked, ... (the reason is user-facing).
    Skipped(String),
}

#[derive(Debug)]
pub struct SellOutcome {
    /// None in paper mode.
    pub sig: Option<String>,
    pub sol_out: u64,
    /// The position is fully sold (not just trimmed).
    pub closed: bool,
    /// Share of the original position sold by this sell.
    pub sold_fraction: f64,
}

pub struct Autopilot {
    pub rpc: Arc<SolanaRpc>,
    pub cg: Arc<CoinGecko>,
    pub jup: Jupiter,
    pub store: Store,
    master: MasterKey,
    /// One wallet transaction at a time: keeps cap checks and balances consistent.
    lock: Mutex<()>,
}

pub fn sol(lamports: u64) -> String {
    let s = format!("{:.4}", lamports as f64 / LAMPORTS_PER_SOL as f64);
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s.is_empty() { "0".into() } else { s.into() }
}

impl Autopilot {
    pub fn new(rpc: Arc<SolanaRpc>, cg: Arc<CoinGecko>, store: Store, master: MasterKey) -> Self {
        Self { rpc, cg, jup: Jupiter::from_env(), store, master, lock: Mutex::new(()) }
    }

    /// Enabled when `VETT_MASTER_KEY` is set.
    pub fn from_env(rpc: Arc<SolanaRpc>, cg: Arc<CoinGecko>, store: Store) -> Option<Self> {
        match MasterKey::from_env() {
            Ok(mk) => Some(Self::new(rpc, cg, store, mk)),
            Err(e) => {
                tracing::warn!(error = %e, "Autopilot disabled");
                None
            }
        }
    }

    /* ---------------- wallets ---------------- */

    pub async fn wallet(&self, chat_id: i64) -> Result<Option<AgentWallet>> {
        let r = sqlx::query(
            "SELECT chat_id, pubkey, enabled, trade_lamports, daily_cap_lamports, max_positions, exit_profile, mode, paper_lamports \
             FROM agent_wallets WHERE chat_id = ?",
        )
        .bind(chat_id)
        .fetch_optional(&self.store.pool)
        .await?;
        Ok(r.map(|r| AgentWallet {
            chat_id: r.get("chat_id"),
            pubkey: r.get("pubkey"),
            enabled: r.get::<i64, _>("enabled") == 1,
            trade_lamports: r.get::<i64, _>("trade_lamports") as u64,
            daily_cap_lamports: r.get::<i64, _>("daily_cap_lamports") as u64,
            max_positions: r.get("max_positions"),
            exit_profile: r.get("exit_profile"),
            paper: r.get::<String, _>("mode") == "paper",
            paper_lamports: r.get::<i64, _>("paper_lamports").max(0) as u64,
        }))
    }

    /// The chat's wallet, created (off) on first use.
    pub async fn wallet_or_create(&self, chat_id: i64) -> Result<AgentWallet> {
        if let Some(w) = self.wallet(chat_id).await? {
            return Ok(w);
        }
        let kp = Keypair::new();
        let sealed = self.master.seal(chat_id, &kp)?;
        sqlx::query("INSERT OR IGNORE INTO agent_wallets (chat_id, pubkey, secret_enc, created_at, mode) VALUES (?, ?, ?, ?, 'paper')")
            .bind(chat_id)
            .bind(kp.pubkey().to_string())
            .bind(sealed)
            .bind(now())
            .execute(&self.store.pool)
            .await?;
        tracing::info!(chat = chat_id, pubkey = %kp.pubkey(), "agent wallet created");
        self.wallet(chat_id).await?.context("wallet just created")
    }

    /// `field` is one of the fixed names below, never user input.
    pub async fn set(&self, chat_id: i64, field: &str, value: i64) -> Result<()> {
        let q = match field {
            "enabled" => "UPDATE agent_wallets SET enabled = ? WHERE chat_id = ?",
            "trade" => "UPDATE agent_wallets SET trade_lamports = ? WHERE chat_id = ?",
            "cap" => "UPDATE agent_wallets SET daily_cap_lamports = ? WHERE chat_id = ?",
            "maxpos" => "UPDATE agent_wallets SET max_positions = ? WHERE chat_id = ?",
            "paper" => "UPDATE agent_wallets SET mode = CASE ? WHEN 1 THEN 'paper' ELSE 'live' END WHERE chat_id = ?",
            "paperreset" => "UPDATE agent_wallets SET paper_lamports = ? WHERE chat_id = ?",
            _ => bail!("unknown setting"),
        };
        let value = if field == "paperreset" { PAPER_START as i64 } else { value };
        sqlx::query(q).bind(value).bind(chat_id).execute(&self.store.pool).await?;
        Ok(())
    }

    pub async fn set_exit_profile(&self, chat_id: i64, name: &str) -> Result<()> {
        anyhow::ensure!(PROFILES.iter().any(|p| p.name == name), "unknown exit profile");
        sqlx::query("UPDATE agent_wallets SET exit_profile = ? WHERE chat_id = ?").bind(name).bind(chat_id).execute(&self.store.pool).await?;
        Ok(())
    }

    async fn keypair_for(&self, w: &AgentWallet) -> Result<Keypair> {
        let sealed: Vec<u8> = sqlx::query_scalar("SELECT secret_enc FROM agent_wallets WHERE chat_id = ?")
            .bind(w.chat_id)
            .fetch_one(&self.store.pool)
            .await?;
        self.master.open(w.chat_id, &w.pubkey, &sealed)
    }

    pub async fn balance(&self, pubkey: &str) -> Result<u64> {
        let r: serde_json::Value = self.rpc.call("getBalance", json!([pubkey, { "commitment": "confirmed" }]), no_cache()).await?;
        r["value"].as_u64().ok_or_else(|| anyhow!("getBalance: no value"))
    }

    /// Raw token balance and the token program of the owner's accounts for `mint`.
    async fn token_balance(&self, owner: &str, mint: &str) -> Result<(u64, Vec<(String, String)>)> {
        let r: serde_json::Value = self
            .rpc
            .call("getTokenAccountsByOwner", json!([owner, { "mint": mint }, { "encoding": "jsonParsed", "commitment": "confirmed" }]), no_cache())
            .await?;
        let mut total = 0u64;
        let mut accounts = Vec::new();
        for a in r["value"].as_array().into_iter().flatten() {
            let amount = a["account"]["data"]["parsed"]["info"]["tokenAmount"]["amount"].as_str().and_then(|s| s.parse::<u64>().ok());
            total += amount.unwrap_or(0);
            if let (Some(addr), Some(program)) = (a["pubkey"].as_str(), a["account"]["owner"].as_str()) {
                accounts.push((addr.to_string(), program.to_string()));
            }
        }
        Ok((total, accounts))
    }

    /* ---------------- positions ---------------- */

    pub async fn positions(&self, chat_id: i64, statuses: &[&str]) -> Result<Vec<Position>> {
        let rows = sqlx::query(
            "SELECT * FROM positions WHERE chat_id = ? AND status IN (SELECT value FROM json_each(?)) ORDER BY opened_at DESC LIMIT 20",
        )
        .bind(chat_id)
        .bind(serde_json::to_string(statuses)?)
        .fetch_all(&self.store.pool)
        .await?;
        Ok(rows.iter().map(position_from_row).collect())
    }

    /// SOL committed in the last 24 h in one mode (open, closed and in-flight buys).
    pub async fn spent_24h(&self, chat_id: i64, paper: bool) -> Result<u64> {
        let n: Option<i64> = sqlx::query_scalar(
            "SELECT SUM(sol_in_lamports) FROM positions WHERE chat_id = ? AND paper = ? AND opened_at > ? AND status IN ('opening', 'open', 'closed')",
        )
        .bind(chat_id)
        .bind(paper as i64)
        .bind(now() - 86_400)
        .fetch_one(&self.store.pool)
        .await?;
        Ok(n.unwrap_or(0) as u64)
    }

    async fn position(&self, id: i64) -> Result<Position> {
        let r = sqlx::query("SELECT * FROM positions WHERE id = ?").bind(id).fetch_one(&self.store.pool).await?;
        Ok(position_from_row(&r))
    }

    /* ---------------- buy ---------------- */

    /// Why the chat can't buy `mint` right now, if anything: off, already held, limits, balance.
    async fn cannot_buy(&self, w: &AgentWallet, mint: &str) -> Result<Option<String>> {
        if !w.enabled {
            return Ok(Some("Autopilot is off".into()));
        }
        let held: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM positions WHERE chat_id = ? AND paper = ? AND mint = ? AND status IN ('opening', 'open')")
                .bind(w.chat_id)
                .bind(w.paper as i64)
                .bind(mint)
                .fetch_one(&self.store.pool)
                .await?;
        if held > 0 {
            return Ok(Some("already holding this token".into()));
        }
        let open: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM positions WHERE chat_id = ? AND paper = ? AND status IN ('opening', 'open')")
            .bind(w.chat_id)
            .bind(w.paper as i64)
            .fetch_one(&self.store.pool)
            .await?;
        if open >= w.max_positions {
            return Ok(Some(format!("{open} open positions, your limit is {}", w.max_positions)));
        }
        let amount = w.trade_lamports;
        // The daily cap protects real money; in paper mode it would only discard data. The
        // virtual balance and the open-position limit still apply.
        let spent = if w.paper { 0 } else { self.spent_24h(w.chat_id, w.paper).await? };
        if !w.paper && spent + amount > w.daily_cap_lamports {
            return Ok(Some(format!("daily cap: {} of {} SOL used in the last 24 h", sol(spent), sol(w.daily_cap_lamports))));
        }
        if w.paper {
            if w.paper_lamports < amount {
                return Ok(Some(format!("paper balance is {} SOL (reset it in /autopilot)", sol(w.paper_lamports))));
            }
        } else {
            let balance = self.balance(&w.pubkey).await?;
            if balance < amount + FEE_RESERVE {
                return Ok(Some(format!(
                    "wallet holds {} SOL; a {} SOL buy needs {} SOL (fees and the token account's rent)",
                    sol(balance),
                    sol(amount),
                    sol(amount + FEE_RESERVE)
                )));
            }
        }
        Ok(None)
    }

    /// Buys `v`'s token for the chat if Autopilot is on and every limit and the price guard allow
    /// it. The guard uses the limits of `v`'s preset (the chat's).
    pub async fn buy(&self, chat_id: i64, v: &Vetting) -> Result<BuyOutcome> {
        let Some(w) = self.wallet(chat_id).await? else { return Ok(BuyOutcome::Skipped("no agent wallet".into())) };
        if v.decision.action != vett_core::engine::Action::Buy {
            return Ok(BuyOutcome::Skipped(format!("Vett rates it {}, not CLEARED", v.decision.action.label())));
        }
        // Cheap checks first, without the lock, so a blocked buy costs no quotes.
        if let Some(r) = self.cannot_buy(&w, &v.mint).await? {
            return Ok(BuyOutcome::Skipped(r));
        }
        let Some(decimals) = v.facts.value::<u8>("mint.decimals") else {
            return Ok(BuyOutcome::Skipped("token decimals unknown, so the price guard can't run".into()));
        };
        let limits = GuardLimits::for_preset(v.preset);
        let amount = w.trade_lamports;
        let pool = v.pool_address.as_deref();

        // Quote and guard outside the lock (a re-quote waits 15 s; exits must not wait on it).
        let (mut quote, mut guard, mut token_cg) = match guarded_quote(&self.jup, &self.cg, &v.mint, pool, amount, decimals, &limits).await {
            Ok(q) => q,
            Err(e) => return Ok(BuyOutcome::Skipped(e.to_string())),
        };
        if !guard.ok && guard.deviation_blocked && guard.price_impact <= limits.max_price_impact {
            tracing::info!(mint = %v.mint, reasons = ?guard.reasons, "price guard blocked, re-quoting in 15 s");
            tokio::time::sleep(REQUOTE_AFTER).await;
            if let Ok(q) = guarded_quote(&self.jup, &self.cg, &v.mint, pool, amount, decimals, &limits).await {
                (quote, guard, token_cg) = q;
            }
        }
        if !guard.ok {
            let reason = format!("price guard: {}", guard.reasons.join("; "));
            self.record_blocked(&w, v, &guard, &reason).await;
            return Ok(BuyOutcome::Skipped(reason));
        }

        let _g = self.lock.lock().await;
        // Re-check under the lock: another buy may have used the slot or the cap meanwhile.
        let w = self.wallet(chat_id).await?.context("no agent wallet")?;
        if let Some(r) = self.cannot_buy(&w, &v.mint).await? {
            return Ok(BuyOutcome::Skipped(r));
        }
        let sol_usd = guard.in_price_usd;
        let entry_reserve = v.facts.value::<Option<f64>>("pool.reserve_usd").flatten();
        let entry_for = |tokens: u64| {
            let units = tokens as f64 / 10f64.powi(decimals as i32);
            if units > 0.0 { Some(amount as f64 / LAMPORTS_PER_SOL as f64 * sol_usd / units) } else { token_cg }
        };

        if w.paper {
            // Filled at the quote: what a real swap would most likely have received.
            let tokens = quote.out_amount_u64();
            let entry = entry_for(tokens);
            let id: i64 = sqlx::query_scalar(
                "INSERT INTO positions (chat_id, mint, symbol, pool_address, status, opened_at, sol_in_lamports, decimals, entry_price_usd, \
                 entry_reserve_usd, peak_price_usd, guard_json, tokens_raw, tokens_left, paper) \
                 VALUES (?, ?, ?, ?, 'open', ?, ?, ?, ?, ?, ?, ?, ?, ?, 1) RETURNING id",
            )
            .bind(chat_id)
            .bind(&v.mint)
            .bind(&v.symbol)
            .bind(&v.pool_address)
            .bind(now())
            .bind(amount as i64)
            .bind(decimals as i64)
            .bind(entry)
            .bind(entry_reserve)
            .bind(entry)
            .bind(serde_json::to_string(&guard)?)
            .bind(tokens.to_string())
            .bind(tokens.to_string())
            .fetch_one(&self.store.pool)
            .await?;
            sqlx::query("UPDATE agent_wallets SET paper_lamports = paper_lamports - ? WHERE chat_id = ?")
                .bind(amount as i64)
                .bind(chat_id)
                .execute(&self.store.pool)
                .await?;
            tracing::info!(chat = chat_id, mint = %v.mint, "autopilot paper-bought");
            return Ok(BuyOutcome::Bought { position: Box::new(self.position(id).await?), guard });
        }

        // Live: reserve the spend before sending, so the cap holds even if confirmation is slow.
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO positions (chat_id, mint, symbol, pool_address, status, opened_at, sol_in_lamports, decimals, entry_price_usd, guard_json) \
             VALUES (?, ?, ?, ?, 'opening', ?, ?, ?, ?, ?) RETURNING id",
        )
        .bind(chat_id)
        .bind(&v.mint)
        .bind(&v.symbol)
        .bind(&v.pool_address)
        .bind(now())
        .bind(amount as i64)
        .bind(decimals as i64)
        .bind(token_cg)
        .bind(serde_json::to_string(&guard)?)
        .fetch_one(&self.store.pool)
        .await?;

        let kp = self.keypair_for(&w).await?;
        let result = async {
            let mut quote = quote;
            let mut retried = false;
            let sig = loop {
                let swap = self.jup.swap_transaction(&quote, &w.pubkey).await?;
                let (wire, pending_sig) = sign_swap_with_sig(&swap.swap_transaction, &kp)?;
                // Saved before sending: if Vett stops mid-buy, startup reconciliation can look it up.
                sqlx::query("UPDATE positions SET buy_sig = ? WHERE id = ?").bind(&pending_sig).bind(id).execute(&self.store.pool).await?;
                match send_and_confirm(&self.rpc, &wire, swap.last_valid_block_height).await {
                    Ok(sig) => break sig,
                    // Dropped by the network (provably never landed): one retry, re-guarded.
                    Err(e) if is_expired(&e) && !retried => {
                        retried = true;
                        tracing::info!(mint = %v.mint, "buy dropped by the network, retrying with a fresh quote");
                        let (q, g, _) = guarded_quote(&self.jup, &self.cg, &v.mint, pool, amount, decimals, &limits).await?;
                        if !g.ok {
                            bail!("the network dropped the first attempt (nothing spent) and the retry was blocked by the price guard: {}", g.reasons.join("; "));
                        }
                        quote = q;
                    }
                    Err(e) => return Err(e),
                }
            };
            let (tokens, _) = self.token_balance(&w.pubkey, &v.mint).await?;
            anyhow::Ok((sig, tokens))
        }
        .await;
        match result {
            Ok((sig, tokens)) => {
                // Effective entry price, slippage included: what the exit rules measure against.
                let entry = entry_for(tokens);
                sqlx::query(
                    "UPDATE positions SET status = 'open', buy_sig = ?, tokens_raw = ?, tokens_left = ?, entry_price_usd = ?, \
                     entry_reserve_usd = ?, peak_price_usd = ? WHERE id = ?",
                )
                .bind(&sig)
                .bind(tokens.to_string())
                .bind(tokens.to_string())
                .bind(entry)
                .bind(entry_reserve)
                .bind(entry)
                .bind(id)
                .execute(&self.store.pool)
                .await?;
                tracing::info!(chat = chat_id, mint = %v.mint, %sig, "autopilot bought");
                Ok(BuyOutcome::Bought { position: Box::new(self.position(id).await?), guard })
            }
            Err(e) => {
                sqlx::query("UPDATE positions SET status = 'failed', error = ? WHERE id = ?")
                    .bind(e.to_string())
                    .bind(id)
                    .execute(&self.store.pool)
                    .await?;
                Err(e)
            }
        }
    }

    async fn record_blocked(&self, w: &AgentWallet, v: &Vetting, guard: &GuardResult, reason: &str) {
        let r = sqlx::query(
            "INSERT INTO blocked_buys (chat_id, mint, symbol, pool_address, blocked_at, price_usd, reserve_usd, reason, paper) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(w.chat_id)
        .bind(&v.mint)
        .bind(&v.symbol)
        .bind(&v.pool_address)
        .bind(now())
        .bind(Some(guard.out_price_usd).filter(|p| *p > 0.0))
        .bind(v.facts.value::<Option<f64>>("pool.reserve_usd").flatten())
        .bind(reason)
        .bind(w.paper as i64)
        .execute(&self.store.pool)
        .await;
        if let Err(e) = r {
            tracing::warn!(error = %e, "record blocked buy");
        }
    }

    /* ---------------- sell ---------------- */

    /// Sells an open position back to SOL: all of what's left (`fraction` None), or a trim of
    /// `fraction` of the original amount. A live position fully sold also closes its empty token
    /// account to reclaim the rent.
    pub async fn sell(&self, chat_id: i64, position_id: i64, reason: &str, fraction: Option<f64>) -> Result<SellOutcome> {
        let _g = self.lock.lock().await;
        let w = self.wallet(chat_id).await?.context("no agent wallet")?;
        let p = self.position(position_id).await?;
        if p.status != "open" {
            bail!("position is {}, not open", p.status);
        }
        let remaining = if p.paper { p.tokens_left } else { self.token_balance(&w.pubkey, &p.mint).await?.0 };
        if remaining == 0 {
            self.finish_sell(&p, 0, 0, None, &format!("{reason} (no tokens left)"), true, false).await?;
            bail!("no {} left in the wallet", p.symbol.as_deref().unwrap_or("tokens"));
        }
        let original = p.tokens_raw.max(remaining);
        let mut amount = match fraction {
            Some(f) => ((original as f64 * f).round() as u64).min(remaining),
            None => remaining,
        };
        // Don't leave dust behind a trim.
        if remaining - amount < original / 50 {
            amount = remaining;
        }
        let closes = amount == remaining;

        let (sig, sol_out) = if p.paper {
            let quote =
                self.jup.quote(&p.mint, SOL_MINT, amount, SELL_SLIPPAGE_BPS).await.map_err(|e| anyhow!("no Jupiter route: {e}"))?;
            (None, quote.out_amount_u64())
        } else {
            let kp = self.keypair_for(&w).await?;
            // A sell the network drops is retried once with a fresh quote (the exit engine also
            // keeps retrying on its next pass).
            let mut retried = false;
            let (sig, out) = loop {
                let quote =
                    self.jup.quote(&p.mint, SOL_MINT, amount, SELL_SLIPPAGE_BPS).await.map_err(|e| anyhow!("no Jupiter route: {e}"))?;
                let swap = self.jup.swap_transaction(&quote, &w.pubkey).await?;
                match self.sign_and_send(&swap.swap_transaction, swap.last_valid_block_height, &kp).await {
                    Ok(sig) => break (sig, quote.out_amount_u64()),
                    Err(e) if is_expired(&e) && !retried => {
                        retried = true;
                        tracing::info!(mint = %p.mint, "sell dropped by the network, retrying");
                    }
                    Err(e) => return Err(e),
                }
            };
            if closes && let Err(e) = self.close_empty_token_accounts(&w, &kp, &p.mint).await {
                tracing::warn!(error = %e, "closing empty token account");
            }
            (Some(sig), out)
        };
        self.finish_sell(&p, amount, sol_out, sig.as_deref(), reason, closes, fraction.is_some()).await?;
        if p.paper {
            sqlx::query("UPDATE agent_wallets SET paper_lamports = paper_lamports + ? WHERE chat_id = ?")
                .bind(sol_out as i64)
                .bind(chat_id)
                .execute(&self.store.pool)
                .await?;
        }
        tracing::info!(chat = chat_id, mint = %p.mint, sig = ?sig, reason, closes, paper = p.paper, "autopilot sold");
        Ok(SellOutcome { sig, sol_out, closed: closes, sold_fraction: amount as f64 / original.max(1) as f64 })
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_sell(&self, p: &Position, tokens: u64, sol_out: u64, sig: Option<&str>, reason: &str, closes: bool, trim: bool) -> Result<()> {
        sqlx::query("INSERT INTO position_sells (position_id, at, tokens_raw, sol_out, sig, reason) VALUES (?, ?, ?, ?, ?, ?)")
            .bind(p.id)
            .bind(now())
            .bind(tokens.to_string())
            .bind(sol_out as i64)
            .bind(sig)
            .bind(reason)
            .execute(&self.store.pool)
            .await?;
        let left = p.tokens_left.saturating_sub(tokens);
        if closes {
            sqlx::query(
                "UPDATE positions SET status = 'closed', closed_at = ?, tokens_left = '0', sol_out_lamports = COALESCE(sol_out_lamports, 0) + ?, \
                 sell_sig = ?, exit_reason = ? WHERE id = ?",
            )
            .bind(now())
            .bind(sol_out as i64)
            .bind(sig)
            .bind(reason)
            .bind(p.id)
            .execute(&self.store.pool)
            .await?;
        } else {
            sqlx::query(
                "UPDATE positions SET tokens_left = ?, sol_out_lamports = COALESCE(sol_out_lamports, 0) + ?, trims_done = trims_done + ? WHERE id = ?",
            )
            .bind(left.to_string())
            .bind(sol_out as i64)
            .bind(trim as i64)
            .bind(p.id)
            .execute(&self.store.pool)
            .await?;
        }
        Ok(())
    }

    async fn sign_and_send(&self, swap_b64: &str, last_valid_block_height: u64, kp: &Keypair) -> Result<String> {
        send_and_confirm(&self.rpc, &sign_swap(swap_b64, kp)?, last_valid_block_height).await
    }

    /// SPL `CloseAccount` (instruction 9) for each empty token account of `mint`: ~0.002 SOL back each.
    async fn close_empty_token_accounts(&self, w: &AgentWallet, kp: &Keypair, mint: &str) -> Result<()> {
        let (left, accounts) = self.token_balance(&w.pubkey, mint).await?;
        if left > 0 || accounts.is_empty() {
            return Ok(());
        }
        let owner = kp.pubkey();
        let ixs: Vec<Instruction> = accounts
            .iter()
            .map(|(acc, program)| -> Result<Instruction> {
                Ok(Instruction::new_with_bytes(
                    Pubkey::from_str(program)?,
                    &[9],
                    vec![AccountMeta::new(Pubkey::from_str(acc)?, false), AccountMeta::new(owner, false), AccountMeta::new_readonly(owner, true)],
                ))
            })
            .collect::<Result<_>>()?;
        let (bh, last_valid) = latest_blockhash(&self.rpc).await?;
        let tx = Transaction::new_signed_with_payer(&ixs, Some(&owner), &[kp], bh);
        send_and_confirm(&self.rpc, &bincode::serialize(&tx)?, last_valid).await?;
        Ok(())
    }

    /// The chat's latest Autopilot attempt on `mint` failed to land (dropped, interrupted), and
    /// nothing is held or in flight. A buy skipped on purpose (off, limits, guard) leaves no row.
    pub async fn last_buy_failed(&self, chat_id: i64, mint: &str) -> bool {
        let last: Option<String> = sqlx::query_scalar("SELECT status FROM positions WHERE chat_id = ? AND mint = ? ORDER BY id DESC LIMIT 1")
            .bind(chat_id)
            .bind(mint)
            .fetch_optional(&self.store.pool)
            .await
            .ok()
            .flatten();
        last.as_deref() == Some("failed")
    }

    /* ---------------- reconciliation ---------------- */

    /// Settles live buys left at 'opening' by a previous run that stopped mid-buy. Call once at
    /// startup, before any buy runs: every 'opening' row is then an orphan. A buy that landed (its
    /// signature confirmed, or the wallet holds the token) becomes an open position; anything else
    /// is marked failed with nothing spent. Returns (opened, failed) symbols.
    pub async fn reconcile(&self) -> Result<(Vec<String>, Vec<String>)> {
        let _g = self.lock.lock().await;
        let rows = sqlx::query("SELECT * FROM positions WHERE status = 'opening' AND paper = 0").fetch_all(&self.store.pool).await?;
        let (mut opened, mut failed) = (Vec::new(), Vec::new());
        for r in &rows {
            let p = position_from_row(r);
            let sym = p.symbol.clone().unwrap_or_else(|| p.mint.clone());
            let Some(w) = self.wallet(p.chat_id).await? else { continue };
            let landed = match &p.buy_sig {
                Some(sig) => {
                    let st: serde_json::Value = self
                        .rpc
                        .call("getSignatureStatuses", json!([[sig], { "searchTransactionHistory": true }]), no_cache())
                        .await?;
                    let s = &st["value"][0];
                    !s.is_null() && s["err"].is_null()
                }
                None => false,
            };
            let (tokens, _) = self.token_balance(&w.pubkey, &p.mint).await?;
            if landed || tokens > 0 {
                // Entry price stays CoinGecko's price at quote time (the effective price is unknown here).
                sqlx::query(
                    "UPDATE positions SET status = 'open', tokens_raw = ?, tokens_left = ?, peak_price_usd = entry_price_usd, \
                     error = 'recovered at startup' WHERE id = ?",
                )
                .bind(tokens.to_string())
                .bind(tokens.to_string())
                .bind(p.id)
                .execute(&self.store.pool)
                .await?;
                opened.push(sym);
            } else {
                sqlx::query("UPDATE positions SET status = 'failed', error = 'interrupted before the buy landed; nothing spent' WHERE id = ?")
                    .bind(p.id)
                    .execute(&self.store.pool)
                    .await?;
                failed.push(sym);
            }
        }
        Ok((opened, failed))
    }

    /* ---------------- exits ---------------- */

    /// Sells the chat's open position(s) in `mint` entirely (a BUY alert failed its follow-up).
    pub async fn sell_open(&self, chat_id: i64, mint: &str, reason: &str) -> Vec<(Position, Result<SellOutcome>)> {
        let open = self.positions(chat_id, &["open"]).await.unwrap_or_default();
        let mut out = Vec::new();
        for p in open.into_iter().filter(|p| p.mint == mint) {
            let r = self.sell(chat_id, p.id, reason, None).await;
            out.push((p, r));
        }
        out
    }

    /// pool → (base token mint, base price, quote price, liquidity), batched by 50.
    async fn pool_prices(&self, pools: &[String]) -> Result<HashMap<String, (Option<String>, Option<f64>, Option<f64>, Option<f64>)>> {
        let mut pools = pools.to_vec();
        pools.sort();
        pools.dedup();
        let mut seen = HashMap::new();
        for chunk in pools.chunks(50) {
            let r = self.cg.pools_multi("solana", chunk).await?;
            for p in &r.body.data {
                let a = &p.attributes;
                let base = p.rel_address("base_token").map(str::to_string);
                seen.insert(
                    a.address.clone(),
                    (base, num(a.base_token_price_usd.as_ref()), num(a.quote_token_price_usd.as_ref()), num(a.reserve_in_usd.as_ref())),
                );
            }
        }
        Ok(seen)
    }

    /// One pass of the exit engine over every open position (live and paper): one batched pools
    /// call, then each position's exit profile. Returns the sells attempted (done, or failed).
    pub async fn check_exits(&self) -> Result<Vec<ExitEvent>> {
        let rows = sqlx::query("SELECT * FROM positions WHERE status = 'open' AND pool_address IS NOT NULL")
            .fetch_all(&self.store.pool)
            .await?;
        let open: Vec<Position> = rows.iter().map(position_from_row).collect();
        if open.is_empty() {
            return Ok(Vec::new());
        }
        let pools: Vec<String> = open.iter().filter_map(|p| p.pool_address.clone()).collect();
        let seen = self.pool_prices(&pools).await?;
        let mut events = Vec::new();
        for p in open {
            let Some((base, base_px, quote_px, reserve)) = p.pool_address.as_ref().and_then(|a| seen.get(a)).cloned() else {
                tracing::debug!(mint = %p.mint, "exit check: pool not returned");
                continue;
            };
            let price = if base.as_deref() == Some(p.mint.as_str()) { base_px } else { quote_px };
            let peak = match (p.peak_price_usd, price) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            sqlx::query("UPDATE positions SET last_price_usd = ?, last_reserve_usd = ?, peak_price_usd = ?, last_checked = ? WHERE id = ?")
                .bind(price)
                .bind(reserve)
                .bind(peak)
                .bind(now())
                .bind(p.id)
                .execute(&self.store.pool)
                .await?;
            let Some(entry) = p.entry_price_usd else { continue };
            let profile = match self.wallet(p.chat_id).await? {
                Some(w) => exits::profile(&w.exit_profile),
                None => continue,
            };
            let snap = Snapshot {
                entry_price: entry,
                entry_reserve: p.entry_reserve_usd,
                price,
                reserve,
                held_secs: now() - p.opened_at,
                trims_done: p.trims_done,
                peak_price: peak,
            };
            let Some(action) = next_exit(&snap, &profile) else { continue };
            // A sale that failed (no route after a rug, network) waits before trying again.
            if p.next_exit_at.is_some_and(|t| t > now()) {
                continue;
            }
            // A take-profit must be real: a pool drained on one side shows an absurd price (and
            // liquidity valued at it), while a sale returns almost nothing. Ask Jupiter first.
            let action = match action.trigger() {
                ExitTrigger::TakeProfit { change, .. } => {
                    let target = profile.trims.get(p.trims_done).map(|t| t.gain).unwrap_or(change);
                    match self.realizable_gain(&p, &action).await {
                        Ok(real) => match check_profit(real, target) {
                            ProfitCheck::Take => action,
                            ProfitCheck::Wait => {
                                tracing::info!(mint = %p.mint, shown = change, real, "take-profit not realisable yet, waiting");
                                continue;
                            }
                            ProfitCheck::Unreal => ExitAction::All(ExitTrigger::PriceUnreal { shown: change, real }),
                        },
                        Err(e) => {
                            tracing::info!(mint = %p.mint, error = %e, "take-profit: no quote, waiting");
                            continue;
                        }
                    }
                }
                _ => action,
            };
            let reason = action.trigger().to_string();
            tracing::info!(chat = p.chat_id, mint = %p.mint, %reason, paper = p.paper, "exit triggered");
            let fraction = match action {
                ExitAction::All(_) => None,
                ExitAction::Part { fraction, .. } => Some(fraction),
            };
            let result = self.sell(p.chat_id, p.id, &reason, fraction).await;
            if result.is_err() {
                sqlx::query("UPDATE positions SET exit_attempts = exit_attempts + 1, next_exit_at = ? WHERE id = ?")
                    .bind(now() + exit_backoff_secs(p.exit_attempts))
                    .bind(p.id)
                    .execute(&self.store.pool)
                    .await?;
            }
            events.push(ExitEvent { position: p, trigger: reason, result: result.map_err(|e| e.to_string()) });
        }
        Ok(events)
    }

    /// The gain a sale for `action` would actually realise, from a Jupiter quote, against the
    /// SOL those tokens cost.
    async fn realizable_gain(&self, p: &Position, action: &ExitAction) -> Result<f64> {
        let amount = match action {
            ExitAction::Part { fraction, .. } => ((p.tokens_raw as f64 * fraction).round() as u64).min(p.tokens_left),
            ExitAction::All(_) => p.tokens_left,
        };
        if amount == 0 || p.tokens_raw == 0 {
            bail!("no tokens to quote");
        }
        let quote = self.jup.quote(&p.mint, SOL_MINT, amount, SELL_SLIPPAGE_BPS).await.map_err(|e| anyhow!("no Jupiter route: {e}"))?;
        let cost = p.sol_in_lamports as f64 * amount as f64 / p.tokens_raw as f64;
        Ok(quote.out_amount_u64() as f64 / cost - 1.0)
    }

    /// Fills in the market price 1 h after each guard-blocked buy (one batched call when due).
    pub async fn measure_blocked(&self) -> Result<usize> {
        let t = now();
        let rows = sqlx::query(
            "SELECT id, mint, pool_address FROM blocked_buys WHERE price_1h IS NULL AND pool_address IS NOT NULL \
             AND blocked_at + 3600 <= ? AND blocked_at + 3600 + 21600 > ?",
        )
        .bind(t)
        .bind(t)
        .fetch_all(&self.store.pool)
        .await?;
        if rows.is_empty() {
            return Ok(0);
        }
        let pools: Vec<String> = rows.iter().map(|r| r.get::<String, _>("pool_address")).collect();
        let seen = self.pool_prices(&pools).await?;
        for r in &rows {
            let (id, mint, pool): (i64, String, String) = (r.get("id"), r.get("mint"), r.get("pool_address"));
            // A pool GeckoTerminal no longer returns is recorded as empty: liquidity gone.
            let (price, reserve) = match seen.get(&pool) {
                Some((base, b, q, res)) => (if base.as_deref() == Some(mint.as_str()) { *b } else { *q }, *res),
                None => (None, Some(0.0)),
            };
            sqlx::query("UPDATE blocked_buys SET price_1h = ?, reserve_1h = ? WHERE id = ?")
                .bind(price.unwrap_or(0.0))
                .bind(reserve)
                .bind(id)
                .execute(&self.store.pool)
                .await?;
        }
        Ok(rows.len())
    }

    pub async fn blocked_report(&self, chat_id: i64, since: i64) -> Result<BlockedReport> {
        let rows = sqlx::query("SELECT price_usd, reserve_usd, price_1h, reserve_1h FROM blocked_buys WHERE chat_id = ? AND blocked_at >= ?")
            .bind(chat_id)
            .bind(since)
            .fetch_all(&self.store.pool)
            .await?;
        let mut rep = BlockedReport { count: rows.len(), ..Default::default() };
        for r in &rows {
            let (p0, r0, p1, r1): (Option<f64>, Option<f64>, Option<f64>, Option<f64>) =
                (r.get("price_usd"), r.get("reserve_usd"), r.get("price_1h"), r.get("reserve_1h"));
            if p1.is_none() {
                continue;
            }
            if let (Some(a), Some(b)) = (r0, r1)
                && a > 0.0
                && b < a * 0.2
            {
                rep.changes.push(-1.0);
                rep.pulled += 1;
            } else if let (Some(a), Some(b)) = (p0, p1)
                && a > 0.0
                && b > 0.0
            {
                rep.changes.push(b / a - 1.0);
            }
        }
        Ok(rep)
    }

    pub async fn pnl(&self, chat_id: i64, since: i64, paper: bool) -> Result<Pnl> {
        let rows = sqlx::query("SELECT * FROM positions WHERE chat_id = ? AND paper = ? AND opened_at >= ? AND status IN ('open', 'closed')")
            .bind(chat_id)
            .bind(paper as i64)
            .bind(since)
            .fetch_all(&self.store.pool)
            .await?;
        let mut pnl = Pnl::default();
        let (mut moved, mut weight) = (0.0, 0.0);
        for p in rows.iter().map(position_from_row) {
            if p.status == "closed" {
                pnl.closed += 1;
                pnl.wins += (p.sol_out_lamports > p.sol_in_lamports) as usize;
                pnl.sol_in += p.sol_in_lamports;
                pnl.sol_out += p.sol_out_lamports;
                let rule = p.exit_reason.as_deref().unwrap_or("?").split(':').next().unwrap_or("?").trim().to_string();
                *pnl.exits.entry(rule).or_default() += 1;
            } else {
                pnl.open += 1;
                pnl.open_sol_in += p.sol_in_lamports;
                pnl.open_taken += p.sol_out_lamports;
                if let (Some(e), Some(l)) = (p.entry_price_usd, p.last_price_usd)
                    && e > 0.0
                {
                    moved += (l / e - 1.0) * p.sol_in_lamports as f64;
                    weight += p.sol_in_lamports as f64;
                }
            }
        }
        if weight > 0.0 {
            pnl.open_change = Some(moved / weight);
        }
        Ok(pnl)
    }

    /* ---------------- withdraw ---------------- */

    /// Sends SOL from the agent wallet to `to`. `amount` None = everything (the account closes).
    pub async fn withdraw(&self, chat_id: i64, to: &str, amount: Option<u64>) -> Result<(String, u64)> {
        let _g = self.lock.lock().await;
        let w = self.wallet(chat_id).await?.context("no agent wallet")?;
        let dest = Pubkey::from_str(to).map_err(|_| anyhow!("not a Solana address"))?;
        if dest.to_string() == w.pubkey {
            bail!("that's the agent wallet itself");
        }
        let balance = self.balance(&w.pubkey).await?;
        let fee = 5_000;
        let lamports = match amount {
            None => balance.saturating_sub(fee),
            Some(a) => a,
        };
        if lamports == 0 || lamports + fee > balance {
            bail!("wallet holds {} SOL", sol(balance));
        }
        let left = balance - lamports - fee;
        if left > 0 && left < RENT_EXEMPT_MIN {
            bail!("that would leave {} SOL, below Solana's minimum of 0.00089 SOL: withdraw all or leave more", sol(left));
        }
        let kp = self.keypair_for(&w).await?;
        let mut data = 2u32.to_le_bytes().to_vec(); // SystemInstruction::Transfer
        data.extend_from_slice(&lamports.to_le_bytes());
        let ix = Instruction::new_with_bytes(
            Pubkey::from_str(SYSTEM_PROGRAM)?,
            &data,
            vec![AccountMeta::new(kp.pubkey(), true), AccountMeta::new(dest, false)],
        );
        let (bh, last_valid) = latest_blockhash(&self.rpc).await?;
        let tx = Transaction::new_signed_with_payer(&[ix], Some(&kp.pubkey()), &[&kp], bh);
        let sig = send_and_confirm(&self.rpc, &bincode::serialize(&tx)?, last_valid).await?;
        tracing::info!(chat = chat_id, to, lamports, %sig, "autopilot withdraw");
        Ok((sig, lamports))
    }

    /// Deletes the wallet row, positions and blocked buys (for /forget). Refuses while it holds
    /// funds or live positions.
    pub async fn forget(&self, chat_id: i64) -> Result<()> {
        if let Some(w) = self.wallet(chat_id).await? {
            let bal = self.balance(&w.pubkey).await?;
            let live_open: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM positions WHERE chat_id = ? AND paper = 0 AND status IN ('opening', 'open')")
                    .bind(chat_id)
                    .fetch_one(&self.store.pool)
                    .await?;
            if bal > 0 || live_open > 0 {
                bail!("your agent wallet still holds {} SOL or open positions: /sell and /withdraw first", sol(bal));
            }
        }
        sqlx::query("DELETE FROM position_sells WHERE position_id IN (SELECT id FROM positions WHERE chat_id = ?)")
            .bind(chat_id)
            .execute(&self.store.pool)
            .await?;
        sqlx::query("DELETE FROM positions WHERE chat_id = ?").bind(chat_id).execute(&self.store.pool).await?;
        sqlx::query("DELETE FROM blocked_buys WHERE chat_id = ?").bind(chat_id).execute(&self.store.pool).await?;
        sqlx::query("DELETE FROM agent_wallets WHERE chat_id = ?").bind(chat_id).execute(&self.store.pool).await?;
        Ok(())
    }

    /// Builds the buy transaction for `payer` without signing, and simulates it (signature
    /// checks off). For testing the route and transaction without spending.
    pub async fn simulate_buy(&self, mint: &str, payer: &str, lamports: u64, decimals: u8) -> Result<(GuardResult, serde_json::Value)> {
        let (quote, guard, _) = guarded_quote(&self.jup, &self.cg, mint, None, lamports, decimals, &GuardLimits::default()).await?;
        let swap = self.jup.swap_transaction(&quote, payer).await?;
        let sim: serde_json::Value = self
            .rpc
            .call(
                "simulateTransaction",
                json!([swap.swap_transaction, { "encoding": "base64", "sigVerify": false, "replaceRecentBlockhash": true, "commitment": "confirmed" }]),
                no_cache(),
            )
            .await?;
        Ok((guard, sim["value"].clone()))
    }

    /// Signs a real buy transaction with a fresh, empty keypair and simulates it with signature
    /// checks on: proves the signing path, and fails only on funds.
    pub async fn simulate_signed(&self, mint: &str, lamports: u64) -> Result<serde_json::Value> {
        let kp = Keypair::new();
        let quote = self.jup.quote(SOL_MINT, mint, lamports, GuardLimits::default().slippage_bps).await?;
        let swap = self.jup.swap_transaction(&quote, &kp.pubkey().to_string()).await?;
        let wire = base64::engine::general_purpose::STANDARD.encode(sign_swap(&swap.swap_transaction, &kp)?);
        let sim: serde_json::Value = self
            .rpc
            .call("simulateTransaction", json!([wire, { "encoding": "base64", "sigVerify": true, "commitment": "confirmed" }]), no_cache())
            .await?;
        Ok(sim["value"].clone())
    }
}

/// Signs Jupiter's unsigned versioned transaction with the agent key; returns wire bytes.
pub fn sign_swap(swap_b64: &str, kp: &Keypair) -> Result<Vec<u8>> {
    Ok(sign_swap_with_sig(swap_b64, kp)?.0)
}

/// Signs and also returns the signature, which is the transaction's id before it is even sent.
pub fn sign_swap_with_sig(swap_b64: &str, kp: &Keypair) -> Result<(Vec<u8>, String)> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(swap_b64)?;
    let unsigned: VersionedTransaction = bincode::deserialize(&bytes).context("decoding Jupiter transaction")?;
    let signed = VersionedTransaction::try_new(unsigned.message, &[kp]).map_err(|e| anyhow!("signing: {e}"))?;
    let sig = signed.signatures.first().map(|s| s.to_string()).ok_or_else(|| anyhow!("no signature"))?;
    Ok((bincode::serialize(&signed)?, sig))
}

/// The pool's latest real trade price for `mint` and its age in seconds: seconds-fresh, where
/// CoinGecko's simple price can lag a fast candle by a minute.
async fn latest_trade_price(cg: &CoinGecko, pool: &str, mint: &str) -> Option<(f64, i64)> {
    let r = cg.pool_trades("solana", pool, Some(REFERENCE_MIN_TRADE_USD)).await.ok()?;
    let newest = r
        .body
        .data
        .iter()
        .map(|t| &t.attributes)
        .filter(|t| !t.is_anomalous)
        .filter_map(|t| chrono::DateTime::parse_from_rfc3339(&t.block_timestamp).ok().map(|ts| (ts.timestamp(), t)))
        .max_by_key(|(ts, _)| *ts)?;
    let (ts, t) = newest;
    let price = if t.from_token_address == mint { num(t.price_from_in_usd.as_ref()) } else { num(t.price_to_in_usd.as_ref()) }?;
    (price > 0.0).then_some((price, now() - ts))
}

/// Jupiter quote for `lamports` of SOL → `mint`, checked by the price guard. The reference price
/// is the pool's latest trade when it's under 2 minutes old, otherwise CoinGecko's onchain price.
/// Returns the quote, the guard result and the token's CoinGecko price.
pub async fn guarded_quote(
    jup: &Jupiter,
    cg: &CoinGecko,
    mint: &str,
    pool: Option<&str>,
    lamports: u64,
    decimals: u8,
    limits: &GuardLimits,
) -> Result<(Quote, GuardResult, Option<f64>)> {
    let quote = jup.quote(SOL_MINT, mint, lamports, limits.slippage_bps).await.map_err(|e| anyhow!("no Jupiter route: {e}"))?;
    let r = cg.onchain_token_price("solana", &[SOL_MINT, mint]).await?;
    let tp = &r.body.data.attributes.token_prices;
    let p = |m: &str| tp.get(m).and_then(|v| v.as_deref()).and_then(|s| s.parse::<f64>().ok()).filter(|p| *p > 0.0);
    let sol_usd = p(SOL_MINT).context("no SOL price from CoinGecko")?;
    let token_cg = p(mint);
    let trade = match pool {
        Some(pool) => latest_trade_price(cg, pool, mint).await.filter(|(_, age)| *age <= TRADE_FRESH_SECS),
        None => None,
    };
    let (reference, label) = match trade {
        Some((price, age)) => (Some(price), format!("last trade {age} s ago")),
        None => (token_cg, "CoinGecko price".to_string()),
    };
    let mut guard = check_price_guard(
        &GuardInput {
            in_amount: quote.in_amount_u64(),
            out_amount: quote.out_amount_u64(),
            in_decimals: 9,
            out_decimals: decimals,
            in_price_usd: sol_usd,
            out_price_usd: reference.unwrap_or(0.0),
            price_impact: quote.price_impact(),
        },
        limits,
    );
    guard.reference = label;
    Ok((quote, guard, token_cg))
}

fn position_from_row(r: &sqlx::sqlite::SqliteRow) -> Position {
    let raw = |col: &str| r.get::<Option<String>, _>(col).and_then(|s| s.parse::<u64>().ok());
    let tokens_raw = raw("tokens_raw").unwrap_or(0);
    Position {
        id: r.get("id"),
        chat_id: r.get("chat_id"),
        paper: r.get::<i64, _>("paper") == 1,
        pool_address: r.get("pool_address"),
        entry_reserve_usd: r.get("entry_reserve_usd"),
        last_price_usd: r.get("last_price_usd"),
        peak_price_usd: r.get("peak_price_usd"),
        tokens_raw,
        // Positions from before trims existed have no tokens_left: nothing was sold yet.
        tokens_left: raw("tokens_left").unwrap_or(tokens_raw),
        trims_done: r.get::<i64, _>("trims_done").max(0) as usize,
        exit_attempts: r.get("exit_attempts"),
        next_exit_at: r.get("next_exit_at"),
        mint: r.get("mint"),
        symbol: r.get("symbol"),
        status: r.get("status"),
        opened_at: r.get("opened_at"),
        sol_in_lamports: r.get::<i64, _>("sol_in_lamports") as u64,
        entry_price_usd: r.get("entry_price_usd"),
        buy_sig: r.get("buy_sig"),
        sol_out_lamports: r.get::<Option<i64>, _>("sol_out_lamports").unwrap_or(0).max(0) as u64,
        exit_reason: r.get("exit_reason"),
    }
}

/// Wait before retry number `attempts + 1` of a failed sale: 20 s doubling, capped at 10 min.
pub fn exit_backoff_secs(attempts: i64) -> i64 {
    (20i64 << attempts.clamp(0, 10)).min(600)
}

/// The guard limits a chat's buys use.
pub fn limits_for(preset: Preset) -> GuardLimits {
    GuardLimits::for_preset(preset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_backoff_doubles_to_ten_minutes() {
        assert_eq!(exit_backoff_secs(0), 20);
        assert_eq!(exit_backoff_secs(1), 40);
        assert_eq!(exit_backoff_secs(4), 320);
        assert_eq!(exit_backoff_secs(5), 600);
        assert_eq!(exit_backoff_secs(40), 600);
    }

    #[test]
    fn formats_sol() {
        assert_eq!(sol(10_000_000), "0.01");
        assert_eq!(sol(1_500_000_000), "1.5");
        assert_eq!(sol(0), "0");
        assert_eq!(sol(123_456), "0.0001");
    }
}
