//! Reinvesting funding and keeping margin.
//!
//! Phoenix pays funding in USDC, into the vault's Phoenix collateral. The NAV counts it at
//! once, but it only compounds once it is turned into more of the asset with a bigger short
//! on top. The keeper does that swap with the vault at Phoenix's mark price: it hands the
//! vault the asset and takes the same value in USDC out of Phoenix, and the vault grows its
//! short to match. The reverse swap tops up the USDC margin of a spot vault after the asset
//! rose (its short lost USDC while its tokens gained), or pays down the USDC the SOL vault
//! owes after realized losses.
//!
//! Phoenix never lets native SOL back a USDC withdrawal, so USDC leaves the SOL vault only
//! from collateral above its short's initial margin. The keeper keeps such a USDC buffer in
//! the SOL vault (with the reverse swap) before it reinvests funding there.
//!
//! The keeper is the vault's counterparty here, so its key is limited:
//! - its swap and the vault's own hedge of that swap both trade within the keeper's band
//!   (`keeper_band_bps`, tighter than users' `slippage_bps`);
//! - the swaps' volume is metered by a bucket of `max_rebalance_usd` that refills at
//!   `max_rebalance_usd` a day: never more than that at once.
//!
//! A stolen keeper key can so cost the vault about twice the band (swap and hedge) plus fees on
//! that volume. With no asset and no USDC, `rebalance` only re-hedges: after a donation, or
//! after Phoenix liquidated or deleveraged part of the short, which withdrawals leave to the
//! keeper. A re-hedge reduces risk, so neither the pause nor a full bucket stops it.

use super::vault::*;
use crate::math::*;
use crate::phoenix::*;
use crate::state::*;
use crate::token::*;
use anchor_lang::prelude::*;
use anchor_spl::token::{Token, TokenAccount};

#[derive(Accounts)]
pub struct Rebalance<'info> {
    #[account(mut)]
    pub keeper: Signer<'info>,
    pub core: VaultCore<'info>,
    /// The keeper's asset tokens (spot vaults); the SOL vault swaps lamports with `keeper`.
    #[account(mut, token::mint = core.basis_vault.asset_mint, token::authority = keeper)]
    pub keeper_asset: Option<Box<Account<'info, TokenAccount>>>,
    #[account(mut, token::mint = core.usdc_mint, token::authority = keeper)]
    pub keeper_usdc: Box<Account<'info, TokenAccount>>,
    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
}

/// Swaps `asset_amount` of the asset for `usdc_amount` USDC with the keeper, within
/// `keeper_band_bps` of the mark price, then trades the short to match the asset held.
/// `buy_asset` reinvests USDC into the asset; it may not take the vault's margin below
/// `margin_bps` or the vault past its caps. Both amounts zero: re-hedge only.
pub fn rebalance<'info>(
    ctx: Context<'info, Rebalance<'info>>,
    gti: u8,
    atb: u8,
    buy_asset: bool,
    asset_amount: u64,
    usdc_amount: u64,
) -> Result<()> {
    let a = &ctx.accounts;
    let core = &a.core;
    let vault = &core.basis_vault;
    core.config.require_keeper(a.keeper.key)?;
    let swaps = asset_amount > 0 || usdc_amount > 0;
    require!(!swaps || (asset_amount > 0 && usdc_amount > 0), VaultError::ZeroAmount);
    // Pausing stops trades with the keeper, never a re-hedge (B-13).
    if swaps {
        core.config.require_live()?;
    }

    let vault_key = vault.key();
    let seeds = vault.authority_seeds(&vault_key);
    let signer: &[&[&[u8]]] = &[&seeds];
    let token_program = a.token_program.to_account_info();
    let system_program = a.system_program.to_account_info();
    let keeper = a.keeper.to_account_info();
    let authority = core.authority.to_account_info();
    let keeper_usdc = a.keeper_usdc.to_account_info();
    let trader = core.trader(ctx.remaining_accounts, gti, atb, &token_program, &system_program, &[&keeper])?;
    let market = core.market()?;

    let before = core.snapshot(&trader, &market, true)?;
    let nav_before = before.nav(&market)?;
    let notional_before = before.notional(&market)?;

    let now = Clock::get()?.unix_timestamp;
    let fair = before.price.usd_value(asset_amount as u128, market.decimals, false)?;
    let band = vault.keeper_band_bps as u128;
    let usdc = usdc_amount as u128 * BPS_SCALE;
    if !swaps {
        // Re-hedge only.
    } else if buy_asset {
        require!(usdc <= fair * (BPS_SCALE + band), VaultError::PriceOutOfBand);
        match &core.vault_asset {
            None => trader.deposit_native_sol(&keeper, &keeper, asset_amount, &[])?,
            Some(vault_asset) => {
                let source = a.keeper_asset.as_ref().ok_or(VaultError::InvalidTokenAccount)?;
                core.transfer_asset(source.as_ref().as_ref(), vault_asset, &keeper, asset_amount, &[])?;
            }
        }
        trader.withdraw_usdc(&core.ember(), usdc_amount, signer)?;
        transfer(&core.vault_usdc, &keeper_usdc, &authority, usdc_amount, signer)?;
    } else {
        require!(usdc >= fair * (BPS_SCALE - band), VaultError::PriceOutOfBand);
        transfer(&keeper_usdc, &core.vault_usdc, &keeper, usdc_amount, &[])?;
        trader.deposit_usdc(&core.ember(), usdc_amount, signer)?;
        match &core.vault_asset {
            None => trader.withdraw_native_sol(&keeper, asset_amount, signer)?,
            Some(vault_asset) => {
                let receiver = a.keeper_asset.as_ref().ok_or(VaultError::InvalidTokenAccount)?;
                core.transfer_asset(vault_asset, receiver.as_ref().as_ref(), &authority, asset_amount, signer)?;
            }
        }
    }

    // The vault pays for this hedge, so it trades within the keeper's band (B-05). A swap
    // re-hedges no more than the asset it moved, so an imbalance the vault already had never
    // blocks it or grows its hedge; a re-hedge alone trades all of it.
    let units_after = core.asset_units()?;
    let max_lots = match swaps {
        true => market.hedge_lots(units_after)?.abs_diff(market.hedge_lots(before.asset_units)?),
        false => u64::MAX,
    };
    core.hedge(&trader, &market, &before, units_after, max_lots, vault.keeper_band_bps, signer)?;
    let after = core.snapshot(&trader, &market, true)?;
    let nav_after = after.nav(&market)?;
    // Volume through the bucket: a swap's value (its hedge is the same size), or a re-hedge's
    // notional (B-05). The bucket refills at `max_rebalance_usd` a day and never holds more,
    // so no two calls a second apart can each use a full day's worth (B-12). A re-hedge alone
    // is counted but never refused (B-13).
    let volume = match swaps {
        true => fair,
        false => market.notional((after.position_lots - before.position_lots).unsigned_abs(), before.mark_ticks)?,
    };
    let cap = vault.max_rebalance_usd as u128;
    let elapsed = now.saturating_sub(vault.rebalance_window_start).max(0) as u128;
    let refilled = mul_div(cap, elapsed, REBALANCE_WINDOW_SECONDS as u128, false)?;
    let used = (vault.rebalance_window_usd as u128).saturating_sub(refilled) + volume;
    require!(!swaps || used <= cap, VaultError::RebalanceLimitReached);
    if swaps && buy_asset {
        let notional_after = after.notional(&market)?;
        core.check_caps(&market, &before, &after)?;
        require!(
            margin_ok(
                (before.margin.effective, notional_before),
                (after.margin.effective, notional_after),
                vault.margin_bps,
                false,
            ),
            VaultError::MarginTooThin
        );
    }

    emit!(Rebalanced {
        basis_vault: vault_key,
        buy_asset,
        asset_amount,
        usdc_amount,
        nav_before_usd: to_u64(nav_before)?,
        nav_after_usd: to_u64(nav_after)?,
        position_lots: after.position_lots,
    });
    let vault = &mut ctx.accounts.core.basis_vault;
    vault.rebalance_window_start = now;
    vault.rebalance_window_usd = to_u64(used.min(u64::MAX as u128))?;
    Ok(())
}
