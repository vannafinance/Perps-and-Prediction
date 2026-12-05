//! The pool's assumptions about the programs it calls, checked against their real bytecode: World's deployed prediCt
//! and its three live markets.

use crate::base::*;
use outcome_yield_pool::state::CASH_MINT;
use solana_signer::Signer;

#[test]
fn live_split_and_merge_are_fee_free_at_par_on_every_market() {
    let mut env = Env::bare();
    for m in env.markets.clone() {
        let alice = env.user();
        let owner = alice.pubkey();
        let (vault_before, yes_supply_before) = (env.balance(&m.cash_vault), env.supply(&m.yes_mint));

        env.mint_outcome_tokens(&alice, &m, 25 * ONE);
        assert_eq!(env.balance(&ata(&owner, &m.yes_mint)), 25 * ONE, "{}", m.title);
        assert_eq!(env.balance(&ata(&owner, &m.no_mint)), 25 * ONE, "{}", m.title);
        assert_eq!(env.cash_of(&owner), 0, "{}", m.title);
        assert_eq!(env.balance(&m.cash_vault), vault_before + 25 * ONE, "{}", m.title);
        assert_eq!(env.supply(&m.yes_mint), yes_supply_before + 25 * ONE, "{}", m.title);

        let ix = Env::set_ix(
            false,
            &owner,
            &m,
            ata(&owner, &CASH_MINT),
            ata(&owner, &m.yes_mint),
            ata(&owner, &m.no_mint),
            10 * ONE,
        );
        env.send_as(&alice, &[ix]).unwrap();
        assert_eq!(env.cash_of(&owner), 10 * ONE, "{}", m.title);
        assert_eq!(env.balance(&m.cash_vault), vault_before + 15 * ONE, "{}", m.title);
    }
}
