/**
 * Table-driven cases for the keeper's decision code: the volatility forecast and regime (`vol.ts`), Black-76
 * (`greeks.ts`), the economics of a write and a hold (`edge.ts`), the venue's arithmetic (`venue.ts`) and the four
 * phases (`strategy.ts`), with the near-expiry questions and the LP accounting as named cases.
 *
 * Expected values are derived here, independently of the code under test: by hand from the formulas in
 * `docs/strategy.md` and the program's rules, with Black-76 written out on a normal CDF integrated by Simpson's rule
 * (the code uses an erf approximation), or as invariants. Tests marked `todo` assert what the code should do and
 * fail today: each says why.
 */
import assert from "node:assert/strict";
import { test } from "node:test";
import { DEFAULT_FEES, OptionQuote } from "../src/derive";
import { bestWrite, bookGreeks, evaluateHold, evaluateWrite, hedgeCost, WriteEval, WriteTerms } from "../src/edge";
import { black76, gammaLoss, impliedVol } from "../src/greeks";
import {
  Action,
  backwardation,
  candidates,
  capital,
  Capital,
  DEFAULT_STRATEGY,
  MAX_GAMMA_SERIES,
  MAX_INTENTS,
  MarketContext,
  Plan,
  planDefend,
  planHousekeeping,
  planPerp,
  planWrite,
  seriesToQuote,
  sigmaTo,
  Strategy,
} from "../src/strategy";
import { backing, freshMark, LegView, PositionView, requiredCollateral, SeriesView, shortCost, valueCap, valuePosition } from "../src/venue";
import { Candle, ewmaVol, forecastVol, horizonWeights, parkinsonVol, realizedVol, regime, volView, VolView } from "../src/vol";
import {
  DAY,
  FORK_LIMITS,
  HOUR,
  launchCollateral,
  makeIntent,
  makeLeg,
  makeMarket,
  makeQuote,
  makeRequest,
  makeSeries,
  makeState,
  makeVol,
  NOW,
  qty,
  QuoteOpts,
  quotesOf,
  SeriesOpts,
  SPOT,
  SPOT_USD,
  StateOpts,
  TEST_STRATEGY,
  usdc,
} from "./fixtures-state";

/* HELPERS */

const near = (actual: number, expected: number, tolerance: number, what = "") =>
  assert.ok(Math.abs(actual - expected) <= tolerance, `${what}: ${actual} is not within ${tolerance} of ${expected}`);
const rel = (actual: number, expected: number, share: number, what = "") => near(actual, expected, Math.abs(expected) * share, what);

const YEAR = 365 * 86_400;
const HOURS_A_YEAR = 8_760;
const QUARTERS_A_YEAR = 35_040;

/** The standard normal density, and its CDF by Simpson's rule (independent of the code's Abramowitz-Stegun erf). */
const phi = (x: number) => Math.exp(-(x * x) / 2) / Math.sqrt(2 * Math.PI);
function refN(x: number): number {
  if (x === 0) return 0.5;
  const n = 4_000;
  const h = x / n;
  let sum = phi(0) + phi(x);
  for (let i = 1; i < n; i++) sum += (i % 2 === 1 ? 4 : 2) * phi(i * h);
  return 0.5 + (sum * h) / 3;
}

/** Black-76 written out: a call's value and greeks (theta per day for the holder, vega per volatility point). */
function refCall(F: number, K: number, sigma: number, T: number) {
  const sd = sigma * Math.sqrt(T);
  const d1 = (Math.log(F / K) + (sd * sd) / 2) / sd;
  const d2 = d1 - sd;
  return {
    value: F * refN(d1) - K * refN(d2),
    delta: refN(d1),
    gamma: phi(d1) / (F * sd),
    theta: -(F * phi(d1) * sigma) / (2 * Math.sqrt(T)) / 365,
    vega: (F * phi(d1) * Math.sqrt(T)) / 100,
  };
}
const refPut = (F: number, K: number, sigma: number, T: number) => {
  const sd = sigma * Math.sqrt(T);
  const d1 = (Math.log(F / K) + (sd * sd) / 2) / sd;
  return K * refN(-(d1 - sd)) - F * refN(-d1);
};

/** ½ Γ S² (k σ / √365)²: a delta-hedged contract's loss on a k-sigma day (docs/strategy.md §5). */
const stressHand = (gamma: number, spot: number, sigma: number, k = 3) => (0.5 * gamma * (spot * k * sigma) ** 2) / 365;

/** The keeper's forecast in `makeMarket()`: every estimator at 45%, the 5% buffer on top, at any horizon. */
const SIGMA = 0.45 * 1.05;

const S = (o: Partial<Strategy> = {}): Strategy => ({ ...TEST_STRATEGY, ...o });
type Of<K extends Action["kind"]> = Extract<Action, { kind: K }>;
const only = <K extends Action["kind"]>(plan: Plan, kind: K): Of<K>[] => plan.actions.filter((a): a is Of<K> => a.kind === kind);
const counted = (state: Parameters<typeof capital>[0]): Capital => {
  const c = capital(state);
  if (typeof c === "string") throw new Error(`capital: ${c}`);
  return c;
};
const dollars = (value: bigint) => Number(value) / 1e6;
/** Contracts rounded down to Derive's 0.01 step. */
const stepDown = (contracts: number) => Math.floor(contracts * 100 + 1e-9) / 100;
/** One amount in the 0.01 step of another (float and bigint rounding may differ at a step's edge). */
const sameSize = (actual: bigint, expected: number, what = "amount") =>
  assert.ok(Math.abs(dollars(actual) - expected) <= 0.010_000_1, `${what}: ${dollars(actual)} contracts, expected ${expected}`);

/* The venue's arithmetic restated from the program (`state.rs`) at the fork's limits: the time value cap 10% of spot,
 * the liquidation price 10% over fair, the spread $0.20 a contract rounded up. For expected values only. */
const bmin = (a: bigint, b: bigint) => (a < b ? a : b);
const bmax = (a: bigint, b: bigint) => (a > b ? a : b);
const ceilDiv = (a: bigint, b: bigint) => (a + b - 1n) / b;
const bps = (v: bigint, b: bigint) => (v * b) / 10_000n;
const intrinsicHand = (strike: bigint, spot: bigint) => bmax(0n, spot - strike);
const capHand = (strike: bigint, spot: bigint) => bmin(intrinsicHand(strike, spot) + spot / 10n, spot);
const fairHand = (s: SeriesView, spot: bigint) => bmax(bmin(s.mark, capHand(s.strike, spot)), intrinsicHand(s.strike, spot));
const spreadHand = (amount: bigint) => ceilDiv(200_000n * amount, 1_000_000n);
const shortCostHand = (s: SeriesView, spot: bigint) => bmin(fairHand(s, spot) + fairHand(s, spot) / 10n, spot);
function bandHand(s: SeriesView, spot: bigint, amount: bigint, bandBps = 500n): bigint {
  const fair = fairHand(s, spot);
  const per = bmin(fair + bps(fair, bandBps), capHand(s.strike, spot));
  return (per * amount) / 1_000_000n + spreadHand(amount);
}
/** Idle, Phoenix's equity, and each leg's collateral less its buy-back at the liquidation price (at most the collateral). */
function exitHand(idle: bigint, equity: bigint, legs: [SeriesView, LegView][], spot: bigint): bigint {
  let exit = idle + equity;
  for (const [s, leg] of legs) exit += leg.collateral - bmin((shortCostHand(s, spot) * leg.amount) / 1_000_000n, leg.collateral);
  return exit;
}
/** What Derive's ask costs for `amount` contracts with its default fee, in USDC up, plus the venue's spread. */
const askTotalHand = (ask: number, amount: number, index = SPOT_USD) =>
  BigInt(Math.ceil((ask * amount + 0.5 + Math.min(0.0003 * index * amount, 0.125 * ask * amount)) * 1e6)) + spreadHand(qty(amount));

/* =============================================================================================================== */
/* vol.ts                                                                                                          */
/* =============================================================================================================== */

/** `n` candles `periodSecs` apart ending at `end`: return `ret(i)` into candle i, a high-low range of `range(i)`. */
function candles(n: number, periodSecs: number, ret: (i: number) => number, range: (i: number) => number = () => 0.01, end = NOW): Candle[] {
  const out: Candle[] = [];
  let close = 3_500;
  for (let i = 0; i < n; i++) {
    const open = close;
    if (i > 0) close = close * Math.exp(ret(i));
    const h = range(i);
    out.push({ t: end - (n - 1 - i) * periodSecs, open, high: close * Math.exp(h / 2), low: close * Math.exp(-h / 2), close });
  }
  return out;
}
const alt = (r: number) => (i: number) => (i % 2 === 0 ? -r : r);
const closesAt = (closes: number[]): Candle[] => closes.map((close, i) => ({ t: NOW + i * HOUR, open: close, high: close, low: close, close }));

const realizedCases: { name: string; candles: Candle[]; period: number; expected: number }[] = [
  { name: "hourly ±1% reads 1% × √8,760", candles: candles(25, HOUR, alt(0.01)), period: HOUR, expected: 0.01 * Math.sqrt(HOURS_A_YEAR) },
  { name: "15-minute ±0.2% reads 0.2% × √35,040", candles: candles(97, 900, alt(0.002)), period: 900, expected: 0.002 * Math.sqrt(QUARTERS_A_YEAR) },
  { name: "a steady +1% trend reads as 1% moves: returns are not demeaned", candles: candles(25, HOUR, () => 0.01), period: HOUR, expected: 0.01 * Math.sqrt(HOURS_A_YEAR) },
  {
    name: "12 hours at ±1% then 12 at ±3%: the mean square",
    candles: candles(25, HOUR, (i) => (i <= 12 ? 0.01 : 0.03) * (i % 2 ? 1 : -1)),
    period: HOUR,
    expected: Math.sqrt(((12 * 0.01 ** 2 + 12 * 0.03 ** 2) / 24) * HOURS_A_YEAR),
  },
];
for (const c of realizedCases) test(`realizedVol: ${c.name}`, () => near(realizedVol(c.candles, c.period), c.expected, 1e-9, c.name));

test("realizedVol: NaN under two returns; a zero close is skipped, with the returns into and out of it", () => {
  assert.ok(Number.isNaN(realizedVol(closesAt([100, 101]), HOUR)), "one return");
  assert.ok(Number.isNaN(realizedVol(closesAt([100, 0, 110, 121]), HOUR)), "only 110 → 121 is a return");
  near(realizedVol(closesAt([100, 0, 110, 121, 133.1]), HOUR), Math.log(1.1) * Math.sqrt(HOURS_A_YEAR), 1e-9, "two 10% returns");
});

test("parkinsonVol: a constant 2% high-low range reads √(0.02² / (4 ln 2) × 8,760)", () => {
  near(parkinsonVol(candles(30, HOUR, alt(0.001), () => 0.02), HOUR), Math.sqrt((0.02 ** 2 / (4 * Math.LN2)) * HOURS_A_YEAR), 1e-9, "Parkinson");
});

test("parkinsonVol: a candle with its high under its low is skipped; a single good candle is NaN", () => {
  const good = { t: NOW, open: 100, high: 101, low: 99, close: 100 };
  const bad = { t: NOW + HOUR, open: 100, high: 98, low: 99, close: 100 };
  near(parkinsonVol([good, bad, { ...good, t: NOW + 2 * HOUR }], HOUR), Math.sqrt((Math.log(101 / 99) ** 2 / (4 * Math.LN2)) * HOURS_A_YEAR), 1e-9, "the bad candle left out");
  assert.ok(Number.isNaN(parkinsonVol([good, bad], HOUR)));
});

test("parkinsonVol sees moves inside candles that close at the same price (close-to-close reads zero)", () => {
  const flat = candles(30, HOUR, () => 0, () => 0.03);
  assert.equal(realizedVol(flat, HOUR), 0);
  near(parkinsonVol(flat, HOUR), Math.sqrt((0.03 ** 2 / (4 * Math.LN2)) * HOURS_A_YEAR), 1e-9, "Parkinson");
});

test("ewmaVol: a constant move size reads itself", () => {
  near(ewmaVol(candles(60, HOUR, alt(0.007)), HOUR, DAY), 0.007 * Math.sqrt(HOURS_A_YEAR), 1e-9, "EWMA");
});

test("ewmaVol: a day after moves double, a day's half-life has moved half way in variance", () => {
  // Returns 1..24 at ±1% (the seed is their mean square), 25..48 at ±2%: v = 0.02² + (0.01² − 0.02²) × ½.
  const c = candles(49, HOUR, (i) => (i <= 24 ? 0.01 : 0.02) * (i % 2 ? 1 : -1));
  near(ewmaVol(c, HOUR, DAY), Math.sqrt((0.02 ** 2 + (0.01 ** 2 - 0.02 ** 2) * 0.5) * HOURS_A_YEAR), 1e-9, "one half-life");
  // A six-hour half-life: four half-lives in the day, (½)⁴ of the old variance left.
  near(ewmaVol(c, HOUR, 6 * HOUR), Math.sqrt((0.02 ** 2 + (0.01 ** 2 - 0.02 ** 2) / 16) * HOURS_A_YEAR), 1e-9, "four half-lives");
});

test("ewmaVol: NaN under two returns", () => {
  assert.ok(Number.isNaN(ewmaVol(closesAt([100, 101]), HOUR, DAY)));
});

test("volView reads each horizon from its own window: a day and three of 15-minute closes, a week and a month of hourly ones", () => {
  // Hourly, 31 days: ±0.4%, and ±0.6% over the last week (returns 577..744); a 1% high-low range everywhere.
  const hourly = candles(745, HOUR, (i) => (i >= 577 ? 0.006 : 0.004) * (i % 2 ? 1 : -1));
  // 15-minute, 3 days: ±0.2%, and ±0.3% over the last day (returns 193..288).
  const quarter = candles(289, 900, (i) => (i >= 193 ? 0.003 : 0.002) * (i % 2 ? 1 : -1));
  const v = volView(hourly, quarter);
  const rv30d = Math.sqrt(((168 * 0.006 ** 2 + 552 * 0.004 ** 2) / 720) * HOURS_A_YEAR);
  near(v.rv7d, 0.006 * Math.sqrt(HOURS_A_YEAR), 1e-9, "rv7d: the last 168 hourly returns");
  near(v.rv30d, rv30d, 1e-9, "rv30d: the last 720 hourly returns");
  near(v.rv1d, 0.003 * Math.sqrt(QUARTERS_A_YEAR), 1e-9, "rv1d: the last 96 15-minute returns");
  near(v.rv3d, Math.sqrt(((96 * 0.003 ** 2 + 192 * 0.002 ** 2) / 288) * QUARTERS_A_YEAR), 1e-9, "rv3d: all 288");
  // Seeded on the first day at 0.4%, then 168 hours at 0.6%: the old variance keeps (½)^(168/24) = 1/128 of its weight.
  near(v.ewma, Math.sqrt((0.006 ** 2 - (0.006 ** 2 - 0.004 ** 2) / 128) * HOURS_A_YEAR), 1e-9, "EWMA, a day's half-life");
  near(v.parkinson7d, Math.sqrt((0.01 ** 2 / (4 * Math.LN2)) * HOURS_A_YEAR), 1e-9, "Parkinson over the week");
  // The last hour moved 0.3% each 15 minutes, against a month's 15-minute deviation of rv30d √(900 / YEAR).
  near(v.jumpSigmas, 0.003 / (rv30d * Math.sqrt(900 / YEAR)), 1e-9, "the largest 15-minute move in σ");
  assert.equal(v.spot, quarter[288].close);
  assert.equal(v.at, NOW);
});

// A month at ±0.4% an hour: rv30d = 0.4% √8,760, so one 15-minute deviation is 0.4% × √(8,760 × 900 / YEAR) = 0.2%.
const jumpCases: { name: string; at: number; window: number; expected: number }[] = [
  { name: "a 1% move 45 minutes before the last candle is a 5σ jump", at: 285, window: HOUR, expected: 5 },
  { name: "the same move an hour before falls just outside the hour", at: 284, window: HOUR, expected: 1 },
  { name: "a two-hour window sees the move an hour before", at: 284, window: 2 * HOUR, expected: 5 },
];
for (const c of jumpCases) {
  test(`volView jump: ${c.name}`, () => {
    const quarter = candles(289, 900, (i) => (i === c.at ? 0.01 : alt(0.002)(i)));
    near(volView(candles(745, HOUR, alt(0.004)), quarter, c.window).jumpSigmas, c.expected, 1e-9, "jump σ");
  });
}

test("volView: too few candles throws (47 hourly, or 47 15-minute)", () => {
  assert.throws(() => volView(candles(47, HOUR, alt(0.004)), candles(289, 900, alt(0.002))), /too few candles \(47 hourly, 289 15-minute\)/);
  assert.throws(() => volView(candles(745, HOUR, alt(0.004)), candles(47, 900, alt(0.002))), /too few candles \(745 hourly, 47 15-minute\)/);
});

const weightCases: [number, [number, number, number]][] = [
  [0, [0.6, 0.3, 0.1]],
  [0.5, [0.6, 0.3, 0.1]],
  [1, [0.6, 0.3, 0.1]],
  [1.0001, [0.45, 0.35, 0.2]],
  [3, [0.45, 0.35, 0.2]],
  [3.0001, [0.3, 0.4, 0.3]],
  [8, [0.3, 0.4, 0.3]],
];
for (const [days, expected] of weightCases) {
  test(`horizonWeights: ${days} days to expiry weigh (short, week, month) as ${expected.join(", ")}`, () => {
    assert.deepEqual(horizonWeights(days), expected);
    near(horizonWeights(days).reduce((a, b) => a + b, 0), 1, 1e-12, "the weights sum to 1");
  });
}

const fv = (o: Partial<VolView>): VolView => ({ ...makeVol({ rv: 0.4 }), ...o });
const forecastCases: { name: string; v: VolView; days: number; buffer: number; expected: number }[] = [
  { name: "every estimator at 40% forecasts 40%", v: fv({}), days: 7, buffer: 0, expected: 0.4 },
  { name: "the 5% seller's buffer goes on top", v: fv({}), days: 7, buffer: 500, expected: 0.42 },
  { name: "short = max(rv1d, EWMA): EWMA 80%", v: fv({ ewma: 0.8 }), days: 7, buffer: 0, expected: Math.sqrt(0.3 * 0.64 + 0.4 * 0.16 + 0.3 * 0.16) },
  { name: "short = max(rv1d, EWMA): rv1d 80% over EWMA 50%", v: fv({ rv1d: 0.8, ewma: 0.5 }), days: 7, buffer: 0, expected: Math.sqrt(0.3 * 0.64 + 0.4 * 0.16 + 0.3 * 0.16) },
  { name: "week = max(rv7d, Parkinson): Parkinson 70%", v: fv({ parkinson7d: 0.7 }), days: 7, buffer: 0, expected: Math.sqrt(0.3 * 0.16 + 0.4 * 0.49 + 0.3 * 0.16) },
  { name: "week = max(rv7d, Parkinson): rv7d 70% over Parkinson 30%", v: fv({ rv7d: 0.7, parkinson7d: 0.3 }), days: 7, buffer: 0, expected: Math.sqrt(0.3 * 0.16 + 0.4 * 0.49 + 0.3 * 0.16) },
  { name: "the month: rv30d 60%", v: fv({ rv30d: 0.6 }), days: 7, buffer: 0, expected: Math.sqrt(0.3 * 0.16 + 0.4 * 0.16 + 0.3 * 0.36) },
  { name: "rv3d is not in the forecast (only in the regime)", v: fv({ rv3d: 2 }), days: 7, buffer: 0, expected: 0.4 },
  { name: "within a day, rv1d 90% weighs 0.6", v: fv({ rv1d: 0.9 }), days: 0.5, buffer: 0, expected: Math.sqrt(0.6 * 0.81 + 0.3 * 0.16 + 0.1 * 0.16) },
  { name: "within three days, rv1d 90% weighs 0.45", v: fv({ rv1d: 0.9 }), days: 2, buffer: 0, expected: Math.sqrt(0.45 * 0.81 + 0.35 * 0.16 + 0.2 * 0.16) },
  { name: "a NaN estimator is passed over (rv1d NaN, EWMA 60%)", v: fv({ rv1d: NaN, ewma: 0.6 }), days: 7, buffer: 0, expected: Math.sqrt(0.3 * 0.36 + 0.4 * 0.16 + 0.3 * 0.16) },
];
for (const c of forecastCases) test(`forecastVol: ${c.name}`, () => near(forecastVol(c.v, c.days, c.buffer), c.expected, 1e-12, c.name));

const REGIME = { stressRatio: 1.5, jumpSigmas: 4, maxCandleAgeSecs: 7_200 };
const regimeCases: { name: string; v: VolView; now?: number; calm: boolean; notes?: RegExp[] }[] = [
  { name: "every estimator at 45%, fresh: calm", v: makeVol(), calm: true },
  { name: "rv1d exactly 1.5× rv30d: stress", v: makeVol({ rv: 0.5, rv1d: 0.75 }), calm: false, notes: [/^stress: realized 75\.0% over the last days against 50\.0% over the month \(1\.50x, limit 1\.5x\)$/] },
  { name: "rv1d just under 1.5× rv30d: calm", v: makeVol({ rv: 0.5, rv1d: 0.7499 }), calm: true },
  { name: "rv3d at 1.5× rv30d counts as well", v: makeVol({ rv: 0.5, rv3d: 0.75 }), calm: false, notes: [/^stress: realized 75\.0%/] },
  { name: "a 4σ 15-minute move: a jump", v: makeVol({ jumpSigmas: 4 }), calm: false, notes: [/^a jump: a 4\.0σ 15-minute move within the hour \(limit 4σ\)$/] },
  { name: "a 3.99σ move: calm", v: makeVol({ jumpSigmas: 3.99 }), calm: true },
  { name: "candles exactly 2 h old: still fresh", v: makeVol(), now: NOW + 7_200, calm: true },
  { name: "candles 2 h and a second old: stale", v: makeVol(), now: NOW + 7_201, calm: false, notes: [/^the index candles are 120 minutes old$/] },
  { name: "all three at once: three notes", v: makeVol({ rv: 0.5, rv1d: 1, jumpSigmas: 6 }), now: NOW + 3 * HOUR, calm: false, notes: [/minutes old/, /^stress/, /^a jump/] },
];
for (const c of regimeCases) {
  test(`regime: ${c.name}`, () => {
    const r = regime(c.v, c.now ?? NOW, REGIME);
    assert.equal(r.calm, c.calm, r.notes.join("; "));
    assert.equal(r.notes.length, c.notes?.length ?? 0, r.notes.join("; "));
    c.notes?.forEach((re, i) => assert.match(r.notes[i], re));
  });
}

/* =============================================================================================================== */
/* greeks.ts                                                                                                       */
/* =============================================================================================================== */

const blackCases: [string, number, number, number, number][] = [
  ["a 5.7% OTM ETH call, a week, 60%", 3_500, 3_700, 0.6, 7 / 365],
  ["a 14% ITM ETH call, a week, 60%", 3_500, 3_000, 0.6, 7 / 365],
  ["an ATM ETH call, a day, 80%", 3_500, 3_500, 0.8, 1 / 365],
  ["a far OTM SOL call, a month, 120%", 100, 150, 1.2, 30 / 365],
  ["a BTC call, 8 days, 50%", 60_000, 70_000, 0.5, 8 / 365],
];
for (const [name, F, K, sigma, T] of blackCases) {
  test(`black76 matches Black-76 written out: ${name}`, () => {
    const g = black76(F, K, sigma, T);
    const r = refCall(F, K, sigma, T);
    near(g.value, r.value, F * 4e-7, "value");
    near(g.delta, r.delta, 4e-7, "delta");
    rel(g.gamma, r.gamma, 1e-9, "gamma");
    rel(g.theta, r.theta, 1e-9, "theta");
    rel(g.vega, r.vega, 1e-9, "vega");
    // Put-call parity on the forward, and the put's value.
    const put = black76(F, K, sigma, T, false);
    near(g.value - put.value, F - K, F * 1e-9, "C − P = F − K");
    near(put.value, refPut(F, K, sigma, T), F * 4e-7, "put");
    near(g.delta - put.delta, 1, 1e-12, "call delta − put delta = 1");
  });
}

test("black76's greeks are the derivatives of the written-out price (finite differences)", () => {
  const [F, K, sigma, T] = [3_500, 3_700, 0.6, 7 / 365];
  const g = black76(F, K, sigma, T);
  const v = (f = F, s = sigma, t = T) => refCall(f, K, s, t).value;
  near(g.delta, (v(F + 1) - v(F - 1)) / 2, 1e-6, "delta = dV/dF");
  rel(g.gamma, (v(F + 1) - 2 * v() + v(F - 1)) / 1, 1e-4, "gamma = d²V/dF²");
  rel(g.vega, (v(F, sigma + 1e-4) - v(F, sigma - 1e-4)) / 2e-4 / 100, 1e-6, "vega per point");
  rel(g.theta, -(v(F, sigma, T) - v(F, sigma, T - 1e-6)) / 1e-6 / 365, 1e-5, "theta = −dV/dT, per day");
});

const ivCases: [number, number, number, number][] = [
  [3_500, 3_700, 0.6, 7 / 365],
  [3_500, 3_200, 0.45, 3 / 365],
  [3_500, 4_200, 1.1, 8 / 365],
  [60_000, 66_000, 0.35, 5 / 365],
];
for (const [F, K, sigma, T] of ivCases) {
  test(`impliedVol recovers ${sigma * 100}% from the written-out price of a ${K} call on ${F}`, () => {
    near(impliedVol(refCall(F, K, sigma, T).value, F, K, T), sigma, 2e-5, "IV");
  });
}

test("impliedVol is NaN at or under intrinsic, at or over the forward, and at expiry", () => {
  assert.ok(Number.isNaN(impliedVol(300, 3_500, 3_200, 7 / 365)), "an ITM call at intrinsic");
  assert.ok(Number.isNaN(impliedVol(3_500, 3_500, 3_700, 7 / 365)), "a call at the forward");
  assert.ok(Number.isNaN(impliedVol(40, 3_500, 3_700, 0)), "at expiry");
});

test("gammaLoss: ½ Γ S² (k σ / √365)², nine times as much at 3σ as at 1σ", () => {
  near(gammaLoss(0.001, 3_500, 0.5, 3), (0.5 * 0.001 * 5_250 ** 2) / 365, 1e-9, "3σ");
  near(gammaLoss(0.001, 3_500, 0.5, 1), (0.5 * 0.001 * 1_750 ** 2) / 365, 1e-9, "1σ");
});

test("black76 at the option's own volatility: theta pays the day's expected gamma cost exactly", () => {
  for (const [, F, K, sigma, T] of blackCases) {
    const g = black76(F, K, sigma, T);
    near(g.theta + gammaLoss(g.gamma, F, sigma, 1), 0, Math.abs(g.theta) * 1e-9, `${K} on ${F}`);
  }
});

test("black76 at expiry or with no volatility is intrinsic: an ITM call is worth F − K at delta 1", () => {
  assert.deepEqual(black76(4_000, 3_700, 0.6, 0), { value: 300, delta: 1, gamma: 0, theta: 0, vega: 0 });
  assert.deepEqual(black76(3_500, 3_700, 0, 7 / 365), { value: 0, delta: 0, gamma: 0, theta: 0, vega: 0 });
});

/* =============================================================================================================== */
/* edge.ts                                                                                                         */
/* =============================================================================================================== */

const SQRT_2_PI = Math.sqrt(2 / Math.PI);
const hedgeCases: { name: string; args: [number, number, number, number, number]; ratio: number; bps: number; expected: number }[] = [
  {
    name: "2|Δ| plus Γ S σ √T √(2/π), at 6 bps of notional",
    args: [0.3, 0.0015, 3_500, 0.5, 7 / 365],
    ratio: 1,
    bps: 6,
    expected: (0.6 + 0.0015 * 3_500 * 0.5 * Math.sqrt(7 / 365) * SQRT_2_PI) * 3_500 * 0.0006,
  },
  { name: "no hedge, no cost", args: [0.3, 0.0015, 3_500, 0.5, 7 / 365], ratio: 0, bps: 6, expected: 0 },
  { name: "half the hedge, half the cost", args: [0.3, 0.0015, 3_500, 0.5, 7 / 365], ratio: 0.5, bps: 6, expected: 0.5 * (0.6 + 0.0015 * 3_500 * 0.5 * Math.sqrt(7 / 365) * SQRT_2_PI) * 2.1 },
  { name: "a negative delta costs as its size", args: [-0.3, 0, 3_500, 0.5, 7 / 365], ratio: 1, bps: 6, expected: 0.6 * 3_500 * 0.0006 },
  { name: "past expiry only the round trip is left", args: [0.3, 0.0015, 3_500, 0.5, -1], ratio: 1, bps: 6, expected: 0.6 * 3_500 * 0.0006 },
];
for (const c of hedgeCases) test(`hedgeCost: ${c.name}`, () => near(hedgeCost(...c.args, { hedgeRatio: c.ratio, perpCostBps: c.bps }), c.expected, 1e-12, c.name));

/** A quote by hand: a $3,700 ETH call a week out, bid $50 at 58%, Derive's greeks given. */
const Q: OptionQuote = {
  name: "ETH-TEST-3700-C",
  strike: 3_700,
  expiry: NOW + 7 * DAY,
  isCall: true,
  bid: 50,
  ask: 52,
  bidSize: 10,
  askSize: 10,
  mark: 51,
  index: 3_500,
  forward: 3_500,
  iv: 0.6,
  bidIv: 0.58,
  askIv: 0.62,
  delta: 0.3,
  gamma: 0.0015,
  theta: -10,
  vega: 2,
  openInterest: 0,
};
const T7 = 7 / 365;
const terms = (o: Partial<WriteTerms> = {}, quote: Partial<OptionQuote> = {}): WriteTerms => ({
  quote: { ...Q, ...quote },
  fees: DEFAULT_FEES,
  expiry: NOW + 7 * DAY,
  now: NOW,
  spot: 3_500,
  sigma: 0.45,
  collateral: 1_417.5,
  hedgeMargin: 735,
  venueSpread: 0.2,
  amount: 10,
  ...o,
});
const hedgeQ = (sigma: number) => (0.6 + 0.0015 * 3_500 * sigma * Math.sqrt(T7) * SQRT_2_PI) * 3_500 * 0.0006;

test("evaluateWrite: every number of a write, by hand", () => {
  const e = evaluateWrite(terms(), DEFAULT_STRATEGY);
  const fee = (0.5 + Math.min(0.0003 * 3_500 * 10, 0.125 * 50 * 10)) / 10;
  const net = 50 - fee - 0.2;
  const fair = refCall(3_500, 3_700, 0.45, T7).value;
  const edge = net - fair - hedgeQ(0.45);
  near(e.days, 7, 1e-12, "days");
  near(e.fee, 1.1, 1e-12, "Derive's fee a contract: $0.50 a trade and 0.03% of the index");
  near(e.netPremium, net, 1e-12, "net premium");
  near(e.fair, fair, 2e-3, "fair at the forecast");
  near(e.hedgeCost, hedgeQ(0.45), 1e-12, "hedge cost");
  near(e.edge, edge, 2e-3, "edge");
  near(e.capital, 2_152.5, 1e-12, "capital: collateral and hedge margin");
  near(e.rocPerDay, edge / 2_152.5 / 7, 2e-7, "ROC per day");
  near(e.apr, (edge / 2_152.5 / 7) * 365, 5e-5, "APR");
  near(e.volEdge, 0.13, 1e-12, "bid IV − σ");
  near(e.theta, 10, 0, "theta earned a day");
  near(e.thetaGamma, 10 / stressHand(0.0015, 3_500, 0.45, 1), 1e-9, "theta over the 1σ gamma cost");
  near(e.stressLoss, stressHand(0.0015, 3_500, 0.45, 3), 1e-9, "the 3σ day");
  assert.deepEqual(e.failures, []);
});

const gateFair = refCall(3_500, 3_700, 0.45, T7).value;
const writeGateCases: { name: string; t: WriteTerms; failures: RegExp[] }[] = [
  { name: "bid IV 4.9 points over the forecast: the volatility gate", t: terms({}, { bidIv: 0.499 }), failures: [/^bid IV 49\.9% is not 5\.0% over the forecast 45\.0%$/] },
  { name: "bid IV 5.1 points over: passes", t: terms({}, { bidIv: 0.501 }), failures: [] },
  { name: "a $20 bid under the call's value: no edge (and no APR check)", t: terms({}, { bid: 20 }), failures: [/^no edge: \$18\.70 net premium against \$\d+\.\d\d expected payoff and \$\d\.\d\d of hedging$/] },
  {
    name: "an edge of 20% of the net premium: under 25% (on $1,735 of capital, so the APR passes)",
    t: terms({ collateral: 1_000 }, { bid: (gateFair + hedgeQ(0.45)) / 0.8 + 1.3 }),
    failures: [/^edge \$[\d.]+ is under 25% of the \$[\d.]+ premium$/],
  },
  { name: "the edge on $100,735 of capital: under 15% a year", t: terms({ collateral: 100_000 }), failures: [/^1\.\d% a year on its capital, under 15\.0%$/] },
  { name: "a low bid IV and a low bid: two failures", t: terms({}, { bidIv: 0.4, bid: 5 }), failures: [/^bid IV 40\.0%/, /^no edge/] },
];
for (const c of writeGateCases) {
  test(`evaluateWrite gate: ${c.name}`, () => {
    const e = evaluateWrite(c.t, DEFAULT_STRATEGY);
    assert.equal(e.failures.length, c.failures.length, e.failures.join("; "));
    c.failures.forEach((re, i) => assert.match(e.failures[i], re));
  });
}

test("evaluateWrite: no forward or index from Derive falls back to the venue's spot", () => {
  const base = evaluateWrite(terms(), DEFAULT_STRATEGY);
  const bare = evaluateWrite(terms({}, { forward: 0, index: 0 }), DEFAULT_STRATEGY);
  near(bare.fair, base.fair, 1e-12, "fair");
  near(bare.fee, base.fee, 1e-12, "fee");
});

const ev = (name: string, rocPerDay: number, failures: string[] = []): WriteEval => ({ ...evaluateWrite(terms(), DEFAULT_STRATEGY), name, rocPerDay, failures });
const bestCases: { name: string; evals: WriteEval[]; expected?: string }[] = [
  { name: "the highest ROC a day among those that pass", evals: [ev("A", 0.0015), ev("B", 0.001), ev("C", 0.0018)], expected: "C" },
  { name: "a failing call is passed over whatever its ROC", evals: [ev("A", 0.01, ["no edge"]), ev("B", 0.0015)], expected: "B" },
  { name: "none passes: none", evals: [ev("A", 0.01, ["x"]), ev("B", 0.02, ["y"])] },
  { name: "nothing weighed: none", evals: [] },
];
for (const c of bestCases) test(`bestWrite: ${c.name}`, () => assert.equal(bestWrite(c.evals)?.name, c.expected));

const holdCases: { name: string; sigma: number; quote?: Partial<OptionQuote>; collateral?: number; check: (h: ReturnType<typeof evaluateHold>) => void }[] = [
  {
    name: "the market still overpays at a 45% forecast: buying back would lose",
    sigma: 0.45,
    check: (h) => {
      near(h.coverCost, 52 + 1.1 + 0.2, 1e-12, "ask, its fee and the spread");
      near(h.fair, refCall(3_500, 3_700, 0.45, T7).value, 2e-3, "fair");
      near(h.coverEdge, refCall(3_500, 3_700, 0.45, T7).value - 53.3, 2e-3, "cover edge");
      assert.ok(h.coverEdge < 0);
      near(h.thetaYieldBps, (10 / 1_417.5) * 10_000, 1e-9, "theta in bps of collateral");
      near(h.stressLoss, stressHand(0.0015, 3_500, 0.45), 1e-9, "stress loss");
      near(h.days, 7, 1e-12, "days");
    },
  },
  {
    name: "a 90% forecast prices the call over its ask: buying back saves money",
    sigma: 0.9,
    check: (h) => {
      near(h.coverEdge, refCall(3_500, 3_700, 0.9, T7).value - 53.3, 2e-3, "cover edge");
      assert.ok(h.coverEdge > 40);
    },
  },
  { name: "a cheap ask's fee is capped at 12.5% of it", sigma: 0.45, quote: { ask: 2 }, check: (h) => near(h.coverCost, 2 + (0.5 + 0.125 * 2 * 10) / 10 + 0.2, 1e-12, "cover cost") },
  { name: "no collateral: no theta yield", sigma: 0.45, collateral: 0, check: (h) => assert.equal(h.thetaYieldBps, 0) },
];
for (const c of holdCases) {
  test(`evaluateHold: ${c.name}`, () => {
    const t = terms({ sigma: c.sigma }, c.quote);
    c.check(evaluateHold({ quote: t.quote, fees: DEFAULT_FEES, expiry: t.expiry, now: NOW, spot: 3_500, sigma: c.sigma, collateral: c.collateral ?? 1_417.5, venueSpread: 0.2, amount: 10 }, DEFAULT_STRATEGY));
  });
}

test("bookGreeks: two legs and a perp, summed by hand", () => {
  const q2: OptionQuote = { ...Q, delta: 0.5, gamma: 0.003, theta: -20, vega: 1.5 };
  const b = bookGreeks(
    [
      { contracts: 10, quote: Q, sigma: 0.45 },
      { contracts: 5, quote: q2, sigma: 0.6 },
    ],
    4.5,
    3_500,
    DEFAULT_STRATEGY,
  );
  assert.equal(b.calls, 15);
  near(b.callDelta, 5.5, 1e-12, "Σ n Δ");
  near(b.netDelta, -1, 1e-12, "perp − calls' delta");
  near(b.dollarDelta, -3_500, 1e-9, "net delta × spot");
  near(b.dollarGamma, (-(10 * 0.0015 + 5 * 0.003) * 3_500 ** 2) / 100, 1e-9, "−Σ n Γ S² / 100");
  near(b.theta, 200, 1e-12, "Σ n × −θ");
  near(b.vega, -27.5, 1e-12, "−Σ n ν");
  near(b.stressLoss, 10 * stressHand(0.0015, 3_500, 0.45) + 5 * stressHand(0.003, 3_500, 0.6), 1e-9, "Σ n × stress at each leg's σ");
});

/* =============================================================================================================== */
/* venue.ts                                                                                                        */
/* =============================================================================================================== */

const L = FORK_LIMITS;
const at = (strike: number, o: SeriesOpts = {}) => makeSeries({ strike, ...o });
const valueCapCases: { name: string; s: SeriesView; spot: bigint; expected: bigint }[] = [
  { name: "an OTM call: 10% of spot of time value", s: at(3_700), spot: SPOT, expected: usdc(350) },
  { name: "an ITM call: intrinsic plus 10% of spot", s: at(3_000), spot: SPOT, expected: usdc(850) },
  { name: "a deep ITM call: capped at spot", s: at(100), spot: SPOT, expected: SPOT },
  { name: "an OTM put: 10% of spot", s: at(3_000, { isCall: false }), spot: SPOT, expected: usdc(350) },
  { name: "a deep ITM put: capped at its strike", s: at(3_000, { isCall: false }), spot: usdc(100), expected: usdc(2_900 + 10) },
];
for (const c of valueCapCases) test(`valueCap: ${c.name}`, () => assert.equal(valueCap(c.s, c.spot, L), c.expected));

const markCases: { name: string; s: SeriesView; now?: number; expected: bigint | undefined }[] = [
  { name: "a fresh mark", s: at(3_700, { mark: usdc(30) }), expected: usdc(30) },
  { name: "a mark over the value cap is cut to it", s: at(3_700, { mark: usdc(400) }), expected: usdc(350) },
  { name: "posted exactly the mark's TTL ago: fresh", s: at(3_700, { mark: usdc(30), markedAt: NOW - 120 }), expected: usdc(30) },
  { name: "posted a second past its TTL: stale", s: at(3_700, { mark: usdc(30), markedAt: NOW - 121 }), expected: undefined },
  { name: "at expiry: none", s: at(3_700, { mark: usdc(30), expiresIn: 0 }), expected: undefined },
  { name: "a zero mark: none", s: at(3_700, { mark: 0n }), expected: undefined },
];
for (const c of markCases) test(`freshMark: ${c.name}`, () => assert.equal(freshMark(c.s, SPOT, c.now ?? NOW, L), c.expected));

const shortCostCases: { name: string; s: SeriesView; spot?: bigint; expected: bigint }[] = [
  { name: "settled: intrinsic at the settlement price, no penalty", s: at(3_700, { settled: true, settlementPrice: usdc(3_800) }), expected: usdc(100) },
  { name: "a fresh mark: the mark plus the 10% liquidation discount", s: at(3_700, { mark: usdc(30) }), expected: usdc(33) },
  { name: "no fresh mark: maintenance (15% of spot) plus 10%", s: at(3_700, { mark: usdc(30), markedAt: NOW - 121 }), expected: usdc(577.5) },
  { name: "expired, not settled: the settlement band (2% of spot) plus 10%", s: at(3_700, { mark: usdc(30), expiresIn: 0 }), expected: usdc(77) },
  { name: "ITM with a mark under intrinsic: intrinsic plus 10%", s: at(3_000, { mark: usdc(400) }), expected: usdc(550) },
  { name: "deep ITM with no mark: capped at spot", s: at(100, { mark: 0n }), expected: SPOT },
];
for (const c of shortCostCases) test(`shortCost: ${c.name}`, () => assert.equal(shortCost(c.s, c.spot ?? SPOT, NOW, L), c.expected));

test("requiredCollateral: a call holds fair plus bps of spot a contract; a put its strike, rounded up", () => {
  assert.equal(requiredCollateral(at(3_700, { mark: usdc(30) }), SPOT, NOW, L, 2_500n, qty(2)), usdc((30 + 875) * 2));
  assert.equal(requiredCollateral(at(3_000, { mark: usdc(400) }), SPOT, NOW, L, 2_500n, qty(2)), usdc((500 + 875) * 2), "ITM: intrinsic when it beats the mark");
  assert.equal(requiredCollateral(at(3_333.333333, { isCall: false }), SPOT, NOW, L, 2_500n, 3n), 10_000n, "a put: 3,333.333333 × 0.000003 = 0.009999999, up to 0.01");
});

test("backing: a leg's collateral plus what its own pending buy-backs reserved, nothing else", () => {
  const s = at(3_700);
  const other = at(3_800);
  const leg = makeLeg(s, { collateral: usdc(1_000) });
  const position: PositionView = {
    margin: s.address,
    legs: [leg],
    intents: [makeIntent(s, { kind: "closeShort", reserved: usdc(200) }), makeIntent(s, { kind: "openShort", reserved: usdc(50), escrowed: usdc(50) }), makeIntent(other, { kind: "closeShort", reserved: usdc(70) })],
  };
  assert.equal(backing(position, leg), usdc(1_200));
});

const valueCases: { name: string; build: () => { position: PositionView; series: SeriesView[] }; check: (b: ReturnType<typeof valuePosition>) => void }[] = [
  {
    name: "a leg at a fresh mark: collateral less 10 × the liquidation price (exit) or the mark (entry)",
    build: () => {
      const s = at(3_700, { mark: usdc(30) });
      return { series: [s], position: { margin: s.address, legs: [makeLeg(s, { collateral: usdc(14_175) })], intents: [] } };
    },
    check: (b) => {
      assert.equal(b.exitValue, usdc(14_175 - 330));
      assert.equal(b.entryValue, usdc(14_175 - 300));
      assert.equal(b.written, qty(10));
      assert.equal(b.stale, undefined);
    },
  },
  {
    name: "a call deep in the money costs at most the collateral behind it",
    build: () => {
      const s = at(3_000, { mark: usdc(520) });
      return { series: [s], position: { margin: s.address, legs: [makeLeg(s, { collateral: usdc(2_000) })], intents: [] } };
    },
    check: (b) => {
      assert.equal(b.exitValue, 0n);
      assert.equal(b.entryValue, 0n);
    },
  },
  {
    name: "a pending buy-back's reserve backs the leg and counts as the vault's",
    build: () => {
      const s = at(3_000, { mark: usdc(520) });
      const leg = makeLeg(s, { collateral: usdc(2_000) });
      return { series: [s], position: { margin: s.address, legs: [leg], intents: [makeIntent(s, { kind: "closeShort", reserved: usdc(1_000), escrowed: usdc(25) })] } };
    },
    check: (b) => assert.equal(b.exitValue, usdc(2_000 + 1_000 + 25 - 3_000)),
  },
  {
    name: "a settled leg is worth its payout, is not counted as written, and needs no mark",
    build: () => {
      const s = at(3_700, { settled: true, settlementPrice: usdc(3_800), expiresIn: -DAY, mark: 0n });
      return { series: [s], position: { margin: s.address, legs: [makeLeg(s, { collateral: usdc(14_175) })], intents: [] } };
    },
    check: (b) => {
      assert.equal(b.exitValue, usdc(14_175 - 1_000));
      assert.equal(b.written, 0n);
      assert.equal(b.stale, undefined);
    },
  },
  {
    name: "a write's escrow counts, and its calls as being written",
    build: () => {
      const s = at(3_700, { mark: usdc(30) });
      return { series: [s], position: { margin: s.address, legs: [], intents: [makeIntent(s, { amount: qty(2), escrowed: usdc(2_835) })] } };
    },
    check: (b) => {
      assert.equal(b.exitValue, usdc(2_835));
      assert.equal(b.writing, qty(2));
      assert.equal(b.series.length, 1);
    },
  },
  {
    name: "stale: no fresh mark",
    build: () => {
      const s = at(3_700, { mark: usdc(30), markedAt: NOW - 121 });
      return { series: [s], position: { margin: s.address, legs: [makeLeg(s)], intents: [] } };
    },
    check: (b) => assert.match(b.stale ?? "", /has no fresh mark$/),
  },
  {
    name: "stale: expired and not settled",
    build: () => {
      const s = at(3_700, { mark: usdc(30), expiresIn: -60 });
      return { series: [s], position: { margin: s.address, legs: [makeLeg(s)], intents: [] } };
    },
    check: (b) => assert.match(b.stale ?? "", /expired and waits for settlement$/),
  },
  {
    name: "stale: a leg's series is not readable",
    build: () => {
      const s = at(3_700);
      return { series: [], position: { margin: s.address, legs: [makeLeg(s)], intents: [] } };
    },
    check: (b) => assert.match(b.stale ?? "", /is not readable$/),
  },
];
for (const c of valueCases) {
  test(`valuePosition: ${c.name}`, () => {
    const { position, series } = c.build();
    c.check(valuePosition(position, new Map(series.map((s) => [s.address.toBase58(), s])), SPOT, NOW, L));
  });
}

/* =============================================================================================================== */
/* strategy.ts: shared scenes                                                                                      */
/* =============================================================================================================== */

interface Held {
  strike?: number;
  expiresIn?: number;
  amount?: number;
  collateral?: bigint;
  closing?: number;
  mark?: bigint;
  markedAt?: number;
  settled?: boolean;
  settlementPrice?: bigint;
  /** Derive's quote (`makeQuote` options at the scene's spot), or none. */
  quote?: QuoteOpts | null;
}

/** A vault holding `held` legs at `spotUsd` (ETH $3,500 by default), every series marked at 60% at that spot. */
function scene(held: Held[], o: StateOpts & { spotUsd?: number } = {}) {
  const { spotUsd = SPOT_USD, ...rest } = o;
  const spot = usdc(spotUsd);
  const series = held.map((h) => makeSeries({ strike: h.strike, expiresIn: h.expiresIn, spot: spotUsd, mark: h.mark, markedAt: h.markedAt, settled: h.settled, settlementPrice: h.settlementPrice }));
  const legs = held.map((h, i) => {
    const amount = qty(h.amount ?? 10);
    return makeLeg(series[i], { amount, closing: qty(h.closing ?? 0), collateral: h.collateral ?? launchCollateral(amount, spot) });
  });
  const state = makeState({ spot, ...rest, series: [...series, ...(rest.series ?? [])], legs: [...legs, ...(rest.legs ?? [])] });
  const quotes = quotesOf(...series.map((s, i): [SeriesView, OptionQuote | undefined] => [s, held[i].quote === null ? undefined : makeQuote(s, { spot: spotUsd, ...held[i].quote })]));
  return { state, series, legs, quotes, spot, pairs: series.map((s, i): [SeriesView, LegView] => [s, legs[i]]) };
}

/** Derive quoting 4 points under the venue's 60% mark (ask at 58%): a buy-back fits the 5% band. */
const FITS: QuoteOpts = { iv: 0.56 };

/* =============================================================================================================== */
/* strategy.ts: capital()                                                                                          */
/* =============================================================================================================== */

test("capital: the exit value is idle, Phoenix's equity and each leg's collateral less its buy-back at the liquidation price", () => {
  const { state, pairs, spot } = scene([{}], { idle: usdc(50_000), perp: { equity: usdc(2_500.25) } });
  const c = counted(state);
  assert.equal(c.exit, exitHand(usdc(50_000), usdc(2_500.25), pairs, spot));
  assert.equal(c.written, qty(10));
  assert.equal(c.writing, 0n);
  assert.deepEqual(c.series, [pairs[0][0].address.toBase58()]);
});

test("capital: the queue's share and the idle reserve are rounded up, and free idle is what is left", () => {
  // No legs: exit = idle = $100,000.000001; a third of the shares queued; min_idle 10%.
  const state = makeState({ idle: 100_000_000_001n, supply: 3_000_000n, queuedShares: 1_000_000n });
  const c = counted(state);
  assert.equal(c.exit, 100_000_000_001n);
  assert.equal(c.queueReserve, 33_333_333_334n, "⌈100,000.000001 / 3⌉");
  assert.equal(c.idleReserve, 10_000_000_001n, "⌈10% of 100,000.000001⌉");
  assert.equal(c.free, 100_000_000_001n - 33_333_333_334n - 10_000_000_001n);
});

test("capital: free idle never goes negative when the queue is owed more than idle holds", () => {
  const c = counted(makeState({ idle: usdc(1_000), perp: { equity: usdc(99_000) }, supply: qty(100_000), queuedShares: qty(50_000) }));
  assert.equal(c.queueReserve, usdc(50_000));
  assert.equal(c.free, 0n);
});

test("capital: no shares, no queue reserve", () => {
  assert.equal(counted(makeState({ supply: 0n, queuedShares: qty(5) })).queueReserve, 0n);
});

test("capital: an unreadable Phoenix account cannot be counted", () => {
  assert.equal(capital(makeState({ perp: null, perpError: "simulation failed" })), "Phoenix's views are unreadable (simulation failed)");
});

test("capital: a stale spot stops the count only when there are legs to price", () => {
  assert.equal(capital(scene([{}], { spotLive: false }).state), "the venue's spot is stale");
  assert.equal(counted(makeState({ spotLive: false })).exit, usdc(100_000));
});

test("capital: a leg with no fresh mark makes the vault unvaluable, as the program refuses it", () => {
  assert.match(capital(scene([{ markedAt: NOW - 121 }]).state) as string, /has no fresh mark$/);
});

/* =============================================================================================================== */
/* strategy.ts: planHousekeeping                                                                                   */
/* =============================================================================================================== */

const settleCases: { name: string; settlement: number; owe: string; back: string }[] = [
  { name: "in the money by $200: owes $2,000 of its $14,175", settlement: 3_900, owe: "$2,000", back: "$12,175" },
  { name: "deep in the money: the payout is capped at the collateral", settlement: 6_000, owe: "$14,175", back: "$0" },
  { name: "out of the money: all the collateral comes back", settlement: 3_600, owe: "$0", back: "$14,175" },
];
for (const c of settleCases) {
  test(`planHousekeeping settle: ${c.name}`, () => {
    const { state, series } = scene([{ settled: true, settlementPrice: usdc(c.settlement), collateral: usdc(14_175), expiresIn: -HOUR }]);
    const plan = planHousekeeping(state, S());
    const settle = only(plan, "settle");
    assert.equal(settle.length, 1);
    assert.ok(settle[0].series.equals(series[0].address));
    assert.ok(settle[0].reason.includes(`10 calls owe ${c.owe}, ${c.back} of collateral comes back`), settle[0].reason);
  });
}

test("planHousekeeping: a settled leg with a buy-back pending waits for the operator to cancel it", () => {
  const plan = planHousekeeping(scene([{ settled: true, settlementPrice: usdc(3_600), closing: 4, expiresIn: -HOUR }]).state, S());
  assert.deepEqual(plan.actions, []);
  assert.match(plan.notes[0], /settled with a buy-back pending: the operator cancels it first$/);
});

const orderCases: { name: string; o: Parameters<typeof makeIntent>[1]; expected: Action["kind"] | undefined }[] = [
  { name: "expired a second ago: cancelExpired", o: { createdAt: NOW - 61, expiresAt: NOW - 1 }, expected: "cancelExpired" },
  { name: "expiring this second: not yet", o: { createdAt: NOW - 60, expiresAt: NOW }, expected: undefined },
  { name: "a buy-back expired: cancelExpired", o: { kind: "closeShort", createdAt: NOW - 61, expiresAt: NOW - 1 }, expected: "cancelExpired" },
  { name: "resting 600 s (cancelAfterSecs): requestCancel", o: { createdAt: NOW - 600, expiresAt: NOW + 3_000 }, expected: "requestCancel" },
  { name: "resting 599 s: left", o: { createdAt: NOW - 599, expiresAt: NOW + 3_000 }, expected: undefined },
  { name: "resting long, cancel already asked: left", o: { createdAt: NOW - 900, expiresAt: NOW + 3_000, cancelRequested: true }, expected: undefined },
  { name: "expired with cancel already asked: cancelExpired", o: { createdAt: NOW - 900, expiresAt: NOW - 1, cancelRequested: true }, expected: "cancelExpired" },
  { name: "an order kind the vault never sends is ignored", o: { kind: "open", createdAt: NOW - 900, expiresAt: NOW - 1 }, expected: undefined },
];
for (const c of orderCases) {
  test(`planHousekeeping order: ${c.name}`, () => {
    const s = makeSeries();
    const intent = makeIntent(s, c.o);
    const plan = planHousekeeping(makeState({ series: [s], intents: [intent] }), S());
    assert.deepEqual(
      plan.actions.map((a) => a.kind),
      c.expected ? [c.expected] : [],
    );
    if (c.expected) assert.equal((plan.actions[0] as Of<"cancelExpired">).intentId, intent.id);
  });
}

test("planHousekeeping: queued withdrawals are paid oldest first, four a tick", () => {
  const times = [NOW - 10, NOW - 500, NOW - 30, NOW - 7_000, NOW - 2, NOW - 90];
  const requests = times.map((requestedAt) => makeRequest({ requestedAt }));
  const plan = planHousekeeping(makeState({ requests }), S());
  const claims = only(plan, "claim");
  const oldest = [...requests].sort((a, b) => a.requestedAt - b.requestedAt).slice(0, 4);
  assert.deepEqual(
    claims.map((c) => c.request.toBase58()),
    oldest.map((r) => r.address.toBase58()),
  );
});

test("planHousekeeping: no idle, no claims, a note", () => {
  const plan = planHousekeeping(makeState({ idle: 0n, requests: [makeRequest()] }), S());
  assert.deepEqual(plan.actions, []);
  assert.deepEqual(plan.notes, ["1 queued withdrawals wait for idle USDC"]);
});

test("planHousekeeping: a vault that cannot be valued pays no claims", () => {
  const plan = planHousekeeping(makeState({ perp: null, perpError: "down", requests: [makeRequest()] }), S());
  assert.deepEqual(plan.actions, []);
  assert.deepEqual(plan.notes, ["1 queued withdrawals wait: Phoenix's views are unreadable (down)"]);
});

/* =============================================================================================================== */
/* strategy.ts: planDefend                                                                                         */
/* =============================================================================================================== */

test("planDefend: a quiet leg (delta 0.25, the market over the forecast, collateral ample) is left alone", () => {
  const { state, quotes } = scene([{ quote: FITS }]);
  assert.deepEqual(planDefend(state, quotes, S(), makeMarket()), { actions: [], notes: [] });
});

test("planDefend trigger 0: winding down buys every call back for at most the band", () => {
  const { state, quotes, series, spot } = scene([{ quote: FITS }]);
  const plan = planDefend(state, quotes, S({ windDown: true }), makeMarket());
  const [cover] = only(plan, "cover");
  assert.equal(cover.amount, qty(10));
  assert.equal(cover.maxUsdc, bandHand(series[0], spot, qty(10)));
  assert.match(cover.reason, /winding down \(the strategy's windDown\): every call is bought back; buy back 10 for at most/);
});

const deltaCases: [number, boolean][] = [
  [0.65, true],
  [0.6499, false],
  [0.9, true],
];
for (const [delta, covers] of deltaCases) {
  test(`planDefend trigger 1: Derive's delta ${delta} ${covers ? "reaches" : "is under"} closeDelta 0.65`, () => {
    const { state, quotes } = scene([{ quote: { ...FITS, over: { delta } } }]);
    const plan = planDefend(state, quotes, S(), makeMarket());
    assert.equal(only(plan, "cover").length, covers ? 1 : 0);
    if (covers) assert.match(only(plan, "cover")[0].reason, new RegExp(`Derive's delta ${delta.toFixed(2)} reached 0\\.65`));
  });
}

/** A 90% forecast (94.5% with the buffer): the call is worth far more than Derive asks. */
const HOT = makeMarket({ vol: makeVol({ rv: 0.9 }) });

test("planDefend trigger 2: the edge has flipped (ask + fee + spread ≤ 85% of the call's value at the forecast, saving ≥ $25)", () => {
  const { state, quotes, series } = scene([{ quote: FITS }]);
  const q = quotes.get(series[0].address.toBase58())!;
  const fair = refCall(3_500, 3_700, 0.945, 7 / 365).value;
  const coverCost = q.ask + (0.5 + Math.min(0.0003 * 3_500 * 10, 0.125 * q.ask * 10)) / 10 + 0.2;
  assert.ok(coverCost <= 0.85 * fair, "precondition: the edge flipped");
  const [cover] = only(planDefend(state, quotes, S(), HOT), "cover");
  assert.equal(cover.amount, qty(10));
  const saved = Number(/staying short expects to lose \$([\d.]+)/.exec(cover.reason)![1]);
  near(saved, (fair - coverCost) * 10, 0.02, "what staying short expects to lose");
});

test("planDefend trigger 2: under $25 of saving (0.1 calls) is not worth a buy-back", () => {
  const { state, quotes } = scene([{ quote: FITS, amount: 0.1 }]);
  assert.deepEqual(only(planDefend(state, quotes, S(), HOT), "cover"), []);
});

test("planDefend trigger 2: buying back at 90% of the forecast's value is not 15% under it; at 84% it is", () => {
  const fair = refCall(3_500, 3_700, 0.945, 7 / 365).value;
  const ask = (q: number) => q * fair - 1.3; // fee $1.10 and spread $0.20 a contract on top
  // The trigger fires or not; whether the band then lets the buy-back go is another rule (its note says so).
  const said = (plan: Plan) => [...plan.notes, ...plan.actions.map((a) => a.reason)].some((t) => /staying short expects to lose/.test(t));
  const at90 = scene([{ quote: { ...FITS, over: { ask: ask(0.9) } } }]);
  assert.equal(said(planDefend(at90.state, at90.quotes, S(), HOT)), false, "10% under: kept");
  const at84 = scene([{ quote: { ...FITS, over: { ask: ask(0.84) } } }]);
  assert.equal(said(planDefend(at84.state, at84.quotes, S(), HOT)), true, "16% under: the edge flipped");
});

test("planDefend trigger 2: ignoreGates buys nothing back on the forecast alone", () => {
  const { state, quotes } = scene([{ quote: FITS }]);
  assert.deepEqual(planDefend(state, quotes, S({ ignoreGates: true }), HOT).actions, []);
});

test("planDefend trigger 3: over 150% of the gamma budget, the leg is cut back to the budget", () => {
  const { state, quotes, series, pairs, spot } = scene([{ quote: FITS }]);
  const q = quotes.get(series[0].address.toBase58())!;
  const per = stressHand(q.gamma, 3_500, SIGMA);
  const total = 10 * per;
  const budget = (dollars(exitHand(usdc(100_000), 0n, pairs, spot)) * 20) / 10_000;
  assert.ok(total > 1.5 * budget, "precondition: a 0.2% budget is exceeded");
  const plan = planDefend(state, quotes, S({ maxGammaLossBps: 20 }), makeMarket());
  const [cover] = only(plan, "cover");
  const amount = Math.min(10, Math.ceil(((total - budget) / per) * 100) / 100);
  assert.equal(cover.amount, qty(amount));
  const behind = (launchCollateral(qty(10)) * qty(amount)) / qty(10);
  assert.equal(cover.maxUsdc, bmin(bandHand(series[0], spot, qty(amount)), behind));
  assert.match(cover.reason, /the book loses \$[\d,.]+ on a 3σ day, over its 0\.2% gamma budget/);
  // Within 150% of the budget: nothing.
  assert.deepEqual(only(planDefend(state, quotes, S({ maxGammaLossBps: Math.ceil((total / 1.5 / dollars(exitHand(usdc(100_000), 0n, pairs, spot))) * 10_000) + 1 }), makeMarket()), "cover"), []);
});

test("planDefend trigger 3: the cut picks the leg with the largest stress loss per contract, not the largest in total", () => {
  // 40 calls a week out at $3,900 (low gamma, the larger total) and 5 calls a day out at $3,550 (high gamma).
  const { state, quotes, series, pairs, spot } = scene([
    { strike: 3_900, expiresIn: 7 * DAY, amount: 40, quote: FITS },
    { strike: 3_550, expiresIn: DAY, amount: 5, quote: FITS },
  ]);
  const [far, close] = series.map((s) => stressHand(quotes.get(s.address.toBase58())!.gamma, 3_500, SIGMA));
  assert.ok(40 * far > 5 * close && close > far, "precondition: the far leg loses more in total, the near one more per contract");
  const exit = dollars(exitHand(usdc(100_000), 0n, pairs, spot));
  const budget = (exit * 30) / 10_000;
  const total = 40 * far + 5 * close;
  assert.ok(total > 1.5 * budget);
  const covers = only(planDefend(state, quotes, S({ maxGammaLossBps: 30 }), makeMarket()), "cover");
  assert.equal(covers.length, 1);
  assert.ok(covers[0].series.equals(series[1].address), "the near, high-gamma leg");
  assert.equal(covers[0].amount, qty(Math.min(5, Math.ceil(((total - budget) / close) * 100) / 100)));
});

const takeProfitCases: [string, number, bigint, boolean][] = [
  ["a $1.00 mark (≤ 3 bps of $3,500 = $1.05) with 120 h to run: bought back", 120, usdc(1), true],
  ["exactly 48 h to run: bought back", 48, usdc(1), true],
  ["47 h to run: left to expire", 47, usdc(1), false],
  ["a $1.06 mark: over 3 bps, kept", 120, usdc(1.06), false],
];
for (const [name, hours, mark, covers] of takeProfitCases) {
  test(`planDefend trigger 4, take profit: ${name}`, () => {
    const { state, quotes, series, spot } = scene([{ strike: 4_300, expiresIn: hours * HOUR, mark, quote: null }]);
    const c = only(planDefend(state, quotes, S(), makeMarket()), "cover");
    assert.equal(c.length, covers ? 1 : 0);
    if (covers) {
      assert.equal(c[0].maxUsdc, bandHand(series[0], spot, qty(10)), "the mark plus 5%, and the spread");
      assert.match(c[0].reason, new RegExp(`the mark \\$1 is under 3 bps of spot with ${hours}h left: take the profit, free the collateral`));
    }
  });
}

const idleCases: [string, Partial<OptionQuote>, boolean][] = [
  ["delta 0.05 earning 0.2 / 1,417.5 = 1.41 bps a day: bought back", { delta: 0.05, theta: -0.2, ask: 4, bid: 3 }, true],
  ["theta 0.3 is 2.12 bps a day: kept", { delta: 0.05, theta: -0.3, ask: 4, bid: 3 }, false],
  ["delta 0.10 is inside the band: kept", { delta: 0.1, theta: -0.2, ask: 4, bid: 3 }, false],
];
for (const [name, over, covers] of idleCases) {
  test(`planDefend trigger 5, idle capital: ${name}`, () => {
    const { state, quotes, series, spot } = scene([{ strike: 4_300, expiresIn: 5 * DAY, mark: usdc(5), quote: { over } }]);
    const c = only(planDefend(state, quotes, S(), makeMarket()), "cover");
    assert.equal(c.length, covers ? 1 : 0);
    if (covers) {
      assert.equal(c[0].maxUsdc, bandHand(series[0], spot, qty(10)));
      assert.match(c[0].reason, /at 0\.05 delta its theta earns 1\.41 bps a day on its collateral, under 2: free the collateral/);
    }
  });
}

test("planDefend: the triggers' order: windDown, then delta, then the flipped edge", () => {
  const both = scene([{ quote: { ...FITS, over: { delta: 0.7 } } }]);
  assert.match(only(planDefend(both.state, both.quotes, S(), HOT), "cover")[0].reason, /Derive's delta 0\.70 reached/);
  assert.match(only(planDefend(both.state, both.quotes, S({ windDown: true }), HOT), "cover")[0].reason, /winding down/);
});

const blockedCases: { name: string; held: Held; o?: StateOpts; note: RegExp }[] = [
  { name: "inside the venue's cutoff (30 min to expiry)", held: { expiresIn: 30 * 60, quote: { over: { delta: 0.9 } } }, note: /Derive's delta 0\.90 reached 0\.65, but the venue's cutoff has passed \(it settles at expiry\)$/ },
  { name: "the venue has paused closes", held: { quote: { over: { delta: 0.9 } } }, o: { limits: { closePaused: true } }, note: /but the venue's cutoff has passed/ },
  { name: "no fresh mark", held: { markedAt: NOW - 121, quote: { over: { delta: 0.9 } } }, note: /but the venue has no fresh mark to buy it back against$/ },
  {
    name: "Derive's ask (62%) with its fee is over the venue's 60% mark plus 5%",
    held: { quote: { over: { delta: 0.9 } } },
    note: /but buying back costs \$[\d,.]+ on Derive with its fee, more than the vault may pay \(\$[\d,.]+: its band \$[\d,.]+, the collateral \$14,175\); it settles or is liquidated for at most its collateral$/,
  },
];
for (const c of blockedCases) {
  test(`planDefend: a trigger that cannot be acted on leaves a note and no cover: ${c.name}`, () => {
    const { state, quotes } = scene([c.held], c.o);
    const plan = planDefend(state, quotes, S(), makeMarket());
    assert.deepEqual(only(plan, "cover"), []);
    assert.ok(
      plan.notes.some((n) => c.note.test(n)),
      plan.notes.join("\n"),
    );
  });
}

const maxUsdcCases: { name: string; held: Held; o?: StateOpts; expected: (series: SeriesView, spot: bigint) => bigint }[] = [
  { name: "the band binds", held: { quote: null }, expected: (s, spot) => bandHand(s, spot, qty(10)) },
  { name: "the collateral behind the calls binds", held: { quote: null, collateral: usdc(100) }, expected: () => usdc(100) },
  { name: "the venue's per-order cap binds", held: { quote: null }, o: { limits: { maxIntentUsdc: usdc(50) } }, expected: () => usdc(50) },
  { name: "a 20% band (the program's most)", held: { quote: null }, o: { params: { optionBandBps: 2_000n } }, expected: (s, spot) => bandHand(s, spot, qty(10), 2_000n) },
];
for (const c of maxUsdcCases) {
  test(`planDefend maxUsdc = min(band, collateral behind, maxIntentUsdc): ${c.name}`, () => {
    const { state, quotes, series, spot } = scene([c.held], c.o);
    const [cover] = only(planDefend(state, quotes, S({ windDown: true }), makeMarket()), "cover");
    assert.equal(cover.maxUsdc, c.expected(series[0], spot));
  });
}

test("planDefend: an expired leg waits for settlement; a leg all being bought back waits; a stale spot stops everything", () => {
  const expired = scene([{ expiresIn: -60, quote: null }]);
  assert.match(planDefend(expired.state, expired.quotes, S({ windDown: true }), makeMarket()).notes.join(), /expired: it waits for the operator's settlement/);
  const closing = scene([{ closing: 10, quote: null }]);
  assert.match(planDefend(closing.state, closing.quotes, S({ windDown: true }), makeMarket()).notes.join(), /a buy-back of all 10 calls is pending/);
  const stale = scene([{ quote: null }], { spotLive: false });
  assert.deepEqual(planDefend(stale.state, stale.quotes, S({ windDown: true }), makeMarket()), { actions: [], notes: ["the venue's spot is stale: no buy-back or top-up until it is fresh"] });
});

test("planDefend: without a volatility forecast it says so, and still buys back on delta", () => {
  const { state, quotes } = scene([{ quote: { ...FITS, over: { delta: 0.8 } } }]);
  const plan = planDefend(state, quotes, S(), makeMarket({ vol: "no candles" }));
  assert.equal(plan.notes[0], "no volatility forecast (no candles): buy-backs on delta and the venue's mark only");
  assert.equal(only(plan, "cover").length, 1);
});

test("planDefend top-up: collateral under maintenance + 5% of spot is brought back to the venue's initial level", () => {
  const { state, quotes, series, spot } = scene([{ collateral: usdc(7_000), quote: null }]);
  const fair = fairHand(series[0], spot);
  assert.ok(usdc(7_000) < ((fair + bps(spot, 2_000n)) * qty(10)) / qty(1), "precondition: under the line");
  const [add] = only(planDefend(state, quotes, S(), makeMarket()), "addCollateral");
  assert.equal(add.amount, ((fair + bps(spot, 2_500n)) * qty(10)) / qty(1) - usdc(7_000));
});

test("planDefend top-up: collateral exactly at the line is left", () => {
  const s = makeSeries();
  const line = ((fairHand(s, SPOT) + bps(SPOT, 2_000n)) * qty(10)) / qty(1);
  const state = makeState({ series: [s], legs: [makeLeg(s, { collateral: line })] });
  assert.deepEqual(planDefend(state, new Map(), S(), makeMarket()).actions, []);
});

test("planDefend top-up: limited to idle; none when idle is empty", () => {
  const short = scene([{ collateral: usdc(7_000), quote: null }], { idle: usdc(500) });
  assert.equal(only(planDefend(short.state, short.quotes, S(), makeMarket()), "addCollateral")[0].amount, usdc(500));
  const none = scene([{ collateral: usdc(7_000), quote: null }], { idle: 0n });
  assert.match(planDefend(none.state, none.quotes, S(), makeMarket()).notes.join(), /its collateral \$7,000 is under \$[\d,.]+ and no idle USDC is free to add/);
});

test("planDefend top-up: none for a call in the money by more than everything behind it; a pending buy-back's reserve counts", () => {
  const deep = scene([{ strike: 3_000, collateral: usdc(4_000), quote: null }]);
  const plan = planDefend(deep.state, deep.quotes, S(), makeMarket());
  assert.deepEqual(plan.actions, []);
  assert.match(plan.notes.join(), /in the money by \$5,000, past everything behind it: no top-up \(the venue would take all of it\)/);
  const reserved = scene([{ strike: 3_000, collateral: usdc(4_000), quote: null }]);
  reserved.state.position.intents.push(makeIntent(reserved.series[0], { kind: "closeShort", amount: qty(1), reserved: usdc(1_500), expiresAt: NOW + 50 }));
  assert.equal(only(planDefend(reserved.state, reserved.quotes, S(), makeMarket()), "addCollateral").length, 1, "$5,500 behind $5,000 owed");
});

/* =============================================================================================================== */
/* strategy.ts: planPerp                                                                                           */
/* =============================================================================================================== */

/** Ten calls at delta 0.25: the target is 2.5 ETH, 2,500 lots of 0.001 ETH, each $3.50 at $3,500. */
const hedged = (perp: StateOpts["perp"], o: StateOpts = {}, held: Held = {}) => scene([{ quote: { over: { delta: 0.25 } }, ...held }], { perp, ...o });
const LOT = 3.5;

const perpCases: { name: string; build: () => ReturnType<typeof hedged>; s?: Partial<Strategy>; actions: { kind: string; buy?: boolean; lots?: bigint; intoPhoenix?: boolean; amount?: bigint }[]; note?: RegExp }[] = [
  {
    name: "flat: margin in first (70% of 2,500 × $3.50 = $6,125), then buy 2,500 lots",
    build: () => hedged({}),
    actions: [
      { kind: "moveMargin", intoPhoenix: true, amount: usdc(6_125) },
      { kind: "hedge", buy: true, lots: 2_500n },
    ],
  },
  { name: "the margin is already there: just the buy", build: () => hedged({ effective: usdc(7_000) }), actions: [{ kind: "hedge", buy: true, lots: 2_500n }] },
  {
    name: "a $5 top-up that completes the margin is sent though under minMarginMoveUsd",
    build: () => hedged({ effective: usdc(6_120) }),
    actions: [
      { kind: "moveMargin", intoPhoenix: true, amount: usdc(5) },
      { kind: "hedge", buy: true, lots: 2_500n },
    ],
  },
  { name: "within the 20% band (2,100 of 2,500): held", build: () => hedged({ positionLots: 2_100n, effective: usdc(6_000) }), actions: [] },
  { name: "over the target by 1,500 (band 800): sell down to it", build: () => hedged({ positionLots: 4_000n, effective: usdc(10_000) }), actions: [{ kind: "hedge", buy: false, lots: 1_500n }] },
  { name: "over the target by 300 (band 560): held", build: () => hedged({ positionLots: 2_800n, effective: usdc(7_000) }), actions: [] },
  {
    name: "no calls left: the whole long is sold, even under the band",
    build: () => scene([], { perp: { positionLots: 5n, effective: usdc(100) } }) as ReturnType<typeof hedged>,
    actions: [{ kind: "hedge", buy: false, lots: 5n }],
  },
  {
    name: "the vault paused: no buy, a note",
    build: () => hedged({}, { paused: true }),
    actions: [],
    note: /the vault is paused: the long only shrinks$/,
  },
  { name: "the vault paused: a sale still goes", build: () => hedged({ positionLots: 4_000n, effective: usdc(10_000) }, { paused: true }), actions: [{ kind: "hedge", buy: false, lots: 1_500n }] },
  {
    name: "Derive's delta over 1 is cut to 1: the long never passes the 10 calls written",
    build: () => hedged({ effective: usdc(30_000) }, {}, { quote: { over: { delta: 1.3 } } }),
    actions: [{ kind: "hedge", buy: true, lots: 10_000n }],
  },
  { name: "no quote: fallbackDelta 0.33 → 3,300 lots", build: () => hedged({ effective: usdc(30_000) }, {}, { quote: null }), actions: [{ kind: "hedge", buy: true, lots: 3_300n }] },
  { name: "hedgeRatio 0.5: 1,250 lots", build: () => hedged({ effective: usdc(30_000) }), s: { hedgeRatio: 0.5 }, actions: [{ kind: "hedge", buy: true, lots: 1_250n }] },
  { name: "4 of 10 calls being bought back: target 1,500 (high 2,500); 2,000 held is between: held", build: () => hedged({ positionLots: 2_000n, effective: usdc(6_000) }, {}, { closing: 4 }), actions: [] },
  { name: "4 of 10 being bought back, 1,000 held: buy 500 up to 1,500", build: () => hedged({ positionLots: 1_000n, effective: usdc(6_000) }, {}, { closing: 4 }), actions: [{ kind: "hedge", buy: true, lots: 500n }] },
  {
    name: "the day's bucket: $45,000 of $50,000 used this second leaves $5,000, 1,428 lots",
    build: () => hedged({}, { rebalanceWindowStart: NOW, rebalanceWindowUsd: usdc(45_000) }),
    actions: [
      { kind: "moveMargin", intoPhoenix: true, amount: usdc(3_499) },
      { kind: "hedge", buy: true, lots: 1_428n },
    ],
    note: /^the day's rebalance budget leaves room for 1428 of 2500 lots$/,
  },
  {
    name: "the bucket refills: half a day later $25,000 of the $45,000 is back",
    build: () => hedged({ effective: usdc(7_000) }, { rebalanceWindowStart: NOW - DAY / 2, rebalanceWindowUsd: usdc(45_000) }),
    actions: [{ kind: "hedge", buy: true, lots: 2_500n }],
  },
  { name: "the bucket used up: nothing bought", build: () => hedged({}, { rebalanceWindowStart: NOW, rebalanceWindowUsd: usdc(50_000) }), actions: [], note: /leaves room for 0 of 2500 lots$/ },
  {
    name: "on target with margin over 150%: release down to 70% ($20,000 − $6,125)",
    build: () => hedged({ positionLots: 2_500n, effective: usdc(20_000), withdrawable: usdc(18_000) }),
    actions: [{ kind: "moveMargin", intoPhoenix: false, amount: usdc(13_875) }],
  },
  {
    name: "the release is held to Phoenix's withdrawable, in whole dollars",
    build: () => hedged({ positionLots: 2_500n, effective: usdc(20_000), withdrawable: usdc(5_000.5) }),
    actions: [{ kind: "moveMargin", intoPhoenix: false, amount: usdc(5_000) }],
  },
  { name: "on target at 140%: nothing released", build: () => hedged({ positionLots: 2_500n, effective: usdc(12_250), withdrawable: usdc(12_000) }), actions: [] },
  {
    name: "flat with no calls: all of Phoenix's withdrawable comes home, to the micro-dollar",
    build: () => scene([], { perp: { withdrawable: 1_234_567_891n, effective: 1_234_567_891n } }) as ReturnType<typeof hedged>,
    actions: [{ kind: "moveMargin", intoPhoenix: false, amount: 1_234_567_891n }],
  },
];
for (const c of perpCases) {
  test(`planPerp: ${c.name}`, () => {
    const { state, quotes } = c.build();
    const plan = planPerp(state, quotes, S(c.s));
    assert.deepEqual(
      plan.actions.map((a) => ({
        kind: a.kind,
        ...("buy" in a ? { buy: a.buy, lots: a.lots } : {}),
        ...("intoPhoenix" in a ? { intoPhoenix: a.intoPhoenix, amount: a.amount } : {}),
      })),
      c.actions,
      plan.notes.join("\n"),
    );
    if (c.note) assert.ok(plan.notes.some((n) => c.note!.test(n)), plan.notes.join("\n"));
  });
}

test("planPerp: an unreadable perp is a note", () => {
  assert.deepEqual(planPerp(makeState({ perp: null, perpError: "down" }), new Map(), S()), { actions: [], notes: ["the perp is unreadable: down"] });
});

test("planPerp: free idle short of 70% of the long: bought as far as the margin backs, never under the vault's margin_bps, with a note", () => {
  // $5,000 idle: exit ≈ $18,680, free ≈ $3,132, under the $6,125 that 70% of 2,500 lots needs.
  const { state, quotes } = hedged({}, { idle: usdc(5_000) });
  const free = counted(state).free;
  const plan = planPerp(state, quotes, S());
  const moved = only(plan, "moveMargin").reduce((t, a) => t + (a.intoPhoenix ? a.amount : 0n), 0n);
  const bought = only(plan, "hedge").reduce((t, a) => t + (a.buy ? a.lots : 0n), 0n);
  assert.ok(moved <= free, `moved ${moved} of ${free} free`);
  assert.ok(bought > 0n && bought <= 2_500n);
  // What the margin backs at the vault's 50%, and at least what it backs at the 70% target.
  assert.ok(dollars(moved) * 10_000 >= Number(bought) * LOT * 5_000, `${bought} lots on $${dollars(moved)} is under 50%`);
  assert.ok(Number(bought) >= Math.floor(dollars(moved) / 0.7 / LOT), "at least what 70% backs");
  assert.ok(plan.notes.some((n) => /idle/.test(n)), plan.notes.join("\n"));
});

test("planPerp: a long whose margin fell under the floor-target midpoint is topped up toward the target from free idle", () => {
  // 2,500 lots ($8,750) on $5,250 (60%): under (55% + 70%) / 2.
  const { state, quotes } = hedged({ positionLots: 2_500n, effective: usdc(5_250), withdrawable: 0n });
  const plan = planPerp(state, quotes, S());
  const [move] = only(plan, "moveMargin");
  assert.equal(move?.intoPhoenix, true, plan.notes.join("\n"));
  assert.ok(move.amount <= counted(state).free);
  assert.ok(dollars(move.amount) + 5_250 <= 8_750 * 0.7 + 1, "no further than the 70% target");
});

test("planPerp: $5 of free idle is not worth a move that leaves the margin short, so nothing is bought", () => {
  const { state, quotes } = hedged({}, { idle: usdc(5), params: { minIdleBps: 0n } });
  const plan = planPerp(state, quotes, S());
  assert.deepEqual(plan.actions, []);
  assert.ok(plan.notes.some((n) => /^free idle \$5 backs the long up to 0 lots/.test(n)), plan.notes.join("\n"));
});

test("planPerp: a bucket overdrawn by sales leaves room for 0 lots, not a negative count", () => {
  const { state, quotes } = hedged({}, { rebalanceWindowStart: NOW, rebalanceWindowUsd: usdc(60_000) });
  const plan = planPerp(state, quotes, S());
  assert.deepEqual(plan.actions, []);
  assert.ok(plan.notes.some((n) => /leaves room for 0 of 2500 lots$/.test(n)), plan.notes.join("\n"));
});

test(
  "planPerp: an expired call awaiting settlement, out of the money and with no Derive quote, is not hedged at fallbackDelta",
  () => {
    // ETH $3,500, a $4,300 call that expired 10 minutes ago: worth nothing, delta 0.
    const { state, quotes } = scene([{ strike: 4_300, expiresIn: -600, quote: null, mark: 0n }], { perp: { effective: usdc(30_000) } });
    assert.deepEqual(planPerp(state, quotes, S()).actions, []);
  },
);

/* =============================================================================================================== */
/* strategy.ts: candidates and planWrite                                                                          */
/* =============================================================================================================== */

/** A quote for filtering: Derive's bid $30 and ask $32 (6% wide), delta 0.25, at 60%. */
const FILTER: QuoteOpts = { over: { delta: 0.25, bid: 30, ask: 32 } };
const filterCases: { name: string; series: SeriesOpts; quote?: QuoteOpts | null; s?: Partial<Strategy>; market?: MarketContext; extra?: (s: SeriesView) => StateOpts; included: boolean; note?: RegExp }[] = [
  { name: "strike 2.9% out of the money", series: { strike: 3_600 }, included: false },
  { name: "strike $3,674, a dollar under 5%", series: { strike: 3_674 }, included: false },
  { name: "strike exactly 5% out ($3,675)", series: { strike: 3_675 }, included: true },
  { name: "strike exactly 25% out ($4,375)", series: { strike: 4_375 }, included: true },
  { name: "strike a dollar over 25%", series: { strike: 4_376 }, included: false },
  { name: "expiry exactly 8 days out", series: { expiresIn: 691_200 }, included: true },
  { name: "expiry 8 days and a second out", series: { expiresIn: 691_201 }, included: false },
  { name: "13 h to expiry: the 1 h cutoff plus minHoursToCutoff 12 h", series: { expiresIn: 13 * HOUR }, included: false },
  { name: "13 h and a second to expiry", series: { expiresIn: 13 * HOUR + 1 }, included: true },
  { name: "minHoursToCutoff 0: 1 h and a second is enough", series: { expiresIn: HOUR + 1 }, s: { minHoursToCutoff: 0 }, included: true },
  { name: "minHoursToCutoff 0: not inside the cutoff", series: { expiresIn: HOUR }, s: { minHoursToCutoff: 0 }, included: false },
  { name: "delta 0.0999: under the band", series: {}, quote: { over: { delta: 0.0999, bid: 30, ask: 32 } }, included: false },
  { name: "delta 0.10: in the band", series: {}, quote: { over: { delta: 0.1, bid: 30, ask: 32 } }, included: true },
  { name: "delta 0.40: in the band", series: {}, quote: { over: { delta: 0.4, bid: 30, ask: 32 } }, included: true },
  { name: "delta 0.4001: over the band", series: {}, quote: { over: { delta: 0.4001, bid: 30, ask: 32 } }, included: false },
  { name: "IV 29.9%: under minIv", series: {}, quote: { iv: 0.299, over: { delta: 0.25, bid: 30, ask: 32 } }, included: false, note: /: IV 29\.9% is under 30%$/ },
  { name: "a book 33% wide", series: {}, quote: { over: { delta: 0.25, bid: 30, ask: 42 } }, included: false, note: /: Derive's book is 33% wide$/ },
  { name: "a book 28.6% wide", series: {}, quote: { over: { delta: 0.25, bid: 30, ask: 40 } }, included: true },
  { name: "an empty book", series: {}, quote: { over: { delta: 0.25, bid: 0, ask: 32 } }, included: false, note: /: Derive's book is empty$/ },
  { name: "no Derive quote", series: {}, quote: null, included: false, note: /: no Derive quote$/ },
  { name: "a series not trading", series: { trading: false }, included: false },
  { name: "a settled series", series: { settled: true }, included: false },
  { name: "a put", series: { isCall: false }, included: false },
  { name: "the series' open interest cap reached", series: { shortAmount: qty(1_000) }, included: false },
  { name: "another underlying", series: { underlying: 1 }, included: false },
  { name: "no volatility forecast", series: {}, market: makeMarket({ vol: "no candles" }), included: false },
  {
    name: "two other series held (MAX_GAMMA_SERIES 2): a third is refused",
    series: {},
    extra: () => {
      const [a, b] = [makeSeries({ strike: 3_800 }), makeSeries({ strike: 3_900 })];
      return { series: [a, b], legs: [makeLeg(a), makeLeg(b)] };
    },
    included: false,
  },
  {
    name: "two series held, one of them this one: it is still a candidate",
    series: {},
    extra: (s) => {
      const a = makeSeries({ strike: 3_800 });
      return { series: [a], legs: [makeLeg(a), makeLeg(s)] };
    },
    included: true,
  },
  {
    name: "a series held only through a resting order counts toward the cap",
    series: {},
    extra: () => {
      const [a, b] = [makeSeries({ strike: 3_800 }), makeSeries({ strike: 3_900 })];
      return { series: [a, b], legs: [makeLeg(a)], intents: [makeIntent(b, { kind: "closeShort" })] };
    },
    included: false,
  },
];
for (const c of filterCases) {
  test(`candidates: ${c.name} → ${c.included ? "weighed" : "not weighed"}`, () => {
    const series = makeSeries(c.series);
    const extra = c.extra?.(series) ?? {};
    const state = makeState({ ...extra, series: [series, ...(extra.series ?? [])] });
    const quotes = quotesOf([series, c.quote === null ? undefined : makeQuote(series, c.quote ?? FILTER)]);
    const notes: string[] = [];
    const list = candidates(state, quotes, S(c.s), c.market ?? makeMarket(), 10, notes);
    assert.equal(
      list.some((x) => x.series.address.equals(series.address)),
      c.included,
      notes.join("\n"),
    );
    if (c.note) assert.ok(notes.some((n) => c.note!.test(n)), notes.join("\n"));
  });
}

test("the series cap is the program's: MAX_GAMMA_SERIES is 2, MAX_INTENTS 4", () => {
  assert.equal(MAX_GAMMA_SERIES, 2);
  assert.equal(MAX_INTENTS, 4);
});

/** The base write: ETH $3,500, $100,000 idle, a $3,700 call a week out bid at 58% against the 47.25% forecast. */
function writeScene(o: { strike?: number; expiresIn?: number; quote?: QuoteOpts; state?: StateOpts } = {}) {
  const series = makeSeries({ strike: o.strike ?? 3_700, expiresIn: o.expiresIn ?? 7 * DAY });
  const state = makeState({ ...o.state, series: [series, ...(o.state?.series ?? [])] });
  const quote = makeQuote(series, o.quote ?? {});
  return { series, quote, state, quotes: quotesOf([series, quote]) };
}

/**
 * Per contract, in dollars (docs/strategy.md §5): the collateral, the larger of 40% of spot and fair + 25% of spot,
 * plus 0.5%; and the hedge's margin, the larger of its delta at 70% and closeDelta (0.65) at the 55% floor.
 */
function perCallHand(series: SeriesView, quote: OptionQuote, spot = SPOT, closeDelta = 0.65) {
  const collateral = bmax(bps(spot, 4_000n), fairHand(series, spot) + bps(spot, 2_500n)) + bps(spot, 50n);
  const now = (bps(spot, 7_000n) * BigInt(Math.round(Math.max(0, quote.delta) * 1e6))) / 1_000_000n;
  const atClose = (bps(spot, 5_500n) * BigInt(Math.round(closeDelta * 1e6))) / 1_000_000n;
  const margin = bmax(now, atClose);
  return { collateral, margin, perCall: dollars(collateral + margin) };
}
const shareOf = (bidIv: number) => Math.min(1, Math.max(0.25, (bidIv - SIGMA - 0.05) / 0.1));
/** min_usdc: Derive's bid for `amount` less its fee, in USDC down, less the spread, less 3%. */
function minUsdcHand(bid: number, amount: number): bigint {
  const fee = 0.5 + Math.min(0.0003 * 3_500 * amount, 0.125 * bid * amount);
  const proceeds = BigInt(Math.floor((bid * amount - fee) * 1e6)) - spreadHand(qty(amount));
  return (bmax(0n, proceeds) * 9_700n) / 10_000n;
}

test("planWrite: the base write, every number by hand", () => {
  const { state, quotes, quote, series } = writeScene();
  const plan = planWrite(state, quotes, S(), makeMarket());
  const [w] = only(plan, "write");
  assert.ok(w, plan.notes.join("\n"));
  const { collateral, perCall } = perCallHand(series, quote);
  // Deployable: $100,000 less the 10% idle reserve; 90% of it at the bid's share of full size.
  const book = (90_000 * 0.9 * shareOf(quote.bidIv)) / perCall;
  const caps = [book, 90_000 / perCall, 100_000 / dollars(collateral), 5_000 / stressHand(quote.gamma, 3_500, SIGMA), 70, 1_000];
  const amount = stepDown(Math.min(...caps));
  sameSize(w.amount, amount);
  assert.equal(w.collateral, ceilDiv(collateral * w.amount, 1_000_000n), "the collateral, rounded up");
  near(Number(w.minUsdc), Number(minUsdcHand(quote.bid, dollars(w.amount))), 2, "min_usdc");
  assert.ok(w.minUsdc >= (bps(SPOT, 25n) * w.amount) / 1_000_000n, "over the premium floor");
  assert.match(w.reason, /the best of 1 that pay; write [\d.]+ \(\d+% size\)/);
});

const gateCases: { name: string; state?: StateOpts; s?: Partial<Strategy>; market?: MarketContext; extra?: (s: SeriesView) => StateOpts; notes: RegExp[] }[] = [
  { name: "the vault program paused", state: { paused: true }, notes: [/^the vault program is paused: no writes$/] },
  { name: "the venue paused opens", state: { limits: { openPaused: true } }, notes: [/^the venue has paused opens$/] },
  { name: "pauseWrites", s: { pauseWrites: true }, notes: [/^writes are paused \(the strategy's pauseWrites\)$/] },
  { name: "windDown", s: { windDown: true }, notes: [/^winding down \(the strategy's windDown\): no writes$/] },
  { name: "a stale spot", state: { spotLive: false }, notes: [/^the venue's spot is stale: no writes$/] },
  { name: "no spot at all", state: { spot: null }, notes: [/^the venue's spot is stale: no writes$/] },
  { name: "Phoenix unreadable", state: { perp: null, perpError: "down" }, notes: [/^no writes: Phoenix's views are unreadable \(down\)$/] },
  { name: "a write resting", extra: (s) => ({ intents: [makeIntent(s)] }), notes: [/^a write is resting on the venue: one at a time$/] },
  { name: "the order slots full (4 buy-backs)", extra: (s) => ({ intents: [1, 2, 3, 4].map(() => makeIntent(s, { kind: "closeShort" })) }), notes: [/^the venue position's order slots are full$/] },
  { name: "max_calls written", extra: (s) => ({ legs: [makeLeg(s, { amount: qty(70) })] }), notes: [/^70 calls written: the vault's cap of 70$/] },
  { name: "no volatility forecast", market: makeMarket({ vol: "no candles" }), notes: [/^no writes without a volatility forecast: no candles$/] },
  { name: "stress", market: makeMarket({ vol: makeVol({ rv: 0.5, rv1d: 0.8 }) }), notes: [/^no writes: stress: realized 80\.0%/] },
  { name: "a jump", market: makeMarket({ vol: makeVol({ jumpSigmas: 4.5 }) }), notes: [/^no writes: a jump: a 4\.5σ/] },
  { name: "stale candles", market: makeMarket({ vol: makeVol({ at: NOW - 7_260 }) }), notes: [/^no writes: the index candles are 121 minutes old$/] },
  {
    name: "backwardation: the near expiry's ATM IV 95% over the next's 70%",
    market: makeMarket({ atm: [[NOW + DAY, 0.95], [NOW + 7 * DAY, 0.7]] }),
    notes: [/^no writes: the \d{4}-\d\d-\d\d expiry's ATM IV 95\.0% is over the \d{4}-\d\d-\d\d expiry's 70\.0% by more than 15%: the market prices a near event$/],
  },
];
for (const c of gateCases) {
  test(`planWrite gate: ${c.name}`, () => {
    const series = makeSeries();
    const extra = c.extra?.(series) ?? {};
    const state = makeState({ ...c.state, ...extra, series: [series] });
    const plan = planWrite(state, quotesOf([series, makeQuote(series)]), S(c.s), c.market ?? makeMarket());
    assert.deepEqual(plan.actions, []);
    assert.equal(plan.notes.length, c.notes.length, plan.notes.join("\n"));
    c.notes.forEach((re, i) => assert.match(plan.notes[i], re));
  });
}

test("planWrite gate: ignoreGates writes through a stress regime and says so", () => {
  const { state, quotes } = writeScene();
  const plan = planWrite(state, quotes, S({ ignoreGates: true }), makeMarket({ vol: makeVol({ rv: 0.45, rv1d: 0.9 }) }));
  assert.equal(only(plan, "write").length, 1);
  assert.match(plan.notes[0], /^ignored \(ignoreGates\): stress/);
});

test("planWrite: a call that fails its edge is not written; under ignoreGates it is, at 25% size, with the failure noted", () => {
  const { state, quotes, quote, series } = writeScene({ quote: { over: { bidIv: 0.5 } } });
  const plain = planWrite(state, quotes, S(), makeMarket());
  assert.deepEqual(plain.actions, []);
  assert.match(plain.notes.join("\n"), /nothing pays: 1 calls weighed; the best, .* fails: bid IV 50\.0% is not 5\.0% over the forecast 47\.3%/);
  const forced = planWrite(state, quotes, S({ ignoreGates: true }), makeMarket());
  const [w] = only(forced, "write");
  sameSize(w.amount, stepDown((90_000 * 0.9 * 0.25) / perCallHand(series, quote).perCall));
  assert.match(forced.notes.join("\n"), /ignored \(ignoreGates\): .* fails: bid IV 50\.0%/);
  assert.match(w.reason, /the best return on capital, its gates ignored/);
});

const shareCases: [string, number, number][] = [
  ["5.1 points over the forecast: 25% of full size (the floor)", 0.051, 0.25],
  ["10 points: 50%", 0.1, 0.5],
  ["15 points: full size", 0.15, 1],
  ["30 points: still full size", 0.3, 1],
];
for (const [name, edge, share] of shareCases) {
  test(`planWrite size: ${name}`, () => {
    const { state, quotes, quote, series } = writeScene({ quote: { over: { bidIv: SIGMA + edge } } });
    const [w] = only(planWrite(state, quotes, S(), makeMarket()), "write");
    sameSize(w.amount, stepDown((90_000 * 0.9 * share) / perCallHand(series, quote).perCall));
    assert.match(w.reason, new RegExp(`\\(${share * 100}% size\\)`));
  });
}

test("planWrite: the shorter call with the smaller edge wins on return on capital per day", () => {
  const week = makeSeries({ strike: 3_700, expiresIn: 7 * DAY });
  const three = makeSeries({ strike: 3_675, expiresIn: 3 * DAY });
  const qw = makeQuote(week);
  const q3 = makeQuote(three);
  const state = makeState({ series: [week, three] });
  // Each by hand: the bid less Derive's fee (the order's rough size is ≈ 36.5 calls) and the spread, less fair at
  // the forecast and the hedge's trading; on collateral and margin; per day.
  const guess = (90_000 * 0.9) / (1_400 + 2_450 / 3);
  const roc = (q: OptionQuote, series: SeriesView, days: number) => {
    const net = q.bid - (0.5 + Math.min(0.0003 * 3_500 * guess, 0.125 * q.bid * guess)) / guess - 0.2;
    const hedge = (2 * q.delta + q.gamma * 3_500 * SIGMA * Math.sqrt(days / 365) * SQRT_2_PI) * 3_500 * 0.0006;
    const edge = net - refCall(3_500, q.strike, SIGMA, days / 365).value - hedge;
    return { edge, roc: edge / perCallHand(series, q).perCall / days };
  };
  const [a, b] = [roc(qw, week, 7), roc(q3, three, 3)];
  assert.ok(a.edge > b.edge && b.roc > a.roc, `precondition: week edge ${a.edge} ROC ${a.roc}, 3-day edge ${b.edge} ROC ${b.roc}`);
  const [w] = only(planWrite(state, quotesOf([week, qw], [three, q3]), S(), makeMarket()), "write");
  assert.ok(w.series.equals(three.address), w.reason);
  assert.match(w.reason, /the best of 2 that pay/);
});

test("planWrite: a call whose premium after the haircut is under the vault's floor gives way to the next best", () => {
  // Under the floor: a day and a half out, bid $9.60: about $8.34 net, $8.09 after 3%, under 25 bps of $3,500 ($8.75).
  const cheap = makeSeries({ strike: 3_675, expiresIn: 1.5 * DAY });
  const week = makeSeries({ strike: 3_700, expiresIn: 7 * DAY });
  const qc = makeQuote(cheap, { over: { delta: 0.15, bid: 9.6, ask: 10.4, bidIv: 0.58 } });
  const qw = makeQuote(week);
  const state = makeState({ series: [cheap, week] });
  const quotes = quotesOf([cheap, qc], [week, qw]);
  const list = candidates(state, quotes, S(), makeMarket(), 36.5);
  assert.ok(list[0].series.address.equals(cheap.address) && list[0].eval.failures.length === 0, "precondition: the cheap call has the best ROC and passes the gates");
  assert.ok(list[0].eval.netPremium * 0.97 < 8.75, "precondition: under the floor");
  const [w] = only(planWrite(state, quotes, S(), makeMarket()), "write");
  assert.ok(w.series.equals(week.address));
});

test(
  "planWrite: when only the premium floor stops the best call, the note says so",
  () => {
    const cheap = makeSeries({ strike: 3_675, expiresIn: 1.5 * DAY });
    const state = makeState({ series: [cheap] });
    const plan = planWrite(state, quotesOf([cheap, makeQuote(cheap, { over: { delta: 0.15, bid: 9.6, ask: 10.4, bidIv: 0.58 } })]), S(), makeMarket());
    assert.deepEqual(plan.actions, []);
    assert.match(plan.notes.join("\n"), /floor/);
  },
);

const capCases: { name: string; state?: StateOpts; series?: SeriesOpts; s?: Partial<Strategy>; expected: (perCall: number, collateral: number, stress: number) => number }[] = [
  { name: "the gamma budget (0.5% of $100,000 = $500 on a 3σ day)", s: { maxGammaLossBps: 50 }, expected: (_p, _c, stress) => 500 / stress },
  { name: "free idle: $20,000 idle against $100,000 of value leaves $10,000", state: { idle: usdc(20_000), perp: { equity: usdc(80_000) } }, expected: (perCall) => 10_000 / perCall },
  { name: "the venue's per-order cap ($5,000 of collateral)", state: { limits: { maxIntentUsdc: usdc(5_000) } }, expected: (_p, collateral) => 5_000 / collateral },
  { name: "the series' open interest room (5 cap, 2 out)", series: { maxOpenAmount: qty(5), shortAmount: qty(2) }, expected: () => 3 },
  { name: "max_calls (2)", state: { params: { maxCalls: qty(2) } }, expected: () => 2 },
];
for (const c of capCases) {
  test(`planWrite size held to ${c.name}`, () => {
    const series = makeSeries({ strike: 3_700, ...c.series });
    const state = makeState({ ...c.state, series: [series] });
    const quote = makeQuote(series);
    const [w] = only(planWrite(state, quotesOf([series, quote]), S(c.s), makeMarket()), "write");
    const { perCall, collateral } = perCallHand(series, quote);
    const expected = c.expected(perCall, dollars(collateral), stressHand(quote.gamma, 3_500, SIGMA));
    const book = (90_000 * 0.9 * shareOf(quote.bidIv)) / perCall;
    assert.ok(expected < book, "precondition: the cap binds before the book");
    sameSize(w.amount, stepDown(expected));
  });
}

test("planWrite: the gamma budget counts the legs already written", () => {
  const series = makeSeries();
  const quote = makeQuote(series);
  const leg = makeLeg(series, { amount: qty(5) });
  const state = makeState({ series: [series], legs: [leg], idle: usdc(100_000) - leg.collateral });
  const [w] = only(planWrite(state, quotesOf([series, quote]), S({ maxGammaLossBps: 50 }), makeMarket()), "write");
  const stress = stressHand(quote.gamma, 3_500, SIGMA);
  const budget = (dollars(exitHand(state.idle, 0n, [[series, leg]], SPOT)) * 50) / 10_000;
  sameSize(w.amount, stepDown((budget - 5 * stress) / stress));
});

test("planWrite: a gamma budget with room for under 0.1 calls writes nothing and says which limit", () => {
  const { state, quotes } = writeScene();
  const plan = planWrite(state, quotes, S({ maxGammaLossBps: 0.3 }), makeMarket());
  assert.deepEqual(plan.actions, []);
  assert.match(plan.notes.join("\n"), /: the gamma budget \(\$0 of \$3 used on a 3σ day\) leaves room for 0\.07 calls, under the 0\.1 minimum$/);
});

test(
  "planWrite: room under max_calls for under 0.1 calls names max_calls, not free idle",
  () => {
    const series = makeSeries();
    const leg = makeLeg(series, { amount: qty(10) });
    const state = makeState({ series: [series], legs: [leg], idle: usdc(100_000) - leg.collateral, params: { maxCalls: qty(10.05) } });
    const plan = planWrite(state, quotesOf([series, makeQuote(series)]), S(), makeMarket());
    assert.deepEqual(plan.actions, []);
    assert.match(plan.notes.join("\n"), /max_calls|cap of/);
  },
);

const bandCases: [string, number, boolean][] = [
  ["95% of the book written: within 10%, no sliver", 0.95, false],
  ["80% of the book written: more than 10% under, the gap is written", 0.8, true],
];
for (const [name, share, writes] of bandCases) {
  test(`planWrite writeBandBps: ${name}`, () => {
    const series = makeSeries();
    const quote = makeQuote(series);
    const empty = stepDown((90_000 * 0.9 * shareOf(quote.bidIv)) / perCallHand(series, quote).perCall);
    const written = stepDown(empty * share);
    const leg = makeLeg(series, { amount: qty(written) });
    const idle = usdc(100_000) - leg.collateral;
    const state = makeState({ series: [series], legs: [leg], idle });
    const exit = dollars(exitHand(idle, 0n, [[series, leg]], SPOT));
    const deployable = exit - Math.ceil(exit * 0.1 * 1e6) / 1e6;
    const book = (deployable * 0.9 * shareOf(quote.bidIv)) / perCallHand(series, quote).perCall;
    const gap = book - written;
    assert.equal(gap >= 0.1 * book, writes, `precondition: book ${book}, gap ${gap}`);
    const plan = planWrite(state, quotesOf([series, quote]), S(), makeMarket());
    if (writes) sameSize(only(plan, "write")[0].amount, stepDown(gap));
    else {
      assert.deepEqual(plan.actions, []);
      assert.match(plan.notes.join("\n"), new RegExp(`^${written} calls written of the [\\d.]+ the vault's value supports at \\d+% size: within 10%$`, "m"));
    }
  });
}

test("planWrite: at the actual size Derive's per-trade fee can take the premium under the floor: a note, no write", () => {
  // $2,000 of idle: the order guessed at ≈ 0.73 calls clears the floor; at 25% size it is 0.22 calls, and the $0.50
  // base fee takes it under 25 bps of spot a call.
  const series = makeSeries({ strike: 3_900 });
  const quote = makeQuote(series, { over: { delta: 0.15, bid: 12, ask: 13, bidIv: SIGMA + 0.051 } });
  const state = makeState({ series: [series], idle: usdc(2_000) });
  const amount = stepDown((1_800 * 0.9 * 0.25) / perCallHand(series, quote).perCall);
  assert.ok(minUsdcHand(12, amount) < (bps(SPOT, 25n) * qty(amount)) / qty(1), "precondition: under the floor at the actual size");
  const plan = planWrite(state, quotesOf([series, quote]), S({ minAprBps: 0 }), makeMarket());
  assert.deepEqual(plan.actions, []);
  assert.match(plan.notes.join("\n"), new RegExp(`: Derive's bid 12 pays \\$[\\d.]+ for ${amount} calls after fees, under the vault's floor of \\$[\\d.]+$`));
});

/* =============================================================================================================== */
/* Near expiry: "tomorrow is expiry: which position and which expiry does the bot focus on"                        */
/* =============================================================================================================== */

/** Two series held: this Friday's $3,700 a day out and next Friday's $3,900 eight days out, 20 calls each. */
function twoFridays(spotUsd: number, nearIn = DAY, o: StateOpts = {}) {
  const spot = usdc(spotUsd);
  return scene(
    [
      { strike: 3_700, expiresIn: nearIn, amount: 20, collateral: launchCollateral(qty(20), usdc(3_650)), quote: FITS },
      { strike: 3_900, expiresIn: 8 * DAY, amount: 20, collateral: launchCollateral(qty(20), usdc(3_650)), quote: FITS },
    ],
    { spotUsd, idle: usdc(10_000), ...o, spot },
  );
}

test("near expiry (a): a day before this Friday, ETH $3,650: the gamma cut acts on the near, near-the-money leg", () => {
  const { state, quotes, series, pairs, spot } = twoFridays(3_650);
  const [nearQ, farQ] = series.map((s) => quotes.get(s.address.toBase58())!);
  const perNear = stressHand(nearQ.gamma, 3_650, SIGMA);
  const perFar = stressHand(farQ.gamma, 3_650, SIGMA);
  assert.ok(perNear > 3 * perFar, `the near leg's gamma is several times the far one's: ${perNear} against ${perFar} a contract`);
  const total = 20 * perNear + 20 * perFar;
  const exit = dollars(exitHand(usdc(10_000), 0n, pairs, spot));
  // At the launch budget (5% of the vault) the book is within 150%: nothing to cut, nothing else triggers.
  assert.ok(total <= 1.5 * exit * 0.05, `precondition: ${total} within 150% of ${exit * 0.05}`);
  assert.deepEqual(planDefend(state, quotes, S(), makeMarket()), { actions: [], notes: [] });
  // At a 2% budget the cut is the near leg, down to the budget.
  const budget = exit * 0.02;
  assert.ok(total > 1.5 * budget);
  const covers = only(planDefend(state, quotes, S({ maxGammaLossBps: 200 }), makeMarket()), "cover");
  assert.equal(covers.length, 1);
  assert.ok(covers[0].series.equals(series[0].address), "this Friday's leg");
  assert.equal(covers[0].amount, qty(Math.min(20, Math.ceil(((total - budget) / perNear) * 100) / 100)));
});

test("near expiry (b): a rally to $3,760 puts this Friday's call at delta ≥ 0.65: all 20 bought back for at most the band; next Friday's is held", () => {
  const { state, quotes, series, spot } = twoFridays(3_760);
  const nearQ = quotes.get(series[0].address.toBase58())!;
  near(nearQ.delta, refCall(3_760, 3_700, 0.56, 1 / 365).delta, 1e-6, "the near call's delta");
  assert.ok(nearQ.delta >= 0.65 && quotes.get(series[1].address.toBase58())!.delta < 0.65);
  const band = bandHand(series[0], spot, qty(20));
  assert.ok(askTotalHand(nearQ.ask, 20, 3_760) <= band, "precondition: Derive's ask with its fee fits the band");
  const plan = planDefend(state, quotes, S(), makeMarket());
  const covers = only(plan, "cover");
  assert.equal(covers.length, 1);
  assert.ok(covers[0].series.equals(series[0].address));
  assert.equal(covers[0].amount, qty(20));
  assert.equal(covers[0].maxUsdc, bmin(band, launchCollateral(qty(20), usdc(3_650))), "min(band, collateral, $100,000)");
  assert.equal(only(plan, "addCollateral").length, 0, "a leg being bought back in full is not topped up");
});

const cutoffCases: [string, number, boolean][] = [
  ["30 minutes to expiry: inside the 1 h cutoff", 30 * 60, false],
  ["exactly an hour to expiry: at the cutoff", HOUR, false],
  ["an hour and a second: still tradable", HOUR + 1, true],
];
for (const [name, expiresIn, covers] of cutoffCases) {
  test(`near expiry (c): the near call at delta ≥ 0.65, ${name}`, () => {
    const { state, quotes } = twoFridays(3_760, expiresIn);
    const plan = planDefend(state, quotes, S(), makeMarket());
    assert.equal(only(plan, "cover").length, covers ? 1 : 0, plan.notes.join("\n"));
    if (!covers) assert.match(plan.notes.join("\n"), /reached 0\.65, but the venue's cutoff has passed \(it settles at expiry\)/);
  });
}

test("near expiry (c): inside the cutoff the gamma cut still names the near leg, so the far one is not cut instead", () => {
  // 30 minutes out at $3,700 the near call's gamma dwarfs everything: it is the worst leg, but cannot be traded.
  const { state, quotes } = twoFridays(3_700, 30 * 60);
  const plan = planDefend(state, quotes, S({ maxGammaLossBps: 50 }), makeMarket());
  assert.deepEqual(only(plan, "cover"), []);
  assert.match(plan.notes.join("\n"), /gamma budget .* but the venue's cutoff has passed/);
});

const lastDayCases: [string, number, boolean][] = [
  ["20 h left: left to expire (take profit needs 48 h)", 20, false],
  ["49 h left: bought back to free the collateral", 49, true],
];
for (const [name, hours, covers] of lastDayCases) {
  test(`near expiry (d): a $4,300 call (23% out) marked $1: ${name}`, () => {
    const { state, quotes } = scene([{ strike: 4_300, expiresIn: hours * HOUR, mark: usdc(1), quote: {} }]);
    const plan = planDefend(state, quotes, S(), makeMarket());
    assert.equal(only(plan, "cover").length, covers ? 1 : 0, plan.notes.join("\n"));
    if (!covers) assert.deepEqual(plan, { actions: [], notes: [] });
  });
}

/** A cheap call: venue mark $10, Derive bid $9.80 / ask $10.20, five days out; realized has risen to a 52.5% forecast. */
function cheapFlipped(bandBps: bigint) {
  return scene([{ expiresIn: 5 * DAY, mark: usdc(10), quote: { iv: 0.4, over: { bid: 9.8, ask: 10.2, bidIv: 0.39, askIv: 0.41, delta: 0.2 } } }], { params: { optionBandBps: bandBps } });
}
const WARM = makeMarket({ vol: makeVol({ rv: 0.5 }) });

test("near expiry (e): the 5% band blocks the buy-back of a cheap call whose edge flipped: Derive's $115 is over the $107 the vault may pay", () => {
  const { state, quotes, series, spot } = cheapFlipped(500n);
  const fair = refCall(3_500, 3_700, 0.525, 5 / 365).value;
  assert.ok(11.5 <= 0.85 * fair && (fair - 11.5) * 10 >= 25, `precondition: the edge flipped ($11.50 against $${fair.toFixed(2)})`);
  assert.equal(askTotalHand(10.2, 10), usdc(115), "$102 + Derive's $11 fee + the $2 spread");
  assert.equal(bandHand(series[0], spot, qty(10)), usdc(107), "$10.50 × 10 + $2");
  const plan = planDefend(state, quotes, S(), WARM);
  assert.deepEqual(plan.actions, []);
  assert.match(plan.notes.join("\n"), /staying short expects to lose \$[\d.]+, but buying back costs \$115 on Derive with its fee, more than the vault may pay \(\$107: its band \$107, the collateral \$14,175\)/);
});

test("near expiry (e): with option_band_bps 1,500 the same buy-back fits ($115 under $117) and is sent", () => {
  const { state, quotes, series, spot } = cheapFlipped(1_500n);
  assert.equal(bandHand(series[0], spot, qty(10), 1_500n), usdc(117));
  const [cover] = only(planDefend(state, quotes, S(), WARM), "cover");
  assert.equal(cover.amount, qty(10));
  assert.equal(cover.maxUsdc, usdc(117));
  assert.match(cover.reason, /Derive's ask with its fee \$115/);
});

/* =============================================================================================================== */
/* LP accounting: the queue's cash and the idle reserve                                                            */
/* =============================================================================================================== */

test("LP: a queue for 30% of the shares and the 10% idle reserve leave 60% free; the write's collateral and margin fit in it", () => {
  const { state, quotes, quote, series } = writeScene({ state: { queuedShares: qty(30_000) } });
  const c = counted(state);
  assert.equal(c.queueReserve, usdc(30_000));
  assert.equal(c.idleReserve, usdc(10_000));
  assert.equal(c.free, usdc(60_000));
  const [w] = only(planWrite(state, quotes, S(), makeMarket()), "write");
  const { perCall } = perCallHand(series, quote);
  sameSize(w.amount, stepDown((60_000 * 0.9 * shareOf(quote.bidIv)) / perCall));
  assert.ok(dollars(w.amount) * perCall <= dollars(c.free), "collateral and hedge margin within free idle");
  assert.ok(w.collateral <= state.idle - c.queueReserve - c.idleReserve, "the program's check: idle ≥ collateral + reserves");
});

test("LP: a queue owed all but the reserve leaves nothing to write with", () => {
  const { state, quotes } = writeScene({ state: { queuedShares: qty(90_000) } });
  const c = counted(state);
  assert.equal(c.free, 0n);
  assert.equal(c.exit - c.queueReserve - c.idleReserve, 0n, "nothing deployable");
  assert.deepEqual(planWrite(state, quotes, S(), makeMarket()).actions, []);
});

test("LP: margin for the long never comes out of the queue's cash", () => {
  // 95% of the shares queued: the queue is owed more than idle holds, so nothing is free.
  const { state, quotes } = hedged({}, { queuedShares: qty(95_000) });
  assert.equal(counted(state).free, 0n);
  const plan = planPerp(state, quotes, S());
  assert.deepEqual(only(plan, "moveMargin"), []);
  assert.deepEqual(only(plan, "hedge"), [], "no margin, no long");
  assert.ok(plan.notes.some((n) => /^free idle \$0 backs the long up to 0 lots/.test(n)), plan.notes.join("\n"));
});

test("LP: the margin moved in is held to free idle, under the queue's share", () => {
  const { state, quotes } = hedged({}, { idle: usdc(20_000), queuedShares: qty(40_000) });
  const free = counted(state).free;
  assert.ok(free < usdc(6_125), "precondition: free idle cannot fund 70%");
  const moved = only(planPerp(state, quotes, S()), "moveMargin");
  assert.ok(moved.every((m) => m.intoPhoenix && m.amount <= free));
});

test("LP: a top-up never takes the queue's cash", () => {
  // $1,000 idle against a queue owed half the vault: nothing to add.
  const { state, quotes } = scene([{ collateral: usdc(7_000), quote: null }], { idle: usdc(1_000), queuedShares: qty(50_000) });
  assert.ok(counted(state).queueReserve > usdc(1_000));
  const plan = planDefend(state, quotes, S(), makeMarket());
  assert.deepEqual(plan.actions, []);
  assert.match(plan.notes.join("\n"), /no idle USDC is free to add/);
});

test(
  "LP: a top-up leaves the queue's cash whether or not Phoenix's views can be read",
  () => {
    const s = makeSeries();
    const held = { series: [s], legs: [makeLeg(s, { collateral: usdc(7_000) })], idle: usdc(1_000), queuedShares: qty(50_000) };
    // Readable: the queue is owed ≈ $3,752 of the $1,000 idle, so nothing is added.
    assert.deepEqual(planDefend(makeState(held), new Map(), S(), makeMarket()).actions, []);
    // Unreadable: the queue is owed as much (the options and idle alone are worth ≈ $7,504), and nothing should be added.
    assert.deepEqual(planDefend(makeState({ ...held, perp: null, perpError: "Hawkeye down" }), new Map(), S(), makeMarket()).actions, []);
  },
);

test("LP: once the perp is closed every cent on Phoenix comes back to idle, where the queue is paid", () => {
  const plan = planPerp(makeState({ perp: { withdrawable: 10_000_001n, effective: 10_000_001n } }), new Map(), S());
  assert.deepEqual(only(plan, "moveMargin"), [{ kind: "moveMargin", intoPhoenix: false, amount: 10_000_001n, reason: "no perp held: all its margin, $10, back to idle" }]);
});

/* =============================================================================================================== */
/* strategy.ts: the helpers the phases share                                                                       */
/* =============================================================================================================== */

test("sigmaTo: the forecast to an expiry with the buffer; none without candles", () => {
  near(sigmaTo(makeMarket(), NOW + 3 * DAY, NOW, S())!, SIGMA, 1e-12, "flat 45% plus 5%");
  assert.equal(sigmaTo(makeMarket({ vol: "none" }), NOW + DAY, NOW, S()), undefined);
});

const backCases: [string, [number, number][], boolean][] = [
  ["95% a day out over 70% a week out: inverted by 36%", [[NOW + DAY, 0.95], [NOW + 7 * DAY, 0.7]], true],
  ["80% over 70%: 14%, within 15%", [[NOW + DAY, 0.8], [NOW + 7 * DAY, 0.7]], false],
  ["a past expiry is not the near one", [[NOW - DAY, 2], [NOW + DAY, 0.7], [NOW + 7 * DAY, 0.7]], false],
  ["one expiry: no term structure", [[NOW + DAY, 2]], false],
];
for (const [name, atm, inverted] of backCases) {
  test(`backwardation: ${name}`, () => assert.equal(backwardation(new Map(atm), NOW, 1_500) !== undefined, inverted));
}

test("seriesToQuote: housekeeping none; defend and perp the live legs; write those and every call the vault may write", () => {
  const leg = makeSeries({ strike: 3_800 });
  const settled = makeSeries({ strike: 3_900, settled: true });
  const writable = makeSeries({ strike: 3_700 });
  const tooFar = makeSeries({ strike: 3_700, expiresIn: 9 * DAY });
  const put = makeSeries({ strike: 3_300, isCall: false });
  const state = makeState({ series: [leg, settled, writable, tooFar, put], legs: [makeLeg(leg), makeLeg(settled)] });
  const keys = (phase: Parameters<typeof seriesToQuote>[0]) => seriesToQuote(phase, state).map((s) => s.address.toBase58());
  assert.deepEqual(keys("housekeeping"), []);
  assert.deepEqual(keys("defend"), [leg.address.toBase58()]);
  assert.deepEqual(keys("perp"), [leg.address.toBase58()]);
  assert.deepEqual(keys("write"), [leg.address.toBase58(), writable.address.toBase58()]);
});


/* =============================================================================================================== */
/* The hedge kept whole: the margin floor, its restore, and writes held to the day's rebalance bucket             */
/* (live-test/backtest.ts found the hedge short of its delta in rallies without them)                             */
/* =============================================================================================================== */

test("planPerp: idle short of the 70% target: the long is bought as far as the 55% floor backs, to the lot", () => {
  // $5,000 idle: free ≈ $3,132, all of it into Phoenix; at 55% it backs floor(free / 0.55 / $3.50) lots.
  const { state, quotes } = hedged({}, { idle: usdc(5_000) });
  const free = counted(state).free;
  const plan = planPerp(state, quotes, S());
  const [move] = only(plan, "moveMargin");
  const [buy] = only(plan, "hedge");
  assert.equal(move.amount, free, plan.notes.join("\n"));
  assert.equal(buy.lots, (free * 10_000n) / 5_500n / 3_500_000n);
  assert.ok(plan.notes.some((n) => /at 55% margin \(target 70%\)$/.test(n)), plan.notes.join("\n"));
});

test("planPerp: marginFloorBps under the vault's margin_bps is lifted to it (50%)", () => {
  const { state, quotes } = hedged({}, { idle: usdc(5_000) });
  const free = counted(state).free;
  const [buy] = only(planPerp(state, quotes, S({ marginFloorBps: 2_000 })), "hedge");
  assert.equal(buy.lots, (free * 10_000n) / 5_000n / 3_500_000n);
});

test("planPerp: marginFloorBps at the target keeps the old rule: no more than 70% backs", () => {
  const { state, quotes } = hedged({}, { idle: usdc(5_000) });
  const free = counted(state).free;
  const [buy] = only(planPerp(state, quotes, S({ marginFloorBps: 7_000 })), "hedge");
  assert.equal(buy.lots, (free * 10_000n) / 7_000n / 3_500_000n);
});

test("planPerp: a long at 60% margin is topped up to exactly 70%: $6,125 − $5,250 = $875", () => {
  const { state, quotes } = hedged({ positionLots: 2_500n, effective: usdc(5_250), withdrawable: 0n });
  assert.deepEqual(only(planPerp(state, quotes, S()), "moveMargin").map((a) => [a.intoPhoenix, a.amount]), [[true, usdc(875)]]);
});

test("planPerp: a long at 63% margin, over the 62.5% midpoint, is left alone", () => {
  const { state, quotes } = hedged({ positionLots: 2_500n, effective: usdc(5_512.5), withdrawable: 0n });
  assert.deepEqual(planPerp(state, quotes, S()).actions, []);
});

test("planPerp: no margin top-up while the vault is paused", () => {
  const { state, quotes } = hedged({ positionLots: 2_500n, effective: usdc(5_250), withdrawable: 0n }, { paused: true });
  assert.deepEqual(planPerp(state, quotes, S()).actions, []);
});

test("planPerp: the top-up is held to free idle, in whole dollars", () => {
  // $2,000 idle less the idle reserve (a share of the vault's exit value): a few hundred dollars free, short of $875.
  const { state, quotes } = hedged({ positionLots: 2_500n, effective: usdc(5_250), withdrawable: 0n }, { idle: usdc(2_000) });
  const free = counted(state).free;
  assert.ok(free > usdc(10) && free < usdc(875), `free idle ${dollars(free)}`);
  const [move] = only(planPerp(state, quotes, S()), "moveMargin");
  assert.equal(move.amount, (free / 1_000_000n) * 1_000_000n);
});

test("planWrite: no more calls than the perp can be bought for today: $1,000 left in the day's bucket", () => {
  const { state, quotes, quote } = writeScene({ state: { rebalanceWindowStart: NOW, rebalanceWindowUsd: usdc(49_000) } });
  const [w] = only(planWrite(state, quotes, S(), makeMarket()), "write");
  assert.ok(w, "a write");
  sameSize(w.amount, stepDown(1_000 / (quote.delta * SPOT_USD)));
});

test("planWrite: the bucket refills: half a day after $50,000 was used, $25,000 of hedge is room again", () => {
  const { state, quotes, quote } = writeScene({ state: { rebalanceWindowStart: NOW - DAY / 2, rebalanceWindowUsd: usdc(50_000) } });
  const [w] = only(planWrite(state, quotes, S({ utilizationBps: 10_000, fullSizeVolEdge: 0.050001 }), makeMarket()), "write");
  assert.ok(w, "a write");
  assert.ok(dollars(w.amount) <= stepDown(25_000 / (quote.delta * SPOT_USD)) + 0.0100001, `${dollars(w.amount)} calls, at most the bucket's`);
});

test("planWrite: a book already short of its hedge by more than the bucket's room writes nothing, and the note names the budget", () => {
  const held = makeSeries({ strike: 3_800, expiresIn: 7 * DAY });
  const fresh = makeSeries({ strike: 3_700, expiresIn: 7 * DAY });
  const leg = makeLeg(held, { amount: qty(10) });
  // Ten calls at delta 0.25 and no perp: $8,750 of hedge missing against $5,000 of room.
  const state = makeState({ series: [held, fresh], legs: [leg], idle: usdc(100_000) - leg.collateral, rebalanceWindowStart: NOW, rebalanceWindowUsd: usdc(45_000) });
  const plan = planWrite(state, quotesOf([held, makeQuote(held, { over: { delta: 0.25 } })], [fresh, makeQuote(fresh)]), S(), makeMarket());
  assert.deepEqual(only(plan, "write"), [], plan.notes.join("\n"));
  assert.match(plan.notes.join("\n"), /the day's rebalance budget \(\$50,000 a day\): no more calls than the perp can be bought for today leaves room for 0 calls/);
});

test("planWrite: with hedgeRatio 0 the bucket does not hold writes back (nothing to hedge)", () => {
  const { state, quotes } = writeScene({ state: { rebalanceWindowStart: NOW, rebalanceWindowUsd: usdc(50_000) } });
  assert.equal(only(planWrite(state, quotes, S({ hedgeRatio: 0 }), makeMarket()), "write").length, 1);
});

/* =============================================================================================================== */
/* The defaults: buy back at delta 0.9, full size at any edge the gates pass (live-test/backtest.ts, six asset-years)*/
/* =============================================================================================================== */

const D = (o: Partial<Strategy> = {}): Strategy => ({ ...DEFAULT_STRATEGY, ...o });

test("the defaults: closeDelta 0.9 and full size at any edge the gates pass", () => {
  assert.equal(DEFAULT_STRATEGY.closeDelta, 0.9);
  assert.equal(DEFAULT_STRATEGY.minSizeShareBps, 10_000);
  assert.ok(DEFAULT_STRATEGY.maxDelta < DEFAULT_STRATEGY.closeDelta, "a write is never already past the buy-back line");
});

const heldCases: [number, boolean][] = [
  [0.65, false],
  [0.8, false],
  [0.8999, false],
  [0.9, true],
  [0.97, true],
];
for (const [delta, covers] of heldCases) {
  test(`the defaults: a call at Derive's delta ${delta} is ${covers ? "bought back" : "held, its hedge carrying the delta"}`, () => {
    const { state, quotes } = scene([{ quote: { ...FITS, over: { delta } } }]);
    const plan = planDefend(state, quotes, D(), makeMarket());
    assert.equal(only(plan, "cover").length, covers ? 1 : 0, plan.notes.join("\n"));
    if (covers) assert.match(only(plan, "cover")[0].reason, new RegExp(`Derive's delta ${delta.toFixed(2)} reached 0\\.9`));
  });
}

test("the defaults: a call held at delta 0.8 is hedged with 0.8 of perp per call (8,000 lots for 10 calls)", () => {
  const { state, quotes } = scene([{ quote: { ...FITS, over: { delta: 0.8 } } }], { perp: {} });
  const plan = planPerp(state, quotes, D());
  const [buy] = only(plan, "hedge");
  assert.ok(buy && buy.buy, plan.notes.join("\n"));
  assert.equal(buy.lots, 8_000n);
});

for (const [name, edge] of [["5.1 points", 0.051], ["10 points", 0.1], ["30 points", 0.3]] as [string, number][]) {
  test(`the defaults: a write at ${name} of edge is full size, its hedge margin reserved for delta 0.9 at the 55% floor`, () => {
    // A budget no rally uses up: the size alone is checked here, the rally cap below.
    const { state, quotes, quote, series } = writeScene({ quote: { over: { bidIv: SIGMA + edge } }, state: { params: { maxRebalanceUsd: usdc(1_000_000) } } });
    const [w] = only(planWrite(state, quotes, D(), makeMarket()), "write");
    sameSize(w.amount, stepDown((90_000 * 0.9) / perCallHand(series, quote, SPOT, 0.9).perCall));
    assert.match(w.reason, /\(100% size\)/);
  });
}

/* The rally cap: no more calls than one day's rebalance budget can hedge as a rally takes the book to closeDelta. */

test("planWrite rally cap: at the $50,000 launch budget, a fresh book is held to $50,000 / ((0.9 − delta) × $3,500) calls", () => {
  const { state, quotes, quote, series } = writeScene();
  const [w] = only(planWrite(state, quotes, D(), makeMarket()), "write");
  const cap = 50_000 / ((0.9 - quote.delta) * SPOT_USD);
  assert.ok(cap < (90_000 * 0.9) / perCallHand(series, quote, SPOT, 0.9).perCall, "precondition: the cap binds before full size");
  sameSize(w.amount, stepDown(cap));
});

test("planWrite rally cap: the calls already held count first: ten at delta 0.25 grow by 6.5 of perp, $22,750 of the budget", () => {
  const held = makeSeries({ strike: 3_800, expiresIn: 7 * DAY });
  const fresh = makeSeries({ strike: 3_700, expiresIn: 7 * DAY });
  const leg = makeLeg(held, { amount: qty(10) });
  const state = makeState({ series: [held, fresh], legs: [leg], idle: usdc(100_000) - leg.collateral, perp: { positionLots: 2_500n, effective: usdc(6_125) } });
  const quote = makeQuote(fresh);
  const plan = planWrite(state, quotesOf([held, makeQuote(held, { over: { delta: 0.25 } })], [fresh, quote]), D(), makeMarket());
  const [w] = only(plan, "write");
  assert.ok(w, plan.notes.join("\n"));
  sameSize(w.amount, stepDown((50_000 - 10 * 0.65 * SPOT_USD) / ((0.9 - quote.delta) * SPOT_USD)));
});

test("planWrite rally cap: a book whose rally already needs the whole day's budget writes nothing, and the note says why", () => {
  const held = makeSeries({ strike: 3_800, expiresIn: 7 * DAY });
  const fresh = makeSeries({ strike: 3_700, expiresIn: 7 * DAY });
  // 25 calls at delta 0.3: 25 × 0.6 × $3,500 = $52,500 of hedge to buy on the way to 0.9, over the $50,000.
  const leg = makeLeg(held, { amount: qty(25) });
  const state = makeState({ series: [held, fresh], legs: [leg], idle: usdc(100_000) - leg.collateral, perp: { positionLots: 7_500n, effective: usdc(18_375) } });
  const plan = planWrite(state, quotesOf([held, makeQuote(held, { over: { delta: 0.3 } })], [fresh, makeQuote(fresh)]), D({ utilizationBps: 10_000 }), makeMarket());
  assert.deepEqual(only(plan, "write"), [], plan.notes.join("\n"));
  assert.match(plan.notes.join("\n"), /a day's rebalance budget \(\$50,000\) against a rally: no more calls than it can hedge up to closeDelta 0\.9 leaves room for 0 calls/);
});

test("planWrite rally cap: at the old line (0.65) the same budget hedges more calls: $50,000 / ((0.65 − delta) × $3,500)", () => {
  const { state, quotes, quote } = writeScene();
  const [w] = only(planWrite(state, quotes, D({ closeDelta: 0.65 }), makeMarket()), "write");
  assert.ok(w.amount <= BigInt(Math.floor((50_000 / ((0.65 - quote.delta) * SPOT_USD)) * 1e6)) + 10_000n);
});

test("planWrite rally cap: a budget of the vault's value a day ($100,000) does not bind: full size", () => {
  const { state, quotes, quote, series } = writeScene({ state: { params: { maxRebalanceUsd: usdc(100_000) } } });
  const [w] = only(planWrite(state, quotes, D(), makeMarket()), "write");
  assert.ok(100_000 / ((0.9 - quote.delta) * SPOT_USD) > (90_000 * 0.9) / perCallHand(series, quote, SPOT, 0.9).perCall, "precondition");
  sameSize(w.amount, stepDown((90_000 * 0.9) / perCallHand(series, quote, SPOT, 0.9).perCall));
});

test("planWrite rally cap: no hedge (hedgeRatio 0), no cap", () => {
  const { state, quotes } = writeScene({ state: { rebalanceWindowStart: NOW, rebalanceWindowUsd: usdc(50_000) } });
  assert.equal(only(planWrite(state, quotes, D({ hedgeRatio: 0 }), makeMarket()), "write").length, 1);
});
