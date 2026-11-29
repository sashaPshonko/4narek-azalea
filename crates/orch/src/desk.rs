//! Передача управления ботом человеку на desk-хосте (проверка читов).
//!
//! **Бот остаётся в игре на своём соединении** — выход из игры во время проверки = бан. Когда воркер присылает
//! `staff_check`:
//!   1. `POST desk/reserve` — desk-агент занимает AnyDesk под проверку и отдаёт ID;
//!   2. бот отправляет серверу `/anydesk <ID>` (так просит сообщение о проверке), ждёт пару секунд;
//!   3. `BotRuntime.desk = true` (расписание/перерывы/kill бота не трогают) и воркеру уходит `desk_attach`:
//!      он поднимает порт, его логика молчит (hold), соединение с сервером не рвётся;
//!   4. `POST desk/join {host, port}` — Minecraft на desk-хосте заходит на порт воркера; ему проигрывается
//!      кэш состояния (мир, окна, чат…), дальше пакеты идут вживую в обе стороны;
//!   5. пока проверка идёт, опрашиваем `GET desk/status`; когда агент вернулся в `idle` (проверяющий
//!      отключился / резерв истёк), вышло `max_session_s` или воркер умер — `desk_release` (бот продолжает с
//!      позиции человека), `POST desk/end`, снимаем блок.
//!
//! Логи сессии — `desk-log/<ник>-<время>/`: `server.jsonl` (всё, что сервер присылал боту, и действия клиента),
//! `anydesk.log` (события AnyDesk) и `screen.mp4` на desk-хосте (запись экрана, где виден и чат AnyDesk).
//!
//! Конфиг `desk.json` в корне фермы (нет файла или `enabled: false` — передача выключена, проверка просто идёт в Go):
//! `{"enabled": true, "url": "http://31.128.44.210:7700", "token": "...", "farm_host": "45.12.75.51",
//!   "port_base": 26100, "max_session_s": 3600}`

use std::{collections::HashMap, path::Path, sync::Arc, time::{Duration, Instant}};

use anyhow::{Context, Result, anyhow};
use ipc::OrchCmd;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::Mutex,
};
use tracing::{info, warn};

use crate::OrchState;

#[derive(Debug, Clone, Deserialize)]
pub struct DeskCfg {
    #[serde(default)]
    pub enabled: bool,
    /// Тестовый режим: настоящие вызовы на проверку игнорируются (идут только в Go, как без desk),
    /// передача запускается лишь файлом `desk-trigger`.
    #[serde(default)]
    pub trigger_only: bool,
    /// `http://host:port` desk-агента.
    pub url: String,
    #[serde(default)]
    pub token: String,
    /// Адрес фермы, куда Minecraft на desk-хосте заходит (view-порт).
    pub farm_host: String,
    #[serde(default = "default_port_base")]
    pub port_base: u16,
    #[serde(default = "default_max_session")]
    pub max_session_s: u64,
    /// Сколько секунд после реплики в чат ждать, прежде чем остановить бота.
    #[serde(default = "default_say_delay")]
    pub say_delay_s: u64,
}

fn default_port_base() -> u16 {
    26100
}
fn default_max_session() -> u64 {
    3600
}
fn default_say_delay() -> u64 {
    4
}

/// Сколько секунд вторая проверка ждёт освобождения desk-хоста (первая обычно идёт несколько минут).
const QUEUE_WAIT_S: u64 = 480;

pub struct Desk {
    pub cfg: DeskCfg,
    log_dir: std::path::PathBuf,
    /// Ник бота, которым сейчас занят desk (одна проверка за раз — AnyDesk один).
    active: Mutex<Option<String>>,
    /// Сессии по нику: `None` — идёт/ждёт очереди (повторный вызов игнорируем), `Some(t)` — закончилась в момент
    /// `t` (повторы в течение `COOLDOWN_S` игнорируем: сервер повторяет сообщение о проверке каждые несколько секунд).
    sessions: Mutex<HashMap<String, Option<Instant>>>,
}

/// После завершённой передачи повторные сообщения о проверке для того же бота игнорируются столько секунд.
const COOLDOWN_S: u64 = 90;

impl Desk {
    pub fn load(farm_root: &Path) -> Option<Arc<Desk>> {
        let raw = std::fs::read_to_string(farm_root.join("desk.json")).ok()?;
        let cfg: DeskCfg = match serde_json::from_str(&raw) {
            Ok(c) => c,
            Err(e) => {
                warn!("desk.json: {e}");
                return None;
            }
        };
        if !cfg.enabled {
            info!("desk: выключен (enabled=false)");
            return None;
        }
        info!("desk: {} → вью-порты {}+", cfg.url, cfg.port_base);
        Some(Arc::new(Desk {
            cfg,
            log_dir: farm_root.join("desk-log"),
            active: Mutex::new(None),
            sessions: Mutex::new(HashMap::new()),
        }))
    }
}

/// Минимальный HTTP-клиент для desk-агента (plain http, JSON), без внешних зависимостей.
async fn http_json(cfg: &DeskCfg, method: &str, path: &str, body: Option<Value>) -> Result<(u16, Value)> {
    let url = url::Url::parse(&cfg.url)?;
    let host = url.host_str().context("desk url: нет хоста")?;
    let port = url.port().unwrap_or(80);
    let payload = body.map(|b| b.to_string()).unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}:{port}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        cfg.token,
        payload.len()
    );
    let fut = async {
        let mut s = TcpStream::connect((host, port)).await?;
        s.write_all(req.as_bytes()).await?;
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).await?;
        anyhow::Ok(buf)
    };
    let buf = tokio::time::timeout(Duration::from_secs(60), fut)
        .await
        .map_err(|_| anyhow!("desk {path}: таймаут"))??;
    let text = String::from_utf8_lossy(&buf);
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let code: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| anyhow!("desk {path}: плохой ответ"))?;
    Ok((code, serde_json::from_str(body).unwrap_or(Value::Null)))
}

/// Бот получил вызов на проверку: запускаем передачу управления (в фоне, не блокирует разбор сообщений).
pub fn on_staff_check(state: Arc<Mutex<OrchState>>, username: String) {
    tokio::spawn(async move {
        let trigger_only = state.lock().await.desk.as_ref().map_or(false, |d| d.cfg.trigger_only);
        if trigger_only {
            info!("desk {username}: trigger_only — настоящий вызов идёт без передачи управления");
            return;
        }
        start(state, username, true);
    });
}

fn start(state: Arc<Mutex<OrchState>>, username: String, say: bool) {
    tokio::spawn(async move {
        let desk = { state.lock().await.desk.clone() };
        let Some(desk) = desk else { return };
        // повтор того же вызова (сервер шлёт сообщение снова и снова) — игнорируем: сессия уже идёт / ждёт очереди /
        // только что закончилась
        {
            let mut m = desk.sessions.lock().await;
            match m.get(&username) {
                Some(None) => return,
                Some(Some(t)) if t.elapsed() < Duration::from_secs(COOLDOWN_S) => return,
                _ => {}
            }
            m.insert(username.clone(), None);
        }
        let res = run_session(state.clone(), desk.clone(), username.clone(), say).await;
        let handled = match &res {
            Ok(h) => *h,
            Err(e) => {
                warn!("desk {username}: {e:#}");
                false
            }
        };
        {
            let mut m = desk.sessions.lock().await;
            if handled {
                m.insert(username.clone(), Some(Instant::now())); // пауза на повторы
            } else {
                m.remove(&username); // передачи не было — следующий вызов можно обработать сразу
            }
        }
    });
}

/// При старте оркестратора: если desk-агент всё ещё держит сессию бота ЭТОЙ анархии (оркестратор перезапускали
/// посреди проверки, процесс сессии потерян), освободить его — иначе desk-хост занят до таймаута резерва и
/// следующие проверки останутся без передачи.
pub fn spawn_stale_cleanup(state: Arc<Mutex<OrchState>>) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let desk = { state.lock().await.desk.clone() };
        let Some(desk) = desk else { return };
        let Ok((200, st)) = http_json(&desk.cfg, "GET", "/status", None).await else { return };
        if st.get("state").and_then(|s| s.as_str()) == Some("idle") {
            return;
        }
        let Some(who) = st.get("username").and_then(|s| s.as_str()) else { return };
        if state.lock().await.bots.contains_key(who) && desk.active.lock().await.is_none() {
            warn!("desk: у агента висит сессия бота {who} от прежнего запуска — освобождаю");
            let _ = http_json(&desk.cfg, "POST", "/end", Some(json!({ "username": who }))).await;
        }
    });
}

/// Ручной запуск для проверки цепочки: файл `desk-trigger` в корне фермы с ником бота этого оркестратора
/// (`ник` или `ник nosay` — без реплики с AnyDesk-ID в чат). Файл удаляется сразу после прочтения.
pub fn spawn_trigger_watcher(state: Arc<Mutex<OrchState>>, farm_root: std::path::PathBuf) {
    tokio::spawn(async move {
        let path = farm_root.join("desk-trigger");
        loop {
            tokio::time::sleep(Duration::from_secs(3)).await;
            let Ok(raw) = std::fs::read_to_string(&path) else { continue };
            let mut it = raw.split_whitespace();
            let Some(nick) = it.next().map(str::to_string) else { continue };
            let say = it.next() != Some("nosay");
            let mine = { state.lock().await.bots.contains_key(&nick) };
            if !mine {
                continue; // ник чужой анархии — файл заберёт другой оркестратор
            }
            let _ = std::fs::remove_file(&path);
            info!("desk-trigger: {nick} (say={say})");
            start(state.clone(), nick, say);
        }
    });
}

/// `Ok(true)` — управление передавалось человеку; `Ok(false)`/`Err` — передачи не было.
async fn run_session(state: Arc<Mutex<OrchState>>, desk: Arc<Desk>, username: String, say: bool) -> Result<bool> {
    // одна проверка за раз (AnyDesk один): вторая ждёт очереди, пока первая не закончится (до QUEUE_WAIT_S)
    let queued_at = std::time::Instant::now();
    loop {
        {
            let mut a = desk.active.lock().await;
            if a.is_none() {
                *a = Some(username.clone());
                break;
            }
            if queued_at.elapsed() > Duration::from_secs(QUEUE_WAIT_S) {
                warn!("desk занят ботом {:?} дольше {QUEUE_WAIT_S} с — {username} без передачи управления", a.as_ref());
                drop(a);
                // бот мог быть заморожен с первого сообщения о проверке — отпускаем
                let _ = crate::send_cmd_to(&state, &username, &OrchCmd::DeskRelease).await;
                return Ok(false);
            }
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
    let res = session_inner(&state, &desk, &username, say).await;
    if !matches!(res, Ok(true)) {
        // передачи не было — снимаем заморозку, которую воркер включил по первому сообщению о проверке
        let _ = crate::send_cmd_to(&state, &username, &OrchCmd::DeskRelease).await;
    }
    // что бы ни случилось — отпускаем desk и возвращаем бота в работу
    {
        let mut g = state.lock().await;
        if let Some(rt) = g.bots.get_mut(&username) {
            rt.desk = false;
        }
    }
    *desk.active.lock().await = None;
    let (restart, alive) = {
        let g = state.lock().await;
        (g.restart_tx.clone(), g.workers.contains_key(&username))
    };
    if !alive {
        let _ = restart.send(username.clone());
    }
    info!("desk {username}: сессия закончена, бот продолжает работу");
    res
}

async fn session_inner(state: &Arc<Mutex<OrchState>>, desk: &Arc<Desk>, username: &str, say: bool) -> Result<bool> {
    let cfg = &desk.cfg;
    let idx = {
        let g = state.lock().await;
        if !g.workers.contains_key(username) {
            return Err(anyhow!("воркер {username} не запущен — передавать нечего"));
        }
        g.bot_order.iter().position(|n| n == username).unwrap_or(0)
    };
    let port = cfg.port_base + idx as u16;

    // 1. резерв AnyDesk (занят другим оркестратором — ждём очередь так же, как внутри одного)
    let queued_at = std::time::Instant::now();
    let v = loop {
        let (code, v) = http_json(cfg, "POST", "/reserve", Some(json!({ "username": username }))).await?;
        if code == 200 {
            break v;
        }
        if code == 409 && queued_at.elapsed() < Duration::from_secs(QUEUE_WAIT_S) {
            tokio::time::sleep(Duration::from_secs(4)).await;
            continue;
        }
        if code == 409 {
            warn!("desk {username}: AnyDesk занят ({v}) дольше {QUEUE_WAIT_S} с — проверка идёт без передачи управления");
            return Ok(false);
        }
        return Err(anyhow!("reserve → {code} {v}"));
    };
    let anydesk = v.get("anydesk").and_then(|x| x.as_str()).unwrap_or("").to_string();
    info!("desk {username}: резерв ok, AnyDesk {anydesk}");

    // 2. бот называет ID серверу и ждёт
    if say && !anydesk.is_empty() {
        crate::send_cmd_to(state, username, &OrchCmd::Say { text: format!("/anydesk {anydesk}") }).await.ok();
    }
    tokio::time::sleep(Duration::from_secs(cfg.say_delay_s)).await;

    // 3. папка сессии, бот на проверке, воркер поднимает порт (соединение с сервером не рвётся)
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let dir = desk.log_dir.join(format!("{username}-{stamp}"));
    std::fs::create_dir_all(&dir).ok();
    {
        let mut g = state.lock().await;
        if let Some(rt) = g.bots.get_mut(username) {
            rt.desk = true;
        }
    }
    let allow = url::Url::parse(&cfg.url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default();
    let attach = OrchCmd::DeskAttach { port, log: dir.join("server.jsonl").to_string_lossy().into_owned(), allow };
    crate::send_cmd_to(state, username, &attach).await?;
    info!("desk {username}: управление передано, бот остаётся в игре (порт {port}, логи {})", dir.display());

    let result = run_viewer_phase(state, desk, username, port).await;

    // 4. вернуть бота: логика продолжается с позиции человека; закрыть desk, забрать лог AnyDesk
    let _ = crate::send_cmd_to(state, username, &OrchCmd::DeskRelease).await;
    match http_json(cfg, "POST", "/end", Some(json!({ "username": username }))).await {
        Ok((200, v)) => {
            if let Some(t) = v.get("anydesk_log").and_then(|x| x.as_str()) {
                let _ = std::fs::write(dir.join("anydesk.log"), t);
            }
            if let Some(d) = v.get("session_dir").and_then(|x| x.as_str()) {
                info!("desk {username}: запись экрана и логи AnyDesk на desk-хосте: {d}");
                let _ = std::fs::write(dir.join("desk-host.txt"), d);
            }
        }
        other => warn!("desk {username}: /end → {other:?}"),
    }
    result.map(|_| true) // передача состоялась (даже если закончилась по таймауту/смерти воркера — это обрабатывает run_session)
}

/// Ждём, пока идёт проверка: прокси жив, воркер жив, desk-агент занят.
async fn run_viewer_phase(state: &Arc<Mutex<OrchState>>, desk: &Arc<Desk>, username: &str, port: u16) -> Result<()> {
    let cfg = &desk.cfg;
    // порт воркера должен реально слушать, иначе клиенту некуда заходить
    let mut listening = false;
    for _ in 0..20 {
        if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            listening = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    if !listening {
        return Err(anyhow!("воркер не поднял порт {port}"));
    }
    let join = http_json(cfg, "POST", "/join", Some(json!({ "host": cfg.farm_host, "port": port }))).await;
    if !matches!(join, Ok((200, _))) {
        return Err(anyhow!("join: {join:?}"));
    }
    info!("desk {username}: Minecraft на desk-хосте заходит на {}:{port}", cfg.farm_host);

    let started = std::time::Instant::now();
    let mut ticker = tokio::time::interval(Duration::from_secs(3));
    loop {
        ticker.tick().await;
        if started.elapsed() > Duration::from_secs(cfg.max_session_s) {
            warn!("desk {username}: max_session_s вышло — завершаю");
            return Ok(());
        }
        if !state.lock().await.workers.contains_key(username) {
            return Err(anyhow!("воркер {username} завершился во время проверки"));
        }
        match http_json(cfg, "GET", "/status", None).await {
            Ok((200, st))
                if st.get("state").and_then(|s| s.as_str()) == Some("idle")
                    || st.get("username").and_then(|s| s.as_str()).map_or(false, |u| u != username) =>
            {
                info!("desk {username}: desk-агент свободен или занят другим — проверка окончена");
                return Ok(());
            }
            Ok(_) => {}
            Err(e) => warn!("desk status: {e:#}"),
        }
    }
}
