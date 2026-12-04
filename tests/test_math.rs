mod fixed_point {
    use vanna_credit_layer::math::*;

    #[test]
    fn floor_and_ceil_agree_on_exact_division() {
        assert_eq!(mul_div_floor(10, 5, 2).unwrap(), 25);
        assert_eq!(mul_div_ceil(10, 5, 2).unwrap(), 25);
    }

    #[test]
    fn ceil_rounds_up_on_remainder() {
        assert_eq!(mul_div_floor(7, 1, 2).unwrap(), 3);
        assert_eq!(mul_div_ceil(7, 1, 2).unwrap(), 4);
    }

    #[test]
    fn rejects_division_by_zero() {
        assert!(mul_div_floor(1, 1, 0).is_err());
        assert!(mul_div_ceil(1, 1, 0).is_err());
    }

}

mod health {
    use vanna_credit_layer::constants::{BASIS_POINTS, DEFAULT_BORROW_LINE_BPS, WAD};
    use vanna_credit_layer::math::*;
    use vanna_oracle::price::normalize_token_value;

    /// The mainnet borrow line, 1.25, as the deploy config sets it: a position is at most 5x its collateral.
    const BORROW_LINE: u128 = 12_500 * (WAD / BASIS_POINTS as u128);
    /// The mainnet liquidation line, 1.1.
    const LIQUIDATION_LINE: u128 = 11_000 * (WAD / BASIS_POINTS as u128);

    fn at(collateral: u128, debt: u128) -> HealthSnapshot {
        calculate_health(&[CollateralValuation { collateral_value: collateral }], &[DebtValuation { debt_value: debt }]).unwrap()
    }

    #[test]
    fn normalize_handles_negative_exponent_and_rounding() {
        let value = normalize_token_value(1_000_000, 100_000_000, -8, 6, false).unwrap();
        assert_eq!(value, 1_000_000_000);
    }

    #[test]
    fn normalize_rounds_up_for_debt() {
        let down = normalize_token_value(3, 100_000_000, -8, 6, false).unwrap();
        let up = normalize_token_value(3, 100_000_000, -8, 6, true).unwrap();
        assert!(up >= down);
    }

    #[test]
    fn rejects_non_positive_price() {
        assert!(normalize_token_value(1_000_000, 0, -8, 6, false).is_err());
        assert!(normalize_token_value(1_000_000, -1, -8, 6, false).is_err());
    }

    #[test]
    fn the_mainnet_lines_are_one_point_two_five_and_one_point_one() {
        assert_eq!(BORROW_LINE, 1_250_000_000_000_000_000);
        assert_eq!(BORROW_LINE, u128::from(DEFAULT_BORROW_LINE_BPS) * (WAD / BASIS_POINTS as u128));
        assert_eq!(LIQUIDATION_LINE, 1_100_000_000_000_000_000);
    }

    #[test]
    fn zero_debt_is_infinitely_healthy() {
        let snap = calculate_health(&[], &[]).unwrap();
        assert!(snap.is_above(BORROW_LINE));
        assert!(!snap.is_liquidatable(LIQUIDATION_LINE));
        assert_eq!(snap.health_factor_wad, u128::MAX);
    }

    #[test]
    fn health_ratio_overflow_fails_closed() {
        let result = calculate_health(
            &[CollateralValuation {
                collateral_value: u128::MAX,
            }],
            &[DebtValuation { debt_value: 1 }],
        );
        assert!(result.is_err());
    }

    #[test]
    fn health_uses_raw_collateral_with_no_per_asset_weight() {
        let snap = at(1_000_000_000, 750_000_000);
        assert_eq!(snap.collateral_value, 1_000_000_000);
        assert!(snap.is_above(BORROW_LINE));
        assert!(!snap.is_liquidatable(LIQUIDATION_LINE));
    }

    #[test]
    fn on_a_line_borrowing_is_refused_and_liquidation_allowed() {
        let on_borrow_line = at(1_250_000_000, 1_000_000_000);
        assert_eq!(on_borrow_line.health_factor_wad, BORROW_LINE);
        assert!(!on_borrow_line.is_above(BORROW_LINE));
        assert!(!on_borrow_line.is_liquidatable(LIQUIDATION_LINE));

        let between = at(1_200_000_000, 1_000_000_000);
        assert!(!between.is_above(BORROW_LINE) && !between.is_liquidatable(LIQUIDATION_LINE));

        let on_liquidation_line = at(1_100_000_000, 1_000_000_000);
        assert_eq!(on_liquidation_line.health_factor_wad, LIQUIDATION_LINE);
        assert!(on_liquidation_line.is_liquidatable(LIQUIDATION_LINE));
    }

    #[test]
    fn at_one_point_two_five_exposure_stays_under_five_times_and_debt_under_four() {
        // $1 of equity borrowing D holds 1 + D against D: borrowing is allowed while (1 + D) / D > 1.25, so D < 4.
        let four_x = at(40_000_000_000, 30_000_000_000);
        assert!(four_x.is_above(BORROW_LINE));

        let just_under_five_x = at(4_999_000_000, 3_999_000_000);
        assert!(just_under_five_x.is_above(BORROW_LINE));

        let five_x = at(50_000_000_000, 40_000_000_000);
        assert_eq!(five_x.health_factor_wad, BORROW_LINE);
        assert!(!five_x.is_above(BORROW_LINE));
        assert!(!five_x.is_liquidatable(LIQUIDATION_LINE), "a 5x position is 1.25: far from the 1.1 line");

        // At 1.1 a margin holds 11 for every 10 owed: an 11x position, liquidatable.
        let eleven_x = at(110_000_000_000, 100_000_000_000);
        assert!(eleven_x.is_liquidatable(LIQUIDATION_LINE));
    }

    #[test]
    fn the_line_is_whatever_the_caller_passes() {
        // The same margin at 10x (1.111): under the 1.25 borrow line, above the 1.1 liquidation line, and liquidatable
        // at a 1.2 line the admin could set.
        let ten_x = at(100_000_000_000, 90_000_000_000);
        let line_1_2 = 1_200_000_000_000_000_000;
        assert!(!ten_x.is_above(BORROW_LINE) && !ten_x.is_liquidatable(LIQUIDATION_LINE));
        assert!(ten_x.is_liquidatable(line_1_2));
    }
}

mod shares {
    use vanna_credit_layer::math::*;

    #[test]
    fn first_depositor_gets_assets_as_shares() {
        assert_eq!(assets_to_supply_shares_down(1_000, 0, 0).unwrap(), 1_000);
    }

    #[test]
    fn later_depositor_shares_scale_with_exchange_rate() {
        assert_eq!(assets_to_supply_shares_down(100, 1_000, 2_000).unwrap(), 50);
    }

    #[test]
    fn redeem_rounds_down() {
        assert_eq!(supply_shares_to_assets_down(3, 10, 7).unwrap(), 2);
    }

    #[test]
    fn first_borrow_gets_assets_as_shares() {
        assert_eq!(assets_to_debt_shares_up(500, 0, 0).unwrap(), 500);
    }

    #[test]
    fn later_borrow_rounds_up() {
        assert_eq!(assets_to_debt_shares_up(1, 1, 3).unwrap(), 1);
    }

    #[test]
    fn debt_value_rounds_up() {
        assert_eq!(debt_shares_to_assets_up(1, 3, 7).unwrap(), 3);
    }

    #[test]
    fn zero_total_shares_implies_zero_position_debt() {
        assert_eq!(debt_shares_to_assets_up(0, 0, 0).unwrap(), 0);
    }
}

mod ratio {
    use vanna_credit_layer::math::{mul_div_floor, mul_div_ratio};

    #[test]
    fn matches_narrow_math_when_the_product_fits() {
        let cases = [(7u128, 3u64, 2u64), (1_000_000_007, 999_999_937, 13), (u64::MAX as u128, u64::MAX, 97), (0, 5, 3), (10, 0, 3)];
        for (value, n, d) in cases {
            assert_eq!(mul_div_ratio(value, n, d).unwrap(), mul_div_floor(value, n as u128, d as u128).unwrap());
        }
    }

    #[test]
    fn refuses_a_zero_denominator_or_a_result_that_does_not_fit() {
        assert!(mul_div_ratio(1, 1, 0).is_err());
        assert!(mul_div_ratio(u128::MAX, 2, 1).is_err());
    }

    /// Expected values from Python's big integers: `value * numerator // denominator`, with products up to 192 bits.
    #[test]
    fn matches_big_integer_division_on_random_inputs() {
        let cases: [(u128, u64, u64, u128); 24] = [
            (340282366920938463463374607431768211455, 18446744073709551614, 18446744073709551615, 340282366920938463444927863358058659838),
            (340282366920938463463374607431768211455, 1, 18446744073709551615, 18446744073709551617),
            (340282366920938463463374607431768211455, 18446744073709551615, 18446744073709551615, 340282366920938463463374607431768211455),
            (340282366920938463463374607431768211455, 0, 7, 0),
            (340282366920938463463374607431768211455, 1, 1, 340282366920938463463374607431768211455),
            (170141183460469231731687303715884118073, 3, 7, 72917650054486813599294558735378907745),
            (1000000000000000000000000000000, 999999, 1000000, 999999000000000000000000000000),
            (1, 1, 18446744073709551615, 0),
            (14492099916365852306021791, 4365585768930793142, 16171447351782428408, 3912235174783945557561925),
            (161364923843174188569172339645315000803, 384263546457095352, 666311655214969702, 93059542669641935205024316707829379284),
            (695705377317279694412682656, 5727266730904013450, 12655907134146453838, 314832450948527262279618388),
            (573946590481129038815819509707571, 7862887958216826561, 9808665014349366692, 460090922500835786759530880805488),
            (10072944714571440716, 6953460067490614383, 11849639404743642862, 5910881879390696476),
            (47431504736619752949267770433562558362, 3945665376280986898, 8664548300545351694, 21599377081481435447971839557760016812),
            (128910454763701012548524855831406, 4952788830454780757, 13209924722916019829, 48332316335983379153991558985974),
            (136025659850201838492157183349470993224, 2420118618973297389, 5126549644536046053, 64214384895787836906528226460057361917),
            (133647179140093362919746238835231760181, 4299029721720895094, 7295944242310966504, 78749669167623783543115556694488367816),
            (695653134012639676128750280105707, 13499081600547595046, 16400217427447469787, 572594751457198213028752018215556),
            (15982857976558923926, 2954690226882030984, 10059657218268362086, 4694433740269255917),
            (315337579982222205298148919547609311087, 10500521001370950805, 11598711529210128153, 285480751270163661946993449929667311031),
            (501316292438840896588841843, 323527524653451170, 1644919467290998140, 98600340251484979793847575),
            (90268825882189316007572744977807616433, 7619783054985555599, 16001147810422212648, 42986220613657238084403216644457920133),
            (1083889815841721324918215730633664, 3721344351726997572, 7722087637046606342, 522336372450140977261696614098477),
            (96528127733612014716774896564198595353, 1879868565767629822, 4870370721417134622, 37257983717925318672650058434333568715),
        ];
        for (value, n, d, expected) in cases {
            assert_eq!(mul_div_ratio(value, n, d).unwrap(), expected, "{value} * {n} / {d}");
        }
    }
}
