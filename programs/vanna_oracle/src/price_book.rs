//! The price book: the interface every price source implements, which source prices each mint and with what
//! setting, and the one entry point that prices a query through it.
use crate::basis::BasisOracle;
use crate::gamma::GammaOracle;
use crate::kamino::KaminoOracle;
use crate::market::{MarketOracle, EMPTY_SCOPE_CHAIN};
use crate::perena::PerenaOracle;
use crate::price::{find_account, OraclePrice};
use crate::OracleError;
use anchor_lang::prelude::*;
use vanna_credit_layer::interface::{PriceChecks, PriceQuery, PriceResult};

pub struct PriceContext<'a, 'info> {
    pub book: &'a PriceBook,
    pub accounts: &'a [AccountInfo<'info>],
    pub now: i64,
}

pub trait TokenOracle {
    /// Refuses a setting this source cannot price with.
    fn validate(source: &PriceSource, prices: &PriceContext) -> Result<()>;
    /// The price of one whole token.
    fn price(source: &PriceSource, prices: &PriceContext) -> Result<OraclePrice>;
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceKind {
    Market,
    Kamino,
    Perena,
    // Added with the Phoenix basis vaults: after every earlier kind, so stored kinds keep their bytes.
    PhoenixBasis,
    // Added with the gamma vaults: after every earlier kind, so stored kinds keep their bytes.
    PhoenixGamma,
}

impl SourceKind {
    /// Stored as 1, 2, 3, 4, 5; 0 is an entry from before kinds existed and prices nothing.
    pub fn byte(self) -> u8 {
        self as u8 + 1
    }

    pub fn from_byte(byte: u8) -> Option<Self> {
        [SourceKind::Market, SourceKind::Kamino, SourceKind::Perena, SourceKind::PhoenixBasis, SourceKind::PhoenixGamma]
            .get(usize::from(byte).checked_sub(1)?)
            .copied()
    }

    pub fn validate(self, source: &PriceSource, prices: &PriceContext) -> Result<()> {
        match self {
            SourceKind::Market => MarketOracle::validate(source, prices),
            SourceKind::Kamino => KaminoOracle::validate(source, prices),
            SourceKind::Perena => PerenaOracle::validate(source, prices),
            SourceKind::PhoenixBasis => BasisOracle::validate(source, prices),
            SourceKind::PhoenixGamma => GammaOracle::validate(source, prices),
        }
    }

    pub fn price(self, source: &PriceSource, prices: &PriceContext) -> Result<OraclePrice> {
        match self {
            SourceKind::Market => MarketOracle::price(source, prices),
            SourceKind::Kamino => KaminoOracle::price(source, prices),
            SourceKind::Perena => PerenaOracle::price(source, prices),
            SourceKind::PhoenixBasis => BasisOracle::price(source, prices),
            SourceKind::PhoenixGamma => GammaOracle::price(source, prices),
        }
    }
}

/// A source's setting. Market reads the Scope and Pyth fields and the bounds; Kamino only `receipt_account` (the
/// reserve) and `receipt_program`; Perena those and `max_age_secs`; PhoenixBasis and PhoenixGamma `receipt_account` (the
/// vault) and `receipt_program` (the vault program). Every other field stays at its default.
#[repr(C)]
#[derive(
    Clone, Copy, bytemuck::Pod, bytemuck::Zeroable, AnchorSerialize, AnchorDeserialize, InitSpace, Debug, PartialEq, Eq,
)]
pub struct OracleConfig {
    pub scope_prices: Pubkey,
    pub scope_chain: [u16; 4],
    pub scope_twap_chain: [u16; 4],
    pub pyth_price: Pubkey,
    pub pyth_factor: Pubkey,
    pub receipt_account: Pubkey,
    pub receipt_program: Pubkey,
    pub max_age_secs: u32,
    pub max_twap_divergence_bps: u16,
    pub max_confidence_bps: u16,
}

impl Default for OracleConfig {
    fn default() -> Self {
        Self { scope_chain: EMPTY_SCOPE_CHAIN, scope_twap_chain: EMPTY_SCOPE_CHAIN, ..bytemuck::Zeroable::zeroed() }
    }
}

impl OracleConfig {
    pub fn uses_scope(&self) -> bool {
        self.scope_prices != Pubkey::default()
    }

    pub fn uses_pyth(&self) -> bool {
        self.pyth_price != Pubkey::default()
    }

    pub fn uses_pyth_factor(&self) -> bool {
        self.pyth_factor != Pubkey::default()
    }

    pub fn uses_receipt(&self) -> bool {
        self.receipt_account != Pubkey::default()
    }

    pub fn twap_check_enabled(&self) -> bool {
        self.max_twap_divergence_bps > 0
    }

    pub fn accounts(&self) -> impl Iterator<Item = Pubkey> {
        [self.scope_prices, self.pyth_price, self.pyth_factor, self.receipt_account]
            .into_iter()
            .filter(|key| *key != Pubkey::default())
    }

    /// Only the receipt fields (and `max_age_secs`) set.
    pub fn receipt_only(&self, max_age_secs: u32) -> Self {
        Self {
            receipt_account: self.receipt_account,
            receipt_program: self.receipt_program,
            max_age_secs,
            ..Self::default()
        }
    }
}

pub const PRICE_BOOK_SEED: &[u8] = b"price_book";
pub const MAX_SOURCES: usize = 32;

#[zero_copy]
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PriceSource {
    pub mint: Pubkey,
    pub decimals: u8,
    pub kind: u8,
    pub padding: [u8; 2],
    pub config: OracleConfig,
}

impl PriceSource {
    pub fn new(mint: Pubkey, decimals: u8, kind: SourceKind, config: OracleConfig) -> Self {
        Self { mint, decimals, kind: kind.byte(), padding: [0; 2], config }
    }

    pub fn kind(&self) -> Result<SourceKind> {
        SourceKind::from_byte(self.kind).ok_or_else(|| OracleError::PriceUnavailable.into())
    }
}

#[account(zero_copy)]
pub struct PriceBook {
    pub bump: u8,
    pub count: u8,
    pub padding: [u8; 2],
    pub sources: [PriceSource; MAX_SOURCES],
}

impl PriceBook {
    pub fn find(&self, mint: &Pubkey) -> Option<&PriceSource> {
        self.sources[..self.count as usize].iter().find(|source| source.mint == *mint)
    }

    pub fn upsert(&mut self, source: PriceSource) -> Result<()> {
        let count = self.count as usize;
        match self.sources[..count].iter_mut().find(|existing| existing.mint == source.mint) {
            Some(existing) => *existing = source,
            None => {
                require!(count < MAX_SOURCES, OracleError::PriceBookFull);
                self.sources[count] = source;
                self.count += 1;
            }
        }
        Ok(())
    }
}

pub fn price_of(source: &PriceSource, prices: &PriceContext) -> Result<OraclePrice> {
    source.kind()?.price(source, prices)
}

/// Every account the setting names must be passed, so no caller can leave out a feed that would lower or check a price.
pub fn require_accounts(source: &PriceSource, prices: &PriceContext) -> Result<()> {
    for key in source.config.accounts() {
        find_account(prices.accounts, &key)?;
    }
    Ok(())
}

/// A holding whose price fails counts 0 with no checks; a failing debt price or a missing account fails the call.
pub fn get_token_price(prices: &PriceContext, query: &PriceQuery) -> Result<PriceResult> {
    let source = prices.book.find(&query.asset).ok_or(OracleError::UnknownAsset)?;
    require_accounts(source, prices)?;
    let price = match price_of(source, prices) {
        Ok(price) => price,
        Err(error) if !query.liability && !is_missing_account(&error) => {
            return Ok(PriceResult { value: 0, borrow_value: 0, checks: PriceChecks::NONE.0 })
        }
        Err(error) => return Err(error),
    };
    let value = price.cautious_value_of(query.amount, source.decimals, query.liability)?;
    let borrow_value = match (query.liability, price.twap_value_of(query.amount, source.decimals, query.liability)?) {
        (true, Some(twap)) => value.max(twap),
        (false, Some(twap)) => value.min(twap),
        _ => value,
    };
    Ok(PriceResult { value, borrow_value, checks: price.checks.0 })
}

fn is_missing_account(error: &anchor_lang::error::Error) -> bool {
    matches!(error, anchor_lang::error::Error::AnchorError(anchor)
        if anchor.error_code_number == u32::from(OracleError::InvalidPriceSource))
}

/// Found by owner and discriminator: only `open_price_book` writes one, at the one PDA.
pub fn find_price_book<'a, 'info>(accounts: &'a [AccountInfo<'info>]) -> Result<&'a AccountInfo<'info>> {
    use anchor_lang::Discriminator;
    accounts
        .iter()
        .find(|account| {
            *account.owner == crate::ID
                && account.try_borrow_data().is_ok_and(|data| data.starts_with(PriceBook::DISCRIMINATOR))
        })
        .ok_or_else(|| OracleError::InvalidPriceSource.into())
}
