//! WebSocket server: authenticates clients, then relays between them and the hub's sessions.
//!
//! A connection whose first message is Text is a token login, as it always was. One whose
//! first message is Binary, on a machine with a network, is a secure connection: a Noise
//! handshake (`vilicus_secure`), then every message sealed into Binary frames both ways. Its
//! first sealed message tells a window (`auth`) from another member's background part
//! (`hello`), whose connection becomes a link (see `links`).
//!
//! A connection from this computer whose first message is a Text `relay` with the token asks
//! to be relayed to another member (see `relay`). A stream relayed to this machine by another
//! member is served here like an accepted connection (the handler is generic over its
//! transport), from a relayed peer: never this computer, so only a secure login gets in.

use std::{
    collections::HashMap,
    fmt, io,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use futures_util::{
    Sink, SinkExt, Stream, StreamExt,
    stream::{SplitSink, SplitStream},
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{
        broadcast::{self, error::RecvError},
        mpsc, watch,
    },
    task::{JoinHandle, spawn_blocking},
    time::{Instant, sleep, sleep_until, timeout, timeout_at},
};
use tokio_tungstenite::{
    WebSocketStream, accept_async_with_config,
    tungstenite::{self, Message, protocol::WebSocketConfig},
};
use uuid::Uuid;
use vilicus_protocol::{
    AgentProvider, ClaudeRole, ClaudeSpawn, ClientMsg, ControllerClaim, ControllerInfo,
    DesktopState, FEATURE_CODEX_CONTROLLERS, FEATURE_CODEX_SESSIONS, FEATURE_CONTROLLERS,
    FEATURE_NETWORK, FEATURE_PROJECT_FOLDERS, FEATURE_PROJECTS, FeedAuthor, FeedEntry,
    JoinProgress, JoinRequestInfo, PROTOCOL_VERSION, PeerMsg, ProjectInfo, RequestId, ServerMsg,
    SessionInfo,
};
use vilicus_secure::{Mode, NetworkKey, Opener, Sealer, SecureError, mode_byte, respond};

use crate::{
    hub::{DirenvFailed, Hub, Refused, SpawnRequest},
    join,
    link::HostLink,
    links::{self, Inbound},
    projects::{MissingFolder, SetError},
    relay::{self, RelayedWs, StreamEnd},
    session::{Attachment, StreamItem},
    update::{self, Announced},
};

/// From accepting the connection to a valid `auth`.
const AUTH_DEADLINE: Duration = Duration::from_secs(10);
/// The most connections from this computer that may be logging in at once: its windows, their
/// `vilicus mcp` servers and the web gateway, all coming back together after a restart.
const LOCAL_LOGINS: usize = 256;
/// The most connections from other computers that may be logging in at once. Each may make this
/// machine set aside `MAX_MESSAGE` bytes with one frame header, until `AUTH_DEADLINE`.
const REMOTE_LOGINS: usize = 128;
/// The most of `REMOTE_LOGINS` one address may hold.
const REMOTE_LOGINS_PER_IP: usize = 32;
/// At most one log line per this long about connections refused for these limits.
const LOG_FULL_EVERY: Duration = Duration::from_secs(60);
/// Messages waiting to be written to one client. When it is full, that client's viewers
/// stop reading their sessions' streams and, once too far behind, get a fresh snapshot.
const QUEUE_CAPACITY: usize = 256;
/// The shortest time between two snapshots for the same viewer.
const RESYNC_GAP: Duration = Duration::from_millis(500);
/// How long a closing connection waits for the client's part of the close handshake.
const CLOSE_GRACE: Duration = Duration::from_secs(2);
/// The largest message (and frame) a client may send; a larger one ends its connection. A
/// paste is one `input` message, so this allows pastes of about 3 MiB (base64 in JSON).
const MAX_MESSAGE: usize = 4 * 1024 * 1024;
/// What a member tells a token login from another computer.
const IN_A_NETWORK: &str = "this machine is in a network: connect with the network key";
/// The first byte of a secure connection's first frame: the member handshake...
const MODE_MEMBER: u8 = 1;
/// ...or the join handshake.
const MODE_JOIN: u8 = 2;
/// What a relayed connection is told when it doesn't log in with the network key.
const RELAYED_NEEDS_KEY: &str = "a relayed connection needs the network key";
/// Why a `relay` from another computer is refused.
const RELAY_LOCAL_ONLY: &str = "only this machine's own windows can ask it to relay";

pub(crate) type Ws = WebSocketStream<TcpStream>;

/// What a connection runs over: a WebSocket on an accepted TCP connection, or a stream another
/// member relays to this machine (`relay::RelayedWs`).
pub(crate) trait Transport:
    Stream<Item = Result<Message, tungstenite::Error>>
    + Sink<Message, Error = tungstenite::Error>
    + Unpin
    + Send
    + 'static
{
    /// The TCP WebSocket, if it is one: links and joins never come relayed.
    fn into_socket(self) -> Result<Ws, Self>
    where
        Self: Sized;
}

impl Transport for Ws {
    fn into_socket(self) -> Result<Ws, Self> {
        Ok(self)
    }
}

/// Where a connection comes from, for the log.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Peer {
    /// A TCP connection from this address.
    Socket(SocketAddr),
    /// Stream `stream` relayed to this machine by member `via` (over the link with it).
    Relayed { via: Uuid, stream: u64 },
}

impl fmt::Display for Peer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Peer::Socket(addr) => write!(f, "{addr}"),
            Peer::Relayed { via, stream } => write!(f, "stream {stream} relayed by {via}"),
        }
    }
}

/// Who a connection is, as the rules see it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Origin {
    pub peer: Peer,
    /// See `is_this_computer`; never for a relayed connection.
    pub this_computer: bool,
}

impl Origin {
    fn relayed(&self) -> bool {
        matches!(self.peer, Peer::Relayed { .. })
    }
}

/// How often `listen` tries again while the address is missing or taken.
pub const LISTEN_RETRY: Duration = Duration::from_secs(5);
/// How often `listen` reports that it is still waiting.
pub const LISTEN_REPORT_EVERY: Duration = Duration::from_secs(5 * 60);

/// Listens on `addr`. While the address doesn't exist yet (a VPN address before the VPN is up,
/// e.g. right after logon) or is taken (another program, a helper that is still exiting), tries
/// again every `retry`, calling `report` with the error the first time and then at most once
/// per `report_every`. Other errors are returned.
pub async fn listen(
    addr: SocketAddr,
    retry: Duration,
    report_every: Duration,
    mut report: impl FnMut(&io::Error),
) -> io::Result<TcpListener> {
    let mut reported: Option<Instant> = None;
    loop {
        match TcpListener::bind(addr).await {
            Ok(listener) => return Ok(listener),
            Err(e) if worth_waiting(&e) => {
                let now = Instant::now();
                if reported.is_none_or(|at| now.duration_since(at) >= report_every) {
                    report(&e);
                    reported = Some(now);
                }
                sleep(retry).await;
            }
            Err(e) => return Err(e),
        }
    }
}

fn worth_waiting(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::AddrNotAvailable | io::ErrorKind::AddrInUse
    )
}

/// The connections accepted that have not logged in yet: at most `LOCAL_LOGINS` from this
/// computer and, apart from those, `REMOTE_LOGINS` from others, `REMOTE_LOGINS_PER_IP` from one
/// address. So strangers can't use up this machine's memory, nor lock out its own windows.
/// Relayed connections don't count: they come over a member's link, which has its own limits.
#[derive(Default)]
struct Logins(Mutex<LoginCounts>);

#[derive(Default)]
struct LoginCounts {
    local: usize,
    remote: HashMap<IpAddr, usize>,
    /// When a refusal was last logged.
    logged: Option<Instant>,
}

impl Logins {
    /// A place for a connection from `peer` (`this_computer`: see `is_this_computer`), given
    /// back when dropped; `None` if there is none left for it.
    fn enter(self: &Arc<Self>, peer: IpAddr, this_computer: bool) -> Option<LoginPlace> {
        let mut counts = self.0.lock().unwrap();
        let remote = (!this_computer).then(|| peer.to_canonical());
        let room = match &remote {
            None => counts.local < LOCAL_LOGINS,
            Some(ip) => {
                counts.remote.values().sum::<usize>() < REMOTE_LOGINS
                    && counts.remote.get(ip).copied().unwrap_or(0) < REMOTE_LOGINS_PER_IP
            }
        };
        if !room {
            let now = Instant::now();
            if (counts.logged).is_none_or(|at| now.duration_since(at) >= LOG_FULL_EVERY) {
                counts.logged = Some(now);
                crate::log::line(format!(
                    "{peer}: too many connections are logging in; closing this one (more are \
                     logged at most every {} s)",
                    LOG_FULL_EVERY.as_secs()
                ));
            }
            return None;
        }
        match remote {
            None => counts.local += 1,
            Some(ip) => *counts.remote.entry(ip).or_default() += 1,
        }
        Some(LoginPlace {
            logins: Arc::clone(self),
            remote,
        })
    }
}

/// One connection's place among those logging in (see `Logins`).
struct LoginPlace {
    logins: Arc<Logins>,
    /// The other computer it comes from; `None` for this one.
    remote: Option<IpAddr>,
}

impl Drop for LoginPlace {
    fn drop(&mut self) {
        let mut counts = self.logins.0.lock().unwrap();
        match self.remote {
            None => counts.local -= 1,
            Some(ip) => {
                if let Some(n) = counts.remote.get_mut(&ip) {
                    *n -= 1;
                    if *n == 0 {
                        counts.remote.remove(&ip);
                    }
                }
            }
        }
    }
}

/// Accepts clients until the task is dropped. A failed connection never stops the server; one
/// too many that hasn't logged in is closed at once (see `Logins`).
pub async fn serve(listener: TcpListener, hub: Arc<Hub>) -> anyhow::Result<()> {
    let logins = Arc::new(Logins::default());
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                let local = stream.local_addr().ok().map(|a| a.ip());
                let this_computer = is_this_computer(peer.ip(), local);
                if let Some(place) = logins.enter(peer.ip(), this_computer) {
                    tokio::spawn(connection(stream, peer, this_computer, place, hub.clone()));
                }
            }
            Err(e) => {
                // Usually one connection failing before it was accepted; a pause keeps a
                // lasting failure (e.g. no sockets left) from spinning.
                crate::log::line(format!("accepting a connection failed: {e}"));
                sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

async fn connection(
    stream: TcpStream,
    peer: SocketAddr,
    this_computer: bool,
    place: LoginPlace,
    hub: Arc<Hub>,
) {
    // Subscribed before anything else, so `disconnect_all` reaches unauthenticated clients too.
    let mut stop = hub.on_disconnect();
    crate::log::line(format!("{peer} connected"));
    // Output goes out in small frames; Nagle's algorithm would hold one back until the client
    // acknowledges the previous one, which it may delay by up to ~200 ms.
    if let Err(e) = stream.set_nodelay(true) {
        crate::log::line(format!("{peer}: can't disable Nagle's algorithm: {e}"));
    }
    let origin = Origin {
        peer: Peer::Socket(peer),
        this_computer,
    };
    let deadline = Instant::now() + AUTH_DEADLINE;
    let ws = tokio::select! {
        ws = accept(stream, peer, deadline) => ws,
        _ = stop.recv() => None,
    };
    if let Some(ws) = ws {
        serve_connection(ws, origin, Some(place), &hub, deadline, &mut stop).await;
    }
    crate::log::line(format!("{peer} disconnected"));
}

/// Serves stream `end`, which another member relays to this machine (see `relay`), like an
/// accepted connection: from a relayed peer, never this computer.
pub(crate) async fn serve_relayed(hub: Arc<Hub>, end: StreamEnd) {
    // Subscribed before anything else, so `disconnect_all` reaches unauthenticated clients too.
    let mut stop = hub.on_disconnect();
    let origin = Origin {
        peer: Peer::Relayed {
            via: end.link_peer(),
            stream: end.id(),
        },
        this_computer: false,
    };
    let peer = origin.peer;
    crate::log::line(format!("{peer} connected"));
    let deadline = Instant::now() + AUTH_DEADLINE;
    serve_connection(RelayedWs::new(end), origin, None, &hub, deadline, &mut stop).await;
    crate::log::line(format!("{peer} disconnected"));
}

/// Serves a connection from `origin` until either side ends it or `stop` fires: a valid login
/// before `deadline`, then whatever the connection turned out to be. `place` is given back as
/// soon as the login is over.
async fn serve_connection<S: Transport>(
    ws: S,
    origin: Origin,
    place: Option<LoginPlace>,
    hub: &Arc<Hub>,
    deadline: Instant,
    stop: &mut broadcast::Receiver<()>,
) {
    let login = tokio::select! {
        login = authenticate(ws, origin, hub, deadline) => login,
        _ = stop.recv() => return,
    };
    drop(place);
    match login {
        Some(Login::Client(authed)) => run(authed, origin, hub, stop).await,
        Some(Login::Peer(inbound, from)) => links::serve_inbound(hub, inbound, from, stop).await,
        Some(Login::Joiner(joiner, from)) => join::serve(hub, joiner, from, stop).await,
        Some(Login::Relay(ws, to)) => relay::serve_window(hub, ws, to, origin.peer, stop).await,
        None => {}
    }
}

/// What a connection turned out to be once logged in.
enum Login<S> {
    /// A window (or another client): served by `run`.
    Client(Authed<S>),
    /// Another member's background part, from this address: served as a link (see `links`).
    Peer(Inbound, SocketAddr),
    /// A machine asking to join, from this address: served as a join request (see `join`).
    Joiner(join::Joiner, SocketAddr),
    /// This computer's window asking to be relayed to this member (see `relay`).
    Relay(S, Uuid),
}

/// An authenticated client: its connection, the features it announced, how its messages
/// travel, and the network key it came with (a secure connection).
struct Authed<S> {
    ws: S,
    features: Vec<String>,
    writer: Writer,
    reader: Reader,
    key: Option<NetworkKey>,
}

/// The sending half of a connection's codec: turns a `ServerMsg` into the frames that carry it.
enum Writer {
    /// One Text frame of JSON (token logins).
    Plain,
    /// Sealed Binary frames (connections with the network key).
    Secure(Sealer),
}

impl Writer {
    /// The frames for `msg`, to be sent in order before anything else is sealed.
    fn frames(&mut self, msg: &ServerMsg) -> Result<Vec<Message>, SecureError> {
        match self {
            Writer::Plain => Ok(vec![text(msg)]),
            Writer::Secure(sealer) => sealer.seal(&msg.to_json()),
        }
    }

    fn is_secure(&self) -> bool {
        matches!(self, Writer::Secure(_))
    }
}

/// The receiving half of a connection's codec: turns a frame from the client into a request.
enum Reader {
    Plain,
    Secure(Opener),
}

impl Reader {
    /// What `frame` (any but Close) comes to: `Ok(None)` is nothing to act on (a ping, or a
    /// part of a longer sealed message); `Ok(Some(Err(message)))` is answered with that error
    /// and the connection goes on; `Err` is a secure frame refused: the connection closes.
    fn read(&mut self, frame: Message) -> Result<Option<Result<ClientMsg, String>>, SecureError> {
        Ok(match self {
            Reader::Plain => match frame {
                Message::Text(text) => Some(parse(text.as_str())),
                Message::Binary(_) => Some(Err("expected a text message".to_owned())),
                // Pings are answered by tungstenite.
                _ => None,
            },
            Reader::Secure(opener) => open(opener, frame)?.map(|text| parse(&text)),
        })
    }
}

fn parse(text: &str) -> Result<ClientMsg, String> {
    ClientMsg::from_json(text).map_err(|e| format!("invalid message: {e}"))
}

/// Opens a frame of a secure connection: `Some(text)` once a whole message is in. A Text frame,
/// a frame that doesn't open, or a message over `MAX_MESSAGE` is an error, after which the
/// connection must close.
fn open(opener: &mut Opener, frame: Message) -> Result<Option<String>, SecureError> {
    let text = match frame {
        Message::Binary(frame) => opener.open(&frame)?,
        Message::Text(_) => return Err(SecureError::Protocol("a Text frame".to_owned())),
        // Pings are answered by tungstenite.
        _ => return Ok(None),
    };
    // A secure connection carries up to 16 MiB (snapshots, the other way); a client may send
    // no more than on a plain connection.
    match text {
        Some(text) if text.len() > MAX_MESSAGE => Err(SecureError::TooLarge),
        text => Ok(text),
    }
}

fn log_refused(peer: impl fmt::Display, e: &SecureError) {
    // `SecureError` never carries key material.
    crate::log::line(format!("{peer}: secure frame refused ({e}); closing"));
}

/// Whether the peer at `peer` is this computer: a loopback address, or the very address the
/// connection reached (`local`; a window connecting to a specific `listen` address, such as the
/// VPN address, comes from it). Another computer can't complete a TCP handshake from one of
/// this computer's addresses.
fn is_this_computer(peer: IpAddr, local: Option<IpAddr>) -> bool {
    let peer = peer.to_canonical();
    peer.is_loopback() || local.is_some_and(|local| local.to_canonical() == peer)
}

/// Whether a token login is taken: from this computer always; from another computer only by a
/// machine that never had other members (`alone` and not `was_member`), as before the network.
/// A machine with other members takes its token only from this computer (other computers come
/// with the network key), and so does one that had them and left with a Reset: a lost laptop
/// holding its token must not get back in.
fn allows_token(this_computer: bool, alone: bool, was_member: bool) -> bool {
    this_computer || (alone && !was_member)
}

/// Whether a connection gets the network key in `network`: only this machine's own windows,
/// which log in with the token from this computer. A window with the key has it already, and
/// a relayed connection must never look local.
fn gets_key(this_computer: bool, secure: bool) -> bool {
    this_computer && !secure
}

/// Why a login is refused: what the client is told and what the log says (never a token).
struct Refusal {
    reason: String,
    log: String,
}

impl Refusal {
    /// A refusal logged as a failed authentication.
    fn failed(peer: impl fmt::Display, reason: String) -> Refusal {
        Refusal {
            log: format!("{peer} failed to authenticate: {reason}"),
            reason,
        }
    }
}

fn unsupported(protocol: u32) -> String {
    format!(
        "protocol version {protocol} is not supported; \
         this helper speaks version {PROTOCOL_VERSION}"
    )
}

/// Checks a token login from `peer` (`this_computer`: see `is_this_computer`). The token comes
/// first, so a stranger without it learns nothing about the network.
fn check_token(
    hub: &Hub,
    peer: impl fmt::Display,
    this_computer: bool,
    token: &str,
    protocol: u32,
) -> Result<(), Refusal> {
    if !hub.token_matches(token) {
        return Err(Refusal::failed(peer, "invalid token".to_owned()));
    }
    if !allows_token(this_computer, hub.is_alone(), hub.was_member()) {
        return Err(Refusal {
            reason: IN_A_NETWORK.to_owned(),
            log: format!("refused a token login from {peer}: in a network"),
        });
    }
    if protocol != PROTOCOL_VERSION {
        return Err(Refusal::failed(peer, unsupported(protocol)));
    }
    Ok(())
}

/// Why a `relay` is refused: a wrong token (checked first, as for a login, so a stranger
/// learns nothing more), or a connection from another computer (see `is_this_computer`).
fn check_relay(hub: &Hub, origin: Origin, token: &str) -> Result<(), Refusal> {
    let peer = origin.peer;
    if !hub.token_matches(token) {
        return Err(Refusal {
            reason: "invalid token".to_owned(),
            log: format!("refused to relay {peer}: invalid token"),
        });
    }
    if !origin.this_computer {
        return Err(Refusal {
            reason: RELAY_LOCAL_ONLY.to_owned(),
            log: format!("refused to relay {peer}: another computer"),
        });
    }
    Ok(())
}

/// The WebSocket handshake of an accepted connection, before `deadline`.
async fn accept(stream: TcpStream, peer: SocketAddr, deadline: Instant) -> Option<Ws> {
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE));
    match timeout_at(deadline, accept_async_with_config(stream, Some(config))).await {
        Ok(Ok(ws)) => Some(ws),
        Ok(Err(e)) => {
            crate::log::line(format!("{peer} failed the WebSocket handshake: {e}"));
            None
        }
        Err(_) => {
            crate::log::line(format!(
                "{peer} sent no auth within {} s",
                AUTH_DEADLINE.as_secs()
            ));
            None
        }
    }
}

/// A valid login before `deadline`: a token `auth` as the first message, or (with a network)
/// the secure handshake and then an encrypted `auth` (a window) or `hello` (another member's
/// background part); or, from this computer, a `relay` with the token. A relayed connection
/// gets in only the secure way.
async fn authenticate<S: Transport>(
    mut ws: S,
    origin: Origin,
    hub: &Hub,
    deadline: Instant,
) -> Option<Login<S>> {
    let peer = origin.peer;
    let first = loop {
        match timeout_at(deadline, ws.next()).await {
            Err(_) => {
                crate::log::line(format!(
                    "{peer} sent no auth within {} s",
                    AUTH_DEADLINE.as_secs()
                ));
                close(ws, Vec::new()).await;
                return None;
            }
            // Gone before authenticating.
            Ok(None | Some(Err(_) | Ok(Message::Close(_)))) => return None,
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => {}
            Ok(Some(Ok(msg))) => break msg,
        }
    };
    // Without a network, or without a mode, a Binary first frame is refused as it always was.
    if let Message::Binary(frame) = &first
        && let Some(mode) = mode_byte(frame)
        && let Some(key) = hub.network_key()
    {
        return secure_login(ws, origin, frame, mode, &key, hub, deadline).await;
    }
    if origin.relayed() {
        // Never this computer, and a token means nothing coming through another machine.
        refuse(ws, Refusal::failed(peer, RELAYED_NEEDS_KEY.to_owned())).await;
        return None;
    }
    let request = match &first {
        Message::Text(text) => ClientMsg::from_json(text.as_str()).ok(),
        _ => None,
    };
    if let Some(ClientMsg::Relay { to, token }) = request {
        return match check_relay(hub, origin, &token) {
            Ok(()) => Some(Login::Relay(ws, to)),
            Err(refusal) => {
                crate::log::line(refusal.log);
                let last = text(&ServerMsg::RelayFailed {
                    reason: refusal.reason,
                });
                close(ws, vec![last]).await;
                None
            }
        };
    }
    token_login(ws, origin, hub, request)
        .await
        .map(Login::Client)
}

/// Answers `auth_failed` with the refusal's reason (logging why) and closes.
async fn refuse<S: Transport>(ws: S, refusal: Refusal) {
    crate::log::line(refusal.log);
    let last = text(&ServerMsg::AuthFailed {
        reason: refusal.reason,
    });
    close(ws, vec![last]).await;
}

/// A token login: `request` (the first message, if it was a Text one) must be an `auth` with
/// the token, from this computer if the machine has other members.
async fn token_login<S: Transport>(
    ws: S,
    origin: Origin,
    hub: &Hub,
    request: Option<ClientMsg>,
) -> Option<Authed<S>> {
    let peer = origin.peer;
    let refusal = match request {
        Some(ClientMsg::Auth {
            token,
            protocol,
            client,
            features,
        }) => match check_token(hub, peer, origin.this_computer, &token, protocol) {
            Ok(()) => {
                crate::log::line(format!("{peer} authenticated ({client})"));
                return Some(Authed {
                    ws,
                    features,
                    writer: Writer::Plain,
                    reader: Reader::Plain,
                    key: None,
                });
            }
            Err(refusal) => refusal,
        },
        _ => Refusal::failed(peer, "the first message must be auth".to_owned()),
    };
    refuse(ws, refusal).await;
    None
}

/// What a secure connection is, by its first sealed message.
enum SecureFirst {
    /// A window's `auth`.
    Window {
        protocol: u32,
        client: String,
        features: Vec<String>,
    },
    /// Another member's background part: its `hello` (a link).
    Peer(links::Hello),
    /// A machine asking to join: its `join`.
    Join(join::Hello),
}

impl SecureFirst {
    /// What `text` (the first message opened) asks for; `None` for anything else. A join
    /// connection (`joining`: no key, so anyone's) is only ever a `join`, and a member
    /// connection never is.
    fn of(text: &str, joining: bool) -> Option<SecureFirst> {
        if joining {
            return match PeerMsg::from_json(text) {
                Ok(PeerMsg::Join {
                    machine_id,
                    name,
                    arch,
                    addresses,
                    rev,
                }) => Some(SecureFirst::Join(join::Hello {
                    machine_id,
                    name,
                    arch,
                    addresses,
                    rev,
                })),
                _ => None,
            };
        }
        if let Ok(ClientMsg::Auth {
            protocol,
            client,
            features,
            // The key is the credential: a token here means nothing.
            token: _,
        }) = ClientMsg::from_json(text)
        {
            return Some(SecureFirst::Window {
                protocol,
                client,
                features,
            });
        }
        match PeerMsg::from_json(text) {
            Ok(PeerMsg::Hello {
                machine_id,
                network_id,
                members,
            }) => Some(SecureFirst::Peer(links::Hello {
                machine_id,
                network_id,
                members,
            })),
            _ => None,
        }
    }
}

/// A secure connection after its first message: both halves, the code (a join's; empty for
/// members) and what that message was.
struct SecureOpened<S> {
    ws: S,
    sealer: Sealer,
    opener: Opener,
    code: String,
    first: SecureFirst,
}

/// The handshake that `first` (the Binary first frame, asking for `mode`) starts, then the
/// first sealed message, opened and told apart, all before `deadline`. `None` once the
/// connection is closed: a mode not served, a failed handshake, a frame that doesn't open, a
/// first message that doesn't fit the mode (`auth` or `hello` for members, `join` for a join),
/// or the deadline.
async fn secure_open<S: Transport>(
    mut ws: S,
    peer: Peer,
    first: &[u8],
    mode: u8,
    key: &NetworkKey,
    deadline: Instant,
) -> Option<SecureOpened<S>> {
    let no_auth_in_time = || {
        crate::log::line(format!(
            "{peer} sent no auth within {} s",
            AUTH_DEADLINE.as_secs()
        ))
    };
    let (handshake, joining) = match mode {
        MODE_MEMBER => (Mode::Member(key), false),
        MODE_JOIN => (Mode::Join, true),
        _ => {
            close(ws, Vec::new()).await;
            return None;
        }
    };
    // A join's handshake waits on the asking machine twice (its commitment, then its
    // reveal): the deadline bounds it.
    let mut session = match timeout_at(deadline, respond(&mut ws, first, handshake)).await {
        Ok(Ok(session)) => session,
        Ok(Err(e)) => {
            // Usually another network's key; `SecureError` never carries key material.
            crate::log::line(format!("{peer} failed the secure handshake: {e}"));
            close(ws, Vec::new()).await;
            return None;
        }
        Err(_) => {
            no_auth_in_time();
            close(ws, Vec::new()).await;
            return None;
        }
    };
    let code = std::mem::take(&mut session.code);
    let (sealer, mut opener) = session.into_halves();
    // The handshake's first message can be replayed: only a frame that opens proves the client
    // has the key (or, for a join, ran the whole exchange), so nothing is recorded or sent
    // before. Anyone can open a join connection: its first message is kept short.
    let mut gathered = 0;
    let text = loop {
        match timeout_at(deadline, ws.next()).await {
            Err(_) => {
                no_auth_in_time();
                close(ws, Vec::new()).await;
                return None;
            }
            Ok(None | Some(Err(_) | Ok(Message::Close(_)))) => return None,
            Ok(Some(Ok(frame))) => {
                let binary = frame.is_binary();
                match open(&mut opener, frame) {
                    Ok(Some(text)) => break text,
                    Ok(None) => {
                        gathered += usize::from(binary);
                        if joining && gathered >= join::MAX_FRAMES {
                            log_refused(peer, &SecureError::TooLarge);
                            close(ws, Vec::new()).await;
                            return None;
                        }
                    }
                    Err(e) => {
                        log_refused(peer, &e);
                        close(ws, Vec::new()).await;
                        return None;
                    }
                }
            }
        }
    };
    let Some(first) = SecureFirst::of(&text, joining) else {
        crate::log::line(if joining {
            format!("{peer}: the first message of a join is not join; closing")
        } else {
            format!("{peer}: the first secure message is neither auth nor hello; closing")
        });
        close(ws, Vec::new()).await;
        return None;
    };
    Some(SecureOpened {
        ws,
        sealer,
        opener,
        code,
        first,
    })
}

/// A secure login (see `secure_open`): a window's `auth` is checked here, a `hello` becomes an
/// inbound link (checked by `links`), a `join` a join request (checked by `join`). Join
/// connections beyond the limit (see `join`) are closed before the handshake. Links and joins
/// never come relayed (a join must reach the member it asks directly).
async fn secure_login<S: Transport>(
    ws: S,
    origin: Origin,
    first: &[u8],
    mode: u8,
    key: &NetworkKey,
    hub: &Hub,
    deadline: Instant,
) -> Option<Login<S>> {
    let peer = origin.peer;
    if mode == MODE_JOIN {
        if origin.relayed() {
            crate::log::line(format!("{peer}: a join never comes relayed; closing"));
            close(ws, Vec::new()).await;
            return None;
        }
        let window = hub.join_attempt_window();
        if let Err(log) = hub.joins.attempt(window) {
            if log {
                crate::log::line(format!(
                    "{peer}: more than {} join attempts within {} s; closing join connections \
                     for now",
                    join::JOIN_ATTEMPTS,
                    window.as_secs()
                ));
            }
            close(ws, Vec::new()).await;
            return None;
        }
    }
    let SecureOpened {
        ws,
        mut sealer,
        opener,
        code,
        first,
    } = secure_open(ws, peer, first, mode, key, deadline).await?;
    let (protocol, client, features) = match first {
        SecureFirst::Window {
            protocol,
            client,
            features,
        } => (protocol, client, features),
        SecureFirst::Peer(hello) => {
            let (ws, from) = socket_only(ws, peer, "a link").await?;
            let inbound = Inbound {
                ws,
                sealer,
                opener,
                hello,
            };
            return Some(Login::Peer(inbound, from));
        }
        SecureFirst::Join(hello) => {
            let (ws, from) = socket_only(ws, peer, "a join").await?;
            let joiner = join::Joiner {
                ws,
                sealer,
                opener,
                code,
                hello,
            };
            return Some(Login::Joiner(joiner, from));
        }
    };
    if protocol != PROTOCOL_VERSION {
        let refusal = Refusal::failed(peer, unsupported(protocol));
        crate::log::line(refusal.log);
        let last = sealer
            .seal(
                &ServerMsg::AuthFailed {
                    reason: refusal.reason,
                }
                .to_json(),
            )
            .unwrap_or_default();
        close(ws, last).await;
        return None;
    }
    crate::log::line(format!(
        "{peer} authenticated with the network key ({client})"
    ));
    Some(Login::Client(Authed {
        ws,
        features,
        writer: Writer::Secure(sealer),
        reader: Reader::Secure(opener),
        key: Some(key.clone()),
    }))
}

/// The TCP WebSocket of a connection and where it comes from; a relayed one is closed (`what`
/// never comes relayed).
async fn socket_only<S: Transport>(ws: S, peer: Peer, what: &str) -> Option<(Ws, SocketAddr)> {
    match (ws.into_socket(), peer) {
        (Ok(ws), Peer::Socket(from)) => Some((ws, from)),
        (Ok(ws), _) => {
            close(ws, Vec::new()).await;
            None
        }
        (Err(ws), _) => {
            crate::log::line(format!("{peer}: {what} never comes relayed; closing"));
            close(ws, Vec::new()).await;
            None
        }
    }
}

/// Sends `last` (frames), then closes, giving the client at most `CLOSE_GRACE` to take part.
pub(crate) async fn close<S>(mut ws: S, last: Vec<Message>)
where
    S: Stream<Item = Result<Message, tungstenite::Error>> + Sink<Message> + Unpin,
{
    let _ = timeout(CLOSE_GRACE, async {
        for frame in last {
            let _ = ws.feed(frame).await;
        }
        // A WebSocket's sink sends its Close frame (a relayed stream's ends the stream).
        if SinkExt::close(&mut ws).await.is_ok() {
            // Until the client's close frame: closing the socket with its data still unread
            // would reset the connection, and the client could lose our last messages.
            while let Some(Ok(_)) = ws.next().await {}
        }
    })
    .await;
}

/// An authenticated connection from `origin`, until either side ends it or `stop` fires.
async fn run<S: Transport>(
    authed: Authed<S>,
    origin: Origin,
    hub: &Arc<Hub>,
    stop: &mut broadcast::Receiver<()>,
) {
    let Origin {
        peer,
        this_computer,
    } = origin;
    let Authed {
        ws,
        features,
        writer,
        mut reader,
        key,
    } = authed;
    let wants_projects = features.iter().any(|f| f == FEATURE_PROJECTS);
    let folder_browser = wants_projects
        && features
            .iter()
            .any(|f| f == vilicus_protocol::FEATURE_FOLDER_BROWSER);
    let wants_project_folders = features.iter().any(|f| f == FEATURE_PROJECT_FOLDERS);
    let wants_restore = features
        .iter()
        .any(|f| f == vilicus_protocol::FEATURE_WORKSPACE_RESTORE);
    let wants_network = features.iter().any(|f| f == FEATURE_NETWORK);
    let wants_controllers = features.iter().any(|f| f == FEATURE_CONTROLLERS);
    let wants_session_updates = features
        .iter()
        .any(|f| f == vilicus_protocol::FEATURE_SESSION_UPDATES);
    let performance = wants_controllers
        && hub.runs_claude()
        && features
            .iter()
            .any(|f| f == vilicus_protocol::FEATURE_PERFORMANCE_REPORT);
    let secure = writer.is_secure();
    let with_key = gets_key(this_computer, secure);
    let wants_web_status = with_key
        && features
            .iter()
            .any(|f| f == vilicus_protocol::FEATURE_WEB_UI_STATUS);
    // This machine's own window with the network: it may look for machines and ask to join.
    let local = wants_network && with_key;
    let announced = match hub.update_config() {
        Some(_) => {
            let hub = hub.clone();
            blocking(move || hub.update_config().map(update::announce))
                .await
                .unwrap_or_default()
        }
        None => Announced::default(),
    };
    let file_downloads = (secure || with_key)
        && features
            .iter()
            .any(|f| f == vilicus_protocol::FEATURE_FILE_DOWNLOADS);
    let file_uploads = (secure || with_key)
        && features
            .iter()
            .any(|f| f == vilicus_protocol::FEATURE_FILE_UPLOADS);
    let mut helper_features = vec![FEATURE_PROJECTS.to_owned()];
    if folder_browser {
        helper_features.push(vilicus_protocol::FEATURE_FOLDER_BROWSER.into());
    }
    if wants_project_folders {
        helper_features.push(FEATURE_PROJECT_FOLDERS.to_owned());
    }
    if file_downloads {
        helper_features.push(vilicus_protocol::FEATURE_FILE_DOWNLOADS.into());
    }
    if file_uploads {
        helper_features.push(vilicus_protocol::FEATURE_FILE_UPLOADS.into());
    }
    if wants_session_updates {
        helper_features.push(vilicus_protocol::FEATURE_SESSION_UPDATES.to_owned());
    }
    if features
        .iter()
        .any(|f| f == vilicus_protocol::FEATURE_ACTION_LOG)
    {
        helper_features.push(vilicus_protocol::FEATURE_ACTION_LOG.into());
    }
    if wants_restore {
        helper_features.push(vilicus_protocol::FEATURE_WORKSPACE_RESTORE.into());
    }
    if wants_web_status {
        helper_features.push(vilicus_protocol::FEATURE_WEB_UI_STATUS.to_owned());
    }
    let machine_id = hub.machine_id();
    if machine_id.is_some() {
        helper_features.push(vilicus_protocol::FEATURE_WEB_GATEWAY.to_owned());
        helper_features.push(FEATURE_NETWORK.to_owned());
        // Any member can record a turn-off for one that is away: claims are only data here.
        helper_features.push(vilicus_protocol::FEATURE_REMOTE_CONTROLLER_OFF.to_owned());
    }
    if hub.runs_claude() {
        if with_key {
            helper_features.push(vilicus_protocol::FEATURE_ROOT_ONBOARDING.to_owned());
        }
        helper_features.push(FEATURE_CONTROLLERS.to_owned());
        helper_features.push(FEATURE_CODEX_SESSIONS.to_owned());
        helper_features.push(FEATURE_CODEX_CONTROLLERS.to_owned());
        helper_features.push(vilicus_protocol::FEATURE_REPEATING_TASKS.to_owned());
        helper_features.push(vilicus_protocol::factory::FEATURE.to_owned());
        helper_features.push(vilicus_protocol::FEATURE_AUTOMATION_ADVICE.to_owned());
        helper_features.push(vilicus_protocol::FEATURE_CONTROLLER_SCHEDULER.to_owned());
        helper_features.push(vilicus_protocol::FEATURE_SCHEDULE_ACTIONS.to_owned());
        helper_features.push(vilicus_protocol::FEATURE_DIRECT_PROJECT_SCHEDULES.to_owned());
        helper_features.push(vilicus_protocol::FEATURE_SCHEDULE_PERMISSIONS.to_owned());
        helper_features.push(vilicus_protocol::FEATURE_CRON_SCHEDULES.to_owned());
        helper_features.push(vilicus_protocol::FEATURE_CRON_SCHEDULES.to_owned());
        helper_features.push(vilicus_protocol::FEATURE_SESSION_DIAGNOSTICS.to_owned());
        if performance {
            helper_features.push(vilicus_protocol::FEATURE_PERFORMANCE_REPORT.to_owned());
        }
    }
    let (mut sink, mut stream) = ws.split();
    let (out, queue) = mpsc::channel(QUEUE_CAPACITY);
    let mut recovery = hub.watch_restore();
    let mut list = hub.watch_list();
    // The hello's list: what a client that takes updates has, before the first one.
    let first_list = list.borrow_and_update().clone();
    let (list_requests, requests) = mpsc::channel(1);
    let (how, list_requests) = match wants_session_updates {
        true => (
            ListPush::Updates {
                sent: first_list.clone(),
                requests,
            },
            Some(list_requests),
        ),
        false => (ListPush::Full, None),
    };
    let mut web_status = hub.web_ui.subscribe();
    let mut projects = hub.watch_projects();
    // Subscribed before `auth_ok` reads the state, so no change falls in between.
    let mut desktop = hub.watch_desktop();
    let mut network = hub.watch_network();
    network.borrow_and_update();
    let mut join_requests = hub.joins.watch_requests();
    let requests_now = join_requests.borrow_and_update().clone();
    let mut join_progress = hub.joins.watch_progress();
    let progress_now = join_progress.borrow_and_update().clone();
    // Subscribed before the feed is read, so no entry falls in between (one may come twice).
    let feed = wants_controllers.then(|| hub.watch_feed());
    let controllers = wants_controllers.then(|| {
        let mut changes = hub.watch_controllers();
        changes.borrow_and_update();
        (changes, window_view(hub))
    });
    let mut hello = vec![
        ServerMsg::AuthOk {
            hostname: hub.hostname().to_owned(),
            helper_version: env!("CARGO_PKG_VERSION").to_owned(),
            protocol: PROTOCOL_VERSION,
            desktop: *desktop.borrow_and_update(),
            features: helper_features,
            build: announced.build,
            published: announced.published,
            arch: announced.arch,
            exe: announced.exe,
            failed_update: announced.failed_update,
            machine_id,
        },
        ServerMsg::Sessions {
            sessions: first_list,
        },
    ];
    if wants_restore && let Some(offer) = recovery.borrow_and_update().clone() {
        hello.push(ServerMsg::WorkspaceRestore { offer: Some(offer) });
    }
    if wants_projects {
        hello.push(ServerMsg::Projects {
            projects: projects.borrow_and_update().clone(),
        });
    }
    if wants_web_status {
        hello.push(ServerMsg::WebUiStatus {
            status: web_status.borrow_and_update().clone(),
        });
    }
    if wants_network && let Some(info) = hub.network_info(with_key) {
        hello.push(ServerMsg::Network { info });
    }
    if wants_network && !requests_now.is_empty() {
        hello.push(ServerMsg::JoinRequests {
            requests: requests_now,
        });
    }
    if local && let Some(progress) = progress_now.filter(join::is_running) {
        hello.push(ServerMsg::JoinProgress { progress });
    }
    if wants_controllers {
        hello.push(ServerMsg::Feed {
            entries: hub.feed(),
        });
    }
    if let Some((_, (controllers, paused, claims))) = &controllers {
        hello.push(ServerMsg::Controllers {
            controllers: controllers.clone(),
            paused: *paused,
            claims: claims.clone(),
        });
    }
    // This computer's own windows hear why the network is missing (an `error` without a
    // request: every window, old or new, shows it as the machine's error).
    if with_key && let Some(why) = hub.network_broken() {
        hello.push(ServerMsg::Error {
            message: why.to_owned(),
            request: None,
            direnv: false,
        });
    }
    for msg in hello {
        // The queue is empty, so this can't wait.
        let _ = out.send(msg).await;
    }
    let wants = Wants {
        file_downloads,
        file_uploads,
        performance,
        projects: wants_projects,
        folder_browser,
        project_folders: wants_project_folders,
        network: wants_network,
        controllers: wants_controllers,
        codex_sessions: features.iter().any(|f| f == FEATURE_CODEX_SESSIONS),
        codex_controllers: features.iter().any(|f| f == FEATURE_CODEX_CONTROLLERS),
        cron_schedules: features
            .iter()
            .any(|f| f == vilicus_protocol::FEATURE_CRON_SCHEDULES),
        local,
        this_computer: with_key,
        member: secure,
    };
    tokio::select! {
        _ = handle_requests(&mut stream, peer, hub, out.clone(), &mut reader, wants, list_requests) => {}
        // Owns the writer: once this branch is cancelled, nothing is sealed any more.
        _ = write_queue(&mut sink, queue, writer, peer) => {}
        _ = push_restore(recovery, out.clone()), if wants_restore => {}
        _ = push_sessions(list, how, out.clone()) => {}
        _ = push_projects(projects, wants_projects, out.clone()) => {}
        _ = push_desktop(desktop, out.clone()) => {}
        _ = push_web_status(web_status, out.clone()), if wants_web_status => {}
        _ = push_join_requests(join_requests, wants_network, out.clone()) => {}
        _ = push_join_progress(join_progress, local, out.clone()) => {}
        _ = push_feed(feed, hub, out.clone()) => {}
        _ = push_controllers(controllers, hub, out.clone()) => {}
        _ = push_network(network, hub, with_key, wants_network, out) => {}
        () = until_tokens_refused(hub, this_computer, secure) => {
            crate::log::line(format!(
                "{peer}: this machine is in a network now; closing a token connection from \
                 another computer"
            ));
        }
        () = until_rekeyed(hub, key.as_ref()) => {
            crate::log::line(format!(
                "{peer}: the network key changed; closing a connection that came with the old one"
            ));
        }
        _ = stop.recv() => {}
    }
    if let Ok(ws) = sink.reunite(stream) {
        close(ws, Vec::new()).await;
    }
}

/// Writes queued messages to the client; whatever is already waiting goes out in one flush.
async fn write_queue<S: Transport>(
    sink: &mut SplitSink<S, Message>,
    mut queue: mpsc::Receiver<ServerMsg>,
    mut writer: Writer,
    peer: Peer,
) {
    let mut warned = false;
    while let Some(msg) = queue.recv().await {
        if !feed(sink, &mut writer, &msg, peer, &mut warned).await {
            return;
        }
        while let Ok(msg) = queue.try_recv() {
            if !feed(sink, &mut writer, &msg, peer, &mut warned).await {
                return;
            }
        }
        if sink.flush().await.is_err() {
            return;
        }
    }
}

/// Feeds the frames of `msg`, all of them in order; false once the connection can't go on.
///
/// A message too large to seal (over 16 MiB: only a snapshot of a huge history gets there)
/// goes out as an `error` saying so instead, and the connection goes on. `warned` is set
/// once that has been logged, so it is logged once per connection.
async fn feed<S: Sink<Message> + Unpin>(
    sink: &mut S,
    writer: &mut Writer,
    msg: &ServerMsg,
    peer: impl fmt::Display,
    warned: &mut bool,
) -> bool {
    let frames = match writer.frames(msg) {
        Ok(frames) => frames,
        // Refused before anything was sealed.
        Err(SecureError::TooLarge) => {
            let message = too_large(msg);
            if !*warned {
                *warned = true;
                crate::log::line(format!("{peer}: {message}; sent an error instead"));
            }
            match writer.frames(&error(message)) {
                Ok(frames) => frames,
                Err(e) => {
                    crate::log::line(format!("{peer}: can't seal a message ({e}); closing"));
                    return false;
                }
            }
        }
        Err(e) => {
            crate::log::line(format!("{peer}: can't seal a message ({e}); closing"));
            return false;
        }
    };
    for frame in frames {
        if sink.feed(frame).await.is_err() {
            return false;
        }
    }
    true
}

/// What a client is told instead of a message too large to seal: what it was and its size,
/// never its content.
fn too_large(msg: &ServerMsg) -> String {
    let mib = msg.to_json().len().div_ceil(1024 * 1024);
    let what = match msg {
        ServerMsg::Snapshot { .. } => "a screen",
        _ => "a message",
    };
    format!("{what} too large to send: {mib} MiB")
}

/// How a connection gets the session list after the hello.
enum ListPush {
    /// The whole list on every change: clients without `session_updates`.
    Full,
    /// Only what changed since `sent` (the hello's list at first). The same task answers
    /// `list` in full and makes the list current before acknowledging a successful spawn.
    Updates {
        sent: Vec<SessionInfo>,
        requests: mpsc::Receiver<ListRequest>,
    },
}

enum ListRequest {
    Full,
    Spawned {
        session: Box<SessionInfo>,
        request: Option<RequestId>,
    },
}

/// Sends the session list, or what changed in it, whenever it changes. Changes made while the
/// client isn't keeping up collapse into the latest list.
async fn push_sessions(
    mut list: watch::Receiver<Vec<SessionInfo>>,
    how: ListPush,
    out: mpsc::Sender<ServerMsg>,
) {
    let (mut sent, mut requests) = match how {
        ListPush::Full => {
            while list.changed().await.is_ok() {
                let sessions = list.borrow_and_update().clone();
                if out.send(ServerMsg::Sessions { sessions }).await.is_err() {
                    return;
                }
            }
            return;
        }
        ListPush::Updates { sent, requests } => (sent, requests),
    };
    loop {
        let request = tokio::select! {
            changed = list.changed() => {
                if changed.is_err() {
                    return;
                }
                None
            }
            Some(request) = requests.recv() => Some(request),
        };
        let now = list.borrow_and_update().clone();
        if matches!(request, Some(ListRequest::Full)) {
            sent = now;
            if out
                .send(ServerMsg::Sessions {
                    sessions: sent.clone(),
                })
                .await
                .is_err()
            {
                return;
            }
        } else {
            let (changed, gone) = vilicus_protocol::session_changes(&sent, &now);
            sent = now;
            if (!changed.is_empty() || !gone.is_empty())
                && out
                    .send(ServerMsg::SessionUpdates { changed, gone })
                    .await
                    .is_err()
            {
                return;
            }
        }
        if let Some(ListRequest::Spawned { session, request }) = request
            && out
                .send(ServerMsg::Spawned {
                    session: *session,
                    request,
                })
                .await
                .is_err()
        {
            return;
        }
    }
}

async fn push_restore(
    mut changes: watch::Receiver<Option<vilicus_protocol::RestoreOffer>>,
    out: mpsc::Sender<ServerMsg>,
) {
    while changes.changed().await.is_ok() {
        let offer = changes.borrow_and_update().clone();
        if out
            .send(ServerMsg::WorkspaceRestore { offer })
            .await
            .is_err()
        {
            return;
        }
    }
}

/// Sends the project list whenever it changes, to a client that asked for projects; for
/// others it never finishes (an old app reports unknown message types as errors).
async fn push_projects(
    mut list: watch::Receiver<Vec<ProjectInfo>>,
    wanted: bool,
    out: mpsc::Sender<ServerMsg>,
) {
    if !wanted {
        std::future::pending::<()>().await;
    }
    while list.changed().await.is_ok() {
        let projects = list.borrow_and_update().clone();
        if out.send(ServerMsg::Projects { projects }).await.is_err() {
            return;
        }
    }
}

/// Sends the desktop state whenever it changes.
async fn push_desktop(mut desktop: watch::Receiver<DesktopState>, out: mpsc::Sender<ServerMsg>) {
    while desktop.changed().await.is_ok() {
        let state = *desktop.borrow_and_update();
        if out.send(ServerMsg::Desktop { state }).await.is_err() {
            return;
        }
    }
}

async fn push_web_status(
    mut changes: watch::Receiver<vilicus_protocol::WebUiStatus>,
    out: mpsc::Sender<ServerMsg>,
) {
    while changes.changed().await.is_ok() {
        let status = changes.borrow_and_update().clone();
        if out.send(ServerMsg::WebUiStatus { status }).await.is_err() {
            return;
        }
    }
}

/// Sends the network whenever it changes (with the key only `with_key`), to a client that
/// asked for it; for others it never finishes (an old app reports unknown message types as
/// errors). Changes made while the client isn't keeping up collapse into the latest.
async fn push_network(
    mut changes: watch::Receiver<u64>,
    hub: &Hub,
    with_key: bool,
    wanted: bool,
    out: mpsc::Sender<ServerMsg>,
) {
    if !wanted {
        std::future::pending::<()>().await;
    }
    while changes.changed().await.is_ok() {
        changes.borrow_and_update();
        let Some(info) = hub.network_info(with_key) else {
            continue;
        };
        if out.send(ServerMsg::Network { info }).await.is_err() {
            return;
        }
    }
}

/// Sends the open join requests whenever they change, to a client that asked for the
/// network; for others it never finishes.
async fn push_join_requests(
    mut changes: watch::Receiver<Vec<JoinRequestInfo>>,
    wanted: bool,
    out: mpsc::Sender<ServerMsg>,
) {
    if !wanted {
        std::future::pending::<()>().await;
    }
    while changes.changed().await.is_ok() {
        let requests = changes.borrow_and_update().clone();
        if out
            .send(ServerMsg::JoinRequests { requests })
            .await
            .is_err()
        {
            return;
        }
    }
}

/// Sends how this machine's own request to join stands whenever that changes, to this
/// machine's own windows (`wanted`); for others it never finishes.
async fn push_join_progress(
    mut changes: watch::Receiver<Option<JoinProgress>>,
    wanted: bool,
    out: mpsc::Sender<ServerMsg>,
) {
    if !wanted {
        std::future::pending::<()>().await;
    }
    while changes.changed().await.is_ok() {
        let Some(progress) = changes.borrow_and_update().clone() else {
            continue;
        };
        if out
            .send(ServerMsg::JoinProgress { progress })
            .await
            .is_err()
        {
            return;
        }
    }
}

/// Sends each new or changed entry of this machine's feed (`feed_entry`), to a client that
/// announced `controllers` (`changes`); for others it never finishes. A client that fell behind
/// gets the whole feed again (`feed`).
async fn push_feed(
    changes: Option<broadcast::Receiver<FeedEntry>>,
    hub: &Hub,
    out: mpsc::Sender<ServerMsg>,
) {
    let Some(mut changes) = changes else {
        return std::future::pending::<()>().await;
    };
    loop {
        let msg = match changes.recv().await {
            Ok(entry) => ServerMsg::FeedEntry { entry },
            Err(RecvError::Lagged(_)) => ServerMsg::Feed {
                entries: hub.feed(),
            },
            Err(RecvError::Closed) => return,
        };
        if out.send(msg).await.is_err() {
            return;
        }
    }
}

/// This machine's controllers, whether they are paused, and the network's claims (with a
/// network only), as a window gets them.
type ControllersView = (Vec<ControllerInfo>, bool, Vec<ControllerClaim>);

fn window_view(hub: &Hub) -> ControllersView {
    let (controllers, paused) = hub.controllers_view();
    let claims = if hub.machine_id().is_some() {
        hub.controller_claims()
    } else {
        Vec::new()
    };
    (controllers, paused, claims)
}

/// Sends this machine's controllers and the pause (`controllers`) whenever they change from
/// what was sent last (`sent`: at login), to a client that announced `controllers`
/// (`changes`); for others it never finishes. Changes made while the client isn't keeping up
/// collapse into the latest.
async fn push_controllers(
    changes: Option<(watch::Receiver<u64>, ControllersView)>,
    hub: &Hub,
    out: mpsc::Sender<ServerMsg>,
) {
    let Some((mut changes, mut sent)) = changes else {
        return std::future::pending::<()>().await;
    };
    while changes.changed().await.is_ok() {
        changes.borrow_and_update();
        let now = window_view(hub);
        if now == sent {
            continue;
        }
        let (controllers, paused, claims) = now.clone();
        let msg = ServerMsg::Controllers {
            controllers,
            paused,
            claims,
        };
        if out.send(msg).await.is_err() {
            return;
        }
        sent = now;
    }
}

/// Returns once a token connection has to end because this machine has other members now (it
/// joined a network, or let a machine in): they take tokens only from this computer (see
/// `allows_token`), and a login is checked only once. Never for a connection with the key or
/// one from this computer (`this_computer`: see `is_this_computer`).
async fn until_tokens_refused(hub: &Hub, this_computer: bool, secure: bool) {
    if secure || this_computer {
        std::future::pending::<()>().await;
    }
    let mut changes = hub.watch_network();
    loop {
        changes.borrow_and_update();
        if !allows_token(this_computer, hub.is_alone(), hub.was_member()) {
            return;
        }
        if changes.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Returns once the network key is no longer `key`, the one a secure connection came with (a
/// Reset, or a lone machine that joined a network): after that the old key opens nothing here.
/// Never for a token connection (`None`).
async fn until_rekeyed(hub: &Hub, key: Option<&NetworkKey>) {
    match key {
        Some(key) => hub.until_rekeyed(key).await,
        None => std::future::pending::<()>().await,
    }
}

/// What a connection may ask for, from the features it announced and who it is.
#[derive(Clone, Copy)]
struct Wants {
    file_downloads: bool,
    file_uploads: bool,
    folder_browser: bool,
    performance: bool,
    projects: bool,
    /// The client takes `folder_missing` (see `set_project_reply`).
    project_folders: bool,
    network: bool,
    controllers: bool,
    codex_sessions: bool,
    codex_controllers: bool,
    /// The client knows `PromptSchedule.cron` (see `keep_cron`).
    cron_schedules: bool,
    /// This machine's own window (see `Conn::local`).
    local: bool,
    /// A token login from this computer (see `Conn::this_computer`).
    this_computer: bool,
    /// A window that came with the network key (another member's).
    member: bool,
}

/// Handles the client's requests one at a time, in order, until it disconnects. A spawn is
/// answered later, from its own task (see `handle`), so its `spawned` or `error` may follow
/// the answers to requests sent after it.
async fn handle_requests<S: Transport>(
    stream: &mut SplitStream<S>,
    peer: Peer,
    hub: &Arc<Hub>,
    out: mpsc::Sender<ServerMsg>,
    reader: &mut Reader,
    wants: Wants,
    list_requests: Option<mpsc::Sender<ListRequest>>,
) {
    let mut file = None;
    let mut file_deadline = Instant::now();
    let mut viewers = Viewers::default();
    loop {
        let next = tokio::select! {
            frame = stream.next() => frame,
            () = sleep_until(file_deadline), if file.is_some() => {
                file = None;
                continue;
            }
        };
        let Some(frame) = next else {
            break;
        };
        let msg = match frame {
            Ok(msg) => msg,
            Err(tungstenite::Error::Capacity(e)) => {
                crate::log::line(format!("{peer}: message refused ({e}); closing"));
                break;
            }
            Err(_) => break,
        };
        if let Message::Close(_) = msg {
            break;
        }
        let reply = match reader.read(msg) {
            Ok(Some(Ok(request))) => {
                if let ClientMsg::TerminalFile { transfer, action } = request {
                    use vilicus_protocol::FileRequest;
                    let allowed = match &action {
                        FileRequest::Resolve { .. } | FileRequest::Read { .. } => {
                            wants.file_downloads
                        }
                        _ => wants.file_uploads,
                    };
                    let reply = if allowed {
                        let hub = hub.clone();
                        let previous = file.take();
                        let (open, reply) = blocking(move || {
                            crate::terminal_file::handle(&hub, previous, transfer, action)
                        })
                        .await;
                        file = open;
                        file_deadline = Instant::now() + Duration::from_secs(300);
                        reply
                    } else {
                        vilicus_protocol::FileReply::Failed {
                            reason: "File transfers require a local or encrypted member connection"
                                .into(),
                        }
                    };
                    if out
                        .send(ServerMsg::TerminalFile { transfer, reply })
                        .await
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
                let conn = Conn {
                    viewers: &mut viewers,
                    wants_projects: wants.projects,
                    folder_browser: wants.folder_browser,
                    wants_project_folders: wants.project_folders,
                    wants_network: wants.network,
                    wants_controllers: wants.controllers,
                    wants_codex_sessions: wants.codex_sessions,
                    wants_codex_controllers: wants.codex_controllers,
                    wants_cron_schedules: wants.cron_schedules,
                    performance: wants.performance,
                    local: wants.local,
                    this_computer: wants.this_computer,
                    member: wants.member,
                    list_requests: list_requests.as_ref(),
                };
                let timing = crate::action_log::Action::start(
                    vilicus_protocol::ActionSource::Helper,
                    request_name(&request),
                );
                let reply = handle(request, hub, &out, conn).await;
                timing.finish(match &reply {
                    Some(ServerMsg::Error { .. }) => "error",
                    None => "dispatched",
                    _ => "ok",
                });
                reply
            }
            Ok(Some(Err(message))) => Some(error(message)),
            Ok(None) => None,
            Err(e) => {
                log_refused(peer, &e);
                break;
            }
        };
        if let Some(reply) = reply
            && out.send(reply).await.is_err()
        {
            break;
        }
    }
}

// Match only the variant. Request payloads can contain credentials and terminal text.
fn request_name(request: &ClientMsg) -> &'static str {
    match request {
        ClientMsg::DecideRestore { .. } => "decide_restore",
        ClientMsg::GetWebGateway => "get_web_gateway",
        ClientMsg::Auth { .. } => "auth",
        ClientMsg::TerminalFile { .. } => "terminal_file",
        ClientMsg::List => "list",
        ClientMsg::Spawn { .. } => "spawn",
        ClientMsg::SpawnCodex { .. } => "spawn_codex",
        ClientMsg::Attach { .. } => "attach",
        ClientMsg::Detach { .. } => "detach",
        ClientMsg::Input { .. } => "input",
        ClientMsg::Resize { .. } => "resize",
        ClientMsg::Close { .. } => "close",
        ClientMsg::Discover { .. } => "discover",
        ClientMsg::SetProject { .. } => "set_project",
        ClientMsg::RemoveProject { .. } => "remove_project",
        ClientMsg::SetTask { .. } => "set_task",
        ClientMsg::UpdateBegin { .. } => "update_begin",
        ClientMsg::UpdatePiece { .. } => "update_piece",
        ClientMsg::AskToJoin { .. } => "ask_to_join",
        ClientMsg::ConfirmJoin => "confirm_join",
        ClientMsg::CancelJoin => "cancel_join",
        ClientMsg::ApproveJoin { .. } => "approve_join",
        ClientMsg::DenyJoin { .. } => "deny_join",
        ClientMsg::RenameMachine { .. } => "rename_machine",
        ClientMsg::ResetNetwork { .. } => "reset_network",
        ClientMsg::Relay { .. } => "relay",
        ClientMsg::ListFolders { .. } => "list_folders",
        ClientMsg::ReadMachineLogs { .. } => "read_machine_logs",
        ClientMsg::ProjectAutomation { .. } => "project_automation",
        ClientMsg::ReadDiagnostics { .. } => "read_diagnostics",
        ClientMsg::ReadTurns { .. } => "read_turns",
        ClientMsg::QueueMessage { .. } => "queue_message",
        ClientMsg::SetTaskRepeat { .. } => "set_task_repeat",
        ClientMsg::AnalyzePerformance { .. } => "analyze_performance",
        ClientMsg::DropMessage { .. } => "drop_message",
        ClientMsg::ResetCarryOn { .. } => "reset_carry_on",
        ClientMsg::Post { .. } => "post",
        ClientMsg::ReplyFeed { .. } => "reply_feed",
        ClientMsg::DismissFeed { .. } => "dismiss_feed",
        ClientMsg::SetController { .. } => "set_controller",
        ClientMsg::TurnOffController { .. } => "turn_off_controller",
        ClientMsg::StartFirstRoot { .. } => "start_first_root",
        ClientMsg::ScheduleAction { .. } => "schedule_action",
        ClientMsg::SetPaused { .. } => "set_paused",
        ClientMsg::SummaryNow { .. } => "summary_now",
        ClientMsg::Allow { .. } => "allow",
    }
}

/// What one connection holds between requests, and the features its client announced.
struct Conn<'a> {
    performance: bool,
    viewers: &'a mut Viewers,
    wants_projects: bool,
    folder_browser: bool,
    wants_project_folders: bool,
    wants_network: bool,
    wants_controllers: bool,
    wants_codex_sessions: bool,
    wants_codex_controllers: bool,
    wants_cron_schedules: bool,
    /// This machine's own window (a token login from this computer, not a connection with the
    /// key) that announced `network`: it may look for machines on the local network, ask to
    /// join and reset the network.
    local: bool,
    /// A token login from this computer (not a connection with the key): it may queue
    /// messages from Vilicus.
    this_computer: bool,
    /// A window that came with the network key (another member's): it may rename machines.
    member: bool,
    /// Orders list and successful spawn replies for a client that takes `session_updates`.
    list_requests: Option<&'a mpsc::Sender<ListRequest>>,
}

/// Carries out one request; the reply, if any, is for this client only.
async fn handle(
    request: ClientMsg,
    hub: &Arc<Hub>,
    out: &mpsc::Sender<ServerMsg>,
    conn: Conn<'_>,
) -> Option<ServerMsg> {
    let Conn {
        performance,
        viewers,
        wants_projects,
        folder_browser,
        wants_project_folders,
        wants_network,
        wants_controllers,
        wants_codex_sessions,
        wants_codex_controllers,
        wants_cron_schedules,
        local,
        this_computer,
        member,
        list_requests,
    } = conn;
    let hub = hub.clone();
    // Without `projects` the client would never see the resulting list or an `ok`.
    if !wants_projects {
        let request_id = match &request {
            ClientMsg::SetProject { request, .. }
            | ClientMsg::RemoveProject { request, .. }
            | ClientMsg::SetTask { request, .. } => Some(*request),
            _ => None,
        };
        if let Some(request) = request_id {
            return Some(error_for(
                "This app doesn't support projects; update it",
                request,
            ));
        }
    }
    match request {
        ClientMsg::Auth { .. } | ClientMsg::Relay { .. } => Some(error("already authenticated")),
        ClientMsg::TerminalFile { .. } => unreachable!("served by the connection"),
        ClientMsg::GetWebGateway if this_computer || member => {
            let status = hub.web_ui.borrow().clone();
            let info = hub.gateway_lookups.lookup(status).await;
            Some(ServerMsg::WebGateway { info })
        }
        ClientMsg::GetWebGateway => Some(error("Web gateways are shared with network members")),
        ClientMsg::DecideRestore {
            offer,
            restore,
            request,
        } => {
            let out = out.clone();
            tokio::spawn(async move {
                let timing = crate::action_log::Action::start(
                    vilicus_protocol::ActionSource::Helper,
                    "decide_restore.complete",
                );
                let result = blocking(move || hub.decide_restore(offer, restore)).await;
                timing.finish(if result.is_ok() { "ok" } else { "error" });
                if let Some(reply) = answer(result, Some(request)) {
                    let _ = out.send(reply).await;
                }
            });
            None
        }
        // A client that takes updates is answered by its list push (see `ListPush`).
        ClientMsg::List => match list_requests {
            Some(requests) => {
                let _ = requests.send(ListRequest::Full).await;
                None
            }
            None => Some(ServerMsg::Sessions {
                sessions: hub.list(),
            }),
        },
        ClientMsg::SpawnCodex { request, .. } if !wants_codex_sessions => Some(error_for(
            "This app doesn't support Codex sessions; update it",
            Some(request),
        )),
        ClientMsg::SpawnCodex {
            project,
            task,
            cols,
            rows,
            spawn,
            without_direnv,
            request,
        } => {
            let req = SpawnRequest {
                project: Some(project),
                task: Some(task),
                cols,
                rows,
                provider: AgentProvider::Codex,
                claude: Some(ClaudeSpawn {
                    skip_permissions: spawn.skip_permissions,
                    prompt: spawn.prompt,
                    args: spawn.args,
                    from: spawn.from,
                }),
                client: Some(this_computer),
                without_direnv,
                ..SpawnRequest::default()
            };
            spawn_requested(hub, out.clone(), req, Some(request), list_requests.cloned());
            None
        }
        ClientMsg::Spawn {
            command,
            cwd,
            cols,
            rows,
            project,
            task,
            claude,
            without_direnv,
            request,
        } => {
            // A window's sessions are workers: the controllers' task names are refused, and a
            // first prompt's sender follows the rules of a queued message.
            let req = SpawnRequest {
                command,
                cwd,
                cols,
                rows,
                project,
                task,
                claude,
                provider: AgentProvider::Claude,
                role: ClaudeRole::Worker,
                extras: Vec::new(),
                client: Some(this_computer),
                without_direnv,
            };
            spawn_requested(hub, out.clone(), req, request, list_requests.cloned());
            None
        }
        ClientMsg::Discover { request } => {
            if !local {
                return Some(error_for(
                    "only this machine's window can look for machines",
                    request,
                ));
            }
            let Some(cfg) = hub.discovery_config() else {
                return Some(error_for(
                    "this machine does not look for machines",
                    request,
                ));
            };
            // Answered from its own task: a probe waits for answers (1.5 s by default), and
            // meanwhile this client's other requests and pings must still be read.
            let out = out.clone();
            tokio::spawn(async move {
                let _timing = crate::action_log::Action::start(
                    vilicus_protocol::ActionSource::Helper,
                    "discover.complete",
                );
                let machines = blocking(move || crate::discovery::probe(&hub, &cfg)).await;
                let _ = out.send(ServerMsg::Nearby { request, machines }).await;
            });
            None
        }
        ClientMsg::Attach { id, cols, rows } => {
            // Attaching again restarts this client's stream with a new snapshot.
            viewers.stop(id).await;
            match blocking(move || hub.attach(id, cols, rows)).await {
                Some((session, start)) => {
                    let task = tokio::spawn(forward(id, session, start, out.clone()));
                    viewers.add(id, task);
                    None
                }
                None => Some(unknown(id)),
            }
        }
        ClientMsg::Detach { id } => {
            viewers.stop(id).await;
            None
        }
        ClientMsg::Input { id, data } => (!hub.write(id, data)).then(|| unknown(id)),
        ClientMsg::Resize { id, cols, rows } => (!hub.resize(id, cols, rows)).then(|| unknown(id)),
        ClientMsg::Close { id } => {
            viewers.stop(id).await;
            let found = blocking(move || hub.close(id)).await;
            (!found).then(|| unknown(id))
        }
        ClientMsg::SetProject {
            description,
            name,
            previous_name,
            color,
            folder,
            direnv,
            create_folder,
            request,
        } => {
            let project = ProjectInfo {
                description: String::new(),
                name,
                color,
                folder,
                direnv,
            };
            let missing = if create_folder {
                MissingFolder::Create
            } else {
                MissingFolder::Refuse
            };
            let done = blocking(move || {
                hub.set_project_description(project, previous_name, description, missing)
            })
            .await;
            set_project_reply(done, request, wants_project_folders)
        }
        ClientMsg::RemoveProject { name, request } => {
            answer(blocking(move || hub.remove_project(&name)).await, request)
        }
        ClientMsg::SetTask { id, task, request } => {
            answer(blocking(move || hub.set_task(id, &task)).await, request)
        }
        // Keep decoding legacy requests, but never accept executables from a peer.
        ClientMsg::UpdateBegin { .. } | ClientMsg::UpdatePiece { .. } => {
            Some(error("This helper doesn't take updates from clients"))
        }
        ClientMsg::AskToJoin { address, request } => {
            if !local {
                return Some(error_for(ASK_LOCAL_ONLY, request));
            }
            answer(join::ask(&hub, &address), request)
        }
        ClientMsg::ConfirmJoin => {
            if !local {
                return Some(error(ASK_LOCAL_ONLY));
            }
            join::confirm(&hub).err().map(error)
        }
        ClientMsg::CancelJoin => {
            if !local {
                return Some(error(ASK_LOCAL_ONLY));
            }
            join::cancel(&hub).err().map(error)
        }
        ClientMsg::ApproveJoin { request, .. } | ClientMsg::DenyJoin { request, .. }
            if !wants_network =>
        {
            Some(error_for(NO_NETWORK_FEATURE, request))
        }
        ClientMsg::ApproveJoin { id, request } => answer(join::decide(&hub, id, true), request),
        ClientMsg::DenyJoin { id, request } => answer(join::decide(&hub, id, false), request),
        ClientMsg::RenameMachine { request, .. } if !wants_network => {
            Some(error_for(NO_NETWORK_FEATURE, request))
        }
        ClientMsg::RenameMachine { id, name, request } => {
            if !(local || member) {
                return Some(error_for(RENAME_MEMBERS_ONLY, request));
            }
            answer(
                blocking(move || hub.rename_machine(id, &name)).await,
                request,
            )
        }
        ClientMsg::ResetNetwork { request } => {
            if !local {
                return Some(error_for(RESET_LOCAL_ONLY, request));
            }
            answer(blocking(move || hub.reset_network()).await, request)
        }
        ClientMsg::ListFolders {
            path,
            after,
            request,
        } => {
            if !folder_browser {
                return Some(error_for(
                    "Folder browsing was not negotiated",
                    Some(request),
                ));
            }
            Some(
                match blocking(move || crate::folders::list(path, after.as_deref())).await {
                    Ok(listing) => ServerMsg::Folders { request, listing },
                    Err(why) => error_for(why, Some(request)),
                },
            )
        }
        ClientMsg::ReadMachineLogs { query, request } => Some(
            match blocking(move || crate::action_log::read(&query)).await {
                Ok(records) => ServerMsg::MachineLogs { request, records },
                Err(e) => error_for(format!("Could not read action logs: {e}"), Some(request)),
            },
        ),
        ClientMsg::ProjectAutomation {
            project,
            action,
            request,
        } => {
            if !wants_controllers {
                return Some(error_for(NO_CONTROLLERS_FEATURE, Some(request)));
            }
            let result = blocking(move || {
                project_automation(&hub, &project, action, request, this_computer)
            })
            .await;
            Some(result.unwrap_or_else(|why| error_for(&why, Some(request))))
        }
        ClientMsg::ReadDiagnostics { id, scope, request } => {
            if !wants_controllers {
                return Some(error_for(NO_CONTROLLERS_FEATURE, Some(request)));
            }
            Some(match blocking(move || hub.diagnostics(id, &scope)).await {
                Ok(snapshot) => ServerMsg::Diagnostics { request, snapshot },
                Err(why) => error_for(&why, Some(request)),
            })
        }
        ClientMsg::ReadTurns {
            project,
            id,
            since,
            request,
        } => Some(ServerMsg::Turns {
            request,
            sessions: hub.turns(project.as_deref(), id, since),
        }),
        // Without `controllers` the client would never see the queue it changed.
        ClientMsg::AnalyzePerformance {
            id,
            report,
            request,
        } => {
            if !performance {
                return Some(error_for(
                    "Performance reports are unavailable on this connection",
                    Some(request),
                ));
            }
            let result = blocking(move || hub.analyze_performance(id, &report)).await;
            answer(result.map(|_| ()), Some(request))
        }
        ClientMsg::QueueMessage { request, .. } | ClientMsg::DropMessage { request, .. }
            if !wants_controllers =>
        {
            Some(error_for(NO_CONTROLLERS_FEATURE, Some(request)))
        }
        ClientMsg::SetTaskRepeat {
            controller,
            id,
            minutes,
            text,
            request,
        } => {
            if !wants_controllers || !this_computer {
                return Some(error_for(
                    "Only a local project controller can schedule a task",
                    Some(request),
                ));
            }
            answer(
                blocking(move || hub.set_task_repeat(controller, id, minutes, text)).await,
                Some(request),
            )
        }
        ClientMsg::ResetCarryOn { .. } if !wants_controllers => Some(error(NO_CONTROLLERS_FEATURE)),
        ClientMsg::QueueMessage {
            id,
            from,
            text,
            request,
        } => {
            let queued = blocking(move || hub.queue_message(id, from, text, this_computer)).await;
            answer(queued.map(|_| ()), Some(request))
        }
        ClientMsg::DropMessage {
            id,
            message,
            request,
        } => answer(
            blocking(move || hub.drop_message(id, message)).await,
            Some(request),
        ),
        ClientMsg::ResetCarryOn { id } => {
            blocking(move || hub.reset_carry_on(id)).await;
            None
        }
        // Without `controllers` the client would never see the feed it changed.
        ClientMsg::Post { request, .. }
        | ClientMsg::ReplyFeed { request, .. }
        | ClientMsg::DismissFeed { request, .. }
            if !wants_controllers =>
        {
            Some(error_for(NO_CONTROLLERS_FEATURE, Some(request)))
        }
        ClientMsg::Post { entry, request, .. } if entry.author == FeedAuthor::Vilicus => {
            Some(error_for(VILICUS_POSTS_ITSELF, Some(request)))
        }
        ClientMsg::Post {
            entry,
            poster,
            request,
        } => {
            let posted = blocking(move || hub.post(entry, poster)).await;
            answer(posted.map(|_| ()), Some(request))
        }
        ClientMsg::ReplyFeed { id, text, request } => answer(
            blocking(move || hub.reply_feed(id, &text)).await,
            Some(request),
        ),
        ClientMsg::DismissFeed { id, request } => {
            answer(blocking(move || hub.dismiss_feed(id)).await, Some(request))
        }
        // Without `controllers` the client would never see the settings or the pause it changed.
        ClientMsg::ScheduleAction { request, .. }
        | ClientMsg::SetController { request, .. }
        | ClientMsg::TurnOffController { request, .. }
        | ClientMsg::SetPaused { request, .. }
            if !wants_controllers =>
        {
            Some(error_for(NO_CONTROLLERS_FEATURE, Some(request)))
        }
        ClientMsg::SetController { settings, request }
            if !wants_codex_controllers
                && (settings.provider == AgentProvider::Codex
                    || hub.controllers_view().0.iter().any(|c| {
                        c.settings.provider == AgentProvider::Codex
                            && c.settings.project.as_deref().map(crate::projects::key)
                                == settings.project.as_deref().map(crate::projects::key)
                    })) =>
        {
            Some(error_for(
                "Update this app to edit a Codex controller",
                Some(request),
            ))
        }
        ClientMsg::ScheduleAction {
            project,
            action,
            request,
        } => answer(
            blocking(move || hub.schedule_action(project.as_deref(), action)).await,
            Some(request),
        ),
        ClientMsg::StartFirstRoot { provider, request } => {
            if !this_computer || !wants_controllers {
                return Some(error_for(
                    "First-run setup needs a local desktop connection",
                    Some(request),
                ));
            }
            answer(
                blocking(move || hub.start_first_root(provider)).await,
                Some(request),
            )
        }
        ClientMsg::SetController {
            mut settings,
            request,
        } => answer(
            blocking(move || {
                if !wants_cron_schedules {
                    keep_cron(&hub, &mut settings);
                }
                hub.set_controller(settings)
            })
            .await,
            Some(request),
        ),
        ClientMsg::TurnOffController {
            project,
            machine,
            request,
        } => answer(
            blocking(move || hub.turn_off_controller(project.as_deref(), machine)).await,
            Some(request),
        ),
        ClientMsg::SetPaused { paused, request } => {
            blocking(move || hub.set_paused(paused)).await;
            answer(Ok(()), Some(request))
        }
        // Without `controllers` the client never sees the controllers it would ask.
        ClientMsg::SummaryNow { request, .. } | ClientMsg::Allow { request, .. }
            if !wants_controllers =>
        {
            Some(error_for(NO_CONTROLLERS_FEATURE, Some(request)))
        }
        ClientMsg::SummaryNow { project, request } => answer(
            blocking(move || hub.summary_now(&project)).await,
            Some(request),
        ),
        ClientMsg::Allow { what, request } => {
            answer(blocking(move || hub.allow(what)).await, Some(request))
        }
    }
}

fn project_automation(
    hub: &Hub,
    project: &str,
    action: vilicus_protocol::automation::AutomationAction,
    request: RequestId,
    this_computer: bool,
) -> Result<ServerMsg, String> {
    use vilicus_protocol::automation::AutomationAction;
    let store = hub.controller_store();
    match action {
        AutomationAction::Factory { action } => {
            crate::controllers::factory::apply(hub, project, *action, this_computer)?;
            Ok(ServerMsg::Ok { request })
        }
        AutomationAction::Read => {
            let (controller, memory) = store.automation_memory(project)?;
            let managed = hub.claude().ok_or("Managed sessions unavailable")?;
            let mut context =
                managed.automation_context(project, controller, crate::claude::now_ms());
            context.memory = memory;
            Ok(ServerMsg::AutomationContext { request, context })
        }
        AutomationAction::Suggest => {
            let (session, _) = store.automation_memory(project)?;
            let session = session.ok_or("Project controller is not running")?;
            hub.queue_internal(
                session,
                vilicus_protocol::MessageFrom::Vilicus,
                "Suggest automations for this project now. Post the result in the project feed."
                    .into(),
            )?;
            Ok(ServerMsg::Ok { request })
        }
        AutomationAction::Record {
            controller,
            suggestion,
        } => {
            if !this_computer {
                return Err("Only the hosting controller can record a decision".into());
            }
            store.record_automation(
                project,
                controller,
                suggestion,
                hub.machine_id().unwrap_or_default(),
                hub.now(),
            )?;
            Ok(ServerMsg::Ok { request })
        }
    }
}

/// A project's directory environment can take time to load. Continue serving the connection
/// and correlate the spawn result with the original request once its host is ready.
fn spawn_requested(
    hub: Arc<Hub>,
    out: mpsc::Sender<ServerMsg>,
    req: SpawnRequest,
    request: Option<RequestId>,
    list_requests: Option<mpsc::Sender<ListRequest>>,
) {
    tokio::spawn(async move {
        let timing = crate::action_log::Action::start(
            vilicus_protocol::ActionSource::Helper,
            "spawn.complete",
        );
        // Without direnv there is nothing to queue for.
        let project = req.project.as_deref().filter(|_| !req.without_direnv);
        let result = match hub.start_slot(project).await {
            Ok(_slot) => {
                let spawn_hub = Arc::clone(&hub);
                blocking(move || spawn_hub.spawn(req)).await
            }
            Err(busy) => Err(busy.into()),
        };
        timing.finish(if result.is_ok() { "ok" } else { "error" });
        match (result, list_requests) {
            (Ok(session), Some(list_requests)) => {
                // The watch can still hold a snapshot from before the host started.
                hub.refresh_list().await;
                let _ = list_requests
                    .send(ListRequest::Spawned {
                        session: Box::new(session),
                        request,
                    })
                    .await;
            }
            (result, _) => {
                let _ = out.send(spawn_reply(result, request)).await;
            }
        }
    });
}

/// Why a connection other than this machine's own window can't ask to join.
const ASK_LOCAL_ONLY: &str = "only this machine's window can ask to join";
/// Why a connection other than this machine's own window can't reset its network.
const RESET_LOCAL_ONLY: &str = "only this machine's window can reset its network";
/// Why a token connection from another computer can't rename machines.
const RENAME_MEMBERS_ONLY: &str =
    "only this machine's window or a member's can rename the machines of this network";
/// Why a client that didn't announce `network` can't answer join requests.
const NO_NETWORK_FEATURE: &str = "This app doesn't support the machine network; update it";
/// Why a client that didn't announce `controllers` can't queue or drop messages, post to,
/// answer or dismiss in the feed, change the controllers' settings or the pause, or ask for a
/// summary or an allowance.
const NO_CONTROLLERS_FEATURE: &str = "This app doesn't support controllers; update it";
/// Why a client can't post as Vilicus: only the background part itself does.
const VILICUS_POSTS_ITSELF: &str = "Only Vilicus itself posts as Vilicus";

/// The reply to a spawn: the session, or why it didn't start.
fn spawn_reply(spawned: anyhow::Result<SessionInfo>, request: Option<RequestId>) -> ServerMsg {
    match spawned {
        Ok(session) => ServerMsg::Spawned { session, request },
        // A refusal or direnv's failure is a sentence for the user; anything else is a
        // failure to start.
        Err(e) => {
            if let Some(DirenvFailed(why)) = e.downcast_ref() {
                ServerMsg::Error {
                    message: why.clone(),
                    request,
                    direnv: true,
                }
            } else if let Some(Refused(why)) = e.downcast_ref() {
                error_for(why.clone(), request)
            } else {
                error_for(format!("spawn failed: {e:#}"), request)
            }
        }
    }
}

/// The reply to a project or task change: the error, or `ok` if the client gave a request id
/// (without one, success is silent).
fn answer(done: Result<(), String>, request: Option<RequestId>) -> Option<ServerMsg> {
    match done {
        Ok(()) => request.map(|request| ServerMsg::Ok { request }),
        Err(message) => Some(error_for(message, request)),
    }
}

/// [`answer`] for `set_project`: a missing folder is `folder_missing` for a client that
/// announced `project_folders` and gave a request id (it can confirm), else the old error.
fn set_project_reply(
    done: Result<ProjectInfo, SetError>,
    request: Option<RequestId>,
    project_folders: bool,
) -> Option<ServerMsg> {
    match (done, request) {
        (Err(SetError::FolderMissing(folder)), Some(request)) if project_folders => {
            Some(ServerMsg::FolderMissing { request, folder })
        }
        (done, request) => answer(done.map(|_| ()).map_err(SetError::into_message), request),
    }
}

/// Streams one session to one client: a snapshot, then output and size changes in order,
/// until the session is closed or its host is gone.
///
/// A full queue makes this wait rather than drop anything, so a slow client falls behind in
/// the session's stream without slowing the session or other clients. Once it has fallen out
/// of the stream it gets a fresh snapshot and continues from there, but no sooner than
/// `RESYNC_GAP` after its previous one. A host that gives no snapshot in time is asked again,
/// `RESYNC_GAP` later, for as long as the session is live.
async fn forward(
    id: Uuid,
    session: Weak<HostLink>,
    mut start: Attachment,
    out: mpsc::Sender<ServerMsg>,
) {
    // When `start` was taken (just before this task started, for the first one).
    let mut taken = Instant::now();
    loop {
        let snapshot = ServerMsg::Snapshot {
            id,
            cols: start.cols,
            rows: start.rows,
            data: start.snapshot,
        };
        if out.send(snapshot).await.is_err() {
            return;
        }
        let mut rx = start.rx;
        loop {
            let msg = match rx.recv().await {
                Ok(StreamItem::Output(data)) => ServerMsg::Output {
                    id,
                    data: data.to_vec(),
                },
                Ok(StreamItem::Resized { cols, rows }) => ServerMsg::Resized { id, cols, rows },
                Err(RecvError::Lagged(_)) => break,
                // The session is closed, or its host is gone.
                Err(RecvError::Closed) => return,
            };
            if out.send(msg).await.is_err() {
                return;
            }
        }
        // A client that keeps falling behind would otherwise ask for snapshots as fast as it
        // lags, and the host copies the whole screen for each one.
        sleep_until(taken + RESYNC_GAP).await;
        // `rx` lives until the new subscription exists, so another client attaching meanwhile
        // never finds the session without viewers and takes over its size.
        start = loop {
            taken = Instant::now();
            let s = session.clone();
            if let Some(start) = blocking(move || s.upgrade()?.resubscribe()).await {
                break start;
            }
            // Closed, or its host is gone: the viewer ends. A live session's host was only
            // slow to answer (likely right after heavy output): asked again.
            if !session.upgrade().is_some_and(|s| s.is_live()) {
                return;
            }
            sleep(RESYNC_GAP).await;
        };
    }
}

/// This connection's viewer tasks, one per attached session; aborted when dropped.
#[derive(Default)]
struct Viewers(HashMap<Uuid, JoinHandle<()>>);

impl Viewers {
    fn add(&mut self, id: Uuid, task: JoinHandle<()>) {
        // Tasks of closed sessions end by themselves.
        self.0.retain(|_, task| !task.is_finished());
        self.0.insert(id, task);
    }

    /// Ends the stream of session `id`, waiting until its subscription is dropped so that a
    /// following attach sees the right number of viewers.
    async fn stop(&mut self, id: Uuid) {
        if let Some(task) = self.0.remove(&id) {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for Viewers {
    fn drop(&mut self) {
        for task in self.0.values() {
            task.abort();
        }
    }
}

/// Runs `f` on the blocking pool: it may wait on a session host, direnv, `projects.toml` or
/// the membership file.
pub(crate) async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    spawn_blocking(f).await.expect("blocking task panicked")
}

pub(crate) fn text(msg: &ServerMsg) -> Message {
    Message::text(msg.to_json())
}

fn error(message: impl Into<String>) -> ServerMsg {
    error_for(message, None)
}

/// A client without `cron_schedules` drops `cron` when it saves the whole list: keep each
/// listed schedule's stored expression.
fn keep_cron(hub: &Hub, settings: &mut vilicus_protocol::ControllerSettings) {
    let Some(schedules) = settings.schedules.as_mut() else {
        return;
    };
    let wanted = settings.project.as_deref().map(crate::projects::key);
    let stored = hub
        .controllers_view()
        .0
        .into_iter()
        .find(|c| c.settings.project.as_deref().map(crate::projects::key) == wanted);
    let Some(stored) = stored.and_then(|c| c.settings.schedules) else {
        return;
    };
    for schedule in schedules {
        schedule.cron = stored
            .iter()
            .find(|old| old.id == schedule.id)
            .and_then(|old| old.cron.clone());
    }
}

fn error_for(message: impl Into<String>, request: Option<RequestId>) -> ServerMsg {
    ServerMsg::Error {
        message: message.into(),
        request,
        direnv: false,
    }
}

fn unknown(id: Uuid) -> ServerMsg {
    error(format!("unknown session {id}"))
}

#[cfg(test)]
mod tests {
    use std::io::{self, ErrorKind};

    use super::*;

    #[tokio::test]
    async fn a_session_shown_only_in_a_full_list_is_removed_by_the_next_update() {
        let session = SessionInfo {
            id: Uuid::from_u128(1),
            command: String::new(),
            cwd: String::new(),
            title: String::new(),
            started_at: 1,
            status: vilicus_protocol::SessionStatus::Running,
            cols: 80,
            rows: 24,
            project: None,
            task: None,
            claude: None,
            codex: None,
            busy: None,
        };
        let id = session.id;
        let (publisher, list) = watch::channel(vec![session.clone()]);
        let (request, requests) = mpsc::channel(1);
        let (out, mut replies) = mpsc::channel(1);
        // Force the full reply to be the first message that shows the session.
        request.send(ListRequest::Full).await.unwrap();
        let push = tokio::spawn(push_sessions(
            list,
            ListPush::Updates {
                sent: vec![],
                requests,
            },
            out,
        ));
        let received = async {
            assert_eq!(
                replies.recv().await,
                Some(ServerMsg::Sessions {
                    sessions: vec![session]
                })
            );
            publisher.send(vec![]).unwrap();
            assert_eq!(
                replies.recv().await,
                Some(ServerMsg::SessionUpdates {
                    changed: vec![],
                    gone: vec![id]
                })
            );
        };
        tokio::time::timeout(Duration::from_secs(3), received)
            .await
            .unwrap();
        drop(publisher);
        push.await.unwrap();
    }

    #[test]
    fn a_missing_folder_is_told_only_to_windows_that_know_it() {
        let missing = || Err(SetError::FolderMissing(r"C:\Work\New".into()));
        assert_eq!(
            set_project_reply(missing(), Some(4), true),
            Some(ServerMsg::FolderMissing {
                request: 4,
                folder: r"C:\Work\New".into(),
            })
        );
        assert_eq!(
            set_project_reply(missing(), Some(4), false),
            Some(error_for(r"Folder not found: C:\Work\New", Some(4)))
        );
        // Without a request id there is nothing to confirm: the old error.
        assert_eq!(
            set_project_reply(missing(), None, true),
            Some(error_for(r"Folder not found: C:\Work\New", None))
        );
        let refused = Err(SetError::Refused(
            "A project named Acme already exists".into(),
        ));
        assert_eq!(
            set_project_reply(refused, Some(5), true),
            Some(error_for("A project named Acme already exists", Some(5)))
        );
        let stored = ProjectInfo {
            description: String::new(),
            name: "Acme".into(),
            color: "#7C6CF2".into(),
            folder: r"C:\Work\New".into(),
            direnv: false,
        };
        assert_eq!(
            set_project_reply(Ok(stored.clone()), Some(6), true),
            Some(ServerMsg::Ok { request: 6 })
        );
        assert_eq!(set_project_reply(Ok(stored), None, true), None);
    }

    #[test]
    fn other_computers_never_use_up_the_places_to_log_in() {
        let logins = Arc::new(Logins::default());
        let ip = |n: u8| IpAddr::from([192, 0, 2, n]);
        let enter = |peer: IpAddr| logins.enter(peer, false);
        // One address gets its share, however it is written...
        let mut places: Vec<_> = (0..REMOTE_LOGINS_PER_IP).map(|_| enter(ip(1))).collect();
        assert!(places.iter().all(Option::is_some));
        assert!(enter(ip(1)).is_none());
        let IpAddr::V4(v4) = ip(1) else {
            unreachable!()
        };
        assert!(enter(v4.to_ipv6_mapped().into()).is_none());
        // ...and leaves room for others, up to the whole allowance.
        for n in 2..=(REMOTE_LOGINS / REMOTE_LOGINS_PER_IP) as u8 {
            places.extend((0..REMOTE_LOGINS_PER_IP).map(|_| enter(ip(n))));
        }
        assert_eq!(places.iter().flatten().count(), REMOTE_LOGINS);
        assert!(enter(ip(200)).is_none());
        // This computer has its own, also when it comes from its own address.
        let local: Vec<_> = (0..LOCAL_LOGINS)
            .map(|_| logins.enter(ip(9), true))
            .collect();
        assert!(local.iter().all(Option::is_some));
        assert!(logins.enter(ip(9), true).is_none());
        // A login that is over gives its place back.
        places.remove(0);
        assert!(enter(ip(1)).is_some());
        drop((places, local));
        let counts = logins.0.lock().unwrap();
        assert_eq!((counts.local, counts.remote.len()), (0, 0));
    }

    type Reports = Arc<Mutex<Vec<ErrorKind>>>;

    fn recorder() -> (Reports, impl FnMut(&io::Error) + Send + 'static) {
        let reports = Reports::default();
        let r = reports.clone();
        (reports, move |e: &io::Error| {
            r.lock().unwrap().push(e.kind())
        })
    }

    #[tokio::test]
    async fn listens_once_the_port_is_free() {
        let blocker = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = blocker.local_addr().unwrap();
        let (reports, report) = recorder();
        let task = tokio::spawn(listen(
            addr,
            Duration::from_millis(50),
            Duration::from_secs(300),
            report,
        ));
        sleep(Duration::from_millis(300)).await;
        assert!(!task.is_finished(), "gave up while the port was taken");
        drop(blocker);
        let listener = timeout(Duration::from_secs(5), task)
            .await
            .expect("listening once the port is free")
            .unwrap()
            .unwrap();
        assert_eq!(listener.local_addr().unwrap(), addr);
        // Reported once, not at every attempt.
        assert_eq!(*reports.lock().unwrap(), [ErrorKind::AddrInUse]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_missing_address_is_waited_for_and_reported_every_5_minutes() {
        // TEST-NET-1: never an address of this machine, like a VPN address before the VPN is up.
        let addr: SocketAddr = "192.0.2.1:7777".parse().unwrap();
        let (reports, report) = recorder();
        let waited = timeout(
            Duration::from_secs(601),
            listen(addr, LISTEN_RETRY, LISTEN_REPORT_EVERY, report),
        )
        .await;
        assert!(waited.is_err(), "stopped waiting: {waited:?}");
        // At 0 s, 300 s and 600 s.
        assert_eq!(*reports.lock().unwrap(), [ErrorKind::AddrNotAvailable; 3]);
    }

    /// A session whose fake host answers every snapshot request except those `ignore` picks
    /// (by their order, from 1) with `snapshot <n>`, and how many requests it has seen. Abort
    /// the host when done.
    fn fake_session(
        ignore: fn(u64) -> bool,
    ) -> (Arc<HostLink>, watch::Receiver<u64>, JoinHandle<()>) {
        use crate::channel::{CtlMsg, HostInfo, HostMsg};
        let (ctl, mut requests) = mpsc::unbounded_channel();
        let info = HostInfo {
            busy: None,
            command: "fake".into(),
            cwd: r"C:\".into(),
            started_at: 1,
            title: "t".into(),
            cols: 80,
            rows: 24,
            status: vilicus_protocol::SessionStatus::Running,
            project: None,
            task: None,
        };
        let link = Arc::new(HostLink::new(Uuid::new_v4(), info, ctl));
        let (seen_tx, seen) = watch::channel(0);
        let weak = Arc::downgrade(&link);
        let host = tokio::spawn(async move {
            let mut n = 0;
            while let Some(msg) = requests.recv().await {
                let CtlMsg::Snapshot { request } = msg else {
                    continue;
                };
                n += 1;
                seen_tx.send_replace(n);
                if !ignore(n)
                    && let Some(link) = weak.upgrade()
                {
                    link.on_msg(HostMsg::Snapshot {
                        request,
                        cols: 80,
                        rows: 24,
                        data: format!("snapshot {n}").into_bytes(),
                    });
                }
            }
        });
        (link, seen, host)
    }

    async fn viewer_queue(link: &Arc<HostLink>) -> mpsc::Receiver<ServerMsg> {
        let start = {
            let link = link.clone();
            spawn_blocking(move || link.attach(80, 24))
                .await
                .unwrap()
                .expect("the first snapshot")
        };
        let (out, queue) = mpsc::channel(1);
        tokio::spawn(forward(link.id(), Arc::downgrade(link), start, out));
        queue
    }

    /// A viewer of `link` that has fallen out of the session's stream: its queue holds one
    /// message and isn't read while more output comes than the stream keeps.
    async fn lagging_viewer(link: &Arc<HostLink>) -> mpsc::Receiver<ServerMsg> {
        let queue = viewer_queue(link).await;
        overflow_viewer_stream(link);
        queue
    }

    fn overflow_viewer_stream(link: &HostLink) {
        // The one-message viewer queue stays undrained while the 1024-item stream wraps.
        for _ in 0..2000 {
            link.on_msg(crate::channel::HostMsg::Output {
                data: b"x".to_vec(),
            });
        }
    }

    fn snapshot_data(msg: &ServerMsg) -> Option<&[u8]> {
        match msg {
            ServerMsg::Snapshot { data, .. } => Some(data),
            _ => None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn slow_viewer_gets_snapshots_at_most_every_500_ms() {
        let (link, _seen, host) = fake_session(|_| false);
        let mut previous_snapshot = None;
        let mut queue = lagging_viewer(&link).await;
        timeout(Duration::from_secs(15), async {
            for number in 1..=3 {
                loop {
                    let frame = queue.recv().await.expect("viewer ended before resync");
                    if let Some(data) = snapshot_data(&frame) {
                        assert_eq!(data, format!("snapshot {number}").as_bytes());
                        break;
                    }
                }
                let now = Instant::now();
                if let Some(previous) = previous_snapshot.replace(now) {
                    assert!(now.duration_since(previous) >= Duration::from_millis(500));
                }
                if number == 2 {
                    overflow_viewer_stream(&link);
                }
            }
        })
        .await
        .expect("viewer recovers from both overflows");
        host.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_blocked_viewer_resyncs_without_delaying_a_second_viewer() {
        let (link, _seen, host) = fake_session(|_| false);
        let mut slow = viewer_queue(&link).await;
        let mut fast = viewer_queue(&link).await;
        assert_eq!(
            snapshot_data(&fast.recv().await.unwrap()),
            Some(&b"snapshot 2"[..])
        );
        timeout(Duration::from_secs(5), async {
            for n in 0..2000u32 {
                let bytes = n.to_le_bytes().to_vec();
                link.on_msg(crate::channel::HostMsg::Output {
                    data: bytes.clone(),
                });
                assert!(
                    matches!(fast.recv().await, Some(ServerMsg::Output { data, .. }) if data == bytes)
                );
            }
            assert_eq!(
                snapshot_data(&slow.recv().await.unwrap()),
                Some(&b"snapshot 1"[..])
            );
            loop {
                let msg = slow.recv().await.expect("stalled viewer ended");
                if let Some(data) = snapshot_data(&msg) {
                    assert_eq!(data, b"snapshot 3");
                    break;
                }
            }
        })
        .await
        .expect("both viewers make progress");
        host.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_viewer_that_fell_behind_asks_a_slow_host_again() {
        // The first resync's request is never answered: it times out (10 s).
        let (link, seen, host) = fake_session(|n| n == 2);
        let mut queue = lagging_viewer(&link).await;
        let fresh = timeout(Duration::from_secs(30), async {
            while let Some(msg) = queue.recv().await {
                if let Some(data) = snapshot_data(&msg)
                    && data != b"snapshot 1"
                {
                    return Some(data.to_vec());
                }
            }
            None
        })
        .await
        .expect("an answer within 30 s");
        assert_eq!(
            fresh.as_deref(),
            Some(&b"snapshot 3"[..]),
            "the viewer ended instead of asking again"
        );
        assert_eq!(*seen.borrow(), 3);
        host.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_viewer_waiting_for_a_resync_ends_when_the_host_is_gone() {
        // Only the first snapshot is answered.
        let (link, mut seen, host) = fake_session(|n| n >= 2);
        let mut queue = lagging_viewer(&link).await;
        let drained = tokio::spawn(async move {
            let mut snapshots = 0;
            while let Some(msg) = queue.recv().await {
                snapshots += usize::from(snapshot_data(&msg).is_some());
            }
            snapshots
        });
        timeout(Duration::from_secs(30), seen.wait_for(|n| *n == 2))
            .await
            .expect("the viewer asks for a fresh snapshot")
            .unwrap();
        // The host's connection ends while the viewer waits for its snapshot.
        link.ended();
        let snapshots = timeout(Duration::from_secs(30), drained)
            .await
            .expect("the viewer ends")
            .unwrap();
        assert_eq!(snapshots, 1, "only the first snapshot was sent");
        host.abort();
    }

    fn ip(text: &str) -> std::net::IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn this_computer_is_loopback_or_the_address_it_was_reached_at() {
        let local = Some(ip("192.168.1.5"));
        assert!(is_this_computer(ip("127.0.0.1"), local));
        assert!(is_this_computer(ip("127.4.5.6"), None));
        assert!(is_this_computer(ip("::1"), local));
        // An IPv4 loopback connection on a dual-stack listener.
        assert!(is_this_computer(ip("::ffff:127.0.0.1"), None));
        // A window that connects to a specific `listen` address (a VPN address, say) from this
        // computer: the connection comes from that same address.
        assert!(is_this_computer(ip("192.168.1.5"), local));
        assert!(is_this_computer(ip("::ffff:192.168.1.5"), local));
        assert!(is_this_computer(
            ip("::ffff:192.168.1.5"),
            Some(ip("::ffff:192.168.1.5"))
        ));
        assert!(is_this_computer(ip("fd00::5"), Some(ip("fd00::5"))));
        // Another computer.
        assert!(!is_this_computer(ip("192.168.1.6"), local));
        assert!(!is_this_computer(ip("::ffff:192.168.1.6"), local));
        assert!(!is_this_computer(ip("10.0.0.5"), None));
        assert!(!is_this_computer(ip("fd00::6"), Some(ip("fd00::5"))));
    }

    #[test]
    fn a_network_of_one_takes_tokens_from_anywhere() {
        assert!(allows_token(false, true, false));
        assert!(allows_token(true, true, false));
    }

    #[test]
    fn a_member_refuses_remote_tokens_but_not_this_computers() {
        assert!(!allows_token(false, false, true));
        assert!(allows_token(true, false, true));
    }

    #[test]
    fn a_machine_that_had_members_refuses_remote_tokens_when_alone_again() {
        assert!(!allows_token(false, true, true));
        assert!(allows_token(true, true, true));
    }

    #[test]
    fn the_key_goes_only_to_this_computers_token_logins() {
        assert!(gets_key(true, false));
        assert!(!gets_key(false, false));
        // A window with the key has it already; and a relayed one may look local.
        assert!(!gets_key(true, true));
        assert!(!gets_key(false, true));
    }

    /// A hub accepting `t` whose network has another member besides this machine; `_dir`
    /// holds its membership file.
    fn member_hub() -> (Arc<Hub>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new(crate::HubConfig {
            token: "t".into(),
            hostname: "h".into(),
            shell: "sh".into(),
            network: Some(crate::network::NetworkConfig::new(
                dir.path().join("network.toml"),
                1,
            )),
            ..crate::HubConfig::default()
        });
        hub.network_mut(|s| {
            s.merge(&[vilicus_protocol::MemberInfo {
                id: Uuid::new_v4(),
                name: "other".into(),
                arch: None,
                addresses: vec![],
                rev: 1,
            }])
        });
        (hub, dir)
    }

    fn sock(text: &str) -> SocketAddr {
        text.parse().unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_remote_token_connection_ends_once_the_machine_has_members() {
        // A network of one: token logins from anywhere are taken.
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new(crate::HubConfig {
            token: "t".into(),
            hostname: "h".into(),
            shell: "sh".into(),
            network: Some(crate::network::NetworkConfig::new(
                dir.path().join("network.toml"),
                1,
            )),
            ..crate::HubConfig::default()
        });
        let watch = |this_computer: bool, secure: bool| {
            let hub = hub.clone();
            tokio::spawn(async move { until_tokens_refused(&hub, this_computer, secure).await })
        };
        let remote = watch(false, false);
        let local = watch(true, false);
        let keyed = watch(false, true);
        let keyed_local = watch(true, true);
        // Unrelated changes end nothing.
        hub.network_mut(|s| s.set_own_addresses(vec!["10.0.0.1:1".into()]));
        sleep(Duration::from_millis(300)).await;
        assert!(!remote.is_finished(), "ended while the machine was alone");
        // It joins a network (or lets a machine in): it has another member now.
        hub.network_mut(|s| {
            s.merge(&[vilicus_protocol::MemberInfo {
                id: Uuid::new_v4(),
                name: "other".into(),
                arch: None,
                addresses: vec![],
                rev: 1,
            }])
        });
        timeout(Duration::from_secs(10), remote)
            .await
            .expect("the remote token connection ends")
            .unwrap();
        // This computer's own windows, and connections with the key, stay.
        sleep(Duration::from_millis(300)).await;
        for (what, task) in [
            ("local", local),
            ("keyed", keyed),
            ("keyed local", keyed_local),
        ] {
            assert!(!task.is_finished(), "the {what} connection ended");
            task.abort();
        }
    }

    #[tokio::test]
    async fn a_join_connection_takes_nothing_but_join() {
        let join = PeerMsg::Join {
            machine_id: Uuid::nil(),
            name: "n".into(),
            arch: None,
            addresses: vec![],
            rev: 1,
        }
        .to_json();
        let auth = ClientMsg::Auth {
            token: String::new(),
            protocol: PROTOCOL_VERSION,
            client: "c".into(),
            features: vec![],
        }
        .to_json();
        let hello = PeerMsg::Hello {
            machine_id: Uuid::nil(),
            network_id: Uuid::nil(),
            members: vec![],
        }
        .to_json();
        assert!(matches!(
            SecureFirst::of(&join, true),
            Some(SecureFirst::Join(_))
        ));
        assert!(SecureFirst::of(&auth, true).is_none());
        assert!(SecureFirst::of(&hello, true).is_none());
        // And a member connection never asks to join.
        assert!(SecureFirst::of(&join, false).is_none());
        assert!(matches!(
            SecureFirst::of(&auth, false),
            Some(SecureFirst::Window { .. })
        ));
        assert!(matches!(
            SecureFirst::of(&hello, false),
            Some(SecureFirst::Peer(_))
        ));
    }

    #[test]
    fn a_member_tells_a_remote_token_login_to_use_the_key() {
        let (hub, _dir) = member_hub();
        let remote = sock("10.0.0.5:50000");
        let refused = check_token(&hub, remote, false, "t", PROTOCOL_VERSION)
            .expect_err("a remote token login to a member");
        assert_eq!(
            refused.reason,
            "this machine is in a network: connect with the network key"
        );
        assert_eq!(
            refused.log,
            "refused a token login from 10.0.0.5:50000: in a network"
        );
        // Without the token, nothing about the network is said.
        let refused =
            check_token(&hub, remote, false, "x", PROTOCOL_VERSION).expect_err("a wrong token");
        assert_eq!(refused.reason, "invalid token");
        // Its own window gets in, over loopback or over the address it listens on.
        let loopback = sock("127.0.0.1:50000");
        assert!(check_token(&hub, loopback, true, "t", PROTOCOL_VERSION).is_ok());
        let vpn = sock("100.64.1.2:50000");
        assert!(check_token(&hub, vpn, true, "t", PROTOCOL_VERSION).is_ok());
    }

    #[test]
    fn a_machine_that_had_members_takes_remote_tokens_no_more_after_a_reset() {
        let (hub, dir) = member_hub();
        let remote = sock("10.0.0.5:50000");
        hub.reset_network().unwrap();
        assert!(hub.is_alone());
        // A lost laptop holding this machine's token doesn't get back in.
        let refused = check_token(&hub, remote, false, "t", PROTOCOL_VERSION)
            .expect_err("a remote token login after a reset");
        assert_eq!(refused.reason, IN_A_NETWORK);
        assert!(check_token(&hub, sock("127.0.0.1:50000"), true, "t", PROTOCOL_VERSION).is_ok());
        // Nor after a restart.
        let again = Hub::new(crate::HubConfig {
            token: "t".into(),
            hostname: "h".into(),
            shell: "sh".into(),
            network: Some(crate::network::NetworkConfig::new(
                dir.path().join("network.toml"),
                1,
            )),
            ..crate::HubConfig::default()
        });
        assert!(again.is_alone());
        assert!(check_token(&again, remote, false, "t", PROTOCOL_VERSION).is_err());
        // A machine that never had members takes it (how today's machines get this build and
        // then ask to join).
        let other = tempfile::tempdir().unwrap();
        let fresh = Hub::new(crate::HubConfig {
            token: "t".into(),
            hostname: "h".into(),
            shell: "sh".into(),
            network: Some(crate::network::NetworkConfig::new(
                other.path().join("network.toml"),
                1,
            )),
            ..crate::HubConfig::default()
        });
        assert!(check_token(&fresh, remote, false, "t", PROTOCOL_VERSION).is_ok());
    }

    #[test]
    fn a_broken_network_file_refuses_remote_tokens_and_stays_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("network.toml");
        std::fs::write(&file, "garbage = [").unwrap();
        let hub = Hub::new(crate::HubConfig {
            token: "t".into(),
            hostname: "h".into(),
            shell: "sh".into(),
            network: Some(crate::network::NetworkConfig::new(file.clone(), 1)),
            ..crate::HubConfig::default()
        });
        // It may have been a member's: a lost laptop's copy of this token must not get in.
        assert!(!allows_token(false, hub.is_alone(), hub.was_member()));
        let remote = sock("10.0.0.5:50000");
        let refused = check_token(&hub, remote, false, "t", PROTOCOL_VERSION)
            .expect_err("a remote token login with a broken network file");
        assert_eq!(refused.reason, IN_A_NETWORK);
        // This computer's own window still gets in.
        assert!(check_token(&hub, sock("127.0.0.1:50000"), true, "t", PROTOCOL_VERSION).is_ok());
        // Nothing writes over the file.
        assert!(hub.reset_network().is_err());
        hub.network_mut(|_| true);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "garbage = [");
    }

    #[test]
    fn without_a_network_tokens_work_from_anywhere_as_before() {
        let hub = Hub::new(crate::HubConfig {
            token: "t".into(),
            hostname: "h".into(),
            shell: "sh".into(),
            ..crate::HubConfig::default()
        });
        assert!(check_token(&hub, sock("10.0.0.5:50000"), false, "t", PROTOCOL_VERSION).is_ok());
        let refused = check_token(&hub, sock("10.0.0.5:50000"), false, "x", PROTOCOL_VERSION)
            .expect_err("a wrong token");
        assert_eq!(refused.reason, "invalid token");
        assert_eq!(
            refused.log,
            "10.0.0.5:50000 failed to authenticate: invalid token"
        );
    }

    const MIB: usize = 1024 * 1024;

    /// A sink that keeps what it is sent.
    #[derive(Default)]
    struct Frames(Vec<Message>);

    impl Sink<Message> for Frames {
        type Error = std::convert::Infallible;

        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn start_send(self: std::pin::Pin<&mut Self>, frame: Message) -> Result<(), Self::Error> {
            self.get_mut().0.push(frame);
            Ok(())
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// A finished member handshake over an in-memory WebSocket: the server's writer and
    /// reader, and the client's sealer and opener.
    async fn secure_pair() -> (Writer, Reader, Sealer, Opener) {
        use tokio_tungstenite::tungstenite::protocol::Role;
        let (a, b) = tokio::io::duplex(64 * 1024);
        let mut client = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
        let mut server = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
        let key = NetworkKey::generate();
        let (client_end, server_end) = tokio::join!(
            vilicus_secure::initiate(&mut client, Mode::Member(&key)),
            async {
                let Some(Ok(Message::Binary(first))) = server.next().await else {
                    panic!("no Binary first frame");
                };
                respond(&mut server, &first, Mode::Member(&key)).await
            }
        );
        let (sealer, opener) = server_end.unwrap().into_halves();
        let (client_sealer, client_opener) = client_end.unwrap().into_halves();
        (
            Writer::Secure(sealer),
            Reader::Secure(opener),
            client_sealer,
            client_opener,
        )
    }

    /// Opens all the frames of one message.
    fn open_all(opener: &mut Opener, frames: Vec<Message>) -> ServerMsg {
        let mut text = None;
        for frame in frames {
            let Message::Binary(frame) = frame else {
                panic!("a Text frame on a secure connection");
            };
            text = opener.open(&frame).unwrap();
        }
        ServerMsg::from_json(&text.expect("a whole message")).unwrap()
    }

    fn big_snapshot(len: usize) -> ServerMsg {
        ServerMsg::Snapshot {
            id: Uuid::nil(),
            cols: 80,
            rows: 24,
            data: vec![b'x'; len],
        }
    }

    #[tokio::test]
    async fn a_secure_viewer_gets_a_snapshot_over_4_mib() {
        let (mut writer, _, _, mut opener) = secure_pair().await;
        // About 6.7 MiB of JSON.
        let big = big_snapshot(5 * MIB);
        let (mut sent, mut warned) = (Frames::default(), false);
        assert!(
            feed(
                &mut sent,
                &mut writer,
                &big,
                sock("10.0.0.5:1"),
                &mut warned
            )
            .await
        );
        assert!(!warned);
        // Not `assert_eq`: a failure would print megabytes.
        assert!(open_all(&mut opener, sent.0) == big, "the snapshot changed");
    }

    #[tokio::test]
    async fn a_message_too_large_to_seal_becomes_an_error() {
        let (mut writer, _, _, mut opener) = secure_pair().await;
        // About 17.3 MiB of JSON.
        let huge = big_snapshot(13 * MIB);
        let mib = huge.to_json().len().div_ceil(MIB);
        let (mut sent, mut warned) = (Frames::default(), false);
        assert!(
            feed(
                &mut sent,
                &mut writer,
                &huge,
                sock("10.0.0.5:1"),
                &mut warned
            )
            .await
        );
        assert!(warned);
        match open_all(&mut opener, sent.0) {
            ServerMsg::Error {
                message,
                request: None,
                ..
            } => assert_eq!(message, format!("a screen too large to send: {mib} MiB")),
            _ => panic!("expected an error"),
        }
        // The connection goes on.
        let (mut sent, ok) = (Frames::default(), ServerMsg::Ok { request: 1 });
        assert!(feed(&mut sent, &mut writer, &ok, sock("10.0.0.5:1"), &mut warned).await);
        assert_eq!(open_all(&mut opener, sent.0), ok);
    }

    #[tokio::test]
    async fn a_secure_client_message_over_4_mib_is_refused() {
        let (_, mut reader, mut sealer, _) = secure_pair().await;
        let input = |len| ClientMsg::Input {
            id: Uuid::nil(),
            data: vec![b'x'; len],
        };
        // Just under 4 MiB of JSON: read.
        let fits = input(3 * MIB - 1024).to_json();
        assert!(fits.len() < MAX_MESSAGE);
        let mut read = None;
        for frame in sealer.seal(&fits).unwrap() {
            read = reader.read(frame).unwrap();
        }
        assert!(matches!(read, Some(Ok(ClientMsg::Input { .. }))));
        // Just over: refused, though a secure connection could carry it.
        let over = input(3 * MIB + 1024).to_json();
        assert!(over.len() > MAX_MESSAGE);
        let mut frames = sealer.seal(&over).unwrap();
        let last = frames.pop().unwrap();
        for frame in frames {
            assert!(matches!(reader.read(frame), Ok(None)));
        }
        assert!(matches!(reader.read(last), Err(SecureError::TooLarge)));
    }

    /// An in-memory WebSocket stands in for a relayed stream: never a TCP connection.
    impl Transport for WebSocketStream<tokio::io::DuplexStream> {
        fn into_socket(self) -> Result<Ws, Self> {
            Err(self)
        }
    }

    /// A relayed origin: stream 2 from some member.
    fn relayed() -> Origin {
        Origin {
            peer: Peer::Relayed {
                via: Uuid::from_u128(7),
                stream: 2,
            },
            this_computer: false,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn idle_logins_close_at_the_auth_deadline() {
        use tokio_tungstenite::tungstenite::protocol::Role;
        let (hub, _dir) = member_hub();
        let key = hub.network_key().unwrap();
        for secure in [false, true] {
            let (a, b) = tokio::io::duplex(64 * 1024);
            let mut client = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
            let server = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
            let deadline = Instant::now() + AUTH_DEADLINE;
            let hub = hub.clone();
            let serving = tokio::spawn(async move {
                let origin = Origin {
                    peer: Peer::Socket(sock("127.0.0.1:50000")),
                    this_computer: true,
                };
                authenticate(server, origin, &hub, deadline).await.is_none()
            });
            if secure {
                vilicus_secure::initiate(&mut client, Mode::Member(&key))
                    .await
                    .unwrap();
            }
            let tick = Duration::from_millis(1);
            assert!(timeout_at(deadline - tick, client.next()).await.is_err());
            assert!(matches!(
                timeout_at(deadline + tick, client.next()).await,
                Ok(Some(Ok(Message::Close(_))))
            ));
            drop(client);
            assert!(serving.await.unwrap());
        }
    }

    #[tokio::test]
    async fn a_relayed_connection_never_logs_in_with_a_token() {
        use tokio_tungstenite::tungstenite::protocol::Role;
        let (member, _dir) = member_hub();
        // A machine that never had members takes tokens from other computers, but not
        // through a relay either.
        let dir = tempfile::tempdir().unwrap();
        let lone = Hub::new(crate::HubConfig {
            token: "t".into(),
            hostname: "h".into(),
            shell: "sh".into(),
            network: Some(crate::network::NetworkConfig::new(
                dir.path().join("network.toml"),
                1,
            )),
            ..crate::HubConfig::default()
        });
        assert!(lone.is_alone() && !lone.was_member());
        let auth = ClientMsg::Auth {
            token: "t".into(),
            protocol: PROTOCOL_VERSION,
            client: "c".into(),
            features: vec![],
        };
        let relay = ClientMsg::Relay {
            to: Uuid::from_u128(9),
            token: "t".into(),
        };
        // The right token, as a Text first message: refused, as is a relay through a relay.
        let cases = [
            (&member, auth.clone()),
            (&lone, auth),
            (&member, relay.clone()),
            (&lone, relay),
        ];
        for (hub, first) in cases {
            let (a, b) = tokio::io::duplex(64 * 1024);
            let mut client = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
            let server = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
            let hub = Arc::clone(hub);
            let serving = tokio::spawn(async move {
                let deadline = Instant::now() + AUTH_DEADLINE;
                authenticate(server, relayed(), &hub, deadline)
                    .await
                    .is_none()
            });
            client.send(Message::text(first.to_json())).await.unwrap();
            match client.next().await {
                Some(Ok(Message::Text(text))) => assert_eq!(
                    ServerMsg::from_json(text.as_str()).unwrap(),
                    ServerMsg::AuthFailed {
                        reason: RELAYED_NEEDS_KEY.into()
                    }
                ),
                other => panic!("expected auth_failed, got {other:?}"),
            }
            // Reading answers the close.
            while let Some(Ok(_)) = client.next().await {}
            assert!(
                timeout(Duration::from_secs(10), serving)
                    .await
                    .unwrap()
                    .unwrap(),
                "a relayed connection got in"
            );
        }
    }

    #[test]
    fn a_relay_needs_this_computer_and_the_token() {
        let (hub, _dir) = member_hub();
        let origin = |this_computer| Origin {
            peer: Peer::Socket(sock("10.0.0.5:50000")),
            this_computer,
        };
        let refused = check_relay(&hub, origin(true), "x").expect_err("a wrong token");
        assert_eq!(refused.reason, "invalid token");
        // Another computer, with the token: still refused (and told so only with the token).
        let refused = check_relay(&hub, origin(false), "t").expect_err("another computer");
        assert_eq!(refused.reason, RELAY_LOCAL_ONLY);
        assert_eq!(
            check_relay(&hub, origin(false), "x")
                .err()
                .map(|r| r.reason),
            Some("invalid token".to_owned())
        );
        // This computer (loopback, or the address it was reached at), with the token.
        assert!(check_relay(&hub, origin(true), "t").is_ok());
        // A relayed connection is never this computer.
        assert!(check_relay(&hub, relayed(), "t").is_err());
        assert!(!gets_key(relayed().this_computer, false));
        // No log line ever carries a token.
        for refusal in [
            check_relay(&hub, origin(true), "s3cr3t").unwrap_err(),
            check_relay(&hub, origin(false), "t").unwrap_err(),
        ] {
            assert!(!refusal.log.contains("s3cr3t") && !refusal.log.contains(" t "));
        }
        assert_eq!(
            relayed().peer.to_string(),
            "stream 2 relayed by 00000000-0000-0000-0000-000000000007"
        );
    }

    #[test]
    fn only_a_missing_or_taken_address_is_waited_for() {
        assert!(worth_waiting(&ErrorKind::AddrNotAvailable.into()));
        assert!(worth_waiting(&ErrorKind::AddrInUse.into()));
        assert!(!worth_waiting(&ErrorKind::PermissionDenied.into()));
        assert!(!worth_waiting(&ErrorKind::InvalidInput.into()));
    }
}
