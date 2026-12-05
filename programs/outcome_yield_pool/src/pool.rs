//! The pool: deposit, merge and redeem. The counterpart of the Solidity `OutcomeYieldPool`, with the same par identity
//! and share accounting.
//!
//! Where the Solidity pool deposits merged collateral straight into its ERC-4626 vault, this one holds the merged CASH,
//! and a redemption that runs short of dangling tokens splits it back into pairs. What a side holds is its dangling
//! tokens plus the whole invested balance, exactly as in Solidity.

use crate::interface::predict::{self, SetAccounts};
use crate::interface::token;
use crate::libraries::shares_math::{checked_add, to_assets_down, to_shares_down};
// `state` by name too: two events share their names with the instructions' account structs defined here.
use crate::state::{self, *};
use anchor_lang::prelude::*;
use anchor_spl::token_2022::Token2022;
use anchor_spl::token_interface::{Mint, TokenAccount};

/* ACCOUNT GROUPS */

/// The prediCt accounts `split` and `merge` need, plus the pool's own CASH/YES/NO accounts.
#[derive(Accounts)]
pub struct PredictAccounts<'info> {
    /// CHECK: key checked against `pool.market`; prediCt validates the rest.
    #[account(mut)]
    pub market: UncheckedAccount<'info>,
    /// CHECK: key checked against `CASH_MINT`.
    pub collateral_mint: UncheckedAccount<'info>,
    /// CHECK: key checked against `pool.yes_mint`.
    #[account(mut)]
    pub yes_mint: UncheckedAccount<'info>,
    /// CHECK: key checked against `pool.no_mint`.
    #[account(mut)]
    pub no_mint: UncheckedAccount<'info>,
    /// CHECK: key checked against `pool.market_cash_vault`.
    #[account(mut)]
    pub market_cash_vault: UncheckedAccount<'info>,
    /// CHECK: key checked against `pool.pool_cash`.
    #[account(mut)]
    pub pool_cash: UncheckedAccount<'info>,
    /// CHECK: key checked against `pool.pool_yes`.
    #[account(mut)]
    pub pool_yes: UncheckedAccount<'info>,
    /// CHECK: key checked against `pool.pool_no`.
    #[account(mut)]
    pub pool_no: UncheckedAccount<'info>,
    /// CHECK: key checked against `PREDICT_PROGRAM_ID`.
    pub predict_program: UncheckedAccount<'info>,
}

impl<'info> PredictAccounts<'info> {
    pub fn validate(&self, pool: &Pool) -> Result<()> {
        require_keys_eq!(self.market.key(), pool.market, PoolError::NotPredictMarket);
        require_keys_eq!(self.collateral_mint.key(), CASH_MINT, PoolError::InvalidCollateral);
        require_keys_eq!(self.yes_mint.key(), pool.yes_mint, PoolError::OutcomeMintMismatch);
        require_keys_eq!(self.no_mint.key(), pool.no_mint, PoolError::OutcomeMintMismatch);
        require_keys_eq!(self.market_cash_vault.key(), pool.market_cash_vault, PoolError::AccountMismatch);
        require_keys_eq!(self.pool_cash.key(), pool.pool_cash, PoolError::AccountMismatch);
        require_keys_eq!(self.pool_yes.key(), pool.pool_yes, PoolError::AccountMismatch);
        require_keys_eq!(self.pool_no.key(), pool.pool_no, PoolError::AccountMismatch);
        require_keys_eq!(self.predict_program.key(), PREDICT_PROGRAM_ID, PoolError::NotPredictMarket);
        Ok(())
    }

    pub fn pool_outcome(&self, is_yes: bool) -> &UncheckedAccount<'info> {
        if is_yes {
            &self.pool_yes
        } else {
            &self.pool_no
        }
    }

    pub fn outcome_mint(&self, is_yes: bool) -> &UncheckedAccount<'info> {
        if is_yes {
            &self.yes_mint
        } else {
            &self.no_mint
        }
    }

    pub fn set_accounts<'a>(
        &'a self,
        authority: &'a AccountInfo<'info>,
        token_program: &'a AccountInfo<'info>,
    ) -> SetAccounts<'a, 'info> {
        SetAccounts {
            authority,
            market: self.market.as_ref(),
            collateral_mint: self.collateral_mint.as_ref(),
            yes_mint: self.yes_mint.as_ref(),
            no_mint: self.no_mint.as_ref(),
            authority_cash: self.pool_cash.as_ref(),
            market_cash_vault: self.market_cash_vault.as_ref(),
            authority_yes: self.pool_yes.as_ref(),
            authority_no: self.pool_no.as_ref(),
            token_program,
            predict_program: self.predict_program.as_ref(),
        }
    }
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
    /// CHECK: the pool's CASH account, checked by key: the invested balance a price counts.
    #[account(address = pool.pool_cash @ PoolError::AccountMismatch)]
    pub pool_cash: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token2022>,
}

/// Credits `amount` outcome tokens of one side and mints that side's shares, priced against the side as it stood
/// before they arrived. Unlike the Solidity pool it does not merge: Solana cannot catch a failed CPI, so a merge here
/// would let a refusing prediCt merge block deposits. Append `merge` to the same transaction to rebalance, or leave it
/// out to defer the merge.
pub fn deposit(ctx: Context<DepositOutcome>, is_yes: bool, amount: u64) -> Result<()> {
    let a = &ctx.accounts;
    let pool = &a.pool;
    require!(amount > 0, PoolError::ZeroAmount);

    // Price against the side as it stood before these tokens arrived.
    let dangling_before = token::amount(&a.pool_outcome)?;
    let total_assets_before = checked_add(dangling_before, token::amount(&a.pool_cash)?)?;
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
    let received = token::amount(&a.pool_outcome)?.saturating_sub(dangling_before);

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

/* MERGE */

#[derive(Accounts)]
pub struct Merge<'info> {
    /// Anyone: a merge exchanges complete sets for CASH at par, so it cannot move value between holders.
    pub caller: Signer<'info>,
    /// Writable because prediCt requires its `merge` signer to be.
    #[account(mut)]
    pub pool: Box<Account<'info, Pool>>,
    pub predict: PredictAccounts<'info>,
    /// CHECK: the World Group (owner and discriminator checked) that owns the market's CASH vault, for a market inside
    /// a Group; omitted for a standalone market.
    pub group: Option<UncheckedAccount<'info>>,
    pub token_program: Program<'info, Token2022>,
}

/// Merges up to `max_sets` of the complete sets the pool holds into CASH through prediCt, which the pool holds
/// (Solidity: `mergeAndDeposit`). A no-op when there is no complete set or `max_sets` is 0. Pass `u64::MAX` to merge
/// them all; a smaller `max_sets` merges part of them, and the sets left over stay as they were. A market whose CASH
/// vault belongs to a World Group passes the Group.
pub fn merge(ctx: Context<Merge>, max_sets: u64) -> Result<()> {
    let a = &ctx.accounts;
    a.predict.validate(&a.pool)?;
    // Who signs for the CASH vault decides which prediCt merge applies: the market itself, or its World Group.
    let vault_owner = predict::token_account_owner(&a.predict.market_cash_vault)?;
    let group = a.group.as_ref().map(|g| g.to_account_info());
    match &group {
        Some(group) => {
            predict::require_group(group)?;
            require_keys_eq!(vault_owner, group.key(), PoolError::GroupMismatch);
        }
        None => require_keys_eq!(vault_owner, a.predict.market.key(), PoolError::MarketInGroup),
    }

    let yes_balance = token::amount(&a.predict.pool_yes)?;
    let no_balance = token::amount(&a.predict.pool_no)?;
    let complete_sets = yes_balance.min(no_balance).min(max_sets);
    if complete_sets == 0 {
        return Ok(());
    }

    let pool_key = a.pool.key();
    let caller = a.caller.key();
    let bump = [a.pool.bump];
    let seeds = a.pool.seeds(&bump);
    let signer = &[&seeds[..]];
    let pool_info = a.pool.to_account_info();
    let token_program = a.token_program.to_account_info();

    let cash_before = token::amount(&a.predict.pool_cash)?;
    let set = a.predict.set_accounts(&pool_info, &token_program);
    match &group {
        Some(group) => set.merge_in_group(group, complete_sets, signer)?,
        None => set.merge(complete_sets, signer)?,
    }
    let cash_after = token::amount(&a.predict.pool_cash)?;
    require!(cash_after.checked_sub(cash_before) == Some(complete_sets), PoolError::MergeAmountMismatch);

    emit!(state::Merge { pool: pool_key, caller, complete_sets });
    Ok(())
}

/* REDEEM */

#[derive(Accounts)]
#[instruction(is_yes: bool)]
pub struct RedeemOutcome<'info> {
    /// The share account's owner, or a delegate approved on it.
    pub authority: Signer<'info>,
    /// Writable because prediCt requires its `split` signer to be.
    #[account(mut)]
    pub pool: Box<Account<'info, Pool>>,
    #[account(mut, address = pool.share_mint(is_yes) @ PoolError::AccountMismatch)]
    pub share_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(mut, token::mint = share_mint, token::token_program = token_program)]
    pub owner_shares: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(
        mut,
        constraint = recipient_outcome.mint == pool.outcome_mint(is_yes) @ PoolError::OutcomeMintMismatch
    )]
    pub recipient_outcome: Box<InterfaceAccount<'info, TokenAccount>>,
    pub predict: PredictAccounts<'info>,
    pub token_program: Program<'info, Token2022>,
}

/// Burns `shares` of one side and pays out that side's outcome tokens (Solidity: `redeem`). Pays from dangling tokens
/// first. On a shortfall it splits exactly the missing amount of the pool's CASH into fresh YES/NO pairs. The other half
/// of each pair stays in the pool as the opposite side's dangling tokens, so that side keeps its assets.
pub fn redeem(ctx: Context<RedeemOutcome>, is_yes: bool, shares: u64) -> Result<()> {
    let a = &ctx.accounts;
    let pool = &a.pool;
    require!(shares > 0, PoolError::ZeroAmount);
    a.predict.validate(pool)?;
    let pool_info = pool.to_account_info();

    // Each unit of invested CASH splits back into one token of this side, so the side's assets are its dangling tokens
    // plus the whole invested balance.
    let pool_outcome = a.predict.pool_outcome(is_yes);
    let dangling = token::amount(pool_outcome)?;
    let total_assets = checked_add(dangling, token::amount(&a.predict.pool_cash)?)?;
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

    let bump = [pool.bump];
    let seeds = pool.seeds(&bump);
    let signer = &[&seeds[..]];

    // Only split when the dangling tokens cannot cover the payout. The opposite side needs no bookkeeping: the split
    // physically mints its tokens, at the instant it mints them. `assets` never exceeds the side's total, so the pool
    // always holds the CASH a shortfall needs.
    let cash_split = assets.saturating_sub(dangling);
    if cash_split > 0 {
        a.predict.set_accounts(&pool_info, &token_program).split(cash_split, signer)?;
    }

    if assets > 0 {
        token::transfer_checked(
            &token_program,
            pool_outcome,
            a.predict.outcome_mint(is_yes),
            &a.recipient_outcome.to_account_info(),
            &pool_info,
            assets,
            signer,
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
        cash_split,
    });
    Ok(())
}
