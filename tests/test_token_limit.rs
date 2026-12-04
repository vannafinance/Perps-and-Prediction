//! The per-margin token limit: how many allowed tokens one margin may hold at once.
//!
//! `initialize_protocol` sets the limit (`max_tokens_per_margin`), and every margin counts only the tokens it holds:
//! the ones it deposited, borrowed or moved through `margin_execute`. Taking on one more than the limit fails,
//! emptying a vault frees its slot, and a liquidation passes only the held tokens' accounts. The limit moves from 1 to
//! the allow-list size and is never off.
mod common;

use anchor_lang::prelude::*;
use anchor_lang::solana_program::clock::Clock;
use anchor_lang::solana_program::instruction::{AccountMeta, Instruction};
use common::*;
use litesvm::types::TransactionResult;
use litesvm::LiteSVM;
use solana_keypair::Keypair;
use solana_signer::Signer as SvmSigner;
use vanna_credit_layer::constants::{MAX_ASSETS, MAX_TOTAL_POSITIONS};
use vanna_credit_layer::errors::VannaError;
use vanna_credit_layer::events::{Borrowed, ConfigUpdated};
use vanna_credit_layer::state::protocol_config::ConfigUpdate;

const USDC: u64 = 1_000_000;
const SOL: u64 = 1_000_000_000;
const EXTRA_TOKENS: u8 = 6;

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

fn compute_budget() -> Instruction {
    let mut data = vec![2u8];
    data.extend_from_slice(&1_400_000u32.to_le_bytes());
    Instruction { program_id: pubkey!("ComputeBudget111111111111111111111111111111"), accounts: vec![], data }
}

impl Env {
    fn mints(&self) -> Vec<Pubkey> {
        let mut mints = vec![self.usdc, self.sol];
        mints.extend(&self.extra);
        mints
    }

    fn admin_send(&mut self, ix: Instruction) -> TransactionResult {
        let admin = self.admin.insecure_clone();
        send(&mut self.svm, &admin, &[ix], &[])
    }

    fn set_limit(&mut self, max: u8) {
        let a = self.admin.pubkey();
        self.admin_send(ix_admin_set_token_limit(&a, max)).expect("set the token limit");
    }

    fn new_user(&mut self) -> (Keypair, Pubkey) {
        let user = funded_keypair(&mut self.svm);
        let u = user.pubkey();
        send(&mut self.svm, &user, &[ix_user_create_margin(&u, &u)], &[]).unwrap();
        (user, margin_pda(&u).0)
    }

    fn deposit(&mut self, user: &Keypair, mint: &Pubkey, amount: u64) -> TransactionResult {
        let u = user.pubkey();
        let admin = self.admin.insecure_clone();
        mint_to_wallet(&mut self.svm, &admin, mint, &admin, &u, amount);
        // A new token joining a margin that owes something is valued as a close-out would.
        let mut ix = ix_user_deposit_collateral(&u, &margin_pda(&u).0, mint, amount);
        ix.accounts.extend(with_oracles(held_groups(&self.svm, &u, &self.mints()), &self.oracles));
        send(&mut self.svm, user, &[compute_budget(), ix], &[])
    }

    /// Withdraws to the owner's wallet, listing the margin's other non-empty vaults.
    fn withdraw(&mut self, user: &Keypair, mint: &Pubkey, amount: u64) -> TransactionResult {
        let u = user.pubkey();
        let (groups, tokens) = listed_groups(&self.svm, &u, &self.mints(), Some(mint), None, &[]);
        let ix = ix_user_withdraw_collateral_listed(&u, &margin_pda(&u).0, mint, &anchor_spl::token::ID, amount, 0, &with_oracles(groups, &self.oracles), tokens);
        let wallet = ix_create_vault(&u, &u, mint, &anchor_spl::token::ID);
        send_v0(&mut self.svm, user, &[compute_budget(), wallet, ix]).0
    }

    fn borrow_ix(&self, user: &Keypair, mint: &Pubkey, amount: u64) -> Instruction {
        let u = user.pubkey();
        let (groups, tokens) = listed_groups(&self.svm, &u, &self.mints(), Some(mint), Some(mint), &[]);
        ix_user_borrow_listed(&u, &margin_pda(&u).0, mint, amount, u128::MAX, &with_oracles(groups, &self.oracles), tokens)
    }

    fn borrow(&mut self, user: &Keypair, mint: &Pubkey, amount: u64) -> TransactionResult {
        let ix = self.borrow_ix(user, mint, amount);
        send_v0(&mut self.svm, user, &[compute_budget(), ix]).0
    }

    /// The health factor a borrow of `amount` USDC would leave, without sending it.
    fn borrow_health(&mut self, user: &Keypair, amount: u64) -> u128 {
        let ix = self.borrow_ix(user, &self.usdc.clone(), amount);
        let meta = simulate_v0(&mut self.svm, user, &[compute_budget(), ix]);
        event::<Borrowed>(&meta.logs).borrow_health_factor_wad
    }

    /// Sends `amount` of `mint` straight to the margin's vault, from a stranger: no Vanna instruction involved.
    fn donate(&mut self, margin: &Pubkey, mint: &Pubkey, amount: u64) {
        let stranger = funded_keypair(&mut self.svm);
        let s = stranger.pubkey();
        let admin = self.admin.insecure_clone();
        let source = mint_to_wallet(&mut self.svm, &admin, mint, &admin, &s, amount);
        let ixs = [
            ix_create_vault(&s, margin, mint, &anchor_spl::token::ID),
            spl_token_interface::instruction::transfer(&spl_token_interface::ID, &source, &margin_vault_ata(margin, mint), &s, &[], amount).unwrap(),
        ];
        send(&mut self.svm, &stranger, &ixs, &[]).unwrap();
    }

    /// The mints the margin holds, in allow-list order.
    fn held(&self, user: &Keypair) -> Vec<Pubkey> {
        let margin = fetch_margin(&self.svm, &user.pubkey());
        let held = margin.held_tokens();
        self.mints().into_iter().filter(|mint| held.holds(fetch_asset_config(&self.svm, mint).asset_index)).collect()
    }

    fn set_sol_price(&mut self, price: i64) {
        let now = self.svm.get_sysvar::<Clock>().unix_timestamp;
        set_pyth(&mut self.svm, WSOL_FEED, price, -8, now);
    }

    /// A liquidator with 10,000 USDC close-outs the margin, passing `groups` as its position accounts.
    fn liquidate(&mut self, user: &Keypair, groups: &[AccountMeta]) -> (TransactionResult, usize) {
        let liquidator = funded_keypair(&mut self.svm);
        let l = liquidator.pubkey();
        let admin = self.admin.insecure_clone();
        let usdc = self.usdc;
        mint_to_wallet(&mut self.svm, &admin, &usdc, &admin, &l, 10_000 * USDC);
        let mints = self.mints();
        let mut ixs = close_out_ixs(&self.svm, &l, &user.pubkey(), &mints, &self.oracles);
        let settlement = close_out_accounts(&self.svm, &l, &user.pubkey(), &mints);
        ixs.pop();
        ixs.push(ix_public_liquidate(&l, &margin_pda(&user.pubkey()).0, groups, &settlement, &self.oracles));
        send_v0(&mut self.svm, &liquidator, &ixs)
    }
}

#[test]
fn a_protocol_starts_with_its_limit_and_cannot_start_without_one() {
    let env = setup();
    assert_eq!(fetch_protocol_config(&env.svm).max_tokens_per_margin, TEST_TOKEN_LIMIT, "set by initialize_protocol");
    let mut svm = setup_svm();
    let admin = funded_keypair(&mut svm);
    let a = admin.pubkey();
    set_upgrade_authority(&mut svm, &a);
    for bad in [0, MAX_ASSETS as u8 + 1] {
        let ix = ix_initialize_protocol_limited(&a, &Pubkey::new_unique(), &a, MAX_TOTAL_POSITIONS as u8, 3, bad);
        assert_vanna_error(send(&mut svm, &admin, &[ix], &[]), VannaError::InvalidRiskParameters);
    }
    let ix = ix_initialize_protocol_limited(&a, &Pubkey::new_unique(), &a, MAX_TOTAL_POSITIONS as u8, 3, 6);
    send(&mut svm, &admin, &[ix], &[]).expect("6, as on mainnet");
    assert_eq!(fetch_protocol_config(&svm).max_tokens_per_margin, 6);
}

#[test]
fn only_the_admin_sets_the_limit_and_it_is_at_most_the_allow_list_size() {
    let mut env = setup();
    let stranger = funded_keypair(&mut env.svm);
    let s = stranger.pubkey();
    assert_vanna_error(send(&mut env.svm, &stranger, &[ix_admin_set_token_limit(&s, 4)], &[]), VannaError::Unauthorized);
    let a = env.admin.pubkey();
    assert_vanna_error(env.admin_send(ix_admin_set_token_limit(&a, MAX_ASSETS as u8 + 1)), VannaError::InvalidRiskParameters);
    let meta = env.admin_send(ix_admin_set_token_limit(&a, 3)).expect("a lower limit");
    let set = event::<ConfigUpdated>(&meta.logs);
    assert_eq!((set.update, set.target), (ConfigUpdate::TokenLimit { max_tokens: 3 }, Pubkey::default()));
    // Never off: a close-out lists every token a margin holds, so the limit is what bounds it.
    assert_vanna_error(env.admin_send(ix_admin_set_token_limit(&a, 0)), VannaError::InvalidRiskParameters);
    env.admin_send(ix_admin_set_token_limit(&a, 1)).expect("the lowest limit");
    assert_eq!(fetch_protocol_config(&env.svm).max_tokens_per_margin, 1);
}

#[test]
fn a_new_margin_holds_at_most_the_limit() {
    let mut env = setup();
    env.set_limit(3);
    let (user, _) = env.new_user();
    let (usdc, sol, a, b) = (env.usdc, env.sol, env.extra[0], env.extra[1]);
    env.deposit(&user, &usdc, 100 * USDC).expect("first token");
    env.deposit(&user, &sol, SOL).expect("second token");
    env.deposit(&user, &a, 100 * USDC).expect("third token");
    assert_vanna_error(env.deposit(&user, &b, 100 * USDC), VannaError::TooManyTokensHeld);
    env.deposit(&user, &sol, SOL).expect("more of a held token takes no new slot");
    assert_eq!(env.held(&user), [usdc, sol, a]);
}

#[test]
fn emptying_a_vault_frees_its_slot() {
    let mut env = setup();
    env.set_limit(2);
    let (user, _) = env.new_user();
    let (sol, a, b) = (env.sol, env.extra[0], env.extra[1]);
    env.deposit(&user, &sol, SOL).unwrap();
    env.deposit(&user, &a, 100 * USDC).unwrap();
    assert_vanna_error(env.deposit(&user, &b, 100 * USDC), VannaError::TooManyTokensHeld);
    env.withdraw(&user, &a, 40 * USDC).expect("part of it");
    assert_eq!(env.held(&user), [sol, a], "a vault with something left stays held");
    env.withdraw(&user, &a, 60 * USDC).expect("the rest");
    assert_eq!(env.held(&user), [sol]);
    env.deposit(&user, &b, 100 * USDC).expect("the freed slot");
    assert_eq!(env.held(&user), [sol, b]);
}

#[test]
fn a_borrow_lands_in_the_margin_and_takes_a_slot() {
    let mut env = setup();
    env.set_limit(2);
    let (user, _) = env.new_user();
    let (usdc, sol, a) = (env.usdc, env.sol, env.extra[0]);
    env.deposit(&user, &sol, SOL).unwrap();
    env.deposit(&user, &a, 100 * USDC).unwrap();
    assert_vanna_error(env.borrow(&user, &usdc, 50 * USDC), VannaError::TooManyTokensHeld);
    env.set_limit(3);
    env.borrow(&user, &usdc, 50 * USDC).expect("room for USDC");
    assert_eq!(env.held(&user), [usdc, sol, a]);
    env.withdraw(&user, &usdc, 50 * USDC).expect("take the loan out");
    assert_eq!(env.held(&user), [sol, a], "the empty USDC vault no longer counts against the limit");
}

#[test]
fn tokens_sent_to_a_margin_do_not_count_and_take_no_slot() {
    let mut env = setup();
    env.set_limit(2);
    let (user, margin) = env.new_user();
    let (sol, a, b) = (env.sol, env.extra[0], env.extra[1]);
    env.deposit(&user, &sol, SOL).unwrap();
    let before = env.borrow_health(&user, 100 * USDC);
    env.donate(&margin, &a, 10_000 * USDC);
    assert_eq!(env.borrow_health(&user, 100 * USDC), before, "a donation adds no borrowing power");
    assert_vanna_error(env.borrow(&user, &env.usdc.clone(), 5_000 * USDC), VannaError::HealthFactorTooLow);
    env.deposit(&user, &b, 100 * USDC).expect("the donation took no slot");
    assert_eq!(env.held(&user), [sol, b]);
    assert_eq!(token_balance(&env.svm, &margin_vault_ata(&margin, &a)), 10_000 * USDC, "it still sits in the vault");

    // A liquidation does not read it, so it cannot be seized either.
    let groups = held_groups(&env.svm, &user.pubkey(), &env.mints());
    assert_eq!(groups.len(), 2 * 2, "SOL and B, no debt yet");
}

#[test]
fn an_owner_adopts_a_received_token_by_depositing_it() {
    let mut env = setup();
    // Room for SOL, A, and the USDC a (simulated) borrow would bring in.
    env.set_limit(3);
    let (user, margin) = env.new_user();
    let (sol, a) = (env.sol, env.extra[0]);
    env.deposit(&user, &sol, SOL).unwrap();
    env.donate(&margin, &a, 1_000 * USDC);
    let before = env.borrow_health(&user, 100 * USDC);
    env.deposit(&user, &a, 1).expect("deposit one unit of the received token");
    assert_eq!(env.held(&user), [sol, a]);
    assert!(env.borrow_health(&user, 100 * USDC) > before, "the whole vault counts once the token is held");
}

#[test]
fn a_fresh_margin_ignores_what_was_sent_before_its_first_deposit() {
    let mut env = setup();
    env.set_limit(2);
    let user = funded_keypair(&mut env.svm);
    let u = user.pubkey();
    let margin = margin_pda(&u).0;
    // Vault addresses are predictable: a griefer funds four of them, before and after the margin exists.
    for mint in [env.extra[0], env.extra[1]] {
        env.donate(&margin, &mint, 1);
    }
    send(&mut env.svm, &user, &[ix_user_create_margin(&u, &u)], &[]).unwrap();
    for mint in [env.extra[2], env.extra[3]] {
        env.donate(&margin, &mint, 1);
    }
    let (sol, b) = (env.sol, env.extra[4]);
    env.deposit(&user, &sol, SOL).expect("first");
    env.deposit(&user, &b, 100 * USDC).expect("second");
    assert_eq!(env.held(&user), [sol, b]);
    assert_eq!(held_groups(&env.svm, &u, &env.mints()).len(), 2 * 2, "a liquidation reads the two held tokens only");
}

#[test]
fn a_close_out_reads_only_the_held_tokens_and_releases_what_it_empties() {
    let mut env = setup();
    env.set_limit(4);
    let (user, _) = env.new_user();
    let (usdc, sol, a) = (env.usdc, env.sol, env.extra[0]);
    env.deposit(&user, &sol, SOL).unwrap();
    env.deposit(&user, &a, 50 * USDC).unwrap();
    env.borrow(&user, &usdc, 190 * USDC).expect("borrow against $250");
    env.withdraw(&user, &usdc, 190 * USDC).expect("take the loan out: 250 / 190 = 1.32");
    assert_eq!(env.held(&user), [sol, a]);
    env.set_sol_price(WSOL_PRICE / 2);

    let every = margin_groups(&env.svm, &user.pubkey(), &env.mints());
    let (refused, _) = env.liquidate(&user, &every);
    assert_vanna_error(refused, VannaError::IncompletePositionAccounts);

    let held = close_out_groups(&env.svm, &user.pubkey(), &env.mints());
    assert_eq!(held.len(), 2 * 2 + 3, "two held tokens and the USDC debt");
    let (out, locks) = env.liquidate(&user, &held);
    out.unwrap_or_else(|e| panic!("close-out refused: {:#?}", e.meta.logs));
    println!("close-out of a tracked margin, {} tokens allowed, 2 held: {locks} accounts", env.mints().len());
    let margin = margin_pda(&user.pubkey()).0;
    assert_eq!(token_balance(&env.svm, &margin_vault_ata(&margin, &a)), 0, "all of A was seized");
    assert_eq!(token_balance(&env.svm, &margin_vault_ata(&margin, &sol)), 0, "and all of the SOL");
    assert!(env.held(&user).is_empty(), "the emptied vaults are released");
    assert_eq!(fetch_margin(&env.svm, &user.pubkey()).debt_count, 0, "$150 against $200: repaid in part, the rest written off");
}

#[test]
fn lowering_the_limit_leaves_a_margin_working_with_what_it_holds() {
    let mut env = setup();
    env.set_limit(3);
    let (user, _) = env.new_user();
    let (usdc, sol, a, b) = (env.usdc, env.sol, env.extra[0], env.extra[1]);
    env.deposit(&user, &sol, SOL).unwrap();
    env.deposit(&user, &a, 100 * USDC).unwrap();
    env.deposit(&user, &b, 100 * USDC).unwrap();
    env.set_limit(1);
    env.deposit(&user, &sol, SOL).expect("more of a held token");
    assert_vanna_error(env.borrow(&user, &usdc, 10 * USDC), VannaError::TooManyTokensHeld);
    env.withdraw(&user, &b, 100 * USDC).expect("withdraw");
    env.withdraw(&user, &a, 100 * USDC).expect("withdraw");
    assert_eq!(env.held(&user), [sol]);
    assert_vanna_error(env.deposit(&user, &a, USDC), VannaError::TooManyTokensHeld);
}

#[test]
fn putting_a_token_back_on_the_allow_list_cannot_push_a_margin_past_the_limit() {
    let mut env = setup();
    env.set_limit(2);
    let (user, _) = env.new_user();
    let (sol, a, b) = (env.sol, env.extra[0], env.extra[1]);
    env.deposit(&user, &sol, SOL).unwrap();
    env.deposit(&user, &a, 100 * USDC).unwrap();
    let ad = env.admin.pubkey();
    env.admin_send(ix_admin_set_token_allowed(&ad, &a, false)).unwrap();
    assert_vanna_error(env.deposit(&user, &b, 100 * USDC), VannaError::TooManyTokensHeld);
    env.admin_send(ix_admin_set_token_allowed(&ad, &a, true)).unwrap();
    let held = env.held(&user);
    assert!(held.len() <= 2, "the limit bounds what a close-out lists, yet the margin now holds {} tokens", held.len());
}

#[test]
fn a_held_token_taken_off_the_allow_list_keeps_its_slot_until_withdrawn() {
    let mut env = setup();
    env.set_limit(2);
    let (user, _) = env.new_user();
    let (sol, a, b) = (env.sol, env.extra[0], env.extra[1]);
    env.deposit(&user, &sol, SOL).unwrap();
    env.deposit(&user, &a, 100 * USDC).unwrap();
    let ad = env.admin.pubkey();
    env.admin_send(ix_admin_set_token_allowed(&ad, &a, false)).unwrap();
    assert_vanna_error(env.deposit(&user, &b, 100 * USDC), VannaError::TooManyTokensHeld);
    env.withdraw(&user, &a, 100 * USDC).expect("A counts for nothing, so its owner can always take it out");
    env.deposit(&user, &b, 100 * USDC).expect("and then its slot is free");
    assert_eq!(env.held(&user).len(), 2);
}

#[test]
/// The largest close-out mainnet allows (token limit 6, two debts): six held tokens and two debts in tokens the margin no
/// longer holds, so every debt brings its own reserve, position, mint, account and vault. A solvent close-out with the
/// treasury fee is the longest path. It must fit Solana's 64 accounts and 1.4M compute units in one transaction.
fn a_close_out_at_the_mainnet_limit_fits_one_transaction() {
    let mut env = setup();
    env.set_limit(6);
    let (usdc, sol, extra) = (env.usdc, env.sol, env.extra.clone());
    let lender = funded_keypair(&mut env.svm);
    let admin = env.admin.insecure_clone();
    mint_to_wallet(&mut env.svm, &admin, &sol, &admin, &lender.pubkey(), 100 * SOL);
    send(&mut env.svm, &lender, &[ix_lender_supply(&lender.pubkey(), &sol, 100 * SOL, 1)], &[]).unwrap();

    let (user, margin) = env.new_user();
    for mint in &extra[..5] {
        env.deposit(&user, mint, 1_000 * USDC).unwrap();
    }
    // $5,000 of collateral; each loan is taken out so its token frees its slot.
    env.borrow(&user, &usdc, 2_500 * USDC).expect("borrow USDC");
    env.withdraw(&user, &usdc, 2_500 * USDC).expect("take the USDC out");
    env.borrow(&user, &sol, 5 * SOL).expect("borrow SOL");
    env.withdraw(&user, &sol, 5 * SOL).expect("take the SOL out");
    env.deposit(&user, &extra[5], 1_000 * USDC).expect("the sixth held token");
    assert_eq!(env.held(&user), extra, "six held tokens, none of them a debt token");
    assert_eq!(fetch_margin(&env.svm, &user.pubkey()).debt_count, 2);

    // SOL to $600: $6,000 against 2,500 + 3,000 = $5,500 is 1.09, under the 1.1 line but solvent.
    env.set_sol_price(WSOL_PRICE * 3);
    let liquidator = funded_keypair(&mut env.svm);
    let l = liquidator.pubkey();
    mint_to_wallet(&mut env.svm, &admin, &usdc, &admin, &l, 10_000 * USDC);
    mint_to_wallet(&mut env.svm, &admin, &sol, &admin, &l, 10 * SOL);
    let mints = env.mints();
    let ixs = close_out_ixs(&env.svm, &l, &user.pubkey(), &mints, &env.oracles);
    let (out, locks) = send_v0(&mut env.svm, &liquidator, &ixs);
    let meta = out.unwrap_or_else(|e| panic!("close-out refused: {:#?}", e.meta.logs));
    println!("mainnet-limit close-out, 6 held tokens and 2 debts: {locks} accounts, {} compute units", meta.compute_units_consumed);
    assert!(locks <= 64, "{locks} accounts is above Solana's 64");
    assert!(meta.compute_units_consumed < 1_400_000);
    for mint in &extra {
        assert_eq!(token_balance(&env.svm, &margin_vault_ata(&margin, mint)), 0, "every held token is seized");
        assert_eq!(token_balance(&env.svm, &get_associated_token_address(&l, mint)), 1_000 * USDC);
    }
    assert_eq!(fetch_margin(&env.svm, &user.pubkey()).debt_count, 0, "both debts repaid in full");
    assert!(env.held(&user).is_empty());
}
