use crate::common::*;
use crate::env::*;
use anchor_lang::prelude::*;
use solana_signer::Signer as SvmSigner;
use vanna_credit_layer::errors::VannaError;

fn stale_then_dust(junior: bool) {
    let mut env = setup();
    let (user, _) = env.user_with_usdc(1_000 * USDC);
    match junior {
        true => env.junior_deposit(&user, 900 * USDC).unwrap(),
        false => env.deposit(&user, 900 * USDC).unwrap(),
    };
    env.borrow(&user, 300 * USDC).unwrap();

    advance_time(&mut env.svm, 3_601);
    let now = env.svm.get_sysvar::<Clock>().unix_timestamp;
    set_pyth(&mut env.svm, USDC_FEED, USDC_PRICE, -8, now);
    assert_vanna_error(env.borrow(&user, 3_000 * USDC), VannaError::StalePrice);

    match junior {
        true => env.junior_deposit(&user, 10).expect("a ten-unit deposit"),
        false => env.deposit(&user, 10).expect("a ten-unit deposit"),
    };
    let res = env.borrow(&user, 1_000 * USDC);
    let name = if junior { "Junior" } else { "USD*" };
    assert!(
        res.is_err(),
        "O-03 ({name}): a share price an hour past its limit was refused, then a 10-base-unit deposit reset Perena's timestamp without any new valuation, and the same stale price backed a new $1,000 borrow"
    );
    let _ = user.pubkey();
}

#[test]
fn o03_a_dust_deposit_cannot_make_a_stale_usd_star_price_fresh() {
    stale_then_dust(false);
}

#[test]
fn o03_a_dust_deposit_cannot_make_a_stale_junior_price_fresh() {
    stale_then_dust(true);
}
