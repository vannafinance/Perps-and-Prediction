//! Vanna's validator: which calls a margin may make to an outside program. Each program a margin may call has its own
//! module that knows that program's instructions; any other program, or any other instruction, is refused. For an
//! allowed call the module names the account the margin signs as, the margin's vault the call pays from (and at most
//! how much) and the vault it pays into. The core then holds the call to exactly that, and checks health after it.
//!
//! Phoenix, the perps venue, with Ember (its collateral wrapper), is the one module passed the call's accounts: it
//! reads Phoenix's exchange, asset map and withdrawal queue to see which market an order trades and whether a
//! withdrawal is paid now. It also reviews the closing calls a liquidation makes (`review_liquidation_call`).
//!
//! The Phoenix basis vaults take a margin's USDC for their shares and pay it back, in three vaults only (SOL, ETH, BTC: `basis`).
//! The gamma vaults of the same program do too, from their idle cash, in three vaults only (SOL, ETH, BTC: `gamma`).
pub mod basis;
pub mod gamma;
pub mod jupiter;
pub mod kamino;
pub mod perena;
pub mod phoenix;

use anchor_lang::prelude::*;
use vanna_credit_layer::interface::{CallContext, CallPermit};

declare_id!("6fND3vhtstp486iE6rsSNVUox3kcjNNRsSLAN7ZPs7th");

#[program]
pub mod vanna_validator {
    use super::*;

    /// The permit for one call, from the module of the program it calls. The call's accounts come by key in
    /// `context`, which is all a module reads; for Phoenix the core also passes the call's accounts.
    pub fn review_call<'info>(ctx: Context<'info, ReviewCall>, context: CallContext) -> Result<CallPermit> {
        let (data, accounts) = (&context.data, &context.accounts);
        match context.target_program {
            jupiter::JUPITER => jupiter::permit_for(data, accounts),
            kamino::KLEND => kamino::permit_for(data, accounts),
            perena::PERENA => perena::permit_for(data, accounts),
            phoenix::EMBER => phoenix::ember_permit(data, accounts),
            phoenix::PHOENIX => phoenix::owner_permit(&context, ctx.remaining_accounts),
            basis::BASIS_PROGRAM if gamma::is_gamma_call(data) => gamma::permit_for(data, accounts),
            basis::BASIS_PROGRAM => basis::permit_for(data, accounts),
            _ => err!(ValidatorError::UnknownProgram),
        }
    }

    /// The permit for a call a liquidation makes at the venue: only Phoenix, and only closing calls (a reduce-only
    /// order in an allowed market, a withdrawal into the margin's own vault). The core passes the call's accounts.
    pub fn review_liquidation_call<'info>(ctx: Context<'info, ReviewCall>, context: CallContext) -> Result<CallPermit> {
        phoenix::liquidation_permit(&context, ctx.remaining_accounts)
    }
}

#[derive(Accounts)]
pub struct ReviewCall {}

/// A call the margin signs at `margin`, paying at most `amount` from its vault at `spent` into its vault at `received`.
pub(crate) fn permit(margin: u16, spent: u16, received: u16, amount: u64) -> Result<CallPermit> {
    require!(amount > 0, ValidatorError::ZeroAmount);
    Ok(CallPermit {
        margin_indexes: vec![margin],
        tokens_in: vec![received],
        tokens_out: vec![spent],
        max_spent: vec![amount],
    })
}

/// The instruction's 8-byte selector, if it has one.
pub(crate) fn selector(data: &[u8]) -> Option<[u8; 8]> {
    data.get(..8)?.try_into().ok()
}

pub(crate) fn u64_at(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}

#[error_code]
pub enum ValidatorError {
    #[msg("This call is not allowed")]
    CallNotAllowed,
    #[msg("Call accounts do not match the allowed layout")]
    InvalidCallAccounts,
    #[msg("Call has the wrong number of accounts")]
    WrongAccountCount,
    #[msg("Amount must be greater than zero")]
    ZeroAmount,
    #[msg("A margin may not call this program")]
    UnknownProgram,
    // Added with the Phoenix perps venue: after every earlier variant, so existing error codes keep their numbers.
    #[msg("A margin may not trade this Phoenix market")]
    MarketNotAllowed,
    #[msg("Phoenix would queue this withdrawal instead of paying it now")]
    WithdrawWouldQueue,
    // Added with the Phoenix basis vaults: after every earlier variant, so existing error codes keep their numbers.
    #[msg("A margin may not use this basis vault")]
    VaultNotAllowed,
    // Added with the gamma vaults: after every earlier variant, so existing error codes keep their numbers.
    #[msg("A margin may not use this gamma vault")]
    GammaVaultNotAllowed,
}
