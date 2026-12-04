use solana_program::{
    account_info::AccountInfo,
    entrypoint,
    entrypoint::ProgramResult,
    instruction::{AccountMeta, Instruction},
    program::{invoke, invoke_signed, set_return_data},
    program_error::ProgramError,
    pubkey,
    pubkey::Pubkey,
};

entrypoint!(process);

pub const SELECTOR: u8 = 0xEE;
pub const SPEND: u8 = 0;
pub const SWAP: u8 = 1;
pub const OVERSPEND: u8 = 2;
pub const APPROVE: u8 = 3;
pub const SET_CLOSE_AUTHORITY: u8 = 4;
pub const SET_OWNER: u8 = 5;
pub const CLOSE_RECEIVED: u8 = 6;
pub const DRAIN_RECEIVED: u8 = 7;
pub const REENTER: u8 = 8;
pub const DEBIT_MARGIN_LAMPORTS: u8 = 9;
pub const WRITE_MARGIN_DATA: u8 = 10;
pub const SYSTEM_TRANSFER_FROM_MARGIN: u8 = 11;
pub const ASSIGN_MARGIN: u8 = 12;
pub const NOTHING: u8 = 13;
pub const BURN: u8 = 14;
pub const SPEND_THEN_RETURN: u8 = 15;

const VANNA: Pubkey = pubkey!("H37YVBG3eGtz89ofd7iDLc2PJgn12778392XeU2QJcGC");
const SYSTEM: Pubkey = pubkey!("11111111111111111111111111111111");
const POOL_SEED: &[u8] = b"pool";

fn token_call(accounts: &[AccountInfo], data: Vec<u8>, metas: Vec<AccountMeta>) -> ProgramResult {
    invoke(&Instruction { program_id: *accounts[4].key, accounts: metas, data }, accounts)
}

fn amount_data(tag: u8, amount: u64) -> Vec<u8> {
    let mut data = vec![tag];
    data.extend_from_slice(&amount.to_le_bytes());
    data
}

fn transfer(accounts: &[AccountInfo], from: usize, to: usize, amount: u64) -> ProgramResult {
    token_call(
        accounts,
        amount_data(3, amount),
        vec![
            AccountMeta::new(*accounts[from].key, false),
            AccountMeta::new(*accounts[to].key, false),
            AccountMeta::new_readonly(*accounts[0].key, true),
        ],
    )
}

fn set_authority(accounts: &[AccountInfo], kind: u8) -> ProgramResult {
    let mut data = vec![6, kind, 1];
    data.extend_from_slice(accounts[3].key.as_ref());
    token_call(
        accounts,
        data,
        vec![AccountMeta::new(*accounts[1].key, false), AccountMeta::new_readonly(*accounts[0].key, true)],
    )
}

fn pool_pays(program_id: &Pubkey, accounts: &[AccountInfo], amount: u64) -> ProgramResult {
    let (pool, bump) = Pubkey::find_program_address(&[POOL_SEED], program_id);
    let ix = Instruction {
        program_id: *accounts[4].key,
        accounts: vec![
            AccountMeta::new(*accounts[5].key, false),
            AccountMeta::new(*accounts[2].key, false),
            AccountMeta::new_readonly(pool, true),
        ],
        data: amount_data(3, amount),
    };
    invoke_signed(&ix, accounts, &[&[POOL_SEED, &[bump]]])
}

pub const GET_PRICE: [u8; 8] = [238, 38, 193, 106, 228, 32, 210, 33];
pub const REVIEW_CALL: [u8; 8] = [183, 124, 54, 159, 103, 200, 237, 25];

/// A `PriceResult`: value, borrow_value, checks.
fn price_answer(value: u128, borrow_value: u128, checks: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(33);
    out.extend_from_slice(&value.to_le_bytes());
    out.extend_from_slice(&borrow_value.to_le_bytes());
    out.push(checks);
    out
}

/// A `PriceQuery`: asset, amount, liability.
const QUERY_LEN: usize = 41;

fn answer_price(data: &[u8]) -> ProgramResult {
    let count = u32::from_le_bytes(data[8..12].try_into().unwrap()) as usize;
    let mut out = (count as u32).to_le_bytes().to_vec();
    let mut mode = 0u64;
    for at in 0..count {
        let query = &data[12 + at * QUERY_LEN..12 + (at + 1) * QUERY_LEN];
        let amount = u64::from_le_bytes(query[32..40].try_into().unwrap());
        mode = mode.max(amount % 1_000);
        let value = u128::from(amount) * 1_000;
        out.extend(price_answer(value, value, 7));
    }
    match mode {
        // No answers at all.
        1 => out = 0u32.to_le_bytes().to_vec(),
        // A borrow value above the value: not cautious for a holding.
        2 => {
            out = (count as u32).to_le_bytes().to_vec();
            for _ in 0..count {
                out.extend(price_answer(1_000, 2_000, 7));
            }
        }
        // One answer more than was asked.
        3 => {
            out = (count as u32 + 1).to_le_bytes().to_vec();
            for _ in 0..=count {
                out.extend(price_answer(1_000, 1_000, 7));
            }
        }
        4 => out = vec![1, 2, 3],
        5 => return Ok(()),
        _ => {}
    }
    set_return_data(&out);
    Ok(())
}

fn indexes(out: &mut Vec<u8>, list: &[u16]) {
    out.extend_from_slice(&(list.len() as u32).to_le_bytes());
    list.iter().for_each(|index| out.extend_from_slice(&index.to_le_bytes()));
}

/// Answers a `CallContext` (target program, then the call's data) with a `CallPermit` chosen by the call's tenth
/// byte: margin indexes, tokens in, tokens out, spend caps. Actions 100 and up are lies; every other call gets the
/// honest permit for this program's own calls: the margin signs at 0, pays at most the call's amount from the vault
/// at 1 and receives into the vault at 2.
fn answer_review(data: &[u8]) -> ProgramResult {
    let call_len = u32::from_le_bytes(data[40..44].try_into().unwrap()) as usize;
    let call = &data[44..44 + call_len];
    let action = call.get(9).copied().unwrap_or(0);
    let amount = [call.get(1..9).map_or(0, |bytes| u64::from_le_bytes(bytes.try_into().unwrap()))];
    if action == 103 {
        // A permit cut short.
        set_return_data(&[0, 0]);
        return Ok(());
    }
    let mut out = Vec::new();
    let (margin, tokens_in, tokens_out, max_spent): (&[u16], &[u16], &[u16], &[u64]) = match action {
        100 => (&[0], &[], &[], &[]),
        101 => (&[0], &[2], &[1], &[u64::MAX, u64::MAX]),
        102 => (&[0], &[2], &[1], &[]),
        104 => (&[0], &[3], &[1], &[u64::MAX]),
        105 => (&[1], &[2], &[1], &[u64::MAX]),
        106 => (&[0], &[2], &[2], &[u64::MAX]),
        107 => (&[0], &[2], &[1], &[u64::MAX]),
        _ => (&[0], &[2], &[1], &amount),
    };
    indexes(&mut out, margin);
    indexes(&mut out, tokens_in);
    indexes(&mut out, tokens_out);
    out.extend_from_slice(&(max_spent.len() as u32).to_le_bytes());
    max_spent.iter().for_each(|cap| out.extend_from_slice(&cap.to_le_bytes()));
    set_return_data(&out);
    Ok(())
}

pub fn process(program_id: &Pubkey, accounts: &[AccountInfo], data: &[u8]) -> ProgramResult {
    if data.len() >= 8 && data[..8] == GET_PRICE {
        return answer_price(data);
    }
    if data.len() >= 8 && data[..8] == REVIEW_CALL {
        return answer_review(data);
    }
    if data.len() != 10 || data[0] != SELECTOR || accounts.len() < 5 {
        return Err(ProgramError::InvalidInstructionData);
    }
    let amount = u64::from_le_bytes(data[1..9].try_into().unwrap());
    match data[9] {
        SPEND => transfer(accounts, 1, 3, amount),
        SWAP => {
            transfer(accounts, 1, 3, amount)?;
            pool_pays(program_id, accounts, amount)
        }
        OVERSPEND => transfer(accounts, 1, 3, amount + 1),
        APPROVE => {
            let mut payload = amount_data(4, amount);
            payload.truncate(9);
            token_call(
                accounts,
                payload,
                vec![
                    AccountMeta::new(*accounts[1].key, false),
                    AccountMeta::new_readonly(*accounts[3].key, false),
                    AccountMeta::new_readonly(*accounts[0].key, true),
                ],
            )
        }
        SET_CLOSE_AUTHORITY => set_authority(accounts, 3),
        SET_OWNER => set_authority(accounts, 2),
        CLOSE_RECEIVED => token_call(
            accounts,
            vec![9],
            vec![
                AccountMeta::new(*accounts[2].key, false),
                AccountMeta::new(*accounts[3].key, false),
                AccountMeta::new_readonly(*accounts[0].key, true),
            ],
        ),
        DRAIN_RECEIVED => transfer(accounts, 2, 3, amount),
        REENTER => invoke(
            &Instruction {
                program_id: VANNA,
                accounts: vec![AccountMeta::new_readonly(*accounts[0].key, true)],
                data: vec![0; 8],
            },
            accounts,
        ),
        DEBIT_MARGIN_LAMPORTS => {
            **accounts[0].try_borrow_mut_lamports()? -= 1;
            **accounts[3].try_borrow_mut_lamports()? += 1;
            Ok(())
        }
        WRITE_MARGIN_DATA => {
            accounts[0].try_borrow_mut_data()?[0] ^= 1;
            Ok(())
        }
        SYSTEM_TRANSFER_FROM_MARGIN => {
            let mut payload = vec![2, 0, 0, 0];
            payload.extend_from_slice(&amount.to_le_bytes());
            invoke(
                &Instruction {
                    program_id: SYSTEM,
                    accounts: vec![AccountMeta::new(*accounts[0].key, true), AccountMeta::new(*accounts[3].key, false)],
                    data: payload,
                },
                accounts,
            )
        }
        ASSIGN_MARGIN => {
            let mut payload = vec![1, 0, 0, 0];
            payload.extend_from_slice(program_id.as_ref());
            invoke(
                &Instruction { program_id: SYSTEM, accounts: vec![AccountMeta::new(*accounts[0].key, true)], data: payload },
                accounts,
            )
        }
        NOTHING | 100..=106 => Ok(()),
        107 => transfer(accounts, 1, 3, amount),
        BURN => token_call(
            accounts,
            amount_data(8, amount),
            vec![
                AccountMeta::new(*accounts[1].key, false),
                AccountMeta::new(*accounts[5].key, false),
                AccountMeta::new_readonly(*accounts[0].key, true),
            ],
        ),
        SPEND_THEN_RETURN => {
            transfer(accounts, 1, 3, amount * 2)?;
            pool_pays_to(program_id, accounts, 1, amount)
        }
        _ => Err(ProgramError::InvalidInstructionData),
    }
}

fn pool_pays_to(program_id: &Pubkey, accounts: &[AccountInfo], to: usize, amount: u64) -> ProgramResult {
    let (pool, bump) = Pubkey::find_program_address(&[POOL_SEED], program_id);
    let ix = Instruction {
        program_id: *accounts[4].key,
        accounts: vec![
            AccountMeta::new(*accounts[3].key, false),
            AccountMeta::new(*accounts[to].key, false),
            AccountMeta::new_readonly(pool, true),
        ],
        data: amount_data(3, amount),
    };
    invoke_signed(&ix, accounts, &[&[POOL_SEED, &[bump]]])
}
