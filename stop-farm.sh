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
if [ $# -eq 0 ]; then pkill -f "target/release/orch502" ; pkill -f "target/release/bot502"; else for a in "$@"; do pkill -f "orch502 $a\$"; done; fi
echo done
