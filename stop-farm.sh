#!/usr/bin/env bash
# Остановка оркестраторов (боты-воркеры завершатся вместе с ними). ./stop-farm.sh [502 ...]
cd "$(dirname "$0")" || exit 1
# Нельзя останавливать оркестраторы, пока идёт проверка читов (выход бота из игры во время проверки = бан 4.3).
# Спрашиваем desk-агента; FORCE=1 — остановить всё равно.
if [ -z "$FORCE" ] && [ -f desk.json ]; then
  DESK_URL=$(python3 -c "import json;print(json.load(open('desk.json')).get('url',''))" 2>/dev/null)
  DESK_TOKEN=$(python3 -c "import json;print(json.load(open('desk.json')).get('token',''))" 2>/dev/null)
  if [ -n "$DESK_URL" ]; then
    ST=$(curl -s -m 5 -H "authorization: Bearer $DESK_TOKEN" "$DESK_URL/status")
    if echo "$ST" | grep -q '"state": "\(reserved\|joined\)"'; then
      echo "идёт проверка читов ($(echo "$ST" | grep -o '"username": "[^"]*"')) — не останавливаю. Дождись конца или FORCE=1"
      exit 1
    fi
  fi
fi
kill_tree() {
  local pid=$1
  for c in $(pgrep -P "$pid" 2>/dev/null); do kill_tree "$c"; done
  kill -TERM "$pid" 2>/dev/null
}

PIDS=()
if [ $# -eq 0 ]; then
  for pat in "target/release/orch502" "target/release/bot502"; do
    while IFS= read -r p; do [ -n "$p" ] && PIDS+=("$p"); done < <(pgrep -f "$pat" 2>/dev/null)
  done
else
  for a in "$@"; do
    while IFS= read -r p; do [ -n "$p" ] && PIDS+=("$p"); done < <(pgrep -f "target/release/orch502 $a\$" 2>/dev/null)
  done
fi
# Убиваем дерево целиком: orch → bot502 → supervisor → headlessmc → java,
# иначе воркеры остаются сиротами и держат коннект к серверу.
for p in "${PIDS[@]}"; do kill_tree "$p"; done
echo done
