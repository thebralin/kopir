//! Какие адреса есть у машины. Виртуальные адаптеры опускаем вниз списка:
//! на Windows Hyper-V/VMware иначе лезут вперёд настоящего Wi-Fi, на телефоне — мобильная сеть.

use crate::model::NetAddr;
use std::net::Ipv4Addr;

pub struct Iface {
    pub name: String,
    pub ip: Ipv4Addr,
    pub netmask: Ipv4Addr,
    pub broadcast: Option<Ipv4Addr>,
    pub virt: bool,
}

const VIRTUAL: &[&str] = &[
    "vethernet", "vmware", "virtualbox", "vbox", "hyper-v", "wsl", "docker", "br-", "veth", "virbr",
    "tun", "tap", "wg", "tailscale", "zerotier", "loopback", "bluetooth", "npcap",
    "rmnet", "ccmni", "pdp", "clat",
];

pub fn interfaces() -> Vec<Iface> {
    let mut out = vec![];
    for i in if_addrs::get_if_addrs().unwrap_or_default() {
        if i.is_loopback() {
            continue;
        }
        if let if_addrs::IfAddr::V4(v4) = &i.addr {
            if v4.ip.is_link_local() {
                continue;
            }
            let low = i.name.to_lowercase();
            out.push(Iface {
                virt: VIRTUAL.iter().any(|v| low.contains(v)),
                name: i.name.clone(),
                ip: v4.ip,
                netmask: v4.netmask,
                broadcast: v4.broadcast,
            });
        }
    }
    out.sort_by_key(|i| (i.virt, !i.ip.is_private()));
    out
}

pub fn addrs() -> Vec<NetAddr> {
    interfaces().into_iter().map(|i| NetAddr { ip: i.ip.to_string(), interface: i.name, virt: i.virt }).collect()
}

/// Адрес, который стоит показать в QR-коде.
pub fn primary_ip() -> Option<Ipv4Addr> {
    interfaces().first().map(|i| i.ip)
}

/// Все узлы вокруг нашего адреса в пределах /24 — для ручного поиска там,
/// где роутер режет широковещание.
pub fn scan_targets() -> Vec<Ipv4Addr> {
    let mut out = vec![];
    for i in interfaces().iter().filter(|i| !i.virt) {
        let o = i.ip.octets();
        for host in 1..=254u8 {
            if host != o[3] {
                out.push(Ipv4Addr::new(o[0], o[1], o[2], host));
            }
        }
    }
    out
}
