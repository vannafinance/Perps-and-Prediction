/**
 * The keeper's end-to-end world, as a module: the harness of `keeper.test.ts` (copied, not moved: that file keeps its
 * own), and what the scenario tests add to it.
 *
 * The chain (`fixtures/gamma-keeper-chain.json.gz`) is the ETH gamma vault a week into its life: Phoenix, Ember and
 * Hawkeye with a maker quoting ETH, Vanna's options venue, the vault program and Vanna's core; Alice and Bob in the
 * vault, last week's calls settled out of the money and waiting for `settle_position`, a quarter of Bob's shares
 * queued, this week's ETH calls ($3,600 to $4,500, seven days) listed. The world takes over the vault program's admin
 * and keeper and the venue's admin and operator with keys of its own.
 *
 * Added to the harness:
 * - holders: a new LP funded with USDC (its token account written into the chain), deposits, instant withdrawals, the
 *   withdrawal queue (request, cancel, claim by anyone), the price-free exit, a holder's shares and USDC;
 * - the operator lists more series (another expiry, other strikes) and the Derive stand-in serves them too;
 * - time to a chosen moment (hours before an expiry, the venue's cutoff, just after expiry);
 * - prices move everywhere at once: Pyth (the venue's spot), Derive, and Phoenix (its oracle's mark and spot, the
 *   market's spline and its maker's quotes, through the Phoenix fixture's own deterministic keys), so the vault's long
 *   perp gains and loses as the market does;
 * - the vault admin's real instructions (`update_gamma_vault`, `set_config`'s pause, `set_gamma_deposits_open`), and the
 *   venue admin's `set_limits` (its pauses);
 * - Derive with a term structure: an implied volatility per expiry (`TermStandIn`);
 * - any keeper action sent by hand with the keeper's key (the chain's caps checked, not the strategy's).
 */
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import * as fs from "node:fs";
import * as path from "node:path";
import * as zlib from "node:zlib";
import * as anchor from "@coral-xyz/anchor";
import { ACCOUNT_SIZE, AccountLayout, ASSOCIATED_TOKEN_PROGRAM_ID, getAssociatedTokenAddressSync, TOKEN_PROGRAM_ID } from "@solana/spl-token";
import {
  AccountInfo,
  AccountMeta,
  AddressLookupTableAccount,
  AddressLookupTableProgram,
  Connection,
  GetProgramAccountsFilter,
  Keypair,
  PublicKey,
  SystemProgram,
  TransactionInstruction,
  TransactionMessage,
  VersionedTransaction,
} from "@solana/web3.js";
import { FailedTransactionMetadata } from "litesvm-kit";
import { core, instructionFor, remaining } from "../src/actions";
import { deriveFee } from "../src/derive";
import { OptionQuote } from "../src/derive";
import { AccountsFallback, budget, ChainIO, passes, programError, Simulation } from "../src/io";
import { Keeper, VaultReport, VaultSpec } from "../src/keeper";
import { contractsToLots, TraderIndex } from "../src/phoenix";
import {
  CONF_OFFSET,
  configPda,
  EMA_CONF_OFFSET,
  EMA_PRICE_OFFSET,
  OPTIONS_NAME,
  OPTIONS_PROGRAM,
  OPTIONS_VENUE,
  PHOENIX_GLOBAL_CONFIG,
  PHOENIX_LOG_AUTHORITY,
  PHOENIX_PROGRAM_ID,
  PREV_PUBLISH_TIME_OFFSET,
  PRICE_OFFSET,
  programAs,
  PUBLISH_TIME_OFFSET,
  pythFeedAccount,
  ROOT,
  VAULT_NAME,
  withdrawalRequestPda,
} from "../src/programs";
import { Programs, VaultState } from "../src/state";
import { Action, capital, DEFAULT_STRATEGY, MAX_GAMMA_SERIES, Strategy } from "../src/strategy";
import { TEST_STRATEGY } from "./fixtures-state";
import { bpsOf, perContract, seriesAddress, valuePosition } from "../src/venue";
import { DeriveStandIn } from "./derive-stand-in";
import { KitLiteSVM } from "./litesvm-kit";

export const CHAIN = path.join(ROOT, "bot", "test", "fixtures", "gamma-keeper-chain.json.gz");
export const usd = (micro: bigint) => Number(micro) / 1e6;
export const money = (micro: bigint) => `${micro < 0n ? "-" : ""}$${Math.abs(usd(micro)).toLocaleString("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 2 })}`;
export const quiet = process.env.KEEPER_TEST_LOG !== "1";
export const HOUR = 3_600;
export const DAY = 86_400;
const BN = (value: bigint | number) => new anchor.BN(value.toString());

/* THE CHAIN */

export interface Meta {
  symbol: string;
  assetMint: string;
  gammaVault: string;
  underlying: number;
  feed: string;
  spot: number;
  keeper: string;
  operator: string;
  globalTraderIndex: string[];
  activeTraderBuffer: string[];
  settledSeries: string;
  expiry: number;
  strikes: number[];
  series: string[];
  queued: { user: string; shares: number };
}

/** `ChainIO` on LiteSVM: the keeper's reads, simulations and sends, as an RPC node answers them. */
export class SvmChain implements ChainIO {
  readonly conn: Connection;
  constructor(
    readonly svm: KitLiteSVM,
    private readonly known: Set<string>,
  ) {
    const account = (key: PublicKey): AccountInfo<Buffer> | null => {
      const a = svm.getAccount(key);
      return a ? { lamports: Number(a.lamports), data: Buffer.from(a.data), owner: a.owner, executable: a.executable, rentEpoch: 0 } : null;
    };
    this.conn = {
      rpcEndpoint: "litesvm",
      commitment: "confirmed",
      getAccountInfo: async (key: PublicKey) => account(key),
      getMultipleAccountsInfo: async (keys: PublicKey[]) => keys.map(account),
      getLatestBlockhash: async () => ({ blockhash: svm.latestBlockhash(), lastValidBlockHeight: Number.MAX_SAFE_INTEGER }),
    } as unknown as Connection;
  }

  /** An account the test made (a series, a withdrawal request): `getProgramAccounts` finds it from now on. */
  know(key: PublicKey) {
    this.known.add(key.toBase58());
  }

  async now() {
    return Number(this.svm.getClock().unixTimestamp);
  }

  /** A node that serves no `getProgramAccounts` (the hosted fork's): reads go through the keeper's fallbacks. */
  unserved = false;
  /** The addresses the last read's series fallback named. */
  lastSeriesCandidates: string[] = [];

  async programAccounts(program: PublicKey, filters: GetProgramAccountsFilter[], fallback?: AccountsFallback) {
    let keys = [...this.known];
    if (this.unserved) {
      if (!fallback) throw new Error("this node serves no getProgramAccounts");
      if ("addresses" in fallback) keys = this.lastSeriesCandidates = (await fallback.addresses()).map((k) => k.toBase58());
    }
    const out: { pubkey: PublicKey; account: AccountInfo<Buffer> }[] = [];
    for (const key of new Set(keys)) {
      const pubkey = new PublicKey(key);
      const info = await this.conn.getAccountInfo(pubkey);
      if (!info || !info.owner.equals(program) || info.data.length === 0) continue;
      if (passes(info.data, filters)) out.push({ pubkey, account: info });
    }
    return out;
  }

  /** The vault's instructions name more accounts than a packet holds without a lookup table: one is written here. */
  private readonly tableKey = Keypair.generate().publicKey;
  private readonly addresses: PublicKey[] = [];

  private table(ixs: TransactionInstruction[]): AddressLookupTableAccount {
    const before = this.addresses.length;
    for (const key of ixs.flatMap((ix) => ix.keys.filter((m) => !m.isSigner).map((m) => m.pubkey))) {
      if (!this.addresses.some((a) => a.equals(key))) this.addresses.push(key);
    }
    if (this.addresses.length !== before || !this.svm.getAccount(this.tableKey)) {
      const data = Buffer.alloc(56 + 32 * this.addresses.length);
      data.writeUInt32LE(1, 0);
      data.writeBigUInt64LE(2n ** 64n - 1n, 4);
      this.addresses.forEach((a, i) => a.toBuffer().copy(data, 56 + 32 * i));
      this.svm.setAccount(this.tableKey, { owner: AddressLookupTableProgram.programId, lamports: 1_000_000_000, executable: false, data, rentEpoch: 0 });
    }
    return new AddressLookupTableAccount({ key: this.tableKey, state: AddressLookupTableAccount.deserialize(this.svm.getAccount(this.tableKey)!.data) });
  }

  tx(ixs: TransactionInstruction[], signer: Keypair, extra: Keypair[] = []): VersionedTransaction {
    const instructions = [...budget(), ...ixs];
    const message = new TransactionMessage({ payerKey: signer.publicKey, recentBlockhash: this.svm.latestBlockhash(), instructions }).compileToV0Message([this.table(instructions)]);
    const tx = new VersionedTransaction(message);
    tx.sign([signer, ...extra]);
    return tx;
  }

  async simulate(ixs: TransactionInstruction[], signer: Keypair): Promise<Simulation> {
    const result = this.svm.simulateTransaction(this.tx(ixs, signer));
    if (result instanceof FailedTransactionMetadata) return { ok: false, error: result.err().toString(), logs: result.meta().logs() };
    const data = Buffer.from(result.meta().returnData().data());
    return { ok: true, logs: result.meta().logs(), returnData: data.length > 0 ? data : undefined };
  }

  async send(ixs: TransactionInstruction[], signer: Keypair): Promise<string> {
    const tx = this.tx(ixs, signer);
    this.svm.sendTransaction(tx);
    this.svm.expireBlockhash();
    return anchor.utils.bytes.bs58.encode(tx.signatures[0]);
  }
}

/* PHOENIX, AS ITS LITESVM FIXTURE MOVES IT */

/**
 * The Phoenix fixture's keys are deterministic (`phoenix-rise-litesvm-test`: ed25519 from sha256 of
 * `rise-sdk-localnet-v1-<seed>`), so its price oracle, spline trader and order book maker can sign here as they do in
 * the core repo's tests (`move_price`: the oracle's mark and spot, the spline's mid, the maker's quotes 0.05% around).
 * The accounts each instruction names are the fixture's own templates (`default-localnet.json`).
 */
const phoenixKey = (seed: string) => Keypair.fromSeed(createHash("sha256").update(`rise-sdk-localnet-v1-${seed}`).digest());
const PHOENIX = {
  oracle: { seed: "price-oracle", key: "2XR2pqvh94FtCcc8u9SD18wQmN1D7KQwWcPFUT6BiLa3", permission: "DamWDo1h7UiDiXd7vSTbeiNGdLV9nSLYCnohi3JBTEQS" },
  spline: { seed: "spline-trader", key: "FNb5zCBYbHUCAjZrwDNkZyiJv5JA7S2Wx52Qu7t3gUfD", trader: "A71SHZp8ju4nbmKQviEXvq4eWKKsivV5JMhRutjS3Dr8" },
  maker: { seed: "orderbook-trader", key: "5JPFZBK5R517q1DLxtWiD5s72YMw2DZXtHpsRxjPxtxu", trader: "2YeaRXZYxBbfgWLwVz8oLZ7Sz9MSKQDBwapC4yrCDKra" },
  payer: { seed: "payer", key: "CFupopDymBDnia6zh8vRxY6oKJp8WPaKahv4ooFebyEw" },
  /** `update_oracle_prices_with_ordering`, `update_spline_price`, `cancel_all`, `place_multi_limit_order`. */
  disc: { oracle: "a4000efa3ac61918", spline: "2d9bc83425d6bb8c", cancelAll: "62bf4bdc732847ed", multiLimit: "ecd0ddac8de28154" },
  /** The maker's size each side, in base lots (the core tests' `quote_lots` for ETH: 200 ETH). */
  makerLots: 200_000n,
  /** The fixture oracle's prices carry three decimals. */
  priceExpo: 3,
};

export interface PhoenixMarket {
  symbol: string;
  orderbook: PublicKey;
  spline: PublicKey;
  tickSize: bigint;
  baseLotDecimals: number;
}

/* DERIVE WITH A TERM STRUCTURE */

/** The Derive stand-in with an implied volatility per expiry: `ivByExpiry` overrides `iv` for the expiries it names. */
export class TermStandIn extends DeriveStandIn {
  readonly ivByExpiry = new Map<number, number>();

  quote(expiry: number, strike: number): OptionQuote {
    const at = this.ivByExpiry.get(expiry);
    if (at === undefined) return super.quote(expiry, strike);
    const iv = this.iv;
    this.iv = at;
    try {
      return super.quote(expiry, strike);
    } finally {
      this.iv = iv;
    }
  }
}

/* THE WORLD */

export interface Lp {
  name: string;
  key: Keypair;
  usdc: PublicKey;
}

export interface ListedSeries {
  address: PublicKey;
  expiry: number;
  strike: number;
}

export interface World {
  svm: KitLiteSVM;
  io: SvmChain;
  meta: Meta;
  keeper: Keypair;
  operator: Keypair;
  /** The vault program's admin and the venue's, taken over by the world. */
  admin: Keypair;
  venueAdmin: Keypair;
  programs: Programs;
  operatorOptions: anchor.Program;
  adminVault: anchor.Program;
  index: TraderIndex;
  derive: TermStandIn;
  spec: VaultSpec;
  /** Every ETH series the operator listed (the fixture's and the test's), and the expiries Derive serves. */
  listed: ListedSeries[];
  expiries: number[];
  eth: PhoenixMarket;
  now(): number;
  /** Time passes: every price is posted again, the operator marks every live series (unless `marks` is false). */
  advance(secs: number, marks?: boolean): Promise<void>;
  /** To an absolute time (not before now). */
  jumpTo(t: number, marks?: boolean): Promise<void>;
  /** The vault's params changed in its account directly (as the harness does). */
  setParams(change: Record<string, bigint | number | boolean>): Promise<void>;
  /** The vault admin's `update_gamma_vault`, sent. Returns the program's error, if refused. */
  updateParams(change: Record<string, bigint | number | boolean>): Promise<string | undefined>;
  /** The vault admin's `set_config` with `paused`. */
  pause(paused: boolean): Promise<void>;
  /** The venue admin's `set_limits`, the venue's other limits as they are. Returns the program's error, if refused. */
  setVenueLimits(change: Record<string, bigint | number | boolean>): Promise<string | undefined>;
  /** The venue's configuration, decoded (anchor's camelCase). */
  venueRaw(): any;
  /** The vault's account, decoded. */
  vaultRaw(): any;
  /** A keeper action built as the keeper builds it, signed by `signer` (default: the keeper), simulated and, if `send`
   * and the chain accepts it, sent. Undefined when accepted, the program's error otherwise. */
  byHand(action: Action, send?: boolean, signer?: Keypair): Promise<string | undefined>;
  /** `set_gamma_deposits_open`, signed by `signer` (the keeper or the admin). */
  setDepositsOpen(open: boolean, signer?: Keypair): Promise<string | undefined>;
  /** The operator settles a series at `price` (default: the stand-in's spot), on the first Pyth update after expiry. */
  settle(series: PublicKey, price?: number): Promise<void>;
  /** The asset moves everywhere: Pyth (the venue's spot), Derive, and Phoenix (mark, spline and maker). */
  moveSpot(usd: number): Promise<void>;
  /** Phoenix alone: its oracle's mark and spot, the spline's mid and the maker's quotes. */
  movePhoenix(usd: number): void;
  postMarks(): Promise<void>;
  /** The operator lists ETH calls at `expiry` and `strikes`; Derive serves them from then on. */
  listSeries(expiry: number, strikes: number[], maxOpen?: bigint): Promise<ListedSeries[]>;
  /** The keeper on the ETH vault, signing with `signer`, its strategy changed by `strategy`; one tick per call. */
  keeperFor(signer?: Keypair, strategy?: Partial<Strategy>): { tick(): Promise<VaultReport>; spec: VaultSpec };
  read(): Promise<VaultState>;
  sendAs(signer: Keypair, ixs: TransactionInstruction[], extra?: Keypair[]): void;
  /** Simulates, then sends if it passes: undefined when sent, the program's error otherwise. */
  attempt(signer: Keypair, ixs: TransactionInstruction[]): Promise<string | undefined>;

  /* Holders */
  /** A new holder with `usdc` (6 dp) in its USDC account, written into the chain. */
  newLp(name: string, usdc: bigint): Lp;
  usdcOf(owner: PublicKey): bigint;
  sharesOf(owner: PublicKey): bigint;
  setUsdc(owner: PublicKey, amount: bigint): PublicKey;
  depositIx(lp: Lp, amount: bigint, minShares?: bigint, st?: VaultState): Promise<TransactionInstruction>;
  withdrawIx(lp: Lp, shares: bigint, minUsdc?: bigint, st?: VaultState): Promise<TransactionInstruction>;
  requestIx(lp: Lp, shares: bigint): Promise<TransactionInstruction>;
  cancelIx(lp: Lp): Promise<TransactionInstruction>;
  claimIx(caller: PublicKey, user: PublicKey, st?: VaultState): Promise<TransactionInstruction>;
  exitProRataIx(lp: Lp, shares: bigint, st?: VaultState): Promise<TransactionInstruction>;
  deposit(lp: Lp, amount: bigint, minShares?: bigint): Promise<string | undefined>;
  withdraw(lp: Lp, shares: bigint, minUsdc?: bigint): Promise<string | undefined>;
  request(lp: Lp, shares: bigint): Promise<string | undefined>;
  cancel(lp: Lp): Promise<string | undefined>;
  claim(caller: Keypair, user: PublicKey): Promise<string | undefined>;
  exitProRata(lp: Lp, shares: bigint): Promise<string | undefined>;
  requestOf(user: PublicKey): { shares: bigint; requestedAt: number } | undefined;
}

/** What the vault is worth, both ways, and per share (USD 6 dp; per share in dollars). */
export interface Values {
  exit: bigint;
  entry: bigint;
  supply: bigint;
  idle: bigint;
  phoenix: bigint;
  exitPerShare: number;
  entryPerShare: number;
}

export function values(st: VaultState): Values {
  const c = capital(st);
  if (typeof c === "string") throw new Error(`the vault cannot be valued: ${c}`);
  const book = valuePosition(st.position, st.series, st.spot?.usdc ?? 0n, st.now, st.venue.limits);
  const base = st.idle + st.perp!.equity;
  const entry = base + book.entryValue < 0n ? 0n : base + book.entryValue;
  return {
    exit: c.exit,
    entry,
    supply: st.supply,
    idle: st.idle,
    phoenix: st.perp!.equity,
    exitPerShare: Number(c.exit) / Number(st.supply),
    entryPerShare: Number(entry) / Number(st.supply),
  };
}

/** The vault program's share arithmetic (`math.rs`), restated to check the chain against: 1 virtual share, $1 virtual. */
export const VIRTUAL = 1_000_000n;
export const sharesForValue = (value: bigint, nav: bigint, supply: bigint) => (value * (supply + VIRTUAL)) / (nav + VIRTUAL);
export function withdrawalPayout(nav: bigint, shares: bigint, supply: bigint): bigint {
  const num = (nav + VIRTUAL) * (supply - shares + VIRTUAL);
  const den = supply + VIRTUAL;
  const retained = (num + den - 1n) / den - VIRTUAL;
  return nav > retained ? nav - retained : 0n;
}

function encodeTokenAccount(mint: PublicKey, owner: PublicKey, amount: bigint): Buffer {
  const data = Buffer.alloc(ACCOUNT_SIZE);
  AccountLayout.encode(
    {
      mint,
      owner,
      amount,
      delegateOption: 0,
      delegate: PublicKey.default,
      state: 1,
      isNativeOption: 0,
      isNative: 0n,
      delegatedAmount: 0n,
      closeAuthorityOption: 0,
      closeAuthority: PublicKey.default,
    },
    data,
  );
  return data;
}

export function load(): World {
  if (!fs.existsSync(CHAIN)) throw new Error(`${path.relative(ROOT, CHAIN)} is missing: run scripts/sync-core.sh <core repo> after \`cargo test --test gamma chain\` there`);
  const chain = JSON.parse(zlib.gunzipSync(fs.readFileSync(CHAIN)).toString("utf8"));
  const meta: Meta = chain.gamma;
  const svm = new KitLiteSVM();
  const known = new Set<string>();
  for (const account of chain.accounts) {
    const key = new PublicKey(account.pubkey);
    known.add(account.pubkey);
    if (svm.getAccount(key)?.executable) continue;
    svm.setAccount(key, { owner: new PublicKey(account.owner), lamports: account.lamports, executable: account.executable, data: Buffer.from(account.data, "base64"), rentEpoch: 0 });
  }
  const clock = svm.getClock();
  clock.slot = BigInt(chain.slot);
  clock.unixTimestamp = BigInt(chain.unixTimestamp);
  svm.setClock(clock);
  const io = new SvmChain(svm, known);

  // The world's keys stand in for the fixture's: the vault program's `Config.admin` and `Config.keeper`, the venue's
  // `Config.admin` and `Config.operator`.
  const keeper = svm.funded();
  const operator = svm.funded();
  const admin = svm.funded();
  const venueAdmin = svm.funded();
  const programs: Programs = { vault: programAs(io.conn, keeper, VAULT_NAME), options: programAs(io.conn, keeper, OPTIONS_NAME) };
  const replace = (account: PublicKey, at: number, expected: string | undefined, by: PublicKey) => {
    const info = svm.getAccount(account)!;
    const data = Buffer.from(info.data);
    if (expected) assert.equal(new PublicKey(data.subarray(at, at + 32)).toBase58(), expected);
    by.toBuffer().copy(data, at);
    svm.setAccount(account, { ...info, data });
  };
  replace(configPda(programs.vault.programId), 8, undefined, admin.publicKey);
  replace(configPda(programs.vault.programId), 8 + 32, meta.keeper, keeper.publicKey);
  replace(OPTIONS_VENUE, 8, undefined, venueAdmin.publicKey);
  replace(OPTIONS_VENUE, 8 + 64, meta.operator, operator.publicKey);
  const operatorOptions = programAs(io.conn, operator, OPTIONS_NAME);
  const adminVault = programAs(io.conn, admin, VAULT_NAME);
  const venueAdminOptions = programAs(io.conn, venueAdmin, OPTIONS_NAME);
  const index: TraderIndex = { globalTraderIndex: meta.globalTraderIndex.map((k) => new PublicKey(k)), activeTraderBuffer: meta.activeTraderBuffer.map((k) => new PublicKey(k)) };
  const now = () => Number(svm.getClock().unixTimestamp);
  const strikes = [...meta.strikes];
  const expiries = [meta.expiry];
  const derive = new TermStandIn(meta.spot, strikes, () => expiries, now);
  const spec: VaultSpec = { symbol: "ETH", assetMint: new PublicKey(meta.assetMint), currency: "ETH", strategy: { ...TEST_STRATEGY } };
  const pyth = pythFeedAccount(meta.feed);
  const gammaVault = new PublicKey(meta.gammaVault);
  const listed: ListedSeries[] = meta.series.map((k, i) => ({ address: new PublicKey(k), expiry: meta.expiry, strike: meta.strikes[i] }));

  // Phoenix's ETH market, as the vault names it.
  const vaultRaw = () => programs.vault.coder.accounts.decode("gammaVault", Buffer.from(svm.getAccount(gammaVault)!.data)) as any;
  const v0 = vaultRaw();
  const eth: PhoenixMarket = { symbol: "ETH", orderbook: v0.orderbook, spline: v0.splineCollection, tickSize: BigInt(v0.tickSize.toString()), baseLotDecimals: Number(v0.baseLotDecimals) };
  const perpAssetMap = (programs.vault.coder.accounts.decode("config", Buffer.from(svm.getAccount(configPda(programs.vault.programId))!.data)) as any).perpAssetMap as PublicKey;
  const phx = {
    oracle: phoenixKey(PHOENIX.oracle.seed),
    spline: phoenixKey(PHOENIX.spline.seed),
    maker: phoenixKey(PHOENIX.maker.seed),
  };
  assert.equal(phx.oracle.publicKey.toBase58(), PHOENIX.oracle.key, "the Phoenix fixture's price oracle key");
  assert.equal(phx.spline.publicKey.toBase58(), PHOENIX.spline.key, "the Phoenix fixture's spline trader key");
  assert.equal(phx.maker.publicKey.toBase58(), PHOENIX.maker.key, "the Phoenix fixture's maker key");
  for (const k of Object.values(phx)) svm.airdrop(k.publicKey, 1_000_000_000_000n);
  let oracleSequence = 1_900_000_000n + 1_000_000n;

  const sendAs = (signer: Keypair, ixs: TransactionInstruction[], extra: Keypair[] = []) => {
    svm.sendTransaction(io.tx(ixs, signer, extra));
    svm.expireBlockhash();
  };
  const postPyth = (publishTime = now(), prevPublishTime = publishTime - 1) => {
    const info = svm.getAccount(pyth)!;
    const data = Buffer.from(info.data);
    const price = BigInt(Math.round(derive.spot * 1e8));
    data.writeBigInt64LE(price, PRICE_OFFSET);
    data.writeBigUInt64LE(price / 10_000n, CONF_OFFSET);
    data.writeBigInt64LE(BigInt(publishTime), PUBLISH_TIME_OFFSET);
    data.writeBigInt64LE(BigInt(prevPublishTime), PREV_PUBLISH_TIME_OFFSET);
    data.writeBigInt64LE(price, EMA_PRICE_OFFSET);
    data.writeBigUInt64LE(price / 10_000n, EMA_CONF_OFFSET);
    svm.setAccount(pyth, { ...info, data });
  };
  const seriesView = (key: PublicKey) => programs.options.coder.accounts.decode("series", Buffer.from(svm.getAccount(key)!.data)) as any;
  const postMarks = async () => {
    for (const s of listed) {
      if (now() >= s.expiry) continue;
      if (seriesView(s.address).settled) continue;
      const mark = BigInt(Math.max(1, Math.round(derive.quote(s.expiry, s.strike).mark * 1e6)));
      const ix = await operatorOptions.methods.postMark(BN(mark)).accountsPartial({ operator: operator.publicKey, config: OPTIONS_VENUE, series: s.address } as any).instruction();
      sendAs(operator, [ix]);
    }
  };

  const ro = (pubkey: PublicKey | string) => ({ pubkey: new PublicKey(pubkey), isSigner: false, isWritable: false });
  const rw = (pubkey: PublicKey | string) => ({ pubkey: new PublicKey(pubkey), isSigner: false, isWritable: true });
  const signer = (pubkey: PublicKey) => ({ pubkey, isSigner: true, isWritable: false });
  const u64 = (v: bigint) => {
    const b = Buffer.alloc(8);
    b.writeBigUInt64LE(v);
    return b;
  };
  const ticksOf = (price: number, m: PhoenixMarket) => BigInt(Math.round((price * 1e6) / (Number(m.tickSize) * 10 ** m.baseLotDecimals)));
  const movePhoenix = (price: number) => {
    const m = eth;
    // The oracle: Phoenix's mark (perp) and spot prices for ETH.
    const value = BigInt(Math.round(price * 10 ** PHOENIX.priceExpo));
    const symbol = Buffer.alloc(16);
    symbol.write(m.symbol);
    const fixturePrice = Buffer.concat([u64(value), Buffer.from([PHOENIX.priceExpo])]);
    const count = Buffer.alloc(4);
    count.writeUInt32LE(1);
    oracleSequence += 1n;
    const oracleIx = new TransactionInstruction({
      programId: PHOENIX_PROGRAM_ID,
      keys: [ro(PHOENIX_PROGRAM_ID), ro(PHOENIX_LOG_AUTHORITY), ro(PHOENIX_GLOBAL_CONFIG), signer(phx.oracle.publicKey), rw(PHOENIX.oracle.permission), rw(perpAssetMap)],
      data: Buffer.concat([Buffer.from(PHOENIX.disc.oracle, "hex"), u64(oracleSequence), count, symbol, Buffer.from([1]), fixturePrice, fixturePrice, Buffer.from([0])]),
    });
    sendAs(phx.oracle, [oracleIx]);
    // The spline's mid.
    const splineIx = new TransactionInstruction({
      programId: PHOENIX_PROGRAM_ID,
      keys: [ro(PHOENIX_PROGRAM_ID), ro(PHOENIX_LOG_AUTHORITY), signer(phx.spline.publicKey), ro(PHOENIX.spline.trader), rw(m.spline)],
      data: Buffer.concat([Buffer.from(PHOENIX.disc.spline, "hex"), u64(ticksOf(price, m)), Buffer.from([0, 1])]),
    });
    sendAs(phx.spline, [splineIx]);
    // The maker cancels its quotes and quotes both sides 0.05% around the new price.
    const makerKeys = [
      ro(PHOENIX_PROGRAM_ID),
      ro(PHOENIX_LOG_AUTHORITY),
      rw(PHOENIX_GLOBAL_CONFIG),
      signer(phx.maker.publicKey),
      rw(PHOENIX.maker.trader),
      rw(perpAssetMap),
      ...index.globalTraderIndex.map(rw),
      ...index.activeTraderBuffer.map(rw),
      rw(m.orderbook),
      rw(m.spline),
    ];
    const cancelIx = new TransactionInstruction({ programId: PHOENIX_PROGRAM_ID, keys: makerKeys, data: Buffer.from(PHOENIX.disc.cancelAll, "hex") });
    const one = Buffer.alloc(4);
    one.writeUInt32LE(1);
    const order = (ticks: bigint) => Buffer.concat([u64(ticks), u64(PHOENIX.makerLots), Buffer.from([0])]);
    const bid = BigInt(Math.floor((price * 0.9995 * 1e6) / (Number(m.tickSize) * 10 ** m.baseLotDecimals)));
    const ask = BigInt(Math.ceil((price * 1.0005 * 1e6) / (Number(m.tickSize) * 10 ** m.baseLotDecimals)));
    const placeIx = new TransactionInstruction({
      programId: PHOENIX_PROGRAM_ID,
      keys: makerKeys,
      data: Buffer.concat([Buffer.from(PHOENIX.disc.multiLimit, "hex"), one, order(bid), one, order(ask), Buffer.from([0, 0])]),
    });
    sendAs(phx.maker, [cancelIx, placeIx]);
  };

  const shareAta = (owner: PublicKey) => getAssociatedTokenAddressSync(new PublicKey(vaultRaw().shareMint), owner, true);
  const usdcMint = () => (programs.vault.coder.accounts.decode("config", Buffer.from(svm.getAccount(configPda(programs.vault.programId))!.data)) as any).usdcMint as PublicKey;
  const balance = (account: PublicKey) => {
    const info = svm.getAccount(account);
    return info && info.data.length >= 72 ? Buffer.from(info.data).readBigUInt64LE(64) : 0n;
  };
  const programFor = (k: Keypair) => programAs(io.conn, k, VAULT_NAME);
  const gti = index.globalTraderIndex.length;
  const atb = index.activeTraderBuffer.length;
  const readState = () => new Keeper({ io, programs, keeper, index, market: derive, vaults: [spec], send: false }).read(spec);

  const attempt = async (who: Keypair, ixs: TransactionInstruction[]) => {
    const sim = await io.simulate(ixs, who);
    if (!sim.ok) return programError(sim);
    await io.send(ixs, who);
    return undefined;
  };
  const sendAsync = async (who: Keypair, ix: Promise<TransactionInstruction>) => attempt(who, [await ix]);

  const world: World = {
    svm,
    io,
    meta,
    keeper,
    operator,
    admin,
    venueAdmin,
    programs,
    operatorOptions,
    adminVault,
    index,
    derive,
    spec,
    listed,
    expiries,
    eth,
    now,
    async advance(secs: number, marks = true) {
      const c = svm.getClock();
      c.unixTimestamp += BigInt(secs);
      c.slot += 1n;
      svm.setClock(c);
      svm.expireBlockhash();
      postPyth();
      if (marks) await postMarks();
    },
    async jumpTo(t: number, marks = true) {
      assert.ok(t >= now(), `time runs forward: ${t} is before ${now()}`);
      await world.advance(t - now(), marks);
    },
    async setParams(change) {
      const info = svm.getAccount(gammaVault)!;
      const raw: any = programs.vault.coder.accounts.decode("gammaVault", Buffer.from(info.data));
      for (const [k, v] of Object.entries(change)) raw.params[k] = typeof v === "bigint" ? BN(v) : v;
      const encoded = await programs.vault.coder.accounts.encode("gammaVault", raw);
      const data = Buffer.alloc(info.data.length);
      encoded.copy(data);
      svm.setAccount(gammaVault, { ...info, data });
    },
    async updateParams(change) {
      const params: any = { ...vaultRaw().params };
      for (const [k, v] of Object.entries(change)) params[k] = typeof v === "bigint" ? BN(v) : v;
      const ix = await adminVault.methods.updateGammaVault(params).accountsPartial({ admin: admin.publicKey, config: configPda(adminVault.programId), gammaVault } as any).instruction();
      return attempt(admin, [ix]);
    },
    async pause(paused: boolean) {
      const cfg: any = programs.vault.coder.accounts.decode("config", Buffer.from(svm.getAccount(configPda(programs.vault.programId))!.data));
      const ix = await adminVault.methods.setConfig(admin.publicKey, cfg.keeper, cfg.swapProgram, paused).accountsPartial({ admin: admin.publicKey, config: configPda(adminVault.programId) } as any).instruction();
      sendAs(admin, [ix]);
    },
    async setVenueLimits(change) {
      const raw: any = programs.options.coder.accounts.decode("config", Buffer.from(svm.getAccount(OPTIONS_VENUE)!.data));
      const limits: any = { ...raw.limits };
      for (const [k, v] of Object.entries(change)) limits[k] = typeof v === "bigint" ? BN(v) : v;
      const ix = await venueAdminOptions.methods.setLimits(limits).accountsPartial({ admin: venueAdmin.publicKey, config: OPTIONS_VENUE } as any).instruction();
      return attempt(venueAdmin, [ix]);
    },
    venueRaw() {
      return programs.options.coder.accounts.decode("config", Buffer.from(svm.getAccount(OPTIONS_VENUE)!.data));
    },
    vaultRaw,
    async byHand(action, send = false, who = keeper) {
      const st = await readState();
      const ixs = [await instructionFor(action, programs, index, who.publicKey, st)];
      const sim = await io.simulate(ixs, who);
      if (!sim.ok) return programError(sim);
      if (send) await io.send(ixs, who);
      return undefined;
    },
    async setDepositsOpen(open: boolean, who = keeper) {
      const ix = await programFor(who).methods.setGammaDepositsOpen(open).accountsPartial({ signer: who.publicKey, config: configPda(programs.vault.programId), gammaVault } as any).instruction();
      return attempt(who, [ix]);
    },
    async settle(series: PublicKey, price?: number) {
      const s = seriesView(series);
      const expiry = Number(s.expiry);
      assert.ok(now() >= expiry, "settles after expiry");
      // The first Pyth update after expiry (the one before it, before), then the feed is current again.
      postPyth(Math.min(now(), expiry + 1), expiry - 1);
      const at = new anchor.BN(Math.round((price ?? derive.spot) * 1e6).toString());
      const ix = await operatorOptions.methods.settleSeries(at).accountsPartial({ caller: operator.publicKey, config: OPTIONS_VENUE, series, priceUpdate: pyth } as any).instruction();
      sendAs(operator, [ix]);
      postPyth();
    },
    async moveSpot(price: number) {
      derive.spot = price;
      postPyth();
      movePhoenix(price);
      await postMarks();
    },
    movePhoenix,
    postMarks,
    async listSeries(expiry: number, newStrikes: number[], maxOpen = 1_000_000_000_000n) {
      const out: ListedSeries[] = [];
      for (const strike of newStrikes) {
        const strikeMicro = BigInt(Math.round(strike * 1e6));
        const address = seriesAddress(OPTIONS_PROGRAM, meta.underlying, true, expiry, strikeMicro);
        if (!svm.getAccount(address)) {
          const ix = await operatorOptions.methods
            .listSeries(meta.underlying, true, BN(expiry), BN(strikeMicro), BN(maxOpen))
            .accountsPartial({ operator: operator.publicKey, config: OPTIONS_VENUE, series: address, systemProgram: SystemProgram.programId } as any)
            .instruction();
          sendAs(operator, [ix]);
        }
        io.know(address);
        const entry = { address, expiry, strike };
        if (!listed.some((l) => l.address.equals(address))) listed.push(entry);
        if (!strikes.includes(strike)) strikes.push(strike);
        out.push(entry);
      }
      if (!expiries.includes(expiry)) expiries.push(expiry);
      return out;
    },
    keeperFor(who = keeper, strategy = {}) {
      const own: VaultSpec = { ...spec, strategy: { ...spec.strategy, ...strategy } };
      const bot = new Keeper({ io, programs, keeper: who, index, market: derive, vaults: [own], send: true, log: (line) => quiet || console.log(`    ${line}`), clock: now, feed: { candleRefreshSecs: 0, feeRefreshSecs: 0 } });
      return { tick: () => bot.tickVault(own), spec: own };
    },
    read: readState,
    sendAs,
    attempt,

    newLp(name: string, amount: bigint) {
      const key = svm.funded();
      return { name, key, usdc: world.setUsdc(key.publicKey, amount) };
    },
    usdcOf(owner: PublicKey) {
      return balance(getAssociatedTokenAddressSync(usdcMint(), owner, true));
    },
    sharesOf(owner: PublicKey) {
      return balance(shareAta(owner));
    },
    setUsdc(owner: PublicKey, amount: bigint) {
      const ata = getAssociatedTokenAddressSync(usdcMint(), owner, true);
      svm.setAccount(ata, { owner: TOKEN_PROGRAM_ID, lamports: 2_039_280, executable: false, data: encodeTokenAccount(usdcMint(), owner, amount), rentEpoch: 0 });
      return ata;
    },
    async depositIx(lp, amount, minShares = 0n, st) {
      st ??= await readState();
      return programFor(lp.key)
        .methods.gammaDeposit(gti, atb, BN(amount), BN(minShares))
        .accountsPartial({
          user: lp.key.publicKey,
          core: core(programs.vault.programId, st),
          userShares: shareAta(lp.key.publicKey),
          userUsdc: lp.usdc,
          tokenProgram: TOKEN_PROGRAM_ID,
          associatedTokenProgram: ASSOCIATED_TOKEN_PROGRAM_ID,
          systemProgram: SystemProgram.programId,
        } as any)
        .remainingAccounts(remaining(index, st))
        .instruction();
    },
    async withdrawIx(lp, shares, minUsdc = 0n, st) {
      st ??= await readState();
      return programFor(lp.key)
        .methods.gammaWithdraw(gti, atb, BN(shares), BN(minUsdc))
        .accountsPartial({
          user: lp.key.publicKey,
          core: core(programs.vault.programId, st),
          userShares: shareAta(lp.key.publicKey),
          userUsdc: lp.usdc,
          tokenProgram: TOKEN_PROGRAM_ID,
          systemProgram: SystemProgram.programId,
        } as any)
        .remainingAccounts(remaining(index, st))
        .instruction();
    },
    async requestIx(lp, shares) {
      const v = vaultRaw();
      const request = withdrawalRequestPda(programs.vault.programId, gammaVault, lp.key.publicKey);
      io.know(request);
      return programFor(lp.key)
        .methods.requestGammaWithdrawal(BN(shares))
        .accountsPartial({
          user: lp.key.publicKey,
          gammaVault,
          userShares: shareAta(lp.key.publicKey),
          queueShares: getAssociatedTokenAddressSync(v.shareMint, v.authority, true),
          request,
          tokenProgram: TOKEN_PROGRAM_ID,
          systemProgram: SystemProgram.programId,
        } as any)
        .instruction();
    },
    async cancelIx(lp) {
      const v = vaultRaw();
      return programFor(lp.key)
        .methods.cancelGammaWithdrawal()
        .accountsPartial({
          user: lp.key.publicKey,
          gammaVault,
          authority: v.authority,
          userShares: shareAta(lp.key.publicKey),
          queueShares: getAssociatedTokenAddressSync(v.shareMint, v.authority, true),
          request: withdrawalRequestPda(programs.vault.programId, gammaVault, lp.key.publicKey),
          tokenProgram: TOKEN_PROGRAM_ID,
        } as any)
        .instruction();
    },
    async claimIx(caller, user, st) {
      st ??= await readState();
      return programs.vault.methods
        .claimGammaWithdrawal(gti, atb)
        .accountsPartial({
          caller,
          core: core(programs.vault.programId, st),
          request: withdrawalRequestPda(programs.vault.programId, gammaVault, user),
          user,
          userUsdc: getAssociatedTokenAddressSync(st.config.usdcMint, user, true),
          queueShares: getAssociatedTokenAddressSync(st.vault.shareMint, st.vault.authority, true),
          tokenProgram: TOKEN_PROGRAM_ID,
          systemProgram: SystemProgram.programId,
        } as any)
        .remainingAccounts(remaining(index, st))
        .instruction();
    },
    async exitProRataIx(lp, shares, st) {
      st ??= await readState();
      return programFor(lp.key)
        .methods.gammaExitProRata(gti, atb, BN(shares))
        .accountsPartial({
          user: lp.key.publicKey,
          core: core(programs.vault.programId, st),
          userShares: shareAta(lp.key.publicKey),
          userUsdc: lp.usdc,
          tokenProgram: TOKEN_PROGRAM_ID,
          systemProgram: SystemProgram.programId,
        } as any)
        .remainingAccounts(remaining(index, st))
        .instruction();
    },
    deposit: (lp, amount, minShares) => sendAsync(lp.key, world.depositIx(lp, amount, minShares)),
    withdraw: (lp, shares, minUsdc) => sendAsync(lp.key, world.withdrawIx(lp, shares, minUsdc)),
    request: (lp, shares) => sendAsync(lp.key, world.requestIx(lp, shares)),
    cancel: (lp) => sendAsync(lp.key, world.cancelIx(lp)),
    claim: (caller, user) => sendAsync(caller, world.claimIx(caller.publicKey, user)),
    exitProRata: (lp, shares) => sendAsync(lp.key, world.exitProRataIx(lp, shares)),
    requestOf(user: PublicKey) {
      const info = svm.getAccount(withdrawalRequestPda(programs.vault.programId, gammaVault, user));
      if (!info || info.data.length === 0) return undefined;
      const r: any = programs.vault.coder.accounts.decode("withdrawalRequest", Buffer.from(info.data));
      return { shares: BigInt(r.shares.toString()), requestedAt: Number(r.requestedAt.toString()) };
    },
  };
  postPyth();
  return world;
}

/* WHAT THE TESTS LOOK AT */

export const sent = (r: VaultReport) => r.steps.filter((s) => s.status === "sent").map((s) => s.action.kind);
export const refused = (r: VaultReport) => r.steps.filter((s) => s.status === "refused").map((s) => `${s.action.kind}: ${s.error}`);
export const noted = (r: VaultReport, pattern: RegExp) => assert.ok(r.notes.some((n) => pattern.test(n)), `a note matching ${pattern}, in:\n${r.notes.join("\n")}`);

export function ledger(step: string, st: VaultState) {
  if (quiet) return;
  const legs = st.position.legs.map((l) => {
    const s = st.series.get(l.series.toBase58())!;
    return `${usd(l.amount)} × $${usd(s.strike)}${s.settled ? " (settled)" : ""}${l.closing > 0n ? ` closing ${usd(l.closing)}` : ""} on ${money(l.collateral)}`;
  });
  const intents = st.position.intents.map((i) => `${i.kind} ${usd(i.amount)} (${money(i.escrowed + i.reserved)} escrowed)`);
  const c = capital(st);
  console.log(`  ── ${step}`);
  console.log(`     spot ${money(st.spot?.usdc ?? 0n)}, idle ${money(st.idle)}, value ${typeof c === "string" ? c : money(c.exit)}, queue ${usd(st.vault.queuedShares)} shares`);
  console.log(`     calls: ${legs.join("; ") || "none"}${intents.length ? `; orders: ${intents.join("; ")}` : ""}`);
  console.log(`     perp ${st.perp?.positionLots ?? "?"} lots, Phoenix equity ${st.perp ? money(st.perp.equity) : "?"}`);
}

/** The vault's own checks hold: calls within `max_calls`, the long within the calls written, never short. */
export function withinCaps(st: VaultState) {
  const c = capital(st);
  assert.ok(typeof c !== "string", `the vault values itself (${c})`);
  assert.ok(c.written + c.writing <= st.vault.params.maxCalls, "calls within max_calls");
  assert.ok(st.perp!.positionLots >= 0n, "the long never turns short");
  assert.ok(st.perp!.positionLots <= contractsToLots(c.written, st.vault.baseLotDecimals), "the long within the calls written");
  assert.ok(c.series.length <= MAX_GAMMA_SERIES, "at most the vault's series cap");
}

/** The operator's fill of the vault's resting order: its hedge on Derive at the bid less the fee, or the ask plus it. */
export async function fill(w: World, kind: "openShort" | "closeShort") {
  const st = await w.read();
  const intent = st.position.intents.find((i) => i.kind === kind);
  assert.ok(intent, `a resting ${kind}`);
  const s = st.series.get(intent.series.toBase58())!;
  const q = w.derive.quote(s.expiry, usd(s.strike));
  const amount = usd(intent.amount);
  const price = kind === "openShort" ? q.bid : q.ask;
  const fee = deriveFee(w.derive.fees, q.index, price, amount);
  const hedge = BigInt(Math.round((kind === "openShort" ? price * amount - fee : price * amount + fee) * 1e6));
  const accounts: any = {
    operator: w.operator.publicKey,
    config: OPTIONS_VENUE,
    series: intent.series,
    position: st.vault.optionsPosition,
    marginUsdc: st.vault.usdcAccount,
    escrow: st.venue.escrow,
    buffer: st.venue.buffer,
    usdcMint: st.config.usdcMint,
    tokenProgram: TOKEN_PROGRAM_ID,
  };
  const ix =
    kind === "openShort"
      ? await w.operatorOptions.methods.fillShort(new anchor.BN(intent.id.toString()), new anchor.BN(hedge.toString()), Array(32).fill(7)).accountsPartial({ ...accounts, priceUpdate: st.priceUpdate }).instruction()
      : await w.operatorOptions.methods.fillCover(new anchor.BN(intent.id.toString()), new anchor.BN(hedge.toString()), Array(32).fill(8)).accountsPartial(accounts).instruction();
  w.sendAs(w.operator, [ix]);
  return { hedge, fee, price, intent, series: s };
}

/** A write sent by hand with the keeper's key (the chain's caps checked, not the strategy's). */
export async function writeByHand(w: World, strike: number, amount: bigint, expiry?: number) {
  const st = await w.read();
  const s = [...st.series.values()].find((x) => usd(x.strike) === strike && !x.settled && (expiry === undefined || x.expiry === expiry))!;
  assert.ok(s, `a live $${strike} series`);
  const spot = st.spot!.usdc;
  const action = {
    kind: "write" as const,
    series: s.address,
    amount,
    minUsdc: perContract(bpsOf(spot, st.vault.params.minPremiumBps), amount),
    collateral: perContract(bpsOf(spot, 5_000n), amount),
    reason: "by hand",
  };
  return { st, ix: await instructionFor(action, w.programs, w.index, w.keeper.publicKey, st) };
}

export type { AccountMeta };
