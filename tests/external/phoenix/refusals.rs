//! Calls the validator or the core refuses: another trader's account, a market a margin may not trade, an order without
//! a limit, a withdrawal Phoenix would queue, a call without the venue account, and closing a margin that still has an
//! account at Phoenix.
use crate::common::*;
use crate::env::*;
use crate::exchange::PHOENIX;
use anchor_lang::prelude::Pubkey;
use anchor_lang::solana_program::instruction::AccountMeta;
use solana_signer::Signer;
use vanna_credit_layer::errors::VannaError;
use vanna_oracle::phoenix::{amount_data, trader_address, DEPOSIT_FUNDS};
use vanna_validator::ValidatorError;

/// Two funded traders: the second's accounts are the ones the first must not reach.
fn two() -> (Env, Trader, Trader) {
    let mut env = setup();
    let a = env.trader(5_000 * UNIT);
    let b = env.trader(5_000 * UNIT);
    env.fund(&a, 2_000 * UNIT).unwrap();
    env.fund(&b, 2_000 * UNIT).unwrap();
    (env, a, b)
}

fn invalid_accounts() -> u32 {
    validator_error(ValidatorError::InvalidCallAccounts)
}

#[test]
fn another_traders_account_is_refused() {
    let (mut env, a, b) = two();
    let m = env.market("BTC");
    let order = market_order(&env.ex, &m, LONG, env.lots("BTC", 500.0), false);

    // Trading on b's trader.
    let mut accounts = env.order_accounts(&a, &m);
    accounts[4] = AccountMeta::new(trader_address(&b.margin), false);
    let ix = env.ix_execute(&a, &PHOENIX, order.data(), &accounts);
    assert_custom_error(env.run(&a, vec![ix]), invalid_accounts());

    // Depositing into b's trader.
    let mut accounts = env.deposit_accounts(&a);
    accounts[5] = AccountMeta::new(trader_address(&b.margin), false);
    let ix = env.ix_execute(&a, &PHOENIX, amount_data(DEPOSIT_FUNDS, UNIT), &accounts);
    assert_custom_error(env.run(&a, vec![ix]), invalid_accounts());

    // Withdrawing b's collateral into a's vault, or a's into b's vault.
    let mut accounts = env.withdraw_accounts(&a);
    accounts[4] = AccountMeta::new(trader_address(&b.margin), false);
    let ix = env.ix_execute(&a, &PHOENIX, amount_data(vanna_oracle::phoenix::WITHDRAW_FUNDS, UNIT), &accounts);
    assert_custom_error(env.run(&a, vec![ix]), invalid_accounts());
    let mut accounts = env.withdraw_accounts(&a);
    accounts[7] = AccountMeta::new(margin_vault_ata(&b.margin, &env.phusd), false);
    let ix = env.ix_execute(&a, &PHOENIX, amount_data(vanna_oracle::phoenix::WITHDRAW_FUNDS, UNIT), &accounts);
    assert_custom_error(env.run(&a, vec![ix]), invalid_accounts());

    // Signing as b's margin: the core binds the signer slot to the caller's own.
    let mut accounts = env.order_accounts(&a, &m);
    accounts[3] = AccountMeta::new_readonly(b.margin, false);
    let ix = env.ix_execute(&a, &PHOENIX, order.data(), &accounts);
    assert_vanna_error(env.run(&a, vec![ix]), VannaError::InvalidCallAccounts);
    assert_eq!(env.base_lots(&b, "BTC"), 0);
    assert_eq!(env.phoenix(&b).collateral, 2_000 * UNIT as i64);
}

#[test]
fn only_the_allowed_markets_trade() {
    let (mut env, a, _) = two();
    let not_allowed = validator_error(ValidatorError::MarketNotAllowed);
    // META is live at Phoenix, but not one of `MARKETS`: refused whichever side, even reduce-only.
    let meta = env.market("META");
    for (side, reduce_only) in [(LONG, false), (SHORT, false), (SHORT, true)] {
        let order = market_order(&env.ex, &meta, side, env.lots("META", 500.0), reduce_only);
        let ix = env.ix_order(&a, &meta, &order);
        assert_custom_error(env.run(&a, vec![ix]), not_allowed);
    }

    // An account that is no orderbook in Phoenix's asset map.
    let m = env.market("BTC");
    let order = market_order(&env.ex, &m, LONG, env.lots("BTC", 500.0), false);
    let mut accounts = env.order_accounts(&a, &m);
    let at = accounts.len() - 2;
    accounts[at] = AccountMeta::new(Pubkey::new_unique(), false);
    let ix = env.ix_execute(&a, &PHOENIX, order.data(), &accounts);
    assert_custom_error(env.run(&a, vec![ix]), not_allowed);

    // META's orderbook behind BTC's spline: the orderbook decides the market.
    let mut accounts = env.order_accounts(&a, &m);
    accounts[at] = AccountMeta::new(meta.orderbook, false);
    let ix = env.ix_execute(&a, &PHOENIX, order.data(), &accounts);
    assert_custom_error(env.run(&a, vec![ix]), not_allowed);

    // ETH's orderbook with BTC's spline: both allowed, so the validator lets it through; Phoenix refuses the spline
    // that is not the orderbook's.
    let eth = env.market("ETH");
    let mut accounts = env.order_accounts(&a, &m);
    accounts[at] = AccountMeta::new(eth.orderbook, false);
    let ix = env.ix_execute(&a, &PHOENIX, order.data(), &accounts);
    assert!(env.run(&a, vec![ix]).is_err());
    assert_eq!(env.open_positions(&a), 0);
}

#[test]
fn an_order_needs_a_limit_and_no_quote_budget() {
    let (mut env, a, _) = two();
    let m = env.market("BTC");
    let mut order = market_order(&env.ex, &m, LONG, env.lots("BTC", 500.0), false);
    order.price_in_ticks = None;
    let ix = env.ix_order(&a, &m, &order);
    assert_custom_error(env.run(&a, vec![ix]), validator_error(ValidatorError::CallNotAllowed));

    let mut order = market_order(&env.ex, &m, LONG, env.lots("BTC", 500.0), false);
    order.num_quote_lots = Some(1_000);
    let ix = env.ix_order(&a, &m, &order);
    assert_custom_error(env.run(&a, vec![ix]), validator_error(ValidatorError::CallNotAllowed));

    let mut order = market_order(&env.ex, &m, LONG, 0, false);
    order.num_base_lots = 0;
    let ix = env.ix_order(&a, &m, &order);
    assert_custom_error(env.run(&a, vec![ix]), validator_error(ValidatorError::ZeroAmount));

    // Trailing bytes after the order: not the instruction the validator read.
    let order = market_order(&env.ex, &m, LONG, env.lots("BTC", 500.0), false);
    let mut data = order.data();
    data.push(0);
    let ix = env.ix_execute(&a, &PHOENIX, data, &env.order_accounts(&a, &m));
    assert_custom_error(env.run(&a, vec![ix]), oracle_error(vanna_oracle::OracleError::MalformedInstruction));
    assert_eq!(env.open_positions(&a), 0);
}

#[test]
fn a_withdrawal_must_be_paid_now() {
    let (mut env, a, _) = two();
    // Within Phoenix's deposit cooldown Phoenix itself refuses.
    let ix = env.ix_withdraw(&a, 500 * UNIT);
    assert!(env.run(&a, vec![ix]).is_err());
    env.cool_down();
    let ix = env.ix_withdraw(&a, u64::MAX / 2);
    assert_custom_error(env.run(&a, vec![ix]), validator_error(ValidatorError::WithdrawWouldQueue));
    let ix = env.ix_withdraw(&a, 0);
    assert_custom_error(env.run(&a, vec![ix]), validator_error(ValidatorError::ZeroAmount));
    // Within the budget it pays into the margin's vault.
    let ix = env.ix_withdraw(&a, 500 * UNIT);
    env.run(&a, vec![ix]).unwrap_or_else(|e| panic!("withdraw: {:#?}", e.meta.logs));
    assert_eq!(env.vault(&a, &env.phusd), 500 * UNIT);
    assert_eq!(env.held_mints(&a), vec![env.usdc, env.phusd]);
}

#[test]
fn a_venue_call_needs_the_venue_account() {
    let (mut env, a, _) = two();
    let m = env.market("BTC");
    let order = market_order(&env.ex, &m, LONG, env.lots("BTC", 500.0), false);
    let accounts = env.order_accounts(&a, &m);

    // Without the venue account.
    let rest = env.rest(&a, env.groups(&a), false);
    let ix = ix_margin_execute(&a.user.pubkey(), &PHOENIX, order.data(), &accounts, &rest);
    assert_vanna_error(env.run(&a, vec![ix]), VannaError::InvalidVenueAccount);
    assert_eq!(env.open_positions(&a), 0);

    // With it the call goes through.
    let ix = env.ix_order(&a, &m, &order);
    env.run(&a, vec![ix]).unwrap_or_else(|e| panic!("order: {:#?}", e.meta.logs));
    assert_eq!(env.open_positions(&a), 1);
}

#[test]
fn a_margin_with_an_account_at_phoenix_stays_open() {
    let mut env = setup();
    let t = env.trader(1_000 * UNIT);
    env.fund(&t, 1_000 * UNIT).unwrap();
    let u = t.user.pubkey();
    assert_vanna_error(send(&mut env.svm, &t.user, &[ix_user_close_margin(&u, &t.margin)], &[]), VannaError::VenueOpen);
}

#[test]
fn a_margin_without_a_venue_account_passes_what_it_always_did() {
    let mut env = setup();
    let t = env.trader(1_000 * UNIT);
    assert!(!env.venue_active(&t));
    // The Ember wrap, with no venue account: as before Phoenix existed.
    let ix = env.ix_wrap(&t, 100 * UNIT, false);
    env.run(&t, vec![ix]).unwrap_or_else(|e| panic!("wrap: {:#?}", e.meta.logs));
    assert_eq!(env.vault(&t, &env.phusd), 100 * UNIT);
    assert!(!env.venue_active(&t));
    // Passing the venue account anyway is refused: the account lists stay exact.
    let ix = env.ix_wrap(&t, 100 * UNIT, true);
    assert_vanna_error(env.run(&t, vec![ix]), VannaError::InvalidAgentAccounts);
}
