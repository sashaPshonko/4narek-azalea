//! Подключение клиента человека к ЖИВОМУ соединению бота (без перезахода на сервер).
//!
//! Как это работает:
//! * Воркер бота при старте вызывает [`install`]: перехватчик в `azalea-client` (`set_wire_tap`) пишет в [`Hub`]
//!   всё, что сервер присылает боту, в виде компактного кэша состояния (конфигурация + мир/окна/чат/табло…).
//!   Служебные и «мгновенные» пакеты (движение сущностей, звуки, частицы, keep-alive) в кэш не попадают.
//! * Команда оркестратора «передать управление» вызывает [`Hub::begin`]: поднимается TCP-порт, включается `hold`
//!   (бот перестаёт писать серверу, кроме keep-alive и подтверждений), логика бота стоит. Соединение не рвётся.
//! * Клиент человека заходит на порт: ему отдаётся вход, потом **реплей** кэша (конфигурация → мир → сущности →
//!   его текущая позиция), после чего пакеты сервера идут клиенту вживую, а пакеты клиента — серверу
//!   (через очередь в `azalea-client`, тем же зашифрованным потоком). Keep-alive и подтверждения обрабатывает
//!   бот, клиентские дубликаты отбрасываются.
//! * [`Hub::end`] снимает `hold` и возвращает последнюю позицию человека, чтобы бот продолжил с неё.
//!
//! Всё, что идёт по сессии (чат, заголовки, окна, команды, клики), пишется в JSONL — серверные логи проверки.

use std::{
    collections::HashMap,
    io::Cursor,
    path::PathBuf,
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc,
    },
    time::Duration,
};

use anyhow::{anyhow, Result};
use azalea::protocol::{
    connect::Connection,
    packets::{
        config::{ClientboundConfigPacket, ServerboundConfigPacket},
        game::{ClientboundGamePacket, ServerboundGamePacket},
        handshake::{ClientboundHandshakePacket, ServerboundHandshakePacket},
        login::{
            ClientboundLoginCompression, ClientboundLoginFinished, ClientboundLoginPacket,
            ServerboundLoginPacket,
        },
        ClientIntention, ConnectionProtocol,
    },
    read::deserialize_packet,
    write::serialize_packet,
};
use parking_lot::Mutex;
use serde_json::json;
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle};
use tracing::{info, warn};

use crate::{log_clientbound, log_serverbound, PacketLog};

/// Позиция/взгляд (для синхронизации клиента и бота).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PosRot {
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub yaw: f32,
    pub pitch: f32,
}

type RawPkt = Arc<[u8]>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Normal,
    /// Сервер отправил `StartConfiguration` — клиент уходит в конфигурацию.
    StartConfig,
    /// Сервер отправил `FinishConfiguration` — клиент вернётся в игру после своего ответа.
    FinishConfig,
}

enum Live {
    Pkt { state: ConnectionProtocol, raw: RawPkt, kind: Kind },
    /// Бот потерял соединение — закрываем клиента.
    Closed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Normal,
    Chunk,
    Entity,
}

struct Entry {
    raw: RawPkt,
    class: Class,
}

#[derive(Default)]
struct Cache {
    /// Пакеты конфигурации текущей фазы (с начала последней конфигурации).
    config: Vec<RawPkt>,
    /// Игровые пакеты в порядке прихода; `None` — вытеснено более новым по ключу.
    game: Vec<Option<Entry>>,
    keys: HashMap<String, usize>,
    chat_seq: u64,
    profile: Option<azalea::auth::game_profile::GameProfile>,
}

impl Cache {
    fn clear(&mut self) {
        self.config.clear();
        self.game.clear();
        self.keys.clear();
        self.chat_seq = 0;
    }

    fn tombstone(&mut self, key: &str) {
        if let Some(i) = self.keys.remove(key) {
            self.game[i] = None;
        }
    }

    fn tombstone_prefix(&mut self, prefix: &str) {
        let dead: Vec<String> = self.keys.keys().filter(|k| k.starts_with(prefix)).cloned().collect();
        for k in dead {
            self.tombstone(&k);
        }
    }

    fn put(&mut self, key: Option<String>, raw: RawPkt, class: Class) {
        if let Some(k) = &key {
            self.tombstone(k);
        }
        self.game.push(Some(Entry { raw, class }));
        if let Some(k) = key {
            self.keys.insert(k, self.game.len() - 1);
        }
        // вытеснения не двигают индексы, но массив растёт — иногда уплотняем
        if self.game.len() > 40_000 && self.game.iter().filter(|e| e.is_none()).count() > self.game.len() / 2 {
            self.compact();
        }
    }

    fn compact(&mut self) {
        let mut remap: HashMap<usize, usize> = HashMap::new();
        let mut out: Vec<Option<Entry>> = Vec::with_capacity(self.game.len() / 2);
        for (i, e) in self.game.drain(..).enumerate() {
            if e.is_some() {
                remap.insert(i, out.len());
                out.push(e);
            }
        }
        self.game = out;
        for v in self.keys.values_mut() {
            if let Some(n) = remap.get(v) {
                *v = *n;
            }
        }
    }

    /// Кэшируем игровой пакет. Возвращает `Kind` для живой пересылки.
    fn on_game(&mut self, raw: &RawPkt, p: &ClientboundGamePacket) -> Kind {
        use ClientboundGamePacket as P;
        match p {
            P::StartConfiguration(_) => {
                self.clear();
                return Kind::StartConfig;
            }
            // служебное / мгновенное: в кэш не кладём
            P::KeepAlive(_) | P::Ping(_) | P::PongResponse(_) | P::BundleDelimiter(_) | P::ChunkBatchStart(_)
            | P::ChunkBatchFinished(_) | P::MoveEntityPos(_) | P::MoveEntityPosRot(_) | P::MoveEntityRot(_)
            | P::RotateHead(_) | P::EntityPositionSync(_) | P::TeleportEntity(_) | P::SetEntityMotion(_)
            | P::Animate(_) | P::HurtAnimation(_) | P::DamageEvent(_) | P::SoundEntity(_) | P::Sound(_)
            | P::StopSound(_) | P::LevelEvent(_) | P::LevelParticles(_) | P::BlockDestruction(_)
            | P::BlockEvent(_) | P::BlockChangedAck(_) | P::TakeItemEntity(_) | P::EntityEvent(_)
            | P::SetEntityData(_) | P::SetEquipment(_) | P::SetPassengers(_) | P::SetEntityLink(_)
            | P::UpdateAttributes(_) | P::UpdateMobEffect(_) | P::RemoveMobEffect(_) | P::PlayerPosition(_)
            | P::PlayerRotation(_) | P::SetCamera(_) | P::BlockUpdate(_) | P::SectionBlocksUpdate(_)
            | P::BlockEntityData(_) | P::ChunksBiomes(_) | P::CookieRequest(_) | P::StoreCookie(_)
            | P::Transfer(_) | P::Disconnect(_) | P::CommandSuggestions(_) | P::MapItemData(_)
            | P::SelectAdvancementsTab(_) | P::Explode(_) | P::PlayerCombatEnd(_) | P::PlayerCombatEnter(_)
            | P::PlayerCombatKill(_) | P::MoveVehicle(_) | P::OpenSignEditor(_) | P::OpenBook(_) => {}
            P::Respawn(_) => {
                // новый мир: прежние чанки/сущности недействительны
                self.tombstone_prefix("c:");
                self.tombstone_prefix("l:");
                self.tombstone_prefix("e:");
                self.put(None, raw.clone(), Class::Normal);
            }
            P::LevelChunkWithLight(c) => self.put(Some(format!("c:{}:{}", c.x, c.z)), raw.clone(), Class::Chunk),
            P::LightUpdate(l) => self.put(Some(format!("l:{}:{}", l.x, l.z)), raw.clone(), Class::Chunk),
            P::ForgetLevelChunk(f) => {
                self.tombstone(&format!("c:{}:{}", f.pos.x, f.pos.z));
                self.tombstone(&format!("l:{}:{}", f.pos.x, f.pos.z));
            }
            P::AddEntity(e) => self.put(Some(format!("e:{}", e.id)), raw.clone(), Class::Entity),
            P::RemoveEntities(r) => {
                for id in &r.entity_ids {
                    self.tombstone(&format!("e:{id}"));
                }
            }
            P::SetTime(_) => self.put(Some("time".into()), raw.clone(), Class::Normal),
            P::SetHealth(_) => self.put(Some("health".into()), raw.clone(), Class::Normal),
            P::SetExperience(_) => self.put(Some("xp".into()), raw.clone(), Class::Normal),
            P::SetHeldSlot(_) => self.put(Some("held".into()), raw.clone(), Class::Normal),
            P::SetChunkCacheCenter(_) => self.put(Some("ccenter".into()), raw.clone(), Class::Normal),
            P::SetChunkCacheRadius(_) => self.put(Some("cradius".into()), raw.clone(), Class::Normal),
            P::SetSimulationDistance(_) => self.put(Some("simdist".into()), raw.clone(), Class::Normal),
            P::SetDefaultSpawnPosition(_) => self.put(Some("spawn".into()), raw.clone(), Class::Normal),
            P::InitializeBorder(_) => self.put(Some("border".into()), raw.clone(), Class::Normal),
            P::PlayerAbilities(_) => self.put(Some("abilities".into()), raw.clone(), Class::Normal),
            P::ChangeDifficulty(_) => self.put(Some("difficulty".into()), raw.clone(), Class::Normal),
            P::ServerData(_) => self.put(Some("serverdata".into()), raw.clone(), Class::Normal),
            P::SetCursorItem(_) => self.put(Some("cursor".into()), raw.clone(), Class::Normal),
            P::TabList(_) => self.put(Some("tablist".into()), raw.clone(), Class::Normal),
            P::Commands(_) => self.put(Some("commands".into()), raw.clone(), Class::Normal),
            P::UpdateRecipes(_) => self.put(Some("recipes".into()), raw.clone(), Class::Normal),
            P::UpdateTags(_) => self.put(Some("tags".into()), raw.clone(), Class::Normal),
            P::ServerLinks(_) => self.put(Some("links".into()), raw.clone(), Class::Normal),
            P::ContainerSetContent(c) => {
                for n in 0..64 {
                    self.tombstone(&format!("w{}s{}", c.container_id, n));
                }
                self.put(Some(format!("w{}c", c.container_id)), raw.clone(), Class::Normal);
            }
            P::ContainerSetSlot(s) => {
                self.put(Some(format!("w{}s{}", s.container_id, s.slot)), raw.clone(), Class::Normal)
            }
            P::SetPlayerInventory(s) => self.put(Some(format!("inv{}", s.slot)), raw.clone(), Class::Normal),
            P::OpenScreen(_) => self.put(Some("screen".into()), raw.clone(), Class::Normal),
            P::ContainerClose(_) => self.tombstone("screen"),
            P::SystemChat(_) | P::PlayerChat(_) | P::DisguisedChat(_) => {
                self.chat_seq += 1;
                let seq = self.chat_seq;
                self.put(Some(format!("chat:{seq}")), raw.clone(), Class::Normal);
                if seq > 100 {
                    self.tombstone(&format!("chat:{}", seq - 100));
                }
            }
            // остальное (Login, PlayerInfo*, Boss, табло, команды-плагины…) — по порядку
            _ => self.put(None, raw.clone(), Class::Normal),
        }
        Kind::Normal
    }
}

struct Viewer {
    tx: mpsc::UnboundedSender<Live>,
}

struct Inner {
    cache: Cache,
    viewer: Option<Viewer>,
    log: Option<PacketLog>,
    /// Последняя позиция клиента человека (из его пакетов движения).
    last_pos: Option<PosRot>,
}

/// Общее состояние: кэш входящих пакетов + текущий клиент человека.
pub struct Hub {
    inner: Mutex<Inner>,
    task: Mutex<Option<JoinHandle<()>>>,
}

static HUB: std::sync::OnceLock<Arc<Hub>> = std::sync::OnceLock::new();

/// Ставит перехватчик пакетов и возвращает общий [`Hub`] (повторный вызов возвращает тот же).
pub fn install() -> Arc<Hub> {
    HUB.get_or_init(|| {
        let hub = Arc::new(Hub {
            inner: Mutex::new(Inner { cache: Cache::default(), viewer: None, log: None, last_pos: None }),
            task: Mutex::new(None),
        });
        let h = hub.clone();
        azalea_client::connection::set_wire_tap(Some(Box::new(move |state, raw, game| {
            h.on_wire(state, raw, game)
        })));
        hub
    })
    .clone()
}

impl Hub {
    fn on_wire(&self, state: ConnectionProtocol, raw: &[u8], game: Option<&ClientboundGamePacket>) {
        let raw: RawPkt = Arc::from(raw);
        let mut g = self.inner.lock();
        let kind = match state {
            ConnectionProtocol::Login => {
                // новое соединение: прежний кэш недействителен
                if let Ok(ClientboundLoginPacket::LoginFinished(p)) =
                    deserialize_packet::<ClientboundLoginPacket>(&mut Cursor::new(&raw[..]))
                {
                    g.cache.clear();
                    g.cache.profile = Some(p.game_profile);
                }
                return;
            }
            ConnectionProtocol::Configuration => {
                match deserialize_packet::<ClientboundConfigPacket>(&mut Cursor::new(&raw[..])) {
                    Ok(ClientboundConfigPacket::KeepAlive(_))
                    | Ok(ClientboundConfigPacket::Ping(_))
                    | Ok(ClientboundConfigPacket::CookieRequest(_))
                    | Ok(ClientboundConfigPacket::Disconnect(_)) => return,
                    Ok(ClientboundConfigPacket::FinishConfiguration(_)) => {
                        g.cache.config.push(raw.clone());
                        Kind::FinishConfig
                    }
                    _ => {
                        g.cache.config.push(raw.clone());
                        Kind::Normal
                    }
                }
            }
            ConnectionProtocol::Game => {
                let Some(p) = game else { return };
                if let Some(log) = &g.log {
                    log_clientbound(log, p);
                }
                if matches!(p, ClientboundGamePacket::Disconnect(_)) {
                    if let Some(v) = &g.viewer {
                        let _ = v.tx.send(Live::Pkt { state, raw: raw.clone(), kind: Kind::Normal });
                    }
                    return;
                }
                let kind = g.cache.on_game(&raw, p);
                // keep-alive / ping бот обрабатывает сам — клиенту их не пересылаем
                if matches!(
                    p,
                    ClientboundGamePacket::KeepAlive(_) | ClientboundGamePacket::Ping(_) | ClientboundGamePacket::PongResponse(_)
                ) {
                    return;
                }
                kind
            }
            ConnectionProtocol::Handshake | ConnectionProtocol::Status => return,
        };
        if let Some(v) = &g.viewer {
            let _ = v.tx.send(Live::Pkt { state, raw, kind });
        }
    }

    /// Бот потерял соединение с сервером: оборвать клиента и закрыть порт (клиент за мёртвым ботом не заходит —
    /// показывать нечего, а кэш уже устарел). Пауза логики (`hold`) снимет оркестратор.
    pub fn on_bot_disconnected(&self) {
        if let Some(t) = self.task.lock().take() {
            t.abort();
        }
        let mut g = self.inner.lock();
        if let Some(v) = g.viewer.take() {
            let _ = v.tx.send(Live::Closed);
        }
        g.cache.clear();
        g.cache.profile = None;
        if let Some(l) = &g.log {
            l.write("sys", "bot_disconnected", json!({}));
        }
    }

    /// Передать управление: слушаем `addr`, логика бота молчит (hold). Лог сессии — в `log_path`.
    /// `pos` — откуда взять текущую позицию бота (для клиента при входе).
    pub fn begin(
        self: &Arc<Self>,
        addr: String,
        log_path: PathBuf,
        username: String,
        pos: Arc<dyn Fn() -> Option<PosRot> + Send + Sync>,
        allow: Option<String>,
    ) -> Result<()> {
        let log = PacketLog::open(&log_path)?;
        {
            let mut g = self.inner.lock();
            g.log = Some(log.clone());
            g.last_pos = None;
        }
        log.write("sys", "desk_begin", json!({ "bot": username }));
        azalea_client::connection::set_hold(true);
        let hub = self.clone();
        let task = tokio::spawn(async move {
            if let Err(e) = hub.serve(addr, log, username, pos, allow).await {
                warn!("attach: {e:#}");
            }
        });
        if let Some(old) = self.task.lock().replace(task) {
            old.abort();
        }
        Ok(())
    }

    /// Вернуть управление боту. Отдаёт последнюю позицию человека (если он двигался).
    pub fn end(&self) -> Option<PosRot> {
        if let Some(t) = self.task.lock().take() {
            t.abort();
        }
        let (pos, log) = {
            let mut g = self.inner.lock();
            if let Some(v) = g.viewer.take() {
                let _ = v.tx.send(Live::Closed);
            }
            (g.last_pos.take(), g.log.take())
        };
        if let Some(l) = log {
            l.write("sys", "desk_end", json!({}));
        }
        azalea_client::connection::set_hold(false);
        pos
    }

    async fn serve(
        self: Arc<Self>,
        addr: String,
        log: PacketLog,
        username: String,
        pos: Arc<dyn Fn() -> Option<PosRot> + Send + Sync>,
        allow: Option<String>,
    ) -> Result<()> {
        let listener = TcpListener::bind(&addr).await?;
        info!("attach: слушаю {addr} (бот {username} остаётся в игре, hold включён)");
        let mut sessions: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
        loop {
            let (stream, peer) = listener.accept().await?;
            if let Some(ip) = &allow {
                if peer.ip().to_string() != *ip {
                    warn!("attach: чужой адрес {peer} отклонён (разрешён только {ip})");
                    log.write("sys", "rejected_peer", json!({ "peer": peer.to_string() }));
                    continue;
                }
            }
            if !sessions.is_empty() {
                sessions.abort_all();
                while sessions.join_next().await.is_some() {}
                self.inner.lock().viewer = None;
            }
            let (hub, log, pos, name) = (self.clone(), log.clone(), pos.clone(), username.clone());
            sessions.spawn(async move {
                if let Err(e) = hub.handle_viewer(stream, log.clone(), name, pos).await {
                    warn!("клиент {peer}: {e:#}");
                    log.write("sys", "viewer_error", json!({ "error": format!("{e:#}") }));
                }
                hub.inner.lock().viewer = None;
                log.write("sys", "viewer_left", json!({}));
            });
        }
    }

    async fn handle_viewer(
        self: &Arc<Self>,
        stream: tokio::net::TcpStream,
        log: PacketLog,
        username: String,
        pos: Arc<dyn Fn() -> Option<PosRot> + Send + Sync>,
    ) -> Result<()> {
        let _ = stream.set_nodelay(true);
        let mut client = Connection::<ServerboundHandshakePacket, ClientboundHandshakePacket>::wrap(stream);
        let ServerboundHandshakePacket::Intention(intent) =
            client.read().await.map_err(|e| anyhow!("handshake: {e}"))?;
        if intent.intention != ClientIntention::Login {
            return Ok(());
        }
        let mut client = client.login();
        let ServerboundLoginPacket::Hello(hello) = client.read().await.map_err(|e| anyhow!("login hello: {e}"))?
        else {
            return Err(anyhow!("ожидал Hello"));
        };

        let (profile, have_config) = {
            let g = self.inner.lock();
            (g.cache.profile.clone(), !g.cache.config.is_empty())
        };
        let Some(profile) = profile.filter(|_| have_config) else {
            return Err(anyhow!("бот ещё не в игре — нечего показывать"));
        };
        info!("клиент {} подключается к боту {}", hello.name, username);
        log.write("sys", "viewer_join", json!({ "client": hello.name, "bot": username }));

        client.write(ClientboundLoginCompression { compression_threshold: 256 }).await?;
        client.set_compression_threshold(256);
        client.write(ClientboundLoginFinished { game_profile: profile }).await?;
        loop {
            if let ServerboundLoginPacket::LoginAcknowledged(_) =
                client.read().await.map_err(|e| anyhow!("ждал LoginAcknowledged: {e}"))?
            {
                break;
            }
        }
        let (mut c_r, mut c_w) = client.config().into_split_raw();

        // снимок кэша и регистрация живого канала — под одним замком, чтобы ничего не потерять
        let (config, game, mut rx, bot_pos) = {
            let mut g = self.inner.lock();
            let config: Vec<RawPkt> = g.cache.config.clone();
            let mut a = Vec::new();
            let mut b = Vec::new();
            let mut c = Vec::new();
            for e in g.cache.game.iter().flatten() {
                match e.class {
                    Class::Normal => a.push(e.raw.clone()),
                    Class::Chunk => b.push(e.raw.clone()),
                    Class::Entity => c.push(e.raw.clone()),
                }
            }
            let (tx, rx) = mpsc::unbounded_channel();
            g.viewer = Some(Viewer { tx });
            drop(g);
            a.extend(b);
            a.extend(c);
            (config, a, rx, pos())
        };

        // --- конфигурация ---
        for raw in &config {
            c_w.write(raw).await.map_err(|e| anyhow!("реплей конфигурации: {e}"))?;
        }
        tokio::time::timeout(Duration::from_secs(90), async {
            loop {
                let raw = c_r.read().await.map_err(|e| anyhow!("клиент в конфигурации: {e}"))?;
                if let Ok(ServerboundConfigPacket::FinishConfiguration(_)) =
                    deserialize_packet::<ServerboundConfigPacket>(&mut Cursor::new(&raw[..]))
                {
                    return anyhow::Ok(());
                }
            }
        })
        .await
        .map_err(|_| anyhow!("клиент не завершил конфигурацию за 90 с"))??;

        // --- игра: реплей состояния ---
        for raw in &game {
            c_w.write(raw).await.map_err(|e| anyhow!("реплей мира: {e}"))?;
        }
        if let Some(p) = bot_pos {
            use azalea::protocol::common::movements::{PositionMoveRotation, RelativeMovements};
            let tp = azalea::protocol::packets::game::ClientboundPlayerPosition {
                id: 900_000 + (rand_u32() % 90_000),
                change: PositionMoveRotation {
                    pos: azalea::Vec3::new(p.x, p.y, p.z),
                    delta: azalea::Vec3::new(0.0, 0.0, 0.0),
                    look_direction: azalea::entity::LookDirection::new(p.yaw, p.pitch),
                },
                relative: RelativeMovements::default(),
            };
            if let Ok(bytes) = serialize_packet(&ClientboundGamePacket::PlayerPosition(tp)) {
                c_w.write(&bytes).await.map_err(|e| anyhow!("позиция: {e}"))?;
            }
            self.inner.lock().last_pos = Some(p);
        }
        log.write("sys", "viewer_in_game", json!({ "replayed": game.len() }));
        info!("клиент в игре (реплей {} пакетов), дальше вживую", game.len());

        // состояние клиента: 0 = игра, 1 = конфигурация (ждём его FinishConfiguration)
        let client_cfg = Arc::new(AtomicU8::new(0));
        let hub = self.clone();
        let cc = client_cfg.clone();
        let log_sb = log.clone();

        let down = async {
            while let Some(live) = rx.recv().await {
                match live {
                    Live::Closed => break,
                    Live::Pkt { kind, raw, .. } => {
                        if kind == Kind::StartConfig {
                            cc.store(1, Ordering::SeqCst);
                        }
                        if c_w.write(&raw).await.is_err() {
                            break;
                        }
                    }
                }
            }
            anyhow::Ok(())
        };
        let up = async {
            loop {
                let raw = c_r.read().await.map_err(|e| anyhow!("клиент закрыл соединение: {e}"))?;
                if cc.load(Ordering::SeqCst) == 1 {
                    // клиент в конфигурации: его пакеты серверу не нужны, ждём только завершение
                    if let Ok(ServerboundConfigPacket::FinishConfiguration(_)) =
                        deserialize_packet::<ServerboundConfigPacket>(&mut Cursor::new(&raw[..]))
                    {
                        cc.store(0, Ordering::SeqCst);
                    }
                    continue;
                }
                let Ok(p) = deserialize_packet::<ServerboundGamePacket>(&mut Cursor::new(&raw[..])) else {
                    continue;
                };
                log_serverbound(&log_sb, &p);
                match &p {
                    // эти ответы шлёт бот сам — дубль сервер посчитает ошибкой
                    ServerboundGamePacket::KeepAlive(_)
                    | ServerboundGamePacket::Pong(_)
                    | ServerboundGamePacket::AcceptTeleportation(_)
                    | ServerboundGamePacket::ChunkBatchReceived(_)
                    | ServerboundGamePacket::ClientTickEnd(_)
                    | ServerboundGamePacket::PlayerLoaded(_)
                    | ServerboundGamePacket::ChatSessionUpdate(_)
                    | ServerboundGamePacket::ConfigurationAcknowledged(_) => continue,
                    ServerboundGamePacket::MovePlayerPos(m) => {
                        let mut g = hub.inner.lock();
                        let (yaw, pitch) = g.last_pos.map(|p| (p.yaw, p.pitch)).unwrap_or((0.0, 0.0));
                        g.last_pos = Some(PosRot { x: m.pos.x, y: m.pos.y, z: m.pos.z, yaw, pitch });
                    }
                    ServerboundGamePacket::MovePlayerPosRot(m) => {
                        hub.inner.lock().last_pos = Some(PosRot {
                            x: m.pos.x,
                            y: m.pos.y,
                            z: m.pos.z,
                            yaw: m.look_direction.y_rot(),
                            pitch: m.look_direction.x_rot(),
                        });
                    }
                    ServerboundGamePacket::MovePlayerRot(m) => {
                        let mut g = hub.inner.lock();
                        if let Some(p) = g.last_pos.as_mut() {
                            p.yaw = m.look_direction.y_rot();
                            p.pitch = m.look_direction.x_rot();
                        }
                    }
                    _ => {}
                }
                azalea_client::connection::queue_serverbound_raw(raw.to_vec().into_boxed_slice());
            }
            #[allow(unreachable_code)]
            anyhow::Ok(())
        };
        tokio::select! {
            r = down => r,
            r = up => r,
        }
    }
}

fn rand_u32() -> u32 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(1)
}
