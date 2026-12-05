//! The pool: deposit, merge, redeem and, once World resolves the market, settle and redeem against the winner. The
//! counterpart of the Solidity `OutcomeYieldPool`, with the same par identity and share accounting.
//!
//! Where the Solidity pool deposits merged collateral straight into its ERC-4626 vault, this one swaps the merged CASH
//! into USDC through Jupiter and lends it in Vanna's USDC reserve, and a redemption that runs short of dangling tokens
//! swaps USDC back into CASH before splitting it. USDC counts at par with CASH, and every swap is checked against par,
//! so the swap never moves a side's accounting: what a side holds is its dangling tokens plus the whole invested
//! balance, exactly as in Solidity.

use crate::interface::jupiter::{self, Leg};
use crate::interface::predict::{self, SetAccounts, OUTCOME_NO, OUTCOME_YES};
use crate::interface::token;
use crate::interface::vanna::{self, Vanna};
use crate::libraries::shares_math::{checked_add, to_assets_down, to_shares_down};
// `state` by name too: two events share their names with the instructions' account structs defined here.
use crate::state::{self, *};
use anchor_lang::prelude::*;
use anchor_spl::associated_token::AssociatedToken;
use anchor_spl::token::Token;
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

/// The pool's position in Vanna's USDC reserve: everything a price needs, and all `deposit` takes.
#[derive(Accounts)]
pub struct VannaPosition<'info> {
    /// CHECK: key checked against `VANNA_PROGRAM_ID`.
    pub vanna_program: UncheckedAccount<'info>,
    /// CHECK: key checked against `pool.vanna_reserve`; writable because every read refreshes it first.
    #[account(mut)]
    pub vanna_reserve: UncheckedAccount<'info>,
    /// CHECK: key checked against `pool.pool_usdc`.
    #[account(mut)]
    pub pool_usdc: UncheckedAccount<'info>,
    /// CHECK: key checked against `pool.pool_vanna_shares`.
    #[account(mut)]
    pub pool_vanna_shares: UncheckedAccount<'info>,
}

impl<'info> VannaPosition<'info> {
    pub fn validate(&self, pool: &Pool) -> Result<()> {
        require_keys_eq!(self.vanna_program.key(), VANNA_PROGRAM_ID, PoolError::AccountMismatch);
        require_keys_eq!(self.vanna_reserve.key(), pool.vanna_reserve, PoolError::AccountMismatch);
        require_keys_eq!(self.pool_usdc.key(), pool.pool_usdc, PoolError::AccountMismatch);
        require_keys_eq!(self.pool_vanna_shares.key(), pool.pool_vanna_shares, PoolError::AccountMismatch);
        Ok(())
    }

    /// USDC the pool's reserve shares would redeem for now, priced exactly as `lender_redeem` prices them: on
    /// `total_supply_shares`, which the share mint's supply understates. Short-circuits on an empty position, so a pool
    /// that holds no shares never calls into Vanna and cannot be blocked by it (Solidity: `_investedBalance`).
    pub fn position_value(&self) -> Result<u64> {
        let shares = token::amount(self.pool_vanna_shares.as_ref())?;
        if shares == 0 {
            return Ok(0);
        }
        vanna::refresh(self.vanna_program.as_ref(), self.vanna_reserve.as_ref())?;
        let reserve = vanna::read_reserve(self.vanna_reserve.as_ref())?;
        vanna::shares_to_assets_down(shares, reserve.total_supply_shares, reserve.lender_total_assets)
    }

    /// The pool's invested balance in CASH units: idle USDC plus the reserve position, each USDC counted at par. Every
    /// swap that converts between the two is checked against the same par, so no swap can make this overstate what
    /// the pool can pay. Each unit splits back into one token of either side, so both sides count all of it.
    pub fn invested(&self) -> Result<u64> {
        checked_add(token::amount(self.pool_usdc.as_ref())?, self.position_value()?)
    }
}

/// The pool's position plus what Vanna's `lender_supply` / `lender_redeem` need.
#[derive(Accounts)]
pub struct VannaAccounts<'info> {
    pub position: VannaPosition<'info>,
    /// CHECK: key checked against `pool.vanna_protocol_config`.
    pub vanna_protocol_config: UncheckedAccount<'info>,
    /// CHECK: key checked against `USDC_MINT`.
    pub usdc_mint: UncheckedAccount<'info>,
    /// CHECK: key checked against `pool.vanna_liquidity_vault`.
    #[account(mut)]
    pub vanna_liquidity_vault: UncheckedAccount<'info>,
    /// CHECK: key checked against `pool.vanna_share_mint`.
    #[account(mut)]
    pub vanna_share_mint: UncheckedAccount<'info>,
    pub spl_token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

impl<'info> VannaAccounts<'info> {
    pub fn validate(&self, pool: &Pool) -> Result<()> {
        self.position.validate(pool)?;
        require_keys_eq!(self.vanna_protocol_config.key(), pool.vanna_protocol_config, PoolError::AccountMismatch);
        require_keys_eq!(self.usdc_mint.key(), USDC_MINT, PoolError::AccountMismatch);
        require_keys_eq!(self.vanna_liquidity_vault.key(), pool.vanna_liquidity_vault, PoolError::AccountMismatch);
        require_keys_eq!(self.vanna_share_mint.key(), pool.vanna_share_mint, PoolError::AccountMismatch);
        Ok(())
    }

    pub fn vanna<'a>(&'a self, pool: &'a AccountInfo<'info>) -> Vanna<'a, 'info> {
        Vanna {
            program: self.position.vanna_program.as_ref(),
            protocol_config: self.vanna_protocol_config.as_ref(),
            reserve: self.position.vanna_reserve.as_ref(),
            usdc_mint: self.usdc_mint.as_ref(),
            liquidity_vault: self.vanna_liquidity_vault.as_ref(),
            share_mint: self.vanna_share_mint.as_ref(),
            lender: pool,
            lender_usdc: self.position.pool_usdc.as_ref(),
            lender_shares: self.position.pool_vanna_shares.as_ref(),
            token_program: self.spl_token_program.as_ref(),
            associated_token_program: self.associated_token_program.as_ref(),
            system_program: self.system_program.as_ref(),
        }
    }

    /// Makes at least `amount` USDC idle in the pool, redeeming the fewest reserve shares that cover the gap:
    /// `ceil(gap * T / L)` on Vanna's `total_supply_shares`, which Vanna pays `floor(shares * L / T) >= gap` for, so its
    /// `min_assets_out = gap` check always holds. Assumes `position_value` already refreshed the reserve in this
    /// instruction, so Vanna's own accrual adds nothing before it prices the redemption (Solidity: `withdraw`).
    pub fn ensure_idle_usdc(&self, pool: &AccountInfo<'info>, amount: u64, signer: &[&[&[u8]]]) -> Result<()> {
        let idle = token::amount(self.position.pool_usdc.as_ref())?;
        if idle >= amount {
            return Ok(());
        }
        let gap = amount - idle;
        let reserve = vanna::read_reserve(self.position.vanna_reserve.as_ref())?;
        let shares = vanna::assets_to_shares_up(gap, reserve.total_supply_shares, reserve.lender_total_assets)?;
        self.vanna(pool).redeem(shares, gap, signer)
    }
}

/* DEPOSIT */

#[derive(Accounts)]
#[instruction(is_yes: bool)]
pub struct DepositOutcome<'info> {
    pub depositor: Signer<'info>,
    pub pool: Box<Account<'info, Pool>>,
    /// CHECK: key checked against `pool.market`, contents parsed by `predict::read_outcome`.
    #[account(address = pool.market @ PoolError::NotPredictMarket)]
    pub market: UncheckedAccount<'info>,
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
    pub vanna: VannaPosition<'info>,
    pub token_program: Program<'info, Token2022>,
}

/// Credits `amount` outcome tokens of one side and mints that side's shares, priced against the side as it stood
/// before they arrived. Unlike the Solidity pool it does not merge: Solana cannot catch a failed CPI, so a merge here
/// would let a refusing swap or reserve block deposits, and the merge's swap route is built off-chain anyway. Append
/// `merge_and_deposit` to the same transaction to rebalance, or leave it out to defer the merge.
pub fn deposit(ctx: Context<DepositOutcome>, is_yes: bool, amount: u64) -> Result<()> {
    let a = &ctx.accounts;
    let pool = &a.pool;
    require!(pool.is_open(), PoolError::PoolSettled);
    // Open-market pricing only holds while split/merge do. Once World has determined the outcome it can pay the pool
    // CASH for its winning tokens, which this pricing does not count, so a deposit here would claim part of it.
    require!(predict::read_outcome(&a.market)?.is_none(), PoolError::MarketResolved);
    require!(amount > 0, PoolError::ZeroAmount);
    a.vanna.validate(pool)?;

    // Price against the side as it stood before these tokens arrived.
    let dangling_before = token::amount(&a.pool_outcome)?;
    let total_assets_before = checked_add(dangling_before, a.vanna.invested()?)?;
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
pub struct MergeAndDeposit<'info> {
    /// Anyone. The config's keeper alone may accept a CASH -> USDC price below par.
    pub caller: Signer<'info>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    /// Writable because prediCt requires its `merge` signer to be, and so does Vanna's `lender_supply`; the merge also
    /// charges its loss budget.
    #[account(mut)]
    pub pool: Box<Account<'info, Pool>>,
    pub predict: PredictAccounts<'info>,
    /// CHECK: the World Group (owner and discriminator checked) that owns the market's CASH vault, for a market inside
    /// a Group; omitted for a standalone market.
    pub group: Option<UncheckedAccount<'info>>,
    pub vanna: VannaAccounts<'info>,
    /// CHECK: key checked against `JUPITER_PROGRAM_ID`.
    pub jupiter_program: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token2022>,
}

/// Merges up to `max_sets` of the complete sets the pool holds into CASH through prediCt, swaps exactly that CASH into
/// USDC with the caller's Jupiter route (`swap_data`, route accounts in `remaining_accounts`) and supplies all the
/// pool's USDC to Vanna (Solidity: `mergeAndDeposit`). A no-op when there is no complete set or `max_sets` is 0. Pass
/// `u64::MAX` to merge them all; a smaller `max_sets` lets a backlog larger than one route can swap be merged in parts,
/// and the sets left over stay as they were. A market whose CASH vault belongs to a World Group passes the Group.
///
/// The pool counts USDC at par, so the swap must return at least one USDC per CASH merged, less `SWAP_DUST_UNITS` of fee
/// rounding. Only the config's keeper may accept less, by at most `max_swap_loss_bps`: anyone else could route the swap
/// through a venue they price and keep the difference, at the expense of both sides. Whatever a merge loses beyond the
/// fee rounding is charged to the pool's loss budget, which refuses the merge once below-par merges have cost the pool
/// `MERGE_LOSS_BUDGET_BPS` within its refill window.
pub fn merge_and_deposit<'info>(
    ctx: Context<'info, MergeAndDeposit<'info>>,
    swap_data: Vec<u8>,
    max_sets: u64,
) -> Result<()> {
    let a = &mut *ctx.accounts;
    require!(a.pool.is_open(), PoolError::PoolSettled);
    a.predict.validate(&a.pool)?;
    a.vanna.validate(&a.pool)?;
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

    // The pool's assets as this merge finds them, in CASH units: everything already invested plus the sets it merges.
    // Every holder's side holds at least this much, so a loss measured against it is at least each holder's share.
    let assets = checked_add(a.vanna.position.invested()?, complete_sets)?;

    let cash_before = token::amount(&a.predict.pool_cash)?;
    let set = a.predict.set_accounts(&pool_info, &token_program);
    match &group {
        Some(group) => set.merge_in_group(group, complete_sets, signer)?,
        None => set.merge(complete_sets, signer)?,
    }
    let cash_after = token::amount(&a.predict.pool_cash)?;
    require!(cash_after.checked_sub(cash_before) == Some(complete_sets), PoolError::MergeAmountMismatch);

    // Swap exactly the merged CASH, so CASH that was already idle is not swept in.
    let swap = jupiter::swap(
        &a.jupiter_program,
        ctx.remaining_accounts,
        swap_data,
        &pool_info,
        signer,
        Leg { account: a.predict.pool_cash.as_ref(), mint: CASH_MINT },
        Leg { account: a.vanna.position.pool_usdc.as_ref(), mint: USDC_MINT },
    )?;
    require!(swap.amount_in == complete_sets, PoolError::SwapAmountMismatch);
    let loss_bps = a.config.swap_loss_bps(&caller) as u128;
    let min_out = ((complete_sets as u128 * (BASIS_POINTS as u128 - loss_bps) / BASIS_POINTS as u128) as u64)
        .saturating_sub(SWAP_DUST_UNITS);
    require!(swap.amount_out >= min_out, PoolError::SwapBelowMinimum);

    // Supply every USDC the pool holds, including dust left idle by earlier redemptions. The share count Vanna mints
    // is not checked: it rounds against the pool by under one share, as the Solidity vault's deposit may.
    let usdc_supplied = token::amount(a.vanna.position.pool_usdc.as_ref())?;
    a.vanna.vanna(&pool_info).supply(usdc_supplied, signer)?;

    // What the swap cost against par, beyond the fee rounding every swap is forgiven. Only the keeper's allowance lets
    // a merge lose that, and the pool's budget caps how much it may lose in total.
    let loss = complete_sets.saturating_sub(swap.amount_out).saturating_sub(SWAP_DUST_UNITS);
    let budget = &mut a.pool.loss_budget;
    if loss > 0 {
        budget.charge(loss, assets, Clock::get()?.unix_timestamp)?;
    }

    emit!(state::MergeAndDeposit {
        pool: pool_key,
        caller,
        complete_sets,
        usdc_received: swap.amount_out,
        usdc_supplied,
        loss,
        loss_budget_used_ppb: budget.used_ppb,
    });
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
    pub vanna: VannaAccounts<'info>,
    /// CHECK: key checked against `JUPITER_PROGRAM_ID` when a swap is needed.
    pub jupiter_program: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token2022>,
}

/// Burns `shares` of one side and pays out that side's outcome tokens (Solidity: `redeem`). Pays from dangling tokens
/// first. On a shortfall it redeems USDC from Vanna, swaps it into CASH with the caller's Jupiter route (`swap_data`,
/// accounts in `remaining_accounts`; ignored when no swap is needed) and splits the CASH into fresh YES/NO pairs. The
/// other half of each pair stays in the pool as the opposite side's dangling tokens, so that side keeps its assets.
///
/// The swap must return at least one CASH per USDC, less `SWAP_DUST_UNITS` of fee rounding. The pool counts USDC at par,
/// so a worse price would take the difference from both sides' holders and hand it to whoever priced the route. If the
/// rounding leaves the split short of the shortfall, the redeemer is paid what it produced: at most `SWAP_DUST_UNITS`
/// under `assets`. Callers route exactly the shortfall; the last holder of a side cannot route more than the pool has.
pub fn redeem<'info>(
    ctx: Context<'info, RedeemOutcome<'info>>,
    is_yes: bool,
    shares: u64,
    swap_data: Vec<u8>,
) -> Result<()> {
    let a = &ctx.accounts;
    let pool = &a.pool;
    require!(pool.is_open(), PoolError::PoolSettled);
    require!(shares > 0, PoolError::ZeroAmount);
    a.predict.validate(pool)?;
    a.vanna.validate(pool)?;
    let pool_info = pool.to_account_info();

    // Each unit of invested USDC splits back into one token of this side, so the side's assets are its dangling tokens
    // plus the whole invested balance.
    let pool_outcome = a.predict.pool_outcome(is_yes);
    let dangling = token::amount(pool_outcome)?;
    let total_assets = checked_add(dangling, a.vanna.position.invested()?)?;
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

    // Only touch Vanna when the dangling tokens cannot cover the payout. The opposite side needs no bookkeeping: the
    // split physically mints its tokens, at the instant it mints them.
    let (mut usdc_swapped, mut cash_received) = (0, 0);
    if dangling < assets {
        let shortfall = assets - dangling;
        let usdc_in = jupiter::declared_in_amount(&swap_data)?;
        let slack = (shortfall as u128 * SWAP_SLACK_PPM as u128 / 1_000_000) as u64 + SWAP_SLACK_UNITS;
        require!(usdc_in >= shortfall && usdc_in - shortfall <= slack, PoolError::SwapAmountMismatch);

        a.vanna.ensure_idle_usdc(&pool_info, usdc_in, signer)?;
        let swap = jupiter::swap(
            &a.jupiter_program,
            ctx.remaining_accounts,
            swap_data,
            &pool_info,
            signer,
            Leg { account: a.vanna.position.pool_usdc.as_ref(), mint: USDC_MINT },
            Leg { account: a.predict.pool_cash.as_ref(), mint: CASH_MINT },
        )?;
        require!(swap.amount_out >= swap.amount_in.saturating_sub(SWAP_DUST_UNITS), PoolError::SwapBelowMinimum);
        (usdc_swapped, cash_received) = (swap.amount_in, swap.amount_out);

        // Split the whole CASH balance, which is this pool's by construction. Anything the swap returned above the
        // shortfall becomes extra pairs, shared by both sides.
        let cash = token::amount(&a.predict.pool_cash)?;
        a.predict.set_accounts(&pool_info, &token_program).split(cash, signer)?;
    }

    // Everything the split produced is this side's to pay; only the swap's fee rounding can leave it under `assets`.
    let assets = assets.min(token::amount(pool_outcome)?);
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
        usdc_swapped,
        cash_received,
    });
    Ok(())
}

/* RESOLUTION */

#[derive(Accounts)]
pub struct Settle<'info> {
    #[account(mut)]
    pub pool: Box<Account<'info, Pool>>,
    /// CHECK: key checked against `pool.market`, contents parsed by `predict::read_outcome`.
    #[account(address = pool.market @ PoolError::NotPredictMarket)]
    pub market: UncheckedAccount<'info>,
}

/// Snapshots the winner from the prediCt Market account once World's operator has written it. Permissionless. World
/// closes resolved markets shortly after paying out, so this should run promptly after `determine_outcome`. The
/// Solidity pool needs no such step: ConditionalTokens keeps a condition's payouts on chain for good.
pub fn settle(ctx: Context<Settle>) -> Result<()> {
    let pool = &mut ctx.accounts.pool;
    require!(pool.is_open(), PoolError::PoolSettled);

    let outcome = predict::read_outcome(&ctx.accounts.market)?.ok_or_else(|| error!(PoolError::MarketNotResolved))?;
    let yes_won = match outcome {
        OUTCOME_YES => true,
        OUTCOME_NO => false,
        _ => return err!(PoolError::UnsupportedOutcome),
    };

    pool.status = PoolStatus::Settled { yes_won };
    emit!(PoolSettled { pool: pool.key(), yes_won, by_resolver: false });
    Ok(())
}

#[derive(Accounts)]
pub struct SettleByResolver<'info> {
    pub resolver: Signer<'info>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump, has_one = resolver @ PoolError::NotResolver)]
    pub config: Account<'info, Config>,
    #[account(mut)]
    pub pool: Box<Account<'info, Pool>>,
    /// CHECK: key checked against `pool.market`; must already be closed.
    #[account(address = pool.market @ PoolError::NotPredictMarket)]
    pub market: UncheckedAccount<'info>,
}

/// Fallback for a pool nobody settled before World closed its market: with the Market account gone the outcome can no
/// longer be read on-chain, so the resolver records it. Refused while the Market account still exists.
pub fn settle_by_resolver(ctx: Context<SettleByResolver>, yes_won: bool) -> Result<()> {
    let pool = &mut ctx.accounts.pool;
    require!(pool.is_open(), PoolError::PoolSettled);
    require!(predict::is_closed(&ctx.accounts.market), PoolError::MarketStillOpen);

    pool.status = PoolStatus::Settled { yes_won };
    emit!(PoolSettled { pool: pool.key(), yes_won, by_resolver: true });
    Ok(())
}

#[derive(Accounts)]
#[instruction(is_yes: bool)]
pub struct RedeemSettled<'info> {
    pub authority: Signer<'info>,
    pub pool: Box<Account<'info, Pool>>,
    #[account(mut, address = pool.share_mint(is_yes) @ PoolError::AccountMismatch)]
    pub share_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(mut, token::mint = share_mint, token::token_program = token_program)]
    pub owner_shares: Box<InterfaceAccount<'info, TokenAccount>>,
    /// CHECK: key checked. Unchecked because World closes outcome mints after settlement; only touched when the pool
    /// still holds tokens of this side, which means the mint is still live.
    #[account(address = pool.outcome_mint(is_yes) @ PoolError::OutcomeMintMismatch)]
    pub outcome_mint: UncheckedAccount<'info>,
    /// CHECK: the pool's own account for this side, checked by key.
    #[account(mut, address = pool.pool_outcome_account(is_yes) @ PoolError::AccountMismatch)]
    pub pool_outcome: UncheckedAccount<'info>,
    /// CHECK: only used as a transfer destination, which Token-2022 validates against `outcome_mint`.
    #[account(mut)]
    pub recipient_outcome: UncheckedAccount<'info>,
    /// CHECK: key checked against `CASH_MINT`.
    #[account(address = CASH_MINT @ PoolError::InvalidCollateral)]
    pub collateral_mint: UncheckedAccount<'info>,
    /// CHECK: the pool's own CASH account, checked by key.
    #[account(mut, address = pool.pool_cash @ PoolError::AccountMismatch)]
    pub pool_cash: UncheckedAccount<'info>,
    /// CHECK: only used as a transfer destination, which Token-2022 validates against `collateral_mint`.
    #[account(mut)]
    pub recipient_cash: UncheckedAccount<'info>,
    /// CHECK: only used as a transfer destination, which the token program validates against USDC.
    #[account(mut)]
    pub recipient_usdc: UncheckedAccount<'info>,
    pub vanna: VannaAccounts<'info>,
    pub token_program: Program<'info, Token2022>,
}

/// Redeems shares once the pool is settled. No swap is involved: split and merge are closed, so there is nothing to
/// convert USDC back into.
///
/// Winning side: its assets are its own tokens (each worth 1 CASH), the CASH World's operator already paid the pool
/// for tokens it redeemed on the pool's behalf, and the whole invested USDC, since each invested unit would have split
/// into one winning token. Paid out in that order: tokens, then CASH, then USDC.
///
/// Losing side: its assets are its own tokens, which World pays nothing for. Holders get them back pro rata.
pub fn redeem_settled(ctx: Context<RedeemSettled>, is_yes: bool, shares: u64) -> Result<()> {
    let a = &ctx.accounts;
    let pool = &a.pool;
    let PoolStatus::Settled { yes_won } = pool.status else {
        return err!(PoolError::PoolNotSettled);
    };
    require!(shares > 0, PoolError::ZeroAmount);
    a.vanna.validate(pool)?;
    let pool_info = pool.to_account_info();

    let won = is_yes == yes_won;
    let side_tokens = token::amount(&a.pool_outcome)?;
    let (idle_cash, invested) = if won { (token::amount(&a.pool_cash)?, a.vanna.position.invested()?) } else { (0, 0) };
    let total_assets = checked_add(checked_add(side_tokens, idle_cash)?, invested)?;
    let assets = to_assets_down(shares, total_assets, a.share_mint.supply)?;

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

    let tokens_out = assets.min(side_tokens);
    if tokens_out > 0 {
        token::transfer_checked(
            &token_program,
            &a.pool_outcome,
            &a.outcome_mint,
            &a.recipient_outcome,
            &pool_info,
            tokens_out,
            signer,
        )?;
    }

    // Only the winning side can be owed more than its tokens: a side's payout never exceeds its total assets.
    let cash_out = (assets - tokens_out).min(idle_cash);
    if cash_out > 0 {
        token::transfer_checked(
            &token_program,
            &a.pool_cash,
            &a.collateral_mint,
            &a.recipient_cash,
            &pool_info,
            cash_out,
            signer,
        )?;
    }

    let usdc_out = assets - tokens_out - cash_out;
    if usdc_out > 0 {
        a.vanna.ensure_idle_usdc(&pool_info, usdc_out, signer)?;
        token::transfer_checked(
            a.vanna.spl_token_program.as_ref(),
            a.vanna.position.pool_usdc.as_ref(),
            a.vanna.usdc_mint.as_ref(),
            &a.recipient_usdc,
            &pool_info,
            usdc_out,
            signer,
        )?;
    }

    emit!(state::RedeemSettled {
        pool: pool.key(),
        is_yes,
        caller: a.authority.key(),
        on_behalf: a.owner_shares.owner,
        shares,
        tokens_out,
        cash_out,
        usdc_out,
    });
    Ok(())
}
