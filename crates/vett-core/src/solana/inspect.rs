//! Onchain mint inspection that records every value as a Fact (source: RPC, linked to Solscan).

use super::metadata::{TokenMetadata, read_metadata};
use super::mint::{MintState, TokenProgram, format_supply, parse_mint};
use super::rpc::{RpcError, SolanaRpc};
use crate::facts::{FactSet, Source, SourceKind, Unit, links};

#[derive(Debug, Clone)]
pub struct MintInspection {
    pub mint: String,
    pub program: TokenProgram,
    pub state: MintState,
    pub metadata: TokenMetadata,
}

#[derive(Debug, thiserror::Error)]
pub enum InspectError {
    #[error("{0:?} is not a valid Solana address")]
    InvalidAddress(String),
    #[error("mint account {0} not found on Solana mainnet")]
    NotFound(String),
    #[error("account {mint} is owned by {owner}, not a token program")]
    NotAMint { mint: String, owner: String },
    #[error(transparent)]
    Rpc(#[from] RpcError),
    #[error(transparent)]
    Mint(#[from] super::mint::MintError),
}

pub async fn inspect_mint(rpc: &SolanaRpc, mint: &str, facts: Option<&mut FactSet>) -> Result<MintInspection, InspectError> {
    let mint = mint.trim();
    if <solana_pubkey::Pubkey as std::str::FromStr>::from_str(mint).is_err() {
        return Err(InspectError::InvalidAddress(mint.to_string()));
    }
    let account = rpc.get_account_info(mint).await?.ok_or_else(|| InspectError::NotFound(mint.to_string()))?;
    let program = TokenProgram::from_owner(&account.owner)
        .ok_or_else(|| InspectError::NotAMint { mint: mint.into(), owner: account.owner.clone() })?;
    let state = parse_mint(&account.data)?;
    let metadata = read_metadata(rpc, mint, &state.extensions).await;

    if let Some(fs) = facts {
        let src =
            Source::new(SourceKind::Rpc, "Solana mint account (getAccountInfo)", links::solscan_token(mint)).endpoint("getAccountInfo");
        fs.add("mint.program", program.as_str(), src.clone(), Some(Unit::Text));
        let auth_src = |a: &Option<String>| a.as_deref().map(|a| src.with_url(links::solscan_account(a))).unwrap_or_else(|| src.clone());
        fs.add("mint.mint_authority", &state.mint_authority, auth_src(&state.mint_authority), Some(Unit::Address));
        fs.add("mint.freeze_authority", &state.freeze_authority, auth_src(&state.freeze_authority), Some(Unit::Address));
        fs.add("mint.supply", format_supply(state.supply, state.decimals), src.clone(), Some(Unit::Text));
        fs.add("mint.decimals", state.decimals, src.clone(), Some(Unit::Count));
        fs.add("mint.extensions", state.extension_names(), src, Some(Unit::Text));
    }
    Ok(MintInspection { mint: mint.to_string(), program, state, metadata })
}
