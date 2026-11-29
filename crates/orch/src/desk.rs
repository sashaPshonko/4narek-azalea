//! Передача управления ботом человеку на desk-хосте (проверка читов).
//!
//! Когда воркер присылает `staff_check`:
//!   1. `POST desk/reserve` — desk-агент занимает AnyDesk под проверку и отдаёт ID;
//!   2. бот отправляет серверу `/anydesk <ID>` (так просит сообщение о проверке), ждёт пару секунд;
//!   3. логика бота **останавливается** (`BotRuntime.desk = true`, воркер убит, респавн заблокирован);
//!   4. orch поднимает `view`-прокси на порту фермы: он заходит на сервер под ником бота через его же прокси
//!      и пересылает клиенту **все** байты как есть, а пакеты окон/чата/кликов пишет в `desk-log/`;
//!   5. `POST desk/join {host, port}` — на desk-хосте Minecraft заходит на этот прокси (проверяющий по AnyDesk
//!      видит экран, подтверждение AnyDesk desk-агент принимает сам);
//!   6. пока проверка идёт, опрашиваем `GET desk/status`; когда агент вернулся в `idle` (проверяющий
//!      отключился / резерв истёк) или вышло `max_session_s` — гасим прокси, `POST desk/end`, снимаем блок и
//!      респавним бота.
//!
//! Конфиг `desk.json` в корне фермы (нет файла или `enabled: false` — передача выключена, проверка просто идёт в Go):
//! `{"enabled": true, "url": "http://31.128.44.210:7700", "token": "...", "farm_host": "45.12.75.51",
//!   "port_base": 26100, "max_session_s": 3600}`

use std::{path::Path, sync::Arc, time::Duration};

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

pub struct Desk {
    pub cfg: DeskCfg,
    log_dir: std::path::PathBuf,
    /// Ник бота, которым сейчас занят desk (одна проверка за раз — AnyDesk один).
    active: Mutex<Option<String>>,
}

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
    start(state, username, true);
}

fn start(state: Arc<Mutex<OrchState>>, username: String, say: bool) {
    tokio::spawn(async move {
        let desk = { state.lock().await.desk.clone() };
        let Some(desk) = desk else { return };
        if let Err(e) = run_session(state, desk, username.clone(), say).await {
            warn!("desk {username}: {e:#}");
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

async fn run_session(state: Arc<Mutex<OrchState>>, desk: Arc<Desk>, username: String, say: bool) -> Result<()> {
    {
        let mut a = desk.active.lock().await;
        if let Some(who) = a.as_ref() {
            warn!("desk занят ботом {who} — {username} без передачи управления");
            return Ok(());
        }
        *a = Some(username.clone());
    }
    let res = session_inner(&state, &desk, &username, say).await;
    // что бы ни случилось — отпускаем desk и возвращаем бота в работу
    {
        let mut g = state.lock().await;
        if let Some(rt) = g.bots.get_mut(&username) {
            rt.desk = false;
        }
    }
    *desk.active.lock().await = None;
    let restart = { state.lock().await.restart_tx.clone() };
    let _ = restart.send(username.clone());
    info!("desk {username}: сессия закончена, бот возвращается в работу");
    res
}

async fn session_inner(state: &Arc<Mutex<OrchState>>, desk: &Arc<Desk>, username: &str, say: bool) -> Result<()> {
    let cfg = &desk.cfg;
    // данные бота и порт
    let (password, proxy, idx) = {
        let g = state.lock().await;
        let rt = g.bots.get(username).context("нет такого бота")?;
        let idx = g.bot_order.iter().position(|n| n == username).unwrap_or(0);
        (rt.cfg.password.clone(), rt.proxy.clone(), idx)
    };
    let port = cfg.port_base + idx as u16;

    // 1. резерв AnyDesk
    let (code, v) = http_json(cfg, "POST", "/reserve", Some(json!({ "username": username }))).await?;
    if code == 409 {
        warn!("desk {username}: AnyDesk занят ({v}) — проверка идёт без передачи управления");
        return Ok(());
    }
    if code != 200 {
        return Err(anyhow!("reserve → {code} {v}"));
    }
    let anydesk = v.get("anydesk").and_then(|x| x.as_str()).unwrap_or("").to_string();
    info!("desk {username}: резерв ok, AnyDesk {anydesk}");

    // 2. бот называет ID в чате и ждёт
    if say && !anydesk.is_empty() {
        crate::send_cmd_to(state, username, &OrchCmd::Say { text: format!("/anydesk {anydesk}") }).await.ok();
    }
    tokio::time::sleep(Duration::from_secs(cfg.say_delay_s)).await;

    // 3. логика бота останавливается
    {
        let mut g = state.lock().await;
        if let Some(rt) = g.bots.get_mut(username) {
            rt.desk = true;
        }
    }
    crate::kill_worker(state, username).await;
    info!("desk {username}: логика бота остановлена, управление у человека");

    // 4. view-прокси под ником бота
    std::fs::create_dir_all(&desk.log_dir).ok();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let vcfg = view::Cfg {
        username: username.to_string(),
        password,
        host: "mc.funtime.su".into(),
        port: 25565,
        socks: (!proxy.is_empty()).then_some(proxy),
        view_addr: format!("0.0.0.0:{port}"),
        packet_log: desk.log_dir.join(format!("{username}-{stamp}.jsonl")),
        auto_login: true, // /reg + /l паролем бота, чтобы проверяющий сразу видел залогиненного бота
    };
    let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel();
    let view_task = tokio::spawn(async move {
        if let Err(e) = view::serve(vcfg, Some(ev_tx)).await {
            warn!("view: {e:#}");
        }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;

    // 5. Minecraft на desk-хосте заходит в прокси
    let join = http_json(cfg, "POST", "/join", Some(json!({ "host": cfg.farm_host, "port": port }))).await;
    if !matches!(join, Ok((200, _))) {
        view_task.abort();
        let _ = http_json(cfg, "POST", "/end", None).await;
        return Err(anyhow!("join: {join:?}"));
    }
    info!("desk {username}: Minecraft на desk-хосте заходит на {}:{port}", cfg.farm_host);

    // 6. ждём конца проверки
    let started = std::time::Instant::now();
    let mut ticker = tokio::time::interval(Duration::from_secs(3));
    loop {
        tokio::select! {
            Some(ev) = ev_rx.recv() => info!("desk {username}: view {ev:?}"),
            _ = ticker.tick() => {
                if started.elapsed() > Duration::from_secs(cfg.max_session_s) {
                    warn!("desk {username}: max_session_s вышло — завершаю");
                    break;
                }
                match http_json(cfg, "GET", "/status", None).await {
                    Ok((200, st)) if st.get("state").and_then(|s| s.as_str()) == Some("idle") => {
                        info!("desk {username}: desk-агент свободен — проверка окончена");
                        break;
                    }
                    Ok(_) => {}
                    Err(e) => warn!("desk status: {e:#}"),
                }
            }
        }
    }
    view_task.abort();
    let _ = http_json(cfg, "POST", "/end", None).await;
    Ok(())
}
