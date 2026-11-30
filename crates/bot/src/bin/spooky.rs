//! Режим SpookyTime: зайти (проверка «падением» идёт на стороне сервера, физику считает azalea), /reg, /an<N>,
//! открыть АХ (`/ah search <запрос>`) и вытащить цены лотов. Отдельный бинарь: боевой бот (FunTime) не затронут.
//!
//! Запуск: `./target/release/spooky` (ничего не читает из stdin). Переменные окружения:
//!   SPOOKY_USER   ник (по умолчанию nebotovodt4n41)      SPOOKY_PASS   пароль для /reg и /l
//!   SPOOKY_HOST   адрес (spookytime.net)                SPOOKY_PROXY  socks5://user:pass@host:port (по умолчанию без прокси)
//!   SPOOKY_AN     номер анархии (502)                   SPOOKY_QUERY  запрос в /ah search (меч Крушителя)
//!   SPOOKY_OUT    куда писать лоты (spooky-lots.jsonl)  SPOOKY_ONCE   выйти после первого окна АХ (1)

#[path = "../safe_inv.rs"]
mod safe_inv;
#[path = "../item_parse.rs"]
#[allow(dead_code)]
mod item_parse;

use std::{
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc,
    },
    time::Duration,
};

use azalea::{
    prelude::*,
    protocol::{connect::Proxy, packets::game::ClientboundGamePacket},
    JoinOpts,
};
use azalea_chat::FormattedText;
use azalea_inventory::{
    components::{CustomName, Lore},
    ItemStack,
};
use regex::Regex;
use serde_json::json;
use socks5_impl::protocol::UserKey;

fn env(k: &str, d: &str) -> String {
    std::env::var(k).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| d.to_string())
}

#[derive(Clone, Component, Default)]
struct St {
    registered: Arc<AtomicBool>,
    an_sent: Arc<AtomicBool>,
    ah_sent: Arc<AtomicBool>,
    /// сколько раз сервер открывал окно (для сканера)
    open_seq: Arc<AtomicU32>,
    windows: Arc<AtomicU32>,
    ticks: Arc<AtomicU32>,
    frozen_once: Arc<AtomicBool>,
    /// id своей сущности (из Login)
    my_id: Arc<std::sync::atomic::AtomicI32>,
    /// на какой сущности сидим (0 — ни на какой)
    vehicle: Arc<std::sync::atomic::AtomicI32>,
    /// ждём ChangeGameMode (первый вход)
    wait_gm: Arc<AtomicBool>,
    /// сервер прислал атрибут гравитации — тогда «ждать ChangeGameMode» не нужно, гравитацию считает физика
    got_gravity: Arc<AtomicBool>,
}

/// Физика стоит, если ждём сигнала сервера или сидим на сущности.
fn apply_freeze(st: &St) {
    let riding = st.vehicle.load(Ordering::SeqCst) != 0;
    let wait = st.wait_gm.load(Ordering::SeqCst) && !st.got_gravity.load(Ordering::SeqCst);
    // посадку и гравитацию теперь обрабатывает сам azalea-client (в том же тике); здесь только лог
    let _ = (riding, wait);
}

fn parse_proxy(url: &str) -> anyhow::Result<Proxy> {
    let raw = if url.contains("://") { url.to_string() } else { format!("socks5://{url}") };
    let u = url::Url::parse(&raw)?;
    let addr = format!("{}:{}", u.host_str().unwrap_or("127.0.0.1"), u.port().unwrap_or(1080)).parse()?;
    let auth = match (u.username(), u.password()) {
        (user, Some(pass)) if !user.is_empty() => Some(UserKey::new(user, pass.to_string())),
        _ => None,
    };
    Ok(Proxy::new(addr, auth))
}

fn ts() -> String {
    static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    format!("[{:6.3}]", T0.get_or_init(std::time::Instant::now).elapsed().as_secs_f64())
}

fn say(bot: &Client, text: &str) {
    println!("{} → {text}", ts());
    bot.chat(text.to_string());
}

fn plain(t: &FormattedText) -> String {
    // to_string() у FormattedText отдаёт текст без форматирования
    t.to_string()
}

/// Все текстовые строки предмета: имя, затем лор.
fn lines(item: &azalea_inventory::ItemStackData) -> (String, Vec<String>) {
    let name = item.get_component::<CustomName>().map(|n| plain(&n.name)).unwrap_or_default();
    let lore = item
        .get_component::<Lore>()
        .map(|l| l.lines.iter().map(plain).collect())
        .unwrap_or_default();
    (name, lore)
}

/// Цена из строк лора: число в строке с «Цена»/«$»; пробуем целое и дробное, запятые/пробелы как разделители тысяч.
fn price_of(lore: &[String]) -> Option<f64> {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(\d[\d,\s]*(?:\.\d+)?)").unwrap());
    for l in lore {
        let low = l.to_lowercase();
        if low.contains("цена") || low.contains("price") || l.contains('$') {
            if let Some(m) = re.captures(l) {
                let n: String = m[1].chars().filter(|c| c.is_ascii_digit() || *c == '.').collect();
                if let Ok(v) = n.parse::<f64>() {
                    return Some(v);
                }
            }
        }
    }
    None
}

fn seller_of(lore: &[String]) -> Option<String> {
    lore.iter().find_map(|l| l.split("Продавец:").nth(1).map(|x| x.trim().to_string()))
}

/// Сканер: `SPOOKY_SCAN="меч Крушителя;шлем Крушителя"`, по `SPOOKY_PAGES` страниц на запрос. Пишет лоты с чарами в SPOOKY_OUT.
fn start_ah(bot: &Client, st: &St) {
    let scan = env("SPOOKY_SCAN", "");
    if scan.is_empty() {
        say(bot, &format!("/ah search {}", env("SPOOKY_QUERY", "меч Крушителя")));
        return;
    }
    let (b, st) = (bot.clone(), st.clone());
    tokio::spawn(async move {
        let pages: usize = env("SPOOKY_PAGES", "3").parse().unwrap_or(3);
        for q in scan.split(';').map(str::trim).filter(|q| !q.is_empty()) {
            let before = st.open_seq.load(Ordering::SeqCst);
            say(&b, &format!("/ah search {q}"));
            let mut waited = 0;
            while st.open_seq.load(Ordering::SeqCst) == before && waited < 100 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                waited += 1;
            }
            let mut prev_sig = String::new();
            for page in 1..=pages {
                tokio::time::sleep(Duration::from_millis(1300)).await;
                let sig = {
                    let n = dump_window_q(&b, q, page);
                    println!("{} скан «{q}» стр.{page}: {n} предметов", ts());
                    // подпись страницы: продавцы+цены (по одному числу страницы отличить нельзя)
                    safe_inv::try_contents(&b)
                        .map(|v| {
                            v.iter()
                                .filter_map(|it| match it {
                                    ItemStack::Present(d) => {
                                        let (_, lore) = lines(d);
                                        Some(format!("{:?}{:?}", seller_of(&lore), price_of(&lore)))
                                    }
                                    _ => None,
                                })
                                .collect::<Vec<_>>()
                                .join("|")
                        })
                        .unwrap_or_default()
                };
                if sig == prev_sig && page > 1 {
                    break;
                }
                prev_sig = sig;
                if page < pages {
                    safe_inv::try_left_click(&b, 51);
                }
            }
            safe_inv::try_close(&b);
            tokio::time::sleep(Duration::from_millis(2500)).await;
        }
        println!("{} скан завершён", ts());
        tokio::time::sleep(Duration::from_secs(1)).await;
        std::process::exit(0);
    });
}

fn dump_window(bot: &Client, title: &str) -> usize {
    dump_window_inner(bot, title, "", 0)
}

fn dump_window_q(bot: &Client, q: &str, page: usize) -> usize {
    dump_window_inner(bot, "scan", q, page)
}

fn dump_window_inner(bot: &Client, title: &str, q: &str, page: usize) -> usize {
    let Some(items) = safe_inv::try_contents(bot) else {
        println!("окно: содержимое недоступно");
        return 0;
    };
    let out = env("SPOOKY_OUT", "spooky-lots.jsonl");
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&out).ok();
    let mut n = 0;
    for (slot, it) in items.iter().enumerate() {
        let ItemStack::Present(d) = it else { continue };
        let (name, lore) = lines(d);
        let price = price_of(&lore);
        let mut labels = item_parse::all_enchant_labels(bot, d);
        labels.sort();
        let rec = json!({
            "title": title, "q": q, "page": page, "slot": slot, "kind": format!("{:?}", d.kind), "count": d.count,
            "name": name, "lore": lore, "price": price, "seller": seller_of(&lore), "labels": labels,
            "durability": item_parse::durability_percent(d),
            "uuid": item_parse::auction_uuid(d),
            "custom_data": d.get_component::<azalea_inventory::components::CustomData>().map(|c| format!("{:?}", c.nbt).chars().take(400).collect::<String>()),
            "ah_price": item_parse::ah_price(d),
        });
        if let Some(f) = f.as_mut() {
            use std::io::Write;
            let _ = writeln!(f, "{rec}");
        }
        n += 1;
        match price {
            Some(p) => println!("  [{slot:2}] {:?} ×{}  цена {p}  | {name}", d.kind, d.count),
            None => println!("  [{slot:2}] {:?} ×{}  (цены нет) | {name}", d.kind, d.count),
        }
    }
    n
}

async fn handle(bot: Client, event: Event, st: St) -> anyhow::Result<()> {
    match event {
        Event::Init => {
            bot.set_client_information(azalea::ClientInformation {
                language: "ru_ru".to_owned(),
                view_distance: 8,
                allows_listing: true,
                ..Default::default()
            });
        }
        Event::Spawn => println!("● spawn"),
        Event::Tick => {
            // трассировка падения: позиция и on_ground каждый тик первые секунды после входа (SPOOKY_TRACE=1)
            if env("SPOOKY_TRACE", "0") == "1" {
                let n = st.ticks.fetch_add(1, Ordering::SeqCst);
                if n < 600 {
                    let pos = bot.get_component::<azalea::entity::Position>().map(|p| *p);
                    let ph = bot.get_component::<azalea::entity::Physics>().map(|p| (p.on_ground(), p.velocity.y));
                    if let (Some(p), Some((og, vy))) = (pos, ph) {
                        // что под ногами: блок на уровне ног и под ним
                        let w = bot.world();
                        let fy = p.y.floor() as i32;
                        let (here, below) = {
                            let w = w.read();
                            let at = |y: i32| w.chunks.get_block_state(azalea::BlockPos::new(p.x.floor() as i32, y, p.z.floor() as i32))
                                .map(|b| format!("{b:?}").split(['(', ' ']).nth(3).unwrap_or("?").trim_end_matches([',', ')']).to_string())
                                .unwrap_or_else(|| "none".into());
                            (at(fy), at(fy - 1))
                        };
                        println!("{} t{n:3} y={:.4} vy={:.4} og={og} here={here} below={below}", ts(), p.y, vy);
                    }
                }
            }
        }
        Event::Chat(m) => {
            let text = m.content();
            if text.is_empty() {
                return Ok(());
            }
            println!("{} 💬 {}", ts(), text.replace('\n', " ⏎ "));
            let pass = env("SPOOKY_PASS", "gggggg");
            let low = text.to_lowercase();
            if low.contains("/reg") && !st.registered.swap(true, Ordering::SeqCst) {
                let b = bot.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(1500)).await;
                    say(&b, &format!("/reg {pass}"));
                });
            } else if (low.contains("/l ") || low.contains("/login")) && !low.contains("/reg") {
                let b = bot.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(1500)).await;
                    say(&b, &format!("/l {pass}"));
                });
            }
            let ready = low.contains("успешная регистрация") || low.contains("успешная авторизация") || low.contains("успешный вход");
            if ready && !st.an_sent.swap(true, Ordering::SeqCst) {
                let b = bot.clone();
                let st2 = st.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(4)).await;
                    say(&b, &format!("/an{}", env("SPOOKY_AN", "502")));
                    let cmds = env("SPOOKY_CMDS", "");
                    if !cmds.is_empty() {
                        // произвольные команды после входа на анархию (изучить ответы сервера): SPOOKY_CMDS="/tg;/vk"
                        tokio::time::sleep(Duration::from_secs(6)).await;
                        for c in cmds.split(';').map(str::trim).filter(|c| !c.is_empty()) {
                            say(&b, c);
                            tokio::time::sleep(Duration::from_secs(5)).await;
                        }
                        std::process::exit(0);
                    }
                    if env("SPOOKY_AN_TWICE", "0") == "1" {
                        // проверка ответа на повторный /an (ферма ждёт «Вы уже подключены к этому серверу»)
                        tokio::time::sleep(Duration::from_secs(7)).await;
                        say(&b, &format!("/an{}", env("SPOOKY_AN", "502")));
                        tokio::time::sleep(Duration::from_secs(4)).await;
                        std::process::exit(0);
                    }
                    // «$10,000 было начислено» приходит уже на анархии; если не пришло — всё равно пробуем АХ
                    tokio::time::sleep(Duration::from_secs(25)).await;
                    if !st2.ah_sent.swap(true, Ordering::SeqCst) {
                        start_ah(&b, &st2);
                    }
                });
            }
            if low.contains("было начислено") && !st.ah_sent.swap(true, Ordering::SeqCst) {
                let b = bot.clone();
                let st2 = st.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(6)).await;
                    start_ah(&b, &st2);
                });
            }
        }
        Event::Packet(p) => match p.as_ref() {
            ClientboundGamePacket::OpenScreen(o) => {
                st.open_seq.fetch_add(1, Ordering::SeqCst);
                println!("{} 🪟 окно {} «{}»", ts(), o.container_id, o.title)
            }
            ClientboundGamePacket::PlayerPosition(p) => println!("{} ⇢ сервер: PlayerPosition {:?}", ts(), p.change.pos),
            ClientboundGamePacket::GameEvent(g) => {
                println!("{} ⇢ сервер: GameEvent {:?} {}", ts(), g.event, g.param);
                if format!("{:?}", g.event).contains("ChangeGameMode") && st.wait_gm.swap(false, Ordering::SeqCst) {
                    println!("{} ☀ ChangeGameMode — можно падать", ts());
                    apply_freeze(&st);
                }
            }
            ClientboundGamePacket::Login(l) => {
                println!("{} ⇢ сервер: Login game_type={:?}", ts(), l.common.game_type);
                st.my_id.store(l.player_id.0, Ordering::SeqCst);
                st.vehicle.store(0, Ordering::SeqCst);
                st.got_gravity.store(false, Ordering::SeqCst);
                // первый вход: стоим на месте, пока сервер не пришлёт ChangeGameMode (у человека это ~4 с)
                if !st.frozen_once.swap(true, Ordering::SeqCst) {
                    st.wait_gm.store(true, Ordering::SeqCst);
                    println!("{} ❄ жду ChangeGameMode (id {})", ts(), l.player_id.0);
                    let st2 = st.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_secs(9)).await;
                        st2.wait_gm.store(false, Ordering::SeqCst); // страховка
                        apply_freeze(&st2);
                    });
                }
                apply_freeze(&st);
            }
            ClientboundGamePacket::SetPassengers(sp) => {
                let me = st.my_id.load(Ordering::SeqCst);
                let on = sp.passengers.iter().any(|p| p.0 == me);
                if on {
                    st.vehicle.store(sp.vehicle.0, Ordering::SeqCst);
                    println!("{} 🪑 сижу на {} — пакеты движения не шлю", ts(), sp.vehicle.0);
                } else if st.vehicle.load(Ordering::SeqCst) == sp.vehicle.0 {
                    st.vehicle.store(0, Ordering::SeqCst);
                    println!("{} 🪑 слез с {}", ts(), sp.vehicle.0);
                }
                apply_freeze(&st);
            }
            ClientboundGamePacket::UpdateAttributes(a) if a.entity_id.0 == st.my_id.load(Ordering::SeqCst) => {
                for v in &a.values {
                    let name = format!("{:?}", v.attribute);
                    if name.contains("Gravity") {
                        let mut val = v.base;
                        let mut mul_base = 0.0;
                        let mut mul_total = 1.0;
                        for m in &v.modifiers {
                            match format!("{:?}", m.operation).as_str() {
                                "AddValue" => val += m.amount,
                                "AddMultipliedBase" => mul_base += m.amount,
                                _ => mul_total *= 1.0 + m.amount,
                            }
                        }
                        let g = (val + v.base * mul_base) * mul_total;
                        println!("{} 🌍 гравитация = {g} (base {}, модификаторов {})", ts(), v.base, v.modifiers.len());
                        st.got_gravity.store(true, Ordering::SeqCst);
                        apply_freeze(&st);
                    } else {
                        println!("{} 🌍 атрибут {name} = {}", ts(), v.base);
                    }
                }
            }
            ClientboundGamePacket::UpdateMobEffect(e) if e.entity_id.0 == st.my_id.load(Ordering::SeqCst) => {
                println!("{} 🧪 эффект {:?}", ts(), e.mob_effect);
            }
            ClientboundGamePacket::BlockUpdate(b) => println!("{} ⇢ блок {:?} → {:?}", ts(), b.pos, b.block_state),
            ClientboundGamePacket::SectionBlocksUpdate(b) => {
                let first = b.states.first().map(|x| format!("{:?}", x.state)).unwrap_or_default();
                println!("{} ⇢ секция {:?}: {} блоков, первый {}", ts(), b.section_pos, b.states.len(), first.chars().take(60).collect::<String>());
                // что azalea реально хранит в мире после этого пакета (через 150 мс)
                if let Some(x) = b.states.first() {
                    let wy = b.section_pos.y * 16 + x.pos.y as i32;
                    let (bx, bz) = (7, 7);
                    let b2 = bot.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(150)).await;
                        let w = b2.world();
                        let st = w.read().chunks.get_block_state(azalea::BlockPos::new(bx, wy, bz));
                        println!("{}    мир (7,{wy},7) = {:?}", ts(), st);
                    });
                }
            }
            ClientboundGamePacket::BlockEvent(b) => println!("{} ⇢ block_event {:?} {} {} {:?}", ts(), b.pos, b.action_id, b.action_parameter, b.block),
            ClientboundGamePacket::RemoveEntities(r) => {
                let v = st.vehicle.load(Ordering::SeqCst);
                if v != 0 && r.entity_ids.iter().any(|e| e.0 == v) {
                    st.vehicle.store(0, Ordering::SeqCst);
                    println!("{} 🪑 сущность {v} удалена — слез", ts());
                    apply_freeze(&st);
                }
            }
            ClientboundGamePacket::LevelChunkWithLight(c) => println!("{} ⇢ чанк {} {}", ts(), c.x, c.z),
            ClientboundGamePacket::ContainerSetContent(c) if c.container_id != 0 && env("SPOOKY_SCAN", "").is_empty() => {
                let id = c.container_id;
                let b = bot.clone();
                let st2 = st.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    let n = dump_window(&b, &format!("window {id}"));
                    println!("окно {id}: {n} предметов → {}", env("SPOOKY_OUT", "spooky-lots.jsonl"));
                    if st2.windows.fetch_add(1, Ordering::SeqCst) == 0 && env("SPOOKY_ONCE", "1") == "1" {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        std::process::exit(0);
                    }
                });
            }
            _ => {}
        },
        Event::Disconnect(r) => {
            println!("{} ✖ отключён: {r:?}", ts());
            std::process::exit(1);
        }
        Event::ConnectionFailed(e) => {
            println!("{} ✖ не удалось подключиться: {e}", ts());
            std::process::exit(2);
        }
        _ => {}
    }
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let user = env("SPOOKY_USER", "nebotovodt4n41");
    let host = env("SPOOKY_HOST", "spookytime.net");
    let mut opts = JoinOpts::new();
    if let Ok(p) = std::env::var("SPOOKY_PROXY") {
        if !p.is_empty() {
            opts = opts.server_proxy(parse_proxy(&p)?);
        }
    }
    // общий таймаут: за 3 минуты должны пройти проверку, /reg, /an и АХ
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_secs(env("SPOOKY_TIMEOUT", "180").parse().unwrap_or(180))).await;
        println!("⏱ таймаут 180 с");
        std::process::exit(3);
    });
    println!("заходим: {user} → {host}");
    ClientBuilder::new_without_plugins()
        .add_plugins(azalea::DefaultPlugins)
        .add_plugins(azalea::bot::DefaultBotPlugins)
        .set_handler(handle)
        .start_with_opts(Account::offline(&user), host.as_str(), opts)
        .await;
    Ok(())
}
