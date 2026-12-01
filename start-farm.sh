#!/usr/bin/env bash
# Запуск оркестраторов в nohup: логи 502.log, 503.log, ... в этой папке. Старты со сдвигом (по умолчанию 90 с).
# Использование: ./start-farm.sh            — все анархии
#                ./start-farm.sh 502 507    — только перечисленные
cd "$(dirname "$0")" || exit 1
ANS=("$@"); [ ${#ANS[@]} -eq 0 ] && ANS=(502 503 504 506 507 508 509 510)
GAP="${GAP:-90}"
for a in "${ANS[@]}"; do
  if pgrep -f "orch502 $a\$" >/dev/null; then echo "$a уже запущен"; continue; fi
  # без прокси не запускаем: бот пошёл бы напрямую с IP сервера (510 ждёт прокси)
  if grep -q '"proxy": ""' "bots/${a}b.json" 2>/dev/null; then echo "$a: у бота нет прокси — пропуск"; continue; fi
  # пустая анархия (все ники в питомнике) — оркестратор не нужен
  if python3 -c "import json,sys; sys.exit(0 if json.load(open('bots/${a}b.json')) else 1)" 2>/dev/null; then :; else echo "$a: ботов нет — пропуск"; continue; fi
  EXTRA=()
  # быструю покупку на всех анархиях включали 20.11 ~15:00 МСК и откатили в ~22:00: через 3,5 ч забанили старого
  # korapuxazag (503, 9 сут) — первый «AB» у старого бота с 14.11. Эксперимент на 508 тоже закрыт (ниже).
  # эксперимент на 508 (4 строки + быстрый темп) закрыт 21.11: после бана pexunilav 508 вернули к обычной покупке (2 строки, обычный темп)
  # 502 и 503 с 01.12 одинаково (комбинация обоих экспериментов): пауза перед /ah sell + продажа раз в 40 с + антиафк перед каждой паузой
  # 502: перед /ah sell пауза 10–15 с (эксперимент с 29.11)
  [ "$a" = 502 ] && EXTRA=(env SELL_PRE_DELAY_MS=10000-15000 SELL_INTERVAL_SEC=40 SELL_MIN_GAP_SEC=10-15 FORCE_AFK=1 SELL_NO_RESET_BLOCK=1)
  # 503: продажа раз в 40 с, /ah sell не чаще раза в 10–15 с, принудительный антиафк перед паузой, продажа не ждёт скорого сброса (эксперимент с 30.11)
  [ "$a" = 503 ] && EXTRA=(env SELL_PRE_DELAY_MS=10000-15000 SELL_INTERVAL_SEC=40 SELL_MIN_GAP_SEC=10-15 FORCE_AFK=1 SELL_NO_RESET_BLOCK=1)
  nohup "${EXTRA[@]}" ./target/release/orch502 "$a" >> "$a.log" 2>&1 &
  echo "$a запущен (pid $!), лог $a.log"
  sleep "$GAP"
done
