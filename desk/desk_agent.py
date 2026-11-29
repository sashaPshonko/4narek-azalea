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
Сервис AnyDesk не перезапускается между проверками. Отключился проверяющий — сессия завершается сразу (GRACE=0). Клиент Minecraft сорвался с прокси — заходим заново.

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
GRACE = int(os.environ.get("DESK_GRACE", "0"))  # пауза перед завершением после отключения проверяющего, с (0 — сразу: без нашего Accept он не вернётся)
ROTATE = os.environ.get("DESK_ROTATE_ID", "1") == "1"   # после каждой проверки менять AnyDesk-ID
IDENT_FILES = ["/etc/anydesk/service.conf", "/etc/anydesk/system.conf",
               f"/home/{os.environ.get('DESK_MC_USER', 'mc')}/.anydesk/service.conf",
               f"/home/{os.environ.get('DESK_MC_USER', 'mc')}/.anydesk/system.conf"]
FAST_WAIT = float(os.environ.get("DESK_FAST_WAIT", "7"))  # быстрый заход в живом клиенте не удался за N с — полный перезапуск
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
    "fast_at": 0.0,      # когда начат быстрый заход в живом клиенте (0 — не идёт)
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
        # после сброса идентичности AnyDesk сначала отвечает «0» — настоящий ID это 9–10 цифр
        ok = out.isdigit() and len(out) >= 8
        if ok or time.time() >= end:
            return out if ok else ""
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


_rot_lock = threading.Lock()


def rotate_id():
    """Новый AnyDesk-ID: сервис останавливается, файлы идентичности установки (service.conf/system.conf)
    удаляются, режим «показать запрос» записывается заново, сервис стартует — AnyDesk регистрирует установку как
    новую и выдаёт другой ID. ТОЛЬКО когда нет проверки (резерва). Возвращает новый ID или None."""
    if not _rot_lock.acquire(blocking=False):
        return None
    try:
        with lock:
            if S["state"] != "idle":
                log("смена ID пропущена: идёт проверка")
                return None
        old = anydesk_id(0)
        log(f"смена AnyDesk-ID (был {old})")
        subprocess.run(["systemctl", "stop", "anydesk"], timeout=30)
        subprocess.run(["pkill", "-u", MC_USER, "-x", "anydesk"], timeout=10)
        time.sleep(1)
        for f in IDENT_FILES:
            try:
                os.remove(f)
            except FileNotFoundError:
                pass
        try:
            open(ANYDESK_CONF, "w").write(f"{ACCESS_KEY}={ACCESS_ASK}\n")  # режим сразу, без второго перезапуска
        except OSError as e:
            log(f"system.conf: {e}")
        subprocess.run(["systemctl", "start", "anydesk"], timeout=30)
        new = anydesk_id(60)
        ensure_frontend()
        if new and new != old:
            log(f"AnyDesk-ID: {old} → {new}")
        else:
            log(f"AnyDesk-ID не изменился ({old} → {new or 'нет'})")
        return new
    finally:
        _rot_lock.release()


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


def _xd_out(*a):
    return subprocess.run(["runuser", "-u", MC_USER, "--", "env", f"DISPLAY={DISPLAY}", *a],
                          capture_output=True, text=True, timeout=10).stdout


def _mc_window():
    """Окно Minecraft → (id, x, y, w, h) КЛИЕНТСКОЙ области на экране или None. Координаты берём из xwininfo:
    xdotool getwindowgeometry сдвигает позицию на рамку окна (≈5×29 px), и клики мажут мимо кнопок."""
    for w in _xd_out("xdotool", "search", "--onlyvisible", "--name", "^Minecraft").split():
        info = _xd_out("xwininfo", "-id", w)
        m = {k: re.search(rf"{k}:\s+(\d+)", info) for k in ("Absolute upper-left X", "Absolute upper-left Y", "Width", "Height")}
        if all(m.values()) and int(m["Width"].group(1)) >= 600:
            return (w, int(m["Absolute upper-left X"].group(1)), int(m["Absolute upper-left Y"].group(1)),
                    int(m["Width"].group(1)), int(m["Height"].group(1)))
    return None


def _in_game(wid):
    """В заголовке окна «… - Multiplayer (3rd-party Server)» — клиент на сервере, иначе в меню."""
    return "Multiplayer (3rd-party" in _xd_out("xdotool", "getwindowname", wid)


_snap_n = {"n": 0}


def snap(tag):
    """Снимок экрана в папку сессии (диагностика быстрого захода)."""
    with lock:
        d = S["dir"]
    if not d:
        return
    _snap_n["n"] += 1
    subprocess.Popen(["import", "-display", DISPLAY, "-window", "root", "-crop", "1000x560+470+250",
                      os.path.join(d, f"fast-{_snap_n['n']:03d}-{tag}.png")],
                     env={**os.environ, "XAUTHORITY": "/var/run/lightdm/root/:0", "DISPLAY": DISPLAY},
                     stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def fast_rejoin(host, port):
    """Клиент слетел с прокси, но процесс жив: заходим снова прямо в нём (≈2–3 с), без холодного запуска (~30 с).
    Устойчиво к любому экрану: ждём, пока клиент заметит обрыв (иначе выходим сами через меню паузы), затем
    Escape до главного экрана → Multiplayer → Direct Connection → адрес → Enter. True — действия выполнены."""
    w = _mc_window()
    if not w or not game_running():
        return False
    wid, x, y, wd, ht = w
    def xd(*a):
        subprocess.run(["runuser", "-u", MC_USER, "--", "env", f"DISPLAY={DISPLAY}", "xdotool", *a], capture_output=True, timeout=10)
    def click(fx, fy):
        xd("mousemove", str(x + int(wd * fx)), str(y + int(ht * fy)), "click", "1")
    snap("0-before")
    t0 = time.time()
    while _in_game(wid) and time.time() - t0 < 1.5:   # клиент ещё не заметил обрыв
        time.sleep(0.1)
    if _in_game(wid):                                  # соединение «висит» — выходим сами: пауза → Disconnect
        xd("key", "Escape")
        time.sleep(0.3)
        click(0.5, 0.68)
        time.sleep(0.5)
    click(0.4995, 0.67)                                # «Back to Server List» на экране Connection Lost / Disconnected
    time.sleep(0.6)
    snap("1-after-back")
    click(0.497, 0.557)                                # если попали на главный экран — это «Multiplayer»; в списке серверов — пустое место
    time.sleep(0.7)
    click(0.327, 0.74)                                 # «Proceed» на предупреждении о сторонних серверах, если оно есть
    time.sleep(0.2)
    snap("2-multiplayer")
    click(0.497, 0.84)                                 # Direct Connection
    time.sleep(0.5)
    xd("key", "ctrl+a")
    xd("type", "--delay", "8", f"{host}:{port}")
    snap("3-typed")
    xd("key", "Return")
    log(f"быстрый заход в живом клиенте → {host}:{port}")
    return True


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
                 host="", port=0, disc_at=0.0, game_ok_at=0.0, launched_at=0.0, fast_at=0.0, joined_at=0.0, rejoins=0, last_rejoin=0.0)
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
    if ROTATE and d:
        # проверка закончилась — готовим новый ID к следующей (в фоне; /reserve дождётся окончания смены)
        threading.Thread(target=rotate_id, daemon=True).start()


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
        time.sleep(0.5)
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
            # клиент Minecraft должен быть на прокси; слетел — заходим заново СРАЗУ
            if st == "joined" and host and port:
                if game_connected(host, port):
                    with lock:
                        S["game_ok_at"] = now
                        S["fast_at"] = 0.0
                else:
                    with lock:
                        ok_at, launched, fast_at = S["game_ok_at"], S["launched_at"], S["fast_at"]
                        was_in = ok_at > launched          # с этого запуска клиент уже заходил на прокси
                    if was_in or fast_at:
                        # слетел уже после захода (или идёт быстрый заход): без пауз
                        if not fast_at:
                            if not port_open(host, port):
                                if now - S.get("noport_log", 0) > 60:
                                    S["noport_log"] = now
                                    log("порт бота закрыт (бот слетел) — клиент не перезаходит")
                            else:
                                done = fast_rejoin(host, port)
                                with lock:
                                    S["fast_at"] = time.time() if done else 0.0
                                if not done:
                                    with lock:
                                        S["rejoins"] += 1
                                    log("клиент слетел и окна нет — полный перезапуск")
                                    pid = start_game(host, port)
                                    with lock:
                                        S["game_pid"] = pid
                        elif now - fast_at > FAST_WAIT:
                            # быстрый заход не помог — перезапускаем игру целиком
                            with lock:
                                S["fast_at"] = 0.0
                                S["rejoins"] += 1
                            if port_open(host, port):
                                log("быстрый заход не удался — полный перезапуск клиента")
                                pid = start_game(host, port)
                                with lock:
                                    S["game_pid"] = pid
                    else:
                        # первый заход после запуска: игра грузится ~30 с
                        if now - max(ok_at, launched) > LAUNCH_WAIT and now - S["last_rejoin"] > 10 and S["rejoins"] < 40:
                            if port_open(host, port):
                                with lock:
                                    S["rejoins"] += 1
                                    S["last_rejoin"] = now
                                log("клиент так и не зашёл после запуска — перезапуск")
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
            # идёт смена ID после прошлой проверки — дождёмся (≈20 с), иначе отдали бы старый ID
            if _rot_lock.acquire(timeout=90):
                _rot_lock.release()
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
        if self.path == "/rotate":
            new = rotate_id()
            return self._send(200 if new else 409, {"anydesk": new or "", "error": "" if new else "идёт проверка или смена"})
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
