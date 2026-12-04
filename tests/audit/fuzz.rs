use crate::common::*;
use crate::env::*;
use anchor_lang::prelude::*;
use solana_keypair::Keypair;
use solana_signer::Signer as SvmSigner;

const BORROWERS: usize = 5;
const LENDERS: usize = 3;
const LIQUIDATORS: usize = 2;

struct World {
    env: Env,
    borrowers: Vec<Keypair>,
    lenders: Vec<Keypair>,
    liquidators: Vec<(Keypair, Pubkey, Pubkey)>,
    sol_price: i64,
    stats: [u64; 14],
}

fn world(seed_liquidity: u64) -> World {
    let mut env = setup_with_lenders(0, 0);
    let (usdc, sol) = (env.usdc, env.sol);
    let mut lenders = Vec::new();
    for _ in 0..LENDERS {
        lenders.push(env.lender(&usdc, seed_liquidity));
    }
    let sol_lender = env.lender(&sol, 1_000 * SOL);
    lenders.push(sol_lender);
    let mut borrowers = Vec::new();
    for _ in 0..BORROWERS {
        borrowers.push(env.user().0);
    }
    let mut liquidators = Vec::new();
    for _ in 0..LIQUIDATORS {
        liquidators.push(env.liquidator(0));
    }
    let treasury = env.treasury.pubkey();
    env.give(&treasury, &sol, 0);
    World { env, borrowers, lenders, liquidators, sol_price: SOL_AT_200, stats: [0; 14] }
}

fn holders(w: &World) -> Vec<Pubkey> {
    let mut keys: Vec<Pubkey> = w.borrowers.iter().map(|k| k.pubkey()).collect();
    keys.extend(w.lenders.iter().map(|k| k.pubkey()));
    keys.extend(w.liquidators.iter().map(|(k, _, _)| k.pubkey()));
    keys.push(w.env.treasury.pubkey());
    keys.push(w.env.admin.pubkey());
    keys
}

fn total_of(w: &World, mint: &Pubkey) -> u128 {
    let mut total = u128::from(w.env.balance_or_zero(&w.env.reserve_vault(mint)));
    for key in holders(w) {
        total += u128::from(w.env.balance_or_zero(&get_associated_token_address(&key, mint)));
        total += u128::from(w.env.balance_or_zero(&margin_vault_ata(&margin_pda(&key).0, mint)));
    }
    total
}

fn check(w: &World, step: u64, last: &str) {
    for mint in [w.env.usdc, w.env.sol] {
        let reserve = fetch_reserve(&w.env.svm, &mint);
        let raw = token_balance(&w.env.svm, &w.env.reserve_vault(&mint));
        assert!(raw >= reserve.accounted_liquidity_assets, "step {step} after {last}: the pool holds less than it accounts for");
        assert!(
            u128::from(reserve.accrued_protocol_fees) <= u128::from(reserve.accounted_liquidity_assets) + u128::from(reserve.total_borrow_assets),
            "step {step} after {last}: fees exceed the pool"
        );
        assert!(
            mint_supply(&w.env.svm, &share_mint_pda(&mint).0) <= reserve.total_supply_shares,
            "step {step} after {last}: more share tokens than accounted shares"
        );
        let mut sum = 0u128;
        for key in holders(w) {
            let margin = margin_pda(&key).0;
            let position = debt_position_pda(&margin, &reserve_pda(&mint).0).0;
            if w.env.svm.get_account(&position).is_some_and(|account| !account.data.is_empty()) {
                sum += fetch_debt_position(&w.env.svm, &margin, &mint).borrow_shares;
            }
        }
        assert_eq!(sum, reserve.total_borrow_shares, "step {step} after {last}: position shares do not add up");
    }
    let usdc_supply = mint_supply(&w.env.svm, &w.env.usdc);
    let sol_supply = mint_supply(&w.env.svm, &w.env.sol);
    assert_eq!(total_of(w, &w.env.usdc), u128::from(usdc_supply), "step {step} after {last}: USDC moved outside the known accounts");
    assert_eq!(total_of(w, &w.env.sol), u128::from(sol_supply), "step {step} after {last}: SOL moved outside the known accounts");
}

fn amount(rng: &mut Rng, unit: u64) -> u64 {
    match rng.below(6) {
        0 => rng.between(1, 5),
        1 => rng.between(1, 1_000),
        2 => rng.between(unit / 100, unit),
        3 => rng.between(unit, 100 * unit),
        4 => rng.between(1, 3),
        _ => rng.between(unit, 5_000 * unit),
    }
}

fn step(w: &mut World, rng: &mut Rng) -> &'static str {
    let (usdc, sol) = (w.env.usdc, w.env.sol);
    let who = rng.below(BORROWERS as u64) as usize;
    let user = w.borrowers[who].insecure_clone();
    let u = user.pubkey();
    let margin = margin_pda(&u).0;
    match rng.below(14) {
        0 => {
            let lender = w.lenders[rng.below(LENDERS as u64) as usize].insecure_clone();
            let value = amount(rng, USDC);
            w.env.give(&lender.pubkey(), &usdc, value);
            if send(&mut w.env.svm, &lender, &[ix_lender_supply(&lender.pubkey(), &usdc, value, 0)], &[]).is_ok() {
                w.stats[0] += 1;
            }
            "supply"
        }
        1 => {
            let lender = w.lenders[rng.below(LENDERS as u64) as usize].insecure_clone();
            let held = w.env.shares_of(&lender.pubkey(), &usdc);
            let value = rng.between(0, held);
            if send(&mut w.env.svm, &lender, &[ix_lender_redeem(&lender.pubkey(), &usdc, value, 0)], &[]).is_ok() {
                w.stats[1] += 1;
            }
            "redeem"
        }
        2 => {
            let value = amount(rng, SOL / 10);
            if w.env.deposit(&user, &sol, value).is_ok() {
                w.stats[2] += 1;
            }
            "deposit"
        }
        3 | 4 => {
            let value = amount(rng, USDC);
            if w.env.borrow(&user, &usdc, value).is_ok() {
                w.stats[3] += 1;
            }
            "borrow"
        }
        5 => {
            let held = w.env.balance_or_zero(&margin_vault_ata(&margin, &sol));
            let value = rng.between(0, held);
            if value > 0 && w.env.withdraw(&user, &sol, value).is_ok() {
                w.stats[4] += 1;
            }
            "withdraw sol"
        }
        6 => {
            let held = w.env.balance_or_zero(&margin_vault_ata(&margin, &usdc));
            let value = rng.between(0, held);
            if value > 0 && w.env.withdraw(&user, &usdc, value).is_ok() {
                w.stats[5] += 1;
            }
            "withdraw usdc"
        }
        7 => {
            let value = amount(rng, USDC);
            if fetch_margin(&w.env.svm, &u).debt_count > 0 && w.env.repay(&user, &usdc, value, false).is_ok() {
                w.stats[6] += 1;
            }
            "repay some"
        }
        8 => {
            if fetch_margin(&w.env.svm, &u).debt_count > 0 && w.env.repay(&user, &usdc, 0, true).is_ok() {
                w.stats[7] += 1;
            }
            "repay all"
        }
        9 => {
            let elapsed = rng.below(30 * 86_400) as i64;
            advance_time(&mut w.env.svm, elapsed);
            let price = w.sol_price;
            w.env.set_sol_price(price);
            w.stats[8] += 1;
            "time"
        }
        10 => {
            let percent = rng.between(70, 130) as i64;
            w.sol_price = (w.sol_price * percent / 100).clamp(100_000_000, 2_000_000_000_000);
            let price = w.sol_price;
            w.env.set_sol_price(price);
            w.stats[9] += 1;
            "price"
        }
        11 | 12 => {
            let (liquidator, usdc_ata, sol_ata) = {
                let entry = &w.liquidators[rng.below(LIQUIDATORS as u64) as usize];
                (entry.0.insecure_clone(), entry.1, entry.2)
            };
            let value = amount(rng, USDC);
            w.env.give(&liquidator.pubkey(), &usdc, value.saturating_mul(2).min(50_000 * USDC));
            if fetch_margin(&w.env.svm, &u).debt_count > 0 {
                let _ = usdc_ata;
                let vault = margin_vault_ata(&margin, &sol);
                let before = [vault, sol_ata].map(|account| w.env.balance_or_zero(&account));
                if w.env.close_out(&liquidator, &u).is_ok() {
                    let after = [vault, sol_ata].map(|account| w.env.balance_or_zero(&account));
                    assert_eq!(after[0], 0, "a close-out empties the margin's SOL");
                    assert_eq!(after[1] - before[1], before[0], "and every SOL goes to the liquidator");
                    assert_eq!(fetch_margin(&w.env.svm, &u).debt_count, 0, "nothing is owed after a close-out");
                    w.stats[10] += 1;
                }
            }
            "liquidate"
        }
        _ => {
            if rng.chance(50) {
                let sender = w.lenders[rng.below(LENDERS as u64) as usize].insecure_clone();
                let value = rng.between(1, 3);
                let source = w.env.give(&sender.pubkey(), &usdc, value);
                let vault_ix = ix_create_vault(&sender.pubkey(), &margin, &usdc, &anchor_spl::token::ID);
                let to = margin_vault_ata(&margin, &usdc);
                let send_ix = spl_token_interface::instruction::transfer(&spl_token_interface::ID, &source, &to, &sender.pubkey(), &[], value).unwrap();
                if send(&mut w.env.svm, &sender, &[vault_ix, send_ix], &[]).is_ok() {
                    w.stats[11] += 1;
                }
                "dust to margin"
            } else {
                let a = w.env.admin.pubkey();
                let treasury = w.env.treasury.pubkey();
                w.env.give(&treasury, &usdc, 0);
                let fees = fetch_reserve(&w.env.svm, &usdc).accrued_protocol_fees;
                if fees > 0 && w.env.admin_send(&[ix_admin_collect_protocol_fees(&a, &usdc, &treasury, fees.min(rng.between(1, 1_000)))]).is_ok() {
                    w.stats[12] += 1;
                }
                "collect fees"
            }
        }
    }
}

fn run(seed: u64, steps: u64, liquidity: u64) -> [u64; 14] {
    let mut rng = Rng(seed);
    let mut w = world(liquidity);
    for at in 0..steps {
        let last = step(&mut w, &mut rng);
        check(&w, at, last);
    }
    w.stats
}

fn steps() -> u64 {
    std::env::var("AUDIT_FUZZ_STEPS").ok().and_then(|value| value.parse().ok()).unwrap_or(600)
}

#[test]
fn random_actions_at_normal_size_keep_every_book_in_balance() {
    let stats = run(audit_seed(), steps(), 100_000 * USDC);
    assert!(stats[3] > 10 && stats[6] + stats[7] > 3, "the run did real work: {stats:?}");
}

#[test]
fn random_actions_in_a_tiny_pool_keep_every_book_in_balance() {
    let stats = run(audit_seed() ^ 0xD057, steps(), 2_000);
    assert!(stats.iter().sum::<u64>() > 50, "the run did real work: {stats:?}");
}
