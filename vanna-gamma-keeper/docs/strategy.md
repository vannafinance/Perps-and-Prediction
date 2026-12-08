# The short gamma strategy

What the keeper does with a gamma vault and why. The code: `bot/src/edge.ts` (whether a trade pays), `bot/src/vol.ts`
(forecast and regime), `bot/src/strategy.ts` (the four phases), `bot/src/greeks.ts` (Black-76).

## 1. The position

The vault **sells out-of-the-money calls** on Vanna's options market and holds a **long Phoenix perp equal to their
delta**. The market's operator sells the same calls on Derive, so the vault gets Derive's bid (less Derive's fee and
the market's spread) and pays Derive's ask to buy back.

| | Short calls | Long perp | The book |
|---|---|---|---|
| Delta | −Δ per call | +1 per unit | about 0 |
| Gamma | −Γ | 0 | **short gamma**: every move makes the hedge stale |
| Theta | **+Θ** | 0 | **long theta**: paid every quiet day |
| Vega | −ν | 0 | **short vega**: loses when IV rises |

```
P&L per day ≈ Θ − ½ Γ S² r²                       r: the day's return
E[P&L/day]  ≈ ½ Γ S² (σ_implied² − σ_realized²) / 365
breakeven   = S × σ_implied / √365                 ETH at $3,500 and 60%: a $110 move (3.1%)
```

The trade is **selling implied volatility and buying realized**. Crypto IV is on average above the realized that
follows (the variance risk premium); that gap is the yield. The price is the tail: one gap move can give back months
of theta.

## 2. Short gamma and long gamma

Short gamma earns theta on quiet days and loses on large moves (the hedge buys high and sells low); long gamma is the
opposite. **The vault earns the gap, not the premium**: a weekly call 10% out of the money at 60% earns about $1 per
volatility point of edge, against $15 to $20 of premium. Unhedged, the same calls lost 17% to 19% in three of six
backtest years. The vault can only be short calls, so its long-gamma move is to **buy back and go flat** when realized
volatility rises past what the market charges.

## 3. When a write pays

Per contract, in dollars (`evaluateWrite`):

```
net premium = Derive bid − Derive fee − market spread
fair        = Black-76(F, K, σ_forecast, T)                 the expected payout at the forecast
hedge cost  = hedgeRatio × (2|Δ| + Γ S σ √T √(2/π)) × S × perpCostBps
edge        = net premium − fair − hedge cost               ≈ vega × (bid IV − σ_forecast) − costs
ROC per day = edge / (collateral + hedge margin) / days to expiry
```

A call is written only if all three gates hold, and among those that do, the best ROC per day wins:

| Gate | Setting |
|---|---|
| bid IV − forecast ≥ 5 points | `minVolEdge` |
| edge ≥ 25% of the net premium | `minEdgeShareBps` |
| edge ≥ 15% APR on capital | `minAprBps` |

## 4. Which calls

Delta 0.10 to 0.40 (`minDelta`, `maxDelta`), IV at least 30% (`minIv`), Derive's book at most 30% wide
(`maxSpreadPct`), at least 12 h before the cutoff (`minHoursToCutoff`). On chain the vault narrows this to strikes 5%
to 25% out of the money, expiry within 8 days, at most 2 series at a time.

## 5. How much

The smallest of:

1. **Full size**: 90% (`utilizationBps`) of deployable value / (collateral + hedge margin). The hedge margin is sized
   for the call's delta at 70% and for 0.9 delta (`closeDelta`) at 55%, so the book can still hedge a rally.
2. **The gamma budget**: the book's loss on a 3σ day, ½ Γ S² (3σ/√365)² per call, stays under 5% of the vault's value
   (`maxGammaLossBps`). It binds on near-expiry, near-the-money calls.
3. **The vault's limits**: `max_calls`, free idle, the market's per-order and series caps, and `max_rebalance_usd`:
   one day's budget must cover the book's hedge growing to 0.9 delta in a rally.

Then rounded to Derive's step, at least `minWrite`, and only once the book is 10% under target (`writeBandBps`). The
order asks at least Derive's net bid less 3% (`premiumHaircutBps`). Full size at any edge the gates pass
(`minSizeShareBps` 10,000) beat edge-scaled size in the backtest: +13.2% against +9.6% over six asset-years.

## 6. The volatility forecast

From Derive's index candles. Three horizons, blended as in HAR models: **short** (max of 1-day and EWMA), **week**
(max of 7-day and Parkinson), **month**. Weights by time to expiry: (0.6, 0.3, 0.1) within a day, (0.45, 0.35, 0.2)
within three, (0.3, 0.4, 0.3) beyond. Each horizon takes the larger estimator, and `volBufferBps` (5%) goes on top: a
forecast wrong low costs a seller far more than one wrong high.

## 7. When not to sell volatility at all

No writes, whatever the edge, when:

| Condition | Setting |
|---|---|
| last 1 or 3 days' realized ≥ 1.5 × the month's (a spike) | `stressRatio` |
| a 15-minute move ≥ 4σ within the hour (a jump) | `jumpSigmas`, `jumpWindowMins` |
| near expiry's ATM IV > 15% over the next one's (an event priced) | `maxBackwardationBps` |
| candles older than 2 h | `maxCandleAgeSecs` |
| the operator's switches | `pauseWrites`, `windDown` |

Defence and hedging go on; only new risk stops. `ignoreGates` turns these and the edge gates off, for end-to-end
tests only.

## 8. Hedging the delta

The perp is held at `hedgeRatio` × Σ (Derive's delta × calls), traded once 20% off target (`hedgeBandBps`). It is
never longer than the calls and never short. Calls being bought back or past expiry are not hedged. Phoenix margin
targets 70% of notional (`marginTargetBps`), goes down to 55% (`marginFloorBps`) when idle is short, and comes back to
idle above 150%, or in full once the perp is closed.

## 9. Defence: when to buy back

Each tick, per call, in order:

0. **`windDown`**: buy everything back, write nothing; the perp and its margin follow.
1. **Danger**: Derive's delta reaches `closeDelta` (0.9). Until then the perp carries the delta. Buying back at 0.65
   paid away 38% to 52% of the premium in four of six backtest years; 0.9 summed +9.6% against +3.7%.
2. **Edge flipped**: buying back costs at least 15% and $25 less than the call's value at the forecast.
3. **Gamma budget**: the book is over 150% of it; the worst call is cut back.
4. **Take profit**: the mark is under 3 bps of spot with 48 h or more to run.
5. **Idle capital**: under `minDelta` and earning under 2 bps a day of its collateral.

A buy-back goes only if Derive's ask, fee and spread fit `option_band_bps` over the market's mark (the vault's
on-chain cap) and the call's collateral. At the 5% launch band, rules 2 to 5 rarely fit; 15% lets them act. A call
near the maintenance line (+ 5% of spot) is topped up to the initial level, unless it already owes more than
everything behind it.

## 10. Settings

The main ones; every setting is documented on `Strategy` in `bot/src/strategy.ts`.

| Setting | Default | |
|---|---|---|
| `minVolEdge`, `minEdgeShareBps`, `minAprBps` | 0.05, 2500, 1500 | the write gates (§3) |
| `minDelta`, `maxDelta`, `minIv` | 0.1, 0.4, 0.3 | which calls (§4) |
| `volBufferBps` | 500 | added to the forecast |
| `utilizationBps`, `maxGammaLossBps` | 9000, 500 | size and the tail cap (§5) |
| `minSizeShareBps` | 10000 | full size at any edge |
| `closeDelta` | 0.9 | buy back at this delta |
| `hedgeRatio`, `hedgeBandBps` | 1, 2000 | the perp (§8) |
| `marginTargetBps`, `marginFloorBps` | 7000, 5500 | Phoenix margin |
| `pauseWrites`, `windDown`, `ignoreGates` | false | switches |

More return always means more tail: change one setting at a time and run `plan` for a few days. `npm run scan -- ETH`
shows, for every Derive call, its IV, the forecast, the edge, ROC and the first gate it fails.
