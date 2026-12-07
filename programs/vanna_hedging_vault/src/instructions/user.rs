//! Users' instructions: deposit USDC for shares, withdraw shares for USDC, or leave in kind when the vault holds no
//! position and no price is needed.
use super::vault::*;
use crate::math::*;
use crate::phoenix::*;
use crate::state::*;
use crate::swap::*;
use crate::token::*;
use anchor_lang::prelude::*;
use anchor_spl::associated_token::{get_associated_token_address, AssociatedToken};
use anchor_spl::token::{Token, TokenAccount};

// ---------------------------------------------------------------- deposit

#[derive(Accounts)]
pub struct Deposit<'info> {
    #[account(mut)]
    pub user: Signer<'info>,
    pub core: VaultCore<'info>,
    /// CHECK: the user's share account (their associated token account), created if missing.
    #[account(
        mut,
        address = get_associated_token_address(user.key, &core.share_mint.key()),
    )]
    pub user_shares: UncheckedAccount<'info>,
    /// The user's USDC: deposits are USDC only.
    #[account(mut, token::mint = core.usdc_mint, token::authority = user)]
    pub user_usdc: Box<Account<'info, TokenAccount>>,
    /// CHECK: the whitelisted swap venue (Jupiter), which buys the asset.
    #[account(address = core.config.swap_program @ VaultError::InvalidSwapAccounts)]
    pub swap_program: UncheckedAccount<'info>,
    /// CHECK: the vault authority's wrapped-SOL account, opened and closed around the SOL
    /// vault's swap.
    #[account(mut, address = get_associated_token_address(&core.authority.key(), &NATIVE_MINT))]
    pub vault_wsol: Option<UncheckedAccount<'info>>,
    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

/// Deposits `usdc_amount` of USDC, buys the asset with it through `route`, trades the short to
/// match the asset the vault then holds and mints shares for the value the deposit added after
/// its own swap and trade.
///
/// How much USDC buys the asset is the vault's target mix (`swap::deposit_swap_amount`):
/// - ETH or BTC vault: half buys the asset, half stays as the short's margin (1x).
/// - SOL vault: all of it buys SOL, which is Phoenix collateral itself.
///
/// Deposits are refused while the vault owes more than it holds.
///
/// A deposit may add at most `max_deposit_usd` and keep the vault within its caps
/// (`VaultCore::check_caps`).
pub fn deposit<'info>(
    ctx: Context<'info, Deposit<'info>>,
    gti: u8,
    atb: u8,
    usdc_amount: u64,
    min_shares: u64,
    route: SwapRoute,
) -> Result<()> {
    let a = &ctx.accounts;
    let core = &a.core;
    let vault = &core.basis_vault;
    core.config.require_live()?;
    require!(vault.deposits_open, VaultError::DepositsClosed);
    let planned = deposit_swap_amount(usdc_amount, vault.target_margin_bps)?;
    require!(planned > 0, VaultError::ZeroAmount);
    // A deposit that keeps USDC as margin puts it into Phoenix, which restarts Phoenix's deposit
    // cooldown for every USDC exit of the vault's one trader: while Phoenix runs a cooldown,
    // anyone could keep all exits held for cents a time (B-10).
    require!(
        planned == usdc_amount || phoenix_globals(&core.phoenix.global_config)?.deposit_cooldown_slots == 0,
        VaultError::PhoenixDepositCooldown
    );

    let vault_key = vault.key();
    let seeds = vault.authority_seeds(&vault_key);
    let signer: &[&[&[u8]]] = &[&seeds];
    let token_program = a.token_program.to_account_info();
    let system_program = a.system_program.to_account_info();
    let user = a.user.to_account_info();
    let trader = core.trader(ctx.remaining_accounts, gti, atb, &token_program, &system_program, &[&user])?;
    let market = core.market()?;

    let before = core.snapshot(&trader, &market, true)?;
    let nav_before = before.nav(&market)?;
    let notional_before = before.notional(&market)?;
    let supply = core.share_supply()?;
    // A vault that owes more than it holds would spend the deposit on its debt first.
    let equity = before.equity(&market)?;
    require!(equity > 0 || (supply == 0 && equity == 0), VaultError::VaultInsolvent);

    // The user's USDC comes in and buys the asset at spot.
    transfer(a.user_usdc.as_ref().as_ref(), &core.vault_usdc, &user, usdc_amount, &[])?;
    let accounts = route_accounts(ctx.remaining_accounts, gti, atb, &route)?;
    let venue = Some(&a.swap_program);
    let (spent, bought) = match &core.vault_asset {
        Some(vault_asset) => {
            core.swap(venue, accounts, &route, Sell::Usdc, planned, &before.price, vault_asset, signer)?
        }
        None => {
            // The SOL vault buys wrapped SOL, unwraps it and posts it to Phoenix.
            let wsol = a.vault_wsol.as_deref().ok_or(VaultError::InvalidSwapAccounts)?;
            let authority = core.authority.to_account_info();
            let lamports_before = authority.lamports();
            create_ata_idempotent(&user, wsol, &authority, &core.asset_mint, &system_program, &token_program, &[])?;
            let fill = core.swap(venue, accounts, &route, Sell::Usdc, planned, &before.price, wsol, signer)?;
            close_account(wsol, &authority, &authority, signer)?;
            trader.deposit_native_sol(&user, &authority, fill.1, signer)?;
            // The wrapped-SOL account's rent goes back to the user, who paid it.
            let rent = authority.lamports() - lamports_before;
            system_transfer(&authority, &user, rent, signer)?;
            fill
        }
    };

    // The USDC left becomes the short's margin on Phoenix.
    trader.deposit_usdc(&core.ember(), usdc_amount - spent, signer)?;

    // Only the deposit's own asset is hedged (B-09).
    core.hedge_growth(&trader, &market, &before, before.asset_units, core.asset_units()?, vault.slippage_bps, signer)?;
    let after = core.snapshot(&trader, &market, true)?;
    let nav_after = after.nav(&market)?;
    let notional_after = after.notional(&market)?;
    core.check_caps(&market, &before, &after)?;
    require!(
        margin_ok(
            (before.margin.effective, notional_before),
            (after.margin.effective, notional_after),
            vault.margin_bps,
            true,
        ),
        VaultError::MarginTooThin
    );

    let value = nav_after.saturating_sub(nav_before);
    require!(value > 0, VaultError::NothingDeposited);
    require!(value <= vault.max_deposit_usd as u128, VaultError::DepositTooLarge);
    let shares = to_u64(shares_for_value(value, nav_before, supply)?)?;
    require!(shares > 0 && shares >= min_shares, VaultError::SharesTooLow);

    let share_mint = core.share_mint.to_account_info();
    let user_shares = a.user_shares.to_account_info();
    let authority = core.authority.to_account_info();
    create_ata_idempotent(&user, &user_shares, &user, &share_mint, &system_program, &token_program, &[])?;
    mint_to(&share_mint, &user_shares, &authority, shares, signer)?;

    emit!(Deposited {
        basis_vault: vault_key,
        user: a.user.key(),
        usdc_amount,
        asset_bought: bought,
        shares,
        value_usd: to_u64(value)?,
        nav_before_usd: to_u64(nav_before)?,
        position_lots: after.position_lots,
    });
    Ok(())
}

// ---------------------------------------------------------------- withdraw

#[derive(Accounts)]
pub struct Withdraw<'info> {
    /// Gets back the rent of the wrapped-SOL account the SOL vault sells through.
    #[account(mut)]
    pub user: Signer<'info>,
    pub core: VaultCore<'info>,
    #[account(mut, associated_token::mint = core.share_mint, associated_token::authority = user)]
    pub user_shares: Box<Account<'info, TokenAccount>>,
    /// Receives the payout: withdrawals are USDC only.
    #[account(mut, token::mint = core.usdc_mint, token::authority = user)]
    pub user_usdc: Box<Account<'info, TokenAccount>>,
    /// CHECK: the whitelisted swap venue (Jupiter), which sells the leaver's part of the asset.
    #[account(address = core.config.swap_program @ VaultError::InvalidSwapAccounts)]
    pub swap_program: Option<UncheckedAccount<'info>>,
    /// CHECK: the vault authority's wrapped-SOL account, opened and closed around the SOL
    /// vault's swap.
    #[account(mut, address = get_associated_token_address(&core.authority.key(), &NATIVE_MINT))]
    pub vault_wsol: Option<UncheckedAccount<'info>>,
    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
    /// The leaver's asset account, for a spot-vault exit paid in kind: with no route, the
    /// leaver's part of the tokens comes here instead of being sold (B-07).
    #[account(mut, token::mint = core.basis_vault.asset_mint, token::authority = user)]
    pub user_asset: Option<Box<Account<'info, TokenAccount>>>,
}

/// Burns `shares` and pays out their part of the vault in USDC, after the leaver's own trade:
/// the short shrinks with the asset that leaves, and the payout is the NAV after that trade
/// less the part that stays with the other holders.
///
/// The leaver's part of the asset is sold for USDC through `route` (resized to the exact
/// amount, `swap::resize_route`); the rest of the payout is USDC from Phoenix. The leaver
/// carries the swap's cost, and `min_usdc_out` applies to the USDC they receive. A spot vault
/// sells the leaver's part of its tokens. The SOL vault takes SOL out first: its USDC is
/// Phoenix margin that only leaves once the short is gone. When Phoenix lets only part of the
/// payout leave (SOL that must stay to cover USDC the vault owes, or USDC still held as
/// margin), the leaver gets that part and burns shares for it alone; they keep the rest.
///
/// Withdrawals have no caps: holders can always leave while Jupiter can sell their asset. A
/// withdrawal only ever closes short, its share of it (`VaultCore::close_part`), and does not
/// depend on Phoenix's market map.
pub fn withdraw<'info>(
    ctx: Context<'info, Withdraw<'info>>,
    gti: u8,
    atb: u8,
    shares: u64,
    min_usdc_out: u64,
    route: Option<SwapRoute>,
) -> Result<()> {
    let a = &ctx.accounts;
    let core = &a.core;
    let vault = &core.basis_vault;
    require!(shares > 0, VaultError::ZeroAmount);
    require!(shares <= a.user_shares.amount, VaultError::NotEnoughShares);

    let vault_key = vault.key();
    let seeds = vault.authority_seeds(&vault_key);
    let signer: &[&[&[u8]]] = &[&seeds];
    let token_program = a.token_program.to_account_info();
    let system_program = a.system_program.to_account_info();
    let user = a.user.to_account_info();
    let share_mint = core.share_mint.to_account_info();
    let user_shares = a.user_shares.to_account_info();
    let authority = core.authority.to_account_info();

    let trader = core.trader(ctx.remaining_accounts, gti, atb, &token_program, &system_program, &[&user])?;
    let market = core.market()?;
    let supply = core.share_supply()?;
    let before = core.snapshot(&trader, &market, false)?;
    let nav_before = before.nav(&market)?;

    // The asset that leaves, estimated before the trade so the short can shrink with it.
    let part_usd = mul_div(nav_before, shares as u128, supply as u128, false)?;
    let part_units = to_u64(before.price.tokens_for_usd(part_usd, market.decimals, false)?)?;
    let units = before.asset_units;
    let floor_bps = before.exit_floor_bps(&market, vault.margin_bps)?;
    // The margin protections are for the holders who stay; the last one out leaves nobody.
    let others_stay = shares < supply;
    // After a rally the SOL vault owes Phoenix USDC. A leaver who sells takes their share of the
    // SOL and pays their share of that debt out of the sale, so the SOL, the short and the debt
    // all shrink by the same fraction and those who stay keep their margin ratio (B-08). The
    // last one out repays too: Phoenix holds back the SOL that covers an unpaid debt, so without
    // the repayment that SOL could never leave. Phoenix checks the margin when the SOL leaves,
    // before the sale repays, so a large exit may take more than one transaction; each burns
    // only the shares it paid for.
    let debt = (-before.margin.equity).max(0) as u128;
    // (Not while Phoenix bars the trader's deposits: the repayment could not go back in.)
    let repays_debt =
        core.vault_asset.is_none() && route.is_some() && debt > 0 && trader_can_deposit(&core.trader_account)?;
    // The leaver's part of the asset, before anything limits it.
    let pro_rata = to_u64(mul_div(units as u128, shares as u128, supply as u128, false)?)?;
    let leaving = match &core.vault_asset {
        None if repays_debt => pro_rata.min(before.native_withdrawable(&market, true)?),
        // Paid in kind there is no sale to repay from: then never so much SOL that the others
        // are left near Phoenix's initial margin (B-08).
        None => {
            let phoenix_allows = part_units.min(before.native_withdrawable(&market, true)?);
            match others_stay {
                true => phoenix_allows.min(before.sol_exit_room(&market, floor_bps)?),
                false => phoenix_allows,
            }
        }
        Some(_) => pro_rata.min(part_units),
    };
    // The SOL vault's last holder closes the whole short, even when Phoenix holds part of the
    // SOL back for the vault's debt: that SOL is theirs alone, and once the sale has repaid the
    // debt their next withdrawal takes it with no trade (whose fee would owe Phoenix again).
    let closing = match core.vault_asset.is_none() && !others_stay {
        true => units,
        false => leaving,
    };
    let closed = core.close_part(&trader, &before, closing, signer)?;
    // An exit whose asset is too small to hedge even half a lot takes no asset: it would leave
    // the vault over-short (B-18). Its payout comes from USDC, as far as Phoenix lets it.
    let leaving = match closed == 0 && before.short_lots() > 0 && market.hedge_lots(leaving)? == 0 {
        true => 0,
        false => leaving,
    };

    let after = core.snapshot(&trader, &market, false)?;
    let price = after.price;
    let nav_after = after.nav(&market)?;
    // The leaver carries their own trade's cost but takes no gain from it: a mark their trade
    // moved re-prices the vault's unhedged rest for everyone, not for them alone (B-09).
    let nav_after = (nav_after as i128 - after.revaluation(&market, &before.price, leaving)?).max(0) as u128;
    let payout = withdrawal_payout(nav_before, nav_after.min(nav_before), shares, supply)?;
    // What the leaver's own trade took out of the vault: theirs alone, even when Phoenix lets
    // only part of the payout leave now.
    let cost = nav_before.saturating_sub(nav_after);
    let (asset_out, usdc_out, repay, paid) = if repays_debt {
        // Each SOL unit sold is worth the vault's equity per unit to the leaver: its price less
        // its share of the debt, which goes back into Phoenix.
        let units_after = after.asset_units as u128;
        let debt_after = (-after.margin.equity).max(0) as u128;
        let equity_after = after.equity(&market)?.max(0) as u128;
        let phoenix_allows = after.native_withdrawable(&market, false)?;
        let mut asset_out = leaving.min(phoenix_allows);
        if equity_after > 0 {
            asset_out = asset_out.min(to_u64(mul_div(payout, units_after, equity_after, false)?)?);
        }
        let value = price.usd_value(asset_out as u128, market.decimals, false)?;
        let mut repay = mul_div(debt_after, asset_out as u128, units_after.max(1), true)?;
        // Held back by Phoenix's margin, the leaver has to come back for the rest. The sale then
        // repays all the debt it can (what it fetches at worst, within the slippage the swap is
        // held to), so the SOL Phoenix held back for that debt can follow. No one's share of the
        // vault changes: the leaver is paid, and burns shares for, the sale less the repayment.
        if leaving < pro_rata || phoenix_allows < leaving {
            let worst_sale = mul_div(value, BPS_SCALE - vault.slippage_bps as u128, BPS_SCALE, false)?;
            repay = repay.max(debt_after.min(worst_sale));
        }
        let repay = to_u64(repay)?;
        (asset_out, 0, repay, value.saturating_sub(repay as u128))
    } else {
        let mut asset_out = leaving.min(to_u64(price.tokens_for_usd(payout, market.decimals, false)?)?);
        if core.vault_asset.is_none() {
            // The trade's own costs came out of the margin too: check against what is left.
            asset_out = asset_out.min(after.native_withdrawable(&market, false)?);
        }
        let asset_usd = price.usd_value(asset_out as u128, market.decimals, true)?;
        let mut usdc_room = after.margin.withdrawable;
        if core.vault_asset.is_none() && others_stay {
            // USDC out of the SOL vault thins the others' margin too (B-08).
            usdc_room = usdc_room.min(after.usdc_exit_room(&market, asset_out, floor_bps)?);
        }
        let usdc_out = to_u64(payout.saturating_sub(asset_usd))?.min(usdc_room);
        let paid = price.usd_value(asset_out as u128, market.decimals, false)? + usdc_out as u128;
        (asset_out, usdc_out, 0, paid)
    };
    let burned = shares_burned(shares, paid, payout, cost)?;
    require!(burned > 0, VaultError::NothingToWithdraw);
    // The leaver's part of the asset is sold through `route`, or, with no route, paid in kind:
    // the leaver's tokens (or SOL) themselves, valued at the mark like a sale. An exit never
    // has to wait for Jupiter to price the asset near the mark (B-07).
    require!(asset_out > 0 || route.is_none(), VaultError::SwapNotNeeded);

    burn(&share_mint, &user_shares, &user, burned, &[])?;
    trader.withdraw_usdc(&core.ember(), usdc_out, signer)?;
    let mut received = 0;
    if asset_out > 0 && route.is_none() {
        core.pay_in_kind(&trader, &user, &a.user_asset, asset_out, signer)?;
    }
    if let Some(route) = &route {
        let accounts = route_accounts(ctx.remaining_accounts, gti, atb, route)?;
        let venue = a.swap_program.as_ref();
        received = match &core.vault_asset {
            Some(vault_asset) => {
                core.swap(venue, accounts, route, Sell::Asset, asset_out, &price, vault_asset, signer)?.1
            }
            None => {
                // The SOL leaves Phoenix to the authority and is wrapped to be sold.
                let wsol = a.vault_wsol.as_deref().ok_or(VaultError::InvalidSwapAccounts)?;
                create_ata_idempotent(&user, wsol, &authority, &core.asset_mint, &system_program, &token_program, &[])?;
                trader.withdraw_native_sol(&authority, asset_out, signer)?;
                system_transfer(&authority, wsol, asset_out, signer)?;
                sync_native(wsol)?;
                let (_, received) = core.swap(venue, accounts, route, Sell::Asset, asset_out, &price, wsol, signer)?;
                // All of it was sold: closing the account pays the user their rent back.
                close_account(wsol, &user, &authority, signer)?;
                received
            }
        };
    }
    // The leaver's share of the SOL vault's USDC debt stays in the vault's USDC account and goes
    // back into Phoenix last (B-08), after this instruction's own events: Phoenix's and Ember's
    // logs would otherwise push them past Solana's log limit.
    require!(received >= repay, VaultError::PayoutTooLow);
    let usdc_paid = usdc_out + received - repay;
    transfer(&core.vault_usdc, a.user_usdc.as_ref().as_ref(), &authority, usdc_paid, signer)?;
    // Paid in kind, the minimum applies to the value paid: the asset at the mark plus the USDC.
    let in_kind = match asset_out > 0 && route.is_none() {
        true => price.usd_value(asset_out as u128, market.decimals, false)?,
        false => 0,
    };
    require!(usdc_paid as u128 + in_kind >= min_usdc_out as u128, VaultError::PayoutTooLow);

    emit!(Withdrawn {
        basis_vault: vault_key,
        user: a.user.key(),
        shares: burned,
        payout_usd: to_u64(paid)?,
        asset_sold: asset_out,
        usdc_out: usdc_paid,
        position_lots: after.position_lots,
    });
    if repay > 0 {
        trader.deposit_usdc(&core.ember(), repay, signer)?;
    }
    Ok(())
}

// ---------------------------------------------------------------- exit in kind

#[derive(Accounts)]
pub struct ExitInKind<'info> {
    #[account(mut)]
    pub user: Signer<'info>,
    pub core: VaultCore<'info>,
    #[account(mut, associated_token::mint = core.share_mint, associated_token::authority = user)]
    pub user_shares: Box<Account<'info, TokenAccount>>,
    #[account(mut, token::mint = core.usdc_mint, token::authority = user)]
    pub user_usdc: Box<Account<'info, TokenAccount>>,
    /// The leaver's asset account (spot vaults): their part of the tokens comes here.
    #[account(mut, token::mint = core.basis_vault.asset_mint, token::authority = user)]
    pub user_asset: Option<Box<Account<'info, TokenAccount>>>,
    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

/// An exit that needs no price (B-06).
///
/// `withdraw` values the vault from Phoenix's Hawkeye views and runs Phoenix's `SyncNative`
/// first. If Phoenix delists the vault's market (it closes every position, then tombstones or
/// drops the market), sets its mark to zero or stops the trader's deposits, those calls fail
/// and `withdraw` cannot run. This exit reads the vault's Phoenix trader account directly and
/// needs nothing else from Phoenix but its withdrawals. It runs only while the vault holds no
/// position on Phoenix: then what each share owns is plain, `shares / supply` of the vault's
/// asset (its tokens, or the SOL in its trader account) and of its USDC collateral, and the
/// leaver takes exactly that, in kind.
pub fn exit_in_kind<'info>(ctx: Context<'info, ExitInKind<'info>>, gti: u8, atb: u8, shares: u64) -> Result<()> {
    let a = &ctx.accounts;
    let core = &a.core;
    let vault = &core.basis_vault;
    require!(shares > 0, VaultError::ZeroAmount);
    require!(shares <= a.user_shares.amount, VaultError::NotEnoughShares);
    let supply = core.share_supply()?;
    let (open, collateral, native_sol) = phoenix_holdings(&core.trader_account)?;
    require!(!open, VaultError::PositionOpen);
    // A vault that owes Phoenix USDC would hand out asset its debt has a claim on.
    require!(collateral >= 0, VaultError::VaultInsolvent);

    let vault_key = vault.key();
    let seeds = vault.authority_seeds(&vault_key);
    let signer: &[&[&[u8]]] = &[&seeds];
    let token_program = a.token_program.to_account_info();
    let system_program = a.system_program.to_account_info();
    let user = a.user.to_account_info();
    let authority = core.authority.to_account_info();
    let trader = core.trader(ctx.remaining_accounts, gti, atb, &token_program, &system_program, &[&user])?;

    let part = |amount: u64| -> Result<u64> { to_u64(mul_div(amount as u128, shares as u128, supply as u128, false)?) };
    let usdc_out = part(collateral as u64)?;
    let asset_out = match &core.vault_asset {
        Some(vault_asset) => part(token_amount(vault_asset)?)?,
        None => part(native_sol)?,
    };
    require!(usdc_out > 0 || asset_out > 0, VaultError::NothingToWithdraw);

    burn(&core.share_mint.to_account_info(), &a.user_shares.to_account_info(), &user, shares, &[])?;
    if usdc_out > 0 {
        trader.withdraw_usdc(&core.ember(), usdc_out, signer)?;
        transfer(&core.vault_usdc, a.user_usdc.as_ref().as_ref(), &authority, usdc_out, signer)?;
    }
    if asset_out > 0 {
        core.pay_in_kind(&trader, &user, &a.user_asset, asset_out, signer)?;
    }
    emit!(Withdrawn {
        basis_vault: vault_key,
        user: a.user.key(),
        shares,
        payout_usd: usdc_out,
        asset_sold: 0,
        usdc_out,
        position_lots: 0,
    });
    Ok(())
}
