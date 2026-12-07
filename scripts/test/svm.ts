/**
 * A mainnet stand-in for the deploy test, as a Solidity script's `setUp()` forks mainnet: LiteSVM with the three
 * Vanna programs, the mainnet accounts the network config reads (from `tests/fixtures`), and a `Connection` the deploy
 * code talks to unchanged.
 */
import {
  AccountInfo,
  AddressLookupTableAccount,
  Connection,
  Keypair,
  PublicKey,
  Transaction,
  VersionedTransaction,
} from "@solana/web3.js";
import { utils } from "@coral-xyz/anchor";
import { FailedTransactionMetadata, LiteSVM } from "litesvm";
import * as fs from "node:fs";
import * as path from "node:path";
import {
  CONF_OFFSET,
  EMA_CONF_OFFSET,
  EMA_PRICE_OFFSET,
  EXPONENT_OFFSET,
  PREV_PUBLISH_TIME_OFFSET,
  PRICE_FEED_ID_OFFSET,
  PRICE_OFFSET,
  PRICE_UPDATE_V2_DISCRIMINATOR,
  PRICE_UPDATE_V2_LEN,
  PUBLISH_TIME_OFFSET,
  PYTH_RECEIVER_PROGRAM_ID,
  pythFeedAccount,
  REPO_DIR,
} from "../src/lib/chain";
import { ORACLE, PROGRAM_ID, programDataPda, VALIDATOR } from "../src/lib/pda";

const FIXTURES = path.join(REPO_DIR, "tests", "fixtures");
const FIXTURE_DIRS = ["mainnet", "oracles", "new_assets", "perena", "deploy"];

/** The parts of `Connection` the deploy uses, answered by LiteSVM. */
class SvmConnection {
  readonly rpcEndpoint = "litesvm";
  readonly commitment = "confirmed";

  constructor(readonly svm: LiteSVM) {}

  async getAccountInfo(address: PublicKey): Promise<AccountInfo<Buffer> | null> {
    const account = this.svm.getAccount(address);
    if (!account) return null;
    return { lamports: Number(account.lamports), data: Buffer.from(account.data), owner: new PublicKey(account.owner), executable: account.executable, rentEpoch: 0 };
  }

  async getAccountInfoAndContext(address: PublicKey) {
    return { context: { slot: await this.getSlot() }, value: await this.getAccountInfo(address) };
  }

  async getMultipleAccountsInfo(addresses: PublicKey[]) {
    return Promise.all(addresses.map((a) => this.getAccountInfo(a)));
  }

  async getMultipleAccountsInfoAndContext(addresses: PublicKey[]) {
    return { context: { slot: await this.getSlot() }, value: await this.getMultipleAccountsInfo(addresses) };
  }

  async getLatestBlockhash() {
    return { blockhash: this.svm.latestBlockhash(), lastValidBlockHeight: Number.MAX_SAFE_INTEGER };
  }

  async getSlot(): Promise<number> {
    return Number(this.svm.getClock().slot);
  }

  async getMinimumBalanceForRentExemption(length: number): Promise<number> {
    return Number(this.svm.minimumBalanceForRentExemption(BigInt(length)));
  }

  async getAddressLookupTable(key: PublicKey) {
    const account = this.svm.getAccount(key);
    return { context: { slot: 0 }, value: account ? new AddressLookupTableAccount({ key, state: AddressLookupTableAccount.deserialize(account.data) }) : null };
  }

  async sendTransaction(tx: Transaction | VersionedTransaction): Promise<string> {
    const result = this.svm.sendTransaction(tx);
    if (result instanceof FailedTransactionMetadata) throw new Error(`${result.err().toString()}\n${result.meta().logs().join("\n")}`);
    this.svm.expireBlockhash();
    const signature = tx instanceof VersionedTransaction ? tx.signatures[0] : tx.signature!;
    return utils.bytes.bs58.encode(signature);
  }

  async sendRawTransaction(raw: Buffer | Uint8Array): Promise<string> {
    return this.sendTransaction(VersionedTransaction.deserialize(raw));
  }

  async confirmTransaction() {
    return { context: { slot: await this.getSlot() }, value: { err: null } };
  }
}

/** A fixture file: owner (32), lamports (u64), executable (u8), then the data. */
function loadFixtures(svm: LiteSVM): void {
  for (const dir of FIXTURE_DIRS) {
    for (const file of fs.readdirSync(path.join(FIXTURES, dir)).filter((f) => f.endsWith(".acct"))) {
      const blob = fs.readFileSync(path.join(FIXTURES, dir, file));
      svm.setAccount(new PublicKey(file.replace(".acct", "")), {
        owner: new PublicKey(blob.subarray(0, 32)),
        lamports: Number(blob.readBigUInt64LE(32)),
        executable: blob[40] === 1,
        data: blob.subarray(41),
        rentEpoch: 0,
      });
    }
  }
}

export interface MainnetStandIn {
  svm: LiteSVM;
  conn: Connection;
  /** Funds a new keypair with SOL for fees and rent. */
  funded(): Keypair;
  /** Makes `admin` the core program's upgrade authority, as `initialize_protocol` requires. */
  setUpgradeAuthority(admin: PublicKey): void;
  /** Writes a fresh Pyth push account for each feed, as `pyth-pusher` keeps them on mainnet. */
  pushPrices(feeds: string[]): void;
  /** Deploys a stand-in at `program`, for a program the deploy only registers and never calls. */
  markExecutable(program: PublicKey): void;
}

/** On `svm`: LiteSVM 0.8 by default, or another runtime behind its interface (`litesvm-kit.ts`, for SBPF v3 programs). */
export function mainnetStandIn(svm: LiteSVM = new LiteSVM()): MainnetStandIn {
  for (const [name, id] of [["vanna_credit_layer", PROGRAM_ID], ["vanna_oracle", ORACLE], ["vanna_validator", VALIDATOR]] as const) {
    svm.addProgramFromFile(id, path.join(REPO_DIR, "target", "deploy", `${name}.so`));
  }
  loadFixtures(svm);
  const clock = svm.getClock();
  clock.unixTimestamp = BigInt(Math.floor(Date.now() / 1000));
  svm.setClock(clock);
  const now = () => svm.getClock().unixTimestamp;

  return {
    svm,
    conn: new SvmConnection(svm) as unknown as Connection,
    funded() {
      const keypair = Keypair.generate();
      svm.airdrop(keypair.publicKey, 1_000_000_000_000n);
      return keypair;
    },
    setUpgradeAuthority(admin) {
      const account = svm.getAccount(programDataPda());
      if (!account) throw new Error("the core program has no program data account");
      const data = Buffer.from(account.data);
      data[12] = 1;
      admin.toBuffer().copy(data, 13);
      svm.setAccount(programDataPda(), { ...account, data });
    },
    pushPrices(feeds) {
      for (const feed of feeds) {
        const data = Buffer.alloc(PRICE_UPDATE_V2_LEN);
        PRICE_UPDATE_V2_DISCRIMINATOR.copy(data, 0);
        data[40] = 1; // VerificationLevel::Full
        Buffer.from(feed, "hex").copy(data, PRICE_FEED_ID_OFFSET);
        data.writeBigInt64LE(100_000_000n, PRICE_OFFSET);
        data.writeBigUInt64LE(10_000n, CONF_OFFSET);
        data.writeInt32LE(-8, EXPONENT_OFFSET);
        data.writeBigInt64LE(now(), PUBLISH_TIME_OFFSET);
        data.writeBigInt64LE(now() - 1n, PREV_PUBLISH_TIME_OFFSET);
        data.writeBigInt64LE(100_000_000n, EMA_PRICE_OFFSET);
        data.writeBigUInt64LE(10_000n, EMA_CONF_OFFSET);
        const lamports = Number(svm.minimumBalanceForRentExemption(BigInt(data.length)));
        svm.setAccount(pythFeedAccount(feed), { owner: PYTH_RECEIVER_PROGRAM_ID, lamports, executable: false, data, rentEpoch: 0 });
      }
    },
    markExecutable(program) {
      // Registration only checks that the program is deployed; it is never called here, so any program stands in.
      if (!svm.getAccount(program)?.executable) svm.addProgramFromFile(program, path.join(REPO_DIR, "target", "deploy", "vanna_validator.so"));
    },
  };
}
