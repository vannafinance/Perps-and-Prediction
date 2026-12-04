use super::mainnet::{gunzip, load_accounts, set_unix_timestamp};
use super::*;
use anchor_lang::solana_program::instruction::AccountMeta;
use litesvm::LiteSVM;

include!("../fixtures/perena/snapshot.rs");

pub use vanna_oracle::perena::PERENA;
#[allow(unused_imports)]
pub const EXECUTE_DEPOSIT: [u8; 8] = [247, 103, 46, 184, 88, 188, 56, 46];
pub const EXECUTE_WITHDRAW: [u8; 8] = [255, 93, 15, 141, 187, 94, 246, 162];
pub const EXECUTE_TRANCHE_DEPOSIT: [u8; 8] = [231, 224, 46, 207, 175, 45, 77, 148];
pub const EXECUTE_TRANCHE_WITHDRAW: [u8; 8] = [240, 82, 254, 246, 177, 29, 57, 126];
pub const JUNIOR: u8 = 0;

pub const PERENA_UNIX_TIMESTAMP: i64 = SNAPSHOT_UNIX_TIMESTAMP;
pub const PERENA_VAULT: Pubkey = pubkey!("ECJGrTZ6QYMEwiEAnL4oReWF126uc22e9Lojy9qyCjHT");
pub const PERENA_VAULT_ORACLE: Pubkey = pubkey!("2YH9QB7qmEBgekeXH4C36L2dwMPfLdoPi5DDxeTi1kyP");
pub const PERENA_TRANCHE_STATE: Pubkey = pubkey!("FbsiAonbNrC3EKWMrZxx9iSc5Q7e7zSAkro4tD8dQQJS");
pub const PERENA_FEE_VAULT: Pubkey = pubkey!("EAf7PeuCxhMN9gEhE1Gagmj28krmu3wEqCLMbqpSTVqg");
pub const USD_STAR: Pubkey = pubkey!("star9agSpjiFe3M49B3RniVU4CMBBEK3Qnaqn3RGiFM");
pub const USD_STAR_JUNIOR: Pubkey = pubkey!("3AJYCjrhKitmBd8tRUurPA5dGHCAQh6A8L9DkuSC37Rm");
pub const PERENA_USDC: Pubkey = pubkey!("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v");
pub const SENIOR: u8 = 1;

macro_rules! perena_fixture {
    ($key:literal) => {
        ($key, include_bytes!(concat!("../fixtures/perena/", $key, ".acct")).as_slice())
    };
}

const ACCOUNTS: [(&str, &[u8]); 9] = [
    perena_fixture!("ECJGrTZ6QYMEwiEAnL4oReWF126uc22e9Lojy9qyCjHT"),
    perena_fixture!("2YH9QB7qmEBgekeXH4C36L2dwMPfLdoPi5DDxeTi1kyP"),
    perena_fixture!("FbsiAonbNrC3EKWMrZxx9iSc5Q7e7zSAkro4tD8dQQJS"),
    perena_fixture!("EAf7PeuCxhMN9gEhE1Gagmj28krmu3wEqCLMbqpSTVqg"),
    perena_fixture!("EgewZEt58TFvMBKKXpfoCT2Vg7JBUAtXXLdzcgmMvh5U"),
    perena_fixture!("CSYjpGjrZZVUDshaCcMZYNB7JNnVHFwNFgzbUeFScSXj"),
    perena_fixture!("star9agSpjiFe3M49B3RniVU4CMBBEK3Qnaqn3RGiFM"),
    perena_fixture!("3AJYCjrhKitmBd8tRUurPA5dGHCAQh6A8L9DkuSC37Rm"),
    perena_fixture!("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v"),
];

const PERENA_ELF_GZ: &[u8] = include_bytes!("../fixtures/perena/perena.so.gz");

pub fn load_perena(svm: &mut LiteSVM) {
    add_perena(svm);
    set_unix_timestamp(svm, PERENA_UNIX_TIMESTAMP);
}

pub fn add_perena(svm: &mut LiteSVM) {
    svm.add_program(PERENA, &gunzip(PERENA_ELF_GZ)).unwrap();
    load_accounts(svm, &ACCOUNTS);
}

pub fn perena_oracle(account: &Pubkey) -> OracleConfig {
    OracleConfig { receipt_account: *account, receipt_program: PERENA, max_age_secs: 3_600, ..OracleConfig::default() }
}

fn token_account(owner: &Pubkey, mint: &Pubkey) -> Pubkey {
    get_associated_token_address(owner, mint)
}

fn base(user: &Pubkey, user_writable: bool) -> Vec<AccountMeta> {
    vec![
        if user_writable { AccountMeta::new(*user, false) } else { AccountMeta::new_readonly(*user, false) },
        AccountMeta::new(PERENA_VAULT, false),
        AccountMeta::new_readonly(PERENA_VAULT_ORACLE, false),
    ]
}

pub fn perena_vault_accounts(user: &Pubkey) -> Vec<AccountMeta> {
    let mut accounts = base(user, false);
    accounts.extend([
        AccountMeta::new_readonly(PERENA_TRANCHE_STATE, false),
        AccountMeta::new_readonly(PERENA_USDC, false),
        AccountMeta::new(USD_STAR, false),
        AccountMeta::new(token_account(user, &PERENA_USDC), false),
        AccountMeta::new(token_account(&PERENA_VAULT, &PERENA_USDC), false),
        AccountMeta::new(PERENA_FEE_VAULT, false),
        AccountMeta::new(token_account(&PERENA_FEE_VAULT, &PERENA_USDC), false),
        AccountMeta::new(token_account(user, &USD_STAR), false),
        AccountMeta::new_readonly(anchor_spl::token::ID, false),
        AccountMeta::new_readonly(anchor_spl::token::ID, false),
    ]);
    accounts
}

pub fn perena_tranche_deposit_accounts(user: &Pubkey) -> Vec<AccountMeta> {
    let mut accounts = base(user, true);
    accounts.extend([
        AccountMeta::new(PERENA_TRANCHE_STATE, false),
        AccountMeta::new_readonly(PERENA_USDC, false),
        AccountMeta::new(USD_STAR_JUNIOR, false),
        AccountMeta::new(token_account(user, &PERENA_USDC), false),
        AccountMeta::new(token_account(&PERENA_VAULT, &PERENA_USDC), false),
        AccountMeta::new(PERENA_FEE_VAULT, false),
        AccountMeta::new(token_account(&PERENA_FEE_VAULT, &PERENA_USDC), false),
        AccountMeta::new(token_account(user, &USD_STAR_JUNIOR), false),
        AccountMeta::new_readonly(anchor_spl::token::ID, false),
        AccountMeta::new_readonly(anchor_spl::token::ID, false),
        AccountMeta::new_readonly(anchor_spl::associated_token::ID, false),
        AccountMeta::new_readonly(anchor_lang::system_program::ID, false),
    ]);
    accounts
}

pub fn perena_tranche_withdraw_accounts(user: &Pubkey) -> Vec<AccountMeta> {
    let mut accounts = base(user, true);
    accounts.extend([
        AccountMeta::new(PERENA_TRANCHE_STATE, false),
        AccountMeta::new_readonly(PERENA_USDC, false),
        AccountMeta::new(USD_STAR_JUNIOR, false),
        AccountMeta::new(token_account(user, &PERENA_USDC), false),
        AccountMeta::new(token_account(&PERENA_VAULT, &PERENA_USDC), false),
        AccountMeta::new(token_account(user, &USD_STAR_JUNIOR), false),
        AccountMeta::new_readonly(anchor_spl::token::ID, false),
        AccountMeta::new_readonly(anchor_spl::token::ID, false),
        AccountMeta::new_readonly(anchor_spl::associated_token::ID, false),
        AccountMeta::new_readonly(anchor_lang::system_program::ID, false),
    ]);
    accounts
}

pub fn perena_data(selector: [u8; 8], amount: u64) -> Vec<u8> {
    let mut data = selector.to_vec();
    data.extend_from_slice(&amount.to_le_bytes());
    data
}

pub fn perena_tranche_data(selector: [u8; 8], kind: u8, amount: u64) -> Vec<u8> {
    let mut data = selector.to_vec();
    data.push(kind);
    data.extend_from_slice(&amount.to_le_bytes());
    data
}

pub fn perena_share_price(svm: &LiteSVM, mint: &Pubkey) -> u64 {
    use vanna_oracle::perena::*;
    let (account, at) = match *mint == USD_STAR {
        true => (PERENA_VAULT, VAULT_SHARE_PRICE),
        false => (PERENA_TRANCHE_STATE, TRANCHE_JUNIOR_SHARE_PRICE),
    };
    let data = svm.get_account(&account).unwrap().data;
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}

pub fn perena_usdc_price(svm: &LiteSVM) -> u64 {
    let data = svm.get_account(&PERENA_VAULT).unwrap().data;
    (0..12)
        .map(|k| 2_256 + 184 * k)
        .find(|at| data[*at..*at + 32] == PERENA_USDC.to_bytes())
        .map(|at| u64::from_le_bytes(data[at + 32..at + 40].try_into().unwrap()))
        .expect("USDC is a Perena holding")
}

pub fn set_perena_share_price(svm: &mut LiteSVM, mint: &Pubkey, price: u64, timestamp: i64) {
    use vanna_oracle::perena::*;
    // Perena stamps each share price with its update time too; the oracle reads only the settle time.
    const VAULT_PRICE_TS: usize = 1_592;
    const TRANCHE_JUNIOR_PRICE_TS: usize = 264;
    let (key, price_at, stamps) = match *mint == USD_STAR {
        true => (PERENA_VAULT, VAULT_SHARE_PRICE, [VAULT_PRICE_TS, VAULT_SETTLED_TS]),
        false => (PERENA_TRANCHE_STATE, TRANCHE_JUNIOR_SHARE_PRICE, [TRANCHE_JUNIOR_PRICE_TS, TRANCHE_SETTLED_TS]),
    };
    let mut account = svm.get_account(&key).unwrap();
    account.data[price_at..price_at + 8].copy_from_slice(&price.to_le_bytes());
    for at in stamps {
        account.data[at..at + 8].copy_from_slice(&timestamp.to_le_bytes());
    }
    svm.set_account(key, account).unwrap();
}
