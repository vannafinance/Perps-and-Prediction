//! Pools never reach each other's funds, even though every pool merges and splits through the same prediCt.

use crate::base::*;
use outcome_yield_pool::state::PoolError;
use solana_signer::Signer;

#[test]
fn deposits_in_one_market_do_not_move_another() {
    let mut env = Env::new();
    let a = env.pool;
    let b = env.create_market_and_pool();
    let (alice, bob) = (env.user(), env.user());
    env.deposit(&a, &alice, true, 10 * ONE);
    env.deposit(&a, &bob, false, 10 * ONE);

    assert_eq!(env.total_assets(&b, true), 0);
    assert_eq!(env.total_assets(&b, false), 0);
    assert_eq!(env.invested(&b), 0);
}

#[test]
fn a_pool_cannot_be_driven_with_another_pools_accounts() {
    let mut env = Env::new();
    let a = env.pool;
    let b = env.create_market_and_pool();
    let (alice, bob, carol) = (env.user(), env.user(), env.user());
    let shares = env.deposit(&a, &alice, true, 10 * ONE);
    env.deposit(&a, &carol, false, 10 * ONE);
    env.deposit(&b, &bob, true, 10 * ONE);

    let owner = alice.pubkey();
    for (from, to) in [(a.pool_yes, b.pool_yes), (a.pool_cash, b.pool_cash)] {
        let ix = env.redeem_ix(&a, &owner, &owner, true, shares, &owner);
        assert_pool_err(env.send_as(&alice, &[swap_account(ix, &from, &to)]), PoolError::AccountMismatch);
    }
}

#[test]
fn merge_cannot_be_pointed_at_another_markets_tokens() {
    let mut env = Env::new();
    let a = env.pool;
    let b = env.create_market_and_pool();
    let (alice, bob) = (env.user(), env.user());
    env.deposit_only(&b, &alice, true, ONE);
    env.deposit_only(&b, &bob, false, ONE);

    let keeper = env.keeper.insecure_clone();
    let ix = env.merge_ix(&a, &keeper.pubkey());
    let ix = swap_account(ix, &a.market.market, &b.market.market);
    assert_pool_err(env.send_as(&keeper, &[ix]), PoolError::NotPredictMarket);
}

#[test]
fn another_pools_shares_cannot_be_redeemed_here() {
    let mut env = Env::new();
    let a = env.pool;
    let b = env.create_market_and_pool();
    let alice = env.user();
    let shares = env.deposit(&b, &alice, true, ONE);
    let owner = alice.pubkey();
    env.ensure_ata(&owner, &a.market.yes_mint);
    let ix = env.redeem_ix(&a, &owner, &owner, true, shares, &owner);
    let ix = swap_account(ix, &a.yes_share_mint, &b.yes_share_mint);
    let ix = swap_account(ix, &ata(&owner, &a.yes_share_mint), &ata(&owner, &b.yes_share_mint));
    assert_pool_err(env.send_as(&alice, &[ix]), PoolError::AccountMismatch);
}
