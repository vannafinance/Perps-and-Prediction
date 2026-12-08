//! The Phoenix basis vaults (`vanna_hedging_vault`): a margin may deposit USDC into one of the three vaults the oracle
//! values (`vanna_oracle::basis::VAULTS`: SOL, ETH, BTC) for its shares, and withdraw those shares for USDC. Nothing
//! else:
//! - no other vault of the program;
//! - no exit paid in the asset itself (`withdraw` without a route, or `exit_in_kind`);
//! - none of the keeper's or the admin's instructions.
//!
//! The vault program checks every account against the vault named at index 2: its config, authority, share mint,
//! token accounts, Phoenix accounts and the swap venue (Jupiter). It also checks that the share account (25) is the
//! signer's own associated account, and that the USDC account (26) is owned by the signer. What the permit rests on is:
//! - which vault is called, by address;
//! - that the margin signs (0);
//! - which of its vaults pays and which receives;
//! - the amount, read where Anchor reads it.
//!
//! The core values the margin on its vaults' real balances after the call, at the oracle's share price.
use crate::{permit, selector, u64_at, ValidatorError};
use anchor_lang::prelude::*;
use vanna_credit_layer::interface::CallPermit;
use vanna_oracle::basis::allowed_vault;
pub use vanna_oracle::basis::BASIS_PROGRAM;

pub const DEPOSIT: [u8; 8] = [242, 35, 198, 137, 82, 225, 242, 182];
pub const WITHDRAW: [u8; 8] = [183, 18, 70, 156, 148, 109, 161, 34];

/// `deposit` and `withdraw` share their first 25 accounts (the user, then the vault's): the vault at 2, its asset mint
/// at 10. Then the user's share account (25) and USDC account (26), the swap program, the vault's wrapped-SOL account
/// and three programs. `withdraw` adds the user's asset account (32), for an exit paid in kind.
pub const USER: u16 = 0;
pub const BASIS_VAULT: usize = 2;
pub const ASSET_MINT: usize = 10;
pub const USER_SHARES: u16 = 25;
pub const USER_USDC: u16 = 26;
pub const USER_ASSET: usize = 32;
const DEPOSIT_ACCOUNTS: usize = 32;
const WITHDRAW_ACCOUNTS: usize = 33;

/// The data after the selector: `gti` and `atb` (u8 each), then
/// - deposit: the USDC amount (u64, at 10), the minimum shares (u64), and the swap route (its account count, u8, and
///   its data, a u32-prefixed byte vector);
/// - withdraw: the shares (u64, at 10), the minimum USDC out (u64), and an optional route (a tag byte at 26, 1 for
///   one, then the route).
const AMOUNT_AT: usize = 10;
const DEPOSIT_ROUTE_AT: usize = 26;
const WITHDRAW_ROUTE_TAG_AT: usize = 26;

/// Whether a route (`SwapRoute`) is serialized at `at` and the data ends right after it.
fn route_ends_data(data: &[u8], at: usize) -> bool {
    let Some(len) = data.get(at + 1..at + 5) else {
        return false;
    };
    let len = u32::from_le_bytes(len.try_into().unwrap()) as usize;
    at.checked_add(5).and_then(|start| start.checked_add(len)) == Some(data.len())
}

/// - `deposit`: the margin (0) pays USDC from its USDC vault (26), at most the amount, and gets the vault's shares in
///   its share vault (25);
/// - `withdraw`, with a route: the margin burns shares from its share vault (25), at most the amount, and is paid
///   USDC into its USDC vault (26), with no asset account (32 unset: the program's own id).
pub fn permit_for(data: &[u8], accounts: &[Pubkey]) -> Result<CallPermit> {
    let (count, spent, received) = match selector(data) {
        Some(DEPOSIT) => {
            require!(route_ends_data(data, DEPOSIT_ROUTE_AT), ValidatorError::CallNotAllowed);
            (DEPOSIT_ACCOUNTS, USER_USDC, USER_SHARES)
        }
        Some(WITHDRAW) => {
            // Paid in USDC only: the route sells the asset that leaves.
            require!(data.get(WITHDRAW_ROUTE_TAG_AT) == Some(&1), ValidatorError::CallNotAllowed);
            require!(route_ends_data(data, WITHDRAW_ROUTE_TAG_AT + 1), ValidatorError::CallNotAllowed);
            (WITHDRAW_ACCOUNTS, USER_SHARES, USER_USDC)
        }
        _ => return err!(ValidatorError::CallNotAllowed),
    };
    require!(accounts.len() >= count, ValidatorError::WrongAccountCount);
    let vault = allowed_vault(&accounts[BASIS_VAULT]).ok_or(ValidatorError::VaultNotAllowed)?;
    require_keys_eq!(accounts[ASSET_MINT], vault.asset_mint, ValidatorError::InvalidCallAccounts);
    if count == WITHDRAW_ACCOUNTS {
        require_keys_eq!(accounts[USER_ASSET], BASIS_PROGRAM, ValidatorError::InvalidCallAccounts);
    }
    permit(USER, spent, received, u64_at(data, AMOUNT_AT))
}
