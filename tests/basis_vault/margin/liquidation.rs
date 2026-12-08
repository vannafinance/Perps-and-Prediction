//! A margin whose shares no longer carry its debt is closed out like any other: the liquidator repays the USDC debt,
//! takes the shares, and leaves the vault with them for USDC as any holder does.
use crate::common::*;
use crate::env::Asset;
use crate::world::*;
use solana_keypair::Keypair;
use solana_signer::Signer as SvmSigner;

/// $4,000 of the margin's own and $10,000 borrowed, all in `asset`'s vault: $14,000 of shares carry $10,000 of debt
/// (1.4: over the liquidation line, 1.1, and the borrow line, 1.25).
fn levered(w: &mut World, asset: Asset) -> Margin {
    let m = w.margin(4_000 * UNIT);
    w.borrow(&m, 10_000 * UNIT).unwrap_or_else(|e| panic!("{asset:?} borrow: {:#?}", e.meta.logs));
    w.deposit(&m, asset, 14_000 * UNIT).unwrap_or_else(|e| panic!("{asset:?} deposit: {:#?}", e.meta.logs));
    m
}

fn usdc_of(w: &World, owner: &Pubkey) -> u64 {
    token_balance_or_zero(&w.v.ctx.svm, &get_associated_token_address(owner, &w.usdc))
}

/// The liquidator leaves the vault with every share it took, for USDC; returns what it was paid.
fn exit(w: &mut World, liquidator: &Keypair, asset: Asset) -> u64 {
    let l = liquidator.pubkey();
    let before = usdc_of(w, &l);
    for _ in 0..3 {
        let shares = w.v.shares(asset, l);
        if shares == 0 {
            break;
        }
        let ix = w.v.withdraw_ix(asset, l, shares, 0);
        w.send_v0(liquidator, &[compute_budget(), ix]).unwrap_or_else(|e| panic!("{asset:?} exit: {:#?}", e.meta.logs));
    }
    assert_eq!(w.v.shares(asset, l), 0);
    usdc_of(w, &l) - before
}

use anchor_lang::prelude::Pubkey;

#[test]
fn margins_holding_shares_are_closed_out_when_the_line_moves_past_them() {
    let mut w = World::new();
    let margins: Vec<(Asset, Margin)> = Asset::ALL.into_iter().map(|asset| (asset, levered(&mut w, asset))).collect();
    let liquidator = w.wallet(100_000 * UNIT);
    for (asset, m) in &margins {
        assert!(w.liquidate(&liquidator, m).is_err(), "{asset:?}: a healthy margin is not liquidated");
    }
    // The protocol raises its lines: liquidation under 1.5, borrowing under 2.0. Every margin is now under.
    w.set_lines(15_000, 20_000);
    for (asset, m) in &margins {
        let asset = *asset;
        let shares = w.share_vault(m, asset);
        let value = w.share_usd(asset, shares).0;
        let paid_before = usdc_of(&w, &liquidator.pubkey());
        let meta = w.liquidate(&liquidator, m).unwrap_or_else(|e| panic!("{asset:?} liquidation: {:#?}", e.meta.logs));
        let repaid = paid_before - usdc_of(&w, &liquidator.pubkey());
        let seized = w.v.shares(asset, liquidator.pubkey());
        assert_eq!(w.debt_shares(m), 0, "{asset:?}: the debt is repaid");
        assert!(seized > 0 && seized <= shares, "{asset:?}: {seized} of {shares} shares taken");
        let out = exit(&mut w, &liquidator, asset);
        eprintln!(
            "[{}] ${value:.2} of shares on $10,000 of debt: repaid ${:.2}, took {:.2} shares, left the vault with ${:.2} ({} CU)",
            asset.symbol(),
            repaid as f64 / 1e6,
            seized as f64 / 1e6,
            out as f64 / 1e6,
            meta.compute_units_consumed,
        );
        assert!(out > repaid, "{asset:?}: the liquidator is paid more than it repaid");
    }
}

/// PHUSD, the token the vault's Phoenix account is held and settled in, loses its peg: the oracle values that account
/// (its margin, and the short, which Phoenix settles in PHUSD too) at PHUSD's price, while the vault itself counts
/// PHUSD at a dollar. The shares drop by the PHUSD half of the vault and the margin is liquidated.
#[test]
fn a_phusd_depeg_liquidates_a_margin_holding_eth_shares() {
    let mut w = World::new();
    let m = levered(&mut w, Asset::Eth);
    let liquidator = w.wallet(100_000 * UNIT);
    let shares = w.share_vault(&m, Asset::Eth);
    let (pegged, _) = w.share_usd(Asset::Eth, shares);
    // What the shares hold: the ETH at the index, and the Phoenix account's equity in PHUSD.
    let view = w.v.view(Asset::Eth);
    let part = shares as f64 / view.supply as f64;
    let phoenix = (view.collateral_usd + view.upnl_usd + view.funding_usd) * part;
    let held = view.nav_usd * part - phoenix;
    for (phusd, liquidatable) in [(0.8, false), (0.5, true)] {
        w.set_phusd(phusd);
        let (value, _) = w.share_usd(Asset::Eth, shares);
        let expected = held + phoenix * phusd;
        eprintln!("[ETH] shares at PHUSD ${phusd:.2}: ${value:.2} (ETH ${held:.2} + Phoenix ${phoenix:.2} x {phusd})");
        assert!(value <= expected && value > expected * 0.999, "PHUSD at {phusd}: ${value}, expected ${expected}");
        assert!(value < pegged);
        assert_eq!(w.liquidate(&liquidator, &m).is_ok(), liquidatable, "${value:.2} against $10,000 at 1.1");
    }
    assert_eq!(w.debt_shares(&m), 0);
    let out = exit(&mut w, &liquidator, Asset::Eth);
    assert!(out > 0);
}
