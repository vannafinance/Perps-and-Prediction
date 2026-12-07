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
//! The code is in two layers. What every vault needs, whatever it trades: its accounts, errors and events (`state`),
//! share pricing (`math`), token moves (`token`) and Jupiter swaps (`swap`). And the venue a vault hedges on:
//! Phoenix perpetuals (`phoenix`: its instructions, the accounts it is read from, and the vault's valuation). The
//! instructions (`instructions`) put the two together.

pub mod instructions;
pub mod math;
pub mod phoenix;
pub mod state;
pub mod swap;
pub mod token;

use anchor_lang::prelude::*;
use instructions::*;
use state::VaultKind;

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
}
