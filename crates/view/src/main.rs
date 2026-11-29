//! botview — отдельный запуск прокси просмотра (ядро в `lib.rs`, ферма встраивает его в orch).
//! Запуск: `./target/release/botview [путь/к/config.json]` (по умолчанию `../bot-view/config.json`).
use std::path::Path;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt().with_env_filter("info").init();
    let path = std::env::args().nth(1).unwrap_or_else(|| "../bot-view/config.json".into());
    let cfg = view::load_cfg(Path::new(&path))?;
    view::serve(cfg, None).await
}
