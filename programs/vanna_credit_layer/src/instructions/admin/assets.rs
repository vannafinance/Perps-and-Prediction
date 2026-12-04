use crate::constants::*;
use crate::errors::VannaError;
use crate::events::*;
use crate::interface::{get_price, PriceQuery};
use crate::state::asset_config::AssetConfig;
use crate::state::margin_account::HELD_TOKEN_SLOTS;
use crate::state::protocol_config::ProtocolConfig;
use crate::token::screen_mint;
use anchor_lang::prelude::*;
use anchor_spl::token_interface::{Mint, TokenInterface};

#[derive(Accounts)]
pub struct AdminRegisterAsset<'info> {
    pub admin: Signer<'info>,
    #[account(mut)]
    pub payer: Signer<'info>,
    #[account(
        mut,
        seeds = [PROTOCOL_SEED],
        bump = protocol_config.bump,
        has_one = admin @ VannaError::Unauthorized
    )]
    pub protocol_config: Box<Account<'info, ProtocolConfig>>,
    #[account(mint::token_program = token_program)]
    pub underlying_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(
        init,
        payer = payer,
        space = 8 + AssetConfig::INIT_SPACE,
        seeds = [ASSET_SEED, underlying_mint.key().as_ref()],
        bump
    )]
    pub asset_config: Box<Account<'info, AssetConfig>>,
    /// CHECK: the agent that values this token; it must price it now.
    #[account(executable)]
    pub oracle: UncheckedAccount<'info>,
    pub token_program: Interface<'info, TokenInterface>,
    pub system_program: Program<'info, System>,
}

/// Registers a token: its settings, the oracle that prices it, and (for collateral) a place on the allow-list. The
/// mint is screened for issuer controls first, and the oracle must price one whole token now.
pub fn admin_register_asset<'info>(
    ctx: Context<'info, AdminRegisterAsset<'info>>,
    max_collateral_per_margin: u64,
    collateral_enabled: bool,
    accept_issuer_controls: bool,
    deposits_enabled: bool,
) -> Result<()> {
    let mint = &ctx.accounts.underlying_mint;
    screen_mint(&mint.to_account_info(), &ctx.accounts.token_program.key(), accept_issuer_controls)?;
    let protocol = &mut ctx.accounts.protocol_config;
    let asset_index = protocol.next_asset_index;
    // A margin's held-token bitmap names 256 assets: one registered past them could never be held.
    require!(asset_index < HELD_TOKEN_SLOTS, VannaError::TooManyAssets);
    protocol.next_asset_index = asset_index + 1;

    // A new account reads zero everywhere: only the fields with a value are written (`reserve` stays unset until
    // `admin_initialize_reserve`).
    let asset = &mut ctx.accounts.asset_config;
    asset.mint = mint.key();
    asset.token_program = ctx.accounts.token_program.key();
    asset.decimals = mint.decimals;
    asset.asset_index = asset_index;
    asset.max_collateral_per_margin = max_collateral_per_margin;
    asset.collateral_enabled = collateral_enabled;
    asset.deposits_enabled = deposits_enabled;
    asset.issuer_controls_accepted = accept_issuer_controls;
    asset.oracle = ctx.accounts.oracle.key();
    asset.bump = ctx.bumps.asset_config;

    // The oracle must price one whole token now, or nothing could ever be valued in it.
    let whole_token = 10u64.checked_pow(u32::from(asset.decimals)).ok_or(VannaError::MathOverflow)?;
    let answer =
        get_price(&ctx.accounts.oracle, ctx.remaining_accounts, &[PriceQuery::token(asset.mint, whole_token, false)])?;
    require!(answer[0].value > 0, VannaError::InvalidAgentAnswer);
    if collateral_enabled {
        protocol.allow_token(asset_index)?;
    }

    emit!(AssetRegistered {
        asset_config: asset.key(),
        mint: asset.mint,
        asset_index,
        oracle: asset.oracle,
        max_collateral_per_margin,
        collateral_enabled,
        deposits_enabled,
        timestamp: Clock::get()?.unix_timestamp,
    });
    Ok(())
}
