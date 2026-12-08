//! What a margin may open at Phoenix: only the five markets `MARKETS` lists, at most five futures positions at once,
//! within each market's leverage cap (5x for SOL, ETH and BTC, 3x for NVDA and TSLA), and nothing new while the
//! integration is switched off. Closing is always allowed.
use crate::common::*;
use crate::env::*;
use crate::exchange::PHOENIX;
use solana_signer::Signer as _;
use vanna_credit_layer::errors::VannaError;
use vanna_validator::ValidatorError;

const FIVE: [&str; 5] = ["BTC", "ETH", "SOL", "NVDA", "TSLA"];

#[test]
fn five_futures_positions_at_most() {
    let mut env = setup();
    let t = env.trader(10_000 * UNIT);
    env.fund(&t, 6_000 * UNIT).unwrap();
    for (n, symbol) in FIVE.into_iter().enumerate() {
        let lots = env.lots(symbol, 500.0);
        let side = if n % 2 == 0 { LONG } else { SHORT };
        env.trade(&t, symbol, side, lots, false).unwrap_or_else(|e| panic!("open {symbol}: {:#?}", e.meta.logs));
    }
    assert_eq!(env.open_positions(&t), 5);
    assert_eq!(env.venue_price(&t).positions, 5);

    // A sixth market is not one a margin may trade, long or short: the validator refuses it.
    let lots = env.lots("META", 500.0);
    assert_custom_error(env.trade(&t, "META", LONG, lots, false), validator_error(ValidatorError::MarketNotAllowed));
    assert_custom_error(env.trade(&t, "META", SHORT, lots, false), validator_error(ValidatorError::MarketNotAllowed));

    // Adding to an open position is not a new one.
    let lots = env.lots("BTC", 200.0);
    env.trade(&t, "BTC", LONG, lots, false).unwrap_or_else(|e| panic!("add to BTC: {:#?}", e.meta.logs));
    assert_eq!(env.open_positions(&t), 5);

    // Once one closes, it may open again.
    env.close(&t, "SOL").unwrap_or_else(|e| panic!("close SOL: {:#?}", e.meta.logs));
    assert_eq!(env.open_positions(&t), 4);
    let lots = env.lots("SOL", 500.0);
    env.trade(&t, "SOL", SHORT, lots, false).unwrap_or_else(|e| panic!("open SOL: {:#?}", e.meta.logs));
    assert_eq!(env.open_positions(&t), 5);
    assert_eq!(env.venue_price(&t).positions, 5);
}

#[test]
fn flipping_a_position_keeps_the_count() {
    let mut env = setup();
    let t = env.trader(10_000 * UNIT);
    env.fund(&t, 6_000 * UNIT).unwrap();
    for symbol in FIVE {
        let lots = env.lots(symbol, 400.0);
        env.trade(&t, symbol, LONG, lots, false).unwrap_or_else(|e| panic!("open {symbol}: {:#?}", e.meta.logs));
    }
    // Selling through a long into a short: still five open.
    let lots = env.base_lots(&t, "ETH").unsigned_abs() * 2;
    env.trade(&t, "ETH", SHORT, lots, false).unwrap_or_else(|e| panic!("flip ETH: {:#?}", e.meta.logs));
    assert!(env.base_lots(&t, "ETH") < 0);
    assert_eq!(env.open_positions(&t), 5);
}

#[test]
fn leverage_is_capped_per_market() {
    let mut env = setup();
    // BTC at 5x: $1,000 at Phoenix carries at most $5,000 (a little less, for the spread and fee the fill costs).
    let t = env.trader(1_000 * UNIT);
    env.fund(&t, 1_000 * UNIT).unwrap();
    let lots = env.lots("BTC", 5_500.0);
    assert_vanna_error(env.trade(&t, "BTC", LONG, lots, false), VannaError::VenueLeverageTooHigh);
    let lots = env.lots("BTC", 4_500.0);
    env.trade(&t, "BTC", LONG, lots, false).unwrap_or_else(|e| panic!("open: {:#?}", e.meta.logs));
    let price = env.venue_price(&t);
    assert!(price.initial_margin > 890 * 1_000_000_000 && price.initial_margin < 910 * 1_000_000_000);

    // Every open position counts toward the next one: ETH has room for only what BTC leaves.
    let lots = env.lots("ETH", 1_000.0);
    assert_vanna_error(env.trade(&t, "ETH", LONG, lots, false), VannaError::VenueLeverageTooHigh);

    // Reducing is always allowed, whatever the leverage.
    let lots = env.lots("BTC", 500.0);
    env.trade(&t, "BTC", SHORT, lots, true).unwrap_or_else(|e| panic!("reduce: {:#?}", e.meta.logs));

    // NVDA at 3x: $1,000 carries at most $3,000.
    let t = env.trader(1_000 * UNIT);
    env.fund(&t, 1_000 * UNIT).unwrap();
    let lots = env.lots("NVDA", 3_300.0);
    assert_vanna_error(env.trade(&t, "NVDA", SHORT, lots, false), VannaError::VenueLeverageTooHigh);
    let lots = env.lots("NVDA", 2_700.0);
    env.trade(&t, "NVDA", SHORT, lots, false).unwrap_or_else(|e| panic!("open NVDA: {:#?}", e.meta.logs));
    assert_eq!(env.open_positions(&t), 1);
}

#[test]
fn a_switched_off_venue_only_unwinds() {
    let mut env = setup();
    let t = env.trader(5_000 * UNIT);
    env.fund(&t, 2_000 * UNIT).unwrap();
    let lots = env.lots("BTC", 1_000.0);
    env.trade(&t, "BTC", LONG, lots, false).unwrap();

    let admin = env.admin.insecure_clone();
    send(&mut env.svm, &admin, &[ix_admin_set_integration_enabled(&admin.pubkey(), &PHOENIX, false)], &[]).unwrap();
    // Nothing new goes in, and no exposure is added.
    let deposit = env.ix_deposit(&t, 100 * UNIT);
    let wrap = env.ix_wrap(&t, 100 * UNIT, true);
    assert_vanna_error(env.run(&t, vec![wrap, deposit]), VannaError::IntegrationDisabled);
    assert_vanna_error(env.trade(&t, "BTC", LONG, lots, false), VannaError::VenueExposureIncreased);
    assert_vanna_error(env.trade(&t, "ETH", SHORT, env.lots("ETH", 300.0), false), VannaError::VenueExposureIncreased);

    // The owner can still get out: close, withdraw, unwrap.
    env.close(&t, "BTC").unwrap_or_else(|e| panic!("close: {:#?}", e.meta.logs));
    env.withdraw_all(&t).unwrap_or_else(|e| panic!("withdraw: {:#?}", e.meta.logs));
    assert!(!env.venue_active(&t));
}
