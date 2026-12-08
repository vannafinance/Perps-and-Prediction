//! The program's fixed numbers. Settings the admin changes (liquidation and borrow lines, limits, curves, caps) live
//! in the accounts and come from the deploy config; these are the bounds those settings must stay within, the math
//! units and the PDA seeds. Every `#[constant]` is in the IDL, so the scripts and the web app read it instead of
//! restating it.
use anchor_lang::prelude::*;

/// PDA seeds: every account the program owns lives at a PDA of one of these and what it belongs to.
#[constant]
pub const PROTOCOL_SEED: &[u8] = b"protocol";
#[constant]
pub const ASSET_SEED: &[u8] = b"asset";
#[constant]
pub const RESERVE_SEED: &[u8] = b"reserve";
#[constant]
pub const SHARE_MINT_SEED: &[u8] = b"share_mint";
#[constant]
pub const MARGIN_SEED: &[u8] = b"margin";
#[constant]
pub const DEBT_SEED: &[u8] = b"debt";
#[constant]
pub const INTEGRATION_SEED: &[u8] = b"integration";

/// Slots in the allow-list and in a margin's debt list: account sizes, so changing it means migrating accounts.
/// (Anchor cannot put a `usize` in the IDL; it reads as the length of `ProtocolConfig.allowed_tokens`.)
pub const MAX_ASSETS: usize = 24;
/// The most positions one valuation lists (tokens and debts): one oracle call answers them all, and its return data
/// (at most 1,024 bytes, 4 + 33 per answer) holds 30.
#[constant]
pub const MAX_TOTAL_POSITIONS: u8 = 30;

/// 18-decimal fixed point: 1.0 is `WAD`.
pub const WAD: u128 = 1_000_000_000_000_000_000;
pub const BASIS_POINTS: u64 = 10_000;
/// The seconds a yearly rate is spread over: 365.2425 days.
pub const SECONDS_PER_YEAR: u64 = 31_556_952;

/// Bounds on the liquidation and borrow lines: from 1.05, so a margin is liquidated while it still holds more than it
/// owes, to 2.0.
#[constant]
pub const MIN_HEALTH_LINE_BPS: u16 = 10_500;
#[constant]
pub const MAX_HEALTH_LINE_BPS: u16 = 20_000;
/// The borrow line a protocol config reads while its `borrow_line_bps` is 0, as in a config created before the field
/// existed: 1.25, so a position is at most 5x its collateral.
#[constant]
pub const DEFAULT_BORROW_LINE_BPS: u16 = 12_500;
/// The most a rate-curve coefficient may be: 10.0.
#[constant]
pub const MAX_RATE_COEFF_WAD: u64 = 10_000_000_000_000_000_000u64;
/// The most of borrowers' interest a reserve may keep for the treasury, 50%.
#[constant]
pub const MAX_RESERVE_FACTOR_BPS: u16 = 5_000;

/// Shares the first supply leaves unminted, so nobody can push the share price around while a pool is nearly empty.
pub const MIN_INITIAL_SHARES: u64 = 1_000;
/// Untrusted value a liquidation tolerates, as a share of the margin's collateral (a stale or too uncertain price) or
/// of its debt (too uncertain a price): 5%.
pub const MAX_STALE_COLLATERAL_BPS: u64 = 500;

/// `tokens` = this: value every allowed token, not a listed few.
#[constant]
pub const ALL_TOKENS: u8 = 255;
/// A cap of this means no cap (a pool's supply or borrow cap, an asset's per-margin collateral).
#[constant]
pub const UNCAPPED: u64 = u64::MAX;

/// The perps venue (Phoenix): its PDA seed, and the most futures positions a margin may hold open there at once.
#[constant]
pub const VENUE_SEED: &[u8] = b"venue";
#[constant]
pub const MAX_VENUE_POSITIONS: u8 = 5;
/// The most venue calls one `public_liquidate_venue` runs: a reduce-only close per open position and the withdrawal.
#[constant]
pub const MAX_VENUE_LIQUIDATION_CALLS: u8 = 8;
/// A venue liquidation's closes may cost at most this share of the positions' initial margin (500 is 5%, so at 5x a
/// close may give up 1% of the notional against the index).
#[constant]
pub const VENUE_CLOSE_LOSS_BPS: u16 = 500;
/// A margin that already owes more than it holds may give up this share of the notional instead (300 is 3%): closing
/// at all matters more than the price.
#[constant]
pub const VENUE_RESCUE_BAND_BPS: u16 = 300;
