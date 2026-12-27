//! Откуда берутся файлы на отправку. На ПК это обычные пути, на Android система отдаёт
//! `content://…`, и открыть такое может только она сама: приложение подставляет свой источник.

use crate::transfer::LocalItem;
use crate::Result;
use std::path::Path;

pub trait FileSource: Send + Sync {
    /// Список того, что стоит за адресом. `None` — это не наш адрес, а обычный путь.
    fn expand(&self, path: &Path) -> Option<Result<Vec<LocalItem>>>;
    /// Открыть на чтение, с возможностью перемотки. `None` — обычный путь.
    fn open(&self, path: &Path) -> Option<std::io::Result<std::fs::File>>;
}

pub(crate) fn open(src: Option<&dyn FileSource>, path: &Path) -> std::io::Result<std::fs::File> {
    src.and_then(|s| s.open(path)).unwrap_or_else(|| std::fs::File::open(path))
}
