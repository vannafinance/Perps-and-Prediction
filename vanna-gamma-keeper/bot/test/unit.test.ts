/**
 * The keeper's pieces on their own: the option math, the volatility forecast and regime, the edge of a write, Derive's
 * data as the keeper reads it, the config, and the market scan.
 */
import assert from "node:assert/strict";
import { test } from "node:test";
import { DEFAULT_FEES, DeriveClient, deriveFee, expiryOf, instrumentName, parseTicker } from "../src/derive";
import { bookGreeks, evaluateHold, evaluateWrite, hedgeCost } from "../src/edge";
import { black76, breakevenMove, gammaLoss, impliedVol, normCdf, YEAR_SECS } from "../src/greeks";
import { checkStrategy, loadKeeperConfig, vaultSpecs } from "../src/config";
import { formatScan, scanMarket } from "../src/scan";
import { backwardation, DEFAULT_STRATEGY, Strategy } from "../src/strategy";
import { bpsOf, perContract, perContractUp, SeriesView, spread, valueCap } from "../src/venue";
import { ewmaVol, forecastVol, horizonWeights, parkinsonVol, realizedVol, regime, volView } from "../src/vol";
import { DeriveStandIn } from "./derive-stand-in";
import { AccountInfo, Connection, Keypair, PublicKey } from "@solana/web3.js";
import { utils } from "@coral-xyz/anchor";
import { passes, RpcChain } from "../src/io";

const close = (actual: number, expected: number, tolerance: number, what: string) =>
  assert.ok(Math.abs(actual - expected) <= tolerance, `${what}: ${actual} is not within ${tolerance} of ${expected}`);
const rel = (actual: number, expected: number, share: number, what: string) => close(actual, expected, Math.abs(expected) * share, what);

/* OPTION MATH */

test("Black-76 matches Derive's own greeks for a live ETH call", () => {
  // ETH-20261211-1650-C as Derive's public/get_tickers served it at 1796666090.32: forward 1450.5, mark IV 90.44%.
  const years = (Date.UTC(2026, 11, 11, 8) / 1000 - 1796666090.32) / YEAR_SECS;
  const g = black76(1450.5, 1650, 0.9044, years);
  rel(g.delta, 0.08197, 0.003, "delta");
  rel(g.gamma, 0.00116439, 0.003, "gamma");
  rel(g.theta, -2.74528, 0.003, "theta per day");
  rel(g.vega, 0.21775, 0.003, "vega per point");
});

test("Black-76 holds its identities: parity, the implied volatility round trip, and theta paying for gamma at the implied volatility", () => {
  const [F, K, sigma, T] = [3_500, 3_700, 0.6, 7 / 365];
  const call = black76(F, K, sigma, T, true);
  const put = black76(F, K, sigma, T, false);
  close(call.value - put.value, F - K, 1e-6, "call − put = F − K");
  close(call.delta - put.delta, 1, 1e-9, "call delta − put delta = 1");
  close(impliedVol(call.value, F, K, T), sigma, 1e-6, "IV of the price is the volatility");
  assert.ok(Number.isNaN(impliedVol(0, F, K, T)), "no volatility gives a zero price");
  // A delta-hedged option at its own implied volatility breaks even: theta is the day's expected gamma cost.
  close(call.theta + gammaLoss(call.gamma, F, sigma, 1), 0, 1e-9, "theta + ½ΓS²σ²/365 = 0");
  close(gammaLoss(call.gamma, F, sigma, 3), 9 * gammaLoss(call.gamma, F, sigma, 1), 1e-9, "a 3σ day costs nine times a 1σ day");
  close(breakevenMove(F, sigma), (F * sigma) / Math.sqrt(365), 1e-12, "breakeven move");
  close(normCdf(0), 0.5, 1e-9, "N(0)");
  close(normCdf(1.96), 0.975, 1e-4, "N(1.96)");
  const expired = black76(F, K, sigma, 0);
  assert.deepEqual([expired.value, expired.delta, expired.gamma], [0, 0, 0], "expired out of the money: worthless");
});

/* VOLATILITY */

const now = 1_800_000_000;
async function candlesAt(rv: number, opts: { rvRecent?: number; jump?: number } = {}) {
  const d = new DeriveStandIn(3_500, [], () => [], () => now);
  d.rv = rv;
  d.rvRecent = opts.rvRecent;
  d.jump = opts.jump ?? 0;
  return { hourly: await d.candles("ETH", 3_600, now - 31 * 86_400, now), quarter: await d.candles("ETH", 900, now - 3 * 86_400 - 900, now) };
}
const viewAt = async (rv: number, opts: { rvRecent?: number; jump?: number } = {}) => {
  const { hourly, quarter } = await candlesAt(rv, opts);
  return volView(hourly, quarter, 3_600);
};

test("each estimator reads the realized volatility the candles move at", async () => {
  const { hourly, quarter } = await candlesAt(0.5);
  close(realizedVol(hourly, 3_600), 0.5, 1e-9, "close to close, hourly");
  close(realizedVol(quarter, 900), 0.5, 1e-9, "close to close, 15 minutes");
  close(parkinsonVol(hourly, 3_600), 0.5, 1e-9, "Parkinson");
  close(ewmaVol(hourly, 3_600, 86_400), 0.5, 1e-9, "EWMA");
  const v = volView(hourly, quarter);
  for (const [name, x] of Object.entries({ rv1d: v.rv1d, rv3d: v.rv3d, rv7d: v.rv7d, rv30d: v.rv30d, ewma: v.ewma, parkinson7d: v.parkinson7d })) close(x, 0.5, 1e-9, name);
  close(v.spot, 3_500, 1e-9, "the last close is the spot");
  close(v.jumpSigmas, 1, 1e-9, "every 15 minutes one deviation");
  assert.throws(() => volView(hourly.slice(0, 10), quarter), /too few candles/);
});

test("the forecast leans on the near term for near expiries, and a seller's buffer goes on top", async () => {
  for (const days of [0.5, 2, 7]) assert.equal(horizonWeights(days).reduce((a, b) => a + b, 0).toFixed(9), "1.000000000");
  const calm = await viewAt(0.5);
  close(forecastVol(calm, 7, 0), 0.5, 1e-9, "flat volatility forecasts itself");
  close(forecastVol(calm, 7, 500), 0.525, 1e-9, "5% buffer");
  const spike = await viewAt(0.4, { rvRecent: 0.8 });
  assert.ok(forecastVol(spike, 1, 0) > forecastVol(spike, 7, 0), "a recent spike weighs more on tomorrow's expiry than next week's");
  assert.ok(forecastVol(spike, 7, 0) > 0.4, "and lifts both above the month's");
});

test("the regime: calm, a stress spike, a jump, stale candles", async () => {
  const s = { stressRatio: 1.5, jumpSigmas: 4, maxCandleAgeSecs: 7_200 };
  const calm = await viewAt(0.5);
  assert.deepEqual(regime(calm, now, s), { calm: true, notes: [] });
  const spike = await viewAt(0.4, { rvRecent: 0.9 });
  const r = regime(spike, now, s);
  assert.equal(r.calm, false);
  assert.match(r.notes[0], /^stress: realized 90\.0% over the last days against/);
  const jump = await viewAt(0.5, { jump: 0.02 });
  assert.match(regime(jump, now, s).notes.join(), /a jump: a [\d.]+σ 15-minute move within the hour/);
  assert.match(regime(calm, now + 3 * 3_600, s).notes.join(), /the index candles are \d+ minutes old/);
});

test("the term structure warns when the near expiry prices an event", () => {
  const atm = new Map([
    [now + 86_400, 0.95],
    [now + 7 * 86_400, 0.7],
  ]);
  assert.match(backwardation(atm, now, 1_500)!, /ATM IV 95\.0% is over the .* expiry's 70\.0% by more than 15%: the market prices a near event/);
  assert.equal(backwardation(new Map([...atm].map(([e, iv]) => [e, iv === 0.95 ? 0.78 : iv])), now, 1_500), undefined, "11% over: normal");
  assert.equal(backwardation(new Map([[now + 86_400, 2]]), now, 1_500), undefined, "one expiry: no term structure");
});

/* THE EDGE OF A WRITE */

const quoteAt = (iv: number, spread = 0.02, spot = 3_500, strike = 3_700, days = 7) => {
  const d = new DeriveStandIn(spot, [strike], () => [], () => now);
  d.iv = iv;
  d.ivSpread = spread;
  return d.quote(now + days * 86_400, strike);
};
const terms = (iv: number, sigma: number) => {
  const quote = quoteAt(iv);
  return { quote, fees: DEFAULT_FEES, expiry: now + 7 * 86_400, now, spot: 3_500, sigma, collateral: 1_417.5, hedgeMargin: 650, venueSpread: 0.2, amount: 20 };
};

test("a write pays when the bid's volatility is over the forecast by more than its costs, and is measured on its capital", () => {
  const rich = evaluateWrite(terms(0.6, 0.4725), DEFAULT_STRATEGY);
  assert.deepEqual(rich.failures, [], rich.failures.join("; "));
  close(rich.volEdge, 0.58 - 0.4725, 1e-9, "bid IV less forecast");
  // The edge is about vega × the volatility points the bid pays over the forecast, less fee, spread and hedging.
  const approx = rich.vega * (rich.volEdge * 100) - rich.fee - 0.2 - rich.hedgeCost;
  rel(rich.edge, approx, 0.1, "edge ≈ vega × volatility edge − costs");
  close(rich.rocPerDay, rich.edge / (1_417.5 + 650) / 7, 1e-9, "ROC per day");
  close(rich.apr, rich.rocPerDay * 365, 1e-12, "APR");
  close(rich.fee, deriveFee(DEFAULT_FEES, 3_500, rich.bid, 20) / 20, 1e-12, "Derive's fee per call");
  assert.ok(rich.thetaGamma > 1, "theta covers the forecast's gamma cost");

  const fair = evaluateWrite(terms(0.6, 0.58), DEFAULT_STRATEGY);
  assert.ok(fair.edge < 0, "at the bid's own volatility the costs make it a loser");
  assert.match(fair.failures.join(), /bid IV 58\.0% is not 5\.0% over the forecast 58\.0%/);
  assert.match(fair.failures.join(), /no edge/);

  const thin = evaluateWrite(terms(0.6, 0.52), { ...DEFAULT_STRATEGY, minEdgeShareBps: 9_000 });
  assert.match(thin.failures.join(), /edge \$[\d.]+ is under 90% of the \$[\d.]+ premium/);
});

test("hedging costs grow with delta and gamma; holding flips to a buy-back once the ask is under the forecast's value", () => {
  assert.equal(hedgeCost(0.3, 0.001, 3_500, 0.5, 7 / 365, { hedgeRatio: 0, perpCostBps: 6 }), 0, "no hedge, no cost");
  assert.ok(hedgeCost(0.3, 0.001, 3_500, 0.5, 7 / 365, { hedgeRatio: 1, perpCostBps: 6 }) > hedgeCost(0.1, 0.001, 3_500, 0.5, 7 / 365, { hedgeRatio: 1, perpCostBps: 6 }));
  const hold = (sigma: number) => evaluateHold({ ...terms(0.6, sigma), collateral: 1_417.5 }, DEFAULT_STRATEGY);
  assert.ok(hold(0.45).coverEdge < 0, "the market still overpays: keep it");
  assert.ok(hold(0.9).coverEdge > 0, "the forecast is over the ask: buying back saves money");
  close(hold(0.45).thetaYieldBps, (-quoteAt(0.6).theta / 1_417.5) * 10_000, 1e-9, "theta in bps of collateral");
  const book = bookGreeks([{ contracts: 10, quote: quoteAt(0.6), sigma: 0.5 }], 2.5, 3_500, DEFAULT_STRATEGY);
  close(book.netDelta, 2.5 - 10 * quoteAt(0.6).delta, 1e-9, "perp less the calls' delta");
  assert.ok(book.theta > 0 && book.vega < 0 && book.dollarGamma < 0, "short gamma: earns theta, short vega, negative gamma");
});

/* DERIVE */

test("Derive's tickers read in both shapes, greeks from Black-76 where Derive gives none", () => {
  const t = Date.UTC(2026, 11, 4, 8) / 1000;
  const compact = parseTicker("ETH-20261211-3700-C", { b: "40.1", a: "42.3", B: "12", A: "9", M: "41.2", I: "3500", option_pricing: { d: "0.2650", g: "0.0011", t: "-6.8", v: "1.59", i: "0.6", bi: "0.58", ai: "0.62", f: "3501" }, stats: { oi: "120" } }, t);
  assert.deepEqual([compact.bid, compact.ask, compact.mark, compact.delta, compact.gamma, compact.theta, compact.vega, compact.iv, compact.bidIv, compact.forward, compact.openInterest], [40.1, 42.3, 41.2, 0.265, 0.0011, -6.8, 1.59, 0.6, 0.58, 3501, 120]);
  assert.equal(compact.expiry, Date.UTC(2026, 11, 11, 8) / 1000, "Derive's expiries are 08:00 UTC");
  const long = parseTicker("ETH-20261211-3700-C", { best_bid_price: "40", best_ask_price: "42", mark_price: "41", index_price: "3500", option_pricing: { iv: "0.6", forward_price: "3500" } }, t);
  const model = black76(3_500, 3_700, 0.6, 7 / 365);
  close(long.delta, model.delta, 1e-12, "delta from Black-76");
  close(long.gamma, model.gamma, 1e-12, "gamma from Black-76");
  close(black76(3_500, 3_700, long.bidIv, 7 / 365).value, 40, 1e-4, "bid IV from the bid");
  const empty = parseTicker("ETH-20261211-3700-C", { b: null, a: "0", I: "3500", option_pricing: {} }, t);
  assert.equal(empty.bid, 0);
  assert.ok(Number.isNaN(empty.iv), "no IV is NaN, never zero");
  assert.equal(instrumentName("ETH", 1_765_440_000, 3_700_000_000n, true), "ETH-20251211-3700-C");
  assert.equal(instrumentName("SOL", 1_765_440_000, 112_500_000n, false), "SOL-20251211-112.5-P");
  assert.equal(expiryOf("BTC-20261225-100000-C"), Date.UTC(2026, 11, 25, 8) / 1000);
});

test("Derive's fee: a base fee per trade plus the smaller of its rate on the index and its cap on the price", () => {
  close(deriveFee(DEFAULT_FEES, 3_500, 40, 10), 0.5 + 0.0003 * 3_500 * 10, 1e-12, "the index rate");
  close(deriveFee(DEFAULT_FEES, 3_500, 0.4, 10), 0.5 + 0.125 * 0.4 * 10, 1e-12, "capped at 12.5% of a cheap option's price");
  assert.equal(deriveFee(DEFAULT_FEES, 3_500, 40, 0), 0);
});

test("the Derive client reads tickers, instruments and candles, and retries what fails on the network", async () => {
  const calls: string[] = [];
  let failures = 1;
  const fetchStub = (async (url: string, init: any) => {
    const method = url.split("/v3/")[1];
    calls.push(method);
    const params = JSON.parse(init.body);
    if (method === "public/get_tickers" && failures-- > 0) return new Response("bad gateway", { status: 502 });
    const result =
      method === "public/get_tickers"
        ? { tickers: { [`ETH-${params.expiry_date}-3700-C`]: { b: "40", a: "42", M: "41", I: "3500", option_pricing: { i: "0.6", f: "3500", d: "0.27" } } } }
        : method === "public/get_all_instruments"
          ? {
              instruments: [
                {
                  instrument_name: "ETH-20261211-3700-C",
                  is_active: true,
                  taker_fee_rate: "0.0003",
                  base_fee: "0.5",
                  mark_price_fee_rate_cap: "0.125",
                  amount_step: "0.01",
                  minimum_amount: "0.1",
                  option_details: { index: "ETH-USD", expiry: 1_796_976_000, strike: "3700.5", option_type: "C", settlement_price: null },
                },
                { instrument_name: "ETH-20261211-3800-C", is_active: false, option_details: { index: "ETH-USD", expiry: 1_796_976_000, strike: "3800", option_type: "C" } },
                { instrument_name: "ETH-20261211-3900-C", is_active: true, option_details: null },
              ],
            }
          : [
              { timestamp_bucket: 7_200, open_price: "1", high_price: "2", low_price: "1", close_price: "2" },
              { timestamp_bucket: 3_600, open_price: "1", high_price: "1", low_price: "1", close_price: "1" },
            ];
    return new Response(JSON.stringify({ result }), { status: 200 });
  }) as unknown as typeof fetch;
  const client = new DeriveClient("https://api.derive.xyz/v3", 1_000, fetchStub);
  const chain = await client.chain("ETH", Date.UTC(2026, 11, 11, 8) / 1000, Date.UTC(2026, 11, 4, 8) / 1000);
  assert.deepEqual([...chain.keys()], ["ETH-20261211-3700-C"]);
  assert.equal(chain.get("ETH-20261211-3700-C")!.delta, 0.27);
  assert.deepEqual(calls.slice(0, 2), ["public/get_tickers", "public/get_tickers"], "a 502 is retried");
  const fees = await client.instruments("ETH");
  assert.deepEqual([...fees.keys()], ["ETH-20261211-3700-C"], "inactive instruments, and any without option details, are left out");
  const listing = fees.get("ETH-20261211-3700-C")!;
  assert.deepEqual([listing.expiry, listing.strike, listing.isCall], [1_796_976_000, 3_700_500_000n, true], "the keys the venue lists its series by");
  const candles = await client.candles("ETH", 3_600, 0, 10_000);
  assert.deepEqual(candles.map((c) => c.t), [3_600, 7_200], "sorted by time");
  const refusing = new DeriveClient("https://api.derive.xyz/v3", 1_000, (async () => new Response(JSON.stringify({ error: { message: "Invalid params" } }))) as unknown as typeof fetch);
  await assert.rejects(refusing.chain("ETH", 0), /Derive public\/get_tickers: Invalid params/);
});

/* CONFIG AND THE VENUE'S ARITHMETIC */

test("the strategy settings are checked, and the keeper runs the vaults the config lists", () => {
  const cfg = loadKeeperConfig();
  assert.deepEqual(vaultSpecs(cfg).map((s) => s.symbol).sort(), ["BTC", "ETH", "SOL"]);
  assert.deepEqual(vaultSpecs(cfg, "eth, btc").map((s) => s.symbol), ["ETH", "BTC"]);
  assert.throws(() => vaultSpecs(cfg, "DOGE"), /no DOGE vault/);
  const sol = vaultSpecs(cfg, "SOL")[0];
  assert.deepEqual([sol.strategy.amountStep, sol.strategy.minWrite, sol.currency], [0.1, 1, "SOL"], "Derive's SOL amount step and minimum");
  const bad = (change: Partial<Strategy>) => () => checkStrategy("ETH", { ...DEFAULT_STRATEGY, ...change });
  assert.doesNotThrow(bad({}));
  assert.throws(bad({ maxDelta: DEFAULT_STRATEGY.closeDelta + 0.01 }), /deltas/, "a write past the buy-back line");
  assert.throws(bad({ minDelta: 0.5 }), /deltas/);
  assert.throws(bad({ hedgeRatio: 1.5 }), /hedgeRatio/);
  assert.throws(bad({ marginTargetBps: 500 }), /marginTargetBps/);
  assert.throws(bad({ utilizationBps: 12_000 }), /utilizationBps/);
  assert.throws(bad({ minWrite: 0.001 }), /minWrite/);
  assert.throws(bad({ stressRatio: 0.9 }), /stressRatio/);
  assert.throws(bad({ fullSizeVolEdge: 0.01 }), /fullSizeVolEdge/);
  assert.throws(bad({ gammaCoverBps: 5_000 }), /gammaCoverBps/);
  assert.throws(() => checkStrategy("ETH", { ...DEFAULT_STRATEGY, typo: 1 } as any), /unknown settings typo/);
});

test("the venue's arithmetic rounds as the venue rounds", () => {
  const limits = { spreadPerContract: 200_000n, shortInitialBps: 2_500n, shortMaintenanceBps: 1_500n } as any;
  assert.equal(spread(limits, 1n), 1n, "the spread rounds up");
  assert.equal(spread(limits, 1_500_000n), 300_000n);
  assert.equal(perContract(999_999n, 1n), 0n, "a price per contract rounds down");
  assert.equal(perContractUp(999_999n, 1n), 1n);
  const call = { isCall: true, strike: 3_700_000_000n } as SeriesView;
  assert.equal(valueCap(call, 3_500_000_000n, limits), bpsOf(3_500_000_000n, 1_000n), "out of the money: 10% of spot of time value at most");
  assert.equal(valueCap(call, 5_000_000_000n, limits), 1_300_000_000n + 500_000_000n);
});

/* THE SCAN */

test("the scan weighs every call in the band as a write, the ones that pay first", async () => {
  const expiries = [now + 2 * 86_400, now + 7 * 86_400];
  const market = new DeriveStandIn(3_500, [3_600, 3_700, 3_800, 3_900, 4_000, 4_400, 5_000], () => expiries, () => now);
  market.iv = 0.65;
  market.rv = 0.45;
  const result = await scanMarket(market, "ETH", now, DEFAULT_STRATEGY);
  assert.equal(result.calm.calm, true, result.calm.notes.join());
  assert.ok(result.rows.every((r) => r.strike >= 3_675 && r.strike <= 4_375), "5% to 25% out of the money");
  const paying = result.rows.filter((r) => r.failures.length === 0);
  assert.ok(paying.length > 0, "at 63% bid against a 47% forecast some calls pay");
  assert.deepEqual(result.rows.slice(0, paying.length), paying, "the paying ones first");
  for (let i = 1; i < paying.length; i++) assert.ok(paying[i - 1].rocPerDay >= paying[i].rocPerDay, "best return per day first");
  const table = formatScan(result);
  assert.match(table, /regime: calm: writes allowed/);
  assert.match(table, /WRITE/);

  market.rvRecent = 1.0;
  const stressed = await scanMarket(market, "ETH", now, DEFAULT_STRATEGY);
  assert.equal(stressed.calm.calm, false);
  assert.match(formatScan(stressed), /no writes: stress/);
  assert.doesNotMatch(formatScan(stressed), / WRITE$/m);
});

test("on a node that serves no getProgramAccounts, the keeper reads the accounts a fallback names: a list of addresses, or those its anchor's transactions name", async () => {
  const program = Keypair.generate().publicKey;
  const vault = Keypair.generate().publicKey;
  const kind = Buffer.from([1, 2, 3, 4, 5, 6, 7, 8]);
  const data = (owner: PublicKey) => Buffer.concat([kind, owner.toBuffer()]);
  const [mine, othersVault, notProgram, missing, plain] = Array.from({ length: 5 }, () => Keypair.generate().publicKey);
  const accounts = new Map<string, AccountInfo<Buffer>>([
    [mine.toBase58(), { data: data(vault), owner: program, lamports: 1, executable: false, rentEpoch: 0 }],
    [othersVault.toBase58(), { data: data(Keypair.generate().publicKey), owner: program, lamports: 1, executable: false, rentEpoch: 0 }],
    [notProgram.toBase58(), { data: data(vault), owner: Keypair.generate().publicKey, lamports: 1, executable: false, rentEpoch: 0 }],
    [plain.toBase58(), { data: Buffer.alloc(0), owner: Keypair.generate().publicKey, lamports: 1, executable: false, rentEpoch: 0 }],
  ]);
  const calls = { programAccounts: 0, fetched: [] as number[], until: [] as (string | undefined)[], transactions: [] as string[] };
  const node = (refusal: string) =>
    ({
      getProgramAccounts: async () => {
        calls.programAccounts++;
        throw new Error(refusal);
      },
      getMultipleAccountsInfo: async (keys: PublicKey[]) => {
        calls.fetched.push(keys.length);
        return keys.map((k) => accounts.get(k.toBase58()) ?? null);
      },
      getSignaturesForAddress: async (_anchor: PublicKey, options: { until?: string }) => {
        calls.until.push(options.until);
        // Newest first; a failed transaction is not read.
        return options.until === "second" ? [] : [{ signature: "second", err: null }, { signature: "failed", err: { InstructionError: [0, "Custom"] } }, { signature: "first", err: null }];
      },
      getTransaction: async (signature: string) => {
        calls.transactions.push(signature);
        const keys = signature === "first" ? [plain, mine, notProgram] : [plain, othersVault, missing];
        return { transaction: { message: { staticAccountKeys: keys } }, meta: { loadedAddresses: { writable: [], readonly: [] } } };
      },
    }) as unknown as Connection;
  const filters = [{ memcmp: { offset: 0, bytes: utils.bytes.bs58.encode(kind) } }, { memcmp: { offset: 8, bytes: vault.toBase58() } }];
  assert.ok(passes(data(vault), filters) && !passes(data(program), filters) && !passes(Buffer.alloc(4), filters), "the node's own filters");

  const refused = 'failed to get accounts owned by program: 403 Forbidden: {"jsonrpc":"2.0","error":{"code":-32601,"message":"Method not available"}}';
  const io = new RpcChain(node(refused), 0, undefined, false);
  const listed = await io.programAccounts(program, filters, { addresses: async () => [mine, othersVault, notProgram, missing, mine] });
  assert.deepEqual(listed.map((a) => a.pubkey.toBase58()), [mine.toBase58()], "only the vault's own, once");
  assert.deepEqual(calls.fetched, [4], "each address fetched once");

  // The history: every successful transaction naming the anchor, read once; later reads start from the newest.
  const fromHistory = await io.programAccounts(program, filters, { history: vault });
  assert.deepEqual(fromHistory.map((a) => a.pubkey.toBase58()), [mine.toBase58()]);
  assert.deepEqual(calls.transactions.sort(), ["first", "second"], "the failed transaction is not read");
  calls.fetched = [];
  const again = await io.programAccounts(program, filters, { history: vault });
  assert.deepEqual(again.map((a) => a.pubkey.toBase58()), [mine.toBase58()]);
  assert.deepEqual(calls.until, [undefined, "second"], "the second read starts from the newest signature");
  assert.equal(calls.transactions.length, 2, "nothing read twice");
  assert.deepEqual(calls.fetched, [2], "accounts that exist and do not match are not fetched again; one not yet created is");
  assert.equal(calls.programAccounts, 1, "a node that refused once is not asked again");
  await assert.rejects(io.programAccounts(program, filters), /serves no getProgramAccounts/);

  // Any other failure is the node's, not a refusal: it surfaces, and the node is asked again next time.
  const flaky = new RpcChain(node("fetch failed"), 0, undefined, false);
  await assert.rejects(flaky.programAccounts(program, filters, { addresses: async () => [mine] }), /fetch failed/);
  await assert.rejects(flaky.programAccounts(program, filters, { addresses: async () => [mine] }), /fetch failed/);
  assert.equal(calls.programAccounts, 3);
});
