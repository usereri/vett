//! The report page: Vett's calls and what happened next. `GET /` serves the page, `GET /api/report`
//! the numbers, straight from SQLite.
//!
//! Each token counts once, with its **first** verdict (the call made when it was alerted), so
//! re-looks don't inflate anything. "Avoided" only counts skipped tokens that still had real
//! liquidity when Vett skipped them, so empty pools don't pad the number.

use std::collections::{BTreeMap, HashMap};

use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse};
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::Row;

use crate::outcomes::classify;
use crate::store::{Store, now};

const PAGE: &str = include_str!("../web/report.html");
const LANDING: &str = include_str!("../web/landing.html");
/// When the conservative presets took over (Dec 15 2026, 07:39:30 UTC). Earlier calls were made
/// with the first, fast-entry rules; the page shows current-rules results by default.
const RULES_V2_AT: i64 = 1_797_320_370;
/// "Avoided" needs at least this much liquidity at the verdict.
const AVOIDED_MIN_LIQ: f64 = 5_000.0;
// Rows sent to the page, which paginates and filters them client-side.
const RECENT_ROWS: usize = 5000;

pub fn router(store: Store) -> Router {
    Router::new()
        .route("/", get(|| async { Html(LANDING) }))
        .route("/report", get(|| async { Html(PAGE) }))
        .route("/api/report", get(report))
        .with_state(store)
}

#[derive(Clone, Serialize)]
struct Outcome {
    label: &'static str,
    change: Option<f64>,
    source: String,
}

struct First {
    id: i64,
    at: i64,
    mint: String,
    symbol: Option<String>,
    pool: Option<String>,
    action: String,
    score: i64,
    reason: String,
    price: Option<f64>,
    reserve: Option<f64>,
}

fn bad(label: &str) -> bool {
    matches!(label, "lp_pulled" | "crashed" | "dead")
}

fn median(mut v: Vec<f64>) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    Some(v[v.len() / 2])
}

async fn report(State(store): State<Store>) -> impl IntoResponse {
    match build(&store).await {
        // Public, read-only data: any origin may read it (the GitHub Pages copy of this page does).
        Ok(v) => (StatusCode::OK, [(header::CACHE_CONTROL, "no-store"), (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")], Json(v)).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response(),
    }
}

async fn build(store: &Store) -> anyhow::Result<Value> {
    let pool = &store.pool;
    let rows = sqlx::query(
        "SELECT id, vetted_at, mint, symbol, pool_address, action, score, reasons_json, price_usd, reserve_usd FROM verdicts \
         WHERE id IN (SELECT MIN(id) FROM verdicts GROUP BY mint) ORDER BY vetted_at DESC",
    )
    .fetch_all(pool)
    .await?;
    let firsts: Vec<First> = rows
        .iter()
        .map(|r| First {
            id: r.get("id"),
            at: r.get("vetted_at"),
            mint: r.get("mint"),
            symbol: r.get("symbol"),
            pool: r.get("pool_address"),
            action: r.get("action"),
            score: r.get("score"),
            reason: serde_json::from_str::<Vec<String>>(&r.get::<String, _>("reasons_json"))
                .ok()
                .and_then(|v| v.into_iter().next())
                .unwrap_or_default(),
            price: r.get("price_usd"),
            reserve: r.get("reserve_usd"),
        })
        .collect();

    let mut outcomes: HashMap<(i64, String), Outcome> = HashMap::new();
    for r in sqlx::query("SELECT verdict_id, horizon, outcome, price_change_pct, facts_json FROM outcomes").fetch_all(pool).await? {
        let label: String = r.get("outcome");
        let label: &'static str = match label.as_str() {
            "lp_pulled" => "lp_pulled",
            "crashed" => "crashed",
            "dead" => "dead",
            "alive" => "alive",
            _ => "unknown",
        };
        let source = r
            .get::<Option<String>, _>("facts_json")
            .and_then(|f| serde_json::from_str::<Value>(&f).ok())
            .and_then(|v| v["source"].as_str().map(str::to_string))
            .unwrap_or_default();
        outcomes.insert(
            (r.get("verdict_id"), r.get("horizon")),
            Outcome { label, change: r.get::<Option<f64>, _>("price_change_pct").map(|p| p / 100.0), source },
        );
    }

    /// pool → (base token, base price, quote price, liquidity, snapshot time)
    type Snap = (Option<String>, Option<f64>, Option<f64>, Option<f64>, i64);
    let mut now_by_pool: HashMap<String, Snap> = HashMap::new();
    for r in sqlx::query("SELECT pool_address, base_token, price_base, price_quote, reserve_usd, at FROM pool_now").fetch_all(pool).await? {
        now_by_pool.insert(r.get("pool_address"), (r.get("base_token"), r.get("price_base"), r.get("price_quote"), r.get("reserve_usd"), r.get("at")));
    }
    let now_of = |f: &First| -> Option<(Outcome, Option<f64>, i64)> {
        let (base, pb, pq, res, at) = now_by_pool.get(f.pool.as_deref()?)?.clone();
        let price = if base.as_deref() == Some(f.mint.as_str()) { pb } else { pq };
        let (label, change) = classify(f.price, f.reserve, price, res);
        Some((Outcome { label, change, source: "now".into() }, res, at))
    };

    // Totals and "what happened next" per action and horizon.
    let mut totals: BTreeMap<String, usize> = BTreeMap::new();
    for f in &firsts {
        *totals.entry(f.action.clone()).or_default() += 1;
    }
    let mut horizons = Vec::new();
    for h in ["1h", "6h", "24h", "now"] {
        let mut per_action = Vec::new();
        for action in ["buy", "watch", "skip"] {
            let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
            let mut changes = Vec::new();
            let mut measured = 0;
            for f in firsts.iter().filter(|f| f.action == action) {
                let o = if h == "now" { now_of(f).map(|x| x.0) } else { outcomes.get(&(f.id, h.to_string())).cloned() };
                let Some(o) = o else { continue };
                if o.label == "unknown" {
                    continue;
                }
                measured += 1;
                *counts.entry(o.label).or_default() += 1;
                if let Some(c) = o.change {
                    changes.push(c);
                }
            }
            let up = changes.iter().filter(|c| **c > 0.0).count();
            per_action.push(json!({
                "action": action,
                "measured": measured,
                "counts": counts,
                "bad": counts.iter().filter(|(k, _)| bad(k)).map(|(_, n)| n).sum::<usize>(),
                "up": up,
                "median_change": median(changes),
            }));
        }
        horizons.push(json!({ "horizon": h, "actions": per_action }));
    }

    // Skipped while still liquid, and later rugged / crashed / died: the calls that saved money.
    let worst = |f: &First| -> Option<(String, Outcome)> {
        let mut found: Option<(String, Outcome)> = None;
        for h in ["1h", "6h", "24h"] {
            if let Some(o) = outcomes.get(&(f.id, h.to_string()))
                && bad(o.label)
            {
                found = Some((h.to_string(), o.clone()));
                break;
            }
        }
        found.or_else(|| now_of(f).filter(|x| bad(x.0.label)).map(|x| ("now".to_string(), x.0)))
    };
    let liquid_skips: Vec<&First> = firsts.iter().filter(|f| f.action == "skip" && f.reserve.is_some_and(|r| r >= AVOIDED_MIN_LIQ)).collect();
    let mut avoided = Vec::new();
    let mut liquid_skips_measured = 0;
    for f in &liquid_skips {
        let any = ["1h", "6h", "24h"].iter().any(|h| outcomes.contains_key(&(f.id, h.to_string()))) || now_of(f).is_some();
        liquid_skips_measured += any as usize;
        if let Some((h, o)) = worst(f) {
            avoided.push(json!({
                "symbol": f.symbol, "mint": f.mint, "pool": f.pool, "at": f.at, "reason": f.reason,
                "liquidity": f.reserve, "when": h, "outcome": o.label, "change": o.change,
            }));
        }
    }
    let buys: Vec<&First> = firsts.iter().filter(|f| f.action == "buy").collect();
    let buys_bad = buys.iter().filter(|f| worst(f).is_some()).count();

    // Why tokens were skipped: the first reason's label ("Pool liquidity", "Real buyers", ...).
    let mut reasons: BTreeMap<String, usize> = BTreeMap::new();
    for f in firsts.iter().filter(|f| f.action == "skip") {
        let label = f.reason.split(':').next().unwrap_or("").trim();
        let label = if label.starts_with("Score ") { "Score below threshold" } else { label };
        *reasons.entry(if label.is_empty() { "Other".into() } else { label.to_string() }).or_default() += 1;
    }
    let mut reasons: Vec<(String, usize)> = reasons.into_iter().collect();
    reasons.sort_by_key(|r| std::cmp::Reverse(r.1));

    let recent: Vec<Value> = firsts
        .iter()
        .take(RECENT_ROWS)
        .map(|f| {
            let o = |h: &str| outcomes.get(&(f.id, h.to_string())).cloned();
            let now = now_of(f);
            json!({
                "id": f.id, "at": f.at, "symbol": f.symbol, "mint": f.mint, "pool": f.pool, "action": f.action,
                "score": f.score, "reason": f.reason, "liquidity": f.reserve,
                "o1h": o("1h"), "o6h": o("6h"), "o24h": o("24h"),
                "now": now.as_ref().map(|x| &x.0), "now_liquidity": now.as_ref().and_then(|x| x.1), "now_at": now.as_ref().map(|x| x.2),
            })
        })
        .collect();

    Ok(json!({
        "generated_at": now(),
        "rules_since": RULES_V2_AT,
        "since": firsts.iter().map(|f| f.at).min(),
        "tokens": firsts.len(),
        "verdicts": sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM verdicts").fetch_one(pool).await?,
        "totals": totals,
        "horizons": horizons,
        "avoided": { "count": avoided.len(), "liquid_skips": liquid_skips.len(), "measured": liquid_skips_measured, "min_liquidity": AVOIDED_MIN_LIQ, "examples": avoided.into_iter().take(RECENT_ROWS).collect::<Vec<_>>() },
        "buys": { "count": buys.len(), "went_bad": buys_bad },
        "skip_reasons": reasons.into_iter().take(10).map(|(l, n)| json!({ "label": l, "count": n })).collect::<Vec<_>>(),
        "autopilot": autopilot(store).await?,
        "registry": registry(store).await?,
        "signals": signals(store, &outcomes).await?,
        "wallet_memory": wallet_memory(store).await?,
        "recent": recent,
    }))
}

/// Autopilot results across all chats (no chat ids leave the server).
async fn autopilot(store: &Store) -> anyhow::Result<Value> {
    // Paper trading only: live mode is an advanced, opt-in extra and not part of the public record.
    let mut modes = serde_json::Map::new();
    for (since, name) in [(0, "paper"), (RULES_V2_AT, "paper_current")] {
        let paper = 1;
        let r = sqlx::query(
            "SELECT \
               SUM(status = 'closed') AS closed, \
               SUM(status = 'closed' AND COALESCE(sol_out_lamports, 0) > sol_in_lamports) AS wins, \
               SUM(CASE WHEN status = 'closed' THEN sol_in_lamports ELSE 0 END) AS sol_in, \
               SUM(CASE WHEN status = 'closed' THEN COALESCE(sol_out_lamports, 0) ELSE 0 END) AS sol_out, \
               SUM(status = 'open') AS open \
             FROM positions WHERE paper = ? AND opened_at >= ?",
        )
        .bind(paper)
        .bind(since)
        .fetch_one(&store.pool)
        .await?;
        let open = sqlx::query(
            "SELECT symbol, mint, opened_at, sol_in_lamports, COALESCE(sol_out_lamports, 0) AS taken, trims_done, entry_price_usd, last_price_usd \
             FROM positions WHERE paper = ? AND status = 'open' AND opened_at >= ? ORDER BY opened_at DESC",
        )
        .bind(paper)
        .bind(since)
        .fetch_all(&store.pool)
        .await?
        .iter()
        .map(|p| {
            let (e, l): (Option<f64>, Option<f64>) = (p.get("entry_price_usd"), p.get("last_price_usd"));
            json!({
                "symbol": p.get::<Option<String>, _>("symbol"), "mint": p.get::<String, _>("mint"), "opened_at": p.get::<i64, _>("opened_at"),
                "sol_in": p.get::<i64, _>("sol_in_lamports"), "taken": p.get::<i64, _>("taken"), "trims": p.get::<i64, _>("trims_done"),
                "change": match (e, l) { (Some(e), Some(l)) if e > 0.0 => Some(l / e - 1.0), _ => None },
            })
        })
        .collect::<Vec<_>>();
        let closed = sqlx::query(
            "SELECT symbol, mint, closed_at, sol_in_lamports, COALESCE(sol_out_lamports, 0) AS sol_out, exit_reason FROM positions \
             WHERE paper = ? AND status = 'closed' AND opened_at >= ? ORDER BY closed_at DESC LIMIT 20",
        )
        .bind(paper)
        .bind(since)
        .fetch_all(&store.pool)
        .await?
        .iter()
        .map(|p| {
            json!({
                "symbol": p.get::<Option<String>, _>("symbol"), "mint": p.get::<String, _>("mint"), "closed_at": p.get::<Option<i64>, _>("closed_at"),
                "sol_in": p.get::<i64, _>("sol_in_lamports"), "sol_out": p.get::<i64, _>("sol_out"), "exit": p.get::<Option<String>, _>("exit_reason"),
            })
        })
        .collect::<Vec<_>>();
        modes.insert(
            name.into(),
            json!({
                "closed": r.get::<Option<i64>, _>("closed").unwrap_or(0),
                "wins": r.get::<Option<i64>, _>("wins").unwrap_or(0),
                "sol_in": r.get::<Option<i64>, _>("sol_in").unwrap_or(0),
                "sol_out": r.get::<Option<i64>, _>("sol_out").unwrap_or(0),
                "open": open,
                "recent_closed": closed,
            }),
        );
    }
    let blocked = sqlx::query("SELECT price_usd, reserve_usd, price_1h, reserve_1h FROM blocked_buys WHERE paper = 1").fetch_all(&store.pool).await?;
    let mut changes = Vec::new();
    for b in &blocked {
        let (p0, r0, p1, r1): (Option<f64>, Option<f64>, Option<f64>, Option<f64>) =
            (b.get("price_usd"), b.get("reserve_usd"), b.get("price_1h"), b.get("reserve_1h"));
        if p1.is_none() {
            continue;
        }
        let (label, change) = classify(p0, r0, p1, r1);
        changes.push(if bad(label) && change.is_none() { -1.0 } else { change.unwrap_or(-1.0) });
    }
    modes.insert(
        "blocked".into(),
        json!({ "count": blocked.len(), "measured": changes.len(), "up": changes.iter().filter(|c| **c > 0.0).count(), "median_change": median(changes) }),
    );
    Ok(Value::Object(modes))
}

async fn registry(store: &Store) -> anyhow::Result<Value> {
    let r = sqlx::query("SELECT COUNT(*) AS batches, COALESCE(SUM(count), 0) AS verdicts, MAX(batch_index) AS last FROM batches")
        .fetch_one(&store.pool)
        .await?;
    let last = sqlx::query("SELECT tx_signature, cluster, committed_at FROM batches ORDER BY batch_index DESC LIMIT 1").fetch_optional(&store.pool).await?;
    Ok(json!({
        "batches": r.get::<i64, _>("batches"),
        "verdicts": r.get::<i64, _>("verdicts"),
        "last_tx": last.as_ref().and_then(|l| l.get::<Option<String>, _>("tx_signature")),
        "cluster": last.as_ref().and_then(|l| l.get::<Option<String>, _>("cluster")),
        "last_at": last.as_ref().and_then(|l| l.get::<Option<i64>, _>("committed_at")),
    }))
}

/// Signal lab: for each check, how often the tokens it flagged went bad within 24 h, against the
/// tokens it passed. Uses each token's first deep (full) verdict and only tokens that had at least
/// `AVOIDED_MIN_LIQ` of liquidity then, so empty pools don't count as easy rugs.
async fn signals(store: &Store, outcomes: &HashMap<(i64, String), Outcome>) -> anyhow::Result<Value> {
    let rows = sqlx::query(
        "SELECT id, checks_json FROM verdicts WHERE id IN (SELECT MIN(id) FROM verdicts WHERE stage = 'full' GROUP BY mint) AND reserve_usd >= ?",
    )
    .bind(AVOIDED_MIN_LIQ)
    .fetch_all(&store.pool)
    .await?;
    #[derive(Default)]
    struct Tally {
        label: String,
        flagged: usize,
        flagged_bad: usize,
        passed: usize,
        passed_bad: usize,
        flagged_moves: Vec<f64>,
        passed_moves: Vec<f64>,
    }
    let mut by: BTreeMap<String, Tally> = BTreeMap::new();
    let (mut tokens, mut tokens_bad) = (0usize, 0usize);
    for r in rows {
        let id: i64 = r.get("id");
        let os: Vec<&Outcome> =
            ["1h", "6h", "24h"].iter().filter_map(|h| outcomes.get(&(id, h.to_string()))).filter(|o| o.label != "unknown").collect();
        if os.is_empty() {
            continue;
        }
        let went_bad = os.iter().any(|o| bad(o.label));
        // Price move at 24 h: a check can protect against a slow bleed without predicting a rug.
        let moved = outcomes.get(&(id, "24h".to_string())).and_then(|o| o.change);
        tokens += 1;
        tokens_bad += went_bad as usize;
        let checks: Vec<Value> = serde_json::from_str(&r.get::<String, _>("checks_json")).unwrap_or_default();
        for c in checks {
            let (Some(cid), Some(status)) = (c["id"].as_str(), c["status"].as_str()) else { continue };
            let t = by.entry(cid.to_string()).or_default();
            if t.label.is_empty() {
                t.label = c["label"].as_str().unwrap_or(cid).to_string();
            }
            match status {
                "warn" | "fail" => {
                    t.flagged += 1;
                    t.flagged_bad += went_bad as usize;
                    t.flagged_moves.extend(moved);
                }
                "pass" => {
                    t.passed += 1;
                    t.passed_bad += went_bad as usize;
                    t.passed_moves.extend(moved);
                }
                _ => {}
            }
        }
    }
    let list: Vec<Value> = by
        .into_iter()
        .filter(|(_, t)| t.flagged + t.passed > 0)
        .map(|(id, t)| {
            json!({
                "id": id, "label": t.label, "flagged": t.flagged, "flagged_bad": t.flagged_bad, "passed": t.passed, "passed_bad": t.passed_bad,
                "flagged_move": median(t.flagged_moves), "passed_move": median(t.passed_moves),
            })
        })
        .collect();
    Ok(json!({ "tokens": tokens, "bad": tokens_bad, "min_liquidity": AVOIDED_MIN_LIQ, "checks": list }))
}

/// How much Vett has learned about wallets: recorded wallets and the rug-wallet memory.
async fn wallet_memory(store: &Store) -> anyhow::Result<Value> {
    let recorded: i64 = sqlx::query_scalar("SELECT COUNT(DISTINCT address) FROM verdict_wallets").fetch_one(&store.pool).await?;
    let tokens: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT v.mint) FROM verdict_wallets w JOIN verdicts v ON v.id = w.verdict_id",
    )
    .fetch_one(&store.pool)
    .await?;
    let rug = store.rug_wallets().await?;
    let mut top: Vec<(&String, &Vec<String>)> = rug.iter().collect();
    top.sort_by_key(|(_, r)| std::cmp::Reverse(r.len()));
    Ok(json!({
        "recorded": recorded,
        "tokens": tokens,
        "rug_wallets": rug.len(),
        "worst": top.into_iter().take(8).map(|(a, r)| json!({ "address": a, "rugs": r })).collect::<Vec<_>>(),
    }))
}
