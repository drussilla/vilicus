//! Uploading files of this computer to a session's computer, into its project's folder there.

use std::{
    fs::{File, Metadata},
    io::Read,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use tokio::{sync::watch, task::JoinHandle};
use vilicus_protocol::{UPLOAD_PIECE, Uuid};

use crate::{
    Client, Wake,
    transfer::{Route, Sending},
};

/// How an upload of some files goes.
#[derive(Clone, PartialEq, Debug)]
pub struct Progress {
    pub stage: Stage,
    /// The full paths on the other computer of the files uploaded so far, in the order given.
    pub stored: Vec<String>,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Stage {
    Connecting,
    Sending {
        name: String,
        /// Bytes of all the files together.
        sent: u64,
        total: u64,
    },
    Finished,
    Failed(String),
}

/// Files on their way to another computer. Dropping it cancels what isn't uploaded yet.
pub struct Upload {
    progress: watch::Receiver<Progress>,
    worker: JoinHandle<()>,
}

impl Upload {
    pub fn progress(&self) -> Progress {
        self.progress.borrow().clone()
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

impl Client {
    /// Uploads `files` for `session` on another computer, one after the other. The helper there
    /// chooses the folder.
    pub fn upload(&self, machine: usize, session: Uuid, files: Vec<PathBuf>) -> Upload {
        let route = self.file_route(machine);
        let (progress, receiver) = watch::channel(Progress {
            stage: Stage::Connecting,
            stored: Vec::new(),
        });
        let report = Reporter {
            progress,
            wake: self.wake.clone(),
        };
        let worker = self.runtime.as_ref().unwrap().spawn(async move {
            let sent = send_all(route, session, &files, &report).await;
            report.stage(match sent {
                Ok(()) => Stage::Finished,
                Err(reason) => Stage::Failed(reason),
            });
        });
        Upload {
            progress: receiver,
            worker,
        }
    }
}

struct Reporter {
    progress: watch::Sender<Progress>,
    wake: Wake,
}

impl Reporter {
    fn stage(&self, stage: Stage) {
        self.progress.send_modify(|p| p.stage = stage);
        (self.wake)();
    }
}

async fn send_all(
    route: Route,
    session: Uuid,
    files: &[PathBuf],
    report: &Reporter,
) -> Result<(), String> {
    if !route.is_member() {
        return Err("Join the machine network to upload files".into());
    }
    // All of them before the first byte goes out: a folder among them sends nothing.
    let sizes = tokio::task::block_in_place(|| {
        let sizes = files.iter().map(|path| Ok(regular(path)?.len()));
        sizes.collect::<Result<Vec<u64>, String>>()
    })?;
    let total = sizes.iter().sum();
    let mut to = route.sending().await?;
    let mut before = 0;
    for (path, size) in files.iter().zip(sizes) {
        let name = name_of(path);
        let mut shown: Option<Instant> = None;
        let sent = |sent: u64| {
            if shown.is_none_or(|at| at.elapsed() >= Duration::from_millis(75)) {
                shown = Some(Instant::now());
                report.stage(Stage::Sending {
                    name: name.clone(),
                    sent: before + sent,
                    total,
                });
            }
        };
        let stored = send(&mut to, session, path, &name, size, sent).await?;
        report.progress.send_modify(|p| p.stored.push(stored));
        before += size;
    }
    Ok(())
}

/// What is known of the file at `path`, or why it can't be uploaded.
fn regular(path: &Path) -> Result<Metadata, String> {
    let meta = path
        .metadata()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if meta.is_dir() {
        return Err(format!("{} is a folder. Upload files", name_of(path)));
    }
    if !meta.is_file() {
        return Err(format!("{} is not a file", name_of(path)));
    }
    Ok(meta)
}

fn name_of(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into(),
    )
}

/// Sends one file of `size` bytes: its full path on the other computer.
async fn send(
    to: &mut Sending,
    session: Uuid,
    path: &Path,
    name: &str,
    size: u64,
    mut sent: impl FnMut(u64),
) -> Result<String, String> {
    let changed = || format!("{name} changed while it was uploaded");
    let failed = |e: std::io::Error| format!("{name}: {e}");
    let (mut file, meta) = tokio::task::block_in_place(|| {
        let file = File::open(path)?;
        let meta = file.metadata()?;
        Ok((file, meta))
    })
    .map_err(failed)?;
    if !meta.is_file() || meta.len() != size {
        return Err(changed());
    }
    to.create(session, name, size).await?;
    let mut offset = 0;
    sent(offset);
    while offset < size {
        let mut data = vec![0; (size - offset).min(UPLOAD_PIECE as u64) as usize];
        tokio::task::block_in_place(|| file.read_exact(&mut data)).map_err(|e| match e.kind() {
            std::io::ErrorKind::UnexpectedEof => changed(),
            _ => failed(e),
        })?;
        offset = to.write(data).await?;
        sent(offset);
    }
    let now = tokio::task::block_in_place(|| file.metadata()).map_err(failed)?;
    if now.len() != size || now.modified().ok() != meta.modified().ok() {
        return Err(changed());
    }
    to.finish().await
}
