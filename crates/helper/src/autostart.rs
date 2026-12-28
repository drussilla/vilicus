//! Starting Vilicus in the background at logon: a value in `HKCU\...\Run`, written through
//! `reg.exe`, plus a marker that the user's logon choice was made. Every function takes the
//! keys as a parameter (tests use scratch keys); the public wrappers without them use the real
//! ones. Also the detached starts: the background part ([`start_background`]) and the session
//! hosts ([`start_host`]), each outside its starter's process tree.

use std::{
    ffi::{OsStr, OsString},
    io,
    path::Path,
    process::{Command, Output},
};
#[cfg(windows)]
use std::{
    os::windows::io::OwnedHandle,
    process::Child,
    time::{Duration, Instant},
};

use uuid::Uuid;

use crate::config;

pub const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
/// The Run value this version writes.
pub const VALUE: &str = "Vilicus";
/// The Run value of the former separate helper exe, migrated to [`VALUE`] by [`on_window_start`]
/// and [`on_background_start`].
pub const OLD_VALUE: &str = "VilicusHelper";
/// Where the logon choice marker lives.
pub const MARKER_KEY: &str = r"HKCU\Software\Vilicus";
/// `REG_DWORD 1` once the logon choice was made or recorded (install, uninstall, the tray's
/// toggle, a migration, the window's first run). Without it, the window's start is the first
/// run on this computer and turns start at logon on.
pub const MARKER: &str = "LogonChoice";
/// The hidden subcommand that starts the background part outside the caller's process tree
/// ([`start_background`]).
pub const SPAWN_BACKGROUND: &str = "spawn-background";
/// The hidden subcommand that starts a session host outside the caller's process tree
/// ([`start_host`]), with the [`host_args`].
pub const SPAWN_HOST: &str = "spawn-host";
/// The hidden subcommand that runs a session host (`host::run`), with the [`host_args`].
pub const SESSION_HOST: &str = "session-host";

/// The registry keys the logon entry and the marker live in.
#[derive(Clone, Copy, Debug)]
pub struct Keys<'a> {
    /// Holds [`VALUE`] and [`OLD_VALUE`].
    pub run: &'a str,
    /// Holds [`MARKER`].
    pub marker: &'a str,
}

/// The real keys.
pub const KEYS: Keys<'static> = Keys {
    run: RUN_KEY,
    marker: MARKER_KEY,
};

/// The command line the Run value holds: `"<exe>" background`. The options are in
/// `helper.toml`, so the logon start, the window's start and `install` all use the same ones.
pub fn run_command(exe: &Path) -> String {
    format!("\"{}\" background", exe.display())
}

/// `--listen` and `--shell` of an old (`... run ...`) or new (`... background ...`) command
/// line, with their quotes removed.
pub fn options_of(cmd: &str) -> (Option<String>, Option<String>) {
    let tokens = split_command(cmd);
    let after = |flag: &str| {
        let at = tokens.iter().position(|t| t == flag)?;
        tokens.get(at + 1).cloned()
    };
    (after("--listen"), after("--shell"))
}

/// Splits on spaces outside double quotes and drops the quotes.
fn split_command(cmd: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut any = false;
    for c in cmd.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any {
                    tokens.push(std::mem::take(&mut current));
                    any = false;
                }
            }
            c => {
                current.push(c);
                any = true;
            }
        }
    }
    if any {
        tokens.push(current);
    }
    tokens
}

/// The text of `value` under `key` (`HKCU\...`); `None` when it does not exist or is no
/// `REG_SZ`. Read through the API: `reg.exe` prints in the console's code page, which can't
/// hold every path.
#[cfg(windows)]
pub fn read(key: &str, value: &str) -> io::Result<Option<String>> {
    use windows_sys::Win32::{
        Foundation::{
            ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS, ERROR_UNSUPPORTED_TYPE,
        },
        System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW},
    };
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let subkey = key
        .strip_prefix(r"HKCU\")
        .ok_or_else(|| io::Error::other(format!("not a key of this user: {key}")))?;
    let (subkey, value) = (wide(subkey), wide(value));
    let mut data = vec![0u16; 512];
    loop {
        let mut bytes = (data.len() * 2) as u32;
        // SAFETY: NUL-terminated names and a buffer of the size given; all outlive the call.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                data.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        match status {
            // The text ends at its NUL, which the call always adds.
            ERROR_SUCCESS => {
                let len = data.iter().position(|&u| u == 0).unwrap_or(data.len());
                return String::from_utf16(&data[..len])
                    .map(Some)
                    .map_err(io::Error::other);
            }
            ERROR_FILE_NOT_FOUND | ERROR_UNSUPPORTED_TYPE => return Ok(None),
            // `bytes` is the size needed; double it at least, as the value may grow meanwhile.
            ERROR_MORE_DATA => data.resize((bytes as usize / 2 + 1).max(data.len() * 2), 0),
            e => return Err(io::Error::from_raw_os_error(e as i32)),
        }
    }
}

#[cfg(not(windows))]
pub fn read(_key: &str, _value: &str) -> io::Result<Option<String>> {
    Err(io::Error::other("only supported on Windows"))
}

pub fn write(key: &str, value: &str, cmd: &str) -> io::Result<()> {
    reg(&["add", key, "/v", value, "/t", "REG_SZ", "/d", cmd, "/f"])
}

/// Removes `value`; Ok when it was not there.
pub fn delete(key: &str, value: &str) -> io::Result<()> {
    if read(key, value)?.is_none() {
        return Ok(());
    }
    reg(&["delete", key, "/v", value, "/f"])
}

/// Whether the marker says the logon choice was made.
pub fn choice_made(marker_key: &str) -> io::Result<bool> {
    Ok(reg_output(&["query", marker_key, "/v", MARKER])?
        .status
        .success())
}

/// Sets the marker: from now on the window never adds the logon entry by itself.
pub fn record_choice(marker_key: &str) -> io::Result<()> {
    reg(&[
        "add",
        marker_key,
        "/v",
        MARKER,
        "/t",
        "REG_DWORD",
        "/d",
        "1",
        "/f",
    ])
}

/// Whether the logon entry exists.
#[cfg(windows)]
pub fn is_installed() -> io::Result<bool> {
    Ok(read(RUN_KEY, VALUE)?.is_some())
}

#[cfg(unix)]
pub fn is_installed() -> io::Result<bool> {
    autostart_file().try_exists()
}

/// Writes the logon entry for `exe` (the plain [`run_command`]), removes the one of the former
/// helper exe and records the choice. Returns the command written.
pub fn install_in(keys: Keys, exe: &Path) -> io::Result<String> {
    let cmd = run_command(exe);
    write(keys.run, VALUE, &cmd)?;
    delete(keys.run, OLD_VALUE)?;
    record_choice(keys.marker)?;
    Ok(cmd)
}

/// [`install_in`] the real keys.
#[cfg(windows)]
pub fn install(exe: &Path) -> io::Result<String> {
    install_in(KEYS, exe)
}

/// Removes the logon entry (and the former helper's, if still there) and records the choice.
pub fn uninstall_in(keys: Keys) -> io::Result<()> {
    delete(keys.run, VALUE)?;
    delete(keys.run, OLD_VALUE)?;
    record_choice(keys.marker)
}

/// [`uninstall_in`] the real keys.
#[cfg(windows)]
pub fn uninstall() -> io::Result<()> {
    uninstall_in(KEYS)
}

/// What [`on_window_start`] or [`on_background_start`] did to the logon entry.
#[derive(Debug, PartialEq, Eq)]
pub enum FirstStart {
    /// Nothing changed.
    Kept,
    /// Both entries existed: the former helper's was deleted.
    OldRemoved,
    /// The former helper's entry was replaced by `command`, and its options (those not already
    /// set there) were `moved` into `helper.toml`.
    Migrated {
        command: String,
        moved: config::Options,
    },
    /// A first run on this computer: the entry was added with this command.
    Installed(String),
}

/// What the window does to the logon entry at start: settle the former helper's entry (see
/// [`on_background_start`]); otherwise keep what is there, or, when no logon choice was ever
/// made on this computer, add the entry and record that. Never re-adds an entry the user
/// removed: removing it recorded the choice.
pub fn on_window_start(keys: Keys, exe: &Path, helper_toml: &Path) -> io::Result<FirstStart> {
    let settled = on_background_start(keys, exe, helper_toml)?;
    if settled != FirstStart::Kept || read(keys.run, VALUE)?.is_some() || choice_made(keys.marker)?
    {
        return Ok(settled);
    }
    let cmd = run_command(exe);
    write(keys.run, VALUE, &cmd)?;
    record_choice(keys.marker)?;
    Ok(FirstStart::Installed(cmd))
}

/// [`on_window_start`] on the real keys and `helper.toml`.
#[cfg(windows)]
pub fn on_window_start_default(exe: &Path) -> io::Result<FirstStart> {
    on_window_start(KEYS, exe, &config::config_file())
}

/// What the background part does to the logon entry at start: when the former helper's entry
/// exists, delete it if this version's entry exists too, else move it to [`VALUE`] with the
/// plain command and its `--listen`/`--shell` into `helper_toml` (keys already set there win).
/// Either way the choice is recorded. Never adds an entry otherwise: only the window's first run
/// does.
///
/// The options go first: if anything fails, the old entry is still there for the next try.
pub fn on_background_start(keys: Keys, exe: &Path, helper_toml: &Path) -> io::Result<FirstStart> {
    let Some(old) = read(keys.run, OLD_VALUE)? else {
        return Ok(FirstStart::Kept);
    };
    if read(keys.run, VALUE)?.is_some() {
        delete(keys.run, OLD_VALUE)?;
        record_choice(keys.marker)?;
        return Ok(FirstStart::OldRemoved);
    }
    let (listen, shell) = options_of(&old);
    let moved = config::set_options(
        helper_toml,
        &config::Options { listen, shell },
        config::Existing::Keep,
    )?;
    let command = run_command(exe);
    write(keys.run, VALUE, &command)?;
    delete(keys.run, OLD_VALUE)?;
    record_choice(keys.marker)?;
    Ok(FirstStart::Migrated { command, moved })
}

/// [`on_background_start`] on the real keys and `helper.toml`.
#[cfg(windows)]
pub fn on_background_start_default(exe: &Path) -> io::Result<FirstStart> {
    on_background_start(KEYS, exe, &config::config_file())
}

fn reg_output(args: &[&str]) -> io::Result<Output> {
    hidden(Command::new("reg.exe").args(args)).output()
}

fn reg(args: &[&str]) -> io::Result<()> {
    let out = reg_output(args)?;
    if out.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        Err(io::Error::other(format!("reg.exe failed: {}", err.trim())))
    }
}

#[cfg(windows)]
pub(crate) fn hidden(cmd: &mut Command) -> &mut Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW)
}

#[cfg(not(windows))]
pub(crate) fn hidden(cmd: &mut Command) -> &mut Command {
    cmd
}

/// `exe` with `args`, without the variables sessions must not inherit (see `child_env`; the
/// helper started this way passes its environment on to every session), and with
/// `VILICUS_DETACHED` set.
#[cfg_attr(not(windows), allow(dead_code))]
fn detached_command<S: AsRef<OsStr>>(exe: &Path, args: &[S]) -> Command {
    let mut cmd = Command::new(exe);
    cmd.args(args);
    // Background launches and update hand-over need the helper's own exporter.
    let host = args.first().is_some_and(|arg| {
        let arg = arg.as_ref();
        arg == SPAWN_HOST || arg == SESSION_HOST
    });
    for name in crate::child_env::private_vars_for(host) {
        cmd.env_remove(name);
    }
    // Windows hosts rebuild the session environment from the registry too. Keep
    // the switch through both internal hops so the final filter runs again.
    #[cfg(windows)]
    if host && crate::telemetry::enabled() {
        cmd.env("VILICUS_OTEL", "1");
    }
    // Tells the helper not to join this terminal's console (see `attach_console`).
    cmd.env("VILICUS_DETACHED", "1");
    cmd
}

/// Creation flags of a process started without the caller's console and without one of its
/// own.
#[cfg(windows)]
const DETACHED_FLAGS: u32 = {
    use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, DETACHED_PROCESS};
    DETACHED_PROCESS | CREATE_NO_WINDOW
};

/// Creation flags of the background part, in the order [`spawn_background`] tries them: out of
/// the caller's job (one that kills its processes when closed); then, when the job forbids
/// leaving it (access denied, e.g. cargo's), the same inside the job. Never
/// `CREATE_NEW_PROCESS_GROUP`: it disables Ctrl+C for the process and its children, i.e. in
/// every session's shell.
#[cfg(windows)]
const BACKGROUND_FLAGS: [u32; 2] = {
    use windows_sys::Win32::System::Threading::CREATE_BREAKAWAY_FROM_JOB;
    [DETACHED_FLAGS | CREATE_BREAKAWAY_FROM_JOB, DETACHED_FLAGS]
};

/// Creation flags of `spawn-host`, the short-lived process that starts a session host: like
/// `spawn-background`'s, in the caller's job.
#[cfg(windows)]
const SPAWN_HOST_FLAGS: u32 = DETACHED_FLAGS;

/// Creation flags of a session host, in the order [`spawn_host`] tries them: the background
/// part's ([`BACKGROUND_FLAGS`]), so a host leaves the caller's job where allowed and Ctrl+C
/// still reaches its session's shell.
#[cfg(windows)]
const HOST_FLAGS: [u32; 2] = BACKGROUND_FLAGS;

/// How long [`start_host`] waits for `spawn-host` to start a host and report it, and
/// `spawn-host` at most for its starter to let go of the host ([`wait_for_release`]).
#[cfg(windows)]
pub const SPAWN_HOST_TIMEOUT: Duration = Duration::from_secs(10);

/// [`detached_command`] of a process that passes a background part's token override on (the
/// update watcher and the background parts it starts): in the environment, as a command line
/// can be read by other users.
#[cfg(any(windows, test))]
fn command_with_token(exe: &Path, args: &[OsString], token: Option<&str>) -> Command {
    let mut command = detached_command(exe, args);
    if let Some(token) = token {
        command.env("VILICUS_TOKEN", token);
    }
    command
}

/// Starts `exe` with `args` now, with the given creation flags and no standard handles.
#[cfg(windows)]
fn spawn_child<S: AsRef<OsStr>>(exe: &Path, args: &[S], flags: u32) -> io::Result<Child> {
    spawn_detached(detached_command(exe, args), flags)
}

#[cfg(windows)]
fn spawn_detached(mut command: Command, flags: u32) -> io::Result<Child> {
    use std::{os::windows::process::CommandExt, process::Stdio};
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(flags)
        .spawn()
}

/// Calls `spawn` with each set of creation flags in turn until one works. Only access denied
/// (the caller's job doesn't allow breaking away) moves on to the next; any other error, or
/// the last one, is returned.
#[cfg_attr(not(windows), allow(dead_code))]
fn first_allowed<T>(
    attempts: &[u32],
    mut spawn: impl FnMut(u32) -> io::Result<T>,
) -> io::Result<T> {
    let mut last = io::Error::other("no creation flags to try");
    for &flags in attempts {
        match spawn(flags) {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => last = e,
            other => return other,
        }
    }
    Err(last)
}

/// Starts the background part outside this process's tree: `exe spawn-background` starts
/// `exe background` ([`spawn_background`]) and exits at once, so the background part has no
/// parent. "End process tree" or "End task" on the window then leave it and its agents
/// running; so does closing a job the window runs in, if that job allows breaking away (cargo's
/// kill-on-close job does not, so `cargo run` still takes it down).
///
/// Waits for that short-lived process (at most 10 s) to report a failure; the reason is in
/// `helper.log`.
#[cfg(windows)]
pub fn start_background(exe: &Path) -> io::Result<()> {
    let mut child = spawn_child(exe, &[SPAWN_BACKGROUND], DETACHED_FLAGS)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            return match status.success() {
                true => Ok(()),
                false => Err(io::Error::other(format!(
                    "it failed to start ({status}); see helper.log"
                ))),
            };
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    // Still busy starting it: nothing to report yet.
    Ok(())
}

#[cfg(not(windows))]
pub fn start_background(exe: &Path) -> io::Result<()> {
    let status = detached_unix(exe, &[SPAWN_BACKGROUND]).status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "background launcher exited with {status}"
        )))
    }
}

/// The `spawn-background` subcommand: starts `exe background` detached, in its own process
/// group and, where the caller's job allows it, out of that job; then returns at once. The
/// environment is cleaned as for every detached start ([`detached_command`]).
#[cfg(windows)]
pub fn spawn_background(exe: &Path) -> io::Result<()> {
    first_allowed(&BACKGROUND_FLAGS, |flags| {
        spawn_child(exe, &["background"], flags)
    })
    .map(drop)
}

#[cfg(not(windows))]
pub fn spawn_background(exe: &Path) -> io::Result<()> {
    detached_unix(exe, &["background"]).spawn().map(drop)
}

/// Starts `exe` with `args` (`background` and its options) like [`spawn_background`], but
/// directly and returning the child, so the update watcher can wait on that process (no
/// `spawn-background` in between). `token` overrides the one in `helper.toml`.
#[cfg(windows)]
pub fn start_background_process(
    exe: &Path,
    args: &[OsString],
    token: Option<&str>,
) -> io::Result<Child> {
    first_allowed(&BACKGROUND_FLAGS, |flags| {
        spawn_detached(command_with_token(exe, args, token), flags)
    })
}

#[cfg(not(windows))]
pub fn start_background_process(
    _exe: &Path,
    _args: &[OsString],
    _token: Option<&str>,
) -> io::Result<std::process::Child> {
    Err(io::Error::other("only supported on Windows"))
}

/// Starts `from update-watch <args>` detached and, where the caller's job allows it, out of
/// that job, like [`spawn_background`]; returns at once. The watcher outlives the process that
/// starts it (which is about to be replaced). `token` is the background part's override, for the
/// watcher to pass on.
#[cfg(windows)]
pub fn spawn_watcher(from: &Path, args: &[OsString], token: Option<&str>) -> io::Result<()> {
    let mut all: Vec<OsString> = vec!["update-watch".into()];
    all.extend_from_slice(args);
    first_allowed(&BACKGROUND_FLAGS, |flags| {
        spawn_detached(command_with_token(from, &all, token), flags)
    })
    .map(drop)
}

#[cfg(not(windows))]
pub fn spawn_watcher(_from: &Path, _args: &[OsString], _token: Option<&str>) -> io::Result<()> {
    Err(io::Error::other("only supported on Windows"))
}

/// What `spawn-host` and `session-host` take: `--id <id> --pipe <pipe> [--markers <dir>]`.
///
/// A frozen cross-version contract, like channel version 1: after a rebuild an old background
/// part starts hosts from the new exe, so these arguments, the `pid <n>` line and the stdin
/// release of `spawn-host` must stay compatible (add optional arguments only).
pub fn host_args(id: Uuid, pipe: &str, markers: Option<&Path>) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "--id".into(),
        id.to_string().into(),
        "--pipe".into(),
        pipe.into(),
    ];
    if let Some(dir) = markers {
        args.push("--markers".into());
        args.push(dir.into());
    }
    args
}

/// The pid in `spawn-host`'s line `pid <n>`.
#[cfg(any(windows, test))]
fn parse_pid(line: &str) -> Option<u32> {
    line.trim().strip_prefix("pid ")?.parse().ok()
}

/// A session host process started by [`start_host`]. It holds a handle to the process, so the
/// pid can't pass to another process while this lives.
#[cfg(windows)]
#[derive(Debug)]
pub struct HostProcess {
    pid: u32,
    /// `None` if the process was gone before it could be opened.
    handle: Option<OwnedHandle>,
}

#[cfg(windows)]
impl HostProcess {
    pub(crate) fn open(pid: u32) -> HostProcess {
        use std::os::windows::io::FromRawHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        };
        // SAFETY: plain call; a null handle means the process can't be opened (it's gone).
        let raw = unsafe {
            OpenProcess(
                PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                pid,
            )
        };
        HostProcess {
            pid,
            // SAFETY: a process handle of ours, owned (and closed) from here on.
            handle: (!raw.is_null()).then(|| unsafe { OwnedHandle::from_raw_handle(raw) }),
        }
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Whether the process still runs.
    pub fn is_running(&self) -> bool {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::{
            Foundation::WAIT_TIMEOUT, System::Threading::WaitForSingleObject,
        };
        self.handle.as_ref().is_some_and(|handle| {
            // SAFETY: a live process handle of ours; a zero timeout only polls.
            unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) == WAIT_TIMEOUT }
        })
    }

    /// Ends the host and everything it started (its shell and the shell's children), if it
    /// still runs; true if it was ended.
    pub fn end(&self) -> bool {
        self.is_running() && crate::session::kill_tree(self.pid)
    }
}

/// Starts a session host outside this process's tree, the way [`start_background`] starts the
/// background part: `exe spawn-host <args>` starts `exe session-host <args>` ([`spawn_host`]),
/// prints `pid <n>` and holds the host until its stdin closes (at most 10 s), so the host has no
/// parent and survives the end of this process's tree. `args` are the [`host_args`]. Blocking: waits for `spawn-host` (at most
/// 10 s); its failure is an error with its reason.
///
/// `spawn-host` keeps its handle to the host until its standard input closes, and that is
/// closed only once the host is opened here: some handle to the host exists all along, so its
/// pid can't pass to another process, also when the host ends at once.
#[cfg(windows)]
pub fn start_host(exe: &Path, args: &[OsString]) -> io::Result<HostProcess> {
    use std::{
        io::{BufRead, BufReader},
        os::windows::process::CommandExt,
        process::Stdio,
        sync::mpsc,
    };
    let mut child = detached_command(exe, &[SPAWN_HOST])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(SPAWN_HOST_FLAGS)
        .spawn()?;
    // Closing it releases `spawn-host` (see `wait_for_release`).
    let release = child.stdin.take();
    let stdout = child.stdout.take().expect("stdout is piped");
    // Only its first line (`pid <n>`, or `error: <why>`) is read: that needs no end of the
    // output, which a process that inherited the pipe could hold off.
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = BufReader::new(stdout).read_line(&mut line);
        let _ = tx.send(line);
    });
    let deadline = Instant::now() + SPAWN_HOST_TIMEOUT;
    let line = rx.recv_timeout(SPAWN_HOST_TIMEOUT).unwrap_or_default();
    // Opened while `spawn-host` still holds the host, then `spawn-host` may let go. It lets go
    // only once released, so if it still runs now, the pid was the host's at the open.
    let process = parse_pid(&line).map(HostProcess::open);
    let held = child.try_wait()?.is_none();
    drop(release);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "{SPAWN_HOST} didn't finish within {} s",
                    SPAWN_HOST_TIMEOUT.as_secs()
                ),
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let line = line.trim();
    if !status.success() {
        return Err(io::Error::other(match line.strip_prefix("error: ") {
            Some(why) => format!("{SPAWN_HOST} failed ({status}): {why}"),
            None => format!("{SPAWN_HOST} failed ({status})"),
        }));
    }
    match process {
        Some(process) if held => Ok(process),
        // Its pid may belong to another process by now; the host, if it runs, is refused by
        // the registry and ends.
        Some(_) => Err(io::Error::other(format!(
            "{SPAWN_HOST} let go of its host before it was opened"
        ))),
        None => Err(io::Error::other(format!(
            "{SPAWN_HOST} said {line:?} instead of its host's pid"
        ))),
    }
}

/// The `spawn-host` subcommand: starts `exe session-host <args>` detached, with no standard
/// handles and, where the caller's job allows it, out of that job; returns it at once. The
/// environment is cleaned as for every detached start ([`detached_command`]). Keep the child
/// (its handle keeps the host's pid) until the starter holds a handle of its own
/// ([`wait_for_release`]).
#[cfg(windows)]
pub fn spawn_host(exe: &Path, args: &[OsString]) -> io::Result<Child> {
    // This process's input and output are pipes of its starter: the host must not inherit
    // them (processes start with handle inheritance), or they would stay open as long as the
    // host.
    keep_std_handles_private();
    let mut all = vec![OsString::from(SESSION_HOST)];
    all.extend_from_slice(args);
    first_allowed(&HOST_FLAGS, |flags| spawn_child(exe, &all, flags))
}

/// Waits until `input` ends, for at most `timeout`; false on the timeout. `spawn-host` waits
/// so on its standard input after printing the host's pid: its starter closes it once it
/// holds a handle to the host ([`start_host`]), so the pid stays the host's until then.
#[cfg(windows)]
pub fn wait_for_release(input: impl io::Read + Send + 'static, timeout: Duration) -> bool {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = io::copy(&mut { input }, &mut io::sink());
        let _ = tx.send(());
    });
    rx.recv_timeout(timeout).is_ok()
}

/// Makes this process's standard handles non-inheritable: no process it starts keeps them.
#[cfg(windows)]
fn keep_std_handles_private() {
    use windows_sys::Win32::{
        Foundation::{HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation},
        System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
    };
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: plain Win32 calls; a missing handle is skipped.
        unsafe {
            let handle = GetStdHandle(which);
            if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    use std::fs;

    #[test]
    fn run_command_is_the_plain_background_mode() {
        // The options live in helper.toml, so every way of starting the background part
        // (logon, window, install) gets the same ones.
        assert_eq!(
            run_command(Path::new(r"C:\Program Files\vilicus\vilicus.exe")),
            r#""C:\Program Files\vilicus\vilicus.exe" background"#
        );
    }

    #[test]
    fn options_of_old_and_new_commands() {
        assert_eq!(
            options_of(
                r#""C:\v\vilicus-helper.exe" run --listen 100.64.0.5:7777 --shell "C:\Program Files\PowerShell\7\pwsh.exe""#
            ),
            (
                Some("100.64.0.5:7777".to_string()),
                Some(r"C:\Program Files\PowerShell\7\pwsh.exe".to_string())
            )
        );
        assert_eq!(options_of(r#""C:\v\vilicus-helper.exe" run"#), (None, None));
        assert_eq!(
            options_of(r#""C:\v\vilicus.exe" background --listen 1.2.3.4:7777"#),
            (Some("1.2.3.4:7777".to_string()), None)
        );
    }

    /// Scratch registry keys (a `Run` key and a marker key under one root, named after the
    /// process and the test) and a scratch `helper.toml`, all deleted when dropped, even on
    /// failure.
    #[cfg(windows)]
    struct Scratch {
        root: String,
        run: String,
        marker: String,
        dir: tempfile::TempDir,
    }

    #[cfg(windows)]
    impl Scratch {
        fn new(test: &str) -> Self {
            let root = format!(r"HKCU\Software\VilicusTest{}{test}", std::process::id());
            Scratch {
                run: format!(r"{root}\Run"),
                marker: format!(r"{root}\Vilicus"),
                root,
                dir: tempfile::tempdir().unwrap(),
            }
        }

        fn keys(&self) -> Keys<'_> {
            Keys {
                run: &self.run,
                marker: &self.marker,
            }
        }

        fn helper_toml(&self) -> std::path::PathBuf {
            self.dir.path().join("helper.toml")
        }
    }

    #[cfg(windows)]
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = reg(&["delete", &self.root, "/f"]);
        }
    }

    #[cfg(windows)]
    const EXE: &str = r"C:\v\vilicus.exe";
    #[cfg(windows)]
    const PLAIN: &str = r#""C:\v\vilicus.exe" background"#;
    #[cfg(windows)]
    const OLD_WITH_OPTIONS: &str = r#""C:\old\vilicus-helper.exe" run --listen 100.64.0.5:7777 --shell "C:\Program Files\PowerShell\7\pwsh.exe""#;
    #[cfg(windows)]
    const PWSH: &str = r"C:\Program Files\PowerShell\7\pwsh.exe";

    #[cfg(windows)]
    fn options(listen: Option<&str>, shell: Option<&str>) -> config::Options {
        config::Options {
            listen: listen.map(String::from),
            shell: shell.map(String::from),
        }
    }

    #[cfg(windows)]
    #[test]
    fn the_first_window_start_installs_and_records_the_choice() {
        let s = Scratch::new("FirstRun");
        let exe = Path::new(EXE);
        assert!(!choice_made(&s.marker).unwrap());
        match on_window_start(s.keys(), exe, &s.helper_toml()).unwrap() {
            FirstStart::Installed(cmd) => assert_eq!(cmd, PLAIN),
            other => panic!("expected Installed, got {other:?}"),
        }
        assert_eq!(read(&s.run, VALUE).unwrap().as_deref(), Some(PLAIN));
        assert!(choice_made(&s.marker).unwrap());
        // Later starts keep it.
        assert_eq!(
            on_window_start(s.keys(), exe, &s.helper_toml()).unwrap(),
            FirstStart::Kept
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_recorded_choice_without_an_entry_is_kept() {
        // E.g. turned off in the tray: the window must never add it back.
        let s = Scratch::new("Off");
        record_choice(&s.marker).unwrap();
        assert_eq!(
            on_window_start(s.keys(), Path::new(EXE), &s.helper_toml()).unwrap(),
            FirstStart::Kept
        );
        assert_eq!(read(&s.run, VALUE).unwrap(), None);
    }

    #[cfg(windows)]
    #[test]
    fn the_window_migrates_an_old_entry_and_its_options() {
        let s = Scratch::new("WindowMigrates");
        // Keys already in helper.toml win over the old entry's; the token stays.
        fs::write(
            s.helper_toml(),
            "token = \"abc\"\nlisten = \"9.9.9.9:7777\"\n",
        )
        .unwrap();
        write(&s.run, OLD_VALUE, OLD_WITH_OPTIONS).unwrap();
        match on_window_start(s.keys(), Path::new(EXE), &s.helper_toml()).unwrap() {
            FirstStart::Migrated { command, moved } => {
                assert_eq!(command, PLAIN);
                assert_eq!(moved, options(None, Some(PWSH)));
            }
            other => panic!("expected Migrated, got {other:?}"),
        }
        assert_eq!(read(&s.run, VALUE).unwrap().as_deref(), Some(PLAIN));
        assert_eq!(read(&s.run, OLD_VALUE).unwrap(), None);
        assert!(choice_made(&s.marker).unwrap());
        assert_eq!(
            config::load_options(&s.helper_toml()).unwrap(),
            options(Some("9.9.9.9:7777"), Some(PWSH))
        );
        assert_eq!(
            config::load_or_create_token(&s.helper_toml()).unwrap(),
            ("abc".into(), false)
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_shell_path_with_any_letters_survives_the_migration() {
        let s = Scratch::new("Letters");
        let shell = r"C:\Users\Jürgen 日本\pwsh.exe";
        let old = format!(r#""C:\old\vilicus-helper.exe" run --shell "{shell}""#);
        write(&s.run, OLD_VALUE, &old).unwrap();
        on_background_start(s.keys(), Path::new(EXE), &s.helper_toml()).unwrap();
        assert_eq!(
            config::load_options(&s.helper_toml()).unwrap(),
            options(None, Some(shell))
        );
    }

    #[cfg(windows)]
    #[test]
    fn an_old_entry_without_options_leaves_helper_toml_alone() {
        let s = Scratch::new("NoOptions");
        write(&s.run, OLD_VALUE, r#""C:\old\vilicus-helper.exe" run"#).unwrap();
        match on_window_start(s.keys(), Path::new(EXE), &s.helper_toml()).unwrap() {
            FirstStart::Migrated { command, moved } => {
                assert_eq!(command, PLAIN);
                assert_eq!(moved, config::Options::default());
            }
            other => panic!("expected Migrated, got {other:?}"),
        }
        assert!(!s.helper_toml().exists());
    }

    #[cfg(windows)]
    #[test]
    fn with_both_entries_the_old_one_is_deleted() {
        let s = Scratch::new("Both");
        let exe = Path::new(EXE);
        for start in [on_window_start, on_background_start] {
            write(&s.run, VALUE, PLAIN).unwrap();
            write(&s.run, OLD_VALUE, OLD_WITH_OPTIONS).unwrap();
            assert_eq!(
                start(s.keys(), exe, &s.helper_toml()).unwrap(),
                FirstStart::OldRemoved
            );
            assert_eq!(read(&s.run, VALUE).unwrap().as_deref(), Some(PLAIN));
            assert_eq!(read(&s.run, OLD_VALUE).unwrap(), None);
            assert!(choice_made(&s.marker).unwrap());
        }
    }

    #[cfg(windows)]
    #[test]
    fn the_background_part_migrates_but_never_installs() {
        let s = Scratch::new("Background");
        let exe = Path::new(EXE);
        // Nothing there and no choice made: the background part adds nothing.
        assert_eq!(
            on_background_start(s.keys(), exe, &s.helper_toml()).unwrap(),
            FirstStart::Kept
        );
        assert_eq!(read(&s.run, VALUE).unwrap(), None);
        assert!(!choice_made(&s.marker).unwrap());

        // An old entry: moved, its options into helper.toml (created with a token), marked.
        write(&s.run, OLD_VALUE, OLD_WITH_OPTIONS).unwrap();
        match on_background_start(s.keys(), exe, &s.helper_toml()).unwrap() {
            FirstStart::Migrated { command, moved } => {
                assert_eq!(command, PLAIN);
                assert_eq!(moved, options(Some("100.64.0.5:7777"), Some(PWSH)));
            }
            other => panic!("expected Migrated, got {other:?}"),
        }
        assert_eq!(read(&s.run, VALUE).unwrap().as_deref(), Some(PLAIN));
        assert_eq!(read(&s.run, OLD_VALUE).unwrap(), None);
        assert!(choice_made(&s.marker).unwrap());
        assert_eq!(
            config::load_options(&s.helper_toml()).unwrap(),
            options(Some("100.64.0.5:7777"), Some(PWSH))
        );
        assert_eq!(
            config::load_or_create_token(&s.helper_toml())
                .unwrap()
                .0
                .len(),
            64
        );
    }

    #[cfg(windows)]
    #[test]
    fn install_and_uninstall_record_the_choice() {
        let s = Scratch::new("Install");
        write(&s.run, OLD_VALUE, OLD_WITH_OPTIONS).unwrap();
        assert_eq!(install_in(s.keys(), Path::new(EXE)).unwrap(), PLAIN);
        assert_eq!(read(&s.run, VALUE).unwrap().as_deref(), Some(PLAIN));
        assert_eq!(read(&s.run, OLD_VALUE).unwrap(), None);
        assert!(choice_made(&s.marker).unwrap());

        let s = Scratch::new("Uninstall");
        write(&s.run, VALUE, PLAIN).unwrap();
        write(&s.run, OLD_VALUE, OLD_WITH_OPTIONS).unwrap();
        uninstall_in(s.keys()).unwrap();
        assert_eq!(read(&s.run, VALUE).unwrap(), None);
        assert_eq!(read(&s.run, OLD_VALUE).unwrap(), None);
        assert!(choice_made(&s.marker).unwrap());
    }

    #[cfg(windows)]
    #[test]
    fn the_background_part_leaves_the_job_if_allowed() {
        use windows_sys::Win32::System::Threading::{
            CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW, DETACHED_PROCESS,
        };
        let base = DETACHED_PROCESS | CREATE_NO_WINDOW;
        assert_eq!(BACKGROUND_FLAGS, [base | CREATE_BREAKAWAY_FROM_JOB, base]);
        assert_eq!(DETACHED_FLAGS, DETACHED_PROCESS | CREATE_NO_WINDOW);
    }

    #[cfg(windows)]
    #[test]
    fn host_start_uses_the_background_flags_and_never_a_new_process_group() {
        use windows_sys::Win32::System::Threading::{
            CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW, DETACHED_PROCESS,
        };
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        let base = DETACHED_PROCESS | CREATE_NO_WINDOW;
        // `spawn-host` runs detached in the caller's job; it starts `session-host` out of that
        // job when the job allows it, exactly like the background part.
        assert_eq!(SPAWN_HOST_FLAGS, base);
        assert_eq!(HOST_FLAGS, [base | CREATE_BREAKAWAY_FROM_JOB, base]);
        assert_eq!(HOST_FLAGS, BACKGROUND_FLAGS);
        for flags in HOST_FLAGS.into_iter().chain([SPAWN_HOST_FLAGS]) {
            assert_eq!(flags & CREATE_NEW_PROCESS_GROUP, 0, "{flags:#x}");
        }
    }

    #[test]
    fn the_host_pid_line_is_read() {
        assert_eq!(parse_pid("pid 1234\r\n"), Some(1234));
        assert_eq!(parse_pid("pid 1234"), Some(1234));
        assert_eq!(parse_pid("pid x"), None);
        assert_eq!(parse_pid("error: access denied"), None);
        assert_eq!(parse_pid(""), None);
    }

    #[test]
    fn host_args_name_the_session_the_pipe_and_the_markers() {
        let id = uuid::Uuid::new_v4();
        assert_eq!(
            host_args(id, r"\\.\pipe\p", Some(Path::new(r"C:\m"))),
            [
                "--id",
                &id.to_string(),
                "--pipe",
                r"\\.\pipe\p",
                "--markers",
                r"C:\m"
            ]
            .map(std::ffi::OsString::from)
        );
        assert_eq!(
            host_args(id, r"\\.\pipe\p", None),
            ["--id", &id.to_string(), "--pipe", r"\\.\pipe\p"].map(std::ffi::OsString::from)
        );
    }

    #[cfg(windows)]
    #[test]
    fn start_host_reports_a_failed_spawn_host() {
        // `whoami spawn-host …` exits with an error, as a failing `spawn-host` would.
        let args = host_args(uuid::Uuid::new_v4(), r"\\.\pipe\vilicus-test-none", None);
        let e = start_host(&whoami(), &args).unwrap_err();
        assert!(e.to_string().contains("spawn-host failed"), "{e}");
    }

    #[cfg(windows)]
    #[test]
    fn spawn_host_starts_the_process_in_or_out_of_the_job() {
        // Inside cargo's job this takes the fallback for real; `whoami session-host` then
        // exits at once.
        let mut host = spawn_host(&whoami(), &[]).unwrap();
        assert!(!host.wait().unwrap().success());
    }

    #[cfg(windows)]
    #[test]
    fn spawn_host_is_released_when_its_input_closes() {
        let (input, release) = io::pipe().unwrap();
        let waiting = std::thread::spawn(|| wait_for_release(input, Duration::from_secs(30)));
        std::thread::sleep(Duration::from_millis(100));
        assert!(!waiting.is_finished(), "released while the input is open");
        drop(release);
        assert!(waiting.join().unwrap());
        // A starter that never lets go: the wait ends anyway.
        let (input, _held) = io::pipe().unwrap();
        assert!(!wait_for_release(input, Duration::from_millis(100)));
    }

    #[cfg(windows)]
    #[test]
    fn a_host_process_is_ended_with_its_tree_only_while_it_runs() {
        use std::process::Stdio;
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let ping = Path::new(&root).join(r"System32\PING.EXE");
        // A harmless process of this test that runs for a while.
        let mut child = hidden(Command::new(ping).args(["-n", "30", "127.0.0.1"]))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let host = HostProcess::open(child.id());
        assert_eq!(host.pid(), child.id());
        assert!(host.is_running());
        assert!(host.end());
        assert!(!child.wait().unwrap().success());
        assert!(!host.is_running());
        // Never again once it is gone: its pid may belong to another process by now.
        assert!(!host.end());
    }

    #[cfg(windows)]
    #[test]
    fn no_flag_set_creates_a_new_process_group() {
        // CREATE_NEW_PROCESS_GROUP implicitly disables Ctrl+C for the new process, and its
        // children inherit that: every session's shell would ignore Ctrl+C (`ping -t`).
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        for flags in BACKGROUND_FLAGS.into_iter().chain([DETACHED_FLAGS]) {
            assert_eq!(flags & CREATE_NEW_PROCESS_GROUP, 0, "{flags:#x}");
        }
    }

    /// A harmless exe that rejects any argument and exits at once.
    #[cfg(windows)]
    fn whoami() -> std::path::PathBuf {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        Path::new(&root).join(r"System32\whoami.exe")
    }

    #[cfg(windows)]
    #[test]
    fn spawn_background_starts_the_process_in_or_out_of_the_job() {
        // Tests run inside cargo's job, which forbids breaking away (access denied): this
        // takes the fallback for real.
        spawn_background(&whoami()).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn start_background_reports_a_failed_start() {
        // `whoami spawn-background` exits with an error, as a failing `spawn-background` would.
        let e = start_background(&whoami()).unwrap_err();
        assert!(e.to_string().contains("helper.log"), "{e}");
    }

    #[test]
    fn spawning_falls_back_only_when_access_is_denied() {
        let denied = || io::Error::from(io::ErrorKind::PermissionDenied);
        // The first set works: the second is never tried.
        let mut tried = Vec::new();
        let r = first_allowed(&[1, 2], |f| {
            tried.push(f);
            Ok(f)
        });
        assert_eq!((r.unwrap(), tried), (1, vec![1]));
        // The job forbids breaking away: the next set.
        let mut tried = Vec::new();
        let r = first_allowed(&[1, 2], |f| {
            tried.push(f);
            if f == 1 { Err(denied()) } else { Ok(f) }
        });
        assert_eq!((r.unwrap(), tried), (2, vec![1, 2]));
        // Any other error is final.
        let mut tried = Vec::new();
        let r: io::Result<u32> = first_allowed(&[1, 2], |f| {
            tried.push(f);
            Err(io::Error::from(io::ErrorKind::NotFound))
        });
        assert_eq!(r.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(tried, vec![1]);
        // Denied every time: the last error.
        let r: io::Result<u32> = first_allowed(&[1, 2], |_| Err(denied()));
        assert_eq!(r.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn a_token_override_is_passed_on_in_the_environment_only() {
        let args = ["background".into(), "--listen=1.2.3.4:7777".into()];
        let token = |cmd: &Command| {
            cmd.get_envs()
                .find(|(name, _)| *name == "VILICUS_TOKEN")
                .and_then(|(_, value)| value.map(|v| v.to_owned()))
        };
        let cmd = command_with_token(Path::new("v.exe"), &args, Some("secret123abc"));
        assert_eq!(token(&cmd), Some("secret123abc".into()));
        assert!(cmd.get_args().eq(args.iter()));
        // None given: the background part reads helper.toml, whatever this process inherited.
        let cmd = command_with_token(Path::new("v.exe"), &args, None);
        assert_eq!(token(&cmd), None);
    }

    #[test]
    fn detached_helper_does_not_inherit_private_variables() {
        // SAFETY: Windows' environment block is synchronised, and these names are read by no
        // other test.
        unsafe {
            std::env::set_var("CLAUDE_CODE_CHILD_AUTOSTART_TEST", "1");
            std::env::set_var("CLAUDE_CODE_AUTOSTART_SETTING_TEST", "1");
            std::env::set_var("VILICUS_TOKEN", "t");
        }
        let cmd = detached_command(Path::new("helper.exe"), &["background"]);
        let envs: Vec<_> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().to_ascii_uppercase(),
                    v.map(|v| v.to_owned()),
                )
            })
            .collect();
        for removed in ["CLAUDE_CODE_CHILD_AUTOSTART_TEST", "VILICUS_TOKEN"] {
            assert!(
                envs.contains(&(removed.into(), None)),
                "{removed}: {envs:?}"
            );
        }
        // A Claude Code setting is inherited unchanged (not touched by the command at all).
        assert!(
            !envs
                .iter()
                .any(|(k, _)| k == "CLAUDE_CODE_AUTOSTART_SETTING_TEST"),
            "{envs:?}"
        );
        assert!(
            envs.contains(&("VILICUS_DETACHED".into(), Some("1".into()))),
            "{envs:?}"
        );
    }
}

#[cfg(unix)]
fn detached_unix<S: AsRef<OsStr>>(exe: &Path, args: &[S]) -> Command {
    use std::{os::unix::process::CommandExt, process::Stdio};
    let mut command = detached_command(exe, args);
    // SAFETY: setsid is async-signal-safe and is called before exec in the child.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

#[cfg(unix)]
#[derive(Debug)]
pub struct HostProcess {
    pid: u32,
    child: std::sync::Arc<std::sync::Mutex<std::process::Child>>,
}

#[cfg(unix)]
impl HostProcess {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn is_running(&self) -> bool {
        matches!(self.child.lock().unwrap().try_wait(), Ok(None))
    }

    pub fn end(&self) -> bool {
        let mut child = self.child.lock().unwrap();
        matches!(child.try_wait(), Ok(None)) && child.kill().is_ok()
    }
}

#[cfg(unix)]
pub fn start_host(exe: &Path, args: &[OsString]) -> io::Result<HostProcess> {
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };
    let child = detached_unix(exe, &[SESSION_HOST]).args(args).spawn()?;
    let pid = child.id();
    let child = Arc::new(Mutex::new(child));
    let reaper = child.clone();
    std::thread::spawn(move || {
        while matches!(reaper.lock().unwrap().try_wait(), Ok(None)) {
            std::thread::sleep(Duration::from_secs(1));
        }
    });
    Ok(HostProcess { pid, child })
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn install(exe: &Path) -> io::Result<String> {
    install_desktop_entry(exe, &autostart_file(), &autostart_icon())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn install_desktop_entry(exe: &Path, path: &Path, icon: &Path) -> io::Result<String> {
    let executable = exe
        .to_str()
        .ok_or_else(|| io::Error::other("executable path is not UTF-8"))?;
    if executable.contains(['\n', '\r']) {
        return Err(io::Error::other("executable path contains a newline"));
    }
    // Exec quoting and desktop-file string escaping are separate layers.
    let quoted = executable
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('`', "\\`")
        .replace('$', "\\$")
        .replace('%', "%%");
    let command = format!("\"{}\" background", quoted.replace('\\', "\\\\"));
    // The Icon key is a desktop string, not an Exec argument. Spaces are literal.
    let icon_path = icon
        .to_str()
        .filter(|s| !s.contains(['\n', '\r']))
        .ok_or_else(|| io::Error::other("invalid desktop icon path"))?
        .replace('\\', "\\\\");
    std::fs::create_dir_all(path.parent().unwrap())?;
    std::fs::create_dir_all(icon.parent().unwrap())?;
    config::write_atomic(icon, crate::icon::SVG)?;
    config::write_atomic(
        path,
        &format!(
            "[Desktop Entry]\nType=Application\nName=Vilicus\nIcon={icon_path}\nExec={command}\nTerminal=false\n"
        ),
    )?;
    Ok(command)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn autostart_file() -> std::path::PathBuf {
    crate::unix::xdg("XDG_CONFIG_HOME", ".config").join("autostart/vilicus.desktop")
}

#[cfg(all(unix, not(target_os = "macos")))]
fn autostart_icon() -> std::path::PathBuf {
    config::config_dir().join("autostart-icon.svg")
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn uninstall() -> io::Result<()> {
    for path in [autostart_file(), autostart_icon()] {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            result => result?,
        }
    }
    Ok(())
}

#[cfg(all(test, unix, not(target_os = "macos")))]
#[test]
fn desktop_entry_uses_the_installed_icon() {
    let dir = tempfile::tempdir().unwrap();
    let entry = dir.path().join("autostart/vilicus.desktop");
    let icon = dir.path().join("user config/vilicus/autostart-icon.svg");
    let exe = dir.path().join("my apps/vilicus");
    let command = install_desktop_entry(&exe, &entry, &icon).unwrap();
    let text = std::fs::read_to_string(entry).unwrap();
    assert!(text.contains(&format!("\nIcon={}\n", icon.display())));
    assert!(text.contains(&format!("\nExec={command}\n")));
    assert_eq!(std::fs::read_to_string(icon).unwrap(), crate::icon::SVG);
}

#[cfg(target_os = "macos")]
const LAUNCH_AGENT_LABEL: &str = "io.github.drussilla.vilicus";

#[cfg(target_os = "macos")]
pub fn install(exe: &Path) -> io::Result<String> {
    install_launch_agent(exe, &autostart_file())
}

#[cfg(target_os = "macos")]
fn install_launch_agent(exe: &Path, path: &Path) -> io::Result<String> {
    let executable = exe
        .to_str()
        .ok_or_else(|| io::Error::other("executable path is not UTF-8"))?;
    if executable.contains(['\n', '\r', '\0']) {
        return Err(io::Error::other(
            "executable path contains a control character",
        ));
    }
    let escaped = executable
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;");
    std::fs::create_dir_all(path.parent().unwrap())?;
    let plist = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \t<key>Label</key>\n\
         \t<string>{LAUNCH_AGENT_LABEL}</string>\n\
         \t<key>ProgramArguments</key>\n\
         \t<array>\n\
         \t\t<string>{escaped}</string>\n\
         \t\t<string>background</string>\n\
         \t</array>\n\
         \t<key>RunAtLoad</key>\n\
         \t<true/>\n\
         \t<key>LimitLoadToSessionType</key>\n\
         \t<string>Aqua</string>\n\
         \t<key>ProcessType</key>\n\
         \t<string>Interactive</string>\n\
         </dict>\n\
         </plist>\n"
    );
    config::write_atomic(path, &plist)?;
    Ok(run_command(exe))
}

#[cfg(target_os = "macos")]
fn autostart_file() -> std::path::PathBuf {
    std::env::home_dir()
        .expect("cannot determine home directory")
        .join("Library/LaunchAgents")
        .join(format!("{LAUNCH_AGENT_LABEL}.plist"))
}

#[cfg(target_os = "macos")]
pub fn uninstall() -> io::Result<()> {
    match std::fs::remove_file(autostart_file()) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn launch_agent_plist_escapes_executable_path() {
    let dir = tempfile::tempdir().unwrap();
    let plist = dir
        .path()
        .join("LaunchAgents/io.github.drussilla.vilicus.plist");
    let exe = dir.path().join("My Apps & <Tools>/vilicus's \"bin\"");
    let command = install_launch_agent(&exe, &plist).unwrap();
    assert_eq!(command, run_command(&exe));
    let text = std::fs::read_to_string(&plist).unwrap();
    assert!(text.contains("<string>io.github.drussilla.vilicus</string>"));
    assert!(text.contains("&amp; &lt;Tools&gt;/vilicus&apos;s &quot;bin&quot;</string>"));
    assert!(text.contains("<string>background</string>"));
    assert!(text.contains("<key>RunAtLoad</key>\n\t<true/>"));
    assert!(text.contains("<string>Interactive</string>"));
}

#[cfg(unix)]
pub fn on_window_start_default(_exe: &Path) -> io::Result<FirstStart> {
    Ok(FirstStart::Kept)
}
