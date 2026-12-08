//! Vanna's oracle: the dollar value of every token a margin holds or owes.
pub mod basis;
pub mod gamma;
pub mod kamino;
pub mod market;
pub mod perena;
pub mod phoenix;
pub mod price;
pub mod price_book;

pub use market::{EMPTY_SCOPE_CHAIN, SCOPE_CHAIN_UNUSED};
pub use phoenix::{allowed_market, PhoenixMarket, MARKETS};
pub use price::{OraclePrice, Price};
pub use price_book::{
    find_price_book, get_token_price, price_of, OracleConfig, PriceBook, PriceContext, PriceSource, SourceKind,
    PRICE_BOOK_SEED,
};

use anchor_lang::prelude::*;
use anchor_spl::token_interface::Mint;
use vanna_credit_layer::interface::{require_protocol_admin, PriceQuery, PriceResult, VenuePrice, VenueQuery};

declare_id!("FXY5DRfekMUTbUp4uyCFpCZmCccrp6kPq3hTM4GRihnc");

#[program]
pub mod vanna_oracle {
    use super::*;

    /// Values every query (a margin's positions) in one call.
    pub fn get_price<'info>(ctx: Context<'info, GetPrice>, queries: Vec<PriceQuery>) -> Result<Vec<PriceResult>> {
        let accounts = ctx.remaining_accounts;
        let loader = AccountLoader::<PriceBook>::try_from(find_price_book(accounts)?)?;
        let book = loader.load()?;
        let prices = PriceContext { book: &book, accounts, now: Clock::get()?.unix_timestamp };
        queries.iter().map(|query| get_token_price(&prices, query)).collect()
    }

    pub fn open_price_book(ctx: Context<OpenPriceBook>) -> Result<()> {
        require_protocol_admin(&ctx.accounts.protocol_config, &ctx.accounts.admin)?;
        let mut book = ctx.accounts.price_book.load_init()?;
        book.bump = ctx.bumps.price_book;
        Ok(())
    }

    /// Sets which source prices a token and its setting; the source checks it and the token must price now.
    pub fn set_price_source<'info>(
        ctx: Context<'info, SetPriceSource<'info>>,
        kind: SourceKind,
        config: OracleConfig,
    ) -> Result<()> {
        require_protocol_admin(&ctx.accounts.protocol_config, &ctx.accounts.admin)?;
        let source = PriceSource::new(ctx.accounts.mint.key(), ctx.accounts.mint.decimals, kind, config);
        {
            let book = ctx.accounts.price_book.load()?;
            let prices =
                PriceContext { book: &book, accounts: ctx.remaining_accounts, now: Clock::get()?.unix_timestamp };
            kind.validate(&source, &prices)?;
            price_book::require_accounts(&source, &prices)?;
            price_of(&source, &prices)?;
        }
        ctx.accounts.price_book.load_mut()?.upsert(source)?;
        emit!(PriceSourceSet { mint: source.mint, kind, config });
        Ok(())
    }

    /// Values a margin's account at the perps venue: its equity there, the cautious value borrowing counts, the
    /// futures positions open, their notional and the initial margin they need. Reads the price book (for the venue's
    /// collateral token), Phoenix's exchange and asset map, the margin's trader account, and the orderbook and index
    /// feed of every market it holds a position in. The markets and their prices are `phoenix::MARKETS`.
    pub fn get_venue_price<'info>(ctx: Context<'info, GetPrice>, query: VenueQuery) -> Result<VenuePrice> {
        let accounts = ctx.remaining_accounts;
        let loader = AccountLoader::<PriceBook>::try_from(find_price_book(accounts)?)?;
        let book = loader.load()?;
        let prices = PriceContext { book: &book, accounts, now: Clock::get()?.unix_timestamp };
        phoenix::venue_price(&query, &prices)
    }
}

#[derive(Accounts)]
pub struct GetPrice {}

#[derive(Accounts)]
pub struct OpenPriceBook<'info> {
    pub admin: Signer<'info>,
    #[account(mut)]
    pub payer: Signer<'info>,
    /// CHECK: Vanna's `ProtocolConfig`, read for its admin.
    pub protocol_config: UncheckedAccount<'info>,
    #[account(init, payer = payer, space = 8 + std::mem::size_of::<PriceBook>(), seeds = [PRICE_BOOK_SEED], bump)]
    pub price_book: AccountLoader<'info, PriceBook>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct SetPriceSource<'info> {
    pub admin: Signer<'info>,
    /// CHECK: Vanna's `ProtocolConfig`, read for its admin.
    pub protocol_config: UncheckedAccount<'info>,
    #[account(mut, seeds = [PRICE_BOOK_SEED], bump = price_book.load()?.bump)]
    pub price_book: AccountLoader<'info, PriceBook>,
    pub mint: Box<InterfaceAccount<'info, Mint>>,
}

#[event]
pub struct PriceSourceSet {
    pub mint: Pubkey,
    pub kind: SourceKind,
    pub config: OracleConfig,
}

#[error_code]
pub enum OracleError {
    #[msg("Price must be positive")]
    InvalidPrice,
    #[msg("Math underflow")]
    MathUnderflow,
    #[msg("Division by zero")]
    DivisionByZero,
    #[msg("Oracle account is not owned by the expected program")]
    InvalidOracleOwner,
    #[msg("Oracle account is not a valid price feed")]
    InvalidPriceFeed,
    #[msg("No configured source returned a usable price")]
    PriceUnavailable,
    #[msg("Price source account is missing or does not match the configured one")]
    InvalidPriceSource,
    #[msg("Oracle configuration is invalid")]
    InvalidOracleConfig,
    #[msg("This price source is not supported for this asset")]
    UnsupportedPriceSource,
    #[msg("Kamino reserve account does not match the receipt or its layout")]
    InvalidKaminoAccounts,
    #[msg("The price book is full")]
    PriceBookFull,
    #[msg("Token has no price source in the book")]
    UnknownAsset,
    #[msg("Math overflow")]
    MathOverflow,
    #[msg("Perena account is not the receipt's vault or tranche state, or not owned by the configured program")]
    InvalidPerenaAccount,
    // Added with the Phoenix perps venue: after every earlier variant, so existing error codes keep their numbers.
    #[msg("Account is not the expected Phoenix exchange, trader, market, asset map or queue")]
    InvalidPhoenixAccount,
    #[msg("A margin may not trade this Phoenix market")]
    MarketNotAllowed,
    #[msg("Not a margin's account at a venue this oracle values")]
    NotAVenueHolding,
    #[msg("Instruction data is malformed")]
    MalformedInstruction,
    // Added with the Phoenix basis vaults: after every earlier variant, so existing error codes keep their numbers.
    #[msg("Account is not an allowed Phoenix basis vault, or not the share mint, asset or trader account it names")]
    InvalidBasisVault,
    // Added with the gamma vaults: after every earlier variant, so existing error codes keep their numbers.
    #[msg("Account is not an allowed gamma vault, or not the share mint, USDC account, options position, series or trader account it names")]
    InvalidGammaVault,
}
