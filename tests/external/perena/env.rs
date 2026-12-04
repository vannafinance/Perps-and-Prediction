use crate::common::kamino::set_token_balance;
use crate::common::perena::*;
use crate::common::*;
use anchor_lang::prelude::*;
use anchor_lang::solana_program::instruction::{AccountMeta, Instruction};
use litesvm::types::TransactionResult;
use litesvm::LiteSVM;
use solana_keypair::Keypair;
use solana_signer::Signer as SvmSigner;
use vanna_credit_layer::math::{calculate_health, CollateralValuation, DebtValuation};
use vanna_oracle::price::normalize_token_value;

pub(crate) const USDC: u64 = 1_000_000;
pub(crate) const SHARE: u64 = 1_000_000;

pub(crate) struct Env {
    pub(crate) svm: LiteSVM,
    pub(crate) admin: Keypair,
    pub(crate) usdc_price: Pubkey,
}

pub(crate) fn setup() -> Env {
    let mut svm = setup_svm();
    load_perena(&mut svm);
    let usdc_price = set_pyth(&mut svm, USDC_FEED, USDC_PRICE, -8, PERENA_UNIX_TIMESTAMP);
    let admin = funded_keypair(&mut svm);
    let a = admin.pubkey();
    set_upgrade_authority(&mut svm, &a);
    send(&mut svm, &admin, &[ix_initialize_protocol(&a, &Pubkey::new_unique(), &a, 8)], &[]).unwrap();
    send(&mut svm, &admin, &ix_admin_register_asset(&a, &a, &PERENA_USDC, USDC_FEED, UNCAPPED, 1_000, 3_600, true), &[])
        .unwrap();
    send(&mut svm, &admin, &[ix_admin_initialize_reserve(&a, &a, &PERENA_USDC, DEFAULT_RATE_CURVE, 1_000, UNCAPPED, UNCAPPED, 0)], &[]).unwrap();
    for (mint, account) in [(USD_STAR, PERENA_VAULT), (USD_STAR_JUNIOR, PERENA_TRANCHE_STATE)] {
        let ixs = ix_admin_register_collateral(&a, &mint, &anchor_spl::token::ID, perena_oracle(&account), &[]);
        send(&mut svm, &admin, &ixs, &[]).expect("Perena share priced from its vault account");
    }
    send(&mut svm, &admin, &[ix_admin_register_integration(&a, &a, &PERENA, VALIDATOR)], &[]).unwrap();

    let lender = funded_keypair(&mut svm);
    set_token_balance(&mut svm, &lender.pubkey(), &PERENA_USDC, 100_000 * USDC);
    send(&mut svm, &lender, &[ix_lender_supply(&lender.pubkey(), &PERENA_USDC, 100_000 * USDC, 1)], &[]).unwrap();
    Env { svm, admin, usdc_price }
}

pub(crate) fn usd(mint: &Pubkey, amount: u64, price: u64) -> u128 {
    match *mint == PERENA_USDC {
        true => normalize_token_value(amount as u128, USDC_PRICE, -8, 6, false).unwrap(),
        false => normalize_token_value(amount as u128, price as i64, -6, 6, false).unwrap(),
    }
}

pub(crate) fn health_of(collaterals: &[u128], debts: &[u128]) -> u128 {
    let c: Vec<_> = collaterals.iter().map(|v| CollateralValuation { collateral_value: *v }).collect();
    let d: Vec<_> = debts.iter().map(|v| DebtValuation { debt_value: *v }).collect();
    calculate_health(&c, &d).unwrap().health_factor_wad
}

/// The borrow health factor: like `health_of`, each collateral at its full value (`HEALTH_WEIGHT_BPS`).
pub(crate) fn borrow_health_of(collaterals: &[u128], debts: &[u128]) -> u128 {
    let weight = u128::from(HEALTH_WEIGHT_BPS);
    let weighted: Vec<u128> = collaterals.iter().map(|value| value * weight / 10_000).collect();
    health_of(&weighted, debts)
}

pub(crate) fn usdc_debt(amount: u64) -> u128 {
    normalize_token_value(amount as u128, USDC_PRICE, -8, 6, true).unwrap()
}

impl Env {
    pub(crate) fn mints(&self) -> [Pubkey; 3] {
        [PERENA_USDC, USD_STAR, USD_STAR_JUNIOR]
    }

    pub(crate) fn oracles(&self) -> [Pubkey; 3] {
        [self.usdc_price, PERENA_VAULT, PERENA_TRANCHE_STATE]
    }

    pub(crate) fn user_with_usdc(&mut self, amount: u64) -> (Keypair, Pubkey) {
        let user = funded_keypair(&mut self.svm);
        let u = user.pubkey();
        let (margin, _) = margin_pda(&u);
        set_token_balance(&mut self.svm, &u, &PERENA_USDC, amount);
        send(&mut self.svm, &user, &[ix_user_create_margin(&u, &u), ix_user_deposit_collateral(&u, &margin, &PERENA_USDC, amount)], &[])
            .unwrap();
        let vaults: Vec<Instruction> = [USD_STAR, USD_STAR_JUNIOR]
            .iter()
            .map(|mint| ix_create_vault(&u, &margin, mint, &anchor_spl::token::ID))
            .collect();
        send(&mut self.svm, &user, &vaults, &[]).unwrap();
        (user, margin)
    }

    pub(crate) fn rest(&self, user: &Keypair) -> Vec<AccountMeta> {
        with_oracles(margin_groups(&self.svm, &user.pubkey(), &self.mints()), &self.oracles())
    }

    pub(crate) fn execute(&mut self, user: &Keypair, data: Vec<u8>, cpi: &[AccountMeta]) -> TransactionResult {
        let rest = self.rest(user);
        let ix = ix_margin_execute(&user.pubkey(), &PERENA, data, cpi, &rest);
        send(&mut self.svm, user, &[compute_budget(), ix], &[])
    }

    pub(crate) fn deposit(&mut self, user: &Keypair, amount: u64) -> TransactionResult {
        let cpi = perena_vault_accounts(&margin_pda(&user.pubkey()).0);
        self.execute(user, perena_data(EXECUTE_DEPOSIT, amount), &cpi)
    }

    pub(crate) fn withdraw(&mut self, user: &Keypair, shares: u64) -> TransactionResult {
        let cpi = perena_vault_accounts(&margin_pda(&user.pubkey()).0);
        self.execute(user, perena_data(EXECUTE_WITHDRAW, shares), &cpi)
    }

    pub(crate) fn junior_deposit(&mut self, user: &Keypair, amount: u64) -> TransactionResult {
        let cpi = perena_tranche_deposit_accounts(&margin_pda(&user.pubkey()).0);
        self.execute(user, perena_tranche_data(EXECUTE_TRANCHE_DEPOSIT, JUNIOR, amount), &cpi)
    }

    pub(crate) fn junior_withdraw(&mut self, user: &Keypair, shares: u64) -> TransactionResult {
        let cpi = perena_tranche_withdraw_accounts(&margin_pda(&user.pubkey()).0);
        self.execute(user, perena_tranche_data(EXECUTE_TRANCHE_WITHDRAW, JUNIOR, shares), &cpi)
    }

    pub(crate) fn borrow(&mut self, user: &Keypair, amount: u64) -> TransactionResult {
        let u = user.pubkey();
        let groups = health_groups(&self.svm, &u, &self.mints(), Some(&PERENA_USDC), Some(&PERENA_USDC));
        let ix = ix_user_borrow(&u, &margin_pda(&u).0, &PERENA_USDC, amount, u128::MAX, &with_oracles(groups, &self.oracles()));
        send(&mut self.svm, user, &[compute_budget(), ix], &[])
    }

    pub(crate) fn balance(&self, margin: &Pubkey, mint: &Pubkey) -> u64 {
        token_balance(&self.svm, &margin_vault_ata(margin, mint))
    }
}
