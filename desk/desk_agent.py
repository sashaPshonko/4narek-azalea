#!/usr/bin/env python3
"""desk-агент: GUI-хост с TLauncher/Minecraft и AnyDesk.

Ферма (orch) ведёт сессию «проверки» так:
  POST /reserve {username}        -> резерв (409, если занято); в ответе AnyDesk-ID для проверяющего
  POST /join {host, port}         -> запускаем Minecraft, он заходит на host:port (view-прокси фермы)
  GET  /status                    -> {state, username, anydesk, connected, ...}
  POST /end                       -> закрываем игру, снимаем разрешение AnyDesk, state=idle;
                                     в ответе session_dir и anydesk_log (события AnyDesk за сессию)

Записи сессии (на desk-хосте, SESSIONS_DIR/<время>-<ник>/): anydesk.log — трасса AnyDesk (подключения, приём,
отключения), screen.mp4 — запись экрана (в кадре Minecraft и окно AnyDesk с чатом проверяющего: текст чата AnyDesk
на Linux нигде не сохраняется, только на экране).

AnyDesk: постоянного пароля нет (профиль _unattended_access удалён), по умолчанию входящие
подключения отклоняются. Пока есть резерв, подключение разрешается автоматически
(accept); сразу после /end снова deny.

Запуск: см. desk/install.sh (systemd unit desk-agent). Токен — в /etc/desk-agent.env (DESK_TOKEN).
"""
import json
import os
import re
import signal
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
ACCESS_ALLOW = os.environ.get("DESK_ACCESS_ALLOW", "1")
ACCESS_DENY = os.environ.get("DESK_ACCESS_DENY", "2")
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


def set_access(value):
    """Меняет interactive_access в system.conf и перечитывает конфиг сервисом."""
    try:
        lines = []
        try:
            lines = open(ANYDESK_CONF).read().splitlines()
        except FileNotFoundError:
            pass
        lines = [l for l in lines if not l.startswith(ACCESS_KEY + "=")]
        lines.append(f"{ACCESS_KEY}={value}")
        open(ANYDESK_CONF, "w").write("\n".join(lines) + "\n")
        subprocess.run(["systemctl", "restart", "anydesk"], timeout=30)
        log(f"anydesk interactive_access={value}")
        anydesk_id()  # дождаться, пока сервис поднимется
        ensure_frontend()
    except Exception as e:
        log(f"set_access: {e}")


def kill_game():
    subprocess.run(["pkill", "-u", MC_USER, "-f", "net.minecraft"], timeout=10)
    subprocess.run(["pkill", "-u", MC_USER, "-f", "TLauncher.jar"], timeout=10)


def start_game(host, port):
    kill_game()
    time.sleep(1.5)
    env = f"DISPLAY={DISPLAY}"
    cmd = ["runuser", "-u", MC_USER, "--", "env", env, "bash", LAUNCH, f"{host}:{port}"]
    p = subprocess.Popen(cmd, stdout=open("/tmp/desk-game.log", "ab"), stderr=subprocess.STDOUT, start_new_session=True)
    log(f"game start → {host}:{port} pid={p.pid}")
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
        S.update(state="idle", username="", since=0.0, connected=False, was_connected=False, game_pid=0, dir="")
    stop_recording()
    if d:
        try:
            text = open(os.path.join(d, "anydesk.log"), errors="replace").read()[-300_000:]
        except OSError:
            text = ""
        _last.update(session_dir=d, anydesk_log=text)
    kill_game()
    set_access(ACCESS_DENY)


def click_accept():
    """Нажимает Accept в окне входящего запроса AnyDesk (окно ~673x509, кнопка слева внизу)."""
    env = {**os.environ, "DISPLAY": DISPLAY, "XAUTHORITY": f"/home/{MC_USER}/.Xauthority"}
    def run(*a):
        return subprocess.run(["runuser", "-u", MC_USER, "--", "env", f"DISPLAY={DISPLAY}", *a],
                              capture_output=True, text=True, timeout=10).stdout
    for attempt in range(1, 6):
        time.sleep(1.0)
        wid = ""
        for w in run("xdotool", "search", "--name", "^AnyDesk$").split():
            g = run("xdotool", "getwindowgeometry", w)
            m = re.search(r"Position: (\d+),(\d+).*Geometry: (\d+)x(\d+)", g, re.S)
            if m and 560 <= int(m.group(3)) <= 800 and 420 <= int(m.group(4)) <= 620:
                wid, x, y, wd, ht = w, int(m.group(1)), int(m.group(2)), int(m.group(3)), int(m.group(4))
        if not wid:
            continue
        cx, cy = x + int(wd * 0.11), y + int(ht * 0.80)
        run("xdotool", "mousemove", str(cx), str(cy), "click", "1")
        log(f"accept: клик ({cx},{cy}) окно {wid} попытка {attempt}")
        time.sleep(2.5)
        if S["connected"]:
            return True
    log("accept: окно запроса не нашёл / не принялось")
    return False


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
        if "send route info for the accept window" in low and not idle:
            threading.Thread(target=click_accept, daemon=True).start()
        with lock:
            if S["state"] == "idle":
                continue
            # принят локально (мы нажали Accept) — проверяющий в сессии
            if "entering processing loop" in low:
                S["connected"] = True
                S["was_connected"] = True
            if re.search(r"(session (was )?(closed|ended|terminated|finished)|processing done)", low):
                S["connected"] = False


def janitor():
    while True:
        time.sleep(2)
        try:
            watch_trace()
            with lock:
                st, since, was = S["state"], S["since"], S["was_connected"]
                conn = S["connected"]
            if st == "idle":
                continue
            if was and not conn:
                reset("проверяющий отключился")
            elif not was and time.time() - since > RESERVE_TTL:
                reset("резерв истёк, никто не подключился")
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
            set_access(ACCESS_ALLOW)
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
                S.update(state="joined", game_pid=pid)
            return self._send(200, {"ok": True})
        if self.path == "/end":
            with lock:
                active = S["state"] != "idle"
            if active:
                reset("по команде фермы")
            return self._send(200, {"ok": True, **_last})
        self._send(404, {"error": "not found"})


def main():
    set_access(ACCESS_DENY)
    threading.Thread(target=janitor, daemon=True).start()
    srv = ThreadingHTTPServer(("0.0.0.0", PORT), H)
    signal.signal(signal.SIGTERM, lambda *a: (reset("SIGTERM"), os._exit(0)))
    log(f"desk-agent слушает :{PORT}, anydesk={anydesk_id()}")
    srv.serve_forever()


if __name__ == "__main__":
    main()
