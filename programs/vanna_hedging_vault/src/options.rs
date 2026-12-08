//! A gamma vault's options venue: Vanna's options program (`vanna_options`, its own protocol in
//! programs/vanna_options). The vault's authority owns one position there and writes calls through it.
//!
//! The venue takes every order as an intent. The owner escrows USDC (`submit_short`: the call's collateral), and the
//! venue's operator fills it once its hedge on Derive is done, paying the premium into the owner's USDC account, which
//! for a vault is its idle cash. A call that expires settles at the first Pyth price after expiry, and
//! `settle_position` (anyone may call it) pays what is left of the collateral back there too.
//!
//! The vault values its position as Vanna's oracle does, from the venue's own accounts, in two ways:
//! - `exit_value`: escrow and collateral, less buying every call back at the venue's liquidation price (its fresh mark
//!   plus its discount). Withdrawals are paid at this, and the oracle counts the same.
//! - `entry_value`: the calls bought back at the fresh mark itself. Deposits are priced at this: the depositor never
//!   buys in below what the holders' calls are worth.
//!
//! Either way a written call costs at most the USDC behind it (`backing`): past that the venue takes the shortfall from
//! its own buffer, at settlement and in a liquidation alike, so the vault never pays it. The keeper is held to the same
//! line: it pays no more than that to buy calls back and adds none to calls already in the money by more.
//!
//! A call that has no fresh mark, or that expired and waits for settlement, has no price the vault trusts: then nothing
//! that moves value between holders runs (`OptionMarkStale`) until the operator marks it or the series settles.
use crate::state::{VaultError, MAX_GAMMA_SERIES};
use anchor_lang::prelude::*;
use vanna_options::state::{per_contract, Config as Venue, IntentKind, Leg, Position, Series, Side};

pub use vanna_options::state::{CONTRACT, VENUE};
pub use vanna_options::ID as OPTIONS_PROGRAM_ID;

/// The venue's position of `owner` (a vault authority).
pub fn position_address(owner: &Pubkey) -> Pubkey {
    Position::address(owner)
}

/// An options account straight onto the heap (a `Position` is close to 1 KB, the stack frame 4 KB), checked to be the
/// venue's.
#[inline(never)]
pub fn read_options<T: AccountDeserialize>(info: &AccountInfo) -> Result<Box<T>> {
    require_keys_eq!(*info.owner, OPTIONS_PROGRAM_ID, VaultError::InvalidOptionsAccount);
    let data = info.try_borrow_data()?;
    T::try_deserialize(&mut &data[..]).map(Box::new).map_err(|_| VaultError::InvalidOptionsAccount.into())
}

/// The venue's configuration, at its one address.
pub fn read_venue(info: &AccountInfo) -> Result<Box<Venue>> {
    require_keys_eq!(*info.key, VENUE, VaultError::InvalidOptionsAccount);
    read_options(info)
}

/// `bps` of `value`, rounded down.
pub fn bps_of(value: u64, bps: u16) -> u64 {
    (u128::from(value) * u128::from(bps) / crate::state::BPS_SCALE) as u64
}

/// Spot from the venue's own Pyth feed for `underlying`: the price it fills, settles and liquidates with. Refused when
/// stale or too wide, as the venue refuses it.
pub fn spot(venue: &Venue, underlying: u8, price_update: &AccountInfo, now: i64) -> Result<u64> {
    let underlying = venue.known_underlying(underlying)?;
    vanna_options::state::live_spot(price_update, underlying, now, &venue.limits)
}

/// The vault's options position, valued in USDC (6 dp).
#[derive(Clone, Copy, Debug, Default)]
pub struct OptionsBook {
    pub exit_value: i128,
    pub entry_value: i128,
    /// Calls written and not settled yet, in contracts (6 dp).
    pub written: u64,
    /// Calls being written: submitted and not filled yet.
    pub writing: u64,
    /// Every series the position has a leg or an order in.
    pub series: [Pubkey; MAX_GAMMA_SERIES + 1],
    pub series_count: usize,
}

impl OptionsBook {
    fn note_series(&mut self, series: &Pubkey) -> Result<()> {
        if !self.series[..self.series_count].contains(series) {
            // One slot more than the cap, so a position past it is still read (and refused where it matters).
            require!(self.series_count < self.series.len(), VaultError::TooManySeries);
            self.series[self.series_count] = *series;
            self.series_count += 1;
        }
        Ok(())
    }

    /// Whether writing in `series` keeps the position within `MAX_GAMMA_SERIES`.
    pub fn room_for(&self, series: &Pubkey) -> bool {
        self.series[..self.series_count].contains(series) || self.series_count < MAX_GAMMA_SERIES
    }
}

/// The series of every leg, found by key among `accounts`: each checked to be the venue's, on the vault's underlying.
#[inline(never)]
fn leg_series<'info>(accounts: &[AccountInfo<'info>], key: &Pubkey, underlying: u8) -> Result<Box<Series>> {
    let info = accounts.iter().find(|info| info.key == key).ok_or(VaultError::InvalidOptionsAccount)?;
    let series: Box<Series> = read_options(info)?;
    require!(series.underlying == underlying, VaultError::InvalidOptionsAccount);
    Ok(series)
}

/// The position valued at `spot` (any value when it holds no leg). `accounts` holds every leg's series.
///
/// Every leg must be a written call (the vault never buys options). A leg whose series settled is worth its fixed
/// payout; one still live needs a fresh mark; one expired and not settled has no price yet.
#[inline(never)]
pub fn value_position<'info>(
    position: &Position,
    venue: &Venue,
    underlying: u8,
    accounts: &[AccountInfo<'info>],
    spot: u64,
    now: i64,
) -> Result<OptionsBook> {
    let limits = &venue.limits;
    let mut book = OptionsBook::default();
    let mut assets: u64 = 0;
    let (mut exit_cost, mut entry_cost) = (0u64, 0u64);
    for leg in position.legs.iter().filter(|leg| !leg.is_empty()) {
        require!(leg.side == Side::Short, VaultError::UnexpectedOptionLeg);
        book.note_series(&leg.series)?;
        let series = leg_series(accounts, &leg.series, underlying)?;
        // Every contract the leg holds, including any a pending buy-back has promised (their share of the
        // collateral sits in that order's `reserved`, counted below).
        let (exit, entry) = if series.settled {
            let payout = series.intrinsic(series.settlement_price);
            (payout, payout)
        } else {
            require!(now < series.expiry, VaultError::OptionMarkStale);
            let mark = series.fresh_mark(spot, now, limits).ok_or(VaultError::OptionMarkStale)?;
            book.written = book.written.checked_add(leg.amount).ok_or(VaultError::MathOverflow)?;
            (series.short_cost(spot, now, limits), mark.max(series.intrinsic(spot)))
        };
        // A written call costs the vault at most the USDC behind it: the venue never takes more from a short, at
        // settlement or in a liquidation (anyone's to call), and takes the rest from its own buffer. Counted at more,
        // the vault would be worth less until someone settled or liquidated the calls, and a holder could buy in just
        // before and leave just after with the other holders' value.
        let backing = backing(position, leg)?;
        assets = assets.checked_add(leg.collateral).ok_or(VaultError::MathOverflow)?;
        exit_cost = exit_cost.checked_add(per_contract(exit, leg.amount)?.min(backing)).ok_or(VaultError::MathOverflow)?;
        entry_cost = entry_cost.checked_add(per_contract(entry, leg.amount)?.min(backing)).ok_or(VaultError::MathOverflow)?;
    }
    for intent in position.intents.iter().filter(|intent| intent.kind != IntentKind::None) {
        require!(matches!(intent.kind, IntentKind::OpenShort | IntentKind::CloseShort), VaultError::UnexpectedOptionLeg);
        book.note_series(&intent.series)?;
        assets = assets.checked_add(intent.funds()?).ok_or(VaultError::MathOverflow)?;
        if intent.kind == IntentKind::OpenShort {
            book.writing = book.writing.checked_add(intent.amount).ok_or(VaultError::MathOverflow)?;
        }
    }
    book.exit_value = i128::from(assets) - i128::from(exit_cost);
    book.entry_value = i128::from(assets) - i128::from(entry_cost);
    Ok(book)
}

/// The USDC behind a written leg: its collateral, and the share of it a pending buy-back set aside (in that order's
/// escrow). The most the venue can take for the leg.
pub fn backing(position: &Position, leg: &Leg) -> Result<u64> {
    position
        .intents
        .iter()
        .filter(|intent| intent.kind == IntentKind::CloseShort && intent.series == leg.series)
        .try_fold(leg.collateral, |total, intent| total.checked_add(intent.reserved))
        .ok_or_else(|| VaultError::MathOverflow.into())
}

/// The vault's written leg in `series`, if it holds one.
pub fn short_leg<'a>(position: &'a Position, series: &Pubkey) -> Option<&'a Leg> {
    position.legs.iter().find(|leg| !leg.is_empty() && leg.side == Side::Short && leg.series == *series)
}

/// Whether the position holds a leg whose value moves with spot.
pub fn needs_spot(position: &Position) -> bool {
    position.legs.iter().any(|leg| !leg.is_empty())
}

/// Calls the position has written and not settled, in contracts: what the perp long may reach. Reads only the legs'
/// series (no price).
#[inline(never)]
pub fn written_calls<'info>(position: &Position, underlying: u8, accounts: &[AccountInfo<'info>]) -> Result<u64> {
    let mut written = 0u64;
    for leg in position.legs.iter().filter(|leg| !leg.is_empty() && leg.side == Side::Short) {
        let series = leg_series(accounts, &leg.series, underlying)?;
        if !series.settled {
            written = written.checked_add(leg.amount).ok_or(VaultError::MathOverflow)?;
        }
    }
    Ok(written)
}

/// `contracts` (6 dp, one whole asset each) in Phoenix base lots of the market (`10^base_lot_decimals` per whole asset),
/// rounded down.
pub fn contracts_to_lots(contracts: u64, base_lot_decimals: u8) -> Result<u64> {
    let lots = u128::from(contracts)
        .checked_mul(10u128.pow(u32::from(base_lot_decimals)))
        .ok_or(VaultError::MathOverflow)?
        / u128::from(CONTRACT);
    u64::try_from(lots).map_err(|_| VaultError::MathOverflow.into())
}

// ---------------------------------------------------------------- calls into the venue, signed by the vault authority

/// Asks the venue to cancel the order `intent_id` of `authority`'s position.
pub fn request_cancel<'info>(
    authority: &AccountInfo<'info>,
    position: &AccountInfo<'info>,
    intent_id: u64,
    seeds: &[&[&[u8]]],
) -> Result<()> {
    let accounts = vanna_options::cpi::accounts::RequestCancel { margin: authority.clone(), position: position.clone() };
    vanna_options::cpi::request_cancel(CpiContext::new_with_signer(OPTIONS_PROGRAM_ID, accounts, seeds), intent_id)
}

/// The accounts every owner call names: the venue program, its configuration, the vault's position and the vault
/// authority that owns it.
pub struct OptionsCpi<'a, 'info> {
    pub program: &'a AccountInfo<'info>,
    pub venue: &'a AccountInfo<'info>,
    pub position: &'a AccountInfo<'info>,
    pub authority: &'a AccountInfo<'info>,
}

/// The USDC side of an owner call: the vault's USDC account, the venue's escrow, USDC and its token program.
pub struct OptionsUsdc<'a, 'info> {
    pub margin_usdc: &'a AccountInfo<'info>,
    pub escrow: &'a AccountInfo<'info>,
    pub usdc_mint: &'a AccountInfo<'info>,
    pub token_program: &'a AccountInfo<'info>,
}

impl<'info> OptionsCpi<'_, 'info> {
    /// Opens the authority's position: the authority need not sign, `payer` pays its rent.
    pub fn open_position(&self, payer: &AccountInfo<'info>, system_program: &AccountInfo<'info>) -> Result<()> {
        let accounts = vanna_options::cpi::accounts::OpenPosition {
            payer: payer.clone(),
            margin: self.authority.clone(),
            position: self.position.clone(),
            system_program: system_program.clone(),
        };
        vanna_options::cpi::open_position(CpiContext::new(OPTIONS_PROGRAM_ID, accounts))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn submit_short(
        &self,
        series: &AccountInfo<'info>,
        usdc: &OptionsUsdc<'_, 'info>,
        price_update: &AccountInfo<'info>,
        amount: u64,
        min_usdc: u64,
        collateral: u64,
        ttl_secs: u32,
        seeds: &[&[&[u8]]],
    ) -> Result<()> {
        let accounts = vanna_options::cpi::accounts::SubmitShort {
            margin: self.authority.clone(),
            config: self.venue.clone(),
            series: series.clone(),
            position: self.position.clone(),
            margin_usdc: usdc.margin_usdc.clone(),
            escrow: usdc.escrow.clone(),
            usdc_mint: usdc.usdc_mint.clone(),
            token_program: usdc.token_program.clone(),
            price_update: price_update.clone(),
        };
        let ctx = CpiContext::new_with_signer(OPTIONS_PROGRAM_ID, accounts, seeds);
        vanna_options::cpi::submit_short(ctx, amount, min_usdc, collateral, ttl_secs)
    }

    fn cover_accounts(
        &self,
        series: &AccountInfo<'info>,
        usdc: &OptionsUsdc<'_, 'info>,
    ) -> vanna_options::cpi::accounts::SubmitCover<'info> {
        vanna_options::cpi::accounts::SubmitCover {
            margin: self.authority.clone(),
            config: self.venue.clone(),
            series: series.clone(),
            position: self.position.clone(),
            margin_usdc: usdc.margin_usdc.clone(),
            escrow: usdc.escrow.clone(),
            usdc_mint: usdc.usdc_mint.clone(),
            token_program: usdc.token_program.clone(),
        }
    }

    pub fn submit_cover(
        &self,
        series: &AccountInfo<'info>,
        usdc: &OptionsUsdc<'_, 'info>,
        amount: u64,
        max_usdc: u64,
        ttl_secs: u32,
        seeds: &[&[&[u8]]],
    ) -> Result<()> {
        let ctx = CpiContext::new_with_signer(OPTIONS_PROGRAM_ID, self.cover_accounts(series, usdc), seeds);
        vanna_options::cpi::submit_cover(ctx, amount, max_usdc, ttl_secs)
    }

    pub fn add_collateral(
        &self,
        series: &AccountInfo<'info>,
        usdc: &OptionsUsdc<'_, 'info>,
        amount: u64,
        seeds: &[&[&[u8]]],
    ) -> Result<()> {
        let ctx = CpiContext::new_with_signer(OPTIONS_PROGRAM_ID, self.cover_accounts(series, usdc), seeds);
        vanna_options::cpi::add_collateral(ctx, amount)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contracts_become_phoenix_lots() {
        // One ETH (1,000,000 contract units) is 1,000 lots of 0.001 ETH; 0.33 SOL is 33 lots of 0.01 SOL.
        assert_eq!(contracts_to_lots(1_000_000, 3).unwrap(), 1_000);
        assert_eq!(contracts_to_lots(330_000, 2).unwrap(), 33);
        assert_eq!(contracts_to_lots(1_009_999, 2).unwrap(), 100, "rounded down");
        assert_eq!(contracts_to_lots(1, 8).unwrap(), 100);
    }
}
