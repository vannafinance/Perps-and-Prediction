//! Liquidating a margin with futures open at Phoenix: `public_liquidate_venue` closes every position (reduce-only, in
//! an allowed market) and withdraws the collateral into the margin's vault, then `public_liquidate` repays the debt and
//! seizes everything, all in one transaction. The core checks what the closes cost against the index: at most 5% of
//! the positions' initial margin for a solvent margin, 3% of their notional for one that already owed more than it held.
use crate::common::*;
use crate::env::*;
use anchor_lang::solana_program::instruction::AccountMeta;
use solana_signer::Signer;
use vanna_credit_layer::errors::VannaError;
use vanna_credit_layer::events::{Liquidated, VenueLiquidated};
use vanna_oracle::phoenix::{amount_data, DEPOSIT_FUNDS};
use vanna_validator::ValidatorError;

const DEBT: u64 = 2_000;
/// $5,000 long at 5x: $1,000 of initial margin.
const THREE: [(&str, f64); 3] = [("BTC", 2_000.0), ("ETH", 2_000.0), ("SOL", 1_000.0)];
/// The most a margin may hold: all five markets, $5,000 long in all, $1,267 of initial margin (NVDA and TSLA at 3x).
const FIVE: [(&str, f64); 5] =
    [("BTC", 1_000.0), ("ETH", 1_000.0), ("SOL", 1_000.0), ("NVDA", 1_000.0), ("TSLA", 1_000.0)];
/// Liquidatable (at or under the 1.1 line) and still solvent.
const LIQUIDATABLE: f64 = 1.05;
/// Owing more than it holds: a rescue.
const UNDERWATER: f64 = 0.9;

/// A margin that borrowed $2,000, put its own `own` dollars and the loan at Phoenix and went long `positions`, enough
/// to stay over the 1.25 borrow line with every position's initial margin held back. Past Phoenix's deposit cooldown.
fn levered(env: &mut Env, positions: &[(&str, f64)], own: u64) -> Trader {
    let t = env.trader(own * UNIT);
    env.borrow(&t, DEBT * UNIT).unwrap_or_else(|e| panic!("borrow: {:#?}", e.meta.logs));
    env.fund(&t, (own + DEBT) * UNIT).unwrap_or_else(|e| panic!("fund: {:#?}", e.meta.logs));
    for (symbol, dollars) in positions {
        let lots = env.lots(symbol, *dollars);
        env.trade(&t, symbol, LONG, lots, false).unwrap_or_else(|e| panic!("open {symbol}: {:#?}", e.meta.logs));
    }
    env.cool_down();
    t
}

/// Every market the margin holds falls by the same share, until the margin's health (all of it at Phoenix, against
/// the debt) is `health`.
fn fall_to(env: &mut Env, t: &Trader, positions: &[(&str, f64)], health: f64) {
    let price = env.venue_price(t);
    let target = health * DEBT as f64 * 1e9;
    let drop = (price.value as f64 - target) / price.notional as f64;
    assert!(drop > 0.0 && drop < 0.5, "a fall of {drop}");
    for (symbol, _) in positions {
        let usd = env.market(symbol).usd * (1.0 - drop);
        env.move_market(symbol, usd);
    }
}

fn liquidatable(env: &mut Env, positions: &[(&str, f64)], own: u64, health: f64) -> Trader {
    let t = levered(env, positions, own);
    fall_to(env, &t, positions, health);
    t
}

#[test]
fn one_transaction_closes_every_position_and_the_margin() {
    let mut env = setup();
    let t = liquidatable(&mut env, &THREE, 1_600, LIQUIDATABLE);
    assert_eq!(env.open_positions(&t), 3);
    let liquidator = env.liquidator(5_000 * UNIT);
    let calls = env.close_and_withdraw(&liquidator, &t);
    assert_eq!(calls.len(), 4, "three closes and the withdrawal");

    let meta = env.liquidate(&liquidator, &t, &calls).unwrap_or_else(|e| panic!("liquidate: {:#?}", e.meta.logs));
    let venue: VenueLiquidated = cpi_event(&meta);
    assert_eq!(venue.margin_account, t.margin);
    assert_eq!(venue.liquidator, liquidator.pubkey());
    assert_eq!((venue.calls, venue.positions_closed), (4, 3));
    assert!(!venue.venue_open, "nothing left at Phoenix");
    assert!(venue.collateral_withdrawn > 2_000 * UNIT && venue.collateral_withdrawn < 2_200 * UNIT);
    assert!(venue.collateral_value >= venue.debt_value, "closed without bad debt");
    let closed: Liquidated = cpi_event(&meta);
    assert_eq!(closed.debts_repaid, 1);

    // Every position closed, every PHUSD out of Phoenix and seized, the debt repaid.
    assert_eq!(env.open_positions(&t), 0);
    assert_eq!(env.phoenix(&t).collateral, 0);
    assert!(!env.venue_active(&t));
    let margin = fetch_margin(&env.svm, &t.user.pubkey());
    assert_eq!(margin.debt_count, 0);
    assert_eq!(env.vault(&t, &env.phusd), 0);
    let seized = token_balance_or_zero(&env.svm, &get_associated_token_address(&liquidator.pubkey(), &env.phusd));
    assert_eq!(seized, venue.collateral_withdrawn);
}

#[test]
fn five_positions_close_at_once() {
    let mut env = setup();
    let t = liquidatable(&mut env, &FIVE, 1_900, LIQUIDATABLE);
    assert_eq!(env.open_positions(&t), 5);
    let liquidator = env.liquidator(5_000 * UNIT);
    let calls = env.close_and_withdraw(&liquidator, &t);
    assert_eq!(calls.len(), 6, "five closes and the withdrawal");
    let meta = env.liquidate(&liquidator, &t, &calls).unwrap_or_else(|e| panic!("liquidate: {:#?}", e.meta.logs));
    // Five closes, the withdrawal and the close-out fit one transaction with room to spare.
    assert!(meta.compute_units_consumed < 1_200_000, "{} compute units", meta.compute_units_consumed);
    let venue: VenueLiquidated = cpi_event(&meta);
    assert_eq!((venue.calls, venue.positions_closed), (6, 5));
    assert!(!venue.venue_open);
    assert_eq!(env.open_positions(&t), 0);
    assert_eq!(fetch_margin(&env.svm, &t.user.pubkey()).debt_count, 0);
}

#[test]
fn a_healthy_margin_is_left_alone() {
    let mut env = setup();
    let t = levered(&mut env, &THREE, 1_600);
    let liquidator = env.liquidator(5_000 * UNIT);
    let calls = env.closes(&t);
    assert_vanna_error(env.liquidate_venue(&liquidator, &t, &calls), VannaError::PositionHealthy);

    // Nor one without debt, whatever its positions.
    let free = env.trader(2_000 * UNIT);
    env.fund(&free, 2_000 * UNIT).unwrap();
    let lots = env.lots("BTC", 3_000.0);
    env.trade(&free, "BTC", LONG, lots, false).unwrap();
    let calls = env.closes(&free);
    assert_vanna_error(env.liquidate_venue(&liquidator, &free, &calls), VannaError::PositionHealthy);
}

#[test]
fn every_position_closes_or_none_does() {
    let mut env = setup();
    let t = liquidatable(&mut env, &THREE, 1_600, LIQUIDATABLE);
    let liquidator = env.liquidator(5_000 * UNIT);
    // BTC and ETH closed, SOL left open.
    let calls = vec![env.close_call(&t, "BTC", CLOSE_LIMIT_BPS), env.close_call(&t, "ETH", CLOSE_LIMIT_BPS)];
    assert_vanna_error(env.liquidate_venue(&liquidator, &t, &calls), VannaError::VenuePositionsOpen);
    assert_eq!(env.open_positions(&t), 3, "the whole instruction rolled back");

    // And the close-out alone never runs over open positions.
    let l = liquidator.pubkey();
    let held = env.held_mints(&t);
    let ixs = vec![
        compute_budget(),
        ix_create_vault(&l, &l, &env.phusd, &anchor_spl::token::ID),
        env.ix_close_out(&l, &t, &held, true),
    ];
    assert_vanna_error(send_v0(&mut env.svm, &liquidator, &ixs).0, VannaError::VenuePositionsOpen);
}

#[test]
fn a_liquidation_only_closes() {
    let mut env = setup();
    let t = liquidatable(&mut env, &THREE, 1_600, LIQUIDATABLE);
    let liquidator = env.liquidator(5_000 * UNIT);

    // An order that may open: not reduce-only.
    let mut calls = env.closes(&t);
    let m = env.market("BTC");
    let (_, metas) = calls[0].clone();
    let mut order = market_order(&env.ex, &m, SHORT, env.base_lots(&t, "BTC").unsigned_abs(), false);
    order.price_in_ticks = Some(env.ex.ticks("BTC", m.usd * 0.95));
    calls[0] = (order.data(), metas);
    assert_custom_error(env.liquidate_venue(&liquidator, &t, &calls), validator_error(ValidatorError::CallNotAllowed));

    // A deposit.
    let mut calls = env.closes(&t);
    calls.insert(0, (amount_data(DEPOSIT_FUNDS, UNIT), env.deposit_accounts(&t)));
    assert_custom_error(env.liquidate_venue(&liquidator, &t, &calls), validator_error(ValidatorError::CallNotAllowed));

    // A reduce-only order in a market a margin may not trade.
    let mut calls = env.closes(&t);
    let meta = env.market("META");
    let order = market_order(&env.ex, &meta, SHORT, env.lots("META", 100.0), true);
    calls.insert(0, (order.data(), env.order_accounts(&t, &meta)));
    assert_custom_error(
        env.liquidate_venue(&liquidator, &t, &calls),
        validator_error(ValidatorError::MarketNotAllowed),
    );
    assert_eq!(env.open_positions(&t), 3);
}

#[test]
fn a_close_stays_within_the_band() {
    let mut env = setup();
    let t = liquidatable(&mut env, &THREE, 1_600, LIQUIDATABLE);
    let liquidator = env.liquidator(5_000 * UNIT);
    // A solvent margin's closes may cost 5% of the initial margin: 1% of the notional at 5x. Phoenix's book 2% under
    // the index fills them about 2.4% under it.
    for (symbol, _) in THREE {
        env.shift_book(symbol, 0.98);
    }
    let calls = env.closes(&t);
    assert_vanna_error(env.liquidate_venue(&liquidator, &t, &calls), VannaError::VenueCloseOutsideBand);
    assert_eq!(env.open_positions(&t), 3);

    // With the book back at the index (fills 0.4% under it) the same closes go through.
    for (symbol, _) in THREE {
        env.shift_book(symbol, 1.0);
    }
    let calls = env.close_and_withdraw(&liquidator, &t);
    env.liquidate(&liquidator, &t, &calls).unwrap_or_else(|e| panic!("liquidate: {:#?}", e.meta.logs));
    assert_eq!(env.open_positions(&t), 0);
}

#[test]
fn a_rescue_takes_the_wider_band() {
    let mut env = setup();
    // Owing more than it holds, the margin's closes may cost 3% of the notional: the same 2.4% a solvent margin may
    // not give up goes through.
    let t = liquidatable(&mut env, &THREE, 1_600, UNDERWATER);
    for (symbol, _) in THREE {
        env.shift_book(symbol, 0.98);
    }
    let liquidator = env.liquidator(5_000 * UNIT);
    let calls = env.close_and_withdraw(&liquidator, &t);
    let meta = env.liquidate(&liquidator, &t, &calls).unwrap_or_else(|e| panic!("rescue: {:#?}", e.meta.logs));
    let venue: VenueLiquidated = cpi_event(&meta);
    assert_eq!(venue.positions_closed, 3);
    assert!(venue.collateral_value < venue.debt_value);
    // The lender is still repaid in full: the liquidator takes the loss.
    assert_eq!(fetch_margin(&env.svm, &t.user.pubkey()).debt_count, 0);
    assert_eq!(env.open_positions(&t), 0);

    // Past 3% even a rescue is refused: the book 3% under the index fills about 3.4% under it.
    let mut env = setup();
    let t = liquidatable(&mut env, &THREE, 1_600, UNDERWATER);
    for (symbol, _) in THREE {
        env.shift_book(symbol, 0.97);
    }
    let liquidator = env.liquidator(5_000 * UNIT);
    let calls = env.closes(&t);
    assert_vanna_error(env.liquidate_venue(&liquidator, &t, &calls), VannaError::VenueCloseOutsideBand);
}

#[test]
fn the_collateral_only_goes_to_the_margin() {
    let mut env = setup();
    let t = liquidatable(&mut env, &THREE, 1_600, LIQUIDATABLE);
    let liquidator = env.liquidator(5_000 * UNIT);
    let l = liquidator.pubkey();
    // The withdrawal pointed at the liquidator's own PHUSD account.
    let mut calls = env.closes(&t);
    let mut withdraw = env.withdraw_call(&t, 100 * UNIT);
    withdraw.1[7] = AccountMeta::new(get_associated_token_address(&l, &env.phusd), false);
    calls.push(withdraw);
    let ixs = vec![
        compute_budget(),
        ix_create_vault(&l, &t.margin, &env.phusd, &anchor_spl::token::ID),
        ix_create_vault(&l, &l, &env.phusd, &anchor_spl::token::ID),
        env.ix_liquidate_venue(&l, &t, &calls),
    ];
    assert_custom_error(
        send_v0(&mut env.svm, &liquidator, &ixs).0,
        validator_error(ValidatorError::InvalidCallAccounts),
    );
}

#[test]
fn the_calls_must_be_there() {
    let mut env = setup();
    let t = liquidatable(&mut env, &THREE, 1_600, LIQUIDATABLE);
    let liquidator = env.liquidator(5_000 * UNIT);
    assert_vanna_error(env.liquidate_venue(&liquidator, &t, &[]), VannaError::InvalidVenueCalls);
    let calls = vec![env.withdraw_call(&t, UNIT); 9];
    assert_vanna_error(env.liquidate_venue(&liquidator, &t, &calls), VannaError::InvalidVenueCalls);
}

#[test]
fn only_a_margin_with_an_account_at_phoenix() {
    let mut env = setup();
    let t = env.trader(1_000 * UNIT);
    env.borrow(&t, 500 * UNIT).unwrap();
    let liquidator = env.liquidator(5_000 * UNIT);
    let calls = vec![env.withdraw_call(&t, UNIT)];
    let l = liquidator.pubkey();
    let ixs = vec![
        compute_budget(),
        ix_create_vault(&l, &t.margin, &env.phusd, &anchor_spl::token::ID),
        env.ix_liquidate_venue(&l, &t, &calls),
    ];
    assert_vanna_error(send_v0(&mut env.svm, &liquidator, &ixs).0, VannaError::VenueNotActive);
}

/// Anyone may send lamports to a margin's Phoenix trader and call Phoenix's `sync_native`, which takes no signer and
/// adds a native SOL row (`0xFFFF_0000`) to the trader. Where Phoenix refuses it (native SOL off), the row is written as
/// `sync_native` writes it on mainnet. Neither the owner nor a liquidation may be stopped by it. (The owner's exit is
/// tried while the margin is over the borrow line: under it every `margin_execute`, a close included, is refused.)
#[test]
fn a_strangers_native_sol_row_freezes_nothing() {
    use crate::exchange::{discriminator, PHOENIX};
    use anchor_lang::solana_program::instruction::Instruction;

    let mut env = setup();
    let t = levered(&mut env, &THREE, 1_600);
    let trader = vanna_oracle::phoenix::trader_address(&t.margin);
    let rows = |env: &Env| {
        let data = env.svm.get_account(&trader).unwrap().data;
        u64::from_le_bytes(data[224..232].try_into().unwrap()) as usize
    };
    let value_before = env.venue_price(&t).value;
    let rows_before = rows(&env);

    let stranger = funded_keypair(&mut env.svm);
    let mut accounts = vec![
        AccountMeta::new_readonly(PHOENIX, false),
        AccountMeta::new_readonly(env.ex.address("logAuthority"), false),
        AccountMeta::new(env.ex.address("globalConfig"), false),
        AccountMeta::new(trader, false),
    ];
    accounts.extend(env.ex.trader_indexes());
    let sync = Instruction { program_id: PHOENIX, accounts, data: discriminator("sync_native").to_vec() };
    let lamport = solana_system_interface::instruction::transfer(&stranger.pubkey(), &trader, 1);
    if let Err(failure) = send(&mut env.svm, &stranger, &[lamport, sync], &[]) {
        let logs = failure.meta.logs.join(" | ");
        assert!(
            logs.contains("Phoenix Eternal: SyncNative")
                && (logs.contains("feature is disabled") || logs.contains("Native SOL collateral is disabled")),
            "refused for another reason: {logs}"
        );
        let mut account = env.svm.get_account(&trader).unwrap();
        let at = 240 + rows_before * 40;
        assert!(at + 40 <= account.data.len(), "room for one more row");
        account.data[at..at + 8].copy_from_slice(&0xFFFF_0000u64.to_le_bytes());
        account.data[at + 8..at + 16].copy_from_slice(&1u64.to_le_bytes());
        account.data[224..232].copy_from_slice(&((rows_before + 1) as u64).to_le_bytes());
        env.svm.set_account(trader, account).unwrap();
    }
    assert_eq!(rows(&env), rows_before + 1, "the native SOL row is there");
    // The oracle skips the row: the margin is worth what it was.
    assert_eq!(env.venue_price(&t).value, value_before);
    assert_eq!(env.open_positions(&t), 3);

    // The owner can still close and leave, in a copy of the world.
    let mut owner_world = env.svm.clone();
    std::mem::swap(&mut env.svm, &mut owner_world);
    for (symbol, _) in THREE {
        env.close(&t, symbol).unwrap_or_else(|e| panic!("owner closes {symbol}: {:#?}", e.meta.logs));
    }
    env.withdraw_all(&t).unwrap_or_else(|e| panic!("owner withdraws: {:#?}", e.meta.logs));
    assert!(!env.venue_active(&t));
    std::mem::swap(&mut env.svm, &mut owner_world);

    // And once the market falls, a liquidation closes everything and the margin in one transaction.
    fall_to(&mut env, &t, &THREE, LIQUIDATABLE);
    let liquidator = env.liquidator(5_000 * UNIT);
    let calls = env.close_and_withdraw(&liquidator, &t);
    env.liquidate(&liquidator, &t, &calls).unwrap_or_else(|e| panic!("liquidate: {:#?}", e.meta.logs));
    assert_eq!(env.open_positions(&t), 0);
    assert!(!env.venue_active(&t));
    assert_eq!(fetch_margin(&env.svm, &t.user.pubkey()).debt_count, 0);
}
