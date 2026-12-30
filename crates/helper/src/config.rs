//! The background part's settings file, `helper.toml`: the token clients must present, and
//! optionally the `background` options `listen` and `shell`. The window, `install` and the
//! migration of an old logon entry write the options here, so a background part started without
//! flags (from the window, or by the plain logon entry) still uses them.
//!
//! The file holds a secret: no error or log line quotes its content.

use std::{
    fmt::Display,
    fs,
    io::{self, Write},
    ops::Range,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::Deserialize;
use toml::{Spanned, Value};

/// `%APPDATA%\vilicus`, where `helper.toml` lives.
pub fn config_dir() -> PathBuf {
    if let Some(dir) = crate::onboarding_test::directory() {
        return dir.to_owned();
    }
    #[cfg(windows)]
    return std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("vilicus");
    #[cfg(target_os = "macos")]
    return crate::unix::xdg("XDG_CONFIG_HOME", "Library/Application Support").join("vilicus");
    #[cfg(all(unix, not(target_os = "macos")))]
    crate::unix::xdg("XDG_CONFIG_HOME", ".config").join("vilicus")
}

/// Where the helper settings live.
pub fn config_file() -> PathBuf {
    config_dir().join("helper.toml")
}

/// Local to this computer. The window and the tray run in separate processes.
pub fn hidden_names_file() -> PathBuf {
    crate::log::default_file().with_file_name("hide-project-names")
}

pub fn project_names_hidden(file: &Path) -> bool {
    file.try_exists().unwrap_or(true)
}

pub fn set_project_names_hidden(file: &Path, hidden: bool) -> io::Result<()> {
    if hidden {
        if let Some(dir) = file.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::File::create(file)?;
    } else if let Err(e) = fs::remove_file(file)
        && e.kind() != io::ErrorKind::NotFound
    {
        return Err(e);
    }
    Ok(())
}

/// The `background` options kept in `helper.toml`; `None` where the file doesn't set one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// Address to listen on (`listen = "100.64.0.5:7777"`).
    pub listen: Option<String>,
    /// Shell that sessions run in (`shell = '...\pwsh.exe'`).
    pub shell: Option<String>,
}

impl Options {
    fn is_empty(&self) -> bool {
        self.listen.is_none() && self.shell.is_none()
    }
}

/// The read-only direnv keys of `helper.toml`; `None` where the file doesn't set one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DirenvOptions {
    /// Path of direnv.exe (`direnv = 'C:\Tools\direnv.exe'`); default: `direnv` on the PATH.
    pub direnv: Option<String>,
    /// Value of `DIRENV_BASH` for the direnv call (`direnv_bash = 'C:\Git\bin\bash.exe'`).
    pub direnv_bash: Option<String>,
}

/// What [`set_options`] does with a key the file already sets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Existing {
    /// The new value replaces it (`install --listen`).
    Replace,
    /// It stays (moving an old logon entry's options never undoes a later choice).
    Keep,
}

/// Reads the token from `path`, or creates the file with a new random one (32 bytes, 64 hex
/// characters). The flag is true if it was just created.
///
/// The file appears complete, and only if there is none: when two processes start at once (the
/// window and the background part it starts), one creates it and the other reads that token, so
/// there is never a second one. A file left empty (older builds created it before writing, so a
/// full disk or a crash could leave it so) gets a new token.
pub fn load_or_create_token(path: &Path) -> io::Result<(String, bool)> {
    match fs::read_to_string(path) {
        Ok(text) if text.trim().is_empty() => return fill_empty(path),
        Ok(text) => return token_in(path, &text).map(|token| (token, false)),
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        Err(_) => {}
    }
    let dir = path.parent().unwrap_or(Path::new(""));
    fs::create_dir_all(dir)?;
    let token = new_token()?;
    // Deleted again unless it takes the name; private to the user, like `private_options`.
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(token_line(&token).as_bytes())?;
    match file.persist_noclobber(path) {
        Ok(_) => Ok((token, true)),
        // Someone created it since we looked: theirs is the token.
        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
            let text = fs::read_to_string(path)?;
            if text.trim().is_empty() {
                return fill_empty(path);
            }
            token_in(path, &text).map(|token| (token, false))
        }
        Err(e) => Err(e.error),
    }
}

fn token_line(token: &str) -> String {
    format!("token = \"{token}\"\n")
}

/// The token of an empty file: the one an older build that has just created it is about to
/// write, else a new one (the flag is then true). Processes that find it empty at once take
/// turns (a lock on a file beside it), so they agree on one token.
fn fill_empty(path: &Path) -> io::Result<(String, bool)> {
    for _ in 0..100 {
        let text = fs::read_to_string(path)?;
        if !text.trim().is_empty() {
            return token_in(path, &text).map(|token| (token, false));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    // Stays: deleting it would let two processes hold a lock each. Unlocked when closed.
    let lock =
        (private_options().write(true).create(true).truncate(false)).open(PathBuf::from(name))?;
    lock.lock()?;
    let text = fs::read_to_string(path)?;
    if !text.trim().is_empty() {
        return token_in(path, &text).map(|token| (token, false));
    }
    let token = new_token()?;
    write_atomic(path, &token_line(&token))?;
    Ok((token, true))
}

/// The token in `path`, only read (the file is never created, unlike
/// [`load_or_create_token`]); none when the file doesn't exist. An error never quotes the file.
pub fn read_token(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => token_in(path, &text).map(Some),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The `listen` and `shell` set in `path`; none when the file doesn't exist.
pub fn load_options(path: &Path) -> io::Result<Options> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(contents(path, &text)?.options),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Options::default()),
        Err(e) => Err(e),
    }
}

/// The `direnv` and `direnv_bash` set in `path`; none when the file doesn't exist. An error
/// never quotes a value.
pub fn load_direnv(path: &Path) -> io::Result<DirenvOptions> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(contents(path, &text)?.direnv),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(DirenvOptions::default()),
        Err(e) => Err(e),
    }
}

/// Writes the options that are `Some` into `path`, creating the file (with a new token) if
/// needed, and returns the ones it wrote. Everything else in the file stays as it is: the
/// token, other keys, comments. A changed value is replaced where it is; a new key goes at the
/// end, or at the top when the file has tables (a key below a `[table]` would belong to it).
/// The new file replaces the old one in one step (a temporary file, then a rename).
pub fn set_options(path: &Path, new: &Options, existing: Existing) -> io::Result<Options> {
    if new.is_empty() {
        return Ok(Options::default());
    }
    load_or_create_token(path)?;
    let text = fs::read_to_string(path)?;
    let token = token_in(path, &text)?;
    let current = contents(path, &text)?.options;
    let spans: Spans = toml::from_str(&text).map_err(|e| invalid(path, syntax_error(&text, &e)))?;

    let mut written = Options::default();
    let mut replace: Vec<(Range<usize>, String)> = Vec::new();
    let mut added = String::new();
    let keys = [
        (
            "listen",
            &new.listen,
            &current.listen,
            spans.listen,
            &mut written.listen,
        ),
        (
            "shell",
            &new.shell,
            &current.shell,
            spans.shell,
            &mut written.shell,
        ),
    ];
    for (key, new, current, span, written) in keys {
        let Some(new) = new else { continue };
        let quoted = Value::String(new.clone()).to_string();
        match span {
            Some(_) if existing == Existing::Keep || current.as_ref() == Some(new) => continue,
            Some(span) => replace.push((span.span(), quoted)),
            None => added.push_str(&format!("{key} = {quoted}\n")),
        }
        *written = Some(new.clone());
    }
    if written.is_empty() {
        return Ok(written);
    }

    let mut updated = text.clone();
    replace.sort_by_key(|(span, _)| std::cmp::Reverse(span.start));
    for (span, quoted) in replace {
        updated.replace_range(span, &quoted);
    }
    add_lines(&mut updated, &added);
    // What was meant must be what is read back, the token included.
    let expected = Options {
        listen: written.listen.clone().or(current.listen),
        shell: written.shell.clone().or(current.shell),
    };
    let reread = contents(path, &updated)?;
    if reread.options != expected || reread.token.as_ref() != Some(&token) {
        return Err(io::Error::other(format!(
            "couldn't update {}: the edited file reads differently",
            path.display()
        )));
    }
    write_atomic(path, &updated)?;
    Ok(written)
}

/// Adds whole lines of top-level keys to the file's `text`: at the end, or at the top when it has
/// tables.
fn add_lines(text: &mut String, added: &str) {
    if added.is_empty() {
        return;
    }
    if has_tables(text) {
        text.insert_str(0, added);
        return;
    }
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(added);
}

/// The key of the "Update automatically" switch.
const AUTO_UPDATE: &str = "auto_update";
const AUTO_RESTORE: &str = "auto_restore";

/// Whether to reopen lost terminals on this computer. An unreadable choice never
/// authorizes a launch.
pub fn auto_restore(path: &Path) -> io::Result<bool> {
    read_switch(path, AUTO_RESTORE)
}

pub fn set_auto_restore(path: &Path, on: bool) -> io::Result<()> {
    set_switch(path, AUTO_RESTORE, on)
}

/// Whether this computer updates itself (`auto_update` in `path`): yes when the key or the file
/// is missing. An unreadable file or value is an error, and the caller must not update then:
/// the switch may be off.
pub fn auto_update(path: &Path) -> io::Result<bool> {
    read_switch(path, AUTO_UPDATE)
}

fn read_switch(path: &Path, key: &str) -> io::Result<bool> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(e),
    };
    let table: toml::Table =
        toml::from_str(&text).map_err(|e| invalid(path, syntax_error(&text, &e)))?;
    match table.get(key) {
        None => Ok(true),
        Some(Value::Boolean(on)) => Ok(*on),
        Some(_) => Err(invalid(
            path,
            format!("is not valid: {key} must be true or false"),
        )),
    }
}

/// Turns "Update automatically" on or off in `path`. Creates the file (with a new token) if
/// needed and keeps everything else in it, like [`set_options`]. An invalid value is replaced.
pub fn set_auto_update(path: &Path, on: bool) -> io::Result<()> {
    set_switch(path, AUTO_UPDATE, on)
}

fn set_switch(path: &Path, key: &str, on: bool) -> io::Result<()> {
    load_or_create_token(path)?;
    let text = fs::read_to_string(path)?;
    let before = contents(path, &text)?;
    let spans: std::collections::BTreeMap<String, Spanned<Value>> =
        toml::from_str(&text).map_err(|e| invalid(path, syntax_error(&text, &e)))?;
    let mut updated = text.clone();
    match spans.get(key) {
        Some(value) => updated.replace_range(value.span(), &on.to_string()),
        None => add_lines(&mut updated, &format!("{key} = {on}\n")),
    }
    // What was meant must be what is read back, and nothing else may change.
    let after = contents(path, &updated)?;
    let table: toml::Table =
        toml::from_str(&updated).map_err(|e| invalid(path, syntax_error(&updated, &e)))?;
    if after != before || table.get(key) != Some(&Value::Boolean(on)) {
        return Err(io::Error::other(format!(
            "couldn't update {}: the edited file reads differently",
            path.display()
        )));
    }
    write_atomic(path, &updated)
}

/// Where the values of `listen` and `shell` are in the file's text.
#[derive(Deserialize)]
struct Spans {
    listen: Option<Spanned<Value>>,
    shell: Option<Spanned<Value>>,
}

/// What the file holds: the token (may be missing) and the options.
#[derive(PartialEq)]
struct Contents {
    token: Option<String>,
    options: Options,
    direnv: DirenvOptions,
}

fn contents(path: &Path, text: &str) -> io::Result<Contents> {
    let table: toml::Table =
        toml::from_str(text).map_err(|e| invalid(path, syntax_error(text, &e)))?;
    // Never the value in the message: it may be the token.
    let string = |key: &str| match table.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(invalid(
            path,
            format!("is not valid: {key} must be a quoted string"),
        )),
    };
    Ok(Contents {
        token: string("token")?,
        options: Options {
            listen: string("listen")?,
            shell: string("shell")?,
        },
        direnv: DirenvOptions {
            direnv: string("direnv")?,
            direnv_bash: string("direnv_bash")?,
        },
    })
}

/// The token in the file's `text`; an error if it is missing or blank.
fn token_in(path: &Path, text: &str) -> io::Result<String> {
    match contents(path, text)?.token {
        None => Err(invalid(path, "has no token")),
        Some(token) if token.trim().is_empty() => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the token in {} is empty", path.display()),
        )),
        Some(token) => Ok(token),
    }
}

/// Whether the file has tables, i.e. a key added at its end might land inside one.
fn has_tables(text: &str) -> bool {
    let Ok(table) = toml::from_str::<toml::Table>(text) else {
        return true;
    };
    table.values().any(|v| match v {
        Value::Table(_) => true,
        Value::Array(items) => items.iter().any(Value::is_table),
        _ => false,
    })
}

/// "`<path>` `<what>`" as invalid data.
fn invalid(path: &Path, what: impl Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{} {what}", path.display()),
    )
}

/// Where the text is not valid TOML. Never `{e}` (it quotes the line), and no message on a
/// `token` line (it may quote the value).
fn syntax_error(text: &str, e: &toml::de::Error) -> String {
    let Some(span) = e.span() else {
        return format!("is not valid: {}", e.message());
    };
    let mut at = span.start.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    let before = &text[..at];
    let line_no = before.matches('\n').count() + 1;
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    let line = text[line_start..].lines().next().unwrap_or("");
    let key_of_line = ["token", "direnv", "direnv_bash"].into_iter().find(|key| {
        line.trim_start()
            .strip_prefix(key)
            .is_some_and(|rest| rest.trim_start().starts_with('='))
    });
    if let Some(key) = key_of_line {
        let what = if key == "token" { "the token" } else { key };
        format!("is not valid (line {line_no}): {what} must be a quoted string")
    } else {
        format!("is not valid (line {line_no}): {}", e.message())
    }
}

/// Replaces `path` with `text` in one step: readers see the old file or the new one, never
/// half of it.
pub fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.tmp", uuid::Uuid::new_v4()));
    let tmp = PathBuf::from(tmp);
    let mut file = private_options().write(true).create_new(true).open(&tmp)?;
    let written = file.write_all(text.as_bytes());
    drop(file);
    written
        .and_then(|_| fs::rename(&tmp, path))
        .inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
}

pub(crate) fn private_options() -> fs::OpenOptions {
    let options = fs::OpenOptions::new();
    #[cfg(unix)]
    let options = {
        use std::os::unix::fs::OpenOptionsExt;
        let mut options = options;
        options.mode(0o600);
        options
    };
    options
}

fn new_token() -> io::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(format!("no random bytes: {e}")))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_name_visibility_persists_locally() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("vilicus/hide-project-names");
        assert!(!project_names_hidden(&file));
        for hidden in [true, true, false, false] {
            set_project_names_hidden(&file, hidden).unwrap();
            assert_eq!(project_names_hidden(&file), hidden);
        }
    }

    #[test]
    fn updates_are_automatic_unless_switched_off() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sub/helper.toml");
        assert!(auto_update(&p).unwrap(), "no file");
        assert!(!p.exists(), "it created the file");
        let (token, _) = load_or_create_token(&p).unwrap();
        assert!(auto_update(&p).unwrap(), "no key");
        for on in [false, false, true, false] {
            set_auto_update(&p, on).unwrap();
            assert_eq!(auto_update(&p).unwrap(), on);
            assert_eq!(read_token(&p).unwrap().as_deref(), Some(token.as_str()));
        }
        assert_eq!(
            fs::read_to_string(&p)
                .unwrap()
                .matches("auto_update")
                .count(),
            1
        );
    }

    #[test]
    fn the_update_switch_keeps_the_rest_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("helper.toml");
        let text = "# mine\ntoken = \"abc\"\nlisten = \"0.0.0.0:7777\" # lan\n\n[other]\nkey = 1\n";
        fs::write(&p, text).unwrap();
        set_auto_update(&p, false).unwrap();
        assert_eq!(
            fs::read_to_string(&p).unwrap(),
            format!("auto_update = false\n{text}"),
            "a key below [other] would belong to it"
        );
        set_auto_update(&p, true).unwrap();
        assert_eq!(
            fs::read_to_string(&p).unwrap(),
            format!("auto_update = true\n{text}")
        );
    }

    #[test]
    fn an_unreadable_update_switch_is_an_error_but_not_for_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("helper.toml");
        fs::write(&p, "nonsense").unwrap();
        assert!(auto_update(&p).is_err());
        fs::write(&p, "token = \"abc\"\nauto_update = \"no\"\n").unwrap();
        assert!(auto_update(&p).is_err());
        // A typo there must not stop the background part, and the switch repairs it.
        assert_eq!(read_token(&p).unwrap().as_deref(), Some("abc"));
        set_auto_update(&p, false).unwrap();
        assert!(!auto_update(&p).unwrap());
    }

    #[test]
    fn read_token_only_reads() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("helper.toml");
        assert_eq!(read_token(&p).unwrap(), None);
        assert!(!p.exists(), "it created the file");
        fs::write(&p, "listen = \"0.0.0.0:7777\"\n").unwrap();
        assert!(read_token(&p).is_err(), "no token");
        fs::write(&p, "token = \"abc\"\nlisten = \"0.0.0.0:7777\"\n").unwrap();
        assert_eq!(read_token(&p).unwrap().as_deref(), Some("abc"));
    }

    #[test]
    fn token_is_created_once() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sub").join("helper.toml");
        let (t1, new1) = load_or_create_token(&p).unwrap();
        let (t2, new2) = load_or_create_token(&p).unwrap();
        assert!(new1 && !new2);
        assert_eq!(t1, t2);
        assert_eq!(t1.len(), 64);
        assert!(t1.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn tokens_differ() {
        assert_ne!(new_token().unwrap(), new_token().unwrap());
    }

    #[test]
    fn empty_token_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("helper.toml");
        for text in [
            "token = \"\"
",
            "token = \"  \"
",
        ] {
            fs::write(&p, text).unwrap();
            let e = load_or_create_token(&p).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData);
            assert!(e.to_string().contains("helper.toml"));
            assert_eq!(fs::read_to_string(&p).unwrap(), text);
        }
    }

    #[test]
    fn invalid_file_is_an_error_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("helper.toml");
        fs::write(&p, "nonsense").unwrap();
        assert!(load_or_create_token(&p).is_err());
        assert_eq!(fs::read_to_string(&p).unwrap(), "nonsense");
    }

    #[test]
    fn concurrent_creators_agree_on_one_token() {
        // The window and the background part it starts may both create the file at once.
        for _ in 0..20 {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("helper.toml");
            let start = std::sync::Barrier::new(8);
            let results: Vec<(String, bool)> = std::thread::scope(|s| {
                let threads: Vec<_> = (0..8)
                    .map(|_| {
                        s.spawn(|| {
                            start.wait();
                            load_or_create_token(&p).unwrap()
                        })
                    })
                    .collect();
                threads.into_iter().map(|t| t.join().unwrap()).collect()
            });
            let in_file = load_or_create_token(&p).unwrap().0;
            assert!(results.iter().all(|(t, _)| *t == in_file), "two tokens");
            assert_eq!(results.iter().filter(|(_, created)| *created).count(), 1);
        }
    }

    #[test]
    fn an_empty_file_gets_a_token() {
        // What an older build left when its first write failed (a full disk, a crash).
        for text in ["", "\r\n"] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("helper.toml");
            fs::write(&p, text).unwrap();
            let start = std::sync::Barrier::new(8);
            let results: Vec<(String, bool)> = std::thread::scope(|s| {
                let threads: Vec<_> = (0..8)
                    .map(|_| {
                        s.spawn(|| {
                            start.wait();
                            load_or_create_token(&p).unwrap()
                        })
                    })
                    .collect();
                threads.into_iter().map(|t| t.join().unwrap()).collect()
            });
            let (in_file, created) = load_or_create_token(&p).unwrap();
            assert_eq!(in_file.len(), 64);
            assert!(!created);
            assert!(results.iter().all(|(t, _)| *t == in_file), "two tokens");
            assert_eq!(results.iter().filter(|(_, created)| *created).count(), 1);
        }
    }

    #[test]
    fn the_file_appears_with_its_token() {
        // Never empty first: a write that fails, or a process that ends, leaves no file behind.
        for _ in 0..200 {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("helper.toml");
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|s| {
                s.spawn(|| {
                    start.wait();
                    load_or_create_token(&p).unwrap();
                });
                start.wait();
                let text = loop {
                    if let Ok(text) = fs::read_to_string(&p) {
                        break text;
                    }
                };
                assert!(token_in(&p, &text).is_ok(), "first seen as {text:?}");
            });
        }
    }

    #[test]
    fn a_file_without_a_token_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("helper.toml");
        fs::write(&p, "listen = \"1.2.3.4:7777\"\n").unwrap();
        let e = load_or_create_token(&p).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert!(e.to_string().contains("no token"), "{e}");
    }

    #[test]
    fn errors_never_show_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("helper.toml");
        let cases: [(&str, &[&str]); 5] = [
            ("token = secret123abc", &["secret123abc"]),
            ("token = \"secret123abc\\q\"", &["secret123abc"]),
            ("token = 98765432100", &["98765432100"]),
            ("token = 0x1F2E3D", &["0x1F2E3D", "2043453", "1F2E3D"]),
            ("token = true", &["true"]),
        ];
        for (line, secrets) in cases {
            fs::write(&p, format!("listen = \"1.2.3.4:7777\"\n{line}\n")).unwrap();
            let errors = [
                load_or_create_token(&p).unwrap_err(),
                load_options(&p).unwrap_err(),
                set_options(&p, &options(Some("5.6.7.8:7777"), None), Existing::Replace)
                    .unwrap_err(),
            ];
            for e in errors {
                let e = e.to_string();
                assert!(e.contains("helper.toml"), "{line}: {e}");
                for s in secrets {
                    assert!(!e.contains(s), "{line}: {e}");
                }
            }
        }
    }

    fn options(listen: Option<&str>, shell: Option<&str>) -> Options {
        Options {
            listen: listen.map(String::from),
            shell: shell.map(String::from),
        }
    }

    #[test]
    fn options_are_read_next_to_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("helper.toml");
        assert_eq!(load_options(&p).unwrap(), Options::default(), "no file");
        fs::write(&p, "token = \"abc\"\n").unwrap();
        assert_eq!(load_options(&p).unwrap(), Options::default());
        fs::write(
            &p,
            "token = \"abc\"\nlisten = \"100.64.0.5:7777\"\nshell = 'C:\\Program Files\\PowerShell\\7\\pwsh.exe'\n",
        )
        .unwrap();
        assert_eq!(
            load_options(&p).unwrap(),
            options(
                Some("100.64.0.5:7777"),
                Some(r"C:\Program Files\PowerShell\7\pwsh.exe")
            )
        );
        assert_eq!(load_or_create_token(&p).unwrap(), ("abc".into(), false));
        fs::write(&p, "token = \"abc\"\nlisten = 7777\n").unwrap();
        let e = load_options(&p).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert!(e.to_string().contains("listen"), "{e}");
    }

    #[test]
    fn load_direnv_reads_both_keys() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("helper.toml");
        assert_eq!(
            load_direnv(&p).unwrap(),
            DirenvOptions::default(),
            "no file"
        );
        fs::write(&p, "token = \"abc\"\n").unwrap();
        assert_eq!(load_direnv(&p).unwrap(), DirenvOptions::default());
        fs::write(
            &p,
            "token = \"abc\"\ndirenv = 'C:\\x\\direnv.exe'\ndirenv_bash = 'C:\\Git\\bin\\bash.exe'\n",
        )
        .unwrap();
        assert_eq!(
            load_direnv(&p).unwrap(),
            DirenvOptions {
                direnv: Some(r"C:\x\direnv.exe".into()),
                direnv_bash: Some(r"C:\Git\bin\bash.exe".into()),
            }
        );
        // The value (the digit) must not appear in the message after the file name.
        for (text, digit) in [
            ("direnv = 1\n", '1'),
            ("direnv_bash = 1\n", '1'),
            ("direnv = C:\\7\\direnv.exe\n", '7'),
            ("direnv_bash = 'C:\\7\n", '7'),
        ] {
            fs::write(&p, text).unwrap();
            let e = load_direnv(&p).unwrap_err().to_string();
            assert!(e.contains("helper.toml"), "{e}");
            let after_name = e.split("helper.toml").last().unwrap();
            assert!(!after_name.contains(digit), "{text}: {e}");
        }
    }

    #[test]
    fn set_options_keeps_the_token_and_everything_else() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("helper.toml");
        let text = "# this PC\ntoken = \"abc\"\nextra = 1 # mine\n";
        fs::write(&p, text).unwrap();
        let shell = r"C:\Program Files\PowerShell\7\pwsh.exe";
        let wanted = options(Some("100.64.0.5:7777"), Some(shell));
        assert_eq!(set_options(&p, &wanted, Existing::Replace).unwrap(), wanted);
        assert_eq!(load_options(&p).unwrap(), wanted);
        assert_eq!(load_or_create_token(&p).unwrap(), ("abc".into(), false));
        let after = fs::read_to_string(&p).unwrap();
        assert!(after.starts_with(text), "{after}");
        // Written atomically: no temporary file is left behind.
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["helper.toml"]);
    }

    #[test]
    fn set_options_replaces_or_keeps_keys_already_set() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("helper.toml");
        fs::write(&p, "token = \"abc\"\nlisten = \"1.1.1.1:7777\" # VPN\n").unwrap();
        // Keep: the listen address already set wins, the missing shell is added.
        let written = set_options(
            &p,
            &options(Some("2.2.2.2:7777"), Some("pwsh.exe")),
            Existing::Keep,
        )
        .unwrap();
        assert_eq!(written, options(None, Some("pwsh.exe")));
        assert_eq!(
            load_options(&p).unwrap(),
            options(Some("1.1.1.1:7777"), Some("pwsh.exe"))
        );
        // Replace: the value changes in place, its comment stays.
        set_options(&p, &options(Some("2.2.2.2:7777"), None), Existing::Replace).unwrap();
        assert_eq!(
            load_options(&p).unwrap(),
            options(Some("2.2.2.2:7777"), Some("pwsh.exe"))
        );
        assert!(
            fs::read_to_string(&p)
                .unwrap()
                .contains("\"2.2.2.2:7777\" # VPN")
        );
        assert_eq!(load_or_create_token(&p).unwrap().0, "abc");
    }

    #[test]
    fn set_options_creates_the_file_with_a_token() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sub").join("helper.toml");
        // Nothing to write: no file either.
        let none = set_options(&p, &Options::default(), Existing::Keep).unwrap();
        assert_eq!(none, Options::default());
        assert!(!p.exists());
        let wanted = options(Some("100.64.0.5:7777"), None);
        set_options(&p, &wanted, Existing::Keep).unwrap();
        assert_eq!(load_options(&p).unwrap(), wanted);
        let (token, created) = load_or_create_token(&p).unwrap();
        assert!(!created);
        assert_eq!(token.len(), 64);
    }

    #[test]
    fn set_options_adds_keys_above_tables() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("helper.toml");
        fs::write(&p, "token = \"abc\"\n\n[later]\nx = 1\n").unwrap();
        let wanted = options(Some("100.64.0.5:7777"), None);
        set_options(&p, &wanted, Existing::Keep).unwrap();
        // Read back as top-level keys, not as part of `[later]`.
        assert_eq!(load_options(&p).unwrap(), wanted);
        let table: toml::Table = toml::from_str(&fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(table["later"]["x"].as_integer(), Some(1));
        assert_eq!(load_or_create_token(&p).unwrap().0, "abc");
    }
}
