//! What every gamma vault operation shares: the vault's accounts on Phoenix and on the options venue, and its value.
//!
//! A gamma vault's value is
//! - its idle USDC (the authority's USDC account, where deposits land and the venue pays premiums and settlements);
//! - its Phoenix account (USDC collateral, the long perp's unrealized PnL and unsettled funding), from Phoenix's own
//!   Hawkeye view at Phoenix's mark, as a basis vault's;
//! - its options position (`options::value_position`): escrow and collateral less buying the calls back.
//!
//! Two values come out (`GammaNav`): `exit` prices withdrawals and queued claims (calls bought back at the venue's
//! liquidation price, as the oracle counts them), `entry` prices deposits (calls at the venue's mark).
use super::vault::*;
use crate::math::{mul_div, to_u64};
use crate::options::*;
use crate::phoenix::*;
use crate::state::*;
use crate::token::token_amount;
use anchor_lang::prelude::*;
use vanna_options::state::{Config as Venue, Position};

#[derive(Accounts)]
pub struct GammaCore<'info> {
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    /// A gamma vault of this program: only `create_gamma_vault` makes one, at its asset's PDA, so the owner and type
    /// checks are enough. Writable for the queue count and the keeper's perp bucket.
    #[account(mut)]
    pub gamma_vault: Box<Account<'info, GammaVault>>,
    /// CHECK: the vault's data-less authority PDA.
    #[account(mut, address = gamma_vault.authority)]
    pub authority: UncheckedAccount<'info>,
    /// CHECK: the vault's share mint.
    #[account(mut, address = gamma_vault.share_mint)]
    pub share_mint: UncheckedAccount<'info>,
    /// CHECK: USDC.
    #[account(address = config.usdc_mint)]
    pub usdc_mint: UncheckedAccount<'info>,
    /// CHECK: Phoenix's collateral token, minted and burned by Ember.
    #[account(mut, address = config.phoenix_mint)]
    pub phoenix_mint: UncheckedAccount<'info>,
    /// CHECK: the authority's USDC account: the vault's idle cash.
    #[account(mut, address = gamma_vault.usdc_account)]
    pub vault_usdc: UncheckedAccount<'info>,
    /// CHECK: the authority's Phoenix-token account.
    #[account(mut, address = gamma_vault.phoenix_account)]
    pub vault_phoenix: UncheckedAccount<'info>,
    /// CHECK: the vault's Phoenix trader account.
    #[account(mut, address = gamma_vault.trader_account)]
    pub trader_account: UncheckedAccount<'info>,
    pub phoenix: PhoenixPrograms<'info>,
    /// CHECK: Phoenix's perp asset map.
    #[account(mut, address = config.perp_asset_map)]
    pub perp_asset_map: UncheckedAccount<'info>,
    /// CHECK: the perp market's orderbook.
    #[account(mut, address = gamma_vault.orderbook)]
    pub orderbook: UncheckedAccount<'info>,
    /// CHECK: the perp market's spline collection.
    #[account(mut, address = gamma_vault.spline_collection)]
    pub spline_collection: UncheckedAccount<'info>,
    /// CHECK: Phoenix's withdraw queue.
    #[account(mut, address = config.withdraw_queue)]
    pub withdraw_queue: UncheckedAccount<'info>,
    /// CHECK: Phoenix's vault for its collateral token.
    #[account(mut, address = config.global_vault)]
    pub global_vault: UncheckedAccount<'info>,
    /// CHECK: the vault's position on the options venue.
    #[account(mut, address = gamma_vault.options_position)]
    pub options_position: UncheckedAccount<'info>,
    pub options: OptionsVenue<'info>,
}

/// The options venue's program, configuration and the Pyth feed it prices the vault's asset with (checked against the
/// venue's own record of the feed in `options::spot`).
#[derive(Accounts)]
pub struct OptionsVenue<'info> {
    /// CHECK: Vanna's options program.
    #[account(address = OPTIONS_PROGRAM_ID)]
    pub options_program: UncheckedAccount<'info>,
    /// CHECK: the venue's configuration.
    #[account(address = VENUE)]
    pub venue: UncheckedAccount<'info>,
    /// CHECK: the venue's Pyth feed for the vault's asset.
    pub price_update: UncheckedAccount<'info>,
}

/// `OptionsVenue`'s account list for building instructions off-chain.
pub use __client_accounts_options_venue::OptionsVenue as OptionsVenueAccounts;

/// The vault's long perp as Phoenix sees it.
#[derive(Clone, Copy, Debug)]
pub struct PerpView {
    pub mark_ticks: u64,
    /// Base lots; positive is long.
    pub position_lots: i64,
    pub margin: Margin,
}

/// What the vault is worth (USD, 6 dp), and its parts.
#[derive(Clone, Copy, Debug)]
pub struct GammaNav {
    pub idle: u64,
    pub perp: PerpView,
    pub options: OptionsBook,
    pub supply: u64,
    /// Calls bought back at the venue's liquidation price: withdrawals, queued claims, reserves.
    pub exit: u128,
    /// Calls at the venue's mark: deposits.
    pub entry: u128,
    /// Spot from the venue's feed, when the vault holds a leg (or the caller asked for it).
    pub spot: u64,
}

impl GammaNav {
    /// What the queue's `queued` shares are owed at the exit value: idle USDC no one else may take.
    pub fn queue_reserve(&self, queued: u64) -> Result<u128> {
        match self.supply {
            0 => Ok(0),
            supply => mul_div(self.exit, u128::from(queued), u128::from(supply), true),
        }
    }

    /// Idle USDC beyond what the queue is owed.
    pub fn free_idle(&self, queued: u64) -> Result<u128> {
        Ok(u128::from(self.idle).saturating_sub(self.queue_reserve(queued)?))
    }
}

impl<'info> GammaCore<'info> {
    /// The perp market, priced as a basis vault's (one contract unit is the market's smallest unit here).
    pub fn market(&self) -> Market {
        Market { decimals: 6, base_lot_decimals: self.gamma_vault.base_lot_decimals, tick_size: self.gamma_vault.tick_size }
    }

    pub fn share_supply(&self) -> Result<u64> {
        let data = self.share_mint.try_borrow_data()?;
        require!(data.len() >= 44, VaultError::InvalidMint);
        Ok(u64::from_le_bytes(data[36..44].try_into().unwrap()))
    }

    pub fn venue(&self) -> Result<Box<Venue>> {
        read_venue(&self.options.venue)
    }

    pub fn position(&self) -> Result<Box<Position>> {
        let position: Box<Position> = read_options(&self.options_position)?;
        require_keys_eq!(position.margin, self.authority.key(), VaultError::InvalidOptionsAccount);
        Ok(position)
    }

    pub fn options_cpi<'a>(&'a self) -> OptionsCpi<'a, 'info> {
        OptionsCpi {
            program: &self.options.options_program,
            venue: &self.options.venue,
            position: &self.options_position,
            authority: &self.authority,
        }
    }

    /// The vault's Phoenix trader. `extra` adds accounts the caller's steps hand to Phoenix or Ember.
    pub fn trader<'a>(
        &'a self,
        remaining: &'a [AccountInfo<'info>],
        gti: u8,
        atb: u8,
        token_program: &'a AccountInfo<'info>,
        system_program: &'a AccountInfo<'info>,
        extra: &[&AccountInfo<'info>],
    ) -> Result<PhoenixTrader<'a, 'info>> {
        let index = TraderIndex::split(remaining, gti, atb)?;
        let own: [&AccountInfo<'info>; 20] = [
            &self.phoenix.phoenix_program,
            &self.phoenix.log_authority,
            &self.phoenix.global_config,
            &self.authority,
            &self.trader_account,
            &self.perp_asset_map,
            &self.orderbook,
            &self.spline_collection,
            &self.withdraw_queue,
            &self.global_vault,
            &self.phoenix.hawkeye_program,
            token_program,
            system_program,
            &self.phoenix.ember_program,
            &self.phoenix.ember_state,
            &self.phoenix.ember_vault,
            &self.usdc_mint,
            &self.phoenix_mint,
            &self.vault_usdc,
            &self.vault_phoenix,
        ];
        let mut accounts = Vec::with_capacity(
            own.len() + extra.len() + index.global_trader_index.len() + index.active_trader_buffer.len(),
        );
        accounts.extend(own.into_iter().chain(extra.iter().copied()).cloned());
        accounts.extend(index.global_trader_index.iter().cloned());
        accounts.extend(index.active_trader_buffer.iter().cloned());
        Ok(PhoenixTrader {
            phoenix_program: &self.phoenix.phoenix_program,
            log_authority: &self.phoenix.log_authority,
            global_config: &self.phoenix.global_config,
            authority: &self.authority,
            trader_account: &self.trader_account,
            perp_asset_map: &self.perp_asset_map,
            orderbook: &self.orderbook,
            spline_collection: &self.spline_collection,
            withdraw_queue: &self.withdraw_queue,
            global_vault: &self.global_vault,
            hawkeye_program: &self.phoenix.hawkeye_program,
            token_program,
            system_program,
            index,
            asset_id: self.gamma_vault.asset_id,
            accounts,
        })
    }

    pub fn ember<'a>(&'a self) -> Ember<'a, 'info> {
        Ember {
            program: &self.phoenix.ember_program,
            state: &self.phoenix.ember_state,
            vault: &self.phoenix.ember_vault,
            usdc_mint: &self.usdc_mint,
            phoenix_mint: &self.phoenix_mint,
            usdc_account: &self.vault_usdc,
            phoenix_account: &self.vault_phoenix,
        }
    }

    /// The long perp and the margin behind it, from Phoenix's Hawkeye views (after a Phoenix instruction, so Phoenix
    /// has checked the trader index accounts the views only read).
    pub fn perp(&self, trader: &PhoenixTrader<'_, 'info>) -> Result<PerpView> {
        trader.sync_native()?;
        let asset = trader.view_asset()?;
        require!(asset.asset_id == self.gamma_vault.asset_id, VaultError::InvalidPhoenixAccount);
        let m = trader.view_margin()?;
        let collateral = m.collateral_quote_lots as i128 + m.unsettled_funding_quote_lots as i128;
        let effective = m.effective_collateral_quote_lots as i128;
        Ok(PerpView {
            mark_ticks: asset.mark_price_ticks,
            position_lots: asset.base_lots,
            margin: Margin {
                equity: collateral + m.unrealized_pnl_quote_lots as i128,
                effective,
                sol_effective: 0,
                initial: m.initial_margin_quote_lots,
                withdrawable: m.withdrawable_collateral_quote_lots,
            },
        })
    }

    /// The perp's notional at its mark (USD, 6 dp).
    pub fn perp_notional(&self, perp: &PerpView) -> Result<u128> {
        self.market().notional(perp.position_lots.unsigned_abs(), perp.mark_ticks)
    }

    /// The vault's value now. `series` holds the series of every leg the position has (found by key); `with_spot`
    /// reads spot even with no leg (writing a call needs it).
    pub fn nav(
        &self,
        trader: &PhoenixTrader<'_, 'info>,
        series: &[AccountInfo<'info>],
        now: i64,
        with_spot: bool,
    ) -> Result<GammaNav> {
        let perp = self.perp(trader)?;
        let venue = self.venue()?;
        let position = self.position()?;
        let spot = match with_spot || needs_spot(&position) {
            true => spot(&venue, self.gamma_vault.underlying, &self.options.price_update, now)?,
            false => 0,
        };
        let options = value_position(&position, &venue, self.gamma_vault.underlying, series, spot, now)?;
        let idle = token_amount(&self.vault_usdc)?;
        let base = i128::from(idle) + perp.margin.equity;
        Ok(GammaNav {
            idle,
            perp,
            options,
            supply: self.share_supply()?,
            exit: (base + options.exit_value).max(0) as u128,
            entry: (base + options.entry_value).max(0) as u128,
            spot,
        })
    }

    /// Debits the keeper's perp bucket by `volume` (USD, 6 dp): it refills at `max_rebalance_usd` a day and never holds
    /// more. `enforce` refuses a fill past the cap (growing the long); a reduction is counted, never refused.
    pub fn use_bucket(&mut self, now: i64, volume: u128, enforce: bool) -> Result<()> {
        let vault = &mut self.gamma_vault;
        let cap = u128::from(vault.params.max_rebalance_usd);
        let elapsed = now.saturating_sub(vault.rebalance_window_start).max(0) as u128;
        let refilled = mul_div(cap, elapsed, REBALANCE_WINDOW_SECONDS as u128, false)?;
        let used = u128::from(vault.rebalance_window_usd).saturating_sub(refilled) + volume;
        require!(!enforce || used <= cap, VaultError::RebalanceLimitReached);
        vault.rebalance_window_start = now;
        vault.rebalance_window_usd = to_u64(used.min(u128::from(u64::MAX)))?;
        Ok(())
    }
}

/// The accounts after Phoenix's index ones: where the legs' series come.
pub fn after_index<'a, 'info>(remaining: &'a [AccountInfo<'info>], gti: u8, atb: u8) -> &'a [AccountInfo<'info>] {
    remaining.get(gti as usize + atb as usize..).unwrap_or(&[])
}
