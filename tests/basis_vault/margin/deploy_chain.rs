//! The deploy script's side: `scripts/config/basis-vaults.json` is the three vaults the oracle values, at the launch
//! parameters these tests run, and the chain the script's own test deploys on (`scripts/test/basis-vaults.test.ts`).
use crate::common::pyth_account;
use crate::env::{mainnet_params, Asset, Env};
use anchor_lang::prelude::*;
use base64::Engine;
use solana_account::ReadableAccount;
use std::io::Write;
use vanna_oracle::basis::VAULTS;
use vanna_hedging_vault::instructions::VaultParams;

const CONFIG: &str = include_str!("../../../scripts/config/basis-vaults.json");
/// Where the script's test reads the chain (the repository's `target/`, as for the built programs).
const CHAIN_FILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/basis-vault/phoenix-chain.json.gz");

/// Whole units of a decimal string, as the script reads them ("uncapped" is no cap).
fn units(value: &serde_json::Value, decimals: u32) -> u64 {
    match value.as_str().expect("a decimal string") {
        "uncapped" => u64::MAX,
        whole => whole.parse::<u64>().expect("whole units") * 10u64.pow(decimals),
    }
}

fn params_of(spec: &serde_json::Value, asset_decimals: u32) -> VaultParams {
    let bps = |name: &str| spec[name].as_u64().unwrap() as u16;
    let flag = |name: &str| spec[name].as_bool().unwrap();
    VaultParams {
        max_position_usd: units(&spec["maxPositionUsd"], 6),
        max_asset_units: units(&spec["maxAssetUnits"], asset_decimals),
        max_oi_share_bps: bps("maxOiShareBps"),
        max_deposit_usd: units(&spec["maxDepositUsd"], 6),
        slippage_bps: bps("slippageBps"),
        keeper_band_bps: bps("keeperBandBps"),
        max_rebalance_usd: units(&spec["maxRebalanceUsd"], 6),
        margin_bps: bps("marginBps"),
        target_margin_bps: bps("targetMarginBps"),
        deposits_open: flag("depositsOpen"),
    }
}

/// Every vault the script creates is one of the oracle's `VAULTS` (the same asset, so the same address), at the
/// caps `mainnet_params` sets, its share priced with every account its market's index is read from.
#[test]
fn the_deploy_config_is_the_three_vaults_the_oracle_values() {
    let config: serde_json::Value = serde_json::from_str(CONFIG).unwrap();
    let vaults = config["vaults"].as_object().unwrap();
    assert_eq!(vaults.len(), VAULTS.len(), "one entry per allowed vault");
    let v = Env::bare();
    for asset in Asset::ALL {
        let allowed = VAULTS.iter().find(|vault| vault.symbol == asset.symbol()).unwrap();
        let spec = &vaults[asset.symbol()];
        assert_eq!(spec["assetMint"].as_str().unwrap().parse::<Pubkey>().unwrap(), allowed.asset_mint, "{asset:?}");

        let decimals = v.vault(asset).decimals as u32;
        let params = params_of(&spec["params"], decimals);
        let tested = mainnet_params(asset);
        assert_eq!(format!("{params:?}"), format!("{tested:?}"), "{asset:?}: the launch parameters the tests run");

        // The accounts the script passes for the index are exactly the ones the oracle reads it from.
        let index = &spec["index"];
        let mut keys = Vec::new();
        if index["scope"].as_bool() == Some(true) {
            keys.push(vanna_oracle::phoenix::SCOPE_PRICES);
        }
        if let Some(feed) = index["pyth"].as_str() {
            let id: Vec<u8> = (0..32).map(|at| u8::from_str_radix(&feed[2 * at..2 * at + 2], 16).unwrap()).collect();
            keys.push(pyth_account(&id.try_into().unwrap()));
        }
        let market = allowed.market().unwrap();
        assert_eq!(keys, market.index_price.accounts().collect::<Vec<_>>(), "{asset:?} index accounts");

        // A share counts toward borrowing up to the vault's own deposit cap, and only arrives through the vault.
        let share = &spec["share"];
        assert_eq!(units(&share["maxCollateralPerMargin"], 6), tested.max_deposit_usd, "{asset:?} share cap");
        assert_eq!(share["collateral"], true);
        assert_eq!(share["deposit"], false);
    }
}

/// Phoenix, Ember and Hawkeye with the three markets (Phoenix's own LiteSVM fixture), and the vaults' asset mints:
/// the chain before the deploy. Written for the script's test, every account but the runtime's own (sysvars,
/// builtins and features), the vault program (the test deploys it) and the Jupiter stand-in. The test keeps its own
/// copy of any account it already has (the mainnet mints, the SPL programs).
#[test]
fn writes_the_chain_the_deploy_script_is_tested_on() {
    let v = Env::bare();
    let loader = anchor_lang::solana_program::bpf_loader_upgradeable::ID;
    let vault_data = Pubkey::find_program_address(&[vanna_hedging_vault::ID.as_ref()], &loader).0;
    let jupiter = vanna_hedging_vault::state::JUPITER_PROGRAM_ID;
    let jupiter_data = Pubkey::find_program_address(&[jupiter.as_ref()], &loader).0;
    let skip = [vanna_hedging_vault::ID, vault_data, jupiter, jupiter_data];
    let sysvar = pubkey!("Sysvar1111111111111111111111111111111111111");
    let native_loader = pubkey!("NativeLoader1111111111111111111111111111111");
    let feature = pubkey!("Feature111111111111111111111111111111111111");
    let runtime = [sysvar, native_loader, feature];

    let mut accounts: Vec<_> = v
        .ctx
        .svm
        .accounts_db()
        .inner
        .iter()
        .filter(|(key, account)| !skip.contains(key) && !runtime.contains(account.owner()))
        .collect();
    // Program data before its program: a program is loaded from its data as it is written.
    accounts.sort_by_key(|(key, account)| (account.executable(), key.to_string()));
    let written: Vec<_> = accounts
        .iter()
        .map(|(key, account)| {
            serde_json::json!({
                "pubkey": key.to_string(),
                "owner": account.owner().to_string(),
                "lamports": account.lamports(),
                "executable": account.executable(),
                "data": base64::engine::general_purpose::STANDARD.encode(account.data()),
            })
        })
        .collect();
    let clock: Clock = v.ctx.svm.get_sysvar();
    let chain = serde_json::json!({ "slot": clock.slot, "unixTimestamp": clock.unix_timestamp, "accounts": written });

    let phoenix = vanna_hedging_vault::phoenix::PHOENIX_PROGRAM_ID;
    let has = |key: &Pubkey| accounts.iter().any(|(k, _)| *k == key);
    assert!(has(&phoenix) && has(&vanna_hedging_vault::phoenix::PHOENIX_GLOBAL_CONFIG), "Phoenix and its config");
    assert!(has(&v.perp_asset_map) && Asset::ALL.iter().all(|a| has(&v.vault(*a).orderbook)), "the three markets");

    let path = std::path::Path::new(CHAIN_FILE);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut out = flate2::write::GzEncoder::new(std::fs::File::create(path).unwrap(), flate2::Compression::default());
    out.write_all(serde_json::to_string(&chain).unwrap().as_bytes()).unwrap();
    out.finish().unwrap();
    eprintln!("{} accounts to {}", accounts.len(), path.display());
}
