//! Vanna's validator: which calls a margin may make to an outside program. Each program a margin may call has its own
//! module that knows that program's instructions; any other program, or any other instruction, is refused. For an
//! allowed call the module names the account the margin signs as, the margin's vault the call pays from (and at most
//! how much) and the vault it pays into. The core then holds the call to exactly that, and checks health after it.
pub mod jupiter;
pub mod kamino;
pub mod perena;

use anchor_lang::prelude::*;
use vanna_credit_layer::interface::{CallContext, CallPermit};

declare_id!("6fND3vhtstp486iE6rsSNVUox3kcjNNRsSLAN7ZPs7th");

#[program]
pub mod vanna_validator {
    use super::*;

    /// The permit for one call, from the module of the program it calls. The call's accounts come by key in
    /// `context`, which is all a module reads.
    pub fn review_call(_ctx: Context<ReviewCall>, context: CallContext) -> Result<CallPermit> {
        let (data, accounts) = (&context.data, &context.accounts);
        match context.target_program {
            jupiter::JUPITER => jupiter::permit_for(data, accounts),
            kamino::KLEND => kamino::permit_for(data, accounts),
            perena::PERENA => perena::permit_for(data, accounts),
            _ => err!(ValidatorError::UnknownProgram),
        }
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
}
