//! A lending pool (Earn) for a registered asset: `admin_initialize_reserve` opens it, `ConfigUpdate::Reserve` changes
//! its settings, and `admin_collect_protocol_fees` pays the treasury its share of the interest.
use crate::constants::*;
use crate::errors::VannaError;
use crate::events::*;
use crate::state::asset_config::AssetConfig;
use crate::state::protocol_config::ProtocolConfig;
use crate::state::reserve::{RateCurve, Reserve};
use crate::token::transfer;
use anchor_lang::prelude::*;
use anchor_spl::associated_token::AssociatedToken;
use anchor_spl::token::{Mint as TokenMint, Token};
use anchor_spl::token_interface::{Mint, TokenAccount, TokenInterface};

#[derive(Accounts)]
pub struct AdminInitializeReserve<'info> {
    pub admin: Signer<'info>,
    #[account(mut)]
    pub payer: Signer<'info>,
    #[account(
        seeds = [PROTOCOL_SEED],
        bump = protocol_config.bump,
        has_one = admin @ VannaError::Unauthorized
    )]
    pub protocol_config: Box<Account<'info, ProtocolConfig>>,
    #[account(
        mut,
        seeds = [ASSET_SEED, underlying_mint.key().as_ref()],
        bump = asset_config.bump
    )]
    pub asset_config: Box<Account<'info, AssetConfig>>,
    #[account(mint::token_program = token_program)]
    pub underlying_mint: Box<InterfaceAccount<'info, Mint>>,
    /// One pool per mint: `init` refuses a second.
    #[account(
        init,
        payer = payer,
        space = 8 + Reserve::INIT_SPACE,
        seeds = [RESERVE_SEED, underlying_mint.key().as_ref()],
        bump
    )]
    pub reserve: Box<Account<'info, Reserve>>,
    /// The reserve's associated token account. Anyone can create it first, since the reserve's address is known, so
    /// `init_if_needed` keeps that from blocking the pool; tokens sent to it before count for nobody.
    #[account(
        init_if_needed,
        payer = payer,
        associated_token::mint = underlying_mint,
        associated_token::authority = reserve,
        associated_token::token_program = token_program,
    )]
    pub liquidity_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    /// The lenders' share token, minted only by the reserve.
    #[account(
        init,
        payer = payer,
        mint::decimals = underlying_mint.decimals,
        mint::authority = reserve,
        mint::token_program = share_token_program,
        seeds = [SHARE_MINT_SEED, underlying_mint.key().as_ref()],
        bump
    )]
    pub share_mint: Box<Account<'info, TokenMint>>,
    pub token_program: Interface<'info, TokenInterface>,
    pub share_token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

pub fn admin_initialize_reserve(
    ctx: Context<AdminInitializeReserve>,
    rate_curve: RateCurve,
    reserve_factor_bps: u16,
    supply_cap: u64,
    borrow_cap: u64,
    status: u8,
) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let bump = ctx.bumps.reserve;
    let AdminInitializeReserve { asset_config, underlying_mint, reserve, liquidity_vault, share_mint, .. } =
        ctx.accounts;
    // A new account is zeroed: no supply, no borrows, no fees yet.
    reserve.configure(rate_curve, reserve_factor_bps, supply_cap, borrow_cap, status)?;
    reserve.asset_config = asset_config.key();
    reserve.underlying_mint = underlying_mint.key();
    reserve.liquidity_vault = liquidity_vault.key();
    reserve.share_mint = share_mint.key();
    reserve.last_update_timestamp = now;
    reserve.bump = bump;
    asset_config.reserve = reserve.key();

    emit!(ReserveInitialized {
        reserve: reserve.key(),
        underlying_mint: reserve.underlying_mint,
        liquidity_vault: reserve.liquidity_vault,
        share_mint: reserve.share_mint,
        rate_curve,
        reserve_factor_bps,
        supply_cap,
        borrow_cap,
        status,
        timestamp: now,
    });
    Ok(())
}

#[derive(Accounts)]
pub struct AdminCollectProtocolFees<'info> {
    pub admin: Signer<'info>,
    #[account(
        seeds = [PROTOCOL_SEED],
        bump = protocol_config.bump,
        has_one = admin @ VannaError::Unauthorized
    )]
    pub protocol_config: Box<Account<'info, ProtocolConfig>>,
    #[account(mint::token_program = token_program)]
    pub underlying_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(
        mut,
        seeds = [RESERVE_SEED, underlying_mint.key().as_ref()],
        bump = reserve.bump
    )]
    pub reserve: Box<Account<'info, Reserve>>,
    #[account(mut, address = reserve.liquidity_vault @ VannaError::InvalidVault)]
    pub liquidity_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    /// Any account of the treasury's for the pool's mint: the fees can go nowhere else. Never the pool's own vault:
    /// Anchor refuses the same mutable account twice.
    #[account(
        mut,
        token::mint = underlying_mint,
        token::authority = protocol_config.treasury,
        token::token_program = token_program
    )]
    pub treasury_ata: Box<InterfaceAccount<'info, TokenAccount>>,
    pub token_program: Interface<'info, TokenInterface>,
}

/// Pays the treasury `amount` of the pool's accrued fees (the reserve factor's share of interest), at most the fees and
/// at most the pool's cash. Lenders keep what they had: their claim is cash plus borrows minus fees, and the cash and
/// the fees both drop by `amount`. Admin-only, unlike Kamino's, whose fees sit in a vault of their own: here fees and
/// lenders' cash share one vault, so nobody else can choose to take cash lenders are waiting to redeem.
pub fn admin_collect_protocol_fees(ctx: Context<AdminCollectProtocolFees>, amount: u64) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let reserve_info = ctx.accounts.reserve.to_account_info();
    let reserve = &mut ctx.accounts.reserve;
    reserve.accrue_interest(now)?;
    require!(
        amount <= reserve.accrued_protocol_fees.min(reserve.accounted_liquidity_assets),
        VannaError::InsufficientLiquidity
    );
    reserve.accounted_liquidity_assets -= amount;
    reserve.accrued_protocol_fees -= amount;

    // Refuses a zero `amount` (`ZeroAmount`).
    transfer(
        &ctx.accounts.token_program,
        &ctx.accounts.underlying_mint,
        &ctx.accounts.liquidity_vault,
        &ctx.accounts.treasury_ata,
        &reserve_info,
        &[&ctx.accounts.reserve.seeds()[..]],
        amount,
    )?;

    emit!(ProtocolFeesCollected {
        reserve: reserve_info.key(),
        treasury_ata: ctx.accounts.treasury_ata.key(),
        amount,
        timestamp: now,
    });
    Ok(())
}
