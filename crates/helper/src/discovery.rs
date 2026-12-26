//! Finding machines on the local network over UDP.
//!
//! A background part never announces itself: it only answers probes, and only with its name,
//! the port it listens on and a tag. The tag is `hex(sha256(network id ++ nonce))[..16]` for
//! the probe's nonce, so machines of one network show one tag per probe, a new probe shows new
//! tags, and nobody learns the network id (or a key, token, machine id or member count).
//!
//! Probe: `{"vilicus":1,"probe":"<32 hex>"}`. Answer: `{"vilicus":1,"name":"…","port":7777,
//! "tag":"<16 hex>"}`, exactly these keys.

use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
    sync::Arc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use vilicus_protocol::{DEFAULT_PORT, NearbyMachine};

use crate::{hub::Hub, log, network::DiscoveryConfig};

/// The `vilicus` marker of every discovery datagram.
const VERSION: u64 = 1;
/// Probes and answers are small; anything bigger is not ours.
const MAX_DATAGRAM: usize = 512;
/// How often the responder looks whether its hub still exists.
const POLL: Duration = Duration::from_millis(500);
/// Answers kept per probe.
const MAX_ANSWERS: usize = 256;
/// Longest machine name taken from an answer, in characters.
const MAX_NAME: usize = 64;
/// At most one log line per this long about bad datagrams.
const LOG_EVERY: Duration = Duration::from_secs(60);

/// A discovery probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Probe {
    pub nonce: [u8; 16],
}

impl Probe {
    /// A probe with a fresh random nonce.
    pub fn random() -> io::Result<Probe> {
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce)
            .map_err(|e| io::Error::other(format!("no random bytes: {e}")))?;
        Ok(Probe { nonce })
    }

    /// The datagram: `{"vilicus":1,"probe":"<hex nonce>"}`.
    pub fn encode(&self) -> String {
        format!(r#"{{"vilicus":{VERSION},"probe":"{}"}}"#, hex(&self.nonce))
    }

    /// The probe in `data`, if it is exactly a well-formed one.
    pub fn parse(data: &[u8]) -> Option<Probe> {
        let object = object_of(data, &["vilicus", "probe"])?;
        let nonce = unhex::<16>(object["probe"].as_str()?)?;
        Some(Probe { nonce })
    }
}

/// The tag a machine of network `network_id` answers `nonce` with.
pub fn tag(network_id: Uuid, nonce: &[u8; 16]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(network_id.as_bytes());
    hasher.update(nonce);
    let mut tag = hex(&hasher.finalize());
    tag.truncate(16);
    tag
}

/// The answer to `probe`; `None` when this hub has no network or sent the probe itself. The
/// name is this machine's own member record's (a rename shows), at most `MAX_NAME` characters.
fn answer_to(hub: &Hub, probe: &Probe) -> Option<String> {
    let (network_id, name) = hub.with_network(|s| {
        let name: String = s.own().name.chars().take(MAX_NAME).collect();
        (s.network_id, name)
    })?;
    let port = hub.listen_port()?;
    if hub.sent_probe(&probe.nonce) {
        return None;
    }
    Some(
        json!({
            "vilicus": VERSION,
            "name": name,
            "port": port,
            "tag": tag(network_id, &probe.nonce),
        })
        .to_string(),
    )
}

/// Answers probes on UDP `cfg.port` (the listen port) at the listen IP `listen_ip` (see
/// `responder_addr`) until `hub` is gone. It never sends anything unprompted.
pub fn spawn_responder(
    hub: Arc<Hub>,
    cfg: &DiscoveryConfig,
    listen_ip: IpAddr,
) -> io::Result<JoinHandle<()>> {
    spawn_responder_on(hub, responder_addr(listen_ip, cfg.port)).map(|(_, handle)| handle)
}

/// Where the responder binds for a background part listening on `listen_ip`: that IP when it
/// is a specific one (a VPN address), so answers come from where TCP is listening and Nearby
/// never shows another interface's address; `0.0.0.0` when it listens on every interface
/// (probes are IPv4 broadcasts).
fn responder_addr(listen_ip: IpAddr, port: u16) -> SocketAddr {
    if listen_ip.is_unspecified() {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port)
    } else {
        SocketAddr::new(listen_ip, port)
    }
}

/// Like [`spawn_responder`], on `bind` (tests use a scratch loopback port, `:0` for any);
/// returns the address it is bound to.
pub fn spawn_responder_on(
    hub: Arc<Hub>,
    bind: SocketAddr,
) -> io::Result<(SocketAddr, JoinHandle<()>)> {
    let socket = UdpSocket::bind(bind)?;
    socket.set_read_timeout(Some(POLL))?;
    let local = socket.local_addr()?;
    let hub = Arc::downgrade(&hub);
    let handle = thread::Builder::new()
        .name("discovery".into())
        .spawn(move || {
            let mut buf = [0u8; MAX_DATAGRAM + 1];
            let mut last_log: Option<Instant> = None;
            let mut note = |what: String| {
                if last_log.is_none_or(|at| at.elapsed() >= LOG_EVERY) {
                    last_log = Some(Instant::now());
                    log::line(what);
                }
            };
            loop {
                let received = socket.recv_from(&mut buf);
                // The hub going away ends the responder (the check also runs on timeouts).
                let Some(hub) = hub.upgrade() else { return };
                let (n, from) = match received {
                    Ok(got) => got,
                    // Windows reports an ICMP "port unreachable" for an earlier answer here.
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::TimedOut
                                | io::ErrorKind::WouldBlock
                                | io::ErrorKind::ConnectionReset
                        ) =>
                    {
                        continue;
                    }
                    // Longer than any probe: that datagram is lost, the socket is fine.
                    Err(e) if oversized(&e) => {
                        note("discovery: ignored a datagram too long to be a probe".to_owned());
                        continue;
                    }
                    Err(e) => {
                        note(format!("discovery: can't read ({e})"));
                        thread::sleep(POLL);
                        continue;
                    }
                };
                let Some(probe) = (n <= MAX_DATAGRAM)
                    .then(|| Probe::parse(&buf[..n]))
                    .flatten()
                else {
                    note(format!("discovery: ignored a datagram from {from}"));
                    continue;
                };
                if let Some(answer) = answer_to(&hub, &probe) {
                    // A failure to answer one asker is nobody else's business.
                    let _ = socket.send_to(answer.as_bytes(), from);
                }
            }
        })?;
    Ok((local, handle))
}

/// Windows' `WSAEMSGSIZE`.
const WSAEMSGSIZE: i32 = 10040;

/// Whether a read failed only because the datagram was longer than the buffer: Windows reports
/// that as `WSAEMSGSIZE` (std has no `ErrorKind` for it; elsewhere the datagram is cut short
/// without an error, and the length check catches it).
fn oversized(e: &io::Error) -> bool {
    e.raw_os_error() == Some(WSAEMSGSIZE)
}

/// Sends a probe to each configured target, or to the platform's default LAN targets.
/// Collects answers for `cfg.wait`. The address of a machine is the answer's source IP and
/// the port it reports.
/// Duplicates by address are dropped; this hub's own responder never answers its probe.
///
/// Blocks for about `cfg.wait`.
pub fn probe(hub: &Hub, cfg: &DiscoveryConfig) -> Vec<NearbyMachine> {
    match try_probe(hub, cfg) {
        Ok(found) => found,
        Err(e) => {
            log::line(format!("discovery: probing failed ({e})"));
            Vec::new()
        }
    }
}

fn try_probe(hub: &Hub, cfg: &DiscoveryConfig) -> io::Result<Vec<NearbyMachine>> {
    let probe = Probe::random()?;
    let socket = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0))?;
    socket.set_broadcast(true)?;
    let targets = if cfg.targets.is_empty() {
        default_targets(cfg.port)
    } else {
        cfg.targets.clone()
    };
    // Before it leaves, so the own responder can't answer it.
    hub.note_probe_sent(probe.nonce);
    let text = probe.encode();
    for target in &targets {
        // An interface that can't send must not stop the others.
        let _ = socket.send_to(text.as_bytes(), target);
    }
    let deadline = Instant::now() + cfg.wait;
    let mut found: Vec<NearbyMachine> = Vec::new();
    let mut buf = [0u8; MAX_DATAGRAM + 1];
    while found.len() < MAX_ANSWERS
        && let Some(left) = deadline.checked_duration_since(Instant::now())
    {
        socket.set_read_timeout(Some(left.max(Duration::from_millis(1))))?;
        let (n, from) = match socket.recv_from(&mut buf) {
            Ok(got) => got,
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => continue,
            // Longer than any answer: that datagram is lost, the others still count.
            Err(e) if oversized(&e) => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                break;
            }
            Err(e) => return Err(e),
        };
        if n > MAX_DATAGRAM {
            continue;
        }
        let Some((name, port, tag)) = parse_answer(&buf[..n]) else {
            continue;
        };
        let address = SocketAddr::new(from.ip().to_canonical(), port).to_string();
        if found.iter().any(|m| m.address == address) {
            continue;
        }
        found.push(NearbyMachine { name, address, tag });
    }
    Ok(found)
}

/// `(name, port, tag)` of a well-formed answer.
fn parse_answer(data: &[u8]) -> Option<(String, u16, String)> {
    let object = object_of(data, &["vilicus", "name", "port", "tag"])?;
    let port = u16::try_from(object["port"].as_u64()?)
        .ok()
        .filter(|p| *p != 0)?;
    let tag = object["tag"].as_str()?;
    if tag.len() != 16 || !tag.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let name: String = object["name"]
        .as_str()?
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_NAME)
        .collect();
    (!name.is_empty()).then(|| (name, port, tag.to_ascii_lowercase()))
}

/// The JSON object in `data` with exactly the keys `keys`, with `"vilicus": 1`.
fn object_of(data: &[u8], keys: &[&str]) -> Option<Map<String, Value>> {
    let Value::Object(object) = serde_json::from_slice(data).ok()? else {
        return None;
    };
    let exact = object.len() == keys.len() && keys.iter().all(|k| object.contains_key(*k));
    (exact && object["vilicus"].as_u64() == Some(VERSION)).then_some(object)
}

/// The local listen port may be customized independently of other machines' ports.
fn default_targets(port: u16) -> Vec<SocketAddr> {
    let mut targets = broadcast_targets(port);
    if port != DEFAULT_PORT {
        targets.extend(broadcast_targets(DEFAULT_PORT));
    }
    // Some Wi-Fi networks drop broadcasts. Probe neighbors the OS already knows by unicast.
    #[cfg(target_os = "linux")]
    if let Ok(table) = std::fs::read_to_string("/proc/net/arp") {
        for ip in arp_neighbors(&table) {
            for target_port in [port, DEFAULT_PORT] {
                let target = SocketAddr::from((ip, target_port));
                if !targets.contains(&target) {
                    targets.push(target);
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    if let Ok(out) = std::process::Command::new("/usr/sbin/arp")
        .arg("-an")
        .output()
        && out.status.success()
        && let Ok(table) = std::str::from_utf8(&out.stdout)
    {
        for ip in macos_arp_neighbors(table) {
            for target_port in [port, DEFAULT_PORT] {
                let target = SocketAddr::from((ip, target_port));
                if !targets.contains(&target) {
                    targets.push(target);
                }
            }
        }
    }
    targets
}

#[cfg(target_os = "macos")]
fn macos_arp_neighbors(table: &str) -> impl Iterator<Item = Ipv4Addr> + '_ {
    table
        .lines()
        .filter(|line| !line.contains("(incomplete)"))
        .filter_map(|line| {
            let (_, rest) = line.split_once('(')?;
            let (ip, rest) = rest.split_once(") at ")?;
            let hw = rest.split_whitespace().next()?;
            if hw.eq_ignore_ascii_case("ff:ff:ff:ff:ff:ff") {
                return None;
            }
            let ip: Ipv4Addr = ip.parse().ok()?;
            (!ip.is_loopback() && !ip.is_broadcast()).then_some(ip)
        })
        .take(64)
}

#[cfg(target_os = "linux")]
fn arp_neighbors(table: &str) -> impl Iterator<Item = Ipv4Addr> + '_ {
    const COMPLETE: u8 = 0x02;
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let mut columns = line.split_whitespace();
            let ip: Ipv4Addr = columns.next()?.parse().ok()?;
            let flags = columns.nth(1)?.strip_prefix("0x")?;
            let flags = u8::from_str_radix(flags, 16).ok()?;
            (flags & COMPLETE != 0 && !ip.is_loopback()).then_some(ip)
        })
        .take(64)
}

/// The limited broadcast and the subnet broadcast of every usable interface.
fn broadcast_targets(port: u16) -> Vec<SocketAddr> {
    let mut targets = vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), port)];
    for iface in if_addrs::get_if_addrs().unwrap_or_default() {
        if iface.is_loopback() {
            continue;
        }
        if let if_addrs::IfAddr::V4(v4) = &iface.addr
            && let Some(broadcast) = v4.broadcast
        {
            let target = SocketAddr::new(IpAddr::V4(broadcast), port);
            if !targets.contains(&target) {
                targets.push(target);
            }
        }
    }
    targets
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `N` bytes from `2 * N` hex digits.
fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != 2 * N || !text.is_ascii() {
        return None;
    }
    let mut out = [0u8; N];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_probe_round_trips_and_has_the_documented_shape() {
        let probe = Probe { nonce: [0xab; 16] };
        assert_eq!(
            probe.encode(),
            format!(r#"{{"vilicus":1,"probe":"{}"}}"#, "ab".repeat(16))
        );
        assert_eq!(Probe::parse(probe.encode().as_bytes()), Some(probe));
    }

    #[test]
    fn malformed_probes_are_refused() {
        let good = "ab".repeat(16);
        for bad in [
            String::new(),
            "not json".into(),
            "[]".into(),
            r#"{"vilicus":1}"#.into(),
            format!(r#"{{"vilicus":2,"probe":"{good}"}}"#),
            format!(r#"{{"vilicus":1,"probe":"{}"}}"#, "ab".repeat(15)),
            format!(r#"{{"vilicus":1,"probe":"{}"}}"#, "zz".repeat(16)),
            format!(r#"{{"vilicus":1,"probe":"{good}","extra":1}}"#),
            // An answer is no probe.
            r#"{"vilicus":1,"name":"a","port":1,"tag":"0123456789abcdef"}"#.into(),
        ] {
            assert_eq!(Probe::parse(bad.as_bytes()), None, "{bad}");
        }
    }

    #[test]
    fn answers_are_parsed_strictly() {
        let ok = br#"{"vilicus":1,"name":"lap\u0007top","port":7777,"tag":"0123456789ABCDEF"}"#;
        assert_eq!(
            parse_answer(ok),
            Some(("laptop".into(), 7777, "0123456789abcdef".into()))
        );
        for bad in [
            &br#"{"vilicus":1,"name":"a","port":0,"tag":"0123456789abcdef"}"#[..],
            br#"{"vilicus":1,"name":"a","port":70000,"tag":"0123456789abcdef"}"#,
            br#"{"vilicus":1,"name":"a","port":1,"tag":"short"}"#,
            br#"{"vilicus":1,"name":"","port":1,"tag":"0123456789abcdef"}"#,
            br#"{"vilicus":1,"name":"a","port":1,"tag":"0123456789abcdef","id":1}"#,
            br#"{"vilicus":1,"port":1,"tag":"0123456789abcdef"}"#,
        ] {
            assert_eq!(parse_answer(bad), None, "{}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn the_tag_depends_on_the_network_and_the_nonce() {
        let id = Uuid::from_u128(5);
        let a = tag(id, &[1; 16]);
        assert_eq!(a.len(), 16);
        assert_eq!(a, tag(id, &[1; 16]));
        assert_ne!(a, tag(id, &[2; 16]));
        assert_ne!(a, tag(Uuid::from_u128(6), &[1; 16]));
    }

    #[test]
    fn the_answer_carries_the_own_member_name_at_most_64_characters() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new(crate::HubConfig {
            hostname: "COMPUTER".into(),
            shell: "sh".into(),
            network: Some(crate::network::NetworkConfig::new(
                dir.path().join("network.toml"),
                47123,
            )),
            ..crate::HubConfig::default()
        });
        let probe = Probe { nonce: [3; 16] };
        let name = || {
            let answer: Value = serde_json::from_str(&answer_to(&hub, &probe).unwrap()).unwrap();
            answer["name"].as_str().unwrap().to_owned()
        };
        assert_eq!(name(), "COMPUTER");
        hub.network_mut(|s| s.set_own_name("é".repeat(100)));
        assert_eq!(name(), "é".repeat(64));
    }

    #[test]
    fn only_a_too_long_datagram_is_oversized() {
        assert!(oversized(&io::Error::from_raw_os_error(10040)));
        assert!(!oversized(&io::Error::from_raw_os_error(10054)));
        assert!(!oversized(&io::ErrorKind::TimedOut.into()));
    }

    #[test]
    fn the_responder_binds_to_a_specific_listen_ip() {
        let at = |ip: &str| responder_addr(ip.parse().unwrap(), 47123);
        // A VPN address: answers come from it, so Nearby shows where TCP listens.
        assert_eq!(at("10.8.0.5"), "10.8.0.5:47123".parse().unwrap());
        assert_eq!(at("fd00::5"), "[fd00::5]:47123".parse().unwrap());
        // Every interface.
        assert_eq!(at("0.0.0.0"), "0.0.0.0:47123".parse().unwrap());
        assert_eq!(at("::"), "0.0.0.0:47123".parse().unwrap());
    }

    #[test]
    fn a_custom_port_also_probes_the_default_port() {
        let custom = 47123;
        let targets = default_targets(custom);
        assert!(targets.contains(&SocketAddr::from((Ipv4Addr::BROADCAST, custom))));
        assert!(targets.contains(&SocketAddr::from((Ipv4Addr::BROADCAST, DEFAULT_PORT))));
        assert!(
            default_targets(DEFAULT_PORT)
                .iter()
                .all(|target| target.port() == DEFAULT_PORT)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unicast_targets_only_use_resolved_neighbors() {
        let table = "IP address       HW type     Flags       HW address            Mask     Device
192.0.2.1        0x1         0x2         02:00:00:00:00:01     *        wlan0
192.0.2.2        0x1         0x0         00:00:00:00:00:00     *        wlan0
192.0.2.3        0x1         0x6         02:00:00:00:00:03     *        eth0";
        assert_eq!(
            arp_neighbors(table).collect::<Vec<_>>(),
            [Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::new(192, 0, 2, 3)]
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_unicast_targets_only_use_resolved_neighbors() {
        let table = "? (192.0.2.1) at 8:36:c9:78:35:2d on en0 ifscope [ethernet]
? (192.0.2.2) at (incomplete) on en0 ifscope [ethernet]
? (192.0.2.255) at ff:ff:ff:ff:ff:ff on en0 ifscope [ethernet]
? (192.0.2.3) at 8c:85:80:42:d6:80 on en0 ifscope [ethernet]";
        assert_eq!(
            macos_arp_neighbors(table).collect::<Vec<_>>(),
            [Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::new(192, 0, 2, 3)]
        );
    }

    #[test]
    fn broadcast_targets_start_with_the_limited_broadcast() {
        let targets = broadcast_targets(7777);
        assert_eq!(targets[0], "255.255.255.255:7777".parse().unwrap());
        assert!(targets.iter().all(|t| t.port() == 7777));
    }
}
