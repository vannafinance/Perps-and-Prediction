//! Liquidation is a full close-out: once a margin's health is at or under the liquidation line, anyone may repay every
//! debt in full and take every token it holds. Everything goes to
//! the liquidator, profit or loss: no protocol fee and no write-off, so lenders never take a loss from a liquidation.
//! Farm receipts such as kUSDC or USD* are tokens like any other, so no farm is called.
use crate::constants::*;
use crate::errors::VannaError;
use crate::events::*;
use crate::interface::{find_account, AgentAccounts, PriceChecks};
use crate::math::debt_shares_to_assets_up;
use crate::positions::{
    collect_holdings, counted_amount, split_positions, split_venue, token_amount, vault_amounts, PositionList, Tokens,
    COLLATERAL_GROUP_LEN, DEBT_GROUP_LEN,
};
use crate::state::asset_config::AssetConfig;
use crate::state::debt_position::DebtPosition;
use crate::state::margin_account::MarginAccount;
use crate::state::protocol_config::{assert_protocol_action_allowed, ProtocolAction, ProtocolConfig};
use crate::state::reserve::Reserve;
use crate::token::{gross_up_for_transfer_fee, transfer_accounts, TransferToken};
use crate::valuation::{agents_with, value_margin, VenueHolding};
use anchor_lang::prelude::*;
use anchor_spl::associated_token::get_associated_token_address_with_program_id;

#[event_cpi]
#[derive(Accounts)]
pub struct PublicLiquidate<'info> {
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
}

/// Liquidates a margin at or under the liquidation line. Remaining accounts, in order:
/// 1. the margin's positions (`Tokens::Held`): each held token's asset config and vault, then each debt's asset
///    config, reserve and debt position;
/// 2. while the margin has an account at the perps venue, the venue account: the venue's equity counts as collateral,
///    and every futures position there must already be closed (`public_liquidate_venue`, earlier in the transaction);
/// 3. `settlement_len` accounts looked up by address, in any order: for every seized token and every debt its mint,
///    token program and the liquidator's associated token account, and for every debt its reserve's liquidity vault;
/// 4. the oracle and the accounts it reads.
pub fn public_liquidate<'info>(ctx: Context<'info, PublicLiquidate<'info>>, settlement_len: u8) -> Result<()> {
    let protocol = &ctx.accounts.protocol_config;
    let margin = &ctx.accounts.margin_account;
    assert_protocol_action_allowed(protocol.operating_mode, ProtocolAction::Liquidate)?;
    require!(margin.debt_count > 0, VannaError::PositionHealthy);
    let clock = Clock::get()?;

    // Value every held token and every debt, and check the margin is at or under the line.
    let list = PositionList::all(Tokens::Held);
    let (groups, rest) = split_positions(ctx.remaining_accounts, margin, protocol, list)?;
    let (venue, rest) = split_venue(rest, margin.venue_active, ctx.program_id)?;
    let venue = venue.map(|venue| VenueHolding::of(&venue, margin.key()));
    require!(usize::from(settlement_len) <= rest.len(), VannaError::IncompletePositionAccounts);
    let (settlement, agent_accounts) = rest.split_at(usize::from(settlement_len));
    let holdings = collect_holdings(margin, protocol, groups, ctx.program_id, &clock, list)?;
    let agents = AgentAccounts::parse(agent_accounts, &agents_with(&holdings, venue.as_ref(), &[]))?;
    let valuation = value_margin(&holdings, venue.as_ref(), &agents)?;
    let health = valuation.liquidation_health()?;
    require!(health.is_liquidatable(protocol.health_line_wad()), VannaError::PositionHealthy);
    // Futures positions are closed before the debts are repaid, all at once: a close-out never leaves the margin's
    // positions running without the collateral that backed them.
    require!(valuation.venue.is_none_or(|venue| venue.positions == 0), VannaError::VenuePositionsOpen);
    // Every seized token needs a price: one the oracle cannot answer counts $0 and would make the margin look poorer
    // than it is. (A stale price, or one too uncertain to trust, is tolerated while it is a small part of the margin:
    // `liquidation_health`.)
    let seized_prices =
        holdings.iter().zip(&valuation.prices).filter(|(holding, _)| holding.is_token() && holding.held() > 0);
    for (_, price) in seized_prices {
        require!(price.value > 0 || price.checks != PriceChecks::NONE.0, VannaError::UnpricedCollateral);
    }

    let tokens = holdings.iter().filter(|holding| holding.is_token()).count();
    let (token_groups, debt_groups) = groups.split_at(tokens * COLLATERAL_GROUP_LEN);
    let liquidator_key = ctx.accounts.liquidator.key();
    let liquidator = ctx.accounts.liquidator.to_account_info();
    let margin_info = ctx.accounts.margin_account.to_account_info();
    let seeds = margin.seeds();
    let margin_seeds: &[&[&[u8]]] = &[&seeds[..]];

    // Every held token goes to the liquidator first, so it can repay from what it receives. A frozen vault cannot move
    // and stays with the margin.
    let mut seized = Vec::with_capacity(tokens);
    for group in token_groups.chunks_exact(COLLATERAL_GROUP_LEN) {
        let asset = Account::<AssetConfig>::try_from(&group[0])?;
        let amount = counted_amount(&group[1])?;
        if amount > 0 {
            let (mint, program, destination) = liquidator_accounts(settlement, &liquidator_key, &asset)?;
            transfer_accounts(
                TransferToken { program, mint, decimals: asset.decimals },
                &group[1],
                destination,
                &margin_info,
                margin_seeds,
                amount,
            )?;
            seized.push((asset.mint, amount, destination.key()));
        }
    }
    let observed = vault_amounts(&holdings, groups)?;

    // Every debt is repaid in full, from the liquidator's account for its token.
    let margin = &mut ctx.accounts.margin_account;
    let mut repaid = Vec::with_capacity(debt_groups.len() / DEBT_GROUP_LEN);
    for (group, holding) in debt_groups.chunks_exact(DEBT_GROUP_LEN).zip(holdings.iter().skip(tokens)) {
        let asset = Account::<AssetConfig>::try_from(&group[0])?;
        let mut reserve = Account::<Reserve>::try_from(&group[1])?;
        let mut position = Account::<DebtPosition>::try_from(&group[2])?;
        reserve.accrue_interest(clock.unix_timestamp)?;
        let debt =
            debt_shares_to_assets_up(position.borrow_shares, reserve.total_borrow_shares, reserve.total_borrow_assets)?;
        let (mint, program, source) = liquidator_accounts(settlement, &liquidator_key, &asset)?;
        let vault = find_account(settlement, &reserve.liquidity_vault).ok_or(VannaError::MissingLiquidationAccount)?;
        let before = token_amount(vault)?;
        let token = TransferToken { program, mint, decimals: asset.decimals };
        transfer_accounts(token, source, vault, &liquidator, &[], gross_up_for_transfer_fee(mint, program.key, debt)?)?;
        let received = token_amount(vault)?.checked_sub(before).ok_or(VannaError::MathUnderflow)?;
        require!(received >= debt, VannaError::OutstandingDebt);
        // Received in full, so `repay` burns every share of the position.
        let burned = reserve.repay(&mut position, received, debt)?;
        margin.remove_active_debt(holding.asset_index)?;
        reserve.exit(ctx.program_id)?;
        position.exit(ctx.program_id)?;
        repaid.push((reserve.key(), received, burned));
    }
    margin.release_empty_tokens(&observed);

    let (margin_key, tokens_seized, debts_repaid) = (margin.key(), seized.len() as u8, repaid.len() as u8);
    for (mint, amount, destination) in seized {
        let event_sequence = ctx.accounts.margin_account.next_event_sequence()?;
        emit_cpi!(CollateralSeized {
            margin_account: margin_key,
            liquidator: liquidator_key,
            mint,
            amount,
            destination,
            event_sequence,
            timestamp: clock.unix_timestamp,
        });
    }
    for (reserve, assets, debt_shares_burned) in repaid {
        let event_sequence = ctx.accounts.margin_account.next_event_sequence()?;
        emit_cpi!(DebtRepaid {
            margin_account: margin_key,
            reserve,
            payer: liquidator_key,
            assets,
            debt_shares_burned,
            remaining_debt_shares: 0,
            event_sequence,
            timestamp: clock.unix_timestamp,
        });
    }
    let event_sequence = ctx.accounts.margin_account.next_event_sequence()?;
    emit_cpi!(Liquidated {
        margin_account: margin_key,
        liquidator: liquidator_key,
        collateral_value: health.collateral_value,
        debt_value: health.debt_value,
        health_factor_wad: health.health_factor_wad,
        tokens_seized,
        debts_repaid,
        event_sequence,
        timestamp: clock.unix_timestamp,
    });
    Ok(())
}

/// The mint, token program and the liquidator's associated token account for `asset`, among the settlement accounts:
/// where a seized token goes, and where a debt is repaid from. Only the liquidator's own account is accepted.
fn liquidator_accounts<'a, 'info>(
    settlement: &'a [AccountInfo<'info>],
    liquidator: &Pubkey,
    asset: &AssetConfig,
) -> Result<(&'a AccountInfo<'info>, &'a AccountInfo<'info>, &'a AccountInfo<'info>)> {
    let need =
        |key: &Pubkey| find_account(settlement, key).ok_or_else(|| error!(VannaError::MissingLiquidationAccount));
    let own = get_associated_token_address_with_program_id(liquidator, &asset.mint, &asset.token_program);
    Ok((need(&asset.mint)?, need(&asset.token_program)?, need(&own)?))
}
