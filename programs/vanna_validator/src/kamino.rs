//! Kamino Lend: a margin may lend a token into a reserve of Kamino's main market, receiving the reserve's receipt
//! (kUSDC, kSOL, ...), and redeem a receipt for the token. Nothing else: no borrowing, no obligations, no other market.
use crate::{permit, selector, u64_at, ValidatorError};
use anchor_lang::prelude::*;
use vanna_credit_layer::interface::CallPermit;

pub const KLEND: Pubkey = pubkey!("KLend2g3cP87fffoy8q1mQqGKjrxjC8boSyAYavgmjD");
/// The one market a margin lends into.
pub const MAIN_MARKET: Pubkey = pubkey!("7u3HeHxYDLhnCoErrtycNokbQYbWGzLs6JSDqGAv5PfF");
pub const DEPOSIT_RESERVE_LIQUIDITY: [u8; 8] = [169, 201, 30, 126, 6, 205, 102, 68];
pub const REDEEM_RESERVE_COLLATERAL: [u8; 8] = [234, 117, 181, 125, 185, 142, 220, 29];

/// Both calls take 12 accounts and the amount right after the selector. The margin signs as the owner (0) and pays
/// from its vault at 7 into its vault at 8:
/// - deposit: owner, reserve, market (2), market authority, liquidity mint, liquidity supply, collateral mint, the
///   margin's token (pays), the margin's receipt (receives), two token programs, the instructions sysvar;
/// - redeem: owner, market (1), reserve, market authority, liquidity mint, collateral mint, liquidity supply, the
///   margin's receipt (pays), the margin's token (receives), two token programs, the instructions sysvar.
pub fn permit_for(data: &[u8], accounts: &[Pubkey]) -> Result<CallPermit> {
    let market = match selector(data) {
        Some(DEPOSIT_RESERVE_LIQUIDITY) => 2,
        Some(REDEEM_RESERVE_COLLATERAL) => 1,
        _ => return err!(ValidatorError::CallNotAllowed),
    };
    require!(data.len() == 16, ValidatorError::CallNotAllowed);
    require!(accounts.len() == 12, ValidatorError::WrongAccountCount);
    require_keys_eq!(accounts[market], MAIN_MARKET, ValidatorError::InvalidCallAccounts);
    permit(0, 7, 8, u64_at(data, 8))
}
