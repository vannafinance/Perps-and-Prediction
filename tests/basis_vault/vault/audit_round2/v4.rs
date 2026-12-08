//! Round-2 audit finding tests (2026-11-16), `vanna_hedging_vault` @ 71ccf71, verifier V4.
//! Each test asserts what a correct program must do, so it fails while its finding is open.
//! Run: `cargo test -p vanna_hedging_vault --test audit_round2_v4 -- --nocapture`.
#![allow(clippy::result_large_err, dead_code, unused_imports)]

#[path = "../env.rs"]
mod env;

use anchor_lang::prelude::{Clock, Pubkey};
use anchor_lang::solana_program::instruction::{AccountMeta, Instruction};
use env::*;
use litesvm::types::TransactionMetadata;
use phoenix_rise_ix::hawkeye::{
    create_hawkeye_view_margin_for_asset_ix, create_hawkeye_view_margin_ix, decode_hawkeye_return,
    HawkeyeTraderViewAccounts, ViewAssetReturn, ViewMarginReturn,
};
use phoenix_rise_ix::native_sol::{create_sync_native_ix, SyncNativeParams};
use phoenix_rise_litesvm_test::{decode_fixture_instruction, parse_pubkey};
use vanna_hedging_vault::state::{Deposited, Withdrawn};
use vanna_hedging_vault::instructions::VaultParams;
use vanna_hedging_vault::phoenix::{HAWKEYE_ID, PHOENIX_GLOBAL_CONFIG, PHOENIX_PROGRAM_ID};
use vanna_hedging_vault::swap::Sell;

// ------------------------------------------------------------------ helpers

type Sent = Result<TransactionMetadata, Vec<String>>;

fn expect<T>(result: Result<T, Vec<String>>) -> T {
    result.unwrap_or_else(|logs| panic!("{}", logs.join("\n")))
}

/// The innermost failing program and the log lines just before it, plus Anchor's error line.
fn why(logs: &[String]) -> String {
    let mut picked: Vec<String> = Vec::new();
    if let Some(i) = logs.iter().position(|l| l.contains(" failed")) {
        for l in &logs[i.saturating_sub(2)..=i] {
            picked.push(l.chars().take(220).collect());
        }
    }
    for l in logs.iter().filter(|l| l.contains("AnchorError")) {
        picked.push(l.chars().take(220).collect());
    }
    if picked.is_empty() {
        picked = logs.iter().rev().take(4).cloned().collect();
    }
    picked.join(" | ")
}

fn outcome(result: &Sent) -> String {
    match result {
        Ok(meta) => match events::<Withdrawn>(meta).first() {
            Some(w) => format!(
                "OK: paid ${:.2} USDC, burned {:.4} shares, sold {} asset units",
                usd(w.usdc_out),
                usd(w.shares),
                w.asset_sold
            ),
            None => "OK".to_string(),
        },
        Err(logs) => format!("REVERTED: {}", why(logs)),
    }
}

/// Offset of `asset`'s slot in Phoenix's perp asset map (`phoenix-rise-accounts` 0.6.12: a
/// 48-byte header, then 1,584-byte slots of a 16-byte symbol and the 1,568-byte metadata).
fn map_slot(env: &Env, asset: Asset) -> usize {
    let data = env.ctx.account_data(&env.perp_asset_map);
    let slots = u32::from_le_bytes(data[32..36].try_into().unwrap()) as usize;
    let id = env.vault(asset).asset_id;
    (0..slots)
        .map(|slot| 48 + slot * 1_584)
        .find(|at| {
            let low = u16::from_le_bytes(data[at + 960..at + 962].try_into().unwrap()) as u32;
            let high = u16::from_le_bytes(data[at + 964..at + 966].try_into().unwrap()) as u32;
            low | high << 16 == id
        })
        .expect("market in the perp asset map")
}

/// Slot offsets (from the slot start), checked against `PerpAssetMetadataLayout`:
/// mark price ticks (`PriceComponent.mark_price.price.ticks`), `finalized_mark_price`,
/// `short_map_metadata.is_tombstoned`, `static_market_params.asset_id_{lower,upper}_bytes`.
const SLOT_MARK_TICKS: usize = 16 + 16 + 8;
const SLOT_FINALIZED_MARK: usize = 1_456;
const SLOT_TOMBSTONED: usize = 1_466;
const SLOT_ASSET_ID_LOW: usize = 960;
const SLOT_ASSET_ID_HIGH: usize = 964;

fn read_u64(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}

fn patch_account(env: &mut Env, key: Pubkey, f: impl FnOnce(&mut Vec<u8>)) {
    let mut account = env.ctx.svm.get_account(&key).unwrap();
    f(&mut account.data);
    env.ctx.svm.set_account(key, account).unwrap();
}

fn save(env: &Env, key: Pubkey) -> solana_account::Account {
    env.ctx.svm.get_account(&key).unwrap()
}

fn restore(env: &mut Env, key: Pubkey, account: solana_account::Account) {
    env.ctx.svm.set_account(key, account).unwrap();
}

fn pad<T>(mut data: Vec<u8>) -> Vec<u8> {
    data.resize(std::mem::size_of::<T>(), 0);
    data
}

fn view_accounts(env: &Env, trader: Pubkey) -> HawkeyeTraderViewAccounts {
    HawkeyeTraderViewAccounts {
        phoenix_program_id: PHOENIX_PROGRAM_ID,
        global_config: PHOENIX_GLOBAL_CONFIG,
        global_trader_index: env.gti.clone(),
        active_trader_buffer: env.atb.clone(),
        perp_asset_map: env.perp_asset_map,
        trader,
    }
}

/// Hawkeye's `ViewMarginForAsset` for the vault, as the vault calls it, without panicking.
fn try_view_asset(env: &mut Env, asset: Asset) -> Result<ViewAssetReturn, Vec<String>> {
    let v = env.vault(asset).clone();
    let ix = create_hawkeye_view_margin_for_asset_ix(view_accounts(env, v.trader), v.asset_id);
    let admin = env.admin_seed();
    match env
        .ctx
        .try_send_instructions_with_metadata(vec![ix.into()], admin)
    {
        Ok(meta) => Ok(decode_hawkeye_return(
            &pad::<ViewAssetReturn>(meta.return_data.data),
            "view_margin_for_asset",
        )
        .unwrap()),
        Err(failed) => Err(failed.meta.logs),
    }
}

/// Phoenix's authority sets the vault trader's capabilities the way `Env::onboard` does, with
/// `DepositCollateral` (toggle target 4) on or off. Toggles are (target u8, enable bool) pairs
/// after the 8-byte discriminator and the 4-byte vector length.
fn set_capabilities(env: &mut Env, trader: Pubkey, deposit: bool) {
    let taker = env.ctx.actor("taker0");
    let template = env
        .ctx
        .fixture
        .setup_transactions
        .iter()
        .flat_map(|t| t.instructions.iter())
        .find(|ix| ix.name == "enableTaker0TraderCapabilities")
        .expect("capability template")
        .clone();
    let mut ix = decode_fixture_instruction(&template).unwrap();
    let taker_trader = parse_pubkey(&taker.trader_account).unwrap();
    for meta in ix.accounts.iter_mut() {
        if meta.pubkey == taker_trader {
            meta.pubkey = trader;
        }
    }
    for pair in ix.data[12..].chunks_mut(2) {
        if pair[0] == 4 {
            pair[1] = deposit as u8;
        }
    }
    env.ctx
        .send_instructions(vec![ix], "payer", "set vault capabilities");
}

/// The trader header's capability flags (`TraderState.flags`, offset 96) and
/// `last_deposit_slot` (offset 192) (`phoenix-rise-accounts` `TraderHeader`, 224 bytes).
fn trader_flags(env: &Env, trader: Pubkey) -> u32 {
    let data = env.ctx.account_data(&trader);
    u32::from_le_bytes(data[96..100].try_into().unwrap())
}

fn last_deposit_slot(env: &Env, trader: Pubkey) -> u64 {
    read_u64(&env.ctx.account_data(&trader), 192)
}

fn slot(env: &Env) -> u64 {
    env.ctx.svm.get_sysvar::<Clock>().slot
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
    expect(env.send(from_seed, vec![ix], "donate lamports"));
}

/// Phoenix's permissionless `SyncNative` on any trader account.
fn phoenix_sync_native(env: &mut Env, payer_seed: &str, trader: Pubkey) -> Sent {
    let params = SyncNativeParams::builder()
        .trader_account(trader)
        .global_trader_index(env.gti.clone())
        .active_trader_buffer(env.atb.clone())
        .build()
        .unwrap();
    let ix: Instruction = create_sync_native_ix(params).unwrap().into();
    env.send(payer_seed, vec![ix], "sync native")
}

/// Margin numbers in USD.
struct MarginView {
    effective: f64,
    initial: f64,
    maintenance: f64,
    withdrawable: f64,
    liquidatable: u8,
    risk_tier: u8,
    risk_state: u8,
}

fn margin(env: &mut Env, asset: Asset) -> MarginView {
    let m: ViewMarginReturn = env.view_margin(asset);
    let q = |v: i64| v as f64 / USDC as f64;
    MarginView {
        effective: q(m.effective_collateral_quote_lots),
        initial: q(m.initial_margin_quote_lots as i64),
        maintenance: q(m.maintenance_margin_quote_lots as i64),
        withdrawable: q(m.withdrawable_collateral_quote_lots as i64),
        liquidatable: m.is_liquidatable,
        risk_tier: m.risk_tier,
        risk_state: m.risk_state,
    }
}

/// The short's notional in USD at the mark.
fn short_notional(env: &mut Env, asset: Asset) -> f64 {
    let v = env.view(asset);
    let lot = 10f64.powi(-(env.vault(asset).base_lot_decimals as i32));
    (-v.position_lots) as f64 * lot * v.mark_usd
}

// ------------------------------------------------------------------ B-06

/// Phoenix's map header counts tombstoned slots (`StableIndexedShortMapHeader.tombstones`,
/// account offset 36, after `slots_used` at 32).
fn bump_tombstones(d: &mut [u8]) {
    let n = u32::from_le_bytes(d[36..40].try_into().unwrap()) + 1;
    d[36..40].copy_from_slice(&n.to_le_bytes());
}

/// A withdrawal with no swap route, as the app sends it for a vault holding no asset (only USDC
/// on Phoenix leaves). `Env::withdraw` would first value the vault through Hawkeye off-chain.
fn withdraw_no_route(env: &mut Env, asset: Asset, seed: &str, shares: u64) -> Sent {
    let user = env.ctx.signer_pubkey(seed);
    let ix = env.withdraw_ix_with(asset, user, shares, 0, None);
    env.send(seed, vec![ix], "withdraw, no route")
}

/// B-06: every withdrawal snapshots through Phoenix `SyncNative` and Hawkeye
/// `ViewMarginForAsset`. When Phoenix delists the market (tombstones it after closing every
/// position, or deletes it) or stops the trader's deposits, a holder must still be able to take
/// out what is theirs.
///
/// Setup: alice and bob hold the BTC vault. Phoenix only tombstones a market with no open
/// interest, so the vault is first unwound the way the team would do it before a delisting
/// (the keeper buys all its BTC; the hedge closes the short): it then holds only USDC on
/// Phoenix, the simplest possible exit (no swap, no order). Phoenix-side states are then
/// written into the perp asset map / trader account, one at a time, restored in between.
#[test]
fn b06_a_delisted_market_still_lets_holders_exit() {
    let mut env = Env::new();
    env.setup_keeper_accounts();
    let alice = env.add_user("alice", 10 * SOL);
    env.add_user("bob", 10 * SOL);
    for seed in ["alice", "bob"] {
        expect(env.deposit(Asset::Btc, seed, 20_000 * USDC));
    }
    let start = env.print(Asset::Btc, "alice and bob deposit $20,000 each");
    let carol = env.add_user("carol", 10 * SOL);
    env.add_user("mallory", 10 * SOL);
    expect(env.deposit(Asset::Sol, "carol", 1_500 * USDC));

    // Unwind before the delisting: the keeper buys all the vault's BTC at the mark.
    let units = start.asset_units;
    let price = env.mark_price(Asset::Btc).value as u128;
    let usdc = (units as u128 * price / BTC as u128) as u64 + 1;
    let keeper = env.keeper;
    env.mint_usdc(keeper, usdc);
    expect(env.rebalance(Asset::Btc, false, units, usdc));
    let unwound = env.print(Asset::Btc, "keeper buys all BTC; short closed");
    assert_eq!(unwound.position_lots, 0, "no open position: Phoenix may tombstone");
    assert_eq!(unwound.asset_units, 0);

    let at = map_slot(&env, Asset::Btc);
    let map_key = env.perp_asset_map;
    let original_map = save(&env, map_key);
    let mark_ticks = read_u64(&original_map.data, at + SLOT_MARK_TICKS);
    let hawkeye_mark = try_view_asset(&mut env, Asset::Btc).unwrap().mark_price_ticks;
    eprintln!(
        "slot at {at}: mark ticks in the map {mark_ticks}, Hawkeye's mark {hawkeye_mark}, tombstoned byte {}, finalized mark {}",
        original_map.data[at + SLOT_TOMBSTONED],
        read_u64(&original_map.data, at + SLOT_FINALIZED_MARK)
    );

    let shares = env.shares(Asset::Btc, alice);
    let mut results: Vec<(&str, String, String, bool)> = Vec::new();
    let try_state = |env: &mut Env, label: &'static str, patch: &dyn Fn(&mut Vec<u8>)| {
        patch_account(env, map_key, |d| patch(d));
        let view = match try_view_asset(env, Asset::Btc) {
            Ok(v) => format!("Hawkeye OK (mark ticks {}, base lots {})", v.mark_price_ticks, v.base_lots),
            Err(logs) => format!("Hawkeye REVERTED: {}", why(&logs)),
        };
        // The rest of the map still parses: the ETH market reads as before.
        let eth = try_view_asset(env, Asset::Eth).map(|v| v.mark_price_ticks);
        let view = format!("{view}; ETH view in the same map: {}", match eth {
            Ok(t) => format!("OK (mark ticks {t})"),
            Err(l) => format!("REVERTED {}", why(&l)),
        });
        // Fixed: with no position on Phoenix, the price-free exit takes the holder's part in
        // kind (here USDC only: the vault holds no tokens) without Hawkeye or SyncNative.
        let user = env.ctx.signer_pubkey("alice");
        let ix = env.exit_in_kind_ix(Asset::Btc, user, shares / 10, false);
        let r = env.send("alice", vec![ix], "exit in kind");
        let ok = r.is_ok();
        let o = outcome(&r);
        eprintln!("[B-06] {label}\n        {view}\n        alice withdraws a tenth of her shares: {o}");
        // Put Phoenix's map back for the next state.
        restore(env, map_key, original_map.clone());
        (label, view, o, ok)
    };

    // (a) Tombstoned with a finalized mark, as Phoenix's TombstoneMarket leaves it.
    results.push(try_state(&mut env, "(a) tombstoned, finalized mark = last mark", &|d| {
        d[at + SLOT_TOMBSTONED] = 1;
        bump_tombstones(d);
        d[at + SLOT_FINALIZED_MARK..at + SLOT_FINALIZED_MARK + 8]
            .copy_from_slice(&mark_ticks.to_le_bytes());
    }));
    // (b) Tombstoned with no finalized mark.
    results.push(try_state(&mut env, "(b) tombstoned, no finalized mark", &|d| {
        d[at + SLOT_TOMBSTONED] = 1;
        bump_tombstones(d);
        d[at + SLOT_FINALIZED_MARK..at + SLOT_FINALIZED_MARK + 8].fill(0);
    }));
    // (c) Deleted (DeleteTombstonedMarket) or relisted under a new id: the vault's asset id
    // no longer resolves in the map.
    results.push(try_state(&mut env, "(c) deleted / relisted: asset id no longer listed", &|d| {
        d[at + SLOT_TOMBSTONED] = 1;
        bump_tombstones(d);
        d[at + SLOT_ASSET_ID_LOW..at + SLOT_ASSET_ID_LOW + 2].copy_from_slice(&0xFFFEu16.to_le_bytes());
        d[at + SLOT_ASSET_ID_HIGH..at + SLOT_ASSET_ID_HIGH + 2].copy_from_slice(&0xFFFFu16.to_le_bytes());
    }));
    // (d) Listed, but no mark (mark ticks 0).
    results.push(try_state(&mut env, "(d) listed, mark price 0", &|d| {
        d[at + SLOT_MARK_TICKS..at + SLOT_MARK_TICKS + 8].fill(0);
    }));

    // (e) The market is fine, but Phoenix stops the trader's deposits (CAN_DEPOSIT off,
    // CAN_WITHDRAW on), as in a wind-down: withdrawals still run SyncNative first. Then the
    // same with one lamport anyone sent to the trader account (SyncNative then has something
    // to count). On the BTC vault (USDC only now) and the SOL vault.
    for (asset, seed) in [(Asset::Btc, "alice"), (Asset::Sol, "carol")] {
        let trader = env.vault(asset).trader;
        let flags_before = trader_flags(&env, trader);
        set_capabilities(&mut env, trader, false);
        let flags_after = trader_flags(&env, trader);
        for donate in [false, true] {
            if donate {
                send_lamports(&mut env, "mallory", trader, 1);
            }
            let user = env.ctx.signer_pubkey(seed);
            let part = env.shares(asset, user) / 10;
            let r = if asset == Asset::Sol {
                let estimate = env.withdraw_estimate(asset, part);
                let route = env.route_for(asset, Sell::Asset, estimate);
                let ix = env.withdraw_ix_with(asset, user, part, 0, Some(route));
                env.send(seed, vec![ix], "withdraw")
            } else {
                let ix = env.exit_in_kind_ix(asset, user, part, false);
                env.send(seed, vec![ix], "exit in kind")
            };
            let o = outcome(&r);
            let label: &'static str = match (asset, donate) {
                (Asset::Btc, false) => "(e1) BTC trader's CAN_DEPOSIT cleared",
                (Asset::Btc, true) => "(e2) BTC trader's CAN_DEPOSIT cleared + 1 lamport sent to it",
                (_, false) => "(e3) SOL trader's CAN_DEPOSIT cleared",
                (_, true) => "(e4) SOL trader's CAN_DEPOSIT cleared + 1 lamport sent to it",
            };
            eprintln!(
                "[B-06] {label} (flags 0b{flags_before:b} -> 0b{flags_after:b}; CAN_WITHDRAW still set)\n        {seed} withdraws a tenth of their shares: {o}"
            );
            if donate && r.is_err() {
                // Take the uncounted lamport back out (test only) before the next state.
                let mut account = env.ctx.svm.get_account(&trader).unwrap();
                account.lamports -= 1;
                env.ctx.svm.set_account(trader, account).unwrap();
            }
            results.push((label, String::new(), o, r.is_ok()));
        }
        set_capabilities(&mut env, trader, true);
    }
    let _ = carol;

    // Control: with Phoenix as it was, the same withdrawal goes through.
    let control = env.withdraw(Asset::Btc, "alice", env.shares(Asset::Btc, alice));
    eprintln!("[B-06] control, Phoenix restored: {}", outcome(&control));
    assert!(control.is_ok(), "control withdrawal must work");

    // Residual: a vault that still holds a position (the SOL vault here) cannot use the
    // price-free exit, so while Phoenix bars its trader's deposits, a lamport sent to it makes
    // `SyncNative` fail and holds its withdrawals until Phoenix lifts the bar.
    let residual = |label: &str| label.starts_with("(e4)");
    for r in results.iter().filter(|r| !r.3 && residual(r.0)) {
        eprintln!("[B-06] residual, Phoenix-side: {} -> {}", r.0, r.2);
    }
    let stuck: Vec<String> = results
        .iter()
        .filter(|r| !r.3 && !residual(r.0))
        .map(|r| format!("{} -> {}", r.0, r.2))
        .collect();
    assert!(
        stuck.is_empty(),
        "B-06: holders of a USDC-only BTC vault (NAV ${:.2}, position 0) cannot exit in {} of {} Phoenix states:\n  {}",
        unwound.nav_usd,
        stuck.len(),
        results.len(),
        stuck.join("\n  ")
    );
}

// ------------------------------------------------------------------ B-07

fn spot_mark(env: &mut Env, asset: Asset) -> u128 {
    env.mark_price(asset).value as u128
}

/// B-07 (exit side): every spot exit must sell on Jupiter at ≥ mark × (1 − slippage_bps), and
/// `slippage_bps` is capped at 1,000. When the token (Wormhole ETH here) trades below Phoenix's
/// ETH mark by more than that, a holder must still be able to leave.
#[test]
fn b07_a_spot_discount_does_not_freeze_exits() {
    let mut env = Env::new();
    let carol = env.add_user("carol", 10 * SOL);
    expect(env.deposit(Asset::Eth, "carol", 35_000 * USDC));
    let v = env.print(Asset::Eth, "carol deposits $35,000 (5 ETH + margin)");
    let shares = env.shares(Asset::Eth, carol);
    let estimate = env.withdraw_estimate(Asset::Eth, shares);
    let price = spot_mark(&mut env, Asset::Eth);
    let mark_value = |units: u64| units as u128 * price / ETH as u128;
    let route_at = |env: &Env, discount: f64| {
        let out = (mark_value(estimate) as f64 * discount) as u64;
        env.mock_route(Asset::Eth, Sell::Asset, estimate, out)
    };

    let mut stuck = Vec::new();
    // 1. Jupiter pays 0.95 × mark for whETH; launch slippage 100 bps.
    let ix = env.withdraw_ix_with(Asset::Eth, carol, shares, 0, Some(route_at(&env, 0.95)));
    let r = env.send("carol", vec![ix], "withdraw at 0.95");
    eprintln!(
        "[B-07] whETH at 0.95 x mark (${:.2} for {:.4} ETH worth ${:.2}), slippage 100 bps: {}",
        usd((mark_value(estimate) as f64 * 0.95) as u64),
        estimate as f64 / ETH as f64,
        usd(mark_value(estimate) as u64),
        outcome(&r)
    );
    if r.is_err() {
        stuck.push(format!("0.95 x mark, slippage 100 bps: {}", why(r.as_ref().unwrap_err())));
    }

    // 2. The admin's only lever: slippage_bps to its 1,000 cap. Discount now 12%.
    env.update_vault(
        Asset::Eth,
        VaultParams {
            slippage_bps: 1_000,
            ..default_params()
        },
    );
    let ix = env.withdraw_ix_with(Asset::Eth, carol, shares, 0, Some(route_at(&env, 0.88)));
    let r = env.send("carol", vec![ix], "withdraw at 0.88");
    eprintln!("[B-07] whETH at 0.88 x mark, slippage 1,000 bps (max): {}", outcome(&r));
    if r.is_err() {
        stuck.push(format!("0.88 x mark, slippage 1,000 bps: {}", why(r.as_ref().unwrap_err())));
    }

    // Fixed: a sale that far below the mark is still refused (the vault never sells the
    // holders' tokens cheap), but the exit does not wait for it: with no route, carol takes her
    // part in kind, her whETH plus her USDC.
    let eth_mint = env.vault(Asset::Eth).asset_mint;
    env.create_ata("carol", carol, eth_mint);
    let ix = env.withdraw_in_kind_ix(Asset::Eth, carol, shares, 0);
    let in_kind = env.send("carol", vec![ix], "withdraw in kind");
    eprintln!("[B-07] in kind at 0.88 x spot: {} ({} sales refused first)", outcome(&in_kind), stuck.len());
    assert!(
        in_kind.is_ok(),
        "B-07: carol (5 ETH vault, NAV ${:.2}) cannot exit while whETH trades below the ETH mark:\n  {}\n  in kind: {}",
        v.nav_usd,
        stuck.join("\n  "),
        outcome(&in_kind)
    );
    let got_eth = env.token(carol, eth_mint);
    assert!(
        got_eth >= estimate - estimate / 1_000 && got_eth <= estimate + estimate / 1_000,
        "carol got her part of the whETH in kind: {got_eth} vs about {estimate}"
    );
    assert_eq!(env.shares(Asset::Eth, carol), 0, "and left completely");
}

/// B-07 (deposit side): deposits have no upper fill bound, so while the token trades at a
/// discount, cheap tokens are credited at the mark. A depositor must not be credited more value
/// than the USDC they paid.
#[test]
fn b07_deposits_during_a_discount_are_not_overcredited() {
    let mut env = Env::new();
    let carol = env.add_user("carol", 10 * SOL);
    let dave = env.add_user("dave", 10 * SOL);
    expect(env.deposit(Asset::Eth, "carol", 35_000 * USDC));
    let before = env.print(Asset::Eth, "carol deposits $35,000 at parity");
    let price = spot_mark(&mut env, Asset::Eth) as f64 / USDC as f64;

    // whETH now trades at 0.8 x the ETH mark: $17,500 buys 1/0.8 the mark-implied ETH.
    let r = 0.8;
    let deposit = 35_000 * USDC;
    let planned = 17_500 * USDC;
    let bought = (usd(planned) / (price * r) * ETH as f64) as u64;
    env.mint_usdc(dave, deposit);
    let route = env.mock_route(Asset::Eth, Sell::Usdc, planned, bought);
    let ix = env.deposit_ix_with(Asset::Eth, dave, deposit, 0, route);
    // Fixed: a fill that far above the mark-implied amount means the mark is not the token's
    // price now; the deposit is refused rather than credited at the mark.
    let meta = match env.send("dave", vec![ix], "deposit at a discount") {
        Ok(meta) => meta,
        Err(logs) => {
            assert!(why(&logs).contains("SwapPriceTooHigh"), "refused for the fill: {}", why(&logs));
            eprintln!("[B-07] deposit at 0.8 x mark refused: {}", why(&logs));
            assert_eq!(env.shares(Asset::Eth, dave), 0);
            return;
        }
    };
    let e = &events::<Deposited>(&meta)[0];
    let after = env.print(Asset::Eth, "dave deposits $35,000, whETH at 0.8 x mark");

    // What each holder could realize at the token's real price (0.8 x mark).
    let real_nav = |v: &VaultView| {
        v.asset_units as f64 / ETH as f64 * price * r + v.collateral_usd + v.upnl_usd + v.funding_usd
    };
    let carol_shares = env.shares(Asset::Eth, carol) as f64;
    let dave_shares = env.shares(Asset::Eth, dave) as f64;
    let carol_before = real_nav(&before);
    let carol_after = real_nav(&after) * carol_shares / after.supply as f64;
    let dave_after = real_nav(&after) * dave_shares / after.supply as f64;
    eprintln!(
        "[B-07] dave paid ${:.2}; vault bought {:.4} ETH for $17,500 (mark ${price:.2}); credited value_usd ${:.2}, {:.2} shares",
        usd(deposit),
        e.asset_bought as f64 / ETH as f64,
        usd(e.value_usd),
        usd(e.shares)
    );
    eprintln!(
        "[B-07] at whETH's real price: carol's claim ${carol_before:.2} -> ${carol_after:.2} ({:+.2}); dave's claim ${dave_after:.2} for $35,000 paid ({:+.2})",
        carol_after - carol_before,
        dave_after - usd(deposit)
    );
    assert!(
        e.value_usd <= deposit,
        "B-07: dave paid ${:.2} USDC but was credited value_usd ${:.2} (+${:.2}, {:.2}%); at whETH's real price carol's claim fell ${:.2} and dave's rose ${:.2}",
        usd(deposit),
        usd(e.value_usd),
        usd(e.value_usd) - usd(deposit),
        (usd(e.value_usd) / usd(deposit) - 1.0) * 100.0,
        carol_before - carol_after,
        dave_after - usd(deposit)
    );
}

// ------------------------------------------------------------------ B-08

/// B-08: after a SOL rally, a whale's full exit from the SOL vault is capped only by Phoenix's
/// initial margin, not by the vault's `margin_bps`; the remaining holders are left at Phoenix's
/// initial margin, close to liquidation. A correct vault keeps at least `margin_bps` (or its
/// pre-exit ratio) after an exit.
#[test]
fn b08_a_whale_exit_leaves_the_sol_vault_above_its_margin_floor() {
    let margin_bps = sol_params().margin_bps;
    let prices = [210.0, 220.0, 225.0, 230.0, 240.0];

    // Control: the same deposits and price path without the whale's exit.
    let mut control = Env::new();
    control.add_user("whale", 10 * SOL);
    control.add_user("small", 10 * SOL);
    expect(control.deposit(Asset::Sol, "whale", 13_500 * USDC));
    expect(control.deposit(Asset::Sol, "small", 1_500 * USDC));
    control.move_price(Asset::Sol, 200.0);
    for p in prices {
        control.move_price(Asset::Sol, p);
        let m = margin(&mut control, Asset::Sol);
        let n = short_notional(&mut control, Asset::Sol);
        eprintln!(
            "[B-08 control, no exit] SOL ${p:>5.1}: effective ${:>9.2} ({:>5.1}% of ${n:.0} short) | initial ${:>8.2} | maintenance ${:>8.2} | liquidatable {} | risk tier {} state {}",
            m.effective, m.effective / n * 100.0, m.initial, m.maintenance, m.liquidatable, m.risk_tier, m.risk_state
        );
    }

    let mut env = Env::new();
    let whale = env.add_user("whale", 10 * SOL);
    let small = env.add_user("small", 10 * SOL);
    expect(env.deposit(Asset::Sol, "whale", 13_500 * USDC));
    expect(env.deposit(Asset::Sol, "small", 1_500 * USDC));
    env.print(Asset::Sol, "whale $13,500 + small $1,500 at $150");
    env.move_price(Asset::Sol, 200.0);
    let up = env.print(Asset::Sol, "SOL +33% to $200");
    let m0 = margin(&mut env, Asset::Sol);
    let n0 = short_notional(&mut env, Asset::Sol);
    let ratio_before = m0.effective / n0;
    eprintln!(
        "[B-08] before the exit: effective ${:.2} = {:.1}% of the ${n0:.2} short | initial ${:.2} | maintenance ${:.2} | liquidatable {}",
        m0.effective, ratio_before * 100.0, m0.initial, m0.maintenance, m0.liquidatable
    );

    let whale_shares = env.shares(Asset::Sol, whale);
    let whale_claim = up.nav_usd * whale_shares as f64 / up.supply as f64;
    let meta = expect(env.withdraw(Asset::Sol, "whale", whale_shares));
    let w = &events::<Withdrawn>(&meta)[0];
    let left = env.print(Asset::Sol, "whale withdraws everything");
    eprintln!(
        "[B-08] whale: claim ${whale_claim:.2}, paid ${:.2} ({:.4} SOL sold), burned {:.2} of {:.2} shares",
        usd(w.usdc_out),
        w.asset_sold as f64 / SOL as f64,
        usd(w.shares),
        usd(whale_shares)
    );
    let m1 = margin(&mut env, Asset::Sol);
    let n1 = short_notional(&mut env, Asset::Sol);
    let ratio_after = m1.effective / n1;
    eprintln!(
        "[B-08] after the exit: effective ${:.2} = {:.2}% of the ${n1:.2} short (margin_bps {} = {:.0}%) | initial ${:.2} (effective/initial {:.3}) | maintenance ${:.2} | USDC withdrawable ${:.2} | debt (USDC + uPnL) ${:.2}",
        m1.effective,
        ratio_after * 100.0,
        margin_bps,
        margin_bps as f64 / 100.0,
        m1.initial,
        m1.effective / m1.initial,
        m1.maintenance,
        m1.withdrawable,
        left.collateral_usd + left.upnl_usd
    );

    // What the small holder can take out right after the whale's exit, at $200 (a separate run
    // of the same steps, so the price path below shows the whale's exit alone).
    {
        let mut twin = Env::new();
        let whale = twin.add_user("whale", 10 * SOL);
        let small = twin.add_user("small", 10 * SOL);
        expect(twin.deposit(Asset::Sol, "whale", 13_500 * USDC));
        expect(twin.deposit(Asset::Sol, "small", 1_500 * USDC));
        twin.move_price(Asset::Sol, 200.0);
        let shares = twin.shares(Asset::Sol, whale);
        expect(twin.withdraw(Asset::Sol, "whale", shares));
        let v = twin.view(Asset::Sol);
        let small_shares = twin.shares(Asset::Sol, small);
        let claim = v.nav_usd * small_shares as f64 / v.supply as f64;
        let r = twin.withdraw(Asset::Sol, "small", small_shares);
        eprintln!(
            "[B-08] right after the whale's exit, at $200: small holder (claim ${claim:.2}) withdraws everything: {}",
            outcome(&r)
        );
    }

    let mut first_liquidatable = None;
    for p in prices {
        env.move_price(Asset::Sol, p);
        let m = margin(&mut env, Asset::Sol);
        let n = short_notional(&mut env, Asset::Sol);
        eprintln!(
            "[B-08 after the exit] SOL ${p:>5.1}: effective ${:>8.2} ({:>5.2}% of ${n:.0}) | initial ${:>7.2} | maintenance ${:>7.2} | liquidatable {} | risk tier {} state {}",
            m.effective, m.effective / n * 100.0, m.initial, m.maintenance, m.liquidatable, m.risk_tier, m.risk_state
        );
        if m.liquidatable == 1 && first_liquidatable.is_none() {
            first_liquidatable = Some(p);
        }
    }

    // What the small holder can still take out (at $240 or wherever the path ended).
    let end = env.print(Asset::Sol, "after the price path");
    let small_shares = env.shares(Asset::Sol, small);
    let small_claim = end.nav_usd * small_shares as f64 / end.supply as f64;
    let r = env.withdraw(Asset::Sol, "small", small_shares);
    eprintln!(
        "[B-08] small holder (claim ${small_claim:.2} of NAV ${:.2}) withdraws everything: {}",
        end.nav_usd,
        outcome(&r)
    );
    eprintln!("[B-08] first price with is_liquidatable = 1 after the exit: {first_liquidatable:?}");

    assert!(
        ratio_after * 10_000.0 >= margin_bps as f64 || ratio_after >= ratio_before,
        "B-08: after the whale's exit at $200 the SOL vault keeps effective collateral of {:.2}% of its short (effective ${:.2} vs Phoenix initial margin ${:.2}), below margin_bps {:.0}% and below the pre-exit {:.1}%; first liquidatable at SOL ${:?} (+{:.1}% from $200)",
        ratio_after * 100.0,
        m1.effective,
        m1.initial,
        margin_bps as f64 / 100.0,
        ratio_before * 100.0,
        first_liquidatable,
        first_liquidatable.map(|p| (p / 200.0 - 1.0) * 100.0).unwrap_or(f64::NAN)
    );
}

// ------------------------------------------------------------------ B-10

/// B-10: with Phoenix's deposit cooldown on (the fixture's 150 slots), every spot deposit
/// restarts the shared trader's cooldown and every spot exit has a USDC leg. A $0.10 deposit
/// every 149 slots must not keep a holder from leaving for 3 cooldown periods.
#[test]
fn b10_a_griefer_cannot_keep_usdc_exits_blocked() {
    let mut env = Env::new();
    let carol = env.add_user("carol", 10 * SOL);
    env.add_user("griefer", 10 * SOL);
    expect(env.deposit(Asset::Eth, "carol", 35_000 * USDC));
    env.warp_slots(150);
    set_deposit_cooldown(&mut env.ctx, 150);
    let start = slot(&env);
    // A quarter each time: three tries and the control.
    let half = env.shares(Asset::Eth, carol) / 4;
    let trader = env.eth.trader;

    let mut attempts = Vec::new();
    let spent = 0u64;
    for period in 1..=3 {
        env.warp_slots(149);
        // Fixed: while Phoenix runs a cooldown, spot deposits wait.
        let grief = env.deposit(Asset::Eth, "griefer", USDC / 10);
        assert!(
            grief.as_ref().err().is_some_and(|l| why(l).contains("PhoenixDepositCooldown")),
            "the griefer's deposit is refused: {}",
            outcome(&grief)
        );
        let stamped = last_deposit_slot(&env, trader);
        env.warp_slots(1);
        let r = env.withdraw(Asset::Eth, "carol", half);
        eprintln!(
            "[B-10] period {period}: slot +{}: griefer deposits $0.10 (last_deposit_slot {stamped}); carol withdraws half: {}",
            slot(&env) - start,
            outcome(&r)
        );
        attempts.push(r.is_ok());
    }
    let elapsed = slot(&env) - start;
    let griefer_shares = env.shares(Asset::Eth, env.ctx.signer_pubkey("griefer"));

    // Control: once the griefing stops, the cooldown runs out and carol leaves.
    env.warp_slots(150);
    let control = env.withdraw(Asset::Eth, "carol", half);
    eprintln!("[B-10] control: griefing stops, +150 slots: {}", outcome(&control));
    assert!(control.is_ok(), "control withdrawal must work");

    assert!(
        attempts.iter().any(|ok| *ok),
        "B-10: carol could not withdraw for {elapsed} slots (3 x the 150-slot cooldown): every attempt reverted with Phoenix's deposit cooldown; the griefer spent ${:.2} (and kept {:.4} shares)",
        usd(spent),
        usd(griefer_shares)
    );
}

/// B-10 variant: does a lamport donation to a spot vault's trader account, synced by Phoenix's
/// permissionless `SyncNative`, restart the deposit cooldown (or break exits otherwise)?
#[test]
fn b10_a_lamport_donation_does_not_block_exits() {
    let mut results = Vec::new();
    for cooldown in [0u64, 150] {
        let mut env = Env::new();
        let carol = env.add_user("carol", 10 * SOL);
        env.add_user("mallory", 10 * SOL);
        expect(env.deposit(Asset::Eth, "carol", 35_000 * USDC));
        set_deposit_cooldown(&mut env.ctx, cooldown);
        env.warp_slots(151);
        let trader = env.eth.trader;
        let before = last_deposit_slot(&env, trader);
        let lamports_before = env.ctx.svm.get_balance(&trader).unwrap();
        send_lamports(&mut env, "mallory", trader, 1_000_000);
        let sync = phoenix_sync_native(&mut env, "mallory", trader);
        let after = last_deposit_slot(&env, trader);
        eprintln!(
            "[B-10 donation, cooldown {cooldown}] slot {}: trader lamports {lamports_before} -> {}; Phoenix SyncNative by mallory: {}; last_deposit_slot {before} -> {after}",
            slot(&env),
            env.ctx.svm.get_balance(&trader).unwrap(),
            match &sync { Ok(_) => "OK".to_string(), Err(l) => format!("REVERTED: {}", why(l)) },
        );
        let half = env.shares(Asset::Eth, carol) / 2;
        let r = env.withdraw(Asset::Eth, "carol", half);
        eprintln!("[B-10 donation, cooldown {cooldown}] carol withdraws half: {}", outcome(&r));
        results.push((cooldown, before, after, r.is_ok(), outcome(&r)));
    }
    let blocked: Vec<String> = results
        .iter()
        .filter(|r| !r.3 || r.1 != r.2)
        .map(|r| format!("cooldown {}: last_deposit_slot {} -> {}, exit {}", r.0, r.1, r.2, r.4))
        .collect();
    assert!(
        blocked.is_empty(),
        "B-10 variant: a lamport donation + SyncNative affects exits:\n  {}",
        blocked.join("\n  ")
    );
}

// ------------------------------------------------------------------ B-14

/// The vault trader's capabilities, granted the way `Env::onboard` does.
fn onboard(env: &mut Env, asset: Asset) {
    let trader = env.vault(asset).trader;
    set_capabilities(env, trader, true);
}

/// B-14: `initialize` only owner-checks `perp_asset_map` and `withdraw_queue`, and nothing can
/// change them afterwards. It must refuse a Phoenix account that is not Phoenix's withdraw queue
/// (here the perp asset map passed as the queue).
#[test]
fn b14_initialize_refuses_a_wrong_withdraw_queue() {
    let mut env = Env::bare();
    let real_queue = env.withdraw_queue;
    env.withdraw_queue = env.perp_asset_map;
    let admin = env.admin_seed();
    let init = env.initialize(admin);
    eprintln!(
        "[B-14] initialize with withdraw_queue = perp asset map ({}; the real queue is {real_queue}): {}",
        env.perp_asset_map,
        match &init { Ok(_) => "OK".to_string(), Err(l) => format!("REVERTED: {}", why(l)) }
    );
    if init.is_ok() {
        // Carry on as `Env::new` does for the ETH vault, then use it.
        let eth = env.eth.clone();
        expect(env.try_create_vault(&eth, default_params()));
        onboard(&mut env, Asset::Eth);
        env.quote(Asset::Eth, Asset::Eth.start_price());
        let carol = env.add_user("carol", 10 * SOL);
        let dep = env.deposit(Asset::Eth, "carol", 35_000 * USDC);
        eprintln!(
            "[B-14] create_vault + carol deposits $35,000 into ETH: {}",
            match &dep { Ok(_) => "OK".to_string(), Err(l) => format!("REVERTED: {}", why(l)) }
        );
        if dep.is_ok() {
            env.print(Asset::Eth, "vault on the misconfigured Config");
            let r = env.withdraw(Asset::Eth, "carol", env.shares(Asset::Eth, carol) / 2);
            eprintln!("[B-14] carol withdraws half: {}", outcome(&r));
        }
    }
    assert!(
        init.is_err(),
        "B-14: initialize accepted the perp asset map {} as Phoenix's withdraw queue (only an owner check), and no instruction can change Config.withdraw_queue afterwards",
        env.perp_asset_map
    );
}

// ------------------------------------------------------------------ lead: withdrawal fee

/// One withdrawal of half of carol's shares from `asset`'s vault (carol and dan each hold
/// half) with Phoenix's withdraw-queue `withdrawal_fee` set to `fee` quote lots.
/// Returns (ok, reason, share price before, after, NAV drop, carol's USDC received).
fn withdraw_with_queue_fee(asset: Asset, deposit: u64, fee: u64) -> (bool, String, f64, f64, f64, f64) {
    let mut env = Env::new();
    let carol = env.add_user("carol", 10 * SOL);
    env.add_user("dan", 10 * SOL);
    expect(env.deposit(asset, "carol", deposit));
    expect(env.deposit(asset, "dan", deposit));
    let queue = env.withdraw_queue;
    let header = env.ctx.account_data(&queue);
    // WithdrawQueueHeader: discriminant 0, sequence number 8 (16 bytes), throttle 24
    // (max budget, remaining, replenish per slot, last slot), total queued 56, withdrawal
    // fee 64, enqueueing fee 72. The fixture's updateWithdrawRateLimits sets the max budget
    // to 100,000,000,000,000 quote lots, which checks the offsets.
    eprintln!(
        "[lead fee] queue header: max budget {}, remaining {}, replenish/slot {}, total queued {}, withdrawal fee {}, enqueueing fee {}",
        read_u64(&header, 24),
        read_u64(&header, 32),
        read_u64(&header, 40),
        read_u64(&header, 56),
        read_u64(&header, 64),
        read_u64(&header, 72)
    );
    patch_account(&mut env, queue, |d| d[64..72].copy_from_slice(&fee.to_le_bytes()));
    let before = env.view(asset);
    let usdc_before = env.usdc(carol);
    let r = env.withdraw(asset, "carol", env.shares(asset, carol) / 2);
    let after = env.view(asset);
    let paid = usd(env.usdc(carol) - usdc_before);
    let header = env.ctx.account_data(&queue);
    eprintln!(
        "[lead fee] queue after the withdrawal: remaining budget {} (Phoenix used this queue's throttle), withdrawal fee {}, total queued {}",
        read_u64(&header, 32),
        read_u64(&header, 64),
        read_u64(&header, 56)
    );
    eprintln!(
        "[lead fee] {} vault, withdrawal fee {fee} quote lots: carol withdraws half: {}\n           NAV ${:.2} -> ${:.2} (drop ${:.2}); carol received ${paid:.2}; share price {:.6} -> {:.6} ({:+.6})",
        asset.symbol(),
        outcome(&r),
        before.nav_usd,
        after.nav_usd,
        before.nav_usd - after.nav_usd,
        before.share_price(),
        after.share_price(),
        after.share_price() - before.share_price()
    );
    let reason = r.as_ref().err().map(|l| why(l)).unwrap_or_default();
    (r.is_ok(), reason, before.share_price(), after.share_price(), before.nav_usd - after.nav_usd, paid)
}

/// Lead (SO LEAD-B, BP): Phoenix's withdraw queue has a `withdrawal_fee`. With a fee set, an
/// exit must still work and the leaver, not the remaining holders, must pay it. Checked on the
/// USDC leg (ETH vault, Phoenix `WithdrawFunds`) and the native-SOL leg (SOL vault, Phoenix
/// `WithdrawNativeSol`).
#[test]
fn lead_phoenix_withdrawal_fee_is_paid_by_the_leaver() {
    let mut problems = Vec::new();
    for (asset, deposit) in [(Asset::Eth, 35_000 * USDC), (Asset::Sol, 1_500 * USDC)] {
        let (ok0, _, sp0, sp0_after, drop0, paid0) = withdraw_with_queue_fee(asset, deposit, 0);
        for fee in [USDC, 100 * USDC] {
            let (ok, reason, sp, sp_after, drop, paid) = withdraw_with_queue_fee(asset, deposit, fee);
            eprintln!(
                "[lead fee] {}: no fee -> ok {ok0}, NAV drop - received ${:.4}, share price {:+.6} | fee ${:.0} -> ok {ok}, NAV drop - received ${:.4}, share price {:+.6}",
                asset.symbol(),
                drop0 - paid0,
                sp0_after - sp0,
                usd(fee),
                drop - paid,
                sp_after - sp
            );
            if !ok {
                problems.push(format!("{} fee ${:.0}: exit reverts: {reason}", asset.symbol(), usd(fee)));
            } else if sp_after < sp - 1e-6 {
                problems.push(format!(
                    "{} fee ${:.0}: remaining holders pay it: share price {sp:.6} -> {sp_after:.6}",
                    asset.symbol(),
                    usd(fee)
                ));
            }
        }
    }
    assert!(problems.is_empty(), "lead: Phoenix's withdrawal fee:\n  {}", problems.join("\n  "));
}
