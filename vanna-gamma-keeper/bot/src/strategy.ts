/**
 * The short gamma strategy: what the keeper does with a gamma vault, decided from the chain (`VaultState`), Derive's
 * quotes and greeks, and the keeper's volatility forecast, as pure functions. Each returns actions with their reasons,
 * and notes on what it left alone. `docs/strategy.md` explains every rule and setting.
 *
 * Four phases run in order, each on a fresh read of the chain:
 * 1. housekeeping: settle legs whose series settled, cancel orders the venue's operator left resting, pay the queue;
 * 2. defend: buy calls back when they turn dangerous (delta past `closeDelta`), when the market now charges less for
 *    them than the forecast says they will cost (the edge has flipped: being short expects to lose), when the book's
 *    stress loss is over its gamma budget, or when they earn too little on their collateral; and top up collateral
 *    before a rally takes it under the venue's maintenance line;
 * 3. perp: hold the long perp at the calls' delta, moving USDC into Phoenix first to keep `marginTargetBps` behind it;
 * 4. write: in a calm market, sell the call (strike and expiry) with the best return on capital per day among those
 *    whose bid pays a clear premium over the forecast after every cost, sized by how large that premium is and by the
 *    book's gamma budget.
 *
 * Every amount is sized to pass the checks the vault and the venue make on chain (the same arithmetic, `venue.ts`):
 * the strike band, the expiry, `max_calls`, the series cap, the collateral floors, the premium floor, the idle reserve
 * and the queue's cash, the buy-back band and the collateral behind a call, the perp's cap at the calls written, the
 * daily rebalance bucket and the margin floor. The chain checks them again whatever the keeper sends.
 */
import { PublicKey } from "@solana/web3.js";
import { DEFAULT_FEES, deriveFee, Fees, OptionQuote } from "./derive";
import { BookGreeks, bookGreeks, BookLeg, EdgeSettings, evaluateHold, evaluateWrite, HoldEval, WriteEval } from "./edge";
import { gammaLoss } from "./greeks";
import { contractsToLots, notional } from "./phoenix";
import { positionSlots, VAULT_BOUNDS } from "./programs";
import { VaultState } from "./state";
import {
  backing,
  BPS,
  bpsOf,
  CONTRACT,
  fairValue,
  freshMark,
  intrinsic,
  perContract,
  perContractUp,
  proRata,
  SeriesView,
  spread,
  valueCap,
  valuePosition,
} from "./venue";
import { forecastVol, pct, regime, VolView } from "./vol";

/** The programs' bounds, read from their IDLs and `idl/bounds.json`: series a vault may hold, a venue position's slots, the rebalance window. */
export const MAX_GAMMA_SERIES = VAULT_BOUNDS.MAX_GAMMA_SERIES;
export const MAX_INTENTS = positionSlots("intents");
export const MAX_LEGS = positionSlots("legs");
export const REBALANCE_WINDOW_SECONDS = VAULT_BOUNDS.REBALANCE_WINDOW_SECONDS;

export interface Strategy extends EdgeSettings {
  /* Which calls may be written at all. */
  /** Delta band (Derive's delta): under it a call pays pennies on a lot of collateral, over it gamma is too close. */
  minDelta: number;
  maxDelta: number;
  /** No calls below this implied volatility, whatever the forecast. */
  minIv: number;
  /** Nor into a book wider than this, (ask - bid) / mid, in percent. */
  maxSpreadPct: number;
  /** Nor in a series this close to the venue's trading cutoff. */
  minHoursToCutoff: number;

  /* Whether a write pays (`edge.ts`): `minVolEdge`, `minEdgeShareBps`, `minAprBps`, `perpCostBps` from EdgeSettings. */
  /** Added to the volatility forecast: the seller's margin of safety, in bps of it. */
  volBufferBps: number;

  /* When the market is no place to sell volatility. */
  /** Stress: the last day's or three days' realized volatility this many times the month's. */
  stressRatio: number;
  /** A jump: a 15-minute move this many of the month's 15-minute standard deviations within `jumpWindowMins`. */
  jumpSigmas: number;
  jumpWindowMins: number;
  /** The nearest expiry's ATM IV this far over the next one's (bps): the market is pricing a near event. */
  maxBackwardationBps: number;
  /** Candles older than this are no forecast. */
  maxCandleAgeSecs: number;
  /** An operator's switch: no new writes (defence and hedging go on). */
  pauseWrites: boolean;
  /** An operator's switch that closes the book: every call is bought back and none written; the perp follows the
   * calls down to nothing and its margin comes back to idle, where withdrawals are paid from. */
  windDown: boolean;
  /** For an end-to-end test only, never in production: write the best call by return on capital even when the
   * regime or the call's edge says no, and never buy one back on the forecast alone. The keeper warns at start. */
  ignoreGates: boolean;

  /* How much. */
  /** The share of the vault's deployable value (its exit value less the idle reserve and the queue's cash) the calls
   * written may tie up, collateral and the hedge's margin together, in bps; at full size. */
  utilizationBps: number;
  /**
   * Size grows with the premium: `minSizeShareBps` of full size at `minVolEdge`, full size at `fullSizeVolEdge`.
   * The default is full size at any edge the gates pass: across six asset-years of `live-test/backtest.ts` the gates
   * already keep the weak writes out, and a quarter-size book on a write that clears them only earned less.
   */
  fullSizeVolEdge: number;
  minSizeShareBps: number;
  /** More calls are written once the book is this far under its target, in bps of it: no slivers every tick. */
  writeBandBps: number;
  /** Contracts per order step and the least worth an order (Derive's amount step and minimum). */
  amountStep: number;
  minWrite: number;
  /** `min_usdc` is Derive's bid for the calls, less Derive's fee and the venue's spread, less this. */
  premiumHaircutBps: number;
  /** Collateral posted above the larger of the vault's and the venue's requirement, in bps of spot. */
  collateralExtraBps: number;
  /** The book's gamma budget: a delta-hedged loss on a `gammaStressSigmas` day at most this, in bps of the vault's value. */
  maxGammaLossBps: number;

  /* When to buy back. */
  /**
   * Derive's delta reaching this. The hedge already holds the call's delta in perp, so a buy-back at 0.65 pays the
   * call's time value, Derive's ask and its fee for little: in the backtest those cost about half the premium. At 0.9
   * the call is mostly intrinsic value, which the hedge has earned back.
   */
  closeDelta: number;
  /** Buying back costing this much (bps) under the call's value at the forecast, and saving at least `minCoverEdgeUsd`. */
  coverEdgeBps: number;
  minCoverEdgeUsd: number;
  /** The book's stress loss over this share (bps) of its gamma budget: buy back the largest contributor down to it. */
  gammaCoverBps: number;
  /** The venue's mark under this, in bps of spot, with `takeProfitMinHours` to run: nearly worthless, free the collateral. */
  takeProfitBps: number;
  takeProfitMinHours: number;
  /** A call fallen under `minDelta` whose theta earns under this many bps of its collateral a day (with
   * `takeProfitMinHours` to run): the capital earns more in a fresh call. */
  minThetaYieldBps: number;
  /** Top up a call's collateral once it holds less than maintenance plus this, in bps of spot per contract. */
  collateralBufferBps: number;

  /* The perp (`hedgeRatio`, the long as a share of Σ delta × calls, from EdgeSettings). */
  /** The delta assumed for a call Derive has no quote for. */
  fallbackDelta: number;
  /** Traded once this far from target (bps of the larger of the two), and by at least `minHedgeLots`. */
  hedgeBandBps: number;
  minHedgeLots: number;
  /** USDC kept in Phoenix behind the perp, in bps of its notional (at least the vault's `margin_bps`). */
  marginTargetBps: number;
  /** Margin above this, in bps of the perp's notional, goes back to idle (and all of it once the perp is closed). */
  marginReleaseBps: number;
  /** When free idle cannot fund `marginTargetBps`, the long is still bought as far as this margin backs (bps of its
   * notional, never under the vault's `margin_bps`): a hedge left short of its target loses in exactly the rally the
   * calls lose in. The margin is brought back toward the target once idle allows. */
  marginFloorBps: number;
  /** USDC moves smaller than this (whole dollars) are not worth a transaction. */
  minMarginMoveUsd: number;

  /* Orders. */
  /** Order life on the venue (0: the venue's default), and when a resting order is cancelled. */
  orderTtlSecs: number;
  cancelAfterSecs: number;
}

export const DEFAULT_STRATEGY: Strategy = {
  minDelta: 0.1,
  maxDelta: 0.4,
  minIv: 0.3,
  maxSpreadPct: 30,
  minHoursToCutoff: 12,

  volBufferBps: 500,
  minVolEdge: 0.05,
  minEdgeShareBps: 2_500,
  minAprBps: 1_500,
  perpCostBps: 6,
  hedgeRatio: 1,
  gammaStressSigmas: 3,

  stressRatio: 1.5,
  jumpSigmas: 4,
  jumpWindowMins: 60,
  maxBackwardationBps: 1_500,
  maxCandleAgeSecs: 7_200,
  pauseWrites: false,
  windDown: false,
  ignoreGates: false,

  utilizationBps: 9_000,
  fullSizeVolEdge: 0.15,
  minSizeShareBps: 10_000,
  writeBandBps: 1_000,
  amountStep: 0.01,
  minWrite: 0.1,
  premiumHaircutBps: 300,
  collateralExtraBps: 50,
  maxGammaLossBps: 500,

  closeDelta: 0.9,
  coverEdgeBps: 1_500,
  minCoverEdgeUsd: 25,
  gammaCoverBps: 15_000,
  takeProfitBps: 3,
  takeProfitMinHours: 48,
  minThetaYieldBps: 2,
  collateralBufferBps: 500,

  fallbackDelta: 0.33,
  hedgeBandBps: 2_000,
  minHedgeLots: 1,
  marginTargetBps: 7_000,
  marginReleaseBps: 15_000,
  marginFloorBps: 5_500,
  minMarginMoveUsd: 10,

  orderTtlSecs: 0,
  cancelAfterSecs: 600,
};

export type Action =
  | { kind: "settle"; series: PublicKey; reason: string }
  | { kind: "cancelExpired"; intentId: bigint; reason: string }
  | { kind: "requestCancel"; intentId: bigint; reason: string }
  | { kind: "claim"; request: PublicKey; user: PublicKey; reason: string }
  | { kind: "addCollateral"; series: PublicKey; amount: bigint; reason: string }
  | { kind: "cover"; series: PublicKey; amount: bigint; maxUsdc: bigint; reason: string }
  | { kind: "moveMargin"; intoPhoenix: boolean; amount: bigint; reason: string }
  | { kind: "hedge"; buy: boolean; lots: bigint; reason: string }
  | { kind: "write"; series: PublicKey; amount: bigint; minUsdc: bigint; collateral: bigint; reason: string };

export interface Plan {
  actions: Action[];
  notes: string[];
}

export type Phase = "housekeeping" | "defend" | "perp" | "write";
export const PHASES: Phase[] = ["housekeeping", "defend", "perp", "write"];

/** Derive's quote for each series the keeper asked about, by address. */
export type Quotes = Map<string, OptionQuote | undefined>;

/** What the keeper knows of the market beyond the quotes. */
export interface MarketContext {
  /** The volatility snapshot, or why there is none. */
  vol: VolView | string;
  /** Derive's fees, by instrument name. */
  fees: Map<string, Fees>;
  /** The ATM implied volatility of each venue expiry the keeper may write. */
  atm: Map<number, number>;
}

export const NO_MARKET: MarketContext = { vol: "no market data", fees: new Map(), atm: new Map() };

const feesOf = (market: MarketContext, name: string) => market.fees.get(name) ?? DEFAULT_FEES;

/** The keeper's volatility forecast to `expiry`, or undefined without candles. */
export function sigmaTo(market: MarketContext, expiry: number, now: number, s: Strategy): number | undefined {
  if (typeof market.vol === "string") return undefined;
  return forecastVol(market.vol, Math.max(0, expiry - now) / 86_400, s.volBufferBps);
}

/* UNITS */

const usd = (value: bigint) => `$${(Number(value) / 1e6).toLocaleString("en-US", { maximumFractionDigits: 2 })}`;
const contracts = (value: bigint) => (Number(value) / 1e6).toLocaleString("en-US", { maximumFractionDigits: 6 });
/** Dollars from Derive in USDC (6 dp), down or up. */
const usdcDown = (dollars: number) => BigInt(Math.floor(dollars * 1e6));
const usdcUp = (dollars: number) => BigInt(Math.ceil(dollars * 1e6));
const min = (...values: bigint[]) => values.reduce((a, b) => (a < b ? a : b));
const max = (...values: bigint[]) => values.reduce((a, b) => (a > b ? a : b));
const ceilDiv = (a: bigint, b: bigint) => (a + b - 1n) / b;
const mulDivUp = (a: bigint, b: bigint, c: bigint) => (c === 0n ? 0n : ceilDiv(a * b, c));
const bpsBig = (bps: number) => BigInt(Math.round(bps));

export const describeSeries = (s: SeriesView) => `${usd(s.strike)} call of ${new Date(s.expiry * 1000).toISOString().slice(0, 16).replace("T", " ")}Z`;

/* WHAT THE VAULT IS WORTH, AS ITS INSTRUCTIONS COUNT IT (`GammaCore::nav`) */

export interface Capital {
  /** The vault's exit value: idle USDC, Phoenix's equity, the options at the venue's liquidation price. */
  exit: bigint;
  /** What the withdrawal queue is owed, and the `min_idle_bps` kept for instant withdrawals: idle no write may take. */
  queueReserve: bigint;
  idleReserve: bigint;
  /** Idle USDC a write or a margin move may take. */
  free: bigint;
  written: bigint;
  writing: bigint;
  series: string[];
}

/** The vault's capital as the program counts it, or why it cannot be counted now (as the program would refuse). */
export function capital(state: VaultState): Capital | string {
  if (!state.perp) return `Phoenix's views are unreadable (${state.perpError ?? "unknown"})`;
  const legsNeedSpot = state.position.legs.length > 0;
  if (legsNeedSpot && !state.spot?.live) return "the venue's spot is stale";
  const book = valuePosition(state.position, state.series, state.spot?.usdc ?? 0n, state.now, state.venue.limits);
  if (book.stale) return book.stale;
  const exit = max(0n, state.idle + state.perp.equity + book.exitValue);
  const queueReserve = state.supply === 0n ? 0n : mulDivUp(exit, state.vault.queuedShares, state.supply);
  const idleReserve = mulDivUp(exit, state.vault.params.minIdleBps, BPS);
  return { exit, queueReserve, idleReserve, free: max(0n, state.idle - queueReserve - idleReserve), written: book.written, writing: book.writing, series: book.series };
}

/** The short legs that are still live (not settled), with their series. */
function liveLegs(state: VaultState) {
  return state.position.legs
    .filter((leg) => leg.short)
    .map((leg) => ({ leg, series: state.series.get(leg.series.toBase58()) }))
    .filter((l): l is { leg: (typeof l)["leg"]; series: SeriesView } => l.series !== undefined && !l.series.settled);
}

/* 1. HOUSEKEEPING */

export function planHousekeeping(state: VaultState, s: Strategy): Plan {
  const plan: Plan = { actions: [], notes: [] };
  for (const leg of state.position.legs) {
    const series = state.series.get(leg.series.toBase58());
    if (!series?.settled) continue;
    if (leg.closing > 0n) {
      plan.notes.push(`${describeSeries(series)} settled with a buy-back pending: the operator cancels it first`);
      continue;
    }
    const payout = perContract(intrinsic(series, series.settlementPrice), leg.amount);
    plan.actions.push({
      kind: "settle",
      series: series.address,
      reason: `${describeSeries(series)} settled at ${usd(series.settlementPrice)}: ${contracts(leg.amount)} calls owe ${usd(min(payout, leg.collateral))}, ${usd(max(0n, leg.collateral - payout))} of collateral comes back`,
    });
  }
  for (const intent of state.position.intents) {
    if (intent.kind !== "openShort" && intent.kind !== "closeShort") continue;
    const what = intent.kind === "openShort" ? "write" : "buy-back";
    if (state.now > intent.expiresAt) {
      plan.actions.push({ kind: "cancelExpired", intentId: intent.id, reason: `the ${what} order ${intent.id} expired unfilled: its escrow comes back` });
    } else if (!intent.cancelRequested && state.now - intent.createdAt >= s.cancelAfterSecs) {
      plan.actions.push({ kind: "requestCancel", intentId: intent.id, reason: `the ${what} order ${intent.id} rested ${state.now - intent.createdAt}s unfilled` });
    }
  }
  if (state.requests.length > 0) {
    const counted = capital(state);
    if (state.idle === 0n) plan.notes.push(`${state.requests.length} queued withdrawals wait for idle USDC`);
    else if (typeof counted === "string") plan.notes.push(`${state.requests.length} queued withdrawals wait: ${counted}`);
    else {
      for (const r of [...state.requests].sort((a, b) => a.requestedAt - b.requestedAt).slice(0, 4)) {
        plan.actions.push({ kind: "claim", request: r.address, user: r.user, reason: `pay ${r.user.toBase58()}'s queued withdrawal of ${contracts(r.shares)} shares` });
      }
    }
  }
  return plan;
}

/* 2. DEFEND */

/** Dollars of a USDC amount, and USDC (6 dp) of dollars. */
const dollars = (value: bigint) => Number(value) / 1e6;

/**
 * The book's stress loss against its gamma budget (`maxGammaLossBps` of the vault's value on a
 * `gammaStressSigmas` day, delta hedged). Over `gammaCoverBps` of it, the leg losing most per contract is cut back to
 * the budget.
 */
function gammaCut(state: VaultState, quotes: Quotes, s: Strategy, market: MarketContext): { series: string; amount: bigint; reason: string } | undefined {
  const counted = capital(state);
  if (typeof counted === "string" || !state.spot?.live) return undefined;
  const spot = dollars(state.spot.usdc);
  const budget = (dollars(counted.exit) * s.maxGammaLossBps) / 10_000;
  let total = 0;
  let worst: { series: string; perContract: number; free: bigint } | undefined;
  for (const { leg, series } of liveLegs(state)) {
    const quote = quotes.get(series.address.toBase58());
    const sigma = sigmaTo(market, series.expiry, state.now, s);
    if (!quote || !Number.isFinite(quote.gamma) || sigma === undefined) continue;
    const per = gammaLoss(quote.gamma, spot, sigma, s.gammaStressSigmas);
    const free = leg.amount - leg.closing;
    total += per * dollars(free);
    if (free > 0n && (!worst || per > worst.perContract)) worst = { series: series.address.toBase58(), perContract: per, free };
  }
  if (!worst || budget <= 0 || total * 10_000 <= budget * s.gammaCoverBps) return undefined;
  const step = BigInt(Math.round(s.amountStep * 1e6));
  const need = BigInt(Math.ceil(((total - budget) / worst.perContract) * 1e6));
  const amount = min(worst.free, ((need + step - 1n) / step) * step);
  return { series: worst.series, amount, reason: `the book loses ${usd(BigInt(Math.round(total * 1e6)))} on a ${s.gammaStressSigmas}σ day, over its ${s.maxGammaLossBps / 100}% gamma budget (${usd(BigInt(Math.round(budget * 1e6)))})` };
}

export function planDefend(state: VaultState, quotes: Quotes, s: Strategy, market: MarketContext = NO_MARKET): Plan {
  const plan: Plan = { actions: [], notes: [] };
  const live = liveLegs(state);
  if (live.length === 0) return plan;
  if (!state.spot?.live) {
    plan.notes.push("the venue's spot is stale: no buy-back or top-up until it is fresh");
    return plan;
  }
  const spot = state.spot.usdc;
  const l = state.venue.limits;
  const now = state.now;
  const queueReserve = (() => {
    const c = capital(state);
    if (typeof c !== "string") return c.queueReserve;
    // The vault's value is unreadable (Phoenix's views, a stale mark): what can be valued, idle and the options at
    // their exit value, still owes the queue its share, so a top-up does not take the queue's cash on a degraded read.
    if (state.supply === 0n || state.vault.queuedShares === 0n) return 0n;
    const book = valuePosition(state.position, state.series, state.spot?.usdc ?? 0n, state.now, state.venue.limits);
    return mulDivUp(state.idle + max(0n, book.exitValue), state.vault.queuedShares, state.supply);
  })();
  let idle = max(0n, state.idle - queueReserve);
  if (typeof market.vol === "string") plan.notes.push(`no volatility forecast (${market.vol}): buy-backs on delta and the venue's mark only`);
  const cut = gammaCut(state, quotes, s, market);
  for (const { leg, series } of live) {
    const name = describeSeries(series);
    if (now >= series.expiry) {
      plan.notes.push(`${name} expired: it waits for the operator's settlement`);
      continue;
    }
    const free = leg.amount - leg.closing;
    if (free <= 0n) {
      plan.notes.push(`${name}: a buy-back of all ${contracts(leg.amount)} calls is pending`);
      continue;
    }
    const quote = quotes.get(series.address.toBase58());
    const delta = quote && Number.isFinite(quote.delta) ? quote.delta : undefined;
    const mark = freshMark(series, spot, now, l);
    const fair = fairValue(series, spot, now, l);
    const hoursLeft = (series.expiry - now) / 3_600;
    const tradable = now < series.expiry - l.cutoffSecs && !l.closePaused;
    const sigma = sigmaTo(market, series.expiry, now, s);
    const hold: HoldEval | undefined =
      quote && sigma !== undefined && quote.ask > 0
        ? evaluateHold(
            { quote, fees: feesOf(market, quote.name), expiry: series.expiry, now, spot: dollars(spot), sigma, collateral: Number(leg.collateral) / Number(leg.amount), venueSpread: dollars(l.spreadPerContract), amount: dollars(free) },
            s,
          )
        : undefined;

    // Buy back: dangerous, no longer worth being short, over the gamma budget, or idle capital.
    let trigger: string | undefined;
    let amount = free;
    if (s.windDown) trigger = "winding down (the strategy's windDown): every call is bought back";
    else if (delta !== undefined && delta >= s.closeDelta) trigger = `Derive's delta ${delta.toFixed(2)} reached ${s.closeDelta}`;
    else if (!s.ignoreGates && hold && hold.coverCost <= hold.fair * (1 - s.coverEdgeBps / 10_000) && hold.coverEdge * dollars(free) >= s.minCoverEdgeUsd) {
      trigger = `buying back costs $${hold.coverCost.toFixed(2)} a call (ask IV ${pct(hold.askIv)}) against $${hold.fair.toFixed(2)} at the forecast ${pct(hold.sigma)}: staying short expects to lose $${(hold.coverEdge * dollars(free)).toFixed(2)}`;
    } else if (cut && cut.series === series.address.toBase58()) {
      trigger = cut.reason;
      amount = cut.amount;
    } else if (mark !== undefined && mark <= bpsOf(spot, bpsBig(s.takeProfitBps)) && hoursLeft >= s.takeProfitMinHours) {
      trigger = `the mark ${usd(mark)} is under ${s.takeProfitBps} bps of spot with ${Math.floor(hoursLeft)}h left: take the profit, free the collateral`;
    } else if (hold && delta !== undefined && delta < s.minDelta && hold.thetaYieldBps < s.minThetaYieldBps && hoursLeft >= s.takeProfitMinHours) {
      // Only a call that has fallen under the delta band: one deep in the money earns no theta either, but buying it
      // back only realizes its loss (that is `closeDelta`'s call to make).
      trigger = `at ${delta.toFixed(2)} delta its theta earns ${hold.thetaYieldBps.toFixed(2)} bps a day on its collateral, under ${s.minThetaYieldBps}: free the collateral`;
    }
    let covering = false;
    if (trigger && !tradable) plan.notes.push(`${name}: ${trigger}, but the venue's cutoff has passed (it settles at expiry)`);
    else if (trigger && mark === undefined) plan.notes.push(`${name}: ${trigger}, but the venue has no fresh mark to buy it back against`);
    else if (trigger) {
      // The vault's band above the venue's mark, and the collateral behind these calls (`gamma_cover_calls`).
      const per = min(fair + bpsOf(fair, state.vault.params.optionBandBps), valueCap(series, spot, l));
      const band = perContract(per, amount) + spread(l, amount);
      const behind = proRata(leg.collateral, amount, free);
      const maxUsdc = min(band, behind, l.maxIntentUsdc);
      const fee = quote ? deriveFee(feesOf(market, quote.name), quote.index > 0 ? quote.index : dollars(spot), quote.ask, dollars(amount)) : 0;
      const ask = quote && quote.ask > 0 ? usdcUp((quote.ask * Number(amount)) / 1e6 + fee) + spread(l, amount) : undefined;
      if (ask !== undefined && ask > maxUsdc) {
        plan.notes.push(`${name}: ${trigger}, but buying back costs ${usd(ask)} on Derive with its fee, more than the vault may pay (${usd(maxUsdc)}: its band ${usd(band)}, the collateral ${usd(behind)}); it settles or is liquidated for at most its collateral`);
      } else {
        plan.actions.push({ kind: "cover", series: series.address, amount, maxUsdc, reason: `${name}: ${trigger}; buy back ${contracts(amount)} for at most ${usd(maxUsdc)}${ask !== undefined ? ` (Derive's ask with its fee ${usd(ask)})` : ""}` });
        covering = amount === free;
      }
    }

    // Top up the collateral before a rally takes it under maintenance (where anyone may liquidate it at a penalty).
    if (covering) continue;
    const line = perContract(fair + bpsOf(spot, l.shortMaintenanceBps + bpsBig(s.collateralBufferBps)), leg.amount);
    if (leg.collateral >= line) continue;
    const owed = perContract(intrinsic(series, spot), leg.amount);
    if (owed >= backing(state.position, leg)) {
      plan.notes.push(`${name}: in the money by ${usd(owed)}, past everything behind it: no top-up (the venue would take all of it)`);
      continue;
    }
    const target = perContract(fair + bpsOf(spot, l.shortInitialBps), leg.amount);
    const add = min(target - leg.collateral, idle);
    if (add <= 0n) {
      plan.notes.push(`${name}: its collateral ${usd(leg.collateral)} is under ${usd(line)} and no idle USDC is free to add`);
      continue;
    }
    idle -= add;
    plan.actions.push({
      kind: "addCollateral",
      series: series.address,
      amount: add,
      reason: `${name}: collateral ${usd(leg.collateral)} is under maintenance plus ${s.collateralBufferBps} bps (${usd(line)}); add ${usd(add)} back to the venue's initial level`,
    });
  }
  return plan;
}

/* 3. PERP */

export function planPerp(state: VaultState, quotes: Quotes, s: Strategy): Plan {
  const plan: Plan = { actions: [], notes: [] };
  const perp = state.perp;
  if (!perp) {
    plan.notes.push(`the perp is unreadable: ${state.perpError ?? "unknown"}`);
    return plan;
  }
  const v = state.vault;
  const live = liveLegs(state);
  const calls = live.reduce((total, l) => total + l.leg.amount, 0n);
  const callLots = contractsToLots(calls, v.baseLotDecimals);
  // Σ delta × calls: every call written (`high`), and without those a buy-back is closing (`low`). The long is bought
  // up to `low` (no hedge for calls on their way out) and sold down to `high`; between the two it is held.
  // A call past its expiry has no delta left: its payout is fixed by the price at expiry, whatever spot does before
  // the operator settles it (and Derive serves no quote for it, so `fallbackDelta` would hedge a settled payout).
  const deltaOf = (series: SeriesView) => {
    if (state.now >= series.expiry) return 0;
    const quote = quotes.get(series.address.toBase58());
    return Math.min(1, Math.max(0, quote && Number.isFinite(quote.delta) ? quote.delta : s.fallbackDelta));
  };
  const exposure = (open: boolean) => live.reduce((total, { leg, series }) => total + (Number(open ? leg.amount - leg.closing : leg.amount) / 1e6) * deltaOf(series), 0);
  const lots = (contractsDelta: number) => min(callLots, max(0n, BigInt(Math.floor(contractsDelta * s.hedgeRatio * 10 ** v.baseLotDecimals))));
  const low = lots(exposure(true));
  const high = lots(exposure(false));
  const current = perp.positionLots;
  const mark = perp.markTicks;
  const lotUsd = mark * v.tickSize;
  const band = max(BigInt(s.minHedgeLots), (max(high, current) * bpsBig(s.hedgeBandBps)) / BPS);
  const closing = low === high ? "" : ` (${high} counting the calls being bought back)`;
  const aim = `the calls' delta is ${exposure(false).toFixed(3)} on ${contracts(calls)} calls: target ${low} lots${closing}, holding ${current}`;

  if (current > high && (high === 0n || current - high >= band)) {
    plan.actions.push({ kind: "hedge", buy: false, lots: current - high, reason: `${aim}; sell ${current - high}` });
    return plan;
  }
  const diff = low - current;
  if (diff >= band && diff > 0n) {
    if (state.config.paused) {
      plan.notes.push(`${aim}; the vault is paused: the long only shrinks`);
      return plan;
    }
    // The keeper's daily bucket (`GammaCore::use_bucket`).
    const cap = v.params.maxRebalanceUsd;
    const elapsed = BigInt(Math.max(0, state.now - v.rebalanceWindowStart));
    const used = max(0n, v.rebalanceWindowUsd - (cap * elapsed) / BigInt(REBALANCE_WINDOW_SECONDS));
    // Sales count in the bucket too, uncapped (`use_bucket`), so it can stand over the cap: no room, not negative room.
    let buy = min(diff, lotUsd === 0n || used >= cap ? 0n : (cap - used) / lotUsd);
    if (buy < diff) plan.notes.push(`the day's rebalance budget leaves room for ${buy} of ${diff} lots`);
    // Margin behind the larger long: Phoenix's effective collateral at `marginTargetBps` of the notional. When free idle
    // cannot fund that, the long is still bought as far as `marginFloorBps` backs: an unhedged rally costs more than a
    // thinner margin (Phoenix liquidates a long near 5%, after a fall of about half from 55%).
    const counted = capital(state);
    const freeIdle = typeof counted === "string" ? 0n : counted.free;
    const targetBps = max(bpsBig(s.marginTargetBps), v.params.marginBps);
    const floorBps = min(targetBps, max(bpsBig(s.marginFloorBps), v.params.marginBps));
    const need = (notional(current + buy, mark, v.tickSize) * targetBps) / BPS;
    let add = max(0n, need - perp.effective);
    if (add > 0n) {
      add = min(ceilDiv(add, 1_000_000n) * 1_000_000n, freeIdle);
      if (add > 0n && add < BigInt(s.minMarginMoveUsd) * 1_000_000n && perp.effective + add < need) add = 0n;
      const affordable = lotUsd === 0n ? 0n : ((perp.effective + add) * BPS) / floorBps / lotUsd;
      if (affordable - current < buy) {
        plan.notes.push(`${typeof counted === "string" ? counted : `free idle ${usd(freeIdle)}`} backs the long up to ${max(0n, affordable)} lots at ${Number(floorBps) / 100}% margin (target ${Number(targetBps) / 100}%)`);
        buy = max(0n, affordable - current);
      }
    }
    if (buy <= 0n) return plan;
    if (add > 0n) plan.actions.push({ kind: "moveMargin", intoPhoenix: true, amount: add, reason: `${usd(add)} into Phoenix so the long keeps ${Number(targetBps) / 100}% margin` });
    plan.actions.push({ kind: "hedge", buy: true, lots: buy, reason: `${aim}; buy ${buy}` });
    return plan;
  }
  // On target: release margin the long no longer needs. With no perp held, all of it, to the cent: the vault's value
  // counts what stays on Phoenix, and the withdrawal queue is paid from idle alone, so cents left there would keep the
  // last queued holder from ever being paid in full.
  if (current === 0n) {
    if (perp.withdrawable > 0n) plan.actions.push({ kind: "moveMargin", intoPhoenix: false, amount: perp.withdrawable, reason: `no perp held: all its margin, ${usd(perp.withdrawable)}, back to idle` });
    return plan;
  }
  const held = notional(current, mark, v.tickSize);
  const targetBps = max(bpsBig(s.marginTargetBps), v.params.marginBps);
  // Under the midpoint of the floor and the target (a long bought on thin margin, or one a fall has eaten into): back
  // toward the target from free idle, so the next fall does not find it at the floor.
  const floorBps = min(targetBps, max(bpsBig(s.marginFloorBps), v.params.marginBps));
  if (perp.effective * BPS * 2n < held * (floorBps + targetBps) && !state.config.paused) {
    const counted = capital(state);
    const freeIdle = typeof counted === "string" ? 0n : counted.free;
    const add = min(ceilDiv((held * targetBps) / BPS - perp.effective, 1_000_000n) * 1_000_000n, (freeIdle / 1_000_000n) * 1_000_000n);
    if (add >= BigInt(s.minMarginMoveUsd) * 1_000_000n) {
      plan.actions.push({ kind: "moveMargin", intoPhoenix: true, amount: add, reason: `the long's margin ${usd(perp.effective)} is under ${Number(floorBps + targetBps) / 200}% of its ${usd(held)}: ${usd(add)} into Phoenix toward ${Number(targetBps) / 100}%` });
    }
    return plan;
  }
  const release = min(perp.withdrawable, max(0n, perp.effective - (held * targetBps) / BPS));
  if (perp.effective * BPS > held * bpsBig(s.marginReleaseBps) && release >= BigInt(s.minMarginMoveUsd) * 1_000_000n) {
    const amount = (release / 1_000_000n) * 1_000_000n;
    if (amount > 0n) plan.actions.push({ kind: "moveMargin", intoPhoenix: false, amount, reason: `margin above ${s.marginReleaseBps / 100}% of the long: ${usd(amount)} back to idle` });
  }
  return plan;
}

/* 4. WRITE */

export interface Candidate {
  series: SeriesView;
  quote: OptionQuote;
  eval: WriteEval;
}

/**
 * The perp margin one call written ties up: its delta of perp at `marginTargetBps`, and never less than the margin its
 * hedge needs at `closeDelta` (the most delta the keeper holds a call at) at `marginFloorBps`. A rally raises the
 * hedge's delta, and so its margin, while the calls are still held: a book sized for today's delta alone runs out of
 * idle for its hedge in exactly that rally (the backtest's 2026-01-05, live-test/backtest.ts).
 */
export function hedgeMarginPerCall(spot: bigint, delta: number, marginBps: bigint, s: Pick<Strategy, "marginTargetBps" | "marginFloorBps" | "closeDelta" | "hedgeRatio">): bigint {
  const targetBps = max(bpsBig(s.marginTargetBps), marginBps);
  const floorBps = min(targetBps, max(bpsBig(s.marginFloorBps), marginBps));
  const now = (bpsOf(spot, targetBps) * BigInt(Math.round(Math.max(0, delta) * s.hedgeRatio * 1e6))) / CONTRACT;
  const atClose = (bpsOf(spot, floorBps) * BigInt(Math.round(Math.min(1, Math.max(0, s.closeDelta)) * s.hedgeRatio * 1e6))) / CONTRACT;
  return max(now, atClose);
}

/** Per contract, in USDC: the collateral (the vault's floor and the venue's initial requirement, the larger, plus the extra) and the hedge's margin. */
function perCallUsdc(state: VaultState, series: SeriesView, quote: OptionQuote, s: Strategy): { perCollateral: bigint; hedgeMargin: bigint } {
  const spot = state.spot!.usdc;
  const p = state.vault.params;
  const l = state.venue.limits;
  const venueFloor = fairValue(series, spot, state.now, l) + bpsOf(spot, l.shortInitialBps);
  const perCollateral = max(bpsOf(spot, p.callCollateralBps), venueFloor) + bpsOf(spot, bpsBig(s.collateralExtraBps));
  const hedgeMargin = hedgeMarginPerCall(spot, quote.delta, p.marginBps, s);
  return { perCollateral, hedgeMargin };
}

/**
 * The series the vault may write now, each weighed (`evaluateWrite`), those that pay first and the best return on
 * capital per day first among them. `amountGuess` is the order's rough size (Derive's base fee is per trade).
 */
export function candidates(state: VaultState, quotes: Quotes, s: Strategy, market: MarketContext, amountGuess: number, notes: string[] = []): Candidate[] {
  const spot = state.spot!.usdc;
  const p = state.vault.params;
  const l = state.venue.limits;
  const now = state.now;
  const held = new Set([...state.position.legs.map((leg) => leg.series.toBase58()), ...state.position.intents.map((i) => i.series.toBase58())]);
  const lo = spot + bpsOf(spot, p.minStrikeBps);
  const hi = spot + bpsOf(spot, p.maxStrikeBps);
  const out: Candidate[] = [];
  for (const series of state.series.values()) {
    const key = series.address.toBase58();
    if (!series.isCall || series.underlying !== state.vault.underlying || series.settled || !series.trading) continue;
    if (series.expiry > now + p.maxExpirySecs || now >= series.expiry - l.cutoffSecs - s.minHoursToCutoff * 3_600) continue;
    if (series.strike < lo || series.strike > hi) continue;
    if (!held.has(key) && held.size >= MAX_GAMMA_SERIES) continue;
    if (series.shortAmount >= series.maxOpenAmount) continue;
    const quote = quotes.get(key);
    const name = describeSeries(series);
    if (!quote) {
      notes.push(`${name}: no Derive quote`);
      continue;
    }
    if (!(quote.bid > 0) || !(quote.ask > 0)) {
      notes.push(`${name}: Derive's book is empty`);
      continue;
    }
    if (!Number.isFinite(quote.iv) || quote.iv < s.minIv) {
      notes.push(`${name}: IV ${(quote.iv * 100).toFixed(1)}% is under ${(s.minIv * 100).toFixed(0)}%`);
      continue;
    }
    if (!Number.isFinite(quote.delta) || quote.delta < s.minDelta || quote.delta > s.maxDelta) continue;
    const wide = ((quote.ask - quote.bid) / ((quote.ask + quote.bid) / 2)) * 100;
    if (wide > s.maxSpreadPct) {
      notes.push(`${name}: Derive's book is ${wide.toFixed(0)}% wide`);
      continue;
    }
    const sigma = sigmaTo(market, series.expiry, now, s);
    if (sigma === undefined) continue;
    const { perCollateral, hedgeMargin } = perCallUsdc(state, series, quote, s);
    const e = evaluateWrite(
      { quote, fees: feesOf(market, quote.name), expiry: series.expiry, now, spot: dollars(spot), sigma, collateral: dollars(perCollateral), hedgeMargin: dollars(hedgeMargin), venueSpread: dollars(l.spreadPerContract), amount: amountGuess },
      s,
    );
    out.push({ series, quote, eval: e });
  }
  const pays = (c: Candidate) => (c.eval.failures.length === 0 ? 1 : 0);
  return out.sort((a, b) => pays(b) - pays(a) || b.eval.rocPerDay - a.eval.rocPerDay);
}

/** The book's stress loss: each live leg's delta-hedged loss on a `gammaStressSigmas` day at its forecast, in dollars. */
function stressLoss(state: VaultState, quotes: Quotes, s: Strategy, market: MarketContext): number {
  if (!state.spot?.live) return 0;
  let total = 0;
  for (const { leg, series } of liveLegs(state)) {
    const quote = quotes.get(series.address.toBase58());
    const sigma = sigmaTo(market, series.expiry, state.now, s) ?? quote?.iv;
    if (quote && Number.isFinite(quote.gamma) && sigma !== undefined) total += gammaLoss(quote.gamma, dollars(state.spot.usdc), sigma, s.gammaStressSigmas) * dollars(leg.amount - leg.closing);
  }
  return total;
}

const dateOf = (expiry: number) => new Date(expiry * 1000).toISOString().slice(0, 10);

/**
 * The term structure's warning, if it gives one: the nearest expiry's ATM IV over the next one's by more than
 * `maxBps`. Implied volatility normally rises with time to expiry, or stays flat; when the near expiry prices more,
 * the market expects an event before it (a release, an unlock, a vote) that the realized volatility has not seen yet.
 */
export function backwardation(atm: Map<number, number>, now: number, maxBps: number): string | undefined {
  const term = [...atm.entries()].filter(([expiry, iv]) => expiry > now && Number.isFinite(iv)).sort((a, b) => a[0] - b[0]);
  if (term.length < 2 || !(term[0][1] > term[1][1] * (1 + maxBps / 10_000))) return undefined;
  return `the ${dateOf(term[0][0])} expiry's ATM IV ${pct(term[0][1])} is over the ${dateOf(term[1][0])} expiry's ${pct(term[1][1])} by more than ${maxBps / 100}%: the market prices a near event`;
}

/**
 * The calls a write may add that the perp can still be bought for today: the vault's rebalance bucket
 * (`max_rebalance_usd` a day, refilling linearly; sales count against it too, `GammaCore::use_bucket`), less the hedge
 * the book already lacks, over the new calls' delta of perp. Calls past it would wait unhedged until the bucket
 * refills: in a rally, naked short calls. Undefined when the write needs no hedge.
 */
function bucketRoomCalls(state: VaultState, quotes: Quotes, s: Strategy, delta: number): bigint | undefined {
  const spot = state.spot ? Number(state.spot.usdc) / 1e6 : 0;
  const perCall = Math.min(1, Math.max(0, delta)) * s.hedgeRatio * spot;
  if (!(perCall > 0) || !state.perp) return undefined;
  const v = state.vault;
  const cap = v.params.maxRebalanceUsd;
  const elapsed = BigInt(Math.max(0, state.now - v.rebalanceWindowStart));
  const used = max(0n, v.rebalanceWindowUsd - (cap * elapsed) / BigInt(REBALANCE_WINDOW_SECONDS));
  const room = cap > used ? Number(cap - used) / 1e6 : 0;
  const want = liveLegs(state)
    .filter(({ series }) => state.now < series.expiry)
    .reduce((total, { leg, series }) => {
      const quote = quotes.get(series.address.toBase58());
      const d = quote && Number.isFinite(quote.delta) ? Math.min(1, Math.max(0, quote.delta)) : s.fallbackDelta;
      return total + (Number(leg.amount - leg.closing) / 1e6) * d * s.hedgeRatio;
    }, 0);
  const lacking = Math.max(0, want - Number(state.perp.positionLots) / 10 ** v.baseLotDecimals) * spot;
  return BigInt(Math.floor((Math.max(0, room - lacking) / perCall) * 1e6));
}

/**
 * The calls a write may add whose hedge one day's rebalance budget (`max_rebalance_usd`) can still keep up with in a
 * rally: each call is held until its delta reaches `closeDelta`, so its hedge grows from its delta now to that line,
 * and the book's growth together, the new calls' with the calls held, has to fit in a day's buying. A book past it is
 * left short of its hedge in exactly the rally that runs it over, worst on the last day before an expiry, when delta
 * swings fastest (the backtest's largest gaps, at the $50,000 launch cap). Undefined when the write needs no hedge.
 */
function rallyRoomCalls(state: VaultState, quotes: Quotes, s: Strategy, delta: number): bigint | undefined {
  const spot = state.spot ? Number(state.spot.usdc) / 1e6 : 0;
  const line = Math.min(1, Math.max(0, s.closeDelta));
  const perCall = Math.max(0, line - Math.min(1, Math.max(0, delta))) * s.hedgeRatio * spot;
  if (!(perCall > 0) || !state.perp) return undefined;
  const growth = liveLegs(state)
    .filter(({ series }) => state.now < series.expiry)
    .reduce((total, { leg, series }) => {
      const quote = quotes.get(series.address.toBase58());
      const d = quote && Number.isFinite(quote.delta) ? Math.min(1, Math.max(0, quote.delta)) : s.fallbackDelta;
      return total + (Number(leg.amount - leg.closing) / 1e6) * Math.max(0, line - d) * s.hedgeRatio * spot;
    }, 0);
  const cap = Number(state.vault.params.maxRebalanceUsd) / 1e6;
  return BigInt(Math.floor((Math.max(0, cap - growth) / perCall) * 1e6));
}

export function planWrite(state: VaultState, quotes: Quotes, s: Strategy, market: MarketContext = NO_MARKET): Plan {
  const plan: Plan = { actions: [], notes: [] };
  const p = state.vault.params;
  const l = state.venue.limits;
  if (state.config.paused) return { actions: [], notes: ["the vault program is paused: no writes"] };
  if (l.openPaused) return { actions: [], notes: ["the venue has paused opens"] };
  if (s.pauseWrites) return { actions: [], notes: ["writes are paused (the strategy's pauseWrites)"] };
  if (s.windDown) return { actions: [], notes: ["winding down (the strategy's windDown): no writes"] };
  if (!state.spot?.live) return { actions: [], notes: ["the venue's spot is stale: no writes"] };
  const counted = capital(state);
  if (typeof counted === "string") return { actions: [], notes: [`no writes: ${counted}`] };
  if (state.position.intents.some((i) => i.kind === "openShort")) return { actions: [], notes: ["a write is resting on the venue: one at a time"] };
  if (state.position.intents.length >= MAX_INTENTS) return { actions: [], notes: ["the venue position's order slots are full"] };
  const room = p.maxCalls - counted.written - counted.writing;
  if (room <= 0n) return { actions: [], notes: [`${contracts(counted.written + counted.writing)} calls written: the vault's cap of ${contracts(p.maxCalls)}`] };

  // The market: a forecast, a calm regime, a term structure that prices no near event.
  if (typeof market.vol === "string") return { actions: [], notes: [`no writes without a volatility forecast: ${market.vol}`] };
  const calm = regime(market.vol, state.now, { stressRatio: s.stressRatio, jumpSigmas: s.jumpSigmas, maxCandleAgeSecs: s.maxCandleAgeSecs });
  const inverted = backwardation(market.atm, state.now, s.maxBackwardationBps);
  const unsafe = [...(calm.calm ? [] : calm.notes), ...(inverted ? [inverted] : [])];
  if (unsafe.length > 0 && !s.ignoreGates) return { actions: [], notes: unsafe.map((n) => `no writes: ${n}`) };
  plan.notes.push(...unsafe.map((n) => `ignored (ignoreGates): ${n}`));

  const spot = state.spot.usdc;
  const step = BigInt(Math.round(s.amountStep * 1e6));
  const least = BigInt(Math.round(s.minWrite * 1e6));
  const deployable = max(0n, counted.exit - counted.queueReserve - counted.idleReserve);
  // The order's rough size, for Derive's per-trade fee: the book at a third of a delta's margin per call.
  const rough = bpsOf(spot, p.callCollateralBps) + bpsOf(spot, max(bpsBig(s.marginTargetBps), p.marginBps)) / 3n;
  const roughGap = rough === 0n ? 0n : (((deployable * bpsBig(s.utilizationBps)) / BPS) * CONTRACT) / rough - counted.written - counted.writing;
  const amountGuess = Math.max(s.minWrite, dollars(roughGap));
  const weighed: string[] = [];
  const list = candidates(state, quotes, s, market, amountGuess, weighed);
  // The vault's premium floor (`min_premium_bps` of spot a call), against the bid after costs and the haircut: a call
  // under it cannot be written, so it gives way to the next.
  const floorPerCall = dollars(bpsOf(spot, p.minPremiumBps));
  const clearsFloor = (c: Candidate) => c.eval.netPremium * (1 - s.premiumHaircutBps / 10_000) >= floorPerCall;
  const pick = list.find(
    (c) => (c.eval.failures.length === 0 || s.ignoreGates) && clearsFloor(c) && (state.position.legs.some((leg) => leg.series.equals(c.series.address)) || state.position.legs.length < MAX_LEGS),
  );
  if (!pick) {
    plan.notes.push(...weighed);
    const best = list[0];
    if (best) {
      const fails = [...best.eval.failures];
      if (!clearsFloor(best)) fails.push(`its net premium $${(best.eval.netPremium * (1 - s.premiumHaircutBps / 10_000)).toFixed(2)} a call after the ${s.premiumHaircutBps / 100}% haircut is under the vault's floor of $${floorPerCall.toFixed(2)}`);
      if (fails.length === 0) fails.push(`the venue position's ${MAX_LEGS} leg slots are full`);
      plan.notes.push(`nothing pays: ${list.length} calls weighed; the best, ${describeSeries(best.series)} at ${(best.eval.rocPerDay * 100).toFixed(3)}% a day, fails: ${fails.join("; ")}`);
    }
    else plan.notes.push(`no series to write: none in the vault's strike band (${p.minStrikeBps / 100n}% to ${p.maxStrikeBps / 100n}% out of the money) within ${s.minDelta}..${s.maxDelta} delta with IV over ${(s.minIv * 100).toFixed(0)}%`);
    return plan;
  }
  const { series, quote, eval: e } = pick;
  if (e.failures.length > 0) plan.notes.push(`ignored (ignoreGates): ${describeSeries(series)} fails: ${e.failures.join("; ")}`);
  const { perCollateral, hedgeMargin } = perCallUsdc(state, series, quote, s);
  const perCall = perCollateral + hedgeMargin;

  // The book the vault's value supports, scaled by how much the bid pays over the forecast.
  const share = Math.min(1, Math.max(s.minSizeShareBps / 10_000, (e.volEdge - s.minVolEdge) / Math.max(1e-9, s.fullSizeVolEdge - s.minVolEdge)));
  const shareBps = BigInt(Math.round(share * 10_000));
  const book = ((((deployable * bpsBig(s.utilizationBps)) / BPS) * shareBps) / BPS) * CONTRACT / perCall;
  const gap = book - counted.written - counted.writing;
  if (gap < least || (counted.written + counted.writing > 0n && gap * BPS < book * bpsBig(s.writeBandBps))) {
    plan.notes.push(`${contracts(counted.written + counted.writing)} calls written of the ${contracts(book)} the vault's value supports at ${(share * 100).toFixed(0)}% size: within ${s.writeBandBps / 100}%`);
    return plan;
  }
  // The gamma budget: the book's stress loss with these calls stays under `maxGammaLossBps` of the vault's value.
  const budget = (dollars(counted.exit) * s.maxGammaLossBps) / 10_000;
  const used = stressLoss(state, quotes, s, market) + dollars(counted.writing) * e.stressLoss;
  const byGamma = e.stressLoss > 0 ? BigInt(Math.floor((Math.max(0, budget - used) / e.stressLoss) * 1e6)) : room;
  const byIdle = (counted.free * CONTRACT) / perCall;
  const byIntent = (l.maxIntentUsdc * CONTRACT) / perCollateral;
  const byBucket = bucketRoomCalls(state, quotes, s, quote.delta) ?? room;
  const byRally = rallyRoomCalls(state, quotes, s, quote.delta) ?? room;
  let amount = min(gap, room, byIdle, byIntent, byGamma, byBucket, byRally, series.maxOpenAmount - series.shortAmount);
  amount = (amount / step) * step;
  if (amount < least) {
    // Name the cap that binds: the first, in this order, that equals the amount left.
    const binding: [bigint, string][] = [
      [byGamma, `the gamma budget (${usd(BigInt(Math.round(used * 1e6)))} of ${usd(BigInt(Math.round(budget * 1e6)))} used on a ${s.gammaStressSigmas}σ day)`],
      [byIdle, `free idle ${usd(counted.free)}`],
      [byBucket, `the day's rebalance budget (${usd(state.vault.params.maxRebalanceUsd)} a day): no more calls than the perp can be bought for today`],
      [byRally, `a day's rebalance budget (${usd(state.vault.params.maxRebalanceUsd)}) against a rally: no more calls than it can hedge up to closeDelta ${s.closeDelta}`],
      [room, `the vault's max_calls (${contracts(counted.written + counted.writing)} of ${contracts(p.maxCalls)} written)`],
      [byIntent, `the venue's order cap (${usd(l.maxIntentUsdc)})`],
      [series.maxOpenAmount - series.shortAmount, "the series' open-interest cap"],
      [gap, "the book's target"],
    ];
    const why = (binding.find(([cap]) => (cap / step) * step === amount) ?? binding[1])[1];
    plan.notes.push(`${describeSeries(series)}: ${why} leaves room for ${contracts(amount)} calls, under the ${s.minWrite} minimum`);
    return plan;
  }
  const collateral = perContractUp(perCollateral, amount);
  const floor = perContract(bpsOf(spot, p.minPremiumBps), amount);
  const fee = deriveFee(feesOf(market, quote.name), quote.index > 0 ? quote.index : dollars(spot), quote.bid, dollars(amount));
  const proceeds = usdcDown((quote.bid * Number(amount)) / 1e6 - fee) - spread(l, amount);
  const minUsdc = (max(0n, proceeds) * (BPS - bpsBig(s.premiumHaircutBps))) / BPS;
  if (minUsdc < floor) {
    plan.notes.push(`${describeSeries(series)}: Derive's bid ${quote.bid} pays ${usd(minUsdc)} for ${contracts(amount)} calls after fees, under the vault's floor of ${usd(floor)}`);
    return plan;
  }
  const others = list.filter((c) => c !== pick && c.eval.failures.length === 0).length;
  plan.actions.push({
    kind: "write",
    series: series.address,
    amount,
    minUsdc,
    collateral,
    reason:
      `${describeSeries(series)} (${quote.name}): bid IV ${pct(e.bidIv)} against the forecast ${pct(e.sigma)}; ` +
      `per call $${e.netPremium.toFixed(2)} net premium, $${e.fair.toFixed(2)} expected payoff, $${e.hedgeCost.toFixed(2)} hedging: edge $${e.edge.toFixed(2)}, ` +
      `${(e.rocPerDay * 100).toFixed(3)}% a day on $${e.capital.toFixed(0)} (${pct(e.apr)} a year), delta ${e.delta.toFixed(2)}, theta/gamma ${e.thetaGamma.toFixed(2)}; ` +
      `${e.failures.length > 0 ? "the best return on capital, its gates ignored" : `the best of ${others + 1} that pay`}; write ${contracts(amount)} (${(share * 100).toFixed(0)}% size) for at least ${usd(minUsdc)}, ${usd(collateral)} behind them`,
  });
  return plan;
}

export function planPhase(phase: Phase, state: VaultState, quotes: Quotes, s: Strategy, market: MarketContext = NO_MARKET): Plan {
  switch (phase) {
    case "housekeeping":
      return planHousekeeping(state, s);
    case "defend":
      return planDefend(state, quotes, s, market);
    case "perp":
      return planPerp(state, quotes, s);
    case "write":
      return planWrite(state, quotes, s, market);
  }
}

/** The series a phase needs Derive's quotes for: the live legs, and for writes every series the vault may write. */
export function seriesToQuote(phase: Phase, state: VaultState): SeriesView[] {
  const legs = liveLegs(state).map((l) => l.series);
  if (phase !== "write") return phase === "housekeeping" ? [] : legs;
  const p = state.vault.params;
  const out = [...legs];
  for (const series of state.series.values()) {
    if (series.isCall && !series.settled && series.trading && series.expiry > state.now && series.expiry <= state.now + p.maxExpirySecs && !out.includes(series)) out.push(series);
  }
  return out;
}

/** The vault's book in greeks, from Derive's greeks for its legs and its perp. */
export function bookOf(state: VaultState, quotes: Quotes, s: Strategy, market: MarketContext): BookGreeks | string {
  if (!state.spot?.live) return "the venue's spot is stale";
  if (!state.perp) return `the perp is unreadable: ${state.perpError ?? "unknown"}`;
  const legs: BookLeg[] = [];
  for (const { leg, series } of liveLegs(state)) {
    if (state.now >= series.expiry) continue; // settled by the price at expiry: no greeks left
    const quote = quotes.get(series.address.toBase58());
    if (!quote) return `no Derive quote for ${describeSeries(series)}`;
    legs.push({ contracts: dollars(leg.amount), quote, sigma: sigmaTo(market, series.expiry, state.now, s) ?? quote.iv });
  }
  return bookGreeks(legs, Number(state.perp.positionLots) / 10 ** state.vault.baseLotDecimals, dollars(state.spot.usdc), s);
}

export function describeBook(b: BookGreeks): string {
  const money = (x: number) => `${x < 0 ? "-" : ""}$${Math.abs(x).toLocaleString("en-US", { maximumFractionDigits: 0 })}`;
  return `book: ${b.calls.toFixed(2)} calls short, delta ${b.netDelta.toFixed(3)} (${money(b.dollarDelta)}; calls ${(-b.callDelta).toFixed(3)}, perp ${b.perp.toFixed(3)}), gamma ${money(b.dollarGamma)} of delta per 1%, theta ${money(b.theta)} a day, vega ${money(b.vega)} a point, stress loss ${money(b.stressLoss)}`;
}
