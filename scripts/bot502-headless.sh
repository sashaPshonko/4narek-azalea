#!/usr/bin/env bash
# Орк запускает это как bot502: stdin BootBoot + OrchCmd → Java farm-worker.
set -euo pipefail
# Орк зовёт target/release/bot502 — корень репо ищем по Cargo.toml/bots, не по dirname.
find_farm_root() {
  local d
  d="$(cd "$(dirname "$0")" && pwd)"
  while [[ -n "$d" && "$d" != "/" ]]; do
    if [[ -f "$d/Cargo.toml" && -d "$d/bots" ]]; then
      echo "$d"
      return 0
    fi
    d="$(dirname "$d")"
  done
  return 1
}
ROOT_AZ="$(find_farm_root)" || { echo "не нашёл корень 4narek-azalea" >&2; exit 1; }
HEADLESS="$ROOT_AZ/../4narek-headless"
if [[ ! -x "$HEADLESS/scripts/bot-headless.sh" ]]; then
  HEADLESS="/root/4narek-headless"
fi
if [[ ! -x "$HEADLESS/scripts/bot-headless.sh" ]]; then
  echo "нет 4narek-headless рядом с фермой или в /root/4narek-headless" >&2
  exit 1
fi
# Шаблон direct-запуска есть — обёртка headlessmc не нужна (~115 МБ RSS на бота).
if [[ -z "${FARM_LAUNCH:-}" && -f "$HOME/.cache/farm-direct/launch.json" ]]; then
  export FARM_LAUNCH=direct
fi
exec "$HEADLESS/scripts/bot-headless.sh"