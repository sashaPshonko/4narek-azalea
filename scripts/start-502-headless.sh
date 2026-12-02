#!/usr/bin/env bash
# Только анархия 502, воркер Java (scripts/bot502-headless.sh как bot502).
set -euo pipefail
cd "$(dirname "$0")/.." || exit 1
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
./scripts/stop-all-farm.sh
EXTRA=(
  env SELL_PRE_DELAY_MS=50000-60000 SELL_INTERVAL_SEC=40 SELL_MIN_GAP_SEC=10-15 FORCE_AFK=1
  AH_BUY_ROWS=1 AH_BUY_TEMPO=3500,5000,4200,6000,5000,7000,6000,8000,7000,9000
  DELAY_AH_BROWSE=5000-9000
)
nohup "${EXTRA[@]}" ./target/release/orch502 502 >> logs/502.log 2>&1 &
echo "502 headless orch pid $! → logs/502.log"