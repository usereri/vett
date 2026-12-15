//! SQLite store (sqlx). Schema lives in `migrations/` and is applied on open.

use anyhow::{Context, Result};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{Row, SqlitePool};
use vett_core::engine::{Action, Preset, Rules, Status, Vetting};

/// Minimum realized profit on a token for a top trader to count as having profited on it.
pub const RUG_WALLET_MIN_PNL: f64 = 100.0;

#[derive(Clone)]
pub struct Store {
    pub pool: SqlitePool,
}

#[derive(Debug, Clone)]
pub struct SeenToken {
    pub mint: String,
    pub symbol: Option<String>,
    pub name: Option<String>,
    pub source: &'static str,
    pub pool_address: Option<String>,
    pub pool_created: Option<i64>,
    pub due_at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AlertRow {
    /// buy | watch | skip (a closed watch) | dropped (a buy that failed a follow-up)
    pub action: String,
    pub message_id: Option<i32>,
    pub sent_at: i64,
    pub price_usd: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct AlertReport {
    pub mint: String,
    pub symbol: Option<String>,
    pub price_usd: Option<f64>,
    pub reserve_usd: Option<f64>,
    pub dropped: bool,
    /// The alert carried the "early holders cashed out" warning (None: no data).
    pub early_flag: Option<bool>,
    /// (horizon, price, liquidity)
    pub outcomes: Vec<(String, Option<f64>, Option<f64>)>,
}

fn price(v: &Vetting) -> Option<f64> {
    v.facts.value::<Option<f64>>("pool.price_usd").flatten()
}

/// Some(true) when the alert carried the "early holders cashed out" warning; None without data.
fn early_flag(v: &Vetting) -> Option<bool> {
    v.checks.iter().find(|c| c.id == "early_cashout" && c.status != Status::Unknown).map(|c| c.status == Status::Warn)
}

fn reserve(v: &Vetting) -> Option<f64> {
    v.facts.value::<Option<f64>>("pool.reserve_usd").flatten()
}

#[derive(Debug, Clone)]
pub struct DueToken {
    pub mint: String,
    pub symbol: Option<String>,
    pub source: String,
    pub pool_address: Option<String>,
    pub attempts: i64,
}

#[derive(Debug, Default, Clone)]
pub struct Counts {
    pub seen: i64,
    pub pending: i64,
    pub buy: i64,
    pub watch: i64,
    pub skip: i64,
}

#[derive(Debug, Clone)]
pub struct ChatPrefs {
    pub chat_id: i64,
    pub preset: Preset,
    /// "buy" (buy alerts only) or "watch" (buy + watch).
    pub min_action: String,
    pub active: bool,
    pub block_pumpfun: bool,
    /// Overrides of the preset's values; `None` keeps the preset's.
    pub age_min: Option<u32>,
    pub liq_min: Option<f64>,
    pub buy_score: Option<i32>,
}

impl ChatPrefs {
    /// The chat's preset plus its own toggles and overrides.
    pub fn rules(&self) -> Rules {
        let mut r = Rules::preset(self.preset);
        r.block_pumpfun = self.block_pumpfun;
        if let Some(a) = self.age_min {
            r.min_age_minutes = a;
            // A minimum age past the preset's pool-age window would find nothing.
            r.max_pool_age_hours = r.max_pool_age_hours.max(a as f64 / 60.0 * 4.0);
        }
        if let Some(l) = self.liq_min {
            r.min_liquidity_usd = l;
        }
        if let Some(s) = self.buy_score {
            r.min_buy_score = s;
        }
        r
    }

    /// Whether any preset value is overridden.
    pub fn customized(&self) -> bool {
        self.age_min.is_some() || self.liq_min.is_some() || self.buy_score.is_some()
    }

    pub fn wants(&self, action: Action) -> bool {
        match action {
            Action::Buy => true,
            Action::Watch => self.min_action == "watch",
            Action::Skip => false,
        }
    }
}

pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

impl Store {
    pub async fn open(path: &str) -> Result<Self> {
        if let Some(dir) = std::path::Path::new(path).parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let opts = SqliteConnectOptions::new().filename(path).create_if_missing(true).journal_mode(SqliteJournalMode::Wal);
        let pool = SqlitePoolOptions::new().max_connections(4).connect_with(opts).await.with_context(|| format!("opening {path}"))?;
        sqlx::migrate!("./migrations").run(&pool).await.context("running migrations")?;
        Ok(Self { pool })
    }

    /// Records a token. Returns true only for a new token; a repeat sighting just fills a missing pool.
    pub async fn upsert_token(&self, t: &SeenToken) -> Result<bool> {
        let r = sqlx::query(
            "INSERT OR IGNORE INTO tokens (mint, symbol, name, source, pool_address, pool_created, first_seen, due_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&t.mint)
        .bind(&t.symbol)
        .bind(&t.name)
        .bind(t.source)
        .bind(&t.pool_address)
        .bind(t.pool_created)
        .bind(now())
        .bind(t.due_at)
        .execute(&self.pool)
        .await?;
        if r.rows_affected() > 0 {
            return Ok(true);
        }
        sqlx::query("UPDATE tokens SET pool_address = COALESCE(pool_address, ?), symbol = COALESCE(symbol, ?) WHERE mint = ? AND status = 'pending'")
            .bind(&t.pool_address)
            .bind(&t.symbol)
            .bind(&t.mint)
            .execute(&self.pool)
            .await?;
        Ok(false)
    }

    pub async fn due_tokens(&self, limit: i64) -> Result<Vec<DueToken>> {
        let rows = sqlx::query(
            "SELECT mint, symbol, source, pool_address, attempts FROM tokens WHERE status = 'pending' AND due_at <= ? ORDER BY due_at LIMIT ?",
        )
        .bind(now())
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| DueToken {
                mint: r.get("mint"),
                symbol: r.get("symbol"),
                source: r.get("source"),
                pool_address: r.get("pool_address"),
                attempts: r.get("attempts"),
            })
            .collect())
    }

    pub async fn mark_vetted(&self, mint: &str) -> Result<()> {
        sqlx::query("UPDATE tokens SET status = 'vetted', last_error = NULL WHERE mint = ?").bind(mint).execute(&self.pool).await?;
        Ok(())
    }

    /// Retries later (after `retry_in` seconds) until `max_attempts`, then gives up.
    pub async fn mark_error(&self, mint: &str, error: &str, retry_in: i64, max_attempts: i64) -> Result<()> {
        sqlx::query(
            "UPDATE tokens SET attempts = attempts + 1, last_error = ?,
               due_at = ? , status = CASE WHEN attempts + 1 >= ? THEN 'failed' ELSE 'pending' END
             WHERE mint = ?",
        )
        .bind(error)
        .bind(now() + retry_in)
        .bind(max_attempts)
        .bind(mint)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn insert_verdict(&self, v: &Vetting) -> Result<i64> {
        let reserve = v.facts.value::<Option<f64>>("pool.reserve_usd").flatten();
        let price = v.facts.value::<Option<f64>>("pool.price_usd").flatten();
        let vetted_at = chrono::DateTime::parse_from_rfc3339(&v.vetted_at).map(|t| t.timestamp()).unwrap_or_else(|_| now());
        let r = sqlx::query(
            "INSERT INTO verdicts (mint, symbol, name, pool_address, dex, vetted_at, stage, action, decision_row, score, preset,
               reserve_usd, price_usd, reasons_json, checks_json, facts_json, judgments_json)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&v.mint)
        .bind(&v.symbol)
        .bind(&v.name)
        .bind(&v.pool_address)
        .bind(&v.dex)
        .bind(vetted_at)
        .bind(serde_json::to_value(v.stage)?.as_str().unwrap_or_default().to_string())
        .bind(v.decision.action.as_str())
        .bind(v.decision.row as i64)
        .bind(v.score as i64)
        .bind(serde_json::to_value(v.preset)?.as_str().unwrap_or_default().to_string())
        .bind(reserve)
        .bind(price)
        .bind(serde_json::to_string(&v.decision.reasons)?)
        .bind(serde_json::to_string(&v.checks)?)
        .bind(serde_json::to_string(&v.facts)?)
        .bind(v.judgments.as_ref().map(serde_json::to_string).transpose()?)
        .execute(&self.pool)
        .await?;
        let id = r.last_insert_rowid();
        for w in &v.wallets {
            sqlx::query(
                "INSERT OR IGNORE INTO verdict_wallets (verdict_id, address, role, pct, pnl_usd, tokens_traded) VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(id)
            .bind(&w.address)
            .bind(w.role)
            .bind(w.pct)
            .bind(w.pnl_usd)
            .bind(w.tokens_traded.map(|n| n as i64))
            .execute(&self.pool)
            .await?;
        }
        Ok(id)
    }

    /// Vett's memory of rug wallets: top traders that took at least [`RUG_WALLET_MIN_PNL`] of
    /// profit on two or more tokens whose liquidity was later pulled, and mostly on such tokens
    /// (a sniper that profits everywhere isn't a tell). Address → symbols of those tokens.
    pub async fn rug_wallets(&self) -> Result<std::collections::HashMap<String, Vec<String>>> {
        let rows = sqlx::query(
            "WITH fate AS (
               SELECT v.mint,
                      MAX(o.outcome = 'lp_pulled') AS pulled,
                      MAX(o.outcome IN ('lp_pulled', 'crashed', 'dead')) AS bad,
                      MAX(o.outcome = 'alive' AND o.horizon = '24h') AS lived
                 FROM verdicts v JOIN outcomes o ON o.verdict_id = v.id
                GROUP BY v.mint)
             SELECT w.address, v.mint, MAX(v.symbol) AS symbol, f.pulled, f.bad, f.lived
               FROM verdict_wallets w
               JOIN verdicts v ON v.id = w.verdict_id
               JOIN fate f ON f.mint = v.mint
              WHERE w.role = 'trader' AND w.pnl_usd >= ?
              GROUP BY w.address, v.mint",
        )
        .bind(RUG_WALLET_MIN_PNL)
        .fetch_all(&self.pool)
        .await?;
        let mut by: std::collections::HashMap<String, (Vec<String>, usize)> = std::collections::HashMap::new();
        for r in rows {
            let e = by.entry(r.get("address")).or_default();
            if r.get::<i64, _>("pulled") == 1 {
                e.0.push(r.get::<Option<String>, _>("symbol").unwrap_or_else(|| "?".into()));
            } else if r.get::<i64, _>("bad") == 0 && r.get::<i64, _>("lived") == 1 {
                e.1 += 1;
            }
        }
        Ok(by
            .into_iter()
            .filter(|(_, (rugs, lived))| rugs.len() >= 2 && rugs.len() as f64 >= 3.0 * *lived as f64)
            .map(|(a, (rugs, _))| (a, rugs))
            .collect())
    }

    pub async fn counts_since(&self, since: i64) -> Result<Counts> {
        let seen: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tokens WHERE first_seen >= ?").bind(since).fetch_one(&self.pool).await?;
        let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tokens WHERE status = 'pending'").fetch_one(&self.pool).await?;
        let rows = sqlx::query("SELECT action, COUNT(*) AS n FROM verdicts WHERE vetted_at >= ? GROUP BY action")
            .bind(since)
            .fetch_all(&self.pool)
            .await?;
        let mut c = Counts { seen, pending, ..Default::default() };
        for r in rows {
            let n: i64 = r.get("n");
            match r.get::<String, _>("action").as_str() {
                "buy" => c.buy = n,
                "watch" => c.watch = n,
                _ => c.skip = n,
            }
        }
        Ok(c)
    }
}

impl Store {
    fn chat_from_row(r: &sqlx::sqlite::SqliteRow) -> ChatPrefs {
        ChatPrefs {
            chat_id: r.get("chat_id"),
            preset: r.get::<String, _>("preset").parse().unwrap_or(Preset::Balanced),
            min_action: r.get("min_action"),
            active: r.get::<i64, _>("active") == 1,
            block_pumpfun: r.get::<i64, _>("block_pumpfun") == 1,
            age_min: r.get::<Option<i64>, _>("age_min").map(|v| v as u32),
            liq_min: r.get("liq_min"),
            buy_score: r.get::<Option<i64>, _>("buy_score").map(|v| v as i32),
        }
    }

    /// Subscribes a chat (or re-activates it) and returns its prefs.
    pub async fn subscribe_chat(&self, chat_id: i64) -> Result<ChatPrefs> {
        sqlx::query("INSERT INTO chats (chat_id, created_at) VALUES (?, ?) ON CONFLICT(chat_id) DO UPDATE SET active = 1")
            .bind(chat_id)
            .bind(now())
            .execute(&self.pool)
            .await?;
        self.chat(chat_id).await.map(|c| c.expect("just inserted"))
    }

    pub async fn chat(&self, chat_id: i64) -> Result<Option<ChatPrefs>> {
        let r = sqlx::query("SELECT chat_id, preset, min_action, active, block_pumpfun, age_min, liq_min, buy_score FROM chats WHERE chat_id = ?")
            .bind(chat_id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(r.as_ref().map(Self::chat_from_row))
    }

    pub async fn has_access(&self, chat_id: i64) -> Result<bool> {
        Ok(sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM chat_access WHERE chat_id = ?").bind(chat_id).fetch_one(&self.pool).await? > 0)
    }

    pub async fn grant_access(&self, chat_id: i64) -> Result<()> {
        sqlx::query("INSERT OR IGNORE INTO chat_access (chat_id, granted_at) VALUES (?, ?)").bind(chat_id).bind(now()).execute(&self.pool).await?;
        Ok(())
    }

    /// Records an on-demand report if the chat has made fewer than `limit` in the last 24 h.
    /// Returns `(allowed, used)`; a refused request isn't recorded.
    pub async fn take_vett_request(&self, chat_id: i64, limit: i64) -> Result<(bool, i64)> {
        let used: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM vett_requests WHERE chat_id = ? AND at > ?")
            .bind(chat_id)
            .bind(now() - 86_400)
            .fetch_one(&self.pool)
            .await?;
        if used >= limit {
            return Ok((false, used));
        }
        sqlx::query("INSERT INTO vett_requests (chat_id, at) VALUES (?, ?)").bind(chat_id).bind(now()).execute(&self.pool).await?;
        Ok((true, used + 1))
    }

    /// Sets one preset override (`age_min`, `liq_min` or `buy_score`); `None` restores the preset's value.
    pub async fn set_chat_override(&self, chat_id: i64, field: &str, value: Option<f64>) -> Result<()> {
        let q = match field {
            "age_min" => "UPDATE chats SET age_min = ? WHERE chat_id = ?",
            "liq_min" => "UPDATE chats SET liq_min = ? WHERE chat_id = ?",
            "buy_score" => "UPDATE chats SET buy_score = ? WHERE chat_id = ?",
            _ => anyhow::bail!("unknown override {field}"),
        };
        sqlx::query(q).bind(value).bind(chat_id).execute(&self.pool).await?;
        Ok(())
    }

    /// Clears every preset override.
    pub async fn clear_chat_overrides(&self, chat_id: i64) -> Result<()> {
        sqlx::query("UPDATE chats SET age_min = NULL, liq_min = NULL, buy_score = NULL WHERE chat_id = ?").bind(chat_id).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn set_chat_preset(&self, chat_id: i64, preset: Preset) -> Result<()> {
        let name = serde_json::to_value(preset)?.as_str().unwrap_or("balanced").to_string();
        sqlx::query("UPDATE chats SET preset = ? WHERE chat_id = ?").bind(name).bind(chat_id).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn set_chat_min_action(&self, chat_id: i64, min_action: &str) -> Result<()> {
        sqlx::query("UPDATE chats SET min_action = ? WHERE chat_id = ?").bind(min_action).bind(chat_id).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn unsubscribe_chat(&self, chat_id: i64) -> Result<()> {
        sqlx::query("UPDATE chats SET active = 0 WHERE chat_id = ?").bind(chat_id).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn set_chat_block_pumpfun(&self, chat_id: i64, on: bool) -> Result<()> {
        sqlx::query("UPDATE chats SET block_pumpfun = ? WHERE chat_id = ?").bind(on as i64).bind(chat_id).execute(&self.pool).await?;
        Ok(())
    }

    /// Records an alert with the price and liquidity at alert time; false if this chat was already
    /// alerted about this token.
    pub async fn record_alert(&self, chat_id: i64, v: &Vetting) -> Result<bool> {
        let r = sqlx::query(
            "INSERT OR IGNORE INTO alerts (chat_id, mint, action, sent_at, symbol, pool_address, price_usd, reserve_usd, early_flag) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(chat_id)
        .bind(&v.mint)
        .bind(v.decision.action.as_str())
        .bind(now())
        .bind(&v.symbol)
        .bind(&v.pool_address)
        .bind(price(v))
        .bind(reserve(v))
        .bind(early_flag(v))
        .execute(&self.pool)
        .await?;
        Ok(r.rows_affected() > 0)
    }

    pub async fn alert(&self, chat_id: i64, mint: &str) -> Result<Option<AlertRow>> {
        let r = sqlx::query("SELECT action, message_id, sent_at, price_usd FROM alerts WHERE chat_id = ? AND mint = ?")
            .bind(chat_id)
            .bind(mint)
            .fetch_optional(&self.pool)
            .await?;
        Ok(r.map(|r| AlertRow {
            action: r.get("action"),
            message_id: r.get("message_id"),
            sent_at: r.get("sent_at"),
            price_usd: r.get("price_usd"),
        }))
    }

    pub async fn set_alert_message(&self, chat_id: i64, mint: &str, message_id: i32) -> Result<()> {
        sqlx::query("UPDATE alerts SET message_id = ? WHERE chat_id = ? AND mint = ?")
            .bind(message_id)
            .bind(chat_id)
            .bind(mint)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// A WATCH alert turned BUY-ELIGIBLE: the buy alert becomes the chat's alert, priced now.
    pub async fn upgrade_alert(&self, chat_id: i64, v: &Vetting, message_id: Option<i32>) -> Result<()> {
        sqlx::query(
            "UPDATE alerts SET action = 'buy', message_id = ?, sent_at = ?, symbol = ?, pool_address = ?, price_usd = ?, reserve_usd = ?, early_flag = ? \
             WHERE chat_id = ? AND mint = ?",
        )
        .bind(message_id)
        .bind(now())
        .bind(&v.symbol)
        .bind(&v.pool_address)
        .bind(price(v))
        .bind(reserve(v))
        .bind(early_flag(v))
        .bind(chat_id)
        .bind(&v.mint)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// A WATCH alert's token failed a follow-up look (its message is deleted).
    pub async fn close_watch(&self, chat_id: i64, mint: &str) -> Result<()> {
        sqlx::query("UPDATE alerts SET action = 'skip', message_id = NULL WHERE chat_id = ? AND mint = ?")
            .bind(chat_id)
            .bind(mint)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// A BUY alert's token failed a follow-up look. Outcomes keep being tracked.
    pub async fn drop_alert(&self, chat_id: i64, mint: &str, reason: &str) -> Result<()> {
        sqlx::query("UPDATE alerts SET action = 'dropped', dropped_at = ?, drop_reason = ? WHERE chat_id = ? AND mint = ?")
            .bind(now())
            .bind(reason)
            .bind(chat_id)
            .bind(mint)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Queues a follow-up look at an alerted token, up to `max` follow-ups.
    pub async fn requeue_followup(&self, mint: &str, due_at: i64, max: i64) -> Result<bool> {
        let r = sqlx::query("UPDATE tokens SET status = 'pending', due_at = ?, followups = followups + 1 WHERE mint = ? AND followups < ?")
            .bind(due_at)
            .bind(mint)
            .bind(max)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() > 0)
    }

    /// BUY alerts (kept or dropped) whose `horizon` check is due: at least `secs` after the alert,
    /// and not more than 6 h late (older ones are skipped rather than measured at the wrong time).
    pub async fn outcomes_due(&self, horizon: &str, secs: i64) -> Result<Vec<(i64, String, String)>> {
        let t = now();
        let rows = sqlx::query(
            "SELECT a.chat_id, a.mint, a.pool_address FROM alerts a \
             WHERE a.action IN ('buy', 'dropped') AND a.pool_address IS NOT NULL AND a.sent_at + ? <= ? AND a.sent_at + ? > ? \
             AND NOT EXISTS (SELECT 1 FROM alert_outcomes o WHERE o.chat_id = a.chat_id AND o.mint = a.mint AND o.horizon = ?)",
        )
        .bind(secs)
        .bind(t)
        .bind(secs + 6 * 3600)
        .bind(t)
        .bind(horizon)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(|r| (r.get("chat_id"), r.get("mint"), r.get("pool_address"))).collect())
    }

    pub async fn insert_outcome(&self, chat_id: i64, mint: &str, horizon: &str, price_usd: Option<f64>, reserve_usd: Option<f64>) -> Result<()> {
        sqlx::query(
            "INSERT OR IGNORE INTO alert_outcomes (chat_id, mint, horizon, checked_at, price_usd, reserve_usd) VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(chat_id)
        .bind(mint)
        .bind(horizon)
        .bind(now())
        .bind(price_usd)
        .bind(reserve_usd)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// A chat's BUY alerts since `since` with their measured outcomes, newest first.
    pub async fn report_card(&self, chat_id: i64, since: i64) -> Result<Vec<AlertReport>> {
        let rows = sqlx::query(
            "SELECT mint, symbol, price_usd, reserve_usd, action, early_flag FROM alerts \
             WHERE chat_id = ? AND action IN ('buy', 'dropped') AND sent_at >= ? ORDER BY sent_at DESC",
        )
        .bind(chat_id)
        .bind(since)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let mint: String = r.get("mint");
            let outs = sqlx::query("SELECT horizon, price_usd, reserve_usd FROM alert_outcomes WHERE chat_id = ? AND mint = ?")
                .bind(chat_id)
                .bind(&mint)
                .fetch_all(&self.pool)
                .await?;
            out.push(AlertReport {
                mint,
                symbol: r.get("symbol"),
                price_usd: r.get("price_usd"),
                reserve_usd: r.get("reserve_usd"),
                dropped: r.get::<String, _>("action") == "dropped",
                early_flag: r.get("early_flag"),
                outcomes: outs.iter().map(|o| (o.get("horizon"), o.get("price_usd"), o.get("reserve_usd"))).collect(),
            });
        }
        Ok(out)
    }

    /// Queues a second look at `due_at` for tokens vetted only once so far. Returns whether it was queued.
    /// Queues another look at `due_at`, at most 6 times per token.
    pub async fn requeue_at(&self, mint: &str, due_at: i64) -> Result<bool> {
        let r = sqlx::query("UPDATE tokens SET status = 'pending', due_at = ?, passes = passes + 1 WHERE mint = ? AND passes < 6")
            .bind(due_at)
            .bind(mint)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() > 0)
    }

    pub async fn pool_created(&self, mint: &str) -> Result<Option<i64>> {
        Ok(sqlx::query_scalar::<_, Option<i64>>("SELECT pool_created FROM tokens WHERE mint = ?")
            .bind(mint)
            .fetch_optional(&self.pool)
            .await?
            .flatten())
    }

    /// Deletes everything stored about a chat. Returns whether a record existed.
    pub async fn forget_chat(&self, chat_id: i64) -> Result<bool> {
        sqlx::query("DELETE FROM alerts WHERE chat_id = ?").bind(chat_id).execute(&self.pool).await?;
        sqlx::query("DELETE FROM chat_access WHERE chat_id = ?").bind(chat_id).execute(&self.pool).await?;
        sqlx::query("DELETE FROM vett_requests WHERE chat_id = ?").bind(chat_id).execute(&self.pool).await?;
        let r = sqlx::query("DELETE FROM chats WHERE chat_id = ?").bind(chat_id).execute(&self.pool).await?;
        Ok(r.rows_affected() > 0)
    }

    pub async fn active_chats(&self) -> Result<Vec<ChatPrefs>> {
        let rows = sqlx::query("SELECT chat_id, preset, min_action, active, block_pumpfun, age_min, liq_min, buy_score FROM chats WHERE active = 1")
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.iter().map(Self::chat_from_row).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vett_core::engine::{Evidence, Stage, judge};
    use vett_core::facts::{Source, SourceKind, Unit};

    fn vetting(mint: &str, pool: Option<&str>) -> Vetting {
        let mut ev = Evidence::new(mint);
        let src = Source::new(SourceKind::Coingecko, "t", "u");
        ev.facts.add("pool.price_usd", Some(0.002), src.clone(), Some(Unit::Usd));
        ev.facts.add("pool.reserve_usd", Some(30_000.0), src, Some(Unit::Usd));
        ev.pool_address = pool.map(str::to_string);
        let mut v = judge(&ev, Stage::Full, &Rules::default());
        v.decision.action = Action::Buy;
        v
    }

    #[tokio::test]
    async fn token_lifecycle() {
        let dir = std::env::temp_dir().join(format!("vett-test-{}", std::process::id()));
        let path = dir.join("t.db");
        let s = Store::open(path.to_str().unwrap()).await.unwrap();
        let t = SeenToken {
            mint: "M".into(),
            symbol: Some("S".into()),
            name: None,
            source: "manual",
            pool_address: None,
            pool_created: None,
            due_at: now() - 1,
        };
        assert!(s.upsert_token(&t).await.unwrap());
        // A second sighting fills the pool but doesn't reset anything.
        let t2 = SeenToken { pool_address: Some("P".into()), source: "megafilter", ..t.clone() };
        s.upsert_token(&t2).await.unwrap();
        let due = s.due_tokens(10).await.unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].pool_address.as_deref(), Some("P"));
        assert_eq!(due[0].source, "manual");
        s.mark_vetted("M").await.unwrap();
        for _ in 0..6 {
            assert!(s.requeue_at("M", now() - 1).await.unwrap());
        }
        assert!(!s.requeue_at("M", now() - 1).await.unwrap(), "looks are capped");
        assert!(s.requeue_followup("M", now() - 1, 1).await.unwrap());
        assert!(!s.requeue_followup("M", now() - 1, 1).await.unwrap(), "follow-ups are capped");
        s.mark_error("M", "boom", -10, 2).await.unwrap();
        assert_eq!(s.due_tokens(10).await.unwrap()[0].attempts, 1);
        s.mark_error("M", "boom", -10, 2).await.unwrap();
        assert!(s.due_tokens(10).await.unwrap().is_empty(), "gives up after max attempts");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn access_and_report_limit() {
        let dir = std::env::temp_dir().join(format!("vett-access-{}", std::process::id()));
        let s = Store::open(dir.join("a.db").to_str().unwrap()).await.unwrap();
        assert!(!s.has_access(7).await.unwrap());
        s.grant_access(7).await.unwrap();
        assert!(s.has_access(7).await.unwrap());
        assert_eq!(s.take_vett_request(7, 2).await.unwrap(), (true, 1));
        assert_eq!(s.take_vett_request(7, 2).await.unwrap(), (true, 2));
        assert_eq!(s.take_vett_request(7, 2).await.unwrap(), (false, 2), "refused requests aren't counted");
        assert_eq!(s.take_vett_request(8, 2).await.unwrap(), (true, 1), "limits are per chat");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn chat_prefs() {
        let dir = std::env::temp_dir().join(format!("vett-chat-{}", std::process::id()));
        let s = Store::open(dir.join("c.db").to_str().unwrap()).await.unwrap();
        let c = s.subscribe_chat(42).await.unwrap();
        assert_eq!((c.preset, c.min_action.as_str(), c.active), (Preset::Balanced, "buy", true));
        assert!(c.wants(Action::Buy) && !c.wants(Action::Watch));
        s.set_chat_preset(42, Preset::Strict).await.unwrap();
        s.set_chat_min_action(42, "watch").await.unwrap();
        let c = s.chat(42).await.unwrap().unwrap();
        assert_eq!(c.preset, Preset::Strict);
        assert!(c.wants(Action::Watch));
        s.set_chat_block_pumpfun(42, true).await.unwrap();
        assert!(s.chat(42).await.unwrap().unwrap().rules().block_pumpfun);
        let v = vetting("M", Some("P"));
        assert!(s.record_alert(42, &v).await.unwrap());
        assert!(!s.record_alert(42, &v).await.unwrap(), "one alert per token");
        let a = s.alert(42, "M").await.unwrap().unwrap();
        assert_eq!((a.action.as_str(), a.price_usd), ("buy", Some(0.002)));
        s.set_alert_message(42, "M", 7).await.unwrap();
        assert_eq!(s.alert(42, "M").await.unwrap().unwrap().message_id, Some(7));
        // Report card: nothing due yet; backdate the alert by 1h and the 1h check is due.
        assert!(s.outcomes_due("1h", 3600).await.unwrap().is_empty());
        sqlx::query("UPDATE alerts SET sent_at = sent_at - 3700").execute(&s.pool).await.unwrap();
        assert_eq!(s.outcomes_due("1h", 3600).await.unwrap(), vec![(42, "M".to_string(), "P".to_string())]);
        s.insert_outcome(42, "M", "1h", Some(0.001), Some(500.0)).await.unwrap();
        assert!(s.outcomes_due("1h", 3600).await.unwrap().is_empty());
        s.drop_alert(42, "M", "liquidity pulled").await.unwrap();
        let card = s.report_card(42, 0).await.unwrap();
        assert_eq!(card.len(), 1);
        assert!(card[0].dropped);
        assert_eq!(card[0].outcomes, vec![("1h".to_string(), Some(0.001), Some(500.0))]);
        s.unsubscribe_chat(42).await.unwrap();
        assert!(s.active_chats().await.unwrap().is_empty());
        assert!(s.forget_chat(42).await.unwrap());
        assert!(s.chat(42).await.unwrap().is_none());
        assert!(!s.forget_chat(42).await.unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }
}
