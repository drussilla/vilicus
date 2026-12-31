//! One machine's connection: connects and authenticates, relays between the helper and the
//! machine's state, and reconnects with backoff when the connection fails.
//!
//! **Without the network key** a connection is today's: a WebSocket to `address`, a Text
//! `auth` with the token, and JSON text messages both ways.
//!
//! **With the key** (a member of this computer's network) it is secure: the member handshake
//! (`vilicus_secure::initiate`) first, then an `auth` without a token, and every message sealed
//! into Binary frames both ways (pings stay plain WebSocket pings). Each attempt tries all the
//! machine's addresses in parallel, `TRY_STAGGER` apart (the one that last worked first), and
//! only a far end that reports the machine's id counts: the same private address can reach
//! another member at another site. When no address has logged in within `RELAY_AFTER` (or all
//! have failed), this computer's own background part is asked to relay a try to the member
//! over its links; the handshake still runs end to end, so the relay sees only sealed frames.
//! The first try that logs in wins and the others are dropped. Nothing about a far end (its
//! id, the address) is recorded before its `auth_ok` was opened and checked.
//!
//! Each attempt reads the machine's config as it is then, so a rename or new addresses apply
//! from the next attempt on.

use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, SocketAddr},
    ops::ControlFlow,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex, TryLockError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use futures_util::{
    FutureExt, Sink, SinkExt, StreamExt, future::BoxFuture, stream::FuturesUnordered,
};
use tokio::{
    net::TcpStream,
    sync::mpsc,
    time::{Instant, sleep, sleep_until, timeout},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{self, Message},
};
use vilicus_protocol::{
    AgentProvider, ClientMsg, DesktopState, FEATURE_CODEX_CONTROLLERS, FEATURE_CODEX_SESSIONS,
    FEATURE_CONTROLLERS, FEATURE_NETWORK, FEATURE_PROJECTS, HISTORY_LINES, JoinProgress,
    PROTOCOL_VERSION, RequestId, ServerMsg, SessionInfo, Uuid, apply_session_changes,
};
use vilicus_secure::{Mode, NetworkKey, Opener, Sealer, SecureError, initiate};
use vilicus_term::Screen;

use crate::{ConnState, HelperBuild, MachineConfig, MachineState, Outcome, RelayVia, Wake, lock};

/// For connecting, the WebSocket handshake and the answer to `auth` together.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// The time between starting the tries of a machine's addresses.
pub const TRY_STAGGER: Duration = Duration::from_millis(250);
/// How long the tries of a member's addresses have before a relayed try joins them.
pub const RELAY_AFTER: Duration = Duration::from_secs(3);
/// The wait before reconnecting; doubles after each failed attempt, up to `MAX_RETRY`.
const FIRST_RETRY: Duration = Duration::from_secs(1);
const MAX_RETRY: Duration = Duration::from_secs(10);
/// Silence from the helper after which the client pings it. Without this, a link that died
/// silently (sleep, a VPN peer gone) would look connected until the user types.
const PING_AFTER: Duration = Duration::from_secs(5);
/// How long after the ping the helper has to send anything before the connection counts as
/// lost.
const PING_TIMEOUT: Duration = Duration::from_secs(10);

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// How long a relayed try has: this computer's background part may have to open a route of
/// two links first (and an older member on the way never answers it).
const RELAY_TIMEOUT: Duration = Duration::from_secs(15);

/// Every machine of the client, for a machine's task to find another's name.
pub(crate) type Machines = Arc<[Arc<Mutex<MachineState>>]>;

/// The machine's task: connects, relays and reconnects until the client is dropped.
pub(crate) async fn run(
    state: Arc<Mutex<MachineState>>,
    machines: Machines,
    wake: Wake,
    commands: mpsc::UnboundedReceiver<Command>,
) {
    let mut link = Link::new(state, wake, commands);
    let mut wait = None;
    loop {
        // A panic in here (a bug, or output the screen model can't take) must not end the task:
        // the machine would look connected for ever.
        let step = AssertUnwindSafe(attempt(&mut link, &machines, wait)).catch_unwind();
        let logged_in = match step.await {
            Ok(ControlFlow::Break(())) => return,
            Ok(ControlFlow::Continue(logged_in)) => logged_in,
            Err(_) => {
                // Waking the UI can be what panics; the state is set by then.
                let _ = catch_unwind(AssertUnwindSafe(|| link.crashed()));
                false
            }
        };
        wait = Some(match wait {
            Some(wait) if !logged_in => (wait * 2).min(MAX_RETRY),
            _ => FIRST_RETRY,
        });
    }
}

/// One attempt to connect, after `wait` (none: the first), and the connection it gives until
/// that ends. Continues with whether it logged in; breaks when the client is gone.
async fn attempt(
    link: &mut Link,
    machines: &Machines,
    wait: Option<Duration>,
) -> ControlFlow<(), bool> {
    if let Some(wait) = wait {
        tokio::select! {
            () = sleep(wait) => {}
            () = link.offline() => return ControlFlow::Break(()),
        }
    }
    // The config as it is now: a rename or new addresses apply from here.
    let (config, last) = {
        let s = lock(&link.state);
        (s.config.clone(), s.last_address.clone())
    };
    // Not under this machine's lock: one lock at a time.
    let via = config
        .relay
        .as_ref()
        .map(|relay| relay_name(machines, &link.state, &relay.address));
    let profile = Profile::Desktop {
        first_attempt: wait.is_none(),
    };
    // The UI's requests are handled meanwhile, so none waits for the connection.
    let result = tokio::select! {
        result = connect(&config, last.as_deref(), via.as_deref(), profile) => result,
        () = link.offline() => return ControlFlow::Break(()),
    };
    match result {
        Ok(Login { conn, about }) => {
            link.connected(about);
            match link.online(conn).await {
                Some(reason) => link.disconnected(reason),
                None => return ControlFlow::Break(()),
            }
            ControlFlow::Continue(true)
        }
        Err(reason) => {
            link.disconnected(reason);
            ControlFlow::Continue(false)
        }
    }
}

/// The name of the background part at `address` that relays for machine `me`: the machine of
/// this client with that address (this computer's own, as the list names it), else the address.
fn relay_name(
    machines: &[Arc<Mutex<MachineState>>],
    me: &Arc<Mutex<MachineState>>,
    address: &str,
) -> String {
    machines
        .iter()
        .filter(|m| !Arc::ptr_eq(m, me))
        .find_map(|m| {
            let s = lock(m);
            (s.config.address == address).then(|| s.config.name.clone())
        })
        .unwrap_or_else(|| address.to_owned())
}

/// What a successful login gives: the connection, and what the helper said about itself.
struct Login {
    conn: Conn,
    about: About,
}

/// A logged-in connection: the WebSocket, and for a secure one its sending and receiving
/// halves.
pub(crate) struct Conn<T = MaybeTlsStream<TcpStream>> {
    ws: WebSocketStream<T>,
    secure: Option<(Sealer, Opener)>,
}

/// What the helper said about itself at a login, and how it was reached.
pub(crate) struct About {
    pub hostname: String,
    pub desktop: DesktopState,
    pub features: Vec<String>,
    pub helper: HelperBuild,
    /// Its id in the machine network (`auth_ok.machine_id`).
    pub machine_id: Option<Uuid>,
    /// The name of the background part that relays the connection; `None` when direct.
    pub via: Option<String>,
    /// The address that worked, for a direct connection.
    pub address: Option<String>,
}

/// The addresses to try, in order: `last` (the one that last worked) first while it is still
/// one of the machine's, then `address` and `addresses`; each once, none empty.
fn order<'a>(config: &'a MachineConfig, last: Option<&str>) -> Vec<&'a str> {
    let mut order: Vec<&str> = Vec::new();
    for address in std::iter::once(&config.address).chain(&config.addresses) {
        if !address.is_empty() && !order.contains(&address.as_str()) {
            order.push(address);
        }
    }
    if let Some(i) = last.and_then(|last| order.iter().position(|a| *a == last)) {
        let first = order.remove(i);
        order.insert(0, first);
    }
    order
}

/// Why an attempt failed, from why each try did (`(i, why)`: try `i` is `order[i]`, and the
/// relayed try comes after them, its reason saying so): one try's reason as it is, several in
/// the order tried, each after its address.
fn failure(mut failures: Vec<(usize, String)>, order: &[&str]) -> String {
    failures.sort_by_key(|(i, _)| *i);
    if let [(_, why)] = failures.as_slice() {
        return why.clone();
    }
    failures
        .into_iter()
        .map(|(i, why)| match order.get(i) {
            Some(address) => format!("{address}: {why}"),
            None => why,
        })
        .collect::<Vec<_>>()
        .join("; ")
}

#[derive(Clone, Copy)]
enum Profile {
    Desktop {
        first_attempt: bool,
    },
    /// One transfer or lookup of files (`file_connection`).
    Files {
        was_relayed: bool,
    },
}

impl Profile {
    fn features(self) -> Vec<String> {
        if matches!(self, Self::Files { .. }) {
            return vec![
                vilicus_protocol::FEATURE_FILE_DOWNLOADS.into(),
                vilicus_protocol::FEATURE_FILE_UPLOADS.into(),
            ];
        }
        announced_features()
    }
}

/// One attempt to reach the machine `config` describes: its addresses in parallel, each try
/// started `TRY_STAGGER` after the one before (or at once when every try so far has failed),
/// `last` first (see `order`). A member's relay (`config.relay`, through the background part
/// named `via`) joins after `RELAY_AFTER` without a login, or at once when every address has
/// failed. The first try that logs in to the right machine wins; dropping the others closes
/// them. If none does, why.
async fn connect(
    config: &MachineConfig,
    last: Option<&str>,
    via: Option<&str>,
    profile: Profile,
) -> Result<Login, String> {
    let order = order(config, last);
    let relay = match (&config.relay, &config.key, config.id, via) {
        (Some(relay), Some(key), Some(to), Some(via)) => Some((relay, key, to, via)),
        _ => None,
    };
    if order.is_empty() && relay.is_none() {
        return Err("no address to connect to".to_owned());
    }
    let start = Instant::now();
    let mut relay_at = relay.map(|_| {
        if order.is_empty() || matches!(profile, Profile::Files { was_relayed: true }) {
            start
        } else {
            start + RELAY_AFTER
        }
    });
    let mut waiting = order.iter().enumerate();
    let mut next = start;
    let mut tries: FuturesUnordered<BoxFuture<'_, (usize, Result<Login, String>)>> =
        FuturesUnordered::new();
    let mut failures = Vec::new();
    loop {
        let more = waiting.len() > 0;
        if !more && tries.is_empty() && relay_at.is_none() {
            return Err(failure(failures, &order));
        }
        tokio::select! {
            () = sleep_until(next), if more => {
                let (i, address) = waiting.next().expect("an address to try");
                tries.push(async move { (i, direct(address, config, profile).await) }.boxed());
                next = Instant::now() + TRY_STAGGER;
            }
            () = sleep_until(relay_at.unwrap_or(start)), if relay_at.is_some() => {
                relay_at = None;
                if let Some((relay, key, to, via)) = relay {
                    let i = order.len();
                    tries.push(async move { (i, relayed(relay, key, to, via, profile).await) }.boxed());
                }
            }
            Some((i, result)) = tries.next(), if !tries.is_empty() => {
                match result {
                    Ok(login) => return Ok(login),
                    Err(why) => failures.push((i, why)),
                }
                if tries.is_empty() {
                    // Nothing left to wait for: the next way goes at once.
                    next = Instant::now();
                    if !more {
                        relay_at = relay_at.map(|_| next);
                    }
                }
            }
        }
    }
}

/// A separate authenticated channel keeps disk and network backpressure off the terminal.
/// `feature`: what the helper must offer on it.
pub(crate) async fn file_connection(
    config: &MachineConfig,
    last: Option<&str>,
    was_relayed: bool,
    feature: &str,
) -> Result<Conn, String> {
    let via = config.relay.as_ref().map(|r| r.address.as_str());
    let login = connect(config, last, via, Profile::Files { was_relayed }).await?;
    if !login.about.features.iter().any(|f| f == feature) {
        return Err(
            "File transfers require an updated helper and a local or encrypted member connection"
                .into(),
        );
    }
    Ok(login.conn)
}

impl Conn {
    pub(crate) async fn file_request(
        &mut self,
        transfer: Uuid,
        action: vilicus_protocol::FileRequest,
    ) -> Result<vilicus_protocol::FileReply, String> {
        timeout(Duration::from_secs(30), async {
            let msg = text(&ClientMsg::TerminalFile { transfer, action });
            feed(&mut self.ws, self.secure.as_mut().map(|s| &mut s.0), msg).await?;
            self.ws.flush().await.map_err(failed)?;
            while let Some(frame) = self.ws.next().await {
                let payload = match (frame.map_err(failed)?, &mut self.secure) {
                    (Message::Text(s), None) => s.to_string(),
                    (Message::Binary(frame), Some((_, opener))) => {
                        match opener.open(&frame).map_err(|e| e.to_string())? {
                            Some(s) => s,
                            None => continue,
                        }
                    }
                    (Message::Close(_), _) => break,
                    (Message::Ping(_), _) => {
                        self.ws.flush().await.map_err(failed)?;
                        continue;
                    }
                    (Message::Pong(_), _) => continue,
                    _ => return Err("Unexpected file transfer frame".into()),
                };
                match ServerMsg::from_json(&payload).map_err(|e| e.to_string())? {
                    ServerMsg::TerminalFile {
                        transfer: id,
                        reply,
                    } if id == transfer => return Ok(reply),
                    ServerMsg::TerminalFile { .. } => return Err("Unexpected transfer ID".into()),
                    ServerMsg::Error { message, .. } => return Err(message),
                    _ => {} // Session list and other normal connection announcements.
                }
            }
            Err("File transfer connection closed".into())
        })
        .await
        .map_err(|_| "File transfer timed out".to_string())?
    }
}

/// A window and its local helper often start together. Don't wait for the OS's
/// TCP retransmission timer (or the reconnect backoff) if we beat the listener.
/// Only retry the TCP connect, never the WebSocket handshake or authentication.
async fn local_stream(address: SocketAddr) -> std::io::Result<TcpStream> {
    const STEP: Duration = Duration::from_millis(100);
    for _ in 0..10 {
        let next = Instant::now() + STEP;
        match tokio::time::timeout_at(next, TcpStream::connect(address)).await {
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                sleep_until(next).await
            }
            Ok(result) => return result,
            Err(_) => {}
        }
    }
    // Fall back to the normal connection timeout and error handling.
    TcpStream::connect(address).await
}

/// Whether the far end `peer` of a connection from `local` is this computer: a loopback
/// address, or the very address the connection comes from (the helper's own rule).
fn is_this_computer(peer: IpAddr, local: IpAddr) -> bool {
    let peer = peer.to_canonical();
    peer.is_loopback() || peer == local.to_canonical()
}

/// Opens the WebSocket to this computer's background part over `stream`, connected to
/// `address`. When `is_here` says its far end is another computer, nothing is sent.
async fn open_here(
    stream: TcpStream,
    address: &str,
    is_here: fn(IpAddr, IpAddr) -> bool,
) -> Result<Ws, String> {
    let (peer, local) = (stream.peer_addr(), stream.local_addr());
    let (peer, local) = (
        peer.map_err(|e| failed(e.into()))?,
        local.map_err(|e| failed(e.into()))?,
    );
    if !is_here(peer.ip(), local.ip()) {
        return Err(format!(
            "can't connect: {address} is not this computer now (is its VPN connected?), so \
             nothing was sent"
        ));
    }
    // Typed keys go out one by one; Nagle's algorithm would hold them back.
    stream.set_nodelay(true).map_err(|e| failed(e.into()))?;
    let (ws, _) =
        tokio_tungstenite::client_async(format!("ws://{address}/"), MaybeTlsStream::Plain(stream))
            .await
            .map_err(failed)?;
    Ok(ws)
}

/// Opens the WebSocket to `address`; with `this_computer`, only when that is this computer.
/// `starting_local`: its background part may be starting right now (see `local_stream`).
async fn open(address: &str, this_computer: bool, starting_local: bool) -> Result<Ws, String> {
    if this_computer {
        let loopback = address.parse::<SocketAddr>().ok();
        let stream = match loopback.filter(|a| a.ip().is_loopback()) {
            Some(addr) if starting_local => local_stream(addr).await,
            _ => TcpStream::connect(address).await,
        };
        let stream = stream.map_err(|e| failed(e.into()))?;
        return open_here(stream, address, is_this_computer).await;
    }
    // Typed keys go out one by one; Nagle's algorithm would hold them back.
    let (ws, _) = connect_async_with_config(format!("ws://{address}/"), None, true)
        .await
        .map_err(failed)?;
    Ok(ws)
}

fn failed(e: tungstenite::Error) -> String {
    format!("can't connect: {}", describe(&e))
}

/// A try at `address`: opens the WebSocket and logs in (see `login`), within
/// `CONNECT_TIMEOUT`.
async fn direct(address: &str, config: &MachineConfig, profile: Profile) -> Result<Login, String> {
    let attempt = async {
        let ws = open(
            address,
            config.this_computer,
            matches!(
                profile,
                Profile::Desktop {
                    first_attempt: true
                }
            ),
        )
        .await?;
        let (conn, mut about) =
            login(ws, config.key.as_ref(), &config.token, config.id, profile).await?;
        about.address = Some(address.to_owned());
        Ok(Login { conn, about })
    };
    timeout(CONNECT_TIMEOUT, attempt).await.unwrap_or_else(|_| {
        Err(format!(
            "can't connect: no answer within {} s",
            CONNECT_TIMEOUT.as_secs()
        ))
    })
}

/// A try through this computer's background part at `relay.address` (named `via`): asks it to
/// relay to member `to`, then logs in to the member through it with `key`, end to end
/// (see `login`), within `RELAY_TIMEOUT`.
async fn relayed(
    relay: &RelayVia,
    key: &NetworkKey,
    to: Uuid,
    via: &str,
    profile: Profile,
) -> Result<Login, String> {
    let attempt = async {
        let mut ws = open(&relay.address, true, false).await?;
        let ask = ClientMsg::Relay {
            to,
            token: relay.token.clone(),
        };
        ws.send(text(&ask)).await.map_err(failed)?;
        let answer = loop {
            match ws.next().await {
                Some(Ok(Message::Text(answer))) => break answer,
                Some(Ok(Message::Close(_))) | None => {
                    return Err("the helper closed the connection".to_owned());
                }
                Some(Err(e)) => return Err(failed(e)),
                Some(Ok(_)) => {}
            }
        };
        match ServerMsg::from_json(answer.as_str()) {
            Ok(ServerMsg::RelayOk) => {}
            // An older background part takes `relay` for a login without `auth`.
            Ok(ServerMsg::RelayFailed { reason } | ServerMsg::AuthFailed { reason }) => {
                return Err(reason);
            }
            Ok(_) => return Err("the helper didn't answer the relay".to_owned()),
            Err(e) => return Err(format!("unexpected answer from the helper: {e}")),
        }
        let (conn, mut about) = login(ws, Some(key), "", Some(to), profile).await?;
        about.via = Some(via.to_owned());
        Ok(Login { conn, about })
    };
    let result = timeout(RELAY_TIMEOUT, attempt)
        .await
        .unwrap_or_else(|_| Err(format!("no answer within {} s", RELAY_TIMEOUT.as_secs())));
    result.map_err(|why| format!("through {via}: {why}"))
}

/// Logs in on `ws`: with `key`, the member handshake and then an `auth` sealed and without the
/// token; without, a plain `auth` with `token`. With `id`, a helper that reports another machine
/// id fails the login (the address reaches another machine). Returns the connection and what
/// the helper said, or why it failed.
async fn login(
    mut ws: Ws,
    key: Option<&NetworkKey>,
    token: &str,
    id: Option<Uuid>,
    profile: Profile,
) -> Result<(Conn, About), String> {
    let mut secure = match key {
        Some(key) => {
            let session = initiate(&mut ws, Mode::Member(key))
                .await
                .map_err(handshake_failed)?;
            Some(session.into_halves())
        }
        None => None,
    };
    let auth = ClientMsg::Auth {
        // With the key, the key is the credential.
        token: if secure.is_some() {
            String::new()
        } else {
            token.to_owned()
        },
        protocol: PROTOCOL_VERSION,
        client: format!("vilicus/{}", env!("CARGO_PKG_VERSION")),
        features: profile.features(),
    };
    match &mut secure {
        Some((sealer, _)) => {
            let frames = sealer
                .seal(&auth.to_json())
                .map_err(|e| format!("can't connect securely: {e}"))?;
            for frame in frames {
                ws.feed(frame).await.map_err(failed)?;
            }
            ws.flush().await.map_err(failed)?;
        }
        None => ws.send(text(&auth)).await.map_err(failed)?,
    }
    let answer = loop {
        match (ws.next().await, &mut secure) {
            (Some(Ok(Message::Text(answer))), None) => break answer.as_str().to_owned(),
            (Some(Ok(Message::Text(_))), Some(_)) => return Err(UNSEALED.to_owned()),
            (Some(Ok(Message::Binary(frame))), Some((_, opener))) => match opener.open(&frame) {
                Ok(Some(answer)) => break answer,
                Ok(None) => {}
                Err(e) => return Err(format!("can't connect securely: {e}")),
            },
            (Some(Ok(Message::Close(_))) | None, _) => {
                return Err("the helper closed the connection".to_owned());
            }
            (Some(Err(e)), _) => return Err(failed(e)),
            // Ping, pong; a helper sends no binary messages on a plain connection.
            (Some(Ok(_)), _) => {}
        }
    };
    match ServerMsg::from_json(&answer) {
        Ok(ServerMsg::AuthOk {
            hostname,
            desktop,
            features,
            build,
            published,
            arch,
            exe,
            failed_update,
            machine_id,
            ..
        }) => {
            if id.is_some() && machine_id != id {
                // Not recorded anywhere: this address isn't the machine's.
                return Err(format!("another machine answered ({hostname})"));
            }
            let about = About {
                hostname,
                desktop,
                features,
                helper: HelperBuild {
                    build,
                    published,
                    arch,
                    exe,
                    failed: failed_update,
                },
                machine_id,
                via: None,
                address: None,
            };
            Ok((Conn { ws, secure }, about))
        }
        Ok(ServerMsg::AuthFailed { reason }) => Err(format!("rejected by the helper: {reason}")),
        Ok(_) => Err("the helper didn't answer the login".to_owned()),
        Err(e) => Err(format!("unexpected answer from the helper: {e}")),
    }
}

/// Why a secure connection is ended: the helper sent a message without sealing it.
const UNSEALED: &str = "the helper sent an unsealed message on a secure connection";

/// Why the member handshake failed, for the user. `SecureError` never carries key material.
fn handshake_failed(e: SecureError) -> String {
    match e {
        // A member closes a connection whose handshake fails: another network's key, mostly.
        SecureError::Closed => {
            "the secure handshake failed: the helper closed the connection (is it in this \
             network?)"
                .to_owned()
        }
        SecureError::Handshake(why) => format!("the secure handshake failed: {why}"),
        e => format!("the secure handshake failed: {e}"),
    }
}

/// Writes queued frames to the helper; whatever is already waiting goes out in one flush. On a
/// secure connection (`sealer`) text messages go out sealed, every frame of one before the
/// next is sealed; pings stay plain. Returns why writing failed.
async fn write<S>(
    mut sink: S,
    mut queue: mpsc::UnboundedReceiver<Message>,
    mut sealer: Option<Sealer>,
) -> String
where
    S: Sink<Message, Error = tungstenite::Error> + Unpin,
{
    let lost = |e: tungstenite::Error| format!("connection lost: {}", describe(&e));
    let written: Result<(), String> = async {
        while let Some(msg) = queue.recv().await {
            feed(&mut sink, sealer.as_mut(), msg).await?;
            while let Ok(msg) = queue.try_recv() {
                feed(&mut sink, sealer.as_mut(), msg).await?;
            }
            sink.flush().await.map_err(lost)?;
        }
        Ok(())
    }
    .await;
    match written {
        Err(reason) => reason,
        // The relay, which holds the queue's sender, ends first.
        Ok(()) => "connection closed".to_owned(),
    }
}

/// Feeds `msg` to `sink`, sealed if there is a `sealer` and it is a text message.
async fn feed<S>(sink: &mut S, sealer: Option<&mut Sealer>, msg: Message) -> Result<(), String>
where
    S: Sink<Message, Error = tungstenite::Error> + Unpin,
{
    let lost = |e: tungstenite::Error| format!("connection lost: {}", describe(&e));
    match (sealer, msg) {
        (Some(sealer), Message::Text(text)) => {
            // A frame sealed but not sent would leave a gap the helper can't open past.
            let frames = sealer
                .seal(text.as_str())
                .map_err(|e| format!("can't send: {e}"))?;
            for frame in frames {
                sink.feed(frame).await.map_err(lost)?;
            }
        }
        (_, msg) => sink.feed(msg).await.map_err(lost)?,
    }
    Ok(())
}

fn describe(e: &tungstenite::Error) -> String {
    match e {
        // Without tungstenite's "IO error: " in front.
        tungstenite::Error::Io(e) => e.to_string(),
        e => e.to_string(),
    }
}

fn text(msg: &ClientMsg) -> Message {
    Message::text(msg.to_json())
}

/// Whether `msg` asks a helper to store a cron expression.
fn sets_cron(msg: &ClientMsg) -> bool {
    use vilicus_protocol::ScheduleAction;
    match msg {
        ClientMsg::SetController { settings, .. } => {
            (settings.schedules.iter().flatten()).any(|s| s.cron.is_some())
        }
        ClientMsg::ScheduleAction { action, .. } => match action {
            ScheduleAction::Create { schedule } => schedule.cron.is_some(),
            ScheduleAction::Update { patch, .. } => patch.sets_cron(),
            ScheduleAction::Remove { .. } | ScheduleAction::Run { .. } => false,
        },
        _ => false,
    }
}

/// The features this client announces in `auth`.
fn announced_features() -> Vec<String> {
    [
        vilicus_protocol::FEATURE_FILE_DOWNLOADS,
        vilicus_protocol::FEATURE_FILE_UPLOADS,
        vilicus_protocol::FEATURE_WORKSPACE_RESTORE,
        FEATURE_PROJECTS,
        vilicus_protocol::FEATURE_FOLDER_BROWSER,
        vilicus_protocol::FEATURE_PROJECT_FOLDERS,
        FEATURE_NETWORK,
        FEATURE_CONTROLLERS,
        FEATURE_CODEX_SESSIONS,
        FEATURE_CODEX_CONTROLLERS,
        vilicus_protocol::FEATURE_CONTROLLER_SCHEDULER,
        vilicus_protocol::FEATURE_SCHEDULE_ACTIONS,
        vilicus_protocol::FEATURE_CRON_SCHEDULES,
        vilicus_protocol::factory::FEATURE,
        vilicus_protocol::FEATURE_AUTOMATION_ADVICE,
        vilicus_protocol::FEATURE_SESSION_DIAGNOSTICS,
        vilicus_protocol::FEATURE_ACTION_LOG,
        vilicus_protocol::FEATURE_PERFORMANCE_REPORT,
        vilicus_protocol::FEATURE_WEB_UI_STATUS,
        vilicus_protocol::FEATURE_SESSION_UPDATES,
    ]
    .map(str::to_owned)
    .to_vec()
}

fn send(out: &Out, msg: ClientMsg) {
    // Fails only when the writer has stopped, i.e. the connection is ending.
    let _ = out.send(text(&msg));
}

/// Whether only a helper with the `projects` feature can carry out `msg` as meant.
fn needs_projects(msg: &ClientMsg) -> bool {
    match msg {
        ClientMsg::Spawn { project, task, .. } => project.is_some() || task.is_some(),
        ClientMsg::SetProject { .. }
        | ClientMsg::RemoveProject { .. }
        | ClientMsg::SetTask { .. } => true,
        _ => false,
    }
}

/// Whether only a helper with the `network` feature knows `msg`.
fn needs_network(msg: &ClientMsg) -> bool {
    matches!(
        msg,
        ClientMsg::Discover { .. }
            | ClientMsg::AskToJoin { .. }
            | ClientMsg::ConfirmJoin
            | ClientMsg::CancelJoin
            | ClientMsg::ApproveJoin { .. }
            | ClientMsg::DenyJoin { .. }
            | ClientMsg::RenameMachine { .. }
            | ClientMsg::ResetNetwork { .. }
    )
}

/// Whether only a helper with the `controllers` feature can carry out `msg` as meant (it would
/// start a plain shell for a Claude spawn, and refuses the rest).
fn needs_controllers(msg: &ClientMsg) -> bool {
    match msg {
        ClientMsg::Spawn { claude, .. } => claude.is_some(),
        ClientMsg::ReadTurns { .. }
        | ClientMsg::ProjectAutomation { .. }
        | ClientMsg::QueueMessage { .. }
        | ClientMsg::SetTaskRepeat { .. }
        | ClientMsg::DropMessage { .. }
        | ClientMsg::ResetCarryOn { .. }
        | ClientMsg::Post { .. }
        | ClientMsg::ReplyFeed { .. }
        | ClientMsg::DismissFeed { .. }
        | ClientMsg::ScheduleAction { .. }
        | ClientMsg::SetController { .. }
        | ClientMsg::TurnOffController { .. }
        | ClientMsg::SetPaused { .. }
        | ClientMsg::SummaryNow { .. }
        | ClientMsg::Allow { .. } => true,
        _ => false,
    }
}

/// What a request a helper is too old for fails with: `what` is "projects", "the network" or
/// "Claude sessions".
fn too_old(name: &str, what: &str) -> String {
    format!("The helper on {name} is too old for {what}; update it")
}

/// Whether the helper of the state's latest login lists `feature`.
fn has(s: &MachineState, feature: &str) -> bool {
    s.features.iter().any(|f| f == feature)
}

/// Whether an ask to join is still going on (not joined or ended).
fn running(progress: &JoinProgress) -> bool {
    matches!(
        progress,
        JoinProgress::Connecting { .. }
            | JoinProgress::Code { .. }
            | JoinProgress::Confirmed { .. }
    )
}

/// A request from the UI.
pub(crate) enum Command {
    Spawn {
        command: String,
        cwd: Option<String>,
        cols: u16,
        rows: u16,
    },
    Attach {
        id: Uuid,
        cols: u16,
        rows: u16,
    },
    Detach {
        id: Uuid,
    },
    Input {
        id: Uuid,
        data: Vec<u8>,
        pane: Option<(u16, u16)>,
    },
    Fit {
        id: Uuid,
        cols: u16,
        rows: u16,
    },
    Close {
        id: Uuid,
    },
    CloseIfListed {
        id: Uuid,
        connection: Uuid,
    },
    /// A message only a helper with `controllers` takes and that has no answer (`reset_carry_on`):
    /// dropped otherwise.
    Controllers(ClientMsg),
    /// A message that carries a request id (`request` is that id), answered by an outcome.
    Request {
        request: RequestId,
        msg: ClientMsg,
    },
    /// A network message without a request id (`confirm_join`, `cancel_join`): a failure the
    /// client sees (offline, a helper too old) goes to `last_error`, and so does the helper's.
    Network(ClientMsg),
}

/// Frames on their way to the helper: requests, pings that check it still answers, and the
/// pieces of a build being sent.
pub(crate) type Out = mpsc::UnboundedSender<Message>;

/// The machine's side of the connection, across reconnects. Changes the shared state only
/// under brief locks, never across an `.await`, and wakes the UI after each change.
struct Link {
    receiver_waiting: Arc<AtomicBool>,
    state: Arc<Mutex<MachineState>>,
    wake: Wake,
    commands: mpsc::UnboundedReceiver<Command>,
    /// Sessions this client views; attached again after a reconnect.
    attached: HashSet<Uuid>,
    /// Sessions this client spawned on a legacy helper that no list has shown yet.
    unlisted: HashMap<Uuid, SessionInfo>,
    /// The helper's own list on this connection: the last `sessions`, patched by each
    /// `session_updates`. Unlike the UI's list, it has no `unlisted` sessions.
    listed: Vec<SessionInfo>,
    /// From auth until the connection's first session list.
    reattach: bool,
    /// Requests sent on this connection that the helper hasn't answered.
    pending: HashSet<RequestId>,
}

impl Link {
    fn new(
        state: Arc<Mutex<MachineState>>,
        wake: Wake,
        commands: mpsc::UnboundedReceiver<Command>,
    ) -> Link {
        let receiver_waiting = lock(&state).receiver_waiting.clone();
        Link {
            receiver_waiting,
            state,
            wake,
            commands,
            attached: HashSet::new(),
            unlisted: HashMap::new(),
            listed: Vec::new(),
            reattach: false,
            pending: HashSet::new(),
        }
    }

    /// Changes the state under its lock, then wakes the UI if `f` says something changed.
    fn change(&self, f: impl FnOnce(&mut MachineState) -> bool) {
        // Unlocked before waking: the UI may be waiting for the lock.
        let changed = f(&mut lock(&self.state));
        if changed {
            (self.wake)();
        }
    }

    fn terminal_change(&self, f: impl FnOnce(&mut MachineState) -> bool) {
        let mut state = match self.state.try_lock() {
            Ok(state) => state,
            Err(TryLockError::Poisoned(err)) => err.into_inner(),
            Err(TryLockError::WouldBlock) => {
                self.receiver_waiting.store(true, Ordering::Relaxed);
                let state = lock(&self.state);
                self.receiver_waiting.store(false, Ordering::Relaxed);
                state
            }
        };
        let changed = f(&mut state);
        drop(state);
        if changed {
            (self.wake)();
        }
    }

    /// After a login that passed every check: records who answered and how.
    fn connected(&mut self, about: About) {
        let About {
            hostname,
            desktop,
            features,
            helper,
            machine_id,
            via,
            address,
        } = about;
        // The first list after auth tells which sessions to attach again.
        self.reattach = true;
        // The connection starts with a full list.
        self.listed.clear();
        self.change(|s| {
            s.features = features;
            s.session_list_connection = None;
            s.helper = helper;
            s.machine_id = machine_id;
            s.restore_offer = None;
            s.web_gateway = None;
            s.web_ui_status = None;
            s.via = via;
            if address.is_some() {
                s.last_address = address;
            }
            if !has(s, FEATURE_NETWORK) {
                s.network = None;
            }
            // The helper sends them again after `auth_ok` if they still are; an ask that is
            // over stays, for the UI to show how it ended.
            if s.join.as_ref().is_some_and(running) {
                s.join = None;
            }
            s.join_requests.clear();
            // Until this helper says them (its greeting ends with them).
            s.controllers_known = false;
            s.conn = ConnState::Connected { hostname, desktop };
            // E.g. "<name> is offline" from a request made meanwhile.
            s.last_error = None;
            true
        });
    }

    fn disconnected(&mut self, reason: String) {
        let conn = ConnState::Offline { reason };
        let pending = std::mem::take(&mut self.pending);
        self.change(|s| {
            // Nobody will answer these any more.
            let message = format!("{} went offline before answering", s.config.name);
            let dropped = !pending.is_empty();
            for request in pending {
                s.outcomes.insert(request, Outcome::Failed(message.clone()));
            }
            // Retries that fail the same way change nothing else.
            if s.conn == conn {
                return dropped;
            }
            s.conn = conn;
            s.session_list_connection = None;
            s.via = None;
            true
        });
    }

    /// After a panic in the machine's task: the screens may be half updated, so they go (the
    /// next connection attaches again and gets fresh ones).
    fn crashed(&mut self) {
        lock(&self.state).screens.clear();
        self.disconnected("internal error; reconnecting".to_owned());
    }

    /// Handles the UI's requests while there is no connection; returns when the client is
    /// gone.
    async fn offline(&mut self) {
        while let Some(cmd) = self.commands.recv().await {
            self.on_command(cmd, None);
        }
    }

    /// Relays between the helper and the state until the connection ends. Returns why it
    /// ended, or `None` when the client is gone.
    async fn online(
        &mut self,
        conn: Conn<impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>,
    ) -> Option<String> {
        let Conn { ws, secure } = conn;
        let (sealer, mut opener) = secure.unzip();
        let (sink, mut stream) = ws.split();
        // Writing on its own, so a helper that is slow to read never holds up its output.
        let (out, queue) = mpsc::unbounded_channel();
        let relay = async {
            // Any frame shows the helper is still there. After `PING_AFTER` of silence it
            // gets a ping, which tungstenite answers as long as the helper reads.
            let mut heard = Instant::now();
            let mut pinged = false;
            loop {
                let deadline = if pinged {
                    heard + PING_AFTER + PING_TIMEOUT
                } else {
                    heard + PING_AFTER
                };
                tokio::select! {
                    frame = stream.next() => {
                        (heard, pinged) = (Instant::now(), false);
                        let flow = self.on_frame(frame, opener.as_mut(), &out);
                        if let ControlFlow::Break(reason) = flow {
                            return Some(reason);
                        }
                    }
                    cmd = self.commands.recv() => match cmd {
                        Some(cmd) => self.on_command(cmd, Some(&out)),
                        None => return None,
                    },
                    () = sleep_until(deadline) => {
                        if pinged {
                            return Some("no answer from the helper".to_owned());
                        }
                        // Fails only when the writer has stopped, which ends the connection.
                        let _ = out.send(Message::Ping(Default::default()));
                        pinged = true;
                    }
                }
            }
        };
        tokio::select! {
            reason = relay => reason,
            reason = write(sink, queue, sealer) => Some(reason),
        }
    }

    /// Handles what came from the helper (through `opener` on a secure connection); breaks
    /// with the reason when the connection ended. On a secure connection anything but a sealed
    /// frame that opens ends it.
    fn on_frame(
        &mut self,
        frame: Option<Result<Message, tungstenite::Error>>,
        opener: Option<&mut Opener>,
        out: &Out,
    ) -> ControlFlow<String> {
        match (frame, opener) {
            (Some(Ok(Message::Text(text))), None) => self.on_text(text.as_str(), out),
            (Some(Ok(Message::Text(_))), Some(_)) => {
                return ControlFlow::Break(UNSEALED.to_owned());
            }
            (Some(Ok(Message::Binary(frame))), Some(opener)) => match opener.open(&frame) {
                Ok(Some(text)) => self.on_text(&text, out),
                // More of a long message is to come.
                Ok(None) => {}
                Err(e) => return ControlFlow::Break(format!("connection lost: {e}")),
            },
            (Some(Ok(Message::Close(_))) | None, _) => {
                return ControlFlow::Break("the helper closed the connection".to_owned());
            }
            (Some(Err(e)), _) => {
                return ControlFlow::Break(format!("connection lost: {}", describe(&e)));
            }
            // Ping, pong; a helper sends no binary messages on a plain connection.
            (Some(Ok(_)), _) => {}
        }
        ControlFlow::Continue(())
    }

    /// Handles one whole message from the helper.
    fn on_text(&mut self, text: &str, out: &Out) {
        match ServerMsg::from_json(text) {
            Ok(msg) => self.on_message(msg, out),
            Err(e) => self.change(|s| {
                s.last_error = Some(format!("unexpected message from the helper: {e}"));
                true
            }),
        }
    }

    fn on_message(&mut self, msg: ServerMsg, out: &Out) {
        match msg {
            ServerMsg::Sessions { sessions } => {
                self.listed = sessions;
                self.on_sessions(self.listed.clone(), out);
            }
            ServerMsg::SessionUpdates { changed, gone } => {
                apply_session_changes(&mut self.listed, changed, &gone);
                self.on_sessions(self.listed.clone(), out);
            }
            ServerMsg::Spawned { session, request } => {
                let id = session.id;
                let mut s = lock(&self.state);
                if let Some(request) = request {
                    self.pending.remove(&request);
                    s.outcomes.insert(request, Outcome::Spawned(id));
                }
                let listed = s.sessions.iter().any(|i| i.id == id);
                // Helpers with session_updates bring the list up to date before the reply.
                // Legacy helpers can still send a list from before the spawn after this reply.
                if listed {
                    s.spawned = Some(id);
                } else if !s.supports(vilicus_protocol::FEATURE_SESSION_UPDATES) {
                    self.unlisted.insert(id, session.clone());
                    s.sessions.push(session);
                    s.spawned = Some(id);
                }
                drop(s);
                (self.wake)();
            }
            ServerMsg::Snapshot {
                id,
                cols,
                rows,
                data,
            } => {
                // Possibly still in flight after a detach.
                if self.attached.contains(&id) {
                    // Replaying a long history takes a while: not under the lock.
                    let start = std::time::Instant::now();
                    let screen = Screen::from_snapshot(cols, rows, HISTORY_LINES, &data);
                    let replay_us = start.elapsed().as_micros() as u64;
                    self.terminal_change(|s| {
                        s.terminal_activity.snapshots += 1;
                        s.terminal_activity.max_replay_us =
                            s.terminal_activity.max_replay_us.max(replay_us);
                        s.screens.insert(id, screen);
                        s.publish_terminal(
                            id,
                            ServerMsg::Snapshot {
                                id,
                                cols,
                                rows,
                                data,
                            },
                        );
                        true
                    });
                }
            }
            ServerMsg::Output { id, data } => {
                self.terminal_change(|s| match s.screens.get_mut(&id) {
                    Some(screen) => {
                        // Only the helper answers the program's queries; the replies are dropped.
                        let start = std::time::Instant::now();
                        screen.process(&data);
                        let activity = &mut s.terminal_activity;
                        activity.max_parse_us = activity
                            .max_parse_us
                            .max(start.elapsed().as_micros() as u64);
                        activity.bytes += data.len() as u64;
                        activity.chunks += 1;
                        s.publish_terminal(id, ServerMsg::Output { id, data });
                        true
                    }
                    None => false,
                })
            }
            ServerMsg::Resized { id, cols, rows } => {
                self.change(|s| match s.screens.get_mut(&id) {
                    Some(screen) => {
                        screen.resize(cols, rows);
                        s.publish_terminal(id, ServerMsg::Resized { id, cols, rows });
                        true
                    }
                    None => false,
                })
            }
            ServerMsg::Desktop { state } => self.change(|s| match &mut s.conn {
                ConnState::Connected { desktop, .. } => {
                    *desktop = state;
                    true
                }
                _ => false,
            }),
            ServerMsg::Error {
                message,
                request,
                direnv,
            } => {
                if let Some(request) = request {
                    self.pending.remove(&request);
                }
                self.change(|s| {
                    match request {
                        Some(request) => {
                            let outcome = if direnv {
                                Outcome::DirenvFailed(message)
                            } else {
                                Outcome::Failed(message)
                            };
                            s.outcomes.insert(request, outcome);
                        }
                        None => s.last_error = Some(message),
                    }
                    true
                });
            }
            ServerMsg::Ok { request } => {
                self.pending.remove(&request);
                self.change(|s| {
                    s.outcomes.insert(request, Outcome::Done);
                    true
                });
            }
            ServerMsg::FolderMissing { request, folder } => {
                self.pending.remove(&request);
                self.change(|s| {
                    s.outcomes.insert(request, Outcome::FolderMissing(folder));
                    true
                });
            }
            ServerMsg::WebGateway { info } => self.change(|s| {
                s.web_gateway = Some(info);
                true
            }),
            ServerMsg::WebUiStatus { status } => self.change(|s| {
                s.web_ui_status = Some(status);
                true
            }),
            ServerMsg::WorkspaceRestore { offer } => self.change(|s| {
                s.restore_offer = offer;
                true
            }),
            ServerMsg::Projects { projects } => self.change(|s| {
                s.projects = projects;
                true
            }),
            // Only valid as the answer to `auth`, or to `relay` (before the relayed login).
            ServerMsg::TerminalFile { .. }
            | ServerMsg::AuthOk { .. }
            | ServerMsg::AuthFailed { .. }
            | ServerMsg::RelayOk
            | ServerMsg::RelayFailed { .. }
            | ServerMsg::Update { .. } => {}
            ServerMsg::Network { info } => {
                // Only this computer's own background part tells the key, and only on its own
                // windows' token connections: that is the network the machine list comes from.
                // Members' connections tell it without.
                if info.key.is_some() {
                    self.change(|s| {
                        s.network = Some(info);
                        true
                    });
                }
            }
            ServerMsg::Nearby { request, machines } => {
                if let Some(request) = request {
                    self.pending.remove(&request);
                }
                self.change(|s| {
                    if let Some(request) = request {
                        s.outcomes.insert(request, Outcome::Done);
                    }
                    s.nearby = Some(machines);
                    true
                });
            }
            ServerMsg::JoinProgress { progress } => self.change(|s| {
                s.join = Some(progress);
                true
            }),
            ServerMsg::JoinRequests { requests } => self.change(|s| {
                s.join_requests = requests;
                true
            }),
            ServerMsg::AutomationContext { request, context } => {
                self.pending.remove(&request);
                self.change(|s| {
                    s.outcomes
                        .insert(request, Outcome::AutomationContext(context));
                    true
                });
            }
            ServerMsg::Folders { request, listing } => {
                if self.pending.remove(&request) {
                    self.change(|s| {
                        s.outcomes.insert(request, Outcome::Folders(listing));
                        true
                    });
                }
            }
            ServerMsg::MachineLogs { request, records } => {
                self.pending.remove(&request);
                self.change(|s| {
                    s.outcomes.insert(request, Outcome::MachineLogs(records));
                    true
                });
            }
            ServerMsg::Diagnostics { request, snapshot } => {
                self.pending.remove(&request);
                self.change(|s| {
                    s.outcomes.insert(request, Outcome::Diagnostics(snapshot));
                    true
                });
            }
            ServerMsg::Turns { request, sessions } => {
                self.pending.remove(&request);
                self.change(|s| {
                    s.outcomes.insert(request, Outcome::Turns(sessions));
                    true
                });
            }
            ServerMsg::Feed { entries } => self.change(|s| {
                s.feed = entries;
                true
            }),
            ServerMsg::FeedEntry { entry } => self.change(|s| {
                match s.feed.iter_mut().find(|e| e.id == entry.id) {
                    Some(old) => *old = entry,
                    None => s.feed.push(entry),
                }
                true
            }),
            ServerMsg::Controllers {
                controllers,
                paused,
                claims,
            } => self.change(|s| {
                s.controllers = controllers;
                s.paused = paused;
                s.claims = claims;
                s.controllers_known = true;
                true
            }),
        }
    }

    /// Replaces the session list. Sessions missing from it are gone, with their screens and
    /// attachments, except the ones in `unlisted`: a list without them may have been built
    /// before they started. They stay until a list shows them (from then on they are treated
    /// like any other), until this client closes them, or until the next connection's first
    /// list, which is built after every spawn this client saw answered.
    fn on_sessions(&mut self, mut sessions: Vec<SessionInfo>, out: &Out) {
        if self.reattach {
            self.unlisted.clear();
        } else {
            self.unlisted
                .retain(|id, _| !sessions.iter().any(|s| s.id == *id));
        }
        sessions.extend(self.unlisted.values().cloned());
        sessions.sort_by_key(|s| (s.started_at, s.id));
        let known: HashSet<Uuid> = sessions.iter().map(|s| s.id).collect();
        self.attached.retain(|id| known.contains(id));
        if std::mem::take(&mut self.reattach) {
            // At the session's current size: reconnecting never resizes a session.
            for s in sessions.iter().filter(|s| self.attached.contains(&s.id)) {
                let (id, cols, rows) = (s.id, s.cols, s.rows);
                send(out, ClientMsg::Attach { id, cols, rows });
            }
        }
        let attached = &self.attached;
        self.change(|s| {
            s.screens.retain(|id, _| attached.contains(id));
            if s.spawned.is_some_and(|id| !known.contains(&id)) {
                s.spawned = None;
            }
            s.sessions = sessions;
            s.session_list_connection.get_or_insert_with(Uuid::new_v4);
            true
        });
    }

    /// Carries out a request from the UI; `out` is `None` while there is no connection.
    fn on_command(&mut self, cmd: Command, out: Option<&Out>) {
        match out {
            Some(out) => self.online_command(cmd, out),
            None => self.offline_command(cmd),
        }
    }

    fn online_command(&mut self, cmd: Command, out: &Out) {
        let msg = match cmd {
            Command::Spawn {
                command,
                cwd,
                cols,
                rows,
            } => {
                // An earlier error no longer applies; the helper's answer may bring a new one.
                self.change(|s| s.last_error.take().is_some());
                ClientMsg::Spawn {
                    command,
                    cwd,
                    cols,
                    rows,
                    project: None,
                    task: None,
                    claude: None,
                    without_direnv: false,
                    request: None,
                }
            }
            Command::Attach { id, cols, rows } => {
                self.attached.insert(id);
                ClientMsg::Attach { id, cols, rows }
            }
            Command::Detach { id } => {
                self.detach(id);
                ClientMsg::Detach { id }
            }
            Command::Input { id, data, pane } => {
                let size = {
                    let s = lock(&self.state);
                    s.screens.get(&id).map(Screen::size).or_else(|| {
                        let info = s.sessions.iter().find(|i| i.id == id)?;
                        Some((info.cols, info.rows))
                    })
                };
                // The session takes the size of the viewer that types into it.
                if let Some((cols, rows)) =
                    pane.filter(|pane| size.is_some_and(|size| size != *pane))
                {
                    send(out, ClientMsg::Resize { id, cols, rows });
                }
                ClientMsg::Input { id, data }
            }
            Command::Fit { id, cols, rows } => ClientMsg::Resize { id, cols, rows },
            Command::Close { id } => {
                // From now on a list without it means it is gone.
                self.unlisted.remove(&id);
                ClientMsg::Close { id }
            }
            Command::CloseIfListed { id, connection } => {
                let state = lock(&self.state);
                if state.session_list_connection != Some(connection)
                    || !state.sessions.iter().any(|session| session.id == id)
                {
                    return;
                }
                self.unlisted.remove(&id);
                ClientMsg::Close { id }
            }
            Command::Request { request, msg } => {
                if matches!(&msg, ClientMsg::SetController { settings, .. } if settings.schedules.as_ref().is_some_and(|s| !s.is_empty()))
                    && self.refuse_without(vilicus_protocol::FEATURE_CONTROLLER_SCHEDULER, request)
                {
                    return;
                }
                // An older helper would run a cron schedule every `minutes` instead.
                if sets_cron(&msg)
                    && self.refuse_without(vilicus_protocol::FEATURE_CRON_SCHEDULES, request)
                {
                    return;
                }
                let required_feature = match &msg {
                    ClientMsg::ProjectAutomation {
                        action: vilicus_protocol::automation::AutomationAction::Factory { .. },
                        ..
                    } => Some(vilicus_protocol::factory::FEATURE),
                    ClientMsg::ProjectAutomation { .. } => {
                        Some(vilicus_protocol::FEATURE_AUTOMATION_ADVICE)
                    }
                    ClientMsg::StartFirstRoot { .. } => {
                        Some(vilicus_protocol::FEATURE_ROOT_ONBOARDING)
                    }
                    ClientMsg::ScheduleAction { .. } => {
                        Some(vilicus_protocol::FEATURE_SCHEDULE_ACTIONS)
                    }
                    ClientMsg::DecideRestore { .. } => {
                        Some(vilicus_protocol::FEATURE_WORKSPACE_RESTORE)
                    }
                    ClientMsg::SpawnCodex { .. } => Some(FEATURE_CODEX_SESSIONS),
                    ClientMsg::ListFolders { .. } => Some(vilicus_protocol::FEATURE_FOLDER_BROWSER),
                    ClientMsg::ReadMachineLogs { .. } => Some(vilicus_protocol::FEATURE_ACTION_LOG),
                    ClientMsg::ReadDiagnostics { .. } => {
                        Some(vilicus_protocol::FEATURE_SESSION_DIAGNOSTICS)
                    }
                    ClientMsg::SetTaskRepeat { .. } => {
                        Some(vilicus_protocol::FEATURE_REPEATING_TASKS)
                    }
                    ClientMsg::TurnOffController { .. } => {
                        Some(vilicus_protocol::FEATURE_REMOTE_CONTROLLER_OFF)
                    }
                    ClientMsg::SetController { settings, .. }
                        if settings.provider == AgentProvider::Codex =>
                    {
                        Some(FEATURE_CODEX_CONTROLLERS)
                    }
                    ClientMsg::AnalyzePerformance { .. } => {
                        Some(vilicus_protocol::FEATURE_PERFORMANCE_REPORT)
                    }
                    _ => None,
                };
                if required_feature.is_some_and(|feature| self.refuse_without(feature, request)) {
                    return;
                }
                if needs_projects(&msg) && self.refuse_without(FEATURE_PROJECTS, request) {
                    return;
                }
                if needs_network(&msg) && self.refuse_without(FEATURE_NETWORK, request) {
                    return;
                }
                if needs_controllers(&msg) && self.refuse_without(FEATURE_CONTROLLERS, request) {
                    return;
                }
                self.pending.insert(request);
                msg
            }
            Command::Controllers(msg) => {
                if !self.state_has(FEATURE_CONTROLLERS) {
                    return;
                }
                msg
            }
            Command::Network(msg) => {
                let mut refused = false;
                self.change(|s| {
                    refused = !has(s, FEATURE_NETWORK);
                    if refused {
                        s.last_error = Some(too_old(&s.config.name, "the network"));
                    }
                    refused
                });
                if refused {
                    return;
                }
                msg
            }
        };
        send(out, msg);
    }

    /// Whether the helper of this connection lists `feature`.
    fn state_has(&self, feature: &str) -> bool {
        has(&lock(&self.state), feature)
    }

    /// Fails `request` at once if the helper of this connection lacks `feature` (the app may
    /// have seen another one). Without projects it would ignore the project and task and start
    /// a plain shell with the default environment; without the network it doesn't know the
    /// message. True if it did.
    fn refuse_without(&self, feature: &str, request: RequestId) -> bool {
        let what = match feature {
            vilicus_protocol::factory::FEATURE => "project automations",
            vilicus_protocol::FEATURE_AUTOMATION_ADVICE => "automation suggestions",
            vilicus_protocol::FEATURE_ROOT_ONBOARDING => "first-run setup",
            vilicus_protocol::FEATURE_WORKSPACE_RESTORE => "workspace restore",
            FEATURE_PROJECTS => "projects",
            FEATURE_CONTROLLERS => "Claude sessions",
            FEATURE_CODEX_SESSIONS => "Codex sessions",
            FEATURE_CODEX_CONTROLLERS => "Codex controllers",
            vilicus_protocol::FEATURE_SCHEDULE_ACTIONS => {
                "managing and triggering scheduled prompts"
            }
            vilicus_protocol::FEATURE_CONTROLLER_SCHEDULER => "the controller scheduler",
            vilicus_protocol::FEATURE_REMOTE_CONTROLLER_OFF => {
                "turning off a controller whose machine is away"
            }
            vilicus_protocol::FEATURE_CRON_SCHEDULES => "cron schedules",
            vilicus_protocol::FEATURE_REPEATING_TASKS => "repeating tasks",
            vilicus_protocol::FEATURE_SESSION_DIAGNOSTICS => "session diagnostics",
            vilicus_protocol::FEATURE_FOLDER_BROWSER => "folder browsing",
            vilicus_protocol::FEATURE_ACTION_LOG => "machine action logs",
            vilicus_protocol::FEATURE_PERFORMANCE_REPORT => "performance reports",
            _ => "the network",
        };
        let mut refused = false;
        self.change(|s| {
            refused = !has(s, feature);
            if refused {
                let message = too_old(&s.config.name, what);
                s.outcomes.insert(request, Outcome::Failed(message));
            }
            refused
        });
        refused
    }

    /// Typed input and resizes are dropped, not queued; requests the user waits for fail.
    fn offline_command(&mut self, cmd: Command) {
        match cmd {
            // Attached with the others once connected.
            Command::Attach { id, .. } => {
                self.attached.insert(id);
            }
            Command::Detach { id } => self.detach(id),
            Command::Spawn { .. } | Command::Close { .. } | Command::Network(_) => {
                self.change(|s| {
                    s.last_error = Some(format!("{} is offline", s.config.name));
                    true
                })
            }
            Command::Request { request, .. } => self.change(|s| {
                let message = format!("{} is offline", s.config.name);
                s.outcomes.insert(request, Outcome::Failed(message));
                true
            }),
            Command::Input { .. }
            | Command::Fit { .. }
            | Command::Controllers(_)
            | Command::CloseIfListed { .. } => {}
        }
    }

    fn detach(&mut self, id: Uuid) {
        self.attached.remove(&id);
        self.change(|s| s.screens.remove(&id).is_some());
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use vilicus_protocol::{
        JoinRequestInfo, NearbyMachine, NetworkInfo, ProjectInfo, SessionStatus,
    };

    use super::*;
    use crate::{ConnState, MachineConfig};

    #[tokio::test]
    async fn local_connection_can_start_before_the_helper_listens() {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let address = socket.local_addr().unwrap().to_string();
        let helper = tokio::spawn(async move {
            sleep(Duration::from_millis(250)).await;
            let listener = socket.listen(1).unwrap();
            let (stream, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(stream).await.unwrap()
        });
        timeout(CONNECT_TIMEOUT, open(&address, true, true))
            .await
            .unwrap()
            .unwrap();
        helper.await.unwrap();
    }

    #[test]
    fn this_computer_is_loopback_or_the_connections_own_address() {
        let here = |peer: &str, local: &str| {
            is_this_computer(peer.parse().unwrap(), local.parse().unwrap())
        };
        assert!(here("127.0.0.1", "127.0.0.1"));
        assert!(here("::1", "::1"));
        assert!(here("::ffff:127.0.0.1", "10.0.0.2"));
        // Its VPN address, from itself.
        assert!(here("100.64.0.5", "100.64.0.5"));
        assert!(here("::ffff:100.64.0.5", "100.64.0.5"));
        assert!(here("fd00::5", "fd00::5"));
        // The VPN is off and the address is someone else's.
        assert!(!here("100.64.0.5", "192.168.1.20"));
        assert!(!here("::ffff:100.64.0.5", "::ffff:192.168.1.20"));
        assert!(!here("fd00::5", "fd00::6"));
    }

    #[tokio::test]
    async fn nothing_is_sent_to_another_computer_at_this_computers_address() {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let far_end = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut got = vec![0; 1024];
            let n = stream.read(&mut got).await.unwrap_or(0);
            String::from_utf8_lossy(&got[..n]).into_owned()
        });
        let stream = TcpStream::connect(&address).await.unwrap();
        // A loopback connection stands in for one that reached another computer.
        let why = open_here(stream, &address, |_, _| false).await.err();
        assert_eq!(far_end.await.unwrap(), "", "nothing was sent");
        let why = why.expect("refused");
        assert!(
            why.contains(&address) && why.contains("not this computer"),
            "{why}"
        );
    }

    struct Fixture {
        link: Link,
        state: Arc<Mutex<MachineState>>,
        wakes: Arc<AtomicUsize>,
        out: Out,
        sent: mpsc::UnboundedReceiver<Message>,
    }

    #[test]
    fn receiver_wait_is_visible_to_the_lock_holder_until_output_can_be_applied() {
        let mut f = Fixture::new(vec![]);
        let shared = f.state.clone();
        let guard = lock(&shared);
        assert!(!guard.terminal_receiver_waiting());
        let worker = std::thread::spawn(move || {
            f.link.on_message(
                ServerMsg::Output {
                    id: id(1),
                    data: vec![b'x'],
                },
                &f.out,
            );
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !guard.terminal_receiver_waiting() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        drop(guard);
        worker.join().unwrap();
        assert!(!lock(&shared).terminal_receiver_waiting());
    }

    impl Fixture {
        /// Connected, with the first session list (`hello`) received.
        fn new(hello: Vec<SessionInfo>) -> Fixture {
            let state = Arc::new(Mutex::new(MachineState::new(MachineConfig {
                name: "Studio".into(),
                address: "studio:7777".into(),
                token: "t".into(),
                ..Default::default()
            })));
            let wakes = Arc::new(AtomicUsize::new(0));
            let w = wakes.clone();
            let wake: Wake = Arc::new(move || {
                w.fetch_add(1, Ordering::SeqCst);
            });
            let link = Link::new(state.clone(), wake, mpsc::unbounded_channel().1);
            let (out, sent) = mpsc::unbounded_channel();
            let mut f = Fixture {
                link,
                state,
                wakes,
                out,
                sent,
            };
            f.connect(vec![FEATURE_PROJECTS.into()]);
            f.recv(ServerMsg::Sessions { sessions: hello });
            f
        }

        /// Logs in again as `studio`, with `features` and no build.
        fn connect(&mut self, features: Vec<String>) {
            self.connect_as(DesktopState::Active, features, HelperBuild::default());
        }

        fn connect_as(
            &mut self,
            desktop: DesktopState,
            features: Vec<String>,
            helper: HelperBuild,
        ) {
            self.link.connected(About {
                desktop,
                features,
                helper,
                ..about()
            });
        }

        /// Logs in again with what `about` says.
        fn login(&mut self, about: About) {
            self.link.connected(about);
        }

        fn s(&self) -> std::sync::MutexGuard<'_, MachineState> {
            self.state.lock().unwrap()
        }

        /// Applies a server message and checks that it woke the UI.
        fn recv(&mut self, msg: ServerMsg) {
            let before = self.wakes.load(Ordering::SeqCst);
            self.link.on_message(msg, &self.out);
            assert!(self.wakes.load(Ordering::SeqCst) > before, "no wake-up");
        }

        fn command(&mut self, cmd: Command) {
            self.link.on_command(cmd, Some(&self.out));
        }

        fn offline_command(&mut self, cmd: Command) {
            self.link.on_command(cmd, None);
        }

        /// Everything sent since the last call.
        fn sent(&mut self) -> Vec<ClientMsg> {
            std::iter::from_fn(|| self.sent.try_recv().ok())
                .map(|frame| ClientMsg::from_json(frame.to_text().unwrap()).unwrap())
                .collect()
        }

        fn ids(&self) -> Vec<Uuid> {
            self.s().sessions.iter().map(|s| s.id).collect()
        }

        fn has_screen(&self, id: Uuid) -> bool {
            self.s().screens.contains_key(&id)
        }

        fn snapshot(&mut self, id: Uuid, cols: u16, rows: u16, text: &str) {
            self.recv(ServerMsg::Snapshot {
                id,
                cols,
                rows,
                data: text.as_bytes().to_vec(),
            });
        }

        fn screen_text(&self, id: Uuid) -> String {
            self.s().screens[&id].vt().contents()
        }
    }

    /// A direct login to `studio` (desktop active), with projects and the network, machine 9.
    fn about() -> About {
        About {
            hostname: "studio".into(),
            desktop: DesktopState::Active,
            features: vec![FEATURE_PROJECTS.into(), FEATURE_NETWORK.into()],
            helper: HelperBuild::default(),
            machine_id: Some(id(9)),
            via: None,
            address: Some("studio:7777".into()),
        }
    }

    fn info(n: u128, cols: u16, rows: u16) -> SessionInfo {
        SessionInfo {
            busy: None,
            id: Uuid::from_u128(n),
            command: format!("cmd {n}"),
            cwd: "C:\\".into(),
            title: String::new(),
            started_at: n as u64,
            status: SessionStatus::Running,
            cols,
            rows,
            project: None,
            task: None,
            codex: None,
            claude: None,
        }
    }

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    #[test]
    fn session_updates_patch_the_list() {
        let mut f = Fixture::new(vec![info(1, 100, 30), info(2, 100, 30)]);
        f.recv(ServerMsg::SessionUpdates {
            changed: vec![info(1, 90, 28), info(3, 100, 30)],
            gone: vec![id(2)],
        });
        assert_eq!(f.ids(), [id(1), id(3)]);
        let first = f.s().sessions[0].clone();
        assert_eq!((first.cols, first.rows), (90, 28));
    }

    #[test]
    fn a_spawn_reply_does_not_add_a_session_missing_from_the_negotiated_list() {
        let mut f = Fixture::new(vec![]);
        f.connect(vec![vilicus_protocol::FEATURE_SESSION_UPDATES.into()]);
        f.recv(ServerMsg::Sessions { sessions: vec![] });
        let session = info(2, 100, 30);

        // A short-lived session can disappear before a list on this connection shows it.
        f.recv(ServerMsg::Spawned {
            session: session.clone(),
            request: Some(31),
        });
        assert!(f.ids().is_empty());
        assert_eq!(f.s().outcomes.get(&31), Some(&Outcome::Spawned(id(2))));
        assert_eq!(f.s().spawned, None);

        f.recv(ServerMsg::SessionUpdates {
            changed: vec![session.clone()],
            gone: vec![],
        });
        f.recv(ServerMsg::Spawned {
            session,
            request: Some(32),
        });
        assert_eq!(f.ids(), [id(2)]);
        assert_eq!(f.s().spawned, Some(id(2)));
        f.recv(ServerMsg::SessionUpdates {
            changed: vec![],
            gone: vec![id(2)],
        });
        assert!(f.ids().is_empty());
        assert_eq!(f.s().spawned, None);
    }

    #[test]
    fn session_updates_keep_unlisted_sessions_like_full_lists() {
        let mut f = Fixture::new(vec![info(1, 100, 30)]);
        f.recv(ServerMsg::Spawned {
            session: info(2, 100, 30),
            request: None,
        });
        // Built before the spawn: doesn't drop it.
        f.recv(ServerMsg::SessionUpdates {
            changed: vec![info(1, 90, 28)],
            gone: vec![],
        });
        assert_eq!(f.ids(), [id(1), id(2)]);
        // Once an update has shown it, its removal drops it.
        f.recv(ServerMsg::SessionUpdates {
            changed: vec![info(2, 100, 30)],
            gone: vec![],
        });
        f.recv(ServerMsg::SessionUpdates {
            changed: vec![],
            gone: vec![id(2)],
        });
        assert_eq!(f.ids(), [id(1)]);
        assert_eq!(f.s().spawned, None);
    }

    #[test]
    fn a_reconnect_starts_from_the_full_list() {
        let mut f = Fixture::new(vec![info(1, 100, 30), info(2, 100, 30)]);
        f.link.disconnected("connection lost".into());
        f.connect(vec![
            FEATURE_PROJECTS.into(),
            vilicus_protocol::FEATURE_SESSION_UPDATES.into(),
        ]);
        f.recv(ServerMsg::Sessions {
            sessions: vec![info(1, 100, 30)],
        });
        f.recv(ServerMsg::SessionUpdates {
            changed: vec![info(3, 100, 30)],
            gone: vec![],
        });
        assert_eq!(f.ids(), [id(1), id(3)]);
    }

    #[test]
    fn announces_session_updates() {
        assert!(
            announced_features()
                .iter()
                .any(|f| f == vilicus_protocol::FEATURE_SESSION_UPDATES)
        );
    }

    #[test]
    fn stale_list_keeps_a_just_spawned_session() {
        let mut f = Fixture::new(vec![]);
        f.recv(ServerMsg::Spawned {
            session: info(1, 100, 30),
            request: None,
        });
        assert_eq!(f.s().spawned, Some(id(1)));
        assert_eq!(f.ids(), [id(1)]);
        f.command(Command::Attach {
            id: id(1),
            cols: 100,
            rows: 30,
        });
        assert_eq!(
            f.sent(),
            [ClientMsg::Attach {
                id: id(1),
                cols: 100,
                rows: 30
            }]
        );
        f.snapshot(id(1), 100, 30, "first");

        // Built before the spawn, delivered after it.
        f.recv(ServerMsg::Sessions { sessions: vec![] });
        assert_eq!(f.ids(), [id(1)]);
        assert_eq!(f.s().spawned, Some(id(1)));
        f.recv(ServerMsg::Output {
            id: id(1),
            data: b" second".to_vec(),
        });
        let activity = std::mem::take(&mut f.s().terminal_activity);
        assert_eq!(
            (activity.snapshots, activity.chunks, activity.bytes),
            (1, 1, 7)
        );
        assert!(f.screen_text(id(1)).contains("first second"));

        // Once a list has shown it, a list without it means it is gone.
        f.recv(ServerMsg::Sessions {
            sessions: vec![info(1, 100, 30)],
        });
        f.recv(ServerMsg::Sessions { sessions: vec![] });
        assert!(f.ids().is_empty());
        assert!(!f.has_screen(id(1)));
        assert_eq!(f.s().spawned, None);
        // No longer attached: a late snapshot is ignored.
        f.link.on_message(
            ServerMsg::Snapshot {
                id: id(1),
                cols: 100,
                rows: 30,
                data: vec![],
            },
            &f.out,
        );
        assert!(!f.has_screen(id(1)));
    }

    #[test]
    fn spawned_after_a_list_that_shows_it() {
        let mut f = Fixture::new(vec![]);
        f.recv(ServerMsg::Sessions {
            sessions: vec![info(1, 100, 30)],
        });
        f.recv(ServerMsg::Spawned {
            session: info(1, 100, 30),
            request: None,
        });
        assert_eq!(f.ids(), [id(1)]);
        f.recv(ServerMsg::Sessions { sessions: vec![] });
        assert!(f.ids().is_empty());
        assert_eq!(f.s().spawned, None);
    }

    #[test]
    fn remembered_close_only_goes_to_the_connection_that_still_lists_its_session() {
        let mut f = Fixture::new(vec![info(1, 100, 30)]);
        let first = f.s().session_list_connection.unwrap();
        let close = |connection| Command::CloseIfListed {
            id: id(1),
            connection,
        };
        f.link.disconnected("offline".into());
        f.offline_command(close(first));
        assert_eq!(f.s().last_error, None);
        assert_eq!(f.s().session_list_connection, None);
        f.connect(vec![]);
        f.command(close(first));
        f.recv(ServerMsg::Sessions {
            sessions: vec![info(1, 100, 30)],
        });
        f.command(close(first));
        assert!(f.sent().is_empty());
        let current = f.s().session_list_connection.unwrap();
        f.command(close(current));
        assert_eq!(f.sent(), [ClientMsg::Close { id: id(1) }]);
        f.recv(ServerMsg::Sessions {
            sessions: vec![info(2, 100, 30)],
        });
        f.command(close(current));
        assert!(f.sent().is_empty());
    }

    #[test]
    fn closing_an_unlisted_session_lets_the_next_list_drop_it() {
        let mut f = Fixture::new(vec![info(1, 100, 30)]);
        f.recv(ServerMsg::Spawned {
            session: info(2, 100, 30),
            request: None,
        });
        f.command(Command::Close { id: id(2) });
        assert_eq!(f.sent(), [ClientMsg::Close { id: id(2) }]);
        f.recv(ServerMsg::Sessions {
            sessions: vec![info(1, 100, 30)],
        });
        assert_eq!(f.ids(), [id(1)]);
        assert_eq!(f.s().spawned, None);
    }

    #[test]
    fn reconnect_reattaches_listed_sessions_at_their_size() {
        let mut f = Fixture::new(vec![info(1, 100, 30), info(2, 100, 30)]);
        for n in [1, 2] {
            f.command(Command::Attach {
                id: id(n),
                cols: 100,
                rows: 30,
            });
            f.snapshot(id(n), 100, 30, "before");
        }
        f.recv(ServerMsg::Spawned {
            session: info(3, 100, 30),
            request: None,
        });
        f.sent();

        f.link.disconnected("connection lost".into());
        assert_eq!(
            f.s().conn,
            ConnState::Offline {
                reason: "connection lost".into()
            }
        );
        assert!(f.has_screen(id(1)) && f.has_screen(id(2)), "screens kept");

        f.connect_as(DesktopState::Locked, vec![], HelperBuild::default());
        assert_eq!(
            f.s().conn,
            ConnState::Connected {
                hostname: "studio".into(),
                desktop: DesktopState::Locked
            }
        );
        // Session 1 was resized meanwhile; 2 and the unlisted 3 were closed.
        f.recv(ServerMsg::Sessions {
            sessions: vec![info(1, 90, 28)],
        });
        assert_eq!(
            f.sent(),
            [ClientMsg::Attach {
                id: id(1),
                cols: 90,
                rows: 28
            }]
        );
        assert_eq!(f.ids(), [id(1)]);
        assert!(f.has_screen(id(1)) && !f.has_screen(id(2)));
        assert_eq!(f.s().spawned, None);
        // Only the first list after auth re-attaches.
        f.recv(ServerMsg::Sessions {
            sessions: vec![info(1, 90, 28)],
        });
        assert!(f.sent().is_empty());
    }

    #[test]
    fn offline_requests() {
        let mut f = Fixture::new(vec![info(1, 100, 30), info(2, 100, 30)]);
        f.command(Command::Attach {
            id: id(2),
            cols: 100,
            rows: 30,
        });
        f.snapshot(id(2), 100, 30, "two");
        f.sent();
        f.link.disconnected("refused".into());

        f.offline_command(Command::Input {
            id: id(2),
            data: b"x".to_vec(),
            pane: Some((80, 24)),
        });
        f.offline_command(Command::Fit {
            id: id(2),
            cols: 80,
            rows: 24,
        });
        let before = f.wakes.load(Ordering::SeqCst);
        f.offline_command(Command::Spawn {
            command: "claude".into(),
            cwd: None,
            cols: 100,
            rows: 30,
        });
        assert_eq!(f.s().last_error.as_deref(), Some("Studio is offline"));
        assert!(f.wakes.load(Ordering::SeqCst) > before);
        f.s().last_error = None;
        f.offline_command(Command::Close { id: id(1) });
        assert_eq!(f.s().last_error.as_deref(), Some("Studio is offline"));
        // Remembered for the reconnect.
        f.offline_command(Command::Attach {
            id: id(1),
            cols: 100,
            rows: 30,
        });
        f.offline_command(Command::Detach { id: id(2) });
        assert!(!f.has_screen(id(2)));

        f.connect(vec![FEATURE_PROJECTS.into()]);
        f.recv(ServerMsg::Sessions {
            sessions: vec![info(1, 100, 30), info(2, 100, 30)],
        });
        // Nothing typed offline, only the re-attach.
        assert_eq!(
            f.sent(),
            [ClientMsg::Attach {
                id: id(1),
                cols: 100,
                rows: 30
            }]
        );
    }

    #[test]
    fn terminal_viewer_only_streams_its_attachment_and_types_without_resize() {
        let mut f = Fixture::new(vec![info(1, 100, 30), info(2, 80, 24)]);
        let mut frames = f.s().stream_terminal(id(1));
        for n in [1, 2] {
            f.command(Command::Attach {
                id: id(n),
                cols: 100,
                rows: 30,
            });
            f.snapshot(id(n), 100, 30, "ready");
        }
        f.sent();
        f.recv(ServerMsg::Resized {
            id: id(1),
            cols: 90,
            rows: 20,
        });
        f.recv(ServerMsg::Output {
            id: id(1),
            data: b"ok".to_vec(),
        });
        assert!(
            matches!(frames.try_recv(), Ok(ServerMsg::Snapshot { id: got, .. }) if got == id(1))
        );
        assert!(matches!(frames.try_recv(), Ok(ServerMsg::Resized { .. })));
        assert!(matches!(frames.try_recv(), Ok(ServerMsg::Output { .. })));
        assert!(frames.try_recv().is_err());
        f.command(Command::Input {
            id: id(1),
            data: vec![13],
            pane: None,
        });
        assert_eq!(
            f.sent(),
            [ClientMsg::Input {
                id: id(1),
                data: vec![13]
            }]
        );
    }

    #[test]
    fn input_resizes_first_when_the_pane_differs() {
        let mut f = Fixture::new(vec![info(1, 100, 30)]);
        // No screen yet: compared with the listed size.
        f.command(Command::Input {
            id: id(1),
            data: b"a".to_vec(),
            pane: Some((100, 30)),
        });
        assert_eq!(
            f.sent(),
            [ClientMsg::Input {
                id: id(1),
                data: b"a".to_vec()
            }]
        );
        f.command(Command::Attach {
            id: id(1),
            cols: 100,
            rows: 30,
        });
        f.snapshot(id(1), 120, 40, "");
        f.sent();
        // The screen's size counts once there is one.
        f.command(Command::Input {
            id: id(1),
            data: b"b".to_vec(),
            pane: Some((90, 28)),
        });
        assert_eq!(
            f.sent(),
            [
                ClientMsg::Resize {
                    id: id(1),
                    cols: 90,
                    rows: 28
                },
                ClientMsg::Input {
                    id: id(1),
                    data: b"b".to_vec()
                }
            ]
        );
        f.recv(ServerMsg::Resized {
            id: id(1),
            cols: 90,
            rows: 28,
        });
        assert_eq!(f.s().screens[&id(1)].size(), (90, 28));
        f.command(Command::Input {
            id: id(1),
            data: b"c".to_vec(),
            pane: Some((90, 28)),
        });
        assert_eq!(f.sent().len(), 1);
        f.command(Command::Fit {
            id: id(1),
            cols: 70,
            rows: 20,
        });
        assert_eq!(
            f.sent(),
            [ClientMsg::Resize {
                id: id(1),
                cols: 70,
                rows: 20
            }]
        );
    }

    #[test]
    fn detach_drops_the_screen_and_later_stream() {
        let mut f = Fixture::new(vec![info(1, 100, 30)]);
        f.command(Command::Attach {
            id: id(1),
            cols: 100,
            rows: 30,
        });
        f.snapshot(id(1), 100, 30, "x");
        f.command(Command::Detach { id: id(1) });
        assert!(!f.has_screen(id(1)));
        assert_eq!(f.sent().last(), Some(&ClientMsg::Detach { id: id(1) }));
        // Still in flight when the helper stopped the stream.
        f.link.on_message(
            ServerMsg::Snapshot {
                id: id(1),
                cols: 100,
                rows: 30,
                data: vec![],
            },
            &f.out,
        );
        assert!(!f.has_screen(id(1)));
    }

    #[test]
    fn desktop_and_errors() {
        let mut f = Fixture::new(vec![]);
        f.recv(ServerMsg::Desktop {
            state: DesktopState::Disconnected,
        });
        assert_eq!(
            f.s().conn,
            ConnState::Connected {
                hostname: "studio".into(),
                desktop: DesktopState::Disconnected
            }
        );
        f.recv(ServerMsg::Error {
            message: "spawn failed: folder not found: X".into(),
            request: None,
            direnv: false,
        });
        assert_eq!(
            f.s().last_error.as_deref(),
            Some("spawn failed: folder not found: X")
        );
    }

    #[test]
    fn starting_a_session_clears_the_last_error() {
        let mut f = Fixture::new(vec![]);
        f.recv(ServerMsg::Error {
            message: "spawn failed: folder not found: X".into(),
            request: None,
            direnv: false,
        });
        let before = f.wakes.load(Ordering::SeqCst);
        f.command(Command::Spawn {
            command: "claude".into(),
            cwd: None,
            cols: 100,
            rows: 30,
        });
        assert_eq!(f.s().last_error, None);
        assert!(f.wakes.load(Ordering::SeqCst) > before, "no wake-up");
        assert!(matches!(f.sent()[..], [ClientMsg::Spawn { .. }]));
    }

    #[test]
    fn reconnecting_clears_the_last_error() {
        let mut f = Fixture::new(vec![]);
        f.link.disconnected("refused".into());
        f.offline_command(Command::Close { id: id(1) });
        assert_eq!(f.s().last_error.as_deref(), Some("Studio is offline"));
        f.connect(vec![FEATURE_PROJECTS.into()]);
        assert_eq!(f.s().last_error, None);
    }

    #[test]
    fn query_replies_are_not_sent() {
        let mut f = Fixture::new(vec![info(1, 100, 30)]);
        f.command(Command::Attach {
            id: id(1),
            cols: 100,
            rows: 30,
        });
        f.snapshot(id(1), 100, 30, "");
        f.sent();
        // A cursor-position query: only the helper answers it.
        f.recv(ServerMsg::Output {
            id: id(1),
            data: b"\x1b[6n".to_vec(),
        });
        assert!(f.sent().is_empty());
    }

    fn project(name: &str) -> ProjectInfo {
        ProjectInfo {
            description: String::new(),
            name: name.into(),
            color: "#112233".into(),
            folder: r"C:\Work".into(),
            direnv: false,
        }
    }

    #[test]
    fn projects_replace_the_list() {
        let mut f = Fixture::new(vec![]);
        assert!(f.s().supports_projects());
        f.recv(ServerMsg::Projects {
            projects: vec![project("a"), project("b")],
        });
        assert_eq!(f.s().projects.len(), 2);
        f.recv(ServerMsg::Projects {
            projects: vec![project("c")],
        });
        assert_eq!(f.s().projects, [project("c")]);
        // Kept while offline, but no longer supported.
        f.link.disconnected("gone".into());
        assert_eq!(f.s().projects, [project("c")]);
        assert!(!f.s().supports_projects());
        assert_eq!(f.s().features, [FEATURE_PROJECTS]);
    }

    #[test]
    fn codex_launch_rechecks_worker_and_controller_support_after_login() {
        let mut f = Fixture::new(vec![]);
        let spawn = |request| Command::Request {
            request,
            msg: ClientMsg::SpawnCodex {
                project: "Alpha".into(),
                task: "build".into(),
                cols: 100,
                rows: 30,
                spawn: Default::default(),
                without_direnv: false,
                request,
            },
        };
        f.connect(vec![
            FEATURE_CODEX_SESSIONS.into(),
            FEATURE_CONTROLLERS.into(),
        ]);
        f.command(spawn(1));
        assert!(matches!(
            f.sent()[..],
            [ClientMsg::SpawnCodex { request: 1, .. }]
        ));

        // A helper may run managed Codex workers before it can run a Codex controller.
        f.command(Command::Request {
            request: 2,
            msg: ClientMsg::SetController {
                settings: vilicus_protocol::ControllerSettings {
                    project: None,
                    on: true,
                    folder: Some(r"C:\root".into()),
                    instructions: String::new(),
                    schedules: None,
                    summary_time: String::new(),
                    provider: AgentProvider::Codex,
                    codex_skip_permissions: false,
                },
                request: 2,
            },
        });
        assert!(
            matches!(&f.s().outcomes[&2], Outcome::Failed(msg) if msg.contains("Codex controllers"))
        );
        f.connect(vec![FEATURE_CONTROLLERS.into(), FEATURE_PROJECTS.into()]);
        f.command(spawn(3));
        assert!(f.sent().is_empty());
        assert!(
            matches!(&f.s().outcomes[&3], Outcome::Failed(msg) if msg.contains("Codex sessions"))
        );
    }

    #[test]
    fn turning_off_an_away_controller_needs_the_helper_feature() {
        let off = |request| Command::Request {
            request,
            msg: ClientMsg::TurnOffController {
                project: Some("Acme".into()),
                machine: id(9),
                request,
            },
        };
        let mut f = Fixture::new(vec![]);
        f.connect(vec![FEATURE_CONTROLLERS.into(), FEATURE_PROJECTS.into()]);
        f.command(off(1));
        assert!(f.sent().is_empty(), "an older helper never gets it");
        assert!(
            matches!(&f.s().outcomes[&1], Outcome::Failed(msg) if msg.contains("too old")),
            "{:?}",
            f.s().outcomes
        );
        f.connect(vec![
            FEATURE_CONTROLLERS.into(),
            FEATURE_PROJECTS.into(),
            vilicus_protocol::FEATURE_REMOTE_CONTROLLER_OFF.into(),
        ]);
        f.command(off(2));
        assert!(matches!(
            f.sent()[..],
            [ClientMsg::TurnOffController { request: 2, .. }]
        ));
    }

    #[test]
    fn folder_listings_use_the_negotiated_feature_and_request_id() {
        use vilicus_protocol::{FEATURE_FOLDER_BROWSER, FolderListing};
        let mut f = Fixture::new(vec![]);
        let browse = |request| Command::Request {
            request,
            msg: ClientMsg::ListFolders {
                path: None,
                after: None,
                request,
            },
        };
        f.command(browse(1));
        assert!(f.sent().is_empty());
        assert!(matches!(&f.s().outcomes[&1], Outcome::Failed(s) if s.contains("folder browsing")));
        f.connect(vec![FEATURE_PROJECTS.into(), FEATURE_FOLDER_BROWSER.into()]);
        f.command(browse(2));
        assert!(matches!(
            f.sent().as_slice(),
            [ClientMsg::ListFolders { request: 2, .. }]
        ));
        let listing = FolderListing {
            path: None,
            parent: None,
            folders: vec![],
            has_more: false,
        };
        f.recv(ServerMsg::Folders {
            request: 2,
            listing: listing.clone(),
        });
        assert_eq!(f.s().outcomes[&2], Outcome::Folders(listing));
    }

    #[test]
    fn a_reconnected_older_helper_refuses_a_performance_report_immediately() {
        let mut f = Fixture::new(vec![]);
        f.connect(vec![FEATURE_CONTROLLERS.into()]);
        f.command(Command::Request {
            request: 5,
            msg: ClientMsg::AnalyzePerformance {
                id: id(1),
                report: Box::default(),
                request: 5,
            },
        });
        assert!(f.sent().is_empty());
        assert!(
            matches!(f.s().outcomes.get(&5), Some(Outcome::Failed(e)) if e.contains("performance reports"))
        );
    }

    #[test]
    fn claude_requests_go_out_and_turns_come_back() {
        use vilicus_protocol::{ClaudeSpawn, FEATURE_CONTROLLERS, MessageFrom, SessionTurns};
        let mut f = Fixture::new(vec![]);
        // A helper without controllers: the requests fail at once, a reset is dropped.
        let spawn = ClaudeSpawn {
            skip_permissions: true,
            prompt: None,
            args: String::new(),
            from: None,
        };
        let msg = |request| ClientMsg::Spawn {
            command: String::new(),
            cwd: None,
            cols: 100,
            rows: 30,
            project: Some("Alpha".into()),
            task: Some("t".into()),
            claude: Some(spawn.clone()),
            without_direnv: false,
            request: Some(request),
        };
        f.command(Command::Request {
            request: 1,
            msg: msg(1),
        });
        assert_eq!(
            f.s().outcomes[&1],
            Outcome::Failed(
                "The helper on Studio is too old for Claude sessions; update it".into()
            )
        );
        f.command(Command::Controllers(ClientMsg::ResetCarryOn { id: id(1) }));
        assert!(f.sent().is_empty());

        f.connect(vec![FEATURE_PROJECTS.into(), FEATURE_CONTROLLERS.into()]);
        assert!(f.s().supports_controllers());
        f.command(Command::Request {
            request: 2,
            msg: msg(2),
        });
        f.command(Command::Controllers(ClientMsg::ResetCarryOn { id: id(1) }));
        f.command(Command::Request {
            request: 3,
            msg: ClientMsg::ReadTurns {
                project: Some("Alpha".into()),
                id: None,
                since: None,
                request: 3,
            },
        });
        f.command(Command::Request {
            request: 4,
            msg: ClientMsg::QueueMessage {
                id: id(1),
                from: MessageFrom::Vilicus,
                text: "hi".into(),
                request: 4,
            },
        });
        let sent = f.sent();
        assert_eq!(sent.len(), 4);
        assert!(matches!(&sent[0], ClientMsg::Spawn { claude: Some(c), .. } if *c == spawn));
        assert_eq!(sent[1], ClientMsg::ResetCarryOn { id: id(1) });
        let turns = vec![SessionTurns {
            id: id(1),
            parent: None,
            project: Some("Alpha".into()),
            task: None,
            turns: vec![],
        }];
        f.recv(ServerMsg::Turns {
            request: 3,
            sessions: turns.clone(),
        });
        assert_eq!(f.s().outcomes[&3], Outcome::Turns(turns));
        f.recv(ServerMsg::Ok { request: 4 });
        assert_eq!(f.s().outcomes[&4], Outcome::Done);
    }
    #[test]
    fn feed_messages_fill_and_update_the_machines_feed() {
        use vilicus_protocol::{FeedAuthor, FeedEntry, FeedKind, NeedsYouState};
        let entry = |n: u128, text: &str, state: Option<NeedsYouState>| FeedEntry {
            id: id(n),
            at: n as u64,
            project: None,
            author: FeedAuthor::Root,
            kind: FeedKind::NeedsYou,
            text: text.into(),
            task: None,
            links: vec![],
            session: None,
            needs_you: state,
        };
        let mut f = Fixture::new(vec![]);
        f.recv(ServerMsg::Feed {
            entries: vec![entry(1, "a", Some(NeedsYouState::Open))],
        });
        f.recv(ServerMsg::FeedEntry {
            entry: entry(2, "b", Some(NeedsYouState::Open)),
        });
        assert_eq!(f.s().feed.len(), 2);
        f.recv(ServerMsg::FeedEntry {
            entry: entry(1, "a", Some(NeedsYouState::Dismissed { at: 5 })),
        });
        assert_eq!(f.s().feed.len(), 2);
        assert_eq!(
            f.s().feed[0].needs_you,
            Some(NeedsYouState::Dismissed { at: 5 })
        );
        // Kept while offline; a new list replaces it.
        f.link.disconnected("gone".into());
        assert_eq!(f.s().feed.len(), 2);
        f.recv(ServerMsg::Feed { entries: vec![] });
        assert!(f.s().feed.is_empty());
    }

    #[test]
    fn controllers_messages_fill_the_state() {
        use vilicus_protocol::{ControllerInfo, ControllerSettings, FEATURE_CONTROLLERS};
        let acme = ControllerInfo {
            settings: ControllerSettings {
                project: Some("Acme".into()),
                on: true,
                folder: None,
                instructions: "Ask first.".into(),
                codex_skip_permissions: false,
                provider: Default::default(),
                schedules: None,
                summary_time: "09:00".into(),
            },
            rev: 7,
            session: Some(id(3)),
            gave_up: false,
            missed_summary: false,
            factory: None,
            schedule_status: Default::default(),
            last_summary: None,
        };
        let claim = vilicus_protocol::ControllerClaim {
            project: Some("acme".into()),
            machine: id(9),
            on: false,
            rev: 8,
        };
        let mut f = Fixture::new(vec![]);
        f.connect(vec![FEATURE_PROJECTS.into(), FEATURE_CONTROLLERS.into()]);
        assert!(!f.s().controllers_known, "nothing heard yet");
        f.recv(ServerMsg::Controllers {
            controllers: vec![acme.clone()],
            paused: true,
            claims: vec![claim.clone()],
        });
        assert_eq!(f.s().controllers, std::slice::from_ref(&acme));
        assert_eq!(f.s().claims, std::slice::from_ref(&claim));
        assert!(f.s().paused);
        assert!(f.s().controllers_known);
        // Kept while offline; after the next login they count only once heard again.
        f.link.disconnected("gone".into());
        assert_eq!(f.s().controllers, [acme]);
        assert_eq!(f.s().claims, [claim]);
        assert!(f.s().paused);
        f.connect(vec![FEATURE_PROJECTS.into(), FEATURE_CONTROLLERS.into()]);
        assert!(!f.s().controllers_known);
        f.recv(ServerMsg::Controllers {
            controllers: vec![],
            paused: false,
            claims: Vec::new(),
        });
        assert!(f.s().controllers.is_empty());
        assert!(!f.s().paused);
        assert!(f.s().controllers_known);
    }

    #[test]
    fn controller_requests_go_only_to_helpers_with_controllers() {
        use vilicus_protocol::{Allowance, ControllerSettings, FEATURE_CONTROLLERS};
        let settings = ControllerSettings {
            project: None,
            on: true,
            folder: Some(r"C:\Root".into()),
            instructions: String::new(),
            codex_skip_permissions: false,
            provider: Default::default(),
            schedules: None,
            summary_time: String::new(),
        };
        let requests = |base: u64| {
            vec![
                ClientMsg::SetController {
                    settings: settings.clone(),
                    request: base,
                },
                ClientMsg::SetPaused {
                    paused: true,
                    request: base + 1,
                },
                ClientMsg::SummaryNow {
                    project: "Acme".into(),
                    request: base + 2,
                },
                ClientMsg::Allow {
                    what: Allowance::Start {
                        project: "Acme".into(),
                        task: "Fix".into(),
                    },
                    request: base + 3,
                },
            ]
        };
        let mut f = Fixture::new(vec![]);
        let too_old = Outcome::Failed(
            "The helper on Studio is too old for Claude sessions; update it".into(),
        );
        for (request, msg) in (1..).zip(requests(1)) {
            f.command(Command::Request { request, msg });
            assert_eq!(f.s().outcomes.get(&request), Some(&too_old), "{request}");
        }
        assert!(f.sent().is_empty(), "nothing reached the old helper");
        f.connect(vec![FEATURE_PROJECTS.into(), FEATURE_CONTROLLERS.into()]);
        let sent = requests(11);
        for (request, msg) in (11..).zip(sent.clone()) {
            f.command(Command::Request { request, msg });
        }
        assert_eq!(f.sent(), sent);
        f.recv(ServerMsg::Ok { request: 12 });
        assert_eq!(f.s().outcomes[&12], Outcome::Done);
    }

    #[test]
    fn request_outcomes_are_routed() {
        let mut f = Fixture::new(vec![]);
        f.recv(ServerMsg::Spawned {
            session: info(1, 100, 30),
            request: Some(1),
        });
        assert_eq!(f.s().outcomes[&1], Outcome::Spawned(id(1)));
        assert_eq!(f.s().spawned, Some(id(1)));
        f.recv(ServerMsg::Error {
            message: "no such project".into(),
            request: Some(2),
            direnv: false,
        });
        assert_eq!(
            f.s().outcomes[&2],
            Outcome::Failed("no such project".into())
        );
        assert_eq!(f.s().last_error, None);
        f.recv(ServerMsg::Error {
            message: "direnv failed".into(),
            request: Some(4),
            direnv: true,
        });
        assert_eq!(
            f.s().outcomes.remove(&4),
            Some(Outcome::DirenvFailed("direnv failed".into()))
        );
        f.recv(ServerMsg::Ok { request: 3 });
        assert_eq!(f.s().outcomes[&3], Outcome::Done);
        f.recv(ServerMsg::Error {
            message: "plain".into(),
            request: None,
            direnv: false,
        });
        assert_eq!(f.s().last_error.as_deref(), Some("plain"));
        assert_eq!(f.s().outcomes.len(), 3);
    }

    #[test]
    fn a_missing_folder_is_its_own_outcome() {
        let mut f = Fixture::new(vec![]);
        f.connect(vec![FEATURE_PROJECTS.into()]);
        f.command(Command::Request {
            request: 3,
            msg: ClientMsg::SetProject {
                description: None,
                name: "Acme".into(),
                previous_name: None,
                color: "#112233".into(),
                folder: r"C:\Work\New".into(),
                direnv: true,
                create_folder: false,
                request: Some(3),
            },
        });
        f.recv(ServerMsg::FolderMissing {
            request: 3,
            folder: r"C:\Work\New".into(),
        });
        assert_eq!(
            f.s().outcomes[&3],
            Outcome::FolderMissing(r"C:\Work\New".into())
        );
        // Answered: a dropped link doesn't turn it into "went offline".
        f.link.disconnected("refused".into());
        assert_eq!(
            f.s().outcomes[&3],
            Outcome::FolderMissing(r"C:\Work\New".into())
        );
    }

    #[test]
    fn the_client_announces_project_folders() {
        assert!(
            announced_features()
                .iter()
                .any(|f| f == vilicus_protocol::FEATURE_PROJECT_FOLDERS)
        );
    }

    #[test]
    fn requests_fail_while_offline_and_when_the_link_drops() {
        let mut f = Fixture::new(vec![]);
        let set_task = |request| Command::Request {
            request,
            msg: ClientMsg::SetTask {
                id: id(1),
                task: "t".into(),
                request: Some(request),
            },
        };
        f.command(set_task(1));
        assert_eq!(f.sent().len(), 1);
        assert!(f.s().outcomes.is_empty());
        f.link.disconnected("refused".into());
        assert_eq!(
            f.s().outcomes[&1],
            Outcome::Failed("Studio went offline before answering".into())
        );
        f.offline_command(set_task(2));
        assert_eq!(
            f.s().outcomes[&2],
            Outcome::Failed("Studio is offline".into())
        );
        // An answered request is no longer pending when the link drops.
        f.connect(vec![FEATURE_PROJECTS.into()]);
        f.command(set_task(3));
        f.recv(ServerMsg::Ok { request: 3 });
        f.link.disconnected("again".into());
        assert_eq!(f.s().outcomes[&3], Outcome::Done);
    }

    #[test]
    fn project_requests_fail_at_once_on_a_helper_without_projects() {
        let mut f = Fixture::new(vec![]);
        // Reconnected to an older helper between the app's frame and the send: it would
        // ignore the project and start a plain shell with the default environment.
        f.connect(vec![]);
        let spawn = |project: Option<&str>, task: Option<&str>, request| ClientMsg::Spawn {
            command: "claude".into(),
            cwd: None,
            cols: 100,
            rows: 30,
            project: project.map(Into::into),
            task: task.map(Into::into),
            claude: None,
            without_direnv: false,
            request: Some(request),
        };
        let refused = [
            spawn(Some("Acme"), Some("Fix"), 1),
            spawn(None, Some("Fix"), 2),
            ClientMsg::SetProject {
                description: None,
                name: "Acme".into(),
                previous_name: None,
                color: "#112233".into(),
                folder: r"C:\Work".into(),
                direnv: true,
                create_folder: false,
                request: Some(3),
            },
            ClientMsg::RemoveProject {
                name: "Acme".into(),
                request: Some(4),
            },
            ClientMsg::SetTask {
                id: id(1),
                task: "t".into(),
                request: Some(5),
            },
        ];
        let too_old =
            Outcome::Failed("The helper on Studio is too old for projects; update it".into());
        for (request, msg) in (1..).zip(refused) {
            let before = f.wakes.load(Ordering::SeqCst);
            f.command(Command::Request { request, msg });
            assert_eq!(f.s().outcomes.get(&request), Some(&too_old), "{request}");
            assert!(f.wakes.load(Ordering::SeqCst) > before, "no wake-up");
        }
        assert!(f.sent().is_empty(), "nothing reached the old helper");
        // Plain spawns still go out.
        f.command(Command::Request {
            request: 6,
            msg: spawn(None, None, 6),
        });
        f.command(Command::Spawn {
            command: String::new(),
            cwd: None,
            cols: 100,
            rows: 30,
        });
        assert_eq!(f.sent().len(), 2);
        // Answered already, so not pending: a dropped link doesn't overwrite the answer.
        f.link.disconnected("gone".into());
        assert_eq!(f.s().outcomes.get(&1), Some(&too_old));
    }

    #[test]
    fn logins_keep_the_helpers_build_without_negotiating_transfers() {
        let mut f = Fixture::new(vec![]);
        let helper = |build: &str| HelperBuild {
            build: Some(build.into()),
            published: true,
            arch: Some("arm64".into()),
            exe: Some(r"C:\vilicus\vilicus.exe".into()),
            failed: None,
        };
        let old = "20261125T110000Z-aaaaaaa";
        let new = "20261125T130000Z-bbbbbbb";
        assert!(
            !announced_features()
                .iter()
                .any(|f| f == vilicus_protocol::FEATURE_UPDATE)
        );
        f.connect_as(
            DesktopState::Active,
            vec![
                FEATURE_PROJECTS.into(),
                vilicus_protocol::FEATURE_UPDATE.into(),
            ],
            helper(old),
        );
        assert_eq!(f.s().helper, helper(old));
        let before = f.wakes.load(Ordering::SeqCst);
        f.link.disconnected("gone".into());
        assert!(f.wakes.load(Ordering::SeqCst) > before, "no wake-up");
        assert_eq!(f.s().helper, helper(old));

        f.connect_as(DesktopState::Active, vec![], helper(new));
        assert_eq!(f.s().helper, helper(new));

        // An answer nobody waits for changes nothing.
        f.link.on_message(
            ServerMsg::Update {
                status: vilicus_protocol::UpdateStatus::Go,
            },
            &f.out,
        );
        assert!(f.sent().is_empty());
    }

    fn config(address: &str, addresses: &[&str]) -> MachineConfig {
        MachineConfig {
            name: "Studio".into(),
            address: address.into(),
            addresses: addresses.iter().map(|a| a.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn the_address_that_worked_is_tried_first() {
        let c = config("a:1", &["b:1", "", "c:1", "a:1"]);
        assert_eq!(order(&c, None), ["a:1", "b:1", "c:1"]);
        assert_eq!(order(&c, Some("c:1")), ["c:1", "a:1", "b:1"]);
        // One that is no longer an address of the machine isn't tried at all.
        assert_eq!(order(&c, Some("z:1")), ["a:1", "b:1", "c:1"]);
        assert!(order(&config("", &[]), Some("a:1")).is_empty());
    }

    #[test]
    fn failures_name_their_addresses_in_the_order_tried() {
        let order = ["a:1", "b:1"];
        // One address: its reason as it is (as before addresses were tried in parallel).
        assert_eq!(failure(vec![(0, "refused".into())], &order[..1]), "refused");
        assert_eq!(
            failure(
                vec![
                    (2, "through Home: no route".into()),
                    (1, "refused".into()),
                    (0, "no answer".into())
                ],
                &order
            ),
            "a:1: no answer; b:1: refused; through Home: no route"
        );
    }

    fn network_info(key: Option<String>) -> NetworkInfo {
        NetworkInfo {
            machine_id: id(9),
            network_id: id(2),
            key,
            members: vec![],
            online: vec![id(9)],
        }
    }

    #[test]
    fn network_news_fills_the_state() {
        let mut f = Fixture::new(vec![]);
        f.login(about());
        // A member's connection tells the network without the key: not this computer's.
        f.link.on_message(
            ServerMsg::Network {
                info: network_info(None),
            },
            &f.out,
        );
        assert!(f.s().network.is_none());
        let key = Some("ab".repeat(32));
        f.recv(ServerMsg::Network {
            info: network_info(key.clone()),
        });
        assert!(f.s().network == Some(network_info(key)));

        let discover = ClientMsg::Discover { request: Some(4) };
        f.command(Command::Request {
            request: 4,
            msg: discover.clone(),
        });
        assert_eq!(f.sent(), [discover]);
        let found = vec![NearbyMachine {
            name: "laptop".into(),
            address: "10.0.0.2:7777".into(),
            tag: "0123456789abcdef".into(),
        }];
        f.recv(ServerMsg::Nearby {
            request: Some(4),
            machines: found.clone(),
        });
        assert_eq!(f.s().outcomes[&4], Outcome::Done);
        assert_eq!(f.s().nearby, Some(found));
        // Answered, so no longer pending.
        f.link.disconnected("gone".into());
        assert_eq!(f.s().outcomes[&4], Outcome::Done);
        f.login(about());

        let code = JoinProgress::Code {
            code: "123456".into(),
            to: "office".into(),
        };
        f.recv(ServerMsg::JoinProgress {
            progress: code.clone(),
        });
        assert_eq!(f.s().join, Some(code));
        let request = JoinRequestInfo {
            id: id(5),
            name: "laptop".into(),
            code: "654321".into(),
            rejoin: false,
        };
        f.recv(ServerMsg::JoinRequests {
            requests: vec![request.clone()],
        });
        assert_eq!(f.s().join_requests, [request]);
        f.recv(ServerMsg::JoinRequests { requests: vec![] });
        assert!(f.s().join_requests.is_empty());
    }

    #[test]
    fn a_login_says_who_answered_and_how() {
        let mut f = Fixture::new(vec![]);
        f.s().join = Some(JoinProgress::Code {
            code: "123456".into(),
            to: "office".into(),
        });
        f.s().join_requests = vec![JoinRequestInfo {
            id: id(5),
            name: "laptop".into(),
            code: "654321".into(),
            rejoin: false,
        }];
        f.s().network = Some(network_info(Some("ab".repeat(32))));
        f.login(About {
            via: Some("Home".into()),
            address: None,
            ..about()
        });
        {
            let s = f.s();
            assert_eq!(s.machine_id, Some(id(9)));
            assert_eq!(s.via.as_deref(), Some("Home"));
            // The helper tells them again if they still are.
            assert_eq!(s.join, None);
            assert!(s.join_requests.is_empty());
            assert!(s.network.is_some());
        }
        // Offline: no longer relayed; who it was is kept.
        f.link.disconnected("gone".into());
        assert_eq!(f.s().via, None);
        assert_eq!(f.s().machine_id, Some(id(9)));
        assert!(f.s().network.is_some());

        // A direct login records the address that worked; a relayed one keeps it.
        f.login(about());
        assert_eq!(f.s().last_address.as_deref(), Some("studio:7777"));
        let ended = JoinProgress::Ended {
            reason: "denied".into(),
        };
        f.s().join = Some(ended.clone());
        f.login(About {
            via: Some("Home".into()),
            address: None,
            ..about()
        });
        assert_eq!(f.s().last_address.as_deref(), Some("studio:7777"));
        assert_eq!(f.s().join, Some(ended), "a finished ask stays");

        // A helper without the network: nothing of it stays.
        f.login(About {
            features: vec![FEATURE_PROJECTS.into()],
            machine_id: None,
            ..about()
        });
        assert_eq!(f.s().machine_id, None);
        assert!(f.s().network.is_none());
        assert!(!f.s().supports_network());
    }

    #[test]
    fn network_requests_fail_at_once_on_a_helper_without_the_network() {
        let mut f = Fixture::new(vec![]);
        let too_old = "The helper on Studio is too old for the network; update it";
        let refused = [
            ClientMsg::Discover { request: Some(1) },
            ClientMsg::AskToJoin {
                address: "10.0.0.2:7777".into(),
                request: Some(2),
            },
            ClientMsg::ApproveJoin {
                id: id(5),
                request: Some(3),
            },
            ClientMsg::DenyJoin {
                id: id(5),
                request: Some(4),
            },
            ClientMsg::RenameMachine {
                id: id(5),
                name: "office".into(),
                request: Some(5),
            },
            ClientMsg::ResetNetwork { request: Some(6) },
        ];
        for (request, msg) in (1..).zip(refused) {
            let before = f.wakes.load(Ordering::SeqCst);
            f.command(Command::Request { request, msg });
            assert_eq!(
                f.s().outcomes.get(&request),
                Some(&Outcome::Failed(too_old.into())),
                "{request}"
            );
            assert!(f.wakes.load(Ordering::SeqCst) > before, "no wake-up");
        }
        for msg in [ClientMsg::ConfirmJoin, ClientMsg::CancelJoin] {
            f.s().last_error = None;
            f.command(Command::Network(msg));
            assert_eq!(f.s().last_error.as_deref(), Some(too_old));
        }
        assert!(f.sent().is_empty(), "nothing reached the old helper");

        // With the network they go out; without a connection they fail.
        f.login(about());
        f.command(Command::Network(ClientMsg::ConfirmJoin));
        f.command(Command::Request {
            request: 7,
            msg: ClientMsg::ResetNetwork { request: Some(7) },
        });
        assert_eq!(
            f.sent(),
            [
                ClientMsg::ConfirmJoin,
                ClientMsg::ResetNetwork { request: Some(7) }
            ]
        );
        f.link.disconnected("gone".into());
        assert_eq!(
            f.s().outcomes[&7],
            Outcome::Failed("Studio went offline before answering".into())
        );
        f.s().last_error = None;
        f.offline_command(Command::Network(ClientMsg::CancelJoin));
        assert_eq!(f.s().last_error.as_deref(), Some("Studio is offline"));
    }

    type Pipe = WebSocketStream<tokio::io::DuplexStream>;

    #[tokio::test(start_paused = true)]
    async fn an_idle_connection_pings_without_waking_the_ui_and_drops_a_silent_peer() {
        use tokio_tungstenite::tungstenite::protocol::Role;
        let (a, b) = tokio::io::duplex(4096);
        let ws = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
        let mut peer = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
        let mut f = Fixture::new(vec![]);
        let (_ui, commands) = mpsc::unbounded_channel();
        f.link.commands = commands;
        let wakes = f.wakes.clone();
        let initial = wakes.load(Ordering::SeqCst);
        let mut task = tokio::spawn(async move {
            let reason = f.link.online(Conn { ws, secure: None }).await.unwrap();
            f.link.disconnected(reason);
            f.s().conn.clone()
        });
        for round in 1..=4 {
            let before = Instant::now();
            let ping = timeout(PING_AFTER + Duration::from_millis(1), peer.next())
                .await
                .expect("client sends an idle ping")
                .unwrap()
                .unwrap();
            assert!(matches!(ping, Message::Ping(_)));
            assert!(before.elapsed() >= PING_AFTER);
            assert_eq!(wakes.load(Ordering::SeqCst), initial);
            if round < 4 {
                peer.flush().await.unwrap(); // Send the automatic pong.
            }
        }
        // Leave the last ping unanswered. Check both sides of the production timeout.
        let tick = Duration::from_millis(1);
        assert!(timeout(PING_TIMEOUT - tick, &mut task).await.is_err());
        let state = timeout(2 * tick, task).await.unwrap().unwrap();
        assert!(
            matches!(state, ConnState::Offline { reason } if reason == "no answer from the helper")
        );
    }

    /// Both ends of a member connection over an in-memory pipe, after the handshake: the
    /// window's end and its halves, then the helper's.
    async fn secure_pair() -> ((Pipe, Sealer, Opener), (Pipe, Sealer, Opener)) {
        use tokio_tungstenite::tungstenite::protocol::Role;
        let (window, helper) = tokio::io::duplex(1 << 20);
        let mut window = WebSocketStream::from_raw_socket(window, Role::Client, None).await;
        let mut helper = WebSocketStream::from_raw_socket(helper, Role::Server, None).await;
        let key = NetworkKey::generate();
        let (initiated, responded) =
            tokio::join!(initiate(&mut window, Mode::Member(&key)), async {
                let Some(Ok(Message::Binary(first))) = helper.next().await else {
                    panic!("no first frame");
                };
                vilicus_secure::respond(&mut helper, &first, Mode::Member(&key)).await
            });
        let (ws, wo) = initiated.unwrap().into_halves();
        let (hs, ho) = responded.unwrap().into_halves();
        ((window, ws, wo), (helper, hs, ho))
    }

    #[tokio::test]
    async fn the_writer_seals_texts_and_leaves_pings_plain() {
        let ((window, sealer, _), (mut helper, _, mut opener)) = secure_pair().await;
        let (sink, _stream) = window.split();
        let (out, queue) = mpsc::unbounded_channel();
        // More than one frame's worth.
        let long = ClientMsg::Spawn {
            command: "x".repeat(100_000),
            cwd: None,
            cols: 100,
            rows: 30,
            project: None,
            task: None,
            claude: None,
            without_direnv: false,
            request: None,
        };
        send(&out, ClientMsg::List);
        out.send(Message::Ping(Default::default())).unwrap();
        send(&out, long.clone());
        drop(out);
        assert_eq!(write(sink, queue, Some(sealer)).await, "connection closed");

        let (mut texts, mut pings, mut frames) = (Vec::new(), 0, 0);
        while texts.len() < 2 {
            match helper.next().await {
                Some(Ok(Message::Binary(frame))) => {
                    frames += 1;
                    if let Some(text) = opener.open(&frame).unwrap() {
                        texts.push(ClientMsg::from_json(&text).unwrap());
                    }
                }
                Some(Ok(Message::Ping(_))) => {
                    assert_eq!(texts.len(), 1, "the ping went out of order");
                    pings += 1;
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(texts, [ClientMsg::List, long]);
        assert_eq!(pings, 1);
        assert!(frames >= 3, "{frames} frames");
    }

    #[tokio::test]
    async fn sealed_frames_open_and_others_end_the_connection() {
        let ((_window, _, mut opener), (_helper, mut sealer, _)) = secure_pair().await;
        let mut f = Fixture::new(vec![]);
        let list = ServerMsg::Sessions {
            sessions: vec![info(1, 100, 30)],
        };
        for frame in sealer.seal(&list.to_json()).unwrap() {
            let flow = f.link.on_frame(Some(Ok(frame)), Some(&mut opener), &f.out);
            assert_eq!(flow, ControlFlow::Continue(()));
        }
        assert_eq!(f.ids(), [id(1)]);
        let ping = Message::Ping(Default::default());
        let flow = f.link.on_frame(Some(Ok(ping)), Some(&mut opener), &f.out);
        assert_eq!(flow, ControlFlow::Continue(()));

        // An unsealed message on a secure connection is never taken.
        let plain = Message::text(ServerMsg::Sessions { sessions: vec![] }.to_json());
        let flow = f.link.on_frame(Some(Ok(plain)), Some(&mut opener), &f.out);
        assert!(matches!(flow, ControlFlow::Break(_)), "{flow:?}");
        assert_eq!(f.ids(), [id(1)]);
        // Nor is a frame that doesn't open.
        let garbled = Message::Binary(vec![7; 40].into());
        match f
            .link
            .on_frame(Some(Ok(garbled)), Some(&mut opener), &f.out)
        {
            ControlFlow::Break(reason) => assert!(reason.contains("decrypt"), "{reason}"),
            flow => panic!("{flow:?}"),
        }
        // On a plain connection a Binary frame is ignored, as it always was.
        let binary = Message::Binary(vec![7; 40].into());
        let flow = f.link.on_frame(Some(Ok(binary)), None, &f.out);
        assert_eq!(flow, ControlFlow::Continue(()));
    }
}
