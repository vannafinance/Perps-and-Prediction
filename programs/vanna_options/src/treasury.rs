//! Moving Vanna's own USDC from the Solana buffer to its hedging account on Derive, over Circle's CCTP V2.
//!
//! Users' money (margins, escrow) never leaves Solana. Only the buffer, Vanna's pool, is rebalanced against
//! the Derive account that holds the hedges. The way back (Derive to Solana) needs nothing from this program:
//! CCTP mints straight into the buffer token account, which anyone may relay.
//!
//! The operator decides when and how much (see the bot's treasury plan); this program only enforces rails an
//! operator key cannot get around: one destination set by the admin, a floor the buffer never drops below,
//! a daily cap, a fee cap and a pause.

use crate::state::*;
use crate::OptionsError;
use anchor_lang::prelude::*;
use anchor_lang::solana_program::instruction::{AccountMeta, Instruction};
use anchor_lang::solana_program::program::invoke_signed;
use anchor_spl::token::Token;
use anchor_spl::token_interface::{Mint, TokenAccount};

pub const TREASURY_SEED: &[u8] = b"treasury";
pub const CCTP_TOKEN_MESSENGER_MINTER: Pubkey = pubkey!("CCTPV2vPZJS2u2BBsUoscuikbYjnpFmbFsvVuJdgUMQe");
pub const CCTP_MESSAGE_TRANSMITTER: Pubkey = pubkey!("CCTPV2Sm4AdWt5296sk4P66VBZ7bEhcARwFaaS9YPbeC");
/// `deposit_for_burn` in CCTP V2's TokenMessengerMinter.
const DEPOSIT_FOR_BURN: [u8; 8] = [215, 60, 61, 46, 114, 55, 128, 176];
/// Standard (finalized) transfer: Solana finalizes in seconds, so the fast path buys nothing here.
pub const CCTP_FINALIZED: u32 = 2_000;
/// The admin may allow at most 1% of a sweep as CCTP fee.
pub const MAX_SWEEP_FEE_BPS: u16 = 100;
const SECONDS_PER_DAY: i64 = 86_400;

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, Default, PartialEq, Eq, InitSpace)]
pub struct TreasuryParams {
    /// CCTP domain of the destination chain (0 = Ethereum, where Derive's deposits land).
    pub destination_domain: u32,
    /// Who receives the USDC there, as CCTP's 32 bytes (an EVM address left-padded with zeros):
    /// Vanna's Derive deposit address.
    pub mint_recipient: Pubkey,
    /// A sweep never leaves the buffer below this.
    pub min_buffer: u64,
    /// Most USDC the operator may sweep in one UTC day.
    pub daily_cap: u64,
    /// Most CCTP fee a sweep may pay, in basis points of the amount.
    pub max_fee_bps: u16,
    pub paused: bool,
}

impl TreasuryParams {
    fn validate(&self) -> Result<()> {
        require!(self.paused || self.mint_recipient != Pubkey::default(), OptionsError::NoSweepDestination);
        require!(self.max_fee_bps <= MAX_SWEEP_FEE_BPS, OptionsError::InvalidLimits);
        Ok(())
    }
}

#[account]
#[derive(InitSpace)]
pub struct Treasury {
    pub params: TreasuryParams,
    pub day: i64,
    pub swept_today: u64,
    pub total_swept: u64,
    pub bump: u8,
}

impl Treasury {
    pub fn address() -> Pubkey {
        Pubkey::find_program_address(&[TREASURY_SEED], &crate::ID).0
    }
}

#[derive(Accounts)]
pub struct InitTreasury<'info> {
    pub admin: Signer<'info>,
    #[account(mut)]
    pub payer: Signer<'info>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump, has_one = admin @ OptionsError::Unauthorized)]
    pub config: Box<Account<'info, Config>>,
    #[account(init, payer = payer, space = 8 + Treasury::INIT_SPACE, seeds = [TREASURY_SEED], bump)]
    pub treasury: Box<Account<'info, Treasury>>,
    pub system_program: Program<'info, System>,
}

pub fn init_treasury(ctx: Context<InitTreasury>, params: TreasuryParams) -> Result<()> {
    params.validate()?;
    let treasury = &mut ctx.accounts.treasury;
    treasury.params = params;
    treasury.day = 0;
    treasury.swept_today = 0;
    treasury.total_swept = 0;
    treasury.bump = ctx.bumps.treasury;
    emit!(TreasurySet { params });
    Ok(())
}

#[derive(Accounts)]
pub struct SetTreasury<'info> {
    pub admin: Signer<'info>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump, has_one = admin @ OptionsError::Unauthorized)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut, seeds = [TREASURY_SEED], bump = treasury.bump)]
    pub treasury: Box<Account<'info, Treasury>>,
}

pub fn set_treasury(ctx: Context<SetTreasury>, params: TreasuryParams) -> Result<()> {
    params.validate()?;
    ctx.accounts.treasury.params = params;
    emit!(TreasurySet { params });
    Ok(())
}

#[derive(Accounts)]
pub struct SweepToDerive<'info> {
    /// Signs and pays the rent of CCTP's message account (reclaimable from CCTP after five days).
    #[account(mut)]
    pub operator: Signer<'info>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump, has_one = operator @ OptionsError::NotOperator)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut, seeds = [TREASURY_SEED], bump = treasury.bump)]
    pub treasury: Box<Account<'info, Treasury>>,
    #[account(mut, address = config.buffer)]
    pub buffer: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, address = config.usdc_mint)]
    pub usdc_mint: Box<InterfaceAccount<'info, Mint>>,
    /// CHECK: CCTP PDA, checked by CCTP.
    pub sender_authority_pda: UncheckedAccount<'info>,
    /// CHECK: CCTP PDA, checked by CCTP.
    pub denylist_account: UncheckedAccount<'info>,
    /// CHECK: CCTP state, checked by CCTP.
    #[account(mut)]
    pub message_transmitter: UncheckedAccount<'info>,
    /// CHECK: CCTP state, checked by CCTP.
    pub token_messenger: UncheckedAccount<'info>,
    /// CHECK: CCTP state; CCTP requires its domain to equal the destination domain this program sets.
    pub remote_token_messenger: UncheckedAccount<'info>,
    /// CHECK: CCTP state, checked by CCTP.
    pub token_minter: UncheckedAccount<'info>,
    /// CHECK: CCTP state, checked by CCTP.
    #[account(mut)]
    pub local_token: UncheckedAccount<'info>,
    /// A fresh keypair: CCTP writes the outgoing message here for the attestation service.
    #[account(mut)]
    pub message_sent_event_data: Signer<'info>,
    /// CHECK: pinned to CCTP's MessageTransmitterV2.
    #[account(address = CCTP_MESSAGE_TRANSMITTER @ OptionsError::InvalidCctpProgram)]
    pub message_transmitter_program: UncheckedAccount<'info>,
    /// CHECK: pinned to CCTP's TokenMessengerMinterV2.
    #[account(address = CCTP_TOKEN_MESSENGER_MINTER @ OptionsError::InvalidCctpProgram)]
    pub token_messenger_minter_program: UncheckedAccount<'info>,
    /// CHECK: CCTP's event authority PDA, checked by CCTP.
    pub event_authority: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
}

#[derive(AnchorSerialize)]
struct DepositForBurnParams {
    amount: u64,
    destination_domain: u32,
    mint_recipient: Pubkey,
    destination_caller: Pubkey,
    max_fee: u64,
    min_finality_threshold: u32,
}

/// Burns `amount` USDC from the buffer for CCTP to mint at the admin's fixed destination.
pub fn sweep_to_derive(mut ctx: Context<SweepToDerive>, amount: u64, max_fee: u64) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let a = &mut ctx.accounts;
    let params = a.treasury.params;
    require!(!params.paused, OptionsError::TreasuryPaused);
    require!(params.mint_recipient != Pubkey::default(), OptionsError::NoSweepDestination);
    require!(amount > 0, OptionsError::ZeroAmount);
    let fee_cap = u64::try_from(u128::from(amount) * u128::from(params.max_fee_bps) / u128::from(BASIS_POINTS)).map_err(|_| OptionsError::MathOverflow)?;
    require!(max_fee <= fee_cap && max_fee < amount, OptionsError::SweepFeeTooHigh);
    let after = a.buffer.amount.checked_sub(amount).ok_or(OptionsError::SweepBelowFloor)?;
    require!(after >= params.min_buffer, OptionsError::SweepBelowFloor);
    let day = now.div_euclid(SECONDS_PER_DAY);
    if day != a.treasury.day {
        a.treasury.day = day;
        a.treasury.swept_today = 0;
    }
    let swept_today = a.treasury.swept_today.checked_add(amount).ok_or(OptionsError::MathOverflow)?;
    require!(swept_today <= params.daily_cap, OptionsError::SweepDailyCap);

    let config = a.config.to_account_info();
    let data = DepositForBurnParams {
        amount,
        destination_domain: params.destination_domain,
        mint_recipient: params.mint_recipient,
        destination_caller: Pubkey::default(),
        max_fee,
        min_finality_threshold: CCTP_FINALIZED,
    };
    let mut ix_data = DEPOSIT_FOR_BURN.to_vec();
    data.serialize(&mut ix_data)?;
    let ix = Instruction {
        program_id: CCTP_TOKEN_MESSENGER_MINTER,
        accounts: vec![
            AccountMeta::new_readonly(config.key(), true),
            AccountMeta::new(a.operator.key(), true),
            AccountMeta::new_readonly(a.sender_authority_pda.key(), false),
            AccountMeta::new(a.buffer.key(), false),
            AccountMeta::new_readonly(a.denylist_account.key(), false),
            AccountMeta::new(a.message_transmitter.key(), false),
            AccountMeta::new_readonly(a.token_messenger.key(), false),
            AccountMeta::new_readonly(a.remote_token_messenger.key(), false),
            AccountMeta::new_readonly(a.token_minter.key(), false),
            AccountMeta::new(a.local_token.key(), false),
            AccountMeta::new(a.usdc_mint.key(), false),
            AccountMeta::new(a.message_sent_event_data.key(), true),
            AccountMeta::new_readonly(CCTP_MESSAGE_TRANSMITTER, false),
            AccountMeta::new_readonly(CCTP_TOKEN_MESSENGER_MINTER, false),
            AccountMeta::new_readonly(a.token_program.key(), false),
            AccountMeta::new_readonly(a.system_program.key(), false),
            AccountMeta::new_readonly(a.event_authority.key(), false),
            AccountMeta::new_readonly(CCTP_TOKEN_MESSENGER_MINTER, false),
        ],
        data: ix_data,
    };
    let infos = [
        config,
        a.operator.to_account_info(),
        a.sender_authority_pda.to_account_info(),
        a.buffer.to_account_info(),
        a.denylist_account.to_account_info(),
        a.message_transmitter.to_account_info(),
        a.token_messenger.to_account_info(),
        a.remote_token_messenger.to_account_info(),
        a.token_minter.to_account_info(),
        a.local_token.to_account_info(),
        a.usdc_mint.to_account_info(),
        a.message_sent_event_data.to_account_info(),
        a.message_transmitter_program.to_account_info(),
        a.token_messenger_minter_program.to_account_info(),
        a.token_program.to_account_info(),
        a.system_program.to_account_info(),
        a.event_authority.to_account_info(),
    ];
    let seeds: &[&[&[u8]]] = &[&[CONFIG_SEED, &[a.config.bump]]];
    invoke_signed(&ix, &infos, seeds)?;

    a.buffer.reload()?;
    require!(a.buffer.amount == after, OptionsError::SweepBelowFloor);
    a.treasury.swept_today = swept_today;
    a.treasury.total_swept = a.treasury.total_swept.checked_add(amount).ok_or(OptionsError::MathOverflow)?;
    emit!(SweptToDerive {
        amount,
        max_fee,
        destination_domain: params.destination_domain,
        mint_recipient: params.mint_recipient,
        message: a.message_sent_event_data.key(),
        buffer_after: after,
    });
    Ok(())
}

#[event]
pub struct TreasurySet {
    pub params: TreasuryParams,
}

#[event]
pub struct SweptToDerive {
    pub amount: u64,
    pub max_fee: u64,
    pub destination_domain: u32,
    pub mint_recipient: Pubkey,
    /// CCTP's MessageSent account: the attestation service signs the message stored there.
    pub message: Pubkey,
    pub buffer_after: u64,
}
