//! Vett core library.
//!
//! - [`facts`]: every figure Vett shows is a [`facts::Fact`] linked to its source.
//! - [`coingecko`]: rate-limited CoinGecko / GeckoTerminal client.
//! - [`solana`]: JSON-RPC client, SPL / Token-2022 mint parsing, metadata.
//! - [`engine`]: vetting engine: evidence, checks, score, decision truth table.
//! - [`jupiter`]: swap quotes and transactions.
//! - [`autopilot`]: price guard (more to come: wallets, exits).
//! - [`jev`]: typed decision model client (Jev via OpenRouter or TypeSafe).
//! - [`judgments`]: every Jev question, in one place.
//! - [`merkle`]: verdict Merkle tree committed to the vett_registry program.
//! - [`llm`]: text model client (OpenRouter) for memos and briefs.

pub mod autopilot;
pub mod coingecko;
pub mod engine;
pub mod facts;
pub mod jev;
pub mod judgments;
pub mod jupiter;
pub mod llm;
pub mod merkle;
pub mod solana;
pub mod util;

pub use facts::{Fact, FactSet, Source, SourceKind, Unit};
