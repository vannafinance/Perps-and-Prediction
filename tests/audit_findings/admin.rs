use crate::common::*;
use crate::env::*;
use anchor_lang::prelude::*;
use anchor_spl::token_2022::spl_token_2022;
use serde_json::Value;
use solana_keypair::Keypair;
use solana_signer::Signer as SvmSigner;
use solana_system_interface::instruction::create_account;
use spl_token_2022::extension::ExtensionType;

const MAINNET: &str = include_str!("../../scripts/config/mainnet.json");

fn names(value: &Value, keep: impl Fn(&Value) -> bool) -> Vec<String> {
    let mut names: Vec<String> = value.as_object().unwrap().iter().filter(|(_, v)| keep(v)).map(|(k, _)| k.clone()).collect();
    names.sort();
    names
}

#[test]
fn a01_the_mainnet_config_accepts_the_issuer_controls_its_mints_really_have() {
    let config: Value = serde_json::from_str(MAINNET).unwrap();
    // These live mints carry issuer controls (a freeze authority, or the xStocks' Token-2022 extensions); deploy.ts
    // refuses each with IssuerControlsNotAccepted unless the config accepts them. check-config reads the live mints.
    for name in ["usdc", "usdt", "cbbtc", "nvdax", "spcxx", "gldx"] {
        assert_eq!(config["assets"][name]["acceptIssuerControls"].as_bool(), Some(true), "A-01: {name} has issuer controls");
    }
}

#[test]
fn the_mainnet_config_lists_exactly_the_launch_markets() {
    let config: Value = serde_json::from_str(MAINNET).unwrap();
    let assets = &config["assets"];
    let deposited = |a: &Value| a["collateral"].as_bool() == Some(true) && a["deposit"].as_bool() != Some(false);
    assert_eq!(names(assets, deposited), ["cbbtc", "gldx", "jitosol", "jupsol", "nvdax", "skr", "spcxx", "usdc", "usdt", "wsol"], "only these are deposited as collateral");
    let receipts = |a: &Value| a["collateral"].as_bool() == Some(true) && a["deposit"].as_bool() == Some(false);
    assert_eq!(names(assets, receipts), ["ksol", "kusdc", "kusdt", "usdstar", "usdstarj"], "farm receipts count, but only arrive through the farms");
    // An asset is borrowable exactly when it has a pool, whose status switches borrowing: there is no per-asset flag.
    assert_eq!(names(&config["pools"], |_| true), ["skr", "usdc", "usdt", "wsol"], "the Earn pools, the only borrowable assets");
    assert!(names(assets, |a| a.get("borrow").is_some()).is_empty(), "no asset carries a borrow flag");
    let mut integrations: Vec<&str> = config["integrations"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    integrations.sort();
    assert_eq!(integrations, ["jupiter", "kamino", "perena"], "Jupiter swaps, Kamino and Perena farms: no Titan");
    assert!(config.get("venues").is_none(), "no perp or options venue");
    assert_eq!(config["protocol"]["maxTokensPerMargin"].as_u64(), Some(6), "the token limit stays on: it bounds a close-out");
}

#[test]
fn a01_a_mint_with_a_freeze_authority_really_is_refused_without_acceptance() {
    let mut env = setup();
    let admin = env.admin.insecure_clone();
    let a = admin.pubkey();
    let mint = Keypair::new();
    let rent = env.svm.minimum_balance_for_rent_exemption(82);
    let ixs = [
        create_account(&a, &mint.pubkey(), rent, 82, &spl_token_interface::ID),
        spl_token_interface::instruction::initialize_mint2(&spl_token_interface::ID, &mint.pubkey(), &a, Some(&a), 6).unwrap(),
    ];
    send(&mut env.svm, &admin, &ixs, &[&mint]).unwrap();
    let mint = mint.pubkey();
    let feed = env.usdc_price;
    let oracle = pyth_oracle(&USDC_FEED, 3_600, 1_000);
    let refused = [
        ix_set_price_source(&a, &mint, oracle, &[]),
        ix_register_token_with(&a, &a, &mint, &anchor_spl::token::ID, &[feed], UNCAPPED, true, false),
    ];
    assert_vanna_error(send(&mut env.svm, &admin, &refused, &[]), vanna_credit_layer::errors::VannaError::IssuerControlsNotAccepted);
}

#[test]
fn a02_a_token_2022_mint_cannot_be_registered_under_the_classic_program() {
    let mut env = setup();
    let admin = env.admin.insecure_clone();
    let a = admin.pubkey();
    let mint = Keypair::new();
    let len = ExtensionType::try_calculate_account_len::<spl_token_2022::state::Mint>(&[ExtensionType::NonTransferable]).unwrap();
    let rent = env.svm.minimum_balance_for_rent_exemption(len);
    let ixs = [
        create_account(&a, &mint.pubkey(), rent, len as u64, &TOKEN_2022),
        spl_token_2022::instruction::initialize_non_transferable_mint(&TOKEN_2022, &mint.pubkey()).unwrap(),
        spl_token_2022::instruction::initialize_mint2(&TOKEN_2022, &mint.pubkey(), &a, None, 6).unwrap(),
    ];
    send(&mut env.svm, &admin, &ixs, &[&mint]).unwrap();
    let mint = mint.pubkey();
    let feed = env.usdc_price;
    let oracle = pyth_oracle(&USDC_FEED, 3_600, 1_000);
    let register = [
        ix_set_price_source(&a, &mint, oracle, &[]),
        ix_register_token_with(&a, &a, &mint, &anchor_spl::token::ID, &[feed], UNCAPPED, true, false),
    ];
    let registered = send(&mut env.svm, &admin, &register, &[]);
    let delist = env.admin_send(&[ix_admin_set_token_allowed(&a, &mint, false)]);
    assert!(
        registered.is_err(),
        "A-02: a non-transferable Token-2022 mint passed screening because the admin named the classic program. It is now an unusable allowed token, and taking it off the list fails too: {}",
        delist.err().map_or("delist worked".to_string(), |f| format!("{:?}", f.err))
    );
}

#[test]
fn a03_an_immutable_program_cannot_be_initialized_by_a_stranger() {
    let mut svm = setup_svm();
    let stranger = funded_keypair(&mut svm);
    let key = program_data_address();
    let account = svm.get_account(&key).expect("program data");
    assert_eq!(account.data[12], 0, "this deployment has no upgrade authority");
    let s = stranger.pubkey();
    let res = send(&mut svm, &stranger, &[ix_initialize_protocol(&s, &s, &s, 8)], &[]);
    assert!(res.is_err(), "A-03: with no upgrade authority any wallet can initialize and become admin and treasury; safe only if initialization always happens before the program is made immutable");
}
