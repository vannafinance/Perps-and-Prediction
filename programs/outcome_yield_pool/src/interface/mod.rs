//! The programs the pool calls into, each as the narrow slice it depends on: World's prediCt (split, merge and
//! its Market account), Vanna's USDC reserve (where the pool's USDC earns), Jupiter (CASH <-> USDC) and the token
//! programs.

pub mod jupiter;
pub mod predict;
pub mod token;
pub mod vanna;
