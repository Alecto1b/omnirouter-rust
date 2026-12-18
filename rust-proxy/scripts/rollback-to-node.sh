#!/usr/bin/env bash
# Restores the Node.js omniroute.service and kiro-quota-guard.timer saved by
# switch-to-rust.sh. Pass a backup directory to pick a specific cutover.
set -euo pipefail

DATA="$HOME/.omniroute"
UNITS="$HOME/.config/systemd/user"
BACKUP="${1:-$DATA/backups/cutover-latest}"
PORT=20128

if [[ ! -f "$BACKUP/omniroute.service" ]]; then
  echo "no saved Node unit in $BACKUP" >&2
  exit 1
fi

install -m 644 "$BACKUP/omniroute.service" "$UNITS/omniroute.service"
for unit in kiro-quota-guard.timer kiro-quota-guard.service; do
  [[ -f "$BACKUP/$unit" ]] && install -m 644 "$BACKUP/$unit" "$UNITS/$unit"
done
systemctl --user daemon-reload
systemctl --user restart omniroute.service
[[ -f "$UNITS/kiro-quota-guard.timer" ]] && systemctl --user enable --now kiro-quota-guard.timer

for _ in $(seq 1 120); do
  if curl -fsS "http://127.0.0.1:$PORT/api/health" >/dev/null 2>&1; then
    echo "omniroute.service runs Node.js on :$PORT again"
    exit 0
  fi
  sleep 1
done
echo "Node.js did not answer /api/health on :$PORT yet, check: journalctl --user -u omniroute.service" >&2
exit 1
