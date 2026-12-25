mod clipboard;

use kopir_core::notes::Note;
use kopir_core::{Event, GuestInfo, Node, NodeConfig, Settings, Snapshot, SpeedResult, TimelineItem, TransferState};
use std::path::PathBuf;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};
use tauri_plugin_autostart::ManagerExt as _;
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;

type R<T> = Result<T, String>;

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
    let text = clipboard::read().ok_or("В буфере обмена нет текста")?;
    e(n.send_text(&peer, text, false).await)
}
#[tauri::command]
async fn copy_text(last: State<'_, clipboard::Last>, text: String) -> R<()> {
    clipboard::write(&last, &text);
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
    app.opener().reveal_item_in_dir(path).map_err(|x| x.to_string())
}
#[tauri::command]
async fn open_downloads(app: AppHandle, n: State<'_, Node>) -> R<()> {
    let dir = n.snapshot().settings.download_dir;
    std::fs::create_dir_all(&dir).map_err(|x| x.to_string())?;
    app.opener().open_path(dir.to_string_lossy().to_string(), None::<&str>).map_err(|x| x.to_string())
}
#[tauri::command]
async fn open_url(app: AppHandle, url: String) -> R<()> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("Открываются только ссылки http и https".into());
    }
    app.opener().open_url(url, None::<&str>).map_err(|x| x.to_string())
}
#[tauri::command]
async fn get_autostart(app: AppHandle) -> R<bool> {
    app.autolaunch().is_enabled().map_err(|x| x.to_string())
}
#[tauri::command]
async fn set_autostart(app: AppHandle, on: bool) -> R<()> {
    let a = app.autolaunch();
    if on { a.enable() } else { a.disable() }.map_err(|x| x.to_string())
}

fn show(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

fn notify(app: &AppHandle, node: &Node, title: &str, body: &str) {
    let focused = app.get_webview_window("main").and_then(|w| w.is_focused().ok()).unwrap_or(false);
    if focused || !node.snapshot().settings.notifications {
        return;
    }
    let _ = app.notification().builder().title(title).body(body).show();
}

/// Фоновая реакция на события: то, что должно работать и при скрытом окне.
fn on_event(app: &AppHandle, node: &Node, last: &clipboard::Last, ev: &Event) {
    match ev {
        Event::ClipboardIn { text, .. } => clipboard::write(last, text),
        Event::OpenUrl { name, url, .. } => {
            let _ = app.opener().open_url(url.clone(), None::<&str>);
            notify(app, node, &format!("{name} открыл ссылку"), url);
        }
        Event::TextIn { name, text, .. } => {
            let short: String = text.chars().take(120).collect();
            notify(app, node, name, &short);
        }
        Event::Transfer { transfer } if transfer.dir == kopir_core::Direction::In && transfer.state == TransferState::Done => {
            notify(app, node, "Файлы получены", &transfer.title);
        }
        Event::PairShowCode { .. } | Event::GuestRequest { .. } | Event::Offer { .. } => show(app),
        _ => {}
    }
}

/// Окна консоли у релизной сборки нет: без этого приложение молча исчезло бы.
fn fatal(msg: &str) {
    eprintln!("{msg}");
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
        let text: Vec<u16> = msg.encode_utf16().chain(Some(0)).collect();
        let title: Vec<u16> = "Көпір".encode_utf16().chain(Some(0)).collect();
        // SAFETY: обе строки заканчиваются нулём и живут на время вызова.
        unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR) };
    }
}

fn env_port(name: &str, default: u16) -> u16 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn context() -> tauri::Context {
    tauri::generate_context!()
}

/// `kopir --mcp`: MCP-сервер для ИИ. Окна и сети нет, просит уже запущенное приложение.
pub fn run_mcp() {
    let data_dir = std::env::var_os("KOPIR_DATA_DIR").map(PathBuf::from).or_else(|| Some(dirs::data_dir()?.join(&context().config().identifier)));
    if let Some(d) = data_dir {
        kopir_core::mcp::run(&d);
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    std::panic::set_hook(Box::new(|info| fatal(&format!("Приложение остановилось из-за ошибки:\n{info}"))));
    let isolated = std::env::var_os("KOPIR_DATA_DIR").is_some();
    let mut builder = tauri::Builder::default();
    if !isolated {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _, _| show(app)));
    }
    builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, Some(vec!["--minimized"])))
        .setup(|app| {
            let handle = app.handle().clone();
            let data_dir = match std::env::var_os("KOPIR_DATA_DIR") {
                Some(d) => PathBuf::from(d),
                None => app.path().app_data_dir()?,
            };
            let downloads = app.path().download_dir().unwrap_or_else(|_| data_dir.join("downloads")).join("Kopir");
            let mut cfg = NodeConfig::new(data_dir, downloads);
            cfg.quic_port = env_port("KOPIR_QUIC_PORT", cfg.quic_port);
            cfg.discovery_port = env_port("KOPIR_DISCOVERY_PORT", cfg.discovery_port);
            cfg.guest_port = env_port("KOPIR_GUEST_PORT", cfg.guest_port);
            if let Ok(t) = std::env::var("KOPIR_EXTRA_TARGETS") {
                cfg.extra_targets = t.split(',').filter_map(|x| x.trim().parse().ok()).collect();
            }

            let (node, mut rx) = match tauri::async_runtime::block_on(Node::start(cfg)) {
                Ok(v) => v,
                Err(err) => {
                    fatal(&format!("Не удалось запустить сеть приложения:\n{err}"));
                    std::process::exit(1);
                }
            };
            // Без этого канала не работает только отправка через ИИ, поэтому запуск не прерываем.
            if let Err(err) = tauri::async_runtime::block_on(kopir_core::control::start(node.clone())) {
                tracing::warn!("канал управления недоступен: {err}");
            }
            let last = clipboard::Last::default();
            app.manage(node.clone());
            app.manage(last.clone());
            clipboard::watch(node.clone(), last.clone());

            let (h, n) = (handle.clone(), node.clone());
            tauri::async_runtime::spawn(async move {
                while let Some(ev) = rx.recv().await {
                    on_event(&h, &n, &last, &ev);
                    let _ = h.emit("kopir", &ev);
                }
            });

            let open = MenuItem::with_id(app, "open", "Открыть", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Выйти", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&open, &quit])?;
            let mut tray = TrayIconBuilder::with_id("main")
                .tooltip("Көпір")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, ev| match ev.id().as_ref() {
                    "open" => show(app),
                    "quit" => {
                        app.state::<Node>().shutdown();
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, ev| {
                    if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = ev {
                        show(tray.app_handle());
                    }
                });
            if let Some(icon) = app.default_window_icon() {
                tray = tray.icon(icon.clone());
            }
            if let Err(err) = tray.build(app) {
                tracing::warn!("трей недоступен: {err}");
            }

            if !std::env::args().any(|a| a == "--minimized") {
                show(&handle);
            }
            Ok(())
        })
        .on_window_event(|window, ev| {
            if let WindowEvent::CloseRequested { api, .. } = ev {
                let app = window.app_handle();
                if app.state::<Node>().snapshot().settings.close_to_tray {
                    api.prevent_close();
                    let _ = window.hide();
                } else {
                    app.state::<Node>().shutdown();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_snapshot, get_timeline, clear_timeline, refresh, pair, guest_connect, submit_code, cancel_pair,
            resolve_guest, resolve_offer, cancel_transfer, send_files, send_text, send_clipboard, copy_text,
            set_clipboard_sync, disconnect, forget, speedtest, update_settings, notes_list, note_save, note_delete,
            guest_web_start, guest_web_add, guest_web_text, guest_web_stop, reveal, open_downloads, open_url, get_autostart, set_autostart
        ])
        .run(context())
        .expect("не удалось запустить приложение");
}
