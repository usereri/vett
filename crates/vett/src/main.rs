//! `vett` command-line entry point.

mod render;
mod spike;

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
        Cmd::Spike { target } => spike::run(target).await?,
    }
    Ok(())
}

pub fn engine_from_env() -> Result<Engine> {
    Ok(Engine::new(Arc::new(CoinGecko::from_env()?), Arc::new(SolanaRpc::from_env()), Jev::from_env().map(Arc::new)))
}
