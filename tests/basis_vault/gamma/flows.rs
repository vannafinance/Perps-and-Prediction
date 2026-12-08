//! A week of the strategy on each asset, holders in and out at the vault's value, the withdrawal queue, and settlement
//! out of and in the money.
use crate::env::{events, Asset};
use crate::harness::*;
use crate::world::UNIT;
use vanna_hedging_vault::state::{CallsWritten, GammaDeposited, GammaWithdrawn};
use vanna_options::state::{IntentKind, CONTRACT};

/// What the suite writes per asset: three calls on ETH, 0.3 on BTC, thirty on SOL (about $10,000 of asset each), with
/// a mark and a fill price per contract.
pub fn sizing(asset: Asset) -> (u64, f64) {
    match asset {
        Asset::Eth => (3 * CONTRACT, 30.0),
        Asset::Btc => (3 * CONTRACT / 10, 800.0),
        Asset::Sol => (30 * CONTRACT, 1.5),
    }
}

/// `contracts` at `per` dollars each, in USDC.
pub fn per_contract_usd(per: f64, contracts: u64) -> u64 {
    (usd(per) as u128 * contracts as u128 / CONTRACT as u128) as u64
}

/// The keeper writes the weekly calls and the venue fills them at `fill` each: returns the premium the vault got.
pub fn write_and_fill(g: &mut GammaWorld, asset: Asset, amount: u64, fill: f64) -> u64 {
    let call = g.gamma(asset).call;
    g.post_mark(call, usd(fill));
    let spot = g.w.index[asset.symbol()];
    let collateral = g.collateral_for(spot, amount);
    // The least premium the vault takes: 0.5% of spot a contract.
    let min_usdc = per_contract_usd(spot * 0.005, amount);
    let idle = g.idle(asset);
    let meta = g
        .write_calls(asset, call, amount, min_usdc, collateral)
        .unwrap_or_else(|l| panic!("{asset:?} write:\n{}", l.join("\n")));
    let written = &events::<CallsWritten>(&meta)[0];
    assert_eq!((written.amount, written.collateral, written.series), (amount, collateral, call));
    assert_eq!(g.idle(asset), idle - collateral, "{asset:?}: the collateral is escrowed");
    let hedge = per_contract_usd(fill, amount);
    g.fill_short(asset, call, hedge).unwrap_or_else(|l| panic!("{asset:?} fill:\n{}", l.join("\n")));
    let spread = (200_000u128 * amount as u128).div_ceil(CONTRACT as u128) as u64;
    let premium = hedge - spread;
    assert_eq!(g.idle(asset), idle - collateral + premium, "{asset:?}: the premium lands in idle USDC");
    let leg = g.position(asset).legs[0];
    assert_eq!((leg.amount, leg.collateral, leg.series), (amount, collateral, call));
    premium
}

#[test]
fn a_week_of_short_gamma_on_each_asset_pays_its_holders() {
    let mut g = GammaWorld::new();
    let names = |asset: Asset| (format!("alice-{}", asset.symbol()), format!("bob-{}", asset.symbol()));
    // Monday: Alice's $20,000 in each vault; the keeper writes the weekly calls and holds a long perp per three calls.
    for asset in Asset::ALL {
        let (alice, bob) = names(asset);
        g.holder(&alice, 20_000 * UNIT);
        g.holder(&bob, 10_000 * UNIT);
        let meta = g.deposit(asset, &alice, 20_000 * UNIT).unwrap_or_else(|l| panic!("{asset:?}:\n{}", l.join("\n")));
        assert_eq!(events::<GammaDeposited>(&meta)[0].shares, 20_000 * UNIT, "{asset:?}: a share a dollar");
        assert_eq!(g.idle(asset), 20_000 * UNIT, "{asset:?}: nothing trades on a deposit");

        let (amount, fill) = sizing(asset);
        let premium = write_and_fill(&mut g, asset, amount, fill);
        g.move_margin(asset, true, 6_000 * UNIT).unwrap_or_else(|l| panic!("{asset:?} margin:\n{}", l.join("\n")));
        let long = g.gamma(asset).lots(amount / 3);
        g.hedge(asset, true, long).unwrap_or_else(|l| panic!("{asset:?} hedge:\n{}", l.join("\n")));
        assert_eq!(g.perp_lots(asset), long as i64);

        // Bob buys in at the entry value: the calls at the venue's mark, so the premium already earned stays Alice's.
        let meta = g.deposit(asset, &bob, 10_000 * UNIT).unwrap_or_else(|l| panic!("{asset:?} bob:\n{}", l.join("\n")));
        let nav = events::<GammaDeposited>(&meta)[0].nav_usd;
        eprintln!("[{}] premium ${:.2}, Bob in at a value of ${:.2}", asset.symbol(), premium as f64 / 1e6, nav as f64 / 1e6);
        assert!(nav > 19_900 * UNIT && nav < 20_000 * UNIT + premium, "{asset:?}: entry ${}", nav as f64 / 1e6);
    }

    // Time passes: the marks go stale, and nothing that moves value between holders runs until the operator marks.
    g.warp_secs(3_600);
    for asset in Asset::ALL {
        let (alice, bob) = names(asset);
        assert_refused(g.deposit(asset, &bob, UNIT), "OptionMarkStale");
        assert_refused(g.withdraw(asset, &alice, UNIT), "OptionMarkStale");
        // The asset rallies 5%, short of the strike: the long gains, the calls cost more.
        let (_, fill) = sizing(asset);
        g.move_price(asset, asset.start_price() * 1.05);
        let call = g.gamma(asset).call;
        g.post_mark(call, usd(fill * 2.5));
        let (value, checks) = g.share_usd(asset, 20_000 * UNIT);
        eprintln!("[{}] Alice's shares after a 5% rally: ${value:.2}", asset.symbol());
        assert_eq!(checks & 0b111, 0b111, "{asset:?}: fresh and confident");
        assert!(value > 19_800.0 && value < 20_300.0, "{asset:?}: Alice's shares at ${value:.2}");
    }

    // Friday: the venue settles out of the money. The calls owe nothing and their collateral comes back; the keeper
    // closes the long (with no calls left it may not grow) and brings the margin home.
    g.warp_to_expiry();
    for asset in Asset::ALL {
        let (alice, _) = names(asset);
        let a = g.gamma(asset).clone();
        let (amount, _) = sizing(asset);
        assert_refused(g.withdraw(asset, &alice, UNIT), "OptionMarkStale");
        let spot = g.w.index[asset.symbol()];
        g.settle_series(asset, a.call, usd(spot)).unwrap_or_else(|l| panic!("{asset:?} settle:\n{}", l.join("\n")));
        let idle = g.idle(asset);
        g.settle_position(asset, a.call).unwrap_or_else(|l| panic!("{asset:?} settle position:\n{}", l.join("\n")));
        assert_eq!(g.idle(asset), idle + g.collateral_for(asset.start_price(), amount));
        assert!(!g.position(asset).is_open());

        assert_refused(g.hedge(asset, true, 1), "PerpOutOfRange");
        let long = g.perp_lots(asset) as u64;
        g.hedge(asset, false, long).unwrap_or_else(|l| panic!("{asset:?} unwind:\n{}", l.join("\n")));
        assert_eq!(g.perp_lots(asset), 0);
        let withdrawable = g.phoenix_withdrawable(asset);
        g.move_margin(asset, false, withdrawable).unwrap_or_else(|l| panic!("{asset:?} home:\n{}", l.join("\n")));
        assert!(g.phoenix_equity(asset) < 0.01, "{asset:?}: ${} left on Phoenix", g.phoenix_equity(asset));
    }

    // Both leave with more than they brought: the premium and the long's gain, shared by the time each was in.
    for asset in Asset::ALL {
        let (alice, bob) = names(asset);
        for (name, paid) in [(&alice, 20_000 * UNIT), (&bob, 10_000 * UNIT)] {
            let key = g.w.v.ctx.signer_pubkey(name);
            let shares = g.shares(asset, key);
            let before = g.usdc(key);
            let meta = g.withdraw(asset, name, shares).unwrap_or_else(|l| panic!("{asset:?} {name}:\n{}", l.join("\n")));
            assert!(!events::<GammaWithdrawn>(&meta)[0].queued);
            let out = g.usdc(key) - before;
            eprintln!("[{}] {name}: ${:.2} in, ${:.2} out", asset.symbol(), paid as f64 / 1e6, out as f64 / 1e6);
            assert!(out > paid, "{asset:?} {name}: ${out} for ${paid}");
        }
        assert_eq!(g.supply(asset), 0);
        // What stays is the virtual share's part (one share, bought at $1) of the gain: under a dollar, no one's.
        assert!(g.idle(asset) < UNIT, "{asset:?}: ${} left", g.idle(asset) as f64 / 1e6);
    }
}

/// A rally through the strike: the calls settle in the money, paid from their own collateral, and the long perp the
/// vault holds against them earns back part of it.
#[test]
fn calls_that_settle_in_the_money_are_paid_from_their_collateral() {
    let mut g = GammaWorld::new();
    let asset = Asset::Eth;
    let a = g.gamma(asset).clone();
    g.holder("alice", 20_000 * UNIT);
    g.deposit(asset, "alice", 20_000 * UNIT).unwrap();
    let (amount, fill) = sizing(asset);
    let premium = write_and_fill(&mut g, asset, amount, fill);
    g.move_margin(asset, true, 6_000 * UNIT).unwrap();
    g.hedge(asset, true, a.lots(CONTRACT)).unwrap();
    let (start, _) = g.share_usd(asset, 20_000 * UNIT);

    // ETH at $4,000 at expiry: each call pays $150 over its $3,850 strike.
    g.move_price(asset, 4_000.0);
    g.warp_to_expiry();
    g.settle_series(asset, a.call, usd(4_000.0)).unwrap();
    let idle = g.idle(asset);
    g.settle_position(asset, a.call).unwrap();
    let owed = per_contract_usd(150.0, amount);
    let collateral = g.collateral_for(3_500.0, amount);
    assert_eq!(g.idle(asset), idle + collateral - owed, "the rest of the collateral comes back");

    // Premium $89.40, the long +$500, the calls -$450: the holders are up, a little.
    let (end, _) = g.share_usd(asset, 20_000 * UNIT);
    eprintln!("[ETH] shares ${start:.2} before the rally, ${end:.2} after settlement (premium ${:.2})", premium as f64 / 1e6);
    assert!(end > start + 20.0 && end < start + 150.0, "${start} to ${end}");
}

/// What idle USDC cannot pay waits in the queue: the shares stay in the supply (carrying the vault's gains and losses),
/// the keeper may not spend the cash they are owed, anyone pays them as cash comes back, and the holder can take them
/// back without a price.
#[test]
fn the_withdrawal_queue_is_paid_as_the_calls_settle() {
    let mut g = GammaWorld::new();
    let asset = Asset::Eth;
    let a = g.gamma(asset).clone();
    let alice = g.holder("alice", 5_000 * UNIT);
    let bob = g.holder("bob", 1_000 * UNIT);
    g.holder("anyone", 0);
    g.deposit(asset, "alice", 5_000 * UNIT).unwrap();
    g.deposit(asset, "bob", 1_000 * UNIT).unwrap();
    // $4,200 of $6,000 goes behind three calls; $600 (10%) must stay idle.
    let (amount, fill) = sizing(asset);
    let premium = write_and_fill(&mut g, asset, amount, fill);
    assert_eq!(g.idle(asset), 1_800 * UNIT + premium);

    // Alice's shares are worth more than the idle cash: refused at once, queued instead.
    assert_refused(g.withdraw(asset, "alice", 5_000 * UNIT), "NotEnoughIdle");
    g.request_withdrawal(asset, "alice", 5_000 * UNIT).unwrap();
    assert_eq!(g.shares(asset, alice), 0);
    assert_eq!(g.shares(asset, a.authority), 5_000 * UNIT, "the queue holds them");
    assert_eq!(g.supply(asset), 6_000 * UNIT, "still in the supply");
    assert_eq!(g.gamma_vault(asset).queued_shares, 5_000 * UNIT);
    assert_refused(g.request_withdrawal(asset, "alice", 1), "already in use");

    // Bob's own withdrawal may not take the cash the queue is owed; nor may the keeper write or fund Phoenix with it.
    assert_refused(g.withdraw(asset, "bob", 1_000 * UNIT), "NotEnoughIdle");
    assert_refused(g.write_calls(asset, a.call, CONTRACT, usd(20.0), g.collateral_for(3_500.0, CONTRACT)), "NotEnoughIdle");
    assert_refused(g.move_margin(asset, true, 100 * UNIT), "NotEnoughIdle");

    // Anyone pays the queue what idle cash there is now: Alice gets part, the rest of her shares stay queued.
    let meta = g.claim(asset, "anyone", alice).unwrap_or_else(|l| panic!("claim:\n{}", l.join("\n")));
    let paid = events::<GammaWithdrawn>(&meta).remove(0);
    assert!(paid.queued && paid.usdc_out == 1_800 * UNIT + premium, "all the idle cash: {}", paid.usdc_out);
    assert_eq!(g.usdc(alice), paid.usdc_out);
    let left = g.request(asset, &alice).expect("still queued").shares;
    assert_eq!(left, 5_000 * UNIT - paid.shares);
    assert_eq!(g.gamma_vault(asset).queued_shares, left);
    assert_refused(g.claim(asset, "anyone", alice), "NotEnoughIdle");

    // The calls expire out of the money: their collateral comes back and pays the rest.
    g.warp_to_expiry();
    g.settle_series(asset, a.call, usd(3_500.0)).unwrap();
    g.settle_position(asset, a.call).unwrap();
    g.claim(asset, "anyone", alice).unwrap_or_else(|l| panic!("claim the rest:\n{}", l.join("\n")));
    assert!(g.request(asset, &alice).is_none(), "paid in full, the request is closed");
    assert_eq!(g.gamma_vault(asset).queued_shares, 0);
    let total = g.usdc(alice);
    eprintln!("[ETH] Alice: $5,000 in, ${:.2} out through the queue", total as f64 / 1e6);
    assert!(total > 5_000 * UNIT && total < 5_000 * UNIT + premium, "her part of the premium: {total}");

    // Bob queues too, then changes his mind: his shares come back, no price needed.
    g.request_withdrawal(asset, "bob", 400 * UNIT).unwrap();
    g.warp_secs(DAY);
    g.cancel_request(asset, "bob").unwrap();
    assert_eq!(g.shares(asset, bob), 1_000 * UNIT);
    assert!(g.request(asset, &bob).is_none());
    assert_eq!(g.gamma_vault(asset).queued_shares, 0);
    let out = g.usdc(bob);
    g.withdraw(asset, "bob", 1_000 * UNIT).unwrap();
    assert!(g.usdc(bob) - out > 1_000 * UNIT);
}

/// With nothing on either venue but USDC, a holder can leave with no price at all: their part of the idle cash and of
/// the Phoenix collateral. Not while a call or an order is open, or the perp.
#[test]
fn the_pro_rata_exit_needs_no_price_and_nothing_open() {
    let mut g = GammaWorld::new();
    let asset = Asset::Eth;
    let a = g.gamma(asset).clone();
    let alice = g.holder("alice", 10_000 * UNIT);
    g.deposit(asset, "alice", 10_000 * UNIT).unwrap();
    g.move_margin(asset, true, 3_000 * UNIT).unwrap();
    // A write waits for its fill: the position is open.
    g.post_mark(a.call, usd(30.0));
    g.write_calls(asset, a.call, CONTRACT, usd(20.0), g.collateral_for(3_500.0, CONTRACT)).unwrap();
    let exit = g.exit_pro_rata_ix(asset, alice, 1_000 * UNIT);
    assert_refused(g.send("alice", vec![exit.clone()]), "PositionOpen");
    // The keeper cancels it; the venue refunds the escrow.
    let id = g.intent_id(asset, IntentKind::OpenShort);
    g.cancel_order(asset, id).unwrap();
    g.cancel_intent(asset, id).unwrap_or_else(|l| panic!("operator cancel:\n{}", l.join("\n")));
    assert!(!g.position(asset).is_open());
    assert_eq!(g.idle(asset), 7_000 * UNIT);

    // Phoenix's views and the venue's marks are not needed: a week passes with no mark at all.
    g.warp_secs(7 * DAY);
    g.send("alice", vec![exit]).unwrap_or_else(|l| panic!("exit:\n{}", l.join("\n")));
    let out = g.usdc(alice);
    assert!(out <= 1_000 * UNIT && out > 999 * UNIT, "a tenth of each: {out}");
    assert_eq!(g.shares(asset, alice), 9_000 * UNIT);
    assert!(g.idle(asset) < 7_000 * UNIT);
}
