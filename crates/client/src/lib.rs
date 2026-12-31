//! UI-free connection manager for Vilicus helpers: one connection per machine with auth,
//! reconnect with backoff and re-attach, and a terminal screen per attached session.
//!
//! The UI reads each machine's [`MachineState`] through [`Client::lock`] and is told to look
//! again through the `wake` callback, which runs after every change, on a network thread and
//! never while the state is locked. Requests go to the machine's network task through a
//! queue, so they never block the caller.
//!
//! Members of this computer's machine network (a [`MachineConfig`] with the network key) are
//! reached over secure connections at any of their addresses, only as the machine they are
//! (its id), and through this computer's own background part when no address works
//! ([`RelayVia`]). This computer's own background part tells the network itself
//! ([`MachineState::network`]); the network requests (`discover`, `ask_to_join`, ...) go to a
//! machine's helper like the project requests.

mod connection;
pub mod download;
pub mod machines;
pub mod transfer;
pub mod update;
pub mod upload;

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use serde::{Deserialize, Serialize};
use tokio::{runtime::Runtime, sync::mpsc};
use vilicus_protocol::ClientMsg;
pub use vilicus_protocol::{
    AgentProvider, Allowance, ClaudeInfo, ClaudeRole, ClaudeSpawn, ClaudeState, CodexSpawn,
    ControllerInfo, ControllerSettings, DesktopState, DiagnosticScope, FEATURE_CODEX_CONTROLLERS,
    FEATURE_CODEX_SESSIONS, FEATURE_CONTROLLER_SCHEDULER, FEATURE_CONTROLLERS,
    FEATURE_DIRECT_PROJECT_SCHEDULES, FEATURE_NETWORK, FEATURE_PROJECT_FOLDERS, FEATURE_PROJECTS,
    FEATURE_SCHEDULE_ACTIONS, FEATURE_SCHEDULE_PERMISSIONS, FailedUpdate, FeedAuthor, FeedEntry,
    FeedKind, FeedSession, JoinProgress, JoinRequestInfo, MemberInfo, MessageFrom, NearbyMachine,
    NeedsYouState, NetworkInfo, NewEntry, ProjectInfo, PromptSchedule, QueuedInfo, RequestId,
    ScheduleAction, SchedulePatch, ScheduleStatus, ScheduleTarget, SessionInfo, SessionStatus,
    SessionTurns, TurnInfo, UPDATE_MAX_SIZE, Uuid,
};
pub use vilicus_protocol::{
    ControllerClaim, FEATURE_AUTOMATION_ADVICE, FEATURE_CRON_SCHEDULES,
    FEATURE_REMOTE_CONTROLLER_OFF, UNNAMED_SESSION, automation, cron, factory, session_name,
};
pub use vilicus_secure::NetworkKey;
pub use vilicus_term::Screen;

use connection::Command;
pub use connection::{RELAY_AFTER, TRY_STAGGER};

/// A machine to connect to. Only `name`, `address` and `token` are written to `machines.toml`;
/// the rest comes from the network (the app fills it in for members) and lives in memory.
///
/// `Debug` never shows the token, the key or the relay's token.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineConfig {
    /// Shown to the user.
    pub name: String,
    /// `host:port` of the machine's helper: the first address tried.
    pub address: String,
    /// The helper's token, for a connection without the key.
    pub token: String,
    /// The network key: with it the machine is a member, reached over a secure connection
    /// (and without the token).
    #[serde(skip)]
    pub key: Option<NetworkKey>,
    /// More `host:port` addresses, tried after `address`, in order.
    #[serde(skip)]
    pub addresses: Vec<String>,
    /// The machine id that must answer: a helper reporting another one is not this machine.
    #[serde(skip)]
    pub id: Option<Uuid>,
    /// This computer's own background part, which can relay the connection to member `id`
    /// (with the key) when none of the addresses works.
    #[serde(skip)]
    pub relay: Option<RelayVia>,
    /// This computer's own machine: its token goes only to this computer (a specific `listen`
    /// address, such as the VPN's, may be another computer's while it isn't this one's).
    #[serde(skip)]
    pub this_computer: bool,
}

impl std::fmt::Debug for MachineConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MachineConfig")
            .field("name", &self.name)
            .field("address", &self.address)
            .field("token", &"..")
            .field("key", &self.key)
            .field("addresses", &self.addresses)
            .field("id", &self.id)
            .field("relay", &self.relay)
            .field("this_computer", &self.this_computer)
            .finish()
    }
}

/// This computer's own background part, as a relay to members: its address over loopback (or
/// the address it listens on) and its token.
///
/// `Debug` never shows the token.
#[derive(Clone, PartialEq, Eq)]
pub struct RelayVia {
    pub address: String,
    pub token: String,
}

impl std::fmt::Debug for RelayVia {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayVia")
            .field("address", &self.address)
            .field("token", &"..")
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ConnState {
    /// The first attempt to connect, until it succeeds or fails.
    Connecting,
    Connected {
        hostname: String,
        desktop: DesktopState,
    },
    /// Not connected; retrying in the background. Stays `Offline` (with the latest reason)
    /// during retries.
    Offline { reason: String },
}

/// How the helper answered a request made with an id.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    /// Done (`set_project`, `remove_project`, `set_task`).
    Done,
    /// The session the helper started for a `spawn_task`.
    Spawned(Uuid),
    /// The turns the helper answered a `read_turns` with.
    Turns(Vec<SessionTurns>),
    Diagnostics(vilicus_protocol::SessionDiagnostics),
    Folders(vilicus_protocol::FolderListing),
    MachineLogs(Vec<vilicus_protocol::ActionRecord>),
    AutomationContext(automation::AutomationContext),
    /// `set_project`: the machine has no such folder (as it names it) and stored nothing; the
    /// same request with `create_folder` creates it there.
    FolderMissing(String),
    /// Refused or failed; the message is for the user.
    Failed(String),
    /// A session of a project didn't start because direnv failed (the message is for the
    /// user); the same request with `without_direnv` starts it.
    DirenvFailed(String),
}

/// Where a new session of a project goes, and how it starts.
#[derive(Clone, Copy, Debug)]
pub struct NewSession<'a> {
    pub project: &'a str,
    pub task: &'a str,
    pub cols: u16,
    pub rows: u16,
    /// Skip the project's direnv: the user's answer to [`Outcome::DirenvFailed`].
    pub without_direnv: bool,
}

#[derive(Default)]
pub struct TerminalActivity {
    pub bytes: u64,
    pub chunks: u64,
    pub max_parse_us: u64,
    pub snapshots: u64,
    pub max_replay_us: u64,
}

/// What the client knows about one machine.
pub struct MachineState {
    pub restore_offer: Option<vilicus_protocol::RestoreOffer>,
    /// Received PTY output since the window last sampled this machine.
    pub terminal_activity: TerminalActivity,
    receiver_waiting: Arc<AtomicBool>,
    /// Optional terminal-only stream for a viewer rendering its own terminal.
    terminal_stream: Option<(Uuid, mpsc::Sender<vilicus_protocol::ServerMsg>)>,
    pub config: MachineConfig,
    pub conn: ConnState,
    /// The helper's sessions, oldest first. Kept while offline.
    pub sessions: Vec<SessionInfo>,
    /// Identifies the connection that supplied the current list. None while offline or
    /// waiting for the first list after login, when `sessions` may still be cached.
    pub session_list_connection: Option<Uuid>,
    /// One screen per attached session, from its first snapshot on. Kept while offline.
    pub screens: HashMap<Uuid, Screen>,
    /// The latest failed request (e.g. a spawn), for the UI to show (and clear). Cleared by
    /// the next `spawn` and when the machine connects.
    pub last_error: Option<String>,
    /// The session the helper started for this client's latest `spawn`, for the UI to select
    /// (and take).
    pub spawned: Option<Uuid>,
    /// The helper's features, from its latest login. Kept while offline.
    pub features: Vec<String>,
    /// The helper's projects, replaced by every list it sends. Kept while offline.
    pub projects: Vec<ProjectInfo>,
    /// The answers to requests made with an id (`spawn_task`, `set_project`, ...); the UI
    /// removes what it reads (`Client::take_outcome`).
    pub outcomes: HashMap<RequestId, Outcome>,
    /// What the helper said about its build at its latest login. Kept while offline.
    pub helper: HelperBuild,
    /// The machine's id in its network, from its latest login (`None` for a helper without the
    /// network). Kept while offline.
    pub machine_id: Option<Uuid>,
    /// The name of the background part that relays the connection (this computer's own, as
    /// the machine list names it); `None` when the connection is direct, or there is none.
    pub via: Option<String>,
    /// The address that last worked from here (a direct connection to the right machine),
    /// tried first while it is one of the machine's addresses. In memory only.
    pub last_address: Option<String>,
    /// The network, as this computer's own background part tells its own windows: only from
    /// a token connection from this computer, the one that gets the key. Kept while offline.
    pub network: Option<NetworkInfo>,
    /// No reply yet, or the member's latest (possibly empty) advertisement.
    pub web_gateway: Option<Option<vilicus_protocol::WebGatewayInfo>>,
    pub web_ui_status: Option<vilicus_protocol::WebUiStatus>,
    /// The machines the latest `discover` found.
    pub nearby: Option<Vec<NearbyMachine>>,
    /// How this machine's own request to join another network stands. One still running is
    /// dropped at a login (the helper sends it again if it still runs); one that is over stays
    /// until the next request.
    pub join: Option<JoinProgress>,
    /// The open requests to join this machine's network, replaced by every list the helper
    /// sends; emptied at a login (the helper sends them again).
    pub join_requests: Vec<JoinRequestInfo>,
    /// The machine's feed: replaced by every `feed`, upserted by every `feed_entry`. Kept while
    /// offline.
    pub feed: Vec<FeedEntry>,
    /// The controllers set up on this machine (the root's first, then by project), replaced by
    /// every `controllers` message. Kept while offline.
    pub controllers: Vec<ControllerInfo>,
    /// Whether the network's controllers are paused, as this machine last said. Kept while
    /// offline.
    pub paused: bool,
    /// Whether `controllers` and `paused` were said on the current connection: cleared at each
    /// login, set by the helper's next `controllers` message (the last of its greeting).
    pub controllers_known: bool,
    /// The network's controller claims as this machine last said (helpers with
    /// `remote_controller_off`), replaced by every `controllers` message. Kept while offline.
    pub claims: Vec<ControllerClaim>,
}

/// What a helper said about its build in `auth_ok`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HelperBuild {
    /// The running build's id; `None` for a development build (never sent anything).
    pub build: Option<String>,
    /// Whether the running build was published.
    pub published: bool,
    /// `arm64` or `x64`.
    pub arch: Option<String>,
    /// The path of the helper's exe on its machine.
    pub exe: Option<String>,
    /// The newest update this helper rejected that is newer than its running build.
    pub failed: Option<FailedUpdate>,
}

impl MachineState {
    /// Sample while holding this state lock. The machine's terminal receiver sets
    /// the flag after failing to acquire it and clears it once it has the lock.
    pub fn terminal_receiver_waiting(&self) -> bool {
        self.receiver_waiting.load(Ordering::Relaxed)
    }

    fn publish_terminal(&mut self, id: Uuid, frame: vilicus_protocol::ServerMsg) {
        if let Some((selected, sender)) = &self.terminal_stream
            && *selected == id
            && sender.try_send(frame).is_err()
        {
            self.terminal_stream = None;
        }
    }

    /// Subscribe before attaching. A slow reader gets a closed stream and can reattach
    /// for a fresh snapshot. Other protocol messages (including credentials) stay private.
    pub fn stream_terminal(&mut self, id: Uuid) -> mpsc::Receiver<vilicus_protocol::ServerMsg> {
        let (sender, receiver) = mpsc::channel(32);
        self.terminal_stream = Some((id, sender));
        receiver
    }

    pub(crate) fn new(config: MachineConfig) -> MachineState {
        MachineState {
            restore_offer: None,
            terminal_activity: TerminalActivity::default(),
            receiver_waiting: Arc::default(),
            terminal_stream: None,
            config,
            conn: ConnState::Connecting,
            sessions: Vec::new(),
            session_list_connection: None,
            screens: HashMap::new(),
            last_error: None,
            spawned: None,
            features: Vec::new(),
            projects: Vec::new(),
            outcomes: HashMap::new(),
            helper: HelperBuild::default(),
            machine_id: None,
            via: None,
            last_address: None,
            network: None,
            web_gateway: None,
            web_ui_status: None,
            nearby: None,
            join: None,
            join_requests: Vec::new(),
            feed: Vec::new(),
            controllers: Vec::new(),
            paused: false,
            controllers_known: false,
            claims: Vec::new(),
        }
    }

    /// Whether the machine is connected and its helper knows projects (older helpers don't).
    pub fn supports_projects(&self) -> bool {
        self.supports(FEATURE_PROJECTS)
    }

    /// Whether the machine is connected and its helper knows the machine network (older
    /// helpers don't).
    pub fn supports_network(&self) -> bool {
        self.supports(FEATURE_NETWORK)
    }

    /// Whether the machine is connected and its helper runs Claude sessions (older helpers
    /// don't): the window offers Claude sessions, queued messages and turns only then.
    pub fn supports_controllers(&self) -> bool {
        self.supports(FEATURE_CONTROLLERS)
    }

    pub fn supports_performance_reports(&self) -> bool {
        self.supports(vilicus_protocol::FEATURE_PERFORMANCE_REPORT)
    }

    pub fn supports(&self, feature: &str) -> bool {
        matches!(self.conn, ConnState::Connected { .. })
            && self.features.iter().any(|f| f == feature)
    }
}

pub(crate) type Wake = Arc<dyn Fn() + Send + Sync>;

/// Locks a machine's state. A panic while it was held leaves it usable.
pub(crate) fn lock(state: &Mutex<MachineState>) -> MutexGuard<'_, MachineState> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Connections to a fixed list of machines, each run by its own task.
pub struct Client {
    machines: Vec<Machine>,
    /// Runs the machines' tasks; `None` only while dropping.
    runtime: Option<Runtime>,
    /// The latest request id handed out.
    last_request: AtomicU64,
    /// Tells the UI to look again after changes the caller itself makes.
    wake: Wake,
}

struct Machine {
    state: Arc<Mutex<MachineState>>,
    commands: mpsc::UnboundedSender<Command>,
}

impl Client {
    pub fn request_web_gateway(&self, m: usize) {
        self.send(m, Command::Network(ClientMsg::GetWebGateway));
    }

    /// Starts connecting to every machine. `wake` is called from a network thread after every
    /// change to a machine's state (the app passes `egui::Context::request_repaint`).
    pub fn new(machines: Vec<MachineConfig>, wake: Arc<dyn Fn() + Send + Sync>) -> Client {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("vilicus-client")
            .enable_all()
            .build()
            .expect("starting the client's runtime");
        let states: Vec<_> = machines
            .into_iter()
            .map(|config| Arc::new(Mutex::new(MachineState::new(config))))
            .collect();
        let all: connection::Machines = states.iter().cloned().collect();
        let client_wake = wake.clone();
        let machines = states
            .into_iter()
            .map(|state| {
                let (commands, rx) = mpsc::unbounded_channel();
                runtime.spawn(connection::run(
                    state.clone(),
                    all.clone(),
                    wake.clone(),
                    rx,
                ));
                Machine { state, commands }
            })
            .collect();
        Client {
            machines,
            runtime: Some(runtime),
            last_request: AtomicU64::new(0),
            wake: client_wake,
        }
    }

    pub fn machine_count(&self) -> usize {
        self.machines.len()
    }

    /// Machine `m`'s state (panics if there is no such machine). Hold it only briefly: the
    /// machine's network task waits for it.
    pub fn lock(&self, m: usize) -> MutexGuard<'_, MachineState> {
        lock(&self.machines[m].state)
    }

    /// Starts `command` (empty: a plain shell) in `cwd` (the user's home when `None`). The
    /// helper's answer sets `spawned`, or `last_error` if it failed. While the machine is not
    /// connected, sets `last_error` to "<name> is offline" instead.
    pub fn spawn(&self, m: usize, command: &str, cwd: Option<&str>, cols: u16, rows: u16) {
        self.send(
            m,
            Command::Spawn {
                command: command.to_owned(),
                cwd: cwd.map(str::to_owned),
                cols,
                rows,
            },
        );
    }

    /// Starts viewing session `id`: its screen appears in `screens` with the helper's
    /// snapshot and follows its output. Stays attached across reconnects until `detach`. The
    /// session takes `cols`x`rows` only if nobody else is viewing it.
    pub fn attach(&self, m: usize, id: Uuid, cols: u16, rows: u16) {
        self.send(m, Command::Attach { id, cols, rows });
    }

    /// Stops viewing session `id` and drops its screen.
    pub fn detach(&self, m: usize, id: Uuid) {
        self.send(m, Command::Detach { id });
    }

    /// Sends typed bytes to session `id`, preceded by a resize to `pane` (cols, rows) when the
    /// session's size differs: a session takes the size of the viewer that types into it.
    /// Dropped, not queued, while the machine is not connected.
    pub fn input(&self, m: usize, id: Uuid, data: Vec<u8>, pane: (u16, u16)) {
        self.send(
            m,
            Command::Input {
                id,
                data,
                pane: Some(pane),
            },
        );
    }

    /// Send input from a viewer that follows the host's terminal size.
    pub fn input_without_resize(&self, m: usize, id: Uuid, data: Vec<u8>) {
        self.send(
            m,
            Command::Input {
                id,
                data,
                pane: None,
            },
        );
    }

    /// Resizes session `id` to `cols`x`rows` ("Fit to my window"). Dropped while the machine
    /// is not connected.
    pub fn fit(&self, m: usize, id: Uuid, cols: u16, rows: u16) {
        self.send(m, Command::Fit { id, cols, rows });
    }

    /// Kills session `id` and removes it. While the machine is not connected, sets
    /// `last_error` to "<name> is offline" instead.
    pub fn close(&self, m: usize, id: Uuid) {
        self.send(m, Command::Close { id });
    }

    /// Deliver a remembered close only on the connection that listed this session.
    pub fn close_if_listed(&self, m: usize, id: Uuid, connection: Uuid) {
        self.send(m, Command::CloseIfListed { id, connection });
    }

    /// Starts `command` (empty: a plain shell) as the session `new`. The answer appears in
    /// `outcomes` under the returned id: `Spawned(id)`, `Failed` or `DirenvFailed`. Also sets
    /// `spawned`, like `spawn`.
    pub fn spawn_task(&self, m: usize, new: NewSession, command: &str) -> RequestId {
        self.request(m, |request| ClientMsg::Spawn {
            command: command.to_owned(),
            cwd: None,
            cols: new.cols,
            rows: new.rows,
            project: Some(new.project.to_owned()),
            task: Some(new.task.to_owned()),
            claude: None,
            without_direnv: new.without_direnv,
            request: Some(request),
        })
    }

    pub fn decide_restore(&self, m: usize, offer: Uuid, restore: bool) -> RequestId {
        self.request(m, |request| ClientMsg::DecideRestore {
            offer,
            restore,
            request,
        })
    }

    /// Adds or changes a project (`previous_name`: the name it had, when renaming; with
    /// `create_folder`, the machine creates a missing folder). The answer is `Done`, `Failed`
    /// or `FolderMissing` in `outcomes`.
    pub fn set_project(
        &self,
        m: usize,
        project: ProjectInfo,
        previous_name: Option<String>,
        create_folder: bool,
    ) -> RequestId {
        self.request(m, |request| ClientMsg::SetProject {
            description: Some(project.description),
            name: project.name,
            previous_name,
            color: project.color,
            folder: project.folder,
            direnv: project.direnv,
            create_folder,
            request: Some(request),
        })
    }

    /// Removes a project; its sessions keep running. The answer is `Done` or `Failed`.
    pub fn remove_project(&self, m: usize, name: &str) -> RequestId {
        self.request(m, |request| ClientMsg::RemoveProject {
            name: name.to_owned(),
            request: Some(request),
        })
    }

    /// Moves session `id` to task `task`. The answer is `Done` or `Failed`.
    pub fn set_task(&self, m: usize, id: Uuid, task: &str) -> RequestId {
        self.request(m, |request| ClientMsg::SetTask {
            id,
            task: task.to_owned(),
            request: Some(request),
        })
    }

    /// Starts the Claude session `new`: the helper builds the `claude` command line with its
    /// hooks. Answered like `spawn_task`. Only for machines whose helper has `controllers`.
    pub fn spawn_claude(&self, m: usize, new: NewSession, spawn: ClaudeSpawn) -> RequestId {
        self.request(m, |request| ClientMsg::Spawn {
            command: String::new(),
            cwd: None,
            cols: new.cols,
            rows: new.rows,
            project: Some(new.project.to_owned()),
            task: Some(new.task.to_owned()),
            claude: Some(spawn),
            without_direnv: new.without_direnv,
            request: Some(request),
        })
    }

    /// Starts the managed Codex session `new`. Answered like `spawn_task`.
    pub fn spawn_codex(&self, m: usize, new: NewSession, spawn: CodexSpawn) -> RequestId {
        self.request(m, |request| ClientMsg::SpawnCodex {
            project: new.project.to_owned(),
            task: new.task.to_owned(),
            cols: new.cols,
            rows: new.rows,
            spawn,
            without_direnv: new.without_direnv,
            request,
        })
    }

    /// Queues `text` from `from` for a managed session. The answer is `Done` or `Failed`.
    pub fn queue_message(&self, m: usize, id: Uuid, from: MessageFrom, text: &str) -> RequestId {
        self.request(m, |request| ClientMsg::QueueMessage {
            id,
            from,
            text: text.to_owned(),
            request,
        })
    }

    pub fn set_task_repeat(
        &self,
        controller: Uuid,
        id: Uuid,
        minutes: u32,
        text: String,
    ) -> RequestId {
        self.request(0, |request| ClientMsg::SetTaskRepeat {
            controller,
            id,
            minutes,
            text,
            request,
        })
    }

    pub fn send_performance_report(
        &self,
        m: usize,
        id: Uuid,
        report: vilicus_protocol::performance::Report,
    ) -> RequestId {
        self.request(m, |request| ClientMsg::AnalyzePerformance {
            id,
            report: Box::new(report),
            request,
        })
    }

    /// Drops queued message `message` of session `id`. The answer is `Done` or `Failed`.
    pub fn drop_message(&self, m: usize, id: Uuid, message: Uuid) -> RequestId {
        self.request(m, |request| ClientMsg::DropMessage {
            id,
            message,
            request,
        })
    }

    /// Posts `entry` to this machine's feed (`poster`: the session that posts, when it is one).
    /// The answer is `Done` or `Failed`.
    pub fn post(&self, m: usize, entry: NewEntry, poster: Option<Uuid>) -> RequestId {
        self.request(m, |request| ClientMsg::Post {
            entry,
            poster,
            request,
        })
    }

    /// Answers the open `needs_you` entry `id` with `text`. The answer is `Done` or `Failed`.
    pub fn reply_feed(&self, m: usize, id: Uuid, text: &str) -> RequestId {
        self.request(m, |request| ClientMsg::ReplyFeed {
            id,
            text: text.to_owned(),
            request,
        })
    }

    /// Closes the open `needs_you` entry `id` without a message. The answer is `Done` or
    /// `Failed`.
    pub fn dismiss_feed(&self, m: usize, id: Uuid) -> RequestId {
        self.request(m, |request| ClientMsg::DismissFeed { id, request })
    }

    /// Manage one controller schedule on machine `m`. The answer is `Done` or `Failed`.
    pub fn schedule_action(
        &self,
        m: usize,
        project: Option<String>,
        action: ScheduleAction,
    ) -> RequestId {
        self.request(m, |request| ClientMsg::ScheduleAction {
            project,
            action,
            request,
        })
    }

    /// Stores one controller's settings on machine `m`.
    pub fn set_controller(&self, m: usize, settings: ControllerSettings) -> RequestId {
        self.request(m, |request| ClientMsg::SetController { settings, request })
    }

    /// Asks machine `m` to turn off the controller of `project` (`None`: the root) that runs on
    /// the away member `machine` (see `ClientMsg::TurnOffController`). The answer is `Done` or
    /// `Failed`; a helper without `remote_controller_off` fails it at once.
    pub fn turn_off_controller(
        &self,
        m: usize,
        project: Option<String>,
        machine: Uuid,
    ) -> RequestId {
        self.request(m, |request| ClientMsg::TurnOffController {
            project,
            machine,
            request,
        })
    }

    pub fn start_first_root(&self, provider: AgentProvider) -> RequestId {
        self.request(0, |request| ClientMsg::StartFirstRoot { provider, request })
    }

    /// Pauses (or resumes) every controller of the network, through machine `m`. The answer is
    /// `Done` or `Failed`.
    pub fn set_paused(&self, m: usize, paused: bool) -> RequestId {
        self.request(m, |request| ClientMsg::SetPaused { paused, request })
    }

    /// Asks the controller of `project` running on machine `m` for its standup summary now.
    /// The answer is `Done` or `Failed` (it isn't running there).
    pub fn summary_now(&self, m: usize, project: &str) -> RequestId {
        self.request(m, |request| ClientMsg::SummaryNow {
            project: project.to_owned(),
            request,
        })
    }

    /// Asks machine `m` (the controller's) for leave to do `what` within the caps on starts and
    /// tells; granted, it is counted. The answer is `Done`, or `Failed` with which cap.
    pub fn allow(&self, m: usize, what: Allowance) -> RequestId {
        self.request(m, |request| ClientMsg::Allow { what, request })
    }

    /// Session `id`'s run of controller messages starts again from none. No answer; dropped
    /// while the machine is offline or its helper has no `controllers`.
    pub fn reset_carry_on(&self, m: usize, id: Uuid) {
        self.send(m, Command::Controllers(ClientMsg::ResetCarryOn { id }));
    }

    pub fn project_automation(
        &self,
        m: usize,
        project: &str,
        action: automation::AutomationAction,
    ) -> RequestId {
        self.request(m, |request| ClientMsg::ProjectAutomation {
            project: project.to_owned(),
            action,
            request,
        })
    }

    pub fn list_folders(&self, m: usize, path: Option<String>, after: Option<String>) -> RequestId {
        self.request(m, |request| ClientMsg::ListFolders {
            path,
            after,
            request,
        })
    }

    pub fn read_machine_logs(&self, m: usize, query: vilicus_protocol::LogQuery) -> RequestId {
        self.request(m, |request| ClientMsg::ReadMachineLogs { query, request })
    }

    pub fn read_diagnostics(&self, m: usize, id: Uuid, scope: DiagnosticScope) -> RequestId {
        self.request(m, |request| ClientMsg::ReadDiagnostics {
            id,
            scope,
            request,
        })
    }

    /// Asks for the turns of this machine's Claude sessions (of `project`, of session `id`, or
    /// all; with `since` in unix ms only those asked then or later). The answer is
    /// `Turns(..)` or `Failed`.
    pub fn read_turns(
        &self,
        m: usize,
        project: Option<&str>,
        id: Option<Uuid>,
        since: Option<u64>,
    ) -> RequestId {
        self.request(m, |request| ClientMsg::ReadTurns {
            project: project.map(str::to_owned),
            id,
            since,
            request,
        })
    }

    /// Looks for machines on the local network, through this machine's helper (only this
    /// computer's own background part answers). The answer is `Done` with `nearby` filled in,
    /// or `Failed`.
    pub fn discover(&self, m: usize) -> RequestId {
        self.request(m, |request| ClientMsg::Discover {
            request: Some(request),
        })
    }

    /// Asks the machine at `address` to let this machine (`m`: this computer's own) join its
    /// network. `Done` once the ask started; then `join` follows it.
    pub fn ask_to_join(&self, m: usize, address: &str) -> RequestId {
        self.request(m, |request| ClientMsg::AskToJoin {
            address: address.to_owned(),
            request: Some(request),
        })
    }

    /// The code `join` shows matches the member's: join once a member approves. A failure
    /// sets `last_error`; then `join` follows it.
    pub fn confirm_join(&self, m: usize) {
        self.send(m, Command::Network(ClientMsg::ConfirmJoin));
    }

    /// Gives up this machine's request to join. A failure sets `last_error`; then `join`
    /// follows it.
    pub fn cancel_join(&self, m: usize) {
        self.send(m, Command::Network(ClientMsg::CancelJoin));
    }

    /// Lets the machine of join request `id` (from `join_requests`) in, once it confirms too.
    /// The answer is `Done` or `Failed`.
    pub fn approve_join(&self, m: usize, id: Uuid) -> RequestId {
        self.request(m, |request| ClientMsg::ApproveJoin {
            id,
            request: Some(request),
        })
    }

    /// Turns join request `id` down. The answer is `Done` or `Failed`.
    pub fn deny_join(&self, m: usize, id: Uuid) -> RequestId {
        self.request(m, |request| ClientMsg::DenyJoin {
            id,
            request: Some(request),
        })
    }

    /// Renames member `id` of the network (this machine or another member). The answer is
    /// `Done` or `Failed`.
    pub fn rename_machine(&self, m: usize, id: Uuid, name: &str) -> RequestId {
        self.request(m, |request| ClientMsg::RenameMachine {
            id,
            name: name.to_owned(),
            request: Some(request),
        })
    }

    /// Makes this machine (`m`: this computer's own) leave its network for a network of one.
    /// The answer is `Done` or `Failed`.
    pub fn reset_network(&self, m: usize) -> RequestId {
        self.request(m, |request| ClientMsg::ResetNetwork {
            request: Some(request),
        })
    }

    /// Changes machine `m`'s name and addresses: `addresses` are all of them, the one to try
    /// first first (it becomes `address`, the rest `addresses`; none leaves only the relay).
    /// The UI is woken, so the name shows at once; the addresses are used from the next attempt
    /// to connect (the connection there is, if any, stays).
    pub fn update_machine(&self, m: usize, name: String, addresses: Vec<String>) {
        let mut addresses = addresses.into_iter();
        {
            let mut s = self.lock(m);
            s.config.name = name;
            s.config.address = addresses.next().unwrap_or_default();
            s.config.addresses = addresses.collect();
        }
        // Not under the lock: the UI reads the state when it runs.
        (self.wake)();
    }

    /// Removes and returns the answer to `request`, if it has come.
    pub fn take_outcome(&self, m: usize, request: RequestId) -> Option<Outcome> {
        self.lock(m).outcomes.remove(&request)
    }

    /// Queues a message that carries a fresh request id; while the machine is not connected,
    /// when it drops before answering, or when its helper predates the feature the message
    /// needs (projects, the network), the outcome is `Failed`.
    fn request(&self, m: usize, msg: impl FnOnce(RequestId) -> ClientMsg) -> RequestId {
        let request = self.last_request.fetch_add(1, Ordering::Relaxed) + 1;
        let msg = msg(request);
        self.send(m, Command::Request { request, msg });
        request
    }

    fn send(&self, m: usize, cmd: Command) {
        // Fails only when the machine's task is gone, i.e. while dropping.
        let _ = self.machines[m].commands.send(cmd);
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // Doesn't wait for the tasks, e.g. one resolving a host name; they end by themselves.
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const TOKEN: &str = "s3cr3t-token-value";
    const RELAY_TOKEN: &str = "l0cal-relay-token";

    fn member() -> MachineConfig {
        MachineConfig {
            name: "Office".into(),
            address: "10.0.0.3:7777".into(),
            token: TOKEN.into(),
            key: Some(NetworkKey::generate()),
            addresses: vec!["192.168.1.20:7777".into()],
            id: Some(Uuid::from_u128(3)),
            relay: Some(RelayVia {
                address: "127.0.0.1:7777".into(),
                token: RELAY_TOKEN.into(),
            }),
            this_computer: false,
        }
    }

    #[derive(Serialize, Deserialize)]
    struct File {
        machine: Vec<MachineConfig>,
    }

    #[test]
    fn machines_toml_holds_only_the_name_address_and_token() {
        let text = toml::to_string_pretty(&File {
            machine: vec![member()],
        })
        .unwrap();
        assert_eq!(
            text,
            format!(
                "[[machine]]\nname = \"Office\"\naddress = \"10.0.0.3:7777\"\ntoken = \"{TOKEN}\"\n"
            )
        );
        let read: File = toml::from_str(&text).unwrap();
        assert_eq!(
            read.machine,
            [MachineConfig {
                name: "Office".into(),
                address: "10.0.0.3:7777".into(),
                token: TOKEN.into(),
                ..Default::default()
            }]
        );
    }

    #[test]
    fn update_machine_wakes_the_ui() {
        let woken = Arc::new(AtomicU64::new(0));
        let counter = woken.clone();
        let client = Client::new(
            vec![MachineConfig {
                name: "Gone".into(),
                address: "127.0.0.1:1".into(),
                ..Default::default()
            }],
            Arc::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            }),
        );
        // Wait until the first attempt has failed, so connecting wakes nothing meanwhile.
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while !matches!(client.lock(0).conn, ConnState::Offline { .. }) {
            assert!(std::time::Instant::now() < until, "never went offline");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(100));
        let before = woken.load(Ordering::SeqCst);
        client.update_machine(0, "Renamed".into(), vec!["127.0.0.1:2".into()]);
        assert!(
            woken.load(Ordering::SeqCst) > before,
            "no wake after a rename"
        );
        assert_eq!(client.lock(0).config.name, "Renamed");
    }

    #[test]
    fn debug_never_shows_the_key_or_a_token() {
        let config = member();
        let key = config.key.as_ref().unwrap().to_hex();
        let debug = format!("{config:?}");
        for secret in [TOKEN, RELAY_TOKEN, key.as_str()] {
            assert!(!debug.contains(secret), "a secret shows in Debug");
        }
        for shown in [
            "Office",
            "10.0.0.3:7777",
            "192.168.1.20:7777",
            "127.0.0.1:7777",
        ] {
            assert!(debug.contains(shown), "{shown} missing: {debug}");
        }
    }
}
