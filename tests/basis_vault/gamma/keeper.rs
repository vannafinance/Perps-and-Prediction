//! The keeper's caps, held on chain: what it may write, how far its long perp may go, what it may pay to buy calls
//! back, and the ceilings the admin's own settings stay under. Each refusal is the vault program's (or the venue's)
//! own error, from a real transaction.
use crate::env::{events, Asset};
use crate::flows::{per_contract_usd, sizing, write_and_fill};
use crate::harness::*;
use crate::world::UNIT;
use vanna_hedging_vault::state::{CallsCovered, GammaParams, MAX_REBALANCE_USD};
use vanna_hedging_vault::{accounts as hv, instruction as hi};
use vanna_options::state::{IntentKind, CONTRACT};

/// ETH at $3,500: the weekly call is struck at $3,850; the vault writes from $3,675 (5% out) to $4,375 (25% out).
const SPOT: f64 = 3_500.0;

/// The suite's ETH vault with Alice's $20,000 in it.
fn eth_vault() -> (GammaWorld, Gamma) {
    let mut g = GammaWorld::new();
    let asset = Asset::Eth;
    g.holder("alice", 20_000 * UNIT);
    g.deposit(asset, "alice", 20_000 * UNIT).unwrap();
    let a = g.gamma(asset).clone();
    (g, a)
}

#[test]
fn a_write_is_the_keepers_alone_and_within_the_vaults_caps() {
    let (mut g, a) = eth_vault();
    let asset = Asset::Eth;
    let alice = g.w.v.ctx.signer_pubkey("alice");
    g.post_mark(a.call, usd(30.0));
    let amount = 3 * CONTRACT;
    let collateral = g.collateral_for(SPOT, amount);
    let min_usdc = per_contract_usd(SPOT * 0.005, amount);

    // Only the keeper (or the admin) signs a write.
    let ix = g.write_ix(alice, asset, a.call, amount, min_usdc, collateral);
    assert_refused(g.send("alice", vec![ix]), "Unauthorized");

    // Calls only, on the vault's own asset, inside its strike range and expiry.
    let put = g.list_series(asset, false, a.expiry, a.strike);
    assert_refused(g.write_calls(asset, put, amount, min_usdc, collateral), "SeriesNotAllowed");
    let sol_call = g.sol.call;
    assert_refused(g.write_calls(asset, sol_call, amount, min_usdc, collateral), "SeriesNotAllowed");
    let near = g.list_series(asset, true, a.expiry, usd(3_600.0));
    assert_refused(g.write_calls(asset, near, amount, min_usdc, collateral), "SeriesNotAllowed");
    let far = g.list_series(asset, true, a.expiry, usd(4_400.0));
    assert_refused(g.write_calls(asset, far, amount, min_usdc, collateral), "SeriesNotAllowed");
    let late = g.list_series(asset, true, g.now() + 9 * DAY, a.strike);
    assert_refused(g.write_calls(asset, late, amount, min_usdc, collateral), "SeriesNotAllowed");

    // At least 40% of spot behind each call, at least 0.5% of spot as premium.
    assert_refused(g.write_calls(asset, a.call, amount, min_usdc, collateral - 1), "CollateralTooLow");
    assert_refused(g.write_calls(asset, a.call, amount, min_usdc - 1, collateral), "PremiumTooLow");
    // 10% of the vault stays idle for instant withdrawals: $18,500 behind the calls would leave $1,500.
    assert_refused(g.write_calls(asset, a.call, amount, min_usdc, 18_500 * UNIT), "NotEnoughIdle");
    // The admin's cap on calls open.
    g.update_gamma_vault(asset, GammaParams { max_calls: 2 * CONTRACT, ..gamma_params() }).unwrap();
    assert_refused(g.write_calls(asset, a.call, amount, min_usdc, collateral), "TooManyCalls");
    g.update_gamma_vault(asset, gamma_params()).unwrap();
    // Nothing new while the program is paused.
    g.set_paused(true).unwrap();
    assert_refused(g.write_calls(asset, a.call, amount, min_usdc, collateral), "Paused");
    g.set_paused(false).unwrap();

    // Within every cap it goes through: an order resting on the venue, its collateral escrowed.
    g.write_calls(asset, a.call, amount, min_usdc, collateral).unwrap();
    assert_eq!(g.idle(asset), 20_000 * UNIT - collateral);
    assert_eq!(g.position(asset).intents.iter().filter(|i| i.kind == IntentKind::OpenShort).count(), 1);

    // At most two series at once: a second strike is fine, a third is not.
    let second = g.list_series(asset, true, a.expiry, usd(4_000.0));
    let third = g.list_series(asset, true, a.expiry, usd(4_200.0));
    g.post_mark(second, usd(15.0));
    g.post_mark(third, usd(8.0));
    g.write_calls(asset, second, CONTRACT, per_contract_usd(SPOT * 0.005, CONTRACT), g.collateral_for(SPOT, CONTRACT))
        .unwrap();
    assert_refused(
        g.write_calls(asset, third, CONTRACT, per_contract_usd(SPOT * 0.005, CONTRACT), g.collateral_for(SPOT, CONTRACT)),
        "TooManySeries",
    );
}

#[test]
fn the_long_perp_is_held_to_the_calls_written_and_to_its_margin() {
    let (mut g, a) = eth_vault();
    let asset = Asset::Eth;
    let alice = g.w.v.ctx.signer_pubkey("alice");
    let one = a.lots(CONTRACT);
    g.move_margin(asset, true, 1_000 * UNIT).unwrap();

    // No calls written: no long.
    assert_refused(g.hedge(asset, true, one), "PerpOutOfRange");
    let (amount, fill) = sizing(asset);
    write_and_fill(&mut g, asset, amount, fill);
    // $1,000 behind $3,500 of ETH is under the 50% line.
    assert_refused(g.hedge(asset, true, one), "MarginTooThin");
    g.move_margin(asset, true, 5_000 * UNIT).unwrap();
    // Never longer than the calls written.
    assert_refused(g.hedge(asset, true, a.lots(amount) + 1), "PerpOutOfRange");
    // Only the keeper trades.
    let ix = g.hedge_ix(alice, asset, true, one);
    assert_refused(g.send("alice", vec![ix]), "Unauthorized");

    g.hedge(asset, true, one).unwrap();
    assert_eq!(g.perp_lots(asset), one as i64);
    // Never short.
    assert_refused(g.hedge(asset, false, one + 1), "PerpOutOfRange");
    // The margin behind the long stays over the line.
    assert_refused(g.move_margin(asset, false, 5_000 * UNIT), "MarginTooThin");

    // The day's trading cap holds a buy; a sale is never held.
    g.update_gamma_vault(asset, GammaParams { max_rebalance_usd: 1_000 * UNIT, ..gamma_params() }).unwrap();
    assert_refused(g.hedge(asset, true, one), "RebalanceLimitReached");
    // The pause stops a buy too, and a sale still goes through.
    g.update_gamma_vault(asset, gamma_params()).unwrap();
    g.set_paused(true).unwrap();
    assert_refused(g.hedge(asset, true, one / 2), "Paused");
    g.hedge(asset, false, one).unwrap();
    assert_eq!(g.perp_lots(asset), 0);
    g.set_paused(false).unwrap();
}

#[test]
fn buying_calls_back_is_held_to_the_venues_mark() {
    let (mut g, a) = eth_vault();
    let asset = Asset::Eth;
    let (amount, fill) = sizing(asset);
    write_and_fill(&mut g, asset, amount, fill);
    let collateral = g.collateral_for(SPOT, amount);

    // Marked at $40: the keeper pays at most 5% over it, $42 a call, plus the venue's $0.20 spread.
    g.post_mark(a.call, usd(40.0));
    assert_refused(g.cover_calls(asset, a.call, CONTRACT, usd(42.2) + 1), "PriceOutOfBand");
    let meta = g.cover_calls(asset, a.call, CONTRACT, usd(42.2)).unwrap();
    assert_eq!(events::<CallsCovered>(&meta)[0].amount, CONTRACT);
    // The bid is held out of that call's share of the leg's collateral ($1,400 of $4,200); the operator buys at $40
    // plus the spread, and the rest of the share comes home.
    let share = collateral / 3;
    let leg = g.position(asset).legs[0];
    assert_eq!((leg.collateral, leg.closing), (collateral - share, CONTRACT));
    let idle = g.idle(asset);
    g.fill_cover(asset, a.call, usd(40.0)).unwrap_or_else(|l| panic!("fill cover:\n{}", l.join("\n")));
    let leg = g.position(asset).legs[0];
    assert_eq!((leg.amount, leg.closing, leg.collateral), (amount - CONTRACT, 0, collateral - share));
    assert_eq!(g.idle(asset), idle + share - usd(40.2));

    // Extra collateral behind the calls comes from idle cash, at the keeper's hand only.
    assert_refused(g.add_call_collateral("alice", asset, a.call, 100 * UNIT), "Unauthorized");
    let keeper = g.keeper();
    let idle = g.idle(asset);
    assert_refused(g.add_call_collateral(keeper, asset, a.call, idle + 1), "NotEnoughIdle");
    g.add_call_collateral(keeper, asset, a.call, 100 * UNIT).unwrap();
    assert_eq!(g.position(asset).legs[0].collateral, collateral - share + 100 * UNIT);
    assert_eq!(g.idle(asset), idle - 100 * UNIT);

    // No buy-back without a fresh mark, and no new write while a call open has none.
    g.warp_secs(200);
    assert_refused(g.cover_calls(asset, a.call, CONTRACT, usd(10.0)), "OptionMarkStale");
    let min_usdc = per_contract_usd(SPOT * 0.005, CONTRACT);
    assert_refused(g.write_calls(asset, a.call, CONTRACT, min_usdc, g.collateral_for(SPOT, CONTRACT)), "OptionMarkStale");
}

#[test]
fn the_admin_sets_the_caps_under_the_programs_ceilings() {
    let (mut g, a) = eth_vault();
    let asset = Asset::Eth;
    let base = gamma_params();
    let past_a_ceiling = [
        GammaParams { call_collateral_bps: 2_499, ..base },
        GammaParams { call_collateral_bps: 10_001, ..base },
        GammaParams { min_strike_bps: 0, ..base },
        GammaParams { min_strike_bps: 3_000, max_strike_bps: 2_000, ..base },
        GammaParams { max_strike_bps: 5_001, ..base },
        GammaParams { max_expiry_secs: 0, ..base },
        GammaParams { max_expiry_secs: 8 * DAY as u32 + 1, ..base },
        GammaParams { min_premium_bps: 10_000, ..base },
        GammaParams { option_band_bps: 2_001, ..base },
        GammaParams { min_idle_bps: 10_001, ..base },
        GammaParams { keeper_band_bps: 0, ..base },
        GammaParams { keeper_band_bps: 51, ..base },
        GammaParams { max_rebalance_usd: MAX_REBALANCE_USD + 1, ..base },
        GammaParams { margin_bps: 999, ..base },
    ];
    for params in past_a_ceiling {
        assert_refused(g.update_gamma_vault(asset, params), "InvalidParameter");
    }

    // The admin's alone: not the keeper's.
    let ix = vault_ix(
        hv::UpdateGammaVault { admin: g.w.v.keeper, config: g.w.v.config, gamma_vault: a.gamma_vault },
        hi::UpdateGammaVault { params: base },
    );
    let keeper = g.keeper();
    assert_refused(g.send(keeper, vec![ix]), "Unauthorized");
    // Nor may anyone but the admin create a vault, and not past a ceiling either.
    let mint = g.w.v.new_spot_mint("other-asset", 9);
    let other = g.unlisted_gamma(mint, Asset::Eth);
    assert_refused(g.try_create_gamma_vault_as("alice", &other, base), "Unauthorized");
    let admin = g.admin();
    assert_refused(
        g.try_create_gamma_vault_as(admin, &other, GammaParams { call_collateral_bps: 1_000, ..base }),
        "InvalidParameter",
    );

    // The keeper (or the admin) closes deposits when premiums are too thin; withdrawals stay open.
    assert_refused(g.set_deposits_open("alice", asset, false), "Unauthorized");
    g.set_deposits_open(keeper, asset, false).unwrap();
    g.holder("bob", 1_000 * UNIT);
    assert_refused(g.deposit(asset, "bob", 1_000 * UNIT), "DepositsClosed");
    g.withdraw(asset, "alice", 1_000 * UNIT).unwrap();
    g.set_deposits_open(keeper, asset, true).unwrap();
    g.deposit(asset, "bob", 1_000 * UNIT).unwrap();
}
