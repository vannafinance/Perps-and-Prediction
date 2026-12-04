use anchor_lang::prelude::*;

#[account]
#[derive(InitSpace)]
pub struct AssetConfig {
    pub mint: Pubkey,
    pub token_program: Pubkey,
    /// The asset's Earn pool, once `admin_initialize_reserve` opens one: only an asset with a pool can be borrowed, and
    /// the pool's `status` says whether it may be borrowed now.
    pub reserve: Pubkey,
    /// How much of this token one margin may count toward borrowing; a liquidation counts all of it.
    pub max_collateral_per_margin: u64,
    pub asset_index: u16,
    pub decimals: u8,
    pub collateral_enabled: bool,
    pub bump: u8,
    /// Whether an owner may deposit this token into a margin. A farm's receipt (kSOL, kUSDC, kUSDT, USD*, USD*
    /// Junior) is collateral that only arrives through `margin_execute`: it counts and can be seized, but is not
    /// deposited directly.
    pub deposits_enabled: bool,
    pub oracle: Pubkey,
    pub issuer_controls_accepted: bool,
    pub reserved: [u8; 38],
}
