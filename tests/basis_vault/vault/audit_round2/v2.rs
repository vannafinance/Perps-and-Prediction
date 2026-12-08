//! Round-2 audit finding tests (2026-11-16), `vanna_hedging_vault` @ 71ccf71, verifier V2.
//! Each test asserts what a correct program must do, so it fails while its finding is open.
//! Run: `cargo test -p vanna_hedging_vault --test audit_round2_v2 -- --nocapture`.
//!
//! Claims: B-03 (admin lifts every keeper bound), B-05 (the rebalance hedge trades at
//! `slippage_bps`, hedge-only calls are not counted), B-12 (tumbling daily window), B-13 (a
//! lowered cap or a pause blocks hedge-only re-hedges). B-04 (keeper swaps while a stock market
//! traded after hours or a stock token's multiplier changed) left with the stock vaults.
#![allow(clippy::result_large_err, dead_code, unused_imports)]

#[path = "../env.rs"]
mod env;

use anchor_lang::prelude::{Clock, Pubkey};
use anchor_lang::solana_program::instruction::{AccountMeta, Instruction};
use anchor_lang::{InstructionData, ToAccountMetas};
use env::*;
use litesvm::types::TransactionMetadata;
use phoenix_rise_ix::cancel_orders::{create_cancel_all_ix, CancelAllParams};
use phoenix_rise_ix::limit_order::{create_place_limit_order_ix, LimitOrderParams};
use phoenix_rise_ix::types::Side;
use phoenix_rise_litesvm_test::parse_pubkey;
use vanna_hedging_vault::state::Rebalanced;
use vanna_hedging_vault::instructions::VaultParams;
use vanna_hedging_vault::phoenix::{
    EMBER_PROGRAM_ID, HAWKEYE_ID, PHOENIX_GLOBAL_CONFIG, PHOENIX_LOG_AUTHORITY,
    PHOENIX_PROGRAM_ID,
};

// ------------------------------------------------------------------ helpers (V2 only)

fn expect<T>(result: Result<T, Vec<String>>) -> T {
    result.unwrap_or_else(|logs| panic!("{}", logs.join("\n")))
}

/// The keeper limits the README and AUDIT H-02 state for launch: 20 bps band, $50,000 a day,
/// users' slippage 100 bps. Open-interest share is lifted because the fixture market has no
/// other open interest (irrelevant to the keeper bound).
fn launch_params(asset: Asset) -> VaultParams {
    VaultParams {
        max_oi_share_bps: 10_000,
        ..mainnet_params(asset)
    }
}

const LAUNCH_BAND_BPS: f64 = 20.0;
const LAUNCH_DAILY_CAP_USD: f64 = 50_000.0;

fn now(env: &Env) -> i64 {
    env.ctx.svm.get_sysvar::<Clock>().unix_timestamp
}

/// Sets the clock to exactly `ts` (slots advance at 2.5 per second) and refreshes every
/// oracle at the new time, as `warp_hours` does.
fn warp_to(env: &mut Env, ts: i64) {
    let mut clock: Clock = env.ctx.svm.get_sysvar();
    let dt = ts - clock.unix_timestamp;
    assert!(dt >= 0, "warp backwards");
    clock.unix_timestamp = ts;
    clock.slot += (dt as u64) * 5 / 2 + 1;
    env.ctx.svm.set_sysvar(&clock);
    env.warp_slots(0);
}

/// USD (6 dp) the program's `fair` gives `units` of the asset at the current mark.
fn fair_usdc(env: &mut Env, asset: Asset, units: u64) -> u64 {
    let price = env.mark_price(asset).value as u128;
    let scale = 10u128.pow(env.vault(asset).decimals as u32);
    (units as u128 * price / scale) as u64
}

/// The fixture maker cancels its orders and rests `lots` at exactly `bid_ticks` and
/// `ask_ticks`: a thin book (or the keeper's own resting orders after it swept the better
/// levels) while Phoenix's oracle mark stays where it is.
fn quote_at(env: &mut Env, asset: Asset, bid_ticks: u64, ask_ticks: u64, lots: u64) {
    let maker = env.ctx.actor("orderbookTrader");
    let market = env.ctx.market(asset.symbol());
    let trader = parse_pubkey(&maker.pubkey).unwrap();
    let trader_account = parse_pubkey(&maker.trader_account).unwrap();
    let orderbook = parse_pubkey(&market.orderbook).unwrap();
    let spline = parse_pubkey(&market.spline).unwrap();
    let cancel = CancelAllParams::builder()
        .trader(trader)
        .trader_account(trader_account)
        .perp_asset_map(env.perp_asset_map)
        .orderbook(orderbook)
        .spline_collection(spline)
        .global_trader_index(env.gti.clone())
        .active_trader_buffer(env.atb.clone())
        .build()
        .unwrap();
    let mut ixs: Vec<Instruction> = vec![create_cancel_all_ix(cancel).unwrap().into()];
    for (side, ticks) in [(Side::Bid, bid_ticks), (Side::Ask, ask_ticks)] {
        let params = LimitOrderParams::builder()
            .trader(trader)
            .trader_account(trader_account)
            .perp_asset_map(env.perp_asset_map)
            .orderbook(orderbook)
            .spline_collection(spline)
            .global_trader_index(env.gti.clone())
            .active_trader_buffer(env.atb.clone())
            .side(side)
            .price_in_ticks(ticks)
            .num_base_lots(lots)
            .build()
            .unwrap();
        ixs.push(create_place_limit_order_ix(params).unwrap().into());
    }
    env.ctx.send_instructions(ixs, &maker.seed, "maker quotes at given ticks");
}

/// `set_config` keeping admin, keeper and venue, setting `paused`.
fn set_config_ix(env: &Env, keeper: Pubkey, paused: bool) -> Instruction {
    Instruction {
        program_id: vanna_hedging_vault::ID,
        accounts: vanna_hedging_vault::accounts::AdminOnly {
            admin: env.admin,
            config: env.config,
        }
        .to_account_metas(None),
        data: vanna_hedging_vault::instruction::SetConfig {
            admin: env.admin,
            keeper,
            swap_program: JUPITER,
            paused,
        }
        .data(),
    }
}

/// The `rebalance` instruction `Env::rebalance_as` sends, built here so it can be bundled.
fn rebalance_ix(
    env: &Env,
    signer: Pubkey,
    asset: Asset,
    buy_asset: bool,
    asset_amount: u64,
    usdc_amount: u64,
) -> Instruction {
    let v = env.vault(asset).clone();
    let spot = v.vault_asset.is_some();
    let core = vanna_hedging_vault::accounts::VaultCore {
        config: env.config,
        basis_vault: v.basis_vault,
        authority: v.authority,
        share_mint: v.share_mint,
        usdc_mint: env.usdc_mint,
        phoenix_mint: env.phoenix_mint,
        vault_usdc: v.vault_usdc,
        vault_phoenix: v.vault_phoenix,
        vault_asset: v.vault_asset,
        asset_mint: v.asset_mint,
        asset_token_program: v.token_program,
        trader_account: v.trader,
        phoenix: vanna_hedging_vault::instructions::PhoenixProgramsAccounts {
            phoenix_program: PHOENIX_PROGRAM_ID,
            log_authority: PHOENIX_LOG_AUTHORITY,
            global_config: PHOENIX_GLOBAL_CONFIG,
            hawkeye_program: HAWKEYE_ID,
            ember_program: EMBER_PROGRAM_ID,
            ember_state: env.ember_state,
            ember_vault: env.ember_vault,
        },
        perp_asset_map: env.perp_asset_map,
        orderbook: v.orderbook,
        spline_collection: v.spline,
        withdraw_queue: env.withdraw_queue,
        global_vault: env.global_vault,
    };
    let mut ix = Instruction {
        program_id: vanna_hedging_vault::ID,
        accounts: vanna_hedging_vault::accounts::Rebalance {
            keeper: signer,
            core,
            keeper_asset: spot.then(|| Env::ata(&signer, &v.asset_mint)),
            keeper_usdc: anchor_spl::associated_token::get_associated_token_address(
                &signer,
                &env.usdc_mint,
            ),
            token_program: anchor_spl::token::ID,
            system_program: anchor_lang::system_program::ID,
        }
        .to_account_metas(None),
        data: vanna_hedging_vault::instruction::Rebalance {
            gti: env.gti.len() as u8,
            atb: env.atb.len() as u8,
            buy_asset,
            asset_amount,
            usdc_amount,
        }
        .data(),
    };
    ix.accounts.extend(
        env.gti
            .iter()
            .chain(&env.atb)
            .map(|k| AccountMeta::new(*k, false)),
    );
    ix
}

fn error_line(logs: &[String]) -> String {
    logs.iter()
        .find(|l| l.contains("Error Code") || l.contains("Error Message"))
        .or_else(|| logs.iter().rev().find(|l| l.contains("failed")))
        .cloned()
        .unwrap_or_default()
}

// ------------------------------------------------------------------ B-03

/// B-03: `update_vault` accepts band = slippage = 1,000 bps, an unlimited daily cap and
/// `margin_bps` 1, takes effect at once, and the admin passes `require_keeper`. A correct
/// program refuses such an update (ceilings, timelock) or still holds the vault's loss to the
/// documented bound: the launch band on the launch daily cap (about $100 a day) plus hedge fees.
#[test]
fn b03_admin_lifts_keeper_bounds_and_drains_through_rebalance() {
    let mut env = Env::new();
    env.update_vault(Asset::Eth, launch_params(Asset::Eth));
    env.setup_keeper_accounts();
    env.add_user("carol", 10 * SOL);
    // Two deposits: one may add at most $250,000 at launch.
    expect(env.deposit(Asset::Eth, "carol", 150_000 * USDC));
    expect(env.deposit(Asset::Eth, "carol", 150_000 * USDC));
    let start = env.print(Asset::Eth, "carol deposits $300,000 (launch keeper bound)");

    // The admin key, used as a keeper (require_keeper accepts the admin).
    let admin = env.admin;
    let admin_seed = env.admin_seed();
    env.create_ata(admin_seed, admin, ETH_MINT);
    env.create_ata(admin_seed, admin, USDC_MINT);
    env.mint_usdc(admin, 200_000 * USDC);
    let admin_usdc_0 = env.usdc(admin);

    let drain = VaultParams {
        max_position_usd: u64::MAX,
        max_asset_units: u64::MAX,
        max_oi_share_bps: 10_000,
        max_deposit_usd: 50_000_000 * USDC,
        slippage_bps: 1_000,
        keeper_band_bps: 1_000,
        max_rebalance_usd: u64::MAX / 4,
        margin_bps: 1,
        target_margin_bps: 2,
        deposits_open: true,
    };
    if let Err(logs) = env.try_update_vault(Asset::Eth, drain) {
        eprintln!("update_vault refused the drain parameters: {}", error_line(&logs));
        return; // what a correct program does
    }
    let bv = env.basis_vault(Asset::Eth);
    eprintln!(
        "update_vault accepted at once: band {} bps, slippage {} bps, max_rebalance ${:.0}, margin_bps {}",
        bv.keeper_band_bps,
        bv.slippage_bps,
        usd(bv.max_rebalance_usd),
        bv.margin_bps
    );

    let (trips, txs, traded_usd) = admin_round_trips(&mut env, admin_seed, "day 1");
    let end = env.print(Asset::Eth, "after the admin's round trips");
    let lost = start.nav_usd - end.nav_usd;
    let admin_gain = usd(env.usdc(admin)) - usd(admin_usdc_0)
        + env.token(admin, ETH_MINT) as f64 / ETH as f64 * end.mark_usd;
    // Documented: band x daily cap, plus the hedge trades' fees (allow 10 bps of the volume).
    let bound = LAUNCH_BAND_BPS / 1e4 * LAUNCH_DAILY_CAP_USD + 0.001 * traded_usd;
    eprintln!(
        "B-03: {trips} round trips ({txs} rebalance transactions, same day, no event): NAV ${:.0} -> ${:.0}, lost ${lost:.0} ({:.1}%); admin up ${admin_gain:.0}; documented bound ${bound:.0}",
        start.nav_usd,
        end.nav_usd,
        lost / start.nav_usd * 100.0
    );
    assert!(
        lost <= bound,
        "B-03: the admin raised band/slippage to 1,000 bps, max_rebalance to {:.0} and margin_bps to 1 in one update_vault, then drained ${lost:.0} of ${:.0} NAV ({:.1}%) in {txs} rebalance calls ({trips} round trips) at x0.9/x1.1 within one day; documented keeper bound is ~${bound:.0} (20 bps x $50,000 + fees)",
        usd(bv.max_rebalance_usd),
        start.nav_usd,
        lost / start.nav_usd * 100.0
    );
}

/// The admin's round trips on the ETH vault: sells all the vault's ETH to itself at -10%, then
/// sells ETH back to the vault at +10%, as much as it holds and Phoenix releases (halving on
/// refusal). Returns (round trips, rebalance transactions, USD traded at fair).
fn admin_round_trips(env: &mut Env, admin_seed: &str, day: &str) -> (u32, u32, f64) {
    let admin = env.admin;
    let mut traded_usd = 0.0;
    let mut trips = 0;
    let mut txs = 0;
    for trip in 1..=8 {
        // The order book refills between trips (the fixture maker re-quotes; on mainnet other
        // makers, or the admin itself, take the vault's hedges).
        env.quote(Asset::Eth, Asset::Eth.start_price());
        let before = env.view(Asset::Eth);
        let units = before.asset_units;
        let (mut sold, mut sell_usdc, mut fair) = (0, 0, 0);
        if units >= ETH / 100 {
            fair = fair_usdc(env, Asset::Eth, units);
            sell_usdc = (fair as u128 * 9_001 / 10_000) as u64;
            if let Err(logs) = env.rebalance_as(admin_seed, Asset::Eth, false, units, sell_usdc) {
                eprintln!("{day} trip {trip}: sell refused: {}", error_line(&logs));
                break;
            }
            sold = units;
            txs += 1;
            traded_usd += usd(fair);
        }
        let mut buy_units = env.token(admin, ETH_MINT);
        let mut bought = None;
        let mut refused = 0;
        let mut why = String::new();
        for _ in 0..8 {
            if buy_units < ETH / 100 {
                break;
            }
            let buy_fair = fair_usdc(env, Asset::Eth, buy_units);
            let buy_usdc = (buy_fair as u128 * 10_999 / 10_000) as u64;
            match env.rebalance_as(admin_seed, Asset::Eth, true, buy_units, buy_usdc) {
                Ok(_) => {
                    bought = Some((buy_units, buy_fair, buy_usdc));
                    break;
                }
                Err(logs) => {
                    refused += 1;
                    why = logs
                        .iter()
                        .rev()
                        .find(|l| l.contains("failed"))
                        .cloned()
                        .unwrap_or_default();
                    buy_units /= 2;
                }
            }
        }
        let Some((buy_units, buy_fair, buy_usdc)) = bought else {
            eprintln!("{day} trip {trip}: no buy-back went through ({why})");
            break;
        };
        txs += 1;
        let after = env.view(Asset::Eth);
        traded_usd += usd(buy_fair);
        trips += 1;
        eprintln!(
            "{day} trip {trip}: vault sold {:.4} ETH for ${:.0} (fair ${:.0}), bought {:.4} ETH for ${:.0} (fair ${:.0}; {refused} larger buys refused: {why}); NAV ${:.0} -> ${:.0} (-${:.0})",
            sold as f64 / ETH as f64,
            usd(sell_usdc),
            usd(fair),
            buy_units as f64 / ETH as f64,
            usd(buy_usdc),
            usd(buy_fair),
            before.nav_usd,
            after.nav_usd,
            before.nav_usd - after.nav_usd
        );
    }
    (trips, txs, traded_usd)
}

// ------------------------------------------------------------------ B-05

fn spot_vault_with_holder(env: &mut Env, asset: Asset, usdc: u64) {
    env.update_vault(asset, launch_params(asset));
    env.setup_keeper_accounts();
    env.add_user("alice", 10 * SOL);
    expect(env.deposit(asset, "alice", usdc));
    let keeper = env.keeper;
    env.mint_usdc(keeper, 100_000 * USDC);
}

/// B-05: the keeper's swap is held to `keeper_band_bps` (20 bps), but the hedge that follows in
/// the same call trades at up to `slippage_bps` (100 bps) from the mark, at the vault's cost.
/// With the best ask at mark x 1.0099 (a thin book, or the keeper's own resting order after it
/// swept the better levels) and the oracle mark unchanged, a correct program keeps the
/// vault's loss at the band on `fair` plus fees.
#[test]
fn b05_rebalance_hedge_loss_bounded_by_keeper_band() {
    let mut env = Env::new();
    spot_vault_with_holder(&mut env, Asset::Eth, 90_000 * USDC);
    let band = env.basis_vault(Asset::Eth).keeper_band_bps as f64 / 1e4;
    let slippage = env.basis_vault(Asset::Eth).slippage_bps;

    // Control: the same call on the harness's normal book (maker at mark +-5 bps).
    let units0 = ETH;
    let fair0 = fair_usdc(&mut env, Asset::Eth, units0);
    let a = env.view(Asset::Eth);
    expect(env.rebalance(
        Asset::Eth,
        false,
        units0,
        (fair0 as u128 * 9_981 / 10_000) as u64,
    ));
    let b = env.view(Asset::Eth);
    let lost0 = a.nav_usd - b.nav_usd;
    // Everything above the band on the control: half-spread and Phoenix's taker fee.
    let fee_rate = ((lost0 - usd(fair0) * band) / usd(fair0)).max(0.0);
    eprintln!(
        "control (book +-5 bps): fair ${:.2}, NAV -${lost0:.2} = band ${:.2} + spread/fees ${:.2} ({:.2} bps)",
        usd(fair0),
        usd(fair0) * band,
        lost0 - usd(fair0) * band,
        fee_rate * 1e4
    );

    // Thin book: best bid/ask at mark -+ 99 bps, inside the vault's 100 bps hedge limit.
    let mark = env.view_asset(Asset::Eth).mark_price_ticks;
    let bid = mark * 9_901 / 10_000;
    let ask = mark * 10_099 / 10_000;
    quote_at(&mut env, Asset::Eth, bid, ask, 200_000);
    let mark_after_quote = env.view_asset(Asset::Eth).mark_price_ticks;
    eprintln!(
        "mark {mark} ticks; maker now bid {bid} / ask {ask}; mark after re-quote {mark_after_quote} (oracle unchanged)"
    );

    // 5 ETH (~$17,500): the swap and the hedge it causes both count toward the $50,000 bucket
    // since the fix.
    let units = 5 * ETH;
    let fair = fair_usdc(&mut env, Asset::Eth, units);
    let usdc = (fair as u128 * 9_981 / 10_000) as u64;
    let before = env.view(Asset::Eth);
    let meta = match env.rebalance(Asset::Eth, false, units, usdc) {
        Ok(meta) => meta,
        Err(logs) => {
            // Fixed: the hedge may only trade within the keeper's 20 bps band, so with the
            // book at -+99 bps it cannot fill and the whole rebalance reverts: the vault never
            // trades at the users' 100 bps limit for the keeper.
            let after = env.view(Asset::Eth);
            assert_eq!(after.nav_usd, before.nav_usd, "a refused rebalance moves nothing");
            eprintln!("B-05: refused, the hedge cannot fill within the keeper band: {}", error_line(&logs));
            return;
        }
    };
    let r = &events::<Rebalanced>(&meta)[0];
    let after = env.print(Asset::Eth, "keeper buys 5 ETH, hedge at +99 bps");
    let lost = before.nav_usd - after.nav_usd;
    let swap_loss = usd(fair) - usd(usdc);
    let bound = usd(fair) * (band + fee_rate) + 1.0;
    let window = env.basis_vault(Asset::Eth).rebalance_window_usd;
    eprintln!(
        "B-05: fair ${:.2}, keeper paid ${:.2} (swap -${swap_loss:.2}); hedge bought {:.3} ETH back; event NAV ${:.2} -> ${:.2}; view NAV -${lost:.2} ({:.1} bps of fair); allowed band+fees ${bound:.2}; window counted ${:.2}; slippage_bps {slippage}",
        usd(fair),
        usd(usdc),
        (after.position_lots - before.position_lots) as f64 / 1_000.0,
        usd(r.nav_before_usd),
        usd(r.nav_after_usd),
        lost / usd(fair) * 1e4,
        usd(window)
    );
    assert!(
        lost <= bound,
        "B-05: rebalance(false, 5 ETH, fair x 0.9981) cost the vault ${lost:.2} ({:.0} bps of fair ${:.2}); keeper band + fees allows ${bound:.2} ({:.0} bps): the hedge traded at the users' slippage_bps ({slippage}), not keeper_band_bps",
        lost / usd(fair) * 1e4,
        usd(fair),
        (band + fee_rate) * 1e4
    );
}

/// B-05 (variant): a hedge-only `rebalance(_, 0, 0)` trades the short (here to cover a
/// donation, as after a Phoenix liquidation or deleveraging) at up to `slippage_bps` and counts
/// nothing toward `rebalance_window_usd`. A correct program counts the hedge's notional (or
/// prices it within the band).
#[test]
fn b05_hedge_only_rebalance_counts_toward_window() {
    let mut env = Env::new();
    spot_vault_with_holder(&mut env, Asset::Eth, 90_000 * USDC);
    let keeper = env.keeper;
    let keeper_seed = env.keeper_seed();
    let donated = 10 * ETH;
    env.mint_asset(Asset::Eth, keeper, donated);
    env.donate_asset(Asset::Eth, keeper_seed, donated);

    let mark = env.view_asset(Asset::Eth).mark_price_ticks;
    quote_at(
        &mut env,
        Asset::Eth,
        mark * 9_901 / 10_000,
        mark * 10_099 / 10_000,
        200_000,
    );
    let w0 = env.basis_vault(Asset::Eth);
    let before = env.view(Asset::Eth);
    // Fixed: on a book -+99 bps from the mark the re-hedge cannot fill within the keeper band,
    // so it is refused instead of trading at the users' 100 bps limit at the vault's cost.
    let thin = env.rebalance(Asset::Eth, true, 0, 0);
    assert!(thin.is_err(), "a hedge-only rebalance must not trade 99 bps from the mark");
    assert_eq!(env.view(Asset::Eth).nav_usd, before.nav_usd, "and moves nothing");
    // On the normal book (maker at the mark -+5 bps) it goes through, and is counted.
    let mark_usd = env.view(Asset::Eth).mark_usd;
    env.quote(Asset::Eth, mark_usd);
    expect(env.rebalance(Asset::Eth, true, 0, 0));
    let after = env.print(Asset::Eth, "hedge-only rebalance after a 10 ETH gap");
    let w1 = env.basis_vault(Asset::Eth);
    let hedged_lots = before.position_lots - after.position_lots;
    let hedge_notional = hedged_lots as f64 / 1_000.0 * before.mark_usd;
    let lost = before.nav_usd - after.nav_usd;
    eprintln!(
        "B-05 hedge-only: sold {:.3} ETH of short (${hedge_notional:.2}) at the -99 bps bid; NAV -${lost:.2} ({:.1} bps); rebalance_window_usd ${:.2} -> ${:.2}, window_start {} -> {}",
        hedged_lots as f64 / 1_000.0,
        lost / hedge_notional * 1e4,
        usd(w0.rebalance_window_usd),
        usd(w1.rebalance_window_usd),
        w0.rebalance_window_start,
        w1.rebalance_window_start
    );
    assert!(
        usd(w1.rebalance_window_usd) >= usd(w0.rebalance_window_usd) + hedge_notional * 0.99,
        "B-05: hedge-only rebalance traded ${hedge_notional:.2} of short (vault NAV -${lost:.2}, {:.0} bps) but rebalance_window_usd stayed ${:.2} -> ${:.2}",
        lost / hedge_notional * 1e4,
        usd(w0.rebalance_window_usd),
        usd(w1.rebalance_window_usd)
    );
}

// ------------------------------------------------------------------ B-12

/// B-12: the daily window tumbles: it resets on the first call after start + 86,400 s, so the
/// keeper can trade the rest of one window at start + 86,399 s and a whole new cap one second
/// later. A correct (rolling) limit refuses the second full cap.
#[test]
fn b12_window_refuses_second_full_cap_one_second_later() {
    let mut env = Env::new();
    env.update_vault(Asset::Eth, launch_params(Asset::Eth));
    env.setup_keeper_accounts();
    env.add_user("carol", 10 * SOL);
    // Two deposits: one may add at most $250,000 at launch.
    expect(env.deposit(Asset::Eth, "carol", 150_000 * USDC));
    expect(env.deposit(Asset::Eth, "carol", 150_000 * USDC));
    let keeper = env.keeper;
    env.mint_usdc(keeper, 200_000 * USDC);
    let cap = env.basis_vault(Asset::Eth).max_rebalance_usd;

    // Sell `usd_target` of ETH to the keeper at the mark.
    let sell = |env: &mut Env, usd_target: u64| {
        let price = env.mark_price(Asset::Eth).value as u128;
        let units = (usd_target as u128 * ETH as u128 / price) as u64;
        let fair = fair_usdc(env, Asset::Eth, units);
        (env.rebalance(Asset::Eth, false, units, fair + 1), fair)
    };

    let (r, f1) = sell(&mut env, 1_000 * USDC);
    expect(r);
    let start = env.basis_vault(Asset::Eth).rebalance_window_start;
    eprintln!("t0 = {start}: keeper trades ${:.2}", usd(f1));

    // After a day the bucket has refilled, so the keeper can use nearly all of it once more...
    warp_to(&mut env, start + 86_399);
    let (r, f2) = sell(&mut env, cap - 1_000 * USDC);
    expect(r);
    let w = env.basis_vault(Asset::Eth);
    eprintln!(
        "t0 + 86,399 s: keeper trades ${:.2}; window ${:.2} of ${:.2}",
        usd(f2),
        usd(w.rebalance_window_usd),
        usd(cap)
    );

    // ...but not twice within a second: it refills at the cap a day, not all at once.
    warp_to(&mut env, start + 86_400);
    let (r, f3) = sell(&mut env, cap - 1_000 * USDC);
    let accepted = r.is_ok();
    let w = env.basis_vault(Asset::Eth);
    let in_two_seconds = usd(f2) + usd(f3);
    eprintln!(
        "t0 + 86,400 s: second full cap ${:.2} accepted = {accepted}; window now start {} / ${:.2}. Traded within 1 s: ${in_two_seconds:.2}; within 24 h: ${:.2} (cap ${:.2})",
        usd(f3),
        w.rebalance_window_start,
        usd(w.rebalance_window_usd),
        usd(f1) + in_two_seconds,
        usd(cap)
    );
    assert!(
        !accepted,
        "B-12: a full ${:.2} cap was accepted at t0+86,400 s, one second after ${:.2} at t0+86,399 s: ${in_two_seconds:.2} within one second against max_rebalance_usd ${:.2} per day",
        usd(f3),
        usd(f2),
        usd(cap)
    );
}

// ------------------------------------------------------------------ B-13

fn eth_vault_with_gap(env: &mut Env) {
    env.update_vault(Asset::Eth, launch_params(Asset::Eth));
    env.setup_keeper_accounts();
    env.add_user("carol", 10 * SOL);
    expect(env.deposit(Asset::Eth, "carol", 70_000 * USDC));
    let keeper = env.keeper;
    env.mint_usdc(keeper, 50_000 * USDC);
}

/// B-13 (cap): lowering `max_rebalance_usd` below what the window already used (say on
/// suspecting the keeper key) blocks risk-reducing hedge-only calls for the rest of the
/// window. A correct program applies the cap only to swaps.
#[test]
fn b13_hedge_only_rebalance_passes_after_cap_lowered() {
    let mut env = Env::new();
    eth_vault_with_gap(&mut env);
    let fair = fair_usdc(&mut env, Asset::Eth, 5 * ETH);
    expect(env.rebalance(Asset::Eth, false, 5 * ETH, fair + 1));
    let used = env.basis_vault(Asset::Eth).rebalance_window_usd;
    env.update_vault(
        Asset::Eth,
        VaultParams {
            max_rebalance_usd: 10_000 * USDC,
            ..launch_params(Asset::Eth)
        },
    );
    // A gap opens: asset arrives unhedged (a donation here; a Phoenix deleveraging or
    // liquidation of the short does the same).
    let keeper = env.keeper;
    env.mint_asset(Asset::Eth, keeper, 3 * ETH);
    env.donate_asset(Asset::Eth, env.keeper_seed(), 3 * ETH);
    let gap = env.print(Asset::Eth, "3 ETH unhedged after the cap was lowered");
    let result = env.rebalance(Asset::Eth, true, 0, 0);
    let msg = match &result {
        Ok(_) => "ok".to_string(),
        Err(logs) => error_line(logs),
    };
    eprintln!(
        "B-13 cap: window used ${:.2}, cap lowered to $10,000, 3 ETH (${:.0}) unhedged; hedge-only rebalance -> {msg}",
        usd(used),
        3.0 * gap.mark_usd
    );
    // The admin can still do it atomically (raise, re-hedge, lower); the keeper cannot.
    assert!(
        result.is_ok(),
        "B-13: hedge-only rebalance(true, 0, 0) refused after max_rebalance_usd was lowered to $10,000 below the ${:.2} already used: {msg}",
        usd(used)
    );
}

/// B-13 (pause): `paused` also stops hedge-only calls; the keeper cannot re-hedge during an
/// incident pause. Shows the admin's atomic unpause-rehedge-pause workaround too.
#[test]
fn b13_hedge_only_rebalance_passes_while_paused() {
    let mut env = Env::new();
    eth_vault_with_gap(&mut env);
    let keeper = env.keeper;
    env.mint_asset(Asset::Eth, keeper, 3 * ETH);
    env.donate_asset(Asset::Eth, env.keeper_seed(), 3 * ETH);
    let admin_seed = env.admin_seed();
    let admin = env.admin;
    env.create_ata(admin_seed, admin, ETH_MINT);
    env.create_ata(admin_seed, admin, USDC_MINT);
    let pause = set_config_ix(&env, keeper, true);
    expect(env.send(admin_seed, vec![pause], "pause"));
    let gap = env.print(Asset::Eth, "paused, 3 ETH unhedged");

    let by_keeper = env.rebalance(Asset::Eth, true, 0, 0);
    let by_admin = env.rebalance_as(admin_seed, Asset::Eth, true, 0, 0);
    let k_msg = by_keeper.as_ref().err().map(|l| error_line(l)).unwrap_or("ok".into());
    let a_msg = by_admin.as_ref().err().map(|l| error_line(l)).unwrap_or("ok".into());

    // Workaround: the admin unpauses, re-hedges and pauses again in one transaction.
    let bundle = vec![
        set_config_ix(&env, keeper, false),
        rebalance_ix(&env, admin, Asset::Eth, true, 0, 0),
        set_config_ix(&env, keeper, true),
    ];
    let atomic = env.send(admin_seed, bundle, "unpause, re-hedge, pause");
    let after = env.print(Asset::Eth, "after the admin's atomic workaround");
    eprintln!(
        "B-13 pause: 3 ETH (${:.0}) unhedged; keeper hedge-only -> {k_msg}; admin hedge-only -> {a_msg}; admin atomic unpause+rehedge+pause ok = {} (short {} -> {} lots)",
        3.0 * gap.mark_usd,
        atomic.is_ok(),
        gap.position_lots,
        after.position_lots
    );
    assert!(
        by_keeper.is_ok(),
        "B-13: while paused, the keeper's hedge-only rebalance(true, 0, 0) for 3 unhedged ETH is refused: {k_msg}"
    );
}
