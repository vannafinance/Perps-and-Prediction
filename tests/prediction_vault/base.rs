//! Shared fixture for every integration suite.
//!
//! Everything the pool calls runs as real bytecode over mainnet state:
//!
//! - World's prediCt and three live markets with all their holders (`tests/fixtures/prediction/world`).
//!
//! Not real: CASH balances are written into token accounts (only Bridge mints CASH).
//!
//! Time only moves through [`Env::warp`]. Every accounting helper derives its value from raw chain state the way an
//! off-chain consumer would.

#![allow(dead_code, unused_imports, clippy::result_large_err)]

use std::str::FromStr;

use anchor_lang::prelude::{Clock, Pubkey};
use anchor_lang::solana_program::instruction::{AccountMeta, Instruction};
use anchor_lang::{InstructionData, ToAccountMetas};
use base64::Engine as _;
use litesvm::types::{FailedTransactionMetadata, TransactionResult};
use litesvm::LiteSVM;
use solana_account::Account;
use solana_keypair::Keypair;
use solana_message::{v0, AddressLookupTableAccount, VersionedMessage};
use solana_signer::Signer as _;
use solana_transaction::versioned::VersionedTransaction;
use spl_associated_token_account_interface::address::get_associated_token_address_with_program_id;
use spl_associated_token_account_interface::instruction::create_associated_token_account_idempotent;
use spl_token_2022_interface::instruction as token_ix;

use outcome_yield_pool::interface::predict::{MERGE_DISCRIMINATOR, SPLIT_DISCRIMINATOR};
use outcome_yield_pool::libraries::shares_math::{VIRTUAL_ASSETS, VIRTUAL_SHARES};
use outcome_yield_pool::state::*;

pub use outcome_yield_pool::state::Pool as PoolState;

pub const TOKEN_2022: Pubkey = spl_token_2022_interface::ID;
pub const ATA_PROGRAM: Pubkey = spl_associated_token_account_interface::program::ID;
pub const SYSTEM_PROGRAM: Pubkey = anchor_lang::solana_program::system_program::ID;
const COMPUTE_BUDGET: Pubkey = anchor_lang::prelude::pubkey!("ComputeBudget111111111111111111111111111111");
const LOOKUP_TABLE_PROGRAM: Pubkey = anchor_lang::prelude::pubkey!("AddressLookupTab1e1111111111111111111111111");

pub const CASH_DECIMALS: u8 = 6;
/// One whole CASH or outcome token.
pub const ONE: u64 = 1_000_000;

pub const V_SHARES: u64 = VIRTUAL_SHARES as u64;
pub const V_ASSETS: u64 = VIRTUAL_ASSETS as u64;

/// Anchor custom error code of a pool error.
pub fn pool_err(e: PoolError) -> u32 {
    anchor_lang::error::ERROR_CODE_OFFSET + e as u32
}

/* FIXTURE TYPES */

/// One of the three live World markets in the snapshot.
#[derive(Clone, Copy, Debug)]
pub struct Market {
    pub title: &'static str,
    pub market: Pubkey,
    pub yes_mint: Pubkey,
    pub no_mint: Pubkey,
    pub cash_vault: Pubkey,
}

/// A deployed pool plus everything needed to drive it. The program only stores the pool; this bundles the rest.
#[derive(Clone, Copy, Debug)]
pub struct Pool {
    pub pool: Pubkey,
    pub market: Market,
    pub yes_share_mint: Pubkey,
    pub no_share_mint: Pubkey,
    pub pool_cash: Pubkey,
    pub pool_yes: Pubkey,
    pub pool_no: Pubkey,
}

impl Pool {
    pub fn outcome_mint(&self, is_yes: bool) -> Pubkey {
        if is_yes {
            self.market.yes_mint
        } else {
            self.market.no_mint
        }
    }

    pub fn share_mint(&self, is_yes: bool) -> Pubkey {
        if is_yes {
            self.yes_share_mint
        } else {
            self.no_share_mint
        }
    }

    pub fn pool_outcome(&self, is_yes: bool) -> Pubkey {
        if is_yes {
            self.pool_yes
        } else {
            self.pool_no
        }
    }

    /// Every token account the pool owns.
    pub fn token_accounts(&self) -> [Pubkey; 3] {
        [self.pool_cash, self.pool_yes, self.pool_no]
    }
}

/// A Token-2022 account (CASH, outcome tokens, pool shares).
pub fn ata(owner: &Pubkey, mint: &Pubkey) -> Pubkey {
    get_associated_token_address_with_program_id(owner, mint, &TOKEN_2022)
}

/// The snapshot, as loaded into a chain.
pub struct World {
    /// The three allowlisted live markets.
    pub markets: Vec<Market>,
    /// Every real holder's YES/NO token account per live market, as of the snapshot.
    pub holders: Vec<Vec<Pubkey>>,
    /// Markets World had already resolved, but not yet closed, at snapshot time, with their outcome.
    pub resolved: Vec<(Market, u16)>,
}

pub struct Env {
    pub svm: LiteSVM,
    /// Pool config admin, upgrade authority and fee payer.
    pub admin: Keypair,
    /// Runs the merges, as an off-chain bot would. Merging is permissionless: the program knows nothing of it.
    pub keeper: Keypair,
    pub pool: Pool,
    pub world: World,
    /// The live markets, in the order `create_market` hands them out.
    pub markets: Vec<Market>,
    next_market: usize,
    lookup_table: Pubkey,
}

/// The vault as `cargo build-sbf` last built it.
fn vault_program() -> &'static [u8] {
    include_bytes!(concat!(env!("CARGO_TARGET_TMPDIR"), "/../deploy/outcome_yield_pool.so"))
}

fn fixture_path(name: &str) -> String {
    format!("{}/fixtures/prediction/{name}", env!("CARGO_MANIFEST_DIR"))
}

/// A mainnet program snapshot, stored gzipped like the workspace's other program fixtures.
fn add_gz_program(svm: &mut LiteSVM, id: Pubkey, name: &str) {
    use std::io::Read as _;
    let path = fixture_path(name);
    let file = std::fs::File::open(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut elf = Vec::new();
    flate2::read::GzDecoder::new(file).read_to_end(&mut elf).unwrap();
    svm.add_program(id, &elf).unwrap();
}

fn read_json(name: &str) -> serde_json::Value {
    let path = fixture_path(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{path}: {e}. The prediction vault's fixtures live in tests/fixtures/prediction."));
    serde_json::from_str(&text).unwrap()
}

fn key(v: &serde_json::Value) -> Pubkey {
    Pubkey::from_str(v.as_str().unwrap()).unwrap()
}

/// Loads every snapshotted mainnet account in `dir` exactly as it was on mainnet.
fn load_accounts(svm: &mut LiteSVM, dir: &str) {
    for entry in std::fs::read_dir(fixture_path(dir)).unwrap_or_else(|_| panic!("fixtures/{dir} missing")) {
        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(entry.unwrap().path()).unwrap()).unwrap();
        let data = base64::engine::general_purpose::STANDARD.decode(doc["data"].as_str().unwrap()).unwrap();
        let account = Account {
            lamports: doc["lamports"].as_u64().unwrap(),
            data,
            owner: key(&doc["owner"]),
            executable: doc["executable"].as_bool().unwrap(),
            rent_epoch: u64::MAX,
        };
        svm.set_account(key(&doc["pubkey"]), account).unwrap();
    }
}

fn parse_market(m: &serde_json::Value) -> Market {
    Market {
        title: Box::leak(m["title"].as_str().unwrap().to_owned().into_boxed_str()),
        market: key(&m["market"]),
        yes_mint: key(&m["yesMint"]),
        no_mint: key(&m["noMint"]),
        cash_vault: key(&m["cashVault"]),
    }
}

fn load_world(svm: &mut LiteSVM) -> World {
    add_gz_program(svm, PREDICT_PROGRAM_ID, "world/predict.so.gz");
    load_accounts(svm, "world/accounts");
    let snapshot = read_json("world/markets.json");
    let live = snapshot["markets"].as_array().unwrap();
    World {
        markets: live.iter().map(parse_market).collect(),
        holders: live.iter().map(|m| m["holders"].as_array().unwrap().iter().map(key).collect()).collect(),
        resolved: snapshot["resolved"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| (parse_market(m), m["outcome"].as_u64().unwrap() as u16))
            .collect(),
    }
}

/// The World snapshot's clock: prediCt accepts one up to a day past its snapshot.
fn snapshot_clock() -> (u64, i64) {
    let world = read_json("world/markets.json");
    (world["slot"].as_u64().unwrap(), world["unixTimestamp"].as_i64().unwrap())
}

fn funded(svm: &mut LiteSVM) -> Keypair {
    let kp = Keypair::new();
    svm.airdrop(&kp.pubkey(), 1_000_000_000_000).unwrap();
    kp
}

fn compute_limit_ix() -> Instruction {
    let mut data = vec![2u8];
    data.extend_from_slice(&1_400_000u32.to_le_bytes());
    Instruction { program_id: COMPUTE_BUDGET, accounts: vec![], data }
}

/// The upgradeable loader's ProgramData account for `program`.
pub fn program_data_pda(program: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[program.as_ref()], &anchor_lang::solana_program::bpf_loader_upgradeable::ID).0
}

/// LiteSVM deploys with no upgrade authority. Sets one, as a real deployment would have.
fn set_upgrade_authority(svm: &mut LiteSVM, program: &Pubkey, authority: &Pubkey) {
    // bincode `ProgramData { slot: u64, upgrade_authority_address: Option<Pubkey> }` after a u32 variant tag.
    let address = program_data_pda(program);
    let mut account = svm.get_account(&address).expect("program data missing");
    account.data[12] = 1;
    account.data[13..45].copy_from_slice(authority.as_ref());
    svm.set_account(address, account).unwrap();
}

/// An address lookup table holding `addresses`, active since slot 0.
fn lookup_table_account(addresses: &[Pubkey]) -> Account {
    let mut data = vec![0u8; 56];
    data[..4].copy_from_slice(&1u32.to_le_bytes()); // ProgramState::LookupTable
    data[4..12].copy_from_slice(&u64::MAX.to_le_bytes()); // deactivation_slot: never
    for a in addresses {
        data.extend_from_slice(a.as_ref());
    }
    Account { lamports: 1_000_000_000, data, owner: LOOKUP_TABLE_PROGRAM, executable: false, rent_epoch: u64::MAX }
}

impl Env {
    /// A fresh chain with the pool config and one default market and pool.
    pub fn new() -> Self {
        let mut env = Self::bare();
        env.initialize_config();
        let market = env.create_market();
        env.allow_market(&market).unwrap();
        env.pool = env.create_pool(&market).unwrap();
        env
    }

    /// Every program and World's markets; no pool config, allowlist or pools.
    pub fn bare() -> Self {
        let mut svm = LiteSVM::new();
        svm.add_program(outcome_yield_pool::ID, vault_program()).unwrap();
        let world = load_world(&mut svm);
        let (slot, time) = snapshot_clock();
        let mut clock: Clock = svm.get_sysvar();
        clock.slot = slot;
        clock.unix_timestamp = time;
        svm.set_sysvar(&clock);

        let markets = world.markets.clone();
        let admin = funded(&mut svm);
        let keeper = funded(&mut svm);
        set_upgrade_authority(&mut svm, &outcome_yield_pool::ID, &admin.pubkey());

        let blank = Market {
            title: "",
            market: Pubkey::default(),
            yes_mint: Pubkey::default(),
            no_mint: Pubkey::default(),
            cash_vault: Pubkey::default(),
        };
        let placeholder = Pool {
            pool: Pubkey::default(),
            market: blank,
            yes_share_mint: Pubkey::default(),
            no_share_mint: Pubkey::default(),
            pool_cash: Pubkey::default(),
            pool_yes: Pubkey::default(),
            pool_no: Pubkey::default(),
        };

        Env {
            svm,
            admin,
            keeper,
            pool: placeholder,
            world,
            markets,
            next_market: 0,
            lookup_table: Pubkey::new_unique(),
        }
    }

    pub fn user(&mut self) -> Keypair {
        funded(&mut self.svm)
    }

    pub fn now(&self) -> i64 {
        self.svm.get_sysvar::<Clock>().unix_timestamp
    }

    /// Moves the clock forward.
    pub fn warp(&mut self, seconds: i64) {
        let mut clock: Clock = self.svm.get_sysvar();
        clock.unix_timestamp += seconds;
        clock.slot += (seconds as u64).saturating_mul(5) / 2 + 1;
        self.svm.set_sysvar(&clock);
    }

    /* TRANSACTIONS */

    /// Sends a v0 transaction whose non-signer accounts all come from a lookup table, as a client would for
    /// instructions that name many accounts.
    pub fn send(&mut self, payer: &Keypair, ixs: &[Instruction], extra_signers: &[&Keypair]) -> TransactionResult {
        let mut signers: Vec<&Keypair> = vec![payer];
        for s in extra_signers {
            if !signers.iter().any(|x| x.pubkey() == s.pubkey()) {
                signers.push(s);
            }
        }
        let signer_keys: Vec<Pubkey> = signers.iter().map(|s| s.pubkey()).collect();
        let tx = |msg| VersionedTransaction::try_new(VersionedMessage::V0(msg), &signers).unwrap();
        let msg = self.compile(&payer.pubkey(), ixs, &signer_keys);
        self.svm.send_transaction(tx(msg))
    }

    fn compile(&mut self, payer: &Pubkey, ixs: &[Instruction], signers: &[Pubkey]) -> v0::Message {
        self.svm.expire_blockhash();
        let mut all = vec![compute_limit_ix()];
        all.extend_from_slice(ixs);
        let mut addresses: Vec<Pubkey> = Vec::new();
        for ix in &all {
            for k in ix.accounts.iter().map(|m| m.pubkey).chain([ix.program_id]) {
                if !signers.contains(&k) && k != *payer && !addresses.contains(&k) {
                    addresses.push(k);
                }
            }
        }
        self.svm.set_account(self.lookup_table, lookup_table_account(&addresses)).unwrap();
        let table = AddressLookupTableAccount { key: self.lookup_table, addresses };
        v0::Message::try_compile(payer, &all, &[table], self.svm.latest_blockhash()).expect("compile")
    }

    /// Sends as `signer`, who also pays.
    pub fn send_as(&mut self, signer: &Keypair, ixs: &[Instruction]) -> TransactionResult {
        self.send(signer, ixs, &[])
    }

    /* RAW STATE */

    pub fn balance(&self, token_account: &Pubkey) -> u64 {
        match self.svm.get_account(token_account) {
            Some(a) if a.data.len() >= 72 => u64::from_le_bytes(a.data[64..72].try_into().unwrap()),
            _ => 0,
        }
    }

    pub fn supply(&self, mint: &Pubkey) -> u64 {
        let a = self.svm.get_account(mint).expect("mint missing");
        u64::from_le_bytes(a.data[36..44].try_into().unwrap())
    }

    pub fn account_exists(&self, key: &Pubkey) -> bool {
        self.svm.get_account(key).is_some_and(|a| a.lamports > 0)
    }

    pub fn pool_state(&self, pool: &Pool) -> PoolState {
        let a = self.svm.get_account(&pool.pool).expect("pool missing");
        anchor_lang::AccountDeserialize::try_deserialize(&mut a.data.as_slice()).unwrap()
    }

    /* DERIVED ACCOUNTING */

    /// Outcome tokens of one side the pool holds but has not merged.
    pub fn dangling(&self, pool: &Pool, is_yes: bool) -> u64 {
        self.balance(&pool.pool_outcome(is_yes))
    }

    /// The pool's invested balance: the CASH its merges hold.
    pub fn invested(&self, pool: &Pool) -> u64 {
        self.balance(&pool.pool_cash)
    }

    pub fn total_assets(&self, pool: &Pool, is_yes: bool) -> u64 {
        self.dangling(pool, is_yes) + self.invested(pool)
    }

    pub fn total_shares(&self, pool: &Pool, is_yes: bool) -> u64 {
        self.supply(&pool.share_mint(is_yes))
    }

    pub fn shares_of(&self, pool: &Pool, owner: &Pubkey, is_yes: bool) -> u64 {
        self.balance(&ata(owner, &pool.share_mint(is_yes)))
    }

    pub fn outcome_of(&self, pool: &Pool, owner: &Pubkey, is_yes: bool) -> u64 {
        self.balance(&ata(owner, &pool.outcome_mint(is_yes)))
    }

    pub fn cash_of(&self, owner: &Pubkey) -> u64 {
        self.balance(&ata(owner, &CASH_MINT))
    }

    /// Shares a deposit of `assets` would mint right now.
    pub fn preview_deposit(&self, pool: &Pool, is_yes: bool, assets: u64) -> u64 {
        let total = self.total_assets(pool, is_yes) as u128;
        let supply = self.total_shares(pool, is_yes) as u128;
        (assets as u128 * (supply + VIRTUAL_SHARES) / (total + VIRTUAL_ASSETS)) as u64
    }

    /// Outcome tokens redeeming `shares` would pay right now.
    pub fn preview_redeem(&self, pool: &Pool, is_yes: bool, shares: u64) -> u64 {
        let total = self.total_assets(pool, is_yes) as u128;
        let supply = self.total_shares(pool, is_yes) as u128;
        (shares as u128 * (total + VIRTUAL_ASSETS) / (supply + VIRTUAL_SHARES)) as u64
    }

    /// CASH a redemption of `shares` must split: the part dangling tokens do not cover.
    pub fn redemption_shortfall(&self, pool: &Pool, is_yes: bool, shares: u64) -> u64 {
        self.preview_redeem(pool, is_yes, shares).saturating_sub(self.dangling(pool, is_yes))
    }

    /* TOKEN HELPERS */

    pub fn create_ata_ix(&self, owner: &Pubkey, mint: &Pubkey) -> Instruction {
        create_associated_token_account_idempotent(&self.admin.pubkey(), owner, mint, &TOKEN_2022)
    }

    pub fn ensure_ata(&mut self, owner: &Pubkey, mint: &Pubkey) -> Pubkey {
        let ix = self.create_ata_ix(owner, mint);
        let admin = self.admin.insecure_clone();
        self.send(&admin, &[ix], &[]).unwrap();
        ata(owner, mint)
    }

    /// Adds `amount` to a token account and to its mint's supply, as a mint by the issuer would.
    pub fn credit(&mut self, token_account: &Pubkey, mint: &Pubkey, amount: u64) {
        let add = |svm: &mut LiteSVM, address: &Pubkey, offset: usize| {
            let mut a = svm.get_account(address).unwrap();
            let v = u64::from_le_bytes(a.data[offset..offset + 8].try_into().unwrap()) + amount;
            a.data[offset..offset + 8].copy_from_slice(&v.to_le_bytes());
            svm.set_account(*address, a).unwrap();
        };
        add(&mut self.svm, token_account, 64);
        add(&mut self.svm, mint, 36);
    }

    /// Gives `owner` `amount` CASH in their real Token-2022 CASH account. Only Bridge can mint CASH.
    pub fn mint_cash(&mut self, owner: &Pubkey, amount: u64) -> Pubkey {
        let account = self.ensure_ata(owner, &CASH_MINT);
        self.credit(&account, &CASH_MINT, amount);
        account
    }

    pub fn transfer(&mut self, owner: &Keypair, mint: &Pubkey, to_owner: &Pubkey, amount: u64) -> TransactionResult {
        let to = self.ensure_ata(to_owner, mint);
        let ix = token_ix::transfer_checked(
            &TOKEN_2022,
            &ata(&owner.pubkey(), mint),
            mint,
            &to,
            &owner.pubkey(),
            &[],
            amount,
            self.decimals(mint),
        )
        .unwrap();
        self.send_as(owner, &[ix])
    }

    pub fn approve(&mut self, owner: &Keypair, mint: &Pubkey, delegate: &Pubkey, amount: u64) -> TransactionResult {
        let ix = token_ix::approve(&TOKEN_2022, &ata(&owner.pubkey(), mint), delegate, &owner.pubkey(), &[], amount)
            .unwrap();
        self.send_as(owner, &[ix])
    }

    pub fn decimals(&self, mint: &Pubkey) -> u8 {
        self.svm.get_account(mint).unwrap().data[44]
    }

    /* WORLD (live prediCt) */

    /// The next of the three live World markets. Only World's operator can create markets, so tests draw from the
    /// snapshot instead.
    pub fn create_market(&mut self) -> Market {
        let market = *self.markets.get(self.next_market).expect("the snapshot holds only three live markets");
        self.next_market += 1;
        market
    }

    /// Mints `amount` CASH to `user` and splits it at prediCt, leaving the user `amount` YES and `amount` NO.
    pub fn mint_outcome_tokens(&mut self, user: &Keypair, market: &Market, amount: u64) {
        let owner = user.pubkey();
        let cash = self.mint_cash(&owner, amount);
        let yes = self.ensure_ata(&owner, &market.yes_mint);
        let no = self.ensure_ata(&owner, &market.no_mint);
        let ix = Self::set_ix(true, &owner, market, cash, yes, no, amount);
        self.send_as(user, &[ix]).unwrap();
    }

    pub fn set_ix(
        split: bool,
        authority: &Pubkey,
        market: &Market,
        cash: Pubkey,
        yes: Pubkey,
        no: Pubkey,
        amount: u64,
    ) -> Instruction {
        let accounts = vec![
            AccountMeta::new(*authority, true),
            AccountMeta::new(market.market, false),
            AccountMeta::new_readonly(CASH_MINT, false),
            AccountMeta::new(market.yes_mint, false),
            AccountMeta::new(market.no_mint, false),
            AccountMeta::new(cash, false),
            AccountMeta::new(market.cash_vault, false),
            AccountMeta::new(yes, false),
            AccountMeta::new(no, false),
            AccountMeta::new_readonly(TOKEN_2022, false),
            AccountMeta::new_readonly(TOKEN_2022, false),
        ];
        let discriminator = if split { SPLIT_DISCRIMINATOR } else { MERGE_DISCRIMINATOR };
        predict_ix(discriminator, accounts, &amount.to_le_bytes())
    }

    /// (mint, owner) of a token account.
    pub fn token_account_info(&self, token_account: &Pubkey) -> (Pubkey, Pubkey) {
        let data = self.svm.get_account(token_account).expect("token account missing").data;
        (
            Pubkey::new_from_array(data[..32].try_into().unwrap()),
            Pubkey::new_from_array(data[32..64].try_into().unwrap()),
        )
    }

    /* POOL PROGRAM: ADMIN */

    pub fn config_pda() -> Pubkey {
        Pubkey::find_program_address(&[CONFIG_SEED], &outcome_yield_pool::ID).0
    }

    pub fn allowed_market_pda(market: &Pubkey) -> Pubkey {
        Pubkey::find_program_address(&[ALLOWED_MARKET_SEED, market.as_ref()], &outcome_yield_pool::ID).0
    }

    pub fn pool_pda(market: &Pubkey) -> Pubkey {
        Pubkey::find_program_address(&[POOL_SEED, market.as_ref()], &outcome_yield_pool::ID).0
    }

    pub fn initialize_config_ix(admin: &Pubkey) -> Instruction {
        pool_ix(
            outcome_yield_pool::accounts::InitializeConfig {
                admin: *admin,
                config: Self::config_pda(),
                program: outcome_yield_pool::ID,
                program_data: program_data_pda(&outcome_yield_pool::ID),
                system_program: SYSTEM_PROGRAM,
            },
            outcome_yield_pool::instruction::InitializeConfig {},
        )
    }

    pub fn initialize_config(&mut self) {
        let admin = self.admin.insecure_clone();
        let ix = Self::initialize_config_ix(&admin.pubkey());
        self.send_as(&admin, &[ix]).unwrap();
    }

    pub fn allow_market_as(&mut self, admin: &Keypair, market: &Pubkey) -> TransactionResult {
        let ix = pool_ix(
            outcome_yield_pool::accounts::AllowMarket {
                admin: admin.pubkey(),
                config: Self::config_pda(),
                market: *market,
                allowed_market: Self::allowed_market_pda(market),
                system_program: SYSTEM_PROGRAM,
            },
            outcome_yield_pool::instruction::AllowMarket {},
        );
        self.send_as(admin, &[ix])
    }

    pub fn allow_market(&mut self, market: &Market) -> TransactionResult {
        let admin = self.admin.insecure_clone();
        self.allow_market_as(&admin, &market.market)
    }

    pub fn disallow_market_as(&mut self, admin: &Keypair, market: &Pubkey) -> TransactionResult {
        let ix = pool_ix(
            outcome_yield_pool::accounts::DisallowMarket {
                admin: admin.pubkey(),
                config: Self::config_pda(),
                allowed_market: Self::allowed_market_pda(market),
            },
            outcome_yield_pool::instruction::DisallowMarket {},
        );
        self.send_as(admin, &[ix])
    }

    /// The first step of an admin handover: `admin` proposes `new_admin`.
    pub fn set_admin_as(&mut self, admin: &Keypair, new_admin: &Pubkey) -> TransactionResult {
        let ix = pool_ix(
            outcome_yield_pool::accounts::AdminOnly { admin: admin.pubkey(), config: Self::config_pda() },
            outcome_yield_pool::instruction::SetAdmin { new_admin: *new_admin },
        );
        self.send_as(admin, &[ix])
    }

    /// The second step: `new_admin` accepts the proposal.
    pub fn accept_admin_as(&mut self, new_admin: &Keypair) -> TransactionResult {
        let ix = pool_ix(
            outcome_yield_pool::accounts::AcceptAdmin { new_admin: new_admin.pubkey(), config: Self::config_pda() },
            outcome_yield_pool::instruction::AcceptAdmin {},
        );
        self.send_as(new_admin, &[ix])
    }

    /* POOL PROGRAM: POOLS */

    pub fn create_pool_ix(&self, payer: &Pubkey, market: &Market) -> (Instruction, Pool) {
        let pool = Self::pool_pda(&market.market);
        let yes_share_mint = Pubkey::find_program_address(&[YES_SHARES_SEED, pool.as_ref()], &outcome_yield_pool::ID).0;
        let no_share_mint = Pubkey::find_program_address(&[NO_SHARES_SEED, pool.as_ref()], &outcome_yield_pool::ID).0;
        let p = Pool {
            pool,
            market: *market,
            yes_share_mint,
            no_share_mint,
            pool_cash: ata(&pool, &CASH_MINT),
            pool_yes: ata(&pool, &market.yes_mint),
            pool_no: ata(&pool, &market.no_mint),
        };
        let ix = pool_ix(
            outcome_yield_pool::accounts::CreatePool {
                payer: *payer,
                allowed_market: Self::allowed_market_pda(&market.market),
                market: market.market,
                collateral_mint: CASH_MINT,
                yes_mint: market.yes_mint,
                no_mint: market.no_mint,
                pool,
                yes_share_mint,
                no_share_mint,
                pool_cash: p.pool_cash,
                pool_yes: p.pool_yes,
                pool_no: p.pool_no,
                token_program: TOKEN_2022,
                associated_token_program: ATA_PROGRAM,
                system_program: SYSTEM_PROGRAM,
            },
            outcome_yield_pool::instruction::CreatePool {},
        );
        (ix, p)
    }

    pub fn create_pool(&mut self, market: &Market) -> Result<Pool, FailedTransactionMetadata> {
        let payer = self.user();
        let (ix, pool) = self.create_pool_ix(&payer.pubkey(), market);
        self.send_as(&payer, &[ix])?;
        Ok(pool)
    }

    /// Creates a fresh allowed market and a pool for it.
    pub fn create_market_and_pool(&mut self) -> Pool {
        let market = self.create_market();
        self.allow_market(&market).unwrap();
        self.create_pool(&market).unwrap()
    }

    fn predict_metas(pool: &Pool) -> outcome_yield_pool::accounts::PredictAccounts {
        outcome_yield_pool::accounts::PredictAccounts {
            market: pool.market.market,
            collateral_mint: CASH_MINT,
            yes_mint: pool.market.yes_mint,
            no_mint: pool.market.no_mint,
            market_cash_vault: pool.market.cash_vault,
            pool_cash: pool.pool_cash,
            pool_yes: pool.pool_yes,
            pool_no: pool.pool_no,
            predict_program: PREDICT_PROGRAM_ID,
        }
    }

    pub fn deposit_ix(&self, pool: &Pool, depositor: &Pubkey, is_yes: bool, amount: u64, to: &Pubkey) -> Instruction {
        pool_ix(
            outcome_yield_pool::accounts::DepositOutcome {
                depositor: *depositor,
                pool: pool.pool,
                outcome_mint: pool.outcome_mint(is_yes),
                depositor_outcome: ata(depositor, &pool.outcome_mint(is_yes)),
                pool_outcome: pool.pool_outcome(is_yes),
                share_mint: pool.share_mint(is_yes),
                recipient_shares: ata(to, &pool.share_mint(is_yes)),
                pool_cash: pool.pool_cash,
                token_program: TOKEN_2022,
            },
            outcome_yield_pool::instruction::Deposit { is_yes, amount },
        )
    }

    /// Complete sets a merge would match right now.
    pub fn complete_sets(&self, pool: &Pool) -> u64 {
        self.dangling(pool, true).min(self.dangling(pool, false))
    }

    /// `merge` of every complete set the pool holds.
    pub fn merge_ix(&self, pool: &Pool, caller: &Pubkey) -> Instruction {
        self.merge_ix_max(pool, caller, u64::MAX)
    }

    /// `merge` of at most `max_sets` complete sets.
    pub fn merge_ix_max(&self, pool: &Pool, caller: &Pubkey, max_sets: u64) -> Instruction {
        self.merge_ix_in(pool, caller, max_sets, None)
    }

    /// `merge` passing `group` as the market's World Group (`None`: a standalone market).
    pub fn merge_ix_in(&self, pool: &Pool, caller: &Pubkey, max_sets: u64, group: Option<Pubkey>) -> Instruction {
        pool_ix(
            outcome_yield_pool::accounts::Merge {
                caller: *caller,
                pool: pool.pool,
                predict: Self::predict_metas(pool),
                group,
                token_program: TOKEN_2022,
            },
            outcome_yield_pool::instruction::Merge { max_sets },
        )
    }

    pub fn merge_as(&mut self, pool: &Pool, caller: &Keypair) -> TransactionResult {
        let ix = self.merge_ix(pool, &caller.pubkey());
        self.send_as(caller, &[ix])
    }

    /// `caller` merges at most `max_sets` complete sets.
    pub fn merge_part_as(&mut self, pool: &Pool, caller: &Keypair, max_sets: u64) -> TransactionResult {
        let ix = self.merge_ix_max(pool, &caller.pubkey(), max_sets);
        self.send_as(caller, &[ix])
    }

    /// The keeper merges, as it would in production.
    pub fn merge(&mut self, pool: &Pool) -> TransactionResult {
        let keeper = self.keeper.insecure_clone();
        self.merge_as(pool, &keeper)
    }

    pub fn redeem_ix(
        &self,
        pool: &Pool,
        authority: &Pubkey,
        owner: &Pubkey,
        is_yes: bool,
        shares: u64,
        to: &Pubkey,
    ) -> Instruction {
        pool_ix(
            outcome_yield_pool::accounts::RedeemOutcome {
                authority: *authority,
                pool: pool.pool,
                share_mint: pool.share_mint(is_yes),
                owner_shares: ata(owner, &pool.share_mint(is_yes)),
                recipient_outcome: ata(to, &pool.outcome_mint(is_yes)),
                predict: Self::predict_metas(pool),
                token_program: TOKEN_2022,
            },
            outcome_yield_pool::instruction::Redeem { is_yes, shares },
        )
    }

    /* HIGH-LEVEL FLOWS */

    /// `user` deposits `amount` already-held outcome tokens, crediting `to`. Returns the shares minted to `to`.
    pub fn try_deposit_as(
        &mut self,
        pool: &Pool,
        user: &Keypair,
        is_yes: bool,
        amount: u64,
        to: &Pubkey,
    ) -> Result<u64, FailedTransactionMetadata> {
        let before = self.shares_of(pool, to, is_yes);
        let ixs = [
            self.create_ata_ix(to, &pool.share_mint(is_yes)),
            self.deposit_ix(pool, &user.pubkey(), is_yes, amount, to),
        ];
        let admin = self.admin.insecure_clone();
        self.send(&admin, &ixs, &[user])?;
        Ok(self.shares_of(pool, to, is_yes) - before)
    }

    /// Mints `amount` of both sides to `user` and deposits one side to `user`, without merging.
    pub fn deposit_only(&mut self, pool: &Pool, user: &Keypair, is_yes: bool, amount: u64) -> u64 {
        self.mint_outcome_tokens(user, &pool.market, amount);
        self.try_deposit_as(pool, user, is_yes, amount, &user.pubkey()).unwrap()
    }

    /// A deposit as users experience it: credits the deposit, then the keeper rebalances.
    pub fn deposit(&mut self, pool: &Pool, user: &Keypair, is_yes: bool, amount: u64) -> u64 {
        let shares = self.deposit_only(pool, user, is_yes, amount);
        self.merge(pool).unwrap();
        shares
    }

    /// `authority` redeems `shares` from `owner`'s account, paying `to`.
    /// Returns the outcome tokens `to` received.
    pub fn try_redeem_as(
        &mut self,
        pool: &Pool,
        authority: &Keypair,
        owner: &Pubkey,
        is_yes: bool,
        shares: u64,
        to: &Pubkey,
    ) -> Result<u64, FailedTransactionMetadata> {
        let before = self.outcome_of(pool, to, is_yes);
        let ixs = [
            self.create_ata_ix(to, &pool.outcome_mint(is_yes)),
            self.redeem_ix(pool, &authority.pubkey(), owner, is_yes, shares, to),
        ];
        let admin = self.admin.insecure_clone();
        self.send(&admin, &ixs, &[authority])?;
        Ok(self.outcome_of(pool, to, is_yes) - before)
    }

    pub fn redeem(&mut self, pool: &Pool, user: &Keypair, is_yes: bool, shares: u64) -> u64 {
        let owner = user.pubkey();
        self.try_redeem_as(pool, user, &owner, is_yes, shares, &owner).unwrap()
    }
}

pub fn predict_ix(discriminator: [u8; 8], accounts: Vec<AccountMeta>, args: &[u8]) -> Instruction {
    Instruction { program_id: PREDICT_PROGRAM_ID, accounts, data: [&discriminator[..], args].concat() }
}

pub fn pool_ix(accounts: impl ToAccountMetas, data: impl InstructionData) -> Instruction {
    Instruction { program_id: outcome_yield_pool::ID, accounts: accounts.to_account_metas(None), data: data.data() }
}

/// Replaces one account meta, for tests that pass a wrong account on purpose.
pub fn swap_account(mut ix: Instruction, from: &Pubkey, to: &Pubkey) -> Instruction {
    for meta in ix.accounts.iter_mut() {
        if meta.pubkey == *from {
            *meta = AccountMeta { pubkey: *to, ..meta.clone() };
        }
    }
    ix
}

/// The `E` events a transaction emitted, decoded from its `Program data:` logs (Anchor's `emit!`).
pub fn events<E: anchor_lang::Event>(logs: &[String]) -> Vec<E> {
    logs.iter()
        .filter_map(|line| line.strip_prefix("Program data: "))
        .filter_map(|data| base64::engine::general_purpose::STANDARD.decode(data).ok())
        .filter(|bytes| bytes.starts_with(E::DISCRIMINATOR))
        .map(|bytes| <E as anchor_lang::AnchorDeserialize>::try_from_slice(&bytes[E::DISCRIMINATOR.len()..]).unwrap())
        .collect()
}

/// The one `E` event a transaction emitted.
#[track_caller]
pub fn event<E: anchor_lang::Event>(logs: &[String]) -> E {
    let mut found = events::<E>(logs);
    assert_eq!(found.len(), 1, "expected exactly one event");
    found.pop().unwrap()
}

/// Asserts the transaction failed with the given Anchor custom error.
#[track_caller]
pub fn assert_custom<T: std::fmt::Debug>(res: Result<T, FailedTransactionMetadata>, code: u32) {
    use solana_instruction_error::InstructionError;
    use solana_transaction_error::TransactionError;
    match res {
        Ok(v) => panic!("expected custom error {code}, transaction succeeded with {v:?}"),
        Err(e) => match e.err {
            TransactionError::InstructionError(_, InstructionError::Custom(c)) if c == code => {}
            other => panic!("expected custom error {code}, got {other:?}\nlogs: {:#?}", e.meta.logs),
        },
    }
}

#[track_caller]
pub fn assert_pool_err<T: std::fmt::Debug>(res: Result<T, FailedTransactionMetadata>, e: PoolError) {
    assert_custom(res, pool_err(e));
}

#[track_caller]
pub fn assert_fails<T: std::fmt::Debug>(res: Result<T, FailedTransactionMetadata>) {
    assert!(res.is_err(), "expected failure, transaction succeeded with {res:?}");
}
