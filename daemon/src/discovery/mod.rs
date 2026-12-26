//! UDP discovery broadcast (port 3999) — Wi-DG beacon compatibility.
//!
//! Emits a 72-byte beacon every second on every non-loopback IPv4
//! interface, rewriting the IP bytes per-interface just like the real Wi-DG
//! firmware does. When no MiniDSP is attached, the daemon still broadcasts
//! an appliance-mode beacon so Device Console can find the bridge and open a
//! TCP session later once a DSP is plugged in.

use crate::state::DaemonState;
use minidsp_protocol::device::probe;
use minidsp_protocol::discovery::{self, DiscoveryPacket};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use tokio::net::UdpSocket;
use tokio::time::{Duration, interval};

pub use minidsp_protocol::discovery::DiscoveryPacket as ProtocolDiscoveryPacket;

const BROADCAST_INTERVAL: Duration = Duration::from_secs(1);
const MULTICAST: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 250);

/// Run the UDP discovery broadcaster.
///
/// Polls [`DaemonState`] on every tick so hot-plugging a USB device flips the
/// beacon from appliance mode to full-device mode (and vice versa) without
/// requiring a daemon restart. `override_ip` forces all per-interface sends
/// to advertise that IP regardless of the interface's own address — useful
/// when the daemon sits behind a NAT and needs to report its public IP.
pub async fn broadcast_loop(
    state: Arc<DaemonState>,
    override_ip: Option<Ipv4Addr>,
) -> std::io::Result<()> {
    broadcast_loop_with_name(state, override_ip, None).await
}

pub async fn broadcast_loop_with_name(
    state: Arc<DaemonState>,
    override_ip: Option<Ipv4Addr>,
    name: Option<String>,
) -> std::io::Result<()> {
    broadcast_loop_for_device(state, override_ip, name, None, None, None).await
}

pub async fn broadcast_loop_for_device(
    state: Arc<DaemonState>,
    override_ip: Option<Ipv4Addr>,
    name: Option<String>,
    bind_address: Option<&str>,
    index: Option<usize>,
    serial: Option<u32>,
) -> std::io::Result<()> {
    let socket = UdpSocket::bind(bind_address.unwrap_or("0.0.0.0:0")).await?;
    socket.set_broadcast(true)?;

    let primary_mac = resolve_primary_mac();
    tracing::info!(
        "UDP discovery broadcaster started (mac: {}, interval: 1s)",
        format_mac(&primary_mac)
    );

    let mut tick = interval(BROADCAST_INTERVAL);
    loop {
        tick.tick().await;

        let beacon =
            build_beacon_for_device(&state, primary_mac, name.as_deref(), index, serial).await;

        let interfaces: Vec<Interface> = if_addrs::get_if_addrs()
            .unwrap_or_default()
            .into_iter()
            .filter(|iface| !iface.is_loopback())
            .filter_map(|iface| match iface.addr {
                if_addrs::IfAddr::V4(v4) => Some((v4.ip, v4.broadcast)),
                _ => None,
            })
            .collect();

        for send in beacon_sends(&interfaces, primary_address(), override_ip) {
            let mut packet = beacon.clone();
            if let Some(ip) = send.advertised {
                DiscoveryPacket::patch_ip(&mut packet, ip.octets());
            }
            if let Some(ip) = override_ip {
                patch_configured_mac(&mut packet, ip);
            }
            if let Some(via) = send.via {
                let _ = socket2::SockRef::from(&socket).set_multicast_if_v4(&via);
            }
            let target = SocketAddrV4::new(send.target, discovery::DISCOVERY_PORT);
            if let Err(e) = socket.send_to(&packet, target).await {
                tracing::debug!("UDP discovery: send to {target} failed: {e}");
            }
        }
    }
}

type Interface = (Ipv4Addr, Option<Ipv4Addr>);

#[derive(Debug, PartialEq)]
struct BeaconSend {
    via: Option<Ipv4Addr>,
    advertised: Option<Ipv4Addr>,
    target: Ipv4Addr,
}

fn beacon_sends(
    interfaces: &[Interface],
    primary: Option<Ipv4Addr>,
    override_ip: Option<Ipv4Addr>,
) -> Vec<BeaconSend> {
    let primary = primary.or_else(|| interfaces.first().map(|&(ip, _)| ip));
    let mut sends = vec![BeaconSend {
        via: None,
        advertised: override_ip.or(primary),
        target: Ipv4Addr::BROADCAST,
    }];
    for &(ip, broadcast) in interfaces {
        for target in std::iter::once(MULTICAST).chain(broadcast) {
            sends.push(BeaconSend {
                via: Some(ip),
                advertised: Some(override_ip.unwrap_or(ip)),
                target,
            });
        }
    }
    sends
}

fn primary_address() -> Option<Ipv4Addr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect(("192.0.2.1", 9)).ok()?;
    match socket.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(ip) if !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

pub fn is_local_address(ip: std::net::IpAddr) -> bool {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .iter()
        .any(|iface| iface.ip() == ip)
}

#[cfg(test)]
async fn build_beacon(state: &DaemonState, mac: [u8; 6], name: Option<&str>) -> Vec<u8> {
    build_beacon_for_device(state, mac, name, None, None).await
}

async fn build_beacon_for_device(
    state: &DaemonState,
    mac: [u8; 6],
    name: Option<&str>,
    index: Option<usize>,
    serial: Option<u32>,
) -> Vec<u8> {
    let mut beacon = if let Some(client) = state.bridge_device(index, serial).await {
        let hw = client.hw_id();
        // bytes 0x13/0x14 are "hw_id sub-bytes" in the Wi-DG beacon. The
        // existing minidsp-open HwId struct carries them as fw_major/fw_minor
        // because that's how the legacy minidsp-rs probe interpreted the
        // response to opcode 0x14 — the underlying bytes are identical, so
        // we just re-label them on the way out.
        let product = probe::product_name(hw.hw_id, client.dsp_version());
        let pkt = DiscoveryPacket::from_device(
            mac,
            [0, 0, 0, 0],
            hw.hw_id,
            hw.fw_major,
            hw.fw_minor,
            client.dsp_version(),
            discovery::serial_to_u16(client.serial()),
            product.to_string(),
        );
        pkt.encode()
    } else {
        DiscoveryPacket::encode_appliance(mac, [0, 0, 0, 0])
    };
    if let Some(name) = name {
        let bytes = name.as_bytes();
        let len = bytes.len().min(discovery::MAX_NAME_LEN);
        beacon[35] = len as u8;
        beacon[36..].fill(0xff);
        beacon[36..36 + len].copy_from_slice(&bytes[..len]);
    }
    beacon
}

fn patch_configured_mac(packet: &mut [u8], ip: Ipv4Addr) {
    let ip = ip.octets();
    packet[6..12].copy_from_slice(&[0xff, 0xff, ip[0], ip[1], ip[2], ip[3]]);
}

fn resolve_primary_mac() -> [u8; 6] {
    match mac_address::get_mac_address() {
        Ok(Some(addr)) => addr.bytes(),
        _ => [0x00, 0x1B, 0x59, 0x00, 0x00, 0x00],
    }
}

fn format_mac(mac: &[u8; 6]) -> String {
    format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // minidsp-rs 8e987f9, daemon/src/tcp/mod.rs:98-127.
    #[test]
    fn configured_ip_has_unique_upstream_synthetic_mac() {
        let mut packet = DiscoveryPacket::encode_appliance([1; 6], [0; 4]);
        patch_configured_mac(&mut packet, Ipv4Addr::new(192, 0, 2, 5));
        assert_eq!(&packet[6..12], &[0xff, 0xff, 192, 0, 2, 5]);
    }

    #[tokio::test]
    async fn discovery_preserves_configured_name_and_wire_identity() {
        let mac = [1, 2, 3, 4, 5, 6];
        let state = DaemonState::with_cache_path(std::env::temp_dir().join("minidsp-beacon/cache"));
        let beacon = build_beacon(&state, mac, Some("Living room")).await;
        let packet = DiscoveryPacket::decode(&beacon).unwrap();
        assert_eq!(packet.hostname, "Living room");
        assert_eq!(packet.mac, mac);
        assert_eq!(beacon.len(), discovery::PACKET_SIZE);
        assert_eq!(&beacon[..4], &discovery::MAGIC);
    }

    #[test]
    fn the_global_broadcast_is_sent_once_with_the_primary_address() {
        let lan = Ipv4Addr::new(192, 0, 2, 10);
        let docker = Ipv4Addr::new(172, 17, 0, 1);
        let interfaces = [
            (docker, Some(Ipv4Addr::new(172, 17, 255, 255))),
            (lan, Some(Ipv4Addr::new(192, 0, 2, 255))),
        ];
        let global: Vec<_> = beacon_sends(&interfaces, Some(lan), None)
            .into_iter()
            .filter(|send| send.target == Ipv4Addr::BROADCAST)
            .map(|send| send.advertised)
            .collect();
        assert_eq!(global, [Some(lan)]);
    }
}
