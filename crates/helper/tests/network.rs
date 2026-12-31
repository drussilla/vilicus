//! Secure connections with the network key, the token policy of members, and the network
//! pushed to windows.

#![cfg(windows)]

#[allow(dead_code)] // each test file uses only part of it
mod common;

use std::time::Duration;

use common::*;
use futures_util::SinkExt;
use tokio_tungstenite::tungstenite::Message;
use vilicus_helper::network::{load_or_create, save};
use vilicus_protocol::{
    ClientMsg, FEATURE_NETWORK, HISTORY_LINES, MemberInfo, NetworkInfo, ServerMsg, Uuid,
};
use vilicus_secure::NetworkKey;
use vilicus_term::Screen;

fn is_network(msg: &ServerMsg) -> bool {
    matches!(msg, ServerMsg::Network { .. })
}

/// The info of a `Network` message.
fn network(msg: Option<ServerMsg>) -> NetworkInfo {
    match msg {
        Some(ServerMsg::Network { info }) => info,
        other => panic!("expected network, got {other:?}"),
    }
}

/// Checks that a list arrives in answer to `list`.
async fn lists(ws: &mut Ws) {
    send(ws, ClientMsg::List).await;
    assert!(
        sessions_until(ws, |_| true, TIMEOUT).await.is_some(),
        "no session list"
    );
}

async fn lists_secure(ws: &mut SecureWs) {
    ws.send(ClientMsg::List).await;
    let list = ws
        .recv_until(|m| matches!(m, ServerMsg::Sessions { .. }), TIMEOUT)
        .await;
    assert!(list.is_some(), "no session list");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_legacy_client_can_list_and_run_a_session_on_a_solo_helper() {
    let (addr, hub, _dir) = start_network("solo").await;
    assert!(hub.test_network_state().unwrap().is_alone());
    let (mut ws, features) = connect_with_features(addr, TOKEN, &[]).await;
    assert!(
        features.iter().any(|f| f == FEATURE_NETWORK),
        "{features:?}"
    );
    // The helper sends a list at login before answering an explicit list request.
    assert!(
        sessions_until(&mut ws, |sessions| sessions.is_empty(), TIMEOUT)
            .await
            .is_some()
    );
    lists(&mut ws).await;
    let session = spawn(&mut ws, "Write-Output vilicus-old").await;
    attach_until(&mut ws, session.id, 100, 30, |row| row == "vilicus-old").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_network_member_accepts_a_local_token_and_a_member_key() {
    // Remote token logins are refused by `is_this_computer`, `allows_token` and `check_token`
    // (unit-tested in server.rs, also for a window that comes over the listen address); here
    // the member's own window still gets in over loopback.
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("network.toml");
    let arch = vilicus_build::Arch::current().as_str();
    let mut state = load_or_create(&file, "member", arch).unwrap();
    assert!(state.merge(&[MemberInfo {
        id: Uuid::new_v4(),
        name: "other".into(),
        arch: None,
        addresses: vec!["127.0.0.1:9".into()],
        rev: 1,
    }]));
    save(&file, &state).unwrap();
    let (addr, hub) = start_network_in("member", file).await;
    assert_eq!(hub.test_network_state().unwrap().members.len(), 2);
    let mut local = connect(addr, TOKEN).await;
    lists(&mut local).await;
    // Other members' windows come with the key.
    let mut member = connect_secure(addr, &hub_key(&hub), &[]).await;
    lists_secure(&mut member).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_key_opens_a_secure_session() {
    let (addr, hub, _dir) = start_network("keyed").await;
    let mut ws = connect_secure(addr, &hub_key(&hub), &[FEATURE_NETWORK]).await;
    let Some(ServerMsg::AuthOk {
        features,
        machine_id,
        ..
    }) = &ws.auth_ok
    else {
        panic!("no auth_ok");
    };
    assert!(
        features.iter().any(|f| f == FEATURE_NETWORK),
        "{features:?}"
    );
    assert_eq!(
        *machine_id,
        Some(hub.test_network_state().unwrap().machine_id)
    );
    lists_secure(&mut ws).await;
    let session = ws.spawn("Write-Output vilicus-sealed").await;
    ws.attach_until(session.id, |row| row == "vilicus-sealed")
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrong_key_is_refused_and_others_are_unaffected() {
    let (addr, hub, _dir) = start_network("guarded").await;
    let mut plain = connect(addr, TOKEN).await;
    let mut member = connect_secure(addr, &hub_key(&hub), &[]).await;
    let wrong = open_secure(addr, &NetworkKey::generate()).await;
    assert!(wrong.is_err(), "another key opened a secure session");
    lists(&mut plain).await;
    lists_secure(&mut member).await;
    let mut again = connect(addr, TOKEN).await;
    lists(&mut again).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn garbage_after_the_handshake_closes_only_that_connection() {
    let (addr, hub, _dir) = start_network("sturdy").await;
    let key = hub_key(&hub);
    let mut bystander = connect_secure(addr, &key, &[]).await;
    let mut plain = connect(addr, TOKEN).await;

    // Random bytes.
    let mut garbled = connect_secure(addr, &key, &[]).await;
    let mut noise = vec![0; 200];
    getrandom::fill(&mut noise).unwrap();
    garbled.send_raw(Message::binary(noise)).await;
    assert!(garbled.ends_within(TIMEOUT).await, "garbage was taken");

    // A real frame cut short.
    let mut truncated = connect_secure(addr, &key, &[]).await;
    let Message::Binary(frame) = truncated.seal(&ClientMsg::List).remove(0) else {
        panic!("sealed into a Binary frame");
    };
    truncated
        .send_raw(Message::binary(frame[..frame.len() - 5].to_vec()))
        .await;
    assert!(
        truncated.ends_within(TIMEOUT).await,
        "a truncated frame was taken"
    );

    // A Text frame on a secure connection.
    let mut texting = connect_secure(addr, &key, &[]).await;
    texting
        .send_raw(Message::text(ClientMsg::List.to_json()))
        .await;
    assert!(texting.ends_within(TIMEOUT).await, "a Text frame was taken");

    // The others go on, and new connections are served.
    lists_secure(&mut bystander).await;
    lists(&mut plain).await;
    let mut fresh = connect_secure(addr, &key, &[]).await;
    lists_secure(&mut fresh).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_local_window_gets_the_key_and_remote_ones_never_do() {
    // "Remote" means another computer, or with the key: tests connect over loopback only, so
    // the other-computer case is `is_this_computer` and `gets_key` (unit-tested in server.rs).
    let (addr, hub, _dir) = start_network("home").await;
    let key = hub.network_info(true).unwrap().key.unwrap();
    let machine_id = hub.test_network_state().unwrap().machine_id;
    let (mut local, _) = connect_with_features(addr, TOKEN, &[FEATURE_NETWORK]).await;
    let mut member = connect_secure(addr, &hub_key(&hub), &[FEATURE_NETWORK]).await;
    let mut old = connect(addr, TOKEN).await;

    // At hello. (Never print the key: compare without showing it.)
    let info = network(recv_until(&mut local, is_network, TIMEOUT).await);
    assert!(
        info.key.as_deref() == Some(key.as_str()),
        "the local window didn't get the key"
    );
    assert_eq!(info.machine_id, machine_id);
    let info = network(member.recv_until(is_network, TIMEOUT).await);
    assert!(info.key.is_none(), "a window with the key got it again");
    assert_eq!(info.machine_id, machine_id);

    // And on every change.
    hub.test_set_own_addresses(vec!["10.20.30.40:7777".into()]);
    let has_address = |info: &NetworkInfo| {
        info.members
            .iter()
            .any(|m| m.id == machine_id && m.addresses == ["10.20.30.40:7777"])
    };
    let info = network(recv_until(&mut local, is_network, TIMEOUT).await);
    assert!(has_address(&info), "{info:?}");
    assert!(
        info.key.as_deref() == Some(key.as_str()),
        "the local window lost the key"
    );
    let info = network(member.recv_until(is_network, TIMEOUT).await);
    assert!(has_address(&info), "{info:?}");
    assert!(info.key.is_none(), "a window with the key got it again");

    // A client without the feature never gets one.
    let pushed = recv_until(&mut old, is_network, Duration::from_millis(500)).await;
    assert!(pushed.is_none(), "an old client got a network message");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broken_network_file_is_told_to_this_computers_windows() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("network.toml");
    std::fs::write(&file, "machine_id = [oops").unwrap();
    let (addr, hub) = start_network_in("broken", file.clone()).await;
    assert!(hub.network_info(false).is_none());
    // This computer's window (loopback, with the token) hears why: the window shows it as the
    // machine's error.
    let (mut ws, features) = connect_with_features(addr, TOKEN, &[FEATURE_NETWORK]).await;
    assert!(
        !features.iter().any(|f| f == FEATURE_NETWORK),
        "{features:?}"
    );
    let told = recv_until(&mut ws, |m| matches!(m, ServerMsg::Error { .. }), TIMEOUT).await;
    match told {
        Some(ServerMsg::Error {
            message,
            request: None,
            ..
        }) => {
            assert!(message.contains("network file"), "{message}");
            assert!(message.contains("only from this computer"), "{message}");
        }
        other => panic!("expected an error, got {other:?}"),
    }
    // An old window hears it too (`error` is a version-1 message), and both keep working.
    let mut old = connect(addr, TOKEN).await;
    let told = recv_until(&mut old, |m| matches!(m, ServerMsg::Error { .. }), TIMEOUT).await;
    assert!(
        matches!(told, Some(ServerMsg::Error { request: None, .. })),
        "{told:?}"
    );
    lists(&mut ws).await;
    lists(&mut old).await;
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "machine_id = [oops"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_without_a_network_answers_a_binary_first_frame_as_before() {
    let (addr, _hub) = start(TOKEN).await;
    let mut ws = open(addr).await;
    // What a member handshake starts with.
    ws.send(Message::binary(vec![1; 49])).await.unwrap();
    match next(&mut ws, TIMEOUT).await {
        Next::Msg(ServerMsg::AuthFailed { reason }) => {
            assert_eq!(reason, "the first message must be auth")
        }
        other => panic!("expected auth_failed, got {other:?}"),
    }
    assert!(matches!(next(&mut ws, TIMEOUT).await, Next::Ended));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_secure_login_is_checked_and_answered_sealed() {
    let (addr, hub, _dir) = start_network("strict").await;
    let key = hub_key(&hub);
    // Another protocol version: refused, and the refusal is sealed too.
    let mut ws = open_secure(addr, &key).await.unwrap();
    ws.send(auth("", 2)).await;
    match ws.next(TIMEOUT).await {
        Next::Msg(ServerMsg::AuthFailed { reason }) => {
            assert!(reason.contains('2') && reason.contains('1'), "{reason}")
        }
        other => panic!("expected auth_failed, got {other:?}"),
    }
    assert!(ws.ends_within(TIMEOUT).await);
    // A first message that isn't auth: closed without an answer.
    let mut ws = open_secure(addr, &key).await.unwrap();
    ws.send(ClientMsg::List).await;
    let after = ws.next(TIMEOUT).await;
    assert!(
        matches!(after, Next::Ended),
        "expected the end, got {after:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_messages_travel_in_several_frames() {
    let (addr, hub, _dir) = start_network("long").await;
    let key = hub_key(&hub);
    let mut ws = connect_secure(addr, &key, &[]).await;
    // To the helper: input that takes several frames, gathered before it is read.
    ws.send(ClientMsg::Input {
        id: Uuid::nil(),
        data: vec![b'x'; 300_000],
    })
    .await;
    let reply = ws
        .recv_until(|m| matches!(m, ServerMsg::Error { .. }), TIMEOUT)
        .await;
    assert!(
        matches!(&reply, Some(ServerMsg::Error { message, .. }) if message.contains("unknown session")),
        "{reply:?}"
    );
    // From the helper: the snapshot of a long history.
    let session = ws
        .spawn("Write-Output ('x' * 150000); Write-Output vilicus-long")
        .await;
    ws.attach_until(session.id, |row| row == "vilicus-long")
        .await;
    let mut viewer = connect_secure(addr, &key, &[]).await;
    viewer
        .send(ClientMsg::Attach {
            id: session.id,
            cols: 100,
            rows: 30,
        })
        .await;
    let snapshot = viewer
        .recv_until(|m| matches!(m, ServerMsg::Snapshot { .. }), TIMEOUT)
        .await;
    let Some(ServerMsg::Snapshot {
        cols, rows, data, ..
    }) = snapshot
    else {
        panic!("no snapshot");
    };
    // More than one frame holds (65,518 bytes of text), even before base64.
    assert!(data.len() > 65_518, "{} bytes", data.len());
    let screen = Screen::from_snapshot(cols, rows, HISTORY_LINES, &data);
    assert!(
        all_rows(&screen)
            .iter()
            .any(|row| row.trim() == "vilicus-long"),
        "the snapshot misses the end of the output"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secure_messages_over_4_mib_are_refused() {
    const MIB: usize = 1024 * 1024;
    let (addr, hub, _dir) = start_network("capped").await;
    let mut ws = connect_secure(addr, &hub_key(&hub), &[]).await;
    let input = |len| ClientMsg::Input {
        id: Uuid::nil(),
        data: vec![b'x'; len],
    };
    // Just under 4 MiB of JSON: read and answered.
    let fits = input(3 * MIB - 1024);
    assert!(fits.to_json().len() < 4 * MIB);
    ws.send(fits).await;
    let reply = ws
        .recv_until(|m| matches!(m, ServerMsg::Error { .. }), TIMEOUT)
        .await;
    assert!(
        matches!(&reply, Some(ServerMsg::Error { message, .. }) if message.contains("unknown session")),
        "{reply:?}"
    );
    // Just over 4 MiB (a secure connection could carry 16): refused, and the connection ends.
    let over = input(3 * MIB + 1024);
    assert!(over.to_json().len() > 4 * MIB);
    for frame in ws.seal(&over) {
        ws.send_raw(frame).await;
    }
    assert!(ws.ends_within(TIMEOUT).await, "the message was taken");
}
