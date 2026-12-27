//! Android. Узел живёт в фоновой службе (KopirService.kt) и не зависит от окна: служба
//! поднимает его сама, в том числе после перезагрузки. Окно Tauri подключается к готовому узлу.
//!
//! Всё общение с системой идёт через один класс Kotlin, `Bridge`. Методы, которые зовём мы,
//! принимают и возвращают только строки: одна подпись на всех вместо десятка разных.

use crate::{Launch, Shared, R};
use jni::objects::{GlobalRef, JClass, JObject, JString, JValue};
use jni::sys::{jboolean, jstring};
use jni::{JNIEnv, JavaVM};
use kopir_core::proto::OfferItem;
use kopir_core::source::FileSource;
use kopir_core::transfer::LocalItem;
use kopir_core::{Direction, Event, Node, NodeConfig, PeerKind, TransferState};
use serde::Deserialize;
use std::os::fd::FromRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, RunEvent, WebviewWindowBuilder};
use tokio::sync::{mpsc::UnboundedReceiver, oneshot};

static JAVA: OnceLock<(JavaVM, GlobalRef)> = OnceLock::new();
static NODE: Mutex<Option<Node>> = Mutex::new(None);
static APP: Mutex<Option<AppHandle>> = Mutex::new(None);
static VISIBLE: AtomicBool = AtomicBool::new(false);
static LAST_CLIP: Mutex<Option<blake3::Hash>> = Mutex::new(None);
static PICK: Mutex<Option<oneshot::Sender<Vec<PathBuf>>>> = Mutex::new(None);
/// То, что ждёт окна: «Поделиться», нажатое уведомление, вопросы от других устройств.
static LAUNCH: Mutex<Launch> = Mutex::new(Launch { share: None, open_peer: None, pending: vec![] });

fn lock<T>(m: &'static Mutex<T>) -> MutexGuard<'static, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn node() -> Option<Node> {
    lock(&NODE).clone()
}

fn app() -> Option<AppHandle> {
    lock(&APP).clone()
}

/* Отсюда в Kotlin */

fn call(method: &str, args: &[&str]) -> R<Option<String>> {
    let fail = |e: String| format!("Android ({method}): {e}");
    let (vm, class) = JAVA.get().ok_or_else(|| fail("служба не запущена".into()))?;
    let mut guard = vm.attach_current_thread().map_err(|e| fail(e.to_string()))?;
    let env: &mut JNIEnv = &mut guard;
    let class: &JClass = class.as_obj().into();
    let res = env.with_local_frame(args.len() as i32 + 8, |env| -> jni::errors::Result<Option<String>> {
        let mut strings: Vec<JObject> = Vec::with_capacity(args.len());
        for a in args {
            strings.push(env.new_string(a)?.into());
        }
        let values: Vec<JValue> = strings.iter().map(JValue::Object).collect();
        let sig = format!("({})Ljava/lang/String;", "Ljava/lang/String;".repeat(args.len()));
        let out = env.call_static_method(class, method, sig, &values)?.l()?;
        if out.is_null() {
            return Ok(None);
        }
        let out = JString::from(out);
        let text: String = env.get_string(&out)?.into();
        Ok(Some(text))
    });
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_describe();
        let _ = env.exception_clear();
    }
    res.map_err(|e| fail(e.to_string()))
}

/// Методы-действия: `null` — получилось, иначе текст ошибки для человека.
fn act(method: &str, args: &[&str]) -> R<()> {
    match call(method, args)? {
        None => Ok(()),
        Some(e) => Err(e),
    }
}

fn tell(method: &str, args: &[&str]) {
    if let Err(e) = act(method, args) {
        eprintln!("{e}");
    }
}

/* Файлы */

struct ContentFiles;

#[derive(Deserialize)]
struct ContentItem {
    src: Option<String>,
    path: String,
    size: u64,
    dir: bool,
    mtime: Option<u64>,
}

#[derive(Deserialize)]
struct ContentList {
    error: Option<String>,
    #[serde(default)]
    items: Vec<ContentItem>,
}

fn content(p: &Path) -> Option<&str> {
    p.to_str().filter(|s| s.starts_with("content://"))
}

impl FileSource for ContentFiles {
    fn expand(&self, path: &Path) -> Option<kopir_core::Result<Vec<LocalItem>>> {
        let uri = content(path)?;
        let list = call("expand", &[uri]).and_then(|s| {
            let l: ContentList = serde_json::from_str(&s.unwrap_or_default()).map_err(|e| e.to_string())?;
            l.error.map_or(Ok(l.items), Err)
        });
        Some(list.map_err(kopir_core::Error::Msg).map(|items| {
            items
                .into_iter()
                .map(|i| LocalItem { src: i.src.map(PathBuf::from), offer: OfferItem { path: i.path, size: i.size, dir: i.dir, mtime: i.mtime } })
                .collect()
        }))
    }

    fn open(&self, path: &Path) -> Option<std::io::Result<std::fs::File>> {
        let uri = content(path)?;
        let fd = call("openFd", &[uri]).and_then(|s| {
            let s = s.unwrap_or_default();
            s.parse::<i32>().ok().filter(|f| *f >= 0).ok_or(s)
        });
        // SAFETY: Kotlin отдал дескриптор через detachFd и больше им не владеет.
        Some(fd.map(|f| unsafe { std::fs::File::from_raw_fd(f) }).map_err(std::io::Error::other))
    }
}

/* События ядра. Работает и без окна */

fn question_id(ev: &Event) -> Option<&str> {
    match ev {
        Event::PairShowCode { req, .. } | Event::GuestRequest { req, .. } => Some(req),
        Event::Offer { transfer, .. } => Some(&transfer.id),
        _ => None,
    }
}

/// Уведомление. `kind`: `msg` — обычное, `ask` — ждёт ответа. `extra` — устройство или ссылка.
fn notify(node: &Node, kind: &str, id: &str, title: &str, text: &str, extra: &str) {
    if VISIBLE.load(Ordering::SeqCst) || (kind == "msg" && !node.snapshot().settings.notifications) {
        return;
    }
    tell("notify", &[kind, id, title, text, extra]);
}

fn answered(id: &str) {
    let had = {
        let mut l = lock(&LAUNCH);
        let before = l.pending.len();
        l.pending.retain(|e| question_id(e) != Some(id));
        l.pending.len() != before
    };
    if had {
        tell("unnotify", &[id]);
    }
}

fn on_event(node: &Node, ev: &Event) {
    if question_id(ev).is_some() {
        lock(&LAUNCH).pending.push(ev.clone());
    }
    match ev {
        Event::PairShowCode { req, name, .. } => notify(node, "ask", req, &format!("{name} хочет подключиться"), "Нажмите, чтобы увидеть код", ""),
        Event::GuestRequest { req, name, .. } => notify(node, "ask", req, &format!("{name} просит подключиться на один раз"), "Нажмите, чтобы ответить", ""),
        Event::Offer { transfer, from_name } => notify(node, "ask", &transfer.id, &format!("{from_name} отправляет файлы"), &transfer.title, &transfer.peer),
        Event::PairDone { req, .. } | Event::GuestDone { req, .. } => answered(req),
        Event::ClipboardIn { text, .. } => write_clipboard(text),
        Event::OpenUrl { peer, name, url } => {
            // Из фона Android открывать другие приложения не даёт: тогда ссылка ждёт нажатия.
            if VISIBLE.load(Ordering::SeqCst) {
                let _ = open_url(url);
            } else {
                tell("notify", &["url", &format!("url-{peer}"), &format!("{name} прислал ссылку"), url, url]);
            }
        }
        Event::TextIn { peer, name, text } => {
            let short: String = text.chars().take(300).collect();
            notify(node, "msg", peer, name, &short, peer);
        }
        Event::Transfer { transfer: t } => {
            if t.state != TransferState::Waiting {
                answered(&t.id);
            }
            let got = matches!(t.state, TransferState::Done | TransferState::Partial);
            if t.dir == Direction::In && got {
                if let Some(p) = &t.saved_to {
                    tell("scan", &[&p.to_string_lossy()]);
                }
                notify(node, "msg", &t.id, "Файлы получены", &t.title, &t.peer);
            } else if t.dir == Direction::Out && got {
                notify(node, "msg", &t.id, "Файлы отправлены", &t.title, &t.peer);
            } else if t.state == TransferState::Failed {
                notify(node, "msg", &t.id, "Передача не удалась", &t.title, &t.peer);
            }
        }
        _ => {}
    }
}

/// Строка в постоянном уведомлении службы и решение, держать ли телефон бодрым.
fn push_status(node: &Node) {
    let s = node.snapshot();
    let active: Vec<_> = s.transfers.iter().filter(|t| t.state == TransferState::Active).collect();
    let names: Vec<_> = s.peers.iter().filter(|p| p.connected && p.kind != PeerKind::Nearby).map(|p| p.name.as_str()).collect();
    let (text, percent) = if active.is_empty() {
        (if names.is_empty() { "Жду свои устройства".into() } else { format!("На связи: {}", names.join(", ")) }, "-1".to_string())
    } else {
        let total: u64 = active.iter().map(|t| t.total).sum();
        let done: u64 = active.iter().map(|t| t.done).sum();
        let p = (done * 100).checked_div(total).unwrap_or(0).min(100);
        (format!("Передаю файлы, {p}%"), p.to_string())
    };
    let flag = |b: bool| if b { "1" } else { "0" };
    let busy = !s.transfers.is_empty() || s.guest.is_some();
    tell("status", &[&text, &percent, flag(busy), flag(!names.is_empty()), flag(s.settings.keep_awake)]);
}

async fn pump(node: Node, mut rx: UnboundedReceiver<Event>) {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut dirty = true;
    loop {
        tokio::select! {
            ev = rx.recv() => {
                let Some(ev) = ev else { return };
                on_event(&node, &ev);
                dirty = true;
                // Спрятанному окну ход передачи не нужен: открывшись, оно перечитает всё само.
                let progress = matches!(&ev, Event::Transfer { transfer } if transfer.state == TransferState::Active);
                if progress && !VISIBLE.load(Ordering::SeqCst) {
                    continue;
                }
                if let Some(a) = app() {
                    let _ = a.emit("kopir", &ev);
                }
            }
            _ = tick.tick(), if dirty => {
                dirty = false;
                push_status(&node);
            }
        }
    }
}

/* Из Kotlin сюда */

fn text(env: &mut JNIEnv, s: &JString) -> String {
    if s.is_null() {
        return String::new();
    }
    env.get_string(s).map(|v| v.into()).unwrap_or_default()
}

fn lines(s: &str) -> Vec<PathBuf> {
    s.lines().filter(|l| !l.is_empty()).map(PathBuf::from).collect()
}

fn poke_ui() {
    if let Some(a) = app() {
        let _ = a.emit("kopir-launch", ());
    }
}

fn start(data: String, downloads: String, name: String) -> Result<(), String> {
    let mut slot = lock(&NODE);
    if slot.is_some() {
        return Ok(());
    }
    let mut cfg = NodeConfig::new(data.into(), downloads.into());
    cfg.default_name = Some(name).filter(|n| !n.trim().is_empty());
    cfg.source = Some(Arc::new(ContentFiles));
    let (node, rx) = tauri::async_runtime::block_on(Node::start(cfg)).map_err(|e| e.to_string())?;
    *slot = Some(node.clone());
    tauri::async_runtime::spawn(pump(node, rx));
    Ok(())
}

/// Поднимает узел, если он ещё не поднят. Возвращает `null` или текст ошибки.
#[no_mangle]
pub extern "system" fn Java_kz_bralin_kopir_Bridge_nativeStart<'l>(mut env: JNIEnv<'l>, class: JClass<'l>, data: JString<'l>, downloads: JString<'l>, name: JString<'l>) -> jstring {
    if JAVA.get().is_none() {
        if let (Ok(vm), Ok(c)) = (env.get_java_vm(), env.new_global_ref(&class)) {
            let _ = JAVA.set((vm, c));
        }
    }
    let (data, downloads, name) = (text(&mut env, &data), text(&mut env, &downloads), text(&mut env, &name));
    match start(data, downloads, name) {
        Ok(()) => std::ptr::null_mut(),
        Err(e) => env.new_string(e).map(|s| s.into_raw()).unwrap_or(std::ptr::null_mut()),
    }
}

#[no_mangle]
pub extern "system" fn Java_kz_bralin_kopir_Bridge_nativeStop(_: JNIEnv, _: JClass) {
    if let Some(n) = lock(&NODE).take() {
        n.shutdown();
    }
}

/// Дескрипторы сокетов через запятую: служба привязывает их к Wi-Fi.
#[no_mangle]
pub extern "system" fn Java_kz_bralin_kopir_Bridge_nativeSockets<'l>(env: JNIEnv<'l>, _: JClass<'l>) -> jstring {
    let fds = node().map(|n| n.socket_fds()).unwrap_or_default();
    let s = fds.iter().map(|f| f.to_string()).collect::<Vec<_>>().join(",");
    env.new_string(s).map(|s| s.into_raw()).unwrap_or(std::ptr::null_mut())
}

#[no_mangle]
pub extern "system" fn Java_kz_bralin_kopir_Bridge_nativeNetworkChanged(_: JNIEnv, _: JClass) {
    if let Some(n) = node() {
        n.network_changed();
    }
}

#[no_mangle]
pub extern "system" fn Java_kz_bralin_kopir_Bridge_nativeVisible(_: JNIEnv, _: JClass, on: jboolean) {
    VISIBLE.store(on != 0, Ordering::SeqCst);
}

#[no_mangle]
pub extern "system" fn Java_kz_bralin_kopir_Bridge_nativeClipWanted(_: JNIEnv, _: JClass) -> jboolean {
    node().is_some_and(|n| n.clipboard_enabled()) as jboolean
}

#[no_mangle]
pub extern "system" fn Java_kz_bralin_kopir_Bridge_nativeClip<'l>(mut env: JNIEnv<'l>, _: JClass<'l>, value: JString<'l>) {
    let value = text(&mut env, &value);
    let hash = blake3::hash(value.as_bytes());
    if value.is_empty() || lock(&LAST_CLIP).replace(hash) == Some(hash) {
        return;
    }
    if let Some(n) = node() {
        tauri::async_runtime::spawn(async move { n.broadcast_clipboard(value) });
    }
}

#[no_mangle]
pub extern "system" fn Java_kz_bralin_kopir_Bridge_nativePicked<'l>(mut env: JNIEnv<'l>, _: JClass<'l>, uris: JString<'l>) {
    let uris = lines(&text(&mut env, &uris));
    if let Some(tx) = lock(&PICK).take() {
        let _ = tx.send(uris);
    }
}

#[no_mangle]
pub extern "system" fn Java_kz_bralin_kopir_Bridge_nativeShared<'l>(mut env: JNIEnv<'l>, _: JClass<'l>, value: JString<'l>, uris: JString<'l>) {
    let value = text(&mut env, &value);
    let paths = lines(&text(&mut env, &uris));
    lock(&LAUNCH).share = Some(Shared { text: Some(value).filter(|t| !t.trim().is_empty()), paths });
    poke_ui();
}

#[no_mangle]
pub extern "system" fn Java_kz_bralin_kopir_Bridge_nativeOpenPeer<'l>(mut env: JNIEnv<'l>, _: JClass<'l>, peer: JString<'l>) {
    let peer = text(&mut env, &peer);
    lock(&LAUNCH).open_peer = Some(peer).filter(|p| !p.is_empty());
    poke_ui();
}

/// Смахнутое приложение теряет окно, но процесс живёт вместе со службой. Tauri создаёт окно
/// только при запуске, поэтому к новой Activity подключаем его сами.
#[no_mangle]
pub extern "system" fn Java_kz_bralin_kopir_Bridge_nativeActivityCreated(_: JNIEnv, _: JClass) {
    static FIRST: AtomicBool = AtomicBool::new(true);
    if FIRST.swap(false, Ordering::SeqCst) {
        return; // это окно Tauri создаёт сам
    }
    std::thread::spawn(move || {
        let Some(a) = app() else { return };
        // Старое окно могло ещё не успеть закрыться.
        for _ in 0..60 {
            if a.get_webview_window("main").is_none() {
                let Some(conf) = a.config().app.windows.first().cloned() else { return };
                match WebviewWindowBuilder::from_config(&a, &conf).and_then(|b| b.build()) {
                    Ok(_) => return,
                    Err(e) => {
                        // Лучше открыться заново с нуля, чем показать пустой экран.
                        eprintln!("окно не создалось: {e}");
                        tell("restart", &[]);
                        return;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    });
}

/* То, что зовут общие команды */

pub fn read_clipboard() -> Option<String> {
    call("readClipboard", &[]).ok().flatten().filter(|t| !t.is_empty())
}

pub fn write_clipboard(value: &str) {
    *lock(&LAST_CLIP) = Some(blake3::hash(value.as_bytes()));
    tell("writeClipboard", &[value]);
}

pub fn reveal(_: &AppHandle, path: &Path) -> R<()> {
    act("openFile", &[&path.to_string_lossy()])
}

pub fn open_dir(_: &AppHandle, path: &Path) -> R<()> {
    act("openDir", &[&path.to_string_lossy()])
}

pub fn open_link(_: &AppHandle, url: &str) -> R<()> {
    open_url(url)
}

fn open_url(url: &str) -> R<()> {
    act("openUrl", &[url])
}

pub fn autostart(_: &AppHandle) -> R<bool> {
    Ok(call("autostart", &[])?.as_deref() == Some("1"))
}

pub fn set_autostart(_: &AppHandle, on: bool) -> R<()> {
    act("setAutostart", &[if on { "1" } else { "0" }])
}

pub async fn pick(directory: bool) -> R<Vec<PathBuf>> {
    let (tx, rx) = oneshot::channel();
    *lock(&PICK) = Some(tx);
    act("pick", &[if directory { "1" } else { "0" }])?;
    Ok(rx.await.unwrap_or_default())
}

pub fn take_launch() -> Launch {
    let mut l = lock(&LAUNCH);
    // Вопросы остаются в списке, пока на них не ответили: окно могут закрыть и открыть снова.
    Launch { share: l.share.take(), open_peer: l.open_peer.take(), pending: l.pending.clone() }
}

pub fn battery_ok() -> bool {
    !matches!(call("batteryOk", &[]), Ok(Some(s)) if s == "0")
}

pub fn ask_battery() -> R<()> {
    act("askBattery", &[])
}

pub fn quit(_: &AppHandle) {
    tell("quit", &[]);
}

pub fn run() {
    tauri::Builder::default()
        .manage(node().expect("узел запускается раньше окна"))
        .setup(|a| {
            *lock(&APP) = Some(a.handle().clone());
            Ok(())
        })
        .invoke_handler(crate::commands())
        .build(crate::context())
        .expect("не удалось запустить приложение")
        .run(|_, ev| {
            // Окно закрыли, но служба в этом же процессе продолжает держать связь.
            if let RunEvent::ExitRequested { api, code: None, .. } = ev {
                api.prevent_exit();
            }
        });
}
