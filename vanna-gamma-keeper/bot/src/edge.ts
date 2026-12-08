/**
 * Whether a short call pays, in dollars per contract (one unit of the asset). See `docs/strategy.md` for the theory.
 *
 * Writing: the vault is paid Derive's bid less Derive's taker fee (the operator sells there and passes on what it
 * gets) less the venue's spread. It expects to give back the call's value at the keeper's volatility forecast σ (the
 * payoff a delta-hedged seller expects to pay if the asset moves at σ, with no view on direction), plus what the perp
 * hedge costs to trade. What is left is the edge:
 *
 *   edge = (bid − fee − spread) − Black76(F, K, σ, T) − hedge cost
 *
 * which is about vega × (bid IV − σ): the variance risk premium the market pays, net of costs. The edge ties up the
 * call's collateral and its hedge's margin until expiry, so writes compete on return on that capital per day:
 *
 *   ROC/day = edge / (collateral + hedge margin) / days to expiry
 *
 * Holding: a written call is worth keeping while the market still overpays for it. Once buying it back costs less
 * than its value at σ (Derive's ask IV under the forecast), staying short expects to lose: the keeper buys it back.
 * That is the long-gamma side of the same trade.
 */
import { deriveFee, Fees, OptionQuote } from "./derive";
import { black76, gammaLoss, YEAR_SECS } from "./greeks";

/** The strategy settings the economics use (`Strategy`). */
export interface EdgeSettings {
  hedgeRatio: number;
  perpCostBps: number;
  minVolEdge: number;
  minEdgeShareBps: number;
  minAprBps: number;
  gammaStressSigmas: number;
}

/** A write as the vault would make it, per contract, in dollars. */
export interface WriteTerms {
  quote: OptionQuote;
  fees: Fees;
  /** The venue's expiry for the series and the chain's time. */
  expiry: number;
  now: number;
  /** The venue's spot (Pyth). */
  spot: number;
  /** The keeper's volatility forecast to the expiry. */
  sigma: number;
  /** Collateral the call needs, and the perp margin its hedge needs. */
  collateral: number;
  hedgeMargin: number;
  /** The venue's spread per contract. */
  venueSpread: number;
  /** Contracts in the order (Derive's base fee is per trade). */
  amount: number;
}

export interface WriteEval {
  name: string;
  strike: number;
  expiry: number;
  days: number;
  delta: number;
  gamma: number;
  /** Per day, earned by the seller (Derive's theta is the holder's: negative). */
  theta: number;
  vega: number;
  bidIv: number;
  sigma: number;
  /** Bid IV less the forecast: the variance risk premium the bid pays, in volatility. */
  volEdge: number;
  bid: number;
  fee: number;
  /** What the vault is expected to receive per contract: bid less fee less the venue's spread. */
  netPremium: number;
  /** The call's value at the forecast: what the seller expects to give back. */
  fair: number;
  hedgeCost: number;
  edge: number;
  capital: number;
  rocPerDay: number;
  apr: number;
  /** Theta over the day's expected gamma cost at σ: above 1, time decay pays for the moves. */
  thetaGamma: number;
  /** What a delta-hedged contract loses on a `gammaStressSigmas` day. */
  stressLoss: number;
  /** The gates it fails; empty when it is worth writing. */
  failures: string[];
}

const pct = (x: number) => `${(x * 100).toFixed(1)}%`;

/**
 * Trading the hedge: buying the delta and selling it back (2 |Δ|), and rebalancing it as the asset moves, about
 * Γ S σ √T √(2/π) of the asset over the option's life, each at `perpCostBps` (fee and slippage) of its notional.
 */
export function hedgeCost(delta: number, gamma: number, spot: number, sigma: number, years: number, s: Pick<EdgeSettings, "hedgeRatio" | "perpCostBps">): number {
  const turnover = 2 * Math.abs(delta) + gamma * spot * sigma * Math.sqrt(Math.max(0, years)) * Math.sqrt(2 / Math.PI);
  return s.hedgeRatio * turnover * spot * (s.perpCostBps / 10_000);
}

export function evaluateWrite(t: WriteTerms, s: EdgeSettings): WriteEval {
  const q = t.quote;
  const years = Math.max(0, t.expiry - t.now) / YEAR_SECS;
  const days = years * 365;
  const model = black76(q.forward > 0 ? q.forward : t.spot, q.strike, t.sigma, years, true);
  const fee = deriveFee(t.fees, q.index > 0 ? q.index : t.spot, q.bid, t.amount) / Math.max(t.amount, 1e-9);
  const netPremium = q.bid - fee - t.venueSpread;
  const cost = hedgeCost(q.delta, q.gamma, t.spot, t.sigma, years, s);
  const edge = netPremium - model.value - cost;
  const capital = t.collateral + t.hedgeMargin;
  const rocPerDay = capital > 0 && days > 0 ? edge / capital / days : -Infinity;
  const expectedGamma = gammaLoss(q.gamma, t.spot, t.sigma, 1);
  const out: WriteEval = {
    name: q.name,
    strike: q.strike,
    expiry: t.expiry,
    days,
    delta: q.delta,
    gamma: q.gamma,
    theta: -q.theta,
    vega: q.vega,
    bidIv: q.bidIv,
    sigma: t.sigma,
    volEdge: q.bidIv - t.sigma,
    bid: q.bid,
    fee,
    netPremium,
    fair: model.value,
    hedgeCost: cost,
    edge,
    capital,
    rocPerDay,
    apr: rocPerDay * 365,
    thetaGamma: expectedGamma > 0 ? -q.theta / expectedGamma : Infinity,
    stressLoss: gammaLoss(q.gamma, t.spot, t.sigma, s.gammaStressSigmas),
    failures: [],
  };
  if (!Number.isFinite(out.volEdge) || out.volEdge < s.minVolEdge) out.failures.push(`bid IV ${pct(q.bidIv)} is not ${pct(s.minVolEdge)} over the forecast ${pct(t.sigma)}`);
  if (!(edge > 0)) out.failures.push(`no edge: ${usd(netPremium)} net premium against ${usd(model.value)} expected payoff and ${usd(cost)} of hedging`);
  else if (edge < (netPremium * s.minEdgeShareBps) / 10_000) out.failures.push(`edge ${usd(edge)} is under ${s.minEdgeShareBps / 100}% of the ${usd(netPremium)} premium`);
  if (edge > 0 && out.apr < s.minAprBps / 10_000) out.failures.push(`${pct(out.apr)} a year on its capital, under ${pct(s.minAprBps / 10_000)}`);
  return out;
}

/** The best write: the highest return on capital per day among those that pass every gate. */
export function bestWrite(evals: WriteEval[]): WriteEval | undefined {
  return evals.filter((e) => e.failures.length === 0).sort((a, b) => b.rocPerDay - a.rocPerDay)[0];
}

/** A written call, as the keeper weighs keeping it. */
export interface HoldTerms {
  quote: OptionQuote;
  fees: Fees;
  expiry: number;
  now: number;
  spot: number;
  sigma: number;
  /** Collateral per contract behind the call. */
  collateral: number;
  venueSpread: number;
  /** Contracts the buy-back would cover. */
  amount: number;
}

export interface HoldEval {
  name: string;
  days: number;
  sigma: number;
  askIv: number;
  /** Buying one contract back: Derive's ask plus its fee plus the venue's spread. */
  coverCost: number;
  /** The call's value at the forecast: what staying short expects to pay. */
  fair: number;
  /** fair − coverCost: what buying back now is expected to save per contract (positive: buy back). */
  coverEdge: number;
  /** Theta earned per day, in bps of the collateral behind the call. */
  thetaYieldBps: number;
  stressLoss: number;
}

export function evaluateHold(t: HoldTerms, s: EdgeSettings): HoldEval {
  const q = t.quote;
  const years = Math.max(0, t.expiry - t.now) / YEAR_SECS;
  const fair = black76(q.forward > 0 ? q.forward : t.spot, q.strike, t.sigma, years, true).value;
  const fee = deriveFee(t.fees, q.index > 0 ? q.index : t.spot, q.ask, t.amount) / Math.max(t.amount, 1e-9);
  const coverCost = q.ask + fee + t.venueSpread;
  return {
    name: q.name,
    days: years * 365,
    sigma: t.sigma,
    askIv: q.askIv,
    coverCost,
    fair,
    coverEdge: fair - coverCost,
    thetaYieldBps: t.collateral > 0 ? (-q.theta / t.collateral) * 10_000 : 0,
    stressLoss: gammaLoss(q.gamma, t.spot, t.sigma, s.gammaStressSigmas),
  };
}

/** The vault's book in greeks: its short calls and its long perp together. */
export interface BookGreeks {
  calls: number;
  /** Units of the asset: the calls' delta (short), the perp (long), and the net. */
  callDelta: number;
  perp: number;
  netDelta: number;
  dollarDelta: number;
  /** Change of the book's dollar delta for a 1% move: −Σ Γ n S² / 100. */
  dollarGamma: number;
  /** Earned per day. */
  theta: number;
  /** Per volatility point (negative: the book is short volatility). */
  vega: number;
  /** A delta-hedged loss on a stress day (`gammaStressSigmas` at each leg's σ). */
  stressLoss: number;
}

export interface BookLeg {
  contracts: number;
  quote: OptionQuote;
  sigma: number;
}

export function bookGreeks(legs: BookLeg[], perpUnits: number, spot: number, s: Pick<EdgeSettings, "gammaStressSigmas">): BookGreeks {
  let calls = 0;
  let callDelta = 0;
  let gamma = 0;
  let theta = 0;
  let vega = 0;
  let stressLoss = 0;
  for (const { contracts, quote, sigma } of legs) {
    calls += contracts;
    callDelta += contracts * quote.delta;
    gamma += contracts * quote.gamma;
    theta += contracts * -quote.theta;
    vega += contracts * quote.vega;
    stressLoss += contracts * gammaLoss(quote.gamma, spot, sigma, s.gammaStressSigmas);
  }
  const netDelta = perpUnits - callDelta;
  return { calls, callDelta, perp: perpUnits, netDelta, dollarDelta: netDelta * spot, dollarGamma: (-gamma * spot * spot) / 100, theta, vega: -vega, stressLoss };
}

export const usd = (x: number) => `$${x.toLocaleString("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 2 })}`;
