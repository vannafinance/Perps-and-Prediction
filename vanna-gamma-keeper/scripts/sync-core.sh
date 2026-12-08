#!/usr/bin/env bash
# Copies what the keeper takes from a Vanna core build into this repo:
#   idl/vanna_hedging_vault.json, idl/vanna_options.json   the programs' IDLs (target/idl, after `anchor build`)
#   idl/bounds.json                                       the vault program's bounds its IDL leaves out (state.rs)
#   bot/test/fixtures/gamma-keeper-chain.json.gz          the end-to-end tests' chain (written by
#                                                         `cargo test --test gamma chain` in tests/basis_vault)
#
#   npm run sync-core -- ../Perps-and-Prediction
#
# Run it whenever the core programs change, then `npm test`: the tests check these against each other.
set -euo pipefail

CORE="${1:?usage: scripts/sync-core.sh <path to the Vanna core repo>}"
HERE="$(cd "$(dirname "$0")/.." && pwd)"
CORE="$(cd "$CORE" && pwd)"

for idl in vanna_hedging_vault vanna_options; do
  src="$CORE/target/idl/$idl.json"
  [[ -f "$src" ]] || { echo "missing $src: run anchor build in the core repo" >&2; exit 1; }
  cp "$src" "$HERE/idl/$idl.json"
  echo "idl/$idl.json"
done

STATE="$CORE/programs/vanna_hedging_vault/src/state.rs"
[[ -f "$STATE" ]] || { echo "missing $STATE" >&2; exit 1; }
constant() {
  local value
  value="$(sed -nE "s/^pub const $1: [a-z0-9]+ = ([0-9_]+);.*/\1/p" "$STATE" | tr -d _)"
  [[ -n "$value" ]] || { echo "no $1 in $STATE" >&2; exit 1; }
  echo "$value"
}
cat > "$HERE/idl/bounds.json" <<JSON
{
  "MAX_GAMMA_SERIES": $(constant MAX_GAMMA_SERIES),
  "REBALANCE_WINDOW_SECONDS": $(constant REBALANCE_WINDOW_SECONDS)
}
JSON
echo "idl/bounds.json"

CHAIN="$CORE/target/basis-vault/gamma-keeper-chain.json.gz"
if [[ -f "$CHAIN" ]]; then
  cp "$CHAIN" "$HERE/bot/test/fixtures/gamma-keeper-chain.json.gz"
  echo "bot/test/fixtures/gamma-keeper-chain.json.gz"
else
  echo "no $CHAIN: the end-to-end tests keep the chain they have (cd tests/basis_vault && cargo test --test gamma chain writes it)" >&2
fi
