//! Phoenix perps, all in one place: the markets a margin may trade and how each is priced (`MARKETS`), reading
//! Phoenix's accounts in place (the exchange, a trader, an orderbook, the asset map, the withdrawal budget), its
//! instructions' data, and the equity of a margin's trader account there. The oracle values a margin's Phoenix
//! account with it; the validator checks every call against the same markets.
use crate::market::{MarketOracle, EMPTY_SCOPE_CHAIN};
use crate::price::{find_account, OraclePrice, Price};
use crate::price_book::{price_of, require_accounts, OracleConfig, PriceContext, PriceSource, SourceKind, TokenOracle};
use crate::OracleError;
use anchor_lang::prelude::*;
use vanna_credit_layer::interface::{PriceChecks, VenuePrice, VenueQuery};

pub const PHOENIX: Pubkey = pubkey!("EtrnLzgbS7nMMy5fbD42kXiUzGg8XQzJ972Xtk1cjWih");
/// Phoenix's exchange (its global config): the one a margin trades on.
pub const EXCHANGE: Pubkey = pubkey!("2zskx2iyCvb6Stg7RBZkt1f6MrF4dpYtMG3yMvKwqtUZ");
/// Ember: swaps USDC and PHUSD (Phoenix's collateral) one for one.
pub const EMBER: Pubkey = pubkey!("EMBERpYNE6ehWmXymZZS2skiFmCa9V5dp14e1iduM5qy");
const TRADER_SEED: &[u8] = b"trader";

/// One Phoenix market a margin may trade. Every market is described the same way: Phoenix's symbol for it, the most
/// leverage a position there may take, and the index price that marks it (an outside feed, never Phoenix's own price).
#[derive(Clone, Copy, Debug)]
pub struct PhoenixMarket {
    pub symbol: &'static str,
    /// The most notional a position may have per unit of the trader's equity, in basis points (50_000 is 5x).
    pub max_leverage_bps: u32,
    pub index_price: OracleConfig,
}

impl PhoenixMarket {
    /// Phoenix's symbol bytes name this market (zero-padded to 16).
    pub fn is(&self, symbol: &[u8; 16]) -> bool {
        let name = self.symbol.as_bytes();
        symbol[..name.len()] == *name && symbol[name.len()..].iter().all(|byte| *byte == 0)
    }
}

/// Kamino's Scope prices account.
pub const SCOPE_PRICES: Pubkey = pubkey!("3t4JZcueEzTbVP6kLxXrL3VpWx45jDer4eqysweBchNH");
/// Pyth push-oracle price accounts (shard 0) for BTC/USD, ETH/USD and SOL/USD.
pub const PYTH_BTC_USD: Pubkey = pubkey!("4cSM2e6rvbGQUFiJbqytoVMi5GgghSMr8LwVrT9VPSPo");
pub const PYTH_ETH_USD: Pubkey = pubkey!("42amVS4KgzR9rA28tkVYqVXjq9Qa8dcZQMbH5EYFX6XC");
pub const PYTH_SOL_USD: Pubkey = pubkey!("7UVimffxr9ow1uXYxsr4LHAcV58mLzhmwaeKvJ1pjLiE");

/// The markets a margin may trade: no other. To add one, add it here and upgrade the oracle and the validator. Never
/// take out a market a margin still holds a position in: its value could no longer be read.
pub const MARKETS: [PhoenixMarket; 5] = [
    PhoenixMarket {
        symbol: "SOL",
        max_leverage_bps: 50_000,
        index_price: scope_index(3, 455, PYTH_SOL_USD, 120, 1_000),
    },
    PhoenixMarket { symbol: "ETH", max_leverage_bps: 50_000, index_price: pyth_index(PYTH_ETH_USD, 120, 1_000) },
    PhoenixMarket { symbol: "BTC", max_leverage_bps: 50_000, index_price: pyth_index(PYTH_BTC_USD, 120, 1_000) },
    // NVDAx and TSLAx (xStocks), as the price book prices them.
    PhoenixMarket { symbol: "NVDA", max_leverage_bps: 30_000, index_price: scope_index(332, 269, NONE, 300, 500) },
    PhoenixMarket { symbol: "TSLA", max_leverage_bps: 30_000, index_price: scope_index(338, 273, NONE, 300, 500) },
];

/// The market Phoenix's `symbol` names, if a margin may trade it.
pub fn allowed_market(symbol: &[u8; 16]) -> Option<&'static PhoenixMarket> {
    MARKETS.iter().find(|market| market.is(symbol))
}

const NONE: Pubkey = Pubkey::new_from_array([0; 32]);
/// A price may be at most 2% uncertain.
const MAX_CONFIDENCE_BPS: u16 = 200;

/// A Pyth price, its EMA no further than `twap_bps` from it.
const fn pyth_index(price: Pubkey, max_age_secs: u32, twap_bps: u16) -> OracleConfig {
    OracleConfig {
        scope_prices: NONE,
        scope_chain: EMPTY_SCOPE_CHAIN,
        scope_twap_chain: EMPTY_SCOPE_CHAIN,
        pyth_price: price,
        pyth_factor: NONE,
        receipt_account: NONE,
        receipt_program: NONE,
        max_age_secs,
        max_twap_divergence_bps: twap_bps,
        max_confidence_bps: MAX_CONFIDENCE_BPS,
    }
}

/// A Scope price at `chain` with its TWAP at `twap`, cross-checked against `pyth` when one is given.
const fn scope_index(chain: u16, twap: u16, pyth: Pubkey, max_age_secs: u32, twap_bps: u16) -> OracleConfig {
    let mut scope_chain = EMPTY_SCOPE_CHAIN;
    scope_chain[0] = chain;
    let mut scope_twap_chain = EMPTY_SCOPE_CHAIN;
    scope_twap_chain[0] = twap;
    OracleConfig {
        scope_prices: SCOPE_PRICES,
        scope_chain,
        scope_twap_chain,
        pyth_price: pyth,
        pyth_factor: NONE,
        receipt_account: NONE,
        receipt_program: NONE,
        max_age_secs,
        max_twap_divergence_bps: twap_bps,
        max_confidence_bps: MAX_CONFIDENCE_BPS,
    }
}

const GLOBAL_CONFIG: [u8; 8] = [0x25, 0x92, 0xd4, 0xd2, 0x2f, 0x88, 0x6f, 0x14];
const PERP_ASSET_MAP: [u8; 8] = [0x8e, 0x36, 0x73, 0xdf, 0x7c, 0xef, 0x6c, 0x26];
const TRADER: [u8; 8] = [0x29, 0x61, 0x49, 0x69, 0x6e, 0xd6, 0x70, 0x09];
const ORDERBOOK: [u8; 8] = [0x41, 0x01, 0x28, 0xf1, 0xa6, 0x0e, 0x56, 0xbc];
const WITHDRAW_QUEUE: [u8; 8] = [0x7d, 0x3b, 0x5e, 0x6c, 0xab, 0x10, 0x2b, 0xe4];

const HOT: u32 = 1;
const TRADER_HEADER_LEN: usize = 240;
const ENTRY_LEN: usize = 40;
/// Position entries at or past this key are a trader's extensions (native SOL and the like), not positions.
const EXTENSION_KEY: u32 = 0xFF00_0000;
const ASSET_LEN: usize = 1584;
const ASSET_HEADER_LEN: usize = 48;

fn u16_at(data: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(data[at..at + 2].try_into().unwrap())
}

fn u32_at(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
}

fn u64_at(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}

fn i64_at(data: &[u8], at: usize) -> i64 {
    i64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}

fn key_at(data: &[u8], at: usize) -> Pubkey {
    Pubkey::new_from_array(data[at..at + 32].try_into().unwrap())
}

/// A Phoenix account of this kind: owned by Phoenix, with its discriminator, at least `min_len` long.
fn check(info: &AccountInfo, discriminator: &[u8; 8], min_len: usize) -> Result<()> {
    require_keys_eq!(*info.owner, PHOENIX, OracleError::InvalidPhoenixAccount);
    let data = info.try_borrow_data()?;
    require!(data.len() >= min_len && data[..8] == *discriminator, OracleError::InvalidPhoenixAccount);
    Ok(())
}

/// The accounts Phoenix's exchange (its global config) names.
#[derive(Clone, Copy, Debug)]
pub struct Exchange {
    pub canonical_mint: Pubkey,
    pub global_vault: Pubkey,
    pub perp_asset_map: Pubkey,
    pub trader_index: Pubkey,
    pub active_buffer: Pubkey,
    pub withdraw_queue: Pubkey,
}

pub fn read_exchange(info: &AccountInfo) -> Result<Exchange> {
    check(info, &GLOBAL_CONFIG, 505)?;
    let data = info.try_borrow_data()?;
    Ok(Exchange {
        canonical_mint: key_at(&data, 296),
        global_vault: key_at(&data, 328),
        perp_asset_map: key_at(&data, 360),
        trader_index: key_at(&data, 392),
        active_buffer: key_at(&data, 424),
        withdraw_queue: key_at(&data, 472),
    })
}

/// How many accounts an arena (the trader index, the active buffer) spans: its header, then the rest.
pub fn arena_count(info: &AccountInfo) -> Result<usize> {
    require_keys_eq!(*info.owner, PHOENIX, OracleError::InvalidPhoenixAccount);
    let data = info.try_borrow_data()?;
    require!(data.len() >= 54, OracleError::InvalidPhoenixAccount);
    Ok(usize::from(u16::from_le_bytes([data[52], data[53]])).max(1))
}

/// The trader account Phoenix keeps for `authority` (trader index 0, subaccount 0): a margin's account at Phoenix.
pub fn trader_address(authority: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[TRADER_SEED, authority.as_ref(), &[0, 0]], &PHOENIX).0
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Position {
    pub asset_id: u32,
    pub base_lots: i64,
    pub virtual_quote_lots: i64,
    pub funding_snapshot: i64,
}

impl Position {
    pub fn is_open(&self) -> bool {
        self.base_lots != 0
    }

    fn is_empty(&self) -> bool {
        self.base_lots == 0 && self.virtual_quote_lots == 0
    }
}

#[derive(Clone, Debug, Default)]
pub struct Trader {
    pub collateral: i64,
    pub hot: bool,
    pub withdraw_queued: bool,
    pub position_authority: Pubkey,
    pub positions: Vec<Position>,
}

impl Trader {
    pub fn position(&self, asset_id: u32) -> Position {
        self.positions.iter().copied().find(|p| p.asset_id == asset_id).unwrap_or_default()
    }

    /// Futures positions open (a non-zero base).
    pub fn open_positions(&self) -> usize {
        self.positions.iter().filter(|p| p.is_open()).count()
    }

    /// Only `authority` can act on the account: it is not hot, has no queued withdrawal, and no other key may move its
    /// positions.
    pub fn is_controlled_by(&self, authority: &Pubkey) -> bool {
        !self.hot
            && !self.withdraw_queued
            && (self.position_authority == Pubkey::default() || self.position_authority == *authority)
    }

    /// Anything left: collateral or a position.
    pub fn holds_anything(&self) -> bool {
        self.collateral != 0 || self.positions.iter().any(|p| !p.is_empty())
    }
}

/// `authority`'s trader account, or `None` while Phoenix has none for it.
pub fn read_trader(info: &AccountInfo, authority: &Pubkey) -> Result<Option<Trader>> {
    require_keys_eq!(*info.key, trader_address(authority), OracleError::InvalidPhoenixAccount);
    if info.data_is_empty() {
        return Ok(None);
    }
    check(info, &TRADER, TRADER_HEADER_LEN)?;
    let data = info.try_borrow_data()?;
    require_keys_eq!(key_at(&data, 56), *authority, OracleError::InvalidPhoenixAccount);
    let len = usize::try_from(u64_at(&data, 224)).map_err(|_| OracleError::InvalidPhoenixAccount)?;
    let end = len.checked_mul(ENTRY_LEN).and_then(|size| size.checked_add(TRADER_HEADER_LEN));
    require!(end.is_some_and(|end| end <= data.len()), OracleError::InvalidPhoenixAccount);
    let mut trader = Trader {
        collateral: i64_at(&data, 88),
        hot: u32_at(&data, 96) & HOT != 0,
        withdraw_queued: u32_at(&data, 108) != 0,
        position_authority: key_at(&data, 120),
        positions: Vec::with_capacity(len),
    };
    for j in 0..len {
        let at = TRADER_HEADER_LEN + j * ENTRY_LEN;
        let asset_id = u64_at(&data, at) as u32;
        if asset_id >= EXTENSION_KEY {
            continue;
        }
        trader.positions.push(Position {
            asset_id,
            base_lots: i64_at(&data, at + 8),
            virtual_quote_lots: i64_at(&data, at + 16),
            funding_snapshot: i64_at(&data, at + 24),
        });
    }
    Ok(Some(trader))
}

#[derive(Clone, Copy, Debug)]
pub struct Market {
    pub status: u8,
    pub base_lot_decimals: i8,
    pub asset_id: u32,
    pub tick_size: u64,
    pub taker_fee_micro: u32,
}

/// A Phoenix orderbook's settings.
pub fn read_market(info: &AccountInfo) -> Result<Market> {
    check(info, &ORDERBOOK, 104)?;
    let data = info.try_borrow_data()?;
    Ok(Market {
        status: data[8],
        base_lot_decimals: data[9] as i8,
        asset_id: u32_at(&data, 32),
        tick_size: u64_at(&data, 56),
        taker_fee_micro: u32_at(&data, 96),
    })
}

/// One asset in Phoenix's perp asset map: its symbol, its orderbook, and its cumulative funding while it is live.
#[derive(Clone, Copy, Debug)]
pub struct AssetEntry {
    pub symbol: [u8; 16],
    pub asset_id: u32,
    pub orderbook: Pubkey,
    /// `None` while the asset is not live.
    pub cumulative_funding: Option<i64>,
}

/// The first asset in the perp asset map that `matches`.
fn find_asset(info: &AccountInfo, matches: impl Fn(&AssetEntry) -> bool) -> Result<Option<AssetEntry>> {
    check(info, &PERP_ASSET_MAP, ASSET_HEADER_LEN)?;
    let data = info.try_borrow_data()?;
    let used = u32_at(&data, 32) as usize;
    for i in 0..used {
        let base = ASSET_HEADER_LEN + ASSET_LEN * i;
        let meta = base + 16;
        require!(meta + 1568 <= data.len(), OracleError::InvalidPhoenixAccount);
        let live = data[meta + 1450] == 0 && data[meta + 1567] == 0;
        let entry = AssetEntry {
            symbol: data[base..base + 16].try_into().unwrap(),
            asset_id: u32::from(u16_at(&data, meta + 944)) | (u32::from(u16_at(&data, meta + 948)) << 16),
            orderbook: key_at(&data, meta + 904),
            cumulative_funding: live.then(|| i64_at(&data, meta + 1312)),
        };
        if matches(&entry) {
            return Ok(Some(entry));
        }
    }
    Ok(None)
}

/// The asset map's entry for `asset_id`.
pub fn asset_entry(info: &AccountInfo, asset_id: u32) -> Result<Option<AssetEntry>> {
    find_asset(info, |entry| entry.asset_id == asset_id)
}

/// The live asset `orderbook` trades, if it is one of `MARKETS`: the only orderbooks a margin may trade on.
pub fn allowed_orderbook(info: &AccountInfo, orderbook: &Pubkey) -> Result<Option<&'static PhoenixMarket>> {
    let entry = find_asset(info, |entry| entry.orderbook == *orderbook && entry.cumulative_funding.is_some())?;
    Ok(entry.and_then(|entry| allowed_market(&entry.symbol)))
}

/// Phoenix's withdrawal budget: a withdrawal past what is available now is queued, not paid.
#[derive(Clone, Copy, Debug)]
pub struct WithdrawBudget {
    pub max_budget: u64,
    pub remaining_budget: u64,
    pub replenish_per_slot: u64,
    pub last_update_slot: u64,
    pub total_queued: u64,
}

impl WithdrawBudget {
    pub fn available(&self, slot: u64) -> u64 {
        let refill = slot.saturating_sub(self.last_update_slot).saturating_mul(self.replenish_per_slot);
        self.remaining_budget.saturating_add(refill).min(self.max_budget)
    }
}

pub fn read_withdraw_budget(info: &AccountInfo) -> Result<WithdrawBudget> {
    check(info, &WITHDRAW_QUEUE, 80)?;
    let data = info.try_borrow_data()?;
    Ok(WithdrawBudget {
        max_budget: u64_at(&data, 24),
        remaining_budget: u64_at(&data, 32),
        replenish_per_slot: u64_at(&data, 40),
        last_update_slot: u64_at(&data, 48),
        total_queued: u64_at(&data, 56),
    })
}

pub const DEPOSIT_FUNDS: [u8; 8] = [202, 39, 52, 211, 53, 20, 250, 88];
pub const WITHDRAW_FUNDS: [u8; 8] = [241, 36, 29, 111, 208, 31, 104, 217];
pub const PLACE_MARKET_ORDER: [u8; 8] = [90, 118, 192, 252, 192, 99, 39, 145];
pub const EMBER_DEPOSIT: [u8; 8] = [242, 35, 198, 137, 82, 225, 242, 182];
pub const EMBER_WITHDRAW: [u8; 8] = [183, 18, 70, 156, 148, 109, 161, 34];

pub const IMMEDIATE_OR_CANCEL: u8 = 2;
pub const BID: u8 = 0;
pub const ASK: u8 = 1;
pub const NO_FLAGS: u8 = 0;
pub const REDUCE_ONLY: u8 = 128;

/// Phoenix's `place_market_order`: an immediate-or-cancel order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MarketOrder {
    pub side: u8,
    pub price_in_ticks: Option<u64>,
    pub num_base_lots: u64,
    pub num_quote_lots: Option<u64>,
    pub min_base_lots_to_fill: u64,
    pub min_quote_lots_to_fill: u64,
    pub self_trade_behavior: u8,
    pub match_limit: Option<u64>,
    pub client_order_id: u128,
    pub last_valid_slot: Option<u64>,
    pub order_flags: u8,
    pub cancel_existing: bool,
}

fn put_option(out: &mut Vec<u8>, value: Option<u64>) {
    match value {
        Some(v) => {
            out.push(1);
            out.extend_from_slice(&v.to_le_bytes());
        }
        None => out.push(0),
    }
}

impl MarketOrder {
    pub fn is_reduce_only(&self) -> bool {
        self.order_flags == REDUCE_ONLY
    }

    pub fn data(&self) -> Vec<u8> {
        let mut out = PLACE_MARKET_ORDER.to_vec();
        out.push(IMMEDIATE_OR_CANCEL);
        out.push(self.side);
        put_option(&mut out, self.price_in_ticks);
        out.extend_from_slice(&self.num_base_lots.to_le_bytes());
        put_option(&mut out, self.num_quote_lots);
        out.extend_from_slice(&self.min_base_lots_to_fill.to_le_bytes());
        out.extend_from_slice(&self.min_quote_lots_to_fill.to_le_bytes());
        out.push(self.self_trade_behavior);
        put_option(&mut out, self.match_limit);
        out.extend_from_slice(&self.client_order_id.to_le_bytes());
        put_option(&mut out, self.last_valid_slot);
        out.push(self.order_flags);
        out.push(self.cancel_existing as u8);
        out
    }

    /// The order after the selector: immediate-or-cancel, a side, and no flag but reduce-only.
    pub fn read(reader: &mut Reader) -> Result<Self> {
        require!(reader.u8()? == IMMEDIATE_OR_CANCEL, OracleError::MalformedInstruction);
        let order = Self {
            side: reader.u8()?,
            price_in_ticks: reader.option(Reader::u64)?,
            num_base_lots: reader.u64()?,
            num_quote_lots: reader.option(Reader::u64)?,
            min_base_lots_to_fill: reader.u64()?,
            min_quote_lots_to_fill: reader.u64()?,
            self_trade_behavior: reader.u8()?,
            match_limit: reader.option(Reader::u64)?,
            client_order_id: reader.u128()?,
            last_valid_slot: reader.option(Reader::u64)?,
            order_flags: reader.u8()?,
            cancel_existing: reader.bool()?,
        };
        require!(order.side == BID || order.side == ASK, OracleError::MalformedInstruction);
        require!(order.order_flags == NO_FLAGS || order.order_flags == REDUCE_ONLY, OracleError::MalformedInstruction);
        Ok(order)
    }
}

/// A selector and one `u64`: Phoenix's deposit and withdrawal, Ember's deposit.
pub fn amount_data(discriminator: [u8; 8], amount: u64) -> Vec<u8> {
    let mut out = discriminator.to_vec();
    out.extend_from_slice(&amount.to_le_bytes());
    out
}

/// Reads instruction data, refusing anything short or left over.
pub struct Reader<'a> {
    data: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        require!(self.data.len() >= len, OracleError::MalformedInstruction);
        let (head, tail) = self.data.split_at(len);
        self.data = tail;
        Ok(head)
    }

    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    pub fn bool(&mut self) -> Result<bool> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => err!(OracleError::MalformedInstruction),
        }
    }

    pub fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    pub fn u128(&mut self) -> Result<u128> {
        Ok(u128::from_le_bytes(self.take(16)?.try_into().unwrap()))
    }

    pub fn option<T>(&mut self, read: fn(&mut Self) -> Result<T>) -> Result<Option<T>> {
        match self.bool()? {
            false => Ok(None),
            true => read(self).map(Some),
        }
    }

    pub fn finish(&self) -> Result<()> {
        require!(self.data.is_empty(), OracleError::MalformedInstruction);
        Ok(())
    }
}

const MICRO: u128 = 1_000_000;
const BASIS_POINTS: u128 = 10_000;

fn pow10(exp: u32) -> Result<i128> {
    10i128.checked_pow(exp).ok_or_else(|| OracleError::MathOverflow.into())
}

/// The token collateral Phoenix keeps (PHUSD), and its price.
#[derive(Clone, Copy, Debug)]
pub struct Collateral {
    pub price: Price,
    pub decimals: u8,
}

/// `amount` atoms at `price`, in USD at 9 decimals, with the sign of `amount` (a negative amount rounds up its size).
fn signed_value(price: Price, amount: i128, decimals: u8) -> Result<i128> {
    let value = price.value_of(amount.unsigned_abs(), decimals, amount < 0)?;
    let value = i128::try_from(value).map_err(|_| OracleError::MathOverflow)?;
    Ok(if amount < 0 { -value } else { value })
}

/// `base_lots` of a market at the index price, in USD at 9 decimals, signed (short is negative).
pub fn base_value(index: Price, base_lots: i64, base_lot_decimals: i8) -> Result<i128> {
    let lots = i128::from(base_lots);
    match base_lot_decimals >= 0 {
        true => signed_value(index, lots, base_lot_decimals as u8),
        false => {
            let scale = pow10(u32::from(base_lot_decimals.unsigned_abs()))?;
            signed_value(index, lots.checked_mul(scale).ok_or(OracleError::MathOverflow)?, 0)
        }
    }
}

/// One position's equity: its base at the index, its virtual quote, the funding it owes or is owed, less the taker
/// fee to close it. Phoenix settles all of it in its collateral token, one token to a dollar of index, so every part
/// is valued at that token's price: the base at the index times it too, or a long would gain (and a short lose) what
/// the token trades under a dollar.
pub fn position_equity(
    position: &Position,
    cumulative_funding: i64,
    index: Price,
    market: &Market,
    collateral: Collateral,
) -> Result<i128> {
    let settled_index = index.checked_mul(collateral.price)?;
    let base = base_value(settled_index, position.base_lots, market.base_lot_decimals)?;
    let quote = signed_value(collateral.price, i128::from(position.virtual_quote_lots), collateral.decimals)?;
    let owed = (i128::from(cumulative_funding) - i128::from(position.funding_snapshot))
        .checked_mul(i128::from(position.base_lots))
        .ok_or(OracleError::MathOverflow)?;
    let funding = signed_value(collateral.price, -owed, collateral.decimals)?;
    let fee = base.unsigned_abs().saturating_mul(u128::from(market.taker_fee_micro)).div_ceil(MICRO);
    let fee = i128::try_from(fee).map_err(|_| OracleError::MathOverflow)?;
    [quote, funding, -fee]
        .into_iter()
        .try_fold(base, |sum, part| sum.checked_add(part))
        .ok_or_else(|| OracleError::MathOverflow.into())
}

/// The index price of a market, priced like any market source in the price book, with every account its setting names
/// passed: leaving out a feed must not skip its cross-check.
pub fn index_price(config: &OracleConfig, prices: &PriceContext) -> Result<OraclePrice> {
    for key in config.accounts() {
        find_account(prices.accounts, &key)?;
    }
    MarketOracle::price(&PriceSource::new(Pubkey::default(), 0, SourceKind::Market, *config), prices)
}

/// A trader account's equity: `value` counts every position at the index; `borrow_value` counts the collateral, every
/// loss in full and no gain, less the initial margin each position needs at its market's leverage cap.
pub struct Equity {
    pub value: i128,
    pub borrow_value: i128,
    pub checks: PriceChecks,
    pub positions: u8,
    pub notional: u128,
    pub initial_margin: u128,
    pub open: bool,
}

/// Every position is in one of `MARKETS`, found through the asset map: its orderbook and index feed must be passed.
pub fn trader_equity(
    exchange: &Exchange,
    trader: &Trader,
    collateral: Collateral,
    prices: &PriceContext,
) -> Result<Equity> {
    let accounts = prices.accounts;
    let deposited = signed_value(collateral.price, i128::from(trader.collateral), collateral.decimals)?;
    let mut equity = Equity {
        value: deposited,
        borrow_value: deposited,
        checks: PriceChecks::ALL,
        positions: 0,
        notional: 0,
        initial_margin: 0,
        open: false,
    };
    let positions: Vec<&Position> = trader.positions.iter().filter(|p| !p.is_empty()).collect();
    if positions.is_empty() {
        return Ok(equity);
    }
    let asset_map = find_account(accounts, &exchange.perp_asset_map)?;
    for position in positions {
        let asset = asset_entry(asset_map, position.asset_id)?.ok_or(OracleError::MarketNotAllowed)?;
        let config = allowed_market(&asset.symbol).ok_or(OracleError::MarketNotAllowed)?;
        let market = read_market(find_account(accounts, &asset.orderbook)?)?;
        require!(market.asset_id == position.asset_id, OracleError::InvalidPhoenixAccount);
        let index = index_price(&config.index_price, prices)?;
        equity.checks = equity.checks.intersection(index.checks);
        if position.is_open() {
            equity.open = true;
            equity.positions = equity.positions.saturating_add(1);
        }
        // An asset that is not live counts its losses only.
        let settled = asset.cumulative_funding.unwrap_or(position.funding_snapshot);
        let value = position_equity(position, settled, index.price, &market, collateral)?;
        let value = if asset.cumulative_funding.is_some() { value } else { value.min(0) };
        let notional = base_value(index.price, position.base_lots, market.base_lot_decimals)?.unsigned_abs();
        let initial_margin = notional
            .checked_mul(BASIS_POINTS)
            .ok_or(OracleError::MathOverflow)?
            .div_ceil(u128::from(config.max_leverage_bps.max(1)));
        equity.notional = equity.notional.checked_add(notional).ok_or(OracleError::MathOverflow)?;
        equity.initial_margin = equity.initial_margin.checked_add(initial_margin).ok_or(OracleError::MathOverflow)?;
        let initial_margin = i128::try_from(initial_margin).map_err(|_| OracleError::MathOverflow)?;
        equity.value = equity.value.checked_add(value).ok_or(OracleError::MathOverflow)?;
        equity.borrow_value = equity
            .borrow_value
            .checked_add(value.min(0))
            .and_then(|total| total.checked_sub(initial_margin))
            .ok_or(OracleError::MathOverflow)?;
    }
    equity.open |= equity.value > 0;
    Ok(equity)
}

/// A margin's account at Phoenix, valued. No trader yet counts nothing. A trader the margin does not fully control
/// (hot, a queued withdrawal, another position authority) also counts nothing, but stays open while it holds anything.
#[inline(never)]
pub(crate) fn venue_price(query: &VenueQuery, prices: &PriceContext) -> Result<VenuePrice> {
    require_keys_eq!(query.program, PHOENIX, OracleError::NotAVenueHolding);
    require!(query.margin != Pubkey::default(), OracleError::NotAVenueHolding);
    let accounts = prices.accounts;
    let exchange = read_exchange(find_account(accounts, &EXCHANGE)?)?;
    let source = prices.book.find(&exchange.canonical_mint).ok_or(OracleError::UnknownAsset)?;
    require_accounts(source, prices)?;
    let quote = price_of(source, prices)?;
    let collateral = Collateral { price: quote.price, decimals: source.decimals };
    let mut answer = VenuePrice { checks: quote.checks.0, ..VenuePrice::default() };

    let trader = read_trader(find_account(accounts, &trader_address(&query.margin))?, &query.margin)?;
    let Some(trader) = trader else {
        return Ok(answer);
    };
    if !trader.is_controlled_by(&query.margin) {
        answer.open = trader.holds_anything();
        return Ok(answer);
    }
    let equity = trader_equity(&exchange, &trader, collateral, prices)?;
    let value = u128::try_from(equity.value.max(0)).map_err(|_| OracleError::MathOverflow)?;
    let borrow_value = u128::try_from(equity.borrow_value.max(0)).map_err(|_| OracleError::MathOverflow)?;
    answer.checks = quote.checks.intersection(equity.checks).0;
    answer.value = value;
    answer.borrow_value = borrow_value.min(value);
    answer.positions = equity.positions;
    answer.notional = equity.notional;
    answer.initial_margin = equity.initial_margin;
    answer.open = equity.open || trader.collateral > 0;
    Ok(answer)
}
