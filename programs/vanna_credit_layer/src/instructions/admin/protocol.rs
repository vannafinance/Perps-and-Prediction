//! The protocol's admin: `initialize_protocol` creates the config once, `admin_update_config` changes one setting at
//! a time (like Kamino's `update_lending_market`), and the admin hands over in two steps (propose with
//! `ConfigUpdate::ProposeAdmin`, then `authority_accept_admin`).
use crate::constants::*;
use crate::errors::VannaError;
use crate::events::*;
use crate::state::asset_config::AssetConfig;
use crate::state::integration::Integration;
use crate::state::margin_account::EMPTY_ASSET_INDEX;
use crate::state::protocol_config::{ConfigUpdate, OperatingMode, ProtocolConfig};
use crate::state::reserve::Reserve;
use crate::token::screen_mint;
use anchor_lang::prelude::*;
use anchor_spl::token_interface::Mint;

#[derive(Accounts)]
pub struct InitializeProtocol<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    pub admin: Signer<'info>,
    #[account(
        init,
        payer = payer,
        space = 8 + ProtocolConfig::INIT_SPACE,
        seeds = [PROTOCOL_SEED],
        bump
    )]
    pub protocol_config: Box<Account<'info, ProtocolConfig>>,
    /// Only the program's upgrade authority may initialize it, so nobody can take the config before the team does.
    #[account(
        seeds = [crate::ID.as_ref()],
        bump,
        seeds::program = anchor_lang::solana_program::bpf_loader_upgradeable::ID,
        constraint = program_data.upgrade_authority_address == Some(admin.key()) @ VannaError::Unauthorized
    )]
    pub program_data: Box<Account<'info, ProgramData>>,
    pub system_program: Program<'info, System>,
}

pub fn initialize_protocol(
    ctx: Context<InitializeProtocol>,
    treasury: Pubkey,
    max_assets_per_margin: u8,
    max_debts_per_margin: u8,
    max_tokens_per_margin: u8,
    health_line_bps: u16,
    borrow_line_bps: u16,
) -> Result<()> {
    let admin = ctx.accounts.admin.key();
    let config = &mut ctx.accounts.protocol_config;
    // A new account is zeroed: no pending admin, `OperatingMode::Normal`, no asset registered yet.
    config.admin = admin;
    config.bump = ctx.bumps.protocol_config;
    config.allowed_tokens = [EMPTY_ASSET_INDEX; MAX_ASSETS];
    config.set_treasury(treasury)?;
    config.set_margin_limits(max_assets_per_margin, max_debts_per_margin)?;
    config.set_token_limit(max_tokens_per_margin)?;
    // The borrow line first: the liquidation line must sit under it.
    config.set_borrow_line(borrow_line_bps)?;
    config.set_health_line(health_line_bps)?;

    emit!(ProtocolInitialized {
        admin,
        treasury,
        max_assets_per_margin,
        max_debts_per_margin,
        max_tokens_per_margin,
        health_line_bps,
        borrow_line_bps,
        timestamp: Clock::get()?.unix_timestamp,
    });
    Ok(())
}

#[derive(Accounts)]
pub struct AdminUpdateConfig<'info> {
    pub admin: Signer<'info>,
    #[account(
        mut,
        seeds = [PROTOCOL_SEED],
        bump = protocol_config.bump,
        has_one = admin @ VannaError::Unauthorized
    )]
    pub protocol_config: Box<Account<'info, ProtocolConfig>>,
    /// The asset an `AssetLimits`, `AssetDeposits` or `TokenAllowed` update changes.
    #[account(mut, seeds = [ASSET_SEED, asset_config.mint.as_ref()], bump = asset_config.bump)]
    pub asset_config: Option<Box<Account<'info, AssetConfig>>>,
    /// The pool a `Reserve` update changes.
    #[account(mut, seeds = [RESERVE_SEED, reserve.underlying_mint.as_ref()], bump = reserve.bump)]
    pub reserve: Option<Box<Account<'info, Reserve>>>,
    /// The integration an `IntegrationEnabled` update changes.
    #[account(mut, seeds = [INTEGRATION_SEED, integration.program_id.as_ref()], bump = integration.bump)]
    pub integration: Option<Box<Account<'info, Integration>>>,
    /// CHECK: the asset's mint, for a `TokenAllowed { allowed: true }` update; checked against the asset config there.
    pub mint: Option<UncheckedAccount<'info>>,
}

/// Changes one setting (`ConfigUpdate`) and emits `ConfigUpdated` with the account it changed (the default key for a
/// protocol-wide setting). Every earlier value is in an earlier event: `ProtocolInitialized`, `AssetRegistered`,
/// `ReserveInitialized`, `IntegrationRegistered` or a `ConfigUpdated`.
pub fn admin_update_config(ctx: Context<AdminUpdateConfig>, update: ConfigUpdate) -> Result<()> {
    let AdminUpdateConfig { protocol_config: config, asset_config, reserve, integration, mint, .. } = ctx.accounts;
    let now = Clock::get()?.unix_timestamp;
    let missing = || error!(VannaError::MissingConfigAccount);
    let mut target = Pubkey::default();
    match update {
        ConfigUpdate::MarginLimits { max_assets, max_debts } => config.set_margin_limits(max_assets, max_debts)?,
        ConfigUpdate::TokenLimit { max_tokens } => config.set_token_limit(max_tokens)?,
        ConfigUpdate::HealthLine { bps } => config.set_health_line(bps)?,
        ConfigUpdate::BorrowLine { bps } => config.set_borrow_line(bps)?,
        ConfigUpdate::OperatingMode { mode } => {
            OperatingMode::from_u8(mode).ok_or(VannaError::InvalidOperatingMode)?;
            config.operating_mode = mode;
        }
        ConfigUpdate::Treasury { treasury } => config.set_treasury(treasury)?,
        ConfigUpdate::ProposeAdmin { admin } => config.pending_admin = admin,
        ConfigUpdate::AssetLimits { max_collateral_per_margin, collateral_enabled } => {
            let asset = asset_config.as_mut().ok_or_else(missing)?;
            target = asset.key();
            asset.max_collateral_per_margin = max_collateral_per_margin;
            asset.collateral_enabled = collateral_enabled;
        }
        ConfigUpdate::AssetDeposits { enabled } => {
            let asset = asset_config.as_mut().ok_or_else(missing)?;
            target = asset.key();
            asset.deposits_enabled = enabled;
        }
        ConfigUpdate::TokenAllowed { allowed: false } => {
            let asset = asset_config.as_ref().ok_or_else(missing)?;
            target = asset.key();
            config.disallow_token(asset.asset_index);
        }
        ConfigUpdate::TokenAllowed { allowed: true } => {
            let asset = asset_config.as_ref().ok_or_else(missing)?;
            target = asset.key();
            // A Token-2022 mint can be closed and created again at the same address with other extensions, so a token
            // coming back on the allow-list has its mint screened again.
            let mint = mint.as_ref().ok_or_else(missing)?;
            require_keys_eq!(mint.key(), asset.mint, VannaError::InvalidMint);
            require_keys_eq!(*mint.owner, asset.token_program, VannaError::InvalidMint);
            let decimals = Mint::try_deserialize(&mut &mint.try_borrow_data()?[..])?.decimals;
            require!(decimals == asset.decimals, VannaError::InvalidMint);
            screen_mint(mint, &asset.token_program, asset.issuer_controls_accepted)?;
            config.allow_token(asset.asset_index)?;
        }
        ConfigUpdate::Reserve { rate_curve, reserve_factor_bps, supply_cap, borrow_cap, status } => {
            let reserve = reserve.as_mut().ok_or_else(missing)?;
            target = reserve.key();
            // Interest so far accrues at the old settings.
            reserve.accrue_interest(now)?;
            reserve.configure(rate_curve, reserve_factor_bps, supply_cap, borrow_cap, status)?;
        }
        ConfigUpdate::IntegrationEnabled { enabled } => {
            let integration = integration.as_mut().ok_or_else(missing)?;
            target = integration.key();
            integration.enabled = enabled;
        }
    }
    emit!(ConfigUpdated { update, target, timestamp: now });
    Ok(())
}

#[derive(Accounts)]
pub struct AuthorityAcceptAdmin<'info> {
    pub pending_admin: Signer<'info>,
    #[account(
        mut,
        seeds = [PROTOCOL_SEED],
        bump = protocol_config.bump,
        has_one = pending_admin @ VannaError::InvalidPendingAdmin
    )]
    pub protocol_config: Box<Account<'info, ProtocolConfig>>,
}

/// The second step of the handover: the key `ConfigUpdate::ProposeAdmin` named signs and becomes the admin, so the
/// admin can never move to a key nobody holds.
pub fn authority_accept_admin(ctx: Context<AuthorityAcceptAdmin>) -> Result<()> {
    let config = &mut ctx.accounts.protocol_config;
    let previous_admin = config.admin;
    config.admin = config.pending_admin;
    config.pending_admin = Pubkey::default();
    emit!(AdminAccepted { previous_admin, new_admin: config.admin, timestamp: Clock::get()?.unix_timestamp });
    Ok(())
}
