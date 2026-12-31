//! The helper's sessions and projects, shared by every connection. Every session runs in a
//! session host of its own (see `hosts`), so it outlives the hub.

use std::{
    collections::HashMap,
    hint::black_box,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, RwLock, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use tokio::sync::{Semaphore, SemaphorePermit, broadcast, oneshot, watch};
use uuid::Uuid;
use vilicus_protocol::{
    AgentProvider, Allowance, ClaudeRole, ClaudeSpawn, ClaudeState, ControllerInfo,
    ControllerSettings, DesktopState, FeedAuthor, FeedEntry, FeedKind, JoinRequestInfo, MemberInfo,
    MessageFrom, NeedsYouNote, NewEntry, PeerMsg, ProjectInfo, SessionInfo, SessionStatus,
    SessionTurns, session_name,
};
use vilicus_secure::NetworkKey;

use crate::{
    channel::StartSpec,
    claude::{
        Applied, Claude, ClaudeConfig, Effect, FailReason, MESSAGE_MAX, Queued, SIZE_REFUSED,
        Sender, not_running, now_ms, session_env,
    },
    clock::{Clock, SystemClock},
    controllers::{Allowances, Controllers, Sharing},
    direnv::{Direnv, DirenvError, EnvChanges, apply, base_env},
    feed::{self, Feed},
    hook::{HOOK_VERSION, HookFrame},
    hosts::{Hosts, HostsConfig},
    join::Joins,
    link::HostLink,
    links::Links,
    log,
    network::{NetworkConfig, NetworkState, check_machine_name, load_or_create, local_addresses},
    projects::{MissingFolder, Projects, SetError, check_folder, check_name, check_task_name, key},
    session::Attachment,
    update::UpdateConfig,
};

pub use crate::controllers::ControllerTiming;

/// How long a hub remembers the nonce of a probe it sent (its own responder ignores it).
const PROBE_MEMORY: Duration = Duration::from_secs(5);
/// How long a Reset waits for its `leaving` to go out on every link.
const LEAVE_WAIT: Duration = Duration::from_secs(2);

#[derive(Default)]
pub struct HubConfig {
    /// Clients must present this in `auth`.
    pub token: String,
    /// Reported to clients in `auth_ok`.
    pub hostname: String,
    /// The shell sessions run in.
    pub shell: String,
    /// `projects.toml`; `None` keeps the projects in memory only.
    pub projects_file: Option<PathBuf>,
    /// How project sessions run direnv.
    pub direnv: Direnv,
    /// Where the sessions' hosts connect and how they start. The default (in-process hosts on
    /// a scratch pipe, no markers) is safe for tests.
    pub hosts: HostsConfig,
    /// Build information and automatic release checks for this exe.
    pub update: Option<UpdateConfig>,
    /// The machine network; `None` means no network at all.
    pub network: Option<NetworkConfig>,
    /// Claude Code sessions; `None` starts none and announces no `controllers` feature.
    pub claude: Option<ClaudeConfig>,
    /// `feed.json`; `None` keeps the feed in memory only.
    pub feed_file: Option<PathBuf>,
    /// `controllers.toml`: the controllers' settings, claims and pause; `None` keeps them in
    /// memory only.
    pub controllers_file: Option<PathBuf>,
    /// How the controllers that are on here are kept running (with `claude`).
    pub controller_timing: ControllerTiming,
    /// The time of the controllers (their summary schedule, caps and revs) and of the feed;
    /// `None` is the system's clock ([`SystemClock`]).
    pub clock: Option<Arc<dyn Clock>>,
}

/// A session to start. With `project`, the session starts in that project's folder (`cwd` is
/// ignored) with its direnv environment if the project loads one, and carries the labels.
/// With `claude`, it is a Claude session (`command` is not used).
#[derive(Debug, Clone, Default)]
pub struct SpawnRequest {
    pub command: String,
    pub cwd: Option<String>,
    pub cols: u16,
    pub rows: u16,
    pub project: Option<String>,
    pub task: Option<String>,
    pub claude: Option<ClaudeSpawn>,
    /// Agent to launch for a managed spawn.
    pub provider: AgentProvider,
    /// What the Claude session is for. Only Vilicus's own controllers (`Controller`, `Root`)
    /// may take the reserved task names.
    pub role: ClaudeRole,
    /// The role's own arguments for `claude`, before the user's.
    pub extras: Vec<String>,
    /// A window's or a controller's spawn: `Some(this_computer)` (a token login from this
    /// computer, see [`Hub::queue_message`]); its first prompt's `from` then follows the
    /// sender rules of a queued message. `None`: the background part's own.
    pub client: Option<bool>,
    /// Start without the project's direnv, whatever its setting (see [`DirenvFailed`]). Only
    /// for this start: it isn't saved, so a restore follows the project's setting.
    pub without_direnv: bool,
}

/// Why a spawn was refused before anything started (an unknown project, a bad task name). The
/// text is a complete sentence for the user; other spawn errors are not.
#[derive(Debug)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// direnv couldn't load the project's environment, so nothing started; the same request with
/// `without_direnv` starts. The text is a complete sentence for the user, like [`Refused`]'s.
#[derive(Debug)]
pub struct DirenvFailed(pub String);

impl std::fmt::Display for DirenvFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DirenvFailed {}

/// Where a session starts and with what: the parts of a [`StartSpec`] a request settles.
struct Start {
    cwd: Option<String>,
    env: EnvChanges,
    project: Option<String>,
    task: Option<String>,
}

/// Look in the PATH the session host will inherit, including any project direnv changes.
/// Relative entries use the project directory. The default command also searches the
/// Windows standalone installer location after all PATH entries.
fn resolve_agent_cli(exe: &str, cwd: &Path, env: &[(String, String)]) -> Option<PathBuf> {
    let path = Path::new(exe);
    #[cfg(unix)]
    let find_executable = |candidate: PathBuf| {
        use std::os::unix::fs::PermissionsExt;
        candidate
            .metadata()
            .ok()
            .filter(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .map(|_| candidate)
    };
    #[cfg(windows)]
    let find_executable = |candidate: PathBuf| {
        if path.extension().is_some() {
            return candidate.is_file().then_some(candidate);
        }
        ["exe", "cmd"]
            .into_iter()
            .map(|ext| candidate.with_extension(ext))
            .find(|p| p.is_file())
    };
    let cwd = std::path::absolute(cwd).ok()?;
    if path.components().count() > 1 {
        return find_executable(cwd.join(path));
    }
    let variable = |key: &str| {
        env.iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| value)
    };
    let found = variable("PATH").and_then(|value| {
        std::env::split_paths(value)
            .filter(|entry| !entry.as_os_str().is_empty())
            .find_map(|dir| find_executable(cwd.join(dir).join(path)))
    });
    #[cfg(unix)]
    return found;
    #[cfg(windows)]
    found.or_else(|| {
        if !exe.eq_ignore_ascii_case("codex") {
            return None;
        }
        let local = Path::new(variable("LOCALAPPDATA")?);
        let standalone = local.join(r"Programs\OpenAI\Codex\bin\codex.exe");
        (standalone.is_absolute() && standalone.is_file()).then_some(standalone)
    })
}

/// Check the same executable search path used for a local session, without launching a CLI.
pub fn installed_agents() -> Vec<AgentProvider> {
    let cwd = log::default_file().with_file_name("root-controller");
    installed_agents_in(&cwd, &base_env())
}

fn installed_agents_in(cwd: &Path, env: &[(String, String)]) -> Vec<AgentProvider> {
    [
        (AgentProvider::Claude, "claude"),
        (AgentProvider::Codex, "codex"),
    ]
    .into_iter()
    .filter_map(|(provider, exe)| resolve_agent_cli(exe, cwd, env).map(|_| provider))
    .collect()
}

/// All sessions and projects of this helper, and what its connections share.
///
/// The sessions are the links of [`Hosts`], whose registry lock is held only to look up, add
/// or remove a link. Methods documented as *blocking* wait on a session host (its start, a
/// snapshot, its end) or on direnv, so async code must call them through `spawn_blocking`.
/// Outside this module only weak references to links are held for long.
///
/// Dropping the hub stops serving the hosts but ends no session: call [`Hub::end_all`] for
/// that.
///
/// Lock order: `projects`, then the registry, then a link's own locks; the Claude records'
/// lock is a leaf. direnv never runs and nothing waits on a host under a hub lock or the
/// registry's.
pub struct Hub {
    cfg: HubConfig,
    workspace: Mutex<crate::workspace::Workspace>,
    hosts: Arc<Hosts>,
    /// This machine's projects. Session labels change only under this lock, so a rename and a
    /// task change never interleave.
    projects: Mutex<Projects>,
    /// The projects as last published.
    project_list: watch::Sender<Vec<ProjectInfo>>,
    /// What undoes the direnv environment this helper inherited (none without `DIRENV_DIFF`),
    /// or why it can't be undone. Settled by the first spawn.
    inherited: OnceLock<Result<EnvChanges, String>>,
    /// Limit concurrent client launches that start Bash and project tools.
    /// Waiters stay on the async side, outside the blocking thread pool.
    env_starts: Semaphore,
    env_waiters: Semaphore,
    /// Wakes the publisher thread, optionally asking it to confirm the refresh.
    changed: mpsc::Sender<Option<oneshot::Sender<()>>>,
    /// The session list as last published.
    list: watch::Sender<Vec<SessionInfo>>,
    desktop: watch::Sender<DesktopState>,
    pub(crate) web_ui: watch::Sender<vilicus_protocol::WebUiStatus>,
    pub(crate) gateway_lookups: crate::web_gateway::GatewayLookups,
    disconnect: broadcast::Sender<()>,
    /// Orders window keystrokes with the delivery thread's paste/Enter decision and write.
    pub(crate) input_order: Mutex<()>,
    /// When a client last typed into any session.
    last_input: Mutex<Instant>,
    /// This machine's membership; `None` without `cfg.network`, or when the file was broken
    /// (then the hub runs without a network and leaves the file alone: see `network_broken`).
    /// Lock order: after `projects`; nothing else is taken while it is held.
    network: Mutex<Option<NetworkState>>,
    /// Why the membership file couldn't be used (a sentence for the user, never the key), when
    /// `cfg.network` asked for a network and loading it failed. Such a machine may have been a
    /// member: it takes token logins only from this computer (see `was_member`).
    network_broken: Option<String>,
    /// Counts changes of `network`, and of who is online.
    network_changed: watch::Sender<u64>,
    /// The links to other members (see `links`): inert until something links. Its lock is
    /// never taken while `network`'s is held, nor the other way round.
    pub(crate) links: Links,
    /// Which members can't be relayed to, so each costs a log line only now and then (see
    /// `relay::Quiet`). Its lock is a leaf.
    pub(crate) relay_failures: crate::relay::Quiet,
    /// This machine's own addresses as forced (`NetworkConfig.addresses`, or a test hook);
    /// `None` asks the system. Nothing else is taken while it is held.
    address_override: Mutex<Option<Vec<String>>>,
    /// The nonces of the discovery probes this hub sent lately, so its own responder never
    /// answers them. Nothing else is taken while it is held.
    probes_sent: Mutex<Vec<(Instant, [u8; 16])>>,
    /// Join requests and this machine's own ask (see `join`). Its lock is a leaf.
    pub(crate) joins: Joins,
    /// Held through a Reset, so that two never run at once. Taken before any other lock.
    resetting: Mutex<()>,
    /// Set (under the network lock) while a Reset has saved the new network but not switched
    /// to it yet: changes then stay in memory, and the old network is never saved over the new.
    saves_held: AtomicBool,
    /// The Claude sessions (with `cfg.claude`, which it holds from then on). Its lock comes
    /// after every other.
    claude: Option<Claude>,
    /// The latest unconfirmed or failed delivery attempts, as (session, message), newest last; at
    /// most `FAILURES_KEPT`. For tests (`test_failures`). Its lock is a leaf.
    failures: Mutex<Vec<(Uuid, Uuid)>>,
    /// The latest sessions a pause interrupted (one per Esc), newest last; at most
    /// `FAILURES_KEPT`. For tests (`test_interrupts`). Its lock is a leaf.
    interrupts: Mutex<Vec<Uuid>>,
    /// The last Esc into each session a pause interrupted: when, and whether the session has
    /// left `Working` since (see `interrupt`). Its lock is a leaf.
    escs: Mutex<HashMap<Uuid, (Instant, bool)>>,
    /// This machine's feed. Its lock is a leaf.
    feed: Feed,
    /// The controllers' settings here, the claims and the pause. Its lock is a leaf.
    controllers: Controllers,
    /// The counts of the caps on the controllers' starts and tells. Its lock is a leaf.
    allowances: Allowances,
    /// `cfg.clock`, or the system's.
    clock: Arc<dyn Clock>,
    /// Set once the sessions of an earlier background part had their chance to come back
    /// (`wait_for_hosts`): only then does the supervisor start controllers, so that it never
    /// starts a second one beside one on its way back.
    settled: AtomicBool,
    /// Held by the supervisor through each check, and by a rename of a project, which would look
    /// to it as if the controller had gone. Taken before every other lock.
    supervising: Mutex<()>,
    /// The names of the projects renamed since the start, by the key each had: a session whose
    /// start began under the old name (direnv may take long) gets the new one. A start holds it
    /// from there until its session is listed, so a rename finds every session. Taken before
    /// every lock but `supervising`.
    renamed: RwLock<HashMap<String, String>>,
    /// Dropped with the hub, which ends the hourly pruning (`feed::spawn_pruning`).
    _pruning: mpsc::Sender<()>,
}

/// How many failed messages `Hub::failures` keeps.
const FAILURES_KEPT: usize = 64;
/// Why a project isn't renamed while a controller from before `Record::follows_rename` runs.
const OLDER_CONTROLLER: &str = "Its controller was started by an older Vilicus and only knows the \
                                old name. Turn it off and on again, then rename the project";
/// Why a reply to Vilicus's own "needs you" is refused: no one would read it.
const VILICUS_ENTRY: &str = "Open the session to answer";

impl Hub {
    /// Starts serving the session hosts (`cfg.hosts`), and with `cfg.claude` the hook pipe,
    /// after the records are loaded. Panics only if the hosts' thread or runtime can't be
    /// made; a pipe that can't be served yet is logged and tried again.
    pub fn new(mut cfg: HubConfig) -> Arc<Hub> {
        let _span = crate::telemetry::Operation::Hub.enter();
        let clock = (cfg.clock.clone()).unwrap_or_else(|| Arc::new(SystemClock));
        let allowances_file = (cfg.claude.as_ref()).map(|c| c.dir.join("allowances.json"));
        let claude = cfg.claude.take().map(Claude::load);
        let (projects, warning) = Projects::load(cfg.projects_file.clone());
        if let Some(warning) = warning {
            log::line(warning);
        }
        let (feed, warning) = Feed::load(cfg.feed_file.clone(), clock.now_ms());
        if let Some(warning) = warning {
            log::line(warning);
        }
        let (pruning, prune_stop) = mpsc::channel();
        let mut network_broken = None;
        let network = cfg.network.as_ref().and_then(|n| {
            let arch = vilicus_build::Arch::current().as_str();
            match load_or_create(&n.file, &cfg.hostname, arch) {
                Ok(state) => Some(state),
                Err(e) => {
                    // Never overwrite a file that can't be read: run without a network, and
                    // say so (the error never quotes the file, which holds the key).
                    let why = broken_network_note(&n.file, &e);
                    log::line(&why);
                    network_broken = Some(why);
                    None
                }
            }
        });
        let (controllers, warning) = Controllers::load(cfg.controllers_file.clone());
        let controllers = controllers.with_clock(clock.clone());
        if let Some(warning) = warning {
            log::line(warning);
        }
        let (allowances, warning) = Allowances::load(allowances_file);
        if let Some(warning) = warning {
            log::line(warning);
        }
        let (changed, changes) = mpsc::channel();
        let on_change = {
            let changed = changed.clone();
            // Called on the registry's thread or the caller's: never takes a hub lock.
            Arc::new(move || {
                let _ = changed.send(None);
            })
        };
        let hosts = Hosts::start(cfg.hosts.clone(), on_change)
            .unwrap_or_else(|e| panic!("can't start serving the session hosts: {e}"));
        let address_override = cfg.network.as_ref().and_then(|n| n.addresses.clone());
        // The members' open sets move the feed's needs-you counter too.
        let links = Links::new(feed.needs_you_counter());
        let hub = Arc::new(Hub {
            workspace: Mutex::new(crate::workspace::Workspace::load(
                cfg.hosts
                    .markers
                    .as_deref()
                    .map(crate::workspace::directory),
            )),
            cfg,
            hosts,
            project_list: watch::Sender::new(projects.list()),
            projects: Mutex::new(projects),
            inherited: OnceLock::new(),
            env_starts: Semaphore::new(2),
            env_waiters: Semaphore::new(4),
            changed,
            list: watch::Sender::new(Vec::new()),
            desktop: watch::Sender::new(DesktopState::Unknown),
            web_ui: watch::Sender::new(vilicus_protocol::WebUiStatus::Disabled),
            gateway_lookups: Default::default(),
            disconnect: broadcast::channel(1).0,
            input_order: Mutex::new(()),
            last_input: Mutex::new(Instant::now()),
            network: Mutex::new(network),
            network_broken,
            network_changed: watch::Sender::new(0),
            links,
            relay_failures: crate::relay::Quiet::new(crate::relay::QUIET_FOR),
            address_override: Mutex::new(address_override),
            probes_sent: Mutex::new(Vec::new()),
            joins: Joins::new(),
            resetting: Mutex::new(()),
            saves_held: AtomicBool::new(false),
            claude,
            failures: Mutex::new(Vec::new()),
            interrupts: Mutex::new(Vec::new()),
            escs: Mutex::new(HashMap::new()),
            feed,
            controllers,
            allowances,
            clock,
            settled: AtomicBool::new(false),
            supervising: Mutex::new(()),
            renamed: RwLock::default(),
            _pruning: pruning,
        });
        // What the hooks spooled while no background part ran led to, before any newer one.
        let claude = hub.claude.as_ref();
        for (id, applied) in claude.map(Claude::take_replayed).unwrap_or_default() {
            hub.on_applied(id, &applied);
        }
        hub.start_claude();
        // Vilicus's own "needs you" about sessions that moved on otherwise.
        (hub.feed).close_stale(hub.now(), |id| claude.is_some_and(|c| c.needs_you(id)));
        feed::spawn_pruning(Arc::downgrade(&hub), prune_stop);
        let weak = Arc::downgrade(&hub);
        thread::spawn(move || publish(&weak, &changes));
        hub
    }

    pub(crate) fn file_base(&self, id: Uuid) -> Option<(String, bool)> {
        let session = self.hosts.get(id)?;
        if let Some(markers) = &self.cfg.hosts.markers {
            let path = crate::workspace::cwd_file(&crate::workspace::directory(markers), id);
            if let Ok(cwd) = std::fs::read_to_string(path)
                && std::path::Path::new(&cwd).is_absolute()
            {
                return Some((cwd, true));
            }
        }
        Some((session.info().cwd, false))
    }

    /// Where files uploaded for session `id` go: its project's folder here, or its current one
    /// when it has no project (or one this computer doesn't have).
    pub(crate) fn upload_destination(&self, id: Uuid) -> Option<crate::upload::Destination> {
        let (cwd, _) = self.file_base(id)?;
        let info = self.hosts.get(id)?.info();
        let project = info.project.as_deref().map(crate::projects::key);
        let folder = self
            .projects()
            .into_iter()
            .find_map(|p| (Some(crate::projects::key(&p.name)) == project).then_some(p.folder));
        Some(crate::upload::Destination {
            root: folder.unwrap_or(cwd).into(),
            session: info.task,
        })
    }

    /// All sessions, oldest first. Never waits on a host.
    pub fn list(&self) -> Vec<SessionInfo> {
        let mut list: Vec<_> = self.hosts.all().iter().map(|s| s.info()).collect();
        list.sort_by_key(|s| (s.started_at, s.id));
        if let Some(claude) = &self.claude {
            claude.fill(&mut list);
        }
        list
    }

    /// The turns of this machine's Claude sessions, closed ones included: of project `project`
    /// and of session `id` (all without them), only those asked at or after `since` (unix
    /// ms). Sessions by start, turns oldest first. As much as one answer carries: each
    /// session's newest 50 turns, and the newest turns of all within 2 MiB (see
    /// `claude::cap_answer`).
    pub fn turns(
        &self,
        project: Option<&str>,
        id: Option<Uuid>,
        since: Option<u64>,
    ) -> Vec<SessionTurns> {
        let all = (self.claude.as_ref()).map_or_else(Vec::new, |c| c.turns(project, id, since));
        crate::claude::cap_answer(all)
    }

    pub(crate) fn diagnostics(
        &self,
        id: Uuid,
        scope: &vilicus_protocol::DiagnosticScope,
    ) -> Result<vilicus_protocol::SessionDiagnostics, String> {
        self.claude
            .as_ref()
            .ok_or("Managed sessions are unavailable")?
            .diagnostics(id, scope)
    }

    /// Whether this hub starts Claude sessions (and has the `controllers` feature).
    pub(crate) fn runs_claude(&self) -> bool {
        self.claude.is_some()
    }

    /// Whether the network's controllers are paused: then only the user's own messages are
    /// queued and typed.
    pub fn paused(&self) -> bool {
        self.controllers.paused()
    }

    /// Pauses or resumes every controller of the network: here at once, and on the other
    /// members over the links. Paused (when they weren't), the controllers working here are
    /// interrupted (see `interrupt_if_paused`). Blocking: saves `controllers.toml`.
    pub fn set_paused(&self, paused: bool) {
        self.controllers.set_paused(paused, self.now());
        self.interrupt_if_paused();
    }

    /// Stores one controller's settings here (see [`Controllers::set`] for the checks): turned
    /// on, this machine runs it from now on, and the machine that ran it turns it off once the
    /// claim reaches it over the links. The supervisor starts or ends its session (see
    /// `controllers::spawn_supervisor`). Blocking: saves `controllers.toml`.
    pub fn set_controller(&self, s: ControllerSettings) -> Result<(), String> {
        // The projects' lock before (never under) the controllers'.
        // Held until it is saved: a rename in between would leave a setting under the old name.
        let projects = self.projects.lock().unwrap();
        let here = (s.project.as_deref())
            .and_then(|name| projects.get(name))
            .map(|p| p.name);
        let me = self.machine_id().unwrap_or_default();
        let project = s.project.clone();
        let now = self.now();
        let local = self.clock.local(now);
        let set = (self.controllers).set(s, here, self.hostname(), me, now, Some(local));
        drop(projects);
        // A file read again may bring a pause.
        self.interrupt_if_paused();
        if set.is_ok() {
            // The user acted on it (as a note that it keeps ending asks).
            self.close_controller_note(project.as_deref());
        }
        set
    }

    /// Turns off the controller of `project` (`None`: the root) that runs on the member
    /// `machine` while it is away (`Controllers::turn_off_away`): the claim goes to the other
    /// members over the links, and `machine` turns it off when it is back. Refused for a
    /// `machine` that isn't a member of this machine's network: the claim could never reach
    /// it. Blocking: saves `controllers.toml`.
    pub fn turn_off_controller(&self, project: Option<&str>, machine: Uuid) -> Result<(), String> {
        let member = self.with_network(|s| s.members.iter().any(|m| m.id == machine));
        if member != Some(true) {
            return Err("That machine is not a member of this machine's network".into());
        }
        let me = self.machine_id().unwrap_or_default();
        let done = (self.controllers).turn_off_away(project, machine, me, self.now());
        if done.is_ok() {
            log::line(format!(
                "recorded turning off the {} controller running on {}",
                project.map_or_else(|| "root".to_owned(), |p| format!("{}'s", p.trim())),
                crate::links::name_of(self, machine)
            ));
        }
        done
    }

    /// The claims as this machine has them, for the windows.
    pub fn controller_claims(&self) -> Vec<vilicus_protocol::ControllerClaim> {
        self.controllers.claims()
    }

    pub(crate) fn start_first_root(&self, provider: AgentProvider) -> Result<(), String> {
        let claude = self.claude.as_ref().ok_or("Controllers are unavailable")?;
        let folder = claude.cfg.dir.with_file_name("root-controller");
        let exe = match provider {
            AgentProvider::Claude => &claude.cfg.claude_exe,
            AgentProvider::Codex => &claude.cfg.codex_exe,
        };
        if resolve_agent_cli(exe, &folder, &base_env()).is_none() {
            return Err(format!(
                "The local background service cannot find {exe}. Check its PATH and restart Vilicus."
            ));
        }
        std::fs::create_dir_all(&folder)
            .map_err(|e| format!("Cannot create the root controller folder: {e}"))?;
        self.controllers.start_first_root(
            provider,
            &folder,
            self.machine_id().unwrap_or_default(),
            self.now(),
        )
    }

    /// Dismisses Vilicus's open note that the controller of `project` (`None`: the root)
    /// keeps ending or couldn't start. Blocking: saves the feed if it closed one.
    pub(crate) fn close_controller_note(&self, project: Option<&str>) {
        let task = crate::controllers::controller_task(project);
        self.feed.close_controller_note(project, task, self.now());
    }

    /// Apply a single schedule edit or persist a manual run request on this helper.
    pub fn schedule_action(
        &self,
        project: Option<&str>,
        action: vilicus_protocol::ScheduleAction,
    ) -> Result<(), String> {
        self.controllers.schedule_action(
            project,
            action,
            self.machine_id().unwrap_or_default(),
            self.now(),
        )
    }

    /// Asks the controller of `project` running here for its standup summary at once (the
    /// daily prompt; see `controllers::summary_now`). Blocking: saves its record.
    pub fn summary_now(&self, project: &str) -> Result<(), String> {
        crate::controllers::summary_now(self, project)
    }

    /// Grants `what` within the caps on the controllers' starts and tells, and counts it; or
    /// says which cap refuses it (see `controllers::allow`). Blocking: saves `allowances.json`.
    pub fn allow(&self, what: Allowance) -> Result<(), String> {
        crate::controllers::allow(self, what)
    }

    /// The counts of the caps on the controllers' starts and tells.
    pub(crate) fn allowances(&self) -> &Allowances {
        &self.allowances
    }

    /// When the latest summary of `project` (compared by key) was posted to this machine's
    /// feed (unix ms).
    pub(crate) fn last_summary(&self, project: &str) -> Option<u64> {
        self.feed.last_summary(project)
    }

    /// The sessions of the earlier background part that are expected back but haven't
    /// connected yet (see [`Hub::wait_for_hosts`]): late, not gone.
    pub(crate) fn late_sessions(&self) -> Vec<Uuid> {
        self.hosts.late()
    }

    /// Keeps projects from being renamed while the supervisor looks at the controllers.
    pub(crate) fn supervising(&self) -> MutexGuard<'_, ()> {
        crate::link::lock(&self.supervising)
    }

    /// The controllers' settings, claims and pause here (for the supervisor).
    pub(crate) fn controller_store(&self) -> &Controllers {
        &self.controllers
    }

    /// How the supervisor keeps the controllers running.
    pub(crate) fn controller_timing(&self) -> &ControllerTiming {
        &self.cfg.controller_timing
    }

    /// Once per pause (when the controllers went from running to paused): each controller
    /// session here that is working gets an Esc (see `interrupt`), written straight to its host
    /// (not as a window's typing, which would hold its messages and reset its run). Claude
    /// stops its turn; the delivery holds the controllers' messages until Resume.
    fn interrupt_if_paused(&self) {
        if self.controllers.take_pause().is_none() {
            return;
        }
        let Some(claude) = &self.claude else {
            return;
        };
        let working = (claude.controllers().into_iter())
            .filter(|r| r.state == ClaudeState::Working)
            .map(|r| r.id);
        for id in working {
            self.interrupt(id);
        }
    }

    /// One Esc into session `id` (a controller), straight to its host; never a second one
    /// within 2 s of the last, nor while the session hasn't left `Working` since (an Esc fires
    /// no Stop): in Claude Code a second Esc soon after opens the rewind selector, also across
    /// a quick Pause, Resume and Pause.
    fn interrupt(&self, id: Uuid) {
        let Some(session) = self.hosts.get(id) else {
            return;
        };
        {
            let mut escs = self.escs.lock().unwrap();
            let last = |(at, left): &(Instant, bool)| (at.elapsed(), *left);
            if !esc_allowed(escs.get(&id).map(last)) {
                return;
            }
            // Those that hold nothing back any more go.
            escs.retain(|_, esc| !esc_allowed(Some(last(esc))));
            escs.insert(id, (Instant::now(), false));
        }
        log::line(format!("session {id}: controllers paused; interrupting it"));
        session.write(b"\x1b".to_vec());
        let mut interrupts = self.interrupts.lock().unwrap();
        interrupts.push(id);
        let over = interrupts.len().saturating_sub(FAILURES_KEPT);
        interrupts.drain(..over);
    }

    /// Test hook: the latest sessions a pause interrupted, one entry per Esc, oldest first.
    #[doc(hidden)]
    pub fn test_interrupts(&self) -> Vec<Uuid> {
        self.interrupts.lock().unwrap().clone()
    }

    /// The controllers set up here: the root's first, then the projects' by name; each project
    /// controller with the time of its latest summary in this machine's feed.
    pub fn controllers(&self) -> Vec<ControllerInfo> {
        self.controllers_view().0
    }

    /// The controllers set up here (as [`Hub::controllers`]) and whether they are paused, at
    /// one moment.
    pub(crate) fn controllers_view(&self) -> (Vec<ControllerInfo>, bool) {
        let (mut list, paused) = self.controllers.view();
        // From the feed, after (never under) the controllers' lock.
        for c in &mut list {
            c.last_summary = (c.settings.project.as_deref()).and_then(|p| self.last_summary(p));
        }
        (list, paused)
    }

    /// A counter that changes whenever [`Hub::controllers`] or [`Hub::paused`] may have.
    pub fn watch_controllers(&self) -> watch::Receiver<u64> {
        self.controllers.watch()
    }

    /// The pause and the claims, as the links send them.
    pub(crate) fn controller_state(&self) -> Sharing {
        self.controllers.sharing()
    }

    /// Another member's pause and claims, from a link of network `network_id`: taken in if
    /// this machine is still in that network (see [`Controllers::merge`]). Blocking: saves
    /// `controllers.toml` if something changed.
    pub(crate) fn on_controller_state(&self, network_id: Uuid, theirs: &Sharing) {
        let me = self.with_network(|s| (s.network_id == network_id).then_some(s.machine_id));
        if let Some(me) = me.flatten() {
            self.controllers.merge(theirs, me);
            // A pause from another member interrupts the controllers here too.
            self.interrupt_if_paused();
        }
    }

    /// The hub's time (unix ms, see `HubConfig.clock`): of the controllers' revs, summary
    /// schedule and caps, and of the feed. (Claude records and the delivery keep the system
    /// time.)
    pub(crate) fn now(&self) -> u64 {
        self.clock.now_ms()
    }

    /// The hub's clock (see [`Hub::now`]).
    pub(crate) fn clock(&self) -> &dyn Clock {
        &*self.clock
    }

    /// Queues `text` from `from` (a window's or a controller's request) for Claude session `id`,
    /// typed with `from`'s tag once its Claude is idle; the message's id, or why not (see
    /// `Claude::queue` and `Record::accepts` for the rules). `this_computer`: a token login
    /// from this computer, which alone may send as Vilicus. Blocking: saves the record.
    pub fn queue_message(
        &self,
        id: Uuid,
        from: MessageFrom,
        text: String,
        this_computer: bool,
    ) -> Result<Uuid, String> {
        if this_computer
            && let MessageFrom::Worker { session, project } = &from
            && !self
                .claude
                .as_ref()
                .is_some_and(|c| c.active_worker(*session, project))
        {
            return Err("The sender must be a running worker in this project".into());
        }
        let sender = Sender::Client { this_computer };
        self.queue(id, from, text, sender, self.paused())
    }

    pub(crate) fn queue_scheduled(
        &self,
        id: Uuid,
        from: MessageFrom,
        text: String,
    ) -> Result<Uuid, String> {
        if !self
            .hosts
            .get(id)
            .is_some_and(|host| host.status() == SessionStatus::Running)
        {
            return Err("The scheduled session is no longer running on this machine".into());
        }
        self.queue(id, from, text, Sender::Scheduled, self.paused())
    }

    pub fn set_task_repeat(
        &self,
        controller: Uuid,
        id: Uuid,
        minutes: u32,
        text: String,
    ) -> Result<(), String> {
        let active = self.controllers.running_projects();
        let project = active
            .get(&controller)
            .ok_or("The project controller must be running and resumed")?;
        self.claude
            .as_ref()
            .ok_or_else(|| not_running(id))?
            .set_task_repeat(id, controller, project, minutes, text, self.now())
    }

    pub(crate) fn analyze_performance(
        &self,
        id: Uuid,
        report: &vilicus_protocol::performance::Report,
    ) -> Result<Uuid, String> {
        if self.claude.as_ref().and_then(|c| c.role(id)) == Some(ClaudeRole::Unknown) {
            return Err("Update Vilicus to send a report to this session role".into());
        }
        self.queue_internal(id, MessageFrom::You { about: None }, report.text())
    }

    /// Queues the background part's own message: the checks of `queue_message` but the sender
    /// rules and the carry-on cap.
    pub(crate) fn queue_internal(
        &self,
        id: Uuid,
        from: MessageFrom,
        text: String,
    ) -> Result<Uuid, String> {
        self.queue(id, from, text, Sender::Internal, self.paused())
    }

    /// Queues the background part's own message also while the controllers are paused (a
    /// restarted controller's first message): the delivery holds it until Resume.
    pub(crate) fn queue_held(
        &self,
        id: Uuid,
        from: MessageFrom,
        text: String,
    ) -> Result<Uuid, String> {
        self.queue(id, from, text, Sender::Internal, false)
    }

    fn queue(
        &self,
        id: Uuid,
        from: MessageFrom,
        text: String,
        sender: Sender,
        paused: bool,
    ) -> Result<Uuid, String> {
        let claude = self.claude.as_ref().ok_or_else(|| not_running(id))?;
        let text = match from {
            MessageFrom::You { .. } => text,
            _ => from.quote_tags(&text),
        };
        let queued = claude.queue(id, from, text, sender, paused, now_ms())?;
        self.notify();
        Ok(queued)
    }

    /// Drops message `message` while it still waits in Claude session `id`'s queue. Blocking:
    /// saves the record.
    pub fn drop_message(&self, id: Uuid, message: Uuid) -> Result<(), String> {
        let claude = (self.claude.as_ref()).ok_or_else(|| not_running(id))?;
        claude.drop_message(id, message)?;
        self.notify();
        Ok(())
    }

    /// Claude session `id`'s run of controller messages starts again from none (the user
    /// answered a "needs you" about it); false if it isn't a Claude session. Blocking: saves
    /// the record.
    pub fn reset_carry_on(&self, id: Uuid) -> bool {
        let Some(changed) = self.claude.as_ref().and_then(|c| c.reset_carry_on(id)) else {
            return false;
        };
        if changed {
            self.notify();
        }
        true
    }

    /// Logs the unsuccessful attempt for session `id` and posts its reason to the feed.
    pub(crate) fn on_failed(&self, id: Uuid, message: Queued, reason: FailReason) {
        let Some(claude) = &self.claude else {
            return;
        };
        let provider = claude.provider(id).unwrap_or_default();
        let why = feed::failure(provider, reason, claude.cfg.confirm_within);
        let tag = message.from.tag();
        let from = match tag.trim() {
            "" => "you",
            tag => tag,
        };
        log::line(format!(
            "session {id}: message {} ({from}): {why}",
            message.id
        ));
        {
            let mut failures = self.failures.lock().unwrap();
            failures.push((id, message.id));
            let over = failures.len().saturating_sub(FAILURES_KEPT);
            failures.drain(..over);
        }
        let (_, task) = claude.labels(id).unwrap_or_default();
        let text = feed::problem_text(
            provider,
            &message.from,
            task.as_deref(),
            &self.machine_name(),
            reason,
            claude.cfg.confirm_within,
        );
        self.post_vilicus(FeedKind::Problem, text, Some(id));
    }

    /// Posts `entry` to this machine's feed (see [`Feed::post`] for the checks); `poster` is
    /// the posting controller's own session here, where the user's reply goes. The entry as
    /// posted. A project's summary ends its missed day here. Blocking: saves the feed.
    pub fn post(&self, entry: NewEntry, poster: Option<Uuid>) -> Result<FeedEntry, String> {
        let posted = self.feed.post(entry, poster, self.now())?;
        // After (never under) the feed's lock.
        if posted.kind == FeedKind::Summary
            && let Some(project) = &posted.project
        {
            self.controllers.summary_posted(&key(project));
        }
        Ok(posted)
    }

    /// Answers the open entry `id` with `text`: queued to be typed as `[from you, about "<entry
    /// text>"] <text>` into the poster while it is a running Claude session here, else into
    /// this machine's controller of the entry's project (the root controller for an entry
    /// without one), and only then marked answered and saved. With neither, it is marked
    /// answered and the reply stays in the feed. If the reply can't be queued, that is the
    /// error, and the entry stays open. Meanwhile the entry is held: a second reply or a
    /// dismissal is refused (see `feed::Claim`). Vilicus's own entries (a session stuck or
    /// waiting on a question) take no reply: they are answered in the session, and close once
    /// it moves on. Blocking: saves the record and the feed.
    pub fn reply_feed(&self, id: Uuid, text: &str) -> Result<(), String> {
        if text.trim().is_empty() || text.len() > MESSAGE_MAX {
            return Err(SIZE_REFUSED.into());
        }
        // Released, the entry open as before, if the queue refuses the reply.
        let claim = self.feed.claim(id)?;
        if claim.entry.author == FeedAuthor::Vilicus {
            return Err(VILICUS_ENTRY.into());
        }
        let project = claim.entry.project.as_deref();
        let claude = self.claude.as_ref();
        match claude.and_then(|c| c.reply_target(claim.poster, project)) {
            Some(target) => {
                let about = MessageFrom::You {
                    about: Some(claim.entry.text.clone()),
                };
                self.queue_internal(target, about, text.to_owned())?;
            }
            None => log::line(format!(
                "feed entry {id} was answered; no controller runs here to take the reply, so it \
                 stays in the feed"
            )),
        }
        // Fails only if the feed stopped meanwhile (the next background part has it open).
        if let Err(e) = claim.answer(text, self.now()) {
            log::line(format!(
                "feed entry {id}: the reply was queued but can't be recorded: {e}"
            ));
        }
        Ok(())
    }

    /// Closes the open entry `id` without a message. Blocking: saves the feed.
    pub fn dismiss_feed(&self, id: Uuid) -> Result<(), String> {
        self.feed.dismiss(id, self.now()).map(|_| ())
    }

    /// This machine's feed, oldest first.
    pub fn feed(&self) -> Vec<FeedEntry> {
        self.feed.entries()
    }

    /// This machine's new and changed feed entries, as they happen.
    pub(crate) fn watch_feed(&self) -> broadcast::Receiver<FeedEntry> {
        self.feed.watch()
    }

    /// What waits for the user: this machine's open `needs_you` entries (oldest first), then
    /// each member's as it last told them (by member id), every note once. Only members of this
    /// network now: the set of a machine that left, or of the network before a Reset, never
    /// shows.
    pub fn needs_you_open(&self) -> Vec<NeedsYouNote> {
        let (_, own) = self.feed.open_notes();
        // One lock after the other: the network's, then the links'.
        let mut members = self
            .with_network(|s| {
                let others = s.members.iter().map(|m| m.id);
                others.filter(|id| *id != s.machine_id).collect::<Vec<_>>()
            })
            .unwrap_or_default();
        members.sort_unstable();
        feed::merge_notes(own, self.links.notes_of(&members))
    }

    /// A counter that changes whenever [`Hub::needs_you_open`] may have.
    pub fn watch_needs_you(&self) -> watch::Receiver<u64> {
        self.feed.watch_needs_you()
    }

    /// This machine's own open set, as the links send it: its rev and the notes.
    pub(crate) fn own_needs_you(&self) -> (u64, Vec<NeedsYouNote>) {
        self.feed.open_notes()
    }

    /// Posts Vilicus's own entry: about session `session` (with its project and task) when
    /// given. A refusal (it never should be) is logged. Blocking: saves the feed.
    pub(crate) fn post_vilicus(&self, kind: FeedKind, text: String, session: Option<Uuid>) {
        let labels = session.and_then(|id| self.claude.as_ref()?.labels(id));
        let (project, task) = labels.unwrap_or_default();
        let entry = NewEntry {
            project,
            author: FeedAuthor::Vilicus,
            kind,
            text,
            task,
            links: Vec::new(),
            session: session.map(|id| feed::session_of(self.machine_id(), id)),
        };
        if let Err(e) = self.feed.post(entry, None, self.now()) {
            log::line(format!("can't post to the feed: {e}"));
        }
    }

    /// Drops the feed's entries and the Claude records' turns older than 30 days (every hour).
    /// Blocking: saves what changed.
    pub(crate) fn prune(&self, now: u64) {
        self.feed.prune(now);
        if let Some(claude) = &self.claude {
            claude.prune(now);
        }
    }

    /// What the feed calls this machine: its name in the network, else its host name.
    fn machine_name(&self) -> String {
        let name = self.with_network(|s| s.own().name.clone());
        name.unwrap_or_else(|| self.hostname().to_owned())
    }

    /// Test hook: the latest unconfirmed or failed delivery attempts, as (session, message).
    #[doc(hidden)]
    pub fn test_failures(&self) -> Vec<(Uuid, Uuid)> {
        self.failures.lock().unwrap().clone()
    }

    /// The Claude sessions' records, with `cfg.claude`.
    pub(crate) fn claude(&self) -> Option<&Claude> {
        self.claude.as_ref()
    }

    /// Every connected session, in no particular order.
    pub(crate) fn sessions(&self) -> Vec<Arc<HostLink>> {
        self.hosts.all()
    }

    /// Test hook: applies the hook event `event` to session `id` as if it came over the pipe,
    /// from no known process (so nothing is watched); returns the frame's id.
    #[doc(hidden)]
    pub fn test_hook_event(&self, id: Uuid, event: serde_json::Value) -> Uuid {
        let frame = HookFrame {
            version: HOOK_VERSION,
            frame: Uuid::new_v4(),
            session: id,
            pid: 0,
            created: 0,
            event,
        };
        self.apply_hook(&frame);
        frame.frame
    }

    pub fn set_desktop(&self, state: DesktopState) {
        self.desktop.send_if_modified(|current| {
            let changed = *current != state;
            *current = state;
            changed
        });
    }

    pub fn desktop(&self) -> DesktopState {
        *self.desktop.borrow()
    }

    /// Closes every connection, authenticated or not. Sessions keep running.
    pub fn disconnect_all(&self) {
        // Fails only when there are no connections.
        let _ = self.disconnect.send(());
    }

    /// Waits for the sessions that ran before this hub started to come back: returns
    /// (connected, expected) once all are back or after `timeout` (see
    /// [`Hosts::wait_for_markers`]). Then the Claude records of the earlier sessions that are
    /// neither back nor on their way (no host holds their marker) end: those sessions are
    /// gone. Blocking.
    pub fn wait_for_hosts(&self, timeout: Duration) -> (usize, usize) {
        let counts = self.hosts.wait_for_markers(timeout);
        let mut back = self.hosts.late();
        back.extend(self.hosts.all().iter().map(|s| s.id()));
        self.workspace.lock().unwrap().settled(&back);
        if let Some(claude) = &self.claude {
            for (id, effects) in claude.end_missing(&back, now_ms()) {
                self.on_claude(id, &effects);
            }
        }
        self.settled.store(true, Ordering::SeqCst);
        counts
    }

    pub(crate) fn watch_restore(&self) -> watch::Receiver<Option<vilicus_protocol::RestoreOffer>> {
        self.workspace.lock().unwrap().offer.subscribe()
    }

    /// Called once after marker reconciliation and before accepting clients. Only
    /// claiming is synchronous. A slow project or host must not hold up the listener.
    pub fn restore_on_startup(
        self: &Arc<Self>,
        settings: &Path,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let enabled = crate::config::auto_restore(settings).unwrap_or_else(|e| {
            log::line(format!("Automatic session restore disabled: {e}"));
            false
        });
        let work = self.workspace.lock().unwrap().startup(enabled);
        if work.is_empty() {
            return None;
        }
        let hub = self.clone();
        Some(tokio::task::spawn_blocking(move || {
            if let Err(e) = hub.restore_sessions(work, true) {
                log::line(format!("Automatic session restore incomplete: {e}"));
            }
        }))
    }

    pub(crate) fn decide_restore(&self, offer: Uuid, restore: bool) -> Result<(), String> {
        let work = self
            .workspace
            .lock()
            .unwrap()
            .claim(offer, restore)
            .map_err(|e| e.to_string())?;
        self.restore_sessions(work, false)
    }

    fn restore_sessions(
        &self,
        work: Vec<(Uuid, crate::workspace::Entry)>,
        automatic: bool,
    ) -> Result<(), String> {
        let mut errors = Vec::new();
        let mut retry = Vec::new();
        let mut conversations = self.workspace.lock().unwrap().other_conversations(&work);
        for (old, mut entry) in work {
            // A marker may have appeared since the initial scan or been unreadable.
            // The old host owns the session in either case.
            if self.hosts.get(old).is_some()
                || self
                    .cfg
                    .hosts
                    .markers
                    .as_ref()
                    .is_some_and(|dir| dir.join(old.to_string()).try_exists().unwrap_or(true))
            {
                continue;
            }
            if automatic
                && self
                    .claude
                    .as_ref()
                    .is_some_and(|c| c.excluded_from_restore(old))
            {
                self.forget_workspace(&[old]);
                continue;
            }
            if let Some(agent) = &mut entry.agent
                && let Some(id) = self.claude.as_ref().and_then(|c| c.conversation(old))
            {
                agent.resume = Some(id);
            }
            let name = session_name(entry.task.as_deref())
                .unwrap_or(&entry.cwd)
                .to_owned();
            if automatic && let Err(reason) = entry.prepare_automatic(&self.cfg.shell) {
                retry.push(old);
                errors.push(format!("{name}: {reason}"));
                continue;
            }
            let conversation = entry.conversation();
            if automatic && conversation.is_some_and(|c| conversations.contains(&c)) {
                self.forget_workspace(&[old]);
                continue;
            }
            let credential = Uuid::new_v4();
            let id = crate::claude::mcp_session_id(credential);
            let req = entry.request();
            if let Err(e) = self.spawn_session(credential, req, Some((old, &entry))) {
                retry.extend([old, id]);
                errors.push(format!("{name}: {e:#}"));
            } else {
                conversations.extend(conversation);
            }
        }
        if !retry.is_empty() {
            let error = errors.join("\n");
            self.workspace.lock().unwrap().retry(&retry, error.clone());
            return Err(error);
        }
        Ok(())
    }

    /// Whether the sessions of an earlier background part had their chance to come back (see
    /// `wait_for_hosts`); at once without markers, when none can come back.
    pub(crate) fn hosts_settled(&self) -> bool {
        self.cfg.hosts.markers.is_none() || self.settled.load(Ordering::SeqCst)
    }

    /// Stops serving the session hosts and the hook pipe, then closes every connection. The
    /// sessions keep running in their hosts, which connect to the next background part, and
    /// their hooks spool for it; viewers' streams end. Blocking (briefly).
    pub fn shutdown(&self) {
        // The next background part owns the controllers, feed and allowances files from now on.
        // The controllers first: the supervisor starts nothing once they stopped, and a check
        // of it after the records' stop below would see no controller running.
        self.controllers.stop();
        if let Some(claude) = &self.claude {
            claude.stop();
        }
        self.feed.stop();
        self.allowances.stop();
        *self.workspace.lock().unwrap() = crate::workspace::Workspace::load(None);
        self.hosts.shutdown();
        self.disconnect_all();
        crate::telemetry::shutdown();
    }

    /// How long since a client last typed into a session (since the hub started, if none has).
    pub fn idle_for(&self) -> Duration {
        self.last_input.lock().unwrap().elapsed()
    }

    /// The membership as windows see it; `None` without a network. The key is filled only
    /// with `with_key` (local windows). Online are this machine and the members it has a live
    /// link to.
    pub fn network_info(&self, with_key: bool) -> Option<vilicus_protocol::NetworkInfo> {
        // Before the network lock: nothing else is taken while that is held.
        let linked = self.links.online();
        let guard = self.network.lock().unwrap();
        let state = guard.as_ref()?;
        let mut online = vec![state.machine_id];
        online.extend(linked.into_iter().filter(|id| *id != state.machine_id));
        Some(state.info(with_key, &online))
    }

    /// A counter that changes whenever the membership does, or who is online.
    pub fn watch_network(&self) -> watch::Receiver<u64> {
        self.network_changed.subscribe()
    }

    /// This machine's id in the network; `None` without a network.
    pub(crate) fn machine_id(&self) -> Option<Uuid> {
        Some(self.network.lock().unwrap().as_ref()?.machine_id)
    }

    /// The network key, for secure connections; `None` without a network.
    pub(crate) fn network_key(&self) -> Option<NetworkKey> {
        Some(self.network.lock().unwrap().as_ref()?.key.clone())
    }

    /// The port this machine listens on (what discovery answers advertise); `None` without a
    /// network.
    pub(crate) fn listen_port(&self) -> Option<u16> {
        self.cfg.network.as_ref().map(|n| n.port)
    }

    /// How this machine looks for others; `None` without a network or with discovery off.
    pub(crate) fn discovery_config(&self) -> Option<crate::network::DiscoveryConfig> {
        self.cfg.network.as_ref()?.discovery.clone()
    }

    /// Remembers a probe this hub is about to send (for [`Hub::sent_probe`]).
    pub(crate) fn note_probe_sent(&self, nonce: [u8; 16]) {
        let mut sent = self.probes_sent.lock().unwrap();
        sent.retain(|(at, _)| at.elapsed() < PROBE_MEMORY);
        sent.push((Instant::now(), nonce));
    }

    /// Whether this hub sent a probe with `nonce` within the last few seconds.
    pub(crate) fn sent_probe(&self, nonce: &[u8; 16]) -> bool {
        let mut sent = self.probes_sent.lock().unwrap();
        sent.retain(|(at, _)| at.elapsed() < PROBE_MEMORY);
        sent.iter().any(|(_, n)| n == nonce)
    }

    /// True while no other machine is a member, and without a network. Such a machine takes
    /// token logins from anywhere, as before the network, unless it had members once (see
    /// `was_member`).
    pub(crate) fn is_alone(&self) -> bool {
        self.network
            .lock()
            .unwrap()
            .as_ref()
            .is_none_or(NetworkState::is_alone)
    }

    /// Whether this machine has had another member at some time (`NetworkState::was_member`);
    /// false without a network, but true when its membership file couldn't be used
    /// (`network_broken`): that machine may well have had members, and failing open would let
    /// a lost laptop's copy of the token back in.
    pub(crate) fn was_member(&self) -> bool {
        self.network_broken.is_some()
            || self
                .network
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|s| s.was_member)
    }

    /// Why the membership file couldn't be used, as a sentence for the user (the tray and this
    /// computer's windows show it); `None` when it was, or without a network.
    pub fn network_broken(&self) -> Option<&str> {
        self.network_broken.as_deref()
    }

    /// Test hook: forces this machine's own addresses to `addrs` from now on (as
    /// `NetworkConfig.addresses` does, so the address poll keeps them) and records them at
    /// once, as a change the poll found would.
    #[doc(hidden)]
    pub fn test_set_own_addresses(&self, addrs: Vec<String>) {
        *self.address_override.lock().unwrap() = Some(addrs.clone());
        self.network_mut(|s| s.set_own_addresses(addrs));
    }

    /// This machine's own addresses now: the forced ones (`NetworkConfig.addresses`, tests),
    /// else the system's (see `network::local_addresses`); `None` without a network. Blocking:
    /// asks the system.
    pub(crate) fn own_addresses(&self) -> Option<Vec<String>> {
        let port = self.cfg.network.as_ref()?.port;
        let forced = self.address_override.lock().unwrap().clone();
        Some(forced.unwrap_or_else(|| local_addresses(port)))
    }

    /// How this machine takes part in the network; `None` without one.
    pub(crate) fn network_config(&self) -> Option<&NetworkConfig> {
        self.cfg.network.as_ref()
    }

    /// `f` of the membership, under its lock (keep it short: nothing else may be taken);
    /// `None` without a network.
    pub(crate) fn with_network<T>(&self, f: impl FnOnce(&NetworkState) -> T) -> Option<T> {
        self.network.lock().unwrap().as_ref().map(f)
    }

    /// Tells everyone watching the network (`watch_network`) that something changed that the
    /// membership file doesn't hold: which members are online.
    pub(crate) fn network_touched(&self) {
        self.network_changed.send_modify(|n| *n += 1);
    }

    /// Every open request to join this network that this member knows of: those it holds the
    /// connection of, then those other members told it about (for the tray).
    pub fn join_requests(&self) -> Vec<JoinRequestInfo> {
        self.joins.requests()
    }

    /// Renames member `id` to `name` (checked like a task name, control characters dropped):
    /// this machine here, another member by `rename` over the link to it (that member takes
    /// it, and its record tells the others). Why not, if it can't: a bad name, a machine that
    /// isn't a member, or one this machine has no link to now. Blocking (a rename of this
    /// machine saves the membership file).
    pub fn rename_machine(&self, id: Uuid, name: &str) -> Result<(), String> {
        let name = check_machine_name(name)?;
        let Some((me, listed)) =
            self.with_network(|s| (s.machine_id, s.members.iter().any(|m| m.id == id)))
        else {
            return Err("this machine has no network".to_owned());
        };
        if id == me {
            if self.network_mut(|s| s.set_own_name(name.clone())) {
                log::line(format!("this machine is called {name} now"));
            }
            return Ok(());
        }
        if !listed {
            return Err("that machine is not in this network".to_owned());
        }
        let member = crate::links::name_of(self, id);
        if !self.links.send_to(id, PeerMsg::Rename { id, name }) {
            return Err(format!("{member} is offline"));
        }
        Ok(())
    }

    /// Leaves the network and starts a network of one (`NetworkState::reset`: a new network id
    /// and key; this machine keeps its id, and its sessions run on).
    ///
    /// The new network is saved first: if that fails, nothing changes and the error comes
    /// back (a Reset that isn't saved would come undone at the next start, and the old key
    /// would open this machine again). From then on, until the switch below, changes to the
    /// membership are made in memory only, so that nothing saves the old network over the new
    /// one. Then `leaving` goes out on every link, and each link ends once it went out
    /// (waited for up to `LEAVE_WAIT`; no new link is taken meanwhile). Then the new network
    /// takes the old one's place, every link still up is closed, and every join request held
    /// here ends, as does this machine's own ask, and the other machines' controller claims
    /// are dropped. Windows hear of it through the network watch; those that came with the old
    /// key are closed (`server.rs`), and the old key opens nothing here any more. Blocking.
    pub fn reset_network(&self) -> Result<(), String> {
        // One at a time (the tray and a window may ask at once).
        let _one = self.resetting.lock().unwrap();
        let (me, rev, next) = {
            let guard = self.network.lock().unwrap();
            let (Some(state), Some(cfg)) = (guard.as_ref(), &self.cfg.network) else {
                return Err("this machine has no network".to_owned());
            };
            let mut next = state.clone();
            next.reset();
            if let Err(e) = crate::network::save(&cfg.file, &next) {
                log::line(format!(
                    "can't save the network file {}: {e}; the network was not reset",
                    cfg.file.display()
                ));
                return Err(format!("can't save the new network ({e}); nothing changed"));
            }
            self.saves_held.store(true, Ordering::Relaxed);
            (state.machine_id, state.own().rev, next)
        };
        self.links.leave(&PeerMsg::Leaving { id: me, rev });
        if !self.links.wait_gone(LEAVE_WAIT) {
            log::line("leaving the network: a link didn't take the news in time; closing it");
        }
        {
            let mut guard = self.network.lock().unwrap();
            *guard = Some(next);
            self.saves_held.store(false, Ordering::Relaxed);
        }
        self.network_changed.send_modify(|n| *n += 1);
        self.links.reset();
        self.joins.reset();
        // The other machines' claims are of the network before; the pause stays as it is.
        self.controllers.forget_others(me);
        log::line("left the network: this machine is a network of its own now");
        Ok(())
    }

    /// Returns once the network key is no longer `key` (a Reset, or a lone machine that joined
    /// a network), or there is no network.
    pub(crate) async fn until_rekeyed(&self, key: &NetworkKey) {
        let mut changes = self.watch_network();
        loop {
            changes.borrow_and_update();
            if self.network_key().as_ref() != Some(key) {
                return;
            }
            if changes.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    /// The rolling window in which at most 10 join connections are taken.
    pub(crate) fn join_attempt_window(&self) -> Duration {
        self.cfg
            .network
            .as_ref()
            .map_or(Duration::from_secs(120), |n| n.join_attempt_window)
    }

    /// The members this machine has a live link to now (see `links`), by id.
    pub fn online_members(&self) -> Vec<Uuid> {
        self.links.online()
    }

    /// The members `member` has live links to, as far as this machine knows: its own links for
    /// this machine, else the last `Linked` list that member sent (directly, or passed on once
    /// by a member linked to it).
    pub fn links_of(&self, member: Uuid) -> Vec<Uuid> {
        if self.machine_id() == Some(member) {
            self.links.online()
        } else {
            self.links.linked_to(member)
        }
    }

    /// Test hook: every link running now, as (member, the machine that started it), sorted;
    /// while one of two links to a member is being closed, both are listed.
    #[doc(hidden)]
    pub fn test_links(&self) -> Vec<(Uuid, Uuid)> {
        self.links.sessions()
    }

    /// Test hook: the send credit left, in bytes, of every relayed stream on this machine's
    /// links.
    #[doc(hidden)]
    pub fn test_stream_credits(&self) -> Vec<u64> {
        self.links.stream_credits()
    }

    /// Test hook: how many rounds of tries this machine's attempt loop for `member` started.
    #[doc(hidden)]
    pub fn test_link_attempts(&self, member: Uuid) -> u64 {
        self.links.attempts(member)
    }

    /// Test hook: a copy of the membership (`None` without a network).
    #[doc(hidden)]
    pub fn test_network_state(&self) -> Option<NetworkState> {
        self.network.lock().unwrap().clone()
    }

    /// Changes the membership: `f` returns true if it changed something, and then the file
    /// is saved (here, synchronously: it is tiny and changes rarely; async callers go
    /// through `blocking`) and the watch fires. A save failure is logged, never the key.
    /// While a Reset switches networks (see `reset_network`) the change is made in memory
    /// only. Does nothing without a network. Returns what `f` returned (false without a
    /// network).
    pub(crate) fn network_mut(&self, f: impl FnOnce(&mut NetworkState) -> bool) -> bool {
        let mut guard = self.network.lock().unwrap();
        let Some(state) = guard.as_mut() else {
            return false;
        };
        if !f(state) {
            return false;
        }
        if let Some(cfg) = &self.cfg.network
            && !self.saves_held.load(Ordering::Relaxed)
            && let Err(e) = crate::network::save(&cfg.file, state)
        {
            log::line(format!(
                "can't save the network file {}: {e}",
                cfg.file.display()
            ));
        }
        drop(guard);
        self.network_changed.send_modify(|n| *n += 1);
        true
    }

    /// Takes on the network this machine was let into (`NetworkState::adopt`), saved first: if
    /// that fails, nothing changes and the error comes back (a network that isn't saved would be
    /// gone at the next start, and `was_member` with it). Blocking.
    pub(crate) fn adopt_network(
        &self,
        network_id: Uuid,
        key: NetworkKey,
        members: &[MemberInfo],
    ) -> Result<(), String> {
        {
            let mut guard = self.network.lock().unwrap();
            let state = guard.as_mut().ok_or("this machine has no network")?;
            let mut next = state.clone();
            next.adopt(network_id, key, members);
            self.save_network(&next)?;
            *state = next;
        }
        self.network_changed.send_modify(|n| *n += 1);
        Ok(())
    }

    /// Writes the membership file with `was_member` set, before the key is given to a machine
    /// that is let in: whatever happens next, a restart never takes this machine for one that
    /// never had another member. Why not, if it can't: then the key must not go out. In memory
    /// nothing changes: the next change made there writes the file as it is (see also
    /// `save_network_as_is`). Blocking.
    pub(crate) fn save_as_member(&self) -> Result<(), String> {
        let guard = self.network.lock().unwrap();
        let mut next = guard.clone().ok_or("this machine has no network")?;
        next.was_member = true;
        self.save_network(&next)
    }

    /// Writes the membership file as the membership is now (a machine let in didn't take the
    /// network after `save_as_member`). A failure is only logged: the file then says this machine
    /// had a member, which refuses more, never less. Blocking.
    pub(crate) fn save_network_as_is(&self) {
        let guard = self.network.lock().unwrap();
        if let Some(state) = guard.as_ref() {
            let _ = self.save_network(state);
        }
    }

    /// Saves `state`, under the network lock; refused while a Reset switches networks (the file
    /// holds the new one already).
    fn save_network(&self, state: &NetworkState) -> Result<(), String> {
        let Some(cfg) = &self.cfg.network else {
            return Err("this machine has no network".to_owned());
        };
        if self.saves_held.load(Ordering::Relaxed) {
            return Err("this machine is leaving its network".to_owned());
        }
        crate::network::save(&cfg.file, state).map_err(|e| {
            log::line(format!(
                "can't save the network file {}: {e}",
                cfg.file.display()
            ));
            format!("can't save the network ({e})")
        })
    }

    pub(crate) fn update_config(&self) -> Option<&UpdateConfig> {
        self.cfg.update.as_ref()
    }

    pub(crate) fn hostname(&self) -> &str {
        &self.cfg.hostname
    }

    pub(crate) fn token_matches(&self, token: &str) -> bool {
        // An empty configured token never matches, whatever the client sends.
        !self.cfg.token.is_empty() && constant_time_eq(token.as_bytes(), self.cfg.token.as_bytes())
    }

    /// The session list, updated after every spawn, exit, close, title or size change.
    pub(crate) fn watch_list(&self) -> watch::Receiver<Vec<SessionInfo>> {
        self.list.subscribe()
    }

    /// Waits for a list refresh that started after this call, even if the list is unchanged.
    pub(crate) async fn refresh_list(&self) {
        let (ready, refreshed) = oneshot::channel();
        if self.changed.send(Some(ready)).is_ok() {
            let _ = refreshed.await;
        }
    }

    /// The desktop state, updated whenever it changes.
    pub(crate) fn watch_desktop(&self) -> watch::Receiver<DesktopState> {
        self.desktop.subscribe()
    }

    /// Fires when `disconnect_all` is called.
    pub(crate) fn on_disconnect(&self) -> broadcast::Receiver<()> {
        self.disconnect.subscribe()
    }

    /// This machine's projects, sorted by name.
    pub fn projects(&self) -> Vec<ProjectInfo> {
        self.project_list.borrow().clone()
    }

    /// The projects, updated after every change.
    pub(crate) fn watch_projects(&self) -> watch::Receiver<Vec<ProjectInfo>> {
        self.project_list.subscribe()
    }

    /// Creates or updates a project (see [`Projects::set`]) and returns it as stored. With
    /// `previous_name`, this helper's sessions labelled with that project take the stored
    /// name, as do the Claude records of closed ones and its controller's settings
    /// ([`Controllers::rename`]). A project whose controller is on here isn't renamed (its
    /// claim and session would keep the old name): its controller is turned off first.
    /// Blocking: reads and writes `projects.toml` and `controllers.toml`.
    pub fn set_project(
        &self,
        mut p: ProjectInfo,
        previous_name: Option<String>,
    ) -> Result<ProjectInfo, String> {
        let description = std::mem::take(&mut p.description);
        self.set_project_description(p, previous_name, Some(description), MissingFolder::Refuse)
            .map_err(SetError::into_message)
    }

    /// [`Hub::set_project`] for a window: `description` `None` keeps the stored one, and
    /// `missing` decides about a folder that doesn't exist (see [`Projects::store`]).
    pub(crate) fn set_project_description(
        &self,
        mut p: ProjectInfo,
        previous_name: Option<String>,
        description: Option<String>,
        missing: MissingFolder,
    ) -> Result<ProjectInfo, SetError> {
        p.name = check_name("Project", &p.name).map_err(SetError::Refused)?;
        // With the name unchanged, `controllers.toml` isn't touched, whatever its state.
        let renamed = (previous_name.as_deref())
            .filter(|previous| previous.trim() != p.name)
            .map(key);
        let me = self.machine_id().unwrap_or_default();
        let _supervising = renamed.is_some().then(|| self.supervising());
        let new_key = key(&p.name);
        if let Some(previous) = &renamed {
            // Before the folder is created; `rename` checks again.
            (self.controllers)
                .check_rename(previous, &p.name, me)
                .map_err(SetError::Refused)?;
            if *previous != new_key && self.controller_is_older(previous) {
                return Err(SetError::Refused(OLDER_CONTROLLER.into()));
            }
        }
        // Waits for the starts on their way only when it changes.
        let reused = || self.renamed.read().unwrap().contains_key(&new_key);
        let mut names = (renamed.is_some() || reused()).then(|| self.renamed.write().unwrap());
        let mut projects = self.projects.lock().unwrap();
        p.description = description.unwrap_or_else(|| {
            previous_name
                .as_deref()
                .and_then(|name| projects.get(name))
                .map(|existing| existing.description)
                .unwrap_or_default()
        });
        // The controller's settings and its role file first: they are put back if
        // `projects.toml` can't be saved.
        let mut moved = None;
        let stored = projects
            .store_with(p, previous_name.as_deref(), missing, |stored| {
                if let Some(previous) = &renamed {
                    moved = (self.controllers).rename(previous, &stored.name, me, self.now())?;
                    if let Some(before) = &moved {
                        self.rename_prompts(previous, &new_key, (before, &stored.name))?;
                    }
                }
                Ok(())
            })
            .map_err(|e| {
                let (Some(before), Some(previous)) = (&moved, &renamed) else {
                    return e;
                };
                let undone =
                    (self.controllers.rename(&new_key, before, me, self.now())).and_then(|name| {
                        let name = name.unwrap_or_default();
                        self.rename_prompts(previous, previous, (&name, before))
                    });
                let Err(why) = undone else { return e };
                let e = format!(
                    "{}. Its controller's settings are under the new name now: {why}",
                    e.into_message()
                );
                log::line(format!("a project was renamed only in part: {e}"));
                SetError::Refused(e)
            })?;
        if let Some(previous) = previous_name.as_deref().map(key) {
            // The hosts keep the new labels for the next background part.
            for session in self.hosts.all() {
                let (project, task) = session.labels();
                if project.is_some_and(|name| key(&name) == previous) {
                    session.set_labels(Some(stored.name.clone()), task);
                }
            }
            if let Err(e) = self
                .workspace
                .lock()
                .unwrap()
                .rename(&previous, &stored.name)
            {
                log::line(format!("Cannot save renamed project for restore: {e}"));
            }
            if let Some(claude) = &self.claude {
                claude.rename_project(&previous, &stored.name);
            }
        }
        if let Some(names) = &mut names {
            // A project of this name is meant from now on.
            names.remove(&new_key);
        }
        if let (Some(previous), Some(names)) = (&renamed, &mut names) {
            for name in names.values_mut().filter(|name| key(name) == *previous) {
                name.clone_from(&stored.name);
            }
            if *previous != new_key {
                names.insert(previous.clone(), stored.name.clone());
            }
            self.allowances.rename(previous, &new_key);
            self.feed.rename_project(previous, &stored.name, self.now());
            if let Some(before) = &moved {
                self.tell_renamed(&new_key, before, &stored.name);
            }
        }
        self.changed(&projects);
        Ok(stored)
    }

    /// Whether the controller of project `k` (a key) that is on here runs in a session whose
    /// tools only know the project's name from its start (an older Vilicus started it).
    fn controller_is_older(&self, k: &str) -> bool {
        let Some(claude) = &self.claude else {
            return false;
        };
        let project = |p: Option<&str>| p.is_some_and(|p| key(p) == k);
        let on = (self.controllers.list().iter())
            .any(|c| c.settings.on && project(c.settings.project.as_deref()));
        let late = self.hosts.late();
        on && (claude.controllers().iter()).any(|r| {
            r.role == ClaudeRole::Controller
                && project(r.project.as_deref())
                && !r.follows_rename
                && (self.hosts.get(r.id).is_some() || late.contains(&r.id))
        })
    }

    /// The role files of the controller of the project labelled `labelled` (a key), whose
    /// setting is under the key `k` now, name the project `names.1` instead of `names.0`.
    fn rename_prompts(&self, labelled: &str, k: &str, names: (&str, &str)) -> Result<(), String> {
        let Some(claude) = &self.claude else {
            return Ok(());
        };
        let controllers = self.controllers.list();
        let setting = (controllers.iter())
            .find(|c| (c.settings.project.as_deref()).is_some_and(|p| key(p) == k));
        let instructions = setting.map_or("", |c| c.settings.instructions.as_str());
        crate::controllers::rename_prompts(claude, labelled, names, instructions)
    }

    /// Tells the controller of project `k` (a key) running here that the project's name changed.
    fn tell_renamed(&self, k: &str, from: &str, to: &str) {
        let running = (self.controllers.list().into_iter())
            .find(|c| c.settings.on && (c.settings.project.as_deref()).is_some_and(|p| key(p) == k))
            .and_then(|c| c.session);
        if let Some(id) = running
            && let Err(e) = self.queue_held(
                id,
                MessageFrom::Vilicus,
                crate::controllers::renamed_note(from, to),
            )
        {
            log::line(format!(
                "session {id}: can't tell the controller of {to} its project's new name: {e}"
            ));
        }
    }

    /// Removes a project. Its sessions keep running and keep their labels. Blocking: reads
    /// and writes `projects.toml`.
    pub(crate) fn remove_project(&self, name: &str) -> Result<(), String> {
        let mut projects = self.projects.lock().unwrap();
        projects.remove(name)?;
        self.changed(&projects);
        Ok(())
    }

    /// Names session `id` (its `task` label): one in a project, or the root controller's. The
    /// names Vilicus gives its controllers are refused; a controller keeps its role whatever
    /// it is called. `.` (`UNNAMED_SESSION`) clears the name.
    pub fn set_task(&self, id: Uuid, task: &str) -> Result<(), String> {
        let task = check_task_name(task)?;
        let projects = self.projects.lock().unwrap();
        let session = self
            .hosts
            .get(id)
            .ok_or_else(|| format!("unknown session {id}"))?;
        let (project, _) = session.labels();
        let root = || {
            (self.claude.as_ref()).is_some_and(|claude| claude.role(id) == Some(ClaudeRole::Root))
        };
        if project.is_none() && !root() {
            return Err("Only sessions in a project can be renamed".into());
        }
        if let Some(claude) = &self.claude {
            claude.set_task(id, &task);
        }
        session.set_labels(project, Some(task));
        if let Err(e) = self
            .workspace
            .lock()
            .unwrap()
            .observe(&session.info(), None)
        {
            log::line(format!("Cannot save the session name for restore: {e}"));
        }
        self.changed(&projects);
        Ok(())
    }

    /// Reserve capacity before dispatching a client request. The project is
    /// checked again at spawn time, including any edits while waiting.
    pub(crate) async fn start_slot(
        &self,
        project: Option<&str>,
    ) -> Result<Option<SemaphorePermit<'_>>, Refused> {
        let Some(name) = project else { return Ok(None) };
        let name = key(name);
        if !self
            .project_list
            .borrow()
            .iter()
            .any(|p| p.direnv && key(&p.name) == name)
        {
            return Ok(None);
        }
        if let Ok(slot) = self.env_starts.try_acquire() {
            return Ok(Some(slot));
        }
        let busy =
            || Refused("Other sessions are still starting with direnv. Try again shortly.".into());
        let _waiting = self.env_waiters.try_acquire().map_err(|_| busy())?;
        let permit = tokio::time::timeout(Duration::from_secs(10), self.env_starts.acquire())
            .await
            .map_err(|_| busy())?
            .map_err(|_| busy())?;
        Ok(Some(permit))
    }

    /// Starts a session in a new session host. A start the host reports as failed is an error
    /// with the host's reason; a refusal is a [`Refused`] or a [`DirenvFailed`]. A Claude
    /// session runs `claude` with Vilicus's hooks, and its record (`Starting`, the
    /// first prompt queued) exists before its host starts. Only the root controller has a task
    /// without a project. Blocking: may run direnv (up to its timeout), then waits for the host
    /// to start the session (see [`Hosts::spawn`]).
    pub fn spawn(&self, req: SpawnRequest) -> anyhow::Result<SessionInfo> {
        self.spawn_with_credential(Uuid::new_v4(), req)
    }

    /// The supervisor prepares the controller's start files using the same session id.
    pub(crate) fn spawn_with_credential(
        &self,
        credential: Uuid,
        req: SpawnRequest,
    ) -> anyhow::Result<SessionInfo> {
        self.spawn_session(credential, req, None)
    }

    fn spawn_session(
        &self,
        credential: Uuid,
        req: SpawnRequest,
        restore: Option<(Uuid, &crate::workspace::Entry)>,
    ) -> anyhow::Result<SessionInfo> {
        let id = crate::claude::mcp_session_id(credential);
        crate::telemetry::Operation::Spawn(id, req.claude.as_ref().map(|_| req.provider))
            .run(|| self.launch_session(id, credential, req, restore))
    }

    fn launch_session(
        &self,
        id: Uuid,
        credential: Uuid,
        req: SpawnRequest,
        restore: Option<(Uuid, &crate::workspace::Entry)>,
    ) -> anyhow::Result<SessionInfo> {
        let SpawnRequest {
            command,
            cwd,
            cols,
            rows,
            project,
            task,
            claude,
            provider,
            role,
            mut extras,
            client,
            without_direnv,
        } = req;
        let refused = |why: String| anyhow::Error::new(Refused(why));
        // Settled before direnv runs, which may take long.
        let claude = match claude {
            Some(mut spawn) => {
                let Some(sessions) = &self.claude else {
                    let host = self.hostname();
                    return Err(refused(format!(
                        "{host} doesn't start {provider:?} sessions"
                    )));
                };
                if let (Some(this_computer), Some(from)) = (client, &spawn.from) {
                    if let MessageFrom::Worker {
                        session,
                        project: source,
                    } = from
                    {
                        if self.paused() {
                            return Err(refused("Controllers are paused".into()));
                        }
                        if !this_computer
                            || !sessions.active_worker(*session, source)
                            || spawn.skip_permissions
                            || !spawn.args.is_empty()
                        {
                            return Err(refused("Child sessions require a local project worker and normal permissions".into()));
                        }
                    }
                    crate::claude::first_prompt_from(role, project.as_deref(), from, this_computer)
                        .map_err(refused)?;
                }
                if let Some(from) = &spawn.from
                    && !matches!(from, MessageFrom::You { .. })
                {
                    spawn.prompt = spawn.prompt.map(|text| from.quote_tags(&text));
                }
                Some((sessions, spawn))
            }
            None => None,
        };
        let mut start = match project {
            // Only Vilicus's own controllers may take the controllers' task names; a restored
            // session's may read as one only since names are cleaned.
            Some(name) => self.project_start(
                &name,
                task,
                matches!(role, ClaudeRole::Controller | ClaudeRole::Root) || restore.is_some(),
                without_direnv,
            )?,
            // The root controller (`Root controller`, in its own folder) is in no project.
            None if task.is_some() && role != ClaudeRole::Root => {
                return Err(refused("A session name needs a project".into()));
            }
            None => Start {
                cwd,
                // When the inherited state can't be undone, plain sessions start anyway; the
                // first spawn logged why.
                env: self.inherited().clone().unwrap_or_default(),
                project: None,
                task: task
                    .map(|t| check_name("Session", &t))
                    .transpose()
                    .map_err(refused)?,
            },
        };
        // Renamed since its name was looked up; from here on a rename waits for this session.
        let renamed = self.renamed.read().unwrap();
        if let Some(project) = &mut start.project
            && let Some(name) = renamed.get(&key(project))
        {
            project.clone_from(name);
        }
        let shell = restore.map(|(_, e)| e.shell.clone()).unwrap_or_else(|| {
            if cfg!(unix) && claude.is_some() {
                "/bin/sh".into()
            } else {
                self.cfg.shell.clone()
            }
        });
        if let Some((_, entry)) = restore {
            check_folder(&entry.cwd).map_err(refused)?;
            start.cwd = Some(entry.cwd.clone());
        }
        let resume = restore.and_then(|(_, e)| e.agent.as_ref()?.resume);
        let recipe = crate::workspace::Entry {
            shell: shell.clone(),
            cwd: start
                .cwd
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(crate::session::home_dir),
            project: start.project.clone(),
            task: start.task.clone(),
            cols,
            rows,
            agent: claude.as_ref().map(|(_, s)| crate::workspace::Agent {
                provider,
                skip_permissions: s.skip_permissions,
                args: s.args.clone(),
                resume,
                ended: false,
            }),
        };
        let mut env = start.env;
        env.extend(session_env(id, self.claude.as_ref().map(|c| &c.cfg)));
        let command = match &claude {
            Some((sessions, spawn)) => {
                env.push(("VILICUS_MCP_KEY".into(), Some(credential.to_string())));
                if provider == AgentProvider::Codex {
                    env.push(("VILICUS_PROVIDER".into(), Some("codex".into())));
                }
                // A missing Claude would otherwise leave a shell and look like a
                // successful restore. Check in the project's effective environment.
                let codex_exe = if sessions.cfg.command_override.is_none()
                    && (provider == AgentProvider::Codex || resume.is_some())
                {
                    let mut effective = base_env();
                    apply(&mut effective, &env);
                    let cwd = start.cwd.clone().unwrap_or_else(crate::session::home_dir);
                    let program = match provider {
                        AgentProvider::Codex => &sessions.cfg.codex_exe,
                        AgentProvider::Claude => &sessions.cfg.claude_exe,
                    };
                    let exe = resolve_agent_cli(program, Path::new(&cwd), &effective)
                        .ok_or_else(|| refused(format!(
                            "Cannot start {provider:?} on {}. Install the {provider:?} CLI for this user or add it to the project's PATH.",
                            self.hostname()
                        )))?;
                    (provider == AgentProvider::Codex).then_some(exe)
                } else {
                    None
                };
                if role == ClaudeRole::Worker && start.project.is_some() {
                    extras.extend(crate::controllers::worker_mcp_args(
                        &sessions.cfg,
                        provider,
                        id,
                    )?);
                }
                // Only the sessions that have the MCP tools: controllers and project workers.
                if role != ClaudeRole::Worker || start.project.is_some() {
                    match crate::skill::prepare(&sessions.cfg.dir, role) {
                        // First: options that take several values may follow.
                        Ok(Some(skill)) if provider == AgentProvider::Claude => {
                            let plugin = skill.plugin.to_string_lossy().into_owned();
                            extras.splice(0..0, ["--plugin-dir".to_owned(), plugin]);
                        }
                        Ok(Some(skill)) => env.push((
                            crate::skill::SKILL_VAR.into(),
                            Some(skill.file.to_string_lossy().into_owned()),
                        )),
                        Ok(None) => {}
                        // The agent works without it.
                        Err(e) => log::line(format!(
                            "can't write the Vilicus skill, the session starts without it: {e}"
                        )),
                    }
                }
                if let Some(conversation) = resume {
                    extras.push(
                        match provider {
                            AgentProvider::Claude => "--resume",
                            AgentProvider::Codex => "resume",
                        }
                        .into(),
                    );
                    extras.push(conversation.to_string());
                }
                if sessions.native_welcome(provider, role, spawn) {
                    extras.extend([
                        "--".to_owned(),
                        format!(
                            "{}{}",
                            MessageFrom::Vilicus.tag(),
                            crate::controllers::WELCOME
                        ),
                    ]);
                }
                let command = sessions
                    .command_for(codex_exe.as_deref(), spawn, &extras)
                    .map_err(refused)?;
                // Before its host starts: its first hook finds it.
                sessions.create_for(
                    provider,
                    id,
                    role,
                    start.project.clone(),
                    start.task.clone(),
                    spawn,
                );
                command
            }
            None => command,
        };
        if role == ClaudeRole::Worker
            && !claude
                .as_ref()
                .is_some_and(|(sessions, _)| sessions.excluded_from_restore(id))
            && let Err(e) =
                self.workspace
                    .lock()
                    .unwrap()
                    .record(restore.map(|(id, _)| id), id, recipe)
        {
            if restore.is_some() {
                if let Some((sessions, ..)) = &claude {
                    sessions.forget(id);
                }
                anyhow::bail!("Cannot save the workspace: {e}");
            }
            log::line(format!("Cannot save session for restore: {e}"));
        }
        // Listed (and published) by the hosts once it runs.
        let timing =
            crate::action_log::Action::start(crate::action_log::ActionSource::Helper, "spawn.host");
        let spawned = self.hosts.spawn(
            id,
            StartSpec {
                shell,
                command,
                cwd: start.cwd,
                cols,
                rows,
                env,
                project: start.project,
                task: start.task,
            },
        );
        timing.finish(if spawned.is_ok() { "ok" } else { "error" });
        match spawned {
            Ok(session) => {
                let mut info = session.info();
                if let Some((sessions, ..)) = &claude {
                    sessions.fill(std::slice::from_mut(&mut info));
                }
                Ok(info)
            }
            Err(e) => {
                if restore.is_none() {
                    self.forget_workspace(&[id]);
                }
                if let Some((sessions, ..)) = &claude {
                    sessions.forget(id);
                }
                Err(e)
            }
        }
    }

    /// Starts a viewer of session `id`; `None` if there is no such session or its host gives
    /// no snapshot. Blocking: waits for the host's snapshot. The viewer gets a weak reference,
    /// so closing the session ends its stream.
    pub fn attach(&self, id: Uuid, cols: u16, rows: u16) -> Option<(Weak<HostLink>, Attachment)> {
        let session = self.hosts.get(id)?;
        // The first viewer sets the size; the list follows when the host reports it.
        let attachment = session.attach(cols, rows)?;
        Some((Arc::downgrade(&session), attachment))
    }

    /// Asks the host of session `id` to resize it; the list and the viewers follow once the
    /// host reports the new size. False if there is no such session. Never waits.
    pub(crate) fn resize(&self, id: Uuid, cols: u16, rows: u16) -> bool {
        let Some(session) = self.hosts.get(id) else {
            return false;
        };
        session.resize(cols, rows);
        true
    }

    /// Queues input for session `id` (a window's typing), dropping it if the session has
    /// exited; false if there is no such session. In a Claude session, nothing is typed for
    /// `hold_after_input` after it (nor a pending Enter sent), and the run of controller
    /// messages starts again. Saves the record when the count or draft hold changes.
    pub fn write(&self, id: Uuid, data: Vec<u8>) -> bool {
        let Some(session) = self.hosts.get(id) else {
            return false;
        };
        *self.last_input.lock().unwrap() = Instant::now();
        // The hold first: a delivery between the two would paste right behind these keys.
        let order = self.input_order.lock().unwrap();
        let effects = self.claude.as_ref().map(|c| c.window_typed(id));
        session.write(data);
        drop(order);
        if let Some(effects) = effects.filter(|fx| !fx.is_empty()) {
            self.on_claude(id, &effects);
        }
        true
    }

    /// Ends session `id` and its host and removes it (first, so the list never shows it as
    /// exited on its way out); false if there is no such session. Its Claude record, if any,
    /// ends and stays (with its turns). Blocking: waits up to 5 s for the host to end.
    pub fn close(&self, id: Uuid) -> bool {
        let found = self.hosts.close(id);
        if found {
            self.forget_workspace(&[id]);
            self.end_claude(id, None);
        }
        found
    }

    /// Ends every session and its host, returning how many there were. Dropping the hub ends
    /// no session. Blocking: waits up to 5 s in all for the hosts to end.
    pub fn end_all(&self) -> usize {
        let ids = self.hosts.close_all_ids();
        self.forget_workspace(&ids);
        for &id in &ids {
            self.end_claude(id, None);
        }
        ids.len()
    }

    fn forget_workspace(&self, ids: &[Uuid]) {
        if let Err(e) = self
            .workspace
            .lock()
            .unwrap()
            .remove(&ids.iter().copied().collect())
        {
            log::line(format!("Cannot forget closed sessions: {e}"));
        }
    }

    /// Once `Hub::new` has made the hub (the records are loaded): reopens the watches of the
    /// `claude` processes the records know, then serves the hook pipe and ticks, types the
    /// queued messages (`deliver`), and keeps the controllers that are on here running
    /// (`controllers::spawn_supervisor`).
    fn start_claude(self: &Arc<Self>) {
        let Some(claude) = &self.claude else {
            return;
        };
        for (id, (pid, created)) in claude.processes() {
            self.watch_claude(id, pid, created);
        }
        // True once the frame is taken; false (the hub is gone or stopping) makes the hook
        // spool it for the next background part.
        let on_frame = {
            let hub = Arc::downgrade(self);
            Arc::new(move |frame: HookFrame| {
                let Some(hub) = hub.upgrade() else {
                    return false;
                };
                let Some(changes) = hub.apply_hook(&frame) else {
                    return false;
                };
                for (id, applied) in changes {
                    if let Some((pid, created)) = applied.watch {
                        hub.watch_claude(id, pid, created);
                    }
                }
                true
            })
        };
        let on_tick = {
            let hub = Arc::downgrade(self);
            Box::new(move || {
                if let Some(hub) = hub.upgrade() {
                    hub.claude_tick();
                }
            })
        };
        claude.start(on_frame, on_tick);
        crate::deliver::spawn(Arc::downgrade(self));
        crate::controllers::spawn_supervisor(Arc::downgrade(self));
    }

    /// Applies a hook event to its session's record (see [`Claude::apply`]); `None` when it
    /// can't be taken (no Claude sessions here, or they stopped).
    pub(crate) fn apply_hook(&self, frame: &HookFrame) -> Option<Vec<(Uuid, Applied)>> {
        let claude = self.claude.as_ref()?;
        let changes = claude.apply(frame, now_ms())?;
        for (id, applied) in &changes {
            self.on_applied(*id, applied);
        }
        Some(changes)
    }

    /// Watches session `id`'s `claude` process (`pid`, created at `created`): its end ends the
    /// record, unless the session has another process by then. One that is gone already ends
    /// it at once.
    fn watch_claude(self: &Arc<Self>, id: Uuid, pid: u32, created: u64) {
        let hub = Arc::downgrade(self);
        let on_end = Box::new(move || {
            if let Some(hub) = hub.upgrade() {
                hub.end_claude(id, Some((pid, created)));
            }
        });
        if !crate::claude::watch_process(pid, created, on_end) {
            self.end_claude(id, Some((pid, created)));
        }
    }

    /// Ends session `id`'s Claude record (see [`Claude::end`]).
    fn end_claude(&self, id: Uuid, process: Option<(u32, u64)>) {
        if let Some(claude) = &self.claude {
            let effects = claude.end(id, process, now_ms());
            self.on_claude(id, &effects);
        }
    }

    /// Every 250 ms: the spool and the stuck check (see [`Claude::tick`]).
    fn claude_tick(self: &Arc<Self>) {
        let Some(claude) = &self.claude else {
            return;
        };
        let now = now_ms();
        let mut changes = claude.tick(now);
        for session in self.hosts.all() {
            if let Some(shell) = session.idle_codex_shell()
                && let Some(applied) = claude.codex_ready(session.id(), shell, now)
            {
                changes.push((session.id(), applied));
            }
        }
        for (id, applied) in changes {
            self.on_applied(id, &applied);
            if let Some((pid, created)) = applied.watch {
                self.watch_claude(id, pid, created);
            }
        }
    }

    /// Ends the records of Claude sessions whose console has exited.
    fn end_exited(&self) {
        if self.claude.is_none() {
            return;
        }
        for session in self.hosts.all() {
            if matches!(session.status(), SessionStatus::Exited { .. }) {
                self.end_claude(session.id(), None);
            }
        }
    }

    fn on_applied(&self, id: Uuid, applied: &Applied) {
        let _parent = applied
            .hook
            .as_ref()
            .map(|hook| hook.context.clone().attach());
        self.on_effects(id, &applied.effects, applied.hook.as_ref());
    }

    /// What follows a change of session `id`'s Claude record (never under the records' lock):
    /// windows hear of it, and Vilicus posts to the feed. A session stuck at start or waiting
    /// on a question gets Vilicus's "needs you" (in place of its earlier open one), closed once
    /// the session moves on (it started, stopped waiting, or ended); a message never delivered
    /// gets a problem entry. A controller that took a message other than the user's while
    /// paused is interrupted.
    pub(crate) fn on_claude(&self, id: Uuid, effects: &[Effect]) {
        self.on_effects(id, effects, None);
    }

    fn on_effects(&self, id: Uuid, effects: &[Effect], hook: Option<&crate::telemetry::HookTrace>) {
        if effects.contains(&Effect::Changed) {
            self.notify();
        }
        let Some(claude) = &self.claude else {
            return;
        };
        // Before an Esc below: a session that isn't working now has left `Working` since its
        // last Esc (see `interrupt`).
        if effects.contains(&Effect::Changed)
            && claude.state(id) != Some(ClaudeState::Working)
            && let Some(esc) = self.escs.lock().unwrap().get_mut(&id)
        {
            esc.1 = true;
        }
        claude.log(id, effects);
        for effect in effects {
            use crate::telemetry::Operation;
            let operation = match effect {
                Effect::Stuck => Some(Operation::Stuck(id)),
                Effect::LeftStart => Some(Operation::LeftStart(id)),
                Effect::Ended => Some(Operation::Ended(id)),
                Effect::Delivered(message) => Some(Operation::Delivered(id, message.id)),
                Effect::Failed(message, reason) => Some(Operation::Failed(id, message.id, *reason)),
                _ => None,
            };
            if let Some(_span) = operation.and_then(Operation::enter) {
                if let Some(hook) = hook {
                    hook.annotate_effect(effect);
                } else if let Some((agent, conversation)) = claude.telemetry_agent(id) {
                    crate::telemetry::annotate_agent(agent, conversation);
                }
            }
            match effect {
                Effect::Failed(message, reason) => self.on_failed(id, message.clone(), *reason),
                Effect::LeftStart | Effect::LeftWaiting | Effect::Ended => {
                    self.feed.close_vilicus(id, self.now());
                }
                Effect::Stuck => self.needs_you(id, feed::stuck_text),
                Effect::Waiting(question) => self.needs_you(id, |provider, task, machine| {
                    feed::waiting_text(provider, task, machine, question)
                }),
                // Submitted just before a pause, and seen only now (the pause's own Esc found
                // the controller idle): its turn is stopped too.
                Effect::Delivered(message)
                    if !matches!(message.from, MessageFrom::You { .. })
                        && claude.role(id).is_some_and(|r| {
                            matches!(r, ClaudeRole::Controller | ClaudeRole::Root)
                        }) =>
                {
                    if message.from == MessageFrom::Vilicus
                        // A pending welcome can have been written by an earlier release.
                        && message.text.starts_with("Welcome the new user in this terminal. ")
                        && claude.role(id) == Some(ClaudeRole::Root)
                    {
                        self.controllers.welcome_delivered();
                    }
                    if self.paused() {
                        self.interrupt(id);
                    }
                }
                Effect::Changed | Effect::Delivered(_) | Effect::EndReportRetry(_) => {}
            }
        }
    }

    /// Vilicus's "needs you" about session `id`, in place of its open one: the text that
    /// `text(task, machine)` gives.
    fn needs_you(&self, id: Uuid, text: impl FnOnce(AgentProvider, Option<&str>, &str) -> String) {
        self.feed.close_vilicus(id, self.now());
        let labels = self.claude.as_ref().and_then(|c| c.labels(id));
        let task = labels.and_then(|(_, task)| task);
        let provider = self
            .claude
            .as_ref()
            .and_then(|c| c.provider(id))
            .unwrap_or_default();
        let text = text(provider, task.as_deref(), &self.machine_name());
        self.post_vilicus(FeedKind::NeedsYou, text, Some(id));
    }

    /// How a session of project `name` starts: in the project's folder, with the inherited
    /// direnv state undone and the project's own loaded if it uses direnv (not
    /// `without_direnv`), labelled. The controllers' task names are refused unless
    /// `reserved_ok`. An error is a [`Refused`] or a [`DirenvFailed`]. Blocking: may run
    /// direnv, never under a lock.
    fn project_start(
        &self,
        name: &str,
        task: Option<String>,
        reserved_ok: bool,
        without_direnv: bool,
    ) -> anyhow::Result<Start> {
        let task = match task {
            Some(task) if reserved_ok => Some(check_name("Session", &task).map_err(Refused)?),
            Some(task) => Some(check_task_name(&task).map_err(Refused)?),
            None => None,
        };
        let host = self.hostname();
        let project =
            self.projects.lock().unwrap().get(name).ok_or_else(|| {
                Refused(format!("Project {} has no folder on {host}", name.trim()))
            })?;
        // Checked here: run in a missing folder, direnv would look as if it weren't installed;
        // and `projects.toml` may have been edited by hand.
        check_folder(&project.folder).map_err(Refused)?;
        let mut env = self.inherited().clone().map_err(|why| {
            Refused(format!(
                "This helper was started from a shell with a direnv environment loaded and \
                 can't undo it ({why}); quit Vilicus from the tray and start it again from \
                 outside any project folder"
            ))
        })?;
        if project.direnv && !without_direnv {
            let mut base = base_env();
            apply(&mut base, &env);
            let direnv = &self.cfg.direnv;
            let timing = crate::action_log::Action::start(
                crate::action_log::ActionSource::Helper,
                "spawn.direnv",
            );
            let loaded = direnv.export(Path::new(&project.folder), &base);
            timing.finish(match &loaded {
                Ok(_) => "ok",
                Err(DirenvError::TimedOut(_)) => "timeout",
                Err(_) => "error",
            });
            let loaded = loaded.map_err(|e| {
                DirenvFailed(e.message(host, &project.name, &project.folder, direnv.timeout))
            })?;
            env.extend(loaded);
        }
        Ok(Start {
            cwd: Some(project.folder),
            env,
            project: Some(project.name),
            task,
        })
    }

    /// What undoes the inherited direnv state, or why it can't be undone. The first call
    /// settles it, and logs why if it can't be undone. Blocking: may run direnv.
    fn inherited(&self) -> &Result<EnvChanges, String> {
        self.inherited.get_or_init(|| {
            let state = inherited_state(&self.cfg.direnv, self.hostname(), &base_env());
            if let Err(why) = &state {
                log::line(format!(
                    "this helper was started from a shell with a direnv environment loaded and \
                     can't undo it ({why}); project sessions are refused, other sessions get \
                     that environment; quit Vilicus from the tray and start it again from \
                     outside any project folder"
                ));
            }
            state
        })
    }

    /// After a change to the projects or to labels, under the projects lock: publishes the
    /// projects if they differ, and the sessions.
    fn changed(&self, projects: &Projects) {
        let list = projects.list();
        self.project_list.send_if_modified(|current| {
            let changed = *current != list;
            if changed {
                *current = list;
            }
            changed
        });
        self.notify();
    }

    fn notify(&self) {
        // The publisher stops only after the hub is gone.
        let _ = self.changed.send(None);
    }
}

/// What undoes the direnv state in `base` (the helper's inherited environment): nothing without
/// `DIRENV_DIFF`, else direnv's revert, or why that failed.
fn inherited_state(
    direnv: &Direnv,
    machine: &str,
    base: &[(String, String)],
) -> Result<EnvChanges, String> {
    if !base
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("DIRENV_DIFF"))
    {
        return Ok(Vec::new());
    }
    let with_stderr = |what: String, stderr: String| {
        if stderr.is_empty() {
            what
        } else {
            format!("{what}: {stderr}")
        }
    };
    let mut undo = direnv.revert(base).map_err(|e| match e {
        DirenvError::NotInstalled => format!("direnv isn't installed on {machine}"),
        // `revert` reads no output as nothing to undo, and accepts any changes.
        DirenvError::NoEnvrc => "direnv printed nothing".into(),
        DirenvError::NothingLoaded => "direnv loaded no variables".into(),
        DirenvError::Failed(stderr) => with_stderr("direnv failed".into(), stderr),
        DirenvError::TimedOut(stderr) => with_stderr(
            format!(
                "direnv took longer than {} s",
                direnv.timeout.min(crate::direnv::REVERT_TIMEOUT).as_secs()
            ),
            stderr,
        ),
    })?;
    // The undo map can restore a header removed from base_env. Only filter the
    // inherited changes, before a destination project adds its own settings.
    undo.retain(|(name, _)| !crate::child_env::is_private(name));
    Ok(undo)
}

/// Publisher thread: rebuilds the session list after changes and publishes it if it differs,
/// until the hub is gone. On its own thread, so that the hosts' `on_change` (on the registry's
/// thread or a caller's) and `notify` (under the projects lock) only ever send to a channel.
fn publish(hub: &Weak<Hub>, changes: &mpsc::Receiver<Option<oneshot::Sender<()>>>) {
    while let Ok(first) = changes.recv() {
        // One rebuild covers every change that arrived meanwhile.
        let ready: Vec<_> = first
            .into_iter()
            .chain(changes.try_iter().flatten())
            .collect();
        let Some(hub) = hub.upgrade() else {
            return;
        };
        // A Claude session whose console exited has no Claude any more.
        hub.end_exited();
        let mut workspace = hub.workspace.lock().unwrap();
        let list = hub.list();
        if workspace.enabled() {
            for s in &list {
                let conversation = s
                    .managed()
                    .and_then(|_| hub.claude.as_ref()?.conversation(s.id));
                if let Err(e) = workspace.observe(s, conversation) {
                    log::line(format!("Cannot update the saved workspace: {e}"));
                }
            }
        }
        drop(workspace);
        let mut published = Vec::new();
        hub.list.send_if_modified(|current| {
            let changed = *current != list;
            if changed {
                let previous: HashMap<_, _> = current
                    .iter()
                    .filter_map(|s| {
                        let agent = s.managed()?;
                        Some((s.id, (agent.state, agent.stuck)))
                    })
                    .collect();
                for s in &list {
                    if let Some(agent) = s.managed()
                        && previous.get(&s.id) != Some(&(agent.state, agent.stuck))
                    {
                        published.push((s.id, agent.state, agent.stuck));
                    }
                }
                *current = list;
            }
            changed
        });
        for ready in ready {
            let _ = ready.send(());
        }
        if let Some(claude) = &hub.claude {
            let dir = claude.cfg.diagnostics_dir();
            for (id, state, stuck) in published {
                let stage = if stuck {
                    "stuck_status_published"
                } else {
                    "status_published"
                };
                crate::diagnostics::record(&dir, id, stage, None, Some(state));
            }
        }
    }
}

/// The least time between two Escs into one session.
const ESC_GAP: Duration = Duration::from_secs(2);

/// Whether an Esc may go into a session whose last Esc went in `last` ago, and which has left
/// `Working` since then or not (`None`: it never had one).
fn esc_allowed(last: Option<(Duration, bool)>) -> bool {
    last.is_none_or(|(ago, left)| ago >= ESC_GAP && left)
}

/// Takes the same time wherever the inputs differ, so a token can't be guessed byte by byte.
/// (Only the length, which is public, ends it early.)
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .fold(0u8, |acc, (x, y)| black_box(acc | (x ^ y)))
            == 0
}

/// What the user is told when the membership file at `file` can't be used (`e`, which never
/// quotes the file). Short enough for a tray notification (256 units) with a usual path.
fn broken_network_note(file: &Path, e: &std::io::Error) -> String {
    format!(
        "Can't read the network file {} ({e}). Until it is fixed, this machine is out of the \
         network and takes token logins only from this computer.",
        file.display()
    )
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use super::*;
    #[cfg(windows)]
    use crate::direnv::fake_direnv;

    #[cfg(windows)]
    #[test]
    fn a_project_keeps_its_name_while_an_older_vilicuss_controller_runs() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new(HubConfig {
            shell: crate::shell::default_shell(),
            claude: Some(ClaudeConfig {
                command_override: Some("Start-Sleep 600".into()),
                ..ClaudeConfig::new(
                    dir.path().join("claude"),
                    crate::channel::scratch_pipe_name("older-hooks"),
                    "not-run.exe".into(),
                )
            }),
            controller_timing: ControllerTiming {
                check_every: Duration::from_millis(50),
                ..ControllerTiming::default()
            },
            ..HubConfig::default()
        });
        let named = |name: &str| ProjectInfo {
            description: String::new(),
            name: name.into(),
            color: "#7C6CF2".into(),
            folder: dir.path().to_string_lossy().into_owned(),
            direnv: false,
        };
        let acme = |on| ControllerSettings {
            project: Some("Acme".into()),
            on,
            folder: None,
            instructions: String::new(),
            codex_skip_permissions: false,
            provider: AgentProvider::Claude,
            schedules: None,
            summary_time: "09:00".into(),
        };
        let session = || {
            let end = Instant::now() + Duration::from_secs(20);
            loop {
                if let Some(id) = hub.controllers()[0].session {
                    return id;
                }
                assert!(Instant::now() < end, "no controller session");
                thread::sleep(Duration::from_millis(20));
            }
        };
        hub.set_project(named("Acme"), None).unwrap();
        hub.set_controller(acme(true)).unwrap();
        let old = session();
        hub.claude().unwrap().test_older(old);
        let refused = hub.set_project(named("Globex"), Some("Acme".into()));
        assert_eq!(refused, Err(OLDER_CONTROLLER.into()));
        assert_eq!(hub.projects()[0].name, "Acme");
        assert_eq!(hub.controllers()[0].session, Some(old));
        // By case only, its tools still find the project.
        hub.set_project(named("ACME"), Some("Acme".into())).unwrap();
        // Off and on again, its tools follow the name.
        hub.set_controller(acme(false)).unwrap();
        let end = Instant::now() + Duration::from_secs(20);
        while hub.hosts.get(old).is_some() {
            assert!(Instant::now() < end, "it never ended");
            thread::sleep(Duration::from_millis(20));
        }
        hub.set_controller(acme(true)).unwrap();
        let new = session();
        hub.set_project(named("Globex"), Some("ACME".into()))
            .unwrap();
        assert_eq!(hub.controllers()[0].session, Some(new));
        hub.controllers.stop();
        hub.end_all();
    }

    #[test]
    fn token_comparison() {
        assert!(constant_time_eq(b"abc123", b"abc123"));
        assert!(constant_time_eq(b"", b""));
        assert!(!constant_time_eq(b"abc123", b"abc124"));
        assert!(!constant_time_eq(b"xbc123", b"abc123"));
        assert!(!constant_time_eq(b"abc123", b"abc1234"));
        assert!(!constant_time_eq(b"", b"a"));
    }

    fn hub(token: &str) -> Arc<Hub> {
        Hub::new(HubConfig {
            token: token.into(),
            hostname: "h".into(),
            shell: "sh".into(),
            ..HubConfig::default()
        })
    }

    /// A hub on host `h` that runs `direnv` and ends its sessions when dropped, also when the
    /// test fails.
    struct TestHub(Arc<Hub>);

    impl TestHub {
        /// As if started from a shell without direnv, whatever the shell running the tests
        /// has loaded.
        fn new(direnv: PathBuf) -> TestHub {
            TestHub::with_inherited(direnv, Ok(Vec::new()))
        }

        /// As if started from a shell whose direnv state `inherited` undoes (or can't).
        fn with_inherited(direnv: PathBuf, inherited: Result<EnvChanges, String>) -> TestHub {
            let hub = Hub::new(HubConfig {
                token: "t".into(),
                hostname: "h".into(),
                shell: crate::shell::default_shell(),
                direnv: Direnv {
                    program: direnv,
                    ..Direnv::default()
                },
                ..HubConfig::default()
            });
            hub.inherited.set(inherited).unwrap();
            TestHub(hub)
        }
    }

    impl std::ops::Deref for TestHub {
        type Target = Hub;
        fn deref(&self) -> &Hub {
            &self.0
        }
    }

    impl Drop for TestHub {
        fn drop(&mut self) {
            self.0.end_all();
        }
    }

    /// For hubs whose projects never load direnv.
    fn unused_direnv() -> PathBuf {
        PathBuf::from("direnv-not-used")
    }

    fn project(name: &str, folder: &Path, direnv: bool) -> ProjectInfo {
        ProjectInfo {
            description: String::new(),
            name: name.into(),
            color: "#7C6CF2".into(),
            folder: folder.to_string_lossy().into_owned(),
            direnv,
        }
    }

    #[test]
    fn direnv_timeout_covers_a_slow_machine() {
        assert_eq!(Direnv::default().timeout, Duration::from_secs(90));
    }

    #[tokio::test(start_paused = true)]
    async fn busy_direnv_starts_leave_plain_sessions_free_and_bound_waiters() {
        let folder = tempfile::tempdir().unwrap();
        let hub = TestHub::new(unused_direnv());
        hub.set_project(project("Acme", folder.path(), true), None)
            .unwrap();
        hub.set_project(project("Other", folder.path(), false), None)
            .unwrap();
        let first = hub.start_slot(Some("acme")).await.unwrap().unwrap();
        let _second = hub.start_slot(Some("Acme")).await.unwrap().unwrap();
        let mut waiting = Vec::new();
        for _ in 0..4 {
            let mut slot = Box::pin(hub.start_slot(Some("Acme")));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(slot.as_mut().poll(&mut cx).is_pending());
            waiting.push(slot);
        }
        assert!(hub.start_slot(None).await.unwrap().is_none());
        assert!(hub.start_slot(Some("Other")).await.unwrap().is_none());
        assert!(hub.start_slot(Some("Acme")).await.is_err());
        drop(first);
        let _next = waiting.remove(0).await.unwrap().unwrap();
        tokio::time::advance(Duration::from_secs(11)).await;
        for slot in waiting {
            assert!(slot.await.is_err());
        }
        assert_eq!(hub.env_waiters.available_permits(), 4);
    }

    #[test]
    fn onboarding_detects_available_clis_without_running_them() {
        let dir = tempfile::tempdir().unwrap();
        let env = vec![("PATH".into(), dir.path().to_string_lossy().into_owned())];
        let installed = || installed_agents_in(dir.path(), &env);
        assert!(installed().is_empty());
        for (cli, expected) in [
            ("codex", vec![AgentProvider::Codex]),
            ("claude", vec![AgentProvider::Claude, AgentProvider::Codex]),
        ] {
            let file = dir.path().join(if cfg!(windows) {
                format!("{cli}.cmd")
            } else {
                cli.into()
            });
            std::fs::write(&file, []).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            assert_eq!(installed(), expected);
        }
    }

    #[cfg(windows)]
    #[test]
    fn codex_lookup_uses_the_project_path_and_working_directory() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("local bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(bin.join("codex.cmd"), []).unwrap();
        let env = vec![("Path".to_owned(), "local bin".to_owned())];
        assert_eq!(
            resolve_agent_cli("codex", dir.path(), &env),
            Some(bin.join("codex.cmd"))
        );
        assert_eq!(
            resolve_agent_cli("codex.cmd", dir.path(), &env),
            Some(bin.join("codex.cmd"))
        );
        assert!(resolve_agent_cli("codex", dir.path(), &[]).is_none());
        assert!(resolve_agent_cli("missing.exe", dir.path(), &env).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn codex_uses_the_standard_install_only_after_project_path() {
        let dir = tempfile::tempdir().unwrap();
        let standalone = dir.path().join(r"Programs\OpenAI\Codex\bin\codex.exe");
        std::fs::create_dir_all(standalone.parent().unwrap()).unwrap();
        std::fs::write(&standalone, []).unwrap();
        let mut env = vec![("LocalAppData".to_owned(), dir.path().display().to_string())];
        assert_eq!(
            resolve_agent_cli("codex", dir.path(), &env),
            Some(standalone)
        );
        assert!(resolve_agent_cli("custom-codex", dir.path(), &env).is_none());
        assert!(resolve_agent_cli("codex.exe", dir.path(), &env).is_none());
        let project_cli = dir.path().join("codex.cmd");
        std::fs::write(&project_cli, []).unwrap();
        env.push(("Path".into(), dir.path().display().to_string()));
        assert_eq!(
            resolve_agent_cli("codex", dir.path(), &env),
            Some(project_cli)
        );
    }

    fn request(command: &str, project: Option<&str>, task: Option<&str>) -> SpawnRequest {
        SpawnRequest {
            command: command.into(),
            cols: 120,
            rows: 30,
            project: project.map(Into::into),
            task: task.map(Into::into),
            ..SpawnRequest::default()
        }
    }

    #[cfg(windows)]
    fn labels(hub: &Hub, id: Uuid) -> (Option<String>, Option<String>) {
        let info = hub.list().into_iter().find(|s| s.id == id).unwrap();
        (info.project, info.task)
    }

    #[cfg(windows)]
    fn some(a: &str, b: &str) -> (Option<String>, Option<String>) {
        (Some(a.into()), Some(b.into()))
    }

    /// The trimmed row of session `id`'s screen that starts with `prefix`, once the prompt
    /// after it shows the command has finished.
    #[cfg(windows)]
    async fn output_line(hub: &Hub, id: Uuid, prefix: &str) -> String {
        use std::time::Duration;

        use tokio::time::{Instant, timeout_at};
        use vilicus_protocol::HISTORY_LINES;
        use vilicus_term::Screen;

        use crate::session::StreamItem;

        let a = (hub.hosts.get(id).expect("the session"))
            .attach(120, 30)
            .expect("a snapshot");
        let mut screen = Screen::from_snapshot(a.cols, a.rows, HISTORY_LINES, &a.snapshot);
        let mut rx = a.rx;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let text = screen.vt().contents();
            if let Some(line) = text.lines().find(|l| l.trim().starts_with(prefix))
                && text.lines().any(|l| l.starts_with("PS "))
            {
                return line.trim().to_owned();
            }
            match timeout_at(deadline, rx.recv()).await {
                Ok(Ok(StreamItem::Output(data))) => {
                    screen.process(&data);
                }
                Ok(Ok(StreamItem::Resized { cols, rows })) => screen.resize(cols, rows),
                other => panic!("no output: {other:?}; screen: {text}"),
            }
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_project_session_gets_direnv_variables_labels_and_folder() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Café Ltd");
        fs::create_dir(&folder).unwrap();
        // A fixed reply: %PATH%'s backslashes would make the JSON invalid.
        let hub = TestHub::new(fake_direnv(
            dir.path(),
            r#"echo {"VILICUS_PROJECT_VAR":"from-direnv"}"#,
        ));
        hub.set_project(project("Acme", &folder, true), None)
            .unwrap();
        let info = hub
            .spawn(request(
                r#"Write-Output "v:<$env:VILICUS_PROJECT_VAR>""#,
                Some("Acme"),
                Some("Login bug"),
            ))
            .unwrap();
        assert_eq!(info.project.as_deref(), Some("Acme"));
        assert_eq!(info.task.as_deref(), Some("Login bug"));
        assert_eq!(info.cwd, folder.to_string_lossy());
        assert_eq!(output_line(&hub, info.id, "v:").await, "v:<from-direnv>");
    }

    #[cfg(windows)]
    #[test]
    fn a_plain_session_never_runs_direnv() {
        let dir = tempfile::tempdir().unwrap();
        let hub = TestHub::new(fake_direnv(
            dir.path(),
            "echo x > \"%~dp0ran.txt\"\r\necho {\"VILICUS_RAN\":\"1\"}\r\n",
        ));
        let ran = dir.path().join("ran.txt");
        hub.spawn(request("", None, None)).unwrap();
        assert!(!ran.exists());
        // The fake does leave it behind when it runs.
        hub.set_project(project("Acme", dir.path(), true), None)
            .unwrap();
        hub.spawn(request("", Some("Acme"), None)).unwrap();
        assert!(ran.exists());
    }

    #[cfg(windows)]
    #[test]
    fn a_failing_direnv_starts_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let hub = TestHub::new(fake_direnv(
            dir.path(),
            "echo direnv: error .envrc is blocked 1>&2\r\nexit /b 1\r\n",
        ));
        hub.set_project(project("Acme", dir.path(), true), None)
            .unwrap();
        let e = hub
            .spawn(request("", Some("Acme"), Some("Login bug")))
            .unwrap_err();
        let DirenvFailed(why) = e.downcast_ref().expect("told apart from a refusal");
        assert!(why.contains("direnv: error .envrc is blocked"), "{why}");
        assert!(hub.list().is_empty());

        // The user chose to go on without it: only this start, not the project's setting.
        let started = hub
            .spawn(SpawnRequest {
                without_direnv: true,
                ..request("", Some("Acme"), Some("Login bug"))
            })
            .unwrap();
        assert_eq!(labels(&hub, started.id), some("Acme", "Login bug"));
        assert!(hub.projects()[0].direnv);
        assert!(hub.spawn(request("", Some("Acme"), None)).is_err());
    }

    #[test]
    fn a_second_esc_waits_2_s_and_for_the_session_to_leave_working() {
        let s = Duration::from_secs;
        assert!(esc_allowed(None), "the first");
        assert!(!esc_allowed(Some((s(1), true))), "within 2 s");
        assert!(
            !esc_allowed(Some((s(30), false))),
            "still working since the last"
        );
        assert!(esc_allowed(Some((s(2), true))));
    }

    #[cfg(windows)]
    #[test]
    fn a_session_gets_no_second_esc_at_once() {
        let hub = TestHub::new(unused_direnv());
        let id = hub.spawn(request("Start-Sleep 60", None, None)).unwrap().id;
        // The pause's own Esc and a prompt seen during it, or a second pause at once: one Esc.
        hub.interrupt(id);
        hub.interrupt(id);
        assert_eq!(hub.test_interrupts(), [id]);
        // A session that isn't there gets none.
        hub.interrupt(Uuid::new_v4());
        assert_eq!(hub.test_interrupts().len(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn the_supervisor_starts_nothing_once_the_records_have_stopped() {
        use vilicus_protocol::ControllerSettings;

        use crate::channel::scratch_pipe_name;

        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new(HubConfig {
            token: "t".into(),
            hostname: "h".into(),
            shell: crate::shell::default_shell(),
            claude: Some(ClaudeConfig {
                command_override: Some("Start-Sleep 600".into()),
                ..ClaudeConfig::new(
                    dir.path().join("claude"),
                    scratch_pipe_name("hooks"),
                    "not-run.exe".into(),
                )
            }),
            controller_timing: ControllerTiming {
                check_every: Duration::from_millis(50),
                ..ControllerTiming::default()
            },
            ..HubConfig::default()
        });
        hub.inherited.set(Ok(Vec::new())).unwrap();
        let hub = TestHub(hub);
        let folder = dir.path().join("Acme");
        fs::create_dir(&folder).unwrap();
        hub.set_project(project("Acme", &folder, false), None)
            .unwrap();
        let on = ControllerSettings {
            project: Some("Acme".into()),
            on: true,
            folder: None,
            instructions: String::new(),
            codex_skip_permissions: false,
            provider: Default::default(),
            schedules: None,
            summary_time: "09:00".into(),
        };
        hub.set_controller(on).unwrap();
        let started = Instant::now();
        while hub.list().is_empty() {
            assert!(started.elapsed() < Duration::from_secs(20), "never started");
            thread::sleep(Duration::from_millis(20));
        }
        // As a shutdown does: the records stop, and the controller's record is no longer
        // seen. Nothing starts a second one meanwhile.
        hub.claude.as_ref().unwrap().stop();
        thread::sleep(Duration::from_millis(500));
        assert_eq!(hub.list().len(), 1);
    }

    #[test]
    fn an_unknown_project_is_refused() {
        let hub = TestHub::new(unused_direnv());
        let e = hub
            .spawn(request("", Some("Nope"), Some("Login bug")))
            .unwrap_err()
            .to_string();
        assert!(e.contains("Project Nope has no folder on h"), "{e}");
        assert!(hub.list().is_empty());
    }

    #[test]
    fn a_task_needs_a_project_and_a_valid_name() {
        let dir = tempfile::tempdir().unwrap();
        let hub = TestHub::new(unused_direnv());
        let e = hub.spawn(request("", None, Some("Login bug"))).unwrap_err();
        assert_eq!(e.to_string(), "A session name needs a project");
        hub.set_project(project("Acme", dir.path(), false), None)
            .unwrap();
        let e = hub
            .spawn(request("", Some("Acme"), Some(&"a".repeat(41))))
            .unwrap_err();
        assert_eq!(e.to_string(), "Session names must be 1–40 characters");
        assert!(hub.list().is_empty());
    }

    #[test]
    fn a_missing_project_folder_is_refused_before_direnv_runs() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Gone");
        fs::create_dir(&folder).unwrap();
        // Run in a missing folder, direnv would fail as if it weren't installed.
        let hub = TestHub::new(unused_direnv());
        hub.set_project(project("Acme", &folder, true), None)
            .unwrap();
        fs::remove_dir(&folder).unwrap();
        let e = hub
            .spawn(request("", Some("Acme"), None))
            .unwrap_err()
            .to_string();
        assert!(e.starts_with("Folder not found:"), "{e}");
        assert!(hub.list().is_empty());
    }

    #[test]
    fn a_relative_folder_from_a_hand_edited_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("projects.toml");
        // `src` exists in the tests' working folder; the helper's differs between starts.
        fs::write(
            &file,
            "[[project]]\nname = \"Acme\"\ncolor = \"#7C6CF2\"\nfolder = \"src\"\ndirenv = false\n",
        )
        .unwrap();
        let hub = Hub::new(HubConfig {
            token: "t".into(),
            hostname: "h".into(),
            shell: crate::shell::default_shell(),
            projects_file: Some(file),
            ..HubConfig::default()
        });
        hub.inherited.set(Ok(Vec::new())).unwrap();
        let hub = TestHub(hub);
        let e = hub.spawn(request("", Some("Acme"), None)).unwrap_err();
        assert_eq!(e.to_string(), "Folder must be a full path: src");
        assert!(hub.list().is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn rename_relabels_sessions_and_remove_keeps_them() {
        let dir = tempfile::tempdir().unwrap();
        let hub = TestHub::new(unused_direnv());
        hub.set_project(project("Acme", dir.path(), false), None)
            .unwrap();
        hub.set_project(project("Other", dir.path(), false), None)
            .unwrap();
        let acme = hub
            .spawn(request("", Some("Acme"), Some("Login bug")))
            .unwrap();
        let other = hub
            .spawn(request("", Some("Other"), Some("Login bug")))
            .unwrap();
        let plain = hub.spawn(request("", None, None)).unwrap();

        let stored = hub
            .set_project(project("Acme Corp", dir.path(), false), Some("acme".into()))
            .unwrap();
        assert_eq!(stored.name, "Acme Corp");
        assert_eq!(labels(&hub, acme.id), some("Acme Corp", "Login bug"));
        assert_eq!(labels(&hub, other.id), some("Other", "Login bug"));
        assert_eq!(labels(&hub, plain.id), (None, None));

        hub.remove_project("Acme Corp").unwrap();
        assert!(hub.projects().iter().all(|p| p.name != "Acme Corp"));
        assert_eq!(labels(&hub, acme.id), some("Acme Corp", "Login bug"));
    }

    #[cfg(windows)]
    #[test]
    fn idle_for_restarts_on_input() {
        let hub = TestHub::new(unused_direnv());
        let session = hub.spawn(request("", None, None)).unwrap();
        thread::sleep(Duration::from_millis(100));
        let before = hub.idle_for();
        assert!(before >= Duration::from_millis(100), "{before:?}");
        assert!(hub.write(session.id, b"x".to_vec()));
        let after = hub.idle_for();
        assert!(after < before, "{after:?} is not less than {before:?}");
        // Input to a session that doesn't exist is no input.
        thread::sleep(Duration::from_millis(50));
        let idle = hub.idle_for();
        assert!(!hub.write(Uuid::new_v4(), b"x".to_vec()));
        assert!(hub.idle_for() >= idle);
    }

    #[cfg(windows)]
    #[test]
    fn set_task_only_on_project_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let hub = TestHub::new(unused_direnv());
        hub.set_project(project("Acme", dir.path(), false), None)
            .unwrap();
        let plain = hub.spawn(request("", None, None)).unwrap();
        assert_eq!(
            hub.set_task(plain.id, "Invoice export"),
            Err("Only sessions in a project can be renamed".into())
        );
        assert_eq!(labels(&hub, plain.id), (None, None));

        let s = hub
            .spawn(request("", Some("Acme"), Some("Login bug")))
            .unwrap();
        hub.set_task(s.id, " Invoice export ").unwrap();
        assert_eq!(labels(&hub, s.id), some("Acme", "Invoice export"));
        assert_eq!(
            hub.set_task(s.id, ""),
            Err("Session names must be 1–40 characters".into())
        );
        assert_eq!(labels(&hub, s.id), some("Acme", "Invoice export"));

        let unknown = Uuid::new_v4();
        assert_eq!(
            hub.set_task(unknown, "Invoice export"),
            Err(format!("unknown session {unknown}"))
        );
    }

    #[test]
    fn projects_are_published() {
        let dir = tempfile::tempdir().unwrap();
        let hub = hub("t");
        let mut rx = hub.watch_projects();
        assert!(rx.borrow_and_update().is_empty());
        let stored = hub
            .set_project(project(" Acme ", dir.path(), false), None)
            .unwrap();
        assert_eq!(stored.name, "Acme");
        assert!(rx.has_changed().unwrap());
        assert_eq!(*rx.borrow_and_update(), vec![stored.clone()]);
        assert_eq!(hub.projects(), vec![stored]);
        hub.remove_project("acme").unwrap();
        assert!(rx.has_changed().unwrap());
        assert!(rx.borrow_and_update().is_empty());
    }

    #[test]
    fn inherited_undo_cannot_restore_helper_headers() {
        const TEST: &str = "hub::tests::inherited_undo_cannot_restore_helper_headers";
        if std::env::var_os("VILICUS_TEST_UNDO").is_none() {
            assert!(
                crate::telemetry::otel::test_command(TEST)
                    .env("VILICUS_TEST_UNDO", "1")
                    .env("VILICUS_OTEL", "1")
                    .status()
                    .unwrap()
                    .success()
            );
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let reply = r#"{"DIRENV_DIFF":null,"OTEL_EXPORTER_OTLP_HEADERS":"outside","otel_exporter_otlp_traces_headers":"","OTEL_SERVICE_NAME":"agent"}"#;
        #[cfg(windows)]
        let program = fake_direnv(dir.path(), &format!("echo {reply}\r\n"));
        #[cfg(unix)]
        let program = {
            use std::os::unix::fs::PermissionsExt;
            let file = dir.path().join("direnv");
            fs::write(&file, format!("#!/bin/sh\necho '{reply}'\n")).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o700)).unwrap();
            file
        };
        let mut env = base_env();
        env.retain(|(k, _)| !k.eq_ignore_ascii_case("DIRENV_DIFF"));
        env.push(("DIRENV_DIFF".into(), "loaded".into()));
        let undo = inherited_state(
            &Direnv {
                program,
                ..Default::default()
            },
            "test",
            &env,
        )
        .unwrap();
        apply(&mut env, &undo);
        assert!(!env.iter().any(|(k, _)| crate::child_env::is_private(k)));
        assert!(env.contains(&("OTEL_SERVICE_NAME".into(), "agent".into())));
        let key = "OTEL_EXPORTER_OTLP_HEADERS";
        apply(&mut env, &vec![(key.into(), Some("project".into()))]);
        assert!(env.contains(&(key.into(), "project".into())));
    }

    #[cfg(windows)]
    #[test]
    fn inherited_direnv_state_is_undone_only_when_there_is_one() {
        let dir = tempfile::tempdir().unwrap();
        let d = Direnv {
            program: fake_direnv(
                dir.path(),
                "echo x > \"%~dp0ran.txt\"\r\necho {\"DIRENV_DIFF\":null,\"VILICUS_LEAK\":null}\r\n",
            ),
            ..Direnv::default()
        };
        let mut clean = base_env();
        clean.retain(|(name, _)| !name.eq_ignore_ascii_case("DIRENV_DIFF"));
        assert_eq!(inherited_state(&d, "h", &clean), Ok(Vec::new()));
        assert!(!dir.path().join("ran.txt").exists());

        let mut loaded = clean.clone();
        loaded.push(("DIRENV_DIFF".into(), "x".into()));
        assert_eq!(
            inherited_state(&d, "h", &loaded),
            Ok(vec![
                ("DIRENV_DIFF".into(), None),
                ("VILICUS_LEAK".into(), None)
            ])
        );

        let failing = Direnv {
            program: fake_direnv(dir.path(), "echo it broke 1>&2\r\nexit /b 1\r\n"),
            ..Direnv::default()
        };
        assert_eq!(
            inherited_state(&failing, "h", &loaded),
            Err("direnv failed: it broke".into())
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn plain_sessions_get_the_inherited_undo_and_start_even_without_it() {
        let hub = TestHub::with_inherited(
            unused_direnv(),
            Ok(vec![("VILICUS_UNDONE".into(), Some("yes".into()))]),
        );
        let plain = hub
            .spawn(request(
                r#"Write-Output "u:<$env:VILICUS_UNDONE>""#,
                None,
                None,
            ))
            .unwrap();
        assert_eq!(output_line(&hub, plain.id, "u:").await, "u:<yes>");

        let dir = tempfile::tempdir().unwrap();
        let hub = TestHub::with_inherited(unused_direnv(), Err("direnv failed: it broke".into()));
        hub.set_project(project("Acme", dir.path(), false), None)
            .unwrap();
        let e = hub.spawn(request("", Some("Acme"), None)).unwrap_err();
        assert_eq!(
            e.to_string(),
            "This helper was started from a shell with a direnv environment loaded and can't \
             undo it (direnv failed: it broke); quit Vilicus from the tray and start it again \
             from outside any project folder"
        );
        hub.spawn(request("", None, None)).unwrap();
        assert_eq!(hub.list().len(), 1);
    }

    #[test]
    fn empty_configured_token_matches_nothing() {
        assert!(!hub("").token_matches(""));
        assert!(!hub("").token_matches("x"));
        assert!(hub("abc").token_matches("abc"));
        assert!(!hub("abc").token_matches(""));
    }

    fn net_hub(file: PathBuf) -> Arc<Hub> {
        Hub::new(HubConfig {
            hostname: "netty".into(),
            shell: "sh".into(),
            network: Some(NetworkConfig::new(file, 1)),
            ..HubConfig::default()
        })
    }

    #[test]
    fn no_network_config_means_no_network() {
        let hub = hub("t");
        assert!(hub.network_info(true).is_none());
        let before = *hub.watch_network().borrow();
        hub.network_mut(|_| true);
        assert_eq!(*hub.watch_network().borrow(), before);
    }

    #[test]
    fn a_hub_with_a_network_creates_saves_and_signals() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("network.toml");
        let hub = net_hub(file.clone());
        let info = hub.network_info(false).unwrap();
        assert_eq!(info.members.len(), 1);
        assert_eq!(info.members[0].name, "netty");
        assert_eq!(info.key, None);
        assert!(hub.network_info(true).unwrap().key.is_some());
        let rx = hub.watch_network();
        let n = *rx.borrow();
        hub.network_mut(|s| s.set_own_addresses(vec!["10.9.8.7:1".into()]));
        assert_eq!(*rx.borrow(), n + 1);
        hub.network_mut(|s| s.set_own_addresses(vec!["10.9.8.7:1".into()]));
        assert_eq!(*rx.borrow(), n + 1, "no change, no signal");
        let again = net_hub(file);
        assert_eq!(
            again.network_info(false).unwrap().members[0].addresses,
            vec!["10.9.8.7:1".to_string()]
        );
    }

    #[test]
    fn a_specific_listen_ip_is_this_machines_only_address() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new(HubConfig {
            hostname: "vpn".into(),
            shell: "sh".into(),
            network: Some(NetworkConfig::for_listen(
                dir.path().join("network.toml"),
                "10.8.0.5:47123".parse().unwrap(),
            )),
            ..HubConfig::default()
        });
        assert_eq!(hub.own_addresses(), Some(vec!["10.8.0.5:47123".to_owned()]));
        assert_eq!(hub.listen_port(), Some(47123));
    }

    #[test]
    fn a_broken_network_file_runs_without_a_network_and_stays() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("network.toml");
        fs::write(&file, "garbage = [").unwrap();
        let hub = net_hub(file.clone());
        assert!(hub.network_info(false).is_none());
        // Not a network of one that never had members: it may have been a member's.
        assert!(hub.is_alone() && hub.was_member());
        let why = hub.network_broken().expect("the hub says why");
        assert!(why.contains(&file.display().to_string()), "{why}");
        assert!(why.contains("not a valid network file"), "{why}");
        hub.network_mut(|_| true);
        assert_eq!(fs::read_to_string(&file).unwrap(), "garbage = [");
        // A file that works is no note; nor is no network at all.
        let fine = net_hub(dir.path().join("fine.toml"));
        assert!(fine.network_broken().is_none() && !fine.was_member());
        assert!(super::tests::hub("t").network_broken().is_none());
    }
    #[test]
    fn end_all_on_an_empty_hub() {
        assert_eq!(hub("abc").end_all(), 0);
    }

    #[cfg(windows)]
    #[test]
    fn a_hook_event_the_records_cant_take_is_spooled_not_lost() {
        use std::io::Cursor;

        use vilicus_protocol::ClaudeState;

        use crate::{
            channel::scratch_pipe_name,
            hook::{HookEnv, run_hook, take_spool},
        };

        let dir = tempfile::tempdir().unwrap();
        let cfg = ClaudeConfig {
            command_override: Some("Start-Sleep 600".into()),
            ..ClaudeConfig::new(
                dir.path().join("claude"),
                scratch_pipe_name("hooks"),
                "not-run.exe".into(),
            )
        };
        let hub = Hub::new(HubConfig {
            token: "t".into(),
            hostname: "h".into(),
            shell: crate::shell::default_shell(),
            claude: Some(cfg.clone()),
            ..HubConfig::default()
        });
        hub.inherited.set(Ok(Vec::new())).unwrap();
        let hub = TestHub(hub);
        let id = hub
            .spawn(SpawnRequest {
                cols: 100,
                rows: 30,
                claude: Some(ClaudeSpawn {
                    skip_permissions: true,
                    prompt: None,
                    args: String::new(),
                    from: None,
                }),
                ..SpawnRequest::default()
            })
            .unwrap()
            .id;
        let served = Instant::now();
        while !Path::new(&cfg.hooks_pipe).exists() {
            assert!(
                served.elapsed() < Duration::from_secs(5),
                "pipe never served"
            );
            thread::sleep(Duration::from_millis(10));
        }
        let hook = |event: &str| {
            let env = HookEnv {
                diagnostics: Some(cfg.diagnostics_dir()),
                session: Some(id.to_string()),
                pipe: Some(cfg.hooks_pipe.clone()),
                spool: Some(cfg.spool_dir()),
                ..HookEnv::default()
            };
            run_hook(
                Cursor::new(event.as_bytes().to_vec()),
                env,
                Duration::from_secs(1),
            );
        };
        let state = || hub.list()[0].claude.as_ref().unwrap().state;

        hook(r#"{"hook_event_name":"SessionStart","session_id":"s"}"#);
        assert_eq!(state(), ClaudeState::Idle, "taken and applied");
        assert!(take_spool(&cfg.spool_dir()).is_empty());

        hub.claude.as_ref().unwrap().test_freeze();
        hook(r#"{"hook_event_name":"UserPromptSubmit","prompt":"not lost"}"#);
        let spooled = take_spool(&cfg.spool_dir());
        assert_eq!(spooled.len(), 1, "not taken, so spooled");
        assert_eq!(spooled[0].event["prompt"], "not lost");
        assert_eq!(state(), ClaudeState::Idle);
    }

    #[cfg(windows)]
    #[test]
    fn a_reply_its_target_refuses_is_an_error_and_the_entry_stays_open() {
        use vilicus_protocol::NeedsYouState;

        use crate::channel::scratch_pipe_name;

        let dir = tempfile::tempdir().unwrap();
        let feed_file = dir.path().join("feed.json");
        let hub = Hub::new(HubConfig {
            token: "t".into(),
            hostname: "h".into(),
            shell: crate::shell::default_shell(),
            claude: Some(ClaudeConfig {
                command_override: Some("Start-Sleep 600".into()),
                ..ClaudeConfig::new(
                    dir.path().join("claude"),
                    scratch_pipe_name("hooks"),
                    "not-run.exe".into(),
                )
            }),
            feed_file: Some(feed_file.clone()),
            ..HubConfig::default()
        });
        hub.inherited.set(Ok(Vec::new())).unwrap();
        let hub = TestHub(hub);
        let poster = hub
            .spawn(SpawnRequest {
                cols: 100,
                rows: 30,
                claude: Some(ClaudeSpawn {
                    skip_permissions: true,
                    prompt: None,
                    args: String::new(),
                    from: None,
                }),
                ..SpawnRequest::default()
            })
            .unwrap()
            .id;
        let asked = NewEntry {
            project: None,
            author: FeedAuthor::Root,
            kind: FeedKind::NeedsYou,
            text: "Deploy?".into(),
            task: None,
            links: Vec::new(),
            session: None,
        };
        let entry = hub.post(asked, Some(poster)).unwrap();
        let state = || hub.feed()[0].needs_you.clone();
        let saved = || {
            let text = fs::read_to_string(&feed_file).unwrap();
            let json: serde_json::Value = serde_json::from_str(&text).unwrap();
            json[0]["entry"]["needs_you"]["state"].clone()
        };

        // The poster is still the target, but its records take nothing more (as while the
        // background part stops): the queue refuses the reply.
        hub.claude.as_ref().unwrap().test_freeze();
        let refused = hub.reply_feed(entry.id, "yes").unwrap_err();
        assert!(
            refused.contains("not a running Claude session"),
            "{refused}"
        );
        assert_eq!(state(), Some(NeedsYouState::Open));
        assert_eq!(saved(), "open");
        // Still open: the user can try again, or dismiss it.
        assert!(hub.reply_feed(entry.id, "yes").is_err());
        hub.dismiss_feed(entry.id).unwrap();
        assert!(matches!(state(), Some(NeedsYouState::Dismissed { .. })));
        assert_eq!(saved(), "dismissed");
    }
}
