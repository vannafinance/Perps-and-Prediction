//! The gamma vaults: short calls on Vanna's options venue against a long perp on Phoenix, one vault per asset (SOL,
//! ETH, BTC). Everything is the real program: the vault program, the options venue (`vanna_options`, built from
//! programs/vanna_options), Phoenix, Ember and Hawkeye from mainnet, and Vanna's core, oracle and validator.
//! - `flows`: a week of the strategy, holders in and out, the withdrawal queue, settlement in and out of the money;
//! - `execution`: the calls executing on the venue, with a buyer on the other side: every dollar followed through the
//!   escrow and the buffer at settlement, and a call past its collateral, at expiry and in a liquidation;
//! - `keeper`: the keeper's caps, held on chain;
//! - `margin`: the shares as margin collateral, through the validator, valued by the oracle, and liquidated;
//! - `layout`: what the oracle and the validator pin is what the program writes and takes;
//! - `chain`: the chain the keeper bot's test runs on (`scripts/test/gamma-keeper.test.ts`), written to `target/`.
#![allow(clippy::result_large_err)]
#[path = "../../common/mod.rs"]
#[allow(dead_code)]
mod common;
#[path = "../vault/env.rs"]
#[allow(dead_code)]
mod env;
#[path = "../margin/world.rs"]
#[allow(dead_code)]
mod world;
#[allow(dead_code)]
mod harness;

mod chain;
mod execution;
mod flows;
mod keeper;
mod layout;
mod margin;
