use crate::common::mainnet::gunzip;
use crate::common::*;
use crate::env::*;
use anchor_lang::prelude::*;
use anchor_lang::solana_program::instruction::{AccountMeta, Instruction};
use anchor_lang::{InstructionData, ToAccountMetas};
use litesvm::types::TransactionResult;
use solana_account::Account as SvmAccount;
use solana_keypair::Keypair;
use solana_signer::Signer as SvmSigner;
use vanna_credit_layer::errors::VannaError;

pub const EVIL: Pubkey = Pubkey::new_from_array([0xEEu8; 32]);
const POOL_SEED: &[u8] = b"pool";

const SELECTOR: u8 = 0xEE;
const SPEND: u8 = 0;
const SWAP: u8 = 1;
const OVERSPEND: u8 = 2;
const APPROVE: u8 = 3;
const SET_CLOSE_AUTHORITY: u8 = 4;
const SET_OWNER: u8 = 5;
const CLOSE_RECEIVED: u8 = 6;
const DRAIN_RECEIVED: u8 = 7;
const REENTER: u8 = 8;
const DEBIT_MARGIN_LAMPORTS: u8 = 9;
const WRITE_MARGIN_DATA: u8 = 10;
const SYSTEM_TRANSFER_FROM_MARGIN: u8 = 11;
const ASSIGN_MARGIN: u8 = 12;
const NOTHING: u8 = 13;
const BURN: u8 = 14;
const SPEND_THEN_RETURN: u8 = 15;

/// The hostile program again, as the validator of its own calls: it answers every ordinary call (action under 100)
/// with the permit a validator gives a call of this shape (the margin signs at 0, pays at most the call's amount from
/// the vault at 1 and receives into the vault at 2), so the core's own checks are what stand against each attack.
pub const EVIL_VALIDATOR: Pubkey = Pubkey::new_from_array([0xECu8; 32]);

pub fn evil_elf() -> Vec<u8> {
    gunzip(include_bytes!("../fixtures/audit/hostile.so.gz"))
}

fn call_data(amount: u64, action: u8) -> Vec<u8> {
    let mut data = vec![SELECTOR];
    data.extend_from_slice(&amount.to_le_bytes());
    data.push(action);
    data
}

fn pool() -> Pubkey {
    Pubkey::find_program_address(&[POOL_SEED], &EVIL).0
}

struct Attack {
    env: Env,
    user: Keypair,
    margin: Pubkey,
    sol_vault: Pubkey,
    usdc_vault: Pubkey,
    sink: Pubkey,
}

fn attack_setup(debt: u64) -> Attack {
    let mut env = setup();
    env.svm.add_program(EVIL, &evil_elf()).unwrap();
    env.svm.add_program(EVIL_VALIDATOR, &evil_elf()).unwrap();
    let a = env.admin.pubkey();
    env.admin_send(&[ix_admin_register_integration(&a, &a, &EVIL, EVIL_VALIDATOR)]).unwrap();
    let (user, margin) = env.user();
    let (sol, usdc) = (env.sol, env.usdc);
    env.deposit(&user, &sol, 10 * SOL).unwrap();
    let vault_ix = ix_create_vault(&user.pubkey(), &margin, &usdc, &anchor_spl::token::ID);
    send(&mut env.svm, &user, &[vault_ix], &[]).unwrap();
    if debt > 0 {
        env.borrow(&user, &usdc, debt).unwrap();
    }
    let attacker = funded_keypair(&mut env.svm);
    let sink = env.give(&attacker.pubkey(), &sol, 0);
    Attack { sol_vault: margin_vault_ata(&margin, &sol), usdc_vault: margin_vault_ata(&margin, &usdc), env, user, margin, sink }
}

impl Attack {
    fn accounts(&self, extra: &[AccountMeta]) -> Vec<AccountMeta> {
        let mut accounts = vec![
            AccountMeta::new(self.margin, false),
            AccountMeta::new(self.sol_vault, false),
            AccountMeta::new(self.usdc_vault, false),
            AccountMeta::new(self.sink, false),
            AccountMeta::new_readonly(anchor_spl::token::ID, false),
        ];
        accounts.extend_from_slice(extra);
        accounts
    }

    fn execute_with(&mut self, data: Vec<u8>, cpi: Vec<AccountMeta>) -> TransactionResult {
        let u = self.user.pubkey();
        let rest = with_oracles(self.env.groups(&u), &self.env.oracles());
        let mut ix = ix_margin_execute(&u, &EVIL, data, &cpi, &rest);
        with_swapped_validator(&mut ix, &EVIL_VALIDATOR);
        let user = self.user.insecure_clone();
        send(&mut self.env.svm, &user, &[ix], &[])
    }

    fn execute(&mut self, amount: u64, action: u8) -> TransactionResult {
        let cpi = self.accounts(&[]);
        self.execute_with(call_data(amount, action), cpi)
    }

    fn balances(&self) -> (u64, u64, u64) {
        (token_balance(&self.env.svm, &self.sol_vault), token_balance(&self.env.svm, &self.usdc_vault), token_balance(&self.env.svm, &self.sink))
    }
}

#[test]
fn an_honest_swap_moves_exactly_what_it_named_and_keeps_the_margin_healthy() {
    let mut attack = attack_setup(500 * USDC);
    let usdc = attack.env.usdc;
    let pool_usdc = attack.env.give(&pool(), &usdc, 1_000 * USDC);
    let sol = attack.env.sol;
    attack.sink = attack.env.give(&pool(), &sol, 0);
    let cpi = attack.accounts(&[AccountMeta::new(pool_usdc, false), AccountMeta::new_readonly(pool(), false)]);
    let before = attack.balances();
    attack.execute_with(call_data(SOL, SWAP), cpi).expect("spend one SOL, receive one USDC unit per unit");
    let after = attack.balances();
    assert_eq!(before.0 - after.0, SOL);
    assert_eq!(after.1 - before.1, SOL.min(1_000 * USDC));
}

#[test]
fn the_core_stops_a_call_that_spends_more_than_it_named() {
    let mut attack = attack_setup(0);
    let before = attack.balances();
    assert_vanna_error(attack.execute(SOL, OVERSPEND), VannaError::SpendLimitExceeded);
    assert_eq!(attack.balances(), before);
}

#[test]
fn a_call_that_returns_part_of_what_it_took_is_measured_on_the_net_amount() {
    let mut attack = attack_setup(0);
    let sol = attack.env.sol;
    attack.sink = attack.env.give(&pool(), &sol, 0);
    let cpi = attack.accounts(&[AccountMeta::new_readonly(pool(), false)]);
    let before = attack.balances();
    attack.execute_with(call_data(SOL, SPEND_THEN_RETURN), cpi).expect("net spend equals the cap");
    assert_eq!(before.0 - attack.balances().0, SOL);
}

#[test]
fn a_delegate_close_authority_or_new_owner_on_a_vault_is_refused() {
    for action in [APPROVE, SET_CLOSE_AUTHORITY, SET_OWNER] {
        let mut attack = attack_setup(0);
        assert_vanna_error(attack.execute(SOL, action), VannaError::InvalidCallResult);
        let vault = attack.env.svm.get_account(&attack.sol_vault).unwrap();
        assert_eq!(&vault.data[32..64], attack.margin.as_ref(), "the owner is still the margin");
        assert_eq!(&vault.data[72..76], &[0u8; 4], "no delegate");
    }
}

#[test]
fn closing_or_draining_the_receiving_vault_is_refused() {
    let mut attack = attack_setup(100 * USDC);
    let usdc = attack.env.usdc;
    let thief = funded_keypair(&mut attack.env.svm);
    attack.sink = attack.env.give(&thief.pubkey(), &usdc, 0);
    let refused = attack.execute(USDC, DRAIN_RECEIVED);
    assert_vanna_error(refused, VannaError::InvalidCallResult);
    assert_eq!(token_balance(&attack.env.svm, &attack.usdc_vault), 100 * USDC, "the vault kept every token");

    let mut empty = attack_setup(0);
    assert!(empty.execute(1, CLOSE_RECEIVED).is_err(), "a closed vault fails the check after the call");
    assert!(empty.env.svm.get_account(&empty.usdc_vault).is_some(), "and the vault still exists");
}

#[test]
fn an_external_program_cannot_call_back_into_vanna() {
    let mut attack = attack_setup(0);
    let failure = failure_text(attack.execute(SOL, REENTER));
    assert!(failure.contains("Unknown program") || failure.contains("MissingAccount"), "the runtime has no way to reach the core: {failure}");

    let cpi = attack.accounts(&[AccountMeta::new_readonly(vanna_credit_layer::ID, false)]);
    assert_vanna_error(attack.execute_with(call_data(SOL, REENTER), cpi), VannaError::InvalidCallAccounts);
}

#[test]
fn an_external_program_cannot_take_the_margins_lamports_or_change_its_data() {
    for action in [DEBIT_MARGIN_LAMPORTS, WRITE_MARGIN_DATA, SYSTEM_TRANSFER_FROM_MARGIN, ASSIGN_MARGIN] {
        let mut attack = attack_setup(0);
        let before = attack.env.svm.get_account(&attack.margin).unwrap();
        let cpi = attack.accounts(&[AccountMeta::new_readonly(anchor_lang::system_program::ID, false)]);
        assert!(attack.execute_with(call_data(1_000, action), cpi).is_err(), "action {action} must fail");
        let after = attack.env.svm.get_account(&attack.margin).unwrap();
        assert_eq!((after.lamports, after.owner, after.data), (before.lamports, before.owner, before.data), "action {action}");
    }
}

#[test]
fn protected_accounts_cannot_be_handed_to_an_external_call() {
    let mut attack = attack_setup(100 * USDC);
    let usdc = attack.env.usdc;
    let core_owned = [reserve_pda(&usdc).0, protocol_config_pda().0, asset_config_pda(&usdc).0, debt_position_pda(&attack.margin, &reserve_pda(&usdc).0).0];
    for key in core_owned {
        let cpi = attack.accounts(&[AccountMeta::new_readonly(key, false)]);
        assert_vanna_error(attack.execute_with(call_data(1, NOTHING), cpi), VannaError::InvalidCallAccounts);
    }
    let cpi = attack.accounts(&[AccountMeta::new_readonly(attack.user.pubkey(), false)]);
    assert_vanna_error(attack.execute_with(call_data(1, NOTHING), cpi), VannaError::InvalidCallAccounts);
}

fn side_token_account(attack: &mut Attack, program: Pubkey, len: usize, kind: u8, owner: Pubkey) -> Pubkey {
    let key = Pubkey::new_unique();
    let mut data = vec![0u8; len];
    data[..32].copy_from_slice(attack.env.sol.as_ref());
    data[32..64].copy_from_slice(owner.as_ref());
    data[108] = 1;
    if len > 165 {
        data[165] = kind;
    }
    let lamports = attack.env.svm.minimum_balance_for_rent_exemption(len);
    attack.env.svm.set_account(key, SvmAccount { lamports, data, owner: program, executable: false, rent_epoch: 0 }).unwrap();
    key
}

#[test]
fn a_token_account_of_the_margin_that_the_permit_does_not_name_cannot_enter_the_call() {
    let mut attack = attack_setup(0);
    let margin = attack.margin;
    let classic = side_token_account(&mut attack, anchor_spl::token::ID, 165, 0, margin);
    let plain_2022 = side_token_account(&mut attack, TOKEN_2022, 165, 0, margin);
    let with_extensions = side_token_account(&mut attack, TOKEN_2022, 200, 2, margin);
    for key in [classic, plain_2022, with_extensions] {
        let cpi = attack.accounts(&[AccountMeta::new(key, false)]);
        assert_vanna_error(attack.execute_with(call_data(1, NOTHING), cpi), VannaError::InvalidCallAccounts);
    }
    let not_margins = side_token_account(&mut attack, anchor_spl::token::ID, 165, 0, Pubkey::new_unique());
    let cpi = attack.accounts(&[AccountMeta::new(not_margins, false)]);
    attack.execute_with(call_data(1, NOTHING), cpi).expect("someone else's token account is not protected");
    let mint_like = side_token_account(&mut attack, TOKEN_2022, 200, 1, margin);
    let cpi = attack.accounts(&[AccountMeta::new_readonly(mint_like, false)]);
    attack.execute_with(call_data(1, NOTHING), cpi).expect("a Token-2022 mint is not a token account");
}

#[test]
fn value_cannot_be_hidden_in_a_side_token_account_of_the_margin() {
    let mut attack = attack_setup(500 * USDC);
    let (sol, margin) = (attack.env.sol, attack.margin);
    let side = side_token_account(&mut attack, anchor_spl::token::ID, 165, 0, margin);
    attack.sink = side;
    assert_vanna_error(attack.execute(SOL, SPEND), VannaError::InvalidCallAccounts);
    assert_eq!(token_balance(&attack.env.svm, &margin_vault_ata(&margin, &sol)), 10 * SOL);
}

#[test]
fn the_margin_must_be_in_the_signer_slot_the_permit_names() {
    let mut attack = attack_setup(0);
    let mut cpi = attack.accounts(&[]);
    cpi[0] = AccountMeta::new(Pubkey::new_unique(), false);
    assert_vanna_error(attack.execute_with(call_data(1, NOTHING), cpi), VannaError::InvalidCallAccounts);
}

#[test]
fn another_margins_vault_cannot_be_spent_through_my_margin() {
    let mut attack = attack_setup(0);
    let (victim, victim_margin) = attack.env.user();
    let sol = attack.env.sol;
    attack.env.deposit(&victim, &sol, 5 * SOL).unwrap();
    let mut cpi = attack.accounts(&[]);
    cpi[1] = AccountMeta::new(margin_vault_ata(&victim_margin, &sol), false);
    let failure = attack.execute_with(call_data(SOL, SPEND), cpi);
    assert!(failure.is_err());
    assert_eq!(token_balance(&attack.env.svm, &margin_vault_ata(&victim_margin, &sol)), 5 * SOL);
}

#[test]
fn the_same_vault_cannot_be_both_spent_and_received() {
    let mut attack = attack_setup(0);
    let mut cpi = attack.accounts(&[]);
    cpi[2] = cpi[1].clone();
    assert_vanna_error(attack.execute_with(call_data(1, NOTHING), cpi), VannaError::InvalidAgentAnswer);
}

#[test]
fn spent_and_received_vaults_must_be_allowed_tokens() {
    let mut attack = attack_setup(0);
    let a = attack.env.admin.pubkey();
    let admin = attack.env.admin.insecure_clone();
    let junk = create_mint(&mut attack.env.svm, &admin, &a, 6);
    let margin = attack.margin;
    let vault_ix = ix_create_vault(&a, &margin, &junk, &anchor_spl::token::ID);
    send(&mut attack.env.svm, &admin, &[vault_ix], &[]).unwrap();
    let junk_vault = margin_vault_ata(&margin, &junk);
    let mut cpi = attack.accounts(&[]);
    cpi[2] = AccountMeta::new(junk_vault, false);
    assert_vanna_error(attack.execute_with(call_data(SOL, SPEND), cpi.clone()), VannaError::AssetNotCollateralEnabled);
    cpi[2] = AccountMeta::new(attack.usdc_vault, false);
    cpi[1] = AccountMeta::new(junk_vault, false);
    assert_vanna_error(attack.execute_with(call_data(SOL, SPEND), cpi), VannaError::AssetNotCollateralEnabled);
}

#[test]
fn a_call_can_never_take_more_than_the_excess_above_the_health_line() {
    let mut attack = attack_setup(0);
    let (usdc, _sol) = (attack.env.usdc, attack.env.sol);
    attack.env.borrow(&attack.user.insecure_clone(), &usdc, 1_000 * USDC).unwrap();
    let u = attack.user.pubkey();
    attack.env.withdraw(&attack.user.insecure_clone(), &usdc, 1_000 * USDC).unwrap();
    assert_eq!(fetch_margin(&attack.env.svm, &u).debt_count, 1);

    let debt_value = attack.env.debt(&attack.margin, &usdc) as u128 * 1_000;
    let needed_value = debt_value * u128::from(BORROW_LINE_BPS) / u128::from(borrow_weight_bps()) + 1;
    let sol_price_nano = 200u128;
    let needed_lamports = (needed_value / sol_price_nano + 1) as u64;
    let spendable = 10 * SOL - needed_lamports;
    assert_vanna_error(attack.execute(spendable + 10_000, SPEND), VannaError::HealthFactorTooLow);
    attack.execute(spendable - 10_000, SPEND).expect("up to the line");
    let left = token_balance(&attack.env.svm, &attack.sol_vault);
    assert!(left >= needed_lamports, "what backs the debt stays: {left}");
    assert_vanna_error(attack.execute(20_000, SPEND), VannaError::HealthFactorTooLow);
}

#[test]
fn burning_a_vault_inside_the_cap_is_still_bounded_by_health() {
    let mut attack = attack_setup(1_000 * USDC);
    let sol = attack.env.sol;
    let cpi = attack.accounts(&[AccountMeta::new(sol, false)]);
    let before = attack.balances();
    assert_vanna_error(attack.execute_with(call_data(9 * SOL + 900_000_000, BURN), cpi), VannaError::HealthFactorTooLow);
    assert_eq!(attack.balances(), before);
}

#[test]
fn a_disabled_integration_stops_every_call() {
    let mut attack = attack_setup(0);
    let a = attack.env.admin.pubkey();
    attack.env.admin_send(&[ix_admin_set_integration_enabled(&a, &EVIL, false)]).unwrap();
    assert_vanna_error(attack.execute(1, SPEND), VannaError::IntegrationDisabled);
    attack.env.admin_send(&[ix_admin_set_integration_enabled(&a, &EVIL, true)]).unwrap();
    attack.execute(1, SPEND).expect("enabled again");
}

/// Vanna's validator knows Jupiter, Kamino and Perena only: a program registered with it but without a module of its
/// own gets no call through, whatever the call.
#[test]
fn the_validator_refuses_every_call_to_a_program_it_has_no_module_for() {
    let mut attack = attack_setup(0);
    patch_account::<vanna_credit_layer::state::Integration>(&mut attack.env.svm, &integration_pda(&EVIL), |integration| integration.validator = VALIDATOR);
    let u = attack.user.pubkey();
    let rest = with_oracles(attack.env.groups(&u), &attack.env.oracles());
    let ix = ix_margin_execute(&u, &EVIL, call_data(1, SPEND), &attack.accounts(&[]), &rest);
    let user = attack.user.insecure_clone();
    let before = attack.balances();
    assert_custom_error(send(&mut attack.env.svm, &user, &[ix], &[]), vanna_validator::ValidatorError::UnknownProgram.into());
    assert_eq!(attack.balances(), before);
}

fn with_swapped_validator(ix: &mut Instruction, replacement: &Pubkey) {
    let at = ix.accounts.iter().position(|meta| meta.pubkey == VALIDATOR).expect("validator account");
    ix.accounts[at].pubkey = *replacement;
}

#[test]
fn an_unregistered_validator_or_target_is_refused() {
    let mut attack = attack_setup(0);
    let u = attack.user.pubkey();
    let rest = with_oracles(attack.env.groups(&u), &attack.env.oracles());
    let cpi = attack.accounts(&[]);
    let mut ix = ix_margin_execute(&u, &EVIL, call_data(1, NOTHING), &cpi, &rest);
    with_swapped_validator(&mut ix, &EVIL);
    let user = attack.user.insecure_clone();
    assert_vanna_error(send(&mut attack.env.svm, &user, &[ix], &[]), VannaError::InvalidAgentAccounts);

    let other = Pubkey::new_from_array([0xEDu8; 32]);
    attack.env.svm.add_program(other, &evil_elf()).unwrap();
    let ix = ix_margin_execute(&u, &other, call_data(1, NOTHING), &cpi, &rest);
    assert!(send(&mut attack.env.svm, &user, &[ix], &[]).is_err(), "a program with no integration account is refused");
}

pub const EVIL_KEY_FOR_ADMIN_TESTS: Pubkey = Pubkey::new_from_array([0xE3u8; 32]);

pub const LYING_ORACLE: Pubkey = Pubkey::new_from_array([0xEAu8; 32]);
pub const LYING_VALIDATOR: Pubkey = Pubkey::new_from_array([0xEBu8; 32]);

struct Lying {
    env: Env,
    user: Keypair,
    margin: Pubkey,
    token: Pubkey,
}

fn lying_oracle_setup() -> Lying {
    let mut env = setup();
    env.svm.add_program(LYING_ORACLE, &evil_elf()).unwrap();
    let a = env.admin.pubkey();
    let admin = env.admin.insecure_clone();
    let token = create_mint(&mut env.svm, &admin, &a, 6);
    let feed = env.usdc_price;
    let oracle = pyth_oracle(&USDC_FEED, 3_600, 1_000);
    let register = [
        ix_set_price_source(&a, &token, oracle, &[]),
        ix_register_token_with(&a, &a, &token, &anchor_spl::token::ID, &[feed], UNCAPPED, true, true),
    ];
    send(&mut env.svm, &admin, &register, &[]).unwrap();
    // The asset values through the lying oracle, as if it had been registered with it.
    patch_account::<vanna_credit_layer::state::AssetConfig>(&mut env.svm, &asset_config_pda(&token).0, |asset| asset.oracle = LYING_ORACLE);
    let (user, margin) = env.user();
    Lying { env, user, margin, token }
}

impl Lying {
    fn borrow_with_token_amount(&mut self, amount: u64) -> TransactionResult {
        let (token, usdc, u, margin) = (self.token, self.env.usdc, self.user.pubkey(), self.margin);
        let user = self.user.insecure_clone();
        self.env.give(&u, &token, amount);
        send(&mut self.env.svm, &user, &[ix_user_deposit_collateral(&u, &margin, &token, amount)], &[]).unwrap();
        let mints = [usdc, self.env.sol, token];
        let groups = health_groups(&self.env.svm, &u, &mints, Some(&usdc), Some(&usdc));
        let mut rest = with_oracles(groups, &[self.env.sol_price, self.env.usdc_price]);
        rest.push(AccountMeta::new_readonly(LYING_ORACLE, false));
        let ix = ix_user_borrow(&u, &margin, &usdc, USDC, u128::MAX, &rest);
        send(&mut self.env.svm, &user, &[ix], &[])
    }
}

#[test]
fn an_oracle_that_lies_about_the_shape_of_its_answer_is_refused() {
    for mode in 1..=5u64 {
        let mut lying = lying_oracle_setup();
        assert_vanna_error(lying.borrow_with_token_amount(1_000_000_000 + mode), VannaError::InvalidAgentAnswer);
    }
    let mut lying = lying_oracle_setup();
    lying.borrow_with_token_amount(1_000_000_000).expect("the same oracle answering honestly works");
}

struct Reviewed {
    attack: Attack,
}

fn lying_validator_setup(debt: u64) -> Reviewed {
    let mut attack = attack_setup(debt);
    attack.env.svm.add_program(LYING_VALIDATOR, &evil_elf()).unwrap();
    // The integration is reviewed by the lying validator, as if it had been registered with it.
    patch_account::<vanna_credit_layer::state::Integration>(&mut attack.env.svm, &integration_pda(&EVIL), |integration| integration.validator = LYING_VALIDATOR);
    Reviewed { attack }
}

impl Reviewed {
    fn execute(&mut self, amount: u64, action: u8) -> TransactionResult {
        let u = self.attack.user.pubkey();
        let mut rest = with_oracles(self.attack.env.groups(&u), &self.attack.env.oracles());
        rest.push(AccountMeta::new_readonly(LYING_VALIDATOR, false));
        let cpi = self.attack.accounts(&[]);
        let data = call_data(amount, action);
        let (protocol_config, margin) = (protocol_config_pda().0, self.attack.margin);
        let mut accounts = vanna_credit_layer::accounts::MarginExecute {
            authority: u,
            protocol_config,
            margin_account: margin,
            integration: integration_pda(&EVIL),
            target_program: EVIL,
            validator: LYING_VALIDATOR,
            event_authority: event_authority(),
            program: vanna_credit_layer::ID,
        }
        .to_account_metas(None);
        accounts.extend_from_slice(&cpi);
        accounts.extend_from_slice(&rest);
        let ix = Instruction {
            program_id: vanna_credit_layer::ID,
            accounts,
            data: vanna_credit_layer::instruction::MarginExecute { data, call_account_count: cpi.len() as u16, tokens: vanna_credit_layer::constants::ALL_TOKENS }.data(),
        };
        let user = self.attack.user.insecure_clone();
        send(&mut self.attack.env.svm, &user, &[ix], &[])
    }
}

#[test]
fn even_a_hostile_validator_cannot_get_past_the_cores_own_checks() {
    let cases: [(u8, VannaError); 6] = [
        (100, VannaError::InvalidCallAccounts),
        (101, VannaError::InvalidAgentAnswer),
        (102, VannaError::InvalidAgentAnswer),
        (103, VannaError::InvalidAgentAnswer),
        (104, VannaError::InvalidCallAccounts),
        (105, VannaError::InvalidCallAccounts),
    ];
    for (action, error) in cases {
        let mut reviewed = lying_validator_setup(0);
        let before = reviewed.attack.balances();
        assert_vanna_error(reviewed.execute(SOL, action), error);
        assert_eq!(reviewed.attack.balances(), before, "action {action}");
    }
    let mut reviewed = lying_validator_setup(0);
    assert_vanna_error(reviewed.execute(SOL, 106), VannaError::InvalidAgentAnswer);
}

#[test]
fn a_hostile_validator_that_allows_a_full_drain_still_cannot_cross_the_health_line() {
    let mut reviewed = lying_validator_setup(1_000 * USDC);
    let (usdc, user) = (reviewed.attack.env.usdc, reviewed.attack.user.insecure_clone());
    reviewed.attack.env.withdraw(&user, &usdc, 1_000 * USDC).unwrap();
    let before = reviewed.attack.balances();
    assert_vanna_error(reviewed.execute(9 * SOL, 107), VannaError::HealthFactorTooLow);
    assert_eq!(reviewed.attack.balances(), before, "nothing left the margin");
    reviewed.execute(SOL, 107).expect("the excess above the line is the owner's to spend");
    assert_eq!(before.0 - reviewed.attack.balances().0, SOL);
}

#[test]
fn a_token_switched_off_counts_for_nothing_after_an_external_call() {
    let mut attack = attack_setup(1_000 * USDC);
    let (usdc, user, a, sol) = (attack.env.usdc, attack.user.insecure_clone(), attack.env.admin.pubkey(), attack.env.sol);
    attack.env.withdraw(&user, &usdc, 1_000 * USDC).unwrap();
    attack.execute(1, SPEND).expect("before the switch");
    attack.env.admin_send(&[ix_admin_update_asset_config(&a, &sol, UNCAPPED, false)]).unwrap();
    assert_vanna_error(attack.execute(1, SPEND), VannaError::HealthFactorTooLow);
}

/// Rewrites one of the core's accounts in place: a test sets up state no instruction would leave.
fn patch_account<T: anchor_lang::AccountSerialize + anchor_lang::AccountDeserialize>(svm: &mut litesvm::LiteSVM, key: &Pubkey, change: impl FnOnce(&mut T)) {
    let mut account = svm.get_account(key).expect("the account exists");
    let mut value = T::try_deserialize(&mut &account.data[..]).expect("the account decodes");
    change(&mut value);
    let size = account.data.len();
    account.data.clear();
    value.try_serialize(&mut account.data).unwrap();
    account.data.resize(size, 0);
    svm.set_account(*key, account).unwrap();
}

/// Freezes a token account in place, as its mint's freeze authority would: the account state byte becomes Frozen.
fn freeze(svm: &mut litesvm::LiteSVM, vault: &Pubkey) {
    const STATE: usize = 108;
    const FROZEN: u8 = 2;
    let mut account = svm.get_account(vault).expect("the vault exists");
    account.data[STATE] = FROZEN;
    svm.set_account(*vault, account).unwrap();
}

#[test]
fn a_frozen_vault_counts_for_nothing_after_a_call_but_keeps_its_slot() {
    // No debt: the call goes through, and the frozen vault, which still holds its 10 SOL, is not released as empty.
    let mut attack = attack_setup(0);
    freeze(&mut attack.env.svm, &attack.sol_vault);
    attack.execute(1, NOTHING).expect("a call that moves nothing");
    let sol_index = fetch_asset_config(&attack.env.svm, &attack.env.sol).asset_index;
    let margin = fetch_margin(&attack.env.svm, &attack.user.pubkey());
    assert!(margin.held_tokens().holds(sol_index), "the frozen SOL keeps its slot");
    assert_eq!(attack.balances().0, 10 * SOL);

    // 500 USDC borrowed against 10 SOL ($2,000): with the SOL frozen, only the borrowed USDC counts, 500 / 500, under
    // the borrow line.
    let mut attack = attack_setup(500 * USDC);
    attack.execute(1, NOTHING).expect("healthy while the SOL counts");
    freeze(&mut attack.env.svm, &attack.sol_vault);
    assert_vanna_error(attack.execute(1, NOTHING), VannaError::HealthFactorTooLow);
}
