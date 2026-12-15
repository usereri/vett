//! Evidence gathering: CoinGecko + Solana RPC + Jev, every value recorded as a Fact.

use super::early::{EarlySelling, early_selling};
use super::trades::{TradeStats, analyze};
use super::wallets::{self, HolderWallet, RepeatHit, WalletBook, WalletIntel, WalletSeen};
use crate::coingecko::types::{
    LiquidityEventAttributes, LiquidityKind, PoolAttributes, TokenInfoAttributes, TopHolder, TopTrader, TradeAttributes, json_num, num,
};
use crate::coingecko::{CgResponse, CoinGecko};
use crate::facts::{FactSet, Source, SourceKind, Unit, links};
use crate::jev::Jev;
use crate::judgments::{TokenJudgments, TokenProfileState, token_questions};
use crate::solana::{MintInspection, SolanaRpc, holders, inspect_mint};

pub const NETWORK: &str = "solana";

/// Owners that hold pool liquidity rather than a person's tokens.
const POOL_AUTHORITIES: &[&str] = &[
    "5Q544fKrFoe6tsEbD7S8EmxGTJYAKtTVhAW5Q5pge4j1", // Raydium AMM v4 authority
    "GpMZbSM2GgvTKHJirzeGfMFoaZ8UR2X7F4v8vHTvxFbL", // Raydium CPMM authority
    "WLHv2UAZm6z4KyaaELi5pjdbJh6RESMva1Rnn8pJVVh",  // Meteora DLMM / pools vault authority (best effort)
];

/// Everything known about one token. `None` means "not fetched or unavailable", never zero.
#[derive(Debug, Default)]
pub struct Evidence {
    pub mint: String,
    pub info: Option<TokenInfoAttributes>,
    pub pool_address: Option<String>,
    pub dex: Option<String>,
    pub pool: Option<PoolAttributes>,
    pub trades: Option<Vec<TradeAttributes>>,
    pub trade_stats: Option<TradeStats>,
    pub liquidity_events: Option<Vec<LiquidityEventAttributes>>,
    pub lp_removed_usd: Option<f64>,
    /// CoinGecko doesn't track liquidity events for this DEX (e.g. Raydium AMM v4).
    pub lp_untracked: bool,
    pub top_holders: Option<Vec<TopHolder>>,
    /// Tokens top traders sold beyond their DEX buys (Analyst+).
    pub early_selling: Option<EarlySelling>,
    pub top_traders: Option<Vec<TopTrader>>,
    /// Largest token accounts' owners read onchain (when CoinGecko has no holder list yet).
    pub onchain_owners: Option<Vec<holders::OwnerShare>>,
    /// Large holders' trading histories and Vett's memory of rug wallets.
    pub wallets: Option<WalletIntel>,
    /// Top-10 share excluding pool vaults, from top holders (preferred) or CoinGecko distribution.
    pub top10_pct: Option<f64>,
    pub top10_source: Option<&'static str>,
    pub onchain: Option<MintInspection>,
    /// Developer's share of supply read onchain (preferred over CoinGecko's figure).
    pub dev_holding_pct: Option<f64>,
    pub dev_holding_source: Option<&'static str>,
    pub judgments: Option<TokenJudgments>,
    pub facts: FactSet,
    pub errors: Vec<String>,
}

fn cg_source<T>(label: &str, url: String, r: &CgResponse<T>) -> Source {
    Source::new(SourceKind::Coingecko, label, url).endpoint(r.endpoint.clone()).fetched_at(r.fetched_at.clone())
}

impl Evidence {
    pub fn new(mint: &str) -> Self {
        Self { mint: mint.to_string(), ..Default::default() }
    }

    pub fn symbol(&self) -> Option<&str> {
        self.info.as_ref().and_then(|i| i.symbol.as_deref())
    }

    pub fn reserve_usd(&self) -> Option<f64> {
        self.pool.as_ref().and_then(|p| num(p.reserve_in_usd.as_ref()))
    }

    pub fn developer(&self) -> Option<&str> {
        self.info.as_ref().and_then(|i| i.developer_address.as_deref())
    }

    /// Stage 1a: token info (security flags, holders distribution, dev holding, socials).
    pub async fn load_info(&mut self, cg: &CoinGecko) {
        match cg.token_info(NETWORK, &self.mint).await {
            Ok(r) => {
                let a = r.body.data.attributes.clone();
                let src = cg_source("GeckoTerminal token info", links::gt_token(NETWORK, &self.mint), &r);
                let f = &mut self.facts;
                f.add("token.name", &a.name, src.clone(), Some(Unit::Text));
                f.add("token.symbol", &a.symbol, src.clone(), Some(Unit::Text));
                f.add("cg.mint_authority", &a.mint_authority, src.clone(), Some(Unit::Text));
                f.add("cg.freeze_authority", &a.freeze_authority, src.clone(), Some(Unit::Text));
                f.add("token.gt_score", a.gt_score, src.clone(), Some(Unit::Score));
                f.add("token.holders_count", a.holders.as_ref().and_then(|h| h.count), src.clone(), Some(Unit::Count));
                f.add("token.dev_holding_pct", num(a.developer_holding_percentage.as_ref()), src.clone(), Some(Unit::Pct));
                // CoinGecko's dev holding is unreliable until holders are indexed (fresh tokens report 100%).
                if a.holders.as_ref().and_then(|h| h.count).is_some() {
                    self.dev_holding_pct = num(a.developer_holding_percentage.as_ref());
                    self.dev_holding_source = Some("coingecko");
                }
                f.add("token.is_nsfw", a.is_nsfw, src.clone(), Some(Unit::Bool));
                f.add("token.has_socials", a.has_socials(), src.clone(), Some(Unit::Bool));
                f.add("token.gt_verified", a.gt_verified, src.clone(), Some(Unit::Bool));
                if let Some(l) = &a.launchpad_details {
                    f.add("token.launchpad_graduated", l.completed, src.clone(), Some(Unit::Bool));
                }
                if let Some(t10) = a.holders.as_ref().and_then(|h| h.top10_pct()) {
                    f.add("token.top10_pct_incl_pools", t10, src, Some(Unit::Pct));
                    if self.top10_pct.is_none() {
                        self.top10_pct = Some(t10);
                        self.top10_source = Some("coingecko distribution (includes pool vaults)");
                    }
                }
                self.info = Some(a);
            }
            Err(e) => self.errors.push(format!("token info: {e}")),
        }
    }

    /// Stage 1b: the pool to judge (given by the scout, else the deepest pool).
    pub async fn load_pool(&mut self, cg: &CoinGecko, pool: Option<&str>) {
        let picked: Result<(PoolAttributes, Option<String>, String, String), String> = match pool {
            Some(addr) => cg
                .pool(NETWORK, addr)
                .await
                .map(|r| {
                    let dex = r.body.data.rel_id("dex").map(str::to_string);
                    (r.body.data.attributes.clone(), dex, r.endpoint, r.fetched_at)
                })
                .map_err(|e| e.to_string()),
            None => match cg.token_pools(NETWORK, &self.mint).await {
                Ok(r) => r
                    .body
                    .data
                    .iter()
                    .max_by(|a, b| {
                        let ra = num(a.attributes.reserve_in_usd.as_ref()).unwrap_or(0.0);
                        let rb = num(b.attributes.reserve_in_usd.as_ref()).unwrap_or(0.0);
                        ra.total_cmp(&rb)
                    })
                    .map(|p| (p.attributes.clone(), p.rel_id("dex").map(str::to_string), r.endpoint.clone(), r.fetched_at.clone()))
                    .ok_or_else(|| "no pool found for this token".to_string()),
                Err(e) => Err(e.to_string()),
            },
        };
        match picked {
            Ok((p, dex, endpoint, fetched_at)) => {
                let src = Source::new(SourceKind::Coingecko, "GeckoTerminal pool", links::gt_pool(NETWORK, &p.address))
                    .endpoint(endpoint)
                    .fetched_at(fetched_at);
                let f = &mut self.facts;
                f.add("pool.address", &p.address, src.clone(), Some(Unit::Address));
                f.add("pool.dex", &dex, src.clone(), Some(Unit::Text));
                f.add("pool.reserve_usd", num(p.reserve_in_usd.as_ref()), src.clone(), Some(Unit::Usd));
                f.add("pool.fdv_usd", num(p.fdv_usd.as_ref()), src.clone(), Some(Unit::Usd));
                f.add("pool.price_usd", num(p.base_token_price_usd.as_ref()), src.clone(), Some(Unit::Usd));
                f.add("pool.created_at", &p.pool_created_at, src.clone(), Some(Unit::Text));
                if let Some(age) = p.pool_created_at.as_deref().and_then(age_minutes) {
                    f.add("pool.age_minutes", age, src.clone(), Some(Unit::Count));
                }
                let h1 = p.transactions.h1.clone().unwrap_or_default();
                f.add("pool.tx_1h", h1.buys + h1.sells, src.clone(), Some(Unit::Count));
                f.add("pool.buys_1h", h1.buys, src.clone(), Some(Unit::Count));
                f.add("pool.sells_1h", h1.sells, src.clone(), Some(Unit::Count));
                f.add("pool.volume_24h_usd", num(p.volume_usd.h24.as_ref()), src.clone(), Some(Unit::Usd));
                f.add("pool.price_change_1h_pct", num(p.price_change_percentage.h1.as_ref()), src, Some(Unit::Pct));
                self.pool_address = Some(p.address.clone());
                self.dex = dex;
                self.pool = Some(p);
            }
            Err(e) => self.errors.push(format!("pool: {e}")),
        }
    }

    /// Stage 2: trades, LP events, top holders (Analyst+), onchain mint, Jev judgments, in parallel.
    pub async fn load_deep(&mut self, cg: &CoinGecko, rpc: &SolanaRpc, jev: Option<&Jev>) {
        let pool = self.pool_address.clone();
        let mint = self.mint.clone();
        let profile = self.info.as_ref().map(TokenProfileState::from_info);
        let analyst = cg.has_analyst();

        let trades_f = async {
            match &pool {
                Some(p) => Some(cg.pool_trades(NETWORK, p, None).await),
                None => None,
            }
        };
        let lp_f = async {
            match (&pool, analyst) {
                (Some(p), true) => Some(cg.pool_liquidity_events(NETWORK, p).await),
                _ => None,
            }
        };
        let holders_f = async { if analyst { Some(cg.top_holders(NETWORK, &mint, 20).await) } else { None } };
        let traders_f = async { if analyst { Some(cg.top_traders(NETWORK, &mint, 50).await) } else { None } };
        let rpc_f = async {
            let mut fs = FactSet::new();
            let r = inspect_mint(rpc, &mint, Some(&mut fs)).await;
            (r, fs)
        };
        let jev_f = async {
            match (jev, &profile) {
                (Some(j), Some(state)) if !state.is_empty() => Some(j.decide(state, &token_questions()).await),
                _ => None,
            }
        };
        let (trades, lp, holders, traders, (onchain, rpc_facts), jev_res) =
            tokio::join!(trades_f, lp_f, holders_f, traders_f, rpc_f, jev_f);

        // Onchain mint facts (copied so ids stay in this evidence's sequence).
        match onchain {
            Ok(m) => {
                for fact in rpc_facts.all() {
                    self.facts.add(fact.key.clone(), fact.value.clone(), fact.source.clone(), fact.unit);
                }
                self.onchain = Some(m);
            }
            Err(e) => self.errors.push(format!("onchain mint: {e}")),
        }

        match trades {
            Some(Ok(r)) => {
                let list: Vec<TradeAttributes> = r.body.data.iter().map(|t| t.attributes.clone()).collect();
                let stats = analyze(&list, self.developer());
                let src = cg_source("GeckoTerminal pool trades", links::gt_pool(NETWORK, pool.as_deref().unwrap_or_default()), &r);
                let f = &mut self.facts;
                f.add("trades.sample", stats.trades, src.clone(), Some(Unit::Count));
                f.add("trades.buys", stats.buys, src.clone(), Some(Unit::Count));
                f.add("trades.sells", stats.sells, src.clone(), Some(Unit::Count));
                f.add("trades.unique_buyers", stats.unique_buyers, src.clone(), Some(Unit::Count));
                f.add("trades.unique_wallets", stats.unique_wallets, src.clone(), Some(Unit::Count));
                f.add("trades.top3_wallet_share_pct", (stats.top3_wallet_share * 1000.0).round() / 10.0, src.clone(), Some(Unit::Pct));
                f.add("trades.dust_buys", stats.dust_buys, src.clone(), Some(Unit::Count));
                f.add("trades.dust_buy_share_pct", (stats.dust_buy_share * 1000.0).round() / 10.0, src.clone(), Some(Unit::Pct));
                f.add("trades.sell_by_non_dev", stats.sell_by_non_dev, src.clone(), Some(Unit::Bool));
                f.add("trades.window_secs", stats.window_secs, src, Some(Unit::Seconds));
                self.trades = Some(list);
                self.trade_stats = Some(stats);
            }
            Some(Err(e)) => self.errors.push(format!("trades: {e}")),
            None => {}
        }

        match lp {
            Some(Ok(r)) => {
                let events: Vec<LiquidityEventAttributes> = r.body.data.iter().map(|e| e.attributes.clone()).collect();
                let removed: f64 =
                    events.iter().filter(|e| e.kind == LiquidityKind::Remove).filter_map(|e| num(e.volume_in_usd.as_ref())).sum::<f64>()
                        + 0.0;
                let src = cg_source("GeckoTerminal liquidity events", links::gt_pool(NETWORK, pool.as_deref().unwrap_or_default()), &r);
                self.facts.add("lp.events", events.len(), src.clone(), Some(Unit::Count));
                self.facts.add("lp.removed_usd", removed, src, Some(Unit::Usd));
                self.lp_removed_usd = Some(removed);
                self.liquidity_events = Some(events);
            }
            Some(Err(e)) if e.status() == Some(400) && e.to_string().contains("not tracked") => self.lp_untracked = true,
            Some(Err(e)) => self.errors.push(format!("liquidity events: {e}")),
            None => {}
        }

        match holders {
            Some(Ok(r)) => {
                let list = r.body.data.attributes.holders.clone();
                let pool_addr = pool.as_deref();
                let people: Vec<&TopHolder> = list
                    .iter()
                    .filter(|h| Some(h.address.as_str()) != pool_addr && !POOL_AUTHORITIES.contains(&h.address.as_str()))
                    .collect();
                if !people.is_empty() {
                    let pct = |h: &TopHolder| h.percentage.as_deref().and_then(|p| p.parse::<f64>().ok()).unwrap_or(0.0);
                    let top10: f64 = people.iter().take(10).map(|h| pct(h)).sum();
                    let top1 = people.first().map(|h| pct(h)).unwrap_or(0.0);
                    let src = cg_source("GeckoTerminal top holders", links::gt_token(NETWORK, &mint), &r);
                    self.facts.add("holders.top10_pct", (top10 * 100.0).round() / 100.0, src.clone(), Some(Unit::Pct));
                    self.facts.add("holders.top1_pct", (top1 * 100.0).round() / 100.0, src, Some(Unit::Pct));
                    self.top10_pct = Some(top10);
                    self.top10_source = Some("top holders, pool vaults excluded");
                }
                self.top_holders = Some(list);
            }
            Some(Err(e)) => self.errors.push(format!("top holders: {e}")),
            None => {}
        }

        match traders {
            Some(Ok(r)) => {
                let mut exclude: Vec<&str> = POOL_AUTHORITIES.to_vec();
                if let Some(p) = pool.as_deref() {
                    exclude.push(p);
                }
                let e = early_selling(&r.body.data.attributes.traders, &exclude);
                let src = cg_source("GeckoTerminal top traders", links::gt_token(NETWORK, &mint), &r);
                let f = &mut self.facts;
                f.add("early.wallets", e.wallets, src.clone(), Some(Unit::Count));
                f.add("early.sold_usd", e.usd.round(), src.clone(), Some(Unit::Usd));
                if let Some(m) = &self.onchain {
                    let supply = m.state.supply as f64 / 10f64.powi(m.state.decimals as i32);
                    if supply > 0.0 {
                        f.add("early.sold_pct_supply", (e.tokens / supply * 1000.0).round() / 10.0, src.clone(), Some(Unit::Pct));
                    }
                }
                if let Some(liq) = f.value::<Option<f64>>("pool.reserve_usd").flatten().filter(|l| *l > 0.0) {
                    f.add("early.sold_vs_liquidity_pct", (e.usd / liq * 100.0).round(), src, Some(Unit::Pct));
                }
                self.early_selling = Some(e);
                self.top_traders = Some(r.body.data.attributes.traders.clone());
            }
            Some(Err(e)) => self.errors.push(format!("top traders: {e}")),
            None => {}
        }

        self.load_onchain_holders(rpc).await;

        match jev_res {
            Some(Ok(d)) => {
                let j = TokenJudgments::from_decision(&d);
                let src = Source::new(SourceKind::Jev, "Jev judgment", "https://openrouter.ai/typesafe/jev-1.13").endpoint("systemone");
                self.facts.add("jev.scam_language", j.scam_language, src.clone(), Some(Unit::Score));
                self.facts.add("jev.impersonation", j.impersonation, src.clone(), Some(Unit::Score));
                self.facts.add("jev.own_project_links", j.own_project_links, src.clone(), Some(Unit::Score));
                self.facts.add("jev.narrative", &j.narrative, src, Some(Unit::Text));
                self.judgments = Some(j);
            }
            Some(Err(e)) => self.errors.push(format!("jev: {e}")),
            None => {}
        }
    }
}

impl Evidence {
    /// Holders that are people, largest first, with their share of supply (percent): CoinGecko's
    /// top holders, else the largest accounts read onchain. Pools, known pool authorities and
    /// program accounts are left out.
    fn human_holders(&self) -> Vec<(String, f64)> {
        let pool = self.pool_address.as_deref();
        let person = |a: &str| Some(a) != pool && !POOL_AUTHORITIES.contains(&a) && !holders::is_program_owned(a);
        let cg: Vec<(String, f64)> = self
            .top_holders
            .iter()
            .flatten()
            .filter(|h| person(&h.address))
            .map(|h| (h.address.clone(), h.percentage.as_deref().and_then(|p| p.parse::<f64>().ok()).unwrap_or(0.0)))
            .collect();
        if !cg.is_empty() {
            return cg;
        }
        self.onchain_owners.iter().flatten().filter(|o| !o.program_owned && person(&o.owner)).map(|o| (o.owner.clone(), o.pct)).collect()
    }

    /// Stage 3: profiles the largest holders with CoinGecko wallet PnL (one call each, cached),
    /// and looks every holder and top trader up in Vett's memory of rug wallets.
    pub async fn load_wallets(&mut self, cg: &CoinGecko, book: Option<&WalletBook>) {
        if !cg.has_analyst() {
            return;
        }
        let targets: Vec<(String, f64)> =
            self.human_holders().into_iter().filter(|h| h.1 >= wallets::MIN_HOLDER_PCT).take(wallets::MAX_PROFILED).collect();
        let mut profiled = Vec::with_capacity(targets.len());
        let mut endpoint = None;
        for (address, pct) in targets {
            let (tokens_traded, realized_pnl_usd) = match cg.wallet_pnl(NETWORK, &address).await {
                Ok(r) => {
                    endpoint.get_or_insert((r.endpoint.clone(), r.fetched_at.clone()));
                    let a = &r.body.data.attributes;
                    (Some(a.total_tokens.unwrap_or(0)), json_num(&a.total_realized_pnl_usd))
                }
                // A wallet with no DEX history at all comes back 404.
                Err(e) if e.status() == Some(404) => (Some(0), None),
                Err(e) => {
                    self.errors.push(format!("wallet pnl: {e}"));
                    (None, None)
                }
            };
            profiled.push(HolderWallet { address, pct, tokens_traded, realized_pnl_usd });
        }
        let mut intel = WalletIntel::from_profiles(profiled);

        intel.memory_checked = book.is_some();
        if let Some(book) = book.filter(|b| !b.is_empty()) {
            let mut seen = std::collections::HashSet::new();
            let holders = self.human_holders().into_iter().map(|h| (h.0, "holder"));
            let traders = self.top_traders.iter().flatten().map(|t| (t.address.clone(), "trader"));
            for (address, role) in holders.chain(traders).collect::<Vec<_>>() {
                if seen.insert(address.clone())
                    && let Some(rugged) = book.lookup(&address)
                {
                    intel.repeat.push(RepeatHit { address, role, rugged });
                }
            }
        }

        let src = match &endpoint {
            Some((ep, at)) => Source::new(SourceKind::Coingecko, "CoinGecko wallet PnL (top holders)", links::gt_token(NETWORK, &self.mint))
                .endpoint(ep.clone())
                .fetched_at(at.clone()),
            None => Source::new(SourceKind::Coingecko, "CoinGecko wallet PnL (top holders)", links::gt_token(NETWORK, &self.mint)),
        };
        let f = &mut self.facts;
        let profiled_n = intel.profiled.iter().filter(|w| w.tokens_traded.is_some()).count();
        f.add("wallets.profiled", profiled_n, src.clone(), Some(Unit::Count));
        f.add("wallets.fresh", intel.fresh, src.clone(), Some(Unit::Count));
        f.add("wallets.fresh_pct", (intel.fresh_pct * 10.0).round() / 10.0, src.clone(), Some(Unit::Pct));
        f.add("wallets.bot_pct", (intel.bot_pct * 10.0).round() / 10.0, src.clone(), Some(Unit::Pct));
        f.add("wallets.cluster_size", intel.cluster.map(|c| c.0).unwrap_or(0), src.clone(), Some(Unit::Count));
        let book_src = Source::new(SourceKind::Derived, "Vett wallet memory (top traders of tokens later rugged)", links::gt_token(NETWORK, &self.mint))
            .endpoint("verdict_wallets + outcomes");
        f.add("wallets.repeat", intel.repeat.len(), book_src, Some(Unit::Count));
        self.wallets = Some(intel);
    }

    /// Wallets worth remembering with this verdict: large holders and top traders.
    pub fn wallets_seen(&self) -> Vec<WalletSeen> {
        let profiles: std::collections::HashMap<&str, &HolderWallet> =
            self.wallets.iter().flat_map(|w| &w.profiled).map(|w| (w.address.as_str(), w)).collect();
        let holders = self.human_holders().into_iter().take(20).map(|(address, pct)| {
            let p = profiles.get(address.as_str());
            WalletSeen {
                role: "holder",
                pct: Some(pct),
                pnl_usd: p.and_then(|p| p.realized_pnl_usd),
                tokens_traded: p.and_then(|p| p.tokens_traded),
                address,
            }
        });
        let traders = self.top_traders.iter().flatten().take(20).map(|t| WalletSeen {
            address: t.address.clone(),
            role: "trader",
            pct: None,
            pnl_usd: num(t.realized_pnl_usd.as_ref()),
            tokens_traded: None,
        });
        holders.chain(traders).collect()
    }

    /// Onchain fallbacks: holder concentration when CoinGecko has no holder list, and the
    /// developer wallet's real balance.
    async fn load_onchain_holders(&mut self, rpc: &SolanaRpc) {
        let Some(m) = &self.onchain else { return };
        let (supply, mint) = (m.state.supply, self.mint.clone());
        let src = Source::new(SourceKind::Rpc, "Solana largest token accounts", format!("https://solscan.io/token/{mint}#holders"))
            .endpoint("getTokenLargestAccounts + getMultipleAccounts");
        let need_top10 = self.top10_source != Some("top holders, pool vaults excluded");
        // A program account (off-curve) listed as "developer" holds liquidity, not a person's tokens.
        let dev = self.developer().filter(|d| !holders::is_program_owned(d)).map(str::to_string);

        let conc_f = async { if need_top10 { Some(holders::concentration(rpc, &mint, supply).await) } else { None } };
        let dev_f = async {
            match &dev {
                Some(d) => Some(holders::owner_balance(rpc, d, &mint).await),
                None => None,
            }
        };
        let (conc, dev_bal) = tokio::join!(conc_f, dev_f);

        match conc {
            Some(Ok(c)) => {
                self.facts.add("holders.top10_pct", (c.top10_pct * 100.0).round() / 100.0, src.clone(), Some(Unit::Pct));
                self.facts.add("holders.top1_pct", (c.top1_pct * 100.0).round() / 100.0, src.clone(), Some(Unit::Pct));
                self.facts.add("holders.program_owned_pct", (c.program_owned_pct * 100.0).round() / 100.0, src, Some(Unit::Pct));
                self.top10_pct = Some(c.top10_pct);
                self.top10_source = Some("onchain largest accounts, program-owned excluded");
                self.onchain_owners = Some(c.owners);
            }
            Some(Err(e)) => self.errors.push(format!("onchain holders: {e}")),
            None => {}
        }
        match (dev_bal, dev) {
            (Some(Ok(bal)), Some(d)) if supply > 0 => {
                let pct = bal as f64 / supply as f64 * 100.0;
                let src = Source::new(SourceKind::Rpc, "Developer wallet balance (getTokenAccountsByOwner)", links::solscan_account(&d))
                    .endpoint("getTokenAccountsByOwner");
                self.facts.add("dev.holding_pct_onchain", (pct * 100.0).round() / 100.0, src, Some(Unit::Pct));
                self.dev_holding_pct = Some(pct);
                self.dev_holding_source = Some("onchain");
            }
            (Some(Err(e)), _) => self.errors.push(format!("dev balance: {e}")),
            _ => {}
        }
    }
}

/// Minutes since an RFC 3339 timestamp.
pub fn age_minutes(ts: &str) -> Option<i64> {
    let t = chrono::DateTime::parse_from_rfc3339(ts).ok()?;
    Some((chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_minutes())
}
