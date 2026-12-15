//! `vett` command-line entry point.

mod autopilot;
mod blinks;
mod bot;
mod bot_autopilot;
mod outcomes;
mod web;
mod registry;
mod render;
mod scout;
mod spike;
mod store;
mod txsend;
mod ws;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::sync::Arc;

use vett_core::coingecko::CoinGecko;
use vett_core::engine::{Engine, Preset, Rules, VetOpts};
use vett_core::jev::Jev;
use vett_core::solana::SolanaRpc;

#[derive(Parser)]
#[command(name = "vett", version, about = "New-pool scout, token due diligence and guarded Autopilot on Solana, powered by CoinGecko.")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Vet one token by mint address: checks, score, decision, and every fact with its source.
    Check {
        mint: String,
        /// Pool address to judge (default: the token's deepest pool).
        #[arg(long)]
        pool: Option<String>,
        /// Rule preset: degen | balanced | strict.
        #[arg(long, default_value = "balanced")]
        preset: Preset,
        /// Stop after the cheap screen when a hard check fails (what the scout does).
        #[arg(long)]
        fast: bool,
        /// Print the full result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Run the new-pool scout: WebSocket + megafilter intake, vet each token, store verdicts.
    Scout {
        /// Rule preset: degen | balanced | strict.
        #[arg(long, default_value = "balanced")]
        preset: Preset,
        /// SQLite database path.
        #[arg(long, env = "VETT_DB", default_value = "data/vett.db")]
        db: String,
        /// Also queue every bonding-curve launch (very high volume).
        #[arg(long)]
        launchpad_new: bool,
        /// Override the preset's minimum token age before vetting (minutes).
        #[arg(long)]
        min_age: Option<u32>,
        /// Stop after this many seconds (default: run until Ctrl-C).
        #[arg(long)]
        seconds: Option<u64>,
    },
    /// The vett_registry program on devnet: init, status, commit pending verdicts.
    Registry {
        #[command(subcommand)]
        action: RegistryCmd,
        #[arg(long, env = "VETT_DB", default_value = "data/vett.db", global = true)]
        db: String,
    },
    /// Prove a stored verdict against its onchain Merkle root.
    Verify {
        verdict_id: i64,
        #[arg(long, env = "VETT_DB", default_value = "data/vett.db")]
        db: String,
        #[arg(long)]
        json: bool,
    },
    /// Fill verdict outcomes (+1h / +6h / +24h) that were never measured live, from price candles.
    Backfill {
        #[arg(long, env = "VETT_DB", default_value = "data/vett.db")]
        db: String,
    },
    /// Serve Blinks (Solana Actions): verdict cards with guarded buy buttons.
    Serve {
        #[arg(long, env = "VETT_HTTP_ADDR", default_value = "127.0.0.1:8787")]
        addr: String,
        #[arg(long, env = "VETT_DB", default_value = "data/vett.db")]
        db: String,
    },
    /// Autopilot tools: generate the master key, or dry-run a buy without spending.
    Autopilot {
        #[command(subcommand)]
        action: AutopilotCmd,
        #[arg(long, env = "VETT_DB", default_value = "data/vett.db", global = true)]
        db: String,
    },
    /// Live connectivity checks against external services.
    Spike {
        #[command(subcommand)]
        target: spike::Target,
    },
}

#[derive(Subcommand)]
enum AutopilotCmd {
    /// Print a new random VETT_MASTER_KEY for .env (encrypts agent wallet keys; back it up).
    Keygen,
    /// Run one pass of the exit engine over all open positions and print what it did.
    ExitCheck,
    /// Vet a token and run a paper buy for a chat, as an alert would. Paper mode only.
    TryBuy {
        mint: String,
        #[arg(long)]
        chat: i64,
    },
    /// Settle buys left 'opening' by an interrupted run (the scout also does this at startup).
    /// Run it only while no scout is running.
    Reconcile,
    /// Quote, price-guard and simulate a buy for `payer` (any funded address). Nothing is signed or sent.
    Simulate {
        mint: String,
        #[arg(long)]
        payer: String,
        #[arg(long, default_value_t = 0.01)]
        sol: f64,
    },
}

#[derive(Subcommand)]
enum RegistryCmd {
    /// Create the registry account; the agent key becomes its authority.
    Init,
    /// Show the onchain registry and the latest batch.
    Status,
    /// Commit all uncommitted verdicts as one batch now.
    Commit,
}

#[tokio::main]
async fn main() -> Result<()> {
    // Both rustls backends end up linked (reqwest 0.12 via teloxide brings ring, 0.13 brings aws-lc-rs),
    // so pick one explicitly before any TLS connection is made.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let _ = dotenvy::dotenv();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()))
        .init();

    match Cli::parse().cmd {
        Cmd::Check { mint, pool, preset, fast, json } => {
            let engine = engine_from_env()?;
            let v = engine.vet(&mint, pool.as_deref(), &Rules::preset(preset), VetOpts { early_exit: fast }).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&v)?);
            } else {
                render::print_vetting(&v);
            }
        }
        Cmd::Scout { preset, db, launchpad_new, min_age, seconds } => {
            let mut rules = Rules::preset(preset);
            if let Some(m) = min_age {
                rules.min_age_minutes = m;
            }
            let engine = engine_from_env()?.with_wallet_book(Arc::new(vett_core::engine::WalletBook::default()));
            let store = store::Store::open(&db).await?;
            let registry_on = std::env::var("VETT_REGISTRY_COMMIT").as_deref() != Ok("0");
            let load_registry = || {
                if registry_on {
                    registry::Registry::from_env().map_err(|e| tracing::warn!(error = %e, "registry disabled")).ok()
                } else {
                    None
                }
            };

            // Blinks server (optional): same process when VETT_HTTP_ADDR is set.
            if let Some(addr) = std::env::var("VETT_HTTP_ADDR").ok().filter(|a| !a.trim().is_empty()) {
                let ctx = Arc::new(blinks::BlinkCtx::new(engine.clone()));
                let web_store = store.clone();
                tokio::spawn(async move {
                    if let Err(e) = blinks::serve(addr.trim(), ctx, web_store).await {
                        tracing::warn!(error = %e, "Blinks server stopped");
                    }
                });
            }

            // Autopilot (optional): agent wallets that buy BUY alerts on mainnet. Needs VETT_MASTER_KEY.
            let autopilot = autopilot::Autopilot::from_env(engine.rpc.clone(), engine.cg.clone(), store.clone()).map(Arc::new);

            // Telegram bot (optional): alerts + commands in the same process.
            let notifier = match bot::bot_from_env() {
                Some(tg) => {
                    let ctx = Arc::new(bot::BotCtx {
                        engine: engine.clone(),
                        store: store.clone(),
                        registry: load_registry(),
                        autopilot: autopilot.clone(),
                        access: bot::Access::from_env(),
                    });
                    tokio::spawn(bot::run(tg.clone(), ctx));
                    println!(
                        "Telegram bot running. Autopilot: {}.",
                        if autopilot.is_some() { "available (mainnet, /autopilot in a private chat)" } else { "off (set VETT_MASTER_KEY)" }
                    );
                    if let Some(ap) = &autopilot {
                        tokio::spawn(bot_autopilot::run_exits(ap.clone(), Some(tg.clone())));
                    }
                    Some(bot::Notifier { bot: tg, store: store.clone(), autopilot })
                }
                None => {
                    println!("TELEGRAM_BOT_TOKEN not set: alerts print here only.");
                    None
                }
            };
            let scout = scout::Scout {
                engine,
                store,
                cfg: scout::ScoutConfig {
                    rules,
                    include_launchpad_new: launchpad_new,
                    poll_every: std::time::Duration::from_secs(60),
                    concurrency: 2,
                    run_for: seconds.map(std::time::Duration::from_secs),
                },
                registry: load_registry(),
                commit_every: std::time::Duration::from_secs(600),
                notifier,
            };
            scout.run().await?;
        }
        Cmd::Registry { action, db } => {
            let reg = registry::Registry::from_env()?;
            println!("program {} ({}), agent {}", reg.program_id, reg.cluster, solana_sdk::signature::Signer::pubkey(&reg.agent));
            match action {
                RegistryCmd::Init => match reg.state().await? {
                    Some(s) => println!("already initialized: authority {}, {} batches", s.authority, s.batch_count),
                    None => {
                        let sig = reg.initialize().await?;
                        println!("initialized registry {}\n{}", reg.registry_pda(), reg.explorer_tx(&sig));
                    }
                },
                RegistryCmd::Status => match reg.state().await? {
                    None => println!("not initialized (run `vett registry init`)"),
                    Some(s) => {
                        println!(
                            "registry {}: authority {}, {} batches, {} verdicts",
                            reg.registry_pda(),
                            s.authority,
                            s.batch_count,
                            s.verdict_count
                        );
                        if s.batch_count > 0 {
                            let last = s.batch_count - 1;
                            if let Some(b) = reg.batch(last).await? {
                                println!(
                                    "latest batch #{last}: {} verdicts, root {}, slot {}\n{}",
                                    b.count,
                                    b.root_hex,
                                    b.slot,
                                    reg.explorer_account(&reg.batch_pda(last).to_string())
                                );
                            }
                        }
                    }
                },
                RegistryCmd::Commit => {
                    let store = store::Store::open(&db).await?;
                    match reg.commit_pending(&store).await? {
                        None => println!("nothing to commit"),
                        Some(c) => println!(
                            "committed batch #{}: {} verdicts, root {}\n{}",
                            c.batch_index,
                            c.count,
                            c.root_hex,
                            reg.explorer_tx(&c.signature)
                        ),
                    }
                }
            }
        }
        Cmd::Verify { verdict_id, db, json } => {
            let reg = registry::Registry::from_env()?;
            let store = store::Store::open(&db).await?;
            let p = reg.prove(&store, verdict_id).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&p)?);
            } else {
                // The hashed leaf keeps the stored action ("buy"); people see the verdict's name.
                let shown = match p.action.as_str() {
                    "buy" => "CLEARED",
                    "watch" => "MONITOR",
                    "skip" => "REJECTED",
                    other => other,
                };
                println!("verdict #{} {} → {shown} (stored as \"{}\", score {}) at {}", p.verdict_id, p.mint, p.action, p.score, p.vetted_at);
                println!("leaf   {}\n       = sha256(0x00 || \"{}\")", p.leaf_hex, p.leaf_bytes);
                println!("proof  {} step(s): {}", p.proof_hex.len(), p.proof_hex.join(", "));
                println!("batch  #{} {} (root {})", p.batch_index, p.batch_pda, p.onchain_root_hex);
                println!(
                    "result {}{}",
                    if p.valid { "VALID: matches the onchain root" } else { "INVALID" },
                    if p.committed_before_outcome_window { ", committed before the +1h outcome" } else { "" }
                );
                println!("{}", p.explorer);
            }
        }
        Cmd::Spike { target } => spike::run(target).await?,
        Cmd::Backfill { db } => {
            let engine = engine_from_env()?;
            let store = store::Store::open(&db).await?;
            let (pools, n) = outcomes::backfill(&store, &engine.cg).await?;
            println!("backfilled {n} outcomes from {pools} pools' price candles");
            let snap = outcomes::refresh_now(&store, &engine.cg).await?;
            println!("refreshed the current state of {snap} pools");
        }
        Cmd::Serve { addr, db } => {
            let store = store::Store::open(&db).await?;
            blinks::serve(&addr, Arc::new(blinks::BlinkCtx::new(engine_from_env()?)), store).await?
        }
        Cmd::Autopilot { action, db } => match action {
            AutopilotCmd::Keygen => println!("VETT_MASTER_KEY={}", autopilot::keys::MasterKey::generate_base64()),
            AutopilotCmd::Reconcile => {
                let engine = engine_from_env()?;
                let store = store::Store::open(&db).await?;
                let ap = autopilot::Autopilot::from_env(engine.rpc.clone(), engine.cg.clone(), store)
                    .ok_or_else(|| anyhow::anyhow!("VETT_MASTER_KEY is not set"))?;
                let (opened, failed) = ap.reconcile().await?;
                println!("recovered as open: {opened:?}\nmarked failed (nothing spent): {failed:?}");
            }
            AutopilotCmd::TryBuy { mint, chat } => {
                let engine = engine_from_env()?;
                let store = store::Store::open(&db).await?;
                let rules = store.chat(chat).await?.map(|c| c.rules()).unwrap_or_default();
                let ap = autopilot::Autopilot::from_env(engine.rpc.clone(), engine.cg.clone(), store)
                    .ok_or_else(|| anyhow::anyhow!("VETT_MASTER_KEY is not set"))?;
                let w = ap.wallet(chat).await?.ok_or_else(|| anyhow::anyhow!("chat {chat} has no agent wallet"))?;
                anyhow::ensure!(w.paper, "try-buy only runs in paper mode (this chat is live)");
                let v = engine.vet(&mint, None, &rules, VetOpts::default()).await?;
                println!("{} {:?} score {}", v.symbol.as_deref().unwrap_or("?"), v.decision.action, v.score);
                match ap.buy(chat, &v).await? {
                    autopilot::BuyOutcome::Skipped(r) => println!("didn't buy: {r}"),
                    autopilot::BuyOutcome::Bought { position, guard } => println!(
                        "paper-bought #{}: {} SOL, entry ${:.10}, quote {:+.2}% vs {}, impact {:.2}%",
                        position.id,
                        autopilot::sol(position.sol_in_lamports),
                        position.entry_price_usd.unwrap_or(0.0),
                        guard.deviation * 100.0,
                        guard.reference,
                        guard.price_impact * 100.0
                    ),
                }
            }
            AutopilotCmd::ExitCheck => {
                let engine = engine_from_env()?;
                let store = store::Store::open(&db).await?;
                let ap = autopilot::Autopilot::from_env(engine.rpc.clone(), engine.cg.clone(), store)
                    .ok_or_else(|| anyhow::anyhow!("VETT_MASTER_KEY is not set"))?;
                let events = ap.check_exits().await?;
                if events.is_empty() {
                    println!("no exits triggered");
                }
                for e in events {
                    println!(
                        "{} (position #{}): {} -> {}",
                        e.position.symbol.as_deref().unwrap_or("?"),
                        e.position.id,
                        e.trigger,
                        match &e.result {
                            Ok(s) => format!("sold {:.0}%, {} SOL out, {}", s.sold_fraction * 100.0, autopilot::sol(s.sol_out), s.sig.as_deref().unwrap_or("paper")),
                            Err(err) => format!("not sold: {err}"),
                        }
                    );
                }
            }
            AutopilotCmd::Simulate { mint, payer, sol } => {
                let engine = engine_from_env()?;
                let store = store::Store::open(&db).await?;
                let master = autopilot::keys::MasterKey::from_base64(&autopilot::keys::MasterKey::generate_base64())?;
                let ap = autopilot::Autopilot::new(engine.rpc.clone(), engine.cg.clone(), store, master);
                let decimals = vett_core::solana::inspect_mint(&engine.rpc, &mint, None).await?.state.decimals;
                let lamports = (sol * 1e9).round() as u64;
                let (g, sim) = ap.simulate_buy(&mint, &payer, lamports, decimals).await?;
                println!(
                    "price guard: {}  quote {:+.2}% vs CoinGecko, impact {:.2}%  {}",
                    if g.ok { "PASS" } else { "BLOCK" },
                    g.deviation * 100.0,
                    g.price_impact * 100.0,
                    g.reasons.join("; ")
                );
                println!("simulation: err = {}, compute units = {}", sim["err"], sim["unitsConsumed"]);
                let signed = ap.simulate_signed(&mint, lamports).await?;
                println!("signed by a fresh empty wallet, signatures checked: err = {} (expected: no funds, not a signature error)", signed["err"]);
                if !sim["err"].is_null() {
                    for l in sim["logs"].as_array().into_iter().flatten().rev().take(6).collect::<Vec<_>>().into_iter().rev() {
                        println!("  {}", l.as_str().unwrap_or_default());
                    }
                }
            }
        },
    }
    Ok(())
}

pub fn engine_from_env() -> Result<Engine> {
    Ok(Engine::new(Arc::new(CoinGecko::from_env()?), Arc::new(SolanaRpc::from_env()), Jev::from_env().map(Arc::new)))
}
