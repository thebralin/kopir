//! Windows, Linux и macOS: трей, автозапуск, единственный экземпляр, окно.

use crate::{clipboard, Launch, R};
use kopir_core::{Event, Node, NodeConfig, TransferState};
use std::path::{Path, PathBuf};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, WindowEvent};
use tauri_plugin_autostart::ManagerExt as _;
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;

pub use crate::clipboard::{read as read_clipboard, write as write_clipboard};

pub fn reveal(app: &AppHandle, path: &Path) -> R<()> {
    app.opener().reveal_item_in_dir(path).map_err(|x| x.to_string())
}

pub fn open_dir(app: &AppHandle, path: &Path) -> R<()> {
    app.opener().open_path(path.to_string_lossy().to_string(), None::<&str>).map_err(|x| x.to_string())
}

pub fn open_link(app: &AppHandle, url: &str) -> R<()> {
    app.opener().open_url(url, None::<&str>).map_err(|x| x.to_string())
}

pub fn autostart(app: &AppHandle) -> R<bool> {
    app.autolaunch().is_enabled().map_err(|x| x.to_string())
}

pub fn set_autostart(app: &AppHandle, on: bool) -> R<()> {
    let a = app.autolaunch();
    if on { a.enable() } else { a.disable() }.map_err(|x| x.to_string())
}

pub async fn pick(_: bool) -> R<Vec<PathBuf>> {
    Err("на ПК файлы выбирает системное окно".into())
}

pub fn take_launch() -> Launch {
    Launch::default()
}

pub fn battery_ok() -> bool {
    true
}

pub fn ask_battery() -> R<()> {
    Ok(())
}

pub fn quit(app: &AppHandle) {
    app.state::<Node>().shutdown();
    app.exit(0);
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
fn on_event(app: &AppHandle, node: &Node, ev: &Event) {
    match ev {
        Event::ClipboardIn { text, .. } => clipboard::write(text),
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

/// `kopir --mcp`: MCP-сервер для ИИ. Окна и сети нет, просит уже запущенное приложение.
pub fn run_mcp() {
    let data_dir = std::env::var_os("KOPIR_DATA_DIR").map(PathBuf::from).or_else(|| Some(dirs::data_dir()?.join(&crate::context().config().identifier)));
    if let Some(d) = data_dir {
        kopir_core::mcp::run(&d);
    }
}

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
            app.manage(node.clone());
            clipboard::watch(node.clone());

            let (h, n) = (handle.clone(), node.clone());
            tauri::async_runtime::spawn(async move {
                while let Some(ev) = rx.recv().await {
                    on_event(&h, &n, &ev);
                    let _ = h.emit("kopir", &ev);
                }
            });

            let open = MenuItem::with_id(app, "open", "Открыть", true, None::<&str>)?;
            let exit = MenuItem::with_id(app, "quit", "Выйти", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&open, &exit])?;
            let mut tray = TrayIconBuilder::with_id("main")
                .tooltip("Көпір")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, ev| match ev.id().as_ref() {
                    "open" => show(app),
                    "quit" => quit(app),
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
        .invoke_handler(crate::commands())
        .run(crate::context())
        .expect("не удалось запустить приложение");
}
