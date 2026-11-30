#!/usr/bin/env bash
# SpookyTime: оркестраторы 502 (мечи) и 503 (броня) из папки spooky/ (свои боты, без расписания, свои логи).
# Использование: ./start-spooky.sh            — обе анархии
#                ./start-spooky.sh 502        — только перечисленные
cd "$(dirname "$0")/spooky" || exit 1
ANS=("$@"); [ ${#ANS[@]} -eq 0 ] && ANS=(502 503)
for a in "${ANS[@]}"; do
  if pgrep -f "orch502 $a\$" >/dev/null; then echo "$a уже запущен"; continue; fi
  # аренда слотов АХ отключена (RENT_OFF): окупаемость на Spooky неизвестна
  # покупаем на всей странице АХ (5 строк), чем ниже строка — тем дольше задержка перед покупкой
  nohup env RENT_OFF=1 AH_BUY_ROWS=5 ../target/release/orch502 "$a" >> "$a.log" 2>&1 &
  echo "spooky $a запущен (pid $!), лог spooky/$a.log"
  sleep "${GAP:-20}"
done
