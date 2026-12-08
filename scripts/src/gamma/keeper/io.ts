/**
 * How the keeper talks to the chain: reads, simulations (Hawkeye's views and a dry run of every transaction before
 * it is sent) and sends. `RpcChain` is a Solana RPC node; the keeper's test runs the same keeper on LiteSVM.
 */
import {
  AccountInfo,
  AddressLookupTableAccount,
  AddressLookupTableProgram,
  ComputeBudgetProgram,
  Connection,
  GetProgramAccountsFilter,
  Keypair,
  PublicKey,
  TransactionInstruction,
  TransactionMessage,
  VersionedTransaction,
} from "@solana/web3.js";
import { chainTime } from "../../lib/chain";

export interface Simulation {
  ok: boolean;
  error?: string;
  logs: string[];
  /** The last instruction's return data, if any. */
  returnData?: Buffer;
}

export interface ChainIO {
  conn: Connection;
  /** The chain's unix time. */
  now(): Promise<number>;
  programAccounts(program: PublicKey, filters: GetProgramAccountsFilter[]): Promise<{ pubkey: PublicKey; account: AccountInfo<Buffer> }[]>;
  simulate(ixs: TransactionInstruction[], signer: Keypair): Promise<Simulation>;
  send(ixs: TransactionInstruction[], signer: Keypair): Promise<string>;
}

const PACKET_DATA_SIZE = 1232;

/** The compute every keeper transaction asks for: a vault valuation reads Phoenix's views and every option series. */
export function budget(priorityMicroLamports = 0): TransactionInstruction[] {
  const ixs = [ComputeBudgetProgram.setComputeUnitLimit({ units: 1_400_000 })];
  if (priorityMicroLamports > 0) ixs.push(ComputeBudgetProgram.setComputeUnitPrice({ microLamports: priorityMicroLamports }));
  return ixs;
}

/** A transaction that needs the keeper's lookup table made or grown, on a chain the keeper may not send to. */
export class TableNeeded extends Error {}

/**
 * A Solana RPC node. Vault instructions name Phoenix's and the venue's accounts, more than a legacy transaction
 * holds, so the keeper keeps one address lookup table of its own, created on the first transaction that needs it and
 * extended with any account a later one adds. With `sends` false (`plan`) nothing is sent, the table's neither: a
 * transaction it does not cover is not simulated.
 */
export class RpcChain implements ChainIO {
  private table?: AddressLookupTableAccount;

  constructor(
    readonly conn: Connection,
    private readonly priorityMicroLamports = 0,
    private tableAddress?: PublicKey,
    private readonly sends = true,
  ) {}

  now(): Promise<number> {
    return chainTime(this.conn);
  }

  async programAccounts(program: PublicKey, filters: GetProgramAccountsFilter[]) {
    const accounts = await this.conn.getProgramAccounts(program, { filters, commitment: "confirmed" });
    return accounts.map(({ pubkey, account }) => ({ pubkey, account }));
  }

  private async tx(ixs: TransactionInstruction[], signer: Keypair, tables: AddressLookupTableAccount[]): Promise<VersionedTransaction> {
    const message = new TransactionMessage({
      payerKey: signer.publicKey,
      recentBlockhash: (await this.conn.getLatestBlockhash("confirmed")).blockhash,
      instructions: [...budget(this.priorityMicroLamports), ...ixs],
    }).compileToV0Message(tables);
    const tx = new VersionedTransaction(message);
    tx.sign([signer]);
    return tx;
  }

  private async fits(tx: VersionedTransaction | null): Promise<boolean> {
    try {
      return tx !== null && tx.serialize().length <= PACKET_DATA_SIZE;
    } catch {
      return false;
    }
  }

  private async confirm(tx: VersionedTransaction): Promise<string> {
    const signature = await this.conn.sendTransaction(tx, { skipPreflight: true });
    const result = await this.conn.confirmTransaction(signature, "confirmed");
    if (result.value.err) throw new Error(`transaction ${signature} failed: ${JSON.stringify(result.value.err)}`);
    return signature;
  }

  /** The keeper's lookup table, holding every account `ixs` name. */
  private async tableFor(ixs: TransactionInstruction[], signer: Keypair): Promise<AddressLookupTableAccount[]> {
    if (!this.table && this.tableAddress) this.table = (await this.conn.getAddressLookupTable(this.tableAddress)).value ?? undefined;
    const keys: PublicKey[] = [];
    for (const ix of ixs) {
      for (const key of [ix.programId, ...ix.keys.filter((m) => !m.isSigner).map((m) => m.pubkey)]) {
        if (!keys.some((k) => k.equals(key)) && !this.table?.state.addresses.some((a) => a.equals(key))) keys.push(key);
      }
    }
    if (keys.length === 0 && this.table) return [this.table];
    if (!this.sends) {
      throw new TableNeeded(
        this.table
          ? `the keeper's lookup table ${this.tableAddress!.toBase58()} lacks ${keys.length} of its accounts: \`once\` adds them`
          : "too large without the keeper's lookup table: pass --lookup-table, or `once` creates it",
      );
    }
    if (!this.table) {
      const [create, address] = AddressLookupTableProgram.createLookupTable({
        authority: signer.publicKey,
        payer: signer.publicKey,
        recentSlot: (await this.conn.getSlot("confirmed")) - 1,
      });
      await this.confirm(await this.tx([create], signer, []));
      this.tableAddress = address;
      console.log(`keeper lookup table ${address.toBase58()} (pass --lookup-table to reuse it)`);
    }
    for (let i = 0; i < keys.length; i += 25) {
      const extend = AddressLookupTableProgram.extendLookupTable({ lookupTable: this.tableAddress!, authority: signer.publicKey, payer: signer.publicKey, addresses: keys.slice(i, i + 25) });
      await this.confirm(await this.tx([extend], signer, []));
    }
    // A table's new addresses are usable from the next slot.
    const extendedAt = await this.conn.getSlot("confirmed");
    while ((await this.conn.getSlot("confirmed")) <= extendedAt) await new Promise((r) => setTimeout(r, 400));
    this.table = (await this.conn.getAddressLookupTable(this.tableAddress!)).value ?? undefined;
    if (!this.table) throw new Error("the keeper's lookup table is missing");
    return [this.table];
  }

  /** A transaction that fits a packet: through the keeper's lookup table when it would not on its own. */
  private async build(ixs: TransactionInstruction[], signer: Keypair): Promise<VersionedTransaction> {
    const plain = await this.tx(ixs, signer, this.table ? [this.table] : []).catch(() => null);
    if (await this.fits(plain)) return plain!;
    return this.tx(ixs, signer, await this.tableFor(ixs, signer));
  }

  async simulate(ixs: TransactionInstruction[], signer: Keypair): Promise<Simulation> {
    let tx: VersionedTransaction;
    try {
      tx = await this.build(ixs, signer);
    } catch (error) {
      if (error instanceof TableNeeded) return { ok: false, error: `not simulated: ${error.message}`, logs: [] };
      throw error;
    }
    const { value } = await this.conn.simulateTransaction(tx, { sigVerify: false, replaceRecentBlockhash: true, commitment: "confirmed" });
    const data = value.returnData?.data?.[0];
    return {
      ok: value.err === null,
      error: value.err === null ? undefined : JSON.stringify(value.err),
      logs: value.logs ?? [],
      returnData: data ? Buffer.from(data, "base64") : undefined,
    };
  }

  async send(ixs: TransactionInstruction[], signer: Keypair): Promise<string> {
    if (!this.sends) throw new Error("this keeper only plans: it sends nothing");
    return this.confirm(await this.build(ixs, signer));
  }
}

/** The program's error in a failed simulation's logs (`Error Code: TooManyCalls`), or the raw error. */
export function programError(sim: Simulation): string {
  for (const line of sim.logs) {
    const code = /Error Code: (\w+)/.exec(line);
    if (code) return code[1];
  }
  return sim.error ?? "failed";
}
