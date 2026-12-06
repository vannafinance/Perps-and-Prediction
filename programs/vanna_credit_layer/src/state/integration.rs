use anchor_lang::prelude::*;

#[account]
#[derive(InitSpace)]
pub struct Integration {
    pub program_id: Pubkey,
    pub validator: Pubkey,
    pub enabled: bool,
    pub bump: u8,
    /// The program is the perps venue (`admin_register_venue`): a call to it values the margin's venue account and
    /// holds it to `MAX_VENUE_POSITIONS`.
    pub is_venue: bool,
    pub reserved: [u8; 63],
}
