//! Redemptions before resolution, including the split that turns the pool's CASH back into pairs on a shortfall.

use crate::base::*;
use outcome_yield_pool::state::PoolError;
use outcome_yield_pool::state::CASH_MINT;
use solana_signer::Signer;

/// Alice 100 YES and Bob 60 NO, merged by the keeper: 40 YES dangle, the pool holds the 60 CASH they merged into.
fn funded_pool() -> (Env, Pool, solana_keypair::Keypair, u64, solana_keypair::Keypair, u64) {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob) = (env.user(), env.user());
    let a = env.deposit(&p, &alice, true, 100 * ONE);
    let b = env.deposit(&p, &bob, false, 60 * ONE);
    (env, p, alice, a, bob, b)
}

#[test]
fn first_depositor_round_trip_is_exact() {
    let mut env = Env::new();
    let p = env.pool;
    let alice = env.user();
    let shares = env.deposit_only(&p, &alice, true, 10 * ONE);
    assert_eq!(env.redeem(&p, &alice, true, shares), 10 * ONE);
    assert_eq!(env.total_shares(&p, true), 0);
}

#[test]
fn redeem_pays_from_dangling_without_splitting() {
    let (mut env, p, alice, a, ..) = funded_pool();
    let cash = env.balance(&p.pool_cash);

    // 30% of Alice's claim fits inside the 40 dangling YES, so nothing is split.
    let owner = alice.pubkey();
    let expected = env.preview_redeem(&p, true, a * 3 / 10);
    assert!(expected < env.dangling(&p, true));
    let paid = env.try_redeem_as(&p, &alice, &owner, true, a * 3 / 10, &owner).unwrap();
    assert_eq!(paid, expected);
    assert_eq!(env.balance(&p.pool_cash), cash);
}

#[test]
fn shortfall_is_covered_by_splitting_cash() {
    let (mut env, p, alice, a, bob, b) = funded_pool();
    let owed = env.preview_redeem(&p, true, a);
    let no_before = env.total_assets(&p, false);

    assert_eq!(env.redeem(&p, &alice, true, a), owed);
    assert_eq!(env.invested(&p), 0, "the whole position was needed");
    // The split minted a NO alongside every YES Alice took, so Bob's side is whole.
    assert_eq!(env.total_assets(&p, false), no_before);
    assert_eq!(env.balance(&p.pool_cash), 0);

    let bob_owed = env.preview_redeem(&p, false, b);
    assert_eq!(env.redeem(&p, &bob, false, b), bob_owed);
    assert!(bob_owed >= no_before - 1);
}

#[test]
fn redeeming_one_side_never_lowers_the_other_sides_assets() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob, donor) = (env.user(), env.user(), env.user());
    let a = env.deposit(&p, &alice, true, 50 * ONE);
    env.deposit(&p, &bob, false, 80 * ONE);
    env.mint_cash(&donor.pubkey(), 3 * ONE);
    env.transfer(&donor, &CASH_MINT, &p.pool, 3 * ONE).unwrap();

    let no_before = env.total_assets(&p, false);
    env.redeem(&p, &alice, true, a);
    let no_after = env.total_assets(&p, false);
    // At par or better the split hands the NO side at least what it gave up.
    assert!(no_after >= no_before, "NO side moved from {no_before} to {no_after}");
}

#[test]
fn redeem_to_another_account() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, receiver) = (env.user(), env.user());
    let shares = env.deposit(&p, &alice, false, 4 * ONE);
    let owner = alice.pubkey();
    let paid = env.try_redeem_as(&p, &alice, &owner, false, shares, &receiver.pubkey()).unwrap();
    assert_eq!(paid, 4 * ONE);
    assert_eq!(env.outcome_of(&p, &receiver.pubkey(), false), 4 * ONE);
}

#[test]
fn cannot_redeem_more_shares_than_held() {
    let mut env = Env::new();
    let p = env.pool;
    let alice = env.user();
    let shares = env.deposit(&p, &alice, true, ONE);
    let owner = alice.pubkey();
    assert_fails(env.try_redeem_as(&p, &alice, &owner, true, shares + 1, &owner));
}

#[test]
fn zero_share_redeem_is_rejected() {
    let mut env = Env::new();
    let p = env.pool;
    let alice = env.user();
    env.deposit(&p, &alice, true, ONE);
    let owner = alice.pubkey();
    assert_pool_err(env.try_redeem_as(&p, &alice, &owner, true, 0, &owner), PoolError::ZeroAmount);
}

#[test]
fn recipient_must_hold_the_redeemed_sides_mint() {
    let mut env = Env::new();
    let p = env.pool;
    let alice = env.user();
    let shares = env.deposit(&p, &alice, true, ONE);
    let owner = alice.pubkey();
    env.ensure_ata(&owner, &p.market.no_mint);
    let ix = env.redeem_ix(&p, &owner, &owner, true, shares, &owner);
    let ix = swap_account(ix, &ata(&owner, &p.market.yes_mint), &ata(&owner, &p.market.no_mint));
    assert_pool_err(env.send_as(&alice, &[ix]), PoolError::OutcomeMintMismatch);
}

#[test]
fn many_small_redemptions_never_overpay() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob, donor) = (env.user(), env.user(), env.user());
    let shares = env.deposit(&p, &alice, true, 10 * ONE);
    env.deposit(&p, &bob, false, 10 * ONE);
    env.mint_cash(&donor.pubkey(), ONE / 3);
    env.transfer(&donor, &CASH_MINT, &p.pool, ONE / 3).unwrap();

    let owed = env.preview_redeem(&p, true, shares);
    let mut paid = 0;
    let chunk = shares / 7;
    for _ in 0..6 {
        paid += env.redeem(&p, &alice, true, chunk);
    }
    let rest = env.shares_of(&p, &alice.pubkey(), true);
    paid += env.redeem(&p, &alice, true, rest);
    // Each chunk rounds down and leaves the remainder with the side: never more than owed, and short of it by at most
    // a unit per chunk.
    assert!(paid <= owed && owed - paid <= 7, "paid {paid} for a claim worth {owed}");
}

#[test]
fn the_last_holder_of_a_side_redeems_everything_the_pool_invested() {
    // The last redeemer's shortfall is all but the virtual shares' sliver of the CASH, which the pool always holds.
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob, donor) = (env.user(), env.user(), env.user());
    let a = env.deposit(&p, &alice, true, 37 * ONE);
    env.deposit(&p, &bob, false, 37 * ONE);
    env.mint_cash(&donor.pubkey(), 1_234_567);
    env.transfer(&donor, &CASH_MINT, &p.pool, 1_234_567).unwrap();
    let owed = env.preview_redeem(&p, true, a);
    let paid = env.redeem(&p, &alice, true, a);
    assert_eq!(paid, owed);
    assert!(env.invested(&p) <= 1, "{} left", env.invested(&p));
}

#[test]
fn a_redemption_emits_what_it_paid_and_split() {
    // Solidity: `testRedeemEmitsEvent`, plus the CASH the pool splits when the dangling tokens fall short.
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob, receiver) = (env.user(), env.user(), env.user());
    let shares = env.deposit(&p, &alice, true, 10 * ONE);
    env.deposit(&p, &bob, false, 4 * ONE);
    let dangling = env.dangling(&p, true);
    assert_eq!(dangling, 6 * ONE);

    // From dangling tokens alone: no split.
    let (owner, to) = (alice.pubkey(), receiver.pubkey());
    let ix = env.redeem_ix(&p, &owner, &owner, true, shares / 4, &to);
    let ixs = [env.create_ata_ix(&to, &p.market.yes_mint), ix];
    let admin = env.admin.insecure_clone();
    let meta = env.send(&admin, &ixs, &[&alice]).unwrap();
    let e: outcome_yield_pool::state::Redeem = event(&meta.logs);
    assert_eq!((e.pool, e.is_yes, e.caller, e.on_behalf, e.to), (p.pool, true, owner, owner, to));
    assert_eq!((e.shares, e.cash_split), (shares / 4, 0));
    assert_eq!(e.assets, env.outcome_of(&p, &to, true));

    // Past them: exactly the shortfall is split from the pool's CASH.
    let rest = env.shares_of(&p, &owner, true);
    let shortfall = env.redemption_shortfall(&p, true, rest);
    assert!(shortfall > 0);
    let ix = env.redeem_ix(&p, &owner, &owner, true, rest, &to);
    let before = env.outcome_of(&p, &to, true);
    let meta = env.send(&admin, &[ix], &[&alice]).unwrap();
    let e: outcome_yield_pool::state::Redeem = event(&meta.logs);
    assert_eq!((e.shares, e.cash_split), (rest, shortfall));
    assert_eq!(e.assets, env.outcome_of(&p, &to, true) - before);
}
