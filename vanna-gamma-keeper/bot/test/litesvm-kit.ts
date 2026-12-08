/**
 * LiteSVM 1.x (`litesvm-kit`, typed for `@solana/kit`) behind the LiteSVM 0.8 interface `svm.ts` and the deploy code
 * use (web3.js keys, accounts and transactions). LiteSVM 0.8 cannot run SBPF v3 programs, which Phoenix's mainnet
 * programs are; the basis vault deploy test runs on this instead, the other tests stay on 0.8.
 */
import { Keypair, PublicKey, Transaction, VersionedTransaction } from "@solana/web3.js";
import { Clock, FailedTransactionMetadata, LiteSVM, SimulatedTransactionInfo, TransactionMetadata } from "litesvm-kit";

/** A web3.js account as LiteSVM 0.8 takes and returns it. */
interface Web3Account {
  owner: PublicKey;
  lamports: number | bigint;
  executable: boolean;
  data: Uint8Array;
  rentEpoch?: number;
}

/** A web3.js transaction as `@solana/kit`'s: the message bytes, and each signer's signature in signer order. */
function kitTransaction(tx: Transaction | VersionedTransaction): any {
  const v = tx instanceof VersionedTransaction ? tx : VersionedTransaction.deserialize(tx.serialize());
  const signers = v.message.staticAccountKeys.slice(0, v.message.header.numRequiredSignatures);
  const signatures: Record<string, Uint8Array> = {};
  signers.forEach((key, i) => (signatures[key.toBase58()] = v.signatures[i]));
  return Object.freeze({ messageBytes: v.message.serialize(), signatures: Object.freeze(signatures) });
}

export class KitLiteSVM {
  readonly inner = new LiteSVM();

  addProgramFromFile(program: PublicKey, file: string): void {
    this.inner.addProgramFromFile(program.toBase58() as any, file);
  }

  addProgram(program: PublicKey, bytes: Uint8Array): void {
    this.inner.addProgram(program.toBase58() as any, bytes);
  }

  getAccount(key: PublicKey): (Web3Account & { lamports: bigint }) | null {
    const account = this.inner.getAccount(key.toBase58() as any);
    if (!account.exists) return null;
    return { owner: new PublicKey(account.programAddress), lamports: account.lamports, executable: account.executable, data: account.data, rentEpoch: 0 };
  }

  setAccount(key: PublicKey, account: Web3Account): void {
    const data = Uint8Array.from(account.data);
    this.inner.setAccount({
      address: key.toBase58() as any,
      programAddress: account.owner.toBase58() as any,
      lamports: BigInt(account.lamports) as any,
      executable: account.executable,
      data,
      space: BigInt(data.length),
    });
  }

  airdrop(key: PublicKey, lamports: bigint) {
    return this.inner.airdrop(key.toBase58() as any, lamports as any);
  }

  minimumBalanceForRentExemption(length: bigint): bigint {
    return this.inner.minimumBalanceForRentExemption(length);
  }

  latestBlockhash(): string {
    return this.inner.latestBlockhash();
  }

  expireBlockhash(): void {
    this.inner.expireBlockhash();
  }

  getClock(): Clock {
    return this.inner.getClock();
  }

  setClock(clock: Clock): void {
    this.inner.setClock(clock);
  }

  warpToSlot(slot: bigint): void {
    this.inner.warpToSlot(slot);
  }

  /** Sends, and throws with the program logs when the transaction fails. */
  sendTransaction(tx: Transaction | VersionedTransaction): TransactionMetadata {
    const result = this.inner.sendTransaction(kitTransaction(tx));
    if (result instanceof FailedTransactionMetadata) throw new Error(`${result.err().toString()}\n${result.meta().logs().join("\n")}`);
    return result;
  }

  simulateTransaction(tx: Transaction | VersionedTransaction): FailedTransactionMetadata | SimulatedTransactionInfo {
    return this.inner.simulateTransaction(kitTransaction(tx));
  }

  /** A keypair with SOL for fees and rent. */
  funded(): Keypair {
    const keypair = Keypair.generate();
    this.airdrop(keypair.publicKey, 1_000_000_000_000n);
    return keypair;
  }
}
