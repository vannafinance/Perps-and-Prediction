use crate::constants::PROTOCOL_SEED;
use crate::errors::VannaError;
use anchor_lang::prelude::*;
use anchor_lang::solana_program::{
    instruction::{AccountMeta, Instruction},
    program::{get_return_data, invoke, invoke_signed},
};

pub const VANNA_PROGRAM_ID: Pubkey = crate::ID;
const PROTOCOL_CONFIG_DISCRIMINATOR: [u8; 8] = [207, 91, 250, 28, 152, 179, 215, 209];

pub const GET_PRICE: [u8; 8] = [238, 38, 193, 106, 228, 32, 210, 33];
pub const REVIEW_CALL: [u8; 8] = [183, 124, 54, 159, 103, 200, 237, 25];
pub const GET_VENUE_PRICE: [u8; 8] = [32, 226, 188, 149, 129, 43, 194, 198];
pub const REVIEW_LIQUIDATION_CALL: [u8; 8] = [67, 159, 194, 89, 225, 97, 148, 187];

/// One token amount to value: what the margin holds of `asset`, or owes of it when `liability`.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct PriceQuery {
    pub asset: Pubkey,
    pub amount: u64,
    pub liability: bool,
}

impl PriceQuery {
    pub fn token(asset: Pubkey, amount: u64, liability: bool) -> Self {
        Self { asset, amount, liability }
    }
}

/// The oracle's answer for one query: `value` at the price, `borrow_value` at the cautious one (the lower of spot
/// and its TWAP for a holding, the higher for a debt), and the `PriceChecks` the price passed.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PriceResult {
    pub value: u128,
    pub borrow_value: u128,
    pub checks: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PriceChecks(pub u8);

impl PriceChecks {
    pub const NONE: Self = Self(0);
    pub const FRESH: Self = Self(1);
    pub const TWAP_OK: Self = Self(1 << 1);
    pub const CONFIDENCE_OK: Self = Self(1 << 2);
    pub const TWAP_FRESH: Self = Self(1 << 3);
    pub const ALL: Self = Self(Self::FRESH.0 | Self::TWAP_OK.0 | Self::CONFIDENCE_OK.0);
    pub const LIQUIDATION: Self = Self(Self::FRESH.0 | Self::CONFIDENCE_OK.0);

    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    pub fn with(self, flag: Self, set: bool) -> Self {
        if set {
            Self(self.0 | flag.0)
        } else {
            self
        }
    }

    pub fn missing(self, required: Self) -> Self {
        Self(required.0 & !self.0)
    }
}

/// A margin's account at the perps venue `program`, to value: the oracle reads the account the venue keeps for
/// `margin` (Phoenix's trader PDA of the margin).
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct VenueQuery {
    pub program: Pubkey,
    pub margin: Pubkey,
}

/// The oracle's answer for a venue account: its equity (`value`, collateral plus every position marked at its index
/// price, net of funding and the fee to close it) and the cautious `borrow_value` (losses in full, gains not counted,
/// less the initial margin each position needs), both in USD at 9 decimals and at least 0; the `PriceChecks` every
/// price passed; how many futures positions are open; their notional at the index; the initial margin they need at
/// each market's leverage cap; and whether anything is left there.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VenuePrice {
    pub value: u128,
    pub borrow_value: u128,
    pub checks: u8,
    pub positions: u8,
    pub notional: u128,
    pub initial_margin: u128,
    pub open: bool,
}

/// What the validator reviews: one call an owner asks its margin to make through `margin_execute`, with the keys of
/// the accounts the call passes, in order.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct CallContext {
    pub target_program: Pubkey,
    pub data: Vec<u8>,
    pub accounts: Vec<Pubkey>,
    pub margin: Pubkey,
    pub authority: Pubkey,
}

/// The validator's answer: which call accounts must be the margin, which of the margin's token vaults the call
/// may pay into (`tokens_in`) and spend from (`tokens_out`), and at most how much of each it may spend.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct CallPermit {
    pub margin_indexes: Vec<u16>,
    pub tokens_in: Vec<u16>,
    pub tokens_out: Vec<u16>,
    pub max_spent: Vec<u64>,
}

pub fn read_answer<T: AnchorDeserialize>(program: &Pubkey) -> Result<T> {
    let (from, data) = get_return_data().ok_or(VannaError::InvalidAgentAnswer)?;
    require_keys_eq!(from, *program, VannaError::InvalidAgentAnswer);
    T::try_from_slice(&data).map_err(|_| VannaError::InvalidAgentAnswer.into())
}

/// `ProtocolConfig.admin`: the first field, right after the discriminator.
const PROTOCOL_CONFIG_ADMIN: usize = 8;

/// The protocol's admin, read in place so the oracle and the validator can check it without the core's types.
pub fn protocol_admin(protocol_config: &AccountInfo) -> Result<Pubkey> {
    require_keys_eq!(*protocol_config.owner, VANNA_PROGRAM_ID, VannaError::NotProtocolConfig);
    let (expected, _) = Pubkey::find_program_address(&[PROTOCOL_SEED], &VANNA_PROGRAM_ID);
    require_keys_eq!(*protocol_config.key, expected, VannaError::NotProtocolConfig);
    let data = protocol_config.try_borrow_data()?;
    require!(
        data.len() >= PROTOCOL_CONFIG_ADMIN + 32 && data[..8] == PROTOCOL_CONFIG_DISCRIMINATOR,
        VannaError::NotProtocolConfig
    );
    Ok(Pubkey::new_from_array(data[PROTOCOL_CONFIG_ADMIN..PROTOCOL_CONFIG_ADMIN + 32].try_into().unwrap()))
}

pub fn require_protocol_admin(protocol_config: &AccountInfo, admin: &Signer) -> Result<()> {
    require_keys_eq!(protocol_admin(protocol_config)?, admin.key(), VannaError::Unauthorized);
    Ok(())
}

pub fn find_account<'a, 'info>(accounts: &'a [AccountInfo<'info>], key: &Pubkey) -> Option<&'a AccountInfo<'info>> {
    accounts.iter().find(|account| account.key == key)
}

pub struct AgentAccounts<'a, 'info> {
    entries: Vec<(&'a AccountInfo<'info>, &'a [AccountInfo<'info>])>,
}

impl<'a, 'info> AgentAccounts<'a, 'info> {
    pub fn parse(accounts: &'a [AccountInfo<'info>], agents: &[Pubkey]) -> Result<Self> {
        let mut starts: Vec<usize> =
            accounts.iter().enumerate().filter(|(_, account)| agents.contains(account.key)).map(|(i, _)| i).collect();
        require!(starts.first().is_none_or(|first| *first == 0), VannaError::InvalidAgentAccounts);
        require!(accounts.is_empty() || !starts.is_empty(), VannaError::InvalidAgentAccounts);
        starts.push(accounts.len());
        let mut entries: Vec<(&AccountInfo, &[AccountInfo])> = Vec::with_capacity(starts.len());
        for window in starts.windows(2) {
            let program = &accounts[window[0]];
            require!(program.executable, VannaError::InvalidAgentAccounts);
            require!(!entries.iter().any(|(p, _)| p.key == program.key), VannaError::InvalidAgentAccounts);
            entries.push((program, &accounts[window[0] + 1..window[1]]));
        }
        Ok(Self { entries })
    }

    pub fn get(&self, agent: &Pubkey) -> Result<(&'a AccountInfo<'info>, &'a [AccountInfo<'info>])> {
        self.entries
            .iter()
            .find(|(program, _)| program.key == agent)
            .copied()
            .ok_or_else(|| VannaError::InvalidAgentAccounts.into())
    }

    pub fn all(&self) -> impl Iterator<Item = &'a AccountInfo<'info>> + '_ {
        self.entries.iter().flat_map(|(program, accounts)| std::iter::once(*program).chain(accounts.iter()))
    }

    pub fn find(&self, key: &Pubkey) -> Option<&'a AccountInfo<'info>> {
        self.all().find(|account| account.key == key)
    }
}

#[inline(never)]
pub fn get_price<'info>(
    oracle: &AccountInfo<'info>,
    accounts: &[AccountInfo<'info>],
    queries: &[PriceQuery],
) -> Result<Vec<PriceResult>> {
    let mut data = GET_PRICE.to_vec();
    queries.to_vec().serialize(&mut data)?;
    invoke_readonly(oracle, accounts, data)?;
    let answers: Vec<PriceResult> = read_answer(oracle.key)?;
    require!(answers.len() == queries.len(), VannaError::InvalidAgentAnswer);
    for (answer, query) in answers.iter().zip(queries) {
        let conservative = match query.liability {
            true => answer.borrow_value >= answer.value,
            false => answer.borrow_value <= answer.value,
        };
        require!(conservative, VannaError::InvalidAgentAnswer);
    }
    Ok(answers)
}

/// The validator's permit for a call. The validator reads the call's accounts by key from `context`, so it is passed
/// no account.
#[inline(never)]
pub fn review<'info>(validator: &AccountInfo<'info>, context: &CallContext) -> Result<CallPermit> {
    let mut data = REVIEW_CALL.to_vec();
    context.serialize(&mut data)?;
    invoke_readonly(validator, &[], data)?;
    read_answer(validator.key)
}

/// The oracle's value for a margin's account at the venue. The answer must be cautious: `borrow_value` at most `value`.
#[inline(never)]
pub fn get_venue_price<'info>(
    oracle: &AccountInfo<'info>,
    accounts: &[AccountInfo<'info>],
    query: &VenueQuery,
) -> Result<VenuePrice> {
    let mut data = GET_VENUE_PRICE.to_vec();
    query.serialize(&mut data)?;
    invoke_readonly(oracle, accounts, data)?;
    let answer: VenuePrice = read_answer(oracle.key)?;
    require!(answer.borrow_value <= answer.value, VannaError::InvalidAgentAnswer);
    Ok(answer)
}

/// The validator's permit for a call to the venue. Unlike `review`, the validator is passed the call's accounts, in
/// order (it checks they are the keys in `context`): it reads Phoenix's exchange and asset map to see which market an
/// order trades.
#[inline(never)]
pub fn review_venue<'info>(
    validator: &AccountInfo<'info>,
    accounts: &[AccountInfo<'info>],
    context: &CallContext,
) -> Result<CallPermit> {
    let mut data = REVIEW_CALL.to_vec();
    context.serialize(&mut data)?;
    invoke_readonly(validator, accounts, data)?;
    read_answer(validator.key)
}

/// Account lists, instruction data and call keys for a run of calls to other programs, reused from one call to the
/// next. The program's allocator never frees, so a loop that built them afresh for every call would run out of heap
/// after a few calls; a venue liquidation makes up to `MAX_VENUE_LIQUIDATION_CALLS` calls, each reviewed first.
pub struct CpiBuffers<'info> {
    metas: Vec<AccountMeta>,
    infos: Vec<AccountInfo<'info>>,
    data: Vec<u8>,
}

impl<'info> CpiBuffers<'info> {
    pub fn with_capacity(accounts: usize, data: usize) -> Self {
        Self {
            metas: Vec::with_capacity(accounts),
            infos: Vec::with_capacity(accounts.saturating_add(1)),
            data: Vec::with_capacity(data),
        }
    }

    /// The validator's permit for a call a liquidation makes at the venue, passed the call's accounts in order (the
    /// validator checks they are the keys the context names). The context is written as `CallContext` serializes it,
    /// straight from the call.
    pub fn review_liquidation(
        &mut self,
        validator: &AccountInfo<'info>,
        target_program: &Pubkey,
        call_data: &[u8],
        call: &[AccountInfo<'info>],
        margin: &Pubkey,
        authority: &Pubkey,
    ) -> Result<CallPermit> {
        let count = u32::try_from(call.len()).map_err(|_| VannaError::InvalidCallAccounts)?;
        self.data.clear();
        self.data.extend_from_slice(&REVIEW_LIQUIDATION_CALL);
        target_program.serialize(&mut self.data)?;
        call_data.serialize(&mut self.data)?;
        count.serialize(&mut self.data)?;
        for account in call {
            account.key.serialize(&mut self.data)?;
        }
        margin.serialize(&mut self.data)?;
        authority.serialize(&mut self.data)?;
        self.invoke(validator, call, None)?;
        read_answer(validator.key)
    }

    /// Calls `program` with `data` as `signer` (signing with `signer_seeds`), each account as writable as it was passed.
    pub fn invoke_as(
        &mut self,
        program: &AccountInfo<'info>,
        call: &[AccountInfo<'info>],
        data: &[u8],
        signer: &Pubkey,
        signer_seeds: &[&[&[u8]]],
    ) -> Result<()> {
        self.data.clear();
        self.data.extend_from_slice(data);
        self.invoke(program, call, Some((signer, signer_seeds)))
    }

    /// Calls `program` with the data in the buffer and `call`'s accounts, all read-only when no signer is given.
    fn invoke(
        &mut self,
        program: &AccountInfo<'info>,
        call: &[AccountInfo<'info>],
        signer: Option<(&Pubkey, &[&[&[u8]]])>,
    ) -> Result<()> {
        self.metas.clear();
        self.infos.clear();
        for account in call {
            self.metas.push(match signer {
                Some((key, _)) => AccountMeta {
                    pubkey: *account.key,
                    is_signer: account.key == key,
                    is_writable: account.is_writable,
                },
                None => AccountMeta::new_readonly(*account.key, false),
            });
            self.infos.push(account.clone());
        }
        self.infos.push(program.clone());
        let ix = Instruction {
            program_id: *program.key,
            accounts: std::mem::take(&mut self.metas),
            data: std::mem::take(&mut self.data),
        };
        let result = match signer {
            Some((_, seeds)) => invoke_signed(&ix, &self.infos, seeds),
            None => invoke(&ix, &self.infos),
        };
        self.metas = ix.accounts;
        self.data = ix.data;
        result.map_err(Into::into)
    }
}

fn invoke_readonly<'info>(program: &AccountInfo<'info>, accounts: &[AccountInfo<'info>], data: Vec<u8>) -> Result<()> {
    let metas = accounts.iter().map(|a| AccountMeta::new_readonly(a.key(), false)).collect();
    let ix = Instruction { program_id: program.key(), accounts: metas, data };
    // Sized once: growing the list by one would copy it, and the allocator never frees the first copy.
    let mut infos = Vec::with_capacity(accounts.len() + 1);
    infos.extend_from_slice(accounts);
    infos.push(program.clone());
    invoke(&ix, &infos)?;
    Ok(())
}
