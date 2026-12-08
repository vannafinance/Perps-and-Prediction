//! Fixed-point arithmetic and share pricing, in USD with 6 decimals. Nothing here depends on the venue a vault trades
//! on: a vault of any strategy prices its shares this way.
use crate::state::{VaultError, USD_DECIMALS, VIRTUAL_SHARES, VIRTUAL_USD};
use anchor_lang::prelude::*;

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, Default, PartialEq, Eq, InitSpace)]
pub struct Price {
    pub value: u64,
    pub expo: i32,
}

pub fn pow10(exp: u32) -> Result<u128> {
    require!(exp <= 38, VaultError::MathOverflow);
    Ok(10u128.pow(exp))
}

pub fn mul_div(a: u128, b: u128, denom: u128, round_up: bool) -> Result<u128> {
    require!(denom != 0, VaultError::DivisionByZero);
    let product = a.checked_mul(b).ok_or(VaultError::MathOverflow)?;
    Ok(if round_up { product.div_ceil(denom) } else { product / denom })
}

/// `value * 10^exp` for a signed `exp`.
fn scale(value: u128, exp: i64, round_up: bool) -> Result<u128> {
    if exp >= 0 {
        let factor = pow10(u32::try_from(exp).map_err(|_| VaultError::MathOverflow)?)?;
        value.checked_mul(factor).ok_or_else(|| VaultError::MathOverflow.into())
    } else {
        let factor = pow10(u32::try_from(-exp).map_err(|_| VaultError::MathOverflow)?)?;
        Ok(if round_up { value.div_ceil(factor) } else { value / factor })
    }
}

impl Price {
    /// USD value (6 dp) of `amount` smallest units of a token with `decimals`.
    pub fn usd_value(&self, amount: u128, decimals: u8, round_up: bool) -> Result<u128> {
        let base = amount.checked_mul(self.value as u128).ok_or(VaultError::MathOverflow)?;
        scale(base, self.expo as i64 - decimals as i64 + USD_DECIMALS as i64, round_up)
    }

    /// Token amount (smallest units) worth `usd` (6 dp).
    pub fn tokens_for_usd(&self, usd: u128, decimals: u8, round_up: bool) -> Result<u128> {
        require!(self.value > 0, VaultError::InvalidPrice);
        let exp = decimals as i64 - self.expo as i64 - USD_DECIMALS as i64;
        if exp >= 0 {
            mul_div(scale(usd, exp, false)?, 1, self.value as u128, round_up)
        } else {
            mul_div(usd, 1, scale(self.value as u128, -exp, false)?, round_up)
        }
    }
}

/// Shares worth `value` (USD, 6 dp) in a vault worth `nav` with `supply` shares. The virtual
/// offset prices the first share at one dollar and stops share-price inflation attacks.
pub fn shares_for_value(value: u128, nav: u128, supply: u64) -> Result<u128> {
    mul_div(
        value,
        supply as u128 + VIRTUAL_SHARES,
        nav.checked_add(VIRTUAL_USD).ok_or(VaultError::MathOverflow)?,
        false,
    )
}

pub fn to_u64(value: u128) -> Result<u64> {
    u64::try_from(value).map_err(|_| VaultError::MathOverflow.into())
}

/// What a withdrawal of `shares` pays: the NAV after its own trade, less the part of the NAV
/// before it that stays with the other holders. The leaver carries their own trading cost.
///
/// The part that stays is priced like a deposit (`shares_for_value`), with the virtual shares
/// and value, so depositing and withdrawing at once never moves value between holders, even in
/// a nearly empty vault whose share price is far from a dollar.
pub fn withdrawal_payout(nav_before: u128, nav_after_trade: u128, shares: u64, supply: u64) -> Result<u128> {
    require!(shares > 0 && shares <= supply, VaultError::NotEnoughShares);
    let retained = mul_div(
        nav_before.checked_add(VIRTUAL_USD).ok_or(VaultError::MathOverflow)?,
        (supply - shares) as u128 + VIRTUAL_SHARES,
        supply as u128 + VIRTUAL_SHARES,
        true,
    )?
    .saturating_sub(VIRTUAL_USD);
    Ok(nav_after_trade.saturating_sub(retained))
}

/// Rounding the payout into asset units and USDC atoms can leave it a few quote lots short;
/// that still counts as paid in full.
pub const PAYOUT_DUST: u128 = 100;

/// Shares a withdrawal burns when Phoenix lets it take out only `paid` of its `payout`: the
/// leaver keeps the rest and can take it once the vault's margin allows. `cost` is what the
/// leaver's trade already took out of the vault; the leaver carries all of it, so it counts as
/// paid. Rounds up, for the vault.
pub fn shares_burned(shares: u64, paid: u128, payout: u128, cost: u128) -> Result<u64> {
    if paid + PAYOUT_DUST >= payout {
        return Ok(shares);
    }
    to_u64(mul_div(shares as u128, paid + cost, payout + cost, true)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOL: Price = Price { value: 150_000_000, expo: -6 };

    #[test]
    fn values_convert_both_ways() {
        // 10 SOL at 150 USD = 1,500 USD in 6 dp.
        assert_eq!(SOL.usd_value(10_000_000_000, 9, false).unwrap(), 1_500_000_000);
        assert_eq!(SOL.tokens_for_usd(1_500_000_000, 9, false).unwrap(), 10_000_000_000);
    }

    #[test]
    fn the_first_dollar_buys_one_share() {
        assert_eq!(shares_for_value(1_000_000, 0, 0).unwrap(), 1_000_000);
    }
    #[test]
    fn a_partial_payout_burns_only_what_it_paid_for() {
        assert_eq!(shares_burned(100, 990_000, 990_000, 0).unwrap(), 100);
        assert_eq!(shares_burned(100, 989_901, 990_000, 0).unwrap(), 100, "rounding dust");
        assert_eq!(shares_burned(100, 495_000, 990_000, 0).unwrap(), 50);
        assert_eq!(shares_burned(100, 1, 990_000, 0).unwrap(), 1);
        assert_eq!(shares_burned(100, 0, 990_000, 0).unwrap(), 0);
        // Half paid out of a $990 payout whose trade cost $10: the leaver's $10 counts as
        // paid, so they burn 50.5 shares, not 50, and the others carry none of it.
        assert_eq!(shares_burned(100, 495_000, 990_000, 10_000).unwrap(), 51);
    }

    #[test]
    fn a_leaver_gets_their_part_less_their_own_cost() {
        // Half the shares of a 1,000 USD vault, after a 1 USD trade cost.
        let usd = 1_000_000;
        assert_eq!(withdrawal_payout(1_000 * usd, 999 * usd, 500 * usd as u64, 1_000 * usd as u64).unwrap(), 499 * usd);
        assert_eq!(
            withdrawal_payout(1_000 * usd, 990 * usd, 1_000 * usd as u64, 1_000 * usd as u64).unwrap(),
            990 * usd
        );
        assert!(withdrawal_payout(1_000, 990, 101, 100).is_err());
    }

    #[test]
    fn a_deposit_and_withdrawal_at_once_move_no_value_even_in_a_tiny_vault() {
        // One share of a vault worth $50 (a donation made the share price 50x a dollar).
        let (nav, supply) = (50_000_000u128, 1_000_000u64);
        for deposit in [1_000_000u128, 1_000_000_000, 100_000_000_000] {
            let shares = to_u64(shares_for_value(deposit, nav, supply).unwrap()).unwrap();
            let payout = withdrawal_payout(nav + deposit, nav + deposit, shares, supply + shares).unwrap();
            assert!(payout <= deposit, "${deposit}: paid {payout}");
        }
        // A share at a normal price comes back at that price.
        let shares = to_u64(shares_for_value(500_000_000, 1_003_000_000, 1_000_000_000).unwrap()).unwrap();
        let payout = withdrawal_payout(1_503_000_000, 1_503_000_000, shares, 1_000_000_000 + shares).unwrap();
        assert!(500_000_000 - payout < 2, "{payout}");
    }
}
