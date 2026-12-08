#!/usr/bin/env bash
# Runs ON the VM as root (deploy.sh copies this folder to /tmp/vanna-gamma-deploy and calls it).
# Idempotent: installs Node, unpacks the code, installs the secrets and (re)starts the systemd unit.
set -euo pipefail

SRC=$(cd "$(dirname "$0")" && pwd)
APP=/opt/vanna-gamma-keeper
ETC=/etc/vanna-gamma-keeper
NODE_MAJOR=24

if ! command -v node >/dev/null || (( $(node -p 'process.versions.node.split(".")[0]') < NODE_MAJOR )); then
  apt-get update -y
  apt-get install -y ca-certificates curl
  curl -fsSL "https://deb.nodesource.com/setup_${NODE_MAJOR}.x" | bash -
  apt-get install -y nodejs
fi
id vanna >/dev/null 2>&1 || useradd --system --no-create-home --home-dir "$APP" --shell /usr/sbin/nologin vanna

# Code: build the new release beside the live one, then swap.
rm -rf "$APP.new"
mkdir -p "$APP.new"
tar -xzf "$SRC/app.tgz" -C "$APP.new"
(cd "$APP.new" && npm ci --omit=dev --no-audit --no-fund)
chown -R root:root "$APP.new"

# Secrets: the env file for systemd alone, the keeper key readable by the vanna user only.
install -d -m 0750 -o root -g vanna "$ETC"
install -m 0600 -o root -g root "$SRC/keeper.env" "$ETC/keeper.env"
install -m 0440 -o root -g vanna "$SRC/keeper.json" "$ETC/keeper.json"
shred -u "$SRC/keeper.env" "$SRC/keeper.json"

install -m 0644 "$SRC/vanna-gamma-keeper.service" /etc/systemd/system/
systemctl daemon-reload

systemctl stop vanna-gamma-keeper || true
rm -rf "$APP.old"
[[ -d "$APP" ]] && mv "$APP" "$APP.old"
mv "$APP.new" "$APP"

systemctl enable vanna-gamma-keeper
systemctl restart vanna-gamma-keeper

sleep 5
systemctl --no-pager --lines=15 status vanna-gamma-keeper || true
