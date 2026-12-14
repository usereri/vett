//! Solana Actions (Blinks): a shareable verdict card with **guarded buy** buttons.
//!
//! - `GET /api/actions/vett?mint=` vets the token (Balanced rules) and returns the card. Buttons
//!   are live only for BUY-ELIGIBLE tokens; otherwise the card is disabled with the reason.
//! - `POST /api/actions/vett?mint=&amount=` re-checks the verdict, gets a Jupiter quote, runs the
//!   price guard, and only then returns an unsigned swap for the viewer's wallet to sign.
//! - `GET /actions.json` maps the paths for Blink clients; `GET /icon.png` is the card icon.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use vett_core::autopilot::GuardLimits;
use vett_core::engine::{Action, Engine, Rules, Status, VetOpts, Vetting};
use vett_core::jupiter::Jupiter;

use crate::autopilot::{LAMPORTS_PER_SOL, guarded_quote, sol};

const ICON: &[u8] = include_bytes!("../../../assets/bot/avatar.png");
const PATH: &str = "/api/actions/vett";
const MIN_SOL: f64 = 0.001;
const MAX_SOL: f64 = 5.0;
/// A verdict is reused this long, so a card being viewed many times costs one vetting.
const CACHE_TTL: Duration = Duration::from_secs(120);

pub struct BlinkCtx {
    pub engine: Engine,
    pub jup: Jupiter,
    pub guard: GuardLimits,
    /// Public base URL (e.g. https://vett.example.com); otherwise taken from the Host header.
    pub public_url: Option<String>,
    cache: Mutex<HashMap<String, (Instant, Arc<Vetting>)>>,
}

impl BlinkCtx {
    pub fn new(engine: Engine) -> Self {
        let public_url = std::env::var("VETT_PUBLIC_URL").ok().map(|u| u.trim().trim_end_matches('/').to_string()).filter(|u| !u.is_empty());
        Self { engine, jup: Jupiter::from_env(), guard: GuardLimits::default(), public_url, cache: Mutex::new(HashMap::new()) }
    }

    async fn vet(&self, mint: &str) -> Result<Arc<Vetting>, ApiError> {
        if let Some((at, v)) = self.cache.lock().await.get(mint)
            && at.elapsed() < CACHE_TTL
        {
            return Ok(v.clone());
        }
        let v = self
            .engine
            .vet(mint, None, &Rules::default(), VetOpts { early_exit: true })
            .await
            .map_err(|e| ApiError(StatusCode::BAD_GATEWAY, format!("Couldn't vet this token: {e}")))?;
        let v = Arc::new(v);
        let mut c = self.cache.lock().await;
        c.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
        c.insert(mint.to_string(), (Instant::now(), v.clone()));
        Ok(v)
    }

    fn base(&self, headers: &HeaderMap) -> String {
        if let Some(u) = &self.public_url {
            return u.clone();
        }
        let host = headers.get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("localhost");
        format!("http://{host}")
    }
}

/// Link that opens a token's Blink on dial.to (needs a public HTTPS `VETT_PUBLIC_URL`).
pub fn dial_to_link(public_url: &str, mint: &str) -> String {
    let action = format!("solana-action:{public_url}{PATH}?mint={mint}");
    format!("https://dial.to/?{}", serde_urlencoded::to_string([("action", action)]).unwrap_or_default())
}

pub fn router(ctx: Arc<BlinkCtx>) -> Router {
    Router::new()
        .route("/actions.json", get(actions_json).options(actions_json))
        .route(PATH, get(get_action).post(post_action).options(options))
        .route("/icon.png", get(|| async { ([(header::CONTENT_TYPE, "image/png")], ICON) }))
        .layer(middleware::from_fn(action_headers))
        .with_state(ctx)
}

/// Serves Blinks plus the report page (`/`) from the same address.
pub async fn serve(addr: &str, ctx: Arc<BlinkCtx>, store: crate::store::Store) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    println!(
        "Report page: http://{addr}/ · Blinks: http://{addr}{PATH}?mint=<mint>{}",
        ctx.public_url.as_deref().map(|u| format!(" (public: {u})")).unwrap_or_default()
    );
    axum::serve(listener, router(ctx).merge(crate::web::router(store))).await?;
    Ok(())
}

/// CORS and Action headers on every response (the spec requires them on GET, POST and OPTIONS).
async fn action_headers(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert("access-control-allow-origin", HeaderValue::from_static("*"));
    h.insert("access-control-allow-methods", HeaderValue::from_static("GET,POST,PUT,OPTIONS"));
    h.insert(
        "access-control-allow-headers",
        HeaderValue::from_static("Content-Type, Authorization, Content-Encoding, Accept-Encoding"),
    );
    h.insert("access-control-expose-headers", HeaderValue::from_static("X-Action-Version, X-Blockchain-Ids"));
    h.insert("x-action-version", HeaderValue::from_static("2.4"));
    h.insert("x-blockchain-ids", HeaderValue::from_static("solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp"));
    res
}

struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "message": self.1 }))).into_response()
    }
}

async fn actions_json() -> Json<Value> {
    Json(json!({ "rules": [{ "pathPattern": "/api/actions/**", "apiPath": "/api/actions/**" }] }))
}

/// CORS preflight: the headers come from `action_headers`.
async fn options() -> StatusCode {
    StatusCode::OK
}

#[derive(Deserialize)]
struct Params {
    mint: Option<String>,
    amount: Option<String>,
}

fn mint_param(p: &Params) -> Result<String, ApiError> {
    let m = p.mint.as_deref().map(str::trim).unwrap_or_default();
    m.parse::<solana_sdk::pubkey::Pubkey>()
        .map(|_| m.to_string())
        .map_err(|_| ApiError(StatusCode::BAD_REQUEST, "Add ?mint=<token mint address>".into()))
}

async fn get_action(State(ctx): State<Arc<BlinkCtx>>, headers: HeaderMap, Query(p): Query<Params>) -> Result<Json<Value>, ApiError> {
    let mint = mint_param(&p)?;
    let v = ctx.vet(&mint).await?;
    Ok(Json(card(&v, &ctx.base(&headers), &ctx.guard)))
}

/// The card JSON (ActionGetResponse).
fn card(v: &Vetting, base: &str, guard: &GuardLimits) -> Value {
    let sym = v.symbol.as_deref().unwrap_or("?");
    let action = match v.decision.action {
        Action::Buy => "BUY-ELIGIBLE",
        Action::Watch => "WATCH",
        Action::Skip => "SKIP",
    };
    let f = &v.facts;
    let liq = f.value::<Option<f64>>("pool.reserve_usd").flatten().map(|r| format!("liquidity ${r:.0}")).unwrap_or_default();
    let top10 = f.value::<f64>("holders.top10_pct").map(|p| format!("top-10 {p:.0}%")).unwrap_or_default();
    let age = f.value::<i64>("pool.age_minutes").map(|a| format!("{a} min old")).unwrap_or_default();
    let numbers: Vec<String> = [liq, top10, age].into_iter().filter(|s| !s.is_empty()).collect();
    let concerns: Vec<String> = v
        .checks
        .iter()
        .filter(|c| matches!(c.status, Status::Fail | Status::Warn))
        .take(3)
        .map(|c| format!("{} {}: {}", if c.status == Status::Fail { "✗" } else { "!" }, c.label, c.detail))
        .collect();
    let mut description = format!("{}.", numbers.join(" · "));
    if !concerns.is_empty() {
        description.push_str(&format!(" {}", concerns.join(" ")));
    }
    description.push_str(&format!(
        " Guarded: the swap is built only if Jupiter's quote is within {:.0}% of CoinGecko's onchain price and price impact is under {:.0}%. Not financial advice.",
        guard.max_deviation * 100.0,
        guard.max_price_impact * 100.0
    ));
    let href = |amount: &str| format!("{PATH}?mint={}&amount={amount}", v.mint);
    let mut out = json!({
        "type": "action",
        "icon": format!("{base}/icon.png"),
        "title": format!("{sym}: {action} · score {}/100 (Vett)", v.score),
        "description": description,
        "label": "Guarded buy",
        "links": { "actions": [
            { "type": "transaction", "label": "Buy 0.1 SOL", "href": href("0.1") },
            { "type": "transaction", "label": "Buy 0.5 SOL", "href": href("0.5") },
            { "type": "transaction", "label": "Buy", "href": href("{amount}"),
              "parameters": [{ "name": "amount", "label": "SOL amount", "type": "number", "required": true, "min": MIN_SOL, "max": MAX_SOL }] },
        ]},
    });
    if v.decision.action != Action::Buy {
        out["disabled"] = json!(true);
        let why = v.decision.reasons.first().cloned().unwrap_or_else(|| "Not buy-eligible".into());
        out["error"] = json!({ "message": format!("Vett says {action}: {why}") });
    }
    out
}

#[derive(Deserialize)]
struct PostBody {
    account: String,
}

async fn post_action(State(ctx): State<Arc<BlinkCtx>>, Query(p): Query<Params>, Json(body): Json<PostBody>) -> Result<Json<Value>, ApiError> {
    let mint = mint_param(&p)?;
    if body.account.parse::<solana_sdk::pubkey::Pubkey>().is_err() {
        return Err(ApiError(StatusCode::BAD_REQUEST, "Invalid account".into()));
    }
    let amount: f64 = p.amount.as_deref().unwrap_or("0.1").trim().parse().map_err(|_| ApiError(StatusCode::BAD_REQUEST, "Amount must be a number of SOL".into()))?;
    if !(MIN_SOL..=MAX_SOL).contains(&amount) {
        return Err(ApiError(StatusCode::BAD_REQUEST, format!("Amount must be between {MIN_SOL} and {MAX_SOL} SOL")));
    }
    let v = ctx.vet(&mint).await?;
    if v.decision.action != Action::Buy {
        let why = v.decision.reasons.first().cloned().unwrap_or_default();
        return Err(ApiError(StatusCode::FORBIDDEN, format!("Vett no longer rates this token buy-eligible: {why}")));
    }
    let decimals = v.facts.value::<u8>("mint.decimals").ok_or_else(|| ApiError(StatusCode::BAD_GATEWAY, "Token decimals unknown".into()))?;
    let lamports = (amount * LAMPORTS_PER_SOL as f64).round() as u64;
    let (quote, guard, _) = guarded_quote(&ctx.jup, &ctx.engine.cg, &mint, v.pool_address.as_deref(), lamports, decimals, &ctx.guard)
        .await
        .map_err(|e| ApiError(StatusCode::BAD_GATEWAY, e.to_string()))?;
    if !guard.ok {
        return Err(ApiError(StatusCode::UNPROCESSABLE_ENTITY, format!("Blocked by the price guard: {}", guard.reasons.join("; "))));
    }
    let swap = ctx
        .jup
        .swap_transaction(&quote, &body.account)
        .await
        .map_err(|e| ApiError(StatusCode::BAD_GATEWAY, format!("Jupiter: {e}")))?;
    Ok(Json(json!({
        "type": "transaction",
        "transaction": swap.swap_transaction,
        "message": format!(
            "Guarded buy of {} for {} SOL: quote {:+.1}% vs CoinGecko, price impact {:.1}%. Vett verdict: BUY-ELIGIBLE, score {}.",
            v.symbol.as_deref().unwrap_or("?"),
            sol(lamports),
            guard.deviation * 100.0,
            guard.price_impact * 100.0,
            v.score
        ),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dial_to_link_encodes_the_action_url() {
        let l = dial_to_link("https://vett.example", "MINT");
        assert_eq!(l, "https://dial.to/?action=solana-action%3Ahttps%3A%2F%2Fvett.example%2Fapi%2Factions%2Fvett%3Fmint%3DMINT");
    }
}
