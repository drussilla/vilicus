//! The channel between a session host (`vilicus.exe session-host`) and the background part:
//! one per-user named pipe, length-prefixed JSON frames and the version-1 messages.
//!
//! Version 1 is frozen: new message types are added, never changed, and a type this build
//! doesn't know reads as `Unknown`. The pure parts (frames, messages, [`dacl_sddl`]) build
//! everywhere; the pipe and its security are Windows only.

use std::io;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use vilicus_protocol::{SessionStatus, Uuid};

use crate::direnv::EnvChanges;

/// The channel version this build speaks.
pub const CHANNEL_VERSION: u32 = 1;

/// The largest frame accepted, in bytes of JSON.
pub const MAX_FRAME: usize = 64 * 1024 * 1024;

/// What a host knows about its session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busy: Option<bool>,
    pub command: String,
    pub cwd: String,
    pub started_at: u64,
    pub title: String,
    pub cols: u16,
    pub rows: u16,
    pub status: SessionStatus,
    pub project: Option<String>,
    pub task: Option<String>,
}

/// What the background part asks a host to start.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StartSpec {
    pub shell: String,
    pub command: String,
    pub cwd: Option<String>,
    pub cols: u16,
    pub rows: u16,
    pub env: EnvChanges,
    pub project: Option<String>,
    pub task: Option<String>,
}

/// Host to background part.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostMsg {
    Hello {
        version: u32,
        features: Vec<String>,
        id: Uuid,
        pid: u32,
        session: Option<HostInfo>,
    },
    Started {
        info: HostInfo,
    },
    StartFailed {
        error: String,
    },
    Output {
        #[serde(with = "vilicus_protocol::b64")]
        data: Vec<u8>,
    },
    /// A managed Codex terminal reported its composer state. The helper verifies the native
    /// CLI under this shell before releasing the initial prompt.
    CodexComposer {
        shell_pid: u32,
        shell_created: u64,
        idle: bool,
    },
    Resized {
        cols: u16,
        rows: u16,
    },
    Snapshot {
        request: u64,
        cols: u16,
        rows: u16,
        #[serde(with = "vilicus_protocol::b64")]
        data: Vec<u8>,
    },
    Title {
        title: String,
    },
    Busy {
        busy: bool,
    },
    Exited {
        code: u32,
    },
    Log {
        line: String,
    },
    #[serde(other)]
    Unknown,
}

/// Background part to host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CtlMsg {
    Welcome {
        version: u32,
        features: Vec<String>,
    },
    Refused {
        reason: String,
    },
    Start {
        spec: StartSpec,
    },
    Input {
        #[serde(with = "vilicus_protocol::b64")]
        data: Vec<u8>,
    },
    Resize {
        cols: u16,
        rows: u16,
    },
    Snapshot {
        request: u64,
    },
    Labels {
        project: Option<String>,
        task: Option<String>,
    },
    Close,
    #[serde(other)]
    Unknown,
}

/// Writes one frame: the JSON length as `u32` little-endian, then the JSON.
pub async fn write_frame<W: AsyncWrite + Unpin, M: Serialize>(
    w: &mut W,
    msg: &M,
) -> io::Result<()> {
    // Reserve the length prefix up front. A large snapshot needs only one
    // serialized buffer, even while the pipe writer waits for the helper.
    let mut frame = Vec::with_capacity(128);
    frame.extend_from_slice(&[0; 4]);
    serde_json::to_writer(&mut frame, msg).map_err(io::Error::other)?;
    let len = frame.len() - 4;
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "message too large for a frame",
        ));
    }
    // One write, so a frame is never torn by another writer's.
    frame[..4].copy_from_slice(&(len as u32).to_le_bytes());
    w.write_all(&frame).await?;
    w.flush().await
}

/// Reads one frame. `None` at EOF between frames; `InvalidData` for a length over
/// [`MAX_FRAME`] (checked before allocating) or JSON that is not a message; `UnexpectedEof`
/// inside a frame.
pub async fn read_frame<R: AsyncRead + Unpin, M: DeserializeOwned>(
    r: &mut R,
) -> io::Result<Option<M>> {
    let mut len = [0u8; 4];
    let mut got = 0;
    while got < len.len() {
        let n = r.read(&mut len[got..]).await?;
        if n == 0 {
            return if got == 0 {
                Ok(None)
            } else {
                Err(io::ErrorKind::UnexpectedEof.into())
            };
        }
        got += n;
    }
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame larger than the maximum",
        ));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await?;
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// The security descriptor (SDDL) that grants only `sid` full access and inherits nothing.
pub fn dacl_sddl(sid: &str) -> String {
    format!("D:P(A;;GA;;;{sid})")
}

#[cfg(windows)]
pub use win::{
    client_is_same_user, connect, create_server, hooks_pipe_name, pipe_name, scratch_pipe_name,
    server_is_same_user,
};

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::io;
    use std::os::windows::io::{AsRawHandle, RawHandle};
    use std::time::Duration;

    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
    };
    use vilicus_protocol::Uuid;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::System::Pipes::{
        GetNamedPipeClientProcessId, GetNamedPipeServerProcessId,
    };
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentProcessId, OpenProcess, OpenProcessToken,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    use super::dacl_sddl;

    const ERROR_PIPE_BUSY: i32 = 231;
    const SDDL_REVISION_1: u32 = 1;

    /// A handle closed on drop.
    struct Owned(HANDLE);

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: the handle was opened by us and is closed once, here.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// The string form of the user SID of `token`.
    fn token_user_sid(token: HANDLE) -> io::Result<String> {
        let mut len = 0u32;
        // SAFETY: a size query with a null buffer; `len` receives the needed size.
        unsafe { GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut len) };
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        // u64 elements keep the buffer aligned for TOKEN_USER.
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        // SAFETY: `buf` is at least `len` bytes, as the size query said.
        let ok = unsafe {
            GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), len, &mut len)
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the buffer now holds a TOKEN_USER whose SID points into the same buffer.
        let sid = unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        let mut text: *mut u16 = std::ptr::null_mut();
        // SAFETY: `sid` is valid for the call; `text` receives a LocalAlloc'd string.
        if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `text` is a NUL-terminated UTF-16 string, copied and then freed once.
        unsafe {
            let mut n = 0;
            while *text.add(n) != 0 {
                n += 1;
            }
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(text, n));
            LocalFree(text.cast());
            Ok(s)
        }
    }

    /// The SID string of the user this process runs as.
    fn own_sid() -> io::Result<String> {
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: the pseudo handle of the current process is valid; `token` receives a handle.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = Owned(token);
        token_user_sid(token.0)
    }

    /// The SID string of the user process `pid` runs as.
    fn process_sid(pid: u32) -> io::Result<String> {
        // SAFETY: plain call; a null result is checked below.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return Err(io::Error::last_os_error());
        }
        let process = Owned(process);
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: `process` is a valid handle; `token` receives a handle.
        if unsafe { OpenProcessToken(process.0, TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = Owned(token);
        token_user_sid(token.0)
    }

    /// `\\.\pipe\vilicus-hosts-<SID>-<logon session id>`: the user and the logon (Terminal
    /// Services) session, so two users, or two sessions of one user, never share a pipe.
    pub fn pipe_name() -> io::Result<String> {
        let sid = own_sid()?;
        let mut session = 0u32;
        // SAFETY: plain call with a valid out pointer.
        if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(format!(r"\\.\pipe\vilicus-hosts-{sid}-{session}"))
    }

    /// `\\.\pipe\vilicus-hooks-<SID>-<logon session id>`: where `vilicus hook` hands Claude
    /// Code's hook events to the background part. Built like [`pipe_name`].
    pub fn hooks_pipe_name() -> io::Result<String> {
        let name = pipe_name()?;
        Ok(name.replacen("vilicus-hosts-", "vilicus-hooks-", 1))
    }

    /// A pipe name for tests, never the real one.
    pub fn scratch_pipe_name(tag: &str) -> String {
        format!(
            r"\\.\pipe\vilicus-test-{}-{tag}-{}",
            std::process::id(),
            Uuid::new_v4()
        )
    }

    /// A server end that only the current user may open and no remote client may reach.
    /// `first` makes it fail when the name already has an instance, so a second background
    /// part (or a squatter) is noticed.
    pub fn create_server(name: &str, first: bool) -> io::Result<NamedPipeServer> {
        let sddl: Vec<u16> = dacl_sddl(&own_sid()?)
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let mut descriptor: *mut c_void = std::ptr::null_mut();
        // SAFETY: `sddl` is NUL-terminated; `descriptor` receives a LocalAlloc'd descriptor.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut attrs = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        // SAFETY: `attrs` and the descriptor outlive the call; the pipe copies them.
        let server = unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(
                    name,
                    (&mut attrs as *mut SECURITY_ATTRIBUTES).cast(),
                )
        };
        // SAFETY: the descriptor was allocated by the conversion call and is freed once.
        unsafe { LocalFree(descriptor) };
        server
    }

    /// One attempt to connect; waits briefly while every instance is busy.
    pub async fn connect(name: &str) -> io::Result<NamedPipeClient> {
        let mut tries = 0;
        loop {
            match ClientOptions::new().open(name) {
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && tries < 20 => {
                    tries += 1;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                other => return other,
            }
        }
    }

    fn same_user(
        pipe: RawHandle,
        peer_pid: unsafe extern "system" fn(HANDLE, *mut u32) -> i32,
    ) -> io::Result<bool> {
        let mut pid = 0u32;
        // SAFETY: `pipe` is a live pipe handle borrowed from its owner; `pid` is a valid out pointer.
        if unsafe { peer_pid(pipe as HANDLE, &mut pid) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(process_sid(pid)? == own_sid()?)
    }

    /// Whether the process on the client end runs as the same user as this one.
    pub fn client_is_same_user(pipe: &NamedPipeServer) -> io::Result<bool> {
        same_user(pipe.as_raw_handle(), GetNamedPipeClientProcessId)
    }

    /// Whether the process on the server end runs as the same user as this one.
    pub fn server_is_same_user(pipe: &NamedPipeClient) -> io::Result<bool> {
        same_user(pipe.as_raw_handle(), GetNamedPipeServerProcessId)
    }
}

#[cfg(windows)]
pub use tokio::net::windows::named_pipe::{NamedPipeClient as Client, NamedPipeServer as Server};

#[cfg(unix)]
mod unix {
    use std::{fs, io, path::Path};
    use tokio::net::{UnixListener, UnixStream};

    pub type Client = UnixStream;
    pub type Server = UnixStream;

    fn socket(name: &str) -> io::Result<String> {
        crate::unix::runtime_dir()?
            .join(name)
            .into_os_string()
            .into_string()
            .map_err(|_| io::Error::other("invalid socket path"))
    }

    pub fn pipe_name() -> io::Result<String> {
        socket("hosts.sock")
    }

    pub fn hooks_pipe_name() -> io::Result<String> {
        socket("hooks.sock")
    }

    pub fn scratch_pipe_name(_tag: &str) -> String {
        socket(&format!("{}.sock", uuid::Uuid::new_v4().simple()))
            .expect("Vilicus runtime directory")
    }

    pub struct Listener {
        socket: std::path::PathBuf,
        listener: UnixListener,
        _lock: fs::File,
    }

    impl Listener {
        pub async fn accept(&self) -> io::Result<(UnixStream, tokio::net::unix::SocketAddr)> {
            self.listener.accept().await
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.socket);
        }
    }

    pub fn listen(name: &str) -> io::Result<Listener> {
        let path = Path::new(name);
        let lock = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("lock"))?;
        lock.try_lock().map_err(io::Error::from)?;
        // A killed listener leaves a socket entry. The lock proves no Vilicus listener owns it.
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        Ok(Listener {
            socket: path.to_owned(),
            listener: UnixListener::bind(path)?,
            _lock: lock,
        })
    }

    pub async fn connect(name: &str) -> io::Result<Client> {
        UnixStream::connect(name).await
    }

    pub fn client_is_same_user(stream: &Server) -> io::Result<bool> {
        Ok(stream.peer_cred()?.uid() == crate::unix::uid())
    }

    pub use client_is_same_user as server_is_same_user;
}

#[cfg(unix)]
pub use unix::*;

#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> HostInfo {
        HostInfo {
            busy: None,
            command: "claude".into(),
            cwd: r"C:\prj".into(),
            started_at: 1_700_000_000,
            title: "t".into(),
            cols: 120,
            rows: 30,
            status: SessionStatus::Exited { code: 3 },
            project: Some("p".into()),
            task: None,
        }
    }

    #[test]
    fn busy_message_and_hello_field() {
        assert_eq!(
            serde_json::to_value(HostMsg::Busy { busy: true }).unwrap(),
            serde_json::json!({"type": "busy", "busy": true})
        );
        let legacy = serde_json::to_value(info()).unwrap();
        assert!(legacy.get("busy").is_none());
        assert_eq!(
            serde_json::from_value::<HostInfo>(legacy).unwrap().busy,
            None
        );
    }

    #[tokio::test]
    async fn frames_round_trip_both_directions() {
        let (mut a, mut b) = tokio::io::duplex(64 * 1024);
        let hello = HostMsg::Hello {
            version: CHANNEL_VERSION,
            features: vec!["x".into()],
            id: Uuid::new_v4(),
            pid: 42,
            session: Some(info()),
        };
        write_frame(&mut a, &hello).await.unwrap();
        assert_eq!(read_frame::<_, HostMsg>(&mut b).await.unwrap(), Some(hello));
        let start = CtlMsg::Start {
            spec: StartSpec {
                shell: "pwsh".into(),
                command: "claude".into(),
                cwd: Some(r"C:\prj".into()),
                cols: 80,
                rows: 24,
                env: vec![("A".into(), Some("1".into())), ("B".into(), None)],
                project: None,
                task: Some("t".into()),
            },
        };
        write_frame(&mut b, &start).await.unwrap();
        assert_eq!(read_frame::<_, CtlMsg>(&mut a).await.unwrap(), Some(start));
    }

    #[test]
    fn the_wire_format_of_version_1_is_frozen() {
        assert_eq!(
            serde_json::to_string(&HostMsg::Output {
                data: b"hi".to_vec()
            })
            .unwrap(),
            r#"{"type":"output","data":"aGk="}"#
        );
        assert_eq!(
            serde_json::to_string(&CtlMsg::Close).unwrap(),
            r#"{"type":"close"}"#
        );
        assert_eq!(
            serde_json::to_string(&CtlMsg::Snapshot { request: 7 }).unwrap(),
            r#"{"type":"snapshot","request":7}"#
        );
    }

    #[test]
    fn an_unknown_message_type_reads_as_unknown() {
        assert_eq!(
            serde_json::from_str::<HostMsg>(r#"{"type":"from_the_future","x":1}"#).unwrap(),
            HostMsg::Unknown
        );
        assert_eq!(
            serde_json::from_str::<CtlMsg>(r#"{"type":"from_the_future"}"#).unwrap(),
            CtlMsg::Unknown
        );
    }

    #[tokio::test]
    async fn output_frame_keeps_its_length_prefix_and_wire_bytes() {
        let msg = HostMsg::Output {
            data: b"hi".to_vec(),
        };
        let mut frame = Vec::new();
        write_frame(&mut frame, &msg).await.unwrap();
        let body = br#"{"type":"output","data":"aGk="}"#;
        assert_eq!(frame[..4], (body.len() as u32).to_le_bytes());
        assert_eq!(&frame[4..], body);
    }

    #[tokio::test]
    async fn an_oversized_frame_is_refused_before_reading_it() {
        let mut bytes: &[u8] = &((MAX_FRAME as u32) + 1).to_le_bytes();
        let err = read_frame::<_, HostMsg>(&mut bytes).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn a_frame_that_is_not_a_message_is_invalid_data() {
        let mut bytes = 2u32.to_le_bytes().to_vec();
        bytes.extend_from_slice(b"[]");
        let err = read_frame::<_, HostMsg>(&mut bytes.as_slice())
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn eof_between_frames_is_none_and_inside_a_frame_is_an_error() {
        let mut empty: &[u8] = &[];
        assert_eq!(read_frame::<_, HostMsg>(&mut empty).await.unwrap(), None);
        let mut half_length: &[u8] = &[5, 0];
        let err = read_frame::<_, HostMsg>(&mut half_length)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        let mut half_body = 10u32.to_le_bytes().to_vec();
        half_body.extend_from_slice(b"{\"ty");
        let err = read_frame::<_, HostMsg>(&mut half_body.as_slice())
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn the_dacl_grants_only_the_given_user() {
        assert_eq!(
            dacl_sddl("S-1-5-21-1-2-3-1001"),
            "D:P(A;;GA;;;S-1-5-21-1-2-3-1001)"
        );
    }

    #[cfg(windows)]
    #[test]
    fn the_pipe_name_carries_the_user_and_the_logon_session() {
        let mut session = 0u32;
        // SAFETY: plain call with a valid out pointer.
        unsafe {
            windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId(
                std::process::id(),
                &mut session,
            )
        };
        let name = pipe_name().unwrap();
        assert!(name.starts_with(r"\\.\pipe\vilicus-hosts-S-1-"), "{name}");
        assert!(name.ends_with(&format!("-{session}")), "{name}");
    }

    #[cfg(windows)]
    #[test]
    fn the_hooks_pipe_differs_from_the_hosts_pipe_only_in_its_name() {
        let hosts = pipe_name().unwrap();
        let hooks = hooks_pipe_name().unwrap();
        assert_eq!(hooks.replace("vilicus-hooks-", "vilicus-hosts-"), hosts);
        assert_ne!(hooks, hosts);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_client_of_the_same_user_connects_and_both_ends_check_out() {
        let name = scratch_pipe_name("same-user");
        let mut server = create_server(&name, true).unwrap();
        let mut client = connect(&name).await.unwrap();
        server.connect().await.unwrap();
        assert!(client_is_same_user(&server).unwrap());
        assert!(server_is_same_user(&client).unwrap());
        write_frame(&mut client, &CtlMsg::Close).await.unwrap();
        assert_eq!(
            read_frame::<_, CtlMsg>(&mut server).await.unwrap(),
            Some(CtlMsg::Close)
        );
        write_frame(&mut server, &HostMsg::Exited { code: 0 })
            .await
            .unwrap();
        assert_eq!(
            read_frame::<_, HostMsg>(&mut client).await.unwrap(),
            Some(HostMsg::Exited { code: 0 })
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_second_first_instance_is_refused() {
        let name = scratch_pipe_name("first");
        let _first = create_server(&name, true).unwrap();
        assert!(create_server(&name, true).is_err());
        assert!(create_server(&name, false).is_ok());
    }
}
