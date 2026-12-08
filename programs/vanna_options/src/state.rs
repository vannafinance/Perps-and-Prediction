use crate::OptionsError;
use anchor_lang::prelude::*;
use anchor_spl::associated_token::get_associated_token_address_with_program_id;
use pyth_solana_receiver_sdk::price_update::{PriceUpdateV2, VerificationLevel};

pub const VENUE: Pubkey = pubkey!("7H8cgAGwHZ5vD3x7Fq3fjxF28FBzvt4zBUHTsfRVhLPy");

pub const CONFIG_SEED: &[u8] = b"config";
pub const ESCROW_SEED: &[u8] = b"escrow";
pub const BUFFER_SEED: &[u8] = b"buffer";
pub const SERIES_SEED: &[u8] = b"series";
pub const POSITION_SEED: &[u8] = b"position";

pub const MAX_UNDERLYINGS: usize = 4;
pub const MAX_LEGS: usize = 8;
pub const MAX_INTENTS: usize = 4;
pub const CONTRACT: u64 = 1_000_000;
pub const BASIS_POINTS: u64 = 10_000;
pub const USDC_DECIMALS: i32 = 6;
pub const MAX_SPREAD_PER_CONTRACT: u64 = 100 * 1_000_000;
/// Longest an order may rest (good-til-time); 0 asks for the venue's default `intent_ttl_secs`.
pub const MAX_ORDER_TTL_SECS: u32 = 7 * 86_400;
/// After this long past expiry, the admin may settle a series that never got a usable first price.
pub const ADMIN_SETTLEMENT_DELAY_SECS: i64 = 7 * 86_400;
/// The admin's late settlement takes a Pyth update from this window after expiry.
pub const ADMIN_SETTLEMENT_WINDOW_SECS: i64 = 86_400;
const SECONDS_PER_HOUR: i64 = 3_600;

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, Default, PartialEq, Eq, InitSpace)]
pub struct Limits {
    pub open_paused: bool,
    pub close_paused: bool,
    pub intent_ttl_secs: u32,
    pub cutoff_secs: u32,
    pub max_intent_usdc: u64,
    pub hourly_open_usdc: u64,
    pub hourly_close_usdc: u64,
    pub settlement_band_bps: u16,
    pub settlement_window_secs: u32,
    pub settlement_fallback_secs: u32,
    pub spread_per_contract: u64,
    pub mark_ttl_secs: u32,
    pub price_max_age_secs: u32,
    pub liquidation_discount_bps: u16,
    pub short_initial_bps: u16,
    pub short_maintenance_bps: u16,
}

impl Limits {
    pub fn validate(&self) -> Result<()> {
        require!((1..=3_600).contains(&self.intent_ttl_secs), OptionsError::InvalidLimits);
        require!(self.cutoff_secs <= 86_400, OptionsError::InvalidLimits);
        require!(self.max_intent_usdc > 0, OptionsError::InvalidLimits);
        require!((1..=1_000).contains(&self.settlement_band_bps), OptionsError::InvalidLimits);
        require!((1..=3_600).contains(&self.settlement_window_secs), OptionsError::InvalidLimits);
        require!(self.settlement_fallback_secs >= 300, OptionsError::InvalidLimits);
        require!(self.spread_per_contract <= MAX_SPREAD_PER_CONTRACT, OptionsError::InvalidLimits);
        require!((1..=86_400).contains(&self.mark_ttl_secs), OptionsError::InvalidLimits);
        require!((1..=3_600).contains(&self.price_max_age_secs), OptionsError::InvalidLimits);
        require!(u64::from(self.liquidation_discount_bps) < BASIS_POINTS, OptionsError::InvalidLimits);
        // Strictly below: the gap is the most time value a mark may claim (`time_value_cap_bps`).
        require!(self.short_maintenance_bps > 0 && self.short_maintenance_bps < self.short_initial_bps, OptionsError::InvalidLimits);
        require!(u64::from(self.short_initial_bps) <= BASIS_POINTS, OptionsError::InvalidLimits);
        Ok(())
    }

    /// The most a contract may be worth above intrinsic, in bps of spot: the gap between a written call's initial
    /// and maintenance collateral. A mark is cut to it, so a mark alone (spot unchanged) can never push a leg
    /// written at the initial requirement under maintenance, and fills the buffer pays are held to it (R2-11).
    pub fn time_value_cap_bps(&self) -> u16 {
        self.short_initial_bps.saturating_sub(self.short_maintenance_bps)
    }

    pub fn spread(&self, amount: u64) -> Result<u64> {
        let value = (u128::from(self.spread_per_contract) * u128::from(amount)).div_ceil(u128::from(CONTRACT));
        u64::try_from(value).map_err(|_| OptionsError::MathOverflow.into())
    }
}

pub fn per_contract(price: u64, amount: u64) -> Result<u64> {
    let value = u128::from(price) * u128::from(amount) / u128::from(CONTRACT);
    u64::try_from(value).map_err(|_| OptionsError::MathOverflow.into())
}

pub fn per_contract_up(price: u64, amount: u64) -> Result<u64> {
    let value = (u128::from(price) * u128::from(amount)).div_ceil(u128::from(CONTRACT));
    u64::try_from(value).map_err(|_| OptionsError::MathOverflow.into())
}

/// `total * part / whole`, rounded down: the share of a leg's collateral that backs `part` of `whole` contracts.
pub fn pro_rata(total: u64, part: u64, whole: u64) -> Result<u64> {
    require!(whole > 0 && part <= whole, OptionsError::MathOverflow);
    u64::try_from(u128::from(total) * u128::from(part) / u128::from(whole)).map_err(|_| OptionsError::MathOverflow.into())
}

fn bps_of(value: u64, bps: u16) -> u64 {
    (u128::from(value) * u128::from(bps) / u128::from(BASIS_POINTS)) as u64
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, Default, PartialEq, Eq, InitSpace)]
pub struct Underlying {
    pub feed_id: [u8; 32],
    pub max_confidence_bps: u16,
    pub listed: bool,
}

#[account]
#[derive(InitSpace)]
pub struct Config {
    /// Changes limits, the operator, underlyings, the treasury, and withdraws from the buffer.
    pub admin: Pubkey,
    /// Proposed by `admin`; becomes admin when it accepts.
    pub pending_admin: Pubkey,
    pub operator: Pubkey,
    pub usdc_mint: Pubkey,
    pub escrow: Pubkey,
    pub buffer: Pubkey,
    pub limits: Limits,
    pub hour: i64,
    pub opened_this_hour: u64,
    pub closed_this_hour: u64,
    pub underlyings: [Underlying; MAX_UNDERLYINGS],
    pub spread_earned: u64,
    pub bump: u8,
    /// The program that owns the positions allowed to sell to the buffer outside the operator (`liquidate_leg`
    /// by the owner) and to cancel their own live intents: Vanna's core, whose margin accounts only sign those
    /// calls inside a liquidation. Unset, no owner may.
    pub integrator: Pubkey,
    /// Series listed and not yet settled, per underlying: an underlying's feed cannot change under them.
    pub unsettled_series: [u16; MAX_UNDERLYINGS],
    pub reserved: [u8; 64],
}

impl Config {
    pub fn address() -> Pubkey {
        Pubkey::find_program_address(&[CONFIG_SEED], &crate::ID).0
    }

    /// An underlying open for new trades.
    pub fn underlying(&self, index: u8) -> Result<&Underlying> {
        let underlying = self.known_underlying(index)?;
        require!(underlying.listed, OptionsError::UnknownUnderlying);
        Ok(underlying)
    }

    /// An underlying that has been set, listed or not: delisting stops new trades but never the liquidation or
    /// settlement of series already open on it.
    pub fn known_underlying(&self, index: u8) -> Result<&Underlying> {
        let underlying = self.underlyings.get(usize::from(index)).ok_or(OptionsError::UnknownUnderlying)?;
        require!(underlying.feed_id != [0u8; 32], OptionsError::UnknownUnderlying);
        Ok(underlying)
    }

    /// Whether `owner` (the account owner of a position's `margin`) is the configured integrator.
    pub fn is_integrator(&self, owner: &Pubkey) -> bool {
        self.integrator != Pubkey::default() && *owner == self.integrator
    }

    pub fn record_open(&mut self, now: i64, usdc: u64) -> Result<()> {
        self.roll(now);
        self.opened_this_hour = self.opened_this_hour.checked_add(usdc).ok_or(OptionsError::MathOverflow)?;
        require!(self.opened_this_hour <= self.limits.hourly_open_usdc, OptionsError::HourlyOpenCap);
        Ok(())
    }

    pub fn record_spread(&mut self, spread: u64) -> Result<()> {
        self.spread_earned = self.spread_earned.checked_add(spread).ok_or(OptionsError::MathOverflow)?;
        Ok(())
    }

    pub fn record_close(&mut self, now: i64, usdc: u64) -> Result<()> {
        self.roll(now);
        self.closed_this_hour = self.closed_this_hour.checked_add(usdc).ok_or(OptionsError::MathOverflow)?;
        require!(self.closed_this_hour <= self.limits.hourly_close_usdc, OptionsError::HourlyCloseCap);
        Ok(())
    }

    fn roll(&mut self, now: i64) {
        let hour = now.div_euclid(SECONDS_PER_HOUR);
        if hour != self.hour {
            self.hour = hour;
            self.opened_this_hour = 0;
            self.closed_this_hour = 0;
        }
    }

    /// The account every payout to `margin` lands in, under each token program USDC may use.
    pub fn margin_usdc_candidates(&self, margin: &Pubkey) -> [Pubkey; 2] {
        [anchor_spl::token::ID, anchor_spl::token_2022::ID].map(|program| get_associated_token_address_with_program_id(margin, &self.usdc_mint, &program))
    }

    pub fn require_margin_usdc(&self, account: &AccountInfo, margin: &Pubkey, token_program: &Pubkey) -> Result<()> {
        let expected = get_associated_token_address_with_program_id(margin, &self.usdc_mint, token_program);
        require_keys_eq!(account.key(), expected, OptionsError::WrongMarginUsdc);
        Ok(())
    }
}

#[account]
#[derive(InitSpace)]
pub struct Series {
    pub underlying: u8,
    pub is_call: bool,
    pub expiry: i64,
    pub strike: u64,
    pub trading: bool,
    pub max_open_amount: u64,
    pub open_amount: u64,
    pub settled: bool,
    pub settlement_price: u64,
    pub short_amount: u64,
    pub mark: u64,
    pub marked_at: i64,
    pub unhedged: i64,
    pub bump: u8,
}

impl Series {
    pub fn address(underlying: u8, is_call: bool, expiry: i64, strike: u64) -> Pubkey {
        Pubkey::find_program_address(
            &[SERIES_SEED, &[underlying], &[is_call as u8], &expiry.to_le_bytes(), &strike.to_le_bytes()],
            &crate::ID,
        )
        .0
    }

    pub fn intrinsic(&self, price: u64) -> u64 {
        match self.is_call {
            true => price.saturating_sub(self.strike),
            false => self.strike.saturating_sub(price),
        }
    }

    pub fn payout(&self, amount: u64) -> Result<u64> {
        per_contract(self.intrinsic(self.settlement_price), amount)
    }

    fn ceiling(&self, spot: u64) -> u64 {
        match self.is_call {
            true => spot,
            false => self.strike,
        }
    }

    /// The most one contract can be worth to the venue at `spot`: intrinsic plus the time-value cap, and never
    /// above what the option could ever pay (spot for a call, the strike for a put). Marks are cut to it and the
    /// buffer never pays more for a contract (`fill_close`, `fill_short`), whatever the operator signs.
    pub fn value_cap(&self, spot: u64, limits: &Limits) -> u64 {
        self.intrinsic(spot).saturating_add(bps_of(spot, limits.time_value_cap_bps())).min(self.ceiling(spot))
    }

    pub fn fresh_mark(&self, spot: u64, now: i64, limits: &Limits) -> Option<u64> {
        let fresh = self.mark > 0 && now < self.expiry && now.saturating_sub(self.marked_at) <= i64::from(limits.mark_ttl_secs);
        fresh.then(|| self.mark.min(self.value_cap(spot, limits)))
    }

    /// Expired but not settled yet: the payout is intrinsic at the first price after expiry, which settlement
    /// fixes. Until then the leg is worth intrinsic at spot, give or take the settlement band, with no time value
    /// and no stale-mark penalty.
    fn awaiting_settlement(&self, now: i64) -> bool {
        !self.settled && now >= self.expiry
    }

    /// The operator's last mark if it was still fresh when the series expired: the venue's own view of what the
    /// contract was worth at expiry, which spot after expiry cannot raise.
    fn mark_at_expiry(&self, limits: &Limits) -> Option<u64> {
        let fresh = self.mark > 0 && self.marked_at <= self.expiry && self.expiry.saturating_sub(self.marked_at) <= i64::from(limits.mark_ttl_secs);
        fresh.then_some(self.mark)
    }

    pub fn long_value(&self, spot: u64, now: i64, limits: &Limits) -> u64 {
        if self.settled {
            return self.intrinsic(self.settlement_price);
        }
        let fair = match self.awaiting_settlement(now) {
            // Spot after expiry does not decide the payout (R2-07): a long counts no more than its mark at
            // expiry, and nothing without one, until settlement fixes it.
            true => self.intrinsic(spot).saturating_sub(bps_of(spot, limits.settlement_band_bps)).min(self.mark_at_expiry(limits).unwrap_or(0)),
            false => self.fresh_mark(spot, now, limits).unwrap_or(0).max(self.intrinsic(spot)),
        };
        fair.saturating_sub(bps_of(fair, limits.liquidation_discount_bps))
    }

    pub fn short_cost(&self, spot: u64, now: i64, limits: &Limits) -> u64 {
        if self.settled {
            return self.intrinsic(self.settlement_price);
        }
        let intrinsic = self.intrinsic(spot);
        let fair = match (self.awaiting_settlement(now), self.fresh_mark(spot, now, limits)) {
            (true, _) => intrinsic.saturating_add(bps_of(spot, limits.settlement_band_bps)),
            (false, Some(mark)) => mark.max(intrinsic),
            (false, None) => intrinsic.saturating_add(bps_of(spot, limits.short_maintenance_bps)),
        };
        fair.saturating_add(bps_of(fair, limits.liquidation_discount_bps)).min(self.ceiling(spot))
    }

    /// USDC a written leg of `amount` contracts must hold.
    ///
    /// A put is cash-secured: it can never cost more than its strike (`ceiling`), so its strike, rounded up,
    /// is the requirement at any price and the leg can never run past its collateral. A call has no ceiling,
    /// so it needs its fair value plus `bps` of spot, and a keeper closes it when it falls below maintenance.
    pub fn required_collateral(&self, spot: u64, now: i64, limits: &Limits, bps: u16, amount: u64) -> Result<u64> {
        if !self.is_call {
            return per_contract_up(self.strike, amount);
        }
        let fair = self.fresh_mark(spot, now, limits).unwrap_or(0).max(self.intrinsic(spot));
        per_contract(fair.saturating_add(bps_of(spot, bps)), amount)
    }

    pub fn open_for_trading(&self, now: i64, cutoff_secs: u32) -> Result<()> {
        require!(self.trading, OptionsError::SeriesNotTrading);
        require!(now < self.expiry.saturating_sub(i64::from(cutoff_secs)), OptionsError::SeriesExpiring);
        Ok(())
    }

    pub fn add_open(&mut self, amount: u64) -> Result<()> {
        self.open_amount = self.open_amount.checked_add(amount).ok_or(OptionsError::MathOverflow)?;
        require!(self.open_amount <= self.max_open_amount, OptionsError::SeriesFull);
        Ok(())
    }

    pub fn remove_open(&mut self, amount: u64) -> Result<()> {
        self.open_amount = self.open_amount.checked_sub(amount).ok_or(OptionsError::MathOverflow)?;
        Ok(())
    }

    pub fn add_short(&mut self, amount: u64) -> Result<()> {
        self.short_amount = self.short_amount.checked_add(amount).ok_or(OptionsError::MathOverflow)?;
        require!(self.short_amount <= self.max_open_amount, OptionsError::SeriesFull);
        Ok(())
    }

    pub fn remove_short(&mut self, amount: u64) -> Result<()> {
        self.short_amount = self.short_amount.checked_sub(amount).ok_or(OptionsError::MathOverflow)?;
        Ok(())
    }

    pub fn add_unhedged(&mut self, contracts: i64) -> Result<()> {
        self.unhedged = self.unhedged.checked_add(contracts).ok_or(OptionsError::MathOverflow)?;
        Ok(())
    }
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, Default, PartialEq, Eq, InitSpace)]
pub enum Side {
    #[default]
    Long,
    Short,
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, Default, PartialEq, Eq, InitSpace)]
pub struct Leg {
    pub series: Pubkey,
    pub side: Side,
    pub amount: u64,
    pub closing: u64,
    pub collateral: u64,
}

impl Leg {
    pub fn is_empty(&self) -> bool {
        self.amount == 0 && self.closing == 0
    }

    /// Contracts not already promised to a close or cover intent. A short leg's `collateral` backs exactly
    /// these: a cover moves its share into the intent's `reserved`.
    pub fn free(&self) -> u64 {
        self.amount.saturating_sub(self.closing)
    }
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, Default, PartialEq, Eq, InitSpace)]
pub enum IntentKind {
    #[default]
    None,
    Open,
    Close,
    OpenShort,
    CloseShort,
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, Default, PartialEq, Eq, InitSpace)]
pub struct Intent {
    pub id: u64,
    pub kind: IntentKind,
    pub series: Pubkey,
    pub amount: u64,
    pub limit: u64,
    /// USDC this intent moved from the margin into escrow.
    pub escrowed: u64,
    pub created_at: i64,
    /// For a cover: the share of the short leg's collateral set aside to pay for it (already in escrow).
    pub reserved: u64,
    /// Last second the operator may fill this intent; after it anyone may cancel it.
    pub expires_at: i64,
    /// The margin's owner asked to cancel; the operator cancels it unless it is already being filled.
    pub cancel_requested: bool,
}

impl Intent {
    pub fn is_live(&self, now: i64) -> bool {
        now <= self.expires_at
    }

    /// Everything this intent holds in escrow.
    pub fn funds(&self) -> Result<u64> {
        self.escrowed.checked_add(self.reserved).ok_or_else(|| OptionsError::MathOverflow.into())
    }
}

/// When an intent submitted at `now` stops being fillable: the venue default, or a good-til-time of up to
/// `MAX_ORDER_TTL_SECS`, never past `last` (the series' cutoff for opens, its expiry for closes).
pub fn intent_expiry(now: i64, ttl_secs: u32, limits: &Limits, last: i64) -> Result<i64> {
    let ttl = if ttl_secs == 0 { limits.intent_ttl_secs } else { ttl_secs };
    require!(ttl <= MAX_ORDER_TTL_SECS, OptionsError::InvalidTtl);
    let expires_at = now.saturating_add(i64::from(ttl)).min(last);
    require!(expires_at > now, OptionsError::SeriesExpiring);
    Ok(expires_at)
}

#[account]
#[derive(InitSpace)]
pub struct Position {
    pub margin: Pubkey,
    pub next_intent_id: u64,
    pub legs: [Leg; MAX_LEGS],
    pub intents: [Intent; MAX_INTENTS],
    pub bump: u8,
}

impl Position {
    pub fn address(margin: &Pubkey) -> Pubkey {
        Pubkey::find_program_address(&[POSITION_SEED, margin.as_ref()], &crate::ID).0
    }

    pub fn is_open(&self) -> bool {
        self.legs.iter().any(|leg| !leg.is_empty()) || self.intents.iter().any(|intent| intent.kind != IntentKind::None)
    }

    pub fn intent_slot(&self, id: u64) -> Result<usize> {
        self.intents
            .iter()
            .position(|intent| intent.kind != IntentKind::None && intent.id == id)
            .ok_or_else(|| OptionsError::UnknownIntent.into())
    }

    pub fn free_intent_slot(&self) -> Result<usize> {
        self.intents
            .iter()
            .position(|intent| intent.kind == IntentKind::None)
            .ok_or_else(|| OptionsError::TooManyIntents.into())
    }

    pub fn leg_slot(&self, series: &Pubkey) -> Option<usize> {
        self.legs.iter().position(|leg| !leg.is_empty() && leg.series == *series)
    }

    /// Checked when an open or a write is submitted, so its fill cannot be made to fail later: the order may not
    /// sit beside a pending order for the other side of the same series, and if it needs a new leg, the pending
    /// orders must not already claim every empty one.
    pub fn reserve_leg_for(&self, series: &Pubkey, side: Side) -> Result<()> {
        let (same, opposite) = match side {
            Side::Long => (IntentKind::Open, IntentKind::OpenShort),
            Side::Short => (IntentKind::OpenShort, IntentKind::Open),
        };
        require!(!self.intents.iter().any(|i| i.kind == opposite && i.series == *series), OptionsError::OppositeLegOpen);
        if let Some(slot) = self.leg_slot(series) {
            require!(self.legs[slot].side == side, OptionsError::OppositeLegOpen);
            return Ok(());
        }
        if self.intents.iter().any(|i| i.kind == same && i.series == *series) {
            return Ok(());
        }
        let mut claimed = [Pubkey::default(); MAX_INTENTS];
        let mut count = 0;
        for intent in self.intents.iter().filter(|i| matches!(i.kind, IntentKind::Open | IntentKind::OpenShort)) {
            if self.leg_slot(&intent.series).is_none() && !claimed[..count].contains(&intent.series) {
                claimed[count] = intent.series;
                count += 1;
            }
        }
        let empty = self.legs.iter().filter(|leg| leg.is_empty()).count();
        require!(count < empty, OptionsError::TooManyLegs);
        Ok(())
    }

    pub fn leg_slot_for_open(&self, series: &Pubkey, side: Side) -> Result<usize> {
        if let Some(slot) = self.leg_slot(series) {
            require!(self.legs[slot].side == side, OptionsError::OppositeLegOpen);
            return Ok(slot);
        }
        self.legs.iter().position(Leg::is_empty).ok_or_else(|| OptionsError::TooManyLegs.into())
    }

    pub fn next_id(&mut self) -> Result<u64> {
        let id = self.next_intent_id;
        self.next_intent_id = id.checked_add(1).ok_or(OptionsError::MathOverflow)?;
        Ok(id)
    }
}

pub struct PythPrice {
    pub usdc: u64,
    pub publish_time: i64,
    pub prev_publish_time: i64,
    pub confidence_ok: bool,
}

pub fn feed_account(feed_id: &[u8; 32]) -> Pubkey {
    Pubkey::find_program_address(&[&0u16.to_le_bytes(), feed_id], &pyth_solana_receiver_sdk::PYTH_PUSH_ORACLE_ID).0
}

pub fn live_spot(account: &AccountInfo, underlying: &Underlying, now: i64, limits: &Limits) -> Result<u64> {
    require_keys_eq!(*account.key, feed_account(&underlying.feed_id), OptionsError::InvalidPythAccount);
    let pyth = read_pyth(account, underlying)?;
    require!(pyth.confidence_ok, OptionsError::PythConfidenceTooWide);
    require!(now.abs_diff(pyth.publish_time) <= u64::from(limits.price_max_age_secs), OptionsError::StalePythPrice);
    Ok(pyth.usdc)
}

pub fn read_pyth(account: &AccountInfo, underlying: &Underlying) -> Result<PythPrice> {
    require_keys_eq!(*account.owner, pyth_solana_receiver_sdk::ID, OptionsError::InvalidPythAccount);
    let data = account.try_borrow_data()?;
    let update = PriceUpdateV2::try_deserialize(&mut &data[..]).map_err(|_| OptionsError::InvalidPythAccount)?;
    require!(update.verification_level.gte(VerificationLevel::Full), OptionsError::InvalidPythAccount);
    let message = &update.price_message;
    require!(message.feed_id == underlying.feed_id, OptionsError::InvalidPythAccount);
    require!(message.price > 0, OptionsError::InvalidPythAccount);
    let confidence_ok = u128::from(message.conf) * u128::from(BASIS_POINTS) <= message.price as u128 * u128::from(underlying.max_confidence_bps);
    let shift = message.exponent + USDC_DECIMALS;
    let price = message.price as u128;
    let usdc = match shift >= 0 {
        true => price.checked_mul(10u128.checked_pow(shift as u32).ok_or(OptionsError::MathOverflow)?),
        false => 10u128.checked_pow(shift.unsigned_abs()).map(|scale| price / scale),
    }
    .ok_or(OptionsError::MathOverflow)?;
    let usdc = u64::try_from(usdc).map_err(|_| OptionsError::MathOverflow)?;
    require!(usdc > 0, OptionsError::InvalidPythAccount);
    Ok(PythPrice { usdc, publish_time: message.publish_time, prev_publish_time: message.prev_publish_time, confidence_ok })
}
