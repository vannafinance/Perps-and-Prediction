/**
 * Black-76 on the forward: an option's value and its greeks, in the units Derive quotes them (per contract of one
 * unit of the asset; theta per day; vega per volatility point). Derive prices off the forward and discounts by a
 * factor that is 1.000 over a week, so no rate appears here.
 *
 * The keeper takes the greeks Derive serves for each ticker. These are for what Derive does not price: the value of a
 * call at the keeper's own volatility forecast (what it expects the call to cost, as against what the market pays
 * for it), and a ticker that arrives without greeks.
 */

export const YEAR_SECS = 365 * 86_400;

export const normPdf = (x: number) => Math.exp(-(x * x) / 2) / Math.sqrt(2 * Math.PI);

/** The standard normal CDF (Abramowitz-Stegun 7.1.26 on erf; |error| < 1.5e-7, ample for prices in cents). */
export function normCdf(x: number): number {
  const t = 1 / (1 + (0.3275911 * Math.abs(x)) / Math.SQRT2);
  const y = 1 - ((((1.061405429 * t - 1.453152027) * t + 1.421413741) * t - 0.284496736) * t + 0.254829592) * t * Math.exp(-(x * x) / 2);
  return x >= 0 ? (1 + y) / 2 : (1 - y) / 2;
}

export interface Greeks {
  /** The option's value. */
  value: number;
  /** dV/dF: units of the asset that hedge one contract (calls 0..1, puts -1..0). */
  delta: number;
  /** d²V/dF²: how fast delta moves per dollar of the asset. */
  gamma: number;
  /** dV/dt per day, for the holder (negative: an option loses value as time passes). */
  theta: number;
  /** dV/dσ per volatility point (0.01). */
  vega: number;
}

export function black76(forward: number, strike: number, sigma: number, years: number, isCall = true): Greeks {
  if (!(years > 0) || !(sigma > 0) || !(forward > 0) || !(strike > 0)) {
    const value = Math.max(0, isCall ? forward - strike : strike - forward);
    const delta = isCall ? (forward > strike ? 1 : 0) : forward < strike ? -1 : 0;
    return { value, delta, gamma: 0, theta: 0, vega: 0 };
  }
  const root = Math.sqrt(years);
  const sd = sigma * root;
  const d1 = (Math.log(forward / strike) + (sd * sd) / 2) / sd;
  const d2 = d1 - sd;
  const pdf = normPdf(d1);
  const value = isCall ? forward * normCdf(d1) - strike * normCdf(d2) : strike * normCdf(-d2) - forward * normCdf(-d1);
  return {
    value: Math.max(0, value),
    delta: isCall ? normCdf(d1) : normCdf(d1) - 1,
    gamma: pdf / (forward * sd),
    theta: -(forward * pdf * sigma) / (2 * root) / 365,
    vega: (forward * pdf * root) / 100,
  };
}

/** The volatility at which Black-76 gives `price` (bisection; NaN when no volatility does). */
export function impliedVol(price: number, forward: number, strike: number, years: number, isCall = true): number {
  const intrinsic = Math.max(0, isCall ? forward - strike : strike - forward);
  if (!(price > intrinsic) || !(years > 0) || !(price < (isCall ? forward : strike))) return NaN;
  let lo = 1e-4;
  let hi = 10;
  for (let i = 0; i < 100; i++) {
    const mid = (lo + hi) / 2;
    if (black76(forward, strike, mid, years, isCall).value > price) hi = mid;
    else lo = mid;
    if (hi - lo < 1e-7) break;
  }
  return (lo + hi) / 2;
}

/**
 * What a delta-hedged short option is expected to lose to gamma over one day if the asset moves `sigmas` standard
 * deviations at volatility `sigma`: ½ Γ S² (k σ / √365)². At k = 1 this is the day's expected gamma cost, which theta
 * must pay for; at k = 3 it is a stress loss.
 */
export function gammaLoss(gamma: number, spot: number, sigma: number, sigmas = 1): number {
  const move = (spot * sigmas * sigma) / Math.sqrt(365);
  return 0.5 * gamma * move * move;
}

/** The daily move at which a delta-hedged option's theta and gamma break even: S σ / √365. */
export const breakevenMove = (spot: number, sigma: number) => (spot * sigma) / Math.sqrt(365);
