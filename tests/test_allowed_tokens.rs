mod common;

use anchor_lang::prelude::*;
use anchor_lang::solana_program::clock::Clock;
use anchor_lang::solana_program::instruction::{AccountMeta, Instruction};
use common::*;
use litesvm::types::TransactionResult;
use litesvm::LiteSVM;
use solana_keypair::Keypair;
use solana_program_pack::Pack;
use solana_signer::Signer as SvmSigner;
use solana_system_interface::instruction::create_account;
use vanna_credit_layer::errors::VannaError;
use vanna_credit_layer::events::Borrowed;

const USDC: u64 = 1_000_000;
const SOL: u64 = 1_000_000_000;
const RAY_FEED: [u8; 32] = [3u8; 32];
const BONK_FEED: [u8; 32] = [4u8; 32];

struct Env {
    svm: LiteSVM,
    admin: Keypair,
    usdc: Pubkey,
    sol: Pubkey,
    extra: Vec<Pubkey>,
    oracles: Vec<Pubkey>,
}

fn setup() -> Env {
    setup_with(8)
}

fn setup_with(max_assets: u8) -> Env {
    let mut svm = setup_svm();
    let admin = funded_keypair(&mut svm);
    let a = admin.pubkey();
    set_upgrade_authority(&mut svm, &a);
    send(&mut svm, &admin, &[ix_initialize_protocol(&a, &Pubkey::new_unique(), &a, max_assets)], &[]).unwrap();
    let usdc = create_mint(&mut svm, &admin, &a, USDC_DECIMALS);
    let sol = create_mint(&mut svm, &admin, &a, WSOL_DECIMALS);
    for (mint, feed) in [(usdc, USDC_FEED), (sol, WSOL_FEED)] {
        send(&mut svm, &admin, &ix_admin_register_asset(&a, &a, &mint, feed, UNCAPPED, 1_000, 3_600, true), &[])
            .unwrap();
        send(&mut svm, &admin, &[ix_admin_initialize_reserve(&a, &a, &mint, DEFAULT_RATE_CURVE, 1_000, UNCAPPED, UNCAPPED, 0)], &[]).unwrap();
    }
    let lender = funded_keypair(&mut svm);
    mint_to_wallet(&mut svm, &admin, &usdc, &admin, &lender.pubkey(), 100_000 * USDC);
    send(&mut svm, &lender, &[ix_lender_supply(&lender.pubkey(), &usdc, 100_000 * USDC, 1)], &[]).unwrap();
    let oracles = vec![pyth_account(&WSOL_FEED), pyth_account(&USDC_FEED)];
    Env { svm, admin, usdc, sol, extra: vec![], oracles }
}

impl Env {
    fn mints(&self) -> Vec<Pubkey> {
        let mut mints = vec![self.usdc, self.sol];
        mints.extend(&self.extra);
        mints
    }

    fn now(&self) -> i64 {
        self.svm.get_sysvar::<Clock>().unix_timestamp
    }

    fn refresh(&mut self, feeds: &[[u8; 32]]) {
        let now = self.now();
        for feed in feeds {
            let price = if *feed == USDC_FEED { USDC_PRICE } else if *feed == WSOL_FEED { WSOL_PRICE } else { USDC_PRICE };
            set_pyth(&mut self.svm, *feed, price, -8, now);
        }
    }

    fn token(&mut self, feed: [u8; 32], allowed: bool) -> Pubkey {
        let a = self.admin.pubkey();
        let now = self.now();
        set_pyth(&mut self.svm, feed, USDC_PRICE, -8, now);
        let mint = create_mint(&mut self.svm, &self.admin, &a, 6);
        let ixs = ix_admin_register_asset(&a, &a, &mint, feed, UNCAPPED, 1_000, 3_600, allowed);
        let admin = self.admin.insecure_clone();
        send(&mut self.svm, &admin, &ixs, &[]).unwrap();
        self.extra.push(mint);
        self.oracles.push(pyth_account(&feed));
        mint
    }

    fn user(&mut self) -> (Keypair, Pubkey) {
        let user = funded_keypair(&mut self.svm);
        let (margin, _) = margin_pda(&user.pubkey());
        send(&mut self.svm, &user, &[ix_user_create_margin(&user.pubkey(), &user.pubkey())], &[]).unwrap();
        (user, margin)
    }

    fn give(&mut self, owner: &Pubkey, mint: &Pubkey, amount: u64) -> Pubkey {
        let admin = self.admin.insecure_clone();
        mint_to_wallet(&mut self.svm, &admin, mint, &admin, owner, amount)
    }

    fn deposit(&mut self, user: &Keypair, mint: &Pubkey, amount: u64) -> TransactionResult {
        self.give(&user.pubkey(), mint, amount);
        let margin = margin_pda(&user.pubkey()).0;
        let ix = ix_user_deposit_collateral(&user.pubkey(), &margin, mint, amount);
        send(&mut self.svm, user, &[ix], &[])
    }

    fn send_to_margin(&mut self, margin: &Pubkey, mint: &Pubkey, amount: u64) {
        let sender = funded_keypair(&mut self.svm);
        let source = self.give(&sender.pubkey(), mint, amount);
        let vault = margin_vault_ata(margin, mint);
        let ixs = [
            ix_create_vault(&sender.pubkey(), margin, mint, &anchor_spl::token::ID),
            spl_token_interface::instruction::transfer(&spl_token_interface::ID, &source, &vault, &sender.pubkey(), &[], amount).unwrap(),
        ];
        send(&mut self.svm, &sender, &ixs, &[]).unwrap();
    }

    fn borrow(&mut self, user: &Keypair, mint: &Pubkey, amount: u64) -> TransactionResult {
        let margin = margin_pda(&user.pubkey()).0;
        let groups = health_groups(&self.svm, &user.pubkey(), &self.mints(), Some(mint), Some(mint));
        let ix = ix_user_borrow(&user.pubkey(), &margin, mint, amount, u128::MAX, &with_oracles(groups, &self.oracles));
        send(&mut self.svm, user, &[ix], &[])
    }

    fn liquidate(&mut self, user: &Keypair) -> TransactionResult {
        let liquidator = funded_keypair(&mut self.svm);
        let l = liquidator.pubkey();
        let usdc = self.usdc;
        self.give(&l, &usdc, 10_000 * USDC);
        let ixs = close_out_ixs(&self.svm, &l, &user.pubkey(), &self.mints(), &self.oracles);
        send(&mut self.svm, &liquidator, &ixs, &[])
    }

    fn margin_balance(&self, margin: &Pubkey, mint: &Pubkey) -> u64 {
        token_balance(&self.svm, &margin_vault_ata(margin, mint))
    }
}

fn side_account(svm: &mut LiteSVM, payer: &Keypair, mint: &Pubkey, owner: &Pubkey) -> Pubkey {
    let account = Keypair::new();
    let len = spl_token_interface::state::Account::LEN;
    let rent = svm.minimum_balance_for_rent_exemption(len);
    let ixs = [
        create_account(&payer.pubkey(), &account.pubkey(), rent, len as u64, &spl_token_interface::ID),
        spl_token_interface::instruction::initialize_account3(&spl_token_interface::ID, &account.pubkey(), mint, owner).unwrap(),
    ];
    send(svm, payer, &ixs, &[&account]).unwrap();
    account.pubkey()
}

fn replace(mut ix: Instruction, from: &Pubkey, to: &Pubkey) -> Instruction {
    let meta: &mut AccountMeta = ix.accounts.iter_mut().find(|meta| meta.pubkey == *from).expect("account to replace");
    meta.pubkey = *to;
    ix
}

#[test]
fn an_allowed_token_sent_straight_to_the_margin_counts_once_its_owner_deposits_it() {
    let mut env = setup();
    let (user, margin) = env.user();
    let sol = env.sol;
    env.send_to_margin(&margin, &sol, 10 * SOL);

    let usdc = env.usdc;
    assert_vanna_error(env.borrow(&user, &usdc, 1_500 * USDC), VannaError::HealthFactorTooLow);
    // A deposit of the same token makes the margin hold it, and the whole vault counts from then on.
    env.deposit(&user, &sol, 1).unwrap();
    let meta = env.borrow(&user, &usdc, 1_500 * USDC).expect("the 10 SOL now back the borrow");
    let borrowed: Borrowed = event(&meta.logs);
    let expected = 3_500 * WAD_U128 * u128::from(HEALTH_WEIGHT_BPS) / 10_000 / 1_500;
    assert!(borrowed.borrow_health_factor_wad.abs_diff(expected) < WAD_U128 / 1_000_000, "SOL $2,000 + USDC $1,500 at full value over $1,500 of debt");
    let account = fetch_margin(&env.svm, &user.pubkey());
    assert_eq!(account.debt_count, 1, "only debts are tracked per margin");
}

#[test]
fn dust_sent_before_a_borrow_cannot_hide_the_borrowed_tokens() {
    let mut env = setup();
    let (user, margin) = env.user();
    let (sol, usdc) = (env.sol, env.usdc);
    env.deposit(&user, &sol, 10 * SOL).unwrap();
    env.send_to_margin(&margin, &usdc, 1);

    env.borrow(&user, &usdc, 1_850 * USDC).expect("borrow with a dusted USDC vault");
    assert_eq!(env.margin_balance(&margin, &usdc), 1_850 * USDC + 1);
    assert_vanna_error(env.liquidate(&user), VannaError::PositionHealthy);
}

#[test]
fn dust_sent_before_a_deposit_changes_nothing() {
    let mut env = setup();
    let (user, margin) = env.user();
    let (sol, usdc) = (env.sol, env.usdc);
    env.send_to_margin(&margin, &sol, 1);
    env.deposit(&user, &sol, 10 * SOL).unwrap();

    env.borrow(&user, &usdc, 1_000 * USDC).expect("the deposit counts");
    send(&mut env.svm, &user, &[ix_user_repay_from_margin(&user.pubkey(), &margin, &usdc, 0, true)], &[]).expect("repay all");
    let ix = ix_user_withdraw_collateral(&user.pubkey(), &margin, &sol, 10 * SOL + 1, 0, &[]);
    send(&mut env.svm, &user, &[ix], &[]).expect("the whole balance, dust included, comes out");
    assert_eq!(env.margin_balance(&margin, &sol), 0);
}

#[test]
fn a_token_off_the_allowed_list_counts_for_nothing() {
    let mut env = setup();
    let bonk = env.token(BONK_FEED, false);
    let (user, margin) = env.user();
    assert_vanna_error(env.deposit(&user, &bonk, 1_000_000 * USDC), VannaError::AssetNotCollateralEnabled);

    env.send_to_margin(&margin, &bonk, 1_000_000 * USDC);
    let usdc = env.usdc;
    assert_vanna_error(env.borrow(&user, &usdc, 100 * USDC), VannaError::HealthFactorTooLow);

    let a = env.admin.pubkey();
    let admin = env.admin.insecure_clone();
    send(&mut env.svm, &admin, &[ix_admin_update_asset_config(&a, &bonk, UNCAPPED, true)], &[]).unwrap();
    assert_vanna_error(env.borrow(&user, &usdc, 100 * USDC), VannaError::HealthFactorTooLow);
    send(&mut env.svm, &admin, &[ix_admin_set_token_allowed(&a, &bonk, true)], &[]).unwrap();
    assert_vanna_error(env.borrow(&user, &usdc, 100 * USDC), VannaError::HealthFactorTooLow);
    env.deposit(&user, &bonk, 1).unwrap();
    env.borrow(&user, &usdc, 100 * USDC).expect("once allowed and deposited, the whole balance counts");
}

#[test]
fn switching_deposits_off_stops_borrowing_against_the_token_but_keeps_it_valued() {
    let mut env = setup();
    let (user, _) = env.user();
    let (sol, usdc) = (env.sol, env.usdc);
    env.deposit(&user, &sol, 10 * SOL).unwrap();
    env.borrow(&user, &usdc, 1_000 * USDC).expect("the SOL backs a loan");
    let a = env.admin.pubkey();
    let admin = env.admin.insecure_clone();
    send(&mut env.svm, &admin, &[ix_admin_update_asset_config(&a, &sol, UNCAPPED, false)], &[]).unwrap();
    assert_vanna_error(env.deposit(&user, &sol, SOL), VannaError::AssetNotCollateralEnabled);
    assert_vanna_error(env.borrow(&user, &usdc, USDC), VannaError::HealthFactorTooLow);

    assert_vanna_error(env.liquidate(&user), VannaError::PositionHealthy);

    send(&mut env.svm, &admin, &[ix_admin_set_token_allowed(&a, &sol, false)], &[]).unwrap();
    let other = ix_admin_set_token_allowed(&user.pubkey(), &sol, true);
    assert_vanna_error(send(&mut env.svm, &user, &[other], &[]), VannaError::Unauthorized);
}

#[test]
fn collateral_counts_only_up_to_its_cap() {
    let mut env = setup();
    let (a, admin, sol, usdc) = (env.admin.pubkey(), env.admin.insecure_clone(), env.sol, env.usdc);
    send(&mut env.svm, &admin, &[ix_admin_update_asset_config(&a, &sol, 5 * SOL, true)], &[]).unwrap();
    let (user, margin) = env.user();
    env.deposit(&user, &sol, 10 * SOL).expect("depositing past the cap is allowed");
    assert_eq!(env.margin_balance(&margin, &sol), 10 * SOL);

    // 5 SOL count ($1,000): a 7,500 borrow that stays is (1,000 + 7,500) / 7,500 = 1.13, under the 1.25 borrow line;
    // all 10 ($2,000) would make it 1.27.
    assert_vanna_error(env.borrow(&user, &usdc, 7_500 * USDC), VannaError::HealthFactorTooLow);
    send(&mut env.svm, &admin, &[ix_admin_update_asset_config(&a, &sol, 0, true)], &[]).unwrap();
    assert_vanna_error(env.borrow(&user, &usdc, 1_000 * USDC), VannaError::HealthFactorTooLow);
    send(&mut env.svm, &admin, &[ix_admin_update_asset_config(&a, &sol, UNCAPPED, true)], &[]).unwrap();
    env.borrow(&user, &usdc, 7_500 * USDC).expect("uncapped, all 10 SOL count");
}

fn setup_limits(max_assets: u8, max_debts: u8) -> Env {
    let mut svm = setup_svm();
    let admin = funded_keypair(&mut svm);
    let a = admin.pubkey();
    set_upgrade_authority(&mut svm, &a);
    send(&mut svm, &admin, &[ix_initialize_protocol_with(&a, &Pubkey::new_unique(), &a, max_assets, max_debts)], &[]).unwrap();
    let usdc = create_mint(&mut svm, &admin, &a, USDC_DECIMALS);
    let sol = create_mint(&mut svm, &admin, &a, WSOL_DECIMALS);
    for (mint, feed) in [(usdc, USDC_FEED), (sol, WSOL_FEED)] {
        send(&mut svm, &admin, &ix_admin_register_asset(&a, &a, &mint, feed, UNCAPPED, 1_000, 3_600, true), &[])
            .unwrap();
        send(&mut svm, &admin, &[ix_admin_initialize_reserve(&a, &a, &mint, DEFAULT_RATE_CURVE, 1_000, UNCAPPED, UNCAPPED, 0)], &[]).unwrap();
    }
    let lender = funded_keypair(&mut svm);
    for (mint, amount) in [(usdc, 100_000 * USDC), (sol, 100 * SOL)] {
        mint_to_wallet(&mut svm, &admin, &mint, &admin, &lender.pubkey(), amount);
        send(&mut svm, &lender, &[ix_lender_supply(&lender.pubkey(), &mint, amount, 1)], &[]).unwrap();
    }
    let oracles = vec![pyth_account(&WSOL_FEED), pyth_account(&USDC_FEED)];
    Env { svm, admin, usdc, sol, extra: vec![], oracles }
}

#[test]
fn debts_have_their_own_limit_and_allowed_tokens_cannot_use_their_room() {
    // Two allowed tokens and one debt fill all three slots.
    let mut env = setup_limits(3, 1);
    let (user, _) = env.user();
    let (sol, usdc) = (env.sol, env.usdc);
    env.deposit(&user, &sol, 10 * SOL).unwrap();
    env.borrow(&user, &usdc, 100 * USDC).expect("the one debt");
    assert_vanna_error(env.borrow(&user, &sol, SOL), VannaError::TooManyAssets);

    let a = env.admin.pubkey();
    let admin = env.admin.insecure_clone();
    let mint = create_mint(&mut env.svm, &admin, &a, 6);
    let now = env.now();
    set_pyth(&mut env.svm, RAY_FEED, USDC_PRICE, -8, now);
    let ixs = ix_admin_register_asset(&a, &a, &mint, RAY_FEED, UNCAPPED, 1_000, 3_600, true);
    assert_vanna_error(send(&mut env.svm, &admin, &ixs, &[]), VannaError::TooManyAssets);
    let ixs = ix_admin_register_asset(&a, &a, &mint, RAY_FEED, UNCAPPED, 1_000, 3_600, false);
    send(&mut env.svm, &admin, &ixs, &[]).expect("registered without being allowed");
    assert_vanna_error(send(&mut env.svm, &admin, &[ix_admin_set_token_allowed(&a, &mint, true)], &[]), VannaError::TooManyAssets);

    assert_vanna_error(send(&mut env.svm, &admin, &[ix_admin_set_margin_limits(&a, 3, 2)], &[]), VannaError::TooManyAssets);
    send(&mut env.svm, &admin, &[ix_admin_set_margin_limits(&a, 4, 2)], &[]).expect("a bigger budget");
    env.borrow(&user, &sol, SOL).expect("a second debt now fits");
    send(&mut env.svm, &admin, &[ix_admin_set_margin_limits(&a, 5, 2)], &[]).unwrap();
    send(&mut env.svm, &admin, &[ix_admin_set_token_allowed(&a, &mint, true)], &[]).expect("and a third allowed token");
    let config = fetch_protocol_config(&env.svm);
    assert_eq!((config.max_assets_per_margin, config.max_debts_per_margin), (5, 2));
    let res = send(&mut env.svm, &user, &[ix_admin_set_margin_limits(&user.pubkey(), 24, 20)], &[]);
    assert_vanna_error(res, VannaError::Unauthorized);
    send(&mut env.svm, &admin, &[ix_admin_set_margin_limits(&a, 27, 3)], &[]).expect("24 token slots plus separate debt slots");
    assert!(send(&mut env.svm, &admin, &[ix_admin_set_margin_limits(&a, 31, 2)], &[]).is_err(), "above the total position budget");
    assert!(send(&mut env.svm, &admin, &[ix_admin_set_margin_limits(&a, 30, 25)], &[]).is_err(), "above the debt array size");
    assert!(send(&mut env.svm, &admin, &[ix_admin_set_margin_limits(&a, 5, 0)], &[]).is_err(), "a margin must be able to borrow");
}

#[test]
fn the_pool_vault_cannot_be_swapped_for_a_side_account() {
    let mut env = setup();
    let usdc = env.usdc;
    let reserve = reserve_pda(&usdc).0;
    let vault = get_associated_token_address(&reserve, &usdc);
    let attacker = funded_keypair(&mut env.svm);
    env.give(&attacker.pubkey(), &usdc, 1_000 * USDC);
    let side = side_account(&mut env.svm, &attacker, &usdc, &reserve);

    let supply = replace(ix_lender_supply(&attacker.pubkey(), &usdc, 1_000 * USDC, 1), &vault, &side);
    assert_vanna_error(send(&mut env.svm, &attacker, &[supply], &[]), VannaError::InvalidVault);
    send(&mut env.svm, &attacker, &[ix_lender_supply(&attacker.pubkey(), &usdc, 1_000 * USDC, 1)], &[]).unwrap();
    let redeem = replace(ix_lender_redeem(&attacker.pubkey(), &usdc, 1_000 * USDC, 1), &vault, &side);
    assert_vanna_error(send(&mut env.svm, &attacker, &[redeem], &[]), VannaError::InvalidVault);

    let (user, margin) = env.user();
    let sol = env.sol;
    env.deposit(&user, &sol, 10 * SOL).unwrap();
    let groups = health_groups(&env.svm, &user.pubkey(), &env.mints(), Some(&usdc), Some(&usdc));
    let borrow = ix_user_borrow(&user.pubkey(), &margin, &usdc, 100 * USDC, u128::MAX, &with_oracles(groups, &env.oracles));
    assert_vanna_error(send(&mut env.svm, &user, &[replace(borrow, &vault, &side)], &[]), VannaError::InvalidVault);
    env.borrow(&user, &usdc, 100 * USDC).unwrap();
    let repay = replace(ix_user_repay_from_margin(&user.pubkey(), &margin, &usdc, 0, true), &vault, &side);
    assert_vanna_error(send(&mut env.svm, &user, &[repay], &[]), VannaError::InvalidVault);
    assert_eq!(token_balance(&env.svm, &side), 0);
}

#[test]
fn borrowers_cannot_take_the_protocol_fee_cash() {
    let mut env = setup();
    let (user, margin) = env.user();
    let (sol, usdc) = (env.sol, env.usdc);
    env.deposit(&user, &sol, 1_000 * SOL).unwrap();
    env.borrow(&user, &usdc, 90_000 * USDC).unwrap();
    advance_time(&mut env.svm, 365 * 86_400);
    env.refresh(&[USDC_FEED, WSOL_FEED]);
    env.deposit(&user, &usdc, 50_000 * USDC).unwrap();
    send(&mut env.svm, &user, &[ix_user_repay_from_margin(&user.pubkey(), &margin, &usdc, 0, true)], &[]).expect("repay a year of interest");

    let reserve = fetch_reserve(&env.svm, &usdc);
    let (cash, fees) = (reserve.accounted_liquidity_assets, reserve.accrued_protocol_fees);
    assert!(fees > 1_000 * USDC, "a year at 90% use earned the treasury {fees}");
    assert_vanna_error(env.borrow(&user, &usdc, cash), VannaError::InsufficientLiquidity);
    assert_vanna_error(env.borrow(&user, &usdc, cash - fees + 1), VannaError::InsufficientLiquidity);
    env.borrow(&user, &usdc, cash - fees).expect("everything but the treasury's share");
}

#[test]
fn a_stale_dust_token_does_not_block_its_owner() {
    let mut env = setup();
    let ray = env.token(RAY_FEED, true);
    let (user, margin) = env.user();
    let (sol, usdc) = (env.sol, env.usdc);
    env.deposit(&user, &sol, 10 * SOL).unwrap();
    env.send_to_margin(&margin, &ray, 1);
    let (ray_only, _) = env.user();
    env.deposit(&ray_only, &ray, 10_000 * USDC).unwrap();

    advance_time(&mut env.svm, 3_601);
    env.refresh(&[USDC_FEED, WSOL_FEED]);
    env.borrow(&user, &usdc, 1_000 * USDC).expect("stale dust counts as zero instead of blocking");
    assert_vanna_error(env.borrow(&ray_only, &usdc, 1_000 * USDC), VannaError::StalePrice);
}

const WAD_U128: u128 = 1_000_000_000_000_000_000;
