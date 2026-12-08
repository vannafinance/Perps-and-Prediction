use crate::state::*;
use crate::{transfer, OptionsError};
use anchor_lang::prelude::*;
use anchor_spl::token_interface::{Mint, TokenAccount, TokenInterface};

#[derive(Accounts)]
pub struct Initialize<'info> {
    /// Becomes the options admin. Only the program's upgrade authority may initialize, so nobody can take the
    /// venue between deploy and setup.
    pub admin: Signer<'info>,
    #[account(mut)]
    pub payer: Signer<'info>,
    #[account(
        seeds = [crate::ID.as_ref()],
        bump,
        seeds::program = anchor_lang::solana_program::bpf_loader_upgradeable::ID,
        constraint = program_data.upgrade_authority_address == Some(admin.key()) @ OptionsError::Unauthorized
    )]
    pub program_data: Box<Account<'info, ProgramData>>,
    #[account(init, payer = payer, space = 8 + Config::INIT_SPACE, seeds = [CONFIG_SEED], bump)]
    pub config: Box<Account<'info, Config>>,
    pub usdc_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(
        init,
        payer = payer,
        seeds = [ESCROW_SEED],
        bump,
        token::mint = usdc_mint,
        token::authority = config,
        token::token_program = token_program
    )]
    pub escrow: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(
        init,
        payer = payer,
        seeds = [BUFFER_SEED],
        bump,
        token::mint = usdc_mint,
        token::authority = config,
        token::token_program = token_program
    )]
    pub buffer: Box<InterfaceAccount<'info, TokenAccount>>,
    pub token_program: Interface<'info, TokenInterface>,
    pub system_program: Program<'info, System>,
}

pub fn initialize(ctx: Context<Initialize>, operator: Pubkey, limits: Limits) -> Result<()> {
    require_keys_neq!(operator, Pubkey::default(), OptionsError::InvalidOperator);
    require!(i32::from(ctx.accounts.usdc_mint.decimals) == USDC_DECIMALS, OptionsError::InvalidUsdcMint);
    limits.validate()?;
    let config = &mut ctx.accounts.config;
    config.admin = ctx.accounts.admin.key();
    config.pending_admin = Pubkey::default();
    config.operator = operator;
    config.usdc_mint = ctx.accounts.usdc_mint.key();
    config.escrow = ctx.accounts.escrow.key();
    config.buffer = ctx.accounts.buffer.key();
    config.limits = limits;
    config.hour = 0;
    config.opened_this_hour = 0;
    config.closed_this_hour = 0;
    config.underlyings = [Underlying::default(); MAX_UNDERLYINGS];
    config.spread_earned = 0;
    config.bump = ctx.bumps.config;
    config.integrator = Pubkey::default();
    config.unsettled_series = [0; MAX_UNDERLYINGS];
    config.reserved = [0; 64];
    emit!(Initialized { admin: config.admin, operator, usdc_mint: config.usdc_mint, limits });
    Ok(())
}

/// Names the program whose accounts may sell their long legs to the buffer and pull their own live orders
/// (`liquidate_leg` and `cancel_intent` signed by the position's owner): Vanna's core, whose validator lets its
/// margins sign those calls only inside a liquidation. `Pubkey::default()` allows no owner.
pub fn set_integrator(ctx: Context<AdminConfig>, integrator: Pubkey) -> Result<()> {
    ctx.accounts.config.integrator = integrator;
    emit!(IntegratorSet { integrator });
    Ok(())
}

#[derive(Accounts)]
pub struct AdminConfig<'info> {
    pub admin: Signer<'info>,
    #[account(mut, seeds = [CONFIG_SEED], bump = config.bump, has_one = admin @ OptionsError::Unauthorized)]
    pub config: Box<Account<'info, Config>>,
}

/// Starts an admin handover; the new admin takes over when it calls `accept_admin`.
pub fn propose_admin(ctx: Context<AdminConfig>, new_admin: Pubkey) -> Result<()> {
    require_keys_neq!(new_admin, Pubkey::default(), OptionsError::Unauthorized);
    ctx.accounts.config.pending_admin = new_admin;
    emit!(AdminProposed { admin: ctx.accounts.admin.key(), pending_admin: new_admin });
    Ok(())
}

#[derive(Accounts)]
pub struct AcceptAdmin<'info> {
    pub pending_admin: Signer<'info>,
    #[account(mut, seeds = [CONFIG_SEED], bump = config.bump, has_one = pending_admin @ OptionsError::NotPendingAdmin)]
    pub config: Box<Account<'info, Config>>,
}

pub fn accept_admin(ctx: Context<AcceptAdmin>) -> Result<()> {
    let config = &mut ctx.accounts.config;
    config.admin = config.pending_admin;
    config.pending_admin = Pubkey::default();
    emit!(AdminAccepted { admin: config.admin });
    Ok(())
}

pub fn set_limits(ctx: Context<AdminConfig>, limits: Limits) -> Result<()> {
    limits.validate()?;
    ctx.accounts.config.limits = limits;
    emit!(LimitsSet { limits });
    Ok(())
}

pub fn set_operator(ctx: Context<AdminConfig>, operator: Pubkey) -> Result<()> {
    require_keys_neq!(operator, Pubkey::default(), OptionsError::InvalidOperator);
    ctx.accounts.config.operator = operator;
    emit!(OperatorSet { operator });
    Ok(())
}

pub fn set_underlying(ctx: Context<AdminConfig>, index: u8, feed_id: [u8; 32], max_confidence_bps: u16, listed: bool) -> Result<()> {
    require!(usize::from(index) < MAX_UNDERLYINGS, OptionsError::UnknownUnderlying);
    require!(feed_id != [0u8; 32], OptionsError::InvalidPythAccount);
    require!((1..=BASIS_POINTS as u16).contains(&max_confidence_bps), OptionsError::InvalidLimits);
    let config = &mut ctx.accounts.config;
    let current = config.underlyings[usize::from(index)].feed_id;
    // Series already listed are valued, liquidated and settled on this feed: it may not change under them.
    require!(
        current == feed_id || current == [0u8; 32] || config.unsettled_series[usize::from(index)] == 0,
        OptionsError::FeedInUse
    );
    config.underlyings[usize::from(index)] = Underlying { feed_id, max_confidence_bps, listed };
    emit!(UnderlyingSet { index, feed_id, max_confidence_bps, listed });
    Ok(())
}

#[derive(Accounts)]
#[instruction(underlying: u8, is_call: bool, expiry: i64, strike: u64)]
pub struct ListSeries<'info> {
    #[account(mut)]
    pub operator: Signer<'info>,
    #[account(mut, seeds = [CONFIG_SEED], bump = config.bump, has_one = operator @ OptionsError::NotOperator)]
    pub config: Box<Account<'info, Config>>,
    #[account(
        init,
        payer = operator,
        space = 8 + Series::INIT_SPACE,
        seeds = [SERIES_SEED, &[underlying], &[is_call as u8], &expiry.to_le_bytes(), &strike.to_le_bytes()],
        bump
    )]
    pub series: Box<Account<'info, Series>>,
    pub system_program: Program<'info, System>,
}

pub fn list_series(ctx: Context<ListSeries>, underlying: u8, is_call: bool, expiry: i64, strike: u64, max_open_amount: u64) -> Result<()> {
    let config = &mut ctx.accounts.config;
    config.underlying(underlying)?;
    let open = &mut config.unsettled_series[usize::from(underlying)];
    *open = open.checked_add(1).ok_or(OptionsError::MathOverflow)?;
    let now = Clock::get()?.unix_timestamp;
    require!(expiry > now.saturating_add(i64::from(config.limits.cutoff_secs)), OptionsError::SeriesExpiring);
    require!(strike > 0 && max_open_amount > 0, OptionsError::ZeroAmount);
    let series = &mut ctx.accounts.series;
    series.underlying = underlying;
    series.is_call = is_call;
    series.expiry = expiry;
    series.strike = strike;
    series.trading = true;
    series.max_open_amount = max_open_amount;
    series.open_amount = 0;
    series.settled = false;
    series.settlement_price = 0;
    series.short_amount = 0;
    series.mark = 0;
    series.marked_at = 0;
    series.unhedged = 0;
    series.bump = ctx.bumps.series;
    emit!(SeriesListed { series: series.key(), underlying, is_call, expiry, strike, max_open_amount });
    Ok(())
}

#[derive(Accounts)]
pub struct SetSeries<'info> {
    pub operator: Signer<'info>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump, has_one = operator @ OptionsError::NotOperator)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut)]
    pub series: Box<Account<'info, Series>>,
}

pub fn set_series(ctx: Context<SetSeries>, trading: bool, max_open_amount: u64) -> Result<()> {
    require!(max_open_amount > 0, OptionsError::ZeroAmount);
    let series = &mut ctx.accounts.series;
    series.trading = trading;
    series.max_open_amount = max_open_amount;
    emit!(SeriesSet { series: series.key(), trading, max_open_amount });
    Ok(())
}

pub fn post_mark(ctx: Context<SetSeries>, mark: u64) -> Result<()> {
    require!(mark > 0, OptionsError::ZeroAmount);
    let now = Clock::get()?.unix_timestamp;
    let series = &mut ctx.accounts.series;
    require!(now < series.expiry, OptionsError::SeriesExpiring);
    series.mark = mark;
    series.marked_at = now;
    emit!(MarkPosted { series: series.key(), mark });
    Ok(())
}

pub fn confirm_unwind(ctx: Context<SetSeries>, contracts: i64) -> Result<()> {
    let series = &mut ctx.accounts.series;
    let consistent = contracts != 0 && contracts.signum() == series.unhedged.signum() && contracts.unsigned_abs() <= series.unhedged.unsigned_abs();
    require!(consistent, OptionsError::UnwindMismatch);
    series.add_unhedged(-contracts)?;
    emit!(UnwindConfirmed { series: series.key(), contracts, unhedged: series.unhedged });
    Ok(())
}

#[derive(Accounts)]
pub struct FundBuffer<'info> {
    pub funder: Signer<'info>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut, token::mint = usdc_mint, token::authority = funder, token::token_program = token_program)]
    pub source: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, address = config.buffer)]
    pub buffer: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(address = config.usdc_mint)]
    pub usdc_mint: Box<InterfaceAccount<'info, Mint>>,
    pub token_program: Interface<'info, TokenInterface>,
}

pub fn fund_buffer(ctx: Context<FundBuffer>, amount: u64) -> Result<()> {
    require!(amount > 0, OptionsError::ZeroAmount);
    let a = &ctx.accounts;
    transfer(&a.token_program, &a.source, &a.usdc_mint, &a.buffer, a.funder.to_account_info(), None, amount)?;
    emit!(BufferFunded { funder: a.funder.key(), amount });
    Ok(())
}

#[derive(Accounts)]
pub struct WithdrawBuffer<'info> {
    pub admin: Signer<'info>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump, has_one = admin @ OptionsError::Unauthorized)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut, address = config.buffer)]
    pub buffer: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, token::mint = usdc_mint, token::token_program = token_program)]
    pub destination: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(address = config.usdc_mint)]
    pub usdc_mint: Box<InterfaceAccount<'info, Mint>>,
    pub token_program: Interface<'info, TokenInterface>,
}

pub fn withdraw_buffer(ctx: Context<WithdrawBuffer>, amount: u64) -> Result<()> {
    require!(amount > 0, OptionsError::ZeroAmount);
    let a = &ctx.accounts;
    let seeds: &[&[&[u8]]] = &[&[CONFIG_SEED, &[a.config.bump]]];
    transfer(&a.token_program, &a.buffer, &a.usdc_mint, &a.destination, a.config.to_account_info(), Some(seeds), amount)?;
    emit!(BufferWithdrawn { destination: a.destination.key(), amount });
    Ok(())
}

#[event]
pub struct Initialized {
    pub admin: Pubkey,
    pub operator: Pubkey,
    pub usdc_mint: Pubkey,
    pub limits: Limits,
}

#[event]
pub struct AdminProposed {
    pub admin: Pubkey,
    pub pending_admin: Pubkey,
}

#[event]
pub struct AdminAccepted {
    pub admin: Pubkey,
}

#[event]
pub struct LimitsSet {
    pub limits: Limits,
}

#[event]
pub struct OperatorSet {
    pub operator: Pubkey,
}

#[event]
pub struct IntegratorSet {
    pub integrator: Pubkey,
}

#[event]
pub struct UnderlyingSet {
    pub index: u8,
    pub feed_id: [u8; 32],
    pub max_confidence_bps: u16,
    pub listed: bool,
}

#[event]
pub struct SeriesListed {
    pub series: Pubkey,
    pub underlying: u8,
    pub is_call: bool,
    pub expiry: i64,
    pub strike: u64,
    pub max_open_amount: u64,
}

#[event]
pub struct SeriesSet {
    pub series: Pubkey,
    pub trading: bool,
    pub max_open_amount: u64,
}

#[event]
pub struct MarkPosted {
    pub series: Pubkey,
    pub mark: u64,
}

#[event]
pub struct UnwindConfirmed {
    pub series: Pubkey,
    pub contracts: i64,
    pub unhedged: i64,
}

#[event]
pub struct BufferFunded {
    pub funder: Pubkey,
    pub amount: u64,
}

#[event]
pub struct BufferWithdrawn {
    pub destination: Pubkey,
    pub amount: u64,
}
