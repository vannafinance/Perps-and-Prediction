/**
 * The short gamma strategy over a year of real markets, every decision made by the keeper's own code.
 *
 * Every 15 minutes of the period, the keeper's four phases (`planPhase`: housekeeping, defend, perp, write) run on a
 * vault state built from a simulated book, exactly as `Keeper.tickVault` runs them: the state read again before each
 * phase, every action of a plan executed in order. The volatility forecast and the regime come from Derive's real
 * index candles (hourly and 15-minute, the windows the live keeper fetches). The option chain is priced from
 * Deribit's DVOL, the 30-day at-the-money implied volatility of BTC and ETH, hour by hour. Actions are filled the way
 * the operator, the venue and Phoenix fill them, within the vault program's caps; a plan the program would refuse is
 * counted as refused (a keeper bug if it ever happens).
 *
 * Real: the asset's path, the implied volatility's level and moves, every decision (bot/src unmodified), the venue's
 * and the vault's arithmetic (`venue.ts`).
 * Assumed (each a flag, so its effect can be measured):
 *   --iv-shift      every option's IV is DVOL plus this (volatility points as a fraction; default 0). DVOL is a 30-day
 *                   IV: weekly calls usually trade near it, under it in calm weeks and over it in spikes;
 *   --skew          IV change per 10% out of the money (default 0: flat). Negative: out-of-the-money calls cheaper;
 *   --half-spread   Derive's book either side of the IV (default 0.02: bid IV 2 points under, ask 2 over);
 *   --funding-apr   funding paid on the long perp (default 0.11, Derive's resting rate of 0.00125% an hour);
 *   --perp-cost-bps the perp fills this far through the index, fee and slippage (default 6);
 *   --band          the vault's `option_band_bps` (default 500, the launch cap);
 *   --rebalance     the vault's `max_rebalance_usd`, perp volume a day (default 50000, the launch cap);
 *   --collateral-bps the vault's `call_collateral_bps` (default 4000); --margin-bps its `margin_bps` (default 5000);
 *   --dailies       the venue lists Derive's daily expiries as well as its Fridays (default: Fridays only);
 *   no term structure (the backwardation gate never fires), fills at once at Derive's bid or ask with its fees and
 *   the venue's $0.20 spread, settlement at the index at 08:00 UTC.
 *
 * Usage:
 *   npx tsx live-test/backtest.ts --asset ETH [--days 365] [--vault 100000] [--band 500] [--set key=value ...]
 *   npx tsx live-test/backtest.ts --asset ETH --compare     the base case and each assumption moved, side by side
 * `--set` overrides a strategy setting (`--set ignoreGates=true`, `--set maxGammaLossBps=300`).
 * Market data is cached under live-test/backtest-data/ (BACKTEST_CACHE to move it).
 */
import { createHash } from "crypto";
import * as fs from "fs";
import * as path from "path";
import { PublicKey } from "@solana/web3.js";
import { DEFAULT_FEES, deriveFee, DeriveClient, instrumentName, OptionQuote } from "../bot/src/derive";
import { black76 } from "../bot/src/greeks";
import { contractsToLots } from "../bot/src/phoenix";
import { VaultState } from "../bot/src/state";
import { Action, bookOf, capital, DEFAULT_STRATEGY, MarketContext, PHASES, planPhase, Quotes, seriesToQuote, Strategy } from "../bot/src/strategy";
import { intrinsic, Limits, perContract, proRata, SeriesView, spread, valueCap } from "../bot/src/venue";
import { Candle, realizedVol, volView } from "../bot/src/vol";

const YEAR = 365 * 86_400;
const DAY = 86_400;
const usdc = (x: number) => BigInt(Math.round(x * 1e6));
const dollars = (x: bigint) => Number(x) / 1e6;
const bmin = (...v: bigint[]) => v.reduce((a, b) => (a < b ? a : b));
const bmax = (...v: bigint[]) => v.reduce((a, b) => (a > b ? a : b));
const money = (x: number) => `${x < 0 ? "-" : ""}$${Math.abs(x).toLocaleString("en-US", { maximumFractionDigits: 0 })}`;
const pct = (x: number, dp = 1) => `${(x * 100).toFixed(dp)}%`;

/* MARKET DATA */

const CACHE = process.env.BACKTEST_CACHE ?? path.join(__dirname, "backtest-data");

async function cached<T>(name: string, load: () => Promise<T>): Promise<T> {
  const file = path.join(CACHE, name);
  if (fs.existsSync(file)) return JSON.parse(fs.readFileSync(file, "utf8"));
  const value = await load();
  fs.mkdirSync(CACHE, { recursive: true });
  fs.writeFileSync(file, JSON.stringify(value));
  return value;
}

/** Derive's index candles in pages under its 5,000-candle limit. */
async function deriveCandles(currency: string, period: number, from: number, to: number): Promise<Candle[]> {
  const derive = new DeriveClient(undefined, 30_000);
  const out = new Map<number, Candle>();
  for (let a = from; a < to; a += 4_800 * period) {
    for (const c of await derive.candles(currency, period, a, Math.min(to, a + 4_800 * period))) out.set(c.t, c);
  }
  return [...out.values()].sort((x, y) => x.t - y.t);
}

/** Deribit's DVOL, hourly: [start of the hour, close as a fraction]. */
async function dvol(currency: string, from: number, to: number): Promise<[number, number][]> {
  const out = new Map<number, number>();
  for (let a = from; a < to; a += 900 * 3_600) {
    const b = Math.min(to, a + 900 * 3_600);
    const url = `https://www.deribit.com/api/v2/public/get_volatility_index_data?currency=${currency}&start_timestamp=${a * 1000}&end_timestamp=${b * 1000}&resolution=3600`;
    const body: any = await fetch(url, { signal: AbortSignal.timeout(30_000) }).then((r) => r.json());
    if (!body?.result?.data) throw new Error(`Deribit DVOL: ${JSON.stringify(body).slice(0, 200)}`);
    for (const [ms, , , , close] of body.result.data as number[][]) out.set(Math.floor(ms / 1000), close / 100);
  }
  return [...out.entries()].sort((x, y) => x[0] - y[0]);
}

interface MarketData {
  hourly: Candle[];
  quarter: Candle[];
  iv: [number, number][];
}

async function loadMarket(asset: string, from: number, to: number): Promise<MarketData> {
  const day = (t: number) => new Date(t * 1000).toISOString().slice(0, 10);
  const tag = `${asset}-${day(from)}-${day(to)}`;
  const [hourly, quarter, iv] = await Promise.all([
    cached(`${tag}-1h.json`, () => deriveCandles(asset, 3_600, from - 32 * DAY, to)),
    cached(`${tag}-15m.json`, () => deriveCandles(asset, 900, from - 4 * DAY, to)),
    cached(`${tag}-dvol.json`, () => dvol(asset, from - 2 * DAY, to)),
  ]);
  return { hourly, quarter, iv };
}

/** Index of the first element whose key is ≥ `t`. */
function lowerBound<T>(xs: T[], t: number, key: (x: T) => number): number {
  let lo = 0;
  let hi = xs.length;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (key(xs[mid]) < t) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}

/* THE VAULT, THE VENUE AND PHOENIX, AS LAUNCHED (scripts/config/gamma-vaults.json, scripts/src/fork/options-venue.ts) */

const LAUNCH = {
  ETH: { maxCalls: 70, baseLotDecimals: 3, strategy: { amountStep: 0.01, minWrite: 0.1 } },
  BTC: { maxCalls: 2.5, baseLotDecimals: 5, strategy: { amountStep: 0.01, minWrite: 0.01 } },
} as const;

const LIMITS: Limits = {
  openPaused: false,
  closePaused: false,
  intentTtlSecs: 600,
  cutoffSecs: 3_600,
  maxIntentUsdc: usdc(100_000),
  settlementBandBps: 200n,
  spreadPerContract: usdc(0.2),
  markTtlSecs: 120,
  priceMaxAgeSecs: 60,
  liquidationDiscountBps: 1_000n,
  shortInitialBps: 2_500n,
  shortMaintenanceBps: 1_500n,
};

/** Phoenix: initial margin a withdrawal must leave, and where an account is liquidated. */
const PHOENIX_INITIAL = 0.1;
const PHOENIX_MAINTENANCE = 0.05;

export interface Settings {
  label: string;
  asset: "ETH" | "BTC";
  start: number;
  end: number;
  stepSecs: number;
  vaultUsd: number;
  band: number;
  /** The vault's `max_rebalance_usd` in dollars (launch: 50,000). */
  rebalanceUsd?: number;
  /** The vault's `call_collateral_bps` and `margin_bps` (launch: 4,000 and 5,000). */
  collateralBps?: number;
  marginBps?: number;
  ivShift: number;
  skew: number;
  halfSpread: number;
  fundingApr: number;
  perpCostBps: number;
  dailies: boolean;
  maxCalls?: number;
  strategy: Partial<Strategy>;
}

interface SimSeries {
  /** The series' address, base58. */
  id: string;
  view: SeriesView;
  strike: number;
  expiry: number;
  name: string;
}

interface SimLeg {
  series: SimSeries;
  amount: bigint;
  collateral: bigint;
}

interface ExpiryLog {
  expiry: number;
  /** The book a day before: strike, calls, delta, distance to the strike. */
  dayBefore: { strike: number; calls: number; delta: number; otm: number }[];
  coversLastDay: { strike: number; calls: number; cost: number; reason: string }[];
  blockedLastDay: number;
  settled: { strike: number; calls: number; price: number; payout: number; collateral: number }[];
}

export interface Result {
  settings: Settings;
  days: number;
  start: number;
  end: number;
  startNav: number;
  endNav: number;
  totalReturn: number;
  apr: number;
  annualVol: number;
  sharpe: number;
  maxDrawdown: number;
  weeks: { start: number; ret: number }[];
  negativeWeeks: number;
  worstWeek: number;
  bestWeek: number;
  positiveWeeks: number;
  hodl: number;
  counts: Record<string, number>;
  flows: Record<string, number>;
  hedge: { steps: number; withinBand: number; nakedSteps: number; worstNetDeltaUsd: number; medianGap: number; p95Gap: number; medianNetShare: number; p95NetShare: number; worst: string };
  pnl: { options: number; perp: number; openOptions: number };
  blocked: Record<string, number>;
  utilization: { avgCollateralShare: number; investedTime: number };
  soldIv: { contracts: number; avgBidIv: number; avgRealizedOverLife: number };
  expiries: ExpiryLog[];
  /** Every buy-back: when, which leg, how far from its expiry, why, and what it cost against its intrinsic value. */
  covers: { t: number; strike: number; expiry: number; hoursLeft: number; calls: number; delta: number; spot: number; cost: number; intrinsic: number; reason: string; held: string }[];
  refusals: string[];
  notes: Record<string, number>;
  daily: { t: number; nav: number; exit: number; spot: number }[];
}

const pubkey = (seed: string) => new PublicKey(createHash("sha256").update(seed).digest());

/** Derive's Fridays (and dailies) at 08:00 UTC in (now, now + horizon]. */
function expiriesFrom(now: number, horizon: number, dailies: boolean): number[] {
  const out: number[] = [];
  let e = Math.floor(now / DAY) * DAY + 8 * 3_600;
  if (e <= now) e += DAY;
  for (; e <= now + horizon; e += DAY) {
    if (dailies || new Date(e * 1000).getUTCDay() === 5) out.push(e);
  }
  return out;
}

const gridOf = (spot: number) => 10 ** Math.floor(Math.log10(spot)) / 20;

export async function run(st: Settings, data?: MarketData): Promise<Result> {
  const market = data ?? (await loadMarket(st.asset, st.start, st.end));
  const launch = LAUNCH[st.asset];
  const s: Strategy = { ...DEFAULT_STRATEGY, ...launch.strategy, perpCostBps: st.perpCostBps, ...st.strategy };
  const dec = launch.baseLotDecimals;
  const lotsPerUnit = 10 ** dec;
  const vaultAddress = pubkey(`vault:${st.asset}`);
  const params = {
    maxCalls: usdc(st.maxCalls ?? launch.maxCalls),
    callCollateralBps: BigInt(st.collateralBps ?? 4_000),
    minStrikeBps: 500n,
    maxStrikeBps: 2_500n,
    maxExpirySecs: 691_200,
    minPremiumBps: 25n,
    optionBandBps: BigInt(st.band),
    minIdleBps: 1_000n,
    maxDepositUsd: usdc(100_000),
    maxNavUsd: usdc(250_000),
    keeperBandBps: 20n,
    maxRebalanceUsd: usdc(st.rebalanceUsd ?? 50_000),
    marginBps: BigInt(st.marginBps ?? 5_000),
    depositsOpen: true,
  };

  // The simulated accounts.
  let idle = usdc(st.vaultUsd);
  const supply = usdc(st.vaultUsd);
  const legs = new Map<string, SimLeg>();
  let lots = 0n;
  let perpCollateral = 0;
  let entry = 0;
  let windowStart = 0;
  let windowUsd = 0n;
  const registry = new Map<string, SimSeries>();
  const byId = new Map<string, SimSeries>();
  const byView = new Map<SeriesView, SimSeries>();

  const counts: Record<string, number> = {};
  const count = (k: string, n = 1) => (counts[k] = (counts[k] ?? 0) + n);
  const flows: Record<string, number> = {};
  const flow = (k: string, x: number) => (flows[k] = (flows[k] ?? 0) + x);
  const notes: Record<string, number> = {};
  const refusals: string[] = [];
  const refuse = (now: number, why: string) => {
    count("refused");
    if (refusals.length < 20) refusals.push(`${new Date(now * 1000).toISOString()}: ${why}`);
  };
  const expiryLogs = new Map<number, ExpiryLog>();
  const coverLog: Result["covers"] = [];
  const logFor = (e: number) => {
    let l = expiryLogs.get(e);
    if (!l) expiryLogs.set(e, (l = { expiry: e, dayBefore: [], coversLastDay: [], blockedLastDay: 0, settled: [] }));
    return l;
  };
  let soldContracts = 0;
  let soldIvWeighted = 0;
  const soldLegs: { strike: number; expiry: number; opened: number; contracts: number }[] = [];
  const hedgeGaps: number[] = [];
  let hedgeWithin = 0;
  let naked = 0;
  let worstNet = 0;
  let worstWhy = "";
  const netShares: number[] = [];
  let marginNet = 0;
  const blocked: Record<string, number> = {};
  let collateralShareSum = 0;
  let investedSteps = 0;
  let steps = 0;
  const daily: Result["daily"] = [];

  const H = market.hourly;
  const Q = market.quarter;
  const IV = market.iv;

  const spotAt = (now: number) => {
    const i = lowerBound(Q, now - 900 + 1, (c) => c.t) - 1; // the last 15-minute candle closed by `now`
    return i >= 0 ? Q[i].close : NaN;
  };
  const atmAt = (now: number) => {
    const i = lowerBound(IV, now - 3_600 + 1, (x) => x[0]) - 1;
    return i >= 0 ? IV[i][1] : NaN;
  };
  const ivOf = (atm: number, strike: number, spot: number) => Math.max(0.05, atm + st.ivShift + st.skew * (Math.log(strike / spot) / 0.1));

  const seriesFor = (expiry: number, strike: number): SimSeries => {
    const key = `${expiry}:${strike}`;
    let x = registry.get(key);
    if (!x) {
      const address = pubkey(`series:${st.asset}:${key}`);
      x = {
        id: address.toBase58(),
        strike,
        expiry,
        name: instrumentName(st.asset, expiry, usdc(strike), true),
        view: { address, underlying: 0, isCall: true, expiry, strike: usdc(strike), trading: true, maxOpenAmount: usdc(1_000_000), settled: false, settlementPrice: 0n, shortAmount: 0n, mark: 0n, markedAt: 0 },
      };
      registry.set(key, x);
      byId.set(x.id, x);
      byView.set(x.view, x);
    }
    return x;
  };

  const quoteOf = (x: SimSeries, spot: number, atm: number, now: number): OptionQuote | undefined => {
    if (now >= x.expiry || x.view.settled) return undefined;
    const years = (x.expiry - now) / YEAR;
    const iv = ivOf(atm, x.strike, spot);
    const mid = black76(spot, x.strike, iv, years);
    const bidIv = Math.max(0.01, iv - st.halfSpread);
    const askIv = iv + st.halfSpread;
    return {
      name: x.name,
      strike: x.strike,
      expiry: x.expiry,
      isCall: true,
      bid: black76(spot, x.strike, bidIv, years).value,
      ask: black76(spot, x.strike, askIv, years).value,
      bidSize: 1_000,
      askSize: 1_000,
      mark: mid.value,
      index: spot,
      forward: spot,
      iv,
      bidIv,
      askIv,
      delta: mid.delta,
      gamma: mid.gamma,
      theta: mid.theta,
      vega: mid.vega,
      openInterest: 0,
    };
  };

  const perpUnits = () => Number(lots) / lotsPerUnit;
  const perpEquity = (spot: number) => perpCollateral + perpUnits() * (spot - entry);

  function stateAt(now: number, spot: number, atm: number): VaultState {
    const series = new Map<string, SeriesView>();
    const listed = new Set<SimSeries>();
    for (const e of expiriesFrom(now, params.maxExpirySecs + DAY, st.dailies)) {
      const g = gridOf(spot);
      for (let k = Math.ceil(spot / g) * g; k <= spot * 1.3; k += g) listed.add(seriesFor(e, Math.round(k * 1e6) / 1e6));
    }
    for (const leg of legs.values()) listed.add(leg.series);
    for (const x of listed) {
      if (!x.view.settled && now < x.expiry) {
        x.view.mark = usdc(black76(spot, x.strike, ivOf(atm, x.strike, spot), (x.expiry - now) / YEAR).value);
        x.view.markedAt = now;
      }
      x.view.shortAmount = legs.get(x.id)?.amount ?? 0n;
      series.set(x.id, x.view);
    }
    const equity = perpEquity(spot);
    const notionalUsd = Math.abs(perpUnits()) * spot;
    const dummy = PublicKey.default;
    return {
      symbol: st.asset,
      currency: st.asset,
      now,
      config: { keeper: dummy, usdcMint: dummy, phoenixMint: dummy, perpAssetMap: dummy, withdrawQueue: dummy, globalVault: dummy, paused: false },
      vault: {
        address: vaultAddress,
        assetMint: dummy,
        shareMint: dummy,
        authority: dummy,
        usdcAccount: dummy,
        phoenixAccount: dummy,
        traderAccount: dummy,
        optionsPosition: dummy,
        underlying: 0,
        assetId: 0,
        orderbook: dummy,
        splineCollection: dummy,
        baseLotDecimals: dec,
        tickSize: 1n,
        params,
        rebalanceWindowStart: windowStart,
        rebalanceWindowUsd: windowUsd,
        queuedShares: 0n,
      },
      venue: { operator: dummy, usdcMint: dummy, escrow: dummy, buffer: dummy, limits: LIMITS, underlyings: [] },
      priceUpdate: dummy,
      spot: { usdc: usdc(spot), publishTime: now, live: true },
      idle,
      supply,
      position: {
        margin: dummy,
        legs: [...legs.values()].map((l) => ({ series: l.series.view.address, short: true, amount: l.amount, closing: 0n, collateral: l.collateral })),
        intents: [],
      },
      series,
      perp: {
        positionLots: lots,
        markTicks: BigInt(Math.round((spot * 1e6) / lotsPerUnit)),
        equity: usdc(equity),
        effective: usdc(equity),
        withdrawable: usdc(Math.max(0, equity - PHOENIX_INITIAL * notionalUsd)),
      },
      requests: [],
    };
  }

  function quotesFor(phase: (typeof PHASES)[number], state: VaultState, spot: number, atm: number): Quotes {
    const quotes: Quotes = new Map();
    for (const view of seriesToQuote(phase, state)) {
      const x = byView.get(view)!;
      quotes.set(x.id, quoteOf(x, spot, atm, state.now));
    }
    return quotes;
  }

  const byAddress = (address: PublicKey) => {
    const x = byId.get(address.toBase58());
    if (!x) throw new Error(`unknown series ${address.toBase58()}`);
    return x;
  };

  function trade(buy: boolean, n: bigint, spot: number) {
    const units = Number(n) / lotsPerUnit;
    const cost = st.perpCostBps / 10_000;
    if (buy) {
      const px = spot * (1 + cost);
      const held = perpUnits();
      entry = held + units > 0 ? (held * entry + units * px) / (held + units) : 0;
      lots += n;
    } else {
      const px = spot * (1 - cost);
      perpCollateral += units * (px - entry);
      lots -= n;
      if (lots === 0n) entry = 0;
    }
    flow("perpCost", units * spot * cost);
    flow("perpVolumeUsd", units * spot);
  }

  function execute(a: Action, state: VaultState, quotes: Quotes, spot: number) {
    const now = state.now;
    const exit = (() => {
      const c = capital(state);
      return typeof c === "string" ? undefined : c;
    })();
    switch (a.kind) {
      case "settle": {
        const leg = legs.get(a.series.toBase58());
        if (!leg) return refuse(now, "settle of a leg the vault does not hold");
        const owed = bmin(perContract(intrinsic(leg.series.view, leg.series.view.settlementPrice), leg.amount), leg.collateral);
        idle += leg.collateral - owed;
        flow("settlementPayout", dollars(owed));
        count(owed > 0n ? "settledInTheMoney" : "settledWorthless");
        logFor(leg.series.expiry).settled.push({ strike: leg.series.strike, calls: dollars(leg.amount), price: dollars(leg.series.view.settlementPrice), payout: dollars(owed), collateral: dollars(leg.collateral) });
        legs.delete(a.series.toBase58());
        count("settle");
        return;
      }
      case "cover": {
        const key = a.series.toBase58();
        const leg = legs.get(key);
        const quote = quotes.get(key);
        if (!leg || !quote) return refuse(now, `cover without a leg or a quote (${key})`);
        // The program: at most the mark plus the band, plus the venue's spread, and no more than the collateral behind.
        const x = leg.series;
        const fair = bmax(x.view.mark, intrinsic(x.view, usdc(spot)));
        const per = bmin(fair + (fair * params.optionBandBps) / 10_000n, valueCap(x.view, usdc(spot), LIMITS));
        const behind = proRata(leg.collateral, a.amount, leg.amount);
        if (a.maxUsdc > bmin(perContract(per, a.amount) + spread(LIMITS, a.amount), behind)) return refuse(now, `cover over the band or the collateral: ${dollars(a.maxUsdc)}`);
        if (now >= x.expiry - LIMITS.cutoffSecs) return refuse(now, "cover inside the venue's cutoff");
        const amount = dollars(a.amount);
        const cost = usdc(quote.ask * amount + deriveFee(DEFAULT_FEES, spot, quote.ask, amount)) + spread(LIMITS, a.amount);
        if (cost > a.maxUsdc) {
          count("coverUnfilled");
          return;
        }
        idle += behind - cost;
        leg.amount -= a.amount;
        leg.collateral -= behind;
        if (leg.amount === 0n) legs.delete(key);
        flow("coverCost", dollars(cost));
        flow("coverIntrinsic", dollars(perContract(intrinsic(x.view, usdc(spot)), a.amount)));
        count("cover");
        const why = a.reason.includes("delta") ? "coverDelta" : a.reason.includes("gamma budget") ? "coverGamma" : a.reason.includes("staying short") ? "coverEdge" : a.reason.includes("take the profit") ? "coverProfit" : a.reason.includes("theta") ? "coverIdleCapital" : a.reason.includes("winding down") ? "coverWindDown" : "coverOther";
        count(why);
        if (x.expiry - now <= DAY) logFor(x.expiry).coversLastDay.push({ strike: x.strike, calls: amount, cost: dollars(cost), reason: why });
        coverLog.push({
          t: now,
          strike: x.strike,
          expiry: x.expiry,
          hoursLeft: (x.expiry - now) / 3_600,
          calls: amount,
          delta: quote.delta,
          spot,
          cost: dollars(cost),
          intrinsic: dollars(perContract(intrinsic(x.view, usdc(spot)), a.amount)),
          reason: why,
          held: [...legs.values()].map((l) => `${dollars(l.amount).toFixed(2)} × ${l.series.strike} ${date(l.series.expiry)}`).join(", "),
        });
        return;
      }
      case "addCollateral": {
        const leg = legs.get(a.series.toBase58());
        if (!leg || a.amount > idle) return refuse(now, "a top-up over idle");
        idle -= a.amount;
        leg.collateral += a.amount;
        flow("topUps", dollars(a.amount));
        count("addCollateral");
        return;
      }
      case "moveMargin": {
        if (a.intoPhoenix) {
          const reserve = exit ? exit.queueReserve + exit.idleReserve : 0n;
          if (a.amount > idle - reserve) return refuse(now, `margin into Phoenix past the idle reserve: ${dollars(a.amount)}`);
          idle -= a.amount;
          perpCollateral += dollars(a.amount);
          marginNet += dollars(a.amount);
        } else {
          if (a.amount > state.perp!.withdrawable) return refuse(now, `margin out of Phoenix past withdrawable: ${dollars(a.amount)}`);
          idle += a.amount;
          perpCollateral -= dollars(a.amount);
          marginNet -= dollars(a.amount);
        }
        count(a.intoPhoenix ? "marginIn" : "marginOut");
        return;
      }
      case "hedge": {
        const after = a.buy ? lots + a.lots : lots - a.lots;
        const written = [...legs.values()].reduce((t, l) => t + l.amount, 0n);
        if (after < 0n || after > contractsToLots(written, dec)) return refuse(now, `perp to ${after} lots against ${dollars(written)} calls`);
        // The day's bucket (`GammaCore::use_bucket`): every trade's volume counts, only a buy is held to the cap.
        const notionalUsd = usdc((Number(a.lots) / lotsPerUnit) * spot);
        const used = bmax(0n, windowUsd - (params.maxRebalanceUsd * BigInt(Math.max(0, now - windowStart))) / BigInt(DAY));
        if (a.buy) {
          if (used + notionalUsd > params.maxRebalanceUsd + usdc(1)) return refuse(now, `the day's rebalance budget: ${dollars(used + notionalUsd)}`);
          const equity = perpEquity(spot);
          if (equity * 10_000 < (Number(after) / lotsPerUnit) * spot * Number(params.marginBps) * 0.999) return refuse(now, `perp margin under margin_bps: ${equity.toFixed(2)}`);
        }
        windowUsd = used + notionalUsd;
        windowStart = now;
        trade(a.buy, a.lots, spot);
        count(a.buy ? "hedgeBuy" : "hedgeSell");
        return;
      }
      case "write": {
        const key = a.series.toBase58();
        const x = byAddress(a.series);
        const quote = quotes.get(key);
        if (!quote) return refuse(now, "write without a quote");
        const spotU = usdc(spot);
        const written = [...legs.values()].reduce((t, l) => t + l.amount, 0n);
        const seriesHeld = new Set([...legs.keys(), key]);
        const reserve = exit ? exit.queueReserve + exit.idleReserve : 0n;
        const why =
          written + a.amount > params.maxCalls ? "over max_calls"
          : seriesHeld.size > 2 ? "a third series"
          : x.view.strike < spotU + (spotU * params.minStrikeBps) / 10_000n || x.view.strike > spotU + (spotU * params.maxStrikeBps) / 10_000n ? "strike outside the band"
          : x.expiry - now > params.maxExpirySecs ? "expiry past the cap"
          : now >= x.expiry - LIMITS.cutoffSecs ? "inside the cutoff"
          : a.collateral < perContract((spotU * params.callCollateralBps) / 10_000n, a.amount) ? "collateral under call_collateral_bps"
          : a.minUsdc < perContract((spotU * params.minPremiumBps) / 10_000n, a.amount) ? "min_usdc under the premium floor"
          : a.collateral > idle - reserve ? "collateral past free idle"
          : undefined;
        if (why) return refuse(now, `write ${dollars(a.amount)} ${x.name}: ${why}`);
        const amount = dollars(a.amount);
        const proceeds = usdc(quote.bid * amount - deriveFee(DEFAULT_FEES, spot, quote.bid, amount)) - spread(LIMITS, a.amount);
        if (proceeds < a.minUsdc) {
          count("writeUnfilled");
          return;
        }
        idle += proceeds - a.collateral;
        const leg = legs.get(key);
        if (leg) {
          leg.amount += a.amount;
          leg.collateral += a.collateral;
        } else legs.set(key, { series: x, amount: a.amount, collateral: a.collateral });
        flow("premium", dollars(proceeds));
        flow("deriveFees", deriveFee(DEFAULT_FEES, spot, quote.bid, amount));
        soldContracts += amount;
        soldIvWeighted += amount * quote.bidIv;
        soldLegs.push({ strike: x.strike, expiry: x.expiry, opened: now, contracts: amount });
        count("write");
        return;
      }
      default:
        count(`other:${a.kind}`);
    }
  }

  const tagNote = (n: string) => {
    const k = /stress/.test(n) ? "no writes: stress regime"
      : /a jump/.test(n) ? "no writes: a jump"
      : /candles are/.test(n) ? "no writes: stale candles"
      : /nothing pays/.test(n) ? "no writes: nothing pays"
      : /no series to write/.test(n) ? "no writes: no series in band"
      : /gamma budget .* leaves room/.test(n) ? "write limited: the gamma budget"
      : /free idle .* leaves room/.test(n) ? "write limited: free idle"
      : /within \d+%/.test(n) ? "book at its target"
      : /more than the vault may pay/.test(n) ? "buy-back blocked: over the band"
      : /cutoff has passed/.test(n) ? "buy-back blocked: past the cutoff"
      : /rebalance budget/.test(n) ? "perp: rebalance budget"
      : /backs the long up to/.test(n) ? "perp: margin short"
      : /no idle USDC is free/.test(n) ? "top-up blocked: no idle"
      : /in the money by/.test(n) ? "top-up skipped: deep in the money"
      : /under the vault's floor/.test(n) ? "write skipped: premium floor"
      : /one at a time|order slots/.test(n) ? "write waits: an order rests"
      : undefined;
    if (k) notes[k] = (notes[k] ?? 0) + 1;
  };

  // The run.
  const first = Math.ceil(st.start / st.stepSecs) * st.stepSecs;
  const startSpot = spotAt(first);
  let lastNav = st.vaultUsd;
  let lastSpot = startSpot;
  for (let now = first; now <= st.end; now += st.stepSecs) {
    const spot = spotAt(now);
    const atm = atmAt(now);
    if (!Number.isFinite(spot) || !Number.isFinite(atm)) {
      count("gapInData");
      continue;
    }
    steps++;
    // Funding on the long since the last step.
    if (lots > 0n) {
      const paid = perpUnits() * spot * st.fundingApr * (st.stepSecs / YEAR);
      perpCollateral -= paid;
      flow("funding", paid);
    }
    // The operator settles each series at the index at its expiry.
    for (const leg of legs.values()) {
      const x = leg.series;
      if (!x.view.settled && now >= x.expiry) {
        x.view.settled = true;
        x.view.settlementPrice = usdc(spotAt(x.expiry));
      }
    }
    // A day before an expiry the vault holds: the book.
    for (const leg of legs.values()) {
      const x = leg.series;
      if (x.expiry - now <= DAY && x.expiry - now > DAY - st.stepSecs) {
        const q = quoteOf(x, spot, atm, now);
        logFor(x.expiry).dayBefore.push({ strike: x.strike, calls: dollars(leg.amount), delta: q?.delta ?? NaN, otm: x.strike / spot - 1 });
      }
    }
    // Anyone may liquidate a leg under the venue's maintenance, at its discount.
    for (const [key, leg] of [...legs.entries()]) {
      const x = leg.series;
      if (x.view.settled || now >= x.expiry) continue;
      const fair = bmax(x.view.mark, intrinsic(x.view, usdc(spot)));
      const line = perContract(fair + (usdc(spot) * LIMITS.shortMaintenanceBps) / 10_000n, leg.amount);
      if (leg.collateral < line) {
        const cost = bmin(perContract(bmin(fair + (fair * LIMITS.liquidationDiscountBps) / 10_000n, usdc(spot)), leg.amount), leg.collateral);
        idle += leg.collateral - cost;
        flow("liquidationCost", dollars(cost));
        legs.delete(key);
        count("venueLiquidation");
      }
    }
    // Phoenix liquidates an account under its maintenance margin.
    if (lots > 0n && perpEquity(spot) < PHOENIX_MAINTENANCE * perpUnits() * spot) {
      trade(false, lots, spot * 0.99);
      count("phoenixLiquidation");
    }

    // The keeper's tick.
    const context: MarketContext = (() => {
      const h0 = lowerBound(H, now - 31 * DAY, (c) => c.t);
      const h1 = lowerBound(H, now - 3_600 + 1, (c) => c.t);
      const q0 = lowerBound(Q, now - 3 * DAY - 900, (c) => c.t);
      const q1 = lowerBound(Q, now - 900 + 1, (c) => c.t);
      let vol: MarketContext["vol"];
      try {
        vol = volView(H.slice(h0, h1), Q.slice(q0, q1));
      } catch (e) {
        vol = (e as Error).message;
      }
      const atmMap = new Map<number, number>();
      for (const e of expiriesFrom(now, params.maxExpirySecs + DAY, st.dailies)) atmMap.set(e, atm + st.ivShift);
      return { vol, fees: new Map(), atm: atmMap };
    })();
    let perpNotes: string[] = [];
    for (const phase of PHASES) {
      const state = stateAt(now, spot, atm);
      const quotes = quotesFor(phase, state, spot, atm);
      const plan = planPhase(phase, state, quotes, s, context);
      plan.notes.forEach(tagNote);
      if (phase === "perp") perpNotes = [...plan.notes, ...plan.actions.map((a) => a.reason)];
      for (const n of plan.notes) {
        if (/more than the vault may pay/.test(n)) {
          const why = /reached/.test(n) ? "closeDelta" : /gamma budget/.test(n) ? "gamma budget" : /staying short/.test(n) ? "edge flip" : /take the profit/.test(n) ? "take profit" : /theta earns/.test(n) ? "idle capital" : /winding down/.test(n) ? "windDown" : "other";
          blocked[why] = (blocked[why] ?? 0) + 1;
          for (const leg of legs.values()) if (leg.series.expiry - now <= DAY && n.includes(leg.series.strike.toLocaleString("en-US", { maximumFractionDigits: 2 }))) logFor(leg.series.expiry).blockedLastDay++;
        }
      }
      for (const action of plan.actions) execute(action, stateAt(now, spot, atm), quotes, spot);
      if (phase === "perp" && legs.size > 0) {
        // Hedged, not naked: the long against Σ delta × calls after the perp phase.
        const after = stateAt(now, spot, atm);
        const book = bookOf(after, quotesFor("defend", after, spot, atm), s, context);
        if (typeof book !== "string" && book.callDelta > 0) {
          const gap = Math.abs(book.perp - book.callDelta) / book.callDelta;
          hedgeGaps.push(gap);
          const band = Math.max(book.callDelta, book.perp) * (s.hedgeBandBps / 10_000) + s.minHedgeLots / lotsPerUnit;
          if (Math.abs(book.perp - book.callDelta) <= band + 1e-9) hedgeWithin++;
          if (book.perp === 0 && book.callDelta * spot > 0.01 * lastNav) naked++;
          const net = Math.abs(book.perp - book.callDelta) * spot;
          netShares.push(net / Math.max(1, lastNav));
          if (net > worstNet) {
            worstNet = net;
            worstWhy = `${new Date(now * 1000).toISOString()}: spot ${spot.toFixed(0)}, calls' delta ${book.callDelta.toFixed(2)} on ${book.calls.toFixed(2)} calls, perp ${book.perp.toFixed(3)}; perp phase: ${perpNotes.join(" | ") || "nothing"}`;
          }
        }
      }
    }

    // The vault's value: marked at the venue's marks (what a share is worth at mid), and its exit value.
    const state = stateAt(now, spot, atm);
    const counted = capital(state);
    const mid = dollars(idle) + perpEquity(spot) + [...legs.values()].reduce((t, l) => t + dollars(l.collateral) - dollars(perContract(l.series.view.settled ? intrinsic(l.series.view, l.series.view.settlementPrice) : l.series.view.mark, l.amount)), 0);
    const collateral = [...legs.values()].reduce((t, l) => t + dollars(l.collateral), 0) + Math.max(0, perpCollateral);
    collateralShareSum += collateral / Math.max(1, mid);
    if (legs.size > 0) investedSteps++;
    lastNav = mid;
    lastSpot = spot;
    if (now % DAY === 0) daily.push({ t: now, nav: mid, exit: typeof counted === "string" ? NaN : dollars(counted.exit), spot });
  }

  // Close out: what is left of the book is valued at its marks.
  const endNav = lastNav;
  const endSpot = lastSpot;
  const openOptions = -[...legs.values()].reduce((t, l) => t + dollars(perContract(l.series.view.settled ? intrinsic(l.series.view, l.series.view.settlementPrice) : l.series.view.mark, l.amount)), 0);
  const endPerp = perpEquity(endSpot);
  const navs = daily.map((d) => d.nav);
  const rets = navs.slice(1).map((x, i) => x / navs[i] - 1);
  const mean = rets.reduce((a, b) => a + b, 0) / Math.max(1, rets.length);
  const sd = Math.sqrt(rets.reduce((a, b) => a + (b - mean) ** 2, 0) / Math.max(1, rets.length - 1));
  let peak = -Infinity;
  let mdd = 0;
  for (const x of navs) {
    peak = Math.max(peak, x);
    mdd = Math.min(mdd, x / peak - 1);
  }
  const weeks: Result["weeks"] = [];
  for (let i = 7; i < daily.length; i += 7) weeks.push({ start: daily[i - 7].t, ret: daily[i].nav / daily[i - 7].nav - 1 });
  const days = (st.end - first) / DAY;
  // The volatility each written call lived through, against the IV it was sold at.
  let rvWeighted = 0;
  for (const l of soldLegs) {
    const a = lowerBound(Q, l.opened, (c) => c.t);
    const b = lowerBound(Q, Math.min(l.expiry, st.end), (c) => c.t);
    const rv = realizedVol(Q.slice(Math.max(0, a - 1), b), 900);
    if (Number.isFinite(rv)) rvWeighted += rv * l.contracts;
  }
  return {
    settings: st,
    days,
    start: first,
    end: st.end,
    startNav: st.vaultUsd,
    endNav,
    totalReturn: endNav / st.vaultUsd - 1,
    apr: (endNav / st.vaultUsd - 1) * (365 / days),
    annualVol: sd * Math.sqrt(365),
    sharpe: sd > 0 ? (mean / sd) * Math.sqrt(365) : 0,
    maxDrawdown: mdd,
    weeks,
    negativeWeeks: weeks.filter((w) => w.ret < 0).length / Math.max(1, weeks.length),
    worstWeek: Math.min(...weeks.map((w) => w.ret)),
    bestWeek: Math.max(...weeks.map((w) => w.ret)),
    positiveWeeks: weeks.filter((w) => w.ret > 0).length / Math.max(1, weeks.length),
    hodl: lastSpot / startSpot - 1,
    counts,
    flows,
    hedge: {
      steps: hedgeGaps.length,
      withinBand: hedgeGaps.length ? hedgeWithin / hedgeGaps.length : 1,
      nakedSteps: naked,
      worstNetDeltaUsd: worstNet,
      medianGap: quantile(hedgeGaps, 0.5),
      p95Gap: quantile(hedgeGaps, 0.95),
      medianNetShare: quantile(netShares, 0.5),
      p95NetShare: quantile(netShares, 0.95),
      worst: worstWhy,
    },
    pnl: { options: openOptions + (flows.premium ?? 0) - (flows.settlementPayout ?? 0) - (flows.coverCost ?? 0) - (flows.liquidationCost ?? 0), perp: endPerp - marginNet, openOptions },
    blocked,
    utilization: { avgCollateralShare: collateralShareSum / Math.max(1, steps), investedTime: investedSteps / Math.max(1, steps) },
    soldIv: { contracts: soldContracts, avgBidIv: soldContracts ? soldIvWeighted / soldContracts : NaN, avgRealizedOverLife: soldContracts ? rvWeighted / soldContracts : NaN },
    expiries: [...expiryLogs.values()].sort((a, b) => a.expiry - b.expiry),
    covers: coverLog,
    refusals,
    notes,
    daily,
  };
}

function quantile(xs: number[], q: number): number {
  if (xs.length === 0) return 0;
  const s = [...xs].sort((a, b) => a - b);
  return s[Math.min(s.length - 1, Math.floor(q * s.length))];
}

/* REPORT */

const date = (t: number) => new Date(t * 1000).toISOString().slice(0, 10);

export function describe(r: Result): string {
  const f = r.flows;
  const c = r.counts;
  const lines = [
    `${r.settings.label}: ${r.settings.asset}, ${date(r.start)} to ${date(r.end)} (${r.days.toFixed(0)} days), a ${money(r.startNav)} vault`,
    `  return ${pct(r.totalReturn, 2)} (${pct(r.apr, 1)} a year), volatility ${pct(r.annualVol)}, Sharpe ${r.sharpe.toFixed(2)}, max drawdown ${pct(r.maxDrawdown, 2)}; ${r.settings.asset} itself ${pct(r.hodl)}`,
    `  weeks: ${r.weeks.length}, ${pct(r.positiveWeeks, 0)} up, ${pct(r.negativeWeeks, 0)} down (the rest flat, nothing open), best ${pct(r.bestWeek, 2)}, worst ${pct(r.worstWeek, 2)}`,
    `  P&L: options ${money(r.pnl.options)} (premium less payouts and buy-backs${r.pnl.openOptions ? `, ${money(r.pnl.openOptions)} still open at its mark` : ""}), perp ${money(r.pnl.perp)} (after its costs and funding)`,
    `  invested ${pct(r.utilization.investedTime, 0)} of the time, collateral and margin ${pct(r.utilization.avgCollateralShare, 0)} of the value on average`,
    `  writes ${c.write ?? 0} (${r.soldIv.contracts.toFixed(2)} calls at an average bid IV ${pct(r.soldIv.avgBidIv)}; realized over their lives ${pct(r.soldIv.avgRealizedOverLife)})`,
    `  premium ${money(f.premium ?? 0)}; settlement payouts ${money(f.settlementPayout ?? 0)} (${c.settledInTheMoney ?? 0} legs in the money, ${c.settledWorthless ?? 0} worthless); buy-backs ${c.cover ?? 0} for ${money(f.coverCost ?? 0)} (intrinsic ${money(f.coverIntrinsic ?? 0)})`,
    `  buy-backs by reason: delta ${c.coverDelta ?? 0}, gamma budget ${c.coverGamma ?? 0}, edge flip ${c.coverEdge ?? 0}, take profit ${c.coverProfit ?? 0}, idle capital ${c.coverIdleCapital ?? 0}; unfilled ${c.coverUnfilled ?? 0}`,
    `  perp: ${c.hedgeBuy ?? 0} buys, ${c.hedgeSell ?? 0} sells, ${money(f.perpVolumeUsd ?? 0)} traded, ${money(f.perpCost ?? 0)} in costs, ${money(f.funding ?? 0)} funding; margin moves ${c.marginIn ?? 0} in, ${c.marginOut ?? 0} out`,
    `  hedged: ${pct(r.hedge.withinBand, 1)} of ${r.hedge.steps} checks within the ${DEFAULT_STRATEGY.hedgeBandBps / 100}% band; net delta as a share of the vault: median ${pct(r.hedge.medianNetShare, 2)}, 95th ${pct(r.hedge.p95NetShare, 2)}, worst ${money(r.hedge.worstNetDeltaUsd)}; checks with calls open and no perp ${r.hedge.nakedSteps}`,
    `  worst net delta: ${r.hedge.worst}`,
    `  buy-backs the band blocked, ticks by trigger: ${Object.entries(r.blocked).map(([k, v]) => `${k} ${v}`).join(", ") || "none"}`,
    `  venue liquidations ${c.venueLiquidation ?? 0}, Phoenix liquidations ${c.phoenixLiquidation ?? 0}, top-ups ${c.addCollateral ?? 0} (${money(f.topUps ?? 0)}), refused by the program ${c.refused ?? 0}`,
    `  ticks by note: ${Object.entries(r.notes).sort((a, b) => b[1] - a[1]).map(([k, v]) => `${k} ${v}`).join("; ")}`,
  ];
  for (const x of r.refusals.slice(0, 5)) lines.push(`  refused: ${x}`);
  return lines.join("\n");
}

export function describeExpiries(r: Result, limit = 60): string {
  const out = [`buy-backs (${r.covers.length}): which leg, how long before its expiry, why, and what was still held after it`];
  for (const c of r.covers) {
    out.push(`  ${new Date(c.t * 1000).toISOString().slice(0, 16)}Z ${c.reason}: ${c.calls.toFixed(2)} × ${c.strike} of ${date(c.expiry)} (${c.hoursLeft.toFixed(0)}h left, Δ ${c.delta.toFixed(2)}, spot ${c.spot.toFixed(0)}) for ${money(c.cost)}, intrinsic ${money(c.intrinsic)}; book after: ${c.held || "nothing"}`);
  }
  out.push(`expiries the vault held (${r.expiries.length}): the book a day before, the last day's buy-backs, settlement`);
  for (const e of r.expiries.slice(-limit)) {
    const before = e.dayBefore.map((d) => `${d.calls.toFixed(2)} × ${d.strike} (Δ ${d.delta.toFixed(2)}, ${pct(d.otm)} OTM)`).join(", ") || "-";
    const covers = e.coversLastDay.map((x) => `${x.reason} ${x.calls.toFixed(2)} @ ${x.strike} for ${money(x.cost)}`).join(", ");
    const settled = e.settled.map((x) => `${x.calls.toFixed(2)} × ${x.strike} at ${x.price.toFixed(0)}: paid ${money(x.payout)} of ${money(x.collateral)}`).join(", ");
    expiryLine(e, before, covers, settled, out);
  }
  return out.join("\n");
}

function expiryLine(e: ExpiryLog, before: string, covers: string, settled: string, out: string[]) {
  out.push(`  ${date(e.expiry)}: a day before ${before}${covers ? `; last day: ${covers}` : ""}${e.blockedLastDay ? `; buy-back blocked by the band ${e.blockedLastDay}×` : ""}${settled ? `; settled ${settled}` : "; nothing left at expiry"}`);
}

/* CLI */

function parseArgs(argv: string[]) {
  const args: Record<string, string | boolean> = {};
  const sets: Record<string, unknown> = {};
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (!a.startsWith("--")) continue;
    const key = a.slice(2);
    const next = argv[i + 1];
    if (key === "set") {
      const [k, v] = String(next).split("=");
      sets[k] = v === "true" ? true : v === "false" ? false : Number(v);
      i++;
    } else if (next === undefined || next.startsWith("--")) args[key] = true;
    else {
      args[key] = next;
      i++;
    }
  }
  return { args, sets };
}

async function main() {
  const { args, sets } = parseArgs(process.argv.slice(2));
  const asset = String(args.asset ?? "ETH").toUpperCase() as "ETH" | "BTC";
  if (!(asset in LAUNCH)) throw new Error("--asset ETH or BTC (Deribit has no DVOL for SOL)");
  const days = Number(args.days ?? 365);
  const end = Math.floor((args.end ? Date.parse(String(args.end)) / 1000 : Date.now() / 1000 - DAY) / DAY) * DAY;
  const base: Settings = {
    label: "base",
    asset,
    start: end - days * DAY,
    end,
    stepSecs: Number(args.step ?? 900),
    vaultUsd: Number(args.vault ?? 100_000),
    band: Number(args.band ?? 500),
    rebalanceUsd: args.rebalance ? Number(args.rebalance) : undefined,
    collateralBps: args["collateral-bps"] ? Number(args["collateral-bps"]) : undefined,
    marginBps: args["margin-bps"] ? Number(args["margin-bps"]) : undefined,
    ivShift: Number(args["iv-shift"] ?? 0),
    skew: Number(args.skew ?? 0),
    halfSpread: Number(args["half-spread"] ?? 0.02),
    fundingApr: Number(args["funding-apr"] ?? 0.11),
    perpCostBps: Number(args["perp-cost-bps"] ?? 6),
    dailies: Boolean(args.dailies),
    maxCalls: args["max-calls"] ? Number(args["max-calls"]) : undefined,
    strategy: sets as Partial<Strategy>,
  };
  const data = await loadMarket(asset, base.start, base.end);
  const runs: Settings[] = args.compare
    ? [
        base,
        { ...base, label: "band 1,500 (option_band_bps)", band: 1_500 },
        { ...base, label: "IV 3 points lower", ivShift: base.ivShift - 0.03 },
        { ...base, label: "OTM calls 2 points cheaper per 10% (skew)", skew: -0.02 },
        { ...base, label: "funding 30% a year", fundingApr: 0.3 },
        { ...base, label: "dailies listed too", dailies: true },
        { ...base, label: "gates ignored (ignoreGates)", strategy: { ...base.strategy, ignoreGates: true } },
      ]
    : [base];
  const results: Result[] = [];
  for (const settings of runs) {
    const t0 = Date.now();
    const r = await run(settings, data);
    results.push(r);
    console.log(describe(r));
    console.log(`  (${((Date.now() - t0) / 1000).toFixed(0)}s)\n`);
  }
  if (args.expiries) console.log(describeExpiries(results[0]));
  if (args.out) {
    fs.writeFileSync(String(args.out), JSON.stringify(results.map((r) => ({ ...r, daily: r.daily.filter((_, i) => i % 1 === 0) })), (_, v) => (typeof v === "bigint" ? v.toString() : v), 1));
    console.log(`written ${args.out}`);
  }
}

if (require.main === module) {
  main().catch((e) => {
    console.error(e);
    process.exit(1);
  });
}
