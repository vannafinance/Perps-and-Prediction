//! The Prediction Earn Vault (`outcome_yield_pool`) against this workspace's Vanna programs, laid out like the
//! Solidity pool's Foundry suite (`solidity_yield_vault/test`):
//!
//! - `base`: the shared fixture (Solidity: `Base.t.sol`);
//! - `unit`: pure math, no chain (Solidity: `test/unit`), including a property check of the share math against the
//!   Solidity formulas;
//! - `integration`: one file per behaviour, each a scenario on the real programs (Solidity: `test/integration`);
//! - `invariant`: stateful property runs over random operation sequences (Solidity: `test/invariant`).
//!
//! Everything runs as real bytecode in LiteSVM: the vault and Vanna's credit layer, oracle and validator from
//! `target/deploy` (build them first), next to mainnet snapshots of World's prediCt with three live markets, and of
//! Jupiter, Orca and the CASH/USDC whirlpool (`tests/fixtures/prediction`). Vanna's USDC pool is set up with this
//! repository's own helpers (`tests/common`), the way its admin would, and a borrower pays the interest that is the
//! vault's yield.
//!
//! cargo test --manifest-path tests/Cargo.toml --test prediction_vault

#[path = "../common/mod.rs"]
#[allow(dead_code, unused_imports)]
mod common;

mod base;

mod unit {
    mod loss_budget;
    mod shares_math;
    mod vanna_math;
}

mod integration {
    mod authorization;
    mod deferred_merge;
    mod deposit;
    mod factory;
    mod keeper_cycle;
    mod market_isolation;
    mod redeem;
    mod resolution;
    mod swap_guards;
    mod transfer;
    mod vanna_multi_pool;
    mod vanna_shares;
    mod world_live;
    mod yield_distribution;
}

mod invariant {
    mod lifecycle;
    mod open_market;
}
