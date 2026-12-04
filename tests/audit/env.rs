#![allow(dead_code)]

use crate::common::*;
use anchor_lang::prelude::*;
use anchor_lang::solana_program::clock::Clock;
use anchor_lang::solana_program::instruction::{AccountMeta, Instruction};
use litesvm::types::TransactionResult;
use litesvm::LiteSVM;
use solana_keypair::Keypair;
use solana_signer::Signer as SvmSigner;
use vanna_credit_layer::math::accrue;
use vanna_credit_layer::math::{debt_shares_to_assets_up, lender_total_assets};

pub const USDC: u64 = 1_000_000;
pub const SOL: u64 = 1_000_000_000;
pub const WAD: u128 = 1_000_000_000_000_000_000;
pub const USD: u128 = 1_000_000_000;
pub const SOL_AT_200: i64 = 20_000_000_000;

pub struct Extra {
    pub mint: Pubkey,
    pub feed: [u8; 32],
    pub price: i64,
}

pub struct Env {
    pub svm: LiteSVM,
    pub admin: Keypair,
    pub treasury: Keypair,
    pub usdc: Pubkey,
    pub sol: Pubkey,
    pub usdc_price: Pubkey,
    pub sol_price: Pubkey,
    pub extra: Vec<Extra>,
}

pub fn setup() -> Env {
    setup_with_lenders(100_000 * USDC, 1_000 * SOL)
}

pub fn setup_with_lenders(usdc_liquidity: u64, sol_liquidity: u64) -> Env {
    let mut svm = setup_svm();
    let admin = funded_keypair(&mut svm);
    let treasury = funded_keypair(&mut svm);
    let a = admin.pubkey();
    set_upgrade_authority(&mut svm, &a);
    send(&mut svm, &admin, &[ix_initialize_protocol_with(&a, &treasury.pubkey(), &a, 16, 3)], &[]).unwrap();
    let usdc = create_mint(&mut svm, &admin, &a, USDC_DECIMALS);
    let sol = create_mint(&mut svm, &admin, &a, WSOL_DECIMALS);
    for (mint, feed) in [(usdc, USDC_FEED), (sol, WSOL_FEED)] {
        send(&mut svm, &admin, &ix_admin_register_asset(&a, &a, &mint, feed, UNCAPPED, 1_000, 3_600, true), &[]).unwrap();
        send(&mut svm, &admin, &[ix_admin_initialize_reserve(&a, &a, &mint, DEFAULT_RATE_CURVE, 1_000, UNCAPPED, UNCAPPED, 0)], &[]).unwrap();
    }
    let (usdc_price, sol_price) = (pyth_account(&USDC_FEED), pyth_account(&WSOL_FEED));
    let now = svm.get_sysvar::<Clock>().unix_timestamp;
    set_price(&mut svm, &usdc_price, USDC_FEED, USDC_PRICE, 0, -8, now);
    set_price(&mut svm, &sol_price, WSOL_FEED, WSOL_PRICE, 0, -8, now);
    let mut env = Env { svm, admin, treasury, usdc, sol, usdc_price, sol_price, extra: vec![] };
    if usdc_liquidity > 0 {
        env.lender(&usdc, usdc_liquidity);
    }
    if sol_liquidity > 0 {
        env.lender(&sol, sol_liquidity);
    }
    env
}

impl Env {
    pub fn now(&self) -> i64 {
        self.svm.get_sysvar::<Clock>().unix_timestamp
    }

    pub fn admin_send(&mut self, ixs: &[Instruction]) -> TransactionResult {
        let admin = self.admin.insecure_clone();
        send(&mut self.svm, &admin, ixs, &[])
    }

    pub fn set_prices(&mut self, sol: i64, usdc: i64) {
        let now = self.now();
        let (sol_price, usdc_price) = (self.sol_price, self.usdc_price);
        set_price(&mut self.svm, &sol_price, WSOL_FEED, sol, 0, -8, now);
        set_price(&mut self.svm, &usdc_price, USDC_FEED, usdc, 0, -8, now);
        for extra in &self.extra {
            let key = pyth_account(&extra.feed);
            set_price(&mut self.svm, &key, extra.feed, extra.price, 0, -8, now);
        }
    }

    pub fn set_sol_price(&mut self, sol: i64) {
        self.set_prices(sol, USDC_PRICE);
    }

    pub fn age(&mut self, seconds: i64, sol: i64) {
        advance_time(&mut self.svm, seconds);
        self.set_sol_price(sol);
    }

    pub fn mints(&self) -> Vec<Pubkey> {
        let mut mints = vec![self.usdc, self.sol];
        mints.extend(self.extra.iter().map(|extra| extra.mint));
        mints
    }

    pub fn oracles(&self) -> Vec<Pubkey> {
        let mut oracles = vec![self.sol_price, self.usdc_price];
        oracles.extend(self.extra.iter().map(|extra| pyth_account(&extra.feed)));
        oracles
    }

    pub fn add_collateral_token(&mut self, feed: [u8; 32], price: i64, decimals: u8) -> Pubkey {
        let a = self.admin.pubkey();
        let now = self.now();
        set_pyth(&mut self.svm, feed, price, -8, now);
        let admin = self.admin.insecure_clone();
        let mint = create_mint(&mut self.svm, &admin, &a, decimals);
        let ixs = ix_admin_register_asset(&a, &a, &mint, feed, UNCAPPED, 1_000, 3_600, true);
        send(&mut self.svm, &admin, &ixs, &[]).unwrap();
        self.extra.push(Extra { mint, feed, price });
        mint
    }

    pub fn give(&mut self, owner: &Pubkey, mint: &Pubkey, amount: u64) -> Pubkey {
        let admin = self.admin.insecure_clone();
        mint_to_wallet(&mut self.svm, &admin, mint, &admin, owner, amount)
    }

    pub fn lender(&mut self, mint: &Pubkey, amount: u64) -> Keypair {
        let lender = funded_keypair(&mut self.svm);
        self.give(&lender.pubkey(), mint, amount);
        send(&mut self.svm, &lender, &[ix_lender_supply(&lender.pubkey(), mint, amount, 1)], &[]).unwrap();
        lender
    }

    pub fn shares_of(&self, lender: &Pubkey, mint: &Pubkey) -> u64 {
        token_balance(&self.svm, &get_associated_token_address(lender, &share_mint_pda(mint).0))
    }

    pub fn user(&mut self) -> (Keypair, Pubkey) {
        let user = funded_keypair(&mut self.svm);
        let u = user.pubkey();
        send(&mut self.svm, &user, &[ix_user_create_margin(&u, &u)], &[]).unwrap();
        let margin = margin_pda(&u).0;
        (user, margin)
    }

    /// A new token joining a margin that owes something is valued as a close-out would, so the held positions and the
    /// prices go along (they are ignored otherwise).
    pub fn deposit(&mut self, user: &Keypair, mint: &Pubkey, amount: u64) -> TransactionResult {
        self.give(&user.pubkey(), mint, amount);
        let margin = margin_pda(&user.pubkey()).0;
        let mut ix = ix_user_deposit_collateral(&user.pubkey(), &margin, mint, amount);
        if fetch_margin(&self.svm, &user.pubkey()).debt_count > 0 {
            ix.accounts.extend(with_oracles(held_groups(&self.svm, &user.pubkey(), &self.mints()), &self.oracles()));
        }
        send(&mut self.svm, user, &[ix], &[])
    }

    pub fn borrow_ix(&self, user: &Keypair, mint: &Pubkey, amount: u64) -> Instruction {
        let margin = margin_pda(&user.pubkey()).0;
        let groups = health_groups(&self.svm, &user.pubkey(), &self.mints(), Some(mint), Some(mint));
        ix_user_borrow(&user.pubkey(), &margin, mint, amount, u128::MAX, &with_oracles(groups, &self.oracles()))
    }

    pub fn borrow(&mut self, user: &Keypair, mint: &Pubkey, amount: u64) -> TransactionResult {
        let ix = self.borrow_ix(user, mint, amount);
        send(&mut self.svm, user, &[ix], &[])
    }

    pub fn withdraw_ix(&mut self, user: &Keypair, mint: &Pubkey, amount: u64) -> Instruction {
        self.give(&user.pubkey(), mint, 0);
        let margin = margin_pda(&user.pubkey()).0;
        let groups = health_groups(&self.svm, &user.pubkey(), &self.mints(), Some(mint), None);
        ix_user_withdraw_collateral(&user.pubkey(), &margin, mint, amount, 0, &with_oracles(groups, &self.oracles()))
    }

    pub fn withdraw(&mut self, user: &Keypair, mint: &Pubkey, amount: u64) -> TransactionResult {
        let ix = self.withdraw_ix(user, mint, amount);
        send(&mut self.svm, user, &[ix], &[])
    }

    pub fn repay(&mut self, user: &Keypair, mint: &Pubkey, amount: u64, all: bool) -> TransactionResult {
        let margin = margin_pda(&user.pubkey()).0;
        send(&mut self.svm, user, &[ix_user_repay_from_margin(&user.pubkey(), &margin, mint, amount, all)], &[])
    }

    pub fn sol_borrower(&mut self, sol: u64, usdc: u64) -> (Keypair, Pubkey) {
        let (user, margin) = self.user();
        let (sol_mint, usdc_mint) = (self.sol, self.usdc);
        self.deposit(&user, &sol_mint, sol).unwrap();
        self.borrow(&user, &usdc_mint, usdc).unwrap();
        self.withdraw(&user, &usdc_mint, usdc).unwrap();
        (user, margin)
    }

    /// The liquidation tests' margin: 10 SOL against 1,700 USDC borrowed and taken out, so its health at SOL p is
    /// 10p / 1,700. Under the 1.25 borrow line it cannot be opened with SOL at $200 (2,000 / 1,700 = 1.18), so it
    /// opens at $220 (1.29) and SOL goes back to $200: under the borrow line, above the 1.1 liquidation line. The
    /// tests move SOL to $187 or lower (1.1 and under) to make it liquidatable.
    pub fn deep_sol_borrower(&mut self) -> (Keypair, Pubkey) {
        self.sol_borrower_opened_at(10 * SOL, 1_700 * USDC, 22_000_000_000)
    }

    /// `sol_borrower` with SOL at `open_price` while the loan is taken and taken out, then back at $200: a margin
    /// deeper than the 1.25 borrow line lets anyone open at $200.
    pub fn sol_borrower_opened_at(&mut self, sol: u64, usdc: u64, open_price: i64) -> (Keypair, Pubkey) {
        self.set_sol_price(open_price);
        let opened = self.sol_borrower(sol, usdc);
        self.set_sol_price(SOL_AT_200);
        opened
    }

    pub fn liquidator(&mut self, usdc: u64) -> (Keypair, Pubkey, Pubkey) {
        let liquidator = funded_keypair(&mut self.svm);
        let (sol, usdc_mint) = (self.sol, self.usdc);
        let usdc_ata = self.give(&liquidator.pubkey(), &usdc_mint, usdc);
        let sol_ata = self.give(&liquidator.pubkey(), &sol, 0);
        (liquidator, usdc_ata, sol_ata)
    }

    pub fn groups(&self, user: &Pubkey) -> Vec<AccountMeta> {
        margin_groups(&self.svm, user, &self.mints())
    }

    /// Close-outs `user`'s margin: the liquidator repays its debts and takes every token it holds.
    pub fn close_out(&mut self, liquidator: &Keypair, user: &Pubkey) -> TransactionResult {
        let ixs = close_out_ixs(&self.svm, &liquidator.pubkey(), user, &self.mints(), &self.oracles());
        send(&mut self.svm, liquidator, &ixs, &[])
    }

    pub fn debt(&self, margin: &Pubkey, mint: &Pubkey) -> u64 {
        let reserve = fetch_reserve(&self.svm, mint);
        let live = accrue(&reserve, self.now()).unwrap();
        let position = fetch_debt_position(&self.svm, margin, mint);
        debt_shares_to_assets_up(position.borrow_shares, reserve.total_borrow_shares, live.new_total_borrow_assets).unwrap()
    }

    pub fn lender_assets(&self, mint: &Pubkey) -> u64 {
        let reserve = fetch_reserve(&self.svm, mint);
        lender_total_assets(reserve.accounted_liquidity_assets, reserve.total_borrow_assets, reserve.accrued_protocol_fees).unwrap()
    }

    pub fn balance_or_zero(&self, ata: &Pubkey) -> u64 {
        self.svm.get_account(ata).filter(|account| account.data.len() >= 72).map_or(0, |_| token_balance(&self.svm, ata))
    }

    pub fn reserve_vault(&self, mint: &Pubkey) -> Pubkey {
        get_associated_token_address(&reserve_pda(mint).0, mint)
    }

    pub fn check_reserve(&self, mint: &Pubkey, label: &str) {
        let reserve = fetch_reserve(&self.svm, mint);
        let raw = token_balance(&self.svm, &self.reserve_vault(mint));
        let shares = mint_supply(&self.svm, &share_mint_pda(mint).0);
        reserve_invariants(&reserve, raw, shares).unwrap_or_else(|error| panic!("{label}: reserve invariant failed: {error}; cash {} borrows {} debt shares {} fees {} supply shares {} raw {raw} shares {shares}", reserve.accounted_liquidity_assets, reserve.total_borrow_assets, reserve.total_borrow_shares, reserve.accrued_protocol_fees, reserve.total_supply_shares));
    }

    pub fn lamports(&self, key: &Pubkey) -> u64 {
        self.svm.get_account(key).map_or(0, |account| account.lamports)
    }

    pub fn is_gone(&self, key: &Pubkey) -> bool {
        self.svm.get_account(key).is_none_or(|account| account.lamports == 0 && account.data.is_empty())
    }

    pub fn rent_for(&self, key: &Pubkey) -> u64 {
        let len = self.svm.get_account(key).expect("account exists").data.len();
        self.svm.minimum_balance_for_rent_exemption(len)
    }
}

/// What health weighs a fixture asset by: nothing (`HEALTH_WEIGHT_BPS`, 100%).
/// Borrows and withdrawals need collateral value > the borrow line (`BORROW_LINE_BPS`, 1.25) x debt value.
pub fn borrow_weight_bps() -> u64 {
    u64::from(HEALTH_WEIGHT_BPS)
}

/// The smallest borrow of a token that stays in the margin which `collateral` (valued in that token's units) refuses:
/// weight x (collateral + debt) must stay above line x debt, so the line is at weight x collateral / (line - weight).
pub fn line_debt(collateral: u64) -> u64 {
    let weight = u128::from(borrow_weight_bps());
    (u128::from(collateral) * weight).div_ceil(u128::from(BORROW_LINE_BPS) - weight) as u64
}

/// The most collateral value (in the debt's units) that `debt` still refuses: weight x value must stay above
/// line x debt, so anything at or under line x debt / weight is refused.
pub fn line_value(debt: u64) -> u64 {
    (u128::from(debt) * u128::from(BORROW_LINE_BPS) / u128::from(borrow_weight_bps())) as u64
}

pub fn mint_supply(svm: &LiteSVM, mint: &Pubkey) -> u64 {
    let account = svm.get_account(mint).expect("mint exists");
    u64::from_le_bytes(account.data[36..44].try_into().unwrap())
}

pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    pub fn below(&mut self, limit: u64) -> u64 {
        if limit == 0 {
            0
        } else {
            self.next() % limit
        }
    }

    pub fn between(&mut self, low: u64, high: u64) -> u64 {
        low + self.below(high - low + 1)
    }

    pub fn wide(&mut self) -> u128 {
        (u128::from(self.next()) << 64) | u128::from(self.next())
    }

    pub fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

pub fn audit_seed() -> u64 {
    std::env::var("AUDIT_SEED").ok().and_then(|value| value.parse().ok()).unwrap_or(0x5EED_CAFE_F00D_0001)
}

pub fn failure_text(res: TransactionResult) -> String {
    let failure = res.expect_err("transaction should have failed");
    format!("{:?} {}", failure.err, failure.meta.logs.join(" | "))
}
