#!/usr/bin/env bash
# Орк запускает это как bot502: stdin BootBoot + OrchCmd → Java farm-worker.
set -euo pipefail
ROOT_AZ="$(cd "$(dirname "$0")/.." && pwd)"
HEADLESS="${FARM_HEADLESS_ROOT:-/root/4narek-headless}"
if [[ ! -x "$HEADLESS/scripts/bot-headless.sh" ]]; then
  echo "нет $HEADLESS/scripts/bot-headless.sh — клонируй 4narek-headless на VPS" >&2
  exit 1
fi
export FARM_ROOT="${FARM_ROOT:-$ROOT_AZ}"
export FARM_MOD_JAR="${FARM_MOD_JAR:-$HEADLESS/farm-worker/build/libs/farm-worker-0.1.0.jar}"
exec "$HEADLESS/scripts/bot-headless.sh"