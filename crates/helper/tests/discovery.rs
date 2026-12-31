//! Discovery on the local network: answers carry nothing but the name, port and a tag; nothing
//! is sent unprompted; only this machine's own window can look. Everything runs over loopback
//! on scratch ports: nothing is broadcast.

#[allow(dead_code)] // each test file uses only part of it
mod common;

use std::{
    collections::BTreeSet,
    io::ErrorKind,
    net::{SocketAddr, UdpSocket},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use common::*;
use serde_json::Value;
use sha2::{Digest, Sha256};
use vilicus_helper::{
    HubConfig,
    discovery::{Probe, probe, spawn_responder_on},
    network::{DiscoveryConfig, NetworkConfig},
    shell::default_shell,
};
use vilicus_protocol::{ClientMsg, FEATURE_NETWORK, ServerMsg};

const WAIT: Duration = Duration::from_millis(500);

fn discovery(targets: Vec<SocketAddr>) -> DiscoveryConfig {
    DiscoveryConfig {
        port: 0,
        targets,
        wait: WAIT,
    }
}

/// A hub named `name` with its membership in `file`, advertising TCP port `port`.
fn hub_with(name: &str, file: &Path, port: u16, targets: Vec<SocketAddr>) -> TestHub {
    TestHub::new(HubConfig {
        token: TOKEN.into(),
        hostname: name.into(),
        shell: default_shell(),
        network: Some(NetworkConfig {
            discovery: Some(discovery(targets)),
            addresses: Some(Vec::new()),
            ..NetworkConfig::new(file.to_owned(), port)
        }),
        ..Default::default()
    })
}

/// A hub with a responder on a scratch loopback UDP port.
fn responding(name: &str, file: &Path, port: u16) -> (TestHub, SocketAddr) {
    let hub = hub_with(name, file, port, Vec::new());
    let (udp, _handle) = spawn_responder_on(Arc::clone(&hub), "127.0.0.1:0".parse().unwrap())
        .expect("the responder binds");
    (hub, udp)
}

/// Sends `{"vilicus":1,"probe":"<nonce>"}` to each target and collects what comes back
/// within `WAIT`.
fn raw_probe(nonce: [u8; 16], targets: &[SocketAddr]) -> Vec<(SocketAddr, Vec<u8>)> {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let text = format!(r#"{{"vilicus":1,"probe":"{}"}}"#, hex(&nonce));
    for target in targets {
        socket.send_to(text.as_bytes(), target).unwrap();
    }
    let deadline = Instant::now() + WAIT;
    let mut answers = Vec::new();
    let mut buf = [0u8; 2048];
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        socket
            .set_read_timeout(Some(left.max(Duration::from_millis(1))))
            .unwrap();
        match socket.recv_from(&mut buf) {
            Ok((n, from)) => answers.push((from, buf[..n].to_vec())),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => break,
            Err(e) => panic!("receiving probe reply: {e}"),
        }
    }
    answers
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn tag_of(answer: &[u8]) -> String {
    let value: Value = serde_json::from_slice(answer).expect("an answer is JSON");
    value["tag"].as_str().expect("a tag").to_owned()
}

#[test]
fn answers_have_only_the_allowed_fields() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, udp) = responding("alpha", &dir.path().join("network.toml"), 7001);
    let answers = raw_probe([7; 16], &[udp]);
    assert_eq!(answers.len(), 1, "one answer expected");
    let raw = &answers[0].1;
    let value: Value = serde_json::from_slice(raw).expect("JSON");
    let object = value.as_object().expect("a JSON object");
    let keys: BTreeSet<&str> = object.keys().map(String::as_str).collect();
    assert_eq!(keys, BTreeSet::from(["name", "port", "tag", "vilicus"]));
    assert_eq!(object["vilicus"], 1);
    assert_eq!(object["name"], "alpha");
    assert_eq!(object["port"], 7001);
    let tag = object["tag"].as_str().unwrap();
    assert_eq!(tag.len(), 16);
    assert!(tag.bytes().all(|b| b.is_ascii_hexdigit()));
    // No id, key or member count in any spelling.
    let state = hub.test_network_state().unwrap();
    let text = String::from_utf8(raw.clone()).unwrap();
    assert!(!text.contains(&state.network_id.to_string()));
    assert!(!text.contains(&state.machine_id.to_string()));
    assert!(!text.contains(&hub_key(&hub).to_hex()));
    for word in ["key", "id", "member", "token"] {
        assert!(!object.contains_key(word), "{word} in the answer");
    }
}

#[test]
fn a_renamed_machine_answers_with_its_new_name() {
    let dir = tempfile::tempdir().unwrap();
    let (hub, udp) = responding("COMPUTER", &dir.path().join("network.toml"), 7001);
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.connect(udp).unwrap();
    socket.set_read_timeout(Some(TIMEOUT)).unwrap();
    // Read one reply. Waiting out the 500 ms collection window between probes can put
    // the second probe on the responder's own 500 ms receive timeout boundary on Windows.
    let name_for = |nonce, expected| {
        socket
            .send(Probe { nonce: [nonce; 16] }.encode().as_bytes())
            .unwrap();
        let mut answer = [0; 2048];
        let len = socket
            .recv(&mut answer)
            .unwrap_or_else(|e| panic!("expected a reply from {expected}: {e}"));
        let value: Value = serde_json::from_slice(&answer[..len]).expect("JSON");
        assert_eq!(value["name"], expected);
    };
    name_for(4, "COMPUTER");
    let me = hub.test_network_state().unwrap().machine_id;
    hub.rename_machine(me, "Studio").unwrap();
    name_for(5, "Studio");
}

#[test]
fn tags_group_one_network_per_probe_and_change_between_probes() {
    let dir = tempfile::tempdir().unwrap();
    let file_a = dir.path().join("a.toml");
    // Sample each machine with the same two challenges. A tag must depend only on
    // the network and nonce, so the three responders need not run concurrently.
    let sample = |name, file: &Path, port| {
        let (hub, udp) = responding(name, file, port);
        let network = hub.test_network_state().expect("loaded network").network_id;
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.connect(udp).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let tags = [1, 2].map(|n| {
            let probe = vilicus_helper::discovery::Probe { nonce: [n; 16] };
            socket.send(probe.encode().as_bytes()).unwrap();
            let mut answer = [0; 2048];
            let bytes = socket
                .recv(&mut answer)
                .unwrap_or_else(|e| panic!("probe {n} to {name}: {e}"));
            tag_of(&answer[..bytes])
        });
        (network, tags)
    };
    let (network, [first_a, second_a]) = sample("a", &file_a, 7001);
    // B shares A's network: a copy of its file.
    let file_b = dir.path().join("b.toml");
    std::fs::copy(&file_a, &file_b).unwrap();
    let (_, [first_b, second_b]) = sample("b", &file_b, 7002);
    let (_, [first_c, second_c]) = sample("c", &dir.path().join("c.toml"), 7003);
    assert_eq!(first_a, first_b, "one network, one tag");
    assert_eq!(second_a, second_b);
    assert_ne!(first_a, first_c, "another network, another tag");
    assert_ne!(second_a, second_c);
    assert_ne!(second_a, first_a, "the tag changes between probes");
    assert_ne!(second_c, first_c);

    // The documented formula: hex(sha256(network id bytes ++ nonce))[..16].
    let mut hasher = Sha256::new();
    hasher.update(network.as_bytes());
    hasher.update([1u8; 16]);
    assert_eq!(first_a, hex(&hasher.finalize())[..16]);
}

#[test]
fn a_hub_never_answers_itself() {
    let dir = tempfile::tempdir().unwrap();
    let (a, udp_a) = responding("a", &dir.path().join("a.toml"), 7001);
    // Its own probe, sent to its own responder: no answer.
    assert!(probe(&a, &discovery(vec![udp_a])).is_empty());
    // Another hub's probe is answered, so the silence above is the nonce rule, not a dead
    // responder.
    let b = hub_with("b", &dir.path().join("b.toml"), 7002, Vec::new());
    let found = probe(&b, &discovery(vec![udp_a, udp_a]));
    assert_eq!(found.len(), 1, "deduplicated by address: {found:?}");
    assert_eq!(found[0].name, "a");
    assert_eq!(found[0].address, "127.0.0.1:7001");
    assert_eq!(found[0].tag.len(), 16);
}

#[test]
fn nothing_is_sent_unprompted() {
    let dir = tempfile::tempdir().unwrap();
    let listener = UdpSocket::bind("127.0.0.1:0").unwrap();
    listener
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let (_hub, udp) = responding("quiet", &dir.path().join("network.toml"), 7001);
    let mut buf = [0u8; 2048];
    assert!(
        listener.recv_from(&mut buf).is_err(),
        "a datagram arrived without a probe"
    );
    // Garbage is ignored without an answer, and the responder still works after it.
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    for junk in [
        &b"hello"[..],
        b"{}",
        br#"{"vilicus":1,"probe":"zz"}"#,
        &[0xff; 3000],
    ] {
        socket.send_to(junk, udp).unwrap();
    }
    assert!(socket.recv_from(&mut buf).is_err(), "junk was answered");
    assert_eq!(raw_probe([9; 16], &[udp]).len(), 1);
}

#[test]
fn oversized_datagrams_hold_up_no_probe() {
    let dir = tempfile::tempdir().unwrap();
    let (_hub, udp) = responding("roomy", &dir.path().join("network.toml"), 7001);
    // Longer than any probe: Windows reports each as an error (WSAEMSGSIZE).
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    for _ in 0..4 {
        socket.send_to(&[0xff; 3000], udp).unwrap();
    }
    // The probe right after them is still answered within the wait.
    assert_eq!(raw_probe([6; 16], &[udp]).len(), 1, "the probe waited");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discover_is_local_only_and_gated() {
    let dir = tempfile::tempdir().unwrap();
    let (_other, other_udp) = responding("other", &dir.path().join("other.toml"), 7005);
    let hub = hub_with("me", &dir.path().join("me.toml"), 7006, vec![other_udp]);
    let (addr, _server) = serve_on_any_port(&hub).await;

    // This machine's own window, with `network`: the answer.
    let (mut ws, _) = connect_with_features(addr, TOKEN, &[FEATURE_NETWORK]).await;
    send(&mut ws, ClientMsg::Discover { request: Some(4) }).await;
    match recv_until(&mut ws, |m| matches!(m, ServerMsg::Nearby { .. }), TIMEOUT).await {
        Some(ServerMsg::Nearby { request, machines }) => {
            assert_eq!(request, Some(4));
            assert_eq!(machines.len(), 1, "{machines:?}");
            assert_eq!(machines[0].name, "other");
            assert_eq!(machines[0].address, "127.0.0.1:7005");
        }
        other => panic!("expected nearby, got {other:?}"),
    }

    // Without `network` announced: refused.
    let (mut old, _) = connect_with_features(addr, TOKEN, &[]).await;
    send(&mut old, ClientMsg::Discover { request: Some(5) }).await;
    let refused = recv_until(&mut old, |m| matches!(m, ServerMsg::Error { .. }), TIMEOUT).await;
    assert!(
        matches!(
            refused,
            Some(ServerMsg::Error {
                request: Some(5),
                ..
            })
        ),
        "{refused:?}"
    );

    // A connection with the network key is a member's, not this machine's window: refused.
    let key = hub_key(&hub);
    let mut secure = connect_secure(addr, &key, &[FEATURE_NETWORK]).await;
    secure.send(ClientMsg::Discover { request: Some(6) }).await;
    let refused = secure
        .recv_until(
            |m| matches!(m, ServerMsg::Error { .. } | ServerMsg::Nearby { .. }),
            TIMEOUT,
        )
        .await;
    match refused {
        Some(ServerMsg::Error {
            message, request, ..
        }) => {
            assert_eq!(request, Some(6));
            assert_eq!(message, "only this machine's window can look for machines");
        }
        other => panic!("expected an error, got {other:?}"),
    }
}

#[test]
fn an_oversized_answer_does_not_hide_the_others() {
    let dir = tempfile::tempdir().unwrap();
    // Answers the probe with a datagram longer than any answer, then with a good one.
    let other = UdpSocket::bind("127.0.0.1:0").unwrap();
    let target = other.local_addr().unwrap();
    other.set_read_timeout(Some(TIMEOUT)).unwrap();
    let answers = std::thread::spawn(move || {
        let mut buf = [0u8; 2048];
        let (_, from) = other.recv_from(&mut buf).expect("the probe");
        other.send_to(&[b'x'; 1024], from).unwrap();
        let good = br#"{"vilicus":1,"name":"other","port":7005,"tag":"0123456789abcdef"}"#;
        other.send_to(good, from).unwrap();
    });
    let hub = hub_with("a", &dir.path().join("a.toml"), 7001, Vec::new());
    let found = probe(&hub, &discovery(vec![target]));
    answers.join().unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].address, "127.0.0.1:7005");
}
