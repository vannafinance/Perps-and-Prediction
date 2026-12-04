//! A token with a market price: Scope while fresh, Pyth as the cross-check and the fallback, a TWAP to check it.
use crate::price::{find_account, stalest, within_age, OraclePrice, Price};
use crate::price_book::{PriceContext, PriceSource, TokenOracle};
use crate::{OracleConfig, OracleError};
use anchor_lang::prelude::*;
use vanna_credit_layer::interface::PriceChecks;

/// Pyth's receiver (owner of every pushed `PriceUpdateV2`) and push oracle (owner of the sponsored feed addresses).
pub const PYTH_RECEIVER: Pubkey = pubkey!("rec5EKMGg6MxZYaMdyBfgwp4d5rB9T1VQH5pJv5LtFJ");
pub const PYTH_PUSH_ORACLE: Pubkey = pubkey!("pythWSnswVUd12oZpeFP8e9CVaEqJg25g1Vtc2biRsT");
const PYTH_UPDATE_DISCRIMINATOR: [u8; 8] = [34, 241, 35, 99, 157, 126, 244, 205];
// Where a `PriceUpdateV2` keeps each field: after the discriminator and `write_authority` comes the verification
// tag, one byte for `Full`, then the price message.
/// `verification_level`: `Full` (1) means every guardian signature was checked.
const PYTH_VERIFICATION: usize = 40;
const PYTH_VERIFIED_FULL: u8 = 1;
/// `price_message.feed_id`, 32 bytes.
const PYTH_FEED_ID: usize = 41;
/// `price_message.price`, i64.
const PYTH_PRICE: usize = 73;
/// `price_message.conf`, u64.
const PYTH_CONFIDENCE: usize = 81;
/// `price_message.exponent`, i32.
const PYTH_EXPONENT: usize = 89;
/// `price_message.publish_time`, i64.
const PYTH_PUBLISH_TIME: usize = 93;
/// `price_message.ema_price`, i64.
const PYTH_EMA_PRICE: usize = 109;
/// Through `posted_slot`, the last field.
const PYTH_UPDATE_MIN_LEN: usize = 133;

pub struct MarketOracle;

struct Quote {
    price: Price,
    twap: Option<(Price, i64)>,
    timestamp: i64,
    confidence_ok: bool,
}

impl TokenOracle for MarketOracle {
    fn validate(source: &PriceSource, prices: &PriceContext) -> Result<()> {
        let config = &source.config;
        let accounts = prices.accounts;
        require!(
            (config.uses_scope() || config.uses_pyth()) && config.max_age_secs > 0,
            OracleError::InvalidOracleConfig
        );
        require!(
            !config.uses_receipt() && config.receipt_program == Pubkey::default(),
            OracleError::InvalidOracleConfig
        );
        require!(
            config.max_twap_divergence_bps <= 10_000 && config.max_confidence_bps <= 10_000,
            OracleError::InvalidOracleConfig
        );

        if config.uses_scope() {
            check_scope_prices(find_account(accounts, &config.scope_prices)?)?;
            scope_chain_entries(&config.scope_chain)?;
            if !scope_chain_unused(&config.scope_twap_chain) {
                scope_chain_entries(&config.scope_twap_chain)?;
            }
            require!(
                !config.twap_check_enabled() || !scope_chain_unused(&config.scope_twap_chain),
                OracleError::InvalidOracleConfig
            );
        } else {
            require!(
                scope_chain_unused(&config.scope_chain) && scope_chain_unused(&config.scope_twap_chain),
                OracleError::InvalidOracleConfig
            );
        }

        require!(config.uses_pyth() || !config.uses_pyth_factor(), OracleError::InvalidOracleConfig);
        // With no confidence bound no live Pyth print would ever pass.
        require!(!config.uses_pyth() || config.max_confidence_bps > 0, OracleError::InvalidOracleConfig);
        for key in [config.pyth_price, config.pyth_factor] {
            if key != Pubkey::default() {
                let account = find_account(accounts, &key)?;
                let data = account.try_borrow_data()?;
                check_pyth_update(account, &data)?;
                require_keys_eq!(
                    key,
                    pyth_feed_account(data[PYTH_FEED_ID..PYTH_FEED_ID + 32].try_into().unwrap()),
                    OracleError::InvalidPriceFeed
                );
            }
        }
        Ok(())
    }

    fn price(source: &PriceSource, prices: &PriceContext) -> Result<OraclePrice> {
        let config = &source.config;
        let (accounts, now) = (prices.accounts, prices.now);
        let is_fresh = |timestamp: i64| within_age(now, timestamp, config.max_age_secs);

        let mut quote = match config.uses_scope() {
            true => scope_quote(find_account(accounts, &config.scope_prices)?, config, now)?,
            false => None,
        };
        let mut alternate = None;
        if config.uses_pyth() {
            let pyth = pyth_quote(accounts, config, now);
            match quote.as_ref().filter(|q| is_fresh(q.timestamp)).map(|q| q.price) {
                // A fresh Scope price stands; a fresh Pyth print that disagrees is kept as the cautious alternate. One
                // too uncertain to price the token is not trusted to overrule Scope either.
                Some(scope) => {
                    alternate = pyth
                        .ok()
                        .filter(|second| is_fresh(second.timestamp) && second.confidence_ok)
                        .map(|second| second.price)
                        .filter(|second| scope.diverges_from(*second, config.max_twap_divergence_bps));
                }
                // Scope stale or unread: Pyth if it is fresher. If Pyth cannot be read either, a stale Scope price
                // still stands (and counts as stale); with no price at all, Pyth's error is the answer.
                None => match pyth {
                    Ok(fallback) => {
                        if quote.as_ref().is_none_or(|q| now.abs_diff(fallback.timestamp) < now.abs_diff(q.timestamp)) {
                            quote = Some(fallback);
                        }
                    }
                    Err(error) if quote.is_none() => return Err(error),
                    Err(_) => {}
                },
            }
        }
        let quote = quote.ok_or(OracleError::PriceUnavailable)?;

        let twap_ok = !config.twap_check_enabled()
            || (alternate.is_none()
                && quote.twap.is_some_and(|(twap, timestamp)| {
                    is_fresh(timestamp) && !quote.price.diverges_from(twap, config.max_twap_divergence_bps)
                }));
        let twap = quote.twap.filter(|(_, timestamp)| is_fresh(*timestamp)).map(|(twap, _)| twap);
        let checks = PriceChecks::NONE
            .with(PriceChecks::FRESH, is_fresh(quote.timestamp))
            .with(PriceChecks::TWAP_OK, twap_ok)
            .with(PriceChecks::CONFIDENCE_OK, quote.confidence_ok)
            .with(PriceChecks::TWAP_FRESH, twap.is_some());
        Ok(OraclePrice { price: quote.price, alternate, twap, timestamp: quote.timestamp, checks })
    }
}

fn scope_quote(account: &AccountInfo, config: &OracleConfig, now: i64) -> Result<Option<Quote>> {
    check_scope_prices(account)?;
    let data = account.try_borrow_data()?;
    let Some((price, timestamp)) = read_chain(&data, &config.scope_chain, now)? else {
        return Ok(None);
    };
    let twap = match scope_chain_unused(&config.scope_twap_chain) {
        true => None,
        false => read_chain(&data, &config.scope_twap_chain, now)?,
    };
    Ok(Some(Quote { price, twap, timestamp, confidence_ok: true }))
}

fn pyth_quote(accounts: &[AccountInfo], config: &OracleConfig, now: i64) -> Result<Quote> {
    let base = read_pyth(find_account(accounts, &config.pyth_price)?, config.max_confidence_bps)?;
    if !config.uses_pyth_factor() {
        return Ok(Quote {
            price: base.price,
            twap: Some((base.ema, base.publish_time)),
            timestamp: base.publish_time,
            confidence_ok: base.confidence_ok,
        });
    }
    let factor = read_pyth(find_account(accounts, &config.pyth_factor)?, config.max_confidence_bps)?;
    let timestamp = stalest(now, base.publish_time, factor.publish_time);
    Ok(Quote {
        price: base.price.checked_mul(factor.price)?,
        twap: Some((base.ema.checked_mul(factor.ema)?, timestamp)),
        timestamp,
        confidence_ok: base.confidence_ok && factor.confidence_ok,
    })
}

struct PythQuote {
    price: Price,
    ema: Price,
    publish_time: i64,
    confidence_ok: bool,
}

fn read_pyth(account: &AccountInfo, max_confidence_bps: u16) -> Result<PythQuote> {
    let data = account.try_borrow_data()?;
    check_pyth_update(account, &data)?;
    let i64_at = |at: usize| i64::from_le_bytes(data[at..at + 8].try_into().unwrap());
    let (price, conf) = (i64_at(PYTH_PRICE), i64_at(PYTH_CONFIDENCE) as u64);
    let (publish_time, ema) = (i64_at(PYTH_PUBLISH_TIME), i64_at(PYTH_EMA_PRICE));
    let exponent = i32::from_le_bytes(data[PYTH_EXPONENT..PYTH_EXPONENT + 4].try_into().unwrap());
    require!(price > 0 && ema > 0, OracleError::InvalidPrice);
    Ok(PythQuote {
        price: Price::new(price as u128, exponent)?,
        ema: Price::new(ema as u128, exponent)?,
        publish_time,
        confidence_ok: u128::from(conf) * 10_000 <= price as u128 * u128::from(max_confidence_bps),
    })
}

/// A fully verified `PriceUpdateV2` from the Pyth receiver, read in place.
fn check_pyth_update(account: &AccountInfo, data: &[u8]) -> Result<()> {
    require_keys_eq!(*account.owner, PYTH_RECEIVER, OracleError::InvalidOracleOwner);
    require!(
        data.len() >= PYTH_UPDATE_MIN_LEN
            && data[..8] == PYTH_UPDATE_DISCRIMINATOR
            && data[PYTH_VERIFICATION] == PYTH_VERIFIED_FULL,
        OracleError::InvalidPriceFeed
    );
    Ok(())
}

pub fn pyth_feed_account(feed_id: &[u8; 32]) -> Pubkey {
    Pubkey::find_program_address(&[&0u16.to_le_bytes(), feed_id], &PYTH_PUSH_ORACLE).0
}

pub const SCOPE_PROGRAM_ID: Pubkey = pubkey!("HFn8GnPADiny6XqUoWE8uRPPxb29ikn4yTuPa9MF2fWJ");
const SCOPE_MAX_ENTRIES: usize = 512;
pub const SCOPE_PRICES_DISCRIMINATOR: [u8; 8] = [89, 128, 118, 221, 6, 72, 180, 146];
const SCOPE_PRICES_OFFSET: usize = 40;
const SCOPE_DATED_PRICE_LEN: usize = 56;
// A Scope `DatedPrice`: the price's value and exponent, then the slot and the time it was last updated.
const SCOPE_VALUE: usize = 0;
const SCOPE_EXP: usize = 8;
const SCOPE_UNIX_TIMESTAMP: usize = 24;
pub const SCOPE_PRICES_LEN: usize = SCOPE_PRICES_OFFSET + SCOPE_DATED_PRICE_LEN * SCOPE_MAX_ENTRIES;
const SCOPE_MAX_EXP: u64 = 38;
pub const SCOPE_CHAIN_UNUSED: u16 = u16::MAX;
pub const EMPTY_SCOPE_CHAIN: [u16; 4] = [SCOPE_CHAIN_UNUSED; 4];

fn scope_chain_unused(chain: &[u16; 4]) -> bool {
    chain.iter().all(|entry| *entry == SCOPE_CHAIN_UNUSED)
}

fn scope_chain_entries(chain: &[u16; 4]) -> Result<&[u16]> {
    let len = chain.iter().take_while(|entry| **entry != SCOPE_CHAIN_UNUSED).count();
    require!(len > 0, OracleError::InvalidOracleConfig);
    require!(chain[len..].iter().all(|entry| *entry == SCOPE_CHAIN_UNUSED), OracleError::InvalidOracleConfig);
    require!(
        chain[..len].iter().all(|entry| usize::from(*entry) < SCOPE_MAX_ENTRIES),
        OracleError::InvalidOracleConfig
    );
    Ok(&chain[..len])
}

fn check_scope_prices(account: &AccountInfo) -> Result<()> {
    require_keys_eq!(*account.owner, SCOPE_PROGRAM_ID, OracleError::InvalidOracleOwner);
    let data = account.try_borrow_data()?;
    require!(data.len() >= SCOPE_PRICES_LEN && data[..8] == SCOPE_PRICES_DISCRIMINATOR, OracleError::InvalidPriceFeed);
    Ok(())
}

/// The chain's product and its stalest entry's time; `None` when an entry reads zero.
fn read_chain(data: &[u8], chain: &[u16; 4], now: i64) -> Result<Option<(Price, i64)>> {
    let mut product: Option<Price> = None;
    let mut timestamp: Option<i64> = None;
    for entry in scope_chain_entries(chain)? {
        let at = SCOPE_PRICES_OFFSET + SCOPE_DATED_PRICE_LEN * usize::from(*entry);
        let u64_at = |offset: usize| u64::from_le_bytes(data[at + offset..at + offset + 8].try_into().unwrap());
        let (value, exp, unix_timestamp) = (u64_at(SCOPE_VALUE), u64_at(SCOPE_EXP), u64_at(SCOPE_UNIX_TIMESTAMP));
        if value == 0 {
            return Ok(None);
        }
        require!(exp <= SCOPE_MAX_EXP, OracleError::InvalidPrice);
        let price = Price::new(value as u128, -(exp as i32))?;
        product = Some(match product {
            None => price,
            Some(acc) => acc.checked_mul(price)?,
        });
        let at = i64::try_from(unix_timestamp).map_err(|_| OracleError::InvalidPrice)?;
        timestamp = Some(timestamp.map_or(at, |t| stalest(now, t, at)));
    }
    Ok(product.zip(timestamp))
}
