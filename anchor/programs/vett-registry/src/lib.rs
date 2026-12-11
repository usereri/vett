//! vett_registry: an onchain, append-only log of Vett's verdicts.
//!
//! Every few minutes the Vett agent commits the Merkle root of its latest verdicts
//! (mint, action, score, time). Because each root is written before the outcomes are
//! known, anyone can later prove what Vett said about a token, and when.

pub mod constants;
pub mod error;
pub mod instructions;
pub mod state;

use anchor_lang::prelude::*;

pub use constants::*;
pub use instructions::*;
pub use state::*;

declare_id!("8RCE1bZpvNC9jUa4aZra6c9SbjSuQxRac63SYvKYnpvz");

#[program]
pub mod vett_registry {
    use super::*;

    /// Creates the registry; the signer becomes its authority.
    pub fn initialize(ctx: Context<Initialize>) -> Result<()> {
        crate::instructions::initialize::handle_initialize(ctx)
    }

    /// Commits the Merkle root of a batch of verdicts as the next `Batch` account.
    pub fn commit_batch(ctx: Context<CommitBatch>, root: [u8; 32], count: u32, from_ts: i64, to_ts: i64) -> Result<()> {
        crate::instructions::commit_batch::handle_commit_batch(ctx, root, count, from_ts, to_ts)
    }

    /// Hands the registry to a new authority (e.g. a rotated agent key).
    pub fn set_authority(ctx: Context<SetAuthority>, new_authority: Pubkey) -> Result<()> {
        crate::instructions::set_authority::handle_set_authority(ctx, new_authority)
    }
}
