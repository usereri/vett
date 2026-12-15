//! The scout: three intake paths feed one queue, a worker vets what's due.
//!
//! - WebSocket `OnchainNewToken`: launchpad graduations and new DEX tokens, the moment
//!   they appear. Each waits in the queue until it's `min_age_minutes` old, so there's
//!   real trading to judge.
//! - Megafilter poll (every 60 s): pools that already meet the user's rules server-side.
//! - Worker (every 5 s): vets due tokens (stage-1 screen first, so drops are cheap),
//!   stores the verdict, prints an alert line.
//!
//! `launchpad_new` (every bonding-curve launch, tens of thousands a day) is off by default:
//! screening them all would burn the API budget on tokens that mostly never trade.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Result;
use futures_util::StreamExt;
use tokio::sync::mpsc;
use vett_core::engine::{Action, Engine, Rules, Stage, VetOpts, Vetting, judge};
use vett_core::coingecko::types::num;
use vett_core::facts::links;

use crate::bot::Notifier;
use crate::registry::Registry;
use crate::store::{SeenToken, Store, now};
use crate::ws::{NewTokenEvent, run_new_tokens};

/// Tokens a chat was alerted about (BUY or WATCH) are looked at again this often...
const FOLLOWUP_SECS: i64 = 30 * 60;
/// ...this many times (BUY alerts: at +30 and +60 min).
const MAX_FOLLOWUPS: i64 = 2;
/// Report card horizons after each BUY alert.
const HORIZONS: [(&str, i64); 3] = [("1h", 3600), ("6h", 6 * 3600), ("24h", 24 * 3600)];

pub const NETWORK: &str = "solana";

pub struct ScoutConfig {
    pub rules: Rules,
    pub include_launchpad_new: bool,
    pub poll_every: Duration,
    pub concurrency: usize,
    /// Stop after this long (None = run until Ctrl-C).
    pub run_for: Option<Duration>,
}

pub struct Scout {
    pub engine: Engine,
    pub store: Store,
    pub cfg: ScoutConfig,
    /// Commits verdict batches to vett_registry every `commit_every` when set.
    pub registry: Option<Registry>,
    pub commit_every: Duration,
    /// Pushes alerts to Telegram chats when set.
    pub notifier: Option<Notifier>,
}

impl Scout {
    pub async fn run(self) -> Result<()> {
        let me = Arc::new(self);
        let (tx, mut rx) = mpsc::channel::<NewTokenEvent>(1024);

        if let Some(key) = std::env::var("COINGECKO_API_KEY").ok().filter(|k| !k.trim().is_empty() && me.engine.cg.has_analyst()) {
            let mut types = vec!["launchpad_graduated".to_string(), "dex_new".to_string()];
            if me.cfg.include_launchpad_new {
                types.push("launchpad_new".into());
            }
            tokio::spawn(run_new_tokens(key.trim().to_string(), NETWORK.into(), types, tx));
        } else {
            tracing::warn!("no Analyst key: new-token WebSocket disabled, megafilter only");
            drop(tx);
        }

        let mut poll = tokio::time::interval(me.cfg.poll_every);
        let mut work = tokio::time::interval(Duration::from_secs(5));
        let mut report = tokio::time::interval(Duration::from_secs(600));
        let mut outcomes = tokio::time::interval(Duration::from_secs(300));
        let mut snapshot = tokio::time::interval(Duration::from_secs(600));
        report.tick().await;
        let mut commit = tokio::time::interval(me.commit_every);
        commit.tick().await;
        let started = now();
        let deadline = me.cfg.run_for.map(|d| tokio::time::Instant::now() + d);

        println!(
            "Vett scout running (Ctrl-C to stop). Data: CoinGecko / GeckoTerminal.\n  Baseline: {:?} preset, first look at {} min. Used for the lines below and the onchain record.",
            me.cfg.rules.preset, me.cfg.rules.min_age_minutes
        );
        if me.notifier.is_some() {
            let chats = me.store.active_chats().await.unwrap_or_default();
            let mut counts = std::collections::BTreeMap::new();
            for c in &chats {
                *counts.entry(format!("{:?}{}", c.preset, if c.block_pumpfun { " (no pump.fun)" } else { "" })).or_insert(0) += 1;
            }
            let list = counts.iter().map(|(p, n)| format!("{n} × {p}")).collect::<Vec<_>>().join(", ");
            println!(
                "  Telegram: {} subscribed chat(s){}. Each chat's alerts use its own preset.",
                chats.len(),
                if list.is_empty() { String::new() } else { format!(": {list}") }
            );
        }
        loop {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => break,
                _ = async { match deadline { Some(d) => tokio::time::sleep_until(d).await, None => std::future::pending().await } } => break,
                Some(ev) = rx.recv() => me.on_new_token(ev).await,
                _ = poll.tick() => {
                    if let Err(e) = me.poll_megafilter().await { tracing::warn!(error = %e, "megafilter poll failed"); }
                }
                _ = work.tick() => me.work().await,
                _ = report.tick() => me.print_report(started).await,
                _ = outcomes.tick() => {
                    if me.notifier.is_some() { me.measure_outcomes().await }
                    if let Some(book) = &me.engine.wallet_book {
                        match me.store.rug_wallets().await {
                            Ok(m) => { book.replace(m); tracing::debug!(wallets = book.len(), "rug wallet memory"); }
                            Err(e) => tracing::warn!(error = %e, "rug wallet memory"),
                        }
                    }
                    match crate::outcomes::measure_verdicts(&me.store, &me.engine.cg).await {
                        Ok(0) => {}
                        Ok(n) => tracing::info!(n, "verdict outcomes measured"),
                        Err(e) => tracing::warn!(error = %e, "verdict outcomes"),
                    }
                }
                _ = snapshot.tick() => {
                    if let Err(e) = crate::outcomes::refresh_now(&me.store, &me.engine.cg).await {
                        tracing::warn!(error = %e, "pool snapshot");
                    }
                }
                _ = commit.tick() => me.commit().await,
            }
        }
        me.commit().await;
        me.print_report(started).await;
        Ok(())
    }

    /// Report card: price and liquidity at +1h / +6h / +24h after each BUY alert, one batched
    /// pools call per 50 pools.
    async fn measure_outcomes(&self) {
        let mut due = Vec::new();
        for (h, secs) in HORIZONS {
            match self.store.outcomes_due(h, secs).await {
                Ok(rows) => due.extend(rows.into_iter().map(|(chat, mint, pool)| (h, chat, mint, pool))),
                Err(e) => return tracing::warn!(error = %e, "outcomes due"),
            }
        }
        if due.is_empty() {
            return;
        }
        let mut pools: Vec<String> = due.iter().map(|d| d.3.clone()).collect();
        pools.sort();
        pools.dedup();
        let mut now_by_pool = std::collections::HashMap::new();
        for chunk in pools.chunks(50) {
            match self.engine.cg.pools_multi(NETWORK, chunk).await {
                Ok(r) => {
                    for p in &r.body.data {
                        let a = &p.attributes;
                        now_by_pool.insert(a.address.clone(), (num(a.base_token_price_usd.as_ref()), num(a.reserve_in_usd.as_ref())));
                    }
                }
                Err(e) => return tracing::warn!(error = %e, "outcome prices"),
            }
        }
        for (h, chat, mint, pool) in due {
            // A pool GeckoTerminal no longer returns is recorded as empty: liquidity gone.
            let (price, reserve) = now_by_pool.get(&pool).copied().unwrap_or((None, Some(0.0)));
            if let Err(e) = self.store.insert_outcome(chat, &mint, h, price, reserve).await {
                tracing::warn!(error = %e, "insert outcome");
            }
        }
        tracing::info!(pools = pools.len(), "alert outcomes measured");
    }

    async fn on_new_token(&self, ev: NewTokenEvent) {
        if ev.network != NETWORK {
            return;
        }
        let source = match ev.event_type.as_str() {
            "launchpad_graduated" => "ws_graduated",
            "dex_new" => "ws_dex_new",
            _ => "ws_launchpad_new",
        };
        let t = SeenToken {
            mint: ev.token.clone(),
            symbol: ev.symbol.clone(),
            name: ev.name.clone(),
            source,
            pool_address: ev.pool.clone(),
            pool_created: Some(ev.timestamp),
            due_at: ev.timestamp + self.first_look_age().await as i64 * 60,
        };
        match self.store.upsert_token(&t).await {
            Ok(true) => tracing::info!(mint = %ev.token, symbol = ?ev.symbol, %source, "queued"),
            Ok(false) => {}
            Err(e) => tracing::warn!(error = %e, "store"),
        }
    }

    /// Baseline megafilter poll, plus one poll per subscriber rule set that waits longer than the
    /// baseline (e.g. Strict's 1 h). Those polls ask only for pools already old enough, using the
    /// subscriber's own thresholds, so a restart gives them candidates right away instead of after
    /// the stream's tokens age.
    async fn poll_megafilter(&self) -> Result<()> {
        self.poll_one(&self.cfg.rules, "megafilter").await?;
        if self.notifier.is_some() {
            let mut seen = std::collections::HashSet::new();
            for chat in self.store.active_chats().await? {
                let rules = chat.rules();
                if rules.min_age_minutes > self.cfg.rules.min_age_minutes && seen.insert((rules.preset, rules.block_pumpfun)) {
                    self.poll_one(&rules, "megafilter_aged").await?;
                }
            }
        }
        Ok(())
    }

    async fn poll_one(&self, rules: &Rules, source: &'static str) -> Result<()> {
        let mut params = rules.to_megafilter(NETWORK);
        if source == "megafilter_aged" {
            // Only pools that already meet this rule set's minimum age.
            params.pool_created_hour_min = Some(rules.min_age_minutes as f64 / 60.0);
        }
        let r = self.engine.cg.pools_megafilter(&params).await?;
        let min_age = self.first_look_age().await as i64 * 60;
        let mut queued = 0;
        for p in &r.body.data {
            let Some(mint) = p.rel_address("base_token") else { continue };
            let created =
                p.attributes.pool_created_at.as_deref().and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()).map(|t| t.timestamp());
            let t = SeenToken {
                mint: mint.to_string(),
                symbol: p.attributes.name.split(" / ").next().map(str::to_string),
                name: None,
                source,
                pool_address: Some(p.attributes.address.clone()),
                pool_created: created,
                due_at: created.map(|c| (c + min_age).max(now())).unwrap_or_else(now),
            };
            if self.store.upsert_token(&t).await? {
                queued += 1;
            }
        }
        tracing::info!(preset = ?rules.preset, %source, returned = r.body.data.len(), queued, "megafilter poll");
        Ok(())
    }

    /// The youngest age (minutes) anyone wants a token vetted at: the scout's own preset, or
    /// a subscriber's faster rules.
    async fn first_look_age(&self) -> u32 {
        match &self.notifier {
            Some(n) => n.look_ages(self.cfg.rules.min_age_minutes).await.first().copied().unwrap_or(self.cfg.rules.min_age_minutes),
            None => self.cfg.rules.min_age_minutes,
        }
    }

    async fn work(&self) {
        let due = match self.store.due_tokens(self.cfg.concurrency as i64 * 2).await {
            Ok(d) => d,
            Err(e) => return tracing::warn!(error = %e, "due tokens"),
        };
        futures_util::stream::iter(due)
            .for_each_concurrent(self.cfg.concurrency, |t| async move {
                // Screen with the loosest preset when chats may use any preset, so each chat's
                // verdict can be judged from the same evidence without extra API calls.
                let screen = match &self.notifier {
                    Some(n) => n.screen_rules().await,
                    None => self.cfg.rules.clone(),
                };
                let res = self.engine.gather(&t.mint, t.pool_address.as_deref(), &screen, VetOpts { early_exit: true }).await;
                match res {
                    Ok((ev, stage)) => {
                        let v = judge(&ev, stage, &self.cfg.rules);
                        // The track record holds the scout's own call, made once the token is as old
                        // as its preset asks. Earlier looks only serve faster subscribers.
                        let age = v.facts.value::<i64>("pool.age_minutes");
                        let base_age = self.cfg.rules.min_age_minutes as i64;
                        if age.is_none_or(|a| a >= base_age) {
                            if let Err(e) = self.store.insert_verdict(&v).await {
                                tracing::warn!(error = %e, "insert verdict");
                            }
                            print_alert(&v, &t.source);
                        }
                        let _ = self.store.mark_vetted(&t.mint).await;
                        if let Some(n) = &self.notifier {
                            let open = n.notify(&ev, stage).await;
                            // The next age someone wants a look at, unless the token already failed
                            // the loosest screen outright.
                            let created = self.store.pool_created(&t.mint).await.ok().flatten();
                            let next = match (age, created) {
                                (Some(a), Some(c)) if stage == Stage::Full => n
                                    .look_ages(self.cfg.rules.min_age_minutes)
                                    .await
                                    .into_iter()
                                    .find(|&x| x as i64 > a)
                                    .map(|x| c + x as i64 * 60),
                                _ => None,
                            };
                            if let Some(due) = next
                                && let Ok(true) = self.store.requeue_at(&t.mint, due).await
                            {
                                tracing::info!(mint = %t.mint, in_min = (due - now()) / 60, "next look queued");
                            } else if open
                                && let Ok(true) = self.store.requeue_followup(&t.mint, now() + FOLLOWUP_SECS, MAX_FOLLOWUPS).await
                            {
                                tracing::info!(mint = %t.mint, "alert follow-up queued");
                            }
                        }
                    }
                    Err(e) => {
                        // Usually CoinGecko hasn't indexed the token yet: retry in 5 minutes, 3 times.
                        tracing::debug!(mint = %t.mint, symbol = ?t.symbol, attempt = t.attempts + 1, error = %e, "vet failed");
                        let _ = self.store.mark_error(&t.mint, &e.to_string(), 300, 3).await;
                    }
                }
            })
            .await;
    }

    async fn commit(&self) {
        let Some(reg) = &self.registry else { return };
        match reg.commit_pending(&self.store).await {
            Ok(Some(c)) => println!(
                "-- committed {} verdicts to vett_registry batch #{} (root {}…) {}",
                c.count,
                c.batch_index,
                &c.root_hex[..12],
                reg.explorer_tx(&c.signature)
            ),
            Ok(None) => {}
            Err(e) => tracing::warn!(error = %e, "registry commit failed"),
        }
    }

    async fn print_report(&self, since: i64) {
        let cg = &self.engine.cg.stats;
        if let Ok(c) = self.store.counts_since(since).await {
            println!(
                "-- since start: {} seen, {} pending | buy {} · watch {} · skip {} | CoinGecko calls {} (cache hits {}, errors {})",
                c.seen,
                c.pending,
                c.buy,
                c.watch,
                c.skip,
                cg.calls.load(Ordering::Relaxed),
                cg.cache_hits.load(Ordering::Relaxed),
                cg.errors.load(Ordering::Relaxed)
            );
        }
    }
}

fn print_alert(v: &Vetting, source: &str) {
    let tag = match v.decision.action {
        Action::Buy => "CLEARED ",
        Action::Watch => "MONITOR ",
        Action::Skip => "rejected",
    };
    let liq = v.facts.value::<Option<f64>>("pool.reserve_usd").flatten().map(|r| format!("${:.0}k", r / 1000.0)).unwrap_or("?".into());
    let top10 = v.facts.value::<f64>("holders.top10_pct").map(|p| format!("{p:.0}%")).unwrap_or("?".into());
    let reason = v.decision.reasons.first().cloned().unwrap_or_default();
    let link = v.pool_address.as_deref().map(|p| links::gt_pool(NETWORK, p)).unwrap_or_else(|| links::gt_token(NETWORK, &v.mint));
    println!(
        "[{tag}] {:<12} score {:>3}  liq {:<7} top10 {:<4} {:<11} | {}  {link}",
        v.symbol.as_deref().unwrap_or("?").chars().take(12).collect::<String>(),
        v.score,
        liq,
        top10,
        source,
        reason.chars().take(90).collect::<String>()
    );
}
