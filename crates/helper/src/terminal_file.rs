use std::{
    fs::{File, OpenOptions},
    io::{self, Read},
    path::Path,
    time::SystemTime,
};
use vilicus_protocol::{FILE_CHUNK_SIZE, FileReply, FileRequest, Uuid};

use crate::{hub::Hub, upload::Sink};

/// The one open file of an authenticated connection: sent to the client, or received from it.
pub(crate) enum Open {
    Source(Source),
    Sink(Sink),
}

/// A file being sent. The client requests the next chunk
/// after writing the previous one. Disconnecting releases the handle.
pub(crate) struct Source {
    id: Uuid,
    file: File,
    size: u64,
    modified: SystemTime,
    offset: u64,
}

fn source_path(text: &str) -> &Path {
    // Markdown links can spell a Windows drive path as /C:/dir/file.
    #[cfg(windows)]
    if matches!(text.as_bytes(), [b'/', drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic())
    {
        return Path::new(&text[1..]);
    }
    Path::new(text)
}

fn regular_file(path: &Path) -> io::Result<File> {
    let invalid = || io::Error::other("Choose a regular file on this machine");
    if !path.is_absolute() {
        return Err(invalid());
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        let disk_path = |p: &Path| {
            matches!(p.components().next(),
            Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        };
        if !disk_path(path)
            || path.components().any(
                |c| matches!(c, Component::Normal(name) if name.to_string_lossy().contains(':')),
            )
        {
            return Err(invalid());
        }
        let resolved = path.canonicalize()?;
        if !disk_path(&resolved) {
            return Err(invalid());
        }
    }
    if !path.metadata()?.is_file() {
        return Err(invalid());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A FIFO can replace a regular file between metadata and open.
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid());
    }
    Ok(file)
}

impl Source {
    fn open(id: Uuid, path: &Path) -> io::Result<Self> {
        let file = regular_file(path)?;
        let metadata = file.metadata()?;
        Ok(Self {
            id,
            file,
            size: metadata.len(),
            modified: metadata.modified()?,
            offset: 0,
        })
    }

    fn read(&mut self, offset: u64) -> io::Result<FileReply> {
        if offset != self.offset {
            return Err(io::Error::other("Unexpected file offset"));
        }
        if offset == self.size {
            let metadata = self.file.metadata()?;
            if metadata.len() != self.size || metadata.modified()? != self.modified {
                return Err(io::Error::other("File changed during download"));
            }
            return Ok(FileReply::Complete);
        }
        let mut data = vec![0; (self.size - offset).min(FILE_CHUNK_SIZE as u64) as usize];
        self.file.read_exact(&mut data)?;
        self.offset += data.len() as u64;
        Ok(FileReply::Chunk { offset, data })
    }
}

pub(crate) fn handle(
    hub: &Hub,
    previous: Option<Open>,
    id: Uuid,
    action: FileRequest,
) -> (Option<Open>, FileReply) {
    let fail = |reason: &str| {
        (
            None,
            FileReply::Failed {
                reason: reason.into(),
            },
        )
    };
    match action {
        FileRequest::Resolve {
            session,
            path,
            base,
        } => {
            let Some((cwd, recorded)) = hub.file_base(session) else {
                return fail("Session is no longer available");
            };
            if path.is_empty() || path.chars().any(char::is_control) {
                return fail("Invalid file path");
            }
            let path = source_path(&path);
            let recorded = recorded && base.is_none();
            let base = path.is_relative().then(|| base.unwrap_or(cwd));
            let target = match &base {
                Some(base) if Path::new(base).is_absolute() => Path::new(base).join(path),
                Some(_) => return fail("The session directory must be absolute"),
                None => path.to_owned(),
            };
            let name = target
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_owned();
            let (source, size, error) = match Source::open(id, &target) {
                Ok(source) => {
                    let size = source.size;
                    (Some(Open::Source(source)), size, None)
                }
                Err(e) => (None, 0, Some(e.to_string())),
            };
            (
                source,
                FileReply::Location {
                    path: target.display().to_string(),
                    name,
                    base,
                    recorded,
                    size,
                    error,
                },
            )
        }
        FileRequest::Read { offset } => {
            let mut file = match previous {
                Some(Open::Source(file)) if file.id == id => file,
                _ => return fail("File offer expired. Retry the download"),
            };
            match file.read(offset) {
                Ok(FileReply::Complete) => (None, FileReply::Complete),
                Ok(chunk) => (Some(Open::Source(file)), chunk),
                Err(e) => fail(&e.to_string()),
            }
        }
        FileRequest::Create {
            session,
            name,
            size,
        } => {
            let Some(to) = hub.upload_destination(session) else {
                return fail("Session is no longer available");
            };
            match Sink::create(id, &to, &name, size) {
                Ok(sink) => (Some(Open::Sink(sink)), FileReply::Ready { offset: 0 }),
                Err(e) => fail(&e.to_string()),
            }
        }
        FileRequest::Write { .. } | FileRequest::Finish => {
            let mut sink = match previous {
                Some(Open::Sink(sink)) if sink.id == id => sink,
                _ => return fail("The upload expired. Retry it"),
            };
            if let FileRequest::Write { offset, data } = action {
                match sink.write(offset, &data) {
                    Ok(offset) => (Some(Open::Sink(sink)), FileReply::Ready { offset }),
                    Err(e) => fail(&e.to_string()),
                }
            } else {
                match sink.finish() {
                    Ok(path) => {
                        let path = path.display().to_string();
                        (None, FileReply::Stored { path })
                    }
                    Err(e) => fail(&e.to_string()),
                }
            }
        }
    }
}
