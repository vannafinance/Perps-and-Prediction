mod common;

use anchor_lang::prelude::*;
use anchor_lang::solana_program::clock::Clock;
use anchor_lang::solana_program::instruction::{AccountMeta, Instruction};
use common::*;
use litesvm::types::TransactionResult;
use litesvm::LiteSVM;
use solana_keypair::Keypair;
use solana_signer::Signer as SvmSigner;
use vanna_credit_layer::constants::{ALL_TOKENS, MAX_TOTAL_POSITIONS};
use vanna_credit_layer::errors::VannaError;
use vanna_credit_layer::events::{Borrowed, CollateralWithdrawn};

const USDC: u64 = 1_000_000;
const SOL: u64 = 1_000_000_000;
const EXTRA_TOKENS: u8 = 12;

struct Env {
    svm: LiteSVM,
    admin: Keypair,
    usdc: Pubkey,
    sol: Pubkey,
    extra: Vec<Pubkey>,
    oracles: Vec<Pubkey>,
}

fn setup() -> Env {
    let mut svm = setup_svm();
    let admin = funded_keypair(&mut svm);
    let a = admin.pubkey();
    set_upgrade_authority(&mut svm, &a);
    send(&mut svm, &admin, &[ix_initialize_protocol_with(&a, &Pubkey::new_unique(), &a, MAX_TOTAL_POSITIONS as u8, 3)], &[]).unwrap();
    let usdc = create_mint(&mut svm, &admin, &a, USDC_DECIMALS);
    let sol = create_mint(&mut svm, &admin, &a, WSOL_DECIMALS);
    for (mint, feed) in [(usdc, USDC_FEED), (sol, WSOL_FEED)] {
        send(&mut svm, &admin, &ix_admin_register_asset(&a, &a, &mint, feed, UNCAPPED, 1_000, 3_600, true), &[]).unwrap();
        send(&mut svm, &admin, &[ix_admin_initialize_reserve(&a, &a, &mint, DEFAULT_RATE_CURVE, 1_000, UNCAPPED, UNCAPPED, 0)], &[]).unwrap();
    }
    let mut oracles = vec![pyth_account(&USDC_FEED), pyth_account(&WSOL_FEED)];
    let mut extra = Vec::new();
    let now = svm.get_sysvar::<Clock>().unix_timestamp;
    for n in 0..EXTRA_TOKENS {
        let feed = [10 + n; 32];
        set_pyth(&mut svm, feed, USDC_PRICE, -8, now);
        let mint = create_mint(&mut svm, &admin, &a, 6);
        send(&mut svm, &admin, &ix_admin_register_asset(&a, &a, &mint, feed, UNCAPPED, 1_000, 3_600, true), &[]).unwrap();
        extra.push(mint);
        oracles.push(pyth_account(&feed));
    }
    let lender = funded_keypair(&mut svm);
    mint_to_wallet(&mut svm, &admin, &usdc, &admin, &lender.pubkey(), 1_000_000 * USDC);
    send(&mut svm, &lender, &[ix_lender_supply(&lender.pubkey(), &usdc, 1_000_000 * USDC, 1)], &[]).unwrap();
    Env { svm, admin, usdc, sol, extra, oracles }
}

impl Env {
    fn mints(&self) -> Vec<Pubkey> {
        let mut mints = vec![self.usdc, self.sol];
        mints.extend(&self.extra);
        mints
    }

    fn user(&mut self, holdings: &[(Pubkey, u64)]) -> (Keypair, Pubkey) {
        let user = funded_keypair(&mut self.svm);
        let u = user.pubkey();
        let margin = margin_pda(&u).0;
        send(&mut self.svm, &user, &[ix_user_create_margin(&u, &u)], &[]).unwrap();
        for (mint, amount) in holdings {
            let admin = self.admin.insecure_clone();
            mint_to_wallet(&mut self.svm, &admin, mint, &admin, &u, *amount);
            send(&mut self.svm, &user, &[ix_user_deposit_collateral(&u, &margin, mint, *amount)], &[]).unwrap();
        }
        (user, margin)
    }

    fn borrow_with(&mut self, user: &Keypair, amount: u64, groups: Vec<AccountMeta>, tokens: u8) -> TransactionResult {
        let u = user.pubkey();
        let ix = ix_user_borrow_listed(&u, &margin_pda(&u).0, &self.usdc, amount, u128::MAX, &with_oracles(groups, &self.oracles), tokens);
        send_v0(&mut self.svm, user, &[ix]).0
    }

    fn full(&self, user: &Keypair) -> Vec<AccountMeta> {
        health_groups(&self.svm, &user.pubkey(), &self.mints(), Some(&self.usdc), Some(&self.usdc))
    }

    fn listed(&self, user: &Keypair) -> (Vec<AccountMeta>, u8) {
        listed_groups(&self.svm, &user.pubkey(), &self.mints(), Some(&self.usdc), Some(&self.usdc), &[])
    }
}

fn compute_budget() -> Instruction {
    let mut data = vec![2u8];
    data.extend_from_slice(&1_400_000u32.to_le_bytes());
    Instruction { program_id: pubkey!("ComputeBudget111111111111111111111111111111"), accounts: vec![], data }
}

fn group(mint: &Pubkey, margin: &Pubkey) -> Vec<AccountMeta> {
    collateral_group_metas(mint, margin)
}

#[test]
fn an_owner_lists_only_the_tokens_it_holds_and_gets_the_same_health() {
    let mut env = setup();
    let sol = env.sol;
    let token = env.extra[7];
    let (user, _) = env.user(&[(sol, 10 * SOL), (token, 500 * USDC)]);
    let full = env.full(&user);
    let (listed, tokens) = env.listed(&user);
    assert_eq!(tokens, 2, "the margin holds SOL and one other token");
    assert_eq!(full.len(), 2 * (1 + usize::from(EXTRA_TOKENS)), "a full list carries every allowed token but the borrowed one");
    assert_eq!(listed.len(), 4);

    let groups = with_oracles(full, &env.oracles);
    let u = user.pubkey();
    let full_ix = ix_user_borrow_listed(&u, &margin_pda(&u).0, &env.usdc, 1_000 * USDC, u128::MAX, &groups, ALL_TOKENS);
    let listed_ix = ix_user_borrow_listed(&u, &margin_pda(&u).0, &env.usdc, 1_000 * USDC, u128::MAX, &with_oracles(listed, &env.oracles), tokens);
    let budget = compute_budget();
    let full_locks = v0_transaction(&mut env.svm, &user, &[budget.clone(), full_ix.clone()]).1;
    let listed_locks = v0_transaction(&mut env.svm, &user, &[budget.clone(), listed_ix.clone()]).1;
    assert!(listed_locks + 2 * usize::from(EXTRA_TOKENS) - 4 <= full_locks);
    let full = simulate_v0(&mut env.svm, &user, &[budget.clone(), full_ix]);
    let full_health = event::<Borrowed>(&full.logs).borrow_health_factor_wad;
    let (out, _) = send_v0(&mut env.svm, &user, &[budget, listed_ix]);
    let meta = out.expect("borrow listing only the held tokens");
    println!(
        "borrow with {} allowed tokens: full list {full_locks} accounts, {} compute units; held tokens only {listed_locks} accounts, {} compute units",
        EXTRA_TOKENS + 2,
        full.compute_units_consumed,
        meta.compute_units_consumed
    );
    assert!(meta.compute_units_consumed < full.compute_units_consumed);
    assert_eq!(event::<Borrowed>(&meta.logs).borrow_health_factor_wad, full_health, "both lists value the margin the same");
}

#[test]
fn leaving_a_held_token_out_only_lowers_health() {
    let mut env = setup();
    let (sol, token) = (env.sol, env.extra[3]);
    let (user, margin) = env.user(&[(sol, SOL), (token, 2_000 * USDC)]);
    // (200 + 8,000) / 8,000 = 1.025 on the SOL alone; (2,200 + 8,000) / 8,000 = 1.275 with both.
    let enough_with_both = 8_000 * USDC;
    let only_sol = group(&sol, &margin);
    assert_vanna_error(env.borrow_with(&user, enough_with_both, only_sol, 1), VannaError::HealthFactorTooLow);
    let (listed, tokens) = env.listed(&user);
    env.borrow_with(&user, enough_with_both, listed, tokens).expect("the full holding covers it");
}

#[test]
fn a_listed_set_must_follow_the_allow_list_once_each() {
    let mut env = setup();
    let (sol, a, b) = (env.sol, env.extra[0], env.extra[1]);
    let (user, margin) = env.user(&[(sol, 10 * SOL), (a, 100 * USDC), (b, 100 * USDC)]);
    let mut twice = group(&sol, &margin);
    twice.extend(group(&sol, &margin));
    assert_vanna_error(env.borrow_with(&user, USDC, twice, 2), VannaError::IncompletePositionAccounts);

    let mut reversed = group(&b, &margin);
    reversed.extend(group(&a, &margin));
    assert_vanna_error(env.borrow_with(&user, USDC, reversed, 2), VannaError::IncompletePositionAccounts);

    let borrowed = group(&env.usdc.clone(), &margin);
    assert_vanna_error(env.borrow_with(&user, USDC, borrowed, 1), VannaError::IncompletePositionAccounts);

    let admin = env.admin.insecure_clone();
    let ad = admin.pubkey();
    send(&mut env.svm, &admin, &[ix_admin_set_token_allowed(&ad, &b, false)], &[]).unwrap();
    assert_vanna_error(env.borrow_with(&user, USDC, group(&b, &margin), 1), VannaError::IncompletePositionAccounts);

    let allowed = fetch_protocol_config(&env.svm).allowed_token_count() as u8;
    assert_vanna_error(env.borrow_with(&user, USDC, group(&sol, &margin), allowed), VannaError::IncompletePositionAccounts);
    assert_vanna_error(env.borrow_with(&user, USDC, group(&sol, &margin), 2), VannaError::IncompletePositionAccounts);

    let mut in_order = group(&sol, &margin);
    in_order.extend(group(&a, &margin));
    env.borrow_with(&user, USDC, in_order, 2).expect("allowed tokens in list order, each once");
}

#[test]
fn debts_can_never_be_left_out_of_a_listed_set() {
    let mut env = setup();
    let sol = env.sol;
    let (user, margin) = env.user(&[(sol, 10 * SOL)]);
    env.borrow_with(&user, 100 * USDC, group(&sol, &margin), 1).unwrap();
    let u = user.pubkey();
    let withdraw = |groups: Vec<AccountMeta>, tokens: u8, oracles: &[Pubkey]| {
        ix_user_withdraw_collateral_listed(&u, &margin, &sol, &anchor_spl::token::ID, SOL, 0, &with_oracles(groups, oracles), tokens)
    };
    let usdc_held = group(&env.usdc.clone(), &margin);
    let ix = withdraw(usdc_held.clone(), 1, &env.oracles);
    assert_vanna_error(send_v0(&mut env.svm, &user, &[ix]).0, VannaError::IncompletePositionAccounts);
    let mut with_debt = usdc_held;
    with_debt.extend(debt_group_metas(&env.usdc.clone(), &margin));
    let ix = withdraw(with_debt, 1, &env.oracles);
    let meta = send_v0(&mut env.svm, &user, &[ix]).0.expect("withdraw listing the held USDC and the debt");
    assert!(event::<CollateralWithdrawn>(&meta.logs).borrow_health_factor_wad > BORROW_LINE_WAD);
}

#[test]
fn a_liquidator_must_still_list_every_allowed_token() {
    let mut env = setup();
    let (sol, token) = (env.sol, env.extra[5]);
    // 1,300 held against 1,000 owed once the loan is out (1.3); SOL at a quarter leaves 1.0, under the 1.1 line.
    let (user, margin) = env.user(&[(sol, 2 * SOL), (token, 900 * USDC)]);
    let (listed, tokens) = env.listed(&user);
    env.borrow_with(&user, 1_000 * USDC, listed, tokens).unwrap();
    let u = user.pubkey();
    let usdc = env.usdc;
    let (held, tokens) = listed_groups(&env.svm, &u, &env.mints(), Some(&usdc), None, &[]);
    let ix = ix_user_withdraw_collateral_listed(&u, &margin, &usdc, &anchor_spl::token::ID, 1_000 * USDC, 0, &with_oracles(held, &env.oracles), tokens);
    let wallet = ix_create_vault(&u, &u, &usdc, &anchor_spl::token::ID);
    send_v0(&mut env.svm, &user, &[wallet, ix]).0.expect("take the loan out of the margin");
    let now = env.svm.get_sysvar::<Clock>().unix_timestamp;
    set_pyth(&mut env.svm, WSOL_FEED, WSOL_PRICE / 4, -8, now);

    let liquidator = funded_keypair(&mut env.svm);
    let l = liquidator.pubkey();
    let admin = env.admin.insecure_clone();
    mint_to_wallet(&mut env.svm, &admin, &env.usdc, &admin, &l, 10_000 * USDC);
    let usdc = env.usdc;
    let needed = [pyth_account(&USDC_FEED), pyth_account(&WSOL_FEED), pyth_account(&[15u8; 32])];
    let mut hiding = group(&sol, &margin);
    hiding.extend(debt_group_metas(&usdc, &margin));
    let settlement = close_out_accounts(&env.svm, &l, &u, &env.mints());
    let ix = ix_public_liquidate(&l, &margin, &hiding, &settlement, &needed);
    assert_vanna_error(send_v0(&mut env.svm, &liquidator, &[ix]).0, VannaError::IncompletePositionAccounts);
    let ixs = close_out_ixs(&env.svm, &l, &u, &env.mints(), &needed);
    let (out, locks) = send_v0(&mut env.svm, &liquidator, &ixs);
    out.unwrap_or_else(|e| panic!("a full list close-outs the margin: {:#?}", e.meta.logs));
    assert_eq!(token_balance(&env.svm, &get_associated_token_address(&l, &token)), 900 * USDC);
    println!("close-out with {} allowed tokens and one debt: {locks} accounts", EXTRA_TOKENS + 2);
}

#[test]
/// As on mainnet, the per-margin token limit is on before any margin opens, so every margin tracks what it holds: a
/// griefer's dust in every allowed token never counts, is never seized, and cannot make a close-out too big to send.
fn a_griefer_donating_dust_of_every_token_cannot_block_or_bloat_a_close_out() {
    let mut svm = setup_svm();
    let admin = funded_keypair(&mut svm);
    let a = admin.pubkey();
    set_upgrade_authority(&mut svm, &a);
    send(&mut svm, &admin, &[ix_initialize_protocol_with(&a, &Pubkey::new_unique(), &a, 14, 3), ix_admin_set_token_limit(&a, 6)], &[]).unwrap();
    let now = svm.get_sysvar::<Clock>().unix_timestamp;
    let mut mints = Vec::new();
    let mut oracles = Vec::new();
    for n in 0..11u8 {
        let feed = [40 + n; 32];
        set_pyth(&mut svm, feed, USDC_PRICE, -8, now);
        let mint = create_mint(&mut svm, &admin, &a, 6);
        let borrowable = n < 3;
        send(&mut svm, &admin, &ix_admin_register_asset(&a, &a, &mint, feed, UNCAPPED, 1_000, 3_600, true), &[]).unwrap();
        if borrowable {
            send(&mut svm, &admin, &[ix_admin_initialize_reserve(&a, &a, &mint, DEFAULT_RATE_CURVE, 1_000, UNCAPPED, UNCAPPED, 0)], &[]).unwrap();
            let lender = funded_keypair(&mut svm);
            mint_to_wallet(&mut svm, &admin, &mint, &admin, &lender.pubkey(), 100_000 * USDC);
            send(&mut svm, &lender, &[ix_lender_supply(&lender.pubkey(), &mint, 100_000 * USDC, 1)], &[]).unwrap();
        }
        mints.push(mint);
        oracles.push(pyth_account(&feed));
    }
    let extra = mint_with_price(&mut svm, &admin, 60, now);
    let twelfth = ix_admin_register_asset(&a, &a, &extra, [60u8; 32], UNCAPPED, 1_000, 3_600, true);
    assert_vanna_error(send(&mut svm, &admin, &twelfth, &[]), VannaError::TooManyAssets);

    let user = funded_keypair(&mut svm);
    let u = user.pubkey();
    let margin = margin_pda(&u).0;
    send(&mut svm, &user, &[ix_user_create_margin(&u, &u)], &[]).unwrap();
    let collateral = mints[10];
    mint_to_wallet(&mut svm, &admin, &collateral, &admin, &u, 1_000 * USDC);
    send(&mut svm, &user, &[ix_user_deposit_collateral(&u, &margin, &collateral, 1_000 * USDC)], &[]).unwrap();
    for mint in &mints[..3] {
        let (groups, tokens) = listed_groups(&svm, &u, &mints, Some(mint), Some(mint), &[]);
        let ix = ix_user_borrow_listed(&u, &margin, mint, 200 * USDC, u128::MAX, &with_oracles(groups, &oracles), tokens);
        send_v0(&mut svm, &user, &[compute_budget(), ix]).0.expect("borrow");
        let (held, tokens) = listed_groups(&svm, &u, &mints, Some(mint), None, &[]);
        let take = ix_user_withdraw_collateral_listed(&u, &margin, mint, &anchor_spl::token::ID, 200 * USDC, 0, &with_oracles(held, &oracles), tokens);
        let wallet = ix_create_vault(&u, &u, mint, &anchor_spl::token::ID);
        send_v0(&mut svm, &user, &[compute_budget(), wallet, take]).0.expect("take the loan out");
    }

    let griefer = funded_keypair(&mut svm);
    let g = griefer.pubkey();
    for mint in &mints {
        let source = mint_to_wallet(&mut svm, &admin, mint, &admin, &g, 1);
        let vault = margin_vault_ata(&margin, mint);
        let ixs = [
            ix_create_vault(&g, &margin, mint, &anchor_spl::token::ID),
            spl_token_interface::instruction::transfer(&spl_token_interface::ID, &source, &vault, &g, &[], 1).unwrap(),
        ];
        send(&mut svm, &griefer, &ixs, &[]).unwrap();
    }

    set_pyth(&mut svm, [50u8; 32], USDC_PRICE / 2, -8, now);
    let liquidator = funded_keypair(&mut svm);
    let l = liquidator.pubkey();
    for debt in &mints[..3] {
        mint_to_wallet(&mut svm, &admin, debt, &admin, &l, 1_000 * USDC);
    }
    let ixs = close_out_ixs(&svm, &l, &u, &mints, &oracles);
    let (out, locks) = send_v0(&mut svm, &liquidator, &ixs);
    let meta = out.unwrap_or_else(|e| panic!("close-out refused: {:#?}", e.meta.logs));
    println!("close-out beside dust in 11 tokens, 3 debts: {locks} accounts, {} compute units", meta.compute_units_consumed);
    assert!(locks <= 64, "{locks} accounts is above Solana's 64");
    // The held vault is seized whole, so the unit donated into it goes with it; dust in tokens the margin does not hold stays.
    assert_eq!(token_balance(&svm, &get_associated_token_address(&l, &collateral)), 1_000 * USDC + 1, "the held collateral is seized");
    assert_eq!(token_balance(&svm, &margin_vault_ata(&margin, &collateral)), 0);
    for mint in &mints[..10] {
        assert_eq!(token_balance(&svm, &margin_vault_ata(&margin, mint)), 1, "the dust never counted and stays");
    }
    assert_eq!(fetch_margin(&svm, &u).debt_count, 0, "the shortfall is written off");
}

fn mint_with_price(svm: &mut LiteSVM, admin: &Keypair, seed: u8, now: i64) -> Pubkey {
    set_pyth(svm, [seed; 32], USDC_PRICE, -8, now);
    create_mint(svm, admin, &admin.pubkey(), 6)
}
