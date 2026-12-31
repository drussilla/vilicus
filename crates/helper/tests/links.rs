//! Links between background parts: members reach each other at the addresses they were seen
//! at (in parallel, checking whom they reached), keep one link per pair, and keep their member
//! lists, addresses and linked lists in sync. Several in-process background parts on scratch
//! loopback ports and scratch files; "dead" addresses are closed loopback ports.

#![cfg(windows)]

#[allow(dead_code)] // each test file uses only part of it
mod common;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use common::*;
use futures_util::{SinkExt, StreamExt};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinHandle,
    time::{Instant, sleep},
};
use tokio_tungstenite::{accept_async, tungstenite::Message};
use vilicus_helper::{
    HubConfig, links,
    network::{Member, NetworkConfig, NetworkState, load_or_create, save},
    serve,
    shell::default_shell,
};
use vilicus_protocol::{
    ClientMsg, FEATURE_NETWORK, FeedAuthor, FeedKind, MemberInfo, NeedsYouNote, NewEntry, PeerMsg,
    ServerMsg, Uuid,
};
use vilicus_secure::{Mode, NetworkKey, respond};

/// For waits the brief gives no time for: generous, so a busy machine doesn't fail them.
const WAIT: Duration = Duration::from_secs(20);

/// One background part under test.
struct Node {
    hub: TestHub,
    id: Uuid,
    server: JoinHandle<anyhow::Result<()>>,
    links: Option<JoinHandle<()>>,
}

impl Node {
    /// Starts its links: outgoing attempts and the own-address poll.
    fn link(&mut self) {
        self.links = Some(links::spawn(Arc::clone(&self.hub)));
    }

    /// Stops it as a quit would: no more links, no more connections.
    async fn stop(&mut self) {
        if let Some(links) = self.links.take() {
            links.abort();
            let _ = links.await;
        }
        self.server.abort();
        self.hub.disconnect_all();
        let hub = Arc::clone(&self.hub);
        eventually("the stopped part has no links", WAIT, || {
            hub.test_links().is_empty()
        })
        .await;
    }

    fn online(&self) -> Vec<Uuid> {
        self.hub.network_info(false).unwrap().online
    }

    fn state(&self) -> NetworkState {
        self.hub.test_network_state().unwrap()
    }

    /// Its record of member `id`.
    fn record(&self, id: Uuid) -> Option<Member> {
        self.state().members.into_iter().find(|m| m.id == id)
    }

    /// The addresses it has for member `id`, newest first.
    fn addresses(&self, id: Uuid) -> Vec<String> {
        self.record(id)
            .map(|m| m.addresses.into_iter().map(|s| s.addr).collect())
            .unwrap_or_default()
    }

    /// Whether it has exactly one link to `peer`, started by `initiator`.
    fn one_link(&self, peer: Uuid, initiator: Uuid) -> bool {
        self.hub.test_links() == [(peer, initiator)]
    }
}

/// Membership files in `dir` for `names`, one per machine, all of one network (the first's id
/// and key); each lists only itself so far. The files and the machine ids, in order.
fn network(dir: &Path, names: &[&str]) -> Vec<(PathBuf, Uuid)> {
    let arch = vilicus_build::Arch::current().as_str();
    let mut first: Option<NetworkState> = None;
    let mut out = Vec::new();
    for name in names {
        let file = dir.join(format!("{name}.toml"));
        let mut state = load_or_create(&file, name, arch).unwrap();
        match &first {
            Some(first) => {
                state.network_id = first.network_id;
                state.key = first.key.clone();
                save(&file, &state).unwrap();
            }
            None => first = Some(state.clone()),
        }
        out.push((file, state.machine_id));
    }
    out
}

/// Writes into `owner`'s file (its machine is named `owner_name`) that member `id`, named
/// `name`, was seen at `addresses` (newest first) at time `at`.
fn knows(owner: &Path, owner_name: &str, id: Uuid, name: &str, addresses: &[&str], at: u64) {
    let arch = vilicus_build::Arch::current().as_str();
    let mut state = load_or_create(owner, owner_name, arch).unwrap();
    state.merge_at(
        &[MemberInfo {
            id,
            name: name.into(),
            arch: None,
            addresses: addresses.iter().map(|a| a.to_string()).collect(),
            rev: 1,
        }],
        at,
    );
    save(owner, &state).unwrap();
}

/// Gives the machine of `file` (named `name`) the id `id`, for tests that need one machine's id
/// below another's. Call it before anything else is written into the file.
fn set_id(file: &Path, name: &str, id: Uuid) {
    let arch = vilicus_build::Arch::current().as_str();
    let mut state = load_or_create(file, name, arch).unwrap();
    let old = state.machine_id;
    state.machine_id = id;
    for m in &mut state.members {
        if m.id == old {
            m.id = id;
        }
    }
    save(file, &state).unwrap();
}

/// Two fresh ids, the lower first.
fn two_ids() -> (Uuid, Uuid) {
    let (x, y) = (Uuid::new_v4(), Uuid::new_v4());
    (x.min(y), x.max(y))
}

/// A TCP relay from a scratch loopback address to `target`. Stalling it cuts every connection
/// through it the way a laptop going to sleep does: the target's side is closed, the other side
/// stays open and is never answered again.
struct Proxy {
    addr: String,
    stall: watch::Sender<bool>,
}

async fn proxy(target: String) -> Proxy {
    let (listener, addr) = listener().await;
    let (stall, stalled) = watch::channel(false);
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let target = target.clone();
            let mut stalled = stalled.clone();
            tokio::spawn(async move {
                let Ok(mut server) = TcpStream::connect(&target).await else {
                    return;
                };
                tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut client, &mut server) => return,
                    _ = stalled.wait_for(|stall| *stall) => {}
                }
                drop(server);
                let _held = client;
                std::future::pending::<()>().await;
            });
        }
    });
    Proxy { addr, stall }
}

/// A stand-in for member `id` at a scratch loopback address: it takes links with `key`,
/// answers the hello as `id` (listing nobody), and then only reads, so it answers pings and
/// keeps the link open.
async fn stand_in(id: Uuid, network_id: Uuid, key: NetworkKey) -> String {
    let (listener, addr) = listener().await;
    tokio::spawn(async move {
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
                // Its hello first.
                loop {
                    match ws.next().await {
                        Some(Ok(Message::Binary(frame))) => match opener.open(&frame) {
                            Ok(Some(_)) => break,
                            Ok(None) => {}
                            Err(_) => return,
                        },
                        Some(Ok(_)) => {}
                        _ => return,
                    }
                }
                let hello = PeerMsg::Hello {
                    machine_id: id,
                    network_id,
                    members: vec![],
                };
                for frame in sealer.seal(&hello.to_json()).unwrap() {
                    if ws.feed(frame).await.is_err() {
                        return;
                    }
                }
                if ws.flush().await.is_err() {
                    return;
                }
                // Reading answers pings.
                while let Some(Ok(_)) = ws.next().await {}
            });
        }
    });
    addr
}

/// A listener on a scratch loopback port.
async fn listener() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    (listener, addr)
}

/// A loopback address nothing listens on.
fn dead() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().to_string()
}

/// A loopback address that accepts connections and never says a word; it lives as long as
/// the returned task.
async fn silent() -> (String, JoinHandle<()>) {
    let (listener, addr) = listener().await;
    let task = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });
    (addr, task)
}

/// Starts the background part `name` on `listener`, its membership in `file`, its own
/// addresses forced to `own` (what it tells others). Its links don't run yet (`Node::link`).
async fn start(name: &str, file: &Path, listener: TcpListener, own: &[&str]) -> Node {
    let port = listener.local_addr().unwrap().port();
    let hub = TestHub::new(HubConfig {
        token: TOKEN.into(),
        hostname: name.into(),
        shell: default_shell(),
        network: Some(NetworkConfig {
            discovery: None,
            addresses: Some(own.iter().map(|a| a.to_string()).collect()),
            ..NetworkConfig::new(file.to_owned(), port)
        }),
        ..Default::default()
    });
    let server = tokio::spawn(serve(listener, Arc::clone(&hub)));
    let id = hub.test_network_state().unwrap().machine_id;
    Node {
        hub,
        id,
        server,
        links: None,
    }
}

/// Waits until `check` holds, failing the test after `within`.
async fn eventually(what: &str, within: Duration, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + within;
    while !check() {
        assert!(Instant::now() < deadline, "{what}: not within {within:?}");
        sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_members_link_and_share_their_lists() {
    let dir = tempfile::tempdir().unwrap();
    let files = network(dir.path(), &["alpha", "beta"]);
    let ((la, aa), (lb, ab)) = (listener().await, listener().await);
    knows(&files[0].0, "alpha", files[1].1, "beta", &[&ab], 1);
    knows(&files[1].0, "beta", files[0].1, "alpha", &[&aa], 1);
    let mut a = start("alpha", &files[0].0, la, &[&aa]).await;
    let mut b = start("beta", &files[1].0, lb, &[&ab]).await;
    a.link();
    b.link();
    eventually("each online at the other", Duration::from_secs(5), || {
        a.online().contains(&b.id) && b.online().contains(&a.id)
    })
    .await;

    // A's own addresses change (as when its network changes): B learns them over the link.
    let extra = dead();
    a.hub
        .test_set_own_addresses(vec![aa.clone(), extra.clone()]);
    eventually("A's new address in B's list", WAIT, || {
        b.addresses(a.id).contains(&extra)
    })
    .await;
    assert!(b.online().contains(&a.id), "the link went down");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_member_learned_from_one_member_gets_linked() {
    let dir = tempfile::tempdir().unwrap();
    let files = network(dir.path(), &["alpha", "beta", "gamma"]);
    let (a_id, b_id, c_id) = (files[0].1, files[1].1, files[2].1);
    let ((la, aa), (lb, _), (lc, ac)) = (listener().await, listener().await, listener().await);
    // Nobody can reach B: every link of B is B's own doing.
    let b_dead = dead();
    knows(&files[0].0, "alpha", b_id, "beta", &[&b_dead], 1);
    knows(&files[0].0, "alpha", c_id, "gamma", &[&ac], 1);
    knows(&files[1].0, "beta", a_id, "alpha", &[&aa], 1);
    knows(&files[2].0, "gamma", a_id, "alpha", &[&aa], 1);
    let mut a = start("alpha", &files[0].0, la, &[&aa]).await;
    let mut b = start("beta", &files[1].0, lb, &[&b_dead]).await;
    let mut c = start("gamma", &files[2].0, lc, &[&ac]).await;
    assert!(b.record(c_id).is_none(), "B knows C from the start");
    a.link();
    b.link();
    c.link();
    eventually("B and C linked", WAIT, || {
        b.online().contains(&c_id) && c.online().contains(&b_id)
    })
    .await;
    assert!(b.record(c_id).is_some(), "B linked to C without knowing it");
    assert!(
        b.hub.test_links().contains(&(c_id, b_id)),
        "B didn't start the link to C: {:?}",
        b.hub.test_links()
    );
    assert!(c.record(b_id).is_some(), "C never learned B");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_that_moved_is_found_again() {
    let dir = tempfile::tempdir().unwrap();
    let files = network(dir.path(), &["alpha", "beta", "gamma"]);
    let (a_id, b_id, c_id) = (files[0].1, files[1].1, files[2].1);
    let ((la, _), (lb, b_old), (lc, ac)) = (listener().await, listener().await, listener().await);
    // Nobody can reach A: every link of A is A's own doing.
    let a_dead = dead();
    knows(&files[0].0, "alpha", b_id, "beta", &[&b_old], 1);
    knows(&files[0].0, "alpha", c_id, "gamma", &[&ac], 1);
    knows(&files[1].0, "beta", a_id, "alpha", &[&a_dead], 1);
    knows(&files[1].0, "beta", c_id, "gamma", &[&ac], 1);
    knows(&files[2].0, "gamma", a_id, "alpha", &[&a_dead], 1);
    knows(&files[2].0, "gamma", b_id, "beta", &[&b_old], 1);
    let mut a = start("alpha", &files[0].0, la, &[&a_dead]).await;
    let mut b = start("beta", &files[1].0, lb, &[&b_old]).await;
    let mut c = start("gamma", &files[2].0, lc, &[&ac]).await;
    a.link();
    b.link();
    c.link();
    eventually("A linked to B and C", WAIT, || {
        a.online().contains(&b_id) && a.online().contains(&c_id)
    })
    .await;
    assert!(a.hub.test_links().contains(&(b_id, a_id)));

    // B goes away, and comes back elsewhere: its old address is dead now.
    b.stop().await;
    eventually("A sees B gone", WAIT, || !a.online().contains(&b_id)).await;
    let (lb, b_new) = listener().await;
    let mut b = start("beta", &files[1].0, lb, &[&b_new]).await;
    assert_eq!(b.id, b_id);
    b.link();
    // B can't reach A; A learns B's new address from C and connects to it there.
    eventually("A reaches B at its new address", WAIT, || {
        a.hub.test_links().contains(&(b_id, a_id))
    })
    .await;
    let seen = a.addresses(b_id);
    assert_eq!(seen.first(), Some(&b_new), "{seen:?}");
    assert!(
        seen.contains(&b_old),
        "the old address was dropped: {seen:?}"
    );
    assert!(b.online().contains(&a_id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_one_link_per_pair() {
    let dir = tempfile::tempdir().unwrap();
    let files = network(dir.path(), &["alpha", "beta"]);
    let ((la, aa), (lb, ab)) = (listener().await, listener().await);
    knows(&files[0].0, "alpha", files[1].1, "beta", &[&ab], 1);
    knows(&files[1].0, "beta", files[0].1, "alpha", &[&aa], 1);
    let mut a = start("alpha", &files[0].0, la, &[&aa]).await;
    let mut b = start("beta", &files[1].0, lb, &[&ab]).await;
    a.link();
    b.link();
    eventually("linked", WAIT, || {
        a.online().contains(&b.id) && b.online().contains(&a.id)
    })
    .await;

    // Both sides connect once more, whatever is up already.
    let to_b = links::test_connect(Arc::clone(&a.hub), b.id, ab.clone());
    let to_a = links::test_connect(Arc::clone(&b.hub), a.id, aa.clone());
    assert!(to_b.await.unwrap(), "A's extra connection failed");
    assert!(to_a.await.unwrap(), "B's extra connection failed");

    // The link the lower machine id started stays, on both sides.
    let lower = a.id.min(b.id);
    eventually("one link per side", WAIT, || {
        a.one_link(b.id, lower) && b.one_link(a.id, lower)
    })
    .await;
    sleep(Duration::from_secs(1)).await;
    assert!(
        a.one_link(b.id, lower) && b.one_link(a.id, lower),
        "A: {:?}, B: {:?}",
        a.hub.test_links(),
        b.hub.test_links()
    );
    assert!(a.online().contains(&b.id) && b.online().contains(&a.id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrong_network_hello_is_refused() {
    let (addr, hub, _dir) = start_network("guard").await;
    let key = hub_key(&hub);
    let state = hub.test_network_state().unwrap();
    let stranger = Uuid::new_v4();
    let member = MemberInfo {
        id: stranger,
        name: "stranger".into(),
        arch: None,
        addresses: vec![dead()],
        rev: 1,
    };

    // Another network's id: no answer, nothing recorded.
    let mut ws = open_secure(addr, &key).await.unwrap();
    let other = PeerMsg::Hello {
        machine_id: stranger,
        network_id: Uuid::new_v4(),
        members: vec![member.clone()],
    };
    ws.send_text(&other.to_json()).await;
    let answer = ws.next_opened(TIMEOUT).await;
    assert!(matches!(answer, Opened::Ended), "{answer:?}");
    let after = hub.test_network_state().unwrap();
    assert!(after.members.iter().all(|m| m.id != stranger));
    assert!(!hub.network_info(false).unwrap().online.contains(&stranger));

    // The same hello with this network's id is a link: answered with the hub's own hello.
    let mut ws = open_secure(addr, &key).await.unwrap();
    let ours = PeerMsg::Hello {
        machine_id: stranger,
        network_id: state.network_id,
        members: vec![member],
    };
    ws.send_text(&ours.to_json()).await;
    match ws.next_opened(TIMEOUT).await {
        Opened::Text(text) => match PeerMsg::from_json(&text).unwrap() {
            PeerMsg::Hello {
                machine_id,
                network_id,
                ..
            } => {
                assert_eq!(machine_id, state.machine_id);
                assert_eq!(network_id, state.network_id);
            }
            other => panic!("expected hello, got {other:?}"),
        },
        other => panic!("expected hello, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_that_leaves_is_dropped() {
    let (addr, hub, _dir) = start_network("host").await;
    let key = hub_key(&hub);
    let network_id = hub.test_network_state().unwrap().network_id;
    let leaver = Uuid::new_v4();
    let mut ws = open_secure(addr, &key).await.unwrap();
    let hello = PeerMsg::Hello {
        machine_id: leaver,
        network_id,
        members: vec![MemberInfo {
            id: leaver,
            name: "leaver".into(),
            arch: None,
            addresses: vec![dead()],
            rev: 1,
        }],
    };
    ws.send_text(&hello.to_json()).await;
    assert!(matches!(ws.next_opened(TIMEOUT).await, Opened::Text(_)));
    let has_leaver = || {
        hub.test_network_state()
            .unwrap()
            .members
            .iter()
            .any(|m| m.id == leaver)
    };
    eventually("the member is listed and online", WAIT, || {
        has_leaver() && hub.online_members().contains(&leaver)
    })
    .await;
    // The leaving of a machine that isn't listed removes nobody, and the link stays.
    let other = PeerMsg::Leaving {
        id: Uuid::new_v4(),
        rev: 1,
    };
    ws.send_text(&other.to_json()).await;
    ws.send_text(&PeerMsg::Leaving { id: leaver, rev: 1 }.to_json())
        .await;
    eventually("the member is dropped", WAIT, || {
        !has_leaver() && !hub.online_members().contains(&leaver)
    })
    .await;
    assert_eq!(hub.test_network_state().unwrap().members.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_address_that_reaches_another_member_is_not_used() {
    let dir = tempfile::tempdir().unwrap();
    let files = network(dir.path(), &["alpha", "beta", "gamma"]);
    let (a_id, b_id, c_id) = (files[0].1, files[1].1, files[2].1);
    let ((la, _), (lb, ab), (lc, ac)) = (listener().await, listener().await, listener().await);
    // In A's list, B's newest address is C's (another site's same private address).
    knows(&files[0].0, "alpha", b_id, "beta", &[&ac, &ab], 1000);
    knows(&files[0].0, "alpha", c_id, "gamma", &[&ac], 1000);
    let a_dead = dead();
    knows(&files[1].0, "beta", a_id, "alpha", &[&a_dead], 1000);
    knows(&files[2].0, "gamma", a_id, "alpha", &[&a_dead], 1000);
    let mut a = start("alpha", &files[0].0, la, &[&a_dead]).await;
    // B and C only answer.
    let b = start("beta", &files[1].0, lb, &[&ab]).await;
    let c = start("gamma", &files[2].0, lc, &[&ac]).await;
    a.link();
    eventually("A linked to B and C", WAIT, || {
        let links = a.hub.test_links();
        links.contains(&(b_id, a_id)) && links.contains(&(c_id, a_id))
    })
    .await;
    assert!(b.online().contains(&a_id) && c.online().contains(&a_id));
    // B's real address is the one that worked (recorded once B kept the link); C's was never
    // recorded for B.
    eventually("B's address recorded as working", WAIT, || {
        a.record(b_id).unwrap().addresses[0].addr == ab
    })
    .await;
    let record = a.record(b_id).unwrap();
    assert!(record.last_seen > 0, "{record:?}");
    for seen in &record.addresses {
        if seen.addr == ac {
            assert_eq!(seen.at, 1000, "C's address recorded for B: {seen:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_try_given_up_after_its_hello_does_not_cost_the_link() {
    let dir = tempfile::tempdir().unwrap();
    let files = network(dir.path(), &["alpha", "beta"]);
    // A's id is below B's: a link A starts would replace one B started.
    let (a_id, b_id) = two_ids();
    set_id(&files[0].0, "alpha", a_id);
    set_id(&files[1].0, "beta", b_id);
    let ((la, aa), (lb, ab)) = (listener().await, listener().await);
    // Only B reaches A: the link is B's.
    knows(&files[0].0, "alpha", b_id, "beta", &[&dead()], 1);
    knows(&files[1].0, "beta", a_id, "alpha", &[&aa], 1);
    let mut a = start("alpha", &files[0].0, la, &[&aa]).await;
    let mut b = start("beta", &files[1].0, lb, &[&ab]).await;
    a.link();
    b.link();
    eventually("B linked to A", WAIT, || {
        a.one_link(b_id, b_id) && b.one_link(a_id, b_id)
    })
    .await;
    // A try of A's reaches B and is given up right after the hellos, as A's attempt loop
    // gives one up when B's link comes up meanwhile (the flap behind a flaky link test).
    let key = hub_key(&b.hub);
    let network_id = b.state().network_id;
    let mut try_of_a = open_secure(ab.parse().unwrap(), &key).await.unwrap();
    let hello = PeerMsg::Hello {
        machine_id: a_id,
        network_id,
        members: vec![],
    };
    try_of_a.send_text(&hello.to_json()).await;
    assert!(matches!(try_of_a.next_opened(WAIT).await, Opened::Text(_)));
    drop(try_of_a);
    // B's link stays, on both sides, all along.
    let until = Instant::now() + Duration::from_secs(3);
    while Instant::now() < until {
        assert!(
            a.one_link(b_id, b_id) && b.hub.test_links().contains(&(a_id, b_id)),
            "the A–B link changed: A {:?}, B {:?}",
            a.hub.test_links(),
            b.hub.test_links()
        );
        sleep(Duration::from_millis(20)).await;
    }
    assert!(b.one_link(a_id, b_id), "{:?}", b.hub.test_links());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_try_that_reaches_a_linked_member_leaves_its_link_alone() {
    let dir = tempfile::tempdir().unwrap();
    let files = network(dir.path(), &["alpha", "beta", "gamma"]);
    // A's id is below C's: of links from both sides, the one A starts would stay.
    let (a_id, c_id) = two_ids();
    set_id(&files[0].0, "alpha", a_id);
    set_id(&files[2].0, "gamma", c_id);
    let b_id = files[1].1;
    let ((la, aa), (lc, ac)) = (listener().await, listener().await);
    // B isn't running, and A's only address for it is C's (another site's same private
    // address). A can't reach C itself: the A–C link is C's doing.
    knows(&files[0].0, "alpha", b_id, "beta", &[&ac], 1);
    knows(&files[0].0, "alpha", c_id, "gamma", &[&dead()], 1);
    knows(&files[2].0, "gamma", a_id, "alpha", &[&aa], 1);
    let mut a = start("alpha", &files[0].0, la, &[&aa]).await;
    let mut c = start("gamma", &files[2].0, lc, &[&ac]).await;
    // C's link is up before A tries anything (else A's first try for B would become the A–C
    // link, there being none yet).
    c.link();
    eventually("C linked to A", WAIT, || {
        a.one_link(c_id, c_id) && c.online().contains(&a_id)
    })
    .await;
    a.link();
    eventually("A tried B", WAIT, || a.hub.test_link_attempts(b_id) >= 1).await;
    // A keeps trying B at C's address; the A–C link stays as it is all along.
    let before = a.hub.test_link_attempts(b_id);
    let until = Instant::now() + Duration::from_secs(10);
    while Instant::now() < until {
        assert!(
            a.one_link(c_id, c_id) && c.online().contains(&a_id),
            "the A–C link changed: A {:?}, C {:?}",
            a.hub.test_links(),
            c.hub.test_links()
        );
        sleep(Duration::from_millis(20)).await;
    }
    let rounds = a.hub.test_link_attempts(b_id) - before;
    assert!(rounds >= 2, "A tried B {rounds} times: nothing tested");
    // C's address was never recorded for B, nor B seen.
    let record = a.record(b_id).unwrap();
    assert_eq!(record.last_seen, 0, "{record:?}");
    assert!(
        record.addresses.iter().all(|s| s.at == 1),
        "{:?}",
        record.addresses
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_try_that_reaches_an_unlinked_member_becomes_its_link() {
    let dir = tempfile::tempdir().unwrap();
    let files = network(dir.path(), &["alpha", "beta", "gamma"]);
    let (a_id, b_id, c_id) = (files[0].1, files[1].1, files[2].1);
    let ((la, _), (lc, ac)) = (listener().await, listener().await);
    // B isn't running, and A's only address for it is C's. Neither A nor C has (or learns
    // from the other) an address of the other that works.
    let (a_dead, c_dead) = (dead(), dead());
    knows(&files[0].0, "alpha", b_id, "beta", &[&ac], 1);
    knows(&files[0].0, "alpha", c_id, "gamma", &[&c_dead], 1);
    knows(&files[2].0, "gamma", a_id, "alpha", &[&a_dead], 1);
    let mut a = start("alpha", &files[0].0, la, &[&a_dead]).await;
    let mut c = start("gamma", &files[2].0, lc, &[&c_dead]).await;
    a.link();
    c.link();
    // The try for B reached C: it is kept as the A–C link.
    eventually("A linked to C through B's address", WAIT, || {
        a.one_link(c_id, a_id) && c.online().contains(&a_id)
    })
    .await;
    // Later tries for B, reaching C again, leave it alone.
    let before = a.hub.test_link_attempts(b_id);
    let until = Instant::now() + Duration::from_secs(4);
    while Instant::now() < until {
        assert!(a.one_link(c_id, a_id), "{:?}", a.hub.test_links());
        sleep(Duration::from_millis(20)).await;
    }
    assert!(
        a.hub.test_link_attempts(b_id) > before,
        "A stopped trying B"
    );
    let record = a.record(b_id).unwrap();
    assert_eq!(record.last_seen, 0, "{record:?}");
    assert!(
        record.addresses.iter().all(|s| s.at == 1),
        "{:?}",
        record.addresses
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dead_address_does_not_delay_the_live_one() {
    let dir = tempfile::tempdir().unwrap();
    let files = network(dir.path(), &["alpha", "beta"]);
    let (a_id, b_id) = (files[0].1, files[1].1);
    let ((la, aa), (lb, ab)) = (listener().await, listener().await);
    let (hang, _silent) = silent().await;
    // B's first address accepts and never answers.
    knows(&files[0].0, "alpha", b_id, "beta", &[&hang, &ab], 1);
    knows(&files[1].0, "beta", a_id, "alpha", &[&aa], 1);
    let mut a = start("alpha", &files[0].0, la, &[&aa]).await;
    // B only answers.
    let b = start("beta", &files[1].0, lb, &[&ab]).await;
    let started = Instant::now();
    a.link();
    eventually("A linked to B", Duration::from_secs(2), || {
        a.online().contains(&b_id)
    })
    .await;
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(a.one_link(b_id, a_id), "{:?}", a.hub.test_links());
    assert!(b.online().contains(&a_id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn linked_lists_reach_every_member() {
    let dir = tempfile::tempdir().unwrap();
    let files = network(dir.path(), &["alpha", "beta", "gamma"]);
    let (a_id, b_id, c_id) = (files[0].1, files[1].1, files[2].1);
    let ((la, _), (lb, ab), (lc, _)) = (listener().await, listener().await, listener().await);
    // Only B can be reached: A and C each link to B, never to each other.
    let (a_dead, c_dead) = (dead(), dead());
    knows(&files[0].0, "alpha", b_id, "beta", &[&ab], 1);
    knows(&files[0].0, "alpha", c_id, "gamma", &[&c_dead], 1);
    knows(&files[1].0, "beta", a_id, "alpha", &[&a_dead], 1);
    knows(&files[1].0, "beta", c_id, "gamma", &[&c_dead], 1);
    knows(&files[2].0, "gamma", a_id, "alpha", &[&a_dead], 1);
    knows(&files[2].0, "gamma", b_id, "beta", &[&ab], 1);
    let mut a = start("alpha", &files[0].0, la, &[&a_dead]).await;
    let mut b = start("beta", &files[1].0, lb, &[&ab]).await;
    let mut c = start("gamma", &files[2].0, lc, &[&c_dead]).await;
    a.link();
    b.link();
    c.link();
    eventually("A–B and B–C linked", WAIT, || {
        b.online().contains(&a_id) && b.online().contains(&c_id)
    })
    .await;
    // B forwards the two lists over separate links. A can hear about C before C hears about A.
    eventually("A knows B's and C's links, C knows A's", WAIT, || {
        a.hub.links_of(c_id).contains(&b_id)
            && a.hub.links_of(b_id).contains(&c_id)
            && c.hub.links_of(a_id).contains(&b_id)
    })
    .await;
    assert!(!a.online().contains(&c_id), "A and C linked after all");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_half_open_link_is_replaced_quickly() {
    let dir = tempfile::tempdir().unwrap();
    let files = network(dir.path(), &["alpha", "beta"]);
    // B has the lower id: of links from both sides, the one B started would stay.
    let (b_id, a_id) = two_ids();
    set_id(&files[0].0, "alpha", a_id);
    set_id(&files[1].0, "beta", b_id);
    let ((la, aa), (lb, ab)) = (listener().await, listener().await);
    let relay = proxy(aa.clone()).await;
    // Only B can start the first link, and it goes through the relay.
    knows(&files[0].0, "alpha", b_id, "beta", &[&dead()], 1);
    knows(&files[1].0, "beta", a_id, "alpha", &[&relay.addr], 1);
    let mut a = start("alpha", &files[0].0, la, &[&aa]).await;
    let mut b = start("beta", &files[1].0, lb, &[&ab]).await;
    a.link();
    b.link();
    eventually("B linked to A through the relay", WAIT, || {
        b.one_link(a_id, b_id) && a.one_link(b_id, b_id) && a.addresses(b_id).contains(&ab)
    })
    .await;

    // A's network goes away under the link: A notices, B's side stays open and silent.
    relay.stall.send_replace(true);
    eventually("A sees the link gone", WAIT, || !a.online().contains(&b_id)).await;
    assert!(
        b.online().contains(&a_id),
        "B noticed at once: nothing to test"
    );

    // A comes back at B's own address; B finds its old link silent and takes the new one.
    let back = Instant::now();
    eventually("A and B linked again", Duration::from_secs(10), || {
        a.one_link(b_id, a_id) && b.one_link(a_id, a_id)
    })
    .await;
    let took = back.elapsed();
    // The new link works: a change on A reaches B over it.
    let extra = dead();
    a.hub
        .test_set_own_addresses(vec![aa.clone(), extra.clone()]);
    eventually("A's change reaches B", WAIT, || {
        b.addresses(a_id).contains(&extra)
    })
    .await;
    assert!(took < Duration::from_secs(10), "{took:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_link_backs_off() {
    let dir = tempfile::tempdir().unwrap();
    let files = network(dir.path(), &["alpha", "beta"]);
    let (b_id, a_id) = two_ids();
    set_id(&files[0].0, "alpha", a_id);
    set_id(&files[1].0, "beta", b_id);
    let arch = vilicus_build::Arch::current().as_str();
    let shared = load_or_create(&files[1].0, "beta", arch).unwrap();
    // B's link to A goes to a stand-in answering as A: alive, answering pings, and started by
    // the lower id, so B refuses every link A starts.
    let fake = stand_in(a_id, shared.network_id, shared.key.clone()).await;
    let ((la, _), (lb, ab)) = (listener().await, listener().await);
    knows(&files[0].0, "alpha", b_id, "beta", &[&ab], 1);
    knows(&files[1].0, "beta", a_id, "alpha", &[&fake], 1);
    let mut b = start("beta", &files[1].0, lb, &[&ab]).await;
    b.link();
    eventually("B linked to the stand-in", WAIT, || b.one_link(a_id, b_id)).await;
    let mut a = start("alpha", &files[0].0, la, &[&dead()]).await;
    a.link();
    eventually("A tried", WAIT, || a.hub.test_link_attempts(b_id) >= 1).await;
    sleep(Duration::from_secs(8)).await;
    // Backing off from 1 s, doubling: 4 rounds in 8 s (5 with one kick); once a second, 9.
    let rounds = a.hub.test_link_attempts(b_id);
    assert!(rounds <= 5, "{rounds} rounds in 8 s");
    // B kept its link; A's refused links were never recorded as working or seen.
    assert!(b.one_link(a_id, b_id), "{:?}", b.hub.test_links());
    let record = a.record(b_id).unwrap();
    assert_eq!(record.last_seen, 0, "{record:?}");
    assert!(
        record.addresses.iter().all(|s| s.at == 1),
        "{:?}",
        record.addresses
    );
}

// --- Rename and Reset (Task 7) ---------------------------------------------------------------

/// This machine's own window of the background part at `addr` (a token login over loopback,
/// announcing `network`).
async fn window(addr: &str) -> Ws {
    connect_with_features(addr.parse().unwrap(), TOKEN, &[FEATURE_NETWORK])
        .await
        .0
}

/// The answer to request `id` on a plain window: `ok`, or the error's message.
async fn reply(ws: &mut Ws, id: u64) -> Result<(), String> {
    let msg = recv_until(ws, |m| answers(m, id), WAIT).await;
    match msg {
        Some(ServerMsg::Ok { .. }) => Ok(()),
        Some(ServerMsg::Error { message, .. }) => Err(message),
        other => panic!("no answer to request {id}: {other:?}"),
    }
}

/// The answer to request `id` on a window with the key.
async fn secure_reply(ws: &mut SecureWs, id: u64) -> Result<(), String> {
    match ws.recv_until(|m| answers(m, id), WAIT).await {
        Some(ServerMsg::Ok { .. }) => Ok(()),
        Some(ServerMsg::Error { message, .. }) => Err(message),
        other => panic!("no answer to request {id}: {other:?}"),
    }
}

fn answers(msg: &ServerMsg, id: u64) -> bool {
    match msg {
        ServerMsg::Ok { request } => *request == id,
        ServerMsg::Error { request, .. } => *request == Some(id),
        _ => false,
    }
}

fn rename(id: Uuid, name: &str, request: u64) -> ClientMsg {
    ClientMsg::RenameMachine {
        id,
        name: name.into(),
        request: Some(request),
    }
}

/// Whether a window with `key` gets in at `addr`: the handshake and `auth_ok`.
async fn key_opens(addr: &str, key: &NetworkKey) -> bool {
    let Ok(mut ws) = open_secure(addr.parse().unwrap(), key).await else {
        return false;
    };
    ws.send(auth("", vilicus_protocol::PROTOCOL_VERSION)).await;
    matches!(ws.next(WAIT).await, Next::Msg(ServerMsg::AuthOk { .. }))
}

/// Two members, linked: the nodes, their addresses and their files.
async fn pair(dir: &Path) -> (Node, Node, String, String, Vec<(PathBuf, Uuid)>) {
    let files = network(dir, &["alpha", "beta"]);
    let ((la, aa), (lb, ab)) = (listener().await, listener().await);
    knows(&files[0].0, "alpha", files[1].1, "beta", &[&ab], 1);
    knows(&files[1].0, "beta", files[0].1, "alpha", &[&aa], 1);
    let mut a = start("alpha", &files[0].0, la, &[&aa]).await;
    let mut b = start("beta", &files[1].0, lb, &[&ab]).await;
    a.link();
    b.link();
    eventually("A and B linked", WAIT, || {
        a.online().contains(&b.id) && b.online().contains(&a.id)
    })
    .await;
    (a, b, aa, ab, files)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rename_of_another_member_goes_to_its_owner() {
    let dir = tempfile::tempdir().unwrap();
    let (a, mut b, aa, ab, files) = pair(dir.path()).await;
    let before = b.state().own().rev;
    // From A's own window: B's name changes on B, which bumps its rev; A learns it.
    let mut aw = window(&aa).await;
    send(&mut aw, rename(b.id, "  office  ", 1)).await;
    assert_eq!(reply(&mut aw, 1).await, Ok(()));
    eventually("B renamed on B and on A", WAIT, || {
        let own = b.state().own().clone();
        own.name == "office"
            && own.rev > before
            && a.record(b.id).is_some_and(|m| m.name == "office")
    })
    .await;
    // A's window is told.
    let seen = recv_until(
        &mut aw,
        |m| {
            matches!(m, ServerMsg::Network { info }
                if info.members.iter().any(|x| x.id == b.id && x.name == "office"))
        },
        WAIT,
    )
    .await;
    assert!(seen.is_some(), "A's window never showed the new name");

    // A window of another member (with the key, at B) renames A.
    let mut keyed = connect_secure(ab.parse().unwrap(), &hub_key(&b.hub), &[FEATURE_NETWORK]).await;
    keyed.send(rename(a.id, "home", 2)).await;
    assert_eq!(secure_reply(&mut keyed, 2).await, Ok(()));
    eventually("A renamed on A and on B", WAIT, || {
        a.state().own().name == "home" && b.record(a.id).is_some_and(|m| m.name == "home")
    })
    .await;
    // A name is checked like a task name.
    send(&mut aw, rename(b.id, "   ", 3)).await;
    assert_eq!(
        reply(&mut aw, 3).await,
        Err("Machine names must be 1–40 characters".to_owned())
    );
    send(&mut aw, rename(a.id, &"x".repeat(41), 4)).await;
    assert!(reply(&mut aw, 4).await.is_err());
    assert_eq!(a.state().own().name, "home");

    // B's own name stays across a restart (the computer name is only the first default).
    b.stop().await;
    let (lb, _) = listener().await;
    let again = start("beta", &files[1].0, lb, &[&ab]).await;
    assert_eq!(again.state().own().name, "office");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rename_of_an_offline_member_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let files = network(dir.path(), &["alpha", "beta"]);
    let (la, aa) = listener().await;
    // A knows B, which isn't running.
    knows(&files[0].0, "alpha", files[1].1, "beta", &[&dead()], 1);
    let mut a = start("alpha", &files[0].0, la, &[&aa]).await;
    a.link();
    let mut aw = window(&aa).await;
    send(&mut aw, rename(files[1].1, "office", 1)).await;
    assert_eq!(reply(&mut aw, 1).await, Err("beta is offline".to_owned()));
    assert_eq!(a.record(files[1].1).unwrap().name, "beta");
    // A machine that isn't a member.
    send(&mut aw, rename(Uuid::new_v4(), "office", 2)).await;
    assert!(reply(&mut aw, 2).await.is_err());
    // A window that didn't announce the network can't.
    let mut old = connect(aa.parse().unwrap(), TOKEN).await;
    send(&mut old, rename(a.id, "office", 3)).await;
    assert!(reply(&mut old, 3).await.is_err());
    assert_eq!(a.state().own().name, "alpha");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_leaves_and_the_old_key_opens_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b, _aa, ab, _files) = pair(dir.path()).await;
    let old = b.state();
    let old_key = hub_key(&b.hub);
    let mut bw = window(&ab).await;
    let session = spawn(&mut bw, "").await;
    // A window of another member, with the key, connected to B.
    let mut keyed = connect_secure(ab.parse().unwrap(), &old_key, &[FEATURE_NETWORK]).await;
    keyed.send(ClientMsg::List).await;
    assert!(
        keyed
            .recv_until(|m| matches!(m, ServerMsg::Sessions { .. }), WAIT)
            .await
            .is_some()
    );

    send(&mut bw, ClientMsg::ResetNetwork { request: Some(1) }).await;
    // B's own window gets the answer and hears of its network of one (in either order).
    let (mut answered, mut told) = (None, false);
    while answered.is_none() || !told {
        match next(&mut bw, WAIT).await {
            Next::Msg(ServerMsg::Ok { request: 1 }) => answered = Some(Ok(())),
            Next::Msg(ServerMsg::Error {
                request: Some(1),
                message,
                ..
            }) => answered = Some(Err(message)),
            Next::Msg(ServerMsg::Network { info }) if info.members.len() == 1 => told = true,
            Next::Msg(_) => {}
            other => panic!("{other:?} (answered: {answered:?}, told: {told})"),
        }
    }
    assert_eq!(answered, Some(Ok(())));

    // A drops B, and the link is gone on both sides.
    eventually("A drops B", WAIT, || {
        a.record(b.id).is_none() && !a.online().contains(&b.id)
    })
    .await;
    eventually("B has no links", WAIT, || b.hub.test_links().is_empty()).await;
    // The window that came with the old key is closed, and the old key opens nothing now.
    assert!(
        keyed.ends_within(WAIT).await,
        "the old-key window stays open"
    );
    assert!(!key_opens(&ab, &old_key).await, "the old key still opens B");
    // B is a network of one, with a new network id and key, and the same machine id.
    let new = b.state();
    assert!(new.is_alone());
    assert_eq!(new.machine_id, old.machine_id);
    assert_ne!(new.network_id, old.network_id);
    assert!(new.key != old.key, "B kept its key");
    assert!(new.own().rev > old.own().rev);
    assert!(
        key_opens(&ab, &hub_key(&b.hub)).await,
        "the new key doesn't open B"
    );
    // B's own window stays connected, and still lists the session.
    send(&mut bw, ClientMsg::List).await;
    let listed = sessions_until(&mut bw, |s| s.iter().any(|s| s.id == session.id), WAIT).await;
    assert!(listed.is_some(), "the session is gone");
    // A no longer tries to reach B, and nothing of the old network came back to B.
    sleep(Duration::from_secs(1)).await;
    assert!(a.hub.test_links().is_empty(), "{:?}", a.hub.test_links());
    assert!(b.state().is_alone(), "{:?}", b.state().members);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reset_that_cannot_be_saved_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b, _aa, ab, files) = pair(dir.path()).await;
    let old = b.state();
    let old_key = hub_key(&b.hub);
    // Keep B's membership readable but deny the rename that would replace it.
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
    let blocker = std::fs::File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(&files[1].0)
        .unwrap();
    let on_disk = std::fs::read_to_string(&files[1].0).unwrap();
    let mut bw = window(&ab).await;
    send(&mut bw, ClientMsg::ResetNetwork { request: Some(1) }).await;
    let answer = reply(&mut bw, 1).await;
    assert!(
        answer.as_ref().is_err_and(|e| e.contains("can't save")),
        "{answer:?}"
    );
    // Nothing changed: the same network and key, in memory and on disk; nobody was told.
    sleep(Duration::from_secs(1)).await;
    let now = b.state();
    assert_eq!(now.network_id, old.network_id);
    assert!(now.key == old.key, "the key changed");
    assert!(now.members.iter().any(|m| m.id == a.id));
    assert_eq!(std::fs::read_to_string(&files[1].0).unwrap(), on_disk);
    assert!(a.record(b.id).is_some(), "A dropped B");
    assert!(a.online().contains(&b.id) && b.online().contains(&a.id));
    assert!(key_opens(&ab, &old_key).await, "the key no longer opens B");
    // Once it can be written, the reset goes through, also on disk.
    drop(blocker);
    send(&mut bw, ClientMsg::ResetNetwork { request: Some(2) }).await;
    assert_eq!(reply(&mut bw, 2).await, Ok(()));
    eventually("A drops B", WAIT, || a.record(b.id).is_none()).await;
    let arch = vilicus_build::Arch::current().as_str();
    let saved = load_or_create(&files[1].0, "beta", arch).unwrap();
    assert_ne!(saved.network_id, old.network_id);
    assert_eq!(saved.network_id, b.state().network_id);
    assert!(saved.is_alone());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_is_local_only() {
    let (addr, hub, _dir) = start_network("solo").await;
    let before = hub.test_network_state().unwrap();
    let key = hub_key(&hub);
    // A window with the key (another member's, as far as this machine can tell).
    let mut keyed = connect_secure(addr, &key, &[FEATURE_NETWORK]).await;
    keyed
        .send(ClientMsg::ResetNetwork { request: Some(3) })
        .await;
    assert_eq!(
        secure_reply(&mut keyed, 3).await,
        Err("only this machine's window can reset its network".to_owned())
    );
    // This machine's window without the network feature.
    let mut old = connect(addr, TOKEN).await;
    send(&mut old, ClientMsg::ResetNetwork { request: Some(4) }).await;
    assert!(reply(&mut old, 4).await.is_err());
    let after = hub.test_network_state().unwrap();
    assert_eq!(after.network_id, before.network_id);
    assert!(after.key == before.key, "the key changed");
    // The keyed window is still served.
    keyed.send(ClientMsg::List).await;
    assert!(
        keyed
            .recv_until(|m| matches!(m, ServerMsg::Sessions { .. }), WAIT)
            .await
            .is_some()
    );
}

/// Reads peer messages from a raw link until `pred` takes one; `None` if none comes.
async fn peer_until(ws: &mut SecureWs, pred: impl Fn(&PeerMsg) -> bool) -> Option<PeerMsg> {
    let deadline = Instant::now() + WAIT;
    loop {
        match ws
            .next_opened(deadline.saturating_duration_since(Instant::now()))
            .await
        {
            Opened::Text(text) => {
                if let Ok(msg) = PeerMsg::from_json(&text)
                    && pred(&msg)
                {
                    return Some(msg);
                }
            }
            _ => return None,
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_leaving_reaches_every_member_and_sticks() {
    let dir = tempfile::tempdir().unwrap();
    let files = network(dir.path(), &["alpha", "beta", "gamma"]);
    let (a_id, b_id, c_id) = (files[0].1, files[1].1, files[2].1);
    let ((la, aa), (lb, ab), (lc, ac)) = (listener().await, listener().await, listener().await);
    // B and C never reach each other: only A hears B's leaving directly.
    knows(&files[0].0, "alpha", b_id, "beta", &[&ab], 1);
    knows(&files[0].0, "alpha", c_id, "gamma", &[&ac], 1);
    knows(&files[1].0, "beta", a_id, "alpha", &[&aa], 1);
    knows(&files[1].0, "beta", c_id, "gamma", &[&dead()], 1);
    knows(&files[2].0, "gamma", a_id, "alpha", &[&aa], 1);
    knows(&files[2].0, "gamma", b_id, "beta", &[&dead()], 1);
    let mut a = start("alpha", &files[0].0, la, &[&aa]).await;
    let mut b = start("beta", &files[1].0, lb, &[&ab]).await;
    let mut c = start("gamma", &files[2].0, lc, &[&ac]).await;
    a.link();
    b.link();
    c.link();
    eventually("A linked to B and C", WAIT, || {
        let online = a.online();
        online.contains(&b_id) && online.contains(&c_id)
    })
    .await;
    let key = hub_key(&c.hub);
    let network_id = c.state().network_id;
    let stale = c.record(b_id).unwrap();
    assert!(!c.online().contains(&b_id));

    let mut bw = window(&ab).await;
    send(&mut bw, ClientMsg::ResetNetwork { request: Some(1) }).await;
    assert_eq!(reply(&mut bw, 1).await, Ok(()));
    eventually("A and C drop B", WAIT, || {
        a.record(b_id).is_none() && c.record(b_id).is_none()
    })
    .await;

    // A member that missed it still lists B as it was: C doesn't take B back, and tells it.
    let x = Uuid::new_v4();
    let mut raw = open_secure(ac.parse().unwrap(), &key).await.unwrap();
    let old_b = MemberInfo {
        id: b_id,
        name: stale.name.clone(),
        arch: stale.arch.clone(),
        addresses: vec![ab.clone()],
        rev: stale.rev,
    };
    let me = MemberInfo {
        id: x,
        name: "xray".into(),
        arch: None,
        addresses: vec![dead()],
        rev: 1,
    };
    let hello = PeerMsg::Hello {
        machine_id: x,
        network_id,
        members: vec![me.clone(), old_b.clone()],
    };
    raw.send_text(&hello.to_json()).await;
    let told = peer_until(
        &mut raw,
        |m| matches!(m, PeerMsg::Leaving { id, .. } if *id == b_id),
    )
    .await;
    assert!(told.is_some(), "C never told the member that B left");
    raw.send_text(
        &PeerMsg::Members {
            members: vec![me, old_b],
        }
        .to_json(),
    )
    .await;
    sleep(Duration::from_secs(1)).await;
    assert!(c.record(b_id).is_none(), "C took B back");
    assert!(a.record(b_id).is_none(), "A took B back");
    // It sticks across a restart: the file keeps it.
    let arch = vilicus_build::Arch::current().as_str();
    let kept = load_or_create(&files[2].0, "gamma", arch).unwrap();
    assert!(kept.members.iter().all(|m| m.id != b_id));
    assert!(kept.left.iter().any(|l| l.id == b_id), "{:?}", kept.left);
    drop(raw);
    c.stop().await;
    a.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_that_missed_the_leaving_hears_it_later() {
    let dir = tempfile::tempdir().unwrap();
    let files = network(dir.path(), &["alpha", "beta", "gamma"]);
    let (a_id, b_id, c_id) = (files[0].1, files[1].1, files[2].1);
    let ((la, aa), (lb, ab), (lc, ac)) = (listener().await, listener().await, listener().await);
    knows(&files[0].0, "alpha", b_id, "beta", &[&ab], 1);
    knows(&files[0].0, "alpha", c_id, "gamma", &[&ac], 1);
    knows(&files[1].0, "beta", a_id, "alpha", &[&aa], 1);
    knows(&files[1].0, "beta", c_id, "gamma", &[&ac], 1);
    knows(&files[2].0, "gamma", a_id, "alpha", &[&aa], 1);
    knows(&files[2].0, "gamma", b_id, "beta", &[&ab], 1);
    let mut a = start("alpha", &files[0].0, la, &[&aa]).await;
    let mut b = start("beta", &files[1].0, lb, &[&ab]).await;
    let mut c = start("gamma", &files[2].0, lc, &[&ac]).await;
    a.link();
    b.link();
    c.link();
    eventually("all linked", WAIT, || {
        [&a, &b, &c]
            .iter()
            .all(|x| x.hub.online_members().len() == 2)
    })
    .await;
    // C is away while B leaves.
    c.stop().await;
    let mut bw = window(&ab).await;
    send(&mut bw, ClientMsg::ResetNetwork { request: Some(1) }).await;
    assert_eq!(reply(&mut bw, 1).await, Ok(()));
    eventually("A drops B", WAIT, || a.record(b_id).is_none()).await;
    // C comes back still listing B, and learns that it left from A.
    let (lc, ac2) = listener().await;
    let mut c = start("gamma", &files[2].0, lc, &[&ac2]).await;
    assert!(c.record(b_id).is_some());
    c.link();
    eventually("C drops B", WAIT, || c.record(b_id).is_none()).await;
    eventually("A and C linked", WAIT, || a.online().contains(&c_id)).await;
    sleep(Duration::from_secs(1)).await;
    assert!(a.record(b_id).is_none(), "A took B back");
    assert!(c.record(b_id).is_none(), "C took B back");
    assert!(b.state().is_alone());
}

// --- "Needs you" across the network (Task 8) --------------------------------------------------

/// A `needs_you` entry from Acme's controller.
fn needs_you(text: &str) -> NewEntry {
    NewEntry {
        project: Some("Acme".into()),
        author: FeedAuthor::Controller {
            project: "Acme".into(),
        },
        kind: FeedKind::NeedsYou,
        text: text.into(),
        task: None,
        links: Vec::new(),
        session: None,
    }
}

/// A `needs_you` entry of the root controller (no project).
fn root_needs_you(text: &str) -> NewEntry {
    NewEntry {
        project: None,
        author: FeedAuthor::Root,
        ..needs_you(text)
    }
}

/// The note an entry posted with `text` shows as.
fn note(id: Uuid, project: Option<&str>, text: &str) -> NeedsYouNote {
    NeedsYouNote {
        id,
        project: project.map(str::to_owned),
        text: text.into(),
    }
}

/// Three members whose files list each other (the addresses are only what `test_connect` is
/// given): their files, ids and listeners' addresses. Nothing links by itself.
async fn three(dir: &Path, names: [&str; 3]) -> ([Node; 3], [String; 3]) {
    let files = network(dir, &names);
    let (l0, a0) = listener().await;
    let (l1, a1) = listener().await;
    let (l2, a2) = listener().await;
    let addrs = [a0, a1, a2];
    for (i, (file, _)) in files.iter().enumerate() {
        for (j, (_, id)) in files.iter().enumerate() {
            if i != j {
                knows(file, names[i], *id, names[j], &[&addrs[j]], 1);
            }
        }
    }
    let nodes = [
        start(names[0], &files[0].0, l0, &[&addrs[0]]).await,
        start(names[1], &files[1].0, l1, &[&addrs[1]]).await,
        start(names[2], &files[2].0, l2, &[&addrs[2]]).await,
    ];
    (nodes, addrs)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn open_needs_you_reaches_every_member() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b, _aa, _ab, _files) = pair(dir.path()).await;
    let mut changes = b.hub.watch_needs_you();
    changes.borrow_and_update();
    let asked = a.hub.post(needs_you("Deploy to prod?"), None).unwrap();
    let from_a = note(asked.id, Some("Acme"), "Deploy to prod?");
    // On A at once (its own), on B within 5 s.
    assert_eq!(a.hub.needs_you_open(), std::slice::from_ref(&from_a));
    eventually("B shows A's note", Duration::from_secs(5), || {
        b.hub.needs_you_open() == [from_a.clone()]
    })
    .await;
    assert!(changes.has_changed().unwrap(), "B's watch never moved");
    // B's own come first; entries that wait for nobody are no notes.
    let done = NewEntry {
        kind: FeedKind::Done,
        ..needs_you("Merged #42")
    };
    b.hub.post(done, None).unwrap();
    let own = b.hub.post(root_needs_you("Which region?"), None).unwrap();
    let from_b = note(own.id, None, "Which region?");
    assert_eq!(b.hub.needs_you_open(), [from_b.clone(), from_a.clone()]);
    eventually(
        "A shows B's note after its own",
        Duration::from_secs(5),
        || a.hub.needs_you_open() == [from_a.clone(), from_b.clone()],
    )
    .await;

    // Answering it on A empties B's (of A's notes).
    a.hub.reply_feed(asked.id, "yes").unwrap();
    assert_eq!(a.hub.needs_you_open(), std::slice::from_ref(&from_b));
    eventually("A's note leaves B", Duration::from_secs(5), || {
        b.hub.needs_you_open() == [from_b.clone()]
    })
    .await;
    b.hub.dismiss_feed(own.id).unwrap();
    eventually("nothing waits anywhere", Duration::from_secs(5), || {
        a.hub.needs_you_open().is_empty() && b.hub.needs_you_open().is_empty()
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notes_pass_through_a_member_in_between() {
    let dir = tempfile::tempdir().unwrap();
    let ([home, laptop, office], [_, at_laptop, at_office]) =
        three(dir.path(), ["home", "laptop", "office"]).await;
    // Links only along the chain: home – laptop – office.
    let to_laptop = links::test_connect(Arc::clone(&home.hub), laptop.id, at_laptop);
    assert!(to_laptop.await.unwrap(), "home can't reach the laptop");
    let to_office = links::test_connect(Arc::clone(&laptop.hub), office.id, at_office);
    assert!(
        to_office.await.unwrap(),
        "the laptop can't reach the office"
    );
    eventually("the chain is up", WAIT, || {
        let middle = laptop.online();
        middle.contains(&home.id) && middle.contains(&office.id)
    })
    .await;

    let asked = office
        .hub
        .post(needs_you("Rotate the keys?"), None)
        .unwrap();
    let from_office = note(asked.id, Some("Acme"), "Rotate the keys?");
    eventually("office's note reaches home", WAIT, || {
        home.hub.needs_you_open() == [from_office.clone()]
    })
    .await;
    assert_eq!(
        laptop.hub.needs_you_open(),
        std::slice::from_ref(&from_office)
    );
    assert!(
        !home.online().contains(&office.id) && !office.online().contains(&home.id),
        "home and office linked after all"
    );
    office.hub.dismiss_feed(asked.id).unwrap();
    eventually("it leaves home", WAIT, || {
        home.hub.needs_you_open().is_empty()
    })
    .await;
    assert!(laptop.hub.needs_you_open().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_that_relinks_gets_the_current_set() {
    let dir = tempfile::tempdir().unwrap();
    let files = network(dir.path(), &["alpha", "beta"]);
    let ((la, aa), (lb, ab)) = (listener().await, listener().await);
    knows(&files[0].0, "alpha", files[1].1, "beta", &[&ab], 1);
    knows(&files[1].0, "beta", files[0].1, "alpha", &[&aa], 1);
    // No attempt loops: the link is up only while the test keeps it.
    let a = start("alpha", &files[0].0, la, &[&aa]).await;
    let b = start("beta", &files[1].0, lb, &[&ab]).await;
    let linked = |a: &Node, b: &Node| a.online().contains(&b.id) && b.online().contains(&a.id);
    assert!(
        links::test_connect(Arc::clone(&a.hub), b.id, ab.clone())
            .await
            .unwrap()
    );
    eventually("linked", WAIT, || linked(&a, &b)).await;
    let old = a.hub.post(needs_you("Old question?"), None).unwrap();
    eventually("B holds the old one", WAIT, || {
        b.hub.needs_you_open() == [note(old.id, Some("Acme"), "Old question?")]
    })
    .await;

    // B's links go (its connections are closed); A's set changes meanwhile.
    b.hub.disconnect_all();
    eventually("unlinked", WAIT, || {
        !a.online().contains(&b.id) && !b.online().contains(&a.id)
    })
    .await;
    let gone = a.hub.post(needs_you("Gone question?"), None).unwrap();
    a.hub.dismiss_feed(gone.id).unwrap();
    a.hub.reply_feed(old.id, "no").unwrap();
    let new = a.hub.post(needs_you("New question?"), None).unwrap();
    sleep(Duration::from_millis(500)).await;
    assert_eq!(
        b.hub.needs_you_open(),
        [note(old.id, Some("Acme"), "Old question?")],
        "B heard of a change without a link"
    );

    // Linked again: B holds exactly the new one.
    assert!(
        links::test_connect(Arc::clone(&a.hub), b.id, ab)
            .await
            .unwrap()
    );
    eventually("linked again", WAIT, || linked(&a, &b)).await;
    let current = [note(new.id, Some("Acme"), "New question?")];
    eventually("B holds the current set", WAIT, || {
        b.hub.needs_you_open() == current
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reset_forgets_the_old_networks_notes() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b, _aa, ab, _files) = pair(dir.path()).await;
    let from_a = a.hub.post(needs_you("A asks"), None).unwrap();
    let from_b = b.hub.post(needs_you("B asks"), None).unwrap();
    let (from_a, from_b) = (
        note(from_a.id, Some("Acme"), "A asks"),
        note(from_b.id, Some("Acme"), "B asks"),
    );
    eventually("each shows the other's", WAIT, || {
        a.hub.needs_you_open() == [from_a.clone(), from_b.clone()]
            && b.hub.needs_you_open() == [from_b.clone(), from_a.clone()]
    })
    .await;

    // B leaves the network: A drops B's notes, B drops A's, each keeps its own.
    let mut bw = window(&ab).await;
    send(&mut bw, ClientMsg::ResetNetwork { request: Some(1) }).await;
    assert_eq!(reply(&mut bw, 1).await, Ok(()));
    eventually("each forgets the other's", WAIT, || {
        a.hub.needs_you_open() == [from_a.clone()] && b.hub.needs_you_open() == [from_b.clone()]
    })
    .await;
    // And they stay forgotten.
    sleep(Duration::from_secs(1)).await;
    assert_eq!(a.hub.needs_you_open(), [from_a]);
    assert_eq!(b.hub.needs_you_open(), [from_b]);
}
