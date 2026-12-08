use crate::constants::*;
use crate::errors::VannaError;
use crate::events::*;
use crate::interface::{AgentAccounts, PriceChecks};
use crate::positions::{collect_holdings, split_positions, split_venue, vault_amounts, PositionList, Tokens};
use crate::state::asset_config::AssetConfig;
use crate::state::margin_account::MarginAccount;
use crate::state::protocol_config::{assert_protocol_action_allowed, ProtocolAction, ProtocolConfig};
use crate::token::{transfer, transfer_measured};
use crate::valuation::{agents_with, value_margin, Holding, VenueHolding};
use anchor_lang::prelude::*;
use anchor_spl::associated_token::AssociatedToken;
use anchor_spl::token_interface::{Mint, TokenAccount, TokenInterface};

#[derive(Accounts)]
pub struct UserDepositCollateral<'info> {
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
    /// Its owner must be the token program passed: the registered asset's (its config is derived from this mint).
    #[account(mint::token_program = token_program)]
    pub mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(
        mut,
        token::mint = mint,
        token::authority = authority,
        token::token_program = token_program
    )]
    pub source_token_account: Box<InterfaceAccount<'info, TokenAccount>>,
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

/// Moves the owner's tokens into the margin's vault for this mint. Only an allowed collateral token with direct
/// deposits on; a farm receipt arrives through its farm instead. A token the margin holds may always be topped up,
/// even under the line. A new token joining a margin that owes something changes the list a close-out names, so it
/// must leave the margin over the liquidation line (`lifts_over_the_line`): a rescue goes through, a dust deposit
/// cannot race a liquidator.
/// A token the margin owes may be deposited in any mode, whatever its flags and the token limit, since repaying draws
/// from this vault; it joins the held tokens only if it is held already.
pub fn user_deposit_collateral<'info>(ctx: Context<'info, UserDepositCollateral<'info>>, amount: u64) -> Result<()> {
    let asset = &ctx.accounts.asset_config;
    let asset_index = asset.asset_index;
    let repaying = ctx.accounts.margin_account.is_debt_active(asset_index);
    let action = if repaying { ProtocolAction::RepaymentDeposit } else { ProtocolAction::CollateralDeposit };
    assert_protocol_action_allowed(ctx.accounts.protocol_config.operating_mode, action)?;
    let collateral = asset.collateral_enabled && ctx.accounts.protocol_config.is_allowed_token(asset_index);
    if !repaying {
        require!(collateral, VannaError::AssetNotCollateralEnabled);
        require!(asset.deposits_enabled, VannaError::DepositsDisabled);
    }

    let limit = ctx.accounts.protocol_config.token_limit();
    let held = ctx.accounts.margin_account.held_tokens();

    // What arrived, after any Token-2022 transfer fee. Refuses a zero `amount` (`ZeroAmount`).
    let owner = ctx.accounts.authority.to_account_info();
    let received = transfer_measured(
        &ctx.accounts.token_program,
        &ctx.accounts.mint,
        &ctx.accounts.source_token_account,
        &mut ctx.accounts.margin_vault,
        &owner,
        &[],
        amount,
    )?;

    let vault_amount = ctx.accounts.margin_vault.amount;
    if !repaying && !held.holds(asset_index) && !ctx.accounts.margin_account.is_debt_free() {
        lifts_over_the_line(&ctx, vault_amount)?;
    }
    let added: &[u16] = if repaying { &[] } else { &[asset_index] };
    ctx.accounts.margin_account.commit_held_tokens(held, &limit, added, &[(asset_index, vault_amount)])?;

    let event_sequence = ctx.accounts.margin_account.next_event_sequence()?;
    emit!(CollateralDeposited {
        margin_account: ctx.accounts.margin_account.key(),
        mint: ctx.accounts.mint.key(),
        amount: received,
        new_collateral_amount: ctx.accounts.margin_vault.amount,
        event_sequence,
        timestamp: Clock::get()?.unix_timestamp,
    });
    Ok(())
}

/// Requires a margin that owes something to be over the liquidation line once `vault_amount` of a new token counts,
/// valued as a close-out values it. The remaining accounts are what a close-out reads: the held positions
/// (`Tokens::Held`), then the oracle and its accounts.
fn lifts_over_the_line<'info>(ctx: &Context<'info, UserDepositCollateral<'info>>, vault_amount: u64) -> Result<()> {
    let (margin, protocol, asset) =
        (&ctx.accounts.margin_account, &ctx.accounts.protocol_config, &ctx.accounts.asset_config);
    let list = PositionList { tokens: Tokens::Held, named_token: Some(asset.asset_index), named_debt: None };
    let (positions, rest) = split_positions(ctx.remaining_accounts, margin, protocol, list)?;
    let (venue, agent_accounts) = split_venue(rest, margin.venue_active, ctx.program_id)?;
    let venue = venue.map(|venue| VenueHolding::of(&venue, margin.key()));
    let mut holdings = collect_holdings(margin, protocol, positions, ctx.program_id, &Clock::get()?, list)?;
    holdings.push(Holding::token(asset, vault_amount, false));
    let agents = AgentAccounts::parse(agent_accounts, &agents_with(&holdings, venue.as_ref(), &[]))?;
    let line = protocol.health_line_wad();
    let health = value_margin(&holdings, venue.as_ref(), &agents)?.liquidation_health()?;
    require!(!health.is_liquidatable(line), VannaError::HealthFactorTooLow);
    Ok(())
}

#[derive(Accounts)]
pub struct UserWithdrawCollateral<'info> {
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
    /// Its owner must be the token program passed: the registered asset's (its config is derived from this mint).
    #[account(mint::token_program = token_program)]
    pub mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(
        mut,
        token::mint = mint,
        token::authority = authority,
        token::token_program = token_program
    )]
    pub destination_token_account: Box<InterfaceAccount<'info, TokenAccount>>,
    /// The margin's associated token account for this mint: the one vault per token that valuations and close-outs
    /// read.
    #[account(
        mut,
        associated_token::mint = mint,
        associated_token::authority = margin_account,
        associated_token::token_program = token_program
    )]
    pub margin_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    pub token_program: Interface<'info, TokenInterface>,
}

/// Sends tokens from the margin's vault to its owner: a margin with debt must stay above the borrow line without them,
/// valued as for a borrow; one with no debt withdraws freely.
/// `min_health_factor_wad`, if set, is the owner's own floor.
pub fn user_withdraw_collateral<'info>(
    ctx: Context<'info, UserWithdrawCollateral<'info>>,
    amount: u64,
    min_health_factor_wad: u128,
    tokens: u8,
) -> Result<()> {
    assert_protocol_action_allowed(ctx.accounts.protocol_config.operating_mode, ProtocolAction::CollateralWithdraw)?;
    require!(amount > 0, VannaError::ZeroAmount);
    let projected_amount =
        ctx.accounts.margin_vault.amount.checked_sub(amount).ok_or(VannaError::InsufficientCollateral)?;
    let clock = Clock::get()?;
    let asset_index = ctx.accounts.asset_config.asset_index;
    let limit = ctx.accounts.protocol_config.token_limit();
    let held = ctx.accounts.margin_account.held_tokens();
    let mut observed = vec![(asset_index, projected_amount)];

    let health_factor = if ctx.accounts.margin_account.is_debt_free() {
        u128::MAX
    } else {
        let protocol = &ctx.accounts.protocol_config;
        let list = PositionList { tokens: Tokens::of(tokens), named_token: Some(asset_index), named_debt: None };
        let margin = &ctx.accounts.margin_account;
        let (positions, rest) = split_positions(ctx.remaining_accounts, margin, protocol, list)?;
        let (venue, agent_accounts) = split_venue(rest, margin.venue_active, ctx.program_id)?;
        let venue = venue.map(|venue| VenueHolding::of(&venue, margin.key()));
        let mut holdings =
            collect_holdings(&ctx.accounts.margin_account, protocol, positions, ctx.program_id, &clock, list)?;
        observed.extend(vault_amounts(&holdings, positions)?);
        // A token a tracked margin does not hold never counted, so withdrawing it changes nothing.
        if protocol.is_allowed_token(asset_index) && held.holds(asset_index) {
            holdings.push(Holding::token(&ctx.accounts.asset_config, projected_amount, false));
        }
        let agents = AgentAccounts::parse(agent_accounts, &agents_with(&holdings, venue.as_ref(), &[]))?;
        value_margin(&holdings, venue.as_ref(), &agents)?
            .borrow_health(PriceChecks::ALL, protocol.borrow_line_wad())?
            .health_factor_wad
    };
    if min_health_factor_wad > 0 {
        require!(health_factor >= min_health_factor_wad, VannaError::HealthFactorTooLow);
    }

    let margin_account_info = ctx.accounts.margin_account.to_account_info();
    let seeds = ctx.accounts.margin_account.seeds();
    transfer(
        &ctx.accounts.token_program,
        &ctx.accounts.mint,
        &ctx.accounts.margin_vault,
        &ctx.accounts.destination_token_account,
        &margin_account_info,
        &[&seeds[..]],
        amount,
    )?;
    ctx.accounts.margin_account.commit_held_tokens(held, &limit, &[], &observed)?;

    let event_sequence = ctx.accounts.margin_account.next_event_sequence()?;
    emit!(CollateralWithdrawn {
        margin_account: ctx.accounts.margin_account.key(),
        mint: ctx.accounts.mint.key(),
        amount,
        new_collateral_amount: projected_amount,
        borrow_health_factor_wad: health_factor,
        event_sequence,
        timestamp: clock.unix_timestamp,
    });
    Ok(())
}
