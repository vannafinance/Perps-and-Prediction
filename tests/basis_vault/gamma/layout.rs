//! What the oracle and the validator pin is what the vault program and the venue deploy and take: the three gamma
//! vault addresses, their assets, venue indices and Pyth feeds, the `GammaVault` account layout, and the selectors,
//! account positions and amounts of `gamma_deposit` and `gamma_withdraw`.
use crate::env::Asset;
use crate::harness::*;
use crate::world::UNIT;
use anchor_lang::prelude::*;
use anchor_lang::{Discriminator, Space};
use anchor_spl::associated_token::get_associated_token_address;
use vanna_hedging_vault::state::{GammaVault, GAMMA_VAULT_SEED, SHARE_MINT_SEED};
use vanna_oracle::gamma::{
    allowed_gamma_vault, read_gamma_vault, GAMMA_VAULTS, GAMMA_VAULT_DISCRIMINATOR, GAMMA_VAULT_LEN,
};
use vanna_options::state::{Position, VENUE};

#[test]
fn the_oracle_and_the_validator_name_the_three_gamma_vaults_and_the_venue() {
    assert_eq!(vanna_oracle::gamma::GAMMA_VAULT_SEED, GAMMA_VAULT_SEED);
    assert_eq!(vanna_oracle::gamma::GAMMA_SHARE_MINT_SEED, SHARE_MINT_SEED);
    assert_eq!(vanna_oracle::gamma::OPTIONS_PROGRAM, vanna_hedging_vault::options::OPTIONS_PROGRAM_ID);
    assert_eq!(vanna_oracle::gamma::VENUE, VENUE);
    assert_eq!(vanna_oracle::basis::BASIS_PROGRAM, vanna_hedging_vault::ID);

    let g = GammaWorld::new();
    let venue = g.venue();
    assert_eq!(GAMMA_VAULTS.len(), Asset::ALL.len());
    for asset in Asset::ALL {
        let a = g.gamma(asset);
        let listed = allowed_gamma_vault(&a.gamma_vault).unwrap_or_else(|| panic!("{asset:?} gamma vault listed"));
        assert_eq!(listed.symbol, asset.symbol());
        assert_eq!(listed.asset_mint, a.asset_mint);
        assert_eq!(listed.market().map(|m| m.symbol), Some(asset.symbol()), "its perp is a market a margin trades");
        // The venue lists the asset at the index the oracle pins, on the feed the oracle pins.
        assert_eq!(listed.underlying, underlying(asset));
        assert_eq!(listed.feed_id, feed_id(asset));
        let on_venue = venue.underlyings[usize::from(listed.underlying)];
        assert!(on_venue.listed);
        assert_eq!(on_venue.feed_id, listed.feed_id, "{asset:?}: the venue's feed is the oracle's");
        // The address is the program's PDA for the asset: nobody else can create an account there.
        let (pda, _) = Pubkey::find_program_address(&[GAMMA_VAULT_SEED, a.asset_mint.as_ref()], &vanna_hedging_vault::ID);
        assert_eq!(pda, listed.address);
        // Neither the validator nor the oracle may take a gamma vault for a basis vault, or the reverse.
        assert!(vanna_oracle::basis::allowed_vault(&a.gamma_vault).is_none());
        assert!(allowed_gamma_vault(&g.w.v.vault(asset).basis_vault).is_none());
    }
    assert!(allowed_gamma_vault(&Pubkey::new_unique()).is_none());
}

#[test]
fn the_oracle_reads_the_gamma_vault_account_the_program_writes() {
    assert_eq!(GammaVault::DISCRIMINATOR, GAMMA_VAULT_DISCRIMINATOR);
    assert_eq!(8 + GammaVault::INIT_SPACE, GAMMA_VAULT_LEN);
    let g = GammaWorld::new();
    for asset in Asset::ALL {
        let a = g.gamma(asset);
        let mut account = g.w.v.ctx.svm.get_account(&a.gamma_vault).unwrap();
        assert_eq!(account.data.len(), GAMMA_VAULT_LEN);
        assert_eq!(account.owner, vanna_hedging_vault::ID);
        let state = g.gamma_vault(asset);
        let key = a.gamma_vault;
        let info =
            AccountInfo::new(&key, false, false, &mut account.lamports, &mut account.data, &account.owner, false);
        let view = read_gamma_vault(&info).unwrap_or_else(|e| panic!("{asset:?}: {e:?}"));
        assert_eq!(view.share_mint, state.share_mint);
        assert_eq!(view.share_mint, a.share_mint);
        assert_eq!(view.authority, state.authority);
        assert_eq!(view.usdc_account, state.usdc_account);
        assert_eq!(view.usdc_account, get_associated_token_address(&state.authority, &g.w.usdc));
        assert_eq!(view.trader_account, state.trader_account);
        assert_eq!(view.trader_account, a.trader);
        assert_eq!(view.options_position, state.options_position);
        assert_eq!(view.options_position, Position::address(&state.authority));
        assert_eq!(view.asset_id, state.asset_id);
        assert_eq!(view.allowed.underlying, state.underlying);
        assert_eq!(view.allowed.asset_mint, state.asset_mint);
    }
}

#[test]
fn the_validator_reads_the_instructions_the_program_takes() {
    use vanna_validator::gamma::*;
    assert_eq!(GAMMA_DEPOSIT, vanna_hedging_vault::instruction::GammaDeposit::DISCRIMINATOR);
    assert_eq!(GAMMA_WITHDRAW, vanna_hedging_vault::instruction::GammaWithdraw::DISCRIMINATOR);
    let g = GammaWorld::new();
    let user = Pubkey::new_unique();
    for asset in Asset::ALL {
        let a = g.gamma(asset);
        let deposit = g.deposit_ix(asset, user, 1_234 * UNIT, 7);
        let withdraw = g.withdraw_ix(asset, user, 4_321, 9);
        // The program's own accounts, then Phoenix's trader index (`gti`, `atb`) and the series of every leg.
        let index = g.w.v.gti.len() + g.w.v.atb.len();
        assert_eq!((deposit.accounts.len(), withdraw.accounts.len()), (31 + index, 30 + index));
        for ix in [&deposit, &withdraw] {
            assert_eq!(ix.program_id, vanna_hedging_vault::ID);
            assert!(is_gamma_call(&ix.data));
            assert_eq!(ix.data.len(), 26);
            assert_eq!(ix.accounts[USER as usize].pubkey, user);
            assert!(ix.accounts[USER as usize].is_signer);
            assert_eq!(ix.accounts[GAMMA_VAULT].pubkey, a.gamma_vault);
            assert_eq!(ix.accounts[USER_SHARES as usize].pubkey, get_associated_token_address(&user, &a.share_mint));
            assert_eq!(ix.accounts[USER_USDC as usize].pubkey, get_associated_token_address(&user, &g.w.usdc));
        }
        // The amount where the validator reads it, and the permit it gives.
        assert_eq!(deposit.data[10..18], (1_234 * UNIT).to_le_bytes());
        assert_eq!(withdraw.data[10..18], 4_321u64.to_le_bytes());
        let keys = |ix: &anchor_lang::solana_program::instruction::Instruction| -> Vec<Pubkey> {
            ix.accounts.iter().map(|meta| meta.pubkey).collect()
        };
        let permit = permit_for(&deposit.data, &keys(&deposit)).unwrap();
        assert_eq!(permit.margin_indexes, [USER]);
        assert_eq!((permit.tokens_out, permit.tokens_in), (vec![USER_USDC], vec![USER_SHARES]));
        assert_eq!(permit.max_spent, [1_234 * UNIT]);
        let permit = permit_for(&withdraw.data, &keys(&withdraw)).unwrap();
        assert_eq!((permit.tokens_out, permit.tokens_in), (vec![USER_SHARES], vec![USER_USDC]));
        assert_eq!(permit.max_spent, [4_321]);

        // Short of accounts, a byte more data, or a vault the oracle does not list: no permit.
        let short = keys(&deposit)[..30].to_vec();
        assert!(permit_for(&deposit.data, &short).is_err());
        let mut longer = deposit.data.clone();
        longer.push(0);
        assert!(permit_for(&longer, &keys(&deposit)).is_err());
        let mut elsewhere = keys(&deposit);
        elsewhere[GAMMA_VAULT] = g.w.v.vault(asset).basis_vault;
        assert!(permit_for(&deposit.data, &elsewhere).is_err());
    }
    // Every other gamma instruction is not a gamma call the validator permits.
    for selector in [
        vanna_hedging_vault::instruction::RequestGammaWithdrawal::DISCRIMINATOR,
        vanna_hedging_vault::instruction::ClaimGammaWithdrawal::DISCRIMINATOR,
        vanna_hedging_vault::instruction::CancelGammaWithdrawal::DISCRIMINATOR,
        vanna_hedging_vault::instruction::GammaExitProRata::DISCRIMINATOR,
        vanna_hedging_vault::instruction::GammaWriteCalls::DISCRIMINATOR,
        vanna_hedging_vault::instruction::GammaHedge::DISCRIMINATOR,
        vanna_hedging_vault::instruction::GammaMoveMargin::DISCRIMINATOR,
    ] {
        assert!(!is_gamma_call(selector));
    }
}

const DEPLOY_CONFIG: &str = include_str!("../../../scripts/config/gamma-vaults.json");

/// Whole (or decimal) units of a string, in `decimals` places, as the deploy script reads them.
fn units(value: &serde_json::Value, decimals: u32) -> u64 {
    let text = value.as_str().expect("a decimal string");
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    assert!(fraction.len() <= decimals as usize, "{text}: too many decimals");
    let padded = format!("{whole}{fraction:0<width$}", width = decimals as usize);
    padded.parse().expect("units")
}

fn deploy_params(spec: &serde_json::Value) -> vanna_hedging_vault::state::GammaParams {
    let small = |name: &str| spec[name].as_u64().unwrap_or_else(|| panic!("{name}")) as u16;
    vanna_hedging_vault::state::GammaParams {
        max_calls: units(&spec["maxCalls"], 6),
        call_collateral_bps: small("callCollateralBps"),
        min_strike_bps: small("minStrikeBps"),
        max_strike_bps: small("maxStrikeBps"),
        max_expiry_secs: spec["maxExpirySecs"].as_u64().unwrap() as u32,
        min_premium_bps: small("minPremiumBps"),
        option_band_bps: small("optionBandBps"),
        min_idle_bps: small("minIdleBps"),
        max_deposit_usd: units(&spec["maxDepositUsd"], 6),
        max_nav_usd: units(&spec["maxNavUsd"], 6),
        keeper_band_bps: small("keeperBandBps"),
        max_rebalance_usd: units(&spec["maxRebalanceUsd"], 6),
        margin_bps: small("marginBps"),
        deposits_open: spec["depositsOpen"].as_bool().unwrap(),
    }
}

/// Every vault the deploy script creates is one of the oracle's `GAMMA_VAULTS`: the same asset (so the same address),
/// the venue index and feed the oracle pins, its share priced with every account its market's index is read from, and
/// launch caps the program takes.
#[test]
fn the_deploy_config_is_the_three_gamma_vaults_the_oracle_values() {
    let config: serde_json::Value = serde_json::from_str(DEPLOY_CONFIG).unwrap();
    let vaults = config["vaults"].as_object().unwrap();
    assert_eq!(vaults.len(), GAMMA_VAULTS.len(), "one entry per allowed gamma vault");
    let mut g = GammaWorld::new();
    for asset in Asset::ALL {
        let allowed = GAMMA_VAULTS.iter().find(|vault| vault.symbol == asset.symbol()).unwrap();
        let spec = &vaults[asset.symbol()];
        assert_eq!(spec["assetMint"].as_str().unwrap().parse::<Pubkey>().unwrap(), allowed.asset_mint, "{asset:?}");
        assert_eq!(spec["underlying"].as_u64().unwrap(), u64::from(allowed.underlying), "{asset:?} venue index");
        let feed: String = allowed.feed_id.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(spec["feed"].as_str().unwrap(), feed, "{asset:?} venue feed");

        // The accounts the script passes for the index are exactly the ones the oracle reads it from.
        let index = &spec["index"];
        let mut keys = Vec::new();
        if index["scope"].as_bool() == Some(true) {
            keys.push(vanna_oracle::phoenix::SCOPE_PRICES);
        }
        if let Some(feed) = index["pyth"].as_str() {
            let id: Vec<u8> = (0..32).map(|at| u8::from_str_radix(&feed[2 * at..2 * at + 2], 16).unwrap()).collect();
            keys.push(crate::common::pyth_account(&id.try_into().unwrap()));
        }
        let market = allowed.market().unwrap();
        assert_eq!(keys, market.index_price.accounts().collect::<Vec<_>>(), "{asset:?} index accounts");

        // The launch caps go through the program's own checks.
        let params = deploy_params(&spec["params"]);
        g.update_gamma_vault(asset, params).unwrap_or_else(|l| panic!("{asset:?} launch caps:\n{}", l.join("\n")));
        assert_eq!(format!("{:?}", g.gamma_vault(asset).params), format!("{params:?}"));

        // A share counts toward borrowing up to the vault's own deposit cap, and only arrives through the vault.
        let share = &spec["share"];
        assert_eq!(units(&share["maxCollateralPerMargin"], 6), params.max_deposit_usd, "{asset:?} share cap");
        assert_eq!(share["collateral"], true);
        assert_eq!(share["deposit"], false);
    }
}
