//! The per-margin token limit through `margin_execute`, with the real klend program: a call that receives a token
//! the margin did not hold takes a slot, and one that empties a vault frees it in the same call.
use crate::common::kamino::*;
use crate::common::*;
use crate::env::*;
use anchor_lang::prelude::*;
use solana_keypair::Keypair;
use solana_signer::Signer as SvmSigner;
use vanna_credit_layer::errors::VannaError;

fn set_limit(env: &mut Env, max: u8) {
    let admin = env.admin.insecure_clone();
    send(&mut env.svm, &admin, &[ix_admin_set_token_limit(&admin.pubkey(), max)], &[]).unwrap();
}

fn held(env: &Env, user: &Keypair) -> Vec<Pubkey> {
    let held = fetch_margin(&env.svm, &user.pubkey()).held_tokens();
    env.mints().into_iter().filter(|mint| held.holds(fetch_asset_config(&env.svm, mint).asset_index)).collect()
}

#[test]
fn supplying_part_of_a_token_to_kamino_needs_a_second_slot() {
    let mut env = setup();
    set_limit(&mut env, 1);
    let (user, _) = env.user_with_collateral(MAINNET_USDC, 1_000 * USDC);
    assert_eq!(held(&env, &user), [MAINNET_USDC]);
    assert_vanna_error(env.supply(&user, &USDC_RESERVE, 400 * USDC), VannaError::TooManyTokensHeld);
    set_limit(&mut env, 2);
    env.supply(&user, &USDC_RESERVE, 400 * USDC).expect("USDC and kUSDC");
    assert_eq!(held(&env, &user), [MAINNET_USDC, USDC_RESERVE.collateral_mint]);
}

#[test]
fn supplying_all_of_a_token_swaps_its_slot_for_the_receipt() {
    let mut env = setup();
    set_limit(&mut env, 1);
    let (user, margin) = env.user_with_collateral(MAINNET_USDC, 1_000 * USDC);
    env.supply(&user, &USDC_RESERVE, 1_000 * USDC).expect("all of it: USDC leaves, kUSDC arrives, one slot");
    assert_eq!(env.balance(&margin, &MAINNET_USDC), 0);
    assert_eq!(held(&env, &user), [USDC_RESERVE.collateral_mint]);

    let receipts = env.balance(&margin, &USDC_RESERVE.collateral_mint);
    env.redeem(&user, &USDC_RESERVE, receipts).expect("and back");
    assert_eq!(held(&env, &user), [MAINNET_USDC]);

    // The receipt counts for borrowing only while it is held.
    env.supply(&user, &USDC_RESERVE, env.balance(&margin, &MAINNET_USDC)).unwrap();
    let groups = env.borrow_groups(&user);
    assert_vanna_error(env.borrow_usdc(&user, 100 * USDC, &groups), VannaError::TooManyTokensHeld);
    set_limit(&mut env, 2);
    let groups = env.borrow_groups(&user);
    env.borrow_usdc(&user, 100 * USDC, &groups).expect("against the held kUSDC");
}
