//! Solana: JSON-RPC client, SPL / Token-2022 mint parsing, token metadata, onchain inspection.

pub mod holders;
pub mod inspect;
pub mod metadata;
pub mod mint;
pub mod rpc;

pub use inspect::{MintInspection, inspect_mint};
pub use mint::{MintState, ParsedExtension, TokenProgram, parse_mint};
pub use rpc::SolanaRpc;
