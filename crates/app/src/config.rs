//! The list of machines (`%APPDATA%\vilicus\machines.toml`).

use std::{
    fs,
    path::{Path, PathBuf},
};

use serde::Deserialize;
use toml::Spanned;
use vilicus_client::{
    MachineConfig,
    machines::{self, is_loopback},
};
use vilicus_helper::config::write_atomic;

/// `%APPDATA%\vilicus`.
pub fn config_dir() -> PathBuf {
    vilicus_helper::config::config_dir()
}

pub fn machines_file() -> PathBuf {
    config_dir().join("machines.toml")
}

pub fn helper_file() -> PathBuf {
    config_dir().join("helper.toml")
}

/// What a new `machines.toml` holds: only a comment.
const NEW_FILE: &str = "# Machines to connect to besides this computer and its machine network.

    # [[machine]]
# name = \"Box\"
# address = \"10.0.0.5:7777\"
# token = \"...\"
";

/// What is read from `machines.toml`.
#[derive(Deserialize)]
struct ReadFile {
    #[serde(default)]
    machine: Vec<Entry>,
}

/// A machine entry. Where its token is in the file is kept, so that an empty one can be filled
/// in without rewriting the rest.
#[derive(Deserialize)]
struct Entry {
    name: String,
    address: String,
    token: Spanned<Token>,
}

/// A token that can only be a quoted string, so that an error about it never quotes the value
/// (serde's type errors do: "invalid type: integer `123`").
struct Token(String);

impl<'de> Deserialize<'de> for Token {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Token, D::Error> {
        match toml::Value::deserialize(d)? {
            toml::Value::String(s) => Ok(Token(s)),
            _ => Err(serde::de::Error::custom("token must be a quoted string")),
        }
    }
}

impl From<Entry> for MachineConfig {
    fn from(e: Entry) -> MachineConfig {
        MachineConfig {
            name: e.name,
            address: e.address,
            token: e.token.into_inner().0,
            ..Default::default()
        }
    }
}

/// The message shown for a parse error: path, line and column, and what is wrong. Never `{e}`
/// (it quotes the source line), and never `e.message()` for an error on a `token` line (it can
/// quote the value, whatever its shape).
fn describe(path: &Path, text: &str, e: &toml::de::Error) -> String {
    let Some(span) = e.span() else {
        return format!("{} is not valid: {}", path.display(), e.message());
    };
    let before = &text[..floor_boundary(text, span.start)];
    let line_no = before.matches('\n').count() + 1;
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    let col = before[line_start..].chars().count() + 1;
    let line = text[line_start..].lines().next().unwrap_or("");
    let on_token_line = line
        .trim_start()
        .strip_prefix("token")
        .is_some_and(|rest| rest.trim_start().starts_with('='));
    let message = if on_token_line {
        "token must be a quoted string"
    } else {
        e.message()
    };
    format!(
        "{} is not valid (line {line_no}, column {col}): {message}",
        path.display()
    )
}

/// Byte offset `i` moved down to a char boundary of `s` (and into range).
fn floor_boundary(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

#[derive(Deserialize)]
struct Helper {
    token: String,
}

/// This PC's helper token from `helper_toml`; empty when that file is missing or unreadable.
fn helper_token(helper_toml: &Path) -> String {
    fs::read_to_string(helper_toml)
        .ok()
        .and_then(|t| toml::from_str::<Helper>(&t).ok())
        .map(|h| h.token)
        .unwrap_or_default()
}

/// This computer's own machine, always machine 0 of the list: named `COMPUTERNAME`, with the
/// token from `helper_toml` (empty when that file is missing or unreadable). The window
/// connects to the helper's `listen` address when that is a specific IP (a VPN address, where
/// loopback may not reach), else over loopback on its port (7777 by default).
pub fn local_machine(helper_toml: &Path) -> MachineConfig {
    let listen = vilicus_helper::config::load_options(helper_toml)
        .ok()
        .and_then(|o| o.listen);
    let name = vilicus_helper::hostname_or("This PC");
    machines::local_machine(listen.as_deref(), helper_token(helper_toml), name)
}

/// Reads the machines to connect to besides this computer's network from `machines` (created
/// with only a comment when missing). Entries for this computer (a loopback address) are not
/// listed: [`local_machine`] is that. Errors name the file.
///
/// Entries for this PC (a loopback address) with an empty token get the token from
/// `helper_toml` when there is one, which is also written into `machines` (if that fails, it
/// is used anyway): the app may have created the file before the helper was set up.
pub fn load_or_create(machines: &Path, helper_toml: &Path) -> Result<Vec<MachineConfig>, String> {
    #[cfg(unix)]
    make_private(machines);
    match fs::read_to_string(machines) {
        Ok(text) => {
            let entries = toml::from_str::<ReadFile>(&text)
                .map_err(|e| describe(machines, &text, &e))?
                .machine;
            let mut list = fill_local_tokens(machines, &text, entries, helper_toml);
            list.retain(|c| !is_loopback(&c.address));
            Ok(list)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(dir) = machines.parent() {
                fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            }
            write_atomic(machines, NEW_FILE).map_err(|e| format!("{}: {e}", machines.display()))?;
            Ok(Vec::new())
        }
        Err(e) => Err(format!("{}: {e}", machines.display())),
    }
}

/// Takes others' access to `file`, which holds tokens (older builds created it with the default
/// permissions). It is used anyway if that fails.
#[cfg(unix)]
fn make_private(file: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = fs::metadata(file)
        && meta.permissions().mode() & 0o077 != 0
    {
        let mode = meta.permissions().mode() & 0o700;
        let _ = fs::set_permissions(file, fs::Permissions::from_mode(mode));
    }
}

/// See [`load_or_create`]; `text` is the content of `machines` that `entries` were read from.
fn fill_local_tokens(
    machines: &Path,
    text: &str,
    entries: Vec<Entry>,
    helper_toml: &Path,
) -> Vec<MachineConfig> {
    let empty_local = |e: &Entry| e.token.get_ref().0.is_empty() && is_loopback(&e.address);
    let token = if entries.iter().any(empty_local) {
        helper_token(helper_toml)
    } else {
        String::new()
    };
    if token.trim().is_empty() {
        return entries.into_iter().map(MachineConfig::from).collect();
    }
    // Only the token values change; the rest of the file (comments, order) stays as it is.
    let mut spans: Vec<_> = entries
        .iter()
        .filter(|e| empty_local(e))
        .map(|e| e.token.span())
        .collect();
    spans.sort_by_key(|span| std::cmp::Reverse(span.start));
    let quoted = toml::Value::String(token.clone()).to_string();
    let mut updated = text.to_owned();
    for span in spans {
        updated.replace_range(span, &quoted);
    }
    let _ = write_atomic(machines, &updated);
    entries
        .into_iter()
        .map(|e| {
            let fill = empty_local(&e);
            let mut config = MachineConfig::from(e);
            if fill {
                config.token = token.clone();
            }
            config
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_file_lists_no_machine_and_this_pc_is_not_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let m = dir.path().join("sub").join("machines.toml");
        let h = dir.path().join("helper.toml");
        fs::write(&h, "token = \"abc\"\n").unwrap();
        assert!(load_or_create(&m, &h).unwrap().is_empty());
        let text = fs::read_to_string(&m).unwrap();
        assert!(!text.contains("This PC") && !text.contains("abc"), "{text}");
        // The file it wrote reads back.
        assert!(load_or_create(&m, &h).unwrap().is_empty());
    }

    #[test]
    fn local_machine_reads_the_helper_address_and_token() {
        let dir = tempfile::tempdir().unwrap();
        let h = dir.path().join("helper.toml");
        // No helper.toml: loopback on the default port, no token.
        let local = local_machine(&h);
        assert_eq!(local.address, "127.0.0.1:7777");
        assert_eq!(local.token, "");
        assert!(!local.name.is_empty());
        fs::write(&h, "token = \"abc\"\nlisten = \"100.64.0.5:7000\"\n").unwrap();
        let local = local_machine(&h);
        assert_eq!(local.address, "100.64.0.5:7000");
        assert_eq!(local.token, "abc");
        let name = std::env::var("COMPUTERNAME").unwrap_or_default();
        if !name.is_empty() {
            assert_eq!(local.name, name);
        }
    }

    #[test]
    fn machines_file_lists_remote_entries_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let (m, h) = (
            dir.path().join("machines.toml"),
            dir.path().join("helper.toml"),
        );
        fs::write(&h, "token = \"abc\"\n").unwrap();
        fs::write(
            &m,
            machine("This PC", "127.0.0.1:7777", "")
                + &machine("Box", "10.0.0.5:7777", "t")
                + &machine("Me too", "localhost:7000", "x")
                + &machine("Lab", "10.0.0.6:7000", "lab-token"),
        )
        .unwrap();
        let list = load_or_create(&m, &h).unwrap();
        let entries: Vec<_> = list
            .iter()
            .map(|c| (c.name.as_str(), c.address.as_str(), c.token.as_str()))
            .collect();
        assert_eq!(
            entries,
            [
                ("Box", "10.0.0.5:7777", "t"),
                ("Lab", "10.0.0.6:7000", "lab-token")
            ]
        );
    }

    fn machine(name: &str, address: &str, token: &str) -> String {
        format!("[[machine]]\nname = \"{name}\"\naddress = \"{address}\"\ntoken = \"{token}\"\n")
    }

    #[test]
    fn an_empty_local_token_is_filled_from_helper_toml_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let (m, h) = (
            dir.path().join("machines.toml"),
            dir.path().join("helper.toml"),
        );
        let text = "# My machines\n[[machine]]\nname = \"This PC\"\naddress = \"127.0.0.1:7777\"\n\
                    token = \"\" # set by the app\n\n[[machine]]\nname = \"Box\"\n\
                    address = \"localhost.example.com:7777\"\ntoken = \"\"\n";
        fs::write(&m, text).unwrap();
        // The helper isn't set up yet: nothing to fill.
        let list = load_or_create(&m, &h).unwrap();
        assert_eq!(list.len(), 1, "only Box is listed");
        assert_eq!(fs::read_to_string(&m).unwrap(), text);

        fs::write(&h, "token = \"abc\"\n").unwrap();
        let list = load_or_create(&m, &h).unwrap();
        assert_eq!(list[0].name, "Box");
        assert_eq!(list[0].token, "", "not this PC");
        // Kept in the file, with everything else as it was.
        assert_eq!(
            fs::read_to_string(&m).unwrap(),
            text.replacen("token = \"\" #", "token = \"abc\" #", 1)
        );
        fs::remove_file(&h).unwrap();
        load_or_create(&m, &h).unwrap();
        assert!(
            fs::read_to_string(&m)
                .unwrap()
                .contains("token = \"abc\" #")
        );
    }

    #[test]
    fn filling_a_token_replaces_the_file_in_one_step() {
        let dir = tempfile::tempdir().unwrap();
        let (m, h) = (
            dir.path().join("machines.toml"),
            dir.path().join("helper.toml"),
        );
        fs::write(&h, "token = \"abc\"\n").unwrap();
        let text = machine("This PC", "127.0.0.1:7777", "");
        fs::write(&m, &text).unwrap();
        // Another name of the file as it is: writing into it would show here, half done too.
        let old = dir.path().join("old");
        fs::hard_link(&m, &old).unwrap();
        load_or_create(&m, &h).unwrap();
        assert!(fs::read_to_string(&m).unwrap().contains("\"abc\""));
        assert_eq!(fs::read_to_string(&old).unwrap(), text);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3, "no leftovers");
    }

    #[cfg(unix)]
    #[test]
    fn only_the_user_can_read_the_tokens() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (m, h) = (
            dir.path().join("machines.toml"),
            dir.path().join("helper.toml"),
        );
        let mode = || fs::metadata(&m).unwrap().permissions().mode() & 0o777;
        let open_up = || fs::set_permissions(&m, fs::Permissions::from_mode(0o644)).unwrap();
        load_or_create(&m, &h).unwrap();
        assert_eq!(mode(), 0o600, "created");
        // An older build made it readable to others.
        fs::write(&m, machine("Box", "10.0.0.5:7777", "t")).unwrap();
        open_up();
        assert_eq!(load_or_create(&m, &h).unwrap().len(), 1);
        assert_eq!(mode(), 0o600, "existing");
        fs::write(&h, "token = \"abc\"\n").unwrap();
        fs::write(&m, machine("This PC", "127.0.0.1:7777", "")).unwrap();
        open_up();
        load_or_create(&m, &h).unwrap();
        assert!(fs::read_to_string(&m).unwrap().contains("\"abc\""));
        assert_eq!(mode(), 0o600, "rewritten");
        // Stricter stays as it is.
        fs::set_permissions(&m, fs::Permissions::from_mode(0o400)).unwrap();
        load_or_create(&m, &h).unwrap();
        assert_eq!(mode(), 0o400);
    }

    #[test]
    fn a_local_token_that_is_set_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let (m, h) = (
            dir.path().join("machines.toml"),
            dir.path().join("helper.toml"),
        );
        fs::write(&h, "token = \"abc\"\n").unwrap();
        let text = machine("This PC", "127.0.0.1:7777", "mine");
        fs::write(&m, &text).unwrap();
        assert!(load_or_create(&m, &h).unwrap().is_empty());
        assert_eq!(fs::read_to_string(&m).unwrap(), text);
    }

    #[test]
    fn invalid_file_reports_path() {
        let dir = tempfile::tempdir().unwrap();
        let m = dir.path().join("machines.toml");
        fs::write(&m, "not toml [[").unwrap();
        let e = load_or_create(&m, &dir.path().join("helper.toml")).unwrap_err();
        assert!(e.contains(&m.display().to_string()), "{e}");
        assert_eq!(fs::read_to_string(&m).unwrap(), "not toml [[");
    }

    #[test]
    fn parse_error_never_shows_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let m = dir.path().join("machines.toml");
        // (token line, strings that must not appear: the text and its decoded value)
        let cases: [(&str, &[&str]); 7] = [
            ("token = secret123abc", &["secret123abc"]),
            ("token = \"secret123abc\\q\"", &["secret123abc"]),
            ("token = 98765432100", &["98765432100"]),
            ("token = 0x1F2E3D", &["0x1F2E3D", "2043453", "1F2E3D"]),
            ("token = 99999999999999999999", &["99999999999999999999"]),
            ("token = -99999999999999999999", &["99999999999999999999"]),
            ("token = true", &["true"]),
        ];
        for (line, secrets) in cases {
            let text = format!("[[machine]]\nname = \"A\"\naddress = \"x:1\"\n{line}\n");
            fs::write(&m, text).unwrap();
            let e = load_or_create(&m, &dir.path().join("helper.toml")).unwrap_err();
            assert!(e.contains(&m.display().to_string()), "{line}: {e}");
            assert!(e.contains("line 4"), "{line}: {e}");
            for s in secrets {
                assert!(!e.contains(s), "{line}: {e}");
            }
        }
    }
}
