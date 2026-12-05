//! Deposits never merge on their own: the caller appends `merge` or leaves it out, and a merge that fails takes only its
//! own transaction down, since a failed CPI cannot be caught. Until a merge, both sides' tokens dangle, and they price
//! and redeem exactly as deposited.

use crate::base::*;
use solana_signer::Signer;

fn assert_untouched(env: &Env, p: &Pool, yes: u64, no: u64) {
    assert_eq!(env.dangling(p, true), yes);
    assert_eq!(env.dangling(p, false), no);
    assert_eq!(env.balance(&p.pool_cash), 0);
}

#[test]
fn both_sides_dangling_still_redeem() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob) = (env.user(), env.user());
    let a = env.deposit_only(&p, &alice, true, 10 * ONE);
    let b = env.deposit_only(&p, &bob, false, 6 * ONE);

    assert_eq!(env.redeem(&p, &alice, true, a), 10 * ONE);
    assert_eq!(env.redeem(&p, &bob, false, b), 6 * ONE);
}

#[test]
fn deposits_while_deferred_are_priced_like_any_other() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob) = (env.user(), env.user());
    let a = env.deposit_only(&p, &alice, true, 10 * ONE);
    let b = env.deposit_only(&p, &bob, true, 10 * ONE);
    assert_eq!(a, b);
}

#[test]
fn a_merge_takes_at_most_max_sets_and_leaves_the_rest() {
    // `max_sets` merges a backlog in parts: above the complete sets it is capped at them; 0 is a no-op.
    let mut env = Env::new();
    let p = env.pool;
    let keeper = env.keeper.insecure_clone();
    let (alice, bob) = (env.user(), env.user());
    env.deposit_only(&p, &alice, true, 10 * ONE);
    env.deposit_only(&p, &bob, false, 6 * ONE);

    env.merge_part_as(&p, &keeper, 0).unwrap();
    assert_untouched(&env, &p, 10 * ONE, 6 * ONE);
    let part = 4 * ONE;
    env.merge_part_as(&p, &keeper, part).unwrap();
    assert_eq!((env.dangling(&p, true), env.dangling(&p, false)), (6 * ONE, 2 * ONE));
    assert_eq!(env.invested(&p), part, "exactly the part merged is held as CASH");
    env.merge_part_as(&p, &keeper, u64::MAX).unwrap();
    assert_eq!((env.dangling(&p, true), env.dangling(&p, false)), (4 * ONE, 0));
}

#[test]
fn a_merge_emits_what_it_merged() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob) = (env.user(), env.user());
    env.deposit_only(&p, &alice, true, 100 * ONE);
    env.deposit_only(&p, &bob, false, 60 * ONE);

    let keeper = env.keeper.insecure_clone();
    let ix = env.merge_ix(&p, &keeper.pubkey());
    let meta = env.send_as(&keeper, &[ix]).unwrap();
    let e: outcome_yield_pool::state::Merge = event(&meta.logs);

    assert_eq!((e.pool, e.caller, e.complete_sets), (p.pool, keeper.pubkey(), 60 * ONE));
    assert_eq!(env.balance(&p.pool_cash), 60 * ONE);
}
