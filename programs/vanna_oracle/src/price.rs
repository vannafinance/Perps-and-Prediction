use crate::OracleError;
use anchor_lang::prelude::*;
use vanna_credit_layer::interface::PriceChecks;

pub const USD_VALUE_DECIMALS: u32 = 9;
/// 10^0 ..= 10^38.
const POW10: [u128; 39] = {
    let mut table = [1u128; 39];
    let mut i = 1;
    while i < 39 {
        table[i] = table[i - 1] * 10;
        i += 1;
    }
    table
};

/// The number of decimal digits in `x` (0 for 0).
fn digits(x: u128) -> usize {
    POW10.partition_point(|power| *power <= x)
}

/// A dollar price for one whole token: `value × 10^exponent`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Price {
    pub value: u64,
    pub exponent: i32,
}

impl Price {
    /// Drops the digits past an `i64`, rounding down: one division, two at most.
    pub fn new(mut value: u128, mut exponent: i32) -> Result<Self> {
        if value > i64::MAX as u128 {
            let mut excess = digits(value) - 19;
            if excess > 0 {
                value /= POW10[excess];
            }
            if value > i64::MAX as u128 {
                value /= 10;
                excess += 1;
            }
            exponent = exponent.checked_add(excess as i32).ok_or(OracleError::MathOverflow)?;
        }
        require!(value > 0, OracleError::InvalidPrice);
        Ok(Self { value: value as u64, exponent })
    }

    pub fn checked_mul(self, other: Price) -> Result<Self> {
        let exponent = self.exponent.checked_add(other.exponent).ok_or(OracleError::MathOverflow)?;
        Self::new(self.value as u128 * other.value as u128, exponent)
    }

    /// `self × numerator / denominator × 10^exponent_shift`, rounded down. The product is moved by one power of ten
    /// so the quotient has 18 or 19 digits.
    pub fn scaled(self, numerator: u128, denominator: u128, exponent_shift: i32) -> Result<Self> {
        require!(denominator > 0, OracleError::DivisionByZero);
        let wide = (self.value as u128).checked_mul(numerator).ok_or(OracleError::MathOverflow)?;
        require!(wide > 0, OracleError::InvalidPrice);
        let shift = (digits(denominator) + 18) as i32 - digits(wide) as i32;
        let power = *POW10.get(shift.unsigned_abs() as usize).ok_or(OracleError::MathOverflow)?;
        let quotient = match shift >= 0 {
            true => wide.checked_mul(power).ok_or(OracleError::MathOverflow)? / denominator,
            false => wide / power / denominator,
        };
        let exponent = self.exponent.checked_add(exponent_shift).and_then(|e| e.checked_sub(shift));
        Self::new(quotient, exponent.ok_or(OracleError::MathOverflow)?)
    }

    pub fn value_of(self, amount: u128, decimals: u8, round_up: bool) -> Result<u128> {
        normalize_token_value(amount, self.value as i64, self.exponent, decimals, round_up)
    }

    pub fn diverges_from(self, other: Price, max_bps: u16) -> bool {
        let exponent = self.exponent.min(other.exponent);
        let scaled = |p: Price| -> Option<u128> {
            let shift = u32::try_from(p.exponent - exponent).ok()?;
            (p.value as u128).checked_mul(*POW10.get(shift as usize)?)
        };
        let (Some(a), Some(b)) = (scaled(self), scaled(other)) else {
            return true;
        };
        match (a.abs_diff(b).checked_mul(10_000), a.checked_mul(max_bps as u128)) {
            (Some(diff), Some(limit)) => diff > limit,
            _ => true,
        }
    }
}

/// What every source answers: the price, a disagreeing second price, the TWAP, its time and the checks it passed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OraclePrice {
    pub price: Price,
    pub alternate: Option<Price>,
    pub twap: Option<Price>,
    pub timestamp: i64,
    pub checks: PriceChecks,
}

impl OraclePrice {
    pub fn value_of(&self, amount: u64, decimals: u8, round_up: bool) -> Result<u128> {
        self.price.value_of(amount as u128, decimals, round_up)
    }

    /// The lower of the two prices' values for a holding, the higher for a debt.
    pub fn cautious_value_of(&self, amount: u64, decimals: u8, liability: bool) -> Result<u128> {
        let value = self.value_of(amount, decimals, liability)?;
        let Some(alternate) = self.alternate else {
            return Ok(value);
        };
        let other = alternate.value_of(amount as u128, decimals, liability)?;
        Ok(if liability { value.max(other) } else { value.min(other) })
    }

    pub fn twap_value_of(&self, amount: u64, decimals: u8, round_up: bool) -> Result<Option<u128>> {
        self.twap.map(|twap| twap.value_of(amount as u128, decimals, round_up)).transpose()
    }

    /// Every price passed through `f`.
    pub fn map_prices(self, f: impl Fn(Price) -> Result<Price>) -> Result<Self> {
        Ok(Self {
            price: f(self.price)?,
            alternate: self.alternate.map(&f).transpose()?,
            twap: self.twap.map(&f).transpose()?,
            ..self
        })
    }
}

fn pow10(exp: i64) -> Result<u128> {
    usize::try_from(exp).ok().and_then(|exp| POW10.get(exp).copied()).ok_or_else(|| OracleError::MathOverflow.into())
}

pub fn normalize_token_value(
    amount: u128,
    price: i64,
    price_exponent: i32,
    token_decimals: u8,
    round_up: bool,
) -> Result<u128> {
    require!(price > 0, OracleError::InvalidPrice);
    let base = amount.checked_mul(price as u128).ok_or(OracleError::MathOverflow)?;
    let net_exp = price_exponent as i64 - token_decimals as i64 + USD_VALUE_DECIMALS as i64;
    if net_exp >= 0 {
        base.checked_mul(pow10(net_exp)?).ok_or_else(|| OracleError::MathOverflow.into())
    } else {
        let factor = pow10(-net_exp)?;
        Ok(if round_up { base.div_ceil(factor) } else { base / factor })
    }
}

pub fn within_age(now: i64, timestamp: i64, max_age_secs: u32) -> bool {
    now.abs_diff(timestamp) <= u64::from(max_age_secs)
}

/// Of two times, the one further from now.
pub fn stalest(now: i64, a: i64, b: i64) -> i64 {
    if now.abs_diff(a) >= now.abs_diff(b) {
        a
    } else {
        b
    }
}

pub fn find_account<'a, 'info>(accounts: &'a [AccountInfo<'info>], key: &Pubkey) -> Result<&'a AccountInfo<'info>> {
    accounts.iter().find(|account| account.key == key).ok_or_else(|| OracleError::InvalidPriceSource.into())
}
