//! Формат провода: кадр = u32 BE длина + JSON. Файлы идут сырыми байтами между кадрами.

use crate::notes::Note;
use crate::{err, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

pub const PROTO_VERSION: u32 = 1;
pub const TAG_TRANSFER: u8 = 1;
pub const TAG_SPEED: u8 = 2;

pub const MAX_HANDSHAKE: usize = 64 * 1024;
pub const MAX_MSG: usize = 32 * 1024 * 1024;
pub const MAX_OFFER: usize = 64 * 1024 * 1024;
pub const MAX_CLIPBOARD: usize = 2 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Intent {
    Trusted,
    Pair,
    Guest,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "t", rename_all_fields = "camelCase")]
pub enum Hs {
    Hello { name: String, os: String, proto: u32, intent: Intent },
    Welcome { name: String, os: String },
    Reject { reason: String },
    PairStart,
    PairMsg { spake: String },
    PairConfirm { mac: String },
    PairFail { left: u32 },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "t", rename_all_fields = "camelCase")]
pub enum Msg {
    Text { text: String, open: bool },
    Clipboard { text: String },
    Notes { notes: Vec<Note> },
    Rename { name: String },
    Unpair,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OfferItem {
    pub path: String,
    pub size: u64,
    pub dir: bool,
    #[serde(default)]
    pub mtime: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Offer {
    pub id: String,
    pub title: String,
    pub items: Vec<OfferItem>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "t", rename_all_fields = "camelCase")]
pub enum Answer {
    Accept,
    Reject { reason: String },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileHead {
    pub index: u32,
    pub error: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferDone {
    pub failed: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeedReply {
    pub bytes: u64,
    pub ms: u64,
}

pub async fn write_frame<T: Serialize>(s: &mut quinn::SendStream, v: &T) -> Result<()> {
    let body = serde_json::to_vec(v).map_err(|e| crate::Error::Msg(e.to_string()))?;
    let mut buf = Vec::with_capacity(4 + body.len());
    buf.extend_from_slice(&(body.len() as u32).to_be_bytes());
    buf.extend_from_slice(&body);
    s.write_all(&buf).await.map_err(|e| crate::Error::Msg(format!("запись: {e}")))
}

pub async fn read_frame<T: DeserializeOwned>(r: &mut quinn::RecvStream, max: usize) -> Result<T> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len).await.map_err(|e| crate::Error::Msg(format!("чтение: {e}")))?;
    let n = u32::from_be_bytes(len) as usize;
    if n > max {
        return err(format!("кадр {n} байт больше лимита {max}"));
    }
    let mut buf = vec![0u8; n];
    r.read_exact(&mut buf).await.map_err(|e| crate::Error::Msg(format!("чтение: {e}")))?;
    serde_json::from_slice(&buf).map_err(|e| crate::Error::Msg(format!("разбор кадра: {e}")))
}
