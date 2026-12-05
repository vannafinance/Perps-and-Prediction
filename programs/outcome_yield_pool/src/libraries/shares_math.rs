//! Share/asset conversions for one side of a market: the Solidity `SharesMathLib` (in the style of morpho-blue's),
//! with the same formulas and the same rounding.
//!
//! Both conversions round down, so rounding always favours the pool over the caller; there is no `up` variant because
//! no call site needs one. Intermediates are u128 and the result must fit u64, so an out-of-range result is an error
//! rather than a wrap.
//!
//! One difference, forced by Solana: `VIRTUAL_SHARES` is 1e3 here and 1e6 in Solidity. Shares are SPL mints, whose
//! supply is a u64, not a uint256. A first deposit mints `VIRTUAL_SHARES` shares per raw CASH unit, so at 1e6 a side
//! would stop accepting deposits at ~1.8e13 raw units (18 million CASH); at 1e3 the ceiling is 18 billion CASH. Three
//! decimals of offset still leave an empty side's share price un-manipulable (see OpenZeppelin's ERC-4626 inflation
//! note), and a deposit that would mint no share is refused outright.

use crate::state::{PoolError, SHARE_DECIMALS_OFFSET};
use anchor_lang::prelude::*;

/// Virtual shares and assets, added to the totals in every conversion so that an empty side has a defined and
/// un-manipulable share price.
pub const VIRTUAL_SHARES: u128 = 1_000;
pub const VIRTUAL_ASSETS: u128 = 1;

// Share mints carry `SHARE_DECIMALS_OFFSET` more decimals than CASH, so one token into an empty side is one whole share.
const _: () = assert!(10u128.pow(SHARE_DECIMALS_OFFSET as u32) == VIRTUAL_SHARES);

/// Shares minted for `assets`, priced against the side's totals before the deposit:
/// `assets * (total_shares + VIRTUAL_SHARES) / (total_assets + VIRTUAL_ASSETS)`.
pub fn to_shares_down(assets: u64, total_assets: u64, total_shares: u64) -> Result<u64> {
    mul_div(assets, total_shares as u128 + VIRTUAL_SHARES, total_assets as u128 + VIRTUAL_ASSETS)
}

/// Assets owed for `shares`, priced against the side's current totals:
/// `shares * (total_assets + VIRTUAL_ASSETS) / (total_shares + VIRTUAL_SHARES)`.
pub fn to_assets_down(shares: u64, total_assets: u64, total_shares: u64) -> Result<u64> {
    mul_div(shares, total_assets as u128 + VIRTUAL_ASSETS, total_shares as u128 + VIRTUAL_SHARES)
}

pub fn checked_add(a: u64, b: u64) -> Result<u64> {
    a.checked_add(b).ok_or_else(|| error!(PoolError::MathOverflow))
}

fn mul_div(a: u64, b: u128, c: u128) -> Result<u64> {
    let product = (a as u128).checked_mul(b).ok_or_else(|| error!(PoolError::MathOverflow))?;
    u64::try_from(product / c).map_err(|_| error!(PoolError::MathOverflow))
}
