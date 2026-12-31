//! Controller settings, which machine runs each controller (claims), and Pause: settings per
//! machine in a scratch `controllers.toml`; claims and Pause travel over the member links.
//! In-process background parts on scratch loopback ports, with scratch membership files,
//! project folders and settings files, linked with `links::test_connect` only (no attempt
//! loops): a link is up only while the test keeps it.
//!
//! Starting and keeping controllers running (the supervisor, checking every 100 ms): `claude`
//! is the fake Claude (`fake_claude.exe`, its own hook with `--fake-hook`), whose flags come
//! from `ClaudeConfig.controller_args`, logging its arguments and prompts with `--fake-log`.
//! Records, pipes, folders and settings files are scratch ones; every controller is turned off
//! and every session ended when its test's `Rig` is dropped.
//!
//! The daily summary and the caps on starts and tells: the background parts that run
//! controllers take the time from a `TestClock` (UTC), on a Sunday unless the test sets it, so
//! that no summary is due by itself.

#![cfg(windows)]

#[allow(dead_code)] // each test file uses only part of it
mod common;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use common::*;
use tokio::{
    net::TcpListener,
    task::JoinHandle,
    time::{Instant, sleep},
};
use vilicus_helper::{
    Hub, HubConfig, channel,
    claude::ClaudeConfig,
    clock::TestClock,
    hub::ControllerTiming,
    links,
    network::{NetworkConfig, NetworkState, load_or_create, save},
    serve,
    shell::default_shell,
};
use vilicus_protocol::{
    Allowance, ClaudeInfo, ClaudeRole, ClaudeState, ClientMsg, ControllerInfo, ControllerSettings,
    FEATURE_CONTROLLERS, FEATURE_PROJECTS, FeedAuthor, FeedKind, MemberInfo, MessageFrom,
    NeedsYouState, NewEntry, ProjectInfo, ServerMsg, SessionInfo, Uuid,
};

/// For waits the brief gives no time for: generous, so a busy machine doesn't fail them.
const WAIT: Duration = Duration::from_secs(20);
/// How soon a change reaches the other members.
const SOON: Duration = Duration::from_secs(5);
const NO_FEATURE: &str = "This app doesn't support controllers; update it";

/// One background part under test.
struct Node {
    hub: TestHub,
    id: Uuid,
    addr: String,
    _server: JoinHandle<anyhow::Result<()>>,
}

impl Node {
    fn linked_to(&self, other: &Node) -> bool {
        self.hub.online_members().contains(&other.id)
    }

    /// Its Acme controller, if it has settings for one.
    fn acme(&self) -> Option<ControllerInfo> {
        let all = self.hub.controllers();
        all.into_iter()
            .find(|c| c.settings.project.as_deref() == Some("Acme"))
    }

    fn runs_acme(&self) -> bool {
        self.acme().is_some_and(|c| c.settings.on)
    }
}

/// Acme's controller settings: `on` or off, with `instructions`, the summary at 09:00.
fn acme(on: bool, instructions: &str) -> ControllerSettings {
    ControllerSettings {
        project: Some("Acme".into()),
        on,
        folder: None,
        instructions: instructions.into(),
        codex_skip_permissions: false,
        provider: Default::default(),
        schedules: None,
        summary_time: "09:00".into(),
    }
}

/// Membership files in `dir` for `names`, one per machine, all of one network (the first's id
/// and key), each listing the others at `addrs`. The files and the machine ids, in order.
fn network(dir: &Path, names: &[&str], addrs: &[String]) -> Vec<(PathBuf, Uuid)> {
    let arch = vilicus_build::Arch::current().as_str();
    let mut states: Vec<(PathBuf, NetworkState)> = Vec::new();
    for name in names {
        let file = dir.join(format!("{name}-network.toml"));
        let mut state = load_or_create(&file, name, arch).unwrap();
        if let Some((_, first)) = states.first() {
            state.network_id = first.network_id;
            state.key = first.key.clone();
        }
        states.push((file, state));
    }
    let records: Vec<MemberInfo> = (states.iter().zip(names).zip(addrs))
        .map(|(((_, state), name), addr)| MemberInfo {
            id: state.machine_id,
            name: (*name).to_owned(),
            arch: None,
            addresses: vec![addr.clone()],
            rev: 1,
        })
        .collect();
    for (file, state) in &mut states {
        let others: Vec<MemberInfo> = (records.iter())
            .filter(|m| m.id != state.machine_id)
            .cloned()
            .collect();
        state.merge_at(&others, 1);
        save(file, state).unwrap();
    }
    (states.into_iter())
        .map(|(file, state)| (file, state.machine_id))
        .collect()
}

/// Members `names` of one network, each with project Acme (in a folder of its own) and its
/// controller settings in a `controllers.toml` of its own, all in `dir`. Nothing links by
/// itself.
async fn members(dir: &Path, names: &[&str]) -> Vec<Node> {
    members_with(dir, names, |_, _| {}).await
}

/// As `members`, with `change` made to each member's config (by name) first.
async fn members_with(
    dir: &Path,
    names: &[&str],
    change: impl Fn(&str, &mut HubConfig),
) -> Vec<Node> {
    let mut listeners = Vec::new();
    for _ in names {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        listeners.push((listener, addr));
    }
    let addrs: Vec<String> = listeners.iter().map(|(_, a)| a.clone()).collect();
    let files = network(dir, names, &addrs);
    let mut nodes = Vec::new();
    for ((name, (file, id)), (listener, addr)) in names.iter().zip(files).zip(listeners) {
        let port = listener.local_addr().unwrap().port();
        let mut cfg = HubConfig {
            token: TOKEN.into(),
            hostname: (*name).to_owned(),
            shell: default_shell(),
            network: Some(NetworkConfig {
                discovery: None,
                addresses: Some(vec![addr.clone()]),
                ..NetworkConfig::new(file, port)
            }),
            controllers_file: Some(dir.join(format!("{name}-controllers.toml"))),
            ..Default::default()
        };
        change(name, &mut cfg);
        let hub = TestHub::new(cfg);
        let folder = dir.join(format!("{name}-acme"));
        std::fs::create_dir_all(&folder).unwrap();
        let project = ProjectInfo {
            description: String::new(),
            name: "Acme".into(),
            color: "#7C6CF2".into(),
            folder: folder.to_string_lossy().into_owned(),
            direnv: false,
        };
        hub.set_project(project, None).unwrap();
        let server = tokio::spawn(serve(listener, Arc::clone(&hub)));
        nodes.push(Node {
            hub,
            id,
            addr,
            _server: server,
        });
    }
    nodes
}

/// Waits until `check` holds, failing the test after `within`.
async fn eventually(what: &str, within: Duration, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + within;
    while !check() {
        assert!(Instant::now() < deadline, "{what}: not within {within:?}");
        sleep(Duration::from_millis(50)).await;
    }
}

/// Links `from` to `to` (one try, which must pass) and waits until both see the link.
async fn link(from: &Node, to: &Node) {
    let tried = links::test_connect(Arc::clone(&from.hub), to.id, to.addr.clone());
    assert!(tried.await.unwrap(), "can't link");
    eventually("linked", WAIT, || from.linked_to(to) && to.linked_to(from)).await;
}

/// Closes every connection of `node`, its links too, and waits until `others` see it gone.
async fn unlink(node: &Node, others: &[&Node]) {
    node.hub.disconnect_all();
    eventually("unlinked", WAIT, || {
        (others.iter()).all(|o| !o.linked_to(node) && !node.linked_to(o))
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turning_a_controller_on_elsewhere_turns_it_off_here() {
    let dir = tempfile::tempdir().unwrap();
    let [a, b]: [Node; 2] = (members(dir.path(), &["alpha", "beta"]).await)
        .try_into()
        .unwrap_or_else(|_| unreachable!());
    link(&a, &b).await;
    a.hub
        .set_controller(acme(true, "Deploy to staging alone."))
        .unwrap();
    assert!(a.runs_acme());

    // Turned on on B: it moves there, and A keeps its instructions. Later: within one
    // millisecond (before B heard of A's claim) the two revs tie and the machine ids decide.
    sleep(Duration::from_millis(10)).await;
    b.hub
        .set_controller(acme(true, "Ask before anything."))
        .unwrap();
    eventually("A turned its Acme controller off", SOON, || !a.runs_acme()).await;
    let on_a = a.acme().unwrap();
    assert_eq!(on_a.settings.instructions, "Deploy to staging alone.");
    assert_eq!(on_a.settings.summary_time, "09:00");
    assert!(b.runs_acme(), "B runs it");
    // And it stays so.
    sleep(Duration::from_millis(500)).await;
    assert!(!a.runs_acme() && b.runs_acme());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_newer_claim_wins_after_relinking() {
    let dir = tempfile::tempdir().unwrap();
    let [a, b]: [Node; 2] = (members(dir.path(), &["alpha", "beta"]).await)
        .try_into()
        .unwrap_or_else(|_| unreachable!());
    link(&a, &b).await;
    unlink(&b, &[&a]).await;

    // Apart, both turn it on: A first, B 10 ms later.
    a.hub.set_controller(acme(true, "from A")).unwrap();
    sleep(Duration::from_millis(10)).await;
    b.hub.set_controller(acme(true, "from B")).unwrap();
    sleep(Duration::from_millis(500)).await;
    assert!(a.runs_acme() && b.runs_acme(), "apart, both run it");

    // Linked again: the newer claim (B's) wins, and only B runs it.
    link(&a, &b).await;
    eventually("A turned its Acme controller off", SOON, || !a.runs_acme()).await;
    assert!(b.runs_acme(), "B runs it");
    sleep(Duration::from_secs(1)).await;
    assert!(!a.runs_acme() && b.runs_acme(), "only B runs it");
    assert_eq!(a.acme().unwrap().settings.instructions, "from A");
    assert_eq!(b.acme().unwrap().settings.instructions, "from B");
}

/// The claim B holds for Acme, as its windows get it.
fn acme_claim(node: &Node) -> Option<vilicus_protocol::ControllerClaim> {
    let claims = node.hub.controller_claims();
    claims
        .into_iter()
        .find(|c| c.project.as_deref() == Some("acme"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_controller_turned_off_while_its_machine_is_away_is_off_when_it_returns() {
    let dir = tempfile::tempdir().unwrap();
    let [a, b]: [Node; 2] = (members(dir.path(), &["alpha", "beta"]).await)
        .try_into()
        .unwrap_or_else(|_| unreachable!());
    link(&a, &b).await;
    a.hub.set_controller(acme(true, "Keep going.")).unwrap();
    eventually("B heard A's claim", SOON, || {
        acme_claim(&b).is_some_and(|c| c.on && c.machine == a.id)
    })
    .await;
    unlink(&a, &[&b]).await;

    // A window of B turns it off while A is away: B records it, changes no setting of its own.
    sleep(Duration::from_millis(10)).await;
    b.hub.turn_off_controller(Some("Acme"), a.id).unwrap();
    let claim = acme_claim(&b).unwrap();
    assert!(!claim.on && claim.machine == a.id, "{claim:?}");
    assert!(b.acme().is_none(), "no setting on B");
    // Again: nothing more to do.
    b.hub.turn_off_controller(Some("Acme"), a.id).unwrap();
    assert_eq!(acme_claim(&b).unwrap(), claim);
    assert!(a.runs_acme(), "away, A still runs it");

    // Back: A turns it off, keeps its instructions, and it stays off.
    link(&a, &b).await;
    eventually("A turned its Acme controller off", SOON, || !a.runs_acme()).await;
    assert_eq!(a.acme().unwrap().settings.instructions, "Keep going.");
    sleep(Duration::from_millis(500)).await;
    assert!(!a.runs_acme() && b.acme().is_none());
    assert_eq!(acme_claim(&a).unwrap(), claim);

    // Turned on again later, on A: it runs there, and the old turn-off doesn't stop it.
    sleep(Duration::from_millis(10)).await;
    a.hub.set_controller(acme(true, "Again.")).unwrap();
    eventually("B heard A's new claim", SOON, || {
        acme_claim(&b).is_some_and(|c| c.on && c.machine == a.id)
    })
    .await;
    sleep(Duration::from_millis(500)).await;
    assert!(a.runs_acme());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_controller_turned_on_again_while_away_outlives_the_earlier_turn_off() {
    let dir = tempfile::tempdir().unwrap();
    let [a, b]: [Node; 2] = (members(dir.path(), &["alpha", "beta"]).await)
        .try_into()
        .unwrap_or_else(|_| unreachable!());
    link(&a, &b).await;
    a.hub.set_controller(acme(true, "first")).unwrap();
    eventually("B heard A's claim", SOON, || acme_claim(&b).is_some()).await;
    unlink(&a, &[&b]).await;

    // B records the turn-off; later, A (still away) is changed and turned on again by hand.
    sleep(Duration::from_millis(10)).await;
    b.hub.turn_off_controller(Some("Acme"), a.id).unwrap();
    sleep(Duration::from_millis(10)).await;
    a.hub.set_controller(acme(true, "second")).unwrap();

    // Linked again: the newer action (A's) wins on both.
    link(&a, &b).await;
    eventually("B took A's newer claim", SOON, || {
        acme_claim(&b).is_some_and(|c| c.on && c.machine == a.id)
    })
    .await;
    sleep(Duration::from_millis(500)).await;
    assert!(a.runs_acme(), "A runs it");
    assert_eq!(a.acme().unwrap().settings.instructions, "second");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_off_for_a_machine_that_no_longer_runs_it_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let [a, b, c]: [Node; 3] = (members(dir.path(), &["alpha", "beta", "gamma"]).await)
        .try_into()
        .unwrap_or_else(|_| unreachable!());
    link(&a, &b).await;
    link(&b, &c).await;
    a.hub.set_controller(acme(true, "on A")).unwrap();
    eventually("B heard A's claim", SOON, || acme_claim(&b).is_some()).await;
    unlink(&a, &[&b]).await;
    // Meanwhile it moved to C: a window that still saw it on A is out of date.
    sleep(Duration::from_millis(10)).await;
    c.hub.set_controller(acme(true, "on C")).unwrap();
    eventually("B heard C's claim", SOON, || {
        acme_claim(&b).is_some_and(|cl| cl.on && cl.machine == c.id)
    })
    .await;
    let refused = b.hub.turn_off_controller(Some("Acme"), a.id).unwrap_err();
    assert_eq!(refused, "That controller runs on another machine now");
    assert!(c.runs_acme(), "C still runs it");
    // Nor for this machine itself.
    let refused = b.hub.turn_off_controller(Some("Acme"), b.id).unwrap_err();
    assert!(refused.contains("turn it off here"), "{refused}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_off_for_a_machine_outside_the_network_is_refused_and_records_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let [a, b]: [Node; 2] = (members(dir.path(), &["alpha", "beta"]).await)
        .try_into()
        .unwrap_or_else(|_| unreachable!());
    // Another network's machine (say, one reachable on the LAN): the claim could never get
    // there, so the window must not hear it worked.
    let stranger = Uuid::from_u128(0xdead_beef);
    let refused = b
        .hub
        .turn_off_controller(Some("Acme"), stranger)
        .unwrap_err();
    assert_eq!(
        refused,
        "That machine is not a member of this machine's network"
    );
    assert!(acme_claim(&b).is_none(), "nothing recorded");
    // A member is accepted, linked or not.
    b.hub.turn_off_controller(Some("Acme"), a.id).unwrap();
    assert!(acme_claim(&b).is_some_and(|c| c.machine == a.id && !c.on));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_window_turns_off_an_away_controller_and_sees_the_claim() {
    let dir = tempfile::tempdir().unwrap();
    let [a, b]: [Node; 2] = (members(dir.path(), &["alpha", "beta"]).await)
        .try_into()
        .unwrap_or_else(|_| unreachable!());
    link(&a, &b).await;
    a.hub.set_controller(acme(true, "Keep going.")).unwrap();
    eventually("B heard A's claim", SOON, || acme_claim(&b).is_some()).await;
    unlink(&a, &[&b]).await;

    let addr = b.addr.parse().unwrap();
    let (mut window, features) = connect_with_features(addr, TOKEN, &[FEATURE_CONTROLLERS]).await;
    assert!(
        features
            .iter()
            .any(|f| f == vilicus_protocol::FEATURE_REMOTE_CONTROLLER_OFF),
        "{features:?}"
    );
    send(
        &mut window,
        ClientMsg::TurnOffController {
            project: Some("Acme".into()),
            machine: a.id,
            request: 7,
        },
    )
    .await;
    let deadline = Instant::now() + WAIT;
    let (mut ok, mut seen) = (false, false);
    while !ok || !seen {
        match next(
            &mut window,
            deadline.saturating_duration_since(Instant::now()),
        )
        .await
        {
            Next::Msg(ServerMsg::Ok { request: 7 }) => ok = true,
            Next::Msg(ServerMsg::Error { message, .. }) => panic!("refused: {message}"),
            Next::Msg(ServerMsg::Controllers { claims, .. }) => {
                seen |= claims
                    .iter()
                    .any(|c| c.project.as_deref() == Some("acme") && c.machine == a.id && !c.on);
            }
            Next::Msg(_) => {}
            other => panic!("expected ok and the claims, got {other:?}"),
        }
    }
    link(&a, &b).await;
    eventually("A turned its Acme controller off", SOON, || !a.runs_acme()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pause_reaches_every_member_and_the_newest_wins() {
    let dir = tempfile::tempdir().unwrap();
    let [home, laptop, office]: [Node; 3] = (members(dir.path(), &["home", "laptop", "office"])
        .await)
        .try_into()
        .unwrap_or_else(|_| unreachable!());
    // Links only along the chain: home – laptop – office.
    link(&home, &laptop).await;
    link(&laptop, &office).await;
    let mut changes = office.hub.watch_controllers();
    changes.borrow_and_update();

    home.hub.set_paused(true);
    assert!(home.hub.paused());
    eventually("every member is paused", SOON, || {
        laptop.hub.paused() && office.hub.paused()
    })
    .await;
    assert!(changes.has_changed().unwrap(), "office's watch never moved");
    assert!(
        !home.linked_to(&office) && !office.linked_to(&home),
        "home and office linked after all"
    );
    office.hub.set_paused(false);
    eventually("every member resumed", SOON, || {
        !home.hub.paused() && !laptop.hub.paused()
    })
    .await;

    // Apart, home pauses, and then the office pauses and resumes: once linked again, the
    // office's resume (the newest) wins everywhere.
    unlink(&office, &[&laptop]).await;
    home.hub.set_paused(true);
    eventually("the laptop is paused", SOON, || laptop.hub.paused()).await;
    sleep(Duration::from_millis(10)).await;
    office.hub.set_paused(true);
    office.hub.set_paused(false);
    sleep(Duration::from_millis(500)).await;
    assert!(
        home.hub.paused() && !office.hub.paused(),
        "apart, nothing moved"
    );
    link(&laptop, &office).await;
    eventually("the newest wins everywhere", SOON, || {
        !home.hub.paused() && !laptop.hub.paused() && !office.hub.paused()
    })
    .await;
    sleep(Duration::from_secs(1)).await;
    assert!(
        !home.hub.paused() && !laptop.hub.paused() && !office.hub.paused(),
        "the older pause came back"
    );
}

fn is_controllers(msg: &ServerMsg) -> bool {
    matches!(msg, ServerMsg::Controllers { .. })
}

fn is_answer(msg: &ServerMsg) -> bool {
    matches!(
        msg,
        ServerMsg::Ok { .. }
            | ServerMsg::Error {
                request: Some(_),
                ..
            }
    )
}

/// Reads until the `ok` of `request` came and a `controllers` that satisfies `pred` (in either
/// order); that `controllers`' settings and pause.
async fn ok_and_controllers(
    ws: &mut Ws,
    request: u64,
    mut pred: impl FnMut(&[ControllerInfo], bool) -> bool,
) -> (Vec<ControllerInfo>, bool) {
    let (mut ok, mut seen) = (false, None);
    let deadline = Instant::now() + TIMEOUT;
    while !ok || seen.is_none() {
        match next(ws, deadline.saturating_duration_since(Instant::now())).await {
            Next::Msg(ServerMsg::Ok { request: r }) if r == request => ok = true,
            Next::Msg(ServerMsg::Error { message, .. }) => panic!("refused: {message}"),
            Next::Msg(ServerMsg::Controllers {
                controllers,
                paused,
                ..
            }) if pred(&controllers, paused) => seen = Some((controllers, paused)),
            Next::Msg(_) => {}
            other => panic!("expected ok and the controllers, got {other:?}"),
        }
    }
    seen.unwrap()
}

#[tokio::test]
async fn a_window_without_cron_keeps_a_schedules_cron_expression() {
    use vilicus_protocol::{FEATURE_CRON_SCHEDULES, PromptSchedule, ScheduleTarget};

    let dir = tempfile::tempdir().unwrap();
    let (addr, hub) = start_with(HubConfig {
        token: TOKEN.into(),
        hostname: "test-host".into(),
        shell: default_shell(),
        controllers_file: Some(dir.path().join("controllers.toml")),
        ..Default::default()
    })
    .await;
    let folder = dir.path().join("Acme");
    std::fs::create_dir_all(&folder).unwrap();
    hub.set_project(
        ProjectInfo {
            description: String::new(),
            name: "Acme".into(),
            color: "#7C6CF2".into(),
            folder: folder.to_string_lossy().into_owned(),
            direnv: false,
        },
        None,
    )
    .unwrap();
    let schedule = PromptSchedule {
        id: Uuid::new_v4(),
        enabled: true,
        minutes: 1440,
        target: ScheduleTarget::Controller,
        prompt: "Digest".into(),
        skip_permissions: Some(true),
        cron: Some("0 9 * * 1-5".into()),
    };
    let mut settings = acme(false, "");
    settings.schedules = Some(vec![schedule.clone()]);
    hub.set_controller(settings.clone()).unwrap();
    let stored_cron = || {
        hub.controllers()[0].settings.schedules.clone().unwrap()[0]
            .cron
            .clone()
    };

    // An older window saves the list without the expression it doesn't know: it stays.
    let (mut old, _) = connect_with_features(addr, TOKEN, &[FEATURE_CONTROLLERS]).await;
    let mut edited = settings.clone();
    edited.schedules = Some(vec![PromptSchedule {
        prompt: "Morning digest".into(),
        cron: None,
        ..schedule.clone()
    }]);
    let set = |settings, request| ClientMsg::SetController { settings, request };
    send(&mut old, set(edited.clone(), 1)).await;
    ok_and_controllers(&mut old, 1, |all, _| {
        all[0].settings.schedules.as_ref().unwrap()[0].prompt == "Morning digest"
    })
    .await;
    assert_eq!(stored_cron().as_deref(), Some("0 9 * * 1-5"));

    // A window that knows cron clears it.
    let (mut new, _) =
        connect_with_features(addr, TOKEN, &[FEATURE_CONTROLLERS, FEATURE_CRON_SCHEDULES]).await;
    send(&mut new, set(edited, 2)).await;
    ok_and_controllers(&mut new, 2, |all, _| {
        all[0].settings.schedules.as_ref().unwrap()[0]
            .cron
            .is_none()
    })
    .await;
    assert_eq!(stored_cron(), None);
}

#[tokio::test]
async fn a_controllers_window_gets_settings_and_pause() {
    let dir = tempfile::tempdir().unwrap();
    let (addr, hub) = start_with(HubConfig {
        token: TOKEN.into(),
        hostname: "test-host".into(),
        shell: default_shell(),
        controllers_file: Some(dir.path().join("controllers.toml")),
        ..Default::default()
    })
    .await;
    let folder = dir.path().join("Acme");
    std::fs::create_dir_all(&folder).unwrap();
    let project = ProjectInfo {
        description: String::new(),
        name: "Acme".into(),
        color: "#7C6CF2".into(),
        folder: folder.to_string_lossy().into_owned(),
        direnv: false,
    };
    hub.set_project(project, None).unwrap();
    hub.set_controller(acme(true, "Carry on.")).unwrap();

    // At login: the settings and the pause.
    let (mut window, _) = connect_with_features(addr, TOKEN, &[FEATURE_CONTROLLERS]).await;
    match recv_until(&mut window, is_controllers, TIMEOUT).await {
        Some(ServerMsg::Controllers {
            controllers,
            paused,
            ..
        }) => {
            assert_eq!(controllers, hub.controllers());
            assert_eq!(controllers.len(), 1, "{controllers:?}");
            let settings = &controllers[0].settings;
            assert!(settings.on && settings.instructions == "Carry on.");
            assert!(!paused);
        }
        other => panic!("expected the controllers, got {other:?}"),
    }
    let (mut old, _) = connect_with_features(addr, TOKEN, &[FEATURE_PROJECTS]).await;

    // A change: `ok`, and the settings as they are now.
    let set = ClientMsg::SetController {
        settings: acme(false, "Wait for me."),
        request: 1,
    };
    send(&mut window, set).await;
    let (controllers, paused) =
        ok_and_controllers(&mut window, 1, |all, _| all.iter().any(|c| !c.settings.on)).await;
    assert_eq!(controllers[0].settings, acme(false, "Wait for me."));
    assert!(!paused);
    // Pause: `ok`, and paused.
    send(
        &mut window,
        ClientMsg::SetPaused {
            paused: true,
            request: 2,
        },
    )
    .await;
    ok_and_controllers(&mut window, 2, |_, paused| paused).await;
    assert!(hub.paused());
    // Bad settings are refused with why, and change nothing.
    let mut bad = acme(true, "Carry on.");
    bad.summary_time = "9".into();
    send(
        &mut window,
        ClientMsg::SetController {
            settings: bad,
            request: 3,
        },
    )
    .await;
    match recv_until(&mut window, is_answer, TIMEOUT).await {
        Some(ServerMsg::Error {
            message,
            request: Some(3),
            ..
        }) => assert_eq!(message, "Summary time must look like 09:00"),
        other => panic!("expected the refusal, got {other:?}"),
    }
    assert_eq!(hub.controllers()[0].settings, acme(false, "Wait for me."));

    // A window without the feature hears of none of it, and can change none of it.
    let refusals = [
        ClientMsg::SetPaused {
            paused: false,
            request: 4,
        },
        ClientMsg::SetController {
            settings: acme(true, "Go."),
            request: 5,
        },
    ];
    for (request, msg) in (4..).zip(refusals) {
        send(&mut old, msg).await;
        match recv_until(&mut old, |m| is_controllers(m) || is_answer(m), TIMEOUT).await {
            Some(ServerMsg::Error {
                message,
                request: Some(r),
                ..
            }) if r == request => assert_eq!(message, NO_FEATURE),
            other => panic!("expected the refusal, got {other:?}"),
        }
    }
    let heard = recv_until(&mut old, is_controllers, Duration::from_millis(500)).await;
    assert!(heard.is_none(), "{heard:?}");
    assert!(hub.paused());
    assert_eq!(hub.controllers()[0].settings, acme(false, "Wait for me."));
}

// --- Starting and keeping controllers running ------------------------------------------------

const FAKE: &str = env!("CARGO_BIN_EXE_fake_claude");
const RESTARTED: &str =
    "[Vilicus] You were restarted; read the feed and list your sessions before doing anything.";
const KEEPS_ENDING: &str =
    "Acme controller keeps ending; open it to see why, then turn it off and on again";

/// The supervisor checks every 100 ms; 3 restarts within `window` and it gives up; a failed
/// start is tried again after 500 ms; a late host is waited for 2 s.
fn timing(window: Duration) -> ControllerTiming {
    ControllerTiming {
        check_every: Duration::from_millis(100),
        restart_limit: 3,
        restart_window: window,
        start_retry: Duration::from_millis(500),
        late_wait: Duration::from_secs(2),
    }
}

/// Sunday 2026-11-29 12:00 UTC: no summary is due on a Sunday.
const SUNDAY_NOON: u64 = 1_795_953_600_000;
/// Monday 2026-11-30 08:59 UTC.
const MONDAY_0859: u64 = 1_796_029_140_000;
const MINUTE: u64 = 60_000;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;

/// A test clock on a Sunday, when no summary is due.
fn weekend() -> Arc<TestClock> {
    Arc::new(TestClock::new(SUNDAY_NOON))
}

/// A background part that runs controllers: the fake Claude with `args`, logging to `log`, and
/// project Acme in a folder of its own, its time from `clock` (a Sunday until a test sets it).
/// Dropped, it turns every controller off first (so the supervisor starts nothing more), then
/// ends every session.
struct Rig {
    hub: TestHub,
    dir: tempfile::TempDir,
    log: PathBuf,
    clock: Arc<TestClock>,
}

impl Rig {
    fn new(args: &str, timing: ControllerTiming) -> Rig {
        Rig::with(args, timing, |_| {})
    }

    /// As `new`, with `change` made to the Claude sessions' config.
    fn with(args: &str, timing: ControllerTiming, change: impl FnOnce(&mut ClaudeConfig)) -> Rig {
        Rig::build(args, timing, change, SUNDAY_NOON, |_, _| {})
    }

    /// As `with`, its clock starting at `at`, and `prepare` run with its folder and the
    /// background part's config just before the background part starts.
    fn build(
        args: &str,
        timing: ControllerTiming,
        change: impl FnOnce(&mut ClaudeConfig),
        at: u64,
        prepare: impl FnOnce(&Path, &mut HubConfig),
    ) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("controller.log");
        let mut claude = ClaudeConfig {
            claude_exe: FAKE.into(),
            hook_args: vec!["--fake-hook".into()],
            controller_args: format!("{args} --fake-log '{}'", log.display()),
            hold_after_input: Duration::from_secs(1),
            ..ClaudeConfig::new(
                dir.path().join("claude"),
                channel::scratch_pipe_name("hooks"),
                PathBuf::from(FAKE),
            )
        };
        change(&mut claude);
        let clock = Arc::new(TestClock::new(at));
        let mut cfg = HubConfig {
            token: TOKEN.into(),
            hostname: "test-host".into(),
            shell: default_shell(),
            claude: Some(claude),
            controllers_file: Some(dir.path().join("controllers.toml")),
            controller_timing: timing,
            clock: Some(clock.clone()),
            ..Default::default()
        };
        prepare(dir.path(), &mut cfg);
        let hub = TestHub::new(cfg);
        let folder = dir.path().join("Acme");
        std::fs::create_dir_all(&folder).unwrap();
        let project = ProjectInfo {
            description: String::new(),
            name: "Acme".into(),
            color: "#7C6CF2".into(),
            folder: folder.to_string_lossy().into_owned(),
            direnv: false,
        };
        // Unless `prepare` defined it already.
        if hub.projects().is_empty() {
            hub.set_project(project, None).unwrap();
        }
        Rig {
            hub,
            dir,
            log,
            clock,
        }
    }

    fn acme_folder(&self) -> PathBuf {
        self.dir.path().join("Acme")
    }

    /// `<claude dir>\controllers\<id>.<ext>`: a start file of session `id`.
    fn start_file(&self, id: Uuid, ext: &str) -> PathBuf {
        let name = format!("{id}.{ext}");
        self.dir
            .path()
            .join("claude")
            .join("controllers")
            .join(name)
    }

    /// The controller of `project` (`None`: the root) as this machine has it.
    fn controller(&self, project: Option<&str>) -> ControllerInfo {
        let all = self.hub.controllers();
        let found = all
            .iter()
            .find(|c| c.settings.project.as_deref() == project);
        found
            .cloned()
            .unwrap_or_else(|| panic!("no {project:?} in {all:?}"))
    }

    /// The live session of the controller of `project`, once it has one other than `not`.
    fn started(&self, project: Option<&str>, not: Option<Uuid>, within: Duration) -> Uuid {
        until(within, "a controller session", || {
            (self.controller(project).session).filter(|id| Some(*id) != not)
        })
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        for c in self.hub.controllers() {
            if c.settings.on {
                let off = ControllerSettings {
                    on: false,
                    ..c.settings
                };
                let _ = self.hub.set_controller(off);
            }
        }
    }
}

/// What `f` returns once it is `Some`; panics after `limit`.
fn until<T>(limit: Duration, what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = std::time::Instant::now() + limit;
    loop {
        if let Some(found) = f() {
            return found;
        }
        assert!(std::time::Instant::now() < deadline, "never {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Session `id` as listed now.
fn listed(hub: &Hub, id: Uuid) -> Option<SessionInfo> {
    hub.list().into_iter().find(|s| s.id == id)
}

/// Session `id`'s Claude info, once it satisfies `pred`.
fn claude_until(hub: &Hub, id: Uuid, what: &str, pred: impl Fn(&ClaudeInfo) -> bool) -> ClaudeInfo {
    until(TIMEOUT, what, || {
        listed(hub, id).and_then(|s| s.claude).filter(&pred)
    })
}

fn state_until(hub: &Hub, id: Uuid, state: ClaudeState) -> ClaudeInfo {
    claude_until(hub, id, &format!("{state:?}"), |c| c.state == state)
}

/// The lines the fake logged to `file` that start with `prefix`, without it.
fn logged(file: &Path, prefix: &str) -> Vec<String> {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.strip_prefix(prefix))
        .map(str::to_owned)
        .collect()
}

/// The prompts the fake logged, in order (line breaks as `⏎`).
fn prompts(file: &Path) -> Vec<String> {
    logged(file, "prompt: ")
}

#[test]
fn a_switched_on_controller_starts_in_its_project() {
    let rig = Rig::new("", timing(Duration::from_secs(600)));
    let instructions = "Deploy to staging alone.\nProduction: ask first.";
    rig.hub.set_controller(acme(true, instructions)).unwrap();
    let id = rig.started(Some("Acme"), None, TIMEOUT);

    let info = listed(&rig.hub, id).expect("listed");
    let role = info.claude.as_ref().map(|c| c.role);
    assert_eq!(role, Some(ClaudeRole::Controller));
    assert_eq!(info.project.as_deref(), Some("Acme"));
    assert_eq!(info.task.as_deref(), Some("Controller"));
    assert_eq!(info.cwd, rig.acme_folder().to_string_lossy());

    let first = until(TIMEOUT, "the automatic first prompt", || {
        prompts(&rig.log).into_iter().next()
    });
    assert!(first.starts_with("[Vilicus] "), "{first}");
    assert!(
        first.contains("carry out your saved project instructions"),
        "{first}"
    );

    // The fake logs all its startup arguments before it accepts the first prompt.
    let md = rig.start_file(id, "md");
    let json = rig.start_file(id, "mcp.json");
    let args = logged(&rig.log, "arg: ");
    let after = |flag: &str| {
        let at = args.iter().position(|a| a == flag);
        at.and_then(|at| args.get(at + 1)).cloned()
    };
    let md_arg = after("--append-system-prompt-file");
    assert_eq!(md_arg, Some(md.to_string_lossy().into_owned()), "{args:?}");
    let json_arg = after("--mcp-config");
    assert_eq!(
        json_arg,
        Some(json.to_string_lossy().into_owned()),
        "{args:?}"
    );
    assert!(args.iter().any(|a| a == "--dangerously-skip-permissions"));
    let plugin = PathBuf::from(after("--plugin-dir").expect("the skill"));
    assert!(plugin.ends_with("claude/skills/project"), "{plugin:?}");
    let skill = plugin.join("skills/using-vilicus-mcp/SKILL.md");
    let skill = std::fs::read_to_string(skill).unwrap();
    assert!(skill.contains("# Vilicus MCP tools for a project controller"));

    let prompt = std::fs::read_to_string(&md).unwrap();
    let user = format!("## Your instructions from the user\n\n{instructions}");
    assert!(prompt.contains(&user), "{prompt}");
    let config = std::fs::read_to_string(&json).unwrap();
    assert!(
        config.contains(r#""args":["mcp","--project","Acme"]"#),
        "{config}"
    );
    let parsed: serde_json::Value = serde_json::from_str(&config).unwrap();
    let server = &parsed["mcpServers"]["vilicus"];
    assert_eq!(server["type"], "stdio");
    assert_eq!(server["command"], FAKE);

    // Saving a different assignment replaces the stale role context.
    rig.hub
        .set_controller(acme(true, "Review requested PRs every hour."))
        .unwrap();
    let next = rig.started(Some("Acme"), Some(id), TIMEOUT);
    let prompt = std::fs::read_to_string(rig.start_file(next, "md")).unwrap();
    assert!(prompt.contains("Review requested PRs every hour."));
    assert!(!prompt.contains(instructions));
}

#[test]
fn root_schedules_and_feed_replies_reach_codex_after_a_completed_turn() {
    use vilicus_protocol::{AgentProvider, PromptSchedule, ScheduleTarget};

    let rig = Rig::with("", summary_timing(), |cfg| {
        let exe = cfg.dir.with_file_name("codex.exe");
        std::fs::copy(FAKE, &exe).unwrap();
        cfg.codex_exe = exe.display().to_string();
        // Codex's arguments are read by Windows' rules, which know only double quotes.
        let log = cfg.dir.with_file_name("controller.log");
        cfg.controller_args = format!("--fake-log \"{}\"", log.display());
    });
    let mut settings = acme(true, "");
    settings.project = None;
    settings.folder = Some(rig.dir.path().to_string_lossy().into_owned());
    settings.provider = AgentProvider::Codex;
    settings.schedules = Some(vec![PromptSchedule {
        cron: None,
        id: Uuid::new_v4(),
        enabled: true,
        minutes: 60,
        target: ScheduleTarget::Controller,
        prompt: "Review open PRs".into(),
        skip_permissions: None,
    }]);
    rig.hub.set_controller(settings).unwrap();
    let controller = rig.started(None, None, TIMEOUT);
    for pass in 1..=2 {
        rig.clock.advance(Duration::from_secs(3600));
        until(
            TIMEOUT,
            &format!("Codex completed scheduled review {pass}"),
            || {
                let agent = listed(&rig.hub, controller)?.codex?;
                (agent.turns == pass && agent.state == ClaudeState::Idle && agent.queued.is_empty())
                    .then_some(())
            },
        );
    }
    // Its start hook gives it its role and names the root's skill, in one context.
    let answer: serde_json::Value = serde_json::from_str(&logged(&rig.log, "start: ")[0]).unwrap();
    let context = answer["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    let (role, skill) = context.split_once("## Vilicus skill").expect("the skill");
    assert!(role.starts_with("You are the root controller"), "{role}");
    let file = skill.split_once("(file: ").unwrap().1.trim_end();
    let file = PathBuf::from(file.strip_suffix(')').unwrap());
    assert!(file.starts_with(rig.dir.path()), "{file:?}");
    let skill = std::fs::read_to_string(file).unwrap();
    assert!(skill.contains("# Vilicus MCP tools for the root controller"));

    let history = rig.hub.turns(None, Some(controller), None);
    let turns = &history[0].turns;
    assert_eq!(turns.len(), 2);
    assert!(turns.iter().all(|t| t.prompt.ends_with("Review open PRs")));

    let question = NewEntry {
        project: None,
        author: FeedAuthor::Root,
        kind: FeedKind::NeedsYou,
        text: "Continue the review?".into(),
        task: None,
        links: Vec::new(),
        session: None,
    };
    let entry = rig.hub.post(question, Some(controller)).unwrap();
    rig.hub.reply_feed(entry.id, "yes").unwrap();
    until(SOON, "the submitted feed reply", || {
        let history = rig.hub.turns(None, Some(controller), None);
        let turn = history.first()?.turns.get(2)?;
        (turn.prompt == "[from you, about \"Continue the review?\"] yes").then_some(())
    });
}

#[test]
fn a_cron_schedule_runs_at_the_local_times_it_names() {
    use vilicus_protocol::{PromptSchedule, ScheduleAction, SchedulePatch, ScheduleTarget};

    let rig = Rig::new("", summary_timing());
    let mut settings = acme(true, "");
    settings.project = None;
    settings.folder = Some(rig.dir.path().to_string_lossy().into_owned());
    let id = Uuid::new_v4();
    settings.schedules = Some(vec![PromptSchedule {
        id,
        enabled: true,
        minutes: 5,
        target: ScheduleTarget::Controller,
        prompt: "Morning check".into(),
        skip_permissions: None,
        cron: Some(" 0 9 * * 1-5 ".into()),
    }]);
    rig.hub.set_controller(settings).unwrap();
    rig.started(None, None, TIMEOUT);
    let status = |rig: &Rig| rig.controller(None).schedule_status[&id].clone();
    // Stored trimmed, and due at 09:00 on Monday (the test clock is UTC), not in 5 minutes.
    let stored = rig.controller(None).settings.schedules.unwrap();
    assert_eq!(stored[0].cron.as_deref(), Some("0 9 * * 1-5"));
    let monday_nine = MONDAY_0859 + MINUTE;
    assert_eq!(status(&rig).next_at, monday_nine);
    rig.clock.set(MONDAY_0859);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(status(&rig).last_result, None);
    rig.clock.set(monday_nine);
    until(TIMEOUT, "the cron run on Monday at 09:00", || {
        let status = status(&rig);
        status.last_result.is_some().then_some(status)
    });
    assert_eq!(status(&rig).next_at, monday_nine + DAY);
    // Back to an interval: due 5 minutes from now.
    rig.hub
        .schedule_action(
            None,
            ScheduleAction::Update {
                id,
                patch: SchedulePatch {
                    cron: Some(String::new()),
                    ..Default::default()
                },
            },
        )
        .unwrap();
    assert_eq!(
        rig.controller(None).settings.schedules.unwrap()[0].cron,
        None
    );
    assert_eq!(status(&rig).next_at, monday_nine + 5 * MINUTE);
    // A bad expression is refused and changes nothing.
    let refused = rig.hub.schedule_action(
        None,
        ScheduleAction::Update {
            id,
            patch: SchedulePatch {
                cron: Some("0 25 * * *".into()),
                ..Default::default()
            },
        },
    );
    assert!(refused.unwrap_err().contains("hour"));
}

#[test]
fn three_worker_reports_queued_after_codex_stop_are_acknowledged() {
    let rig = Rig::with("", summary_timing(), |cfg| {
        let exe = cfg.dir.with_file_name("codex.exe");
        std::fs::copy(FAKE, &exe).unwrap();
        cfg.codex_exe = exe.display().to_string();
    });
    let mut settings = acme(true, "Review worker reports");
    settings.provider = vilicus_protocol::AgentProvider::Codex;
    rig.hub.set_controller(settings).unwrap();
    let id = rig.started(Some("Acme"), None, TIMEOUT);
    until(TIMEOUT, "the first completed controller turn", || {
        let agent = listed(&rig.hub, id)?.codex?;
        (agent.state == ClaudeState::Idle && agent.turns == 1).then_some(())
    });
    let reports = [
        format!(
            "Acme · \"Build\" (Box, 1982) finished: {}…",
            "x".repeat(300)
        ),
        "Acme · \"Tests\" (Box, 1983) finished: All passed".into(),
        "Acme · problem: Worker disconnected".into(),
    ];
    for report in &reports {
        rig.hub
            .queue_message(id, MessageFrom::Vilicus, report.clone(), true)
            .unwrap();
    }
    let turns = until(TIMEOUT, "all three reports submitted and answered", || {
        let history = rig.hub.turns(None, Some(id), None);
        let turns = history.first()?.turns.get(1..)?;
        let lines: usize = turns.iter().map(|t| t.prompt.lines().count()).sum();
        (lines >= reports.len() && turns.iter().all(|t| t.reply.is_some())).then(|| turns.to_vec())
    });
    let received: Vec<_> = turns.iter().map(|t| t.prompt.as_str()).collect();
    let expected = reports.map(|s| format!("[Vilicus] {s}")).join("\n");
    assert_eq!(received.join("\n"), expected);
    assert!(turns.iter().all(|t| t.from == MessageFrom::Vilicus));
    assert!(rig.hub.test_failures().is_empty());
    assert!(
        listed(&rig.hub, id)
            .unwrap()
            .codex
            .unwrap()
            .queued
            .is_empty()
    );
}

#[test]
fn project_controller_schedule_starts_a_worker_while_the_controller_is_busy() {
    use vilicus_protocol::{PromptSchedule, ScheduleAction, ScheduleTarget};

    let rig = Rig::with("--fake-work-ms 60000", summary_timing(), |cfg| {
        let exe = cfg.dir.with_file_name("codex.exe");
        std::fs::copy(FAKE, &exe).unwrap();
        cfg.codex_exe = exe.display().to_string();
    });
    let schedule = PromptSchedule {
        cron: None,
        id: Uuid::new_v4(),
        enabled: true,
        minutes: 5,
        target: ScheduleTarget::Controller,
        prompt: "Check open reviews".into(),
        skip_permissions: None,
    };
    let mut settings = acme(true, "Read the feed");
    settings.provider = vilicus_protocol::AgentProvider::Codex;
    settings.schedules = Some(vec![schedule.clone()]);
    rig.hub.set_controller(settings).unwrap();
    let owner = rig.started(Some("Acme"), None, TIMEOUT);
    until(TIMEOUT, "the busy Codex controller", || {
        (listed(&rig.hub, owner)?.codex?.state == ClaudeState::Working).then_some(())
    });
    let run = |previous| {
        let worker = until(TIMEOUT, "a fresh worker for the project schedule", || {
            rig.hub.list().into_iter().find(|s| {
                Some(s.id) != previous
                    && s.project.as_deref() == Some("Acme")
                    && s.codex
                        .as_ref()
                        .is_some_and(|c| c.role == ClaudeRole::Worker && c.turns == 1)
            })
        });
        let history = rig.hub.turns(None, Some(worker.id), None);
        assert_eq!(
            history[0].turns[0].prompt,
            "[Acme controller] Check open reviews"
        );
        assert!(
            !worker
                .command
                .contains("--dangerously-bypass-approvals-and-sandbox")
        );
        worker.id
    };
    rig.clock.advance(Duration::from_secs(300));
    let first = run(None);
    rig.hub
        .schedule_action(Some("Acme"), ScheduleAction::Run { id: schedule.id })
        .unwrap();
    let second = run(Some(first));
    let agent = listed(&rig.hub, owner).unwrap().codex.unwrap();
    assert_eq!(agent.state, ClaudeState::Working);
    assert!(agent.queued.is_empty());
    until(TIMEOUT, "both completed scheduled workers closed", || {
        [first, second]
            .iter()
            .all(|id| listed(&rig.hub, *id).is_none())
            .then_some(())
    });
    for id in [first, second] {
        let history = rig.hub.turns(None, Some(id), None);
        assert!(history[0].turns[0].reply.is_some());
    }
}

#[test]
fn scheduled_sessions_apply_provider_and_permission_options() {
    use vilicus_protocol::{AgentProvider, PromptSchedule, ScheduleTarget};

    let rig = Rig::with("", summary_timing(), |cfg| {
        let exe = cfg.dir.with_file_name("codex.exe");
        std::fs::copy(FAKE, &exe).unwrap();
        cfg.codex_exe = exe.display().to_string();
    });
    let schedule = |target, skip_permissions| PromptSchedule {
        cron: None,
        id: Uuid::new_v4(),
        enabled: true,
        minutes: 5,
        target,
        prompt: "Check open reviews".into(),
        skip_permissions: Some(skip_permissions),
    };
    let mut settings = acme(true, "");
    settings.provider = AgentProvider::Codex;
    settings.codex_skip_permissions = false;
    settings.schedules = Some(vec![
        // The project default overrides the controller's own setting.
        schedule(ScheduleTarget::Controller, true),
        schedule(
            ScheduleTarget::NewSession {
                task: "Logs".into(),
                provider: AgentProvider::Claude,
            },
            false,
        ),
        schedule(
            ScheduleTarget::NewSession {
                task: "Reviews".into(),
                provider: AgentProvider::Codex,
            },
            false,
        ),
    ]);
    rig.hub.set_controller(settings).unwrap();
    let owner = rig.started(Some("Acme"), None, TIMEOUT);
    let skip_update = r#""-c" "check_for_update_on_startup=false""#;
    assert!(
        !listed(&rig.hub, owner)
            .unwrap()
            .command
            .contains(skip_update)
    );
    rig.clock.advance(Duration::from_secs(300));
    let worker = |what: &str, task: &dyn Fn(&str) -> bool| {
        until(TIMEOUT, what, || {
            rig.hub
                .list()
                .into_iter()
                .find(|s| s.task.as_deref().is_some_and(task))
        })
    };
    let codex = worker("the project-default worker", &|t| {
        t.starts_with("Scheduled ")
    });
    assert!(codex.command.contains(skip_update), "{}", codex.command);
    assert!(
        codex
            .command
            .contains("--dangerously-bypass-approvals-and-sandbox"),
        "{}",
        codex.command
    );
    let claude = worker("the Logs worker", &|t| t == "Logs");
    assert!(!claude.command.contains("check_for_update_on_startup"));
    assert!(
        !claude.command.contains("--dangerously-skip-permissions"),
        "{}",
        claude.command
    );
    let reviews = worker("the Reviews worker", &|t| t == "Reviews");
    assert!(reviews.command.contains(skip_update), "{}", reviews.command);
    assert!(
        !reviews
            .command
            .contains("--dangerously-bypass-approvals-and-sandbox")
    );
}

#[test]
fn controller_scheduler_starts_a_worker_then_reuses_it_after_resume() {
    use vilicus_protocol::{AgentProvider, PromptSchedule, ScheduleTarget};

    let rig = Rig::new("", summary_timing());
    let owner = rig.acme_running();
    let mut schedule = PromptSchedule {
        cron: None,
        id: Uuid::new_v4(),
        enabled: true,
        minutes: 5,
        target: ScheduleTarget::NewSession {
            task: "PR review".into(),
            provider: AgentProvider::Claude,
        },
        prompt: "Check open reviews".into(),
        skip_permissions: None,
    };
    let save = |schedule: &PromptSchedule| {
        let mut settings = acme(true, "");
        settings.schedules = Some(vec![schedule.clone()]);
        rig.hub.set_controller(settings).unwrap();
    };
    save(&schedule);
    rig.clock.advance(Duration::from_secs(5 * 60));
    let worker = until(TIMEOUT, "a scheduled worker", || {
        rig.hub
            .list()
            .into_iter()
            .find(|s| s.task.as_deref() == Some("PR review"))
    });
    assert!(worker.command.contains("--dangerously-skip-permissions"));
    let worker = worker.id;
    claude_until(&rig.hub, worker, "the first scheduled prompt", |c| {
        c.state == ClaudeState::Idle && c.turns == 1
    });
    schedule.target = ScheduleTarget::Worker { session: worker };
    schedule.prompt = "Check for new reviews".into();
    save(&schedule);
    rig.hub.set_paused(true);
    rig.clock.advance(Duration::from_secs(40 * 60));
    std::thread::sleep(Duration::from_millis(200));
    let paused = rig.controller(Some("Acme"));
    assert_eq!(paused.session, Some(owner));
    assert_eq!(paused.schedule_status[&schedule.id].last_result, None);
    rig.hub.set_paused(false);
    claude_until(&rig.hub, worker, "one catch-up pass", |c| {
        c.state == ClaudeState::Idle && c.turns == 2
    });
    let history = rig.hub.turns(None, Some(worker), None);
    assert!(history[0].turns[1].prompt.ends_with(&schedule.prompt));
    let result = rig.controller(Some("Acme"));
    assert_eq!(
        result.schedule_status[&schedule.id].last_result.as_deref(),
        Some("Queued in worker")
    );
    let trigger = || {
        rig.hub.schedule_action(
            Some("Acme"),
            vilicus_protocol::ScheduleAction::Run { id: schedule.id },
        )
    };
    let next_at = result.schedule_status[&schedule.id].next_at;
    trigger().unwrap();
    claude_until(&rig.hub, worker, "an early manual run", |c| {
        c.state == ClaudeState::Idle && c.turns == 3
    });
    assert_eq!(
        rig.controller(Some("Acme")).schedule_status[&schedule.id].next_at,
        next_at
    );
    schedule.enabled = false;
    save(&schedule);
    rig.clock.advance(Duration::from_secs(40 * 60));
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        rig.controller(Some("Acme")).schedule_status[&schedule.id].last_result,
        None
    );
    rig.hub.set_paused(true);
    assert!(trigger().is_err());
    rig.hub.set_paused(false);
    trigger().unwrap();
    claude_until(
        &rig.hub,
        worker,
        "one manual run with recurrence disabled",
        |c| c.state == ClaudeState::Idle && c.turns == 4,
    );
    assert!(!rig.controller(Some("Acme")).schedule_status[&schedule.id].run_requested);
}

#[test]
fn scheduled_passes_reach_the_same_worker_and_stop_with_the_controller() {
    let rig = Rig::new("", summary_timing());
    let controller = rig.acme_running();
    let text = "Review outstanding PRs.";
    let sender = MessageFrom::Controller {
        project: "Acme".into(),
    };
    let worker = rig
        .hub
        .spawn(vilicus_helper::hub::SpawnRequest {
            project: Some("Acme".into()),
            task: Some("Review PRs".into()),
            cols: 100,
            rows: 30,
            claude: Some(vilicus_protocol::ClaudeSpawn {
                skip_permissions: true,
                prompt: Some(text.into()),
                from: Some(sender.clone()),
                args: String::new(),
            }),
            ..Default::default()
        })
        .unwrap()
        .id;
    rig.hub
        .set_task_repeat(controller, worker, 30, text.into())
        .unwrap();

    for pass in 1..=3 {
        claude_until(&rig.hub, worker, "a completed review pass", |c| {
            c.state == ClaudeState::Idle && c.turns == pass
        });
        if pass < 3 {
            rig.clock.advance(Duration::from_secs(30 * 60));
        }
    }
    let history = rig.hub.turns(None, Some(worker), None);
    for turn in &history[0].turns {
        assert_eq!(turn.from, sender);
        assert!(turn.prompt.ends_with(text));
    }
    rig.hub.set_controller(acme(false, "")).unwrap();
    rig.clock.advance(Duration::from_secs(30 * 60));
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(rig.hub.turns(None, Some(worker), None)[0].turns.len(), 3);
}

/// A worker the controller started with an assignment, and the fake Claude's extra `args`.
fn assigned_worker(rig: &Rig, args: &str) -> Uuid {
    rig.hub
        .spawn(vilicus_helper::hub::SpawnRequest {
            project: Some("Acme".into()),
            task: Some("Review PRs".into()),
            cols: 100,
            rows: 30,
            claude: Some(vilicus_protocol::ClaudeSpawn {
                skip_permissions: true,
                prompt: Some("Review outstanding PRs.".into()),
                from: Some(MessageFrom::Controller {
                    project: "Acme".into(),
                }),
                args: args.into(),
            }),
            ..Default::default()
        })
        .unwrap()
        .id
}

#[test]
fn a_finished_worker_waits_for_its_background_task_and_its_follow_up_turn() {
    let rig = Rig::new("", summary_timing());
    rig.acme_running();
    let worker = assigned_worker(&rig, "--fake-background-ms 6000");
    claude_until(&rig.hub, worker, "the first reply", |c| {
        c.state == ClaudeState::Idle && c.turns == 1
    });
    // Well past the 3 s settle and the supervisor's 1 s checks: the background task runs on.
    std::thread::sleep(Duration::from_millis(4500));
    assert!(
        listed(&rig.hub, worker).is_some(),
        "closed while its background task ran"
    );
    // Claude Code submits the task's notification; the follow-up turn runs, then it closes.
    until(TIMEOUT, "the finished worker closed", || {
        listed(&rig.hub, worker).is_none().then_some(())
    });
    let turns = &rig.hub.turns(None, Some(worker), None)[0].turns;
    assert_eq!(turns.len(), 2);
    assert!(turns[1].prompt.starts_with("<task-notification>"));
    assert!(turns[1].reply.is_some());
}

#[test]
fn a_finished_worker_without_background_tasks_closes() {
    let rig = Rig::new("", summary_timing());
    rig.acme_running();
    let worker = assigned_worker(&rig, "");
    until(TIMEOUT, "the finished worker closed", || {
        listed(&rig.hub, worker).is_none().then_some(())
    });
    let turns = &rig.hub.turns(None, Some(worker), None)[0].turns;
    assert_eq!(turns.len(), 1);
    assert!(turns[0].reply.is_some());
}

#[test]
fn a_controller_that_ends_comes_back_with_the_restart_message() {
    let rig = Rig::with("", timing(Duration::from_secs(600)), |cfg| {
        cfg.hold_after_input = Duration::from_secs(60);
    });
    rig.hub.set_controller(acme(true, "")).unwrap();
    let first = rig.started(Some("Acme"), None, TIMEOUT);
    state_until(&rig.hub, first, ClaudeState::Idle);

    // Queue four reports while the operator is editing the outgoing controller's prompt.
    assert!(rig.hub.write(first, b"/exit".to_vec()));
    let mut reports = Vec::new();
    for n in 1..=4 {
        let id = rig
            .hub
            .queue_message(first, MessageFrom::Vilicus, format!("report {n}"), true)
            .unwrap();
        reports.push((first, id));
    }
    assert!(rig.hub.write(first, b"\r".to_vec()));
    let second = rig.started(Some("Acme"), Some(first), Duration::from_secs(3));
    assert!(listed(&rig.hub, second).is_some());
    // The ended one is closed (its shell ran on), and its start files are gone.
    assert!(listed(&rig.hub, first).is_none());
    assert!(!rig.start_file(first, "md").exists());
    assert!(!rig.start_file(first, "mcp.json").exists());
    assert!(rig.start_file(second, "md").exists());

    let typed = until(TIMEOUT, "the first prompt", || {
        prompts(&rig.log).into_iter().next()
    });
    assert_eq!(typed, RESTARTED);
    // The fake logs the prompt before its hook tells the background part.
    let turn = until(TIMEOUT, "the first turn", || {
        let sessions = rig.hub.turns(None, Some(second), None);
        sessions.into_iter().next()?.turns.into_iter().next()
    });
    assert_eq!(turn.from, MessageFrom::Vilicus);
    assert_eq!(rig.hub.test_failures(), reports);
    assert!(!rig.controller(Some("Acme")).gave_up);
}

#[test]
fn a_renamed_controller_runs_on_and_its_name_outlives_a_restart() {
    let rig = Rig::new("", timing(Duration::from_secs(600)));
    rig.hub.set_controller(acme(true, "")).unwrap();
    let first = rig.started(Some("Acme"), None, TIMEOUT);
    state_until(&rig.hub, first, ClaudeState::Idle);
    let name = |id| listed(&rig.hub, id).unwrap().task.unwrap();
    assert_eq!(name(first), "Controller");
    rig.hub.set_task(first, "Release boss").unwrap();
    // Several checks of the supervisor later it is still the one that runs.
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(rig.controller(Some("Acme")).session, Some(first));
    assert_eq!(rig.hub.list().len(), 1, "no second controller");

    assert!(rig.hub.write(first, b"/exit\r".to_vec()));
    let second = rig.started(Some("Acme"), Some(first), TIMEOUT);
    assert_eq!(name(second), "Release boss");
    // Without a name again, the next one starts as "Controller".
    state_until(&rig.hub, second, ClaudeState::Idle);
    rig.hub.set_task(second, ".").unwrap();
    assert!(rig.hub.write(second, b"/exit\r".to_vec()));
    let third = rig.started(Some("Acme"), Some(second), TIMEOUT);
    assert_eq!(name(third), "Controller");
}

#[test]
fn after_3_restarts_in_10_minutes_it_gives_up() {
    let rig = Rig::new("--fake-die-after 0", timing(Duration::from_secs(60)));
    rig.hub.set_controller(acme(true, "Carry on.")).unwrap();

    until(TIMEOUT, "giving up", || {
        rig.controller(Some("Acme")).gave_up.then_some(())
    });
    // The first start and 3 restarts: 4 sessions, none of them live.
    let started = rig.hub.turns(Some("Acme"), None, None);
    assert_eq!(started.len(), 4, "{started:?}");
    assert_eq!(rig.controller(Some("Acme")).session, None);
    let note = until(TIMEOUT, "the needs-you entry", || {
        let feed = rig.hub.feed().into_iter();
        feed.filter(|e| e.author == FeedAuthor::Vilicus && e.kind == FeedKind::NeedsYou)
            .find(|e| e.text == KEEPS_ENDING)
    });
    assert_eq!(note.needs_you, Some(NeedsYouState::Open));
    assert_eq!(note.project.as_deref(), Some("Acme"));
    // The last one is still there, to open and see why; the others are closed.
    let still: Vec<Uuid> = (started.iter())
        .filter(|s| listed(&rig.hub, s.id).is_some())
        .map(|s| s.id)
        .collect();
    assert_eq!(still.len(), 1, "{still:?}");

    // No new session starts.
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(rig.hub.turns(Some("Acme"), None, None).len(), 4);
    assert!(rig.controller(Some("Acme")).gave_up);

    // Once a session of it runs again, the note goes: it no longer waits for the user.
    let back = rig.hub.spawn(controller_by_hand()).unwrap().id;
    assert_eq!(rig.started(Some("Acme"), None, TIMEOUT), back);
    let closed = until(TIMEOUT, "the note closed", || {
        let feed = rig.hub.feed();
        let entry = feed.into_iter().find(|e| e.id == note.id)?;
        (entry.needs_you != Some(NeedsYouState::Open)).then_some(entry)
    });
    assert!(matches!(
        closed.needs_you,
        Some(NeedsYouState::Dismissed { .. })
    ));
    // And it is kept running again: should it keep ending, it says so again.
    until(TIMEOUT, "given up no more", || {
        (!rig.controller(Some("Acme")).gave_up).then_some(())
    });
    state_until(&rig.hub, back, ClaudeState::Idle);
    assert!(rig.hub.write(back, b"/exit\r".to_vec()));
    let again = until(TIMEOUT, "a new note", || {
        let notes = vilicus_notes(&rig.hub).into_iter();
        notes
            .filter(|e| e.text == KEEPS_ENDING)
            .find(|e| e.id != note.id)
    });
    assert!(rig.controller(Some("Acme")).gave_up);
    assert_eq!(again.needs_you, Some(NeedsYouState::Open));

    // Turning it on again clears it.
    rig.hub.set_controller(acme(false, "Carry on.")).unwrap();
    rig.hub.set_controller(acme(true, "Carry on.")).unwrap();
    assert!(!rig.controller(Some("Acme")).gave_up);
}

/// Acme's controller as if it were started by hand (no fake flags: it runs on).
fn controller_by_hand() -> vilicus_helper::hub::SpawnRequest {
    vilicus_helper::hub::SpawnRequest {
        cols: 100,
        rows: 30,
        project: Some("Acme".into()),
        task: Some("Controller".into()),
        role: ClaudeRole::Controller,
        claude: Some(vilicus_protocol::ClaudeSpawn {
            skip_permissions: true,
            prompt: None,
            args: String::new(),
            from: None,
        }),
        ..Default::default()
    }
}

/// The open needs-you entries Vilicus posted.
fn vilicus_notes(hub: &Hub) -> Vec<vilicus_protocol::FeedEntry> {
    let feed = hub.feed().into_iter();
    feed.filter(|e| e.author == FeedAuthor::Vilicus && e.needs_you == Some(NeedsYouState::Open))
        .collect()
}

#[test]
fn a_controller_that_cant_start_backs_off_then_says_why() {
    let rig = Rig::new("", timing(Duration::from_secs(600)));
    let folder = rig.acme_folder();
    std::fs::remove_dir(&folder).unwrap();
    let asked = std::time::Instant::now();
    rig.hub.set_controller(acme(true, "Carry on.")).unwrap();

    until(TIMEOUT, "giving up", || {
        rig.controller(Some("Acme")).gave_up.then_some(())
    });
    // The first try and 3 more, each 500 ms after the one before failed.
    let took = asked.elapsed();
    assert!(
        took >= Duration::from_millis(1500),
        "gave up after {took:?}"
    );
    assert!(
        rig.hub.turns(None, None, None).is_empty(),
        "nothing started"
    );
    // Posted right after it gave up.
    let notes = until(TIMEOUT, "the note", || {
        Some(vilicus_notes(&rig.hub)).filter(|n| !n.is_empty())
    });
    assert_eq!(notes.len(), 1, "{notes:?}");
    let why = format!(
        "Acme controller couldn't start: Folder not found: {}; fix it, then turn it off and on \
         again",
        folder.display()
    );
    assert_eq!(notes[0].text, why);
    assert_eq!(notes[0].project.as_deref(), Some("Acme"));

    // Fixed, and turned off as asked: the note goes; on again, it starts.
    std::fs::create_dir(&folder).unwrap();
    rig.hub.set_controller(acme(false, "Carry on.")).unwrap();
    assert!(
        vilicus_notes(&rig.hub).is_empty(),
        "{:?}",
        vilicus_notes(&rig.hub)
    );
    rig.hub.set_controller(acme(true, "Carry on.")).unwrap();
    let id = rig.started(Some("Acme"), None, TIMEOUT);
    state_until(&rig.hub, id, ClaudeState::Idle);
}

#[test]
fn two_live_sessions_of_one_controller_become_one() {
    let rig = Rig::new("", timing(Duration::from_secs(600)));
    rig.hub.set_controller(acme(true, "Carry on.")).unwrap();
    let first = rig.started(Some("Acme"), None, TIMEOUT);
    state_until(&rig.hub, first, ClaudeState::Idle);

    // A second one (as when a late host came back): the newest is kept, the other ended.
    let second = rig.hub.spawn(controller_by_hand()).unwrap().id;
    assert_eq!(rig.started(Some("Acme"), Some(first), TIMEOUT), second);
    until(TIMEOUT, "the older one closed", || {
        listed(&rig.hub, first).is_none().then_some(())
    });
    std::thread::sleep(Duration::from_millis(500));
    assert!(listed(&rig.hub, second).is_some());
    assert_eq!(rig.controller(Some("Acme")).session, Some(second));
}

#[test]
fn a_message_pasted_just_before_a_pause_waits_for_resume() {
    // A long gap between the paste and its Enter, so that the pause comes in between.
    let rig = Rig::with("", timing(Duration::from_secs(600)), |cfg| {
        cfg.paste_gap = Duration::from_secs(2);
    });
    rig.hub.set_controller(acme(true, "")).unwrap();
    let id = rig.started(Some("Acme"), None, TIMEOUT);
    state_until(&rig.hub, id, ClaudeState::Idle);
    (rig.hub)
        .queue_message(id, MessageFrom::Vilicus, "go".into(), true)
        .unwrap();
    // Pasted (taken from the queue), its Enter not sent yet.
    claude_until(&rig.hub, id, "pasted", |c| c.queued.is_empty());
    rig.hub.set_paused(true);

    // Never submitted while paused.
    std::thread::sleep(Duration::from_millis(3000));
    assert!(prompts(&rig.log).is_empty(), "{:?}", prompts(&rig.log));
    rig.hub.set_paused(false);
    let typed = until(TIMEOUT, "the message", || {
        prompts(&rig.log).into_iter().next()
    });
    assert_eq!(typed, "[Vilicus] go");
    assert!(logged(&rig.log, "interrupted").is_empty());
}

#[test]
fn a_reply_during_a_pause_never_merges_with_a_held_paste() {
    // The pause comes between a paste and its Enter (2 s apart), and lasts longer than a
    // message may wait for its prompt (1 s): the held paste waits it out whole.
    let rig = Rig::with("", timing(Duration::from_secs(600)), |cfg| {
        cfg.paste_gap = Duration::from_secs(2);
        cfg.confirm_within = Duration::from_secs(1);
    });
    rig.hub.set_controller(acme(true, "")).unwrap();
    let id = rig.started(Some("Acme"), None, TIMEOUT);
    state_until(&rig.hub, id, ClaudeState::Idle);
    (rig.hub)
        .queue_message(id, MessageFrom::Vilicus, "go".into(), true)
        .unwrap();
    claude_until(&rig.hub, id, "pasted", |c| c.queued.is_empty());
    rig.hub.set_paused(true);

    // The user's reply during the pause: it waits behind the held paste.
    let question = NewEntry {
        project: Some("Acme".into()),
        author: FeedAuthor::Controller {
            project: "Acme".into(),
        },
        kind: FeedKind::NeedsYou,
        text: "Deploy to prod?".into(),
        task: None,
        links: Vec::new(),
        session: None,
    };
    let posted = rig.hub.post(question, Some(id)).unwrap();
    rig.hub.reply_feed(posted.id, "yes").unwrap();
    std::thread::sleep(Duration::from_secs(4));
    assert!(prompts(&rig.log).is_empty(), "{:?}", prompts(&rig.log));
    assert!(
        rig.hub.test_failures().is_empty(),
        "{:?}",
        rig.hub.test_failures()
    );

    // Resumed: two prompts, in order, neither merged into the other.
    rig.hub.set_paused(false);
    until(TIMEOUT, "both prompts", || {
        (prompts(&rig.log).len() >= 2).then_some(())
    });
    assert_eq!(
        prompts(&rig.log),
        ["[Vilicus] go", "[from you, about \"Deploy to prod?\"] yes"]
    );
    assert!(
        rig.hub.test_failures().is_empty(),
        "{:?}",
        rig.hub.test_failures()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_controller_moved_away_closes_its_note() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("alpha.log");
    // Alpha runs controllers that end at once; beta runs none. One clock, on a Sunday.
    let clock = weekend();
    let [a, b]: [Node; 2] = members_with(dir.path(), &["alpha", "beta"], |name, cfg| {
        cfg.clock = Some(clock.clone());
        if name == "alpha" {
            cfg.claude = Some(ClaudeConfig {
                claude_exe: FAKE.into(),
                hook_args: vec!["--fake-hook".into()],
                controller_args: format!("--fake-die-after 0 --fake-log '{}'", log.display()),
                ..ClaudeConfig::new(
                    dir.path().join("claude"),
                    channel::scratch_pipe_name("hooks"),
                    PathBuf::from(FAKE),
                )
            });
            cfg.controller_timing = timing(Duration::from_secs(60));
        }
    })
    .await
    .try_into()
    .unwrap_or_else(|_| unreachable!());
    link(&a, &b).await;
    a.hub.set_controller(acme(true, "Carry on.")).unwrap();
    eventually("alpha's note that it keeps ending", WAIT, || {
        vilicus_notes(&a.hub).iter().any(|e| e.text == KEEPS_ENDING)
    })
    .await;

    // Turned on on beta: it moves there, and alpha's note goes with it.
    sleep(Duration::from_millis(10)).await;
    b.hub.set_controller(acme(true, "Carry on.")).unwrap();
    eventually("alpha turned it off", SOON, || !a.runs_acme()).await;
    eventually("alpha's note closed", SOON, || {
        vilicus_notes(&a.hub).is_empty()
    })
    .await;
    // Its last ended session is ended too.
    eventually("alpha's sessions closed", SOON, || a.hub.list().is_empty()).await;
}

#[test]
fn a_message_submitted_as_the_pause_comes_is_interrupted() {
    // The controller runs `Start-Sleep`; its Claude's events come from `test_hook_event`.
    let rig = Rig::with("", timing(Duration::from_secs(600)), |cfg| {
        cfg.command_override = Some("Start-Sleep 600".into());
    });
    rig.hub.set_controller(acme(true, "")).unwrap();
    let id = rig.started(Some("Acme"), None, TIMEOUT);
    let event = |e: serde_json::Value| rig.hub.test_hook_event(id, e);
    event(serde_json::json!({"hook_event_name": "SessionStart", "session_id": "s"}));
    state_until(&rig.hub, id, ClaudeState::Idle);
    let record = rig.dir.path().join("claude").join("sessions");
    let record = record.join(format!("{id}.json"));
    let enter_sent = || {
        let text = std::fs::read_to_string(&record).unwrap_or_default();
        let saved: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        saved["delivering"]["enter_sent"] == true
    };

    // Vilicus's message: pasted and submitted, then Pause, before its prompt is seen.
    (rig.hub)
        .queue_message(id, MessageFrom::Vilicus, "go".into(), true)
        .unwrap();
    until(TIMEOUT, "its Enter", || enter_sent().then_some(()));
    rig.hub.set_paused(true);
    assert!(
        rig.hub.test_interrupts().is_empty(),
        "idle: nothing to stop"
    );
    let prompt =
        |text: &str| serde_json::json!({"hook_event_name": "UserPromptSubmit", "prompt": text});
    event(prompt("[Vilicus] go"));
    claude_until(&rig.hub, id, "working", |c| c.state == ClaudeState::Working);
    assert_eq!(rig.hub.test_interrupts(), [id], "its turn is stopped");

    // The user's own reply, submitted while paused, is not.
    event(serde_json::json!({"hook_event_name": "Stop", "last_assistant_message": "ok"}));
    let question = NewEntry {
        project: Some("Acme".into()),
        author: FeedAuthor::Controller {
            project: "Acme".into(),
        },
        kind: FeedKind::NeedsYou,
        text: "Deploy to prod?".into(),
        task: None,
        links: Vec::new(),
        session: None,
    };
    let posted = rig.hub.post(question, Some(id)).unwrap();
    rig.hub.reply_feed(posted.id, "yes").unwrap();
    until(TIMEOUT, "the reply's Enter", || enter_sent().then_some(()));
    event(prompt("[from you, about \"Deploy to prod?\"] yes"));
    claude_until(&rig.hub, id, "working", |c| c.state == ClaudeState::Working);
    assert_eq!(rig.hub.test_interrupts(), [id]);
}

#[test]
fn a_late_controller_is_waited_for_not_doubled() {
    let temp = tempfile::tempdir().unwrap();
    let markers = temp.path().join("hosts");
    let earlier_pipe = channel::scratch_pipe_name("controllers-late");
    let claude = ClaudeConfig {
        command_override: Some("Start-Sleep 600".into()),
        ..ClaudeConfig::new(
            temp.path().join("claude"),
            channel::scratch_pipe_name("hooks"),
            PathBuf::from(FAKE),
        )
    };
    let folder = temp.path().join("Acme");
    std::fs::create_dir_all(&folder).unwrap();
    let config = |pipe: &str, claude: Option<ClaudeConfig>, at: u64| HubConfig {
        token: TOKEN.into(),
        hostname: "test-host".into(),
        shell: default_shell(),
        hosts: vilicus_helper::hosts::HostsConfig {
            pipe: pipe.to_owned(),
            markers: Some(markers.clone()),
            launcher: vilicus_helper::hosts::HostLauncher::InProcess,
        },
        claude,
        controllers_file: Some(temp.path().join("controllers.toml")),
        controller_timing: timing(Duration::from_secs(600)),
        clock: Some(Arc::new(TestClock::new(at))),
        ..Default::default()
    };
    let acme_project = ProjectInfo {
        description: String::new(),
        name: "Acme".into(),
        color: "#7C6CF2".into(),
        folder: folder.to_string_lossy().into_owned(),
        direnv: false,
    };

    // The earlier background part runs Acme's controller (on a Sunday), then stops (its
    // session runs on).
    let earlier = TestHub::new(config(&earlier_pipe, Some(claude.clone()), SUNDAY_NOON));
    earlier.wait_for_hosts(Duration::ZERO);
    earlier.set_project(acme_project.clone(), None).unwrap();
    earlier.set_controller(acme(true, "Carry on.")).unwrap();
    let running = until(TIMEOUT, "the controller", || {
        let all = earlier.controllers();
        all.first().and_then(|c| c.session)
    });
    earlier.shutdown();
    // It comes back to the earlier pipe only: to this keeper, which ends it when dropped.
    let keeper = TestHub::new(config(&earlier_pipe, None, SUNDAY_NOON));

    // The next background part (another pipe, on Monday at 10:00, the summary due) expects it
    // back, and it is late.
    let next = TestHub::new(config(
        &channel::scratch_pipe_name("controllers-next"),
        Some(claude),
        MONDAY_0859 + MINUTE + HOUR,
    ));
    next.set_project(acme_project, None).unwrap();
    assert_eq!(next.wait_for_hosts(Duration::from_millis(300)), (0, 1));
    let settled = std::time::Instant::now();
    std::thread::sleep(Duration::from_secs(1));
    let sessions = next.turns(Some("Acme"), None, None);
    let ids: Vec<Uuid> = sessions.iter().map(|s| s.id).collect();
    assert_eq!(ids, [running], "a second controller was started");
    assert!(next.list().is_empty());
    assert!(next.controllers()[0].session.is_none());
    // Nor is today's summary given up on meanwhile.
    assert!(!next.controllers()[0].missed_summary);

    // It never comes: after the wait (2 s here), a new one starts all the same, and is asked
    // for the day's summary.
    let started = until(TIMEOUT, "a new controller", || {
        next.controllers().first().and_then(|c| c.session)
    });
    let waited = settled.elapsed();
    assert!(waited >= Duration::from_secs(2), "started after {waited:?}");
    assert_ne!(started, running);
    assert!(listed(&next, started).is_some());
    let asked = claude_until(
        &next,
        started,
        "the startup and summary prompts queued",
        |c| c.queued.len() == 2,
    );
    assert!(asked.queued.iter().all(|q| q.from == MessageFrom::Vilicus));
    assert!(asked.queued[1].preview.contains("standup summary"));
    assert!(!next.controllers()[0].missed_summary);

    // Turned off before the parts are dropped, so nothing starts again.
    next.set_controller(acme(false, "Carry on.")).unwrap();
    until(TIMEOUT, "the new one closed", || {
        listed(&next, started).is_none().then_some(())
    });
    // Ended first: no host is expected back then when the next part is dropped.
    drop(keeper);
}

#[test]
fn a_renamed_projects_controller_goes_on_after_a_restart() {
    let temp = tempfile::tempdir().unwrap();
    let pipe = channel::scratch_pipe_name("controllers-renamed");
    let claude = ClaudeConfig {
        command_override: Some("Start-Sleep 600".into()),
        ..ClaudeConfig::new(
            temp.path().join("claude"),
            channel::scratch_pipe_name("hooks"),
            PathBuf::from(FAKE),
        )
    };
    let config = || HubConfig {
        token: TOKEN.into(),
        hostname: "test-host".into(),
        shell: default_shell(),
        hosts: vilicus_helper::hosts::HostsConfig {
            pipe: pipe.clone(),
            markers: Some(temp.path().join("hosts")),
            launcher: vilicus_helper::hosts::HostLauncher::InProcess,
        },
        claude: Some(claude.clone()),
        projects_file: Some(temp.path().join("projects.toml")),
        controllers_file: Some(temp.path().join("controllers.toml")),
        controller_timing: timing(Duration::from_secs(600)),
        clock: Some(Arc::new(TestClock::new(SUNDAY_NOON))),
        ..Default::default()
    };
    let folder = temp.path().join("Acme");
    std::fs::create_dir_all(&folder).unwrap();
    let project = |name: &str| ProjectInfo {
        description: String::new(),
        name: name.into(),
        color: "#7C6CF2".into(),
        folder: folder.to_string_lossy().into_owned(),
        direnv: false,
    };
    let first = TestHub::new(config());
    first.wait_for_hosts(Duration::ZERO);
    first.set_project(project("Acme"), None).unwrap();
    first.set_controller(acme(true, "Carry on.")).unwrap();
    let id = until(TIMEOUT, "the controller", || {
        first.controllers().first().and_then(|c| c.session)
    });
    first
        .set_project(project("Globex"), Some("Acme".into()))
        .unwrap();
    first.shutdown();

    // The next background part finds the same session under the new name, and starts no other.
    let second = TestHub::new(config());
    assert_eq!(second.wait_for_hosts(Duration::from_secs(5)), (1, 1));
    std::thread::sleep(Duration::from_secs(1));
    let only = |name: &str| {
        let controllers = second.controllers();
        let [one] = &controllers[..] else {
            panic!("not one controller: {controllers:?}");
        };
        assert_eq!(one.settings.project.as_deref(), Some(name));
        assert!(one.settings.on);
        assert_eq!(one.settings.instructions, "Carry on.");
        assert_eq!(one.session, Some(id));
        let sessions = second.list();
        assert_eq!(sessions.len(), 1, "a second controller was started");
        assert_eq!(sessions[0].id, id);
        assert_eq!(sessions[0].project.as_deref(), Some(name));
    };
    only("Globex");
    // It can still be renamed: its tools are known to follow the name.
    second
        .set_project(project("Initech"), Some("Globex".into()))
        .unwrap();
    std::thread::sleep(Duration::from_millis(500));
    only("Initech");
    second
        .set_controller(ControllerSettings {
            project: Some("Initech".into()),
            ..acme(false, "Carry on.")
        })
        .unwrap();
}

#[test]
fn turning_it_off_ends_the_controller() {
    let rig = Rig::new("", timing(Duration::from_secs(600)));
    rig.hub.set_controller(acme(true, "Carry on.")).unwrap();
    let id = rig.started(Some("Acme"), None, TIMEOUT);
    state_until(&rig.hub, id, ClaudeState::Idle);
    assert!(rig.start_file(id, "md").exists());

    rig.hub.set_controller(acme(false, "Carry on.")).unwrap();
    until(TIMEOUT, "the controller closed", || {
        listed(&rig.hub, id).is_none().then_some(())
    });
    until(TIMEOUT, "no session in its info", || {
        rig.controller(Some("Acme")).session.is_none().then_some(())
    });
    // Deleted once the close is complete (it leaves the list first).
    until(TIMEOUT, "its start files deleted", || {
        let files = [rig.start_file(id, "md"), rig.start_file(id, "mcp.json")];
        files.iter().all(|f| !f.exists()).then_some(())
    });
    let ended = rig.hub.turns(None, Some(id), None);
    assert_eq!(ended.len(), 1, "its record is kept");
    // And nothing starts again.
    std::thread::sleep(Duration::from_millis(800));
    let claude = rig.hub.list().into_iter().filter(|s| s.claude.is_some());
    assert_eq!(claude.count(), 0);
}

#[test]
fn changing_the_provider_or_permissions_replaces_the_running_controller() {
    let rig = Rig::with("", timing(Duration::from_secs(600)), |c| {
        c.command_override = Some("Start-Sleep 600".to_owned());
    });
    let settings = acme(true, "Keep the user informed.");
    rig.hub.set_controller(settings.clone()).unwrap();
    let old = rig.started(Some("Acme"), None, TIMEOUT);
    assert!(listed(&rig.hub, old).unwrap().claude.is_some());
    rig.hub
        .set_controller(ControllerSettings {
            provider: vilicus_protocol::AgentProvider::Codex,
            ..settings
        })
        .unwrap();
    let id = rig.started(Some("Acme"), Some(old), TIMEOUT);
    assert_eq!(
        listed(&rig.hub, id).unwrap().codex.unwrap().role,
        ClaudeRole::Controller
    );
    assert!(listed(&rig.hub, old).is_none());
    assert!(rig.start_file(id, "md").exists());
    let mut settings = rig.controller(Some("Acme")).settings;
    settings.codex_skip_permissions = true;
    rig.hub.set_controller(settings).unwrap();
    let replacement = rig.started(Some("Acme"), Some(id), TIMEOUT);
    assert!(listed(&rig.hub, replacement).unwrap().codex.is_some());
    assert!(listed(&rig.hub, id).is_none());
}

#[test]
fn pause_interrupts_working_controllers_and_holds_their_messages() {
    let rig = Rig::new(
        "--fake-work-ms 10000 --fake-idle-ms 500",
        timing(Duration::from_secs(600)),
    );
    rig.hub.set_controller(acme(true, "")).unwrap();
    let id = rig.started(Some("Acme"), None, TIMEOUT);
    state_until(&rig.hub, id, ClaudeState::Idle);
    (rig.hub)
        .queue_message(id, MessageFrom::Vilicus, "go".into(), true)
        .unwrap();
    state_until(&rig.hub, id, ClaudeState::Working);

    // A message while it works, then Pause.
    (rig.hub)
        .queue_message(id, MessageFrom::Root, "a note".into(), false)
        .unwrap();
    rig.hub.set_paused(true);
    let paused = std::time::Instant::now();
    until(Duration::from_secs(2), "the interrupt", || {
        (logged(&rig.log, "interrupted").len() == 1).then_some(())
    });
    claude_until(&rig.hub, id, "idle after the interrupt", |c| {
        c.state == ClaudeState::Idle
    });
    let took = paused.elapsed();
    assert!(
        took < Duration::from_secs(2),
        "idle {took:?} after the pause"
    );

    // Held while paused.
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(prompts(&rig.log), ["[Vilicus] go"]);
    let held = listed(&rig.hub, id).and_then(|s| s.claude).unwrap();
    assert_eq!(held.queued.len(), 1, "{held:?}");
    assert_eq!(logged(&rig.log, "interrupted").len(), 1, "one Esc only");

    // Resumed: it is typed.
    rig.hub.set_paused(false);
    until(TIMEOUT, "the held message", || {
        (prompts(&rig.log).len() == 2).then_some(())
    });
    assert_eq!(
        prompts(&rig.log),
        ["[Vilicus] go", "[Root controller] a note"]
    );
    assert_eq!(logged(&rig.log, "interrupted").len(), 1);
}

#[test]
fn while_paused_the_users_reply_is_still_typed() {
    let rig = Rig::new("", timing(Duration::from_secs(600)));
    rig.hub.set_controller(acme(true, "")).unwrap();
    let id = rig.started(Some("Acme"), None, TIMEOUT);
    state_until(&rig.hub, id, ClaudeState::Idle);
    rig.hub.set_paused(true);
    // Nothing but the user's own goes in now.
    let refused = (rig.hub)
        .queue_message(id, MessageFrom::Root, "a note".into(), false)
        .unwrap_err();
    assert_eq!(refused, "Controllers are paused");

    let question = NewEntry {
        project: Some("Acme".into()),
        author: FeedAuthor::Controller {
            project: "Acme".into(),
        },
        kind: FeedKind::NeedsYou,
        text: "Deploy to prod?".into(),
        task: None,
        links: Vec::new(),
        session: None,
    };
    let posted = rig.hub.post(question, Some(id)).unwrap();
    rig.hub.reply_feed(posted.id, "yes").unwrap();
    let typed = until(TIMEOUT, "the reply", || {
        prompts(&rig.log).into_iter().next()
    });
    assert_eq!(typed, "[from you, about \"Deploy to prod?\"] yes");
    assert!(rig.hub.paused());
}

#[test]
fn a_controller_restarted_while_paused_gets_its_message_after_resume() {
    let rig = Rig::new("", timing(Duration::from_secs(600)));
    rig.hub.set_controller(acme(true, "")).unwrap();
    let first = rig.started(Some("Acme"), None, TIMEOUT);
    state_until(&rig.hub, first, ClaudeState::Idle);
    rig.hub.set_paused(true);

    assert!(rig.hub.write(first, b"/exit\r".to_vec()));
    let second = rig.started(Some("Acme"), Some(first), Duration::from_secs(3));
    // Queued despite the pause, and held.
    let waiting = claude_until(&rig.hub, second, "the restart message queued", |c| {
        c.queued.len() == 1
    });
    assert_eq!(waiting.queued[0].from, MessageFrom::Vilicus);
    state_until(&rig.hub, second, ClaudeState::Idle);
    std::thread::sleep(Duration::from_millis(1500));
    assert!(prompts(&rig.log).is_empty(), "{:?}", prompts(&rig.log));

    rig.hub.set_paused(false);
    let typed = until(TIMEOUT, "the restart message", || {
        prompts(&rig.log).into_iter().next()
    });
    assert_eq!(typed, RESTARTED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_run_starts_a_root_and_delivers_the_welcome_to_its_terminal() {
    check_first_run(vilicus_protocol::AgentProvider::Claude).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_run_codex_submits_its_launch_prompt_after_trust() {
    check_first_run(vilicus_protocol::AgentProvider::Codex).await;
}

async fn check_first_run(provider: vilicus_protocol::AgentProvider) {
    let codex = provider == vilicus_protocol::AgentProvider::Codex;
    let rig = Rig::with("", timing(Duration::from_secs(600)), |cfg| {
        if codex {
            let cli = cfg.dir.with_file_name("codex.exe");
            std::fs::copy(FAKE, &cli).unwrap();
            cfg.codex_exe = cli.display().to_string();
            cfg.controller_args = format!(
                "--fake-trust --fake-log \"{}\"",
                cfg.dir.with_file_name("controller.log").display()
            );
            cfg.hold_after_input = Duration::from_secs(60);
        }
    });
    let (addr, _server) = serve_on_any_port(&rig.hub).await;
    let (mut window, features) = connect_with_features(addr, TOKEN, &[FEATURE_CONTROLLERS]).await;
    assert!(
        features
            .iter()
            .any(|f| f == vilicus_protocol::FEATURE_ROOT_ONBOARDING)
    );
    send(
        &mut window,
        ClientMsg::StartFirstRoot {
            provider,
            request: 1,
        },
    )
    .await;
    ok_and_controllers(&mut window, 1, |all, _| {
        all.iter()
            .any(|c| c.settings.project.is_none() && c.settings.on)
    })
    .await;
    let id = rig.started(None, None, WAIT);
    if codex {
        attach_until(&mut window, id, 100, 30, |row| {
            row.contains("Trust this folder?")
        })
        .await;
        assert!(
            listed(&rig.hub, id)
                .unwrap()
                .codex
                .unwrap()
                .queued
                .is_empty()
        );
        assert!(prompts(&rig.log).is_empty());
        assert!(rig.hub.write(id, b"1\r".to_vec()));
    }
    assert_eq!(
        listed(&rig.hub, id).unwrap().cwd,
        rig.dir.path().join("root-controller").to_string_lossy()
    );
    let welcome = until(WAIT, "welcome in the root terminal", || {
        prompts(&rig.log).into_iter().next()
    });
    let permission_flag = if codex {
        "--dangerously-bypass-approvals-and-sandbox"
    } else {
        "--dangerously-skip-permissions"
    };
    assert!(
        logged(&rig.log, "arg: ")
            .iter()
            .any(|arg| arg == permission_flag)
    );
    for text in [
        "[Vilicus]",
        "+ Project",
        "a project's + (a new session)",
        "Rename session…",
        "project controller",
        "Scheduler",
        "Every 30 minutes",
        "waiting for my review",
        "changes since your last pass",
        "Vilicus feed with a link to each PR",
        "create their first project",
        "Wait for their answer",
    ] {
        assert!(welcome.contains(text), "{welcome}");
    }
    until(WAIT, "the welcome turn", || {
        let info = listed(&rig.hub, id)?;
        info.managed()
            .filter(|c| c.turns == 1 && c.state == ClaudeState::Idle)
            .map(|_| ())
    });
    rig.hub.close(id);
    let restarted = rig.started(None, Some(id), WAIT);
    if codex {
        attach_until(&mut window, restarted, 100, 30, |row| {
            row.contains("Trust this folder?")
        })
        .await;
        // The ordinary restart notice uses the delivery queue.
        let info = listed(&rig.hub, restarted).unwrap().codex.unwrap();
        assert_eq!(info.queued.len(), 1);
        assert_eq!(
            info.queued[0].preview,
            RESTARTED.trim_start_matches("[Vilicus] ")
        );
        return;
    }
    let next = until(WAIT, "the restarted controller's prompt", || {
        prompts(&rig.log).get(1).cloned()
    });
    assert_eq!(next, RESTARTED);
}

#[test]
fn the_root_controller_starts_in_its_folder() {
    let rig = Rig::new("", timing(Duration::from_secs(600)));
    let folder = rig.dir.path().join("Root work");
    std::fs::create_dir_all(&folder).unwrap();
    let root = ControllerSettings {
        project: None,
        on: true,
        folder: Some(folder.to_string_lossy().into_owned()),
        instructions: "Talk to the project controllers.".into(),
        codex_skip_permissions: false,
        provider: Default::default(),
        schedules: None,
        summary_time: String::new(),
    };
    rig.hub.set_controller(root).unwrap();
    let id = rig.started(None, None, TIMEOUT);

    let info = listed(&rig.hub, id).expect("listed");
    let role = info.claude.as_ref().map(|c| c.role);
    assert_eq!(role, Some(ClaudeRole::Root));
    assert_eq!(info.project, None);
    assert_eq!(info.task.as_deref(), Some("Root controller"));
    assert_eq!(info.cwd, folder.to_string_lossy());
    let config = std::fs::read_to_string(rig.start_file(id, "mcp.json")).unwrap();
    assert!(config.contains(r#""args":["mcp","--root"]"#), "{config}");
    let prompt = std::fs::read_to_string(rig.start_file(id, "md")).unwrap();
    let user = "## Your instructions from the user\n\nTalk to the project controllers.\n";
    assert!(prompt.ends_with(user), "{prompt}");
    state_until(&rig.hub, id, ClaudeState::Idle);
}

// --- The daily summary and the caps on starts and tells -------------------------------------

/// As `timing`, checked every 50 ms.
fn summary_timing() -> ControllerTiming {
    ControllerTiming {
        check_every: Duration::from_millis(50),
        ..timing(Duration::from_secs(600))
    }
}

/// `[Vilicus] Write the standup summary since <since>.`
fn summary_prompt(since: &str) -> String {
    format!("[Vilicus] Write the standup summary since {since}.")
}

/// The summary prompts the fake logged, in order.
fn summary_prompts(file: &Path) -> Vec<String> {
    let all = prompts(file).into_iter();
    all.filter(|p| p.contains("standup summary")).collect()
}

/// Acme's standup summary, as its controller posts it.
fn acme_summary() -> NewEntry {
    NewEntry {
        project: Some("Acme".into()),
        author: FeedAuthor::Controller {
            project: "Acme".into(),
        },
        kind: FeedKind::Summary,
        text: "Done: PR #42 merged. In progress: the login bug. Blocked: nothing.".into(),
        task: None,
        links: Vec::new(),
        session: None,
    }
}

impl Rig {
    /// Turns Acme's controller on and waits until it is idle; its session.
    fn acme_running(&self) -> Uuid {
        self.hub.set_controller(acme(true, "")).unwrap();
        let id = self.started(Some("Acme"), None, TIMEOUT);
        state_until(&self.hub, id, ClaudeState::Idle);
        id
    }

    /// Asserts that session `id` is asked nothing more: after long enough for a prompt due
    /// now to be queued and typed (the checks, the delivery's settle and paste gap), nothing
    /// waits in its queue and the fake logged `typed` prompts in all.
    fn asks_nothing_more(&self, id: Uuid, typed: usize) {
        std::thread::sleep(Duration::from_millis(1500));
        let info = listed(&self.hub, id).and_then(|s| s.claude).unwrap();
        assert!(info.queued.is_empty(), "{info:?}");
        assert_eq!(prompts(&self.log).len(), typed, "{:?}", prompts(&self.log));
    }
}

#[test]
fn the_summary_prompt_comes_at_9_on_weekdays_once() {
    let rig = Rig::new("", summary_timing());
    // Turned on at 08:30, before its time.
    rig.clock.set(MONDAY_0859 - 29 * MINUTE);
    let id = rig.acme_running();

    // Nothing at 08:59.
    rig.clock.set(MONDAY_0859);
    rig.asks_nothing_more(id, 0);
    // At 09:00, one prompt, from Vilicus.
    rig.clock.set(MONDAY_0859 + MINUTE);
    let typed = until(TIMEOUT, "the summary prompt", || {
        prompts(&rig.log).into_iter().next()
    });
    assert_eq!(typed, summary_prompt("the start"));
    let turn = until(TIMEOUT, "its turn", || {
        let sessions = rig.hub.turns(None, Some(id), None);
        sessions.into_iter().next()?.turns.into_iter().next()
    });
    assert_eq!(turn.from, MessageFrom::Vilicus);
    // Still one at 09:30.
    rig.clock.set(MONDAY_0859 + 31 * MINUTE);
    rig.asks_nothing_more(id, 1);

    // The next weekday: not before 09:00, then once.
    rig.clock.set(MONDAY_0859 + DAY);
    rig.asks_nothing_more(id, 1);
    rig.clock.set(MONDAY_0859 + DAY + MINUTE);
    until(TIMEOUT, "Tuesday's prompt", || {
        (prompts(&rig.log).len() == 2).then_some(())
    });
    assert_eq!(prompts(&rig.log)[1], summary_prompt("the start"));
    // None on Saturday at 09:00.
    rig.clock.set(MONDAY_0859 + 5 * DAY + MINUTE);
    rig.asks_nothing_more(id, 2);
    assert!(!rig.controller(Some("Acme")).missed_summary);
}

#[test]
fn a_controller_turned_on_after_its_time_starts_summarising_the_next_weekday() {
    let rig = Rig::new("", summary_timing());
    // Turned on on Monday at 10:00: nothing that day.
    rig.clock.set(MONDAY_0859 + MINUTE + HOUR);
    let id = rig.acme_running();
    rig.asks_nothing_more(id, 0);
    assert!(!rig.controller(Some("Acme")).missed_summary);
    // Tuesday: not before 09:00, then the prompt.
    rig.clock.set(MONDAY_0859 + DAY);
    rig.asks_nothing_more(id, 0);
    rig.clock.set(MONDAY_0859 + DAY + MINUTE);
    let typed = until(TIMEOUT, "Tuesday's prompt", || {
        prompts(&rig.log).into_iter().next()
    });
    assert_eq!(typed, summary_prompt("the start"));
}

#[test]
fn a_controller_already_on_is_asked_the_day_its_background_part_starts() {
    // Friday at 09:30 an earlier background part had Acme's controller turned on (after its
    // time: Friday's summary isn't asked for). The next one starts on Monday at 10:00.
    let friday_0930 = MONDAY_0859 + 31 * MINUTE - 3 * DAY;
    let monday_1000 = MONDAY_0859 + MINUTE + HOUR;
    let rig = Rig::build(
        "",
        summary_timing(),
        |_| {},
        monday_1000,
        |dir, cfg| {
            let projects = dir.join("projects.toml");
            let folder = dir.join("Acme");
            std::fs::create_dir_all(&folder).unwrap();
            let earlier = TestHub::new(HubConfig {
                token: TOKEN.into(),
                hostname: "test-host".into(),
                shell: default_shell(),
                projects_file: Some(projects.clone()),
                controllers_file: cfg.controllers_file.clone(),
                clock: Some(Arc::new(TestClock::new(friday_0930))),
                ..Default::default()
            });
            let project = ProjectInfo {
                description: String::new(),
                name: "Acme".into(),
                color: "#7C6CF2".into(),
                folder: folder.to_string_lossy().into_owned(),
                direnv: false,
            };
            earlier.set_project(project, None).unwrap();
            earlier.set_controller(acme(true, "")).unwrap();
            drop(earlier);
            let file = cfg.controllers_file.as_ref().unwrap();
            let text = std::fs::read_to_string(file).unwrap();
            assert!(text.contains("prompted_on = \"2026-11-27\""), "{text}");
            cfg.projects_file = Some(projects);
        },
    );

    // Already on: started, and asked for Monday's summary at once.
    let id = rig.started(Some("Acme"), None, TIMEOUT);
    let typed = until(TIMEOUT, "the summary prompt", || {
        prompts(&rig.log).into_iter().next()
    });
    assert_eq!(typed, summary_prompt("the start"));
    assert_eq!(rig.controller(Some("Acme")).session, Some(id));
}

#[test]
fn a_summary_due_while_paused_is_typed_after_resume() {
    let rig = Rig::new("", summary_timing());
    rig.clock.set(MONDAY_0859);
    let id = rig.acme_running();
    rig.hub.set_paused(true);

    // Due while paused: queued all the same, and held.
    rig.clock.set(MONDAY_0859 + MINUTE);
    let waiting = claude_until(&rig.hub, id, "the summary prompt queued", |c| {
        c.queued.len() == 1
    });
    assert_eq!(waiting.queued[0].from, MessageFrom::Vilicus);
    assert!(!rig.controller(Some("Acme")).missed_summary);
    std::thread::sleep(Duration::from_millis(1000));
    assert!(prompts(&rig.log).is_empty(), "{:?}", prompts(&rig.log));

    rig.hub.set_paused(false);
    let typed = until(TIMEOUT, "the summary prompt", || {
        prompts(&rig.log).into_iter().next()
    });
    assert_eq!(typed, summary_prompt("the start"));
}

#[test]
fn the_prompt_names_the_last_summary() {
    let rig = Rig::new("", summary_timing());
    // Acme's summary, posted on Friday 2026-11-27 at 09:05.
    let friday_0905 = MONDAY_0859 + MINUTE - 3 * DAY + 5 * MINUTE;
    rig.clock.set(friday_0905);
    let posted = rig.hub.post(acme_summary(), None).unwrap();
    assert_eq!(posted.at, friday_0905);

    rig.clock.set(MONDAY_0859);
    rig.acme_running();
    assert_eq!(rig.controller(Some("Acme")).last_summary, Some(friday_0905));
    rig.clock.set(MONDAY_0859 + MINUTE);
    let typed = until(TIMEOUT, "the summary prompt", || {
        prompts(&rig.log).into_iter().next()
    });
    assert_eq!(typed, summary_prompt("2026-11-27 09:05"));
}

#[test]
fn no_running_controller_means_no_summary_today() {
    // A start that failed is tried again a second later.
    let rig = Rig::new(
        "",
        ControllerTiming {
            start_retry: Duration::from_secs(1),
            ..summary_timing()
        },
    );
    rig.clock.set(MONDAY_0859);
    // Acme's controller can't start: its folder is gone.
    std::fs::remove_dir(rig.acme_folder()).unwrap();
    rig.hub.set_controller(acme(true, "Carry on.")).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(!rig.controller(Some("Acme")).missed_summary);

    // At 09:00 it isn't running: no summary today, and nothing posted.
    rig.clock.set(MONDAY_0859 + MINUTE);
    until(TIMEOUT, "no summary today", || {
        rig.controller(Some("Acme")).missed_summary.then_some(())
    });
    assert_eq!(rig.controller(Some("Acme")).session, None);
    let feed = rig.hub.feed();
    assert!(feed.iter().all(|e| e.kind != FeedKind::Summary), "{feed:?}");

    // Running again later that day, it isn't asked for today's summary any more.
    std::fs::create_dir(rig.acme_folder()).unwrap();
    rig.clock.set(MONDAY_0859 + 31 * MINUTE);
    let id = rig.started(Some("Acme"), None, TIMEOUT);
    state_until(&rig.hub, id, ClaudeState::Idle);
    std::thread::sleep(Duration::from_millis(1500));
    assert!(
        summary_prompts(&rig.log).is_empty(),
        "{:?}",
        prompts(&rig.log)
    );
    let info = listed(&rig.hub, id).and_then(|s| s.claude).unwrap();
    let asked = (info.queued.iter()).any(|q| q.preview.contains("standup summary"));
    assert!(!asked, "{info:?}");
    assert!(rig.controller(Some("Acme")).missed_summary);

    // A summary posted later (on Summary now, say) clears it.
    let posted = rig.hub.post(acme_summary(), None).unwrap();
    let acme = rig.controller(Some("Acme"));
    assert!(!acme.missed_summary);
    assert_eq!(acme.last_summary, Some(posted.at));
}

#[test]
fn summary_now_queues_the_prompt_at_once() {
    let rig = Rig::new("", summary_timing());
    rig.clock.set(MONDAY_0859);
    let refused = rig.hub.summary_now("Acme").unwrap_err();
    assert_eq!(refused, "The Acme controller isn't running");
    rig.acme_running();

    // Before its time, on request (the project named as anyone may type it).
    rig.hub.summary_now(" acme ").unwrap();
    let typed = until(TIMEOUT, "the summary prompt", || {
        prompts(&rig.log).into_iter().next()
    });
    assert_eq!(typed, summary_prompt("the start"));
    // Asked again after a summary: since that one.
    rig.clock.advance(Duration::from_secs(30));
    rig.hub.post(acme_summary(), None).unwrap();
    rig.hub.summary_now("Acme").unwrap();
    until(TIMEOUT, "the second prompt", || {
        (prompts(&rig.log).len() == 2).then_some(())
    });
    assert_eq!(prompts(&rig.log)[1], summary_prompt("2026-11-30 08:59"));

    // A project whose controller doesn't run here.
    let refused = rig.hub.summary_now("Beta").unwrap_err();
    assert_eq!(refused, "The Beta controller isn't running");

    // Asked while paused: queued, and typed after Resume.
    let id = rig.controller(Some("Acme")).session.unwrap();
    state_until(&rig.hub, id, ClaudeState::Idle);
    rig.hub.set_paused(true);
    rig.hub.summary_now("Acme").unwrap();
    claude_until(&rig.hub, id, "held", |c| c.queued.len() == 1);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(prompts(&rig.log).len(), 2, "{:?}", prompts(&rig.log));
    rig.hub.set_paused(false);
    until(TIMEOUT, "the third prompt", || {
        (prompts(&rig.log).len() == 3).then_some(())
    });
}

#[test]
fn starts_are_capped_per_task_and_per_project_per_day() {
    let rig = Rig::new("", summary_timing());
    rig.clock.set(MONDAY_0859);
    let start = |project: &str, task: &str| {
        rig.hub.allow(Allowance::Start {
            project: project.into(),
            task: task.into(),
        })
    };
    for _ in 0..3 {
        start("Acme", "Login bug").unwrap();
    }
    // Task names compare like task names; a refusal isn't counted.
    assert_eq!(
        start("Acme", " login BUG ").unwrap_err(),
        "Acme's controller started 3 sessions today (the cap is 3); post a needs you instead"
    );
    // Ten in all.
    for n in 2..=8 {
        start("Acme", &format!("Task {n}")).unwrap();
    }
    assert_eq!(
        start("acme", "Task 9").unwrap_err(),
        "Acme's controller started 10 sessions today (the cap is 10); post a needs you instead"
    );
    // Another project's are its own.
    start("Beta", "Login bug").unwrap();

    // So until the end of the day; the next day they pass again.
    rig.clock.set(MONDAY_0859 + 15 * HOUR);
    assert!(start("Acme", "Task 9").is_err());
    rig.clock.advance(Duration::from_secs(60));
    for _ in 0..3 {
        start("Acme", "Login bug").unwrap();
    }
    assert!(start("Acme", "Login bug").is_err());
}

#[test]
fn tells_are_capped_at_10_an_hour_per_pair() {
    let rig = Rig::new("", summary_timing());
    rig.clock.set(MONDAY_0859);
    let tell = |from: Option<&str>, to: Option<&str>| {
        rig.hub.allow(Allowance::Tell {
            from: from.map(Into::into),
            to: to.map(Into::into),
        })
    };
    let to_root = "10 messages to the root controller in the last hour (the cap is 10); post a \
                   needs you instead";
    // Five now and five half an hour later: the 11th within the hour is refused.
    for _ in 0..5 {
        tell(Some("Acme"), None).unwrap();
    }
    rig.clock.advance(Duration::from_secs(30 * 60));
    for _ in 0..5 {
        tell(Some("Acme"), None).unwrap();
    }
    assert_eq!(tell(Some("acme"), None).unwrap_err(), to_root);
    // Another pair is not affected: the other way round, and another sender.
    for _ in 0..10 {
        tell(None, Some("Acme")).unwrap();
    }
    assert_eq!(
        tell(None, Some("acme")).unwrap_err(),
        "10 messages to the Acme controller in the last hour (the cap is 10); post a needs you \
         instead"
    );
    tell(Some("Beta"), None).unwrap();

    // A rolling hour: an hour after the first five, five pass again.
    rig.clock.advance(Duration::from_secs(29 * 60));
    assert_eq!(tell(Some("Acme"), None).unwrap_err(), to_root);
    rig.clock.advance(Duration::from_secs(60));
    for _ in 0..5 {
        tell(Some("Acme"), None).unwrap();
    }
    assert_eq!(tell(Some("Acme"), None).unwrap_err(), to_root);
    // And an hour after those, all ten.
    rig.clock.advance(Duration::from_secs(60 * 60));
    for _ in 0..10 {
        tell(Some("Acme"), None).unwrap();
    }
}

#[test]
fn allowances_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(TestClock::new(MONDAY_0859));
    // A background part counting in `<dir>\claude\allowances.json`.
    let part = || {
        TestHub::new(HubConfig {
            token: TOKEN.into(),
            hostname: "test-host".into(),
            shell: default_shell(),
            claude: Some(ClaudeConfig::new(
                dir.path().join("claude"),
                channel::scratch_pipe_name("hooks"),
                PathBuf::from(FAKE),
            )),
            clock: Some(clock.clone()),
            ..Default::default()
        })
    };
    let start = Allowance::Start {
        project: "Acme".into(),
        task: "Login bug".into(),
    };
    let tell = Allowance::Tell {
        from: Some("Acme".into()),
        to: None,
    };
    {
        let first = part();
        for _ in 0..3 {
            first.allow(start.clone()).unwrap();
        }
        for _ in 0..10 {
            first.allow(tell.clone()).unwrap();
        }
        first.shutdown();
    }
    assert!(dir.path().join("claude").join("allowances.json").exists());

    let next = part();
    assert_eq!(
        next.allow(start.clone()).unwrap_err(),
        "Acme's controller started 3 sessions today (the cap is 3); post a needs you instead"
    );
    let refused = next.allow(tell.clone()).unwrap_err();
    assert!(
        refused.starts_with("10 messages to the root controller in the last hour"),
        "{refused}"
    );
    // The next day, and an hour later, they pass again.
    clock.advance(Duration::from_secs(24 * 3600));
    next.allow(start).unwrap();
    next.allow(tell).unwrap();
}

/// Sends `msg` (asked with `request`) and waits for its answer: `ok`, or the error's message.
async fn ask(ws: &mut Ws, msg: ClientMsg, request: u64) -> Result<(), String> {
    send(ws, msg).await;
    match recv_until(ws, is_answer, TIMEOUT).await {
        Some(ServerMsg::Ok { request: r }) if r == request => Ok(()),
        Some(ServerMsg::Error {
            message,
            request: Some(r),
            ..
        }) if r == request => Err(message),
        other => panic!("expected the answer to {request}, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn suggest_automations_queues_a_project_analysis_from_vilicus() {
    let rig = Rig::new("", summary_timing());
    rig.acme_running();
    let (addr, _server) = serve_on_any_port(&rig.hub).await;
    let (mut window, features) = connect_with_features(addr, TOKEN, &[FEATURE_CONTROLLERS]).await;
    assert!(
        features
            .iter()
            .any(|f| f == vilicus_protocol::FEATURE_AUTOMATION_ADVICE)
    );
    let suggest = |project: &str, request| ClientMsg::ProjectAutomation {
        project: project.into(),
        action: vilicus_protocol::automation::AutomationAction::Suggest,
        request,
    };
    assert!(ask(&mut window, suggest("Beta", 1), 1).await.is_err());
    ask(&mut window, suggest("ACME", 2), 2).await.unwrap();
    until(TIMEOUT, "the menu analysis prompt", || {
        prompts(&rig.log)
            .into_iter()
            .find(|p| p.starts_with("[Vilicus] Suggest automations"))
    });
    rig.hub.set_paused(true);
    assert!(ask(&mut window, suggest("Acme", 3), 3).await.is_err());
}

#[tokio::test]
async fn a_controllers_window_asks_for_a_summary_and_allowances() {
    let dir = tempfile::tempdir().unwrap();
    let (addr, _hub) = start_with(HubConfig {
        token: TOKEN.into(),
        hostname: "test-host".into(),
        shell: default_shell(),
        claude: Some(ClaudeConfig::new(
            dir.path().join("claude"),
            channel::scratch_pipe_name("hooks"),
            PathBuf::from(FAKE),
        )),
        clock: Some(Arc::new(TestClock::new(MONDAY_0859))),
        ..Default::default()
    })
    .await;
    let (mut window, _) = connect_with_features(addr, TOKEN, &[FEATURE_CONTROLLERS]).await;
    let now = |request| ClientMsg::SummaryNow {
        project: "Acme".into(),
        request,
    };
    let start = |request| ClientMsg::Allow {
        what: Allowance::Start {
            project: "Acme".into(),
            task: "Login bug".into(),
        },
        request,
    };
    assert_eq!(
        ask(&mut window, now(1), 1).await,
        Err("The Acme controller isn't running".into())
    );
    for request in 2..5 {
        ask(&mut window, start(request), request).await.unwrap();
    }
    let refused = ask(&mut window, start(5), 5).await.unwrap_err();
    assert_eq!(
        refused,
        "Acme's controller started 3 sessions today (the cap is 3); post a needs you instead"
    );

    // A window without the feature can ask for neither.
    let (mut old, _) = connect_with_features(addr, TOKEN, &[FEATURE_PROJECTS]).await;
    assert_eq!(ask(&mut old, now(6), 6).await, Err(NO_FEATURE.into()));
    assert_eq!(ask(&mut old, start(7), 7).await, Err(NO_FEATURE.into()));
}

/// Renames the rig's project `from` to `to`, keeping its folder.
fn rename(rig: &Rig, from: &str, to: &str) -> Result<ProjectInfo, String> {
    let project = ProjectInfo {
        description: String::new(),
        name: to.into(),
        color: "#7C6CF2".into(),
        folder: rig.acme_folder().to_string_lossy().into_owned(),
        direnv: false,
    };
    rig.hub.set_project(project, Some(from.into()))
}

#[test]
fn a_project_is_renamed_while_its_controller_runs() {
    let rig = Rig::new("", timing(Duration::from_secs(600)));
    rig.hub.set_controller(acme(true, "Carry on.")).unwrap();
    let id = rig.started(Some("Acme"), None, TIMEOUT);
    state_until(&rig.hub, id, ClaudeState::Idle);
    let turns = |project: &str| rig.hub.turns(Some(project), Some(id), None);
    // By case, to another name, and back to the first: each time it is told the name.
    let mut from = "Acme";
    for to in ["ACME", "Globex", "Acme"] {
        rename(&rig, from, to).unwrap();
        let told = format!("Your project {from} is called {to} now.");
        until(TIMEOUT, "the new name told", || {
            let sessions = turns(to);
            let prompts = sessions.iter().flat_map(|s| &s.turns);
            prompts
                .map(|t| t.prompt.clone())
                .find(|prompt| prompt.contains(&told))
        });
        state_until(&rig.hub, id, ClaudeState::Idle);
        // Many checks of the supervisor later the same session runs, alone.
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(rig.controller(Some(to)).session, Some(id));
        assert_eq!(rig.hub.controllers().len(), 1);
        assert_eq!(rig.hub.list().len(), 1, "no second controller");
        assert_eq!(listed(&rig.hub, id).unwrap().project.as_deref(), Some(to));
        let role = std::fs::read_to_string(rig.start_file(id, "md")).unwrap();
        assert!(role.contains(&format!("You are the {to} controller")));
        assert!(role.contains("Carry on."));
        from = to;
    }
    // One that ends is started again under the new name.
    rename(&rig, "Acme", "Globex").unwrap();
    until(TIMEOUT, "the last name told", || {
        let sessions = turns("Globex");
        (sessions.iter().flat_map(|s| &s.turns).count() >= 4).then_some(())
    });
    state_until(&rig.hub, id, ClaudeState::Idle);
    assert!(rig.hub.write(id, b"/exit\r".to_vec()));
    let next = rig.started(Some("Globex"), Some(id), TIMEOUT);
    let role = std::fs::read_to_string(rig.start_file(next, "md")).unwrap();
    assert!(role.contains("You are the Globex controller"));
}

#[test]
fn renaming_a_project_gives_its_controller_no_restarts_back() {
    let rig = Rig::new("--fake-die-after 0", timing(Duration::from_secs(60)));
    rig.hub.set_controller(acme(true, "Carry on.")).unwrap();
    // Renamed again and again while it keeps ending.
    let names = ["Acme", "Globex"];
    let mut at = 0;
    until(TIMEOUT, "giving up", || {
        if rig.controller(Some(names[at % 2])).gave_up {
            return Some(());
        }
        rename(&rig, names[at % 2], names[(at + 1) % 2]).unwrap();
        at += 1;
        None
    });
    let name = names[at % 2];
    assert!(at > 1, "never renamed");
    // The first start and 3 restarts, as without a rename.
    assert_eq!(rig.hub.turns(Some(name), None, None).len(), 4);
    // Its note is still found under the new name, and closed once the setting changes.
    until(TIMEOUT, "the note", || {
        (vilicus_notes(&rig.hub).iter())
            .any(|e| e.needs_you == Some(NeedsYouState::Open))
            .then_some(())
    });
    let other = names[(at + 1) % 2];
    rename(&rig, name, other).unwrap();
    assert!(rig.controller(Some(other)).gave_up);
    let off = ControllerSettings {
        project: Some(other.into()),
        ..acme(false, "Carry on.")
    };
    rig.hub.set_controller(off).unwrap();
    assert!((vilicus_notes(&rig.hub).iter()).all(|e| e.needs_you != Some(NeedsYouState::Open)));
}

#[test]
fn a_quick_second_pause_sends_no_second_esc() {
    // The controller runs `Start-Sleep`; its Claude's events come from `test_hook_event`.
    let rig = Rig::with("", timing(Duration::from_secs(600)), |cfg| {
        cfg.command_override = Some("Start-Sleep 600".into());
    });
    rig.hub.set_controller(acme(true, "Carry on.")).unwrap();
    let id = rig.started(Some("Acme"), None, TIMEOUT);
    let event = |e: serde_json::Value| rig.hub.test_hook_event(id, e);
    let prompt =
        |text: &str| serde_json::json!({"hook_event_name": "UserPromptSubmit", "prompt": text});
    event(serde_json::json!({"hook_event_name": "SessionStart", "session_id": "s"}));
    event(prompt("work"));
    state_until(&rig.hub, id, ClaudeState::Working);
    rig.hub.set_paused(true);
    assert_eq!(rig.hub.test_interrupts(), [id]);

    // Resume and pause again at once: a second Esc would open Claude Code's rewind selector.
    rig.hub.set_paused(false);
    rig.hub.set_paused(true);
    assert_eq!(rig.hub.test_interrupts(), [id]);
    // Nor later, while it still shows as working (an Esc fires no Stop).
    std::thread::sleep(Duration::from_millis(2200));
    rig.hub.set_paused(false);
    rig.hub.set_paused(true);
    assert_eq!(rig.hub.test_interrupts(), [id]);

    // Once it left `Working` (Claude's idle_prompt) and works again, a pause stops it again.
    rig.hub.set_paused(false);
    event(
        serde_json::json!({"hook_event_name": "Notification", "message": "waiting",
                             "notification_type": "idle_prompt"}),
    );
    state_until(&rig.hub, id, ClaudeState::Idle);
    event(prompt("more"));
    state_until(&rig.hub, id, ClaudeState::Working);
    rig.hub.set_paused(true);
    assert_eq!(rig.hub.test_interrupts(), [id, id]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn factory_scan_approval_and_handoff_use_the_controller_host() {
    use vilicus_protocol::{AgentProvider, automation::AutomationAction, factory::*};
    let rig = Rig::new("", summary_timing());
    let owner = rig.acme_running();
    let (addr, _server) = serve_on_any_port(&rig.hub).await;
    let (mut window, features) =
        connect_with_features(addr, TOKEN, &[FEATURE_CONTROLLERS, FEATURE]).await;
    assert!(features.iter().any(|f| f == FEATURE));
    let message = |request, action| ClientMsg::ProjectAutomation {
        project: "Acme".into(),
        request,
        action: AutomationAction::Factory {
            action: Box::new(action),
        },
    };
    let board = || *rig.controller(Some("Acme")).factory.unwrap();
    let source = Uuid::new_v4();
    let stage = |approval| Step {
        name: "Plan".into(),
        goal: "Draft a plan".into(),
        provider: AgentProvider::Claude,
        approval,
    };
    let rule = Rule {
        id: source,
        name: "Engineering".into(),
        enabled: true,
        provider: AgentProvider::Claude,
        minutes: 5,
        session: None,
        instruction: "Find ready issues".into(),
        kind: "ticket.ready".into(),
        filter_key: "team".into(),
        filter_value: "api".into(),
        steps: vec![stage(true), stage(false)],
    };
    ask(&mut window, message(1, Action::Save { rule }), 1)
        .await
        .unwrap();
    rig.hub.set_paused(true);
    assert!(
        ask(&mut window, message(2, Action::Scan { source }), 2)
            .await
            .is_err()
    );
    rig.clock.advance(Duration::from_secs(300));
    assert!(board().sources[0].scan.is_none());
    rig.hub.set_paused(false);
    let s = until(TIMEOUT, "watcher started", || {
        let s = board().sources.remove(0);
        listed(&rig.hub, s.watcher?)?
            .claude
            .filter(|a| a.turns == 1)?;
        Some(s)
    });
    let worker = s.watcher.unwrap();
    let scan = s.scan.unwrap();
    let event = Event {
        kind: "ticket.ready".into(),
        external_id: "API-42".into(),
        revision: "1".into(),
        title: "Build the thing".into(),
        attributes: [("team".into(), "api".into())].into(),
    };
    let complete = |worker, events| Action::CompleteScan {
        worker,
        scan,
        events,
        checkpoint: "next".into(),
        error: None,
    };
    assert!(
        ask(&mut window, message(3, complete(owner, vec![])), 3)
            .await
            .is_err()
    );
    let mut invalid = event.clone();
    invalid.revision.clear();
    assert!(
        ask(
            &mut window,
            message(4, complete(worker, vec![event.clone(), invalid])),
            4
        )
        .await
        .is_err()
    );
    assert!(board().sources[0].checkpoint.is_empty());
    assert!(board().items.is_empty());
    let mut other = event.clone();
    other.attributes.clear();
    let accepted = complete(worker, vec![other, event.clone(), event]);
    ask(&mut window, message(5, accepted.clone()), 5)
        .await
        .unwrap();
    assert!(ask(&mut window, message(6, accepted), 6).await.is_err());
    assert_eq!(board().sources[0].checkpoint, "next");
    assert_eq!(board().items.len(), 1);
    let i = board().items.remove(0);
    assert_eq!(i.phase, Phase::Approval);
    assert!(i.attempts.is_empty());
    let approve = Action::Decide {
        item: i.id,
        stage: 0,
        attempts: 0,
        approve: true,
    };
    ask(&mut window, message(7, approve.clone()), 7)
        .await
        .unwrap();
    assert!(ask(&mut window, message(8, approve), 8).await.is_err());
    let running = |stage| {
        until(TIMEOUT, "stage worker", || {
            let i = board().items.remove(0);
            if i.stage != stage || i.phase != Phase::Running {
                return None;
            }
            let id = i.attempts.last()?.session;
            let s = listed(&rig.hub, id)?;
            assert!(!s.command.contains("--dangerously-skip-permissions"));
            Some(id)
        })
    };
    let first = running(0);
    let report = |worker| Action::FinishStep {
        worker,
        report: Report {
            success: true,
            summary: "Ready for review".into(),
        },
    };
    assert!(
        ask(&mut window, message(9, report(worker)), 9)
            .await
            .is_err()
    );
    ask(&mut window, message(10, report(first)), 10)
        .await
        .unwrap();
    let second = running(1);
    assert_ne!(first, second);
    ask(&mut window, message(11, report(second)), 11)
        .await
        .unwrap();
    until(TIMEOUT, "completed", || {
        (board().items[0].phase == Phase::Done).then_some(())
    });
    assert!(
        rig.hub.turns(None, Some(second), None)[0].turns[0]
            .prompt
            .contains("Ready for review")
    );
    assert_eq!(board().items[0].attempts.len(), 2);
    assert!(listed(&rig.hub, worker).is_some());
    ask(&mut window, message(12, Action::Scan { source }), 12)
        .await
        .unwrap();
    until(TIMEOUT, "second scan", || {
        let s = board().sources.remove(0);
        assert_eq!(s.watcher, Some(worker));
        (s.scan.is_some() && s.scan != Some(scan)).then_some(())
    });
}
