/**
 * What the asset is actually doing: realized volatility from Derive's index candles, a forecast of the volatility
 * over an option's life, and the regime the market is in.
 *
 * A short call earns its premium and loses what the asset's moves cost it. Hedged, it is a bet that the volatility
 * the market prices (implied) is above the volatility that happens (realized): the variance risk premium. So every
 * write compares the market's IV with this forecast, and every buy-back asks whether the forecast has risen above
 * what the market now charges.
 *
 * Estimators (annualized over 365 days, crypto trading every hour of the year):
 * - close-to-close: √(mean r² × periods per year), on zero-mean log returns (a week's drift is noise);
 * - EWMA: the same with weights halving every `halfLife` (RiskMetrics), quick to see a change of regime;
 * - Parkinson: from each candle's high and low, √(mean ln(H/L)² / (4 ln 2) × periods per year), which sees the moves
 *   inside a candle that a close misses.
 *
 * The forecast blends horizons the way HAR models do (Corsi 2009): today's volatility matters most for an option
 * expiring tomorrow, the month's for one expiring in a week. It is a seller's forecast: the short horizon takes the
 * larger of its estimators, and a buffer goes on top.
 */

export interface Candle {
  /** The candle's start, unix seconds. */
  t: number;
  open: number;
  high: number;
  low: number;
  close: number;
}

const YEAR = 365 * 86_400;

export function logReturns(candles: Candle[]): number[] {
  const out: number[] = [];
  for (let i = 1; i < candles.length; i++) {
    const a = candles[i - 1].close;
    const b = candles[i].close;
    if (a > 0 && b > 0) out.push(Math.log(b / a));
  }
  return out;
}

/** Close-to-close volatility of candles `periodSecs` apart, annualized; NaN with fewer than two returns. */
export function realizedVol(candles: Candle[], periodSecs: number): number {
  const r = logReturns(candles);
  if (r.length < 2) return NaN;
  return Math.sqrt((r.reduce((s, x) => s + x * x, 0) / r.length) * (YEAR / periodSecs));
}

/** Parkinson's high-low volatility, annualized. */
export function parkinsonVol(candles: Candle[], periodSecs: number): number {
  const ranges = candles.filter((c) => c.high > 0 && c.low > 0 && c.high >= c.low).map((c) => Math.log(c.high / c.low) ** 2);
  if (ranges.length < 2) return NaN;
  return Math.sqrt((ranges.reduce((s, x) => s + x, 0) / ranges.length / (4 * Math.LN2)) * (YEAR / periodSecs));
}

/** EWMA volatility, the weights halving every `halfLifeSecs`, annualized. */
export function ewmaVol(candles: Candle[], periodSecs: number, halfLifeSecs: number): number {
  const r = logReturns(candles);
  if (r.length < 2) return NaN;
  const lambda = Math.pow(0.5, periodSecs / halfLifeSecs);
  let variance = r.slice(0, Math.min(r.length, 24)).reduce((s, x) => s + x * x, 0) / Math.min(r.length, 24);
  for (const x of r) variance = lambda * variance + (1 - lambda) * x * x;
  return Math.sqrt(variance * (YEAR / periodSecs));
}

const since = (candles: Candle[], from: number) => candles.filter((c) => c.t >= from);

export interface VolView {
  /** The last candle's close and start. */
  spot: number;
  at: number;
  /** Close-to-close over the last day and three days (15-minute candles), a week and a month (hourly). */
  rv1d: number;
  rv3d: number;
  rv7d: number;
  rv30d: number;
  /** Hourly EWMA, a day's half-life; and Parkinson over the week. */
  ewma: number;
  parkinson7d: number;
  /** The largest 15-minute move in the last `jumpWindowSecs`, in standard deviations of a month's 15 minutes. */
  jumpSigmas: number;
}

/** The volatility snapshot from hourly candles (a month) and 15-minute candles (three days or more). */
export function volView(hourly: Candle[], quarter: Candle[], jumpWindowSecs = 3_600): VolView {
  if (hourly.length < 48 || quarter.length < 48) throw new Error(`too few candles (${hourly.length} hourly, ${quarter.length} 15-minute)`);
  const last = quarter[quarter.length - 1];
  const lastHour = hourly[hourly.length - 1];
  const at = Math.max(last.t, lastHour.t);
  const rv30d = realizedVol(since(hourly, lastHour.t - 30 * 86_400), 3_600);
  const per15 = rv30d * Math.sqrt(900 / YEAR);
  let jump = 0;
  for (let i = 1; i < quarter.length; i++) {
    const [prev, c] = [quarter[i - 1], quarter[i]];
    if (c.t < last.t - jumpWindowSecs + 1 || !(prev.close > 0 && c.close > 0 && per15 > 0)) continue;
    jump = Math.max(jump, Math.abs(Math.log(c.close / prev.close)) / per15);
  }
  return {
    spot: last.close,
    at,
    rv1d: realizedVol(since(quarter, last.t - 86_400), 900),
    rv3d: realizedVol(since(quarter, last.t - 3 * 86_400), 900),
    rv7d: realizedVol(since(hourly, lastHour.t - 7 * 86_400), 3_600),
    rv30d,
    ewma: ewmaVol(hourly, 3_600, 86_400),
    parkinson7d: parkinsonVol(since(hourly, lastHour.t - 7 * 86_400), 3_600),
    jumpSigmas: jump,
  };
}

/** The weights on (short, week, month) variance for an option `days` from expiry. */
export function horizonWeights(days: number): [number, number, number] {
  if (days <= 1) return [0.6, 0.3, 0.1];
  if (days <= 3) return [0.45, 0.35, 0.2];
  return [0.3, 0.4, 0.3];
}

/**
 * The volatility a seller should expect over the next `days`: the horizons' variances blended, the short horizon the
 * larger of the day's realized, the hourly EWMA and the week's high-low estimate, and `bufferBps` on top.
 */
export function forecastVol(v: VolView, days: number, bufferBps = 0): number {
  const short = Math.max(...[v.rv1d, v.ewma].filter(Number.isFinite));
  const week = Math.max(...[v.rv7d, v.parkinson7d].filter(Number.isFinite));
  const [ws, ww, wm] = horizonWeights(days);
  const variance = ws * short * short + ww * week * week + wm * v.rv30d * v.rv30d;
  return Math.sqrt(variance) * (1 + bufferBps / 10_000);
}

export interface RegimeSettings {
  stressRatio: number;
  jumpSigmas: number;
  maxCandleAgeSecs: number;
}

/**
 * Whether the market is calm enough to sell volatility: not in a stress regime (the last days' volatility far above
 * the month's: volatility clusters, and a seller who writes into a spike sells at yesterday's price), not just after a
 * jump (IV has not repriced yet), and the candles fresh.
 */
export function regime(v: VolView, now: number, s: RegimeSettings): { calm: boolean; notes: string[] } {
  const notes: string[] = [];
  if (now - v.at > s.maxCandleAgeSecs) notes.push(`the index candles are ${Math.round((now - v.at) / 60)} minutes old`);
  const recent = Math.max(v.rv1d, v.rv3d);
  if (recent >= s.stressRatio * v.rv30d) notes.push(`stress: realized ${pct(recent)} over the last days against ${pct(v.rv30d)} over the month (${(recent / v.rv30d).toFixed(2)}x, limit ${s.stressRatio}x)`);
  if (v.jumpSigmas >= s.jumpSigmas) notes.push(`a jump: a ${v.jumpSigmas.toFixed(1)}σ 15-minute move within the hour (limit ${s.jumpSigmas}σ)`);
  return { calm: notes.length === 0, notes };
}

export const pct = (x: number) => `${(x * 100).toFixed(1)}%`;
