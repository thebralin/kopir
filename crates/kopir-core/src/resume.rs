//! Журнал недокачанных передач между своими устройствами.
//!
//! Обрыв связи посреди передачи не стирает уже полученное: у получателя остаётся
//! `.kopirpart` и запись о том, куда что ложится, у отправителя — список файлов.
//! Когда устройство снова на связи, отправитель сам предлагает ту же передачу заново,
//! получатель отвечает, что у него уже есть, и идёт только остаток.
//! Через неделю без продолжения всё недокачанное удаляется.

use crate::model::TransferInfo;
use crate::proto::OfferItem;
use crate::sanitize::part_of;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Сколько ждать продолжения, прежде чем выбросить недокачанное.
pub const KEEP: Duration = Duration::from_secs(7 * 24 * 3600);

#[derive(Default, Serialize, Deserialize)]
pub struct ResumeDb {
    /// Исходящие: id передачи (он же id предложения) → что отправляем.
    #[serde(default)]
    pub outbox: BTreeMap<String, OutEntry>,
    /// Входящие: `устройство/id предложения` → куда что ложится.
    #[serde(default)]
    pub inbox: BTreeMap<String, InEntry>,
    /// Отмены, о которых надо сказать другой стороне, когда она появится.
    #[serde(default)]
    pub drops: Vec<DropNotice>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SavedItem {
    pub src: Option<PathBuf>,
    pub offer: OfferItem,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct OutEntry {
    pub info: TransferInfo,
    pub items: Vec<SavedItem>,
    pub batch: bool,
    pub updated: u64,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct InFile {
    /// Итоговое имя. Пока файл не готов, данные лежат рядом в `.kopirpart`.
    pub path: PathBuf,
    pub complete: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct InEntry {
    pub info: TransferInfo,
    pub peer: String,
    pub offer_id: String,
    pub items: Vec<OfferItem>,
    pub targets: Vec<PathBuf>,
    pub batch_dir: Option<PathBuf>,
    pub files: BTreeMap<u32, InFile>,
    pub updated: u64,
    /// Отменено здесь, пока передача стояла: продолжение будет отклонено.
    #[serde(default)]
    pub canceled: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct DropNotice {
    pub peer: String,
    pub id: String,
    pub ts: u64,
}

pub fn in_key(peer: &str, offer_id: &str) -> String {
    format!("{peer}/{offer_id}")
}

impl InEntry {
    /// Удаляет недокачанное. Готовые файлы остаются: они целые и проверены.
    pub fn discard_parts(&self) {
        for f in self.files.values().filter(|f| !f.complete) {
            let _ = std::fs::remove_file(part_of(&f.path));
        }
        if let Some(d) = &self.batch_dir {
            remove_empty_tree(d);
        }
    }
}

/// Удаляет дерево, только если в нём нет ни одного файла.
pub fn remove_empty_tree(root: &Path) {
    let has_files = walkdir::WalkDir::new(root).follow_links(false).into_iter().flatten().any(|e| !e.file_type().is_dir());
    if !has_files {
        let _ = std::fs::remove_dir_all(root);
    }
}
