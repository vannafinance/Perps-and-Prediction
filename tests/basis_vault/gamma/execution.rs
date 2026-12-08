//! Do the calls a gamma vault writes really execute? Each test follows the USDC through the real `vanna_options`
//! program, with a call buyer on the other side of the vault:
//!
//! 1. The buyer escrows a limit; the operator fills it (its hedge on Derive is its own business) and the buyer's
//!    payment, the price plus the venue's spread, lands in the venue's buffer. The rest of the limit is refunded.
//! 2. The vault writes: its collateral (40% of spot a call) goes into the venue's escrow, and when the operator fills,
//!    the premium (the price less the spread) comes out of the buffer into the vault's idle USDC.
//! 3. At expiry the operator settles the series at the first Pyth price after it, within the venue's 2% band of it.
//!    Until then nothing is paid, and the vault refuses to price itself.
//! 4. Anyone settles each position. The vault's calls pay `max(0, S - K)` each from their collateral, escrow to
//!    buffer, and the rest of the collateral comes back to idle USDC. The buyer is paid the same from the buffer.
//!
//! A written call never costs the vault more than the collateral behind it: past that, the venue takes the
//! shortfall from its own buffer, at settlement and in a liquidation alike. The vault and the oracle value a call
//! that way. Otherwise a holder could buy in just before a settlement or a liquidation, either of which anyone may
//! call, and leave richer just after it, taking from the other holders. The keeper, likewise, never pays more than
//! that collateral to buy calls back, and adds none to calls already in the money by more than it.
//!
//! `cargo test --test gamma execution -- --nocapture` prints each step's ledger.
use crate::common::*;
use crate::env::{events, Asset};
use crate::flows::{per_contract_usd, sizing, write_and_fill};
use crate::harness::*;
use crate::world::UNIT;
use anchor_lang::prelude::*;
use anchor_lang::solana_program::instruction::Instruction;
use anchor_lang::AccountDeserialize;
use vanna_hedging_vault::state::{GammaDeposited, GammaWithdrawn};
use vanna_options::settle::{PositionSettled, SeriesSettled};
use vanna_options::state::{IntentKind, Position, Side, CONTRACT, VENUE};
use vanna_options::trade::{IntentFilled, LegLiquidated};

const TOKEN: Pubkey = anchor_spl::token::ID;

/// Where the USDC is: the vault's idle cash, the venue's escrow (collateral and resting orders) and buffer (the venue's
/// side of every trade), and the call buyer's wallet.
#[derive(Clone, Copy, Debug)]
struct Ledger {
    idle: u64,
    escrow: u64,
    buffer: u64,
    buyer: u64,
}

impl Ledger {
    fn read(g: &GammaWorld, asset: Asset, buyer: Pubkey) -> Self {
        Ledger {
            idle: g.idle(asset),
            escrow: g.w.v.token_at(&escrow()),
            buffer: g.w.v.token_at(&buffer()),
            buyer: g.usdc(buyer),
        }
    }

    fn show(&self, step: &str) {
        eprintln!(
            "  {step:<46} idle ${:>10.2} | escrow ${:>9.2} | buffer ${:>12.2} | buyer ${:>8.2}",
            dollars(self.idle),
            dollars(self.escrow),
            dollars(self.buffer),
            dollars(self.buyer)
        );
    }
}

fn dollars(units: u64) -> f64 {
    units as f64 / 1e6
}

/// The venue's spread on `amount` contracts ($0.20 a contract).
fn spread(amount: u64) -> u64 {
    venue_limits().spread(amount).unwrap()
}

/// `owner`'s position on the venue.
fn position_of(g: &GammaWorld, owner: &Pubkey) -> Position {
    Position::try_deserialize(&mut g.w.v.ctx.account_data(&Position::address(owner)).as_slice()).unwrap()
}

/// A call buyer: a wallet with `usdc` and its own position on the venue (any wallet may open one).
fn buyer(g: &mut GammaWorld, name: &str, usdc: u64) -> Pubkey {
    let key = g.holder(name, usdc);
    let open = options_ix(
        vanna_options::accounts::OpenPosition {
            payer: key,
            margin: key,
            position: Position::address(&key),
            system_program: anchor_lang::system_program::ID,
        },
        vanna_options::instruction::OpenPosition {},
    );
    g.send(name, vec![open]).unwrap_or_else(|l| panic!("{name} open position:\n{}", l.join("\n")));
    key
}

/// `name` asks for `amount` calls of `series` at most `max_usdc` (escrowed), and the operator fills the order at
/// `hedge_usdc` plus the venue's spread: returns what the buyer paid.
fn buy_calls(g: &mut GammaWorld, name: &str, series: Pubkey, amount: u64, max_usdc: u64, hedge_usdc: u64) -> u64 {
    let key = g.w.v.ctx.signer_pubkey(name);
    let usdc = g.w.usdc;
    let margin_usdc = get_associated_token_address(&key, &usdc);
    let submit = options_ix(
        vanna_options::accounts::SubmitOpen {
            margin: key,
            config: VENUE,
            series,
            position: Position::address(&key),
            margin_usdc,
            escrow: escrow(),
            usdc_mint: usdc,
            token_program: TOKEN,
        },
        vanna_options::instruction::SubmitOpen { amount, max_usdc, ttl_secs: 0 },
    );
    g.send(name, vec![submit]).unwrap_or_else(|l| panic!("{name} buy:\n{}", l.join("\n")));
    let intent_id = position_of(g, &key).intents.iter().find(|i| i.kind == IntentKind::Open).expect("the order").id;
    let fill = options_ix(
        vanna_options::accounts::FillOpen {
            operator: g.operator,
            config: VENUE,
            series,
            position: Position::address(&key),
            margin_usdc,
            escrow: escrow(),
            buffer: buffer(),
            usdc_mint: usdc,
            token_program: TOKEN,
        },
        vanna_options::instruction::FillOpen { intent_id, hedge_usdc, hedge_ref: [9u8; 32] },
    );
    let meta = g.send(OPERATOR, vec![fill]).unwrap_or_else(|l| panic!("fill {name}:\n{}", l.join("\n")));
    events::<IntentFilled>(&meta)[0].usdc
}

/// Settles `owner`'s leg in the settled `series`: the venue's `settle_position`, which anyone may send.
fn settle_position_ix(g: &GammaWorld, owner: Pubkey, series: Pubkey) -> Instruction {
    options_ix(
        vanna_options::accounts::SettlePosition {
            config: VENUE,
            series,
            position: Position::address(&owner),
            margin_usdc: get_associated_token_address(&owner, &g.w.usdc),
            escrow: escrow(),
            buffer: buffer(),
            usdc_mint: g.w.usdc,
            token_program: TOKEN,
        },
        vanna_options::instruction::SettlePosition {},
    )
}

/// `caller` liquidates `amount` of the vault's calls of `series`: anyone may once they are under the venue's
/// maintenance line.
fn liquidate_ix(g: &GammaWorld, caller: Pubkey, asset: Asset, series: Pubkey, amount: u64) -> Instruction {
    let a = g.gamma(asset);
    options_ix(
        vanna_options::accounts::LiquidateLeg {
            caller,
            config: VENUE,
            series,
            position: a.options_position,
            margin_usdc: a.vault_usdc,
            escrow: escrow(),
            buffer: buffer(),
            usdc_mint: g.w.usdc,
            token_program: TOKEN,
            price_update: a.feed,
        },
        vanna_options::instruction::LiquidateLeg { amount },
    )
}

/// `name` puts `usdc` into `asset`'s vault and returns the shares it got.
fn buy_in(g: &mut GammaWorld, asset: Asset, name: &str, usdc: u64) -> u64 {
    let meta = g.deposit(asset, name, usdc).unwrap_or_else(|l| panic!("{name} deposit:\n{}", l.join("\n")));
    events::<GammaDeposited>(&meta)[0].shares
}

/// The holder `name`'s shares of `asset`'s vault, at the oracle's price.
fn holding_usd(g: &mut GammaWorld, asset: Asset, name: &str) -> f64 {
    let key = g.w.v.ctx.signer_pubkey(name);
    let shares = g.shares(asset, key);
    g.share_usd(asset, shares).0
}

/// ETH at $3,500; the vault writes three calls at $3,850 (10% out of the money), a week out, and Carol buys three of
/// the same. ETH is at $4,000 at expiry, so each call is worth $150. The test follows every dollar, step by step.
#[test]
fn a_call_the_vault_wrote_pays_its_buyer_at_expiry_from_the_vaults_collateral() {
    let mut g = GammaWorld::new();
    let asset = Asset::Eth;
    let a = g.gamma(asset).clone();
    let (amount, fill) = sizing(asset);
    let collateral = g.collateral_for(3_500.0, amount);
    assert_eq!((amount, collateral, a.strike), (3 * CONTRACT, usd(4_200.0), usd(3_850.0)));
    g.holder("alice", 20_000 * UNIT);
    g.deposit(asset, "alice", 20_000 * UNIT).unwrap();
    let carol = buyer(&mut g, "carol", 2_000 * UNIT);
    eprintln!("[ETH] three calls struck at $3,850, a week out; spot $3,500");
    let start = Ledger::read(&g, asset, carol);
    start.show("alice has put $20,000 in the vault");

    // 1. Carol buys three calls. Her $96 limit is escrowed; the operator fills at $90 plus the venue's $0.60 spread
    //    and refunds the other $5.40. What she pays lands in the buffer.
    let paid = buy_calls(&mut g, "carol", a.call, amount, usd(96.0), usd(90.0));
    assert_eq!(paid, usd(90.0) + spread(amount));
    let bought = Ledger::read(&g, asset, carol);
    bought.show("carol buys 3 calls for $90.60");
    assert_eq!(bought.buyer, start.buyer - paid);
    assert_eq!(bought.buffer, start.buffer + paid);
    assert_eq!(bought.escrow, start.escrow, "the rest of her limit came back");
    let long = position_of(&g, &carol).legs[0];
    assert_eq!((long.side, long.amount, long.series), (Side::Long, amount, a.call));

    // 2. The vault writes three. $4,200 of collateral goes into the escrow; the premium, $90 less the spread, comes
    //    out of the buffer into idle USDC.
    let premium = write_and_fill(&mut g, asset, amount, fill);
    assert_eq!(premium, usd(90.0) - spread(amount));
    let written = Ledger::read(&g, asset, carol);
    written.show("the vault writes 3 calls for $89.40");
    assert_eq!(written.idle, bought.idle - collateral + premium);
    assert_eq!(written.escrow, bought.escrow + collateral);
    assert_eq!(written.buffer, bought.buffer - premium);
    let series = g.series(&a.call);
    assert_eq!((series.open_amount, series.short_amount), (amount, amount), "three long, three short");
    let short = g.position(asset).legs[0];
    assert_eq!((short.side, short.amount, short.collateral), (Side::Short, amount, collateral));

    // 3. ETH rallies to $4,000 by expiry.
    g.move_price(asset, 4_000.0);
    g.warp_to_expiry();
    // Nothing is paid before the series settles, and the vault will not price itself meanwhile.
    assert_refused(g.send("payer", vec![settle_position_ix(&g, a.authority, a.call)]), "NotSettled");
    assert_refused(g.withdraw(asset, "alice", UNIT), "OptionMarkStale");
    // Only the operator settles in the first day after expiry, and only within 2% of Pyth's first price after it.
    let stranger = g.holder("stranger", 0);
    let early = options_ix(
        vanna_options::accounts::SettleSeries { caller: stranger, config: VENUE, series: a.call, price_update: a.feed },
        vanna_options::instruction::SettleSeries { price: usd(4_000.0) },
    );
    assert_refused(g.send("stranger", vec![early]), "FallbackNotOpen");
    assert_refused(g.settle_series(asset, a.call, usd(4_100.0)), "SettlementPriceOutsideBand");

    // 4. The operator settles the series at $4,000: each call owes $150.
    let meta = g.settle_series(asset, a.call, usd(4_000.0)).unwrap();
    let settled = &events::<SeriesSettled>(&meta)[0];
    assert_eq!((settled.price, settled.pyth_price, settled.fallback), (usd(4_000.0), usd(4_000.0), false));
    let series = g.series(&a.call);
    assert!(series.settled && !series.trading);
    assert_eq!(series.settlement_price, usd(4_000.0));
    let owed = per_contract_usd(150.0, amount);
    assert_eq!(owed, usd(450.0));

    // 5. Anyone settles the vault's calls: $450 goes from the escrow to the buffer, and the other $3,750 of the
    //    collateral comes back to idle USDC.
    let before = Ledger::read(&g, asset, carol);
    let meta = g.send("stranger", vec![settle_position_ix(&g, a.authority, a.call)]).unwrap();
    let vault_side = &events::<PositionSettled>(&meta)[0];
    assert_eq!(
        (vault_side.margin, vault_side.side, vault_side.amount, vault_side.payout, vault_side.shortfall),
        (a.authority, Side::Short, amount, owed, 0)
    );
    let vault_settled = Ledger::read(&g, asset, carol);
    vault_settled.show("the vault's calls settle: $450 owed");
    assert_eq!(vault_settled.escrow, before.escrow - collateral);
    assert_eq!(vault_settled.buffer, before.buffer + owed);
    assert_eq!(vault_settled.idle, before.idle + collateral - owed);
    assert!(!g.position(asset).is_open(), "the vault holds nothing on the venue now");

    // 6. Carol's calls settle: the buffer pays her the same $450.
    let meta = g.send("stranger", vec![settle_position_ix(&g, carol, a.call)]).unwrap();
    let carol_side = &events::<PositionSettled>(&meta)[0];
    assert_eq!(
        (carol_side.margin, carol_side.side, carol_side.amount, carol_side.payout),
        (carol, Side::Long, amount, owed)
    );
    let end = Ledger::read(&g, asset, carol);
    end.show("carol's calls settle: $450 paid to her");
    assert_eq!(end.buyer, vault_settled.buyer + owed);
    assert_eq!(end.buffer, start.buffer + 2 * spread(amount), "the vault's collateral paid carol; the venue kept two spreads");
    assert_eq!(end.escrow, start.escrow);
    // Each position settles once.
    assert_refused(g.send("stranger", vec![settle_position_ix(&g, a.authority, a.call)]), "NoSuchLeg");
    assert_refused(g.send("stranger", vec![settle_position_ix(&g, carol, a.call)]), "NoSuchLeg");

    // 7. Carol paid $90.60 and got $450; the vault took $89.40 and paid $450. Alice leaves with her $20,000, the
    //    premium, less what the calls paid: $19,639.40 (less the virtual share's part, under a dollar).
    eprintln!(
        "  carol: paid ${:.2}, got ${:.2}; the vault: took ${:.2}, paid ${:.2}",
        dollars(paid),
        dollars(owed),
        dollars(premium),
        dollars(owed)
    );
    let alice = g.w.v.ctx.signer_pubkey("alice");
    let shares = g.shares(asset, alice);
    let oracle = holding_usd(&mut g, asset, "alice");
    let meta = g.withdraw(asset, "alice", shares).unwrap();
    let out = events::<GammaWithdrawn>(&meta)[0].usdc_out;
    let expected = 20_000 * UNIT + premium - owed;
    eprintln!("  alice: $20,000.00 in, ${:.2} out (the oracle priced her shares at ${oracle:.2})", dollars(out));
    assert!(out <= expected && expected - out < UNIT, "alice got ${} for ${}", dollars(out), dollars(expected));
    assert!((oracle - dollars(out)).abs() < 0.01, "the oracle priced her shares at what she was paid");
}

/// At or below the strike the calls pay nothing, and a dollar above it they pay exactly that dollar. The collateral
/// comes home and the premium stays. Then the keeper rolls into the next week's calls.
#[test]
fn calls_settle_at_their_intrinsic_value_to_the_cent_and_the_vault_rolls_into_next_week() {
    let mut g = GammaWorld::new();
    // ETH exactly at its $3,850 strike, BTC a dollar above its $110,000, SOL back at its $150 start.
    let settle_at = |asset: Asset| match asset {
        Asset::Eth => 3_850.0,
        Asset::Btc => 110_001.0,
        Asset::Sol => 150.0,
    };
    let mut premiums = Vec::new();
    for asset in Asset::ALL {
        let a = g.gamma(asset).clone();
        let (alice, carol) = (format!("alice-{}", asset.symbol()), format!("carol-{}", asset.symbol()));
        g.holder(&alice, 20_000 * UNIT);
        g.deposit(asset, &alice, 20_000 * UNIT).unwrap();
        buyer(&mut g, &carol, 2_000 * UNIT);
        let (amount, fill) = sizing(asset);
        let hedge = per_contract_usd(fill, amount);
        buy_calls(&mut g, &carol, a.call, amount, hedge + spread(amount), hedge);
        premiums.push(write_and_fill(&mut g, asset, amount, fill));
        g.move_price(asset, settle_at(asset));
    }
    g.warp_to_expiry();

    for (asset, premium) in Asset::ALL.into_iter().zip(premiums) {
        let a = g.gamma(asset).clone();
        let (amount, _) = sizing(asset);
        let carol = g.w.v.ctx.signer_pubkey(&format!("carol-{}", asset.symbol()));
        let collateral = g.collateral_for(asset.start_price(), amount);
        let price = usd(settle_at(asset));
        let intrinsic = price.saturating_sub(a.strike);
        let owed = (intrinsic as u128 * amount as u128 / CONTRACT as u128) as u64;
        eprintln!(
            "[{}] strike ${:.2}, settled at ${:.2}: ${:.2} a call, ${:.2} on {} calls",
            asset.symbol(),
            dollars(a.strike),
            dollars(price),
            dollars(intrinsic),
            dollars(owed),
            amount as f64 / CONTRACT as f64
        );
        let before = Ledger::read(&g, asset, carol);
        before.show("expired, before settlement");
        g.settle_series(asset, a.call, price).unwrap_or_else(|l| panic!("{asset:?} settle:\n{}", l.join("\n")));
        let meta = g.send("payer", vec![settle_position_ix(&g, a.authority, a.call)]).unwrap();
        let vault_side = &events::<PositionSettled>(&meta)[0];
        assert_eq!((vault_side.side, vault_side.payout, vault_side.shortfall), (Side::Short, owed, 0), "{asset:?}");
        let meta = g.send("payer", vec![settle_position_ix(&g, carol, a.call)]).unwrap();
        let carol_side = &events::<PositionSettled>(&meta)[0];
        assert_eq!((carol_side.side, carol_side.payout), (Side::Long, owed), "{asset:?}");
        let after = Ledger::read(&g, asset, carol);
        after.show("both sides settled");
        assert_eq!(after.idle, before.idle + collateral - owed, "{asset:?}: the collateral, less what the calls owe");
        assert_eq!(after.buyer, before.buyer + owed, "{asset:?}: the buyer is paid exactly that");
        assert_eq!(after.buffer, before.buffer, "{asset:?}: the buffer passes it on");
        assert_eq!(after.escrow, before.escrow - collateral);
        match asset {
            Asset::Btc => assert_eq!(owed, usd(0.30), "a dollar above the strike, on 0.3 BTC"),
            _ => assert_eq!(owed, 0, "{asset:?}: at or below the strike, nothing"),
        }
        // The vault keeps the premium: its holder's shares are worth $20,000 plus it, less what the calls owed.
        let worth = holding_usd(&mut g, asset, &format!("alice-{}", asset.symbol()));
        let expected = dollars(20_000 * UNIT + premium - owed);
        assert!(worth <= expected && expected - worth < 1.0, "{asset:?}: ${worth:.2}, not ${expected:.2}");
    }

    // The next week: the operator lists ETH calls 10% above the new spot, and the keeper writes three of them. The
    // settled series no longer counts against the vault's series or its calls.
    let asset = Asset::Eth;
    let expiry = g.now() + 7 * DAY;
    let next = g.list_series(asset, true, expiry, usd(4_235.0));
    g.post_mark(next, usd(30.0));
    let (amount, _) = sizing(asset);
    let collateral = g.collateral_for(3_850.0, amount);
    let idle = g.idle(asset);
    g.write_calls(asset, next, amount, per_contract_usd(3_850.0 * 0.005, amount), collateral)
        .unwrap_or_else(|l| panic!("roll:\n{}", l.join("\n")));
    g.fill_short(asset, next, usd(90.0)).unwrap_or_else(|l| panic!("roll fill:\n{}", l.join("\n")));
    assert_eq!(g.leg_series(asset), vec![next], "one leg, in next week's calls");
    assert_eq!(g.idle(asset), idle - collateral + usd(90.0) - spread(amount));
    eprintln!("[ETH] rolled: three calls at $4,235 for next week, ${:.2} of collateral behind them", dollars(collateral));
}

/// ETH at $5,600 at expiry: each call is $1,750 in the money, $350 more than the $1,400 behind it. The vault loses its
/// $4,200 of collateral and no more. The venue's buffer pays Carol her $5,250 in full and takes the $1,050 shortfall.
/// Between the settlement of the series and of the vault's position, a holder who buys in and settles the position
/// herself (anyone may) makes nothing: the vault already counted its calls at their collateral.
#[test]
fn past_its_collateral_a_call_costs_the_vault_that_collateral_and_no_more() {
    let mut g = GammaWorld::new();
    let asset = Asset::Eth;
    let a = g.gamma(asset).clone();
    let (amount, fill) = sizing(asset);
    let collateral = g.collateral_for(3_500.0, amount);
    g.holder("alice", 20_000 * UNIT);
    g.deposit(asset, "alice", 20_000 * UNIT).unwrap();
    let carol = buyer(&mut g, "carol", 2_000 * UNIT);
    let paid = buy_calls(&mut g, "carol", a.call, amount, usd(96.0), usd(90.0));
    let premium = write_and_fill(&mut g, asset, amount, fill);
    let start = Ledger::read(&g, asset, carol);
    eprintln!("[ETH] three calls at $3,850 with $1,400 behind each; ETH at $5,600 by expiry");
    start.show("written and bought");

    g.move_price(asset, 5_600.0);
    g.warp_to_expiry();
    g.settle_series(asset, a.call, usd(5_600.0)).unwrap();
    let payout = per_contract_usd(1_750.0, amount);
    assert_eq!(payout, usd(5_250.0));
    let alice_before = holding_usd(&mut g, asset, "alice");
    let alice_expected = dollars(20_000 * UNIT + premium - collateral);
    eprintln!("  settled at $5,600: alice's shares at ${alice_before:.2} before the vault's calls settle");
    assert!(
        (alice_before - alice_expected).abs() < 1.0,
        "the calls count at their $4,200 of collateral, not the $5,250 they owe: ${alice_before:.2}"
    );

    // Mallory buys in now...
    let mallory = g.holder("mallory", 10_000 * UNIT);
    let shares = buy_in(&mut g, asset, "mallory", 10_000 * UNIT);
    let before = Ledger::read(&g, asset, carol);
    before.show("mallory has put $10,000 in");
    // ...and in one transaction settles the vault's calls and takes her shares out.
    let settle = settle_position_ix(&g, a.authority, a.call);
    let leave = g.withdraw_ix(asset, mallory, shares, 0);
    let meta = g.send("mallory", vec![settle, leave]).unwrap_or_else(|l| panic!("settle and leave:\n{}", l.join("\n")));
    let vault_side = &events::<PositionSettled>(&meta)[0];
    assert_eq!(
        (vault_side.side, vault_side.payout, vault_side.shortfall),
        (Side::Short, payout, payout - collateral),
        "the calls owe $5,250; the collateral pays $4,200 and the buffer the other $1,050"
    );
    let out = events::<GammaWithdrawn>(&meta)[0].usdc_out;
    eprintln!("  mallory: $10,000.00 in, ${:.2} out around the settlement", dollars(out));
    assert!(out <= 10_000 * UNIT, "mallory made ${:.2} on the settlement", dollars(out - 10_000 * UNIT));
    assert!(10_000 * UNIT - out < 100, "and lost only rounding");
    let vault_settled = Ledger::read(&g, asset, carol);
    vault_settled.show("the vault's calls settle: all $4,200 taken");
    assert_eq!(vault_settled.escrow, before.escrow - collateral);
    assert_eq!(vault_settled.buffer, before.buffer + collateral);
    assert_eq!(vault_settled.idle, before.idle - out, "no collateral came back; mallory's USDC left");

    // Carol is paid in full from the buffer.
    let meta = g.send("payer", vec![settle_position_ix(&g, carol, a.call)]).unwrap();
    assert_eq!(events::<PositionSettled>(&meta)[0].payout, payout);
    let end = Ledger::read(&g, asset, carol);
    end.show("carol's calls settle: $5,250 paid");
    assert_eq!(end.buyer, start.buyer + payout);
    assert_eq!(end.buffer, start.buffer - (payout - collateral), "the buffer paid carol the $1,050 the collateral could not");
    eprintln!("  carol: paid ${:.2}, got ${:.2}", dollars(paid), dollars(payout));

    // Alice is where the vault's valuation said she was: down the $4,200 of collateral, up the premium.
    let alice_after = holding_usd(&mut g, asset, "alice");
    assert!((alice_after - alice_before).abs() < 0.01, "${alice_before:.2} before the settlement, ${alice_after:.2} after");
    let alice = g.w.v.ctx.signer_pubkey("alice");
    let all = g.shares(asset, alice);
    let meta = g.withdraw(asset, "alice", all).unwrap();
    let out = events::<GammaWithdrawn>(&meta)[0].usdc_out;
    eprintln!("  alice: $20,000.00 in, ${:.2} out", dollars(out));
    assert!((dollars(out) - alice_expected).abs() < 1.0);
}

/// The same past-the-collateral rally, two days before expiry: the calls fall under the venue's maintenance line and
/// anyone may liquidate them, at the mark plus the venue's 10% discount, out of their collateral and no more. A holder
/// who buys in and liquidates them herself makes nothing.
#[test]
fn past_its_collateral_before_expiry_a_call_is_liquidated_for_that_collateral_and_no_more() {
    let mut g = GammaWorld::new();
    let asset = Asset::Eth;
    let a = g.gamma(asset).clone();
    let (amount, fill) = sizing(asset);
    let collateral = g.collateral_for(3_500.0, amount);
    g.holder("alice", 20_000 * UNIT);
    g.deposit(asset, "alice", 20_000 * UNIT).unwrap();
    let premium = write_and_fill(&mut g, asset, amount, fill);

    // Two days on, ETH at $5,600; the operator marks the calls at $1,780 ($1,750 intrinsic, $30 of time value).
    g.warp_secs(2 * DAY);
    g.move_price(asset, 5_600.0);
    g.post_mark(a.call, usd(1_780.0));
    let alice_before = holding_usd(&mut g, asset, "alice");
    let alice_expected = dollars(20_000 * UNIT + premium - collateral);
    eprintln!("[ETH] at $5,600 two days before expiry, calls marked $1,780: alice's shares at ${alice_before:.2}");
    assert!((alice_before - alice_expected).abs() < 1.0, "the calls count at their collateral: ${alice_before:.2}");

    // Mallory buys in, then in one transaction liquidates the calls and takes her shares out.
    let mallory = g.holder("mallory", 10_000 * UNIT);
    let shares = buy_in(&mut g, asset, "mallory", 10_000 * UNIT);
    let before = Ledger::read(&g, asset, mallory);
    let liquidate = liquidate_ix(&g, mallory, asset, a.call, amount);
    let leave = g.withdraw_ix(asset, mallory, shares, 0);
    let meta = g.send("mallory", vec![liquidate, leave]).unwrap_or_else(|l| panic!("liquidate and leave:\n{}", l.join("\n")));
    // The venue buys them back at $1,958 each ($1,780 and its 10%): $5,874, of which their $4,200 pays.
    let liquidated = &events::<LegLiquidated>(&meta)[0];
    let cost = per_contract_usd(1_958.0, amount);
    assert_eq!(
        (liquidated.side, liquidated.amount, liquidated.paid_to_margin, liquidated.shortfall),
        (Side::Short, amount, 0, cost - collateral)
    );
    let out = events::<GammaWithdrawn>(&meta)[0].usdc_out;
    eprintln!("  liquidated: ${:.2} of cost, $4,200.00 from the collateral; mallory: $10,000.00 in, ${:.2} out", dollars(cost), dollars(out));
    assert!(out <= 10_000 * UNIT, "mallory made ${:.2} on the liquidation", dollars(out - 10_000 * UNIT));
    assert!(10_000 * UNIT - out < 100, "and lost only rounding");
    let after = Ledger::read(&g, asset, mallory);
    assert_eq!(after.escrow, before.escrow - collateral);
    assert_eq!(after.buffer, before.buffer + collateral);
    assert!(!g.position(asset).is_open());
    let alice_after = holding_usd(&mut g, asset, "alice");
    assert!((alice_after - alice_before).abs() < 0.01, "${alice_before:.2} before the liquidation, ${alice_after:.2} after");
}

/// The keeper may add collateral and buy calls back while they are in the money by less than what is behind them.
/// Past that it may do neither: the venue takes no more than the collateral, so more would only pay its shortfall.
#[test]
fn the_keeper_never_pays_more_for_the_calls_than_the_collateral_behind_them() {
    let mut g = GammaWorld::new();
    let asset = Asset::Eth;
    let a = g.gamma(asset).clone();
    let keeper = g.keeper();
    let (amount, fill) = sizing(asset);
    g.holder("alice", 20_000 * UNIT);
    g.deposit(asset, "alice", 20_000 * UNIT).unwrap();
    write_and_fill(&mut g, asset, amount, fill);

    // ETH at $4,500: $650 in the money a call, with $1,400 behind each. The keeper adds $300.
    g.warp_secs(DAY);
    g.move_price(asset, 4_500.0);
    g.post_mark(a.call, usd(700.0));
    g.add_call_collateral(keeper, asset, a.call, 300 * UNIT).unwrap_or_else(|l| panic!("add:\n{}", l.join("\n")));
    assert_eq!(g.position(asset).legs[0].collateral, usd(4_500.0));

    // ETH at $6,000: $2,150 in the money a call, past the $1,500 behind each now.
    g.move_price(asset, 6_000.0);
    g.post_mark(a.call, usd(2_200.0));
    assert_refused(g.add_call_collateral(keeper, asset, a.call, 100 * UNIT), "BeyondCollateral");
    // Buying one back within the venue's band ($2,310 and the spread) is more than the $1,500 behind it.
    let band = per_contract_usd(2_200.0 * 1.05, CONTRACT) + spread(CONTRACT);
    assert_refused(g.cover_calls(asset, a.call, CONTRACT, band), "BeyondCollateral");
    // At most its $1,500 is still an order the vault may rest.
    let idle = g.idle(asset);
    g.cover_calls(asset, a.call, CONTRACT, usd(1_500.0)).unwrap_or_else(|l| panic!("cover:\n{}", l.join("\n")));
    assert_eq!(g.idle(asset), idle, "paid from the calls' own collateral, none from idle USDC");
    // The vault counts the three calls, the one being bought back too, at the $4,500 behind them.
    let worth = holding_usd(&mut g, asset, "alice");
    let expected = dollars(g.idle(asset));
    eprintln!("[ETH] at $6,000 with a buy-back resting: alice's shares at ${worth:.2}, the vault's idle USDC ${expected:.2}");
    assert!((worth - expected).abs() < 1.0, "${worth:.2} against ${expected:.2}");
}
