//! Гостевая страница: QR-код, браузер телефона, никакого приложения на той стороне.
//! Обычный HTTP внутри локалки, поэтому: токен 128 бит в адресе, привязка к первому
//! IP, таймер и явное закрытие. Содержимое по сети идёт без шифрования, интерфейс об этом говорит.

use crate::model::*;
use crate::node::Inner;
use crate::sanitize::{part_of, safe_name, unique_path};
use crate::{err, net, now_ms, transfer, Error, Result};
use axum::body::Body;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use futures_util::StreamExt;
use rand::Rng;
use serde::Deserialize;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

const LIFETIME: Duration = Duration::from_secs(30 * 60);
/// Сколько страница ещё живёт после последней передачи, если 30 минут уже вышли.
const GRACE: Duration = Duration::from_secs(5 * 60);
const MAX_BATCHES: usize = 1000;
const PAGE: &str = include_str!("../assets/guest.html");

#[derive(Default)]
struct Shared {
    files: Vec<(GuestFile, PathBuf)>,
    texts: Vec<GuestText>,
    claimed: Option<IpAddr>,
    received: Vec<GuestReceived>,
    /// Пачка с телефона → её папка с датой и временем.
    batches: HashMap<String, PathBuf>,
}

pub struct GuestWeb {
    inner: Arc<Inner>,
    token: String,
    url: String,
    qr_svg: String,
    /// Сдвигается вперёд передачами: фильм на 10 ГБ не обрывается на 30-й минуте.
    expires_at: AtomicU64,
    /// Идущие загрузки и скачивания. Пока они есть, страница не закрывается по таймеру.
    active: AtomicUsize,
    stop: CancellationToken,
    shared: Mutex<Shared>,
}

/// Отметка «идёт передача» на время жизни запроса.
struct Busy(Arc<GuestWeb>);

impl Busy {
    fn new(web: &Arc<GuestWeb>) -> Self {
        web.active.fetch_add(1, Ordering::SeqCst);
        Self(web.clone())
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.touch();
        self.0.active.fetch_sub(1, Ordering::SeqCst);
    }
}

fn valid_batch(b: &str) -> bool {
    !b.is_empty() && b.len() <= 64 && b.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
}

fn qr(url: &str) -> Result<String> {
    use qrcode::render::svg;
    let code = qrcode::QrCode::with_error_correction_level(url.as_bytes(), qrcode::EcLevel::M).map_err(|e| Error::Msg(e.to_string()))?;
    Ok(code.render::<svg::Color<'_>>().min_dimensions(240, 240).dark_color(svg::Color("#0b2a45")).light_color(svg::Color("#ffffff")).quiet_zone(true).build())
}

impl GuestWeb {
    pub async fn start(inner: Arc<Inner>, ip: Option<String>) -> Result<Arc<Self>> {
        let ip = match ip {
            Some(s) => s.parse::<IpAddr>().map_err(|_| Error::Msg("неверный адрес".into()))?,
            None => match net::primary_ip() {
                Some(v4) => IpAddr::V4(v4),
                None if !inner.cfg.discovery => IpAddr::from([127, 0, 0, 1]),
                None => return err("нет подключения к локальной сети"),
            },
        };
        let listener = match tokio::net::TcpListener::bind(("0.0.0.0", inner.cfg.guest_port)).await {
            Ok(l) => l,
            Err(_) => tokio::net::TcpListener::bind(("0.0.0.0", 0)).await?,
        };
        let port = listener.local_addr()?.port();
        let bytes: [u8; 16] = rand::rng().random();
        let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let url = format!("http://{ip}:{port}/{token}/");
        let web = Arc::new(Self {
            qr_svg: qr(&url)?,
            url,
            token,
            expires_at: AtomicU64::new(now_ms() + LIFETIME.as_millis() as u64),
            active: AtomicUsize::new(0),
            stop: CancellationToken::new(),
            shared: Mutex::new(Shared::default()),
            inner: inner.clone(),
        });

        let app = Router::new()
            .route("/{token}/", get(page))
            .route("/{token}/state", get(state))
            .route("/{token}/file/{id}", get(download))
            .route("/{token}/text", post(text))
            .route("/{token}/upload", post(upload).layer(DefaultBodyLimit::disable()))
            .layer(middleware::from_fn_with_state(web.clone(), guard))
            .with_state(web.clone());

        let srv = web.clone();
        let stop = web.stop.clone();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).with_graceful_shutdown(stop.cancelled_owned()).await;
            let _ = srv;
        });
        let timer = web.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                    _ = timer.stop.cancelled() => return,
                }
                if timer.active.load(Ordering::SeqCst) == 0 && now_ms() >= timer.expires_at.load(Ordering::SeqCst) {
                    timer.stop();
                    timer.inner.guest_web_ended(&timer);
                    return;
                }
            }
        });
        Ok(web)
    }

    pub fn stop(&self) {
        self.stop.cancel();
    }

    /// После передачи страница живёт ещё минимум `GRACE`.
    fn touch(&self) {
        self.expires_at.fetch_max(now_ms() + GRACE.as_millis() as u64, Ordering::SeqCst);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn info(&self) -> GuestInfo {
        let s = self.lock();
        GuestInfo {
            url: self.url.clone(),
            qr_svg: self.qr_svg.clone(),
            expires_at: self.expires_at.load(Ordering::SeqCst),
            claimed_by: s.claimed.map(|i| i.to_string()),
            files: s.files.iter().map(|(f, _)| f.clone()).collect(),
            texts: s.texts.clone(),
            received: s.received.clone(),
        }
    }

    pub fn add_paths(&self, paths: &[PathBuf]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let items = transfer::expand(paths, self.inner.cfg.source.as_deref())?;
        let mut s = self.lock();
        for item in items {
            if let Some(src) = item.src {
                let id: u64 = rand::rng().random();
                s.files.push((GuestFile { id: format!("{id:016x}"), name: item.offer.path, size: item.offer.size }, src));
            }
        }
        Ok(())
    }

    pub fn add_text(&self, text: String, from_guest: bool) {
        self.lock().texts.push(GuestText { from_guest, text, ts: now_ms() });
    }

    fn notify(&self) {
        self.inner.emit(Event::GuestWeb { info: Some(self.info()) });
    }
}

fn eq_ct(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |x, (p, q)| x | (p ^ q)) == 0
}

async fn guard(State(web): State<Arc<GuestWeb>>, ConnectInfo(addr): ConnectInfo<SocketAddr>, req: Request, next: Next) -> Response {
    let token = req.uri().path().trim_start_matches('/').split('/').next().unwrap_or("");
    if !eq_ct(token.as_bytes(), web.token.as_bytes()) {
        return (StatusCode::NOT_FOUND, "Ссылка не действует").into_response();
    }
    // Сессия достаётся первому открывшему. Подсмотренный адрес со второго устройства не сработает.
    let first = {
        let mut s = web.lock();
        match s.claimed {
            Some(ip) if ip != addr.ip() => return (StatusCode::FORBIDDEN, "Этой ссылкой уже пользуется другое устройство").into_response(),
            Some(_) => false,
            None => {
                s.claimed = Some(addr.ip());
                true
            }
        }
    };
    if first {
        web.notify();
    }
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; form-action 'none'; base-uri 'none'"));
    res
}

async fn page() -> Html<&'static str> {
    Html(PAGE)
}

async fn state(State(web): State<Arc<GuestWeb>>) -> Response {
    let body = {
        let s = web.lock();
        serde_json::json!({
            "host": web.inner.settings().name,
            "files": s.files.iter().map(|(f, _)| f).collect::<Vec<_>>(),
            "texts": s.texts,
            "expiresAt": web.expires_at.load(Ordering::SeqCst),
            "batchFolders": web.inner.settings().batch_folders,
        })
    };
    ([(header::CONTENT_TYPE, "application/json")], body.to_string()).into_response()
}

async fn download(State(web): State<Arc<GuestWeb>>, Path((_t, id)): Path<(String, String)>) -> Response {
    let found = web.lock().files.iter().find(|(f, _)| f.id == id).cloned();
    let Some((f, path)) = found else { return StatusCode::NOT_FOUND.into_response() };
    let source = web.inner.cfg.source.clone();
    let opened = tokio::task::spawn_blocking(move || crate::source::open(source.as_deref(), &path)).await;
    let Ok(Ok(file)) = opened else { return StatusCode::GONE.into_response() };
    let file = tokio::fs::File::from_std(file);
    let base = f.name.rsplit('/').next().unwrap_or("file");
    let encoded = percent_encoding::utf8_percent_encode(base, percent_encoding::NON_ALPHANUMERIC);
    let disposition = format!("attachment; filename*=UTF-8''{encoded}");
    // Отметка живёт вместе с телом ответа и снимается, когда скачивание кончилось или оборвалось.
    let busy = Busy::new(&web);
    let stream = tokio_util::io::ReaderStream::with_capacity(file, 256 * 1024).map(move |c| {
        let _ = &busy;
        c
    });
    Response::builder()
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, f.size)
        .header(header::CONTENT_DISPOSITION, disposition)
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn text(State(web): State<Arc<GuestWeb>>, body: String) -> StatusCode {
    if body.is_empty() || body.len() > 1024 * 1024 {
        return StatusCode::BAD_REQUEST;
    }
    web.add_text(body, true);
    web.notify();
    StatusCode::NO_CONTENT
}

#[derive(Deserialize)]
struct UploadQuery {
    name: String,
    size: Option<u64>,
    /// Метка пачки от страницы: файлы с одной меткой ложатся в одну папку с датой и временем.
    batch: Option<String>,
}

async fn upload(State(web): State<Arc<GuestWeb>>, Query(q): Query<UploadQuery>, req: Request) -> Response {
    let Some(name) = safe_name(q.name.rsplit(['/', '\\']).next().unwrap_or("")) else {
        return (StatusCode::BAD_REQUEST, "Недопустимое имя файла").into_response();
    };
    let _busy = Busy::new(&web);
    let base = web.inner.settings().download_dir;
    if std::fs::create_dir_all(&base).is_err() {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Папка загрузок недоступна").into_response();
    }
    if let (Some(sz), Ok(free)) = (q.size, fs4::available_space(&base)) {
        if free < sz.saturating_add(32 * 1024 * 1024) {
            return (StatusCode::INSUFFICIENT_STORAGE, "На устройстве мало места").into_response();
        }
    }
    let dir = match q.batch.as_deref().filter(|b| valid_batch(b)) {
        Some(b) => {
            let mut s = web.lock();
            match s.batches.get(b) {
                Some(d) => d.clone(),
                None if s.batches.len() < MAX_BATCHES => {
                    let d = crate::sanitize::batch_dir(&base);
                    s.batches.insert(b.to_string(), d.clone());
                    d
                }
                None => base.clone(),
            }
        }
        None => base.clone(),
    };
    if std::fs::create_dir_all(&dir).is_err() {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Не удалось создать папку").into_response();
    }
    let target = unique_path(&dir.join(&name));
    let part = part_of(&target);
    let Ok(mut file) = tokio::fs::OpenOptions::new().write(true).create_new(true).open(&part).await else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Не удалось создать файл").into_response();
    };
    let idx = {
        let mut s = web.lock();
        s.received.push(GuestReceived { name: name.clone(), size: q.size.unwrap_or(0), done: 0, finished: false, path: target.clone() });
        s.received.len() - 1
    };
    let mut stream = req.into_body().into_data_stream();
    let mut done = 0u64;
    let mut last = Instant::now();
    let mut failed = false;
    while let Some(chunk) = stream.next().await {
        let Ok(c) = chunk else {
            failed = true;
            break;
        };
        if file.write_all(&c).await.is_err() {
            failed = true;
            break;
        }
        done += c.len() as u64;
        if last.elapsed() > Duration::from_millis(250) {
            last = Instant::now();
            web.lock().received[idx].done = done;
            web.notify();
        }
    }
    if file.flush().await.is_err() || q.size.is_some_and(|s| s != done) {
        failed = true;
    }
    drop(file);
    if failed {
        let _ = tokio::fs::remove_file(&part).await;
        if dir != base {
            let _ = std::fs::remove_dir(&dir); // только если пустая
        }
        web.lock().received.remove(idx);
        web.notify();
        return (StatusCode::BAD_REQUEST, "Загрузка оборвалась").into_response();
    }
    if tokio::fs::rename(&part, &target).await.is_err() {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Не удалось сохранить файл").into_response();
    }
    transfer::mark_from_network(&target);
    {
        let mut s = web.lock();
        if let Some(r) = s.received.iter_mut().find(|r| r.path == target) {
            r.done = done;
            r.size = done;
            r.finished = true;
        }
    }
    web.notify();
    StatusCode::NO_CONTENT.into_response()
}

