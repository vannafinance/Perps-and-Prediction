//! Vanna's errors. The IDL carries each code, name and message, so the scripts and the web app decode them from
//! there.
use anchor_lang::prelude::*;

#[error_code]
pub enum VannaError {
    #[msg("Signer is not authorized to perform this action")]
    Unauthorized,
    #[msg("Signer is not the pending admin")]
    InvalidPendingAdmin,
    #[msg("Treasury cannot be the zero address")]
    InvalidTreasury,
    #[msg("Operating mode value is not a recognized mode")]
    InvalidOperatingMode,
    #[msg("This action is paused by the current protocol operating mode")]
    ProtocolActionPaused,
    #[msg("This action is not allowed by the current reserve status")]
    InvalidReserveStatus,
    #[msg("Account did not derive from the expected PDA seeds")]
    InvalidPda,
    #[msg("Account bump does not match the stored canonical bump")]
    InvalidBump,
    #[msg("Mint does not match the expected asset mint")]
    InvalidMint,
    #[msg("Token account is not the expected vault (the pool's liquidity vault or the margin's token account)")]
    InvalidVault,
    #[msg("Token-2022 mint extension is not supported in this release")]
    UnsupportedTokenExtension,
    #[msg("Asset is not on Vanna's allowed token list")]
    AssetNotCollateralEnabled,
    #[msg("Reserve supply cap exceeded")]
    SupplyCapExceeded,
    #[msg("Reserve borrow cap exceeded")]
    BorrowCapExceeded,
    #[msg("Reserve does not have enough available liquidity")]
    InsufficientLiquidity,
    #[msg("The margin's vault holds less than this amount")]
    InsufficientCollateral,
    #[msg("Lender does not have enough shares")]
    InsufficientShares,
    #[msg("Actual result exceeded the caller's slippage bound")]
    SlippageExceeded,
    #[msg("A limit is full: the allow-list, the margin's debts, or the 256 assets that can be registered")]
    TooManyAssets,
    #[msg("Asset index is already present in the canonical active list")]
    DuplicateAssetIndex,
    #[msg("Position accounts are missing, out of order, or not this margin's")]
    IncompletePositionAccounts,
    #[msg("Oracle price update is older than the configured maximum age")]
    StalePrice,
    #[msg("Oracle price confidence interval is wider than the configured maximum")]
    ConfidenceTooWide,
    #[msg("Projected borrow health factor would fall below the required minimum")]
    HealthFactorTooLow,
    #[msg("Margin account is healthy and is not eligible for liquidation")]
    PositionHealthy,
    #[msg("Margin account still has outstanding debt")]
    OutstandingDebt,
    #[msg("Arithmetic overflow")]
    MathOverflow,
    #[msg("Arithmetic underflow")]
    MathUnderflow,
    #[msg("Division by zero")]
    DivisionByZero,
    #[msg("Clock timestamp moved backwards relative to stored state")]
    TimestampRegression,
    #[msg("Reserve vault/share-mint accounting invariant failed")]
    VaultAccountingInvariantFailed,
    #[msg("Amount must be greater than zero")]
    ZeroAmount,
    #[msg("Risk parameter configuration is invalid")]
    InvalidRiskParameters,
    #[msg("Interest-rate model configuration is invalid")]
    InvalidRateModel,
    #[msg("Requested amount is below the required initial supply floor")]
    BelowMinimumInitialSupply,
    #[msg("Collateral vault still holds a raw token balance")]
    NonEmptyVault,
    #[msg("External program integration is disabled")]
    IntegrationDisabled,
    #[msg("This external call is not allowed")]
    CallNotAllowed,
    #[msg("External call accounts do not match the roles the validator's permit requires")]
    InvalidCallAccounts,
    #[msg("External call left a margin vault in an invalid state")]
    InvalidCallResult,
    #[msg("Oracle price is too far from its TWAP")]
    PriceTooDivergentFromTwap,
    #[msg("Agent accounts are missing, out of place or not the registered agent")]
    InvalidAgentAccounts,
    #[msg("Agent answer is inconsistent with the call it was asked about")]
    InvalidAgentAnswer,
    #[msg("Account is not Vanna's protocol config")]
    NotProtocolConfig,
    #[msg("Pass the empty vault or debt position to close")]
    NothingToReclaim,
    #[msg("External call spent more from a margin vault than its permit allows")]
    SpendLimitExceeded,
    #[msg("The mint's issuer can freeze, seize, pause, close or reprice it; register it with accept_issuer_controls")]
    IssuerControlsNotAccepted,
    #[msg("The margin would hold more tokens than the protocol's per-margin limit; empty one of its vaults first")]
    TooManyTokensHeld,
    #[msg("Each line is from 10,500 to 20,000 bps (1.05 to 2.0), and the borrow line sits above the liquidation line")]
    InvalidHealthLine,
    #[msg("This token only enters a margin through a farm; it cannot be deposited directly")]
    DepositsDisabled,
    #[msg("A liquidation account (mint, token program, reserve vault or the liquidator's token account) is missing")]
    MissingLiquidationAccount,
    #[msg("A token the margin holds has no price, so the margin cannot be valued for a close-out")]
    UnpricedCollateral,
    #[msg("This update changes an asset, a pool or an integration: pass its account")]
    MissingConfigAccount,
    // Added with the perps venue (Phoenix): after every earlier variant, so existing error codes keep their numbers.
    #[msg("The venue account is missing, or is not the registered venue for this program")]
    InvalidVenueAccount,
    #[msg("A margin may hold at most MAX_VENUE_POSITIONS (5) futures positions open at its venue")]
    TooManyVenuePositions,
    #[msg("The integration is switched off: a venue call may only reduce the margin's exposure")]
    VenueExposureIncreased,
    #[msg("The margin still has futures positions open at its venue: liquidate the venue first")]
    VenuePositionsOpen,
    #[msg("The margin has no account at its venue")]
    VenueNotActive,
    #[msg("The margin still has an account at its venue: close it first")]
    VenueOpen,
    #[msg("Closing the venue would leave a solvent margin owing more than it holds")]
    VenueLiquidationCreatesBadDebt,
    #[msg("Pass between one and MAX_VENUE_LIQUIDATION_CALLS venue calls")]
    InvalidVenueCalls,
    #[msg("The venue account's equity no longer covers the initial margin of its positions at each market's cap")]
    VenueLeverageTooHigh,
    #[msg("A venue liquidation's closes gave up more than the band allows")]
    VenueCloseOutsideBand,
}
