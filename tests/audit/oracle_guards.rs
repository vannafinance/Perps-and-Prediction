use crate::common::*;
use crate::env::*;
use anchor_lang::prelude::*;
use solana_signer::Signer as SvmSigner;
use vanna_credit_layer::errors::VannaError;
use vanna_oracle::price::{normalize_token_value, stalest, within_age};
use vanna_oracle::kamino::ReserveRate;
use vanna_oracle::Price;

const SCOPE_ENTRY: u16 = 40;
const TWAP_ENTRY: u16 = 41;

fn price(value: u64, exponent: i32) -> Price {
    Price { value, exponent }
}

#[test]
fn assets_round_down_and_liabilities_round_up() {
    assert_eq!(normalize_token_value(1, 1, -8, 9, false).unwrap(), 0);
    assert_eq!(normalize_token_value(1, 1, -8, 9, true).unwrap(), 1);
    assert_eq!(normalize_token_value(1_000_000, USDC_PRICE, -8, 6, false).unwrap(), USD);
    assert_eq!(normalize_token_value(1_000_000, USDC_PRICE, -8, 6, true).unwrap(), USD);
    assert_eq!(normalize_token_value(3, 1, 0, 0, false).unwrap(), 3 * USD);
    assert!(normalize_token_value(1, 0, -8, 6, false).is_err(), "a zero price is an error");
    assert!(normalize_token_value(1, -1, -8, 6, false).is_err(), "and so is a negative one");
}

#[test]
fn large_balances_do_not_overflow_a_token_valuation() {
    assert!(normalize_token_value(u128::from(u64::MAX), i64::MAX, -8, 6, false).is_ok());
    assert!(normalize_token_value(u128::from(u64::MAX), USDC_PRICE, -8, 0, true).is_ok());
    assert!(normalize_token_value(u128::from(u64::MAX), i64::MAX, -8, 0, true).is_err(), "only an impossible price on a zero-decimal token overflows, and it refuses rather than wraps");
    assert!(normalize_token_value(u128::from(u64::MAX), USDC_PRICE, -8, 9, false).is_ok());
}

#[test]
fn prices_keep_their_magnitude_when_a_product_is_shortened() {
    let product = price(i64::MAX as u64, -9).checked_mul(price(i64::MAX as u64, -9)).unwrap();
    assert!(product.value <= i64::MAX as u64);
    let exact = (i64::MAX as f64).powi(2) * 1e-18;
    let got = product.value as f64 * 10f64.powi(product.exponent);
    assert!((got - exact).abs() / exact < 1e-9, "{got} vs {exact}");
    assert!(Price::new(0, -8).is_err());
    assert_eq!(Price::new(10, -8).unwrap(), price(10, -8));
}

#[test]
fn twap_divergence_is_measured_exactly_at_the_limit_and_refuses_on_overflow() {
    let spot = price(100_000_000, -8);
    assert!(!spot.diverges_from(price(103_000_000, -8), 300));
    assert!(spot.diverges_from(price(103_000_001, -8), 300));
    assert!(!spot.diverges_from(price(97_000_000, -8), 300));
    assert!(spot.diverges_from(price(96_999_999, -8), 300));
    assert!(!spot.diverges_from(price(1_000_000, -6), 0), "the same price in another exponent");
    assert!(spot.diverges_from(price(1, 30), 10_000), "an impossible scale counts as diverged");
    assert!(!price(u64::MAX >> 1, 0).diverges_from(price(u64::MAX >> 1, 0), 1));
}

#[test]
fn freshness_is_symmetric_and_a_chain_is_as_old_as_its_oldest_entry() {
    assert!(within_age(1_000, 1_000, 0));
    assert!(within_age(1_000, 880, 120));
    assert!(!within_age(1_000, 879, 120));
    assert!(within_age(1_000, 1_120, 120), "a little in the future is tolerated up to the same limit");
    assert!(!within_age(1_000, 1_121, 120));
    assert_eq!(stalest(1_000, 900, 950), 900);
    assert_eq!(stalest(1_000, 1_200, 950), 1_200);
}

#[test]
fn a_receipt_is_priced_at_the_reserve_rate_rounding_down_and_an_empty_reserve_prices_nothing() {
    use vanna_oracle::Price;
    let rate = |total_liquidity, collateral_supply| ReserveRate { liquidity_mint: Pubkey::default(), liquidity_decimals: 6, total_liquidity, collateral_supply };
    let dollar = Price { value: 1, exponent: 0 };
    let receipt = rate(1_100, 1_000).price_per_receipt(dollar, 6).unwrap();
    assert_eq!(receipt.value_of(1_000_000, 6, false).unwrap(), 1_100_000_000, "one receipt redeems for $1.10");
    let thirds = rate(2, 3).price_per_receipt(dollar, 6).unwrap();
    assert_eq!(thirds.value_of(3_000_000, 6, false).unwrap(), 1_999_999_999, "2/3 rounds down");
    // 1 kSOL (6 decimals) redeems for 0.001164 SOL (9 decimals); SOL at $63.
    let ksol_rate = ReserveRate { liquidity_decimals: 9, ..rate(1_164_000, 1_000_000) };
    let ksol = ksol_rate.price_per_receipt(Price { value: 6_300_000_000, exponent: -8 }, 6).unwrap();
    assert_eq!(ksol.value_of(1_000_000, 6, false).unwrap(), 73_332_000, "$0.073332");
    assert!(rate(1_100, 0).price_per_receipt(dollar, 6).is_err());
    assert!(rate(0, 1_000).price_per_receipt(dollar, 6).is_err());
}

struct ScopeEnv {
    env: Env,
    scope: Pubkey,
    mint: Pubkey,
}

fn with_scope_token(twap_bps: u16) -> ScopeEnv {
    let mut env = setup();
    let scope = Pubkey::new_unique();
    let now = env.now();
    set_scope_prices(&mut env.svm, &scope, &[(SCOPE_ENTRY, 100_000_000, 8, now), (TWAP_ENTRY, 100_000_000, 8, now)]);
    let a = env.admin.pubkey();
    let admin = env.admin.insecure_clone();
    let mint = create_mint(&mut env.svm, &admin, &a, 6);
    let oracle = scope_oracle(&scope, &[SCOPE_ENTRY], &[TWAP_ENTRY], 300, twap_bps);
    let ixs = ix_admin_register_asset_with(&a, &a, &mint, &anchor_spl::token::ID, oracle, &[], UNCAPPED, true);
    send(&mut env.svm, &admin, &ixs, &[]).unwrap();
    ScopeEnv { env, scope, mint }
}

impl ScopeEnv {
    fn mints(&self) -> Vec<Pubkey> {
        vec![self.env.usdc, self.env.sol, self.mint]
    }

    fn oracles(&self) -> Vec<Pubkey> {
        vec![self.env.sol_price, self.env.usdc_price, self.scope]
    }

    fn borrow_against(&mut self, user: &solana_keypair::Keypair, amount: u64) -> litesvm::types::TransactionResult {
        let (usdc, u) = (self.env.usdc, user.pubkey());
        let margin = margin_pda(&u).0;
        let groups = health_groups(&self.env.svm, &u, &self.mints(), Some(&usdc), Some(&usdc));
        let ix = ix_user_borrow(&u, &margin, &usdc, amount, u128::MAX, &with_oracles(groups, &self.oracles()));
        send(&mut self.env.svm, user, &[ix], &[])
    }
}

#[test]
fn a_spot_price_outside_the_twap_band_cannot_back_a_borrow_but_the_token_can_still_be_held() {
    let mut scope = with_scope_token(300);
    let (user, _) = scope.env.user();
    let mint = scope.mint;
    scope.env.give(&user.pubkey(), &mint, 1_000 * USDC);
    let margin = margin_pda(&user.pubkey()).0;
    send(&mut scope.env.svm, &user, &[ix_user_deposit_collateral(&user.pubkey(), &margin, &mint, 1_000 * USDC)], &[]).unwrap();
    scope.borrow_against(&user, 100 * USDC).expect("spot equals twap");
    let (now, key) = (scope.env.now(), scope.scope);
    set_scope_prices(&mut scope.env.svm, &key, &[(SCOPE_ENTRY, 104_000_000, 8, now), (TWAP_ENTRY, 100_000_000, 8, now)]);
    assert_vanna_error(scope.borrow_against(&user, 2_000 * USDC), VannaError::PriceTooDivergentFromTwap);
    set_scope_prices(&mut scope.env.svm, &key, &[(SCOPE_ENTRY, 103_000_000, 8, now), (TWAP_ENTRY, 100_000_000, 8, now)]);
    scope.borrow_against(&user, 2_000 * USDC).expect("3% is inside the band");
}

#[test]
fn a_debt_with_a_stale_price_blocks_every_valuation_path_of_that_margin() {
    let mut env = setup();
    let (user, margin) = env.deep_sol_borrower();
    env.set_sol_price(15_000_000_000);
    let (now, usdc_price, sol) = (env.now(), env.usdc_price, env.sol);
    set_price(&mut env.svm, &usdc_price, USDC_FEED, USDC_PRICE, 0, -8, now - 3_601);
    let (liquidator, _, _) = env.liquidator(5_000 * USDC);
    assert_vanna_error(env.close_out(&liquidator, &user.pubkey()), VannaError::StalePrice);
    assert_vanna_error(env.withdraw(&user, &sol, SOL), VannaError::StalePrice);
    assert_eq!(token_balance(&env.svm, &margin_vault_ata(&margin, &sol)), 10 * SOL);
    env.give(&user.pubkey(), &env.usdc.clone(), 0);
}

#[test]
fn a_price_update_without_full_verification_is_refused() {
    use anchor_lang::{AccountDeserialize, AccountSerialize};
    use pyth_solana_receiver_sdk::price_update::{PriceUpdateV2, VerificationLevel};
    let mut env = setup();
    let (user, _) = env.sol_borrower(10 * SOL, 100 * USDC);
    let (sol_price, usdc) = (env.sol_price, env.usdc);
    let mut account = env.svm.get_account(&sol_price).unwrap();
    let mut update = PriceUpdateV2::try_deserialize(&mut &account.data[..]).unwrap();
    update.verification_level = VerificationLevel::Partial { num_signatures: 5 };
    account.data.clear();
    update.try_serialize(&mut account.data).unwrap();
    env.svm.set_account(sol_price, account).unwrap();
    assert_vanna_error(env.borrow(&user, &usdc, USDC), VannaError::StalePrice);
}

/// Borrowing switches off at the pool: supply-only, repay-only and frozen all refuse a borrow, and active allows it.
#[test]
fn a_token_whose_pool_is_not_active_cannot_be_borrowed() {
    let mut env = setup();
    let (a, usdc, sol) = (env.admin.pubkey(), env.usdc, env.sol);
    let (user, _) = env.user();
    env.deposit(&user, &sol, 10 * SOL).unwrap();
    for status in [1u8, 2, 3] {
        env.admin_send(&[ix_admin_update_reserve_config(&a, &usdc, DEFAULT_RATE_CURVE, 1_000, UNCAPPED, UNCAPPED, status)]).unwrap();
        assert_vanna_error(env.borrow(&user, &usdc, USDC), VannaError::InvalidReserveStatus);
    }
    env.admin_send(&[ix_admin_update_reserve_config(&a, &usdc, DEFAULT_RATE_CURVE, 1_000, UNCAPPED, UNCAPPED, 0)]).unwrap();
    env.borrow(&user, &usdc, USDC).expect("an active pool lends");
}

#[test]
fn a_margin_at_its_debt_limit_cannot_open_another_debt() {
    let mut env = setup();
    let (a, usdc, sol) = (env.admin.pubkey(), env.usdc, env.sol);
    env.admin_send(&[ix_admin_set_margin_limits(&a, 16, 1)]).unwrap();
    let (user, _) = env.user();
    env.deposit(&user, &sol, 10 * SOL).unwrap();
    env.borrow(&user, &usdc, USDC).unwrap();
    assert_vanna_error(env.borrow(&user, &sol, 1_000), VannaError::TooManyAssets);
}

/// A refused borrow names the price check that kept a position from counting, and otherwise `HealthFactorTooLow`. A
/// token that is not collateral never counts toward borrowing, so its stale price does not decide the error.
#[test]
fn a_refusal_names_a_stale_price_only_when_that_price_could_have_counted() {
    let mut env = setup();
    let (a, sol, usdc) = (env.admin.pubkey(), env.sol, env.usdc);
    let (user, _) = env.sol_borrower(10 * SOL, 100 * USDC);
    advance_time(&mut env.svm, 2 * 3_600);
    let (now, usdc_price) = (env.now(), env.usdc_price);
    set_price(&mut env.svm, &usdc_price, USDC_FEED, USDC_PRICE, 0, -8, now);
    assert_vanna_error(env.borrow(&user, &usdc, USDC), VannaError::StalePrice);
    env.admin_send(&[ix_admin_update_asset_config(&a, &sol, UNCAPPED, false)]).unwrap();
    assert_vanna_error(env.borrow(&user, &usdc, USDC), VannaError::HealthFactorTooLow);
}


/// `Price::scaled` (a liquidity token's price turned into one per Kamino receipt) is exactly the floor of
/// `value × numerator × 10^k / denominator` at the exponent it reports, and keeps at least 18 digits.
#[test]
fn a_scaled_price_is_the_exact_floor_with_18_digits() {
    use vanna_oracle::Price;
    let mut seed = 0x5eed_u64;
    let mut next = |bound: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        1 + seed % bound
    };
    for _ in 0..100_000 {
        let (value, numerator, denominator) = (next(1_000_000_000), next(1_000_000_000), next(1_000_000_000));
        let (exponent, shift) = (-(next(18) as i32), next(7) as i32 - 4);
        let scaled = Price { value, exponent }.scaled(u128::from(numerator), u128::from(denominator), shift).unwrap();
        let k = u32::try_from(exponent + shift - scaled.exponent).expect("the result keeps more digits, never fewer");
        let exact = u128::from(value) * u128::from(numerator) * 10u128.pow(k) / u128::from(denominator);
        assert_eq!(u128::from(scaled.value), exact, "{value} × {numerator} / {denominator}");
        assert!(scaled.value >= 100_000_000_000_000_000, "18 digits: {}", scaled.value);
    }
    assert!(Price { value: 1, exponent: 0 }.scaled(0, 1, 0).is_err(), "a reserve holding nothing prices nothing");
    assert!(Price { value: 1, exponent: 0 }.scaled(1, 0, 0).is_err(), "nor one with no receipts");
}

/// `Price::new` drops the digits past an `i64` in one step; the result is the same as dropping them one at a time.
#[test]
fn a_price_trims_to_an_i64_exactly_as_digit_by_digit() {
    use vanna_oracle::Price;
    let one_by_one = |mut value: u128, mut exponent: i32| {
        while value > i64::MAX as u128 {
            value /= 10;
            exponent += 1;
        }
        (value as u64, exponent)
    };
    let mut seed = 0xfeed_u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for _ in 0..100_000 {
        let value = ((next() as u128) << 64 | next() as u128) >> (next() % 128);
        let Ok(price) = Price::new(value, -8) else {
            assert_eq!(value, 0);
            continue;
        };
        assert_eq!((price.value, price.exponent), one_by_one(value, -8), "{value}");
    }
    for value in [i64::MAX as u128, i64::MAX as u128 + 1, 10u128.pow(19), u128::MAX] {
        let price = Price::new(value, 0).unwrap();
        assert_eq!((price.value, price.exponent), one_by_one(value, 0));
    }
}
