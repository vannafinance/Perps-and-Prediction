use crate::common::perena::*;
use crate::common::*;
use crate::env::*;
use vanna_credit_layer::errors::VannaError;
use vanna_credit_layer::events::{Borrowed, MarginExecuted};

#[test]
fn usdc_becomes_usd_star_at_the_vault_share_price() {
    let mut env = setup();
    let (user, margin) = env.user_with_usdc(1_000 * USDC);
    let (price, usdc_price) = (perena_share_price(&env.svm, &USD_STAR), perena_usdc_price(&env.svm));
    let meta = env.deposit(&user, 1_000 * USDC).expect("deposit USDC into USD* through margin_execute");

    let shares = env.balance(&margin, &USD_STAR);
    let expected = (1_000 * USDC) as u128 * usdc_price as u128 / price as u128;
    assert!(shares as u128 <= expected && expected - shares as u128 <= expected / 100_000, "{shares} shares for 1,000 USDC, expected {expected}");
    assert_eq!(env.balance(&margin, &PERENA_USDC), 0);
    let executed: MarginExecuted = cpi_event(&meta);
    assert_eq!((executed.spent[0].mint, executed.spent[0].amount), (PERENA_USDC, 1_000 * USDC));
    assert_eq!((executed.received[0].mint, executed.received[0].amount), (USD_STAR, shares));
}

#[test]
fn usd_star_counts_at_its_share_price_in_the_health_factor() {
    let mut env = setup();
    let (user, margin) = env.user_with_usdc(1_000 * USDC);
    env.deposit(&user, 1_000 * USDC).unwrap();
    let shares = env.balance(&margin, &USD_STAR);
    let price = perena_share_price(&env.svm, &USD_STAR);

    let meta = env.borrow(&user, 2_000 * USDC).expect("borrow against USD*");
    let borrowed: Borrowed = event(&meta.logs);
    let expected = borrow_health_of(
        &[usd(&USD_STAR, shares, price), usd(&PERENA_USDC, 2_000 * USDC, 0)],
        &[usdc_debt(2_000 * USDC)],
    );
    assert_eq!(borrowed.borrow_health_factor_wad, expected);
    assert!(usd(&USD_STAR, shares, price) > 999_800_000_000, "USD* is worth its $999.85 deposit");

    assert_vanna_error(env.borrow(&user, 9_000 * USDC), VannaError::HealthFactorTooLow);
}

#[test]
fn borrowed_usdc_goes_into_usd_star_and_stays_health_checked() {
    let mut env = setup();
    let (user, margin) = env.user_with_usdc(1_000 * USDC);
    env.borrow(&user, 3_000 * USDC).unwrap();
    let meta = env.deposit(&user, 4_000 * USDC).expect("lever into USD*");
    let shares = env.balance(&margin, &USD_STAR);
    let price = perena_share_price(&env.svm, &USD_STAR);
    let executed: MarginExecuted = cpi_event(&meta);
    assert_eq!(executed.borrow_health_factor_wad, borrow_health_of(&[usd(&USD_STAR, shares, price)], &[usdc_debt(3_000 * USDC)]));
    assert!(executed.borrow_health_factor_wad > 1_300_000_000_000_000_000, "about $3,930 or more of USD* over $3,000 of debt");
}

#[test]
fn usd_star_goes_back_to_usdc() {
    let mut env = setup();
    let (user, margin) = env.user_with_usdc(1_000 * USDC);
    env.deposit(&user, 1_000 * USDC).unwrap();
    let shares = env.balance(&margin, &USD_STAR);
    let meta = env.withdraw(&user, shares).expect("redeem every USD* share");

    let usdc = env.balance(&margin, &PERENA_USDC);
    assert_eq!(env.balance(&margin, &USD_STAR), 0);
    assert!(usdc < 1_000 * USDC && usdc > 999 * USDC, "USDC back after Perena's fees: {usdc}");
    let executed: MarginExecuted = cpi_event(&meta);
    assert_eq!((executed.spent[0].mint, executed.spent[0].amount), (USD_STAR, shares));
    assert_eq!((executed.received[0].mint, executed.received[0].amount), (PERENA_USDC, usdc));
}

#[test]
fn a_redemption_cannot_spend_more_shares_than_it_names() {
    let mut env = setup();
    let (user, margin) = env.user_with_usdc(1_000 * USDC);
    env.deposit(&user, 1_000 * USDC).unwrap();
    let shares = env.balance(&margin, &USD_STAR);
    env.withdraw(&user, shares / 2).unwrap();
    assert_eq!(env.balance(&margin, &USD_STAR), shares - shares / 2, "exactly the named shares were burned");
    assert!(env.withdraw(&user, shares).is_err(), "more shares than the margin holds");
}
