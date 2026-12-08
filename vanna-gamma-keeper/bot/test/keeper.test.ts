/**
 * The keeper end to end on the real programs.
 *
 * The chain (`fixtures/gamma-keeper-chain.json.gz`, written by the core repo's `cargo test --test gamma chain` and
 * copied by `scripts/sync-core.sh`) is the ETH gamma vault a week into its life: Phoenix, Ember and Hawkeye from
 * mainnet with a maker quoting ETH, Vanna's options venue, the vault program and Vanna's core; Alice and Bob in the
 * vault, last week's calls settled out of the money and waiting for `settle_position`, a quarter of Bob's shares
 * queued, this week's ETH calls ($3,600 to $4,500, seven days) listed. The test takes over the vault program's keeper
 * and the venue's operator with keys of its own.
 *
 * Derive is a stand-in (`derive-stand-in.ts`) serving the market each test sets: an implied volatility (bid and ask
 * two points either side), and index candles at a realized volatility. The test plays the venue's operator: it marks
 * every series at Derive's mark, fills the vault's writes at Derive's bid less Derive's fee and its buy-backs at
 * Derive's ask plus the fee, as the operator's bot does after its hedge on Derive.
 *
 * Every keeper action is simulated by the keeper before it is sent; the tests check that none it planned was
 * refused, and that the chain refuses what goes past the vault's caps whoever sends it.
 */
import assert from "node:assert/strict";
import { test } from "node:test";
import * as fs from "node:fs";
import * as path from "node:path";
import * as zlib from "node:zlib";
import * as anchor from "@coral-xyz/anchor";
import { getAssociatedTokenAddressSync, TOKEN_PROGRAM_ID } from "@solana/spl-token";
import { AccountInfo, AddressLookupTableAccount, AddressLookupTableProgram, Connection, GetProgramAccountsFilter, Keypair, PublicKey, TransactionInstruction, TransactionMessage, VersionedTransaction } from "@solana/web3.js";
import { FailedTransactionMetadata } from "litesvm-kit";
import { instructionFor } from "../src/actions";
import { deriveFee } from "../src/derive";
import { AccountsFallback, budget, ChainIO, passes, programError, RpcChain, Simulation } from "../src/io";
import { Keeper, VaultReport, VaultSpec } from "../src/keeper";
import { contractsToLots, notional, TraderIndex } from "../src/phoenix";
import {
  CONF_OFFSET,
  configPda,
  EMA_CONF_OFFSET,
  EMA_PRICE_OFFSET,
  OPTIONS_NAME,
  OPTIONS_VENUE,
  positionSlots,
  PREV_PUBLISH_TIME_OFFSET,
  PRICE_OFFSET,
  programAs,
  PUBLISH_TIME_OFFSET,
  pythFeedAccount,
  ROOT,
  VAULT_NAME,
} from "../src/programs";
import { Programs, VaultState } from "../src/state";
import { capital, DEFAULT_STRATEGY, MAX_GAMMA_SERIES, MAX_INTENTS, MAX_LEGS, Strategy } from "../src/strategy";
import { TEST_STRATEGY } from "./fixtures-state";
import { bpsOf, fairValue, perContract, spread } from "../src/venue";
import { DeriveStandIn } from "./derive-stand-in";
import { KitLiteSVM } from "./litesvm-kit";

const CHAIN = path.join(ROOT, "bot", "test", "fixtures", "gamma-keeper-chain.json.gz");
const usd = (micro: bigint) => Number(micro) / 1e6;
const money = (micro: bigint) => `$${usd(micro).toLocaleString("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 2 })}`;
const quiet = process.env.KEEPER_TEST_LOG !== "1";

/* THE CHAIN */

interface Meta {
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
class SvmChain implements ChainIO {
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

  async now() {
    return Number(this.svm.getClock().unixTimestamp);
  }

  /** A node that serves no `getProgramAccounts` (the hosted fork's): reads go through the keeper's fallbacks. */
  unserved = false;
  /** The addresses the last read's series fallback named. */
  lastSeriesCandidates: string[] = [];

  /**
   * `getProgramAccounts` over every account the test knows (the chain's and those it made). On an `unserved` node,
   * over the fallback's candidates instead: the addresses it names, or for a history (LiteSVM keeps none) every
   * account the test knows.
   */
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

  /**
   * The vault's instructions name more accounts than a packet holds without a lookup table, on LiteSVM as on mainnet
   * (where `RpcChain` keeps one). Here the table is written straight into the chain, every account it needs in it.
   */
  private readonly tableKey = Keypair.generate().publicKey;
  private readonly addresses: PublicKey[] = [];

  private table(ixs: TransactionInstruction[]): AddressLookupTableAccount {
    const before = this.addresses.length;
    for (const key of ixs.flatMap((ix) => ix.keys.filter((m) => !m.isSigner).map((m) => m.pubkey))) {
      if (!this.addresses.some((a) => a.equals(key))) this.addresses.push(key);
    }
    if (this.addresses.length !== before || !this.svm.getAccount(this.tableKey)) {
      // `LookupTableMeta`: type 1, never deactivated, extended at slot 0, no authority; the addresses from byte 56.
      const data = Buffer.alloc(56 + 32 * this.addresses.length);
      data.writeUInt32LE(1, 0);
      data.writeBigUInt64LE(2n ** 64n - 1n, 4);
      this.addresses.forEach((a, i) => a.toBuffer().copy(data, 56 + 32 * i));
      this.svm.setAccount(this.tableKey, { owner: AddressLookupTableProgram.programId, lamports: 1_000_000_000, executable: false, data, rentEpoch: 0 });
    }
    return new AddressLookupTableAccount({ key: this.tableKey, state: AddressLookupTableAccount.deserialize(this.svm.getAccount(this.tableKey)!.data) });
  }

  tx(ixs: TransactionInstruction[], signer: Keypair): VersionedTransaction {
    const instructions = [...budget(), ...ixs];
    const message = new TransactionMessage({ payerKey: signer.publicKey, recentBlockhash: this.svm.latestBlockhash(), instructions }).compileToV0Message([this.table(instructions)]);
    const tx = new VersionedTransaction(message);
    tx.sign([signer]);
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
    this.svm.sendTransaction(tx); // throws with the program's logs if it fails
    this.svm.expireBlockhash();
    return anchor.utils.bytes.bs58.encode(tx.signatures[0]);
  }
}

interface World {
  svm: KitLiteSVM;
  io: SvmChain;
  meta: Meta;
  keeper: Keypair;
  operator: Keypair;
  programs: Programs;
  operatorOptions: anchor.Program;
  index: TraderIndex;
  derive: DeriveStandIn;
  spec: VaultSpec;
  /** Time passes: every price is posted again, the operator marks every series (unless `marks` is false). */
  advance(secs: number, marks?: boolean): Promise<void>;
  /** The vault admin's `update_gamma_vault`, written into the vault's account. */
  setParams(change: Record<string, bigint | number>): Promise<void>;
  /** The operator settles a series at the venue's spot (the first Pyth update after expiry). */
  settle(series: PublicKey): Promise<void>;
  /** ETH moves on Pyth (the venue's spot) and on Derive. */
  moveSpot(usd: number): Promise<void>;
  postMarks(): Promise<void>;
  /** The keeper on the ETH vault, signing with `signer`, its strategy changed by `strategy`; one tick per call. */
  keeperFor(signer?: Keypair, strategy?: Partial<Strategy>): { tick(): Promise<VaultReport> };
  read(): Promise<VaultState>;
  sendAs(signer: Keypair, ixs: TransactionInstruction[]): void;
}

function load(): World {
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

  // The test's keeper and operator stand in for the world's: the vault program's `Config.keeper` (after its admin) and
  // the venue's `Config.operator` (after its admin and pending admin).
  const keeper = svm.funded();
  const operator = svm.funded();
  const programs: Programs = { vault: programAs(io.conn, keeper, VAULT_NAME), options: programAs(io.conn, keeper, OPTIONS_NAME) };
  const replace = (account: PublicKey, at: number, expected: string, by: PublicKey) => {
    const info = svm.getAccount(account)!;
    const data = Buffer.from(info.data);
    assert.equal(new PublicKey(data.subarray(at, at + 32)).toBase58(), expected);
    by.toBuffer().copy(data, at);
    svm.setAccount(account, { ...info, data });
  };
  replace(configPda(programs.vault.programId), 8 + 32, meta.keeper, keeper.publicKey);
  replace(OPTIONS_VENUE, 8 + 64, meta.operator, operator.publicKey);
  const operatorOptions = programAs(io.conn, operator, OPTIONS_NAME);
  const index: TraderIndex = { globalTraderIndex: meta.globalTraderIndex.map((k) => new PublicKey(k)), activeTraderBuffer: meta.activeTraderBuffer.map((k) => new PublicKey(k)) };
  const now = () => Number(svm.getClock().unixTimestamp);
  const derive = new DeriveStandIn(meta.spot, meta.strikes, () => [meta.expiry], now);
  const spec: VaultSpec = { symbol: "ETH", assetMint: new PublicKey(meta.assetMint), currency: "ETH", strategy: { ...TEST_STRATEGY } };
  const pyth = pythFeedAccount(meta.feed);

  const sendAs = (signer: Keypair, ixs: TransactionInstruction[]) => {
    svm.sendTransaction(io.tx(ixs, signer));
    svm.expireBlockhash();
  };
  const postPyth = () => {
    const info = svm.getAccount(pyth)!;
    const data = Buffer.from(info.data);
    const price = BigInt(Math.round(derive.spot * 1e8));
    data.writeBigInt64LE(price, PRICE_OFFSET);
    data.writeBigUInt64LE(price / 10_000n, CONF_OFFSET);
    data.writeBigInt64LE(BigInt(now()), PUBLISH_TIME_OFFSET);
    data.writeBigInt64LE(BigInt(now() - 1), PREV_PUBLISH_TIME_OFFSET);
    data.writeBigInt64LE(price, EMA_PRICE_OFFSET);
    data.writeBigUInt64LE(price / 10_000n, EMA_CONF_OFFSET);
    svm.setAccount(pyth, { ...info, data });
  };
  const postMarks = async () => {
    for (const [i, key] of meta.series.entries()) {
      const mark = BigInt(Math.max(1, Math.round(derive.quote(meta.expiry, meta.strikes[i]).mark * 1e6)));
      const ix = await operatorOptions.methods.postMark(new anchor.BN(mark.toString())).accountsPartial({ operator: operator.publicKey, config: OPTIONS_VENUE, series: new PublicKey(key) } as any).instruction();
      sendAs(operator, [ix]);
    }
  };
  const world: World = {
    svm,
    io,
    meta,
    keeper,
    operator,
    programs,
    operatorOptions,
    index,
    derive,
    spec,
    async advance(secs: number, marks = true) {
      const c = svm.getClock();
      c.unixTimestamp += BigInt(secs);
      c.slot += 1n;
      svm.setClock(c);
      svm.expireBlockhash();
      postPyth();
      if (marks) await postMarks();
    },
    async setParams(change) {
      const vaultKey = new PublicKey(meta.gammaVault);
      const info = svm.getAccount(vaultKey)!;
      const raw: any = programs.vault.coder.accounts.decode("gammaVault", Buffer.from(info.data));
      for (const [k, v] of Object.entries(change)) raw.params[k] = typeof v === "bigint" ? new anchor.BN(v.toString()) : v;
      const encoded = await programs.vault.coder.accounts.encode("gammaVault", raw);
      const data = Buffer.alloc(info.data.length);
      encoded.copy(data);
      svm.setAccount(vaultKey, { ...info, data });
    },
    async settle(series: PublicKey) {
      const price = new anchor.BN(Math.round(derive.spot * 1e6).toString());
      const ix = await operatorOptions.methods.settleSeries(price).accountsPartial({ caller: operator.publicKey, config: OPTIONS_VENUE, series, priceUpdate: pyth } as any).instruction();
      sendAs(operator, [ix]);
    },
    async moveSpot(price: number) {
      derive.spot = price;
      postPyth();
      await postMarks();
    },
    postMarks,
    keeperFor(signer = keeper, strategy = {}) {
      const own: VaultSpec = { ...spec, strategy: { ...spec.strategy, ...strategy } };
      // The feed refreshes on the chain's clock, so each tick sees the stand-in's market as the test last set it.
      const bot = new Keeper({ io, programs, keeper: signer, index, market: derive, vaults: [own], send: true, log: (line) => quiet || console.log(`    ${line}`), clock: now, feed: { candleRefreshSecs: 0, feeRefreshSecs: 0 } });
      return { tick: () => bot.tickVault(own) };
    },
    read() {
      return new Keeper({ io, programs, keeper, index, market: derive, vaults: [spec], send: false }).read(spec);
    },
    sendAs,
  };
  postPyth();
  return world;
}

/* WHAT THE TESTS LOOK AT */

const sent = (r: VaultReport) => r.steps.filter((s) => s.status === "sent").map((s) => s.action.kind);
const refused = (r: VaultReport) => r.steps.filter((s) => s.status === "refused").map((s) => `${s.action.kind}: ${s.error}`);
const noted = (r: VaultReport, pattern: RegExp) => assert.ok(r.notes.some((n) => pattern.test(n)), `a note matching ${pattern}, in:\n${r.notes.join("\n")}`);

function ledger(step: string, st: VaultState) {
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
function withinCaps(st: VaultState) {
  const c = capital(st);
  assert.ok(typeof c !== "string", `the vault values itself (${c})`);
  assert.ok(c.written + c.writing <= st.vault.params.maxCalls, "calls within max_calls");
  assert.ok(st.perp!.positionLots >= 0n, "the long never turns short");
  assert.ok(st.perp!.positionLots <= contractsToLots(c.written, st.vault.baseLotDecimals), "the long within the calls written");
  assert.ok(c.series.length <= MAX_GAMMA_SERIES, "at most the vault's series cap");
}

/** The operator's fill of the vault's resting order: its hedge on Derive at the bid less the fee, or the ask plus it. */
async function fill(w: World, kind: "openShort" | "closeShort") {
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
async function writeByHand(w: World, strike: number, amount: bigint) {
  const st = await w.read();
  const s = [...st.series.values()].find((x) => usd(x.strike) === strike && !x.settled)!;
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

/* THE KEEPER'S OWN PIECES */

test("the keeper restates no program bound: its constants are the programs' own, from their IDLs and idl/bounds.json", () => {
  assert.equal(MAX_INTENTS, positionSlots("intents"));
  assert.equal(MAX_LEGS, positionSlots("legs"));
  assert.equal(MAX_INTENTS, 4);
  assert.equal(MAX_LEGS, 8);
  assert.equal(MAX_GAMMA_SERIES, 2, "the vault's series cap; the chain test below finds the program refusing a third");
});

test("a keeper that only plans sends nothing, its lookup table neither", async () => {
  const sentTxs: unknown[] = [];
  const conn = {
    getLatestBlockhash: async () => ({ blockhash: Keypair.generate().publicKey.toBase58(), lastValidBlockHeight: 0 }),
    getSlot: async () => 100,
    getAddressLookupTable: async () => ({ value: null }),
    sendTransaction: async (tx: unknown) => {
      sentTxs.push(tx);
      return "sent";
    },
    simulateTransaction: async () => ({ value: { err: null, logs: [] } }),
  } as unknown as Connection;
  const signer = Keypair.generate();
  // An instruction naming 40 accounts: too large for a packet without a lookup table.
  const big = new TransactionInstruction({ programId: Keypair.generate().publicKey, keys: Array.from({ length: 40 }, () => ({ pubkey: Keypair.generate().publicKey, isSigner: false, isWritable: true })), data: Buffer.alloc(8) });
  const planner = new RpcChain(conn, 0, undefined, false);
  const sim = await planner.simulate([big], signer);
  assert.equal(sim.ok, false);
  assert.match(programError(sim), /not simulated: too large without the keeper's lookup table/);
  await assert.rejects(planner.send([big], signer), /sends nothing/);
  assert.equal(sentTxs.length, 0, "no table created, nothing sent");
  const small = new TransactionInstruction({ programId: Keypair.generate().publicKey, keys: [], data: Buffer.alloc(8) });
  assert.equal((await planner.simulate([small], signer)).ok, true);
  assert.equal(sentTxs.length, 0);
});

/* END TO END */

test("a week of the keeper: it settles, pays the queue, writes the call that pays most on its capital, hedges, buys back in a rally and rolls", async () => {
  const w = load();
  await w.postMarks();
  const keeper = w.keeperFor();
  const start = await w.read();
  ledger("the chain as the keeper finds it", start);
  assert.equal(start.position.legs.length, 1, "last week's leg waits for settle_position");
  assert.equal(start.requests.length, 1, "Bob's request is queued");
  const bob = new PublicKey(w.meta.queued.user);
  const bobUsdc = getAssociatedTokenAddressSync(start.config.usdcMint, bob, true);
  const usdcOf = (key: PublicKey) => (w.svm.getAccount(key)!.data.length ? Buffer.from(w.svm.getAccount(key)!.data).readBigUInt64LE(64) : 0n);
  const bobBefore = usdcOf(bobUsdc);

  // Tick 1: ETH at $3,500, Derive's IV 60% (bid 58%), ETH realized 45%: the forecast to expiry is 47.25% (45% and the
  // 5% buffer), so the bid pays 10.75 points of volatility over it. Housekeeping, then a write.
  let r = await keeper.tick();
  assert.deepEqual(refused(r), [], "the chain accepted everything the keeper planned");
  assert.deepEqual(sent(r), ["settle", "claim", "write"]);
  let st = await w.read();
  ledger("after tick 1", st);
  assert.ok(!st.position.legs.some((l) => l.series.toBase58() === w.meta.settledSeries), "last week's leg is settled");
  assert.equal(st.requests.length, 0, "Bob's request is paid in full");
  assert.ok(usdcOf(bobUsdc) > bobBefore, "Bob has his USDC");
  const write = st.position.intents.find((i) => i.kind === "openShort")!;
  const chosen = st.series.get(write.series.toBase58())!;
  const reason = r.steps.find((s) => s.action.kind === "write")!.action.reason;
  // Of the strikes in the vault's 5% to 25% band ($3,700 to $4,300), $3,700 has the most vega, so the most edge per
  // call, on about the same capital (40% of spot behind each call): the best return per day.
  assert.equal(usd(chosen.strike), 3_700, reason);
  assert.match(reason, /bid IV 58\.0% against the forecast 47\.3%/);
  assert.match(reason, /the best of \d+ that pay/);
  const p = st.vault.params;
  const spot = st.spot!.usdc;
  assert.ok(write.escrowed >= perContract(bpsOf(spot, p.callCollateralBps), write.amount), "40% of spot behind each call");
  assert.ok(write.limit >= perContract(bpsOf(spot, p.minPremiumBps), write.amount), "at least the vault's premium floor");
  const q = w.derive.quote(chosen.expiry, 3_700);
  const proceeds = q.bid * usd(write.amount) - deriveFee(w.derive.fees, q.index, q.bid, usd(write.amount));
  assert.ok(write.limit <= BigInt(Math.round(proceeds * 1e6)) - spread(st.venue.limits, write.amount), "asks no more than Derive's bid pays after its fee and the venue's spread");
  withinCaps(st);

  // The operator sells the calls on Derive at its bid; the vault is paid that less Derive's fee and the spread.
  const idleBefore = st.idle;
  const filled = await fill(w, "openShort");
  st = await w.read();
  const premium = filled.hedge - spread(st.venue.limits, filled.intent.amount);
  assert.equal(st.idle, idleBefore + premium, "the premium lands in idle USDC");
  assert.ok(premium >= write.limit, "at least what the keeper asked");

  // Tick 2: the long perp at the calls' delta, margin moved into Phoenix first.
  await w.advance(2);
  r = await keeper.tick();
  assert.deepEqual(refused(r), []);
  assert.deepEqual(sent(r).slice(0, 2), ["moveMargin", "hedge"]);
  st = await w.read();
  ledger("after tick 2", st);
  const calls = st.position.legs[0].amount;
  const target = contractsToLots(BigInt(Math.floor(usd(calls) * q.delta * 1e6)), st.vault.baseLotDecimals);
  const lots = st.perp!.positionLots;
  assert.ok(lots > 0n && lots <= target, `the long ${lots} lots is at most the calls' delta (${target} lots)`);
  assert.ok(Number(target - lots) <= Number(target) * 0.2 + 1, "and within the strategy's band of it");
  const held = notional(lots, st.perp!.markTicks, st.vault.tickSize);
  assert.ok(st.perp!.effective * 10_000n >= held * p.marginBps, "Phoenix holds at least the vault's margin floor");
  assert.match(r.book ?? "", /book: [\d.]+ calls short, delta/, "the keeper logs its book's greeks");
  withinCaps(st);

  // Tick 3: nothing changed, nothing to do.
  await w.advance(2);
  r = await keeper.tick();
  assert.deepEqual(sent(r), [], "an unchanged market sends nothing");

  // ETH rallies 10% to $3,850: the $3,700 calls are in the money at 0.7 delta. The keeper buys them back (within its
  // band over the venue's mark and the collateral behind them, Derive's ask and fee inside both) and holds the long
  // while the buy-back rests.
  await w.advance(2);
  await w.moveSpot(3_850);
  r = await keeper.tick();
  assert.deepEqual(refused(r), []);
  assert.deepEqual(sent(r), ["cover"]);
  assert.match(r.steps[0].action.reason, /Derive's delta 0\.\d+ reached 0\.65/);
  st = await w.read();
  ledger("after tick 4", st);
  const cover = st.position.intents.find((i) => i.kind === "closeShort")!;
  assert.equal(cover.amount, calls, "every call is being bought back");
  assert.equal(st.perp!.positionLots, lots, "the long is held while the buy-back rests");

  // The operator buys the calls on Derive at its ask plus its fee; the vault pays that and the spread.
  const covered = await fill(w, "closeShort");
  st = await w.read();
  assert.equal(st.position.legs.length, 0, "the calls are closed");

  // Tick 5: no calls, so the long goes; the vault writes again 5% to 25% above the new spot.
  await w.advance(2);
  r = await keeper.tick();
  assert.deepEqual(refused(r), []);
  assert.deepEqual(sent(r), ["hedge", "write"]);
  st = await w.read();
  ledger("after tick 5", st);
  assert.equal(st.perp!.positionLots, 0n, "the long is sold with the calls gone");
  const next = st.series.get(st.position.intents.find((i) => i.kind === "openShort")!.series.toBase58())!;
  assert.equal(usd(next.strike), 4_100, "the $4,100 call: the nearest strike 5% over $3,850");
  withinCaps(st);
  if (!quiet) console.log(`  bought back at ${covered.price.toFixed(2)} plus ${money(BigInt(Math.round(covered.fee * 1e6)))} of Derive's fee; rolled to $4,100`);

  // Tick 6: the $4,100 calls are filled; the long follows them, on the margin already in Phoenix.
  await w.advance(2);
  await fill(w, "openShort");
  r = await keeper.tick();
  assert.deepEqual(refused(r), []);
  assert.equal(sent(r)[0], "hedge");
  st = await w.read();
  ledger("after tick 6", st);
  assert.ok(st.perp!.positionLots > 0n, "the long is back for the new calls");
  const backed = notional(st.perp!.positionLots, st.perp!.markTicks, st.vault.tickSize);
  assert.ok(st.perp!.effective * 10_000n >= backed * p.marginBps, "the margin left in Phoenix keeps the vault's floor behind it");
  withinCaps(st);
});

test("volatility is sold only when the market overpays for it: realized over implied writes nothing, and a call whose edge flipped is bought back", async () => {
  const w = load();
  await w.postMarks();
  const keeper = w.keeperFor();

  // ETH realizing 70% against Derive's 60%: a seller would pay out more than the premium. No write.
  w.derive.rv = 0.7;
  let r = await keeper.tick();
  assert.deepEqual(refused(r), []);
  assert.deepEqual(sent(r), ["settle", "claim"]);
  noted(r, /nothing pays: .* bid IV 58\.0% is not 5\.0% over the forecast 73\.5%/);

  // Realized falls to 45%: the bid pays over it, the keeper writes and hedges.
  w.derive.rv = 0.45;
  await w.advance(2);
  r = await keeper.tick();
  assert.deepEqual(sent(r), ["write"]);
  await fill(w, "openShort");
  await w.advance(2);
  r = await keeper.tick();
  assert.deepEqual(sent(r).slice(0, 2), ["moveMargin", "hedge"]);
  let st = await w.read();
  const calls = st.position.legs[0].amount;

  // Realized runs at 85% while Derive still prices 60%: each call is worth $95 at the forecast, and Derive sells it
  // back for under $50. Staying short expects to lose the difference. But Derive's ask is two points over its mark,
  // and with its fee the buy-back costs more than the launch caps let the vault pay (5% over the venue's mark): the
  // operator could not fill it, so the keeper sends nothing and says why.
  w.derive.rv = 0.85;
  await w.advance(2);
  r = await keeper.tick();
  assert.deepEqual(sent(r), []);
  noted(r, /staying short expects to lose \$[\d.,]+, but buying back costs \$[\d.,]+ on Derive with its fee, more than the vault may pay/);

  // The admin widens the band to 15% (`update_gamma_vault`; the program allows up to 20%): the keeper buys them back,
  // at a delta far under its danger line. The long it held for them is sold once they are gone.
  await w.setParams({ optionBandBps: 1_500 });
  await w.advance(2);
  r = await keeper.tick();
  assert.deepEqual(refused(r), []);
  assert.deepEqual(sent(r), ["cover"]);
  const reason = r.steps[0].action.reason;
  assert.match(reason, /buying back costs \$[\d.]+ a call \(ask IV 62\.0%\) against \$[\d.]+ at the forecast 89\.3%: staying short expects to lose/);
  st = await w.read();
  assert.equal(st.position.intents.find((i) => i.kind === "closeShort")!.amount, calls, "all of them");
  noted(r, /nothing pays/);
  await fill(w, "closeShort");
  await w.advance(2);
  r = await keeper.tick();
  assert.deepEqual(sent(r)[0], "hedge", "the long goes with the calls");
  st = await w.read();
  assert.equal(st.perp!.positionLots, 0n);
  assert.equal(st.position.legs.length, 0);
});

test("a live test's switches, on a node without getProgramAccounts: ignoreGates writes against the forecast and buys nothing back on it; windDown closes the calls, the perp and its margin", async () => {
  const w = load();
  // The hosted fork's node: series are read at the addresses of Derive's listings, requests from the vault's history.
  w.io.unserved = true;
  await w.postMarks();

  // ETH realizing 85% against Derive's 60%: the production keeper writes nothing (the test above). With its gates
  // ignored it writes the call with the best return on capital anyway, and says what it ignored.
  w.derive.rv = 0.85;
  const testing = w.keeperFor(undefined, { ignoreGates: true });
  let r = await testing.tick();
  assert.deepEqual(refused(r), []);
  assert.deepEqual(sent(r), ["settle", "claim", "write"]);
  noted(r, /ignored \(ignoreGates\): .* fails: bid IV 58\.0% is not 5\.0% over the forecast/);
  assert.match(r.steps[2].action.reason, /the best return on capital, its gates ignored/);
  assert.ok(
    w.meta.series.every((k) => w.io.lastSeriesCandidates.includes(k)),
    "the series' addresses, derived from Derive's listings, are the venue's own",
  );
  await fill(w, "openShort");
  await w.advance(2);
  r = await testing.tick();
  assert.deepEqual(sent(r).slice(0, 2), ["moveMargin", "hedge"]);
  // The forecast says buying back pays (the test above); with the gates ignored it buys nothing back on it.
  await w.advance(2);
  r = await testing.tick();
  assert.ok(!sent(r).includes("cover"), `no buy-back on the forecast: ${sent(r)}`);
  let st = await w.read();
  const calls = st.position.legs[0].amount;
  assert.ok(st.perp!.positionLots > 0n);

  // Wind down (with the band the cover needs against Derive's ask, as in the test above): every call bought back,
  // nothing written; then the long sold; then its margin back to idle.
  await w.setParams({ optionBandBps: 1_500 });
  const closing = w.keeperFor(undefined, { ignoreGates: true, windDown: true });
  await w.advance(2);
  r = await closing.tick();
  assert.deepEqual(refused(r), []);
  assert.deepEqual(sent(r), ["cover"]);
  assert.match(r.steps[0].action.reason, /winding down \(the strategy's windDown\): every call is bought back/);
  noted(r, /winding down \(the strategy's windDown\): no writes/);
  st = await w.read();
  assert.equal(st.position.intents.find((i) => i.kind === "closeShort")!.amount, calls, "all of them");
  await fill(w, "closeShort");
  await w.advance(2);
  r = await closing.tick();
  assert.deepEqual(sent(r), ["hedge"], "the long goes with the calls");
  await w.advance(2);
  r = await closing.tick();
  assert.deepEqual(sent(r), ["moveMargin"], "then the margin behind it");
  st = await w.read();
  assert.equal(st.position.legs.length, 0);
  assert.equal(st.perp!.positionLots, 0n);
  assert.equal(st.perp!.equity, 0n, "nothing left on Phoenix, not a cent: the queue is paid from idle alone");
  const c = capital(st);
  assert.ok(typeof c !== "string" && c.exit === st.idle, "the vault's value is its idle USDC");
  await w.advance(2);
  r = await closing.tick();
  assert.deepEqual(sent(r), [], "and then nothing");
});

test("no writes into a stressed market: realized volatility spiking over the month's, or a jump within the hour, even when the bid pays", async () => {
  const w = load();
  await w.postMarks();
  const keeper = w.keeperFor();

  // The last three days at 90% after a month at 45%, and Derive pricing 100%: rich on paper, but volatility clusters
  // and the seller would be selling yesterday's calm.
  w.derive.iv = 1.0;
  w.derive.rvRecent = 0.9;
  let r = await keeper.tick();
  assert.deepEqual(sent(r), ["settle", "claim"]);
  noted(r, /write: no writes: stress: realized 90\.0% over the last days against \d+\.\d% over the month/);

  // Calm again, but ETH moved 2% in the last 15 minutes: 8 of the month's 15-minute deviations. IV has not caught up.
  w.derive.rvRecent = undefined;
  w.derive.jump = 0.02;
  await w.advance(2);
  r = await keeper.tick();
  assert.deepEqual(sent(r), []);
  noted(r, /write: no writes: a jump: a [\d.]+σ 15-minute move within the hour \(limit 4σ\)/);

  // The jump an hour behind it: the keeper writes.
  w.derive.jump = 0;
  await w.advance(2);
  r = await keeper.tick();
  assert.deepEqual(refused(r), []);
  assert.deepEqual(sent(r), ["write"]);
});

test("the keeper defends its calls: collateral topped up before maintenance, none added past what is behind them, and calls worth pennies left to expire when Derive's fee is past the vault's band", async () => {
  const w = load();
  await w.postMarks();
  // Never a buy-back on delta or on the edge, no perp: the collateral rules alone; half the book written, idle left to
  // defend with.
  const keeper = w.keeperFor(w.keeper, { closeDelta: Infinity, coverEdgeBps: 9_999, hedgeRatio: 0, utilizationBps: 5_000 });
  let r = await keeper.tick();
  assert.deepEqual(sent(r), ["settle", "claim", "write"]);
  await fill(w, "openShort");
  let st = await w.read();
  const leg = st.position.legs[0];
  const key = leg.series.toBase58();
  const l = st.venue.limits;
  ledger("the $3,700 calls written", st);

  // ETH at $5,000: each call is $1,300 in the money, its collateral under the venue's maintenance line plus the
  // strategy's buffer. The keeper adds idle USDC back to the venue's initial level, before anyone may liquidate it.
  await w.advance(2);
  await w.moveSpot(5_000);
  r = await keeper.tick();
  assert.deepEqual(refused(r), []);
  assert.deepEqual(sent(r), ["addCollateral"]);
  st = await w.read();
  ledger("ETH at $5,000: topped up", st);
  const topped = st.position.legs[0].collateral;
  const initial = perContract(fairValue(st.series.get(key)!, st.spot!.usdc, st.now, l) + bpsOf(st.spot!.usdc, l.shortInitialBps), leg.amount);
  assert.ok(topped > leg.collateral, "collateral added");
  assert.equal(topped, initial, `back to the venue's initial level, ${money(initial)}`);
  assert.ok(st.idle > 0n, "out of idle USDC the vault had to spare");

  // ETH at $6,500: each call owes $2,800, more than everything behind it. The venue would take whatever is added, so
  // the keeper adds nothing, and the vault refuses it whoever asks (BeyondCollateral).
  await w.advance(2);
  await w.moveSpot(6_500);
  r = await keeper.tick();
  assert.deepEqual(sent(r), []);
  noted(r, /past everything behind it: no top-up/);
  st = await w.read();
  const add = { kind: "addCollateral" as const, series: leg.series, amount: 1_000_000n, reason: "by hand" };
  const sim = await w.io.simulate([await instructionFor(add, w.programs, w.index, w.keeper.publicKey, st)], w.keeper);
  assert.equal(programError(sim), "BeyondCollateral");

  // ETH falls to $2,900: the calls are worth pennies with a week to run, and the keeper would buy them back to free
  // their collateral. But Derive charges $0.50 a trade whatever its size, more than the vault's band over a mark of
  // pennies: the operator could not fill it. The keeper leaves them to expire.
  await w.advance(2);
  await w.moveSpot(2_900);
  r = await keeper.tick();
  assert.deepEqual(sent(r), []);
  noted(r, /take the profit, free the collateral, but buying back costs \$[\d.]+ on Derive with its fee, more than the vault may pay/);

  // They expire out of the money; the operator settles the series at the first price after expiry, and the keeper
  // settles the vault's leg: all of the collateral comes back.
  await w.advance(w.meta.expiry - (await w.io.now()), false);
  await w.settle(leg.series);
  const idleBefore = (await w.read()).idle;
  r = await keeper.tick();
  assert.deepEqual(refused(r), []);
  assert.equal(sent(r)[0], "settle");
  assert.match(r.steps[0].action.reason, /settled at \$2,900: [\d.]+ calls owe \$0/);
  st = await w.read();
  ledger("expired and settled", st);
  assert.equal(st.position.legs.length, 0, "the calls are gone");
  assert.equal(st.idle, idleBefore + topped, "every dollar behind them is back in idle USDC");
});

test("no Derive, no writes: the keeper settles and pays the queue without a market, writes nothing under its IV floor, and a stranger's key moves nothing it may not", async () => {
  const w = load();
  await w.postMarks();

  // A key that is not the vault's keeper: what anyone may do goes through, the rest is left alone.
  const stranger = w.svm.funded();
  w.derive.down = true;
  let r = await w.keeperFor(stranger).tick();
  assert.deepEqual(sent(r), ["settle", "claim"], "settling a leg and paying the queue are open to anyone");
  noted(r, /Derive: .*fetch failed/);
  noted(r, /no writes without a volatility forecast/);

  // Derive back, its IV under the strategy's floor: nothing worth selling.
  w.derive.down = false;
  w.derive.iv = 0.25;
  w.derive.rv = 0.15;
  await w.advance(2);
  r = await w.keeperFor().tick();
  assert.deepEqual(sent(r), []);
  noted(r, /IV 25\.0% is under 30%/);

  // The stranger again, with something to write: skipped before it is ever simulated.
  w.derive.iv = 0.6;
  w.derive.rv = 0.45;
  await w.advance(2);
  r = await w.keeperFor(stranger).tick();
  assert.deepEqual(r.steps.map((s) => `${s.action.kind} ${s.status}`), ["write skipped"]);
  assert.match(r.steps[0].error!, /is not the vault's keeper/);
});

test("the caps are the chain's: the keeper sizes within max_calls and the series cap, and the chain refuses past them whoever sends it", async () => {
  const w = load();
  await w.postMarks();
  // The admin's caps, set lower: at most 5 calls (written into the vault's account here, as `update_gamma_vault` would).
  await w.setParams({ maxCalls: 5_000_000n });

  let r = await w.keeperFor().tick();
  assert.deepEqual(refused(r), []);
  let st = await w.read();
  const write = st.position.intents.find((i) => i.kind === "openShort")!;
  assert.equal(write.amount, 5_000_000n, "the keeper writes up to the cap and no further");

  // One contract more, by hand, with the keeper's key: the vault refuses it.
  const over = await writeByHand(w, 3_800, 1_000_000n);
  assert.equal(programError(await w.io.simulate([over.ix], w.keeper)), "TooManyCalls");

  // The series cap: with the $3,700 calls filled and one $3,800 call written by hand, a third series is refused...
  await fill(w, "openShort");
  await w.setParams({ maxCalls: 1_000_000_000n });
  await w.advance(2);
  w.sendAs(w.keeper, [(await writeByHand(w, 3_800, 1_000_000n)).ix]);
  await fill(w, "openShort");
  const third = await writeByHand(w, 3_900, 1_000_000n);
  assert.equal(third.st.position.legs.length, MAX_GAMMA_SERIES);
  assert.equal(programError(await w.io.simulate([third.ix], w.keeper)), "TooManySeries");

  // ... and the keeper, adding to its book, writes only into the series it holds.
  await w.advance(2);
  r = await w.keeperFor().tick();
  assert.deepEqual(refused(r), []);
  st = await w.read();
  const more = st.position.intents.find((i) => i.kind === "openShort");
  if (more) assert.ok([3_700, 3_800].includes(usd(st.series.get(more.series.toBase58())!.strike)), "a series the vault already holds");
  withinCaps(st);
});
