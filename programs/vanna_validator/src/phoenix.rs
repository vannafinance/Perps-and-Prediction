//! Phoenix perps and Ember, its collateral wrapper: which calls a margin may make there. A margin may swap its USDC for
//! PHUSD (Phoenix's collateral) at Ember and back, deposit PHUSD into its trader account at Phoenix, withdraw it (paid
//! now, never queued), and place immediate-or-cancel orders with a limit price in one of the markets
//! `vanna_oracle::phoenix::MARKETS` lists. Any other market, instruction or account layout is refused. A liquidation
//! (`review_liquidation_call`) may only close: reduce-only orders in those markets, and withdrawals into the margin's
//! own PHUSD vault.
//!
//! The validator only says whether a call is allowed. What a call does to the margin is checked by the core after it
//! runs, with the oracle's prices: at most five positions, each market's leverage cap, a liquidation's price band.
//!
//! Ember calls name the margin (0), Ember's state, the USDC and PHUSD mints, the margin's USDC (4) and PHUSD (5)
//! vaults, Ember's vault and the token program:
//! - deposit (`u64` amount): the margin's USDC pays at most `amount`, its PHUSD receives;
//! - withdraw (`Option<u64>`, none for everything): its PHUSD pays, its USDC receives.
//!
//! Every Phoenix call starts with Phoenix (0), its log authority, the exchange (2) and the margin, which signs (3):
//! - deposit (`u64`): the margin's PHUSD (4) pays, into its trader (5) and the global vault (6), then the token program
//!   and the trader index and active buffer arenas;
//! - withdraw (`u64`): the trader (4), the asset map (5), the global vault (6), the margin's PHUSD (7) receives, the
//!   token program, the arenas, and last the withdrawal queue;
//! - order: the trader (4), the asset map (5), the arenas, the orderbook and its spline.
//!
//! Unlike the other modules this one is passed the call's accounts: it reads Phoenix's exchange (for its vault, asset
//! map and arenas), the asset map (to see which market an orderbook trades) and the withdrawal queue.
use crate::{selector, ValidatorError};
use anchor_lang::prelude::*;
use vanna_credit_layer::interface::{CallContext, CallPermit};
use vanna_oracle::phoenix::{
    allowed_orderbook, arena_count, read_exchange, read_withdraw_budget, trader_address, Exchange, MarketOrder, Reader,
    DEPOSIT_FUNDS, EMBER_DEPOSIT, EMBER_WITHDRAW, PLACE_MARKET_ORDER, WITHDRAW_FUNDS,
};

pub use vanna_oracle::phoenix::{EMBER, EXCHANGE, PHOENIX};

pub const EMBER_ACCOUNT_COUNT: usize = 8;
const EMBER_MARGIN: u16 = 0;
const EMBER_USDC_VAULT: u16 = 4;
const EMBER_PHUSD_VAULT: u16 = 5;

pub const DEPOSIT_INDEXES_AT: usize = 8;
pub const WITHDRAW_INDEXES_AT: usize = 9;
pub const ORDER_INDEXES_AT: usize = 6;
const EXCHANGE_AT: usize = 2;
/// The margin signs every Phoenix call as the trader's authority.
const MARGIN: u16 = 3;
const TRADER: usize = 4;
const ASSET_MAP: usize = 5;
const DEPOSIT_PHUSD_VAULT: u16 = 4;
const WITHDRAW_PHUSD_VAULT: u16 = 7;
const TOKEN_PROGRAM: Pubkey = pubkey!("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
const ASSOCIATED_TOKEN_PROGRAM: Pubkey = pubkey!("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");

/// An Ember call: a swap between the margin's USDC and PHUSD vaults.
pub fn ember_permit(data: &[u8], accounts: &[Pubkey]) -> Result<CallPermit> {
    require!(accounts.len() == EMBER_ACCOUNT_COUNT, ValidatorError::WrongAccountCount);
    let (selector, mut reader) = split(data)?;
    let (spent, received, amount) = match selector {
        EMBER_DEPOSIT => {
            let amount = reader.u64()?;
            reader.finish()?;
            (EMBER_USDC_VAULT, EMBER_PHUSD_VAULT, amount)
        }
        EMBER_WITHDRAW => {
            let amount = reader.option(Reader::u64)?;
            reader.finish()?;
            require!(amount != Some(0), ValidatorError::ZeroAmount);
            (EMBER_PHUSD_VAULT, EMBER_USDC_VAULT, amount.unwrap_or(u64::MAX))
        }
        _ => return err!(ValidatorError::CallNotAllowed),
    };
    crate::permit(EMBER_MARGIN, spent, received, amount)
}

/// A Phoenix call the owner makes through `margin_execute`.
pub fn owner_permit(context: &CallContext, accounts: &[AccountInfo]) -> Result<CallPermit> {
    let review = open_review(context, accounts)?;
    let (selector, mut reader) = split(&context.data)?;
    match selector {
        DEPOSIT_FUNDS => {
            let amount = reader.u64()?;
            reader.finish()?;
            require!(amount > 0, ValidatorError::ZeroAmount);
            let call = review.call;
            let indexes = index_accounts(call, DEPOSIT_INDEXES_AT, &review.exchange)?;
            require!(call.len() == DEPOSIT_INDEXES_AT + indexes, ValidatorError::WrongAccountCount);
            expect(call, usize::from(DEPOSIT_PHUSD_VAULT), &phusd_vault(&context.margin, &review.exchange))?;
            expect(call, 5, &trader_address(&context.margin))?;
            expect(call, 6, &review.exchange.global_vault)?;
            expect(call, 7, &TOKEN_PROGRAM)?;
            Ok(CallPermit {
                margin_indexes: vec![MARGIN],
                tokens_in: vec![],
                tokens_out: vec![DEPOSIT_PHUSD_VAULT],
                max_spent: vec![amount],
            })
        }
        WITHDRAW_FUNDS => withdrawal(&review, &context.margin, &mut reader),
        PLACE_MARKET_ORDER => {
            order(&review, &context.margin, &mut reader)?;
            Ok(signs_only())
        }
        _ => err!(ValidatorError::CallNotAllowed),
    }
}

/// A Phoenix call a liquidation makes: a reduce-only order in an allowed market, or a withdrawal into the margin's own
/// PHUSD vault. Nothing that deposits or may open a position.
pub fn liquidation_permit(context: &CallContext, accounts: &[AccountInfo]) -> Result<CallPermit> {
    let review = open_review(context, accounts)?;
    let (selector, mut reader) = split(&context.data)?;
    match selector {
        WITHDRAW_FUNDS => withdrawal(&review, &context.margin, &mut reader),
        PLACE_MARKET_ORDER => {
            let order = order(&review, &context.margin, &mut reader)?;
            require!(order.is_reduce_only(), ValidatorError::CallNotAllowed);
            Ok(signs_only())
        }
        _ => err!(ValidatorError::CallNotAllowed),
    }
}

/// The call's accounts (in order, the keys `context` names, and nothing more), and Phoenix's exchange.
struct Review<'a, 'info> {
    call: &'a [AccountInfo<'info>],
    exchange: Exchange,
}

fn open_review<'a, 'info>(context: &CallContext, accounts: &'a [AccountInfo<'info>]) -> Result<Review<'a, 'info>> {
    require_keys_eq!(context.target_program, PHOENIX, ValidatorError::UnknownProgram);
    require!(accounts.len() == context.accounts.len(), ValidatorError::InvalidCallAccounts);
    require!(
        accounts.iter().zip(&context.accounts).all(|(account, key)| account.key == key),
        ValidatorError::InvalidCallAccounts
    );
    expect(accounts, 0, &PHOENIX)?;
    expect(accounts, EXCHANGE_AT, &EXCHANGE)?;
    let exchange = read_exchange(&accounts[EXCHANGE_AT])?;
    Ok(Review { call: accounts, exchange })
}

/// A withdrawal to the margin's PHUSD vault, paid now: nothing waits in Phoenix's queue and the amount is within what
/// its budget pays, since a queued withdrawal takes the trader out of the margin's control.
fn withdrawal(review: &Review, margin: &Pubkey, reader: &mut Reader) -> Result<CallPermit> {
    let amount = reader.u64()?;
    reader.finish()?;
    require!(amount > 0, ValidatorError::ZeroAmount);
    let call = review.call;
    let exchange = &review.exchange;
    let indexes = index_accounts(call, WITHDRAW_INDEXES_AT, exchange)?;
    require!(call.len() == WITHDRAW_INDEXES_AT + indexes + 1, ValidatorError::WrongAccountCount);
    expect(call, TRADER, &trader_address(margin))?;
    expect(call, ASSET_MAP, &exchange.perp_asset_map)?;
    expect(call, 6, &exchange.global_vault)?;
    expect(call, usize::from(WITHDRAW_PHUSD_VAULT), &phusd_vault(margin, exchange))?;
    expect(call, 8, &TOKEN_PROGRAM)?;
    let queue = &call[call.len() - 1];
    expect(call, call.len() - 1, &exchange.withdraw_queue)?;
    let budget = read_withdraw_budget(queue)?;
    require!(
        budget.total_queued == 0 && amount <= budget.available(Clock::get()?.slot),
        ValidatorError::WithdrawWouldQueue
    );
    Ok(CallPermit {
        margin_indexes: vec![MARGIN],
        tokens_in: vec![WITHDRAW_PHUSD_VAULT],
        tokens_out: vec![],
        max_spent: vec![],
    })
}

/// An order on the margin's own trader, in a market `MARKETS` lists: immediate-or-cancel (the codec refuses anything
/// else), some lots, a limit price and no quote budget.
fn order(review: &Review, margin: &Pubkey, reader: &mut Reader) -> Result<MarketOrder> {
    let order = MarketOrder::read(reader)?;
    reader.finish()?;
    require!(order.num_base_lots > 0, ValidatorError::ZeroAmount);
    require!(order.price_in_ticks.is_some() && order.num_quote_lots.is_none(), ValidatorError::CallNotAllowed);
    let call = review.call;
    let indexes = index_accounts(call, ORDER_INDEXES_AT, &review.exchange)?;
    require!(call.len() == ORDER_INDEXES_AT + indexes + 2, ValidatorError::WrongAccountCount);
    expect(call, TRADER, &trader_address(margin))?;
    expect(call, ASSET_MAP, &review.exchange.perp_asset_map)?;
    let orderbook = call[ORDER_INDEXES_AT + indexes].key;
    require!(allowed_orderbook(&call[ASSET_MAP], orderbook)?.is_some(), ValidatorError::MarketNotAllowed);
    Ok(order)
}

/// A call that moves no token of the margin's: it only signs.
fn signs_only() -> CallPermit {
    CallPermit { margin_indexes: vec![MARGIN], tokens_in: vec![], tokens_out: vec![], max_spent: vec![] }
}

fn split(data: &[u8]) -> Result<([u8; 8], Reader<'_>)> {
    let selector = selector(data).ok_or(ValidatorError::CallNotAllowed)?;
    Ok((selector, Reader::new(&data[8..])))
}

/// The margin's PHUSD vault: its associated token account for Phoenix's collateral.
fn phusd_vault(margin: &Pubkey, exchange: &Exchange) -> Pubkey {
    let seeds = [margin.as_ref(), TOKEN_PROGRAM.as_ref(), exchange.canonical_mint.as_ref()];
    Pubkey::find_program_address(&seeds, &ASSOCIATED_TOKEN_PROGRAM).0
}

/// How many accounts the trader index and active buffer arenas take, from `at`.
fn index_accounts(call: &[AccountInfo], at: usize, exchange: &Exchange) -> Result<usize> {
    let traders = arena(call, at, &exchange.trader_index)?;
    let buffers = arena(call, at + traders, &exchange.active_buffer)?;
    Ok(traders + buffers)
}

fn arena(call: &[AccountInfo], at: usize, header: &Pubkey) -> Result<usize> {
    expect(call, at, header)?;
    arena_count(&call[at])
}

fn expect(call: &[AccountInfo], index: usize, key: &Pubkey) -> Result<()> {
    let account = call.get(index).ok_or(ValidatorError::InvalidCallAccounts)?;
    require_keys_eq!(*account.key, *key, ValidatorError::InvalidCallAccounts);
    Ok(())
}
