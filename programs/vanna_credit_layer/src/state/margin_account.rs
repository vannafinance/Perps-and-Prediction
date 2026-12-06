use crate::constants::{MARGIN_SEED, MAX_ASSETS};
use crate::errors::VannaError;
use crate::state::protocol_config::TokenLimit;
use anchor_lang::prelude::*;

pub const EMPTY_ASSET_INDEX: u16 = u16::MAX;

/// Asset indexes a margin's held-token bitmap can name.
pub const HELD_TOKEN_SLOTS: u16 = 256;

#[account]
#[derive(InitSpace)]
pub struct MarginAccount {
    pub authority: Pubkey,
    /// How many of `debt_asset_indexes` are in use.
    pub debt_count: u8,
    /// The assets this margin owes, `EMPTY_ASSET_INDEX` in unused slots.
    pub debt_asset_indexes: [u16; MAX_ASSETS],
    /// Counts this margin's events, so an indexer can order them and notice a gap.
    pub event_sequence: u64,
    pub bump: u8,
    /// One bit per asset index: the allowed tokens this margin holds. Only these count as its collateral.
    pub held_token_bits: [u64; 4],
    /// The margin has an account at the perps venue (collateral or a position there): every valuation then counts the
    /// venue, and a liquidation closes it first. Set from the oracle's answer after each venue call.
    pub venue_active: bool,
    pub reserved: [u8; 4],
}

/// The tokens whose vault balances count as a margin's collateral, as an instruction sees them.
///
/// A margin counts only the tokens it holds: the ones it deposited, borrowed, or moved through a `margin_execute`
/// call. A balance anyone else sends to one of its vaults does not count, so it can neither push the margin past the
/// protocol's per-margin token limit nor make a liquidation read more accounts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeldTokens {
    pub bits: [u64; 4],
}

impl HeldTokens {
    /// Whether the margin holds this token, so its vault balance counts as collateral.
    pub fn holds(&self, asset_index: u16) -> bool {
        asset_index < HELD_TOKEN_SLOTS && self.bits[usize::from(asset_index) / 64] & (1 << (asset_index % 64)) != 0
    }

    pub fn hold(&mut self, asset_index: u16) -> Result<()> {
        require!(asset_index < HELD_TOKEN_SLOTS, VannaError::TooManyAssets);
        self.bits[usize::from(asset_index) / 64] |= 1 << (asset_index % 64);
        Ok(())
    }

    pub fn release(&mut self, asset_index: u16) {
        if asset_index < HELD_TOKEN_SLOTS {
            self.bits[usize::from(asset_index) / 64] &= !(1 << (asset_index % 64));
        }
    }

    /// The tokens held: the number the per-margin limit counts. A token taken off the allow-list still takes its slot
    /// until the owner withdraws it, so putting it back on the list can never leave a margin over the limit, which
    /// bounds what a liquidation close-out has to list.
    pub fn count(&self) -> usize {
        self.bits.iter().map(|word| word.count_ones() as usize).sum()
    }
}

impl MarginAccount {
    pub fn new_empty(authority: Pubkey, bump: u8) -> Self {
        Self {
            authority,
            debt_count: 0,
            debt_asset_indexes: [EMPTY_ASSET_INDEX; MAX_ASSETS],
            event_sequence: 0,
            bump,
            held_token_bits: [0; 4],
            venue_active: false,
            reserved: [0u8; 4],
        }
    }

    /// The margin's PDA seeds, for signing as the owner of its vaults.
    pub fn seeds(&self) -> [&[u8]; 3] {
        [MARGIN_SEED, self.authority.as_ref(), std::slice::from_ref(&self.bump)]
    }

    /// The held tokens an instruction works with.
    pub fn held_tokens(&self) -> HeldTokens {
        HeldTokens { bits: self.held_token_bits }
    }

    /// Saves `held` at the end of an instruction that may add tokens. The `added` tokens (the instruction moved
    /// them in or out of the margin for its owner) become held when they are allowed, and each `observed` vault
    /// left empty is released. Holding a token the margin did not hold before, past the limit, fails; a margin
    /// over the limit (the admin lowered it) keeps working with the tokens it already holds.
    pub fn commit_held_tokens(
        &mut self,
        mut held: HeldTokens,
        limit: &TokenLimit,
        added: &[u16],
        observed: &[(u16, u64)],
    ) -> Result<()> {
        let before = self.held_token_bits;
        for index in added.iter().copied().filter(|index| limit.is_allowed(*index)) {
            held.hold(index)?;
        }
        self.release_empty(&mut held, observed);
        let grew = held.bits.iter().zip(before.iter()).any(|(after, before)| after & !before != 0);
        let max = usize::from(limit.max_tokens);
        require!(!grew || held.count() <= max, VannaError::TooManyTokensHeld);
        self.held_token_bits = held.bits;
        Ok(())
    }

    /// Releases each held token whose vault an instruction `observed` empty. Releasing never fails and never
    /// lowers health (an empty vault counts for nothing), so instructions that add no tokens call this alone.
    pub fn release_empty_tokens(&mut self, observed: &[(u16, u64)]) {
        let mut held = self.held_tokens();
        self.release_empty(&mut held, observed);
        self.held_token_bits = held.bits;
    }

    fn release_empty(&self, held: &mut HeldTokens, observed: &[(u16, u64)]) {
        for (index, amount) in observed {
            if *amount == 0 {
                held.release(*index);
            }
        }
    }

    /// Holds a token a venue liquidation paid into the margin, whatever the per-margin limit: the close-out that
    /// follows must seize it. The limit only bounds what a close-out lists, and this adds at most the venue's one
    /// collateral token.
    pub fn hold_seizable(&mut self, asset_index: u16) -> Result<()> {
        let mut held = self.held_tokens();
        held.hold(asset_index)?;
        self.held_token_bits = held.bits;
        Ok(())
    }

    pub fn is_debt_active(&self, asset_index: u16) -> bool {
        self.debt_asset_indexes.contains(&asset_index)
    }

    pub fn add_active_debt(&mut self, asset_index: u16) -> Result<()> {
        require!(!self.is_debt_active(asset_index), VannaError::DuplicateAssetIndex);
        let slot =
            self.debt_asset_indexes.iter_mut().find(|v| **v == EMPTY_ASSET_INDEX).ok_or(VannaError::TooManyAssets)?;
        *slot = asset_index;
        self.debt_count = self.debt_count.checked_add(1).ok_or(VannaError::MathOverflow)?;
        Ok(())
    }

    pub fn remove_active_debt(&mut self, asset_index: u16) -> Result<()> {
        let slot = self
            .debt_asset_indexes
            .iter_mut()
            .find(|v| **v == asset_index)
            .ok_or(VannaError::IncompletePositionAccounts)?;
        *slot = EMPTY_ASSET_INDEX;
        self.debt_count = self.debt_count.checked_sub(1).ok_or(VannaError::MathUnderflow)?;
        Ok(())
    }

    pub fn active_debt_indexes(&self) -> impl Iterator<Item = u16> + '_ {
        self.debt_asset_indexes.iter().copied().filter(|v| *v != EMPTY_ASSET_INDEX)
    }

    /// No debt left: the margin may be closed. It may still hold tokens.
    pub fn is_debt_free(&self) -> bool {
        self.debt_count == 0
    }

    pub fn next_event_sequence(&mut self) -> Result<u64> {
        self.event_sequence = self.event_sequence.checked_add(1).ok_or(VannaError::MathOverflow)?;
        Ok(self.event_sequence)
    }
}
