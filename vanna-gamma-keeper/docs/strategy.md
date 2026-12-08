# The short gamma strategy

What the keeper does with a gamma vault, why each rule is there, and what every setting means. The code follows this
document: `bot/src/edge.ts` (whether a trade pays), `bot/src/vol.ts` (the volatility forecast and the regime),
`bot/src/strategy.ts` (the four phases), `bot/src/greeks.ts` (Black-76).

## 1. The position

A gamma vault holds USDC. Each week it **writes (sells) out-of-the-money calls** on Vanna's options venue and holds a
**long Phoenix perp equal to the calls' delta**. The venue's operator sells the same calls on Derive as its hedge, so
the vault is paid Derive's bid (less Derive's fee and the venue's spread) and pays Derive's ask when it buys back.

| Greek | Short calls | Long perp | The book |
|---|---|---|---|
| Delta (Δ): value change per $1 of the asset | −Δ per call | +1 per unit | about 0: the perp cancels the calls' delta |
| Gamma (Γ): change of delta per $1 | −Γ per call | 0 | **short gamma**: every move makes the hedge stale, in the wrong direction |
| Theta (Θ): value change per day | **+Θ** (the seller earns it) | 0 (the funding rate aside) | **long theta**: paid every day the asset sits still |
| Vega (ν): value change per volatility point | −ν per call | 0 | **short vega**: loses when implied volatility rises |

A short gamma book is paid to absorb moves. Its daily P&L, delta hedged, is approximately

```
P&L per day ≈ Θ − ½ Γ S² r²        (r: the day's return)
            = ½ Γ S² (σ_implied² / 365 − r²)
```

so on average it earns **½ Γ S² (σ_implied² − σ_realized²) / 365 a day**: positive when the market's implied
volatility is above the volatility that actually happens, negative otherwise. That is the whole trade: **selling
implied volatility and buying realized volatility**. The calls and the perp only package it.

Two numbers follow from it:
- **Breakeven move** = S σ_implied / √365. ETH at $3,500 priced at 60% breaks even at a $110 daily move (3.1%).
  Smaller moves leave theta as profit; larger ones cost more than theta paid.
- **Theta/gamma ratio** = Θ / (½ Γ S² σ_forecast² / 365) = (σ_implied / σ_forecast)². Above 1, time decay is expected
  to pay for the moves. The keeper logs it for every write (`theta/gamma 1.61` is 60% implied against a 47.3%
  forecast).

## 2. Short gamma and long gamma

| | Short gamma (the vault) | Long gamma |
|---|---|---|
| Position | sold options, delta hedged | bought options, delta hedged |
| Earns | theta, every quiet day | the moves: rebalancing buys low and sells high |
| Loses | on large moves: rebalancing buys high and sells low | theta, every quiet day |
| Wins when | realized < implied | realized > implied |
| Return profile | many small gains, rare large losses (negative skew) | many small losses, rare large gains |
| Vega | short: hurt by IV rising | long: helped by IV rising |
| Risk to manage | jumps, volatility regime changes, liquidity at the worst time | the cost of carry; being early |

Crypto implied volatility is **on average above the realized volatility that follows**: buyers of options pay for
protection and for convexity. This gap is the **variance risk premium**, and it is what the vault harvests. It is not
free money. The premium is the price of the tail: a short gamma book gives back months of theta in one gap move.
Most of the keeper's rules exist to sell volatility only when the premium is clearly there, and to stop before a
tail turns into a loss the vault cannot carry.

**What the vault earns is that gap, not the premium.** A call that expires worthless keeps its premium, but the
hedge's long loses on the way down, and the calls the market runs over cost more than many weeks of premium. Delta
hedged, the book earns roughly its vega times (implied − realized): for a weekly call 10% out of the money at 60%,
about $1 per call per volatility point, against $15 to $20 of premium. In the backtest (`live-test/backtest.ts`, six
asset-years, a $100k vault) the calls were sold half a point to 9 points over what was then realized, and the vault
was invested a fifth to half of the time: a few percent a year, with drawdowns of a few percent. Selling the same
weekly calls without the hedge (held to expiry, 1x the vault's value) lost 17% to 19% in three of the six years and
3% in a fourth, with drawdowns up to 36%, because 4 to 11 weeks a year end in the money; covered calls (a 1x long per call) simply
followed the coin, +56% in ETH's rising year and −43% in its falling one.

The vault can only be short calls; the program does not let it buy options. So the keeper's long-gamma move is to
**buy the calls back and go flat** when the trade turns: when the market now sells the calls for less than they are
expected to cost (realized above implied), staying short is a bet against the forecast.

## 3. When a write pays

For each listed call the keeper computes, per contract, in dollars (`evaluateWrite`):

```
net premium  = Derive's bid − Derive's fee − the venue's spread
fair         = Black-76(forward, strike, σ_forecast, time to expiry)        what the seller expects to pay out
hedge cost   = hedgeRatio × (2|Δ| + Γ S σ √T √(2/π)) × S × perpCostBps
edge         = net premium − fair − hedge cost                               ≈ vega × (bid IV − σ_forecast) − costs
capital      = collateral + the perp's margin for its hedge (section 5)
ROC per day  = edge / capital / days to expiry
```

- **fair** prices the call at the keeper's forecast instead of the market's IV: it is the expected payout of a
  delta-hedged seller if the asset moves at σ_forecast, without a view on direction.
- **hedge cost**: buying the delta and selling it back (2|Δ|), and rebalancing it as the asset moves (the expected
  absolute change of delta over the life is about Γ S σ √T √(2/π)), each at `perpCostBps` of notional.
- **Derive's fee** is `base fee + min(taker rate × index, 12.5% × price)` per contract. The base fee ($0.50) is per
  trade, which makes small orders expensive.

A call is written only if all the gates hold:

| Gate | Setting | Why |
|---|---|---|
| bid IV − σ_forecast ≥ 5 points | `minVolEdge` | the premium must clear the forecast's error, not just its point estimate |
| edge > 0 and ≥ 25% of the net premium | `minEdgeShareBps` | most of the premium must be edge, not compensation for expected payout |
| edge as APR on capital ≥ 15% | `minAprBps` | the capital must earn more than it would idle or in a basis vault |

Among the calls that pass, the keeper writes the one with the **highest return on capital per day**. Per day, so that
a two-day and a seven-day call compete fairly: the shorter one ties capital up for less time.

## 4. Which calls

| Setting | Default | Why |
|---|---|---|
| `minDelta` .. `maxDelta` | 0.10 .. 0.40 | under 0.10 the premium is pennies on 40% of spot of collateral, and Derive's fee eats it; over 0.40 the call is near the money, where gamma peaks and a normal move turns it |
| `minIv` | 30% | under it no forecast leaves room for an edge |
| `maxSpreadPct` | 30% | a wide book means a bad fill to write and a worse one to buy back |
| `minHoursToCutoff` | 12 h | a call written just before the venue's cutoff cannot be defended |

The vault's own caps narrow this further on chain: strikes 5% to 25% out of the money, expiry within 8 days, at most
`MAX_GAMMA_SERIES` (2) series at a time.

**Expiry.** Shorter expiries decay faster (theta grows as 1/√T) and carry more gamma per dollar of premium. For a
seller, the extra theta usually pays the extra gamma when the volatility premium holds; it does not when a move comes.
The keeper does not prefer either: the ROC per day decides, with the forecast leaning on recent volatility for short
expiries (section 6).

## 5. How much

1. **Full size**: `utilizationBps` (90%) of the vault's deployable value (its exit value less the idle reserve and
   the queue's cash), divided by the capital one call needs: collateral plus hedge margin. The hedge margin is the
   larger of its delta of perp at `marginTargetBps` (70%) and its hedge at `closeDelta` (0.9, the most delta a call
   is held at) at `marginFloorBps` (55%). A rally raises the hedge's delta, and its margin, while the calls are still
   held. A book sized for today's delta alone runs out of idle for its hedge in exactly that rally: in the ETH
   backtest (`live-test/backtest.ts`), on 2026-01-05, 29% of the vault's value went unhedged that way.
2. **Scaled by the edge**, if `minSizeShareBps` is set under 100%: that share of full size at the minimum volatility
   edge, rising linearly to 100% at `fullSizeVolEdge` (15 points). The default is 100%: full size at any edge the
   gates pass. In the backtest the gates already keep the weak writes out (lowering them lost money), and a
   quarter-size book on the writes that cleared them only earned less: +13.2% summed over six asset-years at full
   size against +9.6% scaled, with the same worst drawdown.
3. **The gamma budget**: the book's loss on a `gammaStressSigmas` (3σ) day, delta hedged, ½ Γ S² (3σ/√365)² per call,
   stays under `maxGammaLossBps` (5%) of the vault's value. This is the tail cap: it binds on near-expiry,
   near-the-money calls, whose gamma is largest.
4. The vault's limits: `max_calls`, free idle USDC, the venue's per-order cap, the series' open interest cap, and the
   day's rebalance budget: no more calls than the perp can be bought for today. The vault meters every perp trade,
   buys and sales alike, against `max_rebalance_usd` a day (refilling linearly), and refuses a buy over it. A call
   written past that room waits unhedged until the budget refills, so the room left, less the hedge the book already
   lacks, caps the write. And no more calls than one day's budget can hedge in a rally: each call is held until its
   delta reaches `closeDelta`, so the book's hedge, the new calls' and the held calls' together, grows from today's
   delta to that line, and that growth has to fit in `max_rebalance_usd`. At the $50,000 launch cap this binds (a
   fresh ETH book at $3,500 stops at about 22 calls); at the vault's value a day it does not. When a write comes in
   under the minimum, the plan's note names the cap that binds.
5. In Derive's amount step, at least `minWrite` (Derive's minimum: 0.1 ETH, 0.01 BTC, 1 SOL), and only once the book is
   `writeBandBps` (10%) under its target: no slivers every tick.

The order asks at least Derive's bid less its fee and the venue's spread, less `premiumHaircutBps` (3%): the operator
can fill it on Derive, and a bid that moved away leaves it unfilled rather than filled cheap. A call whose ask would be
under the vault's premium floor (`min_premium_bps` of spot a call, on chain) cannot be written: it gives way to the next
best.

## 6. The volatility forecast

From Derive's index candles (hourly for a month, 15-minute for three days):

| Estimator | Reads |
|---|---|
| close-to-close, 1 day and 3 days (15-minute) | what the asset is doing now |
| close-to-close, 7 and 30 days (hourly) | the week's and the month's level |
| EWMA, one-day half-life | a regime change, quickly |
| Parkinson, 7 days (each candle's high and low) | moves inside a candle that closes miss |

The forecast blends the variances of three horizons, as HAR models do: **short** (the larger of the 1-day and EWMA),
**week** (the larger of 7-day close-to-close and Parkinson), **month**. The weights depend on time to expiry: (0.6,
0.3, 0.1) within a day, (0.45, 0.35, 0.2) within three, (0.3, 0.4, 0.3) beyond. Volatility clusters, so yesterday
predicts tomorrow better than last month does. It mean-reverts, so the month anchors a week-long call.

The forecast is a seller's: each horizon takes the larger of its estimators, and `volBufferBps` (5%) goes on top. A
forecast that is wrong low costs a short gamma book far more than one wrong high.

## 7. When not to sell volatility at all

`planWrite` writes nothing, whatever the edge looks like, when:

| Condition | Setting | Why |
|---|---|---|
| the last 1 or 3 days' realized ≥ 1.5 × the month's | `stressRatio` | a volatility spike tends to continue; the edge is computed against a forecast that lags it, and IV may still be catching up |
| a 15-minute move of ≥ 4 of the month's 15-minute deviations within the hour | `jumpSigmas`, `jumpWindowMins` | right after a jump, quotes are stale and the next move is likely large |
| the nearest expiry's ATM IV is > 15% over the next one's | `maxBackwardationBps` | an inverted term structure prices an event before the near expiry (a release, an unlock, a vote) that past candles cannot see |
| candles older than two hours | `maxCandleAgeSecs` | no forecast is better than a stale one |
| `pauseWrites` | | the operator's switch |
| `windDown` | | the operator's switch that closes the book (section 9) |

Defence and hedging go on in all of these: only new risk stops.

`ignoreGates` turns these checks and the edge's (section 3) off: the keeper writes the call with the best return on
capital whatever the market, and buys nothing back on the forecast alone (section 9, rule 2). It exists for an
end-to-end test that must run the whole flow in any market (`live-test/`), never for production: the keeper warns at
start when it is on, and every write it makes under it says which gates it ignored.

## 8. Hedging the delta

The perp is held at `hedgeRatio` × Σ (Derive's delta × calls), within `hedgeBandBps` (20%) of target before trading
(each trade costs, and a hedge that chases every tick pays its spread many times). The long never exceeds the calls
written and never turns short (the vault checks both). Calls being bought back are not hedged further, and a call past its expiry carries no delta: its payout is fixed by
the price at expiry, and Derive quotes no greeks for it (hedging it at `fallbackDelta` would buy perp for a settled
payout). USDC moves into
Phoenix first to keep `marginTargetBps` (70%) of the perp's notional behind it, never under the vault's own
`margin_bps`, and comes back to idle above `marginReleaseBps` (150%). When free idle cannot fund the target, the long
is still bought as far as `marginFloorBps` (55%, never under `margin_bps`) backs: an unhedged rally costs more than a
thinner margin, and Phoenix liquidates a long from 55% only after a fall of about half. Below the midpoint of the
floor and the target (62.5%), free idle tops the margin back up toward the target. Once the perp is closed, all of it comes back,
to the cent: the vault's value counts what stays on Phoenix and the withdrawal queue is paid from idle alone, so cents
left there would keep the last queued holder from ever being paid in full.

Rebalancing at discrete intervals leaves a hedging error that grows with gamma and the size of moves; it averages out
but adds variance. Hedging more often lowers that variance and raises the cost; the band is the trade-off.

## 9. Defence: when to buy back

Every tick, for each written call, in this order:

0. **Winding down** (`windDown`): every call is bought back, and none written. The perp then follows the calls down to
   nothing (section 8) and its margin comes back to idle, where queued withdrawals are paid from: the vault ends as
   idle USDC. The operator's way to close a vault, or to unwind it ahead of an event.
1. **Danger**: Derive's delta reaches `closeDelta` (0.9). The call is deep in the money: mostly intrinsic value, which
   the hedge (by then about 0.9 of perp per call) has earned back. Until then the hedge carries the delta. Buying back
   at 0.65, the old default, paid the call's time value, Derive's ask and its fee for little: 38% to 52% of all the
   premium the vault collected in four of the six asset-years of the backtest. At 0.9 the six asset-years summed +9.6% against +3.7%, with the
   same worst drawdown; 0.95, or never buying back, did worse.
2. **The edge has flipped**: buying back (Derive's ask, its fee, the spread) costs at least `coverEdgeBps` (15%) less
   than the call's value at the forecast, and saves at least `minCoverEdgeUsd` ($25). Realized volatility has risen
   past what the market charges: this is the long-gamma side of the trade, and staying short expects to lose.
3. **The gamma budget**: the book's stress loss is over `gammaCoverBps` (150%) of its budget. The call losing most on
   a stress day is cut back to the budget.
4. **Take the profit**: the venue's mark is under `takeProfitBps` (3 bps of spot) with at least `takeProfitMinHours`
   (48 h) to run. The call is nearly worthless; its collateral would earn more in a fresh call.
5. **Idle capital**: a call fallen under `minDelta` whose theta earns under `minThetaYieldBps` (2 bps a day) of its
   collateral. A deep in-the-money call earns no theta either, but buying it back only realizes its loss; that is
   rule 1's call.

A buy-back is sent only if Derive's ask plus its fee and the venue's spread fits what the vault may pay: at most
`option_band_bps` over the venue's mark (the vault's on-chain cap), and never more than the collateral behind the
calls. If it does not fit, the operator could not fill it on Derive, so the keeper says so and leaves the call to
settle or be liquidated for at most its collateral.

Separately, a call whose collateral falls under the venue's maintenance line plus `collateralBufferBps` (5% of spot)
is topped up from idle to the venue's initial level, before anyone may liquidate it at a penalty. Not when the call
owes more than everything behind it: the venue would take whatever is added.

**The vault's band and Derive's spread.** The launch caps set `option_band_bps` to 5%. Derive's ask on an
out-of-the-money call is typically 2 to 5 volatility points over its mark, which is 5% to 15% of its price, and the
fee adds more. With a 5% band, buy-backs of out-of-the-money calls (rules 2 to 5) rarely fit, and the vault is left
with rule 1 (in the money, where the band is wide in dollars) and settlement. A band of 15% (the program allows up to
20%) lets the keeper act on a flipped edge. The end-to-end tests show both. Derive's testnet is wider still: in the
live test of 2026-12-07 its out-of-the-money calls were quoted 15% to 50% over their mark, and a buy-back fit the
program's 20% only after ETH had risen toward the strike (`live-test/README.md`).

## 10. Vega

The book is short vega: a rise in implied volatility marks it down before any move happens. The keeper has no vega
budget, because the vault's options expire within eight days: a week-out call's vega is small next to its gamma
(vega scales with √T, gamma with 1/√T), and the position cannot be held long enough for a vega loss to matter
without a move, which is gamma's business. The keeper logs the book's vega every tick (`vega −$32 a point`), and the
edge-flip rule buys back when implied falls under the forecast.

## 11. Every setting

| Setting | Default | Meaning |
|---|---|---|
| `minDelta`, `maxDelta` | 0.1, 0.4 | delta band for writes |
| `minIv` | 0.3 | no writes under this IV |
| `maxSpreadPct` | 30 | no writes into a wider Derive book (percent of mid) |
| `minHoursToCutoff` | 12 | no writes this close to the venue's cutoff |
| `volBufferBps` | 500 | added to the forecast |
| `minVolEdge` | 0.05 | bid IV over the forecast, at least |
| `minEdgeShareBps` | 2500 | edge as a share of the net premium, at least |
| `minAprBps` | 1500 | edge on capital, a year, at least |
| `perpCostBps` | 6 | the perp's fee and slippage, per trade |
| `hedgeRatio` | 1 | the perp as a share of the calls' delta (0 to 1) |
| `gammaStressSigmas` | 3 | the stress day, in daily deviations |
| `stressRatio` | 1.5 | recent realized over the month's, for the stress regime |
| `jumpSigmas`, `jumpWindowMins` | 4, 60 | the jump filter |
| `maxBackwardationBps` | 1500 | near ATM IV over the next, for the event filter |
| `maxCandleAgeSecs` | 7200 | candles older than this are no forecast |
| `pauseWrites` | false | the operator's switch |
| `windDown` | false | buy every call back, write none; the perp and its margin follow |
| `ignoreGates` | false | tests only: write whatever the regime and the edge say, buy nothing back on the forecast |
| `utilizationBps` | 9000 | share of deployable value at full size |
| `fullSizeVolEdge` | 0.15 | volatility edge for full size |
| `minSizeShareBps` | 10000 | size at the minimum edge (100%: full size at any edge the gates pass) |
| `writeBandBps` | 1000 | the book is topped up once this far under target |
| `amountStep`, `minWrite` | 0.01, 0.1 | Derive's step and minimum (per vault in `config/keeper.json`) |
| `premiumHaircutBps` | 300 | under Derive's net bid, for `min_usdc` |
| `collateralExtraBps` | 50 | collateral over the requirement, bps of spot |
| `maxGammaLossBps` | 500 | the gamma budget, bps of the vault's value |
| `closeDelta` | 0.9 | buy back at this delta; the hedge holds the delta until then |
| `coverEdgeBps`, `minCoverEdgeUsd` | 1500, 25 | the edge-flip buy-back |
| `gammaCoverBps` | 15000 | buy back once the book is this far over its gamma budget |
| `takeProfitBps`, `takeProfitMinHours` | 3, 48 | buy back nearly worthless calls with this long to run |
| `minThetaYieldBps` | 2 | buy back calls under the delta band earning less |
| `collateralBufferBps` | 500 | top up this far above maintenance |
| `fallbackDelta` | 0.33 | delta for a call Derive has no quote for |
| `hedgeBandBps`, `minHedgeLots` | 2000, 1 | when the perp is traded |
| `marginTargetBps`, `marginReleaseBps` | 7000, 15000 | Phoenix margin kept and released |
| `marginFloorBps` | 5500 | the least margin a long is bought on when idle is short; the hedge's margin is sized for `closeDelta` at it |
| `minMarginMoveUsd` | 10 | smaller USDC moves are not worth a transaction |
| `orderTtlSecs`, `cancelAfterSecs` | 0, 600 | order life on the venue; cancel unfilled orders after this |

**Tuning.** More return means more tail. To sell more often, lower `minVolEdge` or `minEdgeShareBps`. To write
larger, raise `utilizationBps` or `maxGammaLossBps`. Either way the vault earns more in calm markets and loses more in
the move it did not forecast. Change one setting at a time, run `plan` against the live market for a few days, and
read the notes.

## 12. Reading `scan`

`npm run scan -- ETH` weighs every Derive call 5% to 25% out of the money within eight days, without the chain:

| Column | Meaning |
|---|---|
| `gamma$1%` | the change of the call's dollar delta for a 1% move, Γ S² / 100 |
| `theta/d` | what the seller earns a day |
| `bidIV`, `fcast`, `volEdge` | Derive's bid IV, the keeper's forecast to that expiry, and the difference in points |
| `netPrem` | the bid less Derive's fee less the venue's spread |
| `fair@f` | the call's value at the forecast |
| `edge`, `capital`, `ROC/day`, `APR` | as in section 3 |
| verdict | `WRITE`, or the first gate it fails |

The header shows the realized volatilities, each expiry's ATM IV (the term structure), and the regime.
