#![cfg(windows)]
//! The feed on the background part: posts, replies typed into the controller that posted, and
//! Vilicus's own entries about its Claude sessions. `claude` is the fake Claude
//! (`fake_claude.exe`, its own hook with `--fake-hook`), logging its prompts with `--fake-log`;
//! a hub whose Claude sessions run `Start-Sleep` instead keeps them `Starting`, so nothing is
//! typed into them. A session is stuck after 1 s at start, and a typed message must be
//! confirmed within 3 s. The feed file, records and pipes are scratch ones, and every session
//! ends when its test's hub is dropped (see `TestHub`).

#[allow(dead_code)] // each test file uses only part of it
mod common;

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use common::*;
use tokio::sync::broadcast::error::TryRecvError;
use vilicus_helper::{
    Hub, HubConfig, channel,
    claude::ClaudeConfig,
    hook::{self, HOOK_VERSION, HookFrame},
    hosts::{HostLauncher, HostsConfig},
    hub::SpawnRequest,
    session::StreamItem,
    shell::default_shell,
};
use vilicus_protocol::{
    ClaudeRole, ClaudeSpawn, ClaudeState, ClientMsg, FEATURE_CONTROLLERS, FEATURE_PROJECTS,
    FeedAuthor, FeedEntry, FeedKind, FeedSession, HISTORY_LINES, MessageFrom, NeedsYouState,
    NewEntry, ProjectInfo, ServerMsg, Uuid,
};
use vilicus_term::Screen;

const FAKE: &str = env!("CARGO_BIN_EXE_fake_claude");
const NOT_WAITING: &str = "That entry is not waiting for an answer";
const NO_FEATURE: &str = "This app doesn't support controllers; update it";

/// Claude sessions run the fake in `<dir>\claude`, stuck after 60 s at start (no session of
/// these tests takes that long, so none posts a stray "needs you"), a typed message confirmed
/// within 3 s.
fn claude_config(dir: &Path) -> ClaudeConfig {
    ClaudeConfig {
        claude_exe: FAKE.into(),
        hook_args: vec!["--fake-hook".into()],
        confirm_within: Duration::from_secs(3),
        ..ClaudeConfig::new(
            dir.join("claude"),
            channel::scratch_pipe_name("hooks"),
            PathBuf::from(FAKE),
        )
    }
}

/// A hub on `test-host` (no network) with its feed in `<dir>\feed.json`, running the fake
/// (`quiet`: running `Start-Sleep`, so its Claude sessions never start).
fn hub_config(dir: &Path, quiet: bool) -> HubConfig {
    let claude = ClaudeConfig {
        command_override: quiet.then(|| "Start-Sleep 600".to_owned()),
        ..claude_config(dir)
    };
    HubConfig {
        token: TOKEN.into(),
        hostname: "test-host".into(),
        shell: default_shell(),
        claude: Some(claude),
        feed_file: Some(dir.join("feed.json")),
        ..Default::default()
    }
}

/// `hub` with projects Acme and Beta, in folders under `dir`.
fn with_projects(hub: TestHub, dir: &Path) -> TestHub {
    for name in ["Acme", "Beta"] {
        let folder = dir.join(name);
        std::fs::create_dir_all(&folder).unwrap();
        let project = ProjectInfo {
            description: String::new(),
            name: name.into(),
            color: "#7C6CF2".into(),
            folder: folder.to_string_lossy().into_owned(),
            direnv: false,
        };
        hub.set_project(project, None).unwrap();
    }
    hub
}

/// The hub of `hub_config`, with projects.
fn hub(dir: &Path, quiet: bool) -> TestHub {
    with_projects(TestHub::new(hub_config(dir, quiet)), dir)
}

/// The hub of `hub_config`, with projects, whose sessions are stuck after 1 s at start.
fn stuck_hub(dir: &Path) -> TestHub {
    let mut cfg = hub_config(dir, false);
    if let Some(claude) = &mut cfg.claude {
        claude.stuck_after = Duration::from_secs(1);
    }
    with_projects(TestHub::new(cfg), dir)
}

/// A Claude worker of `project` (task `Login bug`), permissions skipped, with `args` for
/// `claude` (the fake's flags) and no first prompt.
fn worker(project: &str, args: &str) -> SpawnRequest {
    SpawnRequest {
        cols: 100,
        rows: 30,
        project: Some(project.into()),
        task: Some("Login bug".into()),
        claude: Some(ClaudeSpawn {
            skip_permissions: true,
            prompt: None,
            args: args.into(),
            from: None,
        }),
        ..Default::default()
    }
}

/// `project`'s controller (task `Controller`).
fn controller(project: &str, args: &str) -> SpawnRequest {
    SpawnRequest {
        task: Some("Controller".into()),
        role: ClaudeRole::Controller,
        ..worker(project, args)
    }
}

/// `req` with the user's first prompt `text`.
fn first_prompt(mut req: SpawnRequest, text: &str) -> SpawnRequest {
    req.claude.as_mut().unwrap().prompt = Some(text.into());
    req
}

/// The fake's flag to log its arguments and prompts to `file`.
fn log_to(file: &Path) -> String {
    format!("--fake-log '{}'", file.display())
}

/// The prompts the fake logged to `file`, in order (line breaks as `⏎`).
fn prompts(file: &Path) -> Vec<String> {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.strip_prefix("prompt: "))
        .map(str::to_owned)
        .collect()
}

/// A new entry of `kind` from Acme's controller about Acme.
fn acme_entry(kind: FeedKind, text: &str) -> NewEntry {
    NewEntry {
        project: Some("Acme".into()),
        author: FeedAuthor::Controller {
            project: "Acme".into(),
        },
        kind,
        text: text.into(),
        task: None,
        links: Vec::new(),
        session: None,
    }
}

fn needs_you(text: &str) -> NewEntry {
    acme_entry(FeedKind::NeedsYou, text)
}

/// What `f` returns once it is `Some`; panics after `limit`.
fn until<T>(limit: Duration, what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(found) = f() {
            return found;
        }
        assert!(Instant::now() < deadline, "never {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn state_until(hub: &Hub, id: Uuid, state: ClaudeState) {
    until(TIMEOUT, &format!("{state:?}"), || {
        let session = hub.list().into_iter().find(|s| s.id == id)?;
        (session.claude?.state == state).then_some(())
    });
}

/// Entry `id` of `hub`'s feed now.
fn entry(hub: &Hub, id: Uuid) -> FeedEntry {
    let feed = hub.feed();
    let found = feed.iter().find(|e| e.id == id).cloned();
    found.unwrap_or_else(|| panic!("no entry {id} in {feed:?}"))
}

/// Vilicus's entries about session `session`, oldest first.
fn vilicus_entries(hub: &Hub, session: Uuid) -> Vec<FeedEntry> {
    let feed = hub.feed().into_iter();
    feed.filter(|e| e.author == FeedAuthor::Vilicus)
        .filter(|e| e.session.is_some_and(|s| s.id == session))
        .collect()
}

/// The entries saved in `<dir>\feed.json`, as JSON.
fn saved(dir: &Path) -> serde_json::Value {
    let text = std::fs::read_to_string(dir.join("feed.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

/// Waits until session `id`'s screen shows `text` (so typed input reaches the program that
/// shows it, not the shell before it).
fn screen_shows(hub: &Hub, id: Uuid, text: &str) {
    let (_, attachment) = hub.attach(id, 100, 30).expect("a snapshot");
    let mut screen = Screen::from_snapshot(
        attachment.cols,
        attachment.rows,
        HISTORY_LINES,
        &attachment.snapshot,
    );
    let mut rx = attachment.rx;
    let deadline = Instant::now() + TIMEOUT;
    while !screen.vt().contents().contains(text) {
        match rx.try_recv() {
            Ok(StreamItem::Output(data)) => {
                screen.process(&data);
            }
            Ok(StreamItem::Resized { cols, rows }) => screen.resize(cols, rows),
            Err(TryRecvError::Empty) => {
                assert!(
                    Instant::now() < deadline,
                    "the screen never showed {text:?}: {}",
                    screen.vt().contents()
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("the stream ended ({e}): {}", screen.vt().contents()),
        }
    }
}

fn is_feed(m: &ServerMsg) -> bool {
    matches!(m, ServerMsg::Feed { .. } | ServerMsg::FeedEntry { .. })
}

fn is_answer(m: &ServerMsg) -> bool {
    matches!(m, ServerMsg::Ok { .. } | ServerMsg::Error { .. })
}

/// Reads `ws` until it had both the `ok` of `request` and a `feed_entry` for which `pred`
/// holds (in either order); returns that entry. Panics on an error.
async fn ok_and_entry(
    ws: &mut Ws,
    request: u64,
    mut pred: impl FnMut(&FeedEntry) -> bool,
) -> FeedEntry {
    let (mut ok, mut found) = (false, None);
    while !(ok && found.is_some()) {
        match next(ws, TIMEOUT).await {
            Next::Msg(ServerMsg::Ok { request: r }) if r == request => ok = true,
            Next::Msg(ServerMsg::FeedEntry { entry }) if pred(&entry) => found = Some(entry),
            Next::Msg(ServerMsg::Error {
                message, request, ..
            }) => {
                panic!("error {message:?} for request {request:?}")
            }
            Next::Msg(_) => {}
            other => panic!("expected ok {request} and a feed entry, got {other:?}"),
        }
    }
    found.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_post_reaches_controllers_windows_only() {
    let dir = tempfile::tempdir().unwrap();
    let (addr, hub) = start_with(hub_config(dir.path(), true)).await;

    // At login: the (empty) feed.
    let (mut window, _) = connect_with_features(addr, TOKEN, &[FEATURE_CONTROLLERS]).await;
    match recv_until(&mut window, is_feed, TIMEOUT).await {
        Some(ServerMsg::Feed { entries }) => assert!(entries.is_empty(), "{entries:?}"),
        other => panic!("expected the feed, got {other:?}"),
    }
    let (mut old, _) = connect_with_features(addr, TOKEN, &[FEATURE_PROJECTS]).await;

    // A post: `ok`, and the new entry for every controllers window.
    let mut posted = acme_entry(FeedKind::Done, "Took WEB-118, session started");
    posted.task = Some("WEB-118".into());
    posted.links = vec!["https://example.com/pr/9".into()];
    let post = |entry: NewEntry, request| ClientMsg::Post {
        entry,
        poster: None,
        request,
    };
    send(&mut window, post(posted.clone(), 1)).await;
    let entry = ok_and_entry(&mut window, 1, |_| true).await;
    assert_eq!(
        (&entry.kind, entry.text.as_str(), &entry.author),
        (
            &FeedKind::Done,
            "Took WEB-118, session started",
            &posted.author
        )
    );
    assert_eq!(
        (
            entry.project.as_deref(),
            entry.task.as_deref(),
            &entry.links
        ),
        (Some("Acme"), Some("WEB-118"), &posted.links)
    );
    assert_eq!(entry.needs_you, None);
    assert_eq!(hub.feed(), std::slice::from_ref(&entry));

    // A window without the feature hears nothing of it, and can't post.
    send(&mut old, post(needs_you("Deploy?"), 2)).await;
    match recv_until(&mut old, |m| is_feed(m) || is_answer(m), TIMEOUT).await {
        Some(ServerMsg::Error {
            message,
            request: Some(2),
            ..
        }) => assert_eq!(message, NO_FEATURE),
        other => panic!("expected the refusal, got {other:?}"),
    }
    let heard = recv_until(&mut old, is_feed, Duration::from_millis(500)).await;
    assert!(heard.is_none(), "{heard:?}");
    assert_eq!(hub.feed().len(), 1);

    // Nobody posts as Vilicus but Vilicus.
    let mut forged = acme_entry(FeedKind::Problem, "forged");
    forged.author = FeedAuthor::Vilicus;
    send(&mut window, post(forged, 3)).await;
    match recv_until(&mut window, is_answer, TIMEOUT).await {
        Some(ServerMsg::Error {
            request: Some(3), ..
        }) => {}
        other => panic!("expected an error for request 3, got {other:?}"),
    }
    // A post that breaks a limit is refused.
    send(&mut window, post(acme_entry(FeedKind::Done, ""), 4)).await;
    match recv_until(&mut window, is_answer, TIMEOUT).await {
        Some(ServerMsg::Error {
            request: Some(4), ..
        }) => {}
        other => panic!("expected an error for request 4, got {other:?}"),
    }
    assert_eq!(hub.feed().len(), 1);

    // A window that logs in later gets it at login.
    let (mut later, _) = connect_with_features(addr, TOKEN, &[FEATURE_CONTROLLERS]).await;
    match recv_until(&mut later, is_feed, TIMEOUT).await {
        Some(ServerMsg::Feed { entries }) => assert_eq!(entries, std::slice::from_ref(&entry)),
        other => panic!("expected the feed, got {other:?}"),
    }

    // Answering and dismissing over the wire: `ok`, and the changed entry for every window.
    let open = hub.post(needs_you("Deploy to prod?"), None).unwrap();
    send(
        &mut window,
        ClientMsg::ReplyFeed {
            id: open.id,
            text: "yes".into(),
            request: 5,
        },
    )
    .await;
    let answered = ok_and_entry(&mut window, 5, |e| {
        e.id == open.id && e.needs_you != open.needs_you
    })
    .await;
    assert!(
        matches!(&answered.needs_you, Some(NeedsYouState::Answered { reply, .. }) if reply == "yes"),
        "{answered:?}"
    );
    let changed = recv_until(
        &mut later,
        |m| matches!(m, ServerMsg::FeedEntry { entry } if *entry == answered),
        TIMEOUT,
    )
    .await;
    assert!(
        changed.is_some(),
        "the other window never heard of the answer"
    );
    let other = hub.post(needs_you("Merge it?"), None).unwrap();
    send(
        &mut window,
        ClientMsg::DismissFeed {
            id: other.id,
            request: 6,
        },
    )
    .await;
    let dismissed = ok_and_entry(&mut window, 6, |e| {
        e.id == other.id && e.needs_you != other.needs_you
    })
    .await;
    assert!(
        matches!(dismissed.needs_you, Some(NeedsYouState::Dismissed { .. })),
        "{dismissed:?}"
    );
    send(
        &mut window,
        ClientMsg::DismissFeed {
            id: entry.id,
            request: 7,
        },
    )
    .await;
    match recv_until(&mut window, is_answer, TIMEOUT).await {
        Some(ServerMsg::Error {
            message,
            request: Some(7),
            ..
        }) => assert_eq!(message, NOT_WAITING),
        other => panic!("expected the refusal, got {other:?}"),
    }
    // Replies and dismissals need the feature too.
    for msg in [
        ClientMsg::ReplyFeed {
            id: other.id,
            text: "yes".into(),
            request: 8,
        },
        ClientMsg::DismissFeed {
            id: other.id,
            request: 9,
        },
    ] {
        send(&mut old, msg).await;
        match recv_until(&mut old, |m| is_feed(m) || is_answer(m), TIMEOUT).await {
            Some(ServerMsg::Error {
                message,
                request: Some(8 | 9),
                ..
            }) => assert_eq!(message, NO_FEATURE),
            other => panic!("expected the refusal, got {other:?}"),
        }
    }
}

#[test]
fn a_reply_is_typed_into_the_poster() {
    let dir = tempfile::tempdir().unwrap();
    let hub = hub(dir.path(), false);
    let log = dir.path().join("controller.log");
    let poster = hub.spawn(controller("Acme", &log_to(&log))).unwrap().id;
    state_until(&hub, poster, ClaudeState::Idle);

    let text = "Deploy to prod? Tests green, PR #42 merged";
    let posted = hub.post(needs_you(text), Some(poster)).unwrap();
    assert_eq!(posted.needs_you, Some(NeedsYouState::Open));
    assert_eq!(hub.feed(), std::slice::from_ref(&posted));

    hub.reply_feed(posted.id, "yes").unwrap();
    let answered = entry(&hub, posted.id);
    match &answered.needs_you {
        Some(NeedsYouState::Answered { reply, at }) => {
            assert_eq!(reply, "yes");
            assert!(*at >= posted.at, "{answered:?}");
        }
        other => panic!("not answered: {other:?}"),
    }
    let typed = until(TIMEOUT, "the reply", || prompts(&log).into_iter().next());
    assert_eq!(
        typed,
        "[from you, about \"Deploy to prod? Tests green, PR #42 merged\"] yes"
    );
    // Saved: the next background part has it too.
    let saved = saved(dir.path());
    let saved = saved.as_array().unwrap();
    assert_eq!(saved.len(), 1, "{saved:?}");
    assert_eq!(saved[0]["entry"]["needs_you"]["state"], "answered");
    assert_eq!(saved[0]["poster"], poster.to_string());
}

#[test]
fn a_long_entry_is_cut_in_the_tag() {
    let dir = tempfile::tempdir().unwrap();
    let hub = hub(dir.path(), false);
    let log = dir.path().join("controller.log");
    let poster = hub.spawn(controller("Acme", &log_to(&log))).unwrap().id;
    state_until(&hub, poster, ClaudeState::Idle);

    let text = "0123456789".repeat(10);
    let posted = hub.post(needs_you(&text), Some(poster)).unwrap();
    hub.reply_feed(posted.id, "go ahead").unwrap();
    let typed = until(TIMEOUT, "the reply", || prompts(&log).into_iter().next());
    assert_eq!(
        typed,
        format!("[from you, about \"{}…\"] go ahead", &text[..60])
    );
}

#[test]
fn dismiss_closes_without_a_message() {
    let dir = tempfile::tempdir().unwrap();
    let hub = hub(dir.path(), false);
    let log = dir.path().join("controller.log");
    let poster = hub.spawn(controller("Acme", &log_to(&log))).unwrap().id;
    state_until(&hub, poster, ClaudeState::Idle);

    let posted = hub
        .post(needs_you("Deploy to prod?"), Some(poster))
        .unwrap();
    hub.dismiss_feed(posted.id).unwrap();
    let dismissed = entry(&hub, posted.id);
    assert!(
        matches!(dismissed.needs_you, Some(NeedsYouState::Dismissed { at }) if at >= posted.at),
        "{dismissed:?}"
    );
    // Long enough for a message to be typed and its Enter sent.
    std::thread::sleep(Duration::from_millis(1500));
    assert!(prompts(&log).is_empty(), "{:?}", prompts(&log));
    let info = hub.list().into_iter().find(|s| s.id == poster).unwrap();
    assert!(info.claude.unwrap().queued.is_empty());
}

#[test]
fn a_closed_entry_takes_no_reply() {
    let dir = tempfile::tempdir().unwrap();
    let hub = hub(dir.path(), true);
    let poster = hub.spawn(controller("Acme", "")).unwrap().id;
    let queued = || {
        let info = hub.list().into_iter().find(|s| s.id == poster).unwrap();
        info.claude.unwrap().queued.len()
    };

    // Dismissed: no reply, and no second dismissal.
    let dismissed = hub.post(needs_you("Deploy?"), Some(poster)).unwrap();
    hub.dismiss_feed(dismissed.id).unwrap();
    assert_eq!(hub.reply_feed(dismissed.id, "yes"), Err(NOT_WAITING.into()));
    assert_eq!(hub.dismiss_feed(dismissed.id), Err(NOT_WAITING.into()));

    // Answered: one reply only.
    let answered = hub.post(needs_you("Merge?"), Some(poster)).unwrap();
    assert!(hub.reply_feed(answered.id, "").is_err());
    assert_eq!(
        entry(&hub, answered.id).needs_you,
        Some(NeedsYouState::Open)
    );
    hub.reply_feed(answered.id, "yes").unwrap();
    assert_eq!(hub.reply_feed(answered.id, "no"), Err(NOT_WAITING.into()));
    assert_eq!(hub.dismiss_feed(answered.id), Err(NOT_WAITING.into()));
    assert!(
        matches!(&entry(&hub, answered.id).needs_you, Some(NeedsYouState::Answered { reply, .. }) if reply == "yes")
    );

    // Entries that never asked anything.
    let done = hub
        .post(acme_entry(FeedKind::Done, "Merged"), None)
        .unwrap();
    assert_eq!(hub.reply_feed(done.id, "thanks"), Err(NOT_WAITING.into()));
    assert_eq!(hub.dismiss_feed(done.id), Err(NOT_WAITING.into()));
    assert!(hub.reply_feed(Uuid::new_v4(), "yes").is_err());
    assert!(hub.dismiss_feed(Uuid::new_v4()).is_err());

    // Only the one answer was queued.
    assert_eq!(queued(), 1);
}

#[test]
fn a_reply_to_vilicus_own_needs_you_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    // Sessions that never start: stuck after 1 s.
    let mut cfg = hub_config(dir.path(), true);
    cfg.claude.as_mut().unwrap().stuck_after = Duration::from_secs(1);
    let hub = with_projects(TestHub::new(cfg), dir.path());
    // A controller that would take the reply: the refusal is not for want of one.
    let acme = hub.spawn(controller("Acme", "")).unwrap().id;
    let stuck = hub.spawn(worker("Acme", "")).unwrap().id;
    let asked = until(TIMEOUT, "a needs you", || {
        vilicus_entries(&hub, stuck).into_iter().next()
    });
    assert_eq!(
        hub.reply_feed(asked.id, "yes"),
        Err("Open the session to answer".into())
    );
    assert_eq!(entry(&hub, asked.id).needs_you, Some(NeedsYouState::Open));
    let info = hub.list().into_iter().find(|s| s.id == acme).unwrap();
    assert!(info.claude.unwrap().queued.is_empty(), "nothing was queued");
    // Dismiss still closes it.
    hub.dismiss_feed(asked.id).unwrap();
    assert!(matches!(
        entry(&hub, asked.id).needs_you,
        Some(NeedsYouState::Dismissed { .. })
    ));
}

#[test]
fn a_reply_without_its_poster_goes_to_the_controller() {
    let dir = tempfile::tempdir().unwrap();
    let hub = hub(dir.path(), true);
    let acme_controller = hub.spawn(controller("Acme", "")).unwrap().id;
    let acme_worker = hub.spawn(worker("Acme", "")).unwrap().id;
    let root = hub
        .spawn(SpawnRequest {
            role: ClaudeRole::Root,
            project: None,
            task: None,
            ..worker("Acme", "")
        })
        .unwrap()
        .id;
    let queued = |id: Uuid| -> Vec<MessageFrom> {
        let info = hub.list().into_iter().find(|s| s.id == id).unwrap();
        info.claude
            .unwrap()
            .queued
            .into_iter()
            .map(|q| q.from)
            .collect()
    };
    let about = |text: &str| MessageFrom::You {
        about: Some(text.into()),
    };
    let reply = |entry: NewEntry, poster: Option<Uuid>| {
        let text = entry.text.clone();
        let posted = hub.post(entry, poster).unwrap();
        hub.reply_feed(posted.id, "yes").unwrap();
        text
    };

    // The poster, while it runs here.
    let to_worker = reply(needs_you("from the worker"), Some(acme_worker));
    assert_eq!(queued(acme_worker), [about(&to_worker)]);
    // Else the project's controller here: no poster, or one that isn't a Claude session here.
    let no_poster = reply(needs_you("no poster"), None);
    let gone = reply(needs_you("gone poster"), Some(Uuid::new_v4()));
    assert_eq!(queued(acme_controller), [about(&no_poster), about(&gone)]);
    // The root controller for an entry without a project.
    let mut rootless = acme_entry(FeedKind::NeedsYou, "about everything");
    rootless.project = None;
    rootless.author = FeedAuthor::Root;
    let to_root = reply(rootless, None);
    assert_eq!(queued(root), [about(&to_root)]);
    // Nobody: the reply stays in the feed.
    let mut beta = acme_entry(FeedKind::NeedsYou, "about Beta");
    beta.project = Some("Beta".into());
    let posted = hub.post(beta, None).unwrap();
    hub.reply_feed(posted.id, "later").unwrap();
    assert!(
        matches!(&entry(&hub, posted.id).needs_you, Some(NeedsYouState::Answered { reply, .. }) if reply == "later")
    );
    assert_eq!(queued(acme_controller).len(), 2);
    assert_eq!(queued(root).len(), 1);
    assert_eq!(queued(acme_worker).len(), 1);
}

#[test]
fn a_stuck_session_posts_and_closes_its_own_needs_you() {
    let dir = tempfile::tempdir().unwrap();
    let hub = stuck_hub(dir.path());
    let answered = hub.spawn(worker("Acme", "--fake-trust")).unwrap().id;
    let closed = hub.spawn(worker("Beta", "--fake-trust")).unwrap().id;

    let open = |id: Uuid| {
        until(TIMEOUT, "a needs you", || {
            let entries = vilicus_entries(&hub, id);
            (!entries.is_empty()).then_some(entries)
        })
    };
    let entries = open(answered);
    assert_eq!(entries.len(), 1, "{entries:?}");
    let stuck = &entries[0];
    assert_eq!(
        stuck.text,
        "\"Login bug\" on test-host is stuck at start: open it and answer Claude's question"
    );
    assert_eq!(
        (&stuck.kind, &stuck.author, &stuck.needs_you),
        (
            &FeedKind::NeedsYou,
            &FeedAuthor::Vilicus,
            &Some(NeedsYouState::Open)
        )
    );
    assert_eq!(
        (stuck.project.as_deref(), stuck.task.as_deref()),
        (Some("Acme"), Some("Login bug"))
    );
    assert_eq!(
        stuck.session,
        Some(FeedSession {
            machine: Uuid::nil(),
            id: answered
        })
    );
    assert!(stuck.links.is_empty());
    let other = open(closed);
    assert_eq!(other.len(), 1, "{other:?}");

    // Answering Claude's question closes it.
    screen_shows(&hub, answered, "Trust this folder? 1 = yes");
    assert!(hub.write(answered, b"1\r".to_vec()));
    state_until(&hub, answered, ClaudeState::Idle);
    let closed_entry = until(TIMEOUT, "the entry closed", || {
        let now = entry(&hub, stuck.id);
        matches!(now.needs_you, Some(NeedsYouState::Dismissed { .. })).then_some(now)
    });
    assert_eq!(closed_entry.text, stuck.text);
    assert_eq!(vilicus_entries(&hub, answered).len(), 1);

    // So does closing the session (Claude never started: it only ends).
    assert!(hub.close(closed));
    let gone = entry(&hub, other[0].id);
    assert!(
        matches!(gone.needs_you, Some(NeedsYouState::Dismissed { .. })),
        "{gone:?}"
    );
    assert_eq!(vilicus_entries(&hub, closed).len(), 1);
}

#[test]
fn a_waiting_session_posts_and_closes_its_own_needs_you() {
    let dir = tempfile::tempdir().unwrap();
    let hub = hub(dir.path(), false);
    let id = hub
        .spawn(first_prompt(
            worker("Acme", "--fake-ask --fake-work-ms 1500"),
            "deploy",
        ))
        .unwrap()
        .id;
    state_until(&hub, id, ClaudeState::Waiting);
    let entries = until(TIMEOUT, "a needs you", || {
        let entries = vilicus_entries(&hub, id);
        (!entries.is_empty()).then_some(entries)
    });
    assert_eq!(entries.len(), 1, "{entries:?}");
    let waiting = &entries[0];
    assert_eq!(
        waiting.text,
        "\"Login bug\" on test-host is waiting for an answer: Claude needs your permission to \
         use Bash"
    );
    assert_eq!(
        (&waiting.kind, &waiting.author, &waiting.needs_you),
        (
            &FeedKind::NeedsYou,
            &FeedAuthor::Vilicus,
            &Some(NeedsYouState::Open)
        )
    );
    assert_eq!(waiting.session.map(|s| s.id), Some(id));

    // The answer resumes this turn and closes the notice before Claude stops.
    assert!(hub.write(id, b"y\r".to_vec()));
    state_until(&hub, id, ClaudeState::Working);
    let closed = until(TIMEOUT, "the entry closed", || {
        let now = entry(&hub, waiting.id);
        matches!(now.needs_you, Some(NeedsYouState::Dismissed { .. })).then_some(now)
    });
    assert_eq!(closed.text, waiting.text);
    state_until(&hub, id, ClaudeState::Idle);
    assert_eq!(vilicus_entries(&hub, id).len(), 1);
}

/// What spooled while no background part ran reaches the feed once the next one starts.
#[test]
fn hooks_spooled_while_away_post_and_close_entries() {
    let dir = tempfile::tempdir().unwrap();
    let pipe = channel::scratch_pipe_name("feed-spool");
    let config = || HubConfig {
        hosts: HostsConfig {
            pipe: pipe.clone(),
            markers: Some(dir.path().join("hosts")),
            launcher: HostLauncher::InProcess,
        },
        ..hub_config(dir.path(), true)
    };
    let first = with_projects(TestHub::new(config()), dir.path());
    let spawn = || first.spawn(worker("Acme", "")).unwrap().id;
    let (known, dismissed, asked, answered, ended) = (spawn(), spawn(), spawn(), spawn(), spawn());
    let ask = |question: &str| {
        serde_json::json!({"hook_event_name": "Notification",
            "notification_type": "permission_prompt", "message": question})
    };
    // Posted already: one still open (its hook got no answer and spooled too), one the user
    // dismissed.
    let applied = first.test_hook_event(known, ask("Known?"));
    first.test_hook_event(dismissed, ask("Dismissed?"));
    let gone = vilicus_entries(&first, dismissed)[0].id;
    first.dismiss_feed(gone).unwrap();
    let acme = MessageFrom::Controller {
        project: "Acme".into(),
    };
    (first.queue_message(ended, acme, "carry on".into(), false)).unwrap();
    first.shutdown();

    let spool = |session: Uuid, frame: Uuid, event: serde_json::Value| {
        let frame = HookFrame {
            version: HOOK_VERSION,
            frame,
            session,
            pid: 0,
            created: 0,
            event,
        };
        hook::spool(&dir.path().join("claude").join("spool"), &frame).unwrap();
        // They are read in the order of their milliseconds.
        std::thread::sleep(Duration::from_millis(5));
    };
    spool(known, applied, ask("Known?"));
    spool(asked, Uuid::new_v4(), ask("Asked?"));
    spool(answered, Uuid::new_v4(), ask("Answered?"));
    let stop = serde_json::json!({"hook_event_name": "Stop", "last_assistant_message": "done"});
    spool(answered, Uuid::new_v4(), stop);
    let end = serde_json::json!({"hook_event_name": "SessionEnd", "reason": "other"});
    spool(ended, Uuid::new_v4(), end);

    // Made before any assertion, so its drop ends the sessions whatever fails.
    let second = TestHub::new(config());
    let texts = |id: Uuid| {
        let entries = vilicus_entries(&second, id).into_iter();
        entries
            .map(|e| (e.text, e.needs_you == Some(NeedsYouState::Open)))
            .collect::<Vec<_>>()
    };
    let waiting =
        |question: &str| format!("\"Login bug\" on test-host is waiting for an answer: {question}");
    assert_eq!(texts(known), [(waiting("Known?"), true)]);
    assert_eq!(texts(dismissed), [(waiting("Dismissed?"), false)]);
    assert_eq!(texts(asked), [(waiting("Asked?"), true)]);
    assert_eq!(texts(answered), []);
    let problem = "Couldn't deliver a message from Acme controller to \"Login bug\" on test-host: \
                   Claude ended";
    assert_eq!(texts(ended), [(problem.to_owned(), false)]);
}

#[test]
fn a_failed_delivery_posts_a_problem() {
    let dir = tempfile::tempdir().unwrap();
    let hub = hub(dir.path(), false);
    let acme = MessageFrom::Controller {
        project: "Acme".into(),
    };
    // Claude never takes it.
    let deaf = hub.spawn(worker("Acme", "--fake-deaf")).unwrap().id;
    // Claude ends first: queued while it works on its last turn.
    let args = "--fake-die-after 1 --fake-work-ms 1000";
    let dying = hub
        .spawn(first_prompt(worker("Acme", args), "go"))
        .unwrap()
        .id;
    // The short-lived one first: the deaf one stays idle.
    state_until(&hub, dying, ClaudeState::Working);
    hub.queue_message(dying, acme.clone(), "carry on".into(), false)
        .unwrap();
    state_until(&hub, deaf, ClaudeState::Idle);
    hub.queue_message(deaf, acme, "are you there".into(), false)
        .unwrap();

    let problem = |id: Uuid| {
        until(Duration::from_secs(15), "a problem", || {
            vilicus_entries(&hub, id)
                .into_iter()
                .find(|e| e.kind == FeedKind::Problem)
        })
    };
    let not_taken = problem(deaf);
    assert_eq!(
        not_taken.text,
        "Unconfirmed message from Acme controller to \"Login bug\" on test-host: No submit confirmation within 3 s. Review the draft in the terminal. Queued messages wait until you submit a prompt."
    );
    assert_eq!(
        (&not_taken.author, &not_taken.needs_you),
        (&FeedAuthor::Vilicus, &None)
    );
    assert_eq!(
        (not_taken.project.as_deref(), not_taken.task.as_deref()),
        (Some("Acme"), Some("Login bug"))
    );
    let ended = problem(dying);
    assert_eq!(
        ended.text,
        "Couldn't deliver a message from Acme controller to \"Login bug\" on test-host: Claude \
         ended"
    );
    // One entry per failed message.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(vilicus_entries(&hub, deaf).len(), 1);
    assert_eq!(vilicus_entries(&hub, dying).len(), 1);
}
