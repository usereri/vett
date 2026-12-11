//! Live connectivity checks. Read-only: nothing here signs or sends a transaction.

use std::sync::atomic::Ordering;

use anyhow::{Context, Result};
use base64::Engine;
use clap::Subcommand;
use vett_core::FactSet;
use vett_core::autopilot::{GuardInput, GuardLimits, check_price_guard};
use vett_core::coingecko::CoinGecko;
use vett_core::coingecko::types::{MegafilterParams, num};
use vett_core::jev::Jev;
use vett_core::judgments::{TokenJudgments, TokenProfileState, token_questions};
use vett_core::jupiter::{Jupiter, SOL_MINT, USDC_MINT};
use vett_core::llm::Llm;
use vett_core::solana::{SolanaRpc, inspect_mint};

#[derive(Subcommand)]
pub enum Target {
    /// New pools, token info and trades (+ megafilter, holders, liquidity events with an Analyst key).
    Coingecko,
    /// Quote 0.01 SOL → USDC and run the price guard against CoinGecko's price.
    Jupiter {
        /// Also request an unsigned swap transaction for this public key.
        #[arg(long)]
        pubkey: Option<String>,
    },
    /// Ask Jev Vett's token judgments for a few brand-new Solana tokens (via OpenRouter).
    Jev {
        /// How many tokens to judge.
        #[arg(long, default_value_t = 3)]
        count: usize,
    },
    /// One short grounded note from the text model (OpenRouter).
    Llm,
    /// Inspect known mints onchain; --save writes raw account fixtures for tests.
    Mint {
        #[arg(long)]
        save: bool,
        /// Labels (USDC, PYUSD, BONK, WIF, JUP) or mint addresses. Default: all known.
        targets: Vec<String>,
    },
}

const KNOWN: &[(&str, &str)] = &[
    ("USDC", "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v"),
    ("PYUSD", "2b1kV6DkPAnxd5ixfnxCpjxmKwqjjaYmCZfHsFu24GXo"),
    ("BONK", "DezXAZ8z7PnrnRJjz3wXBoRgixCa6xjnB7YaB1pPB263"),
    ("WIF", "EKpQGSJtjMFqKZ9KQanSqYXRcF8fBopzLHYxdM65zcjm"),
    ("JUP", "JUPyiwrYJFskUPiHa7hkeR8VUtAeFoSYbKedZNsDvCN"),
];

pub async fn run(t: Target) -> Result<()> {
    match t {
        Target::Coingecko => coingecko().await,
        Target::Jupiter { pubkey } => jupiter(pubkey).await,
        Target::Jev { count } => jev(count).await,
        Target::Llm => llm().await,
        Target::Mint { save, targets } => mint(save, targets).await,
    }
}

async fn coingecko() -> Result<()> {
    let cg = CoinGecko::from_env()?;
    println!("plan: {:?}", cg.plan());

    let fresh = cg.new_pools("solana", 1).await?;
    println!("\nnew_pools ({}): {} pools", fresh.endpoint, fresh.body.data.len());
    for p in fresh.body.data.iter().take(5) {
        let a = &p.attributes;
        println!(
            "  {:<28} reserve ${:<8} created {}  dex {}  base {}",
            a.name,
            num(a.reserve_in_usd.as_ref()).map(|n| format!("{n:.0}")).unwrap_or("?".into()),
            a.pool_created_at.as_deref().unwrap_or("?"),
            p.rel_id("dex").unwrap_or("?"),
            p.rel_address("base_token").unwrap_or("?"),
        );
    }

    if let Some(first) = fresh.body.data.first()
        && let Some(base) = first.rel_address("base_token")
    {
        let info = cg.token_info("solana", base).await?;
        let a = &info.body.data.attributes;
        println!(
            "\ntoken info {}: gt_score={:?} mint_authority={:?} freeze_authority={:?} holders={:?} launchpad_completed={:?} dev_holding={:?}",
            a.symbol.as_deref().unwrap_or("?"),
            a.gt_score,
            a.mint_authority,
            a.freeze_authority,
            a.holders.as_ref().and_then(|h| h.count),
            a.launchpad_details.as_ref().map(|l| l.completed),
            a.developer_holding_percentage,
        );
        let trades = cg.pool_trades("solana", &first.attributes.address, None).await?;
        let buys = trades.body.data.iter().filter(|t| t.attributes.kind == vett_core::coingecko::types::TradeKind::Buy).count();
        println!("trades: {} (buys {buys})", trades.body.data.len());
    }

    if cg.has_analyst() {
        let mf = cg
            .pools_megafilter(&MegafilterParams {
                networks: Some("solana".into()),
                sort: Some("pool_created_at_desc".into()),
                pool_created_hour_max: Some(24.0),
                reserve_in_usd_min: Some(5_000.0),
                tx_count_min: Some(30),
                tx_count_duration: Some("1h".into()),
                top_10_holders_percentage_max: Some(60.0),
                ..Default::default()
            })
            .await?;
        println!("\nmegafilter: {} pools pass the \"Balanced\" preset", mf.body.data.len());
        for p in mf.body.data.iter().take(5) {
            println!("  {}  reserve ${:.0}", p.attributes.name, num(p.attributes.reserve_in_usd.as_ref()).unwrap_or(0.0));
        }
        if let Some(top) = mf.body.data.first() {
            if let Some(base) = top.rel_address("base_token") {
                let h = cg.top_holders("solana", base, 10).await?;
                let pcts: Vec<_> =
                    h.body.data.attributes.holders.iter().take(3).map(|h| format!("{}%", h.percentage.as_deref().unwrap_or("?"))).collect();
                println!("top holders: {}", pcts.join(", "));
            }
            let liq = cg.pool_liquidity_events("solana", &top.attributes.address).await?;
            println!("liquidity events: {}", liq.body.data.len());
        }
    } else {
        println!("\n(no paid key: skipping megafilter, holders and liquidity events)");
    }

    println!(
        "\ncalls: {}, cache hits: {}, errors: {}",
        cg.stats.calls.load(Ordering::Relaxed),
        cg.stats.cache_hits.load(Ordering::Relaxed),
        cg.stats.errors.load(Ordering::Relaxed)
    );
    Ok(())
}

async fn jupiter(pubkey: Option<String>) -> Result<()> {
    let jup = Jupiter::from_env();
    let amount = 10_000_000u64; // 0.01 SOL
    let quote = jup.quote(SOL_MINT, USDC_MINT, amount, 100).await?;
    println!(
        "quote: 0.01 SOL -> {} USDC via {}, impact {}",
        quote.out_amount_u64() as f64 / 1e6,
        quote.route_labels().join(" > "),
        quote.price_impact_pct
    );

    let cg = CoinGecko::from_env()?;
    let prices = cg.onchain_token_price("solana", &[SOL_MINT, USDC_MINT]).await?;
    let tp = &prices.body.data.attributes.token_prices;
    let price = |m: &str| tp.get(m).and_then(|v| v.as_ref()).and_then(|s| s.parse::<f64>().ok());
    let sol = price(SOL_MINT).context("no SOL price from CoinGecko")?;
    let usdc = price(USDC_MINT).unwrap_or(1.0);
    println!("CoinGecko onchain ({:?}): SOL ${sol}, USDC ${usdc}", cg.plan());

    let g = check_price_guard(
        &GuardInput {
            in_amount: quote.in_amount_u64(),
            out_amount: quote.out_amount_u64(),
            in_decimals: 9,
            out_decimals: 6,
            in_price_usd: sol,
            out_price_usd: usdc,
            price_impact: quote.price_impact(),
        },
        &GuardLimits::default(),
    );
    println!(
        "price guard: {}  deviation {:+.2}%  efficiency {:.4}  {}",
        if g.ok { "PASS" } else { "BLOCK" },
        g.deviation * 100.0,
        g.quote_efficiency,
        g.reasons.join("; ")
    );

    if let Some(pk) = pubkey {
        let tx = jup.swap_transaction(&quote, &pk).await?;
        let bytes = base64::engine::general_purpose::STANDARD.decode(&tx.swap_transaction)?;
        println!("unsigned swap tx: {} bytes, valid until block height {}", bytes.len(), tx.last_valid_block_height);
    }
    Ok(())
}

async fn jev(count: usize) -> Result<()> {
    let Some(jev) = Jev::from_env() else {
        anyhow::bail!("Set OPENROUTER_API_KEY (or JEV_API_KEY) in .env (see .env.example).");
    };
    let cg = CoinGecko::from_env()?;
    let pools = cg.new_pools("solana", 1).await?;
    let questions = token_questions();
    let mut total_cost = 0.0;
    let mut judged = 0;
    println!("model: {}", jev.model());
    for p in &pools.body.data {
        if judged >= count {
            break;
        }
        let Some(base) = p.rel_address("base_token") else { continue };
        let info = cg.token_info("solana", base).await?;
        let state = TokenProfileState::from_info(&info.body.data.attributes);
        if state.is_empty() {
            println!("\n{} ({base}): no description or links, skipped (judgments = unknown)", p.attributes.name);
            continue;
        }
        let d = jev.decide(&state, &questions).await?;
        let j = TokenJudgments::from_decision(&d);
        total_cost += j.cost_usd.unwrap_or(0.0);
        judged += 1;
        println!("\n{} ({base})", p.attributes.name);
        println!("  state: {}", serde_json::to_string(&state)?);
        println!(
            "  scam_language={:?} ({:?})  impersonation={:?} ({:?})  own_project_links={:?} ({:?})",
            j.scam_language,
            j.scam_language(),
            j.impersonation,
            j.impersonation(),
            j.own_project_links,
            j.own_project_links()
        );
        println!("  has_theme={:?} narrative={:?} probs={:?}", j.has_theme, j.narrative, j.narrative_probabilities);
        println!("  latency {} ms, cost ${:.6}", j.latency_ms, j.cost_usd.unwrap_or(0.0));
    }
    println!("\njudged {judged} tokens, total Jev cost ${total_cost:.6}");
    Ok(())
}

async fn llm() -> Result<()> {
    let Some(llm) = Llm::from_env() else {
        anyhow::bail!("Set OPENROUTER_API_KEY in .env and leave LLM_MODE unset (or \"openrouter\").");
    };
    let c = llm
        .complete(
            "You write one-sentence token risk notes. Cite each fact as [f1]. Use only the numbers given.",
            "Facts: f1 liquidity_usd=18400; f2 top10_holders_pct=31.5; f3 mint_authority=revoked. Write the note.",
            300,
        )
        .await?;
    println!(
        "model: {}\n{}\ncost ${:.6}, tokens {:?}/{:?}, {} ms",
        c.model,
        c.text,
        c.cost_usd.unwrap_or(0.0),
        c.prompt_tokens,
        c.completion_tokens,
        c.latency.as_millis()
    );
    Ok(())
}

async fn mint(save: bool, targets: Vec<String>) -> Result<()> {
    let rpc = SolanaRpc::from_env();
    let list: Vec<(String, String)> = if targets.is_empty() {
        KNOWN.iter().map(|(l, m)| (l.to_string(), m.to_string())).collect()
    } else {
        targets
            .into_iter()
            .map(|t| {
                let m = KNOWN.iter().find(|(l, _)| l.eq_ignore_ascii_case(&t)).map(|(_, m)| m.to_string()).unwrap_or_else(|| t.clone());
                (t, m)
            })
            .collect()
    };
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../vett-core/tests/fixtures");

    for (label, mint) in list {
        let mut facts = FactSet::new();
        match inspect_mint(&rpc, &mint, Some(&mut facts)).await {
            Ok(r) => {
                println!("\n{label} ({}, {})", r.metadata.symbol.as_deref().unwrap_or("?"), r.program.as_str());
                for f in facts.all() {
                    println!("  [{}] {} = {}  <{}>", f.id, f.key, f.value, f.source.url);
                }
                if save {
                    let acc = rpc.get_account_info(&mint).await?.context("account vanished")?;
                    let json = serde_json::json!({ "mint": mint, "owner": acc.owner, "data": base64::engine::general_purpose::STANDARD.encode(&acc.data) });
                    std::fs::create_dir_all(&dir)?;
                    std::fs::write(dir.join(format!("mint-{}.json", label.to_lowercase())), serde_json::to_string_pretty(&json)? + "\n")?;
                }
            }
            Err(e) => println!("\n{label}: {e}"),
        }
    }
    Ok(())
}
