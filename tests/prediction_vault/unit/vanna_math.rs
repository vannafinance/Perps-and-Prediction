//! The pool's arithmetic over Vanna's reserve shares (`interface::vanna`), checked against Vanna's own redemption
//! price written independently. The counterpart of the Solidity pool trusting `IERC4626.previewRedeem/previewWithdraw`.

use outcome_yield_pool::interface::vanna::*;

/// Vanna's own redemption price, written independently of the program: `lending_pool.rs` `lender_redeem` pays
/// `supply_shares_to_assets_down(shares, total_supply_shares, lender_total_assets)` = `floor(shares * L / T)`.
fn vanna_pays(shares: u64, total_supply_shares: u64, lender_total_assets: u64) -> u128 {
    shares as u128 * lender_total_assets as u128 / total_supply_shares as u128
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

    /// Log-uniform in `1..=2^bits - 1`, so tiny, typical and huge values are all drawn often.
    fn spread(&mut self, max_bits: u32) -> u64 {
        let bits = 1 + (self.next() % max_bits as u64) as u32;
        (self.next() >> (64 - bits)).max(1)
    }
}

#[test]
fn an_exit_sized_on_total_supply_shares_is_always_paid_in_full() {
    let mut rng = Rng(0x5eed_0004);
    let mut checked = 0u32;
    while checked < 1_000_000 {
        // Vanna keeps T at least the mint supply and L positive while shares exist; draw them independently.
        let total_supply_shares = rng.spread(62);
        let lender_total_assets = rng.spread(62);
        let gap = rng.spread(62);
        let Ok(shares) = assets_to_shares_up(gap, total_supply_shares, lender_total_assets) else {
            continue; // the share count itself does not fit in u64: no position could hold it
        };
        checked += 1;
        let case = format!("gap {gap}, T {total_supply_shares}, L {lender_total_assets}, shares {shares}");
        assert!(vanna_pays(shares, total_supply_shares, lender_total_assets) >= gap as u128, "underpaid: {case}");
        // And it is the fewest: one share less would not cover the gap.
        assert!(vanna_pays(shares - 1, total_supply_shares, lender_total_assets) < gap as u128, "not minimal: {case}");
    }
}

#[test]
fn an_exit_within_the_position_never_asks_for_more_shares_than_it_holds() {
    let mut rng = Rng(0x5eed_0104);
    for _ in 0..1_000_000 {
        let total_supply_shares = rng.spread(62);
        let held = rng.spread(62) % total_supply_shares + 1;
        let lender_total_assets = rng.spread(62);
        let value = shares_to_assets_down(held, total_supply_shares, lender_total_assets).unwrap();
        assert_eq!(value as u128, vanna_pays(held, total_supply_shares, lender_total_assets));
        if value == 0 {
            continue;
        }
        let gap = rng.next() % value + 1;
        let shares = assets_to_shares_up(gap, total_supply_shares, lender_total_assets).unwrap();
        assert!(
            shares <= held,
            "gap {gap} of value {value} asks {shares} > held {held} (T {total_supply_shares}, L {lender_total_assets})"
        );
    }
}

#[test]
fn an_empty_reserve_values_any_position_at_zero() {
    assert_eq!(shares_to_assets_down(1_000, 0, 5_000).unwrap(), 0);
    assert!(assets_to_shares_up(1, 1_000, 0).is_err(), "no assets: no share count can pay anything");
}

#[test]
fn sizing_on_the_share_mint_supply_underpays_once_shares_are_burned() {
    // R2-04 regression, with the numbers the audit measured on the real Vanna: 1,000 dead shares plus 10 USDC of
    // shares an attacker supplied and SPL-burned. The mint supply M is T less those, so `ceil(gap * M / L)` shares
    // pay less than `gap` and Vanna reverts on `min_assets_out = gap`. Sized on T, the same exit is paid in full.
    let (total_supply_shares, lender_total_assets, gap) = (100_010_000_000u64, 100_010_000_000u64, 1_000_000u64);
    let mint_supply = total_supply_shares - 1_000 - 10_000_000;
    let on_mint = assets_to_shares_up(gap, mint_supply, lender_total_assets).unwrap();
    assert!(vanna_pays(on_mint, total_supply_shares, lender_total_assets) < gap as u128);
    let on_total = assets_to_shares_up(gap, total_supply_shares, lender_total_assets).unwrap();
    assert!(vanna_pays(on_total, total_supply_shares, lender_total_assets) >= gap as u128);
}

#[test]
fn the_reserve_offsets_follow_vannas_borsh_layout() {
    // `Reserve`: 8-byte discriminator, asset_config, underlying_mint, liquidity_vault, share_mint (4 x 32), then
    // supply_cap, borrow_cap, accounted_liquidity_assets, total_borrow_assets (u64 x 4), total_borrow_shares
    // (u128), accrued_protocol_fees, last_update_timestamp (8 x 2), rate_curve (3 x u64), reserve_factor_bps (u16),
    // status, bump (u8 x 2), total_supply_shares. `integration::world_live` checks the same offsets against the
    // credit layer's own `Reserve` type.
    assert_eq!(UNDERLYING_MINT_OFFSET, 8 + 32);
    assert_eq!(LIQUIDITY_VAULT_OFFSET, UNDERLYING_MINT_OFFSET + 32);
    assert_eq!(SHARE_MINT_OFFSET, LIQUIDITY_VAULT_OFFSET + 32);
    assert_eq!(ACCOUNTED_LIQUIDITY_OFFSET, 8 + 4 * 32 + 2 * 8);
    assert_eq!(TOTAL_BORROW_OFFSET, ACCOUNTED_LIQUIDITY_OFFSET + 8);
    assert_eq!(ACCRUED_FEES_OFFSET, TOTAL_BORROW_OFFSET + 8 + 16);
    assert_eq!(TOTAL_SUPPLY_SHARES_OFFSET, ACCRUED_FEES_OFFSET + 2 * 8 + 3 * 8 + 2 + 1 + 1);
    // Then interest_remainder_wad (u128), fee_remainder (u64) and 112 reserved bytes.
    assert_eq!(RESERVE_LEN, TOTAL_SUPPLY_SHARES_OFFSET + 8 + 16 + 8 + 112);
}
