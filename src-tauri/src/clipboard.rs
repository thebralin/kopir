//! Системный буфер обмена. Опрос только пока синхронизация включена хотя бы для одного устройства.

use kopir_core::Node;
use std::sync::Mutex;
use std::time::Duration;

const POLL: Duration = Duration::from_millis(700);

/// Хеш последнего содержимого: чтобы текст, пришедший с другого устройства, не улетал обратно.
static LAST: Mutex<Option<blake3::Hash>> = Mutex::new(None);

/// Запоминает содержимое и говорит, новое ли оно.
fn remember(text: &str) -> bool {
    let h = blake3::hash(text.as_bytes());
    LAST.lock().unwrap_or_else(|e| e.into_inner()).replace(h) != Some(h)
}

pub fn read() -> Option<String> {
    arboard::Clipboard::new().ok()?.get_text().ok().filter(|t| !t.is_empty())
}

pub fn write(text: &str) {
    remember(text);
    if let Ok(mut c) = arboard::Clipboard::new() {
        let _ = c.set_text(text);
    }
}

/// Менеджеры паролей помечают содержимое особым форматом: такое не трогаем.
#[cfg(windows)]
fn sensitive() -> bool {
    use windows_sys::Win32::System::DataExchange::{IsClipboardFormatAvailable, RegisterClipboardFormatW};
    for name in ["ExcludeClipboardContentFromMonitorProcessing", "Clipboard Viewer Ignore"] {
        let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        // SAFETY: строка заканчивается нулём и живёт на время вызова.
        let hit = unsafe {
            let id = RegisterClipboardFormatW(wide.as_ptr());
            id != 0 && IsClipboardFormatAvailable(id) != 0
        };
        if hit {
            return true;
        }
    }
    false
}

#[cfg(not(windows))]
fn sensitive() -> bool {
    false
}

pub fn watch(node: Node) {
    std::thread::spawn(move || loop {
        std::thread::sleep(POLL);
        if !node.clipboard_enabled() || sensitive() {
            continue;
        }
        let Some(text) = read() else { continue };
        if !remember(&text) {
            continue;
        }
        let n = node.clone();
        tauri::async_runtime::spawn(async move { n.broadcast_clipboard(text) });
    });
}
