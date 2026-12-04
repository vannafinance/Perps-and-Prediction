use crate::common::*;
use crate::env::*;
use anchor_lang::prelude::*;
use solana_signer::Signer as SvmSigner;
use vanna_credit_layer::errors::VannaError;

#[test]
fn a_borrow_is_refused_at_exactly_the_line_and_allowed_one_unit_below_it() {
    let mut env = setup_with_lenders(1_000_000 * USDC, 0);
    let (sol, usdc) = (env.sol, env.usdc);
    let (user, _) = env.user();
    env.deposit(&user, &sol, 10 * SOL).unwrap();
    // $2,000 of SOL and the borrowed USDC, both at full value: (2,000 + 8,000) = 1.25 x 8,000, a 5x position.
    let line = line_debt(2_000 * USDC);
    assert_eq!(line, 8_000 * USDC);
    assert_vanna_error(env.borrow(&user, &usdc, line), VannaError::HealthFactorTooLow);
    env.borrow(&user, &usdc, line - 1).expect("one unit under the 1.25 borrow line");
    assert_vanna_error(env.borrow(&user, &usdc, 1), VannaError::HealthFactorTooLow);
}

#[test]
fn borrowed_tokens_that_stay_in_the_margin_count_but_leaving_is_bounded_by_the_line() {
    let mut env = setup_with_lenders(1_000_000 * USDC, 0);
    let (sol, usdc) = (env.sol, env.usdc);
    let (user, margin) = env.user();
    env.deposit(&user, &sol, 10 * SOL).unwrap();
    env.borrow(&user, &usdc, 5_000 * USDC).unwrap();
    // $7,000 held against $5,000 of debt: what stays must be worth more than 1.25 x 5,000 = $6,250.
    let max_out = 5_000 * USDC + 2_000 * USDC - line_value(5_000 * USDC);
    assert_vanna_error(env.withdraw(&user, &usdc, max_out), VannaError::HealthFactorTooLow);
    assert_eq!(max_out, 750 * USDC);
    env.withdraw(&user, &usdc, max_out - 1).expect("everything above 1.25 can leave");
    assert_eq!(token_balance(&env.svm, &margin_vault_ata(&margin, &usdc)), 5_000 * USDC - (max_out - 1));
    assert_vanna_error(env.withdraw(&user, &usdc, 1_000), VannaError::HealthFactorTooLow);
    assert_vanna_error(env.withdraw(&user, &sol, 10 * SOL), VannaError::HealthFactorTooLow);
}

#[test]
fn a_margin_cannot_borrow_itself_out_of_a_loss() {
    let mut env = setup_with_lenders(1_000_000 * USDC, 0);
    let usdc = env.usdc;
    let (user, _) = env.deep_sol_borrower();
    env.set_sol_price(18_000_000_000);
    assert_vanna_error(env.borrow(&user, &usdc, 1_000 * USDC), VannaError::HealthFactorTooLow);
    assert_vanna_error(env.withdraw(&user, &env.sol.clone(), SOL), VannaError::HealthFactorTooLow);
}

#[test]
fn a_debt_free_owner_can_always_withdraw_even_with_dead_oracles() {
    let mut env = setup();
    let sol = env.sol;
    let (user, margin) = env.user();
    env.deposit(&user, &sol, 10 * SOL).unwrap();
    advance_time(&mut env.svm, 30 * 86_400);
    env.give(&user.pubkey(), &sol, 0);
    let ix = ix_user_withdraw_collateral(&user.pubkey(), &margin, &sol, 10 * SOL, 0, &[]);
    send(&mut env.svm, &user, &[ix], &[]).expect("no debt, no price needed");
    assert_eq!(token_balance(&env.svm, &margin_vault_ata(&margin, &sol)), 0);
}

#[test]
fn a_minimum_health_factor_on_a_withdrawal_is_honoured() {
    let mut env = setup();
    let sol = env.sol;
    let (user, margin) = env.sol_borrower(10 * SOL, 1_000 * USDC);
    env.give(&user.pubkey(), &sol, 0);
    let groups = health_groups(&env.svm, &user.pubkey(), &env.mints(), Some(&sol), None);
    let remaining = with_oracles(groups, &env.oracles());
    let tight = ix_user_withdraw_collateral(&user.pubkey(), &margin, &sol, SOL, 2 * WAD, &remaining);
    assert_vanna_error(send(&mut env.svm, &user, &[tight], &[]), VannaError::HealthFactorTooLow);
    let loose = ix_user_withdraw_collateral(&user.pubkey(), &margin, &sol, SOL, WAD + WAD / 2, &remaining);
    send(&mut env.svm, &user, &[loose], &[]).expect("HF 1.8 after the withdrawal");
}

#[test]
fn stale_or_wide_prices_block_borrowing_against_them_but_a_debt_free_deposit_still_works() {
    let mut env = setup();
    let (sol, usdc) = (env.sol, env.usdc);
    let (user, _) = env.user();
    env.deposit(&user, &sol, 10 * SOL).unwrap();
    let now = env.now();
    let (sol_price, usdc_price) = (env.sol_price, env.usdc_price);
    set_price(&mut env.svm, &sol_price, WSOL_FEED, WSOL_PRICE, WSOL_PRICE as u64 / 5, -8, now);
    assert!(env.borrow(&user, &usdc, 100 * USDC).is_err(), "wide collateral counts for nothing");
    set_price(&mut env.svm, &sol_price, WSOL_FEED, WSOL_PRICE, 0, -8, now);
    set_price(&mut env.svm, &usdc_price, USDC_FEED, USDC_PRICE, 0, -8, now - 3_601);
    assert_vanna_error(env.borrow(&user, &usdc, 100 * USDC), VannaError::StalePrice);
    set_price(&mut env.svm, &usdc_price, USDC_FEED, USDC_PRICE, USDC_PRICE as u64 / 5, -8, now);
    assert_vanna_error(env.borrow(&user, &usdc, 100 * USDC), VannaError::ConfidenceTooWide);
    env.deposit(&user, &sol, SOL).expect("deposits need no price");
}

#[test]
fn borrowing_a_token_off_the_allowed_list_adds_debt_without_adding_collateral() {
    let mut env = setup_with_lenders(1_000_000 * USDC, 0);
    let (usdc, sol) = (env.usdc, env.sol);
    let (user, _) = env.user();
    env.deposit(&user, &sol, 10 * SOL).unwrap();
    let a = env.admin.pubkey();
    env.admin_send(&[ix_admin_set_token_allowed(&a, &usdc, false)]).unwrap();
    // The borrowed USDC is no collateral now: $2,000 of SOL alone must stay above 1.25 x debt, under 1,600.
    let line = (2_000 * USDC * borrow_weight_bps()).div_ceil(u64::from(BORROW_LINE_BPS));
    assert_eq!(line, 1_600_000_000);
    assert_vanna_error(env.borrow(&user, &usdc, line), VannaError::HealthFactorTooLow);
    env.borrow(&user, &usdc, line - 1).expect("2,000 / 1.25 against the SOL alone");
}

#[test]
fn collateral_above_its_cap_does_not_count_for_borrowing() {
    let mut env = setup_with_lenders(1_000_000 * USDC, 0);
    let (usdc, sol) = (env.usdc, env.sol);
    let (user, _) = env.user();
    env.deposit(&user, &sol, 10 * SOL).unwrap();
    let a = env.admin.pubkey();
    env.admin_send(&[ix_admin_update_asset_config(&a, &sol, 5 * SOL, true)]).unwrap();
    let line = line_debt(1_000 * USDC);
    assert_eq!(line, 4_000 * USDC);
    assert_vanna_error(env.borrow(&user, &usdc, line), VannaError::HealthFactorTooLow);
    env.borrow(&user, &usdc, line - 1).expect("only 5 of the 10 SOL count: 1,000 / 0.25");
}

#[test]
fn the_borrowed_amount_is_valued_in_the_check_so_a_cheap_debt_cannot_be_underpriced() {
    let mut env = setup();
    let (sol, usdc) = (env.sol, env.usdc);
    let (user, _) = env.user();
    env.deposit(&user, &usdc, 100 * USDC).unwrap();
    // $100 of USDC is half a SOL: (100 + 400) = 1.25 x 400, so $400 of SOL (2 SOL) is the line.
    let line = line_debt(SOL / 2);
    assert_eq!(line, 2 * SOL);
    assert_vanna_error(env.borrow(&user, &sol, line), VannaError::HealthFactorTooLow);
    env.borrow(&user, &sol, line - SOL / 10).expect("$100 of equity backs $380 of SOL: HF 480 / 380 = 1.263");
}

/// A price feed only the dust below reads.
const DUST_FEED: [u8; 32] = [9u8; 32];

/// Prints `feed` fresh at `price`, with a confidence interval of `conf` (the registered bound is 10%).
fn print(env: &mut Env, feed: [u8; 32], price: i64, conf: u64) {
    let now = env.now();
    set_price(&mut env.svm, &pyth_account(&feed), feed, price, conf, -8, now);
}

#[test]
fn a_dust_holding_with_too_wide_a_price_cannot_block_a_close_out() {
    let mut env = setup();
    let dust = env.add_collateral_token(DUST_FEED, USDC_PRICE, 6);
    let (user, _) = env.deep_sol_borrower();
    env.deposit(&user, &dust, 1).expect("one base unit joins the margin's tokens");
    // SOL at $180: 1,800 / 1,700 = 1.06, under the 1.1 line. The dust's print is fresh but 50% wide.
    env.set_sol_price(18_000_000_000);
    print(&mut env, DUST_FEED, USDC_PRICE, USDC_PRICE as u64 / 2);

    let (liquidator, _, sol_ata) = env.liquidator(5_000 * USDC);
    env.give(&liquidator.pubkey(), &dust, 0);
    let meta =
        env.close_out(&liquidator, &user.pubkey()).expect("an untrusted price on a token worth almost nothing does not block");
    let liquidated: vanna_credit_layer::events::Liquidated = cpi_event(&meta);
    assert_eq!(liquidated.collateral_value, 1_800 * USD + USD / 1_000_000, "the SOL, and the dust at its fresh price");
    assert_eq!(token_balance(&env.svm, &sol_ata), 10 * SOL, "every SOL");
    assert_eq!(fetch_margin(&env.svm, &user.pubkey()).debt_count, 0);
}

#[test]
fn a_dust_debt_with_too_wide_a_price_cannot_block_a_close_out() {
    let mut env = setup();
    let token = env.add_collateral_token(DUST_FEED, USDC_PRICE, 6);
    let (usdc, sol) = (env.usdc, env.sol);
    let (user, _) = env.user();
    env.deposit(&user, &token, 2_000 * USDC).unwrap();
    env.borrow(&user, &usdc, 1_500 * USDC).unwrap();
    env.withdraw(&user, &usdc, 1_500 * USDC).unwrap();
    // A second debt of one SOL unit, taken out again, so only the debt reads SOL's price.
    env.borrow(&user, &sol, 1).unwrap();
    env.withdraw(&user, &sol, 1).unwrap();
    // The token at $0.80: 1,600 / 1,500 = 1.07, under the 1.1 line. SOL's print is fresh but 20% wide.
    env.extra[0].price = 80_000_000;
    env.set_sol_price(SOL_AT_200);
    print(&mut env, WSOL_FEED, SOL_AT_200, SOL_AT_200 as u64 / 5);

    let (liquidator, _, _) = env.liquidator(5_000 * USDC);
    env.give(&liquidator.pubkey(), &sol, 10);
    env.give(&liquidator.pubkey(), &token, 0);
    env.close_out(&liquidator, &user.pubkey()).expect("an untrusted price on a debt worth almost nothing does not block");
    assert_eq!(fetch_margin(&env.svm, &user.pubkey()).debt_count, 0);
}

#[test]
fn a_wide_price_on_most_of_the_collateral_still_blocks_a_close_out() {
    let mut env = setup();
    let (user, _) = env.deep_sol_borrower();
    env.set_sol_price(18_000_000_000);
    print(&mut env, WSOL_FEED, 18_000_000_000, 18_000_000_000 / 2);
    let (liquidator, _, _) = env.liquidator(5_000 * USDC);
    assert_vanna_error(env.close_out(&liquidator, &user.pubkey()), VannaError::ConfidenceTooWide);
}

#[test]
fn a_wide_price_on_most_of_the_debt_still_blocks_a_close_out() {
    let mut env = setup();
    let token = env.add_collateral_token(DUST_FEED, USDC_PRICE, 6);
    let sol = env.sol;
    let (user, _) = env.user();
    env.deposit(&user, &token, 3_000 * USDC).unwrap();
    env.borrow(&user, &sol, 10 * SOL).unwrap();
    env.withdraw(&user, &sol, 10 * SOL).unwrap();
    // The token at $0.70: 2,100 / 2,000 = 1.05, under the line, but the whole debt's print is 20% wide.
    env.extra[0].price = 70_000_000;
    env.set_sol_price(SOL_AT_200);
    print(&mut env, WSOL_FEED, SOL_AT_200, SOL_AT_200 as u64 / 5);
    let (liquidator, _, _) = env.liquidator(0);
    env.give(&liquidator.pubkey(), &sol, 20 * SOL);
    env.give(&liquidator.pubkey(), &token, 0);
    assert_vanna_error(env.close_out(&liquidator, &user.pubkey()), VannaError::ConfidenceTooWide);
}

/// A margin a close-out could take accepts a new token only when it lifts the margin over the liquidation line: a
/// dust deposit cannot change the list a liquidator names, while a rescue, and a top-up of a held token, go in.
#[test]
fn a_new_token_joins_a_margin_under_the_line_only_as_a_rescue() {
    let mut env = setup();
    let token = env.add_collateral_token(DUST_FEED, USDC_PRICE, 6);
    let (user, margin) = env.deep_sol_borrower();
    let (sol, u) = (env.sol, user.pubkey());
    // SOL at $180: 1,800 / 1,700 = 1.06, a margin a close-out could take.
    env.set_sol_price(18_000_000_000);
    assert_vanna_error(env.deposit(&user, &token, 1), VannaError::HealthFactorTooLow);
    env.give(&u, &sol, 1);
    let top_up = ix_user_deposit_collateral(&u, &margin, &sol, 1);
    send(&mut env.svm, &user, &[top_up], &[]).expect("a held token tops up with no check and no accounts");
    env.deposit(&user, &token, 100 * USDC).expect("1,900 / 1,700 = 1.12: a rescue");
    let index = fetch_asset_config(&env.svm, &token).asset_index;
    assert!(fetch_margin(&env.svm, &u).held_tokens().holds(index));
}

/// A repayment that empties a held vault leaves the list a close-out names as it was while the margin still owes, so
/// a list a liquidator built before the repayment still closes the margin out.
#[test]
fn a_repayment_cannot_change_the_list_a_close_out_names() {
    let mut env = setup();
    let (sol, usdc) = (env.sol, env.usdc);
    let (user, _) = env.user();
    env.deposit(&user, &sol, 10 * SOL).unwrap();
    env.set_sol_price(22_000_000_000);
    env.borrow(&user, &usdc, 1_700 * USDC).unwrap();
    env.withdraw(&user, &usdc, 1_600 * USDC).expect("100 USDC stays: SOL and USDC are held");
    // SOL at $175: (1,750 + 100) / 1,700 = 1.09, under the line.
    env.set_sol_price(17_500_000_000);
    let (liquidator, _, _) = env.liquidator(5_000 * USDC);
    let ixs = close_out_ixs(&env.svm, &liquidator.pubkey(), &user.pubkey(), &env.mints(), &env.oracles());

    env.repay(&user, &usdc, 100 * USDC, false).expect("the owner empties its USDC vault into the debt");
    let index = fetch_asset_config(&env.svm, &usdc).asset_index;
    assert!(fetch_margin(&env.svm, &user.pubkey()).held_tokens().holds(index), "still owing, USDC stays held");
    send(&mut env.svm, &liquidator, &ixs, &[]).expect("the list built before the repayment still fits");
    assert_eq!(fetch_margin(&env.svm, &user.pubkey()).debt_count, 0);
}
