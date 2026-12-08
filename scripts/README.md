# Scripts: deploy, keeper and fork tools

Run from `scripts/` after `npm ci`, with the programs built (see the root [README](../README.md#build-and-test)).
Each deploy command has `plan` (what it would send, nothing sent), `apply` and `status`. On mainnet add `--yes`.

## Prediction Earn Vault

Deploy it after Vanna and its USDC pool. `apply` deploys the program when it is missing, initializes its config
(signed by the upgrade authority), allows the markets in `config/prediction-vault.json` and creates one pool per
market over Vanna's USDC reserve:

```bash
npm run deploy -- apply --network fork                # Vanna first
npm run prediction-vault -- plan --network fork
npm run prediction-vault -- apply --network fork
npm run prediction-vault -- status --network fork
# mainnet: add --yes; the first deploy needs the keypair of 4kFzca1u9TUAVK7BjJZ5vVtfJ2QRATs38vN8Bq6qZwG3 (--program-keypair)
```

## Basis vaults

Deploy them after Vanna. `apply` deploys `vanna_hedging_vault` when it is missing, initializes it (signed by the
upgrade authority), creates the three vaults of `config/basis-vaults.json` (each vault's Phoenix market, order book,
tick and lot size are read from Phoenix's accounts on chain), prices PHUSD and each vault's shares in the oracle,
registers the shares as collateral and the vault program as an integration. Set `keeper` in the config first. Phoenix
must then onboard each vault's trader (its onboarding is permissioned); `status` lists them:

```bash
npm run basis-vaults -- plan --network fork
npm run basis-vaults -- apply --network fork
npm run basis-vaults -- status --network fork
# mainnet: add --yes; the first deploy needs the keypair of GtuQoYxzytGKtLqQGkYrVbsaPHTZN5jboP25DrSmKvGr (--program-keypair)
```

## Gamma vaults

Deploy them after the basis vaults, with Vanna's options market live. `apply` creates the three vaults of
`config/gamma-vaults.json`, prices their shares in the oracle and registers them as collateral. Phoenix must then
onboard each vault's trader; `status` lists them:

```bash
npm run gamma-vaults -- plan --network fork
npm run gamma-vaults -- apply --network fork
npm run gamma-vaults -- status --network fork
# mainnet: add --yes; --admin <multisig> --export file.json builds the transactions for a multisig instead
```

A simple keeper bot for tests and forks (production runs [`vanna-gamma-keeper`](../vanna-gamma-keeper)), with the
vault program's keeper key:

```bash
npm run gamma-keeper -- plan --network fork     # what it would do now: plans and simulates, sends nothing
npm run gamma-keeper -- once --network fork     # one tick
npm run gamma-keeper -- run --network fork      # a tick every tickSecs, until Ctrl-C
# mainnet: add --yes; --keypair <keeper key>, --vault ETH for one vault, --lookup-table <address> to reuse its table
# DERIVE_API and PHOENIX_API override the endpoints in config/gamma-keeper.json
```

## End to end on a mainnet fork

With [surfpool](https://github.com/txtx/surfpool) 1.9 or later. Start it with the admin, keeper and operator keys
funded, then deploy in this order:

```bash
surfpool start --network mainnet --no-tui --airdrop-keypair-path admin.json --airdrop <keeper> --airdrop <operator>
export ANCHOR_WALLET=admin.json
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

## Live checks against mainnet

Read-only; set `RPC_URL` for your own RPC:

```bash
cargo test --manifest-path ../tests/Cargo.toml --test test_oracle_live -- --ignored --test-threads=1 --nocapture
npm run check-config
```
