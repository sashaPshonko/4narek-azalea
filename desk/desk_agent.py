#!/usr/bin/env python3
"""desk-агент: GUI-хост с TLauncher/Minecraft и AnyDesk.

Ферма (orch) ведёт сессию «проверки» так:
  POST /reserve {username}        -> резерв (409, если занято); в ответе AnyDesk-ID для проверяющего
  POST /join {host, port}         -> запускаем Minecraft, он заходит на host:port (view-прокси фермы)
  GET  /status                    -> {state, username, anydesk, connected, ...}
  POST /end {username}            -> закрываем игру, state=idle (только если сессия именно этого бота);
                                     в ответе session_dir и anydesk_log (события AnyDesk за сессию)

Записи сессии (на desk-хосте, SESSIONS_DIR/<время>-<ник>/): anydesk.log — трасса AnyDesk (подключения, приём,
отключения), screen.mp4 — запись экрана (в кадре Minecraft и окно AnyDesk с чатом проверяющего: текст чата AnyDesk
на Linux нигде не сохраняется, только на экране).

AnyDesk: постоянного пароля нет (профиль _unattended_access удалён), всегда режим «показать окно запроса».
Пока есть резерв, запрос принимается автоматически (клик Accept), без резерва — сбрасывается (Dismiss).
Сервис AnyDesk не перезапускается между проверками. Отключился проверяющий — ждём GRACE секунд (может
вернуться), потом завершаем. Клиент Minecraft сорвался с прокси — заходим заново.

Запуск: см. desk/install.sh (systemd unit desk-agent). Токен — в /etc/desk-agent.env (DESK_TOKEN).
"""
import json
import os
import re
import signal
import socket
import subprocess
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

TOKEN = os.environ.get("DESK_TOKEN", "")
PORT = int(os.environ.get("DESK_PORT", "7700"))
MC_USER = os.environ.get("DESK_MC_USER", "mc")
DISPLAY = os.environ.get("DISPLAY", ":0")
LAUNCH = os.environ.get("DESK_LAUNCH", "/home/mc/desk/launch.sh")
RESERVE_TTL = int(os.environ.get("DESK_RESERVE_TTL", "900"))  # резерв без подключения живёт 15 мин
ANYDESK_CONF = "/etc/anydesk/system.conf"
ACCESS_KEY = "ad.security.interactive_access"
# значения interactive_access в AnyDesk: 0 — всегда спрашивать, 1 — принимать сразу, 2 — отклонять
# AnyDesk всегда в режиме «показать окно запроса» (1): сервис больше не перезапускается при каждой проверке
# (перезапуск рвал сессию проверяющего и занимал ~15 с). Приём запроса — только пока есть резерв (кликом Accept),
# посторонние запросы без резерва сбрасываются кликом Dismiss.
ACCESS_ASK = os.environ.get("DESK_ACCESS_ASK", "1")
GRACE = int(os.environ.get("DESK_GRACE", "180"))  # сколько ждём возвращения проверяющего после отключения, с
REJOIN_AFTER = int(os.environ.get("DESK_REJOIN_AFTER", "8"))  # клиент Minecraft без соединения дольше N с — заходим заново
LAUNCH_WAIT = int(os.environ.get("DESK_LAUNCH_WAIT", "75"))  # Minecraft грузится ~30 с: после запуска ждём, не дёргаем
TRACE = "/var/log/anydesk.trace"
SESSIONS_DIR = os.environ.get("DESK_SESSIONS", "/home/mc/desk/sessions")
SCREEN = os.environ.get("DESK_SCREEN", "1920x1080")

lock = threading.Lock()
S = {
    "state": "idle",  # idle | reserved | joined | ended
    "username": "",
    "since": 0.0,
    "connected": False,   # проверяющий сейчас в AnyDesk
    "was_connected": False,
    "game_pid": 0,
    "dir": "",
    "host": "",
    "port": 0,
    "disc_at": 0.0,      # когда проверяющий отключился (для паузы перед завершением)
    "game_ok_at": 0.0,   # когда клиент Minecraft в последний раз был на прокси
    "launched_at": 0.0,  # когда игру запускали в последний раз
    "joined_at": 0.0,
    "rejoins": 0,
    "last_rejoin": 0.0,
}
_rec = {"proc": None}
_last = {"session_dir": "", "anydesk_log": ""}


def log(msg):
    print(time.strftime("%H:%M:%S"), msg, flush=True)


def anydesk_id(wait=20):
    """AnyDesk-ID; после перезапуска сервиса несколько секунд отвечает SERVICE_NOT_RUNNING — ждём цифры."""
    end = time.time() + wait
    while True:
        try:
            out = subprocess.run(["anydesk", "--get-id"], capture_output=True, text=True, timeout=10).stdout.strip()
        except Exception:
            out = ""
        if out.isdigit() or time.time() >= end:
            return out if out.isdigit() else ""
        time.sleep(1)


def main_window_open():
    """Видимое главное окно AnyDesk (~1200x800). Одного трей-процесса мало: без открытого окна
    AnyDesk не показывает запрос и требует пароль."""
    r = subprocess.run(["runuser", "-u", MC_USER, "--", "env", f"DISPLAY={DISPLAY}",
                        "xdotool", "search", "--onlyvisible", "--name", "^AnyDesk$"],
                       capture_output=True, text=True, timeout=10)
    for w in r.stdout.split():
        g = subprocess.run(["runuser", "-u", MC_USER, "--", "env", f"DISPLAY={DISPLAY}",
                            "xdotool", "getwindowgeometry", w], capture_output=True, text=True, timeout=10).stdout
        m = re.search(r"Geometry: (\d+)x(\d+)", g)
        if m and int(m.group(1)) >= 900 and int(m.group(2)) >= 600:
            return True
    return False


def ensure_frontend():
    """Окно AnyDesk должно быть открыто, иначе проверяющему придёт запрос пароля вместо подтверждения."""
    for _ in range(3):
        if main_window_open():
            return
        subprocess.Popen(["runuser", "-u", MC_USER, "--", "env", f"DISPLAY={DISPLAY}", "anydesk"],
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
        log("anydesk: открываю главное окно")
        time.sleep(6)


def ensure_access_mode():
    """Один раз выставляет interactive_access (перезапускает сервис только если значение изменилось)."""
    try:
        lines = []
        try:
            lines = open(ANYDESK_CONF).read().splitlines()
        except FileNotFoundError:
            pass
        if f"{ACCESS_KEY}={ACCESS_ASK}" in lines:
            return
        lines = [l for l in lines if not l.startswith(ACCESS_KEY + "=")]
        lines.append(f"{ACCESS_KEY}={ACCESS_ASK}")
        open(ANYDESK_CONF, "w").write("\n".join(lines) + "\n")
        subprocess.run(["systemctl", "restart", "anydesk"], timeout=30)
        log(f"anydesk interactive_access={ACCESS_ASK} (перезапуск сервиса)")
        anydesk_id()
    except Exception as e:
        log(f"ensure_access_mode: {e}")


def kill_game():
    subprocess.run(["pkill", "-u", MC_USER, "-f", "net.minecraft"], timeout=10)
    subprocess.run(["pkill", "-u", MC_USER, "-f", "TLauncher.jar"], timeout=10)


def game_running():
    return subprocess.run(["pgrep", "-u", MC_USER, "-f", "net.minecraft"], capture_output=True).returncode == 0


def port_open(host, port):
    """Порт бота на ферме принимает соединения (бот жив и держит передачу). Закрыт — бот слетел, клиенту
    заходить некуда."""
    try:
        socket.create_connection((host, port), timeout=3).close()
        return True
    except OSError:
        return False


def game_connected(host, port):
    """Клиент Minecraft сейчас соединён с прокси фермы (ESTABLISHED до host:port)."""
    try:
        out = subprocess.run(["ss", "-tnH", "state", "established"], capture_output=True, text=True, timeout=5).stdout
    except Exception:
        return True  # не знаем — не дёргаем игру
    return f"{host}:{port}" in out


def start_game(host, port):
    kill_game()
    time.sleep(1.5)
    env = f"DISPLAY={DISPLAY}"
    cmd = ["runuser", "-u", MC_USER, "--", "env", env, "bash", LAUNCH, f"{host}:{port}"]
    p = subprocess.Popen(cmd, stdout=open("/tmp/desk-game.log", "ab"), stderr=subprocess.STDOUT, start_new_session=True)
    log(f"game start → {host}:{port} pid={p.pid}")
    with lock:
        S["launched_at"] = time.time()
    return p.pid


def start_session_artifacts(username):
    """Папка сессии + запись экрана (ffmpeg x11grab, 2 к/с, фрагментированный mp4 — переживает обрыв)."""
    d = os.path.join(SESSIONS_DIR, f"{time.strftime('%Y%m%d-%H%M%S')}-{re.sub(r'[^A-Za-z0-9_-]', '_', username)}")
    os.makedirs(d, exist_ok=True)
    subprocess.run(["chown", "-R", MC_USER, SESSIONS_DIR], timeout=10)
    with lock:
        S["dir"] = d
    try:
        _rec["proc"] = subprocess.Popen(
            ["runuser", "-u", MC_USER, "--", "ffmpeg", "-loglevel", "error", "-y", "-f", "x11grab",
             "-framerate", "2", "-video_size", SCREEN, "-i", f"{DISPLAY}.0", "-c:v", "libx264", "-preset", "ultrafast",
             "-crf", "33", "-pix_fmt", "yuv420p", "-movflags", "+frag_keyframe+empty_moov", os.path.join(d, "screen.mp4")],
            stdout=subprocess.DEVNULL, stderr=open(os.path.join(d, "ffmpeg.err"), "ab"), start_new_session=True)
        log(f"запись экрана → {d}/screen.mp4")
    except Exception as e:
        log(f"ffmpeg: {e}")


def stop_recording():
    p = _rec.get("proc")
    _rec["proc"] = None
    if p and p.poll() is None:
        subprocess.run(["pkill", "-INT", "-u", MC_USER, "-x", "ffmpeg"], timeout=10)
        try:
            p.wait(timeout=8)
        except Exception:
            subprocess.run(["pkill", "-KILL", "-u", MC_USER, "-x", "ffmpeg"], timeout=10)


def reset(reason):
    with lock:
        log(f"end ({reason}) was_connected={S['was_connected']}")
        d = S["dir"]
        S.update(state="idle", username="", since=0.0, connected=False, was_connected=False, game_pid=0, dir="",
                 host="", port=0, disc_at=0.0, game_ok_at=0.0, launched_at=0.0, joined_at=0.0, rejoins=0, last_rejoin=0.0)
    stop_recording()
    if d:
        try:
            text = open(os.path.join(d, "anydesk.log"), errors="replace").read()[-300_000:]
        except OSError:
            text = ""
        _last.update(session_dir=d, anydesk_log=text)
        for src, name in (("/tmp/desk-game.log", "game-stdout.log"), (f"/home/{MC_USER}/.minecraft/logs/latest.log", "minecraft-latest.log")):
            try:
                subprocess.run(["cp", src, os.path.join(d, name)], timeout=10)
            except Exception:
                pass
    kill_game()


def _request_window():
    """Окно входящего запроса AnyDesk (~673x509) → (x, y, w, h) или None."""
    def run(*a):
        return subprocess.run(["runuser", "-u", MC_USER, "--", "env", f"DISPLAY={DISPLAY}", *a],
                              capture_output=True, text=True, timeout=10).stdout
    found = None
    for w in run("xdotool", "search", "--name", "^AnyDesk$").split():
        g = run("xdotool", "getwindowgeometry", w)
        m = re.search(r"Position: (\d+),(\d+).*Geometry: (\d+)x(\d+)", g, re.S)
        if m and 560 <= int(m.group(3)) <= 800 and 420 <= int(m.group(4)) <= 620:
            found = (int(m.group(1)), int(m.group(2)), int(m.group(3)), int(m.group(4)))
    return found


def _click(x, y):
    subprocess.run(["runuser", "-u", MC_USER, "--", "env", f"DISPLAY={DISPLAY}", "xdotool", "mousemove", str(x), str(y), "click", "1"],
                   capture_output=True, timeout=10)


def click_accept():
    """Нажимает Accept в окне входящего запроса AnyDesk (кнопка слева внизу)."""
    for attempt in range(1, 6):
        time.sleep(1.0)
        w = _request_window()
        if not w:
            continue
        x, y, wd, ht = w
        cx, cy = x + int(wd * 0.11), y + int(ht * 0.80)
        _click(cx, cy)
        log(f"accept: клик ({cx},{cy}) попытка {attempt}")
        time.sleep(2.5)
        if S["connected"]:
            return True
    log("accept: окно запроса не нашёл / не принялось")
    return False


def click_dismiss():
    """Нет резерва — запрос постороннего сбрасываем (кнопка Dismiss справа от Accept)."""
    for _ in range(3):
        time.sleep(1.0)
        w = _request_window()
        if not w:
            continue
        x, y, wd, ht = w
        _click(x + int(wd * 0.36), y + int(ht * 0.80))
        log("dismiss: посторонний запрос без резерва сброшен")
        return


_trace_pos = 0


def watch_trace():
    """Следим за трассой AnyDesk: подключение/отключение проверяющего."""
    global _trace_pos
    try:
        size = os.path.getsize(TRACE)
    except OSError:
        return
    if _trace_pos == 0 or size < _trace_pos:
        _trace_pos = size
        return
    with open(TRACE, "rb") as f:
        f.seek(_trace_pos)
        chunk = f.read().decode("utf-8", "replace")
        _trace_pos = f.tell()
    for line in chunk.splitlines():
        low = line.lower()
        if "app.session" in low or "anynet.connection_mgr" in low:
            log(f"trace: {line[-160:]}")
        with lock:
            sd = S["dir"]
        if sd and "fiber.scheduler" not in low and "ipc" not in low:
            try:
                with open(os.path.join(sd, "anydesk.log"), "a") as f:
                    f.write(line + "\n")
            except OSError:
                pass
        with lock:
            idle = S["state"] == "idle"
        if "send route info for the accept window" in low:
            threading.Thread(target=(click_dismiss if idle else click_accept), daemon=True).start()
        with lock:
            if S["state"] == "idle":
                continue
            # принят локально (мы нажали Accept) — проверяющий в сессии
            if "entering processing loop" in low:
                S["connected"] = True
                S["was_connected"] = True
                S["disc_at"] = 0.0
            if re.search(r"(session (was )?(closed|ended|terminated|finished)|processing done)", low):
                if S["connected"]:
                    S["disc_at"] = time.time()
                S["connected"] = False


def janitor():
    while True:
        time.sleep(2)
        try:
            watch_trace()
            with lock:
                st, since, was = S["state"], S["since"], S["was_connected"]
                conn, disc = S["connected"], S["disc_at"]
                host, port = S["host"], S["port"]
            if st == "idle":
                continue
            now = time.time()
            # проверяющий отключился: ждём GRACE (может переподключиться), потом завершаем
            if was and not conn and disc and now - disc > GRACE:
                reset(f"проверяющий не вернулся {GRACE} с")
                continue
            if not was and now - since > RESERVE_TTL:
                reset("резерв истёк, никто не подключился")
                continue
            # клиент Minecraft должен быть на прокси; отвалился — заходим заново
            if st == "joined" and host and port:
                if game_connected(host, port):
                    with lock:
                        S["game_ok_at"] = now
                else:
                    with lock:
                        ok_at, launched = S["game_ok_at"], S["launched_at"]
                        # был на прокси уже после последнего запуска — оборвался: ждём недолго;
                        # ещё не заходил с этого запуска — даём игре загрузиться
                        limit = REJOIN_AFTER if ok_at > launched else LAUNCH_WAIT
                        due = now - max(ok_at, launched) > limit and now - S["last_rejoin"] > 10 and S["rejoins"] < 40
                    if due and not port_open(host, port):
                        # слетел сам бот (порт закрыт) — клиент не перезаходит; ферма завершит сессию
                        if now - S.get("noport_log", 0) > 60:
                            S["noport_log"] = now
                            log("порт бота закрыт (бот слетел) — клиент не перезаходит")
                        due = False
                    if due:
                        with lock:
                            S["rejoins"] += 1
                            S["last_rejoin"] = now
                            n = S["rejoins"]
                        log(f"клиент Minecraft не на прокси — захожу заново (попытка {n})")
                        pid = start_game(host, port)
                        with lock:
                            S["game_pid"] = pid
        except Exception as e:
            log(f"janitor: {e}")


class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def _send(self, code, obj):
        body = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _auth(self):
        if not TOKEN:
            return True
        return self.headers.get("authorization", "") == f"Bearer {TOKEN}"

    def _body(self):
        n = int(self.headers.get("content-length") or 0)
        if not n:
            return {}
        try:
            return json.loads(self.rfile.read(n))
        except Exception:
            return {}

    def do_GET(self):
        if not self._auth():
            return self._send(401, {"error": "auth"})
        if self.path.startswith("/status"):
            with lock:
                snap = dict(S)
            return self._send(200, dict(snap, anydesk=anydesk_id(0)))
        self._send(404, {"error": "not found"})

    def do_POST(self):
        if not self._auth():
            return self._send(401, {"error": "auth"})
        b = self._body()
        if self.path == "/reserve":
            with lock:
                if S["state"] != "idle":
                    return self._send(409, {"error": "busy", "username": S["username"], "state": S["state"]})
                S.update(state="reserved", username=str(b.get("username", "")), since=time.time(),
                         connected=False, was_connected=False)
            ensure_frontend()
            start_session_artifacts(S["username"])
            return self._send(200, {"ok": True, "anydesk": anydesk_id()})
        if self.path == "/join":
            with lock:
                if S["state"] == "idle":
                    return self._send(409, {"error": "not reserved"})
            host, port = str(b.get("host", "")), int(b.get("port", 0))
            if not host or not port:
                return self._send(400, {"error": "host/port"})
            pid = start_game(host, port)
            with lock:
                S.update(state="joined", game_pid=pid, host=host, port=port, joined_at=time.time(),
                         game_ok_at=0.0, rejoins=0)
            return self._send(200, {"ok": True})
        if self.path == "/end":
            # завершаем только СВОЮ сессию: ферма передаёт ник (иначе конец одной проверки обрывал бы следующую)
            who = str(b.get("username", ""))
            with lock:
                active = S["state"] != "idle"
                mine = (not who) or S["username"] == who
            if active and mine:
                reset("по команде фермы")
            elif active:
                return self._send(200, {"ok": True, "skipped": "идёт сессия другого бота", "username": S["username"]})
            return self._send(200, {"ok": True, **_last})
        self._send(404, {"error": "not found"})


def main():
    ensure_access_mode()
    ensure_frontend()
    threading.Thread(target=janitor, daemon=True).start()
    srv = ThreadingHTTPServer(("0.0.0.0", PORT), H)
    signal.signal(signal.SIGTERM, lambda *a: (reset("SIGTERM") if S["state"] != "idle" else None, os._exit(0)))
    log(f"desk-agent слушает :{PORT}, anydesk={anydesk_id()}")
    srv.serve_forever()


if __name__ == "__main__":
    main()
