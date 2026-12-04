//! Jupiter v6: a margin may swap one of its tokens for another through `route` or `shared_accounts_route`, receiving
//! the output in its own vault, with no platform fee.
//!
//! What the permit rests on comes from positions in the account list, which Jupiter reads the same way: where the
//! margin signs, the vault that pays, the vault that receives, and the platform fee account, which must be unset. The
//! amount and fee are read from the end of the data, which is Jupiter's own tail only for data built without padding:
//! Jupiter (an Anchor program) ignores bytes after its arguments. Padding gains nothing:
//! - a smaller amount only tightens the cap, so the real swap is refused;
//! - a larger one changes nothing, as Jupiter spends what it reads;
//! - a hidden fee has no fee account to go to, so Jupiter refuses it;
//! - the core values the margin on the vaults' real balances after the call.
use crate::{permit, selector, u64_at, ValidatorError};
use anchor_lang::prelude::*;
use vanna_credit_layer::interface::CallPermit;

pub const JUPITER: Pubkey = pubkey!("JUP6LkbZbjS1jKKwapdHNy74zcZ3tLUZoi5QNyVTaV4");
pub const ROUTE: [u8; 8] = [229, 23, 203, 151, 122, 227, 173, 42];
pub const SHARED_ACCOUNTS_ROUTE: [u8; 8] = [193, 32, 155, 51, 65, 214, 156, 129];

/// Unpadded data ends with the input amount (u64), the quoted output (u64), slippage (u16) and the platform fee (u8).
const TAIL_LEN: usize = 19;
const MIN_HEAD_LEN: usize = 12;

/// - `route` (at least 9 accounts): token program, the margin (1), its input vault (2, pays), its output vault (3,
///   receives), an optional destination (4: unset, or the output vault itself), the output mint, an optional platform
///   fee account (6: unset), then the route's own accounts;
/// - `shared_accounts_route` (at least 13): token program, Jupiter's authority, the margin (2), its input vault (3,
///   pays), Jupiter's two vaults, its output vault (6, receives), both mints, an optional platform fee account (9:
///   unset), then the rest.
///
/// An unset optional account is passed as Jupiter's own program id.
pub fn permit_for(data: &[u8], accounts: &[Pubkey]) -> Result<CallPermit> {
    require!(data.len() >= MIN_HEAD_LEN + TAIL_LEN, ValidatorError::CallNotAllowed);
    let tail = data.len() - TAIL_LEN;
    require!(data[data.len() - 1] == 0, ValidatorError::CallNotAllowed);
    let is_unset = |index: usize| accounts.get(index) == Some(&JUPITER);
    let (margin, spent, received) = match selector(data) {
        Some(ROUTE) => {
            require!(accounts.len() >= 9, ValidatorError::InvalidCallAccounts);
            require!(is_unset(4) || accounts[4] == accounts[3], ValidatorError::InvalidCallAccounts);
            require!(is_unset(6), ValidatorError::InvalidCallAccounts);
            (1, 2, 3)
        }
        Some(SHARED_ACCOUNTS_ROUTE) => {
            require!(accounts.len() >= 13, ValidatorError::InvalidCallAccounts);
            require!(is_unset(9), ValidatorError::InvalidCallAccounts);
            (2, 3, 6)
        }
        _ => return err!(ValidatorError::CallNotAllowed),
    };
    permit(margin, spent, received, u64_at(data, tail))
}
