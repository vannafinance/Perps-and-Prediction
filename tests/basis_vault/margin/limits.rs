//! How big a margin's vault call is. Solana locks at most 64 accounts per transaction (mainnet has not raised it), and
//! a margin's call carries the vault's accounts, Phoenix's, the swap route's and, for every vault whose shares the
//! margin holds, the accounts the oracle prices it from. With Jupiter's real routes (snapshotted from mainnet) a call
//! into one vault fits; each other vault the margin holds adds about seven.
use crate::env::Asset;
use crate::world::*;
use vanna_hedging_vault::swap::Sell;

#[test]
fn a_margins_call_into_one_vault_fits_a_transaction_with_real_routes() {
    let mut w = World::new();
    w.v.use_jupiter();
    // `use_jupiter` moves Phoenix to the routes' prices; the index follows.
    for asset in Asset::ALL {
        let mid = (w.v.jupiter_price(asset, Sell::Usdc) + w.v.jupiter_price(asset, Sell::Asset)) / 2.0;
        w.post_index(asset, (mid * 1_000.0).round() / 1_000.0);
    }
    for asset in Asset::ALL {
        let m = w.margin(20_000 * UNIT);
        let call = w.deposit_call(&m, asset, 2_000 * UNIT, 0);
        let mut ixs = w.prelude(&m, asset);
        ixs.push(w.ix_execute(&m, asset, &call));
        let deposit_locks = locked_accounts(&m.authority(), &ixs);
        let deposit = w.run(&m, asset, &call).unwrap_or_else(|e| panic!("{asset:?} deposit: {:#?}", e.meta.logs));
        let shares = w.share_vault(&m, asset);
        let call = w.withdraw_call(&m, asset, shares, 0);
        let mut ixs = w.prelude(&m, asset);
        ixs.push(w.ix_execute(&m, asset, &call));
        let withdraw_locks = locked_accounts(&m.authority(), &ixs);
        let withdraw = w.run(&m, asset, &call).unwrap_or_else(|e| panic!("{asset:?} withdraw: {:#?}", e.meta.logs));
        eprintln!(
            "[{}] real route: deposit {deposit_locks} accounts, {} CU; withdraw {withdraw_locks} accounts, {} CU",
            asset.symbol(),
            deposit.compute_units_consumed,
            withdraw.compute_units_consumed
        );
        assert!(deposit_locks <= ACCOUNT_LOCK_LIMIT && withdraw_locks <= ACCOUNT_LOCK_LIMIT);
        assert!(deposit.compute_units_consumed < 1_000_000 && withdraw.compute_units_consumed < 1_000_000);
    }
}

/// With the mock route (15 accounts, fewer than Jupiter's), a margin holding one vault's shares can call a second
/// vault, and a third is past the limit: the client keeps a margin in one vault at a time, or moves shares out first.
#[test]
fn each_vault_a_margin_holds_adds_its_oracle_accounts() {
    let mut w = World::new();
    let m = w.margin(30_000 * UNIT);
    let mut sizes = Vec::new();
    for asset in [Asset::Eth, Asset::Btc, Asset::Sol] {
        let call = w.deposit_call(&m, asset, 10_000 * UNIT, 0);
        let mut ixs = w.prelude(&m, asset);
        ixs.push(w.ix_execute(&m, asset, &call));
        let locks = locked_accounts(&m.authority(), &ixs);
        sizes.push(locks);
        eprintln!("deposit into {} holding {} vaults: {locks} accounts", asset.symbol(), w.held(&m).len());
        if locks > ACCOUNT_LOCK_LIMIT {
            break;
        }
        w.run(&m, asset, &call).unwrap();
    }
    assert!(sizes[0] <= ACCOUNT_LOCK_LIMIT && sizes[1] <= ACCOUNT_LOCK_LIMIT);
    assert!(sizes[1] > sizes[0]);
    // The core's own calls stay small: borrowing against two vaults' shares, and moving them out.
    w.borrow(&m, 1_000 * UNIT).unwrap();
    w.withdraw_shares(&m, Asset::Btc, w.share_vault(&m, Asset::Btc)).unwrap();
}
