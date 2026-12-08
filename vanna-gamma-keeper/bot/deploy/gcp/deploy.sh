#!/usr/bin/env bash
# Deploy the gamma vaults' keeper to a Google Compute Engine VM and keep it running 24/7 under systemd, as the options
# bot runs. Run from your laptop; safe to re-run for every code or strategy update.
#
#   One-time:  brew install --cask gcloud-cli && gcloud auth login
#              cp .env.example ~/.config/vanna/gamma-keeper.env      then set KEEPER_RPC_URL (and KEEPER_SEND=true to trade)
#              the vault program's keeper key at ~/.config/vanna/gamma-keeper.json (the vault admin's `set_keeper`)
#   Deploy:    npm run deploy-gcp
#   Logs:      gcloud compute ssh vanna-gamma-keeper --project vanna-credit-solana-test --zone us-central1-a -- sudo journalctl -u vanna-gamma-keeper -f
#
# Env overrides: GCP_PROJECT, GCP_ZONE, VM_NAME, MACHINE_TYPE, KEEPER_ENV_FILE, KEEPER_KEYPAIR_FILE.
set -euo pipefail

PROJECT=${GCP_PROJECT:-vanna-credit-solana-test}
ZONE=${GCP_ZONE:-us-central1-a}
VM=${VM_NAME:-vanna-gamma-keeper}
MACHINE=${MACHINE_TYPE:-e2-small}
ENV_FILE=${KEEPER_ENV_FILE:-$HOME/.config/vanna/gamma-keeper.env}
KEYPAIR=${KEEPER_KEYPAIR_FILE:-$HOME/.config/vanna/gamma-keeper.json}

HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../../.." && pwd)
for f in "$ENV_FILE" "$KEYPAIR" "$ROOT/idl/vanna_hedging_vault.json" "$ROOT/idl/vanna_options.json" "$ROOT/idl/bounds.json"; do
  [[ -f "$f" ]] || { echo "missing $f (see the header of this script)"; exit 1; }
done
grep -q '^KEEPER_RPC_URL=.' "$ENV_FILE" || { echo "KEEPER_RPC_URL is empty in $ENV_FILE"; exit 1; }
grep -q '^KEEPER_SEND=true' "$ENV_FILE" || echo "note: KEEPER_SEND is not true in $ENV_FILE: the keeper will plan and simulate, and send nothing"

# Nothing ships that the tests have not passed on.
(cd "$ROOT" && npm run --silent typecheck && npm test --silent >/dev/null) || { echo "typecheck or tests failed: not deploying"; exit 1; }

GC=(--project "$PROJECT" --zone "$ZONE")
if ! gcloud compute instances describe "$VM" "${GC[@]}" >/dev/null 2>&1; then
  echo "creating VM $VM ($MACHINE) in $ZONE"
  gcloud compute instances create "$VM" "${GC[@]}" \
    --machine-type "$MACHINE" \
    --image-family debian-12 --image-project debian-cloud \
    --boot-disk-size 20GB \
    --scopes logging-write,monitoring-write \
    --labels app=vanna-gamma-keeper
  echo "waiting for SSH"
  until gcloud compute ssh "$VM" "${GC[@]}" --command true >/dev/null 2>&1; do sleep 5; done
fi

STAGE=$(mktemp -d)
trap 'rm -rf "$STAGE"' EXIT
chmod 700 "$STAGE"
# The keeper needs its sources, its strategy config and the programs' IDLs; not its tests or their chain.
COPYFILE_DISABLE=1 tar -czf "$STAGE/app.tgz" -C "$ROOT" \
  --exclude '.DS_Store' --exclude '*.log' \
  package.json package-lock.json tsconfig.json bot/src config idl
cp "$HERE/setup-vm.sh" "$HERE/vanna-gamma-keeper.service" "$STAGE/"
cp "$ENV_FILE" "$STAGE/keeper.env"
cp "$KEYPAIR" "$STAGE/keeper.json"

gcloud compute ssh "$VM" "${GC[@]}" --command 'rm -rf /tmp/vanna-gamma-deploy && mkdir -m 700 /tmp/vanna-gamma-deploy'
gcloud compute scp "${GC[@]}" "$STAGE"/* "$VM:/tmp/vanna-gamma-deploy/"
gcloud compute ssh "$VM" "${GC[@]}" --command 'sudo bash /tmp/vanna-gamma-deploy/setup-vm.sh && rm -rf /tmp/vanna-gamma-deploy'
echo "deployed. logs: gcloud compute ssh $VM --project $PROJECT --zone $ZONE -- sudo journalctl -u vanna-gamma-keeper -f"
