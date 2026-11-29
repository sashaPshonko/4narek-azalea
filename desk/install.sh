#!/bin/bash
# Установка desk-агента на GUI-хост (Ubuntu, XFCE+AnyDesk+TLauncher уже стоят). Запускать от root из папки desk/.
# 1) убирает постоянный пароль AnyDesk (вход только с подтверждением);
# 2) кладёт агент и systemd-юнит; токен генерируется один раз в /etc/desk-agent.env.
set -euo pipefail
DIR="$(cd "$(dirname "$0")" && pwd)"

install -d -o mc -g mc /home/mc/desk
install -m 755 "$DIR/desk_agent.py" /home/mc/desk/desk_agent.py

# --- AnyDesk: без постоянного пароля ---
systemctl stop anydesk || true
for f in /etc/anydesk/system.conf /home/mc/.anydesk/user.conf; do
  [ -f "$f" ] && sed -i '/_unattended_access\.\(pwd\|salt\)=/d' "$f"
done
rm -f /root/anydesk_pw.txt
systemctl start anydesk

# --- токен ---
if [ ! -f /etc/desk-agent.env ]; then
  echo "DESK_TOKEN=$(tr -dc A-Za-z0-9 </dev/urandom | head -c 32)" > /etc/desk-agent.env
  echo "DESK_PORT=7700" >> /etc/desk-agent.env
  chmod 600 /etc/desk-agent.env
fi

cat > /etc/systemd/system/desk-agent.service <<'UNIT'
[Unit]
Description=desk agent (Minecraft + AnyDesk)
After=network-online.target anydesk.service lightdm.service

[Service]
EnvironmentFile=/etc/desk-agent.env
Environment=DISPLAY=:0
ExecStart=/usr/bin/python3 /home/mc/desk/desk_agent.py
Restart=always
RestartSec=3

[Install]
WantedBy=multi-user.target
UNIT
systemctl daemon-reload
systemctl enable --now desk-agent
sleep 2
systemctl --no-pager status desk-agent | head -5
echo "токен: $(grep DESK_TOKEN /etc/desk-agent.env | cut -d= -f2)  (порт 7700, закрыть файрволом для всех, кроме IP фермы)"
