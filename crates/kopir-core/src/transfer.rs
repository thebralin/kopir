//! Передача файлов. Один QUIC-поток на всю передачу, файлы идут подряд без подтверждений
//! на каждый: тысячи мелких файлов не упираются в RTT. У каждого файла свой BLAKE3 в конце.

use crate::model::*;
use crate::node::{Inner, SessionRef};
use crate::proto::*;
use crate::sanitize::{part_of, safe_rel_path, unique_path};
use crate::{err, Error, Result};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

const CHUNK: usize = 512 * 1024;
const CANCEL_CODE: u32 = 1;
const FAIL_CODE: u32 = 2;
const OFFER_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_ITEMS: usize = 2_000_000;
const MAX_GUEST_OFFER: usize = 8 * 1024 * 1024;

pub struct LocalItem {
    pub src: Option<PathBuf>,
    pub offer: OfferItem,
}

fn mtime_ms(m: &std::fs::Metadata) -> Option<u64> {
    m.modified().ok()?.duration_since(SystemTime::UNIX_EPOCH).ok().map(|d| d.as_millis() as u64)
}

/// Разворачивает выбранные файлы и папки в плоский список. Симлинки не разыменовываем.
pub fn expand(paths: &[PathBuf]) -> Result<Vec<LocalItem>> {
    let mut items = vec![];
    for p in paths {
        let meta = std::fs::metadata(p).map_err(|e| Error::Msg(format!("{}: {e}", p.display())))?;
        let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "диск".into());
        if meta.is_file() {
            items.push(LocalItem {
                src: Some(p.clone()),
                offer: OfferItem { path: name, size: meta.len(), dir: false, mtime: mtime_ms(&meta) },
            });
            continue;
        }
        for e in walkdir::WalkDir::new(p).follow_links(false) {
            let Ok(e) = e else { continue };
            let Ok(rel) = e.path().strip_prefix(p) else { continue };
            let mut wire = name.clone();
            for c in rel.components() {
                wire.push('/');
                wire.push_str(&c.as_os_str().to_string_lossy());
            }
            let Ok(m) = e.metadata() else { continue };
            if m.is_dir() {
                items.push(LocalItem { src: None, offer: OfferItem { path: wire, size: 0, dir: true, mtime: None } });
            } else if m.is_file() {
                items.push(LocalItem {
                    src: Some(e.path().to_path_buf()),
                    offer: OfferItem { path: wire, size: m.len(), dir: false, mtime: mtime_ms(&m) },
                });
            }
        }
    }
    if items.is_empty() {
        return err("нечего отправлять");
    }
    Ok(items)
}

pub fn title_of(paths: &[PathBuf], files: usize) -> String {
    match paths {
        [one] => one.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "диск".into()),
        _ => format!("{} {}", files, plural_files(files)),
    }
}

fn plural_files(n: usize) -> &'static str {
    match (n % 10, n % 100) {
        (1, x) if x != 11 => "файл",
        (2..=4, x) if !(12..=14).contains(&x) => "файла",
        _ => "файлов",
    }
}

struct Tracker {
    inner: Arc<Inner>,
    info: TransferInfo,
    last: Instant,
    last_bytes: u64,
}

impl Tracker {
    fn new(inner: Arc<Inner>, info: TransferInfo) -> Self {
        Self { inner, info, last: Instant::now(), last_bytes: 0 }
    }

    fn set_state(&mut self, s: TransferState) {
        self.info.state = s;
        self.last = Instant::now();
        self.last_bytes = self.info.done;
        self.inner.transfer_update(&self.info);
    }

    fn add(&mut self, n: u64) {
        self.info.done += n;
        let dt = self.last.elapsed();
        if dt >= Duration::from_millis(150) {
            let inst = (self.info.done - self.last_bytes) as f64 / dt.as_secs_f64();
            self.info.speed = if self.info.speed == 0.0 { inst } else { self.info.speed * 0.7 + inst * 0.3 };
            self.last = Instant::now();
            self.last_bytes = self.info.done;
            self.inner.transfer_update(&self.info);
        }
    }

    fn current(&mut self, name: &str) {
        self.info.current = Some(name.to_string());
    }

    fn finish(mut self, state: TransferState, error: Option<String>) {
        self.info.state = state;
        self.info.error = error;
        self.info.current = None;
        self.info.speed = 0.0;
        self.inner.transfer_finished(&self.info);
    }
}

enum Stop {
    Canceled,
    Failed(String),
}

impl From<Error> for Stop {
    fn from(e: Error) -> Self {
        classify(e.to_string())
    }
}

fn classify(msg: String) -> Stop {
    if msg.contains("reset by peer") || msg.contains("stopped by peer") {
        if msg.contains(&format!("error {CANCEL_CODE}")) {
            Stop::Canceled
        } else {
            Stop::Failed("другое устройство не смогло принять файл".into())
        }
    } else {
        Stop::Failed(humanize(msg))
    }
}

fn humanize(msg: String) -> String {
    if msg.contains("connection lost") || msg.contains("timed out") || msg.contains("closed by peer") {
        "связь с устройством потеряна".to_string()
    } else {
        msg
    }
}

/// Отправляющая сторона. `id` уже зарегистрирован, элемент ленты создан.
pub async fn send(inner: Arc<Inner>, conn: quinn::Connection, info: TransferInfo, items: Vec<LocalItem>, cancel: CancellationToken) {
    let id = info.id.clone();
    let mut t = Tracker::new(inner.clone(), info);
    let res = send_inner(&mut t, &conn, items, &cancel).await;
    inner.cancel_done(&id);
    match res {
        Ok(failed) if failed.is_empty() => t.finish(TransferState::Done, None),
        Ok(failed) => t.finish(TransferState::Partial, Some(format!("не дошло: {}", failed.join(", ")))),
        Err(Stop::Canceled) => t.finish(TransferState::Canceled, None),
        Err(Stop::Failed(m)) if m == "__rejected" => t.finish(TransferState::Rejected, None),
        Err(Stop::Failed(m)) => t.finish(TransferState::Failed, Some(m)),
    }
}

async fn send_inner(t: &mut Tracker, conn: &quinn::Connection, items: Vec<LocalItem>, cancel: &CancellationToken) -> std::result::Result<Vec<String>, Stop> {
    let (mut tx, mut rx) = conn.open_bi().await.map_err(|e| Stop::Failed(humanize(e.to_string())))?;
    let wire = |e: quinn::WriteError| classify(e.to_string());
    tx.write_all(&[TAG_TRANSFER]).await.map_err(|e| classify(e.to_string()))?;
    let offer = Offer { id: t.info.id.clone(), title: t.info.title.clone(), items: items.iter().map(|i| i.offer.clone()).collect() };
    write_frame(&mut tx, &offer).await?;

    let answer: Answer = tokio::select! {
        a = read_frame(&mut rx, MAX_HANDSHAKE) => a?,
        _ = cancel.cancelled() => { abort(&mut tx, &mut rx); return Err(Stop::Canceled); }
    };
    if let Answer::Reject { reason } = answer {
        return Err(Stop::Failed(if reason == "declined" { "__rejected".into() } else { reason }));
    }
    t.set_state(TransferState::Active);

    let mut buf = vec![0u8; CHUNK];
    for (index, item) in items.iter().enumerate() {
        let Some(src) = &item.src else { continue };
        let index = index as u32;
        let mut file = match File::open(src).await {
            Ok(f) => f,
            Err(e) => {
                t.add(item.offer.size);
                write_frame(&mut tx, &FileHead { index, error: Some(e.to_string()) }).await?;
                continue;
            }
        };
        t.current(&item.offer.path);
        write_frame(&mut tx, &FileHead { index, error: None }).await?;
        let mut left = item.offer.size;
        let mut h = blake3::Hasher::new();
        while left > 0 {
            if cancel.is_cancelled() {
                abort(&mut tx, &mut rx);
                return Err(Stop::Canceled);
            }
            let want = (left as usize).min(CHUNK);
            let n = match file.read(&mut buf[..want]).await {
                Ok(n) => n,
                Err(_) => 0,
            };
            if n == 0 {
                // Файл укоротился на лету. Дополняем нулями: кадрирование не ломается,
                // хеш не сойдётся, и получатель честно отбракует именно этот файл.
                let z = vec![0u8; want];
                h.update(b"\xff");
                tx.write_all(&z).await.map_err(wire)?;
                left -= want as u64;
                t.add(want as u64);
                continue;
            }
            h.update(&buf[..n]);
            tokio::select! {
                r = tx.write_all(&buf[..n]) => r.map_err(wire)?,
                _ = cancel.cancelled() => { abort(&mut tx, &mut rx); return Err(Stop::Canceled); }
            }
            left -= n as u64;
            t.add(n as u64);
        }
        tx.write_all(h.finalize().as_bytes()).await.map_err(wire)?;
    }
    // Получатель мог уже всё дочитать и закрыть свою сторону: результат скажет кадр Done.
    let _ = tx.finish();
    let done: TransferDone = tokio::select! {
        d = read_frame(&mut rx, MAX_OFFER) => d?,
        _ = cancel.cancelled() => { abort(&mut tx, &mut rx); return Err(Stop::Canceled); }
    };
    Ok(done.failed)
}

fn abort(tx: &mut quinn::SendStream, rx: &mut quinn::RecvStream) {
    let _ = tx.reset(CANCEL_CODE.into());
    let _ = rx.stop(CANCEL_CODE.into());
}

/// Принимающая сторона: поток уже открыт, байт-тег прочитан.
pub async fn receive(inner: Arc<Inner>, s: SessionRef, mut tx: quinn::SendStream, mut rx: quinn::RecvStream) {
    let limit = if s.kind == PeerKind::Trusted { MAX_OFFER } else { MAX_GUEST_OFFER };
    let offer: Offer = match read_frame(&mut rx, limit).await {
        Ok(o) => o,
        Err(_) => return,
    };
    let refuse = |r: &str| Answer::Reject { reason: r.to_string() };

    let mut plan = Vec::with_capacity(offer.items.len());
    let mut total = 0u64;
    let mut files = 0u32;
    let mut ok = offer.items.len() <= MAX_ITEMS;
    for it in &offer.items {
        match safe_rel_path(&it.path) {
            Some(p) => plan.push(p),
            None => ok = false,
        }
        if !it.dir {
            files += 1;
            match total.checked_add(it.size) {
                Some(v) => total = v,
                None => ok = false,
            }
        }
    }
    if !ok {
        let _ = write_frame(&mut tx, &refuse("в списке файлов недопустимые пути")).await;
        return;
    }

    let id = uuid::Uuid::new_v4().to_string();
    let cancel = CancellationToken::new();
    let info = TransferInfo {
        id: id.clone(),
        peer: s.peer.clone(),
        dir: Direction::In,
        title: crate::sanitize::safe_name(&offer.title).unwrap_or_else(|| "Файлы".into()),
        files,
        total,
        done: 0,
        speed: 0.0,
        state: TransferState::Waiting,
        current: None,
        saved_to: None,
        error: None,
    };
    inner.transfer_register(&info, cancel.clone());
    let mut t = Tracker::new(inner.clone(), info);

    let res = receive_inner(&mut t, &inner, &s, &offer, plan, &mut tx, &mut rx, &cancel).await;
    inner.cancel_done(&id);
    match res {
        Ok(failed) if failed.is_empty() => t.finish(TransferState::Done, None),
        Ok(failed) => t.finish(TransferState::Partial, Some(format!("повреждено или не прочитано: {}", failed.join(", ")))),
        Err(Stop::Canceled) => t.finish(TransferState::Canceled, None),
        Err(Stop::Failed(m)) if m == "__rejected" => t.finish(TransferState::Rejected, None),
        Err(Stop::Failed(m)) => t.finish(TransferState::Failed, Some(m)),
    }
}

#[allow(clippy::too_many_arguments)]
async fn receive_inner(
    t: &mut Tracker,
    inner: &Arc<Inner>,
    s: &SessionRef,
    offer: &Offer,
    plan: Vec<PathBuf>,
    tx: &mut quinn::SendStream,
    rx: &mut quinn::RecvStream,
    cancel: &CancellationToken,
) -> std::result::Result<Vec<String>, Stop> {
    let settings = inner.settings();
    if !(s.kind == PeerKind::Trusted && settings.auto_accept) {
        let decision = inner.ask_offer(&t.info, &s.name);
        // Отправитель мог передумать, пока окно висит: тогда его сторона закроет поток.
        let accepted = tokio::select! {
            r = tokio::time::timeout(OFFER_TIMEOUT, decision) => matches!(r, Ok(Ok(true))),
            _ = cancel.cancelled() => false,
            _ = tx.stopped() => return Err(Stop::Canceled),
        };
        if !accepted {
            let _ = write_frame(tx, &Answer::Reject { reason: "declined".into() }).await;
            let _ = tx.finish();
            return Err(Stop::Failed("__rejected".into()));
        }
    }

    let dl = settings.download_dir.clone();
    std::fs::create_dir_all(&dl).map_err(|e| Stop::Failed(format!("папка загрузок: {e}")))?;
    if let Ok(free) = fs4::available_space(&dl) {
        if free < t.info.total.saturating_add(32 * 1024 * 1024) {
            let m = "на диске получателя мало места".to_string();
            let _ = write_frame(tx, &Answer::Reject { reason: m.clone() }).await;
            let _ = tx.finish();
            return Err(Stop::Failed(m));
        }
    }

    // Верхний уровень получает новое имя, поэтому всё содержимое создаётся внутри
    // свежей папки и чужой файл или симлинк по дороге попасться не может.
    let mut roots: HashMap<OsString, PathBuf> = HashMap::new();
    let mut targets = Vec::with_capacity(plan.len());
    for rel in &plan {
        let mut comps = rel.components();
        let Some(Component::Normal(first)) = comps.next() else {
            return Err(Stop::Failed("недопустимый путь".into()));
        };
        let root = roots.entry(first.to_os_string()).or_insert_with(|| unique_path(&dl.join(first))).clone();
        let rest = comps.as_path();
        targets.push(if rest.as_os_str().is_empty() { root } else { root.join(rest) });
    }
    for (item, target) in offer.items.iter().zip(&targets) {
        if item.dir {
            std::fs::create_dir_all(target).map_err(|e| Stop::Failed(e.to_string()))?;
        }
    }
    t.info.saved_to = Some(if roots.len() == 1 { roots.values().next().cloned().unwrap() } else { dl.clone() });

    write_frame(tx, &Answer::Accept).await?;
    t.set_state(TransferState::Active);

    let mut failed = vec![];
    let mut seen = HashSet::new();
    let mut next_min = 0u32;
    for _ in 0..t.info.files {
        let head: FileHead = tokio::select! {
            h = read_frame(rx, MAX_HANDSHAKE) => h?,
            _ = cancel.cancelled() => { abort(tx, rx); return Err(Stop::Canceled); }
        };
        let idx = head.index as usize;
        let item = offer.items.get(idx).filter(|i| !i.dir && head.index >= next_min && seen.insert(idx));
        let Some(item) = item else {
            abort(tx, rx);
            return Err(Stop::Failed("нарушен порядок файлов".into()));
        };
        next_min = head.index + 1;
        if head.error.is_some() {
            t.add(item.size);
            failed.push(item.path.clone());
            continue;
        }
        t.current(&item.path);
        match receive_file(t, item, &targets[idx], rx, cancel).await {
            Ok(true) => {}
            Ok(false) => failed.push(item.path.clone()),
            Err(Stop::Canceled) => {
                abort(tx, rx);
                return Err(Stop::Canceled);
            }
            Err(e) => {
                let _ = tx.reset(FAIL_CODE.into());
                let _ = rx.stop(FAIL_CODE.into());
                return Err(e);
            }
        }
    }
    write_frame(tx, &TransferDone { failed: failed.clone() }).await?;
    let _ = tx.finish();
    // Дочитываем FIN, иначе при закрытии потока уйдёт STOP_SENDING и отправитель
    // примет его за отмену, пока ещё дописывает хвост.
    let _ = tokio::time::timeout(Duration::from_secs(5), rx.read_to_end(16)).await;
    Ok(failed)
}

async fn receive_file(t: &mut Tracker, item: &OfferItem, target: &Path, rx: &mut quinn::RecvStream, cancel: &CancellationToken) -> std::result::Result<bool, Stop> {
    if let Some(parent) = target.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|e| Stop::Failed(e.to_string()))?;
    }
    let final_path = unique_path(target);
    let part = part_of(&final_path);
    let res = receive_body(t, item, &part, rx, cancel).await;
    let matches_hash = match res {
        Ok(v) => v,
        Err(e) => {
            let _ = tokio::fs::remove_file(&part).await;
            return Err(e);
        }
    };
    if !matches_hash {
        let _ = tokio::fs::remove_file(&part).await;
        return Ok(false);
    }
    tokio::fs::rename(&part, &final_path).await.map_err(|e| Stop::Failed(e.to_string()))?;
    if let Some(ms) = item.mtime {
        if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&final_path) {
            let _ = f.set_modified(SystemTime::UNIX_EPOCH + Duration::from_millis(ms));
        }
    }
    mark_from_network(&final_path);
    Ok(true)
}

async fn receive_body(t: &mut Tracker, item: &OfferItem, part: &Path, rx: &mut quinn::RecvStream, cancel: &CancellationToken) -> std::result::Result<bool, Stop> {
    let mut file = tokio::fs::OpenOptions::new().write(true).create_new(true).open(part).await.map_err(|e| Stop::Failed(format!("{}: {e}", part.display())))?;
    let mut left = item.size;
    let mut h = blake3::Hasher::new();
    while left > 0 {
        let chunk = tokio::select! {
            c = rx.read_chunk((left as usize).min(1024 * 1024), true) => c.map_err(|e| classify(e.to_string()))?,
            _ = cancel.cancelled() => return Err(Stop::Canceled),
        };
        let Some(chunk) = chunk else { return Err(Stop::Failed("поток оборвался посреди файла".into())) };
        h.update(&chunk.bytes);
        file.write_all(&chunk.bytes).await.map_err(|e| Stop::Failed(format!("запись на диск: {e}")))?;
        left -= chunk.bytes.len() as u64;
        t.add(chunk.bytes.len() as u64);
    }
    file.flush().await.map_err(|e| Stop::Failed(format!("запись на диск: {e}")))?;
    drop(file);
    let mut want = [0u8; 32];
    rx.read_exact(&mut want).await.map_err(|e| classify(e.to_string()))?;
    Ok(h.finalize() == blake3::Hash::from_bytes(want))
}

/// Mark-of-the-Web: для Windows полученный файл — из интернета, SmartScreen его проверит.
#[cfg(windows)]
pub fn mark_from_network(path: &Path) {
    let mut s = path.as_os_str().to_os_string();
    s.push(":Zone.Identifier");
    let _ = std::fs::write(PathBuf::from(s), "[ZoneTransfer]\r\nZoneId=3\r\n");
}

#[cfg(not(windows))]
pub fn mark_from_network(_: &Path) {}

pub fn new_out_info(peer: &str, title: String, files: u32, total: u64) -> TransferInfo {
    TransferInfo {
        id: uuid::Uuid::new_v4().to_string(),
        peer: peer.to_string(),
        dir: Direction::Out,
        title,
        files,
        total,
        done: 0,
        speed: 0.0,
        state: TransferState::Waiting,
        current: None,
        saved_to: None,
        error: None,
    }
}
