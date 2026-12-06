//! Liquidating a margin's account at the perps venue (Phoenix). Once a margin is at or under the liquidation line,
//! anyone may close every futures position it holds there and withdraw its collateral into the margin's vault, all in
//! one instruction. `public_liquidate` then repays the debts and seizes the tokens, the withdrawn collateral among them,
//! in the same transaction. The calls run as the margin, so the venue's validator allows each one first (in
//! liquidation mode: reduce-only orders in an allowed market, and withdrawals into the margin's own vault), and this
//! instruction checks what they did: every position closed, at a cost within the band, and no new bad debt.
use super::exec::{check_bindings, check_vaults, guard_accounts, TokenUse};
use crate::constants::*;
use crate::errors::VannaError;
use crate::events::*;
use crate::interface::{AgentAccounts, CpiBuffers};
use crate::math::HealthSnapshot;
use crate::positions::{collect_holdings, counted_amount, split_positions, token_amount, PositionList, Tokens};
use crate::state::asset_config::AssetConfig;
use crate::state::integration::Integration;
use crate::state::margin_account::MarginAccount;
use crate::state::protocol_config::{assert_protocol_action_allowed, ProtocolAction, ProtocolConfig};
use crate::state::venue::Venue;
use crate::token::verify_associated_token_account;
use crate::valuation::{agents_with, value_margin, Holding, Valuation, VenueHolding};
use anchor_lang::prelude::*;

/// One call a venue liquidation makes: its instruction data and how many of the remaining accounts it takes.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct VenueCall {
    pub data: Vec<u8>,
    pub account_count: u16,
}

#[event_cpi]
#[derive(Accounts)]
pub struct PublicLiquidateVenue<'info> {
    #[account(mut)]
    pub liquidator: Signer<'info>,
    #[account(seeds = [PROTOCOL_SEED], bump = protocol_config.bump)]
    pub protocol_config: Box<Account<'info, ProtocolConfig>>,
    #[account(
        mut,
        seeds = [MARGIN_SEED, margin_account.authority.as_ref()],
        bump = margin_account.bump
    )]
    pub margin_account: Box<Account<'info, MarginAccount>>,
    #[account(seeds = [VENUE_SEED], bump = venue.bump)]
    pub venue: Box<Account<'info, Venue>>,
    #[account(
        seeds = [INTEGRATION_SEED, venue.program_id.as_ref()],
        bump = integration.bump,
        has_one = validator @ VannaError::InvalidAgentAccounts,
        constraint = integration.is_venue @ VannaError::InvalidVenueAccount
    )]
    pub integration: Box<Account<'info, Integration>>,
    /// CHECK: the venue's program, by address.
    #[account(executable, address = venue.program_id @ VannaError::InvalidVenueAccount)]
    pub target_program: UncheckedAccount<'info>,
    /// CHECK: the venue integration's validator.
    #[account(executable)]
    pub validator: UncheckedAccount<'info>,
    #[account(seeds = [ASSET_SEED, venue.collateral_mint.as_ref()], bump = collateral_asset.bump)]
    pub collateral_asset: Box<Account<'info, AssetConfig>>,
    /// CHECK: the margin's associated token account for the venue's collateral, checked in the handler: the one
    /// account a venue call may pay into.
    pub collateral_vault: UncheckedAccount<'info>,
}

/// Closes every futures position of a margin at the venue and withdraws its collateral there. Remaining accounts, in
/// order:
/// 1. each call's accounts, `account_count` of them per call, in the order of `calls`;
/// 2. the margin's positions (`Tokens::Held`, leaving out the venue's collateral token, which is named above);
/// 3. the oracle's segment: the price book, Phoenix's exchange and asset map, the margin's trader, and the orderbook
///    and index feed of every market the margin holds a position in.
///
/// The margin must owe something and be at or under the liquidation line. After the calls no position may be open;
/// the closes may cost at most `VENUE_CLOSE_LOSS_BPS` of the positions' initial margin (`VENUE_RESCUE_BAND_BPS` of
/// their notional for a margin that already owed more than it held), measured as the value the margin lost; and a
/// margin that held more than it owed must still do so (`VenueLiquidationCreatesBadDebt`).
pub fn public_liquidate_venue<'info>(
    ctx: Context<'info, PublicLiquidateVenue<'info>>,
    calls: Vec<VenueCall>,
) -> Result<()> {
    let accounts = &ctx.accounts;
    let protocol = &accounts.protocol_config;
    let margin = &accounts.margin_account;
    let collateral = &accounts.collateral_asset;
    let vault = &accounts.collateral_vault;
    assert_protocol_action_allowed(protocol.operating_mode, ProtocolAction::Liquidate)?;
    require!(margin.debt_count > 0, VannaError::PositionHealthy);
    require!(margin.venue_active, VannaError::VenueNotActive);
    require!(
        !calls.is_empty() && calls.len() <= usize::from(MAX_VENUE_LIQUIDATION_CALLS),
        VannaError::InvalidVenueCalls
    );
    // What the venue pays out must count and be seized: an allowed token, into the margin's own vault.
    require!(protocol.is_allowed_token(collateral.asset_index), VannaError::AssetNotCollateralEnabled);
    let margin_key = margin.key();
    verify_associated_token_account(vault.key, &margin_key, &collateral.mint, &collateral.token_program)?;
    require!(!vault.data_is_empty() && *vault.owner == collateral.token_program, VannaError::InvalidVault);
    let clock = Clock::get()?;

    let call_len = calls.iter().map(|call| usize::from(call.account_count)).sum::<usize>();
    require!(call_len <= ctx.remaining_accounts.len(), VannaError::InvalidCallAccounts);
    let (call_accounts, rest) = ctx.remaining_accounts.split_at(call_len);
    let list = PositionList { tokens: Tokens::Held, named_token: Some(collateral.asset_index), named_debt: None };
    let (groups, agent_accounts) = split_positions(rest, margin, protocol, list)?;
    let holdings = collect_holdings(margin, protocol, groups, ctx.program_id, &clock, list)?;
    let venue = VenueHolding::of(&accounts.venue, margin_key);
    let agents = AgentAccounts::parse(agent_accounts, &agents_with(&holdings, Some(&venue), &[]))?;
    let value = |collateral_amount: u64| -> Result<(Valuation, HealthSnapshot)> {
        let mut all = holdings.clone();
        all.push(Holding::token(collateral, collateral_amount, false));
        let valuation = value_margin(&all, Some(&venue), &agents)?;
        let health = valuation.liquidation_health()?;
        Ok((valuation, health))
    };

    let held = margin.held_tokens();
    let counted_before = if held.holds(collateral.asset_index) { counted_amount(vault)? } else { 0 };
    let (before, health_before) = value(counted_before)?;
    require!(health_before.is_liquidatable(protocol.health_line_wad()), VannaError::PositionHealthy);
    let venue_before = before.venue.ok_or(VannaError::VenueNotActive)?;
    // A margin that already owes more than it holds is rescued: its closes may cost more.
    let rescue = health_before.collateral_value < health_before.debt_value;

    let vault_before = token_amount(vault)?;
    {
        let seeds = margin.seeds();
        let signer: &[&[&[u8]]] = &[&seeds[..]];
        let target = accounts.target_program.key();
        // One set of buffers for every call, sized for the widest call and the longest review.
        let widest = calls.iter().map(|call| usize::from(call.account_count)).max().unwrap_or(0);
        let longest = calls.iter().map(|call| call.data.len()).max().unwrap_or(0);
        let mut cpi = CpiBuffers::with_capacity(widest, 8 + 32 * (widest + 4) + longest + 16);
        let mut tokens_in: Vec<TokenUse> = Vec::with_capacity(1);
        let mut rest = call_accounts;
        for venue_call in &calls {
            let (call, tail) = rest.split_at(usize::from(venue_call.account_count));
            rest = tail;
            let permit = cpi.review_liquidation(
                &accounts.validator,
                &target,
                &venue_call.data,
                call,
                &margin_key,
                &margin.authority,
            )?;
            // A liquidation's call never spends from the margin.
            require!(permit.tokens_out.is_empty() && permit.max_spent.is_empty(), VannaError::InvalidAgentAnswer);
            check_bindings(&permit, call, &margin_key)?;
            // It pays only into the margin's vault for the venue's collateral.
            tokens_in.clear();
            for index in &permit.tokens_in {
                let account = call.get(usize::from(*index)).ok_or(VannaError::InvalidCallAccounts)?;
                require_keys_eq!(account.key(), vault.key(), VannaError::InvalidCallAccounts);
                tokens_in.push(TokenUse {
                    vault: account,
                    mint: collateral.mint,
                    asset_index: collateral.asset_index,
                    before: token_amount(account)?,
                });
            }
            guard_accounts(call, &margin_key, &margin.authority, &[vault.key()])?;
            cpi.invoke_as(&accounts.target_program, call, &venue_call.data, &margin_key, signer)?;
            check_vaults(&tokens_in, &[], &[], &margin_key)?;
        }
    }

    // Every position closed at once, and a solvent margin still solvent.
    let vault_after = token_amount(vault)?;
    let (after, health_after) = value(counted_amount(vault)?)?;
    let venue_after = after.venue.ok_or(VannaError::VenueNotActive)?;
    require!(venue_after.positions == 0, VannaError::VenuePositionsOpen);
    // What the closes cost, against every position marked at its index: the value the margin lost.
    let allowance = match rescue {
        true => bps_of(venue_before.notional, VENUE_RESCUE_BAND_BPS),
        false => bps_of(venue_before.initial_margin, VENUE_CLOSE_LOSS_BPS),
    };
    let lost = health_before.collateral_value.saturating_sub(health_after.collateral_value);
    require!(lost <= allowance, VannaError::VenueCloseOutsideBand);
    require!(
        rescue || health_after.collateral_value >= health_after.debt_value,
        VannaError::VenueLiquidationCreatesBadDebt
    );

    let asset_index = collateral.asset_index;
    let liquidator = accounts.liquidator.key();
    let margin = &mut ctx.accounts.margin_account;
    if vault_after > 0 {
        margin.hold_seizable(asset_index)?;
    }
    margin.venue_active = venue_after.open;
    let event_sequence = margin.next_event_sequence()?;
    emit_cpi!(VenueLiquidated {
        margin_account: margin_key,
        liquidator,
        calls: calls.len() as u8,
        positions_closed: venue_before.positions.saturating_sub(venue_after.positions),
        venue_value_before: venue_before.value,
        venue_value_after: venue_after.value,
        collateral_withdrawn: vault_after.saturating_sub(vault_before),
        collateral_value: health_after.collateral_value,
        debt_value: health_after.debt_value,
        venue_open: venue_after.open,
        event_sequence,
        timestamp: clock.unix_timestamp,
    });
    Ok(())
}

fn bps_of(amount: u128, bps: u16) -> u128 {
    amount.saturating_mul(u128::from(bps)) / 10_000
}
