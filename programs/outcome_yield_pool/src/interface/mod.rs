//! The programs the pool calls into, each as the narrow slice it depends on (Solidity: `src/interface/`): World's
//! prediCt (the `IConditionalTokens` counterpart) and the token programs.

pub mod predict;
pub mod token;
