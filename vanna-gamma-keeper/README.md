# Vanna gamma keeper

The bot that runs Vanna's gamma vaults (`vanna_hedging_vault` in the core repo). It is the decision maker: when to
sell a call, which one, how many, when to buy it back, and how large the perp hedge is.

Each vault sells weekly out-of-the-money calls on Vanna's options market and holds a long Phoenix perp at their delta.
It earns when implied volatility is above the volatility that follows. Every minute the keeper reads the chain (the
vault, the options market, Phoenix) and Derive (option prices, greeks, index candles), plans, simulates, and sends
only what the chain accepts. The vault's caps are checked on chain on every call it sends.

The strategy and its settings: [`docs/strategy.md`](docs/strategy.md).

## How it decides

Each tick, per vault:

1. **Housekeeping.** Settle expired calls, cancel stale orders, pay queued withdrawals.
2. **Defend.** Buy a call back at 0.9 delta, when the edge flips, when the book is over its gamma budget, or when it is
   nearly worthless. Top up collateral before the maintenance line.
3. **Perp.** Hold the long at the calls' delta.
4. **Write.** In a calm market, the call (0.10 to 0.40 delta) whose bid IV is at least 5 points over the forecast and
   whose edge clears every cost, with the best return on capital per day.

```
edge     = (Derive bid − Derive fee − market spread) − Black-76 at the forecast − hedge cost
ROC/day  = edge / (collateral + hedge margin) / days to expiry
```

## Run

```bash
npm install
npm run scan -- ETH          # Derive only: every call weighed now, and why it would or would not write
npm run keeper -- status     # each vault: capital, legs, greeks, forecast, regime
npm run keeper -- plan       # one tick, simulated, nothing sent
npm run keeper -- once       # one tick, sent if KEEPER_SEND=true
npm run keeper -- run        # a tick every tickSecs
```

| Environment | |
|---|---|
| `KEEPER_RPC_URL` | Solana RPC (a node without `getProgramAccounts`, like the hosted fork, works too) |
| `KEEPER_KEYPAIR` | the vault program's keeper key (default `~/.config/solana/id.json`); any other key only settles and pays the queue |
| `KEEPER_SEND` | `true` to send; anything else simulates |
| `KEEPER_VAULTS` | only these vaults (`ETH,BTC`) |
| `KEEPER_CONFIG`, `KEEPER_STATE`, `KEEPER_LOOKUP_TABLE` | defaults: `config/keeper.json`, `keeper-state.json`, a table made on first need |
| `DERIVE_API`, `PHOENIX_API`, `LOG_FORMAT=json` | endpoints; JSON logs for Cloud Logging |

`config/keeper.json` lists the vaults and any setting that differs from `DEFAULT_STRATEGY` in `bot/src/strategy.ts`.
An unknown or contradictory setting stops the keeper at start. `windDown: true` closes a vault: every call bought back,
the perp sold, the margin returned.

## On GCP

A Compute Engine VM (`e2-small`), the keeper under systemd, logs in Cloud Logging.

```bash
cp .env.example ~/.config/vanna/gamma-keeper.env      # set KEEPER_RPC_URL; KEEPER_SEND=false to start
# the keeper key at ~/.config/vanna/gamma-keeper.json, or KEEPER_KEYPAIR_FILE=<path>
npm run deploy-gcp                                    # tests, creates the VM on first use, installs, restarts
gcloud compute ssh vanna-gamma-keeper --project vanna-credit-solana-test --zone us-central1-a -- sudo journalctl -u vanna-gamma-keeper -f
```

Read a day of plans, then set `KEEPER_SEND=true` and run `deploy-gcp` again. Re-run it for every update.

## Tests

```bash
npm run typecheck && npm test        # unit tests, and the keeper on the real programs in LiteSVM
npm run sync-core -- ..              # after a core program change: the IDLs, bounds and the tests' chain
npm run backtest -- --asset ETH      # the strategy on past markets
```

`live-test/` runs the ETH vault on Vanna's hosted fork against Derive's testnet ([`live-test/README.md`](live-test/README.md)).

## Layout

| Path | |
|---|---|
| `bot/src/strategy.ts` | the four phases and every setting |
| `bot/src/edge.ts`, `vol.ts`, `greeks.ts` | whether a trade pays, the forecast and regime, Black-76 |
| `bot/src/keeper.ts`, `main.ts` | a tick (read, plan, simulate, send) and the command line |
| `bot/src/derive.ts`, `market.ts`, `scan.ts` | Derive's public API and the scan |
| `bot/src/state.ts`, `venue.ts`, `phoenix.ts`, `actions.ts` | chain reads, the market's arithmetic, instructions |
| `bot/deploy/gcp/` | the VM's deploy script and systemd unit |
| `config/`, `idl/` | the vaults' settings; the programs' IDLs and bounds |
