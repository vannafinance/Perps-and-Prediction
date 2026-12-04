mod common;

use anchor_lang::prelude::*;
use anchor_lang::solana_program::clock::Clock;
use common::*;
use solana_signer::Signer as SvmSigner;

#[test]
fn full_protocol_flow() {
    let mut svm = setup_svm();
    let admin = funded_keypair(&mut svm);
    let treasury = Pubkey::new_unique();

    set_upgrade_authority(&mut svm, &admin.pubkey());
    let res = send(&mut svm, &admin, &[ix_initialize_protocol(&admin.pubkey(), &treasury, &admin.pubkey(), 8)], &[]);
    assert!(res.is_ok(), "initialize_protocol failed: {res:?}");

    let usdc_mint = create_mint(&mut svm, &admin, &admin.pubkey(), USDC_DECIMALS);
    let wsol_mint = create_mint(&mut svm, &admin, &admin.pubkey(), WSOL_DECIMALS);

    let now = svm.get_sysvar::<Clock>().unix_timestamp;
    let usdc_price_update = set_pyth(&mut svm, USDC_FEED, USDC_PRICE, -8, now);
    let wsol_price_update = set_pyth(&mut svm, WSOL_FEED, WSOL_PRICE, -8, now);
    let oracles = [usdc_price_update, wsol_price_update];

    let res = send(
        &mut svm,
        &admin,
        &ix_admin_register_asset(&admin.pubkey(), &admin.pubkey(), &usdc_mint, USDC_FEED, UNCAPPED, 1_000, 3_600, true),
        &[],
    );
    assert!(res.is_ok(), "register USDC failed: {res:?}");

    let res = send(
        &mut svm,
        &admin,
        &ix_admin_register_asset(&admin.pubkey(), &admin.pubkey(), &wsol_mint, WSOL_FEED, UNCAPPED, 1_000, 3_600, true),
        &[],
    );
    assert!(res.is_ok(), "register WSOL failed: {res:?}");

    let res = send(
        &mut svm,
        &admin,
        &[ix_admin_initialize_reserve(&admin.pubkey(), &admin.pubkey(), &usdc_mint, DEFAULT_RATE_CURVE, 1_000, UNCAPPED, UNCAPPED, 0)],
        &[],
    );
    assert!(res.is_ok(), "init USDC reserve failed: {res:?}");

    let res = send(
        &mut svm,
        &admin,
        &[ix_admin_initialize_reserve(&admin.pubkey(), &admin.pubkey(), &wsol_mint, DEFAULT_RATE_CURVE, 1_000, UNCAPPED, UNCAPPED, 0)],
        &[],
    );
    assert!(res.is_ok(), "init WSOL reserve failed: {res:?}");

    let lender = funded_keypair(&mut svm);
    mint_to_wallet(&mut svm, &admin, &usdc_mint, &admin, &lender.pubkey(), 1_000_000 * 10u64.pow(6));

    let res = send(&mut svm, &lender, &[ix_lender_supply(&lender.pubkey(), &usdc_mint, 500_000 * 10u64.pow(6), 1)], &[]);
    assert!(res.is_ok(), "lender_supply failed: {res:?}");

    let (reserve_usdc, _) = reserve_pda(&usdc_mint);
    let usdc_reserve_vault = get_associated_token_address(&reserve_usdc, &usdc_mint);
    assert_eq!(token_balance(&svm, &usdc_reserve_vault), 500_000 * 10u64.pow(6));

    let borrower = funded_keypair(&mut svm);
    mint_to_wallet(&mut svm, &admin, &wsol_mint, &admin, &borrower.pubkey(), 100 * 10u64.pow(9));

    let (margin, _) = margin_pda(&borrower.pubkey());
    let res = send(&mut svm, &borrower, &[ix_user_create_margin(&borrower.pubkey(), &borrower.pubkey())], &[]);
    assert!(res.is_ok(), "user_create_margin failed: {res:?}");

    let deposit_amount = 10 * 10u64.pow(9);
    let res = send(&mut svm, &borrower, &[ix_user_deposit_collateral(&borrower.pubkey(), &margin, &wsol_mint, deposit_amount)], &[]);
    assert!(res.is_ok(), "deposit WSOL collateral failed: {res:?}");


    let borrow_amount = 500 * 10u64.pow(6);
    let remaining = with_oracles(collateral_group_metas(&wsol_mint, &margin), &oracles);
    let res = send(
        &mut svm,
        &borrower,
        &[ix_user_borrow(&borrower.pubkey(), &margin, &usdc_mint, borrow_amount, u128::MAX, &remaining)],
        &[],
    );
    assert!(res.is_ok(), "user_borrow failed: {res:?}");

    let margin_usdc_vault = get_associated_token_address(&margin, &usdc_mint);
    assert_eq!(token_balance(&svm, &margin_usdc_vault), borrow_amount);

    let repay_amount = 200 * 10u64.pow(6);
    let res = send(&mut svm, &borrower, &[ix_user_repay_from_margin(&borrower.pubkey(), &margin, &usdc_mint, repay_amount, false)], &[]);
    assert!(res.is_ok(), "user_repay_from_margin failed: {res:?}");
    assert_eq!(token_balance(&svm, &margin_usdc_vault), borrow_amount - repay_amount);

    let mut remaining = collateral_group_metas(&usdc_mint, &margin);
    remaining.extend(debt_group_metas(&usdc_mint, &margin));
    let remaining = with_oracles(remaining, &oracles);
    let withdraw_amount = 1 * 10u64.pow(9);
    let res = send(
        &mut svm,
        &borrower,
        &[ix_user_withdraw_collateral(&borrower.pubkey(), &margin, &wsol_mint, withdraw_amount, 0, &remaining)],
        &[],
    );
    assert!(res.is_ok(), "user_withdraw_collateral failed: {res:?}");

    let borrower_wsol_wallet = get_associated_token_address(&borrower.pubkey(), &wsol_mint);
    assert_eq!(token_balance(&svm, &borrower_wsol_wallet), 90 * 10u64.pow(9) + withdraw_amount);

    let res = send(&mut svm, &lender, &[ix_lender_redeem(&lender.pubkey(), &usdc_mint, 1_000 * 10u64.pow(6), 1)], &[]);
    assert!(res.is_ok(), "lender_redeem failed: {res:?}");
}
