//! What the oracle and the validator pin is what the vault program deploys and reads: the program id, the three vault
//! addresses and their assets, the `BasisVault` account layout, the instruction selectors and account positions.
use crate::env::{Asset, Env};
use crate::world::*;
use anchor_lang::prelude::*;
use anchor_lang::Discriminator;
use vanna_oracle::basis::{allowed_vault, read_vault, VAULTS, VAULT_DISCRIMINATOR, VAULT_LEN};
use vanna_hedging_vault::state::{BasisVault, VaultKind};
use vanna_hedging_vault::swap::Sell;

#[test]
fn the_oracle_and_the_validator_name_the_vault_program_and_its_three_vaults() {
    assert_eq!(vanna_oracle::basis::BASIS_PROGRAM, vanna_hedging_vault::ID);
    assert_eq!(vanna_validator::basis::BASIS_PROGRAM, vanna_hedging_vault::ID);
    assert_eq!(vanna_oracle::basis::BASIS_VAULT_SEED, vanna_hedging_vault::state::BASIS_VAULT_SEED);
    assert_eq!(vanna_oracle::basis::SHARE_MINT_SEED, vanna_hedging_vault::state::SHARE_MINT_SEED);
    let v = Env::bare();
    assert_eq!(VAULTS.len(), Asset::ALL.len());
    for asset in Asset::ALL {
        let vault = v.vault(asset);
        let listed = allowed_vault(&vault.basis_vault).unwrap_or_else(|| panic!("{asset:?} vault listed"));
        assert_eq!(listed.symbol, asset.symbol());
        assert_eq!(listed.asset_mint, vault.asset_mint);
        assert_eq!(listed.market().map(|m| m.symbol), Some(asset.symbol()), "its market is one a margin may trade");
        // The address is the program's PDA for the asset: nobody else can create an account there.
        let (pda, _) = Pubkey::find_program_address(
            &[vanna_hedging_vault::state::BASIS_VAULT_SEED, vault.asset_mint.as_ref()],
            &vanna_hedging_vault::ID,
        );
        assert_eq!(pda, listed.address);
    }
    assert!(allowed_vault(&Pubkey::new_unique()).is_none());
}

#[test]
fn the_oracle_reads_the_vault_account_the_program_writes() {
    assert_eq!(BasisVault::DISCRIMINATOR, VAULT_DISCRIMINATOR);
    let v = Env::new();
    for asset in Asset::ALL {
        let vault = v.vault(asset);
        let mut account = v.ctx.svm.get_account(&vault.basis_vault).unwrap();
        assert_eq!(account.data.len(), VAULT_LEN);
        assert_eq!(account.owner, vanna_hedging_vault::ID);
        let state = v.basis_vault(asset);
        let key = vault.basis_vault;
        let info =
            AccountInfo::new(&key, false, false, &mut account.lamports, &mut account.data, &account.owner, false);
        let view = read_vault(&info).unwrap();
        assert_eq!(view.native_sol, state.kind == VaultKind::NativeSol);
        assert_eq!(view.asset_mint, state.asset_mint);
        assert_eq!(view.asset_decimals, state.asset_decimals);
        assert_eq!(view.asset_token_program, state.asset_token_program);
        assert_eq!(view.share_mint, state.share_mint);
        assert_eq!(view.share_mint, vault.share_mint);
        assert_eq!(view.authority, state.authority);
        assert_eq!(view.asset_account, state.asset_account);
        assert_eq!(view.trader_account, state.trader_account);
        assert_eq!(view.trader_account, vault.trader);
        assert_eq!(view.asset_id, state.asset_id);
        if let Some(asset_account) = vault.vault_asset {
            assert_eq!(view.asset_account, asset_account);
        }
    }
}

#[test]
fn the_validator_reads_the_instructions_the_program_takes() {
    use vanna_validator::basis::*;
    assert_eq!(DEPOSIT, vanna_hedging_vault::instruction::Deposit::DISCRIMINATOR);
    assert_eq!(WITHDRAW, vanna_hedging_vault::instruction::Withdraw::DISCRIMINATOR);
    let mut v = Env::new();
    let user = Pubkey::new_unique();
    for asset in Asset::ALL {
        let vault = v.vault(asset).clone();
        let deposit = v.deposit_ix(asset, user, 1_234 * UNIT, 7);
        let withdraw = v.withdraw_ix_with(asset, user, 4_321, 9, Some(v.mock_route(asset, Sell::Asset, 1, 1)));
        for ix in [&deposit, &withdraw] {
            assert_eq!(ix.accounts[USER as usize].pubkey, user);
            assert_eq!(ix.accounts[BASIS_VAULT].pubkey, vault.basis_vault);
            assert_eq!(ix.accounts[ASSET_MINT].pubkey, vault.asset_mint);
            assert_eq!(ix.accounts[USER_SHARES as usize].pubkey, Env::ata(&user, &vault.share_mint));
            assert_eq!(ix.accounts[USER_USDC as usize].pubkey, Env::ata(&user, &v.usdc_mint));
        }
        // A withdrawal paid in USDC leaves its asset account unset: the program's own id.
        assert_eq!(withdraw.accounts[USER_ASSET].pubkey, vanna_hedging_vault::ID);
        // The amount where the validator reads it.
        assert_eq!(deposit.data[10..18], (1_234 * UNIT).to_le_bytes());
        assert_eq!(withdraw.data[10..18], 4_321u64.to_le_bytes());
    }
}
