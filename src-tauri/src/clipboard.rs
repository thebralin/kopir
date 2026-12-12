//! Системный буфер обмена. Опрос только пока синхронизация включена хотя бы для одного устройства.

use kopir_core::Node;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const POLL: Duration = Duration::from_millis(700);

/// Хеш последнего содержимого: чтобы текст, пришедший с другого устройства, не улетал обратно.
#[derive(Clone, Default)]
pub struct Last(Arc<Mutex<Option<blake3::Hash>>>);

impl Last {
    fn is_same(&self, h: &blake3::Hash) -> bool {
        self.0.lock().map(|g| g.as_ref() == Some(h)).unwrap_or(false)
    }
    fn set(&self, h: blake3::Hash) {
        if let Ok(mut g) = self.0.lock() {
            *g = Some(h);
        }
    }
}

pub fn read() -> Option<String> {
    arboard::Clipboard::new().ok()?.get_text().ok().filter(|t| !t.is_empty())
}

pub fn write(last: &Last, text: &str) {
    last.set(blake3::hash(text.as_bytes()));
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

pub fn watch(node: Node, last: Last) {
    std::thread::spawn(move || loop {
        std::thread::sleep(POLL);
        if !node.clipboard_enabled() || sensitive() {
            continue;
        }
        let Some(text) = read() else { continue };
        let h = blake3::hash(text.as_bytes());
        if last.is_same(&h) {
            continue;
        }
        last.set(h);
        let n = node.clone();
        tauri::async_runtime::spawn(async move { n.broadcast_clipboard(text) });
    });
}
