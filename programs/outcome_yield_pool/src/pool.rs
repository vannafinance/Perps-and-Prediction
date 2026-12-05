//! The pool: create, deposit and redeem. The counterpart of the Solidity `OutcomeYieldPool`, with the same share
//! accounting.
//!
//! The vault has one pool, for one World market. A side's assets are the outcome tokens of that side the pool holds, so a share is a claim on its own side's tokens
//! alone, and nothing done on one side moves the other.

use crate::interface::{predict, token};
use crate::libraries::shares_math::{to_assets_down, to_shares_down};
use crate::program::OutcomeYieldPool;
use crate::state::*;
use anchor_lang::prelude::*;
use anchor_spl::associated_token::AssociatedToken;
use anchor_spl::token_2022::Token2022;
use anchor_spl::token_interface::{Mint, TokenAccount};

/* CREATE */

/// The pool's two token accounts are `init_if_needed`: anyone can create an associated token account for any address,
/// including a pool PDA that doesn't exist yet, so a plain `init` would let anyone block the pool for the price of one
/// account. Anchor still checks each one's mint, owner and token program, and only the associated-token program can
/// create an account at those addresses, so an existing one is always an ordinary account of the pool.
#[derive(Accounts)]
pub struct CreatePool<'info> {
    #[account(mut)]
    pub authority: Signer<'info>,
    #[account(constraint = program.programdata_address()? == Some(program_data.key()) @ PoolError::Unauthorized)]
    pub program: Program<'info, OutcomeYieldPool>,
    #[account(constraint = program_data.upgrade_authority_address == Some(authority.key()) @ PoolError::Unauthorized)]
    pub program_data: Box<Account<'info, ProgramData>>,
    /// CHECK: parsed and validated by `predict::read_market`.
    pub market: UncheckedAccount<'info>,
    #[account(address = CASH_MINT @ PoolError::InvalidCollateral, mint::token_program = token_program)]
    pub collateral_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(mint::token_program = token_program)]
    pub yes_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(mint::token_program = token_program)]
    pub no_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(init, payer = authority, space = 8 + Pool::INIT_SPACE, seeds = [POOL_SEED], bump)]
    pub pool: Box<Account<'info, Pool>>,
    #[account(
        init,
        payer = authority,
        seeds = [YES_SHARES_SEED, pool.key().as_ref()],
        bump,
        mint::decimals = collateral_mint.decimals + SHARE_DECIMALS_OFFSET,
        mint::authority = pool,
        mint::token_program = token_program
    )]
    pub yes_share_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(
        init,
        payer = authority,
        seeds = [NO_SHARES_SEED, pool.key().as_ref()],
        bump,
        mint::decimals = collateral_mint.decimals + SHARE_DECIMALS_OFFSET,
        mint::authority = pool,
        mint::token_program = token_program
    )]
    pub no_share_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(
        init_if_needed,
        payer = authority,
        associated_token::mint = yes_mint,
        associated_token::authority = pool,
        associated_token::token_program = token_program
    )]
    pub pool_yes: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(
        init_if_needed,
        payer = authority,
        associated_token::mint = no_mint,
        associated_token::authority = pool,
        associated_token::token_program = token_program
    )]
    pub pool_no: Box<InterfaceAccount<'info, TokenAccount>>,
    pub token_program: Program<'info, Token2022>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

/// Creates the vault's pool for a CASH-collateralised World market. Only the program's upgrade authority may call it:
/// it picks the market, and a deployed program is not invocable until the next slot, so without this check anyone
/// watching the deployment could create the pool first, for a market of their choosing.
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
        yes_share_mint: a.yes_share_mint.key(),
        no_share_mint: a.no_share_mint.key(),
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
