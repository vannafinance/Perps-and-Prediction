//! Token moves and reads: SPL Token transfers, mints and burns, associated accounts, wrapped SOL, and the mint and
//! account fields the vault checks. Every token the vault holds (USDC, Phoenix's token, ETH, BTC) is an SPL Token.
//! Nothing here depends on the venue a vault trades on.
use crate::state::VaultError;
use anchor_lang::prelude::*;
use anchor_spl::associated_token;
use anchor_spl::token::{self, Burn, MintTo, Transfer};

/// A token transfer: USDC, or the vault's asset.
pub fn transfer<'info>(
    from: &AccountInfo<'info>,
    to: &AccountInfo<'info>,
    authority: &AccountInfo<'info>,
    amount: u64,
    seeds: &[&[&[u8]]],
) -> Result<()> {
    if amount == 0 || from.key == to.key {
        return Ok(());
    }
    let accounts = Transfer { from: from.clone(), to: to.clone(), authority: authority.clone() };
    token::transfer(CpiContext::new_with_signer(token::ID, accounts, seeds), amount)
}

pub fn mint_to<'info>(
    mint: &AccountInfo<'info>,
    to: &AccountInfo<'info>,
    authority: &AccountInfo<'info>,
    amount: u64,
    seeds: &[&[&[u8]]],
) -> Result<()> {
    if amount == 0 {
        return Ok(());
    }
    let accounts = MintTo { mint: mint.clone(), to: to.clone(), authority: authority.clone() };
    token::mint_to(CpiContext::new_with_signer(token::ID, accounts, seeds), amount)
}

pub fn burn<'info>(
    mint: &AccountInfo<'info>,
    from: &AccountInfo<'info>,
    authority: &AccountInfo<'info>,
    amount: u64,
    seeds: &[&[&[u8]]],
) -> Result<()> {
    if amount == 0 {
        return Ok(());
    }
    let accounts = Burn { mint: mint.clone(), from: from.clone(), authority: authority.clone() };
    token::burn(CpiContext::new_with_signer(token::ID, accounts, seeds), amount)
}

pub fn create_ata_idempotent<'info>(
    payer: &AccountInfo<'info>,
    ata: &AccountInfo<'info>,
    authority: &AccountInfo<'info>,
    mint: &AccountInfo<'info>,
    system_program: &AccountInfo<'info>,
    token_program: &AccountInfo<'info>,
    seeds: &[&[&[u8]]],
) -> Result<()> {
    let accounts = associated_token::Create {
        payer: payer.clone(),
        associated_token: ata.clone(),
        authority: authority.clone(),
        mint: mint.clone(),
        system_program: system_program.clone(),
        token_program: token_program.clone(),
    };
    associated_token::create_idempotent(CpiContext::new_with_signer(associated_token::ID, accounts, seeds))
}

/// Reads a field of an SPL token account given as a raw account.
fn token_field<T>(info: &AccountInfo, read: impl FnOnce(&[u8]) -> T) -> Result<T> {
    require_keys_eq!(*info.owner, token::ID, VaultError::InvalidTokenAccount);
    let data = info.try_borrow_data()?;
    require!(data.len() >= 109, VaultError::InvalidTokenAccount);
    Ok(read(&data))
}

/// Balance of an SPL token account given as a raw account.
pub fn token_amount(info: &AccountInfo) -> Result<u64> {
    token_field(info, |data| u64::from_le_bytes(data[64..72].try_into().unwrap()))
}

/// The decimals of an asset mint the vault can hold: an initialized SPL Token mint. Token-2022 mints are refused:
/// their extensions (transfer fees, hooks, interest, scaled amounts) would break the vault's accounting, which assumes
/// a transfer moves exactly what it says and one token is one unit of the market.
pub fn asset_mint_decimals(mint: &AccountInfo) -> Result<u8> {
    require_keys_eq!(*mint.owner, token::ID, VaultError::InvalidMint);
    let data = mint.try_borrow_data()?;
    require!(data.len() >= 82 && data[45] == 1, VaultError::InvalidMint);
    Ok(data[44])
}

/// Closes a token account (unwrapping wrapped SOL), paying its lamports to `destination`.
pub fn close_account<'info>(
    account: &AccountInfo<'info>,
    destination: &AccountInfo<'info>,
    authority: &AccountInfo<'info>,
    seeds: &[&[&[u8]]],
) -> Result<()> {
    let accounts = token::CloseAccount {
        account: account.clone(),
        destination: destination.clone(),
        authority: authority.clone(),
    };
    token::close_account(CpiContext::new_with_signer(token::ID, accounts, seeds))
}

/// Counts the lamports sent to a wrapped-SOL account as its token balance.
pub fn sync_native<'info>(account: &AccountInfo<'info>) -> Result<()> {
    let accounts = token::SyncNative { account: account.clone() };
    token::sync_native(CpiContext::new(token::ID, accounts))
}

/// Moves lamports out of a system account, signed by `seeds` when it is a PDA.
pub fn system_transfer<'info>(
    from: &AccountInfo<'info>,
    to: &AccountInfo<'info>,
    lamports: u64,
    seeds: &[&[&[u8]]],
) -> Result<()> {
    if lamports == 0 {
        return Ok(());
    }
    let accounts = anchor_lang::system_program::Transfer { from: from.clone(), to: to.clone() };
    anchor_lang::system_program::transfer(
        CpiContext::new_with_signer(anchor_lang::system_program::ID, accounts, seeds),
        lamports,
    )
}

/// A token account the route left owned by `owner`, with no delegate and no close authority.
pub fn require_plain_token_account(info: &AccountInfo, owner: &Pubkey) -> Result<()> {
    let data = info.try_borrow_data()?;
    require!(data.len() >= 165, VaultError::InvalidTokenAccount);
    // `owner` (offset 32), and the COption tags of `delegate` (72) and `close_authority` (129).
    require!(
        data[32..64] == owner.to_bytes() && data[72..76] == [0; 4] && data[129..133] == [0; 4],
        VaultError::SwapMovedVaultFunds
    );
    Ok(())
}

/// The mint authority of the share mint (a classic SPL mint).
pub fn share_mint_authority(mint: &AccountInfo) -> Result<Option<Pubkey>> {
    let data = mint.try_borrow_data()?;
    require!(data.len() >= 36, VaultError::InvalidMint);
    Ok((data[0..4] == [1, 0, 0, 0]).then(|| Pubkey::new_from_array(data[4..36].try_into().unwrap())))
}
