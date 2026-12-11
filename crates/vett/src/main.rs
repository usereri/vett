//! `vett` command-line entry point.

mod spike;

use anyhow::Result;
use clap::{Parser, Subcommand};
use vett_core::FactSet;
use vett_core::solana::{SolanaRpc, inspect_mint};

#[derive(Parser)]
#[command(name = "vett", version, about = "New-pool scout, token due diligence and guarded Autopilot on Solana, powered by CoinGecko.")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Vet one token by mint address (day 1: onchain mint facts only).
    Check {
        mint: String,
        /// Print facts as JSON.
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
        Cmd::Check { mint, json } => {
            let rpc = SolanaRpc::from_env();
            let mut facts = FactSet::new();
            let r = inspect_mint(&rpc, &mint, Some(&mut facts)).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&facts)?);
            } else {
                println!(
                    "{} ({}, {})",
                    r.metadata.name.as_deref().unwrap_or("?"),
                    r.metadata.symbol.as_deref().unwrap_or("?"),
                    r.program.as_str()
                );
                for f in facts.all() {
                    println!("  [{}] {} = {}  <{}>", f.id, f.key, f.value, f.source.url);
                }
            }
        }
        Cmd::Spike { target } => spike::run(target).await?,
    }
    Ok(())
}
