//! Pool creation.

use crate::base::*;
use outcome_yield_pool::state::PoolError;
use outcome_yield_pool::state::CASH_MINT;
use solana_signer::Signer;
use spl_associated_token_account_interface::instruction::create_associated_token_account_idempotent;

#[test]
fn create_pool_records_the_market_identity() {
    let env = Env::new();
    let p = env.pool;
    let s = env.pool_state(&p);

    assert_eq!(s.market, p.market.market);
    assert_eq!(s.yes_mint, p.market.yes_mint);
    assert_eq!(s.no_mint, p.market.no_mint);
}

#[test]
fn pool_token_accounts_are_owned_by_the_pool_under_the_right_programs() {
    let env = Env::new();
    let p = env.pool;
    for (account, program) in [(p.pool_yes, TOKEN_2022), (p.pool_no, TOKEN_2022)] {
        let a = env.svm.get_account(&account).unwrap();
        assert_eq!(a.owner, program, "{account}");
        assert_eq!(env.token_account_info(&account).1, p.pool, "{account} is not the pool's");
    }
}

#[test]
fn share_mints_carry_three_more_decimals_than_cash() {
    let env = Env::new();
    assert_eq!(env.decimals(&env.pool.yes_share_mint), CASH_DECIMALS + 3);
    assert_eq!(env.decimals(&env.pool.no_share_mint), CASH_DECIMALS + 3);
    assert_eq!(env.total_shares(&env.pool, true), 0);
}

#[test]
fn pool_address_is_fixed() {
    let env = Env::new();
    assert_eq!(env.pool.pool, Env::pool_pda());
}

#[test]
fn the_vault_cannot_get_a_second_pool() {
    let mut env = Env::new();
    let market = env.pool.market;
    assert_fails(env.create_pool(&market));
    let other = env.create_market();
    assert_fails(env.create_pool(&other));
}

#[test]
fn nobody_can_block_the_pool_by_creating_its_accounts_first() {
    let mut env = Env::bare();
    let market = env.create_market();

    // The pool's addresses are public before it exists. Anyone can create an associated token account for any address
    // and send lamports to any address.
    let griefer = env.user();
    let (_, pool) = env.create_pool_ix(&griefer.pubkey(), &market);
    let accounts = [(market.yes_mint, TOKEN_2022), (market.no_mint, TOKEN_2022)];
    let ixs: Vec<_> = accounts
        .iter()
        .map(|(mint, program)| create_associated_token_account_idempotent(&griefer.pubkey(), &pool.pool, mint, program))
        .collect();
    env.send_as(&griefer, &ixs).unwrap();
    for pda in [pool.pool, pool.yes_share_mint, pool.no_share_mint] {
        env.svm.airdrop(&pda, 1_000_000).unwrap();
    }

    let created = env.create_pool(&market).unwrap();
    assert_eq!(created.pool, pool.pool);
    let (alice, bob) = (env.user(), env.user());
    let shares = env.deposit(&created, &alice, true, 10 * ONE);
    env.deposit(&created, &bob, false, 10 * ONE);
    assert_eq!(env.redeem(&created, &alice, true, shares), 10 * ONE, "back in full");
}

#[test]
fn only_the_upgrade_authority_can_create_the_pool() {
    // A program is not invocable in the slot it is deployed in, so the first caller cannot be trusted to be the
    // deployer. Anyone else creating the pool, for a market of their choosing, is refused.
    let mut env = Env::bare();
    let market = env.create_market();
    let squatter = env.user();
    assert_pool_err(env.create_pool_as(&squatter, &market), PoolError::Unauthorized);

    env.create_pool(&market).unwrap();
}

#[test]
fn create_pool_rejects_an_account_predict_does_not_own() {
    let mut env = Env::bare();
    let mut market = env.create_market();
    market.market = CASH_MINT;
    assert_pool_err(env.create_pool(&market), PoolError::NotPredictMarket);
}

#[test]
fn wrong_outcome_mint_is_rejected() {
    let mut env = Env::bare();
    let other_market = env.create_market();
    let market = env.create_market();
    let admin = env.admin.insecure_clone();
    let (ix, pool) = env.create_pool_ix(&admin.pubkey(), &market);
    let ix = swap_account(ix, &market.yes_mint, &other_market.yes_mint);
    let ix = swap_account(ix, &pool.pool_yes, &ata(&pool.pool, &other_market.yes_mint));
    assert_pool_err(env.send_as(&admin, &[ix]), PoolError::OutcomeMintMismatch);
}
