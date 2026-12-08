/**
 * The market the keeper reads: Derive's option chain, where Vanna's options venue hedges every order. The venue lists
 * each series as a Derive instrument (`ETH-20261211-4000-C`), its operator posts Derive's mark as the venue's mark,
 * and it fills the vault's writes at Derive's bid and its buy-backs at Derive's ask. So Derive's quote for a series
 * is what the vault would be paid or would pay, and Derive's delta and IV are what the strategy trades on.
 *
 * Only public market data is read (`public/get_tickers`, one call per expiry): the keeper never trades on Derive and
 * holds no Derive key.
 */

/** One call or put of Derive's chain, in dollars and Derive's own units. */
export interface OptionQuote {
  name: string;
  bid: number;
  ask: number;
  bidSize: number;
  askSize: number;
  mark: number;
  /** Derive's spot index and the forward for the expiry. */
  index: number;
  forward: number;
  /** Implied volatility, as a fraction (0.6 is 60%). */
  iv: number;
  delta: number;
}

/** Quotes for one currency's expiry, by instrument name. */
export interface MarketData {
  chain(currency: string, expiry: number): Promise<Map<string, OptionQuote>>;
}

export const DERIVE_API = "https://api.derive.xyz/v3";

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

const finite = (...values: unknown[]): number => {
  for (const value of values) {
    const n = Number(value);
    if (value !== undefined && value !== null && value !== "" && Number.isFinite(n)) return n;
  }
  return NaN;
};

function normalCdf(x: number): number {
  // Abramowitz-Stegun 7.1.26, |error| < 1.5e-7.
  const t = 1 / (1 + (0.3275911 * Math.abs(x)) / Math.SQRT2);
  const y = 1 - ((((1.061405429 * t - 1.453152027) * t + 1.421413741) * t - 0.284496736) * t + 0.254829592) * t * Math.exp(-(x * x) / 2);
  return x >= 0 ? (1 + y) / 2 : (1 - y) / 2;
}

/** A call's Black-76 value and delta at `forward`, `iv` and `years` to expiry (no discounting: a week of it is noise). */
export function black76Call(forward: number, strike: number, iv: number, years: number): { value: number; delta: number } {
  if (years <= 0 || iv <= 0) return { value: Math.max(0, forward - strike), delta: forward > strike ? 1 : 0 };
  const v = iv * Math.sqrt(years);
  const d1 = (Math.log(forward / strike) + (v * v) / 2) / v;
  const d2 = d1 - v;
  return { value: forward * normalCdf(d1) - strike * normalCdf(d2), delta: normalCdf(d1) };
}

/**
 * A Derive ticker in either of its shapes: the compact one (`b`, `a`, `B`, `A`, `M`, `I`, `option_pricing.d/i/f`)
 * and the long one (`best_bid_price`, `mark_price`, `option_pricing.delta/iv/forward_price`). A ticker with an IV
 * and no delta gets its delta from Black-76.
 */
export function parseTicker(name: string, t: any, years?: number): OptionQuote {
  const o = t.option_pricing ?? t.op ?? {};
  const index = finite(t.I, t.index_price);
  const forward = finite(o.f, o.forward_price, index);
  const iv = finite(o.i, o.iv, o.mark_iv);
  let delta = finite(o.d, o.delta);
  const strike = Number(name.split("-")[2]);
  if (!Number.isFinite(delta) && Number.isFinite(iv) && years !== undefined && forward > 0 && strike > 0) delta = black76Call(forward, strike, iv, years).delta;
  return {
    name,
    bid: finite(t.b, t.best_bid_price, 0),
    ask: finite(t.a, t.best_ask_price, 0),
    bidSize: finite(t.B, t.best_bid_amount, 0),
    askSize: finite(t.A, t.best_ask_amount, 0),
    mark: finite(t.M, t.mark_price, o.m, 0),
    index,
    forward,
    iv,
    delta,
  };
}

/** Derive's public JSON-RPC over HTTP. */
export class DeriveMarket implements MarketData {
  constructor(
    private readonly api = DERIVE_API,
    private readonly timeoutMs = 10_000,
    private readonly fetchImpl: typeof fetch = fetch,
  ) {}

  private async call(method: string, params: unknown): Promise<any> {
    const response = await this.fetchImpl(`${this.api}/${method}`, {
      method: "POST",
      headers: { "content-type": "application/json", "user-agent": "vanna-gamma-keeper" },
      body: JSON.stringify(params),
      signal: AbortSignal.timeout(this.timeoutMs),
    });
    const body: any = await response.json();
    if (body.error) throw new Error(`Derive ${method}: ${body.error.message ?? JSON.stringify(body.error)}`);
    return body.result;
  }

  async chain(currency: string, expiry: number): Promise<Map<string, OptionQuote>> {
    const result = await this.call("public/get_tickers", { instrument_type: "option", currency, expiry_date: yyyymmdd(expiry) });
    const tickers: Record<string, any> = result?.tickers ?? result ?? {};
    const years = Math.max(0, expiry - Date.now() / 1000) / (365 * 86_400);
    return new Map(Object.entries(tickers).map(([name, t]) => [name, parseTicker(name, t, years)]));
  }
}

/** One fetch per currency and expiry within a tick. */
export class TickMarket {
  private readonly chains = new Map<string, Promise<Map<string, OptionQuote>>>();
  readonly failures: string[] = [];

  constructor(private readonly market: MarketData) {}

  async quote(currency: string, expiry: number, name: string): Promise<OptionQuote | undefined> {
    const key = `${currency}:${expiry}`;
    if (!this.chains.has(key)) {
      this.chains.set(
        key,
        this.market.chain(currency, expiry).catch((error) => {
          this.failures.push(`${key}: ${(error as Error).message}`);
          return new Map();
        }),
      );
    }
    return (await this.chains.get(key)!).get(name);
  }
}
