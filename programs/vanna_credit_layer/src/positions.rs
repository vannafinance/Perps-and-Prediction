//! Reading a margin's positions from an instruction's remaining accounts: each token group (its asset and its vault)
//! and each debt group (asset, pool and the margin's debt position), checked before anything counts.
use crate::constants::{ALL_TOKENS, ASSET_SEED, DEBT_SEED, RESERVE_SEED, VENUE_SEED};
use crate::errors::VannaError;
use crate::math::{accrue, debt_shares_to_assets_up};
use crate::state::asset_config::AssetConfig;
use crate::state::debt_position::DebtPosition;
use crate::state::margin_account::{HeldTokens, MarginAccount};
use crate::state::protocol_config::ProtocolConfig;
use crate::state::reserve::Reserve;
use crate::state::venue::Venue;
use crate::token::verify_associated_token_account;
use crate::valuation::Holding;
use anchor_lang::prelude::*;
use anchor_spl::token_interface::TokenAccount;

pub const COLLATERAL_GROUP_LEN: usize = 2;
pub const DEBT_GROUP_LEN: usize = 3;

fn verify_pda(actual: &Pubkey, seeds: &[&[u8]], bump: u8, program_id: &Pubkey) -> Result<()> {
    let bump_seed = [bump];
    let mut full_seeds: Vec<&[u8]> = seeds.to_vec();
    full_seeds.push(&bump_seed);
    let derived = Pubkey::create_program_address(&full_seeds, program_id).map_err(|_| VannaError::InvalidBump)?;
    require_keys_eq!(derived, *actual, VannaError::InvalidPda);
    Ok(())
}

fn read_asset_config<'info>(
    info: &'info AccountInfo<'info>,
    program_id: &Pubkey,
) -> Result<Account<'info, AssetConfig>> {
    let asset_config =
        Account::<AssetConfig>::try_from(info).map_err(|_| error!(VannaError::IncompletePositionAccounts))?;
    verify_pda(info.key, &[ASSET_SEED, asset_config.mint.as_ref()], asset_config.bump, program_id)?;
    Ok(asset_config)
}

pub(crate) fn load_asset_config<'info>(
    info: &'info AccountInfo<'info>,
    asset_index: u16,
    program_id: &Pubkey,
) -> Result<Account<'info, AssetConfig>> {
    let asset_config = read_asset_config(info, program_id)?;
    require!(asset_config.asset_index == asset_index, VannaError::IncompletePositionAccounts);
    Ok(asset_config)
}

/// Which token groups an instruction's remaining accounts hold, in allow-list order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tokens {
    /// Every allowed token: what an owner passes with `ALL_TOKENS`.
    Every,
    /// The owner's choice of allowed tokens, in allow-list order.
    Listed(usize),
    /// Every token whose balance counts for this margin: the tokens it holds. What a liquidation passes, so that no
    /// counted token can be left out.
    Held,
}

impl Tokens {
    pub fn of(count: u8) -> Self {
        match count {
            ALL_TOKENS => Tokens::Every,
            count => Tokens::Listed(usize::from(count)),
        }
    }
}

/// Which positions an instruction's remaining accounts list, in order: a token group for each of `tokens`, then a
/// debt group for each active debt. The token and the debt an instruction names among its own accounts are left out.
#[derive(Clone, Copy, Debug)]
pub struct PositionList {
    pub tokens: Tokens,
    pub named_token: Option<u16>,
    pub named_debt: Option<u16>,
}

impl PositionList {
    /// The positions of an instruction that names no token or debt of its own.
    pub fn all(tokens: Tokens) -> Self {
        Self { tokens, named_token: None, named_debt: None }
    }
}

pub fn position_accounts_len(margin: &MarginAccount, protocol: &ProtocolConfig, list: PositionList) -> Result<usize> {
    let PositionList { tokens, named_token, named_debt } = list;
    let allowed = protocol.allowed_token_indexes().filter(|i| Some(*i) != named_token).count();
    let tokens = match tokens {
        Tokens::Every => allowed,
        Tokens::Listed(count) => {
            require!(count <= allowed, VannaError::IncompletePositionAccounts);
            count
        }
        Tokens::Held => {
            let held = margin.held_tokens();
            protocol.allowed_token_indexes().filter(|i| Some(*i) != named_token && held.holds(*i)).count()
        }
    };
    let debts = margin.active_debt_indexes().filter(|i| Some(*i) != named_debt).count();
    Ok(tokens * COLLATERAL_GROUP_LEN + debts * DEBT_GROUP_LEN)
}

pub fn split_positions<'a, 'info>(
    accounts: &'a [AccountInfo<'info>],
    margin: &MarginAccount,
    protocol: &ProtocolConfig,
    list: PositionList,
) -> Result<(&'a [AccountInfo<'info>], &'a [AccountInfo<'info>])> {
    let len = position_accounts_len(margin, protocol, list)?;
    require!(len <= accounts.len(), VannaError::IncompletePositionAccounts);
    Ok(accounts.split_at(len))
}

/// The venue account, right after the position groups, when the instruction needs it: the margin has an account at the
/// venue, or the call goes to it. A margin with no venue account passes nothing, so its accounts are as before.
pub fn split_venue<'info>(
    accounts: &'info [AccountInfo<'info>],
    needed: bool,
    program_id: &Pubkey,
) -> Result<(Option<Account<'info, Venue>>, &'info [AccountInfo<'info>])> {
    if !needed {
        return Ok((None, accounts));
    }
    let (info, rest) = accounts.split_first().ok_or(VannaError::InvalidVenueAccount)?;
    let venue = Account::<Venue>::try_from(info).map_err(|_| error!(VannaError::InvalidVenueAccount))?;
    verify_pda(info.key, &[VENUE_SEED], venue.bump, program_id).map_err(|_| error!(VannaError::InvalidVenueAccount))?;
    Ok((Some(venue), rest))
}

#[inline(never)]
pub fn collect_holdings<'info>(
    margin: &Account<MarginAccount>,
    protocol: &ProtocolConfig,
    positions: &'info [AccountInfo<'info>],
    program_id: &Pubkey,
    clock: &Clock,
    list: PositionList,
) -> Result<Vec<Holding>> {
    let PositionList { tokens, named_token, named_debt } = list;
    let margin_key = margin.key();
    let mut cursor = 0usize;
    let mut holdings = Vec::new();
    let mut next_group = |len: usize| -> Result<&'info [AccountInfo<'info>]> {
        require!(cursor + len <= positions.len(), VannaError::IncompletePositionAccounts);
        cursor += len;
        Ok(&positions[cursor - len..cursor])
    };

    let held = margin.held_tokens();
    let allowed: Vec<u16> = protocol.allowed_token_indexes().filter(|i| Some(*i) != named_token).collect();
    // A tracked margin's vault for a token it does not hold is read (so the group is still checked) but counts 0.
    let mut token = |group: &'info [AccountInfo<'info>], asset_config: Account<'info, AssetConfig>| -> Result<()> {
        let amount = held_amount(&group[1], &margin_key, &asset_config)?;
        let amount = if held.holds(asset_config.asset_index) { amount } else { 0 };
        holdings.push(Holding::token(&asset_config, amount, false));
        Ok(())
    };
    match tokens {
        Tokens::Every | Tokens::Held => {
            let scanned = allowed.iter().filter(|i| tokens == Tokens::Every || held.holds(**i));
            for asset_index in scanned {
                let group = next_group(COLLATERAL_GROUP_LEN)?;
                token(group, load_asset_config(&group[0], *asset_index, program_id)?)?;
            }
        }
        Tokens::Listed(count) => {
            let mut from = 0usize;
            for _ in 0..count {
                let group = next_group(COLLATERAL_GROUP_LEN)?;
                let asset_config = read_asset_config(&group[0], program_id)?;
                let at = allowed[from..]
                    .iter()
                    .position(|i| *i == asset_config.asset_index)
                    .ok_or(VannaError::IncompletePositionAccounts)?;
                from += at + 1;
                token(group, asset_config)?;
            }
        }
    }

    for asset_index in margin.active_debt_indexes() {
        if Some(asset_index) == named_debt {
            continue;
        }
        let group = next_group(DEBT_GROUP_LEN)?;
        let (asset_info, reserve_info, debt_position_info) = (&group[0], &group[1], &group[2]);
        let asset_config = load_asset_config(asset_info, asset_index, program_id)?;

        let reserve =
            Account::<Reserve>::try_from(reserve_info).map_err(|_| error!(VannaError::IncompletePositionAccounts))?;
        verify_pda(reserve_info.key, &[RESERVE_SEED, asset_config.mint.as_ref()], reserve.bump, program_id)?;
        require_keys_eq!(reserve.asset_config, asset_info.key(), VannaError::IncompletePositionAccounts);
        require_keys_eq!(asset_config.reserve, reserve_info.key(), VannaError::IncompletePositionAccounts);

        let debt_position = Account::<DebtPosition>::try_from(debt_position_info)
            .map_err(|_| error!(VannaError::IncompletePositionAccounts))?;
        verify_pda(
            debt_position_info.key,
            &[DEBT_SEED, margin_key.as_ref(), reserve_info.key.as_ref()],
            debt_position.bump,
            program_id,
        )?;
        require_keys_eq!(debt_position.margin_account, margin_key, VannaError::IncompletePositionAccounts);
        require_keys_eq!(debt_position.reserve, *reserve_info.key, VannaError::IncompletePositionAccounts);

        let accrual = accrue(&reserve, clock.unix_timestamp)?;
        let current_debt_assets = debt_shares_to_assets_up(
            debt_position.borrow_shares,
            reserve.total_borrow_shares,
            accrual.new_total_borrow_assets,
        )?;
        holdings.push(Holding::token(&asset_config, current_debt_assets, true));
    }

    require!(cursor == positions.len(), VannaError::IncompletePositionAccounts);
    Ok(holdings)
}

/// Re-reads each token holding's vault after a call, once: the holding counts only what `held` counts (a frozen
/// vault counts nothing), and the raw amounts come back as what the instruction observed, as `vault_amounts` gives.
pub fn refresh_token_amounts(
    holdings: &mut [Holding],
    groups: &[AccountInfo],
    held: &HeldTokens,
) -> Result<Vec<(u16, u64)>> {
    let mut observed = Vec::with_capacity(holdings.len());
    for (k, holding) in holdings.iter_mut().take_while(|holding| holding.is_token()).enumerate() {
        let account = read_token_account(&groups[k * COLLATERAL_GROUP_LEN + 1])?;
        let counted = match &account {
            Some(account) if held.holds(holding.asset_index) && !account.is_frozen() => account.amount,
            _ => 0,
        };
        holding.set_amount(counted);
        observed.push((holding.asset_index, account.map_or(0, |account| account.amount)));
    }
    Ok(observed)
}

/// The asset index and raw amount (frozen or not) of each token vault `collect_holdings` read, which come first in
/// both `holdings` and `groups`: what an instruction observed, for releasing held tokens whose vaults are empty.
pub fn vault_amounts(holdings: &[Holding], groups: &[AccountInfo]) -> Result<Vec<(u16, u64)>> {
    holdings
        .iter()
        .take_while(|holding| holding.is_token())
        .enumerate()
        .map(|(k, holding)| Ok((holding.asset_index, token_amount(&groups[k * COLLATERAL_GROUP_LEN + 1])?)))
        .collect()
}

pub fn held_amount(vault: &AccountInfo, margin: &Pubkey, asset: &AssetConfig) -> Result<u64> {
    Ok(read_vault(vault, margin, asset)?.map_or(0, |account| if account.is_frozen() { 0 } else { account.amount }))
}

fn read_vault(vault: &AccountInfo, margin: &Pubkey, asset: &AssetConfig) -> Result<Option<TokenAccount>> {
    verify_associated_token_account(vault.key, margin, &asset.mint, &asset.token_program)?;
    if vault.data_is_empty() {
        return Ok(None);
    }
    require_keys_eq!(*vault.owner, asset.token_program, VannaError::IncompletePositionAccounts);
    let account = TokenAccount::try_deserialize(&mut &vault.try_borrow_data()?[..])
        .map_err(|_| error!(VannaError::IncompletePositionAccounts))?;
    require_keys_eq!(account.owner, *margin, VannaError::IncompletePositionAccounts);
    require_keys_eq!(account.mint, asset.mint, VannaError::IncompletePositionAccounts);
    Ok(Some(account))
}

pub fn counted_amount(info: &AccountInfo) -> Result<u64> {
    match read_token_account(info)? {
        Some(account) if !account.is_frozen() => Ok(account.amount),
        _ => Ok(0),
    }
}

pub fn token_amount(info: &AccountInfo) -> Result<u64> {
    Ok(read_token_account(info)?.map_or(0, |account| account.amount))
}

fn read_token_account(info: &AccountInfo) -> Result<Option<TokenAccount>> {
    if info.data_is_empty() {
        return Ok(None);
    }
    require!(
        *info.owner == anchor_spl::token::ID || *info.owner == anchor_spl::token_2022::ID,
        VannaError::IncompletePositionAccounts
    );
    Ok(Some(TokenAccount::try_deserialize(&mut &info.try_borrow_data()?[..])?))
}
