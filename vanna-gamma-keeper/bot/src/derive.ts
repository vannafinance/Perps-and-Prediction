/**
 * Derive's public market data, where Vanna's options venue hedges every order. The venue lists each series as a
 * Derive instrument (`ETH-20261211-4000-C`), its operator posts Derive's mark as the venue's mark, and it fills the
 * vault's writes by selling on Derive and its buy-backs by buying there. So Derive's book is what the vault is paid
 * and what it pays, less or plus Derive's fee and the venue's spread.
 *
 * Read only, with no key (the keeper never trades on Derive):
 * - `public/get_tickers` for one expiry: bid, ask, mark and, per option, Derive's greeks (delta, gamma, theta per day,
 *   vega per point), mark, bid and ask IV, the forward, open interest;
 * - `public/get_all_instruments`: each option's fees and amount step;
 * - `public/get_index_chart_data`: the index's candles, for realized volatility.
 */
import { black76, impliedVol, YEAR_SECS } from "./greeks";
import { Candle } from "./vol";

export const DERIVE_API = "https://api.derive.xyz/v3";

/** One option of Derive's chain, in dollars per contract (one unit of the asset). */
export interface OptionQuote {
  name: string;
  strike: number;
  expiry: number;
  isCall: boolean;
  bid: number;
  ask: number;
  bidSize: number;
  askSize: number;
  mark: number;
  /** Derive's spot index and the forward to the expiry. */
  index: number;
  forward: number;
  /** Mark, bid and ask implied volatility, as fractions (0.6 is 60%). */
  iv: number;
  bidIv: number;
  askIv: number;
  delta: number;
  gamma: number;
  /** Per day, for the holder. */
  theta: number;
  /** Per volatility point. */
  vega: number;
  openInterest: number;
}

/** What Derive charges a taker for an option (`base_fee` per trade, the rest per contract, capped by the price). */
export interface Fees {
  takerFeeRate: number;
  baseFee: number;
  feeCapRate: number;
  amountStep: number;
  minimumAmount: number;
}

/** One of Derive's live options: its fees, and what the venue's series that mirrors it is keyed by. */
export interface Instrument extends Fees {
  /** Unix seconds: the venue lists the series at Derive's own expiry. */
  expiry: number;
  /** In 6 decimals, as the venue keys it. */
  strike: bigint;
  isCall: boolean;
}

/** Derive's option fees when an instrument's are unknown: its schedule at the time of writing. */
export const DEFAULT_FEES: Fees = { takerFeeRate: 0.0003, baseFee: 0.5, feeCapRate: 0.125, amountStep: 0.01, minimumAmount: 0.1 };

/** Derive's taker fee for `amount` contracts at `price`, the index at `index`: base fee + min(rate × index, cap × price) per contract. */
export function deriveFee(fees: Fees, index: number, price: number, amount: number): number {
  if (!(amount > 0)) return 0;
  return fees.baseFee + Math.min(fees.takerFeeRate * index * amount, fees.feeCapRate * price * amount);
}

const yyyymmdd = (expiry: number) => new Date(expiry * 1000).toISOString().slice(0, 10).replace(/-/g, "");

/** A strike in 6 decimals as Derive writes it: `4000`, `0.5`, `112.25`. */
export function formatStrike(strike: bigint): string {
  const whole = strike / 1_000_000n;
  const fraction = (strike % 1_000_000n).toString().padStart(6, "0").replace(/0+$/, "");
  return fraction ? `${whole}.${fraction}` : whole.toString();
}

/** The Derive instrument a venue series mirrors (as the venue's lister names it). */
export function instrumentName(currency: string, expiry: number, strike: bigint, isCall: boolean): string {
  return `${currency}-${yyyymmdd(expiry)}-${formatStrike(strike)}-${isCall ? "C" : "P"}`;
}

/** Derive's expiries are 08:00 UTC on the instrument's date. */
export function expiryOf(name: string): number {
  const date = name.split("-")[1];
  return Date.UTC(Number(date.slice(0, 4)), Number(date.slice(4, 6)) - 1, Number(date.slice(6, 8)), 8) / 1000;
}

const finite = (...values: unknown[]): number => {
  for (const value of values) {
    const n = Number(value);
    if (value !== undefined && value !== null && value !== "" && Number.isFinite(n)) return n;
  }
  return NaN;
};

/**
 * A Derive ticker in either of its shapes: the compact one (`b`, `a`, `B`, `A`, `M`, `I`, `option_pricing.d/g/t/v/i/bi/ai/f`)
 * and the long one (`best_bid_price`, `mark_price`, `option_pricing.delta/gamma/.../iv/bid_iv/ask_iv/forward_price`).
 * What Derive leaves out is filled from Black-76 at its IV (greeks) or from the price (bid and ask IV).
 */
export function parseTicker(name: string, t: any, now: number): OptionQuote {
  const o = t.option_pricing ?? t.op ?? {};
  const [, , strikeText, kind] = name.split("-");
  const strike = Number(strikeText);
  const isCall = kind === "C";
  const expiry = expiryOf(name);
  const years = Math.max(0, expiry - now) / YEAR_SECS;
  const index = finite(t.I, t.index_price);
  const forward = finite(o.f, o.forward_price, index);
  const iv = finite(o.i, o.iv, o.mark_iv);
  const bid = finite(t.b, t.best_bid_price, 0);
  const ask = finite(t.a, t.best_ask_price, 0);
  const model = Number.isFinite(iv) && forward > 0 ? black76(forward, strike, iv, years, isCall) : undefined;
  const ivAt = (price: number) => (price > 0 && forward > 0 ? impliedVol(price, forward, strike, years, isCall) : NaN);
  return {
    name,
    strike,
    expiry,
    isCall,
    bid,
    ask,
    bidSize: finite(t.B, t.best_bid_amount, 0),
    askSize: finite(t.A, t.best_ask_amount, 0),
    mark: finite(t.M, t.mark_price, o.m, 0),
    index,
    forward,
    iv,
    bidIv: finite(o.bi, o.bid_iv, ivAt(bid)),
    askIv: finite(o.ai, o.ask_iv, ivAt(ask)),
    delta: finite(o.d, o.delta, model?.delta),
    gamma: finite(o.g, o.gamma, model?.gamma),
    theta: finite(o.t, o.theta, model?.theta),
    vega: finite(o.v, o.vega, model?.vega),
    openInterest: finite(t.stats?.oi, t.open_interest, 0),
  };
}

/** Derive's public JSON-RPC over HTTP, with retries on network failures (reads only). */
export class DeriveClient {
  constructor(
    private readonly api = DERIVE_API,
    private readonly timeoutMs = 15_000,
    private readonly fetchImpl: typeof fetch = fetch,
  ) {}

  private async call(method: string, params: unknown, attempts = 3): Promise<any> {
    for (let attempt = 1; ; attempt++) {
      try {
        const response = await this.fetchImpl(`${this.api}/${method}`, {
          method: "POST",
          headers: { "content-type": "application/json", "user-agent": "vanna-gamma-keeper" },
          body: JSON.stringify(params),
          signal: AbortSignal.timeout(this.timeoutMs),
        });
        const text = await response.text();
        let body: any;
        try {
          body = JSON.parse(text);
        } catch {
          throw new Error(`HTTP ${response.status}: ${text.slice(0, 80)}`);
        }
        if (body.error) throw new Error(body.error.message ?? JSON.stringify(body.error));
        return body.result;
      } catch (error) {
        const message = (error as Error).message;
        if (attempt >= attempts || !/fetch failed|timeout|aborted|ECONNRESET|ETIMEDOUT|HTTP 5\d\d|HTTP 429/i.test(message)) throw new Error(`Derive ${method}: ${message}`);
        await new Promise((r) => setTimeout(r, 1_000 * attempt));
      }
    }
  }

  /** Every option of `currency` expiring at `expiry`, by instrument name. */
  async chain(currency: string, expiry: number, now = Date.now() / 1000): Promise<Map<string, OptionQuote>> {
    const result = await this.call("public/get_tickers", { instrument_type: "option", currency, expiry_date: yyyymmdd(expiry) });
    const tickers: Record<string, any> = result?.tickers ?? result ?? {};
    return new Map(Object.entries(tickers).map(([name, t]) => [name, parseTicker(name, t, now)]));
  }

  /** Each live option of `currency`: its fees, and the expiries Derive lists. */
  async instruments(currency: string): Promise<Map<string, Instrument>> {
    const result = await this.call("public/get_all_instruments", { instrument_type: "option", currency, expired: false, page_size: 1000 });
    const out = new Map<string, Instrument>();
    for (const i of (result?.instruments ?? []) as any[]) {
      if (!i.is_active) continue;
      const details = i.option_details ?? {};
      const expiry = finite(details.expiry);
      const strike = finite(details.strike);
      if (!(expiry > 0) || !(strike > 0) || (details.option_type !== "C" && details.option_type !== "P")) continue;
      out.set(i.instrument_name, {
        expiry,
        strike: BigInt(Math.round(strike * 1e6)),
        isCall: details.option_type === "C",
        takerFeeRate: finite(i.taker_fee_rate, DEFAULT_FEES.takerFeeRate),
        baseFee: finite(i.base_fee, DEFAULT_FEES.baseFee),
        feeCapRate: finite(i.mark_price_fee_rate_cap, DEFAULT_FEES.feeCapRate),
        amountStep: finite(i.amount_step, DEFAULT_FEES.amountStep),
        minimumAmount: finite(i.minimum_amount, DEFAULT_FEES.minimumAmount),
      });
    }
    return out;
  }

  /** The index's candles of `periodSecs` from `from` to `to` (unix seconds). */
  async candles(currency: string, periodSecs: number, from: number, to: number): Promise<Candle[]> {
    const result = await this.call("public/get_index_chart_data", { currency, start_timestamp: Math.floor(from), end_timestamp: Math.floor(to), period: periodSecs });
    return ((result ?? []) as any[])
      .map((c) => ({ t: Number(c.timestamp_bucket ?? c.timestamp), open: Number(c.open_price), high: Number(c.high_price), low: Number(c.low_price), close: Number(c.close_price) }))
      .filter((c) => Number.isFinite(c.t) && c.close > 0)
      .sort((a, b) => a.t - b.t);
  }
}
