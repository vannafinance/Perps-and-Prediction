//! The keeper's gamma vault instructions: writing and buying back calls on the options venue, topping up their
//! collateral, and the long perp on Phoenix that hedges them.
//!
//! The keeper (a bot) runs the strategy: each week it writes calls about 0.33 delta out of the money and holds about
//! one perp long per three calls. Its key is held to the vault's caps on chain, so a stolen key can only trade within
//! them:
//! - a call is written only on the vault's asset, out of the money by `min_strike_bps` to `max_strike_bps`, expiring
//!   within `max_expiry_secs`, for at least `min_premium_bps` of spot, with `call_collateral_bps` of spot behind it, up
//!   to `max_calls` in all, in at most `MAX_GAMMA_SERIES` series, and never out of the idle USDC the withdrawal queue
//!   is owed or the `min_idle_bps` kept for instant withdrawals;
//! - a call is bought back for at most `option_band_bps` above the venue's fresh mark, and never for more than the
//!   collateral behind it, the most the venue could take for it (`BeyondCollateral`); nor is collateral added to calls
//!   already in the money by more than everything behind them;
//! - the perp stays long, never more than the calls written, trades within `keeper_band_bps` of Phoenix's mark and
//!   grows by at most `max_rebalance_usd` a day, keeping `margin_bps` of margin.
//!
//! What lowers risk is never held back by the pause: buying back, topping up collateral, shrinking the perp and
//! cancelling orders.
use super::gamma_core::*;
use crate::math::mul_div;
use crate::options::*;
use crate::phoenix::*;
use crate::state::*;
use crate::token::token_amount;
use anchor_lang::prelude::*;
use anchor_spl::token::Token;
use vanna_options::state::{per_contract, pro_rata, Position, Series};

// ---------------------------------------------------------------- writing calls

#[derive(Accounts)]
pub struct GammaWriteCalls<'info> {
    pub keeper: Signer<'info>,
    pub core: GammaCore<'info>,
    /// CHECK: the series to write, read in the handler.
    pub series: UncheckedAccount<'info>,
    /// CHECK: the venue's escrow, checked by the venue.
    #[account(mut)]
    pub escrow: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
}

/// Writes `amount` calls of `series` (contracts, 6 dp) for at least `min_usdc` of premium, escrowing `collateral` USDC
/// behind them: an order the venue's operator fills once its hedge is done (`ttl_secs`: 0 for the venue's default
/// life). The vault is valued first, so a write needs every call's mark fresh.
#[allow(clippy::too_many_arguments)]
pub fn gamma_write_calls<'info>(
    ctx: Context<'info, GammaWriteCalls<'info>>,
    gti: u8,
    atb: u8,
    amount: u64,
    min_usdc: u64,
    collateral: u64,
    ttl_secs: u32,
) -> Result<()> {
    let a = &ctx.accounts;
    let core = &a.core;
    let vault = &core.gamma_vault;
    let params = vault.params;
    core.config.require_keeper(a.keeper.key)?;
    core.config.require_live()?;
    require!(amount > 0, VaultError::ZeroAmount);
    let series: Box<Series> = read_options(&a.series)?;
    let now = Clock::get()?.unix_timestamp;
    require!(
        series.is_call
            && series.underlying == vault.underlying
            && !series.settled
            && series.expiry <= now.saturating_add(i64::from(params.max_expiry_secs)),
        VaultError::SeriesNotAllowed
    );

    let token_program = a.token_program.to_account_info();
    let system_program = a.system_program.to_account_info();
    let trader = core.trader(ctx.remaining_accounts, gti, atb, &token_program, &system_program, &[])?;
    let mut series_accounts = after_index(ctx.remaining_accounts, gti, atb).to_vec();
    series_accounts.push(a.series.to_account_info());
    let nav = core.nav(&trader, &series_accounts, now, true)?;
    let spot = nav.spot;
    require!(
        series.strike >= spot.saturating_add(bps_of(spot, params.min_strike_bps))
            && series.strike <= spot.saturating_add(bps_of(spot, params.max_strike_bps)),
        VaultError::SeriesNotAllowed
    );
    let calls = nav.options.written.saturating_add(nav.options.writing).saturating_add(amount);
    require!(calls <= params.max_calls, VaultError::TooManyCalls);
    require!(nav.options.room_for(&a.series.key()), VaultError::TooManySeries);
    require!(collateral >= per_contract(bps_of(spot, params.call_collateral_bps), amount)?, VaultError::CollateralTooLow);
    require!(min_usdc >= per_contract(bps_of(spot, params.min_premium_bps), amount)?, VaultError::PremiumTooLow);
    // The queue's cash and the idle reserve stay.
    let reserve = nav.queue_reserve(vault.queued_shares)?
        + mul_div(nav.exit, u128::from(params.min_idle_bps), BPS_SCALE, true)?;
    require!(u128::from(nav.idle) >= u128::from(collateral) + reserve, VaultError::NotEnoughIdle);

    let vault_key = vault.key();
    let seeds = vault.authority_seeds(&vault_key);
    let usdc = OptionsUsdc {
        margin_usdc: &core.vault_usdc,
        escrow: &a.escrow,
        usdc_mint: &core.usdc_mint,
        token_program: &token_program,
    };
    core.options_cpi().submit_short(
        &a.series,
        &usdc,
        &core.options.price_update,
        amount,
        min_usdc,
        collateral,
        ttl_secs,
        &[&seeds],
    )?;
    emit!(CallsWritten { gamma_vault: vault_key, series: a.series.key(), amount, min_usdc, collateral, spot });
    Ok(())
}

// ---------------------------------------------------------------- buying back, collateral, cancelling

/// What the keeper's option calls other than a write name: the vault's USDC and position, the venue, one series and
/// the venue's escrow.
#[derive(Accounts)]
pub struct GammaOptions<'info> {
    pub keeper: Signer<'info>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    #[account(seeds = [GAMMA_VAULT_SEED, gamma_vault.asset_mint.as_ref()], bump = gamma_vault.bump)]
    pub gamma_vault: Box<Account<'info, GammaVault>>,
    /// CHECK: the vault's authority, which owns the position.
    #[account(address = gamma_vault.authority)]
    pub authority: UncheckedAccount<'info>,
    /// CHECK: the authority's USDC account.
    #[account(mut, address = gamma_vault.usdc_account)]
    pub vault_usdc: UncheckedAccount<'info>,
    /// CHECK: USDC.
    #[account(address = config.usdc_mint)]
    pub usdc_mint: UncheckedAccount<'info>,
    /// CHECK: the vault's position on the venue.
    #[account(mut, address = gamma_vault.options_position)]
    pub options_position: UncheckedAccount<'info>,
    pub options: OptionsVenue<'info>,
    /// CHECK: a series the position holds a leg of; the venue checks it.
    pub series: UncheckedAccount<'info>,
    /// CHECK: the venue's escrow, checked by the venue.
    #[account(mut)]
    pub escrow: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
}

impl<'info> GammaOptions<'info> {
    fn cpi(&self) -> OptionsCpi<'_, 'info> {
        OptionsCpi {
            program: &self.options.options_program,
            venue: &self.options.venue,
            position: &self.options_position,
            authority: &self.authority,
        }
    }

    fn usdc(&self) -> OptionsUsdc<'_, 'info> {
        OptionsUsdc {
            margin_usdc: &self.vault_usdc,
            escrow: &self.escrow,
            usdc_mint: &self.usdc_mint,
            token_program: self.token_program.as_ref(),
        }
    }
}

/// Buys `amount` calls of `series` back for at most `max_usdc`: no more than `option_band_bps` above the venue's
/// fresh mark (at least intrinsic, at most what the venue lets a contract be worth) plus the venue's spread, and no
/// more than the collateral the order sets aside for them (the leg's, pro rata), so it is paid from that alone. The
/// venue never takes more than that collateral for these calls, at settlement or in a liquidation: paying more would
/// only pay its shortfall.
pub fn gamma_cover_calls(ctx: Context<GammaOptions>, amount: u64, max_usdc: u64, ttl_secs: u32) -> Result<()> {
    let a = &ctx.accounts;
    let vault = &a.gamma_vault;
    a.config.require_keeper(a.keeper.key)?;
    require!(amount > 0, VaultError::ZeroAmount);
    let venue = read_venue(&a.options.venue)?;
    let series: Box<Series> = read_options(&a.series)?;
    require!(series.underlying == vault.underlying, VaultError::SeriesNotAllowed);
    let now = Clock::get()?.unix_timestamp;
    let spot = spot(&venue, vault.underlying, &a.options.price_update, now)?;
    let limits = &venue.limits;
    let mark = series.fresh_mark(spot, now, limits).ok_or(VaultError::OptionMarkStale)?;
    let fair = mark.max(series.intrinsic(spot));
    let per = fair.saturating_add(bps_of(fair, vault.params.option_band_bps)).min(series.value_cap(spot, limits));
    let limit = per_contract(per, amount)?.saturating_add(limits.spread(amount)?);
    require!(max_usdc <= limit, VaultError::PriceOutOfBand);
    // The venue refuses a buy-back of a leg the position does not hold, or of more than it holds free.
    let position: Box<Position> = read_options(&a.options_position)?;
    if let Some(leg) = short_leg(&position, a.series.key) {
        if amount <= leg.free() {
            require!(max_usdc <= pro_rata(leg.collateral, amount, leg.free())?, VaultError::BeyondCollateral);
        }
    }

    let vault_key = vault.key();
    let seeds = vault.authority_seeds(&vault_key);
    a.cpi().submit_cover(&a.series, &a.usdc(), amount, max_usdc, ttl_secs, &[&seeds])?;
    emit!(CallsCovered { gamma_vault: vault_key, series: a.series.key(), amount, max_usdc });
    Ok(())
}

/// Adds `amount` of idle USDC to the collateral behind the vault's calls of `series`, so a rally does not take them
/// under the venue's maintenance line (where anyone may buy them back at the venue's penalty price). The USDC stays
/// the vault's: it comes back when the calls settle or are bought back. Not to calls already in the money (at the
/// venue's spot) by at least everything behind them: the venue would take all of it.
pub fn gamma_add_call_collateral(ctx: Context<GammaOptions>, amount: u64) -> Result<()> {
    let a = &ctx.accounts;
    a.config.require_keeper(a.keeper.key)?;
    require!(amount > 0, VaultError::ZeroAmount);
    require!(amount <= token_amount(&a.vault_usdc)?, VaultError::NotEnoughIdle);
    let position: Box<Position> = read_options(&a.options_position)?;
    // The venue refuses a leg the position does not hold.
    if let Some(leg) = short_leg(&position, a.series.key) {
        let venue = read_venue(&a.options.venue)?;
        let series: Box<Series> = read_options(&a.series)?;
        require!(series.underlying == a.gamma_vault.underlying, VaultError::SeriesNotAllowed);
        let spot = spot(&venue, a.gamma_vault.underlying, &a.options.price_update, Clock::get()?.unix_timestamp)?;
        let owed = per_contract(series.intrinsic(spot), leg.amount)?;
        require!(owed < backing(&position, leg)?, VaultError::BeyondCollateral);
    }
    let vault_key = a.gamma_vault.key();
    let seeds = a.gamma_vault.authority_seeds(&vault_key);
    a.cpi().add_collateral(&a.series, &a.usdc(), amount, &[&seeds])?;
    emit!(CallCollateralAdded { gamma_vault: vault_key, series: a.series.key(), amount });
    Ok(())
}

#[derive(Accounts)]
pub struct GammaCancelOrder<'info> {
    pub keeper: Signer<'info>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    #[account(seeds = [GAMMA_VAULT_SEED, gamma_vault.asset_mint.as_ref()], bump = gamma_vault.bump)]
    pub gamma_vault: Box<Account<'info, GammaVault>>,
    /// CHECK: the vault's authority.
    #[account(address = gamma_vault.authority)]
    pub authority: UncheckedAccount<'info>,
    /// CHECK: Vanna's options program.
    #[account(address = OPTIONS_PROGRAM_ID)]
    pub options_program: UncheckedAccount<'info>,
    /// CHECK: the vault's position on the venue.
    #[account(mut, address = gamma_vault.options_position)]
    pub options_position: UncheckedAccount<'info>,
}

/// Asks the venue to cancel one of the vault's resting orders; its operator refunds the escrow on its next pass (and
/// once the order expires anyone may cancel it on the venue directly).
pub fn gamma_cancel_order(ctx: Context<GammaCancelOrder>, intent_id: u64) -> Result<()> {
    let a = &ctx.accounts;
    a.config.require_keeper(a.keeper.key)?;
    let vault_key = a.gamma_vault.key();
    let seeds = a.gamma_vault.authority_seeds(&vault_key);
    request_cancel(&a.authority.to_account_info(), &a.options_position.to_account_info(), intent_id, &[&seeds])
}

// ---------------------------------------------------------------- the perp

#[derive(Accounts)]
pub struct GammaPerp<'info> {
    pub keeper: Signer<'info>,
    pub core: GammaCore<'info>,
    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
}

/// Buys (`buy`) or sells `lots` base lots of the perp with a market order within `keeper_band_bps` of Phoenix's mark.
/// The long may never turn short. Growing it is held to the calls written (in base lots), the daily bucket and the
/// margin floor, and stops for the pause; shrinking it never is.
pub fn gamma_hedge<'info>(ctx: Context<'info, GammaPerp<'info>>, gti: u8, atb: u8, buy: bool, lots: u64) -> Result<()> {
    let a = &ctx.accounts;
    let core = &a.core;
    let vault = &core.gamma_vault;
    core.config.require_keeper(a.keeper.key)?;
    require!(lots > 0, VaultError::ZeroAmount);
    if buy {
        core.config.require_live()?;
    }
    let token_program = a.token_program.to_account_info();
    let system_program = a.system_program.to_account_info();
    let trader = core.trader(ctx.remaining_accounts, gti, atb, &token_program, &system_program, &[])?;
    let before = core.perp(&trader)?;
    let position = core.position()?;
    let written = written_calls(&position, vault.underlying, after_index(ctx.remaining_accounts, gti, atb))?;
    let call_lots = contracts_to_lots(written, vault.base_lot_decimals)?;
    let vault_key = vault.key();
    let seeds = vault.authority_seeds(&vault_key);
    let limit = limit_ticks(before.mark_ticks, vault.params.keeper_band_bps, !buy)?;
    trader.market_order(!buy, lots, limit, &[&seeds])?;
    let after = core.perp(&trader)?;
    require!(after.position_lots >= 0, VaultError::PerpOutOfRange);
    if buy {
        require!(after.position_lots as u64 <= call_lots, VaultError::PerpOutOfRange);
        require!(
            margin_ok(
                (before.margin.effective, core.perp_notional(&before)?),
                (after.margin.effective, core.perp_notional(&after)?),
                vault.params.margin_bps,
                false,
            ),
            VaultError::MarginTooThin
        );
    }
    let volume = core.market().notional(lots, before.mark_ticks)?;
    let now = Clock::get()?.unix_timestamp;
    let traded = if buy { lots as i64 } else { -(lots as i64) };
    emit!(PerpHedged { gamma_vault: vault_key, lots: traded, position_lots: after.position_lots, call_lots });
    ctx.accounts.core.use_bucket(now, volume, buy)
}

/// Moves `amount` USDC between idle cash and Phoenix, where it backs the perp. Into Phoenix it may not take the idle
/// USDC the withdrawal queue is owed, nor the `min_idle_bps` kept for instant withdrawals (the vault is valued first);
/// out of Phoenix it may not take the perp's margin under `margin_bps`.
pub fn gamma_move_margin<'info>(
    ctx: Context<'info, GammaPerp<'info>>,
    gti: u8,
    atb: u8,
    into_phoenix: bool,
    amount: u64,
) -> Result<()> {
    let a = &ctx.accounts;
    let core = &a.core;
    let vault = &core.gamma_vault;
    core.config.require_keeper(a.keeper.key)?;
    require!(amount > 0, VaultError::ZeroAmount);
    let token_program = a.token_program.to_account_info();
    let system_program = a.system_program.to_account_info();
    let trader = core.trader(ctx.remaining_accounts, gti, atb, &token_program, &system_program, &[])?;
    let vault_key = vault.key();
    let seeds = vault.authority_seeds(&vault_key);
    let signer: &[&[&[u8]]] = &[&seeds];
    if into_phoenix {
        let now = Clock::get()?.unix_timestamp;
        let nav = core.nav(&trader, after_index(ctx.remaining_accounts, gti, atb), now, false)?;
        // The queue's cash and the idle reserve stay, as for a write.
        let reserve = nav.queue_reserve(vault.queued_shares)?
            + mul_div(nav.exit, u128::from(vault.params.min_idle_bps), BPS_SCALE, true)?;
        require!(u128::from(nav.idle) >= u128::from(amount) + reserve, VaultError::NotEnoughIdle);
        trader.deposit_usdc(&core.ember(), amount, signer)?;
    } else {
        let before = core.perp(&trader)?;
        trader.withdraw_usdc(&core.ember(), amount, signer)?;
        let after = core.perp(&trader)?;
        require!(
            margin_ok(
                (before.margin.effective, core.perp_notional(&before)?),
                (after.margin.effective, core.perp_notional(&after)?),
                vault.params.margin_bps,
                false,
            ),
            VaultError::MarginTooThin
        );
    }
    emit!(PhoenixMarginMoved { gamma_vault: vault_key, into_phoenix, amount });
    Ok(())
}
