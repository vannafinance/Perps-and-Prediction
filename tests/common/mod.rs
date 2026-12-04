#![allow(dead_code)]

pub mod jupiter;
pub mod kamino;
pub mod mainnet;
pub mod oracles;
pub mod perena;
pub mod reference;

use anchor_lang::prelude::*;
use anchor_lang::solana_program::clock::Clock;
use anchor_lang::solana_program::instruction::{AccountMeta, Instruction};
use anchor_lang::{AccountDeserialize, AccountSerialize, InstructionData, ToAccountMetas};
use anchor_spl::associated_token::spl_associated_token_account;
use litesvm::types::TransactionResult;
use litesvm::LiteSVM;
use pyth_solana_receiver_sdk::price_update::{PriceFeedMessage, PriceUpdateV2, VerificationLevel};
use solana_account::Account as SvmAccount;
use solana_keypair::Keypair;
use solana_message::{Message, VersionedMessage};
use solana_program_pack::Pack;
use solana_signer::Signer as SvmSigner;
use solana_system_interface::instruction::create_account;
use solana_transaction::versioned::VersionedTransaction;
use vanna_credit_layer::constants::*;
use vanna_credit_layer::state::protocol_config::ConfigUpdate;
use vanna_credit_layer::state::{AssetConfig, DebtPosition, Integration, MarginAccount, ProtocolConfig, Reserve};

pub use anchor_spl::associated_token::get_associated_token_address;
pub use vanna_credit_layer::constants::UNCAPPED;
pub use vanna_credit_layer::state::reserve::RateCurve;
pub use vanna_oracle::market::pyth_feed_account;
pub use vanna_oracle::market::SCOPE_PROGRAM_ID;
pub use vanna_oracle::{OracleConfig, SourceKind, EMPTY_SCOPE_CHAIN};
#[allow(unused_imports)]
pub use reference::{kamino_main_market, kamino_scope, known_mints, pyth_feeds};

pub const ORACLE: Pubkey = vanna_oracle::ID;
pub const VALIDATOR: Pubkey = vanna_validator::ID;

pub const USDC_DECIMALS: u8 = 6;
pub const WSOL_DECIMALS: u8 = 9;

pub const USDC_FEED: [u8; 32] = [1u8; 32];
pub const WSOL_FEED: [u8; 32] = [2u8; 32];
pub const USDC_PRICE: i64 = 100_000_000;
pub const WSOL_PRICE: i64 = 20_000_000_000;

/// What health weighs each position by: nothing. Every position counts at its full value (the oracle's cautious
/// `borrow_value` for borrowing, `value` for liquidation); an asset's ltv and threshold no longer enter it. Kept as a
/// name so the tests' line arithmetic reads the same.
pub const HEALTH_WEIGHT_BPS: u16 = 10_000;
/// The borrow line every test runs at (1.25, a position at most 5x its collateral): borrowing, withdrawing and
/// `margin_execute` need value over debt above it.
pub const BORROW_LINE_BPS: u16 = 12_500;
pub const BORROW_LINE_WAD: u128 = BORROW_LINE_BPS as u128 * 100_000_000_000_000;
/// The liquidation line every test runs at (1.1): a margin at or under it can be liquidated.
pub const LIQUIDATION_LINE_BPS: u16 = 11_000;
pub const LIQUIDATION_LINE_WAD: u128 = LIQUIDATION_LINE_BPS as u128 * 100_000_000_000_000;

pub const DEFAULT_RATE_CURVE: RateCurve = RateCurve {
    linear_coeff_wad: 100_000_000_000_000_000,
    jump_coeff_wad: 300_000_000_000_000_000,
    rate_multiplier_wad: 3_500_000_000_000_000_000,
};

pub fn program_bytes() -> &'static [u8] {
    include_bytes!(concat!(env!("CARGO_TARGET_TMPDIR"), "/../deploy/vanna_credit_layer.so"))
}

macro_rules! deployed {
    ($name:literal) => {
        include_bytes!(concat!(env!("CARGO_TARGET_TMPDIR"), "/../deploy/", $name, ".so")).as_slice()
    };
}

pub fn agent_programs() -> [(Pubkey, &'static [u8]); 2] {
    [(ORACLE, deployed!("vanna_oracle")), (VALIDATOR, deployed!("vanna_validator"))]
}

pub fn setup_svm() -> LiteSVM {
    let mut svm = LiteSVM::new();
    svm.add_program(vanna_credit_layer::ID, program_bytes()).unwrap();
    for (id, bytes) in agent_programs() {
        svm.add_program(id, bytes).unwrap();
    }
    write_empty_price_book(&mut svm);
    let now = svm.get_sysvar::<Clock>().unix_timestamp;
    set_pyth(&mut svm, USDC_FEED, USDC_PRICE, -8, now);
    set_pyth(&mut svm, WSOL_FEED, WSOL_PRICE, -8, now);
    svm
}

pub fn price_book() -> Pubkey {
    Pubkey::find_program_address(&[vanna_oracle::PRICE_BOOK_SEED], &ORACLE).0
}

fn write_empty_price_book(svm: &mut LiteSVM) {
    use anchor_lang::Discriminator;
    let (key, bump) = Pubkey::find_program_address(&[vanna_oracle::PRICE_BOOK_SEED], &ORACLE);
    let mut data = vec![0u8; 8 + std::mem::size_of::<vanna_oracle::PriceBook>()];
    data[..8].copy_from_slice(vanna_oracle::PriceBook::DISCRIMINATOR);
    data[8] = bump;
    let lamports = svm.minimum_balance_for_rent_exemption(data.len());
    svm.set_account(key, SvmAccount { lamports, data, owner: ORACLE, executable: false, rent_epoch: 0 }).unwrap();
}

pub fn funded_keypair(svm: &mut LiteSVM) -> Keypair {
    let kp = Keypair::new();
    svm.airdrop(&kp.pubkey(), 10_000_000_000).unwrap();
    kp
}

pub fn send(svm: &mut LiteSVM, payer: &Keypair, ixs: &[Instruction], extra_signers: &[&Keypair]) -> TransactionResult {
    svm.expire_blockhash();
    let blockhash = svm.latest_blockhash();
    let msg = Message::new_with_blockhash(ixs, Some(&payer.pubkey()), &blockhash);
    let mut signers: Vec<&Keypair> = vec![payer];
    for candidate in extra_signers {
        if !signers.iter().any(|s| s.pubkey() == candidate.pubkey()) {
            signers.push(candidate);
        }
    }
    let tx = VersionedTransaction::try_new(VersionedMessage::Legacy(msg), &signers).unwrap();
    svm.send_transaction(tx)
}

const LOOKUP_TABLE_PROGRAM: Pubkey = pubkey!("AddressLookupTab1e1111111111111111111111111");

pub fn v0_transaction(svm: &mut LiteSVM, payer: &Keypair, ixs: &[Instruction]) -> (VersionedTransaction, usize) {
    use solana_message::{v0, AddressLookupTableAccount};
    let clock = svm.get_sysvar::<Clock>();
    if clock.slot == 0 {
        svm.warp_to_slot(1);
    }
    let mut addresses: Vec<Pubkey> = Vec::new();
    for key in ixs.iter().flat_map(|ix| ix.accounts.iter().filter(|m| !m.is_signer).map(|m| m.pubkey)) {
        if !addresses.contains(&key) {
            addresses.push(key);
        }
    }
    let table = Pubkey::new_unique();
    let mut data = vec![0u8; 56];
    data[..4].copy_from_slice(&1u32.to_le_bytes());
    data[4..12].copy_from_slice(&u64::MAX.to_le_bytes());
    addresses.iter().for_each(|key| data.extend_from_slice(key.as_ref()));
    let lamports = svm.minimum_balance_for_rent_exemption(data.len());
    svm.set_account(table, SvmAccount { lamports, data, owner: LOOKUP_TABLE_PROGRAM, executable: false, rent_epoch: 0 }).unwrap();
    svm.expire_blockhash();
    let message = v0::Message::try_compile(&payer.pubkey(), ixs, &[AddressLookupTableAccount { key: table, addresses }], svm.latest_blockhash()).unwrap();
    let locks = message.account_keys.len() + message.address_table_lookups.iter().map(|l| l.writable_indexes.len() + l.readonly_indexes.len()).sum::<usize>();
    (VersionedTransaction::try_new(VersionedMessage::V0(message), &[payer]).unwrap(), locks)
}

pub fn send_v0(svm: &mut LiteSVM, payer: &Keypair, ixs: &[Instruction]) -> (TransactionResult, usize) {
    let (tx, locks) = v0_transaction(svm, payer, ixs);
    (svm.send_transaction(tx), locks)
}

pub fn simulate_v0(svm: &mut LiteSVM, payer: &Keypair, ixs: &[Instruction]) -> litesvm::types::TransactionMetadata {
    let (tx, _) = v0_transaction(svm, payer, ixs);
    svm.simulate_transaction(tx).unwrap_or_else(|e| panic!("simulation: {:#?}", e.meta.logs)).meta
}

pub fn advance_time(svm: &mut LiteSVM, seconds: i64) {
    let mut clock = svm.get_sysvar::<Clock>();
    clock.unix_timestamp += seconds;
    svm.set_sysvar(&clock);
}

pub fn create_mint(svm: &mut LiteSVM, payer: &Keypair, authority: &Pubkey, decimals: u8) -> Pubkey {
    let mint_kp = Keypair::new();
    let mint_len = spl_token_interface::state::Mint::LEN;
    let rent = svm.minimum_balance_for_rent_exemption(mint_len);
    let create_ix = create_account(&payer.pubkey(), &mint_kp.pubkey(), rent, mint_len as u64, &spl_token_interface::ID);
    let init_ix =
        spl_token_interface::instruction::initialize_mint2(&spl_token_interface::ID, &mint_kp.pubkey(), authority, None, decimals)
            .unwrap();
    let res = send(svm, payer, &[create_ix, init_ix], &[&mint_kp]);
    assert!(res.is_ok(), "create_mint failed: {res:?}");
    mint_kp.pubkey()
}

pub fn mint_to_wallet(svm: &mut LiteSVM, payer: &Keypair, mint: &Pubkey, mint_authority: &Keypair, owner: &Pubkey, amount: u64) -> Pubkey {
    let ata = get_associated_token_address(owner, mint);
    let create_ata_ix = spl_associated_token_account::instruction::create_associated_token_account_idempotent(
        &payer.pubkey(),
        owner,
        mint,
        &spl_token_interface::ID,
    );
    let mint_ix = spl_token_interface::instruction::mint_to(
        &spl_token_interface::ID,
        mint,
        &ata,
        &mint_authority.pubkey(),
        &[],
        amount,
    )
    .unwrap();
    let res = send(svm, payer, &[create_ata_ix, mint_ix], &[mint_authority]);
    assert!(res.is_ok(), "mint_to_wallet failed: {res:?}");
    ata
}

pub fn token_balance(svm: &LiteSVM, ata: &Pubkey) -> u64 {
    let acc = svm.get_account(ata).expect("token account missing");
    u64::from_le_bytes(acc.data[64..72].try_into().unwrap())
}

pub const TOKEN_2022: Pubkey = anchor_spl::token_2022::ID;

pub fn ata_for(owner: &Pubkey, mint: &Pubkey, token_program: &Pubkey) -> Pubkey {
    anchor_spl::associated_token::get_associated_token_address_with_program_id(owner, mint, token_program)
}

pub fn create_scaled_ui_mint(
    svm: &mut LiteSVM,
    payer: &Keypair,
    authority: &Keypair,
    decimals: u8,
    multiplier: f64,
    scheduled: Option<(f64, i64)>,
) -> Pubkey {
    use anchor_spl::token_2022::spl_token_2022::extension::{scaled_ui_amount, ExtensionType};
    use anchor_spl::token_2022::spl_token_2022::{instruction::initialize_mint2, state::Mint};
    let mint_kp = Keypair::new();
    let mint = mint_kp.pubkey();
    let len = ExtensionType::try_calculate_account_len::<Mint>(&[ExtensionType::ScaledUiAmount]).unwrap();
    let rent = svm.minimum_balance_for_rent_exemption(len);
    let mut ixs = vec![
        create_account(&payer.pubkey(), &mint, rent, len as u64, &TOKEN_2022),
        scaled_ui_amount::instruction::initialize(&TOKEN_2022, &mint, Some(authority.pubkey()), multiplier).unwrap(),
        initialize_mint2(&TOKEN_2022, &mint, &authority.pubkey(), None, decimals).unwrap(),
    ];
    if let Some((new_multiplier, effective)) = scheduled {
        ixs.push(
            scaled_ui_amount::instruction::update_multiplier(&TOKEN_2022, &mint, &authority.pubkey(), &[], new_multiplier, effective)
                .unwrap(),
        );
    }
    let signers: &[&Keypair] = if scheduled.is_some() { &[&mint_kp, authority] } else { &[&mint_kp] };
    let res = send(svm, payer, &ixs, signers);
    assert!(res.is_ok(), "create_scaled_ui_mint failed: {res:?}");
    mint
}

pub fn mint_to_wallet_with(
    svm: &mut LiteSVM,
    payer: &Keypair,
    mint: &Pubkey,
    token_program: &Pubkey,
    mint_authority: &Keypair,
    owner: &Pubkey,
    amount: u64,
) -> Pubkey {
    let ata = ata_for(owner, mint, token_program);
    let create_ata_ix =
        spl_associated_token_account::instruction::create_associated_token_account_idempotent(&payer.pubkey(), owner, mint, token_program);
    let mint_ix = anchor_spl::token_2022::spl_token_2022::instruction::mint_to(token_program, mint, &ata, &mint_authority.pubkey(), &[], amount)
        .unwrap();
    let res = send(svm, payer, &[create_ata_ix, mint_ix], &[mint_authority]);
    assert!(res.is_ok(), "mint_to_wallet_with failed: {res:?}");
    ata
}

pub fn assert_vanna_error(res: TransactionResult, err: vanna_credit_layer::errors::VannaError) {
    let code = anchor_lang::error::ERROR_CODE_OFFSET + err as u32;
    let failure = format!("{:?}", res.expect_err("transaction should have failed").err);
    assert!(failure.contains(&format!("Custom({code})")), "expected error {code}, got {failure}");
}

pub fn assert_custom_error(res: TransactionResult, code: u32) {
    let failure = format!("{:?}", res.expect_err("transaction should have failed").err);
    assert!(failure.contains(&format!("Custom({code})")), "expected error {code}, got {failure}");
}

pub fn event<E: anchor_lang::Event + anchor_lang::AnchorDeserialize + anchor_lang::Discriminator>(logs: &[String]) -> E {
    use anchor_lang::__private::base64::{engine::general_purpose::STANDARD, Engine};
    logs.iter()
        .rev()
        .filter_map(|l| l.strip_prefix("Program data: "))
        .filter_map(|b64| STANDARD.decode(b64).ok())
        .find(|bytes| bytes.starts_with(E::DISCRIMINATOR))
        .map(|bytes| E::try_from_slice(&bytes[E::DISCRIMINATOR.len()..]).unwrap())
        .expect("event not emitted")
}

pub fn set_price(
    svm: &mut LiteSVM,
    pubkey: &Pubkey,
    feed_id: [u8; 32],
    price: i64,
    conf: u64,
    exponent: i32,
    publish_time: i64,
) {
    let update = PriceUpdateV2 {
        write_authority: Pubkey::new_unique(),
        verification_level: VerificationLevel::Full,
        price_message: PriceFeedMessage {
            feed_id,
            ema_price: price,
            ema_conf: conf,
            price,
            conf,
            exponent,
            prev_publish_time: publish_time - 1,
            publish_time,
        },
        posted_slot: 1,
    };
    let mut data = Vec::new();
    update.try_serialize(&mut data).unwrap();
    let lamports = svm.minimum_balance_for_rent_exemption(data.len());
    svm.set_account(
        *pubkey,
        SvmAccount {
            lamports,
            data,
            owner: pyth_solana_receiver_sdk::ID,
            executable: false,
            rent_epoch: 0,
        },
    )
    .unwrap();
}

pub fn pyth_account(feed_id: &[u8; 32]) -> Pubkey {
    pyth_feed_account(feed_id)
}

pub fn set_pyth(svm: &mut LiteSVM, feed_id: [u8; 32], price: i64, exponent: i32, publish_time: i64) -> Pubkey {
    let key = pyth_account(&feed_id);
    set_price(svm, &key, feed_id, price, 0, exponent, publish_time);
    key
}

#[allow(clippy::too_many_arguments)]
pub fn set_price_with_ema(
    svm: &mut LiteSVM,
    pubkey: &Pubkey,
    feed_id: [u8; 32],
    price: i64,
    ema_price: i64,
    conf: u64,
    exponent: i32,
    publish_time: i64,
) {
    set_price(svm, pubkey, feed_id, price, conf, exponent, publish_time);
    let mut account = svm.get_account(pubkey).unwrap();
    let mut update = PriceUpdateV2::try_deserialize(&mut &account.data[..]).unwrap();
    update.price_message.ema_price = ema_price;
    account.data.clear();
    update.try_serialize(&mut account.data).unwrap();
    svm.set_account(*pubkey, account).unwrap();
}

pub fn pyth_oracle(feed_id: &[u8; 32], max_age_secs: u32, max_confidence_bps: u16) -> OracleConfig {
    OracleConfig { pyth_price: pyth_account(feed_id), max_age_secs, max_confidence_bps, ..OracleConfig::default() }
}

pub fn scope_chain(entries: &[u16]) -> [u16; 4] {
    let mut chain = EMPTY_SCOPE_CHAIN;
    chain[..entries.len()].copy_from_slice(entries);
    chain
}

pub fn scope_oracle(prices: &Pubkey, chain: &[u16], twap: &[u16], max_age_secs: u32, twap_bps: u16) -> OracleConfig {
    OracleConfig {
        scope_prices: *prices,
        scope_chain: scope_chain(chain),
        scope_twap_chain: scope_chain(twap),
        max_age_secs,
        max_twap_divergence_bps: twap_bps,
        max_confidence_bps: 1_000,
        ..OracleConfig::default()
    }
}

fn scope_entry_offset(index: u16) -> usize {
    40 + 56 * usize::from(index)
}

pub fn set_scope_prices(svm: &mut LiteSVM, key: &Pubkey, entries: &[(u16, u64, u64, i64)]) {
    use vanna_oracle::market::{SCOPE_PRICES_DISCRIMINATOR, SCOPE_PRICES_LEN};
    let mut account = svm.get_account(key).filter(|a| a.owner == SCOPE_PROGRAM_ID).unwrap_or_else(|| {
        let mut data = vec![0u8; SCOPE_PRICES_LEN];
        data[..8].copy_from_slice(&SCOPE_PRICES_DISCRIMINATOR);
        SvmAccount { lamports: svm.minimum_balance_for_rent_exemption(data.len()), data, owner: SCOPE_PROGRAM_ID, executable: false, rent_epoch: 0 }
    });
    for (index, value, exp, unix_timestamp) in entries {
        let at = scope_entry_offset(*index);
        account.data[at..at + 8].copy_from_slice(&value.to_le_bytes());
        account.data[at + 8..at + 16].copy_from_slice(&exp.to_le_bytes());
        account.data[at + 24..at + 32].copy_from_slice(&(*unix_timestamp as u64).to_le_bytes());
    }
    svm.set_account(*key, account).unwrap();
}

pub fn oracle_metas(keys: &[Pubkey]) -> Vec<AccountMeta> {
    let mut metas: Vec<AccountMeta> = Vec::new();
    for key in keys {
        if !metas.iter().any(|m| m.pubkey == *key) {
            metas.push(AccountMeta::new_readonly(*key, false));
        }
    }
    metas
}

pub fn protocol_config_pda() -> (Pubkey, u8) {
    Pubkey::find_program_address(&[PROTOCOL_SEED], &vanna_credit_layer::ID)
}

pub fn asset_config_pda(mint: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(&[ASSET_SEED, mint.as_ref()], &vanna_credit_layer::ID)
}

pub fn reserve_pda(mint: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(&[RESERVE_SEED, mint.as_ref()], &vanna_credit_layer::ID)
}

pub fn share_mint_pda(mint: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(&[SHARE_MINT_SEED, mint.as_ref()], &vanna_credit_layer::ID)
}

pub fn margin_pda(authority: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(&[MARGIN_SEED, authority.as_ref()], &vanna_credit_layer::ID)
}

pub fn margin_vault_ata(margin: &Pubkey, mint: &Pubkey) -> Pubkey {
    get_associated_token_address(margin, mint)
}

pub fn margin_vault_ata_with(margin: &Pubkey, mint: &Pubkey, token_program: &Pubkey) -> Pubkey {
    ata_for(margin, mint, token_program)
}

pub fn debt_position_pda(margin: &Pubkey, reserve: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(&[DEBT_SEED, margin.as_ref(), reserve.as_ref()], &vanna_credit_layer::ID)
}

pub fn integration_pda(program_id: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[INTEGRATION_SEED, program_id.as_ref()], &vanna_credit_layer::ID).0
}

pub const DEFAULT_MAX_DEBTS: u8 = 2;

pub fn ix_initialize_protocol(admin: &Pubkey, treasury: &Pubkey, payer: &Pubkey, max_assets_per_margin: u8) -> Instruction {
    ix_initialize_protocol_with(admin, treasury, payer, max_assets_per_margin, DEFAULT_MAX_DEBTS)
}

pub fn set_upgrade_authority(svm: &mut LiteSVM, authority: &Pubkey) {
    let key = program_data_address();
    let mut account = svm.get_account(&key).expect("program data");
    account.data[12] = 1;
    account.data[13..45].copy_from_slice(authority.as_ref());
    svm.set_account(key, account).unwrap();
}

pub fn program_data_address() -> Pubkey {
    Pubkey::find_program_address(&[vanna_credit_layer::ID.as_ref()], &anchor_lang::solana_program::bpf_loader_upgradeable::ID).0
}

pub fn event_authority() -> Pubkey {
    Pubkey::find_program_address(&[b"__event_authority"], &vanna_credit_layer::ID).0
}

/// The per-margin token limit the tests' protocols start with: the allow-list size, so a test holds as many
/// tokens as it registers unless it sets a lower limit (`ix_admin_set_token_limit`).
pub const TEST_TOKEN_LIMIT: u8 = vanna_credit_layer::constants::MAX_ASSETS as u8;

pub fn ix_initialize_protocol_with(
    admin: &Pubkey,
    treasury: &Pubkey,
    payer: &Pubkey,
    max_assets_per_margin: u8,
    max_debts_per_margin: u8,
) -> Instruction {
    ix_initialize_protocol_limited(admin, treasury, payer, max_assets_per_margin, max_debts_per_margin, TEST_TOKEN_LIMIT)
}

pub fn ix_initialize_protocol_limited(
    admin: &Pubkey,
    treasury: &Pubkey,
    payer: &Pubkey,
    max_assets_per_margin: u8,
    max_debts_per_margin: u8,
    max_tokens_per_margin: u8,
) -> Instruction {
    let lines = (LIQUIDATION_LINE_BPS, BORROW_LINE_BPS);
    ix_initialize_protocol_lines(admin, treasury, payer, max_assets_per_margin, max_debts_per_margin, max_tokens_per_margin, lines)
}

/// `initialize_protocol` with the given (liquidation line, borrow line), in bps.
pub fn ix_initialize_protocol_lines(
    admin: &Pubkey,
    treasury: &Pubkey,
    payer: &Pubkey,
    max_assets_per_margin: u8,
    max_debts_per_margin: u8,
    max_tokens_per_margin: u8,
    (health_line_bps, borrow_line_bps): (u16, u16),
) -> Instruction {
    let (protocol_config, _) = protocol_config_pda();
    Instruction {
        program_id: vanna_credit_layer::ID,
        accounts: vanna_credit_layer::accounts::InitializeProtocol {
            payer: *payer,
            admin: *admin,
            protocol_config,
            program_data: program_data_address(),
            system_program: anchor_lang::system_program::ID,
        }
        .to_account_metas(None),
        data: vanna_credit_layer::instruction::InitializeProtocol {
            treasury: *treasury,
            max_assets_per_margin,
            max_debts_per_margin,
            max_tokens_per_margin,
            health_line_bps,
            borrow_line_bps,
        }
        .data(),
    }
}

/// `admin_update_config` with one `ConfigUpdate`; `asset` is the mint an asset update changes.
pub fn ix_admin_update_config(admin: &Pubkey, update: ConfigUpdate, asset: Option<&Pubkey>) -> Instruction {
    ix_update_config(admin, update, asset.map(|mint| asset_config_pda(mint).0), None, None, None)
}

/// `admin_update_config` with the asset config, reserve or integration the update changes.
pub fn ix_update_config(
    admin: &Pubkey,
    update: ConfigUpdate,
    asset_config: Option<Pubkey>,
    reserve: Option<Pubkey>,
    integration: Option<Pubkey>,
    mint: Option<Pubkey>,
) -> Instruction {
    Instruction {
        program_id: vanna_credit_layer::ID,
        accounts: vanna_credit_layer::accounts::AdminUpdateConfig { admin: *admin, protocol_config: protocol_config_pda().0, asset_config, reserve, integration, mint }
            .to_account_metas(None),
        data: vanna_credit_layer::instruction::AdminUpdateConfig { update }.data(),
    }
}

pub fn ix_admin_set_token_limit(admin: &Pubkey, max_tokens: u8) -> Instruction {
    ix_admin_update_config(admin, ConfigUpdate::TokenLimit { max_tokens }, None)
}

pub fn ix_admin_set_health_line(admin: &Pubkey, bps: u16) -> Instruction {
    ix_admin_update_config(admin, ConfigUpdate::HealthLine { bps }, None)
}

pub fn ix_admin_set_borrow_line(admin: &Pubkey, bps: u16) -> Instruction {
    ix_admin_update_config(admin, ConfigUpdate::BorrowLine { bps }, None)
}

pub fn ix_admin_set_margin_limits(admin: &Pubkey, max_assets: u8, max_debts: u8) -> Instruction {
    ix_admin_update_config(admin, ConfigUpdate::MarginLimits { max_assets, max_debts }, None)
}

/// Whether owners may deposit `mint` directly (a farm receipt may not).
pub fn ix_admin_set_asset_deposits(admin: &Pubkey, mint: &Pubkey, enabled: bool) -> Instruction {
    ix_admin_update_config(admin, ConfigUpdate::AssetDeposits { enabled }, Some(mint))
}

pub fn ix_admin_set_token_allowed(admin: &Pubkey, mint: &Pubkey, allowed: bool) -> Instruction {
    ix_update_config(admin, ConfigUpdate::TokenAllowed { allowed }, Some(asset_config_pda(mint).0), None, None, Some(*mint))
}

#[allow(clippy::too_many_arguments)]
pub fn ix_admin_register_asset(
    admin: &Pubkey,
    payer: &Pubkey,
    mint: &Pubkey,
    price_feed_id: [u8; 32],
    max_collateral_per_margin: u64,
    max_confidence_bps: u16,
    max_price_age_secs: u32,
    collateral_enabled: bool,
) -> Vec<Instruction> {
    ix_admin_register_asset_with(
        admin,
        payer,
        mint,
        &anchor_spl::token::ID,
        pyth_oracle(&price_feed_id, max_price_age_secs, max_confidence_bps),
        &[],
        max_collateral_per_margin,
        collateral_enabled,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn ix_admin_register_asset_with(
    admin: &Pubkey,
    payer: &Pubkey,
    mint: &Pubkey,
    token_program: &Pubkey,
    oracle: OracleConfig,
    extra: &[Pubkey],
    max_collateral_per_margin: u64,
    collateral_enabled: bool,
) -> Vec<Instruction> {
    let oracle_accounts: Vec<Pubkey> = oracle.accounts().chain(extra.iter().copied()).collect();
    vec![
        ix_set_price_source(admin, mint, oracle, extra),
        ix_register_token(
            admin,
            payer,
            mint,
            token_program,
            &oracle_accounts,
            max_collateral_per_margin,
            collateral_enabled,),
    ]
}

pub fn ix_admin_register_issuer_asset(
    admin: &Pubkey,
    mint: &Pubkey,
    token_program: &Pubkey,
    oracle: OracleConfig,
    extra: &[Pubkey],
) -> Vec<Instruction> {
    let oracle_accounts: Vec<Pubkey> = oracle.accounts().chain(extra.iter().copied()).collect();
    vec![
        ix_set_price_source(admin, mint, oracle, extra),
        ix_register_token_with(admin, admin, mint, token_program, &oracle_accounts, UNCAPPED, true, true),
    ]
}

/// The oracle a setting is for, as the deploy script picks it: a Perena share account, any other receipt (a Kamino
/// reserve), or a market price.
pub fn source_kind_of(oracle: &OracleConfig) -> SourceKind {
    match (oracle.receipt_program == vanna_oracle::perena::PERENA, oracle.uses_receipt()) {
        (true, _) => SourceKind::Perena,
        (false, true) => SourceKind::Kamino,
        (false, false) => SourceKind::Market,
    }
}

pub fn ix_set_price_source(admin: &Pubkey, mint: &Pubkey, oracle: OracleConfig, extra: &[Pubkey]) -> Instruction {
    ix_set_price_source_as(admin, mint, source_kind_of(&oracle), oracle, extra)
}

pub fn ix_set_price_source_as(admin: &Pubkey, mint: &Pubkey, kind: SourceKind, oracle: OracleConfig, extra: &[Pubkey]) -> Instruction {
    let mut accounts = vanna_oracle::accounts::SetPriceSource {
        admin: *admin,
        protocol_config: protocol_config_pda().0,
        price_book: price_book(),
        mint: *mint,
    }
    .to_account_metas(None);
    accounts.extend(oracle_metas(&oracle.accounts().chain(extra.iter().copied()).collect::<Vec<_>>()));
    Instruction {
        program_id: ORACLE,
        accounts,
        data: vanna_oracle::instruction::SetPriceSource { kind, config: oracle }.data(),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn ix_register_token(
    admin: &Pubkey,
    payer: &Pubkey,
    mint: &Pubkey,
    token_program: &Pubkey,
    oracle_accounts: &[Pubkey],
    max_collateral_per_margin: u64,
    collateral_enabled: bool,
) -> Instruction {
    ix_register_token_with(
        admin,
        payer,
        mint,
        token_program,
        oracle_accounts,
        max_collateral_per_margin,
        collateral_enabled,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn ix_register_token_with(
    admin: &Pubkey,
    payer: &Pubkey,
    mint: &Pubkey,
    token_program: &Pubkey,
    oracle_accounts: &[Pubkey],
    max_collateral_per_margin: u64,
    collateral_enabled: bool,
    accept_issuer_controls: bool,
) -> Instruction {
    let (protocol_config, _) = protocol_config_pda();
    let (asset_config, _) = asset_config_pda(mint);
    let mut accounts = vanna_credit_layer::accounts::AdminRegisterAsset {
        admin: *admin,
        payer: *payer,
        protocol_config,
        underlying_mint: *mint,
        asset_config,
        oracle: ORACLE,
        token_program: *token_program,
        system_program: anchor_lang::system_program::ID,
    }
    .to_account_metas(None);
    accounts.extend(oracle_metas(&std::iter::once(price_book()).chain(oracle_accounts.iter().copied()).collect::<Vec<_>>()));
    Instruction {
        program_id: vanna_credit_layer::ID,
        accounts,
        data: vanna_credit_layer::instruction::AdminRegisterAsset {
            max_collateral_per_margin,
            collateral_enabled,
            accept_issuer_controls,
            deposits_enabled: true,
        }
        .data(),
    }
}

pub fn ix_admin_register_collateral(admin: &Pubkey, mint: &Pubkey, token_program: &Pubkey, oracle: OracleConfig, extra: &[Pubkey]) -> Vec<Instruction> {
    ix_admin_register_asset_with(admin, admin, mint, token_program, oracle, extra, UNCAPPED, true)
}

pub fn ix_admin_set_asset_oracle(admin: &Pubkey, mint: &Pubkey, oracle: OracleConfig, extra: &[Pubkey]) -> Instruction {
    ix_set_price_source(admin, mint, oracle, extra)
}

#[allow(clippy::too_many_arguments)]
pub fn ix_admin_initialize_reserve(
    admin: &Pubkey,
    payer: &Pubkey,
    mint: &Pubkey,
    rate_curve: RateCurve,
    reserve_factor_bps: u16,
    supply_cap: u64,
    borrow_cap: u64,
    status: u8,
) -> Instruction {
    let (protocol_config, _) = protocol_config_pda();
    let (asset_config, _) = asset_config_pda(mint);
    let (reserve, _) = reserve_pda(mint);
    let (share_mint, _) = share_mint_pda(mint);
    let liquidity_vault = get_associated_token_address(&reserve, mint);
    Instruction {
        program_id: vanna_credit_layer::ID,
        accounts: vanna_credit_layer::accounts::AdminInitializeReserve {
            admin: *admin,
            payer: *payer,
            protocol_config,
            asset_config,
            underlying_mint: *mint,
            reserve,
            liquidity_vault,
            share_mint,
            token_program: anchor_spl::token::ID,
            share_token_program: anchor_spl::token::ID,
            associated_token_program: anchor_spl::associated_token::ID,
            system_program: anchor_lang::system_program::ID,
        }
        .to_account_metas(None),
        data: vanna_credit_layer::instruction::AdminInitializeReserve {
            rate_curve,
            reserve_factor_bps,
            supply_cap,
            borrow_cap,
            status,
        }
        .data(),
    }
}

pub fn ix_admin_propose_authority(admin: &Pubkey, new_admin: &Pubkey) -> Instruction {
    ix_admin_update_config(admin, ConfigUpdate::ProposeAdmin { admin: *new_admin }, None)
}

pub fn ix_admin_set_treasury(admin: &Pubkey, treasury: &Pubkey) -> Instruction {
    ix_admin_update_config(admin, ConfigUpdate::Treasury { treasury: *treasury }, None)
}

pub fn ix_authority_accept_admin(pending_admin: &Pubkey) -> Instruction {
    let (protocol_config, _) = protocol_config_pda();
    Instruction {
        program_id: vanna_credit_layer::ID,
        accounts: vanna_credit_layer::accounts::AuthorityAcceptAdmin { pending_admin: *pending_admin, protocol_config }
            .to_account_metas(None),
        data: vanna_credit_layer::instruction::AuthorityAcceptAdmin {}.data(),
    }
}

pub fn ix_admin_set_operating_mode(admin: &Pubkey, mode: u8) -> Instruction {
    ix_admin_update_config(admin, ConfigUpdate::OperatingMode { mode }, None)
}

pub fn ix_admin_update_asset_config(admin: &Pubkey, mint: &Pubkey, max_collateral_per_margin: u64, collateral_enabled: bool) -> Instruction {
    ix_admin_update_config(admin, ConfigUpdate::AssetLimits { max_collateral_per_margin, collateral_enabled }, Some(mint))
}

#[allow(clippy::too_many_arguments)]
pub fn ix_admin_update_reserve_config(admin: &Pubkey, mint: &Pubkey, rate_curve: RateCurve, reserve_factor_bps: u16, supply_cap: u64, borrow_cap: u64, status: u8) -> Instruction {
    let update = ConfigUpdate::Reserve { rate_curve, reserve_factor_bps, supply_cap, borrow_cap, status };
    ix_update_config(admin, update, None, Some(reserve_pda(mint).0), None, None)
}

pub fn ix_admin_collect_protocol_fees(admin: &Pubkey, mint: &Pubkey, treasury: &Pubkey, amount: u64) -> Instruction {
    let (protocol_config, _) = protocol_config_pda();
    let (reserve, _) = reserve_pda(mint);
    let liquidity_vault = get_associated_token_address(&reserve, mint);
    let treasury_ata = get_associated_token_address(treasury, mint);
    Instruction {
        program_id: vanna_credit_layer::ID,
        accounts: vanna_credit_layer::accounts::AdminCollectProtocolFees {
            admin: *admin,
            protocol_config,
            underlying_mint: *mint,
            reserve,
            liquidity_vault,
            treasury_ata,
            token_program: anchor_spl::token::ID,
        }
        .to_account_metas(None),
        data: vanna_credit_layer::instruction::AdminCollectProtocolFees { amount }.data(),
    }
}

pub fn ix_public_refresh_reserve(mint: &Pubkey) -> Instruction {
    let (reserve, _) = reserve_pda(mint);
    Instruction {
        program_id: vanna_credit_layer::ID,
        accounts: vanna_credit_layer::accounts::PublicRefreshReserve { reserve }.to_account_metas(None),
        data: vanna_credit_layer::instruction::PublicRefreshReserve {}.data(),
    }
}

pub fn ix_user_reclaim_rent(authority: &Pubkey, margin: &Pubkey, mint: &Pubkey, vault: bool, debt_position: bool) -> Instruction {
    let (asset_config, _) = asset_config_pda(mint);
    let (reserve, _) = reserve_pda(mint);
    Instruction {
        program_id: vanna_credit_layer::ID,
        accounts: vanna_credit_layer::accounts::UserReclaimRent {
            authority: *authority,
            margin_account: *margin,
            asset_config,
            mint: *mint,
            margin_vault: vault.then(|| margin_vault_ata(margin, mint)),
            debt_position: debt_position.then(|| debt_position_pda(margin, &reserve).0),
            token_program: anchor_spl::token::ID,
        }
        .to_account_metas(None),
        data: vanna_credit_layer::instruction::UserReclaimRent {}.data(),
    }
}

pub fn ix_user_close_margin(authority: &Pubkey, margin: &Pubkey) -> Instruction {
    Instruction {
        program_id: vanna_credit_layer::ID,
        accounts: vanna_credit_layer::accounts::UserCloseMargin { authority: *authority, margin_account: *margin }
            .to_account_metas(None),
        data: vanna_credit_layer::instruction::UserCloseMargin {}.data(),
    }
}

pub fn ix_lender_supply(lender: &Pubkey, mint: &Pubkey, assets: u64, min_shares_out: u64) -> Instruction {
    let (protocol_config, _) = protocol_config_pda();
    let (reserve, _) = reserve_pda(mint);
    let (share_mint, _) = share_mint_pda(mint);
    let liquidity_vault = get_associated_token_address(&reserve, mint);
    let lender_token_account = get_associated_token_address(lender, mint);
    let lender_share_account = get_associated_token_address(lender, &share_mint);
    Instruction {
        program_id: vanna_credit_layer::ID,
        accounts: vanna_credit_layer::accounts::LenderSupply {
            lender: *lender,
            protocol_config,
            reserve,
            underlying_mint: *mint,
            lender_token_account,
            liquidity_vault,
            share_mint,
            lender_share_account,
            token_program: anchor_spl::token::ID,
            share_token_program: anchor_spl::token::ID,
            associated_token_program: anchor_spl::associated_token::ID,
            system_program: anchor_lang::system_program::ID,
        }
        .to_account_metas(None),
        data: vanna_credit_layer::instruction::LenderSupply { assets, min_shares_out }.data(),
    }
}

pub fn ix_lender_redeem(lender: &Pubkey, mint: &Pubkey, shares: u64, min_assets_out: u64) -> Instruction {
    let (protocol_config, _) = protocol_config_pda();
    let (reserve, _) = reserve_pda(mint);
    let (share_mint, _) = share_mint_pda(mint);
    let liquidity_vault = get_associated_token_address(&reserve, mint);
    let lender_token_account = get_associated_token_address(lender, mint);
    let lender_share_account = get_associated_token_address(lender, &share_mint);
    Instruction {
        program_id: vanna_credit_layer::ID,
        accounts: vanna_credit_layer::accounts::LenderRedeem {
            lender: *lender,
            protocol_config,
            reserve,
            underlying_mint: *mint,
            lender_token_account,
            liquidity_vault,
            share_mint,
            lender_share_account,
            token_program: anchor_spl::token::ID,
            share_token_program: anchor_spl::token::ID,
        }
        .to_account_metas(None),
        data: vanna_credit_layer::instruction::LenderRedeem { shares, min_assets_out }.data(),
    }
}

pub fn ix_user_create_margin(authority: &Pubkey, payer: &Pubkey) -> Instruction {
    let (margin_account, _) = margin_pda(authority);
    Instruction {
        program_id: vanna_credit_layer::ID,
        accounts: vanna_credit_layer::accounts::UserCreateMargin {
            authority: *authority,
            payer: *payer,
            margin_account,
            system_program: anchor_lang::system_program::ID,
        }
        .to_account_metas(None),
        data: vanna_credit_layer::instruction::UserCreateMargin {}.data(),
    }
}

pub fn ix_user_deposit_collateral(authority: &Pubkey, margin: &Pubkey, mint: &Pubkey, amount: u64) -> Instruction {
    ix_user_deposit_collateral_with(authority, margin, mint, &anchor_spl::token::ID, amount)
}

pub fn ix_user_deposit_collateral_with(authority: &Pubkey, margin: &Pubkey, mint: &Pubkey, token_program: &Pubkey, amount: u64) -> Instruction {
    let (protocol_config, _) = protocol_config_pda();
    let (asset_config, _) = asset_config_pda(mint);
    let margin_vault = margin_vault_ata_with(margin, mint, token_program);
    let source_token_account = ata_for(authority, mint, token_program);
    Instruction {
        program_id: vanna_credit_layer::ID,
        accounts: vanna_credit_layer::accounts::UserDepositCollateral {
            authority: *authority,
            protocol_config,
            margin_account: *margin,
            asset_config,
            mint: *mint,
            source_token_account,
            margin_vault,
            token_program: *token_program,
            associated_token_program: anchor_spl::associated_token::ID,
            system_program: anchor_lang::system_program::ID,
        }
        .to_account_metas(None),
        data: vanna_credit_layer::instruction::UserDepositCollateral { amount }.data(),
    }
}

pub fn ix_user_borrow(
    authority: &Pubkey,
    margin: &Pubkey,
    mint: &Pubkey,
    assets: u64,
    max_debt_shares: u128,
    remaining: &[AccountMeta],
) -> Instruction {
    ix_user_borrow_listed(authority, margin, mint, assets, max_debt_shares, remaining, vanna_credit_layer::constants::ALL_TOKENS)
}

#[allow(clippy::too_many_arguments)]
pub fn ix_user_borrow_listed(
    authority: &Pubkey,
    margin: &Pubkey,
    mint: &Pubkey,
    assets: u64,
    max_debt_shares: u128,
    remaining: &[AccountMeta],
    tokens: u8,
) -> Instruction {
    let (protocol_config, _) = protocol_config_pda();
    let (asset_config, _) = asset_config_pda(mint);
    let (reserve, _) = reserve_pda(mint);
    let (debt_position, _) = debt_position_pda(margin, &reserve);
    let reserve_vault = get_associated_token_address(&reserve, mint);
    let margin_vault = margin_vault_ata(margin, mint);
    let mut accounts = vanna_credit_layer::accounts::UserBorrow {
        authority: *authority,
        protocol_config,
        margin_account: *margin,
        asset_config,
        reserve,
        debt_position,
        mint: *mint,
        reserve_vault,
        margin_vault,
        token_program: anchor_spl::token::ID,
        associated_token_program: anchor_spl::associated_token::ID,
        system_program: anchor_lang::system_program::ID,
    }
    .to_account_metas(None);
    accounts.extend_from_slice(remaining);
    Instruction {
        program_id: vanna_credit_layer::ID,
        accounts,
        data: vanna_credit_layer::instruction::UserBorrow { assets, max_debt_shares, tokens }.data(),
    }
}

pub fn ix_user_repay_from_margin(authority: &Pubkey, margin: &Pubkey, mint: &Pubkey, max_assets: u64, repay_all: bool) -> Instruction {
    let (asset_config, _) = asset_config_pda(mint);
    let (reserve, _) = reserve_pda(mint);
    let (debt_position, _) = debt_position_pda(margin, &reserve);
    let margin_vault = margin_vault_ata(margin, mint);
    let reserve_vault = get_associated_token_address(&reserve, mint);
    Instruction {
        program_id: vanna_credit_layer::ID,
        accounts: vanna_credit_layer::accounts::UserRepayFromMargin {
            authority: *authority,
            margin_account: *margin,
            asset_config,
            reserve,
            debt_position,
            mint: *mint,
            margin_vault,
            reserve_vault,
            token_program: anchor_spl::token::ID,
        }
        .to_account_metas(None),
        data: vanna_credit_layer::instruction::UserRepayFromMargin { max_assets, repay_all }.data(),
    }
}

pub fn ix_user_withdraw_collateral(
    authority: &Pubkey,
    margin: &Pubkey,
    mint: &Pubkey,
    amount: u64,
    min_health_factor_wad: u128,
    remaining: &[AccountMeta],
) -> Instruction {
    ix_user_withdraw_collateral_with(authority, margin, mint, &anchor_spl::token::ID, amount, min_health_factor_wad, remaining)
}

pub fn ix_user_withdraw_collateral_with(
    authority: &Pubkey,
    margin: &Pubkey,
    mint: &Pubkey,
    token_program: &Pubkey,
    amount: u64,
    min_health_factor_wad: u128,
    remaining: &[AccountMeta],
) -> Instruction {
    ix_user_withdraw_collateral_listed(authority, margin, mint, token_program, amount, min_health_factor_wad, remaining, vanna_credit_layer::constants::ALL_TOKENS)
}

#[allow(clippy::too_many_arguments)]
pub fn ix_user_withdraw_collateral_listed(
    authority: &Pubkey,
    margin: &Pubkey,
    mint: &Pubkey,
    token_program: &Pubkey,
    amount: u64,
    min_health_factor_wad: u128,
    remaining: &[AccountMeta],
    tokens: u8,
) -> Instruction {
    let (protocol_config, _) = protocol_config_pda();
    let (asset_config, _) = asset_config_pda(mint);
    let margin_vault = margin_vault_ata_with(margin, mint, token_program);
    let destination_token_account = ata_for(authority, mint, token_program);
    let mut accounts = vanna_credit_layer::accounts::UserWithdrawCollateral {
        authority: *authority,
        protocol_config,
        margin_account: *margin,
        asset_config,
        mint: *mint,
        destination_token_account,
        margin_vault,
        token_program: *token_program,
    }
    .to_account_metas(None);
    accounts.extend_from_slice(remaining);
    Instruction {
        program_id: vanna_credit_layer::ID,
        accounts,
        data: vanna_credit_layer::instruction::UserWithdrawCollateral { amount, min_health_factor_wad, tokens }.data(),
    }
}

/// A 1.4M compute unit limit: what a close-out of a full margin may use.
pub fn compute_budget() -> Instruction {
    let mut data = vec![2u8];
    data.extend_from_slice(&1_400_000u32.to_le_bytes());
    Instruction { program_id: COMPUTE_BUDGET_PROGRAM, accounts: vec![], data }
}

pub const COMPUTE_BUDGET_PROGRAM: Pubkey = Pubkey::new_from_array([
    3, 6, 70, 111, 229, 33, 23, 50, 255, 236, 173, 186, 114, 195, 155, 231, 188, 140, 229, 187, 197, 247, 18, 107, 44, 67, 155,
    58, 64, 0, 0, 0,
]);

/// `public_liquidate` with the accounts as given: the margin's position `groups` (as `held_groups` lists them,
/// with vaults, reserves and debt positions writable), the `settlement` accounts the close-out looks up, and the oracle.
pub fn ix_public_liquidate(liquidator: &Pubkey, margin: &Pubkey, groups: &[AccountMeta], settlement: &[AccountMeta], oracles: &[Pubkey]) -> Instruction {
    let mut accounts = vanna_credit_layer::accounts::PublicLiquidate {
        liquidator: *liquidator,
        protocol_config: protocol_config_pda().0,
        margin_account: *margin,
        event_authority: event_authority(),
        program: vanna_credit_layer::ID,
    }
    .to_account_metas(None);
    accounts.extend_from_slice(groups);
    accounts.extend_from_slice(settlement);
    accounts.extend(oracle_segment(oracles));
    Instruction {
        program_id: vanna_credit_layer::ID,
        accounts,
        data: vanna_credit_layer::instruction::PublicLiquidate { settlement_len: settlement.len() as u8 }.data(),
    }
}

/// The position groups a close-out of `authority`'s margin passes: `held_groups`, with each token vault, reserve and
/// debt position writable.
pub fn close_out_groups(svm: &LiteSVM, authority: &Pubkey, mints: &[Pubkey]) -> Vec<AccountMeta> {
    let (margin, _) = margin_pda(authority);
    let registered = registered_assets(svm, mints);
    let mut writable: Vec<Pubkey> = registered.iter().map(|(mint, asset)| margin_vault_ata_with(&margin, mint, &asset.token_program)).collect();
    for (mint, _) in &registered {
        let reserve = reserve_pda(mint).0;
        writable.extend([reserve, debt_position_pda(&margin, &reserve).0]);
    }
    held_groups(svm, authority, mints)
        .into_iter()
        .map(|meta| match writable.contains(&meta.pubkey) {
            true => AccountMeta::new(meta.pubkey, false),
            false => meta,
        })
        .collect()
}

/// The settlement accounts a close-out of `authority`'s margin by `liquidator` needs, from what the chain holds now:
/// for every held token with a balance, its mint, token program and the liquidator's account; for every debt, its
/// mint, token program, the liquidator's account and the reserve's vault. Each account once.
pub fn close_out_accounts(svm: &LiteSVM, liquidator: &Pubkey, authority: &Pubkey, mints: &[Pubkey]) -> Vec<AccountMeta> {
    let (margin_key, _) = margin_pda(authority);
    let margin = fetch_margin(svm, authority);
    let held = margin.held_tokens();
    let registered = registered_assets(svm, mints);
    let mut metas: Vec<AccountMeta> = Vec::new();
    let mut add = |meta: AccountMeta| {
        if !metas.iter().any(|m| m.pubkey == meta.pubkey) {
            metas.push(meta);
        }
    };
    for index in fetch_protocol_config(svm).allowed_token_indexes().filter(|index| held.holds(*index)) {
        let Some((mint, asset)) = registered.iter().find(|(_, asset)| asset.asset_index == index) else { continue };
        let vault = margin_vault_ata_with(&margin_key, mint, &asset.token_program);
        if svm.get_account(&vault).is_some_and(|a| a.data.len() >= 72) && token_balance(svm, &vault) > 0 {
            add(AccountMeta::new_readonly(*mint, false));
            add(AccountMeta::new_readonly(asset.token_program, false));
            add(AccountMeta::new(get_associated_token_address_with_program_id(liquidator, mint, &asset.token_program), false));
        }
    }
    for index in margin.active_debt_indexes() {
        let (mint, asset) = registered.iter().find(|(_, asset)| asset.asset_index == index).expect("a debt's mint").clone();
        add(AccountMeta::new_readonly(mint, false));
        add(AccountMeta::new_readonly(asset.token_program, false));
        add(AccountMeta::new(get_associated_token_address_with_program_id(liquidator, &mint, &asset.token_program), false));
        add(AccountMeta::new(fetch_reserve(svm, &mint).liquidity_vault, false));
    }
    metas
}

/// A complete close-out of `authority`'s margin: a 1.4M compute budget, the liquidator's token accounts for every token
/// it will receive or repay (created if missing), then `public_liquidate`.
pub fn close_out_ixs(svm: &LiteSVM, liquidator: &Pubkey, authority: &Pubkey, mints: &[Pubkey], oracles: &[Pubkey]) -> Vec<Instruction> {
    let (margin, _) = margin_pda(authority);
    let registered = registered_assets(svm, mints);
    let groups = close_out_groups(svm, authority, mints);
    let settlement = close_out_accounts(svm, liquidator, authority, mints);
    let mut ixs = vec![compute_budget()];
    for (mint, asset) in &registered {
        let own = get_associated_token_address_with_program_id(liquidator, mint, &asset.token_program);
        if settlement.iter().any(|meta| meta.pubkey == own) {
            ixs.push(ix_create_vault(liquidator, liquidator, mint, &asset.token_program));
        }
    }
    ixs.push(ix_public_liquidate(liquidator, &margin, &groups, &settlement, oracles));
    ixs
}

pub use anchor_spl::associated_token::get_associated_token_address_with_program_id;

pub fn cpi_events<E: anchor_lang::Event + anchor_lang::AnchorDeserialize + anchor_lang::Discriminator>(
    meta: &litesvm::types::TransactionMetadata,
) -> Vec<E> {
    let tag = anchor_lang::event::EVENT_IX_TAG_LE;
    meta.inner_instructions
        .iter()
        .flatten()
        .map(|inner| inner.instruction.data.as_slice())
        .filter(|data| data.starts_with(tag) && data[tag.len()..].starts_with(E::DISCRIMINATOR))
        .map(|data| E::try_from_slice(&data[tag.len() + E::DISCRIMINATOR.len()..]).unwrap())
        .collect()
}

pub fn cpi_event<E: anchor_lang::Event + anchor_lang::AnchorDeserialize + anchor_lang::Discriminator>(
    meta: &litesvm::types::TransactionMetadata,
) -> E {
    cpi_events(meta).pop().expect("event not emitted")
}

pub fn ix_admin_register_integration(admin: &Pubkey, payer: &Pubkey, target_program: &Pubkey, validator: Pubkey) -> Instruction {
    let (protocol_config, _) = protocol_config_pda();
    Instruction {
        program_id: vanna_credit_layer::ID,
        accounts: vanna_credit_layer::accounts::AdminRegisterIntegration {
            admin: *admin,
            payer: *payer,
            protocol_config,
            target_program: *target_program,
            validator,
            integration: integration_pda(target_program),
            system_program: anchor_lang::system_program::ID,
        }
        .to_account_metas(None),
        data: vanna_credit_layer::instruction::AdminRegisterIntegration {}.data(),
    }
}

pub fn ix_admin_set_integration_enabled(admin: &Pubkey, target_program: &Pubkey, enabled: bool) -> Instruction {
    ix_update_config(admin, ConfigUpdate::IntegrationEnabled { enabled }, None, None, Some(integration_pda(target_program)), None)
}

pub fn ix_margin_execute(
    authority: &Pubkey,
    target_program: &Pubkey,
    data: Vec<u8>,
    cpi_accounts: &[AccountMeta],
    rest: &[AccountMeta],
) -> Instruction {
    ix_margin_execute_listed(authority, target_program, data, cpi_accounts, rest, vanna_credit_layer::constants::ALL_TOKENS)
}

#[allow(clippy::too_many_arguments)]
pub fn ix_margin_execute_listed(
    authority: &Pubkey,
    target_program: &Pubkey,
    data: Vec<u8>,
    cpi_accounts: &[AccountMeta],
    rest: &[AccountMeta],
    tokens: u8,
) -> Instruction {
    let (protocol_config, _) = protocol_config_pda();
    let (margin, _) = margin_pda(authority);
    let mut accounts = vanna_credit_layer::accounts::MarginExecute {
        authority: *authority,
        protocol_config,
        margin_account: margin,
        integration: integration_pda(target_program),
        target_program: *target_program,
        validator: VALIDATOR,
        event_authority: event_authority(),
        program: vanna_credit_layer::ID,
    }
    .to_account_metas(None);
    accounts.extend_from_slice(cpi_accounts);
    accounts.extend_from_slice(rest);
    Instruction {
        program_id: vanna_credit_layer::ID,
        accounts,
        data: vanna_credit_layer::instruction::MarginExecute { data, call_account_count: cpi_accounts.len() as u16, tokens }.data(),
    }
}

pub fn ix_create_vault(payer: &Pubkey, margin: &Pubkey, mint: &Pubkey, token_program: &Pubkey) -> Instruction {
    spl_associated_token_account::instruction::create_associated_token_account_idempotent(payer, margin, mint, token_program)
}

pub fn margin_groups(svm: &LiteSVM, authority: &Pubkey, mints: &[Pubkey]) -> Vec<AccountMeta> {
    health_groups(svm, authority, mints, None, None)
}

pub fn health_groups(
    svm: &LiteSVM,
    authority: &Pubkey,
    mints: &[Pubkey],
    named_token: Option<&Pubkey>,
    named_debt: Option<&Pubkey>,
) -> Vec<AccountMeta> {
    groups_where(svm, authority, mints, named_token, named_debt, |_, _| true).0
}

/// The groups a liquidation or write-off passes (`Tokens::Held`): the tokens the margin holds, then the debts, as
/// `health_groups`.
pub fn held_groups(svm: &LiteSVM, authority: &Pubkey, mints: &[Pubkey]) -> Vec<AccountMeta> {
    let margin = fetch_margin(svm, authority);
    let held = margin.held_tokens();
    let registered = registered_assets(svm, mints);
    let index_of = |mint: &Pubkey| registered.iter().find(|(m, _)| m == mint).map(|(_, asset)| asset.asset_index);
    groups_where(svm, authority, mints, None, None, |mint, _| index_of(mint).is_some_and(|index| held.holds(index))).0
}

pub fn listed_groups(
    svm: &LiteSVM,
    authority: &Pubkey,
    mints: &[Pubkey],
    named_token: Option<&Pubkey>,
    named_debt: Option<&Pubkey>,
    include: &[Pubkey],
) -> (Vec<AccountMeta>, u8) {
    groups_where(svm, authority, mints, named_token, named_debt, |mint, vault| {
        include.contains(mint) || svm.get_account(vault).is_some_and(|a| a.data.len() >= 72 && token_balance(svm, vault) > 0)
    })
}

fn groups_where(
    svm: &LiteSVM,
    authority: &Pubkey,
    mints: &[Pubkey],
    named_token: Option<&Pubkey>,
    named_debt: Option<&Pubkey>,
    listed: impl Fn(&Pubkey, &Pubkey) -> bool,
) -> (Vec<AccountMeta>, u8) {
    let (margin_key, _) = margin_pda(authority);
    let margin = fetch_margin(svm, authority);
    let registered = registered_assets(svm, mints);
    let mint_of = |index: u16| registered.iter().find(|(_, asset)| asset.asset_index == index).expect("mint of an asset").clone();
    let mut groups = Vec::new();
    let mut tokens = 0u8;
    for index in fetch_protocol_config(svm).allowed_token_indexes() {
        let (mint, asset) = mint_of(index);
        let vault = margin_vault_ata_with(&margin_key, &mint, &asset.token_program);
        if Some(&mint) != named_token && listed(&mint, &vault) {
            groups.extend(collateral_group_with(&mint, &asset.token_program, &margin_key));
            tokens += 1;
        }
    }
    for index in margin.active_debt_indexes() {
        let (mint, _) = mint_of(index);
        if Some(&mint) != named_debt {
            groups.extend(debt_group_metas(&mint, &margin_key));
        }
    }
    (groups, tokens)
}

fn registered_assets(svm: &LiteSVM, mints: &[Pubkey]) -> Vec<(Pubkey, AssetConfig)> {
    mints
        .iter()
        .filter(|mint| svm.get_account(&asset_config_pda(mint).0).is_some())
        .map(|mint| (*mint, fetch_asset_config(svm, mint)))
        .collect()
}

pub fn collateral_group_metas(mint: &Pubkey, margin: &Pubkey) -> Vec<AccountMeta> {
    collateral_group_with(mint, &anchor_spl::token::ID, margin)
}

pub fn collateral_group_with(mint: &Pubkey, token_program: &Pubkey, margin: &Pubkey) -> Vec<AccountMeta> {
    vec![
        AccountMeta::new_readonly(asset_config_pda(mint).0, false),
        AccountMeta::new_readonly(margin_vault_ata_with(margin, mint, token_program), false),
    ]
}

pub fn debt_group_metas(mint: &Pubkey, margin: &Pubkey) -> Vec<AccountMeta> {
    let (asset_config, _) = asset_config_pda(mint);
    let (reserve, _) = reserve_pda(mint);
    let (debt_position, _) = debt_position_pda(margin, &reserve);
    vec![
        AccountMeta::new_readonly(asset_config, false),
        AccountMeta::new_readonly(reserve, false),
        AccountMeta::new_readonly(debt_position, false),
    ]
}

pub fn with_oracles(mut groups: Vec<AccountMeta>, oracles: &[Pubkey]) -> Vec<AccountMeta> {
    groups.extend(oracle_segment(oracles));
    groups
}

pub fn agent_segment(program: &Pubkey, accounts: &[Pubkey]) -> Vec<AccountMeta> {
    let mut metas = vec![AccountMeta::new_readonly(*program, false)];
    metas.extend(oracle_metas(accounts));
    metas
}

pub fn oracle_segment(oracles: &[Pubkey]) -> Vec<AccountMeta> {
    let accounts: Vec<Pubkey> = std::iter::once(price_book()).chain(oracles.iter().copied()).collect();
    agent_segment(&ORACLE, &accounts)
}

fn fetch<T: AccountDeserialize>(svm: &LiteSVM, pubkey: &Pubkey) -> T {
    let data = svm.get_account(pubkey).expect("account missing").data;
    T::try_deserialize(&mut data.as_slice()).unwrap()
}

pub fn fetch_protocol_config(svm: &LiteSVM) -> ProtocolConfig {
    fetch(svm, &protocol_config_pda().0)
}

pub fn fetch_asset_config(svm: &LiteSVM, mint: &Pubkey) -> AssetConfig {
    fetch(svm, &asset_config_pda(mint).0)
}

pub fn fetch_reserve(svm: &LiteSVM, mint: &Pubkey) -> Reserve {
    fetch(svm, &reserve_pda(mint).0)
}

pub fn fetch_integration(svm: &LiteSVM, program_id: &Pubkey) -> Integration {
    fetch(svm, &integration_pda(program_id))
}

/// A pool's accounting holds together: its vault holds at least the cash it counts, borrow shares and borrowed
/// assets are zero together, fees never exceed the pool, and every share token minted is a share it counts.
pub fn reserve_invariants(reserve: &Reserve, raw_vault_amount: u64, share_mint_supply: u64) -> std::result::Result<(), &'static str> {
    if raw_vault_amount < reserve.accounted_liquidity_assets {
        return Err("the vault holds less than the pool counts as cash");
    }
    if (reserve.total_borrow_shares == 0) != (reserve.total_borrow_assets == 0) {
        return Err("borrow shares and borrowed assets disagree on zero");
    }
    if u128::from(reserve.accrued_protocol_fees) > u128::from(reserve.accounted_liquidity_assets) + u128::from(reserve.total_borrow_assets) {
        return Err("fees exceed the pool");
    }
    if share_mint_supply > reserve.total_supply_shares {
        return Err("more share tokens than counted shares");
    }
    Ok(())
}

pub fn fetch_margin(svm: &LiteSVM, authority: &Pubkey) -> MarginAccount {
    fetch(svm, &margin_pda(authority).0)
}

pub fn fetch_debt_position(svm: &LiteSVM, margin: &Pubkey, mint: &Pubkey) -> DebtPosition {
    fetch(svm, &debt_position_pda(margin, &reserve_pda(mint).0).0)
}
