//! A timestamped log file, plus stderr when a console is attached.

use std::{
    fmt::Display,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock, PoisonError},
};

/// A log of this size or more is moved to `helper.log.1` (replacing the one there) before the
/// next line is written.
const MAX_SIZE: u64 = 5 * 1024 * 1024;

struct Logger {
    file: Mutex<LogFile>,
    to_console: bool,
}

static LOGGER: OnceLock<Logger> = OnceLock::new();

/// An append-only file, opened at the first line (so commands that log nothing never touch
/// it, nor move the log of a helper that is running) and moved to `<name>.1` once full.
struct LogFile {
    path: PathBuf,
    max: u64,
    /// `None` until the first line, and while it can't be opened.
    file: Option<File>,
}

impl LogFile {
    fn new(path: PathBuf, max: u64) -> LogFile {
        LogFile {
            path,
            max,
            file: None,
        }
    }

    fn write(&mut self, line: &[u8]) {
        if self.file.is_none() {
            self.file = open(&self.path);
        }
        let full = self
            .file
            .as_ref()
            .and_then(|f| f.metadata().ok())
            .is_some_and(|m| m.len() >= self.max);
        if full {
            // Closed first; an open handle would follow the file to its new name.
            self.file = None;
            let mut old = self.path.clone().into_os_string();
            old.push(".1");
            // If that fails (e.g. the old file is open elsewhere), this file keeps growing
            // and the next line tries again.
            let _ = fs::rename(&self.path, old);
            self.file = open(&self.path);
        }
        if let Some(file) = self.file.as_mut() {
            let _ = file.write_all(line);
        }
    }
}

/// `%LOCALAPPDATA%\vilicus\helper.log`.
pub fn default_file() -> PathBuf {
    if let Some(dir) = crate::onboarding_test::directory() {
        return dir.join("helper.log");
    }
    #[cfg(windows)]
    return std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("vilicus")
        .join("helper.log");
    #[cfg(target_os = "macos")]
    return crate::unix::xdg("XDG_STATE_HOME", "Library/Application Support")
        .join("vilicus/helper.log");
    #[cfg(all(unix, not(target_os = "macos")))]
    crate::unix::xdg("XDG_STATE_HOME", ".local/state").join("vilicus/helper.log")
}

/// Starts logging to `file` (appending; the file and its folder are created at the first
/// line; at 5 MiB it moves to `<file>.1`) and, if `to_console`, to stderr. Only the first call
/// has an effect. A file that can't be opened is skipped.
pub fn init(file: PathBuf, to_console: bool) {
    let _ = LOGGER.set(Logger {
        file: Mutex::new(LogFile::new(file, MAX_SIZE)),
        to_console,
    });
}

fn open(path: &Path) -> Option<File> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).ok()?;
    }
    crate::config::private_options()
        .create(true)
        .append(true)
        .open(path)
        .ok()
}

/// Logs one line, prefixed with the local time. Before `init`, only to stderr.
pub fn line(msg: impl Display) {
    let mut line = format!("{} ", timestamp());
    for ch in msg.to_string().chars() {
        if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
            line.extend(ch.escape_default());
        } else {
            line.push(ch);
        }
    }
    line.push('\n');
    match LOGGER.get() {
        Some(logger) => {
            logger
                .file
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .write(line.as_bytes());
            if logger.to_console {
                eprint!("{line}");
            }
        }
        None => eprint!("{line}"),
    }
}

#[cfg(windows)]
fn timestamp() -> String {
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    // SAFETY: GetLocalTime only writes into the struct it is given.
    let t = unsafe {
        let mut t = std::mem::zeroed();
        GetLocalTime(&mut t);
        t
    };
    format_time(t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

#[cfg(unix)]
fn timestamp() -> String {
    // localtime_r writes into caller-owned storage, so log writers can call it concurrently.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut local = std::mem::MaybeUninit::uninit();
        if libc::localtime_r(&now, local.as_mut_ptr()).is_null() {
            return now.to_string();
        }
        let t = local.assume_init();
        format_time(
            (t.tm_year + 1900) as u16,
            (t.tm_mon + 1) as u16,
            t.tm_mday as u16,
            t.tm_hour as u16,
            t.tm_min as u16,
            t.tm_sec as u16,
        )
    }
}

fn format_time(year: u16, month: u16, day: u16, hour: u16, minute: u16, second: u16) -> String {
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_format() {
        assert_eq!(format_time(2026, 1, 2, 3, 4, 5), "2026-01-02 03:04:05");
    }

    fn line_of(n: usize) -> String {
        // 10 bytes per line.
        format!("line {n:04}\n")
    }

    #[test]
    fn a_full_log_moves_to_dot_1() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("helper.log");
        let old = dir.path().join("helper.log.1");
        let mut log = LogFile::new(path.clone(), 25);
        for n in 1..=3 {
            log.write(line_of(n).as_bytes());
        }
        // Full at 30 bytes: the next line starts a new file.
        assert!(!old.exists());
        log.write(line_of(4).as_bytes());
        assert_eq!(
            fs::read_to_string(&old).unwrap(),
            "line 0001\nline 0002\nline 0003\n"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "line 0004\n");
        // Only one old file is kept.
        for n in 5..=7 {
            log.write(line_of(n).as_bytes());
        }
        assert_eq!(
            fs::read_to_string(&old).unwrap(),
            "line 0004\nline 0005\nline 0006\n"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "line 0007\n");
    }

    #[test]
    fn a_log_that_is_already_full_moves_at_the_first_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("helper.log");
        fs::write(&path, "x".repeat(40)).unwrap();
        let mut log = LogFile::new(path.clone(), 25);
        log.write(line_of(1).as_bytes());
        assert_eq!(
            fs::read_to_string(dir.path().join("helper.log.1")).unwrap(),
            "x".repeat(40)
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "line 0001\n");
    }

    #[test]
    fn nothing_is_created_before_the_first_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("helper.log");
        let mut log = LogFile::new(path.clone(), 25);
        assert!(!dir.path().join("nested").exists());
        log.write(b"a\n");
        assert_eq!(fs::read_to_string(&path).unwrap(), "a\n");
    }
}
