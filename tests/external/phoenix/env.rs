//! The Phoenix suite's world: Vanna (core, oracle, validator) on LiteSVM, Phoenix and Ember from the localnet fixture,
//! a USDC pool, PHUSD (Phoenix's collateral) as an allowed token priced at USDC, and Phoenix registered as the venue.
//! Its markets: the fixture's BTC, ETH and SOL, NVDA and TSLA added like ETH (the five `MARKETS` a margin may trade),
//! and META, a live Phoenix market a margin may not trade. Every index price is posted where `MARKETS` reads it: Pyth's
//! BTC, ETH and SOL accounts, and Kamino's Scope prices for SOL, NVDA and TSLA. Helpers build every call a margin
//! makes there and every liquidation account list.
use crate::common::kamino::set_token_balance;
use crate::common::*;
use crate::exchange::*;
use anchor_lang::prelude::*;
use anchor_lang::solana_program::instruction::{AccountMeta, Instruction};
use anchor_lang::{InstructionData, ToAccountMetas};
use litesvm::types::TransactionResult;
use litesvm::LiteSVM;
use solana_account::ReadableAccount;
use solana_keypair::Keypair;
use solana_signer::Signer as SvmSigner;
use vanna_credit_layer::constants::VENUE_SEED;
use vanna_credit_layer::interface::{VenuePrice, VenueQuery};
use vanna_oracle::phoenix::{
    allowed_market, amount_data, trader_address, MarketOrder, PhoenixMarket, ASK, BID, DEPOSIT_FUNDS, EMBER_DEPOSIT,
    EMBER_WITHDRAW, NO_FLAGS, REDUCE_ONLY, WITHDRAW_FUNDS,
};

pub const UNIT: u64 = 1_000_000;
pub const PRICE_AGE: u32 = 3_600;
pub const LONG: u8 = BID;
pub const SHORT: u8 = ASK;
/// A liquidation's close may name a limit this far from the index: the core judges what the close cost, not the limit.
pub const CLOSE_LIMIT_BPS: f64 = 500.0;

/// Pyth's feed ids for BTC/USD, ETH/USD and SOL/USD: their price accounts are the ones `MARKETS` names.
pub const BTC_FEED: &str = "e62df6c8b4a85fe1a67db44dc12de5db330f7ac66b72dc658afedf0f4a415b43";
pub const ETH_FEED: &str = "ff61491a931112ddf1bd8147cd1b641375f79f5825126d665480874634fd0ace";
pub const SOL_FEED: &str = "ef0d8b6fda2ceba41da15d4095d1da392a0d2f8ed0c6c7bc0f4cfac8c280b56d";

/// Markets added to the fixture like ETH, at a price: the two allowed stocks, and META, which a margin may not trade.
const ADDED: [(&str, f64); 3] = [("NVDA", 180.0), ("TSLA", 380.0), ("META", 700.0)];
/// Every market, the fixture's first.
const SYMBOLS: [&str; 6] = ["BTC", "ETH", "SOL", "NVDA", "TSLA", "META"];

pub fn feed_id(hex: &str) -> [u8; 32] {
    let mut id = [0u8; 32];
    for (at, byte) in id.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * at..2 * at + 2], 16).unwrap();
    }
    id
}

/// The Pyth feed whose price account is `account`.
fn feed_of(account: &Pubkey) -> [u8; 32] {
    [BTC_FEED, ETH_FEED, SOL_FEED]
        .map(feed_id)
        .into_iter()
        .find(|feed| pyth_account(feed) == *account)
        .expect("a known feed")
}

pub fn symbol_bytes(symbol: &str) -> [u8; 16] {
    let mut bytes = [0u8; 16];
    bytes[..symbol.len()].copy_from_slice(symbol.as_bytes());
    bytes
}

#[derive(Clone, Copy)]
pub struct Market {
    pub symbol: &'static str,
    pub orderbook: Pubkey,
    pub spline: Pubkey,
    pub usd: f64,
}

impl Market {
    /// Its entry in `MARKETS`: none for a market a margin may not trade.
    pub fn config(&self) -> Option<&'static PhoenixMarket> {
        allowed_market(&symbol_bytes(self.symbol))
    }

    /// The accounts its index price reads.
    pub fn index_accounts(&self) -> Vec<Pubkey> {
        self.config().map_or_else(Vec::new, |market| market.index_price.accounts().collect())
    }
}

pub struct Env {
    pub svm: LiteSVM,
    pub admin: Keypair,
    pub ex: Exchange,
    pub usdc: Pubkey,
    pub phusd: Pubkey,
    pub exchange: Pubkey,
    pub markets: Vec<Market>,
}

pub struct Trader {
    pub user: Keypair,
    pub margin: Pubkey,
}

pub struct PhoenixTrader {
    pub collateral: i64,
    pub positions: Vec<(u32, i64, i64)>,
}

/// A call a liquidation makes: its data and accounts.
pub type Call = (Vec<u8>, Vec<AccountMeta>);

pub fn venue_pda() -> Pubkey {
    Pubkey::find_program_address(&[VENUE_SEED], &vanna_credit_layer::ID).0
}

pub fn usdc_oracle() -> OracleConfig {
    pyth_oracle(&USDC_FEED, PRICE_AGE, 200)
}

pub fn ro(key: Pubkey) -> AccountMeta {
    AccountMeta::new_readonly(key, false)
}

pub fn market_order(ex: &Exchange, m: &Market, side: u8, lots: u64, reduce_only: bool) -> MarketOrder {
    let limit = if side == BID { m.usd * 1.02 } else { m.usd * 0.98 };
    MarketOrder {
        side,
        price_in_ticks: Some(ex.ticks(m.symbol, limit)),
        num_base_lots: lots,
        order_flags: if reduce_only { REDUCE_ONLY } else { NO_FLAGS },
        ..MarketOrder::default()
    }
}

pub fn token_balance_or_zero(svm: &LiteSVM, key: &Pubkey) -> u64 {
    svm.get_account(key)
        .filter(|a| a.data.len() >= 72)
        .map_or(0, |a| u64::from_le_bytes(a.data[64..72].try_into().unwrap()))
}

pub fn fetch_venue(svm: &LiteSVM) -> vanna_credit_layer::state::Venue {
    let data = svm.get_account(&venue_pda()).expect("venue").data;
    anchor_lang::AccountDeserialize::try_deserialize(&mut data.as_slice()).unwrap()
}

pub fn validator_error(error: vanna_validator::ValidatorError) -> u32 {
    error.into()
}

pub fn oracle_error(error: vanna_oracle::OracleError) -> u32 {
    error.into()
}

impl Env {
    pub fn market(&self, symbol: &str) -> Market {
        *self.markets.iter().find(|m| m.symbol == symbol).unwrap()
    }

    /// The base lots worth `dollars` at the market's price now.
    pub fn lots(&self, symbol: &str, dollars: f64) -> u64 {
        let decimals = self.ex.market(symbol)["baseLotDecimals"].as_i64().unwrap() as i32;
        (dollars / self.market(symbol).usd * 10f64.powi(decimals)).round() as u64
    }

    pub fn now(&self) -> i64 {
        self.svm.get_sysvar::<Clock>().unix_timestamp
    }

    /// Posts `usd` now wherever the market's index price is read: its Pyth account, and its Scope price and TWAP. A
    /// market a margin may not trade has no index.
    pub fn set_index_price(&mut self, symbol: &str, usd: f64) {
        let m = self.market(symbol);
        let now = self.now();
        if let Some(market) = m.config() {
            let index = &market.index_price;
            if index.pyth_price != Pubkey::default() {
                set_pyth(&mut self.svm, feed_of(&index.pyth_price), (usd * 1e8).round() as i64, -8, now);
            }
            if index.scope_prices != Pubkey::default() {
                let value = (usd * 1e8).round() as u64;
                let entries = [(index.scope_chain[0], value, 8, now), (index.scope_twap_chain[0], value, 8, now)];
                set_scope_prices(&mut self.svm, &index.scope_prices, &entries);
            }
        }
        self.markets.iter_mut().find(|m| m.symbol == symbol).unwrap().usd = usd;
    }

    /// Every index price posted again, now.
    pub fn repost_index_prices(&mut self) {
        for m in self.markets.clone() {
            self.set_index_price(m.symbol, m.usd);
        }
    }

    /// The index, Phoenix's mark and the maker levels all move to `usd`.
    pub fn move_market(&mut self, symbol: &str, usd: f64) {
        self.set_index_price(symbol, usd);
        self.ex.cancel_levels(&mut self.svm, symbol);
        self.ex.set_price(&mut self.svm, symbol, usd);
        self.ex.place_levels(&mut self.svm, symbol, usd);
    }

    /// Phoenix's book (its mark, spline and maker levels) moves to `factor` of the index, which stays: what a close
    /// there costs against the index.
    pub fn shift_book(&mut self, symbol: &str, factor: f64) {
        let usd = self.market(symbol).usd * factor;
        self.ex.cancel_levels(&mut self.svm, symbol);
        self.ex.set_price(&mut self.svm, symbol, usd);
        self.ex.place_levels(&mut self.svm, symbol, usd);
    }

    pub fn prime(&mut self, slots: u64) {
        let slot = self.svm.get_sysvar::<Clock>().slot;
        self.svm.warp_to_slot(slot + slots);
        let prices: Vec<(String, f64)> = self
            .ex
            .symbols()
            .into_iter()
            .map(|symbol| {
                let usd = self
                    .markets
                    .iter()
                    .find(|m| m.symbol == symbol)
                    .map_or_else(|| self.ex.initial_usd(&symbol), |m| m.usd);
                (symbol, usd)
            })
            .collect();
        for (symbol, usd) in &prices {
            self.ex.set_price(&mut self.svm, symbol, *usd);
        }
        self.ex.replay(&mut self.svm, "orderbookPlaceLevels");
        for (symbol, usd) in prices.iter().filter(|(symbol, _)| self.ex.added_markets().contains(symbol)) {
            self.ex.place_levels(&mut self.svm, symbol, *usd);
        }
    }

    /// Past Phoenix's deposit cooldown (150 slots after a trader's last deposit, no withdrawal), with every market's
    /// price posted again at the new slot.
    pub fn cool_down(&mut self) {
        let slot = self.svm.get_sysvar::<Clock>().slot;
        self.svm.warp_to_slot(slot + 151);
        for m in self.markets.clone() {
            self.ex.set_price(&mut self.svm, m.symbol, m.usd);
        }
        self.repost_index_prices();
    }

    pub fn ix_register_venue_by(&self, admin: &Pubkey) -> Instruction {
        Instruction {
            program_id: vanna_credit_layer::ID,
            accounts: vanna_credit_layer::accounts::AdminRegisterVenue {
                admin: *admin,
                payer: *admin,
                protocol_config: protocol_config_pda().0,
                integration: integration_pda(&PHOENIX),
                oracle: ORACLE,
                collateral_asset: asset_config_pda(&self.phusd).0,
                venue: venue_pda(),
                system_program: anchor_lang::system_program::ID,
            }
            .to_account_metas(None),
            data: vanna_credit_layer::instruction::AdminRegisterVenue {}.data(),
        }
    }

    /// A user with a margin holding `deposit` USDC, and a Phoenix trader registered for the margin.
    pub fn trader(&mut self, deposit: u64) -> Trader {
        let user = funded_keypair(&mut self.svm);
        let u = user.pubkey();
        let (margin, _) = margin_pda(&u);
        set_token_balance(&mut self.svm, &u, &self.usdc, deposit);
        send(&mut self.svm, &user, &[ix_user_create_margin(&u, &u)], &[]).unwrap();
        send(&mut self.svm, &user, &[ix_user_deposit_collateral(&u, &margin, &self.usdc, deposit)], &[]).unwrap();
        self.ex.register(&mut self.svm, &margin, &trader_address(&margin));
        Trader { user, margin }
    }

    pub fn mints(&self) -> Vec<Pubkey> {
        vec![self.usdc, self.phusd]
    }

    fn mint_of(&self, index: u16) -> Pubkey {
        self.mints()
            .into_iter()
            .find(|mint| fetch_asset_config(&self.svm, mint).asset_index == index)
            .expect("a known asset")
    }

    pub fn venue_active(&self, t: &Trader) -> bool {
        fetch_margin(&self.svm, &t.user.pubkey()).venue_active
    }

    pub fn held_mints(&self, t: &Trader) -> Vec<Pubkey> {
        let held = fetch_margin(&self.svm, &t.user.pubkey()).held_tokens();
        self.mints().into_iter().filter(|mint| held.holds(fetch_asset_config(&self.svm, mint).asset_index)).collect()
    }

    /// Every allowed token's group and every debt's: what an owner passes with `ALL_TOKENS`.
    pub fn groups(&self, t: &Trader) -> Vec<AccountMeta> {
        margin_groups(&self.svm, &t.user.pubkey(), &self.mints())
    }

    /// The groups of the tokens in `held` (in allow-list order, leaving out `skip`) and of every debt: what a
    /// liquidation passes (`Tokens::Held`), writable for a close-out.
    pub fn held_groups(&self, t: &Trader, held: &[Pubkey], skip: Option<&Pubkey>, writable: bool) -> Vec<AccountMeta> {
        let meta = |key: Pubkey| if writable { AccountMeta::new(key, false) } else { ro(key) };
        let mut groups = Vec::new();
        for index in fetch_protocol_config(&self.svm).allowed_token_indexes() {
            let mint = self.mint_of(index);
            if held.contains(&mint) && Some(&mint) != skip {
                groups.extend([ro(asset_config_pda(&mint).0), meta(margin_vault_ata(&t.margin, &mint))]);
            }
        }
        for index in fetch_margin(&self.svm, &t.user.pubkey()).active_debt_indexes() {
            let mint = self.mint_of(index);
            let reserve = reserve_pda(&mint).0;
            groups.extend([
                ro(asset_config_pda(&mint).0),
                meta(reserve),
                meta(debt_position_pda(&t.margin, &reserve).0),
            ]);
        }
        groups
    }

    /// The markets a margin may trade.
    pub fn allowed(&self) -> Vec<Market> {
        self.markets.iter().filter(|m| m.config().is_some()).copied().collect()
    }

    /// What the oracle reads: the exchange, the asset map, the margin's trader, PHUSD's feed, and every allowed
    /// market's orderbook and index accounts. (`oracle_segment` adds the price book.)
    pub fn price_keys(&self, t: &Trader) -> Vec<Pubkey> {
        self.venue_keys(t, &self.allowed())
    }

    /// The oracle's keys with only `markets`' orderbooks and index accounts.
    pub fn venue_keys(&self, t: &Trader, markets: &[Market]) -> Vec<Pubkey> {
        let mut keys = vec![self.exchange, self.ex.address("perpAssetMap"), trader_address(&t.margin)];
        keys.extend(usdc_oracle().accounts());
        for m in markets {
            keys.push(m.orderbook);
            keys.extend(m.index_accounts());
        }
        keys
    }

    /// The markets the trader holds a position in.
    pub fn held_markets(&self, t: &Trader) -> Vec<Market> {
        self.markets.iter().filter(|m| self.base_lots(t, m.symbol) != 0).copied().collect()
    }

    /// `groups`, the venue account when `venue`, then the oracle's segment. The validator reads only the call.
    pub fn rest(&self, t: &Trader, groups: Vec<AccountMeta>, venue: bool) -> Vec<AccountMeta> {
        let mut rest = groups;
        if venue {
            rest.push(ro(venue_pda()));
        }
        rest.extend(oracle_segment(&self.price_keys(t)));
        rest
    }

    /// `margin_execute`, with the venue account when the margin will have one as the call starts (`venue`).
    pub fn ix_execute_with(
        &self,
        t: &Trader,
        target: &Pubkey,
        data: Vec<u8>,
        cpi: &[AccountMeta],
        venue: bool,
    ) -> Instruction {
        let rest = self.rest(t, self.groups(t), venue || *target == PHOENIX);
        ix_margin_execute(&t.user.pubkey(), target, data, cpi, &rest)
    }

    pub fn ix_execute(&self, t: &Trader, target: &Pubkey, data: Vec<u8>, cpi: &[AccountMeta]) -> Instruction {
        self.ix_execute_with(t, target, data, cpi, self.venue_active(t))
    }

    /// A v0 transaction from the user: a 1.4M compute budget, the margin's USDC and PHUSD vaults, then `ixs`.
    pub fn run(&mut self, t: &Trader, ixs: Vec<Instruction>) -> TransactionResult {
        let u = t.user.pubkey();
        let mut all = vec![
            compute_budget(),
            ix_create_vault(&u, &t.margin, &self.usdc, &anchor_spl::token::ID),
            ix_create_vault(&u, &t.margin, &self.phusd, &anchor_spl::token::ID),
        ];
        all.extend(ixs);
        let user = t.user.insecure_clone();
        send_v0(&mut self.svm, &user, &all).0
    }

    pub fn ember_accounts(&self, t: &Trader) -> Vec<AccountMeta> {
        vec![
            ro(t.margin),
            ro(self.ex.address("emberState")),
            ro(self.usdc),
            AccountMeta::new(self.phusd, false),
            AccountMeta::new(margin_vault_ata(&t.margin, &self.usdc), false),
            AccountMeta::new(margin_vault_ata(&t.margin, &self.phusd), false),
            AccountMeta::new(self.ex.address("emberVault"), false),
            ro(anchor_spl::token::ID),
        ]
    }

    fn phoenix_head(&self, t: &Trader) -> Vec<AccountMeta> {
        vec![ro(PHOENIX), ro(self.ex.address("logAuthority")), AccountMeta::new(self.exchange, false), ro(t.margin)]
    }

    pub fn deposit_accounts(&self, t: &Trader) -> Vec<AccountMeta> {
        let mut accounts = self.phoenix_head(t);
        accounts.extend([
            AccountMeta::new(margin_vault_ata(&t.margin, &self.phusd), false),
            AccountMeta::new(trader_address(&t.margin), false),
            AccountMeta::new(self.ex.address("globalVault"), false),
            ro(anchor_spl::token::ID),
        ]);
        accounts.extend(self.ex.trader_indexes());
        accounts
    }

    pub fn withdraw_accounts(&self, t: &Trader) -> Vec<AccountMeta> {
        let mut accounts = self.phoenix_head(t);
        accounts.extend([
            AccountMeta::new(trader_address(&t.margin), false),
            AccountMeta::new(self.ex.address("perpAssetMap"), false),
            AccountMeta::new(self.ex.address("globalVault"), false),
            AccountMeta::new(margin_vault_ata(&t.margin, &self.phusd), false),
            ro(anchor_spl::token::ID),
        ]);
        accounts.extend(self.ex.trader_indexes());
        accounts.push(AccountMeta::new(self.ex.address("withdrawQueue"), false));
        accounts
    }

    pub fn order_accounts(&self, t: &Trader, m: &Market) -> Vec<AccountMeta> {
        let mut accounts = self.phoenix_head(t);
        accounts.extend([
            AccountMeta::new(trader_address(&t.margin), false),
            AccountMeta::new(self.ex.address("perpAssetMap"), false),
        ]);
        accounts.extend(self.ex.trader_indexes());
        accounts.extend([AccountMeta::new(m.orderbook, false), AccountMeta::new(m.spline, false)]);
        accounts
    }

    pub fn ix_wrap(&self, t: &Trader, amount: u64, venue: bool) -> Instruction {
        self.ix_execute_with(t, &EMBER, amount_data(EMBER_DEPOSIT, amount), &self.ember_accounts(t), venue)
    }

    pub fn ix_unwrap_all(&self, t: &Trader, venue: bool) -> Instruction {
        let mut data = EMBER_WITHDRAW.to_vec();
        data.push(0);
        self.ix_execute_with(t, &EMBER, data, &self.ember_accounts(t), venue)
    }

    pub fn ix_deposit(&self, t: &Trader, amount: u64) -> Instruction {
        self.ix_execute_with(t, &PHOENIX, amount_data(DEPOSIT_FUNDS, amount), &self.deposit_accounts(t), true)
    }

    pub fn ix_withdraw(&self, t: &Trader, amount: u64) -> Instruction {
        self.ix_execute_with(t, &PHOENIX, amount_data(WITHDRAW_FUNDS, amount), &self.withdraw_accounts(t), true)
    }

    pub fn ix_order(&self, t: &Trader, m: &Market, order: &MarketOrder) -> Instruction {
        self.ix_execute_with(t, &PHOENIX, order.data(), &self.order_accounts(t, m), true)
    }

    /// Wraps `amount` USDC into PHUSD and deposits it at Phoenix, in one transaction.
    pub fn fund(&mut self, t: &Trader, amount: u64) -> TransactionResult {
        let wrap = self.ix_wrap(t, amount, self.venue_active(t));
        let deposit = self.ix_deposit(t, amount);
        self.run(t, vec![wrap, deposit])
    }

    pub fn trade(&mut self, t: &Trader, symbol: &str, side: u8, lots: u64, reduce_only: bool) -> TransactionResult {
        let m = self.market(symbol);
        let order = market_order(&self.ex, &m, side, lots, reduce_only);
        let ix = self.ix_order(t, &m, &order);
        self.run(t, vec![ix])
    }

    pub fn close(&mut self, t: &Trader, symbol: &str) -> TransactionResult {
        let base = self.base_lots(t, symbol);
        let side = if base > 0 { SHORT } else { LONG };
        self.trade(t, symbol, side, base.unsigned_abs(), true)
    }

    /// Withdraws all the trader's collateral from Phoenix and unwraps every PHUSD back into USDC.
    pub fn withdraw_all(&mut self, t: &Trader) -> TransactionResult {
        self.cool_down();
        let amount = self.phoenix(t).collateral as u64;
        let withdraw = self.ix_withdraw(t, amount);
        let unwrap = self.ix_unwrap_all(t, false);
        self.run(t, vec![withdraw, unwrap])
    }

    pub fn phoenix(&self, t: &Trader) -> PhoenixTrader {
        let data = self.svm.get_account(&trader_address(&t.margin)).expect("trader").data;
        let i64_at = |at: usize| i64::from_le_bytes(data[at..at + 8].try_into().unwrap());
        let len = u64::from_le_bytes(data[224..232].try_into().unwrap()) as usize;
        let positions = (0..len)
            .map(|j| 240 + 40 * j)
            .filter(|at| u64::from_le_bytes(data[*at..*at + 8].try_into().unwrap()) < 0xFF00_0000)
            .map(|at| {
                (u64::from_le_bytes(data[at..at + 8].try_into().unwrap()) as u32, i64_at(at + 8), i64_at(at + 16))
            })
            .collect();
        PhoenixTrader { collateral: i64_at(88), positions }
    }

    pub fn asset_id(&self, symbol: &str) -> u32 {
        let data = self.svm.get_account(&self.market(symbol).orderbook).unwrap().data;
        u32::from_le_bytes(data[32..36].try_into().unwrap())
    }

    pub fn base_lots(&self, t: &Trader, symbol: &str) -> i64 {
        let asset_id = self.asset_id(symbol);
        self.phoenix(t).positions.iter().find(|p| p.0 == asset_id).map_or(0, |p| p.1)
    }

    pub fn open_positions(&self, t: &Trader) -> usize {
        self.phoenix(t).positions.iter().filter(|p| p.1 != 0).count()
    }

    pub fn vault(&self, t: &Trader, mint: &Pubkey) -> u64 {
        token_balance_or_zero(&self.svm, &margin_vault_ata(&t.margin, mint))
    }

    /// The remaining accounts of a borrow or a withdrawal of `mint`: the groups without it, the venue account while
    /// the margin has one, and the oracle.
    fn health_accounts(&self, t: &Trader, named_token: &Pubkey, named_debt: Option<&Pubkey>) -> Vec<AccountMeta> {
        let groups = health_groups(&self.svm, &t.user.pubkey(), &self.mints(), Some(named_token), named_debt);
        self.rest(t, groups, self.venue_active(t))
    }

    pub fn ix_borrow(&self, t: &Trader, amount: u64) -> Instruction {
        let rest = self.health_accounts(t, &self.usdc, Some(&self.usdc));
        ix_user_borrow(&t.user.pubkey(), &t.margin, &self.usdc, amount, u128::MAX, &rest)
    }

    pub fn borrow(&mut self, t: &Trader, amount: u64) -> TransactionResult {
        let ix = self.ix_borrow(t, amount);
        let user = t.user.insecure_clone();
        send_v0(&mut self.svm, &user, &[compute_budget(), ix]).0
    }

    pub fn ix_withdraw_collateral(&self, t: &Trader, amount: u64) -> Instruction {
        let rest = self.health_accounts(t, &self.usdc, None);
        ix_user_withdraw_collateral(&t.user.pubkey(), &t.margin, &self.usdc, amount, 0, &rest)
    }

    pub fn withdraw_collateral(&mut self, t: &Trader, amount: u64) -> TransactionResult {
        let ix = self.ix_withdraw_collateral(t, amount);
        let user = t.user.insecure_clone();
        send_v0(&mut self.svm, &user, &[compute_budget(), ix]).0
    }

    /// The oracle's answer for the margin's Phoenix account, as every valuation reads it.
    pub fn venue_price(&mut self, t: &Trader) -> VenuePrice {
        let mut accounts = vanna_oracle::accounts::GetPrice {}.to_account_metas(None);
        accounts.extend(oracle_segment(&self.price_keys(t)).into_iter().skip(1));
        let ix = Instruction {
            program_id: ORACLE,
            accounts,
            data: vanna_oracle::instruction::GetVenuePrice { query: VenueQuery { program: PHOENIX, margin: t.margin } }
                .data(),
        };
        let payer = self.admin.insecure_clone();
        let meta = simulate_v0(&mut self.svm, &payer, &[compute_budget(), ix]);
        VenuePrice::try_from_slice(&meta.return_data.data).unwrap()
    }

    /// A reduce-only close of the whole position, its limit `band_bps` from the index.
    pub fn close_call(&self, t: &Trader, symbol: &str, band_bps: f64) -> Call {
        let m = self.market(symbol);
        let base = self.base_lots(t, symbol);
        let side = if base > 0 { SHORT } else { LONG };
        let mut order = market_order(&self.ex, &m, side, base.unsigned_abs(), true);
        order.min_base_lots_to_fill = base.unsigned_abs();
        let band = band_bps / 10_000.0;
        let limit = if side == LONG { m.usd * (1.0 + band) } else { m.usd * (1.0 - band) };
        order.price_in_ticks = Some(self.ex.ticks(symbol, limit));
        (order.data(), self.order_accounts(t, &m))
    }

    /// A withdrawal of `amount` PHUSD into the margin's vault.
    pub fn withdraw_call(&self, t: &Trader, amount: u64) -> Call {
        (amount_data(WITHDRAW_FUNDS, amount), self.withdraw_accounts(t))
    }

    /// A close for every open position.
    pub fn closes(&self, t: &Trader) -> Vec<Call> {
        self.held_markets(t).iter().map(|m| self.close_call(t, m.symbol, CLOSE_LIMIT_BPS)).collect()
    }

    /// What the trader holds at Phoenix once `calls` have run in a venue liquidation, from a simulation: how a
    /// liquidator sizes the withdrawal that follows its closes.
    pub fn collateral_after(&mut self, liquidator: &Keypair, t: &Trader, calls: &[Call]) -> u64 {
        let l = liquidator.pubkey();
        let ixs = vec![
            compute_budget(),
            ix_create_vault(&l, &t.margin, &self.phusd, &anchor_spl::token::ID),
            self.ix_liquidate_venue(&l, t, calls),
        ];
        let (tx, _) = v0_transaction(&mut self.svm, liquidator, &ixs);
        let simulated = self.svm.simulate_transaction(tx).unwrap_or_else(|e| panic!("closes: {:#?}", e.meta.logs));
        let trader = trader_address(&t.margin);
        let (_, account) = simulated.post_accounts.iter().find(|(key, _)| *key == trader).expect("the trader");
        u64::try_from(i64::from_le_bytes(account.data()[88..96].try_into().unwrap())).unwrap()
    }

    /// Every close, then the withdrawal of everything they leave at Phoenix.
    pub fn close_and_withdraw(&mut self, liquidator: &Keypair, t: &Trader) -> Vec<Call> {
        let mut calls = self.closes(t);
        let left = self.collateral_after(liquidator, t, &calls);
        calls.push(self.withdraw_call(t, left));
        calls
    }

    pub fn ix_liquidate_venue(&self, liquidator: &Pubkey, t: &Trader, calls: &[Call]) -> Instruction {
        let mut accounts = vanna_credit_layer::accounts::PublicLiquidateVenue {
            liquidator: *liquidator,
            protocol_config: protocol_config_pda().0,
            margin_account: t.margin,
            venue: venue_pda(),
            integration: integration_pda(&PHOENIX),
            target_program: PHOENIX,
            validator: VALIDATOR,
            collateral_asset: asset_config_pda(&self.phusd).0,
            collateral_vault: margin_vault_ata(&t.margin, &self.phusd),
            event_authority: event_authority(),
            program: vanna_credit_layer::ID,
        }
        .to_account_metas(None);
        for (_, metas) in calls {
            accounts.extend_from_slice(metas);
        }
        let held = self.held_mints(t);
        accounts.extend(self.held_groups(t, &held, Some(&self.phusd), false));
        // Only what the oracle reads: every Phoenix orderbook passed costs about 4,700 compute units per call to another
        // program, for its 1.2 MB of data. The validator reads only each call's own accounts.
        accounts.extend(oracle_segment(&self.venue_keys(t, &self.held_markets(t))));
        let calls = calls
            .iter()
            .map(|(data, metas)| vanna_credit_layer::instructions::VenueCall {
                data: data.clone(),
                account_count: metas.len() as u16,
            })
            .collect();
        Instruction {
            program_id: vanna_credit_layer::ID,
            accounts,
            data: vanna_credit_layer::instruction::PublicLiquidateVenue { calls }.data(),
        }
    }

    /// `public_liquidate` as it runs right after a full venue liquidation in the same transaction: PHUSD is held from
    /// then on and the venue account is gone (`venue_after`).
    pub fn ix_close_out(
        &self,
        liquidator: &Pubkey,
        t: &Trader,
        held_after: &[Pubkey],
        venue_after: bool,
    ) -> Instruction {
        let mut groups = self.held_groups(t, held_after, None, true);
        if venue_after {
            groups.push(ro(venue_pda()));
        }
        let mut settlement = Vec::new();
        for mint in self.mints() {
            settlement.extend([ro(mint), AccountMeta::new(get_associated_token_address(liquidator, &mint), false)]);
        }
        settlement.push(ro(anchor_spl::token::ID));
        settlement.push(AccountMeta::new(fetch_reserve(&self.svm, &self.usdc).liquidity_vault, false));
        // With the venue gone the oracle only prices tokens: their feeds are all it reads.
        let oracles = if venue_after { self.price_keys(t) } else { usdc_oracle().accounts().collect() };
        ix_public_liquidate(liquidator, &t.margin, &groups, &settlement, &oracles)
    }

    /// A liquidator with `usdc` USDC to repay with.
    pub fn liquidator(&mut self, usdc: u64) -> Keypair {
        let liquidator = funded_keypair(&mut self.svm);
        set_token_balance(&mut self.svm, &liquidator.pubkey(), &self.usdc, usdc);
        liquidator
    }

    /// One transaction: close everything at Phoenix and withdraw it (`calls`), then the close-out.
    pub fn liquidate(&mut self, liquidator: &Keypair, t: &Trader, calls: &[Call]) -> TransactionResult {
        let l = liquidator.pubkey();
        let mut held_after = self.held_mints(t);
        if !held_after.contains(&self.phusd) {
            held_after.push(self.phusd);
        }
        let ixs = vec![
            compute_budget(),
            ix_create_vault(&l, &t.margin, &self.phusd, &anchor_spl::token::ID),
            self.ix_liquidate_venue(&l, t, calls),
            ix_create_vault(&l, &l, &self.phusd, &anchor_spl::token::ID),
            self.ix_close_out(&l, t, &held_after, false),
        ];
        send_v0(&mut self.svm, liquidator, &ixs).0
    }

    /// `public_liquidate_venue` alone.
    pub fn liquidate_venue(&mut self, liquidator: &Keypair, t: &Trader, calls: &[Call]) -> TransactionResult {
        let ixs = vec![compute_budget(), self.ix_liquidate_venue(&liquidator.pubkey(), t, calls)];
        send_v0(&mut self.svm, liquidator, &ixs).0
    }
}

pub fn setup() -> Env {
    build(true)
}

/// Everything but the venue registration.
pub fn setup_without_venue() -> Env {
    build(false)
}

fn build(register_venue: bool) -> Env {
    let mut svm = setup_svm();
    let mut ex = Exchange::load_with(&mut svm, None);
    let usdc = ex.usdc();
    let phusd = ex.mint("phoenixCollateral");
    let exchange = ex.address("globalConfig");
    assert_eq!(exchange, vanna_oracle::phoenix::EXCHANGE, "the fixture's exchange is Phoenix's own");
    for (symbol, usd) in ADDED {
        ex.add_market(&mut svm, symbol, "ETH", usd);
    }
    let markets: Vec<Market> = SYMBOLS
        .into_iter()
        .map(|symbol| {
            let m = ex.market(symbol);
            Market {
                symbol,
                orderbook: m["orderbook"].as_str().unwrap().parse().unwrap(),
                spline: m["spline"].as_str().unwrap().parse().unwrap(),
                usd: m["initialMarkPriceAtoms"].as_u64().unwrap() as f64 / 1e3,
            }
        })
        .collect();
    let admin = funded_keypair(&mut svm);
    let mut env = Env { svm, admin, ex, usdc, phusd, exchange, markets };
    env.repost_index_prices();
    let a = env.admin.pubkey();
    let admin = env.admin.insecure_clone();
    let svm = &mut env.svm;
    set_upgrade_authority(svm, &a);
    send(svm, &admin, &[ix_initialize_protocol(&a, &Pubkey::new_unique(), &a, 8)], &[]).unwrap();
    for mint in [usdc, phusd] {
        let register =
            ix_admin_register_asset_with(&a, &a, &mint, &anchor_spl::token::ID, usdc_oracle(), &[], UNCAPPED, true);
        send(svm, &admin, &register, &[]).unwrap();
    }
    send(
        svm,
        &admin,
        &[ix_admin_initialize_reserve(&a, &a, &usdc, DEFAULT_RATE_CURVE, 1_000, UNCAPPED, UNCAPPED, 0)],
        &[],
    )
    .unwrap();
    for target in [PHOENIX, EMBER] {
        send(svm, &admin, &[ix_admin_register_integration(&a, &a, &target, VALIDATOR)], &[]).unwrap();
    }
    if register_venue {
        let ix = env.ix_register_venue_by(&a);
        send(&mut env.svm, &admin, &[ix], &[]).unwrap_or_else(|e| panic!("venue: {:#?}", e.meta.logs));
    }
    let svm = &mut env.svm;
    let lender = funded_keypair(svm);
    set_token_balance(svm, &lender.pubkey(), &usdc, 100_000 * UNIT);
    send(svm, &lender, &[ix_lender_supply(&lender.pubkey(), &usdc, 100_000 * UNIT, 1)], &[]).unwrap();
    env.prime(200);
    env.repost_index_prices();
    env
}
