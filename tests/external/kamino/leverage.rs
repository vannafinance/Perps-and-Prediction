use crate::common::kamino::*;
use crate::common::mainnet::*;
use crate::common::*;
use crate::env::*;
use anchor_lang::prelude::*;
use anchor_lang::solana_program::instruction::AccountMeta;
use solana_signer::Signer as SvmSigner;
use vanna_credit_layer::errors::VannaError;

#[test]
fn borrowed_usdc_can_be_supplied_to_kamino_and_stays_health_checked() {
    let mut env = setup();
    let (user, margin) = env.user_with_collateral(MAINNET_USDC, 1_000 * USDC);
    env.borrow_usdc(&user, 2_000 * USDC, &env.borrow_groups(&user)).expect("borrow 2,000 against 1,000 (HF 3,000 / 2,000 = 1.5)");

    env.supply(&user, &USDC_RESERVE, 2_500 * USDC).expect("supply with open debt");
    assert!(env.holds(&user, &USDC_RESERVE.collateral_mint));

    let health: Vec<AccountMeta> = health_groups(&env.svm, &user.pubkey(), &env.mints(), Some(&USDC_RESERVE.collateral_mint), None);
    let receipts = env.balance(&margin, &USDC_RESERVE.collateral_mint);
    set_token_balance(&mut env.svm, &user.pubkey(), &USDC_RESERVE.collateral_mint, 0);
    let withdraw = |amount, oracles: &[Pubkey]| {
        ix_user_withdraw_collateral(&user.pubkey(), &margin, &USDC_RESERVE.collateral_mint, amount, 0, &with_oracles(health.clone(), oracles))
    };
    let ix = withdraw(receipts, &env.oracles());
    assert_vanna_error(send(&mut env.svm, &user, &[ix], &[]), VannaError::HealthFactorTooLow);
    let ix = withdraw(100 * USDC, &[env.usdc_price, env.sol_price]);
    assert_custom_error(send(&mut env.svm, &user, &[ix], &[]), vanna_oracle::OracleError::InvalidPriceSource.into());
    let ix = withdraw(100 * USDC, &env.oracles());
    send(&mut env.svm, &user, &[ix], &[]).expect("small cUSDC withdrawal stays healthy");
}

#[test]
fn csol_is_valued_at_sol_decimals_through_the_real_reserve() {
    let mut env = setup();
    let (user, _) = env.user_with_collateral(NATIVE_MINT, 10 * SOL);
    env.supply(&user, &SOL_RESERVE, 10 * SOL).expect("supply SOL via margin_execute");

    let health = env.borrow_groups(&user);
    // A borrow D that stays in the margin passes while (2,000 + D) / D > 1.25: D under 8,000.
    assert_vanna_error(env.borrow_usdc(&user, 12_500 * USDC, &health), VannaError::HealthFactorTooLow);
    env.borrow_usdc(&user, 7_500 * USDC, &health).expect("borrow against ~$2,000 of cSOL");
}

fn liquidator_for(env: &mut Env, usdc: u64) -> (solana_keypair::Keypair, Pubkey) {
    let liquidator = funded_keypair(&mut env.svm);
    for mint in env.mints() {
        set_token_balance(&mut env.svm, &liquidator.pubkey(), &mint, 0);
    }
    let usdc_account = set_token_balance(&mut env.svm, &liquidator.pubkey(), &MAINNET_USDC, usdc);
    (liquidator, usdc_account)
}

fn liquidate_for(env: &mut Env, liquidator: &solana_keypair::Keypair, user: &solana_keypair::Keypair) -> litesvm::types::TransactionResult {
    let ixs = close_out_ixs(&env.svm, &liquidator.pubkey(), &user.pubkey(), &env.mints(), &env.oracles());
    send(&mut env.svm, liquidator, &ixs, &[])
}

#[test]
fn a_close_out_takes_every_ctoken_and_the_liquidator_redeems_them_at_kamino() {
    let mut env = setup();
    let (user, margin) = env.user_with_collateral(NATIVE_MINT, 10 * SOL);
    env.supply(&user, &SOL_RESERVE, 10 * SOL).unwrap();
    let health = env.borrow_groups(&user);
    env.borrow_usdc(&user, 7_500 * USDC, &health).unwrap();
    // SOL falls to a quarter: $500 of cSOL and the 7,500 USDC against 7,500 owed is 1.067, under the 1.1 line.
    set_price(&mut env.svm, &env.sol_price, WSOL_FEED, WSOL_PRICE / 4, 0, -8, FIXTURE_UNIX_TIMESTAMP);

    let (liquidator, usdc_account) = liquidator_for(&mut env, 2_000 * USDC);
    let receipts = env.balance(&margin, &SOL_RESERVE.collateral_mint);
    let debt = fetch_debt_position(&env.svm, &margin, &MAINNET_USDC);
    let meta = liquidate_for(&mut env, &liquidator, &user).unwrap_or_else(|e| panic!("close-out: {:#?}", e.meta.logs));
    let liquidated: vanna_credit_layer::events::Liquidated = cpi_event(&meta);
    assert!(liquidated.collateral_value >= liquidated.debt_value, "solvent");
    let csol = get_associated_token_address(&liquidator.pubkey(), &SOL_RESERVE.collateral_mint);
    assert_eq!(token_balance(&env.svm, &csol), receipts, "every cSOL, without calling Kamino");
    assert_eq!(env.balance(&margin, &SOL_RESERVE.collateral_mint), 0);
    let repaid: vanna_credit_layer::events::DebtRepaid = cpi_event(&meta);
    assert_eq!(token_balance(&env.svm, &usdc_account), 2_000 * USDC + 7_500 * USDC - repaid.assets, "the seized USDC repaid the loan");
    assert_eq!(fetch_margin(&env.svm, &user.pubkey()).debt_count, 0);
    let _ = debt;

    let wsol = set_token_balance(&mut env.svm, &liquidator.pubkey(), &NATIVE_MINT, 0);
    let accounts = kamino_redeem_accounts(&SOL_RESERVE, &liquidator.pubkey(), &csol, &wsol);
    send(&mut env.svm, &liquidator, &[kamino_direct_ix(kamino_call_data(REDEEM_RESERVE_COLLATERAL, receipts), accounts)], &[])
        .expect("liquidator redeems cSOL at klend");
    let lamports = token_balance(&env.svm, &wsol);
    assert!(lamports <= 10 * SOL && lamports + 2_000 >= 10 * SOL, "cSOL redeemed for {lamports} lamports");
}

#[test]
fn a_farm_held_entirely_in_kamino_is_seized_through_its_receipts() {
    let mut env = setup();
    let (user, margin) = env.user_with_collateral(NATIVE_MINT, 10 * SOL);
    env.supply(&user, &SOL_RESERVE, 10 * SOL).unwrap();
    let csol = env.borrow_groups(&user);
    env.borrow_usdc(&user, 1_500 * USDC, &csol).unwrap();
    env.supply(&user, &USDC_RESERVE, 1_500 * USDC).expect("borrowed USDC into Kamino");
    // SOL at $10: $100 of cSOL and $1,500 of cUSDC against 1,500 owed is 1.067, under the 1.1 line.
    set_price(&mut env.svm, &env.sol_price, WSOL_FEED, 1_000_000_000, 0, -8, FIXTURE_UNIX_TIMESTAMP);

    let (liquidator, usdc_account) = liquidator_for(&mut env, 2_000 * USDC);
    let cusdc_before = env.balance(&margin, &USDC_RESERVE.collateral_mint);
    let csol_before = env.balance(&margin, &SOL_RESERVE.collateral_mint);
    let meta = liquidate_for(&mut env, &liquidator, &user).unwrap_or_else(|e| panic!("close out the Kamino farm: {:#?}", e.meta.logs));
    let liquidated: vanna_credit_layer::events::Liquidated = cpi_event(&meta);
    assert_eq!((liquidated.tokens_seized, liquidated.debts_repaid), (2, 1), "cSOL and cUSDC, one USDC debt");
    let liq = liquidator.pubkey();
    let cusdc = get_associated_token_address(&liq, &USDC_RESERVE.collateral_mint);
    assert_eq!(token_balance(&env.svm, &cusdc), cusdc_before);
    assert_eq!(token_balance(&env.svm, &get_associated_token_address(&liq, &SOL_RESERVE.collateral_mint)), csol_before);
    assert_eq!((env.balance(&margin, &USDC_RESERVE.collateral_mint), env.balance(&margin, &SOL_RESERVE.collateral_mint)), (0, 0));
    assert_eq!(fetch_margin(&env.svm, &user.pubkey()).debt_count, 0);

    let usdc_before = token_balance(&env.svm, &usdc_account);
    let accounts = kamino_redeem_accounts(&USDC_RESERVE, &liq, &cusdc, &usdc_account);
    send(&mut env.svm, &liquidator, &[kamino_direct_ix(kamino_call_data(REDEEM_RESERVE_COLLATERAL, cusdc_before), accounts)], &[])
        .expect("redeem cUSDC");
    let got = token_balance(&env.svm, &usdc_account) - usdc_before;
    assert!(got <= 1_500 * USDC && got + 4 >= 1_500 * USDC, "the 1,500 USDC back from Kamino: {got}");
    assert_vanna_error(liquidate_for(&mut env, &liquidator, &user), VannaError::PositionHealthy);
}

#[test]
fn leveraged_kamino_farm_walkthrough() {
    use vanna_credit_layer::constants::{SECONDS_PER_YEAR, WAD};
    use vanna_credit_layer::events::{Borrowed, DebtRepaid, MarginExecuted};
    use vanna_credit_layer::math::mul_div_floor;
    use vanna_credit_layer::math::{borrow_rate_per_second_wad, utilization_wad};
    use vanna_credit_layer::math::{debt_shares_to_assets_up, lender_total_assets};

    let mut env = setup();

    let equity = 1_000 * USDC;
    let (user, margin) = env.user_with_collateral(MAINNET_USDC, equity);
    println!("1. deposit      equity {} USDC", usd(equity));

    let borrowed_amount = 3 * equity;
    let meta = env.borrow_usdc(&user, borrowed_amount, &env.borrow_groups(&user)).expect("borrow 3,000 USDC");
    let borrowed: Borrowed = event(&meta.logs);

    let expected_hf = borrow_health_wad(&[usdc_value(equity + borrowed_amount, false)], &[usdc_value(borrowed_amount, true)]);
    assert_eq!(expected_hf, 4 * WAD * u128::from(HEALTH_WEIGHT_BPS) / 10_000 / 3, "4,000 / 3,000");
    assert_eq!(borrowed.assets, borrowed_amount);
    assert_eq!(borrowed.debt_shares, borrowed_amount as u128, "first borrow of the pool mints shares 1:1");
    assert_eq!(borrowed.borrow_health_factor_wad, expected_hf);
    assert_eq!(env.balance(&margin, &MAINNET_USDC), equity + borrowed_amount);

    let pool = fetch_reserve(&env.svm, &MAINNET_USDC);
    assert_eq!(pool.accounted_liquidity_assets, 97_000 * USDC);
    assert_eq!(pool.total_borrow_assets, borrowed_amount);
    println!("2. borrow       {} USDC, HF expected {} actual {}", usd(borrowed.assets), hf(expected_hf), hf(borrowed.borrow_health_factor_wad));

    let exposure = equity + borrowed_amount;
    let (stored_liquidity, stored_supply) = reserve_rate(&env.svm, &USDC_RESERVE);

    let meta = env.supply(&user, &USDC_RESERVE, exposure).expect("supply via margin_execute");
    let supplied: MarginExecuted = cpi_event(&meta);
    let usdc_left = env.balance(&margin, &MAINNET_USDC);
    let ctokens = env.balance(&margin, &USDC_RESERVE.collateral_mint);
    let (kamino_liquidity, kamino_supply) = reserve_rate(&env.svm, &USDC_RESERVE);
    let usdc_per_ctoken = kamino_liquidity as f64 / kamino_supply as f64;
    let expected_ctokens = (supplied.spent[0].amount as u128 * kamino_supply as u128 / kamino_liquidity) as u64;
    assert!(kamino_liquidity * (stored_supply as u128) >= stored_liquidity * (kamino_supply as u128), "the rate only grows");

    assert_eq!(supplied.program_id, KLEND);
    assert_eq!(supplied.validator, VALIDATOR);
    assert_eq!(supplied.spent[0].amount, exposure - usdc_left);
    assert!(supplied.spent[0].amount <= exposure && supplied.spent[0].amount + 2 >= exposure, "klend keeps at most rounding dust");
    assert_eq!(supplied.received[0].amount, ctokens);
    assert!(ctokens.abs_diff(expected_ctokens) <= 1, "cTokens {ctokens} vs rate-implied {expected_ctokens}");
    let ctoken_value = underlying_for_receipts(&env.svm, &USDC_RESERVE, ctokens);
    assert!(ctoken_value <= supplied.spent[0].amount && ctoken_value + 2 >= supplied.spent[0].amount);

    // The oracle prices one cUSDC at USDC × rate to ~18 digits, so the cTokens count between what they redeem for in
    // whole USDC base units (rounded down) and that rounded up: never above their worth.
    let ctoken_ceiling = (ctokens as u128 * kamino_liquidity).div_ceil(kamino_supply as u128) as u64;
    let hf_with = |ctoken_usdc: u64| borrow_health_wad(&[usdc_value(ctoken_usdc, false), usdc_value(usdc_left, false)], &[usdc_value(borrowed_amount, true)]);
    let (floor, ceiling) = (hf_with(ctoken_value), hf_with(ctoken_ceiling));
    assert!((floor..=ceiling).contains(&supplied.borrow_health_factor_wad), "HF {} outside [{floor}, {ceiling}]", supplied.borrow_health_factor_wad);
    assert!(supplied.borrow_health_factor_wad.abs_diff(expected_hf) <= WAD / 1_000_000, "HF {}", hf(supplied.borrow_health_factor_wad));
    assert!(env.holds(&user, &USDC_RESERVE.collateral_mint));
    println!(
        "3. kamino       supplied {} USDC at {usdc_per_ctoken:.9} USDC/cUSDC (stored {:.9}) -> {} cUSDC (expected {}), worth {} USDC; HF expected {} actual {}",
        usd(supplied.spent[0].amount), stored_liquidity as f64 / stored_supply as f64, usd(ctokens), usd(expected_ctokens), usd(ctoken_value),
        hf(expected_hf), hf(supplied.borrow_health_factor_wad)
    );

    advance_time(&mut env.svm, SECONDS_PER_YEAR as i64);
    let now = env.svm.get_sysvar::<Clock>().unix_timestamp;
    set_price(&mut env.svm, &env.usdc_price, USDC_FEED, USDC_PRICE, 0, -8, now);
    send(&mut env.svm, &user, &[ix_public_refresh_reserve(&MAINNET_USDC)], &[]).unwrap();

    let utilization = utilization_wad(97_000 * USDC, borrowed_amount).unwrap();
    assert_eq!(utilization, 3 * WAD / 100);
    let rate_per_second = borrow_rate_per_second_wad(&DEFAULT_RATE_CURVE, utilization).unwrap();
    let expected_interest = mul_div_floor(borrowed_amount as u128, rate_per_second * SECONDS_PER_YEAR as u128, WAD).unwrap() as u64;
    let expected_fee = mul_div_floor(expected_interest as u128, 1_000, 10_000).unwrap() as u64;
    assert!(expected_interest.abs_diff(31_500_000) <= USDC / 100, "≈ 3,000 × 1.05% = 31.5 USDC, got {}", usd(expected_interest));

    let pool = fetch_reserve(&env.svm, &MAINNET_USDC);
    let position = fetch_debt_position(&env.svm, &margin, &MAINNET_USDC);
    let debt_now = debt_shares_to_assets_up(position.borrow_shares, pool.total_borrow_shares, pool.total_borrow_assets).unwrap();
    assert_eq!(pool.total_borrow_assets, borrowed_amount + expected_interest);
    assert_eq!(debt_now, borrowed_amount + expected_interest, "the only borrower owes the whole pool debt");
    assert_eq!(pool.accrued_protocol_fees, expected_fee);
    let lenders = lender_total_assets(pool.accounted_liquidity_assets, pool.total_borrow_assets, pool.accrued_protocol_fees).unwrap();
    assert_eq!(lenders, 100_000 * USDC + expected_interest - expected_fee);
    println!(
        "4. after 1 year APR {:.4}%: owe {} USDC = {} borrowed + {} interest ({} to lenders, {} protocol fee)",
        rate_per_second as f64 * SECONDS_PER_YEAR as f64 / 1e16, usd(debt_now), usd(borrowed_amount), usd(expected_interest),
        usd(expected_interest - expected_fee), usd(expected_fee)
    );

    let meta = env.redeem(&user, &USDC_RESERVE, ctokens).expect("redeem via margin_execute");
    let redeemed: MarginExecuted = cpi_event(&meta);
    assert_eq!(redeemed.spent[0].amount, ctokens);
    let (liquidity_after, supply_after) = reserve_rate(&env.svm, &USDC_RESERVE);
    let expected_redeem = (ctokens as u128 * liquidity_after / supply_after as u128) as u64;
    assert!(redeemed.received[0].amount.abs_diff(expected_redeem) <= 1, "redeemed {} vs rate-implied {expected_redeem}", redeemed.received[0].amount);
    let kamino_yield = redeemed.received[0].amount as i128 - supplied.spent[0].amount as i128;
    assert!(kamino_yield > 0, "a year in Kamino earns interest");
    let usdc_back = env.balance(&margin, &MAINNET_USDC);
    let expected_hf_after = borrow_health_wad(&[usdc_value(usdc_back, false)], &[usdc_value(debt_now, true)]);
    assert_eq!(redeemed.borrow_health_factor_wad, expected_hf_after);
    let closed_form = f64::from(HEALTH_WEIGHT_BPS) / 10_000.0 * (4_000.0 + kamino_yield as f64 / 1e6) / (debt_now as f64 / 1e6);
    assert!((redeemed.borrow_health_factor_wad as f64 / 1e18 - closed_form).abs() < 1e-5);
    assert!(!env.holds(&user, &USDC_RESERVE.collateral_mint), "the emptied cUSDC vault counts for nothing");

    let meta = send(&mut env.svm, &user, &[ix_user_repay_from_margin(&user.pubkey(), &margin, &MAINNET_USDC, 0, true)], &[]).expect("repay all");
    let repaid: DebtRepaid = event(&meta.logs);
    assert_eq!(repaid.assets, debt_now, "repay-all pays principal + interest exactly");
    assert_eq!(repaid.remaining_debt_shares, 0);
    let pool = fetch_reserve(&env.svm, &MAINNET_USDC);
    assert_eq!(pool.total_borrow_assets, 0);
    assert_eq!(pool.accounted_liquidity_assets, 100_000 * USDC + expected_interest);

    let usdc_after_repay = env.balance(&margin, &MAINNET_USDC);
    assert_eq!(usdc_after_repay, usdc_back - debt_now);
    let ix = ix_user_withdraw_collateral(&user.pubkey(), &margin, &MAINNET_USDC, usdc_after_repay, 0, &env.health(&[]));
    send(&mut env.svm, &user, &[ix], &[]).expect("withdraw everything");
    let wallet = token_balance(&env.svm, &get_associated_token_address(&user.pubkey(), &MAINNET_USDC));

    assert_eq!(wallet as i128, equity as i128 - expected_interest as i128 + kamino_yield);
    let net = wallet as i128 - equity as i128;
    println!(
        "5. unwind       redeemed {} USDC (Kamino paid {} USDC, {:.2}% on the 4,000), HF {}; repaid {} USDC; withdrew {} USDC",
        usd(redeemed.received[0].amount), usd(kamino_yield as u64), kamino_yield as f64 / supplied.spent[0].amount as f64 * 100.0,
        hf(redeemed.borrow_health_factor_wad), usd(repaid.assets), usd(wallet)
    );
    println!(
        "   net result   {}{} USDC on 1,000 equity = Kamino yield {} − Vanna interest {} ({:+.2}%)",
        if net >= 0 { "+" } else { "-" }, usd(net.unsigned_abs() as u64), usd(kamino_yield as u64), usd(expected_interest),
        net as f64 / equity as f64 * 100.0
    );
}
