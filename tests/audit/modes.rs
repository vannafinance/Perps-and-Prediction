use crate::common::*;
use crate::env::*;
use anchor_lang::prelude::*;
use litesvm::types::TransactionResult;
use solana_keypair::Keypair;
use solana_signer::Signer as SvmSigner;
use vanna_credit_layer::errors::VannaError;

struct World {
    env: Env,
    lender: Keypair,
    healthy: Keypair,
    unhealthy: Keypair,
    empty: Keypair,
    liquidator: Keypair,
    usdc_ata: Pubkey,
    sol_ata: Pubkey,
}

fn world() -> World {
    let mut env = setup();
    let usdc = env.usdc;
    let lender = env.lender(&usdc, 10_000 * USDC);
    let (healthy, _) = env.sol_borrower(10 * SOL, 500 * USDC);
    let healthy_margin = margin_pda(&healthy.pubkey()).0;
    env.give(&healthy.pubkey(), &usdc, 100 * USDC);
    let u = healthy.pubkey();
    let to_vault = spl_token_interface::instruction::transfer(&spl_token_interface::ID, &get_associated_token_address(&u, &usdc), &margin_vault_ata(&healthy_margin, &usdc), &u, &[], 100 * USDC).unwrap();
    send(&mut env.svm, &healthy, &[to_vault], &[]).unwrap();
    let (unhealthy, _) = env.deep_sol_borrower();
    let (empty, _) = env.user();
    env.set_sol_price(16_000_000_000);
    let (liquidator, usdc_ata, sol_ata) = env.liquidator(50_000 * USDC);
    World { env, lender, healthy, unhealthy, empty, liquidator, usdc_ata, sol_ata }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Act {
    Supply,
    Redeem,
    Deposit,
    DepositOwed,
    Withdraw,
    Borrow,
    Repay,
    Liquidate,
    Close,
    Refresh,
    CollectFees,
}

const ACTS: [Act; 11] = [Act::Supply, Act::Redeem, Act::Deposit, Act::DepositOwed, Act::Withdraw, Act::Borrow, Act::Repay, Act::Liquidate, Act::Close, Act::Refresh, Act::CollectFees];

fn attempt(w: &mut World, act: Act) -> TransactionResult {
    let (usdc, sol) = (w.env.usdc, w.env.sol);
    match act {
        Act::Supply => {
            let l = w.lender.insecure_clone();
            w.env.give(&l.pubkey(), &usdc, USDC);
            send(&mut w.env.svm, &l, &[ix_lender_supply(&l.pubkey(), &usdc, USDC, 1)], &[])
        }
        Act::Redeem => {
            let l = w.lender.insecure_clone();
            send(&mut w.env.svm, &l, &[ix_lender_redeem(&l.pubkey(), &usdc, USDC, 1)], &[])
        }
        Act::Deposit => {
            let h = w.healthy.insecure_clone();
            w.env.deposit(&h, &sol, SOL)
        }
        Act::DepositOwed => {
            let h = w.healthy.insecure_clone();
            w.env.deposit(&h, &usdc, USDC)
        }
        Act::Withdraw => {
            let h = w.healthy.insecure_clone();
            w.env.withdraw(&h, &sol, 1_000)
        }
        Act::Borrow => {
            let h = w.healthy.insecure_clone();
            w.env.borrow(&h, &usdc, USDC)
        }
        Act::Repay => {
            let h = w.healthy.insecure_clone();
            w.env.repay(&h, &usdc, USDC, false)
        }
        Act::Liquidate => {
            let (l, u) = (w.liquidator.insecure_clone(), w.unhealthy.pubkey());
            w.env.close_out(&l, &u)
        }
        Act::Close => {
            let e = w.empty.insecure_clone();
            send(&mut w.env.svm, &e, &[ix_user_close_margin(&e.pubkey(), &margin_pda(&e.pubkey()).0)], &[])
        }
        Act::Refresh => {
            let l = w.lender.insecure_clone();
            send(&mut w.env.svm, &l, &[ix_public_refresh_reserve(&usdc)], &[])
        }
        Act::CollectFees => {
            let a = w.env.admin.pubkey();
            let treasury = w.env.treasury.pubkey();
            w.env.give(&treasury, &usdc, 0);
            advance_time(&mut w.env.svm, 86_400);
            w.env.set_sol_price(16_000_000_000);
            w.env.admin_send(&[ix_admin_collect_protocol_fees(&a, &usdc, &treasury, 1)])
        }
    }
}

fn paused(res: &TransactionResult, code: VannaError) -> bool {
    let failure = match res {
        Ok(_) => return false,
        Err(failure) => format!("{:?}", failure.err),
    };
    failure.contains(&format!("Custom({})", anchor_lang::error::ERROR_CODE_OFFSET + code as u32))
}

#[test]
fn every_action_follows_the_operating_mode_table() {
    let base = world();
    let allowed = |mode: u8, act: Act| -> bool {
        match (mode, act) {
            // Never mode-checked, or open in every mode so a debt can always be paid back.
            (_, Act::Repay | Act::DepositOwed | Act::Close | Act::Refresh | Act::CollectFees) => true,
            (0, _) => true,
            (1, Act::Borrow) => false,
            (1, _) => true,
            // The pause: only withdrawing and redeeming besides repaying.
            (2, Act::Withdraw | Act::Redeem) => true,
            (2, _) => false,
            (3, _) => false,
            _ => unreachable!(),
        }
    };
    for mode in 0..=3u8 {
        for act in ACTS {
            let mut w = World {
                env: Env {
                    svm: base.env.svm.clone(),
                    admin: base.env.admin.insecure_clone(),
                    treasury: base.env.treasury.insecure_clone(),
                    usdc: base.env.usdc,
                    sol: base.env.sol,
                    usdc_price: base.env.usdc_price,
                    sol_price: base.env.sol_price,
                    extra: base.env.extra.iter().map(|extra| Extra { mint: extra.mint, feed: extra.feed, price: extra.price }).collect(),
                },
                lender: base.lender.insecure_clone(),
                healthy: base.healthy.insecure_clone(),
                unhealthy: base.unhealthy.insecure_clone(),
                empty: base.empty.insecure_clone(),
                liquidator: base.liquidator.insecure_clone(),
                usdc_ata: base.usdc_ata,
                sol_ata: base.sol_ata,
            };
            let a = w.env.admin.pubkey();
            w.env.admin_send(&[ix_admin_set_operating_mode(&a, mode)]).unwrap();
            let res = attempt(&mut w, act);
            let was_paused = paused(&res, VannaError::ProtocolActionPaused);
            assert_eq!(!was_paused, allowed(mode, act), "mode {mode} {act:?}: {:?}", res.as_ref().map(|_| "ok").map_err(|f| f.err.clone()));
            if allowed(mode, act) {
                assert!(res.is_ok(), "mode {mode} {act:?} should succeed: {:?}", res.err().map(|f| f.meta.logs));
            }
        }
    }
}

#[test]
fn every_pool_action_follows_the_reserve_status_table() {
    let base = world();
    let allowed = |status: u8, act: Act| -> bool {
        match (status, act) {
            (0, _) => true,
            (1, Act::Borrow) => false,
            (2, Act::Supply | Act::Borrow) => false,
            (3, Act::Supply | Act::Redeem | Act::Borrow) => false,
            _ => true,
        }
    };
    for status in 0..=3u8 {
        for act in ACTS {
            let mut w = World {
                env: Env {
                    svm: base.env.svm.clone(),
                    admin: base.env.admin.insecure_clone(),
                    treasury: base.env.treasury.insecure_clone(),
                    usdc: base.env.usdc,
                    sol: base.env.sol,
                    usdc_price: base.env.usdc_price,
                    sol_price: base.env.sol_price,
                    extra: base.env.extra.iter().map(|extra| Extra { mint: extra.mint, feed: extra.feed, price: extra.price }).collect(),
                },
                lender: base.lender.insecure_clone(),
                healthy: base.healthy.insecure_clone(),
                unhealthy: base.unhealthy.insecure_clone(),
                empty: base.empty.insecure_clone(),
                liquidator: base.liquidator.insecure_clone(),
                usdc_ata: base.usdc_ata,
                sol_ata: base.sol_ata,
            };
            let a = w.env.admin.pubkey();
            let usdc = w.env.usdc;
            w.env.admin_send(&[ix_admin_update_reserve_config(&a, &usdc, DEFAULT_RATE_CURVE, 1_000, UNCAPPED, UNCAPPED, status)]).unwrap();
            let res = attempt(&mut w, act);
            let refused = paused(&res, VannaError::InvalidReserveStatus);
            assert_eq!(!refused, allowed(status, act), "status {status} {act:?}");
            if allowed(status, act) {
                assert!(res.is_ok(), "status {status} {act:?} should succeed: {:?}", res.err().map(|f| f.meta.logs));
            }
        }
    }
}

#[test]
fn invalid_mode_and_status_values_are_refused() {
    let mut env = setup();
    let (a, usdc) = (env.admin.pubkey(), env.usdc);
    assert_vanna_error(env.admin_send(&[ix_admin_set_operating_mode(&a, 4)]), VannaError::InvalidOperatingMode);
    assert_vanna_error(env.admin_send(&[ix_admin_update_reserve_config(&a, &usdc, DEFAULT_RATE_CURVE, 1_000, 0, 0, 4)]), VannaError::InvalidReserveStatus);
    assert_vanna_error(env.admin_send(&[ix_admin_update_reserve_config(&a, &usdc, DEFAULT_RATE_CURVE, 10_001, 0, 0, 0)]), VannaError::InvalidRateModel);
    let zero = RateCurve { jump_coeff_wad: 0, ..DEFAULT_RATE_CURVE };
    assert_vanna_error(env.admin_send(&[ix_admin_update_reserve_config(&a, &usdc, zero, 1_000, 0, 0, 0)]), VannaError::InvalidRateModel);
}

#[test]
fn in_a_pause_a_borrower_can_bring_the_loan_back_repay_and_leave() {
    let mut env = setup();
    let usdc = env.usdc;
    let sol = env.sol;
    env.lender(&usdc, 10_000 * USDC);
    // 500 USDC borrowed and taken out of the margin: repaying needs it back in the margin's vault first.
    let (user, margin) = env.sol_borrower(10 * SOL, 500 * USDC);
    let a = env.admin.pubkey();
    env.admin_send(&[ix_admin_set_operating_mode(&a, 2)]).unwrap();

    assert_vanna_error(env.deposit(&user, &sol, SOL), VannaError::ProtocolActionPaused);
    assert_vanna_error(env.borrow(&user, &usdc, USDC), VannaError::ProtocolActionPaused);
    env.deposit(&user, &usdc, 501 * USDC).expect("the token it owes goes in during a pause");
    env.repay(&user, &usdc, 0, true).expect("repaying in full during a pause");
    assert_eq!(env.debt(&margin, &usdc), 0);

    // Nothing is owed any more, so that token is plain collateral again and stays out.
    assert_vanna_error(env.deposit(&user, &usdc, USDC), VannaError::ProtocolActionPaused);
    env.withdraw(&user, &sol, 10 * SOL).expect("all the SOL comes out");
}

/// A debt can always be paid back: the token a margin owes goes in during a pause even when the margin is at its token
/// limit, or the token is no longer collateral. It then counts for nothing, and is there to repay from.
#[test]
fn a_borrower_at_its_token_limit_or_owing_a_delisted_token_can_still_bring_the_loan_back() {
    let mut env = setup();
    let (usdc, sol) = (env.usdc, env.sol);
    let a = env.admin.pubkey();
    // SOL held and 500 USDC borrowed and taken out: the USDC vault is empty, so the margin holds SOL alone.
    let (user, margin) = env.sol_borrower(10 * SOL, 500 * USDC);
    env.admin_send(&[ix_admin_set_token_limit(&a, 1), ix_admin_set_operating_mode(&a, 3)]).unwrap();
    env.deposit(&user, &usdc, 300 * USDC).expect("the token it owes goes in at the limit, in a halt");
    assert!(!fetch_margin(&env.svm, &user.pubkey()).held_tokens().holds(fetch_asset_config(&env.svm, &usdc).asset_index));
    env.repay(&user, &usdc, 300 * USDC, false).expect("and repays from the margin");
    assert!(env.debt(&margin, &usdc) < 201 * USDC);

    env.admin_send(&[ix_admin_set_operating_mode(&a, 0), ix_admin_update_asset_config(&a, &usdc, UNCAPPED, false)]).unwrap();
    env.deposit(&user, &usdc, 201 * USDC).expect("a token no longer collateral still goes in to repay");
    env.repay(&user, &usdc, 0, true).expect("repaying in full");
    assert_eq!(env.debt(&margin, &usdc), 0);
    assert_vanna_error(env.deposit(&user, &usdc, USDC), VannaError::AssetNotCollateralEnabled);
    let _ = sol;
}
