//! Узел: QUIC-эндпоинт, сессии, сопряжение и всё, что склеивает модули.

use crate::discovery::{self, Beacon};
use crate::guest::GuestWeb;
use crate::identity::{short_id, Identity};
use crate::model::*;
use crate::notes::{Note, NotesDb};
use crate::proto::*;
use crate::source::FileSource;
use crate::resume::{in_key, DropNotice, InEntry, OutEntry, ResumeDb, KEEP};
use crate::store::JsonFile;
use crate::{err, net, now_ms, tls, transfer, Error, Result};
use rand::Rng;
use serde::{Deserialize, Serialize};
use spake2::{Ed25519Group, Identity as SpakeId, Password, Spake2};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio_util::sync::CancellationToken;

pub const DEFAULT_QUIC_PORT: u16 = 47821;
pub const DEFAULT_DISCOVERY_PORT: u16 = 47820;
pub const DEFAULT_GUEST_PORT: u16 = 47822;

const PAIR_ATTEMPTS: u32 = 3;
const PAIR_TIMEOUT: Duration = Duration::from_secs(120);
const GUEST_TIMEOUT: Duration = Duration::from_secs(60);
const DIAL_TIMEOUT: Duration = Duration::from_secs(5);
const NEARBY_TTL: Duration = Duration::from_secs(10);
const PROMPT_COOLDOWN: Duration = Duration::from_secs(5);
const TIMELINE_CAP: usize = 3000;
const MAX_TEXT: usize = 1024 * 1024;
const MAX_NEARBY: usize = 128;
const MAX_GUEST_MSG: usize = 2 * 1024 * 1024;
const HANDSHAKE_STEP: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub struct NodeConfig {
    pub data_dir: PathBuf,
    pub default_download_dir: PathBuf,
    pub quic_port: u16,
    pub discovery_port: u16,
    pub guest_port: u16,
    pub discovery: bool,
    /// Дополнительные адреса для маяков. Нужны тестам на одной машине.
    pub extra_targets: Vec<Ipv4Addr>,
    /// Имя при первом запуске. Без него берётся сетевое имя машины.
    pub default_name: Option<String>,
    /// Как читать файлы, у которых нет обычного пути (Android).
    pub source: Option<Arc<dyn FileSource>>,
    pub stop: CancellationToken,
}

impl NodeConfig {
    pub fn new(data_dir: PathBuf, default_download_dir: PathBuf) -> Self {
        Self {
            data_dir,
            default_download_dir,
            quic_port: DEFAULT_QUIC_PORT,
            discovery_port: DEFAULT_DISCOVERY_PORT,
            guest_port: DEFAULT_GUEST_PORT,
            discovery: true,
            extra_targets: vec![],
            default_name: None,
            source: None,
            stop: CancellationToken::new(),
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct TrustedDb {
    peers: BTreeMap<String, TrustedPeer>,
}

struct Session {
    sid: u64,
    conn: quinn::Connection,
    name: String,
    os: String,
    kind: PeerKind,
    dialer: String,
}

/// Что нужно приёмнику файлов о собеседнике.
#[derive(Clone)]
pub struct SessionRef {
    pub peer: String,
    pub name: String,
    pub kind: PeerKind,
}

struct NearbyPeer {
    name: String,
    os: String,
    addr: SocketAddrV4,
    seen: Instant,
}

pub(crate) struct State {
    settings: JsonFile<Settings>,
    trusted: JsonFile<TrustedDb>,
    notes: JsonFile<NotesDb>,
    timeline: Vec<TimelineItem>,
    sessions: HashMap<String, Session>,
    nearby: HashMap<String, NearbyPeer>,
    transfers: HashMap<String, TransferInfo>,
    code_inputs: HashMap<String, mpsc::UnboundedSender<Option<String>>>,
    pair_cancels: HashMap<String, CancellationToken>,
    guest_prompts: HashMap<String, oneshot::Sender<bool>>,
    offers: HashMap<String, oneshot::Sender<bool>>,
    cancels: HashMap<String, CancellationToken>,
    prompt_cooldown: HashMap<IpAddr, Instant>,
    prompt_active: bool,
    dialing: HashSet<String>,
    dial_pause: HashMap<String, Instant>,
    guest_web: Option<Arc<GuestWeb>>,
    resume: JsonFile<ResumeDb>,
    /// Исходящие передачи, которые идут прямо сейчас (в том числе продолжения).
    running: HashSet<String>,
    /// Входящие передачи по ключу журнала, которые идут прямо сейчас.
    receiving: HashSet<String>,
}

pub struct Inner {
    pub cfg: NodeConfig,
    pub identity: Identity,
    pub probe: Notify,
    endpoint: quinn::Endpoint,
    client_cfg: quinn::ClientConfig,
    events: mpsc::UnboundedSender<Event>,
    state: Mutex<State>,
    scan: AtomicBool,
    sid: AtomicU64,
    port: u16,
    timeline_path: PathBuf,
    os: String,
    #[cfg(unix)]
    fds: Mutex<Vec<i32>>,
}

#[derive(Clone)]
pub struct Node {
    pub inner: Arc<Inner>,
}

fn bind_udp(port: u16) -> std::io::Result<std::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let try_bind = |p: u16| -> std::io::Result<std::net::UdpSocket> {
        let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        let _ = s.set_recv_buffer_size(8 * 1024 * 1024);
        let _ = s.set_send_buffer_size(8 * 1024 * 1024);
        let a: SocketAddr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, p).into();
        s.bind(&a.into())?;
        Ok(s.into())
    };
    try_bind(port).or_else(|_| try_bind(0))
}

fn os_name() -> String {
    match std::env::consts::OS {
        "windows" => "windows",
        "linux" => "linux",
        "macos" => "macos",
        "android" => "android",
        other => other,
    }
    .to_string()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 || s.len() > 4096 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

fn pair_mac(key: &[u8], role: &str, client: &str, server: &str) -> [u8; 32] {
    let k = blake3::derive_key("kopir pair confirm v1", key);
    let mut h = blake3::Hasher::new_keyed(&k);
    h.update(role.as_bytes());
    h.update(client.as_bytes());
    h.update(server.as_bytes());
    *h.finalize().as_bytes()
}

/// Короткий код сверки для гостей: выводится из TLS-сессии, у MITM он будет другим.
fn session_sas(conn: &quinn::Connection) -> String {
    let mut out = [0u8; 8];
    if conn.export_keying_material(&mut out, b"kopir sas v1", b"").is_err() {
        return "----".into();
    }
    format!("{:04}", u64::from_be_bytes(out) % 10_000)
}

fn parse_target(s: &str) -> Result<SocketAddr> {
    let s = s.trim();
    if let Ok(a) = s.parse::<SocketAddr>() {
        return Ok(a);
    }
    if let Ok(ip) = s.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, DEFAULT_QUIC_PORT));
    }
    err("нужен адрес вида 192.168.1.5 или 192.168.1.5:47821")
}

impl Node {
    pub async fn start(cfg: NodeConfig) -> Result<(Node, mpsc::UnboundedReceiver<Event>)> {
        std::fs::create_dir_all(&cfg.data_dir)?;
        let identity = Identity::load_or_create(&cfg.data_dir)?;
        let (sc, cc) = tls::build(&identity)?;
        let sock = bind_udp(cfg.quic_port)?;
        let port = sock.local_addr()?.port();
        #[cfg(unix)]
        let fds = Mutex::new(vec![std::os::fd::AsRawFd::as_raw_fd(&sock)]);
        let endpoint = quinn::Endpoint::new(quinn::EndpointConfig::default(), Some(sc), sock, Arc::new(quinn::TokioRuntime))?;

        let mut settings: JsonFile<Settings> = JsonFile::load(cfg.data_dir.join("settings.json"));
        if settings.value.name.is_empty() {
            let name = cfg.default_name.clone().unwrap_or_else(|| gethostname::gethostname().to_string_lossy().to_string());
            settings.value.name = name.chars().take(40).collect();
        }
        if settings.value.download_dir.as_os_str().is_empty() {
            settings.value.download_dir = cfg.default_download_dir.clone();
        }
        let _ = settings.save();

        let timeline_path = cfg.data_dir.join("timeline.json");
        let mut timeline: Vec<TimelineItem> = std::fs::read(&timeline_path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        let mut resume: JsonFile<ResumeDb> = JsonFile::load(cfg.data_dir.join("resume.json"));
        // Приложение закрыли посреди передачи: то, что есть в журнале, продолжится само.
        for e in resume.value.outbox.values_mut() {
            e.info.state = TransferState::Paused;
        }
        for item in timeline.iter_mut() {
            if let TimelineBody::Files { transfer: t } = &mut item.body {
                if t.state.finished() {
                    continue;
                }
                let paused = resume.value.outbox.contains_key(&t.id) || resume.value.inbox.values().any(|e| e.info.id == t.id && !e.canceled);
                t.speed = 0.0;
                t.current = None;
                if paused {
                    t.state = TransferState::Paused;
                } else {
                    t.state = TransferState::Failed;
                    t.error = Some("прервано: приложение было закрыто".into());
                }
            }
        }
        let _ = resume.save();

        let state = State {
            trusted: JsonFile::load(cfg.data_dir.join("trusted.json")),
            notes: JsonFile::load(cfg.data_dir.join("notes.json")),
            settings,
            timeline,
            sessions: HashMap::new(),
            nearby: HashMap::new(),
            transfers: HashMap::new(),
            code_inputs: HashMap::new(),
            pair_cancels: HashMap::new(),
            guest_prompts: HashMap::new(),
            offers: HashMap::new(),
            cancels: HashMap::new(),
            prompt_cooldown: HashMap::new(),
            prompt_active: false,
            dialing: HashSet::new(),
            dial_pause: HashMap::new(),
            guest_web: None,
            resume,
            running: HashSet::new(),
            receiving: HashSet::new(),
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let inner = Arc::new(Inner {
            identity,
            probe: Notify::new(),
            endpoint,
            client_cfg: cc,
            events: tx,
            state: Mutex::new(state),
            scan: AtomicBool::new(false),
            sid: AtomicU64::new(1),
            port,
            timeline_path,
            os: os_name(),
            #[cfg(unix)]
            fds,
            cfg,
        });

        inner.persist_timeline();
        inner.cleanup_resume(KEEP);
        tokio::spawn(accept_loop(inner.clone()));
        tokio::spawn(housekeeping(inner.clone()));
        if inner.cfg.discovery {
            tokio::spawn(discovery::run(inner.clone()));
        }
        Ok((Node { inner }, rx))
    }

    pub fn id(&self) -> String {
        self.inner.identity.id.clone()
    }

    pub fn port(&self) -> u16 {
        self.inner.port
    }

    /// Сокеты узла: Android умеет привязать их к Wi-Fi, когда основной сетью стала мобильная.
    #[cfg(unix)]
    pub fn socket_fds(&self) -> Vec<i32> {
        self.inner.fds.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn snapshot(&self) -> Snapshot {
        self.inner.snapshot()
    }

    pub fn timeline(&self, peer: &str) -> Vec<TimelineItem> {
        let st = self.inner.lock();
        st.timeline.iter().filter(|i| i.peer == peer).cloned().collect()
    }

    /// Идущая или уже закончившаяся передача.
    pub fn transfer(&self, id: &str) -> Option<TransferInfo> {
        let st = self.inner.lock();
        st.transfers.get(id).cloned().or_else(|| {
            st.timeline.iter().rev().find_map(|i| match &i.body {
                TimelineBody::Files { transfer } if transfer.id == id => Some(transfer.clone()),
                _ => None,
            })
        })
    }

    pub fn clear_timeline(&self, peer: &str) {
        self.inner.lock().timeline.retain(|i| i.peer != peer);
        self.inner.persist_timeline();
    }

    pub fn refresh(&self, scan: bool) {
        if scan {
            self.inner.scan.store(true, Ordering::SeqCst);
        }
        self.inner.probe.notify_one();
    }

    /// Сеть сменилась: напоминаем о себе, не дожидаясь очередного маяка.
    pub fn network_changed(&self) {
        self.refresh(false);
        self.inner.emit(Event::Changed);
    }

    fn addr_of(&self, peer: &str) -> Result<SocketAddr> {
        let st = self.inner.lock();
        if let Some(n) = st.nearby.get(peer) {
            return Ok(n.addr.into());
        }
        if let Some(a) = st.trusted.value.peers.get(peer).and_then(|p| p.last_addr.as_ref()) {
            return parse_target(a);
        }
        err("устройство пропало из сети")
    }

    /// Постоянное сопряжение. `target` — ID устройства из списка или IP.
    pub fn pair(&self, target: &str) -> Result<String> {
        self.request(target, Intent::Pair)
    }

    /// Одноразовое подключение: только на эту сессию, ничего не сохраняется.
    pub fn guest_connect(&self, target: &str) -> Result<String> {
        self.request(target, Intent::Guest)
    }

    fn request(&self, target: &str, intent: Intent) -> Result<String> {
        let (addr, expected) = if target.len() == 64 && target.bytes().all(|b| b.is_ascii_hexdigit()) {
            (self.addr_of(target)?, Some(target.to_string()))
        } else {
            (parse_target(target)?, None)
        };
        let req = uuid::Uuid::new_v4().to_string();
        let inner = self.inner.clone();
        let r = req.clone();
        tokio::spawn(async move {
            if let Err(e) = dial(inner.clone(), addr, intent, expected, Some(r.clone())).await {
                inner.emit(match intent {
                    Intent::Guest => Event::GuestDone { req: r, ok: false, peer: None, reason: Some(e.to_string()) },
                    _ => Event::PairDone { req: r, ok: false, peer: None, name: None, reason: Some(e.to_string()) },
                });
            }
        });
        Ok(req)
    }

    pub fn submit_code(&self, req: &str, code: Option<String>) {
        if let Some(tx) = self.inner.lock().code_inputs.get(req) {
            let _ = tx.send(code);
        }
    }

    pub fn cancel_pair(&self, req: &str) {
        if let Some(c) = self.inner.lock().pair_cancels.remove(req) {
            c.cancel();
        }
    }

    pub fn resolve_guest(&self, req: &str, accept: bool) {
        if let Some(tx) = self.inner.lock().guest_prompts.remove(req) {
            let _ = tx.send(accept);
        }
    }

    pub fn resolve_offer(&self, transfer: &str, accept: bool) {
        if let Some(tx) = self.inner.lock().offers.remove(transfer) {
            let _ = tx.send(accept);
        }
    }

    /// Отмена идущей передачи или той, что стоит на паузе после обрыва.
    pub fn cancel_transfer(&self, id: &str) {
        {
            let st = self.inner.lock();
            if let Some(c) = st.cancels.get(id) {
                c.cancel();
                return;
            }
        }
        self.inner.drop_paused(id);
    }

    /// Недельная чистка с произвольным сроком. Для тестов.
    #[doc(hidden)]
    pub fn cleanup_resume_older_than(&self, age: Duration) {
        self.inner.cleanup_resume(age);
    }

    pub async fn send_files(&self, peer: &str, paths: Vec<PathBuf>) -> Result<String> {
        self.send_files_with(peer, paths, false).await
    }

    /// `batch`: получатель сложит пачку в отдельную папку с датой и временем.
    pub async fn send_files_with(&self, peer: &str, paths: Vec<PathBuf>, batch: bool) -> Result<String> {
        let conn = self.inner.conn(peer)?;
        let picked = paths.len();
        let source = self.inner.cfg.source.clone();
        let items = tokio::task::spawn_blocking(move || transfer::expand(&paths, source.as_deref())).await.map_err(|e| Error::Msg(e.to_string()))??;
        let files = items.iter().filter(|i| !i.offer.dir).count();
        let total = items.iter().map(|i| i.offer.size).sum();
        let info = transfer::new_out_info(peer, transfer::title_of(&items, picked, files), files as u32, total);
        let id = info.id.clone();
        let cancel = CancellationToken::new();
        self.inner.transfer_register(&info, cancel.clone());
        tokio::spawn(transfer::send_with(self.inner.clone(), conn, info, items, batch, cancel));
        Ok(id)
    }

    pub async fn send_text(&self, peer: &str, text: String, open: bool) -> Result<()> {
        if text.len() > MAX_TEXT {
            return err("текст длиннее мегабайта: отправьте его файлом");
        }
        let conn = self.inner.conn(peer)?;
        send_msg(&conn, &Msg::Text { text: text.clone(), open }).await?;
        self.inner.push_timeline(peer, Direction::Out, TimelineBody::Text { text });
        Ok(())
    }

    /// Рассылка локального буфера обмена тем устройствам, где синхронизация включена.
    pub fn broadcast_clipboard(&self, text: String) {
        if text.len() > MAX_CLIPBOARD {
            return;
        }
        let conns: Vec<_> = {
            let st = self.inner.lock();
            st.sessions
                .iter()
                .filter(|(id, s)| s.kind == PeerKind::Trusted && st.trusted.value.peers.get(*id).is_some_and(|p| p.clipboard_sync))
                .map(|(_, s)| s.conn.clone())
                .collect()
        };
        for c in conns {
            let t = text.clone();
            tokio::spawn(async move {
                let _ = send_msg(&c, &Msg::Clipboard { text: t }).await;
            });
        }
    }

    pub fn clipboard_enabled(&self) -> bool {
        self.inner.lock().trusted.value.peers.values().any(|p| p.clipboard_sync)
    }

    pub fn set_clipboard_sync(&self, peer: &str, on: bool) {
        let mut st = self.inner.lock();
        if let Some(p) = st.trusted.value.peers.get_mut(peer) {
            p.clipboard_sync = on;
            let _ = st.trusted.save();
        }
        drop(st);
        self.inner.emit(Event::Changed);
    }

    pub fn disconnect(&self, peer: &str) {
        let st = self.inner.lock();
        if let Some(s) = st.sessions.get(peer) {
            s.conn.close(0u32.into(), b"bye");
        }
    }

    pub async fn forget(&self, peer: &str) {
        let conn = {
            let mut st = self.inner.lock();
            st.trusted.value.peers.remove(peer);
            let _ = st.trusted.save();
            st.timeline.retain(|i| i.peer != peer);
            st.sessions.get(peer).map(|s| s.conn.clone())
        };
        self.inner.drop_peer_resume(peer);
        self.inner.persist_timeline();
        if let Some(c) = conn {
            let _ = send_msg(&c, &Msg::Unpair).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            c.close(0u32.into(), b"unpaired");
        }
        self.inner.emit(Event::Changed);
    }

    pub async fn speedtest(&self, peer: &str, secs: u64) -> Result<SpeedResult> {
        let conn = self.inner.conn(peer)?;
        let e = |x: String| Error::Msg(x);
        let (mut tx, mut rx) = conn.open_bi().await.map_err(|x| e(x.to_string()))?;
        tx.write_all(&[TAG_SPEED]).await.map_err(|x| e(x.to_string()))?;
        tx.write_all(&(secs.clamp(1, 10) as u32).to_be_bytes()).await.map_err(|x| e(x.to_string()))?;
        let buf = vec![0u8; 256 * 1024];
        let end = Instant::now() + Duration::from_secs(secs.clamp(1, 10));
        while Instant::now() < end {
            tx.write_all(&buf).await.map_err(|x| e(x.to_string()))?;
        }
        tx.finish().map_err(|x| e(x.to_string()))?;
        let up: SpeedReply = read_frame(&mut rx, MAX_HANDSHAKE).await?;
        let t0 = Instant::now();
        let mut got = 0u64;
        while let Some(c) = rx.read_chunk(1024 * 1024, false).await.map_err(|x| e(x.to_string()))? {
            got += c.bytes.len() as u64;
        }
        let down = got as f64 * 8.0 / t0.elapsed().as_secs_f64() / 1e6;
        Ok(SpeedResult {
            up_mbps: up.bytes as f64 * 8.0 / (up.ms.max(1) as f64 / 1000.0) / 1e6,
            down_mbps: down,
            rtt_ms: conn.rtt().as_secs_f32() * 1000.0,
        })
    }

    pub fn update_settings(&self, new: Settings) -> Result<()> {
        let renamed;
        {
            let mut st = self.inner.lock();
            let mut s = new;
            s.name = s.name.trim().chars().take(40).collect();
            if s.name.is_empty() {
                return err("имя устройства не может быть пустым");
            }
            renamed = (s.name != st.settings.value.name).then(|| s.name.clone());
            st.settings.value = s;
            st.settings.save()?;
        }
        if let Some(name) = renamed {
            let conns: Vec<_> = self.inner.lock().sessions.values().map(|s| s.conn.clone()).collect();
            for c in conns {
                let n = name.clone();
                tokio::spawn(async move {
                    let _ = send_msg(&c, &Msg::Rename { name: n }).await;
                });
            }
        }
        self.inner.probe.notify_one();
        self.inner.emit(Event::Changed);
        Ok(())
    }

    pub fn notes(&self) -> Vec<Note> {
        let mut v: Vec<_> = self.inner.lock().notes.value.notes.values().filter(|n| !n.deleted).cloned().collect();
        v.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        v
    }

    pub fn note_save(&self, id: Option<String>, title: &str, body: &str) -> Result<Note> {
        self.note_edit(id, title, body, false)
    }

    pub fn note_delete(&self, id: &str) -> Result<()> {
        let (t, b) = {
            let st = self.inner.lock();
            match st.notes.value.notes.get(id) {
                Some(n) => (n.title.clone(), n.body.clone()),
                None => return Ok(()),
            }
        };
        self.note_edit(Some(id.to_string()), &t, &b, true).map(|_| ())
    }

    fn note_edit(&self, id: Option<String>, title: &str, body: &str, deleted: bool) -> Result<Note> {
        let id = id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let me = self.inner.identity.id.clone();
        let mut st = self.inner.lock();
        let changed = st.notes.value.edit(&id, title, body, deleted, &me, now_ms());
        let note = st.notes.value.notes.get(&id).cloned();
        if changed.is_some() {
            st.notes.save()?;
        }
        drop(st);
        if let Some(n) = changed {
            self.inner.broadcast_notes(vec![n], None);
        }
        note.ok_or_else(|| Error::Msg("заметка не найдена".into()))
    }

    pub async fn guest_web_start(&self, paths: Vec<PathBuf>, ip: Option<String>) -> Result<GuestInfo> {
        self.guest_web_stop();
        let web = GuestWeb::start(self.inner.clone(), ip).await?;
        web.add_paths(&paths)?;
        self.inner.lock().guest_web = Some(web.clone());
        let info = web.info();
        self.inner.emit(Event::GuestWeb { info: Some(info.clone()) });
        Ok(info)
    }

    pub fn guest_web_add(&self, paths: Vec<PathBuf>) -> Result<()> {
        if let Some(w) = self.inner.guest_web() {
            w.add_paths(&paths)?;
            self.inner.emit(Event::GuestWeb { info: Some(w.info()) });
        }
        Ok(())
    }

    pub fn guest_web_text(&self, text: String) {
        if let Some(w) = self.inner.guest_web() {
            w.add_text(text, false);
            self.inner.emit(Event::GuestWeb { info: Some(w.info()) });
        }
    }

    pub fn guest_web_stop(&self) {
        if let Some(w) = self.inner.lock().guest_web.take() {
            w.stop();
            self.inner.emit(Event::GuestWeb { info: None });
        }
    }

    /// Сырой доступ для тестов на враждебного собеседника.
    #[doc(hidden)]
    pub fn raw_conn(&self, peer: &str) -> Result<quinn::Connection> {
        self.inner.conn(peer)
    }

    #[doc(hidden)]
    pub async fn raw_dial_trusted(&self, addr: SocketAddr) -> Result<()> {
        dial(self.inner.clone(), addr, Intent::Trusted, None, None).await
    }

    pub fn shutdown(&self) {
        self.guest_web_stop();
        self.inner.cfg.stop.cancel();
        self.inner.endpoint.close(0u32.into(), b"shutdown");
    }
}

impl Inner {
    pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(unix)]
    pub(crate) fn keep_fd(&self, fd: i32) {
        self.fds.lock().unwrap_or_else(|e| e.into_inner()).push(fd);
    }

    pub(crate) fn emit(&self, e: Event) {
        let _ = self.events.send(e);
    }

    pub fn settings(&self) -> Settings {
        self.lock().settings.value.clone()
    }

    pub(crate) fn visible(&self) -> bool {
        self.lock().settings.value.visible
    }

    pub(crate) fn guest_web(&self) -> Option<Arc<GuestWeb>> {
        self.lock().guest_web.clone()
    }

    pub(crate) fn guest_web_ended(&self, web: &Arc<GuestWeb>) {
        let mut st = self.lock();
        if st.guest_web.as_ref().is_some_and(|w| Arc::ptr_eq(w, web)) {
            st.guest_web = None;
            drop(st);
            self.emit(Event::GuestWeb { info: None });
        }
    }

    pub(crate) fn take_scan_request(&self) -> bool {
        self.scan.swap(false, Ordering::SeqCst)
    }

    pub(crate) fn beacon(&self, ask: bool) -> Option<Vec<u8>> {
        let name = self.settings().name;
        discovery::encode(&self.identity.id, &name, &self.os, self.port, ask)
    }

    pub(crate) fn on_beacon(&self, b: &Beacon, addr: SocketAddrV4) {
        let mut st = self.lock();
        let changed = match st.nearby.get(&b.id) {
            Some(n) => n.addr != addr || n.name != b.name,
            None => true,
        };
        if st.nearby.len() >= MAX_NEARBY && !st.nearby.contains_key(&b.id) {
            return;
        }
        st.nearby.insert(b.id.clone(), NearbyPeer { name: b.name.clone(), os: b.os.clone(), addr, seen: Instant::now() });
        drop(st);
        if changed {
            self.emit(Event::Changed);
        }
    }

    fn snapshot(&self) -> Snapshot {
        let st = self.lock();
        let mut peers = vec![];
        for (id, t) in &st.trusted.value.peers {
            let s = st.sessions.get(id);
            let n = st.nearby.get(id);
            peers.push(PeerView {
                id: id.clone(),
                short_id: short_id(id),
                name: s.map(|s| s.name.clone()).unwrap_or_else(|| t.name.clone()),
                os: t.os.clone(),
                kind: PeerKind::Trusted,
                connected: s.is_some(),
                reachable: s.is_some() || n.is_some(),
                addr: s.map(|s| s.conn.remote_address().to_string()).or_else(|| n.map(|n| n.addr.to_string())).or_else(|| t.last_addr.clone()),
                rtt_ms: s.map(|s| s.conn.rtt().as_secs_f32() * 1000.0),
                clipboard_sync: t.clipboard_sync,
            });
        }
        for (id, s) in &st.sessions {
            if s.kind == PeerKind::Guest {
                peers.push(PeerView {
                    id: id.clone(),
                    short_id: short_id(id),
                    name: s.name.clone(),
                    os: s.os.clone(),
                    kind: PeerKind::Guest,
                    connected: true,
                    reachable: true,
                    addr: Some(s.conn.remote_address().to_string()),
                    rtt_ms: Some(s.conn.rtt().as_secs_f32() * 1000.0),
                    clipboard_sync: false,
                });
            }
        }
        for (id, n) in &st.nearby {
            if st.trusted.value.peers.contains_key(id) || st.sessions.contains_key(id) {
                continue;
            }
            peers.push(PeerView {
                id: id.clone(),
                short_id: short_id(id),
                name: n.name.clone(),
                os: n.os.clone(),
                kind: PeerKind::Nearby,
                connected: false,
                reachable: true,
                addr: Some(n.addr.to_string()),
                rtt_ms: None,
                clipboard_sync: false,
            });
        }
        peers.sort_by(|a, b| (b.connected, b.reachable, a.name.to_lowercase()).cmp(&(a.connected, a.reachable, b.name.to_lowercase())));
        Snapshot {
            id: self.identity.id.clone(),
            short_id: short_id(&self.identity.id),
            os: self.os.clone(),
            port: self.port,
            addrs: net::addrs(),
            settings: st.settings.value.clone(),
            peers,
            transfers: st.transfers.values().cloned().collect(),
            guest: st.guest_web.as_ref().map(|w| w.info()),
            version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }

    pub(crate) fn conn(&self, peer: &str) -> Result<quinn::Connection> {
        self.lock().sessions.get(peer).map(|s| s.conn.clone()).ok_or(Error::NotConnected)
    }

    pub(crate) fn persist_timeline(&self) {
        let data = {
            let st = self.lock();
            // Одноразовые сессии на диск не попадают.
            let keep: Vec<&TimelineItem> = st.timeline.iter().filter(|i| st.trusted.value.peers.contains_key(&i.peer)).collect();
            serde_json::to_vec(&keep).ok()
        };
        if let Some(d) = data {
            let tmp = self.timeline_path.with_extension("tmp");
            if std::fs::write(&tmp, d).is_ok() {
                let _ = std::fs::rename(&tmp, &self.timeline_path);
            }
        }
    }

    fn push_timeline(&self, peer: &str, dir: Direction, body: TimelineBody) {
        let item = TimelineItem { id: uuid::Uuid::new_v4().to_string(), peer: peer.to_string(), dir, ts: now_ms(), body };
        {
            let mut st = self.lock();
            st.timeline.push(item.clone());
            let over = st.timeline.len().saturating_sub(TIMELINE_CAP);
            if over > 0 {
                st.timeline.drain(..over);
            }
        }
        self.persist_timeline();
        self.emit(Event::Timeline { item });
    }

    pub(crate) fn transfer_register(&self, info: &TransferInfo, cancel: CancellationToken) {
        {
            let mut st = self.lock();
            st.transfers.insert(info.id.clone(), info.clone());
            st.cancels.insert(info.id.clone(), cancel);
        }
        self.push_timeline(&info.peer, info.dir, TimelineBody::Files { transfer: info.clone() });
    }

    pub(crate) fn transfer_update(&self, info: &TransferInfo) {
        self.lock().transfers.insert(info.id.clone(), info.clone());
        self.emit(Event::Transfer { transfer: info.clone() });
    }

    pub(crate) fn transfer_finished(&self, info: &TransferInfo) {
        {
            let mut st = self.lock();
            st.transfers.remove(&info.id);
            for i in st.timeline.iter_mut().rev() {
                if let TimelineBody::Files { transfer } = &mut i.body {
                    if transfer.id == info.id {
                        *transfer = info.clone();
                        break;
                    }
                }
            }
        }
        self.persist_timeline();
        self.emit(Event::Transfer { transfer: info.clone() });
    }

    pub(crate) fn cancel_done(&self, id: &str) {
        self.lock().cancels.remove(id);
    }

    /* Докачка: журнал на диске и что сейчас идёт */

    pub(crate) fn is_trusted(&self, peer: &str) -> bool {
        self.lock().trusted.value.peers.contains_key(peer)
    }

    pub(crate) fn running_add(&self, id: &str) {
        self.lock().running.insert(id.to_string());
    }

    pub(crate) fn running_done(&self, id: &str) {
        self.lock().running.remove(id);
    }

    pub(crate) fn outbox_put(&self, e: OutEntry) {
        let mut st = self.lock();
        st.resume.value.outbox.insert(e.info.id.clone(), e);
        let _ = st.resume.save();
    }

    pub(crate) fn outbox_has(&self, id: &str) -> bool {
        self.lock().resume.value.outbox.contains_key(id)
    }

    pub(crate) fn outbox_remove(&self, id: &str) {
        let mut st = self.lock();
        if st.resume.value.outbox.remove(id).is_some() {
            let _ = st.resume.save();
        }
    }

    pub(crate) fn outbox_pause(&self, id: &str, info: &TransferInfo) {
        let mut st = self.lock();
        if let Some(e) = st.resume.value.outbox.get_mut(id) {
            e.info = info.clone();
            e.updated = now_ms();
            let _ = st.resume.save();
        }
    }

    pub(crate) fn inbox_get(&self, key: &str) -> Option<InEntry> {
        self.lock().resume.value.inbox.get(key).cloned()
    }

    pub(crate) fn inbox_put(&self, key: &str, e: InEntry) {
        let mut st = self.lock();
        st.resume.value.inbox.insert(key.to_string(), e);
        let _ = st.resume.save();
    }

    pub(crate) fn inbox_remove(&self, key: &str) {
        let mut st = self.lock();
        if st.resume.value.inbox.remove(key).is_some() {
            let _ = st.resume.save();
        }
    }

    /// Занимает ключ входящей передачи. `false`, если прошлая попытка ещё не закончилась.
    pub(crate) fn receiving_try(&self, key: &str) -> bool {
        self.lock().receiving.insert(key.to_string())
    }

    pub(crate) fn receiving_done(&self, key: &str) {
        self.lock().receiving.remove(key);
    }

    /// Продолжение: элемент ленты уже есть, обновляем его, а не создаём новый.
    pub(crate) fn transfer_resume_register(&self, info: &TransferInfo, cancel: CancellationToken) {
        {
            let mut st = self.lock();
            st.transfers.insert(info.id.clone(), info.clone());
            st.cancels.insert(info.id.clone(), cancel);
        }
        self.emit(Event::Transfer { transfer: info.clone() });
    }

    fn finish_as(&self, mut info: TransferInfo, state: TransferState, error: Option<String>) {
        info.state = state;
        info.error = error;
        info.speed = 0.0;
        info.current = None;
        self.transfer_finished(&info);
    }

    /// Отмена передачи, стоящей на паузе. Другой стороне сообщаем, чтобы она не ждала.
    fn drop_paused(self: &Arc<Self>, id: &str) {
        let out = {
            let mut st = self.lock();
            if st.running.contains(id) {
                None
            } else {
                let e = st.resume.value.outbox.remove(id);
                if e.is_some() {
                    let _ = st.resume.save();
                }
                e
            }
        };
        if let Some(e) = out {
            self.notify_drop(&e.info.peer, id);
            self.finish_as(e.info, TransferState::Canceled, None);
            return;
        }
        let incoming = {
            let mut st = self.lock();
            let key = st.resume.value.inbox.iter().find(|(_, e)| e.info.id == id && !e.canceled).map(|(k, _)| k.clone());
            match key {
                Some(k) if !st.receiving.contains(&k) => {
                    // Остаётся отметка: если отправитель вернётся раньше нашего сообщения,
                    // продолжение будет отклонено, а не начнётся заново.
                    let e = st.resume.value.inbox.get_mut(&k).expect("ключ только что найден");
                    let snapshot = e.clone();
                    e.canceled = true;
                    e.files.clear();
                    e.updated = now_ms();
                    let _ = st.resume.save();
                    Some(snapshot)
                }
                _ => None,
            }
        };
        if let Some(e) = incoming {
            e.discard_parts();
            self.notify_drop(&e.peer, &e.offer_id);
            self.finish_as(e.info, TransferState::Canceled, None);
        }
    }

    fn notify_drop(&self, peer: &str, id: &str) {
        match self.conn(peer) {
            Ok(c) => {
                let id = id.to_string();
                tokio::spawn(async move {
                    let _ = send_msg(&c, &Msg::DropResume { id }).await;
                });
            }
            Err(_) => {
                let mut st = self.lock();
                st.resume.value.drops.push(DropNotice { peer: peer.to_string(), id: id.to_string(), ts: now_ms() });
                let _ = st.resume.save();
            }
        }
    }

    /// Другая сторона отменила прерванную передачу.
    fn peer_dropped_resume(&self, peer: &str, id: &str) {
        let key = in_key(peer, id);
        let (out, inc, cancel) = {
            let mut st = self.lock();
            let out = match st.resume.value.outbox.get(id) {
                Some(e) if e.info.peer == peer => st.resume.value.outbox.remove(id),
                _ => None,
            };
            let inc = st.resume.value.inbox.remove(&key);
            let _ = st.resume.save();
            let running_id = out.as_ref().map(|e| e.info.id.clone()).filter(|i| st.running.contains(i)).or_else(|| inc.as_ref().filter(|_| st.receiving.contains(&key)).map(|e| e.info.id.clone()));
            let cancel = running_id.and_then(|i| st.cancels.get(&i).cloned());
            (out, inc, cancel)
        };
        if let Some(c) = cancel {
            c.cancel();
            return;
        }
        if let Some(e) = out {
            self.finish_as(e.info, TransferState::Canceled, None);
        }
        if let Some(e) = inc {
            e.discard_parts();
            if !e.canceled {
                self.finish_as(e.info, TransferState::Canceled, None);
            }
        }
    }

    /// Устройство забыто: его недокачанное больше никогда не продолжится.
    fn drop_peer_resume(&self, peer: &str) {
        let inc: Vec<InEntry> = {
            let mut st = self.lock();
            let db = &mut st.resume.value;
            db.outbox.retain(|_, e| e.info.peer != peer);
            db.drops.retain(|d| d.peer != peer);
            let keys: Vec<String> = db.inbox.iter().filter(|(_, e)| e.peer == peer).map(|(k, _)| k.clone()).collect();
            let inc = keys.iter().filter_map(|k| db.inbox.remove(k)).collect();
            let _ = st.resume.save();
            inc
        };
        for e in inc {
            e.discard_parts();
        }
    }

    /// Всё, что не продолжилось за `age`, удаляется.
    pub(crate) fn cleanup_resume(&self, age: Duration) {
        let cutoff = now_ms().saturating_sub(age.as_millis() as u64);
        let (outs, ins) = {
            let mut st = self.lock();
            let st = &mut *st;
            let db = &mut st.resume.value;
            let old_out: Vec<String> = db.outbox.iter().filter(|(id, e)| e.updated <= cutoff && !st.running.contains(*id)).map(|(k, _)| k.clone()).collect();
            let old_in: Vec<String> = db.inbox.iter().filter(|(k, e)| e.updated <= cutoff && !st.receiving.contains(*k)).map(|(k, _)| k.clone()).collect();
            let outs: Vec<OutEntry> = old_out.iter().filter_map(|k| db.outbox.remove(k)).collect();
            let ins: Vec<InEntry> = old_in.iter().filter_map(|k| db.inbox.remove(k)).collect();
            let drops = db.drops.len();
            db.drops.retain(|d| d.ts > cutoff);
            if !outs.is_empty() || !ins.is_empty() || drops != db.drops.len() {
                let _ = st.resume.save();
            }
            (outs, ins)
        };
        let why = "докачка отменена: устройство не выходило на связь неделю";
        for e in outs {
            self.finish_as(e.info, TransferState::Failed, Some(why.into()));
        }
        for e in ins {
            e.discard_parts();
            if !e.canceled {
                self.finish_as(e.info, TransferState::Failed, Some(why.into()));
            }
        }
    }

    pub(crate) fn ask_offer(&self, info: &TransferInfo, from: &str) -> oneshot::Receiver<bool> {
        let (tx, rx) = oneshot::channel();
        self.lock().offers.insert(info.id.clone(), tx);
        self.emit(Event::Offer { transfer: info.clone(), from_name: from.to_string() });
        rx
    }

    fn broadcast_notes(self: &Arc<Self>, notes: Vec<Note>, except: Option<&str>) {
        let conns: Vec<_> = {
            let st = self.lock();
            st.sessions.iter().filter(|(id, s)| s.kind == PeerKind::Trusted && Some(id.as_str()) != except).map(|(_, s)| s.conn.clone()).collect()
        };
        for c in conns {
            let n = notes.clone();
            tokio::spawn(async move {
                let _ = send_msg(&c, &Msg::Notes { notes: n }).await;
            });
        }
    }

    /// Разрешает показать окно запроса незнакомцу. Один запрос за раз и пауза на IP:
    /// иначе любой в сети мог бы засыпать экран диалогами.
    fn claim_prompt(&self, ip: IpAddr) -> bool {
        let mut st = self.lock();
        if st.prompt_active || !st.settings.value.visible {
            return false;
        }
        if st.prompt_cooldown.get(&ip).is_some_and(|t| t.elapsed() < PROMPT_COOLDOWN) {
            return false;
        }
        st.prompt_active = true;
        true
    }

    fn release_prompt(&self, ip: IpAddr) {
        let mut st = self.lock();
        st.prompt_active = false;
        st.prompt_cooldown.insert(ip, Instant::now());
    }

    fn save_trust(&self, id: &str, name: &str, os: &str, addr: SocketAddr) {
        let mut st = self.lock();
        let clipboard_sync = st.trusted.value.peers.get(id).is_some_and(|p| p.clipboard_sync);
        st.trusted.value.peers.insert(
            id.to_string(),
            TrustedPeer { id: id.to_string(), name: name.to_string(), os: os.to_string(), paired_at: now_ms(), last_addr: Some(addr.to_string()), clipboard_sync },
        );
        let _ = st.trusted.save();
    }

    fn install_session(self: &Arc<Self>, conn: quinn::Connection, peer: String, name: String, os: String, kind: PeerKind, dialer: String) {
        let sid = self.sid.fetch_add(1, Ordering::SeqCst);
        {
            let mut st = self.lock();
            if let Some(old) = st.sessions.get(&peer) {
                // Оба устройства могли набрать друг друга одновременно. Обе стороны
                // оставляют соединение с меньшим ID набиравшего, поэтому выбор совпадёт.
                if dialer > old.dialer {
                    conn.close(0u32.into(), b"duplicate");
                    return;
                }
                old.conn.close(0u32.into(), b"duplicate");
            }
            if kind == PeerKind::Trusted {
                if let Some(p) = st.trusted.value.peers.get_mut(&peer) {
                    p.name = name.clone();
                    p.os = os.clone();
                    p.last_addr = Some(conn.remote_address().to_string());
                    let _ = st.trusted.save();
                }
            }
            st.sessions.insert(peer.clone(), Session { sid, conn: conn.clone(), name: name.clone(), os, kind, dialer });
        }
        self.emit(Event::Changed);
        if kind == PeerKind::Trusted {
            let notes = self.lock().notes.value.all();
            let c = conn.clone();
            tokio::spawn(async move {
                let _ = send_msg(&c, &Msg::Notes { notes }).await;
            });
        }
        tokio::spawn(run_session(self.clone(), SessionRef { peer, name, kind }, sid, conn));
    }

    fn session_closed(&self, peer: &str, sid: u64) {
        let mut st = self.lock();
        if st.sessions.get(peer).is_some_and(|s| s.sid == sid) {
            let kind = st.sessions.remove(peer).map(|s| s.kind);
            if kind == Some(PeerKind::Guest) {
                st.timeline.retain(|i| i.peer != peer);
            }
            drop(st);
            self.emit(Event::Changed);
        }
    }

    fn peer_name(&self, peer: &str) -> String {
        self.lock().sessions.get(peer).map(|s| s.name.clone()).unwrap_or_default()
    }
}

async fn send_msg(conn: &quinn::Connection, m: &Msg) -> Result<()> {
    let mut s = conn.open_uni().await.map_err(|e| Error::Msg(e.to_string()))?;
    write_frame(&mut s, m).await?;
    s.finish().map_err(|e| Error::Msg(e.to_string()))?;
    Ok(())
}

async fn accept_loop(inner: Arc<Inner>) {
    while let Some(inc) = inner.endpoint.accept().await {
        let i = inner.clone();
        tokio::spawn(async move {
            let Ok(conn) = inc.await else { return };
            if let Err(e) = serve_handshake(i, conn.clone()).await {
                tracing::debug!("рукопожатие: {e}");
                conn.close(1u32.into(), b"handshake");
            }
        });
    }
}

async fn housekeeping(inner: Arc<Inner>) {
    let mut tick = tokio::time::interval(Duration::from_secs(3));
    let mut n = 0u32;
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = inner.cfg.stop.cancelled() => return,
        }
        n += 1;
        let (gone, targets) = {
            let mut st = inner.lock();
            let before = st.nearby.len();
            st.nearby.retain(|_, p| p.seen.elapsed() < NEARBY_TTL);
            st.prompt_cooldown.retain(|_, t| t.elapsed() < PROMPT_COOLDOWN);
            let gone = st.nearby.len() != before;
            let me = inner.identity.id.clone();
            let mut targets = vec![];
            for (id, p) in &st.trusted.value.peers {
                if st.sessions.contains_key(id) || st.dialing.contains(id) {
                    continue;
                }
                if st.dial_pause.get(id).is_some_and(|t| t.elapsed() < Duration::from_secs(30)) {
                    continue;
                }
                // Сначала набирает меньший ID: меньше дублей при одновременном старте.
                if me > *id && n % 3 != 0 {
                    continue;
                }
                let addr = st.nearby.get(id).map(|a| SocketAddr::from(a.addr)).or_else(|| p.last_addr.as_deref().and_then(|a| a.parse().ok()));
                if let Some(a) = addr {
                    targets.push((id.clone(), a));
                }
            }
            for (id, _) in &targets {
                st.dialing.insert(id.clone());
            }
            (gone, targets)
        };
        if gone {
            inner.emit(Event::Changed);
        }
        for (id, addr) in targets {
            let i = inner.clone();
            tokio::spawn(async move {
                if let Err(e) = dial(i.clone(), addr, Intent::Trusted, Some(id.clone()), None).await {
                    tracing::debug!("автоподключение {addr}: {e}");
                }
                i.lock().dialing.remove(&id);
            });
        }
        // Прерванные передачи продолжаются сами, как только устройство снова на связи.
        let (jobs, drops) = {
            let mut st = inner.lock();
            let st = &mut *st;
            let online = |p: &str| st.sessions.get(p).is_some_and(|s| s.kind == PeerKind::Trusted);
            let jobs: Vec<OutEntry> = st.resume.value.outbox.values().filter(|e| !st.running.contains(&e.info.id) && online(&e.info.peer)).cloned().collect();
            for j in &jobs {
                st.running.insert(j.info.id.clone());
            }
            let (ready, rest): (Vec<DropNotice>, Vec<DropNotice>) = std::mem::take(&mut st.resume.value.drops).into_iter().partition(|d| online(&d.peer));
            st.resume.value.drops = rest;
            if !ready.is_empty() {
                let _ = st.resume.save();
            }
            (jobs, ready)
        };
        for e in jobs {
            tokio::spawn(transfer::resume_send(inner.clone(), e));
        }
        for d in drops {
            if let Ok(c) = inner.conn(&d.peer) {
                tokio::spawn(async move {
                    let _ = send_msg(&c, &Msg::DropResume { id: d.id }).await;
                });
            }
        }
        if n % 1200 == 0 {
            inner.cleanup_resume(KEEP); // раз в час смотрим, что пролежало неделю
        }
        if n % 5 == 0 {
            inner.emit(Event::Changed); // свежий RTT
        }
    }
}

async fn read_hs(rx: &mut quinn::RecvStream) -> Result<Hs> {
    read_frame(rx, MAX_HANDSHAKE).await
}

/// Исходящая сторона рукопожатия.
async fn dial(inner: Arc<Inner>, addr: SocketAddr, intent: Intent, expected: Option<String>, req: Option<String>) -> Result<()> {
    let connecting = inner.endpoint.connect_with(inner.client_cfg.clone(), addr, tls::SERVER_NAME).map_err(|e| Error::Msg(e.to_string()))?;
    let conn = match tokio::time::timeout(DIAL_TIMEOUT, connecting).await {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => return err(format!("не удалось подключиться к {addr}: {e}")),
        Err(_) => return err(format!("{addr} не отвечает. Проверьте, что там запущено приложение и фаервол его пропускает")),
    };
    let peer = tls::peer_id(&conn).ok_or_else(|| Error::Msg("у собеседника нет сертификата".into()))?;
    if peer == inner.identity.id {
        conn.close(0u32.into(), b"self");
        return err("это адрес этого же устройства");
    }
    if expected.as_deref().is_some_and(|e| e != peer) {
        conn.close(0u32.into(), b"mismatch");
        return err("устройство ответило чужим отпечатком");
    }
    let settings = inner.settings();
    let (mut tx, mut rx) = conn.open_bi().await.map_err(|e| Error::Msg(e.to_string()))?;
    write_frame(&mut tx, &Hs::Hello { name: settings.name.clone(), os: inner.os.clone(), proto: PROTO_VERSION, intent }).await?;

    let res = match intent {
        Intent::Trusted => match read_hs(&mut rx).await? {
            Hs::Welcome { name, os } => Ok((name, os)),
            Hs::Reject { reason } => {
                inner.lock().dial_pause.insert(peer.clone(), Instant::now());
                err(reason)
            }
            _ => err("неожиданный ответ"),
        },
        Intent::Guest => {
            let r = req.clone().unwrap_or_default();
            inner.emit(Event::GuestWaiting { req: r, name: String::new(), sas: session_sas(&conn) });
            match tokio::time::timeout(GUEST_TIMEOUT + Duration::from_secs(5), read_hs(&mut rx)).await {
                Err(_) => err("хозяин устройства не ответил"),
                Ok(Err(e)) => Err(e),
                Ok(Ok(Hs::Welcome { name, os })) => Ok((name, os)),
                Ok(Ok(Hs::Reject { reason })) => err(reason),
                Ok(Ok(_)) => err("неожиданный ответ"),
            }
        }
        Intent::Pair => client_pair(&inner, &conn, &peer, req.clone().unwrap_or_default(), &mut tx, &mut rx).await,
    };

    let (name, os) = match res {
        Ok(v) => v,
        Err(e) => {
            conn.close(0u32.into(), b"failed");
            return Err(e);
        }
    };
    let _ = tx.finish();
    let kind = if intent == Intent::Guest { PeerKind::Guest } else { PeerKind::Trusted };
    if intent == Intent::Pair {
        inner.save_trust(&peer, &name, &os, addr);
    }
    let me = inner.identity.id.clone();
    inner.install_session(conn, peer.clone(), name.clone(), os, kind, me);
    if let Some(r) = req {
        inner.emit(match intent {
            Intent::Guest => Event::GuestDone { req: r, ok: true, peer: Some(peer), reason: None },
            _ => Event::PairDone { req: r, ok: true, peer: Some(peer), name: Some(name), reason: None },
        });
    }
    Ok(())
}

async fn client_pair(inner: &Arc<Inner>, conn: &quinn::Connection, peer: &str, req: String, tx: &mut quinn::SendStream, rx: &mut quinn::RecvStream) -> Result<(String, String)> {
    match read_hs(rx).await? {
        Hs::PairStart => {}
        Hs::Reject { reason } => return err(reason),
        _ => return err("неожиданный ответ"),
    }
    let (code_tx, mut code_rx) = mpsc::unbounded_channel();
    inner.lock().code_inputs.insert(req.clone(), code_tx);
    struct Guard<'a>(&'a Inner, String);
    impl Drop for Guard<'_> {
        fn drop(&mut self) {
            self.0.lock().code_inputs.remove(&self.1);
        }
    }
    let _g = Guard(inner, req.clone());

    let me = inner.identity.id.clone();
    let peer_name = {
        let st = inner.lock();
        st.nearby.get(peer).map(|n| n.name.clone()).unwrap_or_else(|| conn.remote_address().ip().to_string())
    };
    let mut left = PAIR_ATTEMPTS;
    let mut wrong = false;
    loop {
        inner.emit(Event::PairEnterCode { req: req.clone(), name: peer_name.clone(), attempts_left: left, wrong });
        let code = match tokio::time::timeout(PAIR_TIMEOUT, code_rx.recv()).await {
            Ok(Some(Some(c))) => c,
            Ok(_) => return err("сопряжение отменено"),
            Err(_) => return err("время на ввод кода вышло"),
        };
        let (st, out) = Spake2::<Ed25519Group>::start_a(&Password::new(code.trim().as_bytes()), &SpakeId::new(me.as_bytes()), &SpakeId::new(peer.as_bytes()));
        write_frame(tx, &Hs::PairMsg { spake: hex(&out) }).await?;
        let Hs::PairMsg { spake } = read_hs(rx).await? else { return err("неожиданный ответ") };
        let msg = unhex(&spake).ok_or_else(|| Error::Msg("плохой ответ".into()))?;
        let key = st.finish(&msg).map_err(|_| Error::Msg("плохой ответ".into()))?;
        write_frame(tx, &Hs::PairConfirm { mac: hex(&pair_mac(&key, "client", &me, peer)) }).await?;
        match read_hs(rx).await? {
            Hs::PairConfirm { mac } => {
                let want = blake3::Hash::from(pair_mac(&key, "server", &me, peer));
                let got: Option<[u8; 32]> = unhex(&mac).and_then(|v| v.try_into().ok());
                if !got.is_some_and(|g| want == blake3::Hash::from(g)) {
                    return err("устройство не подтвердило код: возможен перехват, сопряжение прервано");
                }
                let Hs::Welcome { name, os } = read_hs(rx).await? else { return err("неожиданный ответ") };
                return Ok((name, os));
            }
            Hs::PairFail { left: l } => {
                left = l;
                wrong = true;
                if l == 0 {
                    return err("код введён неверно слишком много раз");
                }
            }
            Hs::Reject { reason } => return err(reason),
            _ => return err("неожиданный ответ"),
        }
    }
}

/// Входящая сторона рукопожатия.
async fn serve_handshake(inner: Arc<Inner>, conn: quinn::Connection) -> Result<()> {
    let peer = tls::peer_id(&conn).ok_or_else(|| Error::Msg("нет сертификата".into()))?;
    if peer == inner.identity.id {
        return err("сам себе");
    }
    let (mut tx, mut rx) = tokio::time::timeout(Duration::from_secs(5), conn.accept_bi()).await.map_err(|_| Error::Msg("таймаут".into()))?.map_err(|e| Error::Msg(e.to_string()))?;
    let hello = tokio::time::timeout(HANDSHAKE_STEP, read_hs(&mut rx)).await.map_err(|_| Error::Msg("таймаут".into()))??;
    let Hs::Hello { name, os, proto, intent } = hello else { return err("ждали Hello") };
    let name: String = name.chars().filter(|c| !c.is_control()).take(40).collect();
    let name = if name.trim().is_empty() { "Без имени".to_string() } else { name };
    let os: String = os.chars().take(16).collect();
    if proto != PROTO_VERSION {
        write_frame(&mut tx, &Hs::Reject { reason: "разные версии приложения: обновите обе копии".into() }).await?;
        return Ok(());
    }
    let me = inner.settings();
    let addr = conn.remote_address();
    let ip = addr.ip();
    let welcome = Hs::Welcome { name: me.name.clone(), os: inner.os.clone() };

    match intent {
        Intent::Trusted => {
            if !inner.lock().trusted.value.peers.contains_key(&peer) {
                write_frame(&mut tx, &Hs::Reject { reason: "устройство больше не сопряжено".into() }).await?;
                tokio::time::sleep(Duration::from_millis(200)).await;
                return Ok(());
            }
            write_frame(&mut tx, &welcome).await?;
            let _ = tx.finish();
            inner.install_session(conn, peer.clone(), name, os, PeerKind::Trusted, peer);
        }
        Intent::Guest => {
            if !inner.claim_prompt(ip) {
                write_frame(&mut tx, &Hs::Reject { reason: "устройство сейчас не принимает запросы, попробуйте через пару секунд".into() }).await?;
                tokio::time::sleep(Duration::from_millis(200)).await;
                return Ok(());
            }
            let req = uuid::Uuid::new_v4().to_string();
            let (d_tx, d_rx) = oneshot::channel();
            inner.lock().guest_prompts.insert(req.clone(), d_tx);
            inner.emit(Event::GuestRequest { req: req.clone(), name: name.clone(), os: os.clone(), addr: ip.to_string(), sas: session_sas(&conn) });
            let accepted = tokio::select! {
                r = tokio::time::timeout(GUEST_TIMEOUT, d_rx) => matches!(r, Ok(Ok(true))),
                _ = conn.closed() => false,
            };
            inner.lock().guest_prompts.remove(&req);
            inner.release_prompt(ip);
            if !accepted {
                inner.emit(Event::GuestDone { req, ok: false, peer: Some(peer), reason: None });
                let _ = write_frame(&mut tx, &Hs::Reject { reason: "запрос отклонён".into() }).await;
                tokio::time::sleep(Duration::from_millis(200)).await;
                return Ok(());
            }
            write_frame(&mut tx, &welcome).await?;
            let _ = tx.finish();
            inner.install_session(conn, peer.clone(), name, os, PeerKind::Guest, peer.clone());
            inner.emit(Event::GuestDone { req, ok: true, peer: Some(peer), reason: None });
        }
        Intent::Pair => {
            if !inner.claim_prompt(ip) {
                write_frame(&mut tx, &Hs::Reject { reason: "устройство сейчас не принимает запросы, попробуйте через пару секунд".into() }).await?;
                tokio::time::sleep(Duration::from_millis(200)).await;
                return Ok(());
            }
            let res = server_pair(&inner, &conn, &peer, &name, &os, &welcome, &mut tx, &mut rx).await;
            inner.release_prompt(ip);
            match res? {
                true => {
                    inner.save_trust(&peer, &name, &os, addr);
                    let _ = tx.finish();
                    inner.install_session(conn, peer.clone(), name, os, PeerKind::Trusted, peer);
                }
                false => {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn server_pair(inner: &Arc<Inner>, conn: &quinn::Connection, peer: &str, name: &str, os: &str, welcome: &Hs, tx: &mut quinn::SendStream, rx: &mut quinn::RecvStream) -> Result<bool> {
    let me = inner.identity.id.clone();
    let code = format!("{:06}", rand::rng().random_range(0..1_000_000u32));
    let req = uuid::Uuid::new_v4().to_string();
    let cancel = CancellationToken::new();
    inner.lock().pair_cancels.insert(req.clone(), cancel.clone());
    inner.emit(Event::PairShowCode { req: req.clone(), code: code.clone(), name: name.to_string(), os: os.to_string(), addr: conn.remote_address().ip().to_string() });
    write_frame(tx, &Hs::PairStart).await?;

    let done = |ok: bool, reason: Option<String>| {
        inner.lock().pair_cancels.remove(&req);
        inner.emit(Event::PairDone { req: req.clone(), ok, peer: Some(peer.to_string()), name: Some(name.to_string()), reason });
    };

    let mut left = PAIR_ATTEMPTS;
    while left > 0 {
        let incoming = tokio::select! {
            m = tokio::time::timeout(PAIR_TIMEOUT, read_hs(rx)) => m,
            _ = cancel.cancelled() => {
                let _ = write_frame(tx, &Hs::Reject { reason: "сопряжение отменено на том устройстве".into() }).await;
                done(false, Some("отменено".into()));
                return Ok(false);
            }
        };
        let Ok(Ok(Hs::PairMsg { spake })) = incoming else {
            done(false, Some("второе устройство отключилось".into()));
            return Ok(false);
        };
        let (st, out) = Spake2::<Ed25519Group>::start_b(&Password::new(code.as_bytes()), &SpakeId::new(peer.as_bytes()), &SpakeId::new(me.as_bytes()));
        write_frame(tx, &Hs::PairMsg { spake: hex(&out) }).await?;
        // Без таймаута незнакомец мог бы замолчать здесь и навсегда занять единственный слот запроса.
        let confirm = tokio::select! {
            m = tokio::time::timeout(HANDSHAKE_STEP, read_hs(rx)) => m,
            _ = cancel.cancelled() => {
                done(false, Some("отменено".into()));
                return Ok(false);
            }
        };
        let Ok(Ok(Hs::PairConfirm { mac })) = confirm else {
            done(false, Some("второе устройство отключилось".into()));
            return Ok(false);
        };
        let key = unhex(&spake).and_then(|m| st.finish(&m).ok());
        let ok = key.as_ref().is_some_and(|k| {
            let got: Option<[u8; 32]> = unhex(&mac).and_then(|v| v.try_into().ok());
            got.is_some_and(|g| blake3::Hash::from(pair_mac(k, "client", peer, &me)) == blake3::Hash::from(g))
        });
        if ok {
            let k = key.unwrap();
            write_frame(tx, &Hs::PairConfirm { mac: hex(&pair_mac(&k, "server", peer, &me)) }).await?;
            write_frame(tx, welcome).await?;
            done(true, None);
            return Ok(true);
        }
        left -= 1;
        write_frame(tx, &Hs::PairFail { left }).await?;
    }
    done(false, Some("код введён неверно три раза".into()));
    Ok(false)
}

async fn run_session(inner: Arc<Inner>, s: SessionRef, sid: u64, conn: quinn::Connection) {
    loop {
        tokio::select! {
            uni = conn.accept_uni() => {
                let Ok(mut r) = uni else { break };
                let (i, s2) = (inner.clone(), s.clone());
                tokio::spawn(async move {
                    let limit = if s2.kind == PeerKind::Trusted { MAX_MSG } else { MAX_GUEST_MSG };
                    if let Ok(m) = read_frame::<Msg>(&mut r, limit).await {
                        handle_msg(i, s2, m).await;
                    }
                });
            }
            bi = conn.accept_bi() => {
                let Ok((tx, mut rx)) = bi else { break };
                let (i, s2) = (inner.clone(), s.clone());
                tokio::spawn(async move {
                    let mut tag = [0u8; 1];
                    if rx.read_exact(&mut tag).await.is_err() {
                        return;
                    }
                    match tag[0] {
                        TAG_TRANSFER => transfer::receive(i, s2, tx, rx).await,
                        TAG_SPEED => speed_echo(tx, rx).await,
                        _ => {}
                    }
                });
            }
        }
    }
    inner.session_closed(&s.peer, sid);
}

async fn speed_echo(mut tx: quinn::SendStream, mut rx: quinn::RecvStream) {
    let mut d = [0u8; 4];
    if rx.read_exact(&mut d).await.is_err() {
        return;
    }
    let secs = u32::from_be_bytes(d).clamp(1, 10) as u64;
    let t0 = Instant::now();
    let mut got = 0u64;
    while let Ok(Some(c)) = rx.read_chunk(1024 * 1024, false).await {
        got += c.bytes.len() as u64;
    }
    let reply = SpeedReply { bytes: got, ms: t0.elapsed().as_millis() as u64 };
    if write_frame(&mut tx, &reply).await.is_err() {
        return;
    }
    let buf = vec![0u8; 256 * 1024];
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if tx.write_all(&buf).await.is_err() {
            return;
        }
    }
    let _ = tx.finish();
    let _ = tx.stopped().await;
}

pub(crate) fn is_web_url(t: &str) -> bool {
    let t = t.trim();
    (t.starts_with("http://") || t.starts_with("https://")) && !t.contains(char::is_whitespace) && t.len() < 8192
}

async fn handle_msg(inner: Arc<Inner>, s: SessionRef, m: Msg) {
    let trusted = s.kind == PeerKind::Trusted;
    match m {
        Msg::Text { text, open } => {
            if text.len() > MAX_TEXT {
                return;
            }
            inner.push_timeline(&s.peer, Direction::In, TimelineBody::Text { text: text.clone() });
            let name = inner.peer_name(&s.peer);
            if open && trusted && is_web_url(&text) {
                inner.emit(Event::OpenUrl { peer: s.peer.clone(), name, url: text.trim().to_string() });
            } else {
                inner.emit(Event::TextIn { peer: s.peer.clone(), name, text });
            }
        }
        Msg::Clipboard { text } if trusted && text.len() <= MAX_CLIPBOARD => {
            let on = inner.lock().trusted.value.peers.get(&s.peer).is_some_and(|p| p.clipboard_sync);
            if on {
                inner.emit(Event::ClipboardIn { peer: s.peer.clone(), text });
            }
        }
        Msg::Notes { notes } if trusted => {
            let mut changed = vec![];
            {
                let mut st = inner.lock();
                for n in notes {
                    changed.extend(st.notes.value.merge(n));
                }
                if !changed.is_empty() {
                    let _ = st.notes.save();
                }
            }
            if !changed.is_empty() {
                inner.emit(Event::NotesChanged);
                inner.broadcast_notes(changed, Some(&s.peer));
            }
        }
        Msg::Rename { name } => {
            let name: String = name.chars().filter(|c| !c.is_control()).take(40).collect();
            let mut st = inner.lock();
            if let Some(x) = st.sessions.get_mut(&s.peer) {
                x.name = name.clone();
            }
            if let Some(p) = st.trusted.value.peers.get_mut(&s.peer) {
                p.name = name;
                let _ = st.trusted.save();
            }
            drop(st);
            inner.emit(Event::Changed);
        }
        Msg::Unpair if trusted => {
            let name = inner.peer_name(&s.peer);
            {
                let mut st = inner.lock();
                st.trusted.value.peers.remove(&s.peer);
                let _ = st.trusted.save();
                st.timeline.retain(|i| i.peer != s.peer);
                if let Some(x) = st.sessions.get(&s.peer) {
                    x.conn.close(0u32.into(), b"unpaired");
                }
            }
            inner.drop_peer_resume(&s.peer);
            inner.persist_timeline();
            inner.emit(Event::Unpaired { peer: s.peer.clone(), name });
            inner.emit(Event::Changed);
        }
        Msg::DropResume { id } if trusted => inner.peer_dropped_resume(&s.peer, &id),
        _ => {}
    }
}
