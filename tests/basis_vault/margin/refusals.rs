//! What a margin may not do with the vaults, and what the oracle will not price. The validator allows `deposit` and
//! `withdraw` (paid in USDC) into the three listed vaults and nothing else; the core keeps every token the call moves
//! inside the margin; the oracle prices a share only from a listed vault and every account it names.
use crate::common::*;
use crate::env::{default_params, Asset, Env, BTC_MINT};
use crate::world::*;
use anchor_lang::prelude::*;
use anchor_lang::solana_program::instruction::{AccountMeta, Instruction};
use anchor_lang::InstructionData;
use solana_signer::Signer as SvmSigner;
use vanna_credit_layer::errors::VannaError;
use vanna_oracle::OracleError;
use vanna_hedging_vault::instruction as vault_ix;
use vanna_hedging_vault::swap::Sell;
use vanna_validator::basis::{ASSET_MINT, BASIS_VAULT, USER_ASSET, USER_SHARES, USER_USDC};
use vanna_validator::ValidatorError;

/// A world, and a margin holding `asset`'s shares from a $10,000 deposit, with $10,000 of USDC left.
fn holder(w: &mut World, asset: Asset) -> (Margin, u64) {
    let m = w.margin(20_000 * UNIT);
    w.deposit(&m, asset, 10_000 * UNIT).unwrap_or_else(|e| panic!("{asset:?}: {:#?}", e.meta.logs));
    let shares = w.share_vault(&m, asset);
    (m, shares)
}

#[test]
fn an_exit_paid_in_the_asset_itself_is_refused() {
    let mut w = World::new();
    for asset in Asset::ALL {
        let (m, shares) = holder(&mut w, asset);
        // `exit_in_kind`: the asset would leave to an account the margin does not value.
        let call = w.v.exit_in_kind_ix(asset, m.margin, shares, true);
        assert_custom_error(w.run(&m, asset, &call), validator_error(ValidatorError::CallNotAllowed));
        // `withdraw` with no route pays in kind too.
        let call = w.v.withdraw_ix_with(asset, m.margin, shares, 0, None);
        assert_custom_error(w.run(&m, asset, &call), validator_error(ValidatorError::CallNotAllowed));
        // With a route, but naming an account for the asset.
        let mut call = w.withdraw_call(&m, asset, shares, 0);
        call.accounts[USER_ASSET].pubkey = Env::ata(&m.margin, &w.v.vault(asset).asset_mint);
        assert_custom_error(w.run(&m, asset, &call), validator_error(ValidatorError::InvalidCallAccounts));
        assert_eq!(w.share_vault(&m, asset), shares, "nothing left the margin");
    }
}

#[test]
fn the_keepers_and_the_admins_instructions_are_refused() {
    let mut w = World::new();
    let (m, _) = holder(&mut w, Asset::Eth);
    let call = w.deposit_call(&m, Asset::Eth, 1_000 * UNIT, 0);
    let refused = [
        vault_ix::Rebalance { gti: 1, atb: 1, buy_asset: true, asset_amount: 1, usdc_amount: 1 }.data(),
        vault_ix::SetDepositsOpen { open: false }.data(),
        vault_ix::UpdateVault { params: default_params() }.data(),
        vault_ix::SyncPhoenixAccounts {}.data(),
        vault_ix::ExitInKind { gti: 1, atb: 1, shares: 1 }.data(),
        vec![],
        vec![0; 4],
    ];
    for data in refused {
        let ix = Instruction { data, ..call.clone() };
        assert_custom_error(w.run(&m, Asset::Eth, &ix), validator_error(ValidatorError::CallNotAllowed));
    }
    // A deposit or withdrawal whose route does not end the data is refused too.
    let mut ix = call.clone();
    ix.data.push(0);
    assert_custom_error(w.run(&m, Asset::Eth, &ix), validator_error(ValidatorError::CallNotAllowed));
    // As is one with too few accounts.
    let mut ix = call.clone();
    ix.accounts.truncate(31);
    assert_custom_error(w.run(&m, Asset::Eth, &ix), validator_error(ValidatorError::WrongAccountCount));
}

#[test]
fn only_the_three_listed_vaults_are_allowed() {
    let mut w = World::new();
    // A fourth vault of the same program: another token hedged on ETH's market.
    let mint = w.v.new_spot_mint("unlisted-eth", 8);
    w.v.try_create_vault_on(mint, Asset::Eth, |_| {}).unwrap_or_else(|logs| panic!("{}", logs.join("\n")));
    let other = w.v.spot_vault_on(mint, Asset::Eth, 0);
    let (m, _) = holder(&mut w, Asset::Eth);
    let mut call = w.deposit_call(&m, Asset::Eth, 1_000 * UNIT, 0);
    call.accounts[BASIS_VAULT].pubkey = other.basis_vault;
    assert_custom_error(w.run(&m, Asset::Eth, &call), validator_error(ValidatorError::VaultNotAllowed));
    // A listed vault with another asset named.
    let mut call = w.deposit_call(&m, Asset::Eth, 1_000 * UNIT, 0);
    call.accounts[ASSET_MINT].pubkey = BTC_MINT;
    assert_custom_error(w.run(&m, Asset::Eth, &call), validator_error(ValidatorError::InvalidCallAccounts));
    // And its share is no token a margin may hold, nor one the oracle prices.
    let a = w.admin.pubkey();
    let admin = w.admin.insecure_clone();
    let mut keys = w.vault_keys(Asset::Eth);
    keys.extend([other.basis_vault, other.share_mint, other.trader]);
    let ix = ix_set_price_source_as(
        &a,
        &other.share_mint,
        SourceKind::PhoenixBasis,
        basis_oracle(&other.basis_vault),
        &keys,
    );
    assert_custom_error(w.send_v0(&admin, &[compute_budget(), ix]), oracle_error(OracleError::InvalidBasisVault));
}

#[test]
fn the_shares_and_the_usdc_stay_the_margins_own() {
    let mut w = World::new();
    let (m, shares) = holder(&mut w, Asset::Eth);
    let other = w.margin(10_000 * UNIT);
    let share_mint = w.share_mint(Asset::Eth);
    let thief = w.wallet(0);
    let t = thief.pubkey();
    w.send(&thief, &[ix_create_vault(&t, &t, &share_mint, &anchor_spl::token::ID)]).unwrap();
    // The shares paid to someone else's account.
    let mut call = w.deposit_call(&m, Asset::Eth, 1_000 * UNIT, 0);
    call.accounts[USER_SHARES as usize].pubkey = Env::ata(&t, &share_mint);
    assert_vanna_error(w.run(&m, Asset::Eth, &call), VannaError::InvalidCallAccounts);
    // USDC taken from another margin's vault.
    let mut call = w.deposit_call(&m, Asset::Eth, 1_000 * UNIT, 0);
    call.accounts[USER_USDC as usize].pubkey = margin_vault_ata(&other.margin, &w.usdc);
    assert_vanna_error(w.run(&m, Asset::Eth, &call), VannaError::InvalidCallAccounts);
    // Someone else in the user's place.
    let mut call = w.withdraw_call(&m, Asset::Eth, shares, 0);
    call.accounts[0] = AccountMeta::new(t, false);
    assert_vanna_error(w.run(&m, Asset::Eth, &call), VannaError::InvalidCallAccounts);
    // A swap route naming the margin as the swap's authority: the vault pins the route's authority to its own and
    // never signs for anyone else.
    let mut route = w.v.mock_route(Asset::Eth, Sell::Usdc, 500 * UNIT, 1);
    route.metas[2] = AccountMeta::new_readonly(m.margin, false);
    route.metas[3] = AccountMeta::new(margin_vault_ata(&m.margin, &w.usdc), false);
    let call = w.v.deposit_ix_with(Asset::Eth, m.margin, 1_000 * UNIT, 0, route);
    assert!(w.run(&m, Asset::Eth, &call).is_err());
    assert_eq!(w.share_vault(&m, Asset::Eth), shares);
    assert_eq!(w.usdc_vault(&m), 10_000 * UNIT);
    assert_eq!(w.usdc_vault(&other), 10_000 * UNIT);
}

#[test]
fn the_oracle_prices_a_share_only_from_its_own_listed_vault() {
    let mut w = World::new();
    let a = w.admin.pubkey();
    let admin = w.admin.insecure_clone();
    let eth_share = w.share_mint(Asset::Eth);
    let btc_vault = w.v.vault(Asset::Btc).basis_vault;
    let mut keys = w.vault_keys(Asset::Eth);
    keys.extend(w.vault_keys(Asset::Btc));
    let set = |w: &mut World, mint: Pubkey, config: OracleConfig| {
        let ix = ix_set_price_source_as(&a, &mint, SourceKind::PhoenixBasis, config, &keys);
        w.send_v0(&admin, &[compute_budget(), ix])
    };
    // ETH's share priced from BTC's vault.
    assert_custom_error(set(&mut w, eth_share, basis_oracle(&btc_vault)), oracle_error(OracleError::InvalidBasisVault));
    // USDC priced as if it were a share.
    let usdc = w.usdc;
    let eth_vault = w.v.vault(Asset::Eth).basis_vault;
    assert_custom_error(set(&mut w, usdc, basis_oracle(&eth_vault)), oracle_error(OracleError::InvalidBasisVault));
    // A setting with anything more than the vault: a feed, a bound, another program.
    let feed = OracleConfig { pyth_price: pyth_account(&USDC_FEED), ..basis_oracle(&eth_vault) };
    assert_custom_error(set(&mut w, eth_share, feed), oracle_error(OracleError::InvalidOracleConfig));
    let age = OracleConfig { max_age_secs: 60, ..basis_oracle(&eth_vault) };
    assert_custom_error(set(&mut w, eth_share, age), oracle_error(OracleError::InvalidOracleConfig));
    let program = OracleConfig { receipt_program: vanna_oracle::perena::PERENA, ..basis_oracle(&eth_vault) };
    assert_custom_error(set(&mut w, eth_share, program), oracle_error(OracleError::InvalidOracleConfig));
    // Another program's account as the vault.
    let reserve = reserve_pda(&usdc).0;
    assert_custom_error(set(&mut w, eth_share, basis_oracle(&reserve)), oracle_error(OracleError::InvalidBasisVault));
}

#[test]
fn the_oracle_reads_every_account_it_values_from() {
    let mut w = World::new();
    for asset in Asset::ALL {
        let (_m, shares) = holder(&mut w, asset);
        assert!(w.share_value(asset, shares).is_ok());
        // Leaving any of them out fails the price: none can be dropped to change it.
        for skip in w.vault_keys(asset) {
            let keys: Vec<Pubkey> = w.vault_keys(asset).into_iter().filter(|key| *key != skip).collect();
            assert!(w.share_value_with(asset, shares, &keys).is_err(), "{asset:?} priced without {skip}");
        }
    }
}
