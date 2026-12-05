//! The pool: deposit and redeem. The counterpart of the Solidity `OutcomeYieldPool`, with the same share accounting.
//!
//! A side's assets are the outcome tokens of that side the pool holds, so a share is a claim on its own side's tokens
//! alone, and nothing done on one side moves the other.

use crate::interface::token;
use crate::libraries::shares_math::{to_assets_down, to_shares_down};
use crate::state::*;
use anchor_lang::prelude::*;
use anchor_spl::token_2022::Token2022;
use anchor_spl::token_interface::{Mint, TokenAccount};

/* DEPOSIT */

#[derive(Accounts)]
#[instruction(is_yes: bool)]
pub struct DepositOutcome<'info> {
    pub depositor: Signer<'info>,
    pub pool: Box<Account<'info, Pool>>,
    #[account(address = pool.outcome_mint(is_yes) @ PoolError::OutcomeMintMismatch)]
    pub outcome_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(
        mut,
        token::mint = outcome_mint,
        token::authority = depositor,
        token::token_program = token_program
    )]
    pub depositor_outcome: Box<InterfaceAccount<'info, TokenAccount>>,
    /// CHECK: the pool's own account for this side, checked by key.
    #[account(mut, address = pool.pool_outcome_account(is_yes) @ PoolError::AccountMismatch)]
    pub pool_outcome: UncheckedAccount<'info>,
    #[account(mut, address = pool.share_mint(is_yes) @ PoolError::AccountMismatch)]
    pub share_mint: Box<InterfaceAccount<'info, Mint>>,
    /// Receives the shares; its owner is the depositor's chosen recipient.
    #[account(mut, token::mint = share_mint, token::token_program = token_program)]
    pub recipient_shares: Box<InterfaceAccount<'info, TokenAccount>>,
    pub token_program: Program<'info, Token2022>,
}

/// Credits `amount` outcome tokens of one side and mints that side's shares, priced against the side as it stood
/// before they arrived (Solidity: `deposit`).
pub fn deposit(ctx: Context<DepositOutcome>, is_yes: bool, amount: u64) -> Result<()> {
    let a = &ctx.accounts;
    let pool = &a.pool;
    require!(amount > 0, PoolError::ZeroAmount);

    // Price against the side as it stood before these tokens arrived.
    let total_assets_before = token::amount(&a.pool_outcome)?;
    let total_shares = a.share_mint.supply;

    let token_program = a.token_program.to_account_info();
    token::transfer_checked(
        &token_program,
        &a.depositor_outcome.to_account_info(),
        &a.outcome_mint.to_account_info(),
        &a.pool_outcome,
        &a.depositor,
        amount,
        &[],
    )?;
    // Credit what actually arrived, not what was requested.
    let received = token::amount(&a.pool_outcome)?.saturating_sub(total_assets_before);

    let shares = to_shares_down(received, total_assets_before, total_shares)?;
    require!(shares > 0, PoolError::ZeroShares);

    let bump = [pool.bump];
    token::mint_to(
        &token_program,
        &a.share_mint.to_account_info(),
        &a.recipient_shares.to_account_info(),
        &pool.to_account_info(),
        shares,
        &[&pool.seeds(&bump)],
    )?;

    emit!(Deposit {
        pool: pool.key(),
        is_yes,
        caller: a.depositor.key(),
        to: a.recipient_shares.owner,
        assets: received,
        shares,
    });
    Ok(())
}

/* REDEEM */

#[derive(Accounts)]
#[instruction(is_yes: bool)]
pub struct RedeemOutcome<'info> {
    /// The share account's owner, or a delegate approved on it.
    pub authority: Signer<'info>,
    pub pool: Box<Account<'info, Pool>>,
    #[account(mut, address = pool.share_mint(is_yes) @ PoolError::AccountMismatch)]
    pub share_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(mut, token::mint = share_mint, token::token_program = token_program)]
    pub owner_shares: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(address = pool.outcome_mint(is_yes) @ PoolError::OutcomeMintMismatch)]
    pub outcome_mint: Box<InterfaceAccount<'info, Mint>>,
    /// CHECK: the pool's own account for this side, checked by key.
    #[account(mut, address = pool.pool_outcome_account(is_yes) @ PoolError::AccountMismatch)]
    pub pool_outcome: UncheckedAccount<'info>,
    #[account(
        mut,
        constraint = recipient_outcome.mint == pool.outcome_mint(is_yes) @ PoolError::OutcomeMintMismatch
    )]
    pub recipient_outcome: Box<InterfaceAccount<'info, TokenAccount>>,
    pub token_program: Program<'info, Token2022>,
}

/// Burns `shares` of one side and pays out that side's outcome tokens from what the pool holds for it (Solidity:
/// `redeem`).
pub fn redeem(ctx: Context<RedeemOutcome>, is_yes: bool, shares: u64) -> Result<()> {
    let a = &ctx.accounts;
    let pool = &a.pool;
    require!(shares > 0, PoolError::ZeroAmount);

    let total_assets = token::amount(&a.pool_outcome)?;
    let assets = to_assets_down(shares, total_assets, a.share_mint.supply)?;

    // Token-2022 runs the authorization: the signer must own the share account or be its delegate for `shares`.
    let token_program = a.token_program.to_account_info();
    token::burn(
        &token_program,
        &a.owner_shares.to_account_info(),
        &a.share_mint.to_account_info(),
        &a.authority,
        shares,
    )?;

    if assets > 0 {
        let bump = [pool.bump];
        token::transfer_checked(
            &token_program,
            &a.pool_outcome,
            &a.outcome_mint.to_account_info(),
            &a.recipient_outcome.to_account_info(),
            &pool.to_account_info(),
            assets,
            &[&pool.seeds(&bump)],
        )?;
    }

    emit!(Redeem {
        pool: pool.key(),
        is_yes,
        caller: a.authority.key(),
        on_behalf: a.owner_shares.owner,
        to: a.recipient_outcome.owner,
        shares,
        assets,
    });
    Ok(())
}
