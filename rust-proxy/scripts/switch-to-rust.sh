#!/usr/bin/env bash
# Points omniroute.service (port 20128) at the Rust binary.
# Undo with scripts/rollback-to-node.sh.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(dirname "$HERE")"
DATA="$HOME/.omniroute"
UNITS="$HOME/.config/systemd/user"
BACKUP="$DATA/backups/cutover-$(date +%Y%m%d-%H%M%S)"
BIN_SRC="${OMNIROUTE_RUST_BIN:-$ROOT/target/release/omniroute-rust}"
BIN_DST="$DATA/bin/omniroute-rust"
PORT=20128

if [[ ! -x "$BIN_SRC" ]]; then
  echo "release binary missing: $BIN_SRC (run cargo build --release --locked --offline)" >&2
  exit 1
fi

mkdir -p "$BACKUP" "$DATA/bin"
chmod 700 "$BACKUP"
sqlite3 "$DATA/storage.sqlite" ".backup '$BACKUP/storage.sqlite'"
chmod 600 "$BACKUP/storage.sqlite"
cp -a "$UNITS/omniroute.service" "$BACKUP/omniroute.service"
for unit in kiro-quota-guard.timer kiro-quota-guard.service; do
  [[ -f "$UNITS/$unit" ]] && cp -a "$UNITS/$unit" "$BACKUP/$unit"
done
ln -sfn "$BACKUP" "$DATA/backups/cutover-latest"
echo "backup: $BACKUP"

install -m 755 "$BIN_SRC" "$BIN_DST.new"
mv -f "$BIN_DST.new" "$BIN_DST"

systemctl --user disable --now kiro-quota-guard.timer 2>/dev/null || true
install -m 644 "$ROOT/deploy/omniroute-rust.service" "$UNITS/omniroute.service"
systemctl --user daemon-reload
systemctl --user restart omniroute.service

for _ in $(seq 1 30); do
  if curl -fsS "http://127.0.0.1:$PORT/api/health" >/dev/null 2>&1; then
    echo "omniroute.service now runs Rust on :$PORT"
    exit 0
  fi
  sleep 1
done

echo "Rust proxy did not become healthy, rolling back" >&2
"$HERE/rollback-to-node.sh"
exit 1
