//! Users' gamma vault instructions: deposit USDC for shares (no trade), withdraw shares for idle USDC at once, or queue
//! the withdrawal for cash that is not idle yet (the calls' collateral, paid back when they settle), and a price-free
//! exit for when the vault holds nothing on either venue.
//!
//! `gti` and `atb` are how many of Phoenix's global trader index and active trader buffer accounts lead
//! `remaining_accounts`; the series of every leg the vault's options position holds follow them.
use super::gamma_core::*;
use crate::math::*;
use crate::phoenix::phoenix_holdings;
use crate::state::*;
use crate::token::*;
use anchor_lang::prelude::*;
use anchor_spl::associated_token::{get_associated_token_address, AssociatedToken};
use anchor_spl::token::{Token, TokenAccount};

// ---------------------------------------------------------------- deposit

#[derive(Accounts)]
pub struct GammaDeposit<'info> {
    #[account(mut)]
    pub user: Signer<'info>,
    pub core: GammaCore<'info>,
    /// CHECK: the user's share account (their associated token account), created if missing.
    #[account(mut, address = get_associated_token_address(user.key, &core.share_mint.key()))]
    pub user_shares: UncheckedAccount<'info>,
    #[account(mut, token::mint = core.usdc_mint, token::authority = user)]
    pub user_usdc: Box<Account<'info, TokenAccount>>,
    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

/// Deposits `usdc_amount` of USDC and mints shares for it at the vault's entry value (its calls at the venue's mark):
/// the USDC stays idle until the keeper writes calls with it. Nothing trades.
///
/// Refused while the vault is paused or its deposits closed, while any call has no fresh mark, and while the vault owes
/// more than it holds. One deposit adds at most `max_deposit_usd`, and the vault may be worth at most `max_nav_usd`.
pub fn gamma_deposit<'info>(
    ctx: Context<'info, GammaDeposit<'info>>,
    gti: u8,
    atb: u8,
    usdc_amount: u64,
    min_shares: u64,
) -> Result<()> {
    let a = &ctx.accounts;
    let core = &a.core;
    let params = core.gamma_vault.params;
    core.config.require_live()?;
    require!(params.deposits_open, VaultError::DepositsClosed);
    require!(usdc_amount > 0, VaultError::ZeroAmount);
    require!(usdc_amount <= params.max_deposit_usd, VaultError::DepositTooLarge);

    let token_program = a.token_program.to_account_info();
    let system_program = a.system_program.to_account_info();
    let trader = core.trader(ctx.remaining_accounts, gti, atb, &token_program, &system_program, &[])?;
    let now = Clock::get()?.unix_timestamp;
    let nav = core.nav(&trader, after_index(ctx.remaining_accounts, gti, atb), now, false)?;
    // A vault that owes more than it holds would spend the deposit on its debt.
    require!(nav.entry > 0 || nav.supply == 0, VaultError::VaultInsolvent);
    require!(nav.entry + u128::from(usdc_amount) <= u128::from(params.max_nav_usd), VaultError::NavCapReached);
    let shares = to_u64(shares_for_value(u128::from(usdc_amount), nav.entry, nav.supply)?)?;
    require!(shares > 0 && shares >= min_shares, VaultError::SharesTooLow);

    let user = a.user.to_account_info();
    let authority = core.authority.to_account_info();
    let share_mint = core.share_mint.to_account_info();
    let user_shares = a.user_shares.to_account_info();
    transfer(a.user_usdc.as_ref().as_ref(), &core.vault_usdc, &user, usdc_amount, &[])?;
    create_ata_idempotent(&user, &user_shares, &user, &share_mint, &system_program, &token_program, &[])?;
    let vault_key = core.gamma_vault.key();
    let seeds = core.gamma_vault.authority_seeds(&vault_key);
    mint_to(&share_mint, &user_shares, &authority, shares, &[&seeds])?;
    emit!(GammaDeposited { gamma_vault: vault_key, user: a.user.key(), usdc_amount, shares, nav_usd: to_u64(nav.entry)? });
    Ok(())
}

// ---------------------------------------------------------------- withdraw

#[derive(Accounts)]
pub struct GammaWithdraw<'info> {
    pub user: Signer<'info>,
    pub core: GammaCore<'info>,
    #[account(mut, associated_token::mint = core.share_mint, associated_token::authority = user)]
    pub user_shares: Box<Account<'info, TokenAccount>>,
    #[account(mut, token::mint = core.usdc_mint, token::authority = user)]
    pub user_usdc: Box<Account<'info, TokenAccount>>,
    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
}

/// Burns `shares` and pays their part of the vault, at its exit value (its calls at what buying them back would
/// cost), from idle USDC. Only idle USDC beyond what the withdrawal queue is owed pays: when that is not enough, the
/// holder queues the withdrawal (`request_gamma_withdrawal`) and is paid when the calls settle.
///
/// Refused while any call has no fresh mark. Never refused for the pause: holders can always leave.
pub fn gamma_withdraw<'info>(
    ctx: Context<'info, GammaWithdraw<'info>>,
    gti: u8,
    atb: u8,
    shares: u64,
    min_usdc_out: u64,
) -> Result<()> {
    let a = &ctx.accounts;
    let core = &a.core;
    require!(shares > 0, VaultError::ZeroAmount);
    require!(shares <= a.user_shares.amount, VaultError::NotEnoughShares);
    let token_program = a.token_program.to_account_info();
    let system_program = a.system_program.to_account_info();
    let trader = core.trader(ctx.remaining_accounts, gti, atb, &token_program, &system_program, &[])?;
    let now = Clock::get()?.unix_timestamp;
    let nav = core.nav(&trader, after_index(ctx.remaining_accounts, gti, atb), now, false)?;
    let payout = withdrawal_payout(nav.exit, nav.exit, shares, nav.supply)?;
    require!(payout <= nav.free_idle(core.gamma_vault.queued_shares)?, VaultError::NotEnoughIdle);
    let usdc_out = to_u64(payout)?;
    require!(usdc_out > 0, VaultError::NothingToWithdraw);
    require!(usdc_out >= min_usdc_out, VaultError::PayoutTooLow);

    let user = a.user.to_account_info();
    let authority = core.authority.to_account_info();
    let vault_key = core.gamma_vault.key();
    let seeds = core.gamma_vault.authority_seeds(&vault_key);
    burn(&core.share_mint.to_account_info(), &a.user_shares.to_account_info(), &user, shares, &[])?;
    transfer(&core.vault_usdc, a.user_usdc.as_ref().as_ref(), &authority, usdc_out, &[&seeds])?;
    emit!(GammaWithdrawn {
        gamma_vault: vault_key,
        user: a.user.key(),
        shares,
        usdc_out,
        nav_usd: to_u64(nav.exit)?,
        queued: false,
    });
    Ok(())
}

// ---------------------------------------------------------------- the withdrawal queue

#[derive(Accounts)]
pub struct RequestGammaWithdrawal<'info> {
    #[account(mut)]
    pub user: Signer<'info>,
    #[account(mut, seeds = [GAMMA_VAULT_SEED, gamma_vault.asset_mint.as_ref()], bump = gamma_vault.bump)]
    pub gamma_vault: Box<Account<'info, GammaVault>>,
    #[account(mut, associated_token::mint = gamma_vault.share_mint, associated_token::authority = user)]
    pub user_shares: Box<Account<'info, TokenAccount>>,
    #[account(
        mut,
        associated_token::mint = gamma_vault.share_mint,
        associated_token::authority = gamma_vault.authority,
    )]
    pub queue_shares: Box<Account<'info, TokenAccount>>,
    #[account(
        init,
        payer = user,
        space = 8 + WithdrawalRequest::INIT_SPACE,
        seeds = [WITHDRAWAL_SEED, gamma_vault.key().as_ref(), user.key().as_ref()],
        bump,
    )]
    pub request: Box<Account<'info, WithdrawalRequest>>,
    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
}

/// Queues `shares` for withdrawal: they move into the vault authority's share account and stay in the supply, so they
/// keep their part of the vault's gains and losses until paid. From then on the vault keeps idle USDC for them first:
/// neither an instant withdrawal nor the keeper may take it. Anyone may pay a request (`claim_gamma_withdrawal`) once
/// there is idle USDC; the holder may take the shares back until then (`cancel_gamma_withdrawal`). One request per
/// holder per vault at a time.
pub fn request_gamma_withdrawal(ctx: Context<RequestGammaWithdrawal>, shares: u64) -> Result<()> {
    let a = &ctx.accounts;
    require!(shares > 0, VaultError::ZeroAmount);
    require!(shares <= a.user_shares.amount, VaultError::NotEnoughShares);
    let user = a.user.to_account_info();
    transfer(&a.user_shares.to_account_info(), &a.queue_shares.to_account_info(), &user, shares, &[])?;
    let vault_key = a.gamma_vault.key();
    let user_key = a.user.key();
    let request = WithdrawalRequest {
        gamma_vault: vault_key,
        user: user_key,
        shares,
        requested_at: Clock::get()?.unix_timestamp,
        bump: ctx.bumps.request,
    };
    ctx.accounts.request.set_inner(request);
    let vault = &mut ctx.accounts.gamma_vault;
    vault.queued_shares = vault.queued_shares.checked_add(shares).ok_or(VaultError::MathOverflow)?;
    emit!(WithdrawalQueued { gamma_vault: vault_key, user: user_key, shares, queued_shares: vault.queued_shares });
    Ok(())
}

#[derive(Accounts)]
pub struct ClaimGammaWithdrawal<'info> {
    /// Anyone: the payout goes to the holder.
    pub caller: Signer<'info>,
    pub core: GammaCore<'info>,
    #[account(
        mut,
        seeds = [WITHDRAWAL_SEED, core.gamma_vault.key().as_ref(), request.user.as_ref()],
        bump = request.bump,
        has_one = user,
    )]
    pub request: Box<Account<'info, WithdrawalRequest>>,
    /// CHECK: the holder, paid the request's rent back when it is paid in full.
    #[account(mut)]
    pub user: UncheckedAccount<'info>,
    /// CHECK: the holder's USDC account (their associated token account), which must exist.
    #[account(mut, address = get_associated_token_address(&request.user, &core.usdc_mint.key()))]
    pub user_usdc: UncheckedAccount<'info>,
    #[account(
        mut,
        associated_token::mint = core.share_mint,
        associated_token::authority = core.authority,
    )]
    pub queue_shares: Box<Account<'info, TokenAccount>>,
    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
}

/// Pays a queued withdrawal at the vault's exit value now, from idle USDC: in full when there is enough, else in part,
/// burning shares for what it paid alone (the rest stays queued).
pub fn claim_gamma_withdrawal<'info>(ctx: Context<'info, ClaimGammaWithdrawal<'info>>, gti: u8, atb: u8) -> Result<()> {
    let a = &ctx.accounts;
    let core = &a.core;
    let shares = a.request.shares;
    let token_program = a.token_program.to_account_info();
    let system_program = a.system_program.to_account_info();
    let trader = core.trader(ctx.remaining_accounts, gti, atb, &token_program, &system_program, &[])?;
    let now = Clock::get()?.unix_timestamp;
    let nav = core.nav(&trader, after_index(ctx.remaining_accounts, gti, atb), now, false)?;
    let payout = withdrawal_payout(nav.exit, nav.exit, shares, nav.supply)?;
    let paid = payout.min(u128::from(nav.idle));
    let burned = shares_burned(shares, paid, payout, 0)?;
    require!(burned > 0 && paid > 0, VaultError::NotEnoughIdle);
    let usdc_out = to_u64(paid)?;

    let authority = core.authority.to_account_info();
    let vault_key = core.gamma_vault.key();
    let seeds = core.gamma_vault.authority_seeds(&vault_key);
    let signer: &[&[&[u8]]] = &[&seeds];
    burn(&core.share_mint.to_account_info(), &a.queue_shares.to_account_info(), &authority, burned, signer)?;
    transfer(&core.vault_usdc, &a.user_usdc, &authority, usdc_out, signer)?;
    emit!(GammaWithdrawn {
        gamma_vault: vault_key,
        user: a.request.user,
        shares: burned,
        usdc_out,
        nav_usd: to_u64(nav.exit)?,
        queued: true,
    });

    let vault = &mut ctx.accounts.core.gamma_vault;
    vault.queued_shares = vault.queued_shares.checked_sub(burned).ok_or(VaultError::MathOverflow)?;
    let request = &mut ctx.accounts.request;
    request.shares -= burned;
    if request.shares == 0 {
        request.close(ctx.accounts.user.to_account_info())?;
    }
    Ok(())
}

#[derive(Accounts)]
pub struct CancelGammaWithdrawal<'info> {
    #[account(mut)]
    pub user: Signer<'info>,
    #[account(mut, seeds = [GAMMA_VAULT_SEED, gamma_vault.asset_mint.as_ref()], bump = gamma_vault.bump)]
    pub gamma_vault: Box<Account<'info, GammaVault>>,
    /// CHECK: the vault's authority, which owns the queue's share account.
    #[account(address = gamma_vault.authority)]
    pub authority: UncheckedAccount<'info>,
    #[account(mut, associated_token::mint = gamma_vault.share_mint, associated_token::authority = user)]
    pub user_shares: Box<Account<'info, TokenAccount>>,
    #[account(
        mut,
        associated_token::mint = gamma_vault.share_mint,
        associated_token::authority = gamma_vault.authority,
    )]
    pub queue_shares: Box<Account<'info, TokenAccount>>,
    #[account(
        mut,
        close = user,
        seeds = [WITHDRAWAL_SEED, gamma_vault.key().as_ref(), user.key().as_ref()],
        bump = request.bump,
    )]
    pub request: Box<Account<'info, WithdrawalRequest>>,
    pub token_program: Program<'info, Token>,
}

/// The holder takes their queued shares back.
pub fn cancel_gamma_withdrawal(ctx: Context<CancelGammaWithdrawal>) -> Result<()> {
    let a = &ctx.accounts;
    let shares = a.request.shares;
    let vault_key = a.gamma_vault.key();
    let seeds = a.gamma_vault.authority_seeds(&vault_key);
    let authority = a.authority.to_account_info();
    transfer(&a.queue_shares.to_account_info(), &a.user_shares.to_account_info(), &authority, shares, &[&seeds])?;
    let vault = &mut ctx.accounts.gamma_vault;
    vault.queued_shares = vault.queued_shares.checked_sub(shares).ok_or(VaultError::MathOverflow)?;
    emit!(WithdrawalCancelled { gamma_vault: vault_key, user: ctx.accounts.user.key(), shares });
    Ok(())
}

// ---------------------------------------------------------------- exit with no price

#[derive(Accounts)]
pub struct GammaExitProRata<'info> {
    pub user: Signer<'info>,
    pub core: GammaCore<'info>,
    #[account(mut, associated_token::mint = core.share_mint, associated_token::authority = user)]
    pub user_shares: Box<Account<'info, TokenAccount>>,
    #[account(mut, token::mint = core.usdc_mint, token::authority = user)]
    pub user_usdc: Box<Account<'info, TokenAccount>>,
    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
}

/// An exit that needs no price, for when Phoenix's views or the venue's marks cannot be had: while the vault holds no
/// perp and its options position is empty (no leg, no order), all it owns is USDC, idle and in Phoenix, and a holder
/// takes `shares / supply` of each. A queued holder takes their shares back first (`cancel_gamma_withdrawal` needs no
/// price) and leaves the same way.
pub fn gamma_exit_pro_rata<'info>(ctx: Context<'info, GammaExitProRata<'info>>, gti: u8, atb: u8, shares: u64) -> Result<()> {
    let a = &ctx.accounts;
    let core = &a.core;
    require!(shares > 0, VaultError::ZeroAmount);
    require!(shares <= a.user_shares.amount, VaultError::NotEnoughShares);
    let position = core.position()?;
    require!(!position.is_open(), VaultError::PositionOpen);
    let (open, collateral, _) = phoenix_holdings(&core.trader_account)?;
    require!(!open, VaultError::PositionOpen);
    require!(collateral >= 0, VaultError::VaultInsolvent);
    let supply = core.share_supply()?;
    let part = |amount: u64| -> Result<u64> { to_u64(mul_div(amount as u128, shares as u128, supply as u128, false)?) };
    let from_phoenix = part(collateral as u64)?;
    let from_idle = part(token_amount(&core.vault_usdc)?)?;
    require!(from_phoenix > 0 || from_idle > 0, VaultError::NothingToWithdraw);

    let user = a.user.to_account_info();
    let authority = core.authority.to_account_info();
    let vault_key = core.gamma_vault.key();
    let seeds = core.gamma_vault.authority_seeds(&vault_key);
    let signer: &[&[&[u8]]] = &[&seeds];
    burn(&core.share_mint.to_account_info(), &a.user_shares.to_account_info(), &user, shares, &[])?;
    if from_phoenix > 0 {
        let token_program = a.token_program.to_account_info();
        let system_program = a.system_program.to_account_info();
        let trader = core.trader(ctx.remaining_accounts, gti, atb, &token_program, &system_program, &[])?;
        trader.withdraw_usdc(&core.ember(), from_phoenix, signer)?;
    }
    let usdc_out = from_idle + from_phoenix;
    transfer(&core.vault_usdc, a.user_usdc.as_ref().as_ref(), &authority, usdc_out, signer)?;
    emit!(GammaWithdrawn { gamma_vault: vault_key, user: a.user.key(), shares, usdc_out, nav_usd: 0, queued: false });
    Ok(())
}
