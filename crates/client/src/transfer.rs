//! The two ends of a file transfer with a session's computer, for whoever has or takes the bytes:
//! the desktop's uploads and downloads, and the web gateway passing a browser's on.

use vilicus_protocol::{
    FEATURE_FILE_DOWNLOADS, FEATURE_FILE_UPLOADS, FILE_CHUNK_SIZE, FileReply, FileRequest,
    UPLOAD_PIECE, Uuid,
};

use crate::{
    Client, MachineConfig,
    connection::{Conn, file_connection},
    download::find,
};

/// How to reach a machine for a file transfer, which has a connection of its own.
pub struct Route {
    pub(crate) config: MachineConfig,
    last: Option<String>,
    was_relayed: bool,
}

impl Client {
    pub fn file_route(&self, machine: usize) -> Route {
        let state = self.lock(machine);
        Route {
            config: state.config.clone(),
            last: state.last_address.clone(),
            was_relayed: state.via.is_some(),
        }
    }
}

impl Route {
    /// Whether the machine is reached as a member of the network, over an encrypted connection.
    pub(crate) fn is_member(&self) -> bool {
        self.config.key.is_some() && self.config.id.is_some()
    }

    pub(crate) async fn connect(&self, feature: &str) -> Result<Conn, String> {
        let last = self.last.as_deref();
        file_connection(&self.config, last, self.was_relayed, feature).await
    }

    /// Files never go to or come from another computer with a token alone.
    fn check(&self) -> Result<(), String> {
        if self.config.this_computer || self.is_member() {
            return Ok(());
        }
        Err("Join the machine network to transfer files with this machine".into())
    }

    /// For files that go to this machine.
    pub async fn sending(&self) -> Result<Sending, String> {
        self.check()?;
        Ok(Sending::new(self.connect(FEATURE_FILE_UPLOADS).await?))
    }

    /// The file `path` names in `session`'s output, looked up as [`Client::find_path`] does.
    pub async fn receiving(
        &self,
        session: Uuid,
        path: String,
        launch: String,
    ) -> Result<Receiving, String> {
        self.check()?;
        let mut conn = self.connect(FEATURE_FILE_DOWNLOADS).await?;
        let transfer = Uuid::new_v4();
        let found = find(&mut conn, transfer, session, path, launch).await?;
        Ok(Receiving {
            name: found.name,
            size: found.size,
            conn,
            transfer,
            read: 0,
        })
    }
}

/// Files on their way to a machine, one after the other: `create`, `write` all of its bytes,
/// `finish`. Dropped before that, nothing of the file stays there.
pub struct Sending {
    conn: Conn,
    transfer: Uuid,
    offset: u64,
    size: u64,
}

impl Sending {
    fn new(conn: Conn) -> Sending {
        Sending {
            conn,
            transfer: Uuid::new_v4(),
            offset: 0,
            size: 0,
        }
    }

    /// Starts a file of `size` bytes. The helper chooses the folder and makes the name safe.
    pub async fn create(&mut self, session: Uuid, name: &str, size: u64) -> Result<(), String> {
        (self.transfer, self.offset, self.size) = (Uuid::new_v4(), 0, size);
        let name = name.to_owned();
        self.ready(FileRequest::Create {
            session,
            name,
            size,
        })
        .await
    }

    /// The next bytes, at most [`UPLOAD_PIECE`]. Returns how many the machine has by now.
    pub async fn write(&mut self, data: Vec<u8>) -> Result<u64, String> {
        let length = data.len() as u64;
        if data.len() > UPLOAD_PIECE || length > self.size - self.offset {
            return Err("More data than expected for this file".into());
        }
        let offset = self.offset;
        self.offset += length;
        self.ready(FileRequest::Write { offset, data }).await?;
        Ok(self.offset)
    }

    /// The file's full path on the machine, once all of it is there.
    pub async fn finish(&mut self) -> Result<String, String> {
        match self
            .conn
            .file_request(self.transfer, FileRequest::Finish)
            .await?
        {
            FileReply::Stored { path } => Ok(path),
            FileReply::Failed { reason } => Err(reason),
            _ => Err("Expected the uploaded file's path".into()),
        }
    }

    async fn ready(&mut self, action: FileRequest) -> Result<(), String> {
        match self.conn.file_request(self.transfer, action).await? {
            FileReply::Ready { offset } if offset == self.offset => Ok(()),
            FileReply::Failed { reason } => Err(reason),
            _ => Err("Out-of-order file transfer".into()),
        }
    }
}

/// A file coming from a machine.
pub struct Receiving {
    pub name: String,
    pub size: u64,
    conn: Conn,
    transfer: Uuid,
    read: u64,
}

impl Receiving {
    /// The next bytes; `None` once the file is complete and didn't change meanwhile.
    pub async fn read(&mut self) -> Result<Option<Vec<u8>>, String> {
        let data = chunk(&mut self.conn, self.transfer, self.read, self.size).await?;
        self.read += data.as_ref().map_or(0, |d| d.len() as u64);
        Ok(data)
    }
}

/// The bytes at `offset` of a found file of `size` bytes; `None` at its end.
pub(crate) async fn chunk(
    conn: &mut Conn,
    transfer: Uuid,
    offset: u64,
    size: u64,
) -> Result<Option<Vec<u8>>, String> {
    match conn
        .file_request(transfer, FileRequest::Read { offset })
        .await?
    {
        FileReply::Chunk { offset: at, data }
            if at == offset
                && !data.is_empty()
                && data.len() <= FILE_CHUNK_SIZE
                && data.len() as u64 <= size - offset =>
        {
            Ok(Some(data))
        }
        FileReply::Complete if offset == size => Ok(None),
        FileReply::Failed { reason } => Err(reason),
        _ => Err("Incomplete or out-of-order file transfer".into()),
    }
}
