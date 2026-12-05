//! Pools the idle YES/NO outcome tokens of World (world.xyz) prediction markets: the Solana port of the
//! Solidity `OutcomeYieldPool` (`solidity_yield_vault/`), with the same share math and rounding.
//!
//! The vault has one pool, for one World market, with two sides. Depositing YES or NO tokens mints shares of that
//! side, priced against the tokens the side already holds; redeeming burns them for the side's tokens.
//!
//! | Solidity                               | here                                                     |
//! |----------------------------------------|----------------------------------------------------------|
//! | `OutcomeYieldPool.sol`                 | `pool.rs`                                                |
//! | `OutcomeYieldPoolFactory.sol`          | `create_pool` in `pool.rs`, for a single market          |
//! | `interface/IOutcomeYieldPool*.sol`     | this file (the instructions), `state.rs` (errors, events)|
//! | `libraries/SharesMathLib.sol`          | `libraries/shares_math.rs`                               |
//! | `interface/IConditionalTokens.sol`     | `interface/predict.rs` (World's prediCt)                 |
//! | ERC-6909 share ledger                  | two Token-2022 share mints per pool                      |

#![allow(unexpected_cfgs)]

pub mod interface;
pub mod libraries;
pub mod pool;
pub mod state;

use anchor_lang::prelude::*;
use pool::*;

declare_id!("4kFzca1u9TUAVK7BjJZ5vVtfJ2QRATs38vN8Bq6qZwG3");

#[program]
pub mod outcome_yield_pool {
    use super::*;

    /* POOL */

    /// Creates the vault's pool for a CASH-collateralised World market. Only the program's upgrade authority may call
    /// it, once.
    pub fn create_pool(ctx: Context<CreatePool>) -> Result<()> {
        pool::create_pool(ctx)
    }

    pub fn deposit(ctx: Context<DepositOutcome>, is_yes: bool, amount: u64) -> Result<()> {
        pool::deposit(ctx, is_yes, amount)
    }

    pub fn redeem(ctx: Context<RedeemOutcome>, is_yes: bool, shares: u64) -> Result<()> {
        pool::redeem(ctx, is_yes, shares)
    }
}
