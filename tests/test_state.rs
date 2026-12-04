mod margin_account {
    use anchor_lang::prelude::Pubkey;
    use vanna_credit_layer::constants::MAX_ASSETS;
    use vanna_credit_layer::state::margin_account::MarginAccount;

    #[test]
    fn add_and_remove_debt_roundtrips() {
        let mut m = MarginAccount::new_empty(Pubkey::new_unique(), 255);
        m.add_active_debt(3).unwrap();
        assert!(m.is_debt_active(3));
        assert_eq!(m.debt_count, 1);
        assert!(!m.is_debt_free());
        m.remove_active_debt(3).unwrap();
        assert!(!m.is_debt_active(3));
        assert_eq!(m.debt_count, 0);
        assert!(m.is_debt_free());
    }

    #[test]
    fn rejects_duplicate_active_index() {
        let mut m = MarginAccount::new_empty(Pubkey::new_unique(), 255);
        m.add_active_debt(1).unwrap();
        assert!(m.add_active_debt(1).is_err());
    }

    #[test]
    fn rejects_beyond_max_assets() {
        let mut m = MarginAccount::new_empty(Pubkey::new_unique(), 255);
        for i in 0..MAX_ASSETS as u16 {
            m.add_active_debt(i).unwrap();
        }
        assert!(m.add_active_debt(MAX_ASSETS as u16).is_err());
    }
}

mod protocol_config {
    use anchor_lang::prelude::Pubkey;
    use anchor_lang::Space;
    use vanna_credit_layer::constants::{DEFAULT_BORROW_LINE_BPS, MAX_ASSETS, MAX_HEALTH_LINE_BPS, MIN_HEALTH_LINE_BPS};
    use vanna_credit_layer::state::margin_account::EMPTY_ASSET_INDEX;
    use vanna_credit_layer::state::protocol_config::ProtocolConfig;

    fn config() -> ProtocolConfig {
        ProtocolConfig {
            admin: Pubkey::new_unique(),
            pending_admin: Pubkey::default(),
            treasury: Pubkey::new_unique(),
            operating_mode: 0,
            max_assets_per_margin: 32,
            next_asset_index: 0,
            bump: 255,
            allowed_tokens: [EMPTY_ASSET_INDEX; MAX_ASSETS],
            max_debts_per_margin: 3,
            max_tokens_per_margin: 0,
            health_line_bps: 0,
            borrow_line_bps: 0,
            reserved: [0; 74],
        }
    }

    #[test]
    fn a_set_line_reads_itself() {
        let mut c = config();
        c.set_borrow_line(12_500).unwrap();
        assert_eq!((c.borrow_line(), c.borrow_line_wad()), (12_500, 1_250_000_000_000_000_000));
        c.set_health_line(11_000).unwrap();
        assert_eq!((c.health_line_bps, c.health_line_wad()), (11_000, 1_100_000_000_000_000_000));
        c.set_borrow_line(MAX_HEALTH_LINE_BPS).unwrap();
        c.set_health_line(MAX_HEALTH_LINE_BPS - 1).unwrap();
        assert_eq!(c.borrow_line_wad(), 2_000_000_000_000_000_000);
        assert_eq!(c.health_line_wad(), 1_999_900_000_000_000_000);
    }

    #[test]
    fn both_lines_stay_from_1_05_to_2_with_the_liquidation_line_under_the_borrow_line() {
        let mut c = config();
        for bad in [0, 1, 10_000, MIN_HEALTH_LINE_BPS - 1, MAX_HEALTH_LINE_BPS + 1, u16::MAX] {
            assert!(c.set_health_line(bad).is_err(), "{bad}");
            assert!(c.set_borrow_line(bad).is_err(), "{bad}");
        }
        assert_eq!((c.health_line_bps, c.borrow_line_bps), (0, 0), "a refused line stores nothing");
        c.set_borrow_line(12_500).unwrap();
        assert!(c.set_health_line(12_500).is_err(), "not on the borrow line");
        assert!(c.set_health_line(13_000).is_err(), "not above it");
        c.set_health_line(MIN_HEALTH_LINE_BPS).unwrap();
        assert!(c.set_borrow_line(MIN_HEALTH_LINE_BPS).is_err(), "the borrow line stays above the liquidation line");
        c.set_borrow_line(MIN_HEALTH_LINE_BPS + 1).unwrap();
        assert_eq!((c.health_line_bps, c.borrow_line_bps), (MIN_HEALTH_LINE_BPS, MIN_HEALTH_LINE_BPS + 1));
    }

    #[test]
    fn a_config_from_before_the_borrow_line_reads_the_default_or_its_liquidation_line() {
        let mut c = config();
        c.health_line_bps = 12_000;
        assert_eq!(c.borrow_line(), DEFAULT_BORROW_LINE_BPS, "1.25 above a 1.2 liquidation line");
        c.health_line_bps = 13_000;
        assert_eq!(c.borrow_line(), 13_000, "never under the line that liquidates");
    }

    #[test]
    fn the_config_layout_is_229_bytes() {
        // admin, pending admin, treasury, mode, limits, allow-list, token limit, liquidation line, borrow line,
        // and 74 reserved bytes for settings added by later upgrades.
        assert_eq!(ProtocolConfig::INIT_SPACE, 229);
    }
}
