//! `libraries::shares_math` against the Solidity `SharesMathLib`, the reference for the pool's share accounting.
//!
//! The Solidity library computes in checked uint256; the program in u128 and refuses a result that does not fit an
//! SPL amount (u64). `solidity` below is that uint256 arithmetic, written independently of the program: a schoolbook
//! 256-bit product and a bit-by-bit long division. Every conversion must equal it exactly, or be refused exactly when
//! the Solidity result would not fit u64.

use outcome_yield_pool::libraries::shares_math::{
    checked_add, to_assets_down, to_shares_down, VIRTUAL_ASSETS, VIRTUAL_SHARES,
};
use outcome_yield_pool::state::SHARE_DECIMALS_OFFSET;

/// Solidity's `VIRTUAL_SHARES`. The program uses 1e3 (see `the_virtual_share_count_is_the_only_deviation`).
const SOLIDITY_VIRTUAL_SHARES: u128 = 1_000_000;

/// `a * b / c` exactly as Solidity's uint256 computes it for operands below 2^128, then narrowed to u64: `None` when
/// the quotient does not fit, which is when the program must refuse instead of truncating.
fn solidity(a: u128, b: u128, c: u128) -> Option<u64> {
    assert!(c > 0 && c < 1 << 126);
    // 256-bit product, four little-endian 64-bit limbs.
    let mask = u64::MAX as u128;
    let mut limbs = [0u128; 5];
    for (i, x) in [a & mask, a >> 64].into_iter().enumerate() {
        for (j, y) in [b & mask, b >> 64].into_iter().enumerate() {
            let (mut k, mut carry) = (i + j, x * y);
            while carry != 0 {
                let sum = limbs[k] + (carry & mask);
                limbs[k] = sum & mask;
                carry = (carry >> 64) + (sum >> 64);
                k += 1;
            }
        }
    }
    // Long division, most significant bit first. `rem < c < 2^126`, so `2 * rem + 1` never overflows.
    let (mut rem, mut quotient, mut too_big) = (0u128, 0u128, false);
    for bit in (0..256).rev() {
        rem = (rem << 1) | ((limbs[bit / 64] >> (bit % 64)) & 1);
        quotient <<= 1;
        if rem >= c {
            rem -= c;
            quotient |= 1;
        }
        too_big |= quotient > mask;
    }
    (!too_big).then_some(quotient as u64)
}

/// Solidity `toSharesDown`: `assets * (totalShares + VIRTUAL_SHARES) / (totalAssets + VIRTUAL_ASSETS)`.
fn sol_to_shares(assets: u64, total_assets: u64, total_shares: u64, virtual_shares: u128) -> Option<u64> {
    solidity(assets as u128, total_shares as u128 + virtual_shares, total_assets as u128 + VIRTUAL_ASSETS)
}

/// Solidity `toAssetsDown`: `shares * (totalAssets + VIRTUAL_ASSETS) / (totalShares + VIRTUAL_SHARES)`.
fn sol_to_assets(shares: u64, total_assets: u64, total_shares: u64, virtual_shares: u128) -> Option<u64> {
    solidity(shares as u128, total_assets as u128 + VIRTUAL_ASSETS, total_shares as u128 + virtual_shares)
}

/// xorshift64*: deterministic, so a failure reproduces from its printed case.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Log-uniform in `0..2^64`: zero, tiny, typical and extreme values are all drawn often.
    fn spread(&mut self) -> u64 {
        let bits = self.next() % 65;
        if bits == 0 {
            0
        } else {
            self.next() >> (64 - bits)
        }
    }
}

#[test]
fn the_reference_is_uint256_arithmetic() {
    assert_eq!(solidity(7, 3, 2), Some(10));
    assert_eq!(solidity(u64::MAX as u128, 1, 1), Some(u64::MAX));
    assert_eq!(solidity(u64::MAX as u128 + 1, 1, 1), None);
    // A product past 2^128 still divides exactly; this quotient is just over 2^64.
    assert_eq!(solidity(u64::MAX as u128, (u64::MAX as u128) + 1_000, (u64::MAX as u128) + 2), None);
    let big = (1u128 << 100) + 12_345;
    assert_eq!(solidity(big, big, big), None);
    assert_eq!(solidity(big, 3, big), Some(3));
}

#[test]
fn to_shares_down_is_the_solidity_formula() {
    let mut rng = Rng(0x5eed_5001);
    for _ in 0..2_000_000 {
        let (assets, total_assets, total_shares) = (rng.spread(), rng.spread(), rng.spread());
        let expected = sol_to_shares(assets, total_assets, total_shares, VIRTUAL_SHARES);
        let got = to_shares_down(assets, total_assets, total_shares).ok();
        assert_eq!(got, expected, "to_shares_down({assets}, {total_assets}, {total_shares})");
    }
}

#[test]
fn to_assets_down_is_the_solidity_formula() {
    let mut rng = Rng(0x5eed_5002);
    for _ in 0..2_000_000 {
        let (shares, total_assets, total_shares) = (rng.spread(), rng.spread(), rng.spread());
        let expected = sol_to_assets(shares, total_assets, total_shares, VIRTUAL_SHARES);
        let got = to_assets_down(shares, total_assets, total_shares).ok();
        assert_eq!(got, expected, "to_assets_down({shares}, {total_assets}, {total_shares})");
    }
}

#[test]
fn the_virtual_share_count_is_the_only_deviation() {
    // Virtual assets as in Solidity; virtual shares 1e3 instead of 1e6, with the share mints' decimals offset to match.
    assert_eq!(VIRTUAL_ASSETS, 1);
    assert_eq!(VIRTUAL_SHARES, 1_000);
    assert_eq!(10u128.pow(SHARE_DECIMALS_OFFSET as u32), VIRTUAL_SHARES);

    // Why: SPL supply is a u64. At Solidity's 1e6 a first deposit mints 1e6 shares per raw unit, so a side stops
    // accepting deposits at ~18.4 million CASH; at 1e3 the ceiling is ~18.4 billion.
    let cash = 1_000_000u64; // raw units per CASH
    assert_eq!(sol_to_shares(18_500_000 * cash, 0, 0, SOLIDITY_VIRTUAL_SHARES), None);
    assert_eq!(to_shares_down(18_500_000 * cash, 0, 0).unwrap(), 18_500_000 * cash * 1_000);
    assert!(to_shares_down(18_500_000_000 * cash, 0, 0).is_err());

    // Otherwise the two price alike: a side whose holders own `units` (1e3 shares each here, 1e6 in Solidity) sells
    // the same deposit the same fraction of itself, to within one of our shares of rounding.
    let mut rng = Rng(0x5eed_5003);
    for _ in 0..200_000 {
        let total_assets = (rng.next() >> 24).max(1); // up to ~1.1e12 raw: 1.1 million CASH
        let units = total_assets / 1_000 * (rng.next() % 2_000) + rng.next() % 1_000; // 0 to 2 units per raw unit of assets
        let assets = rng.next() % total_assets + 1;
        let (ours_supply, theirs_supply) = (units * 1_000, units as u128 * 1_000_000);
        let ours = to_shares_down(assets, total_assets, ours_supply).unwrap() as f64;
        let theirs = solidity(assets as u128, theirs_supply + SOLIDITY_VIRTUAL_SHARES, total_assets as u128 + 1)
            .expect("fits u64 at these sizes") as f64;
        let (ours_frac, theirs_frac) = (ours / (ours_supply as f64 + ours), theirs / (theirs_supply as f64 + theirs));
        let one_share = 1.0 / (ours_supply as f64 + ours).max(1.0);
        assert!(
            (ours_frac - theirs_frac).abs() <= one_share + 1e-12,
            "{assets} into {total_assets} over {units} units: {ours_frac} vs {theirs_frac}"
        );
    }
}

#[test]
fn first_deposit_mints_virtual_shares_per_asset() {
    assert_eq!(to_shares_down(1_000_000, 0, 0).unwrap(), 1_000_000_000);
    assert_eq!(to_shares_down(1, 0, 0).unwrap(), VIRTUAL_SHARES as u64);
}

#[test]
fn round_trip_never_pays_out_more_than_deposited() {
    // Both directions round down, so depositing and redeeming at once never gains (Solidity: rounding favours the pool).
    let mut rng = Rng(0x5eed_5004);
    let mut checked = 0;
    while checked < 1_000_000 {
        let (assets, total_assets, total_shares) = (rng.next() >> 20, rng.next() >> 20, rng.next() >> 10);
        let Ok(shares) = to_shares_down(assets, total_assets, total_shares) else { continue };
        let Some(supply) = total_shares.checked_add(shares) else { continue };
        let back = to_assets_down(shares, total_assets + assets, supply).unwrap();
        assert!(back <= assets, "round trip paid {back} for {assets} ({total_assets}, {total_shares})");
        checked += 1;
    }
}

#[test]
fn more_assets_never_buy_fewer_shares_and_more_shares_never_pay_less() {
    let mut rng = Rng(0x5eed_5005);
    for _ in 0..500_000 {
        let (a, total_assets, total_shares) = (rng.next() >> 22, rng.next() >> 22, rng.next() >> 12);
        let b = a + (rng.next() >> 40);
        // Each conversion is monotone, and once a result no longer fits u64, every larger input is refused too.
        let (sa, sb) = (to_shares_down(a, total_assets, total_shares), to_shares_down(b, total_assets, total_shares));
        match (sa, sb) {
            (Ok(x), Ok(y)) => assert!(x <= y),
            (Err(_), sb) => assert!(sb.is_err()),
            (Ok(_), Err(_)) => {}
        }
        let (aa, ab) = (to_assets_down(a, total_assets, total_shares), to_assets_down(b, total_assets, total_shares));
        assert!(aa.unwrap() <= ab.unwrap());
    }
}

#[test]
fn a_donation_to_an_empty_side_cannot_steal_the_next_deposit() {
    // The inflation attack: deposit one unit, donate D to the side, and hope the victim's deposit rounds to almost
    // nothing. The virtual shares own part of every donation, so the attacker pays hundreds of times what it takes.
    for donation in [1_000u64, 1_000_000, 1_000_000_000, 1_000_000_000_000] {
        let victim = 1_000_000u64;
        let attacker_shares = to_shares_down(1, 0, 0).unwrap();
        let total_assets = 1 + donation;
        let victim_shares = to_shares_down(victim, total_assets, attacker_shares).unwrap();
        if victim_shares == 0 {
            continue; // `deposit` refuses it (ZeroShares): the victim keeps its tokens
        }
        let (assets, shares) = (total_assets + victim, attacker_shares + victim_shares);
        let victim_out = to_assets_down(victim_shares, assets, shares).unwrap();
        let attacker_out = to_assets_down(attacker_shares, assets - victim_out, shares - victim_shares).unwrap();
        let victim_loss = victim - victim_out;
        let attacker_cost = (1 + donation) - attacker_out;
        assert!(attacker_cost >= victim_loss.saturating_mul(VIRTUAL_SHARES as u64 / 2), "donation {donation}");
    }
}

#[test]
fn yield_raises_the_asset_value_of_a_share() {
    let shares = to_shares_down(100, 0, 0).unwrap();
    assert!(to_assets_down(shares, 105, shares).unwrap() >= 104);
}

#[test]
fn an_overflowing_result_is_an_error_not_a_wrap() {
    assert!(to_shares_down(u64::MAX, 0, u64::MAX).is_err());
    assert!(to_assets_down(u64::MAX, u64::MAX, 0).is_err());
    assert!(checked_add(u64::MAX, 1).is_err());
    assert_eq!(checked_add(u64::MAX - 1, 1).unwrap(), u64::MAX);
}
