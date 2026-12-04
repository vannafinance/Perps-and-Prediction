use crate::common::*;
use crate::env::*;
use anchor_lang::prelude::*;
use anchor_lang::Space;
use litesvm::LiteSVM;
use solana_account::Account as SvmAccount;
use solana_keypair::Keypair;
use solana_message::{Message, VersionedMessage};
use solana_signer::Signer as SvmSigner;
use solana_system_interface::instruction::transfer as system_transfer;
use solana_transaction::versioned::VersionedTransaction;
use vanna_credit_layer::errors::VannaError;
use vanna_credit_layer::state::{AssetConfig, DebtPosition, Integration, MarginAccount, ProtocolConfig, Reserve};

fn account_of(svm: &LiteSVM, key: &Pubkey) -> SvmAccount {
    svm.get_account(key).unwrap_or_else(|| panic!("account {key} should exist"))
}

fn assert_exempt_owned_sized(svm: &LiteSVM, key: &Pubkey, owner: &Pubkey, len: usize, label: &str) {
    let account = account_of(svm, key);
    assert_eq!(account.owner, *owner, "{label}: owner");
    assert_eq!(account.data.len(), len, "{label}: size");
    assert!(account.lamports >= svm.minimum_balance_for_rent_exemption(len), "{label}: rent exempt");
}

fn sponsored_transaction(svm: &mut LiteSVM, payer: &Keypair, authority: &Keypair) -> VersionedTransaction {
    svm.expire_blockhash();
    let ix = ix_user_create_margin(&authority.pubkey(), &payer.pubkey());
    let message = Message::new_with_blockhash(&[ix], Some(&payer.pubkey()), &svm.latest_blockhash());
    VersionedTransaction::try_new(VersionedMessage::Legacy(message), &[payer, authority]).unwrap()
}

#[test]
fn every_account_the_protocol_creates_is_rent_exempt_correctly_owned_and_correctly_sized() {
    let mut env = setup();
    let (user, margin) = env.sol_borrower(10 * SOL, 500 * USDC);
    let (usdc, sol) = (env.usdc, env.sol);
    let target = Pubkey::new_from_array([0xABu8; 32]);
    env.svm.add_program(target, &crate::hostile_program::evil_elf()).unwrap();
    let a = env.admin.pubkey();
    env.admin_send(&[ix_admin_register_integration(&a, &a, &target, VALIDATOR)]).unwrap();

    let core = vanna_credit_layer::ID;
    let token = anchor_spl::token::ID;
    let svm = &env.svm;
    assert_exempt_owned_sized(svm, &protocol_config_pda().0, &core, 8 + ProtocolConfig::INIT_SPACE, "protocol config");
    assert_exempt_owned_sized(svm, &integration_pda(&target), &core, 8 + Integration::INIT_SPACE, "integration");
    assert_exempt_owned_sized(svm, &margin, &core, 8 + MarginAccount::INIT_SPACE, "margin");
    for mint in [usdc, sol] {
        let reserve = reserve_pda(&mint).0;
        assert_exempt_owned_sized(svm, &asset_config_pda(&mint).0, &core, 8 + AssetConfig::INIT_SPACE, "asset config");
        assert_exempt_owned_sized(svm, &reserve, &core, 8 + Reserve::INIT_SPACE, "reserve");
        assert_exempt_owned_sized(svm, &get_associated_token_address(&reserve, &mint), &token, 165, "pool vault");
        assert_exempt_owned_sized(svm, &share_mint_pda(&mint).0, &token, 82, "share mint");
    }
    assert_exempt_owned_sized(svm, &debt_position_pda(&margin, &reserve_pda(&usdc).0).0, &core, 8 + DebtPosition::INIT_SPACE, "debt position");
    assert_exempt_owned_sized(svm, &margin_vault_ata(&margin, &sol), &token, 165, "sol vault");
    assert_exempt_owned_sized(svm, &margin_vault_ata(&margin, &usdc), &token, 165, "usdc vault");
    let stored = fetch_margin(svm, &user.pubkey());
    assert_eq!(stored.bump, margin_pda(&user.pubkey()).1, "canonical bump stored");
    assert_eq!(fetch_debt_position(svm, &margin, &usdc).bump, debt_position_pda(&margin, &reserve_pda(&usdc).0).1);
    assert_eq!(fetch_reserve(svm, &usdc).bump, reserve_pda(&usdc).1);
    assert_eq!(fetch_asset_config(svm, &usdc).bump, asset_config_pda(&usdc).1);
    assert_eq!(fetch_protocol_config(svm).bump, protocol_config_pda().1);
}

#[test]
fn opening_a_margin_costs_the_payer_exactly_rent_and_fee_and_nothing_to_the_owner() {
    let mut env = setup();
    let payer = funded_keypair(&mut env.svm);
    let owner = funded_keypair(&mut env.svm);
    let (payer_before, owner_before) = (env.lamports(&payer.pubkey()), env.lamports(&owner.pubkey()));
    let tx = sponsored_transaction(&mut env.svm, &payer, &owner);
    let meta = env.svm.send_transaction(tx).expect("a sponsor can pay for someone's margin");
    let margin = margin_pda(&owner.pubkey()).0;
    let rent = env.rent_for(&margin);
    assert_eq!(env.lamports(&margin), rent, "exactly rent exempt");
    assert_eq!(payer_before - env.lamports(&payer.pubkey()), rent + meta.fee, "rent and fee, nothing else");
    assert_eq!(env.lamports(&owner.pubkey()), owner_before, "the owner pays nothing");
    assert_eq!(fetch_margin(&env.svm, &owner.pubkey()).authority, owner.pubkey(), "the signer named as authority owns it, not the payer");
}

#[test]
fn a_margin_needs_its_owners_signature_even_when_someone_else_pays() {
    let mut env = setup();
    let payer = funded_keypair(&mut env.svm);
    let victim = Keypair::new();
    let mut ix = ix_user_create_margin(&victim.pubkey(), &payer.pubkey());
    ix.accounts[0].is_signer = false;
    assert!(send(&mut env.svm, &payer, &[ix], &[]).is_err(), "nobody opens a margin for an address that did not sign");
    assert!(env.svm.get_account(&margin_pda(&victim.pubkey()).0).is_none());
}

#[test]
fn closing_a_margin_refunds_every_lamport_to_the_owner_and_erases_the_account() {
    let mut env = setup();
    let (user, margin) = env.user();
    let rent = env.rent_for(&margin);
    let before = env.lamports(&user.pubkey());
    let meta = send(&mut env.svm, &user, &[ix_user_close_margin(&user.pubkey(), &margin)], &[]).expect("empty margin closes");
    assert!(env.is_gone(&margin), "the account is erased");
    assert_eq!(env.lamports(&user.pubkey()), before + rent - meta.fee, "the whole rent comes back");
}

#[test]
fn the_rent_refund_goes_to_the_owner_even_when_a_sponsor_paid() {
    let mut env = setup();
    let payer = funded_keypair(&mut env.svm);
    let owner = funded_keypair(&mut env.svm);
    let tx = sponsored_transaction(&mut env.svm, &payer, &owner);
    env.svm.send_transaction(tx).unwrap();
    let margin = margin_pda(&owner.pubkey()).0;
    let rent = env.rent_for(&margin);
    let (payer_before, owner_before) = (env.lamports(&payer.pubkey()), env.lamports(&owner.pubkey()));
    let meta = send(&mut env.svm, &owner, &[ix_user_close_margin(&owner.pubkey(), &margin)], &[]).unwrap();
    assert_eq!(env.lamports(&owner.pubkey()), owner_before + rent - meta.fee);
    assert_eq!(env.lamports(&payer.pubkey()), payer_before);
}

#[test]
fn lamports_sent_to_a_margin_address_before_it_exists_do_not_block_it() {
    let mut env = setup();
    let griefer = funded_keypair(&mut env.svm);
    let owner = funded_keypair(&mut env.svm);
    let margin = margin_pda(&owner.pubkey()).0;
    for amount in [1u64, 1_000_000, 10_000_000_000 - 1] {
        let target = funded_keypair(&mut env.svm);
        let address = margin_pda(&target.pubkey()).0;
        env.svm.airdrop(&griefer.pubkey(), amount + 10_000).unwrap();
        send(&mut env.svm, &griefer, &[system_transfer(&griefer.pubkey(), &address, amount)], &[]).unwrap();
        send(&mut env.svm, &target, &[ix_user_create_margin(&target.pubkey(), &target.pubkey())], &[]).expect("a donated balance cannot block creation");
        assert_eq!(fetch_margin(&env.svm, &target.pubkey()).authority, target.pubkey());
        assert!(env.lamports(&address) >= env.rent_for(&address), "still rent exempt");
    }
    send(&mut env.svm, &griefer, &[system_transfer(&griefer.pubkey(), &margin, 1)], &[]).unwrap();
    send(&mut env.svm, &owner, &[ix_user_create_margin(&owner.pubkey(), &owner.pubkey())], &[]).unwrap();
}

#[test]
fn lamports_sent_to_a_debt_position_address_before_the_first_borrow_do_not_block_it() {
    let mut env = setup();
    let (user, margin) = env.user();
    let (sol, usdc) = (env.sol, env.usdc);
    env.deposit(&user, &sol, 10 * SOL).unwrap();
    let griefer = funded_keypair(&mut env.svm);
    let position = debt_position_pda(&margin, &reserve_pda(&usdc).0).0;
    send(&mut env.svm, &griefer, &[system_transfer(&griefer.pubkey(), &position, 1_000)], &[]).unwrap();
    env.borrow(&user, &usdc, 100 * USDC).expect("the borrow still creates the position");
    assert_eq!(fetch_debt_position(&env.svm, &margin, &usdc).margin_account, margin);
    assert!(env.lamports(&position) >= env.rent_for(&position));
}

#[test]
fn lamports_donated_to_a_live_margin_come_back_to_the_owner_when_it_closes() {
    let mut env = setup();
    let (user, margin) = env.user();
    let rent = env.rent_for(&margin);
    let donor = funded_keypair(&mut env.svm);
    send(&mut env.svm, &donor, &[system_transfer(&donor.pubkey(), &margin, 777)], &[]).unwrap();
    let before = env.lamports(&user.pubkey());
    let meta = send(&mut env.svm, &user, &[ix_user_close_margin(&user.pubkey(), &margin)], &[]).unwrap();
    assert_eq!(env.lamports(&user.pubkey()), before + rent + 777 - meta.fee);
}

#[test]
fn a_margin_cannot_be_opened_twice_and_keeps_its_state() {
    let mut env = setup();
    let (user, margin) = env.user();
    let sol = env.sol;
    env.deposit(&user, &sol, SOL).unwrap();
    let event_sequence = fetch_margin(&env.svm, &user.pubkey()).event_sequence;
    let again = ix_user_create_margin(&user.pubkey(), &user.pubkey());
    assert!(send(&mut env.svm, &user, &[again], &[]).is_err(), "re-initialization is refused");
    assert_eq!(fetch_margin(&env.svm, &user.pubkey()).event_sequence, event_sequence);
    assert_eq!(token_balance(&env.svm, &margin_vault_ata(&margin, &sol)), SOL);
}

#[test]
fn closing_is_refused_while_a_debt_is_open() {
    let mut env = setup();
    let (user, margin) = env.sol_borrower(10 * SOL, 100 * USDC);
    assert_vanna_error(send(&mut env.svm, &user, &[ix_user_close_margin(&user.pubkey(), &margin)], &[]), VannaError::OutstandingDebt);
}

#[test]
fn strangers_cannot_close_or_reclaim_anything() {
    let mut env = setup();
    let (user, margin) = env.sol_borrower(10 * SOL, 100 * USDC);
    let usdc = env.usdc;
    let vault = margin_vault_ata(&margin, &usdc);
    env.give(&user.pubkey(), &usdc, 200 * USDC);
    let u = user.pubkey();
    let to_vault = spl_token_interface::instruction::transfer(&spl_token_interface::ID, &get_associated_token_address(&u, &usdc), &vault, &u, &[], 200 * USDC).unwrap();
    send(&mut env.svm, &user, &[to_vault], &[]).unwrap();
    env.repay(&user, &usdc, 0, true).unwrap();

    let stranger = funded_keypair(&mut env.svm);
    let s = stranger.pubkey();
    assert_vanna_error(send(&mut env.svm, &stranger, &[ix_user_reclaim_rent(&s, &margin, &usdc, false, true)], &[]), VannaError::Unauthorized);
    let wrong_margin = margin_pda(&s).0;
    assert!(send(&mut env.svm, &stranger, &[ix_user_reclaim_rent(&s, &wrong_margin, &usdc, false, true)], &[]).is_err());
    assert_vanna_error(send(&mut env.svm, &stranger, &[ix_user_close_margin(&s, &margin)], &[]), VannaError::Unauthorized);
    assert!(env.svm.get_account(&debt_position_pda(&margin, &reserve_pda(&usdc).0).0).is_some());
    assert!(env.svm.get_account(&margin).is_some());
}

#[test]
fn reclaim_refunds_the_vault_and_the_debt_position_only_when_both_are_empty() {
    let mut env = setup();
    let (user, margin) = env.user();
    let (usdc, sol) = (env.usdc, env.sol);
    let u = user.pubkey();
    env.deposit(&user, &sol, 10 * SOL).unwrap();
    env.borrow(&user, &usdc, 100 * USDC).unwrap();
    let position = debt_position_pda(&margin, &reserve_pda(&usdc).0).0;
    let vault = margin_vault_ata(&margin, &usdc);

    assert_vanna_error(send(&mut env.svm, &user, &[ix_user_reclaim_rent(&u, &margin, &usdc, false, false)], &[]), VannaError::NothingToReclaim);
    assert_vanna_error(send(&mut env.svm, &user, &[ix_user_reclaim_rent(&u, &margin, &usdc, false, true)], &[]), VannaError::OutstandingDebt);
    assert_vanna_error(send(&mut env.svm, &user, &[ix_user_reclaim_rent(&u, &margin, &usdc, true, false)], &[]), VannaError::NonEmptyVault);

    env.repay(&user, &usdc, 0, true).unwrap();
    assert_eq!(fetch_margin(&env.svm, &u).debt_count, 0);
    let dust = token_balance(&env.svm, &vault);
    if dust > 0 {
        env.withdraw(&user, &usdc, dust).unwrap();
    }
    let (position_rent, vault_rent) = (env.lamports(&position), env.lamports(&vault));
    let before = env.lamports(&u);
    let meta = send(&mut env.svm, &user, &[ix_user_reclaim_rent(&u, &margin, &usdc, true, true)], &[]).expect("both are empty now");
    assert!(env.is_gone(&position) && env.is_gone(&vault));
    assert_eq!(env.lamports(&u), before + position_rent + vault_rent - meta.fee, "both refunds reach the owner");

    env.borrow(&user, &usdc, 50 * USDC).expect("borrowing again recreates both");
    assert_eq!(fetch_debt_position(&env.svm, &margin, &usdc).margin_account, margin);
    assert_eq!(fetch_debt_position(&env.svm, &margin, &usdc).bump, debt_position_pda(&margin, &reserve_pda(&usdc).0).1);
    assert_eq!(token_balance(&env.svm, &vault), 50 * USDC);
}

#[test]
fn dust_sent_to_a_vault_only_delays_its_reclaim_until_the_owner_withdraws_it() {
    let mut env = setup();
    let (user, margin) = env.user();
    let sol = env.sol;
    let u = user.pubkey();
    env.deposit(&user, &sol, SOL).unwrap();
    env.withdraw(&user, &sol, SOL).unwrap();
    let griefer = funded_keypair(&mut env.svm);
    let source = env.give(&griefer.pubkey(), &sol, 1);
    let vault = margin_vault_ata(&margin, &sol);
    let ix = spl_token_interface::instruction::transfer(&spl_token_interface::ID, &source, &vault, &griefer.pubkey(), &[], 1).unwrap();
    send(&mut env.svm, &griefer, &[ix], &[]).unwrap();
    assert_vanna_error(send(&mut env.svm, &user, &[ix_user_reclaim_rent(&u, &margin, &sol, true, false)], &[]), VannaError::NonEmptyVault);
    env.withdraw(&user, &sol, 1).unwrap();
    send(&mut env.svm, &user, &[ix_user_reclaim_rent(&u, &margin, &sol, true, false)], &[]).expect("empty again");
    assert!(env.is_gone(&vault));
}

#[test]
fn a_closed_margin_cannot_be_used_or_revived_in_the_same_transaction() {
    let mut env = setup();
    let (user, margin) = env.user();
    let sol = env.sol;
    let u = user.pubkey();
    env.give(&u, &sol, SOL);
    let close = ix_user_close_margin(&u, &margin);
    let deposit = ix_user_deposit_collateral(&u, &margin, &sol, SOL);
    assert!(send(&mut env.svm, &user, &[close.clone(), deposit.clone()], &[]).is_err(), "a closed margin cannot be used");
    let revive = system_transfer(&u, &margin, 10_000_000);
    assert!(send(&mut env.svm, &user, &[close.clone(), revive.clone(), deposit], &[]).is_err(), "topping up a closed margin does not bring it back");
    assert!(fetch_margin(&env.svm, &u).authority == u, "the failed transactions changed nothing");

    send(&mut env.svm, &user, &[close, revive], &[]).expect("close and fund");
    let account = env.svm.get_account(&margin).unwrap();
    assert_eq!(account.owner, anchor_lang::system_program::ID, "a revived address belongs to the system program, not Vanna");
    assert!(account.data.is_empty(), "with no stale data");
    send(&mut env.svm, &user, &[ix_user_create_margin(&u, &u)], &[]).expect("and can be opened normally");
    assert_eq!(fetch_margin(&env.svm, &u).event_sequence, 0);
}

#[test]
fn close_and_reopen_keeps_the_tokens_and_counts_them_again_once_deposited() {
    let mut env = setup();
    let (user, margin) = env.user();
    let (sol, usdc) = (env.sol, env.usdc);
    let u = user.pubkey();
    env.deposit(&user, &sol, 10 * SOL).unwrap();
    assert!(fetch_margin(&env.svm, &u).event_sequence > 0);
    send(&mut env.svm, &user, &[ix_user_close_margin(&u, &margin), ix_user_create_margin(&u, &u)], &[]).expect("close and reopen in one transaction");
    assert_eq!(fetch_margin(&env.svm, &u).event_sequence, 0);
    assert_eq!(token_balance(&env.svm, &margin_vault_ata(&margin, &sol)), 10 * SOL, "the tokens stay in the vault the PDA still owns");
    // The reopened margin holds nothing yet; a deposit of the same token counts the whole vault again.
    assert_vanna_error(env.borrow(&user, &usdc, 1_000 * USDC), VannaError::HealthFactorTooLow);
    env.deposit(&user, &sol, 1).unwrap();
    env.borrow(&user, &usdc, 1_000 * USDC).expect("and they back a borrow again");
}

#[test]
fn nobody_else_can_reopen_a_closed_margin_to_reach_the_tokens_it_left_behind() {
    let mut env = setup();
    let (user, margin) = env.user();
    let sol = env.sol;
    let u = user.pubkey();
    env.deposit(&user, &sol, 10 * SOL).unwrap();
    send(&mut env.svm, &user, &[ix_user_close_margin(&u, &margin)], &[]).unwrap();

    let thief = funded_keypair(&mut env.svm);
    let mut ix = ix_user_create_margin(&u, &thief.pubkey());
    ix.accounts[0].is_signer = false;
    assert!(send(&mut env.svm, &thief, &[ix], &[]).is_err());
    assert!(env.is_gone(&margin));
    assert_eq!(token_balance(&env.svm, &margin_vault_ata(&margin, &sol)), 10 * SOL);
}

#[test]
fn the_margin_stays_rent_exempt_through_its_whole_life() {
    let mut env = setup();
    let (user, margin) = env.sol_borrower(10 * SOL, 1_000 * USDC);
    let usdc = env.usdc;
    let rent = env.rent_for(&margin);
    let check = |env: &Env, label: &str| assert!(env.lamports(&margin) >= rent, "{label}");
    check(&env, "after borrow and withdraw");
    env.age(86_400, SOL_AT_200);
    env.give(&user.pubkey(), &usdc, 2_000 * USDC);
    let vault = margin_vault_ata(&margin, &usdc);
    let u = user.pubkey();
    let ix = spl_token_interface::instruction::transfer(&spl_token_interface::ID, &get_associated_token_address(&u, &usdc), &vault, &u, &[], 2_000 * USDC).unwrap();
    send(&mut env.svm, &user, &[ix], &[]).unwrap();
    env.repay(&user, &usdc, 0, true).unwrap();
    check(&env, "after repay");
    env.set_sol_price(SOL_AT_200);
    let (other, other_margin) = env.deep_sol_borrower();
    env.set_sol_price(15_000_000_000);
    let (liquidator, _, _) = env.liquidator(3_000 * USDC);
    env.close_out(&liquidator, &other.pubkey()).unwrap();
    assert!(env.lamports(&other_margin) >= env.rent_for(&other_margin), "after liquidation");
}

#[test]
fn registering_or_initializing_twice_is_refused() {
    let mut env = setup();
    let a = env.admin.pubkey();
    let usdc = env.usdc;
    assert!(env.admin_send(&[ix_initialize_protocol(&a, &a, &a, 8)]).is_err(), "protocol");
    assert!(env.admin_send(&[ix_admin_initialize_reserve(&a, &a, &usdc, DEFAULT_RATE_CURVE, 1_000, UNCAPPED, UNCAPPED, 0)]).is_err(), "reserve");
    let ixs = ix_admin_register_asset(&a, &a, &usdc, USDC_FEED, UNCAPPED, 1_000, 3_600, true);
    assert!(env.admin_send(&ixs).is_err(), "asset");
    let target = Pubkey::new_from_array([0xACu8; 32]);
    env.svm.add_program(target, &crate::hostile_program::evil_elf()).unwrap();
    env.admin_send(&[ix_admin_register_integration(&a, &a, &target, VALIDATOR)]).unwrap();
    env.svm.expire_blockhash();
    assert!(env.admin_send(&[ix_admin_register_integration(&a, &a, &target, VALIDATOR)]).is_err(), "integration");
}
