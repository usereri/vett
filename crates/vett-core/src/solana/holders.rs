//! Onchain holder analysis for tokens CoinGecko hasn't indexed holders for yet.
//!
//! - Concentration: the largest token accounts, resolved to their owners. Owners that
//!   are program-derived addresses (off the ed25519 curve: pool vaults, bonding curves,
//!   lockers) hold liquidity, not a person's tokens, so they are excluded.
//! - Developer holding: the developer wallet's actual balance of the mint.

use std::collections::HashMap;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::json;
use solana_pubkey::Pubkey;

use super::rpc::{CallOpts, RpcError, SolanaRpc};

#[derive(Debug, Clone, Serialize)]
pub struct OwnerShare {
    pub owner: String,
    pub pct: f64,
    /// Off-curve owner (a program account such as a pool vault or bonding curve).
    pub program_owned: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Concentration {
    /// Top-10 wallet owners' share of supply, program-owned accounts excluded.
    pub top10_pct: f64,
    pub top1_pct: f64,
    /// Share of supply held by program-owned accounts among the largest accounts.
    pub program_owned_pct: f64,
    pub owners: Vec<OwnerShare>,
}

#[derive(Deserialize)]
struct ParsedTokenAccount {
    parsed: Parsed,
}
#[derive(Deserialize)]
struct Parsed {
    info: ParsedInfo,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ParsedInfo {
    owner: String,
    token_amount: TokenAmount,
}
#[derive(Deserialize)]
struct TokenAmount {
    amount: String,
}

pub fn is_program_owned(owner: &str) -> bool {
    Pubkey::from_str(owner).map(|p| !p.is_on_curve()).unwrap_or(false)
}

/// Concentration from the 20 largest token accounts. `supply` is the raw mint supply.
pub async fn concentration(rpc: &SolanaRpc, mint: &str, supply: u64) -> Result<Concentration, RpcError> {
    if supply == 0 {
        return Err(RpcError::Decode("zero supply".into()));
    }
    let largest = rpc.get_token_largest_accounts(mint).await?;
    let addrs: Vec<&str> = largest.iter().map(|a| a.address.as_str()).collect();

    #[derive(Deserialize)]
    struct Acc {
        data: ParsedTokenAccount,
    }
    #[derive(Deserialize)]
    struct Resp {
        value: Vec<Option<Acc>>,
    }
    let r: Resp = rpc
        .call("getMultipleAccounts", json!([addrs, { "encoding": "jsonParsed", "commitment": "confirmed" }]), CallOpts::default())
        .await?;

    // Sum per owner (one wallet can hold several token accounts).
    let mut per_owner: HashMap<String, u128> = HashMap::new();
    for acc in r.value.into_iter().flatten() {
        let amount = acc.data.parsed.info.token_amount.amount.parse::<u128>().unwrap_or(0);
        *per_owner.entry(acc.data.parsed.info.owner).or_default() += amount;
    }
    let mut owners: Vec<OwnerShare> = per_owner
        .into_iter()
        .map(|(owner, amt)| OwnerShare { program_owned: is_program_owned(&owner), pct: amt as f64 / supply as f64 * 100.0, owner })
        .collect();
    owners.sort_by(|a, b| b.pct.total_cmp(&a.pct));

    let wallets: Vec<&OwnerShare> = owners.iter().filter(|o| !o.program_owned).collect();
    Ok(Concentration {
        top10_pct: wallets.iter().take(10).map(|o| o.pct).sum(),
        top1_pct: wallets.first().map(|o| o.pct).unwrap_or(0.0),
        program_owned_pct: owners.iter().filter(|o| o.program_owned).map(|o| o.pct).sum(),
        owners,
    })
}

/// Raw balance of `mint` held by `owner` across all its token accounts (both token programs).
pub async fn owner_balance(rpc: &SolanaRpc, owner: &str, mint: &str) -> Result<u128, RpcError> {
    #[derive(Deserialize)]
    struct Item {
        account: Acc,
    }
    #[derive(Deserialize)]
    struct Acc {
        data: ParsedTokenAccount,
    }
    #[derive(Deserialize)]
    struct Resp {
        value: Vec<Item>,
    }
    let r: Resp = rpc
        .call(
            "getTokenAccountsByOwner",
            json!([owner, { "mint": mint }, { "encoding": "jsonParsed", "commitment": "confirmed" }]),
            CallOpts::default(),
        )
        .await?;
    Ok(r.value.iter().map(|i| i.account.data.parsed.info.token_amount.amount.parse::<u128>().unwrap_or(0)).sum())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_program_owned_addresses() {
        // A PDA (USDC's metadata account) is off-curve; a normal wallet key is on-curve.
        assert!(is_program_owned("5x38Kp4hvdomTCnCrAny4UtMUt5rQBdB6px2K1Ui45Wq"));
        assert!(!is_program_owned("BJE5MMbqXjVwjAF7oxwPYXnTXDyspzZyt4vwenNw5ruG"));
    }
}
