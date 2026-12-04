//! Perena: a margin may deposit USDC into the USD* vault for USD* and withdraw it, and do the same in that vault's
//! junior tranche (USD* Junior). Nothing else: no other vault, no senior tranche.
use crate::{permit, selector, u64_at, ValidatorError};
use anchor_lang::prelude::*;
use vanna_credit_layer::interface::CallPermit;

pub const PERENA: Pubkey = pubkey!("save8RQVPMWNTzU18t3GBvBkN9hT7jsGjiCQ28FpD9H");
/// The USD* vault and its tranche state: the only ones a margin uses.
pub const USD_STAR_VAULT: Pubkey = pubkey!("ECJGrTZ6QYMEwiEAnL4oReWF126uc22e9Lojy9qyCjHT");
pub const TRANCHE_STATE: Pubkey = pubkey!("FbsiAonbNrC3EKWMrZxx9iSc5Q7e7zSAkro4tD8dQQJS");
pub const EXECUTE_DEPOSIT: [u8; 8] = [247, 103, 46, 184, 88, 188, 56, 46];
pub const EXECUTE_WITHDRAW: [u8; 8] = [255, 93, 15, 141, 187, 94, 246, 162];
pub const EXECUTE_TRANCHE_DEPOSIT: [u8; 8] = [231, 224, 46, 207, 175, 45, 77, 148];
pub const EXECUTE_TRANCHE_WITHDRAW: [u8; 8] = [240, 82, 254, 246, 177, 29, 57, 126];
/// The tranche byte a tranche call names: junior only.
pub const JUNIOR: u8 = 0;

/// Every call starts with the user (the margin, 0), the vault (1), the vault's oracle and the tranche state (3):
/// - deposit (13 accounts, amount at 8): the margin's USDC (6) pays, its USD* (10) receives;
/// - withdraw (13, amount at 8): its USD* (10) pays, its USDC (6) receives;
/// - tranche deposit (15, tranche at 8, amount at 9): its USDC (6) pays, its USD* Junior (10) receives;
/// - tranche withdraw (13, tranche at 8, amount at 9): its USD* Junior (8) pays, its USDC (6) receives.
pub fn permit_for(data: &[u8], accounts: &[Pubkey]) -> Result<CallPermit> {
    let (count, tranche, spent, received) = match selector(data) {
        Some(EXECUTE_DEPOSIT) => (13, false, 6, 10),
        Some(EXECUTE_WITHDRAW) => (13, false, 10, 6),
        Some(EXECUTE_TRANCHE_DEPOSIT) => (15, true, 6, 10),
        Some(EXECUTE_TRANCHE_WITHDRAW) => (13, true, 8, 6),
        _ => return err!(ValidatorError::CallNotAllowed),
    };
    let amount_at = if tranche { 9 } else { 8 };
    require!(data.len() == amount_at + 8, ValidatorError::CallNotAllowed);
    require!(!tranche || data[8] == JUNIOR, ValidatorError::CallNotAllowed);
    require!(accounts.len() == count, ValidatorError::WrongAccountCount);
    require_keys_eq!(accounts[1], USD_STAR_VAULT, ValidatorError::InvalidCallAccounts);
    require_keys_eq!(accounts[3], TRANCHE_STATE, ValidatorError::InvalidCallAccounts);
    permit(0, spent, received, u64_at(data, amount_at))
}
