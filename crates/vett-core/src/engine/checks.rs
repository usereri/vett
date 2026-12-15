//! Checks: pure functions from evidence + rules to results. Each result cites the
//! facts it used, so every verdict links back to its data. Missing data is
//! `Unknown`, never a pass or a zero.

use serde::Serialize;

use super::gather::Evidence;
use super::rules::Rules;
use crate::judgments::Verdict3;
use crate::solana::mint::{RiskLevel, extension_risk};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Pass,
    Warn,
    Fail,
    Unknown,
    Info,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckResult {
    pub id: String,
    pub label: String,
    pub status: Status,
    /// Score points (≤ 0).
    pub points: i32,
    /// A failed hard check drops the token whatever else is true.
    pub hard: bool,
    pub detail: String,
    /// Fact ids this result is based on.
    pub evidence: Vec<String>,
}

struct Ctx<'a> {
    ev: &'a Evidence,
    out: Vec<CheckResult>,
}

impl Ctx<'_> {
    fn ids(&self, keys: &[&str]) -> Vec<String> {
        keys.iter().filter_map(|k| self.ev.facts.get(k).map(|f| f.id.clone())).collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn push(&mut self, id: &str, label: &str, status: Status, points: i32, hard: bool, detail: impl Into<String>, keys: &[&str]) {
        let evidence = self.ids(keys);
        self.out.push(CheckResult {
            id: id.into(),
            label: label.into(),
            status,
            points: if matches!(status, Status::Pass | Status::Unknown | Status::Info) { 0 } else { points },
            hard: hard && status == Status::Fail,
            detail: detail.into(),
            evidence,
        });
    }
}

pub fn run_checks(ev: &Evidence, rules: &Rules) -> Vec<CheckResult> {
    let mut c = Ctx { ev, out: Vec::new() };
    authorities(&mut c, rules);
    extensions(&mut c);
    liquidity(&mut c, rules);
    lp_removal(&mut c);
    holders(&mut c, rules);
    dev_holding(&mut c, rules);
    activity(&mut c, rules);
    sellability(&mut c);
    wash(&mut c, rules);
    dust(&mut c, rules);
    early_cashout(&mut c);
    wallet_intel(&mut c);
    gt_score(&mut c, rules);
    token_age(&mut c, rules);
    pumpfun(&mut c, rules);
    nsfw(&mut c, rules);
    judgments(&mut c);
    launchpad(&mut c);
    c.out
}

/// Score: 100 plus all deductions, clamped to 0..=100.
pub fn score(checks: &[CheckResult]) -> i32 {
    (100 + checks.iter().map(|c| c.points).sum::<i32>()).clamp(0, 100)
}

fn authorities(c: &mut Ctx, rules: &Rules) {
    for (id, label, key_rpc, key_cg, points, required, what) in [
        (
            "mint_authority",
            "Mint authority (new supply)",
            "mint.mint_authority",
            "cg.mint_authority",
            -35,
            rules.require_mint_revoked,
            "create new tokens and dilute holders",
        ),
        (
            "freeze_authority",
            "Freeze authority (holder accounts)",
            "mint.freeze_authority",
            "cg.freeze_authority",
            -20,
            rules.require_freeze_revoked,
            "freeze any holder's tokens so they can't sell",
        ),
    ] {
        let onchain =
            c.ev.onchain
                .as_ref()
                .map(|m| if id == "mint_authority" { m.state.mint_authority.clone() } else { m.state.freeze_authority.clone() });
        let cg_flag =
            c.ev.info.as_ref().and_then(|i| if id == "mint_authority" { i.mint_authority.clone() } else { i.freeze_authority.clone() });
        match (onchain, cg_flag.as_deref()) {
            (Some(Some(auth)), cg) => {
                let note = if cg == Some("no") { " (CoinGecko reports it revoked; the chain says otherwise)" } else { "" };
                c.push(
                    id,
                    label,
                    Status::Fail,
                    points,
                    required,
                    format!("Still active: {} can {what}.{note}", short_addr(&auth)),
                    &[key_rpc],
                );
            }
            (Some(None), _) => c.push(id, label, Status::Pass, 0, false, format!("Revoked onchain: nobody can {what}."), &[key_rpc]),
            (None, Some("yes")) => {
                c.push(id, label, Status::Fail, points, required, format!("Still active (CoinGecko): someone can {what}."), &[key_cg])
            }
            (None, Some("no")) => c.push(
                id,
                label,
                Status::Pass,
                0,
                false,
                format!("Revoked (CoinGecko; onchain read unavailable): nobody can {what}."),
                &[key_cg],
            ),
            _ => c.push(id, label, Status::Unknown, 0, false, "Not readable yet.", &[key_cg]),
        }
    }
}

fn extensions(c: &mut Ctx) {
    let Some(m) = &c.ev.onchain else { return };
    for e in &m.state.extensions {
        if let Some(r) = extension_risk(&e.name) {
            let status = if r.level == RiskLevel::Fail { Status::Fail } else { Status::Warn };
            c.push(&format!("ext_{}", e.name), &format!("Token-2022: {}", e.name), status, r.points, true, r.detail, &["mint.extensions"]);
        }
    }
}

fn liquidity(c: &mut Ctx, rules: &Rules) {
    let k = &["pool.reserve_usd"];
    match c.ev.reserve_usd() {
        None => c.push("liquidity", "Pool liquidity", Status::Unknown, 0, false, "No liquidity figure for the pool.", k),
        Some(r) if r < rules.min_liquidity_usd => c.push(
            "liquidity",
            "Pool liquidity",
            Status::Fail,
            -15,
            true,
            format!("{} is below your {} minimum.", fmt_usd(r), fmt_usd(rules.min_liquidity_usd)),
            k,
        ),
        Some(r) if r < rules.min_liquidity_usd * 2.0 => c.push(
            "liquidity",
            "Pool liquidity",
            // Measured: no rug edge (0.97×) and no extra 24 h price drop, so a light penalty only.
            Status::Warn,
            -3,
            false,
            format!("{}: thin, a small sell moves the price.", fmt_usd(r)),
            k,
        ),
        Some(r) => c.push("liquidity", "Pool liquidity", Status::Pass, 0, false, format!("{}.", fmt_usd(r)), k),
    }
}

fn lp_removal(c: &mut Ctx) {
    let k = &["lp.removed_usd", "pool.reserve_usd"];
    if c.ev.lp_untracked {
        c.push(
            "lp_removal",
            "Liquidity removed",
            Status::Info,
            0,
            false,
            "CoinGecko doesn't track liquidity events for this DEX; follow-ups compare liquidity snapshots instead.",
            &[],
        );
        return;
    }
    let (Some(removed), Some(reserve)) = (c.ev.lp_removed_usd, c.ev.reserve_usd()) else {
        c.push("lp_removal", "Liquidity removed", Status::Unknown, 0, false, "No liquidity-event data.", k);
        return;
    };
    let share = if removed + reserve > 0.0 { removed / (removed + reserve) } else { 0.0 };
    let detail = format!("{} removed, {:.0}% of peak liquidity.", fmt_usd(removed), share * 100.0);
    match share {
        s if s > 0.5 => c.push("lp_removal", "Liquidity removed", Status::Fail, -30, true, detail, k),
        s if s > 0.2 => c.push("lp_removal", "Liquidity removed", Status::Warn, -10, false, detail, k),
        _ => c.push("lp_removal", "Liquidity removed", Status::Pass, 0, false, detail, k),
    }
}

fn holders(c: &mut Ctx, rules: &Rules) {
    let k = &["holders.top10_pct", "holders.program_owned_pct", "token.top10_pct_incl_pools"];
    let src = c.ev.top10_source.unwrap_or("");
    // CoinGecko's distribution counts the pool's own vault as a holder: on a fresh pool that alone
    // can be 90%+. It may warn, but only a vault-excluded figure can drop a token.
    let includes_pools = src.contains("includes pool vaults");
    match c.ev.top10_pct {
        None => c.push("top10", "Top-10 holders", Status::Unknown, 0, false, "Holder data not available yet.", k),
        Some(p) if includes_pools && p > rules.max_top10_pct * 0.8 => c.push(
            "top10",
            "Top-10 holders",
            Status::Warn,
            -5,
            false,
            format!("{p:.1}% of supply ({src}): the pool's own vault is counted, so the real figure is lower. Not judged until a vault-excluded figure is available."),
            k,
        ),
        Some(p) if p > rules.max_top10_pct => c.push(
            "top10",
            "Top-10 holders",
            Status::Fail,
            -15,
            true,
            format!("{p:.1}% of supply ({src}), above your {:.0}% limit.", rules.max_top10_pct),
            k,
        ),
        Some(p) if p > rules.max_top10_pct * 0.8 => {
            c.push("top10", "Top-10 holders", Status::Warn, -5, false, format!("{p:.1}% of supply ({src})."), k)
        }
        Some(p) => c.push("top10", "Top-10 holders", Status::Pass, 0, false, format!("{p:.1}% of supply ({src})."), k),
    }
}

fn dev_holding(c: &mut Ctx, rules: &Rules) {
    let k: &[&str] = if c.ev.dev_holding_source == Some("onchain") { &["dev.holding_pct_onchain"] } else { &["token.dev_holding_pct"] };
    let src = c.ev.dev_holding_source.unwrap_or("");
    match c.ev.dev_holding_pct {
        None => c.push("dev_holding", "Developer holding", Status::Unknown, 0, false, "Not readable yet.", k),
        Some(p) if p > rules.max_dev_holding_pct => c.push(
            "dev_holding",
            "Developer holding",
            Status::Fail,
            -15,
            true,
            format!("{p:.1}% of supply ({src}), above your {:.0}% limit.", rules.max_dev_holding_pct),
            k,
        ),
        Some(p) if p > rules.max_dev_holding_pct / 2.0 => {
            c.push("dev_holding", "Developer holding", Status::Warn, -5, false, format!("{p:.1}% of supply ({src})."), k)
        }
        Some(p) => c.push("dev_holding", "Developer holding", Status::Pass, 0, false, format!("{p:.1}% of supply ({src})."), k),
    }
}

fn activity(c: &mut Ctx, rules: &Rules) {
    let k = &["pool.tx_1h"];
    match c.ev.facts.value::<u64>("pool.tx_1h") {
        None => c.push("activity", "Trading activity", Status::Unknown, 0, false, "No transaction counts.", k),
        Some(n) if n < rules.min_tx_1h => c.push(
            "activity",
            "Trading activity",
            Status::Warn,
            -5,
            false,
            format!("{n} trades in the last hour (want {}).", rules.min_tx_1h),
            k,
        ),
        Some(n) => c.push("activity", "Trading activity", Status::Pass, 0, false, format!("{n} trades in the last hour."), k),
    }
}

fn sellability(c: &mut Ctx) {
    let k = &["trades.sell_by_non_dev", "trades.buys", "trades.sells"];
    match &c.ev.trade_stats {
        None => c.push("sellable", "Holders can sell", Status::Unknown, 0, false, "No trades fetched.", k),
        Some(s) if s.sell_by_non_dev => c.push(
            "sellable",
            "Holders can sell",
            Status::Pass,
            0,
            false,
            format!("{} sells by {} wallets in the sample.", s.sells, s.unique_sellers),
            k,
        ),
        Some(s) if s.buys >= 8 => c.push(
            "sellable",
            "Holders can sell",
            Status::Fail,
            -30,
            true,
            format!("{} buys and no sell by anyone but the developer: possible honeypot.", s.buys),
            k,
        ),
        Some(s) => {
            c.push("sellable", "Holders can sell", Status::Unknown, 0, false, format!("Only {} trades so far, no sells yet.", s.trades), k)
        }
    }
}

/// Only meaningful on young pools: on old pools, bots and aggregators dominate recent trades.
const WASH_MAX_POOL_AGE_MIN: i64 = 48 * 60;

fn wash(c: &mut Ctx, rules: &Rules) {
    let k = &["trades.top3_wallet_share_pct", "trades.unique_wallets"];
    if c.ev.facts.value::<i64>("pool.age_minutes").is_some_and(|a| a > WASH_MAX_POOL_AGE_MIN) {
        c.push(
            "wash",
            "Organic trading",
            Status::Info,
            0,
            false,
            "Pool is older than 48h; bot and aggregator flow dominates, so wallet concentration isn't judged.",
            k,
        );
        return;
    }
    match &c.ev.trade_stats {
        Some(s) if s.trades >= 10 => {
            let share = s.top3_wallet_share;
            let detail = format!("The 3 busiest wallets made {:.0}% of {} recent trades.", share * 100.0, s.trades);
            if share > rules.max_top3_wallet_trade_share + 0.25 {
                c.push("wash", "Organic trading", Status::Fail, -20, false, detail, k);
            } else if share > rules.max_top3_wallet_trade_share {
                c.push("wash", "Organic trading", Status::Warn, -10, false, detail, k);
            } else {
                c.push("wash", "Organic trading", Status::Pass, 0, false, detail, k);
            }
        }
        _ => c.push("wash", "Organic trading", Status::Unknown, 0, false, "Too few trades to judge.", k),
    }
}

/// Measured break: liquid tokens with 30%+ dust buys went bad about 62% of the time within 24 h,
/// against 38% below that (Signals tab, Dec 2026). Presets whose limit is at or under that
/// line (Strict) warn at half their limit instead.
const DUST_WARN_SHARE: f64 = 0.30;

fn dust_warn_at(rules: &Rules) -> f64 {
    if rules.max_dust_buy_share > DUST_WARN_SHARE { DUST_WARN_SHARE } else { rules.max_dust_buy_share / 2.0 }
}

/// Bots spray sub-$1 buys from many fresh wallets so the token looks busy and widely held.
fn dust(c: &mut Ctx, rules: &Rules) {
    const L: &str = "Real buyers";
    let k = &["trades.dust_buys", "trades.dust_buy_share_pct", "trades.buys"];
    match &c.ev.trade_stats {
        Some(s) if s.buys >= 20 => {
            let share = s.dust_buy_share;
            let detail = format!(
                "{} of {} recent buys ({:.0}%) were under $1: bot-sprayed buys that fake activity and holder count.",
                s.dust_buys,
                s.buys,
                share * 100.0
            );
            if share > rules.max_dust_buy_share {
                c.push("dust", L, Status::Fail, -30, true, format!("{detail} Your limit is {:.0}%.", rules.max_dust_buy_share * 100.0), k);
            } else if share > dust_warn_at(rules) {
                c.push("dust", L, Status::Warn, -20, false, detail, k);
            } else {
                c.push("dust", L, Status::Pass, 0, false, format!("{:.0}% of {} recent buys were under $1.", share * 100.0, s.buys), k);
            }
        }
        _ => c.push("dust", L, Status::Unknown, 0, false, "Too few buys to judge.", k),
    }
}

/// Warn when early holders sold at least this share of supply...
const EARLY_SOLD_PCT_SUPPLY: f64 = 10.0;
/// ...or took out at least this much USD relative to the pool's liquidity now.
const EARLY_SOLD_VS_LIQUIDITY_PCT: f64 = 50.0;
/// The liquidity comparison only counts once at least this much USD was taken out.
const EARLY_MIN_USD: f64 = 1_000.0;

/// Warning only, until the report card shows whether flagged alerts do worse.
fn early_cashout(c: &mut Ctx) {
    const L: &str = "Early holders cashed out";
    let k = &["early.wallets", "early.sold_usd", "early.sold_pct_supply", "early.sold_vs_liquidity_pct"];
    let Some(e) = &c.ev.early_selling else {
        return c.push("early_cashout", L, Status::Unknown, 0, false, "No top-trader data.", k);
    };
    let pct = c.ev.facts.value::<f64>("early.sold_pct_supply");
    let vs_liq = c.ev.facts.value::<f64>("early.sold_vs_liquidity_pct");
    if e.wallets == 0 {
        return c.push("early_cashout", L, Status::Pass, 0, false, "No top trader sold more than it bought on a DEX.", k);
    }
    // Against an almost empty pool any sale looks huge: compare only real money.
    let vs_liq = vs_liq.filter(|_| e.usd >= EARLY_MIN_USD);
    let pct_text = pct.map(|p| format!(", {p:.1}% of supply")).unwrap_or_default();
    let liq_text = vs_liq.map(|r| format!(" ({:.1}× the pool's liquidity)", r / 100.0)).unwrap_or_default();
    let detail = format!(
        "{} top trader{} sold tokens bought before the pool opened (bonding curve, allocation or transfer){pct_text}, for {}{liq_text}.",
        e.wallets,
        if e.wallets == 1 { "" } else { "s" },
        fmt_usd(e.usd)
    );
    if pct.is_some_and(|p| p >= EARLY_SOLD_PCT_SUPPLY) || vs_liq.is_some_and(|r| r >= EARLY_SOLD_VS_LIQUIDITY_PCT) {
        c.push("early_cashout", L, Status::Warn, -10, false, detail, k);
    } else {
        c.push("early_cashout", L, Status::Pass, 0, false, detail, k);
    }
}

/// Look-alike wallets with at least this much history are a sniper farm rather than a bundle.
const SNIPER_FARM_MIN_TOKENS: u64 = 500;
/// Fresh wallets holding at least this share of supply (percent) are flagged.
const FRESH_SUPPLY_PCT: f64 = 10.0;

/// Wallet-history signals. Warnings only, until the report's signal table shows they predict rugs.
fn wallet_intel(c: &mut Ctx) {
    use super::wallets::{CLUSTER_MIN_WALLETS, FRESH_MAX_TOKENS};
    let Some(w) = &c.ev.wallets else {
        for (id, l) in [("fresh_holders", "Fresh-wallet holders"), ("lookalike_holders", "Look-alike holders"), ("rug_wallets", "Wallets seen in rugs")] {
            c.push(id, l, Status::Unknown, 0, false, "No wallet data.", &[]);
        }
        return;
    };
    let profiled = w.profiled.iter().filter(|p| p.tokens_traded.is_some()).count();

    const F: &str = "Fresh-wallet holders";
    let kf = &["wallets.fresh", "wallets.fresh_pct", "wallets.profiled"];
    if profiled == 0 {
        c.push("fresh_holders", F, Status::Unknown, 0, false, "No large holders to profile.", kf);
    } else if w.fresh_pct >= FRESH_SUPPLY_PCT {
        c.push(
            "fresh_holders",
            F,
            Status::Warn,
            -10,
            false,
            format!(
                "{} of the {profiled} largest holders {} traded {FRESH_MAX_TOKENS} tokens or fewer, ever, and {} {:.1}% of supply: usually a team or bundle allocation split across new wallets.",
                w.fresh,
                if w.fresh == 1 { "has" } else { "have" },
                if w.fresh == 1 { "holds" } else { "hold" },
                w.fresh_pct
            ),
            kf,
        );
    } else {
        c.push(
            "fresh_holders",
            F,
            Status::Pass,
            0,
            false,
            format!("{} of the {profiled} largest holders are fresh wallets ({:.1}% of supply).", w.fresh, w.fresh_pct),
            kf,
        );
    }

    const C: &str = "Look-alike holders";
    let kc = &["wallets.cluster_size", "wallets.profiled"];
    match w.cluster {
        Some((n, lo, hi)) if n >= CLUSTER_MIN_WALLETS => c.push(
            "lookalike_holders",
            C,
            Status::Warn,
            -8,
            false,
            if lo >= SNIPER_FARM_MIN_TOKENS {
                format!("{n} large holders have each traded {lo}–{hi} tokens: one sniper operation running many wallets, ready to sell together.")
            } else {
                format!("{n} large holders have each traded {lo}–{hi} tokens: wallets that look created and run together.")
            },
            kc,
        ),
        _ if profiled == 0 => c.push("lookalike_holders", C, Status::Unknown, 0, false, "No large holders to profile.", kc),
        _ => c.push("lookalike_holders", C, Status::Pass, 0, false, "Large holders have unrelated trading histories.", kc),
    }

    const R: &str = "Wallets seen in rugs";
    let kr = &["wallets.repeat"];
    if !w.memory_checked {
        c.push("rug_wallets", R, Status::Unknown, 0, false, "Wallet memory not loaded (one-off check).", kr);
    } else if w.repeat.is_empty() {
        c.push("rug_wallets", R, Status::Pass, 0, false, "No holder or top trader is in Vett's memory of rug wallets.", kr);
    } else {
        let mut tokens: Vec<&str> = w.repeat.iter().flat_map(|r| r.rugged.iter().map(String::as_str)).collect();
        tokens.sort_unstable();
        tokens.dedup();
        let shown = tokens.iter().take(4).copied().collect::<Vec<_>>().join(", ");
        let more = if tokens.len() > 4 { format!(" and {} more", tokens.len() - 4) } else { String::new() };
        c.push(
            "rug_wallets",
            R,
            Status::Warn,
            -12,
            false,
            format!(
                "{} wallet{} here profited early on tokens Vett later saw rugged: {shown}{more}.",
                w.repeat.len(),
                if w.repeat.len() == 1 { "" } else { "s" }
            ),
            kr,
        );
    }
}

fn gt_score(c: &mut Ctx, rules: &Rules) {
    const L: &str = "GeckoTerminal trust score";
    const WHAT: &str = "GeckoTerminal's 0-100 rating of the pool, its trading, holders and token info";
    let k = &["token.gt_score"];
    match c.ev.info.as_ref().and_then(|i| i.gt_score) {
        None => c.push("gt_score", L, Status::Unknown, 0, false, format!("Not rated yet (common for new tokens). It's {WHAT}."), k),
        // Measured: liquid tokens rated below the threshold went bad less often than those above
        // (47% vs 71%) and rose more in the first hour, so a low rating costs no points unless
        // the rules make it a hard filter.
        Some(s) if s < rules.min_gt_score && rules.gt_score_hard => c.push(
            "gt_score",
            L,
            Status::Fail,
            -5,
            true,
            format!("{s:.0}/100, below your {:.0}. It's {WHAT}.", rules.min_gt_score),
            k,
        ),
        Some(s) if s < rules.min_gt_score => c.push(
            "gt_score",
            L,
            Status::Info,
            0,
            false,
            format!("{s:.0}/100, below {:.0}. Not scored: low-rated new tokens haven't done worse in Vett's data. It's {WHAT}.", rules.min_gt_score),
            k,
        ),
        Some(s) => c.push("gt_score", L, Status::Pass, 0, false, format!("{s:.0}/100."), k),
    }
}

/// Tokens younger than the rules' minimum age are dropped: early pools are where most rugs happen.
fn token_age(c: &mut Ctx, rules: &Rules) {
    let k = &["pool.age_minutes"];
    if let Some(age) = c.ev.facts.value::<i64>("pool.age_minutes") {
        let min = rules.min_age_minutes as i64;
        if age < min {
            c.push("age", "Pool age", Status::Fail, -10, true, format!("{} old; your rules wait until {}.", age_text(age), age_text(min)), k);
        } else {
            c.push("age", "Pool age", Status::Pass, 0, false, format!("{} old.", age_text(age)), k);
        }
    }
}

/// pump.fun launch: mint suffix, launchpad category, or a pump.fun / PumpSwap pool.
pub fn is_pumpfun(ev: &Evidence) -> bool {
    ev.mint.ends_with("pump")
        || ev.info.as_ref().is_some_and(|i| {
            i.gt_category_ids.iter().any(|c| c == "pump-fun") || i.categories.iter().any(|c| c.eq_ignore_ascii_case("pump fun"))
        })
        || matches!(ev.dex.as_deref(), Some("pump-fun" | "pumpswap"))
}

fn pumpfun(c: &mut Ctx, rules: &Rules) {
    if rules.block_pumpfun && is_pumpfun(c.ev) {
        c.push("pumpfun", "pump.fun launch", Status::Fail, 0, true, "Launched on pump.fun, which you filter out.", &["pool.dex"]);
    }
}

pub fn fmt_usd(v: f64) -> String {
    if v >= 1e6 {
        format!("${:.1}M", v / 1e6)
    } else if v >= 1e3 {
        format!("${:.1}k", v / 1e3)
    } else {
        format!("${v:.0}")
    }
}

pub fn age_text(min: i64) -> String {
    if min < 120 {
        format!("{min} min")
    } else if min < 48 * 60 {
        format!("{} h", min / 60)
    } else {
        format!("{} days", min / 1440)
    }
}

fn short_addr(a: &str) -> String {
    if a.len() > 12 { format!("{}…{}", &a[..4], &a[a.len() - 4..]) } else { a.to_string() }
}

fn nsfw(c: &mut Ctx, rules: &Rules) {
    if c.ev.info.as_ref().is_some_and(|i| i.is_nsfw) {
        let status = if rules.block_nsfw { Status::Fail } else { Status::Info };
        c.push("nsfw", "NSFW name", status, 0, true, "CoinGecko flags the name or symbol as NSFW.", &["token.is_nsfw"]);
    }
}

fn judgments(c: &mut Ctx) {
    let Some(j) = &c.ev.judgments else {
        c.push("jev", "Language checks", Status::Unknown, 0, false, "No description or links to judge.", &[]);
        return;
    };
    let rows = [
        ("scam_language", "Scam-style wording", j.scam_language(), "jev.scam_language", -25, "Promises profits or urges fast buying."),
        (
            "impersonation",
            "Impersonation",
            j.impersonation(),
            "jev.impersonation",
            -25,
            "Poses as an established brand's or person's official token.",
        ),
    ];
    for (id, label, v, key, pts, yes_detail) in rows {
        // Impersonation is one of the few checks with a measured edge (1.16× rug rate).
        let unsettled = if id == "impersonation" { -10 } else { -5 };
        match v {
            Verdict3::Yes => c.push(id, label, Status::Fail, pts, false, yes_detail, &[key]),
            Verdict3::Unsettled => c.push(id, label, Status::Warn, unsettled, false, "Unclear from the text.", &[key]),
            Verdict3::No => c.push(id, label, Status::Pass, 0, false, "No.", &[key]),
            Verdict3::Unknown => c.push(id, label, Status::Unknown, 0, false, "Not judged.", &[key]),
        }
    }
    match j.own_project_links() {
        Verdict3::Yes => c.push(
            "own_links",
            "Project's own links",
            Status::Pass,
            0,
            false,
            "Links point to the project's own pages.",
            &["jev.own_project_links"],
        ),
        // Measured: no difference in outcomes with or without own links, so informational only.
        Verdict3::No => c.push(
            "own_links",
            "Project's own links",
            Status::Info,
            0,
            false,
            "No links of its own (or only someone else's post).",
            &["jev.own_project_links"],
        ),
        _ => c.push("own_links", "Project's own links", Status::Info, 0, false, "Unclear.", &["jev.own_project_links"]),
    }
}

fn launchpad(c: &mut Ctx) {
    if let Some(graduated) = c.ev.facts.value::<bool>("token.launchpad_graduated") {
        let detail = if graduated { "Graduated from its launchpad to a DEX pool." } else { "Still on its launchpad bonding curve." };
        c.push("launchpad", "Launchpad", Status::Info, 0, false, detail, &["token.launchpad_graduated"]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::rules::Preset;
    use crate::facts::{Source, SourceKind, Unit};

    fn ev(mint: &str, age_min: i64) -> Evidence {
        let mut e = Evidence::new(mint);
        e.facts.add("pool.age_minutes", age_min, Source::new(SourceKind::Coingecko, "t", "u"), Some(Unit::Count));
        e
    }

    #[test]
    fn top10_including_pool_vaults_never_drops() {
        let mut e = Evidence::new("M");
        e.top10_pct = Some(97.0);
        e.top10_source = Some("coingecko distribution (includes pool vaults)");
        let r = Rules::preset(crate::engine::Preset::Strict);
        let c = run_checks(&e, &r).into_iter().find(|c| c.id == "top10").unwrap();
        assert_eq!(c.status, Status::Warn);
        assert!(!c.hard);
        e.top10_source = Some("onchain largest accounts, program-owned excluded");
        assert!(run_checks(&e, &r).iter().any(|c| c.id == "top10" && c.hard));
    }

    #[test]
    fn presets_wait_longer_as_they_get_stricter() {
        let age = |min, p| run_checks(&ev("Mint1111", min), &Rules::preset(p)).into_iter().find(|c| c.id == "age").unwrap();
        // A 2-hour-old token: old enough for Degen only.
        assert_eq!(age(120, Preset::Degen).status, Status::Pass);
        assert!(age(120, Preset::Balanced).hard);
        // A 1-day-old token: Balanced yes, Strict waits for 3 days.
        assert_eq!(age(24 * 60, Preset::Balanced).status, Status::Pass);
        let strict = age(24 * 60, Preset::Strict);
        assert!(strict.hard && strict.detail.contains("3 days"), "{}", strict.detail);
        assert_eq!(age(4 * 24 * 60, Preset::Strict).status, Status::Pass);
    }

    #[test]
    fn pumpfun_filter_is_opt_in() {
        let e = ev("8J69rbLTzWWgUJziFY8jeu5tDwEPBwUz4pKBMr5rpump", 600);
        let mut r = Rules::preset(Preset::Balanced);
        assert!(!run_checks(&e, &r).iter().any(|c| c.id == "pumpfun"));
        r.block_pumpfun = true;
        assert!(run_checks(&e, &r).iter().any(|c| c.id == "pumpfun" && c.hard));
    }

    #[test]
    fn dust_warns_at_the_measured_break() {
        let mut r = Rules::preset(Preset::Degen);
        r.max_dust_buy_share = 0.6;
        assert_eq!(dust_warn_at(&r), 0.30);
        // Every preset's limit is under the break now, so they warn at half their limit.
        assert_eq!(dust_warn_at(&Rules::preset(Preset::Balanced)), 0.125);
        assert_eq!(dust_warn_at(&Rules::preset(Preset::Strict)), 0.10);
    }

    #[test]
    fn usd_formatting() {
        assert_eq!(fmt_usd(1_721_876.0), "$1.7M");
        assert_eq!(fmt_usd(28_308.0), "$28.3k");
        assert_eq!(fmt_usd(284.0), "$284");
    }
}
