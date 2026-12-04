use crate::common::*;
use crate::env::*;
use anchor_lang::prelude::*;
use anchor_lang::solana_program::clock::Clock;
use anchor_lang::solana_program::instruction::Instruction;
use anchor_lang::{InstructionData, ToAccountMetas};
use anchor_spl::token_2022::spl_token_2022;
use solana_keypair::Keypair;
use solana_signer::Signer as SvmSigner;
use solana_system_interface::instruction::create_account;
use spl_token_2022::extension::{transfer_fee, ExtensionType};

const FEE_FEED: [u8; 32] = [7u8; 32];
const FEE_BPS: u16 = 1_000;

struct Fee {
    env: Env,
    mint: Pubkey,
}

fn fee_env() -> Fee {
    let mut env = setup();
    let admin = env.admin.insecure_clone();
    let a = admin.pubkey();
    let mint = Keypair::new();
    let len = ExtensionType::try_calculate_account_len::<spl_token_2022::state::Mint>(&[ExtensionType::TransferFeeConfig]).unwrap();
    let rent = env.svm.minimum_balance_for_rent_exemption(len);
    let ixs = vec![
        create_account(&a, &mint.pubkey(), rent, len as u64, &TOKEN_2022),
        transfer_fee::instruction::initialize_transfer_fee_config(&TOKEN_2022, &mint.pubkey(), Some(&a), Some(&a), FEE_BPS, u64::MAX).unwrap(),
        spl_token_2022::instruction::initialize_mint2(&TOKEN_2022, &mint.pubkey(), &a, None, 6).unwrap(),
    ];
    send(&mut env.svm, &admin, &ixs, &[&mint]).unwrap();
    let mint = mint.pubkey();
    let now = env.svm.get_sysvar::<Clock>().unix_timestamp;
    let feed = set_pyth(&mut env.svm, FEE_FEED, USDC_PRICE, -8, now);
    let oracle = pyth_oracle(&FEE_FEED, 3_600, 1_000);
    let register = [
        ix_set_price_source(&a, &mint, oracle, &[]),
        ix_register_token_with(&a, &a, &mint, &TOKEN_2022, &[feed], UNCAPPED, true, true),
    ];
    send(&mut env.svm, &admin, &register, &[]).unwrap();
    let reserve = reserve_pda(&mint).0;
    let init = Instruction {
        program_id: vanna_credit_layer::ID,
        accounts: vanna_credit_layer::accounts::AdminInitializeReserve {
            admin: a,
            payer: a,
            protocol_config: protocol_config_pda().0,
            asset_config: asset_config_pda(&mint).0,
            underlying_mint: mint,
            reserve,
            liquidity_vault: ata_for(&reserve, &mint, &TOKEN_2022),
            share_mint: share_mint_pda(&mint).0,
            token_program: TOKEN_2022,
            share_token_program: anchor_spl::token::ID,
            associated_token_program: anchor_spl::associated_token::ID,
            system_program: anchor_lang::system_program::ID,
        }
        .to_account_metas(None),
        data: vanna_credit_layer::instruction::AdminInitializeReserve { rate_curve: DEFAULT_RATE_CURVE, reserve_factor_bps: 1_000, supply_cap: UNCAPPED, borrow_cap: UNCAPPED, status: 0 }.data(),
    };
    send(&mut env.svm, &admin, &[init], &[]).unwrap();
    env.extra.push(Extra { mint, feed: FEE_FEED, price: USDC_PRICE });
    Fee { env, mint }
}

impl Fee {
    fn wallet_of(&self, owner: &Pubkey) -> Pubkey {
        ata_for(owner, &self.mint, &TOKEN_2022)
    }

    fn mint_to(&mut self, owner: &Pubkey, amount: u64) -> Pubkey {
        let admin = self.env.admin.insecure_clone();
        let mint = self.mint;
        mint_to_wallet_with(&mut self.env.svm, &admin, &mint, &TOKEN_2022, &admin, owner, amount)
    }

    fn to_2022(&self, ix: &mut Instruction, owners: &[Pubkey], program_at: usize) {
        for meta in ix.accounts.iter_mut() {
            for owner in owners {
                if meta.pubkey == get_associated_token_address(owner, &self.mint) {
                    meta.pubkey = ata_for(owner, &self.mint, &TOKEN_2022);
                }
            }
        }
        ix.accounts[program_at].pubkey = TOKEN_2022;
    }

    fn pool(&self) -> Pubkey {
        reserve_pda(&self.mint).0
    }

    fn pool_vault(&self) -> Pubkey {
        ata_for(&self.pool(), &self.mint, &TOKEN_2022)
    }

    fn supply(&mut self, lender: &Keypair, amount: u64) {
        let l = lender.pubkey();
        self.mint_to(&l, amount);
        let mut ix = ix_lender_supply(&l, &self.mint, amount, 1);
        self.to_2022(&mut ix, &[l, self.pool()], 8);
        send(&mut self.env.svm, lender, &[ix], &[]).unwrap_or_else(|e| panic!("supply: {:#?}", e.meta.logs));
    }

    fn borrower(&mut self, sol: u64, amount: u64) -> (Keypair, Pubkey) {
        let (user, margin) = self.env.user();
        let sol_mint = self.env.sol;
        self.env.deposit(&user, &sol_mint, sol).unwrap();
        let (mints, oracles) = (self.mints(), self.oracles());
        let u = user.pubkey();
        let mint = self.mint;
        let groups = health_groups(&self.env.svm, &u, &mints, Some(&mint), Some(&mint));
        let mut ix = ix_user_borrow(&u, &margin, &mint, amount, u128::MAX, &with_oracles(groups, &oracles));
        self.to_2022(&mut ix, &[margin, self.pool()], 9);
        send(&mut self.env.svm, &user, &[ix], &[]).unwrap_or_else(|e| panic!("borrow: {:#?}", e.meta.logs));
        (user, margin)
    }

    fn mints(&self) -> Vec<Pubkey> {
        self.env.mints()
    }

    fn oracles(&self) -> Vec<Pubkey> {
        self.env.oracles()
    }

    fn debt(&self, margin: &Pubkey) -> u64 {
        use vanna_credit_layer::math::accrue;
        use vanna_credit_layer::math::debt_shares_to_assets_up;
        let reserve = fetch_reserve(&self.env.svm, &self.mint);
        let live = accrue(&reserve, self.env.now()).unwrap();
        let position = fetch_debt_position(&self.env.svm, margin, &self.mint);
        debt_shares_to_assets_up(position.borrow_shares, reserve.total_borrow_shares, live.new_total_borrow_assets).unwrap()
    }
}

#[test]
fn every_pool_path_counts_only_what_actually_arrived_after_the_fee() {
    let mut fee = fee_env();
    let mint = fee.mint;
    let lender = funded_keypair(&mut fee.env.svm);
    fee.supply(&lender, 40_000 * USDC);
    let reserve = fetch_reserve(&fee.env.svm, &mint);
    assert_eq!(reserve.accounted_liquidity_assets, 36_000 * USDC, "a 10% fee on the way in");
    assert_eq!(token_balance(&fee.env.svm, &fee.pool_vault()), 36_000 * USDC);

    let l = lender.pubkey();
    let mut redeem = ix_lender_redeem(&l, &mint, 9_000 * USDC, 1);
    fee.to_2022(&mut redeem, &[l, fee.pool()], 8);
    send(&mut fee.env.svm, &lender, &[redeem], &[]).unwrap_or_else(|e| panic!("redeem: {:#?}", e.meta.logs));
    assert_eq!(fetch_reserve(&fee.env.svm, &mint).accounted_liquidity_assets, 27_000 * USDC, "the pool counts what left");
    assert_eq!(token_balance(&fee.env.svm, &fee.wallet_of(&l)), 8_100 * USDC, "the lender bears the fee on the way out");
    assert_eq!(token_balance(&fee.env.svm, &fee.pool_vault()), 27_000 * USDC);
}

#[test]
fn borrow_and_repay_with_a_fee_leave_the_debt_and_the_pool_exact() {
    let mut fee = fee_env();
    let mint = fee.mint;
    let lender = funded_keypair(&mut fee.env.svm);
    fee.supply(&lender, 40_000 * USDC);
    let (user, margin) = fee.borrower(10 * SOL, 1_000 * USDC);
    let vault = fee.wallet_of(&margin);
    assert_eq!(token_balance(&fee.env.svm, &vault), 900 * USDC, "the fee came out of the loan");
    assert_eq!(fee.debt(&margin), 1_000 * USDC, "the whole loan is owed");

    let u = user.pubkey();
    let repay = |fee: &mut Fee, amount: u64, all: bool| {
        let mut ix = ix_user_repay_from_margin(&u, &margin, &mint, amount, all);
        fee.to_2022(&mut ix, &[margin, fee.pool()], 8);
        send(&mut fee.env.svm, &user, &[ix], &[])
    };
    let cash_before = fetch_reserve(&fee.env.svm, &mint).accounted_liquidity_assets;
    repay(&mut fee, 100 * USDC, false).unwrap_or_else(|e| panic!("repay: {:#?}", e.meta.logs));
    let reserve = fetch_reserve(&fee.env.svm, &mint);
    assert_eq!(reserve.accounted_liquidity_assets, cash_before + 100 * USDC, "asking to repay 100 delivers 100");
    assert_eq!(fee.debt(&margin), 900 * USDC);

    fee.mint_to(&u, 2_000 * USDC);
    let transfer = spl_token_2022::instruction::transfer_checked(&TOKEN_2022, &fee.wallet_of(&u), &mint, &vault, &u, &[], 2_000 * USDC, 6).unwrap();
    send(&mut fee.env.svm, &user, &[transfer], &[]).unwrap();
    repay(&mut fee, 0, true).unwrap_or_else(|e| panic!("repay all: {:#?}", e.meta.logs));
    assert_eq!(fetch_margin(&fee.env.svm, &u).debt_count, 0);
    let reserve = fetch_reserve(&fee.env.svm, &mint);
    assert_eq!((reserve.total_borrow_assets, reserve.total_borrow_shares), (0, 0));
    assert_eq!(reserve.accounted_liquidity_assets, cash_before + 1_000 * USDC, "the pool got the whole loan back");
    assert_eq!(token_balance(&fee.env.svm, &fee.pool_vault()), reserve.accounted_liquidity_assets);
}

#[test]
fn a_debt_in_a_token_with_a_transfer_fee_is_repaid_grossed_up_so_the_pool_gets_all_of_it() {
    let mut fee = fee_env();
    let mint = fee.mint;
    let lender = funded_keypair(&mut fee.env.svm);
    fee.supply(&lender, 40_000 * USDC);
    // 10 SOL and the 1,530 of the 1,700 borrowed that arrived; at SOL $30: (300 + 1,530) / 1,700 = 1.08.
    let (user, margin) = fee.borrower(10 * SOL, 1_700 * USDC);
    fee.env.set_sol_price(3_000_000_000);
    let liquidator = funded_keypair(&mut fee.env.svm);
    let l = liquidator.pubkey();
    fee.mint_to(&l, 5_000 * USDC);
    let debt = fee.debt(&margin);
    let cash_before = fetch_reserve(&fee.env.svm, &mint).accounted_liquidity_assets;
    fee.env.close_out(&liquidator, &user.pubkey()).unwrap_or_else(|e| panic!("close-out: {:#?}", e.meta.logs));
    let reserve = fetch_reserve(&fee.env.svm, &mint);
    assert_eq!(reserve.accounted_liquidity_assets, cash_before + debt, "the pool receives the whole debt, net of the fee");
    assert_eq!(fee.debt(&margin), 0);
    let sol = fee.env.sol;
    assert_eq!(token_balance(&fee.env.svm, &get_associated_token_address(&l, &sol)), 10 * SOL);
}

#[test]
fn a_collateral_with_a_fee_reaches_the_liquidator_net_of_it_and_never_counts_it_for_the_margin() {
    let mut fee = fee_env();
    let (mint, usdc) = (fee.mint, fee.env.usdc);
    let (user, margin) = fee.env.user();
    let u = user.pubkey();
    fee.mint_to(&u, 2_000 * USDC);
    let mut deposit = ix_user_deposit_collateral_with(&u, &margin, &mint, &TOKEN_2022, 2_000 * USDC);
    fee.to_2022(&mut deposit, &[], 7);
    send(&mut fee.env.svm, &user, &[deposit], &[]).unwrap_or_else(|e| panic!("deposit: {:#?}", e.meta.logs));
    let vault = fee.wallet_of(&margin);
    assert_eq!(token_balance(&fee.env.svm, &vault), 1_800 * USDC, "only what arrives is collateral");
    let groups = health_groups(&fee.env.svm, &u, &fee.mints(), Some(&usdc), Some(&usdc));
    let oracles = fee.oracles();
    let borrow = ix_user_borrow(&u, &margin, &usdc, 1_500 * USDC, u128::MAX, &with_oracles(groups, &oracles));
    send(&mut fee.env.svm, &user, &[borrow], &[]).unwrap_or_else(|e| panic!("borrow: {:#?}", e.meta.logs));
    // 1,800 tokens at $1 against $1,500 are 1.2, under the 1.25 borrow line, so the loan leaves with the token at $1.05 (1.26).
    fee.env.extra[0].price = 105_000_000;
    fee.env.set_sol_price(SOL_AT_200);
    fee.env.withdraw(&user, &usdc, 1_500 * USDC).unwrap();
    // At $0.75 the 1,800 tokens are worth $1,350 against $1,500: insolvent.
    fee.env.extra[0].price = 75_000_000;
    fee.env.set_sol_price(SOL_AT_200);
    let (liquidator, _, _) = fee.env.liquidator(5_000 * USDC);
    let l = liquidator.pubkey();
    let held = token_balance(&fee.env.svm, &vault);
    fee.env.close_out(&liquidator, &u).unwrap_or_else(|e| panic!("close-out: {:#?}", e.meta.logs));
    assert_eq!(token_balance(&fee.env.svm, &vault), 0, "every token leaves the margin");
    assert_eq!(token_balance(&fee.env.svm, &fee.wallet_of(&l)), held - held.div_ceil(10), "the liquidator receives it net of the fee, which rounds up");
    assert_eq!(fetch_margin(&fee.env.svm, &u).debt_count, 0, "repaid and the shortfall written off");
}

#[test]
fn the_treasury_share_is_paid_in_the_debt_token_while_a_fee_token_is_seized() {
    let mut fee = fee_env();
    let (mint, usdc) = (fee.mint, fee.env.usdc);
    let (user, margin) = fee.env.user();
    let u = user.pubkey();
    fee.mint_to(&u, 2_000 * USDC);
    let mut deposit = ix_user_deposit_collateral_with(&u, &margin, &mint, &TOKEN_2022, 2_000 * USDC);
    fee.to_2022(&mut deposit, &[], 7);
    send(&mut fee.env.svm, &user, &[deposit], &[]).unwrap_or_else(|e| panic!("deposit: {:#?}", e.meta.logs));
    let groups = health_groups(&fee.env.svm, &u, &fee.mints(), Some(&usdc), Some(&usdc));
    let oracles = fee.oracles();
    let borrow = ix_user_borrow(&u, &margin, &usdc, 1_500 * USDC, u128::MAX, &with_oracles(groups, &oracles));
    send(&mut fee.env.svm, &user, &[borrow], &[]).unwrap_or_else(|e| panic!("borrow: {:#?}", e.meta.logs));
    fee.env.extra[0].price = 105_000_000;
    fee.env.set_sol_price(SOL_AT_200);
    fee.env.withdraw(&user, &usdc, 1_500 * USDC).unwrap();
    // 1,800 tokens at $0.88 against $1,500: 1.056, solvent, with a $84 surplus.
    fee.env.extra[0].price = 88_000_000;
    fee.env.set_sol_price(SOL_AT_200);

    let (liquidator, usdc_ata, _) = fee.env.liquidator(5_000 * USDC);
    let debt = fee.env.debt(&margin, &usdc);
    let meta = fee.env.close_out(&liquidator, &u).unwrap_or_else(|e| panic!("close-out: {:#?}", e.meta.logs));
    let liquidated: vanna_credit_layer::events::Liquidated = cpi_event(&meta);
    assert!(liquidated.collateral_value >= liquidated.debt_value, "solvent");
    assert_eq!(5_000 * USDC - token_balance(&fee.env.svm, &usdc_ata), debt, "the liquidator pays the debt and nothing else");
    let l = liquidator.pubkey();
    assert_eq!(token_balance(&fee.env.svm, &fee.wallet_of(&l)), 1_800 * USDC - 180 * USDC, "1,800 tokens less their 10% fee");
}
