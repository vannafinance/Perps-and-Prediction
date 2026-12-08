use crate::state::protocol_config::ConfigUpdate;
use crate::state::reserve::RateCurve;
use anchor_lang::prelude::*;

#[event]
pub struct ProtocolInitialized {
    pub admin: Pubkey,
    pub treasury: Pubkey,
    pub max_assets_per_margin: u8,
    pub max_debts_per_margin: u8,
    pub max_tokens_per_margin: u8,
    pub health_line_bps: u16,
    pub borrow_line_bps: u16,
    pub timestamp: i64,
}

/// One setting `admin_update_config` changed: the new value, and the asset config, reserve or integration it changed
/// (the default key for a protocol-wide setting).
#[event]
pub struct ConfigUpdated {
    pub update: ConfigUpdate,
    pub target: Pubkey,
    pub timestamp: i64,
}

#[event]
pub struct AdminAccepted {
    pub previous_admin: Pubkey,
    pub new_admin: Pubkey,
    pub timestamp: i64,
}

/// A new asset with every setting `ConfigUpdate` can later change (a collateral asset starts on the allow-list).
#[event]
pub struct AssetRegistered {
    pub asset_config: Pubkey,
    pub mint: Pubkey,
    pub asset_index: u16,
    pub oracle: Pubkey,
    pub max_collateral_per_margin: u64,
    pub collateral_enabled: bool,
    pub deposits_enabled: bool,
    pub timestamp: i64,
}

/// A new pool with every setting `ConfigUpdate::Reserve` can later change.
#[event]
pub struct ReserveInitialized {
    pub reserve: Pubkey,
    pub underlying_mint: Pubkey,
    pub liquidity_vault: Pubkey,
    pub share_mint: Pubkey,
    pub rate_curve: RateCurve,
    pub reserve_factor_bps: u16,
    pub supply_cap: u64,
    pub borrow_cap: u64,
    pub status: u8,
    pub timestamp: i64,
}

#[event]
pub struct ReserveAccrued {
    pub reserve: Pubkey,
    pub total_borrow_assets: u64,
    pub accounted_liquidity_assets: u64,
    pub accrued_protocol_fees: u64,
    pub timestamp: i64,
}

#[event]
pub struct ProtocolFeesCollected {
    pub reserve: Pubkey,
    pub treasury_ata: Pubkey,
    pub amount: u64,
    pub timestamp: i64,
}

#[event]
pub struct MarginCreated {
    pub margin_account: Pubkey,
    pub authority: Pubkey,
    pub timestamp: i64,
}

#[event]
pub struct MarginClosed {
    pub margin_account: Pubkey,
    pub authority: Pubkey,
    pub timestamp: i64,
}

#[event]
pub struct CollateralDeposited {
    pub margin_account: Pubkey,
    pub mint: Pubkey,
    pub amount: u64,
    pub new_collateral_amount: u64,
    pub event_sequence: u64,
    pub timestamp: i64,
}

#[event]
pub struct CollateralWithdrawn {
    pub margin_account: Pubkey,
    pub mint: Pubkey,
    pub amount: u64,
    pub new_collateral_amount: u64,
    pub borrow_health_factor_wad: u128,
    pub event_sequence: u64,
    pub timestamp: i64,
}

#[event]
pub struct LiquiditySupplied {
    pub reserve: Pubkey,
    pub lender: Pubkey,
    pub assets: u64,
    pub shares: u64,
    pub total_borrow_assets: u64,
    pub accounted_liquidity_assets: u64,
    pub timestamp: i64,
}

#[event]
pub struct LiquidityRedeemed {
    pub reserve: Pubkey,
    pub lender: Pubkey,
    pub assets: u64,
    pub shares: u64,
    pub total_borrow_assets: u64,
    pub accounted_liquidity_assets: u64,
    pub timestamp: i64,
}

#[event]
pub struct Borrowed {
    pub margin_account: Pubkey,
    pub reserve: Pubkey,
    pub assets: u64,
    pub debt_shares: u128,
    pub total_debt_shares: u128,
    pub borrow_health_factor_wad: u128,
    pub event_sequence: u64,
    pub timestamp: i64,
}

#[event]
pub struct DebtRepaid {
    pub margin_account: Pubkey,
    pub reserve: Pubkey,
    pub payer: Pubkey,
    pub assets: u64,
    pub debt_shares_burned: u128,
    pub remaining_debt_shares: u128,
    pub event_sequence: u64,
    pub timestamp: i64,
}

/// One token a liquidation seized: the margin's whole balance of `mint`, sent to the liquidator's `destination`.
#[event]
pub struct CollateralSeized {
    pub margin_account: Pubkey,
    pub liquidator: Pubkey,
    pub mint: Pubkey,
    pub amount: u64,
    pub destination: Pubkey,
    pub event_sequence: u64,
    pub timestamp: i64,
}

/// A close-out: the liquidator repaid every debt of the margin in full and took every token it held. Values are in
/// USD at 9 decimals, at the prices the liquidation read.
#[event]
pub struct Liquidated {
    pub margin_account: Pubkey,
    pub liquidator: Pubkey,
    pub collateral_value: u128,
    pub debt_value: u128,
    pub health_factor_wad: u128,
    pub tokens_seized: u8,
    pub debts_repaid: u8,
    pub event_sequence: u64,
    pub timestamp: i64,
}

#[event]
pub struct IntegrationRegistered {
    pub integration: Pubkey,
    pub program_id: Pubkey,
    pub validator: Pubkey,
    pub timestamp: i64,
}

/// The perps venue: its program, the oracle that values a margin's account there and the token it pays out in.
#[event]
pub struct VenueRegistered {
    pub venue: Pubkey,
    pub program_id: Pubkey,
    pub oracle: Pubkey,
    pub collateral_mint: Pubkey,
    pub timestamp: i64,
}

/// A liquidator closed every futures position of a margin at its venue and withdrew its collateral there into the
/// margin's vault, in `calls` venue calls. Values are in USD at 9 decimals, at the prices the liquidation read.
#[event]
pub struct VenueLiquidated {
    pub margin_account: Pubkey,
    pub liquidator: Pubkey,
    pub calls: u8,
    pub positions_closed: u8,
    pub venue_value_before: u128,
    pub venue_value_after: u128,
    pub collateral_withdrawn: u64,
    pub collateral_value: u128,
    pub debt_value: u128,
    pub venue_open: bool,
    pub event_sequence: u64,
    pub timestamp: i64,
}

#[event]
pub struct MarginExecuted {
    pub margin_account: Pubkey,
    pub program_id: Pubkey,
    pub validator: Pubkey,
    pub spent: Vec<TokenAmount>,
    pub received: Vec<TokenAmount>,
    pub borrow_health_factor_wad: u128,
    pub event_sequence: u64,
    pub timestamp: i64,
}

#[event]
pub struct RentReclaimed {
    pub margin_account: Pubkey,
    pub mint: Pubkey,
    pub vault_closed: bool,
    pub debt_position_closed: bool,
    pub timestamp: i64,
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct TokenAmount {
    pub mint: Pubkey,
    pub amount: u64,
}
