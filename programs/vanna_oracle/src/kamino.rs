//! A Kamino receipt: the liquidity token's price from the price book times the reserve's exchange rate.
use crate::price::{find_account, OraclePrice, Price};
use crate::price_book::{price_of, require_accounts, OracleConfig, PriceContext, PriceSource, SourceKind, TokenOracle};
use crate::OracleError;
use anchor_lang::prelude::*;

pub struct KaminoOracle;

impl TokenOracle for KaminoOracle {
    fn validate(source: &PriceSource, prices: &PriceContext) -> Result<()> {
        let config = &source.config;
        require!(
            config.uses_receipt() && config.receipt_program != Pubkey::default(),
            OracleError::InvalidOracleConfig
        );
        require!(*config == config.receipt_only(0), OracleError::InvalidOracleConfig);
        let (rate, underlying) = underlying_of(source, prices)?;
        require!(underlying.decimals == rate.liquidity_decimals, OracleError::InvalidKaminoAccounts);
        Ok(())
    }

    fn price(source: &PriceSource, prices: &PriceContext) -> Result<OraclePrice> {
        let (rate, underlying) = underlying_of(source, prices)?;
        require_accounts(underlying, prices)?;
        let per_underlying = price_of(underlying, prices)?;
        per_underlying.map_prices(|price| rate.price_per_receipt(price, source.decimals))
    }
}

/// The reserve's rate and its liquidity token's market source (no receipt of a receipt).
fn underlying_of<'a>(source: &PriceSource, prices: &PriceContext<'a, '_>) -> Result<(ReserveRate, &'a PriceSource)> {
    let config: &OracleConfig = &source.config;
    let rate =
        reserve_rate(find_account(prices.accounts, &config.receipt_account)?, &config.receipt_program, &source.mint)?;
    let underlying = prices.book.find(&rate.liquidity_mint).ok_or(OracleError::UnknownAsset)?;
    require!(underlying.kind()? == SourceKind::Market, OracleError::UnsupportedPriceSource);
    Ok((rate, underlying))
}

pub const RESERVE_DISCRIMINATOR: [u8; 8] = [43, 242, 204, 202, 26, 247, 59, 127];
pub const RESERVE_LEN: usize = 8_624;
pub const RESERVE_VERSION: u64 = 1;

// Where a version-1 Kamino `Reserve` keeps the fields its exchange rate needs.
/// `version`, u64.
const VERSION_AT: usize = 8;
/// `liquidity.mint_pubkey`.
const LIQUIDITY_MINT: usize = 128;
/// `liquidity.available_amount`, u64.
const LIQUIDITY_AVAILABLE: usize = 224;
/// `liquidity.borrowed_amount_sf`, u128 with 60 fraction bits.
const LIQUIDITY_BORROWED_SF: usize = 232;
/// `liquidity.mint_decimals`, u64.
const LIQUIDITY_DECIMALS: usize = 272;
/// `liquidity.accumulated_protocol_fees_sf`, u128 with 60 fraction bits.
const PROTOCOL_FEES_SF: usize = 344;
/// `liquidity.accumulated_referrer_fees_sf`, u128 with 60 fraction bits.
const REFERRER_FEES_SF: usize = 360;
/// `liquidity.pending_referrer_fees_sf`, u128 with 60 fraction bits.
const PENDING_REFERRER_FEES_SF: usize = 376;
/// `collateral.mint_pubkey`: the receipt's mint.
const COLLATERAL_MINT: usize = 2_560;
/// `collateral.mint_total_supply`, u64.
const COLLATERAL_SUPPLY: usize = 2_592;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReserveRate {
    pub liquidity_mint: Pubkey,
    pub liquidity_decimals: u8,
    pub total_liquidity: u128,
    pub collateral_supply: u64,
}

impl ReserveRate {
    /// One whole receipt's price: `price × total_liquidity / collateral_supply`, in the receipt's decimals.
    pub fn price_per_receipt(&self, price: Price, receipt_decimals: u8) -> Result<Price> {
        require!(self.collateral_supply > 0, OracleError::InvalidKaminoAccounts);
        let shift = i32::from(receipt_decimals) - i32::from(self.liquidity_decimals);
        price.scaled(self.total_liquidity, u128::from(self.collateral_supply), shift)
    }
}

/// Kamino's `collateral_exchange_rate`: available + borrowed − fees, over the receipt supply.
pub fn reserve_rate(reserve: &AccountInfo, program: &Pubkey, receipt_mint: &Pubkey) -> Result<ReserveRate> {
    require_keys_eq!(*reserve.owner, *program, OracleError::InvalidKaminoAccounts);
    let data = reserve.try_borrow_data()?;
    require!(data.len() == RESERVE_LEN && data[..8] == RESERVE_DISCRIMINATOR, OracleError::InvalidKaminoAccounts);
    let receipt = &data[COLLATERAL_MINT..COLLATERAL_MINT + 32];
    require!(receipt == receipt_mint.as_ref(), OracleError::InvalidKaminoAccounts);

    let u64_at = |at: usize| u64::from_le_bytes(data[at..at + 8].try_into().unwrap());
    let u128_at = |at: usize| u128::from_le_bytes(data[at..at + 16].try_into().unwrap());
    require!(u64_at(VERSION_AT) == RESERVE_VERSION, OracleError::InvalidKaminoAccounts);
    let liquidity_decimals = u64_at(LIQUIDITY_DECIMALS);
    require!(liquidity_decimals <= 18, OracleError::InvalidKaminoAccounts);
    let total_sf = (u128::from(u64_at(LIQUIDITY_AVAILABLE)) << 60)
        .checked_add(u128_at(LIQUIDITY_BORROWED_SF))
        .ok_or(OracleError::MathOverflow)?
        .checked_sub(u128_at(PROTOCOL_FEES_SF))
        .ok_or(OracleError::MathUnderflow)?
        .checked_sub(u128_at(REFERRER_FEES_SF))
        .ok_or(OracleError::MathUnderflow)?
        .checked_sub(u128_at(PENDING_REFERRER_FEES_SF))
        .ok_or(OracleError::MathUnderflow)?;
    Ok(ReserveRate {
        liquidity_mint: Pubkey::new_from_array(data[LIQUIDITY_MINT..LIQUIDITY_MINT + 32].try_into().unwrap()),
        liquidity_decimals: liquidity_decimals as u8,
        total_liquidity: total_sf >> 60,
        collateral_supply: u64_at(COLLATERAL_SUPPLY),
    })
}
