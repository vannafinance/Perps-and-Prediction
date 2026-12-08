# Vanna: Perps and Prediction


Vanna credit layer protocol. On the **Earn** page, lenders supply USDC (or USDT, SOL) and earn interest. On the **Margin** page, a user deposits collateral into a margin account and borrows against it with leverage. The validator checks every call the account makes, and the core re-checks the account's health after each one.

This repo connects that credit to four products:

| | Product | For | Earns |
|---|---|---|---|
| 1 | **Basis vault** on Phoenix | Margin users (borrowed USDC), or anyone with USDC | Phoenix funding, delta neutral |
| 2 | **Leveraged perps** on Phoenix | Margin users | Price moves, with Vanna leverage × Phoenix leverage |
| 3 | **Prediction Earn Vault** | Holders of YES / NO tokens | Vanna's USDC lending rate, while keeping the bet |
| 4 | **Gamma vault** on Vanna options and Phoenix | Margin users (borrowed USDC), or anyone with USDC | Implied minus realized volatility: short weekly calls, delta hedged with a long perp |

Products 1, 2 and 4 borrow from Vanna's pools. Product 3 adds USDC to them. Together they form a loop (see [Flywheel](#flywheel)).

[App](https://test.solana.vanna.finance) · [Docs](https://docs.vanna.finance)

## Architecture

```mermaid
flowchart LR
    subgraph vanna["Vanna credit layer"]
        pool["Earn: USDC pool"]
        margin["Margin account"]
        risk["Oracle + validator<br/>health check after every call"]
        pool -->|"borrow"| margin
        margin -.- risk
    end

    lender(["Lender"]) -->|"supply USDC"| pool
    trader(["Trader"]) -->|"deposit collateral"| margin
    holder(["YES / NO holder"]) -->|"deposit"| pred

    margin -->|"farm"| basis["Basis vault<br/>spot long + 1x perp short"]
    margin -->|"trade"| perps["Perp position<br/>up to 5x"]
    margin -->|"farm"| gamma["Gamma vault<br/>short weekly calls + long perp"]
    basis --> phoenix[("Phoenix perps")]
    perps --> phoenix
    gamma -->|"long perp"| phoenix
    gamma -->|"write calls"| options[("Vanna options")]
    options -->|"operator hedges by RFQ"| derive[("Derive")]
    basis -->|"USDC ↔ asset"| jup[("Jupiter")]

    pred["Prediction Earn Vault"] -->|"merge YES + NO → CASH"| world[("World prediCt")]
    pred -->|"CASH → USDC"| jup
    pred -->|"supply USDC"| pool
```

| Component | Role |
|---|---|
| `vanna_credit_layer` | Lending pools (Earn), margin accounts (Margin), borrowing, health checks, liquidation. Every external call goes through `margin_execute`. |
| `vanna_oracle`, `vanna_validator` | Price every holding, Phoenix positions included. Decide which calls a margin account may make and how much each may spend. |
| `vanna_hedging_vault` | Hedging vaults, per asset (SOL, ETH, BTC): a basis vault hedged on Phoenix perpetuals, and a gamma vault that writes calls on Vanna's options venue (`vanna_options`) |
| `vanna_options` | Vanna's options venue ([below](#vanna-options-on-solana)): series, intents, escrow, buffer, marks, settlement. Its operator bot hedges every fill on Derive by RFQ ([below](#derive-the-operators-rfq-hedge)) |
| `Vanna_outcome_yield_pool` | The Prediction Earn Vault, one pool per World market |
| Keepers | Basis: reinvest funding, restore margin. Gamma: [`vanna-gamma-keeper`](#vanna-gamma-keeper) writes the weekly calls, hedges their delta with the long perp, buys calls back. Prediction: merge matched pairs, `settle` on resolution |

## 1. Basis vault

The vault buys an asset at spot and opens a short of the same size on Phoenix perps at 1x. Price moves on the two legs cancel, so the vault's USD value stays flat. It earns the funding that longs pay shorts.

**Why it earns.** When longs outweigh shorts in a market's open interest (OI), the perp trades above spot and longs pay shorts funding. The vault is always short, so it earns while the market leans long. Its own short adds to the short side, which pushes funding down. To limit that effect, each vault's short is capped at 25% of the market's OI at launch.

**How a deposit is hedged.** Phoenix takes only USDC (as PhUSD, through Ember) and native SOL as collateral, so the SOL vault works differently from the others:

| Vault | A $10,000 USDC deposit | Margin | Short |
|---|---|---|---|
| SOL | All of it buys SOL, posted to Phoenix | The SOL itself (counted at 80%) | = SOL held |
| ETH, BTC | $5,000 buys the asset, $5,000 stays as USDC | USDC, 1x | = asset held |

Users deposit and withdraw USDC only. Jupiter does the swap, and Phoenix fills the short in the same instruction, so nothing waits in a queue. Shares are plain SPL tokens with no lockup.

**Formulas**

```
NAV          = asset_held × mark + USDC_margin + unrealized_PnL + unsettled_funding
share_price  = NAV / supply
shares_out   = (NAV_after − NAV_before) × (supply + 1e6) / (NAV_before + 1e6)

vault_APY   ≈ funding_APR × short_notional / NAV
            ≈ funding_APR          SOL vault (the whole NAV is shorted)
            ≈ funding_APR / 2      ETH, BTC (half the NAV is margin)
```

- **Fair pricing.** Each deposit and withdrawal is priced from the NAV before and after its own trade, so every user pays their own swap and taker fees.
- **Compounding.** Funding raises the NAV as it accrues. The keeper reinvests it into more of the asset and a bigger short.

**With Vanna leverage.** Post collateral on Margin, borrow USDC and deposit it into the vault:

```
net_APY = L × vault_APY − (L − 1) × USDC_borrow_APR        L = Vanna leverage (1x–5x in the app)
```

Example (illustrative rates): SOL vault at 16% and USDC borrow at 8%. At 3x, `3 × 16 − 2 × 8 = 32%` on equity. Leverage helps only while `vault_APY > borrow_APR`. The vault is delta neutral, so price moves barely touch the margin account's health. The risks are funding turning negative and borrow rates rising.

**Launch caps** (Phoenix data from 2026-10-06)

| Vault | Phoenix OI | Funding 30d / 7d | Short cap | Note |
|---|---|---|---|---|
| SOL | $7.9M | 20.5% / 16.2% | 25% of OI, $100k | Stops at 450 SOL (Phoenix counts ≤ 500 SOL per trader) |
| ETH | $1.07M | 6.9% / −0.2% | 25% of OI, $300k | Deposits closed while 7-day funding is negative |
| BTC | $2.4M | 8.2% / 12.5% | 25% of OI, $750k | |

**Guardrails**

- **Caps.** OI share, position size, asset units and single-deposit size are checked on every deposit and reinvest. Caps never block withdrawals.
- **Funding guard.** `set_deposits_open` lets the keeper close a vault's deposits when 7-day funding falls below about 8% a year, and reopen them when it recovers.
- **Swaps.** Only Jupiter's `shared_accounts_route` is allowed. The fill is checked against Phoenix's mark within `slippage_bps`, and afterwards the vault confirms nothing else moved.
- **Keeper limits.** Rebalances stay within 20 bps of the mark and $50k a day per vault (hard ceilings: 50 bps, $500k).

**Instructions** (`vanna_hedging_vault`, `instructions/{user,keeper,admin}.rs`)

| Instruction | Signer | What it does |
|---|---|---|
| `deposit(usdc_amount, min_shares, route)` | anyone | Buys the asset through the Jupiter `route` (ETH, BTC: half the USDC; SOL: all of it), trades the Phoenix short to match the asset now held, and mints shares for the value the deposit added after its own swap and trade. Refused while the vault owes more than it holds |
| `withdraw(shares, min_usdc_out, route)` | holder | Closes the leaver's part of the short, sells their part of the asset through `route` (resized to the exact amount), pays the rest from Phoenix in USDC. No caps |
| `exit_in_kind(shares)` | holder | Only while the vault has no Phoenix position (market delisted, Phoenix's views failing): the holder's part in kind, no price needed |
| `rebalance(buy_asset, asset_amount, usdc_amount)` | keeper | Swaps asset against USDC with the keeper within `keeper_band_bps` of the mark, then trades the short to match. `buy_asset` reinvests funding; both amounts zero re-hedges only. Never below `margin_bps` or past the caps |
| `set_deposits_open(open)` | keeper, admin | The funding guard |
| `sync_phoenix_accounts` | anyone | Follows Phoenix when it moves its asset map, withdraw queue or token vault |

Every instruction that touches Phoenix takes Phoenix's global trader index and active trader buffer accounts first in
`remaining_accounts`; `gti` and `atb` say how many of each.

## 2. Leveraged perps

A margin account can trade Phoenix perps with borrowed funds. Vanna leverages the capital (actual leverage) and Phoenix leverages the position (synthetic leverage).

```
capital   = equity × L_vanna            borrowed on Vanna: (L_vanna − 1) × equity
position  = capital × L_perp            Phoenix: up to 5x on SOL, ETH, BTC
exposure  = equity × L_vanna × L_perp
```

Example: $1,000 equity, 2x on Vanna and 5x on Phoenix gives a $10,000 position, 10x on equity. A 1% price move is ±$100, or 10% of equity.

- **Execution.** The margin account moves USDC into Phoenix (through Ember, as PhUSD) and places market orders, with up to 4 open positions. Each call is checked by `vanna_validator` and followed by a health check, so an order that would put the account under its borrowing line fails.
- **One book.** The oracle counts the Phoenix collateral and positions as part of the margin account, so the whole account is cross-margined.
- **Liquidation.** A liquidator closes Phoenix positions at a price within `500 bps / market leverage` of the index (1% at 5x, never more than 3%) and repays the debt in the same transaction.

## 3. Prediction Earn Vault

YES and NO tokens sit idle until their market resolves. This vault turns matched YES/NO pairs into USDC and lends it on Vanna. Depositors keep their side of the bet and earn interest on it.

1. **Deposit** YES or NO tokens of a World market and receive yYES or yNO shares (Token-2022, transferable).
2. **Merge.** A keeper (or anyone) merges each matched YES + NO pair into 1 CASH through World's prediCt. The merge is exact and fee-free.
3. **Swap and lend.** The CASH is swapped to USDC on Jupiter, with the swap checked against par, and the USDC is supplied to Vanna's USDC pool.
4. **Exit any time.** Burn shares to get your tokens back, plus yield. Unmatched tokens are paid first. Beyond that, the vault redeems USDC from Vanna, swaps it to CASH and splits it into fresh YES + NO. It pays your side and keeps the other half for the opposite side. You can keep the bet or sell it at the current market price.
5. **Resolution.** `settle` reads the outcome from World. The winning side receives its tokens plus all of the vault's CASH and USDC. The losing side gets its tokens back, which are worth zero, the same as holding them directly.

**Formulas**

```
merge:  1 YES + 1 NO → 1 CASH        split:  1 CASH → 1 YES + 1 NO       (prediCt, fee-free)
swap:   1 CASH ↔ 1 USDC                                                  (Jupiter, checked at par)

sets_merged = min(YES_deposited, NO_deposited)
side_APY    ≈ Vanna_USDC_supply_APY × sets_merged / side_deposited
```

Example: 1,000 YES and 400 NO are deposited, so 400 sets are merged and 400 USDC is lent on Vanna. NO is fully matched and earns the full rate. YES earns 400 / 1,000 = 40% of it.

**Why it boosts liquidity**

- **For Vanna.** Every matched pair adds 1 USDC to the pool that margin users borrow from to farm the basis vault or trade on Phoenix.
- **For prediction markets.** A position earns while it waits for resolution. The scarce side earns the full rate, which gives traders a reason to buy it on the market.

**Guardrails**

- **No outcome-token prices.** The only price used is CASH/USDC, and every swap is checked against par. The keeper may accept up to `max_swap_loss_bps` below par (at most 100 bp), within a loss budget of 10 bp a day per pool.
- **Isolated markets.** Each market has its own pool (a PDA seeded by market and reserve), so markets never share funds.
- **Late deposits.** Deposits stop as soon as World determines the outcome.

## 4. Gamma vault

The vault sells volatility. Each week the keeper writes calls 5% to 25% out of the money on Vanna's options venue
(`vanna_options`, [programs/vanna_options](programs/vanna_options)), each backed by 40% of spot in
USDC, and holds a long Phoenix perp equal to the calls' delta (Σ Derive's delta × calls: about one perp for three
calls at 0.33 delta). The perp cancels the calls' delta. What is left is short gamma and long theta. There is one vault
per asset (SOL, ETH, BTC), all in `vanna_hedging_vault`.

**The short gamma trade.** Delta hedged, the book's P&L per day is

```
P&L/day   ≈ Θ − ½ Γ S² r²                              r: the day's return
          = ½ Γ S² (σ_implied² / 365 − r²)
E[P&L]    ≈ ½ Γ S² (σ_implied² − σ_realized²) / 365     per day
          ≈ vega × (σ_implied − σ_realized)              over a call's life
breakeven = S × σ_implied / √365                         ETH at $3,500 priced at 60%: a $110 daily move (3.1%)
```

- **What it earns is implied minus realized volatility, not the premium.** A call that expires worthless keeps its
  premium, but the long perp loses on the way down; a call the market runs over costs many weeks of premium. A weekly
  call 10% out of the money at 60% earns about $1 per volatility point of edge, against $15 to $20 of premium. Crypto
  implied volatility is on average above the realized that follows (the variance risk premium); that gap is the yield.
- **Unhedged, the same calls lose.** Weekly calls held to expiry without the perp lost 17% to 19% in three of the six
  backtest years and 3% in a fourth, with drawdowns up to 36%: 4 to 11 weeks a year end in the money.
- **The keeper writes only when the edge is there**: Derive's bid IV at least 5 points over its own forecast of
  realized volatility, in a calm regime. Otherwise the vault sits in USDC. See [vanna-gamma-keeper](#vanna-gamma-keeper).
- **It holds a losing call until Derive's delta reaches 0.9.** Until then the perp carries the delta and earns back
  the intrinsic value. Buying back earlier pays the call's time value, Derive's ask and fee.
- **The tail** is a gap move: the hedge buys after the move, so a jump between ticks, or a day's perp budget
  (`max_rebalance_usd`) running out in a fast rally, leaves the calls short unhedged. The gamma budget caps the loss
  of a 3σ day at 5% of the vault's value.

**Deposits and withdrawals.** Users deposit and withdraw USDC only, at the vault's value; nothing trades on a deposit.
Both are refused while any call the vault has open lacks a fresh mark from the venue, so no one moves value between
holders at a stale price. A withdrawal is paid at once from idle cash (the vault keeps 10% of its value idle).
What idle cash cannot pay waits in a queue, paid in order as calls settle. With nothing open, any holder can exit pro
rata without a price.

**Formulas**

```
value        = idle_USDC + collateral behind the calls + escrowed orders − cost to close every call + Phoenix equity
cost/call    = venue mark + liquidation discount        (fresh mark)
             = intrinsic + maintenance + discount       (stale mark)
             = intrinsic at the settlement price        (settled)
cost of a leg ≤ the collateral behind it                (the most the venue ever takes from a short)
share_price  = value / supply                           (1 virtual share at $1, as the basis vault)

weekly P&L   ≈ premium − min(calls × max(0, S_T − K), collateral) + long_perp × (S_T − S_0)
```

**How a call executes.** The calls are European and settle in cash on the venue. `gamma_write_calls` submits an
`OpenShort` intent from the vault's authority PDA: the collateral moves into the venue's escrow, and `min_usdc` is the
least premium the vault accepts. The venue's operator sells the same calls on Derive by RFQ, then calls `fill_short`:
the venue's buffer pays the vault Derive's price less Derive's fee and the venue's spread ($0.20 a contract), and the
short leg opens. The venue is flat: long the vault's calls on Solana, short the same calls on Derive. At expiry the
operator settles the series at Derive's settlement price, which must be within 2% of the first Pyth price after
expiry; later, anyone may settle it at Pyth's price. Then anyone settles each position. The vault's calls pay
`max(0, S_T − K)` each from their collateral into the buffer, and the rest of the collateral comes back to idle USDC.
Vanna's short on Derive settles for the same amount. Past the collateral, the venue takes the shortfall, so the
vault loses its collateral and no more. The vault and the oracle count every call at most at its collateral for that
reason. Otherwise a holder could buy in just before a settlement or a liquidation, either of which anyone may call,
and leave richer just after it.

**Instructions** (`vanna_hedging_vault`, `instructions/gamma_{user,keeper,admin}.rs`)

| Instruction | Signer | Venue call | What it does |
|---|---|---|---|
| `gamma_deposit`, `gamma_withdraw` | anyone, holder | | USDC in and out at the vault's value; refused while an open call lacks a fresh mark |
| `request_gamma_withdrawal`, `claim_gamma_withdrawal`, `cancel_gamma_withdrawal` | holder; anyone claims | | The queue: what idle cash cannot pay now is paid in order as calls settle |
| `gamma_exit_pro_rata` | holder | | With nothing open on either venue: the holder's part of the USDC, no price |
| `gamma_write_calls(amount, min_usdc, collateral, ttl_secs)` | keeper | `submit_short` | Writes calls inside the strike band, expiry, `max_calls`, collateral and premium floor; keeps the idle reserve and the queue's cash |
| `gamma_cover_calls(amount, max_usdc, ttl_secs)` | keeper | `submit_cover` | Buys calls back at most `option_band_bps` over the fresh mark plus the spread, and never above their collateral |
| `gamma_add_call_collateral(amount)` | keeper | `add_collateral` | Tops a leg's collateral up from idle |
| `gamma_cancel_order(intent_id)` | keeper | `request_cancel` | Asks the operator to pull a resting order (it does unless it is already hedging it) |
| `gamma_hedge(buy, lots)` | keeper | | Trades the long perp on Phoenix: never longer than the calls, never short, within `keeper_band_bps` and `max_rebalance_usd` a day |
| `gamma_move_margin(into_phoenix, amount)` | keeper | | Moves USDC between idle and Phoenix; never below `margin_bps` |
| | anyone | `settle_position`, `cancel_intent` | Called on the venue directly: settle a leg once its series has settled; cancel an order past its expiry (the escrow comes back) |

**Launch caps** (`scripts/config/gamma-vaults.json`)

| Vault | Calls at once | Value cap | Deposit cap | Strikes | Expiry | Least premium |
|---|---|---|---|---|---|---|
| SOL | 1,500 | $250k | $100k | 5% to 25% out of the money | at most 8 days | 0.25% of spot |
| ETH | 70 | $250k | $100k | 5% to 25% out of the money | at most 8 days | 0.25% of spot |
| BTC | 2.5 | $250k | $100k | 5% to 25% out of the money | at most 8 days | 0.25% of spot |

**Guardrails.** Every keeper limit is checked on chain:
- **Writing calls.** Calls only, on the vault's own asset, inside the strike range and expiry. At least 40% of spot of collateral and the least premium per call. At most two series at once. The 10% idle reserve and the queue's cash stay untouched.
- **Buying calls back.** At most 5% above the venue's fresh mark, plus its spread, and never more than the collateral behind the calls. No collateral is added to calls already in the money by more than everything behind them.
- **The long perp.** Never longer than the calls written and never short; at least 50% margin; at most $50k a day, within 20 bps of the mark.
- **Ceilings the admin cannot pass.** Collateral 25% to 100% of spot, strikes at most 50% out, expiry at most 8 days, buy-back band at most 20%, keeper band at most 50 bps, margin at least 10%.

**The core keeper bot** (`scripts/src/gamma/keeper`, `npm run gamma-keeper`). The simple rule set the deploy tests and
the fork e2e run: a fixed delta target and an IV floor, no volatility forecast. The strategy keeper the vaults run is
[`vanna-gamma-keeper`](#vanna-gamma-keeper); a fix in one is ported to the other. It runs each vault once a minute.
It reads the market from Derive's public option chain (`public/get_tickers`: bid, ask, mark, IV and delta per
strike) and the vault from the chain. Each tick runs four phases in order, each on a fresh read of the chain:

1. **Housekeeping.** Settle legs whose series has settled, so their collateral comes back to idle. Cancel orders the
   venue's operator left resting for 10 minutes, and expired ones. Pay the withdrawal queue.
2. **Defend.** Buy calls back once Derive's delta reaches 0.9 (the long perp carries the delta until then), or once
   they are worth under 3 bps of spot with at least 48 hours left (take the profit and free the collateral). Top a call's collateral up to the venue's initial
   level when it falls under maintenance plus 5% of spot, but never once the call owes more than everything behind it.
3. **Perp.** Hold the long at the calls' delta (Σ delta × calls, from Derive), traded once it is 20% off target and
   never grown for calls being bought back. USDC moves into Phoenix first, so that 70% of the long's notional is behind
   it. It moves back to idle above 150%, or once the long is closed.
4. **Write.** Sell the call closest to 0.30 delta (0.15 to 0.40) in the vault's strike band. Only when Derive's IV is
   at least 35%, its book at most 30% wide, and a day or more remains before the venue's cutoff. The book aims at 90%
   of the vault's deployable value, counting each call's collateral and its hedge's margin. It adds calls once the book
   is 10% under that, and no more than one day of `max_rebalance_usd` can hedge from today's delta up to 0.9, held
   calls included. The least premium asked (`min_usdc`) is Derive's bid for the calls, less 3%.

The venue's operator fills the vault's orders and hedges them on Derive; the keeper does not trade on Derive. The
settings are in `scripts/config/gamma-keeper.json`: the tick, the Derive and Phoenix endpoints, and for each vault its
Derive currency and any setting that differs from `DEFAULT_STRATEGY` in `strategy.ts`. Unknown or inconsistent settings
stop the bot before it starts.

How the bot stays within the caps:
- **Sized and simulated.** It sizes each action with the vault's and the venue's own arithmetic (`venue.ts`), simulates it, and sends only what the chain accepts. A refused action is logged with the program's error and not sent.
- **Checked on chain.** The caps are the vault's, checked on every keeper call whatever the bot sends (the guardrails above). The tests check that a call past them is refused, even with the keeper's key.
- **Open actions only for other keys.** Settling, cancelling expired orders and paying the queue are open to anyone. With a key that is not the vault program's keeper, the bot does only those.
- **No market, no trade.** While Derive is down the bot still settles and pays the queue, but writes nothing. It buys back only against the venue's fresh mark, within the vault's band.
- **`plan` sends nothing.** Vault transactions need an address lookup table. `once` and `run` create the keeper's own on first use and print its address (`--lookup-table` reuses it). `plan` neither creates nor extends it.

**With Vanna leverage.** A margin account reaches a gamma vault only through `margin_execute`. `vanna_validator`
permits two calls there: `gamma_deposit` and `gamma_withdraw`, into the three vaults the oracle lists. It permits no
queued or pro-rata exit, and none of the keeper's or admin's calls. The oracle prices the share
(`SourceKind::PhoenixGamma`) from the vault's own accounts: idle USDC, the options position at the venue's cost to close
it, and its Phoenix account. It refuses a valuation that leaves out any of them. A margin can hold shares of at most two
gamma vaults at once: each one adds its oracle accounts to every call, and Solana locks at most 64 per transaction.

## Vanna options on Solana

`vanna_options` (`9QcaqHmBZ86wsu1PFGYUSJEvdWjWq2UJTscvA5i3py9V`, in `programs/vanna_options`, from the options repo at
`209218e`) is a standalone venue for cash-settled European options in USDC, on up to four underlyings (ETH, BTC, SOL).
No user trades against another on chain. Every order is an intent with its USDC in escrow. Vanna's operator hedges it
on Derive and fills it at Derive's price plus a fixed spread, so the venue's own book stays flat: each contract held on
Solana has the opposite contract on Derive. Any wallet or program PDA can own a position: a Vanna margin, or a gamma
vault's authority. Amounts are contracts with 6 decimals (1,000,000 is one whole asset); prices are USDC per contract.

**Accounts**

| Account | Seeds | Holds |
|---|---|---|
| `Config` | `["config"]` | admin, operator, integrator (Vanna's core), `Limits`, up to 4 underlyings (Pyth feed id, confidence cap), hourly counters, spread earned |
| `Series` | `["series", underlying, is_call, expiry, strike]` | one option: open interest long (`open_amount`) and short (`short_amount`) against `max_open_amount`, the operator's mark and its time, settlement price, `unhedged` |
| `Position` | `["position", owner]` | one owner's book: up to 8 legs (series, side, amount, closing, collateral) and 4 pending intents |
| escrow | `["escrow"]` | users' USDC: pending intents and written legs' collateral |
| buffer | `["buffer"]` | Vanna's USDC: pays premiums, sales and long payouts; takes purchases and short payouts |

**Intents** (`trade.rs`)

| Intent | Submitted with | Escrowed on submit | Filled by the operator with | On the fill |
|---|---|---|---|---|
| `Open` (buy) | `submit_open(amount, max_usdc, ttl_secs)` | `max_usdc` | `fill_open` | pays `hedge_usdc + spread` ≤ `max_usdc` into the buffer, refunds the rest; long leg |
| `Close` (sell a long) | `submit_close(amount, min_usdc, ttl_secs)` | nothing | `fill_close` | the buffer pays `hedge_usdc − spread` ≥ `min_usdc` |
| `OpenShort` (write) | `submit_short(amount, min_usdc, collateral, ttl_secs)` | `collateral`, at least the initial requirement at live Pyth spot | `fill_short` | collateral re-checked at the fill's spot; the buffer pays the premium `hedge_usdc − spread` ≥ `min_usdc`; short leg |
| `CloseShort` (cover) | `submit_cover(amount, max_usdc, ttl_secs)` | `max_usdc` less the leg's pro-rata collateral, which pays first | `fill_cover` | pays `hedge_usdc + spread` ≤ `max_usdc` into the buffer; the rest of the collateral comes back |

- `hedge_usdc` is what Derive charged or paid, its fee included. The venue adds or takes `spread_per_contract` on top.
  `hedge_ref` (sha256 of Derive's quote id) is emitted in `IntentFilled` and ties every Solana fill to its Derive trade.
- An intent lives `intent_ttl_secs` by default, or up to 7 days good-til-time (`ttl_secs`), never past the series'
  cutoff (orders that open) or its expiry (orders that close). After that anyone may `cancel_intent` and the escrow goes
  back. Before it, the owner may only `request_cancel`; the operator cancels unless it is already hedging the order,
  in which case the fill lands.
- Nothing new within `cutoff_secs` of expiry. Caps: `max_intent_usdc` per intent, `hourly_open_usdc` and
  `hourly_close_usdc` across the venue, `max_open_amount` per series. A position never holds both sides of a series.

**Marks, collateral, liquidation** (`state.rs`)

```
time value cap  = (short_initial_bps − short_maintenance_bps) × spot        25% − 15% = 10% of spot
value cap       = min(intrinsic(spot) + time value cap, spot)                a put: at most its strike
fresh mark      = min(operator's mark, value cap)                            posted within mark_ttl_secs, before expiry
call collateral ≥ max(fresh mark, intrinsic) + bps × spot                    25% (initial) to write, 15% (maintenance) to hold
put collateral  = strike                                                     cash-secured: never liquidated
cost to close   = max(fresh mark, intrinsic) × (1 + discount)                a short, fresh mark
                = (intrinsic + 15% × spot) × (1 + discount)                  a short, no fresh mark (a penalty)
                ≤ spot
long value      = max(fresh mark, intrinsic) × (1 − discount)                discount: liquidation_discount_bps
```

- The operator posts Derive's mark for every series with open interest. A mark is cut to the value cap, so a mark
  alone cannot push a leg written at the initial requirement under maintenance, and `fill_close` and `fill_short`
  refuse to pay more than the value cap per contract out of the buffer (`FillAboveValue`).
- `liquidate_leg(amount)`. Anyone may close a written call whose collateral (with any cover's share) is under
  maintenance: it is bought back into the buffer at the cost to close, paid from its own collateral; the rest goes to
  the owner, and any shortfall is the venue's. The integrator's accounts (Vanna margins) may also liquidate their own
  legs inside a Vanna liquidation: longs sold to the buffer at their long value, shorts bought back at a fresh mark
  only. Closes resting on the leg are cancelled first, so an order that will never fill cannot shield it. The leg's
  contracts are added to `Series.unhedged`; the operator unwinds them on Derive and calls `confirm_unwind`.

**Settlement** (`settle.rs`)

- `settle_series(price)`, after expiry. The Pyth update must be the first one at or after expiry
  (`prev_publish_time < expiry`) and within `settlement_window_secs` of it. The operator passes Derive's settlement
  price, which must be within `settlement_band_bps` (2%) of that Pyth price. After `settlement_fallback_secs` anyone
  may settle at Pyth's price. After 7 days the admin may settle from any usable update in the day after expiry.
- `settle_position`, anyone, per position and series. A long is paid `intrinsic(settlement price) × amount` from the
  buffer. A short pays `min(payout, collateral)` from its collateral into the buffer and gets the rest back.
- Between expiry and settlement a long counts at most its last mark from before expiry, and a short costs intrinsic
  plus the settlement band.

**Admin and operator.** `initialize` is signed by the program's upgrade authority, which becomes the admin (handed over
in two steps: `propose_admin`, `accept_admin`). The admin sets `Limits` (maintenance strictly below initial), the
operator, the integrator, the underlyings (a feed cannot change while series on it are unsettled) and the CCTP
treasury, and may withdraw from the buffer. The operator is a hot key: it lists series, posts marks, fills, cancels,
settles and sweeps buffer USDC to Vanna's Derive account (`sweep_to_derive`: a fixed destination, a floor, a daily cap,
a fee cap). Every fill stays inside the owner's limit, the value cap and the hourly caps; a settlement stays inside the
band. Values the Vanna core registers (`register-options`): a $0.20 spread a contract, marks and Pyth prices at most
120 s old, 25% initial and 15% maintenance on a written call, a 10% liquidation discount. On the fork
(`options-venue-fork`): 60 s intents, a 1 h cutoff, a 10-minute settlement window, a 30-minute fallback.

## Derive: the operator's RFQ hedge

[Derive](https://derive.xyz) is an options exchange with an order book and an RFQ system, in which market makers
quote a requested trade privately. Vanna holds a Derive account, with one subaccount per Derive risk universe
(`DERIVE_SUBACCOUNTS`: ETH and BTC options in one, SOL in another). Its operator bot
(`bot/` in the options repo, `ecosystem/vanna-options-solana`; `npm run options-bot -- run`, signing with a Derive session key) is the only
party that trades there. Users and gamma vaults never touch Derive; the gamma keeper only reads its public API.

Each loop (`POLL_MS`, 2 s):

| Step | Code | What |
|---|---|---|
| List | `lister.ts`, hourly | Lists Derive's options from 2× the cutoff to 14 days out, strikes within 15% of the index, the 6 nearest per expiry, each capped at 50 contracts of open interest |
| Hedge and fill | `executor.ts`, `batch.ts`, `derive.ts` | Below |
| Liquidate | `keeper.ts` | Closes written calls under maintenance (`liquidate_leg`, the same formula the program checks) |
| Unwind | `marker.ts` (`runUnwinder`) | Trades back on Derive what liquidations left in `Series.unhedged`, then `confirm_unwind` |
| Mark | `marker.ts`, every 30 s | Posts Derive's mark for every series with open interest |
| Settle | `settler.ts` | Fetches Pyth's first update after expiry from Hermes, posts it with Pyth's receiver and calls `settle_series` with Derive's settlement price in the same transaction |
| Monitor | `monitor.ts` | Compares each series' net on Solana (`open_amount − short_amount − unhedged`) with the Derive position; on drift, stops the series' trading. Warns when the buffer is under max(target, 1.2 × the longs' intrinsic) |
| Treasury | `treasury.ts`, `cctp.ts` | Moves USDC between the buffer and Derive over Circle's CCTP (through Ethereum). The buffer keeps a floor that values every long at a shocked price for the hours money takes to come back from Derive; only the surplus is swept |

**A hedge, step by step** (`runExecutor` → `clearBatch` → `DeriveVenue.hedge`):

1. **Batch.** Pending intents are grouped by series. A group waits `BATCH_WINDOW_MS` (1.5 s) from its first intent, so
   orders a moment apart net into one Derive trade. An intent with 10 s or less left goes at once; under
   `MIN_REMAINING_SECS` (20 s) it is cancelled.
2. **Bound.** Each intent's limit becomes the worst Derive price per contract it allows, after Vanna's spread and
   Derive's fee:
   ```
   Derive fee         = base_fee + min(taker_rate × index × qty, 12.5% × price × qty)
   buy  (Open, CloseShort):   price × qty + fee ≤ limit − spread
   sell (Close, OpenShort):   price × qty − fee ≥ limit + spread
   ```
   Before hedging, the bot checks what the program will check at the fill: the venue's hourly caps, a close or a
   write asking no more than the value cap, a write's collateral meeting the initial requirement at live Pyth spot. An
   order that fails is cancelled and refunded. A good-til-time order blocked only by price waits and retries every
   15 s.
3. **Net.** Buys less sells in the series. If they cancel exactly, the orders cross inside Vanna at Derive's mark: no
   Derive trade and no Derive fee.
4. **RFQ.** Otherwise the net goes to Derive as a one-leg RFQ (`rfq.sendRfq`): all or nothing (`partialFillStep` is
   the whole amount), bounded by `maxTotalCost` (a buy) or `minTotalCost` (a sell) at the batch's loosest limit. The
   bot polls `rfq.getBestQuote` every 500 ms for up to `RFQ_TIMEOUT_MS` (15 s). It executes a best quote inside the
   bound that every member's limit accepts (`rfq.executeQuote`, with Derive's suggested max fee). If some members'
   limits reject it, those are cancelled and the rest go again, for up to three rounds. With no quote in time the RFQ
   is cancelled; with `HEDGE_ROUTE=rfq-then-book` (the default is `rfq`) a fill-or-kill limit order then goes to the
   book at the tightest bound, at most 3% through the top of book. At most 3 RFQs are open at once, and the bot makes
   at most 4 Derive calls a second.
5. **Allocate.** Every member gets the same price and Derive's fee pro rata to its quantity:
   `hedge_usdc = price × qty ± fee share`, rounded against the owner.
6. **Fill on Solana.** `fill_open`, `fill_close`, `fill_short` or `fill_cover`, with `hedge_usdc` and
   `hedge_ref = sha256(quote id)`, plus an idempotent create of the owner's USDC account. If the fill does not land
   (and the chain confirms it did not), the Derive trade is flattened (IOC within `UNWIND_SLIPPAGE_BPS`, 10%) and the
   intent cancelled. A partial Derive fill is flattened the same way.
7. **Recover.** The RFQ id and every fill are written to the state file before the bot acts on them. After a restart,
   an intent marked as hedging is matched to its Derive fill (`rfq.getQuotes`, status `filled`) before anything is
   sent again.

For a gamma vault this means: a write is a sale on Derive, and the vault receives the RFQ's price less Derive's fee and
$0.20 a contract, at least the `min_usdc` the keeper asked (Derive's bid less fee and spread, less 3%). A buy-back is a
purchase: Derive's ask plus fee plus $0.20, at most `max_usdc`, which the vault caps at `option_band_bps` over the
venue's fresh mark. With `DRY_RUN` (the default) the bot trades nothing on Derive: it prices each hedge off Derive's
book and still fills on Solana, for forks and tests.

## vanna-gamma-keeper

[`vanna-gamma-keeper/`](vanna-gamma-keeper) is the keeper the gamma vaults run: it executes the short gamma strategy on
Vanna's options venue and Phoenix. Every minute, per vault, it reads the chain (the vault, the venue, Phoenix), Derive's
option chain (`public/get_tickers`: bid, ask, mark, IV and greeks per strike; `public/get_all_instruments`: fees and
steps) and Derive's index candles (`public/get_index_chart_data`: realized volatility). It plans four phases, each on a
fresh chain read, simulates every action and sends only what the chain accepts. Its key is the vault program's
keeper; every action is checked again on chain against the vault's caps.

1. **Housekeeping.** `settle_position` for settled series, cancel orders the operator left resting 600 s and expired
   ones, pay the withdrawal queue.
2. **Defend**, per call, in order: `windDown` (buy everything back); Derive's delta ≥ `closeDelta` (0.9); the edge has
   flipped (buying back costs at least 15% and $25 less than the call's value at the forecast); the book is over 150%
   of its gamma budget; the mark is under 3 bps of spot with 48 h left (take the profit); under `minDelta` with theta
   under 2 bps a day of its collateral. A buy-back goes only if Derive's ask, fee and the spread fit `option_band_bps`
   over the venue's mark. Collateral under maintenance + 5% of spot is topped up to the initial level.
3. **Perp.** Long `hedgeRatio × Σ (Δ × calls)`, traded once 20% off target. Phoenix margin: 70% of notional
   targeted, 55% floor when idle is short, released above 150%.
4. **Write.** One order at a time (none while a write rests on the venue), only if every gate holds:

| Gate | Default |
|---|---|
| Regime: the last 1 or 3 days' realized vs the month's | < 1.5× (`stressRatio`) |
| Regime: a 15-minute jump within the hour | < 4σ (`jumpSigmas`) |
| Regime: near expiry's ATM IV vs the next one's | < 15% over (`maxBackwardationBps`) |
| Regime: candle age | ≤ 2 h |
| Call: delta, IV, Derive's spread, time to cutoff | 0.10 to 0.40, ≥ 30%, ≤ 30% wide, ≥ 12 h |
| Edge: bid IV − forecast | ≥ 5 points (`minVolEdge`) |
| Edge: share of the net premium | ≥ 25% (`minEdgeShareBps`) |
| Edge: APR on capital | ≥ 15% (`minAprBps`) |

```
net premium = Derive bid − Derive fee − venue spread
fair        = Black-76(F, K, σ_forecast, T)
hedge cost  = hedgeRatio × (2|Δ| + Γ S σ √T √(2/π)) × S × perpCostBps
edge        = net premium − fair − hedge cost          ≈ vega × (bid IV − σ_forecast) − costs
ROC/day     = edge / (collateral + hedge margin) / days to expiry           the best one is written
σ_forecast  = HAR blend of short (max of 1-day, EWMA), week (max of 7-day, Parkinson) and month, + 5%
              weights by time to expiry: (0.6, 0.3, 0.1) within a day, (0.45, 0.35, 0.2) within three, (0.3, 0.4, 0.3)
size        = min( 90% of deployable value / (collateral + hedge margin at max(Δ at 70%, 0.9 at 55%)),
                   gamma budget: the book's 3σ-day loss ≤ 5% of value,
                   max_calls, free idle, the venue's per-order and series caps,
                   rally room: (max_rebalance_usd − held calls' hedge growth to 0.9) / ((0.9 − Δ) × S) )
min_usdc    = net premium × (1 − 3%)
```

```bash
cd vanna-gamma-keeper && npm install
npm run scan -- ETH          # Derive only: every call weighed now, its edge, why it would or would not write
npm run keeper -- status     # per vault: capital, legs, greeks, forecast, regime, what it would write
npm run keeper -- plan       # one tick, simulated, nothing sent
npm run keeper -- once       # one tick, sent if KEEPER_SEND=true
npm run keeper -- run        # a tick every tickSecs
npm run backtest -- --asset ETH --end 2025-12-07 --band 1500 --rebalance 100000
npm run typecheck && npm test
```

Settings: `config/keeper.json` (vaults, Derive currency, per-vault overrides of `DEFAULT_STRATEGY` in
`bot/src/strategy.ts`); the environment (`KEEPER_RPC_URL`, `KEEPER_KEYPAIR`, `KEEPER_SEND`, `KEEPER_VAULTS`, ...) is in
its README. An unknown or contradictory setting stops it at start. `windDown` closes a vault: every call bought back,
the perp sold, the margin returned to idle. `npm run deploy-gcp` runs it under systemd on a Compute Engine VM.
`docs/strategy.md` explains every rule and setting; the Claude Code skill `.claude/skills/gamma-vault-trader` judges
the market, reads `scan`, `status` and `plan`, and tunes the settings.

**Backtest** (`live-test/backtest.ts`): Derive's index candles for the price and realized volatility, Deribit's DVOL
as the implied volatility (flat skew unless `--skew`), fills at the quoted bid and ask, funding 11% a year. Flags set
the vault's caps (`--band`, `--rebalance`, `--collateral-bps`, `--margin-bps`, `--max-calls`) and any strategy setting
(`--set closeDelta=0.65`). On six asset-years (ETH and BTC, the years to December 2024, 2025 and 2026, a $100,000
vault), the six yearly returns sum to:

| Keeper and caps | Six years summed |
|---|---|
| Old defaults (buy back at 0.65 delta, size scaled by edge), launch caps | +3.7% |
| Current defaults (0.9, full size, rally cap), launch caps (`option_band_bps` 500, `max_rebalance_usd` $50k) | +9.7% |
| Current defaults, `option_band_bps` 1,500, `max_rebalance_usd` $100k a day | +12.5%, worst drawdown −4.1% |

The vault was invested a fifth to half of the time: the gates write only when Derive's bid clears the forecast. Before
the current defaults run a real vault, raise its `option_band_bps` to 1,500 and its `max_rebalance_usd` to about its
value a day (`update_gamma_vault`). At $50k a day the hedge fell $36k (ETH) and $38k (BTC) short on the morning of the
2024-09-20 expiry; at $100k it stayed in its band at every check.

## Flywheel

```mermaid
flowchart LR
    pred["YES / NO deposits"] -->|"matched pairs → USDC"| pool["Vanna USDC pool"]
    pool -->|"borrowed by margin accounts"| venues["Basis vault · Gamma vault · Phoenix perps"]
    venues -->|"borrow interest"| pool
    pool -->|"lending yield"| pred
```

More USDC supplied means more to borrow. More borrowing means more interest, which flows back to lenders and prediction depositors.

## Risks

- **Negative funding.** When funding turns negative, the basis vault loses value slowly, and a leveraged position also pays borrow interest.
- **Realized above implied.** The gamma vault is short volatility: when the asset moves more than the IV it sold, the delta-hedged book loses, whatever the direction. The keeper writes only on a forecast edge and buys back when the edge flips, but the forecast can be wrong.
- **A rally through the strike.** The gamma vault's calls lose `S_T − K` each, paid from their own collateral and never more than it. The long perp follows their delta up to 0.9 and earns most of it back; a gap between ticks, or `max_rebalance_usd` running out, leaves part unhedged.
- **Gamma vault liquidity.** A liquidator leaving a gamma vault is paid at once only from its idle cash (10% kept). Beyond that it waits in the queue until calls settle, so the shares' collateral cap is kept low.
- **The options venue's operator.** It posts the marks and fills the vault's orders, within the vault's own limits, and settles each series on Pyth's price within its band.
- **Derive.** Every fill is hedged there. If Derive is down or quotes nothing inside an order's limit, orders are cancelled and refunded, buy-backs cannot fill, and open legs settle on Pyth. Users' USDC never leaves Solana; Vanna's own USDC moves between the buffer and Derive over CCTP (about 15 minutes for Ethereum finality), so the buffer keeps a floor sized for that delay.
- **Leveraged perps.** A position moves `L_vanna × L_perp` times the price. Vanna liquidates the account once it falls below its borrowing line.
- **Prediction exits that need USDC.** These wait while Vanna's USDC pool is fully borrowed or paused. Exits covered by unmatched tokens do not wait.
- **Trusted parties.** World's operator resolves markets and can move outcome tokens. Backed can pause xStocks. Phoenix must onboard every trader account.
- **CASH/USDC depeg.** The vault counts CASH and USDC at par. While CASH trades above USDC, exits that need a swap wait.

## Repository

| Path | What it is |
|---|---|
| `programs/` | The Vanna core: `vanna_credit_layer`, `vanna_oracle`, `vanna_validator` (integrations today: Jupiter, Kamino, Perena, Phoenix perps with Ember, the basis and gamma vaults); `outcome_yield_pool`, the Prediction Earn Vault; `vanna_hedging_vault`, the hedging vaults (the Phoenix basis vaults and the gamma vaults); `vanna_options`, Vanna's options venue, where the gamma vaults write their calls |
| `ecosystem/vanna-options-solana` | The options repo (a git submodule): the venue's operator bot (`bot/`: Derive RFQ hedging, marks, settlement, treasury). Its program is built from `programs/vanna_options` |
| `vanna-gamma-keeper/` | The gamma vaults' keeper: the short gamma strategy, its tests, backtest and docs (`docs/strategy.md`) |
| `tests/` | Integration tests in LiteSVM: the built programs next to mainnet snapshots in `tests/fixtures/` (`prediction_vault`: the vault against Vanna, World's prediCt and Jupiter; `basis_vault`: the basis and gamma vaults) |
| `scripts/` | TypeScript CLI: config-driven deploy (`config/*.json`), per-instruction commands, fork tools; `prediction-vault` deploys the Prediction Earn Vault, `basis-vaults` the three basis vaults and `gamma-vaults` the three gamma vaults (SOL, ETH, BTC); `gamma-keeper` is the gamma vaults' keeper bot |

Phoenix perps, the basis vaults and the gamma vaults are built on top of this core.

The Prediction Earn Vault is a port of a Solidity pool built for Polymarket (`solidity_yield_vault/`, reference only).
It keeps that pool's share math and rounding exactly, and its layout:

| Solidity | `programs/outcome_yield_pool/src` |
|---|---|
| `OutcomeYieldPool.sol` | `pool.rs`: deposit, merge, redeem, settle, redeem after settlement |
| `OutcomeYieldPoolFactory.sol` | `factory.rs`: config, market allowlist, `create_pool` |
| `interface/`, events and errors | `lib.rs` (instructions), `state.rs` (accounts, constants, events, errors) |
| `libraries/SharesMathLib.sol` | `libraries/shares_math.rs` |
| `IConditionalTokens`, `IERC4626` | `interface/predict.rs` (World's prediCt), `interface/vanna.rs` (Vanna's USDC reserve), plus `interface/jupiter.rs` for CASH ↔ USDC |
| `test/{unit,integration,invariant}`, `Base.t.sol` | `tests/prediction_vault/{unit,integration,invariant}`, `base.rs` |
| `script/Deploy.s.sol` | `scripts/src/prediction/deploy.ts` |

One value differs: `VIRTUAL_SHARES` is 1e3, not 1e6, because SPL supply is a u64. At 1e6 a side would stop taking
deposits at about 18 million CASH. `npm run flatten` writes the whole program as one file, `flattened/outcome_yield_pool.rs`,
for review.

## Build and test

Needs Rust 1.89.0 (from `rust-toolchain.toml`), Solana CLI 2.3 with platform-tools v1.52, Anchor CLI 1.1.2 and Node.js 20+.

```bash
# Programs -> target/deploy/*.so
for p in vanna_credit_layer vanna_oracle vanna_validator outcome_yield_pool vanna_hedging_vault; do
  cargo build-sbf --tools-version v1.52 --manifest-path programs/$p/Cargo.toml
done

# Vanna's options venue (the gamma vaults write their calls on it). Build it outside target/deploy (in place, cargo
# would write a new program keypair there, not the venue's 9Qca... key), then copy it next to the others.
cargo build-sbf --tools-version v1.52 --manifest-path programs/vanna_options/Cargo.toml --sbf-out-dir /tmp/vanna-options
cp /tmp/vanna-options/vanna_options.so target/deploy/

# IDLs -> target/idl/*.json (the scripts read them)
for p in vanna_credit_layer vanna_oracle vanna_validator outcome_yield_pool vanna_hedging_vault vanna_options; do
  anchor idl build -p $p -o target/idl/$p.json -t target/types/$p.ts
done

cargo test --manifest-path tests/Cargo.toml                   # Rust suites (build the programs first)
cargo test -p vanna_options                                   # the options venue on its own
cargo test --manifest-path tests/Cargo.toml --release --test prediction_vault   # the vault's suite alone
(cd tests/basis_vault && cargo test)                          # the basis and gamma vaults, alone and as a margin's venue (see its Cargo.toml)
cd scripts && npm ci && npm run typecheck && npm test         # deploy end to end in LiteSVM
```

The basis vault suite runs Phoenix's mainnet programs in Phoenix's own LiteSVM fixture, in its own workspace (Rust 1.93+).
Its `margin` target also writes the Phoenix chain the scripts' basis and gamma deploy tests run on
(`target/basis-vault/phoenix-chain.json.gz`), so run it before `npm test`. Its `gamma` target runs the gamma vaults
against the real `vanna_options` program: the keeper's limits, valuation at fresh and stale marks, and a margin
depositing, borrowing against the shares and being liquidated. Its `execution` tests follow every dollar of a call
from the buyer to the vault and back at settlement (in, at and out of the money, and past the collateral), and print
each step's ledger with `cargo test --test gamma execution -- --nocapture`. Its `chain` test writes the chain the
keeper bot's test runs on (`target/basis-vault/gamma-keeper-chain.json.gz`): the ETH vault a week into its life, with
last week's calls settled, a withdrawal queued and this week's calls listed. Run it before `npm test`.

The keeper bot's test (`scripts/test/gamma-keeper.test.ts`) runs the bot on the real programs on that chain. A
stand-in serves Derive's quotes from Black-76, and the test fills the vault's orders at them as the venue's operator.
It runs a week of ticks: settle, pay the queue, write, hedge, buy back in a rally, and roll. It also covers the defence
(top-up, no top-up past the collateral, take-profit buy-back), Derive down, a stranger's key, and the caps.

Deploy the Prediction Earn Vault after Vanna and its USDC pool. `apply` deploys the program when it is missing,
initializes its config (signed by the upgrade authority), allows the markets in `scripts/config/prediction-vault.json`
and creates one pool per market over Vanna's USDC reserve:

```bash
cd scripts
npm run deploy -- apply --network fork                # Vanna first
npm run prediction-vault -- plan --network fork        # what it would send
npm run prediction-vault -- apply --network fork
npm run prediction-vault -- status --network fork
# mainnet: add --yes; the first deploy needs the keypair of 4kFzca1u9TUAVK7BjJZ5vVtfJ2QRATs38vN8Bq6qZwG3 (--program-keypair)
```

Deploy the basis vaults after Vanna. `apply` deploys `vanna_hedging_vault` when it is missing, initializes it (signed
by the upgrade authority), creates the three vaults of `scripts/config/basis-vaults.json` (each vault's Phoenix market,
order book, tick and lot size are read from Phoenix's accounts on chain), prices PHUSD and each vault's shares in the
oracle, registers the shares as collateral and the vault program as an integration. Set `keeper` in the config first.
Phoenix must then onboard each vault's trader (its onboarding is permissioned); `status` lists them:

```bash
cd scripts
npm run basis-vaults -- plan --network fork
npm run basis-vaults -- apply --network fork
npm run basis-vaults -- status --network fork
# mainnet: add --yes; the first deploy needs the keypair of GtuQoYxzytGKtLqQGkYrVbsaPHTZN5jboP25DrSmKvGr (--program-keypair)
```

Deploy the gamma vaults after the basis vaults (which deploy, initialize and register `vanna_hedging_vault` and price
PHUSD). Vanna's options venue must be live, with each vault's underlying listed at the index and Pyth feed that
`scripts/config/gamma-vaults.json` names; `apply` checks this on chain before it sends anything. It creates the three
vaults with their caps, prices each vault's shares in the oracle (`PhoenixGamma`) and registers them as collateral
(collateral only: margins deposit through the validator). It stops if the new assets would not fit a margin's limits.
Phoenix must then onboard each vault's trader; `status` lists them:

```bash
cd scripts
npm run gamma-vaults -- plan --network fork
npm run gamma-vaults -- apply --network fork
npm run gamma-vaults -- status --network fork
# mainnet: add --yes; --admin <multisig> --export file.json builds the transactions for a multisig instead
```

Run the keeper bot with the vault program's keeper key (set as `keeper` in `scripts/config/basis-vaults.json`):

```bash
cd scripts
npm run gamma-keeper -- plan --network fork     # what it would do now: plans and simulates, sends nothing
npm run gamma-keeper -- once --network fork     # one tick
npm run gamma-keeper -- run --network fork      # a tick every tickSecs, until Ctrl-C
# mainnet: add --yes; --keypair <keeper key>, --vault ETH for one vault, --lookup-table <address> to reuse its table
# DERIVE_API and PHOENIX_API override the endpoints in config/gamma-keeper.json
```

**End to end on a mainnet fork.** Everything above runs on a local [surfpool](https://github.com/txtx/surfpool) fork of
mainnet, version 1.9 or later (earlier versions cannot run Phoenix's SBPF v3 program). Start it with the admin, keeper
and operator keys funded, then deploy in this order. The fork has no options venue, so `options-venue-fork` writes
`vanna_options` (the venue's `main`, from `target/deploy`) onto it. It then initializes the venue with the operator,
lists each gamma vault's underlying and funds the buffer:

```bash
surfpool start --network mainnet --no-tui --airdrop-keypair-path admin.json --airdrop <keeper> --airdrop <operator>
cd scripts && export ANCHOR_WALLET=admin.json
npm run deploy-fork && npm run deploy -- apply --network fork
npm run prediction-vault -- apply --network fork  # with markets still open in the vault config
npm run basis-vaults -- apply --network fork      # with `keeper` set in the basis config
npm run options-venue-fork -- --operator <operator address>
npm run gamma-vaults -- apply --network fork
npm run gamma-e2e-fork -- --keeper keeper.json --operator operator.json
```

`gamma-e2e-fork` runs an ETH gamma vault through a week. A holder deposits $20,000. The keeper bot writes calls on the
venue and buys the perp on Phoenix's mainnet book. Vanna's oracle prices the share. The holder takes part out at once.
The fork then travels to expiry, the series settles, and the keeper settles the leg and closes the perp. The holder
queues the rest, the keeper pays it, and the vault ends empty. Each step passes or fails. The script plays the parts
nobody plays on a fork:
- **The venue's operator.** It lists Derive's weekly calls, posts Derive's marks and fills the vault's orders at Derive's bid.
- **Phoenix's onboarding.** It sends Phoenix's own `set_trader_capabilities_delegated`, with the risk authority in Phoenix's global config set to the admin for that one transaction.
- **Phoenix's oracle and makers.** It copies the market's marks, book and live splines from mainnet and restamps them to the fork clock before every Phoenix transaction.
- **Pyth.** The asset's feed follows Derive's index; mainnet's push account for it can be days old.

The fork's clock cannot go back, so run it on a fresh fork, or pass `--skip-expiry`.

Live checks against mainnet (read-only; set `RPC_URL` for your own RPC):

```bash
cargo test --manifest-path tests/Cargo.toml --test test_oracle_live -- --ignored --test-threads=1 --nocapture
cd scripts && npm run check-config
```

