//! Everything a margin does at Phoenix, start to end, with every balance printed at each step. Run with
//! `cargo test --release --test phoenix walkthrough -- --nocapture --test-threads 1` to read it.
//!
//! - `walkthrough_1_owner_round_trip`: deposit, borrow, wrap, fund, trade, a profit, close, withdraw, repay, home.
//! - `walkthrough_2_liquidation`: the same margin levered up, the market falls through the 1.1 line, and one
//!   transaction closes every position, withdraws the collateral, repays the pool and seizes the rest.
//! - `walkthrough_3_rescue`: a margin that already owes more than it holds, against a book 2% under the index.
use crate::common::*;
use crate::env::*;
use anchor_lang::prelude::Pubkey;
use solana_signer::Signer;
use vanna_credit_layer::errors::VannaError;
use vanna_credit_layer::events::{Liquidated, VenueLiquidated};

const DEBT: u64 = 2_000;
const OWN: u64 = 1_600;
const POSITIONS: [(&str, f64); 3] = [("BTC", 2_000.0), ("ETH", 2_000.0), ("SOL", 1_000.0)];

fn dollars(value: u128) -> f64 {
    value as f64 / 1e9
}

fn tokens(amount: u64) -> f64 {
    amount as f64 / UNIT as f64
}

fn wad(value: u128) -> f64 {
    value as f64 / 1e18
}

/// The margin's USDC debt, with the pool's interest brought up to now.
fn debt(env: &mut Env, t: &Trader) -> f64 {
    if fetch_margin(&env.svm, &t.user.pubkey()).debt_count == 0 {
        return 0.0;
    }
    let admin = env.admin.insecure_clone();
    send(&mut env.svm, &admin, &[ix_public_refresh_reserve(&env.usdc)], &[]).unwrap();
    let reserve = fetch_reserve(&env.svm, &env.usdc);
    let shares = fetch_debt_position(&env.svm, &t.margin, &env.usdc).borrow_shares;
    shares as f64 * reserve.total_borrow_assets as f64 / reserve.total_borrow_shares as f64 / UNIT as f64
}

fn wallet(env: &Env, owner: &Pubkey, mint: &Pubkey) -> f64 {
    tokens(token_balance_or_zero(&env.svm, &get_associated_token_address(owner, mint)))
}

fn lines(env: &Env) -> (f64, f64) {
    let config = fetch_protocol_config(&env.svm);
    (wad(config.health_line_wad()), wad(config.borrow_line_wad()))
}

fn error_name(result: &litesvm::types::TransactionResult) -> String {
    let failure = format!("{:?}", result.as_ref().expect_err("refused").err);
    let code = failure.split("Custom(").nth(1).and_then(|s| s.split(')').next()).and_then(|s| s.parse::<u32>().ok());
    match code {
        Some(code) if code >= anchor_lang::error::ERROR_CODE_OFFSET => {
            let names = [
                (VannaError::PositionHealthy as u32, "PositionHealthy"),
                (VannaError::HealthFactorTooLow as u32, "HealthFactorTooLow"),
                (VannaError::VenueLeverageTooHigh as u32, "VenueLeverageTooHigh"),
                (VannaError::VenueCloseOutsideBand as u32, "VenueCloseOutsideBand"),
                (VannaError::VenuePositionsOpen as u32, "VenuePositionsOpen"),
            ];
            names
                .iter()
                .find(|(e, _)| anchor_lang::error::ERROR_CODE_OFFSET + *e == code)
                .map_or(format!("custom error {code}"), |(_, name)| format!("{name} ({code})"))
        }
        _ => failure,
    }
}

/// Prints the margin as every valuation sees it and returns its health (0 without debt).
fn report(env: &mut Env, t: &Trader, step: &str) -> f64 {
    let debt = debt(env, t);
    let (health_line, borrow_line) = lines(env);
    let usdc = tokens(env.vault(t, &env.usdc));
    let phusd = tokens(env.vault(t, &env.phusd));
    let active = env.venue_active(t);
    println!("\n── {step}");
    println!("   margin vault      {usdc:>11.2} USDC   {phusd:>11.2} PHUSD");
    let mut venue = (0.0, 0.0);
    {
        let phoenix = env.phoenix(t);
        println!(
            "   Phoenix cash      {:>11.2} PHUSD (deposits, realized P&L and fees)",
            phoenix.collateral as f64 / 1e6
        );
        for m in env.held_markets(t) {
            let base = env.base_lots(t, m.symbol);
            let per_thousand = env.lots(m.symbol, 1_000.0) as f64;
            let side = if base > 0 { "long " } else { "short" };
            println!(
                "   {:<5} {side}       {:>11} lots  ≈ ${:>9.2}  at index ${:.2}",
                m.symbol,
                base,
                base.unsigned_abs() as f64 / per_thousand * 1_000.0,
                m.usd
            );
        }
        if active {
            let price = env.venue_price(t);
            println!(
                "   oracle            value ${:.2} | borrow value ${:.2} | notional ${:.2} | initial margin ${:.2} | {} open",
                dollars(price.value),
                dollars(price.borrow_value),
                dollars(price.notional),
                dollars(price.initial_margin),
                price.positions
            );
            venue = (dollars(price.value), dollars(price.borrow_value));
        }
    }
    let collateral = usdc + phusd + venue.0;
    let borrow_collateral = usdc + phusd + venue.1;
    println!("   collateral        ${collateral:.2}   debt ${debt:.4} USDC");
    if debt > 0.0 {
        let health = collateral / debt;
        println!(
            "   health            {health:.4}  ({}, liquidatable at or under {health_line:.2})",
            if health <= health_line { "LIQUIDATABLE" } else { "safe" }
        );
        println!("   borrow health     {:.4}  (a new borrow needs {borrow_line:.2})", borrow_collateral / debt);
        health
    } else {
        0.0
    }
}

/// A margin with its own 1,600 USDC and a 2,000 USDC loan, all of it at Phoenix, long $5,000 in BTC, ETH and SOL.
fn open_levered(env: &mut Env) -> Trader {
    let (health_line, borrow_line) = lines(env);
    println!("\n══ Setup: Vanna (core, oracle, validator) and Phoenix (fixture) on LiteSVM");
    println!("   liquidation line {health_line:.2}, borrow line {borrow_line:.2}");
    for m in env.allowed() {
        let config = m.config().unwrap();
        println!("   {:<5} index ${:>9.2}   leverage cap {}x", m.symbol, m.usd, config.max_leverage_bps / 10_000);
    }

    let t = env.trader(OWN * UNIT);
    report(env, &t, &format!("1. The owner opens a margin and deposits {OWN} USDC"));

    env.borrow(&t, DEBT * UNIT).unwrap_or_else(|e| panic!("borrow: {:#?}", e.meta.logs));
    report(env, &t, &format!("2. The margin borrows {DEBT} USDC from the pool"));

    let all = (OWN + DEBT) * UNIT;
    env.fund(&t, all).unwrap_or_else(|e| panic!("fund: {:#?}", e.meta.logs));
    report(env, &t, "3. Ember wraps 3,600 USDC into PHUSD and the margin deposits it at Phoenix (one transaction)");

    let lots = env.lots("BTC", 20_000.0);
    let refused = env.trade(&t, "BTC", LONG, lots, false);
    println!("\n── 4. A $20,000 BTC long (5.6x) is refused: {}", error_name(&refused));

    for (n, (symbol, usd)) in POSITIONS.iter().enumerate() {
        let lots = env.lots(symbol, *usd);
        env.trade(&t, symbol, LONG, lots, false).unwrap_or_else(|e| panic!("open {symbol}: {:#?}", e.meta.logs));
        report(env, &t, &format!("5.{} Long ${usd} of {symbol}", n + 1));
    }

    let more = env.borrow(&t, 500 * UNIT);
    println!("\n── 6. Borrowing 500 USDC more is refused (the borrow line counts each position's initial margin as spent): {}", error_name(&more));
    env.cool_down();
    t
}

#[test]
fn walkthrough_1_owner_round_trip() {
    let mut env = setup();
    let t = open_levered(&mut env);
    let user = t.user.pubkey();

    for (symbol, _) in POSITIONS {
        let usd = env.market(symbol).usd * 1.05;
        env.move_market(symbol, usd);
    }
    report(&mut env, &t, "7. Every market rises 5%");

    for (symbol, _) in POSITIONS {
        env.close(&t, symbol).unwrap_or_else(|e| panic!("close {symbol}: {:#?}", e.meta.logs));
    }
    report(&mut env, &t, "8. The owner closes all three (reduce-only)");

    env.withdraw_all(&t).unwrap_or_else(|e| panic!("withdraw: {:#?}", e.meta.logs));
    report(&mut env, &t, "9. The owner withdraws all PHUSD from Phoenix and Ember unwraps it into USDC");
    assert!(!env.venue_active(&t));

    let repay = ix_user_repay_from_margin(&user, &t.margin, &env.usdc, u64::MAX, true);
    let owner = t.user.insecure_clone();
    send_v0(&mut env.svm, &owner, &[compute_budget(), repay]).0.unwrap_or_else(|e| panic!("repay: {:#?}", e.meta.logs));
    report(&mut env, &t, "10. The margin repays the loan with interest from its own USDC");
    assert_eq!(fetch_margin(&env.svm, &user).debt_count, 0);

    let left = env.vault(&t, &env.usdc);
    env.withdraw_collateral(&t, left).unwrap_or_else(|e| panic!("withdraw collateral: {:#?}", e.meta.logs));
    let home = wallet(&env, &user, &env.usdc);
    report(&mut env, &t, "11. The owner takes every USDC home");
    println!("\n══ Owner: put in {OWN}.00 USDC, took home {home:.2} USDC: {:+.2}", home - OWN as f64);
    assert!(home > OWN as f64);
}

#[test]
fn walkthrough_2_liquidation() {
    let mut env = setup();
    let t = open_levered(&mut env);
    let (health_line, _) = lines(&env);
    let liquidator = env.liquidator(5_000 * UNIT);
    let l = liquidator.pubkey();

    // The market falls 5% at a time, the last step landing at a health of 1.05: liquidatable and still solvent.
    let start: Vec<f64> = POSITIONS.iter().map(|(s, _)| env.market(s).usd).collect();
    let price = env.venue_price(&t);
    let target = (dollars(price.value) - 1.05 * debt(&mut env, &t)) / dollars(price.notional);
    let mut falls: Vec<f64> = (1..10).map(|k| k as f64 * 0.05).take_while(|fall| *fall < target - 0.01).collect();
    falls.push(target);
    for fall in falls {
        for (n, (symbol, _)) in POSITIONS.iter().enumerate() {
            env.move_market(symbol, start[n] * (1.0 - fall));
        }
        let health = report(&mut env, &t, &format!("7. Every market falls {:.1}% from where it opened", fall * 100.0));
        let calls = env.closes(&t);
        if health > health_line {
            let refused = env.liquidate_venue(&liquidator, &t, &calls);
            println!("   a liquidator tries: {}", error_name(&refused));
        }
    }

    println!("\n── 8. The liquidator builds its calls");
    let before = env.venue_price(&t);
    let closes = env.closes(&t);
    for m in env.held_markets(&t) {
        let base = env.base_lots(&t, m.symbol);
        println!(
            "   close {:<5} sell {} lots reduce-only, fill-or-kill, limit ${:.2} (index ${:.2} less {}%)",
            m.symbol,
            base.unsigned_abs(),
            m.usd * (1.0 - CLOSE_LIMIT_BPS / 10_000.0),
            m.usd,
            CLOSE_LIMIT_BPS / 100.0
        );
    }
    let left = env.collateral_after(&liquidator, &t, &closes);
    let cost = dollars(before.value) - tokens(left);
    let allowance = dollars(before.initial_margin) * 0.05;
    println!("   simulated: the closes leave {:.2} PHUSD at Phoenix", tokens(left));
    println!(
        "   what the closes cost against the index: ${cost:.2}; a solvent margin may give up 5% of its initial margin, ${allowance:.2}"
    );
    println!("   withdraw {:.2} PHUSD into the margin's vault", tokens(left));
    let mut calls = closes;
    calls.push(env.withdraw_call(&t, left));

    let debt_before = debt(&mut env, &t);
    let pool_before = fetch_reserve(&env.svm, &env.usdc);
    let usdc_before = wallet(&env, &l, &env.usdc);
    let meta = env.liquidate(&liquidator, &t, &calls).unwrap_or_else(|e| panic!("liquidate: {:#?}", e.meta.logs));
    let venue: VenueLiquidated = cpi_event(&meta);
    let closed: Liquidated = cpi_event(&meta);
    println!("\n── 9. One transaction: public_liquidate_venue (3 closes + withdrawal), then public_liquidate");
    println!("   compute units      {}", meta.compute_units_consumed);
    println!(
        "   VenueLiquidated    calls {} | positions closed {} | venue value ${:.2} -> ${:.2} | withdrawn {:.2} PHUSD | collateral ${:.2} vs debt ${:.2} | open at Phoenix: {}",
        venue.calls,
        venue.positions_closed,
        dollars(venue.venue_value_before),
        dollars(venue.venue_value_after),
        tokens(venue.collateral_withdrawn),
        dollars(venue.collateral_value),
        dollars(venue.debt_value),
        venue.venue_open
    );
    println!(
        "   Liquidated         collateral ${:.2} | debt ${:.2} | health {:.4} | tokens seized {} | debts repaid {}",
        dollars(closed.collateral_value),
        dollars(closed.debt_value),
        wad(closed.health_factor_wad),
        closed.tokens_seized,
        closed.debts_repaid
    );
    report(&mut env, &t, "10. The margin afterwards");
    let margin = fetch_margin(&env.svm, &t.user.pubkey());
    println!(
        "   debts {} | venue active {} | Phoenix positions {}",
        margin.debt_count,
        margin.venue_active,
        env.open_positions(&t)
    );

    let paid = usdc_before - wallet(&env, &l, &env.usdc);
    let seized = wallet(&env, &l, &env.phusd);
    let pool_after = fetch_reserve(&env.svm, &env.usdc);
    println!("\n══ Who ends where");
    println!(
        "   pool        lent {DEBT}.00, repaid {paid:.4} (debt was {debt_before:.4}); borrowed out {:.2} -> {:.2}",
        tokens(pool_before.total_borrow_assets),
        tokens(pool_after.total_borrow_assets)
    );
    println!("   liquidator  paid {paid:.2} USDC, took {seized:.2} PHUSD: {:+.2}", seized - paid);
    println!("   owner       put in {OWN}.00 USDC, left with 0 (the close-out seizes every token for the repayment)");
    assert_eq!(margin.debt_count, 0);
    assert!(!margin.venue_active);
    assert_eq!(env.open_positions(&t), 0);
    assert!(seized > paid, "a solvent margin pays its liquidator");
}

#[test]
fn walkthrough_3_rescue() {
    let mut env = setup();
    let t = open_levered(&mut env);
    let liquidator = env.liquidator(5_000 * UNIT);
    let l = liquidator.pubkey();

    let price = env.venue_price(&t);
    let debt_now = debt(&mut env, &t);
    let fall = (dollars(price.value) - 0.9 * debt_now) / dollars(price.notional);
    for (symbol, _) in POSITIONS {
        let usd = env.market(symbol).usd * (1.0 - fall);
        env.move_market(symbol, usd);
    }
    report(
        &mut env,
        &t,
        &format!("7. Every market falls {:.1}% in one move: the margin owes more than it holds", fall * 100.0),
    );
    for (symbol, _) in POSITIONS {
        env.shift_book(symbol, 0.98);
    }
    println!("\n── 8. Phoenix's book sits 2% under the index (the index stays)");

    let before = env.venue_price(&t);
    let closes = env.closes(&t);
    let left = env.collateral_after(&liquidator, &t, &closes);
    let cost = dollars(before.value) - tokens(left);
    println!(
        "   closes cost ${cost:.2}; a solvent margin's allowance would be ${:.2} (5% of initial margin), a rescue's is ${:.2} (3% of notional)",
        dollars(before.initial_margin) * 0.05,
        dollars(before.notional) * 0.03
    );
    let mut calls = closes;
    calls.push(env.withdraw_call(&t, left));
    let usdc_before = wallet(&env, &l, &env.usdc);
    let meta = env.liquidate(&liquidator, &t, &calls).unwrap_or_else(|e| panic!("rescue: {:#?}", e.meta.logs));
    let venue: VenueLiquidated = cpi_event(&meta);
    println!(
        "\n── 9. Rescued in one transaction: {} positions closed, {:.2} PHUSD withdrawn, collateral ${:.2} vs debt ${:.2}, {} compute units",
        venue.positions_closed,
        tokens(venue.collateral_withdrawn),
        dollars(venue.collateral_value),
        dollars(venue.debt_value),
        meta.compute_units_consumed
    );
    report(&mut env, &t, "10. The margin afterwards");
    let paid = usdc_before - wallet(&env, &l, &env.usdc);
    let seized = wallet(&env, &l, &env.phusd);
    println!(
        "\n══ The pool is repaid in full ({paid:.4} USDC); the liquidator takes {seized:.2} PHUSD for it: {:+.2}",
        seized - paid
    );
    assert_eq!(fetch_margin(&env.svm, &t.user.pubkey()).debt_count, 0);
    assert!(venue.collateral_value < venue.debt_value);
    assert_eq!(env.open_positions(&t), 0);
}
