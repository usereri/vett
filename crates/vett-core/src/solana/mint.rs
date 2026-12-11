//! SPL Token / Token-2022 mint parsing.
//!
//! Base mint is 82 bytes:
//! ```text
//!   0..4    mintAuthority COption tag (u32 LE)
//!   4..36   mintAuthority pubkey (if tag = 1)
//!   36..44  supply (u64 LE)
//!   44      decimals (u8)
//!   45      isInitialized (bool)
//!   46..50  freezeAuthority COption tag (u32 LE)
//!   50..82  freezeAuthority pubkey (if tag = 1)
//! ```
//! Token-2022 with extensions pads the base struct to 165 bytes, then a 1-byte
//! AccountType (1 = Mint) and TLV entries (u16 type, u16 length, value).

use serde::Serialize;

pub const TOKEN_PROGRAM: &str = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
pub const TOKEN_2022_PROGRAM: &str = "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TokenProgram {
    SplToken,
    Token2022,
}

impl TokenProgram {
    pub fn from_owner(owner: &str) -> Option<Self> {
        match owner {
            TOKEN_PROGRAM => Some(Self::SplToken),
            TOKEN_2022_PROGRAM => Some(Self::Token2022),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SplToken => "spl-token",
            Self::Token2022 => "token-2022",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedExtension {
    pub type_id: u16,
    pub name: String,
    pub value: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct MintState {
    pub mint_authority: Option<String>,
    pub freeze_authority: Option<String>,
    pub supply: u64,
    pub decimals: u8,
    pub is_initialized: bool,
    pub extensions: Vec<ParsedExtension>,
}

impl MintState {
    pub fn extension_names(&self) -> Vec<&str> {
        self.extensions.iter().map(|e| e.name.as_str()).collect()
    }
    pub fn has_extension(&self, name: &str) -> bool {
        self.extensions.iter().any(|e| e.name == name)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MintError {
    #[error("account data is too short to be a token mint ({0} bytes)")]
    TooShort(usize),
}

pub fn extension_name(type_id: u16) -> Option<&'static str> {
    Some(match type_id {
        1 => "TransferFeeConfig",
        2 => "TransferFeeAmount",
        3 => "MintCloseAuthority",
        4 => "ConfidentialTransferMint",
        5 => "ConfidentialTransferAccount",
        6 => "DefaultAccountState",
        7 => "ImmutableOwner",
        8 => "MemoTransfer",
        9 => "NonTransferable",
        10 => "InterestBearingConfig",
        11 => "CpiGuard",
        12 => "PermanentDelegate",
        13 => "NonTransferableAccount",
        14 => "TransferHook",
        15 => "TransferHookAccount",
        16 => "ConfidentialTransferFeeConfig",
        17 => "ConfidentialTransferFeeAmount",
        18 => "MetadataPointer",
        19 => "TokenMetadata",
        20 => "GroupPointer",
        21 => "TokenGroup",
        22 => "GroupMemberPointer",
        23 => "TokenGroupMember",
        24 => "ConfidentialMintBurn",
        25 => "ScaledUiAmountConfig",
        26 => "PausableConfig",
        27 => "PausableAccount",
        _ => return None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RiskLevel {
    Fail,
    Warn,
}

#[derive(Debug, Clone, Copy)]
pub struct ExtensionRisk {
    pub points: i32,
    pub level: RiskLevel,
    pub detail: &'static str,
}

/// Token-2022 extensions with real holder impact, and what they cost the score.
pub fn extension_risk(name: &str) -> Option<ExtensionRisk> {
    use RiskLevel::*;
    Some(match name {
        "PermanentDelegate" => ExtensionRisk {
            points: -20,
            level: Fail,
            detail: "A permanent delegate can transfer or burn tokens out of any holder's account.",
        },
        "DefaultAccountState" => ExtensionRisk {
            points: -15,
            level: Fail,
            detail: "New token accounts start restricted (often frozen until the issuer approves them).",
        },
        "NonTransferable" => ExtensionRisk { points: -10, level: Fail, detail: "Tokens cannot be transferred, so they cannot be sold." },
        "PausableConfig" => ExtensionRisk { points: -10, level: Warn, detail: "A pause authority can halt all transfers at any time." },
        "TransferHook" => {
            ExtensionRisk { points: -8, level: Warn, detail: "A custom program runs on every transfer and can block or tax it." }
        }
        "MintCloseAuthority" => ExtensionRisk { points: -4, level: Warn, detail: "An authority can close the mint account." },
        "TransferFeeConfig" => ExtensionRisk { points: -4, level: Warn, detail: "Transfers can be taxed by a fee the authority controls." },
        _ => return None,
    })
}

pub fn walk_tlv(data: &[u8], start: usize) -> Option<Vec<ParsedExtension>> {
    let mut out = Vec::new();
    let mut off = start;
    while off + 4 <= data.len() {
        let type_id = u16::from_le_bytes([data[off], data[off + 1]]);
        let len = u16::from_le_bytes([data[off + 2], data[off + 3]]) as usize;
        if type_id == 0 && len == 0 {
            break; // trailing padding
        }
        if type_id > 32 || off + 4 + len > data.len() {
            return None;
        }
        let name = extension_name(type_id).map(str::to_string).unwrap_or_else(|| format!("Extension#{type_id}"));
        out.push(ParsedExtension { type_id, name, value: data[off + 4..off + 4 + len].to_vec() });
        off += 4 + len;
    }
    // Anything left over must be zero padding, otherwise the walk was bogus.
    if data[off.min(data.len())..].iter().any(|&b| b != 0) {
        return None;
    }
    Some(out)
}

pub fn parse_extensions(data: &[u8]) -> Vec<ParsedExtension> {
    if data.len() <= 82 {
        return Vec::new();
    }
    // Padded layout (AccountType at 165) is the norm; some mints put it right after the 82-byte base.
    for type_index in [165usize, 82] {
        if data.len() > type_index
            && data[type_index] == 1
            && let Some(parsed) = walk_tlv(data, type_index + 1)
            && !parsed.is_empty()
        {
            return parsed;
        }
    }
    Vec::new()
}

fn pubkey_at(data: &[u8], start: usize) -> String {
    bs58::encode(&data[start..start + 32]).into_string()
}

pub fn parse_mint(data: &[u8]) -> Result<MintState, MintError> {
    if data.len() < 82 {
        return Err(MintError::TooShort(data.len()));
    }
    let u32_at = |i: usize| u32::from_le_bytes(data[i..i + 4].try_into().expect("4 bytes"));
    Ok(MintState {
        mint_authority: (u32_at(0) == 1).then(|| pubkey_at(data, 4)),
        supply: u64::from_le_bytes(data[36..44].try_into().expect("8 bytes")),
        decimals: data[44],
        is_initialized: data[45] == 1,
        freeze_authority: (u32_at(46) == 1).then(|| pubkey_at(data, 50)),
        extensions: parse_extensions(data),
    })
}

/// Supply with decimals applied, thousands separators, up to 4 fractional digits.
pub fn format_supply(raw: u64, decimals: u8) -> String {
    let divisor = 10u128.pow(decimals as u32);
    let (whole, frac) = (raw as u128 / divisor, raw as u128 % divisor);
    let digits = whole.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    if decimals == 0 || frac == 0 {
        return grouped;
    }
    let frac_str = format!("{:0width$}", frac, width = decimals as usize);
    let frac_str = frac_str[..frac_str.len().min(4)].trim_end_matches('0');
    if frac_str.is_empty() { grouped } else { format!("{grouped}.{frac_str}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_supply() {
        assert_eq!(format_supply(1_234_567_890_000, 6), "1,234,567.89");
        assert_eq!(format_supply(100, 0), "100");
        assert_eq!(format_supply(1_000_000, 6), "1");
    }

    #[test]
    fn rejects_short_data() {
        assert!(parse_mint(&[0u8; 40]).is_err());
    }
}
