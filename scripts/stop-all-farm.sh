#!/usr/bin/env bash
set -euo pipefail
for a in 502 503 504 506 507 508 509 510; do
  pkill -f "target/release/orch502 $a" 2>/dev/null || true
  pkill -f "./target/release/orch502 $a" 2>/dev/null || true
done
pkill -x bot502 2>/dev/null || true
pkill -f 'target/release/bot502' 2>/dev/null || true
pkill -f 'bot-headless.sh' 2>/dev/null || true
pkill -f 'headlessmc launch' 2>/dev/null || true
sleep 2