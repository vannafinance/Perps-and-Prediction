use crate::common::*;
use crate::env::*;
use anchor_lang::prelude::*;
use litesvm::types::TransactionResult;
use solana_keypair::Keypair;
use solana_signer::Signer as SvmSigner;
use vanna_credit_layer::constants::MAX_RESERVE_FACTOR_BPS;
use vanna_credit_layer::errors::VannaError;

fn supply(env: &mut Env, lender: &Keypair, mint: &Pubkey, amount: u64, min_shares: u64) -> TransactionResult {
    env.give(&lender.pubkey(), mint, amount);
    send(&mut env.svm, lender, &[ix_lender_supply(&lender.pubkey(), mint, amount, min_shares)], &[])
}

fn redeem(env: &mut Env, lender: &Keypair, mint: &Pubkey, shares: u64, min_assets: u64) -> TransactionResult {
    send(&mut env.svm, lender, &[ix_lender_redeem(&lender.pubkey(), mint, shares, min_assets)], &[])
}

fn wallet(env: &Env, owner: &Pubkey, mint: &Pubkey) -> u64 {
    env.balance_or_zero(&get_associated_token_address(owner, mint))
}

fn margin_vault_has(env: &mut Env, user: &Keypair, mint: &Pubkey, amount: u64) {
    let margin = margin_pda(&user.pubkey()).0;
    env.give(&user.pubkey(), mint, amount);
    let u = user.pubkey();
    let ixs = [
        ix_create_vault(&u, &margin, mint, &anchor_spl::token::ID),
        spl_token_interface::instruction::transfer(&spl_token_interface::ID, &get_associated_token_address(&u, mint), &margin_vault_ata(&margin, mint), &u, &[], amount).unwrap(),
    ];
    send(&mut env.svm, user, &ixs, &[]).unwrap();
}

#[test]
fn the_first_lender_locks_exactly_the_dead_shares_and_gets_the_rest_back() {
    let mut env = setup_with_lenders(0, 0);
    let usdc = env.usdc;
    let lender = funded_keypair(&mut env.svm);
    assert_vanna_error(supply(&mut env, &lender, &usdc, 1_000, 1), VannaError::BelowMinimumInitialSupply);
    let unspent = wallet(&env, &lender.pubkey(), &usdc);
    supply(&mut env, &lender, &usdc, 1_000 * USDC, 1).unwrap();
    let shares = env.shares_of(&lender.pubkey(), &usdc);
    assert_eq!(shares, 1_000 * USDC - 1_000);
    assert_eq!(fetch_reserve(&env.svm, &usdc).total_supply_shares, 1_000 * USDC);
    assert_eq!(mint_supply(&env.svm, &share_mint_pda(&usdc).0), shares, "the dead shares are never minted");
    redeem(&mut env, &lender, &usdc, shares, 1).unwrap();
    assert_eq!(wallet(&env, &lender.pubkey(), &usdc), unspent + 1_000 * USDC - 1_000);
    let reserve = fetch_reserve(&env.svm, &usdc);
    assert_eq!((reserve.total_supply_shares, reserve.accounted_liquidity_assets), (1_000, 1_000), "the locked units stay in the pool");
    env.check_reserve(&usdc, "after the first lender left");
}

#[test]
fn a_new_lender_cannot_take_interest_earned_before_arriving() {
    let mut env = setup();
    let usdc = env.usdc;
    let (_user, _) = env.sol_borrower(1_000 * SOL, 60_000 * USDC);
    advance_time(&mut env.svm, 365 * 86_400);
    let late = funded_keypair(&mut env.svm);
    supply(&mut env, &late, &usdc, 10_000 * USDC, 1).unwrap();
    let shares = env.shares_of(&late.pubkey(), &usdc);
    let before = fetch_reserve(&env.svm, &usdc);
    redeem(&mut env, &late, &usdc, shares, 1).unwrap();
    let back = wallet(&env, &late.pubkey(), &usdc);
    assert!(back <= 10_000 * USDC, "got back {back}");
    assert!(10_000 * USDC - back <= 1, "and loses at most a rounding unit: {back}");
    assert_eq!(fetch_reserve(&env.svm, &usdc).total_borrow_assets, before.total_borrow_assets);
}

#[test]
fn interest_reaches_lenders_minus_exactly_the_reserve_factor() {
    let mut env = setup();
    let usdc = env.usdc;
    let (_user, _) = env.sol_borrower(1_000 * SOL, 60_000 * USDC);
    let (assets_before, debt_before) = (env.lender_assets(&usdc), fetch_reserve(&env.svm, &usdc).total_borrow_assets);
    advance_time(&mut env.svm, 30 * 86_400);
    let payer = funded_keypair(&mut env.svm);
    send(&mut env.svm, &payer, &[ix_public_refresh_reserve(&usdc)], &[]).unwrap();
    let reserve = fetch_reserve(&env.svm, &usdc);
    let interest = reserve.total_borrow_assets - debt_before;
    assert!(interest > 0);
    assert_eq!(reserve.accrued_protocol_fees, interest / 10);
    assert_eq!(env.lender_assets(&usdc) - assets_before, interest - interest / 10);
    env.check_reserve(&usdc, "after accrual");
}

#[test]
fn donations_change_neither_share_price_nor_borrowable_cash_nor_fees() {
    let mut env = setup();
    let usdc = env.usdc;
    let (assets, cash) = (env.lender_assets(&usdc), fetch_reserve(&env.svm, &usdc).accounted_liquidity_assets);
    let donor = funded_keypair(&mut env.svm);
    let source = env.give(&donor.pubkey(), &usdc, 5_000 * USDC);
    let vault = env.reserve_vault(&usdc);
    let ix = spl_token_interface::instruction::transfer(&spl_token_interface::ID, &source, &vault, &donor.pubkey(), &[], 5_000 * USDC).unwrap();
    send(&mut env.svm, &donor, &[ix], &[]).unwrap();
    assert_eq!(env.lender_assets(&usdc), assets);
    assert_eq!(fetch_reserve(&env.svm, &usdc).accounted_liquidity_assets, cash);
    assert_eq!(token_balance(&env.svm, &vault), cash + 5_000 * USDC);
    env.check_reserve(&usdc, "after a donation");
}

#[test]
fn slippage_bounds_and_zero_amounts_are_enforced() {
    let mut env = setup();
    let usdc = env.usdc;
    let lender = funded_keypair(&mut env.svm);
    assert_vanna_error(supply(&mut env, &lender, &usdc, 0, 0), VannaError::ZeroAmount);
    assert_vanna_error(supply(&mut env, &lender, &usdc, 100 * USDC, 100 * USDC + 1), VannaError::SlippageExceeded);
    supply(&mut env, &lender, &usdc, 100 * USDC, 100 * USDC).unwrap();
    let shares = env.shares_of(&lender.pubkey(), &usdc);
    assert_vanna_error(redeem(&mut env, &lender, &usdc, 0, 0), VannaError::ZeroAmount);
    assert_vanna_error(redeem(&mut env, &lender, &usdc, shares + 1, 0), VannaError::InsufficientShares);
    assert_vanna_error(redeem(&mut env, &lender, &usdc, shares, 100 * USDC + 1), VannaError::SlippageExceeded);

    let (user, margin) = env.user();
    let sol = env.sol;
    env.deposit(&user, &sol, 10 * SOL).unwrap();
    let groups = health_groups(&env.svm, &user.pubkey(), &env.mints(), Some(&usdc), Some(&usdc));
    let tight = ix_user_borrow(&user.pubkey(), &margin, &usdc, 100 * USDC, 100 * u128::from(USDC) - 1, &with_oracles(groups, &env.oracles()));
    assert_vanna_error(send(&mut env.svm, &user, &[tight], &[]), VannaError::SlippageExceeded);
    assert_vanna_error(env.borrow(&user, &usdc, 0), VannaError::ZeroAmount);
}

#[test]
fn redemption_is_limited_to_free_cash_and_recovers_after_repayment() {
    let mut env = setup_with_lenders(0, 0);
    let usdc = env.usdc;
    let lender = env.lender(&usdc, 10_000 * USDC);
    let (user, margin) = env.user();
    let sol = env.sol;
    env.deposit(&user, &sol, 1_000 * SOL).unwrap();
    env.borrow(&user, &usdc, 9_000 * USDC).unwrap();
    let shares = env.shares_of(&lender.pubkey(), &usdc);
    assert_vanna_error(redeem(&mut env, &lender, &usdc, shares, 1), VannaError::InsufficientLiquidity);
    redeem(&mut env, &lender, &usdc, 500 * USDC, 1).expect("the free cash can leave");
    assert_vanna_error(env.borrow(&user, &usdc, 501 * USDC), VannaError::InsufficientLiquidity);
    env.borrow(&user, &usdc, 500 * USDC).expect("exactly the free cash can be borrowed");
    let reserve = fetch_reserve(&env.svm, &usdc);
    assert_eq!(reserve.accounted_liquidity_assets, 0, "utilization of 100%");
    env.check_reserve(&usdc, "fully lent");

    env.repay(&user, &usdc, 0, true).unwrap();
    assert_eq!(fetch_margin(&env.svm, &user.pubkey()).debt_count, 0);
    let rest = env.shares_of(&lender.pubkey(), &usdc);
    redeem(&mut env, &lender, &usdc, rest, 1).expect("everything can leave after repayment");
    assert!(env.balance_or_zero(&margin_vault_ata(&margin, &usdc)) == 0);
}

#[test]
fn caps_stop_new_supply_and_borrows_exactly_at_the_limit_but_never_repayment_or_redemption() {
    let mut env = setup_with_lenders(0, 0);
    let (usdc, sol) = (env.usdc, env.sol);
    let a = env.admin.pubkey();
    env.admin_send(&[ix_admin_update_reserve_config(&a, &usdc, DEFAULT_RATE_CURVE, 1_000, 10_000 * USDC, 5_000 * USDC, 0)]).unwrap();
    let lender = funded_keypair(&mut env.svm);
    assert_vanna_error(supply(&mut env, &lender, &usdc, 10_000 * USDC + 1, 1), VannaError::SupplyCapExceeded);
    supply(&mut env, &lender, &usdc, 10_000 * USDC, 1).expect("exactly the cap");
    let (user, _) = env.user();
    env.deposit(&user, &sol, 1_000 * SOL).unwrap();
    assert_vanna_error(env.borrow(&user, &usdc, 5_000 * USDC + 1), VannaError::BorrowCapExceeded);
    env.borrow(&user, &usdc, 5_000 * USDC).expect("exactly the cap");
    advance_time(&mut env.svm, 365 * 86_400);
    env.set_sol_price(SOL_AT_200);
    assert_vanna_error(env.borrow(&user, &usdc, 1), VannaError::BorrowCapExceeded);
    let other = funded_keypair(&mut env.svm);
    assert_vanna_error(supply(&mut env, &other, &usdc, 10 * USDC, 0), VannaError::SupplyCapExceeded);
    env.admin_send(&[ix_admin_update_reserve_config(&a, &usdc, DEFAULT_RATE_CURVE, 1_000, 0, 0, 0)]).unwrap();
    let margin = margin_pda(&user.pubkey()).0;
    margin_vault_has(&mut env, &user, &usdc, 1_000 * USDC);
    let debt = env.debt(&margin, &usdc);
    assert!(debt > 5_000 * USDC, "interest went past the old cap");
    env.repay(&user, &usdc, 0, true).expect("zero caps never block repayment");
    let shares = env.shares_of(&lender.pubkey(), &usdc);
    redeem(&mut env, &lender, &usdc, shares, 1).expect("or redemption");
}

#[test]
fn a_repayment_never_takes_more_than_the_debt_or_the_vault() {
    let mut env = setup();
    let usdc = env.usdc;
    let (user, margin) = env.sol_borrower(10 * SOL, 1_000 * USDC);
    let vault = margin_vault_ata(&margin, &usdc);
    margin_vault_has(&mut env, &user, &usdc, 400 * USDC);
    let debt = env.debt(&margin, &usdc);
    env.repay(&user, &usdc, 5_000 * USDC, false).expect("repays only what the vault holds");
    assert_eq!(token_balance(&env.svm, &vault), 0);
    assert!(env.debt(&margin, &usdc).abs_diff(debt - 400 * USDC) <= 1);
    assert_vanna_error(env.repay(&user, &usdc, 5_000 * USDC, false), VannaError::ZeroAmount);

    margin_vault_has(&mut env, &user, &usdc, 5_000 * USDC);
    let left = env.debt(&margin, &usdc);
    env.repay(&user, &usdc, u64::MAX, false).expect("asking for more than is owed repays the debt");
    assert_eq!(token_balance(&env.svm, &vault), 5_000 * USDC - left);
    assert_eq!(fetch_margin(&env.svm, &user.pubkey()).debt_count, 0);
    assert_eq!(fetch_debt_position(&env.svm, &margin, &usdc).borrow_shares, 0);
    assert_vanna_error(env.repay(&user, &usdc, 1, false), VannaError::ZeroAmount);
    env.check_reserve(&usdc, "after a full repayment");
}

#[test]
fn borrowing_and_repaying_in_one_transaction_is_free_only_because_no_time_passed() {
    let mut env = setup();
    let usdc = env.usdc;
    let (user, margin) = env.user();
    let sol = env.sol;
    env.deposit(&user, &sol, 10 * SOL).unwrap();
    let borrow = env.borrow_ix(&user, &usdc, 500 * USDC);
    let repay = ix_user_repay_from_margin(&user.pubkey(), &margin, &usdc, 0, true);
    let (assets, cash) = (env.lender_assets(&usdc), fetch_reserve(&env.svm, &usdc).accounted_liquidity_assets);
    send(&mut env.svm, &user, &[borrow, repay], &[]).expect("a same-transaction loan");
    assert_eq!(env.lender_assets(&usdc), assets);
    let reserve = fetch_reserve(&env.svm, &usdc);
    assert_eq!((reserve.accounted_liquidity_assets, reserve.total_borrow_assets, reserve.total_borrow_shares), (cash, 0, 0));
    assert_eq!(token_balance(&env.svm, &margin_vault_ata(&margin, &usdc)), 0, "no tokens were created");
}

#[test]
fn protocol_fees_are_collectible_only_to_the_treasury_and_never_from_lender_cash() {
    let mut env = setup();
    let usdc = env.usdc;
    let (_user, _) = env.sol_borrower(1_000 * SOL, 60_000 * USDC);
    advance_time(&mut env.svm, 365 * 86_400);
    let a = env.admin.pubkey();
    let treasury = env.treasury.pubkey();
    let treasury_ata = env.give(&treasury, &usdc, 0);
    let payer = funded_keypair(&mut env.svm);
    send(&mut env.svm, &payer, &[ix_public_refresh_reserve(&usdc)], &[]).unwrap();
    let fees = fetch_reserve(&env.svm, &usdc).accrued_protocol_fees;
    assert!(fees > 0);
    let assets = env.lender_assets(&usdc);
    assert_vanna_error(env.admin_send(&[ix_admin_collect_protocol_fees(&a, &usdc, &treasury, 0)]), VannaError::ZeroAmount);
    assert_vanna_error(env.admin_send(&[ix_admin_collect_protocol_fees(&a, &usdc, &treasury, fees + 1)]), VannaError::InsufficientLiquidity);
    let wrong = env.give(&a, &usdc, 0);
    let mut stolen = ix_admin_collect_protocol_fees(&a, &usdc, &treasury, 1);
    stolen.accounts.iter_mut().filter(|m| m.pubkey == treasury_ata).for_each(|m| m.pubkey = wrong);
    assert!(env.admin_send(&[stolen]).is_err(), "fees go to the treasury, not to the admin");
    env.admin_send(&[ix_admin_collect_protocol_fees(&a, &usdc, &treasury, fees)]).unwrap();
    assert_eq!(token_balance(&env.svm, &treasury_ata), fees);
    assert_eq!(fetch_reserve(&env.svm, &usdc).accrued_protocol_fees, 0);
    assert_eq!(env.lender_assets(&usdc), assets, "collecting fees takes nothing from the lenders");
    env.check_reserve(&usdc, "after fee collection");
}

#[test]
fn the_admin_moves_the_treasury_and_the_fees_follow_it() {
    let mut env = setup();
    let usdc = env.usdc;
    let (_user, _) = env.sol_borrower(1_000 * SOL, 60_000 * USDC);
    advance_time(&mut env.svm, 365 * 86_400);
    let a = env.admin.pubkey();
    let old = env.treasury.pubkey();
    env.give(&old, &usdc, 0);
    let new = Pubkey::new_unique();
    let new_ata = env.give(&new, &usdc, 0);
    let stranger = funded_keypair(&mut env.svm);
    let s = stranger.pubkey();
    assert_vanna_error(send(&mut env.svm, &stranger, &[ix_admin_set_treasury(&s, &new)], &[]), VannaError::Unauthorized);
    assert_vanna_error(env.admin_send(&[ix_admin_set_treasury(&a, &Pubkey::default())]), VannaError::InvalidTreasury);
    env.admin_send(&[ix_admin_set_treasury(&a, &new)]).unwrap();
    assert_eq!(fetch_protocol_config(&env.svm).treasury, new);

    send(&mut env.svm, &stranger, &[ix_public_refresh_reserve(&usdc)], &[]).unwrap();
    let fees = fetch_reserve(&env.svm, &usdc).accrued_protocol_fees;
    assert!(env.admin_send(&[ix_admin_collect_protocol_fees(&a, &usdc, &old, 1)]).is_err(), "the old treasury is paid nothing");
    env.admin_send(&[ix_admin_collect_protocol_fees(&a, &usdc, &new, fees)]).unwrap();
    assert_eq!(token_balance(&env.svm, &new_ata), fees);
}

#[test]
fn share_tokens_moved_between_wallets_carry_their_claim_and_nothing_else() {
    let mut env = setup();
    let usdc = env.usdc;
    let lender = env.lender(&usdc, 1_000 * USDC);
    let buyer = funded_keypair(&mut env.svm);
    let share_mint = share_mint_pda(&usdc).0;
    let buyer_shares = get_associated_token_address(&buyer.pubkey(), &share_mint);
    let lender_shares = get_associated_token_address(&lender.pubkey(), &share_mint);
    let shares = env.shares_of(&lender.pubkey(), &usdc);
    let create = anchor_spl::associated_token::spl_associated_token_account::instruction::create_associated_token_account_idempotent(&lender.pubkey(), &buyer.pubkey(), &share_mint, &anchor_spl::token::ID);
    let transfer = spl_token_interface::instruction::transfer(&spl_token_interface::ID, &lender_shares, &buyer_shares, &lender.pubkey(), &[], shares).unwrap();
    send(&mut env.svm, &lender, &[create, transfer], &[]).unwrap();
    env.give(&buyer.pubkey(), &usdc, 0);
    assert_vanna_error(redeem(&mut env, &lender, &usdc, 1, 0), VannaError::InsufficientShares);
    redeem(&mut env, &buyer, &usdc, shares, 1).expect("the holder redeems");
    assert!(wallet(&env, &buyer.pubkey(), &usdc) <= 1_000 * USDC);
}

#[test]
fn burning_shares_outside_vanna_only_gifts_their_value_to_other_lenders() {
    let mut env = setup();
    let usdc = env.usdc;
    let lender = env.lender(&usdc, 1_000 * USDC);
    let other = env.lender(&usdc, 1_000 * USDC);
    let share_mint = share_mint_pda(&usdc).0;
    let shares = env.shares_of(&lender.pubkey(), &usdc);
    let ix = spl_token_interface::instruction::burn(&spl_token_interface::ID, &get_associated_token_address(&lender.pubkey(), &share_mint), &share_mint, &lender.pubkey(), &[], shares).unwrap();
    send(&mut env.svm, &lender, &[ix], &[]).unwrap();
    env.check_reserve(&usdc, "after an external burn");
    let other_shares = env.shares_of(&other.pubkey(), &usdc);
    redeem(&mut env, &other, &usdc, other_shares, 1).expect("the other lender still redeems");
    assert_eq!(wallet(&env, &other.pubkey(), &usdc), 1_000 * USDC, "and gets its own money, the burned claim stays with the dead supply");
}

fn borrow_rate_and_share_price(env: &Env, mint: &Pubkey) -> (u128, u128) {
    use vanna_credit_layer::math::{borrow_rate_per_second_wad, utilization_wad};
    use vanna_credit_layer::math::{available_lender_cash, lender_total_assets};
    let reserve = fetch_reserve(&env.svm, mint);
    let lender_cash = available_lender_cash(reserve.accounted_liquidity_assets, reserve.accrued_protocol_fees);
    let rate = borrow_rate_per_second_wad(&reserve.rate_curve, utilization_wad(lender_cash, reserve.total_borrow_assets).unwrap()).unwrap();
    let assets = lender_total_assets(reserve.accounted_liquidity_assets, reserve.total_borrow_assets, reserve.accrued_protocol_fees).unwrap();
    (rate, u128::from(assets) * WAD / u128::from(reserve.total_supply_shares))
}

#[test]
fn a_fee_collect_leaves_the_borrow_rate_and_the_share_price_unchanged() {
    let mut env = setup();
    let usdc = env.usdc;
    env.sol_borrower(1_000 * SOL, 60_000 * USDC);
    advance_time(&mut env.svm, 365 * 86_400);
    let a = env.admin.pubkey();
    let treasury = env.treasury.pubkey();
    let treasury_ata = env.give(&treasury, &usdc, 0);
    let payer = funded_keypair(&mut env.svm);
    send(&mut env.svm, &payer, &[ix_public_refresh_reserve(&usdc)], &[]).unwrap();
    let before = fetch_reserve(&env.svm, &usdc);
    let (rate, share_price) = borrow_rate_and_share_price(&env, &usdc);
    let collect = before.accrued_protocol_fees.min(before.accounted_liquidity_assets);
    assert!(collect > 0, "a year of interest earned fees");

    env.admin_send(&[ix_admin_collect_protocol_fees(&a, &usdc, &treasury, collect)]).unwrap();
    let after = fetch_reserve(&env.svm, &usdc);
    assert_eq!(token_balance(&env.svm, &treasury_ata), collect);
    assert_eq!(before.accounted_liquidity_assets - after.accounted_liquidity_assets, collect, "cash falls by exactly what was paid");
    assert_eq!(before.accrued_protocol_fees - after.accrued_protocol_fees, collect, "and the fees by the same amount");
    assert_eq!(
        borrow_rate_and_share_price(&env, &usdc),
        (rate, share_price),
        "the rate's utilization counts only lenders' cash and the share price only lenders' assets"
    );
}

#[test]
fn a_new_reserve_factor_applies_only_from_the_change_on() {
    use vanna_credit_layer::math::accrue;
    let mut env = setup();
    let usdc = env.usdc;
    env.sol_borrower(1_000 * SOL, 60_000 * USDC);
    advance_time(&mut env.svm, 30 * 86_400);
    let reserve = fetch_reserve(&env.svm, &usdc);
    assert_eq!(reserve.reserve_factor_bps, 1_000);
    let at_old_factor = accrue(&reserve, env.now()).unwrap();
    assert!(at_old_factor.interest_accrued > 0);

    let a = env.admin.pubkey();
    let to_half = ix_admin_update_reserve_config(&a, &usdc, reserve.rate_curve, MAX_RESERVE_FACTOR_BPS, reserve.supply_cap, reserve.borrow_cap, reserve.status);
    env.admin_send(&[to_half]).unwrap();
    let changed = fetch_reserve(&env.svm, &usdc);
    assert_eq!(changed.reserve_factor_bps, 5_000);
    assert_eq!(changed.last_update_timestamp, env.now(), "the change accrued first");
    assert_eq!(changed.accrued_protocol_fees, at_old_factor.new_accrued_protocol_fees, "the month before the change is charged at 10%");

    advance_time(&mut env.svm, 30 * 86_400);
    let at_new_factor = accrue(&changed, env.now()).unwrap();
    let share = (u128::from(at_new_factor.interest_accrued) * 5_000 + u128::from(changed.fee_remainder)) / 10_000;
    assert_eq!(at_new_factor.new_accrued_protocol_fees - changed.accrued_protocol_fees, share as u64, "the month after is charged at 50%");
    let payer = funded_keypair(&mut env.svm);
    send(&mut env.svm, &payer, &[ix_public_refresh_reserve(&usdc)], &[]).unwrap();
    assert_eq!(fetch_reserve(&env.svm, &usdc).accrued_protocol_fees, at_new_factor.new_accrued_protocol_fees);
}

#[test]
fn the_reserve_factor_is_at_most_half_of_the_interest() {
    let mut env = setup();
    let usdc = env.usdc;
    let reserve = fetch_reserve(&env.svm, &usdc);
    let a = env.admin.pubkey();
    let update = |bps: u16| ix_admin_update_reserve_config(&a, &usdc, reserve.rate_curve, bps, reserve.supply_cap, reserve.borrow_cap, reserve.status);
    assert_vanna_error(env.admin_send(&[update(MAX_RESERVE_FACTOR_BPS + 1)]), VannaError::InvalidRateModel);
    assert_vanna_error(env.admin_send(&[update(10_000)]), VannaError::InvalidRateModel);
    assert_eq!(fetch_reserve(&env.svm, &usdc).reserve_factor_bps, 1_000, "a refused change leaves the factor alone");
    env.admin_send(&[update(MAX_RESERVE_FACTOR_BPS)]).unwrap();
    assert_eq!(fetch_reserve(&env.svm, &usdc).reserve_factor_bps, 5_000);
}

#[test]
fn supply_and_redeem_refuse_another_token_program_and_a_look_alike_share_mint() {
    let mut env = setup();
    let usdc = env.usdc;
    let lender = env.lender(&usdc, 1_000 * USDC);
    let l = lender.pubkey();
    env.give(&l, &usdc, 10 * USDC);
    let (token_program_at, share_mint_at) = (8, 6);
    for mut ix in [ix_lender_supply(&l, &usdc, 10 * USDC, 1), ix_lender_redeem(&l, &usdc, USDC, 1)] {
        ix.accounts[token_program_at].pubkey = anchor_spl::token_2022::ID;
        assert!(send(&mut env.svm, &lender, &[ix], &[]).is_err(), "a classic mint moves only through the classic token program");
    }
    // A mint the pool's reserve could sign for, but not the pool's share mint.
    let admin = env.admin.insecure_clone();
    let look_alike = create_mint(&mut env.svm, &admin, &reserve_pda(&usdc).0, USDC_DECIMALS);
    for mut ix in [ix_lender_supply(&l, &usdc, 10 * USDC, 1), ix_lender_redeem(&l, &usdc, USDC, 1)] {
        ix.accounts[share_mint_at].pubkey = look_alike;
        assert!(send(&mut env.svm, &lender, &[ix], &[]).is_err(), "only the pool's own share mint");
    }
    let shares = env.shares_of(&l, &usdc);
    redeem(&mut env, &lender, &usdc, shares, 1).expect("the real accounts still work");
}

/// A classic mint moves only through the classic token program: depositing, withdrawing, borrowing and repaying all
/// refuse Token-2022 in its place (the mint's own `mint::token_program` constraint).
#[test]
fn margin_calls_refuse_a_token_program_that_does_not_own_the_mint() {
    let mut env = setup();
    let usdc = env.usdc;
    let (user, margin) = env.sol_borrower(10 * SOL, 100 * USDC);
    let u = user.pubkey();
    env.give(&u, &usdc, 10 * USDC);
    let swap = |mut ix: anchor_lang::solana_program::instruction::Instruction| {
        ix.accounts.iter_mut().filter(|m| m.pubkey == anchor_spl::token::ID).for_each(|m| m.pubkey = anchor_spl::token_2022::ID);
        ix
    };
    let calls = [
        ("deposit", swap(ix_user_deposit_collateral(&u, &margin, &usdc, USDC))),
        ("withdraw", swap(env.withdraw_ix(&user, &usdc, USDC))),
        ("borrow", swap(env.borrow_ix(&user, &usdc, USDC))),
        ("repay", swap(ix_user_repay_from_margin(&u, &margin, &usdc, USDC, false))),
    ];
    for (label, ix) in calls {
        assert!(send(&mut env.svm, &user, &[ix], &[]).is_err(), "{label} must refuse the wrong token program");
    }
    env.deposit(&user, &usdc, 10 * USDC).expect("the right program still deposits");
    env.repay(&user, &usdc, USDC, false).expect("and repays");
}
