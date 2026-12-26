//! `vilicus mcp`: the controllers' tools. A stdio MCP server ([`rpc`]) started by a Claude Code
//! or Codex controller. It logs in to this computer's background part as a
//! window of this computer does (the token from `helper.toml`, over loopback or the `listen`
//! address), learns the network's members from it, and reaches every member through
//! `vilicus-client` (the members loop keeps the machine list, as the window does). A project
//! controller's tools ([`tools`]) see and touch only its project; the root controller's read
//! every project and work through the project controllers.
//!
//! For a project controller with its own session (`VILICUS_SESSION`), the report loop also
//! watches the project's workers and has this computer's background part type what changed
//! into the controller ([`reports`]).
//!
//! It writes nothing but JSON-RPC to stdout, and takes none of the per-user named objects (no
//! mutex, no signal) and no log: those belong to the window and the background part.

mod reports;
mod rpc;
mod tools;

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
    time::Duration,
};

use futures_util::FutureExt;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncWrite, BufReader},
    sync::{Notify, mpsc},
    task::JoinSet,
    time::{Instant, MissedTickBehavior, timeout_at},
};
use vilicus_client::{
    Client, ConnState, MachineConfig, MachineState, MessageFrom, Outcome, RequestId, Uuid,
    machines::{MachineList, local_machine},
};

use crate::{
    reports::{View, Watch, messages},
    rpc::Incoming,
};

/// The managed session's Vilicus authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Role {
    /// A managed worker of this project.
    Worker,
    /// The controller of this project (its name; projects are compared by key).
    Project(String),
    /// The root controller.
    Root,
}

/// What `serve` runs with.
pub struct Options {
    pub role: Role,
    /// This computer's own machine (machine 0), reached with its background part's token.
    pub local: MachineConfig,
    /// The managed session whose live role authorizes calls. An embedding with its own
    /// helper token can also run controller tools without a session.
    pub own_session: Option<Uuid>,
}

/// How long a tool waits for a machine's answer, and for a complete view of the machines.
pub(crate) const ANSWER_WITHIN: Duration = Duration::from_secs(10);
/// How often the members loop brings the machine list up to date.
const SYNC_EVERY: Duration = Duration::from_secs(1);
/// How soon reports are tried again while this computer's background part can't take them.
const RETRY: Duration = Duration::from_secs(1);
const USAGE: &str = "usage: vilicus mcp --project <name> | --worker | --root";

/// `vilicus mcp --worker`, `--project <name>`, or `--root` (`args`: the whole command line):
/// serves a Claude or Codex session over stdio. This computer's machine comes from
/// `helper.toml` (only read) and the own session from `VILICUS_SESSION`.
pub fn main(mut args: Vec<OsString>) -> ExitCode {
    let _logs = vilicus_helper::action_log::init();
    let mut file = vilicus_helper::config::config_file();
    let test_config = args.len() >= 4 && args[args.len() - 2] == "--test-config";
    if test_config {
        file = PathBuf::from(args.pop().unwrap());
        args.pop();
    }
    let role = match role(&args) {
        Ok(role) => role,
        Err(usage) => {
            eprintln!("{usage}");
            return ExitCode::from(2);
        }
    };
    let listen = (vilicus_helper::config::load_options(&file).ok()).and_then(|o| o.listen);
    if test_config
        && !listen
            .as_deref()
            .and_then(|s| s.parse::<std::net::SocketAddr>().ok())
            .is_some_and(|addr| addr.ip().is_loopback() && addr.port() != 0)
    {
        eprintln!("vilicus mcp: the onboarding test helper has no local endpoint");
        return ExitCode::FAILURE;
    }

    let name = vilicus_helper::hostname_or("This PC");
    let own_session = match std::env::var_os("VILICUS_SESSION") {
        Some(id) => match id.to_str().and_then(|id| id.trim().parse().ok()) {
            Some(id) => Some(id),
            None => {
                eprintln!("vilicus mcp: invalid VILICUS_SESSION");
                return ExitCode::from(2);
            }
        },
        None => None,
    };
    if let Some(id) = own_session {
        let credential = std::env::var("VILICUS_MCP_KEY")
            .ok()
            .and_then(|key| key.parse::<Uuid>().ok());
        if credential.map(vilicus_helper::claude::mcp_session_id) != Some(id) {
            eprintln!(
                "vilicus mcp: missing or invalid session credential; relaunch the managed session"
            );
            return ExitCode::from(2);
        }
    }
    // An unbound CLI can answer MCP discovery, but cannot log in to the helper.
    let token = own_session.and_then(|_| vilicus_helper::config::read_token(&file).ok().flatten());
    let options = Options {
        role,
        local: this_computer(listen.as_deref(), token, name),
        own_session,
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("vilicus mcp: can't start: {e}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(serve_with_trace(
        tokio::io::stdin(),
        tokio::io::stdout(),
        options,
        std::env::var_os("VILICUS_DIAGNOSTICS").map(PathBuf::from),
    ));
    // The input has ended: nothing left is waited for.
    runtime.shutdown_background();
    ExitCode::SUCCESS
}

/// This computer's machine, as the window has it (see `machines::local_machine`); without a
/// token (no `helper.toml`, or none in it) at no address at all: no background part would take
/// the login, and every refused try would land in its log.
fn this_computer(listen: Option<&str>, token: Option<String>, name: String) -> MachineConfig {
    let token = token.filter(|t| !t.trim().is_empty());
    let known = token.is_some();
    let mut local = local_machine(listen, token.unwrap_or_default(), name);
    if !known {
        local.address.clear();
    }
    local
}

/// The role on the command line `args` (`vilicus mcp ...`).
fn role(args: &[OsString]) -> Result<Role, String> {
    let rest: Option<Vec<&str>> = args.iter().skip(2).map(|a| a.to_str()).collect();
    match rest.as_deref() {
        Some(["--root"]) => Ok(Role::Root),
        Some(["--worker"]) => Ok(Role::Worker),
        Some(["--project", name]) if !name.trim().is_empty() => {
            Ok(Role::Project(name.trim().to_owned()))
        }
        _ => Err(USAGE.to_owned()),
    }
}

/// Answers the JSON-RPC lines of `input` on `output` until `input` closes. Each tool call runs
/// in a task of its own; one writer writes every answer.
pub async fn serve<R, W>(input: R, output: W, options: Options)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send,
{
    serve_with_trace(input, output, options, None).await;
}

/// Serve with reporter events in the same diagnostics directory as the local helper.
pub async fn serve_with_trace<R, W>(input: R, output: W, options: Options, trace: Option<PathBuf>)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send,
{
    let server = Arc::new(Server::new(options));
    let members = tokio::spawn(keep_machines(Arc::downgrade(&server)));
    // A project controller's reports, typed into its own session.
    let reporting = match (&server.role, server.own_session) {
        (Role::Project(project), Some(own)) => Some(tokio::spawn(keep_reporting(
            Arc::downgrade(&server),
            server.wake.clone(),
            project.clone(),
            own,
            trace,
        ))),
        _ => None,
    };
    // Reserve room for each answer before dispatch. Slow readers bound both the number
    // of concurrent helper operations and the number of completed answers kept in memory.
    let (answers, queue) = mpsc::channel(8);
    let mut calls = JoinSet::new();
    let reading = async {
        let mut input = BufReader::new(input);
        let mut line = Vec::new();
        while rpc::read_line(&mut input, &mut line).await {
            let text = String::from_utf8_lossy(&line);
            let text = text.trim();
            if text.is_empty() {
                continue;
            }
            let Ok(reply) = answers.clone().reserve_owned().await else {
                break;
            };
            while calls.try_join_next().is_some() {}
            on_line(&server, text, reply, &mut calls);
        }
    };
    tokio::select! {
        () = reading => {}
        // The output is gone: nobody reads the answers any more.
        () = rpc::write_lines(output, queue) => {}
    }
    members.abort();
    if let Some(reporting) = reporting {
        reporting.abort();
    }
    calls.abort_all();
}

/// Answers one line, or starts the tool call it asks for.
fn on_line(
    server: &Arc<Server>,
    line: &str,
    reply: mpsc::OwnedPermit<String>,
    calls: &mut JoinSet<()>,
) {
    let say = move |line: String| {
        reply.send(line);
    };
    let (id, method, params) = match rpc::parse(line) {
        Incoming::Ignored => return,
        Incoming::Invalid(error) => return say(error),
        Incoming::Request { id, method, params } => (id, method, params),
    };
    match method.as_str() {
        "initialize" => {
            let mut result = rpc::initialized(&params);
            result["instructions"] = json!(match &server.role {
                Role::Worker =>
                    "Use read_diagnostics for hook or status problems. Use get_project for shared project context. Use start_session to delegate a task, list_sessions and read_session to follow your direct children, send to prompt them, and tell_controller to coordinate with the project controller.",
                Role::Project(_) =>
                    "Use read_diagnostics on the affected worker and on yourself for missing status or reports. Use get_project for the project description. Use list_sessions, start_session and send to coordinate project workers. Use list_schedules and create_schedule for persistent recurring prompts, set_task_repeat for worker repeats and tell_root to reach the root controller.",
                Role::Root =>
                    "Use read_machine_logs to investigate slow or failed actions on a machine and read_diagnostics for session status or controller reporting problems. Route confirmed Vilicus defects to the project containing its source for a tested fix. Use list_projects for project descriptions. Use list_schedules, create_schedule, update_schedule, delete_schedule and run_schedule on your own controller or specify a project. Coordinate each project's work through tell_controller.",
            });
            say(rpc::answer(&id, result));
        }
        "ping" => say(rpc::answer(&id, json!({}))),
        "tools/list" => say(rpc::answer(
            &id,
            json!({"tools": tools::list(&server.role)}),
        )),
        "tools/call" => {
            let Some(name) = params["name"].as_str().map(str::to_owned) else {
                vilicus_helper::action_log::Action::start(
                    vilicus_protocol::ActionSource::Mcp,
                    "tools.call",
                )
                .finish("invalid");
                let why = "Invalid params: the tool's name is missing";
                return say(rpc::error(&id, rpc::INVALID_PARAMS, why));
            };
            if !tools::has(&server.role, &name) {
                vilicus_helper::action_log::Action::start(
                    vilicus_protocol::ActionSource::Mcp,
                    "tools.call",
                )
                .finish("unknown_tool");
                let why = format!("Unknown tool: {name}");
                return say(rpc::error(&id, rpc::INVALID_PARAMS, &why));
            }
            let args = match params.get("arguments") {
                None | Some(Value::Null) => json!({}),
                Some(args) => args.clone(),
            };
            let server = server.clone();
            calls.spawn(async move {
                let timing = vilicus_helper::action_log::Action::start(
                    vilicus_protocol::ActionSource::Mcp,
                    &name,
                );
                let call = std::panic::AssertUnwindSafe(tools::call(&server, &name, &args));
                let line = match call.catch_unwind().await {
                    Ok(result) => {
                        timing.finish(if result.is_error { "error" } else { "ok" });
                        rpc::answer(&id, result.into_json())
                    }
                    Err(_) => {
                        timing.finish("panic");
                        rpc::error(&id, rpc::INTERNAL_ERROR, "The tool failed")
                    }
                };
                say(line);
            });
        }
        _ => say(rpc::error(
            &id,
            rpc::METHOD_NOT_FOUND,
            &format!("Method not found: {method}"),
        )),
    }
}

/// Every second: the machine list the network asks for (see [`Server::sync`]), until the
/// server is gone.
async fn keep_machines(server: Weak<Server>) {
    let mut every = tokio::time::interval(SYNC_EVERY);
    every.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        let Some(server) = server.upgrade() else {
            return;
        };
        server.sync();
    }
}

/// Whether reports may go to the controller now, as this computer (machine 0) says.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Gate {
    Open,
    WrongRole,
    /// The controllers are paused: what changes meanwhile is dropped.
    Paused,
    /// Not known (this computer's background part is away, or hasn't told the pause yet): what
    /// changes waits.
    Away,
}

fn gate_of(s: &MachineState) -> Gate {
    let connected = matches!(s.conn, ConnState::Connected { .. });
    if !(connected && s.supports_controllers() && s.controllers_known) {
        Gate::Away
    } else if s.paused {
        Gate::Paused
    } else {
        Gate::Open
    }
}

fn controller_gate(helper: Gate, controller_matches: Option<bool>) -> Gate {
    match (helper, controller_matches) {
        (Gate::Open, None) => Gate::Away,
        (Gate::Open | Gate::Paused, Some(false)) => Gate::WrongRole,
        _ => helper,
    }
}

fn reporter_trace(dir: Option<&Path>, own: Uuid, stage: &'static str) {
    if let Some(dir) = dir {
        vilicus_helper::diagnostics::record(dir, own, stage, None, None);
    }
}

/// Reports to the controller of `project`, whose own session is `own` (on this computer), until
/// the server is gone. After each change the client sees, what changed for the project's
/// workers gathers ([`Watch::look`]; the first complete view is the baseline). The first new
/// report opens a [`reports::GATHER`] window; when it closes, what gathered goes to machine 0
/// as one message from Vilicus (more only past the helper's size limit; an `ended` that may be a
/// `/clear` waits a little longer, see [`Watch::take`]). Nothing is sent while the controllers
/// are paused, and what changes meanwhile is dropped; while the pause isn't known, it waits.
async fn keep_reporting(
    server: Weak<Server>,
    wake: Arc<Notify>,
    project: String,
    own: Uuid,
    trace: Option<PathBuf>,
) {
    let mut previous_gate = None;
    let mut watch = Watch::default();
    loop {
        let notified = wake.notified();
        tokio::pin!(notified);
        // Registered before looking, so no change falls in between.
        notified.as_mut().enable();
        {
            let Some(server) = server.upgrade() else {
                return;
            };
            let client = server.sync();
            let gate = {
                let local = client.lock(0);
                controller_gate(
                    gate_of(&local),
                    local
                        .sessions
                        .iter()
                        .find(|s| s.id == own)
                        .map(|s| tools::project_controller(s, &project)),
                )
            };
            let now = Instant::now();
            if gate == Gate::WrongRole {
                watch = Watch::default();
            } else {
                let views: Vec<View> = (0..client.machine_count())
                    .map(|m| View::of(m, &client.lock(m)))
                    .collect();
                let pending = watch.due().is_some();
                let sources = watch.look(&project, Some(own), &views, now);
                if gate == Gate::Open {
                    if let Some(dir) = trace.as_deref() {
                        for worker in sources {
                            vilicus_helper::diagnostics::report_observed(dir, own, worker);
                        }
                    }
                    if !pending && watch.due().is_some() {
                        reporter_trace(trace.as_deref(), own, "report_batch_gathered");
                    }
                }
            }
            if previous_gate != Some(gate) {
                reporter_trace(
                    trace.as_deref(),
                    own,
                    match gate {
                        Gate::Open => "reporting_ready",
                        Gate::Away => "reporting_waiting_for_helper_or_session",
                        Gate::Paused => "reporting_paused",
                        Gate::WrongRole => "reporting_role_mismatch",
                    },
                );
                previous_gate = Some(gate);
            }
            if gate == Gate::Paused {
                watch.drop_gathered();
            } else if gate == Gate::Open {
                let lines = watch.take(now);
                if !lines.is_empty() {
                    report(
                        &server,
                        &client,
                        &project,
                        own,
                        &messages(&lines),
                        trace.as_deref(),
                    )
                    .await;
                }
            }
        }
        let now = Instant::now();
        // Overdue only while this computer's background part can't take the reports.
        let wake_at = (watch.due()).map(|at| if at <= now { now + RETRY } else { at });
        match wake_at {
            Some(at) => {
                let _ = timeout_at(at, notified).await;
            }
            None => notified.await,
        }
    }
}

/// Queues `messages` from Vilicus for session `own` on this computer. A refused or late one is
/// dropped, with a line on stderr (Claude Code's log of this server; stdout carries only
/// JSON-RPC): what changed is still in the project's lists and feed, where the controller
/// catches up.
async fn report(
    server: &Server,
    client: &Client,
    project: &str,
    own: Uuid,
    messages: &[String],
    trace: Option<&Path>,
) {
    for text in messages {
        let request = client.queue_message(0, own, MessageFrom::Vilicus, text);
        let (stage, why) = match server.outcome(client, 0, request).await {
            Ok(Outcome::Done) => {
                reporter_trace(trace, own, "report_queued");
                continue;
            }
            Ok(Outcome::Failed(why)) => ("report_queue_refused", why),
            Err(why) => ("report_queue_unconfirmed", why),
            Ok(_) => (
                "report_queue_unexpected_response",
                "Unexpected helper response".into(),
            ),
        };
        reporter_trace(trace, own, stage);
        eprintln!("vilicus mcp: a report for the {project} controller wasn't queued: {why}");
    }
}

/// The tool server's state: the controller it serves, and the client that reaches the machines.
pub(crate) struct Server {
    pub(crate) role: Role,
    pub(crate) own_session: Option<Uuid>,
    /// Notified after every change the client sees, on any machine.
    wake: Arc<Notify>,
    machines: Mutex<Machines>,
    /// One screen read at a time (attach, read, detach).
    pub(crate) screen_reads: tokio::sync::Mutex<()>,
}

/// The client, and the list it runs (kept as the window keeps its own).
struct Machines {
    client: Arc<Client>,
    list: MachineList,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn new_client(machines: Vec<MachineConfig>, wake: &Arc<Notify>) -> Client {
    let wake = wake.clone();
    Client::new(machines, Arc::new(move || wake.notify_waiters()))
}

/// Whether the client's view of a machine is complete: it is offline, or connected and its
/// greeting is in (the controllers' state comes last, from helpers that have them).
pub(crate) fn settled(s: &MachineState) -> bool {
    match s.conn {
        ConnState::Connecting => false,
        ConnState::Offline { .. } => true,
        ConnState::Connected { .. } => !s.supports_controllers() || s.controllers_known,
    }
}

/// What a tool says when machine `name` gives no answer within [`ANSWER_WITHIN`].
pub(crate) fn late(name: &str) -> String {
    format!("{name} didn't answer in time")
}

impl Server {
    fn new(options: Options) -> Server {
        let Options {
            role,
            local,
            own_session,
        } = options;
        let wake = Arc::new(Notify::new());
        // This computer and the members its background part names (no extras).
        let list = MachineList::new(local, Vec::new());
        let client = new_client(list.desired(), &wake);
        Server {
            role,
            own_session,
            wake,
            machines: Mutex::new(Machines {
                client: Arc::new(client),
                list,
            }),
            screen_reads: tokio::sync::Mutex::new(()),
        }
    }

    /// Makes the client's list the one the network asks for, as the window does (see
    /// [`MachineList::sync`]): renames and moved addresses are applied to the machines as they
    /// are, members that came or went get a new client. The client as it is now.
    pub(crate) fn sync(&self) -> Arc<Client> {
        let mut guard = lock(&self.machines);
        let ms = &mut *guard;
        if let Some(desired) = ms.list.sync(&ms.client) {
            // Calls still waiting on the old client finish with it.
            ms.client = Arc::new(new_client(desired, &self.wake));
        }
        ms.client.clone()
    }

    /// The client, once its view of every machine is complete (each connected one has sent its
    /// greeting, the others are offline) and its list is the one the network asks for; as it
    /// is after [`ANSWER_WITHIN`] at the latest.
    pub(crate) async fn view(&self) -> Arc<Client> {
        let deadline = Instant::now() + ANSWER_WITHIN;
        loop {
            let notified = self.wake.notified();
            tokio::pin!(notified);
            // Registered before looking, so no change falls in between.
            notified.as_mut().enable();
            let client = self.sync();
            if (0..client.machine_count()).all(|m| settled(&client.lock(m))) {
                return client;
            }
            if timeout_at(deadline, notified).await.is_err() {
                return client;
            }
        }
    }

    /// What `check` finds, looked for again after each change the client sees, until
    /// `deadline` (then one last look).
    pub(crate) async fn until<T>(
        &self,
        deadline: Instant,
        mut check: impl FnMut() -> Option<T>,
    ) -> Option<T> {
        loop {
            let notified = self.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(found) = check() {
                return Some(found);
            }
            if timeout_at(deadline, notified).await.is_err() {
                return check();
            }
        }
    }

    /// Machine `m`'s answer to `request`; `<machine> didn't answer in time` after
    /// [`ANSWER_WITHIN`].
    pub(crate) async fn outcome(
        &self,
        client: &Client,
        m: usize,
        request: RequestId,
    ) -> Result<Outcome, String> {
        let deadline = Instant::now() + ANSWER_WITHIN;
        let answer = self
            .until(deadline, || client.take_outcome(m, request))
            .await;
        answer.ok_or_else(|| late(&client.lock(m).config.name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &[&str]) -> Vec<OsString> {
        line.iter().map(OsString::from).collect()
    }

    #[test]
    fn the_command_line_names_a_project_or_the_root() {
        assert_eq!(
            role(&args(&["vilicus", "mcp", "--project", "Acme"])),
            Ok(Role::Project("Acme".into()))
        );
        assert_eq!(
            role(&args(&["vilicus.exe", "mcp", "--root"])),
            Ok(Role::Root)
        );
        for wrong in [
            &["vilicus", "mcp"][..],
            &["vilicus", "mcp", "--project"],
            &["vilicus", "mcp", "--project", " "],
            &["vilicus", "mcp", "--root", "--project", "Acme"],
            &["vilicus", "mcp", "--other"],
        ] {
            assert_eq!(role(&args(wrong)), Err(USAGE.to_owned()), "{wrong:?}");
        }
    }

    #[test]
    fn an_unavailable_controller_holds_reports_until_it_is_known() {
        assert!(controller_gate(Gate::Open, None) == Gate::Away);
        assert!(controller_gate(Gate::Away, Some(false)) == Gate::Away);
        assert!(controller_gate(Gate::Paused, None) == Gate::Paused);
        assert!(controller_gate(Gate::Paused, Some(false)) == Gate::WrongRole);
        assert!(controller_gate(Gate::Open, Some(false)) == Gate::WrongRole);
        assert!(controller_gate(Gate::Open, Some(true)) == Gate::Open);
    }

    #[test]
    fn without_a_token_this_computer_is_at_no_address() {
        let local = this_computer(Some("0.0.0.0:7000"), Some("abc".into()), "ROG".into());
        assert_eq!(local.address, "127.0.0.1:7000");
        assert_eq!(local.token, "abc");
        assert_eq!(local.name, "ROG");
        for token in [None, Some(String::new()), Some("  ".into())] {
            let local = this_computer(None, token.clone(), "ROG".into());
            assert_eq!(local.address, "", "{token:?}");
            assert!(local.addresses.is_empty() && local.relay.is_none());
        }
    }
}
