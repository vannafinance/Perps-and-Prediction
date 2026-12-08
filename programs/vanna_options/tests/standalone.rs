//! The options venue on its own, with no Vanna: its own admin (set by the program's upgrade authority, handed
//! over in two steps), and a wallet that trades directly. Vanna margins use the same program through Vanna's
//! integration (tested in the Vanna core repo).
//!
//! Needs the program built first: `anchor build` (loads target/deploy/vanna_options.so).
use anchor_lang::prelude::*;
use anchor_lang::solana_program::instruction::Instruction;
use anchor_lang::{AccountDeserialize, InstructionData, ToAccountMetas};
use anchor_spl::associated_token::get_associated_token_address_with_program_id;
use litesvm::types::TransactionResult;
use litesvm::LiteSVM;
use solana_keypair::Keypair;
use solana_message::{Message, VersionedMessage};
use solana_program_pack::Pack;
use solana_signer::Signer;
use solana_transaction::versioned::VersionedTransaction;
use vanna_options::state::{Config, Limits, Position, Series, BUFFER_SEED, ESCROW_SEED, VENUE};
use vanna_options::OptionsError;

const UNIT: u64 = 1_000_000;
const DAY: i64 = 86_400;
const ETH: u8 = 0;
const ETH_FEED: [u8; 32] = [3u8; 32];
const STRIKE: u64 = 3_200 * UNIT;
const SPREAD: u64 = 200_000;
const TOKEN: Pubkey = anchor_spl::token::ID;

fn limits() -> Limits {
    Limits {
        open_paused: false,
        close_paused: false,
        intent_ttl_secs: 60,
        cutoff_secs: 3_600,
        max_intent_usdc: 10_000 * UNIT,
        hourly_open_usdc: 50_000 * UNIT,
        hourly_close_usdc: 50_000 * UNIT,
        settlement_band_bps: 200,
        settlement_window_secs: 600,
        settlement_fallback_secs: 86_400,
        spread_per_contract: SPREAD,
        mark_ttl_secs: 120,
        price_max_age_secs: 120,
        liquidation_discount_bps: 1_000,
        short_initial_bps: 2_500,
        short_maintenance_bps: 1_500,
    }
}

fn send(svm: &mut LiteSVM, payer: &Keypair, ixs: &[Instruction], extra: &[&Keypair]) -> TransactionResult {
    svm.expire_blockhash();
    let message = Message::new_with_blockhash(ixs, Some(&payer.pubkey()), &svm.latest_blockhash());
    let mut signers = vec![payer];
    signers.extend(extra.iter().copied().filter(|k| k.pubkey() != payer.pubkey()));
    svm.send_transaction(VersionedTransaction::try_new(VersionedMessage::Legacy(message), &signers).unwrap())
}

fn ix(accounts: impl ToAccountMetas, data: impl InstructionData) -> Instruction {
    Instruction { program_id: vanna_options::ID, accounts: accounts.to_account_metas(None), data: data.data() }
}

fn funded(svm: &mut LiteSVM) -> Keypair {
    let key = Keypair::new();
    svm.airdrop(&key.pubkey(), 10_000_000_000).unwrap();
    key
}

fn custom(code: u32) -> String {
    format!("Custom({code})")
}

fn fails_with(result: TransactionResult, error: OptionsError) {
    let failure = format!("{:?}", result.expect_err("should fail").err);
    let code = anchor_lang::error::ERROR_CODE_OFFSET + error as u32;
    assert!(failure.contains(&custom(code)), "expected {code}, got {failure}");
}

fn program_data() -> Pubkey {
    Pubkey::find_program_address(&[vanna_options::ID.as_ref()], &anchor_lang::solana_program::bpf_loader_upgradeable::ID).0
}

fn pda(seed: &[u8]) -> Pubkey {
    Pubkey::find_program_address(&[seed], &vanna_options::ID).0
}

fn usdc_of(owner: &Pubkey, mint: &Pubkey) -> Pubkey {
    get_associated_token_address_with_program_id(owner, mint, &TOKEN)
}

/// Writes `owner`'s USDC associated token account holding `amount`.
/// A verified Pyth update for ETH at `usd`, published now: fills paid from the buffer read spot from it.
fn set_eth(svm: &mut LiteSVM, usd: i64) -> Pubkey {
    use pyth_solana_receiver_sdk::price_update::{PriceFeedMessage, PriceUpdateV2, VerificationLevel};
    let now = svm.get_sysvar::<Clock>().unix_timestamp;
    let price = usd * 100_000_000;
    let price_message = PriceFeedMessage { feed_id: ETH_FEED, price, conf: 0, exponent: -8, publish_time: now, prev_publish_time: now - 1, ema_price: price, ema_conf: 0 };
    let update = PriceUpdateV2 { write_authority: Pubkey::new_unique(), verification_level: VerificationLevel::Full, price_message, posted_slot: 1 };
    let mut data = Vec::new();
    update.try_serialize(&mut data).unwrap();
    let key = vanna_options::state::feed_account(&ETH_FEED);
    let lamports = svm.minimum_balance_for_rent_exemption(data.len());
    svm.set_account(key, solana_account::Account { lamports, data, owner: pyth_solana_receiver_sdk::ID, executable: false, rent_epoch: 0 }).unwrap();
    key
}

fn set_usdc(svm: &mut LiteSVM, owner: &Pubkey, mint: &Pubkey, amount: u64) -> Pubkey {
    let key = usdc_of(owner, mint);
    let mut data = vec![0u8; spl_token_interface::state::Account::LEN];
    let state = spl_token_interface::state::Account { mint: *mint, owner: *owner, amount, state: spl_token_interface::state::AccountState::Initialized, ..Default::default() };
    state.pack_into_slice(&mut data);
    let lamports = svm.minimum_balance_for_rent_exemption(data.len());
    svm.set_account(key, solana_account::Account { lamports, data, owner: TOKEN, executable: false, rent_epoch: 0 }).unwrap();
    key
}

fn usdc_balance(svm: &LiteSVM, key: &Pubkey) -> u64 {
    spl_token_interface::state::Account::unpack(&svm.get_account(key).unwrap().data).unwrap().amount
}

struct Venue {
    svm: LiteSVM,
    deployer: Keypair,
    operator: Keypair,
    usdc: Pubkey,
    call: Pubkey,
}

impl Venue {
    fn config(&self) -> Config {
        Config::try_deserialize(&mut self.svm.get_account(&VENUE).unwrap().data.as_slice()).unwrap()
    }

    fn position(&self, owner: &Pubkey) -> Position {
        Position::try_deserialize(&mut self.svm.get_account(&Position::address(owner)).unwrap().data.as_slice()).unwrap()
    }

    fn set_limits(&mut self, admin: &Keypair) -> TransactionResult {
        let ix = ix(vanna_options::accounts::AdminConfig { admin: admin.pubkey(), config: VENUE }, vanna_options::instruction::SetLimits { limits: limits() });
        send(&mut self.svm, admin, &[ix], &[])
    }
}

/// The program deployed with `deployer` as its upgrade authority, nothing initialized.
fn deployed() -> (LiteSVM, Keypair) {
    let mut svm = LiteSVM::new();
    svm.add_program(vanna_options::ID, include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/deploy/vanna_options.so"))).unwrap();
    let deployer = funded(&mut svm);
    let mut account = svm.get_account(&program_data()).expect("program data");
    account.data[12] = 1;
    account.data[13..45].copy_from_slice(deployer.pubkey().as_ref());
    svm.set_account(program_data(), account).unwrap();
    (svm, deployer)
}

fn initialize_ix(admin: &Pubkey, usdc: &Pubkey, operator: &Pubkey) -> Instruction {
    ix(
        vanna_options::accounts::Initialize {
            admin: *admin,
            payer: *admin,
            program_data: program_data(),
            config: VENUE,
            usdc_mint: *usdc,
            escrow: pda(ESCROW_SEED),
            buffer: pda(BUFFER_SEED),
            token_program: TOKEN,
            system_program: anchor_lang::system_program::ID,
        },
        vanna_options::instruction::Initialize { operator: *operator, limits: limits() },
    )
}

/// A 6-decimal USDC mint written straight into the bank.
fn usdc_mint(svm: &mut LiteSVM, authority: &Pubkey) -> Pubkey {
    let key = Pubkey::new_unique();
    let mut data = vec![0u8; spl_token_interface::state::Mint::LEN];
    let mint = spl_token_interface::state::Mint { mint_authority: Some(*authority).into(), supply: 0, decimals: 6, is_initialized: true, freeze_authority: None.into() };
    mint.pack_into_slice(&mut data);
    let lamports = svm.minimum_balance_for_rent_exemption(data.len());
    svm.set_account(key, solana_account::Account { lamports, data, owner: TOKEN, executable: false, rent_epoch: 0 }).unwrap();
    key
}

/// Initialized by the upgrade authority, ETH listed, one call listed a week out, and a funded buffer.
fn venue() -> Venue {
    let (mut svm, deployer) = deployed();
    let operator = funded(&mut svm);
    let d = deployer.pubkey();
    let usdc = usdc_mint(&mut svm, &d);
    send(&mut svm, &deployer, &[initialize_ix(&d, &usdc, &operator.pubkey())], &[]).expect("initialized by the upgrade authority");
    let underlying = ix(
        vanna_options::accounts::AdminConfig { admin: d, config: VENUE },
        vanna_options::instruction::SetUnderlying { index: ETH, feed_id: ETH_FEED, max_confidence_bps: 200, listed: true },
    );
    send(&mut svm, &deployer, &[underlying], &[]).expect("ETH listed");
    let expiry = svm.get_sysvar::<Clock>().unix_timestamp + 7 * DAY;
    let call = Series::address(ETH, true, expiry, STRIKE);
    let list = ix(
        vanna_options::accounts::ListSeries { operator: operator.pubkey(), config: VENUE, series: call, system_program: anchor_lang::system_program::ID },
        vanna_options::instruction::ListSeries { underlying: ETH, is_call: true, expiry, strike: STRIKE, max_open_amount: 100 * UNIT },
    );
    send(&mut svm, &operator, &[list], &[]).expect("call listed");
    let source = set_usdc(&mut svm, &operator.pubkey(), &usdc, 50_000 * UNIT);
    let fund = ix(
        vanna_options::accounts::FundBuffer { funder: operator.pubkey(), config: VENUE, source, buffer: pda(BUFFER_SEED), usdc_mint: usdc, token_program: TOKEN },
        vanna_options::instruction::FundBuffer { amount: 50_000 * UNIT },
    );
    send(&mut svm, &operator, &[fund], &[]).expect("buffer funded");
    Venue { svm, deployer, operator, usdc, call }
}

#[test]
fn only_the_upgrade_authority_initializes_and_the_admin_hands_over_in_two_steps() {
    let (mut svm, deployer) = deployed();
    let stranger = funded(&mut svm);
    let usdc = usdc_mint(&mut svm, &deployer.pubkey());
    let operator = Pubkey::new_unique();
    fails_with(send(&mut svm, &stranger, &[initialize_ix(&stranger.pubkey(), &usdc, &operator)], &[]), OptionsError::Unauthorized);
    send(&mut svm, &deployer, &[initialize_ix(&deployer.pubkey(), &usdc, &operator)], &[]).expect("the upgrade authority initializes");

    let mut v = Venue { svm, deployer, operator: Keypair::new(), usdc, call: Pubkey::default() };
    assert_eq!(v.config().admin, v.deployer.pubkey());
    fails_with(v.set_limits(&stranger), OptionsError::Unauthorized);

    let next = funded(&mut v.svm);
    let deployer = v.deployer.insecure_clone();
    let propose = ix(vanna_options::accounts::AdminConfig { admin: deployer.pubkey(), config: VENUE }, vanna_options::instruction::ProposeAdmin { new_admin: next.pubkey() });
    send(&mut v.svm, &deployer, &[propose], &[]).expect("proposed");
    let accept = |by: &Keypair| ix(vanna_options::accounts::AcceptAdmin { pending_admin: by.pubkey(), config: VENUE }, vanna_options::instruction::AcceptAdmin {});
    fails_with(send(&mut v.svm, &stranger, &[accept(&stranger)], &[]), OptionsError::NotPendingAdmin);
    assert_eq!(v.config().admin, deployer.pubkey(), "nothing changes until the proposed admin accepts");
    send(&mut v.svm, &next, &[accept(&next)], &[]).expect("accepted");
    assert_eq!((v.config().admin, v.config().pending_admin), (next.pubkey(), Pubkey::default()));
    fails_with(v.set_limits(&deployer), OptionsError::Unauthorized);
    v.set_limits(&next).expect("the new admin sets limits");
}

#[test]
fn a_wallet_buys_and_sells_a_call_directly_with_no_vanna_margin() {
    let mut v = venue();
    let wallet = funded(&mut v.svm);
    let w = wallet.pubkey();
    let usdc = v.usdc;
    let call = v.call;
    let account = set_usdc(&mut v.svm, &w, &usdc, 1_000 * UNIT);
    let open = ix(
        vanna_options::accounts::OpenPosition { payer: w, margin: w, position: Position::address(&w), system_program: anchor_lang::system_program::ID },
        vanna_options::instruction::OpenPosition {},
    );
    send(&mut v.svm, &wallet, &[open], &[]).expect("a wallet opens its own options account");

    // Buy one call for at most 100: escrowed, then filled by the operator at 80 + the 0.20 spread.
    let submit = ix(
        vanna_options::accounts::SubmitOpen {
            margin: w,
            config: VENUE,
            series: call,
            position: Position::address(&w),
            margin_usdc: account,
            escrow: pda(ESCROW_SEED),
            usdc_mint: usdc,
            token_program: TOKEN,
        },
        vanna_options::instruction::SubmitOpen { amount: UNIT, max_usdc: 100 * UNIT, ttl_secs: 0 },
    );
    send(&mut v.svm, &wallet, &[submit], &[]).expect("submitted");
    assert_eq!(usdc_balance(&v.svm, &account), 900 * UNIT, "the limit is escrowed");

    let operator = v.operator.insecure_clone();
    let fill = ix(
        vanna_options::accounts::FillOpen {
            operator: operator.pubkey(),
            config: VENUE,
            series: call,
            position: Position::address(&w),
            margin_usdc: account,
            escrow: pda(ESCROW_SEED),
            buffer: pda(BUFFER_SEED),
            usdc_mint: usdc,
            token_program: TOKEN,
        },
        vanna_options::instruction::FillOpen { intent_id: 0, hedge_usdc: 80 * UNIT, hedge_ref: [1u8; 32] },
    );
    send(&mut v.svm, &operator, &[fill], &[]).expect("filled");
    assert_eq!(usdc_balance(&v.svm, &account), 1_000 * UNIT - 80 * UNIT - SPREAD, "paid the hedge plus the spread, the rest refunded");
    assert_eq!(v.position(&w).legs[0].amount, UNIT);

    // Sell it back at 70: credited 70 less the spread, from the buffer.
    let close = ix(
        vanna_options::accounts::SubmitClose { margin: w, config: VENUE, series: call, position: Position::address(&w) },
        vanna_options::instruction::SubmitClose { amount: UNIT, min_usdc: 0, ttl_secs: 0 },
    );
    send(&mut v.svm, &wallet, &[close], &[]).expect("close submitted");
    let price_update = set_eth(&mut v.svm, 3_000);
    let fill = ix(
        vanna_options::accounts::FillClose {
            operator: operator.pubkey(),
            config: VENUE,
            series: call,
            position: Position::address(&w),
            margin_usdc: account,
            buffer: pda(BUFFER_SEED),
            usdc_mint: usdc,
            token_program: TOKEN,
            price_update,
        },
        vanna_options::instruction::FillClose { intent_id: 1, hedge_usdc: 70 * UNIT, hedge_ref: [2u8; 32] },
    );
    send(&mut v.svm, &operator, &[fill], &[]).expect("close filled");
    assert_eq!(usdc_balance(&v.svm, &account), 1_000 * UNIT - 80 * UNIT - SPREAD + 70 * UNIT - SPREAD);
    assert!(!v.position(&w).is_open());
    assert_eq!(v.config().spread_earned, 2 * SPREAD);
}

#[test]
fn nobody_trades_with_another_owners_position() {
    let mut v = venue();
    let owner = funded(&mut v.svm);
    let thief = funded(&mut v.svm);
    let (o, t) = (owner.pubkey(), thief.pubkey());
    let usdc = v.usdc;
    let open = ix(
        vanna_options::accounts::OpenPosition { payer: o, margin: o, position: Position::address(&o), system_program: anchor_lang::system_program::ID },
        vanna_options::instruction::OpenPosition {},
    );
    send(&mut v.svm, &owner, &[open], &[]).unwrap();
    let thief_usdc = set_usdc(&mut v.svm, &t, &usdc, 1_000 * UNIT);
    // The thief signs as the owner of the owner's position: the position's address is derived from its owner.
    let submit = ix(
        vanna_options::accounts::SubmitOpen {
            margin: t,
            config: VENUE,
            series: v.call,
            position: Position::address(&o),
            margin_usdc: thief_usdc,
            escrow: pda(ESCROW_SEED),
            usdc_mint: usdc,
            token_program: TOKEN,
        },
        vanna_options::instruction::SubmitOpen { amount: UNIT, max_usdc: 100 * UNIT, ttl_secs: 0 },
    );
    let failure = format!("{:?}", send(&mut v.svm, &thief, &[submit], &[]).expect_err("refused").err);
    assert!(failure.contains(&custom(anchor_lang::error::ErrorCode::ConstraintSeeds as u32)), "{failure}");
    assert_eq!(v.position(&o).next_intent_id, 0);
}
