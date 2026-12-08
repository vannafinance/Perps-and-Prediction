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
| `vanna_hedging_vault` | Hedging vaults, per asset (SOL, ETH, BTC): a basis vault hedged on Phoenix perpetuals, and a gamma vault that sells calls on Vanna's options market (`vanna_options`) |
| `vanna_options` | Vanna's options market on Solana, where the gamma vaults sell their calls. Vanna's operator hedges every trade on Derive by RFQ and settles at Derive's price |
| `Vanna_outcome_yield_pool` | The Prediction Earn Vault, one pool per World market |
| Keepers | Basis: reinvest funding, restore margin. Gamma: [`vanna-gamma-keeper`](vanna-gamma-keeper) decides and sends the trades ([§4](#4-gamma-vault)). Prediction: merge matched pairs, `settle` on resolution |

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

One vault per asset (SOL, ETH, BTC), in `vanna_hedging_vault`. Users deposit USDC. The vault sells weekly calls 5% to
25% out of the money and holds a long Phoenix perp equal to the calls' delta, so price moves mostly cancel. What is
left is a short volatility position: the vault earns when the asset moves less than the options' price implied.

```
E[P&L]       ≈ vega × (σ_implied − σ_realized)          per call, over its life
value        = idle USDC + call collateral − cost to close the calls + Phoenix equity
share_price  = value / supply
```

**How a call executes**

1. **Decide.** The gamma bot picks the call (strike, expiry, size) and the least premium it accepts.
2. **Write on Solana.** `gamma_write_calls` sends a sell order to Vanna's options market (`vanna_options`). The
   collateral, 40% of spot per call, moves into the market's escrow.
3. **Hedge on Derive.** Vanna's operator sells the same calls on [Derive](https://derive.xyz) by RFQ, then fills the
   order on Solana. The vault receives Derive's price less Derive's fee and a $0.20 spread per contract. Vanna's book
   stays flat: long the vault's calls on Solana, short the same calls on Derive.
4. **Hedge the delta.** The bot keeps the long perp at the calls' delta (`gamma_hedge`) and buys a call back
   (`gamma_cover_calls`) once its delta reaches 0.9.
5. **Settle.** At expiry the series settles at Derive's settlement price, which must be within 2% of Pyth's. Each call
   pays `max(0, S − K)` from its own collateral, never more, and the rest comes back to the vault. Vanna's position on
   Derive settles for the same amount.

**The gamma bot** ([`vanna-gamma-keeper/`](vanna-gamma-keeper)) is the decision maker: when to write, which call, how
many, when to buy back and how large the hedge is. It runs on GCP (a Compute Engine VM) and every minute reads the
vault's option positions and balances from the chain and the option prices from Derive. It writes only when Derive's
implied volatility is at least 5 points over its forecast of realized volatility; otherwise the vault stays in USDC.

**Deposits and withdrawals.** USDC in and out at the vault's value; nothing trades on a deposit. The vault keeps 10% of
its value idle for withdrawals; anything larger waits in a queue until calls settle.

**Guardrails** (checked on chain, whatever the bot sends)

- **Calls.** Only on the vault's own asset, 5% to 25% out of the money, at most 8 days, at least 40% of spot as collateral.
- **Buy-backs.** At most `option_band_bps` over the market's mark, and never more than the call's collateral.
- **The perp.** Never longer than the calls, never short, at most `max_rebalance_usd` traded a day.

**With Vanna leverage.** A margin account can deposit into and withdraw from a gamma vault. The oracle prices the share
from the vault's own accounts, so the shares count as collateral.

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
- **Volatility.** The gamma vault is short volatility: when the asset moves more than the options priced, it loses. A fast rally can outrun the perp hedge; each call loses at most its collateral. Withdrawals beyond the 10% idle cash wait until calls settle.
- **Options market and Derive.** Vanna's operator fills, marks and settles the calls, within the vault's limits and Pyth's price. If Derive is down, orders are cancelled and refunded, and open calls settle on Pyth.
- **Leveraged perps.** A position moves `L_vanna × L_perp` times the price. Vanna liquidates the account once it falls below its borrowing line.
- **Prediction exits that need USDC.** These wait while Vanna's USDC pool is fully borrowed or paused. Exits covered by unmatched tokens do not wait.
- **Trusted parties.** World's operator resolves markets and can move outcome tokens. Backed can pause xStocks. Phoenix must onboard every trader account.
- **CASH/USDC depeg.** The vault counts CASH and USDC at par. While CASH trades above USDC, exits that need a swap wait.

## Repository

| Path | What it is |
|---|---|
| `programs/` | The Vanna core: `vanna_credit_layer`, `vanna_oracle`, `vanna_validator` (integrations today: Jupiter, Kamino, Perena, Phoenix perps with Ember, the basis and gamma vaults); `outcome_yield_pool`, the Prediction Earn Vault; `vanna_hedging_vault`, the hedging vaults (the Phoenix basis vaults and the gamma vaults); `vanna_options`, Vanna's options market, where the gamma vaults sell their calls |
| `vanna-gamma-keeper/` | The gamma bot: decides and sends the gamma vaults' trades; runs on GCP. Its strategy is in `docs/strategy.md` |
| `tests/` | Integration tests in LiteSVM: the built programs next to mainnet snapshots in `tests/fixtures/` (`prediction_vault`: the vault against Vanna, World's prediCt and Jupiter; `basis_vault`: the basis and gamma vaults) |
| `scripts/` | TypeScript CLI: config-driven deploy (`config/*.json`), per-instruction commands, fork tools; `prediction-vault` deploys the Prediction Earn Vault, `basis-vaults` the three basis vaults and `gamma-vaults` the three gamma vaults (SOL, ETH, BTC); `gamma-keeper` is the gamma vaults' keeper bot |

Phoenix perps, the basis vaults and the gamma vaults are built on top of this core. The options market's operator bot
(Derive RFQ hedging, marks, settlement) is in the [options repo](https://github.com/vannafinance/vanna-options-solana), `bot/`.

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
Its `gamma` target runs the gamma vaults against the real `vanna_options` program. It and the `margin` target write
the chains the scripts' tests run on (`target/basis-vault/*.json.gz`), so run it before `npm test`.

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

Deploy the gamma vaults after the basis vaults, with Vanna's options market live. `apply` creates the three vaults of
`scripts/config/gamma-vaults.json`, prices their shares in the oracle and registers them as collateral. Phoenix must
then onboard each vault's trader; `status` lists them:

```bash
cd scripts
npm run gamma-vaults -- plan --network fork
npm run gamma-vaults -- apply --network fork
npm run gamma-vaults -- status --network fork
# mainnet: add --yes; --admin <multisig> --export file.json builds the transactions for a multisig instead
```

A simple keeper bot for tests and forks (production runs `vanna-gamma-keeper`), with the vault program's keeper key:

```bash
cd scripts
npm run gamma-keeper -- plan --network fork     # what it would do now: plans and simulates, sends nothing
npm run gamma-keeper -- once --network fork     # one tick
npm run gamma-keeper -- run --network fork      # a tick every tickSecs, until Ctrl-C
# mainnet: add --yes; --keypair <keeper key>, --vault ETH for one vault, --lookup-table <address> to reuse its table
# DERIVE_API and PHOENIX_API override the endpoints in config/gamma-keeper.json
```

**End to end on a mainnet fork** ([surfpool](https://github.com/txtx/surfpool) 1.9 or later). Start it with the admin,
keeper and operator keys funded, then deploy in this order:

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

`gamma-e2e-fork` runs an ETH gamma vault through a week: deposit, write, hedge, settle, withdraw. It plays the options
market's operator, Phoenix's onboarding and Pyth, which nobody runs on a fork. The fork's clock cannot go back, so use
a fresh fork or pass `--skip-expiry`.

Live checks against mainnet (read-only; set `RPC_URL` for your own RPC):

```bash
cargo test --manifest-path tests/Cargo.toml --test test_oracle_live -- --ignored --test-threads=1 --nocapture
cd scripts && npm run check-config
```

