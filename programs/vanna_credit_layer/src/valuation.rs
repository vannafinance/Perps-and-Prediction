//! Pricing a margin's positions and the health that decides borrows, withdrawals, external calls and liquidations.
use crate::constants::{BASIS_POINTS, MAX_STALE_COLLATERAL_BPS, UNCAPPED};
use crate::errors::VannaError;
use crate::interface::{get_price, get_venue_price, AgentAccounts, PriceChecks, PriceQuery, PriceResult, VenuePrice, VenueQuery};
use crate::math::{calculate_health, mul_div_ratio, CollateralValuation, DebtValuation, HealthSnapshot};
use crate::state::asset_config::AssetConfig;
use crate::state::venue::Venue;
use anchor_lang::prelude::*;

#[derive(Clone, Copy, Debug)]
pub struct Holding {
    pub asset_index: u16,
    pub oracle: Pubkey,
    pub query: PriceQuery,
    pub cap: u64,
    pub is_debt: bool,
    pub lends: bool,
}

impl Holding {
    pub fn token(asset: &AssetConfig, amount: u64, is_debt: bool) -> Self {
        Self {
            asset_index: asset.asset_index,
            oracle: asset.oracle,
            query: PriceQuery::token(asset.mint, amount, is_debt),
            cap: if is_debt { UNCAPPED } else { asset.max_collateral_per_margin },
            is_debt,
            lends: asset.collateral_enabled,
        }
    }

    pub fn held(&self) -> u64 {
        self.query.amount
    }

    pub fn counted(&self) -> u64 {
        self.query.amount.min(self.cap)
    }

    pub fn set_amount(&mut self, amount: u64) {
        self.query.amount = amount;
    }

    pub fn is_token(&self) -> bool {
        !self.is_debt
    }

    fn is_priced(&self) -> bool {
        self.query.amount > 0
    }
}

/// A margin's account at the perps venue, to value with the venue's oracle.
#[derive(Clone, Copy, Debug)]
pub struct VenueHolding {
    pub oracle: Pubkey,
    pub query: VenueQuery,
}

impl VenueHolding {
    pub fn of(venue: &Venue, margin: Pubkey) -> Self {
        Self { oracle: venue.oracle, query: VenueQuery { program: venue.program_id, margin } }
    }
}

/// A margin's positions, priced. Health is the value of every token the margin holds (farm receipts included) over
/// the value of everything it owes, with no per-asset weights. Two lines apply: borrows, withdrawals and
/// `margin_execute` need it above the borrow line (`ProtocolConfig::borrow_line_wad`, 1.25, so a position is at most
/// 5x its collateral), valuing each position at the oracle's `borrow_value` (a token at the lower of spot and its
/// TWAP, a debt at the higher); a margin at or under the liquidation line (`ProtocolConfig::health_line_wad`, 1.1)
/// can be liquidated, valuing each position at `value`, in full. Price checks decide which prices may count.
pub struct Valuation {
    pub prices: Vec<PriceResult>,
    is_debt: Vec<bool>,
    lends: Vec<bool>,
    /// The margin's account at the perps venue, when valued: it also sits last in `prices`, as collateral, so every
    /// health below counts its equity like a token (`value` for a liquidation, `borrow_value` otherwise).
    pub venue: Option<VenuePrice>,
}

impl Valuation {
    /// Counts the venue account as one more collateral position.
    fn push_venue(&mut self, venue: VenuePrice) {
        self.prices.push(PriceResult { value: venue.value, borrow_value: venue.borrow_value, checks: venue.checks });
        self.is_debt.push(false);
        self.lends.push(true);
        self.venue = Some(venue);
    }

    pub fn borrow_health(&self, required: PriceChecks, line_wad: u128) -> Result<HealthSnapshot> {
        self.require_debt_checks(required)?;
        let health = self.health_with(|slot, price| {
            Ok(match self.is_debt[slot] {
                true => Some(price.borrow_value),
                false => match self.lends[slot] && PriceChecks(price.checks).contains(required) {
                    true => Some(price.borrow_value),
                    false => None,
                },
            })
        })?;
        if !health.is_above(line_wad) {
            return Err(self.refusal(required));
        }
        Ok(health)
    }

    pub fn exec_health(&self) -> Result<HealthSnapshot> {
        self.require_debt_checks(PriceChecks::LIQUIDATION)?;
        for (price, is_debt) in self.prices.iter().zip(&self.is_debt) {
            let checks = PriceChecks(price.checks);
            if *is_debt && !checks.contains(PriceChecks::ALL) {
                require!(checks.contains(PriceChecks::TWAP_FRESH), VannaError::PriceTooDivergentFromTwap);
            }
        }
        self.health_with(|slot, price| {
            let trusted = PriceChecks(price.checks).contains(PriceChecks::ALL);
            Ok(match (self.is_debt[slot], trusted && self.lends[slot]) {
                (true, _) => Some(price.borrow_value),
                (false, true) => Some(price.borrow_value),
                (false, false) => None,
            })
        })
    }

    /// Health for a liquidation, each position at its `value`, in full. Every debt is priced fresh. A token priced
    /// stale counts for nothing; one priced fresh but too uncertain (a confidence interval wider than its bound) counts
    /// at its value. Such tokens together may be at most `MAX_STALE_COLLATERAL_BPS` of the collateral (`StalePrice`,
    /// or `ConfidenceTooWide` once an uncertain price tips it over), and uncertain debts at most that share of the
    /// debt. So a dust holding or a dust debt can never block a close-out.
    pub fn liquidation_health(&self) -> Result<HealthSnapshot> {
        self.require_debt_checks(PriceChecks::FRESH)?;
        let add = |sum: u128, value: u128| sum.checked_add(value).ok_or(VannaError::MathOverflow);
        let (mut stale, mut uncertain, mut total) = (0u128, 0u128, 0u128);
        let (mut uncertain_debt, mut total_debt) = (0u128, 0u128);
        for (slot, price) in self.prices.iter().enumerate() {
            let checks = PriceChecks(price.checks);
            let confident = checks.contains(PriceChecks::CONFIDENCE_OK);
            if self.is_debt[slot] {
                total_debt = add(total_debt, price.value)?;
                if !confident {
                    uncertain_debt = add(uncertain_debt, price.value)?;
                }
                continue;
            }
            total = add(total, price.value)?;
            if !checks.contains(PriceChecks::FRESH) {
                stale = add(stale, price.value)?;
            } else if !confident {
                uncertain = add(uncertain, price.value)?;
            }
        }
        require!(is_minor(stale, total)?, VannaError::StalePrice);
        require!(
            is_minor(add(stale, uncertain)?, total)? && is_minor(uncertain_debt, total_debt)?,
            VannaError::ConfidenceTooWide
        );
        self.health_with(|slot, price| {
            let fresh = PriceChecks(price.checks).contains(PriceChecks::FRESH);
            Ok((self.is_debt[slot] || fresh).then_some(price.value))
        })
    }

    /// The error a refused borrow, withdrawal or call reports: the price check a counted position failed (a stale SOL
    /// price, so SOL did not count), or else `HealthFactorTooLow`. A token that is not collateral never counts toward
    /// borrowing, so its price does not decide the error.
    pub fn refusal(&self, required: PriceChecks) -> Error {
        let checks = (0..self.prices.len())
            .filter(|slot| self.is_debt[*slot] || self.lends[*slot])
            .fold(PriceChecks::ALL, |checks, slot| checks.intersection(PriceChecks(self.prices[slot].checks)));
        match require_checks(checks, required) {
            Err(error) => error,
            Ok(()) => VannaError::HealthFactorTooLow.into(),
        }
    }

    fn require_debt_checks(&self, required: PriceChecks) -> Result<()> {
        for (price, is_debt) in self.prices.iter().zip(&self.is_debt) {
            if *is_debt {
                require_checks(PriceChecks(price.checks), required)?;
            }
        }
        Ok(())
    }

    fn health_with(&self, counts: impl Fn(usize, &PriceResult) -> Result<Option<u128>>) -> Result<HealthSnapshot> {
        let mut collaterals = Vec::new();
        let mut debts = Vec::new();
        for (slot, price) in self.prices.iter().enumerate() {
            match (counts(slot, price)?, self.is_debt[slot]) {
                (Some(value), true) => debts.push(DebtValuation { debt_value: value }),
                (Some(value), false) => collaterals.push(CollateralValuation { collateral_value: value }),
                (None, _) => {}
            }
        }
        calculate_health(&collaterals, &debts)
    }
}

/// Whether `part` is at most `MAX_STALE_COLLATERAL_BPS` of `whole`: how much untrusted value a liquidation tolerates.
fn is_minor(part: u128, whole: u128) -> Result<bool> {
    let part = part.checked_mul(u128::from(BASIS_POINTS)).ok_or(VannaError::MathOverflow)?;
    let allowed = whole.checked_mul(u128::from(MAX_STALE_COLLATERAL_BPS)).ok_or(VannaError::MathOverflow)?;
    Ok(part <= allowed)
}

pub fn require_checks(checks: PriceChecks, required: PriceChecks) -> Result<()> {
    let missing = checks.missing(required);
    require!(!missing.contains(PriceChecks::FRESH), VannaError::StalePrice);
    require!(!missing.contains(PriceChecks::TWAP_OK), VannaError::PriceTooDivergentFromTwap);
    require!(!missing.contains(PriceChecks::CONFIDENCE_OK), VannaError::ConfidenceTooWide);
    Ok(())
}

/// The oracles that price `holdings`, each once: the programs whose accounts an instruction's agent segments carry.
pub fn agents_of(holdings: &[Holding]) -> Vec<Pubkey> {
    let mut agents: Vec<Pubkey> = Vec::new();
    for key in holdings.iter().map(|h| h.oracle) {
        if !agents.contains(&key) {
            agents.push(key);
        }
    }
    agents
}

/// `agents_of`, with the venue's oracle when the venue is valued and any `extra` agent (the validator of a venue call).
pub fn agents_with(holdings: &[Holding], venue: Option<&VenueHolding>, extra: &[Pubkey]) -> Vec<Pubkey> {
    let mut agents = agents_of(holdings);
    for key in venue.map(|venue| venue.oracle).iter().chain(extra) {
        if !agents.contains(key) {
            agents.push(*key);
        }
    }
    agents
}

/// `value_holdings`, then the margin's venue account when it has one: everything the margin holds and owes.
#[inline(never)]
pub fn value_margin(holdings: &[Holding], venue: Option<&VenueHolding>, agents: &AgentAccounts) -> Result<Valuation> {
    let mut valuation = value_holdings(holdings, agents)?;
    if let Some(venue) = venue {
        let (program, accounts) = agents.get(&venue.oracle)?;
        valuation.push_venue(get_venue_price(program, accounts, &venue.query)?);
    }
    Ok(valuation)
}

#[inline(never)]
pub fn value_holdings(holdings: &[Holding], agents: &AgentAccounts) -> Result<Valuation> {
    let mut prices = vec![PriceResult { value: 0, borrow_value: 0, checks: PriceChecks::ALL.0 }; holdings.len()];
    let mut done: Vec<bool> = holdings.iter().map(|holding| !holding.is_priced()).collect();
    for i in 0..holdings.len() {
        if done[i] {
            continue;
        }
        let oracle = holdings[i].oracle;
        let members: Vec<usize> = (i..holdings.len()).filter(|j| !done[*j] && holdings[*j].oracle == oracle).collect();
        let queries: Vec<PriceQuery> = members.iter().map(|j| holdings[*j].query).collect();
        let (program, accounts) = agents.get(&oracle)?;
        let answers = get_price(program, accounts, &queries)?;
        for (j, answer) in members.into_iter().zip(answers) {
            prices[j] = answer;
            done[j] = true;
        }
    }
    // Borrowing counts the oracle's `borrow_value`, down to what the asset's per-margin cap lets count.
    for (price, holding) in prices.iter_mut().zip(holdings) {
        if holding.counted() < holding.held() {
            price.borrow_value = mul_div_ratio(price.borrow_value, holding.counted(), holding.held())?;
        }
    }
    Ok(Valuation {
        prices,
        is_debt: holdings.iter().map(|holding| holding.is_debt).collect(),
        lends: holdings.iter().map(|holding| holding.lends).collect(),
        venue: None,
    })
}
