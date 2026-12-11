//! Parser tests against raw mint accounts captured live from mainnet
//! (`vett spike mint --save` refreshes them).

use base64::Engine;
use serde::Deserialize;
use vett_core::solana::metadata::parse_token2022_metadata;
use vett_core::solana::mint::{TokenProgram, extension_risk, format_supply, parse_mint};

#[derive(Deserialize)]
struct Fixture {
    mint: String,
    owner: String,
    data: String,
}

fn load(name: &str) -> (Fixture, Vec<u8>) {
    let path = format!("{}/tests/fixtures/mint-{name}.json", env!("CARGO_MANIFEST_DIR"));
    let f: Fixture = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let bytes = base64::engine::general_purpose::STANDARD.decode(&f.data).unwrap();
    (f, bytes)
}

#[test]
fn usdc_has_live_authorities_and_no_extensions() {
    let (f, data) = load("usdc");
    assert_eq!(TokenProgram::from_owner(&f.owner), Some(TokenProgram::SplToken));
    let m = parse_mint(&data).unwrap();
    assert_eq!(m.mint_authority.as_deref(), Some("BJE5MMbqXjVwjAF7oxwPYXnTXDyspzZyt4vwenNw5ruG"));
    assert_eq!(m.freeze_authority.as_deref(), Some("7dGbd2QZcCKcTndnHcTL8q7SMVXAkp688NTQYwrRCrar"));
    assert_eq!(m.decimals, 6);
    assert!(m.is_initialized);
    assert!(m.extensions.is_empty());
}

#[test]
fn pyusd_token2022_extensions_and_metadata() {
    let (f, data) = load("pyusd");
    assert_eq!(f.mint, "2b1kV6DkPAnxd5ixfnxCpjxmKwqjjaYmCZfHsFu24GXo");
    assert_eq!(TokenProgram::from_owner(&f.owner), Some(TokenProgram::Token2022));
    let m = parse_mint(&data).unwrap();
    assert_eq!(
        m.extension_names(),
        vec![
            "MintCloseAuthority",
            "PermanentDelegate",
            "TransferFeeConfig",
            "ConfidentialTransferMint",
            "ConfidentialTransferFeeConfig",
            "TransferHook",
            "MetadataPointer",
            "TokenMetadata"
        ]
    );
    let risky: i32 = m.extensions.iter().filter_map(|e| extension_risk(&e.name)).map(|r| r.points).sum();
    assert_eq!(risky, -4 - 20 - 4 - 8);
    let meta = m.extensions.iter().find(|e| e.type_id == 19).unwrap();
    assert_eq!(parse_token2022_metadata(meta), Some(("PayPal USD".to_string(), "PYUSD".to_string())));
}

#[test]
fn memecoins_have_revoked_authorities() {
    for (name, decimals) in [("bonk", 5u8), ("wif", 6), ("jup", 6)] {
        let (_, data) = load(name);
        let m = parse_mint(&data).unwrap();
        assert!(m.mint_authority.is_none(), "{name} mint authority");
        assert!(m.freeze_authority.is_none(), "{name} freeze authority");
        assert_eq!(m.decimals, decimals, "{name} decimals");
        assert!(!format_supply(m.supply, m.decimals).is_empty());
    }
}
