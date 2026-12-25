//! Локальный канал управления: через него MCP-сервер (`mcp`) просит уже запущенное
//! приложение что-то отправить. Слушаем только 127.0.0.1 на случайном порту. Порт и токен
//! на 128 бит лежат в `control.json` в папке данных и меняются при каждом запуске.
//!
//! Обмен: клиент шлёт строку с токеном и строку JSON, в ответ получает одну строку JSON.
//! Страница в браузере сюда не достучится: первая строка HTTP-запроса — не токен.

use crate::identity::write_private;
use crate::model::*;
use crate::node::{is_web_url, Node};
use crate::{err, Error, Result};
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const FILE: &str = "control.json";
const AUTH_TIMEOUT: Duration = Duration::from_secs(5);
/// Мегабайт текста в JSON с запасом на экранирование.
const MAX_REQUEST: u64 = 8 * 1024 * 1024;
/// Сколько ждём конца передачи, прежде чем ответить «ещё идёт».
const SEND_WAIT: Duration = Duration::from_secs(45);
const CALL_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Serialize, Deserialize)]
struct Endpoint {
    port: u16,
    token: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "camelCase")]
pub enum Request {
    Devices,
    Send(SendRequest),
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SendRequest {
    /// Имя или ID устройства. Можно не указывать, если на связи ровно одно своё.
    pub to: Option<String>,
    pub paths: Vec<PathBuf>,
    pub text: Option<String>,
    /// Открыть ссылку из `text` в браузере на том устройстве.
    pub open: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Reply {
    Ok(Value),
    Error(String),
}

/* Сторона приложения */

pub async fn start(node: Node) -> Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let bytes: [u8; 16] = rand::rng().random();
    let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let ep = Endpoint { port: listener.local_addr()?.port(), token: token.clone() };
    let path = node.inner.cfg.data_dir.join(FILE);
    write_private(&path, &serde_json::to_vec(&ep).map_err(|e| Error::Msg(e.to_string()))?)?;

    let stop = node.inner.cfg.stop.clone();
    tokio::spawn(async move {
        loop {
            let sock = tokio::select! {
                s = listener.accept() => s,
                _ = stop.cancelled() => break,
            };
            match sock {
                Ok((s, _)) => {
                    tokio::spawn(serve(node.clone(), token.clone(), s));
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
        let _ = std::fs::remove_file(path);
    });
    Ok(())
}

async fn serve(node: Node, token: String, sock: TcpStream) {
    let (rx, mut tx) = sock.into_split();
    let mut rx = BufReader::new(rx);
    let mut line = vec![];
    // До проверки токена читаем не больше его длины.
    let auth = tokio::time::timeout(AUTH_TIMEOUT, (&mut rx).take(token.len() as u64 + 1).read_until(b'\n', &mut line)).await;
    if !matches!(auth, Ok(Ok(_))) || line.pop() != Some(b'\n') || blake3::hash(&line) != blake3::hash(token.as_bytes()) {
        return;
    }
    line.clear();
    if !matches!(tokio::time::timeout(AUTH_TIMEOUT, rx.take(MAX_REQUEST).read_until(b'\n', &mut line)).await, Ok(Ok(_))) {
        return;
    }
    let res = match serde_json::from_slice::<Request>(&line) {
        Ok(Request::Devices) => Ok(devices(&node)),
        Ok(Request::Send(r)) => send(&node, r).await,
        Err(e) => err(format!("непонятный запрос: {e}")),
    };
    let reply = match res {
        Ok(v) => Reply::Ok(v),
        Err(e) => Reply::Error(e.to_string()),
    };
    if let Ok(mut b) = serde_json::to_vec(&reply) {
        b.push(b'\n');
        let _ = tx.write_all(&b).await;
    }
}

fn devices(node: &Node) -> Value {
    let snap = node.snapshot();
    let name_of = |id: &str| snap.peers.iter().find(|p| p.id == id).map(|p| p.name.clone()).unwrap_or_default();
    let list: Vec<Value> = snap
        .peers
        .iter()
        .filter(|p| p.kind != PeerKind::Nearby)
        .map(|p| {
            let mut v = json!({ "name": p.name, "id": p.short_id, "os": p.os, "online": p.connected });
            if p.kind == PeerKind::Guest {
                v["guest"] = true.into();
            }
            v
        })
        .collect();
    let mut out = json!({ "devices": list });
    let active: Vec<Value> = snap
        .transfers
        .iter()
        .filter(|t| t.dir == Direction::Out)
        .map(|t| json!({ "to": name_of(&t.peer), "title": t.title, "state": t.state, "percent": percent(t) }))
        .collect();
    if !active.is_empty() {
        out["sending"] = active.into();
    }
    out
}

fn percent(t: &TransferInfo) -> u64 {
    (t.done.min(t.total) * 100).checked_div(t.total).unwrap_or(0)
}

/// Отправлять можно только туда, куда уже есть подключение. Имена придумывают сами
/// устройства, поэтому при совпадении имён не гадаем, а просим ID.
fn resolve(peers: &[PeerView], to: Option<&str>) -> Result<PeerView> {
    let known: Vec<&PeerView> = peers.iter().filter(|p| p.kind != PeerKind::Nearby).collect();
    let listing = |v: &[&PeerView]| v.iter().map(|p| format!("{} ({})", p.name, p.short_id)).collect::<Vec<_>>().join(", ");
    let Some(to) = to.map(str::trim).filter(|t| !t.is_empty()) else {
        let online: Vec<&PeerView> = known.iter().copied().filter(|p| p.connected && p.kind == PeerKind::Trusted).collect();
        return match online[..] {
            [one] => Ok(one.clone()),
            [] => err("ни одно своё устройство сейчас не на связи"),
            _ => err(format!("на связи несколько устройств, укажите какое: {}", listing(&online))),
        };
    };
    let want = to.to_lowercase();
    let found: Vec<&PeerView> = known.iter().copied().filter(|p| p.id == want || p.short_id.to_lowercase() == want || p.name.trim().to_lowercase() == want).collect();
    match found[..] {
        [one] if one.connected => Ok(one.clone()),
        [one] => err(format!("устройство «{}» сейчас не на связи", one.name)),
        [] if known.is_empty() => err("нет сопряжённых устройств: сначала подключите устройство в Көпір"),
        [] => err(format!("нет устройства «{to}». Есть: {}", listing(&known))),
        _ => err(format!("под «{to}» подходит несколько устройств, укажите ID: {}", listing(&found))),
    }
}

async fn send(node: &Node, r: SendRequest) -> Result<Value> {
    let text = r.text.filter(|t| !t.trim().is_empty());
    if text.is_none() && r.paths.is_empty() {
        return err("нечего отправлять: нужны paths или text");
    }
    if r.open && !text.as_deref().is_some_and(is_web_url) {
        return err("open работает, только когда text — это одна ссылка http или https");
    }
    // Всё проверяем до отправки, чтобы ошибка в пути не оставила дело сделанным наполовину.
    for p in &r.paths {
        if !p.is_absolute() {
            return err(format!("нужен полный путь, а не «{}»", p.display()));
        }
        std::fs::metadata(p).map_err(|e| Error::Msg(format!("{}: {e}", p.display())))?;
    }
    let snap = node.snapshot();
    let peer = resolve(&snap.peers, r.to.as_deref())?;

    let mut out = json!({ "to": peer.name });
    let sent_text = text.is_some();
    if let Some(t) = text {
        node.send_text(&peer.id, t, r.open).await?;
        out["text"] = "sent".into();
    }
    if !r.paths.is_empty() {
        let files = send_paths(node, &peer, r.paths, snap.settings.batch_folders).await;
        out["files"] = files.map_err(|e| if sent_text { Error::Msg(format!("текст отправлен, а файлы нет: {e}")) } else { e })?;
    }
    Ok(out)
}

async fn send_paths(node: &Node, peer: &PeerView, paths: Vec<PathBuf>, batch: bool) -> Result<Value> {
    let id = node.send_files_with(&peer.id, paths, batch).await?;
    let end = Instant::now() + SEND_WAIT;
    loop {
        let Some(t) = node.transfer(&id) else { return err("передача пропала из списка: устройство отключили") };
        if t.state.finished() || Instant::now() >= end {
            return describe(&t);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn describe(t: &TransferInfo) -> Result<Value> {
    let mut v = json!({ "title": t.title, "count": t.files, "bytes": t.total, "state": t.state });
    let note = match t.state {
        TransferState::Done => None,
        TransferState::Partial => t.error.clone(),
        TransferState::Rejected => return err("на том устройстве отказались принять файлы"),
        TransferState::Canceled => return err("передачу отменили"),
        TransferState::Failed => return err(t.error.clone().unwrap_or_else(|| "передача не удалась".into())),
        TransferState::Waiting => Some("ждёт подтверждения на том устройстве, повторно отправлять не нужно".into()),
        TransferState::Active => {
            v["percent"] = percent(t).into();
            Some("ещё идёт и закончится сама, повторно отправлять не нужно".into())
        }
        TransferState::Paused => Some("связь прервалась, продолжится сама, когда устройство вернётся; повторно отправлять не нужно".into()),
    };
    if let Some(n) = note {
        v["note"] = n.into();
    }
    Ok(v)
}

/* Сторона клиента */

/// Блокирующий запрос к запущенному приложению. Среда tokio не нужна.
pub fn call(data_dir: &Path, req: &Request) -> Result<Value> {
    use std::io::{BufRead, Write};
    const OFF: &str = "Көпір не запущен: откройте приложение (можно свернуть в трей) и повторите";
    let ep: Endpoint = std::fs::read(data_dir.join(FILE)).ok().and_then(|b| serde_json::from_slice(&b).ok()).ok_or_else(|| Error::Msg(OFF.into()))?;
    // Файл мог остаться от прошлого запуска, тогда порт никто не слушает.
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], ep.port));
    let mut s = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(3)).map_err(|_| Error::Msg(OFF.into()))?;
    s.set_read_timeout(Some(CALL_TIMEOUT))?;
    let mut msg = format!("{}\n", ep.token).into_bytes();
    msg.extend(serde_json::to_vec(req).map_err(|e| Error::Msg(e.to_string()))?);
    msg.push(b'\n');
    s.write_all(&msg)?;
    let mut line = String::new();
    std::io::BufReader::new(s).read_line(&mut line)?;
    match serde_json::from_str(&line) {
        Ok(Reply::Ok(v)) => Ok(v),
        Ok(Reply::Error(e)) => Err(Error::Msg(e)),
        Err(_) => err("Көпір не ответил на запрос"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(name: &str, id: &str, kind: PeerKind, connected: bool) -> PeerView {
        PeerView { id: id.into(), short_id: crate::identity::short_id(id), name: name.into(), os: "windows".into(), kind, connected, reachable: true, addr: None, rtt_ms: None, clipboard_sync: false }
    }

    #[test]
    fn picks_the_device_only_when_it_is_unambiguous() {
        use PeerKind::*;
        let a = peer("Ноутбук", "aaaa1111ff", Trusted, true);
        let b = peer("Игровой", "bbbb2222ff", Trusted, false);
        let twin = peer("ноутбук", "cccc3333ff", Guest, true);
        let near = peer("Сосед", "dddd4444ff", Nearby, false);

        let v = [a.clone(), b.clone(), near.clone()];
        assert_eq!(resolve(&v, None).unwrap().id, a.id, "единственное своё на связи");
        assert_eq!(resolve(&v, Some(" НОУТБУК ")).unwrap().id, a.id);
        assert_eq!(resolve(&v, Some("AAAA-1111")).unwrap().id, a.id);
        assert!(resolve(&v, Some("Игровой")).unwrap_err().to_string().contains("не на связи"));
        assert!(resolve(&v, Some("Сосед")).unwrap_err().to_string().contains("нет устройства"), "к незнакомцам не отправляем");

        // Гость назвался так же, как своё устройство: файлы не должны уйти ему.
        let v = [a.clone(), twin.clone()];
        assert_eq!(resolve(&v, None).unwrap().id, a.id, "гость не выбирается сам");
        assert!(resolve(&v, Some("Ноутбук")).unwrap_err().to_string().contains("укажите ID"));
        assert_eq!(resolve(&v, Some("cccc-3333")).unwrap().id, twin.id);

        assert!(resolve(&[a, peer("Третий", "eeee5555ff", Trusted, true)], None).is_err());
        assert!(resolve(&[b], None).is_err());
    }
}
