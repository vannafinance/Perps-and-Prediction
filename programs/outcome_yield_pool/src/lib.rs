//! Pools the idle YES/NO outcome tokens of World (world.xyz) prediction markets: the Solana port of the
//! Solidity `OutcomeYieldPool` (`solidity_yield_vault/`), with the same share math and rounding.
//!
//! Every allowed World market gets one pool with two sides. Depositing YES or NO tokens mints shares of that side,
//! priced against the tokens the side already holds; redeeming burns them for the side's tokens.
//!
//! | Solidity                               | here                                                     |
//! |----------------------------------------|----------------------------------------------------------|
//! | `OutcomeYieldPool.sol`                 | `pool.rs`                                                |
//! | `OutcomeYieldPoolFactory.sol`          | `factory.rs`: config, market allowlist, `create_pool`    |
//! | `interface/IOutcomeYieldPool*.sol`     | this file (the instructions), `state.rs` (errors, events)|
//! | `libraries/SharesMathLib.sol`          | `libraries/shares_math.rs`                               |
//! | `interface/IConditionalTokens.sol`     | `interface/predict.rs` (World's prediCt)                 |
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
    pub fn initialize_config(ctx: Context<InitializeConfig>) -> Result<()> {
        factory::initialize_config(ctx)
    }

    /// Proposes `new_admin`; the handover completes when that key calls `accept_admin`. `Pubkey::default()` withdraws
    /// a proposal.
    pub fn set_admin(ctx: Context<AdminOnly>, new_admin: Pubkey) -> Result<()> {
        factory::set_admin(ctx, new_admin)
    }

    pub fn accept_admin(ctx: Context<AcceptAdmin>) -> Result<()> {
        factory::accept_admin(ctx)
    }

    /// Lets a CASH-collateralised World market get a pool.
    pub fn allow_market(ctx: Context<AllowMarket>) -> Result<()> {
        factory::allow_market(ctx)
    }

    /// Stops new pools for a market. A pool that already exists keeps working.
    pub fn disallow_market(ctx: Context<DisallowMarket>) -> Result<()> {
        factory::disallow_market(ctx)
    }

    /// Creates the one pool of an allowed market (Solidity: `deployPool`). Permissionless.
    pub fn create_pool(ctx: Context<CreatePool>) -> Result<()> {
        factory::create_pool(ctx)
    }

    /* POOL */

    pub fn deposit(ctx: Context<DepositOutcome>, is_yes: bool, amount: u64) -> Result<()> {
        pool::deposit(ctx, is_yes, amount)
    }

    pub fn redeem(ctx: Context<RedeemOutcome>, is_yes: bool, shares: u64) -> Result<()> {
        pool::redeem(ctx, is_yes, shares)
    }
}
