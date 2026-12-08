//! R2-04 (High; from PV-01 / SO-01), end to end on the real Vanna credit layer this workspace builds (`target/deploy`).
//!
//! Vanna prices lender shares on `Reserve.total_supply_shares` (T, Borsh offset 244): the share mint's supply M plus the
//! 1,000 shares its first supply locked plus every share anyone SPL-burned. The vault at 9f6e95a sized its exits as
//! `ceil(gap * M / L)` shares with `min_assets_out = gap`, which Vanna pays `floor(shares * L / T) < gap` for whenever
//! `gap * (T - M) >= L`, and then reverts. The fix sizes and values on T. These tests run real pool exits through the
//! real Vanna: an exit of at least `L / 1000`, and exits after a third party burned Vanna shares, are all paid in full.

use crate::base::*;
use outcome_yield_pool::interface::vanna::assets_to_shares_up;
use solana_keypair::Keypair;
use solana_signer::Signer;

const DAY: i64 = 86_400;
const NO: u16 = 0;

/// What 9f6e95a's `ensure_idle_usdc` would have asked Vanna for, and what Vanna pays for it: the old sizing on the
/// share mint's supply, priced the way `lender_redeem` prices it. Shown next to each real exit.
fn old_sizing_pays(r: &vanna::ReserveState, gap: u64) -> u64 {
    r.value_of(assets_to_shares_up(gap, r.share_supply, r.lender_total()).unwrap())
}

/// Anyone supplies `assets` USDC to Vanna and SPL-burns every share it got. Vanna's `total_supply_shares` keeps them;
/// the mint forgets them. Returns the shares burned.
fn supply_and_burn(env: &mut Env, attacker: &Keypair, assets: u64) -> u64 {
    env.vanna_supply(attacker, assets).unwrap();
    let share_mint = vanna::share_mint(&outcome_yield_pool::state::USDC_MINT);
    let account = spl_ata(&attacker.pubkey(), &share_mint);
    let shares = env.balance(&account);
    let ix =
        spl_token_2022_interface::instruction::burn(&SPL_TOKEN, &account, &share_mint, &attacker.pubkey(), &[], shares)
            .unwrap();
    env.send_as(attacker, &[ix]).unwrap();
    shares
}

/// Alice 5,000 YES and Bob 5,000 NO, merged and lent; a borrower then pays 90 days of interest, so the share price is
/// not 1. Every unit either side is owed beyond its (zero) dangling tokens comes out of Vanna.
fn funded() -> (Env, Pool, Keypair, u64, Keypair, u64) {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob) = (env.user(), env.user());
    let a = env.deposit(&p, &alice, true, 5_000 * ONE);
    let b = env.deposit(&p, &bob, false, 5_000 * ONE);
    env.earn(4_000 * ONE, 90 * DAY);
    let r = env.reserve_state();
    assert_eq!(r.unowned_shares(), 1_000, "setup: the seed lender's first supply locked 1,000 shares");
    assert!(r.lender_total() > r.total_supply_shares, "setup: interest moved the share price off 1");
    (env, p, alice, a, bob, b)
}

#[test]
fn r2_04_an_exit_of_at_least_l_over_1000_is_paid_in_full() {
    // Open market: Alice takes everything her side holds, all of it a shortfall redeemed from Vanna.
    let (mut env, p, alice, a, _, _) = funded();
    let r = env.reserve_state();
    let l = r.lender_total();
    let gap = env.redemption_shortfall(&p, true, a);
    let expected = env.preview_redeem(&p, true, a);
    let old = old_sizing_pays(&r, gap);
    println!(
        "R2-04 exit: L {l}, T {} = M {} + {}; Alice's shortfall {gap} = {:.0} x L/1000. Sized on M (9f6e95a) Vanna \
         would pay {old} < {gap} and revert",
        r.total_supply_shares,
        r.share_supply,
        r.unowned_shares(),
        gap as f64 / (l as f64 / 1_000.0)
    );
    assert!(gap >= l / 1_000 && old < gap, "setup: this exit is one the old sizing could not make");
    let paid = env.redeem(&p, &alice, true, a);
    println!("  sized on T: Alice paid {paid} YES of the {expected} her shares were worth");
    assert!(paid <= expected && expected - paid <= outcome_yield_pool::state::SWAP_DUST_UNITS, "{paid} of {expected}");
    assert_eq!(env.total_shares(&p, true), 0);

    // Settled: Bob's NO wins and his whole payout is one USDC exit from Vanna.
    let (mut env, p, _, _, bob, b) = funded();
    env.determine_outcome(&p.market, NO).unwrap();
    env.settle(&p).unwrap();
    let r = env.reserve_state();
    let owed = env.preview_redeem(&p, false, b);
    let old = old_sizing_pays(&r, owed);
    assert!(owed >= r.lender_total() / 1_000 && old < owed, "setup: a USDC leg the old sizing could not pay");
    let (tokens, cash, usdc) = env.redeem_settled(&p, &bob, false, b);
    println!("  Bob (NO won) owed {owed}, all from Vanna (sized on M it would be paid {old}): got {tokens} NO + {cash} CASH + {usdc} USDC");
    assert_eq!((tokens, cash, usdc), (0, 0, owed));
}

#[test]
fn r2_04_burning_vanna_shares_outside_vanna_does_not_block_vault_exits() {
    let mut env = Env::new();
    let p = env.pool;
    let (alice, bob) = (env.user(), env.user());
    let a = env.deposit(&p, &alice, true, 1_000 * ONE);
    let b = env.deposit(&p, &bob, false, 1_000 * ONE);

    // A third party: 10 USDC supplied, every share SPL-burned (about the audit's $10 freeze).
    let attacker = env.user();
    let burned = supply_and_burn(&mut env, &attacker, 10 * ONE);
    let r = env.reserve_state();
    assert_eq!(r.unowned_shares(), 1_000 + burned, "T - M = locked + burned");
    let one_usdc = ONE;
    println!(
        "R2-04 burn: {burned} shares burned; T {} vs M {}. A 1 USDC exit sized on M would be paid {} and revert.",
        r.total_supply_shares,
        r.share_supply,
        old_sizing_pays(&r, one_usdc)
    );
    assert!(old_sizing_pays(&r, one_usdc) < one_usdc, "setup: the burn freezes the old sizing's 1 USDC exits");

    // A small exit (shares worth about 1 USDC, all of it shortfall), then half of what Alice has left.
    let small = env.total_shares(&p, true) / 1_000;
    for shares in [small, (a - small) / 2] {
        let gap = env.redemption_shortfall(&p, true, shares);
        let expected = env.preview_redeem(&p, true, shares);
        let paid = env.redeem(&p, &alice, true, shares);
        println!("  Alice redeems {shares} shares: shortfall {gap}, paid {paid} of {expected}");
        assert!(gap > 0 && paid <= expected && expected - paid <= outcome_yield_pool::state::SWAP_DUST_UNITS);
    }

    // More burned while Bob waits for settlement: the winner's USDC leg is still paid in full.
    supply_and_burn(&mut env, &attacker, 1_000 * ONE);
    env.determine_outcome(&p.market, NO).unwrap();
    env.settle(&p).unwrap();
    let r = env.reserve_state();
    let owed = env.preview_redeem(&p, false, b);
    let (tokens, cash, usdc) = env.redeem_settled(&p, &bob, false, b);
    println!(
        "  after {} more burned shares (T - M = {}): Bob paid {tokens} NO + {cash} CASH + {usdc} USDC of {owed}",
        r.unowned_shares() - 1_000 - burned,
        r.unowned_shares()
    );
    assert_eq!(tokens + cash + usdc, owed);
    assert!(usdc > 0, "the winner's leg came out of Vanna");
    assert!(env.vanna_value(&p) <= 2, "the pool left only rounding dust in Vanna: {}", env.vanna_value(&p));
}
