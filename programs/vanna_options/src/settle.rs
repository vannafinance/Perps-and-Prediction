use crate::state::*;
use crate::{transfer, OptionsError};
use anchor_lang::prelude::*;
use anchor_spl::token_interface::{Mint, TokenAccount, TokenInterface};

#[derive(Accounts)]
pub struct SettleSeries<'info> {
    pub caller: Signer<'info>,
    #[account(mut, seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut)]
    pub series: Box<Account<'info, Series>>,
    /// CHECK: a Pyth price update for the series' underlying, checked in the handler.
    pub price_update: UncheckedAccount<'info>,
}

pub fn settle_series(mut ctx: Context<SettleSeries>, price: u64) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let a = &mut ctx.accounts;
    let limits = a.config.limits;
    let series = &mut a.series;
    require!(!series.settled, OptionsError::AlreadySettled);
    require!(now >= series.expiry, OptionsError::NotExpired);
    let underlying = a.config.known_underlying(series.underlying)?;
    let pyth = read_pyth(&a.price_update, underlying)?;
    require!(pyth.confidence_ok, OptionsError::PythConfidenceTooWide);
    // Normally the price is the first Pyth update after expiry. If that update never came, or was too wide to
    // use, the admin may settle a week later from any usable update in the day after expiry, so a series can
    // never lock its escrow for good.
    let late = a.caller.key() == a.config.admin && now >= series.expiry.saturating_add(ADMIN_SETTLEMENT_DELAY_SECS);
    let window = match late {
        true => ADMIN_SETTLEMENT_WINDOW_SECS,
        false => i64::from(limits.settlement_window_secs),
    };
    let window_end = series.expiry.saturating_add(window);
    require!(pyth.publish_time >= series.expiry && pyth.publish_time <= window_end, OptionsError::SettlementPriceOutsideWindow);
    require!(late || pyth.prev_publish_time < series.expiry, OptionsError::NotFirstPriceAfterExpiry);
    let fallback_open = now >= series.expiry.saturating_add(i64::from(limits.settlement_fallback_secs));
    let by_operator = a.caller.key() == a.config.operator;
    let settlement_price = match by_operator && !late {
        true => {
            let gap = u128::from(price.abs_diff(pyth.usdc)) * u128::from(BASIS_POINTS);
            require!(price > 0 && gap <= u128::from(pyth.usdc) * u128::from(limits.settlement_band_bps), OptionsError::SettlementPriceOutsideBand);
            price
        }
        false => {
            require!(fallback_open || late, OptionsError::FallbackNotOpen);
            pyth.usdc
        }
    };
    series.settled = true;
    series.settlement_price = settlement_price;
    series.trading = false;
    let open = &mut a.config.unsettled_series[usize::from(series.underlying)];
    *open = open.saturating_sub(1);
    emit!(SeriesSettled { series: series.key(), price: settlement_price, pyth_price: pyth.usdc, fallback: !by_operator });
    Ok(())
}

#[derive(Accounts)]
pub struct SettlePosition<'info> {
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut)]
    pub series: Box<Account<'info, Series>>,
    #[account(mut, seeds = [POSITION_SEED, position.margin.as_ref()], bump = position.bump)]
    pub position: Box<Account<'info, Position>>,
    #[account(mut)]
    pub margin_usdc: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, address = config.escrow)]
    pub escrow: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, address = config.buffer)]
    pub buffer: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(address = config.usdc_mint)]
    pub usdc_mint: Box<InterfaceAccount<'info, Mint>>,
    pub token_program: Interface<'info, TokenInterface>,
}

pub fn settle_position(mut ctx: Context<SettlePosition>) -> Result<()> {
    let a = &mut ctx.accounts;
    a.config.require_margin_usdc(&a.margin_usdc.to_account_info(), &a.position.margin, &a.token_program.key())?;
    require!(a.series.settled, OptionsError::NotSettled);
    let series_key = a.series.key();
    let leg = a.position.leg_slot(&series_key).ok_or(OptionsError::NoSuchLeg)?;
    require!(a.position.legs[leg].closing == 0, OptionsError::CloseIntentPending);
    let held = a.position.legs[leg];
    let payout = a.series.payout(held.amount)?;
    a.position.legs[leg] = Leg::default();
    let seeds: &[&[&[u8]]] = &[&[CONFIG_SEED, &[a.config.bump]]];
    let authority = a.config.to_account_info();
    let shortfall = match held.side {
        Side::Long => {
            a.series.remove_open(held.amount)?;
            if payout > 0 {
                require!(a.buffer.amount >= payout, OptionsError::BufferInsufficient);
                transfer(&a.token_program, &a.buffer, &a.usdc_mint, &a.margin_usdc, authority, Some(seeds), payout)?;
            }
            0
        }
        Side::Short => {
            a.series.remove_short(held.amount)?;
            let owed = payout.min(held.collateral);
            if owed > 0 {
                transfer(&a.token_program, &a.escrow, &a.usdc_mint, &a.buffer, authority.clone(), Some(seeds), owed)?;
            }
            let released = held.collateral - owed;
            if released > 0 {
                transfer(&a.token_program, &a.escrow, &a.usdc_mint, &a.margin_usdc, authority, Some(seeds), released)?;
            }
            payout - owed
        }
    };
    emit!(PositionSettled { margin: a.position.margin, series: series_key, side: held.side, amount: held.amount, payout, shortfall });
    Ok(())
}

#[event]
pub struct SeriesSettled {
    pub series: Pubkey,
    pub price: u64,
    pub pyth_price: u64,
    pub fallback: bool,
}

#[event]
pub struct PositionSettled {
    pub margin: Pubkey,
    pub series: Pubkey,
    pub side: Side,
    pub amount: u64,
    pub payout: u64,
    pub shortfall: u64,
}
