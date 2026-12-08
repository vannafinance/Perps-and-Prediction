use crate::state::*;
use crate::{transfer, OptionsError};
use anchor_lang::prelude::*;
use anchor_spl::token_interface::{Mint, TokenAccount, TokenInterface};

#[derive(Accounts)]
pub struct OpenPosition<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    /// CHECK: the position's owner: any wallet, or a protocol's PDA (a Vanna margin account). Every call that
    /// moves the owner's funds needs its signature.
    pub margin: UncheckedAccount<'info>,
    #[account(init, payer = payer, space = 8 + Position::INIT_SPACE, seeds = [POSITION_SEED, margin.key().as_ref()], bump)]
    pub position: Box<Account<'info, Position>>,
    pub system_program: Program<'info, System>,
}

pub fn open_position(ctx: Context<OpenPosition>) -> Result<()> {
    let position = &mut ctx.accounts.position;
    position.margin = ctx.accounts.margin.key();
    position.next_intent_id = 0;
    position.legs = [Leg::default(); MAX_LEGS];
    position.intents = [Intent::default(); MAX_INTENTS];
    position.bump = ctx.bumps.position;
    emit!(PositionOpened { margin: position.margin });
    Ok(())
}

#[derive(Accounts)]
pub struct SubmitOpen<'info> {
    pub margin: Signer<'info>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    pub series: Box<Account<'info, Series>>,
    #[account(mut, seeds = [POSITION_SEED, margin.key().as_ref()], bump = position.bump)]
    pub position: Box<Account<'info, Position>>,
    #[account(mut, token::mint = usdc_mint, token::authority = margin, token::token_program = token_program)]
    pub margin_usdc: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, address = config.escrow)]
    pub escrow: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(address = config.usdc_mint)]
    pub usdc_mint: Box<InterfaceAccount<'info, Mint>>,
    pub token_program: Interface<'info, TokenInterface>,
}

pub fn submit_open(ctx: Context<SubmitOpen>, amount: u64, max_usdc: u64, ttl_secs: u32) -> Result<()> {
    let a = &ctx.accounts;
    a.config.require_margin_usdc(&a.margin_usdc.to_account_info(), &a.margin.key(), &a.token_program.key())?;
    let limits = a.config.limits;
    let now = Clock::get()?.unix_timestamp;
    require!(!limits.open_paused, OptionsError::OpensPaused);
    require!(amount > 0 && max_usdc > 0, OptionsError::ZeroAmount);
    require!(max_usdc <= limits.max_intent_usdc, OptionsError::IntentTooLarge);
    a.series.open_for_trading(now, limits.cutoff_secs)?;
    let expires_at = intent_expiry(now, ttl_secs, &limits, a.series.expiry.saturating_sub(i64::from(limits.cutoff_secs)))?;
    require!(a.series.open_amount.checked_add(amount).is_some_and(|total| total <= a.series.max_open_amount), OptionsError::SeriesFull);
    let slot = a.position.free_intent_slot()?;
    a.position.reserve_leg_for(&a.series.key(), Side::Long)?;
    transfer(&a.token_program, &a.margin_usdc, &a.usdc_mint, &a.escrow, a.margin.to_account_info(), None, max_usdc)?;

    let series = a.series.key();
    let margin = a.margin.key();
    let position = &mut ctx.accounts.position;
    let id = position.next_id()?;
    position.intents[slot] = Intent { id, kind: IntentKind::Open, series, amount, limit: max_usdc, escrowed: max_usdc, created_at: now, reserved: 0, expires_at, cancel_requested: false };
    emit!(IntentSubmitted { margin, id, kind: IntentKind::Open, series, amount, limit: max_usdc, expires_at });
    Ok(())
}

#[derive(Accounts)]
pub struct SubmitClose<'info> {
    pub margin: Signer<'info>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    pub series: Box<Account<'info, Series>>,
    #[account(mut, seeds = [POSITION_SEED, margin.key().as_ref()], bump = position.bump)]
    pub position: Box<Account<'info, Position>>,
}

pub fn submit_close(ctx: Context<SubmitClose>, amount: u64, min_usdc: u64, ttl_secs: u32) -> Result<()> {
    let a = &ctx.accounts;
    let limits = a.config.limits;
    let now = Clock::get()?.unix_timestamp;
    require!(!limits.close_paused, OptionsError::ClosesPaused);
    require!(amount > 0, OptionsError::ZeroAmount);
    require!(now < a.series.expiry.saturating_sub(i64::from(limits.cutoff_secs)), OptionsError::SeriesExpiring);
    let expires_at = intent_expiry(now, ttl_secs, &limits, a.series.expiry)?;
    let series = a.series.key();
    let margin = a.margin.key();
    let position = &mut ctx.accounts.position;
    let leg = position.leg_slot(&series).ok_or(OptionsError::NoSuchLeg)?;
    require!(position.legs[leg].side == Side::Long, OptionsError::WrongSide);
    let free = position.legs[leg].amount.saturating_sub(position.legs[leg].closing);
    require!(amount <= free, OptionsError::NotEnoughToClose);
    let slot = position.free_intent_slot()?;
    position.legs[leg].closing += amount;
    let id = position.next_id()?;
    position.intents[slot] = Intent { id, kind: IntentKind::Close, series, amount, limit: min_usdc, escrowed: 0, created_at: now, reserved: 0, expires_at, cancel_requested: false };
    emit!(IntentSubmitted { margin, id, kind: IntentKind::Close, series, amount, limit: min_usdc, expires_at });
    Ok(())
}

#[derive(Accounts)]
pub struct SubmitShort<'info> {
    pub margin: Signer<'info>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    pub series: Box<Account<'info, Series>>,
    #[account(mut, seeds = [POSITION_SEED, margin.key().as_ref()], bump = position.bump)]
    pub position: Box<Account<'info, Position>>,
    #[account(mut, token::mint = usdc_mint, token::authority = margin, token::token_program = token_program)]
    pub margin_usdc: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, address = config.escrow)]
    pub escrow: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(address = config.usdc_mint)]
    pub usdc_mint: Box<InterfaceAccount<'info, Mint>>,
    pub token_program: Interface<'info, TokenInterface>,
    /// CHECK: the underlying's Pyth feed, checked in the handler.
    pub price_update: UncheckedAccount<'info>,
}

pub fn submit_short(ctx: Context<SubmitShort>, amount: u64, min_usdc: u64, collateral: u64, ttl_secs: u32) -> Result<()> {
    let a = &ctx.accounts;
    a.config.require_margin_usdc(&a.margin_usdc.to_account_info(), &a.margin.key(), &a.token_program.key())?;
    let limits = a.config.limits;
    let now = Clock::get()?.unix_timestamp;
    require!(!limits.open_paused, OptionsError::OpensPaused);
    require!(amount > 0 && collateral > 0, OptionsError::ZeroAmount);
    require!(collateral <= limits.max_intent_usdc, OptionsError::IntentTooLarge);
    a.series.open_for_trading(now, limits.cutoff_secs)?;
    let expires_at = intent_expiry(now, ttl_secs, &limits, a.series.expiry.saturating_sub(i64::from(limits.cutoff_secs)))?;
    require!(a.series.short_amount.checked_add(amount).is_some_and(|total| total <= a.series.max_open_amount), OptionsError::SeriesFull);
    let spot = live_spot(&a.price_update, a.config.underlying(a.series.underlying)?, now, &limits)?;
    let required = a.series.required_collateral(spot, now, &limits, limits.short_initial_bps, amount)?;
    require!(collateral >= required, OptionsError::ShortUnderCollateralized);
    let slot = a.position.free_intent_slot()?;
    a.position.reserve_leg_for(&a.series.key(), Side::Short)?;
    transfer(&a.token_program, &a.margin_usdc, &a.usdc_mint, &a.escrow, a.margin.to_account_info(), None, collateral)?;

    let series = a.series.key();
    let margin = a.margin.key();
    let position = &mut ctx.accounts.position;
    let id = position.next_id()?;
    position.intents[slot] = Intent { id, kind: IntentKind::OpenShort, series, amount, limit: min_usdc, escrowed: collateral, created_at: now, reserved: 0, expires_at, cancel_requested: false };
    emit!(IntentSubmitted { margin, id, kind: IntentKind::OpenShort, series, amount, limit: min_usdc, expires_at });
    Ok(())
}

#[derive(Accounts)]
pub struct SubmitCover<'info> {
    pub margin: Signer<'info>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    pub series: Box<Account<'info, Series>>,
    #[account(mut, seeds = [POSITION_SEED, margin.key().as_ref()], bump = position.bump)]
    pub position: Box<Account<'info, Position>>,
    #[account(mut, token::mint = usdc_mint, token::authority = margin, token::token_program = token_program)]
    pub margin_usdc: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, address = config.escrow)]
    pub escrow: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(address = config.usdc_mint)]
    pub usdc_mint: Box<InterfaceAccount<'info, Mint>>,
    pub token_program: Interface<'info, TokenInterface>,
}

/// Buying back a written leg is paid first from the collateral already backing it: only what `max_usdc`
/// asks beyond that share leaves the margin, so closing risk never needs fresh borrowing power.
pub fn submit_cover(ctx: Context<SubmitCover>, amount: u64, max_usdc: u64, ttl_secs: u32) -> Result<()> {
    let a = &ctx.accounts;
    a.config.require_margin_usdc(&a.margin_usdc.to_account_info(), &a.margin.key(), &a.token_program.key())?;
    let limits = a.config.limits;
    let now = Clock::get()?.unix_timestamp;
    require!(!limits.close_paused, OptionsError::ClosesPaused);
    require!(amount > 0 && max_usdc > 0, OptionsError::ZeroAmount);
    require!(max_usdc <= limits.max_intent_usdc, OptionsError::IntentTooLarge);
    require!(now < a.series.expiry.saturating_sub(i64::from(limits.cutoff_secs)), OptionsError::SeriesExpiring);
    let expires_at = intent_expiry(now, ttl_secs, &limits, a.series.expiry)?;
    let series = a.series.key();
    let leg = a.position.leg_slot(&series).ok_or(OptionsError::NoSuchLeg)?;
    let held = a.position.legs[leg];
    require!(held.side == Side::Short, OptionsError::WrongSide);
    require!(amount <= held.free(), OptionsError::NotEnoughToClose);
    let slot = a.position.free_intent_slot()?;
    let reserved = pro_rata(held.collateral, amount, held.free())?;
    let from_margin = max_usdc.saturating_sub(reserved);
    if from_margin > 0 {
        transfer(&a.token_program, &a.margin_usdc, &a.usdc_mint, &a.escrow, a.margin.to_account_info(), None, from_margin)?;
    }

    let margin = a.margin.key();
    let position = &mut ctx.accounts.position;
    position.legs[leg].closing += amount;
    position.legs[leg].collateral -= reserved;
    let id = position.next_id()?;
    position.intents[slot] = Intent { id, kind: IntentKind::CloseShort, series, amount, limit: max_usdc, escrowed: from_margin, created_at: now, reserved, expires_at, cancel_requested: false };
    emit!(IntentSubmitted { margin, id, kind: IntentKind::CloseShort, series, amount, limit: max_usdc, expires_at });
    Ok(())
}

pub fn add_collateral(ctx: Context<SubmitCover>, amount: u64) -> Result<()> {
    let a = &ctx.accounts;
    a.config.require_margin_usdc(&a.margin_usdc.to_account_info(), &a.margin.key(), &a.token_program.key())?;
    require!(amount > 0, OptionsError::ZeroAmount);
    let series = a.series.key();
    let leg = a.position.leg_slot(&series).ok_or(OptionsError::NoSuchLeg)?;
    require!(a.position.legs[leg].side == Side::Short, OptionsError::WrongSide);
    require!(a.position.legs[leg].free() > 0, OptionsError::CloseIntentPending);
    transfer(&a.token_program, &a.margin_usdc, &a.usdc_mint, &a.escrow, a.margin.to_account_info(), None, amount)?;
    let margin = a.margin.key();
    let held = &mut ctx.accounts.position.legs[leg];
    held.collateral = held.collateral.checked_add(amount).ok_or(OptionsError::MathOverflow)?;
    emit!(CollateralAdded { margin, series, amount, collateral: held.collateral });
    Ok(())
}

#[derive(Accounts)]
pub struct FillOpen<'info> {
    pub operator: Signer<'info>,
    #[account(mut, seeds = [CONFIG_SEED], bump = config.bump, has_one = operator @ OptionsError::NotOperator)]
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

pub fn fill_open(mut ctx: Context<FillOpen>, intent_id: u64, hedge_usdc: u64, hedge_ref: [u8; 32]) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let a = &mut ctx.accounts;
    a.config.require_margin_usdc(&a.margin_usdc.to_account_info(), &a.position.margin, &a.token_program.key())?;
    let limits = a.config.limits;
    let slot = a.position.intent_slot(intent_id)?;
    let intent = a.position.intents[slot];
    require!(intent.kind == IntentKind::Open, OptionsError::WrongIntentKind);
    require_keys_eq!(intent.series, a.series.key(), OptionsError::WrongSeries);
    require!(intent.is_live(now), OptionsError::IntentExpired);
    let spread = limits.spread(intent.amount)?;
    let usdc = hedge_usdc.checked_add(spread).ok_or(OptionsError::MathOverflow)?;
    require!(hedge_usdc > 0 && usdc <= intent.limit, OptionsError::PriceBeyondLimit);
    a.series.open_for_trading(now, limits.cutoff_secs)?;
    a.series.add_open(intent.amount)?;
    a.config.record_open(now, usdc)?;
    a.config.record_spread(spread)?;
    let leg = a.position.leg_slot_for_open(&intent.series, Side::Long)?;
    a.position.legs[leg].series = intent.series;
    a.position.legs[leg].side = Side::Long;
    a.position.legs[leg].amount = a.position.legs[leg].amount.checked_add(intent.amount).ok_or(OptionsError::MathOverflow)?;
    a.position.intents[slot] = Intent::default();

    let seeds: &[&[&[u8]]] = &[&[CONFIG_SEED, &[a.config.bump]]];
    let authority = a.config.to_account_info();
    transfer(&a.token_program, &a.escrow, &a.usdc_mint, &a.buffer, authority.clone(), Some(seeds), usdc)?;
    let refund = intent.escrowed - usdc;
    if refund > 0 {
        transfer(&a.token_program, &a.escrow, &a.usdc_mint, &a.margin_usdc, authority, Some(seeds), refund)?;
    }
    emit!(IntentFilled { margin: a.position.margin, id: intent_id, kind: IntentKind::Open, series: intent.series, amount: intent.amount, usdc, hedge_usdc, spread, hedge_ref });
    Ok(())
}

#[derive(Accounts)]
pub struct FillClose<'info> {
    pub operator: Signer<'info>,
    #[account(mut, seeds = [CONFIG_SEED], bump = config.bump, has_one = operator @ OptionsError::NotOperator)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut)]
    pub series: Box<Account<'info, Series>>,
    #[account(mut, seeds = [POSITION_SEED, position.margin.as_ref()], bump = position.bump)]
    pub position: Box<Account<'info, Position>>,
    #[account(mut)]
    pub margin_usdc: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, address = config.buffer)]
    pub buffer: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(address = config.usdc_mint)]
    pub usdc_mint: Box<InterfaceAccount<'info, Mint>>,
    pub token_program: Interface<'info, TokenInterface>,
    /// CHECK: the underlying's Pyth feed, checked in the handler.
    pub price_update: UncheckedAccount<'info>,
}

/// The buffer pays a close at most what the contracts can be worth (`Series::value_cap` at live spot), so an
/// operator key cannot pay a colluding position out of the buffer (R2-11).
pub fn fill_close(mut ctx: Context<FillClose>, intent_id: u64, hedge_usdc: u64, hedge_ref: [u8; 32]) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let a = &mut ctx.accounts;
    a.config.require_margin_usdc(&a.margin_usdc.to_account_info(), &a.position.margin, &a.token_program.key())?;
    let limits = a.config.limits;
    let slot = a.position.intent_slot(intent_id)?;
    let intent = a.position.intents[slot];
    require!(intent.kind == IntentKind::Close, OptionsError::WrongIntentKind);
    require_keys_eq!(intent.series, a.series.key(), OptionsError::WrongSeries);
    require!(intent.is_live(now), OptionsError::IntentExpired);
    let usdc = hedge_usdc.saturating_sub(limits.spread(intent.amount)?);
    let spread = hedge_usdc - usdc;
    require!(usdc >= intent.limit, OptionsError::PriceBeyondLimit);
    require!(now < a.series.expiry, OptionsError::SeriesExpiring);
    let spot = live_spot(&a.price_update, a.config.known_underlying(a.series.underlying)?, now, &limits)?;
    require!(usdc <= per_contract(a.series.value_cap(spot, &limits), intent.amount)?, OptionsError::FillAboveValue);
    a.config.record_close(now, usdc)?;
    a.config.record_spread(spread)?;
    let leg = a.position.leg_slot(&intent.series).ok_or(OptionsError::NoSuchLeg)?;
    let held = &mut a.position.legs[leg];
    held.amount = held.amount.checked_sub(intent.amount).ok_or(OptionsError::MathOverflow)?;
    held.closing = held.closing.checked_sub(intent.amount).ok_or(OptionsError::MathOverflow)?;
    if held.is_empty() {
        *held = Leg::default();
    }
    a.series.remove_open(intent.amount)?;
    a.position.intents[slot] = Intent::default();

    if usdc > 0 {
        require!(a.buffer.amount >= usdc, OptionsError::BufferInsufficient);
        let seeds: &[&[&[u8]]] = &[&[CONFIG_SEED, &[a.config.bump]]];
        transfer(&a.token_program, &a.buffer, &a.usdc_mint, &a.margin_usdc, a.config.to_account_info(), Some(seeds), usdc)?;
    }
    emit!(IntentFilled { margin: a.position.margin, id: intent_id, kind: IntentKind::Close, series: intent.series, amount: intent.amount, usdc, hedge_usdc, spread, hedge_ref });
    Ok(())
}

#[derive(Accounts)]
pub struct FillShort<'info> {
    pub operator: Signer<'info>,
    #[account(mut, seeds = [CONFIG_SEED], bump = config.bump, has_one = operator @ OptionsError::NotOperator)]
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
    /// CHECK: the underlying's Pyth feed, checked in the handler.
    pub price_update: UncheckedAccount<'info>,
}

/// A written leg opens only if its collateral still meets the initial requirement at the fill's price:
/// a good-til-time call write may fill long after it was submitted.
pub fn fill_short(mut ctx: Context<FillShort>, intent_id: u64, hedge_usdc: u64, hedge_ref: [u8; 32]) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let a = &mut ctx.accounts;
    a.config.require_margin_usdc(&a.margin_usdc.to_account_info(), &a.position.margin, &a.token_program.key())?;
    let limits = a.config.limits;
    let slot = a.position.intent_slot(intent_id)?;
    let intent = a.position.intents[slot];
    require!(intent.kind == IntentKind::OpenShort, OptionsError::WrongIntentKind);
    require_keys_eq!(intent.series, a.series.key(), OptionsError::WrongSeries);
    require!(intent.is_live(now), OptionsError::IntentExpired);
    let usdc = hedge_usdc.saturating_sub(limits.spread(intent.amount)?);
    let spread = hedge_usdc - usdc;
    require!(usdc >= intent.limit, OptionsError::PriceBeyondLimit);
    a.series.open_for_trading(now, limits.cutoff_secs)?;
    let spot = live_spot(&a.price_update, a.config.underlying(a.series.underlying)?, now, &limits)?;
    require!(intent.escrowed >= a.series.required_collateral(spot, now, &limits, limits.short_initial_bps, intent.amount)?, OptionsError::ShortUnderCollateralized);
    // The premium comes out of the buffer: no more than the contracts can be worth (R2-11).
    require!(usdc <= per_contract(a.series.value_cap(spot, &limits), intent.amount)?, OptionsError::FillAboveValue);
    a.series.add_short(intent.amount)?;
    a.config.record_open(now, hedge_usdc)?;
    a.config.record_spread(spread)?;
    let leg = a.position.leg_slot_for_open(&intent.series, Side::Short)?;
    let held = &mut a.position.legs[leg];
    held.series = intent.series;
    held.side = Side::Short;
    held.amount = held.amount.checked_add(intent.amount).ok_or(OptionsError::MathOverflow)?;
    held.collateral = held.collateral.checked_add(intent.escrowed).ok_or(OptionsError::MathOverflow)?;
    a.position.intents[slot] = Intent::default();

    if usdc > 0 {
        require!(a.buffer.amount >= usdc, OptionsError::BufferInsufficient);
        let seeds: &[&[&[u8]]] = &[&[CONFIG_SEED, &[a.config.bump]]];
        transfer(&a.token_program, &a.buffer, &a.usdc_mint, &a.margin_usdc, a.config.to_account_info(), Some(seeds), usdc)?;
    }
    emit!(IntentFilled { margin: a.position.margin, id: intent_id, kind: IntentKind::OpenShort, series: intent.series, amount: intent.amount, usdc, hedge_usdc, spread, hedge_ref });
    Ok(())
}

pub fn fill_cover(mut ctx: Context<FillOpen>, intent_id: u64, hedge_usdc: u64, hedge_ref: [u8; 32]) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let a = &mut ctx.accounts;
    a.config.require_margin_usdc(&a.margin_usdc.to_account_info(), &a.position.margin, &a.token_program.key())?;
    let limits = a.config.limits;
    let slot = a.position.intent_slot(intent_id)?;
    let intent = a.position.intents[slot];
    require!(intent.kind == IntentKind::CloseShort, OptionsError::WrongIntentKind);
    require_keys_eq!(intent.series, a.series.key(), OptionsError::WrongSeries);
    require!(intent.is_live(now), OptionsError::IntentExpired);
    let spread = limits.spread(intent.amount)?;
    let usdc = hedge_usdc.checked_add(spread).ok_or(OptionsError::MathOverflow)?;
    require!(hedge_usdc > 0 && usdc <= intent.limit, OptionsError::PriceBeyondLimit);
    require!(now < a.series.expiry, OptionsError::SeriesExpiring);
    a.config.record_close(now, usdc)?;
    a.config.record_spread(spread)?;
    let funds = intent.funds()?;
    require!(usdc <= funds, OptionsError::PriceBeyondLimit);
    let leg = a.position.leg_slot(&intent.series).ok_or(OptionsError::NoSuchLeg)?;
    let held = &mut a.position.legs[leg];
    held.amount = held.amount.checked_sub(intent.amount).ok_or(OptionsError::MathOverflow)?;
    held.closing = held.closing.checked_sub(intent.amount).ok_or(OptionsError::MathOverflow)?;
    let mut back = funds - usdc;
    if held.amount == 0 {
        // Nothing left to back: any collateral still on the leg goes home with the rest.
        back = back.checked_add(held.collateral).ok_or(OptionsError::MathOverflow)?;
        *held = Leg::default();
    }
    a.series.remove_short(intent.amount)?;
    a.position.intents[slot] = Intent::default();

    let seeds: &[&[&[u8]]] = &[&[CONFIG_SEED, &[a.config.bump]]];
    let authority = a.config.to_account_info();
    transfer(&a.token_program, &a.escrow, &a.usdc_mint, &a.buffer, authority.clone(), Some(seeds), usdc)?;
    if back > 0 {
        transfer(&a.token_program, &a.escrow, &a.usdc_mint, &a.margin_usdc, authority, Some(seeds), back)?;
    }
    emit!(IntentFilled { margin: a.position.margin, id: intent_id, kind: IntentKind::CloseShort, series: intent.series, amount: intent.amount, usdc, hedge_usdc, spread, hedge_ref });
    Ok(())
}

#[derive(Accounts)]
pub struct LiquidateLeg<'info> {
    pub caller: Signer<'info>,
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
    /// CHECK: the underlying's Pyth feed, checked in the handler.
    pub price_update: UncheckedAccount<'info>,
}

/// Sells a long leg to the buffer, or buys a written leg back from its collateral, at the liquidation prices.
///
/// Two callers may: the position's owner when it is an account of the configured integrator (a Vanna margin,
/// whose validator allows the call only inside a liquidation), and anyone for a written call below
/// maintenance. Either way, any close or cover the position has resting on the leg is cancelled first, so an
/// order that will never fill cannot shield the leg.
pub fn liquidate_leg(mut ctx: Context<LiquidateLeg>, amount: u64) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let a = &mut ctx.accounts;
    a.config.require_margin_usdc(&a.margin_usdc.to_account_info(), &a.position.margin, &a.token_program.key())?;
    let limits = a.config.limits;
    require!(amount > 0, OptionsError::ZeroAmount);
    require!(now < a.series.expiry && !a.series.settled, OptionsError::SeriesExpiring);
    let series_key = a.series.key();
    let slot = a.position.leg_slot(&series_key).ok_or(OptionsError::NoSuchLeg)?;
    let spot = live_spot(&a.price_update, a.config.known_underlying(a.series.underlying)?, now, &limits)?;
    let by_margin = a.caller.key() == a.position.margin;
    let by_integrator = by_margin && a.config.is_integrator(a.caller.owner);
    let held = a.position.legs[slot];
    // Maintenance is judged on the whole leg: contracts promised to a cover count, and so does the collateral
    // the cover set aside.
    let mut collateral = held.collateral;
    for intent in a.position.intents.iter().filter(|i| i.kind == IntentKind::CloseShort && i.series == series_key) {
        collateral = collateral.checked_add(intent.reserved).ok_or(OptionsError::MathOverflow)?;
    }
    let below_maintenance = held.side == Side::Short
        && a.series.is_call
        && collateral < a.series.required_collateral(spot, now, &limits, limits.short_maintenance_bps, held.amount)?;
    require!(by_integrator || below_maintenance, OptionsError::LegNotLiquidatable);
    let seeds: &[&[&[u8]]] = &[&[CONFIG_SEED, &[a.config.bump]]];
    let authority = a.config.to_account_info();
    for i in 0..MAX_INTENTS {
        let intent = a.position.intents[i];
        if !matches!(intent.kind, IntentKind::Close | IntentKind::CloseShort) || intent.series != series_key {
            continue;
        }
        let leg = &mut a.position.legs[slot];
        leg.closing = leg.closing.checked_sub(intent.amount).ok_or(OptionsError::MathOverflow)?;
        leg.collateral = leg.collateral.checked_add(intent.reserved).ok_or(OptionsError::MathOverflow)?;
        if intent.escrowed > 0 {
            transfer(&a.token_program, &a.escrow, &a.usdc_mint, &a.margin_usdc, authority.clone(), Some(seeds), intent.escrowed)?;
        }
        a.position.intents[i] = Intent::default();
        emit!(IntentCancelled { margin: a.position.margin, id: intent.id, kind: intent.kind, by_operator: false });
    }
    let held = a.position.legs[slot];
    require!(amount <= held.free(), OptionsError::CloseIntentPending);
    let (paid_to_margin, shortfall) = match held.side {
        Side::Long => {
            let pay = per_contract(a.series.long_value(spot, now, &limits), amount)?;
            require!(pay > 0, OptionsError::LegNotLiquidatable);
            require!(a.buffer.amount >= pay, OptionsError::BufferInsufficient);
            transfer(&a.token_program, &a.buffer, &a.usdc_mint, &a.margin_usdc, authority, Some(seeds), pay)?;
            a.series.remove_open(amount)?;
            a.series.add_unhedged(-i64::try_from(amount).map_err(|_| OptionsError::MathOverflow)?)?;
            a.position.legs[slot].amount -= amount;
            (pay, 0)
        }
        Side::Short => {
            // A liquidation buys a short back at the mark plus the discount; without a fresh mark the fallback
            // cost is a penalty, so it waits for one. A call below maintenance is closed by anyone regardless.
            require!(below_maintenance || a.series.fresh_mark(spot, now, &limits).is_some(), OptionsError::MarkStale);
            let released = pro_rata(held.collateral, amount, held.free())?;
            let cost = per_contract(a.series.short_cost(spot, now, &limits), amount)?;
            let taken = cost.min(released);
            if taken > 0 {
                transfer(&a.token_program, &a.escrow, &a.usdc_mint, &a.buffer, authority.clone(), Some(seeds), taken)?;
            }
            let back = released - taken;
            if back > 0 {
                transfer(&a.token_program, &a.escrow, &a.usdc_mint, &a.margin_usdc, authority, Some(seeds), back)?;
            }
            a.series.remove_short(amount)?;
            a.series.add_unhedged(i64::try_from(amount).map_err(|_| OptionsError::MathOverflow)?)?;
            a.position.legs[slot].amount -= amount;
            a.position.legs[slot].collateral -= released;
            (back, cost - taken)
        }
    };
    if a.position.legs[slot].is_empty() {
        a.position.legs[slot] = Leg::default();
    }
    emit!(LegLiquidated { margin: a.position.margin, series: series_key, side: held.side, amount, paid_to_margin, shortfall, by_margin });
    Ok(())
}

#[derive(Accounts)]
pub struct CancelIntent<'info> {
    pub caller: Signer<'info>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut, seeds = [POSITION_SEED, position.margin.as_ref()], bump = position.bump)]
    pub position: Box<Account<'info, Position>>,
    #[account(mut)]
    pub margin_usdc: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, address = config.escrow)]
    pub escrow: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(address = config.usdc_mint)]
    pub usdc_mint: Box<InterfaceAccount<'info, Mint>>,
    pub token_program: Interface<'info, TokenInterface>,
}

pub fn cancel_intent(mut ctx: Context<CancelIntent>, intent_id: u64) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let a = &mut ctx.accounts;
    a.config.require_margin_usdc(&a.margin_usdc.to_account_info(), &a.position.margin, &a.token_program.key())?;
    let slot = a.position.intent_slot(intent_id)?;
    let intent = a.position.intents[slot];
    let by_operator = a.caller.key() == a.config.operator;
    // The integrator's own accounts (Vanna margins, which sign this only inside a liquidation) may pull a live
    // order, so its escrow can repay debt.
    let by_integrator = a.caller.key() == a.position.margin && a.config.is_integrator(a.caller.owner);
    require!(by_operator || by_integrator || !intent.is_live(now), OptionsError::IntentStillLive);
    if matches!(intent.kind, IntentKind::Close | IntentKind::CloseShort) {
        let leg = a.position.leg_slot(&intent.series).ok_or(OptionsError::NoSuchLeg)?;
        let held = &mut a.position.legs[leg];
        held.closing = held.closing.checked_sub(intent.amount).ok_or(OptionsError::MathOverflow)?;
        // A cover's share of collateral goes back to the leg it was taken from.
        held.collateral = held.collateral.checked_add(intent.reserved).ok_or(OptionsError::MathOverflow)?;
    }
    if intent.escrowed > 0 {
        let seeds: &[&[&[u8]]] = &[&[CONFIG_SEED, &[a.config.bump]]];
        transfer(&a.token_program, &a.escrow, &a.usdc_mint, &a.margin_usdc, a.config.to_account_info(), Some(seeds), intent.escrowed)?;
    }
    a.position.intents[slot] = Intent::default();
    emit!(IntentCancelled { margin: a.position.margin, id: intent_id, kind: intent.kind, by_operator });
    Ok(())
}

#[derive(Accounts)]
pub struct RequestCancel<'info> {
    /// The position's owner (a Vanna margin signs through Vanna's margin_execute).
    pub margin: Signer<'info>,
    #[account(mut, seeds = [POSITION_SEED, margin.key().as_ref()], bump = position.bump)]
    pub position: Box<Account<'info, Position>>,
}

/// Flags an intent for cancellation. The operator cancels it (refunding escrow) on its next pass unless it is
/// already hedging it, in which case the fill still lands: a user cannot leave Vanna holding a hedge for an
/// order they pulled after the price moved. Without the operator, `cancel_intent` opens once it expires.
pub fn request_cancel(ctx: Context<RequestCancel>, intent_id: u64) -> Result<()> {
    let position = &mut ctx.accounts.position;
    let slot = position.intent_slot(intent_id)?;
    position.intents[slot].cancel_requested = true;
    emit!(CancelRequested { margin: position.margin, id: intent_id });
    Ok(())
}

#[event]
pub struct PositionOpened {
    pub margin: Pubkey,
}

#[event]
pub struct IntentSubmitted {
    pub margin: Pubkey,
    pub id: u64,
    pub kind: IntentKind,
    pub series: Pubkey,
    pub amount: u64,
    pub limit: u64,
    pub expires_at: i64,
}

#[event]
pub struct CancelRequested {
    pub margin: Pubkey,
    pub id: u64,
}

#[event]
pub struct IntentFilled {
    pub margin: Pubkey,
    pub id: u64,
    pub kind: IntentKind,
    pub series: Pubkey,
    pub amount: u64,
    pub usdc: u64,
    pub hedge_usdc: u64,
    pub spread: u64,
    pub hedge_ref: [u8; 32],
}

#[event]
pub struct IntentCancelled {
    pub margin: Pubkey,
    pub id: u64,
    pub kind: IntentKind,
    pub by_operator: bool,
}

#[event]
pub struct CollateralAdded {
    pub margin: Pubkey,
    pub series: Pubkey,
    pub amount: u64,
    pub collateral: u64,
}

#[event]
pub struct LegLiquidated {
    pub margin: Pubkey,
    pub series: Pubkey,
    pub side: Side,
    pub amount: u64,
    pub paid_to_margin: u64,
    pub shortfall: u64,
    pub by_margin: bool,
}
