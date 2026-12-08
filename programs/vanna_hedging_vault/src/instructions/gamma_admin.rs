//! The admin's gamma vault instructions: create a vault per asset, change its caps, and the keeper's deposit switch.
use super::admin::MarketParams;
use crate::options::*;
use crate::phoenix::*;
use crate::state::*;
use crate::token::create_ata_idempotent;
use anchor_lang::prelude::*;
use anchor_spl::associated_token::{get_associated_token_address, AssociatedToken};
use anchor_spl::token::{Mint, Token};

impl GammaParams {
    /// Refuses settings past the program's ceilings (`state`), which hold whatever the admin key signs.
    pub fn validate(&self) -> Result<()> {
        require!(
            (MIN_CALL_COLLATERAL_BPS..=MAX_CALL_COLLATERAL_BPS).contains(&self.call_collateral_bps)
                && self.min_strike_bps > 0
                && self.min_strike_bps <= self.max_strike_bps
                && self.max_strike_bps <= MAX_STRIKE_BPS
                && self.max_expiry_secs > 0
                && self.max_expiry_secs <= MAX_GAMMA_EXPIRY_SECS
                && u128::from(self.min_premium_bps) < BPS_SCALE
                && self.option_band_bps <= MAX_OPTION_BAND_BPS
                && u128::from(self.min_idle_bps) <= BPS_SCALE
                && self.keeper_band_bps > 0
                && self.keeper_band_bps <= MAX_KEEPER_BAND_BPS
                && self.max_rebalance_usd <= MAX_REBALANCE_USD
                && self.margin_bps >= MIN_MARGIN_BPS,
            VaultError::InvalidParameter
        );
        Ok(())
    }
}

#[derive(Accounts)]
#[instruction(market: MarketParams, underlying: u8, params: GammaParams, authority_nonce: u64)]
pub struct CreateGammaVault<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    /// The asset the vault writes calls and holds the perp on: an SPL Token mint (the native mint for SOL), its seed.
    pub asset_mint: Box<Account<'info, Mint>>,
    #[account(
        init,
        payer = admin,
        space = 8 + GammaVault::INIT_SPACE,
        seeds = [GAMMA_VAULT_SEED, asset_mint.key().as_ref()],
        bump,
    )]
    pub gamma_vault: Box<Account<'info, GammaVault>>,
    /// CHECK: the vault's data-less authority PDA, under the admin's nonce.
    #[account(seeds = [AUTHORITY_SEED, gamma_vault.key().as_ref(), &authority_nonce.to_le_bytes()], bump)]
    pub authority: UncheckedAccount<'info>,
    #[account(
        init,
        payer = admin,
        seeds = [SHARE_MINT_SEED, gamma_vault.key().as_ref()],
        bump,
        mint::decimals = SHARE_DECIMALS,
        mint::authority = authority,
    )]
    pub share_mint: Box<Account<'info, Mint>>,
    #[account(address = config.usdc_mint)]
    pub usdc_mint: Box<Account<'info, Mint>>,
    #[account(address = config.phoenix_mint)]
    pub phoenix_mint: Box<Account<'info, Mint>>,
    /// CHECK: the authority's USDC account, created here.
    #[account(mut, address = get_associated_token_address(&authority.key(), &usdc_mint.key()))]
    pub vault_usdc: UncheckedAccount<'info>,
    /// CHECK: the authority's Phoenix-token account, created here.
    #[account(mut, address = get_associated_token_address(&authority.key(), &phoenix_mint.key()))]
    pub vault_phoenix: UncheckedAccount<'info>,
    /// CHECK: the authority's share account, created here: it holds the withdrawal queue's shares.
    #[account(mut, address = get_associated_token_address(&authority.key(), &share_mint.key()))]
    pub queue_shares: UncheckedAccount<'info>,
    /// CHECK: the authority's Phoenix trader account, registered here.
    #[account(mut, address = trader_account_address(&authority.key()))]
    pub trader_account: UncheckedAccount<'info>,
    /// CHECK: Phoenix.
    #[account(address = PHOENIX_PROGRAM_ID)]
    pub phoenix_program: UncheckedAccount<'info>,
    /// CHECK: Phoenix's log authority.
    #[account(address = PHOENIX_LOG_AUTHORITY)]
    pub log_authority: UncheckedAccount<'info>,
    /// CHECK: Phoenix's global configuration.
    #[account(mut, address = PHOENIX_GLOBAL_CONFIG)]
    pub global_config: UncheckedAccount<'info>,
    /// CHECK: the perp market's orderbook, checked against Phoenix's listing.
    #[account(owner = PHOENIX_PROGRAM_ID)]
    pub orderbook: UncheckedAccount<'info>,
    /// CHECK: the perp market's spline collection, checked against the orderbook.
    #[account(owner = PHOENIX_PROGRAM_ID)]
    pub spline_collection: UncheckedAccount<'info>,
    /// CHECK: Phoenix's perp asset map, where the market must be listed.
    #[account(address = config.perp_asset_map)]
    pub perp_asset_map: UncheckedAccount<'info>,
    /// CHECK: Vanna's options program.
    #[account(address = OPTIONS_PROGRAM_ID)]
    pub options_program: UncheckedAccount<'info>,
    /// CHECK: the options venue's configuration, where the underlying must be set.
    #[account(address = VENUE)]
    pub venue: UncheckedAccount<'info>,
    /// CHECK: the authority's position on the options venue, opened here.
    #[account(mut, address = position_address(&authority.key()))]
    pub options_position: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

/// Adds the gamma vault of an asset: its share mint, the authority's USDC, Phoenix-token and share accounts, its
/// Phoenix trader (which Phoenix must then onboard before it can trade) and its position on the options venue.
///
/// The perp market is checked against Phoenix's listing (orderbook, spline collection, tick and lot sizes) and the
/// underlying against the venue's (its Pyth feed set there; the venue uses the same USDC). The authority's address
/// takes the admin's `authority_nonce`, so nobody can register its Phoenix trader or open its options position first.
pub fn create_gamma_vault(
    ctx: Context<CreateGammaVault>,
    market: MarketParams,
    underlying: u8,
    params: GammaParams,
    authority_nonce: u64,
) -> Result<()> {
    let a = &ctx.accounts;
    a.config.require_admin(a.admin.key)?;
    params.validate()?;
    let asset_mint = a.asset_mint.key();
    require!(asset_mint != a.config.usdc_mint && asset_mint != a.config.phoenix_mint, VaultError::InvalidMint);
    require!(market.tick_size > 0, VaultError::InvalidParameter);
    let (orderbook, tick_size, base_lot_decimals) = market_listing(&a.perp_asset_map, market.asset_id)?;
    require!(
        a.orderbook.key() == orderbook
            && a.spline_collection.key() == spline_collection_address(&orderbook)
            && market.tick_size == tick_size
            && market.base_lot_decimals == base_lot_decimals,
        VaultError::InvalidPhoenixAccount
    );
    let venue = read_venue(&a.venue)?;
    venue.known_underlying(underlying)?;
    require_keys_eq!(venue.usdc_mint, a.config.usdc_mint, VaultError::InvalidOptionsAccount);

    let vault_key = a.gamma_vault.key();
    let authority = a.authority.key();
    let admin = a.admin.to_account_info();
    let authority_info = a.authority.to_account_info();
    let system_program = a.system_program.to_account_info();
    let token_program = a.token_program.to_account_info();
    let atas = [
        (a.vault_usdc.to_account_info(), a.usdc_mint.to_account_info()),
        (a.vault_phoenix.to_account_info(), a.phoenix_mint.to_account_info()),
        (a.queue_shares.to_account_info(), a.share_mint.to_account_info()),
    ];
    for (ata, mint) in &atas {
        create_ata_idempotent(&admin, ata, &authority_info, mint, &system_program, &token_program, &[])?;
    }
    register_trader(
        &a.phoenix_program,
        &a.log_authority,
        &a.global_config,
        &admin,
        &authority_info,
        &a.trader_account,
        &system_program,
        MAX_PHOENIX_POSITIONS,
    )?;
    let options = OptionsCpi {
        program: &a.options_program,
        venue: &a.venue,
        position: &a.options_position,
        authority: &authority_info,
    };
    options.open_position(&admin, &system_program)?;

    let vault = GammaVault {
        asset_mint,
        share_mint: a.share_mint.key(),
        authority,
        usdc_account: a.vault_usdc.key(),
        phoenix_account: a.vault_phoenix.key(),
        trader_account: a.trader_account.key(),
        options_position: a.options_position.key(),
        underlying,
        asset_id: market.asset_id,
        orderbook,
        spline_collection: a.spline_collection.key(),
        base_lot_decimals,
        tick_size,
        params,
        rebalance_window_start: 0,
        rebalance_window_usd: 0,
        queued_shares: 0,
        bump: ctx.bumps.gamma_vault,
        authority_nonce: authority_nonce.to_le_bytes(),
        authority_bump: ctx.bumps.authority,
    };
    emit!(GammaVaultCreated {
        gamma_vault: vault_key,
        asset_mint,
        share_mint: vault.share_mint,
        trader_account: vault.trader_account,
        options_position: vault.options_position,
        asset_id: market.asset_id,
        underlying,
    });
    ctx.accounts.gamma_vault.set_inner(vault);
    Ok(())
}

#[derive(Accounts)]
pub struct UpdateGammaVault<'info> {
    pub admin: Signer<'info>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut, seeds = [GAMMA_VAULT_SEED, gamma_vault.asset_mint.as_ref()], bump = gamma_vault.bump)]
    pub gamma_vault: Box<Account<'info, GammaVault>>,
}

pub fn update_gamma_vault(ctx: Context<UpdateGammaVault>, params: GammaParams) -> Result<()> {
    ctx.accounts.config.require_admin(ctx.accounts.admin.key)?;
    params.validate()?;
    let vault = &mut ctx.accounts.gamma_vault;
    vault.params = params;
    // A lowered cap takes effect at once.
    vault.rebalance_window_usd = vault.rebalance_window_usd.min(params.max_rebalance_usd);
    emit!(GammaVaultUpdated { gamma_vault: vault.key(), params });
    Ok(())
}

#[derive(Accounts)]
pub struct SetGammaDeposits<'info> {
    /// The keeper or the admin.
    pub signer: Signer<'info>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut, seeds = [GAMMA_VAULT_SEED, gamma_vault.asset_mint.as_ref()], bump = gamma_vault.bump)]
    pub gamma_vault: Box<Account<'info, GammaVault>>,
}

/// Opens or closes a gamma vault's deposits: the keeper closes them when premiums are too thin to be worth the risk.
pub fn set_gamma_deposits_open(ctx: Context<SetGammaDeposits>, open: bool) -> Result<()> {
    let signer = ctx.accounts.signer.key();
    ctx.accounts.config.require_keeper(&signer)?;
    let vault = &mut ctx.accounts.gamma_vault;
    vault.params.deposits_open = open;
    emit!(GammaDepositsSet { gamma_vault: vault.key(), open, by: signer });
    Ok(())
}
