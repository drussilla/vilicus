//! The session host (`vilicus.exe session-host`): one session in a process of its own, so the
//! background part can quit, crash or be replaced while the session keeps running.
//!
//! The host is a client of the host channel ([`channel`]). It connects, says hello and, once
//! welcomed, starts its session on request, streams the session's output, resizes, snapshots,
//! title and exit, and applies what the background part asks for. Without a background part
//! it keeps the session going (its output still reaches the screen) and tries to connect
//! again every [`RETRY`].
//!
//! It never writes `helper.log`: its lines go to the background part as `log` messages, kept
//! (the last 100) while none listens.

use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    ops::ControlFlow,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

use anyhow::Context;
use tokio::{
    io::{AsyncWrite, ReadHalf},
    sync::{
        OwnedSemaphorePermit,
        mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
    },
    task::JoinHandle,
    time::{Instant, sleep_until, timeout},
};
use vilicus_protocol::{SessionStatus, Uuid};

use crate::{
    channel::{self, CHANNEL_VERSION, CtlMsg, HostInfo, HostMsg, StartSpec},
    session::{HostTapItem, Session, SpawnSpec, TapItem},
};

/// How long a host that isn't connected waits before it tries again.
pub const RETRY: Duration = Duration::from_millis(250);
/// How long a new host waits for its `start`, from when it begins, before it gives up.
pub const START_TIMEOUT: Duration = Duration::from_secs(30);
/// Log lines kept while no background part listens; the oldest go first.
const LOG_LINES: usize = 100;
/// How long the last messages may take to leave before a host ends anyway.
const FLUSH_TIMEOUT: Duration = Duration::from_secs(5);
/// A helper that has stopped reading must not stall the console indefinitely.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// Others may read a marker, but neither write nor delete it.
#[cfg(windows)]
const FILE_SHARE_READ: u32 = 0x1;
/// No background part runs.
const ERROR_FILE_NOT_FOUND: i32 = 2;
/// Every instance of the pipe is busy: the background part is about to make another one.
const ERROR_PIPE_BUSY: i32 = 231;

/// What a host is told on its command line.
#[derive(Debug, Clone)]
pub struct HostArgs {
    /// The session's id, chosen by the background part.
    pub id: Uuid,
    /// The host channel's pipe name.
    pub pipe: String,
    /// The folder of the marker files (see [`run`]); no marker when `None`.
    pub markers: Option<PathBuf>,
    /// How long to wait for `start` before giving up; [`START_TIMEOUT`] outside tests.
    pub start_timeout: Duration,
}

/// Runs a session host until its session is closed, its start fails, no `start` came within
/// `start_timeout`, or a background part refused it before it started. Blocks: it runs its
/// own tokio runtime, so call it from a thread that isn't running one.
///
/// With `markers`, `<markers>\<id>` is held open for as long as this runs, shared for reading
/// only, so that a starting background part can tell a live host (its marker can't be
/// deleted) from one that is gone; it is removed when this returns.
///
/// Errs only when the marker can't be held or the runtime can't start; everything after
/// that (a failed start included) is reported over the channel.
pub fn run(args: HostArgs) -> anyhow::Result<()> {
    // Declared first, so it is dropped (and removed) last, after the session and runtime.
    let _marker = match &args.markers {
        Some(dir) => Some(Marker::hold(dir, args.id)?),
        None => None,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("starting the host's runtime")?;
    runtime.block_on(Host::new(args).run());
    Ok(())
}

/// `<markers>\<id>`, open without delete or write sharing until dropped, then removed.
struct Marker {
    path: PathBuf,
    file: Option<File>,
}

impl Marker {
    fn hold(dir: &Path, id: Uuid) -> anyhow::Result<Marker> {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let path = dir.join(id.to_string());
        let mut options = OpenOptions::new();
        #[cfg(windows)]
        std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, FILE_SHARE_READ);
        let file = options
            .write(true)
            .create(true)
            .open(&path)
            .with_context(|| format!("holding the marker {}", path.display()))?;
        #[cfg(unix)]
        file.try_lock()
            .with_context(|| format!("locking {}", path.display()))?;
        Ok(Marker {
            path,
            file: Some(file),
        })
    }
}

impl Drop for Marker {
    fn drop(&mut self) {
        // Closed first: the open handle is what forbids the delete.
        #[cfg(windows)]
        drop(self.file.take());
        let _ = fs::remove_file(&self.path);
        #[cfg(unix)]
        drop(self.file.take());
    }
}

/// Everything the host's loop reacts to.
enum Event {
    /// The session's stream, from the tap, as messages.
    Out(HostMsg, Option<OwnedSemaphorePermit>),
    /// The session's title or status may have changed.
    Changed,
    /// A connection attempt ended: the client, or the problem worth a log line (if any).
    Attempt(Result<channel::Client, Option<String>>),
    /// A message on connection `conn`.
    Ctl(u64, CtlMsg),
    /// Connection `conn` ended.
    Lost(u64),
}

/// One connection to a background part. A reader task owns the read half and only ever runs
/// `read_frame` to completion (frames are not cancel-safe); a writer task owns the write half
/// and sends what [`Conn::send`] queues, in order.
struct Conn {
    id: u64,
    /// Whether the background part welcomed this host on this connection.
    welcomed: bool,
    /// `None` once [`Conn::finish`] let the writer run dry.
    out: Option<UnboundedSender<(HostMsg, Option<OwnedSemaphorePermit>)>>,
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
}

impl Conn {
    fn open(client: channel::Client, id: u64, events: UnboundedSender<Event>) -> Conn {
        let (read, write) = tokio::io::split(client);
        let (out, queue) = unbounded_channel();
        Conn {
            id,
            welcomed: false,
            out: Some(out),
            reader: tokio::spawn(read_ctl(read, id, events.clone())),
            writer: tokio::spawn(async move {
                if write_host(write, queue).await.is_err() {
                    let _ = events.send(Event::Lost(id));
                }
            }),
        }
    }

    fn send(&self, msg: HostMsg) {
        self.forward(msg, None);
    }

    fn forward(&self, msg: HostMsg, slot: Option<OwnedSemaphorePermit>) {
        if let Some(out) = &self.out {
            // A stopped writer reports the lost connection and releases queued slots.
            let _ = out.send((msg, slot));
        }
    }

    /// Lets what is queued leave (for at most [`FLUSH_TIMEOUT`]), then closes.
    async fn finish(mut self) {
        self.out = None;
        let _ = timeout(FLUSH_TIMEOUT, &mut self.writer).await;
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        // The pipe closes once both halves are gone.
        self.reader.abort();
        self.writer.abort();
    }
}

/// Connection `conn`'s reader: every message into the loop, then `Lost`.
async fn read_ctl(mut read: ReadHalf<channel::Client>, conn: u64, events: UnboundedSender<Event>) {
    // A frame that isn't a message (or too large) ends the connection: the peer is broken.
    while let Ok(Some(msg)) = channel::read_frame::<_, CtlMsg>(&mut read).await {
        if events.send(Event::Ctl(conn, msg)).is_err() {
            return;
        }
    }
    let _ = events.send(Event::Lost(conn));
}

/// A connection's writer: sends the queue in order until it closes or the pipe breaks.
async fn write_host(
    mut write: impl AsyncWrite + Unpin,
    mut queue: UnboundedReceiver<(HostMsg, Option<OwnedSemaphorePermit>)>,
) -> std::io::Result<()> {
    while let Some((msg, slot)) = queue.recv().await {
        // A timeout may leave a partial frame. Abandon this pipe and reconnect.
        timeout(WRITE_TIMEOUT, channel::write_frame(&mut write, &msg)).await??;
        drop(slot);
    }
    Ok(())
}

/// The tap's forwarder thread: the session's stream, in order, into the loop. Snapshots are
/// built here, off the runtime, since a long history takes a while.
fn forward_tap(tap: mpsc::Receiver<HostTapItem>, events: UnboundedSender<Event>) {
    for (item, slot) in tap {
        let msg = match item {
            TapItem::Output(data) => HostMsg::Output {
                data: data.to_vec(),
            },
            TapItem::Resized { cols, rows } => HostMsg::Resized { cols, rows },
            TapItem::Snapshot { request, frozen } => {
                let (cols, rows) = frozen.size();
                HostMsg::Snapshot {
                    request,
                    cols,
                    rows,
                    data: frozen.into_snapshot(),
                }
            }
        };
        if events.send(Event::Out(msg, slot)).is_err() {
            return;
        }
    }
}

/// One attempt to connect to a background part that runs as this user.
async fn attempt(pipe: &str) -> Result<channel::Client, Option<String>> {
    let client = channel::connect(pipe)
        .await
        .map_err(|e| match e.raw_os_error() {
            Some(ERROR_FILE_NOT_FOUND | ERROR_PIPE_BUSY) => None,
            #[cfg(unix)]
            _ if e.kind() == std::io::ErrorKind::ConnectionRefused => None,
            _ => Some(format!("can't connect to the background part: {e}")),
        })?;
    match channel::server_is_same_user(&client) {
        Ok(true) => Ok(client),
        Ok(false) => Err(Some(
            "the pipe's server runs as another user; not connecting".into(),
        )),
        Err(e) => Err(Some(format!(
            "can't check the user of the pipe's server, not connecting: {e}"
        ))),
    }
}

fn spawn_spec(spec: StartSpec) -> SpawnSpec {
    let StartSpec {
        shell,
        command,
        cwd,
        cols,
        rows,
        env,
        project,
        task,
    } = spec;
    SpawnSpec {
        shell,
        cwd_file: None,
        command,
        cwd,
        cols,
        rows,
        env,
        project,
        task,
    }
}

/// Unix exposes the shell's working directory even when it uses a custom prompt.
#[cfg(unix)]
async fn track_directory(pid: u32, file: PathBuf, session: std::sync::Weak<Session>) {
    let mut previous = PathBuf::new();
    while session
        .upgrade()
        .is_some_and(|s| s.status() == SessionStatus::Running)
    {
        if let Some(dir) = crate::unix::process_cwd(pid)
            && dir != previous
            && let Some(text) = dir.to_str()
            && crate::config::write_atomic(&file, text).is_ok()
        {
            previous = dir;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// The session chunker delivers complete terminal control sequences. Keep the last status
/// in a chunk because the composer can change twice between reads.
fn codex_composer_idle(mut bytes: &[u8]) -> Option<bool> {
    let mut idle = None;
    while let Some(escape) = bytes.iter().position(|b| *b == 0x1b) {
        bytes = &bytes[escape + 1..];
        let Some(fields) = bytes.strip_prefix(b"]7501;") else {
            continue;
        };
        let Some(end) = fields.iter().position(|b| matches!(b, 0x07 | 0x1b)) else {
            break;
        };
        bytes = &fields[end..];
        if bytes[0] != 0x07 && !bytes.starts_with(b"\x1b\\") {
            continue;
        }
        let mut attrs = fields[..end].split(|b| *b == b':');
        if fields[..end] == *b"state=clear" {
            idle = Some(false);
            continue;
        }
        if attrs.clone().any(|s| s == b"app=codex")
            && let Some(state) = attrs.find_map(|s| s.strip_prefix(b"state="))
        {
            // Codex reports "idle" for a fresh prompt and "done" after a successful turn.
            idle = Some(matches!(state, b"idle" | b"done"));
        }
    }
    idle
}

fn host_info(session: &Session) -> HostInfo {
    let info = session.info();
    HostInfo {
        busy: info.busy,
        command: info.command,
        cwd: info.cwd,
        started_at: info.started_at,
        title: info.title,
        cols: info.cols,
        rows: info.rows,
        status: info.status,
        project: info.project,
        task: info.task,
    }
}

struct Host {
    args: HostArgs,
    events: UnboundedReceiver<Event>,
    /// Handed to every source of events; also keeps `events` open.
    sender: UnboundedSender<Event>,
    session: Option<Arc<Session>>,
    /// The current connection.
    conn: Option<Conn>,
    /// Numbers the connections, so that the events of an old one are told apart.
    conns: u64,
    /// When to try to connect again; `None` while connected or while an attempt runs.
    retry: Option<Instant>,
    /// The title and status the background part knows.
    known_title: String,
    known_busy: Option<bool>,
    known_status: SessionStatus,
    /// Enabled only on a managed Codex launch. Replayed to a reconnecting helper.
    codex_shell: Option<(u32, u64)>,
    codex_idle: Option<bool>,
    /// For each snapshot still on its way through the tap, oldest first: the connection that
    /// asked for it. The tap answers in the order of the requests.
    snapshots: VecDeque<u64>,
    /// Lines kept until a background part welcomes this host.
    logs: VecDeque<String>,
    /// The last connection problem logged, so that a lasting one is logged once.
    problem: Option<String>,
}

impl Host {
    fn new(args: HostArgs) -> Host {
        let (sender, events) = unbounded_channel();
        Host {
            args,
            events,
            sender,
            session: None,
            conn: None,
            conns: 0,
            retry: Some(Instant::now()),
            known_title: String::new(),
            known_busy: None,
            known_status: SessionStatus::Running,
            codex_shell: None,
            codex_idle: None,
            snapshots: VecDeque::new(),
            logs: VecDeque::new(),
            problem: None,
        }
    }

    async fn run(mut self) {
        let give_up = Instant::now() + self.args.start_timeout;
        loop {
            let retry = self.retry;
            // Only cancel-safe futures here; the work happens below, never cancelled.
            let event = tokio::select! {
                event = self.events.recv() => event,
                () = sleep_until(retry.unwrap_or(give_up)), if retry.is_some() => {
                    self.connect();
                    continue;
                }
                () = sleep_until(give_up), if self.session.is_none() => return,
            };
            let Some(event) = event else { return };
            if self.handle(event).await.is_break() {
                return;
            }
        }
    }

    async fn handle(&mut self, event: Event) -> ControlFlow<()> {
        match event {
            Event::Out(msg @ HostMsg::Snapshot { .. }, _) => {
                // Only to the connection that asked: a background part that came since may
                // use the same request id, and the output in between is gone.
                let asked_on = self.snapshots.pop_front();
                if asked_on.is_some() && asked_on == self.welcomed().map(|c| c.id) {
                    self.send(msg);
                }
            }
            Event::Out(msg, slot) => {
                if let (Some((shell_pid, shell_created)), HostMsg::Output { data }) =
                    (self.codex_shell, &msg)
                    && let Some(idle) = codex_composer_idle(data)
                    && self.codex_idle != Some(idle)
                {
                    self.codex_idle = Some(idle);
                    self.send(HostMsg::CodexComposer {
                        shell_pid,
                        shell_created,
                        idle,
                    });
                }
                if let Some(conn) = self.welcomed() {
                    conn.forward(msg, slot);
                }
            }
            Event::Changed => self.report_changes(),
            Event::Attempt(result) => self.attempted(result),
            Event::Ctl(conn, msg) if self.is_current(conn) => return self.on_ctl(conn, msg).await,
            Event::Lost(conn) if self.is_current(conn) => self.disconnect(),
            // From a connection that is gone already.
            Event::Ctl(..) | Event::Lost(_) => {}
        }
        ControlFlow::Continue(())
    }

    fn is_current(&self, conn: u64) -> bool {
        self.conn.as_ref().is_some_and(|c| c.id == conn)
    }

    /// The connection, once welcomed.
    fn welcomed(&self) -> Option<&Conn> {
        self.conn.as_ref().filter(|c| c.welcomed)
    }

    /// Sends `msg` if a background part welcomed this host; drops it otherwise.
    fn send(&self, msg: HostMsg) {
        if let Some(conn) = self.welcomed() {
            conn.send(msg);
        }
    }

    fn log(&mut self, line: String) {
        if let Some(conn) = self.welcomed() {
            conn.send(HostMsg::Log { line });
        } else {
            if self.logs.len() == LOG_LINES {
                self.logs.pop_front();
            }
            self.logs.push_back(line);
        }
    }

    /// Logs a connection problem, unless it is the one logged last.
    fn log_problem(&mut self, line: String) {
        if self.problem.as_ref() != Some(&line) {
            self.problem = Some(line.clone());
            self.log(line);
        }
    }

    fn connect(&mut self) {
        self.retry = None;
        let (pipe, events) = (self.args.pipe.clone(), self.sender.clone());
        tokio::spawn(async move {
            let _ = events.send(Event::Attempt(attempt(&pipe).await));
        });
    }

    fn attempted(&mut self, result: Result<channel::Client, Option<String>>) {
        let client = match result {
            Ok(client) => client,
            Err(problem) => {
                if let Some(line) = problem {
                    self.log_problem(line);
                }
                self.retry = Some(Instant::now() + RETRY);
                return;
            }
        };
        self.conns += 1;
        let conn = Conn::open(client, self.conns, self.sender.clone());
        let session = self.session.as_deref().map(host_info);
        if let Some(info) = &session {
            self.known_title = info.title.clone();
            self.known_busy = info.busy;
            self.known_status = info.status.clone();
        }
        conn.send(HostMsg::Hello {
            version: CHANNEL_VERSION,
            features: vec![],
            id: self.args.id,
            pid: std::process::id(),
            session,
        });
        self.conn = Some(conn);
    }

    /// Leaves the connection and tries again after [`RETRY`].
    fn disconnect(&mut self) {
        self.conn = None;
        self.retry = Some(Instant::now() + RETRY);
    }

    /// A message on connection `conn`, the current one.
    async fn on_ctl(&mut self, conn: u64, msg: CtlMsg) -> ControlFlow<()> {
        match msg {
            CtlMsg::Refused { reason } => {
                if self.session.is_none() {
                    return ControlFlow::Break(());
                }
                // Left first, so the line is kept for the next background part.
                self.disconnect();
                self.log_problem(format!("the background part refused this host: {reason}"));
            }
            CtlMsg::Welcome { .. } => self.on_welcome(),
            // Nothing else counts before the welcome.
            _ if self.welcomed().is_none() => {}
            CtlMsg::Start { spec } => return self.start(spec).await,
            CtlMsg::Close => {
                if let Some(session) = &self.session {
                    session.kill();
                }
                return ControlFlow::Break(());
            }
            CtlMsg::Unknown => {}
            msg => self.apply(conn, msg),
        }
        ControlFlow::Continue(())
    }

    /// Applies a request from connection `conn` to the session, once started.
    fn apply(&mut self, conn: u64, msg: CtlMsg) {
        let Some(session) = &self.session else {
            return;
        };
        match msg {
            CtlMsg::Input { data } => session.write(data),
            CtlMsg::Resize { cols, rows } => session.resize(cols, rows),
            CtlMsg::Snapshot { request } => {
                // Noted first: the tap may answer at once.
                self.snapshots.push_back(conn);
                session.request_snapshot(request);
            }
            CtlMsg::Labels { project, task } => session.set_labels(project, task),
            // Handled by `on_ctl`.
            CtlMsg::Welcome { .. }
            | CtlMsg::Refused { .. }
            | CtlMsg::Start { .. }
            | CtlMsg::Close
            | CtlMsg::Unknown => {}
        }
    }

    fn on_welcome(&mut self) {
        let Some(conn) = self.conn.as_mut().filter(|c| !c.welcomed) else {
            return;
        };
        conn.welcomed = true;
        for line in self.logs.drain(..) {
            conn.send(HostMsg::Log { line });
        }
        self.problem = None;
        // Whatever changed since the hello.
        self.report_changes();
        if let (Some((shell_pid, shell_created)), Some(idle)) = (self.codex_shell, self.codex_idle)
            && self.known_status == SessionStatus::Running
        {
            self.send(HostMsg::CodexComposer {
                shell_pid,
                shell_created,
                idle,
            });
        }
    }

    async fn start(&mut self, spec: StartSpec) -> ControlFlow<()> {
        if self.session.is_some() {
            return ControlFlow::Continue(());
        }
        let on_change = {
            let events = self.sender.clone();
            Arc::new(move || {
                let _ = events.send(Event::Changed);
            })
        };
        let codex = spec
            .env
            .iter()
            .any(|(name, value)| name == "VILICUS_PROVIDER" && value.as_deref() == Some("codex"));
        let mut spec = spawn_spec(spec);
        let cwd_file = self
            .args
            .markers
            .as_ref()
            .filter(|_| {
                !spec
                    .task
                    .as_deref()
                    .is_some_and(|t| crate::projects::RESERVED_TASKS.contains(&t))
            })
            .map(|dir| crate::workspace::directory(dir))
            .filter(|dir| dir.is_dir())
            .map(|dir| crate::workspace::cwd_file(&dir, self.args.id));
        spec.cwd_file.clone_from(&cwd_file);
        match Session::spawn_for_host(spec, on_change) {
            Ok((session, tap)) => {
                #[cfg(unix)]
                if let (Some(file), Some(pid)) = (cwd_file, session.shell_pid()) {
                    tokio::spawn(track_directory(pid, file, Arc::downgrade(&session)));
                }
                let events = self.sender.clone();
                thread::spawn(move || forward_tap(tap, events));
                let info = host_info(&session);
                if codex {
                    self.codex_shell = session
                        .shell_pid()
                        .and_then(|pid| Some((pid, crate::hook::process_created(pid)?)));
                }
                self.known_title = info.title.clone();
                self.known_busy = info.busy;
                self.known_status = info.status.clone();
                self.session = Some(session);
                self.send(HostMsg::Started { info });
                ControlFlow::Continue(())
            }
            Err(e) => {
                let error = format!("{e:#}");
                self.log(format!("start failed: {error}"));
                self.send(HostMsg::StartFailed { error });
                if let Some(conn) = self.conn.take() {
                    conn.finish().await;
                }
                ControlFlow::Break(())
            }
        }
    }

    /// Tells a welcoming background part about changes since hello or started.
    fn report_changes(&mut self) {
        if self.welcomed().is_none() {
            // The next hello carries them.
            return;
        }
        let Some(info) = self.session.as_deref().map(Session::info) else {
            return;
        };
        if info.title != self.known_title {
            self.known_title = info.title.clone();
            self.send(HostMsg::Title { title: info.title });
        }
        if let Some(busy) = info.busy
            && info.busy != self.known_busy
        {
            self.known_busy = Some(busy);
            self.send(HostMsg::Busy { busy });
        }
        if info.status != self.known_status {
            self.known_status = info.status.clone();
            if let SessionStatus::Exited { code } = info.status {
                self.send(HostMsg::Exited { code });
            }
        }
    }
}

#[cfg(test)]
mod output_tests {
    use super::*;
    use tokio::sync::Semaphore;

    #[tokio::test(start_paused = true)]
    async fn writer_holds_slots_through_flush_and_releases_the_queue_on_timeout() {
        let (write, mut read) = tokio::io::duplex(1);
        let (tx, rx) = unbounded_channel();
        let slots = Arc::new(Semaphore::new(3));
        for byte in b"ABC" {
            let msg = HostMsg::Output { data: vec![*byte] };
            let permit = slots.clone().try_acquire_owned().unwrap();
            tx.send((msg, Some(permit))).unwrap();
        }
        let task = tokio::spawn(write_host(write, rx));
        tokio::task::yield_now().await;
        assert_eq!(slots.available_permits(), 0);
        let first = channel::read_frame::<_, HostMsg>(&mut read).await.unwrap();
        assert!(matches!(first, Some(HostMsg::Output {data}) if data == b"A"));
        assert_eq!(slots.available_permits(), 1);
        // The helper stops reading mid-frame. Both the active and queued
        // permits must return, even though neither write can finish.
        let err = task.await.unwrap().unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert_eq!(slots.available_permits(), 3);
        assert!(tx.is_closed());
    }
}
