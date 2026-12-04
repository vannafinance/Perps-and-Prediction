//! A Perena share: the dollar share price its vault or tranche state publishes.
use crate::price::{find_account, within_age, OraclePrice, Price};
use crate::price_book::{PriceContext, PriceSource, TokenOracle};
use crate::OracleError;
use anchor_lang::prelude::*;
use vanna_credit_layer::interface::PriceChecks;

pub struct PerenaOracle;

impl TokenOracle for PerenaOracle {
    fn validate(source: &PriceSource, prices: &PriceContext) -> Result<()> {
        let config = &source.config;
        require!(
            config.uses_receipt() && config.receipt_program != Pubkey::default() && config.max_age_secs > 0,
            OracleError::InvalidOracleConfig
        );
        require!(*config == config.receipt_only(config.max_age_secs), OracleError::InvalidOracleConfig);
        share_price(find_account(prices.accounts, &config.receipt_account)?, &config.receipt_program, &source.mint)?;
        Ok(())
    }

    fn price(source: &PriceSource, prices: &PriceContext) -> Result<OraclePrice> {
        let config = &source.config;
        let account = find_account(prices.accounts, &config.receipt_account)?;
        let (price, timestamp) = share_price(account, &config.receipt_program, &source.mint)?;
        let checks = PriceChecks::NONE
            .with(PriceChecks::FRESH, within_age(prices.now, timestamp, config.max_age_secs))
            .with(PriceChecks::TWAP_OK, true)
            .with(PriceChecks::CONFIDENCE_OK, true);
        Ok(OraclePrice { price, alternate: None, twap: None, timestamp, checks })
    }
}

pub const PERENA: Pubkey = pubkey!("save8RQVPMWNTzU18t3GBvBkN9hT7jsGjiCQ28FpD9H");
pub const VAULT_DISCRIMINATOR: [u8; 8] = [211, 8, 232, 43, 2, 152, 117, 119];
pub const TRANCHE_STATE_DISCRIMINATOR: [u8; 8] = [58, 61, 35, 146, 194, 219, 153, 37];
pub const VAULT_LEN: usize = 10_016;
pub const TRANCHE_STATE_LEN: usize = 816;
pub const SHARE_PRICE_EXPONENT: i32 = -6;

pub const VAULT_SHARE_MINT: usize = 16;
pub const VAULT_SETTLED_TS: usize = 384;
pub const VAULT_SHARE_PRICE: usize = 1_584;
pub const TRANCHE_JUNIOR_MINT: usize = 48;
pub const TRANCHE_SENIOR_MINT: usize = 80;
pub const TRANCHE_JUNIOR_SHARE_PRICE: usize = 256;
pub const TRANCHE_SENIOR_SHARE_PRICE: usize = 416;
pub const TRANCHE_SETTLED_TS: usize = 560;

pub fn is_share_account(account: &AccountInfo) -> bool {
    let Ok(data) = account.try_borrow_data() else {
        return false;
    };
    (data.len() == VAULT_LEN && data[..8] == VAULT_DISCRIMINATOR)
        || (data.len() == TRANCHE_STATE_LEN && data[..8] == TRANCHE_STATE_DISCRIMINATOR)
}

pub fn share_price(account: &AccountInfo, program: &Pubkey, mint: &Pubkey) -> Result<(Price, i64)> {
    require_keys_eq!(*account.owner, *program, OracleError::InvalidPerenaAccount);
    require!(is_share_account(account), OracleError::InvalidPerenaAccount);
    let data = account.try_borrow_data()?;
    let names = |at: usize| data[at..at + 32] == mint.to_bytes();
    let (price_at, timestamp_at) = match data[..8].try_into().unwrap() {
        VAULT_DISCRIMINATOR if names(VAULT_SHARE_MINT) => (VAULT_SHARE_PRICE, VAULT_SETTLED_TS),
        TRANCHE_STATE_DISCRIMINATOR if names(TRANCHE_JUNIOR_MINT) => (TRANCHE_JUNIOR_SHARE_PRICE, TRANCHE_SETTLED_TS),
        TRANCHE_STATE_DISCRIMINATOR if names(TRANCHE_SENIOR_MINT) => (TRANCHE_SENIOR_SHARE_PRICE, TRANCHE_SETTLED_TS),
        _ => return err!(OracleError::InvalidPerenaAccount),
    };
    let price = u64::from_le_bytes(data[price_at..price_at + 8].try_into().unwrap());
    let timestamp = i64::from_le_bytes(data[timestamp_at..timestamp_at + 8].try_into().unwrap());
    require!(price > 0, OracleError::InvalidPrice);
    Ok((Price::new(u128::from(price), SHARE_PRICE_EXPONENT)?, timestamp))
}
