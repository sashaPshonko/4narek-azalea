//! Пауза логики бота на время проверки читов (человек управляет соединением, см. `desk.rs` / `view::attach`).
//!
//! Пока `hold` включён, любое ожидание в логике (`pause::sleep`, `delay::rnd`…) замирает, а `cmd::say` молчит:
//! бот не пытается ни писать, ни кликать, ни считать неудачи/таймауты. Когда проверка кончается, логика
//! продолжается с того же места. Соединение при этом живёт (keep-alive отвечает azalea).

use std::time::Duration;

/// Логика бота должна стоять?
#[inline]
pub fn on() -> bool {
    azalea_client::connection::is_hold()
}

/// Ждём, пока пауза не снимется (сразу выходит, если её нет).
pub async fn gate() {
    while on() {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// `tokio::time::sleep` с паузой: до сна и после него логика стоит, если включён `hold`.
pub async fn sleep(d: Duration) {
    gate().await;
    tokio::time::sleep(d).await;
    gate().await;
}
