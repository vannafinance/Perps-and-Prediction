use crate::common::kamino::{DEPOSIT_RESERVE_LIQUIDITY, KLEND, MAIN_MARKET, REDEEM_RESERVE_COLLATERAL};
use anchor_lang::prelude::Pubkey;
use vanna_credit_layer::interface::CallPermit;
use vanna_validator::kamino::permit_for;
use vanna_validator::ValidatorError;

fn call(selector: [u8; 8], amount: u64) -> Vec<u8> {
    let mut data = selector.to_vec();
    data.extend_from_slice(&amount.to_le_bytes());
    data
}

/// Where each call names the market: 2 for a deposit, 1 for a redeem.
fn market_at(selector: [u8; 8]) -> usize {
    if selector == DEPOSIT_RESERVE_LIQUIDITY {
        2
    } else {
        1
    }
}

fn accounts(selector: [u8; 8], count: usize) -> Vec<Pubkey> {
    let mut accounts: Vec<Pubkey> = (0..count).map(|_| Pubkey::new_unique()).collect();
    if let Some(market) = accounts.get_mut(market_at(selector)) {
        *market = MAIN_MARKET;
    }
    accounts
}

fn permit() -> CallPermit {
    CallPermit { margin_indexes: vec![0], tokens_in: vec![8], tokens_out: vec![7], max_spent: vec![100] }
}

#[test]
fn the_validator_knows_kaminos_program_and_main_market() {
    assert_eq!(vanna_validator::kamino::KLEND, KLEND);
    assert_eq!(vanna_validator::kamino::MAIN_MARKET, MAIN_MARKET);
}

#[test]
fn supply_spends_liquidity_and_receives_ctokens() {
    let selector = DEPOSIT_RESERVE_LIQUIDITY;
    assert_eq!(permit_for(&call(selector, 100), &accounts(selector, 12)).unwrap(), permit());
}

#[test]
fn redeem_spends_ctokens_and_receives_liquidity() {
    let selector = REDEEM_RESERVE_COLLATERAL;
    assert_eq!(permit_for(&call(selector, 100), &accounts(selector, 12)).unwrap(), permit());
}

#[test]
fn refuses_other_instructions_and_malformed_calls() {
    let deposit = DEPOSIT_RESERVE_LIQUIDITY;
    let refused = |data: Vec<u8>, accounts: Vec<Pubkey>, error: ValidatorError| {
        assert_eq!(permit_for(&data, &accounts).unwrap_err(), error.into());
    };
    refused(call([121, 127, 18, 204, 73, 245, 225, 65], 100), accounts(deposit, 12), ValidatorError::CallNotAllowed);
    refused(deposit.to_vec(), accounts(deposit, 12), ValidatorError::CallNotAllowed);
    refused(vec![1, 2, 3], accounts(deposit, 12), ValidatorError::CallNotAllowed);
    refused([call(deposit, 100), vec![0]].concat(), accounts(deposit, 12), ValidatorError::CallNotAllowed);
    refused(call(deposit, 100), accounts(deposit, 11), ValidatorError::WrongAccountCount);
    refused(call(deposit, 100), accounts(deposit, 13), ValidatorError::WrongAccountCount);
    refused(call(deposit, 0), accounts(deposit, 12), ValidatorError::ZeroAmount);
}

#[test]
fn refuses_every_market_but_the_main_one() {
    for selector in [DEPOSIT_RESERVE_LIQUIDITY, REDEEM_RESERVE_COLLATERAL] {
        let mut other = accounts(selector, 12);
        other[market_at(selector)] = Pubkey::new_unique();
        assert_eq!(permit_for(&call(selector, 100), &other).unwrap_err(), ValidatorError::InvalidCallAccounts.into());
    }
}
