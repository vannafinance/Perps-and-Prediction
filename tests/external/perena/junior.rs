use crate::common::perena::*;
use crate::common::*;
use crate::env::*;
use vanna_credit_layer::errors::VannaError;
use vanna_credit_layer::events::{Borrowed, MarginExecuted};

#[test]
fn usdc_becomes_junior_at_the_junior_share_price() {
    let mut env = setup();
    let (user, margin) = env.user_with_usdc(1_000 * USDC);
    let (price, usdc_price) = (perena_share_price(&env.svm, &USD_STAR_JUNIOR), perena_usdc_price(&env.svm));
    let meta = env.junior_deposit(&user, 1_000 * USDC).expect("deposit USDC into USD* Junior");

    let shares = env.balance(&margin, &USD_STAR_JUNIOR);
    let expected = (1_000 * USDC) as u128 * usdc_price as u128 / price as u128;
    assert!(shares as u128 <= expected && expected - shares as u128 <= expected / 100_000, "{shares} Junior shares, expected {expected}");
    let executed: MarginExecuted = cpi_event(&meta);
    assert_eq!((executed.received[0].mint, executed.received[0].amount), (USD_STAR_JUNIOR, shares));
}

#[test]
fn junior_counts_at_the_junior_share_price_in_the_health_factor() {
    let mut env = setup();
    let (user, margin) = env.user_with_usdc(1_000 * USDC);
    env.junior_deposit(&user, 1_000 * USDC).unwrap();
    let shares = env.balance(&margin, &USD_STAR_JUNIOR);
    let price = perena_share_price(&env.svm, &USD_STAR_JUNIOR);
    assert_ne!(price, perena_share_price(&env.svm, &USD_STAR), "Junior has its own price");

    let meta = env.borrow(&user, 2_000 * USDC).expect("borrow against Junior");
    let borrowed: Borrowed = event(&meta.logs);
    let expected = borrow_health_of(
        &[usd(&USD_STAR_JUNIOR, shares, price), usd(&PERENA_USDC, 2_000 * USDC, 0)],
        &[usdc_debt(2_000 * USDC)],
    );
    assert_eq!(borrowed.borrow_health_factor_wad, expected);
}

#[test]
fn an_instant_junior_exit_pays_the_early_fee() {
    let mut env = setup();
    let (user, margin) = env.user_with_usdc(1_000 * USDC);
    env.junior_deposit(&user, 1_000 * USDC).unwrap();
    let shares = env.balance(&margin, &USD_STAR_JUNIOR);
    env.junior_withdraw(&user, shares).expect("instant Junior exit");

    let usdc = env.balance(&margin, &PERENA_USDC);
    assert_eq!(env.balance(&margin, &USD_STAR_JUNIOR), 0);
    assert!(usdc > 985 * USDC && usdc < 995 * USDC, "1,000 USDC less the 1% early fee: {usdc}");
}

#[test]
fn an_instant_junior_exit_that_breaks_the_health_factor_is_refused() {
    let mut env = setup();
    let (user, margin) = env.user_with_usdc(100 * USDC);
    // Just above the 1.25 borrow line, so the instant exit's 1% fee takes the margin under it.
    env.borrow(&user, 390 * USDC).expect("HF 490 / 390 = 1.256");
    env.junior_deposit(&user, 490 * USDC).expect("everything into Junior");
    let shares = env.balance(&margin, &USD_STAR_JUNIOR);

    assert_vanna_error(env.junior_withdraw(&user, shares), VannaError::HealthFactorTooLow);
    assert_eq!(env.balance(&margin, &USD_STAR_JUNIOR), shares, "the refused exit rolled back");
    env.junior_withdraw(&user, shares / 10).expect("a small exit keeps the margin above 1.25");
}
