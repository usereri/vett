//! SQLite store (sqlx). Schema lives in `migrations/` and is applied on open.

use anyhow::{Context, Result};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{Row, SqlitePool};
use vett_core::engine::{Action, Preset, Rules, Vetting};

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
}

impl ChatPrefs {
    /// The chat's preset plus its own toggles.
    pub fn rules(&self) -> Rules {
        let mut r = Rules::preset(self.preset);
        r.block_pumpfun = self.block_pumpfun;
        r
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
        Ok(r.last_insert_rowid())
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
        let r = sqlx::query("SELECT chat_id, preset, min_action, active, block_pumpfun FROM chats WHERE chat_id = ?")
            .bind(chat_id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(r.as_ref().map(Self::chat_from_row))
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

    /// Records an alert; false if this chat was already alerted about this token.
    pub async fn record_alert(&self, chat_id: i64, mint: &str, action: &str) -> Result<bool> {
        let r = sqlx::query("INSERT OR IGNORE INTO alerts (chat_id, mint, action, sent_at) VALUES (?, ?, ?, ?)")
            .bind(chat_id)
            .bind(mint)
            .bind(action)
            .bind(now())
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() > 0)
    }

    /// The alert already sent to a chat about a token: its action and Telegram message id.
    pub async fn alert(&self, chat_id: i64, mint: &str) -> Result<Option<(String, Option<i32>)>> {
        let r = sqlx::query("SELECT action, message_id FROM alerts WHERE chat_id = ? AND mint = ?")
            .bind(chat_id)
            .bind(mint)
            .fetch_optional(&self.pool)
            .await?;
        Ok(r.map(|r| (r.get("action"), r.get("message_id"))))
    }

    /// Updates a chat's alert about a token (an upgrade, or a drop after a WATCH).
    pub async fn update_alert(&self, chat_id: i64, mint: &str, action: &str, message_id: Option<i32>) -> Result<()> {
        sqlx::query("UPDATE alerts SET action = ?, message_id = ?, sent_at = ? WHERE chat_id = ? AND mint = ?")
            .bind(action)
            .bind(message_id)
            .bind(now())
            .bind(chat_id)
            .bind(mint)
            .execute(&self.pool)
            .await?;
        Ok(())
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

    /// Queues a follow-up look at a watched token, up to `max_passes` looks in total.
    pub async fn requeue_watch(&self, mint: &str, due_at: i64, max_passes: i64) -> Result<bool> {
        let r = sqlx::query("UPDATE tokens SET status = 'pending', due_at = ?, passes = passes + 1 WHERE mint = ? AND passes < ?")
            .bind(due_at)
            .bind(mint)
            .bind(max_passes)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() > 0)
    }

    /// Queues a second look at `due_at` for tokens vetted only once so far. Returns whether it was queued.
    pub async fn requeue_once(&self, mint: &str, due_at: i64) -> Result<bool> {
        let r = sqlx::query("UPDATE tokens SET status = 'pending', due_at = ?, passes = passes + 1 WHERE mint = ? AND passes = 0")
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
        let r = sqlx::query("DELETE FROM chats WHERE chat_id = ?").bind(chat_id).execute(&self.pool).await?;
        Ok(r.rows_affected() > 0)
    }

    pub async fn active_chats(&self) -> Result<Vec<ChatPrefs>> {
        let rows = sqlx::query("SELECT chat_id, preset, min_action, active, block_pumpfun FROM chats WHERE active = 1")
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.iter().map(Self::chat_from_row).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(s.requeue_once("M", now() - 1).await.unwrap());
        assert!(!s.requeue_once("M", now() - 1).await.unwrap(), "only one second pass");
        assert!(s.requeue_watch("M", now() - 1, 2).await.unwrap());
        assert!(!s.requeue_watch("M", now() - 1, 2).await.unwrap(), "follow-ups are capped");
        s.mark_error("M", "boom", -10, 2).await.unwrap();
        assert_eq!(s.due_tokens(10).await.unwrap()[0].attempts, 1);
        s.mark_error("M", "boom", -10, 2).await.unwrap();
        assert!(s.due_tokens(10).await.unwrap().is_empty(), "gives up after max attempts");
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
        assert!(s.record_alert(42, "M", "buy").await.unwrap());
        assert!(!s.record_alert(42, "M", "buy").await.unwrap(), "one alert per token");
        assert_eq!(s.alert(42, "M").await.unwrap(), Some(("buy".into(), None)));
        s.set_alert_message(42, "M", 7).await.unwrap();
        s.update_alert(42, "M", "skip", None).await.unwrap();
        assert_eq!(s.alert(42, "M").await.unwrap(), Some(("skip".into(), None)));
        s.unsubscribe_chat(42).await.unwrap();
        assert!(s.active_chats().await.unwrap().is_empty());
        assert!(s.forget_chat(42).await.unwrap());
        assert!(s.chat(42).await.unwrap().is_none());
        assert!(!s.forget_chat(42).await.unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }
}
