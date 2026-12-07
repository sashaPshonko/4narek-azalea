#!/usr/bin/env bash
# Java farm-worker + orch: ./scripts/start-headless.sh 502 [503 ...]
set -euo pipefail
cd "$(dirname "$0")/.." || exit 1
ANS=("$@")
if [ ${#ANS[@]} -eq 0 ]; then
  echo "usage: $0 502 [503 ...]" >&2
  exit 1
fi
export FARM_HEADLESS_ROOT="${FARM_HEADLESS_ROOT:-/root/4narek-headless}"
if [[ ! -f "$FARM_HEADLESS_ROOT/farm-worker/build/libs/farm-worker-0.1.0.jar" ]]; then
  echo "нет mod jar в $FARM_HEADLESS_ROOT — собери farm-worker" >&2
  exit 1
fi
if [[ -f target/release/bot502 ]] && [[ ! -f target/release/bot502.rust.bak ]]; then
  if file target/release/bot502 | grep -q ELF; then
    mv target/release/bot502 target/release/bot502.rust.bak
  fi
fi
cp -f scripts/bot502-headless.sh target/release/bot502
chmod +x target/release/bot502 scripts/bot502-headless.sh
mkdir -p logs
for a in "${ANS[@]}"; do
  pkill -f "target/release/orch502 $a" 2>/dev/null || true
  pkill -f "./target/release/orch502 $a" 2>/dev/null || true
done
sleep 2
EXTRA=(env SELL_INTERVAL_SEC=40)
for a in "${ANS[@]}"; do
  nohup "${EXTRA[@]}" ./target/release/orch502 "$a" >> "logs/$a.log" 2>&1 &
  echo "$a headless orch pid $! → logs/$a.log"
done