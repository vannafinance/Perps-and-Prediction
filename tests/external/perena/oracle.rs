use crate::common::kamino::{set_token_balance, KLEND};
use crate::common::perena::*;
use crate::common::*;
use crate::env::*;
use anchor_lang::prelude::*;
use solana_signer::Signer as SvmSigner;
use vanna_credit_layer::constants::WAD;
use vanna_credit_layer::errors::VannaError;
use vanna_credit_layer::events::{DebtRepaid, Liquidated};
use vanna_oracle::OracleError;

#[test]
fn each_share_is_priced_only_from_its_own_perena_account() {
    let mut env = setup();
    let a = env.admin.pubkey();
    let admin = env.admin.insecure_clone();
    let mut set =
        |mint: &Pubkey, config: OracleConfig| send(&mut env.svm, &admin, &[ix_set_price_source_as(&a, mint, SourceKind::Perena, config, &[])], &[]);

    assert_custom_error(set(&USD_STAR, perena_oracle(&PERENA_TRANCHE_STATE)), OracleError::InvalidPerenaAccount.into());
    assert_custom_error(set(&USD_STAR_JUNIOR, perena_oracle(&PERENA_VAULT)), OracleError::InvalidPerenaAccount.into());
    let wrong_program = OracleConfig { receipt_program: KLEND, ..perena_oracle(&PERENA_VAULT) };
    assert_custom_error(set(&USD_STAR, wrong_program), OracleError::InvalidPerenaAccount.into());
    let with_pyth = OracleConfig { pyth_price: pyth_account(&USDC_FEED), ..perena_oracle(&PERENA_VAULT) };
    assert_custom_error(set(&USD_STAR, with_pyth), OracleError::InvalidOracleConfig.into());
    let no_age = OracleConfig { max_age_secs: 0, ..perena_oracle(&PERENA_VAULT) };
    assert_custom_error(set(&USD_STAR, no_age), OracleError::InvalidOracleConfig.into());
    set(&USD_STAR, perena_oracle(&PERENA_VAULT)).expect("USD* from its vault");
    set(&USD_STAR_JUNIOR, perena_oracle(&PERENA_TRANCHE_STATE)).expect("Junior from the tranche state");
}

fn liquidator(env: &mut Env, usdc: u64) -> solana_keypair::Keypair {
    let liquidator = funded_keypair(&mut env.svm);
    let l = liquidator.pubkey();
    set_token_balance(&mut env.svm, &l, &PERENA_USDC, usdc);
    set_token_balance(&mut env.svm, &l, &USD_STAR, 0);
    set_token_balance(&mut env.svm, &l, &USD_STAR_JUNIOR, 0);
    liquidator
}

fn liquidate(env: &mut Env, liquidator: &solana_keypair::Keypair, user: &solana_keypair::Keypair) -> litesvm::types::TransactionResult {
    let ixs = close_out_ixs(&env.svm, &liquidator.pubkey(), &user.pubkey(), &env.mints(), &env.oracles());
    send(&mut env.svm, liquidator, &ixs, &[])
}

#[test]
fn a_stale_share_price_counts_for_nothing_and_holds_a_close_out_while_it_is_material() {
    let mut env = setup();
    let (user, margin) = env.user_with_usdc(1_000 * USDC);
    env.deposit(&user, 1_000 * USDC).unwrap();
    env.borrow(&user, 500 * USDC).unwrap();

    advance_time(&mut env.svm, 3_601);
    let now = env.svm.get_sysvar::<Clock>().unix_timestamp;
    set_pyth(&mut env.svm, USDC_FEED, USDC_PRICE, -8, now);
    assert_vanna_error(env.borrow(&user, 100 * USDC), VannaError::StalePrice);
    let l = liquidator(&mut env, 1_000 * USDC);
    // A stale USD* worth about $1,000 beside $500 of USDC: too much of the margin to value without it.
    assert_vanna_error(liquidate(&mut env, &l, &user), VannaError::StalePrice);

    // Once the stale shares are a small part of the margin (under 5%), the close-out goes ahead and takes them too.
    let price = perena_share_price(&env.svm, &USD_STAR);
    set_perena_share_price(&mut env.svm, &USD_STAR, price / 40, now - 3_601);
    let shares = env.balance(&margin, &USD_STAR);
    liquidate(&mut env, &l, &user).expect("a small stale share does not hold the close-out");
    assert_eq!(token_balance(&env.svm, &get_associated_token_address(&l.pubkey(), &USD_STAR)), shares);
    assert_eq!((env.balance(&margin, &USD_STAR), env.balance(&margin, &PERENA_USDC)), (0, 0));
    assert_eq!(fetch_margin(&env.svm, &user.pubkey()).debt_count, 0);
}

#[test]
fn a_falling_share_price_lets_a_liquidator_take_the_shares_and_the_usdc_and_repay_the_whole_debt() {
    let mut env = setup();
    let (user, margin) = env.user_with_usdc(1_000 * USDC);
    let u = user.pubkey();
    env.deposit(&user, 1_000 * USDC).unwrap();
    env.borrow(&user, 2_000 * USDC).unwrap();
    let groups = with_oracles(health_groups(&env.svm, &u, &env.mints(), Some(&PERENA_USDC), None), &env.oracles());
    let take = ix_user_withdraw_collateral(&u, &margin, &PERENA_USDC, 400 * USDC, 0, &groups);
    send(&mut env.svm, &user, &[compute_budget(), take], &[]).expect("HF about 2,600 / 2,000 = 1.3");
    let shares = env.balance(&margin, &USD_STAR);

    let fallen = perena_share_price(&env.svm, &USD_STAR) / 25;
    set_perena_share_price(&mut env.svm, &USD_STAR, fallen, PERENA_UNIX_TIMESTAMP);
    let l = liquidator(&mut env, 3_000 * USDC);
    let meta = liquidate(&mut env, &l, &user).expect("close out a margin whose USD* fell");
    let liquidated: Liquidated = cpi_event(&meta);
    let expected = health_of(&[usd(&USD_STAR, shares, fallen), usd(&PERENA_USDC, 1_600 * USDC, 0)], &[usdc_debt(2_000 * USDC)]);
    assert_eq!(liquidated.health_factor_wad, expected);
    assert!(expected < WAD && liquidated.collateral_value < liquidated.debt_value, "insolvent, and still repaid in full");
    let star_account = get_associated_token_address(&l.pubkey(), &USD_STAR);
    assert_eq!(token_balance(&env.svm, &star_account), shares, "every USD* share");
    assert_eq!((env.balance(&margin, &USD_STAR), env.balance(&margin, &PERENA_USDC)), (0, 0));
    let repaid: DebtRepaid = cpi_event(&meta);
    let usdc_now = token_balance(&env.svm, &get_associated_token_address(&l.pubkey(), &PERENA_USDC));
    assert_eq!(usdc_now, 3_000 * USDC + 1_600 * USDC - repaid.assets, "the margin's USDC came to the liquidator, the repayment left it");
    assert!(repaid.assets >= 2_000 * USDC, "the whole debt");
    assert_eq!(fetch_margin(&env.svm, &user.pubkey()).debt_count, 0);
    assert_eq!(fetch_reserve(&env.svm, &PERENA_USDC).total_borrow_assets, 0);
}

#[test]
fn a_usdc_price_off_its_average_blocks_new_debt_and_counts_the_debt_at_the_average() {
    let mut env = setup();
    let (user, margin) = env.user_with_usdc(1_000 * USDC);
    env.deposit(&user, 800 * USDC).unwrap();
    env.borrow(&user, 400 * USDC).unwrap();
    let (a, admin) = (env.admin.pubkey(), env.admin.insecure_clone());
    let twap_checked = OracleConfig { max_twap_divergence_bps: 100, ..pyth_oracle(&USDC_FEED, 3_600, 1_000) };
    send(&mut env.svm, &admin, &[ix_set_price_source(&a, &PERENA_USDC, twap_checked, &[])], &[]).unwrap();
    let now = env.svm.get_sysvar::<Clock>().unix_timestamp;
    let usdc_price = env.usdc_price;

    set_price(&mut env.svm, &usdc_price, USDC_FEED, USDC_PRICE, USDC_PRICE as u64 / 5, -8, now);
    assert_vanna_error(env.borrow(&user, 10 * USDC), VannaError::ConfidenceTooWide);
    assert_vanna_error(env.deposit(&user, 100 * USDC), VannaError::ConfidenceTooWide);

    set_price_with_ema(&mut env.svm, &usdc_price, USDC_FEED, USDC_PRICE * 97 / 100, USDC_PRICE, 0, -8, now);
    assert_vanna_error(env.borrow(&user, 10 * USDC), VannaError::PriceTooDivergentFromTwap);
    env.deposit(&user, 100 * USDC).expect("the owner still moves money, with the debt at its average");

    set_price_with_ema(&mut env.svm, &usdc_price, USDC_FEED, USDC_PRICE / 2, USDC_PRICE, 0, -8, now);
    let shares = env.balance(&margin, &USD_STAR);
    assert_vanna_error(env.withdraw(&user, shares * 2 / 3), VannaError::PriceTooDivergentFromTwap);
    env.withdraw(&user, shares / 3).expect("a half-price spot does not halve the debt");
}
