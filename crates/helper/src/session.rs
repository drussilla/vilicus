//! A console session: a shell in a pseudo-console, its screen model and its viewers.

use std::{
    io::{Read, Write},
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, bail};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, broadcast};
use uuid::Uuid;
use vilicus_protocol::{HISTORY_LINES, SessionInfo, SessionStatus};
use vilicus_term::{Frozen, Screen};

use crate::{
    child_env,
    chunk::Chunker,
    direnv::{self, EnvChanges},
    shell::shell_args,
};

const STREAM_CAPACITY: usize = 1024;
/// A host may have this many PTY chunks in flight across all forwarding
/// queues together. Each is at most one read plus the chunker's held tail.
const OUTPUT_SLOTS: usize = 64;
/// Larger sizes are clamped: the screen model allocates every cell up front, and ConPTY sizes
/// are `i16`, so one absurd request could otherwise exhaust memory and abort the helper.
const MAX_COLS: u16 = 1000;
const MAX_ROWS: u16 = 500;

#[derive(Debug, Clone, Default)]
pub struct SpawnSpec {
    pub shell: String,
    /// Per-host file for the last shell directory when restart recovery is enabled.
    pub cwd_file: Option<std::path::PathBuf>,
    pub command: String,
    /// Working folder; the user's home when `None`.
    pub cwd: Option<String>,
    pub cols: u16,
    pub rows: u16,
    /// Changes to the environment (see [`direnv::apply`]), made after the private variables
    /// are removed.
    pub env: EnvChanges,
    /// The session's labels.
    pub project: Option<String>,
    pub task: Option<String>,
}

/// A session's project and task labels.
#[derive(Debug, Clone, Default)]
struct Labels {
    project: Option<String>,
    task: Option<String>,
}

/// What viewers receive after their snapshot, in order.
#[derive(Debug, Clone)]
pub enum StreamItem {
    Output(Arc<[u8]>),
    Resized { cols: u16, rows: u16 },
}

/// A lossless copy of the session's stream for the session host, in the screen's own order.
#[allow(clippy::large_enum_variant)] // snapshots are rare; the interface carries `Frozen` by value
pub enum TapItem {
    Output(Arc<[u8]>),
    Resized {
        cols: u16,
        rows: u16,
    },
    /// The screen as it was at this point of the stream; see [`Session::request_snapshot`].
    Snapshot {
        request: u64,
        frozen: Frozen,
    },
}

pub(crate) type HostTapItem = (TapItem, Option<OwnedSemaphorePermit>);

/// Only the host forwards the tap over a pipe. Its reader reserves a slot
/// before touching the screen. Snapshots and resizes never need a slot.
enum Tap {
    Local(mpsc::Sender<TapItem>),
    Host {
        tx: mpsc::Sender<HostTapItem>,
        slots: Arc<Semaphore>,
        runtime: tokio::runtime::Handle,
    },
}

impl Tap {
    fn send(&self, item: TapItem, slot: Option<OwnedSemaphorePermit>) {
        match self {
            Self::Local(tx) => {
                let _ = tx.send(item);
            }
            Self::Host { tx, .. } => {
                let _ = tx.send((item, slot));
            }
        }
    }

    /// Only called on the dedicated PTY reader thread. A stopped host closes
    /// the semaphore so that dropping the console can drain the last output.
    fn reserve_output(&self) -> Option<OwnedSemaphorePermit> {
        let Self::Host { slots, runtime, .. } = self else {
            return None;
        };
        slots
            .clone()
            .try_acquire_owned()
            .ok()
            .or_else(|| runtime.block_on(slots.clone().acquire_owned()).ok())
    }
}

/// A viewer's start: the screen as it was when `rx` subscribed, so the stream continues
/// exactly where the snapshot ends.
pub struct Attachment {
    pub snapshot: Vec<u8>,
    pub cols: u16,
    pub rows: u16,
    pub rx: broadcast::Receiver<StreamItem>,
}

impl Attachment {
    /// Builds the snapshot from `frozen`, which was taken together with `rx`. This takes far
    /// longer than freezing, so it runs after the screen lock is released.
    fn new(frozen: Frozen, rx: broadcast::Receiver<StreamItem>) -> Attachment {
        let (cols, rows) = frozen.size();
        Attachment {
            snapshot: frozen.into_snapshot(),
            cols,
            rows,
            rx,
        }
    }
}

/// State shared with the session's threads. The pseudo-console itself is not in here: it is
/// closed when the `Session` drops, which ends the reader thread.
struct Shared {
    /// Output is processed and broadcast under this lock, so a frozen copy of the screen and
    /// a subscription taken together under it neither overlap nor miss output.
    screen: Mutex<Screen>,
    tx: broadcast::Sender<StreamItem>,
    status: Mutex<SessionStatus>,
    busy: Mutex<Option<bool>>,
    /// Fed under the screen lock together with `tx`. Sending never blocks.
    tap: Option<Tap>,
}

pub struct Session {
    id: Uuid,
    command: String,
    cwd: String,
    started_at: u64,
    pid: Option<u32>,
    /// Changed by the hub, which serializes the changes.
    labels: Mutex<Labels>,
    shared: Arc<Shared>,
    /// Input to the writer thread.
    input: mpsc::Sender<Vec<u8>>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
}

impl Session {
    /// Starts `spec.command` in `spec.shell` inside a pseudo-console. `on_change` is called from
    /// a background thread whenever the title, activity or status changes.
    pub fn spawn(
        spec: SpawnSpec,
        on_change: Arc<dyn Fn() + Send + Sync>,
    ) -> anyhow::Result<Arc<Session>> {
        Self::spawn_inner(spec, on_change, None)
    }

    /// Like [`Session::spawn`], and also returns an unbounded, lossless copy of the stream: every
    /// output and resize, in the screen's order, plus the snapshots asked for with
    /// [`Session::request_snapshot`]. Nothing is dropped while the receiver is slow.
    pub fn spawn_tapped(
        spec: SpawnSpec,
        on_change: Arc<dyn Fn() + Send + Sync>,
    ) -> anyhow::Result<(Arc<Session>, mpsc::Receiver<TapItem>)> {
        let (tap, rx) = mpsc::channel();
        Ok((
            Self::spawn_inner(spec, on_change, Some(Tap::Local(tap)))?,
            rx,
        ))
    }

    pub(crate) fn spawn_for_host(
        spec: SpawnSpec,
        on_change: Arc<dyn Fn() + Send + Sync>,
    ) -> anyhow::Result<(Arc<Session>, mpsc::Receiver<HostTapItem>)> {
        let (tx, rx) = mpsc::channel();
        let tap = Tap::Host {
            tx,
            slots: Arc::new(Semaphore::new(OUTPUT_SLOTS)),
            runtime: tokio::runtime::Handle::current(),
        };
        Ok((Self::spawn_inner(spec, on_change, Some(tap))?, rx))
    }

    fn spawn_inner(
        spec: SpawnSpec,
        on_change: Arc<dyn Fn() + Send + Sync>,
        tap: Option<Tap>,
    ) -> anyhow::Result<Arc<Session>> {
        let cwd = match spec.cwd.filter(|c| !c.trim().is_empty()) {
            Some(dir) if Path::new(&dir).is_dir() => dir,
            Some(dir) => bail!("folder not found: {dir}"),
            None => home_dir(),
        };
        let (cols, rows) = clamp_size(spec.cols, spec.rows);

        let pty = native_pty_system()
            .openpty(pty_size(cols, rows))
            .context("opening pseudo-console")?;
        let reader = pty.master.try_clone_reader()?;
        let writer = pty.master.take_writer()?;
        let mut cmd = CommandBuilder::new(&spec.shell);
        #[cfg(windows)]
        let tracked = spec
            .cwd_file
            .as_deref()
            .map(|file| crate::shell::track_directory(file, &spec.command));
        #[cfg(unix)]
        let tracked: Option<String> = None;
        cmd.args(shell_args(
            &spec.shell,
            tracked.as_deref().unwrap_or(&spec.command),
        ));
        cmd.cwd(&cwd);
        // The builder starts from this process's environment (and the registry's). The session
        // gets that without the private variables (and, as in `direnv::base_env`, without any
        // that aren't valid Unicode), with `spec.env` applied the same way direnv's changes are
        // everywhere: names that differ only in case stay one variable.
        let mut env: Vec<(String, String)> = cmd
            .iter_full_env_as_str()
            .filter(|(name, _)| !child_env::is_private(name))
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect();
        #[cfg(target_os = "macos")]
        crate::unix::augment_path(&mut env);
        direnv::apply(&mut env, &spec.env);
        cmd.env_clear();
        for (name, value) in env {
            cmd.env(name, value);
        }
        // A GUI or redirected launcher can have TERM=dumb even though this child has a PTY.
        if cfg!(unix)
            || cmd
                .get_env("TERM")
                .and_then(|v| v.to_str())
                .is_none_or(|v| v.trim().is_empty() || v.eq_ignore_ascii_case("dumb"))
        {
            cmd.env("TERM", "xterm-256color");
        }
        let shared = Arc::new(Shared {
            screen: Mutex::new(Screen::new(cols, rows, HISTORY_LINES)),
            tx: broadcast::channel(STREAM_CAPACITY).0,
            status: Mutex::new(SessionStatus::Running),
            busy: Mutex::new(None),
            tap,
        });
        let mut child = pty
            .slave
            .spawn_command(cmd)
            .with_context(|| format!("starting {}", spec.shell))?;
        // The shell and the pseudo console's host run without a window, so Windows would
        // throttle them; the job watch below does the same for what the shell starts.
        #[cfg(windows)]
        {
            if let Some(shell) = child.as_raw_handle() {
                let _ = crate::power::full_speed(shell);
            }
            let _ = crate::power::full_speed_console_hosts();
        }
        #[cfg(windows)]
        let watch = child
            .as_raw_handle()
            .zip(child.process_id())
            .and_then(|(shell, pid)| {
                let mut initial = lock(&shared.busy);
                let (shared, on_change) = (shared.clone(), on_change.clone());
                let watch = crate::busy::Watch::start(
                    shell,
                    pid,
                    Box::new(move |busy| {
                        *lock(&shared.busy) = Some(busy);
                        on_change();
                    }),
                )
                .ok()?;
                *initial = Some(false);
                Some(watch)
            });
        drop(pty.slave);
        let (input, input_rx) = mpsc::channel();
        let session = Session {
            id: Uuid::new_v4(),
            command: spec.command,
            cwd,
            started_at: unix_ms(),
            pid: child.process_id(),
            labels: Mutex::new(Labels {
                project: spec.project,
                task: spec.task,
            }),
            shared: shared.clone(),
            input: input.clone(),
            master: Mutex::new(pty.master),
            killer: Mutex::new(child.clone_killer()),
        };

        {
            let (shared, on_change) = (shared.clone(), on_change.clone());
            thread::spawn(move || read_output(reader, &shared, &input, &*on_change));
        }
        thread::spawn(move || {
            // Only if waiting fails, which Windows doesn't do for a live handle.
            let code = child.wait().map_or(1, |s| s.exit_code());
            #[cfg(windows)]
            drop(watch);
            *lock(&shared.status) = SessionStatus::Exited { code };
            on_change();
        });
        thread::spawn(move || write_input(writer, input_rx));

        Ok(Arc::new(session))
    }

    pub fn id(&self) -> Uuid {
        self.id
    }

    pub(crate) fn shell_pid(&self) -> Option<u32> {
        self.pid
    }

    pub fn info(&self) -> SessionInfo {
        let (title, (cols, rows)) = {
            let screen = lock(&self.shared.screen);
            (screen.title().to_owned(), screen.size())
        };
        let (project, task) = self.labels();
        SessionInfo {
            busy: *lock(&self.shared.busy),
            id: self.id,
            command: self.command.clone(),
            cwd: self.cwd.clone(),
            title,
            started_at: self.started_at,
            status: self.status(),
            cols,
            rows,
            project,
            task,
            codex: None,
            claude: None,
        }
    }

    /// The project and task labels.
    pub(crate) fn labels(&self) -> (Option<String>, Option<String>) {
        let labels = lock(&self.labels);
        (labels.project.clone(), labels.task.clone())
    }

    /// Replaces both labels. Nothing is published until the hub says so.
    pub(crate) fn set_labels(&self, project: Option<String>, task: Option<String>) {
        *lock(&self.labels) = Labels { project, task };
    }

    pub fn status(&self) -> SessionStatus {
        lock(&self.shared.status).clone()
    }

    /// Starts a viewer. The session takes the viewer's size only when nobody else is watching.
    ///
    /// Holds up the session's output only while the screen is copied; the snapshot is built
    /// from the copy afterwards. Still takes a while for a long history: call it off the
    /// async runtime.
    pub fn attach(&self, cols: u16, rows: u16) -> Attachment {
        let (frozen, rx) = {
            let mut screen = lock(&self.shared.screen);
            if self.shared.tx.receiver_count() == 0 {
                self.resize_locked(&mut screen, cols, rows);
            }
            self.freeze_and_subscribe(&screen)
        };
        Attachment::new(frozen, rx)
    }

    /// A fresh snapshot and stream for a viewer that fell behind; never resizes. Like
    /// [`Session::attach`], holds up the output only while the screen is copied.
    pub fn resubscribe(&self) -> Attachment {
        let (frozen, rx) = self.freeze_and_subscribe(&lock(&self.shared.screen));
        Attachment::new(frozen, rx)
    }

    /// Queues input for the shell; delivered in order without blocking the caller.
    pub fn write(&self, data: Vec<u8>) {
        if !data.is_empty() {
            // Fails only after the writer thread stopped, i.e. the console is gone.
            let _ = self.input.send(data);
        }
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        self.resize_locked(&mut lock(&self.shared.screen), cols, rows);
    }

    /// Queues a snapshot of the screen in the tap, exactly between the output before and after
    /// it: frozen under the screen lock, where the tap is fed. Does nothing without a tap.
    pub fn request_snapshot(&self, request: u64) {
        let Some(tap) = &self.shared.tap else {
            return;
        };
        let screen = lock(&self.shared.screen);
        tap.send(
            TapItem::Snapshot {
                request,
                frozen: screen.freeze(),
            },
            None,
        );
    }

    /// Kills the shell and everything it started.
    pub fn kill(&self) {
        #[cfg(unix)]
        let status = lock(&self.shared.status);
        #[cfg(unix)]
        if !matches!(*status, SessionStatus::Running) {
            return;
        }
        #[cfg(windows)]
        let killed = self.pid.is_some_and(kill_tree);
        #[cfg(unix)]
        let killed = self.pid.is_some_and(kill_session);
        if !killed {
            let _ = lock(&self.killer).kill();
        }
    }

    /// The screen as it is now and a subscription to what follows; `screen` must be the
    /// locked screen, so that the stream continues exactly where the copy ends.
    fn freeze_and_subscribe(&self, screen: &Screen) -> (Frozen, broadcast::Receiver<StreamItem>) {
        (screen.freeze(), self.shared.tx.subscribe())
    }

    /// Resizes console and screen and announces it in the stream, all under the screen lock,
    /// so viewers apply the new size between exactly the same outputs as the screen did.
    fn resize_locked(&self, screen: &mut Screen, cols: u16, rows: u16) {
        let (cols, rows) = clamp_size(cols, rows);
        if screen.size() == (cols, rows) {
            return;
        }
        let resized = lock(&self.master).resize(pty_size(cols, rows));
        // A running console that refused keeps drawing at its old size, so the screen must
        // too. An exited session's console may refuse; its screen still follows the viewers.
        let running = *lock(&self.shared.status) == SessionStatus::Running;
        if resized.is_err() && running {
            return;
        }
        screen.resize(cols, rows);
        // Fails only when nobody is watching.
        let _ = self.shared.tx.send(StreamItem::Resized { cols, rows });
        if let Some(tap) = &self.shared.tap {
            tap.send(TapItem::Resized { cols, rows }, None);
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(Tap::Host { slots, .. }) = &self.shared.tap {
            slots.close();
        }
    }
}

/// Reader thread: console output → screen model → viewers, until the console closes. Every
/// chunk ends in the parser's ground state (see `chunk`), so a snapshot taken between two
/// chunks is exactly where the stream continues.
fn read_output(
    mut reader: Box<dyn Read + Send>,
    shared: &Shared,
    input: &mpsc::Sender<Vec<u8>>,
    on_change: &dyn Fn(),
) {
    let mut title = String::new();
    let mut deliver = |chunk: &[u8]| {
        if chunk.is_empty() {
            return;
        }
        let slot = shared.tap.as_ref().and_then(Tap::reserve_output);
        let title_changed = {
            let mut screen = lock(&shared.screen);
            // ConPTY blocks the shell until its cursor-position query is answered. The reply
            // goes through the writer thread: no blocking write while holding the lock.
            let reply = screen.process(chunk);
            if !reply.is_empty() {
                let _ = input.send(reply);
            }
            let data: Arc<[u8]> = Arc::from(chunk);
            if let Some(tap) = &shared.tap {
                // Fails only when the receiver is gone, which doesn't concern the session.
                tap.send(TapItem::Output(data.clone()), slot);
            }
            // Fails only when nobody is watching.
            let _ = shared.tx.send(StreamItem::Output(data));
            let changed = screen.title() != title;
            if changed {
                title = screen.title().to_owned();
            }
            changed
        };
        // Outside the lock: the callback typically reads `info()`.
        if title_changed {
            on_change();
        }
    };
    let mut buf = vec![0u8; 64 * 1024];
    let mut chunker = Chunker::default();
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        deliver(&chunker.push(&buf[..n]));
    }
    deliver(&chunker.finish());
}

/// Writer thread: input → console, in order, until every sender is gone or the console closes.
fn write_input(mut writer: Box<dyn Write + Send>, input: mpsc::Receiver<Vec<u8>>) {
    for data in input {
        if writer
            .write_all(&data)
            .and_then(|_| writer.flush())
            .is_err()
        {
            break;
        }
    }
}

/// Ends the whole process tree (the agent and anything it started); true if that worked.
#[cfg(windows)]
pub(crate) fn kill_tree(pid: u32) -> bool {
    use std::process::{Command, Stdio};
    let mut cmd = Command::new("taskkill");
    cmd.args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.status().is_ok_and(|s| s.success())
}

/// Ends process `pid` and the rest of the process group it leads; true if that worked.
#[cfg(unix)]
pub(crate) fn kill_tree(pid: u32) -> bool {
    // SAFETY: a plain call. portable-pty and `Direnv::run` start the child in its own group.
    i32::try_from(pid).is_ok_and(|pid| pid > 0 && unsafe { libc::kill(-pid, libc::SIGKILL) } == 0)
}

/// Ends the session's shell `leader` and everything in its process session: also background
/// jobs, which have process groups of their own. Only what left the session (`setsid`) stays.
#[cfg(unix)]
fn kill_session(leader: u32) -> bool {
    if let Ok(pid) = i32::try_from(leader)
        && pid > 0
    {
        // Stopped, it starts nothing more, and until it ends no other process or session can get
        // its id: so it goes last.
        // SAFETY: a plain call.
        unsafe { libc::kill(pid, libc::SIGSTOP) };
        end_members(
            || crate::unix::session_members(leader),
            |(pid, started)| crate::unix::kill_member(leader, pid, started),
        );
    }
    kill_tree(leader)
}

/// Calls `end` once for each process that `list` gives, and lists again until nothing new
/// shows up: a process can start others until it ends.
#[cfg(any(unix, test))]
fn end_members<P: Copy + Eq + std::hash::Hash>(
    mut list: impl FnMut() -> Vec<P>,
    mut end: impl FnMut(P),
) {
    let mut ended = std::collections::HashSet::new();
    for _ in 0..100 {
        let before = ended.len();
        for process in list() {
            if ended.insert(process) {
                end(process);
            }
        }
        if ended.len() == before {
            return;
        }
    }
}

pub(crate) fn home_dir() -> String {
    let home_variable = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var(home_variable)
        .or_else(|_| std::env::current_dir().map(|d| d.to_string_lossy().into_owned()))
        .unwrap_or_default()
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Locks `m` even if a thread panicked while holding it: one panic in the screen model (on a
/// reader thread) must not make every later `info()` panic too, which would stop the session
/// list for every client.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn clamp_size(cols: u16, rows: u16) -> (u16, u16) {
    (cols.clamp(1, MAX_COLS), rows.clamp(1, MAX_ROWS))
}

fn pty_size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

#[cfg(test)]
mod output_tests {
    use super::*;
    use std::time::Duration;

    struct Chunks(u8, mpsc::Sender<u8>);

    impl Read for Chunks {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.0 > b'C' {
                return Ok(0);
            }
            buf[0] = self.0;
            self.0 += 1;
            let _ = self.1.send(buf[0]);
            Ok(1)
        }
    }

    #[test]
    fn every_member_of_a_session_is_ended_once_with_what_it_started_meanwhile() {
        // 2 started 3 just before it ended. Ended processes stay listed for a while.
        let mut ended = Vec::new();
        let mut listed = vec![vec![1, 2], vec![2, 3], vec![3]].into_iter();
        end_members(|| listed.next().unwrap_or_default(), |p| ended.push(p));
        assert_eq!(ended, [1, 2, 3]);
        // Something that starts new processes faster than they end doesn't keep it forever.
        let mut next = 0;
        let mut ended = 0;
        end_members(
            || {
                next += 1;
                vec![next]
            },
            |_| ended += 1,
        );
        assert!((2..=100).contains(&ended), "{ended}");
    }

    #[cfg(unix)]
    #[test]
    fn closing_ends_background_jobs_too() {
        use std::{
            io::{BufRead, BufReader},
            os::unix::process::CommandExt,
            process::{Command, Stdio},
        };
        let mut shell = Command::new("bash");
        // Job control gives the job a process group of its own.
        shell
            .args(["--norc", "-c", "set -m; sleep 600 & echo $!; wait"])
            .stdout(Stdio::piped());
        // SAFETY: setsid is async-signal-safe.
        unsafe {
            shell.pre_exec(|| match libc::setsid() {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            })
        };
        let mut shell = shell.spawn().unwrap();
        let mut line = String::new();
        let mut output = BufReader::new(shell.stdout.take().unwrap());
        output.read_line(&mut line).unwrap();
        let job: u32 = line.trim().parse().unwrap();
        let started = crate::unix::process(job).unwrap().started;
        assert!(kill_session(shell.id()));
        shell.wait().unwrap();
        let running = || crate::claude::process_running(job, started);
        for _ in 0..100 {
            if !running() {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("the job still runs");
    }

    #[tokio::test]
    async fn a_full_output_queue_waits_outside_the_screen_lock_and_resumes_in_order() {
        let slots = Arc::new(Semaphore::new(2));
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared {
            screen: Mutex::new(Screen::new(80, 24, 0)),
            tx: broadcast::channel(1).0,
            status: Mutex::new(SessionStatus::Running),
            busy: Mutex::new(None),
            tap: Some(Tap::Host {
                tx,
                slots: slots.clone(),
                runtime: tokio::runtime::Handle::current(),
            }),
        });
        let (read, seen) = mpsc::channel();
        let thread_state = shared.clone();
        let worker = thread::spawn(move || {
            read_output(
                Box::new(Chunks(b'A', read)),
                &thread_state,
                &mpsc::channel().0,
                &|| {},
            );
        });
        for expected in b"ABC" {
            assert_eq!(
                seen.recv_timeout(Duration::from_secs(5)).unwrap(),
                *expected
            );
        }
        assert_eq!(slots.available_permits(), 0);
        let (first, slot) = rx.recv().unwrap();
        assert!(matches!(first, TapItem::Output(bytes) if &*bytes == b"A"));
        let (second, next) = rx.recv().unwrap();
        assert!(matches!(second, TapItem::Output(bytes) if &*bytes == b"B"));
        assert!(rx.try_recv().is_err());
        assert_eq!(shared.screen.try_lock().unwrap().vt().contents(), "AB");
        drop(slot);
        let (last, end) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(last, TapItem::Output(bytes) if &*bytes == b"C"));
        worker.join().unwrap();
        drop((next, end));
        assert_eq!(slots.available_permits(), 2);
        assert_eq!(lock(&shared.screen).vt().contents(), "ABC");
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::time::Duration;

    use tokio::time::{Instant, timeout_at};

    use super::*;
    use crate::shell::default_shell;

    /// Replays the stream into `screen` until one of its rows satisfies `pred`.
    async fn until(
        screen: &mut Screen,
        rx: &mut broadcast::Receiver<StreamItem>,
        pred: impl Fn(&str) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !screen.vt().contents().lines().any(|row| pred(row.trim())) {
            match timeout_at(deadline, rx.recv()).await {
                Ok(Ok(StreamItem::Output(data))) => {
                    screen.process(&data);
                }
                Ok(Ok(StreamItem::Resized { cols, rows })) => screen.resize(cols, rows),
                other => panic!("{other:?}; screen: {}", screen.vt().contents()),
            }
        }
    }

    #[tokio::test]
    async fn windows_pty_replaces_a_dumb_terminal_from_the_launcher() {
        let session = Session::spawn(
            SpawnSpec {
                shell: default_shell(),
                command: "Write-Output $env:TERM".into(),
                env: vec![("TERM".into(), Some("dumb".into()))],
                cols: 100,
                rows: 30,
                ..SpawnSpec::default()
            },
            Arc::new(|| {}),
        )
        .unwrap();
        let mut a = session.attach(100, 30);
        let mut screen = Screen::from_snapshot(a.cols, a.rows, HISTORY_LINES, &a.snapshot);
        until(&mut screen, &mut a.rx, |row| row == "xterm-256color").await;
    }

    #[tokio::test]
    async fn a_panic_under_the_screen_lock_does_not_break_the_session() {
        let spec = SpawnSpec {
            shell: default_shell(),
            command: String::new(),
            cols: 100,
            rows: 30,
            ..SpawnSpec::default()
        };
        let s = Session::spawn(spec, Arc::new(|| {})).expect("session starts");
        let a = s.attach(100, 30);
        let mut screen = Screen::from_snapshot(a.cols, a.rows, HISTORY_LINES, &a.snapshot);
        let mut rx = a.rx;
        until(&mut screen, &mut rx, |row| row.starts_with("PS ")).await;

        // As if the screen model panicked while processing output.
        let shared = s.shared.clone();
        let _ = thread::spawn(move || {
            let _screen = shared.screen.lock();
            panic!("simulated panic in the screen model");
        })
        .join();
        assert!(s.shared.screen.is_poisoned());

        assert_eq!(s.info().status, SessionStatus::Running);
        s.resize(90, 25);
        let _late = s.resubscribe();
        s.write(b"echo after-panic\r".to_vec());
        until(&mut screen, &mut rx, |row| row == "after-panic").await;
        assert_eq!(screen.size(), (90, 25));
    }
}
