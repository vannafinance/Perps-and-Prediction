/**
 * How the keeper reads the market while it runs: Derive's chain for each expiry once a tick (`TickMarket`), and the
 * slower data kept between ticks (`MarketFeed`): the index's candles, refreshed every few minutes, and the
 * instruments' fees, every hour. A failed read leaves the last good data in place until it is too old to use.
 */
import { DeriveClient, Instrument, OptionQuote } from "./derive";
import { Candle, volView, VolView } from "./vol";

/** Derive, or a stand-in for it (the tests'). */
export interface MarketData {
  chain(currency: string, expiry: number, now?: number): Promise<Map<string, OptionQuote>>;
  instruments(currency: string): Promise<Map<string, Instrument>>;
  candles(currency: string, periodSecs: number, from: number, to: number): Promise<Candle[]>;
}

export const deriveMarket = (api?: string): MarketData => new DeriveClient(api);

/** One fetch per currency and expiry within a tick. */
export class TickMarket {
  private readonly chains = new Map<string, Promise<Map<string, OptionQuote>>>();
  readonly failures: string[] = [];

  constructor(
    private readonly market: MarketData,
    private readonly now: number,
  ) {}

  chain(currency: string, expiry: number): Promise<Map<string, OptionQuote>> {
    const key = `${currency}:${expiry}`;
    if (!this.chains.has(key)) {
      this.chains.set(
        key,
        this.market.chain(currency, expiry, this.now).catch((error) => {
          this.failures.push(`${key}: ${(error as Error).message}`);
          return new Map();
        }),
      );
    }
    return this.chains.get(key)!;
  }

  async quote(currency: string, expiry: number, name: string): Promise<OptionQuote | undefined> {
    return (await this.chain(currency, expiry)).get(name);
  }

  /** The at-the-money IV of an expiry: the call or put nearest the forward with a usable IV. */
  async atmIv(currency: string, expiry: number): Promise<number | undefined> {
    let best: OptionQuote | undefined;
    for (const q of (await this.chain(currency, expiry)).values()) {
      if (!Number.isFinite(q.iv) || !(q.forward > 0)) continue;
      if (!best || Math.abs(q.strike - q.forward) < Math.abs(best.strike - best.forward)) best = q;
    }
    return best?.iv;
  }
}

interface Cached<T> {
  value?: T;
  fetchedAt: number;
  error?: string;
}

export interface FeedSettings {
  /** Refresh intervals, in seconds of wall time. */
  candleRefreshSecs: number;
  feeRefreshSecs: number;
}

export const DEFAULT_FEED: FeedSettings = { candleRefreshSecs: 300, feeRefreshSecs: 3_600 };

/** Candles and fees per currency, kept between ticks. */
export class MarketFeed {
  private readonly hourly = new Map<string, Cached<Candle[]>>();
  private readonly quarter = new Map<string, Cached<Candle[]>>();
  private readonly fees = new Map<string, Cached<Map<string, Instrument>>>();

  constructor(
    private readonly market: MarketData,
    private readonly settings: FeedSettings = DEFAULT_FEED,
    private readonly clock: () => number = () => Date.now() / 1000,
  ) {}

  private async refresh<T>(cache: Map<string, Cached<T>>, key: string, every: number, load: () => Promise<T>): Promise<Cached<T>> {
    const held = cache.get(key);
    if (held?.value !== undefined && this.clock() - held.fetchedAt < every) return held;
    try {
      const value = await load();
      const fresh = { value, fetchedAt: this.clock() };
      cache.set(key, fresh);
      return fresh;
    } catch (error) {
      const kept = { value: held?.value, fetchedAt: held?.fetchedAt ?? 0, error: (error as Error).message };
      cache.set(key, kept);
      return kept;
    }
  }

  /**
   * The currency's volatility as of `now` (the chain's time: the candles must reach it): a month of hourly candles
   * and three days of 15-minute ones.
   */
  async vol(currency: string, now: number, jumpWindowSecs: number): Promise<VolView | string> {
    const every = this.settings.candleRefreshSecs;
    const [h, q] = await Promise.all([
      this.refresh(this.hourly, currency, every, () => this.market.candles(currency, 3_600, now - 31 * 86_400, now)),
      this.refresh(this.quarter, currency, every, () => this.market.candles(currency, 900, now - 3 * 86_400 - 900, now)),
    ]);
    if (!h.value || !q.value) return `no index candles for ${currency}: ${h.error ?? q.error ?? "none served"}`;
    try {
      return volView(h.value, q.value, jumpWindowSecs);
    } catch (error) {
      return `${currency} candles: ${(error as Error).message}`;
    }
  }

  /** Derive's live options of `currency` and their fees, by instrument name (empty when Derive cannot be read). */
  async feesFor(currency: string): Promise<Map<string, Instrument>> {
    return (await this.refresh(this.fees, currency, this.settings.feeRefreshSecs, () => this.market.instruments(currency))).value ?? new Map();
  }
}
