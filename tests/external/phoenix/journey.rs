//! The owner's round trip: USDC into PHUSD, PHUSD into Phoenix, a position opened and closed, everything withdrawn,
//! and what the margin's health counts on the way.
use crate::common::*;
use crate::env::*;
use crate::exchange::PHOENIX;
use solana_signer::Signer as _;
use vanna_credit_layer::errors::VannaError;
use vanna_credit_layer::events::MarginExecuted;

#[test]
fn fund_trade_close_and_withdraw() {
    let mut env = setup();
    let t = env.trader(10_000 * UNIT);
    assert!(!env.venue_active(&t));

    let res = env.fund(&t, 4_000 * UNIT);
    let meta = res.unwrap_or_else(|e| panic!("fund: {:#?}", e.meta.logs));
    let executed: MarginExecuted = cpi_event(&meta);
    assert_eq!(executed.program_id, PHOENIX);
    assert!(env.venue_active(&t), "a deposit opens the margin's venue account");
    assert_eq!(env.phoenix(&t).collateral, 4_000 * UNIT as i64);
    assert_eq!(env.vault(&t, &env.usdc), 6_000 * UNIT);
    assert_eq!(env.vault(&t, &env.phusd), 0);

    let price = env.venue_price(&t);
    assert_eq!(price.value, 4_000 * 1_000_000_000, "PHUSD at $1, in USD at 9 decimals");
    assert_eq!(price.borrow_value, price.value, "no position: nothing held back");
    assert_eq!((price.positions, price.notional), (0, 0));
    assert!(price.open);

    let lots = env.lots("BTC", 1_000.0);
    env.trade(&t, "BTC", LONG, lots, false).unwrap_or_else(|e| panic!("open: {:#?}", e.meta.logs));
    assert_eq!(env.base_lots(&t, "BTC"), lots as i64);
    let price = env.venue_price(&t);
    assert_eq!(price.positions, 1);
    assert!(price.notional > 990 * 1_000_000_000 && price.notional < 1_010 * 1_000_000_000);
    assert!(price.initial_margin > 198 * 1_000_000_000 && price.initial_margin < 202 * 1_000_000_000, "a fifth at 5x");
    assert!(price.value - price.borrow_value >= price.initial_margin, "the initial margin is held back from borrowing");
    assert!(price.value < 4_000 * 1_000_000_000, "bought over the index: the spread counts against it");

    env.close(&t, "BTC").unwrap_or_else(|e| panic!("close: {:#?}", e.meta.logs));
    assert_eq!(env.base_lots(&t, "BTC"), 0);
    assert_eq!(env.venue_price(&t).positions, 0);

    env.withdraw_all(&t).unwrap_or_else(|e| panic!("withdraw: {:#?}", e.meta.logs));
    assert!(!env.venue_active(&t), "nothing left at Phoenix");
    assert_eq!(env.phoenix(&t).collateral, 0);
    assert_eq!(env.vault(&t, &env.phusd), 0, "every PHUSD unwrapped");
    let usdc = env.vault(&t, &env.usdc);
    assert!(usdc < 10_000 * UNIT && usdc > 9_980 * UNIT, "only the round trip's spread and fees lost: {usdc}");

    // With nothing left at Phoenix the margin closes as before.
    let u = t.user.pubkey();
    send(&mut env.svm, &t.user, &[ix_user_close_margin(&u, &t.margin)], &[]).unwrap();
}

#[test]
fn the_venue_counts_toward_borrowing() {
    let mut env = setup();
    let t = env.trader(2_000 * UNIT);
    env.fund(&t, 2_000 * UNIT).unwrap();
    assert_eq!(env.vault(&t, &env.usdc), 0, "everything is at Phoenix");

    // Only the venue's $2,000 can carry a $1,000 borrow: without it the margin would hold $1,000 against $1,000, under
    // the 1.25 borrow line.
    env.borrow(&t, 1_000 * UNIT).unwrap_or_else(|e| panic!("borrow: {:#?}", e.meta.logs));
    assert_eq!(fetch_margin(&env.svm, &t.user.pubkey()).debt_count, 1);

    // Even with the venue counted, $2,000 + $9,000 against $9,000 is 1.22: under the line.
    assert_vanna_error(env.borrow(&t, 8_000 * UNIT), VannaError::HealthFactorTooLow);
}

#[test]
fn a_margin_with_a_venue_must_pass_it() {
    let mut env = setup();
    let t = env.trader(2_000 * UNIT);
    env.fund(&t, 1_000 * UNIT).unwrap();

    // A borrow that leaves the venue account out: its value must not silently drop out of the margin.
    let groups = health_groups(&env.svm, &t.user.pubkey(), &env.mints(), Some(&env.usdc), Some(&env.usdc));
    let rest = env.rest(&t, groups, false);
    let ix = ix_user_borrow(&t.user.pubkey(), &t.margin, &env.usdc, 100 * UNIT, u128::MAX, &rest);
    let user = t.user.insecure_clone();
    assert_vanna_error(send_v0(&mut env.svm, &user, &[compute_budget(), ix]).0, VannaError::InvalidVenueAccount);

    // And an account in its place that is not the venue.
    let groups = health_groups(&env.svm, &t.user.pubkey(), &env.mints(), Some(&env.usdc), Some(&env.usdc));
    let mut rest = groups;
    rest.push(ro(env.exchange));
    rest.extend(oracle_segment(&env.price_keys(&t)));
    let ix = ix_user_borrow(&t.user.pubkey(), &t.margin, &env.usdc, 100 * UNIT, u128::MAX, &rest);
    assert_vanna_error(send_v0(&mut env.svm, &user, &[compute_budget(), ix]).0, VannaError::InvalidVenueAccount);
}

#[test]
fn losses_at_the_venue_lower_what_the_owner_may_withdraw() {
    let mut env = setup();
    let t = env.trader(2_000 * UNIT);
    env.fund(&t, 2_000 * UNIT).unwrap();
    env.borrow(&t, 1_000 * UNIT).unwrap();
    let lots = env.lots("BTC", 5_000.0);
    env.trade(&t, "BTC", LONG, lots, false).unwrap_or_else(|e| panic!("open: {:#?}", e.meta.logs));

    // BTC falls 10%: the venue loses about $500, so the borrowed $1,000 can no longer leave.
    let usd = env.market("BTC").usd * 0.9;
    env.move_market("BTC", usd);
    assert_vanna_error(env.withdraw_collateral(&t, 1_000 * UNIT), VannaError::HealthFactorTooLow);
    env.withdraw_collateral(&t, 100 * UNIT).unwrap_or_else(|e| panic!("small withdrawal: {:#?}", e.meta.logs));
}

/// Phoenix settles the whole account in PHUSD, one to a dollar of index: off its peg, all of it is worth PHUSD's price,
/// the positions' base as much as their quote, so neither a long nor a short is valued for what PHUSD trades under a
/// dollar. (PHUSD is priced at USDC's feed here.)
#[test]
fn the_whole_account_is_valued_at_phusds_price() {
    let mut env = setup();
    for side in [LONG, SHORT] {
        let t = env.trader(10_000 * UNIT);
        env.fund(&t, 4_000 * UNIT).unwrap_or_else(|e| panic!("fund: {:#?}", e.meta.logs));
        let lots = env.lots("ETH", 3_000.0);
        env.trade(&t, "ETH", side, lots, false).unwrap_or_else(|e| panic!("open: {:#?}", e.meta.logs));
        let pegged = env.venue_price(&t);
        let now = env.now();
        set_pyth(&mut env.svm, USDC_FEED, 80_000_000, -8, now);
        let off = env.venue_price(&t);
        let expected = pegged.value as f64 * 0.8;
        assert!((off.value as f64 - expected).abs() < 1e3, "side {side}: {} against {expected}", off.value);
        assert!(off.borrow_value <= off.value);
        set_pyth(&mut env.svm, USDC_FEED, USDC_PRICE, -8, now);
    }
}
