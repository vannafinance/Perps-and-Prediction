//! The program's arithmetic: `a * b / d` with a chosen rounding, lenders' and borrowers' shares, the health factor,
//! and the interest a pool accrues.
use crate::constants::{BASIS_POINTS, SECONDS_PER_YEAR, WAD};
use crate::errors::VannaError;
use crate::state::reserve::{RateCurve, Reserve};
use anchor_lang::prelude::*;

// Integer `a * b / d`, rounded down or up as each caller chooses. Kamino builds the same on the `fixed` and `uint`
// crates. Here plain `u128` is enough: token amounts and shares are `u64` and `WAD` is 1e18, so a product past 128
// bits (refused, `MathOverflow`) would take a margin worth hundreds of billions of dollars; the one value of any size
// scaled here, by a ratio of token amounts, uses `mul_div_ratio`.

/// `a * b / denom`, rounded down.
pub fn mul_div_floor(a: u128, b: u128, denom: u128) -> Result<u128> {
    require!(denom != 0, VannaError::DivisionByZero);
    Ok(a.checked_mul(b).ok_or(VannaError::MathOverflow)? / denom)
}

/// `a * b / denom`, rounded up.
pub fn mul_div_ceil(a: u128, b: u128, denom: u128) -> Result<u128> {
    require!(denom != 0, VannaError::DivisionByZero);
    Ok(a.checked_mul(b).ok_or(VannaError::MathOverflow)?.div_ceil(denom))
}

/// `value * numerator / denominator`, rounded down, for a ratio of two token amounts: exact for every `value`, with no
/// 256-bit product. With `value = q * denominator + r`, the result is `q * numerator + r * numerator / denominator`,
/// and `r * numerator` fits 128 bits because both are under 2^64.
pub fn mul_div_ratio(value: u128, numerator: u64, denominator: u64) -> Result<u128> {
    require!(denominator != 0, VannaError::DivisionByZero);
    let (n, d) = (u128::from(numerator), u128::from(denominator));
    let whole = (value / d).checked_mul(n).ok_or(VannaError::MathOverflow)?;
    whole.checked_add(value % d * n / d).ok_or_else(|| VannaError::MathOverflow.into())
}

pub fn u64_from_u128(value: u128) -> Result<u64> {
    u64::try_from(value).map_err(|_| VannaError::MathOverflow.into())
}

// Shares: a lender's part of a pool's assets, and a borrower's part of its debt. Every rounding favours the pool: a
// lender gets shares and assets rounded down, a borrower takes debt shares and owes debt rounded up.

/// What the lenders own: cash plus what borrowers owe, minus the treasury's fees. Tokens sent
/// straight to the vault are not cash, so they count for nobody. Two `u64` amounts always add in `u128`.
pub fn lender_total_assets(cash: u64, borrows: u64, fees: u64) -> Result<u64> {
    let gross = u128::from(cash) + u128::from(borrows);
    u64_from_u128(gross.checked_sub(u128::from(fees)).ok_or(VannaError::MathOverflow)?)
}

/// The cash lenders may redeem: the vault's cash beyond the treasury's fees.
pub fn available_lender_cash(cash: u64, fees: u64) -> u64 {
    cash.saturating_sub(fees)
}

/// Shares for a supply, rounded down; 1:1 into an empty pool.
pub fn assets_to_supply_shares_down(assets: u64, total_shares: u64, lender_assets: u64) -> Result<u64> {
    if total_shares == 0 {
        return Ok(assets);
    }
    require!(lender_assets > 0, VannaError::VaultAccountingInvariantFailed);
    u64_from_u128(mul_div_floor(assets.into(), total_shares.into(), lender_assets.into())?)
}

/// Assets for redeemed shares, rounded down.
pub fn supply_shares_to_assets_down(shares: u64, total_shares: u64, lender_assets: u64) -> Result<u64> {
    if total_shares == 0 {
        return Ok(0);
    }
    u64_from_u128(mul_div_floor(shares.into(), lender_assets.into(), total_shares.into())?)
}

/// Debt shares for a borrow, rounded up; 1:1 with no debt.
pub fn assets_to_debt_shares_up(assets: u64, total_shares: u128, total_debt: u64) -> Result<u128> {
    if total_shares == 0 || total_debt == 0 {
        return Ok(assets.into());
    }
    mul_div_ceil(assets.into(), total_shares, total_debt.into())
}

/// What a position owes, rounded up.
pub fn debt_shares_to_assets_up(shares: u128, total_shares: u128, total_debt: u64) -> Result<u64> {
    if total_shares == 0 {
        require!(shares == 0, VannaError::VaultAccountingInvariantFailed);
        return Ok(0);
    }
    u64_from_u128(mul_div_ceil(shares, total_debt.into(), total_shares)?)
}

// Health: what a margin holds over what it owes.

#[derive(Clone, Copy)]
pub struct CollateralValuation {
    pub collateral_value: u128,
}

#[derive(Clone, Copy)]
pub struct DebtValuation {
    pub debt_value: u128,
}

/// A margin's health: the value it holds over the value it owes, as a WAD. Borrowing, withdrawing and external calls
/// need it above the borrow line; at or under the liquidation line, the margin can be liquidated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HealthSnapshot {
    pub collateral_value: u128,
    pub debt_value: u128,
    pub health_factor_wad: u128,
}

impl HealthSnapshot {
    /// No debt, or value over debt above `line_wad`.
    pub fn is_above(&self, line_wad: u128) -> bool {
        self.debt_value == 0 || self.health_factor_wad > line_wad
    }

    /// Debt, and value over debt at or under `line_wad` (the liquidation line).
    pub fn is_liquidatable(&self, line_wad: u128) -> bool {
        self.debt_value > 0 && self.health_factor_wad <= line_wad
    }
}

fn health_factor_wad(collateral_value: u128, debt_value: u128) -> Result<u128> {
    if debt_value == 0 {
        Ok(u128::MAX)
    } else {
        mul_div_floor(collateral_value, WAD, debt_value)
    }
}

pub fn calculate_health(collaterals: &[CollateralValuation], debts: &[DebtValuation]) -> Result<HealthSnapshot> {
    let mut total_collateral_value: u128 = 0;
    for c in collaterals {
        total_collateral_value =
            total_collateral_value.checked_add(c.collateral_value).ok_or(VannaError::MathOverflow)?;
    }

    let mut total_debt_value: u128 = 0;
    for d in debts {
        total_debt_value = total_debt_value.checked_add(d.debt_value).ok_or(VannaError::MathOverflow)?;
    }

    Ok(HealthSnapshot {
        collateral_value: total_collateral_value,
        debt_value: total_debt_value,
        health_factor_wad: health_factor_wad(total_collateral_value, total_debt_value)?,
    })
}

// Interest: the rate curve and what a pool accrues.

pub fn utilization_wad(accounted_liquidity_assets: u64, total_borrow_assets: u64) -> Result<u128> {
    let gross = (accounted_liquidity_assets as u128)
        .checked_add(total_borrow_assets as u128)
        .ok_or(VannaError::MathOverflow)?;
    if gross == 0 {
        return Ok(0);
    }
    mul_div_floor(total_borrow_assets as u128, WAD, gross)
}

fn wad_pow(mut base: u128, mut exp: u32) -> Result<u128> {
    const HALF_WAD: u128 = WAD / 2;
    let wad_mul_round = |a: u128, b: u128| -> Result<u128> {
        let product = a.checked_mul(b).ok_or(VannaError::MathOverflow)?;
        Ok(product.checked_add(HALF_WAD).ok_or(VannaError::MathOverflow)? / WAD)
    };

    if base == 0 {
        return Ok(if exp == 0 { WAD } else { 0 });
    }
    let mut result = if exp % 2 == 1 { base } else { WAD };
    exp /= 2;
    while exp > 0 {
        base = wad_mul_round(base, base)?;
        if exp % 2 == 1 {
            result = wad_mul_round(result, base)?;
        }
        exp /= 2;
    }
    Ok(result)
}

pub fn borrow_rate_per_second_wad(curve: &RateCurve, util_wad: u128) -> Result<u128> {
    let linear = curve.linear_coeff_wad as u128;
    let jump = curve.jump_coeff_wad as u128;

    let linear_term = mul_div_floor(util_wad, linear, WAD)?;
    let steep_term = mul_div_floor(wad_pow(util_wad, 32)?, linear, WAD)?;
    let jump_term = mul_div_floor(wad_pow(util_wad, 64)?, jump, WAD)?;
    let polynomial =
        linear_term.checked_add(steep_term).and_then(|v| v.checked_add(jump_term)).ok_or(VannaError::MathOverflow)?;

    let year_wad = (SECONDS_PER_YEAR as u128).checked_mul(WAD).ok_or(VannaError::MathOverflow)?;
    mul_div_floor(curve.rate_multiplier_wad as u128, polynomial, year_wad)
}

pub struct AccrualResult {
    pub new_total_borrow_assets: u64,
    pub new_accrued_protocol_fees: u64,
    pub new_interest_remainder_wad: u128,
    pub new_fee_remainder: u64,
    pub interest_accrued: u64,
}

pub fn accrue(reserve: &Reserve, now: i64) -> Result<AccrualResult> {
    let elapsed = now.checked_sub(reserve.last_update_timestamp).ok_or(VannaError::MathOverflow)?;
    require!(elapsed >= 0, VannaError::TimestampRegression);

    if elapsed == 0 || reserve.total_borrow_assets == 0 {
        return Ok(AccrualResult {
            new_total_borrow_assets: reserve.total_borrow_assets,
            new_accrued_protocol_fees: reserve.accrued_protocol_fees,
            new_interest_remainder_wad: if reserve.total_borrow_assets == 0 {
                0
            } else {
                reserve.interest_remainder_wad
            },
            new_fee_remainder: reserve.fee_remainder,
            interest_accrued: 0,
        });
    }

    let lender_cash = available_lender_cash(reserve.accounted_liquidity_assets, reserve.accrued_protocol_fees);
    let util = utilization_wad(lender_cash, reserve.total_borrow_assets)?;
    let rate_per_second = borrow_rate_per_second_wad(&reserve.rate_curve, util)?;

    let growth_wad = rate_per_second.saturating_mul(elapsed as u128);
    let scaled =
        (reserve.total_borrow_assets as u128).saturating_mul(growth_wad).saturating_add(reserve.interest_remainder_wad);
    let headroom = u128::from(u64::MAX - reserve.total_borrow_assets);
    let clamped = scaled / WAD > headroom;
    let interest = match clamped {
        true => headroom as u64,
        false => u64_from_u128(scaled / WAD)?,
    };
    let new_interest_remainder_wad = if clamped { 0 } else { scaled % WAD };

    let fee_scaled = (interest as u128)
        .checked_mul(reserve.reserve_factor_bps as u128)
        .and_then(|v| v.checked_add(reserve.fee_remainder as u128))
        .ok_or(VannaError::MathOverflow)?;
    let protocol_fee = u64_from_u128(fee_scaled / BASIS_POINTS as u128)?.min(u64::MAX - reserve.accrued_protocol_fees);
    let new_fee_remainder = (fee_scaled % BASIS_POINTS as u128) as u64;

    let new_total_borrow_assets = reserve.total_borrow_assets + interest;
    let new_accrued_protocol_fees = reserve.accrued_protocol_fees + protocol_fee;

    Ok(AccrualResult {
        new_total_borrow_assets,
        new_accrued_protocol_fees,
        new_interest_remainder_wad,
        new_fee_remainder,
        interest_accrued: interest,
    })
}
