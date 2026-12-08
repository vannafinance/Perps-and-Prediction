//! The Phoenix basis vaults as a margin's venue: a margin deposits USDC into any of the three vaults (SOL, ETH, BTC)
//! through `margin_execute` and the validator, holds their shares as collateral valued by the oracle
//! (`vanna_oracle::basis`), borrows against them, withdraws them for USDC, and is liquidated with them. The vaults,
//! Phoenix, Ember and Hawkeye are the real programs (`../vault/env.rs`); Vanna is its own, unchanged.
#[path = "../../common/mod.rs"]
#[allow(dead_code)]
mod common;
#[path = "../vault/env.rs"]
#[allow(dead_code)]
mod env;
#[allow(dead_code)]
mod world;

mod deploy_chain;
mod flows;
mod layout;
mod limits;
mod liquidation;
mod refusals;
