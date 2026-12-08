//! The gamma shares as a margin's collateral. A margin reaches a gamma vault only through `margin_execute`, and the
//! validator permits two calls there: `gamma_deposit` and `gamma_withdraw`, into the three vaults the oracle lists.
//! The core keeps every token the call moves inside the margin. The oracle prices the share from the vault's real
//! accounts: its idle USDC, its options position at the venue's cost to close it, and its Phoenix account. A margin
//! borrows against its shares and is closed out like any other.
use crate::common::*;
use crate::env::{events, Asset};
use crate::flows::{sizing, write_and_fill};
use crate::harness::*;
use crate::world::*;
use anchor_lang::prelude::*;
use anchor_lang::solana_program::instruction::{AccountMeta, Instruction};
use anchor_lang::InstructionData;
use solana_keypair::Keypair;
use solana_signer::Signer as SvmSigner;
use vanna_credit_layer::errors::VannaError;
use vanna_hedging_vault::instruction as hi;
use vanna_hedging_vault::state::GammaWithdrawn;
use vanna_options::state::CONTRACT;
use vanna_oracle::OracleError;
use vanna_validator::gamma::{GAMMA_VAULT, USER_SHARES, USER_USDC};
use vanna_validator::ValidatorError;

const TOKEN: Pubkey = anchor_spl::token::ID;

/// A margin with `usdc` of its own, `into` of it put into `asset`'s gamma vault through the validator.
fn holder(g: &mut GammaWorld, asset: Asset, usdc: u64, into: u64) -> (Margin, u64) {
    let m = g.w.margin(usdc);
    g.margin_deposit(&m, asset, into).unwrap_or_else(|e| panic!("{asset:?} margin deposit: {:#?}", e.meta.logs));
    let shares = g.share_vault(&m, asset);
    (m, shares)
}

fn usdc_of(g: &GammaWorld, owner: &Pubkey) -> u64 {
    token_balance_or_zero(&g.w.v.ctx.svm, &get_associated_token_address(owner, &g.w.usdc))
}

#[test]
fn a_margin_holds_each_gamma_vaults_shares_at_the_oracles_price() {
    let mut g = GammaWorld::new();
    for asset in Asset::ALL {
        // Another holder first, so the margin's later withdrawal is paid from idle cash.
        let alice = format!("alice-{}", asset.symbol());
        g.holder(&alice, 20_000 * UNIT);
        g.deposit(asset, &alice, 20_000 * UNIT).unwrap();

        let (m, shares) = holder(&mut g, asset, 20_000 * UNIT, 10_000 * UNIT);
        assert_eq!(g.usdc_vault(&m), 10_000 * UNIT, "{asset:?}: the USDC left the margin");
        assert!(shares > 0);
        let (value, checks) = g.share_usd(asset, shares);
        assert_eq!(checks & 0b111, 0b111, "{asset:?}: fresh and confident");
        assert!(value > 9_990.0 && value <= 10_000.0, "{asset:?}: ${value:.2} of shares for $10,000");

        // The keeper writes the weekly calls and hedges: the oracle now reads the options position and the perp too.
        let (amount, fill) = sizing(asset);
        let premium = write_and_fill(&mut g, asset, amount, fill);
        g.move_margin(asset, true, 6_000 * UNIT).unwrap();
        g.hedge(asset, true, g.gamma(asset).lots(amount / 3)).unwrap();
        let (value, _) = g.share_usd(asset, shares);
        eprintln!("[{}] the margin's shares: ${value:.2} with the calls written (premium ${:.2})", asset.symbol(), premium as f64 / 1e6);
        assert!(value > 9_900.0 && value < 10_100.0, "{asset:?}: ${value:.2}");

        // Out again through the validator, at the vault's own value: about what the oracle said.
        let meta = g.margin_withdraw(&m, asset, shares).unwrap_or_else(|e| panic!("{asset:?} withdraw: {:#?}", e.meta.logs));
        let withdrawn = &events::<GammaWithdrawn>(&meta)[0];
        assert!(!withdrawn.queued);
        let paid = withdrawn.usdc_out;
        assert_eq!(g.share_vault(&m, asset), 0);
        assert_eq!(g.usdc_vault(&m), 10_000 * UNIT + paid, "{asset:?}: paid into the margin's own USDC vault");
        let gap = (paid as f64 / 1e6 - value).abs() / value;
        eprintln!("[{}] paid ${:.2} for shares the oracle valued at ${value:.2} ({} CU)", asset.symbol(), paid as f64 / 1e6, meta.compute_units_consumed);
        assert!(gap < 0.01, "{asset:?}: the oracle within 1% of the vault's exit value");
    }
}

#[test]
fn the_validator_permits_gamma_deposit_and_gamma_withdraw_and_nothing_else() {
    let mut g = GammaWorld::new();
    let asset = Asset::Eth;
    let (m, shares) = holder(&mut g, asset, 20_000 * UNIT, 10_000 * UNIT);
    let call = g.deposit_ix(asset, m.margin, 1_000 * UNIT, 0);
    let refused = [
        hi::RequestGammaWithdrawal { shares: 1 }.data(),
        hi::ClaimGammaWithdrawal { gti: 1, atb: 1 }.data(),
        hi::CancelGammaWithdrawal {}.data(),
        hi::GammaExitProRata { gti: 1, atb: 1, shares: 1 }.data(),
        hi::GammaWriteCalls { gti: 1, atb: 1, amount: 1, min_usdc: 1, collateral: 1, ttl_secs: 0 }.data(),
        hi::GammaCoverCalls { amount: 1, max_usdc: 1, ttl_secs: 0 }.data(),
        hi::GammaAddCallCollateral { amount: 1 }.data(),
        hi::GammaCancelOrder { intent_id: 1 }.data(),
        hi::GammaHedge { gti: 1, atb: 1, buy: true, lots: 1 }.data(),
        hi::GammaMoveMargin { gti: 1, atb: 1, into_phoenix: false, amount: 1 }.data(),
        hi::UpdateGammaVault { params: gamma_params() }.data(),
        hi::SetGammaDepositsOpen { open: false }.data(),
        vec![],
        vec![0; 4],
    ];
    for data in refused {
        let ix = Instruction { data, ..call.clone() };
        assert_custom_error(g.run(&m, asset, &ix), validator_error(ValidatorError::CallNotAllowed));
    }
    // The queue, built as a holder builds it: refused, because it moves the shares out of the margin before paying.
    let request = g.request_ix(asset, m.margin, shares);
    assert_custom_error(g.run(&m, asset, &request), validator_error(ValidatorError::CallNotAllowed));
    let exit = g.exit_pro_rata_ix(asset, m.margin, shares);
    assert_custom_error(g.run(&m, asset, &exit), validator_error(ValidatorError::CallNotAllowed));
    // A deposit with data past its bound, or with its accounts cut short.
    let mut ix = call.clone();
    ix.data.push(0);
    assert_custom_error(g.run(&m, asset, &ix), validator_error(ValidatorError::CallNotAllowed));
    let mut ix = call.clone();
    ix.accounts.truncate(30);
    assert_custom_error(g.run(&m, asset, &ix), validator_error(ValidatorError::WrongAccountCount));
    // A zero amount.
    let ix = g.deposit_ix(asset, m.margin, 0, 0);
    assert_custom_error(g.run(&m, asset, &ix), validator_error(ValidatorError::ZeroAmount));
    assert_eq!(g.share_vault(&m, asset), shares, "nothing moved");
    assert_eq!(g.usdc_vault(&m), 10_000 * UNIT);
}

#[test]
fn only_the_three_listed_gamma_vaults_are_allowed_or_priced() {
    let mut g = GammaWorld::new();
    let asset = Asset::Eth;
    // A fourth gamma vault of the same program: another token's calls, hedged on ETH's market.
    let mint = g.w.v.new_spot_mint("unlisted-eth", 8);
    let other = g.unlisted_gamma(mint, asset);
    let admin = g.admin();
    g.try_create_gamma_vault_as(admin, &other, gamma_params()).unwrap_or_else(|l| panic!("{}", l.join("\n")));
    let (m, _) = holder(&mut g, asset, 20_000 * UNIT, 10_000 * UNIT);

    let mut call = g.deposit_ix(asset, m.margin, 1_000 * UNIT, 0);
    call.accounts[GAMMA_VAULT].pubkey = other.gamma_vault;
    assert_custom_error(g.run(&m, asset, &call), validator_error(ValidatorError::GammaVaultNotAllowed));
    // A basis vault named where a gamma vault goes.
    let mut call = g.deposit_ix(asset, m.margin, 1_000 * UNIT, 0);
    call.accounts[GAMMA_VAULT].pubkey = g.w.v.vault(asset).basis_vault;
    assert_custom_error(g.run(&m, asset, &call), validator_error(ValidatorError::GammaVaultNotAllowed));

    // Nor will the oracle price its share: not from the unlisted vault, not from another listed vault's, and not
    // a gamma vault as a basis vault or the reverse.
    let a = g.w.admin.pubkey();
    let admin = g.w.admin.insecure_clone();
    let mut keys = g.gamma_keys(asset);
    keys.extend([other.gamma_vault, other.share_mint, other.vault_usdc, other.options_position, other.trader]);
    let sol = g.gamma(Asset::Sol).clone();
    let basis = g.w.v.vault(asset).basis_vault;
    keys.push(basis);
    let eth_vault = g.gamma(asset).gamma_vault;
    let attempts = [
        (other.share_mint, SourceKind::PhoenixGamma, gamma_oracle(&other.gamma_vault), OracleError::InvalidGammaVault),
        (sol.share_mint, SourceKind::PhoenixGamma, gamma_oracle(&eth_vault), OracleError::InvalidGammaVault),
        (other.share_mint, SourceKind::PhoenixGamma, gamma_oracle(&basis), OracleError::InvalidGammaVault),
        (other.share_mint, SourceKind::PhoenixBasis, basis_oracle(&eth_vault), OracleError::InvalidBasisVault),
    ];
    for (mint, kind, config, error) in attempts {
        let ix = ix_set_price_source_as(&a, &mint, kind, config, &keys);
        assert_custom_error(g.w.send_v0(&admin, &[compute_budget(), ix]), oracle_error(error));
    }
    // Its settings beyond the vault are refused too: only the vault and the vault program are set.
    let config = OracleConfig { max_age_secs: 60, ..gamma_oracle(&eth_vault) };
    let ix = ix_set_price_source_as(&a, &g.gamma(asset).share_mint, SourceKind::PhoenixGamma, config, &keys);
    assert_custom_error(g.w.send_v0(&admin, &[compute_budget(), ix]), oracle_error(OracleError::InvalidOracleConfig));
}

#[test]
fn the_shares_and_the_usdc_stay_the_margins_own() {
    let mut g = GammaWorld::new();
    let asset = Asset::Eth;
    let (m, shares) = holder(&mut g, asset, 20_000 * UNIT, 10_000 * UNIT);
    let other = g.w.margin(10_000 * UNIT);
    let share_mint = g.gamma(asset).share_mint;
    let thief = g.w.wallet(0);
    let t = thief.pubkey();
    g.w.send(&thief, &[ix_create_vault(&t, &t, &share_mint, &TOKEN)]).unwrap();
    // The shares paid to someone else's account.
    let mut call = g.deposit_ix(asset, m.margin, 1_000 * UNIT, 0);
    call.accounts[USER_SHARES as usize].pubkey = get_associated_token_address(&t, &share_mint);
    assert_vanna_error(g.run(&m, asset, &call), VannaError::InvalidCallAccounts);
    // USDC taken from another margin's vault.
    let mut call = g.deposit_ix(asset, m.margin, 1_000 * UNIT, 0);
    call.accounts[USER_USDC as usize].pubkey = margin_vault_ata(&other.margin, &g.w.usdc);
    assert_vanna_error(g.run(&m, asset, &call), VannaError::InvalidCallAccounts);
    // A withdrawal paid to someone else.
    let mut call = g.withdraw_ix(asset, m.margin, shares, 0);
    call.accounts[USER_USDC as usize].pubkey = get_associated_token_address(&t, &g.w.usdc);
    assert_vanna_error(g.run(&m, asset, &call), VannaError::InvalidCallAccounts);
    // Someone else in the user's place.
    let mut call = g.withdraw_ix(asset, m.margin, shares, 0);
    call.accounts[0] = AccountMeta::new(t, false);
    assert_vanna_error(g.run(&m, asset, &call), VannaError::InvalidCallAccounts);
    assert_eq!(g.share_vault(&m, asset), shares);
    assert_eq!(g.usdc_vault(&m), 10_000 * UNIT);
    assert_eq!(g.usdc_vault(&other), 10_000 * UNIT);
}

#[test]
fn the_oracle_needs_every_account_of_the_position_and_prices_stale_marks_cautiously() {
    let mut g = GammaWorld::new();
    let asset = Asset::Eth;
    let a = g.gamma(asset).clone();
    g.holder("alice", 20_000 * UNIT);
    g.deposit(asset, "alice", 20_000 * UNIT).unwrap();
    let (m, shares) = holder(&mut g, asset, 20_000 * UNIT, 10_000 * UNIT);
    let (amount, fill) = sizing(asset);
    write_and_fill(&mut g, asset, amount, fill);
    let (fresh, _) = g.share_usd(asset, shares);
    let spot = usd(asset.start_price());
    let fresh_cost = g.series(&a.call).short_cost(spot, g.now(), &g.venue().limits);

    // A key left out fails the valuation; it never values the share without the calls it owes.
    let keys: Vec<Pubkey> = g.oracle_keys(&[asset]).into_iter().filter(|key| *key != a.call).collect();
    assert_custom_error(g.share_value_with(asset, shares, &keys), oracle_error(OracleError::InvalidPriceSource));
    let keys: Vec<Pubkey> = g.oracle_keys(&[asset]).into_iter().filter(|key| *key != a.options_position).collect();
    assert_custom_error(g.share_value_with(asset, shares, &keys), oracle_error(OracleError::InvalidPriceSource));

    // The operator's mark goes stale: the vault stops moving value between holders, and the oracle keeps pricing,
    // with each call at the venue's own cost to close it without a mark (above the mark's).
    g.warp_secs(200);
    assert!(refused(g.margin_withdraw(&m, asset, shares), "OptionMarkStale"));
    assert!(refused(g.margin_deposit(&m, asset, 1_000 * UNIT), "OptionMarkStale"));
    let (stale, checks) = g.share_usd(asset, shares);
    let stale_cost = g.series(&a.call).short_cost(spot, g.now(), &g.venue().limits);
    eprintln!(
        "[ETH] the margin's shares: ${fresh:.2} at the mark, ${stale:.2} with it stale (a call costs ${:.2}, then ${:.2})",
        fresh_cost as f64 / 1e6,
        stale_cost as f64 / 1e6
    );
    assert_eq!(checks & 0b111, 0b111, "the spot is fresh");
    // Exactly the margin's part of the venue's dearer close: (intrinsic + maintenance) and its discount, not the mark.
    assert!(stale_cost > fresh_cost);
    let more = (stale_cost - fresh_cost) as f64 / 1e6 * amount as f64 / CONTRACT as f64;
    let part = shares as f64 / g.supply(asset) as f64;
    assert!(((fresh - stale) - more * part).abs() < 0.05, "${fresh:.2} to ${stale:.2}: ${:.2} expected", more * part);
    // The margin is still valued: its shares go home while it stays healthy.
    g.withdraw_shares(&m, asset, shares / 2).unwrap_or_else(|e| panic!("withdraw shares: {:#?}", e.meta.logs));
    assert_eq!(g.share_vault(&m, asset), shares - shares / 2);
}

#[test]
fn a_margin_borrows_against_its_gamma_shares_and_is_closed_out_when_the_line_moves_past_it() {
    let mut g = GammaWorld::new();
    let liquidator: Keypair = g.w.wallet(100_000 * UNIT);
    let mut margins = Vec::new();
    for asset in Asset::ALL {
        // A holder's $20,000 first: the vault has the idle cash to pay the liquidator out.
        let alice = format!("alice-{}", asset.symbol());
        g.holder(&alice, 20_000 * UNIT);
        g.deposit(asset, &alice, 20_000 * UNIT).unwrap();
        // $4,000 of its own and $10,000 borrowed, all in the vault: $14,000 of shares carry $10,000 of debt.
        let m = g.w.margin(4_000 * UNIT);
        g.borrow(&m, 10_000 * UNIT).unwrap_or_else(|e| panic!("{asset:?} borrow: {:#?}", e.meta.logs));
        g.margin_deposit(&m, asset, 14_000 * UNIT).unwrap_or_else(|e| panic!("{asset:?} deposit: {:#?}", e.meta.logs));
        let (amount, fill) = sizing(asset);
        write_and_fill(&mut g, asset, amount, fill);
        assert!(g.liquidate(&liquidator, &m).is_err(), "{asset:?}: a healthy margin is not liquidated");
        // Nor borrowed past the borrow line (1.25): $7,000 more would be $21,000 against $17,000.
        assert!(g.borrow(&m, 7_000 * UNIT).is_err(), "{asset:?}: past the borrow line");
        margins.push((asset, m));
    }
    // The protocol raises its lines: liquidation under 1.5, borrowing under 2.0. Every margin is now under.
    g.w.set_lines(15_000, 20_000);
    for (asset, m) in &margins {
        let asset = *asset;
        let shares = g.share_vault(m, asset);
        let (value, _) = g.share_usd(asset, shares);
        let l = liquidator.pubkey();
        let before = usdc_of(&g, &l);
        let meta = g.liquidate(&liquidator, m).unwrap_or_else(|e| panic!("{asset:?} liquidation: {:#?}", e.meta.logs));
        let repaid = before - usdc_of(&g, &l);
        let seized = g.shares(asset, l);
        assert_eq!(g.w.debt_shares(m), 0, "{asset:?}: the debt is repaid");
        assert!(seized > 0 && seized <= shares, "{asset:?}: {seized} of {shares} shares taken");
        // The liquidator leaves the vault like any holder, out of its idle cash.
        let ix = g.withdraw_ix(asset, l, seized, 0);
        let exit = g.w.send_v0(&liquidator, &[compute_budget(), ix]).unwrap_or_else(|e| panic!("{asset:?} exit: {:#?}", e.meta.logs));
        let out = usdc_of(&g, &l) - (before - repaid);
        assert!(!events::<GammaWithdrawn>(&exit)[0].queued, "{asset:?}: paid at once");
        eprintln!(
            "[{}] ${value:.2} of shares on $10,000 of debt: repaid ${:.2}, took {:.2} shares, left the vault with ${:.2} ({} CU)",
            asset.symbol(),
            repaid as f64 / 1e6,
            seized as f64 / 1e6,
            out as f64 / 1e6,
            meta.compute_units_consumed,
        );
        assert!(out > repaid, "{asset:?}: the liquidator is paid more than it repaid");
    }
}

#[test]
fn a_margins_call_into_one_gamma_vault_fits_a_transaction() {
    let mut g = GammaWorld::new();
    let m = g.w.margin(30_000 * UNIT);
    let u = m.authority();
    for asset in Asset::ALL {
        let (amount, fill) = sizing(asset);
        let alice = format!("alice-{}", asset.symbol());
        g.holder(&alice, 20_000 * UNIT);
        g.deposit(asset, &alice, 20_000 * UNIT).unwrap();
        write_and_fill(&mut g, asset, amount, fill);
    }
    for asset in Asset::ALL {
        let call = g.deposit_ix(asset, m.margin, 5_000 * UNIT, 0);
        let share_mint = g.gamma(asset).share_mint;
        let ixs = vec![compute_budget(), ix_create_vault(&u, &m.margin, &share_mint, &TOKEN), g.ix_execute(&m, asset, &call)];
        let locks = locked_accounts(&u, &ixs);
        eprintln!("deposit into {} holding {} gamma vaults: {locks} accounts", asset.symbol(), g.held(&m).len());
        if locks > ACCOUNT_LOCK_LIMIT {
            // Each vault held adds its oracle accounts; a client keeps a margin in few vaults at a time.
            assert!(!g.held(&m).is_empty(), "a call into the first vault must fit");
            break;
        }
        let meta = g.run(&m, asset, &call).unwrap_or_else(|e| panic!("{asset:?}: {:#?}", e.meta.logs));
        eprintln!("  {} CU", meta.compute_units_consumed);
        assert!(meta.compute_units_consumed < 1_000_000);
    }
}
