/**
 * Vanna's options venue (`vanna_options`) as the keeper sees it: its accounts decoded into plain values, and its
 * pricing rules restated line for line from `programs/vanna_options/src/state.rs`, so the keeper sizes every order
 * the way the venue and the vault check it. Every amount is USDC or contracts in 6 decimals, as bigints.
 */
import { PublicKey } from "@solana/web3.js";

export const CONTRACT = 1_000_000n;
export const BPS = 10_000n;

const big = (value: any): bigint => BigInt(value.toString());
const num = (value: any): number => Number(value.toString());
const variant = (value: any): string => Object.keys(value)[0];

/** `Limits`: the venue's own rules. */
export interface Limits {
  openPaused: boolean;
  closePaused: boolean;
  intentTtlSecs: number;
  cutoffSecs: number;
  maxIntentUsdc: bigint;
  settlementBandBps: bigint;
  spreadPerContract: bigint;
  markTtlSecs: number;
  priceMaxAgeSecs: number;
  liquidationDiscountBps: bigint;
  shortInitialBps: bigint;
  shortMaintenanceBps: bigint;
}

export interface VenueView {
  operator: PublicKey;
  usdcMint: PublicKey;
  escrow: PublicKey;
  buffer: PublicKey;
  limits: Limits;
  underlyings: { feedId: Buffer; maxConfidenceBps: bigint; listed: boolean }[];
}

export interface SeriesView {
  address: PublicKey;
  underlying: number;
  isCall: boolean;
  expiry: number;
  strike: bigint;
  trading: boolean;
  maxOpenAmount: bigint;
  settled: boolean;
  settlementPrice: bigint;
  shortAmount: bigint;
  mark: bigint;
  markedAt: number;
}

export interface LegView {
  series: PublicKey;
  short: boolean;
  amount: bigint;
  closing: bigint;
  collateral: bigint;
}

export type IntentKind = "none" | "open" | "close" | "openShort" | "closeShort";

export interface IntentView {
  id: bigint;
  kind: IntentKind;
  series: PublicKey;
  amount: bigint;
  limit: bigint;
  escrowed: bigint;
  createdAt: number;
  reserved: bigint;
  expiresAt: number;
  cancelRequested: boolean;
}

export interface PositionView {
  margin: PublicKey;
  legs: LegView[];
  intents: IntentView[];
}

/* DECODED FROM THE VENUE'S IDL (anchor's camelCase) */

export function venueView(raw: any): VenueView {
  const l = raw.limits;
  return {
    operator: raw.operator,
    usdcMint: raw.usdcMint,
    escrow: raw.escrow,
    buffer: raw.buffer,
    limits: {
      openPaused: l.openPaused,
      closePaused: l.closePaused,
      intentTtlSecs: num(l.intentTtlSecs),
      cutoffSecs: num(l.cutoffSecs),
      maxIntentUsdc: big(l.maxIntentUsdc),
      settlementBandBps: big(l.settlementBandBps),
      spreadPerContract: big(l.spreadPerContract),
      markTtlSecs: num(l.markTtlSecs),
      priceMaxAgeSecs: num(l.priceMaxAgeSecs),
      liquidationDiscountBps: big(l.liquidationDiscountBps),
      shortInitialBps: big(l.shortInitialBps),
      shortMaintenanceBps: big(l.shortMaintenanceBps),
    },
    underlyings: raw.underlyings.map((u: any) => ({ feedId: Buffer.from(u.feedId), maxConfidenceBps: big(u.maxConfidenceBps), listed: u.listed })),
  };
}

export function seriesView(address: PublicKey, raw: any): SeriesView {
  return {
    address,
    underlying: num(raw.underlying),
    isCall: raw.isCall,
    expiry: num(raw.expiry),
    strike: big(raw.strike),
    trading: raw.trading,
    maxOpenAmount: big(raw.maxOpenAmount),
    settled: raw.settled,
    settlementPrice: big(raw.settlementPrice),
    shortAmount: big(raw.shortAmount),
    mark: big(raw.mark),
    markedAt: num(raw.markedAt),
  };
}

export function positionView(raw: any): PositionView {
  return {
    margin: raw.margin,
    legs: raw.legs
      .map((leg: any) => ({ series: leg.series, short: variant(leg.side) === "short", amount: big(leg.amount), closing: big(leg.closing), collateral: big(leg.collateral) }))
      .filter((leg: LegView) => leg.amount > 0n || leg.closing > 0n),
    intents: raw.intents
      .map((i: any) => ({
        id: big(i.id),
        kind: variant(i.kind) as IntentKind,
        series: i.series,
        amount: big(i.amount),
        limit: big(i.limit),
        escrowed: big(i.escrowed),
        createdAt: num(i.createdAt),
        reserved: big(i.reserved),
        expiresAt: num(i.expiresAt),
        cancelRequested: i.cancelRequested,
      }))
      .filter((i: IntentView) => i.kind !== "none"),
  };
}

/* THE VENUE'S ARITHMETIC (`state.rs`), ROUNDED AS IT ROUNDS */

const min = (a: bigint, b: bigint) => (a < b ? a : b);
const max = (a: bigint, b: bigint) => (a > b ? a : b);
const ceilDiv = (a: bigint, b: bigint) => (a + b - 1n) / b;

export const bpsOf = (value: bigint, bps: bigint | number) => (value * BigInt(bps)) / BPS;
export const perContract = (price: bigint, amount: bigint) => (price * amount) / CONTRACT;
export const perContractUp = (price: bigint, amount: bigint) => ceilDiv(price * amount, CONTRACT);

/** `total * part / whole`, rounded down: the share of a leg's collateral behind `part` of `whole` contracts. */
export function proRata(total: bigint, part: bigint, whole: bigint): bigint {
  if (whole === 0n || part > whole) throw new Error("pro_rata out of range");
  return (total * part) / whole;
}

export const timeValueCapBps = (l: Limits) => max(0n, l.shortInitialBps - l.shortMaintenanceBps);
export const spread = (l: Limits, amount: bigint) => ceilDiv(l.spreadPerContract * amount, CONTRACT);

export const intrinsic = (s: SeriesView, price: bigint) => (s.isCall ? max(0n, price - s.strike) : max(0n, s.strike - price));
const ceiling = (s: SeriesView, spot: bigint) => (s.isCall ? spot : s.strike);

/** The most one contract can be worth to the venue at `spot`. */
export const valueCap = (s: SeriesView, spot: bigint, l: Limits) => min(intrinsic(s, spot) + bpsOf(spot, timeValueCapBps(l)), ceiling(s, spot));

/** The operator's mark while it is fresh, cut to the value cap. */
export function freshMark(s: SeriesView, spot: bigint, now: number, l: Limits): bigint | undefined {
  const fresh = s.mark > 0n && now < s.expiry && now - s.markedAt <= l.markTtlSecs;
  return fresh ? min(s.mark, valueCap(s, spot, l)) : undefined;
}

/** What buying a written contract back costs at the venue's liquidation price (`Series::short_cost`). */
export function shortCost(s: SeriesView, spot: bigint, now: number, l: Limits): bigint {
  if (s.settled) return intrinsic(s, s.settlementPrice);
  const i = intrinsic(s, spot);
  const mark = freshMark(s, spot, now, l);
  const fair = now >= s.expiry ? i + bpsOf(spot, l.settlementBandBps) : mark !== undefined ? max(mark, i) : i + bpsOf(spot, l.shortMaintenanceBps);
  return min(fair + bpsOf(fair, l.liquidationDiscountBps), ceiling(s, spot));
}

/** USDC a written leg of `amount` must hold at `bps` (`Series::required_collateral`). */
export function requiredCollateral(s: SeriesView, spot: bigint, now: number, l: Limits, bps: bigint, amount: bigint): bigint {
  if (!s.isCall) return perContractUp(s.strike, amount);
  const fair = max(freshMark(s, spot, now, l) ?? 0n, intrinsic(s, spot));
  return perContract(fair + bpsOf(spot, bps), amount);
}

/** The USDC behind a written leg: its collateral and what pending buy-backs set aside (the vault's `options::backing`). */
export function backing(position: PositionView, leg: LegView): bigint {
  return position.intents.filter((i) => i.kind === "closeShort" && i.series.equals(leg.series)).reduce((total, i) => total + i.reserved, leg.collateral);
}

export const fairValue = (s: SeriesView, spot: bigint, now: number, l: Limits) => max(freshMark(s, spot, now, l) ?? 0n, intrinsic(s, spot));

/* THE VAULT'S VALUATION OF ITS POSITION (`options::value_position`) */

export interface OptionsBook {
  exitValue: bigint;
  entryValue: bigint;
  /** Calls written and not settled; calls being written. */
  written: bigint;
  writing: bigint;
  /** Every series the position has a leg or an order in. */
  series: string[];
  /** Why the vault cannot value itself now (a leg with no fresh mark, or expired and not settled), if so. */
  stale?: string;
}

export function valuePosition(position: PositionView, series: Map<string, SeriesView>, spot: bigint, now: number, l: Limits): OptionsBook {
  const book: OptionsBook = { exitValue: 0n, entryValue: 0n, written: 0n, writing: 0n, series: [] };
  const note = (key: PublicKey) => {
    if (!book.series.includes(key.toBase58())) book.series.push(key.toBase58());
  };
  let assets = 0n;
  let exitCost = 0n;
  let entryCost = 0n;
  for (const leg of position.legs) {
    note(leg.series);
    const s = series.get(leg.series.toBase58());
    if (!s) {
      book.stale ??= `series ${leg.series.toBase58()} is not readable`;
      continue;
    }
    let exit: bigint;
    let entry: bigint;
    if (s.settled) {
      exit = entry = intrinsic(s, s.settlementPrice);
    } else {
      const mark = freshMark(s, spot, now, l);
      if (now >= s.expiry) book.stale ??= `series ${s.address.toBase58()} expired and waits for settlement`;
      else if (mark === undefined) book.stale ??= `series ${s.address.toBase58()} has no fresh mark`;
      book.written += leg.amount;
      exit = shortCost(s, spot, now, l);
      entry = max(mark ?? 0n, intrinsic(s, spot));
    }
    const behind = backing(position, leg);
    assets += leg.collateral;
    exitCost += min(perContract(exit, leg.amount), behind);
    entryCost += min(perContract(entry, leg.amount), behind);
  }
  for (const intent of position.intents) {
    note(intent.series);
    assets += intent.escrowed + intent.reserved;
    if (intent.kind === "openShort") book.writing += intent.amount;
  }
  book.exitValue = assets - exitCost;
  book.entryValue = assets - entryCost;
  return book;
}

/** A venue series' address (`Series::address`). */
export function seriesAddress(program: PublicKey, underlying: number, isCall: boolean, expiry: number, strike: bigint): PublicKey {
  const e = Buffer.alloc(8);
  e.writeBigInt64LE(BigInt(expiry));
  const k = Buffer.alloc(8);
  k.writeBigUInt64LE(strike);
  return PublicKey.findProgramAddressSync([Buffer.from("series"), Buffer.from([underlying]), Buffer.from([isCall ? 1 : 0]), e, k], program)[0];
}
