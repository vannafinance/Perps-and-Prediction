//! The slice of World's `prediCt` program this pool depends on: its Market account.
//!
//! World publishes no IDL for prediCt. The layout below was decoded from live mainnet transactions
//! (chainstacklabs/world-xyz-research `docs/reference.md`) and then checked against the deployed program itself: the
//! test suite runs World's real prediCt bytecode over snapshotted mainnet markets (`tests/fixtures/prediction/world`).

use crate::state::{PoolError, PREDICT_PROGRAM_ID};
use anchor_lang::prelude::*;

/// `sha256("account:Market")[:8]`, verified against live accounts.
pub const MARKET_DISCRIMINATOR: [u8; 8] = [0xdb, 0xbe, 0xd5, 0x37, 0x00, 0xe3, 0xc6, 0x9a];
pub const MARKET_LEN: usize = 320;

pub const MARKET_COLLATERAL_OFFSET: usize = 40;
pub const MARKET_YES_MINT_OFFSET: usize = 72;
pub const MARKET_NO_MINT_OFFSET: usize = 104;

pub struct MarketView {
    pub collateral_mint: Pubkey,
    pub yes_mint: Pubkey,
    pub no_mint: Pubkey,
}

fn read_pubkey(data: &[u8], offset: usize) -> Pubkey {
    Pubkey::new_from_array(data[offset..offset + 32].try_into().unwrap())
}

fn load_market_data<'a>(market: &'a AccountInfo) -> Result<std::cell::Ref<'a, &'a mut [u8]>> {
    require_keys_eq!(*market.owner, PREDICT_PROGRAM_ID, PoolError::NotPredictMarket);
    let data = market.try_borrow_data()?;
    require!(data.len() >= MARKET_LEN, PoolError::NotPredictMarket);
    require!(data[..8] == MARKET_DISCRIMINATOR, PoolError::NotPredictMarket);
    Ok(data)
}

pub fn read_market(market: &AccountInfo) -> Result<MarketView> {
    let data = load_market_data(market)?;
    Ok(MarketView {
        collateral_mint: read_pubkey(&data, MARKET_COLLATERAL_OFFSET),
        yes_mint: read_pubkey(&data, MARKET_YES_MINT_OFFSET),
        no_mint: read_pubkey(&data, MARKET_NO_MINT_OFFSET),
    })
}
