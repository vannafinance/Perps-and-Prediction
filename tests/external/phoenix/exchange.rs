//! Phoenix and Ember from the localnet fixture (the programs and the exchange's setup transactions, replayed), and
//! the levers a test pulls on them: adding a market, moving its mark price and its maker levels, registering a trader.
//! Ported from the reference credit layer's Phoenix suite.
use anchor_lang::prelude::*;
use anchor_lang::solana_program::instruction::{AccountMeta, Instruction};
use base64::Engine;
use flate2::read::GzDecoder;
use litesvm::LiteSVM;
use serde_json::Value;
use sha2::{Digest, Sha256};
use solana_keypair::Keypair;
use solana_message::{Message, VersionedMessage};
use solana_signer::Signer as SvmSigner;
use solana_transaction::versioned::VersionedTransaction;
use std::collections::HashMap;
use std::io::Read;

pub const PHOENIX: Pubkey = pubkey!("EtrnLzgbS7nMMy5fbD42kXiUzGg8XQzJ972Xtk1cjWih");
pub const EMBER: Pubkey = pubkey!("EMBERpYNE6ehWmXymZZS2skiFmCa9V5dp14e1iduM5qy");

const LOCALNET_GZ: &[u8] = include_bytes!("../../fixtures/phoenix/localnet.json.gz");
const PHOENIX_ELF_GZ: &[u8] = include_bytes!("../../fixtures/phoenix/phoenix.so.gz");
const EMBER_ELF_GZ: &[u8] = include_bytes!("../../fixtures/phoenix/ember.so.gz");

fn gunzip(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    GzDecoder::new(bytes).read_to_end(&mut out).unwrap();
    out
}

pub struct Exchange {
    pub fixture: Value,
    oracle_updates: u64,
    signers: HashMap<Pubkey, Keypair>,
    by_seed: HashMap<String, Pubkey>,
    remap: HashMap<Pubkey, Pubkey>,
}

fn key(value: &Value) -> Pubkey {
    value.as_str().unwrap().parse().unwrap()
}

fn decode(ix: &Value, remap: &HashMap<Pubkey, Pubkey>) -> Instruction {
    Instruction {
        program_id: key(&ix["programId"]),
        accounts: ix["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| AccountMeta {
                pubkey: remap.get(&key(&a["pubkey"])).copied().unwrap_or_else(|| key(&a["pubkey"])),
                is_signer: a["isSigner"].as_bool().unwrap(),
                is_writable: a["isWritable"].as_bool().unwrap(),
            })
            .collect(),
        data: base64::engine::general_purpose::STANDARD.decode(ix["dataBase64"].as_str().unwrap()).unwrap(),
    }
}

pub fn discriminator(name: &str) -> [u8; 8] {
    Sha256::digest(format!("global:{name}").as_bytes())[..8].try_into().unwrap()
}

impl Exchange {
    pub fn load_with(svm: &mut LiteSVM, usdc: Option<Pubkey>) -> Self {
        let fixture: Value = serde_json::from_slice(&gunzip(LOCALNET_GZ)).unwrap();
        svm.add_program(PHOENIX, &gunzip(PHOENIX_ELF_GZ)).unwrap();
        svm.add_program(EMBER, &gunzip(EMBER_ELF_GZ)).unwrap();
        let base = fixture["keypairBaseSeed"].as_str().unwrap().to_string();
        let mut exchange = Self { fixture, oracle_updates: 0, signers: HashMap::new(), by_seed: HashMap::new(), remap: HashMap::new() };
        let configs = exchange.fixture["signers"].as_array().unwrap().clone();
        for config in &configs {
            let seed = config["seed"].as_str().unwrap();
            let secret: [u8; 32] = Sha256::digest(format!("{base}-{seed}").as_bytes()).into();
            let keypair = Keypair::new_from_array(secret);
            assert_eq!(keypair.pubkey(), key(&config["pubkey"]), "signer {seed}");
            let lamports = config["initialLamports"].as_u64().unwrap_or(0);
            if lamports > 0 {
                svm.airdrop(&keypair.pubkey(), lamports).unwrap();
            }
            exchange.by_seed.insert(seed.to_string(), keypair.pubkey());
            exchange.signers.insert(keypair.pubkey(), keypair);
        }
        if let Some(usdc) = usdc {
            exchange.use_mint(svm, usdc);
        }
        let setup: Vec<String> = exchange.fixture["setupTransactions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .filter(|name| exchange.remap.is_empty() || name != "createFakeUsdcMint")
            .collect();
        for name in setup {
            exchange.replay(svm, &name);
        }
        exchange
    }

    fn use_mint(&mut self, svm: &mut LiteSVM, usdc: Pubkey) {
        let fake = self.mint("fakeUsdc");
        self.remap.insert(fake, usdc);
        for actor in self.fixture["actors"].as_array().unwrap().clone() {
            let owner = key(&actor["pubkey"]);
            self.remap.insert(key(&actor["fakeUsdcTokenAccount"]), anchor_spl::associated_token::get_associated_token_address(&owner, &usdc));
        }
        let payer = self.signer("payer").pubkey();
        let mut mint = svm.get_account(&usdc).expect("usdc mint loaded first");
        mint.data[..4].copy_from_slice(&1u32.to_le_bytes());
        mint.data[4..36].copy_from_slice(payer.as_ref());
        svm.set_account(usdc, mint).unwrap();
    }

    pub fn usdc(&self) -> Pubkey {
        let fake = self.mint("fakeUsdc");
        self.remap.get(&fake).copied().unwrap_or(fake)
    }

    pub fn address(&self, name: &str) -> Pubkey {
        key(&self.fixture["addresses"][name])
    }

    pub fn addresses(&self, name: &str) -> Vec<Pubkey> {
        self.fixture["addresses"][name].as_array().unwrap().iter().map(key).collect()
    }

    pub fn mint(&self, name: &str) -> Pubkey {
        let mints = self.fixture["mints"].as_array().unwrap();
        key(&mints.iter().find(|m| m["name"] == name).unwrap()["pubkey"])
    }

    pub fn market(&self, symbol: &str) -> &Value {
        self.fixture["markets"].as_array().unwrap().iter().find(|m| m["symbol"] == symbol).unwrap()
    }

    pub fn signer(&self, seed: &str) -> &Keypair {
        &self.signers[&self.by_seed[seed]]
    }

    fn transaction(&self, name: &str) -> Value {
        self.fixture["setupTransactions"]
            .as_array()
            .unwrap()
            .iter()
            .chain(self.fixture["actionTemplates"].as_array().unwrap())
            .find(|t| t["name"] == name)
            .unwrap_or_else(|| panic!("fixture transaction {name}"))
            .clone()
    }

    pub fn instruction(&self, transaction: &str, name: &str) -> Instruction {
        let transaction = self.transaction(transaction);
        let ix = transaction["instructions"].as_array().unwrap().iter().find(|ix| ix["name"] == name).unwrap_or_else(|| panic!("fixture instruction {name}"));
        decode(ix, &self.remap)
    }

    fn market_instruction(&self, transaction: &str, symbol: &str, name: impl Fn(&str) -> String) -> Instruction {
        let market = self.market(symbol);
        let like = market["like"].as_str().unwrap_or(symbol);
        let mut ix = self.instruction(transaction, &name(like));
        let template = self.market(like);
        let swap = [(key(&template["orderbook"]), key(&market["orderbook"])), (key(&template["spline"]), key(&market["spline"]))];
        for meta in ix.accounts.iter_mut() {
            if let Some((_, to)) = swap.iter().find(|(from, _)| *from == meta.pubkey) {
                meta.pubkey = *to;
            }
        }
        ix
    }

    pub fn add_market(&mut self, svm: &mut LiteSVM, symbol: &str, like: &str, usd: f64) {
        let base = self.fixture["keypairBaseSeed"].as_str().unwrap().to_string();
        let seed = format!("market-{symbol}");
        let orderbook = Keypair::new_from_array(Sha256::digest(format!("{base}-{seed}").as_bytes()).into());
        let orderbook_key = orderbook.pubkey();
        let spline = Pubkey::find_program_address(&[b"spline", orderbook_key.as_ref()], &PHOENIX).0;
        self.by_seed.insert(seed, orderbook_key);
        self.signers.insert(orderbook_key, orderbook);
        let mut market = self.market(like).clone();
        assert_eq!(Pubkey::find_program_address(&[b"spline", key(&market["orderbook"]).as_ref()], &PHOENIX).0, key(&market["spline"]));
        market["symbol"] = symbol.into();
        market["like"] = like.into();
        market["signerSeed"] = format!("market-{symbol}").into();
        market["orderbook"] = orderbook_key.to_string().into();
        market["spline"] = spline.to_string().into();
        market["initialMarkPriceAtoms"] = ((usd * 1e3).round() as u64).into();
        self.fixture["markets"].as_array_mut().unwrap().push(market);

        let mut symbol_bytes = [0u8; 16];
        symbol_bytes[..symbol.len()].copy_from_slice(symbol.as_bytes());
        let mut add = self.market_instruction("initializeMarkets", symbol, |s| format!("add{s}Market"));
        add.data[8..24].copy_from_slice(&symbol_bytes);
        let steps = [
            self.market_instruction("initializeMarkets", symbol, |s| format!("create{s}Orderbook")),
            add,
            self.market_instruction("initializeMarkets", symbol, |s| format!("activate{s}Market")),
            self.market_instruction("registerSplines", symbol, |s| format!("register{s}Spline")),
        ];
        for ix in steps {
            self.send(svm, "payer", &[ix]).unwrap_or_else(|logs| panic!("add market {symbol}: {logs:#?}"));
        }
        self.set_price(svm, symbol, usd);
        self.place_levels(svm, symbol, usd);
    }

    pub fn symbols(&self) -> Vec<String> {
        self.fixture["markets"].as_array().unwrap().iter().map(|m| m["symbol"].as_str().unwrap().to_string()).collect()
    }

    pub fn initial_usd(&self, symbol: &str) -> f64 {
        self.market(symbol)["initialMarkPriceAtoms"].as_u64().unwrap() as f64 / 1e3
    }

    pub fn added_markets(&self) -> Vec<String> {
        self.fixture["markets"].as_array().unwrap().iter().filter(|m| m["like"].is_string()).map(|m| m["symbol"].as_str().unwrap().to_string()).collect()
    }

    pub fn cancel_levels(&self, svm: &mut LiteSVM, symbol: &str) {
        let ix = self.market_instruction("orderbookCancelLevels", symbol, |s| format!("cancel{s}MakerLevels"));
        self.send(svm, "orderbook-trader", &[ix]).unwrap_or_else(|logs| panic!("cancel levels {symbol}: {logs:#?}"));
    }

    pub fn place_levels(&self, svm: &mut LiteSVM, symbol: &str, usd: f64) {
        let decimals = self.market(symbol)["baseLotDecimals"].as_i64().unwrap() as i32;
        let lots = |dollars: f64| (dollars / usd * 10f64.powi(decimals)).round() as u64;
        let mut ix = self.market_instruction("orderbookPlaceLevels", symbol, |s| format!("place{s}MakerLevels"));
        let mut data = ix.data[..8].to_vec();
        for side in [[(0.996, 5_700.0), (0.993, 7_600.0)], [(1.004, 5_700.0), (1.007, 7_600.0)]] {
            data.extend_from_slice(&2u32.to_le_bytes());
            for (factor, dollars) in side {
                data.extend_from_slice(&self.ticks(symbol, usd * factor).to_le_bytes());
                data.extend_from_slice(&lots(dollars).to_le_bytes());
                data.push(0);
            }
        }
        data.extend_from_slice(&[0, 0]);
        ix.data = data;
        self.send(svm, "orderbook-trader", &[ix]).unwrap_or_else(|logs| panic!("levels {symbol}: {logs:#?}"));
    }

    pub fn replay(&self, svm: &mut LiteSVM, name: &str) {
        let transaction = self.fixture["setupTransactions"]
            .as_array()
            .unwrap()
            .iter()
            .chain(self.fixture["actionTemplates"].as_array().unwrap())
            .find(|t| t["name"] == name)
            .unwrap_or_else(|| panic!("fixture transaction {name}"))
            .clone();
        let seeds: Vec<&str> = transaction["signerSeeds"].as_array().unwrap().iter().map(|s| s.as_str().unwrap()).collect();
        let payer = if seeds.contains(&"payer") { "payer" } else { seeds[0] };
        for ix in transaction["instructions"].as_array().unwrap() {
            let instruction = decode(ix, &self.remap);
            let label = format!("{name}:{}", ix["name"]);
            self.send(svm, payer, &[instruction]).unwrap_or_else(|logs| panic!("{label}: {logs:#?}"));
        }
    }

    pub fn send(&self, svm: &mut LiteSVM, payer_seed: &str, ixs: &[Instruction]) -> std::result::Result<Vec<String>, Vec<String>> {
        let payer = self.signer(payer_seed);
        let mut signers: Vec<&Keypair> = vec![payer];
        for meta in ixs.iter().flat_map(|ix| ix.accounts.iter()).filter(|m| m.is_signer) {
            if !signers.iter().any(|s| s.pubkey() == meta.pubkey) {
                signers.push(&self.signers[&meta.pubkey]);
            }
        }
        svm.expire_blockhash();
        let message = Message::new_with_blockhash(ixs, Some(&payer.pubkey()), &svm.latest_blockhash());
        let tx = VersionedTransaction::try_new(VersionedMessage::Legacy(message), &signers).unwrap();
        svm.send_transaction(tx).map(|m| m.logs).map_err(|e| e.meta.logs)
    }
}

const PRICE_EXPONENT: u8 = 3;
const ORACLE_TIMESTAMP_BASE: u64 = 1_900_000_000;

impl Exchange {
    pub fn ticks(&self, symbol: &str, usd: f64) -> u64 {
        let market = self.market(symbol);
        let tick = market["tickSizeInQuoteLotsPerBaseLot"].as_u64().unwrap() as f64;
        let decimals = market["baseLotDecimals"].as_i64().unwrap() as i32;
        (usd * 1e6 / (tick * 10f64.powi(decimals))).round() as u64
    }

    pub fn set_price(&mut self, svm: &mut LiteSVM, symbol: &str, usd: f64) {
        self.oracle_updates += 1;
        let price = (usd * 10f64.powi(PRICE_EXPONENT as i32)).round() as u64;
        let mut symbol_bytes = [0u8; 16];
        symbol_bytes[..symbol.len()].copy_from_slice(symbol.as_bytes());
        let mut data = discriminator("update_oracle_prices_with_ordering").to_vec();
        data.extend_from_slice(&(ORACLE_TIMESTAMP_BASE + self.oracle_updates).to_le_bytes());
        data.extend_from_slice(&1u32.to_le_bytes());
        data.extend_from_slice(&symbol_bytes);
        data.push(1);
        data.extend_from_slice(&price.to_le_bytes());
        data.push(PRICE_EXPONENT);
        data.extend_from_slice(&price.to_le_bytes());
        data.push(PRICE_EXPONENT);
        data.push(0);
        let mut oracle = self.instruction("oracleSetPrices", "updateOraclePrices");
        oracle.data = data;
        self.send(svm, "price-oracle", &[oracle]).unwrap_or_else(|logs| panic!("oracle price {symbol}: {logs:#?}"));

        let mut data = discriminator("update_spline_price").to_vec();
        data.extend_from_slice(&self.ticks(symbol, usd).to_le_bytes());
        data.push(0);
        data.push(1);
        let mut spline = self.market_instruction("splineUpdatePrices", symbol, |s| format!("update{s}SplinePrice"));
        spline.data = data;
        self.send(svm, "spline-trader", &[spline]).unwrap_or_else(|logs| panic!("spline price {symbol}: {logs:#?}"));
    }

    pub fn register(&self, svm: &mut LiteSVM, authority: &Pubkey, trader_account: &Pubkey) {
        let payer = self.signer("payer").pubkey();
        let mut data = discriminator("register_trader").to_vec();
        data.extend_from_slice(&128u32.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&[0, 0]);
        let register = Instruction {
            program_id: PHOENIX,
            accounts: vec![
                AccountMeta::new_readonly(PHOENIX, false),
                AccountMeta::new_readonly(self.address("logAuthority"), false),
                AccountMeta::new_readonly(self.address("globalConfig"), false),
                AccountMeta::new(payer, true),
                AccountMeta::new_readonly(*authority, false),
                AccountMeta::new(*trader_account, false),
                AccountMeta::new_readonly(anchor_lang::system_program::ID, false),
            ],
            data,
        };
        let enable = self.enable_ix(trader_account);
        self.send(svm, "payer", &[register, enable]).unwrap_or_else(|logs| panic!("register trader: {logs:#?}"));
    }

    #[allow(dead_code)]
    pub fn enable(&self, svm: &mut LiteSVM, trader_account: &Pubkey) {
        let enable = self.enable_ix(trader_account);
        self.send(svm, "payer", &[enable]).unwrap_or_else(|logs| panic!("enable trader: {logs:#?}"));
    }

    fn enable_ix(&self, trader_account: &Pubkey) -> Instruction {
        let payer = self.signer("payer").pubkey();
        let mut data = discriminator("set_trader_capabilities_delegated").to_vec();
        data.extend_from_slice(&6u32.to_le_bytes());
        data.extend_from_slice(&[0, 1, 1, 1, 3, 1, 2, 1, 4, 1, 5, 1]);
        let mut accounts = vec![
            AccountMeta::new_readonly(PHOENIX, false),
            AccountMeta::new_readonly(self.address("logAuthority"), false),
            AccountMeta::new_readonly(self.address("globalConfig"), false),
            AccountMeta::new_readonly(payer, true),
            AccountMeta::new(payer, false),
            AccountMeta::new(*trader_account, false),
        ];
        accounts.extend(self.trader_indexes());
        Instruction { program_id: PHOENIX, accounts, data }
    }

    pub fn trader_indexes(&self) -> Vec<AccountMeta> {
        self.addresses("globalTraderIndex")
            .into_iter()
            .chain(self.addresses("activeTraderBuffer"))
            .map(|key| AccountMeta::new(key, false))
            .collect()
    }
}
