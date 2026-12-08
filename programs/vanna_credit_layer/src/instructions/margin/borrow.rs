use crate::constants::*;
use crate::errors::VannaError;
use crate::events::*;
use crate::interface::AgentAccounts;
use crate::interface::PriceChecks;
use crate::math::{assets_to_debt_shares_up, available_lender_cash, debt_shares_to_assets_up};
use crate::positions::{collect_holdings, split_positions, split_venue, vault_amounts, PositionList, Tokens};
use crate::state::asset_config::AssetConfig;
use crate::state::debt_position::DebtPosition;
use crate::state::margin_account::MarginAccount;
use crate::state::protocol_config::{assert_protocol_action_allowed, ProtocolAction, ProtocolConfig};
use crate::state::reserve::{assert_reserve_action_allowed, Reserve};
use crate::token::{gross_up_for_transfer_fee, net_of_transfer_fee, transfer_measured};
use crate::valuation::{agents_with, value_margin, Holding, VenueHolding};
use anchor_lang::prelude::*;
use anchor_spl::associated_token::AssociatedToken;
use anchor_spl::token_interface::{Mint, TokenAccount, TokenInterface};

#[derive(Accounts)]
pub struct UserBorrow<'info> {
    #[account(mut)]
    pub authority: Signer<'info>,
    #[account(seeds = [PROTOCOL_SEED], bump = protocol_config.bump)]
    pub protocol_config: Box<Account<'info, ProtocolConfig>>,
    #[account(
        mut,
        seeds = [MARGIN_SEED, margin_account.authority.as_ref()],
        bump = margin_account.bump,
        has_one = authority @ VannaError::Unauthorized
    )]
    pub margin_account: Box<Account<'info, MarginAccount>>,
    #[account(seeds = [ASSET_SEED, mint.key().as_ref()], bump = asset_config.bump)]
    pub asset_config: Box<Account<'info, AssetConfig>>,
    #[account(mut, seeds = [RESERVE_SEED, mint.key().as_ref()], bump = reserve.bump)]
    pub reserve: Box<Account<'info, Reserve>>,
    #[account(
        init_if_needed,
        payer = authority,
        space = 8 + DebtPosition::INIT_SPACE,
        seeds = [DEBT_SEED, margin_account.key().as_ref(), reserve.key().as_ref()],
        bump
    )]
    pub debt_position: Box<Account<'info, DebtPosition>>,
    /// Its owner must be the token program passed: the registered asset's (its config is derived from this mint).
    #[account(mint::token_program = token_program)]
    pub mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(mut, address = reserve.liquidity_vault @ VannaError::InvalidVault)]
    pub reserve_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(
        init_if_needed,
        payer = authority,
        associated_token::mint = mint,
        associated_token::authority = margin_account,
        associated_token::token_program = token_program,
    )]
    pub margin_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    pub token_program: Interface<'info, TokenInterface>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

pub fn user_borrow<'info>(
    ctx: Context<'info, UserBorrow<'info>>,
    assets: u64,
    max_debt_shares: u128,
    tokens: u8,
) -> Result<()> {
    assert_protocol_action_allowed(ctx.accounts.protocol_config.operating_mode, ProtocolAction::Borrow)?;
    assert_reserve_action_allowed(ctx.accounts.reserve.status, ProtocolAction::Borrow)?;
    require!(assets > 0, VannaError::ZeroAmount);
    if ctx.accounts.debt_position.margin_account == Pubkey::default() {
        let margin_key = ctx.accounts.margin_account.key();
        let reserve_key = ctx.accounts.reserve.key();
        let position = &mut ctx.accounts.debt_position;
        position.margin_account = margin_key;
        position.reserve = reserve_key;
        position.bump = ctx.bumps.debt_position;
    }

    let clock = Clock::get()?;
    ctx.accounts.reserve.accrue_interest(clock.unix_timestamp)?;

    // The pool and the position as they will be once the borrow is booked: debt shares rounded up, within the borrow
    // cap and the lenders' cash.
    let reserve = &ctx.accounts.reserve;
    let total_assets_after = reserve.total_borrow_assets.checked_add(assets).ok_or(VannaError::MathOverflow)?;
    require!(total_assets_after <= reserve.borrow_cap, VannaError::BorrowCapExceeded);
    let cash = available_lender_cash(reserve.accounted_liquidity_assets, reserve.accrued_protocol_fees);
    require!(assets <= cash, VannaError::InsufficientLiquidity);
    let new_debt_shares = assets_to_debt_shares_up(assets, reserve.total_borrow_shares, reserve.total_borrow_assets)?;
    require!(new_debt_shares <= max_debt_shares, VannaError::SlippageExceeded);
    let total_shares_after =
        reserve.total_borrow_shares.checked_add(new_debt_shares).ok_or(VannaError::MathOverflow)?;
    let position_shares =
        ctx.accounts.debt_position.borrow_shares.checked_add(new_debt_shares).ok_or(VannaError::MathOverflow)?;
    let debt_after = debt_shares_to_assets_up(position_shares, total_shares_after, total_assets_after)?;

    let asset_index = ctx.accounts.asset_config.asset_index;
    let protocol = &ctx.accounts.protocol_config;
    let limit = protocol.token_limit();
    let held_tokens = ctx.accounts.margin_account.held_tokens();
    let list =
        PositionList { tokens: Tokens::of(tokens), named_token: Some(asset_index), named_debt: Some(asset_index) };
    let (positions, rest) = split_positions(ctx.remaining_accounts, &ctx.accounts.margin_account, protocol, list)?;
    // A margin with an account at the perps venue passes the venue account after its groups, and the venue counts.
    let margin = &ctx.accounts.margin_account;
    let (venue, agent_accounts) = split_venue(rest, margin.venue_active, ctx.program_id)?;
    let venue = venue.map(|venue| VenueHolding::of(&venue, margin.key()));
    let mut holdings =
        collect_holdings(&ctx.accounts.margin_account, protocol, positions, ctx.program_id, &clock, list)?;
    let mut observed = vault_amounts(&holdings, positions)?;

    let asset = &ctx.accounts.asset_config;
    holdings.push(Holding::token(asset, debt_after, true));
    // The borrowed tokens land in the margin's vault: an allowed token counts there, and a tracked margin holds it
    // from now on (committed, against the per-margin limit, once the transfer is done).
    if protocol.is_allowed_token(asset_index) {
        let arriving =
            net_of_transfer_fee(&ctx.accounts.mint.to_account_info(), &ctx.accounts.token_program.key(), assets)?;
        let vault = &ctx.accounts.margin_vault;
        let held = if vault.is_frozen() { 0 } else { vault.amount };
        holdings.push(Holding::token(asset, held.checked_add(arriving).ok_or(VannaError::MathOverflow)?, false));
    }
    let agents = AgentAccounts::parse(agent_accounts, &agents_with(&holdings, venue.as_ref(), &[]))?;
    let health = value_margin(&holdings, venue.as_ref(), &agents)?
        .borrow_health(PriceChecks::ALL, protocol.borrow_line_wad())?;

    let reserve = &mut ctx.accounts.reserve;
    reserve.accounted_liquidity_assets -= assets; // within the lenders' cash, checked above
    reserve.total_borrow_assets = total_assets_after;
    reserve.total_borrow_shares = total_shares_after;

    ctx.accounts.debt_position.credit_shares(new_debt_shares)?;
    if !ctx.accounts.margin_account.is_debt_active(asset_index) {
        require!(ctx.accounts.protocol_config.can_add_debt(&ctx.accounts.margin_account), VannaError::TooManyAssets);
        ctx.accounts.margin_account.add_active_debt(asset_index)?;
    }

    let reserve_account_info = ctx.accounts.reserve.to_account_info();
    let reserve_seeds = ctx.accounts.reserve.seeds();
    let received = transfer_measured(
        &ctx.accounts.token_program,
        &ctx.accounts.mint,
        &ctx.accounts.reserve_vault,
        &mut ctx.accounts.margin_vault,
        &reserve_account_info,
        &[&reserve_seeds[..]],
        assets,
    )?;
    observed.push((asset_index, ctx.accounts.margin_vault.amount));
    ctx.accounts.margin_account.commit_held_tokens(held_tokens, &limit, &[asset_index], &observed)?;

    let event_sequence = ctx.accounts.margin_account.next_event_sequence()?;
    emit!(Borrowed {
        margin_account: ctx.accounts.margin_account.key(),
        reserve: ctx.accounts.reserve.key(),
        assets: received,
        debt_shares: new_debt_shares,
        total_debt_shares: ctx.accounts.debt_position.borrow_shares,
        borrow_health_factor_wad: health.health_factor_wad,
        event_sequence,
        timestamp: clock.unix_timestamp,
    });
    Ok(())
}

#[derive(Accounts)]
pub struct UserRepayFromMargin<'info> {
    pub authority: Signer<'info>,
    #[account(
        mut,
        seeds = [MARGIN_SEED, margin_account.authority.as_ref()],
        bump = margin_account.bump,
        has_one = authority @ VannaError::Unauthorized
    )]
    pub margin_account: Box<Account<'info, MarginAccount>>,
    #[account(seeds = [ASSET_SEED, mint.key().as_ref()], bump = asset_config.bump)]
    pub asset_config: Box<Account<'info, AssetConfig>>,
    #[account(mut, seeds = [RESERVE_SEED, mint.key().as_ref()], bump = reserve.bump)]
    pub reserve: Box<Account<'info, Reserve>>,
    #[account(
        mut,
        seeds = [DEBT_SEED, margin_account.key().as_ref(), reserve.key().as_ref()],
        bump = debt_position.bump
    )]
    pub debt_position: Box<Account<'info, DebtPosition>>,
    /// Its owner must be the token program passed: the registered asset's (its config is derived from this mint).
    #[account(mint::token_program = token_program)]
    pub mint: Box<InterfaceAccount<'info, Mint>>,
    /// The margin's associated token account for this mint.
    #[account(
        mut,
        associated_token::mint = mint,
        associated_token::authority = margin_account,
        associated_token::token_program = token_program
    )]
    pub margin_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, address = reserve.liquidity_vault @ VannaError::InvalidVault)]
    pub reserve_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    pub token_program: Interface<'info, TokenInterface>,
}

pub fn user_repay_from_margin(ctx: Context<UserRepayFromMargin>, max_assets: u64, repay_all: bool) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    ctx.accounts.reserve.accrue_interest(now)?;

    let current_debt_assets = debt_shares_to_assets_up(
        ctx.accounts.debt_position.borrow_shares,
        ctx.accounts.reserve.total_borrow_shares,
        ctx.accounts.reserve.total_borrow_assets,
    )?;
    require!(current_debt_assets > 0, VannaError::ZeroAmount);

    let requested = if repay_all { current_debt_assets } else { max_assets.min(current_debt_assets) };
    let requested_gross =
        gross_up_for_transfer_fee(&ctx.accounts.mint.to_account_info(), &ctx.accounts.token_program.key(), requested)?;
    let target_repay = requested_gross.min(ctx.accounts.margin_vault.amount);
    require!(target_repay > 0, VannaError::ZeroAmount);

    let margin_account_info = ctx.accounts.margin_account.to_account_info();
    let margin_seeds = ctx.accounts.margin_account.seeds();
    let received = transfer_measured(
        &ctx.accounts.token_program,
        &ctx.accounts.mint,
        &ctx.accounts.margin_vault,
        &mut ctx.accounts.reserve_vault,
        &margin_account_info,
        &[&margin_seeds[..]],
        target_repay,
    )?;

    let shares_to_burn = ctx.accounts.reserve.repay(&mut ctx.accounts.debt_position, received, current_debt_assets)?;

    if ctx.accounts.debt_position.borrow_shares == 0 {
        ctx.accounts.margin_account.remove_active_debt(ctx.accounts.asset_config.asset_index)?;
    }
    // An emptied vault leaves the held tokens only once the margin owes nothing: while it owes, the list a close-out
    // names stays as it was (the empty vault counts nothing), so a repayment cannot race a liquidator.
    if ctx.accounts.margin_account.is_debt_free() {
        ctx.accounts.margin_vault.reload()?;
        let left = (ctx.accounts.asset_config.asset_index, ctx.accounts.margin_vault.amount);
        ctx.accounts.margin_account.release_empty_tokens(&[left]);
    }

    let event_sequence = ctx.accounts.margin_account.next_event_sequence()?;
    emit!(DebtRepaid {
        margin_account: ctx.accounts.margin_account.key(),
        reserve: ctx.accounts.reserve.key(),
        payer: ctx.accounts.authority.key(),
        assets: received,
        debt_shares_burned: shares_to_burn,
        remaining_debt_shares: ctx.accounts.debt_position.borrow_shares,
        event_sequence,
        timestamp: now,
    });
    Ok(())
}
