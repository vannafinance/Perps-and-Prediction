//! The program's interface: its seeds and limits, its accounts (one `Config`, one `BasisVault` per asset), its errors
//! and its events. Vanna's oracle reads `BasisVault` at fixed offsets (`vanna_oracle::basis`), so a field or a variant
//! is only ever added at the end, as an error is.
use anchor_lang::prelude::*;

// ---------------------------------------------------------------- seeds and limits

#[constant]
pub const CONFIG_SEED: &[u8] = b"config";
#[constant]
pub const BASIS_VAULT_SEED: &[u8] = b"basis_vault";
/// Data-less PDA of a vault: the Phoenix trader authority, owner of the vault's token
/// accounts and the share mint's mint authority.
#[constant]
pub const AUTHORITY_SEED: &[u8] = b"authority";
#[constant]
pub const SHARE_MINT_SEED: &[u8] = b"share_mint";

/// Shares have 6 decimals, so the first deposit mints one share per dollar.
#[constant]
pub const SHARE_DECIMALS: u8 = 6;

/// Values are in USD with 6 decimals: the same unit as Phoenix quote lots and USDC atoms.
pub const USD_DECIMALS: u32 = 6;

pub const BPS_SCALE: u128 = 10_000;

/// Virtual shares and value added to the share price, so the first depositor gets one share
/// per dollar and nobody can inflate the price to round a later depositor down to zero.
pub const VIRTUAL_SHARES: u128 = 1_000_000;
pub const VIRTUAL_USD: u128 = 1_000_000;

/// Position slots reserved in the vault's Phoenix trader account. A vault trades one market.
pub const MAX_PHOENIX_POSITIONS: u64 = 2;

pub const NATIVE_SOL_DECIMALS: u8 = 9;

#[constant]
pub const NATIVE_MINT: Pubkey = pubkey!("So11111111111111111111111111111111111111112");

/// The only swap venue the vault authority will sign for: Jupiter v6.
#[constant]
pub const JUPITER_PROGRAM_ID: Pubkey = pubkey!("JUP6LkbZbjS1jKKwapdHNy74zcZ3tLUZoi5QNyVTaV4");

/// The tightest price band a vault may have: at zero, no order could fill and nobody could
/// leave.
#[constant]
pub const MIN_SLIPPAGE_BPS: u16 = 10;

/// The keeper's rebalancing bucket refills over this many seconds.
pub const REBALANCE_WINDOW_SECONDS: i64 = 86_400;
/// Ceilings the admin cannot raise past without a program upgrade, so neither the admin key
/// nor a keeper it appoints can turn `rebalance` into a drain (B-03): the keeper's band (its
/// swap and the vault's hedge each trade within it), the keeper's daily volume, and the
/// thinnest Phoenix margin a vault may run at.
#[constant]
pub const MAX_KEEPER_BAND_BPS: u16 = 50;
pub const MAX_REBALANCE_USD: u64 = 500_000_000_000;
#[constant]
pub const MIN_MARGIN_BPS: u16 = 1_000;

// ---------------------------------------------------------------- gamma vaults (short calls, long perp)

#[constant]
pub const GAMMA_VAULT_SEED: &[u8] = b"gamma_vault";
/// A holder's queued withdrawal from a gamma vault: `["withdrawal", gamma_vault, user]`.
#[constant]
pub const WITHDRAWAL_SEED: &[u8] = b"withdrawal";
/// Option series a gamma vault may hold at once: this week's and next week's while it rolls. Every valuation reads
/// each one, so this also bounds the accounts a deposit, a withdrawal and the oracle need.
pub const MAX_GAMMA_SERIES: usize = 2;
/// Ceilings on a gamma vault's settings that the admin cannot pass without a program upgrade:
/// - the collateral each written call keeps, in bps of spot (the venue asks for 25% at least);
/// - how far out of the money and how far out in time a call may be written;
/// - how far above the venue's mark the keeper may buy a call back.
#[constant]
pub const MIN_CALL_COLLATERAL_BPS: u16 = 2_500;
#[constant]
pub const MAX_CALL_COLLATERAL_BPS: u16 = 10_000;
#[constant]
pub const MAX_STRIKE_BPS: u16 = 5_000;
#[constant]
pub const MAX_GAMMA_EXPIRY_SECS: u32 = 8 * 86_400;
#[constant]
pub const MAX_OPTION_BAND_BPS: u16 = 2_000;
/// Vanna's options venue: its program and its configuration account, where a gamma vault writes its calls. In the
/// IDL for the deploy script; the program checks both against `vanna_options` itself.
#[constant]
pub const OPTIONS_PROGRAM: Pubkey = vanna_options::ID;
#[constant]
pub const OPTIONS_VENUE: Pubkey = vanna_options::state::VENUE;

// ---------------------------------------------------------------- accounts

/// Protocol-wide roles and the Phoenix accounts every vault shares.
#[account]
#[derive(InitSpace)]
pub struct Config {
    pub admin: Pubkey,
    /// The bot that reinvests funding and keeps each vault's margin near its target.
    pub keeper: Pubkey,
    pub usdc_mint: Pubkey,
    /// Phoenix's collateral token (PhUSD), minted 1:1 for USDC by Ember.
    pub phoenix_mint: Pubkey,
    pub perp_asset_map: Pubkey,
    pub withdraw_queue: Pubkey,
    /// Phoenix's token vault for `phoenix_mint`.
    pub global_vault: Pubkey,
    /// The swap venue every deposit buys the asset through and every withdrawal sells it
    /// through: Jupiter v6. The default key turns swaps off, which stops deposits and every
    /// withdrawal that has asset to sell.
    pub swap_program: Pubkey,
    pub paused: bool,
    pub bump: u8,
}

impl Config {
    pub fn require_admin(&self, signer: &Pubkey) -> Result<()> {
        require_keys_eq!(*signer, self.admin, VaultError::Unauthorized);
        Ok(())
    }

    pub fn require_keeper(&self, signer: &Pubkey) -> Result<()> {
        require!(*signer == self.keeper || *signer == self.admin, VaultError::Unauthorized);
        Ok(())
    }

    pub fn require_live(&self) -> Result<()> {
        require!(!self.paused, VaultError::Paused);
        Ok(())
    }
}

/// How a vault holds the asset it hedges.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, PartialEq, Eq, InitSpace)]
pub enum VaultKind {
    /// SOL: all of a USDC deposit buys SOL, which is Phoenix collateral itself (native SOL in
    /// the trader account) and backs a short of the same size. $1,500 in at $150: 10 SOL
    /// held, 10 SOL short.
    NativeSol,
    /// ETH and BTC: Phoenix only takes USDC and SOL as collateral, so the
    /// vault holds the asset as spot tokens and posts USDC as the short's margin. At 1x
    /// margin half of a deposit buys the asset: $35,000 in at $3,500 is 5 ETH held, 5 ETH
    /// short and $17,500 of margin.
    Spot,
}

/// One vault per asset. Depositors get the vault's shares; the vault holds the asset and an
/// equal short on Phoenix, so its value is flat in USD and it earns the funding longs pay
/// shorts. The share price is the vault's NAV over its supply. Phoenix fills market orders
/// in the same instruction, so every deposit and withdrawal settles at once and is priced
/// from the NAV before and after its own trade: each user carries their own trading cost.
#[account]
#[derive(InitSpace)]
pub struct BasisVault {
    pub kind: VaultKind,
    /// The asset; the native mint for the SOL vault.
    pub asset_mint: Pubkey,
    pub asset_decimals: u8,
    /// The asset's token program: always SPL Token (`create_vault` takes no other). The oracle reads it here.
    pub asset_token_program: Pubkey,
    pub share_mint: Pubkey,
    pub authority: Pubkey,
    /// The authority's token accounts; `asset_account` is unset for the SOL vault.
    pub usdc_account: Pubkey,
    pub phoenix_account: Pubkey,
    pub asset_account: Pubkey,
    pub trader_account: Pubkey,
    /// The Phoenix market the vault shorts.
    pub asset_id: u32,
    pub orderbook: Pubkey,
    pub spline_collection: Pubkey,
    /// Base lots per whole asset are `10^base_lot_decimals`.
    pub base_lot_decimals: u8,
    /// Quote lots per base lot per price tick.
    pub tick_size: u64,
    /// Max short notional (USD, 6 dp).
    pub max_position_usd: u64,
    /// Max asset the vault holds, in its smallest units. For the SOL vault this stays under
    /// the native SOL Phoenix counts as collateral per trader (500 SOL on mainnet).
    pub max_asset_units: u64,
    /// Max share of the Phoenix market's open interest the vault's short may be, in bps.
    /// Shorts earn funding only while longs outweigh them; a vault that is most of the short
    /// side pushes funding against itself.
    pub max_oi_share_bps: u16,
    /// Max value a single deposit may add (USD, 6 dp): large deposits come in parts the
    /// order book can take.
    pub max_deposit_usd: u64,
    /// Price band around Phoenix's mark price for the vault's orders and users' swaps.
    pub slippage_bps: u16,
    /// The keeper's own, tighter band for `rebalance`, where the keeper is the vault's
    /// counterparty.
    pub keeper_band_bps: u16,
    /// Max value the keeper may rebalance per `REBALANCE_WINDOW_SECONDS` (USD, 6 dp): what a
    /// stolen keeper key could cost the vault is at most the band on this.
    pub max_rebalance_usd: u64,
    /// The keeper's volume bucket: `rebalance_window_usd` was in use at
    /// `rebalance_window_start`, and it drains at `max_rebalance_usd` per
    /// `REBALANCE_WINDOW_SECONDS` since.
    pub rebalance_window_start: i64,
    pub rebalance_window_usd: u64,
    /// Phoenix effective collateral the vault keeps per dollar of short, in bps. Deposits
    /// and reinvesting may not take the vault below it.
    pub margin_bps: u16,
    /// USDC margin a deposit keeps per dollar of asset it buys, in bps: 10,000 (1x) splits a
    /// deposit half asset, half USDC. 0 for the SOL vault, whose SOL is its own margin.
    pub target_margin_bps: u16,
    pub deposits_open: bool,
    pub bump: u8,
    /// Part of the authority's address, picked by the admin at `create_vault` (little-endian
    /// u64), so nobody can claim the vault's Phoenix trader before the vault exists.
    pub authority_nonce: [u8; 8],
    pub authority_bump: u8,
}

impl BasisVault {
    pub fn authority_seeds<'a>(&'a self, basis_vault: &'a Pubkey) -> [&'a [u8]; 4] {
        [AUTHORITY_SEED, basis_vault.as_ref(), &self.authority_nonce, std::slice::from_ref(&self.authority_bump)]
    }
}

pub fn authority_address(basis_vault: &Pubkey, nonce: u64) -> (Pubkey, u8) {
    Pubkey::find_program_address(&[AUTHORITY_SEED, basis_vault.as_ref(), &nonce.to_le_bytes()], &crate::ID)
}

/// A gamma vault's settings: the admin's caps on what the keeper may do with the vault's money. Each is checked on
/// chain, so a stolen keeper key can only trade within them.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, Default, PartialEq, Eq, InitSpace)]
pub struct GammaParams {
    /// Most calls the vault may have written or be writing at once, in contracts (6 dp: 1,000,000 is one whole
    /// asset).
    pub max_calls: u64,
    /// USDC each written call keeps as collateral, in bps of spot: 4,000 posts $1,400 a call at $3,500, against the
    /// venue's 25% minimum, so a rally has room before the venue's 15% maintenance line.
    pub call_collateral_bps: u16,
    /// A call's strike must be this far above spot at least and at most, in bps: out of the money, near 0.33 delta.
    pub min_strike_bps: u16,
    pub max_strike_bps: u16,
    /// Latest expiry a call may have, in seconds from now: a weekly roll.
    pub max_expiry_secs: u32,
    /// Least premium a write may accept, in bps of spot per contract.
    pub min_premium_bps: u16,
    /// Most the keeper may offer to buy a call back, in bps above the venue's fresh mark.
    pub option_band_bps: u16,
    /// Idle USDC the vault keeps for instant withdrawals, in bps of its value: writing calls and funding Phoenix may
    /// not take it below this (on top of what queued withdrawals are owed).
    pub min_idle_bps: u16,
    /// Most one deposit may add, and most the vault may be worth after a deposit (USD, 6 dp).
    pub max_deposit_usd: u64,
    pub max_nav_usd: u64,
    /// The keeper's band around Phoenix's mark for the long perp, and the perp volume it may add per day (USD, 6 dp).
    pub keeper_band_bps: u16,
    pub max_rebalance_usd: u64,
    /// Phoenix effective collateral the vault keeps per dollar of perp, in bps: growing the long and taking USDC out
    /// of Phoenix may not take it below this.
    pub margin_bps: u16,
    pub deposits_open: bool,
}

/// One gamma vault per asset (SOL, ETH, BTC). Depositors get its shares for USDC, with no trade. The keeper writes
/// out-of-the-money weekly calls on Vanna's options venue (`vanna_options`) and holds a long perp on Phoenix against
/// them (about one perp for three calls): short gamma, paid by the premiums. The vault never holds the asset itself.
///
/// What a share is worth is the vault's value over its supply: its idle USDC, its Phoenix account and its options
/// position (escrowed USDC and the calls' collateral, less what buying the calls back would cost). Vanna's oracle reads
/// this account at fixed offsets (`vanna_oracle::gamma`), so a field is only ever added at the end.
#[account]
#[derive(InitSpace)]
pub struct GammaVault {
    /// The asset the calls and the perp are on; the vault's seed. Never held.
    pub asset_mint: Pubkey,
    pub share_mint: Pubkey,
    /// The data-less authority PDA: the Phoenix trader, the options position's owner, the share mint's authority.
    pub authority: Pubkey,
    /// The authority's USDC account: the vault's idle cash, where every options payout lands.
    pub usdc_account: Pubkey,
    pub phoenix_account: Pubkey,
    pub trader_account: Pubkey,
    /// The authority's position on the options venue.
    pub options_position: Pubkey,
    /// The asset's index on the options venue (its Pyth feed there).
    pub underlying: u8,
    /// The Phoenix market of the long perp.
    pub asset_id: u32,
    pub orderbook: Pubkey,
    pub spline_collection: Pubkey,
    pub base_lot_decimals: u8,
    pub tick_size: u64,
    pub params: GammaParams,
    /// The keeper's perp volume bucket, as `BasisVault`'s.
    pub rebalance_window_start: i64,
    pub rebalance_window_usd: u64,
    /// Shares waiting in the withdrawal queue: held in the authority's share account until paid.
    pub queued_shares: u64,
    pub bump: u8,
    pub authority_nonce: [u8; 8],
    pub authority_bump: u8,
}

impl GammaVault {
    pub fn authority_seeds<'a>(&'a self, gamma_vault: &'a Pubkey) -> [&'a [u8]; 4] {
        [AUTHORITY_SEED, gamma_vault.as_ref(), &self.authority_nonce, std::slice::from_ref(&self.authority_bump)]
    }
}

/// A holder's withdrawal waiting for cash: their shares sit in the vault authority's share account, still part of
/// the supply and still carrying the vault's gains and losses, until anyone pays them at the vault's value then.
#[account]
#[derive(InitSpace)]
pub struct WithdrawalRequest {
    pub gamma_vault: Pubkey,
    pub user: Pubkey,
    pub shares: u64,
    pub requested_at: i64,
    pub bump: u8,
}

// ---------------------------------------------------------------- errors

#[error_code]
pub enum VaultError {
    #[msg("Signer is not allowed to do this")]
    Unauthorized,
    #[msg("The protocol is paused")]
    Paused,
    #[msg("Deposits into this vault are closed")]
    DepositsClosed,
    #[msg("Amount must be greater than zero")]
    ZeroAmount,
    #[msg("Math overflow")]
    MathOverflow,
    #[msg("Division by zero")]
    DivisionByZero,
    #[msg("Mint does not match the vault")]
    InvalidMint,
    #[msg("Token account does not match the vault")]
    InvalidTokenAccount,
    #[msg("Phoenix account does not match the vault")]
    InvalidPhoenixAccount,
    #[msg("Phoenix trader index accounts are missing")]
    MissingPhoenixAccounts,
    #[msg("Phoenix instruction could not be built or read")]
    PhoenixInstruction,
    #[msg("Phoenix returned an unusable price")]
    InvalidPrice,
    #[msg("The vault's position would pass its cap")]
    MaxPositionReached,
    #[msg("The vault's short would pass its share of the market's open interest")]
    OpenInterestShareReached,
    #[msg("The deposit is larger than the vault takes at once")]
    DepositTooLarge,
    #[msg("The vault owes more than it holds: deposits would pay its debt")]
    VaultInsolvent,
    #[msg("The keeper's rebalancing would pass its daily limit")]
    RebalanceLimitReached,
    #[msg("The swap route is not a Jupiter route the vault can size")]
    UnsupportedRoute,
    #[msg("The vault's margin would fall below its target")]
    MarginTooThin,
    #[msg("Fewer shares than the minimum")]
    SharesTooLow,
    #[msg("Payout is below the minimum")]
    PayoutTooLow,
    #[msg("The deposit added no value")]
    NothingDeposited,
    #[msg("Phoenix lets nothing leave the vault right now")]
    NothingToWithdraw,
    #[msg("Not enough shares")]
    NotEnoughShares,
    #[msg("Trade price is outside the allowed band around the mark price")]
    PriceOutOfBand,
    #[msg("This vault kind does not take this account")]
    WrongVaultKind,
    #[msg("Swap accounts are missing or wrong")]
    InvalidSwapAccounts,
    #[msg("This deposit or withdrawal needs no swap")]
    SwapNotNeeded,
    #[msg("The swap did not spend the planned amount")]
    SwapAmountOff,
    #[msg("The swap paid less than the mark price allows")]
    SwapPriceTooLow,
    #[msg("The swap touched vault funds it was not given")]
    SwapMovedVaultFunds,
    #[msg("Invalid parameter")]
    InvalidParameter,
    #[msg("The swap filled so far above the mark that the mark is not the asset's price now")]
    SwapPriceTooHigh,
    #[msg("Phoenix's deposit cooldown is on: a deposit would hold every holder's USDC exit")]
    PhoenixDepositCooldown,
    #[msg("The vault holds a position on Phoenix: use withdraw")]
    PositionOpen,
    // Added with the gamma vaults: after every earlier variant, so existing error codes keep their numbers.
    #[msg("An option leg has no fresh mark, or waits for settlement: the vault cannot be priced now")]
    OptionMarkStale,
    #[msg("The vault's idle USDC cannot pay this now: queue the withdrawal")]
    NotEnoughIdle,
    #[msg("The series is not a call on the vault's asset within its strike and expiry limits")]
    SeriesNotAllowed,
    #[msg("The vault would write more calls than its cap")]
    TooManyCalls,
    #[msg("The vault would hold more option series than it may")]
    TooManySeries,
    #[msg("The premium is below the vault's floor")]
    PremiumTooLow,
    #[msg("The collateral is below what the vault keeps per call")]
    CollateralTooLow,
    #[msg("The perp long would pass the calls the vault has written, or turn short")]
    PerpOutOfRange,
    #[msg("Account is not the options venue's, or not the vault's position, series or price feed there")]
    InvalidOptionsAccount,
    #[msg("The vault holds an option leg it never opens")]
    UnexpectedOptionLeg,
    #[msg("The deposit would take the vault past its cap")]
    NavCapReached,
    #[msg("A written call costs the vault at most the collateral behind it: no more is paid to buy it back or added to it")]
    BeyondCollateral,
}

// ---------------------------------------------------------------- events

#[event]
pub struct VaultCreated {
    pub basis_vault: Pubkey,
    pub asset_mint: Pubkey,
    pub share_mint: Pubkey,
    pub trader_account: Pubkey,
    pub asset_id: u32,
}

#[event]
pub struct Deposited {
    pub basis_vault: Pubkey,
    pub user: Pubkey,
    pub usdc_amount: u64,
    /// The asset the deposit's USDC bought.
    pub asset_bought: u64,
    pub shares: u64,
    /// Value the deposit added after its own trade (USD, 6 dp).
    pub value_usd: u64,
    pub nav_before_usd: u64,
    /// The vault's position after the deposit, in base lots; negative is short.
    pub position_lots: i64,
}

#[event]
pub struct Withdrawn {
    pub basis_vault: Pubkey,
    pub user: Pubkey,
    pub shares: u64,
    /// What left the vault for the burned shares, at the mark price.
    pub payout_usd: u64,
    /// The leaver's part of the asset, sold for USDC.
    pub asset_sold: u64,
    /// The USDC the leaver received.
    pub usdc_out: u64,
    pub position_lots: i64,
}

#[event]
pub struct Rebalanced {
    pub basis_vault: Pubkey,
    /// True when funding USDC was reinvested into the asset.
    pub buy_asset: bool,
    pub asset_amount: u64,
    pub usdc_amount: u64,
    pub nav_before_usd: u64,
    pub nav_after_usd: u64,
    pub position_lots: i64,
}

#[event]
pub struct DepositsSet {
    pub basis_vault: Pubkey,
    pub open: bool,
    /// The keeper or the admin.
    pub by: Pubkey,
}

#[event]
pub struct Swapped {
    pub basis_vault: Pubkey,
    /// True when the vault sold USDC for the asset.
    pub sold_usdc: bool,
    pub spent: u64,
    pub received: u64,
}

/// The admin changed the roles, the swap venue or the pause.
#[event]
pub struct ConfigSet {
    pub admin: Pubkey,
    pub keeper: Pubkey,
    pub swap_program: Pubkey,
    pub paused: bool,
}

/// The admin changed a vault's caps and trading settings.
#[event]
pub struct VaultUpdated {
    pub basis_vault: Pubkey,
    pub params: crate::instructions::VaultParams,
}

// ---------------------------------------------------------------- gamma vault events

#[event]
pub struct GammaVaultCreated {
    pub gamma_vault: Pubkey,
    pub asset_mint: Pubkey,
    pub share_mint: Pubkey,
    pub trader_account: Pubkey,
    pub options_position: Pubkey,
    pub asset_id: u32,
    pub underlying: u8,
}

#[event]
pub struct GammaVaultUpdated {
    pub gamma_vault: Pubkey,
    pub params: GammaParams,
}

#[event]
pub struct GammaDepositsSet {
    pub gamma_vault: Pubkey,
    pub open: bool,
    pub by: Pubkey,
}

#[event]
pub struct GammaDeposited {
    pub gamma_vault: Pubkey,
    pub user: Pubkey,
    pub usdc_amount: u64,
    pub shares: u64,
    /// The vault's value a deposit is priced at (USD, 6 dp): calls at the venue's mark.
    pub nav_usd: u64,
}

#[event]
pub struct GammaWithdrawn {
    pub gamma_vault: Pubkey,
    pub user: Pubkey,
    pub shares: u64,
    pub usdc_out: u64,
    /// The vault's value a withdrawal is priced at (USD, 6 dp): calls at what buying them back would cost.
    pub nav_usd: u64,
    /// True when a queued withdrawal was paid.
    pub queued: bool,
}

#[event]
pub struct WithdrawalQueued {
    pub gamma_vault: Pubkey,
    pub user: Pubkey,
    pub shares: u64,
    pub queued_shares: u64,
}

#[event]
pub struct WithdrawalCancelled {
    pub gamma_vault: Pubkey,
    pub user: Pubkey,
    pub shares: u64,
}

#[event]
pub struct CallsWritten {
    pub gamma_vault: Pubkey,
    pub series: Pubkey,
    pub amount: u64,
    pub min_usdc: u64,
    pub collateral: u64,
    pub spot: u64,
}

#[event]
pub struct CallsCovered {
    pub gamma_vault: Pubkey,
    pub series: Pubkey,
    pub amount: u64,
    pub max_usdc: u64,
}

#[event]
pub struct CallCollateralAdded {
    pub gamma_vault: Pubkey,
    pub series: Pubkey,
    pub amount: u64,
}

#[event]
pub struct PerpHedged {
    pub gamma_vault: Pubkey,
    /// Base lots bought (positive) or sold (negative).
    pub lots: i64,
    pub position_lots: i64,
    /// The written calls, in base lots, the long may reach.
    pub call_lots: u64,
}

#[event]
pub struct PhoenixMarginMoved {
    pub gamma_vault: Pubkey,
    /// True when idle USDC went into Phoenix.
    pub into_phoenix: bool,
    pub amount: u64,
}
