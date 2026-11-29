//! Передача соединения бота человеку на время проверки читов (см. `view::attach`).
//! Бот остаётся в игре; на время `begin` его логика молчит (hold), клиент человека подключается к порту воркера.

use std::{path::PathBuf, sync::Arc};

use azalea::{entity::{LookDirection, Position}, prelude::*, Vec3};
use tracing::{info, warn};
use view::attach::{Hub, PosRot};

use crate::boot;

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
