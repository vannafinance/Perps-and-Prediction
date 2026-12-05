//! Who may redeem whose shares (Solidity: `Authorization.t.sol`). Shares are plain Token-2022 balances, so ownership,
//! delegation and transfers are the token program's: `redeem` and `redeem_settled` burn with the signer as authority,
//! and Token-2022 accepts the account's owner, or its delegate up to the approved amount, exactly as ERC-6909's
//! `_spendAllowance` gates the Solidity pool's `onBehalf`. There is no operator grant: an SPL approval names one token
//! account, which is one side of one pool, like an ERC-6909 per-id allowance.

use crate::base::*;
use anchor_lang::prelude::Pubkey;
use solana_signer::Signer;
use spl_token_2022_interface::instruction as token_ix;

/// What `owner`'s share account for `mint` still lets its delegate spend.
fn delegated(env: &Env, owner: &Pubkey, mint: &Pubkey) -> u64 {
    // Token account layout: mint, owner, amount, delegate (COption<Pubkey>), state, is_native (COption<u64>), then
    // `delegated_amount`.
    let data = env.svm.get_account(&ata(owner, mint)).unwrap().data;
    let offset = 32 + 32 + 8 + (4 + 32) + 1 + (4 + 8);
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
}

#[test]
fn stranger_cannot_redeem_someone_elses_shares() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, mallory) = (env.user(), env.user());
    let shares = env.deposit(&p, &alice, true, 5 * ONE);
    let owner = alice.pubkey();
    let thief = mallory.pubkey();
    assert_fails(env.try_redeem_as(&p, &mallory, &owner, true, shares, &thief));
    assert_eq!(env.shares_of(&p, &owner, true), shares);
}

#[test]
fn approved_delegate_can_redeem_up_to_its_allowance() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, operator) = (env.user(), env.user());
    let shares = env.deposit(&p, &alice, false, 10 * ONE);
    env.approve(&alice, &p.no_share_mint, &operator.pubkey(), shares / 2).unwrap();

    let owner = alice.pubkey();
    let to = operator.pubkey();
    let paid = env.try_redeem_as(&p, &operator, &owner, false, shares / 2, &to).unwrap();
    assert_eq!(paid, 5 * ONE);
    assert_eq!(env.shares_of(&p, &owner, false), shares - shares / 2);

    assert_fails(env.try_redeem_as(&p, &operator, &owner, false, 1, &to));
}

#[test]
fn allowance_on_one_side_does_not_cover_the_other() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, operator) = (env.user(), env.user());
    env.deposit(&p, &alice, true, ONE);
    let no_shares = env.deposit(&p, &alice, false, ONE);
    env.approve(&alice, &p.yes_share_mint, &operator.pubkey(), u64::MAX).unwrap();

    let owner = alice.pubkey();
    let to = operator.pubkey();
    assert_fails(env.try_redeem_as(&p, &operator, &owner, false, no_shares, &to));
}

#[test]
fn transferred_shares_are_redeemable_by_the_new_holder() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob) = (env.user(), env.user());
    let shares = env.deposit(&p, &alice, true, 8 * ONE);
    env.transfer(&alice, &p.yes_share_mint, &bob.pubkey(), shares / 4).unwrap();

    assert_eq!(env.redeem(&p, &bob, true, shares / 4), 2 * ONE);
    let owner = alice.pubkey();
    assert_fails(env.try_redeem_as(&p, &alice, &owner, true, shares, &owner));
    assert_eq!(env.redeem(&p, &alice, true, shares - shares / 4), 6 * ONE);
}

#[test]
fn share_supply_equals_the_sum_of_holder_balances() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob, carol) = (env.user(), env.user(), env.user());
    env.deposit(&p, &alice, true, 3 * ONE);
    env.deposit(&p, &bob, true, 4 * ONE);
    env.transfer(&bob, &p.yes_share_mint, &carol.pubkey(), 1_000).unwrap();

    let sum: u64 = [&alice, &bob, &carol].iter().map(|u| env.shares_of(&p, &u.pubkey(), true)).sum();
    assert_eq!(sum, env.total_shares(&p, true));
}

#[test]
fn the_owner_redeems_without_any_approval() {
    let mut env = Env::new();
    let p = env.pool;
    let alice = env.user();
    let shares = env.deposit(&p, &alice, true, 3 * ONE);
    assert_eq!(env.redeem(&p, &alice, true, shares), 3 * ONE);
}

#[test]
fn a_delegate_routes_the_tokens_wherever_it_likes() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob, receiver) = (env.user(), env.user(), env.user());
    let shares = env.deposit(&p, &alice, true, 4 * ONE);
    env.approve(&alice, &p.yes_share_mint, &bob.pubkey(), shares).unwrap();
    let (owner, to) = (alice.pubkey(), receiver.pubkey());
    assert_eq!(env.try_redeem_as(&p, &bob, &owner, true, shares, &to).unwrap(), 4 * ONE);
    assert_eq!(env.outcome_of(&p, &to, true), 4 * ONE);
    assert_eq!(env.outcome_of(&p, &bob.pubkey(), true), 0);
}

#[test]
fn a_revoked_delegate_cannot_redeem() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob) = (env.user(), env.user());
    let shares = env.deposit(&p, &alice, true, ONE);
    env.approve(&alice, &p.yes_share_mint, &bob.pubkey(), u64::MAX).unwrap();
    let owner = alice.pubkey();
    let revoke = token_ix::revoke(&TOKEN_2022, &ata(&owner, &p.yes_share_mint), &owner, &[]).unwrap();
    env.send_as(&alice, &[revoke]).unwrap();

    let to = bob.pubkey();
    assert_fails(env.try_redeem_as(&p, &bob, &owner, true, shares, &to));
    assert_eq!(env.shares_of(&p, &owner, true), shares);
}

#[test]
fn an_allowance_is_spent_down_by_partial_redemptions() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob) = (env.user(), env.user());
    let shares = env.deposit(&p, &alice, true, 8 * ONE);
    env.approve(&alice, &p.yes_share_mint, &bob.pubkey(), shares / 2).unwrap();

    let (owner, to) = (alice.pubkey(), bob.pubkey());
    env.try_redeem_as(&p, &bob, &owner, true, shares / 8, &to).unwrap();
    assert_eq!(delegated(&env, &owner, &p.yes_share_mint), shares / 2 - shares / 8);
    env.try_redeem_as(&p, &bob, &owner, true, shares / 2 - shares / 8, &to).unwrap();
    assert_eq!(delegated(&env, &owner, &p.yes_share_mint), 0);
    assert_fails(env.try_redeem_as(&p, &bob, &owner, true, 1, &to));
}

#[test]
fn even_an_unlimited_allowance_is_spent_down() {
    // ERC-6909 leaves a `type(uint256).max` allowance untouched; Token-2022 spends every approval, `u64::MAX` included.
    // The delegate's reach is the same either way: no holder holds `u64::MAX` shares.
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob) = (env.user(), env.user());
    let shares = env.deposit(&p, &alice, false, 2 * ONE);
    env.approve(&alice, &p.no_share_mint, &bob.pubkey(), u64::MAX).unwrap();
    let (owner, to) = (alice.pubkey(), bob.pubkey());
    env.try_redeem_as(&p, &bob, &owner, false, shares / 2, &to).unwrap();
    assert_eq!(delegated(&env, &owner, &p.no_share_mint), u64::MAX - shares / 2);
}

#[test]
fn a_grant_from_one_owner_gives_nothing_over_another() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob, carol) = (env.user(), env.user(), env.user());
    let alice_shares = env.deposit(&p, &alice, true, ONE);
    env.deposit(&p, &carol, true, ONE);
    env.approve(&carol, &p.yes_share_mint, &bob.pubkey(), u64::MAX).unwrap();
    let (owner, to) = (alice.pubkey(), bob.pubkey());
    assert_fails(env.try_redeem_as(&p, &bob, &owner, true, alice_shares, &to));
}

#[test]
fn an_allowance_does_not_cross_pools() {
    let mut env = Env::new();
    let a = env.pool;
    let b = env.create_market_and_pool();
    let (alice, bob) = (env.user(), env.user());
    env.deposit(&a, &alice, true, ONE);
    let b_shares = env.deposit(&b, &alice, true, ONE);
    env.approve(&alice, &a.yes_share_mint, &bob.pubkey(), u64::MAX).unwrap();
    let (owner, to) = (alice.pubkey(), bob.pubkey());
    assert_fails(env.try_redeem_as(&b, &bob, &owner, true, b_shares, &to));
    assert_eq!(env.shares_of(&b, &owner, true), b_shares);
}

#[test]
fn settled_redemptions_follow_the_same_rules() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob, mallory, carol) = (env.user(), env.user(), env.user(), env.user());
    let shares = env.deposit(&p, &alice, true, 6 * ONE);
    env.deposit(&p, &carol, false, 6 * ONE);
    env.determine_outcome(&p.market, outcome_yield_pool::interface::predict::OUTCOME_YES).unwrap();
    env.settle(&p).unwrap();

    let owner = alice.pubkey();
    let thief = mallory.pubkey();
    assert_fails(env.try_redeem_settled_as(&p, &mallory, &owner, true, shares, &thief));
    env.approve(&alice, &p.yes_share_mint, &bob.pubkey(), shares / 2).unwrap();
    let to = bob.pubkey();
    env.try_redeem_settled_as(&p, &bob, &owner, true, shares / 2, &to).unwrap();
    assert_fails(env.try_redeem_settled_as(&p, &bob, &owner, true, 1, &to));
    assert_eq!(env.shares_of(&p, &owner, true), shares - shares / 2);
}
