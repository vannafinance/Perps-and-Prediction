/**
 * The short gamma strategy: what the keeper does with a gamma vault, decided from the chain (`VaultState`) and
 * Derive's quotes, as pure functions. Each returns actions with their reasons, and notes on what it left alone.
 *
 * Four phases run in order, each on a fresh read of the chain:
 * 1. housekeeping: settle legs whose series settled (their collateral comes back to idle), cancel orders the venue's
 *    operator left resting, pay the withdrawal queue;
 * 2. defend: top up a written call's collateral before a rally takes it under the venue's maintenance line, and buy
 *    calls back when they turn dangerous (delta past `closeDelta`) or are nearly worthless with days to run (take the
 *    profit, free the collateral to write again);
 * 3. perp: hold the long perp at the calls' delta (`hedgeRatio` of Σ delta × calls), never growing it for calls being
 *    bought back, moving USDC into Phoenix first to keep `marginTargetBps` behind it, and back out when it holds far
 *    more;
 * 4. write: sell calls at about `targetDelta`, when Derive's IV is worth selling and its book is tight enough, toward a
 *    book of `utilizationBps` of the vault's value (each call's collateral and its hedge's margin), within free USDC and
 *    the caps.
 *
 * Every amount is sized to pass the checks the vault and the venue make on chain (the same arithmetic, `venue.ts`):
 * the strike band, the expiry, `max_calls`, the series cap, the collateral floors, the premium floor, the idle reserve
 * and the queue's cash, the buy-back band and the collateral behind a call, the perp's cap at the calls written, the
 * daily rebalance bucket and the margin floor. The chain checks them again whatever the keeper sends.
 */
import { PublicKey } from "@solana/web3.js";
import { OptionQuote } from "./market";
import { contractsToLots, notional } from "./phoenix";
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

/** Restated from the programs (`tests` pin them to the source): series a vault may hold, and a position's slots. */
export const MAX_GAMMA_SERIES = 2;
export const MAX_INTENTS = 4;
export const MAX_LEGS = 8;
export const REBALANCE_WINDOW_SECONDS = 86_400;

export interface Strategy {
  /** The call to write: Derive's delta closest to `targetDelta`, within `minDelta`..`maxDelta`. */
  targetDelta: number;
  minDelta: number;
  maxDelta: number;
  /** No calls are written below this implied volatility: the premium does not pay for the risk. */
  minIv: number;
  /** Nor into a book wider than this, (ask - bid) / mid, in percent. */
  maxSpreadPct: number;
  /** Nor in a series this close to the venue's trading cutoff. */
  minHoursToCutoff: number;
  /** The share of the vault's deployable value (its exit value less the idle reserve and the queue's cash) the calls
   * written may tie up, collateral and the hedge's margin together, in bps. */
  utilizationBps: number;
  /** More calls are written once the book is this far under that target, in bps of it: no slivers every tick. */
  writeBandBps: number;
  /** Contracts per order step and the least worth an order (Derive's amount step and minimum). */
  amountStep: number;
  minWrite: number;
  /** `min_usdc` is Derive's bid for the calls less this (Derive's fee and the move until the operator fills). */
  premiumHaircutBps: number;
  /** Collateral posted above the larger of the vault's and the venue's requirement, in bps of spot. */
  collateralExtraBps: number;
  /**
   * Buy calls back once Derive's delta reaches this. The hedge already holds the call's delta in perp, so a buy-back
   * at 0.65 pays the call's time value, Derive's ask and its fee for little; at 0.9 the call is mostly intrinsic value,
   * which the hedge has earned back (vanna-gamma-keeper's live-test/backtest.ts, six asset-years).
   */
  closeDelta: number;
  /** Buy calls back once their mark is under this, in bps of spot, while `takeProfitMinHours` remain. */
  takeProfitBps: number;
  takeProfitMinHours: number;
  /** Top up a call's collateral once it holds less than maintenance plus this, in bps of spot per contract. */
  collateralBufferBps: number;
  /** The perp long held, as a share of Σ delta × calls (1 is delta neutral). */
  hedgeRatio: number;
  /** The delta assumed for a call Derive has no quote for. */
  fallbackDelta: number;
  /** The perp is traded once it is this far from target (bps of the larger of the two), and by at least `minHedgeLots`. */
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
  /** Order life on the venue (0: the venue's default), and when a resting order is cancelled. */
  orderTtlSecs: number;
  cancelAfterSecs: number;
}

export const DEFAULT_STRATEGY: Strategy = {
  targetDelta: 0.3,
  minDelta: 0.15,
  maxDelta: 0.4,
  minIv: 0.35,
  maxSpreadPct: 30,
  minHoursToCutoff: 24,
  utilizationBps: 9_000,
  writeBandBps: 1_000,
  amountStep: 0.01,
  minWrite: 0.1,
  premiumHaircutBps: 300,
  collateralExtraBps: 50,
  closeDelta: 0.9,
  takeProfitBps: 3,
  takeProfitMinHours: 48,
  collateralBufferBps: 500,
  hedgeRatio: 1,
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

export function planDefend(state: VaultState, quotes: Quotes, s: Strategy): Plan {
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

    // Buy back: too close to the money, or worth almost nothing with days left.
    let trigger: string | undefined;
    if (delta !== undefined && delta >= s.closeDelta) trigger = `Derive's delta ${delta.toFixed(2)} reached ${s.closeDelta}`;
    else if (mark !== undefined && mark <= bpsOf(spot, bpsBig(s.takeProfitBps)) && hoursLeft >= s.takeProfitMinHours) {
      trigger = `the mark ${usd(mark)} is under ${s.takeProfitBps} bps of spot with ${Math.floor(hoursLeft)}h left: take the profit, free the collateral`;
    }
    let covering = false;
    if (trigger && !tradable) plan.notes.push(`${name}: ${trigger}, but the venue's cutoff has passed (it settles at expiry)`);
    else if (trigger && mark === undefined) plan.notes.push(`${name}: ${trigger}, but the venue has no fresh mark to buy it back against`);
    else if (trigger) {
      // The vault's band above the venue's mark, and the collateral behind these calls (`gamma_cover_calls`).
      const per = min(fair + bpsOf(fair, state.vault.params.optionBandBps), valueCap(series, spot, l));
      const band = perContract(per, free) + spread(l, free);
      const behind = proRata(leg.collateral, free, free);
      const maxUsdc = min(band, behind, l.maxIntentUsdc);
      const ask = quote && quote.ask > 0 ? usdcUp(quote.ask * Number(free) / 1e6) + spread(l, free) : undefined;
      if (ask !== undefined && ask > maxUsdc) {
        plan.notes.push(`${name}: ${trigger}, but buying back costs ${usd(ask)} on Derive, more than the vault may pay (${usd(maxUsdc)}: its band ${usd(band)}, the collateral ${usd(behind)}); it settles or is liquidated for at most its collateral`);
      } else {
        plan.actions.push({ kind: "cover", series: series.address, amount: free, maxUsdc, reason: `${name}: ${trigger}; buy back ${contracts(free)} for at most ${usd(maxUsdc)}${ask !== undefined ? ` (Derive's ask ${usd(ask)})` : ""}` });
        covering = true;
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
    const amount = min(target - leg.collateral, idle);
    if (amount <= 0n) {
      plan.notes.push(`${name}: its collateral ${usd(leg.collateral)} is under ${usd(line)} and no idle USDC is free to add`);
      continue;
    }
    idle -= amount;
    plan.actions.push({
      kind: "addCollateral",
      series: series.address,
      amount,
      reason: `${name}: collateral ${usd(leg.collateral)} is under maintenance plus ${s.collateralBufferBps} bps (${usd(line)}); add ${usd(amount)} back to the venue's initial level`,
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
}

/** The series the vault may write now, by the vault's caps and the venue's rules, with a usable Derive quote. */
export function candidates(state: VaultState, quotes: Quotes, s: Strategy, notes: string[] = []): Candidate[] {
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
    out.push({ series, quote });
  }
  // Closest to the target delta; a series already held first on a tie (no new series slot used).
  return out.sort((a, b) => Math.abs(a.quote.delta - s.targetDelta) - Math.abs(b.quote.delta - s.targetDelta) || Number(held.has(b.series.address.toBase58())) - Number(held.has(a.series.address.toBase58())));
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

export function planWrite(state: VaultState, quotes: Quotes, s: Strategy): Plan {
  const plan: Plan = { actions: [], notes: [] };
  const p = state.vault.params;
  const l = state.venue.limits;
  if (state.config.paused) return { actions: [], notes: ["the vault program is paused: no writes"] };
  if (l.openPaused) return { actions: [], notes: ["the venue has paused opens"] };
  if (!state.spot?.live) return { actions: [], notes: ["the venue's spot is stale: no writes"] };
  const counted = capital(state);
  if (typeof counted === "string") return { actions: [], notes: [`no writes: ${counted}`] };
  if (state.position.intents.some((i) => i.kind === "openShort")) return { actions: [], notes: ["a write is resting on the venue: one at a time"] };
  if (state.position.intents.length >= MAX_INTENTS) return { actions: [], notes: ["the venue position's order slots are full"] };
  const room = p.maxCalls - counted.written - counted.writing;
  if (room <= 0n) return { actions: [], notes: [`${contracts(counted.written + counted.writing)} calls written: the vault's cap of ${contracts(p.maxCalls)}`] };

  const spot = state.spot.usdc;
  const list = candidates(state, quotes, s, plan.notes);
  const pick = list.find(({ series }) => state.position.legs.some((leg) => leg.series.equals(series.address)) || state.position.legs.length < MAX_LEGS);
  if (!pick) {
    plan.notes.push(`no series to write: none in the vault's strike band (${p.minStrikeBps / 100n}% to ${p.maxStrikeBps / 100n}% out of the money) within ${s.minDelta}..${s.maxDelta} delta with IV over ${(s.minIv * 100).toFixed(0)}%`);
    return plan;
  }
  const { series, quote } = pick;
  // Collateral per contract: the vault's `call_collateral_bps` of spot and the venue's initial requirement, the larger.
  const venueFloor = fairValue(series, spot, state.now, l) + bpsOf(spot, l.shortInitialBps);
  const perCollateral = max(bpsOf(spot, p.callCollateralBps), venueFloor) + bpsOf(spot, bpsBig(s.collateralExtraBps));
  // Each call written also needs the hedge's margin: its delta of perp at `marginTargetBps`, and never less than its
  // hedge at `closeDelta` (the most delta a call is held at) at `marginFloorBps`, so a rally cannot starve the hedge.
  const targetBps = max(bpsBig(s.marginTargetBps), p.marginBps);
  const floorBps = min(targetBps, max(bpsBig(s.marginFloorBps), p.marginBps));
  const hedgeMargin = max(
    (bpsOf(spot, targetBps) * BigInt(Math.round(Math.max(0, quote.delta) * s.hedgeRatio * 1e6))) / CONTRACT,
    (bpsOf(spot, floorBps) * BigInt(Math.round(Math.min(1, Math.max(0, s.closeDelta)) * s.hedgeRatio * 1e6))) / CONTRACT,
  );
  const perCall = perCollateral + hedgeMargin;
  // The book the vault's value supports, and what is missing from it.
  const deployable = max(0n, counted.exit - counted.queueReserve - counted.idleReserve);
  const book = ((deployable * bpsBig(s.utilizationBps)) / BPS) * CONTRACT / perCall;
  const gap = book - counted.written - counted.writing;
  const step = BigInt(Math.round(s.amountStep * 1e6));
  const least = BigInt(Math.round(s.minWrite * 1e6));
  if (gap < least || (counted.written + counted.writing > 0n && gap * BPS < book * bpsBig(s.writeBandBps))) {
    plan.notes.push(`${contracts(counted.written + counted.writing)} calls written of the ${contracts(book)} the vault's value supports: within ${s.writeBandBps / 100}%`);
    return plan;
  }
  const byIdle = (counted.free * CONTRACT) / perCall;
  const byIntent = (l.maxIntentUsdc * CONTRACT) / perCollateral;
  const byBucket = bucketRoomCalls(state, quotes, s, quote.delta) ?? room;
  const byRally = rallyRoomCalls(state, quotes, s, quote.delta) ?? room;
  let amount = min(gap, room, byIdle, byIntent, byBucket, byRally, series.maxOpenAmount - series.shortAmount);
  amount = (amount / step) * step;
  if (amount < least) {
    // Name the cap that binds: the first, in this order, that equals the amount left.
    const binding: [bigint, string][] = [
      [byIdle, `free idle ${usd(counted.free)}`],
      [byBucket, `the day's rebalance budget (${usd(state.vault.params.maxRebalanceUsd)} a day): no more calls than the perp can be bought for today`],
      [byRally, `a day's rebalance budget (${usd(state.vault.params.maxRebalanceUsd)}) against a rally: no more calls than it can hedge up to closeDelta ${s.closeDelta}`],
      [room, `the vault's max_calls (${contracts(counted.written + counted.writing)} of ${contracts(p.maxCalls)} written)`],
      [byIntent, `the venue's order cap (${usd(l.maxIntentUsdc)})`],
      [series.maxOpenAmount - series.shortAmount, "the series' open-interest cap"],
      [gap, "the book's target"],
    ];
    const why = (binding.find(([cap]) => (cap / step) * step === amount) ?? binding[0])[1];
    plan.notes.push(`${describeSeries(series)}: ${why} leaves room for ${contracts(amount)} calls, under the ${s.minWrite} minimum`);
    return plan;
  }
  const collateral = perContractUp(perCollateral, amount);
  const floor = perContract(bpsOf(spot, p.minPremiumBps), amount);
  const proceeds = usdcDown((quote.bid * Number(amount)) / 1e6) - spread(l, amount);
  const minUsdc = (max(0n, proceeds) * (BPS - bpsBig(s.premiumHaircutBps))) / BPS;
  if (minUsdc < floor) {
    plan.notes.push(`${describeSeries(series)}: Derive's bid ${quote.bid} pays ${usd(minUsdc)} for ${contracts(amount)} calls, under the vault's floor of ${usd(floor)}`);
    return plan;
  }
  plan.actions.push({
    kind: "write",
    series: series.address,
    amount,
    minUsdc,
    collateral,
    reason: `${describeSeries(series)} (${quote.name}): delta ${quote.delta.toFixed(2)}, IV ${(quote.iv * 100).toFixed(1)}%, bid ${quote.bid}; write ${contracts(amount)} for at least ${usd(minUsdc)}, ${usd(collateral)} behind them`,
  });
  return plan;
}

export function planPhase(phase: Phase, state: VaultState, quotes: Quotes, s: Strategy): Plan {
  switch (phase) {
    case "housekeeping":
      return planHousekeeping(state, s);
    case "defend":
      return planDefend(state, quotes, s);
    case "perp":
      return planPerp(state, quotes, s);
    case "write":
      return planWrite(state, quotes, s);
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
