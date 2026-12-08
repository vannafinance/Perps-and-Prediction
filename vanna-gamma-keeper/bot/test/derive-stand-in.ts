/**
 * Derive as the tests serve it: what `public/get_tickers`, `public/get_all_instruments` and
 * `public/get_index_chart_data` would return for a market the test sets. Prices and greeks come from Black-76 at the
 * test's spot and implied volatility, the bid at `ivSpread` under it and the ask at `ivSpread` over (as Derive's
 * market makers quote volatility, not price). The index candles move at the test's realized volatility, so the
 * keeper's forecast sees exactly the market the test describes:
 *
 * - each candle's return is ±σ√Δt, alternating, so close-to-close and EWMA volatility are σ exactly, and each high and
 *   low sit so that Parkinson's estimate is σ too;
 * - `rvRecent` sets σ over the last three days (a change of regime), `jump` puts one move into the last 15 minutes;
 * - the last close is the test's spot.
 */
import { DEFAULT_FEES, Fees, Instrument, instrumentName, OptionQuote, parseTicker } from "../src/derive";
import { black76, YEAR_SECS } from "../src/greeks";
import { MarketData } from "../src/market";
import { Candle } from "../src/vol";

export class DeriveStandIn implements MarketData {
  spot: number;
  /** Mark IV, and the bid and ask that many volatility points under and over it. */
  iv = 0.6;
  ivSpread = 0.02;
  /** The index's realized volatility, and over the last three days if different. */
  rv = 0.45;
  rvRecent: number | undefined;
  /** A move, as a fraction, in the last 15-minute candle. */
  jump = 0;
  /** Derive unreachable: every call fails. */
  down = false;
  fees: Fees = DEFAULT_FEES;
  calls = { chain: 0, instruments: 0, candles: 0 };

  constructor(
    spot: number,
    private readonly strikes: number[],
    private readonly expiries: () => number[],
    private readonly now: () => number,
    readonly currency = "ETH",
  ) {
    this.spot = spot;
  }

  private check(currency: string) {
    if (this.down) throw new Error("Derive public/get_tickers: fetch failed");
    if (currency !== this.currency) throw new Error(`the stand-in serves ${this.currency}, not ${currency}`);
  }

  /** The ticker Derive would serve for a call, in its compact shape, read by the keeper's own parser. */
  quote(expiry: number, strike: number): OptionQuote {
    const years = Math.max(0, expiry - this.now()) / YEAR_SECS;
    const at = (iv: number) => black76(this.spot, strike, iv, years);
    const mark = at(this.iv);
    const bid = at(Math.max(0.01, this.iv - this.ivSpread)).value;
    const ask = at(this.iv + this.ivSpread).value;
    const ticker = {
      b: bid.toFixed(4),
      a: ask.toFixed(4),
      B: "100",
      A: "100",
      M: mark.value.toFixed(4),
      I: this.spot.toString(),
      option_pricing: {
        d: mark.delta.toFixed(5),
        g: mark.gamma.toFixed(8),
        t: mark.theta.toFixed(5),
        v: mark.vega.toFixed(5),
        i: this.iv.toString(),
        bi: Math.max(0.01, this.iv - this.ivSpread).toString(),
        ai: (this.iv + this.ivSpread).toString(),
        f: this.spot.toString(),
        m: mark.value.toFixed(4),
      },
      stats: { oi: "250" },
    };
    const name = instrumentName(this.currency, expiry, BigInt(Math.round(strike * 1e6)), true);
    // Derive's names carry the date; the venue's expiry is the time the series' greeks are priced to.
    return { ...parseTicker(name, ticker, this.now()), expiry };
  }

  async chain(currency: string, expiry: number): Promise<Map<string, OptionQuote>> {
    this.calls.chain++;
    this.check(currency);
    return new Map(this.strikes.map((k) => this.quote(expiry, k)).map((q) => [q.name, q]));
  }

  async instruments(currency: string): Promise<Map<string, Instrument>> {
    this.calls.instruments++;
    this.check(currency);
    const out = new Map<string, Instrument>();
    for (const expiry of this.expiries()) {
      for (const k of this.strikes) {
        const strike = BigInt(Math.round(k * 1e6));
        out.set(instrumentName(currency, expiry, strike, true), { ...this.fees, expiry, strike, isCall: true });
      }
    }
    return out;
  }

  async candles(currency: string, periodSecs: number, from: number, to: number): Promise<Candle[]> {
    this.calls.candles++;
    this.check(currency);
    const first = Math.ceil(from / periodSecs) * periodSecs;
    const last = Math.floor(to / periodSecs) * periodSecs;
    const starts: number[] = [];
    for (let t = first; t <= last; t += periodSecs) starts.push(t);
    const step = (t: number) => (this.rvRecent !== undefined && t >= to - 3 * 86_400 ? this.rvRecent : this.rv) * Math.sqrt(periodSecs / YEAR_SECS);
    const out: Candle[] = [];
    let close = this.spot;
    for (let i = starts.length - 1; i >= 0; i--) {
      const t = starts[i];
      const size = step(t);
      let r = ((t / periodSecs) % 2 === 0 ? 1 : -1) * size;
      if (i === starts.length - 1 && this.jump !== 0) r = Math.log(1 + this.jump);
      const open = close / Math.exp(r);
      // ln(H/L) = |r| + 2h with h = (√(4 ln 2) − 1) σ√Δt / 2: Parkinson's estimate is σ.
      const h = ((Math.sqrt(4 * Math.LN2) - 1) * size) / 2;
      out.push({ t, open, high: Math.max(open, close) * Math.exp(h), low: Math.min(open, close) * Math.exp(-h), close });
      close = open;
    }
    return out.reverse();
  }
}
