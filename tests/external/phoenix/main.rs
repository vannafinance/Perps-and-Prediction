//! Phoenix perps in Vanna: a margin trades futures at Phoenix through `margin_execute` (the validator allows every
//! call, the oracle values the margin's Phoenix account), only in the five allowed markets, at most five positions at
//! once, and a liquidation closes every position and withdraws the collateral before the close-out, in one transaction.
#[path = "../../common/mod.rs"]
mod common;
mod env;
mod exchange;

mod admin;
mod journey;
mod limits;
mod liquidation;
mod refusals;
mod walkthrough;
