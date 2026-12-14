//! Autopilot: per-chat agent wallets that buy BUY-ELIGIBLE alerts on mainnet with small amounts.
//!
//! - The user deposits SOL into their agent wallet; the balance is the hard cap. Per-trade size,
//!   a rolling 24 h spend cap and a max number of open positions are enforced here.
//! - Every buy goes Jupiter quote → price guard (quote vs CoinGecko onchain price, price impact)
//!   → swap signed by the agent wallet. Sells (manual, the exit engine, or a failed follow-up)
//!   are never blocked by the guard: getting out matters more than the price.
//! - The exit engine ([`Autopilot::check_exits`]) checks every open position's pool and sells
//!   on liquidity pulled, stop-loss, take-profit or max hold (the wallet's exit profile).
//! - Keys are sealed at rest (see [`keys`]); one lock serializes all wallet transactions.

pub mod keys;

use std::str::FromStr;
use std::sync::Arc;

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
use vett_core::autopilot::{GuardInput, GuardLimits, GuardResult, Snapshot, check_price_guard, exit_trigger};
use vett_core::coingecko::types::num;
use vett_core::coingecko::CoinGecko;
use vett_core::engine::Vetting;
use vett_core::jupiter::{Jupiter, Quote, SOL_MINT};
use vett_core::solana::SolanaRpc;

use crate::store::{Store, now};
use crate::txsend::{is_expired, latest_blockhash, no_cache, send_and_confirm};
use keys::MasterKey;

pub const LAMPORTS_PER_SOL: u64 = 1_000_000_000;
/// Kept in the wallet for network fees and the token account's rent on each buy.
pub const FEE_RESERVE: u64 = 5_000_000;
/// Smallest balance a system account may keep (rent exemption for 0 data bytes).
const RENT_EXEMPT_MIN: u64 = 890_880;
const BUY_SLIPPAGE_BPS: u32 = 500;
/// Exits accept more slippage: a sell that fails to land is worse than a worse price.
const SELL_SLIPPAGE_BPS: u32 = 1_500;
const SYSTEM_PROGRAM: &str = "11111111111111111111111111111111";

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
}

#[derive(Debug, Clone)]
pub struct Position {
    pub id: i64,
    pub chat_id: i64,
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
    pub exit_attempts: i64,
    pub buy_sig: Option<String>,
    pub sol_out_lamports: Option<u64>,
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
    /// Size-weighted price move of open positions vs entry (from the exit engine's last check).
    pub open_change: Option<f64>,
}

#[derive(Debug)]
pub enum BuyOutcome {
    Bought { position: Box<Position>, guard: GuardResult },
    /// Not attempted: off, cap reached, guard blocked, ... (the reason is user-facing).
    Skipped(String),
}

#[derive(Debug)]
pub struct SellOutcome {
    pub sig: String,
    pub sol_out: u64,
}

pub struct Autopilot {
    pub rpc: Arc<SolanaRpc>,
    pub cg: Arc<CoinGecko>,
    pub jup: Jupiter,
    pub store: Store,
    master: MasterKey,
    guard: GuardLimits,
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
        Self { rpc, cg, jup: Jupiter::from_env(), store, master, guard: GuardLimits::default(), lock: Mutex::new(()) }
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

    pub fn guard_limits(&self) -> GuardLimits {
        self.guard
    }

    /* ---------------- wallets ---------------- */

    pub async fn wallet(&self, chat_id: i64) -> Result<Option<AgentWallet>> {
        let r = sqlx::query(
            "SELECT chat_id, pubkey, enabled, trade_lamports, daily_cap_lamports, max_positions, exit_profile FROM agent_wallets WHERE chat_id = ?",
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
        }))
    }

    /// The chat's wallet, created (off) on first use.
    pub async fn wallet_or_create(&self, chat_id: i64) -> Result<AgentWallet> {
        if let Some(w) = self.wallet(chat_id).await? {
            return Ok(w);
        }
        let kp = Keypair::new();
        let sealed = self.master.seal(chat_id, &kp)?;
        sqlx::query("INSERT OR IGNORE INTO agent_wallets (chat_id, pubkey, secret_enc, created_at) VALUES (?, ?, ?, ?)")
            .bind(chat_id)
            .bind(kp.pubkey().to_string())
            .bind(sealed)
            .bind(now())
            .execute(&self.store.pool)
            .await?;
        tracing::info!(chat = chat_id, pubkey = %kp.pubkey(), "agent wallet created");
        self.wallet(chat_id).await?.context("wallet just created")
    }

    /// `field` is one of the fixed column names below, never user input.
    pub async fn set(&self, chat_id: i64, field: &str, value: i64) -> Result<()> {
        let q = match field {
            "enabled" => "UPDATE agent_wallets SET enabled = ? WHERE chat_id = ?",
            "trade" => "UPDATE agent_wallets SET trade_lamports = ? WHERE chat_id = ?",
            "cap" => "UPDATE agent_wallets SET daily_cap_lamports = ? WHERE chat_id = ?",
            "maxpos" => "UPDATE agent_wallets SET max_positions = ? WHERE chat_id = ?",
            _ => bail!("unknown setting"),
        };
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

    /// SOL committed in the last 24 h (open, closed and in-flight buys).
    pub async fn spent_24h(&self, chat_id: i64) -> Result<u64> {
        let n: Option<i64> = sqlx::query_scalar(
            "SELECT SUM(sol_in_lamports) FROM positions WHERE chat_id = ? AND opened_at > ? AND status IN ('opening', 'open', 'closed')",
        )
        .bind(chat_id)
        .bind(now() - 86_400)
        .fetch_one(&self.store.pool)
        .await?;
        Ok(n.unwrap_or(0) as u64)
    }

    /* ---------------- buy ---------------- */

    /// Buys `v`'s token for the chat if Autopilot is on and every limit and the price guard allow it.
    pub async fn buy(&self, chat_id: i64, v: &Vetting) -> Result<BuyOutcome> {
        let _g = self.lock.lock().await;
        let Some(w) = self.wallet(chat_id).await? else { return Ok(BuyOutcome::Skipped("no agent wallet".into())) };
        if !w.enabled {
            return Ok(BuyOutcome::Skipped("Autopilot is off".into()));
        }
        let held: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM positions WHERE chat_id = ? AND mint = ? AND status IN ('opening', 'open')")
            .bind(chat_id)
            .bind(&v.mint)
            .fetch_one(&self.store.pool)
            .await?;
        if held > 0 {
            return Ok(BuyOutcome::Skipped("already holding this token".into()));
        }
        let open = self.positions(chat_id, &["opening", "open"]).await?.len() as i64;
        if open >= w.max_positions {
            return Ok(BuyOutcome::Skipped(format!("{open} open positions, your limit is {}", w.max_positions)));
        }
        let amount = w.trade_lamports;
        let spent = self.spent_24h(chat_id).await?;
        if spent + amount > w.daily_cap_lamports {
            return Ok(BuyOutcome::Skipped(format!(
                "daily cap: {} of {} SOL used in the last 24 h",
                sol(spent),
                sol(w.daily_cap_lamports)
            )));
        }
        let balance = self.balance(&w.pubkey).await?;
        if balance < amount + FEE_RESERVE {
            return Ok(BuyOutcome::Skipped(format!(
                "wallet holds {} SOL; a {} SOL buy needs {} SOL (fees and the token account's rent)",
                sol(balance),
                sol(amount),
                sol(amount + FEE_RESERVE)
            )));
        }
        let Some(decimals) = v.facts.value::<u8>("mint.decimals") else {
            return Ok(BuyOutcome::Skipped("token decimals unknown, so the price guard can't run".into()));
        };

        let (quote, guard, token_usd) = match guarded_quote(&self.jup, &self.cg, &v.mint, amount, decimals, &self.guard).await {
            Ok(q) => q,
            Err(e) => return Ok(BuyOutcome::Skipped(e.to_string())),
        };
        if !guard.ok {
            return Ok(BuyOutcome::Skipped(format!("price guard: {}", guard.reasons.join("; "))));
        }
        let sol_usd = guard.in_price_usd;
        let entry_reserve = v.facts.value::<Option<f64>>("pool.reserve_usd").flatten();

        // Reserve the spend before sending, so the cap holds even if confirmation is slow.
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
        .bind(token_usd)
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
                        let (q, g, _) = guarded_quote(&self.jup, &self.cg, &v.mint, amount, decimals, &self.guard).await?;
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
                let units = tokens as f64 / 10f64.powi(decimals as i32);
                let entry = if units > 0.0 { Some(amount as f64 / LAMPORTS_PER_SOL as f64 * sol_usd / units) } else { token_usd };
                sqlx::query(
                    "UPDATE positions SET status = 'open', buy_sig = ?, tokens_raw = ?, entry_price_usd = ?, entry_reserve_usd = ? WHERE id = ?",
                )
                    .bind(&sig)
                    .bind(tokens.to_string())
                    .bind(entry)
                    .bind(entry_reserve)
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

    async fn sign_and_send(&self, swap_b64: &str, last_valid_block_height: u64, kp: &Keypair) -> Result<String> {
        send_and_confirm(&self.rpc, &sign_swap(swap_b64, kp)?, last_valid_block_height).await
    }

    async fn position(&self, id: i64) -> Result<Position> {
        let r = sqlx::query("SELECT * FROM positions WHERE id = ?").bind(id).fetch_one(&self.store.pool).await?;
        Ok(position_from_row(&r))
    }

    /* ---------------- sell ---------------- */

    /// Sells the whole token balance of an open position back to SOL, then closes the empty token
    /// account to reclaim its rent.
    pub async fn sell(&self, chat_id: i64, position_id: i64, reason: &str) -> Result<SellOutcome> {
        let _g = self.lock.lock().await;
        let w = self.wallet(chat_id).await?.context("no agent wallet")?;
        let p = self.position(position_id).await?;
        if p.status != "open" {
            bail!("position is {}, not open", p.status);
        }
        let (tokens, _) = self.token_balance(&w.pubkey, &p.mint).await?;
        if tokens == 0 {
            self.close_position(p.id, 0, None, &format!("{reason} (no tokens left)")).await?;
            bail!("no {} left in the wallet", p.symbol.as_deref().unwrap_or("tokens"));
        }
        let kp = self.keypair_for(&w).await?;
        // A sell the network drops is retried once with a fresh quote (the exit engine also
        // keeps retrying on its next pass).
        let mut retried = false;
        let (sig, sol_out) = loop {
            let quote =
                self.jup.quote(&p.mint, SOL_MINT, tokens, SELL_SLIPPAGE_BPS).await.map_err(|e| anyhow!("no Jupiter route: {e}"))?;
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
        self.close_position(p.id, sol_out, Some(&sig), reason).await?;
        if let Err(e) = self.close_empty_token_accounts(&w, &kp, &p.mint).await {
            tracing::warn!(error = %e, "closing empty token account");
        }
        tracing::info!(chat = chat_id, mint = %p.mint, %sig, reason, "autopilot sold");
        Ok(SellOutcome { sig, sol_out })
    }

    async fn close_position(&self, id: i64, sol_out: u64, sig: Option<&str>, reason: &str) -> Result<()> {
        sqlx::query("UPDATE positions SET status = 'closed', closed_at = ?, sol_out_lamports = ?, sell_sig = ?, exit_reason = ? WHERE id = ?")
            .bind(now())
            .bind(sol_out as i64)
            .bind(sig)
            .bind(reason)
            .bind(id)
            .execute(&self.store.pool)
            .await?;
        Ok(())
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

    /// Settles buys left at 'opening' by a previous run that stopped mid-buy. Call once at
    /// startup, before any buy runs: every 'opening' row is then an orphan. A buy that landed (its
    /// signature confirmed, or the wallet holds the token) becomes an open position; anything else
    /// is marked failed with nothing spent. Returns (opened, failed) symbols.
    pub async fn reconcile(&self) -> Result<(Vec<String>, Vec<String>)> {
        let _g = self.lock.lock().await;
        let rows = sqlx::query("SELECT * FROM positions WHERE status = 'opening'").fetch_all(&self.store.pool).await?;
        let (mut opened, mut failed) = (Vec::new(), Vec::new());
        for r in &rows {
            let p = position_from_row(r);
            let buy_sig: Option<String> = r.get("buy_sig");
            let sym = p.symbol.clone().unwrap_or_else(|| p.mint.clone());
            let Some(w) = self.wallet(p.chat_id).await? else { continue };
            let landed = match &buy_sig {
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
                sqlx::query("UPDATE positions SET status = 'open', tokens_raw = ?, error = 'recovered at startup' WHERE id = ?")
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

    /// Sells the chat's open position in `mint`, if any (a BUY alert failed its follow-up).
    pub async fn sell_open(&self, chat_id: i64, mint: &str, reason: &str) -> Option<(Position, Result<SellOutcome>)> {
        let open = self.positions(chat_id, &["open"]).await.ok()?;
        let p = open.into_iter().find(|p| p.mint == mint)?;
        let r = self.sell(chat_id, p.id, reason).await;
        Some((p, r))
    }

    /// One pass of the exit engine over every open position: one batched pools call, then each
    /// position's exit profile. Returns the exits attempted (sold, or failed to sell).
    pub async fn check_exits(&self) -> Result<Vec<ExitEvent>> {
        let rows = sqlx::query("SELECT * FROM positions WHERE status = 'open' AND pool_address IS NOT NULL")
            .fetch_all(&self.store.pool)
            .await?;
        let open: Vec<Position> = rows.iter().map(position_from_row).collect();
        if open.is_empty() {
            return Ok(Vec::new());
        }
        let mut pools: Vec<String> = open.iter().filter_map(|p| p.pool_address.clone()).collect();
        pools.sort();
        pools.dedup();
        // pool → (base token mint, base price, quote price, liquidity)
        let mut seen = std::collections::HashMap::new();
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
        let mut events = Vec::new();
        for p in open {
            let Some((base, base_px, quote_px, reserve)) = p.pool_address.as_ref().and_then(|a| seen.get(a)).cloned() else {
                tracing::debug!(mint = %p.mint, "exit check: pool not returned");
                continue;
            };
            let price = if base.as_deref() == Some(p.mint.as_str()) { base_px } else { quote_px };
            sqlx::query("UPDATE positions SET last_price_usd = ?, last_reserve_usd = ?, last_checked = ? WHERE id = ?")
                .bind(price)
                .bind(reserve)
                .bind(now())
                .bind(p.id)
                .execute(&self.store.pool)
                .await?;
            let Some(entry) = p.entry_price_usd else { continue };
            let profile = match self.wallet(p.chat_id).await? {
                Some(w) => exits::profile(&w.exit_profile),
                None => continue,
            };
            let snap = Snapshot { entry_price: entry, entry_reserve: p.entry_reserve_usd, price, reserve, held_secs: now() - p.opened_at };
            let Some(trigger) = exit_trigger(&snap, &profile) else { continue };
            let reason = trigger.to_string();
            tracing::info!(chat = p.chat_id, mint = %p.mint, %reason, "exit triggered");
            let result = self.sell(p.chat_id, p.id, &reason).await;
            if result.is_err() {
                sqlx::query("UPDATE positions SET exit_attempts = exit_attempts + 1 WHERE id = ?").bind(p.id).execute(&self.store.pool).await?;
            }
            events.push(ExitEvent { position: p, trigger: reason, result: result.map_err(|e| e.to_string()) });
        }
        Ok(events)
    }

    pub async fn pnl(&self, chat_id: i64, since: i64) -> Result<Pnl> {
        let rows = sqlx::query("SELECT * FROM positions WHERE chat_id = ? AND opened_at >= ? AND status IN ('open', 'closed')")
            .bind(chat_id)
            .bind(since)
            .fetch_all(&self.store.pool)
            .await?;
        let mut pnl = Pnl::default();
        let (mut moved, mut weight) = (0.0, 0.0);
        for p in rows.iter().map(position_from_row) {
            if p.status == "closed" {
                let out = p.sol_out_lamports.unwrap_or(0);
                pnl.closed += 1;
                pnl.wins += (out > p.sol_in_lamports) as usize;
                pnl.sol_in += p.sol_in_lamports;
                pnl.sol_out += out;
                let rule = p.exit_reason.as_deref().unwrap_or("?").split(':').next().unwrap_or("?").trim().to_string();
                *pnl.exits.entry(rule).or_default() += 1;
            } else {
                pnl.open += 1;
                pnl.open_sol_in += p.sol_in_lamports;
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

    /// Deletes the wallet row and positions (for /forget). Refuses while it holds funds.
    pub async fn forget(&self, chat_id: i64) -> Result<()> {
        if let Some(w) = self.wallet(chat_id).await? {
            let bal = self.balance(&w.pubkey).await?;
            if bal > 0 || !self.positions(chat_id, &["opening", "open"]).await?.is_empty() {
                bail!("your agent wallet still holds {} SOL or open positions: /sell and /withdraw first", sol(bal));
            }
        }
        sqlx::query("DELETE FROM positions WHERE chat_id = ?").bind(chat_id).execute(&self.store.pool).await?;
        sqlx::query("DELETE FROM agent_wallets WHERE chat_id = ?").bind(chat_id).execute(&self.store.pool).await?;
        Ok(())
    }

    /// Builds the buy transaction for `payer` without signing, and simulates it (signature
    /// checks off). For testing the route and transaction without spending.
    pub async fn simulate_buy(&self, mint: &str, payer: &str, lamports: u64, decimals: u8) -> Result<(GuardResult, serde_json::Value)> {
        let (quote, guard, _) = guarded_quote(&self.jup, &self.cg, mint, lamports, decimals, &self.guard).await?;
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
        let quote = self.jup.quote(SOL_MINT, mint, lamports, BUY_SLIPPAGE_BPS).await?;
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

/// Jupiter quote for `lamports` of SOL → `mint`, checked by the price guard against CoinGecko's
/// onchain prices. Returns the quote, the guard result and the token's CoinGecko price.
pub async fn guarded_quote(
    jup: &Jupiter,
    cg: &CoinGecko,
    mint: &str,
    lamports: u64,
    decimals: u8,
    limits: &GuardLimits,
) -> Result<(Quote, GuardResult, Option<f64>)> {
    let quote = jup.quote(SOL_MINT, mint, lamports, BUY_SLIPPAGE_BPS).await.map_err(|e| anyhow!("no Jupiter route: {e}"))?;
    let r = cg.onchain_token_price("solana", &[SOL_MINT, mint]).await?;
    let tp = &r.body.data.attributes.token_prices;
    let p = |m: &str| tp.get(m).and_then(|v| v.as_deref()).and_then(|s| s.parse::<f64>().ok()).filter(|p| *p > 0.0);
    let sol_usd = p(SOL_MINT).context("no SOL price from CoinGecko")?;
    let token_usd = p(mint);
    let guard = check_price_guard(
        &GuardInput {
            in_amount: quote.in_amount_u64(),
            out_amount: quote.out_amount_u64(),
            in_decimals: 9,
            out_decimals: decimals,
            in_price_usd: sol_usd,
            out_price_usd: token_usd.unwrap_or(0.0),
            price_impact: quote.price_impact(),
        },
        limits,
    );
    Ok((quote, guard, token_usd))
}

fn position_from_row(r: &sqlx::sqlite::SqliteRow) -> Position {
    Position {
        id: r.get("id"),
        chat_id: r.get("chat_id"),
        pool_address: r.get("pool_address"),
        entry_reserve_usd: r.get("entry_reserve_usd"),
        last_price_usd: r.get("last_price_usd"),
        exit_attempts: r.get("exit_attempts"),
        mint: r.get("mint"),
        symbol: r.get("symbol"),
        status: r.get("status"),
        opened_at: r.get("opened_at"),
        sol_in_lamports: r.get::<i64, _>("sol_in_lamports") as u64,
        entry_price_usd: r.get("entry_price_usd"),
        buy_sig: r.get("buy_sig"),
        sol_out_lamports: r.get::<Option<i64>, _>("sol_out_lamports").map(|v| v as u64),
        exit_reason: r.get("exit_reason"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_sol() {
        assert_eq!(sol(10_000_000), "0.01");
        assert_eq!(sol(1_500_000_000), "1.5");
        assert_eq!(sol(0), "0");
        assert_eq!(sol(123_456), "0.0001");
    }
}
