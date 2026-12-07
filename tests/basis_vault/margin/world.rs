//! The margin suite's world: the three basis vaults in Phoenix's fixture (`env::Env`: the real Phoenix, Ember and
//! Hawkeye programs, the vault program, Jupiter's mock), and Vanna around them on the same LiteSVM:
//! - the core, the oracle and the validator, the price book, a USDC pool a lender has supplied;
//! - USDC priced by its Pyth feed, and PHUSD (Phoenix's collateral, what the vaults' margin is held in) by a feed of
//!   its own, so a test can move it apart from USDC;
//! - each vault's share mint an allowed token priced by `SourceKind::PhoenixBasis` (the vault itself is its receipt
//!   account), and the vault program an integration the validator reviews;
//! - every market's index price posted where `vanna_oracle::phoenix::MARKETS` reads it: Pyth's BTC, ETH and SOL
//!   accounts, and Kamino's Scope prices for SOL.
//!
//! A margin reaches a vault only through `margin_execute`, with the exact instruction a wallet sends (`Env`'s
//! builders, the margin in the user's place), so the vault cannot tell a margin from a wallet.
use crate::common::*;
use crate::env::{Asset, Env};
use anchor_lang::prelude::*;
use anchor_lang::solana_program::instruction::{AccountMeta, Instruction};
use anchor_lang::{AnchorDeserialize, InstructionData, ToAccountMetas};
use litesvm::types::TransactionResult;
use solana_account::Account as SvmAccount;
use solana_keypair::Keypair;
use solana_signer::Signer as SvmSigner;
use std::collections::HashMap;
use vanna_credit_layer::interface::{PriceQuery, PriceResult};
use vanna_oracle::basis::BASIS_PROGRAM;
use vanna_oracle::phoenix::{PhoenixMarket, EXCHANGE, MARKETS};

pub const UNIT: u64 = 1_000_000;
pub const PRICE_AGE: u32 = 3_600;
/// PHUSD's own test feed: USDC's (`USDC_FEED`) is `[1; 32]`, wrapped SOL's `[2; 32]`.
pub const PHUSD_FEED: [u8; 32] = [3u8; 32];
/// The accounts Solana lets one transaction lock (mainnet: `increase_tx_account_lock_limit` is not active).
pub const ACCOUNT_LOCK_LIMIT: usize = 64;
const TOKEN: Pubkey = anchor_spl::token::ID;
const NATIVE_MINT: Pubkey = pubkey!("So11111111111111111111111111111111111111112");

/// Pyth's feed ids for BTC/USD, ETH/USD and SOL/USD: their price accounts are the ones `MARKETS` names.
const PYTH_FEEDS: [&str; 3] = [
    "e62df6c8b4a85fe1a67db44dc12de5db330f7ac66b72dc658afedf0f4a415b43",
    "ff61491a931112ddf1bd8147cd1b641375f79f5825126d665480874634fd0ace",
    "ef0d8b6fda2ceba41da15d4095d1da392a0d2f8ed0c6c7bc0f4cfac8c280b56d",
];

fn feed_id(hex: &str) -> [u8; 32] {
    let mut id = [0u8; 32];
    for (at, byte) in id.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * at..2 * at + 2], 16).unwrap();
    }
    id
}

/// The Pyth feed whose price account is `account`.
fn feed_of(account: &Pubkey) -> [u8; 32] {
    PYTH_FEEDS.map(feed_id).into_iter().find(|feed| pyth_account(feed) == *account).expect("a known feed")
}

pub fn market(asset: Asset) -> &'static PhoenixMarket {
    MARKETS.iter().find(|m| m.symbol == asset.symbol()).expect("an allowed market")
}

pub fn usdc_oracle() -> OracleConfig {
    pyth_oracle(&USDC_FEED, PRICE_AGE, 200)
}

pub fn phusd_oracle() -> OracleConfig {
    pyth_oracle(&PHUSD_FEED, PRICE_AGE, 200)
}

/// A share mint's price setting: the vault as its receipt account, the vault program as its receipt program, nothing
/// else.
pub fn basis_oracle(vault: &Pubkey) -> OracleConfig {
    OracleConfig { receipt_account: *vault, receipt_program: BASIS_PROGRAM, ..OracleConfig::default() }
}

pub fn ro(key: Pubkey) -> AccountMeta {
    AccountMeta::new_readonly(key, false)
}

pub fn validator_error(error: vanna_validator::ValidatorError) -> u32 {
    error.into()
}

pub fn oracle_error(error: vanna_oracle::OracleError) -> u32 {
    error.into()
}

/// The unique accounts of a transaction carrying `ixs` from `payer`: what Solana locks.
pub fn locked_accounts(payer: &Pubkey, ixs: &[Instruction]) -> usize {
    let mut keys = vec![*payer];
    for ix in ixs {
        for key in std::iter::once(&ix.program_id).chain(ix.accounts.iter().map(|m| &m.pubkey)) {
            if !keys.contains(key) {
                keys.push(*key);
            }
        }
    }
    keys.len()
}

pub struct Margin {
    pub user: Keypair,
    pub margin: Pubkey,
}

impl Margin {
    pub fn authority(&self) -> Pubkey {
        self.user.pubkey()
    }
}

pub struct World {
    pub v: Env,
    pub admin: Keypair,
    pub usdc: Pubkey,
    pub phusd: Pubkey,
    /// The index price last posted per market.
    pub index: HashMap<&'static str, f64>,
    pub phusd_usd: f64,
}

impl World {
    /// The vaults (created, onboarded and quoted around, as `Env::new` leaves them) and Vanna, set up as the deploy
    /// script sets mainnet up.
    pub fn new() -> Self {
        let mut v = Env::new();
        let svm = &mut v.ctx.svm;
        svm.add_program(vanna_credit_layer::ID, program_bytes()).unwrap();
        for (id, bytes) in agent_programs() {
            svm.add_program(id, bytes).unwrap();
        }
        write_empty_price_book(svm);
        let admin = funded_keypair(svm);
        svm.airdrop(&admin.pubkey(), 100_000_000_000).unwrap();
        set_upgrade_authority(svm, &admin.pubkey());
        let usdc = v.usdc_mint;
        let phusd = v.phoenix_mint;
        assert_eq!(
            vanna_hedging_vault::phoenix::PHOENIX_GLOBAL_CONFIG,
            EXCHANGE,
            "the oracle reads the vaults' exchange"
        );
        let mut world = World {
            v,
            admin,
            usdc,
            phusd,
            index: Asset::ALL.into_iter().map(|a| (a.symbol(), a.start_price())).collect(),
            phusd_usd: 1.0,
        };
        world.repost_prices();

        let a = world.admin.pubkey();
        let admin = world.admin.insecure_clone();
        world.send(&admin, &[ix_initialize_protocol(&a, &Pubkey::new_unique(), &a, 8)]).unwrap();
        let register = ix_admin_register_asset_with(&a, &a, &usdc, &TOKEN, usdc_oracle(), &[], UNCAPPED, true);
        world.send(&admin, &register).unwrap();
        world
            .send(
                &admin,
                &[ix_admin_initialize_reserve(&a, &a, &usdc, DEFAULT_RATE_CURVE, 1_000, UNCAPPED, UNCAPPED, 0)],
            )
            .unwrap();
        // PHUSD is in the price book (the vaults' Phoenix equity is valued in it) but no margin token.
        world.send(&admin, &[ix_set_price_source(&a, &phusd, phusd_oracle(), &[])]).unwrap();
        for asset in Asset::ALL {
            world.register_share(asset).unwrap_or_else(|e| panic!("register {asset:?}: {:#?}", e.meta.logs));
        }
        world.send(&admin, &[ix_admin_register_integration(&a, &a, &vanna_hedging_vault::ID, VALIDATOR)]).unwrap();

        let lender = world.wallet(1_000_000 * UNIT);
        let ix = ix_lender_supply(&lender.pubkey(), &usdc, 1_000_000 * UNIT, 1);
        world.send(&lender, &[ix]).unwrap();
        world
    }

    // ------------------------------------------------------------ registration

    /// The share mint's price source (`PhoenixBasis`, the vault as its receipt account) and its registration as an
    /// allowed token: what the deploy script does for each vault.
    pub fn register_share(&mut self, asset: Asset) -> TransactionResult {
        let a = self.admin.pubkey();
        let vault = self.v.vault(asset).clone();
        // The oracle prices the share as it sets the source, and again as the core registers it: each reads every
        // account the price does.
        let keys = self.vault_keys(asset);
        let config = basis_oracle(&vault.basis_vault);
        let source = ix_set_price_source_as(&a, &vault.share_mint, SourceKind::PhoenixBasis, config, &keys);
        let register = ix_register_token(&a, &a, &vault.share_mint, &TOKEN, &keys, UNCAPPED, true);
        let admin = self.admin.insecure_clone();
        self.send_v0(&admin, &[compute_budget(), source, register])
    }

    // ------------------------------------------------------------ prices and time

    pub fn now(&self) -> i64 {
        self.v.ctx.svm.get_sysvar::<Clock>().unix_timestamp
    }

    /// Posts `usd` now wherever `asset`'s market index is read: its Pyth account, and its Scope price and TWAP.
    pub fn post_index(&mut self, asset: Asset, usd: f64) {
        let index = &market(asset).index_price;
        let now = self.now();
        let svm = &mut self.v.ctx.svm;
        if index.pyth_price != Pubkey::default() {
            set_pyth(svm, feed_of(&index.pyth_price), (usd * 1e8).round() as i64, -8, now);
        }
        if index.scope_prices != Pubkey::default() {
            let value = (usd * 1e8).round() as u64;
            let entries = [(index.scope_chain[0], value, 8, now), (index.scope_twap_chain[0], value, 8, now)];
            set_scope_prices(svm, &index.scope_prices, &entries);
        }
        self.index.insert(asset.symbol(), usd);
    }

    /// Every index, USDC's and PHUSD's price posted again, now.
    pub fn repost_prices(&mut self) {
        for asset in Asset::ALL {
            self.post_index(asset, self.index[asset.symbol()]);
        }
        let now = self.now();
        set_pyth(&mut self.v.ctx.svm, USDC_FEED, USDC_PRICE, -8, now);
        set_pyth(&mut self.v.ctx.svm, PHUSD_FEED, (self.phusd_usd * 1e8).round() as i64, -8, now);
    }

    /// The index, Phoenix's mark and oracle, and the maker's quotes all move to `usd`.
    pub fn move_price(&mut self, asset: Asset, usd: f64) {
        self.v.move_price(asset, usd);
        self.post_index(asset, usd);
    }

    pub fn set_phusd(&mut self, usd: f64) {
        self.phusd_usd = usd;
        self.repost_prices();
    }

    /// Hours pass; every price (Phoenix's and Vanna's feeds) is posted again at the new time.
    pub fn warp_hours(&mut self, hours: i64) {
        self.v.warp_hours(hours);
        self.repost_prices();
    }

    // ------------------------------------------------------------ accounts

    /// The mints a margin may hold: USDC, then the three share mints.
    pub fn mints(&self) -> Vec<Pubkey> {
        let mut mints = vec![self.usdc];
        mints.extend(Asset::ALL.map(|asset| self.v.vault(asset).share_mint));
        mints
    }

    pub fn share_mint(&self, asset: Asset) -> Pubkey {
        self.v.vault(asset).share_mint
    }

    /// Everything the oracle reads to price `asset`'s share: the vault, its share mint, its trader account (and
    /// orderbook, for the short), the asset it holds, Phoenix's exchange and asset map, the market's index accounts and
    /// PHUSD's feed.
    pub fn vault_keys(&self, asset: Asset) -> Vec<Pubkey> {
        let vault = self.v.vault(asset);
        let mut keys =
            vec![vault.basis_vault, vault.share_mint, vault.trader, vault.orderbook, EXCHANGE, self.v.perp_asset_map];
        keys.extend(vault.vault_asset);
        keys.extend(market(asset).index_price.accounts());
        keys.extend(phusd_oracle().accounts());
        keys
    }

    /// USDC's feed and every key of the vaults in `assets`, each once.
    pub fn oracle_keys(&self, assets: &[Asset]) -> Vec<Pubkey> {
        let mut keys: Vec<Pubkey> = usdc_oracle().accounts().collect();
        for asset in assets {
            for key in self.vault_keys(*asset) {
                if !keys.contains(&key) {
                    keys.push(key);
                }
            }
        }
        keys
    }

    /// The vaults whose shares the margin holds now.
    pub fn held(&self, m: &Margin) -> Vec<Asset> {
        Asset::ALL.into_iter().filter(|asset| self.share_vault(m, *asset) > 0).collect()
    }

    pub fn share_vault(&self, m: &Margin, asset: Asset) -> u64 {
        token_balance_or_zero(&self.v.ctx.svm, &margin_vault_ata(&m.margin, &self.share_mint(asset)))
    }

    pub fn usdc_vault(&self, m: &Margin) -> u64 {
        token_balance_or_zero(&self.v.ctx.svm, &margin_vault_ata(&m.margin, &self.usdc))
    }

    // ------------------------------------------------------------ wallets and margins

    /// A wallet with 100 SOL and `usdc` USDC in its own account.
    pub fn wallet(&mut self, usdc: u64) -> Keypair {
        let wallet = funded_keypair(&mut self.v.ctx.svm);
        self.v.ctx.svm.airdrop(&wallet.pubkey(), 100_000_000_000).unwrap();
        let w = wallet.pubkey();
        self.send(&wallet, &[ix_create_vault(&w, &w, &self.usdc, &TOKEN)]).unwrap();
        if usdc > 0 {
            self.v.mint_usdc(w, usdc);
        }
        wallet
    }

    /// A user with a margin holding `usdc` USDC.
    pub fn margin(&mut self, usdc: u64) -> Margin {
        let user = self.wallet(usdc);
        let u = user.pubkey();
        let (margin, _) = margin_pda(&u);
        let mut ixs = vec![ix_user_create_margin(&u, &u)];
        if usdc > 0 {
            ixs.push(ix_user_deposit_collateral(&u, &margin, &self.usdc, usdc));
        }
        self.send(&user, &ixs).unwrap();
        Margin { user, margin }
    }

    // ------------------------------------------------------------ transactions

    pub fn send(&mut self, payer: &Keypair, ixs: &[Instruction]) -> TransactionResult {
        send(&mut self.v.ctx.svm, payer, ixs, &[])
    }

    pub fn send_v0(&mut self, payer: &Keypair, ixs: &[Instruction]) -> TransactionResult {
        send_v0(&mut self.v.ctx.svm, payer, ixs).0
    }

    /// The margin's groups for a call: USDC and every share the margin holds or the call names (`touches`), then each
    /// debt; and how many token groups that is.
    pub fn listed(
        &self,
        m: &Margin,
        touches: &[Asset],
        named_token: Option<&Pubkey>,
        named_debt: Option<&Pubkey>,
    ) -> (Vec<AccountMeta>, u8) {
        let mut include = vec![self.usdc];
        include.extend(touches.iter().map(|asset| self.share_mint(*asset)));
        listed_groups(&self.v.ctx.svm, &m.authority(), &self.mints(), named_token, named_debt, &include)
    }

    /// The vaults a valuation of the margin reads: those it holds shares of and those the call names.
    pub fn valued(&self, m: &Margin, touches: &[Asset]) -> Vec<Asset> {
        let held = self.held(m);
        Asset::ALL.into_iter().filter(|asset| held.contains(asset) || touches.contains(asset)).collect()
    }

    /// `margin_execute` of `call` (a vault instruction built for the margin as its user): the margin turned into a
    /// non-signer (the core signs for it), its listed groups and the oracle with every account the valuation reads.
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

    /// What a transaction around a margin's vault call carries first: a 1.4M compute budget, the margin's share account
    /// for the vault (created if missing) and, for the SOL vault, the vault authority's wrapped-SOL account the swap
    /// runs through (the vault opens and closes it, at the user's cost: a margin cannot pay, so the wallet does).
    pub fn prelude(&self, m: &Margin, asset: Asset) -> Vec<Instruction> {
        let u = m.authority();
        let mut ixs = vec![compute_budget(), ix_create_vault(&u, &m.margin, &self.share_mint(asset), &TOKEN)];
        if asset == Asset::Sol {
            let vault = self.v.vault(asset);
            ixs.push(ix_create_vault(&u, &vault.authority, &NATIVE_MINT, &TOKEN));
            // The SOL vault deposits its SOL into Phoenix after Phoenix reserves room for it in the trader account,
            // at the depositor's cost: anyone may pay that (the trader's wallet need not sign), and a margin cannot.
            ixs.push(phoenix_rise_ix::native_sol::create_realloc_trader_ix(u, vault.authority, vault.trader).into());
        }
        ixs
    }

    pub fn run(&mut self, m: &Margin, asset: Asset, call: &Instruction) -> TransactionResult {
        let mut ixs = self.prelude(m, asset);
        ixs.push(self.ix_execute(m, asset, call));
        let user = m.user.insecure_clone();
        let locked = locked_accounts(&user.pubkey(), &ixs);
        assert!(locked <= ACCOUNT_LOCK_LIMIT, "{locked} accounts: over Solana's lock limit");
        self.send_v0(&user, &ixs)
    }

    /// A deposit of `usdc` of the margin's USDC into `asset`'s vault, with the route a wallet would send.
    pub fn deposit_call(&mut self, m: &Margin, asset: Asset, usdc: u64, min_shares: u64) -> Instruction {
        self.v.deposit_ix(asset, m.margin, usdc, min_shares)
    }

    pub fn deposit(&mut self, m: &Margin, asset: Asset, usdc: u64) -> TransactionResult {
        let call = self.deposit_call(m, asset, usdc, 0);
        self.run(m, asset, &call)
    }

    /// A withdrawal of `shares` for USDC, with the route a wallet would send.
    pub fn withdraw_call(&mut self, m: &Margin, asset: Asset, shares: u64, min_usdc: u64) -> Instruction {
        self.v.withdraw_ix(asset, m.margin, shares, min_usdc)
    }

    pub fn withdraw(&mut self, m: &Margin, asset: Asset, shares: u64) -> TransactionResult {
        let call = self.withdraw_call(m, asset, shares, 0);
        self.run(m, asset, &call)
    }

    // ------------------------------------------------------------ the core's own calls

    /// The remaining accounts of a borrow or a collateral withdrawal: the margin's groups (less the named ones), then
    /// the oracle with every vault it holds shares of.
    fn health_rest(&self, m: &Margin, named_token: &Pubkey, named_debt: Option<&Pubkey>) -> (Vec<AccountMeta>, u8) {
        let (groups, tokens) = self.listed(m, &[], Some(named_token), named_debt);
        (with_oracles(groups, &self.oracle_keys(&self.held(m))), tokens)
    }

    pub fn borrow(&mut self, m: &Margin, amount: u64) -> TransactionResult {
        let (rest, tokens) = self.health_rest(m, &self.usdc, Some(&self.usdc));
        let ix = ix_user_borrow_listed(&m.authority(), &m.margin, &self.usdc, amount, u128::MAX, &rest, tokens);
        let user = m.user.insecure_clone();
        self.send_v0(&user, &[compute_budget(), ix])
    }

    pub fn withdraw_usdc(&mut self, m: &Margin, amount: u64) -> TransactionResult {
        let (rest, tokens) = self.health_rest(m, &self.usdc, None);
        let ix =
            ix_user_withdraw_collateral_listed(&m.authority(), &m.margin, &self.usdc, &TOKEN, amount, 0, &rest, tokens);
        let user = m.user.insecure_clone();
        self.send_v0(&user, &[compute_budget(), ix])
    }

    /// The margin's share tokens out to its owner's wallet: allowed only while the margin stays healthy.
    pub fn withdraw_shares(&mut self, m: &Margin, asset: Asset, shares: u64) -> TransactionResult {
        let mint = self.share_mint(asset);
        let (rest, tokens) = self.health_rest(m, &mint, None);
        let u = m.authority();
        let ix = ix_user_withdraw_collateral_listed(&u, &m.margin, &mint, &TOKEN, shares, 0, &rest, tokens);
        let user = m.user.insecure_clone();
        self.send_v0(&user, &[compute_budget(), ix_create_vault(&u, &u, &mint, &TOKEN), ix])
    }

    /// A close-out of the margin by `liquidator`: it repays the USDC debt and takes the margin's tokens.
    pub fn liquidate(&mut self, liquidator: &Keypair, m: &Margin) -> TransactionResult {
        let oracles = self.oracle_keys(&self.held(m));
        let ixs = close_out_ixs(&self.v.ctx.svm, &liquidator.pubkey(), &m.authority(), &self.mints(), &oracles);
        self.send_v0(liquidator, &ixs)
    }

    pub fn set_lines(&mut self, health_bps: u16, borrow_bps: u16) {
        let a = self.admin.pubkey();
        let admin = self.admin.insecure_clone();
        self.send(&admin, &[ix_admin_set_borrow_line(&a, borrow_bps)]).unwrap();
        self.send(&admin, &[ix_admin_set_health_line(&a, health_bps)]).unwrap();
    }

    // ------------------------------------------------------------ the oracle's view

    /// The oracle's answer for `shares` of `asset`'s vault, as every valuation reads it.
    pub fn share_value(&mut self, asset: Asset, shares: u64) -> TransactionResult {
        let keys = self.vault_keys(asset);
        self.share_value_with(asset, shares, &keys)
    }

    /// The oracle's answer for `shares` of `asset`'s vault, reading `keys` (after the price book).
    pub fn share_value_with(&mut self, asset: Asset, shares: u64, keys: &[Pubkey]) -> TransactionResult {
        let mut accounts = vanna_oracle::accounts::GetPrice {}.to_account_metas(None);
        accounts.extend(oracle_segment(keys).into_iter().skip(1));
        let query = PriceQuery::token(self.share_mint(asset), shares, false);
        let ix = Instruction {
            program_id: ORACLE,
            accounts,
            data: vanna_oracle::instruction::GetPrice { queries: vec![query] }.data(),
        };
        let (tx, _) = v0_transaction(&mut self.v.ctx.svm, &self.admin.insecure_clone(), &[compute_budget(), ix]);
        self.v.ctx.svm.simulate_transaction(tx).map(|sim| sim.meta).map_err(|failed| failed)
    }

    /// `shares` of `asset`'s vault in dollars, at the oracle's price, and the checks it passed.
    pub fn share_usd(&mut self, asset: Asset, shares: u64) -> (f64, u8) {
        let meta = self.share_value(asset, shares).unwrap_or_else(|e| panic!("oracle: {:#?}", e.meta.logs));
        let mut data = meta.return_data.data;
        data.resize(4 + 33, 0);
        let results = Vec::<PriceResult>::try_from_slice(&data).unwrap();
        (results[0].value as f64 / 1e9, results[0].checks)
    }

    /// The margin's USDC debt, in the reserve's debt shares (0 with none).
    pub fn debt_shares(&self, m: &Margin) -> u128 {
        let reserve = reserve_pda(&self.usdc).0;
        match self.v.ctx.svm.get_account(&debt_position_pda(&m.margin, &reserve).0) {
            Some(account) if !account.data.is_empty() => {
                fetch_debt_position(&self.v.ctx.svm, &m.margin, &self.usdc).borrow_shares
            }
            _ => 0,
        }
    }
}

pub fn token_balance_or_zero(svm: &litesvm::LiteSVM, key: &Pubkey) -> u64 {
    svm.get_account(key)
        .filter(|a| a.data.len() >= 72)
        .map_or(0, |a| u64::from_le_bytes(a.data[64..72].try_into().unwrap()))
}

/// The oracle's empty price book (`tests/common` keeps its own copy private).
fn write_empty_price_book(svm: &mut litesvm::LiteSVM) {
    use anchor_lang::Discriminator;
    let (key, bump) = Pubkey::find_program_address(&[vanna_oracle::PRICE_BOOK_SEED], &ORACLE);
    let mut data = vec![0u8; 8 + std::mem::size_of::<vanna_oracle::PriceBook>()];
    data[..8].copy_from_slice(vanna_oracle::PriceBook::DISCRIMINATOR);
    data[8] = bump;
    let lamports = svm.minimum_balance_for_rent_exemption(data.len());
    svm.set_account(key, SvmAccount { lamports, data, owner: ORACLE, executable: false, rent_epoch: 0 }).unwrap();
}
