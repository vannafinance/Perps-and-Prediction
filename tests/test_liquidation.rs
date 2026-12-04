//! Liquidation is a full close-out: once a margin's health is at or under the liquidation line (1.1), anyone repays its debts and
//! takes every token it holds.
//!
//! - The whole debt is always repaid: there is no write-off, so lenders never take a loss.
//! - Everything goes to the liquidator, profit or loss: there is no protocol fee. A margin worth less than it owes is
//!   still seized in full, at the liquidator's loss.
mod common;

use anchor_lang::prelude::*;
use anchor_lang::solana_program::clock::Clock;
use anchor_lang::solana_program::instruction::AccountMeta;
use common::*;
use litesvm::types::{TransactionMetadata, TransactionResult};
use litesvm::LiteSVM;
use solana_keypair::Keypair;
use solana_signer::Signer as SvmSigner;
use vanna_credit_layer::constants::UNCAPPED;
use vanna_credit_layer::errors::VannaError;
use vanna_credit_layer::events::{CollateralSeized, DebtRepaid, Liquidated};
use vanna_credit_layer::math::accrue;
use vanna_credit_layer::math::{debt_shares_to_assets_up, lender_total_assets};

const USDC: u64 = 1_000_000;
const SOL: u64 = 1_000_000_000;
const RAY: u64 = 1_000_000;
const RAY_FEED: [u8; 32] = [3u8; 32];

struct Env {
    svm: LiteSVM,
    admin: Keypair,
    usdc: Pubkey,
    sol: Pubkey,
    usdc_price: Pubkey,
    sol_price: Pubkey,
    ray: Option<Pubkey>,
}

fn setup() -> Env {
    let mut svm = setup_svm();
    let admin = funded_keypair(&mut svm);
    let a = admin.pubkey();
    let treasury = Pubkey::new_unique();
    set_upgrade_authority(&mut svm, &a);
    send(&mut svm, &admin, &[ix_initialize_protocol(&a, &treasury, &a, 8)], &[]).unwrap();
    let usdc = create_mint(&mut svm, &admin, &a, USDC_DECIMALS);
    let sol = create_mint(&mut svm, &admin, &a, WSOL_DECIMALS);
    for (mint, feed) in [(usdc, USDC_FEED), (sol, WSOL_FEED)] {
        send(&mut svm, &admin, &ix_admin_register_asset(&a, &a, &mint, feed, UNCAPPED, 1_000, 3_600, true), &[])
            .unwrap();
        send(&mut svm, &admin, &[ix_admin_initialize_reserve(&a, &a, &mint, DEFAULT_RATE_CURVE, 1_000, UNCAPPED, UNCAPPED, 0)], &[])
            .unwrap();
    }
    let (usdc_price, sol_price) = (pyth_account(&USDC_FEED), pyth_account(&WSOL_FEED));
    let now = svm.get_sysvar::<Clock>().unix_timestamp;
    set_price(&mut svm, &usdc_price, USDC_FEED, USDC_PRICE, 0, -8, now);
    set_price(&mut svm, &sol_price, WSOL_FEED, WSOL_PRICE, 0, -8, now);

    let lender = funded_keypair(&mut svm);
    mint_to_wallet(&mut svm, &admin, &usdc, &admin, &lender.pubkey(), 100_000 * USDC);
    mint_to_wallet(&mut svm, &admin, &sol, &admin, &lender.pubkey(), 1_000 * SOL);
    send(&mut svm, &lender, &[ix_lender_supply(&lender.pubkey(), &usdc, 100_000 * USDC, 1)], &[]).unwrap();
    send(&mut svm, &lender, &[ix_lender_supply(&lender.pubkey(), &sol, 1_000 * SOL, 1)], &[]).unwrap();
    Env { svm, admin, usdc, sol, usdc_price, sol_price, ray: None }
}

impl Env {
    fn now(&self) -> i64 {
        self.svm.get_sysvar::<Clock>().unix_timestamp
    }

    fn set_prices(&mut self, sol: i64, ray: i64) {
        let now = self.now();
        let (sol_price, usdc_price) = (self.sol_price, self.usdc_price);
        set_price(&mut self.svm, &sol_price, WSOL_FEED, sol, 0, -8, now);
        set_price(&mut self.svm, &usdc_price, USDC_FEED, USDC_PRICE, 0, -8, now);
        if self.ray.is_some() {
            set_pyth(&mut self.svm, RAY_FEED, ray, -8, now);
        }
    }

    fn set_sol_price(&mut self, sol: i64) {
        self.set_prices(sol, USDC_PRICE);
    }

    /// A $1 collateral token on its own feed: a second kind of collateral to close-out.
    fn add_ray(&mut self) -> Pubkey {
        let a = self.admin.pubkey();
        let admin = self.admin.insecure_clone();
        let now = self.now();
        set_pyth(&mut self.svm, RAY_FEED, USDC_PRICE, -8, now);
        let ray = create_mint(&mut self.svm, &admin, &a, 6);
        let register = ix_admin_register_asset(&a, &a, &ray, RAY_FEED, UNCAPPED, 1_000, 3_600, true);
        send(&mut self.svm, &admin, &register, &[]).unwrap();
        self.ray = Some(ray);
        ray
    }

    fn mints(&self) -> Vec<Pubkey> {
        let mut mints = vec![self.usdc, self.sol];
        mints.extend(self.ray);
        mints
    }

    fn oracles(&self) -> Vec<Pubkey> {
        let mut oracles = vec![self.sol_price, self.usdc_price];
        oracles.extend(self.ray.map(|_| pyth_account(&RAY_FEED)));
        oracles
    }

    fn give(&mut self, owner: &Pubkey, mint: &Pubkey, amount: u64) -> Pubkey {
        let admin = self.admin.insecure_clone();
        mint_to_wallet(&mut self.svm, &admin, mint, &admin, owner, amount)
    }

    fn user(&mut self) -> (Keypair, Pubkey) {
        let user = funded_keypair(&mut self.svm);
        let u = user.pubkey();
        send(&mut self.svm, &user, &[ix_user_create_margin(&u, &u)], &[]).unwrap();
        (user, margin_pda(&u).0)
    }

    fn deposit(&mut self, user: &Keypair, mint: &Pubkey, amount: u64) {
        let u = user.pubkey();
        self.give(&u, mint, amount);
        send(&mut self.svm, user, &[ix_user_deposit_collateral(&u, &margin_pda(&u).0, mint, amount)], &[]).unwrap();
    }

    fn borrow(&mut self, user: &Keypair, mint: &Pubkey, amount: u64) -> TransactionResult {
        let margin = margin_pda(&user.pubkey()).0;
        let groups = health_groups(&self.svm, &user.pubkey(), &self.mints(), Some(mint), Some(mint));
        let ix = ix_user_borrow(&user.pubkey(), &margin, mint, amount, u128::MAX, &with_oracles(groups, &self.oracles()));
        send(&mut self.svm, user, &[ix], &[])
    }

    /// Borrows `amount` of `mint` and takes it out of the margin, so only the other collateral backs the loan.
    fn borrow_out(&mut self, user: &Keypair, mint: &Pubkey, amount: u64) {
        self.borrow(user, mint, amount).unwrap_or_else(|e| panic!("borrow: {:#?}", e.meta.logs));
        let u = user.pubkey();
        self.give(&u, mint, 0);
        let groups = health_groups(&self.svm, &u, &self.mints(), Some(mint), None);
        let withdraw = ix_user_withdraw_collateral(&u, &margin_pda(&u).0, mint, amount, 0, &with_oracles(groups, &self.oracles()));
        send(&mut self.svm, user, &[withdraw], &[]).unwrap_or_else(|e| panic!("withdraw: {:#?}", e.meta.logs));
    }

    /// 10 SOL against `usdc` borrowed and taken out.
    fn sol_borrower(&mut self, usdc: u64) -> (Keypair, Pubkey) {
        let (user, margin) = self.user();
        let sol = self.sol;
        self.deposit(&user, &sol, 10 * SOL);
        let usdc_mint = self.usdc;
        self.borrow_out(&user, &usdc_mint, usdc);
        (user, margin)
    }

    fn liquidator(&mut self, usdc: u64) -> Keypair {
        let liquidator = funded_keypair(&mut self.svm);
        let usdc_mint = self.usdc;
        self.give(&liquidator.pubkey(), &usdc_mint, usdc);
        liquidator
    }

    fn close_out(&mut self, liquidator: &Keypair, user: &Keypair) -> TransactionResult {
        let ixs = close_out_ixs(&self.svm, &liquidator.pubkey(), &user.pubkey(), &self.mints(), &self.oracles());
        send(&mut self.svm, liquidator, &ixs, &[])
    }

    fn debt(&self, margin: &Pubkey, mint: &Pubkey) -> u64 {
        let reserve = fetch_reserve(&self.svm, mint);
        let live = accrue(&reserve, self.now()).unwrap();
        let position = fetch_debt_position(&self.svm, margin, mint);
        debt_shares_to_assets_up(position.borrow_shares, reserve.total_borrow_shares, live.new_total_borrow_assets).unwrap()
    }

    fn wallet(&self, owner: &Pubkey, mint: &Pubkey) -> u64 {
        let ata = get_associated_token_address(owner, mint);
        self.svm.get_account(&ata).filter(|a| a.data.len() >= 72).map_or(0, |_| token_balance(&self.svm, &ata))
    }

    fn vault(&self, margin: &Pubkey, mint: &Pubkey) -> u64 {
        let ata = margin_vault_ata(margin, mint);
        self.svm.get_account(&ata).filter(|a| a.data.len() >= 72).map_or(0, |_| token_balance(&self.svm, &ata))
    }

    fn lender_assets(&self, mint: &Pubkey) -> u64 {
        let reserve = fetch_reserve(&self.svm, mint);
        lender_total_assets(reserve.accounted_liquidity_assets, reserve.total_borrow_assets, reserve.accrued_protocol_fees).unwrap()
    }
}

/// A SOL price of `usd` dollars, at Pyth's -8 exponent.
fn sol_at(usd: u64) -> i64 {
    usd as i64 * 100_000_000
}

fn ok(result: TransactionResult, what: &str) -> TransactionMetadata {
    result.unwrap_or_else(|e| panic!("{what}: {:#?}", e.meta.logs))
}

#[test]
fn a_healthy_or_debt_free_margin_cannot_be_seized() {
    let mut env = setup();
    let (user, _) = env.sol_borrower(1_000 * USDC);
    let liquidator = env.liquidator(5_000 * USDC);
    assert_vanna_error(env.close_out(&liquidator, &user), VannaError::PositionHealthy);

    let (free, _) = env.user();
    let sol = env.sol;
    env.deposit(&free, &sol, SOL);
    assert_vanna_error(env.close_out(&liquidator, &free), VannaError::PositionHealthy);
}

#[test]
fn a_solvent_margin_is_seized_for_its_whole_debt_and_the_liquidator_keeps_all_of_the_surplus() {
    let mut env = setup();
    // 10 SOL against 1,500 USDC: 1.33 at $200; at $160 it is 1,600 / 1,500 = 1.067, under the 1.1 line.
    let (user, margin) = env.sol_borrower(1_500 * USDC);
    env.set_sol_price(sol_at(160));
    let (usdc, sol) = (env.usdc, env.sol);
    let liquidator = env.liquidator(5_000 * USDC);
    let debt = env.debt(&margin, &usdc);
    let reserve_before = fetch_reserve(&env.svm, &usdc);

    let meta = ok(env.close_out(&liquidator, &user), "close-out");
    let liquidated: Liquidated = cpi_event(&meta);
    assert_eq!((liquidated.tokens_seized, liquidated.debts_repaid), (1, 1));
    assert_eq!(liquidated.collateral_value, 1_600 * 1_000_000_000, "10 SOL at $160");
    assert!(liquidated.health_factor_wad <= 1_100_000_000_000_000_000);

    let paid = 5_000 * USDC - env.wallet(&liquidator.pubkey(), &usdc);
    assert_eq!(paid, debt, "the whole debt and nothing more: the $100 surplus is the liquidator's");
    assert_eq!(env.wallet(&liquidator.pubkey(), &sol), 10 * SOL, "every SOL the margin held");
    let seized: CollateralSeized = cpi_event(&meta);
    assert_eq!((seized.mint, seized.amount), (sol, 10 * SOL));
    assert_eq!(cpi_event::<DebtRepaid>(&meta).assets, debt);

    assert_eq!(env.vault(&margin, &sol), 0);
    let account = fetch_margin(&env.svm, &user.pubkey());
    assert_eq!(account.debt_count, 0, "nothing owed");
    assert_eq!(fetch_debt_position(&env.svm, &margin, &usdc).borrow_shares, 0);
    let reserve = fetch_reserve(&env.svm, &usdc);
    assert_eq!(reserve.accounted_liquidity_assets, reserve_before.accounted_liquidity_assets + debt, "the pool got its loan back");
}

#[test]
fn an_insolvent_margin_is_still_repaid_in_full_and_lenders_lose_nothing() {
    let mut env = setup();
    let (user, margin) = env.sol_borrower(1_500 * USDC);
    // SOL at $100: $1,000 of SOL against $1,500 owed. The liquidator still repays all of it.
    env.set_sol_price(sol_at(100));
    let (usdc, sol) = (env.usdc, env.sol);
    let liquidator = env.liquidator(5_000 * USDC);
    let debt = env.debt(&margin, &usdc);
    let lenders_before = env.lender_assets(&usdc);

    let meta = ok(env.close_out(&liquidator, &user), "insolvent close-out");
    let liquidated: Liquidated = cpi_event(&meta);
    assert!(liquidated.collateral_value < liquidated.debt_value, "worth less than it owes");
    let paid = 5_000 * USDC - env.wallet(&liquidator.pubkey(), &usdc);
    assert_eq!(paid, debt, "the whole debt, at the liquidator's loss");
    assert_eq!(cpi_event::<DebtRepaid>(&meta).assets, debt);

    assert_eq!(env.wallet(&liquidator.pubkey(), &sol), 10 * SOL);
    assert_eq!(fetch_margin(&env.svm, &user.pubkey()).debt_count, 0, "nothing owed");
    assert!(env.lender_assets(&usdc) >= lenders_before, "lenders lose nothing");
}

#[test]
fn a_liquidator_may_repay_with_the_tokens_it_receives() {
    let mut env = setup();
    let (user, margin) = env.user();
    let (usdc, sol) = (env.usdc, env.sol);
    env.deposit(&user, &sol, 2 * SOL);
    // The borrowed USDC stays in the margin: (400 + 1,500) / 1,500 = 1.27; at SOL $70 it is 1.093.
    env.borrow(&user, &usdc, 1_500 * USDC).unwrap();
    env.set_sol_price(sol_at(70));
    let liquidator = env.liquidator(100 * USDC);
    let debt = env.debt(&margin, &usdc);
    ok(env.close_out(&liquidator, &user), "close-out paid from the seized USDC");
    assert_eq!(env.wallet(&liquidator.pubkey(), &usdc), 100 * USDC + 1_500 * USDC - debt);
    assert_eq!(env.wallet(&liquidator.pubkey(), &sol), 2 * SOL);
    assert_eq!((env.vault(&margin, &usdc), env.vault(&margin, &sol)), (0, 0));
}

#[test]
fn two_debts_are_both_repaid_and_every_token_is_seized() {
    let mut env = setup();
    let ray = env.add_ray();
    let (user, margin) = env.user();
    let (usdc, sol) = (env.usdc, env.sol);
    env.deposit(&user, &sol, 10 * SOL);
    env.deposit(&user, &ray, 1_000 * RAY);
    // $3,000 of collateral against 1,800 USDC and 2.5 SOL ($500): 1.30.
    env.borrow_out(&user, &usdc, 1_800 * USDC);
    env.borrow_out(&user, &sol, 5 * SOL / 2);
    // SOL at $120: (1,200 + 1,000) / (1,800 + 300) = 1.048.
    env.set_sol_price(sol_at(120));
    let liquidator = env.liquidator(3_000 * USDC);
    let (usdc_debt, sol_debt) = (env.debt(&margin, &usdc), env.debt(&margin, &sol));
    let meta = ok(env.close_out(&liquidator, &user), "two-debt close-out");
    let liquidated: Liquidated = cpi_event(&meta);
    assert_eq!((liquidated.tokens_seized, liquidated.debts_repaid), (2, 2));
    assert_eq!(3_000 * USDC - env.wallet(&liquidator.pubkey(), &usdc), usdc_debt, "the USDC debt and nothing more");
    assert_eq!(env.wallet(&liquidator.pubkey(), &sol), 10 * SOL - sol_debt, "the SOL debt repaid from the seized SOL");
    assert_eq!(env.wallet(&liquidator.pubkey(), &ray), 1_000 * RAY);
    let account = fetch_margin(&env.svm, &user.pubkey());
    assert_eq!(account.debt_count, 0);
    assert_eq!((env.vault(&margin, &sol), env.vault(&margin, &ray)), (0, 0));
}

#[test]
fn a_token_with_no_price_stops_a_close_out_rather_than_going_for_free() {
    let mut env = setup();
    let ray = env.add_ray();
    let (user, _) = env.user();
    let sol = env.sol;
    env.deposit(&user, &sol, 10 * SOL);
    env.deposit(&user, &ray, 100 * RAY);
    let usdc = env.usdc;
    env.borrow_out(&user, &usdc, 1_500 * USDC);
    // SOL at $150: (1,500 + 100) / 1,500 = 1.067, under the 1.1 line. RAY's feed reads zero: it would count $0 and go
    // to the liquidator for nothing.
    env.set_prices(sol_at(150), 0);
    let liquidator = env.liquidator(5_000 * USDC);
    assert_vanna_error(env.close_out(&liquidator, &user), VannaError::UnpricedCollateral);
    env.set_prices(sol_at(150), USDC_PRICE);
    ok(env.close_out(&liquidator, &user), "a priced RAY lets the close-out through");
    assert_eq!(env.wallet(&liquidator.pubkey(), &ray), 100 * RAY);
}

#[test]
fn a_stale_debt_price_stops_a_close_out() {
    let mut env = setup();
    let (user, _) = env.sol_borrower(1_500 * USDC);
    env.set_sol_price(sol_at(160));
    let now = env.now();
    let usdc_price = env.usdc_price;
    set_price(&mut env.svm, &usdc_price, USDC_FEED, USDC_PRICE, 0, -8, now - 3_601);
    let liquidator = env.liquidator(5_000 * USDC);
    assert_vanna_error(env.close_out(&liquidator, &user), VannaError::StalePrice);
}

#[test]
fn a_close_out_runs_with_borrowing_paused_but_not_in_a_pause() {
    let mut env = setup();
    let (user, _) = env.sol_borrower(1_500 * USDC);
    env.set_sol_price(sol_at(160));
    let a = env.admin.pubkey();
    let admin = env.admin.insecure_clone();
    let liquidator = env.liquidator(5_000 * USDC);
    for mode in [2, 3] {
        send(&mut env.svm, &admin, &[ix_admin_set_operating_mode(&a, mode)], &[]).unwrap();
        assert_vanna_error(env.close_out(&liquidator, &user), VannaError::ProtocolActionPaused);
    }
    send(&mut env.svm, &admin, &[ix_admin_set_operating_mode(&a, 1)], &[]).unwrap();
    ok(env.close_out(&liquidator, &user), "with only borrowing paused, bad debt is still cleared");
}

#[test]
fn the_tokens_only_go_to_the_liquidators_own_accounts() {
    let mut env = setup();
    let (user, margin) = env.sol_borrower(1_500 * USDC);
    env.set_sol_price(sol_at(160));
    let sol = env.sol;
    let liquidator = env.liquidator(5_000 * USDC);
    let l = liquidator.pubkey();
    let thief = Pubkey::new_unique();
    let thief_sol = env.give(&thief, &sol, 0);
    let mut ixs = close_out_ixs(&env.svm, &l, &user.pubkey(), &env.mints(), &env.oracles());
    let close_out = ixs.last_mut().unwrap();
    let own_sol = get_associated_token_address(&l, &sol);
    let at = close_out.accounts.iter().position(|meta| meta.pubkey == own_sol).expect("the liquidator's SOL account");
    close_out.accounts[at] = AccountMeta::new(thief_sol, false);
    assert_vanna_error(send(&mut env.svm, &liquidator, &ixs, &[]), VannaError::MissingLiquidationAccount);
    assert_eq!((token_balance(&env.svm, &thief_sol), env.vault(&margin, &sol)), (0, 10 * SOL));
}

#[test]
fn a_seized_margin_is_empty_and_can_be_used_again() {
    let mut env = setup();
    let (user, margin) = env.sol_borrower(1_500 * USDC);
    env.set_sol_price(sol_at(160));
    let (usdc, sol) = (env.usdc, env.sol);
    let liquidator = env.liquidator(5_000 * USDC);
    ok(env.close_out(&liquidator, &user), "close-out");
    assert_vanna_error(env.close_out(&liquidator, &user), VannaError::PositionHealthy);

    env.set_sol_price(WSOL_PRICE);
    env.deposit(&user, &sol, 5 * SOL);
    env.borrow(&user, &usdc, 500 * USDC).expect("the owner borrows again");
    assert_eq!(env.vault(&margin, &sol), 5 * SOL);
    assert_eq!(fetch_margin(&env.svm, &user.pubkey()).debt_count, 1);
}
