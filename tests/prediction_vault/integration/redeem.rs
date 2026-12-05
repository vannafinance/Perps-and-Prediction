//! Redemptions before resolution.

use crate::base::*;
use outcome_yield_pool::state::PoolError;
use solana_signer::Signer;

#[test]
fn first_depositor_round_trip_is_exact() {
    let mut env = Env::new();
    let p = env.pool;
    let alice = env.user();
    let shares = env.deposit(&p, &alice, true, 10 * ONE);
    assert_eq!(env.redeem(&p, &alice, true, shares), 10 * ONE);
    assert_eq!(env.total_shares(&p, true), 0);
}

#[test]
fn redeeming_one_side_never_lowers_the_other_sides_assets() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob, donor) = (env.user(), env.user(), env.user());
    let a = env.deposit(&p, &alice, true, 50 * ONE);
    env.deposit(&p, &bob, false, 80 * ONE);
    env.mint_outcome_tokens(&donor, &p.market, 3 * ONE);
    env.transfer(&donor, &p.market.yes_mint, &p.pool, 3 * ONE).unwrap();

    let no_before = env.total_assets(&p, false);
    env.redeem(&p, &alice, true, a);
    let no_after = env.total_assets(&p, false);
    // The sides hold separate tokens: redeeming YES never touches the NO side.
    assert_eq!(no_after, no_before);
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
    env.mint_outcome_tokens(&donor, &p.market, ONE / 3);
    env.transfer(&donor, &p.market.yes_mint, &p.pool, ONE / 3).unwrap();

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
fn a_redemption_emits_what_it_paid() {
    // Solidity: `testRedeemEmitsEvent`.
    let mut env = Env::new();
    let p = env.pool;
    let (alice, receiver) = (env.user(), env.user());
    let shares = env.deposit(&p, &alice, true, 10 * ONE);

    let (owner, to) = (alice.pubkey(), receiver.pubkey());
    let ix = env.redeem_ix(&p, &owner, &owner, true, shares / 4, &to);
    let ixs = [env.create_ata_ix(&to, &p.market.yes_mint), ix];
    let admin = env.admin.insecure_clone();
    let meta = env.send(&admin, &ixs, &[&alice]).unwrap();
    let e: outcome_yield_pool::state::Redeem = event(&meta.logs);
    assert_eq!((e.pool, e.is_yes, e.caller, e.on_behalf, e.to), (p.pool, true, owner, owner, to));
    assert_eq!(e.shares, shares / 4);
    assert_eq!(e.assets, env.outcome_of(&p, &to, true));
}
