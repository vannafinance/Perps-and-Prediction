//! The Prediction Earn Vault (`outcome_yield_pool`) against World and Jupiter, laid out like the
//! Solidity pool's Foundry suite (`solidity_yield_vault/test`):
//!
//! - `base`: the shared fixture (Solidity: `Base.t.sol`);
//! - `unit`: pure math, no chain (Solidity: `test/unit`), including a property check of the share math against the
//!   Solidity formulas;
//! - `integration`: one file per behaviour, each a scenario on the real programs (Solidity: `test/integration`).
//!
//! Everything runs as real bytecode in LiteSVM: the vault from `target/deploy` (build it first), next to mainnet
//! snapshots of World's prediCt with three live markets, and of Jupiter, Orca and the CASH/USDC whirlpool
//! (`tests/fixtures/prediction`).
//!
//! cargo test --manifest-path tests/Cargo.toml --test prediction_vault

mod base;

mod unit {
    mod loss_budget;
    mod shares_math;
}

mod integration {
    mod authorization;
    mod deferred_merge;
    mod deposit;
    mod factory;
    mod keeper_cycle;
    mod market_isolation;
    mod redeem;
    mod swap_guards;
    mod transfer;
    mod world_live;
}
