//! The per-pool budget that caps what below-par merges may cost holders (`state::LossBudget`). No Solidity
//! counterpart: there, merged collateral goes straight into the yield vault, with no swap that could lose.

use outcome_yield_pool::state::{LossBudget, MERGE_LOSS_BUDGET_BPS, MERGE_LOSS_WINDOW_SECS};

const DAY: i64 = MERGE_LOSS_WINDOW_SECS as i64;

#[test]
fn a_merge_is_charged_its_loss_as_a_fraction_of_the_pool_rounded_up() {
    let mut b = LossBudget::default();
    // 2.258 bp of 1,000 CASH, merged into a pool that already holds 1,000 CASH: 1.129 bp of the pool.
    assert_eq!(b.charge(225_800, 2_000_000_000, 100).unwrap(), 112_900);
    assert_eq!(b.charge(1, 30_000, 100).unwrap(), 33_334);
    assert_eq!((b.used_ppb, b.updated_at, b.total_loss), (112_900 + 33_334, 100, 225_801));
}

#[test]
fn the_budget_refuses_what_it_cannot_cover_and_leaves_itself_unchanged() {
    let mut b = LossBudget::default();
    b.charge(9, 10_000, 0).unwrap(); // 9 bp
    let before = b;
    assert!(b.charge(2, 10_000, 0).is_err()); // 9 + 2 > 10 bp
    assert_eq!(b, before);
    b.charge(1, 10_000, 0).unwrap(); // exactly 10 bp
    assert!(b.charge(1, u64::MAX, 0).is_err(), "a full budget refuses even a single unit");
}

#[test]
fn an_empty_pool_cannot_be_charged() {
    assert!(LossBudget::default().charge(0, 0, 0).is_err());
}

#[test]
fn the_budget_refills_linearly_over_the_window() {
    let mut b = LossBudget::default();
    b.charge(10, 10_000, 1_000).unwrap(); // the whole 10 bp
    assert_eq!(b.used_at(1_000), LossBudget::BUDGET_PPB);
    assert_eq!(b.used_at(1_000 + DAY / 2), LossBudget::BUDGET_PPB / 2);
    assert_eq!(b.used_at(1_000 + DAY), 0);
    assert_eq!(b.used_at(1_000 + 10 * DAY), 0);
    assert_eq!(b.used_at(0), LossBudget::BUDGET_PPB, "a clock behind updated_at refills nothing");
    assert!(b.charge(6, 10_000, 1_000 + DAY / 2).is_err()); // 5 bp in use, 6 more do not fit
    b.charge(5, 10_000, 1_000 + DAY / 2).unwrap();
}

#[test]
fn a_holder_loses_at_most_the_budget_per_window_whatever_the_keeper_deposits() {
    // Holders own `h` of a pool; each round the keeper adds `x` sets of its own (any size), merges them at a loss
    // rate `r`, and takes its share back at par. Whatever the sequence, the holders' fractional loss over the
    // window stays under the budget, because each merge is charged at least its holders' fractional loss.
    let mut seed = 0x5eed_0012u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for _ in 0..2_000 {
        let mut b = LossBudget::default();
        let mut holders: f64 = 1_000_000_000.0;
        let start = holders;
        for _ in 0..200 {
            let x = (next() % 1_000_000_000_000) as f64 + 1.0;
            let rate = (next() % 101) as f64 / 10_000.0; // up to the 100 bp per-merge cap
            let assets = holders + x;
            let loss = (x * rate).floor();
            if b.charge(loss as u64, assets as u64, 0).is_err() {
                continue; // refused: the round costs nobody anything
            }
            holders -= loss * holders / assets; // their pro-rata part of the merge's loss
        }
        let lost = (start - holders) / start;
        assert!(lost <= MERGE_LOSS_BUDGET_BPS as f64 / 10_000.0 + 1e-9, "holders lost {lost}");
    }
}
