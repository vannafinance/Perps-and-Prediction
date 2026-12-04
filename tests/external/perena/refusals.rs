use crate::common::perena::*;
use crate::common::*;
use crate::env::*;
use anchor_lang::prelude::*;
use solana_signer::Signer as SvmSigner;
use vanna_credit_layer::errors::VannaError;
use vanna_validator::ValidatorError;

const REQUEST_JUNIOR_WITHDRAW: [u8; 8] = [163, 114, 93, 2, 82, 47, 70, 253];
const CRANK_NAV: [u8; 8] = [39, 40, 95, 96, 225, 149, 78, 141];

#[test]
fn only_instant_deposits_and_withdrawals_are_allowed() {
    let mut env = setup();
    let (user, margin) = env.user_with_usdc(1_000 * USDC);
    env.junior_deposit(&user, 500 * USDC).unwrap();
    let queued = perena_tranche_data(REQUEST_JUNIOR_WITHDRAW, 0, 100 * SHARE);
    let res = env.execute(&user, queued, &perena_tranche_withdraw_accounts(&margin));
    assert_custom_error(res, ValidatorError::CallNotAllowed.into());
    let res = env.execute(&user, CRANK_NAV.to_vec(), &perena_vault_accounts(&margin));
    assert_custom_error(res, ValidatorError::CallNotAllowed.into());
}

#[test]
fn only_the_junior_tranche_is_allowed() {
    let mut env = setup();
    let (user, margin) = env.user_with_usdc(1_000 * USDC);
    let senior = perena_tranche_data(EXECUTE_TRANCHE_DEPOSIT, SENIOR, 100 * USDC);
    let res = env.execute(&user, senior, &perena_tranche_deposit_accounts(&margin));
    assert_custom_error(res, ValidatorError::CallNotAllowed.into());
}

#[test]
fn malformed_calls_are_refused() {
    let mut env = setup();
    let (user, margin) = env.user_with_usdc(1_000 * USDC);
    let accounts = perena_vault_accounts(&margin);
    let res = env.execute(&user, perena_data(EXECUTE_DEPOSIT, 100 * USDC), &accounts[..12]);
    assert_custom_error(res, ValidatorError::WrongAccountCount.into());
    let res = env.execute(&user, perena_data(EXECUTE_DEPOSIT, 0), &accounts);
    assert_custom_error(res, ValidatorError::ZeroAmount.into());
    let mut long = perena_data(EXECUTE_DEPOSIT, 100 * USDC);
    long.push(0);
    assert_custom_error(env.execute(&user, long, &accounts), ValidatorError::CallNotAllowed.into());
}

#[test]
fn shares_must_land_in_an_allowed_token_vault() {
    let mut env = setup();
    let (user, _) = env.user_with_usdc(1_000 * USDC);
    let a = env.admin.pubkey();
    let admin = env.admin.insecure_clone();
    send(&mut env.svm, &admin, &[ix_admin_set_token_allowed(&a, &USD_STAR, false)], &[]).unwrap();
    assert_vanna_error(env.deposit(&user, 100 * USDC), VannaError::AssetNotCollateralEnabled);
}

#[test]
fn another_margins_usdc_cannot_be_spent() {
    let mut env = setup();
    let (_, victim_margin) = env.user_with_usdc(1_000 * USDC);
    let (attacker, attacker_margin) = env.user_with_usdc(10 * USDC);
    let mut accounts = perena_vault_accounts(&attacker_margin);
    accounts[6].pubkey = margin_vault_ata(&victim_margin, &PERENA_USDC);
    let res = env.execute(&attacker, perena_data(EXECUTE_DEPOSIT, 500 * USDC), &accounts);
    assert_vanna_error(res, VannaError::InvalidCallAccounts);
    assert_eq!(env.balance(&victim_margin, &PERENA_USDC), 1_000 * USDC);
}
