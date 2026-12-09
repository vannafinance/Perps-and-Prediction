# Vanna: Perps and Prediction

> [!IMPORTANT]
> ## ▶ [Watch the pitch video (3 min)](https://youtu.be/GzhS-KRlhKs)
>
> We missed adding this pitch video to our submission, so it is linked here to be reviewed with the rest of the project.

**Technical video (8 min):** [youtu.be/egwn9CFC5nw](https://youtu.be/egwn9CFC5nw) · **Try the app:** [test.solana.vanna.finance](https://test.solana.vanna.finance), access code **2861** (Solana mainnet fork with test funds)

Vanna credit layer protocol. On the **Earn** page, lenders supply USDC (or USDT, SOL) and earn interest. On the **Margin** page, a user deposits collateral into a margin account and borrows against it with leverage. The validator checks every call the account makes, and the core re-checks the account's health after each one.

This repo connects that credit to four products:

| | Product | For | Earns |
|---|---|---|---|
| 1 | **Prediction Earn Vault** | Holders of YES / NO tokens | Vanna's USDC lending rate, while keeping the bet |
| 2 | **Gamma vault** on Vanna options and Phoenix | Margin users (borrowed USDC), or anyone with USDC | Implied minus realized volatility (short gamma): short weekly calls, delta hedged with a long perp |
| 3 | **Basis vault** on Phoenix | Margin users (borrowed USDC), or anyone with USDC | Phoenix funding, delta neutral |
| 4 | **Leveraged perps** on Phoenix | Margin users | Price moves, with Vanna leverage × Phoenix leverage |

Product 1 adds USDC to Vanna's pools. Products 2, 3 and 4 borrow from them. Together they form a loop (see [Flywheel](#flywheel)).

[App](https://test.solana.vanna.finance) · [Docs](https://docs.vanna.finance) · [Pitch video](https://youtu.be/GzhS-KRlhKs) · [Technical video](https://youtu.be/egwn9CFC5nw)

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

    holder(["YES / NO holder"]) -->|"deposit"| pred["Prediction Earn Vault"]
    lender(["Lender"]) -->|"supply USDC"| pool
    trader(["Trader"]) -->|"deposit collateral"| margin

    pred -->|"merge YES + NO → CASH"| world[("World prediCt")]
    pred -->|"CASH → USDC"| jup[("Jupiter")]
    pred -->|"supply USDC"| pool

    margin -->|"farm"| gamma["Gamma vault<br/>short weekly calls + long perp"]
    margin -->|"farm"| basis["Basis vault<br/>spot long + 1x perp short"]
    margin -->|"trade"| perps["Perp position<br/>up to 5x"]
    gamma -->|"write calls"| options[("Vanna options")]
    options -->|"operator hedges by RFQ"| derive[("Derive")]
    gamma -->|"long perp"| phoenix[("Phoenix perps")]
    basis --> phoenix
    basis -->|"USDC ↔ asset"| jup
    perps --> phoenix
```

| Component | Role |
|---|---|
| `vanna_credit_layer` | Lending pools (Earn), margin accounts (Margin), borrowing, health checks, liquidation. Every external call goes through `margin_execute`. |
| `vanna_oracle`, `vanna_validator` | Price every holding, Phoenix positions included. Decide which calls a margin account may make and how much each may spend. |
| `Vanna_outcome_yield_pool` | The Prediction Earn Vault, one pool per World market |
| `vanna_hedging_vault` | Hedging vaults, per asset (SOL, ETH, BTC): a gamma vault that sells calls on Vanna's options market (`vanna_options`), and a basis vault hedged on Phoenix perpetuals |
| `vanna_options` | Vanna's options market on Solana, where the gamma vaults sell their calls. Vanna's operator hedges every trade on Derive by RFQ and settles at Derive's price |
| Keepers | Prediction: merge matched pairs, `settle` on resolution. Gamma: [`vanna-gamma-keeper`](vanna-gamma-keeper) decides and sends the trades ([§2](#2-gamma-vault)). Basis: reinvest funding, restore margin |

## 1. Prediction Earn Vault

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

**Bet slip: many bets at once**

On the app's Predict page, an event with more than one outcome (a match, a multi-outcome question, a price ladder)
has two ways to buy: **One outcome** and **Bet slip**. The bet slip buys several outcomes together:

- **Up to 8 outcomes**, each YES or NO with its own amount (0.1 to 5,000 CASH or USDC). Each one shows its shares,
  average price and payout, e.g. "183.15 shares at 27.3¢, pays $183.15 if right".
- **Every ending shown before buying.** The slip shows the total cost and an "If this happens / Pays / Profit" table,
  one row for each way the event can end.
- **One wallet approval.** "Buy all" builds every purchase, and the wallet signs them all at once.
- **Earns from the start.** On a market the vault allows, the sides bought go into the vault in the same batch. An
  outcome on another market is marked "Not in Vanna's pool yet" and its tokens stay in the wallet.

Example: 50 CASH on Aston Villa YES at 27.3¢ and 50 CASH on Draw YES at 25.3¢, 100 CASH in total:

| If this happens | Pays | Profit |
|---|---|---|
| Aston Villa wins | $183.15 | +$83.15 |
| Draw | $197.63 | +$97.63 |
| The other team wins | $0 | −$100 |

**Why it boosts liquidity**

- **For Vanna.** Every matched pair adds 1 USDC to the pool that margin users borrow from to farm the gamma and basis vaults or trade on Phoenix.
- **For prediction markets.** A position earns while it waits for resolution. The scarce side earns the full rate, which gives traders a reason to buy it on the market.

**Guardrails**

- **No outcome-token prices.** The only price used is CASH/USDC, and every swap is checked against par. The keeper may accept up to `max_swap_loss_bps` below par (at most 100 bp), within a loss budget of 10 bp a day per pool.
- **Isolated markets.** Each market has its own pool (a PDA seeded by market and reserve), so markets never share funds.
- **Late deposits.** Deposits stop as soon as World determines the outcome.

## 2. Gamma vault

One vault per asset (SOL, ETH, BTC), in `vanna_hedging_vault`. Users deposit USDC and get shares.

**The strategy.** Each week the vault sells out-of-the-money calls, usually at a delta of about 0.30 to 0.33 (the
bot's range is 0.10 to 0.40), and holds a long Phoenix perp equal to their delta. Three calls at 0.33 delta move like
one unit of the asset, so for every three calls sold the vault holds about one unit long. Price moves on the two sides
mostly cancel. What is left is a short gamma position.

**Where the yield comes from.** Selling a call pays a premium up front. The call loses value every day, and if the
price is still under the strike at expiry, it expires worthless and the vault keeps the whole premium. Keeping the hedge
costs a little each time the price moves (the perp is added to as the price rises and cut as it falls), so the return
is the premium less that cost. It is positive when the asset moves less than the option price implied, which is the
usual case in crypto: implied volatility tends to sit above the volatility that follows.

**The bot keeps the hedge.** Delta changes with every price move and as expiry nears, so the position needs constant
watching. The gamma bot ([`vanna-gamma-keeper/`](vanna-gamma-keeper), on a GCP VM) checks it every minute. It reads
the calls' greeks and implied volatility from Derive, resizes the perp once it drifts 20% off the calls' delta, and buys
a call back if its delta reaches 0.9. It sells only when Derive's implied volatility is at least 5 points over its
forecast of realized volatility, and never right after a price spike or jump. Otherwise the vault waits in USDC.

**When it loses.** A sharp move, above all a jump the hedge cannot follow, can cost more than the premium. Each call
loses at most its collateral.

```
E[P&L]       ≈ vega × (σ_implied − σ_realized)          per call, over its life
value        = idle USDC + call collateral − cost to close the calls + Phoenix equity
share_price  = value / supply
```

**How a call executes**

1. **Write on Solana.** `gamma_write_calls` sends a sell order to Vanna's options market (`vanna_options`). The
   collateral, 40% of spot per call, moves into the market's escrow.
2. **Hedge on Derive.** Vanna's operator sells the same calls on [Derive](https://derive.xyz) by RFQ, then fills the
   order on Solana. The vault receives Derive's price less Derive's fee and a $0.20 spread per contract. Vanna's book
   stays flat: long the vault's calls on Solana, short the same calls on Derive.
3. **Hedge the delta.** `gamma_hedge` sets the long perp; `gamma_cover_calls` buys calls back.
4. **Settle.** At expiry the series settles at Derive's settlement price, which must be within 2% of Pyth's. Each call
   pays `max(0, S − K)` from its own collateral, never more, and the rest comes back to the vault. Vanna's position on
   Derive settles for the same amount.

**Deposits and withdrawals.** USDC in and out at the vault's value; nothing trades on a deposit. The vault keeps 10% of
its value idle for withdrawals; anything larger waits in a queue until calls settle.

**Guardrails** (checked on chain, whatever the bot sends)

- **Calls.** Only on the vault's own asset, 5% to 25% out of the money, at most 8 days, at least 40% of spot as collateral.
- **Buy-backs.** At most `option_band_bps` over the market's mark, and never more than the call's collateral.
- **The perp.** Never longer than the calls, never short, at most `max_rebalance_usd` traded a day.

**With Vanna leverage.** A margin account can deposit into and withdraw from a gamma vault. The oracle prices the share
from the vault's own accounts, so the shares count as collateral.

## 3. Basis vault

One vault per asset (SOL, ETH, BTC), also in `vanna_hedging_vault`. Users deposit and withdraw USDC only and get
shares (plain SPL tokens, no lockup).

**The strategy.** The vault buys the asset at spot and shorts the same amount on Phoenix perps at 1x. When the price
rises, the spot gains what the short loses, and the other way round, so the vault's dollar value stays flat: it is
delta neutral. Jupiter's swap and Phoenix's fill happen in the same instruction, so a deposit is hedged the moment it
lands and nothing waits in a queue.

**Where the yield comes from.** Funding. When more traders are long than short, the perp trades above spot and longs
pay shorts. The vault is always short, so it collects that payment, and the keeper reinvests it into more of the asset
and a bigger short, so it compounds. Phoenix takes only USDC (as PhUSD, through Ember) and native SOL as collateral, so
the SOL vault can short its whole value and the others half of it:

| Vault | Of each USDC deposited | Phoenix margin | Vault APY |
|---|---|---|---|
| SOL | All of it buys SOL | The SOL itself (counted at 80%) | ≈ funding APR |
| ETH, BTC | Half buys the asset, half stays USDC | The USDC, 1x | ≈ funding APR / 2 |

```
value        = asset_held × mark + USDC_margin + unrealized_PnL + unsettled_funding
share_price  = value / supply
vault_APY    ≈ funding_APR × short_notional / value
```

**The keeper watches funding.** Funding moves with the market, so the keeper closes a vault's deposits
(`set_deposits_open`) while 7-day funding is below about 8% a year, and reopens them when it recovers. It also restores
the Phoenix margin and rebalances within the vault's limits.

**When it loses.** If funding turns negative, shorts pay longs and the vault slowly loses value. The vault's own short
also pushes funding down, which is why each short is capped at 25% of the market's open interest.

**Guardrails** (checked on chain)

- **Caps.** Short at most 25% of Phoenix's open interest, plus position, asset and single-deposit caps (at launch: SOL
  $100k and 450 SOL, ETH $300k, BTC $750k), checked on every deposit and reinvest. Caps never block withdrawals.
- **Fair pricing.** Each deposit and withdrawal is priced from the vault's value before and after its own trade, so
  every user pays their own swap and taker fees.
- **Swaps.** Only Jupiter's `shared_accounts_route`, filled within `slippage_bps` of Phoenix's mark. Afterwards the
  vault checks that nothing else moved.
- **Keeper.** Rebalances within 20 bps of the mark and $50k a day per vault (hard ceilings: 50 bps, $500k).
- **No price needed to leave.** While the vault has no Phoenix position (market delisted, Phoenix's views failing),
  `exit_in_kind` pays a holder their part in kind.

**With Vanna leverage.** Borrow USDC on Margin and deposit it into the vault:

```
net_APY = L × vault_APY − (L − 1) × USDC_borrow_APR        L = Vanna leverage (1x–5x in the app)
```

Example (illustrative rates): the SOL vault at 16% and USDC borrow at 8%. At 3x, `3 × 16 − 2 × 8 = 32%` on equity.
Leverage helps only while the vault earns more than the borrow rate. The vault is delta neutral, so price moves barely
touch the margin account's health.

Instructions are in `instructions/{user,keeper,admin}.rs`: `deposit`, `withdraw`, `exit_in_kind`, `rebalance` (keeper),
`set_deposits_open` and `sync_phoenix_accounts`. Those that touch Phoenix take Phoenix's global trader index and active
trader buffer accounts first in `remaining_accounts`; `gti` and `atb` say how many of each.

## 4. Leveraged perps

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

## Flywheel

```mermaid
flowchart LR
    pred["YES / NO deposits"] -->|"matched pairs → USDC"| pool["Vanna USDC pool"]
    pool -->|"borrowed by margin accounts"| venues["Gamma vault · Basis vault · Phoenix perps"]
    venues -->|"borrow interest"| pool
    pool -->|"lending yield"| pred
```

More USDC supplied means more to borrow. More borrowing means more interest, which flows back to lenders and prediction depositors.

## Risks

- **Prediction exits that need USDC.** These wait while Vanna's USDC pool is fully borrowed or paused. Exits covered by unmatched tokens do not wait.
- **CASH/USDC depeg.** The vault counts CASH and USDC at par. While CASH trades above USDC, exits that need a swap wait.
- **Volatility.** The gamma vault is short volatility: when the asset moves more than the options priced, it loses. A fast rally can outrun the perp hedge; each call loses at most its collateral. Withdrawals beyond the 10% idle cash wait until calls settle.
- **Options market and Derive.** Vanna's operator fills, marks and settles the calls, within the vault's limits and Pyth's price. If Derive is down, orders are cancelled and refunded, and open calls settle on Pyth.
- **Negative funding.** When funding turns negative, the basis vault loses value slowly, and a leveraged position also pays borrow interest.
- **Leveraged perps.** A position moves `L_vanna × L_perp` times the price. Vanna liquidates the account once it falls below its borrowing line.
- **Trusted parties.** World's operator resolves markets and can move outcome tokens. Backed can pause xStocks. Phoenix must onboard every trader account.

## Repository

| Path | What it is |
|---|---|
| `programs/` | The Vanna core: `vanna_credit_layer`, `vanna_oracle`, `vanna_validator` (integrations today: Jupiter, Kamino, Perena, Phoenix perps with Ember, the basis and gamma vaults); `outcome_yield_pool`, the Prediction Earn Vault; `vanna_hedging_vault`, the hedging vaults (the Phoenix basis vaults and the gamma vaults); `vanna_options`, Vanna's options market, where the gamma vaults sell their calls |
| `vanna-gamma-keeper/` | The gamma bot: decides and sends the gamma vaults' trades; runs on GCP. Its strategy is in `docs/strategy.md` |
| `tests/` | Integration tests in LiteSVM: the built programs next to mainnet snapshots in `tests/fixtures/` (`prediction_vault`: the vault against Vanna, World's prediCt and Jupiter; `basis_vault`: the basis and gamma vaults) |
| `scripts/` | TypeScript CLI: config-driven deploy (`config/*.json`), per-instruction commands, fork tools; `prediction-vault` deploys the Prediction Earn Vault, `basis-vaults` the three basis vaults and `gamma-vaults` the three gamma vaults (SOL, ETH, BTC); `gamma-keeper` is the gamma vaults' keeper bot |

Phoenix perps, the basis vaults and the gamma vaults are built on top of this core. The options market's operator bot
(Derive RFQ hedging, marks, settlement) is in the [options repo](https://github.com/vannafinance/vanna-options-solana), `bot/`.

`npm run flatten` (in `scripts/`) writes the Prediction Earn Vault as one file, `flattened/outcome_yield_pool.rs`,
for review.

## Build and test

Needs Rust 1.89.0, Solana CLI 2.3 (platform-tools v1.52), Anchor CLI 1.1.2 and Node.js 20+.

```bash
# Build: programs -> target/deploy, IDLs -> target/idl
for p in vanna_credit_layer vanna_oracle vanna_validator outcome_yield_pool vanna_hedging_vault; do
  cargo build-sbf --tools-version v1.52 --manifest-path programs/$p/Cargo.toml
done
# the options market builds outside target/deploy, so cargo does not write a new program key there
cargo build-sbf --tools-version v1.52 --manifest-path programs/vanna_options/Cargo.toml --sbf-out-dir /tmp/vanna-options
cp /tmp/vanna-options/vanna_options.so target/deploy/
for p in vanna_credit_layer vanna_oracle vanna_validator outcome_yield_pool vanna_hedging_vault vanna_options; do
  anchor idl build -p $p -o target/idl/$p.json -t target/types/$p.ts
done

# Test
cargo test --manifest-path tests/Cargo.toml   # the core and the Prediction Earn Vault
cargo test -p vanna_options                   # the options market
(cd tests/basis_vault && cargo test)          # the basis and gamma vaults (Rust 1.93+); run it before npm test
cd scripts && npm ci && npm run typecheck && npm test
```

**Deploy** in this order (run `plan` first to see what each one would send):

```bash
cd scripts
npm run deploy -- apply --network fork             # Vanna
npm run prediction-vault -- apply --network fork   # the Prediction Earn Vault and its markets
npm run basis-vaults -- apply --network fork       # the vault program and the basis vaults
npm run gamma-vaults -- apply --network fork       # the gamma vaults, once Vanna's options market is live
```

Add `--yes` on mainnet. Phoenix must then onboard each vault's trader. Mainnet program keys, the test keeper, an
end-to-end run on a mainnet fork and live checks: [scripts/README.md](scripts/README.md).
