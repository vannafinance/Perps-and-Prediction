/** The accounts an instruction passes the oracle (or the validator): its "agent segment" of remaining accounts. */
import { AccountMeta, PublicKey } from "@solana/web3.js";
import { ORACLE, priceBookPda } from "./pda";

/** Read-only metas for `accounts`, each once. */
export function oracleMetas(accounts: PublicKey[]): AccountMeta[] {
  const seen = new Set<string>();
  return accounts
    .filter((key) => !seen.has(key.toBase58()) && seen.add(key.toBase58()))
    .map((pubkey) => ({ pubkey, isWritable: false, isSigner: false }));
}

/** An agent program followed by the accounts it reads. */
export function agentSegment(program: PublicKey, accounts: PublicKey[]): AccountMeta[] {
  return [{ pubkey: program, isWritable: false, isSigner: false }, ...oracleMetas(accounts)];
}

/** The oracle, its price book, then every price account the positions need. */
export function oracleSegment(accounts: PublicKey[]): AccountMeta[] {
  return agentSegment(ORACLE, [priceBookPda(), ...accounts]);
}
