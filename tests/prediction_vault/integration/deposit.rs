//! Deposits and share pricing.

use crate::base::*;
use outcome_yield_pool::state::PoolError;
use solana_signer::Signer;

#[test]
fn first_deposit_mints_virtual_shares_per_token() {
    let mut env = Env::new();
    let p = env.pool;
    let alice = env.user();
    let shares = env.deposit(&p, &alice, true, 100 * ONE);

    assert_eq!(shares, 100 * ONE * V_SHARES);
    assert_eq!(env.dangling(&p, true), 100 * ONE);
    assert_eq!(env.outcome_of(&p, &alice.pubkey(), true), 0);
    assert_eq!(env.shares_of(&p, &alice.pubkey(), true), shares);
}

#[test]
fn deposit_is_priced_against_assets_before_it_arrived() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob, carol, donor) = (env.user(), env.user(), env.user(), env.user());
    env.deposit(&p, &alice, true, 100 * ONE);
    env.deposit(&p, &bob, false, 100 * ONE);
    env.mint_outcome_tokens(&donor, &p.market, 5 * ONE);
    env.transfer(&donor, &p.market.yes_mint, &p.pool, 5 * ONE).unwrap();

    let expected = env.preview_deposit(&p, true, 50 * ONE);
    let shares = env.deposit(&p, &carol, true, 50 * ONE);
    assert_eq!(shares, expected);
    assert!(shares < 50 * ONE * V_SHARES, "a later depositor pays for what the pool gained before");
}

#[test]
fn deposit_can_credit_another_account() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, receiver) = (env.user(), env.user());
    env.mint_outcome_tokens(&alice, &p.market, 7 * ONE);
    let shares = env.try_deposit_as(&p, &alice, false, 7 * ONE, &receiver.pubkey()).unwrap();

    assert_eq!(env.shares_of(&p, &receiver.pubkey(), false), shares);
    assert_eq!(env.shares_of(&p, &alice.pubkey(), false), 0);
}

#[test]
fn zero_deposit_is_rejected() {
    let mut env = Env::new();
    let p = env.pool;
    let alice = env.user();
    env.mint_outcome_tokens(&alice, &p.market, ONE);
    assert_pool_err(env.try_deposit_as(&p, &alice, true, 0, &alice.pubkey()), PoolError::ZeroAmount);
}

#[test]
fn deposit_cannot_exceed_balance() {
    let mut env = Env::new();
    let p = env.pool;
    let alice = env.user();
    env.mint_outcome_tokens(&alice, &p.market, ONE);
    assert_fails(env.try_deposit_as(&p, &alice, true, ONE + 1, &alice.pubkey()));
}

#[test]
fn depositing_the_other_sides_mint_is_rejected() {
    let mut env = Env::new();
    let p = env.pool;
    let alice = env.user();
    env.mint_outcome_tokens(&alice, &p.market, ONE);
    env.ensure_ata(&alice.pubkey(), &p.yes_share_mint);
    // Claim YES but hand over the NO mint.
    let ix = env.deposit_ix(&p, &alice.pubkey(), true, ONE, &alice.pubkey());
    let ix = swap_account(ix, &p.market.yes_mint, &p.market.no_mint);
    assert_pool_err(env.send_as(&alice, &[ix]), PoolError::OutcomeMintMismatch);
}

#[test]
fn another_markets_tokens_cannot_be_deposited() {
    let mut env = Env::new();
    let p = env.pool;
    let other = env.create_market();
    let alice = env.user();
    env.mint_outcome_tokens(&alice, &other, ONE);
    env.ensure_ata(&alice.pubkey(), &p.yes_share_mint);
    let ix = env.deposit_ix(&p, &alice.pubkey(), true, ONE, &alice.pubkey());
    let ix = swap_account(ix, &p.market.yes_mint, &other.yes_mint);
    let ix = swap_account(ix, &ata(&alice.pubkey(), &p.market.yes_mint), &ata(&alice.pubkey(), &other.yes_mint));
    assert_pool_err(env.send_as(&alice, &[ix]), PoolError::OutcomeMintMismatch);
}

#[test]
fn shares_for_one_side_cannot_be_minted_into_the_other() {
    let mut env = Env::new();
    let p = env.pool;
    let alice = env.user();
    env.mint_outcome_tokens(&alice, &p.market, ONE);
    env.ensure_ata(&alice.pubkey(), &p.no_share_mint);
    let ix = env.deposit_ix(&p, &alice.pubkey(), true, ONE, &alice.pubkey());
    let ix = swap_account(ix, &p.yes_share_mint, &p.no_share_mint);
    let ix = swap_account(ix, &ata(&alice.pubkey(), &p.yes_share_mint), &ata(&alice.pubkey(), &p.no_share_mint));
    assert_pool_err(env.send_as(&alice, &[ix]), PoolError::AccountMismatch);
}

#[test]
fn deposit_cannot_be_priced_against_another_pools_tokens() {
    // Pricing reads the pool's own account for the side; pointing it at a richer pool's would mint cheap shares.
    let mut env = Env::new();
    let p = env.pool;
    let rich = env.create_market_and_pool();
    let (alice, bob, carol) = (env.user(), env.user(), env.user());
    env.deposit(&rich, &alice, true, 50 * ONE);
    env.deposit(&rich, &bob, false, 50 * ONE);

    env.mint_outcome_tokens(&carol, &p.market, ONE);
    env.ensure_ata(&carol.pubkey(), &p.yes_share_mint);
    let ix = env.deposit_ix(&p, &carol.pubkey(), true, ONE, &carol.pubkey());
    assert_pool_err(env.send_as(&carol, &[swap_account(ix, &p.pool_yes, &rich.pool_yes)]), PoolError::AccountMismatch);
}

#[test]
fn donated_tokens_accrue_to_existing_holders() {
    // Solana has no receive hook, so a plain transfer into the pool is a donation to that side.
    let mut env = Env::new();
    let p = env.pool;
    let (alice, donor) = (env.user(), env.user());
    let shares = env.deposit(&p, &alice, true, 10 * ONE);
    env.mint_outcome_tokens(&donor, &p.market, 5 * ONE);
    env.transfer(&donor, &p.market.yes_mint, &p.pool, 5 * ONE).unwrap();

    let paid = env.redeem(&p, &alice, true, shares);
    assert!(paid > 10 * ONE && paid <= 15 * ONE);
}

#[test]
fn a_deposit_emits_what_it_credited() {
    // Solidity: `testDepositEmitsEvent`.
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob) = (env.user(), env.user());
    env.mint_outcome_tokens(&alice, &p.market, 3 * ONE);
    let ixs = [
        env.create_ata_ix(&bob.pubkey(), &p.no_share_mint),
        env.deposit_ix(&p, &alice.pubkey(), false, 3 * ONE, &bob.pubkey()),
    ];
    let admin = env.admin.insecure_clone();
    let meta = env.send(&admin, &ixs, &[&alice]).unwrap();
    let e: outcome_yield_pool::state::Deposit = event(&meta.logs);
    assert_eq!((e.pool, e.is_yes, e.caller, e.to), (p.pool, false, alice.pubkey(), bob.pubkey()));
    assert_eq!((e.assets, e.shares), (3 * ONE, env.shares_of(&p, &bob.pubkey(), false)));
    assert_eq!(e.shares, 3 * ONE * V_SHARES, "a first deposit mints VIRTUAL_SHARES per unit");
}
