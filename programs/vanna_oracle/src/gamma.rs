//! A gamma vault's share (`vanna_hedging_vault`). One vault per asset (SOL, ETH, BTC) writes out-of-the-money weekly
//! calls on Vanna's options venue (`vanna_options`) and holds a long perp on Phoenix against them. Its holders are short
//! gamma and are paid the premiums. A share is worth the vault's value over its supply, which is what the vault pays a
//! leaver.
//!
//! The oracle values the vault itself, from the venues' own accounts, and never takes a value the vault publishes:
//! - its idle USDC, the authority's USDC account, where every options payout lands;
//! - its options position, as the venue would close it. That is the escrowed USDC and the calls' collateral, less
//!   buying every call back at the venue's liquidation price (`Series::short_cost`), at the venue's own Pyth price. The
//!   liquidation price is the fresh mark (or, without one, intrinsic plus the venue's maintenance margin) plus the
//!   liquidation discount. A call costs at most the USDC behind it (its collateral, and what a pending buy-back set
//!   aside): the venue never takes more from a short, at settlement or in a liquidation, and takes the rest from its
//!   own buffer. The vault counts its calls the same way;
//! - its Phoenix account (USDC collateral, the long at its index, funding, less the taker fee to close), through
//!   `phoenix::trader_equity`.
//!
//! The idle and options USDC is priced the way USDC collateral is (the book's USDC source): a depeg moves it in the same
//! way.
//!
//! The three vaults are fixed here (`GAMMA_VAULTS`) by address, each with its asset, its index on the options venue and
//! that index's Pyth feed. The validator lets a margin deposit into and withdraw from these vaults and no other. Every
//! account read is pinned:
//! - the vault, by address, owner and type;
//! - its share mint, USDC account, options position and trader account, by the keys the vault names, each checked
//!   against the address the venue or Phoenix derives for the vault's authority;
//! - the venue, its series and the Pyth feed, by the venue's own addresses;
//! - Phoenix's accounts, by `phoenix`'s readers.
//!
//! A missing account fails the call, so leaving one out cannot change a value.
use crate::basis::{BASIS_PROGRAM, SHARE_DECIMALS, SHARE_MINT_SEED};
use crate::phoenix::{
    asset_entry, read_exchange, read_trader, trader_equity, Collateral, PhoenixMarket, EXCHANGE, MARKETS,
};
use crate::price::{find_account, stalest, OraclePrice, Price, USD_VALUE_DECIMALS};
use crate::price_book::{price_of, require_accounts, PriceContext, PriceSource, TokenOracle};
use crate::OracleError;
use anchor_lang::prelude::*;
use anchor_spl::token::TokenAccount;
use vanna_credit_layer::interface::PriceChecks;
use vanna_options::state::{feed_account, per_contract, read_pyth, Config as Venue, IntentKind, Position, Series, Side};

pub use vanna_options::state::VENUE;
pub use vanna_options::ID as OPTIONS_PROGRAM;

pub const GAMMA_VAULT_SEED: &[u8] = b"gamma_vault";
/// The share mint's seed, the same as a basis vault's (`["share_mint", vault]`).
pub const GAMMA_SHARE_MINT_SEED: &[u8] = SHARE_MINT_SEED;

const NATIVE_MINT: Pubkey = pubkey!("So11111111111111111111111111111111111111112");
const TOKEN_PROGRAM: Pubkey = anchor_spl::token::ID;

/// A Pyth feed id from its 64 hex digits.
const fn feed_id(hex: &str) -> [u8; 32] {
    const fn digit(byte: u8) -> u8 {
        match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            _ => panic!("not a lowercase hex digit"),
        }
    }
    let bytes = hex.as_bytes();
    assert!(bytes.len() == 64);
    let mut id = [0u8; 32];
    let mut i = 0;
    while i < 32 {
        id[i] = digit(bytes[2 * i]) * 16 + digit(bytes[2 * i + 1]);
        i += 1;
    }
    id
}

/// One gamma vault a margin may hold shares of: its Phoenix market (a `MARKETS` symbol), its asset, its address
/// (`["gamma_vault", asset_mint]` under the vault program), and the asset's index on the options venue with that
/// index's Pyth feed.
#[derive(Clone, Copy, Debug)]
pub struct AllowedGammaVault {
    pub symbol: &'static str,
    pub asset_mint: Pubkey,
    pub address: Pubkey,
    pub underlying: u8,
    pub feed_id: [u8; 32],
}

/// The gamma vaults a margin may hold shares of: no other. To add one, add it here (its market must be in `MARKETS`)
/// and upgrade the oracle and the validator. Never take out a vault a margin still holds shares of: they could no longer
/// be valued. The venue's underlying and its feed are pinned too: if the venue moves an asset to another index or feed,
/// the shares stop pricing until the oracle is upgraded, so the venue's admin alone cannot change how they are valued.
pub const GAMMA_VAULTS: [AllowedGammaVault; 3] = [
    AllowedGammaVault {
        symbol: "SOL",
        asset_mint: NATIVE_MINT,
        address: pubkey!("CMS7a1zRUWwQnmRDLH9eSzjqZxntAzKsdHP3QcL5u5PT"),
        underlying: 2,
        feed_id: feed_id("ef0d8b6fda2ceba41da15d4095d1da392a0d2f8ed0c6c7bc0f4cfac8c280b56d"),
    },
    AllowedGammaVault {
        // Wormhole ETH: the vault never holds it, it only names the asset.
        symbol: "ETH",
        asset_mint: pubkey!("7vfCXTUXx5WJV5JADk17DUJ4ksgau7utNKj4b963voxs"),
        address: pubkey!("3ebQy2CuEFVT1X75zGHhkBLKXyjaxyVzTKm6UiYUmcTg"),
        underlying: 0,
        feed_id: feed_id("ff61491a931112ddf1bd8147cd1b641375f79f5825126d665480874634fd0ace"),
    },
    AllowedGammaVault {
        // Coinbase's cbBTC, likewise.
        symbol: "BTC",
        asset_mint: pubkey!("cbbtcf3aa214zXHbiAZQwf4122FBYbraNdFqgw4iMij"),
        address: pubkey!("t42oZ99YjyDrpYbZREoVJcWAevBT3AkSpGoXR4BjC39"),
        underlying: 1,
        feed_id: feed_id("e62df6c8b4a85fe1a67db44dc12de5db330f7ac66b72dc658afedf0f4a415b43"),
    },
];

/// The allowed gamma vault at `address`.
pub fn allowed_gamma_vault(address: &Pubkey) -> Option<&'static AllowedGammaVault> {
    GAMMA_VAULTS.iter().find(|vault| vault.address == *address)
}

impl AllowedGammaVault {
    /// Its market in `MARKETS`.
    pub fn market(&self) -> Option<&'static PhoenixMarket> {
        MARKETS.iter().find(|market| market.symbol == self.symbol)
    }
}

// The vault program's `GammaVault` account (Anchor: an 8-byte discriminator, then its fields in order).
pub const GAMMA_VAULT_DISCRIMINATOR: [u8; 8] = [22, 140, 179, 162, 133, 167, 159, 210];
pub const GAMMA_VAULT_LEN: usize = 397;
const ASSET_MINT: usize = 8;
const SHARE_MINT: usize = 40;
const AUTHORITY: usize = 72;
const USDC_ACCOUNT: usize = 104;
const TRADER_ACCOUNT: usize = 168;
const OPTIONS_POSITION: usize = 200;
const UNDERLYING: usize = 232;
const ASSET_ID: usize = 233;

/// The vault's virtual shares and dollar (USD at 9 decimals here): its share price formula, as a basis vault's.
const VIRTUAL_SHARES: u128 = 1_000_000;
const VIRTUAL_USD: u128 = 1_000_000_000;

fn key_at(data: &[u8], at: usize) -> Pubkey {
    Pubkey::new_from_array(data[at..at + 32].try_into().unwrap())
}

/// What the oracle reads from a gamma vault.
#[derive(Clone, Copy, Debug)]
pub struct GammaView {
    pub allowed: &'static AllowedGammaVault,
    pub share_mint: Pubkey,
    pub authority: Pubkey,
    pub usdc_account: Pubkey,
    pub trader_account: Pubkey,
    pub options_position: Pubkey,
    pub asset_id: u32,
}

/// One of `GAMMA_VAULTS`: at its address, owned by the vault program, a `GammaVault` on the asset and the venue index
/// it is listed with, whose options position is the venue's for its authority.
pub fn read_gamma_vault(info: &AccountInfo) -> Result<GammaView> {
    let allowed = allowed_gamma_vault(info.key).ok_or(OracleError::InvalidGammaVault)?;
    require_keys_eq!(*info.owner, BASIS_PROGRAM, OracleError::InvalidGammaVault);
    let data = info.try_borrow_data()?;
    require!(
        data.len() >= GAMMA_VAULT_LEN && data[..8] == GAMMA_VAULT_DISCRIMINATOR,
        OracleError::InvalidGammaVault
    );
    let view = GammaView {
        allowed,
        share_mint: key_at(&data, SHARE_MINT),
        authority: key_at(&data, AUTHORITY),
        usdc_account: key_at(&data, USDC_ACCOUNT),
        trader_account: key_at(&data, TRADER_ACCOUNT),
        options_position: key_at(&data, OPTIONS_POSITION),
        asset_id: u32::from_le_bytes(data[ASSET_ID..ASSET_ID + 4].try_into().unwrap()),
    };
    require_keys_eq!(key_at(&data, ASSET_MINT), allowed.asset_mint, OracleError::InvalidGammaVault);
    require!(data[UNDERLYING] == allowed.underlying, OracleError::InvalidGammaVault);
    require_keys_eq!(view.options_position, Position::address(&view.authority), OracleError::InvalidGammaVault);
    Ok(view)
}

/// A share mint's supply: the mint the price book names, owned by SPL Token, with the share decimals.
fn share_supply(info: &AccountInfo, decimals: u8) -> Result<u128> {
    require_keys_eq!(*info.owner, TOKEN_PROGRAM, OracleError::InvalidGammaVault);
    let data = info.try_borrow_data()?;
    require!(data.len() >= 82 && data[45] == 1 && data[44] == decimals, OracleError::InvalidGammaVault);
    Ok(u128::from(u64::from_le_bytes(data[36..44].try_into().unwrap())))
}

/// An options account straight onto the heap (a `Position` is close to 1 KB, an SBF stack frame 4 KB), checked to be
/// the venue's.
#[inline(never)]
fn read_options<T: AccountDeserialize>(info: &AccountInfo) -> Result<Box<T>> {
    require_keys_eq!(*info.owner, OPTIONS_PROGRAM, OracleError::InvalidGammaVault);
    let data = info.try_borrow_data()?;
    T::try_deserialize(&mut &data[..]).map(Box::new).map_err(|_| OracleError::InvalidGammaVault.into())
}

/// The vault's idle USDC: the authority's USDC account under SPL Token, the one every options payout lands in, of the
/// venue's USDC. While USDC's issuer has it frozen, nothing can be paid in or out of the vault: the share does not
/// price.
#[inline(never)]
fn idle_usdc(vault: &GammaView, venue: &Venue, accounts: &[AccountInfo]) -> Result<u64> {
    require_keys_eq!(
        vault.usdc_account,
        venue.margin_usdc_candidates(&vault.authority)[0],
        OracleError::InvalidGammaVault
    );
    let info = find_account(accounts, &vault.usdc_account)?;
    require_keys_eq!(*info.owner, TOKEN_PROGRAM, OracleError::InvalidGammaVault);
    let data = info.try_borrow_data()?;
    let account = TokenAccount::try_deserialize(&mut &data[..]).map_err(|_| OracleError::InvalidGammaVault)?;
    require!(
        account.mint == venue.usdc_mint && account.owner == vault.authority && !account.is_frozen(),
        OracleError::InvalidGammaVault
    );
    Ok(account.amount)
}

/// The vault's options position in USDC (6 dp, negative when its calls cost more than everything it holds there),
/// with the checks its Pyth price passed and that price's time (none when no leg needed a price).
#[derive(Clone, Copy, Debug)]
pub struct OptionsValue {
    pub usdc: i128,
    pub checks: PriceChecks,
    pub timestamp: Option<i64>,
}

/// The position as the venue would close it: the USDC it holds (every order's escrow, every written leg's collateral)
/// less buying every written call back at `Series::short_cost`, each leg at most the USDC behind it. A settled series
/// costs its fixed payout. Any other
/// series is priced at the venue's own Pyth feed for the vault's asset, read once. The vault never buys an option, so
/// a long leg counts nothing.
#[inline(never)]
pub fn options_value(vault: &GammaView, venue: &Venue, prices: &PriceContext) -> Result<OptionsValue> {
    let accounts = prices.accounts;
    let now = prices.now;
    let limits = &venue.limits;
    let position: Box<Position> = read_options(find_account(accounts, &vault.options_position)?)?;
    require_keys_eq!(position.margin, vault.authority, OracleError::InvalidGammaVault);
    let mut answer = OptionsValue { usdc: 0, checks: PriceChecks::ALL, timestamp: None };
    let mut spot: Option<u64> = None;
    let mut assets = 0u64;
    let mut costs = 0u64;
    for leg in position.legs.iter().filter(|leg| !leg.is_empty() && leg.side == Side::Short) {
        let series: Box<Series> = read_options(find_account(accounts, &leg.series)?)?;
        // The vault writes calls on its own asset only.
        require!(series.underlying == vault.allowed.underlying, OracleError::InvalidGammaVault);
        let cost = match series.settled {
            true => series.intrinsic(series.settlement_price),
            false => {
                let spot = match spot {
                    Some(spot) => spot,
                    None => {
                        let pyth = pyth_spot(vault, venue, prices)?;
                        answer.checks = answer.checks.intersection(pyth.checks);
                        answer.timestamp = Some(pyth.publish_time);
                        spot = Some(pyth.usdc);
                        pyth.usdc
                    }
                };
                series.short_cost(spot, now, limits)
            }
        };
        // At most the USDC behind the leg: its collateral and what a pending buy-back of it set aside. The venue never
        // takes more from a short, at settlement or in a liquidation, and takes the rest from its own buffer.
        let backing = position
            .intents
            .iter()
            .filter(|intent| intent.kind == IntentKind::CloseShort && intent.series == leg.series)
            .try_fold(leg.collateral, |total, intent| total.checked_add(intent.reserved))
            .ok_or(OracleError::MathOverflow)?;
        assets = assets.checked_add(leg.collateral).ok_or(OracleError::MathOverflow)?;
        costs = costs.checked_add(per_contract(cost, leg.amount)?.min(backing)).ok_or(OracleError::MathOverflow)?;
    }
    for intent in position.intents.iter().filter(|intent| intent.kind != IntentKind::None) {
        // Every order's USDC in escrow: a write's own, and the share of a leg's collateral a cover set aside.
        assets = assets
            .checked_add(intent.escrowed)
            .and_then(|total| total.checked_add(intent.reserved))
            .ok_or(OracleError::MathOverflow)?;
    }
    answer.usdc = i128::from(assets) - i128::from(costs);
    Ok(answer)
}

struct PythSpot {
    usdc: u64,
    publish_time: i64,
    checks: PriceChecks,
}

/// Spot from the venue's Pyth feed for the vault's asset, the price the venue closes and liquidates with: its index
/// there must still be listed with the feed pinned in `GAMMA_VAULTS`. Stale or too wide, it prices, without the check
/// it failed.
fn pyth_spot(vault: &GammaView, venue: &Venue, prices: &PriceContext) -> Result<PythSpot> {
    let allowed = vault.allowed;
    let underlying =
        venue.underlyings.get(usize::from(allowed.underlying)).ok_or(OracleError::InvalidGammaVault)?;
    require!(underlying.listed && underlying.feed_id == allowed.feed_id, OracleError::InvalidGammaVault);
    let pyth = read_pyth(find_account(prices.accounts, &feed_account(&allowed.feed_id))?, underlying)?;
    let fresh = prices.now.abs_diff(pyth.publish_time) <= u64::from(venue.limits.price_max_age_secs);
    let checks = PriceChecks::NONE
        .with(PriceChecks::FRESH, fresh)
        .with(PriceChecks::TWAP_OK, true)
        .with(PriceChecks::CONFIDENCE_OK, pyth.confidence_ok);
    Ok(PythSpot { usdc: pyth.usdc, publish_time: pyth.publish_time, checks })
}

/// The vault's Phoenix account, in USD at 9 decimals, with the checks its prices passed and their time. Its market is
/// the one it is listed with.
#[inline(never)]
fn phoenix_value(vault: &GammaView, prices: &PriceContext) -> Result<(i128, PriceChecks, i64)> {
    let accounts = prices.accounts;
    let market = vault.allowed.market().ok_or(OracleError::MarketNotAllowed)?;
    let exchange = read_exchange(find_account(accounts, &EXCHANGE)?)?;
    let entry = asset_entry(find_account(accounts, &exchange.perp_asset_map)?, vault.asset_id)?
        .ok_or(OracleError::MarketNotAllowed)?;
    require!(market.is(&entry.symbol), OracleError::MarketNotAllowed);
    // Phoenix's collateral token, priced by the book as for a margin's own Phoenix account.
    let source = prices.book.find(&exchange.canonical_mint).ok_or(OracleError::UnknownAsset)?;
    require_accounts(source, prices)?;
    let quote = price_of(source, prices)?;
    let collateral = Collateral { price: quote.price, decimals: source.decimals };
    let trader = find_account(accounts, &vault.trader_account)?;
    let Some(trader) = read_trader(trader, &vault.authority)? else {
        return Ok((0, quote.checks, quote.timestamp));
    };
    // Only the vault may move its positions.
    require!(
        trader.position_authority == Pubkey::default() || trader.position_authority == vault.authority,
        OracleError::InvalidGammaVault
    );
    let equity = trader_equity(&exchange, &trader, collateral, prices)?;
    Ok((equity.value, quote.checks.intersection(equity.checks), quote.timestamp))
}

/// `units` of a token at `price` (USD at 9 decimals), keeping the sign: a negative amount rounds its size up.
fn signed_usd(price: Price, units: i128, decimals: u8) -> Result<i128> {
    let size = price.value_of(units.unsigned_abs(), decimals, units < 0)?;
    let size = i128::try_from(size).map_err(|_| OracleError::MathOverflow)?;
    Ok(if units < 0 { -size } else { size })
}

/// A gamma vault's value in USD at 9 decimals, never below zero, with the checks its prices passed and the time of the
/// stalest: its idle USDC and options position at the book's USDC price, plus its Phoenix account.
#[inline(never)]
pub fn gamma_value(vault: &GammaView, prices: &PriceContext) -> Result<(u128, OraclePrice)> {
    let venue: Box<Venue> = read_options(find_account(prices.accounts, &VENUE)?)?;
    let idle = idle_usdc(vault, &venue, prices.accounts)?;
    let options = options_value(vault, &venue, prices)?;
    let usdc_source = prices.book.find(&venue.usdc_mint).ok_or(OracleError::UnknownAsset)?;
    require_accounts(usdc_source, prices)?;
    let usdc = price_of(usdc_source, prices)?;
    let units = i128::from(idle).checked_add(options.usdc).ok_or(OracleError::MathOverflow)?;
    let cash = signed_usd(usdc.price, units, usdc_source.decimals)?;
    let (phoenix, phoenix_checks, phoenix_time) = phoenix_value(vault, prices)?;
    let value = cash.checked_add(phoenix).ok_or(OracleError::MathOverflow)?.max(0);
    let mut timestamp = stalest(prices.now, usdc.timestamp, phoenix_time);
    if let Some(pyth_time) = options.timestamp {
        timestamp = stalest(prices.now, timestamp, pyth_time);
    }
    let checks = usdc.checks.intersection(options.checks).intersection(phoenix_checks);
    let quote = OraclePrice { checks, timestamp, alternate: None, twap: None, ..usdc };
    Ok((value as u128, quote))
}

/// One whole share: the vault's value over its supply, what a leaver is paid. Never above the vault's own share price
/// (its virtual share and dollar), which also prices a share before the first deposit.
pub fn gamma_share_price(source: &PriceSource, prices: &PriceContext) -> Result<OraclePrice> {
    let vault = read_gamma_vault(find_account(prices.accounts, &source.config.receipt_account)?)?;
    require_keys_eq!(vault.share_mint, source.mint, OracleError::InvalidGammaVault);
    let supply = share_supply(find_account(prices.accounts, &source.mint)?, source.decimals)?;
    let (value, quote) = gamma_value(&vault, prices)?;
    let one = 10u128.pow(u32::from(source.decimals));
    let scaled = |value: u128, supply: u128| -> Result<u128> {
        let value = value.checked_mul(one).ok_or(OracleError::MathOverflow)?;
        Ok(value / supply)
    };
    let virtual_price =
        scaled(value.checked_add(VIRTUAL_USD).ok_or(OracleError::MathOverflow)?, supply + VIRTUAL_SHARES)?;
    let per_share = match supply {
        0 => virtual_price,
        _ => scaled(value, supply)?.min(virtual_price),
    };
    Ok(OraclePrice { price: Price::new(per_share, -(USD_VALUE_DECIMALS as i32))?, ..quote })
}

pub struct GammaOracle;

impl TokenOracle for GammaOracle {
    /// Only the vault (`receipt_account`, one of `GAMMA_VAULTS`) and the vault program (`receipt_program`) are set, and
    /// the mint priced is the vault's share mint.
    fn validate(source: &PriceSource, prices: &PriceContext) -> Result<()> {
        let config = &source.config;
        require!(
            config.receipt_program == BASIS_PROGRAM && *config == config.receipt_only(0),
            OracleError::InvalidOracleConfig
        );
        require!(source.decimals == SHARE_DECIMALS, OracleError::InvalidOracleConfig);
        let vault = read_gamma_vault(find_account(prices.accounts, &config.receipt_account)?)?;
        require_keys_eq!(vault.share_mint, source.mint, OracleError::InvalidGammaVault);
        Ok(())
    }

    fn price(source: &PriceSource, prices: &PriceContext) -> Result<OraclePrice> {
        gamma_share_price(source, prices)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feed_ids_decode_from_hex() {
        let id = feed_id("ff61491a931112ddf1bd8147cd1b641375f79f5825126d665480874634fd0ace");
        assert_eq!(id[0], 0xff);
        assert_eq!(id[1], 0x61);
        assert_eq!(id[31], 0xce);
    }

    #[test]
    fn the_vaults_are_the_program_addresses_of_their_assets() {
        for vault in GAMMA_VAULTS {
            let (pda, _) =
                Pubkey::find_program_address(&[GAMMA_VAULT_SEED, vault.asset_mint.as_ref()], &BASIS_PROGRAM);
            assert_eq!(pda, vault.address, "{}", vault.symbol);
            assert!(vault.market().is_some(), "{} trades on a margin's Phoenix market", vault.symbol);
            assert!(allowed_gamma_vault(&vault.address).is_some());
            // Never a basis vault's address too.
            assert!(crate::basis::allowed_vault(&vault.address).is_none());
        }
        let indices: Vec<u8> = GAMMA_VAULTS.iter().map(|vault| vault.underlying).collect();
        assert_eq!(indices, [2, 0, 1], "the venue's indices: ETH 0, BTC 1, SOL 2");
    }

    #[test]
    fn negative_usdc_rounds_its_size_up() {
        let dollar = Price::new(1, 0).unwrap();
        assert_eq!(signed_usd(dollar, 1_500_000, 6).unwrap(), 1_500_000_000);
        assert_eq!(signed_usd(dollar, -1_500_000, 6).unwrap(), -1_500_000_000);
        let cheap = Price::new(999_999, -6).unwrap();
        assert_eq!(signed_usd(cheap, 1, 6).unwrap(), 999);
        assert_eq!(signed_usd(cheap, -1, 6).unwrap(), -1_000);
    }
}
