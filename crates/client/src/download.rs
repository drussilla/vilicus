use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::NamedTempFile;
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
};
use vilicus_protocol::{
    FEATURE_FILE_DOWNLOADS, FILE_CHUNK_SIZE, FileReply, FileRequest, Uuid,
    files::{component, place_free, plain_folder},
};

use crate::{
    Client, MachineConfig, Wake,
    connection::{Conn, file_connection},
};

#[derive(Clone, PartialEq, Debug)]
pub enum Progress {
    Requesting,
    NeedsDirectory {
        base: String,
        error: String,
    },
    Receiving {
        name: String,
        written: u64,
        total: u64,
    },
    Finished(PathBuf),
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct FileTarget {
    pub session: Uuid,
    pub path: String,
    pub project: Option<String>,
    pub task: Option<String>,
    pub local: bool,
}

pub struct Download {
    progress: watch::Receiver<Progress>,
    directories: mpsc::Sender<String>,
    worker: JoinHandle<()>,
}

impl Download {
    pub fn progress(&self) -> Progress {
        self.progress.borrow().clone()
    }
    pub fn retry_from(&self, directory: String) {
        let _ = self.directories.try_send(directory);
    }
}

impl Drop for Download {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

impl Client {
    /// Start a transfer into the system Downloads directory or a caller-supplied downloads root.
    pub fn download(
        &self,
        machine: usize,
        target: FileTarget,
        downloads_root: Option<PathBuf>,
    ) -> Download {
        let state = self.lock(machine);
        let config = state.config.clone();
        let last = state.last_address.clone();
        let was_relayed = state.via.is_some();
        drop(state);
        let wake = self.wake.clone();
        let (sender, progress) = watch::channel(Progress::Requesting);
        let report = Reporter {
            progress: sender,
            wake,
        };
        let (directories, mut rx) = mpsc::channel(1);
        let worker = self.runtime.as_ref().unwrap().spawn(async move {
            let result = receive(
                config,
                last,
                was_relayed,
                &target,
                downloads_root,
                &report,
                &mut rx,
            )
            .await;
            report.set(match result {
                Ok(path) => Progress::Finished(path),
                Err(message) => Progress::Failed(message),
            });
        });
        Download {
            progress,
            directories,
            worker,
        }
    }
}

/// How long a path lookup may take. A copy that comes later would surprise whoever clicked.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

/// A path seen in a session's output, being looked up on the session's machine.
pub struct PathLookup {
    answer: oneshot::Receiver<Result<String, String>>,
    worker: JoinHandle<()>,
}

impl PathLookup {
    /// The file's full path on its machine, or why there is none. `None` while it is looked up.
    pub fn poll(&mut self) -> Option<Result<String, String>> {
        match self.answer.try_recv() {
            Ok(answer) => Some(answer),
            Err(oneshot::error::TryRecvError::Empty) => None,
            Err(oneshot::error::TryRecvError::Closed) => Some(Err("The lookup was dropped".into())),
        }
    }
}

impl Drop for PathLookup {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

impl Client {
    /// Looks up the full path of the file `path` names in `session`'s output. A relative path is
    /// tried in the session's last recorded folder, then in `launch`, the one it started in.
    pub fn find_path(
        &self,
        machine: usize,
        session: Uuid,
        path: String,
        launch: String,
        local: bool,
    ) -> PathLookup {
        let state = self.lock(machine);
        let config = state.config.clone();
        let last = state.last_address.clone();
        let was_relayed = state.via.is_some();
        drop(state);
        let wake = self.wake.clone();
        let (sender, answer) = oneshot::channel();
        let worker = self.runtime.as_ref().unwrap().spawn(async move {
            let find = async {
                if !local && (config.key.is_none() || config.id.is_none()) {
                    return Err("Join the machine network to look up files on this machine".into());
                }
                let mut conn = file_connection(
                    &config,
                    last.as_deref(),
                    was_relayed,
                    FEATURE_FILE_DOWNLOADS,
                )
                .await?;
                find(&mut conn, session, path, launch).await
            };
            let found = tokio::time::timeout(LOOKUP_TIMEOUT, find)
                .await
                .unwrap_or_else(|_| Err("The machine took too long to answer".into()));
            let _ = sender.send(found);
            wake();
        });
        PathLookup { answer, worker }
    }
}

async fn find(
    conn: &mut Conn,
    session: Uuid,
    path: String,
    launch: String,
) -> Result<String, String> {
    let mut base = None;
    let mut missing = None;
    loop {
        let action = FileRequest::Resolve {
            session,
            path: path.clone(),
            base: base.clone(),
        };
        match conn.file_request(Uuid::new_v4(), action).await? {
            FileReply::Location {
                path, error: None, ..
            } => return Ok(tidy(&path)),
            FileReply::Location {
                path,
                base: used,
                error: Some(reason),
                ..
            } => {
                // The first folder's answer is the one to tell.
                let missing = missing.get_or_insert(format!("{}: {reason}", tidy(&path)));
                let elsewhere = used.is_some_and(|used| used != launch) && !launch.is_empty();
                if base.is_some() || !elsewhere {
                    return Err(std::mem::take(missing));
                }
                base = Some(launch.clone());
            }
            FileReply::Failed { reason } => {
                return Err(missing.unwrap_or(reason));
            }
            _ => return Err("Expected file details".into()),
        }
    }
}

/// `path`, a full path on some machine, without `.` steps and doubled separators. A Windows
/// path (told by its drive, whatever this computer runs) also gets backslashes throughout and
/// loses its `..` steps, as Windows itself reads it. Elsewhere `..` stays: past a symbolic link
/// it leads somewhere else than the text says.
fn tidy(path: &str) -> String {
    let windows =
        matches!(path.as_bytes(), [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic());
    let (root, rest, separator) = if windows {
        (format!("{}\\", &path[..2]), &path[3..], "\\")
    } else if let Some(rest) = path.strip_prefix('/') {
        ("/".to_owned(), rest, "/")
    } else {
        return path.to_owned();
    };
    let mut steps = Vec::new();
    for step in rest.split(|c| c == '/' || (windows && c == '\\')) {
        match step {
            "" | "." => {}
            ".." if windows => {
                steps.pop();
            }
            _ => steps.push(step),
        }
    }
    root + &steps.join(separator)
}

struct Reporter {
    progress: watch::Sender<Progress>,
    wake: Wake,
}
impl Reporter {
    fn set(&self, state: Progress) {
        self.progress.send_replace(state);
        (self.wake)();
    }
}

async fn receive(
    config: MachineConfig,
    last: Option<String>,
    was_relayed: bool,
    target: &FileTarget,
    downloads_root: Option<PathBuf>,
    report: &Reporter,
    directories: &mut mpsc::Receiver<String>,
) -> Result<PathBuf, String> {
    if !target.local && (config.key.is_none() || config.id.is_none()) {
        return Err("Join the machine network to download over an encrypted connection".into());
    }
    let mut conn = file_connection(
        &config,
        last.as_deref(),
        was_relayed,
        FEATURE_FILE_DOWNLOADS,
    )
    .await?;
    let transfer = Uuid::new_v4();
    let mut base_override = None;
    let (path, name, size) = loop {
        let action = FileRequest::Resolve {
            session: target.session,
            path: target.path.clone(),
            base: base_override.take(),
        };
        let location = conn.file_request(transfer, action).await?;
        match location {
            FileReply::Location {
                path,
                name,
                size,
                error: None,
                ..
            } => {
                break (PathBuf::from(path), name, size);
            }
            FileReply::Location {
                path,
                base: Some(base),
                error: Some(reason),
                ..
            } => {
                report.set(Progress::NeedsDirectory {
                    base,
                    error: format!("{path}: {reason}"),
                });
                let directory = tokio::time::timeout(Duration::from_secs(290), directories.recv())
                    .await
                    .map_err(|_| "File request expired".to_string())?
                    .ok_or("Download cancelled")?;
                base_override = Some(directory);
                report.set(Progress::Requesting);
            }
            FileReply::Location {
                path,
                error: Some(reason),
                ..
            } => return Err(format!("{path}: {reason}")),
            FileReply::Failed { reason } => return Err(reason),
            _ => return Err("Expected file details".into()),
        }
    };
    if target.local {
        return Ok(path);
    }
    let directory = downloads_root
        .or_else(dirs::download_dir)
        .or_else(|| dirs::home_dir().map(|p| p.join("Downloads")))
        .ok_or("Couldn't locate your Downloads folder")?;
    let (mut partial, folder) = tokio::task::block_in_place(|| {
        let folder = task_folder(&directory, target)?;
        Ok::<_, io::Error>((NamedTempFile::new_in(&folder)?, folder))
    })
    .map_err(|e| e.to_string())?;
    let name = component(&name, "download");
    let mut written = 0;
    let mut last_report = std::time::Instant::now();
    report.set(Progress::Receiving {
        name: name.clone(),
        written,
        total: size,
    });
    loop {
        let reply = conn
            .file_request(transfer, FileRequest::Read { offset: written })
            .await?;
        match reply {
            FileReply::Chunk { offset, data }
                if offset == written
                    && !data.is_empty()
                    && data.len() <= FILE_CHUNK_SIZE
                    && data.len() as u64 <= size - written =>
            {
                tokio::task::block_in_place(|| partial.write_all(&data))
                    .map_err(|e| e.to_string())?;
                written += data.len() as u64;
                if last_report.elapsed() >= Duration::from_millis(75) || written == size {
                    report.set(Progress::Receiving {
                        name: name.clone(),
                        written,
                        total: size,
                    });
                    last_report = std::time::Instant::now();
                }
            }
            FileReply::Complete if written == size => break,
            FileReply::Failed { reason } => return Err(reason),
            _ => return Err("Incomplete or out-of-order file transfer".into()),
        }
    }
    tokio::task::block_in_place(|| publish(partial, &folder, &name)).map_err(|e| e.to_string())
}

fn task_folder(downloads: &Path, target: &FileTarget) -> io::Result<PathBuf> {
    fs::create_dir_all(downloads)?;
    let mut folder = downloads.to_owned();
    for name in [
        "Vilicus".into(),
        component(target.project.as_deref().unwrap_or(""), "Other sessions"),
        component(target.task.as_deref().unwrap_or(""), "Unnamed session"),
    ] {
        // Links and junctions in these three app-controlled path components are refused.
        folder = plain_folder(&folder, &name)?.0;
    }
    Ok(folder)
}

fn publish(mut partial: NamedTempFile, folder: &Path, name: &str) -> io::Result<PathBuf> {
    partial.as_file_mut().sync_all()?;
    let mut partial = Some(partial);
    place_free(folder, name, |dest| {
        let file = partial.take().expect("kept while its name is taken");
        file.persist_noclobber(dest).map(drop).map_err(|e| {
            partial = Some(e.file);
            e.error
        })
    })
}

#[cfg(test)]
mod tests {
    use super::tidy;

    #[test]
    fn a_found_path_reads_like_one_of_its_own_machine() {
        for (path, tidied) in [
            (r"C:\work\app\src/main.rs", r"C:\work\app\src\main.rs"),
            (r"C:\work\app\./src//main.rs", r"C:\work\app\src\main.rs"),
            (r"C:\work\app\../lib/a.rs", r"C:\work\lib\a.rs"),
            (r"d:/../a.rs", r"d:\a.rs"),
            ("/home/me/app/./src//main.rs", "/home/me/app/src/main.rs"),
            // Not the same as /home/me/a.rs when app is a symbolic link.
            ("/home/me/app/../a.rs", "/home/me/app/../a.rs"),
            // A backslash is an ordinary character in a Linux name.
            (r"/home/me/odd\name", r"/home/me/odd\name"),
        ] {
            assert_eq!(tidy(path), tidied, "{path}");
        }
    }
}
