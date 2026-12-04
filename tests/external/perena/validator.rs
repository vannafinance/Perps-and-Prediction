use crate::common::perena::*;
use anchor_lang::prelude::Pubkey;
use vanna_credit_layer::interface::CallPermit;
use vanna_validator::perena::{permit_for, TRANCHE_STATE, USD_STAR_VAULT};
use vanna_validator::ValidatorError;

fn accounts(count: usize) -> Vec<Pubkey> {
    let mut accounts: Vec<Pubkey> = (0..count).map(|_| Pubkey::new_unique()).collect();
    accounts[1] = PERENA_VAULT;
    accounts[3] = PERENA_TRANCHE_STATE;
    accounts
}

fn permit(spent: u16, received: u16, amount: u64) -> CallPermit {
    CallPermit { margin_indexes: vec![0], tokens_in: vec![received], tokens_out: vec![spent], max_spent: vec![amount] }
}

fn refused(data: Vec<u8>, accounts: Vec<Pubkey>, error: ValidatorError) {
    assert_eq!(permit_for(&data, &accounts).unwrap_err(), error.into());
}

#[test]
fn the_validator_knows_perenas_program_vault_and_tranche() {
    assert_eq!(vanna_validator::perena::PERENA, PERENA);
    assert_eq!((USD_STAR_VAULT, TRANCHE_STATE), (PERENA_VAULT, PERENA_TRANCHE_STATE));
}

#[test]
fn usd_star_deposits_pay_usdc_and_withdrawals_pay_usd_star() {
    assert_eq!(permit_for(&perena_data(EXECUTE_DEPOSIT, 50), &accounts(13)).unwrap(), permit(6, 10, 50));
    assert_eq!(permit_for(&perena_data(EXECUTE_WITHDRAW, 50), &accounts(13)).unwrap(), permit(10, 6, 50));
}

#[test]
fn the_junior_tranche_pays_usdc_in_and_junior_shares_out() {
    assert_eq!(permit_for(&perena_tranche_data(EXECUTE_TRANCHE_DEPOSIT, JUNIOR, 70), &accounts(15)).unwrap(), permit(6, 10, 70));
    assert_eq!(permit_for(&perena_tranche_data(EXECUTE_TRANCHE_WITHDRAW, JUNIOR, 70), &accounts(13)).unwrap(), permit(8, 6, 70));
}

#[test]
fn refuses_the_senior_tranche_other_vaults_and_malformed_calls() {
    refused(perena_tranche_data(EXECUTE_TRANCHE_DEPOSIT, SENIOR, 70), accounts(15), ValidatorError::CallNotAllowed);
    refused(perena_tranche_data(EXECUTE_TRANCHE_WITHDRAW, SENIOR, 70), accounts(13), ValidatorError::CallNotAllowed);
    let mut other_vault = accounts(13);
    other_vault[1] = Pubkey::new_unique();
    refused(perena_data(EXECUTE_DEPOSIT, 50), other_vault, ValidatorError::InvalidCallAccounts);
    let mut other_tranche = accounts(15);
    other_tranche[3] = Pubkey::new_unique();
    refused(perena_tranche_data(EXECUTE_TRANCHE_DEPOSIT, JUNIOR, 70), other_tranche, ValidatorError::InvalidCallAccounts);
    refused(perena_data(EXECUTE_DEPOSIT, 50), accounts(14), ValidatorError::WrongAccountCount);
    refused(perena_tranche_data(EXECUTE_TRANCHE_DEPOSIT, JUNIOR, 70), accounts(13), ValidatorError::WrongAccountCount);
    refused(perena_data(EXECUTE_TRANCHE_DEPOSIT, 70), accounts(15), ValidatorError::CallNotAllowed);
    refused(perena_data(EXECUTE_WITHDRAW, 0), accounts(13), ValidatorError::ZeroAmount);
    refused(perena_data([1, 2, 3, 4, 5, 6, 7, 8], 50), accounts(13), ValidatorError::CallNotAllowed);
    refused(vec![247, 103], accounts(13), ValidatorError::CallNotAllowed);
}
