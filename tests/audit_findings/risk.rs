//! Health is the value of everything a margin holds over the value of everything it owes, with no per-asset ltv or
//! threshold. Two lines apply to it: borrowing, withdrawing and `margin_execute` need it above the borrow line (1.25,
//! so a position is at most 5x its collateral), and liquidation needs it at or under the liquidation line (1.1).
//! Finding R-02 asked for that gap; R-01 (per-asset lines) was declined. Both lines are set at `initialize_protocol`
//! and moved by the admin (`ConfigUpdate::HealthLine`, `ConfigUpdate::BorrowLine`, 1.05 to 2.0, the liquidation line
//! always under the borrow line), with no program upgrade.
use crate::common::*;
use crate::env::*;
use solana_signer::Signer as SvmSigner;
use vanna_credit_layer::constants::{MAX_HEALTH_LINE_BPS, MIN_HEALTH_LINE_BPS};
use vanna_credit_layer::errors::VannaError;
use vanna_credit_layer::events::ConfigUpdated;
use vanna_credit_layer::state::protocol_config::ConfigUpdate;

fn liquidate_usdc(env: &mut Env, user: &solana_keypair::Keypair) -> litesvm::types::TransactionResult {
    let (liquidator, _, _) = env.liquidator(30_000 * USDC);
    env.close_out(&liquidator, &user.pubkey())
}

fn set_line(env: &mut Env, bps: u16) -> litesvm::types::TransactionResult {
    let a = env.admin.pubkey();
    env.admin_send(&[ix_admin_set_health_line(&a, bps)])
}

fn set_borrow_line(env: &mut Env, bps: u16) -> litesvm::types::TransactionResult {
    let a = env.admin.pubkey();
    env.admin_send(&[ix_admin_set_borrow_line(&a, bps)])
}

#[test]
fn an_assets_ltv_setting_does_not_change_health() {
    let mut env = setup_with_lenders(1_000_000 * USDC, 0);
    let (a, sol, usdc) = (env.admin.pubkey(), env.sol, env.usdc);
    env.admin_send(&[ix_admin_update_asset_config(&a, &sol, UNCAPPED, true)]).unwrap();
    let (user, _) = env.user();
    env.deposit(&user, &sol, 10 * SOL).unwrap();
    env.borrow(&user, &usdc, 1_500 * USDC).unwrap();
    // $2,000 of SOL over $1,500 of debt is 1.33 > 1.25: the 70% ltv setting plays no part.
    env.withdraw(&user, &usdc, 1_500 * USDC).expect("the loan leaves: SOL at its full value backs it");
}

#[test]
fn every_asset_has_the_same_line_whatever_its_settings() {
    let mut env = setup_with_lenders(1_000_000 * USDC, 0);
    let (a, sol, usdc) = (env.admin.pubkey(), env.sol, env.usdc);
    let (stable, _) = env.user();
    env.deposit(&stable, &usdc, 2_000 * USDC).unwrap();
    let (volatile, _) = env.user();
    env.deposit(&volatile, &sol, 10 * SOL).unwrap();
    env.admin_send(&[ix_admin_update_asset_config(&a, &sol, UNCAPPED, true)]).unwrap();
    // $2,000 of either backs a borrow D that stays in the margin while (2,000 + D) / D > 1.25: D under 8,000.
    env.borrow(&stable, &usdc, 7_900 * USDC).expect("on $2,000 of USDC");
    env.borrow(&volatile, &usdc, 7_900 * USDC).expect("on $2,000 of SOL with ltv 1,000: the same line");
}

#[test]
fn a_maximum_borrow_is_five_times_the_collateral_and_far_from_liquidation() {
    let mut env = setup_with_lenders(1_000_000 * USDC, 0);
    let (sol, usdc) = (env.sol, env.usdc);
    let (user, _) = env.user();
    env.deposit(&user, &sol, 10 * SOL).unwrap();
    // (2,000 + D) / D > 1.25 puts the borrow line at D = 8,000: a $10,000 position on $2,000, 5x.
    let line = 8_000 * USDC;
    assert_vanna_error(env.borrow(&user, &usdc, line), VannaError::HealthFactorTooLow);
    env.borrow(&user, &usdc, line - 1).expect("one unit under the borrow line");
    // At 1.25 it is well above the 1.1 liquidation line: interest alone does not make it liquidatable.
    env.age(60, SOL_AT_200);
    assert_vanna_error(liquidate_usdc(&mut env, &user), VannaError::PositionHealthy);
    assert_vanna_error(env.borrow(&user, &usdc, USDC), VannaError::HealthFactorTooLow);
}

#[test]
fn a_margin_between_the_lines_cannot_add_risk_and_cannot_be_liquidated() {
    let mut env = setup_with_lenders(1_000_000 * USDC, 0);
    let (sol, usdc) = (env.sol, env.usdc);
    let (user, margin) = env.user();
    env.deposit(&user, &sol, 10 * SOL).unwrap();
    // (2,000 + 7,000) / 7,000 = 1.286 at $200.
    env.borrow(&user, &usdc, 7_000 * USDC).unwrap();
    // SOL at $150: (1,500 + 7,000) / 7,000 = 1.214, under 1.25 and above 1.1.
    env.set_sol_price(15_000_000_000);
    assert_vanna_error(env.borrow(&user, &usdc, USDC), VannaError::HealthFactorTooLow);
    assert_vanna_error(env.withdraw(&user, &usdc, USDC), VannaError::HealthFactorTooLow);
    assert_vanna_error(liquidate_usdc(&mut env, &user), VannaError::PositionHealthy);
    // Repaying is always allowed and brings it back above the borrow line.
    env.repay(&user, &usdc, 3_000 * USDC, false).expect("repaying needs no health check");
    env.borrow(&user, &usdc, USDC).expect("(1,500 + 4,001) / 4,001 = 1.375 > 1.25");
    // SOL at $60: (600 + 4,001) / 4,001 = 1.15, still above 1.1; at $35, 1.087: liquidatable.
    env.set_sol_price(6_000_000_000);
    assert_vanna_error(liquidate_usdc(&mut env, &user), VannaError::PositionHealthy);
    env.set_sol_price(3_500_000_000);
    liquidate_usdc(&mut env, &user).expect("1.087 is at or under the 1.1 liquidation line");
    assert_eq!(env.debt(&margin, &usdc), 0);
}

#[test]
fn a_new_protocol_starts_at_the_lines_its_deploy_config_gives() {
    let env = setup_with_lenders(1_000_000 * USDC, 0);
    let config = fetch_protocol_config(&env.svm);
    assert_eq!(config.health_line_bps, LIQUIDATION_LINE_BPS, "set by initialize_protocol, from the deploy config");
    assert_eq!(config.health_line_wad(), 1_100_000_000_000_000_000);
    assert_eq!(config.borrow_line_bps, BORROW_LINE_BPS, "set by initialize_protocol, from the deploy config");
    assert_eq!(config.borrow_line_wad(), 1_250_000_000_000_000_000);
}

#[test]
fn only_the_admin_moves_the_liquidation_line_and_only_under_the_borrow_line() {
    let mut env = setup_with_lenders(1_000_000 * USDC, 0);
    let (stranger, _) = env.user();
    let ix = ix_admin_set_health_line(&stranger.pubkey(), 10_800);
    assert_vanna_error(send(&mut env.svm, &stranger, &[ix], &[]), VannaError::Unauthorized);
    for bad in [0, 10_000, MIN_HEALTH_LINE_BPS - 1, BORROW_LINE_BPS, BORROW_LINE_BPS + 1, MAX_HEALTH_LINE_BPS + 1, u16::MAX] {
        assert_vanna_error(set_line(&mut env, bad), VannaError::InvalidHealthLine);
    }
    assert_eq!(fetch_protocol_config(&env.svm).health_line_bps, LIQUIDATION_LINE_BPS, "refusals change nothing");

    let meta = set_line(&mut env, MIN_HEALTH_LINE_BPS).expect("1.05 is the lowest");
    let set = event::<ConfigUpdated>(&meta.logs);
    assert_eq!(set.update, ConfigUpdate::HealthLine { bps: MIN_HEALTH_LINE_BPS });
    let meta = set_line(&mut env, BORROW_LINE_BPS - 1).expect("one bp under the borrow line");
    let set = event::<ConfigUpdated>(&meta.logs);
    assert_eq!(set.update, ConfigUpdate::HealthLine { bps: BORROW_LINE_BPS - 1 });
    assert_eq!(fetch_protocol_config(&env.svm).health_line_bps, BORROW_LINE_BPS - 1);
}

#[test]
fn only_the_admin_moves_the_borrow_line_and_only_above_the_liquidation_line() {
    let mut env = setup_with_lenders(1_000_000 * USDC, 0);
    let (stranger, _) = env.user();
    let ix = ix_admin_set_borrow_line(&stranger.pubkey(), 13_000);
    assert_vanna_error(send(&mut env.svm, &stranger, &[ix], &[]), VannaError::Unauthorized);
    for bad in [0, 10_000, MIN_HEALTH_LINE_BPS - 1, LIQUIDATION_LINE_BPS - 1, LIQUIDATION_LINE_BPS, MAX_HEALTH_LINE_BPS + 1, u16::MAX] {
        assert_vanna_error(set_borrow_line(&mut env, bad), VannaError::InvalidHealthLine);
    }
    assert_eq!(fetch_protocol_config(&env.svm).borrow_line_bps, BORROW_LINE_BPS, "refusals change nothing");

    let meta = set_borrow_line(&mut env, MAX_HEALTH_LINE_BPS).expect("2.0 is the highest");
    let set = event::<ConfigUpdated>(&meta.logs);
    assert_eq!(set.update, ConfigUpdate::BorrowLine { bps: MAX_HEALTH_LINE_BPS });
    set_line(&mut env, 15_000).expect("the liquidation line may now go up to 2.0 less a bp");
    assert_vanna_error(set_borrow_line(&mut env, 15_000), VannaError::InvalidHealthLine);
    set_borrow_line(&mut env, 15_001).expect("one bp above the liquidation line");
    assert_eq!(fetch_protocol_config(&env.svm).borrow_line_bps, 15_001);
}

#[test]
fn raising_the_liquidation_line_makes_a_margin_under_it_liquidatable_at_once() {
    let mut env = setup_with_lenders(1_000_000 * USDC, 0);
    let (sol, usdc) = (env.sol, env.usdc);
    let (user, margin) = env.user();
    env.deposit(&user, &sol, 10 * SOL).unwrap();
    env.borrow(&user, &usdc, 7_000 * USDC).unwrap();
    // SOL at $150: 1.214, between the lines.
    env.set_sol_price(15_000_000_000);
    assert_vanna_error(liquidate_usdc(&mut env, &user), VannaError::PositionHealthy);
    set_line(&mut env, 12_400).unwrap();
    let debt_before = env.debt(&margin, &usdc);
    liquidate_usdc(&mut env, &user).expect("1.214 is at or under the new 1.24 line");
    assert!(env.debt(&margin, &usdc) < debt_before);
}

#[test]
fn lowering_the_borrow_line_lets_the_same_collateral_borrow_more() {
    let mut env = setup_with_lenders(1_000_000 * USDC, 0);
    let (sol, usdc) = (env.sol, env.usdc);
    let (user, _) = env.user();
    env.deposit(&user, &sol, 10 * SOL).unwrap();
    assert_vanna_error(env.borrow(&user, &usdc, 9_000 * USDC), VannaError::HealthFactorTooLow);
    set_borrow_line(&mut env, 12_000).unwrap();
    // At 1.2, $2,000 backs a borrow that stays in the margin up to 10,000: a 6x position.
    env.borrow(&user, &usdc, 9_000 * USDC).expect("(2,000 + 9,000) / 9,000 = 1.222 > 1.2");
    assert_vanna_error(env.borrow(&user, &usdc, 1_500 * USDC), VannaError::HealthFactorTooLow);
}
