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
  # Базовые задержки (продажа / выставление / покупка / обход АХ) — crates/bot/delay.json (15–20 с перед /ah sell, 15–20 с между sell, покупка ~3–4 с, АХ 3–5 с).
  # Здесь только продажа по таймеру раз в 40 с из цикла АХ; антиафк при долгой паузе включается сам, если в delay.json задан SELL_PRE_DELAY_MS.
  EXTRA=(env SELL_INTERVAL_SEC=40)
  # 504/506 — осторожнее: длинная пауза перед sell, покупка и обновление АХ медленнее
  { [ "$a" = 504 ] || [ "$a" = 506 ]; } && EXTRA=(env SELL_INTERVAL_SEC=40 SELL_PRE_DELAY_MS=50000-60000 SELL_MIN_GAP_SEC=10-15 AH_BUY_TEMPO=3500,5000,4200,6000,5000,7000,6000,8000,7000,9000 DELAY_AH_BROWSE=5000-9000)
  nohup "${EXTRA[@]}" ./target/release/orch502 "$a" >> "$a.log" 2>&1 &
  echo "$a запущен (pid $!), лог $a.log"
  sleep "$GAP"
done
