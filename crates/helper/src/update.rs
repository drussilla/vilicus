//! On Windows one background thread checks GitHub Releases and installs verified builds.
//! The thread waits for a quiet moment before handing over to the existing watcher.
//! No window, machine connection or GitHub credentials are required.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Cursor, Read},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use vilicus_build::{Arch, Build, BuildId};
use vilicus_protocol::{FailedUpdate, UPDATE_MAX_SIZE};
use vilicus_release::{Keys, Manifest, WINDOWS};

use crate::{config::write_atomic, hub::Hub, log};

/// The largest file the helper accepts: 200 MiB ([`UPDATE_MAX_SIZE`]).
pub const MAX_SIZE: u64 = UPDATE_MAX_SIZE;
/// A checked file is put in place once no session has had input for this long.
pub const QUIET: Duration = Duration::from_secs(30);

/// The hand-over after a file is in place: given the hub, what was moved and the new build.
pub type OnPlaced = Arc<dyn Fn(&Hub, Placed, BuildId) + Send + Sync>;

/// The helper's own installation, trusted keys and watcher hand-over.
pub struct UpdateConfig {
    /// The path the logon entry starts. The received file goes into the same folder.
    pub exe: PathBuf,
    /// A handle on the running image, opened at start-up; `None` where nothing is installed.
    pub own: Option<File>,
    /// The running build; `None` for a development build, which refuses every update.
    pub build: Option<Build>,
    /// The processor type of the running exe: only files for it are accepted.
    pub arch: Arch,
    /// The publisher keys a release manifest must be signed by ([`Keys::publisher`] unless a
    /// test sets its own). With none, every update is refused.
    pub keys: Keys,
    /// The TOML list of builds that failed here (see [`read_failed`]).
    pub failed_file: PathBuf,
    /// A test hook: when set, a checked file is handed to it and nothing is installed.
    pub on_checked: Option<Arc<dyn Fn(Checked) + Send + Sync>>,
    /// How long no session may have had input before a checked file is put in place.
    pub quiet: Duration,
    /// Called once a checked file is in place. In production it starts the watcher and ends
    /// the process. A return means hand-over failed. With no callback the file
    /// stays in place for the next start.
    pub on_placed: Option<OnPlaced>,
}

impl UpdateConfig {
    pub fn new(exe: PathBuf, build: Option<Build>, arch: Arch, failed_file: PathBuf) -> Self {
        UpdateConfig {
            exe,
            own: None,
            build,
            arch,
            keys: Keys::publisher(),
            failed_file,
            on_checked: None,
            quiet: QUIET,
            on_placed: None,
        }
    }
}

/// A received file that passed every check. It stays next to the exe as `temp`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checked {
    pub build: BuildId,
    pub temp: PathBuf,
    /// The signed release manifest that names the file (its text, as received). It is written
    /// next to the exe once the file is in place ([`write_manifest`]).
    pub manifest: String,
}

/// What [`put_in_place`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placed {
    /// The exe's path, which now holds the new file.
    pub exe: PathBuf,
    /// Where the running image is now: what a rollback puts back.
    pub last_good: PathBuf,
    /// Each file moved away from the exe's name, as (from, to).
    pub moved_aside: Vec<(PathBuf, PathBuf)>,
}

/// Start only in the real background process, after start-up cleanup. One worker
/// serializes downloading, checking and waiting for idle, even across slow downloads.
#[cfg(windows)]
pub(crate) fn start(hub: Arc<Hub>) {
    if !hub
        .update_config()
        .is_some_and(|cfg| cfg.own.is_some() && cfg.build.is_some() && !cfg.keys.is_empty())
    {
        return;
    }
    let started = thread::Builder::new()
        .name("release-check".into())
        .spawn(move || {
            use crate::signal::{Signal, Waiter};
            // An auto-reset event coalesces requests while the same worker is busy.
            let wake = Waiter::new(&[Signal::CheckUpdates]).inspect_err(|e| {
                log::line(format!("update: manual check unavailable: {e}"));
            });
            let interval = Duration::from_secs(6 * 60 * 60);
            loop {
                if let Err(e) = check_release(&hub, |name, limit| download(name, limit, 300)) {
                    log::line(format!("update: GitHub release check failed: {e:#}"));
                }
                match &wake {
                    Ok(waiter) => {
                        waiter.wait(Some(interval));
                    }
                    Err(_) => thread::sleep(interval),
                }
            }
        });
    if let Err(e) = started {
        log::line(format!("update: couldn't start release checks: {e}"));
    }
}

/// GitHub resolves this path to the latest published stable release. Asset names are
/// fixed or derived from the verified build id and our own architecture. If a release
/// changes during a download, a missing or mismatched asset fails the check.
fn download(name: &str, limit: u64, timeout_secs: u64) -> anyhow::Result<Vec<u8>> {
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    const LATEST: &str = "https://github.com/drussilla/vilicus/releases/latest/download";
    #[cfg(windows)]
    let tls = TlsConfig::builder()
        .provider(TlsProvider::NativeTls)
        .root_certs(RootCerts::PlatformVerifier);
    #[cfg(unix)]
    let roots = {
        let native = rustls_native_certs::load_native_certs();
        ensure!(!native.certs.is_empty(), "No system TLS certificates found");
        RootCerts::from(
            native
                .certs
                .iter()
                .map(|cert| ureq::tls::Certificate::from_der(cert).to_owned()),
        )
    };
    #[cfg(unix)]
    #[allow(
        deprecated,
        reason = "use the same ring provider as the web gateway for cross builds"
    )]
    let tls = TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .root_certs(roots)
        .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::ring::default_provider()));
    let agent = ureq::Agent::config_builder()
        .tls_config(tls.build())
        .https_only(true)
        .max_redirects(5)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_global(Some(Duration::from_secs(timeout_secs)))
        .user_agent("Vilicus")
        .build()
        .new_agent();
    let mut response = agent.get(format!("{LATEST}/{name}")).call()?;
    ensure!(response.status() == 200, "unexpected response for {name}");
    Ok(response
        .body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()?)
}

/// Read-only check for desktop Settings. The background worker always verifies
/// the release again before installing. The window never supplies a URL or file.
pub fn latest_build() -> anyhow::Result<BuildId> {
    let (_, manifest, build) =
        fetch_manifest(&Keys::publisher(), |name, limit| download(name, limit, 30))?;
    let os = release_os().context("No release for this platform")?;
    ensure!(
        manifest.entry(os, Arch::current()).is_some(),
        "No release for this platform"
    );
    Ok(build)
}

fn release_os() -> Option<&'static str> {
    if cfg!(windows) {
        Some(WINDOWS)
    } else if cfg!(target_os = "linux") {
        Some(vilicus_release::LINUX)
    } else {
        None
    }
}

fn fetch_manifest(
    keys: &Keys,
    mut fetch: impl FnMut(&str, u64) -> anyhow::Result<Vec<u8>>,
) -> anyhow::Result<(String, Manifest, BuildId)> {
    let text = String::from_utf8(
        fetch(
            vilicus_release::FILE_NAME,
            vilicus_release::MAX_ENVELOPE as u64,
        )
        .context("downloading the release manifest")?,
    )?;
    let manifest = vilicus_release::verify(&text, keys)
        .map_err(anyhow::Error::msg)?
        .manifest;
    let build = BuildId::parse(&manifest.build).context("invalid release build id")?;
    Ok((text, manifest, build))
}

/// One blocking check. Fetch the small signed manifest first. Only the matching
/// Windows archive for a wanted build is requested. Tests supply in-memory assets.
pub fn check_release(
    hub: &Hub,
    mut fetch: impl FnMut(&str, u64) -> anyhow::Result<Vec<u8>>,
) -> anyhow::Result<()> {
    let Some(cfg) = hub.update_config() else {
        return Ok(());
    };
    let Some(running) = &cfg.build else {
        return Ok(());
    };
    if cfg.keys.is_empty() || (cfg.own.is_none() && cfg.on_checked.is_none()) {
        return Ok(());
    }

    let (text, manifest, build) = fetch_manifest(&cfg.keys, &mut fetch)?;
    if unwanted(cfg, &running.id, &build).is_some() {
        return Ok(());
    }
    let entry = manifest
        .entry(WINDOWS, cfg.arch)
        .context("no release for this processor")?;
    ensure!(
        entry.name == "vilicus.exe" && (1..=MAX_SIZE).contains(&entry.size),
        "invalid Windows release file"
    );
    let name = format!(
        "vilicus-{}-windows-{}.zip",
        build.as_str(),
        cfg.arch.as_str()
    );
    log::line(format!("update: downloading {name}"));
    let archive = fetch(&name, MAX_SIZE).with_context(|| format!("downloading {name}"))?;
    let temp = stage(cfg, &manifest, entry.size, archive)?;
    let checked = Checked {
        build,
        temp,
        manifest: text,
    };
    log::line(format!("update: build {} checked", checked.build.short()));
    if let Some(hook) = &cfg.on_checked {
        hook(checked);
    } else {
        install(hub, checked);
    }
    Ok(())
}

/// Never extract paths from an archive. Copy only the expected root file, with
/// a hard output limit even if the ZIP's own size fields are false.
fn stage(
    cfg: &UpdateConfig,
    manifest: &Manifest,
    size: u64,
    archive: Vec<u8>,
) -> anyhow::Result<PathBuf> {
    let mut zip = zip::ZipArchive::new(Cursor::new(archive))?;
    let exe = zip.by_name("vilicus.exe")?;
    ensure!(
        exe.is_file() && exe.size() == size,
        "unexpected executable in release archive"
    );
    let (mut file, path) =
        create_temp(&cfg.exe).context("writing next to the running executable")?;
    let result = (|| -> anyhow::Result<()> {
        let written = io::copy(&mut exe.take(size + 1), &mut file)?;
        ensure!(written == size, "wrong executable length");
        file.sync_all()?;
        drop(file);
        check(cfg, &path, manifest)
    })();
    if let Err(e) = result {
        remove_temp(&path);
        return Err(e);
    }
    Ok(path)
}

/// Why `id` is not wanted here (not newer than the running build, or failed before), if so.
/// `running` is the running build's id.
fn unwanted(cfg: &UpdateConfig, running: &BuildId, id: &BuildId) -> Option<String> {
    if id <= running {
        return Some(format!(
            "build {} is not newer than the running build {}",
            id.short(),
            running.short()
        ));
    }
    read_failed(&cfg.failed_file)
        .into_iter()
        .find(|f| f.build == id.as_str())
        .map(|f| format!("build {} failed here before: {}", id.short(), f.reason))
}

/// A new `vilicus-update-<pid>-<n>.tmp` name next to `exe`, not yet used by this process
/// (`clean_dir` deletes such files at the next start).
fn temp_name(exe: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    exe.with_file_name(format!("vilicus-update-{}-{n}.tmp", std::process::id()))
}

/// A new `vilicus-update-<pid>-<n>.tmp` next to `exe`.
fn create_temp(exe: &Path) -> io::Result<(File, PathBuf)> {
    loop {
        let path = temp_name(exe);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((file, path)),
            // A leftover of an earlier run with the same process id.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
}

/// Deletes a checked file that won't be installed; a failure is logged (`clean_dir` tries
/// again at the next start).
fn remove_temp(temp: &Path) {
    if let Err(e) = fs::remove_file(temp)
        && e.kind() != io::ErrorKind::NotFound
    {
        log::line(format!("update: can't delete {}: {e}", temp.display()));
    }
}

/// Waits for a quiet moment, puts the file in place and hands over.
fn install(hub: &Hub, checked: Checked) {
    let Some(cfg) = hub.update_config() else {
        return;
    };
    let short = checked.build.short();
    log::line(format!(
        "update: build {short} waits until no session has had input for {} s",
        cfg.quiet.as_secs_f32()
    ));
    wait_quiet(hub, cfg.quiet);
    let Some(own) = cfg.own.as_ref() else {
        log::line(format!(
            "update: build {short} discarded: no handle on the running exe"
        ));
        remove_temp(&checked.temp);
        return;
    };
    let placed = match put_in_place(own, &cfg.exe, &checked.temp) {
        Ok(placed) => placed,
        Err(e) => {
            log::line(format!(
                "update: couldn't put build {short} in place: {e}; discarded"
            ));
            remove_temp(&checked.temp);
            return;
        }
    };
    log::line(format!(
        "update: build {short} is in place at {}; the last good exe is {}",
        placed.exe.display(),
        placed.last_good.display()
    ));
    write_manifest(&cfg.exe, &checked.manifest);
    match &cfg.on_placed {
        Some(hand_over) => hand_over(hub, placed, checked.build),
        None => {
            log::line(format!("update: build {short} runs from the next start"));
        }
    }
}

/// Writes the signed release manifest of the build now at `exe` next to it
/// ([`vilicus_release::FILE_NAME`]). A rollback may leave a stale copy, so the
/// next check always fetches and verifies the release manifest afresh.
pub fn write_manifest(exe: &Path, manifest: &str) {
    let path = exe.with_file_name(vilicus_release::FILE_NAME);
    if let Err(e) = write_atomic(&path, manifest) {
        log::line(format!("update: can't write {}: {e}", path.display()));
    }
}

/// Returns once no session has had input for `quiet`, looking every `min(1 s, quiet / 4)`.
/// Every input starts the wait again.
fn wait_quiet(hub: &Hub, quiet: Duration) {
    let poll = (quiet / 4).min(Duration::from_secs(1));
    while hub.idle_for() < quiet {
        thread::sleep(poll);
    }
}

/// The running image's name now, even after a rename: the path of the file `own` is open on,
/// without the `\\?\` prefix (`\\?\UNC\` becomes `\\`).
#[cfg(windows)]
pub fn current_path(own: &File) -> io::Result<PathBuf> {
    use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_NAME_NORMALIZED, GetFinalPathNameByHandleW, VOLUME_NAME_DOS,
    };
    let mut buf = vec![0u16; 512];
    loop {
        // SAFETY: an open file handle and a buffer of the length given.
        let n = unsafe {
            GetFinalPathNameByHandleW(
                own.as_raw_handle(),
                buf.as_mut_ptr(),
                buf.len() as u32,
                FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
            )
        } as usize;
        if n == 0 {
            return Err(io::Error::last_os_error());
        }
        // Too small: `n` is the length needed, with the NUL.
        if n >= buf.len() {
            buf.resize(n + 1, 0);
            continue;
        }
        buf.truncate(n);
        let wide = without_verbatim(&buf);
        return Ok(PathBuf::from(std::ffi::OsString::from_wide(&wide)));
    }
}

#[cfg(not(windows))]
pub fn current_path(_own: &File) -> io::Result<PathBuf> {
    Err(io::Error::other("only supported on Windows"))
}

/// `path` (UTF-16) without a leading `\\?\`; `\\?\UNC\server\...` becomes `\\server\...`.
#[cfg(any(windows, test))]
fn without_verbatim(path: &[u16]) -> Vec<u16> {
    let wide = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
    if let Some(rest) = path.strip_prefix(wide(r"\\?\UNC\").as_slice()) {
        [wide(r"\\").as_slice(), rest].concat()
    } else if let Some(rest) = path.strip_prefix(wide(r"\\?\").as_slice()) {
        rest.to_vec()
    } else {
        path.to_vec()
    }
}

/// `vilicus-old-<stamp>.exe` next to `exe`, or with `-1`, `-2`... added if that is taken.
fn aside_name(exe: &Path, stamp: &str) -> PathBuf {
    let mut n = 0;
    loop {
        let suffix = if n == 0 {
            String::new()
        } else {
            format!("-{n}")
        };
        let path = exe.with_file_name(format!("vilicus-old-{stamp}{suffix}.exe"));
        if fs::symlink_metadata(&path).is_err() {
            return path;
        }
        n += 1;
    }
}

/// Puts the checked file `temp` in place as `exe`: whatever is at `exe` (usually the running
/// image; on the build machine maybe a rebuild) is renamed to `vilicus-old-<time>.exe`, then
/// `temp` takes the name. The last good exe is the running image wherever it is now (`own` is
/// a handle on it). On an error the files are put back as they were, as far as possible.
pub fn put_in_place(own: &File, exe: &Path, temp: &Path) -> io::Result<Placed> {
    // Before anything moves: the handle must be able to name the running image.
    current_path(own)?;
    let mut placed = Placed {
        exe: exe.to_owned(),
        last_good: PathBuf::new(),
        moved_aside: Vec::new(),
    };
    if fs::symlink_metadata(exe).is_ok() {
        let aside = aside_name(exe, &file_stamp());
        fs::rename(exe, &aside)?;
        placed.moved_aside.push((exe.to_owned(), aside));
    }
    if let Err(e) = fs::rename(temp, exe) {
        move_back(&placed.moved_aside);
        return Err(e);
    }
    match current_path(own) {
        Ok(path) => {
            placed.last_good = path;
            Ok(placed)
        }
        Err(e) => {
            if fs::rename(exe, temp).is_ok() {
                move_back(&placed.moved_aside);
            }
            Err(e)
        }
    }
}

/// Renames each moved file back, last first; failures are logged.
fn move_back(moved: &[(PathBuf, PathBuf)]) {
    for (from, to) in moved.iter().rev() {
        if let Err(e) = fs::rename(to, from) {
            log::line(format!(
                "update: couldn't move {} back to {}: {e}",
                to.display(),
                from.display()
            ));
        }
    }
}

/// Undoes [`put_in_place`]: the new file at `exe` is removed and the moved files go back. The
/// new file is renamed away first (that works even while a process runs from it) and then
/// deleted; one that can't be deleted yet stays as a temp file for `clean_dir`.
pub fn put_back(placed: &Placed) -> io::Result<()> {
    let away = temp_name(&placed.exe);
    fs::rename(&placed.exe, &away)?;
    let _ = fs::remove_file(&away);
    for (from, to) in placed.moved_aside.iter().rev() {
        fs::rename(to, from)?;
    }
    Ok(())
}

/// Whether `name` is one of the files updates leave behind: `vilicus-old-*.exe`,
/// `vilicus-failed-*.exe` or `vilicus-update-*.tmp` (any case).
fn is_leftover(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let matches = |prefix: &str, ext: &str| name.starts_with(prefix) && name.ends_with(ext);
    matches("vilicus-old-", ".exe")
        || matches("vilicus-failed-", ".exe")
        || matches("vilicus-update-", ".tmp")
}

/// Deletes the files updates left behind in `dir` (see `is_leftover`). A file something
/// still uses (a process runs from it, or it is open) is kept; nothing else is touched.
pub fn clean_dir(dir: &Path) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => {
            log::line(format!(
                "update: can't look for leftovers in {}: {e}",
                dir.display()
            ));
            return;
        }
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !is_leftover(name) || !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        match fs::remove_file(entry.path()) {
            Ok(()) => log::line(format!("update: deleted {name}")),
            Err(e) => log::line(format!("update: kept {name}: {e}")),
        }
    }
}

/// `yyyyMMdd-HHmmss` of the local time, as in `build-release.ps1`'s names.
#[cfg(windows)]
pub(crate) fn file_stamp() -> String {
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    // SAFETY: GetLocalTime only writes into the struct it is given.
    let t = unsafe {
        let mut t = std::mem::zeroed();
        GetLocalTime(&mut t);
        t
    };
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

#[cfg(not(windows))]
pub(crate) fn file_stamp() -> String {
    "unknown".to_owned()
}

/// The checks after the last byte: size, SHA-256, and what the file says about itself.
fn check(cfg: &UpdateConfig, path: &Path, manifest: &Manifest) -> anyhow::Result<()> {
    let len = fs::metadata(path)?.len();
    let sha = vilicus_build::sha256_file(path)?;
    let info = vilicus_build::read_file(path)?;
    let build = info.build.context("the file carries no build id")?;
    manifest
        .covers(build.id.as_str(), WINDOWS, cfg.arch, len, &sha)
        .map_err(anyhow::Error::msg)?;
    ensure!(build.published, "the file is not a published build");
    ensure!(
        info.arch == Some(cfg.arch),
        "the file is not for this machine's processor type"
    );
    let running = cfg
        .build
        .as_ref()
        .context("this machine runs a development build")?;
    if let Some(why) = unwanted(cfg, &running.id, &build.id) {
        anyhow::bail!(why);
    }
    Ok(())
}

/// The build fields of `auth_ok`.
#[derive(Default)]
pub(crate) struct Announced {
    pub build: Option<String>,
    pub published: bool,
    pub arch: Option<String>,
    pub exe: Option<String>,
    pub failed_update: Option<FailedUpdate>,
}

/// What `auth_ok` says about this helper's build. Blocking (reads the failed list).
pub(crate) fn announce(cfg: &UpdateConfig) -> Announced {
    let running = cfg.build.as_ref();
    let failed_update = running.and_then(|running| {
        read_failed(&cfg.failed_file)
            .into_iter()
            .filter_map(|f| BuildId::parse(&f.build).map(|id| (id, f)))
            .filter(|(id, _)| *id > running.id)
            .max_by(|(a, _), (b, _)| a.cmp(b))
            .map(|(_, f)| f)
    });
    Announced {
        build: running.map(|b| b.id.as_str().to_owned()),
        published: running.is_some_and(|b| b.published),
        arch: Some(cfg.arch.as_str().to_owned()),
        exe: Some(cfg.exe.to_string_lossy().into_owned()),
        failed_update,
    }
}

#[derive(Default, Serialize, Deserialize)]
struct FailedFile {
    #[serde(default)]
    failed: Vec<Entry>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    build: String,
    reason: String,
    /// When it was recorded, UTC, `YYYY-MM-DDTHH:MM:SSZ`.
    #[serde(default)]
    at: String,
}

fn load_failed(path: &Path) -> FailedFile {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return FailedFile::default(),
        Err(e) => {
            log::line(format!("update: can't read {}: {e}", path.display()));
            return FailedFile::default();
        }
    };
    toml::from_str(&text).unwrap_or_else(|e| {
        log::line(format!("update: can't parse {}: {e}", path.display()));
        FailedFile::default()
    })
}

/// The builds recorded as failed on this machine, oldest record first. A missing or unreadable
/// file is an empty list.
pub fn read_failed(path: &Path) -> Vec<FailedUpdate> {
    load_failed(path)
        .failed
        .into_iter()
        .map(|e| FailedUpdate {
            build: e.build,
            reason: e.reason,
        })
        .collect()
}

/// Records that `failed.build` failed here, replacing an earlier record of the same build.
pub fn record_failed(path: &Path, failed: &FailedUpdate) -> io::Result<()> {
    let mut file = load_failed(path);
    file.failed.retain(|e| e.build != failed.build);
    file.failed.push(Entry {
        build: failed.build.clone(),
        reason: failed.reason.clone(),
        at: utc(SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())),
    });
    let text = toml::to_string(&file).map_err(io::Error::other)?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    write_atomic(path, &text)
}

/// `YYYY-MM-DDTHH:MM:SSZ` for `secs` since the Unix epoch.
fn utc(secs: u64) -> String {
    let (days, rest) = (secs / 86_400, secs % 86_400);
    // Days to a civil date (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_formats_a_date() {
        assert_eq!(utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc(1_700_000_000), "2023-11-14T22:13:20Z");
        // A leap day.
        assert_eq!(utc(1_709_164_800), "2024-02-29T00:00:00Z");
    }

    #[test]
    fn failed_builds_are_listed_and_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("failed.toml");
        assert!(read_failed(&path).is_empty());
        let a = FailedUpdate {
            build: "20261125T120000Z-aaaaaaa".into(),
            reason: "did not start \"quoted\"".into(),
        };
        let b = FailedUpdate {
            build: "20261125T130000Z-bbbbbbb".into(),
            reason: "crashed".into(),
        };
        record_failed(&path, &a).unwrap();
        record_failed(&path, &b).unwrap();
        assert_eq!(read_failed(&path), vec![a.clone(), b.clone()]);
        let again = FailedUpdate {
            reason: "again".into(),
            ..a.clone()
        };
        record_failed(&path, &again).unwrap();
        assert_eq!(read_failed(&path), vec![b, again]);
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("[[failed]]") && text.contains("at = \""),
            "{text}"
        );
    }

    #[test]
    fn an_unreadable_failed_file_is_an_empty_list() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("failed.toml");
        fs::write(&path, "this is [not toml").unwrap();
        assert!(read_failed(&path).is_empty());
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn verbatim_prefixes_are_removed() {
        let cases = [
            (r"\\?\C:\a\vilicus.exe", r"C:\a\vilicus.exe"),
            (
                r"\\?\UNC\server\share\vilicus.exe",
                r"\\server\share\vilicus.exe",
            ),
            (r"C:\a\vilicus.exe", r"C:\a\vilicus.exe"),
        ];
        for (path, plain) in cases {
            assert_eq!(without_verbatim(&wide(path)), wide(plain), "{path}");
        }
    }

    /// The names in `dir`, sorted.
    #[cfg(windows)]
    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// Whether `a` and `b` name the same file (each read back through a handle, so short
    /// names and case don't matter).
    #[cfg(windows)]
    fn same_file(a: &Path, b: &Path) -> bool {
        let path = |p: &Path| current_path(&File::open(p).unwrap()).unwrap();
        path(a) == path(b)
    }

    /// `dir` with `vilicus.exe` holding `running` (opened as the running image) and a checked
    /// temp file holding `new`: (exe, temp, own).
    #[cfg(windows)]
    fn installed(dir: &Path, running: &[u8], new: &[u8]) -> (PathBuf, PathBuf, File) {
        let exe = dir.join("vilicus.exe");
        let temp = dir.join("vilicus-update-1-1.tmp");
        fs::write(&exe, running).unwrap();
        fs::write(&temp, new).unwrap();
        let own = File::open(&exe).unwrap();
        (exe, temp, own)
    }

    #[cfg(windows)]
    #[test]
    fn current_path_follows_a_rename() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.exe");
        fs::write(&path, b"a").unwrap();
        let own = File::open(&path).unwrap();
        let before = current_path(&own).unwrap();
        assert!(
            !before.to_string_lossy().starts_with(r"\\"),
            "{}",
            before.display()
        );
        assert_eq!(before.file_name(), Some("a.exe".as_ref()));
        fs::rename(&path, dir.path().join("b.exe")).unwrap();
        let after = current_path(&own).unwrap();
        assert_eq!(after.file_name(), Some("b.exe".as_ref()));
        assert_eq!(after.parent(), before.parent());
    }

    #[test]
    fn the_moved_aside_name_is_free() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("vilicus.exe");
        let stamp = "20261126-101010";
        let first = dir.path().join("vilicus-old-20261126-101010.exe");
        assert_eq!(aside_name(&exe, stamp), first);
        fs::write(&first, b"x").unwrap();
        fs::write(dir.path().join("vilicus-old-20261126-101010-1.exe"), b"x").unwrap();
        assert_eq!(
            aside_name(&exe, stamp),
            dir.path().join("vilicus-old-20261126-101010-2.exe")
        );
    }

    #[cfg(windows)]
    #[test]
    fn put_in_place_moves_the_running_file_aside() {
        let dir = tempfile::tempdir().unwrap();
        let (exe, temp, own) = installed(dir.path(), b"old", b"new");
        let placed = put_in_place(&own, &exe, &temp).unwrap();
        assert_eq!(placed.exe, exe);
        assert_eq!(fs::read(&exe).unwrap(), b"new");
        assert!(!temp.exists());
        let name = placed.last_good.file_name().unwrap().to_string_lossy();
        // vilicus-old-yyyyMMdd-HHmmss.exe
        let stamp = name
            .strip_prefix("vilicus-old-")
            .and_then(|rest| rest.strip_suffix(".exe"))
            .unwrap_or_else(|| panic!("{name}"));
        assert!(
            stamp.len() == 15
                && stamp.char_indices().all(|(i, c)| match i {
                    8 => c == '-',
                    _ => c.is_ascii_digit(),
                }),
            "{name}"
        );
        assert_eq!(fs::read(&placed.last_good).unwrap(), b"old");
        assert_eq!(current_path(&own).unwrap(), placed.last_good);
        assert_eq!(placed.moved_aside.len(), 1);
        assert_eq!(placed.moved_aside[0].0, exe);
        assert!(same_file(&placed.moved_aside[0].1, &placed.last_good));
    }

    #[cfg(windows)]
    #[test]
    fn put_in_place_after_a_rebuild_keeps_the_running_image_as_last_good() {
        let dir = tempfile::tempdir().unwrap();
        let (exe, temp, own) = installed(dir.path(), b"A", b"new");
        // What build-release.ps1 does to a locked exe while the background part runs.
        let renamed = dir.path().join("vilicus-old-x.exe");
        fs::rename(&exe, &renamed).unwrap();
        fs::write(&exe, b"B").unwrap();
        let placed = put_in_place(&own, &exe, &temp).unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"new");
        assert!(same_file(&placed.last_good, &renamed));
        assert_eq!(fs::read(&placed.last_good).unwrap(), b"A");
        // B was moved aside too, under a name of its own.
        assert_eq!(placed.moved_aside.len(), 1);
        let (from, to) = &placed.moved_aside[0];
        assert_eq!(from, &exe);
        assert_eq!(fs::read(to).unwrap(), b"B");
        assert!(!same_file(to, &renamed));
    }

    #[cfg(windows)]
    #[test]
    fn put_back_restores() {
        let dir = tempfile::tempdir().unwrap();
        let (exe, temp, own) = installed(dir.path(), b"old", b"new");
        let placed = put_in_place(&own, &exe, &temp).unwrap();
        put_back(&placed).unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"old");
        assert!(same_file(&current_path(&own).unwrap(), &exe));
        assert_eq!(names(dir.path()), ["vilicus.exe"]);

        // After a rebuild: B is back under the exe's name, the running image stays aside.
        let dir = tempfile::tempdir().unwrap();
        let (exe, temp, own) = installed(dir.path(), b"A", b"new");
        let renamed = dir.path().join("vilicus-old-x.exe");
        fs::rename(&exe, &renamed).unwrap();
        fs::write(&exe, b"B").unwrap();
        let placed = put_in_place(&own, &exe, &temp).unwrap();
        put_back(&placed).unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"B");
        assert_eq!(fs::read(&renamed).unwrap(), b"A");
        assert_eq!(names(dir.path()), ["vilicus-old-x.exe", "vilicus.exe"]);
    }

    #[cfg(windows)]
    #[test]
    fn clean_dir_deletes_only_unused_leftovers() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let leftovers = [
            "vilicus-old-20261126-101010.exe",
            "vilicus-old-20261126-101010-1.exe",
            "vilicus-failed-20261126-101010.exe",
            "vilicus-update-12-3.tmp",
            "VILICUS-OLD-X.EXE",
        ];
        let others = [
            "notes.txt",
            "vilicus.exe",
            "vilicus-old-notes.txt",
            "my-vilicus-old-1.exe",
            "vilicus-update.exe",
        ];
        for name in leftovers.iter().chain(&others) {
            fs::write(dir.path().join(name), b"x").unwrap();
        }
        // In use: opened without sharing delete.
        let busy = "vilicus-old-busy.exe";
        fs::write(dir.path().join(busy), b"x").unwrap();
        let held = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(dir.path().join(busy))
            .unwrap();
        // A folder is not a leftover file.
        fs::create_dir(dir.path().join("vilicus-old-dir.exe")).unwrap();
        clean_dir(dir.path());
        let mut expected: Vec<String> = others.iter().map(|s| s.to_string()).collect();
        expected.extend([busy.to_owned(), "vilicus-old-dir.exe".to_owned()]);
        expected.sort();
        assert_eq!(names(dir.path()), expected);
        drop(held);
    }

    #[test]
    fn release_os_matches_manifest_platforms() {
        assert_eq!(
            release_os().is_some(),
            cfg!(windows) || cfg!(target_os = "linux")
        );
    }
}
