/**
 * Builders for a synthetic `VaultState`, for table-driven tests of the strategy's pure functions.
 *
 * The default is an ETH gamma vault at $3,500 with the launch caps (`scripts/config/gamma-vaults.json`), the fork's
 * venue limits (`scripts/src/fork/options-venue.ts` `FORK_LIMITS`) and Phoenix's ETH market (3 base lot decimals,
 * tick size 10): $100,000 idle, 100,000 shares, no legs, no orders, no perp. Every builder takes overrides.
 * Amounts are 6-decimal bigints: 1_000_000n is one contract or one dollar.
 */
import { PublicKey } from "@solana/web3.js";
import { DEFAULT_FEES, Fees, instrumentName, OptionQuote } from "../src/derive";
import { black76, YEAR_SECS } from "../src/greeks";
import { PerpView } from "../src/phoenix";
import { GammaParamsView, GammaVaultView, ProgramConfigView, Spot, VaultState, WithdrawalRequestView } from "../src/state";
import { DEFAULT_STRATEGY, MarketContext, Quotes, Strategy } from "../src/strategy";
import { IntentKind, IntentView, LegView, Limits, SeriesView, VenueView } from "../src/venue";
import { VolView } from "../src/vol";

export const NOW = 1_800_000_000;
export const HOUR = 3_600;
export const DAY = 86_400;
export const SPOT_USD = 3_500;

/** Dollars or contracts in 6 decimals. */
export const usdc = (dollars: number) => BigInt(Math.round(dollars * 1e6));
export const qty = (contracts: number) => BigInt(Math.round(contracts * 1e6));
export const SPOT = usdc(SPOT_USD);

/** Deterministic keys: the n-th key is 32 bytes of a counter. */
let keyCounter = 0;
export function nextKey(): PublicKey {
  keyCounter++;
  const bytes = Buffer.alloc(32);
  bytes.writeUInt32BE(keyCounter, 28);
  bytes[0] = 7;
  return new PublicKey(bytes);
}

/** Phoenix's ETH market (`phoenix.rs`): 0.001 ETH a lot, $0.01 a whole ETH a tick. */
export const ETH_MARKET = { baseLotDecimals: 3, tickSize: 10n };
/** Mark ticks for a price in dollars on the ETH market. */
export const ticksFor = (dollars: number) => BigInt(Math.round((dollars * 1e6) / (Number(ETH_MARKET.tickSize) * 10 ** ETH_MARKET.baseLotDecimals)));
/** Base lots in contracts (6 dp). */
export const lotsOf = (contracts: number) => BigInt(Math.round(contracts * 10 ** ETH_MARKET.baseLotDecimals));

/** The ETH launch caps. */
export const LAUNCH_PARAMS: GammaParamsView = {
  maxCalls: qty(70),
  callCollateralBps: 4_000n,
  minStrikeBps: 500n,
  maxStrikeBps: 2_500n,
  maxExpirySecs: 691_200,
  minPremiumBps: 25n,
  optionBandBps: 500n,
  minIdleBps: 1_000n,
  maxDepositUsd: usdc(100_000),
  maxNavUsd: usdc(250_000),
  keeperBandBps: 20n,
  maxRebalanceUsd: usdc(50_000),
  marginBps: 5_000n,
  depositsOpen: true,
};

/** The venue's limits on the fork (`FORK_LIMITS`). */
export const FORK_LIMITS: Limits = {
  openPaused: false,
  closePaused: false,
  intentTtlSecs: 60,
  cutoffSecs: 3_600,
  maxIntentUsdc: usdc(100_000),
  settlementBandBps: 200n,
  spreadPerContract: usdc(0.2),
  markTtlSecs: 120,
  priceMaxAgeSecs: 120,
  liquidationDiscountBps: 1_000n,
  shortInitialBps: 2_500n,
  shortMaintenanceBps: 1_500n,
};

/** A call's Black-76 value in USDC (6 dp), at `iv`, `secs` from expiry. */
export function modelMark(strikeUsd: number, secs: number, spotUsd = SPOT_USD, iv = 0.6): bigint {
  return usdc(black76(spotUsd, strikeUsd, iv, Math.max(0, secs) / YEAR_SECS).value);
}

export interface SeriesOpts {
  strike?: number;
  expiresIn?: number;
  now?: number;
  spot?: number;
  iv?: number;
  address?: PublicKey;
  underlying?: number;
  isCall?: boolean;
  trading?: boolean;
  maxOpenAmount?: bigint;
  settled?: boolean;
  settlementPrice?: bigint;
  shortAmount?: bigint;
  /** Defaults to Black-76 at `iv` (60%) and `spot`, posted at `now`. */
  mark?: bigint;
  markedAt?: number;
}

/** A venue series: by default a $3,700 ETH call 7 days out, marked now at 60%. */
export function makeSeries(o: SeriesOpts = {}): SeriesView {
  const now = o.now ?? NOW;
  const strike = o.strike ?? 3_700;
  const expiresIn = o.expiresIn ?? 7 * DAY;
  return {
    address: o.address ?? nextKey(),
    underlying: o.underlying ?? 0,
    isCall: o.isCall ?? true,
    expiry: now + expiresIn,
    strike: usdc(strike),
    trading: o.trading ?? true,
    maxOpenAmount: o.maxOpenAmount ?? qty(1_000),
    settled: o.settled ?? false,
    settlementPrice: o.settlementPrice ?? 0n,
    shortAmount: o.shortAmount ?? 0n,
    mark: o.mark ?? modelMark(strike, expiresIn, o.spot ?? SPOT_USD, o.iv ?? 0.6),
    markedAt: o.markedAt ?? now,
  };
}

/** Collateral a written call holds at the launch caps: 40% of spot plus the 0.5% extra (`perCallUsdc`). */
export const launchCollateral = (contracts: bigint, spot = SPOT) => (contracts * ((spot * 4_050n) / 10_000n)) / 1_000_000n;

export interface LegOpts {
  amount?: bigint;
  closing?: bigint;
  collateral?: bigint;
  short?: boolean;
}

/** A written leg: by default 10 calls with the launch collateral behind them. */
export function makeLeg(series: SeriesView, o: LegOpts = {}): LegView {
  const amount = o.amount ?? qty(10);
  return { series: series.address, short: o.short ?? true, amount, closing: o.closing ?? 0n, collateral: o.collateral ?? launchCollateral(amount) };
}

let intentIds = 0n;
export interface IntentOpts {
  id?: bigint;
  kind?: IntentKind;
  amount?: bigint;
  limit?: bigint;
  escrowed?: bigint;
  createdAt?: number;
  reserved?: bigint;
  expiresAt?: number;
  cancelRequested?: boolean;
}

/** An order on the venue: by default a write of 1 call, made now, alive for a minute. */
export function makeIntent(series: SeriesView, o: IntentOpts = {}): IntentView {
  const createdAt = o.createdAt ?? NOW;
  return {
    id: o.id ?? ++intentIds,
    kind: o.kind ?? "openShort",
    series: series.address,
    amount: o.amount ?? qty(1),
    limit: o.limit ?? 0n,
    escrowed: o.escrowed ?? 0n,
    createdAt,
    reserved: o.reserved ?? 0n,
    expiresAt: o.expiresAt ?? createdAt + 60,
    cancelRequested: o.cancelRequested ?? false,
  };
}

/** The vault's Phoenix account: by default no position, nothing in margin, ETH at $3,500. */
export function makePerp(o: Partial<PerpView> = {}): PerpView {
  return { positionLots: 0n, markTicks: ticksFor(SPOT_USD), equity: 0n, effective: 0n, withdrawable: 0n, ...o };
}

/** A queued withdrawal: by default 1,000 shares, an hour ago. */
export function makeRequest(o: Partial<WithdrawalRequestView> = {}): WithdrawalRequestView {
  return { address: nextKey(), user: nextKey(), shares: qty(1_000), requestedAt: NOW - HOUR, ...o };
}

export interface StateOpts {
  now?: number;
  /** Spot in USDC; `null` for no readable feed. */
  spot?: bigint | null;
  spotLive?: boolean;
  idle?: bigint;
  supply?: bigint;
  queuedShares?: bigint;
  paused?: boolean;
  params?: Partial<GammaParamsView>;
  limits?: Partial<Limits>;
  series?: SeriesView[];
  legs?: LegView[];
  intents?: IntentView[];
  /** `null` for an unreadable Phoenix account. */
  perp?: Partial<PerpView> | null;
  perpError?: string;
  requests?: WithdrawalRequestView[];
  rebalanceWindowStart?: number;
  rebalanceWindowUsd?: bigint;
}

/**
 * The settings the cases and scenarios check each rule's arithmetic at: the defaults with the buy-back at delta 0.65
 * and a quarter-size book at the least edge, the values they were written against. The defaults since the backtest
 * (`closeDelta` 0.9, full size at any edge the gates pass) have their own tests ("the defaults: ...").
 */
export const TEST_STRATEGY: Strategy = { ...DEFAULT_STRATEGY, closeDelta: 0.65, minSizeShareBps: 2_500 };

/** The ETH gamma vault: $100,000 idle, 100,000 shares, the launch caps. */
export function makeState(o: StateOpts = {}): VaultState {
  const now = o.now ?? NOW;
  const config: ProgramConfigView = {
    keeper: nextKey(),
    usdcMint: nextKey(),
    phoenixMint: nextKey(),
    perpAssetMap: nextKey(),
    withdrawQueue: nextKey(),
    globalVault: nextKey(),
    paused: o.paused ?? false,
  };
  const vault: GammaVaultView = {
    address: nextKey(),
    assetMint: nextKey(),
    shareMint: nextKey(),
    authority: nextKey(),
    usdcAccount: nextKey(),
    phoenixAccount: nextKey(),
    traderAccount: nextKey(),
    optionsPosition: nextKey(),
    underlying: 0,
    assetId: 2,
    orderbook: nextKey(),
    splineCollection: nextKey(),
    baseLotDecimals: ETH_MARKET.baseLotDecimals,
    tickSize: ETH_MARKET.tickSize,
    params: { ...LAUNCH_PARAMS, ...o.params },
    rebalanceWindowStart: o.rebalanceWindowStart ?? now - DAY,
    rebalanceWindowUsd: o.rebalanceWindowUsd ?? 0n,
    queuedShares: o.queuedShares ?? 0n,
  };
  const venue: VenueView = {
    operator: nextKey(),
    usdcMint: config.usdcMint,
    escrow: nextKey(),
    buffer: nextKey(),
    limits: { ...FORK_LIMITS, ...o.limits },
    underlyings: [{ feedId: Buffer.alloc(32, 1), maxConfidenceBps: 200n, listed: true }],
  };
  const spot: Spot | undefined = o.spot === null ? undefined : { usdc: o.spot ?? SPOT, publishTime: now, live: o.spotLive ?? true };
  return {
    symbol: "ETH",
    currency: "ETH",
    now,
    config,
    vault,
    venue,
    priceUpdate: nextKey(),
    spot,
    idle: o.idle ?? usdc(100_000),
    supply: o.supply ?? qty(100_000),
    position: { margin: nextKey(), legs: o.legs ?? [], intents: o.intents ?? [] },
    series: new Map((o.series ?? []).map((s) => [s.address.toBase58(), s])),
    perp: o.perp === null ? undefined : makePerp(o.perp ?? {}),
    perpError: o.perp === null ? (o.perpError ?? "Hawkeye's margin view failed") : undefined,
    requests: o.requests ?? [],
  };
}

export interface QuoteOpts {
  spot?: number;
  now?: number;
  /** Mark IV; the bid and ask `ivSpread` under and over it. */
  iv?: number;
  ivSpread?: number;
  /** Anything to set by hand after the model (delta, gamma, bid...). */
  over?: Partial<OptionQuote>;
}

/** Derive's quote for a series, priced by Black-76 on the forward (= spot), as Derive's market makers quote volatility. */
export function makeQuote(series: SeriesView, o: QuoteOpts = {}): OptionQuote {
  const spot = o.spot ?? SPOT_USD;
  const now = o.now ?? NOW;
  const iv = o.iv ?? 0.6;
  const spread = o.ivSpread ?? 0.02;
  const strike = Number(series.strike) / 1e6;
  const years = Math.max(0, series.expiry - now) / YEAR_SECS;
  const at = (v: number) => black76(spot, strike, v, years);
  const mark = at(iv);
  const bidIv = Math.max(0.01, iv - spread);
  const askIv = iv + spread;
  return {
    name: instrumentName("ETH", series.expiry, series.strike, true),
    strike,
    expiry: series.expiry,
    isCall: true,
    bid: at(bidIv).value,
    ask: at(askIv).value,
    bidSize: 100,
    askSize: 100,
    mark: mark.value,
    index: spot,
    forward: spot,
    iv,
    bidIv,
    askIv,
    delta: mark.delta,
    gamma: mark.gamma,
    theta: mark.theta,
    vega: mark.vega,
    openInterest: 250,
    ...o.over,
  };
}

/** Quotes by series address. */
export function quotesOf(...pairs: [SeriesView, OptionQuote | undefined][]): Quotes {
  return new Map(pairs.map(([s, q]) => [s.address.toBase58(), q]));
}

/** A volatility snapshot where every estimator reads `rv` (45% by default), fresh at `now`. */
export function makeVol(o: Partial<VolView> & { rv?: number } = {}): VolView {
  const rv = o.rv ?? 0.45;
  const { rv: _, ...rest } = o;
  return { spot: SPOT_USD, at: NOW, rv1d: rv, rv3d: rv, rv7d: rv, rv30d: rv, ewma: rv, parkinson7d: rv, jumpSigmas: 1, ...rest };
}

export interface MarketOpts {
  vol?: VolView | string;
  atm?: [number, number][];
  fees?: [string, Fees][];
}

/** The keeper's market: a calm 45% forecast (47.25% with the buffer), Derive's default fees, a flat term structure. */
export function makeMarket(o: MarketOpts = {}): MarketContext {
  return { vol: o.vol ?? makeVol(), fees: new Map(o.fees ?? []), atm: new Map(o.atm ?? [[NOW + 7 * DAY, 0.6]]) };
}

export { DEFAULT_FEES };
