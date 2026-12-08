use crate::constants::*;
use crate::errors::VannaError;
use crate::events::*;
use crate::interface::{review, review_venue, AgentAccounts, CallContext, CallPermit, PriceChecks};
use crate::positions::{
    collect_holdings, refresh_token_amounts, split_positions, split_venue, token_amount, PositionList, Tokens,
    COLLATERAL_GROUP_LEN,
};
use crate::state::integration::Integration;
use crate::state::margin_account::MarginAccount;
use crate::state::protocol_config::{assert_protocol_action_allowed, ProtocolAction, ProtocolConfig};
use crate::valuation::{agents_with, value_margin, Holding, VenueHolding};
use anchor_lang::prelude::*;
use anchor_lang::solana_program::{
    instruction::{AccountMeta, Instruction},
    program::invoke_signed,
};
use anchor_spl::token_interface::TokenAccount;

#[event_cpi]
#[derive(Accounts)]
pub struct MarginExecute<'info> {
    #[account(mut)]
    pub authority: Signer<'info>,
    #[account(seeds = [PROTOCOL_SEED], bump = protocol_config.bump)]
    pub protocol_config: Box<Account<'info, ProtocolConfig>>,
    #[account(
        mut,
        seeds = [MARGIN_SEED, authority.key().as_ref()],
        bump = margin_account.bump,
        has_one = authority @ VannaError::Unauthorized
    )]
    pub margin_account: Box<Account<'info, MarginAccount>>,
    #[account(
        seeds = [INTEGRATION_SEED, target_program.key().as_ref()],
        bump = integration.bump,
        has_one = validator @ VannaError::InvalidAgentAccounts
    )]
    pub integration: Box<Account<'info, Integration>>,
    /// CHECK: bound to the registered integration by the seeds above.
    #[account(executable)]
    pub target_program: UncheckedAccount<'info>,
    /// CHECK: the integration's validator.
    #[account(executable)]
    pub validator: UncheckedAccount<'info>,
}

pub(crate) struct TokenUse<'info> {
    pub(crate) vault: &'info AccountInfo<'info>,
    pub(crate) mint: Pubkey,
    pub(crate) asset_index: u16,
    pub(crate) before: u64,
}

pub fn margin_execute<'info>(
    ctx: Context<'info, MarginExecute<'info>>,
    data: Vec<u8>,
    call_account_count: u16,
    tokens: u8,
) -> Result<()> {
    let accounts = &ctx.accounts;
    assert_protocol_action_allowed(accounts.protocol_config.operating_mode, ProtocolAction::ExternalCall)?;
    let margin = &accounts.margin_account;
    let protocol = &accounts.protocol_config;
    let limit = protocol.token_limit();
    let mut held = margin.held_tokens();
    let margin_key = margin.key();
    let authority_key = accounts.authority.key();

    let count = usize::from(call_account_count);
    require!(count <= ctx.remaining_accounts.len(), VannaError::InvalidCallAccounts);
    let (call, rest) = ctx.remaining_accounts.split_at(count);
    let list = PositionList::all(Tokens::of(tokens));
    let (groups, rest) = split_positions(rest, margin, protocol, list)?;
    // A call to the perps venue, or any call by a margin with an account there, also passes the venue account (after
    // the groups) and values the margin's account at the venue. Every other margin passes the accounts it always did.
    let venue_call = accounts.integration.is_venue;
    let (venue, agent_accounts) = split_venue(rest, venue_call || margin.venue_active, ctx.program_id)?;
    if let Some(venue) = venue.as_ref().filter(|_| venue_call) {
        require_keys_eq!(venue.program_id, accounts.target_program.key(), VannaError::InvalidVenueAccount);
    }
    let venue = venue.map(|venue| VenueHolding::of(&venue, margin_key));
    let clock = Clock::get()?;
    let mut holdings = collect_holdings(margin, protocol, groups, ctx.program_id, &clock, list)?;
    let validator = accounts.validator.key();
    let agents = AgentAccounts::parse(agent_accounts, &agents_with(&holdings, venue.as_ref(), &[]))?;

    let context = CallContext {
        target_program: accounts.target_program.key(),
        data,
        accounts: call.iter().map(|account| account.key()).collect(),
        margin: margin_key,
        authority: authority_key,
    };
    let permit = match venue_call {
        // The venue's validator is passed the call's accounts: it reads Phoenix's asset map to see the market traded.
        true => review_venue(&accounts.validator, call, &context)?,
        false => review(&accounts.validator, &context)?,
    };
    // A disabled integration refuses every call that may spend from the margin (a swap, a deposit, a withdrawal
    // that hands back a receipt); only calls that spend nothing still go through.
    let enabled = accounts.integration.enabled;
    require!(enabled || permit.tokens_out.is_empty(), VannaError::IntegrationDisabled);
    // A venue call is valued before it runs too: the checks after it compare the exposure.
    let venue_before = match (venue_call, venue.as_ref()) {
        (true, Some(venue)) => value_margin(&[], Some(venue), &agents)?.venue,
        _ => None,
    };
    check_bindings(&permit, call, &margin_key)?;
    let token_groups = &groups[..holdings.iter().filter(|h| h.is_token()).count() * COLLATERAL_GROUP_LEN];
    let tokens_in = resolve_tokens(&permit.tokens_in, call, token_groups, &holdings, &margin_key)?;
    let tokens_out = resolve_tokens(&permit.tokens_out, call, token_groups, &holdings, &margin_key)?;
    check_spend_limits(&permit, &tokens_in, &tokens_out)?;
    let vaults: Vec<Pubkey> = tokens_in.iter().chain(&tokens_out).map(|token| token.vault.key()).collect();
    guard_accounts(call, &margin_key, &authority_key, &vaults)?;
    let margin_seeds = margin.seeds();
    invoke_as(&accounts.target_program, call, context.data, &margin_key, &[&margin_seeds[..]])?;
    let (received, spent) = check_vaults(&tokens_in, &tokens_out, &permit.max_spent, &margin_key)?;
    // Every token the call moves in or out of the margin is held from now on, so the health below counts it, and the
    // commit at the end checks the per-margin limit.
    let added: Vec<u16> = tokens_in.iter().chain(&tokens_out).map(|token| token.asset_index).collect();
    for index in added.iter().copied().filter(|index| limit.is_allowed(*index)) {
        held.hold(index)?;
    }
    let observed = refresh_token_amounts(&mut holdings, groups, &held)?;
    let valuation = value_margin(&holdings, venue.as_ref(), &agents)?;
    if let (true, Some(after)) = (venue_call, valuation.venue) {
        // At most `MAX_VENUE_POSITIONS` futures positions open at once.
        require!(after.positions <= MAX_VENUE_POSITIONS, VannaError::TooManyVenuePositions);
        // More exposure only while the venue is switched on, and only while the venue account's equity covers every
        // position's initial margin at its market's leverage cap. Reducing is always allowed.
        if after.notional > venue_before.unwrap_or_default().notional {
            require!(enabled, VannaError::VenueExposureIncreased);
            require!(after.value >= after.initial_margin, VannaError::VenueLeverageTooHigh);
        }
    }
    let health = valuation.exec_health()?;
    if !health.is_above(protocol.borrow_line_wad()) {
        return Err(valuation.refusal(PriceChecks::ALL));
    }

    let program_id = accounts.integration.program_id;
    let margin = &mut ctx.accounts.margin_account;
    margin.commit_held_tokens(held, &limit, &added, &observed)?;
    if let Some(price) = valuation.venue {
        margin.venue_active = price.open;
    }

    let event_sequence = margin.next_event_sequence()?;
    emit_cpi!(MarginExecuted {
        margin_account: margin_key,
        program_id,
        validator,
        spent,
        received,
        borrow_health_factor_wad: health.health_factor_wad,
        event_sequence,
        timestamp: clock.unix_timestamp,
    });
    Ok(())
}

pub(crate) fn check_spend_limits<'info>(
    permit: &CallPermit,
    tokens_in: &[TokenUse<'info>],
    tokens_out: &[TokenUse<'info>],
) -> Result<()> {
    require!(permit.max_spent.len() == tokens_out.len(), VannaError::InvalidAgentAnswer);
    require!(
        tokens_in.iter().all(|received| tokens_out.iter().all(|spent| spent.vault.key != received.vault.key)),
        VannaError::InvalidAgentAnswer
    );
    Ok(())
}

/// Reads each vault the call used once: every one is still the margin's, with no delegate and no close authority; a
/// receiving vault holds no less than before; a paying vault paid at most its cap. Returns what each received and
/// what each paid.
pub(crate) fn check_vaults<'info>(
    tokens_in: &[TokenUse<'info>],
    tokens_out: &[TokenUse<'info>],
    max_spent: &[u64],
    margin_key: &Pubkey,
) -> Result<(Vec<TokenAmount>, Vec<TokenAmount>)> {
    let mut after = Vec::with_capacity(tokens_in.len() + tokens_out.len());
    for token in tokens_in.iter().chain(tokens_out) {
        let vault = TokenAccount::try_deserialize(&mut &token.vault.try_borrow_data()?[..])?;
        require!(
            vault.owner == *margin_key && vault.delegate.is_none() && vault.close_authority.is_none(),
            VannaError::InvalidCallResult
        );
        after.push(vault.amount);
    }
    let (after_in, after_out) = after.split_at(tokens_in.len());
    let mut received = Vec::with_capacity(tokens_in.len());
    for (token, amount) in tokens_in.iter().zip(after_in) {
        require!(*amount >= token.before, VannaError::InvalidCallResult);
        received.push(TokenAmount { mint: token.mint, amount: amount - token.before });
    }
    let mut spent = Vec::with_capacity(tokens_out.len());
    for ((token, amount), cap) in tokens_out.iter().zip(after_out).zip(max_spent) {
        let paid = token.before.saturating_sub(*amount);
        require!(paid <= *cap, VannaError::SpendLimitExceeded);
        spent.push(TokenAmount { mint: token.mint, amount: paid });
    }
    Ok((received, spent))
}

pub(crate) fn check_bindings(permit: &CallPermit, call: &[AccountInfo], margin: &Pubkey) -> Result<()> {
    for index in &permit.margin_indexes {
        let account = call.get(usize::from(*index)).ok_or(VannaError::InvalidCallAccounts)?;
        require_keys_eq!(account.key(), *margin, VannaError::InvalidCallAccounts);
    }
    Ok(())
}

/// The margin vaults a permit names, each one of the token groups `collect_holdings` checked. Token holdings come
/// first in `holdings`, in the order of the groups, so the group's position gives its asset.
pub(crate) fn resolve_tokens<'info>(
    indexes: &[u16],
    call: &'info [AccountInfo<'info>],
    token_groups: &'info [AccountInfo<'info>],
    holdings: &[Holding],
    margin_key: &Pubkey,
) -> Result<Vec<TokenUse<'info>>> {
    let mut tokens = Vec::with_capacity(indexes.len());
    for index in indexes {
        let vault = call.get(usize::from(*index)).ok_or(VannaError::InvalidCallAccounts)?;
        let k = token_groups
            .chunks_exact(COLLATERAL_GROUP_LEN)
            .position(|group| group[1].key == vault.key)
            .ok_or_else(|| match is_token_account_of(vault, margin_key) {
                true => error!(VannaError::AssetNotCollateralEnabled),
                false => error!(VannaError::InvalidCallAccounts),
            })?;
        let asset = &holdings[k];
        tokens.push(TokenUse {
            vault,
            mint: asset.query.asset,
            asset_index: asset.asset_index,
            before: token_amount(vault)?,
        });
    }
    Ok(tokens)
}

pub(crate) fn guard_accounts(
    cpi: &[AccountInfo],
    margin: &Pubkey,
    authority: &Pubkey,
    vaults: &[Pubkey],
) -> Result<()> {
    for account in cpi {
        let key = account.key();
        require!(key != crate::ID && key != *authority, VannaError::InvalidCallAccounts);
        if *account.owner == crate::ID {
            require_keys_eq!(key, *margin, VannaError::InvalidCallAccounts);
        }
        if !vaults.contains(&key) {
            require!(!is_token_account_of(account, margin), VannaError::InvalidCallAccounts);
        }
    }
    Ok(())
}

/// An SPL token account is 165 bytes with its owner at 32; a Token-2022 account with extensions is longer and marks
/// itself as an account (type 2) in the byte right after.
const TOKEN_ACCOUNT_LEN: usize = 165;
const TOKEN_ACCOUNT_OWNER: usize = 32;
const ACCOUNT_TYPE_ACCOUNT: u8 = 2;

fn is_token_account_of(account: &AccountInfo, owner: &Pubkey) -> bool {
    if *account.owner != anchor_spl::token::ID && *account.owner != anchor_spl::token_2022::ID {
        return false;
    }
    let Ok(data) = account.try_borrow_data() else {
        return false;
    };
    let is_token_account = data.len() == TOKEN_ACCOUNT_LEN
        || (data.len() > TOKEN_ACCOUNT_LEN && data[TOKEN_ACCOUNT_LEN] == ACCOUNT_TYPE_ACCOUNT);
    is_token_account && data[TOKEN_ACCOUNT_OWNER..TOKEN_ACCOUNT_OWNER + 32] == owner.to_bytes()
}

#[inline(never)]
pub(crate) fn invoke_as<'info>(
    program: &AccountInfo<'info>,
    cpi: &[AccountInfo<'info>],
    data: Vec<u8>,
    signer: &Pubkey,
    signer_seeds: &[&[&[u8]]],
) -> Result<()> {
    let metas = cpi
        .iter()
        .map(|a| AccountMeta { pubkey: a.key(), is_signer: a.key() == *signer, is_writable: a.is_writable })
        .collect();
    let ix = Instruction { program_id: program.key(), accounts: metas, data };
    let mut infos = cpi.to_vec();
    infos.push(program.clone());
    invoke_signed(&ix, &infos, signer_seeds)?;
    Ok(())
}
