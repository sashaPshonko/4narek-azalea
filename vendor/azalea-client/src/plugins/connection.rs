use std::{
    fmt::Debug,
    io::Cursor,
    mem,
    sync::{
        Arc,
        atomic::{self, AtomicBool},
    },
};

use azalea_crypto::Aes128CfbEnc;
use azalea_protocol::{
    connect::{RawReadConnection, RawWriteConnection},
    packets::{
        ConnectionProtocol, Packet, ProtocolPacket, config::ClientboundConfigPacket,
        game::ClientboundGamePacket, login::ClientboundLoginPacket,
    },
    read::{ReadPacketError, deserialize_packet},
    write::serialize_packet,
};
use bevy_app::prelude::*;
use bevy_ecs::prelude::*;
use bevy_tasks::{IoTaskPool, futures_lite::future};
use thiserror::Error;
use tokio::{
    io::AsyncWriteExt,
    net::tcp::OwnedWriteHalf,
    sync::mpsc::{self},
};
use tracing::{debug, error, info, trace};

use super::packet::{
    config::ReceiveConfigPacketEvent, game::ReceiveGamePacketEvent, login::ReceiveLoginPacketEvent,
};
use crate::packet::{config, game, login};

pub struct ConnectionPlugin;
impl Plugin for ConnectionPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(PreUpdate, (read_packets, poll_all_writer_tasks).chain());
    }
}

/// (Локальная правка) Момент (unix, мс), когда с сокета пришёл последний пакет — в любом состоянии
/// (логин, конфигурация, игра). Нужен боту, чтобы понять, что TCP умер, не опираясь на игровые события.
pub static LAST_WIRE_RX_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Unix-время последнего принятого с сокета пакета, мс (0 — ещё ничего не приходило).
pub fn last_wire_rx_ms() -> u64 {
    LAST_WIRE_RX_MS.load(std::sync::atomic::Ordering::Relaxed)
}

fn mark_wire_rx() {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    LAST_WIRE_RX_MS.store(ms, std::sync::atomic::Ordering::Relaxed);
}

// ============================================================================
// (Локальная правка) Передача соединения человеку на время проверки читов (crate `view`, модуль `attach`).
//
// * `set_wire_tap` — вызывается на КАЖДЫЙ принятый с сокета пакет (после разбора): состояние протокола,
//   сырые байты (без длины/сжатия: id + тело) и разобранный игровой пакет (только в Game).
// * `set_hold(true)` — «логика бота молчит»: всё, что бот пишет серверу, отбрасывается, кроме служебных
//   ответов (keep-alive, pong, подтверждение телепорта, чанков, ресурспака, конфигурации). Соединение при этом
//   НЕ рвётся.
// * `queue_serverbound_raw` — пакеты, которые клиент человека хочет отправить серверу. Пишутся тем же
//   шифрованным потоком (порядок байтов сохраняется) в начале каждого тика, мимо фильтра `hold`.
// ============================================================================

/// Колбэк на входящий пакет: (состояние, сырой пакет, игровой пакет если состояние Game).
pub type WireTap =
    Box<dyn Fn(ConnectionProtocol, &[u8], Option<&ClientboundGamePacket>) + Send + Sync>;

static WIRE_TAP: std::sync::OnceLock<std::sync::Mutex<Option<WireTap>>> = std::sync::OnceLock::new();
static HOLD: AtomicBool = AtomicBool::new(false);
static SERVERBOUND_QUEUE: std::sync::Mutex<Vec<Box<[u8]>>> = std::sync::Mutex::new(Vec::new());

/// Устанавливает (или снимает, `None`) перехватчик входящих пакетов.
pub fn set_wire_tap(tap: Option<WireTap>) {
    let cell = WIRE_TAP.get_or_init(|| std::sync::Mutex::new(None));
    *cell.lock().unwrap() = tap;
}

fn call_wire_tap(state: ConnectionProtocol, raw: &[u8], game: Option<&ClientboundGamePacket>) {
    if let Some(cell) = WIRE_TAP.get() {
        if let Some(tap) = cell.lock().unwrap().as_ref() {
            tap(state, raw, game);
        }
    }
}

/// `true` — бот не пишет серверу (кроме служебных ответов), см. выше.
pub fn set_hold(on: bool) {
    HOLD.store(on, atomic::Ordering::SeqCst);
}

/// Игрок сидит на сущности (SetPassengers): ванильный клиент в это время не шлёт MovePlayer*. Включает режим spooky.
static SUPPRESS_MOVE: AtomicBool = AtomicBool::new(false);
pub fn set_suppress_move(on: bool) {
    SUPPRESS_MOVE.store(on, atomic::Ordering::SeqCst);
}

pub fn is_hold() -> bool {
    HOLD.load(atomic::Ordering::SeqCst)
}

/// Положить сырой серверный пакет (id + тело) от клиента человека в очередь на отправку.
pub fn queue_serverbound_raw(raw: Box<[u8]>) {
    SERVERBOUND_QUEUE.lock().unwrap().push(raw);
}

/// Служебные пакеты, которые бот обязан отправлять даже во время `hold` (иначе сервер выкинет).
fn hold_allows(debug_repr: &str) -> bool {
    // ответ на проверку читов: «/anydesk <цифры>» / «/rustdesk <цифры>» бот отправляет и при заморозке логики
    if debug_repr.starts_with("ChatCommand")
        && (debug_repr.contains("command: \"anydesk ") || debug_repr.contains("command: \"rustdesk "))
    {
        return true;
    }
    const ALLOW: [&str; 10] = [
        "KeepAlive",
        "Pong",
        "AcceptTeleportation",
        "ChunkBatchReceived",
        "ResourcePack",
        "ConfigurationAcknowledged",
        "FinishConfiguration",
        "SelectKnownPacks",
        "CookieResponse",
        "LoginAcknowledged",
    ];
    ALLOW.iter().any(|a| debug_repr.starts_with(a))
}

pub fn read_packets(ecs: &mut World) {
    // пакеты клиента человека → серверу (мимо фильтра hold)
    {
        let batch: Vec<Box<[u8]>> = std::mem::take(&mut *SERVERBOUND_QUEUE.lock().unwrap());
        if !batch.is_empty() {
            let mut q = ecs.query::<&mut RawConnection>();
            for mut conn in q.iter_mut(ecs) {
                if let Some(net) = conn.network.as_mut() {
                    for raw in &batch {
                        let _ = net.write_raw(raw);
                    }
                }
            }
        }
    }

    let mut entity_and_conn_query = ecs.query::<(Entity, &mut RawConnection)>();
    let mut conn_query = ecs.query::<&mut RawConnection>();

    let mut entities_handling_packets = Vec::new();
    let mut entities_with_injected_packets = Vec::new();
    for (entity, mut raw_conn) in entity_and_conn_query.iter_mut(ecs) {
        if !raw_conn.injected_clientbound_packets.is_empty() {
            entities_with_injected_packets.push((
                entity,
                mem::take(&mut raw_conn.injected_clientbound_packets),
            ));
        }

        if raw_conn.network.is_none() {
            // no network connection, don't bother with the normal packet handling
            continue;
        }

        entities_handling_packets.push(entity);
    }

    let mut queued_packet_events = QueuedPacketEvents::default();

    // handle injected packets, see the comment on
    // RawConnection::injected_clientbound_packets for more info
    for (entity, raw_packets) in entities_with_injected_packets {
        for raw_packet in raw_packets {
            let conn = conn_query.get(ecs, entity).unwrap();
            let state = conn.state;

            trace!("Received injected packet with bytes: {raw_packet:?}");
            if let Err(e) =
                handle_raw_packet(ecs, &raw_packet, entity, state, &mut queued_packet_events)
            {
                error!("Error reading injected packet: {e}");
            }
        }
    }

    for entity in entities_handling_packets {
        loop {
            let mut conn = conn_query.get_mut(ecs, entity).unwrap();
            let net_conn = conn.net_conn().unwrap();
            let read_res = net_conn.reader.try_read();
            let state = conn.state;
            match read_res {
                Ok(Some(raw_packet)) => {
                    mark_wire_rx();
                    let raw_packet = Arc::<[u8]>::from(raw_packet);
                    if let Err(e) = handle_raw_packet(
                        ecs,
                        &raw_packet,
                        entity,
                        state,
                        &mut queued_packet_events,
                    ) {
                        error!("Error reading packet: {e}");
                    }
                }
                Ok(None) => {
                    // no packets available
                    break;
                }
                Err(err) => {
                    log_for_error(&err);

                    if matches!(
                        &*err,
                        ReadPacketError::IoError { .. } | ReadPacketError::ConnectionClosed
                    ) {
                        info!("Server closed connection");
                        // ungraceful disconnect :(
                        conn.network = None;
                        // setting this will make us send a DisconnectEvent
                        conn.is_alive = false;
                    }

                    break;
                }
            }
        }
    }

    queued_packet_events.write_messages(ecs);
}

fn poll_all_writer_tasks(mut conn_query: Query<&mut RawConnection>) {
    for mut conn in conn_query.iter_mut() {
        if let Some(net_conn) = &mut conn.network {
            // this needs to be done at some point every update to make sure packets are
            // actually sent to the network

            if net_conn.poll_writer().is_some() {
                // means the writer task ended
                conn.network = None;
                conn.is_alive = false;
            }
        }
    }
}

#[derive(Default)]
pub struct QueuedPacketEvents {
    login: Vec<ReceiveLoginPacketEvent>,
    config: Vec<ReceiveConfigPacketEvent>,
    game: Vec<ReceiveGamePacketEvent>,
}
impl QueuedPacketEvents {
    fn write_messages(&mut self, ecs: &mut World) {
        ecs.write_message_batch(self.login.drain(..));
        ecs.write_message_batch(self.config.drain(..));
        ecs.write_message_batch(self.game.drain(..));
    }
}

fn log_for_error(error: &ReadPacketError) {
    if !matches!(*error, ReadPacketError::ConnectionClosed) {
        error!("Error reading packet from Client: {error:?}");
    }
}

/// The client's connection to the server.
#[derive(Component)]
pub struct RawConnection {
    /// The network connection to the server.
    ///
    /// This isn't guaranteed to be present, for example during the main packet
    /// handlers or at all times during tests.
    ///
    /// You shouldn't rely on this. Instead, use the events for sending packets
    /// like [`SendGamePacketEvent`](crate::packet::game::SendGamePacketEvent) /
    /// [`SendConfigPacketEvent`](crate::packet::config::SendConfigPacketEvent)
    /// / [`SendLoginPacketEvent`](crate::packet::login::SendLoginPacketEvent).
    ///
    /// To check if we haven't disconnected from the server, use
    /// [`Self::is_alive`].
    pub(crate) network: Option<NetworkConnection>,
    pub state: ConnectionProtocol,
    pub(crate) is_alive: bool,

    /// This exists for internal testing purposes and probably shouldn't be used
    /// for normal bots.
    ///
    /// It's basically a way to make our client think it received a packet from
    /// the server without needing to interact with the network.
    pub injected_clientbound_packets: Vec<Box<[u8]>>,
}
impl RawConnection {
    pub fn new(
        reader: RawReadConnection,
        writer: RawWriteConnection,
        state: ConnectionProtocol,
    ) -> Self {
        let task_pool = IoTaskPool::get();

        let (network_packet_writer_tx, network_packet_writer_rx) =
            mpsc::unbounded_channel::<Box<[u8]>>();

        let writer_task =
            task_pool.spawn(write_task(network_packet_writer_rx, writer.write_stream));

        let mut conn = Self::new_networkless(state);
        conn.network = Some(NetworkConnection {
            reader,
            enc_cipher: writer.enc_cipher,
            network_packet_writer_tx,
            writer_task,
        });

        conn
    }

    pub fn new_networkless(state: ConnectionProtocol) -> Self {
        Self {
            network: None,
            state,
            is_alive: true,
            injected_clientbound_packets: Vec::new(),
        }
    }

    pub fn is_alive(&self) -> bool {
        self.is_alive
    }

    /// Write a packet to the server without emitting any events.
    ///
    /// This is called by the handlers for [`SendGamePacketEvent`],
    /// [`SendConfigPacketEvent`], and [`SendLoginPacketEvent`].
    ///
    /// [`SendGamePacketEvent`]: crate::packet::game::SendGamePacketEvent
    /// [`SendConfigPacketEvent`]: crate::packet::config::SendConfigPacketEvent
    /// [`SendLoginPacketEvent`]: crate::packet::login::SendLoginPacketEvent
    pub fn write<P: ProtocolPacket + Debug>(
        &mut self,
        packet: impl Packet<P>,
    ) -> Result<(), WritePacketError> {
        if let Some(network) = &mut self.network {
            network.write(packet)?;
        } else {
            static WARNED: AtomicBool = AtomicBool::new(false);
            if !WARNED.swap(true, atomic::Ordering::Relaxed) {
                debug!(
                    "tried to write packet to the network but there is no NetworkConnection. if you're trying to send a packet from the handler function, use self.write instead"
                );
            }
        }
        Ok(())
    }

    pub fn net_conn(&mut self) -> Option<&mut NetworkConnection> {
        self.network.as_mut()
    }
}

pub fn handle_raw_packet(
    ecs: &mut World,
    raw_packet: &[u8],
    entity: Entity,
    state: ConnectionProtocol,
    queued_packet_events: &mut QueuedPacketEvents,
) -> Result<(), Box<ReadPacketError>> {
    let stream = &mut Cursor::new(raw_packet);
    match state {
        ConnectionProtocol::Handshake => {
            unreachable!()
        }
        ConnectionProtocol::Game => {
            let packet = Arc::new(deserialize_packet::<ClientboundGamePacket>(stream)?);
            trace!("Packet: {packet:?}");
            call_wire_tap(state, raw_packet, Some(packet.as_ref()));
            game::process_packet(ecs, entity, packet.as_ref());
            queued_packet_events
                .game
                .push(ReceiveGamePacketEvent { entity, packet });
        }
        ConnectionProtocol::Status => {
            unreachable!()
        }
        ConnectionProtocol::Login => {
            let packet = Arc::new(deserialize_packet::<ClientboundLoginPacket>(stream)?);
            trace!("Packet: {packet:?}");
            call_wire_tap(state, raw_packet, None);
            login::process_packet(ecs, entity, &packet);
            queued_packet_events
                .login
                .push(ReceiveLoginPacketEvent { entity, packet });
        }
        ConnectionProtocol::Configuration => {
            let packet = Arc::new(deserialize_packet::<ClientboundConfigPacket>(stream)?);
            trace!("Packet: {packet:?}");
            call_wire_tap(state, raw_packet, None);
            config::process_packet(ecs, entity, &packet);
            queued_packet_events
                .config
                .push(ReceiveConfigPacketEvent { entity, packet });
        }
    };

    Ok(())
}

pub struct NetworkConnection {
    reader: RawReadConnection,
    // compression threshold is in the RawReadConnection
    pub enc_cipher: Option<Aes128CfbEnc>,

    pub writer_task: bevy_tasks::Task<()>,
    /// A queue of raw TCP packets to send.
    ///
    /// These will not be modified further, they should already be serialized
    /// and compressed and encrypted before being added here.
    network_packet_writer_tx: mpsc::UnboundedSender<Box<[u8]>>,
}
impl NetworkConnection {
    pub fn write<P: ProtocolPacket + Debug>(
        &mut self,
        packet: impl Packet<P>,
    ) -> Result<(), WritePacketError> {
        let packet = packet.into_variant();
        static SB_TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *SB_TRACE.get_or_init(|| std::env::var_os("AZALEA_TRACE_SB").is_some()) {
            let mut d = format!("{packet:?}");
            d.truncate(220);
            let drop = SUPPRESS_MOVE.load(atomic::Ordering::SeqCst) && d.starts_with("MovePlayer");
            println!("SB{} {:>7.3} {d}", if drop { "-DROP" } else { "" }, {
                static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
                T0.get_or_init(std::time::Instant::now).elapsed().as_secs_f64()
            });
        }
        if SUPPRESS_MOVE.load(atomic::Ordering::SeqCst) {
            let d = format!("{packet:?}");
            if d.starts_with("MovePlayer") {
                return Ok(()); // пассажир: позицию не шлём (как ваниль)
            }
        }
        if is_hold() && !hold_allows(&format!("{packet:?}")) {
            return Ok(()); // проверка читов: логика бота молчит, управляет человек
        }
        let raw_packet = serialize_packet(&packet)?;
        self.write_raw(&raw_packet)?;

        Ok(())
    }

    pub fn write_raw(&mut self, raw_packet: &[u8]) -> Result<(), WritePacketError> {
        let network_packet = azalea_protocol::write::encode_to_network_packet(
            raw_packet,
            self.reader.compression_threshold,
            &mut self.enc_cipher,
        );
        self.network_packet_writer_tx
            .send(network_packet.into_boxed_slice())?;
        Ok(())
    }

    /// Makes sure packets get sent and returns Some(()) if the connection has
    /// closed.
    pub fn poll_writer(&mut self) -> Option<()> {
        let poll_once_res = future::poll_once(&mut self.writer_task);
        future::block_on(poll_once_res)
    }

    pub fn set_compression_threshold(&mut self, threshold: Option<u32>) {
        trace!("Set compression threshold to {threshold:?}");
        self.reader.compression_threshold = threshold;
    }
    /// Set the encryption key that is used to encrypt and decrypt packets.
    ///
    /// The same key is used for both reading and writing.
    pub fn set_encryption_key(&mut self, key: [u8; 16]) {
        trace!("Enabled protocol encryption");
        let (enc_cipher, dec_cipher) = azalea_crypto::create_cipher(&key);
        self.reader.dec_cipher = Some(dec_cipher);
        self.enc_cipher = Some(enc_cipher);
    }
}

async fn write_task(
    mut network_packet_writer_rx: mpsc::UnboundedReceiver<Box<[u8]>>,
    mut write_half: OwnedWriteHalf,
) {
    while let Some(network_packet) = network_packet_writer_rx.recv().await {
        if let Err(e) = write_half.write_all(&network_packet).await {
            debug!("Error writing packet to server: {e}");
            break;
        };
    }

    trace!("write task is done");
}

#[derive(Debug, Error)]
pub enum WritePacketError {
    #[error("Wrong protocol state: expected {expected:?}, got {got:?}")]
    WrongState {
        expected: ConnectionProtocol,
        got: ConnectionProtocol,
    },
    #[error(transparent)]
    Encoding(#[from] azalea_protocol::write::PacketEncodeError),
    #[error(transparent)]
    SendError {
        #[from]
        #[backtrace]
        source: mpsc::error::SendError<Box<[u8]>>,
    },
}
