use crate::env::Rng;
use anchor_lang::prelude::*;
use vanna_credit_layer::constants::{BASIS_POINTS, MAX_HEALTH_LINE_BPS, MIN_HEALTH_LINE_BPS, SECONDS_PER_YEAR, WAD};
use vanna_credit_layer::math::{mul_div_ceil, mul_div_floor, mul_div_ratio};
use vanna_credit_layer::math::{calculate_health, CollateralValuation, DebtValuation};
use vanna_credit_layer::math::{accrue, borrow_rate_per_second_wad, utilization_wad};
use vanna_credit_layer::math::{
    assets_to_debt_shares_up, assets_to_supply_shares_down, available_lender_cash, debt_shares_to_assets_up, lender_total_assets, supply_shares_to_assets_down,
};
use vanna_credit_layer::state::debt_position::DebtPosition;
use vanna_credit_layer::state::reserve::{RateCurve, Reserve};

const CASES: u64 = 200_000;
const MAINNET_CURVE: RateCurve = RateCurve {
    linear_coeff_wad: 10_000_000_000_000_000,
    jump_coeff_wad: 300_000_000_000_000_000,
    rate_multiplier_wad: 3_500_000_000_000_000_000,
};

fn limbs(value: u128) -> [u64; 4] {
    [value as u32 as u64, (value >> 32) as u32 as u64, (value >> 64) as u32 as u64, (value >> 96) as u32 as u64]
}

fn reference_mul_div(a: u128, b: u128, denom: u128) -> Option<(u128, bool)> {
    let (la, lb) = (limbs(a), limbs(b));
    let mut product = [0u64; 8];
    for (i, x) in la.iter().enumerate() {
        let mut carry = 0u64;
        for (j, y) in lb.iter().enumerate() {
            let cell = product[i + j] + x * y + carry;
            product[i + j] = cell & 0xFFFF_FFFF;
            carry = cell >> 32;
        }
        product[i + 4] += carry;
    }
    let ld = limbs(denom);
    let divisor = [ld[0], ld[1], ld[2], ld[3], 0u64];
    let mut remainder = [0u64; 5];
    let mut quotient = [0u64; 8];
    for bit in (0..256).rev() {
        let mut carry = (product[bit / 32] >> (bit % 32)) & 1;
        for cell in remainder.iter_mut() {
            let next = (*cell << 1) | carry;
            *cell = next & 0xFFFF_FFFF;
            carry = next >> 32;
        }
        let greater_or_equal = (0..5).rev().find_map(|i| match remainder[i].cmp(&divisor[i]) {
            std::cmp::Ordering::Equal => None,
            order => Some(order == std::cmp::Ordering::Greater),
        }).unwrap_or(true);
        if greater_or_equal {
            let mut borrow = 0i64;
            for i in 0..5 {
                let cell = remainder[i] as i64 - divisor[i] as i64 - borrow;
                borrow = i64::from(cell < 0);
                remainder[i] = (cell + (borrow << 32)) as u64;
            }
            quotient[bit / 32] |= 1 << (bit % 32);
        }
    }
    if quotient[4..].iter().any(|limb| *limb != 0) {
        return None;
    }
    let value = quotient[0] as u128 | (quotient[1] as u128) << 32 | (quotient[2] as u128) << 64 | (quotient[3] as u128) << 96;
    Some((value, remainder.iter().any(|limb| *limb != 0)))
}

fn interesting(rng: &mut Rng) -> u128 {
    const EDGES: [u128; 16] = [
        0,
        1,
        2,
        3,
        u64::MAX as u128,
        1u128 << 64,
        (1u128 << 64) + 1,
        (1u128 << 96) - 1,
        (1u128 << 127) - 1,
        1u128 << 127,
        (1u128 << 127) + 1,
        u128::MAX - 1,
        u128::MAX,
        WAD,
        WAD + 1,
        crate::common::BORROW_LINE_BPS as u128 * (WAD / BASIS_POINTS as u128),
    ];
    match rng.below(4) {
        0 => EDGES[rng.below(EDGES.len() as u64) as usize],
        1 => rng.wide(),
        _ => {
            let bits = rng.below(129) as u32;
            if bits == 0 {
                0
            } else {
                rng.wide() >> (128 - bits)
            }
        }
    }
}

/// `mul_div_ratio` scales a value of any size by a ratio of two `u64` amounts (a collateral cap); the reference does
/// the same in 256 bits.
#[test]
fn mul_div_ratio_matches_an_independent_big_integer_reference() {
    let mut rng = Rng(0xA11C_E000_0000_0001);
    let mut checked = (0u64, 0u64);
    for _ in 0..CASES {
        let (value, n, d) = (interesting(&mut rng), interesting(&mut rng) as u64, interesting(&mut rng) as u64);
        if d == 0 {
            assert!(mul_div_ratio(value, n, d).is_err());
            continue;
        }
        match reference_mul_div(value, u128::from(n), u128::from(d)) {
            None => {
                assert!(mul_div_ratio(value, n, d).is_err(), "overflow must be refused: {value} {n} {d}");
                checked.1 += 1;
            }
            Some((quotient, _)) => {
                assert_eq!(mul_div_ratio(value, n, d).unwrap(), quotient, "{value} * {n} / {d}");
                checked.0 += 1;
            }
        }
    }
    assert!(checked.0 > 10_000 && checked.1 > 1_000, "both outcomes exercised: {checked:?}");
}

#[test]
fn narrow_mul_div_agrees_with_the_reference_or_refuses() {
    let mut rng = Rng(0xA11C_E000_0000_0002);
    for _ in 0..CASES {
        let (a, b, denom) = (interesting(&mut rng), interesting(&mut rng), interesting(&mut rng).max(1));
        let exact = a.checked_mul(b);
        match exact {
            None => assert!(mul_div_floor(a, b, denom).is_err() && mul_div_ceil(a, b, denom).is_err()),
            Some(product) => {
                assert_eq!(mul_div_floor(a, b, denom).unwrap(), product / denom);
                assert_eq!(mul_div_ceil(a, b, denom).unwrap(), product.div_ceil(denom));
            }
        }
    }
}

fn amount(rng: &mut Rng) -> u64 {
    match rng.below(5) {
        0 => rng.between(1, 10),
        1 => rng.between(1, 1_000_000),
        2 => rng.between(1, 1_000_000_000_000),
        3 => rng.between(1, 1u64 << 52),
        _ => rng.between(1, 100),
    }
}

#[test]
fn supplying_then_redeeming_never_returns_more_than_was_put_in() {
    let mut rng = Rng(0xA11C_E000_0000_0003);
    for _ in 0..CASES {
        let (assets, total_assets, total_shares) = (amount(&mut rng), amount(&mut rng), amount(&mut rng));
        let Ok(shares) = assets_to_supply_shares_down(assets, total_shares, total_assets) else {
            continue;
        };
        // The program refuses a supply whose share count would not fit (`total_supply_shares` is a u64).
        let Some(shares_after) = total_shares.checked_add(shares) else {
            continue;
        };
        let Ok(back) = supply_shares_to_assets_down(shares, shares_after, total_assets + assets) else {
            continue;
        };
        assert!(back <= assets, "in {assets}, out {back}, pool {total_assets}/{total_shares}");
        let before = u128::from(total_assets) * (u128::from(total_shares) + u128::from(shares));
        let after = (u128::from(total_assets) + u128::from(assets)) * u128::from(total_shares);
        assert!(after >= before, "a new lender never lowers the share price");
    }
}

#[test]
fn borrowing_never_owes_less_than_was_taken() {
    let mut rng = Rng(0xA11C_E000_0000_0004);
    for _ in 0..CASES {
        let (assets, total_assets) = (amount(&mut rng), amount(&mut rng));
        let total_shares = u128::from(rng.between(1, total_assets));
        let shares = assets_to_debt_shares_up(assets, total_shares, total_assets).unwrap();
        let owed = debt_shares_to_assets_up(shares, total_shares + shares, total_assets + assets).unwrap();
        assert!(owed >= assets, "took {assets}, owes {owed}, pool {total_assets}/{total_shares}");
        assert!(shares >= u128::from(assets) * total_shares / u128::from(total_assets), "shares round up");
    }
}

#[test]
fn empty_pools_convert_one_to_one_and_lender_cash_excludes_fees() {
    assert_eq!(assets_to_supply_shares_down(55, 0, 0).unwrap(), 55);
    assert_eq!(supply_shares_to_assets_down(55, 0, 0).unwrap(), 0);
    assert_eq!(assets_to_debt_shares_up(55, 0, 0).unwrap(), 55);
    assert_eq!(debt_shares_to_assets_up(0, 0, 0).unwrap(), 0);
    assert!(debt_shares_to_assets_up(1, 0, 0).is_err());
    assert_eq!(available_lender_cash(100, 40), 60);
    assert_eq!(available_lender_cash(40, 100), 0);
    assert_eq!(lender_total_assets(100, 50, 30).unwrap(), 120);
    assert!(lender_total_assets(1, 1, 3).is_err());
}

#[test]
fn the_rate_rises_with_utilization_and_matches_the_formula_everywhere() {
    let mut last = 0u128;
    for step in 0..=2_000u128 {
        let util = WAD * step / 2_000;
        let rate = borrow_rate_per_second_wad(&MAINNET_CURVE, util).unwrap();
        assert!(rate >= last, "utilization {util}");
        last = rate;
        let u = util as f64 / WAD as f64;
        let expected = 3.5 * (0.01 * u + 0.01 * u.powi(32) + 0.3 * u.powi(64)) / SECONDS_PER_YEAR as f64;
        let actual = rate as f64 / WAD as f64;
        assert!((actual - expected).abs() <= expected * 1e-6 + 2e-18, "u {u}: {actual} vs {expected}");
    }
}

#[test]
fn utilization_stays_between_zero_and_one() {
    let mut rng = Rng(0xA11C_E000_0000_0005);
    for _ in 0..CASES {
        let (cash, borrowed) = (amount(&mut rng), amount(&mut rng));
        let util = utilization_wad(cash, borrowed).unwrap();
        assert!(util <= WAD);
    }
    assert_eq!(utilization_wad(0, 0).unwrap(), 0);
    assert_eq!(utilization_wad(0, 5).unwrap(), WAD);
    assert_eq!(utilization_wad(5, 0).unwrap(), 0);
}

pub fn blank_reserve() -> Reserve {
    Reserve {
        asset_config: Pubkey::default(),
        underlying_mint: Pubkey::default(),
        liquidity_vault: Pubkey::default(),
        share_mint: Pubkey::default(),
        supply_cap: u64::MAX,
        borrow_cap: u64::MAX,
        accounted_liquidity_assets: 0,
        total_borrow_assets: 0,
        total_borrow_shares: 0,
        accrued_protocol_fees: 0,
        last_update_timestamp: 0,
        rate_curve: MAINNET_CURVE,
        reserve_factor_bps: 1_000,
        status: 0,
        bump: 255,
        total_supply_shares: 0,
        interest_remainder_wad: 0,
        fee_remainder: 0,
        reserved: [0; 112],
    }
}

fn position() -> DebtPosition {
    DebtPosition { margin_account: Pubkey::default(), reserve: Pubkey::default(), borrow_shares: 0, bump: 0, reserved: [0; 48] }
}

#[test]
fn accrual_conserves_interest_and_keeps_its_remainders_in_range() {
    let mut rng = Rng(0xA11C_E000_0000_0006);
    for _ in 0..CASES / 4 {
        let mut reserve = blank_reserve();
        reserve.accounted_liquidity_assets = amount(&mut rng);
        reserve.total_borrow_assets = amount(&mut rng);
        reserve.total_borrow_shares = u128::from(reserve.total_borrow_assets);
        reserve.reserve_factor_bps = rng.below(BASIS_POINTS + 1) as u16;
        reserve.fee_remainder = rng.below(BASIS_POINTS);
        reserve.interest_remainder_wad = rng.wide() % WAD;
        let elapsed = rng.below(30 * 86_400) as i64;
        let before = (reserve.total_borrow_assets, reserve.accrued_protocol_fees);
        let result = accrue(&reserve, elapsed).unwrap();
        assert_eq!(result.new_total_borrow_assets - before.0, result.interest_accrued);
        assert!(result.new_interest_remainder_wad < WAD);
        assert!(result.new_fee_remainder < BASIS_POINTS);
        let fee = result.new_accrued_protocol_fees - before.1;
        assert!(fee <= result.interest_accrued + 1, "the fee is never more than the interest plus a carried unit");
    }
}

#[test]
fn time_cannot_run_backwards_and_no_debt_means_no_interest() {
    let mut reserve = blank_reserve();
    reserve.last_update_timestamp = 100;
    assert!(accrue(&reserve, 99).is_err());
    reserve.accounted_liquidity_assets = 1_000;
    let idle = accrue(&reserve, 1_000_000).unwrap();
    assert_eq!((idle.new_total_borrow_assets, idle.interest_accrued), (0, 0));
}

#[test]
fn mainnet_sized_pools_cannot_overflow_interest_even_after_ten_idle_years_at_full_utilization() {
    let ten_years = 10 * SECONDS_PER_YEAR as i64;
    for cap in [4_000_000u64 * 1_000_000, 24_000u64 * 1_000_000_000] {
        let mut reserve = blank_reserve();
        reserve.total_borrow_assets = cap;
        reserve.total_borrow_shares = u128::from(cap);
        let result = accrue(&reserve, ten_years).expect("no overflow at the mainnet borrow cap");
        assert!(result.new_total_borrow_assets > cap * 10, "1,120% over ten years: {}", result.new_total_borrow_assets);
    }
}

#[test]
fn a_margin_is_never_both_healthy_enough_to_borrow_and_liquidatable() {
    let at = |collateral: u128, debt: u128| calculate_health(&[CollateralValuation { collateral_value: collateral }], &[DebtValuation { debt_value: debt }]).unwrap();
    let mut rng = Rng(0xA11C_E000_0000_0007);
    let lines = [MIN_HEALTH_LINE_BPS, crate::common::BORROW_LINE_BPS, MAX_HEALTH_LINE_BPS].map(|bps| u128::from(bps) * (WAD / u128::from(BASIS_POINTS)));
    for _ in 0..CASES {
        let (collateral, debt) = (u128::from(amount(&mut rng)), u128::from(amount(&mut rng)));
        let health = at(collateral, debt);
        for line in lines {
            assert!(health.is_above(line) != health.is_liquidatable(line), "{collateral}/{debt} at {line}");
        }
    }
    let debt_free = calculate_health(&[CollateralValuation { collateral_value: 5 }], &[]).unwrap();
    for line in lines {
        assert!(debt_free.is_above(line) && !debt_free.is_liquidatable(line));
    }
    assert_eq!(debt_free.health_factor_wad, u128::MAX);
}

struct Pool {
    reserve: Reserve,
    positions: Vec<DebtPosition>,
    lenders: Vec<u64>,
    borrowed: u128,
    repaid: u128,
    interest: u128,
    now: i64,
}

impl Pool {
    fn new(lender_count: usize, borrower_count: usize) -> Self {
        Self {
            reserve: blank_reserve(),
            positions: (0..borrower_count).map(|_| position()).collect(),
            lenders: vec![0; lender_count],
            borrowed: 0,
            repaid: 0,
            interest: 0,
            now: 0,
        }
    }

    fn debt_of(&self, at: usize) -> u64 {
        debt_shares_to_assets_up(self.positions[at].borrow_shares, self.reserve.total_borrow_shares, self.reserve.total_borrow_assets).unwrap()
    }

    fn accrue(&mut self, elapsed: i64) {
        self.now += elapsed;
        let before = self.reserve.total_borrow_assets;
        self.reserve.accrue_interest(self.now).unwrap();
        self.interest += u128::from(self.reserve.total_borrow_assets - before);
    }

    fn supply(&mut self, at: usize, assets: u64) -> Option<u64> {
        let total = self.reserve.lender_assets().ok()?;
        let shares = assets_to_supply_shares_down(assets, self.reserve.total_supply_shares, total).ok()?;
        let out = if self.reserve.total_supply_shares == 0 { shares.checked_sub(1_000).filter(|s| *s > 0)? } else { shares };
        if out == 0 {
            return None;
        }
        self.reserve.accounted_liquidity_assets += assets;
        self.reserve.total_supply_shares += shares;
        self.lenders[at] += out;
        Some(out)
    }

    fn redeem(&mut self, at: usize, shares: u64) -> Option<u64> {
        if shares == 0 || self.lenders[at] < shares {
            return None;
        }
        let total = self.reserve.lender_assets().ok()?;
        let out = supply_shares_to_assets_down(shares, self.reserve.total_supply_shares, total).ok()?;
        if out == 0 || out > available_lender_cash(self.reserve.accounted_liquidity_assets, self.reserve.accrued_protocol_fees) {
            return None;
        }
        self.lenders[at] -= shares;
        self.reserve.total_supply_shares -= shares;
        self.reserve.accounted_liquidity_assets -= out;
        Some(out)
    }

    fn borrow(&mut self, at: usize, assets: u64) -> bool {
        if assets == 0 || assets > available_lender_cash(self.reserve.accounted_liquidity_assets, self.reserve.accrued_protocol_fees) {
            return false;
        }
        let shares = assets_to_debt_shares_up(assets, self.reserve.total_borrow_shares, self.reserve.total_borrow_assets).unwrap();
        self.reserve.accounted_liquidity_assets -= assets;
        self.reserve.total_borrow_assets += assets;
        self.reserve.total_borrow_shares += shares;
        self.positions[at].credit_shares(shares).unwrap();
        self.borrowed += u128::from(assets);
        true
    }

    fn repay(&mut self, at: usize, amount: u64) -> Option<(u64, u64)> {
        let debt = self.debt_of(at);
        if debt == 0 {
            return None;
        }
        let received = amount.min(debt);
        if received == 0 {
            return None;
        }
        let mut position = self.positions[at].clone();
        let reserve = &mut self.reserve;
        reserve.repay(&mut position, received, debt).unwrap();
        self.positions[at] = position;
        self.repaid += u128::from(received);
        Some((received, debt))
    }

    fn share_price_never_fell(&self, before: (u64, u64)) -> bool {
        let total = self.reserve.lender_assets().unwrap();
        let (old_assets, old_shares) = before;
        u128::from(total) * u128::from(old_shares) >= u128::from(old_assets) * u128::from(self.reserve.total_supply_shares)
    }
}

fn run_pool(seed: u64, steps: u64, max_amount: u64, lender_seed: u64) -> (u64, u64) {
    let mut rng = Rng(seed);
    let mut pool = Pool::new(3, 3);
    pool.supply(0, lender_seed).unwrap();
    let (mut zero_asset_states, mut forgiven) = (0u64, 0u64);
    for _ in 0..steps {
        let before = (pool.reserve.lender_assets().unwrap(), pool.reserve.total_supply_shares);
        let who = rng.below(3) as usize;
        match rng.below(6) {
            0 => {
                pool.supply(who, rng.between(1, max_amount));
            }
            1 => {
                let held = pool.lenders[who];
                pool.redeem(who, rng.below(held + 1));
            }
            2 => {
                pool.borrow(who, rng.between(1, max_amount));
            }
            3 => {
                let debt_before = pool.debt_of(who);
                let others: Vec<u64> = (0..3).map(|i| pool.debt_of(i)).collect();
                if let Some((paid, debt)) = pool.repay(who, rng.between(1, max_amount)) {
                    assert_eq!(debt, debt_before);
                    let debt_after = pool.debt_of(who);
                    assert!(u128::from(debt_after) + u128::from(paid) >= u128::from(debt_before), "paying {paid} cut a debt of {debt_before} to {debt_after}");
                    for (i, other) in others.iter().enumerate() {
                        if i != who {
                            assert!(pool.debt_of(i) + 1 >= *other || pool.debt_of(i) * 1000 + 1000 >= *other * 999, "another borrower's debt fell from {other} to {}", pool.debt_of(i));
                        }
                    }
                }
            }
            4 => {
                let held = pool.debt_of(who);
                if held > 0 {
                    let tracked = pool.reserve.total_borrow_assets;
                    if pool.repay(who, held).is_some() && pool.reserve.total_borrow_shares == 0 && tracked > held {
                        forgiven += tracked - held;
                    }
                    assert_eq!(pool.positions[who].borrow_shares, 0, "a full repayment burns every share");
                }
            }
            _ => pool.accrue(rng.below(86_400 * 30) as i64),
        }
        assert!(pool.share_price_never_fell(before), "the lender share price fell: {before:?}");
        let sum: u128 = pool.positions.iter().map(|p| p.borrow_shares).sum();
        assert_eq!(sum, pool.reserve.total_borrow_shares, "position shares add up to the total");
        let tracked = pool.borrowed + pool.interest - pool.repaid;
        assert!(tracked >= u128::from(pool.reserve.total_borrow_assets), "assets appeared from nowhere");
        forgiven = forgiven.max((tracked - u128::from(pool.reserve.total_borrow_assets)) as u64);
        if pool.reserve.total_borrow_shares > 0 && pool.reserve.total_borrow_assets == 0 {
            zero_asset_states += 1;
        }
        assert!(u128::from(pool.reserve.total_borrow_assets) >= pool.reserve.total_borrow_shares, "assets never fall below shares");
        assert_eq!(pool.reserve.total_borrow_shares == 0, pool.reserve.total_borrow_assets == 0, "zero assets exactly when zero shares");
        for i in 0..3 {
            assert_eq!(pool.positions[i].borrow_shares > 0, pool.debt_of(i) > 0, "a position with shares always owes something");
        }
        assert!(u128::from(pool.reserve.accrued_protocol_fees) <= u128::from(pool.reserve.accounted_liquidity_assets) + u128::from(pool.reserve.total_borrow_assets));
    }
    (zero_asset_states, forgiven)
}

#[test]
fn pool_accounting_holds_for_random_sequences_at_realistic_size() {
    let mut worst = (0, 0);
    for seed in 1..=40 {
        let result = run_pool(0xBEEF_0000 + seed, 3_000, 5_000_000_000, 1_000_000_000_000);
        worst = (worst.0.max(result.0), worst.1.max(result.1));
    }
    assert_eq!(worst.0, 0, "shares with no assets never happen");
    assert!(worst.1 <= 3 * 3_000, "rounding forgiveness stays dust: {worst:?}");
}

#[test]
fn pool_accounting_holds_for_random_sequences_of_dust_amounts() {
    for seed in 1..=60 {
        let (zero_asset_states, _) = run_pool(0xD057_0000 + seed, 3_000, 20, 1_500);
        assert_eq!(zero_asset_states, 0, "shares with no assets never happen, even at dust size");
    }
}

#[test]
fn the_mainnet_curve_charges_the_documented_annual_rates() {
    let table = [(50u128, 1.75f64), (80, 2.80), (90, 3.39), (95, 7.94), (98, 34.08), (99, 61.19), (100, 112.0)];
    for (utilization, percent) in table {
        let rate = borrow_rate_per_second_wad(&MAINNET_CURVE, WAD * utilization / 100).unwrap();
        let annual = rate as f64 / WAD as f64 * SECONDS_PER_YEAR as f64 * 100.0;
        assert!((annual - percent).abs() < 0.01, "at {utilization}%: {annual}");
    }
}

#[test]
fn the_transfer_fee_gross_up_always_delivers_the_requested_amount() {
    use anchor_spl::token_2022::spl_token_2022::extension::transfer_fee::TransferFee;
    let mut rng = Rng(0xA11C_E000_0000_0009);
    for _ in 0..CASES {
        let bps = rng.between(1, 9_999) as u16;
        let cap = if rng.chance(30) { rng.between(1, 1_000_000) } else { u64::MAX };
        let fee = TransferFee { epoch: 0.into(), maximum_fee: cap.into(), transfer_fee_basis_points: bps.into() };
        let net = rng.between(1, 1u64 << 50);
        let inverse = fee.calculate_inverse_fee(net).unwrap();
        let gross = net + inverse;
        let charged = fee.calculate_fee(gross).unwrap();
        assert_eq!(gross - charged, net, "bps {bps} cap {cap} net {net}");
    }
}
