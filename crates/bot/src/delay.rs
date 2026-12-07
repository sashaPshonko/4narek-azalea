//! Порт `4narek-1.12/delay/delay.mjs` + `delay.json` + `lib/ah-buy-tempo.mjs`.
//! Без per-bot scale/jitter — все боты в одном ритме.

use std::sync::OnceLock;
use std::time::Duration;

use rand::Rng;
use serde_json::Value;

static TIMING: OnceLock<Value> = OnceLock::new();
static AH_TEMPO: OnceLock<AhTempoProfile> = OnceLock::new();

/// Темп покупки АХ — два независимых диапазона по строкам.
/// row=1 (слот 0–8)  → row1_min..=row1_max
/// row=2 (слот 9–17) → row2_min..=row2_max
#[derive(Debug, Clone, Copy)]
struct AhTempoProfile {
    row1_min: u32,
    row1_max: u32,
    row2_min: u32,
    row2_max: u32,
    row3_min: u32,
    row3_max: u32,
    row4_min: u32,
    row4_max: u32,
    row5_min: u32,
    row5_max: u32,
}

fn timing() -> &'static Value {
    TIMING.get_or_init(|| {
        serde_json::from_str(include_str!("../delay.json")).expect("delay.json")
    })
}

/// Самая короткая задержка перед кликом на лот (мс). От неё зависит окно выбора между ботами в Go
/// (lot_claims.go, 1 с): все решения о владельце лота должны дойти до клика.
pub const AH_BUY_DELAY_MIN_MS: u32 = 2000;
/// Нижняя граница для темпа из AH_BUY_TEMPO: окно выбора Go (1 с) + запас на дорогу бот↔Go.
pub const AH_BUY_DELAY_FLOOR_MS: u32 = 1200;

fn tempo_from_json() -> Option<AhTempoProfile> {
    let arr = timing().get("AH_BUY_TEMPO")?.as_array()?;
    let v: Vec<u32> = arr
        .iter()
        .filter_map(|x| x.as_u64().and_then(|n| u32::try_from(n).ok()))
        .collect();
    tempo_profile_from_vec(&v, "delay.json AH_BUY_TEMPO")
}

/// Темп покупки из окружения (эксперимент на одной анархии, ставится при запуске её оркестратора):
/// `AH_BUY_TEMPO="row1_min,row1_max,row2_min,row2_max"` в мс. Без переменной — delay.json, иначе встроенный обычный темп.
fn tempo_from_env() -> Option<AhTempoProfile> {
    let raw = std::env::var("AH_BUY_TEMPO").ok()?;
    let v: Vec<u32> = raw.split(',').filter_map(|x| x.trim().parse().ok()).collect();
    tempo_profile_from_vec(&v, &format!("AH_BUY_TEMPO={raw:?}"))
}

fn tempo_profile_from_vec(v: &[u32], src: &str) -> Option<AhTempoProfile> {
    let ok = (v.len() == 4 || v.len() == 8 || v.len() == 10)
        && v[0] >= AH_BUY_DELAY_FLOOR_MS
        && v[0] <= v[1]
        && v[2] <= v[3]
        && v[2] >= v[0];
    if !ok {
        tracing::warn!(
            "{src} не принят (нужно 4/8/10 чисел, row1_min >= {AH_BUY_DELAY_FLOOR_MS})"
        );
        return None;
    }
    let (r3, r4, r5) = match v.len() {
        10 => ((v[4], v[5]), (v[6], v[7]), (v[8], v[9])),
        8 => ((v[4], v[5]), (v[6], v[7]), (v[6], v[7])),
        _ => ((v[2], v[3]), (v[2], v[3]), (v[2], v[3])),
    };
    Some(AhTempoProfile {
        row1_min: v[0],
        row1_max: v[1],
        row2_min: v[2],
        row2_max: v[3],
        row3_min: r3.0,
        row3_max: r3.1,
        row4_min: r4.0,
        row4_max: r4.1,
        row5_min: r5.0,
        row5_max: r5.1,
    })
}

pub fn init_bot_delay_profile(_username: &str) {
    let tempo = tempo_from_env()
        .or_else(tempo_from_json)
        .unwrap_or(AhTempoProfile {
            row1_min: 3000,
            row1_max: 4000,
            row2_min: 3200,
            row2_max: 4400,
            row3_min: 3400,
            row3_max: 4600,
            row4_min: 3600,
            row4_max: 4800,
            row5_min: 3800,
            row5_max: 5000,
        });
    tracing::info!("темп покупки АХ: {tempo:?}");
    let _ = AH_TEMPO.set(tempo);
}

/// Самая короткая задержка клика у этого бота (мс).
pub fn ah_buy_min_ms() -> u32 {
    AH_TEMPO.get().map_or(AH_BUY_DELAY_MIN_MS, |p| p.row1_min)
}


fn ah_tempo() -> AhTempoProfile {
    *AH_TEMPO.get().unwrap_or(&AhTempoProfile {
        row1_min: 600,
        row1_max: 1300,
        row2_min: 1300,
        row2_max: 1700,
        row3_min: 1300,
        row3_max: 1700,
        row4_min: 1300,
        row4_max: 1700,
        row5_min: 1300,
        row5_max: 1700,
    })
}

const SLOTS_PER_ROW: usize = 9;

/// Номер строки АХ: 1 для 0–8, 2 для 9–17 (как JS `ahRowNumber`).
pub fn ah_row_number(slot: usize) -> u32 {
    (slot / SLOTS_PER_ROW) as u32 + 1
}

/// Задержка клика buy: рандом из диапазона по строке.
/// row=1: 600–1300мс, row=2: 1300–1700мс.
pub fn ah_buy_delay_ms(slot: usize) -> u64 {
    let row = ah_row_number(slot);
    let p = ah_tempo();
    let mut rng = rand::thread_rng();
    let (min, max) = match row {
        0 | 1 => (p.row1_min, p.row1_max),
        2 => (p.row2_min, p.row2_max),
        3 => (p.row3_min, p.row3_max),
        4 => (p.row4_min, p.row4_max),
        _ => (p.row5_min, p.row5_max),
    };
    if max <= min {
        u64::from(min)
    } else {
        u64::from(rng.gen_range(min..=max))
    }
}

pub fn ah_buy_delay(slot: usize) -> Duration {
    Duration::from_millis(ah_buy_delay_ms(slot))
}

/// Миллисекунды по ключу из delay.json. Без scale/jitter профиля —
/// значение ровно из delay.json (число или rng.gen_range(min..=max)).
pub fn get_ms(key: &str) -> u64 {
    // переопределение из окружения: DELAY_<КЛЮЧ>=мин-макс (мс), например DELAY_AH_BROWSE=5000-9000
    if let Ok(v) = std::env::var(format!("DELAY_{key}")) {
        let (lo, hi) = match v.split_once('-') {
            Some((a, b)) => (a.trim().parse::<u64>().ok(), b.trim().parse::<u64>().ok()),
            None => (v.trim().parse::<u64>().ok(), v.trim().parse::<u64>().ok()),
        };
        if let (Some(lo), Some(hi)) = (lo, hi) {
            return if hi <= lo { lo } else { rand::thread_rng().gen_range(lo..=hi) };
        }
    }
    let range = timing()
        .get(key)
        .unwrap_or_else(|| panic!("нет задержки: {key}"));
    let mut rng = rand::thread_rng();
    if let Some(n) = range.as_u64() {
        n
    } else if let Some(n) = range.as_i64() {
        n.max(0) as u64
    } else {
        let min = range
            .get("min")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|i| i.max(0) as u64)))
            .unwrap_or(0);
        let max = range
            .get("max")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|i| i.max(0) as u64)))
            .unwrap_or(min);
        let v = if max <= min { min } else { rng.gen_range(min..=max) };
        v
    }
}

pub fn duration(key: &str) -> Duration {
    Duration::from_millis(get_ms(key))
}

pub async fn rnd(key: &str) {
    crate::pause::sleep(duration(key)).await;
}

/// Как old `rndPoll`: sleep кусками, abort → false.
pub async fn rnd_poll(key: &str, interval_ms: u64, mut should_abort: impl FnMut() -> bool) -> bool {
    let mut remaining = get_ms(key);
    let step = interval_ms.max(50);
    while remaining > 0 {
        if should_abort() {
            return false;
        }
        let chunk = remaining.min(step);
        crate::pause::sleep(Duration::from_millis(chunk)).await;
        remaining = remaining.saturating_sub(chunk);
    }
    !should_abort()
}

/// Пауза между предметами при продаже: почти всегда небольшая, но каждый ~4-й раз человек отвлекается
/// (3–7 с). Равномерный узкий ритм у всех ботов выглядит как скрипт.
pub async fn sell_gap() {
    let ms = {
        let mut rng = rand::thread_rng();
        if rng.gen_range(0..4) == 0 {
            rng.gen_range(3000..7000)
        } else {
            rng.gen_range(300..1200)
        }
    };
    crate::pause::sleep(Duration::from_millis(ms)).await;
}

/// Фиксированные константы ack/попыток из old (не в delay.json).
pub const SELL_LIST_ACK_TIMEOUT_MS: u64 = 1000;
pub const SELL_SLOT_MAX_ATTEMPTS: u32 = 3;
/// Сколько строк АХ покупаем (по 9 слотов). По умолчанию 2; `AH_BUY_ROWS=1` — только первая строка; `AH_BUY_ROWS=5` — вся страница (45 лотов), чем ниже строка, тем дольше задержка.
pub fn ah_buy_rows() -> usize {
    static ROWS: OnceLock<usize> = OnceLock::new();
    *ROWS.get_or_init(|| {
        if let Ok(s) = std::env::var("AH_BUY_ROWS") {
            if let Ok(n) = s.trim().parse::<usize>() {
                if (1..=5).contains(&n) {
                    return n;
                }
            }
        }
        timing()
            .get("AH_BUY_ROWS")
            .and_then(|v| v.as_u64().and_then(|n| usize::try_from(n).ok()))
            .filter(|n| (1..=5).contains(n))
            .unwrap_or(1)
    })
}

fn json_range_u64(key: &str) -> Option<(u64, u64)> {
    let range = timing().get(key)?;
    let min = range
        .get("min")
        .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|i| i.max(0) as u64)))?;
    let max = range
        .get("max")
        .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|i| i.max(0) as u64)))
        .unwrap_or(min);
    Some((min, max.max(min)))
}

fn env_range(env_key: &str) -> Option<(u64, u64)> {
    let v = std::env::var(env_key).ok()?;
    let (lo, hi) = match v.split_once('-') {
        Some((a, b)) => (a.trim().parse::<u64>().ok()?, b.trim().parse::<u64>().ok()?),
        None => {
            let n = v.trim().parse::<u64>().ok()?;
            (n, n)
        }
    };
    if hi == 0 {
        None
    } else {
        Some((lo, hi.max(lo)))
    }
}

/// Случайное значение из диапазона `lo..=hi`.
pub fn sample_range(lo: u64, hi: u64) -> u64 {
    if hi <= lo {
        lo
    } else {
        lo + rand::thread_rng().gen_range(0..=(hi - lo))
    }
}

/// Пауза перед `/ah sell` (мс). Env `SELL_PRE_DELAY_MS`, иначе `delay.json` `SELL_PRE_DELAY_MS`; ноль — без паузы.
pub fn sell_pre_delay_ms() -> Option<u64> {
    let (lo, hi) = env_range("SELL_PRE_DELAY_MS").or_else(|| json_range_u64("SELL_PRE_DELAY_MS"))?;
    Some(sample_range(lo, hi))
}

/// Минимальный интервал между `/ah sell` (с). Env `SELL_MIN_GAP_SEC`, иначе `delay.json`.
pub fn sell_min_gap_sec() -> Option<u64> {
    let (lo, hi) = env_range("SELL_MIN_GAP_SEC").or_else(|| json_range_u64("SELL_MIN_GAP_SEC"))?;
    Some(sample_range(lo, hi))
}

/// Как часто можно запускать продажу из цикла АХ (с). Env `SELL_INTERVAL_SEC`, иначе `delay.json`, иначе 55.
pub fn sell_interval_sec() -> u64 {
    static V: OnceLock<u64> = OnceLock::new();
    *V.get_or_init(|| {
        if let Ok(v) = std::env::var("SELL_INTERVAL_SEC") {
            if let Ok(n) = v.trim().parse::<u64>() {
                if n > 0 {
                    return n;
                }
            }
        }
        timing()
            .get("SELL_INTERVAL_SEC")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|i| i.max(0) as u64)))
            .filter(|&n| n > 0)
            .unwrap_or(55)
    })
}

/// Продажа по таймеру из цикла АХ — только если явно задано env `SELL_INTERVAL_SEC`
/// (в `start-farm.sh` для боевых орков). Само число интервала может браться из `delay.json`.
pub fn sell_timer_mode() -> bool {
    std::env::var("SELL_INTERVAL_SEC").is_ok()
}

/// Жесты антиафк при долгой паузе перед продажей: env `FORCE_AFK` или настроена пауза перед `/ah sell`.
pub fn force_afk_on_sell() -> bool {
    std::env::var("FORCE_AFK").is_ok() || sell_pre_delay_configured()
}

fn sell_pre_delay_configured() -> bool {
    env_range("SELL_PRE_DELAY_MS").is_some() || json_range_u64("SELL_PRE_DELAY_MS").is_some()
}
