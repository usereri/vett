use anchor_lang::prelude::*;

/// Global registry: who may commit, and running totals.
#[account]
#[derive(InitSpace)]
pub struct Registry {
    /// Vett's agent key, the only signer allowed to commit batches.
    pub authority: Pubkey,
    /// Number of batches committed so far (also the index of the next batch).
    pub batch_count: u64,
    /// Total verdicts across all batches.
    pub verdict_count: u64,
    pub bump: u8,
}

/// One commitment: the Merkle root of a batch of verdicts, written before their outcomes are known.
#[account]
#[derive(InitSpace)]
pub struct Batch {
    pub registry: Pubkey,
    pub index: u64,
    /// Merkle root over the batch's verdict leaves (sha256, sorted-pair, domain-separated).
    pub root: [u8; 32],
    /// Number of verdicts (leaves) in the batch.
    pub count: u32,
    /// Unix time of the first and last verdict in the batch.
    pub from_ts: i64,
    pub to_ts: i64,
    /// Chain time and slot when the batch was committed.
    pub committed_at: i64,
    pub slot: u64,
    pub bump: u8,
}
