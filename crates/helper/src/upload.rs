//! Files a window uploads for a session: into `upload/<session name>/` in the session's project
//! folder on this computer.

use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;
use vilicus_protocol::{UPLOAD_PIECE, Uuid, files};

/// The folder in the project that uploads go to.
const FOLDER: &str = "upload";

/// Where a session's uploads go.
pub(crate) struct Destination {
    /// The project's folder here; without a project, the session's current one.
    pub root: PathBuf,
    /// The session's name, if it has one.
    pub session: Option<String>,
}

impl Destination {
    /// The session's upload folder, made when missing. A folder made here gets an ignore file of
    /// its own, so that Git doesn't list the uploads. Not `upload` itself: a project may keep
    /// files of its own there.
    fn folder(&self) -> io::Result<PathBuf> {
        if !self.root.is_dir() {
            return Err(io::Error::other(format!(
                "Folder not found: {}",
                self.root.display()
            )));
        }
        let (uploads, _) = files::plain_folder(&self.root, FOLDER)?;
        let name = files::component(self.session.as_deref().unwrap_or(""), "Unnamed session");
        let (folder, made) = files::plain_folder(&uploads, &name)?;
        if made {
            fs::write(folder.join(".gitignore"), "*\n")?;
        }
        Ok(folder)
    }
}

/// A file being received. Dropped before `finish`, nothing of it stays.
pub(crate) struct Sink {
    pub id: Uuid,
    partial: NamedTempFile,
    folder: PathBuf,
    name: String,
    size: u64,
    written: u64,
}

impl Sink {
    pub fn create(id: Uuid, to: &Destination, name: &str, size: u64) -> io::Result<Sink> {
        let folder = to.folder()?;
        Ok(Sink {
            id,
            partial: NamedTempFile::new_in(&folder)?,
            folder,
            name: files::component(name, "file"),
            size,
            written: 0,
        })
    }

    /// Takes the bytes at `offset`; the offset after them.
    pub fn write(&mut self, offset: u64, data: &[u8]) -> io::Result<u64> {
        if offset != self.written
            || data.is_empty()
            || data.len() > UPLOAD_PIECE
            || data.len() as u64 > self.size - self.written
        {
            return Err(io::Error::other("Unexpected part of a file"));
        }
        self.partial.write_all(data)?;
        self.written += data.len() as u64;
        Ok(self.written)
    }

    /// Puts the whole file under its name, or a numbered one if that is taken: its full path.
    pub fn finish(self) -> io::Result<PathBuf> {
        if self.written != self.size {
            return Err(io::Error::other("The file is incomplete"));
        }
        let mut partial = Some(self.partial);
        files::place_free(&self.folder, &self.name, |dest: &Path| {
            let file = partial.take().expect("kept while its name is taken");
            file.persist_noclobber(dest).map(drop).map_err(|e| {
                partial = Some(e.file);
                e.error
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to(root: &Path, session: Option<&str>) -> Destination {
        Destination {
            root: root.into(),
            session: session.map(str::to_owned),
        }
    }

    fn put(to: &Destination, name: &str, data: &[u8]) -> io::Result<PathBuf> {
        let mut sink = Sink::create(Uuid::new_v4(), to, name, data.len() as u64)?;
        for (i, piece) in data.chunks(3).enumerate() {
            sink.write(i as u64 * 3, piece)?;
        }
        sink.finish()
    }

    fn names(folder: &Path) -> Vec<String> {
        let mut names: Vec<_> = (fs::read_dir(folder).unwrap())
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn uploads_go_to_the_sessions_folder_and_never_replace_a_file() {
        let root = tempfile::tempdir().unwrap();
        let to = to(root.path(), Some("Fix: login"));
        let folder = root.path().join("upload").join("Fix_ login");
        assert_eq!(
            put(&to, "log.txt", b"one two").unwrap(),
            folder.join("log.txt")
        );
        assert_eq!(
            put(&to, "log.txt", b"").unwrap(),
            folder.join("log (1).txt")
        );
        // The name can't lead out of the folder.
        let out = put(&to, "../../out.txt", b"x").unwrap();
        assert_eq!(out, folder.join(".._.._out.txt"));
        assert_eq!(fs::read(folder.join("log.txt")).unwrap(), b"one two");
        assert_eq!(fs::read(folder.join(".gitignore")).unwrap(), b"*\n");
        let all = [".._.._out.txt", ".gitignore", "log (1).txt", "log.txt"];
        assert_eq!(names(&folder), all, "no partial file stays");
        assert_eq!(names(root.path()), ["upload"]);
    }

    #[test]
    fn a_projects_own_upload_folder_is_left_as_it_is() {
        let root = tempfile::tempdir().unwrap();
        let own = root.path().join("upload");
        fs::create_dir_all(own.join("Kept")).unwrap();
        put(&to(root.path(), None), "a.txt", b"a").unwrap();
        put(&to(root.path(), Some("Kept")), "b.txt", b"b").unwrap();
        assert_eq!(names(&own), ["Kept", "Unnamed session"], "no ignore file");
        assert_eq!(names(&own.join("Kept")), ["b.txt"]);
    }

    #[test]
    fn an_unfinished_or_wrong_file_leaves_nothing() {
        let root = tempfile::tempdir().unwrap();
        let to = to(root.path(), Some("S"));
        let new = || Sink::create(Uuid::new_v4(), &to, "a", 4).unwrap();
        let mut sink = new();
        assert_eq!(sink.write(0, b"ab").unwrap(), 2);
        assert!(sink.write(0, b"ab").is_err(), "again");
        assert!(sink.write(2, b"").is_err(), "nothing");
        assert!(sink.write(2, b"cde").is_err(), "more than announced");
        assert!(sink.finish().is_err(), "too short");
        drop(new());
        assert_eq!(names(&root.path().join("upload/S")), [".gitignore"]);
        let gone = Destination {
            root: root.path().join("gone"),
            session: None,
        };
        let error = Sink::create(Uuid::new_v4(), &gone, "a", 0).err().unwrap();
        assert!(error.to_string().starts_with("Folder not found"), "{error}");
        assert!(!gone.root.exists(), "a missing project folder isn't made");
    }

    /// An agent in the project could make `upload` a link to anywhere.
    #[test]
    fn a_linked_upload_folder_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let link = root.path().join("upload");
        #[cfg(unix)]
        std::os::unix::fs::symlink(elsewhere.path(), &link).unwrap();
        #[cfg(windows)]
        {
            // A junction needs no rights, unlike a symbolic link.
            let made = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .args([&link, &elsewhere.path().to_path_buf()])
                .output()
                .unwrap();
            assert!(made.status.success(), "{made:?}");
        }
        assert!(put(&to(root.path(), None), "a.txt", b"a").is_err());
        assert!(names(elsewhere.path()).is_empty());
        #[cfg(windows)]
        fs::remove_dir(&link).unwrap();
    }
}
