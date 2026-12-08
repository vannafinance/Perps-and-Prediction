/**
 * How the keeper talks to the chain: reads, simulations (Hawkeye's views and a dry run of every transaction before
 * it is sent) and sends. `RpcChain` is a Solana RPC node; the keeper's test runs the same keeper on LiteSVM.
 */
import { utils } from "@coral-xyz/anchor";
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
import { chainTime } from "./programs";

export interface Simulation {
  ok: boolean;
  error?: string;
  logs: string[];
  /** The last instruction's return data, if any. */
  returnData?: Buffer;
}

/**
 * Where a program's accounts are found on a node that serves no `getProgramAccounts` (the hosted Surfpool fork, whose
 * upstream refuses it): the accounts are those of the candidates that exist, are the program's and pass the filters.
 */
export type AccountsFallback =
  /** These addresses (series the keeper derives from Derive's listings, say), asked for only when needed. */
  | { addresses: () => Promise<PublicKey[]> }
  /** Every account a transaction naming this one also names: its signature history, scanned once and then from the
   * newest signature seen (the requests of a vault, whose own instructions all name it). */
  | { history: PublicKey };

export interface ChainIO {
  conn: Connection;
  /** The chain's unix time. */
  now(): Promise<number>;
  programAccounts(program: PublicKey, filters: GetProgramAccountsFilter[], fallback?: AccountsFallback): Promise<{ pubkey: PublicKey; account: AccountInfo<Buffer> }[]>;
  simulate(ixs: TransactionInstruction[], signer: Keypair): Promise<Simulation>;
  send(ixs: TransactionInstruction[], signer: Keypair): Promise<string>;
}

const PACKET_DATA_SIZE = 1232;

/** Whether an account's data passes `getProgramAccounts` filters, as the node would apply them. */
export function passes(data: Buffer, filters: GetProgramAccountsFilter[]): boolean {
  return filters.every((filter) => {
    if ("dataSize" in filter) return data.length === filter.dataSize;
    const { offset, bytes } = filter.memcmp;
    const want = (filter.memcmp as { encoding?: string }).encoding === "base64" ? Buffer.from(bytes, "base64") : Buffer.from(utils.bytes.bs58.decode(bytes));
    return data.length >= offset + want.length && data.subarray(offset, offset + want.length).equals(want);
  });
}

/** A node's refusal to serve `getProgramAccounts` at all, as opposed to a failed call. */
const unserved = (error: unknown) => /\b403\b|not available|method not found|-32601|not supported|disabled/i.test((error as Error)?.message ?? "");

/** One history fallback's scan: how far it has read and what it has learned. */
interface HistoryScan {
  newest?: string;
  /** Every account the anchor's transactions name, but those known not to match. */
  candidates: Set<string>;
  /** Accounts that exist and do not match: an address keeps its kind, so they never will. */
  ignored: Set<string>;
}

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
  /** The node refused `getProgramAccounts`: every read since goes through its fallback. */
  private programAccountsUnserved = false;
  private readonly scans = new Map<string, HistoryScan>();

  constructor(
    readonly conn: Connection,
    private readonly priorityMicroLamports = 0,
    private tableAddress?: PublicKey,
    private readonly sends = true,
    /** Told the address of a table the keeper creates, to keep it for the next start. */
    private readonly onTable?: (address: PublicKey) => void,
  ) {}

  now(): Promise<number> {
    return chainTime(this.conn);
  }

  async programAccounts(program: PublicKey, filters: GetProgramAccountsFilter[], fallback?: AccountsFallback) {
    if (!this.programAccountsUnserved) {
      try {
        const accounts = await this.conn.getProgramAccounts(program, { filters, commitment: "confirmed" });
        return accounts.map(({ pubkey, account }) => ({ pubkey, account }));
      } catch (error) {
        if (!unserved(error)) throw error;
        this.programAccountsUnserved = true;
      }
    }
    if (!fallback) throw new Error(`the RPC node serves no getProgramAccounts, and nothing else names ${program.toBase58()}'s accounts`);
    if ("addresses" in fallback) return this.matching(program, filters, await fallback.addresses());
    const key = `${fallback.history.toBase58()}:${program.toBase58()}:${JSON.stringify(filters)}`;
    const scan = this.scans.get(key) ?? { candidates: new Set<string>(), ignored: new Set<string>() };
    this.scans.set(key, scan);
    await this.scanHistory(fallback.history, scan);
    const found = await this.matching(program, filters, [...scan.candidates].map((k) => new PublicKey(k)), scan.ignored);
    for (const k of scan.ignored) scan.candidates.delete(k);
    return found;
  }

  /** The candidates that exist, are `program`'s and pass `filters`; those that exist and do not are noted in `ignored`. */
  private async matching(program: PublicKey, filters: GetProgramAccountsFilter[], candidates: PublicKey[], ignored?: Set<string>) {
    const unique = [...new Map(candidates.map((k) => [k.toBase58(), k])).values()];
    const out: { pubkey: PublicKey; account: AccountInfo<Buffer> }[] = [];
    for (let i = 0; i < unique.length; i += 100) {
      const batch = unique.slice(i, i + 100);
      const infos = await this.conn.getMultipleAccountsInfo(batch, "confirmed");
      infos.forEach((account, j) => {
        if (!account) return;
        if (account.owner.equals(program) && passes(account.data, filters)) out.push({ pubkey: batch[j], account });
        else ignored?.add(batch[j].toBase58());
      });
    }
    return out;
  }

  /** Reads the anchor's signatures newer than the scan's last, and adds every account their transactions name. */
  private async scanHistory(anchor: PublicKey, scan: HistoryScan): Promise<void> {
    const signatures: string[] = [];
    let newest: string | undefined;
    for (let before: string | undefined; ; ) {
      const page = await this.conn.getSignaturesForAddress(anchor, { before, until: scan.newest, limit: 1_000 }, "confirmed");
      newest ??= page[0]?.signature;
      // A failed transaction created nothing.
      signatures.push(...page.filter((s) => s.err === null).map((s) => s.signature));
      if (page.length < 1_000) break;
      before = page[page.length - 1].signature;
    }
    let complete = true;
    // One request per transaction: Surfpool refuses JSON-RPC batches, which getTransactions sends.
    for (let i = 0; i < signatures.length; i += 8) {
      const txs = await Promise.all(signatures.slice(i, i + 8).map((s) => this.conn.getTransaction(s, { commitment: "confirmed", maxSupportedTransactionVersion: 0 })));
      for (const tx of txs) {
        if (!tx) {
          complete = false;
          continue;
        }
        const loaded = tx.meta?.loadedAddresses;
        for (const key of [...tx.transaction.message.staticAccountKeys, ...(loaded?.writable ?? []), ...(loaded?.readonly ?? [])]) {
          const k = key.toBase58();
          if (!scan.ignored.has(k)) scan.candidates.add(k);
        }
      }
    }
    if (complete && newest) scan.newest = newest;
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
          : "too large without the keeper's lookup table: set KEEPER_LOOKUP_TABLE, or `once` creates it",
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
      this.onTable?.(address);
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
