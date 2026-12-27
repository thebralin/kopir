#[cfg(target_os = "android")]
mod android;
#[cfg(not(target_os = "android"))]
mod clipboard;
#[cfg(not(target_os = "android"))]
mod desktop;

#[cfg(target_os = "android")]
use android as plat;
#[cfg(not(target_os = "android"))]
use desktop as plat;
#[cfg(not(target_os = "android"))]
pub use desktop::run_mcp;

use kopir_core::notes::Note;
use kopir_core::{Event, GuestInfo, Node, Settings, Snapshot, SpeedResult, TimelineItem};
use serde::Serialize;
use std::path::PathBuf;
use tauri::{AppHandle, State};

pub(crate) type R<T> = Result<T, String>;

/// То, что пришло через «Поделиться».
#[derive(Clone, Serialize)]
pub(crate) struct Shared {
    text: Option<String>,
    paths: Vec<PathBuf>,
}

/// С чем открыли окно. На ПК всегда пусто.
#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Launch {
    share: Option<Shared>,
    open_peer: Option<String>,
    pending: Vec<Event>,
}

fn e<T>(r: kopir_core::Result<T>) -> R<T> {
    r.map_err(|x| x.to_string())
}

#[tauri::command]
async fn get_snapshot(n: State<'_, Node>) -> R<Snapshot> {
    Ok(n.snapshot())
}
#[tauri::command]
async fn get_timeline(n: State<'_, Node>, peer: String) -> R<Vec<TimelineItem>> {
    Ok(n.timeline(&peer))
}
#[tauri::command]
async fn clear_timeline(n: State<'_, Node>, peer: String) -> R<()> {
    n.clear_timeline(&peer);
    Ok(())
}
#[tauri::command]
async fn refresh(n: State<'_, Node>, scan: bool) -> R<()> {
    n.refresh(scan);
    Ok(())
}
#[tauri::command]
async fn pair(n: State<'_, Node>, target: String) -> R<String> {
    e(n.pair(&target))
}
#[tauri::command]
async fn guest_connect(n: State<'_, Node>, target: String) -> R<String> {
    e(n.guest_connect(&target))
}
#[tauri::command]
async fn submit_code(n: State<'_, Node>, req: String, code: Option<String>) -> R<()> {
    n.submit_code(&req, code);
    Ok(())
}
#[tauri::command]
async fn cancel_pair(n: State<'_, Node>, req: String) -> R<()> {
    n.cancel_pair(&req);
    Ok(())
}
#[tauri::command]
async fn resolve_guest(n: State<'_, Node>, req: String, accept: bool) -> R<()> {
    n.resolve_guest(&req, accept);
    Ok(())
}
#[tauri::command]
async fn resolve_offer(n: State<'_, Node>, transfer: String, accept: bool) -> R<()> {
    n.resolve_offer(&transfer, accept);
    Ok(())
}
#[tauri::command]
async fn cancel_transfer(n: State<'_, Node>, id: String) -> R<()> {
    n.cancel_transfer(&id);
    Ok(())
}
#[tauri::command]
async fn send_files(n: State<'_, Node>, peer: String, paths: Vec<PathBuf>, batch: Option<bool>) -> R<String> {
    let batch = batch.unwrap_or_else(|| n.snapshot().settings.batch_folders);
    e(n.send_files_with(&peer, paths, batch).await)
}
#[tauri::command]
async fn send_text(n: State<'_, Node>, peer: String, text: String, open: bool) -> R<()> {
    e(n.send_text(&peer, text, open).await)
}
#[tauri::command]
async fn send_clipboard(n: State<'_, Node>, peer: String) -> R<()> {
    let text = plat::read_clipboard().ok_or("В буфере обмена нет текста")?;
    e(n.send_text(&peer, text, false).await)
}
#[tauri::command]
async fn copy_text(text: String) -> R<()> {
    plat::write_clipboard(&text);
    Ok(())
}
#[tauri::command]
async fn set_clipboard_sync(n: State<'_, Node>, peer: String, on: bool) -> R<()> {
    n.set_clipboard_sync(&peer, on);
    Ok(())
}
#[tauri::command]
async fn disconnect(n: State<'_, Node>, peer: String) -> R<()> {
    n.disconnect(&peer);
    Ok(())
}
#[tauri::command]
async fn forget(n: State<'_, Node>, peer: String) -> R<()> {
    n.forget(&peer).await;
    Ok(())
}
#[tauri::command]
async fn speedtest(n: State<'_, Node>, peer: String) -> R<SpeedResult> {
    e(n.speedtest(&peer, 3).await)
}
#[tauri::command]
async fn update_settings(n: State<'_, Node>, settings: Settings) -> R<()> {
    e(n.update_settings(settings))
}
#[tauri::command]
async fn notes_list(n: State<'_, Node>) -> R<Vec<Note>> {
    Ok(n.notes())
}
#[tauri::command]
async fn note_save(n: State<'_, Node>, id: Option<String>, title: String, body: String) -> R<Note> {
    e(n.note_save(id, &title, &body))
}
#[tauri::command]
async fn note_delete(n: State<'_, Node>, id: String) -> R<()> {
    e(n.note_delete(&id))
}
#[tauri::command]
async fn guest_web_start(n: State<'_, Node>, paths: Vec<PathBuf>, ip: Option<String>) -> R<GuestInfo> {
    e(n.guest_web_start(paths, ip).await)
}
#[tauri::command]
async fn guest_web_add(n: State<'_, Node>, paths: Vec<PathBuf>) -> R<()> {
    e(n.guest_web_add(paths))
}
#[tauri::command]
async fn guest_web_text(n: State<'_, Node>, text: String) -> R<()> {
    n.guest_web_text(text);
    Ok(())
}
#[tauri::command]
async fn guest_web_stop(n: State<'_, Node>) -> R<()> {
    n.guest_web_stop();
    Ok(())
}
#[tauri::command]
async fn reveal(app: AppHandle, path: PathBuf) -> R<()> {
    plat::reveal(&app, &path)
}
#[tauri::command]
async fn open_downloads(app: AppHandle, n: State<'_, Node>) -> R<()> {
    let dir = n.snapshot().settings.download_dir;
    std::fs::create_dir_all(&dir).map_err(|x| x.to_string())?;
    plat::open_dir(&app, &dir)
}
#[tauri::command]
async fn open_url(app: AppHandle, url: String) -> R<()> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("Открываются только ссылки http и https".into());
    }
    plat::open_link(&app, &url)
}
#[tauri::command]
async fn get_autostart(app: AppHandle) -> R<bool> {
    plat::autostart(&app)
}
#[tauri::command]
async fn set_autostart(app: AppHandle, on: bool) -> R<()> {
    plat::set_autostart(&app, on)
}
/// Где лежит программа: этот путь нужен ИИ-клиенту, чтобы запускать `kopir --mcp`.
#[tauri::command]
async fn app_path() -> R<PathBuf> {
    std::env::current_exe().map_err(|x| x.to_string())
}

/* Для телефона: на ПК окно эти команды не зовёт */
#[tauri::command]
async fn pick_files(directory: bool) -> R<Vec<PathBuf>> {
    plat::pick(directory).await
}
#[tauri::command]
async fn take_launch() -> R<Launch> {
    Ok(plat::take_launch())
}
#[tauri::command]
async fn battery_ok() -> R<bool> {
    Ok(plat::battery_ok())
}
#[tauri::command]
async fn ask_battery() -> R<()> {
    plat::ask_battery()
}
#[tauri::command]
async fn quit_app(app: AppHandle) -> R<()> {
    plat::quit(&app);
    Ok(())
}

pub(crate) fn commands() -> impl Fn(tauri::ipc::Invoke<tauri::Wry>) -> bool + Send + Sync + 'static {
    tauri::generate_handler![
        get_snapshot, get_timeline, clear_timeline, refresh, pair, guest_connect, submit_code, cancel_pair,
        resolve_guest, resolve_offer, cancel_transfer, send_files, send_text, send_clipboard, copy_text,
        set_clipboard_sync, disconnect, forget, speedtest, update_settings, notes_list, note_save, note_delete,
        guest_web_start, guest_web_add, guest_web_text, guest_web_stop, reveal, open_downloads, open_url, get_autostart, set_autostart, app_path,
        pick_files, take_launch, battery_ok, ask_battery, quit_app
    ]
}

pub(crate) fn context() -> tauri::Context {
    tauri::generate_context!()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    plat::run();
}
