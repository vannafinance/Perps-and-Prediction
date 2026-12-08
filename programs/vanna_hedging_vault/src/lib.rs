//! Vanna hedging vaults on Solana: share vaults that hold an asset and hedge it on another venue. Today these are
//! basis vaults hedged on Phoenix perpetuals.
//!
//! One vault per asset: SOL, ETH and BTC. Users
//! deposit and withdraw USDC only, and get the vault's shares; the vault buys the asset with
//! the deposit through Jupiter and holds it with a short of the same size on Phoenix, so its
//! value stays flat in USD while it earns the funding that longs pay shorts. The share price
//! is the vault's NAV over its supply. There are no fees and no stablecoin; nothing is shared
//! between vaults.
//!
//! Phoenix takes native SOL as collateral, so the SOL vault buys SOL with all of a deposit,
//! posts it and shorts the same amount: $1,500 in at $150, 10 SOL bought, 10 SOL short. ETH
//! and BTC are not Phoenix collateral, so those vaults buy the asset with half of a deposit,
//! hold it as SPL tokens and post the other half as the short's USDC margin.
//!
//! Each vault has caps: its short's notional, the asset it holds, its share of the market's
//! open interest and the size of one deposit.
//!
//! Gamma vaults sit beside them, one per asset too: users deposit USDC for shares with no trade, and the keeper writes
//! out-of-the-money weekly calls on Vanna's options venue (`options`) with a Phoenix perp long against them, earning
//! the premiums (`GammaVault`, the `gamma_*` instructions).
//!
//! The code is in two layers. What every vault needs, whatever it trades: its accounts, errors and events (`state`),
//! share pricing (`math`), token moves (`token`) and Jupiter swaps (`swap`). And the venue a vault hedges on:
//! Phoenix perpetuals (`phoenix`: its instructions, the accounts it is read from, and the vault's valuation). The
//! instructions (`instructions`) put the two together.

pub mod instructions;
pub mod math;
pub mod options;
pub mod phoenix;
pub mod state;
pub mod swap;
pub mod token;

use anchor_lang::prelude::*;
use instructions::*;
use state::{GammaParams, VaultKind};

declare_id!("GtuQoYxzytGKtLqQGkYrVbsaPHTZN5jboP25DrSmKvGr");

#[program]
pub mod vanna_hedging_vault {
    use super::*;

    // ---------------------------------------------------------------- admin

    pub fn initialize(ctx: Context<Initialize>, keeper: Pubkey, swap_program: Pubkey) -> Result<()> {
        instructions::initialize(ctx, keeper, swap_program)
    }

    pub fn set_config(
        ctx: Context<AdminOnly>,
        admin: Pubkey,
        keeper: Pubkey,
        swap_program: Pubkey,
        paused: bool,
    ) -> Result<()> {
        instructions::set_config(ctx, admin, keeper, swap_program, paused)
    }

    pub fn create_vault(
        ctx: Context<CreateVault>,
        kind: VaultKind,
        market: MarketParams,
        params: VaultParams,
        authority_nonce: u64,
    ) -> Result<()> {
        instructions::create_vault(ctx, kind, market, params, authority_nonce)
    }

    pub fn update_vault(ctx: Context<UpdateVault>, params: VaultParams) -> Result<()> {
        instructions::update_vault(ctx, params)
    }

    /// Anyone: follow Phoenix if it moves its perp asset map, withdraw queue or token vault.
    pub fn sync_phoenix_accounts(ctx: Context<SyncPhoenix>) -> Result<()> {
        instructions::sync_phoenix_accounts(ctx)
    }

    /// The keeper's funding guard (or the admin): open or close a vault's deposits.
    pub fn set_deposits_open(ctx: Context<SetDeposits>, open: bool) -> Result<()> {
        instructions::set_deposits_open(ctx, open)
    }

    // ---------------------------------------------------------------- users
    //
    // `gti` and `atb` are how many of Phoenix's global trader index and active trader buffer
    // accounts lead `remaining_accounts`.

    pub fn deposit<'info>(
        ctx: Context<'info, Deposit<'info>>,
        gti: u8,
        atb: u8,
        usdc_amount: u64,
        min_shares: u64,
        route: swap::SwapRoute,
    ) -> Result<()> {
        instructions::deposit(ctx, gti, atb, usdc_amount, min_shares, route)
    }

    /// Anyone holding shares, while the vault has no position on Phoenix: their part of the
    /// vault in kind, with no price needed (Phoenix delisted the market, or its views fail).
    pub fn exit_in_kind<'info>(ctx: Context<'info, ExitInKind<'info>>, gti: u8, atb: u8, shares: u64) -> Result<()> {
        instructions::exit_in_kind(ctx, gti, atb, shares)
    }

    pub fn withdraw<'info>(
        ctx: Context<'info, Withdraw<'info>>,
        gti: u8,
        atb: u8,
        shares: u64,
        min_usdc_out: u64,
        route: Option<swap::SwapRoute>,
    ) -> Result<()> {
        instructions::withdraw(ctx, gti, atb, shares, min_usdc_out, route)
    }

    // ---------------------------------------------------------------- keeper

    pub fn rebalance<'info>(
        ctx: Context<'info, Rebalance<'info>>,
        gti: u8,
        atb: u8,
        buy_asset: bool,
        asset_amount: u64,
        usdc_amount: u64,
    ) -> Result<()> {
        instructions::rebalance(ctx, gti, atb, buy_asset, asset_amount, usdc_amount)
    }

    // ---------------------------------------------------------------- gamma vaults: admin
    //
    // A gamma vault writes calls on Vanna's options venue and holds a Phoenix perp long against them (`GammaVault`).
    // Its user and keeper instructions take Phoenix's `gti` and `atb` index accounts first in `remaining_accounts`,
    // then the series of every leg its options position holds.

    pub fn create_gamma_vault(
        ctx: Context<CreateGammaVault>,
        market: MarketParams,
        underlying: u8,
        params: GammaParams,
        authority_nonce: u64,
    ) -> Result<()> {
        instructions::create_gamma_vault(ctx, market, underlying, params, authority_nonce)
    }

    pub fn update_gamma_vault(ctx: Context<UpdateGammaVault>, params: GammaParams) -> Result<()> {
        instructions::update_gamma_vault(ctx, params)
    }

    /// The keeper (or the admin): open or close a gamma vault's deposits.
    pub fn set_gamma_deposits_open(ctx: Context<SetGammaDeposits>, open: bool) -> Result<()> {
        instructions::set_gamma_deposits_open(ctx, open)
    }

    // ---------------------------------------------------------------- gamma vaults: users

    pub fn gamma_deposit<'info>(
        ctx: Context<'info, GammaDeposit<'info>>,
        gti: u8,
        atb: u8,
        usdc_amount: u64,
        min_shares: u64,
    ) -> Result<()> {
        instructions::gamma_deposit(ctx, gti, atb, usdc_amount, min_shares)
    }

    pub fn gamma_withdraw<'info>(
        ctx: Context<'info, GammaWithdraw<'info>>,
        gti: u8,
        atb: u8,
        shares: u64,
        min_usdc_out: u64,
    ) -> Result<()> {
        instructions::gamma_withdraw(ctx, gti, atb, shares, min_usdc_out)
    }

    pub fn request_gamma_withdrawal(ctx: Context<RequestGammaWithdrawal>, shares: u64) -> Result<()> {
        instructions::request_gamma_withdrawal(ctx, shares)
    }

    /// Anyone: pays a queued withdrawal from idle USDC, to its holder.
    pub fn claim_gamma_withdrawal<'info>(ctx: Context<'info, ClaimGammaWithdrawal<'info>>, gti: u8, atb: u8) -> Result<()> {
        instructions::claim_gamma_withdrawal(ctx, gti, atb)
    }

    pub fn cancel_gamma_withdrawal(ctx: Context<CancelGammaWithdrawal>) -> Result<()> {
        instructions::cancel_gamma_withdrawal(ctx)
    }

    /// Anyone holding shares, while the vault holds nothing on either venue: their part of its USDC, no price needed.
    pub fn gamma_exit_pro_rata<'info>(
        ctx: Context<'info, GammaExitProRata<'info>>,
        gti: u8,
        atb: u8,
        shares: u64,
    ) -> Result<()> {
        instructions::gamma_exit_pro_rata(ctx, gti, atb, shares)
    }

    // ---------------------------------------------------------------- gamma vaults: keeper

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
        instructions::gamma_write_calls(ctx, gti, atb, amount, min_usdc, collateral, ttl_secs)
    }

    pub fn gamma_cover_calls(ctx: Context<GammaOptions>, amount: u64, max_usdc: u64, ttl_secs: u32) -> Result<()> {
        instructions::gamma_cover_calls(ctx, amount, max_usdc, ttl_secs)
    }

    pub fn gamma_add_call_collateral(ctx: Context<GammaOptions>, amount: u64) -> Result<()> {
        instructions::gamma_add_call_collateral(ctx, amount)
    }

    pub fn gamma_cancel_order(ctx: Context<GammaCancelOrder>, intent_id: u64) -> Result<()> {
        instructions::gamma_cancel_order(ctx, intent_id)
    }

    pub fn gamma_hedge<'info>(ctx: Context<'info, GammaPerp<'info>>, gti: u8, atb: u8, buy: bool, lots: u64) -> Result<()> {
        instructions::gamma_hedge(ctx, gti, atb, buy, lots)
    }

    pub fn gamma_move_margin<'info>(
        ctx: Context<'info, GammaPerp<'info>>,
        gti: u8,
        atb: u8,
        into_phoenix: bool,
        amount: u64,
    ) -> Result<()> {
        instructions::gamma_move_margin(ctx, gti, atb, into_phoenix, amount)
    }
}
