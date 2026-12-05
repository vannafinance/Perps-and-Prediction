//! Earns yield on the idle YES/NO outcome tokens of World (world.xyz) prediction markets: the Solana port of the
//! Solidity `OutcomeYieldPool` (`solidity_yield_vault/`), with the same par identity, share math and rounding.
//!
//! World's prediCt program enforces `1 YES + 1 NO <-> 1 CASH` exactly through `split` / `merge`, and only CASH buys
//! into a market. Deposited YES and NO tokens are matched into complete sets and merged into CASH, which Jupiter swaps
//! into USDC for Vanna's USDC lending reserve. Redemptions pay dangling tokens first; on a shortfall they redeem USDC,
//! swap it back into CASH and split it into fresh pairs. USDC counts at par with CASH, and every swap is checked
//! against par.
//!
//! World closes a market after resolving it, and split/merge stop with it. So the pool has a settled phase: `settle`
//! snapshots the winner, and `redeem_settled` pays winners in tokens, then CASH, then USDC.
//!
//! | Solidity                               | here                                                     |
//! |----------------------------------------|----------------------------------------------------------|
//! | `OutcomeYieldPool.sol`                 | `pool.rs`                                                |
//! | `OutcomeYieldPoolFactory.sol`          | `factory.rs`: config, market allowlist, `create_pool`    |
//! | `interface/IOutcomeYieldPool*.sol`     | this file (the instructions), `state.rs` (errors, events)|
//! | `libraries/SharesMathLib.sol`          | `libraries/shares_math.rs`                               |
//! | `interface/IConditionalTokens.sol`     | `interface/predict.rs` (World's prediCt)                 |
//! | `IERC4626` (the yield vault)           | `interface/vanna.rs` (Vanna's USDC reserve)              |
//! | none: collateral is the vault's asset  | `interface/jupiter.rs` (CASH <-> USDC)                   |
//! | ERC-6909 share ledger                  | two Token-2022 share mints per pool                      |

#![allow(unexpected_cfgs)]

pub mod factory;
pub mod interface;
pub mod libraries;
pub mod pool;
pub mod state;

use anchor_lang::prelude::*;
use factory::*;
use pool::*;

declare_id!("4kFzca1u9TUAVK7BjJZ5vVtfJ2QRATs38vN8Bq6qZwG3");

#[program]
pub mod outcome_yield_pool {
    use super::*;

    /* FACTORY */

    /// Creates the config. Only the program's upgrade authority may call it, once.
    pub fn initialize_config(
        ctx: Context<InitializeConfig>,
        resolver: Pubkey,
        keeper: Pubkey,
        max_swap_loss_bps: u16,
    ) -> Result<()> {
        factory::initialize_config(ctx, resolver, keeper, max_swap_loss_bps)
    }

    /// Proposes `new_admin`; the handover completes when that key calls `accept_admin`. `Pubkey::default()` withdraws
    /// a proposal.
    pub fn set_admin(ctx: Context<AdminOnly>, new_admin: Pubkey) -> Result<()> {
        factory::set_admin(ctx, new_admin)
    }

    pub fn accept_admin(ctx: Context<AcceptAdmin>) -> Result<()> {
        factory::accept_admin(ctx)
    }

    /// Sets who may settle a pool whose closed market can no longer be read.
    pub fn set_resolver(ctx: Context<AdminOnly>, new_resolver: Pubkey) -> Result<()> {
        factory::set_resolver(ctx, new_resolver)
    }

    /// Sets the keeper and how far below par its merges may swap, at most `MAX_SWAP_LOSS_BPS_CAP`.
    pub fn set_swap_policy(ctx: Context<AdminOnly>, keeper: Pubkey, max_swap_loss_bps: u16) -> Result<()> {
        factory::set_swap_policy(ctx, keeper, max_swap_loss_bps)
    }

    /// Lets a CASH-collateralised World market get a pool.
    pub fn allow_market(ctx: Context<AllowMarket>) -> Result<()> {
        factory::allow_market(ctx)
    }

    /// Stops new pools for a market. A pool that already exists keeps working.
    pub fn disallow_market(ctx: Context<DisallowMarket>) -> Result<()> {
        factory::disallow_market(ctx)
    }

    /// Creates the one pool of an allowed market, over Vanna's USDC reserve (Solidity: `deployPool`). Permissionless.
    pub fn create_pool(ctx: Context<CreatePool>) -> Result<()> {
        factory::create_pool(ctx)
    }

    /* POOL */

    pub fn deposit(ctx: Context<DepositOutcome>, is_yes: bool, amount: u64) -> Result<()> {
        pool::deposit(ctx, is_yes, amount)
    }

    pub fn merge_and_deposit<'info>(
        ctx: Context<'info, MergeAndDeposit<'info>>,
        swap_data: Vec<u8>,
        max_sets: u64,
    ) -> Result<()> {
        pool::merge_and_deposit(ctx, swap_data, max_sets)
    }

    pub fn redeem<'info>(
        ctx: Context<'info, RedeemOutcome<'info>>,
        is_yes: bool,
        shares: u64,
        swap_data: Vec<u8>,
    ) -> Result<()> {
        pool::redeem(ctx, is_yes, shares, swap_data)
    }

    /* RESOLUTION */

    pub fn settle(ctx: Context<Settle>) -> Result<()> {
        pool::settle(ctx)
    }

    pub fn settle_by_resolver(ctx: Context<SettleByResolver>, yes_won: bool) -> Result<()> {
        pool::settle_by_resolver(ctx, yes_won)
    }

    pub fn redeem_settled(ctx: Context<RedeemSettled>, is_yes: bool, shares: u64) -> Result<()> {
        pool::redeem_settled(ctx, is_yes, shares)
    }
}
