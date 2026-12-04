use crate::constants::{MAX_RATE_COEFF_WAD, MAX_RESERVE_FACTOR_BPS, RESERVE_SEED};
use crate::errors::VannaError;
use crate::math::{accrue, lender_total_assets, mul_div_floor};
use crate::state::debt_position::DebtPosition;
use crate::state::protocol_config::ProtocolAction;
use anchor_lang::prelude::*;

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReserveStatus {
    Active = 0,
    SupplyOnly = 1,
    RepayOnly = 2,
    Frozen = 3,
}

impl ReserveStatus {
    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Active),
            1 => Some(Self::SupplyOnly),
            2 => Some(Self::RepayOnly),
            3 => Some(Self::Frozen),
            _ => None,
        }
    }
}

/// A pool's status. Supply-only stops borrowing, repay-only also supplying, and frozen also redeeming. Repaying never
/// checks it.
pub fn assert_reserve_action_allowed(status_byte: u8, action: ProtocolAction) -> Result<()> {
    use ReserveStatus::*;
    let status = ReserveStatus::from_u8(status_byte).ok_or(VannaError::InvalidReserveStatus)?;
    let allowed = match action {
        ProtocolAction::Supply => matches!(status, Active | SupplyOnly),
        ProtocolAction::Redeem => status != Frozen,
        ProtocolAction::Borrow => status == Active,
        _ => true,
    };
    require!(allowed, VannaError::InvalidReserveStatus);
    Ok(())
}

#[derive(AnchorSerialize, AnchorDeserialize, InitSpace, Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateCurve {
    pub linear_coeff_wad: u64,
    pub jump_coeff_wad: u64,
    pub rate_multiplier_wad: u64,
}

impl RateCurve {
    pub fn validate(&self) -> Result<()> {
        for coeff in [self.linear_coeff_wad, self.jump_coeff_wad, self.rate_multiplier_wad] {
            require!(coeff > 0 && coeff <= MAX_RATE_COEFF_WAD, VannaError::InvalidRateModel);
        }
        Ok(())
    }
}

#[account]
#[derive(InitSpace)]
pub struct Reserve {
    pub asset_config: Pubkey,
    pub underlying_mint: Pubkey,
    /// The reserve's token account: lenders' cash, repayments and fees.
    pub liquidity_vault: Pubkey,
    /// The lenders' share token.
    pub share_mint: Pubkey,

    /// The most lenders may own, cash plus borrows.
    pub supply_cap: u64,
    pub borrow_cap: u64,
    /// The cash the pool counts: a token sent straight to the vault is not counted.
    pub accounted_liquidity_assets: u64,
    /// What borrowers owe, interest included.
    pub total_borrow_assets: u64,
    /// Debt shares across all positions.
    pub total_borrow_shares: u128,
    /// The treasury's share of interest not yet collected.
    pub accrued_protocol_fees: u64,
    /// When interest last accrued.
    pub last_update_timestamp: i64,

    /// `DefaultRateModel`'s c1, c2 and c3.
    pub rate_curve: RateCurve,
    /// The treasury's share of interest, in bps.
    pub reserve_factor_bps: u16,
    /// `ReserveStatus`.
    pub status: u8,
    pub bump: u8,
    /// Lender shares, the first supply's unminted `MIN_INITIAL_SHARES` included.
    pub total_supply_shares: u64,
    /// The fractions of a unit of interest and of fee left by rounding down, carried to the next accrual.
    pub interest_remainder_wad: u128,
    pub fee_remainder: u64,
    pub reserved: [u8; 112],
}

impl Reserve {
    /// The reserve's PDA seeds, for signing as its liquidity vault's owner and its share mint's authority.
    pub fn seeds(&self) -> [&[u8]; 3] {
        [RESERVE_SEED, self.underlying_mint.as_ref(), std::slice::from_ref(&self.bump)]
    }

    pub fn accrue_interest(&mut self, now: i64) -> Result<()> {
        let accrual = accrue(self, now)?;
        self.total_borrow_assets = accrual.new_total_borrow_assets;
        self.accrued_protocol_fees = accrual.new_accrued_protocol_fees;
        self.interest_remainder_wad = accrual.new_interest_remainder_wad;
        self.fee_remainder = accrual.new_fee_remainder;
        self.last_update_timestamp = now;
        Ok(())
    }

    pub fn lender_assets(&self) -> Result<u64> {
        lender_total_assets(self.accounted_liquidity_assets, self.total_borrow_assets, self.accrued_protocol_fees)
    }

    pub fn repay(&mut self, position: &mut DebtPosition, received: u64, debt: u64) -> Result<u128> {
        let shares = match received >= debt {
            true => position.borrow_shares,
            false => mul_div_floor(received as u128, self.total_borrow_shares, self.total_borrow_assets as u128)?
                .min(position.borrow_shares),
        };
        self.accounted_liquidity_assets =
            self.accounted_liquidity_assets.checked_add(received).ok_or(VannaError::MathOverflow)?;
        self.total_borrow_assets = self.total_borrow_assets.saturating_sub(received.min(debt));
        self.burn_debt_shares(position, shares)?;
        Ok(shares)
    }

    fn burn_debt_shares(&mut self, position: &mut DebtPosition, shares: u128) -> Result<()> {
        self.total_borrow_shares = self.total_borrow_shares.checked_sub(shares).ok_or(VannaError::MathUnderflow)?;
        position.debit_shares(shares)?;
        if self.total_borrow_shares == 0 {
            self.total_borrow_assets = 0;
            self.interest_remainder_wad = 0;
        }
        Ok(())
    }

    /// The pool's settings, as `admin_initialize_reserve` and `ConfigUpdate::Reserve` set them: each bound is checked
    /// here, so both check the same.
    pub fn configure(
        &mut self,
        rate_curve: RateCurve,
        reserve_factor_bps: u16,
        supply_cap: u64,
        borrow_cap: u64,
        status: u8,
    ) -> Result<()> {
        rate_curve.validate()?;
        require!(reserve_factor_bps <= MAX_RESERVE_FACTOR_BPS, VannaError::InvalidRateModel);
        ReserveStatus::from_u8(status).ok_or(VannaError::InvalidReserveStatus)?;
        self.rate_curve = rate_curve;
        self.reserve_factor_bps = reserve_factor_bps;
        self.supply_cap = supply_cap;
        self.borrow_cap = borrow_cap;
        self.status = status;
        Ok(())
    }
}
