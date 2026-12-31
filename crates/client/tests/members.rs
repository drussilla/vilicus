#![cfg(windows)]
//! The client and the machine network: members reached with the network key at any of their
//! addresses (only as the machine asked for), through this computer's own background part when
//! no address works, the network as this computer's background part tells it, and the window's
//! network requests. In-process background parts on scratch loopback ports and scratch files;
//! "dead" addresses are closed loopback ports or silent loopback listeners.

#[allow(dead_code)] // each test file uses only part of it
mod common;

use std::time::{Duration, Instant};

use common::*;
use futures_util::{SinkExt, StreamExt};
use tokio::{net::TcpListener, runtime::Runtime};
use tokio_tungstenite::{accept_async, tungstenite::Message};
use vilicus_client::{
    ConnState, DesktopState, FEATURE_NETWORK, JoinProgress, MachineConfig, MachineState,
    NetworkKey, NewSession, Outcome, RELAY_AFTER, RelayVia, Uuid,
};
use vilicus_helper::{HubConfig, discovery::spawn_responder_on, network::DiscoveryConfig};
use vilicus_protocol::{PROTOCOL_VERSION, ServerMsg};
use vilicus_secure::{Mode, respond};

/// For waits the brief gives no time for: generous, so a busy machine doesn't fail them.
const WAIT: Duration = Duration::from_secs(20);

fn hostname(s: &MachineState) -> Option<&str> {
    match &s.conn {
        ConnState::Connected { hostname, .. } => Some(hostname),
        _ => None,
    }
}

fn offline_because(s: &MachineState, what: &str) -> bool {
    matches!(&s.conn, ConnState::Offline { reason } if reason.contains(what))
}

/// Spawns a session on machine `m` that prints `marker`, and waits until its screen shows it.
fn runs(c: &TestClient, m: usize, marker: &str) {
    c.client.lock(m).spawned = None;
    c.client
        .spawn(m, &format!("Write-Output {marker}"), None, 100, 30);
    wait_for(c, m, |s| s.spawned.is_some(), TIMEOUT);
    let id = c.client.lock(m).spawned.unwrap();
    assert!(
        c.client.lock(m).sessions.iter().any(|s| s.id == id),
        "the new session is listed"
    );
    c.client.attach(m, id, 100, 30);
    wait_for(
        c,
        m,
        |s| rows(s, id).iter().any(|row| row == marker),
        TIMEOUT,
    );
}

#[test]
fn a_member_is_reached_with_the_key() {
    let dir = tempfile::tempdir().unwrap();
    let alpha = Helper::start_network("alpha", &dir.path().join("alpha.toml"), None, None);
    let real = alpha.addr.to_string();
    // No token: only the key can let it in.
    let config = member("Alpha", &alpha.key(), alpha.machine_id(), &[&dead(), &real]);
    assert!(config.token.is_empty());
    let c = TestClient::machines(vec![config]);
    wait_for(&c, 0, connected, TIMEOUT);
    {
        let s = c.client.lock(0);
        assert_eq!(hostname(&s), Some("alpha"));
        assert_eq!(s.machine_id, Some(alpha.machine_id()));
        assert_eq!(s.via, None);
        assert_eq!(s.last_address.as_deref(), Some(real.as_str()));
        assert!(s.supports_network());
        assert!(s.supports_projects());
    }
    runs(&c, 0, "vilicus-member");
    // A member's connection never gets the network: that is the local background part's.
    assert!(c.client.lock(0).network.is_none());
}

#[test]
fn the_local_connection_reports_the_network() {
    let dir = tempfile::tempdir().unwrap();
    let alpha = Helper::start_network("alpha", &dir.path().join("alpha.toml"), None, None);
    let c = TestClient::new("This PC", alpha.addr, TOKEN);
    wait_for(&c, 0, |s| connected(s) && s.network.is_some(), TIMEOUT);
    let s = c.client.lock(0);
    let info = s.network.as_ref().unwrap();
    // Compared without printing it.
    assert!(
        info.key.as_deref() == Some(alpha.key().to_hex().as_str()),
        "not the background part's key"
    );
    assert_eq!(info.machine_id, alpha.machine_id());
    assert_eq!(s.machine_id, Some(alpha.machine_id()));
    assert_eq!(info.members.len(), 1);
    assert_eq!(info.members[0].name, "alpha");
    assert_eq!(info.members[0].id, alpha.machine_id());
    assert!(s.supports_network());
    assert_eq!(s.via, None);
}

#[test]
fn an_old_helper_works_and_refuses_network_requests() {
    // A background part without a network, as an older one is.
    let helper = Helper::start();
    let c = TestClient::new("Old", helper.addr, TOKEN);
    wait_for(&c, 0, |s| connected(s) && s.supports_projects(), TIMEOUT);
    {
        let s = c.client.lock(0);
        assert!(!s.supports_network());
        assert!(!s.features.iter().any(|f| f == FEATURE_NETWORK));
        assert_eq!(s.machine_id, None);
    }
    let too_old = "The helper on Old is too old for the network; update it";
    let id = Uuid::from_u128(7);
    let asked = Instant::now();
    let requests = [
        c.client.discover(0),
        c.client.ask_to_join(0, "127.0.0.1:9"),
        c.client.approve_join(0, id),
        c.client.deny_join(0, id),
        c.client.rename_machine(0, id, "office"),
        c.client.reset_network(0),
    ];
    wait_for(
        &c,
        0,
        |s| requests.iter().all(|r| s.outcomes.contains_key(r)),
        TIMEOUT,
    );
    assert!(
        asked.elapsed() < Duration::from_secs(1),
        "not at once: {:?}",
        asked.elapsed()
    );
    for request in requests {
        assert_eq!(
            c.client.take_outcome(0, request),
            Some(Outcome::Failed(too_old.into()))
        );
    }
    c.client.confirm_join(0);
    wait_for(&c, 0, |s| s.last_error.is_some(), TIMEOUT);
    assert_eq!(c.client.lock(0).last_error.as_deref(), Some(too_old));
    c.client.lock(0).last_error = None;
    c.client.cancel_join(0);
    wait_for(&c, 0, |s| s.last_error.is_some(), TIMEOUT);
    assert_eq!(c.client.lock(0).last_error.as_deref(), Some(too_old));
    // Everything else works as before.
    runs(&c, 0, "vilicus-old");
    assert!(connected(&c.client.lock(0)));
}

#[test]
fn a_wrong_key_goes_offline_with_a_reason() {
    let dir = tempfile::tempdir().unwrap();
    let alpha = Helper::start_network("alpha", &dir.path().join("alpha.toml"), None, None);
    let wrong = NetworkKey::generate();
    let c = TestClient::machines(vec![member(
        "Alpha",
        &wrong,
        alpha.machine_id(),
        &[&alpha.addr.to_string()],
    )]);
    wait_for(&c, 0, |s| offline_because(s, "secure handshake"), TIMEOUT);
    let s = c.client.lock(0);
    assert_eq!(s.machine_id, None);
    assert!(s.sessions.is_empty());
    assert_eq!(s.last_address, None);
}

#[test]
fn requests_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    // Alpha, the machine asked, answers discovery on a scratch loopback port.
    let alpha = Helper::start_network("alpha", &dir.path().join("alpha.toml"), None, None);
    let (udp, _responder) =
        spawn_responder_on(alpha.hub.clone(), "127.0.0.1:0".parse().unwrap()).unwrap();
    // November, alone, looks for machines only there.
    let looks = DiscoveryConfig {
        port: 0,
        targets: vec![udp],
        wait: Duration::from_millis(500),
    };
    let november = Helper::start_network(
        "november",
        &dir.path().join("november.toml"),
        None,
        Some(looks),
    );
    // Each machine's own window.
    let n = TestClient::new("november", november.addr, TOKEN);
    let a = TestClient::new("alpha", alpha.addr, TOKEN);
    wait_for(&n, 0, |s| connected(s) && s.network.is_some(), TIMEOUT);
    wait_for(&a, 0, |s| connected(s) && s.network.is_some(), TIMEOUT);

    let looked = n.client.discover(0);
    wait_for(&n, 0, |s| s.outcomes.contains_key(&looked), TIMEOUT);
    assert_eq!(n.client.take_outcome(0, looked), Some(Outcome::Done));
    let nearby = n.client.lock(0).nearby.clone().expect("the machines found");
    assert_eq!(nearby.len(), 1, "{nearby:?}");
    assert_eq!(nearby[0].name, "alpha");
    assert_eq!(
        nearby[0].address,
        format!("127.0.0.1:{}", alpha.addr.port())
    );

    let asked = n.client.ask_to_join(0, &nearby[0].address);
    wait_for(
        &n,
        0,
        |s| s.outcomes.contains_key(&asked) && matches!(s.join, Some(JoinProgress::Code { .. })),
        TIMEOUT,
    );
    assert_eq!(n.client.take_outcome(0, asked), Some(Outcome::Done));
    let Some(JoinProgress::Code { code, to }) = n.client.lock(0).join.clone() else {
        unreachable!()
    };
    assert_eq!(to, "alpha");
    wait_for(&a, 0, |s| !s.join_requests.is_empty(), TIMEOUT);
    let request = a.client.lock(0).join_requests[0].clone();
    assert_eq!(request.name, "november");
    assert_eq!(request.code, code, "the codes differ");

    let approved = a.client.approve_join(0, request.id);
    wait_for(&a, 0, |s| s.outcomes.contains_key(&approved), TIMEOUT);
    assert_eq!(a.client.take_outcome(0, approved), Some(Outcome::Done));
    n.client.confirm_join(0);
    wait_for(
        &n,
        0,
        |s| matches!(s.join, Some(JoinProgress::Joined { .. })),
        TIMEOUT,
    );
    assert_eq!(
        n.client.lock(0).join,
        Some(JoinProgress::Joined { members: 2 })
    );
    let two = |s: &MachineState| s.network.as_ref().is_some_and(|i| i.members.len() == 2);
    wait_for(&n, 0, two, TIMEOUT);
    wait_for(&a, 0, |s| two(s) && s.join_requests.is_empty(), TIMEOUT);
    assert!(n.client.lock(0).last_error.is_none());

    // November renames itself, then leaves again.
    let id = november.machine_id();
    let renamed = n.client.rename_machine(0, id, "nova");
    wait_for(&n, 0, |s| s.outcomes.contains_key(&renamed), TIMEOUT);
    assert_eq!(n.client.take_outcome(0, renamed), Some(Outcome::Done));
    let named = |s: &MachineState| {
        s.network
            .as_ref()
            .is_some_and(|i| i.members.iter().any(|m| m.id == id && m.name == "nova"))
    };
    wait_for(&n, 0, named, TIMEOUT);
    let reset = n.client.reset_network(0);
    wait_for(&n, 0, |s| s.outcomes.contains_key(&reset), TIMEOUT);
    assert_eq!(n.client.take_outcome(0, reset), Some(Outcome::Done));
    let alone = |s: &MachineState| s.network.as_ref().is_some_and(|i| i.members.len() == 1);
    wait_for(&n, 0, alone, TIMEOUT);
    assert!(connected(&n.client.lock(0)));
}

#[test]
fn update_machine_takes_effect_on_reconnect() {
    let named = |name: &str| HubConfig {
        hostname: name.into(),
        ..Default::default()
    };
    let one = Helper::start_with("127.0.0.1:0".parse().unwrap(), named("one"));
    let two = Helper::start_with("127.0.0.1:0".parse().unwrap(), named("two"));
    let c = TestClient::new("First", one.addr, TOKEN);
    wait_for(&c, 0, |s| hostname(s) == Some("one"), TIMEOUT);

    let dead = dead();
    c.client
        .update_machine(0, "Second".into(), vec![two.addr.to_string(), dead.clone()]);
    {
        let s = c.client.lock(0);
        assert_eq!(s.config.name, "Second");
        assert_eq!(s.config.address, two.addr.to_string());
        assert_eq!(s.config.addresses, [dead]);
        assert_eq!(s.config.token, TOKEN, "the token stays");
        assert_eq!(
            hostname(&s),
            Some("one"),
            "the connection stays until it ends"
        );
    }
    // The next attempt reads the new addresses: the old one, which worked, is no longer one.
    one.hub.disconnect_all();
    wait_for(&c, 0, |s| hostname(s) == Some("two"), TIMEOUT);
    assert_eq!(
        c.client.lock(0).last_address.as_deref(),
        Some(two.addr.to_string().as_str())
    );
}

#[test]
fn a_wrong_machine_at_an_address_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    // Beta and gamma, one network: gamma passes the key check too (the same private address
    // reaching another member, at home and at the office).
    let files = one_network(dir.path(), &["beta", "gamma"]);
    let beta = Helper::start_network("beta", &files[0].0, None, None);
    let gamma = Helper::start_network("gamma", &files[1].0, None, None);
    let key = beta.key();
    assert!(gamma.key() == key, "not one network");
    let (b, g) = (beta.addr.to_string(), gamma.addr.to_string());
    let c = TestClient::machines(vec![
        // Gamma's address first.
        member("Beta", &key, beta.machine_id(), &[&g, &b]),
        // Only gamma's.
        member("Beta too", &key, beta.machine_id(), &[&g]),
    ]);
    wait_for(&c, 0, connected, TIMEOUT);
    {
        let s = c.client.lock(0);
        assert_eq!(hostname(&s), Some("beta"));
        assert_eq!(s.machine_id, Some(beta.machine_id()));
        assert_eq!(s.last_address.as_deref(), Some(b.as_str()));
    }
    wait_for(&c, 1, |s| offline_because(s, "gamma"), TIMEOUT);
    let s = c.client.lock(1);
    assert_eq!(s.machine_id, None, "gamma's id recorded for beta");
    assert_eq!(s.last_address, None, "gamma's address recorded for beta");
    assert!(s.sessions.is_empty());
}

#[test]
fn a_dead_first_address_costs_no_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let alpha = Helper::start_network("alpha", &dir.path().join("alpha.toml"), None, None);
    let (_silent, hangs) = silent();
    let real = alpha.addr.to_string();
    let config = member("Alpha", &alpha.key(), alpha.machine_id(), &[&hangs, &real]);
    let started = Instant::now();
    let c = TestClient::machines(vec![config]);
    wait_for(&c, 0, connected, TIMEOUT);
    let took = started.elapsed();
    assert!(took < Duration::from_secs(1), "connected after {took:?}");
    assert_eq!(
        c.client.lock(0).last_address.as_deref(),
        Some(real.as_str())
    );
}

/// Home and the laptop, one network, linked: home knows only a dead address of the laptop, and
/// the laptop reaches home, so the only link is the one the laptop starts.
struct HomeAndLaptop {
    home: Helper,
    laptop: Helper,
    laptop_id: Uuid,
    _links: (tokio::task::JoinHandle<()>, tokio::task::JoinHandle<()>),
    _dir: tempfile::TempDir,
}

fn home_and_laptop() -> HomeAndLaptop {
    let dir = tempfile::tempdir().unwrap();
    let files = one_network(dir.path(), &["home", "laptop"]);
    let ((home_file, home_id), (laptop_file, laptop_id)) = (files[0].clone(), files[1].clone());
    let laptop_dead = dead();
    knows(&home_file, "home", laptop_id, "laptop", &[&laptop_dead]);
    let home = Helper::start_network("home", &home_file, None, None);
    knows(
        &laptop_file,
        "laptop",
        home_id,
        "home",
        &[&home.addr.to_string()],
    );
    let laptop = Helper::start_network("laptop", &laptop_file, Some(vec![laptop_dead]), None);
    let links = (home.link(), laptop.link());
    eventually("the laptop linked into home", WAIT, || {
        home.online().contains(&laptop_id) && laptop.online().contains(&home_id)
    });
    HomeAndLaptop {
        home,
        laptop,
        laptop_id,
        _links: links,
        _dir: dir,
    }
}

/// The laptop as a window on home sees it: at `addresses`, with home's background part to
/// relay it.
fn laptop_from_home(net: &HomeAndLaptop, addresses: &[&str]) -> MachineConfig {
    let mut config = member("Laptop", &net.home.key(), net.laptop_id, addresses);
    config.relay = Some(RelayVia {
        address: net.home.addr.to_string(),
        token: TOKEN.into(),
    });
    config
}

#[test]
fn terminal_file_local_session_can_correct_the_base_and_open_the_original() {
    use vilicus_client::download::{FileTarget, Progress};
    let helper = Helper::start();
    let c = TestClient::new("This PC", helper.addr, TOKEN);
    wait_for(&c, 0, connected, TIMEOUT);
    let launch = tempfile::tempdir().unwrap();
    let corrected = tempfile::tempdir().unwrap();
    let unused = launch.path().join("download destination");
    let file = corrected.path().join("empty.txt");
    std::fs::write(&file, []).unwrap();
    c.client.spawn(0, "", launch.path().to_str(), 80, 24);
    wait_for(&c, 0, |s| s.spawned.is_some(), TIMEOUT);
    let target = FileTarget {
        session: c.client.lock(0).spawned.unwrap(),
        path: "empty.txt".into(),
        project: None,
        task: None,
        local: true,
    };
    let job = c.client.download(0, target.clone(), Some(unused.clone()));
    eventually("missing path can be corrected", TIMEOUT, || {
        matches!(job.progress(), Progress::NeedsDirectory { .. })
    });
    job.retry_from(corrected.path().display().to_string());
    eventually("original file", TIMEOUT, || {
        job.progress() == Progress::Finished(file.clone())
    });
    assert!(!unused.exists());
    let remote = FileTarget {
        local: false,
        ..target
    };
    let refused = c.client.download(0, remote, Some(unused));
    eventually(
        "remote plaintext refused",
        TIMEOUT,
        || matches!(refused.progress(), Progress::Failed(ref e) if e.contains("encrypted")),
    );
}

#[test]
fn a_path_in_the_output_is_found_in_full_or_said_to_be_missing() {
    let helper = Helper::start();
    let c = TestClient::new("This PC", helper.addr, TOKEN);
    wait_for(&c, 0, connected, TIMEOUT);
    let launch = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    std::fs::create_dir(launch.path().join("src")).unwrap();
    let file = launch.path().join("src").join("main.rs");
    std::fs::write(&file, []).unwrap();
    let other = elsewhere.path().join("moved.rs");
    std::fs::write(&other, []).unwrap();
    c.client.spawn(0, "", launch.path().to_str(), 80, 24);
    wait_for(&c, 0, |s| s.spawned.is_some(), TIMEOUT);
    let session = c.client.lock(0).spawned.unwrap();
    // `folder` stands for the launch folder: the second place to look.
    let find = |path: &str, folder: &std::path::Path, local: bool| {
        let folder = folder.display().to_string();
        let mut lookup = c.client.find_path(0, session, path.into(), folder, local);
        let mut answer = None;
        eventually("an answer", TIMEOUT, || {
            answer = lookup.poll();
            answer.is_some()
        });
        answer.unwrap()
    };
    let full = file.display().to_string();
    assert_eq!(find("./src/main.rs", launch.path(), true), Ok(full.clone()));
    assert_eq!(find(&full, launch.path(), true), Ok(full));
    // Not in the session's folder now, but where it started.
    let moved = other.display().to_string();
    assert_eq!(find("moved.rs", elsewhere.path(), true), Ok(moved));
    // In neither: the session's folder is the one named.
    let missing = find("src/gone.rs", elsewhere.path(), true).unwrap_err();
    let gone = launch.path().join("src").join("gone.rs");
    assert!(
        missing.starts_with(&gone.display().to_string()),
        "{missing}"
    );
    // Another computer without the network key is never asked.
    let refused = find("src/main.rs", launch.path(), false).unwrap_err();
    assert!(refused.contains("network"), "{refused}");
}

#[test]
fn terminal_file_direct_cancellation_and_changed_source_discard_partial_files() {
    use vilicus_client::download::{FileTarget, Progress};
    let files = tempfile::tempdir().unwrap();
    let dest = tempfile::tempdir().unwrap();
    let alpha = Helper::start_network("alpha", &files.path().join("alpha.toml"), None, None);
    let config = member(
        "Alpha",
        &alpha.key(),
        alpha.machine_id(),
        &[&alpha.addr.to_string()],
    );
    let c = TestClient::machines(vec![config]);
    wait_for(&c, 0, connected, TIMEOUT);
    c.client.spawn(0, "", files.path().to_str(), 80, 24);
    wait_for(&c, 0, |s| s.spawned.is_some(), TIMEOUT);
    let session = c.client.lock(0).spawned.unwrap();
    let source = files.path().join("large.pdf");
    std::fs::File::create(&source)
        .unwrap()
        .set_len(64 * 1024 * 1024)
        .unwrap();
    let mut target = FileTarget {
        session,
        path: source.to_str().unwrap().into(),
        project: None,
        task: None,
        local: false,
    };
    let folder = dest.path().join("Vilicus/Other sessions/Unnamed session");
    let job = c
        .client
        .download(0, target.clone(), Some(dest.path().into()));
    eventually("partial file", TIMEOUT, || {
        assert!(!matches!(
            job.progress(),
            Progress::Failed(_) | Progress::Finished(_)
        ));
        folder.read_dir().is_ok_and(|mut d| d.next().is_some())
    });
    drop(job);
    eventually("cancel cleaned the partial file", TIMEOUT, || {
        folder.read_dir().unwrap().next().is_none()
    });

    target.path = "large.pdf".into();
    let job = c.client.download(0, target, Some(dest.path().into()));
    eventually("automatic relative transfer started", TIMEOUT, || {
        matches!(job.progress(), Progress::Receiving { .. })
    });
    std::fs::write(&source, b"truncated during transfer").unwrap();
    eventually("truncated source refused", TIMEOUT, || {
        matches!(job.progress(), Progress::Failed(_))
    });
    assert!(folder.read_dir().unwrap().next().is_none());
}

#[test]
fn terminal_file_download_through_a_relay_preserves_bytes_and_task_folder() {
    use vilicus_client::download::{FileTarget, Progress};
    let net = home_and_laptop();
    let c = TestClient::machines(vec![
        machine("Home", net.home.addr, TOKEN),
        laptop_from_home(&net, &[&dead()]),
    ]);
    wait_for(&c, 1, connected, TIMEOUT);
    let source = tempfile::tempdir().unwrap();
    let dest = tempfile::tempdir().unwrap();
    let data: Vec<u8> = (0..100_000).map(|i| (i % 251) as u8).collect();
    let brand = source.path().join("brand");
    std::fs::create_dir(&brand).unwrap();
    let archive = brand.join("test report.zip");
    std::fs::write(&archive, &data).unwrap();
    c.client.spawn(1, "", source.path().to_str(), 80, 24);
    wait_for(&c, 1, |s| s.spawned.is_some(), TIMEOUT);
    let session = c.client.lock(1).spawned.unwrap();
    let drive_path = format!("/{}", archive.to_str().unwrap().replace('\\', "/"));
    for (path, name) in [
        ("brand/test report.zip", "test report.zip"),
        (drive_path.as_str(), "test report (1).zip"),
    ] {
        let target = FileTarget {
            session,
            path: path.into(),
            project: Some("Atlas".into()),
            task: Some("Release".into()),
            local: false,
        };
        let job = c.client.download(1, target, Some(dest.path().into()));
        eventually("completed download", TIMEOUT, || match job.progress() {
            Progress::Failed(e) => panic!("{e}"),
            Progress::NeedsDirectory { error, .. } => panic!("{error}"),
            Progress::Finished(path) => {
                assert_eq!(path, dest.path().join("Vilicus/Atlas/Release").join(name));
                assert_eq!(std::fs::read(path).unwrap(), data);
                true
            }
            _ => false,
        });
    }
    // The path copied is the one on the laptop.
    let folder = source.path().display().to_string();
    let path = "brand/test report.zip".to_owned();
    let mut lookup = c.client.find_path(1, session, path, folder, false);
    let mut found = None;
    eventually("the path on the laptop", TIMEOUT, || {
        found = lookup.poll();
        found.is_some()
    });
    assert_eq!(found, Some(Ok(archive.display().to_string())));
}

/// An upload's end: the paths, or why it failed after which paths.
fn uploaded(job: &vilicus_client::upload::Upload) -> Result<Vec<String>, (String, Vec<String>)> {
    use vilicus_client::upload::Stage;
    let mut end = None;
    eventually("the upload's end", TIMEOUT, || {
        let progress = job.progress();
        end = match progress.stage {
            Stage::Finished => Some(Ok(progress.stored)),
            Stage::Failed(reason) => Some(Err((reason, progress.stored))),
            _ => None,
        };
        end.is_some()
    });
    end.unwrap()
}

/// Files dropped on a session of the laptop, which is reached through a relay: into the
/// project's folder there.
#[test]
fn terminal_file_upload_through_a_relay_goes_to_the_projects_folder() {
    let net = home_and_laptop();
    let c = TestClient::machines(vec![
        machine("Home", net.home.addr, TOKEN),
        laptop_from_home(&net, &[&dead()]),
    ]);
    wait_for(&c, 1, connected, TIMEOUT);
    let project = tempfile::tempdir().unwrap();
    let folder = project.path().to_str().unwrap();
    let atlas = vilicus_protocol::ProjectInfo {
        name: "Atlas".into(),
        color: "#7C6CF2".into(),
        folder: folder.into(),
        direnv: false,
        description: String::new(),
    };
    c.client.set_project(1, atlas, None, false);
    wait_for(&c, 1, |s| !s.projects.is_empty(), TIMEOUT);
    let new = NewSession {
        project: "atlas",
        task: "Fix login",
        cols: 80,
        rows: 24,
        without_direnv: false,
    };
    c.client.spawn_task(1, new, "");
    wait_for(&c, 1, |s| s.spawned.is_some(), TIMEOUT);
    let session = c.client.lock(1).spawned.unwrap();
    let here = tempfile::tempdir().unwrap();
    let data: Vec<u8> = (0..700_000).map(|i| (i % 251) as u8).collect();
    let (report, empty) = (here.path().join("a report.pdf"), here.path().join("empty"));
    std::fs::write(&report, &data).unwrap();
    std::fs::write(&empty, []).unwrap();
    let there = project.path().join("upload").join("Fix login");
    let at = |name: &str| there.join(name).display().to_string();
    let files = vec![report.clone(), empty];
    let first = uploaded(&c.client.upload(1, session, files));
    assert_eq!(first, Ok(vec![at("a report.pdf"), at("empty")]));
    // A second one of that name replaces nothing.
    std::fs::write(&report, b"new").unwrap();
    let again = uploaded(&c.client.upload(1, session, vec![report]));
    assert_eq!(again, Ok(vec![at("a report (1).pdf")]));
    assert_eq!(std::fs::read(at("a report.pdf")).unwrap(), data);
    assert_eq!(std::fs::read(at("a report (1).pdf")).unwrap(), b"new");
    assert_eq!(std::fs::read(at("empty")).unwrap(), b"");
}

#[test]
fn terminal_file_upload_cancelled_or_refused_leaves_nothing_behind() {
    use vilicus_client::upload::Stage;
    let dir = tempfile::tempdir().unwrap();
    let alpha = Helper::start_network("alpha", &dir.path().join("alpha.toml"), None, None);
    let address = alpha.addr.to_string();
    let config = member("Alpha", &alpha.key(), alpha.machine_id(), &[&address]);
    let c = TestClient::machines(vec![config, machine("Token only", alpha.addr, TOKEN)]);
    wait_for(&c, 0, connected, TIMEOUT);
    // Without a project the session's own folder is used.
    let folder = tempfile::tempdir().unwrap();
    c.client.spawn(0, "", folder.path().to_str(), 80, 24);
    wait_for(&c, 0, |s| s.spawned.is_some(), TIMEOUT);
    let session = c.client.lock(0).spawned.unwrap();
    let here = tempfile::tempdir().unwrap();
    let small = here.path().join("small.txt");
    std::fs::write(&small, b"small").unwrap();

    // A folder among the files: nothing is sent, not even the file before it.
    let with_folder = vec![small.clone(), here.path().to_owned()];
    let (reason, stored) = uploaded(&c.client.upload(0, session, with_folder)).unwrap_err();
    assert!(reason.contains("is a folder"), "{reason}");
    assert!(stored.is_empty());
    // Without the network key the file never leaves this computer.
    let (reason, _) = uploaded(&c.client.upload(1, session, vec![small.clone()])).unwrap_err();
    assert!(reason.contains("Join the machine network"), "{reason}");
    let (reason, _) =
        uploaded(&c.client.upload(0, Uuid::new_v4(), vec![small.clone()])).unwrap_err();
    assert!(reason.contains("no longer available"), "{reason}");
    assert!(folder.path().read_dir().unwrap().next().is_none());

    let large = here.path().join("large.bin");
    let file = std::fs::File::create(&large).unwrap();
    file.set_len(512 * 1024 * 1024).unwrap();
    let there = folder.path().join("upload").join("Unnamed session");
    let count = || there.read_dir().map_or(0, Iterator::count);
    let job = c.client.upload(0, session, vec![small, large]);
    eventually("the second file on its way", TIMEOUT, || {
        let progress = job.progress();
        assert!(
            !matches!(progress.stage, Stage::Failed(_) | Stage::Finished),
            "{progress:?}"
        );
        // The first file, the ignore file and the partial one.
        progress.stored.len() == 1 && count() == 3
    });
    drop(job);
    eventually("the partial file is gone", TIMEOUT, || count() == 2);
    assert_eq!(std::fs::read(there.join("small.txt")).unwrap(), b"small");
}

#[test]
fn an_unreachable_member_is_reached_through_the_local_relay() {
    let net = home_and_laptop();
    let (home, laptop, laptop_id) = (&net.home, &net.laptop, net.laptop_id);
    // A window on home: home itself over loopback, and the laptop, whose addresses are dead
    // here (one refuses, one hangs).
    let (_silent, hangs) = silent();
    let config = laptop_from_home(&net, &[&dead(), &hangs]);
    let started = Instant::now();
    let c = TestClient::machines(vec![machine("Home PC", home.addr, TOKEN), config]);
    wait_for(&c, 1, connected, RELAY_AFTER + Duration::from_secs(3));
    let took = started.elapsed();
    assert!(
        took >= RELAY_AFTER,
        "relayed after {took:?}, while an address still could answer"
    );
    {
        let s = c.client.lock(1);
        assert_eq!(hostname(&s), Some("laptop"));
        assert_eq!(s.machine_id, Some(laptop_id));
        assert_eq!(s.via.as_deref(), Some("Home PC"));
        assert_eq!(s.last_address, None, "a relay is no address");
    }
    runs(&c, 1, "vilicus-relayed");
    let id = c.client.lock(1).spawned.unwrap();
    assert!(
        laptop.hub.list().iter().any(|s| s.id == id),
        "the session didn't start on the laptop"
    );
    // Home itself is reached directly.
    wait_for(&c, 0, connected, TIMEOUT);
    assert_eq!(c.client.lock(0).via, None);
}

/// A fake member on a scratch loopback port of `rt`: it runs the member handshake with `key`,
/// answers a window's `auth` with a sealed `auth_ok` for machine `id`, then sends a frame that
/// doesn't open and keeps the connection open.
fn garbling_member(rt: &Runtime, key: NetworkKey, id: Uuid) -> String {
    let listener = rt.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    rt.spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let key = key.clone();
            tokio::spawn(async move {
                let Ok(mut ws) = accept_async(tcp).await else {
                    return;
                };
                let Some(Ok(Message::Binary(first))) = ws.next().await else {
                    return;
                };
                let Ok(session) = respond(&mut ws, &first, Mode::Member(&key)).await else {
                    return;
                };
                let (mut sealer, mut opener) = session.into_halves();
                // The window's auth.
                loop {
                    match ws.next().await {
                        Some(Ok(Message::Binary(frame))) => {
                            if let Ok(Some(_)) = opener.open(&frame) {
                                break;
                            }
                        }
                        Some(Ok(_)) => {}
                        _ => return,
                    }
                }
                let ok = ServerMsg::AuthOk {
                    hostname: "garbler".into(),
                    helper_version: "0.1.0".into(),
                    protocol: PROTOCOL_VERSION,
                    desktop: DesktopState::Active,
                    features: vec![FEATURE_NETWORK.into()],
                    build: None,
                    published: false,
                    arch: None,
                    exe: None,
                    failed_update: None,
                    machine_id: Some(id),
                };
                for frame in sealer.seal(&ok.to_json()).unwrap() {
                    if ws.send(frame).await.is_err() {
                        return;
                    }
                }
                let _ = ws.send(Message::Binary(vec![0x42; 48].into())).await;
                while let Some(Ok(_)) = ws.next().await {}
            });
        }
    });
    addr
}

#[test]
fn a_garbled_frame_ends_only_its_connection() {
    let rt = runtime();
    let key = NetworkKey::generate();
    let id = Uuid::from_u128(0x5eed);
    let garbler = garbling_member(&rt, key.clone(), id);
    let helper = Helper::start();
    let c = TestClient::machines(vec![
        member("Garbled", &key, id, &[&garbler]),
        machine("Fine", helper.addr, TOKEN),
    ]);
    wait_for(&c, 1, connected, TIMEOUT);
    wait_for(&c, 0, |s| offline_because(s, "decrypt"), TIMEOUT);
    // The other machine's connection goes on as if nothing happened.
    assert!(connected(&c.client.lock(1)));
    runs(&c, 1, "vilicus-unaffected");
}
