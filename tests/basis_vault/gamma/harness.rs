//! The gamma suite's world: the margin suite's `World` (Phoenix's fixture with the basis vaults; Vanna's core, oracle
//! and validator; a USDC pool a lender has supplied) with Vanna's options venue beside it. The venue is the real
//! `vanna_options` program, built from programs/vanna_options. The three gamma vaults (SOL, ETH, BTC) use both
//! venues, set up as the deploy script sets mainnet up:
//! - the venue, initialized by its upgrade authority with ETH, BTC and SOL at indices 0, 1 and 2 (Pyth's feeds, the
//!   accounts the oracle's Phoenix markets read too), a weekly call listed per asset 10% out of the money, and a funded
//!   buffer;
//! - each gamma vault created by the vault program's admin and its Phoenix trader onboarded;
//! - its share mint priced by `SourceKind::PhoenixGamma` (the vault is its receipt account) and registered as a margin
//!   token. The vault program is already an integration the validator reviews.
//!
//! Every price is posted where the programs read it: Pyth's accounts (the venue's spot and the oracle's indices), and
//! Phoenix's oracle (Phoenix's mark), all moved together by `move_price`.
use crate::common::*;
use crate::env::{Asset, Env};
use crate::world::{market, phusd_oracle, usdc_oracle, Margin, World, ACCOUNT_LOCK_LIMIT, UNIT};
use anchor_lang::prelude::*;
use anchor_lang::solana_program::instruction::{AccountMeta, Instruction};
use anchor_lang::{AccountDeserialize, AnchorDeserialize, InstructionData, ToAccountMetas};
use litesvm::types::{TransactionMetadata, TransactionResult};
use phoenix_rise_litesvm_test::{decode_fixture_instruction, parse_pubkey};
use solana_signer::Signer as SvmSigner;
use vanna_credit_layer::interface::{PriceQuery, PriceResult};
use vanna_hedging_vault::instructions::{MarketParams, OptionsVenueAccounts, PhoenixProgramsAccounts};
use vanna_hedging_vault::phoenix::{
    trader_account_address, EMBER_PROGRAM_ID, HAWKEYE_ID, PHOENIX_GLOBAL_CONFIG, PHOENIX_LOG_AUTHORITY,
    PHOENIX_PROGRAM_ID,
};
use vanna_hedging_vault::state::*;
use vanna_hedging_vault::{accounts as hv, instruction as hi};
use vanna_options::state::{
    Config as VenueConfig, IntentKind, Limits, Position, Series, BUFFER_SEED, CONTRACT, ESCROW_SEED, VENUE,
};
use vanna_oracle::phoenix::EXCHANGE;

pub const DAY: i64 = 86_400;
pub const OPERATOR: &str = "options-operator";
pub const VENUE_ADMIN: &str = "options-admin";
const TOKEN: Pubkey = anchor_spl::token::ID;
const ATA_PROGRAM: Pubkey = anchor_spl::associated_token::ID;
const SYSTEM_PROGRAM: Pubkey = anchor_lang::system_program::ID;
const OPTIONS_SO: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/deploy/vanna_options.so");

/// The venue's limits: its own tests' (a 120 s mark and price life, 10% liquidation discount, 25% initial and 15%
/// maintenance collateral), with room for the suite's sizes.
pub fn venue_limits() -> Limits {
    Limits {
        open_paused: false,
        close_paused: false,
        intent_ttl_secs: 60,
        cutoff_secs: 3_600,
        max_intent_usdc: 100_000 * UNIT,
        hourly_open_usdc: 1_000_000 * UNIT,
        hourly_close_usdc: 1_000_000 * UNIT,
        settlement_band_bps: 200,
        settlement_window_secs: 600,
        settlement_fallback_secs: 86_400,
        spread_per_contract: 200_000,
        mark_ttl_secs: 120,
        price_max_age_secs: 120,
        liquidation_discount_bps: 1_000,
        short_initial_bps: 2_500,
        short_maintenance_bps: 1_500,
    }
}

/// The caps the suite's vaults start with: calls 5% to 25% out of the money and at most 8 days out, 40% of spot behind
/// each, at least 0.5% of spot as premium, 10% kept idle; the perp within 0.5% of the mark and 50% margin.
pub fn gamma_params() -> GammaParams {
    GammaParams {
        max_calls: 1_000 * CONTRACT,
        call_collateral_bps: 4_000,
        min_strike_bps: 500,
        max_strike_bps: 2_500,
        max_expiry_secs: 8 * DAY as u32,
        min_premium_bps: 50,
        option_band_bps: 500,
        min_idle_bps: 1_000,
        max_deposit_usd: 1_000_000 * UNIT,
        max_nav_usd: 10_000_000 * UNIT,
        keeper_band_bps: 50,
        max_rebalance_usd: 500_000 * UNIT,
        margin_bps: 5_000,
        deposits_open: true,
    }
}

/// The venue's index of each asset: ETH 0, BTC 1, SOL 2.
pub fn underlying(asset: Asset) -> u8 {
    match asset {
        Asset::Eth => 0,
        Asset::Btc => 1,
        Asset::Sol => 2,
    }
}

/// Pyth's feed id of each asset: the venue's spot and the oracle's index read the same account.
pub fn feed_id(asset: Asset) -> [u8; 32] {
    let hex = match asset {
        Asset::Btc => "e62df6c8b4a85fe1a67db44dc12de5db330f7ac66b72dc658afedf0f4a415b43",
        Asset::Eth => "ff61491a931112ddf1bd8147cd1b641375f79f5825126d665480874634fd0ace",
        Asset::Sol => "ef0d8b6fda2ceba41da15d4095d1da392a0d2f8ed0c6c7bc0f4cfac8c280b56d",
    };
    let mut id = [0u8; 32];
    for (at, byte) in id.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * at..2 * at + 2], 16).unwrap();
    }
    id
}

/// USDC (6 dp) for `usd` dollars.
pub fn usd(usd: f64) -> u64 {
    (usd * 1e6).round() as u64
}

/// A gamma vault's accounts, and the weekly call the suite lists for it.
#[derive(Clone, Debug)]
pub struct Gamma {
    pub asset: Asset,
    pub asset_mint: Pubkey,
    pub gamma_vault: Pubkey,
    pub authority: Pubkey,
    pub share_mint: Pubkey,
    pub trader: Pubkey,
    pub vault_usdc: Pubkey,
    pub vault_phoenix: Pubkey,
    pub queue_shares: Pubkey,
    pub options_position: Pubkey,
    pub underlying: u8,
    /// The venue's Pyth account for the asset.
    pub feed: Pubkey,
    pub orderbook: Pubkey,
    pub spline: Pubkey,
    pub asset_id: u32,
    pub base_lot_decimals: u8,
    pub tick_size: u64,
    /// The weekly call: 10% out of the money, a week out.
    pub call: Pubkey,
    pub strike: u64,
    pub expiry: i64,
}

impl Gamma {
    /// `contracts` (6 dp) in the perp market's base lots.
    pub fn lots(&self, contracts: u64) -> u64 {
        (contracts as u128 * 10u128.pow(self.base_lot_decimals as u32) / CONTRACT as u128) as u64
    }
}

fn gamma_keys(env: &Env, asset: Asset, nonce: u64) -> Gamma {
    let basis = env.vault(asset);
    let id = vanna_hedging_vault::ID;
    let gamma_vault = Pubkey::find_program_address(&[GAMMA_VAULT_SEED, basis.asset_mint.as_ref()], &id).0;
    let authority = authority_address(&gamma_vault, nonce).0;
    let share_mint = Pubkey::find_program_address(&[SHARE_MINT_SEED, gamma_vault.as_ref()], &id).0;
    Gamma {
        asset,
        asset_mint: basis.asset_mint,
        gamma_vault,
        authority,
        share_mint,
        trader: trader_account_address(&authority),
        vault_usdc: get_associated_token_address(&authority, &env.usdc_mint),
        vault_phoenix: get_associated_token_address(&authority, &env.phoenix_mint),
        queue_shares: get_associated_token_address(&authority, &share_mint),
        options_position: Position::address(&authority),
        underlying: underlying(asset),
        feed: pyth_account(&feed_id(asset)),
        orderbook: basis.orderbook,
        spline: basis.spline,
        asset_id: basis.asset_id,
        base_lot_decimals: basis.base_lot_decimals,
        tick_size: basis.tick_size,
        call: Pubkey::default(),
        strike: 0,
        expiry: 0,
    }
}

pub fn options_ix(accounts: impl ToAccountMetas, data: impl InstructionData) -> Instruction {
    Instruction { program_id: vanna_options::ID, accounts: accounts.to_account_metas(None), data: data.data() }
}

pub fn vault_ix(accounts: impl ToAccountMetas, data: impl InstructionData) -> Instruction {
    Instruction { program_id: vanna_hedging_vault::ID, accounts: accounts.to_account_metas(None), data: data.data() }
}

pub fn escrow() -> Pubkey {
    Pubkey::find_program_address(&[ESCROW_SEED], &vanna_options::ID).0
}

pub fn buffer() -> Pubkey {
    Pubkey::find_program_address(&[BUFFER_SEED], &vanna_options::ID).0
}

fn options_program_data() -> Pubkey {
    Pubkey::find_program_address(
        &[vanna_options::ID.as_ref()],
        &anchor_lang::solana_program::bpf_loader_upgradeable::ID,
    )
    .0
}

/// Whether a failed transaction's logs name `error`.
pub fn refused(result: TransactionResult, error: &str) -> bool {
    match result {
        Ok(_) => false,
        Err(failed) => failed.meta.logs.iter().any(|log| log.contains(error)),
    }
}

/// Panics with the logs unless `result` failed naming `error`.
pub fn assert_refused<T>(result: std::result::Result<T, Vec<String>>, error: &str) {
    match result {
        Ok(_) => panic!("expected {error}, but it went through"),
        Err(logs) => assert!(logs.iter().any(|log| log.contains(error)), "expected {error}:\n{}", logs.join("\n")),
    }
}

pub struct GammaWorld {
    pub w: World,
    pub operator: Pubkey,
    pub venue_admin: Pubkey,
    pub sol: Gamma,
    pub eth: Gamma,
    pub btc: Gamma,
}

impl GammaWorld {
    /// The margin suite's world, the venue and the three gamma vaults, their shares priced and registered.
    pub fn new() -> Self {
        let mut w = World::new();
        let ctx = &mut w.v.ctx;
        let bytes = std::fs::read(OPTIONS_SO).expect("build vanna_options first (see Cargo.toml)");
        ctx.svm.add_program(vanna_options::ID, &bytes).unwrap();
        let venue_admin = ctx.add_signer(VENUE_ADMIN, 1_000 * 1_000_000_000);
        let operator = ctx.add_signer(OPERATOR, 1_000 * 1_000_000_000);
        // Deployed with `venue_admin` as its upgrade authority: only it may initialize the venue.
        let mut program_data = ctx.svm.get_account(&options_program_data()).expect("program data");
        program_data.data[12] = 1;
        program_data.data[13..45].copy_from_slice(venue_admin.as_ref());
        ctx.svm.set_account(options_program_data(), program_data).unwrap();
        let mut g = GammaWorld {
            sol: gamma_keys(&w.v, Asset::Sol, 0),
            eth: gamma_keys(&w.v, Asset::Eth, 0),
            btc: gamma_keys(&w.v, Asset::Btc, 0),
            w,
            operator,
            venue_admin,
        };
        g.setup_venue();
        // Three more allowed tokens: the margin suite's world leaves room for its four and two debts only.
        let admin = g.w.admin.insecure_clone();
        let limits = ix_admin_set_margin_limits(&admin.pubkey(), 10, DEFAULT_MAX_DEBTS);
        g.w.send(&admin, &[limits]).unwrap();
        for asset in Asset::ALL {
            g.create_gamma_vault(asset, gamma_params()).unwrap_or_else(|l| panic!("create {asset:?}:\n{}", l.join("\n")));
            g.onboard(asset);
            g.register_share(asset).unwrap_or_else(|e| panic!("register {asset:?}: {:#?}", e.meta.logs));
        }
        g
    }

    pub fn gamma(&self, asset: Asset) -> &Gamma {
        match asset {
            Asset::Sol => &self.sol,
            Asset::Eth => &self.eth,
            Asset::Btc => &self.btc,
        }
    }

    fn gamma_mut(&mut self, asset: Asset) -> &mut Gamma {
        match asset {
            Asset::Sol => &mut self.sol,
            Asset::Eth => &mut self.eth,
            Asset::Btc => &mut self.btc,
        }
    }

    pub fn env(&mut self) -> &mut Env {
        &mut self.w.v
    }

    pub fn now(&self) -> i64 {
        self.w.now()
    }

    pub fn send(&mut self, signer: &str, ixs: Vec<Instruction>) -> std::result::Result<TransactionMetadata, Vec<String>> {
        self.w.v.send(signer, ixs, "")
    }

    pub fn keeper(&self) -> &'static str {
        self.w.v.keeper_seed()
    }

    pub fn admin(&self) -> &'static str {
        self.w.v.admin_seed()
    }

    // ------------------------------------------------------------ the venue

    /// Initialized by its upgrade authority with the operator, the three underlyings listed, a weekly call per asset
    /// and a buffer of $1,000,000.
    fn setup_venue(&mut self) {
        let admin = self.venue_admin;
        let usdc = self.w.usdc;
        let init = options_ix(
            vanna_options::accounts::Initialize {
                admin,
                payer: admin,
                program_data: options_program_data(),
                config: VENUE,
                usdc_mint: usdc,
                escrow: escrow(),
                buffer: buffer(),
                token_program: TOKEN,
                system_program: SYSTEM_PROGRAM,
            },
            vanna_options::instruction::Initialize { operator: self.operator, limits: venue_limits() },
        );
        self.send(VENUE_ADMIN, vec![init]).unwrap_or_else(|l| panic!("venue initialize:\n{}", l.join("\n")));
        for asset in Asset::ALL {
            let set = options_ix(
                vanna_options::accounts::AdminConfig { admin, config: VENUE },
                vanna_options::instruction::SetUnderlying {
                    index: underlying(asset),
                    feed_id: feed_id(asset),
                    max_confidence_bps: 200,
                    listed: true,
                },
            );
            self.send(VENUE_ADMIN, vec![set]).unwrap();
        }
        let expiry = self.now() + 7 * DAY;
        for asset in Asset::ALL {
            let strike = usd((asset.start_price() * 1.10).round());
            let call = self.list_series(asset, true, expiry, strike);
            let g = self.gamma_mut(asset);
            (g.call, g.strike, g.expiry) = (call, strike, expiry);
        }
        let operator = self.operator;
        self.w.v.create_ata(OPERATOR, operator, usdc);
        self.w.v.mint_usdc(operator, 1_000_000 * UNIT);
        let fund = options_ix(
            vanna_options::accounts::FundBuffer {
                funder: operator,
                config: VENUE,
                source: get_associated_token_address(&operator, &usdc),
                buffer: buffer(),
                usdc_mint: usdc,
                token_program: TOKEN,
            },
            vanna_options::instruction::FundBuffer { amount: 1_000_000 * UNIT },
        );
        self.send(OPERATOR, vec![fund]).unwrap();
    }

    /// The operator lists a series (at most 100,000 contracts open).
    pub fn list_series(&mut self, asset: Asset, is_call: bool, expiry: i64, strike: u64) -> Pubkey {
        let series = Series::address(underlying(asset), is_call, expiry, strike);
        let list = options_ix(
            vanna_options::accounts::ListSeries {
                operator: self.operator,
                config: VENUE,
                series,
                system_program: SYSTEM_PROGRAM,
            },
            vanna_options::instruction::ListSeries {
                underlying: underlying(asset),
                is_call,
                expiry,
                strike,
                max_open_amount: 100_000 * CONTRACT,
            },
        );
        self.send(OPERATOR, vec![list]).unwrap_or_else(|l| panic!("list series:\n{}", l.join("\n")));
        series
    }

    pub fn venue(&self) -> VenueConfig {
        VenueConfig::try_deserialize(&mut self.w.v.ctx.account_data(&VENUE).as_slice()).unwrap()
    }

    pub fn series(&self, key: &Pubkey) -> Series {
        Series::try_deserialize(&mut self.w.v.ctx.account_data(key).as_slice()).unwrap()
    }

    pub fn position(&self, asset: Asset) -> Position {
        let key = self.gamma(asset).options_position;
        Position::try_deserialize(&mut self.w.v.ctx.account_data(&key).as_slice()).unwrap()
    }

    /// The operator's mark for `series` (USDC per contract), posted now.
    pub fn post_mark(&mut self, series: Pubkey, mark: u64) {
        let ix = options_ix(
            vanna_options::accounts::SetSeries { operator: self.operator, config: VENUE, series },
            vanna_options::instruction::PostMark { mark },
        );
        self.send(OPERATOR, vec![ix]).unwrap_or_else(|l| panic!("post mark:\n{}", l.join("\n")));
    }

    /// The id of the vault's resting order of `kind`.
    pub fn intent_id(&self, asset: Asset, kind: IntentKind) -> u64 {
        self.position(asset).intents.iter().find(|intent| intent.kind == kind).expect("a resting order").id
    }

    /// The operator fills the vault's resting write in `series` for `hedge_usdc` (the venue keeps its spread).
    pub fn fill_short(&mut self, asset: Asset, series: Pubkey, hedge_usdc: u64) -> std::result::Result<TransactionMetadata, Vec<String>> {
        let g = self.gamma(asset).clone();
        let intent_id = self.intent_id(asset, IntentKind::OpenShort);
        let ix = options_ix(
            vanna_options::accounts::FillShort {
                operator: self.operator,
                config: VENUE,
                series,
                position: g.options_position,
                margin_usdc: g.vault_usdc,
                escrow: escrow(),
                buffer: buffer(),
                usdc_mint: self.w.usdc,
                token_program: TOKEN,
                price_update: g.feed,
            },
            vanna_options::instruction::FillShort { intent_id, hedge_usdc, hedge_ref: [7u8; 32] },
        );
        self.send(OPERATOR, vec![ix])
    }

    /// The operator fills the vault's resting buy-back for `hedge_usdc`.
    pub fn fill_cover(&mut self, asset: Asset, series: Pubkey, hedge_usdc: u64) -> std::result::Result<TransactionMetadata, Vec<String>> {
        let g = self.gamma(asset).clone();
        let intent_id = self.intent_id(asset, IntentKind::CloseShort);
        let ix = options_ix(
            vanna_options::accounts::FillOpen {
                operator: self.operator,
                config: VENUE,
                series,
                position: g.options_position,
                margin_usdc: g.vault_usdc,
                escrow: escrow(),
                buffer: buffer(),
                usdc_mint: self.w.usdc,
                token_program: TOKEN,
            },
            vanna_options::instruction::FillCover { intent_id, hedge_usdc, hedge_ref: [8u8; 32] },
        );
        self.send(OPERATOR, vec![ix])
    }

    /// The operator cancels the vault's order `intent_id` (refunding its escrow), as it does on a cancel request.
    pub fn cancel_intent(&mut self, asset: Asset, intent_id: u64) -> std::result::Result<TransactionMetadata, Vec<String>> {
        let g = self.gamma(asset).clone();
        let ix = options_ix(
            vanna_options::accounts::CancelIntent {
                caller: self.operator,
                config: VENUE,
                position: g.options_position,
                margin_usdc: g.vault_usdc,
                escrow: escrow(),
                usdc_mint: self.w.usdc,
                token_program: TOKEN,
            },
            vanna_options::instruction::CancelIntent { intent_id },
        );
        self.send(OPERATOR, vec![ix])
    }

    /// The operator settles `series` at `price`, from the asset's first Pyth price at or after expiry.
    pub fn settle_series(&mut self, asset: Asset, series: Pubkey, price: u64) -> std::result::Result<TransactionMetadata, Vec<String>> {
        let ix = options_ix(
            vanna_options::accounts::SettleSeries {
                caller: self.operator,
                config: VENUE,
                series,
                price_update: self.gamma(asset).feed,
            },
            vanna_options::instruction::SettleSeries { price },
        );
        self.send(OPERATOR, vec![ix])
    }

    /// Anyone settles the vault's leg in a settled series: what the calls owe goes to the buffer, the rest of their
    /// collateral back to the vault's idle USDC.
    pub fn settle_position(&mut self, asset: Asset, series: Pubkey) -> std::result::Result<TransactionMetadata, Vec<String>> {
        let g = self.gamma(asset).clone();
        let ix = options_ix(
            vanna_options::accounts::SettlePosition {
                config: VENUE,
                series,
                position: g.options_position,
                margin_usdc: g.vault_usdc,
                escrow: escrow(),
                buffer: buffer(),
                usdc_mint: self.w.usdc,
                token_program: TOKEN,
            },
            vanna_options::instruction::SettlePosition {},
        );
        self.send("payer", vec![ix])
    }

    // ------------------------------------------------------------ prices and time

    /// The asset's price moves everywhere: Phoenix's mark and the maker's quotes, Pyth's account (the venue's spot and
    /// the oracle's index).
    pub fn move_price(&mut self, asset: Asset, usd: f64) {
        self.w.move_price(asset, usd);
    }

    /// Time passes; every price is posted again at the new time (marks are not: the operator posts those).
    pub fn warp_secs(&mut self, secs: i64) {
        let mut clock: Clock = self.w.v.ctx.svm.get_sysvar();
        clock.unix_timestamp += secs;
        clock.slot += (secs as u64).max(1) * 5 / 2;
        self.w.v.ctx.svm.set_sysvar(&clock);
        self.w.v.warp_slots(0);
        self.w.repost_prices();
    }

    /// To the weekly calls' expiry: the first Pyth price after it is posted at it.
    pub fn warp_to_expiry(&mut self) {
        let expiry = self.eth.expiry;
        let now = self.now();
        assert!(expiry >= now);
        self.warp_secs(expiry - now);
    }

    // ------------------------------------------------------------ vaults

    fn core(&self, asset: Asset) -> hv::GammaCore {
        let g = self.gamma(asset);
        let v = &self.w.v;
        hv::GammaCore {
            config: v.config,
            gamma_vault: g.gamma_vault,
            authority: g.authority,
            share_mint: g.share_mint,
            usdc_mint: v.usdc_mint,
            phoenix_mint: v.phoenix_mint,
            vault_usdc: g.vault_usdc,
            vault_phoenix: g.vault_phoenix,
            trader_account: g.trader,
            phoenix: PhoenixProgramsAccounts {
                phoenix_program: PHOENIX_PROGRAM_ID,
                log_authority: PHOENIX_LOG_AUTHORITY,
                global_config: PHOENIX_GLOBAL_CONFIG,
                hawkeye_program: HAWKEYE_ID,
                ember_program: EMBER_PROGRAM_ID,
                ember_state: v.ember_state,
                ember_vault: v.ember_vault,
            },
            perp_asset_map: v.perp_asset_map,
            orderbook: g.orderbook,
            spline_collection: g.spline,
            withdraw_queue: v.withdraw_queue,
            global_vault: v.global_vault,
            options_position: g.options_position,
            options: self.venue_accounts(asset),
        }
    }

    fn venue_accounts(&self, asset: Asset) -> OptionsVenueAccounts {
        OptionsVenueAccounts { options_program: vanna_options::ID, venue: VENUE, price_update: self.gamma(asset).feed }
    }

    /// The series of every leg the vault's options position holds now.
    pub fn leg_series(&self, asset: Asset) -> Vec<Pubkey> {
        let position = self.position(asset);
        let mut series: Vec<Pubkey> = Vec::new();
        for leg in position.legs.iter().filter(|leg| !leg.is_empty()) {
            if !series.contains(&leg.series) {
                series.push(leg.series);
            }
        }
        series
    }

    /// Phoenix's trader index accounts, then the series of every leg.
    fn with_index(&self, asset: Asset, mut ix: Instruction) -> Instruction {
        let v = &self.w.v;
        ix.accounts.extend(v.gti.iter().chain(&v.atb).map(|k| AccountMeta::new(*k, false)));
        ix.accounts.extend(self.leg_series(asset).into_iter().map(|k| AccountMeta::new_readonly(k, false)));
        ix
    }

    fn index_len(&self) -> (u8, u8) {
        (self.w.v.gti.len() as u8, self.w.v.atb.len() as u8)
    }

    pub fn try_create_gamma_vault_as(
        &mut self,
        signer: &str,
        g: &Gamma,
        params: GammaParams,
    ) -> std::result::Result<TransactionMetadata, Vec<String>> {
        let v = &self.w.v;
        let ix = vault_ix(
            hv::CreateGammaVault {
                admin: v.ctx.signer_pubkey(signer),
                config: v.config,
                asset_mint: g.asset_mint,
                gamma_vault: g.gamma_vault,
                authority: g.authority,
                share_mint: g.share_mint,
                usdc_mint: v.usdc_mint,
                phoenix_mint: v.phoenix_mint,
                vault_usdc: g.vault_usdc,
                vault_phoenix: g.vault_phoenix,
                queue_shares: g.queue_shares,
                trader_account: g.trader,
                phoenix_program: PHOENIX_PROGRAM_ID,
                log_authority: PHOENIX_LOG_AUTHORITY,
                global_config: PHOENIX_GLOBAL_CONFIG,
                orderbook: g.orderbook,
                spline_collection: g.spline,
                perp_asset_map: v.perp_asset_map,
                options_program: vanna_options::ID,
                venue: VENUE,
                options_position: g.options_position,
                token_program: TOKEN,
                associated_token_program: ATA_PROGRAM,
                system_program: SYSTEM_PROGRAM,
            },
            hi::CreateGammaVault {
                market: MarketParams {
                    asset_id: g.asset_id,
                    base_lot_decimals: g.base_lot_decimals,
                    tick_size: g.tick_size,
                },
                underlying: g.underlying,
                params,
                authority_nonce: 0,
            },
        );
        self.send(signer, vec![ix])
    }

    pub fn create_gamma_vault(&mut self, asset: Asset, params: GammaParams) -> std::result::Result<TransactionMetadata, Vec<String>> {
        let g = self.gamma(asset).clone();
        let admin = self.admin();
        self.try_create_gamma_vault_as(admin, &g, params)
    }

    /// A gamma vault on another asset `mint` (one the oracle does not list), on `market`'s Phoenix market and the
    /// venue's index for it.
    pub fn unlisted_gamma(&mut self, mint: Pubkey, market: Asset) -> Gamma {
        let id = vanna_hedging_vault::ID;
        let mut g = self.gamma(market).clone();
        g.asset_mint = mint;
        g.gamma_vault = Pubkey::find_program_address(&[GAMMA_VAULT_SEED, mint.as_ref()], &id).0;
        g.authority = authority_address(&g.gamma_vault, 0).0;
        g.share_mint = Pubkey::find_program_address(&[SHARE_MINT_SEED, g.gamma_vault.as_ref()], &id).0;
        g.trader = trader_account_address(&g.authority);
        g.vault_usdc = get_associated_token_address(&g.authority, &self.w.usdc);
        g.vault_phoenix = get_associated_token_address(&g.authority, &self.w.phusd);
        g.queue_shares = get_associated_token_address(&g.authority, &g.share_mint);
        g.options_position = Position::address(&g.authority);
        g
    }

    /// Phoenix's authority grants the vault's trader its capabilities, the way the fixture onboards its own takers.
    pub fn onboard_trader(&mut self, trader: Pubkey) {
        let ctx = &mut self.w.v.ctx;
        let taker = ctx.actor("taker0");
        let template = ctx
            .fixture
            .setup_transactions
            .iter()
            .flat_map(|t| t.instructions.iter())
            .find(|ix| ix.name == "enableTaker0TraderCapabilities")
            .expect("capability template")
            .clone();
        let mut ix = decode_fixture_instruction(&template).unwrap();
        let taker_trader = parse_pubkey(&taker.trader_account).unwrap();
        for meta in ix.accounts.iter_mut() {
            if meta.pubkey == taker_trader {
                meta.pubkey = trader;
            }
        }
        ctx.send_instructions(vec![ix], "payer", "enable gamma vault capabilities");
    }

    fn onboard(&mut self, asset: Asset) {
        let trader = self.gamma(asset).trader;
        self.onboard_trader(trader);
    }

    pub fn gamma_vault(&self, asset: Asset) -> GammaVault {
        GammaVault::try_deserialize(&mut self.w.v.ctx.account_data(&self.gamma(asset).gamma_vault).as_slice()).unwrap()
    }

    pub fn update_gamma_vault(&mut self, asset: Asset, params: GammaParams) -> std::result::Result<TransactionMetadata, Vec<String>> {
        let ix = vault_ix(
            hv::UpdateGammaVault {
                admin: self.w.v.admin,
                config: self.w.v.config,
                gamma_vault: self.gamma(asset).gamma_vault,
            },
            hi::UpdateGammaVault { params },
        );
        let admin = self.admin();
        self.send(admin, vec![ix])
    }

    pub fn set_deposits_open(&mut self, signer: &str, asset: Asset, open: bool) -> std::result::Result<TransactionMetadata, Vec<String>> {
        let ix = vault_ix(
            hv::SetGammaDeposits {
                signer: self.w.v.ctx.signer_pubkey(signer),
                config: self.w.v.config,
                gamma_vault: self.gamma(asset).gamma_vault,
            },
            hi::SetGammaDepositsOpen { open },
        );
        self.send(signer, vec![ix])
    }

    /// The admin pauses (or unpauses) the vault program, keeping the rest of its configuration.
    pub fn set_paused(&mut self, paused: bool) -> std::result::Result<TransactionMetadata, Vec<String>> {
        let v = &self.w.v;
        let config = Config::try_deserialize(&mut v.ctx.account_data(&v.config).as_slice()).unwrap();
        let ix = vault_ix(
            hv::AdminOnly { admin: v.admin, config: v.config },
            hi::SetConfig { admin: config.admin, keeper: config.keeper, swap_program: config.swap_program, paused },
        );
        let admin = self.admin();
        self.send(admin, vec![ix])
    }

    // ------------------------------------------------------------ holders

    pub fn deposit_ix(&self, asset: Asset, user: Pubkey, usdc_amount: u64, min_shares: u64) -> Instruction {
        let g = self.gamma(asset);
        let (gti, atb) = self.index_len();
        let ix = vault_ix(
            hv::GammaDeposit {
                user,
                core: self.core(asset),
                user_shares: get_associated_token_address(&user, &g.share_mint),
                user_usdc: get_associated_token_address(&user, &self.w.usdc),
                token_program: TOKEN,
                associated_token_program: ATA_PROGRAM,
                system_program: SYSTEM_PROGRAM,
            },
            hi::GammaDeposit { gti, atb, usdc_amount, min_shares },
        );
        self.with_index(asset, ix)
    }

    pub fn withdraw_ix(&self, asset: Asset, user: Pubkey, shares: u64, min_usdc_out: u64) -> Instruction {
        let g = self.gamma(asset);
        let (gti, atb) = self.index_len();
        let ix = vault_ix(
            hv::GammaWithdraw {
                user,
                core: self.core(asset),
                user_shares: get_associated_token_address(&user, &g.share_mint),
                user_usdc: get_associated_token_address(&user, &self.w.usdc),
                token_program: TOKEN,
                system_program: SYSTEM_PROGRAM,
            },
            hi::GammaWithdraw { gti, atb, shares, min_usdc_out },
        );
        self.with_index(asset, ix)
    }

    /// A wallet `name` with `usdc` USDC.
    pub fn holder(&mut self, name: &str, usdc: u64) -> Pubkey {
        let user = self.w.v.add_user(name, 100 * 1_000_000_000);
        if usdc > 0 {
            self.w.v.mint_usdc(user, usdc);
        }
        user
    }

    pub fn deposit(&mut self, asset: Asset, name: &str, usdc: u64) -> std::result::Result<TransactionMetadata, Vec<String>> {
        let user = self.w.v.ctx.signer_pubkey(name);
        let ix = self.deposit_ix(asset, user, usdc, 0);
        self.send(name, vec![ix])
    }

    pub fn withdraw(&mut self, asset: Asset, name: &str, shares: u64) -> std::result::Result<TransactionMetadata, Vec<String>> {
        let user = self.w.v.ctx.signer_pubkey(name);
        let ix = self.withdraw_ix(asset, user, shares, 0);
        self.send(name, vec![ix])
    }

    pub fn request_ix(&self, asset: Asset, user: Pubkey, shares: u64) -> Instruction {
        let g = self.gamma(asset);
        vault_ix(
            hv::RequestGammaWithdrawal {
                user,
                gamma_vault: g.gamma_vault,
                user_shares: get_associated_token_address(&user, &g.share_mint),
                queue_shares: g.queue_shares,
                request: self.request_address(asset, &user),
                token_program: TOKEN,
                system_program: SYSTEM_PROGRAM,
            },
            hi::RequestGammaWithdrawal { shares },
        )
    }

    pub fn request_address(&self, asset: Asset, user: &Pubkey) -> Pubkey {
        let vault = self.gamma(asset).gamma_vault;
        Pubkey::find_program_address(&[WITHDRAWAL_SEED, vault.as_ref(), user.as_ref()], &vanna_hedging_vault::ID).0
    }

    pub fn request_withdrawal(&mut self, asset: Asset, name: &str, shares: u64) -> std::result::Result<TransactionMetadata, Vec<String>> {
        let user = self.w.v.ctx.signer_pubkey(name);
        let ix = self.request_ix(asset, user, shares);
        self.send(name, vec![ix])
    }

    /// The holder's queued request, if any.
    pub fn request(&self, asset: Asset, user: &Pubkey) -> Option<WithdrawalRequest> {
        let key = self.request_address(asset, user);
        let account = self.w.v.ctx.svm.get_account(&key).filter(|a| !a.data.is_empty())?;
        Some(WithdrawalRequest::try_deserialize(&mut account.data.as_slice()).unwrap())
    }

    pub fn claim_ix(&self, asset: Asset, caller: Pubkey, user: Pubkey) -> Instruction {
        let g = self.gamma(asset);
        let (gti, atb) = self.index_len();
        let ix = vault_ix(
            hv::ClaimGammaWithdrawal {
                caller,
                core: self.core(asset),
                request: self.request_address(asset, &user),
                user,
                user_usdc: get_associated_token_address(&user, &self.w.usdc),
                queue_shares: g.queue_shares,
                token_program: TOKEN,
                system_program: SYSTEM_PROGRAM,
            },
            hi::ClaimGammaWithdrawal { gti, atb },
        );
        self.with_index(asset, ix)
    }

    /// Anyone (`caller`) pays `user`'s queued request from idle USDC.
    pub fn claim(&mut self, asset: Asset, caller: &str, user: Pubkey) -> std::result::Result<TransactionMetadata, Vec<String>> {
        let caller_key = self.w.v.ctx.signer_pubkey(caller);
        let ix = self.claim_ix(asset, caller_key, user);
        self.send(caller, vec![ix])
    }

    pub fn cancel_request(&mut self, asset: Asset, name: &str) -> std::result::Result<TransactionMetadata, Vec<String>> {
        let user = self.w.v.ctx.signer_pubkey(name);
        let g = self.gamma(asset);
        let ix = vault_ix(
            hv::CancelGammaWithdrawal {
                user,
                gamma_vault: g.gamma_vault,
                authority: g.authority,
                user_shares: get_associated_token_address(&user, &g.share_mint),
                queue_shares: g.queue_shares,
                request: self.request_address(asset, &user),
                token_program: TOKEN,
            },
            hi::CancelGammaWithdrawal {},
        );
        self.send(name, vec![ix])
    }

    pub fn exit_pro_rata_ix(&self, asset: Asset, user: Pubkey, shares: u64) -> Instruction {
        let g = self.gamma(asset);
        let (gti, atb) = self.index_len();
        let ix = vault_ix(
            hv::GammaExitProRata {
                user,
                core: self.core(asset),
                user_shares: get_associated_token_address(&user, &g.share_mint),
                user_usdc: get_associated_token_address(&user, &self.w.usdc),
                token_program: TOKEN,
                system_program: SYSTEM_PROGRAM,
            },
            hi::GammaExitProRata { gti, atb, shares },
        );
        self.with_index(asset, ix)
    }

    pub fn shares(&self, asset: Asset, owner: Pubkey) -> u64 {
        self.w.v.token(owner, self.gamma(asset).share_mint)
    }

    pub fn usdc(&self, owner: Pubkey) -> u64 {
        self.w.v.usdc(owner)
    }

    pub fn idle(&self, asset: Asset) -> u64 {
        self.w.v.token_at(&self.gamma(asset).vault_usdc)
    }

    pub fn supply(&self, asset: Asset) -> u64 {
        let data = self.w.v.ctx.account_data(&self.gamma(asset).share_mint);
        u64::from_le_bytes(data[36..44].try_into().unwrap())
    }

    // ------------------------------------------------------------ the keeper

    pub fn write_ix(&self, signer: Pubkey, asset: Asset, series: Pubkey, amount: u64, min_usdc: u64, collateral: u64) -> Instruction {
        let (gti, atb) = self.index_len();
        let ix = vault_ix(
            hv::GammaWriteCalls {
                keeper: signer,
                core: self.core(asset),
                series,
                escrow: escrow(),
                token_program: TOKEN,
                system_program: SYSTEM_PROGRAM,
            },
            hi::GammaWriteCalls { gti, atb, amount, min_usdc, collateral, ttl_secs: 0 },
        );
        self.with_index(asset, ix)
    }

    /// The keeper writes `amount` calls of `series` for at least `min_usdc`, posting `collateral`.
    pub fn write_calls(
        &mut self,
        asset: Asset,
        series: Pubkey,
        amount: u64,
        min_usdc: u64,
        collateral: u64,
    ) -> std::result::Result<TransactionMetadata, Vec<String>> {
        let keeper = self.w.v.keeper;
        let ix = self.write_ix(keeper, asset, series, amount, min_usdc, collateral);
        let seed = self.keeper();
        self.send(seed, vec![ix])
    }

    /// What the keeper posts behind `amount` calls at spot `spot_usd`: 40% of spot each.
    pub fn collateral_for(&self, spot_usd: f64, amount: u64) -> u64 {
        (usd(spot_usd) as u128 * 4_000 / 10_000 * amount as u128 / CONTRACT as u128) as u64
    }

    fn options_accounts(&self, signer: Pubkey, asset: Asset, series: Pubkey) -> hv::GammaOptions {
        let g = self.gamma(asset);
        hv::GammaOptions {
            keeper: signer,
            config: self.w.v.config,
            gamma_vault: g.gamma_vault,
            authority: g.authority,
            vault_usdc: g.vault_usdc,
            usdc_mint: self.w.usdc,
            options_position: g.options_position,
            options: self.venue_accounts(asset),
            series,
            escrow: escrow(),
            token_program: TOKEN,
        }
    }

    pub fn cover_calls(&mut self, asset: Asset, series: Pubkey, amount: u64, max_usdc: u64) -> std::result::Result<TransactionMetadata, Vec<String>> {
        let ix = vault_ix(
            self.options_accounts(self.w.v.keeper, asset, series),
            hi::GammaCoverCalls { amount, max_usdc, ttl_secs: 0 },
        );
        let seed = self.keeper();
        self.send(seed, vec![ix])
    }

    pub fn add_call_collateral(&mut self, signer: &str, asset: Asset, series: Pubkey, amount: u64) -> std::result::Result<TransactionMetadata, Vec<String>> {
        let key = self.w.v.ctx.signer_pubkey(signer);
        let ix = vault_ix(self.options_accounts(key, asset, series), hi::GammaAddCallCollateral { amount });
        self.send(signer, vec![ix])
    }

    pub fn cancel_order(&mut self, asset: Asset, intent_id: u64) -> std::result::Result<TransactionMetadata, Vec<String>> {
        let g = self.gamma(asset);
        let ix = vault_ix(
            hv::GammaCancelOrder {
                keeper: self.w.v.keeper,
                config: self.w.v.config,
                gamma_vault: g.gamma_vault,
                authority: g.authority,
                options_program: vanna_options::ID,
                options_position: g.options_position,
            },
            hi::GammaCancelOrder { intent_id },
        );
        let seed = self.keeper();
        self.send(seed, vec![ix])
    }

    pub fn hedge_ix(&self, signer: Pubkey, asset: Asset, buy: bool, lots: u64) -> Instruction {
        let (gti, atb) = self.index_len();
        let ix = vault_ix(
            hv::GammaPerp { keeper: signer, core: self.core(asset), token_program: TOKEN, system_program: SYSTEM_PROGRAM },
            hi::GammaHedge { gti, atb, buy, lots },
        );
        self.with_index(asset, ix)
    }

    /// The keeper buys (`buy`) or sells `lots` of the perp.
    pub fn hedge(&mut self, asset: Asset, buy: bool, lots: u64) -> std::result::Result<TransactionMetadata, Vec<String>> {
        let ix = self.hedge_ix(self.w.v.keeper, asset, buy, lots);
        let seed = self.keeper();
        self.send(seed, vec![ix])
    }

    /// The keeper moves `amount` USDC into Phoenix (`into_phoenix`) or back.
    pub fn move_margin(&mut self, asset: Asset, into_phoenix: bool, amount: u64) -> std::result::Result<TransactionMetadata, Vec<String>> {
        let (gti, atb) = self.index_len();
        let ix = vault_ix(
            hv::GammaPerp {
                keeper: self.w.v.keeper,
                core: self.core(asset),
                token_program: TOKEN,
                system_program: SYSTEM_PROGRAM,
            },
            hi::GammaMoveMargin { gti, atb, into_phoenix, amount },
        );
        let ix = self.with_index(asset, ix);
        let seed = self.keeper();
        self.send(seed, vec![ix])
    }

    /// The vault's perp position in base lots (positive is long), from Phoenix's view.
    pub fn perp_lots(&mut self, asset: Asset) -> i64 {
        let trader = self.gamma(asset).trader;
        self.view_asset(asset, trader).base_lots
    }

    fn view_asset(&mut self, asset: Asset, trader: Pubkey) -> phoenix_rise_ix::hawkeye::ViewAssetReturn {
        use phoenix_rise_ix::hawkeye::{create_hawkeye_view_margin_for_asset_ix, decode_hawkeye_return, HawkeyeTraderViewAccounts};
        let v = &self.w.v;
        let accounts = HawkeyeTraderViewAccounts {
            phoenix_program_id: PHOENIX_PROGRAM_ID,
            global_config: PHOENIX_GLOBAL_CONFIG,
            global_trader_index: v.gti.clone(),
            active_trader_buffer: v.atb.clone(),
            perp_asset_map: v.perp_asset_map,
            trader,
        };
        let ix = create_hawkeye_view_margin_for_asset_ix(accounts, self.gamma(asset).asset_id);
        let admin = self.admin();
        let meta = self.w.v.ctx.try_send_instructions_with_metadata(vec![ix.into()], admin).unwrap();
        let mut data = meta.return_data.data;
        data.resize(std::mem::size_of::<phoenix_rise_ix::hawkeye::ViewAssetReturn>(), 0);
        decode_hawkeye_return(&data, "view_margin_for_asset").unwrap()
    }

    /// The vault's Phoenix equity (collateral, uPnL and funding), from Phoenix's view, in dollars.
    pub fn phoenix_equity(&mut self, asset: Asset) -> f64 {
        let m = self.view_margin(asset);
        (m.collateral_quote_lots + m.unrealized_pnl_quote_lots + m.unsettled_funding_quote_lots) as f64 / 1e6
    }

    /// The USDC Phoenix lets the vault take out now.
    pub fn phoenix_withdrawable(&mut self, asset: Asset) -> u64 {
        self.view_margin(asset).withdrawable_collateral_quote_lots as u64
    }

    fn view_margin(&mut self, asset: Asset) -> phoenix_rise_ix::hawkeye::ViewMarginReturn {
        use phoenix_rise_ix::hawkeye::{create_hawkeye_view_margin_ix, decode_hawkeye_return, HawkeyeTraderViewAccounts, ViewMarginReturn};
        let v = &self.w.v;
        let accounts = HawkeyeTraderViewAccounts {
            phoenix_program_id: PHOENIX_PROGRAM_ID,
            global_config: PHOENIX_GLOBAL_CONFIG,
            global_trader_index: v.gti.clone(),
            active_trader_buffer: v.atb.clone(),
            perp_asset_map: v.perp_asset_map,
            trader: self.gamma(asset).trader,
        };
        let admin = self.admin();
        let meta = self.w.v.ctx.try_send_instructions_with_metadata(vec![create_hawkeye_view_margin_ix(accounts).into()], admin).unwrap();
        let mut data = meta.return_data.data;
        data.resize(std::mem::size_of::<ViewMarginReturn>(), 0);
        decode_hawkeye_return(&data, "view_margin").unwrap()
    }

    // ------------------------------------------------------------ Vanna: the shares as margin collateral

    /// Everything the oracle reads to price `asset`'s gamma share: the vault, its share mint, its USDC account, the
    /// venue, the options position, every leg's series and the asset's Pyth feed, Phoenix's exchange, asset map, the
    /// vault's trader and orderbook, the market's index accounts and PHUSD's feed.
    pub fn gamma_keys(&self, asset: Asset) -> Vec<Pubkey> {
        let g = self.gamma(asset);
        let mut keys = vec![
            g.gamma_vault,
            g.share_mint,
            g.vault_usdc,
            VENUE,
            g.options_position,
            g.feed,
            EXCHANGE,
            self.w.v.perp_asset_map,
            g.trader,
            g.orderbook,
        ];
        keys.extend(self.leg_series(asset));
        keys.extend(market(asset).index_price.accounts());
        keys.extend(phusd_oracle().accounts());
        // Its idle cash and its options are USDC, at the book's USDC price.
        keys.extend(usdc_oracle().accounts());
        let mut unique = Vec::new();
        for key in keys {
            if !unique.contains(&key) {
                unique.push(key);
            }
        }
        unique
    }

    /// The gamma share's price source (`PhoenixGamma`, the vault as its receipt account) and its registration as an
    /// allowed token: what the deploy script does for each vault.
    pub fn register_share(&mut self, asset: Asset) -> TransactionResult {
        let a = self.w.admin.pubkey();
        let g = self.gamma(asset).clone();
        let keys = self.gamma_keys(asset);
        let config = gamma_oracle(&g.gamma_vault);
        let source = ix_set_price_source_as(&a, &g.share_mint, SourceKind::PhoenixGamma, config, &keys);
        let register = ix_register_token(&a, &a, &g.share_mint, &TOKEN, &keys, UNCAPPED, true);
        let admin = self.w.admin.insecure_clone();
        self.w.send_v0(&admin, &[compute_budget(), source, register])
    }

    /// Every token a margin may hold: USDC, the basis vaults' shares, the gamma vaults' shares.
    pub fn mints(&self) -> Vec<Pubkey> {
        let mut mints = self.w.mints();
        mints.extend(Asset::ALL.map(|asset| self.gamma(asset).share_mint));
        mints
    }

    pub fn share_vault(&self, m: &Margin, asset: Asset) -> u64 {
        crate::world::token_balance_or_zero(&self.w.v.ctx.svm, &margin_vault_ata(&m.margin, &self.gamma(asset).share_mint))
    }

    pub fn usdc_vault(&self, m: &Margin) -> u64 {
        self.w.usdc_vault(m)
    }

    /// The gamma vaults whose shares the margin holds now.
    pub fn held(&self, m: &Margin) -> Vec<Asset> {
        Asset::ALL.into_iter().filter(|asset| self.share_vault(m, *asset) > 0).collect()
    }

    /// USDC's feed and every key of the gamma vaults in `assets`, each once.
    pub fn oracle_keys(&self, assets: &[Asset]) -> Vec<Pubkey> {
        let mut keys: Vec<Pubkey> = usdc_oracle().accounts().collect();
        for asset in assets {
            for key in self.gamma_keys(*asset) {
                if !keys.contains(&key) {
                    keys.push(key);
                }
            }
        }
        keys
    }

    fn listed(&self, m: &Margin, touches: &[Asset], named_token: Option<&Pubkey>, named_debt: Option<&Pubkey>) -> (Vec<AccountMeta>, u8) {
        let mut include = vec![self.w.usdc];
        include.extend(touches.iter().map(|asset| self.gamma(*asset).share_mint));
        listed_groups(&self.w.v.ctx.svm, &m.authority(), &self.mints(), named_token, named_debt, &include)
    }

    fn valued(&self, m: &Margin, touches: &[Asset]) -> Vec<Asset> {
        let held = self.held(m);
        Asset::ALL.into_iter().filter(|asset| held.contains(asset) || touches.contains(asset)).collect()
    }

    /// `margin_execute` of `call` (a vault instruction built for the margin as its user).
    pub fn ix_execute(&self, m: &Margin, asset: Asset, call: &Instruction) -> Instruction {
        assert_eq!(call.program_id, vanna_hedging_vault::ID);
        let cpi: Vec<AccountMeta> = call
            .accounts
            .iter()
            .map(|meta| match meta.pubkey == m.margin {
                true => AccountMeta { is_signer: false, ..meta.clone() },
                false => meta.clone(),
            })
            .collect();
        let (groups, tokens) = self.listed(m, &[asset], None, None);
        let rest = with_oracles(groups, &self.oracle_keys(&self.valued(m, &[asset])));
        ix_margin_execute_listed(&m.authority(), &vanna_hedging_vault::ID, call.data.clone(), &cpi, &rest, tokens)
    }

    /// A margin's call into a gamma vault: a 1.4M compute budget, the margin's share account (created if missing),
    /// then `margin_execute`.
    pub fn run(&mut self, m: &Margin, asset: Asset, call: &Instruction) -> TransactionResult {
        let u = m.authority();
        let share_mint = self.gamma(asset).share_mint;
        let ixs = vec![compute_budget(), ix_create_vault(&u, &m.margin, &share_mint, &TOKEN), self.ix_execute(m, asset, call)];
        let locked = crate::world::locked_accounts(&u, &ixs);
        assert!(locked <= ACCOUNT_LOCK_LIMIT, "{locked} accounts: over Solana's lock limit");
        let user = m.user.insecure_clone();
        self.w.send_v0(&user, &ixs)
    }

    pub fn margin_deposit(&mut self, m: &Margin, asset: Asset, usdc: u64) -> TransactionResult {
        let call = self.deposit_ix(asset, m.margin, usdc, 0);
        self.run(m, asset, &call)
    }

    pub fn margin_withdraw(&mut self, m: &Margin, asset: Asset, shares: u64) -> TransactionResult {
        let call = self.withdraw_ix(asset, m.margin, shares, 0);
        self.run(m, asset, &call)
    }

    fn health_rest(&self, m: &Margin, named_token: &Pubkey, named_debt: Option<&Pubkey>) -> (Vec<AccountMeta>, u8) {
        let (groups, tokens) = self.listed(m, &[], Some(named_token), named_debt);
        (with_oracles(groups, &self.oracle_keys(&self.held(m))), tokens)
    }

    pub fn borrow(&mut self, m: &Margin, amount: u64) -> TransactionResult {
        let usdc = self.w.usdc;
        let (rest, tokens) = self.health_rest(m, &usdc, Some(&usdc));
        let ix = ix_user_borrow_listed(&m.authority(), &m.margin, &usdc, amount, u128::MAX, &rest, tokens);
        let user = m.user.insecure_clone();
        self.w.send_v0(&user, &[compute_budget(), ix])
    }

    /// The margin's share tokens out to its owner's wallet: allowed only while the margin stays healthy.
    pub fn withdraw_shares(&mut self, m: &Margin, asset: Asset, shares: u64) -> TransactionResult {
        let mint = self.gamma(asset).share_mint;
        let (rest, tokens) = self.health_rest(m, &mint, None);
        let u = m.authority();
        let ix = ix_user_withdraw_collateral_listed(&u, &m.margin, &mint, &TOKEN, shares, 0, &rest, tokens);
        let user = m.user.insecure_clone();
        self.w.send_v0(&user, &[compute_budget(), ix_create_vault(&u, &u, &mint, &TOKEN), ix])
    }

    /// A close-out of the margin by `liquidator`: it repays the USDC debt and takes the margin's tokens.
    pub fn liquidate(&mut self, liquidator: &solana_keypair::Keypair, m: &Margin) -> TransactionResult {
        let oracles = self.oracle_keys(&self.held(m));
        let ixs = close_out_ixs(&self.w.v.ctx.svm, &liquidator.pubkey(), &m.authority(), &self.mints(), &oracles);
        self.w.send_v0(liquidator, &ixs)
    }

    /// The oracle's answer for `shares` of `asset`'s gamma vault, reading `keys` (after the price book).
    pub fn share_value_with(&mut self, asset: Asset, shares: u64, keys: &[Pubkey]) -> TransactionResult {
        let mut accounts = vanna_oracle::accounts::GetPrice {}.to_account_metas(None);
        accounts.extend(oracle_segment(keys).into_iter().skip(1));
        let query = PriceQuery::token(self.gamma(asset).share_mint, shares, false);
        let ix = Instruction {
            program_id: ORACLE,
            accounts,
            data: vanna_oracle::instruction::GetPrice { queries: vec![query] }.data(),
        };
        let admin = self.w.admin.insecure_clone();
        let (tx, _) = v0_transaction(&mut self.w.v.ctx.svm, &admin, &[compute_budget(), ix]);
        self.w.v.ctx.svm.simulate_transaction(tx).map(|sim| sim.meta)
    }

    /// `shares` of `asset`'s gamma vault in dollars, at the oracle's price, and the checks it passed.
    pub fn share_usd(&mut self, asset: Asset, shares: u64) -> (f64, u8) {
        let keys = self.oracle_keys(&[asset]);
        let meta = self.share_value_with(asset, shares, &keys).unwrap_or_else(|e| panic!("oracle: {:#?}", e.meta.logs));
        let mut data = meta.return_data.data;
        data.resize(4 + 33, 0);
        let results = Vec::<PriceResult>::try_from_slice(&data).unwrap();
        (results[0].value as f64 / 1e9, results[0].checks)
    }
}

/// A gamma share's price setting: the vault as its receipt account, the vault program as its receipt program, nothing
/// else.
pub fn gamma_oracle(vault: &Pubkey) -> OracleConfig {
    OracleConfig {
        receipt_account: *vault,
        receipt_program: vanna_oracle::basis::BASIS_PROGRAM,
        ..OracleConfig::default()
    }
}
