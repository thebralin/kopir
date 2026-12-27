//! Ядро Көпір. Ничего не знает про Tauri: на Android его держит фоновая служба, даже без окна.

pub mod control;
pub mod discovery;
pub mod guest;
pub mod identity;
pub mod mcp;
pub mod model;
pub mod net;
pub mod node;
pub mod notes;
pub mod proto;
pub mod resume;
pub mod sanitize;
pub mod source;
pub mod store;
pub mod tls;
pub mod transfer;

pub use model::*;
pub use node::{Node, NodeConfig};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Msg(String),
    #[error("ввод-вывод: {0}")]
    Io(#[from] std::io::Error),
    #[error("устройство не подключено")]
    NotConnected,
}

pub type Result<T> = std::result::Result<T, Error>;

pub(crate) fn err<T>(m: impl Into<String>) -> Result<T> {
    Err(Error::Msg(m.into()))
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
