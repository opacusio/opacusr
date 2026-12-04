//! Wake-on-LAN relay (proto v17): the host-side executor behind
//! [`Message::WolSend`] — the sibling of [`crate::procs`] and
//! [`crate::pty`]. The viewer's «⚡ Wake-on-LAN» panel names a target
//! NIC; this module builds the magic packet (six 0xFF bytes + the MAC
//! repeated 16 times — the AMD format every WoL-capable NIC listens
//! for) and broadcasts it on the host's network.
//!
//! The packet crosses only the host's LAN: routers do not forward
//! layer-2 broadcast, so this wakes a sleeping machine sitting next to
//! an awake host — never «over the internet». Delivery is best-effort
//! by nature: a datagram handed to the OS is not a guarantee the NIC
//! woke the machine (BIOS/UEFI «Wake on LAN» support required, and a
//! routed subnet needs the directed-broadcast address).
//!
//! Desktop hosts only (the module is cfg-gated out on android/ios,
//! where a WoL relay makes no sense and the platform sandbox makes
//! broadcast sockets an entitlement question — those hosts answer
//! `ok = false`).

use std::net::UdpSocket;
use std::time::Duration;

use opacusr_proto::message::parse_mac;

/// Default UDP destination port: 9 («discard») — the industry default;
/// 7 («echo») is the other spelling seen in the wild. The wire carries
/// an explicit port, `0` = this.
const DEFAULT_PORT: u16 = 9;

/// The packet is repeated this many times per target — a dropped
/// broadcast datagram is indistinguishable from a sleeping NIC that
/// just did not wake, so the classic senders repeat.
const REPEATS: usize = 3;

/// Pause between the repeats.
const REPEAT_PAUSE: Duration = Duration::from_millis(100);

/// The global IPv4 broadcast — the router-less default target every
/// interface on the host's link receives.
const GLOBAL_BCAST: &str = "255.255.255.255";

/// The magic packet: six 0xFF synchronization bytes followed by the
/// target MAC repeated 16 times (102 bytes total).
pub fn magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut pkt = [0u8; 102];
    pkt[..6].fill(0xFF);
    for i in 0..16 {
        pkt[6 + i * 6..6 + (i + 1) * 6].copy_from_slice(&mac);
    }
    pkt
}

/// Broadcast the magic packet for `mac` (any [`parse_mac`] spelling).
///
/// Targets: the optional directed-broadcast `bcast` (a dotted IPv4 —
/// for routed LANs where the global broadcast cannot reach the target's
/// subnet) plus the global `255.255.255.255`. Every target gets the
/// packet [`REPEATS`] times. `Ok(())` = at least ONE target accepted a
/// datagram (the broadcast sends are best-effort — a filtered 255.255.
/// 255.255 must not fail an attempt that reached the target via the
/// directed address); `Err` = the MAC is malformed, the bcast address
/// is not an IPv4, or every send failed at the OS level.
pub fn send_wol(mac: &str, port: u16, bcast: Option<&str>) -> Result<(), String> {
    let bytes = parse_mac(mac)?;
    let packet = magic_packet(bytes);
    let port = if port == 0 { DEFAULT_PORT } else { port };

    let mut targets: Vec<&str> = Vec::new();
    if let Some(b) = bcast.map(str::trim).filter(|s| !s.is_empty()) {
        let _ip = b
            .parse::<std::net::Ipv4Addr>()
            .map_err(|_| format!("bad broadcast address \"{b}\" — expected a dotted IPv4"))?;
        targets.push(b);
    }
    targets.push(GLOBAL_BCAST);

    let sock =
        UdpSocket::bind(("0.0.0.0", 0)).map_err(|e| format!("cannot open a UDP socket: {e}"))?;
    sock.set_broadcast(true)
        .map_err(|e| format!("cannot enable SO_BROADCAST: {e}"))?;

    let mut sent_any = false;
    let mut last_err = String::new();
    for _ in 0..REPEATS {
        for &t in &targets {
            match sock.send_to(&packet, (t, port)) {
                Ok(_) => sent_any = true,
                Err(e) => last_err = format!("{t}:{port}: {e}"),
            }
        }
        std::thread::sleep(REPEAT_PAUSE);
    }
    if sent_any {
        Ok(())
    } else {
        Err(format!("every send failed — last: {last_err}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magic_packet_is_six_ff_then_the_mac_sixteen_times() {
        let pkt = magic_packet([0xAA, 0x0B, 0x2C, 0xDD, 0x0E, 0xFF]);
        assert_eq!(pkt.len(), 102);
        assert!(pkt[..6].iter().all(|b| *b == 0xFF));
        for i in 0..16 {
            assert_eq!(
                &pkt[6 + i * 6..6 + (i + 1) * 6],
                &[0xAA, 0x0B, 0x2C, 0xDD, 0x0E, 0xFF]
            );
        }
    }

    #[test]
    fn send_wol_refuses_malformed_input_before_touching_a_socket() {
        // Bad MAC — the error names the spelling, not the socket.
        let err = send_wol("nope", 9, None).unwrap_err();
        assert!(err.contains("bad MAC address"), "{err}");
        // Bad directed-broadcast address — the MAC was fine, the
        // address was not; nothing is sent.
        let err = send_wol("aa:bb:cc:dd:ee:ff", 9, Some("not-an-ip")).unwrap_err();
        assert!(err.contains("bad broadcast address"), "{err}");
    }

    #[test]
    fn send_wol_delivers_the_packet_over_loopback() {
        // The directed target may be ANY dotted IPv4 — loopback
        // included. A receiver bound there proves the full path:
        // parse → packet → socket → send. The global-broadcast send
        // riding along is best-effort and may be filtered by the
        // runner; the loopback one is not.
        let rx = UdpSocket::bind("127.0.0.1:0").expect("bind a loopback receiver");
        rx.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        let port = rx.local_addr().expect("local addr").port();

        send_wol("AA:BB:CC:DD:EE:FF", port, Some("127.0.0.1"))
            .expect("at least one target accepted the packet");

        let mut buf = [0u8; 128];
        let (n, _src) = rx.recv_from(&mut buf).expect("the magic packet arrived");
        assert_eq!(n, 102, "the wire carries exactly the 102-byte packet");
        let expected = magic_packet([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
        assert_eq!(&buf[..102], &expected, "the bytes are the magic packet");
    }
}
