#!/usr/bin/env bash
# Привязать ботов SpookyTime к Telegram (@SpookyTimeBot) через Go (/api/funauth/spooky-bind).
# Запуск на VPS из папки фермы:  ./spooky/bind-all.sh            — все боты из spooky/bots/*.json
#                                 ./spooky/bind-all.sh nezikiron — только перечисленные ники
# Для каждого бота нужен свободный TG в пуле Go (панель http://127.0.0.1:8080/funauth/). Ответ бота печатается целиком:
# если формат команды другой, правится /root/4narek-new/spooky_bind.json (format/ok/fail), без пересборки.
cd "$(dirname "$0")" || exit 1
GO="${GO_URL:-http://127.0.0.1:8080}"
python3 - "$GO" "$@" <<'PY'
import json, glob, sys, urllib.request
go, only = sys.argv[1], set(a.lower() for a in sys.argv[2:])
for f in sorted(glob.glob("bots/*b.json")):
    for b in json.load(open(f)):
        if only and b["username"].lower() not in only:
            continue
        req = urllib.request.Request(go + "/api/funauth/spooky-bind", method="POST",
            data=json.dumps({"nick": b["username"], "password": b["password"], "anarchy": b["anarchy"]}).encode(),
            headers={"Content-Type": "application/json"})
        try:
            r = json.load(urllib.request.urlopen(req, timeout=200))
        except Exception as e:
            r = {"ok": False, "error": repr(e)}
        print(b["username"], "→", "OK" if r.get("ok") else "FAIL", r.get("error", ""), "| tg", r.get("tgPhone", ""), "|", r.get("reply", ""))
PY
