//! The hook channel: how Claude Code's hook events reach the background part.
//!
//! Claude Code runs `vilicus hook` for each hook event, with the event JSON on stdin and the
//! session's `VILICUS_SESSION`, `VILICUS_HOOKS` (the pipe) and `VILICUS_SPOOL` (a folder) in its
//! environment. [`run_hook`] hands the event to [`serve`] over the per-user pipe, or, when
//! nobody answers in time (or the answer says the frame wasn't taken), drops it into the spool
//! folder for [`take_spool`] to pick up later.
//! It never fails, never prints and returns within its deadline: a hook must not hold Claude
//! Code up.

use std::{
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use vilicus_protocol::Uuid;
#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{CloseHandle, FILETIME, INVALID_HANDLE_VALUE},
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
        Threading::{
            GetCurrentProcessId, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        },
    },
};

use crate::{channel, log};

/// The hook frame version this build speaks.
pub const HOOK_VERSION: u32 = 1;

/// At most this much of an event is read from stdin.
const MAX_STDIN: u64 = 8 * 1024 * 1024;

/// How long [`serve`] waits for a client's frame.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// One hook run's event, as sent to the background part.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HookFrame {
    pub version: u32,
    /// A new id for each hook run.
    pub frame: Uuid,
    pub session: Uuid,
    /// The hook's parent process (Claude Code), 0 when unknown.
    pub pid: u32,
    /// That process's creation time as a FILETIME, 0 when unknown.
    pub created: u64,
    /// The hook event with unneeded tool inputs and outputs omitted.
    pub event: serde_json::Value,
}

/// The background part's answer once it holds the frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HookAck {
    pub ok: bool,
}

/// What a hook process learns from its environment.
#[derive(Debug, Clone, Default)]
pub struct HookEnv {
    pub session: Option<String>,
    pub pipe: Option<String>,
    pub spool: Option<PathBuf>,
    pub diagnostics: Option<PathBuf>,
}

impl HookEnv {
    fn trace(&self, stage: &'static str, frame: Option<&HookFrame>) {
        if let (Some(dir), Some(id)) = (
            &self.diagnostics,
            self.session.as_deref().and_then(|s| s.parse().ok()),
        ) {
            crate::diagnostics::record(dir, id, stage, frame, None);
        }
    }

    /// Reads `VILICUS_SESSION`, `VILICUS_HOOKS` and `VILICUS_SPOOL`.
    pub fn from_env() -> HookEnv {
        HookEnv {
            session: std::env::var("VILICUS_SESSION").ok(),
            pipe: std::env::var("VILICUS_HOOKS").ok(),
            spool: std::env::var_os("VILICUS_SPOOL").map(PathBuf::from),
            diagnostics: std::env::var_os("VILICUS_DIAGNOSTICS").map(PathBuf::from),
        }
    }
}

/// Hands one hook event to the background part, or spools it. Never panics, never prints and
/// returns within `deadline`. Does nothing without a session id or when stdin is not a JSON
/// object.
pub fn run_hook(stdin: impl Read + Send + 'static, env: HookEnv, deadline: Duration) {
    forward(stdin, env, deadline, None);
}

/// Codex may dispatch a command hook through a shell or a subordinate app-server. Resolve
/// the foreground CLI underneath the known session shell. An ordinary Codex invocation
/// inherits neither the provider marker nor a session shell.
pub fn run_codex_hook(stdin: impl Read + Send + 'static, env: HookEnv) -> serde_json::Value {
    let neutral = serde_json::json!({});
    if std::env::var("VILICUS_PROVIDER").as_deref() != Ok("codex") {
        return neutral;
    }
    let Some(shell) = std::env::var("VILICUS_CODEX_SHELL")
        .ok()
        .and_then(|s| s.parse().ok())
    else {
        env.trace("codex_shell_missing", None);
        return neutral;
    };
    forward(stdin, env, Duration::from_secs(1), Some(shell)).unwrap_or(neutral)
}

/// The Codex CLI below `shell`, found from the shell down. Codex runs its hooks through
/// PowerShell, which doesn't wait for a windowed program: it can be gone before its hook looks,
/// and then nothing leads from the hook up to Codex.
fn cli_below(shell: u32) -> Option<(u32, u64)> {
    let created = process_created(shell)?;
    // A later process with the shell's id is another one.
    if created > process_created(std::process::id())? {
        return None;
    }
    codex_process((shell, created))
}

fn forward(
    stdin: impl Read + Send + 'static,
    env: HookEnv,
    deadline: Duration,
    codex_shell: Option<u32>,
) -> Option<serde_json::Value> {
    let start = Instant::now();
    let session = env.session.as_deref()?.parse::<Uuid>().ok()?;
    let mut event = match read_event(stdin, deadline.mul_f64(0.6)) {
        Ok(event) => event,
        Err(reason) => {
            env.trace(reason, None);
            return None;
        }
    };
    let mut response = None;
    let (pid, created) = if let Some(shell) = codex_shell {
        let found = ancestor_process(Some(shell)).or_else(|| cli_below(shell));
        let process = found.or_else(|| {
            env.trace("codex_process_unresolved", None);
            None
        })?;
        // PostToolUse can contain entire file contents or command output. Only the
        // invocation and turn identifiers are needed to resolve the matching approval.
        if let Some(fields) = event.as_object_mut() {
            fields.remove("tool_response");
            if let Some(input) = fields.remove("tool_input")
                && let Some(reason) = input.get("description").and_then(|reason| reason.as_str())
            {
                fields.insert(
                    "tool_input".into(),
                    serde_json::json!({"description": crate::claude::collapse(reason, 200)}),
                );
            }
        }
        event["vilicus_codex_hook"] = true.into();
        if event["hook_event_name"] == "SessionStart" {
            // A start spooled during helper downtime may arrive after the next root's
            // live start. Compare hook creation times within this foreground CLI.
            event["vilicus_hook_created"] = process_created(std::process::id())
                .or_else(|| {
                    env.trace("hook_creation_time_unavailable", None);
                    None
                })?
                .into();
        }
        if event["hook_event_name"] == "SessionStart"
            && let Some(spool) = &env.spool
            && let Some(context) = crate::controllers::codex_context(spool, session)
        {
            response = Some(serde_json::json!({"hookSpecificOutput": {
                "hookEventName":"SessionStart", "additionalContext":context
            }}));
        }
        process
    } else {
        if event["hook_event_name"] == "PostToolBatch" {
            // Never send or spool the batch's tool inputs and results.
            event.as_object_mut()?.retain(|key, _| {
                matches!(key.as_str(), "hook_event_name" | "session_id" | "agent_id")
            });
        } else {
            event.as_object_mut()?.remove("vilicus_codex_hook");
        }
        parent_process()
    };
    let frame = HookFrame {
        version: HOOK_VERSION,
        frame: Uuid::new_v4(),
        session,
        pid,
        created,
        event,
    };
    let left = deadline.saturating_sub(start.elapsed());
    if let Some(pipe) = env.pipe.clone()
        && send(pipe, frame.clone(), left)
    {
        return response;
    }
    if let Some(dir) = &env.spool {
        let stage = if spool(dir, &frame).is_ok() {
            "hook_spooled"
        } else {
            "spool_write_failed"
        };
        env.trace(stage, Some(&frame));
    } else {
        env.trace("no_pipe_ack_or_spool", Some(&frame));
    }
    response
}

/// Reads stdin on a thread of its own: a stdin that never closes costs only `limit`.
fn read_event(
    stdin: impl Read + Send + 'static,
    limit: Duration,
) -> Result<serde_json::Value, &'static str> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let read = stdin.take(MAX_STDIN + 1).read_to_end(&mut bytes);
        let _ = tx.send(read.ok().map(|_| bytes));
    });
    let bytes = rx
        .recv_timeout(limit)
        .map_err(|_| "hook_input_timeout")?
        .ok_or("hook_input_read_failed")?;
    if bytes.len() as u64 > MAX_STDIN {
        return Err("hook_input_too_large");
    }
    serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .filter(serde_json::Value::is_object)
        .ok_or("invalid_hook_json")
}

/// Sends `frame` over the pipe and waits for the ack, all within `limit`. Runs on a thread of
/// its own with its own runtime, so it works wherever it is called from.
fn send(pipe: String, frame: HookFrame, limit: Duration) -> bool {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let acked = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .is_ok_and(|rt| {
                rt.block_on(async {
                    tokio::time::timeout(limit, exchange(&pipe, &frame))
                        .await
                        .is_ok_and(|r| r.is_ok_and(|ok| ok))
                })
            });
        let _ = tx.send(acked);
    });
    rx.recv_timeout(limit).unwrap_or(false)
}

async fn exchange(pipe: &str, frame: &HookFrame) -> io::Result<bool> {
    let mut client = channel::connect(pipe).await?;
    // Prompts, replies and paths go only to this user's background part: another user may
    // have taken the name while it restarts. Refused, the frame is spooled.
    server_trusted(channel::server_is_same_user(&client))?;
    channel::write_frame(&mut client, frame).await?;
    let ack: Option<HookAck> = channel::read_frame(&mut client).await?;
    Ok(ack.is_some_and(|a| a.ok))
}

/// Whether a frame may go to the pipe's server, from `same_user` (whether it runs as this
/// user): only when it surely does.
fn server_trusted(same_user: io::Result<bool>) -> io::Result<()> {
    match same_user {
        Ok(true) => Ok(()),
        Ok(false) => Err(io::Error::other(
            "the hook pipe's server runs as another user",
        )),
        Err(e) => Err(io::Error::other(format!(
            "can't check the user of the hook pipe's server: {e}"
        ))),
    }
}

/// The creation time of process `pid` as a FILETIME, `None` when it can't be opened.
#[cfg(windows)]
pub fn process_created(pid: u32) -> Option<u64> {
    // SAFETY: plain call; a null handle is checked below.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return None;
    }
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: `process` is a valid handle and the four out pointers are valid.
    let ok = unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) };
    // SAFETY: the handle was opened above and is closed once.
    unsafe { CloseHandle(process) };
    (ok != 0).then(|| (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

/// This process's parent (for `vilicus hook` that is `claude.exe`) and its creation time;
/// `(0, 0)` when either can't be found.
pub fn parent_process() -> (u32, u64) {
    ancestor_process(None).unwrap_or_default()
}

/// Calls the visitor until the Windows process snapshot ends or it returns false.
#[cfg(windows)]
pub(crate) fn visit_processes(mut visit: impl FnMut(&PROCESSENTRY32W) -> bool) -> Option<()> {
    // SAFETY: the snapshot handle is checked and closed below.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
        return None;
    }
    // SAFETY: zero is a valid initial value, and the API requires dwSize before first use.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    let mut more = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
    while more && visit(&entry) {
        // SAFETY: the snapshot is open and entry has room for the result.
        more = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
    }
    unsafe { CloseHandle(snapshot) };
    Some(())
}

#[cfg(windows)]
#[derive(Clone, Copy, PartialEq)]
enum Executable {
    Codex,
    Node,
    Other,
}

#[cfg(windows)]
fn process_tree() -> Option<std::collections::HashMap<u32, (u32, Executable)>> {
    let mut tree = std::collections::HashMap::new();
    visit_processes(|entry| {
        let end = entry
            .szExeFile
            .iter()
            .position(|c| *c == 0)
            .unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
        let exe = if name.eq_ignore_ascii_case("codex.exe") {
            Executable::Codex
        } else if name.eq_ignore_ascii_case("node.exe") {
            Executable::Node
        } else {
            Executable::Other
        };
        tree.insert(entry.th32ProcessID, (entry.th32ParentProcessID, exe));
        true
    })?;
    Some(tree)
}

#[cfg(windows)]
fn ancestor_process(shell: Option<u32>) -> Option<(u32, u64)> {
    // SAFETY: this call takes no arguments.
    let own = unsafe { GetCurrentProcessId() };
    let Some(shell) = shell else {
        let mut parent = None;
        visit_processes(|entry| {
            if entry.th32ProcessID == own {
                parent = Some(entry.th32ParentProcessID);
                false
            } else {
                true
            }
        })?;
        let parent = parent?;
        return Some((parent, process_created(parent)?));
    };
    let mut parents = process_tree()?;
    let mut child_created = process_created(own)?;
    let mut pid = own;
    let mut cli = None;
    // Removing each entry bounds traversal even if a recycled PID creates a cycle.
    while let Some((parent, _)) = parents.remove(&pid) {
        let created = process_created(parent)?;
        if created > child_created {
            return None;
        }
        if parent == shell {
            return cli;
        }
        if parents.get(&parent)?.1 == Executable::Codex {
            cli = Some((parent, created));
        }
        pid = parent;
        child_created = created;
    }
    None
}

/// Finds the one native Codex CLI launched by Vilicus's dedicated PowerShell, directly
/// or through the npm launcher (node.exe). Creation times protect against recycled PIDs.
#[cfg(windows)]
pub(crate) fn codex_process((shell, shell_created): (u32, u64)) -> Option<(u32, u64)> {
    let tree = process_tree()?;
    if !crate::claude::process_running(shell, shell_created) {
        return None;
    }
    let mut candidates = tree.iter().filter_map(|(&pid, &(parent, exe))| {
        if exe != Executable::Codex {
            return None;
        }
        let created = process_created(pid)?;
        if parent != shell {
            if tree.get(&parent) != Some(&(shell, Executable::Node)) {
                return None;
            }
            let node_created = process_created(parent)?;
            if node_created < shell_created || node_created > created {
                return None;
            }
        }
        (created >= shell_created && crate::claude::process_running(pid, created))
            .then_some((pid, created))
    });
    let first = candidates.next()?;
    candidates.next().is_none().then_some(first)
}

/// Writes `frame` into `dir` as `<unix ms, 13 digits>-<frame id>.json`: to a `.tmp` file first,
/// then renamed, so a reader never sees half a frame.
pub fn spool(dir: &Path, frame: &HookFrame) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let name = format!("{ms:013}-{}", frame.frame);
    let json = serde_json::to_string(frame).map_err(io::Error::other)?;
    crate::config::write_atomic(&dir.join(format!("{name}.json")), &json)
}

/// The spooled frames in file-name order (so, oldest first); each file is deleted once read.
/// A file that can't be read or isn't a frame is deleted and logged.
pub fn take_spool(dir: &Path) -> Vec<HookFrame> {
    spooled_frames(dir).collect()
}

/// Replay in order while holding only one decoded payload at a time.
pub(crate) fn spooled_frames(dir: &Path) -> impl Iterator<Item = HookFrame> + use<> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    files.sort();
    files.into_iter().filter_map(|path| {
        let frame = read_spooled(&path).inspect_err(|e| {
            log::line(format!(
                "dropped an unreadable hook spool file {}: {}",
                path.display(),
                e.kind()
            ))
        });
        let _ = std::fs::remove_file(&path);
        frame.ok()
    })
}

fn read_spooled(path: &Path) -> io::Result<HookFrame> {
    if !std::fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    let limit = channel::MAX_FRAME as u64;
    if !meta.is_file() || meta.len() > limit {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() > channel::MAX_FRAME {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    serde_json::from_slice(&bytes).map_err(|_| io::ErrorKind::InvalidData.into())
}

/// What [`serve`] hands each frame to: true once the frame is taken. False (nothing could take
/// it, e.g. while the background part stops) is acknowledged as not ok, and the hook spools
/// the frame, so it is never lost.
pub type OnFrame = Arc<dyn Fn(HookFrame) -> bool + Send + Sync>;

/// Accepts hook connections on `name` forever: one frame each, handed to `on_frame` and then
/// acknowledged with its answer. Other users' connections are refused. Never returns: while
/// the pipe can't be created (another background part still holds it, as during a restart)
/// it is tried again, after 1 s, then twice as long each time up to 30 s, and that is logged
/// once per streak of failures. Meanwhile hooks spool.
#[cfg(windows)]
pub async fn serve(name: String, on_frame: OnFrame) {
    let mut server = create_server(&name, true).await;
    loop {
        if let Err(e) = server.connect().await {
            log::line(format!("hook pipe: accepting failed: {e}"));
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        }
        let next = create_server(&name, false).await;
        let connected = std::mem::replace(&mut server, next);
        let on_frame = on_frame.clone();
        tokio::spawn(async move {
            if let Err(e) = handle(connected, on_frame).await {
                log::line(format!("hook pipe: {e}"));
            }
        });
    }
}

/// The first wait before the pipe is created again, and the longest.
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);

/// A server end of `name` (see [`channel::create_server`]), tried until it can be made.
#[cfg(windows)]
async fn create_server(name: &str, first: bool) -> channel::Server {
    let mut wait = RETRY_FIRST;
    let mut failing = false;
    loop {
        match channel::create_server(name, first) {
            Ok(server) => {
                if failing {
                    log::line("serving the hook pipe again");
                }
                return server;
            }
            Err(e) => {
                if !failing {
                    log::line(format!(
                        "can't serve the hook pipe: {e}; trying again (hooks spool meanwhile)"
                    ));
                    failing = true;
                }
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(RETRY_MAX);
            }
        }
    }
}

#[cfg(unix)]
pub async fn serve(name: String, on_frame: OnFrame) {
    let mut wait = RETRY_FIRST;
    let listener = loop {
        match channel::listen(&name) {
            Ok(listener) => break listener,
            Err(e) => log::line(format!("can't serve the hook socket: {e}")),
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(RETRY_MAX);
    };
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let on_frame = on_frame.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle(stream, on_frame).await {
                        log::line(format!("hook socket: {e}"));
                    }
                });
            }
            Err(e) => {
                log::line(format!("hook socket: accepting failed: {e}"));
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
}

async fn handle(mut pipe: channel::Server, on_frame: OnFrame) -> io::Result<()> {
    if !channel::client_is_same_user(&pipe)? {
        return Err(io::Error::other("refused a hook client of another user"));
    }
    let frame = tokio::time::timeout(READ_TIMEOUT, channel::read_frame::<_, HookFrame>(&mut pipe))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no hook frame"))??;
    let Some(frame) = frame else {
        return Ok(());
    };
    let ok = on_frame(frame);
    channel::write_frame(&mut pipe, &HookAck { ok }).await
}

#[cfg(unix)]
pub fn process_created(pid: u32) -> Option<u64> {
    crate::unix::process(pid).map(|process| process.started)
}

#[cfg(unix)]
fn ancestor_process(shell: Option<u32>) -> Option<(u32, u64)> {
    let mut pid = std::process::id();
    let mut process = crate::unix::process(pid)?;
    let mut cli = None;
    while process.parent != 0 && process.parent != pid {
        pid = process.parent;
        let parent = crate::unix::process(pid)?;
        if parent.started > process.started {
            return None;
        }
        if shell.is_none() {
            return Some((pid, parent.started));
        }
        if Some(pid) == shell {
            return cli;
        }
        if is_codex(pid) {
            cli = Some((pid, parent.started));
        }
        process = parent;
    }
    None
}

#[cfg(unix)]
fn is_codex(pid: u32) -> bool {
    runs(pid, "codex")
}

#[cfg(unix)]
fn runs(pid: u32, name: &str) -> bool {
    crate::unix::process_exe(pid).is_some_and(|exe| is_program(&exe, name))
}

/// Whether `exe`, a `/proc/<pid>/exe` link, is program `name`, also when its file was replaced
/// since the process started.
#[cfg(any(unix, test))]
fn is_program(exe: &Path, name: &str) -> bool {
    let file = exe.file_name().and_then(|file| file.to_str());
    file.is_some_and(|file| file.strip_suffix(" (deleted)").unwrap_or(file) == name)
}

/// The Codex CLI that `shell` started, directly or through the npm launcher (node), which stays
/// its parent unless node can replace itself with it. The hooks report the CLI's own process.
#[cfg(any(unix, test))]
fn below_launcher<P: Copy>(
    shell: P,
    only_child: impl Fn(P) -> Option<P>,
    is_node: impl Fn(P) -> bool,
) -> Option<P> {
    let child = only_child(shell)?;
    if is_node(child) {
        only_child(child)
    } else {
        Some(child)
    }
}

#[cfg(unix)]
pub(crate) fn codex_process(shell: (u32, u64)) -> Option<(u32, u64)> {
    below_launcher(shell, only_child, |(pid, _)| runs(pid, "node"))
}

/// The one process that process `shell`, started at `started`, is the parent of.
#[cfg(unix)]
fn only_child((shell, started): (u32, u64)) -> Option<(u32, u64)> {
    if !crate::claude::process_running(shell, started) {
        return None;
    }
    let children = crate::unix::child_pids(shell)?;
    let mut candidates = children.into_iter().filter_map(|pid| {
        let process = crate::unix::process(pid)?;
        if process.parent != shell
            || process.started < started
            || matches!(process.state, b'Z' | b'X')
        {
            return None;
        }
        Some((pid, process.started))
    });
    let candidate = candidates.next()?;
    candidates.next().is_none().then_some(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(n: u32) -> HookFrame {
        HookFrame {
            version: HOOK_VERSION,
            frame: Uuid::new_v4(),
            session: Uuid::new_v4(),
            pid: n,
            created: 133_000_000_000_000_000,
            event: serde_json::json!({"hook_event_name": "Stop", "n": n}),
        }
    }

    #[tokio::test]
    async fn frames_round_trip() {
        let (mut a, mut b) = tokio::io::duplex(64 * 1024);
        let sent = frame(7);
        channel::write_frame(&mut a, &sent).await.unwrap();
        let got: Option<HookFrame> = channel::read_frame(&mut b).await.unwrap();
        assert_eq!(got, Some(sent));
    }

    #[test]
    fn a_replaced_program_keeps_its_name() {
        let is = |exe: &str| is_program(Path::new(exe), "codex");
        assert!(is("/opt/codex/bin/codex"));
        // What Linux shows once an upgrade replaced the file of a running process.
        assert!(is("/opt/codex/bin/codex (deleted)"));
        assert!(!is("/opt/codex/bin/codex-helper"));
        assert!(!is("/opt/codex (deleted)/bin/node"));
    }

    #[test]
    fn codex_is_found_below_its_npm_launcher() {
        // Process 1 is the shell, 2 what it started, 3 what that started.
        let find = |processes: u32, node: u32| {
            below_launcher(
                1,
                |pid| (pid < processes).then_some(pid + 1),
                |pid| pid == node,
            )
        };
        assert_eq!(find(1, 0), None);
        assert_eq!(find(2, 0), Some(2), "started directly");
        assert_eq!(find(3, 0), Some(2), "what Codex itself starts is not it");
        assert_eq!(find(3, 2), Some(3), "below node");
        assert_eq!(find(2, 2), None, "node has not started it yet");
    }

    #[test]
    fn claude_batches_spool_only_the_event_and_session_identifiers() {
        let dir = tempfile::tempdir().unwrap();
        let env = HookEnv {
            session: Some(Uuid::new_v4().to_string()),
            spool: Some(dir.path().to_owned()),
            ..Default::default()
        };
        let mut batch = serde_json::json!({
            "hook_event_name": "PostToolBatch", "session_id": "s", "agent_id": "child"
        });
        let expected = batch.clone();
        batch["tool_calls"] =
            serde_json::json!([{"tool_input": "private", "tool_response": "private"}]);
        run_hook(
            io::Cursor::new(batch.to_string()),
            env,
            Duration::from_secs(1),
        );
        let frames = take_spool(dir.path());
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].event, expected);
    }

    #[test]
    fn spool_keeps_order_and_empties_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let frames = [frame(1), frame(2), frame(3)];
        for f in &frames {
            spool(dir.path(), f).unwrap();
            std::thread::sleep(Duration::from_millis(2));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            for entry in std::fs::read_dir(dir.path()).unwrap() {
                assert_eq!(entry.unwrap().metadata().unwrap().mode() & 0o077, 0);
            }
        }
        assert_eq!(take_spool(dir.path()), frames);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_frame_goes_only_to_a_server_of_this_user() {
        assert!(server_trusted(Ok(true)).is_ok());
        assert!(server_trusted(Ok(false)).is_err(), "another user's server");
        let unknown = Err(io::Error::other("can't open the server's process"));
        assert!(
            server_trusted(unknown).is_err(),
            "a server whose user can't be told"
        );
    }

    #[test]
    fn a_broken_spool_file_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let (first, last) = (frame(1), frame(2));
        spool(dir.path(), &first).unwrap();
        std::thread::sleep(Duration::from_millis(2));
        std::fs::write(dir.path().join("0000000000001-broken.json"), "{").unwrap();
        let oversized = dir.path().join("oversized.json");
        std::fs::File::create(&oversized)
            .unwrap()
            .set_len(channel::MAX_FRAME as u64 + 1)
            .unwrap();
        assert_eq!(
            read_spooled(&oversized).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        spool(dir.path(), &last).unwrap();
        assert_eq!(take_spool(dir.path()), [first, last]);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
