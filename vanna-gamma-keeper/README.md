# Vanna gamma keeper

The keeper bot of Vanna's gamma vaults (`vanna_hedging_vault` in the Vanna core repo). Each vault sells weekly
out-of-the-money calls on Vanna's options venue and holds a long Phoenix perp at their delta: a short gamma
position that earns the premium the options market pays over the volatility that actually happens.

The keeper runs the strategy every minute. It reads the chain (the vault, the venue, Phoenix), Derive's option chain
(bid, ask, greeks, implied volatility, fees) and Derive's index candles (realized volatility). It writes when, and
only when, a call pays a clear premium over its own volatility forecast after every cost. It hedges the delta,
defends the calls, and buys them back when they turn dangerous or the trade turns. Everything it sends is checked
again on chain against the caps the vault's admin set: the keeper's key can do nothing past them.

`docs/strategy.md` explains the strategy, the options theory behind it (short and long gamma, the greeks, the
variance risk premium) and every setting.

## How it decides

Each tick, for each vault, four phases, each on a fresh read of the chain:

1. **Housekeeping**: settle expired legs, cancel orders the operator left resting, pay queued withdrawals.
2. **Defend**: buy calls back at 0.9 delta (the hedge carries the delta until then); when buying back costs less than they are expected to cost (realized
   volatility above implied); when the book is over its gamma budget; or when they are nearly worthless. Top up
   collateral before the venue's maintenance line.
3. **Perp**: hold the long at the calls' delta, with margin moved into Phoenix first.
4. **Write**: in a calm market (no volatility spike, no jump, no inverted term structure), among the calls 0.10 to
   0.40 delta whose bid IV is at least 5 points over the forecast and whose edge clears every cost, write the one with
   the best return on capital per day, sized by its edge and by the book's gamma budget.

```
edge per call = (Derive's bid − Derive's fee − venue spread) − Black-76 at the forecast − hedging cost
ROC per day   = edge / (collateral + hedge margin) / days to expiry
```

## Commands

```bash
npm install
npm run scan -- ETH          # Derive only: every call the strategy weighs now, its edge, and why it would or would not write
npm run keeper -- status     # each vault: capital, legs, book greeks, forecast, regime, what it would write
npm run keeper -- plan       # one tick, simulated, nothing sent
npm run keeper -- once       # one tick, sent if KEEPER_SEND=true
npm run keeper -- run        # a tick every tickSecs until SIGINT/SIGTERM
```

`status`, `plan`, `once` and `run` need `KEEPER_RPC_URL`. A node that serves no `getProgramAccounts` (Vanna's hosted
fork) is read another way: the venue's series at the addresses it lists Derive's calls at (with the vault's own legs
and orders), the withdrawal requests from the vault's own transaction history. `once` and `run` sign with `KEEPER_KEYPAIR`, which must be
the vault program's keeper (the admin's `set_keeper`); any other key only settles and pays the queue, which anyone
may. Nothing is sent unless `KEEPER_SEND=true`.

| Environment | |
|---|---|
| `KEEPER_RPC_URL` | Solana RPC |
| `KEEPER_KEYPAIR` | the keeper key file (default `~/.config/solana/id.json`) |
| `KEEPER_SEND` | `true` to send; anything else simulates only |
| `KEEPER_CONFIG` | the strategy file (default `config/keeper.json`) |
| `KEEPER_VAULTS` | only these vaults (`ETH,BTC`) |
| `KEEPER_LOOKUP_TABLE` | the keeper's address lookup table (default: the one in its state file, made on first need) |
| `KEEPER_STATE` | the state file (default `keeper-state.json`) |
| `DERIVE_API`, `PHOENIX_API` | endpoints, if not the config's |
| `LOG_FORMAT=json` | one JSON object per line, for Cloud Logging |

## Config

`config/keeper.json` lists the vaults (asset mint, Derive currency) and each one's strategy settings over the
defaults in `bot/src/strategy.ts`. The vault's caps (strike band, expiry, `max_calls`, collateral, premium floor,
buy-back band, margin floor) are on chain; the keeper reads them there. The config is checked at start: an unknown
setting or one that contradicts another stops the keeper.

Two switches in a vault's `strategy`: `windDown` buys every call back and writes none, then sells the perp and
returns its margin (the operator's way to close a vault); `ignoreGates` writes whatever the market, for an end-to-end
test only (`docs/strategy.md`, sections 7 and 9).

## Running it on GCP

As the options bot: a small Compute Engine VM, the keeper under systemd (`Restart=always`), logs in journald and
Cloud Logging.

```bash
cp .env.example ~/.config/vanna/gamma-keeper.env      # set KEEPER_RPC_URL; KEEPER_SEND=false to start
# the vault program's keeper key at ~/.config/vanna/gamma-keeper.json
npm run deploy-gcp
gcloud compute ssh vanna-gamma-keeper --project vanna-credit-solana-test --zone us-central1-a -- sudo journalctl -u vanna-gamma-keeper -f
```

`deploy-gcp` runs the typecheck and tests, creates the VM on first use (`e2-small`, Debian 12), copies the keeper's
sources, config and IDLs, installs Node 24 and the production packages, and puts the env file and key in
`/etc/vanna-gamma-keeper`, readable only by root and the service's user. The copies it uploaded are then shredded.
Re-run it for every update. Start with `KEEPER_SEND=false`, read a day of plans, then set it to `true` and deploy
again.

## Keeping in step with the programs

The keeper reads every address, seed and bound from the programs' IDLs in `idl/`, and the two bounds the IDLs leave
out from `idl/bounds.json`. After any change to the core programs:

```bash
npm run sync-core -- ../Perps-and-Prediction    # the IDLs, the bounds, and the tests' chain
npm test
```

## Tests

```bash
npm run typecheck && npm test
```

- `bot/test/unit.test.ts`: Black-76 against a live Derive ticker's greeks and its own identities, each volatility
  estimator, the forecast and the regime, the edge of a write, Derive's tickers, fees and client, the config, the
  scan.
- `bot/test/keeper.test.ts`: the keeper on the real programs (LiteSVM: Phoenix, Ember and Hawkeye from mainnet,
  Vanna's options venue, the vault program and Vanna's core), with a Derive stand-in serving the market each test
  sets. It covers:
  - a week: settle, pay the queue, write, hedge, buy back in a rally, roll;
  - realized above implied: no write, and a flipped edge bought back;
  - stress and jumps: no writes;
  - collateral defence through expiry and settlement;
  - Derive down, and a stranger's key;
  - the chain refusing past `max_calls` and the series cap;
  - on a node without `getProgramAccounts`: `ignoreGates` writing against the forecast, and `windDown` closing the
    calls, the perp and its margin.

`bot/test/unit.test.ts` also covers `RpcChain`'s reads on such a node.

## Live test

`live-test/` runs the ETH vault against Vanna's hosted fork, whose options operator hedges every fill on Derive's
testnet: `live-test/README.md`.

## Layout

| Path | |
|---|---|
| `bot/src/main.ts` | the command line |
| `bot/src/keeper.ts` | a tick: read, plan, simulate, send |
| `bot/src/strategy.ts` | the four phases, as pure functions of the chain and the market |
| `bot/src/edge.ts` | whether a write or a hold pays; the book's greeks |
| `bot/src/vol.ts` | realized volatility, the forecast, the regime |
| `bot/src/greeks.ts` | Black-76 and its greeks |
| `bot/src/derive.ts`, `market.ts` | Derive's public API and the keeper's cache of it |
| `bot/src/scan.ts` | the market scan |
| `bot/src/state.ts`, `venue.ts`, `phoenix.ts`, `actions.ts`, `io.ts`, `programs.ts` | the chain: reads, the venue's arithmetic, instructions, RPC |
| `bot/deploy/gcp` | the VM's deploy script, setup and systemd unit |
| `config/keeper.json` | the vaults and their settings |
| `idl/` | the programs' IDLs and bounds, from the core build |
| `docs/strategy.md` | the strategy and its settings |
| `live-test/` | the hosted fork's live test: its script, configs and run |
