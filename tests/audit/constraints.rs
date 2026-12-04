use crate::common::*;
use crate::env::*;
use anchor_lang::prelude::*;
use anchor_lang::solana_program::instruction::Instruction;
use anchor_lang::{Discriminator, InstructionData};
use sha2::{Digest, Sha256};
use solana_account::Account as SvmAccount;
use solana_keypair::Keypair;
use solana_signer::Signer as SvmSigner;
use vanna_credit_layer::errors::VannaError;
use vanna_credit_layer::interface::{GET_PRICE, REVIEW_CALL};
use vanna_credit_layer::state::{AssetConfig, DebtPosition, Integration, MarginAccount, ProtocolConfig, Reserve};

fn replace(ix: &mut Instruction, old: &Pubkey, new: &Pubkey) {
    let mut found = false;
    for meta in ix.accounts.iter_mut().filter(|meta| meta.pubkey == *old) {
        meta.pubkey = *new;
        found = true;
    }
    assert!(found, "{old} is not in the instruction");
}

fn clone_to_new_key(env: &mut Env, source: &Pubkey, owner: Option<Pubkey>) -> Pubkey {
    let mut account = env.svm.get_account(source).expect("source account");
    if let Some(owner) = owner {
        account.owner = owner;
    }
    let key = Pubkey::new_unique();
    env.svm.set_account(key, account).unwrap();
    key
}

fn assert_refused_as_wrong_pda(res: litesvm::types::TransactionResult) {
    let failure = failure_text(res);
    let codes = [VannaError::InvalidPda, VannaError::InvalidBump].map(|error| format!("Custom({})", anchor_lang::error::ERROR_CODE_OFFSET + error as u32));
    assert!(codes.iter().any(|code| failure.contains(code)), "expected a PDA refusal, got {failure}");
}

fn borrower_and_clean_neighbour(env: &mut Env) -> (Keypair, Pubkey, Keypair, Pubkey) {
    let (user, margin) = env.sol_borrower(10 * SOL, 1_000 * USDC);
    let (neighbour, neighbour_margin) = env.user();
    let (sol, usdc) = (env.sol, env.usdc);
    env.deposit(&neighbour, &sol, 50 * SOL).unwrap();
    env.borrow(&neighbour, &usdc, USDC).unwrap();
    (user, margin, neighbour, neighbour_margin)
}

#[test]
fn another_margins_small_debt_position_cannot_stand_in_for_mine() {
    let mut env = setup();
    let (user, margin, _, neighbour_margin) = borrower_and_clean_neighbour(&mut env);
    let (sol, usdc) = (env.sol, env.usdc);
    let reserve = reserve_pda(&usdc).0;
    let mine = debt_position_pda(&margin, &reserve).0;
    let theirs = debt_position_pda(&neighbour_margin, &reserve).0;
    let mut ix = env.withdraw_ix(&user, &sol, 9 * SOL);
    replace(&mut ix, &mine, &theirs);
    assert_refused_as_wrong_pda(send(&mut env.svm, &user, &[ix], &[]));
}

#[test]
fn another_margins_rich_vault_cannot_be_counted_as_mine() {
    let mut env = setup();
    let (user, margin, _, neighbour_margin) = borrower_and_clean_neighbour(&mut env);
    let (sol, usdc) = (env.sol, env.usdc);
    let mine = margin_vault_ata(&margin, &sol);
    let theirs = margin_vault_ata(&neighbour_margin, &sol);
    let mut ix = env.borrow_ix(&user, &usdc, 5_000 * USDC);
    replace(&mut ix, &mine, &theirs);
    assert_vanna_error(send(&mut env.svm, &user, &[ix], &[]), VannaError::InvalidVault);
}

#[test]
fn a_copied_debt_position_at_another_address_is_refused_even_if_the_core_owned_it() {
    let mut env = setup();
    let (user, margin, _, neighbour_margin) = borrower_and_clean_neighbour(&mut env);
    let (sol, usdc) = (env.sol, env.usdc);
    let reserve = reserve_pda(&usdc).0;
    let mine = debt_position_pda(&margin, &reserve).0;
    let theirs = debt_position_pda(&neighbour_margin, &reserve).0;
    let forged = clone_to_new_key(&mut env, &theirs, None);
    let mut ix = env.withdraw_ix(&user, &sol, 9 * SOL);
    replace(&mut ix, &mine, &forged);
    assert_refused_as_wrong_pda(send(&mut env.svm, &user, &[ix], &[]));
}

#[test]
fn forged_state_accounts_owned_by_another_program_are_refused() {
    let mut env = setup();
    let (user, margin, _, _) = borrower_and_clean_neighbour(&mut env);
    let (sol, usdc) = (env.sol, env.usdc);
    let reserve = reserve_pda(&usdc).0;
    let forgeries = [debt_position_pda(&margin, &reserve).0, reserve, asset_config_pda(&sol).0, asset_config_pda(&usdc).0];
    for real in forgeries {
        let fake_owner = Pubkey::new_unique();
        let forged = clone_to_new_key(&mut env, &real, Some(fake_owner));
        let mut ix = env.withdraw_ix(&user, &sol, SOL);
        let last_named = 8;
        let mut replaced = false;
        for meta in ix.accounts.iter_mut().skip(last_named).filter(|meta| meta.pubkey == real) {
            meta.pubkey = forged;
            replaced = true;
        }
        if replaced {
            assert_vanna_error(send(&mut env.svm, &user, &[ix], &[]), VannaError::IncompletePositionAccounts);
        }
    }
}

#[test]
fn one_state_type_cannot_pose_as_another_in_the_remaining_accounts() {
    let mut env = setup();
    let (user, margin, _, _) = borrower_and_clean_neighbour(&mut env);
    let (sol, usdc) = (env.sol, env.usdc);
    let reserve = reserve_pda(&usdc).0;
    let position = debt_position_pda(&margin, &reserve).0;
    let pairs = [(position, reserve), (reserve, position), (reserve, asset_config_pda(&usdc).0), (asset_config_pda(&usdc).0, reserve), (position, margin)];
    for (real, cosplay) in pairs {
        let mut ix = env.withdraw_ix(&user, &sol, SOL);
        let mut replaced = false;
        for meta in ix.accounts.iter_mut().skip(8).filter(|meta| meta.pubkey == real) {
            meta.pubkey = cosplay;
            replaced = true;
        }
        assert!(replaced);
        assert!(send(&mut env.svm, &user, &[ix], &[]).is_err(), "{real} replaced by {cosplay}");
    }
}

#[test]
fn group_order_counts_and_trailing_accounts_are_strict_in_a_full_listing() {
    let mut env = setup();
    let (user, margin, _, _) = borrower_and_clean_neighbour(&mut env);
    let (sol, usdc) = (env.sol, env.usdc);
    let u = user.pubkey();
    let groups = health_groups(&env.svm, &u, &env.mints(), None, None);
    let liquidator = funded_keypair(&mut env.svm);
    let oracles = env.oracles();
    env.set_sol_price(15_000_000_000);
    env.give(&liquidator.pubkey(), &sol, 0);
    env.give(&liquidator.pubkey(), &usdc, 2_000 * USDC);
    let settlement = close_out_accounts(&env.svm, &liquidator.pubkey(), &u, &env.mints());

    let mut swapped = groups.clone();
    swapped.swap(0, 2);
    swapped.swap(1, 3);
    let ix = ix_public_liquidate(&liquidator.pubkey(), &margin, &swapped, &settlement, &oracles);
    assert_vanna_error(send(&mut env.svm, &liquidator, &[ix], &[]), VannaError::IncompletePositionAccounts);

    let short = &groups[..groups.len() - 3];
    let ix = ix_public_liquidate(&liquidator.pubkey(), &margin, short, &settlement, &oracles);
    assert!(send(&mut env.svm, &liquidator, &[ix], &[]).is_err(), "a hidden debt is refused");

    let mut doubled = groups.clone();
    doubled.extend_from_slice(&groups[..2]);
    let ix = ix_public_liquidate(&liquidator.pubkey(), &margin, &doubled, &settlement, &oracles);
    assert!(send(&mut env.svm, &liquidator, &[ix], &[]).is_err(), "an extra group is refused");
}

#[test]
fn every_pool_entry_point_pins_the_pool_vault() {
    let mut env = setup();
    let usdc = env.usdc;
    let lender = env.lender(&usdc, 1_000 * USDC);
    let l = lender.pubkey();
    let attacker = funded_keypair(&mut env.svm);
    let attacker_vault = env.give(&attacker.pubkey(), &usdc, 0);
    let real = env.reserve_vault(&usdc);

    let shares = env.shares_of(&l, &usdc);
    let mut redeem = ix_lender_redeem(&l, &usdc, shares, 1);
    replace(&mut redeem, &real, &attacker_vault);
    assert_vanna_error(send(&mut env.svm, &lender, &[redeem], &[]), VannaError::InvalidVault);

    env.give(&l, &usdc, 10 * USDC);
    let mut supply = ix_lender_supply(&l, &usdc, 10 * USDC, 1);
    replace(&mut supply, &real, &attacker_vault);
    assert_vanna_error(send(&mut env.svm, &lender, &[supply], &[]), VannaError::InvalidVault);

    let (user, margin, _, _) = borrower_and_clean_neighbour(&mut env);
    let mut borrow = env.borrow_ix(&user, &usdc, 10 * USDC);
    replace(&mut borrow, &real, &attacker_vault);
    assert_vanna_error(send(&mut env.svm, &user, &[borrow], &[]), VannaError::InvalidVault);

    env.borrow(&user, &usdc, 10 * USDC).unwrap();
    let mut repay = ix_user_repay_from_margin(&user.pubkey(), &margin, &usdc, 10 * USDC, false);
    replace(&mut repay, &real, &attacker_vault);
    assert_vanna_error(send(&mut env.svm, &user, &[repay], &[]), VannaError::InvalidVault);

    let a = env.admin.pubkey();
    let treasury = env.treasury.pubkey();
    env.give(&treasury, &usdc, 0);
    let mut collect = ix_admin_collect_protocol_fees(&a, &usdc, &treasury, 1);
    replace(&mut collect, &real, &attacker_vault);
    assert_vanna_error(env.admin_send(&[collect]), VannaError::InvalidVault);
}

#[test]
fn someone_elses_tokens_cannot_be_used_or_received() {
    let mut env = setup();
    let usdc = env.usdc;
    let lender = env.lender(&usdc, 1_000 * USDC);
    let l = lender.pubkey();
    let thief = funded_keypair(&mut env.svm);
    let t = thief.pubkey();
    env.give(&t, &usdc, 0);
    let shares = env.shares_of(&l, &usdc);

    let lender_shares = get_associated_token_address(&l, &share_mint_pda(&usdc).0);
    let mut steal_shares = ix_lender_redeem(&t, &usdc, shares, 1);
    replace(&mut steal_shares, &get_associated_token_address(&t, &share_mint_pda(&usdc).0), &lender_shares);
    assert!(send(&mut env.svm, &thief, &[steal_shares], &[]).is_err(), "another lender's shares");

    env.give(&l, &usdc, 10 * USDC);
    let lender_tokens = get_associated_token_address(&l, &usdc);
    let (thief_user, thief_margin) = (thief.insecure_clone(), margin_pda(&t).0);
    send(&mut env.svm, &thief_user, &[ix_user_create_margin(&t, &t)], &[]).unwrap();
    let mut pull = ix_user_deposit_collateral(&t, &thief_margin, &usdc, 10 * USDC);
    replace(&mut pull, &get_associated_token_address(&t, &usdc), &lender_tokens);
    assert!(send(&mut env.svm, &thief, &[pull], &[]).is_err(), "pulling a deposit from someone else's wallet");

    let (user, margin) = env.user();
    let sol = env.sol;
    env.deposit(&user, &sol, SOL).unwrap();
    let thief_sol = env.give(&t, &sol, 0);
    let mut withdraw = env.withdraw_ix(&user, &sol, SOL);
    replace(&mut withdraw, &get_associated_token_address(&user.pubkey(), &sol), &thief_sol);
    assert!(send(&mut env.svm, &user, &[withdraw], &[]).is_err(), "withdrawing to someone else's wallet");
    assert_eq!(token_balance(&env.svm, &margin_vault_ata(&margin, &sol)), SOL);
}

#[test]
fn a_token_account_of_the_margin_that_is_not_its_ata_is_refused_as_a_vault() {
    let mut env = setup();
    let (user, margin) = env.sol_borrower(10 * SOL, 100 * USDC);
    let (sol, usdc) = (env.sol, env.usdc);
    let vault = margin_vault_ata(&margin, &usdc);
    let side = clone_to_new_key(&mut env, &vault, None);

    let mut repay = ix_user_repay_from_margin(&user.pubkey(), &margin, &usdc, USDC, false);
    replace(&mut repay, &vault, &side);
    // The vault's `associated_token` constraint refuses it (Anchor's `ConstraintAssociated`).
    let not_the_ata = anchor_lang::error::ErrorCode::ConstraintAssociated as u32;
    assert_custom_error(send(&mut env.svm, &user, &[repay], &[]), not_the_ata);

    let sol_vault = margin_vault_ata(&margin, &sol);
    let side_sol = clone_to_new_key(&mut env, &sol_vault, None);
    let mut withdraw = env.withdraw_ix(&user, &sol, SOL);
    replace(&mut withdraw, &sol_vault, &side_sol);
    assert_custom_error(send(&mut env.svm, &user, &[withdraw], &[]), not_the_ata);
}

#[test]
fn a_fake_token_program_is_refused_everywhere_it_is_named() {
    let mut env = setup();
    let usdc = env.usdc;
    let lender = env.lender(&usdc, 1_000 * USDC);
    let l = lender.pubkey();
    let shares = env.shares_of(&l, &usdc);
    let fake = Pubkey::new_from_array([0xEEu8; 32]);
    env.svm.add_program(fake, &crate::hostile_program::evil_elf()).unwrap();
    let mut redeem = ix_lender_redeem(&l, &usdc, shares, 1);
    replace(&mut redeem, &anchor_spl::token::ID, &fake);
    assert!(send(&mut env.svm, &lender, &[redeem], &[]).is_err());

    let (user, margin) = env.deep_sol_borrower();
    let mut repay = ix_user_repay_from_margin(&user.pubkey(), &margin, &usdc, USDC, false);
    replace(&mut repay, &anchor_spl::token::ID, &fake);
    assert!(send(&mut env.svm, &user, &[repay], &[]).is_err());

    env.set_sol_price(15_000_000_000);
    let (liquidator, _, sol_ata) = env.liquidator(2_000 * USDC);
    // A close-out finds each token program by the address the asset was registered with: a fake one in its place
    // leaves the real one missing, and nothing moves.
    let mut ixs = close_out_ixs(&env.svm, &liquidator.pubkey(), &user.pubkey(), &env.mints(), &env.oracles());
    let close_out = ixs.last_mut().unwrap();
    let at = close_out.accounts.iter().rposition(|meta| meta.pubkey == anchor_spl::token::ID).unwrap();
    close_out.accounts[at].pubkey = fake;
    assert_vanna_error(send(&mut env.svm, &liquidator, &ixs, &[]), VannaError::MissingLiquidationAccount);
    assert_eq!(token_balance(&env.svm, &sol_ata), 0);
}

fn without_signature(mut ix: Instruction, signer: &Pubkey) -> Instruction {
    ix.accounts.iter_mut().filter(|meta| meta.pubkey == *signer).for_each(|meta| meta.is_signer = false);
    ix
}

#[test]
fn every_user_instruction_needs_the_real_signature() {
    let mut env = setup();
    let (user, margin) = env.sol_borrower(10 * SOL, 100 * USDC);
    let (sol, usdc) = (env.sol, env.usdc);
    let u = user.pubkey();
    let lender = env.lender(&usdc, 100 * USDC);
    let shares = env.shares_of(&lender.pubkey(), &usdc);
    let forger = funded_keypair(&mut env.svm);
    let (liquidator, _, _) = env.liquidator(100 * USDC);
    let close_out = ix_public_liquidate(&liquidator.pubkey(), &margin, &close_out_groups(&env.svm, &u, &env.mints()), &close_out_accounts(&env.svm, &liquidator.pubkey(), &u, &env.mints()), &env.oracles());

    let forged: Vec<(&str, Instruction, Pubkey)> = vec![
        ("deposit", ix_user_deposit_collateral(&u, &margin, &sol, SOL), u),
        ("withdraw", env.withdraw_ix(&user, &sol, SOL), u),
        ("borrow", env.borrow_ix(&user, &usdc, USDC), u),
        ("repay", ix_user_repay_from_margin(&u, &margin, &usdc, USDC, false), u),
        ("close", ix_user_close_margin(&u, &margin), u),
        ("reclaim", ix_user_reclaim_rent(&u, &margin, &sol, true, false), u),
        ("supply", ix_lender_supply(&lender.pubkey(), &usdc, USDC, 1), lender.pubkey()),
        ("redeem", ix_lender_redeem(&lender.pubkey(), &usdc, shares, 1), lender.pubkey()),
        ("liquidate", close_out, liquidator.pubkey()),
    ];
    for (label, ix, signer) in forged {
        let code = format!("Custom({})", u32::from(anchor_lang::error::ErrorCode::AccountNotSigner));
        let failure = failure_text(send(&mut env.svm, &forger, &[without_signature(ix, &signer)], &[]));
        assert!(failure.contains(&code) || label == "liquidate" && failure.contains("Custom("), "{label}: {failure}");
    }
    assert_eq!(fetch_margin(&env.svm, &u).debt_count, 1);
}

struct AdminCalls {
    env: Env,
    stranger: Keypair,
}

fn admin_calls() -> AdminCalls {
    let mut env = setup();
    let stranger = funded_keypair(&mut env.svm);
    AdminCalls { env, stranger }
}

#[test]
fn every_admin_instruction_refuses_a_stranger() {
    let AdminCalls { mut env, stranger } = admin_calls();
    let s = stranger.pubkey();
    let (usdc, sol) = (env.usdc, env.sol);
    let no_reserve = env.add_collateral_token([9u8; 32], USDC_PRICE, 6);
    let new_mint = create_mint(&mut env.svm, &stranger, &s, 6);
    let target = Pubkey::new_from_array([0xE1u8; 32]);
    env.svm.add_program(target, &crate::hostile_program::evil_elf()).unwrap();
    let a = env.admin.pubkey();
    let registered = crate::hostile_program::EVIL_KEY_FOR_ADMIN_TESTS;
    env.svm.add_program(registered, &crate::hostile_program::evil_elf()).unwrap();
    env.admin_send(&[ix_admin_register_integration(&a, &a, &registered, VALIDATOR)]).unwrap();
    let treasury = env.treasury.pubkey();
    env.give(&treasury, &usdc, 0);
    // The stranger holds USDC, so a call that moves it fails on the admin check, not on a missing account.
    env.give(&s, &usdc, 10 * USDC);

    let calls: Vec<(&str, Instruction)> = vec![
        ("margin limits", ix_admin_set_margin_limits(&s, 8, 2)),
        ("propose admin", ix_admin_propose_authority(&s, &s)),
        ("treasury", ix_admin_set_treasury(&s, &s)),
        ("operating mode", ix_admin_set_operating_mode(&s, 3)),
        ("register asset", ix_register_token(&s, &s, &new_mint, &anchor_spl::token::ID, &[pyth_account(&USDC_FEED)], UNCAPPED, true)),
        ("token allowed", ix_admin_set_token_allowed(&s, &sol, false)),
        ("update asset", ix_admin_update_asset_config(&s, &usdc, 0, true)),
        ("init reserve", ix_admin_initialize_reserve(&s, &s, &no_reserve, DEFAULT_RATE_CURVE, 1_000, UNCAPPED, UNCAPPED, 0)),
        ("update reserve", ix_admin_update_reserve_config(&s, &usdc, DEFAULT_RATE_CURVE, 10_000, 0, 0, 3)),
        ("collect fees", ix_admin_collect_protocol_fees(&s, &usdc, &treasury, 1)),
        ("register integration", ix_admin_register_integration(&s, &s, &target, VALIDATOR)),
        ("integration enabled", ix_admin_set_integration_enabled(&s, &registered, false)),
        ("token limit", ix_admin_set_token_limit(&s, 24)),
        ("health line", ix_admin_set_health_line(&s, 10_500)),
        ("borrow line", ix_admin_set_borrow_line(&s, 13_000)),
        ("asset deposits", ix_admin_set_asset_deposits(&s, &usdc, false)),
        ("asset oracle", ix_admin_set_asset_oracle(&s, &usdc, pyth_oracle(&USDC_FEED, 3_600, 1_000), &[])),
    ];
    let before = fetch_protocol_config(&env.svm);
    for (label, ix) in calls {
        let failure = failure_text(send(&mut env.svm, &stranger, &[ix], &[]));
        let unauthorized = format!("Custom({})", anchor_lang::error::ERROR_CODE_OFFSET + VannaError::Unauthorized as u32);
        assert!(failure.contains(&unauthorized), "{label}: {failure}");
    }
    let after = fetch_protocol_config(&env.svm);
    assert_eq!(
        (after.max_tokens_per_margin, after.health_line_bps, after.borrow_line_bps, after.admin, after.pending_admin, after.treasury),
        (before.max_tokens_per_margin, before.health_line_bps, before.borrow_line_bps, before.admin, before.pending_admin, before.treasury),
        "no refused call changed a setting"
    );
}

#[test]
fn oracle_admin_instructions_refuse_a_stranger_and_a_forged_config() {
    let AdminCalls { mut env, stranger } = admin_calls();
    let s = stranger.pubkey();
    let usdc = env.usdc;
    let oracle = pyth_oracle(&USDC_FEED, 3_600, 1_000);
    let attempt = ix_set_price_source(&s, &usdc, oracle, &[]);
    assert_custom_error(send(&mut env.svm, &stranger, &[attempt], &[]), VannaError::Unauthorized.into());

    let real = env.svm.get_account(&protocol_config_pda().0).unwrap();
    let mut forged_data = real.data.clone();
    forged_data[8..40].copy_from_slice(s.as_ref());
    let forged = Pubkey::new_unique();
    env.svm.set_account(forged, SvmAccount { data: forged_data.clone(), ..real.clone() }).unwrap();
    let mut attempt = ix_set_price_source(&s, &usdc, oracle, &[]);
    replace(&mut attempt, &protocol_config_pda().0, &forged);
    assert_custom_error(send(&mut env.svm, &stranger, &[attempt], &[]), VannaError::NotProtocolConfig.into());

    env.svm.set_account(forged, SvmAccount { data: forged_data, owner: Pubkey::new_unique(), ..real }).unwrap();
    let mut attempt = ix_set_price_source(&s, &usdc, oracle, &[]);
    replace(&mut attempt, &protocol_config_pda().0, &forged);
    assert_custom_error(send(&mut env.svm, &stranger, &[attempt], &[]), VannaError::NotProtocolConfig.into());
}

#[test]
fn admin_power_moves_only_through_the_two_step_handover() {
    let mut env = setup();
    let a = env.admin.pubkey();
    let next = funded_keypair(&mut env.svm);
    let n = next.pubkey();
    let stranger = funded_keypair(&mut env.svm);

    assert_vanna_error(send(&mut env.svm, &next, &[ix_authority_accept_admin(&n)], &[]), VannaError::InvalidPendingAdmin);
    env.admin_send(&[ix_admin_propose_authority(&a, &n)]).unwrap();
    assert_eq!(fetch_protocol_config(&env.svm).admin, a, "proposing changes nothing yet");
    assert_vanna_error(send(&mut env.svm, &stranger, &[ix_authority_accept_admin(&stranger.pubkey())], &[]), VannaError::InvalidPendingAdmin);
    // Proposing the default key cancels: nobody can sign for it.
    env.admin_send(&[ix_admin_propose_authority(&a, &Pubkey::default())]).unwrap();
    assert_vanna_error(send(&mut env.svm, &next, &[ix_authority_accept_admin(&n)], &[]), VannaError::InvalidPendingAdmin);

    let other = funded_keypair(&mut env.svm);
    env.admin_send(&[ix_admin_propose_authority(&a, &other.pubkey())]).unwrap();
    assert_vanna_error(send(&mut env.svm, &next, &[ix_authority_accept_admin(&n)], &[]), VannaError::InvalidPendingAdmin);
    env.admin_send(&[ix_admin_propose_authority(&a, &n)]).unwrap();
    send(&mut env.svm, &next, &[ix_authority_accept_admin(&n)], &[]).unwrap();
    let config = fetch_protocol_config(&env.svm);
    assert_eq!((config.admin, config.pending_admin), (n, Pubkey::default()));
    assert_vanna_error(env.admin_send(&[ix_admin_set_operating_mode(&a, 3)]), VannaError::Unauthorized);
    send(&mut env.svm, &next, &[ix_admin_set_operating_mode(&n, 1)], &[]).expect("the new admin rules");
    assert_vanna_error(send(&mut env.svm, &next, &[ix_authority_accept_admin(&n)], &[]), VannaError::InvalidPendingAdmin);
}

#[test]
fn hard_coded_discriminators_match_the_real_ones() {
    let digest = |text: &str| -> [u8; 8] { Sha256::digest(text.as_bytes())[..8].try_into().unwrap() };
    assert_eq!(GET_PRICE, digest("global:get_price"));
    assert_eq!(REVIEW_CALL, digest("global:review_call"));
    assert_eq!(GET_PRICE.as_slice(), vanna_oracle::instruction::GetPrice { queries: vec![] }.data()[..8].to_vec().as_slice());
    assert_eq!(ProtocolConfig::DISCRIMINATOR, digest("account:ProtocolConfig").as_slice());
    assert_eq!(<ProtocolConfig as Discriminator>::DISCRIMINATOR.len(), 8);
}

#[test]
fn every_state_type_has_a_distinct_discriminator() {
    let all: Vec<&[u8]> = vec![
        ProtocolConfig::DISCRIMINATOR,
        AssetConfig::DISCRIMINATOR,
        Reserve::DISCRIMINATOR,
        MarginAccount::DISCRIMINATOR,
        DebtPosition::DISCRIMINATOR,
        Integration::DISCRIMINATOR,
        vanna_oracle::PriceBook::DISCRIMINATOR,
    ];
    for (i, a) in all.iter().enumerate() {
        for b in &all[i + 1..] {
            assert_ne!(a, b);
        }
    }
}

#[test]
fn an_asset_past_the_held_token_slots_is_refused_at_registration() {
    let mut env = setup();
    // As if 256 assets were registered already: the next index is past what a margin's held-token bitmap names.
    let key = protocol_config_pda().0;
    let mut account = env.svm.get_account(&key).unwrap();
    let mut config = fetch_protocol_config(&env.svm);
    config.next_asset_index = vanna_credit_layer::state::margin_account::HELD_TOKEN_SLOTS;
    let size = account.data.len();
    account.data.clear();
    anchor_lang::AccountSerialize::try_serialize(&config, &mut account.data).unwrap();
    account.data.resize(size, 0);
    env.svm.set_account(key, account).unwrap();

    let admin = env.admin.insecure_clone();
    let a = admin.pubkey();
    let mint = create_mint(&mut env.svm, &admin, &a, 6);
    let register = ix_admin_register_asset(&a, &a, &mint, USDC_FEED, UNCAPPED, 1_000, 3_600, true);
    assert_vanna_error(send(&mut env.svm, &admin, &register, &[]), VannaError::TooManyAssets);
}
