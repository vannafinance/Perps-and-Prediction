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

/// Vanna's lending program. Its USDC reserve is every pool's yield vault.
#[constant]
pub const VANNA_PROGRAM_ID: Pubkey = pubkey!("H37YVBG3eGtz89ofd7iDLc2PJgn12778392XeU2QJcGC");

/// Circle's USDC, a classic SPL mint: the asset of Vanna's USDC reserve.
#[constant]
pub const USDC_MINT: Pubkey = pubkey!("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v");

/// Jupiter v6: the only venue the pool swaps CASH and USDC through.
#[constant]
pub const JUPITER_PROGRAM_ID: Pubkey = pubkey!("JUP6LkbZbjS1jKKwapdHNy74zcZ3tLUZoi5QNyVTaV4");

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

#[constant]
pub const BASIS_POINTS: u64 = 10_000;

/// Ceiling on the loss the keeper may accept on a CASH -> USDC swap, whatever the admin configures.
#[constant]
pub const MAX_SWAP_LOSS_BPS_CAP: u16 = 100;

/// Raw units any swap may fall short of its floor by. AMMs round their fee up and their output down, which costs a
/// unit or two however small the swap, so without this a swap of a few units could never reach par and a small
/// redemption would be stuck. Five units (0.000005 CASH) is far below a transaction fee, so no caller gains by
/// routing swaps to collect it.
#[constant]
pub const SWAP_DUST_UNITS: u64 = 5;

/// A redemption's route may swap up to this fraction (per million) more than the shortfall, plus `SWAP_SLACK_UNITS`.
/// Callers size the route before the transaction lands and interest keeps accruing, so they need a little headroom;
/// more would let a caller pull the pool's funds out of Vanna for no reason and cost it a swap to put them back.
#[constant]
pub const SWAP_SLACK_PPM: u64 = 1_000;
#[constant]
pub const SWAP_SLACK_UNITS: u64 = 1_000;

/// Cumulative ceiling on what below-par merges may cost a pool: at most this many basis points of the pool's assets
/// at once, refilling over `MERGE_LOSS_WINDOW_SECS` (see `LossBudget`). Each merge's loss is measured against the
/// pool's assets at that merge, so the ceiling bounds every holder's own loss by the same fraction, whatever the merging
/// keeper deposits or withdraws in between. Merges cost about 2.3 bp of what they merge on the live whirlpool, so honest
/// merges use about 2.3 bp of the pool per pool-size merged: this allows that about four times a day.
#[constant]
pub const MERGE_LOSS_BUDGET_BPS: u64 = 10;

/// How fast a pool's loss budget refills: all of it per this many seconds, linearly.
#[constant]
pub const MERGE_LOSS_WINDOW_SECS: u64 = 86_400;

/// The loss budget's unit: parts per billion of the pool's assets (1 bp = 100,000).
#[constant]
pub const LOSS_PPB: u64 = 1_000_000_000;

/* ERRORS */

#[error_code]
pub enum PoolError {
    #[msg("Signer is not the config admin")]
    Unauthorized,
    #[msg("Signer is not the proposed admin")]
    NotPendingAdmin,
    #[msg("Signer is not the config resolver")]
    NotResolver,
    #[msg("Account is not a prediCt Market")]
    NotPredictMarket,
    #[msg("Market collateral is not CASH")]
    InvalidCollateral,
    #[msg("Mint does not match the market's outcome mint")]
    OutcomeMintMismatch,
    #[msg("Account is not the one the pool recorded")]
    AccountMismatch,
    #[msg("Account is not Vanna's USDC reserve")]
    InvalidVannaReserve,
    #[msg("Amount must be greater than zero")]
    ZeroAmount,
    #[msg("Deposit is too small to mint a share")]
    ZeroShares,
    #[msg("Pool has already been settled")]
    PoolSettled,
    #[msg("Pool has not been settled yet")]
    PoolNotSettled,
    #[msg("Market has been resolved; settle the pool instead")]
    MarketResolved,
    #[msg("Market has not been resolved yet")]
    MarketNotResolved,
    #[msg("Market account still exists; settle from it instead")]
    MarketStillOpen,
    #[msg("Market resolved to a non-binary payout, which the pool does not support")]
    UnsupportedOutcome,
    #[msg("Market's CASH vault belongs to a World Group; pass the Group")]
    MarketInGroup,
    #[msg("Group does not own the market's CASH vault")]
    GroupMismatch,
    #[msg("prediCt merge returned a different amount of CASH than it burned")]
    MergeAmountMismatch,
    #[msg("Swap is not an allowed Jupiter route")]
    SwapNotAllowed,
    #[msg("Swap accounts reach pool funds outside the swap")]
    InvalidSwapAccounts,
    #[msg("Swap moved funds other than it declared")]
    InvalidSwapResult,
    #[msg("Swap input does not match what the pool needs to convert")]
    SwapAmountMismatch,
    #[msg("Swap returned less than the pool accepts")]
    SwapBelowMinimum,
    #[msg("Swap loss tolerance exceeds the cap")]
    InvalidSwapPolicy,
    #[msg("Below-par merges have used up the pool's loss budget; it refills over a day")]
    LossBudgetExceeded,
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

#[event]
pub struct SwapPolicySet {
    pub keeper: Pubkey,
    pub max_swap_loss_bps: u16,
}

#[event]
pub struct ResolverSet {
    pub resolver: Pubkey,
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

/// A pool was created for `market` over Vanna's USDC reserve (Solidity: `PoolDeployed`).
#[event]
pub struct PoolCreated {
    pub pool: Pubkey,
    pub market: Pubkey,
    pub vanna_reserve: Pubkey,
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
pub struct MergeAndDeposit {
    pub pool: Pubkey,
    pub caller: Pubkey,
    /// Complete sets merged, `min(YES, NO, max_sets)`: the CASH swapped into USDC.
    pub complete_sets: u64,
    /// USDC the swap returned. `usdc_received - complete_sets` is what the merge gained (or lost) against par.
    pub usdc_received: u64,
    /// USDC supplied to Vanna: the swap's output plus any USDC that was idle in the pool.
    pub usdc_supplied: u64,
    /// CASH units the swap returned under par beyond the fee rounding every swap is forgiven, charged to the pool's loss
    /// budget. Zero for a merge at par or better.
    pub loss: u64,
    /// The pool's loss budget in use after this merge, in parts per billion of its assets.
    pub loss_budget_used_ppb: u64,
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
    /// USDC swapped into CASH to cover a shortfall of dangling tokens, and the CASH it returned; both zero when the
    /// dangling tokens covered the redemption.
    pub usdc_swapped: u64,
    pub cash_received: u64,
}

#[event]
pub struct PoolSettled {
    pub pool: Pubkey,
    pub yes_won: bool,
    /// True when the resolver settled a pool whose market account was already closed.
    pub by_resolver: bool,
}

#[event]
pub struct RedeemSettled {
    pub pool: Pubkey,
    pub is_yes: bool,
    pub caller: Pubkey,
    pub on_behalf: Pubkey,
    pub shares: u64,
    /// Outcome tokens paid out.
    pub tokens_out: u64,
    /// CASH paid out.
    pub cash_out: u64,
    /// USDC paid out.
    pub usdc_out: u64,
}

/* ACCOUNTS */

/// Program-wide configuration (`["config"]`). The admin only curates which World markets may get a pool and the swap
/// policy; it has no control over any pool's funds. The resolver can settle a pool only after World has closed the
/// pool's market account.
#[account]
#[derive(InitSpace)]
pub struct Config {
    pub admin: Pubkey,
    /// The key `accept_admin` hands the config to; `Pubkey::default()` while no handover is open. Proposing a key
    /// rather than setting it means a typo cannot hand the config to a key nobody holds.
    pub pending_admin: Pubkey,
    pub resolver: Pubkey,
    /// The only caller whose CASH -> USDC swaps may return less than par, by at most `max_swap_loss_bps`. Every
    /// other swap must be at par or better, so no caller can route pool funds through a venue it prices.
    pub keeper: Pubkey,
    pub max_swap_loss_bps: u16,
    pub bump: u8,
}

impl Config {
    /// Basis points of par a CASH -> USDC swap signed by `caller` may lose.
    pub fn swap_loss_bps(&self, caller: &Pubkey) -> u16 {
        if *caller == self.keeper {
            self.max_swap_loss_bps
        } else {
            0
        }
    }
}

/// Marks a World market as eligible for a pool (`["allowed_market", market]`). Closing it stops new pools; a pool that
/// exists keeps serving its holders.
#[account]
#[derive(InitSpace)]
pub struct AllowedMarket {
    pub market: Pubkey,
    pub bump: u8,
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, PartialEq, Eq, InitSpace, Debug)]
pub enum PoolStatus {
    /// The market is live: deposits, merges and par redemptions via `split` are available.
    Open,
    /// The market resolved. Split and merge are gone, so shares redeem against the snapshot winner.
    Settled { yes_won: bool },
}

/// What below-par merges have recently cost one pool, against `MERGE_LOSS_BUDGET_BPS`.
///
/// Each below-par merge adds `ceil(loss / assets)`, where `assets` is the pool's invested balance before the merge plus
/// the sets it merged. That is at most what the merge cost each holder as a fraction of their side, because every side
/// holds at least those assets. The total drains linearly, a whole budget per `MERGE_LOSS_WINDOW_SECS`, and a merge
/// that would take it over the budget is refused. So below-par merges cost a holder at most the budget at once plus
/// the refill since (never more than twice the budget within one window, and the budget per window over time),
/// however often the keeper merges and whatever it deposits itself.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Default, PartialEq, Eq, InitSpace, Debug)]
pub struct LossBudget {
    /// Budget in use as of `updated_at`, in parts per billion of the pool's assets.
    pub used_ppb: u64,
    pub updated_at: i64,
    /// Every CASH unit below-par merges have cost the pool, for monitoring.
    pub total_loss: u64,
}

impl LossBudget {
    /// `MERGE_LOSS_BUDGET_BPS` in parts per billion.
    pub const BUDGET_PPB: u64 = MERGE_LOSS_BUDGET_BPS * (LOSS_PPB / BASIS_POINTS);

    /// Budget in use at `now`: what was in use at `updated_at`, less what has refilled since.
    pub fn used_at(&self, now: i64) -> u64 {
        let elapsed = now.saturating_sub(self.updated_at).max(0) as u128;
        let refilled = Self::BUDGET_PPB as u128 * elapsed / MERGE_LOSS_WINDOW_SECS as u128;
        u64::try_from(refilled).map_or(0, |refilled| self.used_ppb.saturating_sub(refilled))
    }

    /// Counts a merge that lost `loss` CASH units below par in a pool holding `assets`, refusing it if the budget
    /// cannot cover it. Returns what the merge used; a refused merge leaves the budget as it was.
    pub fn charge(&mut self, loss: u64, assets: u64, now: i64) -> Result<u64> {
        require!(assets > 0, PoolError::MathOverflow);
        let charged = u64::try_from((loss as u128 * LOSS_PPB as u128).div_ceil(assets as u128))
            .map_err(|_| error!(PoolError::LossBudgetExceeded))?;
        let used = self.used_at(now).checked_add(charged).ok_or_else(|| error!(PoolError::LossBudgetExceeded))?;
        require!(used <= Self::BUDGET_PPB, PoolError::LossBudgetExceeded);
        self.used_ppb = used;
        self.updated_at = now;
        self.total_loss = self.total_loss.saturating_add(loss);
        Ok(charged)
    }
}

/// One pool per (World market, Vanna reserve) (`["pool", market, reserve]`), like the Solidity factory's one pool per
/// (`yieldVault`, `conditionId`). It holds the market's funds in associated token accounts it owns, so markets are
/// isolated physically: a pool can only ever move tokens out of its own accounts, and its stake in the shared Vanna
/// reserve is its own share balance. Every key below is recorded once at creation, as the Solidity pool's immutables,
/// so each instruction checks its accounts by key instead of deriving them again.
#[account]
#[derive(InitSpace)]
pub struct Pool {
    /// The prediCt Market account.
    pub market: Pubkey,
    /// Vanna's USDC reserve and the accounts `lender_supply` / `lender_redeem` need, read once at creation.
    pub vanna_reserve: Pubkey,
    pub vanna_protocol_config: Pubkey,
    pub vanna_liquidity_vault: Pubkey,
    pub vanna_share_mint: Pubkey,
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
    pub pool_usdc: Pubkey,
    pub pool_vanna_shares: Pubkey,
    pub status: PoolStatus,
    pub loss_budget: LossBudget,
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

    pub fn is_open(&self) -> bool {
        self.status == PoolStatus::Open
    }

    /// Signer seeds for the pool PDA. The caller keeps `bump` alive for as long as the seeds are used.
    pub fn seeds<'a>(&'a self, bump: &'a [u8; 1]) -> [&'a [u8]; 4] {
        [POOL_SEED, self.market.as_ref(), self.vanna_reserve.as_ref(), bump]
    }
}
