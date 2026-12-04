mod common;

use anchor_lang::prelude::*;
use common::*;
use vanna_credit_layer::constants::{MAX_RATE_COEFF_WAD, SECONDS_PER_YEAR, WAD};
use vanna_credit_layer::math::{accrue, borrow_rate_per_second_wad, utilization_wad};
use vanna_credit_layer::state::reserve::Reserve;

fn rate_at(liquidity: u64, borrows: u64) -> u128 {
    borrow_rate_per_second_wad(&DEFAULT_RATE_CURVE, utilization_wad(liquidity, borrows).unwrap()).unwrap()
}

fn reserve_at_half_utilization() -> Reserve {
    Reserve {
        asset_config: Pubkey::default(),
        underlying_mint: Pubkey::default(),
        liquidity_vault: Pubkey::default(),
        share_mint: Pubkey::default(),
        supply_cap: u64::MAX,
        borrow_cap: u64::MAX,
        accounted_liquidity_assets: 1_000_000,
        total_borrow_assets: 1_000_000,
        total_borrow_shares: 1_000_000,
        accrued_protocol_fees: 0,
        last_update_timestamp: 0,
        rate_curve: DEFAULT_RATE_CURVE,
        reserve_factor_bps: 2_000,
        status: 0,
        bump: 0,
        total_supply_shares: 2_000_000,
        interest_remainder_wad: 0,
        fee_remainder: 0,
        reserved: [0u8; 112],
    }
}

#[test]
fn utilization_bounds() {
    assert_eq!(utilization_wad(0, 0).unwrap(), 0);
    assert_eq!(utilization_wad(0, 100).unwrap(), WAD);
    assert_eq!(utilization_wad(100, 100).unwrap(), WAD / 2);
}

#[test]
fn rate_matches_reference_curve() {
    assert_eq!(rate_at(1, 0), 0);
    assert_eq!(rate_at(1, 1), 5_545_529_241);
    assert_eq!(rate_at(2, 8), 8_881_654_909);
    assert_eq!(rate_at(1, 19), 13_933_518_222);
    assert_eq!(rate_at(0, 1), 55_455_292_386);
}

#[test]
fn largest_allowed_curve_does_not_overflow() {
    let max = RateCurve {
        linear_coeff_wad: MAX_RATE_COEFF_WAD,
        jump_coeff_wad: MAX_RATE_COEFF_WAD,
        rate_multiplier_wad: MAX_RATE_COEFF_WAD,
    };
    assert!(borrow_rate_per_second_wad(&max, WAD).is_ok());
}

#[test]
fn curve_validation_rejects_zero_and_oversized_coefficients() {
    assert!(DEFAULT_RATE_CURVE.validate().is_ok());
    assert!(RateCurve { linear_coeff_wad: 0, ..DEFAULT_RATE_CURVE }.validate().is_err());
    assert!(RateCurve { jump_coeff_wad: 0, ..DEFAULT_RATE_CURVE }.validate().is_err());
    assert!(RateCurve { rate_multiplier_wad: 0, ..DEFAULT_RATE_CURVE }.validate().is_err());
    assert!(RateCurve { rate_multiplier_wad: MAX_RATE_COEFF_WAD + 1, ..DEFAULT_RATE_CURVE }.validate().is_err());
}

#[test]
fn accrue_one_year_at_half_utilization() {
    let reserve = reserve_at_half_utilization();
    let accrual = accrue(&reserve, SECONDS_PER_YEAR as i64).unwrap();
    assert_eq!(accrual.interest_accrued, 175_000);
    assert_eq!(accrual.new_total_borrow_assets, 1_175_000);
    assert_eq!(accrual.new_accrued_protocol_fees, 35_000);
    assert!(accrual.new_interest_remainder_wad > 0 && accrual.new_interest_remainder_wad < WAD);
}

#[test]
fn accruing_every_second_charges_what_one_accrual_charges() {
    let start = reserve_at_half_utilization();
    let once = accrue(&start, 1_000).unwrap().new_total_borrow_assets;
    let mut reserve = reserve_at_half_utilization();
    for now in 1..=1_000 {
        reserve.accrue_interest(now).unwrap();
    }
    assert!(once > start.total_borrow_assets, "a thousand seconds of interest");
    assert!(reserve.total_borrow_assets.abs_diff(once) <= 1, "{} vs {once}", reserve.total_borrow_assets);
}

#[test]
fn the_protocol_fee_is_not_lost_to_rounding_when_accrued_often() {
    let big = Reserve { accounted_liquidity_assets: 50_000_000, total_borrow_assets: 50_000_000, total_borrow_shares: 50_000_000, ..reserve_at_half_utilization() };
    let (borrowed, reserve_factor_bps) = (big.total_borrow_assets, big.reserve_factor_bps);
    let mut reserve = big;
    for now in 1..=86_400 {
        reserve.accrue_interest(now).unwrap();
    }
    let interest = reserve.total_borrow_assets - borrowed;
    let expected = interest * u64::from(reserve_factor_bps) / 10_000;
    assert!(expected > 1_000, "a day of interest at 20%: {expected}");
    assert!(reserve.accrued_protocol_fees.abs_diff(expected) <= 1, "{} vs {expected}", reserve.accrued_protocol_fees);
}

#[test]
fn the_carried_remainder_is_dropped_when_nothing_is_borrowed() {
    let reserve = Reserve { total_borrow_assets: 0, total_borrow_shares: 0, interest_remainder_wad: WAD / 2, ..reserve_at_half_utilization() };
    assert_eq!(accrue(&reserve, 10).unwrap().new_interest_remainder_wad, 0);
}

#[test]
fn accrue_is_a_no_op_without_elapsed_time_or_debt() {
    let reserve = reserve_at_half_utilization();
    assert_eq!(accrue(&reserve, 0).unwrap().interest_accrued, 0);

    let no_debt = Reserve { total_borrow_assets: 0, total_borrow_shares: 0, ..reserve_at_half_utilization() };
    assert_eq!(accrue(&no_debt, SECONDS_PER_YEAR as i64).unwrap().interest_accrued, 0);
}

#[test]
fn accrue_rejects_timestamp_regression() {
    let reserve = Reserve { last_update_timestamp: 100, ..reserve_at_half_utilization() };
    assert!(accrue(&reserve, 99).is_err());
}
