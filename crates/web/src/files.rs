//! One file from the page to a session's computer, or from there to the page, over a WebSocket of
//! its own: the gateway passes the bytes on and keeps none of them.

use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt, stream::SplitSink, stream::SplitStream};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::time::{sleep, timeout};
use vilicus_client::{SessionInfo, transfer::Route};
use vilicus_helper::action_log::{Action, ActionSource};
use vilicus_protocol::UPLOAD_PIECE;

/// The largest message a page sends: one piece of a file.
pub const MAX_MESSAGE: usize = UPLOAD_PIECE;

/// The page holds a download in memory until it is saved.
const MAX_DOWNLOAD: u64 = 200 * 1024 * 1024;

/// How long the page may leave a transfer waiting (a locked phone) before it is given up.
const IDLE: Duration = Duration::from_secs(60);

/// The page's first message. An upload's bytes follow in binary messages.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Ask {
    Upload { name: String, size: u64 },
    Download { path: String },
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Tell<'a> {
    /// The session's computer has the upload's first `offset` bytes.
    Ready {
        offset: u64,
    },
    /// The upload is complete: its full path on the session's computer.
    Stored {
        path: &'a str,
    },
    /// The download's bytes follow in binary messages, then `Done`.
    File {
        name: &'a str,
        size: u64,
    },
    Done,
    Failed {
        reason: &'a str,
    },
}

type Page = SplitSink<WebSocket, Message>;

pub async fn transfer(
    socket: WebSocket,
    route: Route,
    session: SessionInfo,
    authorized: impl Fn() -> bool,
) {
    let (mut page, mut from) = socket.split();
    let mut timing = None;
    let result = {
        let work = async {
            let Some(Message::Text(ask)) = next(&mut from).await? else {
                return Err("Expected a file request".to_owned());
            };
            match serde_json::from_str(&ask) {
                Ok(Ask::Upload { name, size }) => {
                    timing = Some(Action::start(ActionSource::Web, "file.upload"));
                    upload(&mut page, &mut from, &route, &session, &name, size).await
                }
                Ok(Ask::Download { path }) => {
                    timing = Some(Action::start(ActionSource::Web, "file.download"));
                    tokio::select! {
                        sent = download(&mut page, &route, &session, path) => sent,
                        () = gone(&mut from) => Err(CLOSED.to_owned()),
                    }
                }
                Err(_) => Err("Expected a file request".to_owned()),
            }
        };
        let revoked = async {
            while authorized() {
                sleep(Duration::from_secs(1)).await;
            }
        };
        tokio::select! {
            biased;
            () = revoked => Err("This device is no longer paired".to_owned()),
            result = work => result,
        }
    };
    if let Some(timing) = timing {
        timing.finish(if result.is_ok() { "ok" } else { "failed" });
    }
    if let Err(reason) = &result {
        let _ = tell(&mut page, &Tell::Failed { reason }).await;
    }
    let _ = timeout(Duration::from_secs(5), async {
        let _ = page.close().await;
        // Pieces still on their way: closing with them unread could reset the connection before
        // the page has the reason.
        gone(&mut from).await;
    })
    .await;
}

const CLOSED: &str = "The page closed the transfer";

async fn upload(
    page: &mut Page,
    from: &mut SplitStream<WebSocket>,
    route: &Route,
    session: &SessionInfo,
    name: &str,
    size: u64,
) -> Result<(), String> {
    let mut to = route.sending().await?;
    to.create(session.id, name, size).await?;
    let mut offset = 0;
    tell(page, &Tell::Ready { offset }).await?;
    while offset < size {
        match next(from).await? {
            Some(Message::Binary(data)) if !data.is_empty() => {
                offset = to.write(data.into()).await?;
                tell(page, &Tell::Ready { offset }).await?;
            }
            Some(_) => return Err("Expected the file's bytes".into()),
            None => return Err(CLOSED.into()),
        }
    }
    let path = to.finish().await?;
    tell(page, &Tell::Stored { path: &path }).await
}

async fn download(
    page: &mut Page,
    route: &Route,
    session: &SessionInfo,
    path: String,
) -> Result<(), String> {
    let launch = session.cwd.clone();
    let mut file = route.receiving(session.id, path, launch).await?;
    let (name, size) = (file.name.clone(), file.size);
    if size > MAX_DOWNLOAD {
        return Err(format!(
            "{name} is {} MB. This page can download files of up to {} MB.",
            size.div_ceil(1024 * 1024),
            MAX_DOWNLOAD / (1024 * 1024)
        ));
    }
    tell(page, &Tell::File { name: &name, size }).await?;
    while let Some(data) = file.read().await? {
        send(page, Message::Binary(data.into())).await?;
    }
    tell(page, &Tell::Done).await
}

/// The page's next message; `None` when it closed the connection.
async fn next(from: &mut SplitStream<WebSocket>) -> Result<Option<Message>, String> {
    loop {
        let message = timeout(IDLE, from.next())
            .await
            .map_err(|_| "The page stopped sending".to_owned())?;
        match message {
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            Some(Ok(Message::Close(_)) | Err(_)) | None => return Ok(None),
            Some(Ok(message)) => return Ok(Some(message)),
        }
    }
}

/// Returns once the page closed the connection. It has nothing to say during a download.
async fn gone(from: &mut SplitStream<WebSocket>) {
    while let Some(Ok(message)) = from.next().await {
        if matches!(message, Message::Close(_)) {
            return;
        }
    }
}

async fn tell(page: &mut Page, message: &Tell<'_>) -> Result<(), String> {
    let text = serde_json::to_string(message).map_err(|e| e.to_string())?;
    send(page, Message::Text(text.into())).await
}

async fn send(page: &mut Page, message: Message) -> Result<(), String> {
    match timeout(IDLE, page.send(message)).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(CLOSED.into()),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::SocketAddr,
        path::Path,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
    };

    use axum::{Router, extract::ws::WebSocketUpgrade, routing::get};
    use serde_json::{Value, json};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::{
        MaybeTlsStream, WebSocketStream, connect_async,
        tungstenite::{self, Message as Frame, client::IntoClientRequest},
    };
    use vilicus_client::Uuid;
    use vilicus_helper::{Hub, HubConfig, shell::default_shell};

    use super::*;
    use crate::{Gateway, Shared, fleet::Fleet, origin, origin::Origins, roaming};

    const TOKEN: &str = "test-token-0123456789abcdef";
    type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

    /// A gateway without TLS, its helper and a session running in `folder`.
    struct Desk {
        hub: Arc<Hub>,
        gateway: Shared,
        address: SocketAddr,
        session: Uuid,
        folder: tempfile::TempDir,
        _settings: tempfile::TempDir,
    }

    impl Drop for Desk {
        fn drop(&mut self) {
            self.hub.end_all();
        }
    }

    async fn desk() -> Desk {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let helper = listener.local_addr().unwrap();
        let hub = Hub::new(HubConfig {
            token: TOKEN.into(),
            hostname: "desk".into(),
            shell: default_shell(),
            ..Default::default()
        });
        tokio::spawn(vilicus_helper::serve(listener, hub.clone()));
        let settings = tempfile::tempdir().unwrap();
        let dir = settings.path();
        std::fs::write(
            dir.join("helper.toml"),
            format!("token = '{TOKEN}'\nlisten = '{helper}'"),
        )
        .unwrap();
        let folder = tempfile::tempdir().unwrap();
        let config = vilicus_client::machines::local_machine(
            Some(&helper.to_string()),
            TOKEN.into(),
            "desk".into(),
        );
        let client = vilicus_client::Client::new(vec![config], Arc::new(|| {}));
        while !matches!(
            client.lock(0).conn,
            vilicus_client::ConnState::Connected { .. }
        ) {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        client.spawn(0, "", folder.path().to_str(), 80, 24);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let gateway = Arc::new(Gateway {
            origins: Origins {
                direct: origin::direct(address),
                named: None,
            },
            roaming: Mutex::new(roaming::Roaming::load(dir, dir, address, "card", None).unwrap()),
            fleet: Fleet::start(dir).unwrap(),
            cookie: "test".into(),
        });
        let app = crate::routes(gateway.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let mut session = None;
        for _ in 0..600 {
            session = client.lock(0).spawned;
            if session.is_some_and(|id| gateway.fleet.files(id).is_some()) {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
        Desk {
            hub,
            gateway,
            address,
            session: session.expect("the session started"),
            folder,
            _settings: settings,
        }
    }

    impl Desk {
        async fn connect_as(
            &self,
            session: Uuid,
            cookie: &str,
            origin: &str,
        ) -> Result<Socket, tungstenite::Error> {
            let url = format!("ws://{}/api/session/{session}/files", self.address);
            let mut request = url.into_client_request().unwrap();
            let headers = request.headers_mut();
            headers.insert("cookie", cookie.parse().unwrap());
            headers.insert("origin", origin.parse().unwrap());
            Ok(connect_async(request).await?.0)
        }

        async fn ask(&self, ask: Value) -> Socket {
            let origin = format!("https://{}", self.address);
            let mut socket = self
                .connect_as(self.session, "__Host-vilicus=test", &origin)
                .await
                .unwrap();
            socket.send(Frame::text(ask.to_string())).await.unwrap();
            socket
        }

        async fn upload(&self, name: &str, data: &[u8]) -> String {
            let ask = json!({"type": "upload", "name": name, "size": data.len()});
            let mut socket = self.ask(ask).await;
            assert_eq!(
                told(&mut socket).await,
                json!({"type": "ready", "offset": 0})
            );
            let mut offset = 0;
            for piece in data.chunks(MAX_MESSAGE) {
                socket.send(Frame::binary(piece.to_vec())).await.unwrap();
                offset += piece.len();
                let ready = json!({"type": "ready", "offset": offset});
                assert_eq!(told(&mut socket).await, ready);
            }
            let stored = told(&mut socket).await;
            assert_eq!(stored["type"], "stored", "{stored}");
            stored["path"].as_str().unwrap().to_owned()
        }

        /// The file, or why it can't be downloaded.
        async fn download(&self, path: &str) -> Result<(String, Vec<u8>), String> {
            let mut socket = self.ask(json!({"type": "download", "path": path})).await;
            let file = told(&mut socket).await;
            if file["type"] == "failed" {
                return Err(file["reason"].as_str().unwrap().to_owned());
            }
            let mut data = Vec::new();
            loop {
                match frame(&mut socket).await {
                    Frame::Binary(more) => data.extend_from_slice(&more),
                    Frame::Text(end) => {
                        assert_eq!(end.as_str(), r#"{"type":"done"}"#);
                        assert_eq!(file["size"], data.len());
                        return Ok((file["name"].as_str().unwrap().to_owned(), data));
                    }
                    other => panic!("{other:?}"),
                }
            }
        }
    }

    async fn frame(socket: &mut Socket) -> Frame {
        let frame = timeout(Duration::from_secs(30), socket.next()).await;
        frame.expect("an answer").expect("a message").unwrap()
    }

    async fn told(socket: &mut Socket) -> Value {
        serde_json::from_str(frame(socket).await.to_text().unwrap()).unwrap()
    }

    /// Names in the upload folder, without the ignore file.
    fn uploads(folder: &Path) -> Vec<String> {
        let entries = folder.join("upload").join("Unnamed session").read_dir();
        let names = entries.unwrap().map(|e| e.unwrap().file_name());
        let mut names: Vec<_> = names.map(|n| n.into_string().unwrap()).collect();
        names.retain(|n| n != ".gitignore");
        names.sort();
        names
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn files_go_to_the_sessions_folder_and_come_back_unchanged() {
        let desk = desk().await;
        let there = desk.folder.path().join("upload").join("Unnamed session");
        let photo: Vec<u8> = (0..700_000).map(|i| (i % 251) as u8).collect();
        for (name, data, stored) in [
            ("a photo.jpg", &photo[..], "a photo.jpg"),
            // A second one of that name replaces nothing.
            ("a photo.jpg", b"new", "a photo (1).jpg"),
            ("empty", b"", "empty"),
        ] {
            let path = desk.upload(name, data).await;
            assert_eq!(Path::new(&path), there.join(stored));
            assert_eq!(std::fs::read(&path).unwrap(), data);
            let full = desk.download(&path).await;
            assert_eq!(full, Ok((stored.to_owned(), data.to_vec())));
        }
        let relative = desk.download("upload/Unnamed session/a photo.jpg").await;
        assert_eq!(relative, Ok(("a photo.jpg".to_owned(), photo)));
        let missing = desk.download("missing.txt").await.unwrap_err();
        assert!(missing.contains("missing.txt: "), "{missing}");
        let large = desk.folder.path().join("large.bin");
        let file = std::fs::File::create(large).unwrap();
        file.set_len(MAX_DOWNLOAD + 1).unwrap();
        let refused = desk.download("large.bin").await.unwrap_err();
        assert!(
            refused.contains("201 MB") && refused.contains("200 MB"),
            "{refused}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_transfer_needs_a_paired_device_and_a_session() {
        let desk = desk().await;
        let origin = format!("https://{}", desk.address);
        let paired = "__Host-vilicus=test";
        for (session, cookie, origin, status) in [
            (desk.session, "", origin.as_str(), 401),
            (desk.session, paired, "https://other.example", 401),
            (Uuid::new_v4(), paired, origin.as_str(), 404),
        ] {
            match desk.connect_as(session, cookie, origin).await {
                Err(tungstenite::Error::Http(r)) => assert_eq!(r.status(), status),
                other => panic!("{status}: {:?}", other.map(drop)),
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_interrupted_upload_leaves_nothing() {
        let desk = desk().await;
        let ask = json!({"type": "upload", "name": "a.bin", "size": 1000});
        let begun = async |mut socket: Socket| {
            told(&mut socket).await;
            socket.send(Frame::binary(vec![1; 500])).await.unwrap();
            assert_eq!(told(&mut socket).await["offset"], 500);
            assert_eq!(uploads(desk.folder.path()).len(), 1, "the partial file");
            socket
        };
        let gone = async || {
            for _ in 0..600 {
                if uploads(desk.folder.path()).is_empty() {
                    return;
                }
                sleep(Duration::from_millis(50)).await;
            }
            panic!("left behind: {:?}", uploads(desk.folder.path()));
        };
        // The page is closed or the connection lost.
        drop(begun(desk.ask(ask.clone()).await).await);
        gone().await;
        // More than was announced.
        let mut socket = begun(desk.ask(ask.clone()).await).await;
        socket.send(Frame::binary(vec![1; 501])).await.unwrap();
        for _ in 0..3 {
            let ahead = Frame::binary(vec![1; MAX_MESSAGE]);
            socket.send(ahead).await.unwrap();
        }
        // The page reads the reason only after the gateway had time to close.
        sleep(Duration::from_millis(300)).await;
        assert_eq!(told(&mut socket).await["type"], "failed");
        gone().await;

        // The phone's pairing is removed meanwhile.
        let paired = Arc::new(AtomicBool::new(true));
        let (gateway, session, flag) = (desk.gateway.clone(), desk.session, paired.clone());
        let app = Router::new().route(
            "/",
            get(move |ws: WebSocketUpgrade| async move {
                let (route, info) = gateway.fleet.files(session).unwrap();
                ws.on_upgrade(move |s| {
                    transfer(s, route, info, move || flag.load(Ordering::SeqCst))
                })
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let (mut socket, _) = connect_async(url).await.unwrap();
        socket.send(Frame::text(ask.to_string())).await.unwrap();
        let mut socket = begun(socket).await;
        paired.store(false, Ordering::SeqCst);
        let told = told(&mut socket).await;
        assert!(
            told["reason"].as_str().unwrap().contains("paired"),
            "{told}"
        );
        gone().await;
    }
}
