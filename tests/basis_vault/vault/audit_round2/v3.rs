//! Round-2 audit finding tests (2026-11-16), `vanna_hedging_vault` @ 71ccf71, verifier V3.
//! Each test asserts what a correct program must do, so it fails while its finding is open.
//! Run: `cargo test -p vanna_hedging_vault --test audit_round2_v3 -- --nocapture`.
#![allow(clippy::result_large_err, dead_code, unused_imports)]

#[path = "../env.rs"]
mod env;

use anchor_lang::prelude::Clock;
use env::*;
use phoenix_rise_ix::market_order::{create_place_market_order_ix, MarketOrderParams};
use phoenix_rise_ix::types::Side;
use phoenix_rise_litesvm_test::parse_pubkey;
use vanna_hedging_vault::state::{Deposited, Withdrawn};
use vanna_hedging_vault::swap::{deposit_swap_amount, Sell};

// ------------------------------------------------------------------ helpers

/// Phoenix's funding accumulator for a market, read from the perp asset map
/// (`phoenix-rise-accounts` `PerpAssetMetadataLayout`: the accumulator sits 1,280 bytes into
/// the 1,568-byte layout, which follows a 16-byte slot header).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Funding {
    acc: i128,
    last_diff: i128,
    cumulative: i64,
    start_interval: u64,
    last_update: u64,
    interval: u64,
    period: u64,
    max_rate: i64,
}

fn funding(env: &Env, asset: Asset) -> Funding {
    let data = env.ctx.account_data(&env.perp_asset_map);
    let slots = u32::from_le_bytes(data[32..36].try_into().unwrap()) as usize;
    let id = env.vault(asset).asset_id;
    let at = (0..slots)
        .map(|slot| 48 + slot * 1_584)
        .find(|at| {
            let low = u16::from_le_bytes(data[at + 960..at + 962].try_into().unwrap()) as u32;
            let high = u16::from_le_bytes(data[at + 964..at + 966].try_into().unwrap()) as u32;
            low | high << 16 == id
        })
        .expect("market in the perp asset map");
    let f = at + 16 + 1_280;
    let i128_at = |o: usize| i128::from_le_bytes(data[f + o..f + o + 16].try_into().unwrap());
    let i64_at = |o: usize| i64::from_le_bytes(data[f + o..f + o + 8].try_into().unwrap());
    let u64_at = |o: usize| u64::from_le_bytes(data[f + o..f + o + 8].try_into().unwrap());
    Funding {
        acc: i128_at(0),
        last_diff: i128_at(16),
        cumulative: i64_at(32),
        start_interval: u64_at(40),
        last_update: u64_at(48),
        interval: u64_at(56),
        period: u64_at(64),
        max_rate: i64_at(72),
    }
}

fn now(env: &Env) -> i64 {
    env.ctx.svm.get_sysvar::<Clock>().unix_timestamp
}

/// Moves only the clock: no oracle update, no requote (unlike `warp_hours`/`warp_slots`).
fn advance_clock(env: &mut Env, seconds: i64, slots: u64) {
    let mut clock: Clock = env.ctx.svm.get_sysvar();
    clock.unix_timestamp += seconds;
    clock.slot += slots;
    env.ctx.svm.set_sysvar(&clock);
}

/// A plain Phoenix taker order by the fixture's `taker0` on the asset's market (1% band), with
/// no requote afterwards (unlike `Env::outside_trade`).
fn taker_order(env: &mut Env, asset: Asset, sell: bool, lots: u64) {
    let taker = env.ctx.actor("taker0");
    let v = env.vault(asset).clone();
    let mark = env.view_asset(asset).mark_price_ticks;
    let limit = if sell { mark * 99 / 100 } else { mark * 101 / 100 };
    let params = MarketOrderParams::builder()
        .trader(parse_pubkey(&taker.pubkey).unwrap())
        .trader_account(parse_pubkey(&taker.trader_account).unwrap())
        .perp_asset_map(env.perp_asset_map)
        .orderbook(v.orderbook)
        .spline_collection(v.spline)
        .global_trader_index(env.gti.clone())
        .active_trader_buffer(env.atb.clone())
        .side(if sell { Side::Ask } else { Side::Bid })
        .price_in_ticks(limit)
        .num_base_lots(lots)
        .min_base_lots_to_fill(lots)
        .build()
        .unwrap();
    let ix = create_place_market_order_ix(params).unwrap().into();
    env.ctx
        .send_instructions(vec![ix], &taker.seed, "taker order");
}

type TxResult = Result<litesvm::types::TransactionMetadata, Vec<String>>;

fn expect(result: TxResult) -> litesvm::types::TransactionMetadata {
    result.unwrap_or_else(|logs| panic!("{}", logs.join("\n")))
}

/// One line about how a transaction ended: its program error, or "ok".
fn outcome(result: &TxResult) -> String {
    match result {
        Ok(meta) => match events::<Deposited>(meta).first() {
            Some(d) => format!(
                "went through (value ${:.2}, nav_before ${:.2}, position {} lots)",
                usd(d.value_usd),
                usd(d.nav_before_usd),
                d.position_lots
            ),
            None => "went through".to_string(),
        },
        Err(logs) => logs
            .iter()
            .find(|l| l.contains("Error Code"))
            .or_else(|| logs.iter().rev().find(|l| l.contains("failed")))
            .map(|l| format!("refused: {}", l.trim()))
            .unwrap_or_else(|| "failed".to_string()),
    }
}

fn push_oracle(env: &mut Env, asset: Asset, perp: f64, spot: f64) {
    env.ctx
        .update_oracle_prices(&[phoenix_rise_litesvm_test::FixtureOraclePriceUpdate::new(
            asset.symbol(),
            Some(phoenix_rise_litesvm_test::FixturePrice::from_usd(perp)),
            phoenix_rise_litesvm_test::FixturePrice::from_usd(spot),
        )]);
}

/// Sets the clock's unix time and moves its slot forward by `extra_slots`; nothing else.
fn set_time(env: &mut Env, unix: i64, extra_slots: u64) {
    let mut clock: Clock = env.ctx.svm.get_sysvar();
    clock.unix_timestamp = unix;
    clock.slot += extra_slots;
    env.ctx.svm.set_sysvar(&clock);
}

// ------------------------------------------------------------------ B-02

/// B-02: Phoenix funding reaches NAV in hourly steps (`cumulative_funding_rate`). If the vault's
/// own Phoenix calls rolled a pending interval, a 1-lot deposit or withdrawal landed right after
/// the hour would be credited the whole vault's step (`value = nav_after - nav_before`).
///
/// The test crosses the hour with the clock only (the oracle crank's last update 2 s before
/// it), then on the SOL vault (native SOL collateral) and the ETH vault (USDC through Ember):
/// a plain taker order by another trader, a maker requote, a deposit of a lot or two and a
/// one-lot withdrawal; only then the crank's next oracle update. A correct vault credits each
/// depositor at most what they paid in and pays each leaver at most their pro-rata share.
#[test]
fn b02_the_hourly_funding_step_is_not_taken_by_a_deposit_or_withdrawal_at_the_hour() {
    // (asset, perp, spot, holder's deposit, small deposit, small withdrawal in USD)
    let cases = [
        (Asset::Sol, 151.5, 150.0, 15_000 * USDC, 3 * USDC, 1.5),
        (Asset::Eth, 3_535.0, 3_500.0, 70_000 * USDC, 10 * USDC, 7.0),
    ];
    let mut env = Env::new();
    for name in ["alice", "bob", "carol"] {
        env.add_user(name, 10 * SOL);
    }
    for (asset, perp, spot, big, _, _) in cases {
        expect(env.deposit(asset, "alice", big));
        expect(env.deposit(asset, "bob", 30 * USDC));
        // Longs pay shorts: perp 1% over spot.
        env.set_perp_premium(asset, perp, spot);
    }
    // Phoenix's intervals are hour-aligned: roll the one the fixture started at setup.
    let f = funding(&env, Asset::Sol);
    set_time(&mut env, (f.start_interval + f.interval) as i64 + 1, 10);
    for (asset, perp, spot, ..) in cases {
        push_oracle(&mut env, asset, perp, spot);
    }
    let f = funding(&env, Asset::Sol);
    let boundary = (f.start_interval + f.interval) as i64;
    // The crank's last update before the hour, 2 s before it.
    set_time(&mut env, boundary - 2, 10);
    for (asset, perp, spot, ..) in cases {
        push_oracle(&mut env, asset, perp, spot);
    }
    let pending: Vec<Funding> = cases.iter().map(|c| funding(&env, c.0)).collect();
    eprintln!(
        "Phoenix funding: interval {} s, period {} s, max {} quote lots/base lot/interval",
        pending[0].interval, pending[0].period, pending[0].max_rate
    );
    // Only the clock crosses the hour (3 slots later): no oracle update.
    set_time(&mut env, boundary + 1, 3);

    let mut failures = vec![];
    let mut steps = vec![];
    for (i, (asset, perp, spot, _, small, out_usd)) in cases.into_iter().enumerate() {
        let sym = asset.symbol();
        let pend = pending[i];
        let rolled = |f: Funding| f.cumulative != pend.cumulative || f.start_interval != pend.start_interval;
        env.print(asset, "hour+1s, clock only");
        // 1. A plain Phoenix taker order by someone else, both ways; 2. a maker requote.
        taker_order(&mut env, asset, false, 1);
        let taker_buy = funding(&env, asset);
        taker_order(&mut env, asset, true, 1);
        let taker_sell = funding(&env, asset);
        env.quote(asset, perp);
        let requote = funding(&env, asset);
        // 3. carol's small deposit.
        let meta = expect(env.deposit(asset, "carol", small));
        let d = &events::<Deposited>(&meta)[0];
        let (value, nav_before) = (d.value_usd, d.nav_before_usd);
        let deposit = funding(&env, asset);
        // 4. bob's one-lot withdrawal.
        let before_w = env.view(asset);
        let shares = (out_usd / before_w.share_price() * USDC as f64) as u64;
        let meta = expect(env.withdraw(asset, "bob", shares));
        let w = &events::<Withdrawn>(&meta)[0];
        let pro_rata = before_w.nav_usd * shares as f64 / before_w.supply as f64;
        let (payout, sold, usdc_out) = (usd(w.payout_usd), w.asset_sold, usd(w.usdc_out));
        let withdrawal = funding(&env, asset);
        let pre = env.print(asset, "after taker, requote, deposit, withdrawal");
        // 5. The crank's first update after the hour.
        push_oracle(&mut env, asset, perp, spot);
        let crank = funding(&env, asset);
        let post = env.print(asset, "after the crank's first update");
        let step = post.funding_usd - pre.funding_usd;
        steps.push(step);
        eprintln!(
            "[{sym}] cumulative rate {} at hour-2s; rolled by: taker buy {}, taker sell {}, maker requote {}, carol's deposit {}, bob's withdrawal {}, the oracle crank {} (-> {})",
            pend.cumulative,
            rolled(taker_buy),
            rolled(taker_sell),
            rolled(requote),
            rolled(deposit),
            rolled(withdrawal),
            rolled(crank),
            crank.cumulative
        );
        eprintln!(
            "[{sym}] the hour's step: ${step:.4} vault-wide on a {}-lot short; carol paid ${:.6}, credited ${:.6} (nav_before ${:.2}); bob pro-rata ${pro_rata:.6}, paid ${payout:.6} (sold {} units, USDC leg ${usdc_out:.6})",
            -pre.position_lots,
            usd(small),
            usd(value),
            usd(nav_before),
            sold
        );
        if step <= 1.0 {
            failures.push(format!("[{sym}] setup: the hour's funding step must be real (${step:.4})"));
        }
        if value > small {
            failures.push(format!(
                "[{sym}] B-02: a ${:.2} deposit at the hour was credited ${:.6}: it took part of the vault's ${step:.4} funding step",
                usd(small),
                usd(value)
            ));
        }
        if payout > pro_rata + 0.01 {
            failures.push(format!(
                "[{sym}] B-02: a leaver at the hour was paid ${payout:.6} for a pro-rata ${pro_rata:.6} (step ${step:.4})"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

// ------------------------------------------------------------------ B-09

/// What one run of the B-09 setup observed.
#[derive(Debug, Clone, Copy)]
struct B09 {
    mark_before: f64,
    mark_after: f64,
    short_before: i64,
    short_after: i64,
    /// Deposit: value credited; withdrawal: payout less the pro-rata share of NAV before.
    measured: f64,
}

/// ETH vault: alice deposits $70,000 (and dan $70,000 when `withdraw`), `donate` ETH is sent
/// to the vault unhedged (an imbalance E), the maker requotes around `book` (the oracle mark
/// stays at $3,500). Then carol deposits $1,000, or alice withdraws half her shares.
fn b09_run(donate: u64, book: f64, withdraw: bool, slots: u64) -> B09 {
    let mut env = Env::new();
    let alice = env.add_user("alice", 10 * SOL);
    let ann = env.add_user("ann", 10 * SOL);
    env.add_user("carol", 10 * SOL);
    env.add_user("dan", 10 * SOL);
    expect(env.deposit(Asset::Eth, "alice", 70_000 * USDC));
    if withdraw {
        expect(env.deposit(Asset::Eth, "dan", 70_000 * USDC));
    }
    if donate > 0 {
        env.mint_asset(Asset::Eth, ann, donate);
        env.donate_asset(Asset::Eth, "ann", donate);
    }
    env.quote(Asset::Eth, book);
    // Slots pass with no oracle update (Phoenix's book EMA steps per slot).
    if slots > 0 {
        advance_clock(&mut env, (slots * 2 / 5) as i64, slots);
    }
    let before = env.print(Asset::Eth, &format!("E={} ETH, book ${book}", donate as f64 / ETH as f64));
    let measured = if withdraw {
        let shares = env.shares(Asset::Eth, alice) / 2;
        let meta = expect(env.withdraw(Asset::Eth, "alice", shares));
        let w = &events::<Withdrawn>(&meta)[0];
        usd(w.payout_usd) - before.nav_usd * shares as f64 / before.supply as f64
    } else {
        let meta = expect(env.deposit(Asset::Eth, "carol", 1_000 * USDC));
        usd(events::<Deposited>(&meta)[0].value_usd)
    };
    let after = env.print(Asset::Eth, if withdraw { "alice withdraws half" } else { "carol deposits $1,000" });
    B09 {
        mark_before: before.mark_usd,
        mark_after: after.mark_usd,
        short_before: before.position_lots,
        short_after: after.position_lots,
        measured,
    }
}

/// B-09: a deposit re-hedges the whole vault, so an imbalance E it did not create (a donation
/// here; an ADL or a partial liquidation on mainnet) is traded inside the
/// depositor's NAV window, and the depositor alone pays or gains E·(fill − mark). A correct
/// vault credits a $1,000 deposit the same with or without E.
#[test]
fn b09_a_deposit_does_not_pay_or_gain_for_an_imbalance_it_did_not_create() {
    let e = 5 * ETH;
    let mut lines = vec![];
    let mut worst: f64 = 0.0;
    // Bids 0.6% under the oracle mark (the hedge sells E there), then 0.6% over it.
    for book in [3_479.0, 3_521.0] {
        let control = b09_run(0, book, false, 0);
        let donated = b09_run(e, book, false, 0);
        let delta = donated.measured - control.measured;
        let traded = (donated.short_before - donated.short_after) - (control.short_before - control.short_after);
        let line = format!(
            "book ${book}: credited ${:.4} without E, ${:.4} with E=5 ETH (delta ${delta:+.4}); extra lots the deposit sold {traded}; mark ${:.2} -> ${:.2}",
            control.measured, donated.measured, donated.mark_before, donated.mark_after
        );
        eprintln!("{line}");
        lines.push(line);
        if delta.abs() > worst.abs() {
            worst = delta;
        }
    }
    assert!(
        worst.abs() < 1.0,
        "B-09: a $1,000 deposit's value moved by ${worst:+.2} because of a 5 ETH imbalance it did not create:\n{}",
        lines.join("\n")
    );
}

/// B-09, the withdrawal side: with a residual R (unhedged donated ETH) in the vault, a leaver
/// whose own buy-back moves Phoenix's mark is paid R·Δmark in full, not their share of it. A
/// correct vault pays the same excess over pro-rata with or without R.
#[test]
fn b09_a_leaver_is_not_paid_the_residuals_revaluation_by_their_own_trade() {
    let r = 30 * ETH;
    let mut lines = vec![];
    let mut worst: f64 = 0.0;
    // Phoenix refuses a mark more than 25 slots past its oracle (the market's hard-stale limit in
    // the mainnet fixture: 30 slots fail every view), so 25 is the stalest mark a leaver can trade at.
    for (book, slots) in [(3_521.0, 0), (3_479.0, 0), (3_521.0, 2), (3_521.0, 25), (3_479.0, 25)] {
        let control = b09_run(0, book, true, slots);
        let residual = b09_run(r, book, true, slots);
        let delta = residual.measured - control.measured;
        let line = format!(
            "book ${book}, {slots} slots since the oracle: payout over pro-rata ${:+.4} without R, ${:+.4} with R=30 ETH (delta ${delta:+.4}); mark ${:.4} -> ${:.4} (R x dmark = ${:+.4})",
            control.measured,
            residual.measured,
            residual.mark_before,
            residual.mark_after,
            30.0 * (residual.mark_after - residual.mark_before)
        );
        eprintln!("{line}");
        lines.push(line);
        // Fixed: the re-mark of the residual belongs to every holder. The leaver (a quarter of
        // the supply) may keep at most their quarter of it, never the whole move.
        let fair_share = 0.25 * (30.0 * (residual.mark_after - residual.mark_before)).max(0.0);
        let excess = delta - fair_share;
        if excess > worst {
            worst = excess;
        }
    }
    assert!(
        worst < 1.0,
        "B-09 (withdrawal): a leaver was paid ${worst:+.2} of a 30 ETH residual's re-mark beyond their quarter:\n{}",
        lines.join("\n")
    );
}

// ------------------------------------------------------------------ B-18

/// B-18: `close_part` rounds the short to close to the nearest lot, so a SOL withdrawal whose
/// SOL is under half a lot (0.005 SOL) closes no short while its SOL still leaves. A correct
/// vault keeps the short within a lot of the SOL it holds however the exits are split.
#[test]
fn b18_split_sol_withdrawals_shrink_the_short_with_the_sol_that_left() {
    let mut env = Env::new();
    env.add_user("alice", 10 * SOL);
    expect(env.deposit(Asset::Sol, "alice", 15_000 * USDC));
    let start = env.print(Asset::Sol, "alice deposits $15,000");
    let pieces = 20;
    let mut sold = 0u64;
    for _ in 0..pieces {
        let v = env.view(Asset::Sol);
        // Shares worth 0.0049 SOL: just under half a 0.01-SOL lot.
        let shares = (0.0049 * v.mark_usd / v.nav_usd * v.supply as f64) as u64;
        // Fixed: an exit too small to close a lot takes no SOL; with no USDC to pay it from
        // either, it is refused rather than leaving the vault over-short.
        match env.withdraw(Asset::Sol, "alice", shares) {
            Ok(meta) => sold += events::<Withdrawn>(&meta)[0].asset_sold,
            Err(logs) => assert!(
                logs.join("\n").contains("NothingToWithdraw"),
                "refused only because nothing can leave: {}",
                logs.join("\n")
            ),
        }
    }
    let end = env.print(Asset::Sol, &format!("after {pieces} withdrawals of ~0.0049 SOL"));
    let needed = ((end.asset_units + 5_000_000) / 10_000_000) as i64;
    let short = -end.position_lots;
    eprintln!(
        "SOL held {:.4} -> {:.4} (sold {:.4} through the withdrawals); short {} -> {} lots; hedging the SOL held needs {} lots",
        start.asset_units as f64 / SOL as f64,
        end.asset_units as f64 / SOL as f64,
        sold as f64 / SOL as f64,
        -start.position_lots,
        short,
        needed
    );
    assert!(
        (short - needed).abs() <= 1,
        "B-18: after {pieces} withdrawals of under half a lot each ({:.4} SOL left), the short is {short} lots but the SOL held needs {needed} (over-short by {} lots)",
        sold as f64 / SOL as f64,
        short - needed
    );
}
