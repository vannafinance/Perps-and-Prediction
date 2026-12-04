use crate::env::*;
use anchor_lang::prelude::*;
use vanna_credit_layer::constants::{MAX_RATE_COEFF_WAD, SECONDS_PER_YEAR};
use vanna_credit_layer::math::{accrue, borrow_rate_per_second_wad, utilization_wad};
use vanna_credit_layer::math::available_lender_cash;
use vanna_credit_layer::state::reserve::{RateCurve, Reserve};

fn pool_state(accounted: u64, borrows: u64, fees: u64) -> Reserve {
    Reserve {
        asset_config: Pubkey::default(),
        underlying_mint: Pubkey::default(),
        liquidity_vault: Pubkey::default(),
        share_mint: Pubkey::default(),
        supply_cap: u64::MAX,
        borrow_cap: u64::MAX,
        accounted_liquidity_assets: accounted,
        total_borrow_assets: borrows,
        total_borrow_shares: u128::from(borrows),
        accrued_protocol_fees: fees,
        last_update_timestamp: 0,
        rate_curve: RateCurve {
            linear_coeff_wad: 10_000_000_000_000_000,
            jump_coeff_wad: 300_000_000_000_000_000,
            rate_multiplier_wad: 3_500_000_000_000_000_000,
        },
        reserve_factor_bps: 1_000,
        status: 0,
        bump: 255,
        total_supply_shares: 0,
        interest_remainder_wad: 0,
        fee_remainder: 0,
        reserved: [0; 112],
    }
}

#[test]
fn v03_utilization_ignores_cash_that_lenders_cannot_touch() {
    let reserve = pool_state(50, 950, 50);
    let result = accrue(&reserve, SECONDS_PER_YEAR as i64).unwrap();
    let free = available_lender_cash(reserve.accounted_liquidity_assets, reserve.accrued_protocol_fees);
    assert_eq!(free, 0, "lenders have no cash at all");
    let at_full = borrow_rate_per_second_wad(&reserve.rate_curve, utilization_wad(free, 950).unwrap()).unwrap();
    let charged = result.interest_accrued;
    let expected = (950u128 * at_full * u128::from(SECONDS_PER_YEAR) / WAD) as u64;
    assert_eq!(charged, expected, "V-03: with lenders fully locked out the pool charges {charged} instead of {expected} per year on 950");
}

#[test]
fn v04_a_reserve_keeps_working_when_interest_would_overflow() {
    let mut reserve = pool_state(0, 10_000_000_000_000_000_000, 0);
    reserve.rate_curve = RateCurve { linear_coeff_wad: MAX_RATE_COEFF_WAD, jump_coeff_wad: MAX_RATE_COEFF_WAD, rate_multiplier_wad: MAX_RATE_COEFF_WAD };
    assert!(accrue(&reserve, 88_851).is_ok());
    assert!(accrue(&reserve, 88_852).is_ok(), "V-04: one more second and every repay, redeem, liquidation and config update of this reserve reverts for good");
}
