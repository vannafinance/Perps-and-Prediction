mod common;

use anchor_lang::prelude::*;
use anchor_lang::solana_program::clock::Clock;
use anchor_lang::solana_program::instruction::Instruction;
use anchor_lang::{InstructionData, ToAccountMetas};
use anchor_spl::token_2022::spl_token_2022;
use common::*;
use litesvm::types::TransactionResult;
use litesvm::LiteSVM;
use solana_keypair::Keypair;
use solana_signer::Signer as SvmSigner;
use solana_system_interface::instruction::create_account;
use spl_token_2022::extension::ExtensionType;
use vanna_credit_layer::errors::VannaError;

const USDC: u64 = 1_000_000;
const SOL: u64 = 1_000_000_000;
const FEE_FEED: [u8; 32] = [7u8; 32];

struct Env {
    svm: LiteSVM,
    admin: Keypair,
    usdc: Pubkey,
    sol: Pubkey,
}

fn setup() -> Env {
    let mut svm = setup_svm();
    let admin = funded_keypair(&mut svm);
    let a = admin.pubkey();
    set_upgrade_authority(&mut svm, &a);
    send(&mut svm, &admin, &[ix_initialize_protocol(&a, &Pubkey::new_unique(), &a, 8)], &[]).unwrap();
    let usdc = create_mint(&mut svm, &admin, &a, USDC_DECIMALS);
    let sol = create_mint(&mut svm, &admin, &a, WSOL_DECIMALS);
    for (mint, feed) in [(usdc, USDC_FEED), (sol, WSOL_FEED)] {
        send(&mut svm, &admin, &ix_admin_register_asset(&a, &a, &mint, feed, UNCAPPED, 1_000, 3_600, true), &[])
            .unwrap();
    }
    send(&mut svm, &admin, &[ix_admin_initialize_reserve(&a, &a, &usdc, DEFAULT_RATE_CURVE, 1_000, UNCAPPED, UNCAPPED, 0)], &[]).unwrap();
    Env { svm, admin, usdc, sol }
}

impl Env {
    fn give(&mut self, owner: &Pubkey, mint: &Pubkey, amount: u64) -> Pubkey {
        let admin = self.admin.insecure_clone();
        mint_to_wallet(&mut self.svm, &admin, mint, &admin, owner, amount)
    }

    fn lender(&mut self, mint: &Pubkey, amount: u64) -> Keypair {
        let lender = funded_keypair(&mut self.svm);
        self.give(&lender.pubkey(), mint, amount);
        lender
    }

    fn supply(&mut self, lender: &Keypair, mint: &Pubkey, amount: u64) -> TransactionResult {
        send(&mut self.svm, lender, &[ix_lender_supply(&lender.pubkey(), mint, amount, 1)], &[])
    }

    fn shares(&self, lender: &Pubkey, mint: &Pubkey) -> u64 {
        token_balance(&self.svm, &get_associated_token_address(lender, &share_mint_pda(mint).0))
    }

    fn sol_user(&mut self, sol: u64) -> (Keypair, Pubkey) {
        let user = funded_keypair(&mut self.svm);
        let (margin, _) = margin_pda(&user.pubkey());
        let sol_mint = self.sol;
        self.give(&user.pubkey(), &sol_mint, sol);
        let u = user.pubkey();
        send(&mut self.svm, &user, &[ix_user_create_margin(&u, &u), ix_user_deposit_collateral(&u, &margin, &sol_mint, sol)], &[]).unwrap();
        (user, margin)
    }
}

fn token_2022_mint(svm: &mut LiteSVM, payer: &Keypair, extensions: &[ExtensionType], init: impl Fn(&Pubkey) -> Vec<Instruction>, freeze: Option<&Pubkey>) -> Pubkey {
    let mint = Keypair::new();
    let len = ExtensionType::try_calculate_account_len::<spl_token_2022::state::Mint>(extensions).unwrap();
    let rent = svm.minimum_balance_for_rent_exemption(len);
    let mut ixs = vec![create_account(&payer.pubkey(), &mint.pubkey(), rent, len as u64, &TOKEN_2022)];
    ixs.extend(init(&mint.pubkey()));
    ixs.push(spl_token_2022::instruction::initialize_mint2(&TOKEN_2022, &mint.pubkey(), &payer.pubkey(), freeze, 6).unwrap());
    send(svm, payer, &ixs, &[&mint]).unwrap_or_else(|e| panic!("create mint: {:#?}", e.meta.logs));
    mint.pubkey()
}

fn register(env: &mut Env, token_program: &Pubkey, mint: &Pubkey, accept: bool) -> TransactionResult {
    let a = env.admin.pubkey();
    let now = env.svm.get_sysvar::<Clock>().unix_timestamp;
    let feed = set_pyth(&mut env.svm, FEE_FEED, USDC_PRICE, -8, now);
    let oracle = pyth_oracle(&FEE_FEED, 3_600, 1_000);
    let ixs = [
        ix_set_price_source(&a, mint, oracle, &[]),
        ix_register_token_with(&a, &a, mint, token_program, &[feed], UNCAPPED, true, accept),
    ];
    let admin = env.admin.insecure_clone();
    send(&mut env.svm, &admin, &ixs, &[])
}

#[test]
fn burning_pool_shares_outside_vanna_takes_nothing_from_the_next_lender() {
    let mut env = setup();
    let usdc = env.usdc;
    let attacker = env.lender(&usdc, 50_000 * USDC);
    env.supply(&attacker, &usdc, 50_000 * USDC).unwrap();
    let share_mint = share_mint_pda(&usdc).0;
    let attacker_shares = get_associated_token_address(&attacker.pubkey(), &share_mint);
    let held = token_balance(&env.svm, &attacker_shares);
    assert_eq!(held, 50_000 * USDC - 1_000, "the first deposit locks 1,000 shares for good");
    let burn = spl_token_interface::instruction::burn(&spl_token_interface::ID, &attacker_shares, &share_mint, &attacker.pubkey(), &[], held - 1).unwrap();
    send(&mut env.svm, &attacker, &[burn], &[]).expect("anyone can burn their own shares");

    let victim = env.lender(&usdc, 99_999 * USDC);
    env.supply(&victim, &usdc, 99_999 * USDC).expect("the deposit is priced from Vanna's own share count");
    let victim_shares = env.shares(&victim.pubkey(), &usdc);
    assert_eq!(victim_shares, 99_999 * USDC, "one share per unit, as before the burn");
    let reserve = fetch_reserve(&env.svm, &usdc);
    assert_eq!(reserve.total_supply_shares, 149_999 * USDC, "burned shares still count");
    reserve_invariants(&reserve, token_balance(&env.svm, &reserve.liquidity_vault), fetch_mint_supply(&env.svm, &share_mint)).unwrap();

    send(&mut env.svm, &attacker, &[ix_lender_redeem(&attacker.pubkey(), &usdc, 1, 1)], &[]).unwrap();
    assert_eq!(token_balance(&env.svm, &get_associated_token_address(&attacker.pubkey(), &usdc)), 1, "one share is worth one unit");
    send(&mut env.svm, &victim, &[ix_lender_redeem(&victim.pubkey(), &usdc, victim_shares, 1)], &[]).unwrap();
    assert_eq!(token_balance(&env.svm, &get_associated_token_address(&victim.pubkey(), &usdc)), 99_999 * USDC, "the victim gets everything back");
}

#[test]
fn the_first_deposit_must_cover_the_locked_shares() {
    let mut env = setup();
    let usdc = env.usdc;
    let lender = env.lender(&usdc, 2 * USDC);
    assert_vanna_error(env.supply(&lender, &usdc, 1_000), VannaError::BelowMinimumInitialSupply);
    env.supply(&lender, &usdc, 1_001).expect("one share more than the locked amount");
    assert_eq!(env.shares(&lender.pubkey(), &usdc), 1);
    assert_eq!(fetch_reserve(&env.svm, &usdc).total_supply_shares, 1_001);
}

#[test]
fn a_reserve_vault_created_in_advance_does_not_block_the_reserve() {
    let mut env = setup();
    let sol = env.sol;
    let griefer = funded_keypair(&mut env.svm);
    let reserve = reserve_pda(&sol).0;
    send(&mut env.svm, &griefer, &[ix_create_vault(&griefer.pubkey(), &reserve, &sol, &anchor_spl::token::ID)], &[]).unwrap();
    let vault = get_associated_token_address(&reserve, &sol);
    let source = env.give(&griefer.pubkey(), &sol, SOL);
    let gift = spl_token_interface::instruction::transfer(&spl_token_interface::ID, &source, &vault, &griefer.pubkey(), &[], SOL).unwrap();
    send(&mut env.svm, &griefer, &[gift], &[]).unwrap();

    let a = env.admin.pubkey();
    let admin = env.admin.insecure_clone();
    send(&mut env.svm, &admin, &[ix_admin_initialize_reserve(&a, &a, &sol, DEFAULT_RATE_CURVE, 1_000, UNCAPPED, UNCAPPED, 0)], &[])
        .expect("the existing vault is reused");
    let pool = fetch_reserve(&env.svm, &sol);
    assert_eq!((pool.liquidity_vault, pool.accounted_liquidity_assets), (vault, 0), "a gift is not counted");
    let lender = env.lender(&sol, 10 * SOL);
    env.supply(&lender, &sol, 10 * SOL).unwrap();
    assert_eq!(env.shares(&lender.pubkey(), &sol), 10 * SOL - 1_000);
}

#[test]
fn only_the_upgrade_authority_can_initialize_the_protocol() {
    let mut svm = setup_svm();
    let deployer = funded_keypair(&mut svm);
    let squatter = funded_keypair(&mut svm);
    let key = program_data_address();
    let mut account = svm.get_account(&key).expect("program data");
    assert_eq!(u32::from_le_bytes(account.data[..4].try_into().unwrap()), 3, "an upgradeable program's data account");
    account.data[12] = 1;
    account.data[13..45].copy_from_slice(deployer.pubkey().as_ref());
    svm.set_account(key, account).unwrap();

    let s = squatter.pubkey();
    let res = send(&mut svm, &squatter, &[ix_initialize_protocol(&s, &Pubkey::new_unique(), &s, 8)], &[]);
    assert_vanna_error(res, VannaError::Unauthorized);
    let d = deployer.pubkey();
    let mut wrong = ix_initialize_protocol(&d, &Pubkey::new_unique(), &d, 8);
    wrong.accounts[3].pubkey = Pubkey::new_unique();
    assert!(send(&mut svm, &deployer, &[wrong], &[]).is_err(), "only this program's own data account");
    send(&mut svm, &deployer, &[ix_initialize_protocol(&d, &Pubkey::new_unique(), &d, 8)], &[]).expect("the deployer initializes");
    assert_eq!(fetch_protocol_config(&svm).admin, d);
}

#[test]
fn a_frozen_vault_counts_for_nothing_and_cannot_be_seized() {
    let mut env = setup();
    let a = env.admin.pubkey();
    let admin = env.admin.insecure_clone();
    let frozen = Keypair::new();
    let len = spl_token_interface::state::Mint::LEN;
    let rent = env.svm.minimum_balance_for_rent_exemption(len);
    let ixs = [
        create_account(&a, &frozen.pubkey(), rent, len as u64, &spl_token_interface::ID),
        spl_token_interface::instruction::initialize_mint2(&spl_token_interface::ID, &frozen.pubkey(), &a, Some(&a), 6).unwrap(),
    ];
    send(&mut env.svm, &admin, &ixs, &[&frozen]).unwrap();
    let mint = frozen.pubkey();
    let now = env.svm.get_sysvar::<Clock>().unix_timestamp;
    set_pyth(&mut env.svm, FEE_FEED, USDC_PRICE, -8, now);
    send(&mut env.svm, &admin, &ix_admin_register_asset(&a, &a, &mint, FEE_FEED, UNCAPPED, 1_000, 3_600, true), &[])
        .unwrap();
    let usdc = env.usdc;
    let lender = env.lender(&usdc, 10_000 * USDC);
    env.supply(&lender, &usdc, 10_000 * USDC).unwrap();

    let user = funded_keypair(&mut env.svm);
    let u = user.pubkey();
    let (margin, _) = margin_pda(&u);
    env.give(&u, &mint, 2_000 * USDC);
    send(&mut env.svm, &user, &[ix_user_create_margin(&u, &u), ix_user_deposit_collateral(&u, &margin, &mint, 2_000 * USDC)], &[]).unwrap();
    let mints = [usdc, env.sol, mint];
    let oracles = [pyth_account(&USDC_FEED), pyth_account(&WSOL_FEED), pyth_account(&FEE_FEED)];
    let borrow = |env: &mut Env, amount: u64| {
        let groups = health_groups(&env.svm, &u, &mints, Some(&usdc), Some(&usdc));
        let ix = ix_user_borrow(&u, &margin, &usdc, amount, u128::MAX, &with_oracles(groups, &oracles));
        send(&mut env.svm, &user, &[ix], &[])
    };
    borrow(&mut env, 1_000 * USDC).expect("2,000 of the token backs 1,000 USDC");

    env.give(&u, &usdc, 0);
    let usdc_groups = health_groups(&env.svm, &u, &mints, Some(&usdc), None);
    let take_usdc = ix_user_withdraw_collateral(&u, &margin, &usdc, 1_000 * USDC, 0, &with_oracles(usdc_groups, &oracles));
    send(&mut env.svm, &user, &[take_usdc], &[]).expect("the borrowed USDC leaves the margin");

    let vault = margin_vault_ata(&margin, &mint);
    let freeze = spl_token_interface::instruction::freeze_account(&spl_token_interface::ID, &vault, &mint, &a, &[]).unwrap();
    send(&mut env.svm, &admin, &[freeze], &[]).unwrap();
    assert_vanna_error(borrow(&mut env, USDC), VannaError::HealthFactorTooLow);

    // A close-out cannot move a frozen balance: the liquidator repays the whole debt and the frozen tokens, which
    // count for nothing, stay with the margin.
    let frozen_balance = token_balance(&env.svm, &vault);
    let liquidator = funded_keypair(&mut env.svm);
    let l = liquidator.pubkey();
    env.give(&l, &usdc, 2_000 * USDC);
    let ixs = close_out_ixs(&env.svm, &l, &u, &mints, &oracles);
    send(&mut env.svm, &liquidator, &ixs, &[]).expect("the debt is repaid in full");
    assert_eq!(token_balance(&env.svm, &vault), frozen_balance, "nothing frozen moved");
    assert_eq!(fetch_margin(&env.svm, &u).debt_count, 0);
}

#[test]
fn issuer_controlled_mints_need_an_explicit_acceptance() {
    use spl_token_2022::extension::{default_account_state, pausable, scaled_ui_amount, transfer_fee, transfer_hook};
    use spl_token_2022::state::AccountState;
    let mut env = setup();
    let admin = env.admin.insecure_clone();
    let a = admin.pubkey();
    send(&mut env.svm, &admin, &[ix_admin_set_margin_limits(&a, 24, 2)], &[]).unwrap();
    let refused_then_accepted = |env: &mut Env, program: &Pubkey, mint: &Pubkey, what: &str| {
        assert_vanna_error(register(env, program, mint, false), VannaError::IssuerControlsNotAccepted);
        register(env, program, mint, true).unwrap_or_else(|e| panic!("{what}, accepted: {:#?}", e.meta.logs));
    };

    let delegate = token_2022_mint(&mut env.svm, &admin, &[ExtensionType::PermanentDelegate], |m| {
        vec![spl_token_2022::instruction::initialize_permanent_delegate(&TOKEN_2022, m, &a).unwrap()]
    }, None);
    refused_then_accepted(&mut env, &TOKEN_2022, &delegate, "a permanent delegate");

    let paused = token_2022_mint(&mut env.svm, &admin, &[ExtensionType::Pausable], |m| vec![pausable::instruction::initialize(&TOKEN_2022, m, &a).unwrap()], None);
    refused_then_accepted(&mut env, &TOKEN_2022, &paused, "pausable");

    let quiet_hook = token_2022_mint(&mut env.svm, &admin, &[ExtensionType::TransferHook], |m| {
        vec![transfer_hook::instruction::initialize(&TOKEN_2022, m, Some(a), None).unwrap()]
    }, None);
    refused_then_accepted(&mut env, &TOKEN_2022, &quiet_hook, "a hook with no program yet");

    let closable = token_2022_mint(&mut env.svm, &admin, &[ExtensionType::MintCloseAuthority], |m| {
        vec![spl_token_2022::instruction::initialize_mint_close_authority(&TOKEN_2022, m, Some(&a)).unwrap()]
    }, None);
    refused_then_accepted(&mut env, &TOKEN_2022, &closable, "a close authority, which could recreate the mint");

    let rescaled = token_2022_mint(&mut env.svm, &admin, &[ExtensionType::ScaledUiAmount], |m| {
        vec![scaled_ui_amount::instruction::initialize(&TOKEN_2022, m, Some(a), 1.0).unwrap()]
    }, None);
    refused_then_accepted(&mut env, &TOKEN_2022, &rescaled, "a multiplier the issuer can change");

    let fee_changer = token_2022_mint(&mut env.svm, &admin, &[ExtensionType::TransferFeeConfig], |m| {
        vec![transfer_fee::instruction::initialize_transfer_fee_config(&TOKEN_2022, m, Some(&a), Some(&a), 10, 1_000).unwrap()]
    }, None);
    refused_then_accepted(&mut env, &TOKEN_2022, &fee_changer, "a fee the issuer can raise");

    let freezable = token_2022_mint(&mut env.svm, &admin, &[], |_| vec![], Some(&a));
    refused_then_accepted(&mut env, &TOKEN_2022, &freezable, "a freeze authority");
    let classic = create_mint(&mut env.svm, &admin, &a, 6);
    let frozen_classic = Keypair::new();
    let len = spl_token_interface::state::Mint::LEN;
    let rent = env.svm.minimum_balance_for_rent_exemption(len);
    let ixs = [
        create_account(&a, &frozen_classic.pubkey(), rent, len as u64, &spl_token_interface::ID),
        spl_token_interface::instruction::initialize_mint2(&spl_token_interface::ID, &frozen_classic.pubkey(), &a, Some(&a), 6).unwrap(),
    ];
    send(&mut env.svm, &admin, &ixs, &[&frozen_classic]).unwrap();
    refused_then_accepted(&mut env, &anchor_spl::token::ID, &frozen_classic.pubkey(), "a classic mint with a freeze authority");
    register(&mut env, &anchor_spl::token::ID, &classic, false).expect("a classic mint nobody can freeze");

    let fixed_fee = token_2022_mint(&mut env.svm, &admin, &[ExtensionType::TransferFeeConfig], |m| {
        vec![transfer_fee::instruction::initialize_transfer_fee_config(&TOKEN_2022, m, None, Some(&a), 10, 1_000).unwrap()]
    }, None);
    register(&mut env, &TOKEN_2022, &fixed_fee, false).expect("a fee nobody can change is handled, not refused");

    let live_hook = token_2022_mint(&mut env.svm, &admin, &[ExtensionType::TransferHook], |m| {
        vec![transfer_hook::instruction::initialize(&TOKEN_2022, m, Some(a), Some(VALIDATOR)).unwrap()]
    }, None);
    assert_vanna_error(register(&mut env, &TOKEN_2022, &live_hook, true), VannaError::UnsupportedTokenExtension);

    let born_frozen = token_2022_mint(&mut env.svm, &admin, &[ExtensionType::DefaultAccountState], |m| {
        vec![default_account_state::instruction::initialize_default_account_state(&TOKEN_2022, m, &AccountState::Frozen).unwrap()]
    }, Some(&a));
    assert_vanna_error(register(&mut env, &TOKEN_2022, &born_frozen, true), VannaError::UnsupportedTokenExtension);

    let soulbound = token_2022_mint(&mut env.svm, &admin, &[ExtensionType::NonTransferable], |m| {
        vec![spl_token_2022::instruction::initialize_non_transferable_mint(&TOKEN_2022, m).unwrap()]
    }, None);
    assert_vanna_error(register(&mut env, &TOKEN_2022, &soulbound, true), VannaError::UnsupportedTokenExtension);
}

#[test]
fn allowing_a_token_again_screens_its_mint_again() {
    let mut env = setup();
    let admin = env.admin.insecure_clone();
    let a = admin.pubkey();
    let plain = token_2022_mint(&mut env.svm, &admin, &[], |_| vec![], None);
    register(&mut env, &TOKEN_2022, &plain, false).expect("a mint with no issuer controls");
    send(&mut env.svm, &admin, &[ix_admin_set_token_allowed(&a, &plain, false)], &[]).unwrap();
    let original = env.svm.get_account(&plain).unwrap();

    let delegate = token_2022_mint(&mut env.svm, &admin, &[ExtensionType::PermanentDelegate], |m| {
        vec![spl_token_2022::instruction::initialize_permanent_delegate(&TOKEN_2022, m, &a).unwrap()]
    }, None);
    let recreated = env.svm.get_account(&delegate).unwrap();
    env.svm.set_account(plain, recreated).unwrap();
    let allow = ix_admin_set_token_allowed(&a, &plain, true);
    assert_vanna_error(send(&mut env.svm, &admin, &[allow.clone()], &[]), VannaError::IssuerControlsNotAccepted);

    let mut other_decimals = original.clone();
    other_decimals.data[44] = 9;
    env.svm.set_account(plain, other_decimals).unwrap();
    assert_vanna_error(send(&mut env.svm, &admin, &[allow.clone()], &[]), VannaError::InvalidMint);

    env.svm.set_account(plain, original).unwrap();
    send(&mut env.svm, &admin, &[allow], &[]).expect("the same mint as registered");
    assert!(fetch_protocol_config(&env.svm).is_allowed_token(fetch_asset_config(&env.svm, &plain).asset_index));
}

#[test]
fn the_borrow_check_counts_only_what_arrives_after_the_transfer_fee() {
    use spl_token_2022::extension::transfer_fee;
    let mut env = setup();
    let admin = env.admin.insecure_clone();
    let a = admin.pubkey();
    let mint = token_2022_mint(&mut env.svm, &admin, &[ExtensionType::TransferFeeConfig], |m| {
        vec![transfer_fee::instruction::initialize_transfer_fee_config(&TOKEN_2022, m, None, Some(&a), 1_000, u64::MAX).unwrap()]
    }, None);
    register(&mut env, &TOKEN_2022, &mint, false).expect("a fixed transfer fee is handled, not refused");
    let reserve = reserve_pda(&mint).0;
    let vault = ata_for(&reserve, &mint, &TOKEN_2022);
    let init = Instruction {
        program_id: vanna_credit_layer::ID,
        accounts: vanna_credit_layer::accounts::AdminInitializeReserve {
            admin: a,
            payer: a,
            protocol_config: protocol_config_pda().0,
            asset_config: asset_config_pda(&mint).0,
            underlying_mint: mint,
            reserve,
            liquidity_vault: vault,
            share_mint: share_mint_pda(&mint).0,
            token_program: TOKEN_2022,
            share_token_program: anchor_spl::token::ID,
            associated_token_program: anchor_spl::associated_token::ID,
            system_program: anchor_lang::system_program::ID,
        }
        .to_account_metas(None),
        data: vanna_credit_layer::instruction::AdminInitializeReserve {
            rate_curve: DEFAULT_RATE_CURVE,
            reserve_factor_bps: 1_000,
            supply_cap: UNCAPPED,
            borrow_cap: UNCAPPED,
            status: 0,
        }
        .data(),
    };
    send(&mut env.svm, &admin, &[init], &[]).expect("a Token-2022 pool");
    let lender = funded_keypair(&mut env.svm);
    mint_to_wallet_with(&mut env.svm, &admin, &mint, &TOKEN_2022, &admin, &lender.pubkey(), 40_000 * USDC);
    let mut supply = ix_lender_supply(&lender.pubkey(), &mint, 40_000 * USDC, 1);
    for meta in supply.accounts.iter_mut() {
        if meta.pubkey == get_associated_token_address(&reserve, &mint) {
            meta.pubkey = vault;
        } else if meta.pubkey == get_associated_token_address(&lender.pubkey(), &mint) {
            meta.pubkey = ata_for(&lender.pubkey(), &mint, &TOKEN_2022);
        }
    }
    supply.accounts[8].pubkey = TOKEN_2022;
    send(&mut env.svm, &lender, &[supply], &[]).unwrap_or_else(|e| panic!("supply: {:#?}", e.meta.logs));
    assert_eq!(fetch_reserve(&env.svm, &mint).accounted_liquidity_assets, 36_000 * USDC, "the pool counts what arrived");

    let (user, margin) = env.sol_user(10 * SOL);
    let u = user.pubkey();
    let mints = [env.usdc, env.sol, mint];
    let oracles = [pyth_account(&USDC_FEED), pyth_account(&WSOL_FEED), pyth_account(&FEE_FEED)];
    let borrow = |env: &mut Env, amount: u64| {
        let groups = health_groups(&env.svm, &u, &mints, Some(&mint), Some(&mint));
        let mut ix = ix_user_borrow(&u, &margin, &mint, amount, u128::MAX, &with_oracles(groups, &oracles));
        for meta in ix.accounts.iter_mut() {
            if meta.pubkey == get_associated_token_address(&reserve, &mint) {
                meta.pubkey = vault;
            } else if meta.pubkey == margin_vault_ata(&margin, &mint) {
                meta.pubkey = ata_for(&margin, &mint, &TOKEN_2022);
            }
        }
        ix.accounts[9].pubkey = TOKEN_2022;
        send(&mut env.svm, &user, &[ix], &[])
    };
    // $2,000 of SOL: 7,000 borrowed would pass if all of it counted ((2,000 + 7,000) / 7,000 = 1.286), but only 6,300
    // arrives, so it is (2,000 + 6,300) / 7,000 = 1.186, under the 1.25 borrow line. 5,000 leaves 1.3.
    assert_vanna_error(borrow(&mut env, 7_000 * USDC), VannaError::HealthFactorTooLow);
    borrow(&mut env, 5_000 * USDC).unwrap_or_else(|e| panic!("borrow: {:#?}", e.meta.logs));
    assert_eq!(token_balance(&env.svm, &ata_for(&margin, &mint, &TOKEN_2022)), 4_500 * USDC, "the fee came out of the loan");
}

fn fetch_mint_supply(svm: &LiteSVM, mint: &Pubkey) -> u64 {
    let data = svm.get_account(mint).unwrap().data;
    u64::from_le_bytes(data[36..44].try_into().unwrap())
}

use solana_program_pack::Pack;
