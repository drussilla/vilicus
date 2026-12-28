//! Names and folders for files that one computer sends another: a name from elsewhere stays one
//! plain step of a path, folders made for it aren't links, and nothing is overwritten.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

/// `value` as the name of one file or folder on any system: characters and names that Windows
/// keeps for itself are changed. `fallback` when nothing is left.
pub fn component(value: &str, fallback: &str) -> String {
    let value = value.trim().trim_end_matches([' ', '.']);
    if value.is_empty() {
        return fallback.into();
    }
    let mut name = value
        .chars()
        .map(|c| {
            if c.is_control() || r#"<>:"/\|?*"#.contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect::<String>();
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "NUL" | "PRN" | "AUX" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|s| {
            s.len() == 1 && s.as_bytes()[0].is_ascii_digit() || matches!(s, "¹" | "²" | "³")
        })
    }) {
        name.insert(0, '_');
    }
    name
}

/// Makes folder `name` in `parent` unless it is there; whether it was made. One that is a link
/// or a junction is refused: it would lead somewhere else.
pub fn plain_folder(parent: &Path, name: &str) -> io::Result<(PathBuf, bool)> {
    let folder = parent.join(name);
    let made = match fs::create_dir(&folder) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => false,
        Err(e) => return Err(e),
    };
    let meta = fs::symlink_metadata(&folder)?;
    #[cfg(windows)]
    let redirected = {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    };
    #[cfg(not(windows))]
    let redirected = meta.is_symlink();
    if redirected || !meta.is_dir() {
        return Err(io::Error::other(format!(
            "{} is not a plain folder",
            folder.display()
        )));
    }
    Ok((folder, made))
}

/// Where `place` put a file that is to be called `name` in `folder`: under that name, or as
/// `name (1).ext` and so on while `place` answers `AlreadyExists`.
pub fn place_free(
    folder: &Path,
    name: &str,
    mut place: impl FnMut(&Path) -> io::Result<()>,
) -> io::Result<PathBuf> {
    let path = Path::new(name);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    for n in 0u64.. {
        let dest = match n {
            0 => folder.join(name),
            _ => folder.join(format!("{stem} ({n}){ext}")),
        };
        match place(&dest) {
            Ok(()) => return Ok(dest),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_from_elsewhere_is_one_plain_step() {
        for (given, kept) in [
            ("log.txt", "log.txt"),
            ("..", "none"),
            (".", "none"),
            (" . ", "none"),
            ("../../etc/passwd", ".._.._etc_passwd"),
            (r"C:\a.txt", "C__a.txt"),
            ("a\nb.txt", "a_b.txt"),
            ("stream.txt:hidden", "stream.txt_hidden"),
            ("con.txt", "_con.txt"),
            ("COM1", "_COM1"),
            ("COM", "COM"),
            ("trailing. .", "trailing"),
            ("žluťoučký kůň.png", "žluťoučký kůň.png"),
        ] {
            assert_eq!(component(given, "none"), kept, "{given:?}");
        }
    }

    #[test]
    fn a_taken_name_gets_a_number() {
        let taken = ["a.tar.gz", "a.tar (1).gz"];
        let at = place_free(Path::new("up"), "a.tar.gz", |path| {
            let name = path.file_name().unwrap().to_str().unwrap();
            match taken.contains(&name) {
                true => Err(io::ErrorKind::AlreadyExists.into()),
                false => Ok(()),
            }
        });
        assert_eq!(at.unwrap(), Path::new("up").join("a.tar (2).gz"));
        let denied = place_free(Path::new("up"), "a", |_| {
            Err(io::ErrorKind::PermissionDenied.into())
        });
        assert_eq!(
            denied.unwrap_err().kind(),
            io::ErrorKind::PermissionDenied,
            "other errors end it"
        );
    }
}
