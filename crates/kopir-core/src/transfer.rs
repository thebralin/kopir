//! Передача файлов. Один QUIC-поток на всю передачу, файлы идут подряд без подтверждений
//! на каждый: тысячи мелких файлов не упираются в RTT. У каждого файла свой BLAKE3 в конце.
//!
//! Между своими устройствами обрыв связи не губит передачу: она встаёт на паузу и сама
//! продолжается с того же места, когда устройство снова на связи (см. `resume`).

use crate::model::*;
use crate::node::{Inner, SessionRef};
use crate::proto::*;
use crate::resume::{in_key, remove_empty_tree, InEntry, InFile, OutEntry, SavedItem};
use crate::sanitize::{part_of, safe_rel_path, unique_path};
use crate::source::{self, FileSource};
use crate::{err, now_ms, Error, Result};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

const CHUNK: usize = 512 * 1024;
const CANCEL_CODE: u32 = 1;
const FAIL_CODE: u32 = 2;
const OFFER_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_ITEMS: usize = 2_000_000;
const MAX_GUEST_OFFER: usize = 8 * 1024 * 1024;
/// Файлы крупнее этого записываются в журнал сразу, как начались: их стоит докачивать.
const JOURNAL_BIG: u64 = 16 * 1024 * 1024;
const LOST_TEXT: &str = "связь с устройством потеряна";
/// Ответ получателя, который ещё не закрыл прошлую попытку той же передачи.
const BUSY: &str = "busy";

pub struct LocalItem {
    pub src: Option<PathBuf>,
    pub offer: OfferItem,
}

fn mtime_ms(m: &std::fs::Metadata) -> Option<u64> {
    m.modified().ok()?.duration_since(SystemTime::UNIX_EPOCH).ok().map(|d| d.as_millis() as u64)
}

/// Разворачивает выбранные файлы и папки в плоский список. Симлинки не разыменовываем.
pub fn expand(paths: &[PathBuf], source: Option<&dyn FileSource>) -> Result<Vec<LocalItem>> {
    let mut items = vec![];
    for p in paths {
        if let Some(list) = source.and_then(|s| s.expand(p)) {
            items.extend(list?);
            continue;
        }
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

/// Одно выбранное называем по имени, несколько — числом файлов.
pub fn title_of(items: &[LocalItem], picked: usize, files: usize) -> String {
    match items.first() {
        Some(i) if picked == 1 => i.offer.path.split('/').next().unwrap_or_default().to_string(),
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

    /// Уже имеющиеся байты: прогресс сдвигается, скорость от них не прыгает.
    fn skip(&mut self, n: u64) {
        self.info.done += n;
        self.last_bytes = self.info.done;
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
    /// Пропала связь. Между своими устройствами это пауза, а не конец.
    Lost,
    Failed(String),
}

impl From<Error> for Stop {
    fn from(e: Error) -> Self {
        classify(e.to_string())
    }
}

fn classify(msg: String) -> Stop {
    if msg.contains("stream reset by peer") || msg.contains("stopped by peer") {
        if msg.contains(&format!("error {CANCEL_CODE}")) {
            Stop::Canceled
        } else {
            Stop::Failed("другое устройство не смогло принять файл".into())
        }
    } else if is_lost(&msg) {
        Stop::Lost
    } else {
        Stop::Failed(msg)
    }
}

/// Ошибки соединения целиком, а не одного потока: таймаут, закрытие, сброс.
fn is_lost(m: &str) -> bool {
    ["connection lost", "timed out", "closed by peer", "aborted by peer", "reset by peer", "connection closed"].iter().any(|x| m.contains(x)) || m.ends_with("closed")
}

fn other_io(e: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(e.to_string())
}

/// Отправляющая сторона. `id` уже зарегистрирован, элемент ленты создан.
pub async fn send(inner: Arc<Inner>, conn: quinn::Connection, info: TransferInfo, items: Vec<LocalItem>, cancel: CancellationToken) {
    send_with(inner, conn, info, items, false, cancel).await
}

/// То же, но `batch` просит получателя сложить пачку в отдельную папку с датой и временем.
pub async fn send_with(inner: Arc<Inner>, conn: quinn::Connection, info: TransferInfo, items: Vec<LocalItem>, batch: bool, cancel: CancellationToken) {
    send_job(inner, conn, info, items, batch, false, cancel).await
}

/// Продолжение прерванной передачи из журнала.
pub(crate) async fn resume_send(inner: Arc<Inner>, entry: OutEntry) {
    let Ok(conn) = inner.conn(&entry.info.peer) else {
        inner.running_done(&entry.info.id);
        return;
    };
    let mut info = entry.info;
    info.state = TransferState::Waiting;
    info.speed = 0.0;
    info.error = None;
    info.current = None;
    info.done = 0;
    let cancel = CancellationToken::new();
    inner.transfer_resume_register(&info, cancel.clone());
    let items = entry.items.into_iter().map(|i| LocalItem { src: i.src, offer: i.offer }).collect();
    send_job(inner, conn, info, items, entry.batch, true, cancel).await
}

async fn send_job(inner: Arc<Inner>, conn: quinn::Connection, info: TransferInfo, items: Vec<LocalItem>, batch: bool, resume: bool, cancel: CancellationToken) {
    let id = info.id.clone();
    let trusted = inner.is_trusted(&info.peer);
    inner.running_add(&id);
    if trusted && !resume {
        let saved = items.iter().map(|i| SavedItem { src: i.src.clone(), offer: i.offer.clone() }).collect();
        inner.outbox_put(OutEntry { info: info.clone(), items: saved, batch, updated: now_ms() });
    }
    let mut t = Tracker::new(inner.clone(), info);
    let res = send_inner(&mut t, &conn, &items, batch, resume, &cancel).await;
    inner.cancel_done(&id);
    let (state, error) = match res {
        Ok(failed) if failed.is_empty() => (TransferState::Done, None),
        Ok(failed) => (TransferState::Partial, Some(format!("не дошло: {}", failed.join(", ")))),
        // Запись могли убрать, пока шла попытка: отмена с той стороны или «Забыть».
        Err(Stop::Lost) if trusted && inner.outbox_has(&id) => (TransferState::Paused, None),
        Err(Stop::Lost) => (TransferState::Failed, Some(LOST_TEXT.into())),
        Err(Stop::Canceled) => (TransferState::Canceled, None),
        // Продолжение отклоняется, только если там передачу отменили.
        Err(Stop::Failed(m)) if m == "__rejected" && resume => (TransferState::Canceled, None),
        Err(Stop::Failed(m)) if m == "__rejected" => (TransferState::Rejected, None),
        Err(Stop::Failed(m)) => (TransferState::Failed, Some(m)),
    };
    if state == TransferState::Paused {
        let mut i = t.info.clone();
        i.state = state;
        inner.outbox_pause(&id, &i);
    } else {
        inner.outbox_remove(&id);
    }
    inner.running_done(&id);
    t.finish(state, error);
}

async fn send_inner(t: &mut Tracker, conn: &quinn::Connection, items: &[LocalItem], batch: bool, resume: bool, cancel: &CancellationToken) -> std::result::Result<Vec<String>, Stop> {
    let (mut tx, mut rx) = conn.open_bi().await.map_err(|e| classify(e.to_string()))?;
    let wire = |e: quinn::WriteError| classify(e.to_string());
    tx.write_all(&[TAG_TRANSFER]).await.map_err(|e| classify(e.to_string()))?;
    let offer = Offer { id: t.info.id.clone(), title: t.info.title.clone(), items: items.iter().map(|i| i.offer.clone()).collect(), batch, resume };
    write_frame(&mut tx, &offer).await?;

    let answer: Answer = tokio::select! {
        a = read_frame(&mut rx, MAX_HANDSHAKE) => a?,
        _ = cancel.cancelled() => { abort(&mut tx, &mut rx); return Err(Stop::Canceled); }
    };
    let have: HashMap<u32, Have> = match answer {
        Answer::Accept { have } => have.into_iter().map(|h| (h.index, h)).collect(),
        Answer::Reject { reason } if reason == BUSY => return Err(Stop::Lost),
        Answer::Reject { reason } => return Err(Stop::Failed(if reason == "declined" { "__rejected".into() } else { reason })),
    };
    let complete = |index: u32, item: &LocalItem| have.get(&index).is_some_and(|h| h.hash.is_none() && h.offset == item.offer.size && !item.offer.dir);
    t.info.done = 0;
    for (i, item) in items.iter().enumerate() {
        if complete(i as u32, item) {
            t.skip(item.offer.size);
        }
    }
    t.set_state(TransferState::Active);

    let mut buf = vec![0u8; CHUNK];
    for (index, item) in items.iter().enumerate() {
        let Some(src) = &item.src else { continue };
        let index = index as u32;
        if complete(index, item) {
            continue;
        }
        let prefix = have.get(&index).and_then(|h| h.hash.clone().map(|x| (h.offset, x)));
        let (mut file, mut h, start) = match open_from(t.inner.clone(), src.clone(), prefix).await {
            Ok(v) => v,
            Err(e) => {
                t.add(item.offer.size);
                write_frame(&mut tx, &FileHead { index, error: Some(e.to_string()), offset: 0 }).await?;
                continue;
            }
        };
        t.current(&item.offer.path);
        write_frame(&mut tx, &FileHead { index, error: None, offset: start }).await?;
        t.skip(start);
        let mut left = item.offer.size.saturating_sub(start);
        while left > 0 {
            if cancel.is_cancelled() {
                abort(&mut tx, &mut rx);
                return Err(Stop::Canceled);
            }
            let want = (left as usize).min(CHUNK);
            let n = file.read(&mut buf[..want]).await.unwrap_or(0);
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

/// Открывает файл для отправки. Если у получателя есть начало, сверяет его хеш со своим:
/// совпало — продолжаем с этого места, нет (файл изменили) — шлём файл целиком заново.
async fn open_from(inner: Arc<Inner>, src: PathBuf, prefix: Option<(u64, String)>) -> std::io::Result<(File, blake3::Hasher, u64)> {
    tokio::task::spawn_blocking(move || {
        use std::io::{Read, Seek, SeekFrom};
        let mut f = source::open(inner.cfg.source.as_deref(), &src)?;
        let mut h = blake3::Hasher::new();
        if let Some((off, want)) = prefix.filter(|(off, _)| *off > 0) {
            let mut left = off;
            let mut buf = vec![0u8; 1024 * 1024];
            let mut whole = true;
            while left > 0 {
                let want = (left as usize).min(buf.len());
                let n = f.read(&mut buf[..want])?;
                if n == 0 {
                    whole = false;
                    break;
                }
                h.update(&buf[..n]);
                left -= n as u64;
            }
            if whole && h.finalize().to_hex().as_str() == want {
                return Ok((File::from_std(f), h, off));
            }
            h = blake3::Hasher::new();
            f.seek(SeekFrom::Start(0))?;
        }
        Ok((File::from_std(f), h, 0))
    })
    .await
    .map_err(other_io)?
}

/// Длина и хеш того, что уже лежит в `.kopirpart`.
async fn hash_prefix(path: PathBuf) -> std::io::Result<(u64, blake3::Hasher)> {
    tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut f = std::fs::File::open(&path)?;
        let mut h = blake3::Hasher::new();
        let mut buf = vec![0u8; 1024 * 1024];
        let mut len = 0u64;
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
            len += n as u64;
        }
        Ok((len, h))
    })
    .await
    .map_err(other_io)?
}

fn abort(tx: &mut quinn::SendStream, rx: &mut quinn::RecvStream) {
    let _ = tx.reset(CANCEL_CODE.into());
    let _ = rx.stop(CANCEL_CODE.into());
}

/// Запись о входящей передаче на диске. Пишется не чаще раза в секунду, кроме важных
/// моментов: начало крупного файла, пауза.
struct Journal {
    inner: Arc<Inner>,
    key: String,
    entry: Option<InEntry>,
    last: Instant,
}

impl Journal {
    fn start(&mut self, e: InEntry) {
        self.entry = Some(e);
        self.save(true);
    }

    fn file_started(&mut self, idx: u32, path: PathBuf, force: bool) {
        if let Some(e) = &mut self.entry {
            e.files.insert(idx, InFile { path, complete: false });
            self.save(force);
        }
    }

    fn file_done(&mut self, idx: u32) {
        if let Some(e) = &mut self.entry {
            if let Some(f) = e.files.get_mut(&idx) {
                f.complete = true;
            }
            self.save(false);
        }
    }

    fn file_dropped(&mut self, idx: u32) {
        if let Some(e) = &mut self.entry {
            e.files.remove(&idx);
            self.save(false);
        }
    }

    fn save(&mut self, force: bool) {
        if !force && self.last.elapsed() < Duration::from_secs(1) {
            return;
        }
        if let Some(e) = &mut self.entry {
            e.updated = now_ms();
            self.inner.inbox_put(&self.key, e.clone());
        }
        self.last = Instant::now();
    }

    fn pause(&mut self, info: &TransferInfo) {
        if let Some(e) = &mut self.entry {
            e.info = info.clone();
            e.info.state = TransferState::Paused;
            e.info.speed = 0.0;
            e.info.current = None;
        }
        self.save(true);
    }

    fn close(&mut self) {
        if self.entry.take().is_some() {
            self.inner.inbox_remove(&self.key);
        }
    }
}

/// Принимающая сторона: поток уже открыт, байт-тег прочитан.
pub async fn receive(inner: Arc<Inner>, s: SessionRef, mut tx: quinn::SendStream, mut rx: quinn::RecvStream) {
    let trusted = s.kind == PeerKind::Trusted;
    let limit = if trusted { MAX_OFFER } else { MAX_GUEST_OFFER };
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

    // Прошлая попытка той же передачи могла ещё не заметить обрыв: её надо дождаться,
    // иначе обе станут писать в один и тот же `.kopirpart`.
    let key = in_key(&s.peer, &offer.id);
    if trusted {
        let mut waited = 0;
        while !inner.receiving_try(&key) {
            waited += 1;
            if waited > 250 {
                let _ = write_frame(&mut tx, &refuse(BUSY)).await;
                let _ = tx.finish();
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    let release = |inner: &Arc<Inner>| {
        if trusted {
            inner.receiving_done(&key);
        }
    };

    let mut entry = if trusted && offer.resume { inner.inbox_get(&key) } else { None };
    if entry.as_ref().is_some_and(|e| e.canceled) {
        inner.inbox_remove(&key);
        let _ = write_frame(&mut tx, &refuse("declined")).await;
        let _ = tx.finish();
        release(&inner);
        return;
    }
    // Состав передачи обязан совпасть, иначе это уже что-то другое.
    if let Some(e) = &entry {
        let same = e.items.len() == offer.items.len() && e.items.iter().zip(&offer.items).all(|(a, b)| a.path == b.path && a.dir == b.dir);
        if !same {
            e.discard_parts();
            inner.inbox_remove(&key);
            entry = None;
        }
    }

    let cancel = CancellationToken::new();
    let info = match &entry {
        Some(e) => {
            let mut i = e.info.clone();
            i.state = TransferState::Waiting;
            i.speed = 0.0;
            i.error = None;
            i.current = None;
            i.done = 0;
            inner.transfer_resume_register(&i, cancel.clone());
            i
        }
        None => {
            let i = TransferInfo {
                id: uuid::Uuid::new_v4().to_string(),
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
            inner.transfer_register(&i, cancel.clone());
            i
        }
    };
    let id = info.id.clone();
    let mut t = Tracker::new(inner.clone(), info);
    let mut j = Journal { inner: inner.clone(), key: key.clone(), entry: None, last: Instant::now() };

    let mut batch_dir = None;
    let res = receive_inner(&mut t, &inner, &s, &offer, plan, &mut tx, &mut rx, &cancel, &mut j, entry, &mut batch_dir).await;
    inner.cancel_done(&id);
    let (state, error) = match res {
        Ok(failed) if failed.is_empty() => (TransferState::Done, None),
        Ok(failed) => (TransferState::Partial, Some(format!("повреждено или не прочитано: {}", failed.join(", ")))),
        Err(Stop::Lost) if j.entry.is_some() => (TransferState::Paused, None),
        Err(Stop::Lost) => (TransferState::Failed, Some(LOST_TEXT.into())),
        Err(Stop::Canceled) => (TransferState::Canceled, None),
        Err(Stop::Failed(m)) if m == "__rejected" => (TransferState::Rejected, None),
        Err(Stop::Failed(m)) => (TransferState::Failed, Some(m)),
    };
    if state == TransferState::Paused {
        j.pause(&t.info);
    } else {
        j.close();
        if matches!(state, TransferState::Canceled | TransferState::Failed) {
            // Отменённая или сорванная пачка не оставляет пустую папку с датой.
            if let Some(d) = &batch_dir {
                remove_empty_tree(d);
            }
        }
    }
    release(&inner);
    t.finish(state, error);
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
    j: &mut Journal,
    resumed: Option<InEntry>,
    batch_dir: &mut Option<PathBuf>,
) -> std::result::Result<Vec<String>, Stop> {
    let settings = inner.settings();
    // Продолжение уже было принято, второй раз не спрашиваем.
    if resumed.is_none() && !(s.kind == PeerKind::Trusted && settings.auto_accept) {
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

    let mut have = vec![];
    let mut partial: HashMap<u32, (PathBuf, u64, blake3::Hasher)> = HashMap::new();
    let mut skip: HashSet<u32> = HashSet::new();
    let targets = match resumed {
        Some(e) => {
            *batch_dir = e.batch_dir.clone();
            for (item, target) in offer.items.iter().zip(&e.targets) {
                if item.dir {
                    std::fs::create_dir_all(target).map_err(|e| Stop::Failed(e.to_string()))?;
                }
            }
            let targets = e.targets.clone();
            let files = e.files.clone();
            j.start(e);
            let mut skipped = 0u64;
            for (idx, f) in files {
                let item = offer.items.get(idx as usize);
                let old = j.entry.as_ref().and_then(|e| e.items.get(idx as usize));
                let same = match (item, old) {
                    (Some(a), Some(b)) => !a.dir && a.size == b.size && a.mtime == b.mtime,
                    _ => false,
                };
                let part = part_of(&f.path);
                if !same {
                    if !f.complete {
                        let _ = std::fs::remove_file(&part);
                    }
                    j.file_dropped(idx);
                    continue;
                }
                let size = item.map(|i| i.size).unwrap_or(0);
                if f.complete {
                    if std::fs::metadata(&f.path).is_ok_and(|m| m.len() == size) {
                        have.push(Have { index: idx, offset: size, hash: None });
                        skip.insert(idx);
                        skipped += size;
                    } else {
                        j.file_dropped(idx);
                    }
                    continue;
                }
                match hash_prefix(part.clone()).await {
                    Ok((len, h)) if len <= size => {
                        have.push(Have { index: idx, offset: len, hash: Some(h.finalize().to_hex().to_string()) });
                        partial.insert(idx, (f.path.clone(), len, h));
                    }
                    _ => {
                        let _ = std::fs::remove_file(&part);
                        j.file_dropped(idx);
                    }
                }
            }
            let left = t.info.total.saturating_sub(skipped + partial.values().map(|p| p.1).sum::<u64>());
            if let Ok(free) = fs4::available_space(targets.first().and_then(|p| p.parent()).unwrap_or(Path::new("."))) {
                if free < left.saturating_add(32 * 1024 * 1024) {
                    let m = "на диске получателя мало места".to_string();
                    let _ = write_frame(tx, &Answer::Reject { reason: m.clone() }).await;
                    let _ = tx.finish();
                    return Err(Stop::Failed(m));
                }
            }
            t.skip(skipped);
            targets
        }
        None => {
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
            let dl = if offer.batch {
                let d = crate::sanitize::batch_dir(&dl);
                std::fs::create_dir_all(&d).map_err(|e| Stop::Failed(format!("папка для пачки: {e}")))?;
                *batch_dir = Some(d.clone());
                d
            } else {
                dl
            };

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
            // «Показать в папке» выделяет то, что пришло. У пачки из нескольких частей открываем
            // её папку изнутри, выделив первую часть, а не саму папку загрузок.
            let first_root = targets.first().and_then(|p| top_of(&dl, p));
            t.info.saved_to = Some(match first_root {
                Some(r) if roots.len() == 1 || offer.batch => r,
                _ => dl.clone(),
            });
            if s.kind == PeerKind::Trusted {
                j.start(InEntry {
                    info: t.info.clone(),
                    peer: s.peer.clone(),
                    offer_id: offer.id.clone(),
                    items: offer.items.clone(),
                    targets: targets.clone(),
                    batch_dir: batch_dir.clone(),
                    files: Default::default(),
                    updated: now_ms(),
                    canceled: false,
                });
            }
            targets
        }
    };

    write_frame(tx, &Answer::Accept { have }).await?;
    t.set_state(TransferState::Active);

    let mut failed = vec![];
    let mut seen = skip.clone();
    let mut next_min = 0u32;
    let expected = t.info.files.saturating_sub(skip.len() as u32);
    for _ in 0..expected {
        let head: FileHead = tokio::select! {
            h = read_frame(rx, MAX_HANDSHAKE) => h?,
            _ = cancel.cancelled() => { abort(tx, rx); return Err(Stop::Canceled); }
        };
        let idx = head.index as usize;
        let item = offer.items.get(idx).filter(|i| !i.dir && head.index >= next_min && seen.insert(head.index));
        let Some(item) = item else {
            abort(tx, rx);
            return Err(Stop::Failed("нарушен порядок файлов".into()));
        };
        next_min = head.index + 1;
        let prev = partial.remove(&head.index);
        if head.error.is_some() {
            if let Some((p, _, _)) = &prev {
                let _ = std::fs::remove_file(part_of(p));
                j.file_dropped(head.index);
            }
            t.add(item.size);
            failed.push(item.path.clone());
            continue;
        }
        // Отправитель продолжает с нашего места или начинает файл заново, третьего не дано.
        let start = match (head.offset, prev) {
            (0, Some((p, _, _))) => Some((p, 0, blake3::Hasher::new())),
            (0, None) => None,
            (o, Some(prev)) if o == prev.1 => Some(prev),
            _ => {
                abort(tx, rx);
                return Err(Stop::Failed("отправитель продолжил не с того места".into()));
            }
        };
        t.current(&item.path);
        match receive_file(t, head.index, item, &targets[idx], rx, cancel, start, j).await {
            Ok(true) => {}
            Ok(false) => failed.push(item.path.clone()),
            Err(Stop::Canceled) => {
                abort(tx, rx);
                return Err(Stop::Canceled);
            }
            Err(Stop::Lost) => return Err(Stop::Lost),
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

#[allow(clippy::too_many_arguments)]
async fn receive_file(
    t: &mut Tracker,
    idx: u32,
    item: &OfferItem,
    target: &Path,
    rx: &mut quinn::RecvStream,
    cancel: &CancellationToken,
    start: Option<(PathBuf, u64, blake3::Hasher)>,
    j: &mut Journal,
) -> std::result::Result<bool, Stop> {
    if let Some(parent) = target.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|e| Stop::Failed(e.to_string()))?;
    }
    let (final_path, offset, h) = start.unwrap_or_else(|| (unique_path(target), 0, blake3::Hasher::new()));
    let part = part_of(&final_path);
    j.file_started(idx, final_path.clone(), item.size >= JOURNAL_BIG);
    t.skip(offset);
    let res = receive_body(t, item, &part, offset, h, rx, cancel).await;
    let matches_hash = match res {
        Ok(v) => v,
        // Недокачанное остаётся до продолжения.
        Err(Stop::Lost) if j.entry.is_some() => {
            j.save(true);
            return Err(Stop::Lost);
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&part).await;
            j.file_dropped(idx);
            return Err(e);
        }
    };
    if !matches_hash {
        let _ = tokio::fs::remove_file(&part).await;
        j.file_dropped(idx);
        return Ok(false);
    }
    tokio::fs::rename(&part, &final_path).await.map_err(|e| Stop::Failed(e.to_string()))?;
    if let Some(ms) = item.mtime {
        if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&final_path) {
            let _ = f.set_modified(SystemTime::UNIX_EPOCH + Duration::from_millis(ms));
        }
    }
    mark_from_network(&final_path);
    j.file_done(idx);
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
async fn receive_body(
    t: &mut Tracker,
    item: &OfferItem,
    part: &Path,
    offset: u64,
    mut h: blake3::Hasher,
    rx: &mut quinn::RecvStream,
    cancel: &CancellationToken,
) -> std::result::Result<bool, Stop> {
    let disk = |e: std::io::Error| Stop::Failed(format!("запись на диск: {e}"));
    let mut file = if offset == 0 {
        tokio::fs::OpenOptions::new().write(true).create(true).truncate(true).open(part).await.map_err(|e| Stop::Failed(format!("{}: {e}", part.display())))?
    } else {
        let mut f = tokio::fs::OpenOptions::new().write(true).open(part).await.map_err(|e| Stop::Failed(format!("{}: {e}", part.display())))?;
        f.set_len(offset).await.map_err(disk)?;
        f.seek(std::io::SeekFrom::Start(offset)).await.map_err(disk)?;
        f
    };
    let mut left = item.size.saturating_sub(offset);
    while left > 0 {
        let chunk = tokio::select! {
            c = rx.read_chunk((left as usize).min(1024 * 1024), true) => c.map_err(|e| classify(e.to_string())),
            _ = cancel.cancelled() => Err(Stop::Canceled),
        };
        let chunk = match chunk {
            Ok(Some(c)) => c,
            Ok(None) => return Err(Stop::Failed("поток оборвался посреди файла".into())),
            Err(e) => {
                // Всё записанное должно оказаться на диске: с него продолжим.
                let _ = file.flush().await;
                return Err(e);
            }
        };
        h.update(&chunk.bytes);
        file.write_all(&chunk.bytes).await.map_err(disk)?;
        left -= chunk.bytes.len() as u64;
        t.add(chunk.bytes.len() as u64);
    }
    file.flush().await.map_err(disk)?;
    drop(file);
    let mut want = [0u8; 32];
    rx.read_exact(&mut want).await.map_err(|e| classify(e.to_string()))?;
    Ok(h.finalize() == blake3::Hash::from_bytes(want))
}

/// Верхний элемент пути `p` внутри `base`: `base/a/b/c` → `base/a`.
fn top_of(base: &Path, p: &Path) -> Option<PathBuf> {
    let first = p.strip_prefix(base).ok()?.components().next()?;
    Some(base.join(first))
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
