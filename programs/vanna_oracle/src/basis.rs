//! A Phoenix basis vault's share (`vanna_hedging_vault`). One vault per asset (SOL, ETH, BTC) holds the
//! asset and an equal short on Phoenix, so it earns the funding longs pay shorts while its value stays flat in dollars.
//! A share is worth the vault's value over its supply, which is what the vault pays a leaver.
//!
//! The oracle values the vault itself and never takes a price the vault publishes:
//! - the asset it holds, at the market's index price (the `MARKETS` feed a margin's own Phoenix positions are marked
//!   at);
//! - its Phoenix account (USDC collateral, the short at the same index, the funding it is owed or owes, less the taker
//!   fee to close), through `phoenix::trader_equity`.
//!
//! The long asset and the short cancel, so the share price barely moves with the index.
//!
//! The three vaults are fixed here (`VAULTS`) by address. The validator lets a margin deposit into and withdraw from
//! these vaults and no other. Every account read is pinned:
//! - the vault, by address, owner and type;
//! - its share mint, asset account and trader account, by the keys the vault names;
//! - Phoenix's accounts, by `phoenix`'s readers.
//!
//! A missing account fails the call, so leaving one out cannot change a value.
use crate::phoenix::{
    asset_entry, index_price, read_exchange, read_trader, trader_equity, Collateral, PhoenixMarket, EXCHANGE, MARKETS,
};
use crate::price::{find_account, OraclePrice, Price};
use crate::price_book::{price_of, require_accounts, PriceContext, PriceSource, TokenOracle};
use crate::OracleError;
use anchor_lang::prelude::*;

/// The basis vaults' program.
pub const BASIS_PROGRAM: Pubkey = pubkey!("GtuQoYxzytGKtLqQGkYrVbsaPHTZN5jboP25DrSmKvGr");
pub const BASIS_VAULT_SEED: &[u8] = b"basis_vault";
pub const SHARE_MINT_SEED: &[u8] = b"share_mint";
/// Shares have 6 decimals; the first deposit mints one per dollar.
pub const SHARE_DECIMALS: u8 = 6;

const NATIVE_MINT: Pubkey = pubkey!("So11111111111111111111111111111111111111112");
const TOKEN_PROGRAM: Pubkey = anchor_spl::token::ID;

/// One basis vault a margin may hold shares of: its Phoenix market (a `MARKETS` symbol), the asset it holds and its
/// address (`["basis_vault", asset_mint]` under `BASIS_PROGRAM`).
#[derive(Clone, Copy, Debug)]
pub struct AllowedVault {
    pub symbol: &'static str,
    pub asset_mint: Pubkey,
    pub address: Pubkey,
}

/// The vaults a margin may hold shares of: no other. To add one, add it here (its market must be in `MARKETS`) and
/// upgrade the oracle and the validator. Never take out a vault a margin still holds shares of: they could no longer
/// be valued.
pub const VAULTS: [AllowedVault; 3] = [
    AllowedVault {
        symbol: "SOL",
        asset_mint: NATIVE_MINT,
        address: pubkey!("BLeEcGjJnbGQyDBeTgckreKnKD87xFDDBFTfQYEyZ1j7"),
    },
    AllowedVault {
        // Wormhole ETH.
        symbol: "ETH",
        asset_mint: pubkey!("7vfCXTUXx5WJV5JADk17DUJ4ksgau7utNKj4b963voxs"),
        address: pubkey!("7PwzomohGgy1WQeDRaJQs31UQqhapJk67gCg4zoL7znv"),
    },
    AllowedVault {
        // Coinbase's cbBTC.
        symbol: "BTC",
        asset_mint: pubkey!("cbbtcf3aa214zXHbiAZQwf4122FBYbraNdFqgw4iMij"),
        address: pubkey!("6qFcw8qCq2oxh1iqpYAKLw3Z7tUMj6APP4tNuHyosveZ"),
    },
];

/// The allowed vault at `address`.
pub fn allowed_vault(address: &Pubkey) -> Option<&'static AllowedVault> {
    VAULTS.iter().find(|vault| vault.address == *address)
}

impl AllowedVault {
    /// Its market in `MARKETS`.
    pub fn market(&self) -> Option<&'static PhoenixMarket> {
        MARKETS.iter().find(|market| market.symbol == self.symbol)
    }
}

// The vault program's `BasisVault` account (Anchor: an 8-byte discriminator, then its fields in order).
pub const VAULT_DISCRIMINATOR: [u8; 8] = [123, 245, 72, 41, 28, 175, 157, 209];
pub const VAULT_LEN: usize = 412;
const VAULT_KIND: usize = 8;
const VAULT_ASSET_MINT: usize = 9;
const VAULT_ASSET_DECIMALS: usize = 41;
const VAULT_ASSET_TOKEN_PROGRAM: usize = 42;
const VAULT_SHARE_MINT: usize = 74;
const VAULT_AUTHORITY: usize = 106;
const VAULT_ASSET_ACCOUNT: usize = 202;
const VAULT_TRADER_ACCOUNT: usize = 234;
const VAULT_ASSET_ID: usize = 266;
/// `VaultKind`: SOL held as native collateral in the trader account, or spot tokens.
const KIND_NATIVE_SOL: u8 = 0;
const KIND_SPOT: u8 = 1;

/// The vault's virtual shares and dollar (USD at 9 decimals here): its share price formula.
const VIRTUAL_SHARES: u128 = 1_000_000;
const VIRTUAL_USD: u128 = 1_000_000_000;

fn key_at(data: &[u8], at: usize) -> Pubkey {
    Pubkey::new_from_array(data[at..at + 32].try_into().unwrap())
}

fn u64_at(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}

/// What the oracle reads from a basis vault.
#[derive(Clone, Copy, Debug)]
pub struct VaultView {
    pub allowed: &'static AllowedVault,
    pub native_sol: bool,
    pub asset_mint: Pubkey,
    pub asset_decimals: u8,
    pub asset_token_program: Pubkey,
    pub share_mint: Pubkey,
    pub authority: Pubkey,
    pub asset_account: Pubkey,
    pub trader_account: Pubkey,
    pub asset_id: u32,
}

/// One of `VAULTS`: at its address, owned by the vault program, a `BasisVault` holding the asset it is listed with.
pub fn read_vault(info: &AccountInfo) -> Result<VaultView> {
    let allowed = allowed_vault(info.key).ok_or(OracleError::InvalidBasisVault)?;
    require_keys_eq!(*info.owner, BASIS_PROGRAM, OracleError::InvalidBasisVault);
    let data = info.try_borrow_data()?;
    require!(data.len() >= VAULT_LEN && data[..8] == VAULT_DISCRIMINATOR, OracleError::InvalidBasisVault);
    let view = VaultView {
        allowed,
        native_sol: data[VAULT_KIND] == KIND_NATIVE_SOL,
        asset_mint: key_at(&data, VAULT_ASSET_MINT),
        asset_decimals: data[VAULT_ASSET_DECIMALS],
        asset_token_program: key_at(&data, VAULT_ASSET_TOKEN_PROGRAM),
        share_mint: key_at(&data, VAULT_SHARE_MINT),
        authority: key_at(&data, VAULT_AUTHORITY),
        asset_account: key_at(&data, VAULT_ASSET_ACCOUNT),
        trader_account: key_at(&data, VAULT_TRADER_ACCOUNT),
        asset_id: u32::from_le_bytes(data[VAULT_ASSET_ID..VAULT_ASSET_ID + 4].try_into().unwrap()),
    };
    require!(matches!(data[VAULT_KIND], KIND_NATIVE_SOL | KIND_SPOT), OracleError::InvalidBasisVault);
    require_keys_eq!(view.asset_mint, allowed.asset_mint, OracleError::InvalidBasisVault);
    // The SOL vault, and only it, holds native SOL.
    require!(view.native_sol == (view.asset_mint == NATIVE_MINT), OracleError::InvalidBasisVault);
    // Every asset a vault holds is an SPL Token.
    require_keys_eq!(view.asset_token_program, TOKEN_PROGRAM, OracleError::InvalidBasisVault);
    Ok(view)
}

/// A share mint's supply: the mint the price book names, owned by SPL Token, with the share decimals.
fn share_supply(info: &AccountInfo, decimals: u8) -> Result<u128> {
    require_keys_eq!(*info.owner, TOKEN_PROGRAM, OracleError::InvalidBasisVault);
    let data = info.try_borrow_data()?;
    require!(data.len() >= 82 && data[45] == 1 && data[44] == decimals, OracleError::InvalidBasisVault);
    Ok(u128::from(u64_at(&data, 36)))
}

/// The asset the vault holds, in its smallest units: native SOL in its trader account above the rent floor (Phoenix
/// counts it as collateral, and the vault can take all of it out), or the tokens in its asset account.
fn asset_units(vault: &VaultView, prices: &PriceContext) -> Result<u64> {
    if vault.native_sol {
        let trader = find_account(prices.accounts, &vault.trader_account)?;
        let floor = Rent::get()?.minimum_balance(trader.data_len());
        return Ok(trader.lamports().saturating_sub(floor));
    }
    let info = find_account(prices.accounts, &vault.asset_account)?;
    require_keys_eq!(*info.owner, vault.asset_token_program, OracleError::InvalidBasisVault);
    let data = info.try_borrow_data()?;
    require!(data.len() >= 165, OracleError::InvalidBasisVault);
    require_keys_eq!(key_at(&data, 0), vault.asset_mint, OracleError::InvalidBasisVault);
    require_keys_eq!(key_at(&data, 32), vault.authority, OracleError::InvalidBasisVault);
    Ok(u64_at(&data, 64))
}

/// A basis vault's value in USD at 9 decimals, with the checks its prices passed and the time of the stalest:
/// its asset at the index, plus its Phoenix account's equity at the same index.
pub fn vault_value(vault: &VaultView, prices: &PriceContext) -> Result<(i128, OraclePrice)> {
    let accounts = prices.accounts;
    let market = vault.allowed.market().ok_or(OracleError::MarketNotAllowed)?;
    let exchange = read_exchange(find_account(accounts, &EXCHANGE)?)?;
    // The vault's market is the one it is listed with.
    let entry = asset_entry(find_account(accounts, &exchange.perp_asset_map)?, vault.asset_id)?
        .ok_or(OracleError::MarketNotAllowed)?;
    require!(market.is(&entry.symbol), OracleError::MarketNotAllowed);
    let index = index_price(&market.index_price, prices)?;

    let held = index.price.value_of(u128::from(asset_units(vault, prices)?), vault.asset_decimals, false)?;
    let held = i128::try_from(held).map_err(|_| OracleError::MathOverflow)?;

    // Phoenix's collateral token (PHUSD), priced by the book as for a margin's own Phoenix account.
    let source = prices.book.find(&exchange.canonical_mint).ok_or(OracleError::UnknownAsset)?;
    require_accounts(source, prices)?;
    let quote = price_of(source, prices)?;
    let collateral = Collateral { price: quote.price, decimals: source.decimals };
    let mut checks = index.checks.intersection(quote.checks);
    let trader = find_account(accounts, &vault.trader_account)?;
    let equity = match read_trader(trader, &vault.authority)? {
        None => 0,
        Some(trader) => {
            // Only the vault may move its positions.
            require!(
                trader.position_authority == Pubkey::default() || trader.position_authority == vault.authority,
                OracleError::InvalidBasisVault
            );
            let equity = trader_equity(&exchange, &trader, collateral, prices)?;
            checks = checks.intersection(equity.checks);
            equity.value
        }
    };
    let value = held.checked_add(equity).ok_or(OracleError::MathOverflow)?;
    let timestamp = crate::price::stalest(prices.now, index.timestamp, quote.timestamp);
    Ok((value, OraclePrice { checks, timestamp, alternate: None, twap: None, ..index }))
}

/// One whole share: the vault's value over its supply, what a leaver is paid. Never above the vault's own share price
/// (its virtual share and dollar), which also prices a share before the first deposit.
pub fn share_price(source: &PriceSource, prices: &PriceContext) -> Result<OraclePrice> {
    let vault = read_vault(find_account(prices.accounts, &source.config.receipt_account)?)?;
    require_keys_eq!(vault.share_mint, source.mint, OracleError::InvalidBasisVault);
    let supply = share_supply(find_account(prices.accounts, &source.mint)?, source.decimals)?;
    let (value, quote) = vault_value(&vault, prices)?;
    let value = u128::try_from(value).map_err(|_| OracleError::InvalidPrice)?;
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
    Ok(OraclePrice { price: Price::new(per_share, -(crate::price::USD_VALUE_DECIMALS as i32))?, ..quote })
}

pub struct BasisOracle;

impl TokenOracle for BasisOracle {
    /// Only the vault (`receipt_account`, one of `VAULTS`) and the vault program (`receipt_program`) are set, and the
    /// mint priced is the vault's share mint.
    fn validate(source: &PriceSource, prices: &PriceContext) -> Result<()> {
        let config = &source.config;
        require!(
            config.receipt_program == BASIS_PROGRAM && *config == config.receipt_only(0),
            OracleError::InvalidOracleConfig
        );
        require!(source.decimals == SHARE_DECIMALS, OracleError::InvalidOracleConfig);
        let vault = read_vault(find_account(prices.accounts, &config.receipt_account)?)?;
        require_keys_eq!(vault.share_mint, source.mint, OracleError::InvalidBasisVault);
        Ok(())
    }

    fn price(source: &PriceSource, prices: &PriceContext) -> Result<OraclePrice> {
        share_price(source, prices)
    }
}
