pub mod admin;
pub mod settle;
pub mod state;
pub mod trade;
pub mod treasury;

use admin::*;
use settle::*;
use state::*;
use trade::*;
use treasury::*;

use anchor_lang::prelude::*;
use anchor_spl::token_interface::{transfer_checked, Mint, TokenAccount, TokenInterface, TransferChecked};

declare_id!("9QcaqHmBZ86wsu1PFGYUSJEvdWjWq2UJTscvA5i3py9V");

#[program]
pub mod vanna_options {
    use super::*;

    pub fn initialize(ctx: Context<Initialize>, operator: Pubkey, limits: Limits) -> Result<()> {
        admin::initialize(ctx, operator, limits)
    }

    pub fn propose_admin(ctx: Context<AdminConfig>, new_admin: Pubkey) -> Result<()> {
        admin::propose_admin(ctx, new_admin)
    }

    pub fn accept_admin(ctx: Context<AcceptAdmin>) -> Result<()> {
        admin::accept_admin(ctx)
    }

    pub fn set_limits(ctx: Context<AdminConfig>, limits: Limits) -> Result<()> {
        admin::set_limits(ctx, limits)
    }

    pub fn set_operator(ctx: Context<AdminConfig>, operator: Pubkey) -> Result<()> {
        admin::set_operator(ctx, operator)
    }

    pub fn set_integrator(ctx: Context<AdminConfig>, integrator: Pubkey) -> Result<()> {
        admin::set_integrator(ctx, integrator)
    }

    pub fn set_underlying(ctx: Context<AdminConfig>, index: u8, feed_id: [u8; 32], max_confidence_bps: u16, listed: bool) -> Result<()> {
        admin::set_underlying(ctx, index, feed_id, max_confidence_bps, listed)
    }

    pub fn list_series(ctx: Context<ListSeries>, underlying: u8, is_call: bool, expiry: i64, strike: u64, max_open_amount: u64) -> Result<()> {
        admin::list_series(ctx, underlying, is_call, expiry, strike, max_open_amount)
    }

    pub fn set_series(ctx: Context<SetSeries>, trading: bool, max_open_amount: u64) -> Result<()> {
        admin::set_series(ctx, trading, max_open_amount)
    }

    pub fn post_mark(ctx: Context<SetSeries>, mark: u64) -> Result<()> {
        admin::post_mark(ctx, mark)
    }

    pub fn confirm_unwind(ctx: Context<SetSeries>, contracts: i64) -> Result<()> {
        admin::confirm_unwind(ctx, contracts)
    }

    pub fn fund_buffer(ctx: Context<FundBuffer>, amount: u64) -> Result<()> {
        admin::fund_buffer(ctx, amount)
    }

    pub fn withdraw_buffer(ctx: Context<WithdrawBuffer>, amount: u64) -> Result<()> {
        admin::withdraw_buffer(ctx, amount)
    }

    pub fn open_position(ctx: Context<OpenPosition>) -> Result<()> {
        trade::open_position(ctx)
    }

    /// `ttl_secs` = 0 uses the venue's default intent life; up to `MAX_ORDER_TTL_SECS` makes it good-til-time.
    pub fn submit_open(ctx: Context<SubmitOpen>, amount: u64, max_usdc: u64, ttl_secs: u32) -> Result<()> {
        trade::submit_open(ctx, amount, max_usdc, ttl_secs)
    }

    pub fn submit_close(ctx: Context<SubmitClose>, amount: u64, min_usdc: u64, ttl_secs: u32) -> Result<()> {
        trade::submit_close(ctx, amount, min_usdc, ttl_secs)
    }

    pub fn submit_short(ctx: Context<SubmitShort>, amount: u64, min_usdc: u64, collateral: u64, ttl_secs: u32) -> Result<()> {
        trade::submit_short(ctx, amount, min_usdc, collateral, ttl_secs)
    }

    pub fn submit_cover(ctx: Context<SubmitCover>, amount: u64, max_usdc: u64, ttl_secs: u32) -> Result<()> {
        trade::submit_cover(ctx, amount, max_usdc, ttl_secs)
    }

    pub fn add_collateral(ctx: Context<SubmitCover>, amount: u64) -> Result<()> {
        trade::add_collateral(ctx, amount)
    }

    pub fn fill_open(ctx: Context<FillOpen>, intent_id: u64, hedge_usdc: u64, hedge_ref: [u8; 32]) -> Result<()> {
        trade::fill_open(ctx, intent_id, hedge_usdc, hedge_ref)
    }

    pub fn fill_close(ctx: Context<FillClose>, intent_id: u64, hedge_usdc: u64, hedge_ref: [u8; 32]) -> Result<()> {
        trade::fill_close(ctx, intent_id, hedge_usdc, hedge_ref)
    }

    pub fn fill_short(ctx: Context<FillShort>, intent_id: u64, hedge_usdc: u64, hedge_ref: [u8; 32]) -> Result<()> {
        trade::fill_short(ctx, intent_id, hedge_usdc, hedge_ref)
    }

    pub fn fill_cover(ctx: Context<FillOpen>, intent_id: u64, hedge_usdc: u64, hedge_ref: [u8; 32]) -> Result<()> {
        trade::fill_cover(ctx, intent_id, hedge_usdc, hedge_ref)
    }

    pub fn liquidate_leg(ctx: Context<LiquidateLeg>, amount: u64) -> Result<()> {
        trade::liquidate_leg(ctx, amount)
    }

    pub fn cancel_intent(ctx: Context<CancelIntent>, intent_id: u64) -> Result<()> {
        trade::cancel_intent(ctx, intent_id)
    }

    pub fn request_cancel(ctx: Context<RequestCancel>, intent_id: u64) -> Result<()> {
        trade::request_cancel(ctx, intent_id)
    }

    pub fn init_treasury(ctx: Context<InitTreasury>, params: TreasuryParams) -> Result<()> {
        treasury::init_treasury(ctx, params)
    }

    pub fn set_treasury(ctx: Context<SetTreasury>, params: TreasuryParams) -> Result<()> {
        treasury::set_treasury(ctx, params)
    }

    /// Operator only: burn buffer USDC over CCTP to the admin's fixed destination (Vanna's Derive account).
    pub fn sweep_to_derive(ctx: Context<SweepToDerive>, amount: u64, max_fee: u64) -> Result<()> {
        treasury::sweep_to_derive(ctx, amount, max_fee)
    }

    pub fn settle_series(ctx: Context<SettleSeries>, price: u64) -> Result<()> {
        settle::settle_series(ctx, price)
    }

    pub fn settle_position(ctx: Context<SettlePosition>) -> Result<()> {
        settle::settle_position(ctx)
    }
}

pub(crate) fn transfer<'info>(
    token_program: &Interface<'info, TokenInterface>,
    from: &InterfaceAccount<'info, TokenAccount>,
    mint: &InterfaceAccount<'info, Mint>,
    to: &InterfaceAccount<'info, TokenAccount>,
    authority: AccountInfo<'info>,
    seeds: Option<&[&[&[u8]]]>,
    amount: u64,
) -> Result<()> {
    let accounts = TransferChecked {
        from: from.to_account_info(),
        mint: mint.to_account_info(),
        to: to.to_account_info(),
        authority,
    };
    let ctx = match seeds {
        Some(seeds) => CpiContext::new_with_signer(token_program.key(), accounts, seeds),
        None => CpiContext::new(token_program.key(), accounts),
    };
    transfer_checked(ctx, amount, mint.decimals)
}

#[error_code]
pub enum OptionsError {
    #[msg("Only the options admin can do this")]
    Unauthorized,
    #[msg("Only the operator can do this")]
    NotOperator,
    #[msg("The operator must be set")]
    InvalidOperator,
    #[msg("Limits are out of range")]
    InvalidLimits,
    #[msg("Underlying is not listed")]
    UnknownUnderlying,
    #[msg("Amount must be greater than zero")]
    ZeroAmount,
    #[msg("New positions are paused")]
    OpensPaused,
    #[msg("Closing is paused")]
    ClosesPaused,
    #[msg("The intent spends more USDC than one intent may")]
    IntentTooLarge,
    #[msg("Series is not trading")]
    SeriesNotTrading,
    #[msg("Series is too close to expiry, or expired")]
    SeriesExpiring,
    #[msg("Series is at its open-interest cap")]
    SeriesFull,
    #[msg("The margin has too many pending intents")]
    TooManyIntents,
    #[msg("The margin holds too many series")]
    TooManyLegs,
    #[msg("No pending intent with this id")]
    UnknownIntent,
    #[msg("The intent is a different kind")]
    WrongIntentKind,
    #[msg("The intent is for a different series")]
    WrongSeries,
    #[msg("The intent has expired")]
    IntentExpired,
    #[msg("The intent can only be cancelled by the operator until it expires")]
    IntentStillLive,
    #[msg("The fill is outside the intent's price limit")]
    PriceBeyondLimit,
    #[msg("The margin holds no position in this series")]
    NoSuchLeg,
    #[msg("Closing more than the margin holds")]
    NotEnoughToClose,
    #[msg("The hourly opening cap is reached")]
    HourlyOpenCap,
    #[msg("The hourly closing cap is reached")]
    HourlyCloseCap,
    #[msg("The buffer cannot pay this now")]
    BufferInsufficient,
    #[msg("The USDC account is not the margin's")]
    WrongMarginUsdc,
    #[msg("Pyth account is not a verified update for this underlying")]
    InvalidPythAccount,
    #[msg("Pyth confidence is too wide")]
    PythConfidenceTooWide,
    #[msg("Series has not expired")]
    NotExpired,
    #[msg("Series is already settled")]
    AlreadySettled,
    #[msg("Series is not settled")]
    NotSettled,
    #[msg("The Pyth price is not from the settlement window")]
    SettlementPriceOutsideWindow,
    #[msg("The Pyth update is not the first one at or after expiry")]
    NotFirstPriceAfterExpiry,
    #[msg("The settlement mint must be a 6-decimal dollar token")]
    InvalidUsdcMint,
    #[msg("The settlement price is too far from Pyth")]
    SettlementPriceOutsideBand,
    #[msg("Only the operator can settle before the fallback delay")]
    FallbackNotOpen,
    #[msg("A close intent on this series is pending")]
    CloseIntentPending,
    #[msg("Math overflow")]
    MathOverflow,
    #[msg("The margin holds the opposite side of this series")]
    OppositeLegOpen,
    #[msg("This intent does not match the side of the leg")]
    WrongSide,
    #[msg("The collateral is below what this short requires")]
    ShortUnderCollateralized,
    #[msg("The Pyth price is too old")]
    StalePythPrice,
    #[msg("This leg cannot be liquidated by this caller")]
    LegNotLiquidatable,
    #[msg("The unwind does not match what the series owes Derive")]
    UnwindMismatch,
    #[msg("An order may rest for at most seven days")]
    InvalidTtl,
    #[msg("Only the proposed admin can accept")]
    NotPendingAdmin,
    #[msg("Sweeps are paused")]
    TreasuryPaused,
    #[msg("No sweep destination is set")]
    NoSweepDestination,
    #[msg("The sweep would leave the buffer below its floor")]
    SweepBelowFloor,
    #[msg("The sweep would pass today's cap")]
    SweepDailyCap,
    #[msg("The CCTP fee is above what the admin allows")]
    SweepFeeTooHigh,
    #[msg("Not Circle's CCTP V2 program")]
    InvalidCctpProgram,
    #[msg("This needs a fresh mark: buying a written leg back at the stale-mark penalty is refused")]
    MarkStale,
    #[msg("Series on this underlying are still unsettled; its price feed cannot change")]
    FeedInUse,
    #[msg("The buffer would pay more than the contracts can be worth")]
    FillAboveValue,
}
