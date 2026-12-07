//! The vault's Phoenix perpetual: the short that hedges its asset.
//!
//! CPI into Phoenix perpetuals (Ellipsis Labs), built with the official `phoenix-rise-ix`
//! instruction builders. The vault's authority PDA is the Phoenix trader and signs every
//! trader action through `invoke_signed`.
//!
//! Phoenix keeps two dynamic account groups (the global trader index and the active trader
//! buffer). Their addresses change as Phoenix grows, so callers pass them in
//! `remaining_accounts` and say how many of each there are.
//!
//! Valuation reads the vault's position and margin from Phoenix's Hawkeye views and prices everything at Phoenix's mark
//! price, the price Phoenix values the short and its margin with (`Market`, `Snapshot`).

use anchor_lang::prelude::*;
use anchor_lang::solana_program::program::{get_return_data, invoke_signed};
use phoenix_rise_ix::deposit_funds::{create_deposit_funds_ix, DepositFundsParams};
use phoenix_rise_ix::ember_deposit::{create_ember_deposit_ix, EmberDepositParams};
use phoenix_rise_ix::ember_withdraw::{create_ember_withdraw_ix, EmberWithdrawParams};
use phoenix_rise_ix::hawkeye::{
    create_hawkeye_view_margin_for_asset_ix, create_hawkeye_view_margin_ix, decode_hawkeye_return_data,
    HawkeyeReturnData, HawkeyeTraderViewAccounts, ViewAssetReturn, ViewMarginReturn, HAWKEYE_PROGRAM_ID,
    HAWKEYE_RETURN_VERSION,
};
use phoenix_rise_ix::market_order::{create_place_market_order_ix, MarketOrderParams};
use phoenix_rise_ix::native_sol::{
    create_realloc_trader_ix, create_sync_native_ix, create_withdraw_native_sol_ix, SyncNativeParams,
    WithdrawNativeSolAction, WithdrawNativeSolParams,
};
use phoenix_rise_ix::register_trader::{create_register_trader_ix, RegisterTraderParams};
use phoenix_rise_ix::types::Side;
use phoenix_rise_ix::withdraw_funds::{create_withdraw_funds_ix, WithdrawFundsParams};

use crate::math::{mul_div, pow10, to_u64, Price};
use crate::state::{VaultError, BPS_SCALE, USD_DECIMALS};
use phoenix_rise_accounts::trader::{Trader, TraderCapabilityFlags};

#[constant]
pub const PHOENIX_PROGRAM_ID: Pubkey = phoenix_rise_ix::constants::PROD_PHOENIX_PROGRAM_ID;
#[constant]
pub const PHOENIX_LOG_AUTHORITY: Pubkey = phoenix_rise_ix::constants::PROD_PHOENIX_LOG_AUTHORITY;
#[constant]
pub const PHOENIX_GLOBAL_CONFIG: Pubkey = phoenix_rise_ix::constants::PROD_PHOENIX_GLOBAL_CONFIGURATION;
pub const EMBER_PROGRAM_ID: Pubkey = phoenix_rise_ix::constants::EMBER_PROGRAM_ID;
pub const HAWKEYE_ID: Pubkey = HAWKEYE_PROGRAM_ID;
const TRADER_SEED: &[u8] = b"trader";

/// The Phoenix trader account of `authority` (the default cross-margin account).
pub fn trader_account_address(authority: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[TRADER_SEED, authority.as_ref(), &[0, 0]], &PHOENIX_PROGRAM_ID).0
}

// Phoenix's perp asset map (`phoenix-rise-accounts`, `perp_asset_map`): a 48-byte header that
// starts with the account's discriminant, then 1,024 slots of 1,584 bytes, one per market. Offsets
// are into a slot. A Phoenix upgrade that changes the layout changes the size, and the reads
// fail instead of returning garbage.
const ASSET_MAP_DISCRIMINANT: u64 = 2_768_851_190_529_865_358; // sha256("account:perp_asset_map")
const ASSET_MAP_HEADER: usize = 48;
const ASSET_MAP_SLOTS_USED: usize = 32;
const ASSET_SLOT: usize = 1_584;
const ASSET_MAP_LEN: usize = ASSET_MAP_HEADER + 1_024 * ASSET_SLOT;
const SLOT_MARKET_ACCOUNT: usize = 920;
const SLOT_TICK_SIZE: usize = 952;
const SLOT_ASSET_ID_LOW: usize = 960;
const SLOT_BASE_LOT_DECIMALS: usize = 962;
const SLOT_ASSET_ID_HIGH: usize = 964;
const SLOT_OPEN_INTEREST: usize = 1_440;
const SLOT_TOMBSTONED: usize = 1_466;
const SLOT_VARIANT: usize = 1_583;

/// The live slot of market `asset_id` in Phoenix's perp asset map.
fn market_slot(data: &[u8], asset_id: u32) -> Result<usize> {
    require!(
        data.len() == ASSET_MAP_LEN && u64::from_le_bytes(data[..8].try_into().unwrap()) == ASSET_MAP_DISCRIMINANT,
        VaultError::InvalidPhoenixAccount
    );
    let read_u16 = |at: usize| u16::from_le_bytes([data[at], data[at + 1]]);
    let slots = u32::from_le_bytes(data[ASSET_MAP_SLOTS_USED..ASSET_MAP_SLOTS_USED + 4].try_into().unwrap()) as usize;
    require!(slots <= 1_024, VaultError::InvalidPhoenixAccount);
    (0..slots)
        .map(|slot| ASSET_MAP_HEADER + slot * ASSET_SLOT)
        .find(|&at| {
            let id = read_u16(at + SLOT_ASSET_ID_LOW) as u32 | (read_u16(at + SLOT_ASSET_ID_HIGH) as u32) << 16;
            id == asset_id && data[at + SLOT_TOMBSTONED] == 0 && data[at + SLOT_VARIANT] == 0
        })
        .ok_or_else(|| VaultError::InvalidPhoenixAccount.into())
}

/// The open interest of market `asset_id`, read from Phoenix's perp asset map (the account the
/// vault's config names, owned by Phoenix).
pub fn market_state(perp_asset_map: &AccountInfo, asset_id: u32) -> Result<MarketState> {
    let data = perp_asset_map.try_borrow_data()?;
    let at = market_slot(&data, asset_id)?;
    Ok(MarketState {
        open_interest_lots: u64::from_le_bytes(
            data[at + SLOT_OPEN_INTEREST..at + SLOT_OPEN_INTEREST + 8].try_into().unwrap(),
        ),
    })
}

/// How Phoenix lists market `asset_id`: its order book, tick size (quote lots per base lot
/// per tick) and base lot decimals.
pub fn market_listing(perp_asset_map: &AccountInfo, asset_id: u32) -> Result<(Pubkey, u64, u8)> {
    let data = perp_asset_map.try_borrow_data()?;
    let at = market_slot(&data, asset_id)?;
    let orderbook = Pubkey::try_from(&data[at + SLOT_MARKET_ACCOUNT..at + SLOT_MARKET_ACCOUNT + 32])
        .map_err(|_| VaultError::InvalidPhoenixAccount)?;
    let tick_size = u64::from_le_bytes(data[at + SLOT_TICK_SIZE..at + SLOT_TICK_SIZE + 8].try_into().unwrap());
    Ok((orderbook, tick_size, data[at + SLOT_BASE_LOT_DECIMALS]))
}

/// The spline collection of a Phoenix market.
pub fn spline_collection_address(orderbook: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"spline", orderbook.as_ref()], &PHOENIX_PROGRAM_ID).0
}

/// Phoenix's dynamic account groups, taken from the front of `remaining_accounts`.
pub struct TraderIndex<'a, 'info> {
    pub global_trader_index: &'a [AccountInfo<'info>],
    pub active_trader_buffer: &'a [AccountInfo<'info>],
}

impl<'a, 'info> TraderIndex<'a, 'info> {
    /// Phoenix checks these accounts itself in every trader instruction; Hawkeye only reads
    /// them, so the vault makes sure they are at least Phoenix's own accounts.
    pub fn split(remaining: &'a [AccountInfo<'info>], gti: u8, atb: u8) -> Result<Self> {
        let (gti, atb) = (gti as usize, atb as usize);
        require!(gti > 0 && atb > 0 && remaining.len() >= gti + atb, VaultError::MissingPhoenixAccounts);
        let accounts = &remaining[..gti + atb];
        require!(accounts.iter().all(|a| *a.owner == PHOENIX_PROGRAM_ID), VaultError::InvalidPhoenixAccount);
        Ok(Self { global_trader_index: &accounts[..gti], active_trader_buffer: &accounts[gti..] })
    }

    fn keys(&self) -> (Vec<Pubkey>, Vec<Pubkey>) {
        (
            self.global_trader_index.iter().map(|a| a.key()).collect(),
            self.active_trader_buffer.iter().map(|a| a.key()).collect(),
        )
    }
}

fn ix_err<E>(_: E) -> Error {
    VaultError::PhoenixInstruction.into()
}

/// Invokes a Phoenix-built instruction, handing over every account the caller holds; the
/// runtime picks the ones the instruction references.
fn invoke(ix: phoenix_rise_ix::types::Instruction, accounts: &[AccountInfo], signer_seeds: &[&[&[u8]]]) -> Result<()> {
    let ix: anchor_lang::solana_program::instruction::Instruction = ix.into();
    invoke_signed(&ix, accounts, signer_seeds)?;
    Ok(())
}

/// Registers `authority`'s default cross-margin trader account. The authority does not sign:
/// Phoenix only needs its key. Phoenix's onboarding then grants the trader its capabilities.
#[allow(clippy::too_many_arguments)]
pub fn register_trader<'info>(
    phoenix_program: &AccountInfo<'info>,
    log_authority: &AccountInfo<'info>,
    global_config: &AccountInfo<'info>,
    payer: &AccountInfo<'info>,
    authority: &AccountInfo<'info>,
    trader_account: &AccountInfo<'info>,
    system_program: &AccountInfo<'info>,
    max_positions: u64,
) -> Result<()> {
    let params = RegisterTraderParams::builder()
        .payer(payer.key())
        .trader(authority.key())
        .trader_account(trader_account.key())
        .max_positions(max_positions)
        .trader_pda_index(0)
        .subaccount_index(0)
        .build()
        .map_err(ix_err)?;
    let ix = create_register_trader_ix(params).map_err(ix_err)?;
    let infos = [
        phoenix_program.clone(),
        log_authority.clone(),
        global_config.clone(),
        payer.clone(),
        authority.clone(),
        trader_account.clone(),
        system_program.clone(),
    ];
    invoke(ix, &infos, &[])
}

/// Ember swaps USDC and Phoenix's collateral token 1:1.
pub struct Ember<'a, 'info> {
    pub program: &'a AccountInfo<'info>,
    pub state: &'a AccountInfo<'info>,
    pub vault: &'a AccountInfo<'info>,
    pub usdc_mint: &'a AccountInfo<'info>,
    pub phoenix_mint: &'a AccountInfo<'info>,
    /// The vault authority's USDC and Phoenix-token accounts.
    pub usdc_account: &'a AccountInfo<'info>,
    pub phoenix_account: &'a AccountInfo<'info>,
}

/// The vault's Phoenix trader and every account its actions touch.
pub struct PhoenixTrader<'a, 'info> {
    pub phoenix_program: &'a AccountInfo<'info>,
    pub log_authority: &'a AccountInfo<'info>,
    pub global_config: &'a AccountInfo<'info>,
    /// The vault authority PDA: the trader.
    pub authority: &'a AccountInfo<'info>,
    pub trader_account: &'a AccountInfo<'info>,
    pub perp_asset_map: &'a AccountInfo<'info>,
    pub orderbook: &'a AccountInfo<'info>,
    pub spline_collection: &'a AccountInfo<'info>,
    pub withdraw_queue: &'a AccountInfo<'info>,
    pub global_vault: &'a AccountInfo<'info>,
    pub hawkeye_program: &'a AccountInfo<'info>,
    pub token_program: &'a AccountInfo<'info>,
    pub system_program: &'a AccountInfo<'info>,
    pub index: TraderIndex<'a, 'info>,
    pub asset_id: u32,
    /// Every account any of the trader's calls may need, gathered once: Solana's allocator
    /// never frees, and a vault operation makes a dozen calls.
    pub accounts: Vec<AccountInfo<'info>>,
}

impl<'info> PhoenixTrader<'_, 'info> {
    /// Posts `lamports` of native SOL from `from` as collateral: Phoenix keeps the lamports
    /// in the trader account itself and `sync_native` counts them. `payer` funds any rent the
    /// trader account needs to grow; `from_seeds` signs for `from` when it is a PDA.
    pub fn deposit_native_sol(
        &self,
        payer: &AccountInfo<'info>,
        from: &AccountInfo<'info>,
        lamports: u64,
        from_seeds: &[&[&[u8]]],
    ) -> Result<()> {
        let realloc = create_realloc_trader_ix(payer.key(), self.authority.key(), self.trader_account.key());
        invoke(realloc, &self.accounts, &[])?;
        let transfer = anchor_lang::system_program::Transfer { from: from.clone(), to: self.trader_account.clone() };
        anchor_lang::system_program::transfer(
            CpiContext::new_with_signer(anchor_lang::system_program::ID, transfer, from_seeds),
            lamports,
        )?;
        self.sync_native()
    }

    /// Counts every lamport above the trader account's rent floor as collateral.
    pub fn sync_native(&self) -> Result<()> {
        let (gti, atb) = self.index.keys();
        let sync = SyncNativeParams::builder()
            .trader_account(self.trader_account.key())
            .global_trader_index(gti)
            .active_trader_buffer(atb)
            .build()
            .map_err(ix_err)?;
        invoke(create_sync_native_ix(sync).map_err(ix_err)?, &self.accounts, &[])
    }

    /// Withdraws `lamports` of native SOL straight to `destination`: first any lamports
    /// Phoenix does not count as collateral (above its per-trader cap), then collateral.
    pub fn withdraw_native_sol(
        &self,
        destination: &AccountInfo<'info>,
        lamports: u64,
        signer_seeds: &[&[&[u8]]],
    ) -> Result<()> {
        if lamports == 0 {
            return Ok(());
        }
        let (gti, atb) = self.index.keys();
        let params = WithdrawNativeSolParams::builder()
            .trader(self.authority.key())
            .trader_account(self.trader_account.key())
            .perp_asset_map(self.perp_asset_map.key())
            .destination(destination.key())
            .withdraw_queue(self.withdraw_queue.key())
            .global_trader_index(gti)
            .active_trader_buffer(atb)
            .action(WithdrawNativeSolAction::WithExcess { amount: lamports })
            .build()
            .map_err(ix_err)?;
        let ix = create_withdraw_native_sol_ix(params).map_err(ix_err)?;
        invoke(ix, &self.accounts, signer_seeds)
    }

    /// Turns `amount` USDC in the vault's USDC account into Phoenix collateral.
    pub fn deposit_usdc(&self, ember: &Ember<'_, 'info>, amount: u64, seeds: &[&[&[u8]]]) -> Result<()> {
        if amount == 0 {
            return Ok(());
        }
        let params = EmberDepositParams::builder()
            .trader(self.authority.key())
            .usdc_mint(ember.usdc_mint.key())
            .canonical_mint(ember.phoenix_mint.key())
            .trader_usdc_account(ember.usdc_account.key())
            .trader_phoenix_account(ember.phoenix_account.key())
            .amount(amount)
            .build()
            .map_err(ix_err)?;
        invoke(create_ember_deposit_ix(params).map_err(ix_err)?, &self.accounts, seeds)?;

        let (gti, atb) = self.index.keys();
        let params = DepositFundsParams::builder()
            .trader(self.authority.key())
            .trader_account(self.trader_account.key())
            .canonical_mint(ember.phoenix_mint.key())
            .global_vault(self.global_vault.key())
            .trader_token_account(ember.phoenix_account.key())
            .global_trader_index(gti)
            .active_trader_buffer(atb)
            .amount(amount)
            .build()
            .map_err(ix_err)?;
        invoke(create_deposit_funds_ix(params).map_err(ix_err)?, &self.accounts, seeds)
    }

    /// Takes `amount` of Phoenix collateral out as USDC into the vault's USDC account.
    pub fn withdraw_usdc(&self, ember: &Ember<'_, 'info>, amount: u64, seeds: &[&[&[u8]]]) -> Result<()> {
        if amount == 0 {
            return Ok(());
        }
        let (gti, atb) = self.index.keys();
        let params = WithdrawFundsParams::builder()
            .trader(self.authority.key())
            .trader_account(self.trader_account.key())
            .perp_asset_map(self.perp_asset_map.key())
            .global_vault(self.global_vault.key())
            .trader_token_account(ember.phoenix_account.key())
            .global_trader_index(gti)
            .active_trader_buffer(atb)
            .withdraw_queue(self.withdraw_queue.key())
            .amount(amount)
            .build()
            .map_err(ix_err)?;
        invoke(create_withdraw_funds_ix(params).map_err(ix_err)?, &self.accounts, seeds)?;

        let params = EmberWithdrawParams::builder()
            .trader(self.authority.key())
            .usdc_mint(ember.usdc_mint.key())
            .canonical_mint(ember.phoenix_mint.key())
            .trader_usdc_account(ember.usdc_account.key())
            .trader_phoenix_account(ember.phoenix_account.key())
            .amount(Some(amount))
            .build()
            .map_err(ix_err)?;
        invoke(create_ember_withdraw_ix(params).map_err(ix_err)?, &self.accounts, seeds)
    }

    /// An immediate-or-cancel market order on the vault's market that must fill in full at
    /// `limit_price_ticks` or better.
    pub fn market_order(
        &self,
        sell: bool,
        num_base_lots: u64,
        limit_price_ticks: u64,
        signer_seeds: &[&[&[u8]]],
    ) -> Result<()> {
        let (gti, atb) = self.index.keys();
        let params = MarketOrderParams::builder()
            .trader(self.authority.key())
            .trader_account(self.trader_account.key())
            .perp_asset_map(self.perp_asset_map.key())
            .orderbook(self.orderbook.key())
            .spline_collection(self.spline_collection.key())
            .global_trader_index(gti)
            .active_trader_buffer(atb)
            .side(if sell { Side::Ask } else { Side::Bid })
            .price_in_ticks(limit_price_ticks)
            .num_base_lots(num_base_lots)
            .min_base_lots_to_fill(num_base_lots)
            .build()
            .map_err(ix_err)?;
        let ix = create_place_market_order_ix(params).map_err(ix_err)?;
        invoke(ix, &self.accounts, signer_seeds)
    }

    fn view_accounts(&self) -> HawkeyeTraderViewAccounts {
        let (gti, atb) = self.index.keys();
        HawkeyeTraderViewAccounts {
            phoenix_program_id: PHOENIX_PROGRAM_ID,
            global_config: self.global_config.key(),
            global_trader_index: gti,
            active_trader_buffer: atb,
            perp_asset_map: self.perp_asset_map.key(),
            trader: self.trader_account.key(),
        }
    }

    /// Runs a Hawkeye view and decodes its answer by its magic, so a different view or a new
    /// layout of the same size is never misread (B-16).
    fn view(&self, ix: phoenix_rise_ix::types::Instruction) -> Result<HawkeyeReturnData> {
        invoke(ix, &self.accounts, &[])?;
        let (program, data) = get_return_data().ok_or(VaultError::PhoenixInstruction)?;
        require_keys_eq!(program, HAWKEYE_ID, VaultError::PhoenixInstruction);
        decode_hawkeye_return_data(&data).map_err(ix_err)
    }

    /// Phoenix's own margin view of the trader (Hawkeye): collateral, unrealized PnL and
    /// unsettled funding, in quote lots.
    pub fn view_margin(&self) -> Result<ViewMarginReturn> {
        match self.view(create_hawkeye_view_margin_ix(self.view_accounts()))? {
            HawkeyeReturnData::Margin(m) if m.version == HAWKEYE_RETURN_VERSION => Ok(m),
            _ => err!(VaultError::PhoenixInstruction),
        }
    }

    /// Phoenix's view of the vault's market: its mark price and the vault's position.
    pub fn view_asset(&self) -> Result<ViewAssetReturn> {
        let ix = create_hawkeye_view_margin_for_asset_ix(self.view_accounts(), self.asset_id);
        match self.view(ix)? {
            HawkeyeReturnData::Asset(a) if a.version == HAWKEYE_RETURN_VERSION => Ok(a),
            _ => err!(VaultError::PhoenixInstruction),
        }
    }
}

/// What the vault reads from Phoenix's global configuration (`phoenix-rise-accounts`
/// `GlobalConfigPrefixRaw`, `repr(C)`): the accounts Phoenix itself names for its collateral
/// mint, token vault, perp asset map and withdraw queue, and its deposit cooldown.
pub struct PhoenixGlobals {
    pub collateral_mint: Pubkey,
    pub global_vault: Pubkey,
    pub perp_asset_map: Pubkey,
    pub withdraw_queue: Pubkey,
    pub deposit_cooldown_slots: u64,
}

pub fn phoenix_globals(global_config: &AccountInfo) -> Result<PhoenixGlobals> {
    require_keys_eq!(*global_config.key, PHOENIX_GLOBAL_CONFIG, VaultError::InvalidPhoenixAccount);
    require_keys_eq!(*global_config.owner, PHOENIX_PROGRAM_ID, VaultError::InvalidPhoenixAccount);
    let data = global_config.try_borrow_data()?;
    require!(data.len() >= 1_104, VaultError::InvalidPhoenixAccount);
    let key = |at: usize| Pubkey::new_from_array(data[at..at + 32].try_into().unwrap());
    Ok(PhoenixGlobals {
        collateral_mint: key(296),
        global_vault: key(328),
        perp_asset_map: key(360),
        withdraw_queue: key(472),
        deposit_cooldown_slots: u64::from_le_bytes(data[512..520].try_into().unwrap()),
    })
}

// ---------------------------------------------------------------- the trader account, read directly

/// The vault's Phoenix account as Phoenix keeps it: whether any position is open, its USDC
/// collateral (quote lots, USD with 6 decimals) and the native SOL it counts as collateral.
pub fn phoenix_holdings(trader_account: &AccountInfo) -> Result<(bool, i64, u64)> {
    let data = trader_account.try_borrow_data()?;
    let trader = Trader::try_from_account_bytes(&data).map_err(|_| VaultError::InvalidPhoenixAccount)?;
    let open = trader.positions().any(|(_, position)| position.base_lot_position().as_inner() != 0);
    let collateral = trader.header().trader_state.quote_lot_collateral.as_inner();
    Ok((open, collateral, trader.native_sol_collateral()))
}

/// Whether Phoenix lets the vault's trader deposit collateral now (it can bar a trader).
pub fn trader_can_deposit(trader_account: &AccountInfo) -> Result<bool> {
    let data = trader_account.try_borrow_data()?;
    let trader = Trader::try_from_account_bytes(&data).map_err(|_| VaultError::InvalidPhoenixAccount)?;
    Ok(trader.header().trader_state.capability_flags().contains(TraderCapabilityFlags::CAN_DEPOSIT))
}

// ---------------------------------------------------------------- valuation

/// A Phoenix market's lot and tick sizes, with the asset's token decimals. One token is one
/// unit of the market.
#[derive(Clone, Copy, Debug)]
pub struct Market {
    pub decimals: u8,
    pub base_lot_decimals: u8,
    /// Quote lots per base lot per tick.
    pub tick_size: u64,
}

impl Market {
    /// USD (6 dp) per whole token at `ticks`.
    pub fn price(&self, ticks: u64) -> Result<Price> {
        require!(ticks > 0, VaultError::InvalidPrice);
        let value = (ticks as u128)
            .checked_mul(self.tick_size as u128)
            .and_then(|v| v.checked_mul(10u128.pow(self.base_lot_decimals as u32)))
            .ok_or(VaultError::MathOverflow)?;
        Ok(Price { value: to_u64(value)?, expo: -(USD_DECIMALS as i32) })
    }

    /// Smallest token units in one base lot.
    pub fn units_per_lot(&self) -> Result<u64> {
        require!(self.decimals >= self.base_lot_decimals, VaultError::InvalidParameter);
        to_u64(pow10((self.decimals - self.base_lot_decimals) as u32)?)
    }

    /// The short, in base lots, that hedges `units` of the token, rounded to the nearest lot.
    pub fn hedge_lots(&self, units: u64) -> Result<u64> {
        let per_lot = self.units_per_lot()? as u128;
        to_u64((units as u128 + per_lot / 2) / per_lot)
    }

    /// USD notional (6 dp) of `lots` base lots at `ticks`.
    pub fn notional(&self, lots: u64, ticks: u64) -> Result<u128> {
        (lots as u128)
            .checked_mul(ticks as u128)
            .and_then(|v| v.checked_mul(self.tick_size as u128))
            .ok_or_else(|| VaultError::MathOverflow.into())
    }
}

/// What the vault owns, read from Phoenix and its own accounts.
#[derive(Clone, Copy, Debug)]
pub struct Snapshot {
    pub mark_ticks: u64,
    pub price: Price,
    /// The vault's position in base lots; negative is short.
    pub position_lots: i64,
    /// Asset held: native SOL collateral in the trader account, or the vault's asset tokens.
    pub asset_units: u64,
    pub margin: Margin,
    /// The market's open interest in base lots.
    pub market: MarketState,
}

/// What Phoenix's perp asset map says about the vault's market.
#[derive(Clone, Copy, Debug, Default)]
pub struct MarketState {
    pub open_interest_lots: u64,
}

/// Phoenix's margin view of the vault, in quote lots (USD, 6 dp).
#[derive(Clone, Copy, Debug, Default)]
pub struct Margin {
    /// USDC collateral, unrealized PnL and unsettled funding: what the vault would have in
    /// USDC if it closed its position now. Negative when it owes USDC.
    pub equity: i128,
    /// Phoenix's risk-weighted collateral, the measure its margin rules use.
    pub effective: i128,
    /// The part of `effective` that native SOL collateral adds (after Phoenix's haircut).
    pub sol_effective: i128,
    pub initial: u64,
    /// USDC Phoenix lets the vault take out now. Native SOL never backs a USDC withdrawal.
    pub withdrawable: u64,
}

impl Snapshot {
    pub fn short_lots(&self) -> u64 {
        (-self.position_lots).max(0) as u64
    }

    pub fn nav(&self, market: &Market) -> Result<u128> {
        Ok(self.equity(market)?.max(0) as u128)
    }

    /// The vault's value before the floor at zero: negative when it owes Phoenix more than it
    /// holds.
    pub fn equity(&self, market: &Market) -> Result<i128> {
        equity(market, &self.price, self.asset_units, &self.margin)
    }

    pub fn notional(&self, market: &Market) -> Result<u128> {
        market.notional(self.position_lots.unsigned_abs(), self.mark_ticks)
    }

    /// Native SOL Phoenix lets the vault withdraw: what stays must still cover the initial
    /// margin. Each lamport out takes its haircut value out of the effective collateral and,
    /// when the short shrinks with it (`short_shrinks`), frees its share of the short's
    /// initial margin. Kept 0.1% short of the limit for the gap between Phoenix's index
    /// price and the mark price.
    pub fn native_withdrawable(&self, market: &Market, short_shrinks: bool) -> Result<u64> {
        let m = &self.margin;
        let units = self.asset_units as u128;
        // With no USDC owed, the SOL backs only the short's margin: with no short, or with the
        // short shrinking alongside while the SOL covers its margin, all of it can leave.
        let unowed =
            m.equity >= 0 && (self.position_lots == 0 || (short_shrinks && m.sol_effective >= m.initial as i128));
        if m.sol_effective <= 0 || units == 0 || unowed {
            return Ok(self.asset_units);
        }
        let free = (m.effective - m.initial as i128).max(0) as u128;
        // What taking out the whole holding would cost in collateral.
        let mut cost = m.sol_effective as u128;
        let short_units = self.short_lots() as u128 * market.units_per_lot()? as u128;
        if short_shrinks && short_units > 0 {
            // Only the short that shrinks with the SOL frees margin: all of it at most (B-20).
            let freed = mul_div(m.initial as u128, units.min(short_units), short_units, false)?;
            if freed >= cost {
                return Ok(self.asset_units);
            }
            cost -= freed;
        }
        let limit = mul_div(free, units, cost, false)?;
        Ok(mul_div(limit, 999, 1_000, false)?.min(units) as u64)
    }

    /// What re-pricing the vault's unhedged rest from `before_price` to this snapshot's price
    /// added to its NAV: the asset that stays (`leaving` excluded, it is paid at this price)
    /// beyond what the short hedges, times the price move. A withdrawal's own trade can move
    /// Phoenix's mark; that move belongs to every holder, not to the leaver alone (B-09).
    pub fn revaluation(&self, market: &Market, before_price: &Price, leaving: u64) -> Result<i128> {
        let per_lot = market.units_per_lot()? as u128;
        let hedged = (self.short_lots() as u128 * per_lot) as i128;
        let staying = self.asset_units.saturating_sub(leaving) as i128;
        let unhedged = staying - hedged;
        let moved = self.price.value as i128 - before_price.value as i128;
        let scale = pow10(market.decimals as u32)? as i128;
        Ok(unhedged * moved / scale)
    }

    /// The margin a SOL-vault exit must leave the others, in bps of effective collateral per
    /// dollar of short: `margin_bps`, or the ratio before the exit when that is already lower,
    /// so an exit then may not make it worse (B-08).
    pub fn exit_floor_bps(&self, market: &Market, margin_bps: u16) -> Result<i128> {
        let notional = self.notional(market)? as i128;
        if notional == 0 {
            return Ok(margin_bps as i128);
        }
        let ratio = self.margin.effective.max(0) * BPS_SCALE as i128 / notional;
        Ok((margin_bps as i128).min(ratio))
    }

    /// Native SOL a SOL-vault exit may take, with its share of the short, and still leave the
    /// vault at `floor_bps` (B-08). Phoenix counts SOL at a haircut and the short it backs in
    /// full, so once the vault owes USDC (its SOL counts for more than its whole margin) every
    /// SOL exit thins the margin of those who stay: without this the last holders could be
    /// left at Phoenix's initial margin, one rally from liquidation. Taking `x` dollars of SOL
    /// with its short leaves `(E - S x / V) / (N - N x / V)`; solved for the floor.
    pub fn sol_exit_room(&self, market: &Market, floor_bps: i128) -> Result<u64> {
        let m = &self.margin;
        let value = self.price.usd_value(self.asset_units as u128, market.decimals, false)? as i128;
        let notional = self.notional(market)? as i128;
        if value <= 0 || notional == 0 || m.sol_effective <= m.effective {
            // No short to protect, or the USDC side is not negative: SOL leaving with its
            // short does not thin the margin.
            return Ok(self.asset_units);
        }
        let scale = BPS_SCALE as i128;
        let slack = m.effective * scale - floor_bps * notional;
        let per_dollar = m.sol_effective * scale - floor_bps * notional;
        if slack <= 0 || per_dollar <= 0 {
            return Ok(0);
        }
        let room = mul_div(value as u128, slack as u128, per_dollar as u128, false)?;
        // A margin for the cost of closing the short, which also comes out of the collateral.
        let room = mul_div(room, 99, 100, false)?;
        Ok(to_u64(self.price.tokens_for_usd(room, market.decimals, false)?)?.min(self.asset_units))
    }

    /// USDC a SOL-vault exit may take after its SOL (`sol_out`) and still leave the vault at
    /// `floor_bps`: USDC leaving thins the margin without shrinking the short (B-08).
    pub fn usdc_exit_room(&self, market: &Market, sol_out: u64, floor_bps: i128) -> Result<u64> {
        let m = &self.margin;
        let notional = self.notional(market)? as i128;
        if notional == 0 {
            return Ok(u64::MAX);
        }
        let units = self.asset_units as i128;
        let sol_part = if units > 0 && m.sol_effective > 0 { m.sol_effective * sol_out as i128 / units } else { 0 };
        let left = (m.effective - sol_part) * BPS_SCALE as i128 - floor_bps * notional;
        Ok(u64::try_from((left / BPS_SCALE as i128).max(0)).unwrap_or(u64::MAX))
    }
}

fn equity(market: &Market, price: &Price, asset_units: u64, margin: &Margin) -> Result<i128> {
    let asset = price.usd_value(asset_units as u128, market.decimals, false)?;
    i128::try_from(asset)
        .ok()
        .and_then(|asset| asset.checked_add(margin.equity))
        .ok_or_else(|| VaultError::MathOverflow.into())
}

/// Phoenix limit price for a market order `bps` worse than the mark price.
pub fn limit_ticks(mark_ticks: u64, bps: u16, sell: bool) -> Result<u64> {
    let factor = if sell { BPS_SCALE.saturating_sub(bps as u128) } else { BPS_SCALE + bps as u128 };
    to_u64(mul_div(mark_ticks as u128, factor, BPS_SCALE, sell)?)
}

/// Whether the vault keeps at least `margin_bps` of effective collateral per dollar of short
/// after a change, or at least does not end up thinner than before it.
pub fn margin_ok(before: (i128, u128), after: (i128, u128), margin_bps: u16, allow_not_worse: bool) -> bool {
    let (eff_before, notional_before) = before;
    let (eff_after, notional_after) = after;
    if notional_after == 0 {
        return true;
    }
    let target =
        eff_after.saturating_mul(BPS_SCALE as i128) >= (notional_after as i128).saturating_mul(margin_bps as i128);
    let not_worse = notional_before > 0
        && eff_after.saturating_mul(notional_before as i128) >= eff_before.saturating_mul(notional_after as i128);
    target || (allow_not_worse && not_worse)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOL: Market = Market { decimals: 9, base_lot_decimals: 2, tick_size: 10 };
    const ETH: Market = Market { decimals: 8, base_lot_decimals: 3, tick_size: 10 };

    #[test]
    fn mark_ticks_become_usd_prices() {
        // SOL at 150 USD is 150,000 ticks: 0.01 SOL lots, 10 quote lots per tick.
        assert_eq!(SOL.price(150_000).unwrap().value, 150_000_000);
        // ETH at 3,500 USD is 350,000 ticks with 0.001 ETH lots.
        assert_eq!(ETH.price(350_000).unwrap().value, 3_500_000_000);
    }

    #[test]
    fn the_hedge_matches_the_asset_to_the_nearest_lot() {
        assert_eq!(SOL.units_per_lot().unwrap(), 10_000_000);
        assert_eq!(SOL.hedge_lots(10_000_000_000).unwrap(), 1_000);
        assert_eq!(SOL.hedge_lots(10_004_999_999).unwrap(), 1_000);
        assert_eq!(SOL.hedge_lots(10_005_000_000).unwrap(), 1_001);
        assert_eq!(ETH.hedge_lots(500_000_000).unwrap(), 5_000);
        // 10 SOL short at 150 USD is 1,500 USD.
        assert_eq!(SOL.notional(1_000, 150_000).unwrap(), 1_500_000_000);
    }

    #[test]
    fn nav_is_the_asset_plus_phoenix_equity() {
        let price = SOL.price(150_000).unwrap();
        let margin = Margin { equity: -300_000_000, ..Default::default() };
        // 10 SOL (1,500 USD) less 300 USD owed.
        assert_eq!(equity(&SOL, &price, 10_000_000_000, &margin).unwrap(), 1_200_000_000);
        let underwater = Margin { equity: -2_000_000_000, ..Default::default() };
        assert_eq!(equity(&SOL, &price, 10_000_000_000, &underwater).unwrap().max(0), 0);
    }

    #[test]
    fn limits_move_against_the_vault() {
        assert_eq!(limit_ticks(150_000, 100, true).unwrap(), 148_500);
        assert_eq!(limit_ticks(150_000, 100, false).unwrap(), 151_500);
    }

    #[test]
    fn margin_must_reach_the_target_or_not_get_thinner() {
        // 9,000 USD effective on a 10,000 USD short is 90%.
        assert!(margin_ok((0, 0), (9_000, 10_000), 9_000, true));
        assert!(!margin_ok((0, 0), (8_999, 10_000), 9_000, true));
        // Below target but no thinner than before: allowed for deposits only.
        assert!(margin_ok((800, 1_000), (1_600, 2_000), 9_000, true));
        assert!(!margin_ok((800, 1_000), (1_600, 2_000), 9_000, false));
        assert!(!margin_ok((800, 1_000), (1_500, 2_000), 9_000, true));
    }

    #[test]
    fn sol_collateral_withdrawable_keeps_the_initial_margin_covered() {
        // 10 SOL at 150, 80% counted: 1,200 effective, less 400 USDC owed. Short 10 SOL with
        // 75 USD (5%) initial margin, so 725 USD is free.
        let mut snap = Snapshot {
            mark_ticks: 150_000,
            price: SOL.price(150_000).unwrap(),
            position_lots: -1_000,
            asset_units: 10_000_000_000,
            margin: Margin {
                equity: -400_000_000,
                effective: 800_000_000,
                sol_effective: 1_200_000_000,
                initial: 75_000_000,
                withdrawable: 0,
            },
            market: MarketState::default(),
        };
        // Each SOL out costs 120 USD of collateral and frees 7.5 USD of margin: 725 / 112.5.
        assert_eq!(snap.native_withdrawable(&SOL, true).unwrap(), 6_437_999_999);
        // If the short stays, nothing is freed: 725 / 120.
        assert_eq!(snap.native_withdrawable(&SOL, false).unwrap(), 6_035_624_999);
        // With no short left, all of the free collateral backs SOL leaving.
        snap.position_lots = 0;
        snap.margin.initial = 0;
        assert_eq!(snap.native_withdrawable(&SOL, false).unwrap(), 6_659_999_999);
    }
}
