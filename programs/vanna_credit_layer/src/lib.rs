pub mod constants;
pub mod errors;
pub mod events;
mod heap;
pub mod instructions;
pub mod interface;
pub mod math;
pub mod positions;
pub mod state;
pub mod token;
pub mod valuation;

use anchor_lang::prelude::*;
use instructions::*;
use state::reserve::RateCurve;

declare_id!("H37YVBG3eGtz89ofd7iDLc2PJgn12778392XeU2QJcGC");

#[program]
pub mod vanna_credit_layer {
    use super::*;

    pub fn initialize_protocol(
        ctx: Context<InitializeProtocol>,
        treasury: Pubkey,
        max_assets_per_margin: u8,
        max_debts_per_margin: u8,
        max_tokens_per_margin: u8,
        health_line_bps: u16,
        borrow_line_bps: u16,
    ) -> Result<()> {
        instructions::admin::initialize_protocol(
            ctx,
            treasury,
            max_assets_per_margin,
            max_debts_per_margin,
            max_tokens_per_margin,
            health_line_bps,
            borrow_line_bps,
        )
    }

    pub fn admin_update_config(
        ctx: Context<AdminUpdateConfig>,
        update: state::protocol_config::ConfigUpdate,
    ) -> Result<()> {
        instructions::admin::admin_update_config(ctx, update)
    }

    pub fn authority_accept_admin(ctx: Context<AuthorityAcceptAdmin>) -> Result<()> {
        instructions::admin::authority_accept_admin(ctx)
    }

    pub fn admin_register_asset<'info>(
        ctx: Context<'info, AdminRegisterAsset<'info>>,
        max_collateral_per_margin: u64,
        collateral_enabled: bool,
        accept_issuer_controls: bool,
        deposits_enabled: bool,
    ) -> Result<()> {
        instructions::admin::admin_register_asset(
            ctx,
            max_collateral_per_margin,
            collateral_enabled,
            accept_issuer_controls,
            deposits_enabled,
        )
    }

    pub fn admin_initialize_reserve(
        ctx: Context<AdminInitializeReserve>,
        rate_curve: RateCurve,
        reserve_factor_bps: u16,
        supply_cap: u64,
        borrow_cap: u64,
        status: u8,
    ) -> Result<()> {
        instructions::admin::admin_initialize_reserve(
            ctx,
            rate_curve,
            reserve_factor_bps,
            supply_cap,
            borrow_cap,
            status,
        )
    }

    pub fn admin_collect_protocol_fees(ctx: Context<AdminCollectProtocolFees>, amount: u64) -> Result<()> {
        instructions::admin::admin_collect_protocol_fees(ctx, amount)
    }

    pub fn admin_register_integration(ctx: Context<AdminRegisterIntegration>) -> Result<()> {
        instructions::admin::admin_register_integration(ctx)
    }

    pub fn admin_register_venue(ctx: Context<AdminRegisterVenue>) -> Result<()> {
        instructions::admin::admin_register_venue(ctx)
    }

    pub fn lender_supply(ctx: Context<LenderSupply>, assets: u64, min_shares_out: u64) -> Result<()> {
        instructions::lending_pool::lender_supply(ctx, assets, min_shares_out)
    }

    pub fn lender_redeem(ctx: Context<LenderRedeem>, shares: u64, min_assets_out: u64) -> Result<()> {
        instructions::lending_pool::lender_redeem(ctx, shares, min_assets_out)
    }

    pub fn public_refresh_reserve(ctx: Context<PublicRefreshReserve>) -> Result<()> {
        instructions::lending_pool::public_refresh_reserve(ctx)
    }

    pub fn user_create_margin(ctx: Context<UserCreateMargin>) -> Result<()> {
        instructions::margin::user_create_margin(ctx)
    }

    pub fn user_close_margin(ctx: Context<UserCloseMargin>) -> Result<()> {
        instructions::margin::user_close_margin(ctx)
    }

    pub fn user_reclaim_rent(ctx: Context<UserReclaimRent>) -> Result<()> {
        instructions::margin::user_reclaim_rent(ctx)
    }

    pub fn user_deposit_collateral<'info>(
        ctx: Context<'info, UserDepositCollateral<'info>>,
        amount: u64,
    ) -> Result<()> {
        instructions::margin::user_deposit_collateral(ctx, amount)
    }

    pub fn user_withdraw_collateral<'info>(
        ctx: Context<'info, UserWithdrawCollateral<'info>>,
        amount: u64,
        min_health_factor_wad: u128,
        tokens: u8,
    ) -> Result<()> {
        instructions::margin::user_withdraw_collateral(ctx, amount, min_health_factor_wad, tokens)
    }

    pub fn user_borrow<'info>(
        ctx: Context<'info, UserBorrow<'info>>,
        assets: u64,
        max_debt_shares: u128,
        tokens: u8,
    ) -> Result<()> {
        instructions::margin::user_borrow(ctx, assets, max_debt_shares, tokens)
    }

    pub fn user_repay_from_margin(ctx: Context<UserRepayFromMargin>, max_assets: u64, repay_all: bool) -> Result<()> {
        instructions::margin::user_repay_from_margin(ctx, max_assets, repay_all)
    }

    pub fn margin_execute<'info>(
        ctx: Context<'info, MarginExecute<'info>>,
        data: Vec<u8>,
        call_account_count: u16,
        tokens: u8,
    ) -> Result<()> {
        instructions::margin::margin_execute(ctx, data, call_account_count, tokens)
    }

    pub fn public_liquidate<'info>(ctx: Context<'info, PublicLiquidate<'info>>, settlement_len: u8) -> Result<()> {
        instructions::margin::public_liquidate(ctx, settlement_len)
    }

    pub fn public_liquidate_venue<'info>(
        ctx: Context<'info, PublicLiquidateVenue<'info>>,
        calls: Vec<VenueCall>,
    ) -> Result<()> {
        instructions::margin::public_liquidate_venue(ctx, calls)
    }
}
