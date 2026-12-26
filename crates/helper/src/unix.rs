//! Per-user Unix paths and process information shared by the helper's Linux and macOS backends.

use std::{
    fs, io,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

pub fn uid() -> u32 {
    // SAFETY: geteuid takes no arguments.
    unsafe { libc::geteuid() }
}

pub fn xdg(variable: &str, fallback: &str) -> PathBuf {
    std::env::var_os(variable)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| {
            std::env::home_dir()
                .expect("cannot determine home directory")
                .join(fallback)
        })
}

pub fn hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: buf is writable for its full length.
    let ok = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if ok != 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let raw = std::str::from_utf8(&buf[..end]).ok()?.trim();
    #[cfg(target_os = "macos")]
    let raw = raw
        .strip_suffix(".local")
        .filter(|prefix| !prefix.is_empty())
        .unwrap_or(raw);
    (!raw.is_empty()).then(|| raw.to_owned())
}

/// GUI and LaunchAgent starts on macOS inherit a minimal system PATH without Homebrew or
/// per-user CLI locations. Append existing standard directories that are not already present.
#[cfg(target_os = "macos")]
pub fn augment_path(env: &mut Vec<(String, String)>) {
    let home = env
        .iter()
        .find(|(k, _)| k == "HOME")
        .map(|(_, v)| PathBuf::from(v))
        .or_else(std::env::home_dir);
    let mut extras = vec![
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/opt/homebrew/sbin"),
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/usr/local/sbin"),
    ];
    if let Some(home) = home {
        extras.push(home.join(".local/bin"));
        extras.push(home.join(".cargo/bin"));
    }
    let current = env
        .iter()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| v.as_str())
        .unwrap_or_default();
    let mut paths: Vec<PathBuf> = std::env::split_paths(current)
        .filter(|p| !p.as_os_str().is_empty())
        .collect();
    let mut changed = false;
    for dir in extras {
        if !paths.contains(&dir) && dir.is_dir() {
            paths.push(dir);
            changed = true;
        }
    }
    if changed
        && let Ok(joined) = std::env::join_paths(&paths)
        && let Ok(value) = joined.into_string()
    {
        if let Some((_, existing)) = env.iter_mut().find(|(k, _)| k == "PATH") {
            *existing = value;
        } else {
            env.push(("PATH".into(), value));
        }
    }
}

/// Protect the helper's state, including logs and spool files written by older builds.
pub fn private_state_dir(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let handle = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)?;
    let meta = handle.metadata()?;
    if meta.uid() != uid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unexpected Vilicus state directory owner",
        ));
    }
    if meta.mode() & 0o077 != 0 {
        handle.set_permissions(fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub fn runtime_dir() -> io::Result<PathBuf> {
    if let Some(dir) = crate::onboarding_test::directory() {
        return Ok(dir.to_owned());
    }
    // Keep the socket paths short enough for sockaddr_un, even with a long home path.
    let uid = uid();
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute() && dir.as_os_str().len() <= 45)
        .map(|dir| dir.join("vilicus"))
        .unwrap_or_else(|| PathBuf::from(format!("/tmp/vilicus-{uid}")));
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let metadata = fs::symlink_metadata(&dir)?;
    if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsafe Vilicus runtime directory",
        ));
    }
    Ok(dir)
}

pub struct Process {
    pub parent: u32,
    /// The process session: its leader's pid.
    pub session: u32,
    pub started: u64,
    pub state: u8,
}

/// The running processes of process session `session` except its leader: pid and start time.
pub fn session_members(session: u32) -> Vec<(u32, u64)> {
    all_pids()
        .into_iter()
        .filter(|pid| *pid != session)
        .filter_map(|pid| Some((pid, process(pid)?)))
        .filter(|(_, p)| p.session == session && !matches!(p.state, b'Z' | b'X'))
        .map(|(pid, p)| (pid, p.started))
        .collect()
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    pub fn all_pids() -> Vec<u32> {
        let Ok(entries) = fs::read_dir("/proc") else {
            return Vec::new();
        };
        entries
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .collect()
    }

    pub fn process(pid: u32) -> Option<Process> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The parenthesized name may contain both spaces and closing parentheses.
        let (_, fields) = stat.rsplit_once(')')?;
        let mut fields = fields.split_whitespace();
        Some(Process {
            state: *fields.next()?.as_bytes().first()?,
            parent: fields.next()?.parse().ok()?,
            session: fields.nth(1)?.parse().ok()?,
            started: fields.nth(15)?.parse().ok()?,
        })
    }

    pub fn process_exe(pid: u32) -> Option<PathBuf> {
        fs::read_link(format!("/proc/{pid}/exe")).ok()
    }

    pub fn process_cwd(pid: u32) -> Option<PathBuf> {
        fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }

    pub fn child_pids(parent: u32) -> Option<Vec<u32>> {
        // Linux lists children per thread. An agent launcher can spawn from a worker
        // thread, and the hook needs the children of the whole process.
        let mut children = Vec::new();
        for task in fs::read_dir(format!("/proc/{parent}/task")).ok()? {
            let path = task.ok()?.path().join("children");
            let list = fs::read_to_string(path).ok()?;
            for pid in list.split_whitespace() {
                children.push(pid.parse().ok()?);
            }
        }
        children.sort_unstable();
        children.dedup();
        Some(children)
    }

    /// Kills process `pid`, started at `started`, if it is still that one, in `session`.
    pub fn kill_member(session: u32, pid: u32, started: u64) {
        // SAFETY: a plain call; without a signal it only opens the process.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        let Some(fd) = i32::try_from(fd).ok().filter(|fd| *fd >= 0) else {
            return;
        };
        // SAFETY: just opened, and owned by nothing else.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        // Checked after opening: whatever gets the pid later, `fd` stays this process.
        if process(pid).is_some_and(|p| p.session == session && p.started == started) {
            // SAFETY: `fd` is a valid pidfd, and a null siginfo is allowed.
            unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    fd.as_raw_fd(),
                    libc::SIGKILL,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                )
            };
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::{
        ffi::OsStr,
        mem::{MaybeUninit, size_of},
        os::unix::ffi::OsStrExt,
    };

    const PROC_ALL_PIDS: u32 = 1;
    const PROC_PPID_ONLY: u32 = 6;
    const PROC_PIDTBSDINFO: libc::c_int = 3;
    const PROC_PIDVNODEPATHINFO: libc::c_int = 9;
    const PROC_PIDPATHINFO_MAXSIZE: u32 = 4096;
    const SZOMB: u32 = 5;

    unsafe extern "C" {
        fn proc_listpids(
            kind: u32,
            typeinfo: u32,
            buffer: *mut libc::c_void,
            buffersize: libc::c_int,
        ) -> libc::c_int;
        fn proc_pidinfo(
            pid: libc::c_int,
            flavor: libc::c_int,
            arg: u64,
            buffer: *mut libc::c_void,
            buffersize: libc::c_int,
        ) -> libc::c_int;
        fn proc_pidpath(
            pid: libc::c_int,
            buffer: *mut libc::c_void,
            buffersize: u32,
        ) -> libc::c_int;
    }

    fn list_pids(kind: u32, info: u32) -> Option<Vec<u32>> {
        // SAFETY: null buffer queries the current byte count needed.
        let estimated = unsafe { proc_listpids(kind, info, std::ptr::null_mut(), 0) };
        if estimated < 0 {
            return None;
        }
        let count = (estimated as usize / size_of::<libc::c_int>()).saturating_add(64);
        let mut raw = vec![0 as libc::c_int; count];
        let bytes = i32::try_from(raw.len() * size_of::<libc::c_int>()).ok()?;
        // SAFETY: `raw` is writable for `bytes` bytes.
        let used = unsafe { proc_listpids(kind, info, raw.as_mut_ptr().cast(), bytes) };
        if used < 0 {
            return None;
        }
        let n = (used as usize / size_of::<libc::c_int>()).min(raw.len());
        let mut pids: Vec<u32> = raw[..n]
            .iter()
            .filter_map(|&pid| u32::try_from(pid).ok().filter(|&p| p > 0))
            .collect();
        pids.sort_unstable();
        pids.dedup();
        Some(pids)
    }

    pub fn all_pids() -> Vec<u32> {
        list_pids(PROC_ALL_PIDS, 0).unwrap_or_default()
    }

    pub fn child_pids(parent: u32) -> Option<Vec<u32>> {
        list_pids(PROC_PPID_ONLY, parent)
    }

    pub fn process(pid: u32) -> Option<Process> {
        let raw_pid = i32::try_from(pid).ok().filter(|&p| p > 0)?;
        let mut info = MaybeUninit::<libc::proc_bsdinfo>::uninit();
        let expected = size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY: `info` has exact size `expected`.
        let got = unsafe {
            proc_pidinfo(
                raw_pid,
                PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                expected,
            )
        };
        if got != expected {
            return None;
        }
        // SAFETY: `proc_pidinfo` filled the full struct.
        let info = unsafe { info.assume_init() };
        let state = if info.pbi_status == SZOMB { b'Z' } else { b'R' };
        let session = if state == b'Z' {
            0
        } else {
            // SAFETY: `getsid` takes a pid_t and has no memory hazards.
            u32::try_from(unsafe { libc::getsid(raw_pid) }).unwrap_or(0)
        };
        let started = info
            .pbi_start_tvsec
            .saturating_mul(1_000_000)
            .saturating_add(info.pbi_start_tvusec);
        Some(Process {
            parent: info.pbi_ppid,
            session,
            started,
            state,
        })
    }

    pub fn process_exe(pid: u32) -> Option<PathBuf> {
        let raw_pid = i32::try_from(pid).ok().filter(|&p| p > 0)?;
        let mut buf = [0u8; PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: `buf` is writable for `PROC_PIDPATHINFO_MAXSIZE` bytes.
        let len =
            unsafe { proc_pidpath(raw_pid, buf.as_mut_ptr().cast(), PROC_PIDPATHINFO_MAXSIZE) };
        (len > 0).then(|| PathBuf::from(OsStr::from_bytes(&buf[..len as usize])))
    }

    pub fn process_cwd(pid: u32) -> Option<PathBuf> {
        let raw_pid = i32::try_from(pid).ok().filter(|&p| p > 0)?;
        let mut info = MaybeUninit::<libc::proc_vnodepathinfo>::uninit();
        let expected = size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
        // SAFETY: `info` has exact size `expected`.
        let got = unsafe {
            proc_pidinfo(
                raw_pid,
                PROC_PIDVNODEPATHINFO,
                0,
                info.as_mut_ptr().cast(),
                expected,
            )
        };
        if got != expected {
            return None;
        }
        // SAFETY: `proc_pidinfo` filled the full struct.
        let info = unsafe { info.assume_init() };
        // SAFETY: `vip_path` is a fixed char array inside `info`.
        let bytes: &[u8] = unsafe {
            std::slice::from_raw_parts(
                info.pvi_cdir.vip_path.as_ptr().cast(),
                std::mem::size_of_val(&info.pvi_cdir.vip_path),
            )
        };
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        (end > 0).then(|| PathBuf::from(OsStr::from_bytes(&bytes[..end])))
    }

    /// Kills process `pid`, started at `started`, if it is still that one, in `session`.
    pub fn kill_member(session: u32, pid: u32, started: u64) {
        let Some(raw) = i32::try_from(pid).ok().filter(|&p| p > 0) else {
            return;
        };
        // The session leader is SIGSTOPped by `kill_session`, keeping `session` unique while
        // we verify both session membership and microsecond start timestamp.
        if process(pid).is_some_and(|p| p.session == session && p.started == started) {
            // SAFETY: plain signal call to verified pid.
            unsafe { libc::kill(raw, libc::SIGKILL) };
        }
    }
}

pub use platform::{all_pids, child_pids, kill_member, process, process_cwd, process_exe};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_state_becomes_private_and_symlinks_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("vilicus");
        fs::create_dir(&state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).unwrap();
        private_state_dir(&state).unwrap();
        assert_eq!(fs::metadata(&state).unwrap().mode() & 0o777, 0o700);
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&state, &link).unwrap();
        assert!(private_state_dir(&link).is_err());
    }

    #[test]
    fn own_process_metadata_cwd_exe_and_children_resolve() {
        let own = std::process::id();
        let info = process(own).expect("own process info");
        assert!(info.parent > 0);
        assert!(info.session > 0);
        assert!(info.started > 0);
        assert!(!matches!(info.state, b'Z' | b'X'));
        assert!(hostname().is_some_and(|h| !h.is_empty()));
        assert!(process_exe(own).is_some_and(|p| p.is_absolute()));

        let tmp = tempfile::tempdir().unwrap();
        let expected_cwd = fs::canonicalize(tmp.path()).unwrap();
        // Keep the spawning thread alive while inspecting its child, even if the
        // test harness runs the test itself on the process's main thread.
        let (cpid, cinfo, children, cwd) = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let mut child = std::process::Command::new("/bin/sleep")
                        .arg("30")
                        .current_dir(&expected_cwd)
                        .spawn()
                        .unwrap();
                    let pid = child.id();
                    let observed = (pid, process(pid), child_pids(own), process_cwd(pid));
                    let _ = child.kill();
                    let _ = child.wait();
                    observed
                })
                .join()
                .unwrap()
        });
        let cinfo = cinfo.expect("child process info");
        assert_eq!(cinfo.parent, own);
        assert!(cinfo.started >= info.started);
        assert!(children.unwrap().contains(&cpid));
        let cwd = cwd.expect("child cwd");
        assert_eq!(
            fs::canonicalize(&cwd).unwrap_or_else(|e| panic!("{cwd:?}: {e}")),
            expected_cwd
        );
    }
}
