//! The factory: the program's config, its admin, the World markets it accepts, and `create_pool`, which deploys one
//! pool per market. The counterpart of the Solidity `OutcomeYieldPoolFactory`.
//!
//! The Solidity factory is permissionless and has no admin: its yield vault takes the collateral as is. Here the config
//! adds one role, and it cannot move a pool's funds: the admin curates which World markets may get a pool.

use crate::interface::predict;
use crate::program::OutcomeYieldPool;
use crate::state::*;
use anchor_lang::prelude::*;
use anchor_spl::associated_token::AssociatedToken;
use anchor_spl::token_2022::Token2022;
use anchor_spl::token_interface::{Mint, TokenAccount};

/* CONFIG */

#[derive(Accounts)]
pub struct InitializeConfig<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(init, payer = admin, space = 8 + Config::INIT_SPACE, seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    #[account(constraint = program.programdata_address()? == Some(program_data.key()) @ PoolError::Unauthorized)]
    pub program: Program<'info, OutcomeYieldPool>,
    #[account(constraint = program_data.upgrade_authority_address == Some(admin.key()) @ PoolError::Unauthorized)]
    pub program_data: Account<'info, ProgramData>,
    pub system_program: Program<'info, System>,
}

/// Only the program's upgrade authority can bootstrap the admin. A deployed program is not invocable until the next
/// slot, so without this check anyone watching the deployment could claim the config first.
pub fn initialize_config(ctx: Context<InitializeConfig>) -> Result<()> {
    ctx.accounts.config.set_inner(Config {
        admin: ctx.accounts.admin.key(),
        pending_admin: Pubkey::default(),
        bump: ctx.bumps.config,
    });
    Ok(())
}

#[derive(Accounts)]
pub struct AdminOnly<'info> {
    pub admin: Signer<'info>,
    #[account(mut, seeds = [CONFIG_SEED], bump = config.bump, has_one = admin @ PoolError::Unauthorized)]
    pub config: Account<'info, Config>,
}

/// First step of an admin handover: proposes `new_admin`, who must accept with `accept_admin`. The current admin keeps
/// every right until then, and can replace the proposal, or withdraw it by proposing `Pubkey::default()`.
pub fn set_admin(ctx: Context<AdminOnly>, new_admin: Pubkey) -> Result<()> {
    ctx.accounts.config.pending_admin = new_admin;
    emit!(AdminProposed { admin: ctx.accounts.admin.key(), proposed: new_admin });
    Ok(())
}

#[derive(Accounts)]
pub struct AcceptAdmin<'info> {
    pub new_admin: Signer<'info>,
    #[account(
        mut,
        seeds = [CONFIG_SEED],
        bump = config.bump,
        constraint = config.pending_admin == new_admin.key() @ PoolError::NotPendingAdmin
    )]
    pub config: Account<'info, Config>,
}

/// Second step of an admin handover: the proposed key signs and becomes the admin. The proposal is cleared, so it
/// cannot be accepted twice. Nobody can sign for `Pubkey::default()`, so a withdrawn proposal cannot be accepted.
pub fn accept_admin(ctx: Context<AcceptAdmin>) -> Result<()> {
    let config = &mut ctx.accounts.config;
    let previous = config.admin;
    config.admin = ctx.accounts.new_admin.key();
    config.pending_admin = Pubkey::default();
    emit!(AdminAccepted { previous, admin: config.admin });
    Ok(())
}

/* MARKETS */

#[derive(Accounts)]
pub struct AllowMarket<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump, has_one = admin @ PoolError::Unauthorized)]
    pub config: Account<'info, Config>,
    /// CHECK: parsed and validated by `predict::read_market`.
    pub market: UncheckedAccount<'info>,
    #[account(
        init,
        payer = admin,
        space = 8 + AllowedMarket::INIT_SPACE,
        seeds = [ALLOWED_MARKET_SEED, market.key().as_ref()],
        bump
    )]
    pub allowed_market: Account<'info, AllowedMarket>,
    pub system_program: Program<'info, System>,
}

pub fn allow_market(ctx: Context<AllowMarket>) -> Result<()> {
    let view = predict::read_market(&ctx.accounts.market)?;
    require_keys_eq!(view.collateral_mint, CASH_MINT, PoolError::InvalidCollateral);

    let market = ctx.accounts.market.key();
    ctx.accounts.allowed_market.set_inner(AllowedMarket { market, bump: ctx.bumps.allowed_market });
    emit!(MarketAllowed { market });
    Ok(())
}

#[derive(Accounts)]
pub struct DisallowMarket<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump, has_one = admin @ PoolError::Unauthorized)]
    pub config: Account<'info, Config>,
    #[account(
        mut,
        close = admin,
        seeds = [ALLOWED_MARKET_SEED, allowed_market.market.as_ref()],
        bump = allowed_market.bump
    )]
    pub allowed_market: Account<'info, AllowedMarket>,
}

/// Stops new pools for the market. Pools that already exist keep serving their holders.
pub fn disallow_market(ctx: Context<DisallowMarket>) -> Result<()> {
    emit!(MarketDisallowed { market: ctx.accounts.allowed_market.market });
    Ok(())
}

/* POOLS */

/// The pool's three token accounts are `init_if_needed`: anyone can create an associated token account for any address,
/// including a pool PDA that doesn't exist yet, so a plain `init` would let anyone block a market's only pool for the
/// price of one account. Anchor still checks each one's mint, owner and token program, and only the associated-token
/// program can create an account at those addresses, so an existing one is always an ordinary account of the pool.
#[derive(Accounts)]
pub struct CreatePool<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    #[account(seeds = [ALLOWED_MARKET_SEED, market.key().as_ref()], bump = allowed_market.bump)]
    pub allowed_market: Box<Account<'info, AllowedMarket>>,
    /// CHECK: parsed and validated by `predict::read_market`.
    pub market: UncheckedAccount<'info>,
    #[account(address = CASH_MINT @ PoolError::InvalidCollateral, mint::token_program = token_program)]
    pub collateral_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(mint::token_program = token_program)]
    pub yes_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(mint::token_program = token_program)]
    pub no_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(
        init,
        payer = payer,
        space = 8 + Pool::INIT_SPACE,
        seeds = [POOL_SEED, market.key().as_ref()],
        bump
    )]
    pub pool: Box<Account<'info, Pool>>,
    #[account(
        init,
        payer = payer,
        seeds = [YES_SHARES_SEED, pool.key().as_ref()],
        bump,
        mint::decimals = collateral_mint.decimals + SHARE_DECIMALS_OFFSET,
        mint::authority = pool,
        mint::token_program = token_program
    )]
    pub yes_share_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(
        init,
        payer = payer,
        seeds = [NO_SHARES_SEED, pool.key().as_ref()],
        bump,
        mint::decimals = collateral_mint.decimals + SHARE_DECIMALS_OFFSET,
        mint::authority = pool,
        mint::token_program = token_program
    )]
    pub no_share_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(
        init_if_needed,
        payer = payer,
        associated_token::mint = collateral_mint,
        associated_token::authority = pool,
        associated_token::token_program = token_program
    )]
    pub pool_cash: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(
        init_if_needed,
        payer = payer,
        associated_token::mint = yes_mint,
        associated_token::authority = pool,
        associated_token::token_program = token_program
    )]
    pub pool_yes: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(
        init_if_needed,
        payer = payer,
        associated_token::mint = no_mint,
        associated_token::authority = pool,
        associated_token::token_program = token_program
    )]
    pub pool_no: Box<InterfaceAccount<'info, TokenAccount>>,
    pub token_program: Program<'info, Token2022>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

/// Creates the pool for an allowed World market (Solidity: `deployPool`). Permissionless.
pub fn create_pool(ctx: Context<CreatePool>) -> Result<()> {
    let a = &ctx.accounts;

    let market = predict::read_market(&a.market)?;
    require_keys_eq!(market.collateral_mint, CASH_MINT, PoolError::InvalidCollateral);
    require_keys_eq!(a.yes_mint.key(), market.yes_mint, PoolError::OutcomeMintMismatch);
    require_keys_eq!(a.no_mint.key(), market.no_mint, PoolError::OutcomeMintMismatch);

    let pool = Pool {
        market: a.market.key(),
        yes_mint: market.yes_mint,
        no_mint: market.no_mint,
        market_cash_vault: market.cash_vault,
        yes_share_mint: a.yes_share_mint.key(),
        no_share_mint: a.no_share_mint.key(),
        pool_cash: a.pool_cash.key(),
        pool_yes: a.pool_yes.key(),
        pool_no: a.pool_no.key(),
        bump: ctx.bumps.pool,
    };

    emit!(PoolCreated {
        pool: a.pool.key(),
        market: pool.market,
        yes_share_mint: pool.yes_share_mint,
        no_share_mint: pool.no_share_mint,
    });
    ctx.accounts.pool.set_inner(pool);
    Ok(())
}
