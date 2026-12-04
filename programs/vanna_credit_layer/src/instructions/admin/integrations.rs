use crate::constants::*;
use crate::errors::VannaError;
use crate::events::*;
use crate::state::integration::Integration;
use crate::state::protocol_config::ProtocolConfig;
use anchor_lang::prelude::*;

#[derive(Accounts)]
pub struct AdminRegisterIntegration<'info> {
    pub admin: Signer<'info>,
    #[account(mut)]
    pub payer: Signer<'info>,
    #[account(seeds = [PROTOCOL_SEED], bump = protocol_config.bump, has_one = admin @ VannaError::Unauthorized)]
    pub protocol_config: Box<Account<'info, ProtocolConfig>>,
    /// CHECK: the external program being whitelisted; only its key is stored.
    #[account(executable)]
    pub target_program: UncheckedAccount<'info>,
    /// CHECK: the agent that reviews calls to it; only its key is stored.
    #[account(executable)]
    pub validator: UncheckedAccount<'info>,
    #[account(
        init,
        payer = payer,
        space = 8 + Integration::INIT_SPACE,
        seeds = [INTEGRATION_SEED, target_program.key().as_ref()],
        bump
    )]
    pub integration: Box<Account<'info, Integration>>,
    pub system_program: Program<'info, System>,
}

/// Programs a margin must never sign calls into: Vanna itself, and the token, System and associated-token programs,
/// which would move or re-own its vaults directly instead of through a protocol whose calls a validator reviews.
const NEVER_INTEGRATIONS: [Pubkey; 4] = [
    anchor_spl::token::ID,
    anchor_spl::token_2022::ID,
    anchor_lang::system_program::ID,
    anchor_spl::associated_token::ID,
];

/// Allows an external program for `margin_execute`: the program and the validator that reviews every call to it,
/// switched on. `admin_update_config` switches it off and on again.
pub fn admin_register_integration(ctx: Context<AdminRegisterIntegration>) -> Result<()> {
    let target = ctx.accounts.target_program.key();
    let validator = ctx.accounts.validator.key();
    require!(
        target != crate::ID && target != validator && !NEVER_INTEGRATIONS.contains(&target),
        VannaError::CallNotAllowed
    );
    // A new account reads zero everywhere: only the fields with a value are written.
    let integration = &mut ctx.accounts.integration;
    integration.program_id = target;
    integration.validator = validator;
    integration.enabled = true;
    integration.bump = ctx.bumps.integration;

    emit!(IntegrationRegistered {
        integration: integration.key(),
        program_id: target,
        validator,
        timestamp: Clock::get()?.unix_timestamp,
    });
    Ok(())
}
