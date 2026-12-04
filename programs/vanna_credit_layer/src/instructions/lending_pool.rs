//! Earn, a share vault: lenders supply a pool's token for its share token (`lender_supply`) and redeem shares for
//! their part of the pool (`lender_redeem`). The pool is worth its cash plus what borrowers owe,
//! minus the treasury's fees (`Reserve::lender_assets`). Every call accrues interest first, so a share is always
//! priced at the current moment.
use crate::constants::*;
use crate::errors::VannaError;
use crate::events::*;
use crate::math::{assets_to_supply_shares_down, available_lender_cash, supply_shares_to_assets_down};
use crate::state::protocol_config::{assert_protocol_action_allowed, ProtocolAction, ProtocolConfig};
use crate::state::reserve::{assert_reserve_action_allowed, Reserve};
use crate::token::{transfer, transfer_measured};
use anchor_lang::prelude::*;
use anchor_spl::associated_token::AssociatedToken;
use anchor_spl::token::{burn, mint_to, Burn, Mint as TokenMint, MintTo, Token, TokenAccount as TokenTokenAccount};
use anchor_spl::token_interface::{Mint, TokenAccount, TokenInterface};

#[derive(Accounts)]
pub struct LenderSupply<'info> {
    #[account(mut)]
    pub lender: Signer<'info>,
    #[account(seeds = [PROTOCOL_SEED], bump = protocol_config.bump)]
    pub protocol_config: Box<Account<'info, ProtocolConfig>>,
    #[account(mut, seeds = [RESERVE_SEED, underlying_mint.key().as_ref()], bump = reserve.bump)]
    pub reserve: Box<Account<'info, Reserve>>,
    #[account(mint::token_program = token_program)]
    pub underlying_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(mut, token::mint = underlying_mint, token::authority = lender, token::token_program = token_program)]
    pub lender_token_account: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, address = reserve.liquidity_vault @ VannaError::InvalidVault)]
    pub liquidity_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, address = reserve.share_mint @ VannaError::InvalidMint)]
    pub share_mint: Box<Account<'info, TokenMint>>,
    #[account(
        init_if_needed,
        payer = lender,
        associated_token::mint = share_mint,
        associated_token::authority = lender,
        associated_token::token_program = share_token_program,
    )]
    pub lender_share_account: Box<Account<'info, TokenTokenAccount>>,
    pub token_program: Interface<'info, TokenInterface>,
    pub share_token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

/// Supplies `assets` for shares at the pool's price, rounded down. The first supply leaves `MIN_INITIAL_SHARES`
/// unminted, and a token sent straight to the vault counts for nobody, so nobody can push the share price around
/// while the pool is nearly empty.
pub fn lender_supply(ctx: Context<LenderSupply>, assets: u64, min_shares_out: u64) -> Result<()> {
    assert_protocol_action_allowed(ctx.accounts.protocol_config.operating_mode, ProtocolAction::Supply)?;
    assert_reserve_action_allowed(ctx.accounts.reserve.status, ProtocolAction::Supply)?;
    let now = Clock::get()?.unix_timestamp;
    ctx.accounts.reserve.accrue_interest(now)?;
    let pool_before = ctx.accounts.reserve.lender_assets()?;
    let shares_before = ctx.accounts.reserve.total_supply_shares;
    // Only the first supply finds no shares, and the pool is empty then: the unminted shares keep the count above 0.
    require!(
        shares_before > 0 || (pool_before == 0 && ctx.accounts.share_mint.supply == 0),
        VannaError::VaultAccountingInvariantFailed
    );

    // What the vault received, after any Token-2022 transfer fee. Refuses a zero `assets` (`ZeroAmount`).
    let lender = ctx.accounts.lender.to_account_info();
    let received = transfer_measured(
        &ctx.accounts.token_program,
        &ctx.accounts.underlying_mint,
        &ctx.accounts.lender_token_account,
        &mut ctx.accounts.liquidity_vault,
        &lender,
        &[],
        assets,
    )?;
    let pool_after = pool_before.checked_add(received).ok_or(VannaError::MathOverflow)?;
    require!(pool_after <= ctx.accounts.reserve.supply_cap, VannaError::SupplyCapExceeded);
    let new_shares = assets_to_supply_shares_down(received, shares_before, pool_before)?;
    let shares_out = match shares_before {
        0 => new_shares
            .checked_sub(MIN_INITIAL_SHARES)
            .filter(|shares| *shares > 0)
            .ok_or(VannaError::BelowMinimumInitialSupply)?,
        _ => new_shares,
    };
    require!(shares_out >= min_shares_out.max(1), VannaError::SlippageExceeded);

    let reserve = &mut ctx.accounts.reserve;
    reserve.accounted_liquidity_assets =
        reserve.accounted_liquidity_assets.checked_add(received).ok_or(VannaError::MathOverflow)?;
    reserve.total_supply_shares = shares_before.checked_add(new_shares).ok_or(VannaError::MathOverflow)?;

    let accounts = MintTo {
        mint: ctx.accounts.share_mint.to_account_info(),
        to: ctx.accounts.lender_share_account.to_account_info(),
        authority: ctx.accounts.reserve.to_account_info(),
    };
    let seeds = ctx.accounts.reserve.seeds();
    mint_to(CpiContext::new_with_signer(ctx.accounts.share_token_program.key(), accounts, &[&seeds[..]]), shares_out)?;

    let reserve = &ctx.accounts.reserve;
    emit!(LiquiditySupplied {
        reserve: reserve.key(),
        lender: ctx.accounts.lender.key(),
        assets: received,
        shares: shares_out,
        total_borrow_assets: reserve.total_borrow_assets,
        accounted_liquidity_assets: reserve.accounted_liquidity_assets,
        timestamp: now,
    });
    Ok(())
}

#[derive(Accounts)]
pub struct LenderRedeem<'info> {
    pub lender: Signer<'info>,
    #[account(seeds = [PROTOCOL_SEED], bump = protocol_config.bump)]
    pub protocol_config: Box<Account<'info, ProtocolConfig>>,
    #[account(mut, seeds = [RESERVE_SEED, underlying_mint.key().as_ref()], bump = reserve.bump)]
    pub reserve: Box<Account<'info, Reserve>>,
    #[account(mint::token_program = token_program)]
    pub underlying_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(mut, token::mint = underlying_mint, token::authority = lender, token::token_program = token_program)]
    pub lender_token_account: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, address = reserve.liquidity_vault @ VannaError::InvalidVault)]
    pub liquidity_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, address = reserve.share_mint @ VannaError::InvalidMint)]
    pub share_mint: Box<Account<'info, TokenMint>>,
    #[account(mut, token::mint = share_mint, token::authority = lender, token::token_program = share_token_program)]
    pub lender_share_account: Box<Account<'info, TokenTokenAccount>>,
    pub token_program: Interface<'info, TokenInterface>,
    pub share_token_program: Program<'info, Token>,
}

/// Redeems `shares` for their part of the pool, rounded down, out of the lenders' cash: the vault's balance beyond the
/// treasury's fees. While borrowers hold the rest, a lender waits for repayments.
pub fn lender_redeem(ctx: Context<LenderRedeem>, shares: u64, min_assets_out: u64) -> Result<()> {
    require!(shares > 0, VannaError::ZeroAmount);
    require!(ctx.accounts.lender_share_account.amount >= shares, VannaError::InsufficientShares);
    assert_protocol_action_allowed(ctx.accounts.protocol_config.operating_mode, ProtocolAction::Redeem)?;
    assert_reserve_action_allowed(ctx.accounts.reserve.status, ProtocolAction::Redeem)?;
    let now = Clock::get()?.unix_timestamp;
    let reserve = &mut ctx.accounts.reserve;
    reserve.accrue_interest(now)?;
    let assets_out = supply_shares_to_assets_down(shares, reserve.total_supply_shares, reserve.lender_assets()?)?;
    require!(assets_out >= min_assets_out.max(1), VannaError::SlippageExceeded);
    let cash = available_lender_cash(reserve.accounted_liquidity_assets, reserve.accrued_protocol_fees);
    require!(assets_out <= cash, VannaError::InsufficientLiquidity);
    // `shares` is at most the lender's balance, so within the shares counted, and `assets_out` within the cash.
    reserve.total_supply_shares -= shares;
    reserve.accounted_liquidity_assets -= assets_out;

    let accounts = Burn {
        mint: ctx.accounts.share_mint.to_account_info(),
        from: ctx.accounts.lender_share_account.to_account_info(),
        authority: ctx.accounts.lender.to_account_info(),
    };
    burn(CpiContext::new(ctx.accounts.share_token_program.key(), accounts), shares)?;
    let seeds = ctx.accounts.reserve.seeds();
    transfer(
        &ctx.accounts.token_program,
        &ctx.accounts.underlying_mint,
        &ctx.accounts.liquidity_vault,
        &ctx.accounts.lender_token_account,
        &ctx.accounts.reserve.to_account_info(),
        &[&seeds[..]],
        assets_out,
    )?;

    let reserve = &ctx.accounts.reserve;
    emit!(LiquidityRedeemed {
        reserve: reserve.key(),
        lender: ctx.accounts.lender.key(),
        assets: assets_out,
        shares,
        total_borrow_assets: reserve.total_borrow_assets,
        accounted_liquidity_assets: reserve.accounted_liquidity_assets,
        timestamp: now,
    });
    Ok(())
}

#[derive(Accounts)]
pub struct PublicRefreshReserve<'info> {
    #[account(mut, seeds = [RESERVE_SEED, reserve.underlying_mint.as_ref()], bump = reserve.bump)]
    pub reserve: Box<Account<'info, Reserve>>,
}

/// Accrues a pool's interest, for anyone, and emits the new totals. Every other pool call accrues on its own; this
/// only brings the numbers up to date for readers and indexers.
pub fn public_refresh_reserve(ctx: Context<PublicRefreshReserve>) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let reserve = &mut ctx.accounts.reserve;
    if reserve.last_update_timestamp == now {
        return Ok(());
    }
    reserve.accrue_interest(now)?;
    emit!(ReserveAccrued {
        reserve: reserve.key(),
        total_borrow_assets: reserve.total_borrow_assets,
        accounted_liquidity_assets: reserve.accounted_liquidity_assets,
        accrued_protocol_fees: reserve.accrued_protocol_fees,
        timestamp: now,
    });
    Ok(())
}
