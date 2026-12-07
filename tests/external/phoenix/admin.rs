//! The admin's side: registering Phoenix as the venue, only the protocol admin and only once. The markets a margin may
//! trade are not the admin's to list: they are fixed in the oracle (`MARKETS`), changed only by a program upgrade.
use crate::common::*;
use crate::env::*;
use crate::exchange::PHOENIX;
use anchor_lang::solana_program::instruction::AccountMeta;
use solana_signer::Signer;
use vanna_credit_layer::errors::VannaError;
use vanna_oracle::phoenix::{MARKETS, PYTH_BTC_USD, PYTH_ETH_USD, PYTH_SOL_USD, SCOPE_PRICES};

#[test]
fn only_the_admin_registers_the_venue_and_only_once() {
    let mut env = setup_without_venue();
    let stranger = funded_keypair(&mut env.svm);
    let ix = env.ix_register_venue_by(&stranger.pubkey());
    assert_vanna_error(send(&mut env.svm, &stranger, &[ix], &[]), VannaError::Unauthorized);

    let admin = env.admin.insecure_clone();
    let ix = env.ix_register_venue_by(&admin.pubkey());
    send(&mut env.svm, &admin, &[ix], &[]).unwrap();
    let integration = fetch_integration(&env.svm, &PHOENIX);
    assert!(integration.is_venue);
    let venue = fetch_venue(&env.svm);
    assert_eq!((venue.program_id, venue.oracle, venue.collateral_mint), (PHOENIX, ORACLE, env.phusd));

    env.svm.expire_blockhash();
    let ix = env.ix_register_venue_by(&admin.pubkey());
    // The venue account exists: the system program refuses to create it again (`AccountAlreadyInUse`).
    assert_custom_error(send(&mut env.svm, &admin, &[ix], &[]), 0);
}

#[test]
fn the_venue_oracle_is_its_own_program() {
    let mut env = setup_without_venue();
    let admin = env.admin.insecure_clone();
    for oracle in [vanna_credit_layer::ID, PHOENIX, VALIDATOR] {
        let mut ix = env.ix_register_venue_by(&admin.pubkey());
        ix.accounts[4] = AccountMeta::new_readonly(oracle, false);
        assert_vanna_error(send(&mut env.svm, &admin, &[ix], &[]), VannaError::InvalidVenueAccount);
    }
}

#[test]
fn the_venue_pays_out_in_an_allowed_token() {
    let mut env = setup_without_venue();
    let admin = env.admin.insecure_clone();
    let a = admin.pubkey();
    send(&mut env.svm, &admin, &[ix_admin_set_token_allowed(&a, &env.phusd, false)], &[]).unwrap();
    let ix = env.ix_register_venue_by(&a);
    assert_vanna_error(send(&mut env.svm, &admin, &[ix], &[]), VannaError::AssetNotCollateralEnabled);
}

#[test]
fn phoenix_is_closed_until_the_venue_is_registered() {
    let mut env = setup_without_venue();
    let t = env.trader(1_000 * UNIT);
    assert!(env.fund(&t, 500 * UNIT).is_err());
    assert_eq!(env.phoenix(&t).collateral, 0);
}

#[test]
fn the_five_markets_and_their_index_prices() {
    let symbols: Vec<&str> = MARKETS.iter().map(|m| m.symbol).collect();
    assert_eq!(symbols, ["SOL", "ETH", "BTC", "NVDA", "TSLA"]);
    let caps: Vec<u32> = MARKETS.iter().map(|m| m.max_leverage_bps).collect();
    assert_eq!(caps, [50_000, 50_000, 50_000, 30_000, 30_000], "5x for SOL, ETH and BTC, 3x for the stocks");

    // Pyth's own price accounts for the real BTC, ETH and SOL feeds.
    assert_eq!(PYTH_BTC_USD, pyth_account(&feed_id(BTC_FEED)));
    assert_eq!(PYTH_ETH_USD, pyth_account(&feed_id(ETH_FEED)));
    assert_eq!(PYTH_SOL_USD, pyth_account(&feed_id(SOL_FEED)));
    // Kamino's Scope prices: SOL (checked against Pyth), NVDAx and TSLAx.
    assert_eq!(SCOPE_PRICES.to_string(), crate::common::oracles::SCOPE_PRICES);
    let scope: Vec<(&str, u16, u16)> = MARKETS
        .iter()
        .filter(|m| m.index_price.scope_prices == SCOPE_PRICES)
        .map(|m| (m.symbol, m.index_price.scope_chain[0], m.index_price.scope_twap_chain[0]))
        .collect();
    assert_eq!(scope, [("SOL", 3, 455), ("NVDA", 332, 269), ("TSLA", 338, 273)]);
    for market in MARKETS {
        let index = market.index_price;
        assert_eq!(index.max_confidence_bps, 200, "{}", market.symbol);
        let (age, twap) = if market.max_leverage_bps == 50_000 { (120, 1_000) } else { (300, 500) };
        assert_eq!((index.max_age_secs, index.max_twap_divergence_bps), (age, twap), "{}", market.symbol);
    }
}
