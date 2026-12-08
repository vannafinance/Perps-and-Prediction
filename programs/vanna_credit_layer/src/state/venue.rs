//! The perps venue (Phoenix): the one program whose accounts a margin may hold futures positions in. A margin's account
//! there (its collateral and open positions) is valued by `oracle` and counts toward its health; a liquidation closes
//! every position and withdraws the collateral, which lands in the margin's vault for `collateral_mint` and is seized
//! like any token.
use anchor_lang::prelude::*;

#[account]
#[derive(InitSpace)]
pub struct Venue {
    /// The venue's program: an integration registered with `is_venue`.
    pub program_id: Pubkey,
    /// The oracle that values a margin's account at the venue (`get_venue_price`).
    pub oracle: Pubkey,
    /// The token the venue pays a withdrawal in (Phoenix's PHUSD): a registered, allowed asset.
    pub collateral_mint: Pubkey,
    pub bump: u8,
    pub reserved: [u8; 63],
}
