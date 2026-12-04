use crate::constants::{
    BASIS_POINTS, DEFAULT_BORROW_LINE_BPS, MAX_ASSETS, MAX_HEALTH_LINE_BPS, MAX_TOTAL_POSITIONS, MIN_HEALTH_LINE_BPS,
    WAD,
};
use crate::errors::VannaError;
use crate::state::margin_account::{MarginAccount, EMPTY_ASSET_INDEX};
use crate::state::reserve::RateCurve;
use anchor_lang::prelude::*;

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OperatingMode {
    Normal = 0,
    BorrowPaused = 1,
    WithdrawOnly = 2,
    Halted = 3,
}

impl OperatingMode {
    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Normal),
            1 => Some(Self::BorrowPaused),
            2 => Some(Self::WithdrawOnly),
            3 => Some(Self::Halted),
            _ => None,
        }
    }
}

/// What an instruction does, as the operating mode and a pool's status see it. The admin sets both
/// (`ConfigUpdate::OperatingMode`, `ConfigUpdate::Reserve`); `assert_protocol_action_allowed` and
/// `assert_reserve_action_allowed` enforce them on every call.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ProtocolAction {
    Supply,
    Redeem,
    CollateralDeposit,
    /// A deposit of a token the margin owes: repaying draws from the margin's vault, so this stays open whenever
    /// repaying does.
    RepaymentDeposit,
    CollateralWithdraw,
    Borrow,
    Liquidate,
    ExternalCall,
}

/// The operating mode, from everything open to only repaying:
///
/// | mode          | open                                                                     |
/// |---------------|--------------------------------------------------------------------------|
/// | Normal        | everything                                                               |
/// | BorrowPaused  | everything but borrowing                                                 |
/// | WithdrawOnly  | the pause: withdrawing collateral, redeeming, and repaying               |
/// | Halted        | only repaying                                                            |
///
/// Repaying never checks the mode, and a deposit of a token the margin owes (`RepaymentDeposit`) is open in every
/// mode, so a debt can always be paid back. In a pause nothing else runs: no supply, no new collateral, no borrow,
/// no liquidation and no external call. Use `BorrowPaused` to stop new debt while liquidations keep running.
pub fn assert_protocol_action_allowed(mode_byte: u8, action: ProtocolAction) -> Result<()> {
    use OperatingMode::*;
    use ProtocolAction::*;
    let allowed = match OperatingMode::from_u8(mode_byte).ok_or(VannaError::InvalidOperatingMode)? {
        Normal => true,
        BorrowPaused => action != Borrow,
        WithdrawOnly => matches!(action, CollateralWithdraw | Redeem | RepaymentDeposit),
        Halted => action == RepaymentDeposit,
    };
    require!(allowed, VannaError::ProtocolActionPaused);
    Ok(())
}

#[account]
#[derive(InitSpace)]
pub struct ProtocolConfig {
    /// Every admin setter's signer; handed over in two steps through `pending_admin`.
    pub admin: Pubkey,
    pub pending_admin: Pubkey,
    /// Who the pools' interest fees are paid to.
    pub treasury: Pubkey,
    /// `OperatingMode`: four steps, from everything open to only repaying.
    pub operating_mode: u8,
    /// The allow-list plus `max_debts_per_margin` stays within it, so an `ALL_TOKENS` valuation fits one oracle call.
    pub max_assets_per_margin: u8,
    /// The index the next registered asset gets: its bit in every margin's held-token bitmap.
    pub next_asset_index: u16,
    pub bump: u8,
    /// The collateral allow-list, `EMPTY_ASSET_INDEX` in unused slots.
    pub allowed_tokens: [u16; MAX_ASSETS],
    /// The most debts one margin may hold at once.
    pub max_debts_per_margin: u8,
    /// The most tokens a margin may hold at once, 1 to `MAX_ASSETS`. Every margin counts only the tokens it holds, so
    /// this bounds what a liquidation close-out has to list.
    pub max_tokens_per_margin: u8,
    /// The liquidation line, in bps of debt, set by `initialize_protocol`: a margin whose value over debt is at or
    /// under it can be liquidated.
    pub health_line_bps: u16,
    /// The borrow line, in bps of debt, set by `initialize_protocol`: borrowing, withdrawing and `margin_execute` need
    /// value over debt above it afterwards. It sits above the liquidation line, so no action can open a position that
    /// is already liquidatable; at 1.25 a position is at most 5x its collateral. 0 in a config created before this
    /// field: `borrow_line` reads `DEFAULT_BORROW_LINE_BPS` then.
    pub borrow_line_bps: u16,
    pub reserved: [u8; 74],
}

/// One setting, as `admin_update_config` changes it (like Kamino's `update_lending_market(mode, value)`): the deploy
/// script sends every value from the network config. The asset, reserve and integration updates
/// change the account passed with them; the program only checks each value's bounds.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigUpdate {
    /// `max_debts`: debts one margin may hold. `max_assets`: the allow-list plus `max_debts` stays within it, so a
    /// valuation over every allowed token (`ALL_TOKENS`) fits one oracle call (at most `MAX_TOTAL_POSITIONS`).
    MarginLimits { max_assets: u8, max_debts: u8 },
    /// Tokens one margin may hold at once, 1 to `MAX_ASSETS`.
    TokenLimit { max_tokens: u8 },
    /// The liquidation line, `MIN_HEALTH_LINE_BPS` to `MAX_HEALTH_LINE_BPS`, below the borrow line. Raising it makes
    /// a margin between the old and the new line liquidatable at once.
    HealthLine { bps: u16 },
    /// Normal, borrow paused, withdraw only (the pause: withdraw, redeem and repay) or halted (repay only).
    OperatingMode { mode: u8 },
    /// Who `admin_collect_protocol_fees` pays the pools' interest fees to; any key but the default.
    Treasury { treasury: Pubkey },
    /// The admin's successor, who takes over by signing `authority_accept_admin`; the default key cancels a proposal,
    /// since it can never sign.
    ProposeAdmin { admin: Pubkey },
    /// An asset's settings: how much of it one margin may count toward borrowing, and whether it is collateral.
    /// Whether it may be borrowed is its pool's `status` (`Reserve`).
    AssetLimits { max_collateral_per_margin: u64, collateral_enabled: bool },
    /// Whether owners may deposit an asset directly (a farm receipt only arrives through its farm); balances already in
    /// margins keep counting either way.
    AssetDeposits { enabled: bool },
    /// Puts an asset on or takes it off the allow-list; a token off it counts nothing in any margin.
    TokenAllowed { allowed: bool },
    /// A pool's rate curve, reserve factor, caps and status.
    Reserve { rate_curve: RateCurve, reserve_factor_bps: u16, supply_cap: u64, borrow_cap: u64, status: u8 },
    /// Switches an integration on or off; off, a margin may only make calls that spend nothing through it.
    IntegrationEnabled { enabled: bool },
    /// The borrow line, `MIN_HEALTH_LINE_BPS` to `MAX_HEALTH_LINE_BPS`, above the liquidation line. Lowering it lets
    /// margins borrow more; raising it only stops new risk, it never liquidates anyone.
    BorrowLine { bps: u16 },
}

/// What a margin's held-token bookkeeping needs from the protocol config, copied out so an instruction can keep it
/// while it holds the margin mutably.
#[derive(Clone, Copy, Debug)]
pub struct TokenLimit {
    pub max_tokens: u8,
    allowed: [u16; MAX_ASSETS],
}

impl TokenLimit {
    pub fn is_allowed(&self, asset_index: u16) -> bool {
        is_listed(&self.allowed, asset_index)
    }
}

/// Whether `asset_index` is on the allow-list. An empty slot is never a token.
fn is_listed(allowed: &[u16; MAX_ASSETS], asset_index: u16) -> bool {
    asset_index != EMPTY_ASSET_INDEX && allowed.contains(&asset_index)
}

impl ProtocolConfig {
    pub fn token_limit(&self) -> TokenLimit {
        TokenLimit { max_tokens: self.max_tokens_per_margin, allowed: self.allowed_tokens }
    }

    /// From 1 to `MAX_ASSETS`: a close-out lists every token a margin holds, so the limit is never off.
    pub fn set_token_limit(&mut self, max_tokens_per_margin: u8) -> Result<()> {
        require!(
            max_tokens_per_margin > 0 && usize::from(max_tokens_per_margin) <= MAX_ASSETS,
            VannaError::InvalidRiskParameters
        );
        self.max_tokens_per_margin = max_tokens_per_margin;
        Ok(())
    }

    pub fn allowed_token_indexes(&self) -> impl Iterator<Item = u16> + '_ {
        self.allowed_tokens.iter().copied().filter(|v| *v != EMPTY_ASSET_INDEX)
    }

    pub fn allowed_token_count(&self) -> usize {
        self.allowed_token_indexes().count()
    }

    pub fn is_allowed_token(&self, asset_index: u16) -> bool {
        is_listed(&self.allowed_tokens, asset_index)
    }

    pub fn allow_token(&mut self, asset_index: u16) -> Result<()> {
        if self.is_allowed_token(asset_index) {
            return Ok(());
        }
        require!(self.fits(self.allowed_token_count() + 1), VannaError::TooManyAssets);
        let slot =
            self.allowed_tokens.iter_mut().find(|v| **v == EMPTY_ASSET_INDEX).ok_or(VannaError::TooManyAssets)?;
        *slot = asset_index;
        Ok(())
    }

    pub fn disallow_token(&mut self, asset_index: u16) {
        self.allowed_tokens.iter_mut().filter(|v| **v == asset_index).for_each(|v| *v = EMPTY_ASSET_INDEX);
    }

    pub fn set_margin_limits(&mut self, max_assets: u8, max_debts: u8) -> Result<()> {
        require!(
            max_debts > 0 && usize::from(max_debts) <= MAX_ASSETS && max_assets <= MAX_TOTAL_POSITIONS,
            VannaError::InvalidRiskParameters
        );
        require!(
            self.allowed_token_count() + usize::from(max_debts) <= usize::from(max_assets),
            VannaError::TooManyAssets
        );
        self.max_assets_per_margin = max_assets;
        self.max_debts_per_margin = max_debts;
        Ok(())
    }

    pub fn set_treasury(&mut self, treasury: Pubkey) -> Result<()> {
        require_keys_neq!(treasury, Pubkey::default(), VannaError::InvalidTreasury);
        self.treasury = treasury;
        Ok(())
    }

    pub fn health_line_wad(&self) -> u128 {
        u128::from(self.health_line_bps) * (WAD / u128::from(BASIS_POINTS))
    }

    /// Sets the liquidation line: within `MIN_HEALTH_LINE_BPS..=MAX_HEALTH_LINE_BPS` and below the borrow line.
    pub fn set_health_line(&mut self, health_line_bps: u16) -> Result<()> {
        require!(
            (MIN_HEALTH_LINE_BPS..=MAX_HEALTH_LINE_BPS).contains(&health_line_bps)
                && health_line_bps < self.borrow_line(),
            VannaError::InvalidHealthLine
        );
        self.health_line_bps = health_line_bps;
        Ok(())
    }

    /// The borrow line in bps. A config created before `borrow_line_bps` existed reads 0 there and gets
    /// `DEFAULT_BORROW_LINE_BPS`, or its liquidation line if that is higher, so borrowing is never checked against
    /// less than the line that liquidates.
    pub fn borrow_line(&self) -> u16 {
        match self.borrow_line_bps {
            0 => DEFAULT_BORROW_LINE_BPS.max(self.health_line_bps),
            bps => bps,
        }
    }

    pub fn borrow_line_wad(&self) -> u128 {
        u128::from(self.borrow_line()) * (WAD / u128::from(BASIS_POINTS))
    }

    /// Sets the borrow line: within `MIN_HEALTH_LINE_BPS..=MAX_HEALTH_LINE_BPS` and above the liquidation line.
    pub fn set_borrow_line(&mut self, borrow_line_bps: u16) -> Result<()> {
        require!(
            (MIN_HEALTH_LINE_BPS..=MAX_HEALTH_LINE_BPS).contains(&borrow_line_bps)
                && borrow_line_bps > self.health_line_bps,
            VannaError::InvalidHealthLine
        );
        self.borrow_line_bps = borrow_line_bps;
        Ok(())
    }

    pub fn can_add_debt(&self, margin: &MarginAccount) -> bool {
        margin.debt_count < self.max_debts_per_margin
    }

    fn fits(&self, allowed_tokens: usize) -> bool {
        allowed_tokens + usize::from(self.max_debts_per_margin) <= usize::from(self.max_assets_per_margin)
    }
}
