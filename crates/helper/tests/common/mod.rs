//! An in-process helper on a random port, and a raw WebSocket client to drive it.

use std::{net::SocketAddr, ops::Deref, path::PathBuf, sync::Arc, time::Duration};

use futures_util::{SinkExt, StreamExt};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time::{Instant, timeout, timeout_at},
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};
use vilicus_helper::{Hub, HubConfig, network::NetworkConfig, serve, shell::default_shell};
use vilicus_protocol::{ClientMsg, HISTORY_LINES, PROTOCOL_VERSION, ServerMsg, SessionInfo, Uuid};
use vilicus_secure::{Mode, NetworkKey, Opener, Sealer, SecureError, initiate};
use vilicus_term::Screen;

pub type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub const TOKEN: &str = "test-token-0123456789abcdef";
pub const TIMEOUT: Duration = Duration::from_secs(30);

/// A hub under test. Sessions run in their hosts and outlive the hub, so dropping this ends
/// every session the hub has, also when the test fails.
pub struct TestHub(Arc<Hub>);

impl TestHub {
    pub fn new(cfg: HubConfig) -> TestHub {
        TestHub(Hub::new(cfg))
    }
}

impl Deref for TestHub {
    type Target = Arc<Hub>;
    fn deref(&self) -> &Arc<Hub> {
        &self.0
    }
}

impl Drop for TestHub {
    fn drop(&mut self) {
        // Hosts of an earlier hub of the test may still be on their way back (at once without
        // markers).
        self.0.wait_for_hosts(Duration::from_secs(5));
        self.0.end_all();
    }
}

/// Starts a helper on `127.0.0.1:0` that accepts `token`.
pub async fn start(token: &str) -> (SocketAddr, TestHub) {
    start_with(HubConfig {
        token: token.into(),
        hostname: "test-host".into(),
        shell: default_shell(),
        ..Default::default()
    })
    .await
}

/// Starts a helper on `127.0.0.1:0` with `cfg`.
pub async fn start_with(cfg: HubConfig) -> (SocketAddr, TestHub) {
    let hub = TestHub::new(cfg);
    let (addr, _server) = serve_on_any_port(&hub).await;
    (addr, hub)
}

/// Serves `hub` on `127.0.0.1:0` until the returned task is aborted or the runtime ends.
pub async fn serve_on_any_port(hub: &Arc<Hub>) -> (SocketAddr, JoinHandle<anyhow::Result<()>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    (addr, tokio::spawn(serve(listener, hub.clone())))
}

/// Starts a helper named `name` on `127.0.0.1:0` that accepts `TOKEN` and has a network of
/// its own, kept in a membership file in the returned temp folder (see `start_network_in`).
pub async fn start_network(name: &str) -> (SocketAddr, TestHub, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let (addr, hub) = start_network_in(name, dir.path().join("network.toml")).await;
    (addr, hub, dir)
}

/// Starts a helper named `name` on `127.0.0.1:0` that accepts `TOKEN`, with its membership in
/// `file` (made if missing, so tests can prepare or share one). Discovery is off and its own
/// addresses are forced to its listen address.
pub async fn start_network_in(name: &str, file: PathBuf) -> (SocketAddr, TestHub) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hub = TestHub::new(HubConfig {
        token: TOKEN.into(),
        hostname: name.into(),
        shell: default_shell(),
        network: Some(NetworkConfig {
            discovery: None,
            addresses: Some(vec![addr.to_string()]),
            ..NetworkConfig::new(file, addr.port())
        }),
        ..Default::default()
    });
    tokio::spawn(serve(listener, hub.0.clone()));
    (addr, hub)
}

/// The network key of `hub`, as its own windows get it.
pub fn hub_key(hub: &TestHub) -> NetworkKey {
    let info = hub.network_info(true).expect("the hub has a network");
    NetworkKey::from_hex(info.key.as_deref().expect("the key")).expect("a valid key")
}

/// A connection with the network key: every message sealed into Binary frames.
pub struct SecureWs {
    ws: Ws,
    sealer: Sealer,
    opener: Opener,
    /// The helper's `auth_ok` (`None` before `auth`).
    pub auth_ok: Option<ServerMsg>,
}

/// A connection that has run the member handshake with `key`, not authenticated yet; the
/// handshake's error if it failed.
pub async fn open_secure(addr: SocketAddr, key: &NetworkKey) -> Result<SecureWs, SecureError> {
    let mut ws = open(addr).await;
    let session = timeout(TIMEOUT, initiate(&mut ws, Mode::Member(key)))
        .await
        .expect("the handshake ends within the timeout")?;
    let (sealer, opener) = session.into_halves();
    Ok(SecureWs {
        ws,
        sealer,
        opener,
        auth_ok: None,
    })
}

/// A connection authenticated with `key` (and no token), announcing `features`; panics unless
/// the helper answers `auth_ok`, which is kept in `auth_ok`.
pub async fn connect_secure(addr: SocketAddr, key: &NetworkKey, features: &[&str]) -> SecureWs {
    let ws = open_secure(addr, key)
        .await
        .unwrap_or_else(|e| panic!("the secure handshake failed: {e}"));
    login_secure(ws, features).await
}

/// A connection to member `to` relayed by the background part at `addr` (a `relay` with
/// `token`), after the member handshake with `key` through it, not authenticated yet. The
/// `relay_failed` reason (or what else went wrong) if it fails.
pub async fn open_relayed(
    addr: SocketAddr,
    to: Uuid,
    token: &str,
    key: &NetworkKey,
) -> Result<SecureWs, String> {
    let mut ws = relay(addr, to, token).await?;
    let session = timeout(TIMEOUT, initiate(&mut ws, Mode::Member(key)))
        .await
        .map_err(|_| "no handshake through the relay in time".to_owned())?
        .map_err(|e| format!("the secure handshake through the relay failed: {e}"))?;
    let (sealer, opener) = session.into_halves();
    Ok(SecureWs {
        ws,
        sealer,
        opener,
        auth_ok: None,
    })
}

/// A plain connection to the background part at `addr` that asked it to relay to `to` (with
/// `token`) and got `relay_ok`; the `relay_failed` reason (or what else came) if not.
pub async fn relay(addr: SocketAddr, to: Uuid, token: &str) -> Result<Ws, String> {
    let mut ws = open(addr).await;
    send(
        &mut ws,
        ClientMsg::Relay {
            to,
            token: token.into(),
        },
    )
    .await;
    match next(&mut ws, TIMEOUT).await {
        Next::Msg(ServerMsg::RelayOk) => Ok(ws),
        Next::Msg(ServerMsg::RelayFailed { reason }) => Err(reason),
        other => Err(format!("expected relay_ok, got {other:?}")),
    }
}

/// A connection relayed to `to` by the background part at `addr` (with `TOKEN`), authenticated
/// with `key` and announcing `features`; panics unless the far end answers `auth_ok`.
pub async fn connect_relayed(
    addr: SocketAddr,
    to: Uuid,
    key: &NetworkKey,
    features: &[&str],
) -> SecureWs {
    let ws = open_relayed(addr, to, TOKEN, key)
        .await
        .unwrap_or_else(|e| panic!("relaying failed: {e}"));
    login_secure(ws, features).await
}

/// Sends `auth` (no token) announcing `features` on `ws`; panics unless the helper answers
/// `auth_ok`, which is kept in `auth_ok`.
async fn login_secure(mut ws: SecureWs, features: &[&str]) -> SecureWs {
    let mut msg = auth("", PROTOCOL_VERSION);
    if let ClientMsg::Auth { features: f, .. } = &mut msg {
        *f = features.iter().map(|s| s.to_string()).collect();
    }
    ws.send(msg).await;
    match ws.next(TIMEOUT).await {
        Next::Msg(msg @ ServerMsg::AuthOk { .. }) => ws.auth_ok = Some(msg),
        other => panic!("expected auth_ok, got {other:?}"),
    }
    ws
}

impl SecureWs {
    pub fn into_socket(self) -> Ws {
        self.ws
    }

    /// The frames that carry `msg`, sealed but not sent (each must be sent, in order, before
    /// anything else is sealed).
    pub fn seal(&mut self, msg: &ClientMsg) -> Vec<Message> {
        self.sealer.seal(&msg.to_json()).unwrap()
    }

    pub async fn send(&mut self, msg: ClientMsg) {
        for frame in self.seal(&msg) {
            self.ws.feed(frame).await.unwrap();
        }
        self.ws.flush().await.unwrap();
    }

    /// Seals and sends `text` as it is (a peer message, say).
    pub async fn send_text(&mut self, text: &str) {
        for frame in self.sealer.seal(text).unwrap() {
            self.ws.feed(frame).await.unwrap();
        }
        self.ws.flush().await.unwrap();
    }

    /// The next whole text the helper sends, opened but not parsed. Panics on a Text frame or
    /// a frame that doesn't open.
    pub async fn next_opened(&mut self, timeout: Duration) -> Opened {
        let deadline = Instant::now() + timeout;
        loop {
            match timeout_at(deadline, self.ws.next()).await {
                Err(_) => return Opened::TimedOut,
                Ok(None | Some(Err(_)) | Some(Ok(Message::Close(_)))) => return Opened::Ended,
                Ok(Some(Ok(Message::Binary(frame)))) => match self.opener.open(&frame) {
                    Ok(Some(text)) => return Opened::Text(text),
                    Ok(None) => {}
                    Err(e) => panic!("a frame from the helper failed to open: {e}"),
                },
                Ok(Some(Ok(Message::Text(text)))) => {
                    panic!("the helper sent a Text frame on a secure connection: {text}")
                }
                Ok(Some(Ok(_))) => {}
            }
        }
    }

    /// Sends `frame` as it is (garbage, a Text frame). Sending may fail once the helper has
    /// closed the connection.
    pub async fn send_raw(&mut self, frame: Message) {
        let _ = self.ws.send(frame).await;
    }

    /// The next server message, opened. Panics on anything a helper must never send on a
    /// secure connection: a Text frame or a frame that doesn't open.
    pub async fn next(&mut self, timeout: Duration) -> Next {
        let deadline = Instant::now() + timeout;
        loop {
            match timeout_at(deadline, self.ws.next()).await {
                Err(_) => return Next::TimedOut,
                Ok(None | Some(Err(_)) | Some(Ok(Message::Close(_)))) => return Next::Ended,
                Ok(Some(Ok(Message::Binary(frame)))) => match self.opener.open(&frame) {
                    Ok(Some(text)) => {
                        let msg = ServerMsg::from_json(&text)
                            .unwrap_or_else(|e| panic!("bad server message {text}: {e}"));
                        return Next::Msg(msg);
                    }
                    Ok(None) => {}
                    Err(e) => panic!("a frame from the helper failed to open: {e}"),
                },
                Ok(Some(Ok(Message::Text(text)))) => {
                    panic!("the helper sent a Text frame on a secure connection: {text}")
                }
                Ok(Some(Ok(_))) => {}
            }
        }
    }

    /// The first message matching `pred`, skipping others; `None` on timeout or end of stream.
    pub async fn recv_until(
        &mut self,
        mut pred: impl FnMut(&ServerMsg) -> bool,
        timeout: Duration,
    ) -> Option<ServerMsg> {
        let deadline = Instant::now() + timeout;
        loop {
            match self
                .next(deadline.saturating_duration_since(Instant::now()))
                .await
            {
                Next::Msg(msg) if pred(&msg) => return Some(msg),
                Next::Msg(_) => {}
                Next::Ended | Next::TimedOut => return None,
            }
        }
    }

    /// True if the stream ends within `timeout`; messages before the end are skipped.
    pub async fn ends_within(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            match self
                .next(deadline.saturating_duration_since(Instant::now()))
                .await
            {
                Next::Msg(_) => {}
                Next::Ended => return true,
                Next::TimedOut => return false,
            }
        }
    }

    /// Spawns `command` at 100x30 and returns the `Spawned` session.
    pub async fn spawn(&mut self, command: &str) -> SessionInfo {
        self.send(ClientMsg::Spawn {
            command: command.into(),
            cwd: None,
            cols: 100,
            rows: 30,
            project: None,
            task: None,
            claude: None,
            without_direnv: false,
            request: None,
        })
        .await;
        let reply = self
            .recv_until(
                |m| matches!(m, ServerMsg::Spawned { .. } | ServerMsg::Error { .. }),
                TIMEOUT,
            )
            .await;
        match reply {
            Some(ServerMsg::Spawned { session, .. }) => session,
            other => panic!("spawn failed: {other:?}"),
        }
    }

    /// Attaches to `id` and waits until a screen row satisfies `pred` (see `attach_until`).
    pub async fn attach_until(&mut self, id: Uuid, mut pred: impl FnMut(&str) -> bool) -> View {
        self.send(ClientMsg::Attach {
            id,
            cols: 100,
            rows: 30,
        })
        .await;
        let mut view = View::default();
        while !view.rows().iter().any(|row| pred(row)) {
            match self.next(TIMEOUT).await {
                Next::Msg(msg) => view.apply(id, &msg),
                other => panic!("screen never matched ({other:?}); rows: {:?}", view.rows()),
            }
        }
        view
    }
}

/// A WebSocket connection that has not authenticated yet.
pub async fn open(addr: SocketAddr) -> Ws {
    connect_async(format!("ws://{addr}/")).await.unwrap().0
}

pub async fn send(ws: &mut Ws, msg: ClientMsg) {
    ws.send(Message::text(msg.to_json())).await.unwrap();
}

pub fn auth(token: &str, protocol: u32) -> ClientMsg {
    ClientMsg::Auth {
        token: token.into(),
        protocol,
        client: "vilicus-tests".into(),
        features: vec![],
    }
}

/// An authenticated connection: sends `Auth` and expects `AuthOk`.
pub async fn connect(addr: SocketAddr, token: &str) -> Ws {
    connect_with_features(addr, token, &[]).await.0
}

/// Like `connect`, announcing `features`; also returns the `features` of the `AuthOk`.
pub async fn connect_with_features(
    addr: SocketAddr,
    token: &str,
    features: &[&str],
) -> (Ws, Vec<String>) {
    let mut ws = open(addr).await;
    let mut msg = auth(token, PROTOCOL_VERSION);
    if let ClientMsg::Auth { features: f, .. } = &mut msg {
        *f = features.iter().map(|s| s.to_string()).collect();
    }
    send(&mut ws, msg).await;
    match next(&mut ws, TIMEOUT).await {
        Next::Msg(ServerMsg::AuthOk { features, .. }) => (ws, features),
        other => panic!("expected auth_ok, got {other:?}"),
    }
}

/// What `SecureWs::next_opened` got.
#[derive(Debug)]
pub enum Opened {
    Text(String),
    /// Close frame, end of stream or a broken connection.
    Ended,
    TimedOut,
}

#[derive(Debug)]
// Tests match messages by value; the size of a test helper doesn't matter.
#[allow(clippy::large_enum_variant)]
pub enum Next {
    Msg(ServerMsg),
    /// Close frame, end of stream or a broken connection.
    Ended,
    TimedOut,
}

/// The next server message.
pub async fn next(ws: &mut Ws, timeout: Duration) -> Next {
    let deadline = Instant::now() + timeout;
    loop {
        match timeout_at(deadline, ws.next()).await {
            Err(_) => return Next::TimedOut,
            Ok(None | Some(Err(_)) | Some(Ok(Message::Close(_)))) => return Next::Ended,
            Ok(Some(Ok(Message::Text(text)))) => {
                let msg = ServerMsg::from_json(text.as_str())
                    .unwrap_or_else(|e| panic!("bad server message {text}: {e}"));
                return Next::Msg(msg);
            }
            Ok(Some(Ok(other))) => {
                assert!(!other.is_binary(), "helper sent a binary frame: {other:?}")
            }
        }
    }
}

/// The first message matching `pred`, skipping others; `None` on timeout or end of stream.
pub async fn recv_until(
    ws: &mut Ws,
    mut pred: impl FnMut(&ServerMsg) -> bool,
    timeout: Duration,
) -> Option<ServerMsg> {
    let deadline = Instant::now() + timeout;
    loop {
        match next(ws, deadline.saturating_duration_since(Instant::now())).await {
            Next::Msg(msg) if pred(&msg) => return Some(msg),
            Next::Msg(_) => {}
            Next::Ended | Next::TimedOut => return None,
        }
    }
}

/// True if the stream ends within `timeout`; messages before the end are skipped.
pub async fn ends_within(ws: &mut Ws, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match next(ws, deadline.saturating_duration_since(Instant::now())).await {
            Next::Msg(_) => {}
            Next::Ended => return true,
            Next::TimedOut => return false,
        }
    }
}

/// Spawns `command` at 100x30 and returns the `Spawned` session.
pub async fn spawn(ws: &mut Ws, command: &str) -> SessionInfo {
    send(
        ws,
        ClientMsg::Spawn {
            command: command.into(),
            cwd: None,
            cols: 100,
            rows: 30,
            project: None,
            task: None,
            claude: None,
            without_direnv: false,
            request: None,
        },
    )
    .await;
    let reply = recv_until(
        ws,
        |m| matches!(m, ServerMsg::Spawned { .. } | ServerMsg::Error { .. }),
        TIMEOUT,
    )
    .await;
    match reply {
        Some(ServerMsg::Spawned { session, .. }) => session,
        other => panic!("spawn failed: {other:?}"),
    }
}

/// The sessions of the next `Sessions` message that satisfies `pred`.
pub async fn sessions_until(
    ws: &mut Ws,
    mut pred: impl FnMut(&[SessionInfo]) -> bool,
    timeout: Duration,
) -> Option<Vec<SessionInfo>> {
    match recv_until(
        ws,
        |m| matches!(m, ServerMsg::Sessions { sessions } if pred(sessions)),
        timeout,
    )
    .await
    {
        Some(ServerMsg::Sessions { sessions }) => Some(sessions),
        _ => None,
    }
}

/// A viewer's copy of one session's screen, built from `Snapshot`, `Output` and `Resized`.
#[derive(Default)]
pub struct View {
    pub screen: Option<Screen>,
}

impl View {
    /// Applies `msg` if it belongs to session `id`.
    pub fn apply(&mut self, id: Uuid, msg: &ServerMsg) {
        match msg {
            ServerMsg::Snapshot {
                id: i,
                cols,
                rows,
                data,
            } if *i == id => {
                self.screen = Some(Screen::from_snapshot(*cols, *rows, HISTORY_LINES, data));
            }
            ServerMsg::Output { id: i, data } if *i == id => {
                let screen = self.screen.as_mut().expect("output before snapshot");
                screen.process(data);
            }
            ServerMsg::Resized { id: i, cols, rows } if *i == id => {
                let screen = self.screen.as_mut().expect("resized before snapshot");
                screen.resize(*cols, *rows);
            }
            _ => {}
        }
    }

    pub fn rows(&self) -> Vec<String> {
        self.screen.as_ref().map_or_else(Vec::new, screen_rows)
    }
}

pub fn screen_rows(screen: &Screen) -> Vec<String> {
    screen
        .vt()
        .contents()
        .lines()
        .map(|row| row.trim().to_owned())
        .collect()
}

/// Every row of `screen`: the scrollback history, oldest first, then the visible screen.
pub fn all_rows(screen: &Screen) -> Vec<String> {
    let mut vt = screen.vt().clone();
    let cols = vt.size().1.get();
    let mut rows = Vec::new();
    for k in (1..=vt.scrollback_len()).rev() {
        vt.set_scrollback(k);
        rows.push(vt.rows(0, cols).next().unwrap_or_default());
    }
    vt.set_scrollback(0);
    rows.extend(vt.rows(0, cols));
    rows
}

/// Whether process `pid` has exited within `timeout` (also when it is gone already).
#[cfg(windows)]
pub fn exits_within(pid: u32, timeout: Duration) -> bool {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, WAIT_OBJECT_0},
        System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    };
    // SAFETY: plain call; a null handle means there is no such process any more.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        return true;
    }
    // SAFETY: a process handle of ours, closed right after.
    unsafe {
        let woke = WaitForSingleObject(handle, timeout.as_millis() as u32);
        CloseHandle(handle);
        woke == WAIT_OBJECT_0
    }
}

/// Reads messages into `view` until a row of session `id`'s screen satisfies `pred`; false
/// on end of stream or when nothing arrives for `timeout` (an idle timeout: a slow machine may
/// take long in total while the output flows).
pub async fn watch_until(
    ws: &mut Ws,
    view: &mut View,
    id: Uuid,
    mut pred: impl FnMut(&str) -> bool,
    timeout: Duration,
) -> bool {
    while !view.rows().iter().any(|row| pred(row)) {
        match next(ws, timeout).await {
            Next::Msg(msg) => view.apply(id, &msg),
            Next::Ended | Next::TimedOut => return false,
        }
    }
    true
}

/// Attaches to `id` and waits until a screen row satisfies `pred`. Whole rows are matched so
/// that the echo of a typed command doesn't count as its output.
pub async fn attach_until(
    ws: &mut Ws,
    id: Uuid,
    cols: u16,
    rows: u16,
    pred: impl FnMut(&str) -> bool,
) -> View {
    send(ws, ClientMsg::Attach { id, cols, rows }).await;
    let mut view = View::default();
    assert!(
        watch_until(ws, &mut view, id, pred, TIMEOUT).await,
        "screen never matched; rows: {:?}",
        view.rows()
    );
    view
}

pub fn is_prompt(row: &str) -> bool {
    row.starts_with("PS ")
}

/// A fake direnv for tests: `fake-direnv.cmd` in `dir` running `body` (a copy of the one in
/// `src/direnv.rs`, which integration tests can't see). ASCII only: cmd echoes in the
/// console's code page, not UTF-8.
pub fn fake_direnv(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
    let path = dir.join("fake-direnv.cmd");
    std::fs::write(&path, format!("@echo off\r\n{body}")).unwrap();
    path
}

/// A `spawn` of a project session at 100x30 (a plain `Write-Output` command).
pub fn spawn_in(project: &str, task: Option<&str>, command: &str, request: u64) -> ClientMsg {
    ClientMsg::Spawn {
        command: command.into(),
        cwd: None,
        cols: 100,
        rows: 30,
        project: Some(project.into()),
        task: task.map(str::to_owned),
        claude: None,
        without_direnv: false,
        request: Some(request),
    }
}

pub fn set_project(name: &str, folder: &str, direnv: bool, request: Option<u64>) -> ClientMsg {
    ClientMsg::SetProject {
        description: None,
        name: name.into(),
        previous_name: None,
        color: "#3366CC".into(),
        folder: folder.into(),
        direnv,
        create_folder: false,
        request,
    }
}

/// An unpackaged shell whose external commands inherit its Windows job. The Store
/// edition of pwsh can launch native commands outside its job.
pub fn windows_powershell() -> String {
    std::path::Path::new(&std::env::var_os("SystemRoot").unwrap())
        .join(r"System32\WindowsPowerShell\v1.0\powershell.exe")
        .to_string_lossy()
        .into_owned()
}
