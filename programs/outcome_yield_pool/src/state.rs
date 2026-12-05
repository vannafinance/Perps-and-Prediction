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
pub const CONFIG_SEED: &[u8] = b"config";
#[constant]
pub const ALLOWED_MARKET_SEED: &[u8] = b"allowed_market";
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
    #[msg("Signer is not the config admin")]
    Unauthorized,
    #[msg("Signer is not the proposed admin")]
    NotPendingAdmin,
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
    #[msg("Market's CASH vault belongs to a World Group; pass the Group")]
    MarketInGroup,
    #[msg("Group does not own the market's CASH vault")]
    GroupMismatch,
    #[msg("prediCt merge returned a different amount of CASH than it burned")]
    MergeAmountMismatch,
    #[msg("Arithmetic overflow")]
    MathOverflow,
}

/* EVENTS */

#[event]
pub struct MarketAllowed {
    pub market: Pubkey,
}

#[event]
pub struct MarketDisallowed {
    pub market: Pubkey,
}

/// First step of an admin handover. `proposed` is `Pubkey::default()` when the admin withdrew an earlier proposal.
#[event]
pub struct AdminProposed {
    pub admin: Pubkey,
    pub proposed: Pubkey,
}

/// The proposed key accepted: it is the admin now.
#[event]
pub struct AdminAccepted {
    pub previous: Pubkey,
    pub admin: Pubkey,
}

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
pub struct Merge {
    pub pool: Pubkey,
    pub caller: Pubkey,
    /// Complete sets merged, `min(YES, NO, max_sets)`: the CASH the pool now holds for them.
    pub complete_sets: u64,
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
    /// CASH split into fresh pairs to cover a shortfall of dangling tokens; zero when the dangling tokens covered the
    /// redemption.
    pub cash_split: u64,
}

/* ACCOUNTS */

/// Program-wide configuration (`["config"]`). The admin only curates which World markets may get a pool; it has no
/// control over any pool's funds.
#[account]
#[derive(InitSpace)]
pub struct Config {
    pub admin: Pubkey,
    /// The key `accept_admin` hands the config to; `Pubkey::default()` while no handover is open. Proposing a key
    /// rather than setting it means a typo cannot hand the config to a key nobody holds.
    pub pending_admin: Pubkey,
    pub bump: u8,
}

/// Marks a World market as eligible for a pool (`["allowed_market", market]`). Closing it stops new pools; a pool that
/// exists keeps serving its holders.
#[account]
#[derive(InitSpace)]
pub struct AllowedMarket {
    pub market: Pubkey,
    pub bump: u8,
}

/// One pool per World market (`["pool", market]`), like the Solidity factory's one pool per `conditionId`. It holds
/// the market's funds in associated token accounts it owns, so markets are isolated physically: a pool can only ever
/// move tokens out of its own accounts. Every key below is recorded once at creation, as the Solidity pool's
/// immutables, so each instruction checks its accounts by key instead of deriving them again.
#[account]
#[derive(InitSpace)]
pub struct Pool {
    /// The prediCt Market account.
    pub market: Pubkey,
    /// Read from the prediCt Market once at creation. Its collateral is always `CASH_MINT`.
    pub yes_mint: Pubkey,
    pub no_mint: Pubkey,
    pub market_cash_vault: Pubkey,
    /// This pool's share mints, one per side. Mint authority is the pool.
    pub yes_share_mint: Pubkey,
    pub no_share_mint: Pubkey,
    /// The pool's own associated token accounts.
    pub pool_cash: Pubkey,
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
    pub fn seeds<'a>(&'a self, bump: &'a [u8; 1]) -> [&'a [u8]; 3] {
        [POOL_SEED, self.market.as_ref(), bump]
    }
}
