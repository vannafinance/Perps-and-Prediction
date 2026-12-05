//! The programs the pool calls into, each as the narrow slice it depends on (Solidity: `src/interface/`): World's
//! prediCt (the `IConditionalTokens` counterpart), Vanna's USDC reserve (the `IERC4626` yield vault), Jupiter (CASH <->
//! USDC, which the Solidity pool never needs) and the token programs.

pub mod jupiter;
pub mod predict;
pub mod token;
pub mod vanna;
