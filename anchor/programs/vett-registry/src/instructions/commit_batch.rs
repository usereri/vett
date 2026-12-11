use anchor_lang::prelude::*;

use crate::{
    constants::*,
    error::RegistryError,
    state::{Batch, Registry},
};

#[derive(Accounts)]
pub struct CommitBatch<'info> {
    #[account(
        mut,
        seeds = [REGISTRY_SEED],
        bump = registry.bump,
        has_one = authority @ RegistryError::Unauthorized
    )]
    pub registry: Account<'info, Registry>,
    #[account(
        init,
        payer = authority,
        space = 8 + Batch::INIT_SPACE,
        seeds = [BATCH_SEED, registry.key().as_ref(), &registry.batch_count.to_le_bytes()],
        bump
    )]
    pub batch: Account<'info, Batch>,
    #[account(mut)]
    pub authority: Signer<'info>,
    pub system_program: Program<'info, System>,
}

#[event]
pub struct BatchCommitted {
    pub index: u64,
    pub root: [u8; 32],
    pub count: u32,
    pub from_ts: i64,
    pub to_ts: i64,
}

pub fn handle_commit_batch(ctx: Context<CommitBatch>, root: [u8; 32], count: u32, from_ts: i64, to_ts: i64) -> Result<()> {
    require!(count > 0, RegistryError::EmptyBatch);
    require!(from_ts <= to_ts, RegistryError::BadRange);
    let clock = Clock::get()?;
    require!(to_ts <= clock.unix_timestamp + MAX_FUTURE_DRIFT_SECS, RegistryError::FutureBatch);

    let registry = &mut ctx.accounts.registry;
    let index = registry.batch_count;

    let b = &mut ctx.accounts.batch;
    b.registry = registry.key();
    b.index = index;
    b.root = root;
    b.count = count;
    b.from_ts = from_ts;
    b.to_ts = to_ts;
    b.committed_at = clock.unix_timestamp;
    b.slot = clock.slot;
    b.bump = ctx.bumps.batch;

    registry.batch_count = index.checked_add(1).ok_or(RegistryError::Overflow)?;
    registry.verdict_count = registry.verdict_count.checked_add(count as u64).ok_or(RegistryError::Overflow)?;

    emit!(BatchCommitted { index, root, count, from_ts, to_ts });
    Ok(())
}
