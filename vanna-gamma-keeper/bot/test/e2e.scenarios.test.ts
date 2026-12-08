/**
 * The ETH gamma vault end to end, scenario by scenario, on the real programs in LiteSVM (`world.ts`: the chain of
 * `keeper.test.ts`, the ETH vault a week into its life, with new holders, more series, time and prices moved
 * everywhere at once, and the admins' real instructions).
 *
 * Each scenario asserts on the chain: the vault's USDC, its shares, its options position, its perp and margin on
 * Phoenix, the withdrawal queue, and what the programs refuse. The keeper's notes are checked only to say why it left
 * something alone. Every keeper tick is checked for refusals (the keeper simulates before it sends, so a refusal is a
 * keeper that planned what the chain would not take) and against the vault's caps (`withinCaps`).
 *
 * The numbers each scenario finds (shares minted, payouts, share values, P&L per share) are reported with
 * `t.diagnostic`; `KEEPER_TEST_LOG=1` prints the vault's ledger after every step too.
 */
import assert from "node:assert/strict";
import { test, TestContext } from "node:test";
import * as fs from "node:fs";
import * as path from "node:path";
import { AccountLayout, getAssociatedTokenAddressSync, MintLayout } from "@solana/spl-token";
import { PublicKey } from "@solana/web3.js";
import { programError as programErrorOf } from "../src/io";
import { VaultReport } from "../src/keeper";
import { contractsToLots, EMBER_PROGRAM_ID, HAWKEYE_PROGRAM_ID, priceAt } from "../src/phoenix";
import { configPda, gammaVaultPda, OPTIONS_PROGRAM, PHOENIX_PROGRAM_ID, pythFeedAccount, ROOT, VAULT_PROGRAM } from "../src/programs";
import { GammaParamsView, VaultState } from "../src/state";
import { capital, DEFAULT_STRATEGY, MAX_GAMMA_SERIES, Strategy } from "../src/strategy";
import { intrinsic, perContract, spread, valuePosition } from "../src/venue";
import { TEST_STRATEGY } from "./fixtures-state";
import { DAY, fill, HOUR, ledger, load, money, noted, refused, sent, sharesForValue, usd, values, withdrawalPayout, withinCaps, World, writeByHand } from "./world";

/* HELPERS */

type Bot = ReturnType<World["keeperFor"]>;
const S = TEST_STRATEGY;
const perShare = (x: number) => x.toFixed(6);
const abs = (x: bigint) => (x < 0n ? -x : x);
const maxB = (a: bigint, b: bigint) => (a > b ? a : b);
const minB = (a: bigint, b: bigint) => (a < b ? a : b);

/**
 * One keeper tick, checked: it ran, the chain took everything it planned, and the vault is within its caps (unless
 * `caps` is false: a key that is not the keeper's cannot trade the perp down to the calls).
 */
async function tick(w: World, k: Bot, label: string, caps = true): Promise<{ r: VaultReport; st: VaultState }> {
  const r = await k.tick();
  assert.equal(r.error, undefined, `${label}: the tick ran`);
  assert.deepEqual(refused(r), [], `${label}: the chain accepted everything the keeper planned`);
  const st = await w.read();
  if (caps && typeof capital(st) !== "string") withinCaps(st);
  ledger(label, st);
  return { r, st };
}

/** Σ Derive delta × calls over the vault's live legs, in base lots (the keeper's target at `hedgeRatio` 1). */
function deltaTarget(w: World, st: VaultState, s: Strategy = S) {
  let exposure = 0;
  let calls = 0n;
  for (const leg of st.position.legs) {
    const series = st.series.get(leg.series.toBase58());
    if (!leg.short || !series || series.settled) continue;
    calls += leg.amount;
    exposure += usd(leg.amount) * Math.min(1, Math.max(0, w.derive.quote(series.expiry, usd(series.strike)).delta));
  }
  const callLots = contractsToLots(calls, st.vault.baseLotDecimals);
  const target = minB(callLots, BigInt(Math.floor(exposure * s.hedgeRatio * 10 ** st.vault.baseLotDecimals)));
  return { exposure, calls, callLots, target };
}

/** Hedged, not naked: the long within the keeper's band of Σ delta × calls, never over the calls, never short. */
function assertHedged(w: World, st: VaultState, label: string, s: Strategy = S) {
  const { target, callLots, exposure } = deltaTarget(w, st, s);
  const lots = st.perp!.positionLots;
  assert.ok(lots >= 0n, `${label}: the long never turns short`);
  assert.ok(lots <= callLots, `${label}: the long ${lots} lots never exceeds the calls (${callLots} lots)`);
  const band = maxB(BigInt(s.minHedgeLots), (maxB(target, lots) * BigInt(s.hedgeBandBps)) / 10_000n);
  assert.ok(abs(lots - target) <= band, `${label}: the long ${lots} lots is within ${band} lots of Σ delta × calls (${target} lots, delta ${exposure.toFixed(3)})`);
  return { lots, target, exposure };
}

/** USDC moved into and out of Phoenix by the keeper's sent steps. */
function marginMoved(...reports: VaultReport[]) {
  let into = 0n;
  let out = 0n;
  for (const r of reports) {
    for (const s of r.steps) {
      if (s.status !== "sent" || s.action.kind !== "moveMargin") continue;
      if (s.action.intoPhoenix) into += s.action.amount;
      else out += s.action.amount;
    }
  }
  return { into, out };
}

/**
 * No value moved to or from the holders of `shares` (the holders other than the one who just came or went): their
 * part of the exit value before and after differs by at most a cent, the rounding of the program's virtual share and
 * dollar (`math.rs`), never more. With `mayGain`, they may gain (a deposit priced at the entry value, over the exit
 * value, while calls are live) but never lose. Returns the change, in USD micro.
 */
function othersKept(shares: bigint, before: { exit: bigint; supply: bigint }, after: { exit: bigint; supply: bigint }, label: string, mayGain = false): bigint {
  const was = (shares * before.exit) / before.supply;
  const is = (shares * after.exit) / after.supply;
  assert.ok(is - was >= -10_000n, `${label}: the other holders' ${money(was)} is now ${money(is)}: no value moved from them`);
  if (!mayGain) assert.ok(is - was <= 10_000n, `${label}: the other holders' ${money(was)} is now ${money(is)}: no value moved to them`);
  return is - was;
}

/** The world after the keeper's first tick (last week's leg settled, Bob paid, this week's write resting). */
async function started(strategy: Partial<Strategy> = {}) {
  const w = load();
  await w.postMarks();
  const k = w.keeperFor(undefined, strategy);
  const first = await tick(w, k, "tick 1: settle, pay the queue, write");
  return { w, k, first };
}

/** Started, the write filled at Derive's bid, and the next tick's hedge. */
async function hedged(strategy: Partial<Strategy> = {}) {
  const { w, k, first } = await started(strategy);
  const filled = await fill(w, "openShort");
  await w.advance(2);
  const second = await tick(w, k, "tick 2: the hedge");
  return { w, k, first, filled, second };
}

/** Shares `lp` may withdraw at once for at most `cap` of USDC, at the vault's exit value now. */
function sharesFor(cap: bigint, exit: bigint, supply: bigint, held: bigint): bigint {
  let lo = 0n;
  let hi = held;
  while (lo < hi) {
    const mid = (lo + hi + 1n) / 2n;
    if (withdrawalPayout(exit, mid, supply) <= cap) lo = mid;
    else hi = mid - 1n;
  }
  return lo;
}

/* THE LAUNCH CONFIG */

const LAUNCH_FILE = path.join(ROOT, "..", "scripts", "config", "gamma-vaults.json");
const whole = (value: string, decimals: number) => {
  const [i, f = ""] = value.split(".");
  return BigInt(i) * 10n ** BigInt(decimals) + BigInt((f + "0".repeat(decimals)).slice(0, decimals) || "0");
};
/** `scripts/config/gamma-vaults.json`'s ETH caps, as the deploy script writes them (`gammaParams`). */
function launchCaps(): { spec: any; params: GammaParamsView } {
  const spec = JSON.parse(fs.readFileSync(LAUNCH_FILE, "utf8")).vaults.ETH;
  const p = spec.params;
  return {
    spec,
    params: {
      maxCalls: whole(p.maxCalls, 6),
      callCollateralBps: BigInt(p.callCollateralBps),
      minStrikeBps: BigInt(p.minStrikeBps),
      maxStrikeBps: BigInt(p.maxStrikeBps),
      maxExpirySecs: p.maxExpirySecs,
      minPremiumBps: BigInt(p.minPremiumBps),
      optionBandBps: BigInt(p.optionBandBps),
      minIdleBps: BigInt(p.minIdleBps),
      maxDepositUsd: whole(p.maxDepositUsd, 6),
      maxNavUsd: whole(p.maxNavUsd, 6),
      keeperBandBps: BigInt(p.keeperBandBps),
      maxRebalanceUsd: whole(p.maxRebalanceUsd, 6),
      marginBps: BigInt(p.marginBps),
      depositsOpen: p.depositsOpen,
    },
  };
}
const asChange = (p: GammaParamsView): Record<string, bigint | number | boolean> =>
  Object.fromEntries(Object.entries(p).map(([k, v]) => [k, typeof v === "bigint" && !["maxCalls", "maxDepositUsd", "maxNavUsd", "maxRebalanceUsd"].includes(k) ? Number(v) : v]));

/* 1. DEPLOYMENT */

test("deployment: the ETH vault's programs, its accounts wired to Phoenix and the venue, the venue's limits, and the launch caps applied by the admin", { skip: !fs.existsSync(LAUNCH_FILE) && "scripts/config/gamma-vaults.json is not beside this repo" }, async (t) => {
  const w = load();
  await w.postMarks();
  const st = await w.read();

  // The programs: the vault, Vanna's options venue, Phoenix and its Hawkeye views and Ember.
  for (const [name, id] of [
    ["the vault program", VAULT_PROGRAM],
    ["the options venue", OPTIONS_PROGRAM],
    ["Phoenix", PHOENIX_PROGRAM_ID],
    ["Hawkeye", HAWKEYE_PROGRAM_ID],
    ["Ember", EMBER_PROGRAM_ID],
  ] as const) {
    assert.ok(w.svm.getAccount(id)?.executable, `${name} is deployed`);
  }
  assert.ok(w.programs.vault.programId.equals(VAULT_PROGRAM));

  // The vault is the launch config's ETH vault: its asset, its venue underlying and that underlying's Pyth feed.
  const { spec, params: launch } = launchCaps();
  assert.equal(st.vault.assetMint.toBase58(), spec.assetMint);
  assert.ok(st.vault.address.equals(gammaVaultPda(VAULT_PROGRAM, new PublicKey(spec.assetMint))), "the vault is its asset's PDA");
  assert.equal(st.vault.underlying, spec.underlying);
  const underlying = st.venue.underlyings[spec.underlying];
  assert.ok(underlying.listed, "the venue lists ETH");
  assert.equal(underlying.feedId.toString("hex"), spec.feed, "the venue prices ETH on the launch config's Pyth feed");
  assert.ok(st.priceUpdate.equals(pythFeedAccount(spec.feed)));
  assert.ok(st.spot?.live, "and that feed is live");

  // The program's roles and mints.
  assert.ok(st.config.keeper.equals(w.keeper.publicKey));
  assert.equal(st.config.paused, false);
  assert.ok(st.config.usdcMint.equals(st.venue.usdcMint), "the vault and the venue settle in the same USDC");

  // The vault's accounts, each the authority's.
  const authority = st.vault.authority;
  const mint = MintLayout.decode(Buffer.from(w.svm.getAccount(st.vault.shareMint)!.data));
  assert.equal(mint.mintAuthorityOption, 1);
  assert.ok(mint.mintAuthority.equals(authority), "only the vault's authority mints shares");
  assert.equal(mint.decimals, 6);
  assert.equal(mint.supply, st.supply);
  const token = (key: PublicKey) => AccountLayout.decode(Buffer.from(w.svm.getAccount(key)!.data));
  assert.ok(st.vault.usdcAccount.equals(getAssociatedTokenAddressSync(st.config.usdcMint, authority, true)), "idle USDC is the authority's USDC account");
  assert.ok(token(st.vault.usdcAccount).owner.equals(authority));
  assert.ok(st.vault.phoenixAccount.equals(getAssociatedTokenAddressSync(st.config.phoenixMint, authority, true)));
  const queue = getAssociatedTokenAddressSync(st.vault.shareMint, authority, true);
  assert.ok(token(queue).owner.equals(authority), "the queue's shares are held by the authority");
  assert.equal(token(queue).amount, st.vault.queuedShares, "and hold exactly the queued shares");
  const position: any = w.programs.options.coder.accounts.decode("position", Buffer.from(w.svm.getAccount(st.vault.optionsPosition)!.data));
  assert.ok(w.svm.getAccount(st.vault.optionsPosition)!.owner.equals(OPTIONS_PROGRAM));
  assert.ok(position.margin.equals(authority), "the venue position is the authority's");
  assert.ok(w.svm.getAccount(st.vault.traderAccount)!.owner.equals(PHOENIX_PROGRAM_ID), "the Phoenix trader is registered");
  assert.ok(w.svm.getAccount(st.vault.orderbook)!.owner.equals(PHOENIX_PROGRAM_ID));
  assert.ok(st.perp, "Hawkeye reads the vault's perp");
  assert.equal(priceAt(st.perp.markTicks, st.vault.tickSize, st.vault.baseLotDecimals), 3_500_000_000n, "on Phoenix's ETH market ($3,500)");
  assert.ok(configPda(VAULT_PROGRAM));

  // The venue's limits: the core's `register-options` settings (the hosted fork's `FORK_LIMITS` are the same but for
  // a 30-minute settlement fallback; the chain's is a day).
  const l: any = w.venueRaw().limits;
  const limits = Object.fromEntries(Object.entries(l).map(([k, v]: [string, any]) => [k, typeof v === "boolean" ? v : Number(v.toString())]));
  assert.deepEqual(limits, {
    openPaused: false,
    closePaused: false,
    intentTtlSecs: 60,
    cutoffSecs: 3_600,
    maxIntentUsdc: 100_000_000_000,
    hourlyOpenUsdc: 1_000_000_000_000,
    hourlyCloseUsdc: 1_000_000_000_000,
    settlementBandBps: 200,
    settlementWindowSecs: 600,
    settlementFallbackSecs: 86_400,
    spreadPerContract: 200_000,
    markTtlSecs: 120,
    priceMaxAgeSecs: 120,
    liquidationDiscountBps: 1_000,
    shortInitialBps: 2_500,
    shortMaintenanceBps: 1_500,
  });
  assert.equal(MAX_GAMMA_SERIES, 2);

  // The caps: the fixture's vault was made with test caps; the admin's `update_gamma_vault` applies the launch caps,
  // and the vault holds exactly them.
  const fixture = st.vault.params;
  const differ = (Object.keys(launch) as (keyof GammaParamsView)[]).filter((k) => fixture[k] !== launch[k]);
  t.diagnostic(`the fixture's caps differ from the launch caps in: ${differ.map((k) => `${k} ${fixture[k]} (launch ${launch[k]})`).join(", ") || "nothing"}`);
  assert.equal(await w.updateParams(asChange(launch)), undefined, "the admin applies the launch caps");
  const applied = (await w.read()).vault.params;
  assert.deepEqual(applied, launch, "the vault holds the launch caps");
  assert.equal(applied.maxCalls, 70_000_000n, "70 ETH of calls");
  assert.equal(applied.optionBandBps, 500n, "buy-backs at most 5% over the venue's mark");
  assert.equal(applied.maxNavUsd, 250_000_000_000n);
  withinCaps(await w.read());
});

test("deployment: update_gamma_vault refuses any cap past the program's bounds (InvalidParameter), and anyone but the admin", async (t) => {
  const w = load();
  await w.postMarks();
  const before = (await w.read()).vault.params;
  const past: [string, Record<string, number>][] = [
    ["a buy-back band over 20%", { optionBandBps: 2_001 }],
    ["collateral under the venue's 25%", { callCollateralBps: 2_499 }],
    ["collateral over 100%", { callCollateralBps: 10_001 }],
    ["strikes over 50% out of the money", { maxStrikeBps: 5_001 }],
    ["no strike floor", { minStrikeBps: 0 }],
    ["a strike floor over the ceiling", { minStrikeBps: 3_000, maxStrikeBps: 2_500 }],
    ["an expiry past 8 days", { maxExpirySecs: 8 * 86_400 + 1 }],
    ["no expiry", { maxExpirySecs: 0 }],
    ["a premium floor of 100%", { minPremiumBps: 10_000 }],
    ["an idle reserve over 100%", { minIdleBps: 10_001 }],
    ["no keeper band", { keeperBandBps: 0 }],
    ["a keeper band over 0.5%", { keeperBandBps: 51 }],
    ["margin under 10%", { marginBps: 999 }],
  ];
  for (const [what, change] of past) assert.equal(await w.updateParams(change), "InvalidParameter", what);
  assert.equal(await w.updateParams({ maxRebalanceUsd: 500_000_000_001n }), "InvalidParameter", "a daily perp budget over $500,000");
  assert.deepEqual((await w.read()).vault.params, before, "nothing changed");

  // At the bounds, accepted.
  assert.equal(await w.updateParams({ optionBandBps: 2_000, callCollateralBps: 2_500, maxStrikeBps: 5_000, maxExpirySecs: 8 * 86_400, keeperBandBps: 50, marginBps: 1_000 }), undefined);
  const at = (await w.read()).vault.params;
  assert.equal(at.optionBandBps, 2_000n);
  assert.equal(at.marginBps, 1_000n);

  // The keeper's key is not the admin's.
  const params: any = { ...w.vaultRaw().params, optionBandBps: 1_000 };
  const ix = await w.programs.vault.methods
    .updateGammaVault(params)
    .accountsPartial({ admin: w.keeper.publicKey, config: configPda(VAULT_PROGRAM), gammaVault: st0(w) } as any)
    .instruction();
  assert.equal(await w.attempt(w.keeper, [ix]), "Unauthorized");
  t.diagnostic(`refused: ${past.length + 1} settings past the bounds; accepted at the bounds`);
});
const st0 = (w: World) => new PublicKey(w.meta.gammaVault);

/* 2. HOLDERS: POSITIONING AND ACCOUNTING */

const usdcIn = (dollarsAmount: number) => BigInt(Math.round(dollarsAmount * 1e6));

test("LP: a deposit lands in the vault's idle USDC and nothing trades; the keeper writes from it on its next tick", async (t) => {
  const w = load();
  await w.postMarks();
  const carol = w.newLp("Carol", usdcIn(30_000));
  const before = await w.read();
  const v0 = values(before);
  assert.equal(await w.deposit(carol, usdcIn(25_000)), undefined);
  const after = await w.read();
  assert.equal(after.idle, before.idle + usdcIn(25_000), "the USDC is idle in the vault's account");
  assert.equal(w.usdcOf(carol.key.publicKey), usdcIn(5_000));
  assert.deepEqual(after.position, before.position, "no order and no leg: nothing is written with it yet");
  assert.equal(after.perp!.positionLots, before.perp!.positionLots, "nor any perp");
  assert.equal(after.perp!.equity, before.perp!.equity, "nor any margin moved to Phoenix");
  const minted = w.sharesOf(carol.key.publicKey);
  assert.equal(after.supply, before.supply + minted);
  assert.equal(minted, sharesForValue(usdcIn(25_000), v0.entry, v0.supply));

  // The keeper's next tick: last week's leg settles (its collateral back), Bob's queue is paid, and the write's
  // collateral is escrowed out of idle, the deposit's dollars with the rest.
  const bob = new PublicKey(w.meta.queued.user);
  const bobBefore = w.usdcOf(bob);
  const settledLeg = before.position.legs[0];
  const k = w.keeperFor();
  const { r, st } = await tick(w, k, "the keeper's tick after the deposit");
  assert.deepEqual(sent(r), ["settle", "claim", "write"]);
  const write = st.position.intents.find((i) => i.kind === "openShort")!;
  const bobPaid = w.usdcOf(bob) - bobBefore;
  assert.equal(st.idle, after.idle + settledLeg.collateral - bobPaid - write.escrowed - write.reserved, "idle pays the write's escrow, to the cent");
  assert.ok(write.escrowed > usdcIn(25_000), "a write larger than the deposit alone");
  t.diagnostic(`Carol deposits $25,000 at ${perShare(v0.entryPerShare)} a share: ${usd(minted)} shares, idle ${money(before.idle)} → ${money(after.idle)}; the keeper then escrows ${money(write.escrowed)} behind ${usd(write.amount)} calls`);
});

test("LP: shares are minted at the vault's value (sharesForValue): the exit value when no call is live, the higher entry value when calls are, so holders already in are never diluted", async (t) => {
  const w = load();
  await w.postMarks();
  const carol = w.newLp("Carol", usdcIn(20_000));
  const dave = w.newLp("Dave", usdcIn(20_000));

  // No live call (last week's leg is settled): entry and exit value are one.
  let st = await w.read();
  let v = values(st);
  assert.equal(v.entry, v.exit, "with no live call, entry and exit value are equal");
  assert.equal(await w.deposit(carol, usdcIn(10_000)), undefined);
  const carolShares = w.sharesOf(carol.key.publicKey);
  const flat = v;
  assert.equal(carolShares, sharesForValue(usdcIn(10_000), v.exit, v.supply), "minted at the exit value");
  const after1 = values(await w.read());
  const moved1 = othersKept(v.supply, v, after1, "Carol's deposit");

  // Calls live: the vault values them at the venue's mark for deposits and at its liquidation price (mark + 10%) for
  // withdrawals. A deposit pays the entry value.
  const k = w.keeperFor();
  await tick(w, k, "write");
  await fill(w, "openShort");
  await w.advance(2);
  st = (await tick(w, k, "hedge")).st;
  v = values(st);
  assert.ok(v.entry > v.exit, "calls live: the entry value is over the exit value");
  assert.equal(await w.deposit(dave, usdcIn(10_000)), undefined);
  const daveShares = w.sharesOf(dave.key.publicKey);
  assert.equal(daveShares, sharesForValue(usdcIn(10_000), v.entry, v.supply), "minted at the entry value");
  assert.ok(daveShares < sharesForValue(usdcIn(10_000), v.exit, v.supply), "fewer shares than the exit value would give");
  const after2 = values(await w.read());
  const moved2 = othersKept(v.supply, v, after2, "Dave's deposit", true);
  assert.ok(moved2 > 0n, "the holders already in gain the gap between entry and exit value on Dave's dollars");
  const daveExit = (daveShares * after2.exit) / after2.supply;
  assert.ok(daveExit < usdcIn(10_000) && daveExit > usdcIn(9_950), `Dave's exit value ${money(daveExit)} is his deposit less his share of the calls' exit cost`);
  t.diagnostic(
    `Carol: $10,000 → ${usd(carolShares)} shares at ${perShare(flat.exitPerShare)} (flat); Dave: $10,000 → ${usd(daveShares)} shares at entry ${perShare(v.entryPerShare)} ` +
      `(exit ${perShare(v.exitPerShare)}); the holders already in: ${money(moved1)} on Carol's deposit, +${money(moved2)} on Dave's`,
  );
});

test("LP: an instant withdrawal pays its shares' exit value from idle USDC, and only from idle the queue is not owed", async (t) => {
  // Full size: the keeper ties up all it may, leaving the idle reserve and what the hedge's margin left.
  const w = load();
  await w.postMarks();
  const carol = w.newLp("Carol", usdcIn(100_000));
  const dave = w.newLp("Dave", usdcIn(5_000));
  assert.equal(await w.deposit(carol, usdcIn(100_000)), undefined);
  assert.equal(await w.deposit(dave, usdcIn(5_000)), undefined);
  const k = w.keeperFor(undefined, { fullSizeVolEdge: 0.1 });
  await tick(w, k, "write, full size");
  await fill(w, "openShort");
  await w.advance(2);
  let st = (await tick(w, k, "hedge")).st;
  let v = values(st);
  const held = w.sharesOf(carol.key.publicKey);
  const all = withdrawalPayout(v.exit, held, v.supply);
  assert.ok(all > st.idle, `all of Carol's shares are worth ${money(all)}, more than the ${money(st.idle)} idle`);
  assert.equal(await w.withdraw(carol, held), "NotEnoughIdle");

  // As much as idle pays: exactly the exit value of the shares, and the value per share left is untouched.
  const shares = sharesFor(st.idle, v.exit, v.supply, held);
  const expected = withdrawalPayout(v.exit, shares, v.supply);
  const carolUsdc = w.usdcOf(carol.key.publicKey);
  assert.equal(await w.withdraw(carol, shares, expected), undefined);
  assert.equal(w.usdcOf(carol.key.publicKey) - carolUsdc, expected, "paid the shares' exit value");
  st = await w.read();
  const after = values(st);
  assert.equal(st.idle, v.idle - expected, "out of idle USDC");
  othersKept(after.supply, v, after, "Carol's withdrawal");
  assert.equal(await w.withdraw(carol, held - shares), "NotEnoughIdle", "the rest waits");
  t.diagnostic(`Carol takes ${usd(shares)} of her ${usd(held)} shares for ${money(expected)}, all the idle; exit per share ${perShare(v.exitPerShare)} → ${perShare(after.exitPerShare)}`);

  // Idle the queue is owed is no one else's: once Carol queues the rest, Dave cannot take idle USDC the queue needs.
  await w.advance(2);
  const fresh = w.newLp("Erin", usdcIn(20_000));
  assert.equal(await w.deposit(fresh, usdcIn(20_000)), undefined, "a deposit refills idle");
  st = await w.read();
  v = values(st);
  const queued = sharesFor(st.idle - usdcIn(3_000), v.exit, v.supply, held - shares);
  assert.equal(await w.request(carol, queued), undefined);
  st = await w.read();
  v = values(st);
  const reserve = (v.exit * st.vault.queuedShares + st.supply - 1n) / st.supply;
  const free = st.idle - reserve;
  const daveAll = withdrawalPayout(v.exit, w.sharesOf(dave.key.publicKey), v.supply);
  assert.ok(daveAll <= st.idle && daveAll > free, `Dave's ${money(daveAll)} fits in idle ${money(st.idle)} but not in the ${money(free)} the queue leaves`);
  assert.equal(await w.withdraw(dave, w.sharesOf(dave.key.publicKey)), "NotEnoughIdle");
  const daveSome = sharesFor(free, v.exit, v.supply, w.sharesOf(dave.key.publicKey));
  assert.ok(daveSome > 0n);
  assert.equal(await w.withdraw(dave, daveSome), undefined, "what the queue leaves free, he may take");
  t.diagnostic(`queued: ${usd(st.vault.queuedShares)} shares hold ${money(reserve)} of the ${money(st.idle)} idle; Dave takes ${usd(daveSome)} shares of what is free`);
});

test("LP: the queue: a request idle cannot pay is paid in part on the keeper's next tick, in full once the calls settle, each claim at the share value then; any key may claim", async (t) => {
  const w = load();
  await w.postMarks();
  const carol = w.newLp("Carol", usdcIn(60_000));
  assert.equal(await w.deposit(carol, usdcIn(60_000)), undefined);
  const k = w.keeperFor(undefined, { fullSizeVolEdge: 0.1 });
  await tick(w, k, "write");
  await fill(w, "openShort");
  await w.advance(2);
  await tick(w, k, "hedge");
  const shares = w.sharesOf(carol.key.publicKey);
  assert.equal(await w.request(carol, shares), undefined);
  let st = await w.read();
  assert.equal(st.vault.queuedShares, shares);
  assert.equal(w.sharesOf(carol.key.publicKey), 0n, "the shares wait in the queue");
  assert.deepEqual(w.requestOf(carol.key.publicKey), { shares, requestedAt: st.now });
  let v = values(st);
  const owed = withdrawalPayout(v.exit, shares, v.supply);
  assert.ok(owed > st.idle, `Carol is owed ${money(owed)}, more than the ${money(st.idle)} idle`);

  // The keeper's next tick pays what idle holds, and burns the shares that paid for.
  const carolBefore = w.usdcOf(carol.key.publicKey);
  const idle = st.idle;
  let { r } = await tick(w, k, "the keeper pays the queue in part");
  assert.ok(sent(r).includes("claim"));
  const paid = w.usdcOf(carol.key.publicKey) - carolBefore;
  assert.equal(paid, idle, "all the idle USDC, the queue first");
  const burned = (shares * paid + owed - 1n) / owed;
  st = await w.read();
  assert.equal(w.requestOf(carol.key.publicKey)?.shares, shares - burned, "the shares that payment bought are burned, the rest stay queued");
  assert.equal(st.vault.queuedShares, shares - burned);
  assert.equal(st.idle, 0n);

  // The week ends out of the money; the venue settles; a stranger settles the vault's leg and pays Carol in full.
  const leg = st.position.legs[0];
  await w.jumpTo(w.meta.expiry + 60, false);
  await w.settle(leg.series);
  const strangerKey = w.svm.funded();
  const stranger = w.keeperFor(strangerKey);
  const remaining = shares - burned;
  ({ r } = await tick(w, stranger, "a stranger settles the vault's leg", false));
  assert.deepEqual(sent(r), ["settle"], "settling is open to anyone; the stranger's key trades nothing else");
  noted(r, /queued withdrawals wait for idle USDC/);
  st = await w.read();
  v = values(st);
  assert.equal(st.idle, leg.collateral, "the calls expired worthless: all their collateral is back in idle");
  const due = withdrawalPayout(v.exit, remaining, v.supply);
  assert.ok(due <= st.idle, "idle now pays the rest in full");
  const carolMid = w.usdcOf(carol.key.publicKey);
  assert.equal(await w.claim(strangerKey, carol.key.publicKey), undefined, "any key may claim");
  const final = w.usdcOf(carol.key.publicKey) - carolMid;
  assert.equal(final, due, "the rest paid at the exit value of its shares now");
  assert.equal(w.requestOf(carol.key.publicKey), undefined, "paid in full: the request is closed");
  assert.equal((await w.read()).vault.queuedShares, 0n);
  // The stranger's key could not sell the long the settled calls no longer need; the keeper's next tick does.
  const { st: closed } = await tick(w, k, "the keeper sells the long");
  assert.equal(closed.perp!.positionLots, 0n);
  const total = paid + final;
  t.diagnostic(
    `Carol queues ${usd(shares)} shares (owed ${money(owed)} at ${perShare(Number(owed) / Number(shares))}); paid ${money(paid)} at once (${usd(burned)} shares burned), ` +
      `${money(final)} for the other ${usd(remaining)} after settlement: ${money(total)} for her $60,000`,
  );
});

test("LP: a holder cancels a queued withdrawal: the shares come back and the idle the queue held is free again; one request at a time", async (t) => {
  const { w } = await started();
  const dave = w.newLp("Dave", usdcIn(10_000));
  assert.equal(await w.deposit(dave, usdcIn(10_000)), undefined);
  const held = w.sharesOf(dave.key.publicKey);
  const before = await w.read();
  const freeBefore = (capital(before) as Exclude<ReturnType<typeof capital>, string>).free;
  assert.equal(await w.request(dave, held / 2n), undefined);
  let st = await w.read();
  assert.equal(st.vault.queuedShares, before.vault.queuedShares + held / 2n);
  assert.equal(w.sharesOf(dave.key.publicKey), held - held / 2n);
  const c = capital(st) as Exclude<ReturnType<typeof capital>, string>;
  assert.ok(c.queueReserve > 0n && c.free < freeBefore, `the queue holds ${money(c.queueReserve)} of idle back from writes and margin`);
  assert.notEqual(await w.request(dave, 1n), undefined, "a second request while one waits is refused");

  assert.equal(await w.cancel(dave), undefined);
  st = await w.read();
  assert.equal(w.sharesOf(dave.key.publicKey), held, "every share back");
  assert.equal(st.vault.queuedShares, before.vault.queuedShares);
  assert.equal(w.requestOf(dave.key.publicKey), undefined, "the request is closed");
  assert.equal((capital(st) as Exclude<ReturnType<typeof capital>, string>).free, freeBefore, "and its idle is free again");
  assert.equal(await w.request(dave, held), undefined, "a new request after the cancel is taken");
  t.diagnostic(`Dave queued ${usd(held / 2n)} shares (${money(c.queueReserve)} held back), cancelled, and queued again`);
});

test("LP: the price-free exit pays shares/supply of idle and of Phoenix's collateral, and only while the vault holds no option and no perp", async (t) => {
  const w = load();
  await w.postMarks();
  const carol = w.newLp("Carol", usdcIn(20_000));
  assert.equal(await w.deposit(carol, usdcIn(20_000)), undefined);
  const piece = w.sharesOf(carol.key.publicKey) / 10n;
  assert.equal(await w.exitProRata(carol, piece), "PositionOpen", "last week's leg waits for settle_position");

  // Settled, no write: all the vault owns is idle USDC.
  const settling = w.keeperFor(undefined, { pauseWrites: true });
  await tick(w, settling, "settle and pay the queue, no write");
  let st = await w.read();
  assert.equal(st.position.legs.length + st.position.intents.length, 0);
  let usdc = w.usdcOf(carol.key.publicKey);
  assert.equal(await w.exitProRata(carol, piece), undefined);
  const flatPaid = w.usdcOf(carol.key.publicKey) - usdc;
  assert.equal(flatPaid, (st.idle * piece) / st.supply, "shares/supply of idle");

  // An order resting, legs written, the perp held: refused.
  const k = w.keeperFor();
  await w.advance(2);
  await tick(w, k, "write");
  assert.equal(await w.exitProRata(carol, piece), "PositionOpen", "an order rests");
  await fill(w, "openShort");
  await w.advance(2);
  await tick(w, k, "hedge");
  assert.equal(await w.exitProRata(carol, piece), "PositionOpen", "calls written and the perp held");

  // Wound down: the calls bought back (the band widened so Derive's ask fits), then the perp sold; the margin is
  // still on Phoenix. The exit takes its part of both.
  assert.equal(await w.updateParams({ optionBandBps: 1_500 }), undefined);
  const closing = w.keeperFor(undefined, { windDown: true });
  await w.advance(2);
  await tick(w, closing, "wind down: buy back");
  await fill(w, "closeShort");
  assert.equal(await w.exitProRata(carol, piece), "PositionOpen", "no option left, but the perp is still held");
  await w.advance(2);
  const { r } = await tick(w, closing, "wind down: the perp sold");
  assert.deepEqual(sent(r), ["hedge"]);
  st = await w.read();
  assert.equal(st.perp!.positionLots, 0n);
  assert.ok(st.perp!.equity > 0n, "the margin is still on Phoenix");
  usdc = w.usdcOf(carol.key.publicKey);
  const supply = st.supply;
  const fromIdle = (st.idle * piece) / supply;
  const fromPhoenix = (st.perp!.equity * piece) / supply;
  assert.equal(await w.exitProRata(carol, piece), undefined);
  const paid = w.usdcOf(carol.key.publicKey) - usdc;
  assert.equal(paid, fromIdle + fromPhoenix, "shares/supply of idle and of Phoenix's collateral");
  const after = await w.read();
  assert.equal(after.perp!.equity, st.perp!.equity - fromPhoenix, "Phoenix's part comes out of Phoenix");
  t.diagnostic(`flat: ${usd(piece)} shares → ${money(flatPaid)} (idle only); margin on Phoenix: ${money(fromIdle)} from idle + ${money(fromPhoenix)} from Phoenix`);
});

test("LP: two holders entering at different share values are treated fairly: each earns the vault's return from their own entry, no deposit or withdrawal moves value between holders", async (t) => {
  const w = load();
  await w.postMarks();
  const carol = w.newLp("Carol", usdcIn(20_000));
  const dave = w.newLp("Dave", usdcIn(20_000));
  const k = w.keeperFor();

  // Carol enters before the week's calls.
  let before = values(await w.read());
  assert.equal(await w.deposit(carol, usdcIn(20_000)), undefined);
  const carolShares = w.sharesOf(carol.key.publicKey);
  othersKept(before.supply, before, values(await w.read()), "Carol's deposit");
  await tick(w, k, "write");
  const carolIn = values(await w.read()).exitPerShare;

  // A calm week: the calls are written, hedged, and expire out of the money.
  await fill(w, "openShort");
  for (const price of [3_520, 3_480, 3_540, 3_500]) {
    await w.advance(DAY);
    await w.moveSpot(price);
    await tick(w, k, `ETH at $${price}`);
  }
  const leg = (await w.read()).position.legs[0];
  await w.jumpTo(w.meta.expiry + 60, false);
  await w.settle(leg.series);
  await tick(w, k, "settled");
  await w.advance(60);
  let st = (await tick(w, k, "margin home")).st;
  assert.equal(st.perp!.positionLots, 0n);
  const mid = values(st);
  assert.ok(mid.exitPerShare > carolIn, "the week earned");

  // Dave enters at the higher share value, after the week Carol was paid for.
  before = mid;
  assert.equal(await w.deposit(dave, usdcIn(20_000)), undefined);
  const daveShares = w.sharesOf(dave.key.publicKey);
  othersKept(before.supply, before, values(await w.read()), "Dave's deposit");
  assert.ok(daveShares < carolShares, "his dollars buy fewer shares");

  // Both leave together, from idle (the vault is flat): each is paid their shares at one share value.
  st = await w.read();
  const v = values(st);
  const carolOut = withdrawalPayout(v.exit, carolShares, v.supply);
  const carolUsdc = w.usdcOf(carol.key.publicKey);
  assert.equal(await w.withdraw(carol, carolShares), undefined);
  assert.equal(w.usdcOf(carol.key.publicKey) - carolUsdc, carolOut);
  const v2 = values(await w.read());
  othersKept(v2.supply, v, v2, "Carol's withdrawal");
  const daveOut = withdrawalPayout(v2.exit, daveShares, v2.supply);
  const daveUsdc = w.usdcOf(dave.key.publicKey);
  assert.equal(await w.withdraw(dave, daveShares), undefined);
  assert.equal(w.usdcOf(dave.key.publicKey) - daveUsdc, daveOut);
  const v3 = values(await w.read());
  othersKept(v3.supply, v2, v3, "Dave's withdrawal");

  // Dave gets his deposit back (he entered after the week); Carol gets hers with the week's return.
  assert.ok(abs(daveOut - usdcIn(20_000)) <= 10_000n, `Dave: ${money(daveOut)} for his $20,000`);
  const weekReturn = mid.exitPerShare / carolIn - 1;
  const carolReturn = Number(carolOut) / 20_000e6 - 1;
  const carolExpected = Number(carolShares) * mid.exitPerShare;
  assert.ok(Math.abs(Number(carolOut) - carolExpected) <= 10_000, `Carol: ${money(carolOut)}, her shares at the week's closing value`);
  t.diagnostic(
    `share value: ${perShare(carolIn)} when Carol entered, ${perShare(mid.exitPerShare)} when Dave did (${(weekReturn * 100).toFixed(3)}% for the week); ` +
      `Carol ${usd(carolShares)} shares → ${money(carolOut)} (${(carolReturn * 100).toFixed(3)}%), Dave ${usd(daveShares)} shares → ${money(daveOut)}`,
  );
});

test("LP: deposits close by the keeper's switch and the admin's caps (DepositsClosed, DepositTooLarge, NavCapReached); withdrawals never close", { skip: !fs.existsSync(LAUNCH_FILE) && "scripts/config/gamma-vaults.json is not beside this repo" }, async (t) => {
  const w = load();
  await w.postMarks();
  const carol = w.newLp("Carol", usdcIn(300_000));
  assert.equal(await w.deposit(carol, usdcIn(1_000)), undefined);

  // The keeper closes deposits (premiums too thin to be worth the risk); a stranger may not.
  assert.equal(await w.setDepositsOpen(false), undefined);
  assert.equal((await w.read()).vault.params.depositsOpen, false);
  assert.equal(await w.deposit(carol, usdcIn(1_000)), "DepositsClosed");
  assert.equal(await w.withdraw(carol, w.sharesOf(carol.key.publicKey) / 2n), undefined, "withdrawals go on");
  assert.equal(await w.setDepositsOpen(true, w.svm.funded()), "Unauthorized");
  assert.equal(await w.setDepositsOpen(true), undefined);

  // The launch caps: $100,000 a deposit, the vault worth at most $250,000.
  const { params } = launchCaps();
  assert.equal(await w.updateParams(asChange(params)), undefined);
  assert.equal(await w.deposit(carol, params.maxDepositUsd + 1n), "DepositTooLarge");
  assert.equal(await w.deposit(carol, params.maxDepositUsd), undefined, "a deposit at the cap");
  const v = values(await w.read());
  const room = params.maxNavUsd - v.entry;
  assert.ok(room > 0n && room < params.maxDepositUsd);
  assert.equal(await w.deposit(carol, room + 1n), "NavCapReached");
  assert.equal(await w.deposit(carol, room), undefined, "up to the vault's cap exactly");
  assert.equal(values(await w.read()).entry, params.maxNavUsd);
  t.diagnostic(`the vault filled to its launch cap ${money(params.maxNavUsd)}: the last deposit ${money(room)}`);
});

/* 3. HEDGED, NOT NAKED */

test("hedged: after the write is filled the next tick buys the long to Σ delta × calls, and every tick after keeps it within the band as delta moves; never over the calls, never short", async (t) => {
  const { w, k, second } = await hedged();
  let st = second.st;
  assert.deepEqual(sent(second.r).slice(0, 2), ["moveMargin", "hedge"], "margin into Phoenix first, then the long");
  const first = assertHedged(w, st, "after the fill");
  assert.equal(first.lots, first.target, "bought to the target exactly");
  const held = (st.perp!.positionLots * st.perp!.markTicks * st.vault.tickSize) as bigint;
  assert.ok(st.perp!.effective * 10_000n >= held * st.vault.params.marginBps, "Phoenix holds at least the vault's margin floor behind it");
  const rows = [`fill: Σ delta × calls ${first.exposure.toFixed(3)} ETH → ${first.lots} lots`];
  for (const price of [3_560, 3_620, 3_540, 3_450, 3_380, 3_480, 3_600]) {
    await w.advance(6 * HOUR);
    await w.moveSpot(price);
    const { r, st: now } = await tick(w, k, `ETH at $${price}`);
    st = now;
    const h = assertHedged(w, st, `ETH at $${price}`);
    rows.push(`$${price}: ${h.exposure.toFixed(3)} → ${h.lots} lots (${sent(r).filter((x) => x === "hedge").length ? "traded" : "held"})`);
  }
  t.diagnostic(`the long against Σ delta × calls (ETH, 1,000 lots each): ${rows.join("; ")}`);
});

test("hedged: the chain holds the long whoever sends: over the calls or under zero (PerpOutOfRange), margin under the floor (MarginTooThin), past the day's budget (RebalanceLimitReached)", async (t) => {
  const { w, k, second } = await hedged();
  const st = second.st;
  const { callLots } = deltaTarget(w, st);
  const lots = st.perp!.positionLots;
  assert.equal(await w.byHand({ kind: "hedge", buy: true, lots: callLots - lots + 1n, reason: "by hand" }), "PerpOutOfRange", "a long over the calls written");
  assert.equal(await w.byHand({ kind: "hedge", buy: false, lots: lots + 1n, reason: "by hand" }), "PerpOutOfRange", "a short");
  assert.equal(await w.byHand({ kind: "moveMargin", intoPhoenix: false, amount: st.perp!.withdrawable, reason: "by hand" }), "MarginTooThin", "the margin behind the long");
  assert.equal(await w.byHand({ kind: "hedge", buy: false, lots: lots, reason: "by hand" }, false), undefined, "selling it all is always allowed");

  // The daily budget, set low by the admin: the keeper buys what it allows and says so; the chain refuses more.
  assert.equal(await w.updateParams({ maxRebalanceUsd: 5_000_000_000n }), undefined);
  await w.advance(HOUR);
  await w.moveSpot(3_700);
  const lotUsd = st.perp!.markTicks * st.vault.tickSize;
  assert.equal(await w.byHand({ kind: "hedge", buy: true, lots: 5_000_000_000n / lotUsd + 200n, reason: "by hand" }), "RebalanceLimitReached");
  const { r, st: after } = await tick(w, k, "ETH at $3,700, a $5,000 day");
  noted(r, /the day's rebalance budget leaves room for \d+ of \d+ lots/);
  const bought = after.perp!.positionLots - lots;
  assert.ok(bought > 0n, "it buys what the budget allows");
  const used = BigInt(after.vault.rebalanceWindowUsd);
  assert.ok(used <= 5_000_000_000n, `the bucket holds ${money(used)} of $5,000`);
  t.diagnostic(`the long ${lots} lots of ${callLots} the calls allow; a $5,000 day lets it add ${bought} lots at $3,700`);
});

/* 4. A CALM WEEK, A RALLY, A CRASH */

test("a calm week: write, fill, hedge, expire out of the money, settle: the collateral comes back and the share value is up by the premium less the hedge's cost, to the cent", async (t) => {
  const w = load();
  await w.postMarks();
  const k = w.keeperFor();
  const t1 = await tick(w, k, "write");
  const start = values(t1.st);
  const filled = await fill(w, "openShort");
  const premium = filled.hedge - spread(t1.st.venue.limits, filled.intent.amount);
  const reports: VaultReport[] = [];
  await w.advance(2);
  let step = await tick(w, k, "hedge");
  reports.push(step.r);
  for (const price of [3_520, 3_480, 3_550, 3_510, 3_460, 3_530]) {
    await w.advance(DAY - 120);
    await w.moveSpot(price);
    step = await tick(w, k, `ETH at $${price}`);
    reports.push(step.r);
    assertHedged(w, step.st, `ETH at $${price}`);
    assert.ok(!step.st.position.intents.some((i) => i.kind === "closeShort"), "nothing bought back in a calm week");
  }
  const leg = step.st.position.legs[0];
  await w.jumpTo(w.meta.expiry + 60, false);
  await w.settle(leg.series, 3_530);
  const idleBefore = (await w.read()).idle;
  step = await tick(w, k, "expired out of the money: settled");
  reports.push(step.r);
  assert.equal(sent(step.r)[0], "settle");
  assert.match(step.r.steps[0].action.reason, /settled at \$3,530: [\d.]+ calls owe \$0, \$[\d,.]+ of collateral comes back/);
  assert.equal(step.st.position.legs.length, 0);
  assert.equal(step.st.idle - idleBefore - marginMoved(step.r).out + marginMoved(step.r).into, leg.collateral, "all the collateral is back in idle");
  assert.equal(step.st.perp!.positionLots, 0n, "the long goes with the calls");
  await w.advance(60);
  step = await tick(w, k, "margin home");
  reports.push(step.r);
  const end = values(step.st);
  assert.equal(end.phoenix, 0n, "nothing left on Phoenix");
  assert.equal(end.exit, end.idle, "the vault is its idle USDC again");
  assert.equal(end.supply, start.supply);

  const { into, out } = marginMoved(...reports);
  const perpPnl = out - into;
  assert.equal(end.exit - start.exit, premium + perpPnl, "the week's gain is the premium and the perp's P&L, to the cent");
  assert.ok(perpPnl < 0n, "the hedge costs: Phoenix's fees, and a short-gamma book rebalanced buys high and sells low");
  assert.ok(end.exit > start.exit, "the week earned");
  const perShareGain = end.exitPerShare - start.exitPerShare;
  t.diagnostic(
    `calm week: ${usd(filled.intent.amount)} $3,700 calls for ${money(premium)} net (Derive's bid ${filled.price.toFixed(2)} less its fee ${money(BigInt(Math.round(filled.fee * 1e6)))} and the venue's spread); ` +
      `the perp ${money(perpPnl)}; share value ${perShare(start.exitPerShare)} → ${perShare(end.exitPerShare)} (+${perShare(perShareGain)} a share, ` +
      `${((perShareGain / start.exitPerShare) * 100).toFixed(3)}% for the week; the premium alone ${perShare(Number(premium) / Number(start.supply))} a share)`,
  );
});

/** A hedged book, then a rally with Derive's book six volatility points either side, until the calls are bought back. */
async function rally(t: TestContext, band: number) {
  const { w, k: writer } = await hedged();
  const k = w.keeperFor(undefined, { pauseWrites: true });
  if (band !== 500) assert.equal(await w.updateParams({ optionBandBps: band }), undefined, `the admin widens the band to ${band / 100}%`);
  const before = values(await w.read());
  const calls = (await w.read()).position.legs[0].amount;
  w.derive.ivSpread = 0.06;
  const notes: string[] = [];
  let covered: Awaited<ReturnType<typeof fill>> | undefined;
  let coveredAt = 0;
  let perpGain = 0n;
  for (const price of [3_650, 3_820, 3_900]) {
    await w.advance(6 * HOUR);
    const equity = (await w.read()).perp!.equity;
    await w.moveSpot(price);
    perpGain += (await w.read()).perp!.equity - equity;
    const { r, st } = await tick(w, k, `ETH at $${price}`);
    const q = w.derive.quote(w.meta.expiry, 3_700);
    if (!sent(r).includes("cover")) {
      assertHedged(w, st, `ETH at $${price}`);
      if (q.delta >= S.closeDelta) {
        noted(r, /Derive's delta 0\.\d+ reached 0\.65, but buying back costs \$[\d,.]+ on Derive with its fee, more than the vault may pay/);
        notes.push(`$${price} (delta ${q.delta.toFixed(2)}, ask ${q.ask.toFixed(2)} on a mark of ${q.mark.toFixed(2)}): no buy-back, more than the vault may pay`);
        const ask = BigInt(Math.ceil((q.ask * usd(calls) + 0) * 1e6));
        assert.equal(await w.byHand({ kind: "cover", series: st.position.legs[0].series, amount: calls, maxUsdc: ask, reason: "by hand" }), "PriceOutOfBand", "the chain refuses Derive's ask past the band");
      }
      continue;
    }
    assert.ok(q.delta >= S.closeDelta);
    assert.match(r.steps.find((s) => s.action.kind === "cover")!.action.reason, /Derive's delta 0\.\d+ reached 0\.65; buy back/);
    const cover = st.position.intents.find((i) => i.kind === "closeShort")!;
    assert.equal(cover.amount, calls, "every call");
    covered = await fill(w, "closeShort");
    coveredAt = price;
    notes.push(`$${price} (delta ${q.delta.toFixed(2)}): bought back at ${covered.price.toFixed(2)} + ${money(BigInt(Math.round(covered.fee * 1e6)))} fee`);
    break;
  }
  assert.ok(covered, "the calls are bought back");
  await w.advance(2);
  const { r, st } = await tick(w, k, "the long sold");
  assert.deepEqual(sent(r)[0], "hedge");
  assert.equal(st.perp!.positionLots, 0n, "no calls, no long");
  assert.equal(st.position.legs.length, 0);
  const after = values(st);
  return { w, writer, before, after, covered: covered!, coveredAt, notes, perpGain, calls };
}

test("a rally at the launch band (option_band_bps 500): delta crosses 0.65 but Derive's ask is past the band, so no buy-back and a note; the buy-back goes out once the call is deep enough in the money", async (t) => {
  const r = await rally(t, 500);
  assert.equal(r.coveredAt, 3_900, "not at $3,820, where delta crossed 0.65; at $3,900");
  assert.ok(r.perpGain > 0n, "the long gained in the rally");
  const pnl = r.after.exitPerShare - r.before.exitPerShare;
  assert.ok(pnl < 0, "the calls lost more than the long made");
  t.diagnostic(`band 5%: ${r.notes.join("; ")}; the long made ${money(r.perpGain)}; P&L ${perShare(pnl)} a share (${perShare(r.before.exitPerShare)} → ${perShare(r.after.exitPerShare)})`);
});

test("a rally after update_gamma_vault widens the band to 1,500: the buy-back goes out as delta crosses 0.65, and the long is sold with the calls", async (t) => {
  const r = await rally(t, 1_500);
  assert.equal(r.coveredAt, 3_820, "at $3,820, the 0.65 crossing");
  assert.equal(BigInt(r.w.vaultRaw().params.optionBandBps), 1_500n);
  const pnl = r.after.exitPerShare - r.before.exitPerShare;
  assert.ok(pnl < 0);
  t.diagnostic(`band 15%: ${r.notes.join("; ")}; the long made ${money(r.perpGain)}; P&L ${perShare(pnl)} a share (${perShare(r.before.exitPerShare)} → ${perShare(r.after.exitPerShare)})`);
});

test("a crash: the long loses, the calls gain, the keeper sells the long down to the calls' delta, and the stress regime stops new writes", async (t) => {
  const { w, k, second } = await hedged();
  const before = values(second.st);
  const book = (st: VaultState) => valuePosition(st.position, st.series, st.spot!.usdc, st.now, st.venue.limits).exitValue;
  const lots = second.st.perp!.positionLots;
  const optionsBefore = book(second.st);
  // ETH falls 15% in an hour; realized volatility over the last days doubles the month's, and Derive's IV jumps.
  w.derive.rvRecent = 1.1;
  w.derive.iv = 0.85;
  await w.advance(HOUR);
  await w.moveSpot(2_975);
  let st = await w.read();
  const perpLoss = before.phoenix - st.perp!.equity;
  const expectedLoss = (lots * 525_000_000n) / 1_000n;
  assert.ok(abs(perpLoss - expectedLoss) <= expectedLoss / 100n, `the long lost ${money(perpLoss)}, its ${lots} lots × $525`);
  const callsGain = book(st) - optionsBefore;
  assert.ok(callsGain > 0n, `the calls gained ${money(callsGain)}`);
  const { r, st: after } = await tick(w, k, "ETH at $2,975");
  st = after;
  assert.deepEqual(sent(r), ["hedge"], "the long sold down to the calls' delta");
  assertHedged(w, st, "after the crash");
  noted(r, /write: no writes: stress: realized 110\.0% over the last days against [\d.]+% over the month/);
  assert.ok(!st.position.intents.some((i) => i.kind === "openShort"), "nothing written into it");
  const pnl = values(st).exitPerShare - before.exitPerShare;
  assert.ok(pnl < 0, "short gamma loses on a large move either way");
  t.diagnostic(`crash to $2,975: the long lost ${money(perpLoss)} (${lots} lots), the calls gained ${money(callsGain)}; the long cut to ${st.perp!.positionLots} lots; P&L ${perShare(pnl)} a share`);
});

/* 5. NEAR EXPIRY: WHICH LEG, WHICH EXPIRY */

/**
 * Two series held: this week's $3,700 calls written at half size, then, a day before their expiry, next week's calls
 * written by the keeper into the room left (this week's calls are too close to expiry and too far out of the money to
 * write: under 0.10 delta). Returns the world with both legs filled and hedged.
 */
async function twoSeries(strategy: Partial<Strategy> = {}) {
  const w = load();
  await w.postMarks();
  const half = w.keeperFor(undefined, { ...strategy, utilizationBps: 4_500 });
  await tick(w, half, "this week's calls, half size");
  await fill(w, "openShort");
  await w.advance(2);
  await tick(w, half, "hedge");
  const nextExpiry = w.meta.expiry + 7 * DAY;
  await w.listSeries(nextExpiry, w.meta.strikes);
  await w.jumpTo(w.meta.expiry - DAY + HOUR);
  const k = w.keeperFor(undefined, strategy);
  let { r, st } = await tick(w, k, "a day before this week's expiry");
  assert.ok(sent(r).includes("write"));
  const write = st.position.intents.find((i) => i.kind === "openShort")!;
  assert.equal(st.series.get(write.series.toBase58())!.expiry, nextExpiry, "the write goes to next week's expiry");
  await fill(w, "openShort");
  await w.advance(2);
  ({ r, st } = await tick(w, k, "both legs hedged"));
  const legOf = (expiry: number) => st.position.legs.find((l) => st.series.get(l.series.toBase58())!.expiry === expiry)!;
  const near = legOf(w.meta.expiry);
  const far = legOf(nextExpiry);
  assert.ok(near && far, "two series held, two expiries");
  assert.equal(st.position.legs.length, MAX_GAMMA_SERIES, "the vault's series cap");
  assertHedged(w, st, "both legs");
  return { w, k, nextExpiry, near, far };
}

test("near expiry, two series held, a day before the near one, ETH rallies through the strike: the keeper buys back the near leg (its delta crosses 0.65 first: the book's gamma is there) and leaves next week's", async (t) => {
  const { w, k, nextExpiry, near, far } = await twoSeries();
  const rows: string[] = [];
  let r!: VaultReport;
  let st!: VaultState;
  for (const price of [3_640, 3_780]) {
    await w.advance(HOUR);
    await w.moveSpot(price);
    const qn = w.derive.quote(w.meta.expiry, 3_700);
    const qf = w.derive.quote(nextExpiry, 3_700);
    rows.push(`$${price}: near (${((w.meta.expiry - w.now()) / HOUR).toFixed(0)}h) delta ${qn.delta.toFixed(2)} gamma ${qn.gamma.toFixed(5)}, far delta ${qf.delta.toFixed(2)} gamma ${qf.gamma.toFixed(5)}`);
    ({ r, st } = await tick(w, k, `ETH at $${price}`));
  }
  const qn = w.derive.quote(w.meta.expiry, 3_700);
  const qf = w.derive.quote(nextExpiry, 3_700);
  assert.ok(qn.delta >= S.closeDelta && qf.delta < S.closeDelta, "the near leg past the danger line, the far one under it");
  assert.ok(qn.gamma > qf.gamma, "the near leg carries more gamma per call");
  const covers = st.position.intents.filter((i) => i.kind === "closeShort");
  assert.equal(covers.length, 1, "one buy-back");
  assert.ok(covers[0].series.equals(near.series), "of this week's calls");
  assert.equal(covers[0].amount, near.amount, "all of them");
  const reason = r.steps.find((s) => s.action.kind === "cover")!.action.reason;
  assert.match(reason, /Derive's delta 0\.\d+ reached 0\.65/);
  assert.equal(st.position.legs.find((l) => l.series.equals(far.series))!.closing, 0n, "next week's calls are held");

  await fill(w, "closeShort");
  await w.advance(2);
  ({ r, st } = await tick(w, k, "the near leg bought back"));
  assert.equal(st.position.legs.length, 1);
  assert.ok(st.position.legs[0].series.equals(far.series));
  const h = assertHedged(w, st, "the long follows next week's calls alone");
  t.diagnostic(`${rows.join("; ")}; bought back the ${new Date(w.meta.expiry * 1000).toISOString().slice(0, 10)} leg: ${reason.split(";")[0]}; the long now ${h.lots} lots for next week's ${usd(far.amount)} calls`);
});

test("the defaults (closeDelta 0.9), near expiry, ETH rallies through the near strike: the near leg is held while its delta climbs past 0.65, the long growing with it; at 0.9 it is bought back, next week's held", async (t) => {
  const D = { closeDelta: DEFAULT_STRATEGY.closeDelta, minSizeShareBps: DEFAULT_STRATEGY.minSizeShareBps };
  assert.equal(D.closeDelta, 0.9);
  const { w, k, nextExpiry, near, far } = await twoSeries(D);
  const rows: string[] = [];
  let r!: VaultReport;
  let st!: VaultState;
  let heldPast065 = false;
  for (const price of [3_640, 3_700, 3_760, 3_800, 3_840, 3_880, 3_920, 3_980]) {
    await w.advance(HOUR);
    await w.moveSpot(price);
    const qn = w.derive.quote(w.meta.expiry, 3_700);
    ({ r, st } = await tick(w, k, `ETH at $${price}`));
    const covered = st.position.intents.some((i) => i.kind === "closeShort");
    rows.push(`$${price}: near delta ${qn.delta.toFixed(2)}${covered ? " bought back" : ""}`);
    if (qn.delta < D.closeDelta) {
      assert.ok(!covered, `delta ${qn.delta.toFixed(2)} under 0.9: no buy-back`);
      assertHedged(w, st, `ETH at $${price}, the near leg held at delta ${qn.delta.toFixed(2)}`);
      if (qn.delta >= 0.65) heldPast065 = true;
      continue;
    }
    assert.ok(covered, `delta ${qn.delta.toFixed(2)}: bought back`);
    break;
  }
  assert.ok(heldPast065, "the near leg was held past the old 0.65 line");
  const covers = st.position.intents.filter((i) => i.kind === "closeShort");
  assert.equal(covers.length, 1, "one buy-back");
  assert.ok(covers[0].series.equals(near.series), "of this week's calls");
  assert.equal(covers[0].amount, near.amount, "all of them");
  const reason = r.steps.find((x) => x.action.kind === "cover")!.action.reason;
  assert.match(reason, /Derive's delta 0\.\d+ reached 0\.9/);
  assert.ok(w.derive.quote(nextExpiry, 3_700).delta < D.closeDelta, "next week's calls under the line");
  assert.equal(st.position.legs.find((l) => l.series.equals(far.series))!.closing, 0n, "next week's calls are held");

  await fill(w, "closeShort");
  await w.advance(2);
  ({ r, st } = await tick(w, k, "the near leg bought back"));
  assert.equal(st.position.legs.length, 1);
  const h = assertHedged(w, st, "the long follows next week's calls alone");
  t.diagnostic(`${rows.join("; ")}; ${reason.split(";")[0]}; the long now ${h.lots} lots for next week's ${usd(far.amount)} calls`);
});

test("near expiry, two series held, a day before the near one, ETH calm: the near leg is left to expire (under 48 hours a buy-back only pays Derive's fee), next week's is held, and at expiry the near leg settles and its collateral comes back", async (t) => {
  const { w, k, nextExpiry, near, far } = await twoSeries();
  let r!: VaultReport;
  let st!: VaultState;
  assert.ok(w.derive.quote(nextExpiry, 3_700).delta < S.closeDelta, "next week's calls are under the danger line");
  for (const price of [3_520, 3_490]) {
    await w.advance(4 * HOUR);
    await w.moveSpot(price);
    ({ r, st } = await tick(w, k, `ETH at $${price}`));
    assert.ok(!sent(r).includes("cover"), "no buy-back");
    assertHedged(w, st, `ETH at $${price}`);
  }
  const qn = w.derive.quote(w.meta.expiry, 3_700);
  const hoursLeft = (w.meta.expiry - w.now()) / HOUR;
  assert.ok(qn.delta < 0.1 && hoursLeft < S.takeProfitMinHours, `the near leg: delta ${qn.delta.toFixed(3)}, ${hoursLeft.toFixed(0)}h left, under the ${S.takeProfitMinHours}h the take-profit and idle-capital rules need`);
  const ask = qn.ask * usd(near.amount);
  const fee = 0.5 + Math.min(0.0003 * qn.index, 0.125 * qn.ask) * usd(near.amount);
  assert.equal(st.position.legs.length, 2, "both legs still held");

  // At expiry, out of the money: settled for nothing owed, all its collateral back. Next week's carries on, hedged.
  await w.jumpTo(w.meta.expiry + 60, false);
  await w.postMarks();
  await w.settle(near.series, 3_490);
  const before = await w.read();
  ({ r, st } = await tick(w, k, "this week's leg settled"));
  assert.equal(sent(r)[0], "settle");
  const moved = marginMoved(r);
  // The freed collateral is redeployed at once: the keeper writes more of next week's calls into the room it left.
  const rewrite = st.position.intents.find((i) => i.kind === "openShort");
  const escrowed = rewrite ? rewrite.escrowed + rewrite.reserved : 0n;
  if (rewrite) assert.ok(rewrite.series.equals(far.series), "more of next week's calls, the series cap's other slot now free");
  assert.equal(st.idle - before.idle - moved.out + moved.into + escrowed, near.collateral, "all of the near leg's collateral back in idle");
  assert.equal(st.position.legs.length, 1);
  assert.ok(st.position.legs[0].series.equals(far.series), "next week's calls carry on");
  assertHedged(w, st, "the long for next week's calls");
  t.diagnostic(
    `left to expire: ${usd(near.amount)} near calls at delta ${qn.delta.toFixed(3)} with ${hoursLeft.toFixed(0)}h left (buying back: ${ask.toFixed(2)} on Derive + ${fee.toFixed(2)} fee); ` +
      `settled worthless, ${money(near.collateral)} back; next week's ${usd(far.amount)} calls held${rewrite ? `, ${usd(rewrite.amount)} more written with the freed collateral` : ""}`,
  );
});

test("near expiry, inside the venue's cutoff, ETH through the strike: no buy-back (a note: it settles at expiry), the chain refuses one (SeriesExpiring); settled in the money, the calls pay their intrinsic value and the rest of the collateral comes back", async (t) => {
  const { w, k } = await hedged();
  const st0 = await w.read();
  const leg = st0.position.legs[0];
  const cutoff = st0.venue.limits.cutoffSecs;
  await w.jumpTo(w.meta.expiry - cutoff / 2);
  await w.moveSpot(3_800);
  let { r, st } = await tick(w, k, "30 minutes to expiry, ETH at $3,800");
  noted(r, /Derive's delta [01]\.\d+ reached 0\.65, but the venue's cutoff has passed \(it settles at expiry\)/);
  assert.ok(!st.position.intents.some((i) => i.kind === "closeShort"), "no buy-back");
  assert.equal(await w.byHand({ kind: "cover", series: leg.series, amount: leg.amount, maxUsdc: 1_000_000n, reason: "by hand" }), "SeriesExpiring");
  assert.ok(st.perp!.positionLots <= contractsToLots(leg.amount, st.vault.baseLotDecimals), "the long never over the calls");

  await w.jumpTo(w.meta.expiry + 60, false);
  await w.settle(leg.series, 3_800);
  const before = await w.read();
  ({ r, st } = await tick(w, k, "settled at $3,800"));
  assert.equal(sent(r)[0], "settle");
  const owed = perContract(intrinsic(before.series.get(leg.series.toBase58())!, 3_800_000_000n), leg.amount);
  assert.match(r.steps[0].action.reason, new RegExp(`settled at \\$3,800: ${usd(leg.amount)} calls owe \\$${usd(owed).toLocaleString("en-US", { maximumFractionDigits: 2 }).replace(/\./g, "\\.")}`));
  const moved = marginMoved(r);
  assert.equal(st.idle - before.idle - moved.out + moved.into, leg.collateral - owed, "the collateral less $100 a call comes back");
  assert.equal(st.perp!.positionLots, 0n, "the long goes with the calls");
  t.diagnostic(`settled at $3,800: ${usd(leg.amount)} calls owe ${money(owed)} of ${money(leg.collateral)} collateral`);
});

test("after expiry: before the operator settles, the vault cannot be valued (no writes; deposits and withdrawals wait, OptionMarkStale); settled, the collateral is back; under stress no roll; calm again, the keeper rolls into next week's series", async (t) => {
  const w = load();
  await w.postMarks();
  const carol = w.newLp("Carol", usdcIn(10_000));
  assert.equal(await w.deposit(carol, usdcIn(5_000)), undefined);
  const k = w.keeperFor();
  await tick(w, k, "write");
  await fill(w, "openShort");
  await w.advance(2);
  await tick(w, k, "hedge");
  const leg = (await w.read()).position.legs[0];

  await w.jumpTo(w.meta.expiry + 60, false);
  let { r, st } = await tick(w, k, "expired, not settled");
  noted(r, /defend: \$3,700 call of .* expired: it waits for the operator's settlement/);
  noted(r, /write: no writes: series \w+ expired and waits for settlement/);
  assert.equal(await w.withdraw(carol, 1_000_000n), "OptionMarkStale", "holders wait for the settlement");
  assert.equal(await w.deposit(carol, usdcIn(1_000)), "OptionMarkStale");
  assert.equal(await w.request(carol, 1_000_000n), undefined, "but may queue");

  // The operator lists next week's calls and settles this week's; ETH's last days ran hot.
  const nextExpiry = w.meta.expiry + 7 * DAY;
  await w.listSeries(nextExpiry, w.meta.strikes);
  await w.settle(leg.series, 3_500);
  w.derive.rvRecent = 0.9;
  const before = await w.read();
  ({ r, st } = await tick(w, k, "settled, under stress"));
  assert.equal(sent(r)[0], "settle");
  assert.ok(sent(r).includes("claim"), "Carol's request is paid with the collateral back");
  assert.equal(w.requestOf(carol.key.publicKey), undefined);
  noted(r, /write: no writes: stress/);
  assert.ok(!st.position.intents.some((i) => i.kind === "openShort"), "no roll into a stressed market");
  assert.ok(st.idle > before.idle, "the collateral is back in idle");

  // Calm again: the roll.
  w.derive.rvRecent = undefined;
  await w.advance(HOUR);
  ({ r, st } = await tick(w, k, "calm: the roll"));
  assert.ok(sent(r).includes("write"));
  const write = st.position.intents.find((i) => i.kind === "openShort")!;
  const series = st.series.get(write.series.toBase58())!;
  assert.equal(series.expiry, nextExpiry, "into next week's series");
  const spot = st.spot!.usdc;
  assert.ok(series.strike >= spot + spot / 20n && series.strike <= spot + spot / 4n, "5% to 25% out of the money");
  await fill(w, "openShort");
  await w.advance(2);
  ({ st } = await tick(w, k, "next week's calls hedged"));
  assertHedged(w, st, "next week's calls");
  t.diagnostic(`rolled into the ${usd(series.strike)} call of ${new Date(nextExpiry * 1000).toISOString().slice(0, 10)}: ${usd(write.amount)} calls`);
});

/* 6. WIND DOWN */

test("windDown at a band Derive's ask fits (1,500): every call bought back, the long to zero, all margin home to the cent, and the queue paid in full", async (t) => {
  const w = load();
  await w.postMarks();
  const carol = w.newLp("Carol", usdcIn(40_000));
  assert.equal(await w.deposit(carol, usdcIn(40_000)), undefined);
  const k = w.keeperFor(undefined, { fullSizeVolEdge: 0.1 });
  await tick(w, k, "write, full size");
  await fill(w, "openShort");
  await w.advance(2);
  await tick(w, k, "hedge");
  const shares = w.sharesOf(carol.key.publicKey);
  assert.equal(await w.request(carol, shares), undefined, "Carol queues all her shares");
  assert.equal(await w.updateParams({ optionBandBps: 1_500 }), undefined);

  const closing = w.keeperFor(undefined, { windDown: true });
  const carolBefore = w.usdcOf(carol.key.publicKey);
  const kinds: string[] = [];
  let st!: VaultState;
  for (let i = 0; i < 8; i++) {
    await w.advance(2);
    const step = await tick(w, closing, `wind down ${i + 1}`);
    st = step.st;
    kinds.push(sent(step.r).join("+") || "nothing");
    assert.ok(!sent(step.r).includes("write"), "no writes");
    assert.ok(!step.r.steps.some((s) => s.action.kind === "hedge" && s.action.buy), "the long is never grown");
    if (i === 0) {
      assert.ok(sent(step.r).includes("cover"));
      assert.match(step.r.steps.find((s) => s.action.kind === "cover")!.action.reason, /winding down \(the strategy's windDown\): every call is bought back/);
      noted(step.r, /winding down \(the strategy's windDown\): no writes/);
    }
    if (st.position.intents.some((x) => x.kind === "closeShort")) await fill(w, "closeShort");
    if (sent(step.r).length === 0) break;
  }
  assert.equal(st.position.legs.length, 0, "every call bought back");
  assert.equal(st.position.intents.length, 0);
  assert.equal(st.perp!.positionLots, 0n, "the long at zero");
  assert.equal(st.perp!.equity, 0n, "all the margin home, to the cent");
  assert.equal(st.perp!.withdrawable, 0n);
  assert.equal(w.requestOf(carol.key.publicKey), undefined, "the queue paid in full");
  assert.equal(st.vault.queuedShares, 0n);
  const v = values(st);
  assert.equal(v.exit, st.idle, "the vault is its idle USDC");
  const paid = w.usdcOf(carol.key.publicKey) - carolBefore;
  t.diagnostic(`ticks: ${kinds.join(" | ")}; Carol paid ${money(paid)} for her $40,000; the vault ends at ${money(v.exit)} idle, ${perShare(v.exitPerShare)} a share`);
});

test("windDown at the launch band (500): Derive's ask is past the band, so the calls are left to settle, the long follows them down, and after settlement the vault ends in idle USDC", async (t) => {
  const { w } = await hedged();
  const closing = w.keeperFor(undefined, { windDown: true });
  await w.advance(2);
  let { r, st } = await tick(w, closing, "wind down at 5%");
  noted(r, /winding down \(the strategy's windDown\): every call is bought back, but buying back costs \$[\d,.]+ on Derive with its fee, more than the vault may pay/);
  assert.ok(!sent(r).includes("cover"));
  assert.equal(st.position.legs.length, 1, "the calls stay, to settle");
  assertHedged(w, st, "the long still hedges them");
  for (const price of [3_480, 3_450]) {
    await w.advance(2 * DAY);
    await w.moveSpot(price);
    ({ r, st } = await tick(w, closing, `ETH at $${price}`));
    assert.ok(!sent(r).includes("write"));
    assertHedged(w, st, `ETH at $${price}`);
  }
  const leg = st.position.legs[0];
  await w.jumpTo(w.meta.expiry + 60, false);
  await w.settle(leg.series, 3_450);
  for (let i = 0; i < 4; i++) {
    ({ r, st } = await tick(w, closing, `after settlement ${i + 1}`));
    if (sent(r).length === 0) break;
    await w.advance(2);
  }
  assert.equal(st.position.legs.length, 0);
  assert.equal(st.perp!.positionLots, 0n);
  assert.equal(st.perp!.equity, 0n, "all the margin home, to the cent");
  assert.equal(values(st).exit, st.idle, "the vault is its idle USDC");
  t.diagnostic(`left to settle at $3,450; the vault ends at ${money(st.idle)} idle, ${perShare(values(st).exitPerShare)} a share`);
});

/* 7. GATES */

test("gates: no edge, stress, a jump, an inverted term structure: no writes and no order on the venue; calm again, a write", async (t) => {
  const w = load();
  await w.postMarks();
  const k = w.keeperFor();
  const noWrite = async (label: string, pattern: RegExp) => {
    const before = await w.read();
    const { r, st } = await tick(w, k, label);
    assert.ok(!sent(r).includes("write"), `${label}: no write`);
    assert.ok(!st.position.intents.some((i) => i.kind === "openShort"), `${label}: no order on the venue`);
    noted(r, pattern);
    if (!sent(r).includes("settle") && !sent(r).includes("claim")) assert.equal(st.idle, before.idle, `${label}: idle untouched`);
    await w.advance(2);
    return r;
  };
  // ETH realizing 70% against Derive's 60%: the bid pays under the forecast.
  w.derive.rv = 0.7;
  await noWrite("no edge", /write: nothing pays: .* bid IV 58\.0% is not 5\.0% over the forecast 73\.5%/);
  w.derive.rv = 0.45;
  // The last three days at 90%: stress, even with Derive at 100%.
  w.derive.iv = 1.0;
  w.derive.rvRecent = 0.9;
  await noWrite("stress", /write: no writes: stress: realized 90\.0% over the last days/);
  w.derive.iv = 0.6;
  w.derive.rvRecent = undefined;
  // A 2% move in the last 15 minutes.
  w.derive.jump = 0.02;
  await noWrite("a jump", /write: no writes: a jump: a [\d.]+σ 15-minute move within the hour \(limit 4σ\)/);
  w.derive.jump = 0;
  // A three-day expiry listed beside the week's, its ATM IV 80% against the week's 60%: the market prices an event
  // in the next three days that past candles cannot see.
  const soon = w.now() + 3 * DAY;
  await w.listSeries(soon, w.meta.strikes);
  await w.advance(HOUR);
  w.derive.ivByExpiry.set(soon, 0.8);
  w.derive.ivByExpiry.set(w.meta.expiry, 0.6);
  await w.postMarks();
  await noWrite("an inverted term structure", /write: no writes: the \d{4}-\d{2}-\d{2} expiry's ATM IV 80\.0% is over the \d{4}-\d{2}-\d{2} expiry's 60\.0% by more than 15%/);
  w.derive.ivByExpiry.clear();
  await w.postMarks();
  const { r } = await tick(w, k, "calm");
  assert.deepEqual(sent(r), ["write"]);
});

test("the program paused: no writes and the long only shrinks; deposits refused; withdrawals, buy-backs and claims go on; unpaused, writes resume", async (t) => {
  const { w, k, second } = await hedged();
  const carol = w.newLp("Carol", usdcIn(10_000));
  assert.equal(await w.deposit(carol, usdcIn(5_000)), undefined);
  await w.pause(true);
  const lots = second.st.perp!.positionLots;

  // ETH rises: the calls' delta grows, but the long may not.
  await w.advance(HOUR);
  await w.moveSpot(3_650);
  let { r, st } = await tick(w, k, "paused, ETH at $3,650");
  noted(r, /perp: .*the vault is paused: the long only shrinks/);
  noted(r, /write: the vault program is paused: no writes/);
  assert.equal(st.perp!.positionLots, lots, "the long is not grown");
  const under = deltaTarget(w, st);
  assert.equal(await w.byHand({ kind: "hedge", buy: true, lots: 10n, reason: "by hand" }), "Paused");
  assert.equal(programErrorOf(await w.io.simulate([(await writeByHand(w, 3_900, 1_000_000n)).ix], w.keeper)), "Paused");
  assert.equal(await w.deposit(carol, usdcIn(1_000)), "Paused");
  assert.equal(await w.withdraw(carol, w.sharesOf(carol.key.publicKey) / 2n), undefined, "holders can always leave");
  assert.equal(await w.request(carol, w.sharesOf(carol.key.publicKey)), undefined);

  // Buying back goes on (the admin widens the band so Derive's ask fits), and the long shrinks with the calls.
  assert.equal(await w.updateParams({ optionBandBps: 1_500 }), undefined);
  await w.advance(HOUR);
  await w.moveSpot(3_820);
  ({ r, st } = await tick(w, k, "paused, ETH at $3,820"));
  assert.ok(sent(r).includes("cover"), "a buy-back while paused");
  assert.ok(sent(r).includes("claim"), "the queue is paid while paused");
  await fill(w, "closeShort");
  await w.advance(2);
  ({ r, st } = await tick(w, k, "paused, the calls gone"));
  assert.ok(r.steps.some((s) => s.status === "sent" && s.action.kind === "hedge" && !s.action.buy), "the long sold");
  assert.equal(st.perp!.positionLots, 0n);

  await w.pause(false);
  await w.advance(2);
  ({ r } = await tick(w, k, "unpaused"));
  assert.ok(sent(r).includes("write"), "writes resume");
  t.diagnostic(`paused with the calls at ${under.exposure.toFixed(3)} delta: the long held at ${lots} lots (${under.target} wanted) until the buy-back`);
});

test("the venue's opens paused: no writes (OpensPaused on chain), while buy-backs and the hedge go on; reopened, writes resume", async (t) => {
  const { w, k } = await hedged();
  assert.equal(await w.setVenueLimits({ openPaused: true }), undefined);
  assert.equal((await w.read()).venue.limits.openPaused, true);
  assert.equal(await w.updateParams({ optionBandBps: 1_500 }), undefined);
  await w.advance(HOUR);
  await w.moveSpot(3_650);
  let { r, st } = await tick(w, k, "opens paused, ETH at $3,650");
  noted(r, /write: the venue has paused opens/);
  assertHedged(w, st, "the hedge goes on");
  assert.equal(programErrorOf(await w.io.simulate([(await writeByHand(w, 3_900, 1_000_000n)).ix], w.keeper)), "OpensPaused");
  await w.advance(HOUR);
  await w.moveSpot(3_820);
  ({ r, st } = await tick(w, k, "opens paused, ETH at $3,820"));
  assert.ok(sent(r).includes("cover"), "buy-backs go on");
  await fill(w, "closeShort");
  await w.advance(2);
  ({ r, st } = await tick(w, k, "the calls gone"));
  assert.equal(st.perp!.positionLots, 0n);
  assert.ok(!sent(r).includes("write"));
  assert.equal(await w.setVenueLimits({ openPaused: false }), undefined);
  await w.advance(2);
  ({ r } = await tick(w, k, "opens resumed"));
  assert.ok(sent(r).includes("write"), "writes resume");
});

test(
  "gates: a call under the vault's premium floor (min_premium_bps) gives way: nothing is written, and the keeper's note says why",
  async () => {
    const w = load();
    await w.postMarks();
    assert.equal(await w.updateParams({ minPremiumBps: 150 }), undefined, "a floor of $52.50 a call at $3,500, over every bid");
    const { r, st } = await tick(w, w.keeperFor(), "a floor over every bid");
    assert.deepEqual(sent(r), ["settle", "claim"]);
    assert.ok(!st.position.intents.some((i) => i.kind === "openShort"), "nothing written");
    const note = r.notes.find((n) => /nothing pays/.test(n));
    assert.ok(note, "a note on why nothing is written");
    assert.match(note, /fails: \S/, `the note names the reason: "${note}"`);
  },
);
