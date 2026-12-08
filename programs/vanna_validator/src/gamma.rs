//! The gamma vaults (`vanna_hedging_vault`): a margin may deposit USDC into one of the three vaults the oracle values
//! (`vanna_oracle::gamma::GAMMA_VAULTS`: SOL, ETH, BTC) for its shares, and withdraw those shares for USDC out of the
//! vault's idle cash. Nothing else:
//! - no other vault of the program;
//! - no queued withdrawal (`request_gamma_withdrawal` moves the shares out of the margin before it is paid), no claim
//!   or cancel of one, no pro-rata exit;
//! - none of the keeper's or the admin's instructions.
//!
//! The vault program checks every account against the vault named at index 2: its config, authority, share mint,
//! token accounts, Phoenix accounts and options position, and the options venue. It also checks that the share account
//! (26) is the signer's own associated account, and that the USDC account (27) is owned by the signer. What the permit
//! rests on is:
//! - which vault is called, by address;
//! - that the margin signs (0);
//! - which of its vaults pays and which receives;
//! - the amount, read where Anchor reads it.
//!
//! The core values the margin on its vaults' real balances after the call, at the oracle's share price.
use crate::{permit, selector, u64_at, ValidatorError};
use anchor_lang::prelude::*;
use vanna_credit_layer::interface::CallPermit;
use vanna_oracle::gamma::allowed_gamma_vault;

pub const GAMMA_DEPOSIT: [u8; 8] = [171, 12, 243, 58, 146, 16, 224, 232];
pub const GAMMA_WITHDRAW: [u8; 8] = [81, 218, 245, 108, 65, 65, 131, 245];

/// `gamma_deposit` and `gamma_withdraw` share their first 28 accounts: the user (0), the vault's 25 (`GammaCore`: its
/// config at 1, the vault at 2), the user's share account (26) and USDC account (27). Then the token program, and for a
/// deposit the associated token program, then the system program.
pub const USER: u16 = 0;
pub const GAMMA_VAULT: usize = 2;
pub const USER_SHARES: u16 = 26;
pub const USER_USDC: u16 = 27;
const DEPOSIT_ACCOUNTS: usize = 31;
const WITHDRAW_ACCOUNTS: usize = 30;

/// The data after the selector: `gti` and `atb` (u8 each), the amount (u64, at 10: USDC for a deposit, shares for a
/// withdrawal) and its bound (u64: the least shares or USDC out). Nothing follows.
const AMOUNT_AT: usize = 10;
const DATA_LEN: usize = 26;

/// Whether `data` calls `gamma_deposit` or `gamma_withdraw`.
pub fn is_gamma_call(data: &[u8]) -> bool {
    matches!(selector(data), Some(GAMMA_DEPOSIT | GAMMA_WITHDRAW))
}

/// - `gamma_deposit`: the margin (0) pays USDC from its USDC vault (27), at most the amount, and gets the vault's shares
///   in its share vault (26);
/// - `gamma_withdraw`: the margin burns shares from its share vault (26), at most the amount, and is paid USDC into its
///   USDC vault (27).
pub fn permit_for(data: &[u8], accounts: &[Pubkey]) -> Result<CallPermit> {
    let (count, spent, received) = match selector(data) {
        Some(GAMMA_DEPOSIT) => (DEPOSIT_ACCOUNTS, USER_USDC, USER_SHARES),
        Some(GAMMA_WITHDRAW) => (WITHDRAW_ACCOUNTS, USER_SHARES, USER_USDC),
        _ => return err!(ValidatorError::CallNotAllowed),
    };
    require!(data.len() == DATA_LEN, ValidatorError::CallNotAllowed);
    require!(accounts.len() >= count, ValidatorError::WrongAccountCount);
    allowed_gamma_vault(&accounts[GAMMA_VAULT]).ok_or(ValidatorError::GammaVaultNotAllowed)?;
    permit(USER, spent, received, u64_at(data, AMOUNT_AT))
}
