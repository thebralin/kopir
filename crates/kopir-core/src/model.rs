//! Типы, которые видит интерфейс. Сериализуются в camelCase.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    pub name: String,
    pub download_dir: PathBuf,
    pub visible: bool,
    pub auto_accept: bool,
    pub notifications: bool,
    pub close_to_tray: bool,
    /// Каждая пачка файлов ложится в свою папку с датой и временем.
    /// При прямой передаче решает отправитель, у гостевой страницы это значение по умолчанию.
    pub batch_folders: bool,
    /// Android: держать связь и при выключенном экране. Расходует батарею.
    pub keep_awake: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            name: String::new(),
            download_dir: PathBuf::new(),
            visible: true,
            auto_accept: true,
            notifications: true,
            close_to_tray: true,
            batch_folders: false,
            keep_awake: true,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustedPeer {
    pub id: String,
    pub name: String,
    pub os: String,
    pub paired_at: u64,
    pub last_addr: Option<String>,
    #[serde(default)]
    pub clipboard_sync: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum PeerKind {
    Trusted,
    Guest,
    Nearby,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerView {
    pub id: String,
    pub short_id: String,
    pub name: String,
    pub os: String,
    pub kind: PeerKind,
    pub connected: bool,
    pub reachable: bool,
    pub addr: Option<String>,
    pub rtt_ms: Option<f32>,
    pub clipboard_sync: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetAddr {
    pub ip: String,
    pub interface: String,
    pub virt: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub id: String,
    pub short_id: String,
    pub os: String,
    pub port: u16,
    pub addrs: Vec<NetAddr>,
    pub settings: Settings,
    pub peers: Vec<PeerView>,
    pub transfers: Vec<TransferInfo>,
    pub guest: Option<GuestInfo>,
    pub version: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Direction {
    In,
    Out,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum TransferState {
    Waiting,
    Active,
    Done,
    Partial,
    Failed,
    Rejected,
    Canceled,
    /// Связь прервалась, передача продолжится сама, когда устройство снова будет на связи.
    Paused,
}

impl TransferState {
    pub fn finished(self) -> bool {
        !matches!(self, Self::Waiting | Self::Active)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferInfo {
    pub id: String,
    pub peer: String,
    pub dir: Direction,
    pub title: String,
    pub files: u32,
    pub total: u64,
    pub done: u64,
    pub speed: f64,
    pub state: TransferState,
    pub current: Option<String>,
    pub saved_to: Option<PathBuf>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum TimelineBody {
    Text { text: String },
    Files { transfer: TransferInfo },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelineItem {
    pub id: String,
    pub peer: String,
    pub dir: Direction,
    pub ts: u64,
    #[serde(flatten)]
    pub body: TimelineBody,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GuestFile {
    pub id: String,
    pub name: String,
    pub size: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GuestText {
    pub from_guest: bool,
    pub text: String,
    pub ts: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GuestInfo {
    pub url: String,
    pub qr_svg: String,
    pub expires_at: u64,
    pub claimed_by: Option<String>,
    pub files: Vec<GuestFile>,
    pub texts: Vec<GuestText>,
    pub received: Vec<GuestReceived>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GuestReceived {
    pub name: String,
    pub size: u64,
    pub done: u64,
    pub finished: bool,
    pub path: PathBuf,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeedResult {
    pub up_mbps: f64,
    pub down_mbps: f64,
    pub rtt_ms: f32,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase", tag = "type", rename_all_fields = "camelCase")]
pub enum Event {
    /// Изменился список устройств или настройки: интерфейс перечитывает снимок.
    Changed,
    Timeline { item: TimelineItem },
    Transfer { transfer: TransferInfo },
    /// Нас просят сопрячься: показать этот код владельцу устройства.
    PairShowCode { req: String, code: String, name: String, os: String, addr: String },
    /// Мы запросили сопряжение: нужен код с экрана того устройства.
    PairEnterCode { req: String, name: String, attempts_left: u32, wrong: bool },
    PairDone { req: String, ok: bool, peer: Option<String>, name: Option<String>, reason: Option<String> },
    /// Кто-то просится на одну сессию.
    GuestRequest { req: String, name: String, os: String, addr: String, sas: String },
    /// Мы ждём, пока хозяин примет нас как гостя.
    GuestWaiting { req: String, name: String, sas: String },
    GuestDone { req: String, ok: bool, peer: Option<String>, reason: Option<String> },
    /// Нужно решение: принять ли файлы.
    Offer { transfer: TransferInfo, from_name: String },
    TextIn { peer: String, name: String, text: String },
    OpenUrl { peer: String, name: String, url: String },
    ClipboardIn { peer: String, text: String },
    NotesChanged,
    Unpaired { peer: String, name: String },
    GuestWeb { info: Option<GuestInfo> },
}
