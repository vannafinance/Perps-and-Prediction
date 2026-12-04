#!/usr/bin/env bash
set -euo pipefail
export DEVNET_RPC_URL="${DEVNET_RPC_URL:-http://127.0.0.1:8899}"
cd "$(dirname "$0")"
echo "==> RPC $DEVNET_RPC_URL"
npx tsx src/fork/deploy-programs.ts
RPC_URL="$DEVNET_RPC_URL" npx tsx src/deploy/index.ts apply --network fork --keep-going
RPC_URL="$DEVNET_RPC_URL" npx tsx src/deploy/index.ts status --network fork
