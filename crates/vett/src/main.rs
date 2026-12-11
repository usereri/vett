//! `vett` command-line entry point.

mod render;
mod scout;
mod spike;
mod store;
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
    /// Live connectivity checks against external services.
    Spike {
        #[command(subcommand)]
        target: spike::Target,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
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
            let scout = scout::Scout {
                engine: engine_from_env()?,
                store: store::Store::open(&db).await?,
                cfg: scout::ScoutConfig {
                    rules,
                    include_launchpad_new: launchpad_new,
                    poll_every: std::time::Duration::from_secs(60),
                    concurrency: 2,
                    run_for: seconds.map(std::time::Duration::from_secs),
                },
            };
            scout.run().await?;
        }
        Cmd::Spike { target } => spike::run(target).await?,
    }
    Ok(())
}

pub fn engine_from_env() -> Result<Engine> {
    Ok(Engine::new(Arc::new(CoinGecko::from_env()?), Arc::new(SolanaRpc::from_env()), Jev::from_env().map(Arc::new)))
}
