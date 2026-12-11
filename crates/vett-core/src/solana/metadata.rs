//! Token name/symbol from Metaplex metadata or the Token-2022 TokenMetadata extension (best effort).

use std::str::FromStr;

use serde::Serialize;
use solana_pubkey::Pubkey;

use super::mint::ParsedExtension;
use super::rpc::SolanaRpc;

pub const METADATA_PROGRAM: &str = "metaqbxxUerdq28cj1RbAWkYQm3ybzjb6a8bt518x1s";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum MetadataSource {
    Metaplex,
    Token2022,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct TokenMetadata {
    pub name: Option<String>,
    pub symbol: Option<String>,
    pub source: Option<MetadataSource>,
}

fn trim_zeros(b: &[u8]) -> String {
    String::from_utf8_lossy(b).trim_end_matches('\0').trim().to_string()
}

fn read_u32(b: &[u8], off: usize) -> Option<usize> {
    b.get(off..off + 4).map(|s| u32::from_le_bytes(s.try_into().expect("4 bytes")) as usize)
}

/// Metaplex metadata: key(1) + updateAuthority(32) + mint(32), then u32-length-prefixed fixed-width strings.
pub fn parse_metaplex_metadata(data: &[u8]) -> Option<(String, String)> {
    let name_len = read_u32(data, 65)?;
    if name_len > 32 {
        return None;
    }
    let name = trim_zeros(data.get(69..69 + name_len)?);
    let sym_len = read_u32(data, 101)?;
    if sym_len > 10 {
        return None;
    }
    let symbol = trim_zeros(data.get(105..105 + sym_len)?);
    (!name.is_empty() || !symbol.is_empty()).then_some((name, symbol))
}

/// Token-2022 TokenMetadata extension: updateAuthority(32) + mint(32), then u32-length-prefixed name, symbol, uri.
pub fn parse_token2022_metadata(ext: &ParsedExtension) -> Option<(String, String)> {
    let v = &ext.value;
    let mut off = 64;
    let mut read_str = || -> Option<String> {
        let len = read_u32(v, off)?;
        off += 4;
        let s = trim_zeros(v.get(off..off + len)?);
        off += len;
        Some(s)
    };
    let name = read_str()?;
    let symbol = read_str()?;
    (!name.is_empty() || !symbol.is_empty()).then_some((name, symbol))
}

pub fn metadata_pda(mint: &str) -> Option<Pubkey> {
    let program = Pubkey::from_str(METADATA_PROGRAM).ok()?;
    let mint = Pubkey::from_str(mint).ok()?;
    let (pda, _) = Pubkey::find_program_address(&[b"metadata", program.as_ref(), mint.as_ref()], &program);
    Some(pda)
}

pub async fn read_metadata(rpc: &SolanaRpc, mint: &str, extensions: &[ParsedExtension]) -> TokenMetadata {
    if let Some(pda) = metadata_pda(mint) {
        if let Ok(Some(info)) = rpc.get_account_info(&pda.to_string()).await {
            if info.owner == METADATA_PROGRAM {
                if let Some((name, symbol)) = parse_metaplex_metadata(&info.data) {
                    return TokenMetadata { name: Some(name), symbol: Some(symbol), source: Some(MetadataSource::Metaplex) };
                }
            }
        }
    }
    if let Some(ext) = extensions.iter().find(|e| e.type_id == 19) {
        if let Some((name, symbol)) = parse_token2022_metadata(ext) {
            return TokenMetadata { name: Some(name), symbol: Some(symbol), source: Some(MetadataSource::Token2022) };
        }
    }
    TokenMetadata::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_known_metadata_pda() {
        // USDC's Metaplex metadata account.
        let pda = metadata_pda("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v").unwrap();
        assert_eq!(pda.to_string(), "5x38Kp4hvdomTCnCrAny4UtMUt5rQBdB6px2K1Ui45Wq");
    }
}
