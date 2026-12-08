//! Regression tests for the follow-up to the round-2 fixes (2026-11-16): an independent review
//! of the fixes found exits and keeper swaps they made worse. Each test asserts what the vault
//! must do, so it fails if one of those regressions comes back.
//! Run: `cargo test -p vanna_hedging_vault --test audit_round2_v5 -- --nocapture`.
#![allow(clippy::result_large_err, dead_code, unused_imports)]

#[path = "../env.rs"]
mod env;

use anchor_lang::prelude::Pubkey;
use anchor_lang::solana_program::instruction::{AccountMeta, Instruction};
use env::*;
use litesvm::types::TransactionMetadata;
use phoenix_rise_ix::hawkeye::ViewMarginReturn;
use phoenix_rise_ix::native_sol::{create_sync_native_ix, SyncNativeParams};
use vanna_hedging_vault::state::Withdrawn;
use vanna_hedging_vault::instructions::VaultParams;

// ------------------------------------------------------------------ helpers

type Sent = Result<TransactionMetadata, Vec<String>>;

fn expect<T>(result: Result<T, Vec<String>>) -> T {
    result.unwrap_or_else(|logs| panic!("{}", logs.join("\n")))
}

fn refused_with(result: &Sent, error: &str) -> bool {
    matches!(result, Err(logs) if logs.iter().any(|l| l.contains(error)))
}

/// The keeper limits the vaults launch with (20 bps band, $50,000 a day); open-interest share
/// lifted because the fixture market has no other open interest.
fn launch_params(asset: Asset) -> VaultParams {
    VaultParams {
        max_oi_share_bps: 10_000,
        ..mainnet_params(asset)
    }
}

/// A holder's claim on the vault at the current mark, in USD.
fn claim(env: &mut Env, asset: Asset, owner: Pubkey) -> f64 {
    let v = env.view(asset);
    v.nav_usd * env.shares(asset, owner) as f64 / v.supply as f64
}

/// Effective collateral as a share of the short's notional, both at the mark.
fn margin_ratio(env: &mut Env, asset: Asset) -> f64 {
    let m: ViewMarginReturn = env.view_margin(asset);
    let v = env.view(asset);
    let lot = 10f64.powi(-(env.vault(asset).base_lot_decimals as i32));
    let short = (-v.position_lots) as f64 * lot * v.mark_usd;
    m.effective_collateral_quote_lots as f64 / USDC as f64 / short
}

/// What one withdrawal paid out, at the mark: USDC received plus any asset paid in kind.
fn paid_usd(meta: &TransactionMetadata) -> f64 {
    let w = &events::<Withdrawn>(meta)[0];
    usd(w.payout_usd)
}

/// The fair USDC for `units` of the asset at the mark.
fn fair_usdc(env: &mut Env, asset: Asset, units: u64) -> u64 {
    let price = env.mark_price(asset).value as u128;
    let scale = 10u128.pow(env.vault(asset).decimals as u32);
    (units as u128 * price / scale) as u64
}

/// The keeper takes `units` of the vault's asset for their fair USDC (+1 for rounding).
fn keeper_buys(env: &mut Env, asset: Asset, units: u64) -> Sent {
    let usdc = fair_usdc(env, asset, units) + 1;
    let keeper = env.keeper;
    env.mint_usdc(keeper, usdc);
    env.rebalance(asset, false, units, usdc)
}

/// The keeper sells `units` of the asset to the vault for their fair USDC (-1 for rounding).
fn keeper_sells(env: &mut Env, asset: Asset, units: u64) -> Sent {
    let usdc = fair_usdc(env, asset, units).saturating_sub(1);
    let keeper = env.keeper;
    env.mint_asset(asset, keeper, units);
    env.rebalance(asset, true, units, usdc)
}

/// A plain System Program transfer, which anyone can send to any account.
fn send_lamports(env: &mut Env, from_seed: &str, to: Pubkey, lamports: u64) {
    let from = env.ctx.signer_pubkey(from_seed);
    let mut data = vec![2, 0, 0, 0];
    data.extend_from_slice(&lamports.to_le_bytes());
    let ix = Instruction {
        program_id: anchor_lang::system_program::ID,
        accounts: vec![AccountMeta::new(from, true), AccountMeta::new(to, false)],
        data,
    };
    expect(env.send(from_seed, vec![ix], "send lamports"));
}

/// SOL donated to the SOL vault's Phoenix account and counted by Phoenix's `SyncNative`.
fn donate_sol(env: &mut Env, from_seed: &str, lamports: u64) {
    let trader = env.sol.trader;
    send_lamports(env, from_seed, trader, lamports);
    let params = SyncNativeParams::builder()
        .trader_account(trader)
        .global_trader_index(env.gti.clone())
        .active_trader_buffer(env.atb.clone())
        .build()
        .unwrap();
    let ix: Instruction = create_sync_native_ix(params).unwrap().into();
    expect(env.send(from_seed, vec![ix], "sync native"));
}

/// Hedge lots for `units` of the asset, as the program rounds them (half a lot up).
fn lots_for(env: &Env, asset: Asset, units: u64) -> i64 {
    let v = env.vault(asset);
    let per_lot = 10u64.pow(v.decimals as u32) / 10u64.pow(v.base_lot_decimals as u32);
    ((units + per_lot / 2) / per_lot) as i64
}

// ------------------------------------------------------------------ B-08 follow-up

/// B-08 follow-up: the first fix capped a SOL-vault exit at the SOL the others' margin could
/// spare, so after a rally a whale's exit took less than its claim and pushed the rest of its
/// claim (and everyone else's) behind the same floor. A leaver who sells now repays their share
/// of the vault's USDC debt out of the sale (all it can, when Phoenix holds part of the SOL
/// back): the whale takes its whole claim in two transactions, those who stay keep their
/// margin ratio, and the small holder, the last one in, then takes theirs too.
#[test]
fn b08_after_a_whale_exit_the_small_holder_still_takes_their_claim() {
    let mut env = Env::new();
    let whale = env.add_user("whale", 10 * SOL);
    let small = env.add_user("small", 10 * SOL);
    expect(env.deposit(Asset::Sol, "whale", 13_500 * USDC));
    expect(env.deposit(Asset::Sol, "small", 1_500 * USDC));
    env.move_price(Asset::Sol, 200.0);
    let ratio_before = margin_ratio(&mut env, Asset::Sol);
    let whale_claim = claim(&mut env, Asset::Sol, whale);
    let small_claim = claim(&mut env, Asset::Sol, small);

    // Phoenix checks the margin when the SOL leaves, before the sale repays any debt, so the
    // whale's first transaction moves only part of its SOL; that sale then repays all the debt
    // it can, and a second transaction takes the rest. Only the shares paid for are burned, so
    // the wait costs it nothing.
    let mut whale_paid = 0.0;
    let mut exits = 0;
    let mut ratios = vec![ratio_before];
    while env.shares(Asset::Sol, whale) > 0 && exits < 3 {
        let shares = env.shares(Asset::Sol, whale);
        let meta = expect(env.withdraw(Asset::Sol, "whale", shares));
        whale_paid += paid_usd(&meta);
        exits += 1;
        ratios.push(margin_ratio(&mut env, Asset::Sol));
        eprintln!(
            "[B-08] whale exit {exits}: paid ${:.2} so far ({:.2}% of its ${whale_claim:.2} claim), {} shares left; margin ratio {:.2}%",
            whale_paid,
            whale_paid / whale_claim * 100.0,
            env.shares(Asset::Sol, whale),
            ratios.last().unwrap() * 100.0
        );
    }
    let whale_left = env.shares(Asset::Sol, whale);
    env.print(Asset::Sol, "after the whale's exits at $200");

    // The small holder, now the last one in, leaves the same way: it repays the debt too, so
    // the SOL Phoenix held back for the debt follows in the next transaction.
    let mut small_paid = 0.0;
    let mut small_exits = 0;
    while env.shares(Asset::Sol, small) > 0 && small_exits < 4 {
        let shares = env.shares(Asset::Sol, small);
        small_paid += paid_usd(&expect(env.withdraw(Asset::Sol, "small", shares)));
        small_exits += 1;
        eprintln!(
            "[B-08] small exit {small_exits}: paid ${small_paid:.2} so far ({:.2}% of its ${small_claim:.2} claim), {} shares left",
            small_paid / small_claim * 100.0,
            env.shares(Asset::Sol, small)
        );
    }
    let small_left = env.shares(Asset::Sol, small);
    let end = env.print(Asset::Sol, "after everyone left");

    assert!(
        whale_left == 0 && exits <= 2,
        "the whale is out within two transactions ({exits} sent, {whale_left} shares left)"
    );
    assert!(
        small_left == 0 && small_exits <= 2,
        "the last holder is out within two transactions ({small_exits} sent, {small_left} shares left)"
    );
    assert!(end.nav_usd < 1.0, "nothing of value stays behind: NAV ${:.2}", end.nav_usd);
    assert!(
        whale_paid >= whale_claim * 0.99,
        "the whale is paid ${whale_paid:.2} of a ${whale_claim:.2} claim"
    );
    for (i, r) in ratios.iter().enumerate().skip(1) {
        assert!(
            *r >= ratio_before * 0.99,
            "after the whale's exit {i} the rest keep their margin ratio: {:.2}% -> {:.2}%",
            ratio_before * 100.0,
            r * 100.0
        );
    }
    assert!(
        small_paid >= small_claim * 0.98,
        "after the whale's exit the small holder is paid ${small_paid:.2} of a ${small_claim:.2} claim"
    );
}

// ------------------------------------------------------------------ keeper swaps

/// A keeper swap re-hedges no more than the asset it moved. With the ETH vault holding 20 ETH
/// nobody hedged ($70,000, more than the $15,000 left in the day's keeper bucket), a 1 ETH swap
/// either way still goes through, moves the short by at most its own lots and toward the
/// hedge, never opens a long, and counts only its own fair value in the bucket. A re-hedge
/// alone then closes the rest of the gap.
#[test]
fn a_standing_imbalance_does_not_block_a_keeper_swap() {
    let mut env = Env::new();
    env.update_vault(Asset::Eth, launch_params(Asset::Eth));
    env.setup_keeper_accounts();
    env.add_user("carol", 10 * SOL);
    expect(env.deposit(Asset::Eth, "carol", 35_000 * USDC));
    // The keeper takes all the vault's ETH ($35,000 of the $50,000 bucket): the short closes.
    let units = env.view(Asset::Eth).asset_units;
    expect(keeper_buys(&mut env, Asset::Eth, units));
    let unwound = env.print(Asset::Eth, "keeper takes all the ETH");
    assert_eq!(unwound.position_lots, 0);
    // 20 ETH arrives with no hedge (a donation; or a short Phoenix liquidated or deleveraged).
    let keeper = env.keeper;
    let keeper_seed = env.keeper_seed();
    env.mint_asset(Asset::Eth, keeper, 20 * ETH);
    env.donate_asset(Asset::Eth, keeper_seed, 20 * ETH);
    let gap = env.print(Asset::Eth, "20 ETH donated, unhedged");

    let one = lots_for(&env, Asset::Eth, ETH);
    let mut lines = Vec::new();
    for (label, sell_to_vault) in [("keeper takes 1 ETH", false), ("keeper sells 1 ETH", true)] {
        let before = env.view(Asset::Eth);
        let window_before = env.basis_vault(Asset::Eth).rebalance_window_usd;
        let fair = fair_usdc(&mut env, Asset::Eth, ETH);
        let r = match sell_to_vault {
            true => keeper_sells(&mut env, Asset::Eth, ETH),
            false => keeper_buys(&mut env, Asset::Eth, ETH),
        };
        let after = env.view(Asset::Eth);
        let window_after = env.basis_vault(Asset::Eth).rebalance_window_usd;
        let target = lots_for(&env, Asset::Eth, after.asset_units);
        let moved = (after.position_lots - before.position_lots).abs();
        let gap_before = (lots_for(&env, Asset::Eth, before.asset_units) + before.position_lots).abs();
        let gap_after = (target + after.position_lots).abs();
        lines.push(format!(
            "{label}: {}; short {} -> {} lots (1 ETH = {one} lots), gap {gap_before} -> {gap_after} lots; bucket ${:.2} -> ${:.2} (swap fair ${:.2})",
            if r.is_ok() { "OK" } else { "REFUSED" },
            -before.position_lots,
            -after.position_lots,
            usd(window_before),
            usd(window_after),
            usd(fair)
        ));
        eprintln!("{}", lines.last().unwrap());
        if let Err(logs) = &r {
            panic!("{label} was refused with a standing imbalance:\n{}", logs.join("\n"));
        }
        assert!(moved <= one, "{label}: the short moved {moved} lots, more than the swap's {one}");
        assert!(after.position_lots <= 0, "{label}: the vault went long");
        assert!(gap_after <= gap_before, "{label}: the hedge moved away from the asset held");
        let counted = usd(window_after) - usd(window_before);
        assert!(
            counted <= usd(fair) * 1.01,
            "{label}: the bucket counted ${counted:.2} for a ${:.2} swap",
            usd(fair)
        );
    }

    // A re-hedge alone closes the rest of the gap.
    expect(env.rebalance(Asset::Eth, true, 0, 0));
    let end = env.print(Asset::Eth, "hedge-only rebalance");
    let target = lots_for(&env, Asset::Eth, end.asset_units);
    eprintln!(
        "short {} lots before the swaps, {} at the end; the asset held needs {target}",
        -gap.position_lots,
        -end.position_lots
    );
    assert!((target + end.position_lots).abs() <= 1, "the re-hedge closes the gap");
}

// ------------------------------------------------------------------ B-18 follow-up

/// B-18 follow-up: the first fix took no asset from any exit whose part of the short rounded to
/// zero lots. In a vault holding far more asset than its short hedges, that is every small
/// holder: a 2% holder's part of 20 short lots rounds to 0, while their part of the asset is
/// about 0.2 ETH. Their asset must still leave with them.
#[test]
fn b18_an_under_hedged_vault_still_pays_a_small_holder_their_asset() {
    let mut env = Env::new();
    env.update_vault(Asset::Eth, launch_params(Asset::Eth));
    env.setup_keeper_accounts();
    env.add_user("alice", 10 * SOL);
    let dave = env.add_user("dave", 10 * SOL);
    expect(env.deposit(Asset::Eth, "alice", 34_300 * USDC));
    expect(env.deposit(Asset::Eth, "dave", 700 * USDC));
    // The keeper takes all but 20 lots' worth of ETH, then 10 ETH arrives unhedged.
    let start = env.view(Asset::Eth);
    let per_lot = 10u64.pow(env.eth.decimals as u32) / 10u64.pow(env.eth.base_lot_decimals as u32);
    let keep = 20 * per_lot;
    expect(keeper_buys(&mut env, Asset::Eth, start.asset_units - keep));
    let keeper = env.keeper;
    let keeper_seed = env.keeper_seed();
    env.mint_asset(Asset::Eth, keeper, 10 * ETH);
    env.donate_asset(Asset::Eth, keeper_seed, 10 * ETH);
    let v = env.print(Asset::Eth, "20 short lots, ~10 ETH held");
    let dave_part = v.asset_units as u128 * env.shares(Asset::Eth, dave) as u128 / v.supply as u128;
    let dave_claim = claim(&mut env, Asset::Eth, dave);
    eprintln!(
        "dave's part: {:.4} ETH ({} lots) of the asset, {:.2} of the {} short lots; claim ${dave_claim:.2}",
        dave_part as f64 / ETH as f64,
        lots_for(&env, Asset::Eth, dave_part as u64),
        -v.position_lots as f64 * env.shares(Asset::Eth, dave) as f64 / v.supply as f64,
        -v.position_lots
    );

    let shares = env.shares(Asset::Eth, dave);
    let meta = expect(env.withdraw(Asset::Eth, "dave", shares));
    let w = &events::<Withdrawn>(&meta)[0];
    let after = env.print(Asset::Eth, "dave withdraws everything");
    eprintln!(
        "dave: sold {:.4} ETH, paid ${:.2} of a ${dave_claim:.2} claim; short {} -> {} lots",
        w.asset_sold as f64 / ETH as f64,
        usd(w.usdc_out),
        -v.position_lots,
        -after.position_lots
    );
    assert!(
        w.asset_sold as u128 >= dave_part * 99 / 100,
        "dave's {:.4} ETH stays behind: only {:.4} left with him",
        dave_part as f64 / ETH as f64,
        w.asset_sold as f64 / ETH as f64
    );
    assert!(usd(w.usdc_out) >= dave_claim * 0.98, "dave is paid his claim");
}

// ------------------------------------------------------------------ exit_in_kind

/// `exit_in_kind`, token vault: refused while the vault holds a position; once it holds none,
/// the leaver takes exactly `shares / supply` of the vault's tokens and of its USDC collateral,
/// and a leaver with no token account for their part of the tokens is refused.
#[test]
fn exit_in_kind_pays_a_token_vaults_part_in_tokens_and_usdc() {
    let mut env = Env::new();
    env.update_vault(Asset::Eth, launch_params(Asset::Eth));
    env.setup_keeper_accounts();
    let carol = env.add_user("carol", 10 * SOL);
    let dave = env.add_user("dave", 10 * SOL);
    expect(env.deposit(Asset::Eth, "carol", 21_000 * USDC));
    expect(env.deposit(Asset::Eth, "dave", 14_000 * USDC));
    let half = env.shares(Asset::Eth, dave) / 2;
    let ix = env.exit_in_kind_ix(Asset::Eth, dave, half, true);
    let open = env.send("dave", vec![ix], "exit in kind, position open");
    assert!(refused_with(&open, "PositionOpen"), "refused while the short is open");

    // The keeper takes all the ETH (the short closes), then 2 ETH arrives.
    let units = env.view(Asset::Eth).asset_units;
    expect(keeper_buys(&mut env, Asset::Eth, units));
    let keeper = env.keeper;
    let keeper_seed = env.keeper_seed();
    env.mint_asset(Asset::Eth, keeper, 2 * ETH);
    env.donate_asset(Asset::Eth, keeper_seed, 2 * ETH);
    let v = env.print(Asset::Eth, "no position; 2 ETH and USDC");
    assert_eq!(v.position_lots, 0);

    // Without a token account for the ETH the exit is refused, and nothing moves.
    let ix = env.exit_in_kind_ix(Asset::Eth, dave, half, false);
    let r = env.send("dave", vec![ix], "exit in kind, no asset account");
    assert!(refused_with(&r, "InvalidTokenAccount"), "refused without a token account");

    let eth_mint = env.eth.asset_mint;
    env.create_ata("dave", dave, eth_mint);
    let supply = env.view(Asset::Eth).supply;
    let tokens = env.token_at(&env.eth.vault_asset.unwrap());
    let collateral = (v.collateral_usd * USDC as f64).round() as u64;
    let usdc0 = env.usdc(dave);
    let shares0 = env.shares(Asset::Eth, dave);
    let ix = env.exit_in_kind_ix(Asset::Eth, dave, half, true);
    expect(env.send("dave", vec![ix], "exit in kind"));
    let got_eth = env.asset_balance(Asset::Eth, dave);
    let got_usdc = env.usdc(dave) - usdc0;
    let want_eth = (tokens as u128 * half as u128 / supply as u128) as u64;
    let want_usdc = (collateral as u128 * half as u128 / supply as u128) as u64;
    eprintln!(
        "dave exits {half} of {supply} shares: {:.6} ETH (want {:.6}), ${:.6} USDC (want ${:.6})",
        got_eth as f64 / ETH as f64,
        want_eth as f64 / ETH as f64,
        usd(got_usdc),
        usd(want_usdc)
    );
    assert_eq!(got_eth, want_eth, "dave takes his part of the tokens");
    assert!(got_usdc.abs_diff(want_usdc) <= 1, "dave takes his part of the USDC");
    assert_eq!(env.shares(Asset::Eth, dave), shares0 - half, "exactly the shares asked are burned");
    let _ = carol;
}

/// `exit_in_kind`, SOL vault: once the vault holds no position, the leaver takes their part of
/// the SOL in its Phoenix account (to their wallet) and of its USDC collateral.
#[test]
fn exit_in_kind_pays_the_sol_vaults_part_in_sol_and_usdc() {
    let mut env = Env::new();
    env.setup_keeper_accounts();
    let carol = env.add_user("carol", 10 * SOL);
    env.add_user("mallory", 10 * SOL);
    expect(env.deposit(Asset::Sol, "carol", 1_500 * USDC));
    let half = env.shares(Asset::Sol, carol) / 2;
    let ix = env.exit_in_kind_ix(Asset::Sol, carol, half, false);
    let open = env.send("carol", vec![ix], "exit in kind, position open");
    assert!(refused_with(&open, "PositionOpen"), "refused while the short is open");

    // The keeper takes all the SOL (the short closes), then 1 SOL arrives in Phoenix.
    let units = env.view(Asset::Sol).asset_units;
    expect(keeper_buys(&mut env, Asset::Sol, units));
    donate_sol(&mut env, "mallory", SOL);
    let v = env.print(Asset::Sol, "no position; 1 SOL and USDC");
    assert_eq!(v.position_lots, 0);

    let supply = v.supply;
    let collateral = (v.collateral_usd * USDC as f64).round() as u64;
    let lamports0 = env.ctx.svm.get_balance(&carol).unwrap();
    let usdc0 = env.usdc(carol);
    let shares0 = env.shares(Asset::Sol, carol);
    let ix = env.exit_in_kind_ix(Asset::Sol, carol, half, false);
    expect(env.send("carol", vec![ix], "exit in kind"));
    let got_sol = env.ctx.svm.get_balance(&carol).unwrap() as i128 - lamports0 as i128;
    let got_usdc = env.usdc(carol) - usdc0;
    let want_sol = (v.asset_units as u128 * half as u128 / supply as u128) as i128;
    let want_usdc = (collateral as u128 * half as u128 / supply as u128) as u64;
    eprintln!(
        "carol exits {half} of {supply} shares: {:.6} SOL net of the fee (want {:.6}), ${:.6} USDC (want ${:.6})",
        got_sol as f64 / SOL as f64,
        want_sol as f64 / SOL as f64,
        usd(got_usdc),
        usd(want_usdc)
    );
    // The transaction fee comes out of carol's lamports.
    assert!((want_sol - got_sol).abs() <= 10_000, "carol takes her part of the SOL");
    assert!(got_usdc.abs_diff(want_usdc) <= 1, "carol takes her part of the USDC");
    assert_eq!(env.shares(Asset::Sol, carol), shares0 - half, "exactly the shares asked are burned");
}
