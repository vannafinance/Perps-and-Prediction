/**
 * The gamma vaults' keeper bot (`src/gamma/keeper`), end to end on the real programs.
 *
 * The chain is `tests/basis_vault`'s gamma world a week into the ETH vault's life (`gamma/chain.rs`): Phoenix, Ember
 * and Hawkeye from mainnet with a maker quoting ETH, Vanna's options venue, the vault program and Vanna's core;
 * Alice and Bob in the ETH vault, last week's calls settled out of the money and waiting for `settle_position`, a
 * quarter of Bob's shares queued, and this week's ETH calls listed. The test takes over the vault program's keeper and
 * the venue's operator with keys of its own.
 *
 * Derive is a stand-in serving quotes from Black-76 at the test's spot and IV (bid 4% under, ask 4% over), as
 * Derive's `public/get_tickers` would. The test plays the venue's operator from those quotes: it marks every series
 * at Derive's mark and fills the vault's orders at Derive's bid (writes) and ask (buy-backs), as the operator's bot
 * does after its hedge on Derive.
 *
 * Every keeper action is simulated by the keeper before it is sent; the tests check that none the keeper planned was
 * refused, and that the chain refuses what goes past the vault's caps whoever sends it.
 *
 *   npm test   (needs the programs built (target/deploy), their IDLs (target/idl), and the chain:
 *               cd tests/basis_vault && cargo test --test gamma chain)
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
import { agentAs, CONF_OFFSET, EMA_CONF_OFFSET, EMA_PRICE_OFFSET, PREV_PUBLISH_TIME_OFFSET, PRICE_OFFSET, PUBLISH_TIME_OFFSET, pythFeedAccount, REPO_DIR } from "../src/lib/chain";
import { VAULT_NAME } from "../src/basis/deploy";
import { loadGammaConfig, OPTIONS_VENUE } from "../src/gamma/deploy";
import { instructionFor } from "../src/gamma/keeper/actions";
import { checkStrategy, loadKeeperConfig, vaultSpecs } from "../src/gamma/keeper/config";
import { budget, ChainIO, programError, RpcChain, Simulation } from "../src/gamma/keeper/io";
import { Keeper, VaultReport, VaultSpec } from "../src/gamma/keeper/keeper";
import { black76Call, instrumentName, MarketData, OptionQuote, parseTicker } from "../src/gamma/keeper/market";
import { contractsToLots, notional, TraderIndex } from "../src/gamma/keeper/phoenix";
import { Programs, VaultState } from "../src/gamma/keeper/state";
import { capital, DEFAULT_STRATEGY, MAX_GAMMA_SERIES, MAX_INTENTS, MAX_LEGS, REBALANCE_WINDOW_SECONDS, Strategy } from "../src/gamma/keeper/strategy";
import { bpsOf, fairValue, perContract, perContractUp, spread, SeriesView, valueCap } from "../src/gamma/keeper/venue";
import { KitLiteSVM } from "./litesvm-kit";

const CHAIN = path.join(REPO_DIR, "target", "basis-vault", "gamma-keeper-chain.json.gz");
const YEAR = 365 * 86_400;
const usd = (micro: bigint) => Number(micro) / 1e6;
const money = (micro: bigint) => `$${usd(micro).toLocaleString("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 2 })}`;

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

  /** `getProgramAccounts` over every account the test knows (the chain's and those it made). */
  async programAccounts(program: PublicKey, filters: GetProgramAccountsFilter[]) {
    const out: { pubkey: PublicKey; account: AccountInfo<Buffer> }[] = [];
    for (const key of this.known) {
      const pubkey = new PublicKey(key);
      const info = await this.conn.getAccountInfo(pubkey);
      if (!info || !info.owner.equals(program) || info.data.length === 0) continue;
      const pass = filters.every((f) => {
        if ("dataSize" in f) return info.data.length === f.dataSize;
        const bytes = Buffer.from(anchor.utils.bytes.bs58.decode(f.memcmp.bytes));
        return info.data.subarray(f.memcmp.offset, f.memcmp.offset + bytes.length).equals(bytes);
      });
      if (pass) out.push({ pubkey, account: info });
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
    this.svm.sendTransaction(tx);
    this.svm.expireBlockhash();
    return anchor.utils.bytes.bs58.encode(tx.signatures[0]);
  }
}

/** Derive's chain from Black-76 at the test's spot and IV: what `public/get_tickers` would serve. */
class DeriveStandIn implements MarketData {
  spot: number;
  iv = 0.6;
  down = false;
  constructor(
    spot: number,
    private readonly strikes: number[],
    private readonly now: () => number,
  ) {
    this.spot = spot;
  }

  quote(expiry: number, strike: number): OptionQuote {
    const years = Math.max(0, expiry - this.now()) / YEAR;
    const { value, delta } = black76Call(this.spot, strike, this.iv, years);
    const t = { b: (value * 0.96).toFixed(4), a: (value * 1.04).toFixed(4), B: "100", A: "100", M: value.toFixed(4), I: this.spot.toString(), option_pricing: { d: delta.toFixed(5), i: this.iv.toString(), f: this.spot.toString() } };
    return parseTicker(instrumentName("ETH", expiry, BigInt(Math.round(strike * 1e6)), true), t);
  }

  async chain(currency: string, expiry: number): Promise<Map<string, OptionQuote>> {
    if (this.down) throw new Error("fetch failed");
    assert.equal(currency, "ETH");
    return new Map(this.strikes.map((k) => this.quote(expiry, k)).map((q) => [q.name, q]));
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
  /** Time passes: every price is posted again, the operator marks every series. */
  advance(secs: number): Promise<void>;
  /** ETH moves on Pyth (the venue's spot) and on Derive. */
  moveSpot(usd: number): Promise<void>;
  postMarks(): Promise<void>;
  /** The keeper bot on the ETH vault, signing with `signer`, its strategy changed by `strategy`; one tick per call. */
  keeperFor(signer?: Keypair, strategy?: Partial<Strategy>): { tick(): Promise<VaultReport> };
  read(): Promise<VaultState>;
  sendAs(signer: Keypair, ixs: TransactionInstruction[]): void;
}

function load(): World {
  if (!fs.existsSync(CHAIN)) throw new Error(`${path.relative(REPO_DIR, CHAIN)} is missing: write it with \`cargo test --test gamma chain\` in tests/basis_vault`);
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
  const programs: Programs = { vault: agentAs(io.conn, keeper, VAULT_NAME), options: agentAs(io.conn, keeper, "vanna_options") };
  const replace = (account: PublicKey, at: number, expected: string, by: PublicKey) => {
    const info = svm.getAccount(account)!;
    const data = Buffer.from(info.data);
    assert.equal(new PublicKey(data.subarray(at, at + 32)).toBase58(), expected);
    by.toBuffer().copy(data, at);
    svm.setAccount(account, { ...info, data });
  };
  const configKey = PublicKey.findProgramAddressSync([Buffer.from("config")], programs.vault.programId)[0];
  replace(configKey, 8 + 32, meta.keeper, keeper.publicKey);
  replace(OPTIONS_VENUE, 8 + 64, meta.operator, operator.publicKey);
  const operatorOptions = agentAs(io.conn, operator, "vanna_options");
  const index: TraderIndex = { globalTraderIndex: meta.globalTraderIndex.map((k) => new PublicKey(k)), activeTraderBuffer: meta.activeTraderBuffer.map((k) => new PublicKey(k)) };
  const now = () => Number(svm.getClock().unixTimestamp);
  const derive = new DeriveStandIn(meta.spot, meta.strikes, now);
  const spec: VaultSpec = { symbol: "ETH", assetMint: new PublicKey(meta.assetMint), currency: "ETH", strategy: { ...DEFAULT_STRATEGY } };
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
    async advance(secs: number) {
      const c = svm.getClock();
      c.unixTimestamp += BigInt(secs);
      c.slot += 1n;
      svm.setClock(c);
      svm.expireBlockhash();
      postPyth();
      await postMarks();
    },
    async moveSpot(price: number) {
      derive.spot = price;
      postPyth();
      await postMarks();
    },
    postMarks,
    keeperFor(signer = keeper, strategy = {}) {
      const own: VaultSpec = { ...spec, strategy: { ...spec.strategy, ...strategy } };
      const bot = new Keeper({ io, programs, keeper: signer, index, market: derive, vaults: [own], send: true, log: (line) => console.log(`    ${line}`) });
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

function ledger(step: string, st: VaultState) {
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
  assert.ok(c.series.length <= MAX_GAMMA_SERIES, "at most two series");
}

async function fill(w: World, kind: "openShort" | "closeShort") {
  const st = await w.read();
  const intent = st.position.intents.find((i) => i.kind === kind);
  assert.ok(intent, `a resting ${kind}`);
  const s = st.series.get(intent.series.toBase58())!;
  const q = w.derive.quote(s.expiry, usd(s.strike));
  // The operator's hedge on Derive: the calls sold at its bid, or bought at its ask.
  const hedge = BigInt(Math.round((kind === "openShort" ? q.bid : q.ask) * usd(intent.amount) * 1e6));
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
  return { hedge, intent, series: s };
}

/* THE KEEPER'S OWN PIECES */

test("the keeper restates no program bound that drifted: its constants are the programs' own", () => {
  const vaultState = fs.readFileSync(path.join(REPO_DIR, "programs", "vanna_hedging_vault", "src", "state.rs"), "utf8");
  const venueState = fs.readFileSync(path.join(REPO_DIR, "programs", "vanna_options", "src", "state.rs"), "utf8");
  const constant = (source: string, name: string) => Number(new RegExp(`pub const ${name}: \\w+ = ([\\d_]+);`).exec(source)![1].replace(/_/g, ""));
  assert.equal(MAX_GAMMA_SERIES, constant(vaultState, "MAX_GAMMA_SERIES"));
  assert.equal(REBALANCE_WINDOW_SECONDS, constant(vaultState, "REBALANCE_WINDOW_SECONDS"));
  assert.equal(MAX_INTENTS, constant(venueState, "MAX_INTENTS"));
  assert.equal(MAX_LEGS, constant(venueState, "MAX_LEGS"));
});

test("Derive's tickers read in both shapes, with Black-76's delta where Derive gives none", () => {
  const compact = parseTicker("ETH-20261211-3700-C", { b: "40.1", a: "42.3", B: "12", A: "9", M: "41.2", I: "3500", option_pricing: { d: "0.2650", i: "0.6", f: "3501" } });
  assert.deepEqual([compact.bid, compact.ask, compact.mark, compact.delta, compact.iv, compact.forward], [40.1, 42.3, 41.2, 0.265, 0.6, 3501]);
  const long = parseTicker("ETH-20261211-3700-C", { best_bid_price: "40", best_ask_price: "42", mark_price: "41", index_price: "3500", option_pricing: { iv: "0.6", forward_price: "3500" } }, 7 / 365);
  assert.ok(Math.abs(long.delta - black76Call(3500, 3700, 0.6, 7 / 365).delta) < 1e-12, "delta from Black-76");
  assert.ok(Math.abs(long.delta - 0.265) < 0.01, `a $3,700 call a week out at 60% is about 0.27 delta, not ${long.delta}`);
  assert.equal(instrumentName("ETH", 1_765_440_000, 3_700_000_000n, true), "ETH-20251211-3700-C");
  assert.equal(instrumentName("SOL", 1_765_440_000, 112_500_000n, false), "SOL-20251211-112.5-P");
});

test("the strategy settings are checked, and the keeper runs every vault the deploy config lists", () => {
  const cfg = loadKeeperConfig();
  const specs = vaultSpecs(cfg, loadGammaConfig());
  assert.deepEqual(specs.map((s) => s.symbol).sort(), ["BTC", "ETH", "SOL"]);
  const bad = (change: Partial<Strategy>) => () => checkStrategy("ETH", { ...DEFAULT_STRATEGY, ...change });
  assert.throws(bad({ targetDelta: 0.5 }), /deltas/);
  assert.throws(bad({ closeDelta: 0.35 }), /deltas/);
  assert.throws(bad({ hedgeRatio: 1.5 }), /hedgeRatio/);
  assert.throws(bad({ marginTargetBps: 500 }), /marginTargetBps/);
  assert.throws(bad({ utilizationBps: 12_000 }), /utilizationBps/);
  assert.throws(bad({ minWrite: 0.001 }), /minWrite/);
  assert.throws(() => checkStrategy("ETH", { ...DEFAULT_STRATEGY, typo: 1 } as any), /unknown settings typo/);
  assert.throws(() => vaultSpecs(cfg, loadGammaConfig(), "DOGE"), /no DOGE vault/);
});

test("the venue's arithmetic rounds as the venue rounds", () => {
  const limits = { spreadPerContract: 200_000n, shortInitialBps: 2_500n, shortMaintenanceBps: 1_500n } as any;
  assert.equal(spread(limits, 1n), 1n, "the spread rounds up");
  assert.equal(spread(limits, 1_500_000n), 300_000n);
  assert.equal(perContract(999_999n, 1n), 0n, "a price per contract rounds down");
  assert.equal(perContractUp(999_999n, 1n), 1n);
  const call = { isCall: true, strike: 3_700_000_000n } as SeriesView;
  assert.equal(valueCap(call, 3_500_000_000n, limits), bpsOf(3_500_000_000n, 1_000n), "out of the money: 10% of spot of time value at most");
  assert.equal(valueCap(call, 5_000_000_000n, limits), 1_300_000_000n + 500_000_000n);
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
  // A small one is simulated as usual.
  const small = new TransactionInstruction({ programId: Keypair.generate().publicKey, keys: [], data: Buffer.alloc(8) });
  assert.equal((await planner.simulate([small], signer)).ok, true);
  assert.equal(sentTxs.length, 0);
});

/* END TO END */

test("a week of the keeper on the real programs: it settles, pays the queue, writes at its delta, hedges, buys back in a rally and rolls", async () => {
  const w = load();
  await w.postMarks();
  // The buy-back at delta 0.65 (the default is 0.9): a 10% rally takes the calls to 0.7 within the week.
  const keeper = w.keeperFor(w.keeper, { closeDelta: 0.65 });
  const start = await w.read();
  ledger("the chain as the keeper finds it", start);
  assert.equal(start.position.legs.length, 1, "last week's leg waits for settle_position");
  assert.equal(start.requests.length, 1, "Bob's request is queued");
  const bob = new PublicKey(w.meta.queued.user);
  const bobUsdc = getAssociatedTokenAddressSync(start.config.usdcMint, bob, true);
  const usdcOf = (key: PublicKey) => w.svm.getAccount(key)!.data.length ? Buffer.from(w.svm.getAccount(key)!.data).readBigUInt64LE(64) : 0n;
  const bobBefore = usdcOf(bobUsdc);

  // Tick 1: housekeeping, then a write at the target delta.
  console.log("  tick 1: ETH at $3,500, Derive's IV 60%");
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
  // The strike: closest to 0.30 delta within the vault's 5% to 25% band. $3,600 is under 5%; $3,700 is 0.27 delta.
  assert.equal(usd(chosen.strike), 3_700, "the $3,700 call: 0.27 delta, the closest to 0.30 in the vault's band");
  const p = st.vault.params;
  const spot = st.spot!.usdc;
  assert.ok(write.escrowed >= perContract(bpsOf(spot, p.callCollateralBps), write.amount), "40% of spot behind each call");
  assert.ok(write.limit >= perContract(bpsOf(spot, p.minPremiumBps), write.amount), "at least the vault's premium floor");
  const q = w.derive.quote(chosen.expiry, 3_700);
  assert.ok(write.limit <= BigInt(Math.round(q.bid * usd(write.amount) * 1e6)), "asks no more than Derive's bid pays");
  withinCaps(st);

  // The operator sells the calls on Derive at its bid; the vault is paid the premium less the spread.
  const idleBefore = st.idle;
  const filled = await fill(w, "openShort");
  st = await w.read();
  const premium = filled.hedge - spread(st.venue.limits, filled.intent.amount);
  assert.equal(st.idle, idleBefore + premium, "the premium lands in idle USDC");
  console.log(`  the operator filled ${usd(filled.intent.amount)} calls at Derive's bid ${q.bid.toFixed(2)}: ${money(premium)} of premium`);

  // Tick 2: the long perp at the calls' delta, margin moved into Phoenix first.
  await w.advance(2);
  console.log("  tick 2: the calls are written; hedge them");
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
  withinCaps(st);

  // Tick 3: nothing changed, nothing to do.
  await w.advance(2);
  console.log("  tick 3: nothing moved");
  r = await keeper.tick();
  assert.deepEqual(sent(r), [], "an unchanged market sends nothing");

  // ETH rallies 10%: the $3,700 calls are in the money at 0.7 delta. The keeper buys them back (within its band over
  // the venue's mark and the collateral behind them) and holds the long while the buy-back rests.
  await w.advance(2);
  await w.moveSpot(3_850);
  console.log("  tick 4: ETH rallies to $3,850");
  r = await keeper.tick();
  assert.deepEqual(refused(r), []);
  assert.deepEqual(sent(r), ["cover"]);
  st = await w.read();
  ledger("after tick 4", st);
  const cover = st.position.intents.find((i) => i.kind === "closeShort")!;
  assert.equal(cover.amount, calls, "every call is being bought back");
  assert.equal(st.perp!.positionLots, lots, "the long is held while the buy-back rests");
  const rally = w.derive.quote(chosen.expiry, 3_700);
  assert.ok(rally.delta > 0.65, `delta ${rally.delta}`);

  // The operator buys the calls on Derive at its ask; the vault pays that and the spread, out of their collateral.
  const covered = await fill(w, "closeShort");
  st = await w.read();
  assert.equal(st.position.legs.length, 0, "the calls are closed");
  console.log(`  the operator bought ${usd(covered.intent.amount)} calls back at Derive's ask ${rally.ask.toFixed(2)}: ${money(covered.hedge)} plus the spread`);

  // Tick 5: no calls, so the long goes; the vault writes again 5% to 25% above the new spot.
  await w.advance(2);
  console.log("  tick 5: roll at $3,850");
  r = await keeper.tick();
  assert.deepEqual(refused(r), []);
  assert.deepEqual(sent(r), ["hedge", "write"]);
  st = await w.read();
  ledger("after tick 5", st);
  assert.equal(st.perp!.positionLots, 0n, "the long is sold with the calls gone");
  const next = st.series.get(st.position.intents.find((i) => i.kind === "openShort")!.series.toBase58())!;
  assert.equal(usd(next.strike), 4_100, "the $4,100 call: the first strike 5% over $3,850, 0.24 delta");
  withinCaps(st);

  // Tick 6: the $4,100 calls are filled. The long follows them on the margin already in Phoenix (none moved out and
  // back in), and the book is topped up toward what the vault's value supports.
  await w.advance(2);
  await fill(w, "openShort");
  console.log("  tick 6: the new calls are written; hedge them");
  r = await keeper.tick();
  assert.deepEqual(refused(r), []);
  assert.deepEqual(sent(r), ["hedge", "write"]);
  st = await w.read();
  ledger("after tick 6", st);
  const rehedged = st.perp!.positionLots;
  assert.ok(rehedged > 0n, "the long is back for the new calls");
  const backed = notional(rehedged, st.perp!.markTicks, st.vault.tickSize);
  assert.ok(st.perp!.effective * 10_000n >= backed * p.marginBps, "the margin left in Phoenix keeps the vault's floor behind it");
  withinCaps(st);
});

test("the keeper defends its calls: collateral topped up before maintenance, none added past what is behind them, and calls bought back for pennies to free their collateral", async () => {
  const w = load();
  await w.postMarks();
  // Never a buy-back on delta and no perp, the collateral rules alone; half the book written, idle left to defend with.
  const keeper = w.keeperFor(w.keeper, { closeDelta: Infinity, hedgeRatio: 0, utilizationBps: 5_000 });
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
  console.log("  ETH at $5,000");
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
  console.log("  ETH at $6,500");
  r = await keeper.tick();
  assert.deepEqual(sent(r), []);
  assert.ok(r.notes.some((n) => /past everything behind it: no top-up/.test(n)), r.notes.join("\n"));
  st = await w.read();
  const add = { kind: "addCollateral" as const, series: leg.series, amount: 1_000_000n, reason: "by hand" };
  const sim = await w.io.simulate([await instructionFor(add, w.programs, w.index, w.keeper.publicKey, st)], w.keeper);
  assert.equal(programError(sim), "BeyondCollateral");

  // ETH falls to $2,900: the calls are worth pennies with a week to run. The keeper buys them back to free their
  // collateral for richer calls.
  await w.advance(2);
  await w.moveSpot(2_900);
  console.log("  ETH at $2,900");
  r = await keeper.tick();
  assert.deepEqual(refused(r), []);
  assert.deepEqual(sent(r), ["cover"]);
  assert.match(r.steps.find((s) => s.action.kind === "cover")!.action.reason, /take the profit, free the collateral/);
  const covered = await fill(w, "closeShort");
  st = await w.read();
  ledger("ETH at $2,900: bought back", st);
  assert.equal(st.position.legs.length, 0, "the calls are closed");
  assert.ok(covered.hedge < perContract(1_000_000n, leg.amount), `bought back for under $1 a call: ${money(covered.hedge)}`);
  assert.ok(st.idle >= topped - covered.hedge - spread(l, leg.amount), "their collateral is back in idle USDC");
});

test("no Derive, no writes: the keeper settles and pays the queue without a market, writes nothing under its IV floor, and a stranger's key moves nothing it may not", async () => {
  const w = load();
  await w.postMarks();

  // A key that is not the vault's keeper: what anyone may do goes through, the rest is left alone.
  const stranger = w.svm.funded();
  w.derive.down = true;
  let r = await w.keeperFor(stranger).tick();
  assert.deepEqual(sent(r), ["settle", "claim"], "settling a leg and paying the queue are open to anyone");
  assert.ok(r.notes.some((n) => /Derive: .*fetch failed/.test(n)), "Derive's outage is reported");
  assert.ok(r.notes.some((n) => /no Derive quote/.test(n)), "no quote, no write");

  // Derive back, its IV under the strategy's floor: nothing worth selling.
  w.derive.down = false;
  w.derive.iv = 0.25;
  await w.advance(2);
  r = await w.keeperFor().tick();
  assert.deepEqual(sent(r), []);
  assert.ok(r.notes.some((n) => /IV 25\.0% is under 35%/.test(n)), r.notes.join("\n"));

  // The stranger again, with something to write: skipped before it is ever simulated.
  w.derive.iv = 0.6;
  await w.advance(2);
  r = await w.keeperFor(stranger).tick();
  assert.deepEqual(r.steps.map((s) => `${s.action.kind} ${s.status}`), ["write skipped"]);
  assert.match(r.steps[0].error!, /is not the vault's keeper/);
});

test("the caps are the chain's: the keeper sizes within them, and the chain refuses past them whoever sends it", async () => {
  const w = load();
  await w.postMarks();
  // The admin's caps, set lower: at most 5 calls (written into the vault's account here, as `update_gamma_vault` would).
  const vaultKey = new PublicKey(w.meta.gammaVault);
  const info = w.svm.getAccount(vaultKey)!;
  const raw: any = w.programs.vault.coder.accounts.decode("gammaVault", Buffer.from(info.data));
  raw.params.maxCalls = new anchor.BN(5_000_000);
  const encoded = await w.programs.vault.coder.accounts.encode("gammaVault", raw);
  const data = Buffer.alloc(info.data.length);
  encoded.copy(data);
  w.svm.setAccount(vaultKey, { ...info, data });

  const r = await w.keeperFor().tick();
  assert.deepEqual(refused(r), []);
  const st = await w.read();
  const write = st.position.intents.find((i) => i.kind === "openShort")!;
  assert.equal(write.amount, 5_000_000n, "the keeper writes up to the cap and no further");

  // One contract more, by hand, with the keeper's key: the vault refuses it.
  const s = st.series.get(write.series.toBase58())!;
  const spot = st.spot!.usdc;
  const over = {
    kind: "write" as const,
    series: s.address,
    amount: 1_000_000n,
    minUsdc: perContract(bpsOf(spot, st.vault.params.minPremiumBps), 1_000_000n),
    collateral: perContract(bpsOf(spot, 5_000n), 1_000_000n),
    reason: "one past the cap",
  };
  const sim = await w.io.simulate([await instructionFor(over, w.programs, w.index, w.keeper.publicKey, st)], w.keeper);
  assert.equal(programError(sim), "TooManyCalls");
  console.log(`  cap 5 calls: the keeper wrote ${usd(write.amount)}; one more is refused (TooManyCalls)`);
});
