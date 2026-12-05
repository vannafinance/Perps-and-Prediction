//! Share transfers (Solidity: `Transfer.t.sol`). Shares are plain Token-2022 balances on two mints per pool, one per
//! side, so a transfer is the token program's `transfer_checked`, not a pool instruction; the Solidity pool's ERC-6909
//! ledger on the factory plays the same role there. A per-account delegate approval is the counterpart of an ERC-6909
//! allowance. There is no operator: SPL has no account-wide grant across mints.

use crate::base::*;
use anchor_lang::prelude::Pubkey;
use outcome_yield_pool::interface::predict::OUTCOME_YES;
use outcome_yield_pool::state::SWAP_DUST_UNITS;
use solana_keypair::Keypair;
use solana_signer::Signer;
use spl_token_2022_interface::instruction as token_ix;

/// `authority` moves `amount` shares of `owner`'s account to `to`'s, as the owner or as its delegate.
fn transfer_from(env: &mut Env, mint: &Pubkey, authority: &Keypair, owner: &Pubkey, to: &Pubkey, amount: u64) -> bool {
    let to = env.ensure_ata(to, mint);
    let decimals = env.decimals(mint);
    let ix = token_ix::transfer_checked(
        &TOKEN_2022,
        &ata(owner, mint),
        mint,
        &to,
        &authority.pubkey(),
        &[],
        amount,
        decimals,
    )
    .unwrap();
    env.send_as(authority, &[ix]).is_ok()
}

#[test]
fn an_owner_transfer_moves_balances_not_supply() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob) = (env.user(), env.user());
    let shares = env.deposit(&p, &alice, true, 7 * ONE);
    let supply = env.total_shares(&p, true);

    env.transfer(&alice, &p.yes_share_mint, &bob.pubkey(), shares).unwrap();
    assert_eq!(env.shares_of(&p, &alice.pubkey(), true), 0);
    assert_eq!(env.shares_of(&p, &bob.pubkey(), true), shares);
    assert_eq!(env.total_shares(&p, true), supply);
}

#[test]
fn a_partial_transfer_leaves_the_rest_with_the_sender() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob) = (env.user(), env.user());
    let shares = env.deposit(&p, &alice, true, 7 * ONE);
    env.transfer(&alice, &p.yes_share_mint, &bob.pubkey(), shares / 3).unwrap();
    assert_eq!(env.shares_of(&p, &alice.pubkey(), true), shares - shares / 3);
    assert_eq!(env.shares_of(&p, &bob.pubkey(), true), shares / 3);
}

#[test]
fn a_stranger_cannot_move_someone_elses_shares() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, mallory) = (env.user(), env.user());
    let shares = env.deposit(&p, &alice, true, ONE);
    let (owner, thief) = (alice.pubkey(), mallory.pubkey());
    assert!(!transfer_from(&mut env, &p.yes_share_mint, &mallory, &owner, &thief, shares));
    assert_eq!(env.shares_of(&p, &owner, true), shares);
}

#[test]
fn a_delegate_moves_shares_up_to_its_allowance_and_spends_it_down() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob, carol) = (env.user(), env.user(), env.user());
    let shares = env.deposit(&p, &alice, true, 4 * ONE);
    env.approve(&alice, &p.yes_share_mint, &bob.pubkey(), shares / 2).unwrap();

    let (owner, to) = (alice.pubkey(), carol.pubkey());
    assert!(transfer_from(&mut env, &p.yes_share_mint, &bob, &owner, &to, shares / 4));
    assert!(transfer_from(&mut env, &p.yes_share_mint, &bob, &owner, &to, shares / 4));
    assert!(!transfer_from(&mut env, &p.yes_share_mint, &bob, &owner, &to, 1), "the allowance is spent");
    assert_eq!(env.shares_of(&p, &to, true), 2 * (shares / 4));
}

#[test]
fn a_revoked_delegate_cannot_move_shares() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob) = (env.user(), env.user());
    let shares = env.deposit(&p, &alice, true, ONE);
    env.approve(&alice, &p.yes_share_mint, &bob.pubkey(), u64::MAX).unwrap();
    let revoke = token_ix::revoke(&TOKEN_2022, &ata(&alice.pubkey(), &p.yes_share_mint), &alice.pubkey(), &[]).unwrap();
    env.send_as(&alice, &[revoke]).unwrap();

    let (owner, to) = (alice.pubkey(), bob.pubkey());
    assert!(!transfer_from(&mut env, &p.yes_share_mint, &bob, &owner, &to, shares));
    assert_eq!(env.shares_of(&p, &owner, true), shares);
}

#[test]
fn transferring_more_than_the_balance_fails() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob) = (env.user(), env.user());
    let shares = env.deposit(&p, &alice, true, ONE);
    assert_fails(env.transfer(&alice, &p.yes_share_mint, &bob.pubkey(), shares + 1));
}

#[test]
fn a_transfer_is_per_side() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob) = (env.user(), env.user());
    let yes = env.deposit(&p, &alice, true, ONE);
    let no = env.deposit(&p, &alice, false, 2 * ONE);
    env.transfer(&alice, &p.yes_share_mint, &bob.pubkey(), yes).unwrap();
    assert_eq!(env.shares_of(&p, &alice.pubkey(), false), no);
    assert_eq!(env.shares_of(&p, &bob.pubkey(), false), 0);
}

#[test]
fn the_recipient_redeems_the_full_deposit() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob) = (env.user(), env.user());
    let amount = 9 * ONE;
    let shares = env.deposit(&p, &alice, true, amount);
    env.transfer(&alice, &p.yes_share_mint, &bob.pubkey(), shares).unwrap();
    assert_eq!(env.redeem(&p, &bob, true, shares), amount);
    assert_eq!(env.outcome_of(&p, &bob.pubkey(), true), amount);
}

/// Alice holds YES shares of a fully invested position (Carol's NO matched it, the keeper merged and lent it).
fn invested_position(amount: u64) -> (Env, Pool, Keypair, Keypair, u64) {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob, carol) = (env.user(), env.user(), env.user());
    let shares = env.deposit(&p, &alice, true, amount);
    env.deposit(&p, &carol, false, amount);
    assert_eq!(env.dangling(&p, true), 0, "fully merged");
    (env, p, alice, bob, shares)
}

#[test]
fn the_recipient_exits_exactly_as_the_sender_would_have() {
    // The same pool state twice, so the two exits can be compared: a transfer moves the whole claim, unchanged.
    let amount = 25 * ONE;
    let (mut a, p, alice, _, shares) = invested_position(amount);
    let by_sender = a.redeem(&p, &alice, true, shares);

    let (mut b, p, alice, bob, shares) = invested_position(amount);
    b.transfer(&alice, &p.yes_share_mint, &bob.pubkey(), shares).unwrap();
    let by_recipient = b.redeem(&p, &bob, true, shares);

    assert_eq!(by_recipient, by_sender);
    assert!(by_sender + SWAP_DUST_UNITS >= amount - amount / 1_000, "{by_sender} for {amount}");
}

#[test]
fn a_transfer_is_never_worse_than_redeeming_and_depositing_again() {
    // Solidity: `testTransferMatchesRedeemThenDeposit`. There the two paths are identical at par. Here the redemption
    // swaps USDC back into CASH and the merge after the deposit swaps it out again, each within its par check, so the
    // round trip can only cost the recipient; the transfer costs nothing.
    let amount = 25 * ONE;
    let (mut a, p, alice, bob, shares) = invested_position(amount);
    a.transfer(&alice, &p.yes_share_mint, &bob.pubkey(), shares).unwrap();
    let transferred = a.redeem(&p, &bob, true, shares);

    let (mut b, p, alice, bob, shares) = invested_position(amount);
    let (owner, to) = (alice.pubkey(), bob.pubkey());
    let tokens = b.try_redeem_as(&p, &alice, &owner, true, shares, &to).unwrap();
    let round_trip_shares = b.try_deposit_as(&p, &bob, true, tokens, &to).unwrap();
    let round_trip = b.redeem(&p, &bob, true, round_trip_shares);

    assert!(round_trip_shares <= shares);
    assert!(round_trip <= transferred, "round trip {round_trip} > transfer {transferred}");
    assert!(transferred - round_trip <= amount / 1_000, "the round trip cost {} on {amount}", transferred - round_trip);
}

#[test]
fn shares_transferred_after_settlement_redeem_against_the_winner() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob, carol) = (env.user(), env.user(), env.user());
    let shares = env.deposit(&p, &alice, true, 10 * ONE);
    env.deposit(&p, &carol, false, 10 * ONE);
    env.determine_outcome(&p.market, OUTCOME_YES).unwrap();
    env.settle(&p).unwrap();

    env.transfer(&alice, &p.yes_share_mint, &bob.pubkey(), shares).unwrap();
    let (tokens, cash, usdc) = env.redeem_settled(&p, &bob, true, shares);
    assert!(tokens + cash + usdc + SWAP_DUST_UNITS >= 10 * ONE - ONE / 100, "{tokens} + {cash} + {usdc}");
    let owner = alice.pubkey();
    assert_fails(env.try_redeem_settled_as(&p, &alice, &owner, true, 1, &owner));
}
