//! Token handling. Token-2022 mints can carry extensions (transfer fees, freezes, permanent delegates, hooks), so a
//! mint is screened before it is listed, and amounts that pay a transfer fee are grossed up or measured.
use crate::errors::VannaError;
use anchor_lang::prelude::*;
use anchor_spl::associated_token::get_associated_token_address_with_program_id;
use anchor_spl::token_interface::{transfer_checked, Mint, TokenAccount, TokenInterface, TransferChecked};

/// What to send so that `net_amount` arrives after a Token-2022 transfer fee (a repay or a liquidation must deliver the
/// whole debt). The amount itself for a classic token or a mint with no fee.
pub fn gross_up_for_transfer_fee(mint_ai: &AccountInfo, token_program: &Pubkey, net_amount: u64) -> Result<u64> {
    with_transfer_fee(mint_ai, token_program, net_amount, true)
}

/// What arrives when `gross_amount` is sent: a borrow counts only what reaches the margin.
pub fn net_of_transfer_fee(mint_ai: &AccountInfo, token_program: &Pubkey, gross_amount: u64) -> Result<u64> {
    with_transfer_fee(mint_ai, token_program, gross_amount, false)
}

fn with_transfer_fee(mint_ai: &AccountInfo, token_program: &Pubkey, amount: u64, gross_up: bool) -> Result<u64> {
    use anchor_spl::token_2022::spl_token_2022::{
        self,
        extension::{transfer_fee::TransferFeeConfig, BaseStateWithExtensions, StateWithExtensions},
    };
    if *token_program != anchor_spl::token_2022::ID {
        return Ok(amount);
    }
    let data = mint_ai.try_borrow_data()?;
    let mint_state =
        StateWithExtensions::<spl_token_2022::state::Mint>::unpack(&data).map_err(|_| VannaError::InvalidMint)?;
    let Ok(fee_config) = mint_state.get_extension::<TransferFeeConfig>() else {
        return Ok(amount);
    };
    let epoch = Clock::get()?.epoch;
    match gross_up {
        true => {
            let fee = fee_config.calculate_inverse_epoch_fee(epoch, amount).ok_or(VannaError::MathOverflow)?;
            amount.checked_add(fee).ok_or_else(|| VannaError::MathOverflow.into())
        }
        false => {
            let fee = fee_config.calculate_epoch_fee(epoch, amount).ok_or(VannaError::MathOverflow)?;
            amount.checked_sub(fee).ok_or_else(|| VannaError::MathUnderflow.into())
        }
    }
}

/// Refuses a mint whose extensions could take or lock what the protocol holds (as Kamino's reserve init does): a
/// transfer hook program, a frozen default account state, or any extension not listed here. An issuer control (a
/// freeze authority, a permanent delegate, a fee or pause authority, ...) needs `accept_issuer_controls`, set per
/// asset by the admin. Run at registration and again when a token comes back on the allow-list.
pub fn screen_mint(mint_ai: &AccountInfo, token_program: &Pubkey, accept_issuer_controls: bool) -> Result<()> {
    use anchor_spl::token_2022::spl_token_2022::{
        self,
        extension::{
            default_account_state::DefaultAccountState, interest_bearing_mint::InterestBearingConfig,
            mint_close_authority::MintCloseAuthority, pausable::PausableConfig, permanent_delegate::PermanentDelegate,
            scaled_ui_amount::ScaledUiAmountConfig, transfer_fee::TransferFeeConfig, transfer_hook::TransferHook,
            BaseStateWithExtensions, ExtensionType, StateWithExtensions,
        },
        state::AccountState,
    };
    let data = mint_ai.try_borrow_data()?;
    let mint =
        StateWithExtensions::<spl_token_2022::state::Mint>::unpack(&data).map_err(|_| VannaError::InvalidMint)?;
    let extensions = match *token_program == anchor_spl::token_2022::ID {
        true => mint.get_extension_types().map_err(|_| VannaError::InvalidMint)?,
        false => Vec::new(),
    };
    let mut issuer_controls = mint.base.freeze_authority.is_some();
    for extension in extensions {
        issuer_controls |= match extension {
            ExtensionType::MetadataPointer
            | ExtensionType::TokenMetadata
            | ExtensionType::GroupPointer
            | ExtensionType::TokenGroup
            | ExtensionType::GroupMemberPointer
            | ExtensionType::TokenGroupMember
            | ExtensionType::ConfidentialTransferMint
            | ExtensionType::ConfidentialTransferFeeConfig
            | ExtensionType::ConfidentialMintBurn => false,
            ExtensionType::TransferFeeConfig => {
                is_set(mint.get_extension::<TransferFeeConfig>().map(|e| e.transfer_fee_config_authority))?
            }
            ExtensionType::InterestBearingConfig => {
                is_set(mint.get_extension::<InterestBearingConfig>().map(|e| e.rate_authority))?
            }
            ExtensionType::ScaledUiAmount => is_set(mint.get_extension::<ScaledUiAmountConfig>().map(|e| e.authority))?,
            ExtensionType::MintCloseAuthority => {
                is_set(mint.get_extension::<MintCloseAuthority>().map(|e| e.close_authority))?
            }
            ExtensionType::PermanentDelegate => is_set(mint.get_extension::<PermanentDelegate>().map(|e| e.delegate))?,
            ExtensionType::Pausable => is_set(mint.get_extension::<PausableConfig>().map(|e| e.authority))?,
            ExtensionType::TransferHook => {
                let hook = mint.get_extension::<TransferHook>().map_err(|_| VannaError::InvalidMint)?;
                require!(Option::<Pubkey>::from(hook.program_id).is_none(), VannaError::UnsupportedTokenExtension);
                Option::<Pubkey>::from(hook.authority).is_some()
            }
            ExtensionType::DefaultAccountState => {
                let default = mint.get_extension::<DefaultAccountState>().map_err(|_| VannaError::InvalidMint)?;
                require!(default.state != AccountState::Frozen as u8, VannaError::UnsupportedTokenExtension);
                false
            }
            _ => return err!(VannaError::UnsupportedTokenExtension),
        };
    }
    require!(!issuer_controls || accept_issuer_controls, VannaError::IssuerControlsNotAccepted);
    Ok(())
}

fn is_set<A: Into<Option<Pubkey>>>(authority: std::result::Result<A, ProgramError>) -> Result<bool> {
    Ok(authority.map_err(|_| VannaError::InvalidMint)?.into().is_some())
}

/// Requires `actual` to be `owner`'s associated token account for `mint`: the one vault per token that a valuation
/// and a close-out read. For vaults passed as remaining accounts; instruction accounts use `associated_token::`.
pub fn verify_associated_token_account(
    actual: &Pubkey,
    owner: &Pubkey,
    mint: &Pubkey,
    token_program: &Pubkey,
) -> Result<()> {
    let expected = get_associated_token_address_with_program_id(owner, mint, token_program);
    require_keys_eq!(*actual, expected, VannaError::InvalidVault);
    Ok(())
}

/// The token a transfer moves: its token program, its mint and the mint's decimals.
#[derive(Clone, Copy)]
pub struct TransferToken<'a, 'info> {
    pub program: &'a AccountInfo<'info>,
    pub mint: &'a AccountInfo<'info>,
    pub decimals: u8,
}

/// The one token transfer every instruction makes: a `transfer_checked` of `amount`, never zero, signed by
/// `authority`, with `signer_seeds` when a PDA signs.
pub fn transfer_accounts<'info>(
    token: TransferToken<'_, 'info>,
    from: &AccountInfo<'info>,
    to: &AccountInfo<'info>,
    authority: &AccountInfo<'info>,
    signer_seeds: &[&[&[u8]]],
    amount: u64,
) -> Result<()> {
    require!(amount > 0, VannaError::ZeroAmount);
    let accounts =
        TransferChecked { from: from.clone(), mint: token.mint.clone(), to: to.clone(), authority: authority.clone() };
    transfer_checked(CpiContext::new_with_signer(token.program.key(), accounts, signer_seeds), amount, token.decimals)
}

/// `transfer_accounts` between two typed token accounts.
pub fn transfer<'info>(
    token_program: &Interface<'info, TokenInterface>,
    mint: &InterfaceAccount<'info, Mint>,
    from: &InterfaceAccount<'info, TokenAccount>,
    to: &InterfaceAccount<'info, TokenAccount>,
    authority: &AccountInfo<'info>,
    signer_seeds: &[&[&[u8]]],
    amount: u64,
) -> Result<()> {
    let (program, mint_info) = (token_program.to_account_info(), mint.to_account_info());
    let token = TransferToken { program: &program, mint: &mint_info, decimals: mint.decimals };
    transfer_accounts(token, &from.to_account_info(), &to.to_account_info(), authority, signer_seeds, amount)
}

/// `transfer`, returning what `to` received: less than `amount` when a Token-2022 transfer fee applies, so the books
/// count only what arrived.
pub fn transfer_measured<'info>(
    token_program: &Interface<'info, TokenInterface>,
    mint: &InterfaceAccount<'info, Mint>,
    from: &InterfaceAccount<'info, TokenAccount>,
    to: &mut InterfaceAccount<'info, TokenAccount>,
    authority: &AccountInfo<'info>,
    signer_seeds: &[&[&[u8]]],
    amount: u64,
) -> Result<u64> {
    let before = to.amount;
    transfer(token_program, mint, from, to, authority, signer_seeds, amount)?;
    to.reload()?;
    to.amount.checked_sub(before).ok_or_else(|| VannaError::MathUnderflow.into())
}
