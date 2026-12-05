//! What the program stores, emits and refuses with, and the constants it rests on: the counterpart of the Solidity
//! interfaces' errors and events and of the pool's immutables. Every `#[constant]` is in the IDL, so clients read it
//! instead of restating it.

use anchor_lang::prelude::*;

/* CONSTANTS */

/// World's market program. Mints and burns YES/NO complete sets against CASH (`split` / `merge`).
#[constant]
pub const PREDICT_PROGRAM_ID: Pubkey = pubkey!("prediCtPZCttYMvm2W3PtxmMxLmT1dtN7riU6Cxh6tM");

/// The only collateral World markets use: Bridge's CASH stablecoin, a Token-2022 mint.
#[constant]
pub const CASH_MINT: Pubkey = pubkey!("CASHx9KJUStyftLFWGvEVf59SGeG9sh5FfcnZMVPCASH");

#[constant]
pub const POOL_SEED: &[u8] = b"pool";
#[constant]
pub const YES_SHARES_SEED: &[u8] = b"yes_shares";
#[constant]
pub const NO_SHARES_SEED: &[u8] = b"no_shares";

/// Share mints carry this many more decimals than CASH: log10 of `VIRTUAL_SHARES`, so one outcome token deposited
/// into an empty side mints exactly one whole share.
#[constant]
pub const SHARE_DECIMALS_OFFSET: u8 = 3;

/* ERRORS */

#[error_code]
pub enum PoolError {
    #[msg("Signer is not the program's upgrade authority")]
    Unauthorized,
    #[msg("Account is not a prediCt Market")]
    NotPredictMarket,
    #[msg("Market collateral is not CASH")]
    InvalidCollateral,
    #[msg("Mint does not match the market's outcome mint")]
    OutcomeMintMismatch,
    #[msg("Account is not the one the pool recorded")]
    AccountMismatch,
    #[msg("Amount must be greater than zero")]
    ZeroAmount,
    #[msg("Deposit is too small to mint a share")]
    ZeroShares,
    #[msg("Arithmetic overflow")]
    MathOverflow,
}

/* EVENTS */

/// A pool was created for `market` (Solidity: `PoolDeployed`).
#[event]
pub struct PoolCreated {
    pub pool: Pubkey,
    pub market: Pubkey,
    pub yes_share_mint: Pubkey,
    pub no_share_mint: Pubkey,
}

#[event]
pub struct Deposit {
    pub pool: Pubkey,
    pub is_yes: bool,
    pub caller: Pubkey,
    /// Owner of the share account the shares were minted into.
    pub to: Pubkey,
    pub assets: u64,
    pub shares: u64,
}

#[event]
pub struct Redeem {
    pub pool: Pubkey,
    pub is_yes: bool,
    pub caller: Pubkey,
    /// Owner of the share account the shares were burned from.
    pub on_behalf: Pubkey,
    /// Owner of the token account the outcome tokens were paid into.
    pub to: Pubkey,
    pub shares: u64,
    pub assets: u64,
}

/* ACCOUNTS */

/// The vault's one pool (`["pool"]`), for the World market it was created with. It holds the market's tokens in
/// associated token accounts it owns. Every key below is recorded once at creation, as the Solidity pool's immutables,
/// so each instruction checks its accounts by key instead of deriving them again.
#[account]
#[derive(InitSpace)]
pub struct Pool {
    /// The prediCt Market account.
    pub market: Pubkey,
    /// Read from the prediCt Market once at creation. Its collateral is always `CASH_MINT`.
    pub yes_mint: Pubkey,
    pub no_mint: Pubkey,
    /// This pool's share mints, one per side. Mint authority is the pool.
    pub yes_share_mint: Pubkey,
    pub no_share_mint: Pubkey,
    /// The pool's own associated token accounts, one per side.
    pub pool_yes: Pubkey,
    pub pool_no: Pubkey,
    pub bump: u8,
}

impl Pool {
    pub fn outcome_mint(&self, is_yes: bool) -> Pubkey {
        if is_yes {
            self.yes_mint
        } else {
            self.no_mint
        }
    }

    pub fn share_mint(&self, is_yes: bool) -> Pubkey {
        if is_yes {
            self.yes_share_mint
        } else {
            self.no_share_mint
        }
    }

    pub fn pool_outcome_account(&self, is_yes: bool) -> Pubkey {
        if is_yes {
            self.pool_yes
        } else {
            self.pool_no
        }
    }

    /// Signer seeds for the pool PDA. The caller keeps `bump` alive for as long as the seeds are used.
    pub fn seeds<'a>(&'a self, bump: &'a [u8; 1]) -> [&'a [u8]; 2] {
        [POOL_SEED, bump]
    }
}
