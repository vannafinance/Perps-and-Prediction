//! The pool's assumptions about the programs it calls, checked against their real bytecode: World's deployed prediCt
//! and its three live markets (plus two markets World had already resolved on mainnet), and the live CASH/USDC route
//! through Jupiter and Orca.

use crate::base::*;
use anchor_lang::prelude::Pubkey;
use outcome_yield_pool::interface::predict::GROUP_DISCRIMINATOR;
use outcome_yield_pool::state::{PoolError, CASH_MINT, JUPITER_PROGRAM_ID, PREDICT_PROGRAM_ID};
use solana_account::Account;
use solana_keypair::Keypair;
use solana_signer::Signer;

#[test]
fn live_split_and_merge_are_fee_free_at_par_on_every_market() {
    let mut env = Env::bare();
    for m in env.markets.clone() {
        let alice = env.user();
        let owner = alice.pubkey();
        let (vault_before, yes_supply_before) = (env.balance(&m.cash_vault), env.supply(&m.yes_mint));

        env.mint_outcome_tokens(&alice, &m, 25 * ONE);
        assert_eq!(env.balance(&ata(&owner, &m.yes_mint)), 25 * ONE, "{}", m.title);
        assert_eq!(env.balance(&ata(&owner, &m.no_mint)), 25 * ONE, "{}", m.title);
        assert_eq!(env.cash_of(&owner), 0, "{}", m.title);
        assert_eq!(env.balance(&m.cash_vault), vault_before + 25 * ONE, "{}", m.title);
        assert_eq!(env.supply(&m.yes_mint), yes_supply_before + 25 * ONE, "{}", m.title);

        let ix = Env::set_ix(
            false,
            &owner,
            &m,
            ata(&owner, &CASH_MINT),
            ata(&owner, &m.yes_mint),
            ata(&owner, &m.no_mint),
            10 * ONE,
        );
        env.send_as(&alice, &[ix]).unwrap();
        assert_eq!(env.cash_of(&owner), 10 * ONE, "{}", m.title);
        assert_eq!(env.balance(&m.cash_vault), vault_before + 15 * ONE, "{}", m.title);
    }
}

#[test]
fn live_whirlpool_swaps_cash_and_usdc_both_ways_near_par() {
    let mut env = Env::bare();
    let sell = env.quote(true, 1_000 * ONE);
    let buy = env.quote(false, 1_000 * ONE);
    // A stable pair: selling CASH pays its fee, buying CASH with USDC lands at or above par. The pool's merges rely on
    // the first staying inside the keeper's allowance and its redemptions on the second staying at par or better.
    assert!(
        sell < 1_000 * ONE && 1_000 * ONE - sell <= 1_000 * ONE * KEEPER_LOSS_BPS as u64 / 10_000,
        "sold for {sell}"
    );
    assert!(buy >= 1_000 * ONE, "bought {buy}");
}

#[test]
fn jupiter_and_the_whirlpool_program_are_the_snapshotted_ones() {
    let env = Env::bare();
    for program in [JUPITER_PROGRAM_ID, WHIRLPOOL_PROGRAM, PREDICT_PROGRAM_ID] {
        assert!(env.svm.get_account(&program).is_some_and(|a| a.executable), "{program} missing");
    }
}

/* WORLD GROUPS */

// A market inside a World Group shares the Group's CASH vault, and prediCt's merge must then be signed for by the
// Group (`merge_in_group`). The pool picks the variant from who owns the market's CASH vault. The snapshot holds no
// grouped market, so these tests forge the ownership and the Group to check the routing up to the CPI.

/// A placeholder prediCt Group account.
fn fake_group(env: &mut Env) -> Pubkey {
    let key = Keypair::new().pubkey();
    let data = [&GROUP_DISCRIMINATOR[..], &[0u8; 192]].concat();
    let account = Account { lamports: 10_000_000, data, owner: PREDICT_PROGRAM_ID, executable: false, rent_epoch: 0 };
    env.svm.set_account(key, account).unwrap();
    key
}

/// Rewrites the market's CASH vault so `group` owns it, as for a market created inside a Group.
fn hand_vault_to(env: &mut Env, p: &Pool, group: &Pubkey) {
    let mut vault = env.svm.get_account(&p.market.cash_vault).unwrap();
    vault.data[32..64].copy_from_slice(group.as_ref());
    env.svm.set_account(p.market.cash_vault, vault).unwrap();
}

fn merge_in(env: &mut Env, p: &Pool, group: Option<Pubkey>) -> litesvm::types::TransactionResult {
    let keeper = env.keeper.insecure_clone();
    let route = env.merge_route(p, RouteKind::Direct);
    let ix = env.merge_ix_in(p, &keeper.pubkey(), route, u64::MAX, group);
    env.send_as(&keeper, &[ix])
}

#[test]
fn a_merge_refuses_a_group_that_is_not_a_world_group() {
    let mut env = Env::new();
    let p = env.pool;
    let stranger = env.user().pubkey();
    assert_pool_err(merge_in(&mut env, &p, Some(stranger)), PoolError::NotPredictMarket);
    // A prediCt account, but a Market, not a Group.
    assert_pool_err(merge_in(&mut env, &p, Some(p.market.market)), PoolError::NotPredictMarket);
}

#[test]
fn a_standalone_market_refuses_a_group() {
    let mut env = Env::new();
    let p = env.pool;
    let group = fake_group(&mut env);
    assert_pool_err(merge_in(&mut env, &p, Some(group)), PoolError::GroupMismatch);
    merge_in(&mut env, &p, None).unwrap();
}

#[test]
fn a_grouped_market_merges_only_through_its_own_group() {
    let mut env = Env::new();
    let p = env.pool;
    let (group, other) = (fake_group(&mut env), fake_group(&mut env));
    hand_vault_to(&mut env, &p, &group);

    assert_pool_err(merge_in(&mut env, &p, None), PoolError::MarketInGroup);
    assert_pool_err(merge_in(&mut env, &p, Some(other)), PoolError::GroupMismatch);
    // With its own Group the pool's checks pass: with nothing to merge that is a no-op...
    merge_in(&mut env, &p, Some(group)).unwrap();

    // ...and with complete sets the pool calls prediCt's Group merge, which the forged Group cannot satisfy.
    let (alice, bob) = (env.user(), env.user());
    env.deposit_only(&p, &alice, true, ONE);
    env.deposit_only(&p, &bob, false, ONE);
    let err = merge_in(&mut env, &p, Some(group)).unwrap_err();
    let logs = err.meta.logs.join("\n");
    assert!(logs.contains(&format!("Program {PREDICT_PROGRAM_ID} invoke [2]")), "reached prediCt:\n{logs}");
    assert!(!logs.contains("Error Code: GroupMismatch") && !logs.contains("Error Code: MarketInGroup"));
}
