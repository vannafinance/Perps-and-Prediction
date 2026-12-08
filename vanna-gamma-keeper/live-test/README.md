# Live test: the gamma vaults on Vanna's hosted fork

The whole flow with real contract calls: a user deposits USDC and gets shares; the keeper writes calls on Vanna's
options venue (the USDC collateral in the venue's escrow) and hedges their delta on Phoenix; the venue's live
operator fills each order by hedging it on Derive's testnet; later the user queues a withdrawal, the keeper winds
the vault down (buys the calls back, sells the perp, returns the margin) and pays it. What the user made is the USDC
back less the USDC in.

The fork is `https://rpc-devnet.solana.vanna.finance`. Its node serves no `getProgramAccounts`; the keeper reads it
another way (the README's "Commands").

## What it needs on the fork

| Step | How | Status (2026-12-07) |
|---|---|---|
| The vault program with the gamma instructions | its upgrade authority's `solana program deploy` (or `hosted.ts install --apply`, a cheatcode) | upgraded by `solana program deploy` |
| The SOL, ETH and BTC gamma vaults | the core repo's `npm run gamma-vaults -- apply` with `live-test/gamma-vaults.json` | all three; `live-test/fork-addresses.json` (from `live-test/addresses.ts`) lists them |
| Phoenix onboarding of the vault's trader | `hosted.ts onboard --apply`: needs Phoenix's risk authority, so a cheatcode on a fork | blocked: the fork refuses cheatcodes ("Fork cheatcodes are restricted") and its risk authority is Phoenix's own key |
| A test user's SOL and USDC, one per vault | `hosted.ts user`: transfers from the admin | ETH `2Bn6Us4Tvj3NAFFRhZM1BtM4moUUMLTN3xfgFyGkx1bC`, BTC `PmU781nLvWFtUgSG8mKJtb5dQMmcV8xAzbaKTVKqahX`, SOL `FBpXxtpWPYGLNAKGhHGoB5KGELrvxAxgU5GBbg1BKT3N` |
| The shares as Vanna collateral | the gamma pricing in Vanna's oracle and the gamma rules in its validator | not on the fork (below) |

Without the onboarding the vault cannot hold a perp, so the keeper's test configs set `hedgeRatio` 0: the calls are
written and bought back unhedged, and the test covers everything but the perp (which the keeper's LiteSVM tests cover
on Phoenix's own programs). With cheatcodes back, `onboard --apply` and `hedgeRatio` 1 run the hedge too.

`live-test/gamma-vaults.json` is the production config of the three vaults with two changes: `optionBandBps` 2000,
the program's maximum (the buy-back band; `docs/strategy.md`, section 9), and their shares not registered as Vanna
collateral. The ETH vault was created with a band of 1500 and raised to 2000 for its close (below): Derive testnet's
out-of-the-money calls are quoted 15% to 50% over their mark.

**The fork's Vanna core is another codebase.** Its credit layer, oracle and validator are built from the
`vanna-credit-layer` repo (branch `feature/options-standalone`, by CI), not from the core repo's `programs/`: other
instructions (`account_manager`, `UserRepayFromMargin`, `OpenMarketBook`, `ReviewCall`) and other account layouts.
Neither knows the gamma vaults, and the core repo's builds must not be deployed over them: that would break every margin
on the fork. The shares become collateral there only once that codebase has the gamma pricing and rules
(`programs/vanna_oracle/src/gamma.rs`, `programs/vanna_validator/src/gamma.rs`) and is deployed from it. The fork's
three binaries as they were on 2026-12-07 are in `live-test/backups/fork-programs/`.

Derive's testnet quotes no SOL options (its book is empty at every strike), so the SOL vault takes deposits and pays
withdrawals but writes nothing.

## The run

From this repo, with the vault program's admin and keeper key (`B7rD…`), for the vault `GAMMA_SYMBOL` names (SOL, ETH or
BTC; default ETH; each has its own test user, ledger and NAV log):

```bash
export KEEPER_RPC_URL=https://rpc-devnet.solana.vanna.finance
export KEEPER_KEYPAIR=~/.config/solana/hosted-admin.json

npx tsx live-test/hosted.ts check                  # the fork, the programs, what install would change
npx tsx live-test/hosted.ts install --apply        # saves every account it changes to live-test/backups first
(cd .. && RPC_URL=$KEEPER_RPC_URL npm --prefix scripts run gamma-vaults -- apply --network fork \
   --gamma-config ../vanna-gamma-keeper/live-test/gamma-vaults.json --keypair $KEEPER_KEYPAIR --keep-going)
npx tsx live-test/hosted.ts onboard --apply        # only where the fork takes cheatcodes
npx tsx live-test/hosted.ts user 10000             # the test user, with 10,000 USDC from the admin
npx tsx live-test/hosted.ts deposit 10000          # USDC in, shares out
npx tsx live-test/hosted.ts watch 60 &             # the vault and the user every minute, to live-test/nav.jsonl

# the keeper, its gates off so it writes whatever the market (keeper.json: ignoreGates)
KEEPER_CONFIG=live-test/keeper.json KEEPER_STATE=live-test/keeper-state.json KEEPER_SEND=true npm run keeper -- run
# ... the write, the operator's fill on Derive's testnet, the hedge; let it run

npx tsx live-test/hosted.ts request all            # the user queues every share
KEEPER_CONFIG=live-test/keeper-close.json KEEPER_STATE=live-test/keeper-state.json KEEPER_SEND=true npm run keeper -- run
# ... buy-back, the operator's fill, the perp sold, the margin back, the queue paid
npx tsx live-test/hosted.ts report                 # userPnl: what the user made
```

The `gamma-vaults` deploy's second phase (pricing the shares in Vanna's oracle, registering them) fails on the fork's
oracle, which has no gamma pricing; `--keep-going` lets the vaults themselves be created.

`npx tsx live-test/addresses.ts` reads every address a frontend needs (programs, the vault program's config, each vault
and the accounts it names) and writes `live-test/fork-addresses.json`.

`live-test/keys/`, `backups/`, the ledgers, the NAV logs and `keeper-state.json` stay out of git.

## For a frontend

`live-test/fork-addresses.json` has every account. A user's four calls on the vault program
(`idl/vanna_hedging_vault.json`), as `hosted.ts` sends them (`deposit`, `withdraw`, `request`):

| Call | Arguments | Accounts |
|---|---|---|
| `gamma_deposit` | `gti`, `atb`, USDC amount (6 decimals), least shares out | user, `GammaCore`, the user's share and USDC token accounts, token, associated token and system programs |
| `gamma_withdraw` | `gti`, `atb`, shares (6 decimals), least USDC out | user, `GammaCore`, share and USDC token accounts, token and system programs |
| `request_gamma_withdrawal` | shares | user, the vault, the user's share account, the queue's share account (the vault authority's), the request PDA `["withdrawal", vault, user]`, token and system programs |
| `cancel_gamma_withdrawal` | none | user, the vault, its authority, the user's and the queue's share accounts, the request, token program; the shares come back |

`GammaCore` is the vault program's config, the vault and the accounts it names (authority, share mint, USDC account,
Phoenix account and trader, options position, order book, spline collection), the shared accounts in
`gammaCoreShared` and the vault's `priceUpdate`. After them, in `remaining_accounts`: Phoenix's trader index
(`phoenixTraderIndex`, writable, `globalTraderIndex` then `activeTraderBuffer`; `gti` and `atb` are their counts), then
the series of every leg the vault holds (read-only; from its options position). `bot/src/actions.ts` (`core`,
`remaining`) builds both.

A deposit and an instant withdrawal move at the vault's value of the moment; an instant withdrawal takes only idle USDC
above what queued requests and `minIdleBps` keep back. A queued request is paid by the keeper
(`claim_gamma_withdrawal`, which anyone may send), in part as idle allows. The keeper must run for anything but
deposits and instant withdrawals: `KEEPER_CONFIG=live-test/keeper.json ... npm run keeper -- run` (above).

## The run of 2026-12-07

ETH gamma vault `3ebQy2CuEFVT1X75zGHhkBLKXyjaxyVzTKm6UiYUmcTg`, test user `2Bn6Us4Tvj3NAFFRhZM1BtM4moUUMLTN3xfgFyGkx1bC`,
perp hedge off. Chain times (the fork runs about 3 minutes behind the wall clock).

| Chain time | What | Signature |
|---|---|---|
| 19:50:58 | the user deposits 10,000 USDC and gets 10,000 shares | `4LiEdcZQmK86jt4fM43Gat2u72WeuSUB5WsqQQ96YRadE2QjGABf6FNdADt9MMPRSCzs5LVdgGyeqfy4hmFzS8Sb` |
| 19:52:56 | the keeper writes 3.43 × $1,575 ETH calls of 2026-12-11 08:00Z: $2,023.12 of collateral into the venue's escrow, at least $26.67 of premium | `5LiVzubxvzXoYUrzrSEQWhhna7NHx23rE1qBzUortBAe65B1PD1tproUqcnMzvT3skZSsAF7jmk3tm8CbVSnH85t` |
| 19:53:16 | the operator fills it on Derive's testnet: $26.81 of premium ($7.82 a call) | `3ouc7G3oFhRUQz8pReWevWQx8xePAuKjFP9fn2Sz9rxqyEkB2Yxfegj4Xb6hrDGo8PoXq6Ljm8GrXEho8z1PwoJh` |
| 19:58:49 | the user queues all 10,000 shares | `4mDWqucuCWzK4VK3z7weEJjWiJafzwcoZkbFnPA7Q1HPFHVESwrbvjneTPenFJxchmPnNSWbNiuu21uQHGmncfEw` |
| 19:59:23 | the keeper pays what idle allows: $8,003.69 for 8,013.34 shares; 1,986.66 stay queued | `2kKxTFM9xxrQMXdNMHxGTXMNJhGBE5Z8LtcQDn1qqWtwK7YyqrNpEAovwwr5kxitRvmgCWvFLDvg94ZPrgLaajN2` |
| 20:01:48 | the admin raises the band from 15% to 20% | `2Lsj5YuJx1dCVsvWeNCoiMwuYGBPRpomXdxEBE9qGRBVfXX4BGzWwvVZ16S5gRZfCyukfxPqNCZwVAr1yeYWifNF` |
| 20:04:29 | wind-down: buy back 3.43 calls for at most $45.55 | `4PuJHaWTAndPX7XHXSZWbmw18ejb7VLyUQqWD5LL9KKrfHJJfrhvecChRR7ru6eryyNkpZk6tbxp25N4QGtjcUmH` |
| 20:04:53 | the operator cancels it: Derive's ask had moved over the limit | `uJfatxdjFQbWtfXeBY5pScG7D29a5F4k6MLj3sJjKRZh82LYx3usBn2Xipk4uyWona4twT2p5a7zXtkpCcdwpxe` |
| 20:05:29 | the keeper sends it again, for at most $45.96 | `31vTDhoSzXf4BY2nXeyrLYLydsNQUREUJnQtckJh8mbP7Z7zzfcWD8UxTeLSroiWdjLD5o3xV8zqacUaeRXnSGJM` |
| 20:05:53 | the operator fills it on Derive's testnet: $44.53 ($12.98 a call) | `2JNDNjswZJ7woymNHb2EJZFbLJD3TRkGuEZcRR9rWeDAZtX4REcn2vQm7hqcdWqL1nVK79WGJcpE4KQUp6mauR1` |
| 20:06:25 | the keeper pays the rest of the queue: $1,978.59; the request closes, the vault's supply is 0 | `2LDLsC2RDxxbvhwhPvSeikRe1oAunB5wuvcFaB6RtP6KEAi7T7bZD83WwL4exaWdHYHxVquPjd6NJvqSjQwYeCrn` |

**What the user made: −$17.72 (−0.18%)**, 9,982.28 USDC back for 10,000 in, over about 15 minutes. That is the
premium, $26.81, less the buy-back, $44.53: the calls were sold at Derive's bid and bought back at its ask (with
Derive's fee both ways) a quarter of an hour later, ETH about $3 higher, with 13 minutes of theta ($0.13). A
round trip through Derive testnet's spread, not a measure of the strategy, which earns its theta over days.

Held to expiry instead, the vault would have kept the $26.81 if ETH closed under $1,575 on 2026-12-11 08:00Z (break-even
$1,582.82, $3.43 lost for each dollar above). With ETH's realized volatility at 115% to 140% against an implied 80% to
90% that week, the keeper's gates (`ignoreGates` off) would not have written at all.

What the run showed:

- The keeper reads the fork without `getProgramAccounts`: the series from Derive's listings, the queued withdrawal
  from the vault's history.
- A queued withdrawal is paid in part from idle at once, the rest when the calls are closed.
- A buy-back fits the vault's band only near the money. Derive testnet quotes its out-of-the-money calls 15% to 50%
  over their mark; this one, 15.5% over with the fee on top, missed a 15% band and fit 20% only once ETH rose. Where
  the buy-back does not fit, the calls settle at expiry and the queue waits for them (up to `maxExpirySecs`, 8 days).
- The operator cancels a buy-back it cannot fill, and the keeper sends it again at the new price.
