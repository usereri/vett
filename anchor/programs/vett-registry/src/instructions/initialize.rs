use anchor_lang::prelude::*;

use crate::{constants::*, state::Registry};

#[derive(Accounts)]
pub struct Initialize<'info> {
    /// Pays for the registry and becomes its authority.
    #[account(mut)]
    pub authority: Signer<'info>,
    #[account(
        init,
        payer = authority,
        space = 8 + Registry::INIT_SPACE,
        seeds = [REGISTRY_SEED],
        bump
    )]
    pub registry: Account<'info, Registry>,
    pub system_program: Program<'info, System>,
}

pub fn handle_initialize(ctx: Context<Initialize>) -> Result<()> {
    let r = &mut ctx.accounts.registry;
    r.authority = ctx.accounts.authority.key();
    r.batch_count = 0;
    r.verdict_count = 0;
    r.bump = ctx.bumps.registry;
    Ok(())
}
