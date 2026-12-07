//! A margin in each of the three vaults: USDC in for shares through `margin_execute`, the shares valued by the oracle at
//! what the vault holds, borrowed against, and back out for USDC.
use crate::common::*;
use crate::env::Asset;
use crate::world::*;

/// The oracle's value of `shares` and the vault's own (Phoenix's mark, Hawkeye's view of its account): the oracle
/// never above it (it also takes off the fee to close the short) and less than 0.5% under.
fn assert_priced_like_the_vault(w: &mut World, asset: Asset, shares: u64) -> f64 {
    let (oracle, checks) = w.share_usd(asset, shares);
    let vault = w.v.view(asset).share_price() * shares as f64 / UNIT as f64;
    eprintln!("[{}] {} shares: oracle ${oracle:.2}, vault ${vault:.2}", asset.symbol(), shares as f64 / 1e6);
    assert!(oracle <= vault * 1.000_1, "{asset:?}: oracle ${oracle} above the vault's ${vault}");
    assert!(oracle >= vault * 0.995, "{asset:?}: oracle ${oracle} far under the vault's ${vault}");
    assert_eq!(checks & 0b111, 0b111, "{asset:?}: fresh, within its TWAP and confident");
    oracle
}

#[test]
fn a_margin_deposits_into_each_vault_and_withdraws_for_usdc() {
    let mut w = World::new();
    for asset in Asset::ALL {
        let m = w.margin(20_000 * UNIT);
        let meta = w.deposit(&m, asset, 10_000 * UNIT).unwrap_or_else(|e| panic!("{asset:?}: {:#?}", e.meta.logs));
        let shares = w.share_vault(&m, asset);
        assert!(shares > 9_000 * UNIT, "{asset:?}: about one share a dollar, {shares}");
        assert_eq!(w.usdc_vault(&m), 10_000 * UNIT, "exactly the amount the permit names left");
        // The margin holds the share token from now on: every valuation counts it.
        let share_index = fetch_asset_config(&w.v.ctx.svm, &w.share_mint(asset)).asset_index;
        assert!(fetch_margin(&w.v.ctx.svm, &m.authority()).held_tokens().holds(share_index));
        let value = assert_priced_like_the_vault(&mut w, asset, shares);
        assert!((value - 10_000.0).abs() < 50.0, "{asset:?}: $10,000 in, ${value} of shares");
        eprintln!("[{}] deposit {} CU", asset.symbol(), meta.compute_units_consumed);

        let meta = w.withdraw(&m, asset, shares).unwrap_or_else(|e| panic!("{asset:?}: {:#?}", e.meta.logs));
        // The SOL vault pays what Phoenix lets leave now (SOL its margin holds back stays) and burns shares for that
        // alone: the margin withdraws the rest the same way.
        let left = w.share_vault(&m, asset);
        if left > 0 {
            assert_eq!(asset, Asset::Sol, "only the SOL vault pays in parts");
            assert!(left < shares / 100, "most of it paid at once: {left} of {shares} left");
            w.withdraw(&m, asset, left).unwrap_or_else(|e| panic!("{asset:?} rest: {:#?}", e.meta.logs));
        }
        assert_eq!(w.share_vault(&m, asset), 0);
        let back = w.usdc_vault(&m) - 10_000 * UNIT;
        assert!(back > 9_950 * UNIT && back <= 10_000 * UNIT, "{asset:?}: {back} back for $10,000");
        eprintln!("[{}] withdraw {} CU, ${:.2} back", asset.symbol(), meta.compute_units_consumed, back as f64 / 1e6);
    }
}

/// The long asset and the short cancel: the share is worth about the same after the market moves 20% either way, and
/// the oracle (at the index) follows the vault (at Phoenix's mark).
#[test]
fn a_share_keeps_its_value_as_the_market_moves() {
    let mut w = World::new();
    for asset in Asset::ALL {
        let m = w.margin(10_000 * UNIT);
        w.deposit(&m, asset, 10_000 * UNIT).unwrap();
        let shares = w.share_vault(&m, asset);
        let start = assert_priced_like_the_vault(&mut w, asset, shares);
        for factor in [1.2, 0.8, 1.0] {
            w.move_price(asset, asset.start_price() * factor);
            let value = assert_priced_like_the_vault(&mut w, asset, shares);
            assert!((value - start).abs() < start * 0.005, "{asset:?} at {factor}x: ${value} from ${start}");
        }
    }
}

/// Funding the vault earns shows in the share's value: with the perp above spot, longs pay the short. The oracle reads
/// what Phoenix has booked (its cumulative funding) and the vault the same.
#[test]
fn funding_the_vault_earns_raises_the_share_value() {
    let mut w = World::new();
    let m = w.margin(10_000 * UNIT);
    w.deposit(&m, Asset::Eth, 10_000 * UNIT).unwrap();
    let shares = w.share_vault(&m, Asset::Eth);
    let start = assert_priced_like_the_vault(&mut w, Asset::Eth, shares);
    w.v.set_perp_premium(Asset::Eth, 3_535.0, 3_500.0);
    w.warp_hours(72);
    let earned = assert_priced_like_the_vault(&mut w, Asset::Eth, shares);
    assert!(earned > start + 1.0, "three days of funding: ${start} to ${earned}");
    // And the vault pays it when the perp trades under spot.
    w.v.set_perp_premium(Asset::Eth, 3_465.0, 3_500.0);
    w.warp_hours(144);
    let paid = assert_priced_like_the_vault(&mut w, Asset::Eth, shares);
    assert!(paid < earned - 1.0, "six days of paying: ${earned} to ${paid}");
}

/// A margin borrows USDC and puts it in the vault too: a basis position bigger than its own money. The shares carry
/// the debt; what would take the margin under the borrow line is refused.
#[test]
fn a_margin_levers_a_basis_position_with_borrowed_usdc() {
    let mut w = World::new();
    for asset in Asset::ALL {
        let m = w.margin(4_000 * UNIT);
        // $4,000 of its own and $10,000 borrowed: $14,000 of shares against $10,000 of debt (1.4).
        w.borrow(&m, 10_000 * UNIT).unwrap_or_else(|e| panic!("{asset:?} borrow: {:#?}", e.meta.logs));
        w.deposit(&m, asset, 14_000 * UNIT).unwrap_or_else(|e| panic!("{asset:?} deposit: {:#?}", e.meta.logs));
        let shares = w.share_vault(&m, asset);
        assert_eq!(w.usdc_vault(&m), 0);
        assert!(w.debt_shares(&m) > 0);
        let value = assert_priced_like_the_vault(&mut w, asset, shares);
        assert!(value > 13_900.0);
        // Shares out to the wallet past the borrow line (1.25): refused. Up to it: allowed.
        assert!(w.withdraw_shares(&m, asset, shares / 5).is_err(), "{asset:?}: $2,800 out leaves 1.12");
        w.withdraw_shares(&m, asset, shares / 20).unwrap_or_else(|e| panic!("{asset:?}: {:#?}", e.meta.logs));
        // A withdrawal from the vault keeps the USDC in the margin: always allowed, then the debt is repaid.
        let rest = w.share_vault(&m, asset);
        w.withdraw(&m, asset, rest).unwrap_or_else(|e| panic!("{asset:?} withdraw: {:#?}", e.meta.logs));
        let u = m.authority();
        let repay = ix_user_repay_from_margin(&u, &m.margin, &w.usdc, u64::MAX, true);
        let user = m.user.insecure_clone();
        w.send(&user, &[repay]).unwrap();
        assert_eq!(w.debt_shares(&m), 0);
        eprintln!("[{}] levered ${value:.2} on $4,000; left ${:.2}", asset.symbol(), w.usdc_vault(&m) as f64 / 1e6);
    }
}
