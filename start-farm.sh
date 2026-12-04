#!/usr/bin/env bash
# Запуск оркестраторов в nohup: логи 502.log, 503.log, ... в этой папке. Старты со сдвигом (по умолчанию 90 с).
# Использование: ./start-farm.sh            — все анархии
#                ./start-farm.sh 502 507    — только перечисленные
cd "$(dirname "$0")" || exit 1
cwd_of() {
  if [ -d /proc ]; then readlink "/proc/$1/cwd"; else lsof -a -p "$1" -d cwd -Fn 2>/dev/null | sed -n 's/^n//p'; fi
}
ANS=("$@"); [ ${#ANS[@]} -eq 0 ] && ANS=(502 503 504 506 507 508 509 510)
GAP="${GAP:-90}"
for a in "${ANS[@]}"; do
  # в этой папке (а не Spooky из spooky/ с той же командой)
  RUN=0; for p in $(pgrep -f "orch502 $a\$"); do [ "$(cwd_of "$p")" = "$PWD" ] && RUN=1; done
  if [ $RUN = 1 ]; then echo "$a уже запущен"; continue; fi
  # без прокси не запускаем: бот пошёл бы напрямую с IP сервера (510 ждёт прокси)
  if grep -q '"proxy": ""' "bots/${a}b.json" 2>/dev/null; then echo "$a: у бота нет прокси — пропуск"; continue; fi
  # пустая анархия (все ники в питомнике) — оркестратор не нужен
  if python3 -c "import json,sys; sys.exit(0 if json.load(open('bots/${a}b.json')) else 1)" 2>/dev/null; then :; else echo "$a: ботов нет — пропуск"; continue; fi
  EXTRA=()
  # быструю покупку на всех анархиях включали 20.11 ~15:00 МСК и откатили в ~22:00: через 3,5 ч забанили старого
  # korapuxazag (503, 9 сут) — первый «AB» у старого бота с 14.11. Эксперимент на 508 тоже закрыт (ниже).
  # эксперимент на 508 (4 строки + быстрый темп) закрыт 21.11: после бана pexunilav 508 вернули к обычной покупке (2 строки, обычный темп)
  # 502 и 503 с 01.12 одинаково (комбинация обоих экспериментов): пауза 50–60 с перед /ah sell с жестами антиафк каждые 6–13 с + продажа раз в 40 с; блок продажи перед скорым перевыставлением ВКЛЮЧЁН (SELL_NO_RESET_BLOCK убран)
  # 502: перед /ah sell пауза 10–15 с (эксперимент с 29.11); с 04.12 покупка 2–3 с, обновление АХ 2–4,5 с
  [ "$a" = 502 ] && EXTRA=(env SELL_PRE_DELAY_MS=10000-15000 SELL_INTERVAL_SEC=40 SELL_MIN_GAP_SEC=10-15 FORCE_AFK=1 AH_BUY_ROWS=1 AH_BUY_TEMPO=2000,2400,2200,2600,2400,2700,2500,2800,2600,3000 DELAY_AH_BROWSE=2000-4500)
  # 503: продажа раз в 40 с, /ah sell не чаще раза в 10–15 с, принудительный антиафк перед паузой; с 04.12 те же быстрые тайминги (покупка 2–3 с, АХ 2–4,5 с)
  [ "$a" = 503 ] && EXTRA=(env SELL_PRE_DELAY_MS=10000-15000 SELL_INTERVAL_SEC=40 SELL_MIN_GAP_SEC=10-15 FORCE_AFK=1 AH_BUY_ROWS=1 AH_BUY_TEMPO=2000,2400,2200,2600,2400,2700,2500,2800,2600,3000 DELAY_AH_BROWSE=2000-4500)
  # покупка только в 1-й строке (AH_BUY_ROWS=1); покупка 3,5–9 с по строкам (было 2–3,6 с), обновление АХ 5–9 с (было 2,5–5,5 с) с 01.12
  # 504/506 (купленные ники, с 01.12) — то же самое
  { [ "$a" = 504 ] || [ "$a" = 506 ]; } && EXTRA=(env SELL_PRE_DELAY_MS=50000-60000 SELL_INTERVAL_SEC=40 SELL_MIN_GAP_SEC=10-15 FORCE_AFK=1 AH_BUY_ROWS=1 AH_BUY_TEMPO=3500,5000,4200,6000,5000,7000,6000,8000,7000,9000 DELAY_AH_BROWSE=5000-9000)
  nohup "${EXTRA[@]}" ./target/release/orch502 "$a" >> "$a.log" 2>&1 &
  echo "$a запущен (pid $!), лог $a.log"
  sleep "$GAP"
done
