//! Передача соединения бота человеку на время проверки читов (см. `view::attach`).
//! Бот остаётся в игре; на время `begin` его логика молчит (hold), клиент человека подключается к порту воркера.

use std::{path::PathBuf, sync::Arc};

use azalea::{entity::{LookDirection, Position}, prelude::*, Vec3};
use tracing::{info, warn};
use view::attach::{Hub, PosRot};

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::boot;

/// Соединение передано человеку (порт открыт) — страховочный таймер pre_hold не должен снимать паузу.
static ATTACHED: AtomicBool = AtomicBool::new(false);
/// Когда включена предварительная заморозка (unix, мс); 0 — нет.
static PRE_AT: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Передача управления включена в `desk.json` (в cwd воркера = корень фермы) и это не тестовый режим?
fn desk_enabled() -> bool {
    let Ok(raw) = std::fs::read_to_string("desk.json") else { return false };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else { return false };
    v.get("enabled").and_then(|x| x.as_bool()).unwrap_or(false)
        && !v.get("trigger_only").and_then(|x| x.as_bool()).unwrap_or(false)
}

/// Первое же сообщение «Вы были вызваны на проверку читов»: логика бота замирает НЕМЕДЛЕННО, не дожидаясь
/// оркестратора (раньше проходили секунды, за которые бот ещё успевал открывать АХ и слать команды — для
/// вызванного на проверку игрока это нарушение). `/anydesk <ID>` по-прежнему можно отправить (см. фильтр hold).
/// Если передачи не будет (оркестратор не взял/занят), он пришлёт `desk_release`; плюс страховка 10 минут.
pub fn pre_hold() {
    if !desk_enabled() {
        return;
    }
    if PRE_AT.load(Ordering::SeqCst) != 0 && azalea_client::connection::is_hold() {
        return; // уже заморожен
    }
    PRE_AT.store(now_ms(), Ordering::SeqCst);
    azalea_client::connection::set_hold(true);
    info!("desk: вызов на проверку — логика бота заморожена до передачи управления");
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(600)).await;
        if !ATTACHED.load(Ordering::SeqCst) && azalea_client::connection::is_hold() {
            warn!("desk: заморозка 10 минут без передачи — снимаю");
            azalea_client::connection::set_hold(false);
            PRE_AT.store(0, Ordering::SeqCst);
        }
    });
}

fn current_pos() -> Option<PosRot> {
    let bot = boot::global().bot_client.lock().clone()?;
    // `position()`/`direction()` паникуют, пока идёт transfer между серверами
    let p = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| bot.position())).ok()?;
    let (yaw, pitch) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| bot.direction())).ok()?;
    Some(PosRot { x: p.x, y: p.y, z: p.z, yaw, pitch })
}

/// Начало передачи: слушаем `port`, лог сессии — в `log_path`.
pub fn begin(hub: &Arc<Hub>, username: &str, port: u16, log_path: &str, allow: &str) {
    let provider: Arc<dyn Fn() -> Option<PosRot> + Send + Sync> = Arc::new(current_pos);
    match hub.begin(
        format!("0.0.0.0:{port}"),
        PathBuf::from(log_path),
        username.to_string(),
        provider,
        (!allow.is_empty()).then(|| allow.to_string()),
    ) {
        Ok(()) => {
            ATTACHED.store(true, Ordering::SeqCst);
            info!("desk: управление передано (порт {port}), бот остаётся в игре");
            // страховка: если оркестратор не вернул управление (сбой), через 2 часа снимаем паузу сами
            let hub = hub.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(2 * 3600)).await;
                if azalea_client::connection::is_hold() {
                    warn!("desk: пауза держится 2 часа — снимаю сама");
                    let _ = hub.end();
                }
            });
        }
        Err(e) => warn!("desk: не удалось начать передачу: {e:#}"),
    }
}

/// Конец передачи: бот снова пишет серверу; позицию берём там, где остановился человек.
pub fn end(hub: &Arc<Hub>) {
    ATTACHED.store(false, Ordering::SeqCst);
    PRE_AT.store(0, Ordering::SeqCst);
    let pos = hub.end();
    info!("desk: управление возвращено боту (позиция человека: {pos:?})");
    let Some(p) = pos else { return };
    let Some(bot) = boot::global().bot_client.lock().clone() else { return };
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        bot.query_self::<(&mut Position, &mut LookDirection), _>(|(mut pos, mut look)| {
            *pos = Position::new(Vec3::new(p.x, p.y, p.z));
            *look = LookDirection::new(p.yaw, p.pitch);
        });
    }));
    if res.is_err() {
        warn!("desk: не смог синхронизировать позицию бота");
    }
}
