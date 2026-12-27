//! Поиск устройств: UDP-маяки широковещанием и мультикастом, плюс адресный ответ.
//! Маяк ничего не доказывает: это только подсказка «куда звонить». Личность проверяется
//! в TLS, поэтому поддельный маяк максимум покажет лишнюю строку в списке.

use crate::net;
use crate::node::Inner;
use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, Socket, Type};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;

pub const MULTICAST: Ipv4Addr = Ipv4Addr::new(239, 75, 80, 82);
const MAGIC: &str = "kopir";

#[derive(Debug, Serialize, Deserialize)]
pub struct Beacon {
    pub k: String,
    pub v: u32,
    pub id: String,
    pub name: String,
    pub os: String,
    pub port: u16,
    /// Просьба ответить адресно: так находимся, даже если широковещание ходит в одну сторону.
    pub ask: bool,
}

fn bind(port: u16) -> std::io::Result<UdpSocket> {
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    s.set_broadcast(true)?;
    s.set_nonblocking(true)?;
    let addr: SocketAddr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port).into();
    s.bind(&addr.into())?;
    UdpSocket::from_std(s.into())
}

pub async fn run(inner: Arc<Inner>) {
    let port = inner.cfg.discovery_port;
    let sock = match bind(port) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            tracing::warn!("поиск устройств не запущен: {e}");
            return;
        }
    };

    #[cfg(unix)]
    inner.keep_fd(std::os::fd::AsRawFd::as_raw_fd(&*sock));

    let tx = sock.clone();
    let tx_inner = inner.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(3));
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = tx_inner.probe.notified() => {}
            }
            if tx_inner.cfg.stop.is_cancelled() {
                return;
            }
            if !tx_inner.visible() {
                continue;
            }
            let Some(data) = tx_inner.beacon(true) else { continue };
            let mut targets: Vec<Ipv4Addr> = vec![MULTICAST, Ipv4Addr::BROADCAST];
            for i in net::interfaces() {
                // Каждый раз заново: сеть могла появиться уже после запуска. Повтор система отклонит.
                let _ = tx.join_multicast_v4(MULTICAST, i.ip);
                if let Some(b) = i.broadcast {
                    targets.push(b);
                }
            }
            targets.extend(tx_inner.cfg.extra_targets.iter().copied());
            for t in targets {
                let _ = tx.send_to(&data, SocketAddrV4::new(t, port)).await;
            }
            if tx_inner.take_scan_request() {
                for t in net::scan_targets() {
                    let _ = tx.send_to(&data, SocketAddrV4::new(t, port)).await;
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            }
        }
    });

    let mut buf = [0u8; 2048];
    loop {
        tokio::select! {
            _ = inner.cfg.stop.cancelled() => return,
            r = sock.recv_from(&mut buf) => {
                let Ok((n, from)) = r else { continue };
                let Ok(b) = serde_json::from_slice::<Beacon>(&buf[..n]) else { continue };
                if b.k != MAGIC || b.v != crate::proto::PROTO_VERSION || b.id == inner.identity.id {
                    continue;
                }
                let IpAddr::V4(ip) = from.ip() else { continue };
                if b.port == 0 || b.id.len() != 64 || b.name.chars().count() > 80 {
                    continue;
                }
                inner.on_beacon(&b, SocketAddrV4::new(ip, b.port));
                if b.ask && inner.visible() {
                    if let Some(reply) = inner.beacon(false) {
                        let _ = sock.send_to(&reply, from).await;
                    }
                }
            }
        }
    }
}

pub fn encode(id: &str, name: &str, os: &str, port: u16, ask: bool) -> Option<Vec<u8>> {
    serde_json::to_vec(&Beacon { k: MAGIC.into(), v: crate::proto::PROTO_VERSION, id: id.into(), name: name.into(), os: os.into(), port, ask }).ok()
}
