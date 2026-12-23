use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use common::*;
use tokio::sync::broadcast::{self, error::TryRecvError};
use vilicus_helper::{
    Hub, HubConfig, channel, claude::ClaudeConfig, hub::SpawnRequest, session::StreamItem,
    shell::default_shell,
};
use vilicus_protocol::{
    ClaudeInfo, ClaudeRole, ClaudeSpawn, ClaudeState, HISTORY_LINES, MessageFrom, ProjectInfo,
    SessionTurns, TurnInfo, Uuid,
};
use vilicus_term::Screen;

const FAKE: &str = env!("CARGO_BIN_EXE_fake_claude");
const CARRY_ON_CAP: &str =
    "This session took 5 messages from its controller in a row; post a needs you instead";
const SIZE: &str = "A message must be 1 byte to 16 KiB";

/// Claude sessions run the fake in `<dir>\claude`; typing is held 1 s after a window's input
/// and confirmed within 3 s.
fn claude_config(dir: &Path) -> ClaudeConfig {
    ClaudeConfig {
        claude_exe: FAKE.into(),
        hook_args: vec!["--fake-hook".into()],
        hold_after_input: Duration::from_secs(1),
        confirm_within: Duration::from_secs(3),
        ..ClaudeConfig::new(
            dir.join("claude"),
            channel::scratch_pipe_name("hooks"),
            PathBuf::from(FAKE),
        )
    }
}

/// A hub running the fake (`quiet`: running `Start-Sleep`, so its Claude sessions never
/// start), with projects Acme and Beta in folders under `dir`.
fn hub(dir: &Path, quiet: bool) -> TestHub {
    configured_hub(dir, quiet, claude_config(dir))
}

fn configured_hub(dir: &Path, quiet: bool, config: ClaudeConfig) -> TestHub {
    let claude = ClaudeConfig {
        command_override: quiet.then(|| "Start-Sleep 600".to_owned()),
        ..config
    };
    let hub = TestHub::new(HubConfig {
        token: TOKEN.into(),
        hostname: "test-host".into(),
        shell: default_shell(),
        claude: Some(claude),
        ..Default::default()
    });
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

/// `req` with the first prompt `text`, from `from` (none: the user's own).
fn first_prompt(mut req: SpawnRequest, text: &str, from: Option<MessageFrom>) -> SpawnRequest {
    let claude = req.claude.as_mut().unwrap();
    claude.prompt = Some(text.into());
    claude.from = from;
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

fn acme() -> MessageFrom {
    MessageFrom::Controller {
        project: "Acme".into(),
    }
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

/// Session `id`'s Claude info now.
fn claude_of(hub: &Hub, id: Uuid) -> ClaudeInfo {
    let session = hub.list().into_iter().find(|s| s.id == id);
    session
        .and_then(|s| s.claude)
        .unwrap_or_else(|| panic!("{id} has no Claude info"))
}

/// Session `id`'s Claude info, once it satisfies `pred`.
fn claude_until(hub: &Hub, id: Uuid, what: &str, pred: impl Fn(&ClaudeInfo) -> bool) -> ClaudeInfo {
    until(TIMEOUT, what, || Some(claude_of(hub, id)).filter(&pred))
}

fn state_until(hub: &Hub, id: Uuid, state: ClaudeState) -> ClaudeInfo {
    claude_until(hub, id, &format!("{state:?}"), |c| c.state == state)
}

/// Session `id`'s turns.
fn turns(hub: &Hub, id: Uuid) -> Vec<TurnInfo> {
    let sessions: Vec<SessionTurns> = hub.turns(None, Some(id), None);
    sessions
        .into_iter()
        .next()
        .map(|s| s.turns)
        .unwrap_or_default()
}

/// Session `id`'s record as saved (what the next background part reads).
fn record(dir: &Path, id: Uuid) -> serde_json::Value {
    let file = dir
        .join("claude")
        .join("sessions")
        .join(format!("{id}.json"));
    serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap()
}

/// A viewer of one session from its start: everything the session has shown since.
struct Viewer {
    screen: Screen,
    rx: broadcast::Receiver<StreamItem>,
}

impl Viewer {
    fn new(hub: &Hub, id: Uuid) -> Viewer {
        let (_, a) = hub.attach(id, 100, 30).expect("a snapshot");
        Viewer {
            screen: Screen::from_snapshot(a.cols, a.rows, HISTORY_LINES, &a.snapshot),
            rx: a.rx,
        }
    }

    /// The history and the screen, with what has arrived meanwhile.
    fn text(&mut self) -> String {
        loop {
            match self.rx.try_recv() {
                Ok(StreamItem::Output(data)) => {
                    self.screen.process(&data);
                }
                Ok(StreamItem::Resized { cols, rows }) => self.screen.resize(cols, rows),
                Err(TryRecvError::Empty | TryRecvError::Closed) => break,
                Err(TryRecvError::Lagged(n)) => panic!("the viewer missed {n} items"),
            }
        }
        all_rows(&self.screen).join("\n")
    }
}
