//! The perps venue (Phoenix): an integration the admin marks as the venue, with the oracle that values a margin's
//! account there and the token it pays out in. Registered once.
use crate::constants::*;
use crate::errors::VannaError;
use crate::events::*;
use crate::state::asset_config::AssetConfig;
use crate::state::integration::Integration;
use crate::state::protocol_config::ProtocolConfig;
use crate::state::venue::Venue;
use anchor_lang::prelude::*;

#[derive(Accounts)]
pub struct AdminRegisterVenue<'info> {
    pub admin: Signer<'info>,
    #[account(mut)]
    pub payer: Signer<'info>,
    #[account(seeds = [PROTOCOL_SEED], bump = protocol_config.bump, has_one = admin @ VannaError::Unauthorized)]
    pub protocol_config: Box<Account<'info, ProtocolConfig>>,
    /// The venue program's integration, registered first with its validator.
    #[account(mut, seeds = [INTEGRATION_SEED, integration.program_id.as_ref()], bump = integration.bump)]
    pub integration: Box<Account<'info, Integration>>,
    /// CHECK: the oracle that values a margin's account at the venue; only its key is stored.
    #[account(executable)]
    pub oracle: UncheckedAccount<'info>,
    /// The token the venue pays a withdrawal in.
    #[account(seeds = [ASSET_SEED, collateral_asset.mint.as_ref()], bump = collateral_asset.bump)]
    pub collateral_asset: Box<Account<'info, AssetConfig>>,
    #[account(init, payer = payer, space = 8 + Venue::INIT_SPACE, seeds = [VENUE_SEED], bump)]
    pub venue: Box<Account<'info, Venue>>,
    pub system_program: Program<'info, System>,
}

/// Makes a registered integration the perps venue. Its collateral token must be on the allow-list, so what a
/// liquidation withdraws from the venue counts and is seized like any token.
pub fn admin_register_venue(ctx: Context<AdminRegisterVenue>) -> Result<()> {
    let program_id = ctx.accounts.integration.program_id;
    let oracle = ctx.accounts.oracle.key();
    let asset = &ctx.accounts.collateral_asset;
    require!(
        oracle != crate::ID && oracle != program_id && oracle != ctx.accounts.integration.validator,
        VannaError::InvalidVenueAccount
    );
    require!(
        asset.collateral_enabled && ctx.accounts.protocol_config.is_allowed_token(asset.asset_index),
        VannaError::AssetNotCollateralEnabled
    );

    ctx.accounts.integration.is_venue = true;
    let venue = &mut ctx.accounts.venue;
    venue.program_id = program_id;
    venue.oracle = oracle;
    venue.collateral_mint = asset.mint;
    venue.bump = ctx.bumps.venue;

    emit!(VenueRegistered {
        venue: venue.key(),
        program_id,
        oracle,
        collateral_mint: asset.mint,
        timestamp: Clock::get()?.unix_timestamp,
    });
    Ok(())
}
