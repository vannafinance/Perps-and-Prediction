use crate::common::*;
use crate::env::*;
use anchor_lang::prelude::*;
use litesvm::types::TransactionResult;
use solana_keypair::Keypair;
use solana_signer::Signer as SvmSigner;
use vanna_credit_layer::errors::VannaError;

const ENTRY: u16 = 210;

struct Griefed {
    env: Env,
    scope: Pubkey,
    token: Pubkey,
    user: Keypair,
    margin: Pubkey,
    liquidator: Keypair,
}

fn griefed() -> Griefed {
    let mut env = setup();
    let scope = Pubkey::new_unique();
    let now = env.now();
    set_scope_prices(&mut env.svm, &scope, &[(ENTRY, 100_000_000, 8, now)]);
    let a = env.admin.pubkey();
    let admin = env.admin.insecure_clone();
    let token = create_mint(&mut env.svm, &admin, &a, 9);
    let oracle = scope_oracle(&scope, &[ENTRY], &[], 300, 0);
    let ixs = ix_admin_register_asset_with(&a, &a, &token, &anchor_spl::token::ID, oracle, &[], UNCAPPED, true);
    send(&mut env.svm, &admin, &ixs, &[]).unwrap();
    // As on mainnet, the per-margin token limit is on before any margin opens: every margin tracks the tokens it
    // holds, so what a stranger sends it never counts.
    env.admin_send(&[ix_admin_set_token_limit(&a, 6)]).unwrap();

    let (user, margin) = env.user();
    let (sol, usdc) = (env.sol, env.usdc);
    env.deposit(&user, &sol, 10 * SOL).unwrap();
    // 10 SOL against 1,700 USDC taken out: opened with SOL at $220, since at $200 it is under the 1.25 borrow line.
    env.set_sol_price(22_000_000_000);
    let u = user.pubkey();
    let groups = health_groups(&env.svm, &u, &[usdc, sol, token], Some(&usdc), Some(&usdc));
    let oracles = [env.sol_price, env.usdc_price, scope];
    let borrow = ix_user_borrow(&u, &margin, &usdc, 1_700 * USDC, u128::MAX, &with_oracles(groups, &oracles));
    send(&mut env.svm, &user, &[borrow], &[]).unwrap();
    env.give(&u, &usdc, 0);
    let groups = health_groups(&env.svm, &u, &[usdc, sol, token], Some(&usdc), None);
    let take_loan_out = ix_user_withdraw_collateral(&u, &margin, &usdc, 1_700 * USDC, 0, &with_oracles(groups, &oracles));
    send(&mut env.svm, &user, &[take_loan_out], &[]).unwrap();

    let donor = funded_keypair(&mut env.svm);
    let source = env.give(&donor.pubkey(), &token, 1);
    let vault = margin_vault_ata(&margin, &token);
    let donate = [
        ix_create_vault(&donor.pubkey(), &margin, &token, &anchor_spl::token::ID),
        spl_token_interface::instruction::transfer(&spl_token_interface::ID, &source, &vault, &donor.pubkey(), &[], 1).unwrap(),
    ];
    send(&mut env.svm, &donor, &donate, &[]).unwrap();
    env.set_sol_price(15_000_000_000);
    let (liquidator, _, _) = env.liquidator(5_000 * USDC);
    Griefed { env, scope, token, user, margin, liquidator }
}

impl Griefed {
    fn liquidate(&mut self) -> TransactionResult {
        let (usdc, sol, scope, token) = (self.env.usdc, self.env.sol, self.scope, self.token);
        let oracles = [self.env.sol_price, self.env.usdc_price, scope];
        let ixs = close_out_ixs(&self.env.svm, &self.liquidator.pubkey(), &self.user.pubkey(), &[usdc, sol, token], &oracles);
        let liquidator = self.liquidator.insecure_clone();
        send(&mut self.env.svm, &liquidator, &ixs, &[])
    }
}

#[test]
fn o01_one_unit_of_a_token_whose_feed_reads_zero_cannot_block_a_liquidation() {
    let mut griefed = griefed();
    let (now, scope) = (griefed.env.now(), griefed.scope);
    set_scope_prices(&mut griefed.env.svm, &scope, &[(ENTRY, 100_000_000, 8, now)]);
    griefed.liquidate().expect("baseline: a live feed lets the liquidation through");

    let mut griefed = self::griefed();
    let (now, scope) = (griefed.env.now(), griefed.scope);
    set_scope_prices(&mut griefed.env.svm, &scope, &[(ENTRY, 0, 8, now)]);
    let res = griefed.liquidate();
    assert!(
        res.is_ok(),
        "O-01: anyone can send one base unit of a token to a margin, and while that token's Scope entry reads zero the whole valuation reverts, so this margin with $1,500 of live SOL cannot be liquidated: {}",
        res.err().map_or(String::new(), |f| format!("{:?}", f.err))
    );
}

#[test]
fn a_held_token_with_no_price_holds_a_close_out_until_the_admin_delists_it() {
    let mut griefed = griefed();
    let (token, u, margin) = (griefed.token, griefed.user.pubkey(), griefed.margin);
    let user = griefed.user.insecure_clone();
    griefed.env.give(&u, &token, 5 * SOL);
    // The owner holds it from while the margin was healthy: one a close-out could take accepts no new token.
    let (usdc, sol, scope) = (griefed.env.usdc, griefed.env.sol, griefed.scope);
    let oracles = [griefed.env.sol_price, griefed.env.usdc_price, scope];
    let mut deposit = ix_user_deposit_collateral(&u, &margin, &token, 5 * SOL);
    deposit.accounts.extend(with_oracles(held_groups(&griefed.env.svm, &u, &[usdc, sol, token]), &oracles));
    assert_vanna_error(send(&mut griefed.env.svm, &user, &[deposit.clone()], &[]), VannaError::HealthFactorTooLow);
    griefed.env.set_sol_price(20_000_000_000);
    send(&mut griefed.env.svm, &user, &[deposit], &[]).unwrap();
    griefed.env.set_sol_price(15_000_000_000);
    let (now, scope) = (griefed.env.now(), griefed.scope);
    set_scope_prices(&mut griefed.env.svm, &scope, &[(ENTRY, 0, 8, now)]);
    assert_vanna_error(griefed.liquidate(), VannaError::UnpricedCollateral);

    let a = griefed.env.admin.pubkey();
    griefed.env.admin_send(&[ix_admin_set_token_allowed(&a, &token, false)]).unwrap();
    griefed.liquidate().expect("without the unpriced token the margin is seized");
    assert_eq!(token_balance(&griefed.env.svm, &margin_vault_ata(&margin, &griefed.env.sol)), 0);
    assert_eq!(token_balance(&griefed.env.svm, &margin_vault_ata(&margin, &token)), 5 * SOL + 1, "the owner keeps the delisted token");
}

const FLOORED_ENTRY: u16 = 13;
const FLOORED_TWAP: u16 = 456;
const STABLE_FEED: [u8; 32] = [9u8; 32];

fn floored_stable(env: &mut Env, scope: &Pubkey) -> Pubkey {
    let now = env.now();
    set_scope_prices(&mut env.svm, scope, &[(FLOORED_ENTRY, 100_000_000, 8, now), (FLOORED_TWAP, 100_000_000, 8, now)]);
    let feed = set_pyth(&mut env.svm, STABLE_FEED, 100_000_000, -8, now);
    let a = env.admin.pubkey();
    let admin = env.admin.insecure_clone();
    let mint = create_mint(&mut env.svm, &admin, &a, 6);
    let oracle = OracleConfig { pyth_price: feed, max_confidence_bps: 200, ..scope_oracle(scope, &[FLOORED_ENTRY], &[FLOORED_TWAP], 180, 300) };
    let ixs = ix_admin_register_asset_with(&a, &a, &mint, &anchor_spl::token::ID, oracle, &[], UNCAPPED, true);
    send(&mut env.svm, &admin, &ixs, &[]).unwrap();
    mint
}

#[test]
fn o02_a_stablecoin_depeg_is_not_hidden_by_a_floored_scope_entry() {
    let mut env = setup();
    let scope = Pubkey::new_unique();
    let stable = floored_stable(&mut env, &scope);
    let usdc = env.usdc;
    let (user, margin) = env.user();
    let u = user.pubkey();
    env.give(&u, &stable, 1_000 * USDC);
    send(&mut env.svm, &user, &[ix_user_deposit_collateral(&u, &margin, &stable, 1_000 * USDC)], &[]).unwrap();
    let mints = [usdc, env.sol, stable];
    let oracles = [env.sol_price, env.usdc_price, scope, pyth_account(&STABLE_FEED)];
    let groups = health_groups(&env.svm, &u, &mints, Some(&usdc), Some(&usdc));
    let borrow = ix_user_borrow(&u, &margin, &usdc, 790 * USDC, u128::MAX, &with_oracles(groups, &oracles));
    send(&mut env.svm, &user, &[borrow], &[]).expect("borrow while every source says $1.00");
    env.give(&u, &usdc, 0);
    let groups = health_groups(&env.svm, &u, &mints, Some(&usdc), None);
    let take = ix_user_withdraw_collateral(&u, &margin, &usdc, 790 * USDC, 0, &with_oracles(groups, &oracles));
    send(&mut env.svm, &user, &[take], &[]).unwrap();

    let now = env.now();
    set_scope_prices(&mut env.svm, &scope, &[(FLOORED_ENTRY, 97_000_000, 8, now), (FLOORED_TWAP, 95_000_000, 8, now)]);
    set_price(&mut env.svm, &pyth_account(&STABLE_FEED), STABLE_FEED, 85_000_000, 0, -8, now);
    let groups = health_groups(&env.svm, &u, &mints, Some(&usdc), Some(&usdc));
    let more = ix_user_borrow(&u, &margin, &usdc, 50 * USDC, u128::MAX, &with_oracles(groups, &oracles));
    assert_vanna_error(send(&mut env.svm, &user, &[more], &[]), VannaError::PriceTooDivergentFromTwap);

    let (liquidator, _, _) = env.liquidator(2_000 * USDC);
    let ixs = close_out_ixs(&env.svm, &liquidator.pubkey(), &u, &mints, &oracles);
    let liquidation = send(&mut env.svm, &liquidator, &ixs, &[]);
    let _ = (margin, stable);
    assert!(
        liquidation.is_ok(),
        "O-02: Scope's floored $0.97 disagrees with Pyth's $0.85, so the 1,000 tokens count as $850 and $790 of debt is past the 1.1 liquidation line (1.076; at $0.97 it would read 1.228): {}",
        liquidation.err().map_or(String::new(), |f| format!("{:?}", f.err))
    );
}

#[test]
fn o02_mainnet_does_not_price_usdc_or_usdt_through_a_floored_scope_entry() {
    let config: serde_json::Value = serde_json::from_str(include_str!("../../scripts/config/mainnet.json")).unwrap();
    let floored = [13u64, 16];
    for asset in ["usdc", "usdt"] {
        let chain = config["assets"][asset]["oracle"]["scope"]["chain"].as_array().unwrap();
        let entry = chain[0].as_u64().unwrap();
        assert!(
            !floored.contains(&entry),
            "O-02: {asset} uses Scope entry {entry}. Live OracleMappings 4zh6bmb77qX2CL7t5AJYCqa6YqFafbz3QJNeFvZjLowg give it type 33 (CappedFloored) with cap entry 12 = $1.00 and floor entry 189 = $0.97, so a depeg below $0.97 reads as $0.97 with a fresh timestamp"
        );
    }
}
