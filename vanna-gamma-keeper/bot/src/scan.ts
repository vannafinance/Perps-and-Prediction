/**
 * The market as the strategy sees it, from Derive alone (no chain, no vault): every call 5% to 25% out of the money
 * expiring within eight days, weighed as a write (`evaluateWrite`) against the volatility forecast, with the regime.
 * The vault's own caps and the venue's listed series narrow this further on chain; `plan` shows that.
 */
import { DEFAULT_FEES, OptionQuote } from "./derive";
import { evaluateWrite, WriteEval } from "./edge";
import { black76, YEAR_SECS } from "./greeks";
import { MarketData, MarketFeed, TickMarket } from "./market";
import { backwardation, Strategy } from "./strategy";
import { forecastVol, pct, regime, VolView } from "./vol";

export interface ScanTerms {
  /** The vault's strike band and longest expiry, and its collateral floor, in bps of spot. */
  minStrikeBps: number;
  maxStrikeBps: number;
  maxExpiryDays: number;
  callCollateralBps: number;
  /** The venue's initial requirement over a call's value (bps of spot), its spread per contract, the vault's margin floor. */
  shortInitialBps: number;
  venueSpread: number;
  marginBps: number;
}

/** The launch caps (`config/gamma-vaults.json` in the core repo) and the venue's defaults. */
export const DEFAULT_SCAN: ScanTerms = { minStrikeBps: 500, maxStrikeBps: 2_500, maxExpiryDays: 8, callCollateralBps: 4_000, shortInitialBps: 2_500, venueSpread: 0, marginBps: 5_000 };

export interface ScanRow extends WriteEval {
  ask: number;
  askIv: number;
  openInterest: number;
  /** Within the strategy's delta band, IV floor and book width: a call it would weigh, paying or not. */
  eligible: boolean;
}

export interface ScanResult {
  currency: string;
  spot: number;
  vol: VolView | string;
  calm: { calm: boolean; notes: string[] };
  atm: { expiry: number; iv: number }[];
  rows: ScanRow[];
}

export async function scanMarket(market: MarketData, currency: string, now: number, s: Strategy, t: ScanTerms = DEFAULT_SCAN): Promise<ScanResult> {
  const feed = new MarketFeed(market);
  const [vol, fees] = await Promise.all([feed.vol(currency, now, s.jumpWindowMins * 60), feed.feesFor(currency)]);
  const expiries = [...new Set([...fees.keys()].map((name) => name.split("-")[1]))]
    .map((date) => Date.UTC(Number(date.slice(0, 4)), Number(date.slice(4, 6)) - 1, Number(date.slice(6, 8)), 8) / 1000)
    .filter((e) => e > now && e <= now + t.maxExpiryDays * 86_400)
    .sort((a, b) => a - b);
  const tick = new TickMarket(market, now);
  const rows: ScanRow[] = [];
  const atm: { expiry: number; iv: number }[] = [];
  let spot = typeof vol === "string" ? NaN : vol.spot;
  for (const expiry of expiries) {
    const chain = await tick.chain(currency, expiry);
    const iv = await tick.atmIv(currency, expiry);
    if (iv !== undefined) atm.push({ expiry, iv });
    for (const q of chain.values()) {
      if (!q.isCall) continue;
      if (q.index > 0) spot = q.index;
      const S = q.index > 0 ? q.index : spot;
      if (!(S > 0) || q.strike < S * (1 + t.minStrikeBps / 10_000) || q.strike > S * (1 + t.maxStrikeBps / 10_000)) continue;
      rows.push(weigh(q, S, expiry, now, vol, fees.get(q.name) ?? DEFAULT_FEES, s, t));
    }
  }
  const calm = typeof vol === "string" ? { calm: false, notes: [vol] } : regime(vol, now, { stressRatio: s.stressRatio, jumpSigmas: s.jumpSigmas, maxCandleAgeSecs: s.maxCandleAgeSecs });
  const inverted = backwardation(new Map(atm.map((a) => [a.expiry, a.iv])), now, s.maxBackwardationBps);
  if (inverted) {
    calm.calm = false;
    calm.notes.push(inverted);
  }
  for (const failure of tick.failures) calm.notes.push(`Derive: ${failure}`);
  const rank = (r: ScanRow) => (r.failures.length === 0 ? 0 : r.eligible ? 1 : 2);
  rows.sort((a, b) => rank(a) - rank(b) || b.rocPerDay - a.rocPerDay);
  return { currency, spot, vol, calm, atm, rows };
}

function weigh(q: OptionQuote, spot: number, expiry: number, now: number, vol: VolView | string, fees: typeof DEFAULT_FEES, s: Strategy, t: ScanTerms): ScanRow {
  const sigma = typeof vol === "string" ? NaN : forecastVol(vol, (expiry - now) / 86_400, s.volBufferBps);
  const years = (expiry - now) / YEAR_SECS;
  const fairMark = Number.isFinite(q.iv) ? black76(q.forward, q.strike, q.iv, years).value : q.mark;
  const collateral = Math.max((spot * t.callCollateralBps) / 10_000, fairMark + (spot * t.shortInitialBps) / 10_000) + (spot * s.collateralExtraBps) / 10_000;
  const hedgeMargin = Math.max(0, q.delta) * s.hedgeRatio * spot * (Math.max(s.marginTargetBps, t.marginBps) / 10_000);
  const e = evaluateWrite({ quote: q, fees, expiry, now, spot, sigma, collateral, hedgeMargin, venueSpread: t.venueSpread, amount: Math.max(s.minWrite, 10 * s.minWrite) }, s);
  const wide = ((q.ask - q.bid) / ((q.ask + q.bid) / 2)) * 100;
  const before = e.failures.length;
  if (!(q.bid > 0) || !(q.ask > 0)) e.failures.unshift("Derive's book is empty");
  else if (wide > s.maxSpreadPct) e.failures.unshift(`Derive's book is ${wide.toFixed(0)}% wide`);
  if (!(q.delta >= s.minDelta && q.delta <= s.maxDelta)) e.failures.unshift(`delta ${q.delta.toFixed(2)} outside ${s.minDelta}..${s.maxDelta}`);
  if (!(q.iv >= s.minIv)) e.failures.unshift(`IV ${pct(q.iv)} under ${pct(s.minIv)}`);
  if (typeof vol === "string") e.failures.unshift("no volatility forecast");
  return { ...e, ask: q.ask, askIv: q.askIv, openInterest: q.openInterest, eligible: e.failures.length === before };
}

/** The scan as a table: every call the strategy would weigh, and the `others` best of the rest. */
export function formatScan(r: ScanResult, others = 5): string {
  const lines: string[] = [];
  lines.push(`${r.currency} at $${r.spot.toFixed(2)}`);
  if (typeof r.vol === "string") lines.push(`  volatility: ${r.vol}`);
  else {
    const v = r.vol;
    lines.push(`  realized: 1d ${pct(v.rv1d)}, 3d ${pct(v.rv3d)}, 7d ${pct(v.rv7d)}, 30d ${pct(v.rv30d)}; EWMA ${pct(v.ewma)}, Parkinson 7d ${pct(v.parkinson7d)}; largest 15-min move in the hour ${v.jumpSigmas.toFixed(1)}σ`);
  }
  lines.push(`  ATM IV by expiry: ${r.atm.map((a) => `${new Date(a.expiry * 1000).toISOString().slice(5, 10)} ${pct(a.iv)}`).join(", ") || "none"}`);
  lines.push(`  regime: ${r.calm.calm ? "calm: writes allowed" : `no writes: ${r.calm.notes.join("; ")}`}`);
  lines.push("");
  lines.push("  expiry  strike     delta  gamma$1%  theta/d   bid     bidIV  fcast  volEdge  netPrem  fair@f   edge    capital  ROC/day  APR      verdict");
  const weighed = r.rows.filter((e) => e.eligible);
  const rest = r.rows.filter((e) => !e.eligible);
  for (const e of [...weighed, ...rest.slice(0, others)]) {
    const gamma1 = (e.gamma * r.spot * r.spot) / 100;
    lines.push(
      [
        "  " + new Date(e.expiry * 1000).toISOString().slice(5, 10).padEnd(6),
        e.strike.toString().padStart(7),
        e.delta.toFixed(3).padStart(8),
        gamma1.toFixed(2).padStart(9),
        e.theta.toFixed(2).padStart(8),
        e.bid.toFixed(2).padStart(7),
        (e.bid > 0 ? pct(e.bidIv) : "-").padStart(7),
        pct(e.sigma).padStart(6),
        (e.bid > 0 ? `${(e.volEdge * 100).toFixed(1)}` : "-").padStart(8),
        e.netPremium.toFixed(2).padStart(8),
        e.fair.toFixed(2).padStart(8),
        e.edge.toFixed(2).padStart(7),
        e.capital.toFixed(0).padStart(9),
        `${(e.rocPerDay * 100).toFixed(3)}%`.padStart(8),
        pct(e.apr).padStart(8),
        "  " + (e.failures.length === 0 ? (r.calm.calm ? "WRITE" : "pays, but the regime says wait") : e.failures[0]),
      ].join(" "),
    );
  }
  if (rest.length > others) lines.push(`  ... and ${rest.length - others} more outside the strategy's delta band, IV floor or book width`);
  lines.push(`  ${weighed.length} of ${r.rows.length} calls in the strike band pass the strategy's filters; ${r.rows.filter((e) => e.failures.length === 0).length} pay`);
  return lines.join("\n");
}
