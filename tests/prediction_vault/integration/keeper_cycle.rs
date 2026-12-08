//! R2-12 (Medium, privileged; from PV-02) and R2-24 (Low; from PV-03), in the vault's own harness: live prediCt,
//! Jupiter and the CASH/USDC whirlpool as real bytecode, and the current Vanna core. Written against 9f6e95a, where they
//! failed; they now assert the fixes: a per-pool loss budget for below-par merges (`LossBudget`, `MERGE_LOSS_BUDGET_BPS`
//! per `MERGE_LOSS_WINDOW_SECS`) and `merge_and_deposit(swap_data, max_sets)`. Also a pure cross-check that the core
//! R2-04 test replicates this crate's own Vanna arithmetic.

use crate::base::*;
use anchor_lang::prelude::Pubkey;
use outcome_yield_pool::state::PoolError;
use outcome_yield_pool::state::{
    CASH_MINT, LOSS_PPB, MAX_SWAP_LOSS_BPS_CAP, MERGE_LOSS_BUDGET_BPS, MERGE_LOSS_WINDOW_SECS, SWAP_DUST_UNITS,
    USDC_MINT,
};
use solana_keypair::Keypair;
use solana_signer::Signer;

/// Each honest holder's deposit (Alice YES, Bob NO), and the complete sets the keeper cycles per round.
const H: u64 = 1_000 * ONE;
const X: u64 = 1_000 * ONE;
const ROUNDS: usize = 20;

/// The swap venue's token accounts in a direct route: every CASH or USDC account the route names that the pool does
/// not own (the whirlpool's two vaults).
fn venue_vaults(env: &Env, p: &Pool, route: &Route) -> Vec<Pubkey> {
    let mut vaults: Vec<Pubkey> = route
        .accounts
        .iter()
        .map(|m| m.pubkey)
        .filter(|k| {
            env.svm.get_account(k).is_some_and(|a| {
                (a.owner == TOKEN_2022 || a.owner == SPL_TOKEN) && a.data.len() >= 165 && {
                    let (mint, owner) = env.token_account_info(k);
                    (mint == CASH_MINT || mint == USDC_MINT) && owner != p.pool
                }
            })
        })
        .collect();
    vaults.sort();
    vaults.dedup();
    vaults
}

/// CASH and USDC held by the venue, both 6 decimals, counted at par.
fn venue_value(env: &Env, vaults: &[Pubkey]) -> u64 {
    vaults.iter().map(|v| env.balance(v)).sum()
}

/// PV-02's model (scratchpad `PV/keeper_cycle.py`), per side: holders own `h`, the keeper cycles `x` complete sets a
/// round through a venue it prices at `bps` below par and exits at par. Returns (holders' loss, keeper's gain) as
/// fractions of `h`. Without a budget; shown for comparison.
fn model(h: f64, x: f64, bps: f64, rounds: usize) -> (f64, f64) {
    let b = bps / 10_000.0;
    let (mut invested, mut total_shares, hold_shares, mut keeper) = (h, h, h, 0.0);
    for _ in 0..rounds {
        let s = x * total_shares / invested;
        total_shares += s;
        invested += x * (1.0 - b);
        keeper += x * b;
        let out = s * invested / total_shares;
        invested -= out;
        total_shares -= s;
        keeper += out - x;
    }
    ((h - hold_shares * invested / total_shares) / h, keeper / h)
}

/// One keeper round: split `X` CASH into its own complete sets (split is fee-free), deposit both sides, try to merge
/// within its allowance, and take both sides back at par. Returns whether the budget let the merge through, and what
/// it cost against par.
fn keeper_round(env: &mut Env, p: &Pool, keeper: &Keypair) -> (bool, u64) {
    let k = keeper.pubkey();
    env.mint_outcome_tokens(keeper, &p.market, X);
    let ky = env.try_deposit_as(p, keeper, true, X, &k).unwrap();
    let kn = env.try_deposit_as(p, keeper, false, X, &k).unwrap();
    // Plus the few pairs the previous round's above-par USDC -> CASH leg split into the pool (shared by both sides).
    let sets = env.complete_sets(p);
    assert!(sets >= X && sets - X < X / 1_000, "setup: the keeper's sets are the merge ({sets})");
    let invested = env.invested(p);
    let merged = match env.merge(p) {
        Ok(_) => true,
        Err(e) => {
            assert_pool_err::<()>(Err(e), PoolError::LossBudgetExceeded);
            assert_eq!(env.complete_sets(p), sets, "a refused merge rolls back whole");
            false
        }
    };
    let cost = if merged { sets - (env.invested(p) - invested) } else { 0 };
    // Out at par: after a merge the YES leg buys CASH with USDC at or above par and splits it, and the split's NO covers
    // the NO leg; after a refused merge both legs are dangling tokens.
    env.try_redeem_as(p, keeper, &k, true, ky, &k).unwrap();
    env.try_redeem_as(p, keeper, &k, false, kn, &k).unwrap();
    (merged, cost)
}

#[test]
fn r2_12_a_keeper_cycling_its_own_sets_cannot_take_more_than_its_per_merge_allowance_from_other_holders() {
    // The finding: the per-merge allowance bounded each merge, not their sum, so a keeper merging its own complete sets
    // over and over took more than it from holders who never acted. The fix bounds the sum: below-par merges may cost
    // the pool at most MERGE_LOSS_BUDGET_BPS of its assets per window (here the same 10 bp as the allowance).
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob) = (env.user(), env.user());
    let a = env.deposit(&p, &alice, true, H);
    let b = env.deposit(&p, &bob, false, H);
    let (alice_start, bob_start) = (env.preview_redeem(&p, true, a), env.preview_redeem(&p, false, b));
    let used_start = env.loss_budget_used(&p);
    println!(
        "R2-12: Alice {H} YES and Bob {H} NO merged by the keeper: worth {alice_start} YES / {bob_start} NO; that merge \
         used {:.3} bp of the pool's {MERGE_LOSS_BUDGET_BPS} bp budget",
        used_start as f64 / 1e5
    );

    let keeper = env.keeper.insecure_clone();
    let vaults = venue_vaults(&env, &p, &env.route(&p, true, X, RouteKind::Direct));
    assert_eq!(vaults.len(), 2, "setup: the whirlpool's two vaults");
    let venue_start = venue_value(&env, &vaults);
    let (mut merge_costs, mut refused) = (Vec::new(), 0);
    let mut alice_prev = alice_start;
    for round in 1..=ROUNDS {
        let (merged, cost) = keeper_round(&mut env, &p, &keeper);
        let alice_now = env.preview_redeem(&p, true, a);
        if merged {
            merge_costs.push(cost);
            assert!(alice_now < alice_prev, "round {round}: a below-par merge of the keeper's sets costs Alice");
        } else {
            refused += 1;
            assert!(
                alice_now + 1 >= alice_prev,
                "round {round}: a refused round costs Alice nothing ({alice_prev} -> {alice_now})"
            );
        }
        if round <= 8 || round % 5 == 0 {
            println!(
                "  round {round:>2}: {}; budget in use {:.3} bp; Alice -{} total ({:.2} bp)",
                if merged {
                    format!("merge of {X} sets cost {cost} ({:.3} bp)", cost as f64 * 1e4 / X as f64)
                } else {
                    "merge refused (LossBudgetExceeded), keeper exits from dangling".to_string()
                },
                env.loss_budget_used(&p) as f64 / 1e5,
                alice_start - alice_now,
                (alice_start - alice_now) as f64 * 1e4 / alice_start as f64
            );
        }
        alice_prev = alice_now;
    }
    let (alice_end, bob_end) = (env.preview_redeem(&p, true, a), env.preview_redeem(&p, false, b));
    let (alice_loss, bob_loss) = (alice_start - alice_end, bob_start - bob_end);
    let venue_gain = venue_value(&env, &vaults) - venue_start;
    let merged = merge_costs.len();
    let b_bps = merge_costs.iter().sum::<u64>() as f64 * 1e4 / (X as f64 * merged as f64);
    let (alice_bps, bob_bps) = (alice_loss as f64 * 1e4 / alice_start as f64, bob_loss as f64 * 1e4 / bob_start as f64);
    println!(
        "  after {ROUNDS} rounds: {merged} merges at {b_bps:.3} bp, {refused} refused; Alice -{alice_loss} YES \
         ({alice_bps:.2} bp), Bob -{bob_loss} NO ({bob_bps:.2} bp); the whirlpool gained {venue_gain} at par; budget in \
         use {:.3} bp, {} CASH units charged in total",
        env.loss_budget_used(&p) as f64 / 1e5,
        env.loss_budget(&p).total_loss
    );
    let (unbounded, _) = model(1.0, X as f64 / H as f64, b_bps, ROUNDS);
    println!(
        "  without the budget (PV-02 model, same cost a merge): holders would lose {:.2} bp after {ROUNDS} rounds",
        unbounded * 1e4
    );
    for bps in [KEEPER_LOSS_BPS as f64, MAX_SWAP_LOSS_BPS_CAP as f64] {
        let (loss, _) = model(1.0, 1.0, bps, 1_000);
        println!(
            "  without the budget, x = H, {bps:>5.1} bp a merge, 1,000 rounds: holders would lose {:.2}%; with it, at most \
             {MERGE_LOSS_BUDGET_BPS} bp a window",
            loss * 100.0
        );
    }

    assert!(refused > 0 && merged > 0, "setup: the budget let some rounds through and stopped the rest");
    assert!(env.loss_budget_used(&p) <= LossBudget::BUDGET_PPB);
    for (who, loss, start) in [("Alice", alice_loss, alice_start), ("Bob", bob_loss, bob_start)] {
        assert!(
            loss * 10_000 <= start * MERGE_LOSS_BUDGET_BPS,
            "R2-12: {who}, who never acted, lost {loss} of {start} ({:.2} bp) to the keeper merging its own sets: more \
             than the pool's {MERGE_LOSS_BUDGET_BPS} bp loss budget",
            loss as f64 * 1e4 / start as f64
        );
    }
}

#[test]
fn r2_12_ok_the_loss_budget_refills_over_its_window_and_merges_resume() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob) = (env.user(), env.user());
    env.deposit(&p, &alice, true, H);
    env.deposit(&p, &bob, false, H);
    let keeper = env.keeper.insecure_clone();

    // Spend the budget: rounds go through until one is refused, and without time passing every later one is too.
    let mut rounds = 0;
    while keeper_round(&mut env, &p, &keeper).0 {
        rounds += 1;
        assert!(rounds < 50, "the budget never ran out");
    }
    let spent = env.loss_budget(&p);
    assert!(!keeper_round(&mut env, &p, &keeper).0, "no refill without time");
    let still = env.loss_budget(&p);
    assert_eq!(
        (still.used_ppb, still.updated_at, still.total_loss),
        (spent.used_ppb, spent.updated_at, spent.total_loss)
    );
    println!("R2-12 refill: {rounds} keeper rounds spent the budget to {:.3} bp", spent.used_ppb as f64 / 1e5);

    // A quarter window refills a quarter of the budget, linearly; that is room for another round.
    let quarter = (MERGE_LOSS_WINDOW_SECS / 4) as i64;
    env.warp(quarter);
    let refill = LossBudget::BUDGET_PPB / 4;
    assert_eq!(env.loss_budget_used(&p), spent.used_ppb - refill);
    let (merged, cost) = keeper_round(&mut env, &p, &keeper);
    assert!(merged, "a quarter window's refill covers one round");
    let after = env.loss_budget(&p);
    let charged = after.used_ppb - (spent.used_ppb - refill);
    println!(
        "  after {quarter}s: {:.3} bp free, a round costing {cost} went through and used {:.3} bp",
        (LossBudget::BUDGET_PPB - spent.used_ppb + refill) as f64 / 1e5,
        charged as f64 / 1e5
    );
    assert_eq!(after.updated_at, env.now());

    // A whole window after the last charge, the budget is empty again and the keeper gets as many rounds as at first.
    env.warp(MERGE_LOSS_WINDOW_SECS as i64);
    assert_eq!(env.loss_budget_used(&p), 0);
    let mut again = 0;
    while keeper_round(&mut env, &p, &keeper).0 {
        again += 1;
        assert!(again < 50, "the budget never ran out");
    }
    println!("  after a full window: {again} rounds before the budget ran out again (first window: {rounds})");
    assert!(again >= rounds, "a full refill allows at least the first window's rounds");
}

#[test]
fn r2_24_a_backlog_the_swap_cannot_absorb_in_one_route_does_not_block_every_merge() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob, whale) = (env.user(), env.user(), env.user());
    // The fixture's whirlpool fills 1M CASH at 2.886 bps (inside the keeper's 10 bps); 3M CASH runs past the tick
    // arrays any single route here can name and reverts in the whirlpool (TickArraySequenceInvalidIndex, 6038).
    let (backlog, fillable) = (3_000_000 * ONE, 1_000_000 * ONE);
    let filled = env.quote(true, fillable);
    let cost_bps = (fillable - filled) as f64 * 1e4 / fillable as f64;
    assert!(cost_bps < KEEPER_LOSS_BPS as f64, "setup: {fillable} fills inside the allowance ({cost_bps:.3} bps)");

    // Alice and Bob's matched deposits wait for a merge; the whale adds a free backlog (split, deposit both sides).
    let a = env.deposit_only(&p, &alice, true, 100 * ONE);
    env.deposit_only(&p, &bob, false, 100 * ONE);
    env.mint_outcome_tokens(&whale, &p.market, backlog);
    let w = whale.pubkey();
    let wy = env.try_deposit_as(&p, &whale, true, backlog, &w).unwrap();
    env.try_deposit_as(&p, &whale, false, backlog, &w).unwrap();
    let sets = env.complete_sets(&p);
    assert_eq!(sets, backlog + 100 * ONE);

    let keeper = env.keeper.insecure_clone();
    let full = env.merge(&p);
    assert!(full.is_err(), "setup: the whole backlog cannot be swapped in one route");

    // The fix: merge part of the backlog. Books before and after must differ by exactly the part merged and its cost.
    let before = (env.dangling(&p, true), env.dangling(&p, false), env.reserve_state(), env.total_assets(&p, true));
    let partial = env.merge_part_as(&p, &keeper, fillable);
    let partial_err = format!("{:?}", partial.as_ref().err().map(|f| &f.err));
    println!(
        "R2-24: backlog {sets} sets; full route -> {:?}; merge_and_deposit(max_sets = {fillable}) -> {}",
        full.err().map(|f| f.err),
        if partial.is_ok() { "ok".to_string() } else { partial_err.clone() }
    );
    assert!(
        partial.is_ok(),
        "R2-24: with {sets} sets waiting and the swap unable to take them in one route, a keeper merge of the \
         {fillable} the market fills at {cost_bps:.3} bps is refused ({partial_err}), and Alice's and Bob's deposits \
         earn nothing until the whale leaves"
    );
    let r = env.reserve_state();
    let usdc_out = r.accounted_liquidity - before.2.accounted_liquidity; // the pool held no idle USDC before
    let loss = fillable - usdc_out;
    assert_eq!((env.dangling(&p, true), env.dangling(&p, false)), (before.0 - fillable, before.1 - fillable));
    assert_eq!(env.complete_sets(&p), sets - fillable, "the rest of the backlog waits, untouched");
    assert_eq!(
        (env.balance(&p.pool_cash), env.balance(&p.pool_usdc)),
        (0, 0),
        "every merged CASH swapped, every USDC lent"
    );
    assert!(
        usdc_out + 5 >= filled && usdc_out <= filled + 5,
        "the part swapped at the quoted price: {usdc_out} vs {filled}"
    );
    // Each side lost exactly the swap's cost, less Vanna's share rounding (under a unit per lender).
    let side_drop = before.3 - env.total_assets(&p, true);
    assert!(side_drop >= loss && side_drop - loss <= 2, "side fell {side_drop} for a {loss} swap cost");
    // And the loss budget was charged that cost (beyond fee rounding) against the pool's assets at the merge.
    let charged = (loss - SWAP_DUST_UNITS) as u128 * LOSS_PPB as u128;
    assert_eq!(env.loss_budget_used(&p) as u128, charged.div_ceil(fillable as u128));
    println!(
        "  merged {fillable} for {usdc_out} USDC (cost {loss}, {:.3} bp, charged {:.3} bp of the budget); {} sets wait; \
         each side fell {side_drop}",
        loss as f64 * 1e4 / fillable as f64,
        env.loss_budget_used(&p) as f64 / 1e5,
        env.complete_sets(&p)
    );

    // max_sets of 0 is a no-op; Alice and the whale still exit at par from dangling tokens.
    let snapshot = (env.dangling(&p, true), env.reserve_state());
    env.merge_part_as(&p, &keeper, 0).unwrap();
    assert_eq!((env.dangling(&p, true), env.reserve_state()), snapshot);
    let owner = alice.pubkey();
    let expected = env.preview_redeem(&p, true, a);
    assert_eq!(env.try_redeem_with(&p, &alice, &owner, true, a, &owner, Route::none()).unwrap(), expected);
    let half = wy / 2;
    let expected = env.preview_redeem(&p, true, half);
    assert!(expected <= env.dangling(&p, true));
    assert_eq!(env.try_redeem_with(&p, &whale, &w, true, half, &w, Route::none()).unwrap(), expected);
}

#[test]
fn r2_04_ok_the_core_replica_is_this_crates_own_vanna_arithmetic() {
    // The numbers the core's R2-04 test measured on real Vanna (L, total_supply_shares T, gap),
    // run through the vault's compiled functions as the fixed vault calls them (on T): the same share counts the core
    // replica sends, so the core replica is exact. Vanna pays floor(shares * L / T) >= gap for each.
    use outcome_yield_pool::interface::vanna::{assets_to_shares_up, shares_to_assets_down};
    let (l, t) = (107_869_771_457u64, 100_000_000_000u64);
    assert_eq!(assets_to_shares_up(100 * ONE, t, l).unwrap(), 92_704_378);
    assert_eq!(assets_to_shares_up(10_000 * ONE, t, l).unwrap(), 9_270_437_738);
    assert_eq!(shares_to_assets_down(90_000_000_000, t, l).unwrap(), 97_082_794_311);
    // After 10,000,000 shares were burned at a share price of 1: the 1 USDC exit asks for 1,000,000 shares.
    assert_eq!(assets_to_shares_up(ONE, 100_010_000_000, 100_010_000_000).unwrap(), 1_000_000);
}
