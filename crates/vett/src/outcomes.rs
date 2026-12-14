//! What happened after each verdict: price and liquidity at +1h / +6h / +24h, for every token
//! the scout vetted (BUY, WATCH and SKIP alike), plus a "now" snapshot of recent pools.
//! This is the data behind the report page's claims ("skips that rugged", "buys a day later").

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use sqlx::Row;
use vett_core::coingecko::CoinGecko;
use vett_core::coingecko::types::num;

use crate::store::{Store, now};

pub const HORIZONS: [(&str, i64); 3] = [("1h", 3600), ("6h", 6 * 3600), ("24h", 24 * 3600)];
/// Live measurement may be at most a quarter of the horizon late (1h: 15 min, 6h: 90 min,
/// 24h: 6 h); anything later would mislabel the horizon, so it's left to the candle backfill.
pub fn late_ok(horizon_secs: i64) -> i64 {
    horizon_secs / 4
}
/// "now" snapshots cover pools of verdicts from this far back.
const NOW_WINDOW: i64 = 3 * 86_400;

/// What a later look found. `change` is the price move as a fraction.
pub fn classify(price0: Option<f64>, reserve0: Option<f64>, price1: Option<f64>, reserve1: Option<f64>) -> (&'static str, Option<f64>) {
    let change = match (price0, price1) {
        (Some(a), Some(b)) if a > 0.0 && b > 0.0 => Some(b / a - 1.0),
        _ => None,
    };
    if let (Some(a), Some(b)) = (reserve0, reserve1)
        && a > 0.0
        && b < a * 0.2
    {
        return ("lp_pulled", change);
    }
    if change.is_some_and(|c| c <= -0.7) {
        return ("crashed", change);
    }
    if reserve1.is_some_and(|r| r < 500.0) {
        return ("dead", change);
    }
    if change.is_none() {
        return ("unknown", None);
    }
    ("alive", change)
}

struct Due {
    id: i64,
    mint: String,
    pool: String,
    price: Option<f64>,
    reserve: Option<f64>,
}

async fn due(store: &Store, horizon: &str, secs: i64, late_ok: Option<i64>) -> Result<Vec<Due>> {
    let t = now();
    let rows = sqlx::query(
        "SELECT v.id, v.mint, v.pool_address, v.price_usd, v.reserve_usd FROM verdicts v \
         WHERE v.pool_address IS NOT NULL AND v.vetted_at + ? <= ? AND v.vetted_at + ? > ? \
         AND NOT EXISTS (SELECT 1 FROM outcomes o WHERE o.verdict_id = v.id AND o.horizon = ?) LIMIT 5000",
    )
    .bind(secs)
    .bind(t)
    .bind(secs + late_ok.unwrap_or(i64::MAX / 4))
    .bind(t)
    .bind(horizon)
    .fetch_all(&store.pool)
    .await?;
    Ok(rows
        .iter()
        .map(|r| Due { id: r.get("id"), mint: r.get("mint"), pool: r.get("pool_address"), price: r.get("price_usd"), reserve: r.get("reserve_usd") })
        .collect())
}

#[allow(clippy::too_many_arguments)]
async fn insert(store: &Store, d: &Due, horizon: &str, price: Option<f64>, reserve: Option<f64>, source: &str) -> Result<()> {
    let (label, change) = classify(d.price, d.reserve, price, reserve);
    sqlx::query(
        "INSERT OR IGNORE INTO outcomes (verdict_id, horizon, checked_at, reserve_usd, price_usd, price_change_pct, outcome, facts_json) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(d.id)
    .bind(horizon)
    .bind(now())
    .bind(reserve)
    .bind(price)
    .bind(change.map(|c| c * 100.0))
    .bind(label)
    .bind(serde_json::json!({ "source": source }).to_string())
    .execute(&store.pool)
    .await?;
    Ok(())
}

/// pool → (base token mint, base price, quote price, liquidity), batched by 50.
async fn pool_prices(cg: &CoinGecko, pools: &[String]) -> Result<HashMap<String, (Option<String>, Option<f64>, Option<f64>, Option<f64>)>> {
    let mut pools = pools.to_vec();
    pools.sort();
    pools.dedup();
    let mut seen = HashMap::new();
    for chunk in pools.chunks(50) {
        let r = cg.pools_multi("solana", chunk).await?;
        for p in &r.body.data {
            let a = &p.attributes;
            seen.insert(
                a.address.clone(),
                (
                    p.rel_address("base_token").map(str::to_string),
                    num(a.base_token_price_usd.as_ref()),
                    num(a.quote_token_price_usd.as_ref()),
                    num(a.reserve_in_usd.as_ref()),
                ),
            );
        }
    }
    Ok(seen)
}

/// Live: measures every verdict whose 1h / 6h / 24h mark has passed (at most 6 h late).
/// Returns how many outcomes were recorded.
pub async fn measure_verdicts(store: &Store, cg: &CoinGecko) -> Result<usize> {
    let mut all = Vec::new();
    for (h, secs) in HORIZONS {
        all.extend(due(store, h, secs, Some(late_ok(secs))).await?.into_iter().map(|d| (h, d)));
    }
    if all.is_empty() {
        return Ok(0);
    }
    let pools: Vec<String> = all.iter().map(|(_, d)| d.pool.clone()).collect();
    let seen = pool_prices(cg, &pools).await?;
    for (h, d) in &all {
        // A pool GeckoTerminal no longer returns is recorded as empty: liquidity gone.
        let (price, reserve) = match seen.get(&d.pool) {
            Some((base, b, q, r)) => (if base.as_deref() == Some(d.mint.as_str()) { *b } else { *q }, *r),
            None => (None, Some(0.0)),
        };
        insert(store, d, h, price, reserve, "live").await?;
    }
    Ok(all.len())
}

/// Refreshes the "now" snapshot for pools of verdicts from the last 3 days.
pub async fn refresh_now(store: &Store, cg: &CoinGecko) -> Result<usize> {
    let pools: Vec<String> = sqlx::query_scalar("SELECT DISTINCT pool_address FROM verdicts WHERE pool_address IS NOT NULL AND vetted_at > ?")
        .bind(now() - NOW_WINDOW)
        .fetch_all(&store.pool)
        .await?;
    if pools.is_empty() {
        return Ok(0);
    }
    let seen = pool_prices(cg, &pools).await?;
    let t = now();
    for pool in &pools {
        let (base, b, q, r) = match seen.get(pool) {
            Some(x) => x.clone(),
            None => (None, None, None, Some(0.0)),
        };
        sqlx::query("INSERT OR REPLACE INTO pool_now (pool_address, base_token, price_base, price_quote, reserve_usd, at) VALUES (?, ?, ?, ?, ?, ?)")
            .bind(pool)
            .bind(base)
            .bind(b)
            .bind(q)
            .bind(r)
            .bind(t)
            .execute(&store.pool)
            .await?;
    }
    Ok(pools.len())
}

/// Backfill: verdicts whose horizons passed without a live measurement get the price from the
/// pool's 5-minute candles (one call per pool, ~3.5 days of history). Candles carry no
/// liquidity, so these outcomes judge price only. Returns (pools fetched, outcomes recorded).
pub async fn backfill(store: &Store, cg: &CoinGecko) -> Result<(usize, usize)> {
    let mut all = Vec::new();
    for (h, secs) in HORIZONS {
        all.extend(due(store, h, secs, None).await?.into_iter().map(|d| (h, secs, d)));
    }
    type Items<'a> = Vec<(&'a str, i64, Due)>;
    let mut by_pool: HashMap<(String, String), Items> = HashMap::new();
    for (h, secs, d) in all {
        by_pool.entry((d.pool.clone(), d.mint.clone())).or_default().push((h, secs, d));
    }
    let vetted_at: HashMap<i64, i64> = sqlx::query("SELECT id, vetted_at FROM verdicts")
        .fetch_all(&store.pool)
        .await?
        .iter()
        .map(|r| (r.get("id"), r.get("vetted_at")))
        .collect();
    let (mut pools, mut recorded) = (0, 0);
    let mut failed: HashSet<String> = HashSet::new();
    for ((pool, mint), items) in by_pool {
        let candles = match cg.pool_ohlcv("solana", &pool, "minute", 5, 1000, Some(&mint)).await {
            Ok(r) => {
                let mut c = r.body.data.attributes.ohlcv_list;
                c.sort_by(|a, b| a[0].total_cmp(&b[0]));
                c
            }
            Err(e) => {
                tracing::debug!(%pool, error = %e, "ohlcv");
                failed.insert(pool);
                continue;
            }
        };
        pools += 1;
        for (h, secs, d) in items {
            let target = vetted_at.get(&d.id).copied().unwrap_or(0) + secs;
            // Close of the last candle that started at or before the target, if within 30 min.
            let price = candles.iter().rev().find(|c| c[0] as i64 <= target && target - (c[0] as i64) <= 1800).map(|c| c[4]);
            let Some(price) = price else { continue };
            insert(store, &d, h, Some(price), None, "ohlcv").await?;
            recorded += 1;
        }
    }
    if !failed.is_empty() {
        tracing::warn!(pools = failed.len(), "ohlcv backfill: some pools failed");
    }
    Ok((pools, recorded))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_outcomes() {
        assert_eq!(classify(Some(1.0), Some(30_000.0), Some(0.5), Some(1_000.0)).0, "lp_pulled");
        assert_eq!(classify(Some(1.0), Some(30_000.0), Some(0.2), Some(25_000.0)).0, "crashed");
        assert_eq!(classify(Some(1.0), None, Some(0.2), None).0, "crashed");
        assert_eq!(classify(Some(1.0), Some(300.0), Some(0.9), Some(200.0)).0, "dead");
        assert_eq!(classify(Some(1.0), Some(30_000.0), Some(1.5), Some(40_000.0)), ("alive", Some(0.5)));
        assert_eq!(classify(None, Some(30_000.0), Some(1.5), Some(40_000.0)).0, "unknown");
        assert_eq!((late_ok(3600), late_ok(6 * 3600), late_ok(24 * 3600)), (900, 5400, 21_600));
    }
}
