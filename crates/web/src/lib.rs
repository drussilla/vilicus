mod files;
mod fleet;
mod follow;
mod origin;
mod pairing;
mod roaming;
mod terminal;

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path as RoutePath, Request, State, ws::WebSocketUpgrade},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use fleet::Fleet;
use origin::{Destination, Origins};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fs,
    net::{SocketAddr, TcpListener},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::watch;
use vilicus_client::Uuid;
use vilicus_protocol::WebUiStatus;

struct Gateway {
    roaming: Mutex<roaming::Roaming>,
    fleet: Arc<Fleet>,
    origins: Origins,
    cookie: String,
}
type Shared = Arc<Gateway>;

// Keep the bytes served to browsers and hashed for the offline cache together.
const ICONS: &[(&str, &str, &[u8])] = &[
    (
        "/icon.svg",
        "image/svg+xml",
        vilicus_helper::icon::SVG.as_bytes(),
    ),
    (
        "/favicon.ico",
        "image/x-icon",
        include_bytes!("../../../assets/icons/vilicus.ico"),
    ),
    (
        "/apple-touch-icon.png",
        "image/png",
        include_bytes!("../../../assets/icons/vilicus-180.png"),
    ),
    (
        "/icon-192.png",
        "image/png",
        include_bytes!("../../../assets/icons/vilicus-192.png"),
    ),
    (
        "/icon-512.png",
        "image/png",
        include_bytes!("../../../assets/icons/vilicus-512.png"),
    ),
];

fn icon_routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    let mut routes = Router::new();
    for &(path, mime, bytes) in ICONS {
        routes = routes.route(
            path,
            get(move || async move { ([(header::CONTENT_TYPE, mime)], bytes) }),
        );
    }
    routes
}

#[cfg(windows)]
fn gateway_dirs() -> Result<(PathBuf, PathBuf)> {
    let dir =
        PathBuf::from(std::env::var_os("APPDATA").context("Missing APPDATA")?).join("vilicus");
    let web_dir = PathBuf::from(std::env::var_os("LOCALAPPDATA").context("Missing LOCALAPPDATA")?)
        .join("vilicus/web");
    fs::create_dir_all(&web_dir)?;
    Ok((dir, web_dir))
}

#[cfg(unix)]
fn gateway_dirs() -> Result<(PathBuf, PathBuf)> {
    use std::os::unix::fs::DirBuilderExt;

    let dir = vilicus_helper::config::config_dir();
    let web_dir = vilicus_helper::log::default_file().with_file_name("web");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&web_dir)?;
    Ok((dir, web_dir))
}

fn address(value: &str) -> Result<SocketAddr> {
    let listen: SocketAddr = value.parse().context("Expected a LAN or VPN IP:PORT")?;
    ensure!(
        !listen.ip().is_unspecified() && listen.port() != 0,
        "Choose a specific interface address and port"
    );
    Ok(listen)
}

fn configured(path: &Path) -> Result<Option<SocketAddr>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(address(text.trim())?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).context("Reading the web UI address"),
    }
}

/// Shared by the desktop window and the CLI. The background part watches this setting.
pub fn configure(listen: Option<&str>) -> Result<()> {
    let listen = listen.map(|value| address(value.trim())).transpose()?;
    save_listen(
        &vilicus_helper::config::config_dir().join("web-listen"),
        listen,
    )
}

fn save_listen(path: &Path, listen: Option<SocketAddr>) -> Result<()> {
    save_setting(path, listen.map(|s| s.to_string()))
}

fn read_origin(dir: &Path) -> Result<Option<String>> {
    match fs::read_to_string(dir.join("web-origin")) {
        Ok(text) => origin::parse(&text).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).context("Reading the web UI origin"),
    }
}

/// Keep the URL independent of the listener, including across DHCP moves.
pub fn configure_origin(value: Option<&str>) -> Result<()> {
    save_setting(
        &vilicus_helper::config::config_dir().join("web-origin"),
        value.map(origin::parse).transpose()?,
    )
}

fn save_setting(path: &Path, value: Option<String>) -> Result<()> {
    if let Some(value) = value {
        let dir = path.parent().context("Missing settings directory")?;
        fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        std::io::Write::write_all(&mut file, value.as_bytes())?;
        file.persist(path)?;
    } else if let Err(e) = fs::remove_file(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(e.into());
    }
    Ok(())
}

fn card_name(listen: SocketAddr) -> String {
    format!(
        "pair-{}-{}.html",
        listen.ip().to_string().replace(':', "_"),
        listen.port()
    )
}

pub fn pairing_card(listen: SocketAddr) -> Result<PathBuf> {
    Ok(gateway_dirs()?.1.join(card_name(listen)))
}

pub fn cli(mut args: impl Iterator<Item = String>) -> Result<()> {
    let usage = "Usage: vilicus web [IP:PORT | --enable IP:PORT | --disable | --origin https://HOST[:PORT] | --clear-origin | --devices IP:PORT | --revoke IP:PORT PHONE_ID]";
    let first = args.next().unwrap_or_else(|| "127.0.0.1:7780".into());
    if matches!(first.as_str(), "-h" | "--help") {
        println!("{usage}");
        return Ok(());
    }
    if first == "--origin" || first == "--clear-origin" {
        let value = (first == "--origin")
            .then(|| args.next().context(usage))
            .transpose()?;
        ensure!(args.next().is_none(), "{usage}");
        return configure_origin(value.as_deref());
    }
    if first == "--devices" || first == "--revoke" {
        let state = gateway_dirs()?.1;
        let listen = address(&args.next().context(usage)?)?;
        if first == "--revoke" {
            let id = args.next().context(usage)?;
            ensure!(args.next().is_none(), "{usage}");
            roaming::Roaming::revoke(&state, listen, &id)?;
        } else {
            ensure!(args.next().is_none(), "{usage}");
            for id in roaming::Roaming::list_devices(&state, listen)? {
                println!("{id}");
            }
        }
        return Ok(());
    }
    if first == "--enable" || first == "--disable" {
        let listen = (first == "--enable")
            .then(|| args.next().context(usage))
            .transpose()?;
        ensure!(args.next().is_none(), "{usage}");
        return configure(listen.as_deref());
    }
    let listen = address(&first)?;
    ensure!(args.next().is_none(), "{usage}");
    let (dir, web_dir) = gateway_dirs()?;
    tokio::runtime::Runtime::new()?.block_on(serve(
        listen,
        &dir,
        &web_dir,
        read_origin(&dir)?,
        || {},
    ))
}

/// Runs inside the desktop's background process. Dropping the dedicated runtime also
/// closes attached sockets when web access is disabled or its interface changes.
pub fn start_configured(status: watch::Sender<WebUiStatus>) {
    std::thread::spawn(move || {
        let config = vilicus_helper::config::config_dir().join("web-listen");
        let delay = Duration::from_secs(2);
        let report = |next| {
            status.send_if_modified(|current| {
                if *current == next {
                    return false;
                }
                *current = next;
                true
            });
        };
        let mut follow = follow::Follow::default();
        loop {
            match configured(&config) {
                Ok(None) => report(WebUiStatus::Disabled),
                Err(e) => report(WebUiStatus::Failed {
                    listen: None,
                    message: format!("{e:#}"),
                }),
                Ok(Some(listen)) => {
                    if !matches!(&*status.borrow(), WebUiStatus::Failed { listen: Some(last), .. } if *last == listen)
                    {
                        report(WebUiStatus::Starting { listen });
                    }
                    let result = gateway_dirs().and_then(|(dir, state)| {
                        run_configured(&dir, &state, listen, delay, |origin| {
                            report(WebUiStatus::Running { listen, origin })
                        })
                    });
                    match result {
                        Ok(()) => {
                            // Address changed. The previous runtime has stopped.
                            follow = follow::Follow::default();
                            continue;
                        }
                        Err(e) => {
                            let located = follow::locate(listen, &follow::adapters());
                            let message = match &located {
                                follow::Located::Here => format!("{e:#}"),
                                follow::Located::Gone => format!(
                                    "{} is no longer an address of this computer. Choose another address.",
                                    listen.ip()
                                ),
                                follow::Located::Moved(new) => format!(
                                    "{} is no longer an address of this computer. Moving the web UI to {new}.",
                                    listen.ip()
                                ),
                            };
                            vilicus_helper::log::line(format!("Web UI on {listen}: {message}"));
                            report(WebUiStatus::Failed {
                                listen: Some(listen),
                                message,
                            });
                            let moved = gateway_dirs().and_then(|(_, state)| {
                                follow_address(
                                    &config,
                                    &state,
                                    listen,
                                    &located,
                                    &mut follow,
                                    Instant::now(),
                                )
                            });
                            match moved {
                                Ok(Some(new)) => {
                                    vilicus_helper::log::line(format!(
                                        "Web UI moved from {listen} to {new}: the old address is gone"
                                    ));
                                    continue;
                                }
                                Ok(None) => {}
                                Err(e) => vilicus_helper::log::line(format!(
                                    "Moving the web UI from {listen}: {e:#}"
                                )),
                            }
                        }
                    }
                }
            }
            std::thread::sleep(delay);
        }
    });
}

/// After the gateway failed on `listen`: once the same replacement address has lasted the grace
/// period, carries the pairing state over and saves the new address, unless the setting was
/// changed meanwhile. Returns the new address when it moved.
fn follow_address(
    config: &Path,
    state: &Path,
    listen: SocketAddr,
    located: &follow::Located,
    follow: &mut follow::Follow,
    now: Instant,
) -> Result<Option<SocketAddr>> {
    let Some(new) = follow.observe(located, now) else {
        return Ok(None);
    };
    if !matches!(configured(config), Ok(Some(addr)) if addr == listen) {
        return Ok(None);
    }
    follow::carry_over(state, listen, new)?;
    save_listen(config, Some(new))?;
    Ok(Some(new))
}

fn run_configured(
    dir: &Path,
    state: &Path,
    listen: SocketAddr,
    delay: Duration,
    ready: impl FnOnce(Option<String>),
) -> Result<()> {
    let config = dir.join("web-listen");
    let named = read_origin(dir)?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    rt.block_on(async {
        tokio::select! {
            result = serve(listen, dir, state, named.clone(), || ready(named.clone())) => result,
            result = async {
                loop {
                    tokio::time::sleep(delay).await;
                    if !matches!(configured(&config), Ok(Some(addr)) if addr == listen) { break; }
                    if read_origin(dir)? != named { break; }
                }
                Ok(())
            } => result,
        }
    })
}

async fn serve(
    listen: SocketAddr,
    dir: &Path,
    web_dir: &Path,
    named: Option<String>,
    ready: impl FnOnce(),
) -> Result<()> {
    let _logs = vilicus_helper::action_log::init();
    let listener = TcpListener::bind(listen).context("Binding the web gateway")?;
    listener.set_nonblocking(true)?;
    let fleet = Fleet::start(dir)?;
    #[allow(
        deprecated,
        reason = "keep the existing ring provider for cross builds"
    )]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (tls, fingerprint) = pairing::tls(web_dir, listen).await?;
    let card = web_dir.join(card_name(listen));
    let origins = Origins {
        direct: origin::direct(listen),
        named,
    };
    let code = pairing::load_or_create_card(&card, &origins, &fingerprint)?;
    let state = Arc::new(Gateway {
        roaming: Mutex::new(roaming::Roaming::load(
            dir,
            web_dir,
            listen,
            &code,
            origins.named.clone(),
        )?),
        fleet,
        origins,
        cookie: Uuid::new_v4().simple().to_string(),
    });
    let updating = state.clone();
    tokio::spawn(async move {
        loop {
            let state = updating.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if let Err(e) = state
                    .fleet
                    .sync_gateways(&mut state.roaming.lock().unwrap())
                {
                    eprintln!("Updating web gateways: {e}");
                }
            })
            .await;
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        }
    });
    println!(
        "Vilicus is listening on {listen}. Phone URL {}. Open {} on this PC to pair your phone.",
        state.origins.preferred(),
        card.display()
    );
    let app = routes(state).layer(middleware::from_fn(log_request));
    let server = axum_server::from_tcp_rustls(listener, tls)?;
    ready();
    server.serve(app.into_make_service()).await?;
    Ok(())
}

fn routes(state: Shared) -> Router {
    let mut digest = Sha256::new();
    for contents in [
        include_bytes!("../static/index.html").as_slice(),
        include_bytes!("../static/app.js"),
        include_bytes!("../static/gateways.js"),
        include_bytes!("../static/files.js"),
        include_bytes!("../static/app.css"),
        include_bytes!("../static/vendor/xterm.js"),
        include_bytes!("../static/vendor/xterm.css"),
        include_bytes!("../../../assets/fonts/CascadiaMonoNF-Regular.woff2"),
        include_bytes!("../static/manifest.webmanifest"),
    ] {
        digest.update(contents);
    }
    for &(_, _, bytes) in ICONS {
        digest.update(bytes);
    }
    let worker = include_str!("../static/sw.js").replace(
        "vilicus-shell-v1",
        &format!("vilicus-shell-{:x}", digest.finalize()),
    );
    let api = Router::new()
        .route("/api/actions", post(browser_action))
        .route("/api/sessions", get(sessions))
        .route("/api/fleet", get(fleet_view))
        .route("/api/ready", get(|| async { StatusCode::NO_CONTENT }))
        .route("/api/session/{id}", get(session))
        .route("/api/session/{id}/files", get(session_files))
        .route_layer(middleware::from_fn_with_state(state.clone(), authenticated));
    Router::new()
        .merge(api)
        .merge(icon_routes())
        .route("/api/login", post(login))
        .route("/api/challenge", get(challenge))
        .route("/api/enroll", post(enroll))
        .route(
            "/sw.js",
            get(move || async move { ([(header::CONTENT_TYPE, "text/javascript")], worker) }),
        )
        .route(
            "/gateways.js",
            get(|| async { asset("text/javascript", include_str!("../static/gateways.js")) }),
        )
        .route(
            "/files.js",
            get(|| async { asset("text/javascript", include_str!("../static/files.js")) }),
        )
        .route(
            "/manifest.webmanifest",
            get(|| async {
                asset(
                    "application/manifest+json",
                    include_str!("../static/manifest.webmanifest"),
                )
            }),
        )
        .route(
            "/",
            get(|| async {
                asset(
                    "text/html; charset=utf-8",
                    include_str!("../static/index.html"),
                )
            }),
        )
        .route(
            "/app.js",
            get(|| async { asset("text/javascript", include_str!("../static/app.js")) }),
        )
        .route(
            "/app.css",
            get(|| async { asset("text/css", include_str!("../static/app.css")) }),
        )
        .route(
            "/xterm.js",
            get(|| async { asset("text/javascript", include_str!("../static/vendor/xterm.js")) }),
        )
        .route(
            "/xterm.css",
            get(|| async { asset("text/css", include_str!("../static/vendor/xterm.css")) }),
        )
        .route(
            "/xterm-license.txt",
            get(|| async { asset("text/plain", include_str!("../static/vendor/LICENSE")) }),
        )
        .route(
            "/terminal-font.woff2",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "font/woff2")],
                    &include_bytes!("../../../assets/fonts/CascadiaMonoNF-Regular.woff2")[..],
                )
            }),
        )
        .route(
            "/terminal-font-license.txt",
            get(|| async {
                asset(
                    "text/plain; charset=utf-8",
                    include_str!("../../../assets/fonts/Cascadia-LICENSE.txt"),
                )
            }),
        )
        .layer(DefaultBodyLimit::max(4096))
        .layer(middleware::from_fn(headers))
        .layer(middleware::from_fn_with_state(state.clone(), cors))
        .with_state(state)
}

async fn log_request(req: Request, next: Next) -> Response {
    // MatchedPath contains only a route template, never query parameters or session ids.
    let timing = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .filter(|path| path.as_str().starts_with("/api/") && path.as_str() != "/api/actions")
        .map(|path| {
            vilicus_helper::action_log::Action::start(
                vilicus_protocol::ActionSource::Web,
                path.as_str(),
            )
        });
    let response = next.run(req).await;
    if let Some(timing) = timing {
        timing.finish_http(response.status().as_u16());
    }
    response
}

fn asset(mime: &'static str, text: &'static str) -> impl IntoResponse {
    ([(header::CONTENT_TYPE, mime)], text)
}

async fn headers(req: Request, next: Next) -> Response {
    let mut response = next.run(req).await;
    for (name, value) in [
        ("cache-control", "no-store"),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
        (
            "content-security-policy",
            "default-src 'self'; connect-src 'self' https: wss:; script-src 'self'; style-src 'self' 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'",
        ),
    ] {
        response.headers_mut().insert(name, value.parse().unwrap());
    }
    response
}

async fn cors(State(g): State<Shared>, mut req: Request, next: Next) -> Response {
    let Some(destination) = g.origins.destination(&req) else {
        return StatusCode::MISDIRECTED_REQUEST.into_response();
    };
    req.extensions_mut().insert(destination);
    let methods = if req.uri().path() == "/api/actions" {
        "POST"
    } else {
        "GET"
    };
    let origin = req.headers().get(header::ORIGIN).cloned();
    if origin.as_ref().is_some_and(|o| o.to_str().is_err())
        || req
            .headers()
            .get_all(header::ORIGIN)
            .iter()
            .nth(1)
            .is_some()
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let allowed = origin
        .as_ref()
        .and_then(|v| v.to_str().ok())
        .is_some_and(|o| g.roaming.lock().unwrap().allows(o));
    let mut res = if req.method() == Method::OPTIONS && allowed {
        StatusCode::NO_CONTENT.into_response()
    } else {
        next.run(req).await
    };
    if allowed {
        res.headers_mut()
            .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin.unwrap());
        res.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            "Authorization".parse().unwrap(),
        );
        res.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            methods.parse().unwrap(),
        );
        res.headers_mut()
            .append(header::VARY, "Origin".parse().unwrap());
    }
    res
}

async fn authenticated(
    State(g): State<Shared>,
    axum::Extension(Destination(destination)): axum::Extension<Destination>,
    mut req: Request,
    next: Next,
) -> Response {
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .unwrap_or(&destination);
    let proof = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Vilicus "))
        .or_else(|| {
            req.headers()
                .get(header::SEC_WEBSOCKET_PROTOCOL)?
                .to_str()
                .ok()?
                .split(',')
                .find_map(|s| s.trim().strip_prefix("proof."))
        });
    if let Some(proof) = proof {
        let key = g
            .roaming
            .lock()
            .unwrap()
            .verify(origin, &destination, req.uri().path(), proof);
        if let Some(key) = key {
            let phone = Phone(origin.to_owned(), key);
            req.extensions_mut().insert(phone);
            return next.run(req).await;
        }
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let expected = format!("__Host-vilicus={}", g.cookie);
    let valid = req
        .headers()
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.split(';').any(|p| p.trim() == expected));
    if valid && origin == destination {
        next.run(req).await
    } else {
        StatusCode::UNAUTHORIZED.into_response()
    }
}

#[derive(Clone)]
struct Phone(String, String);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BrowserAction {
    action: String,
    duration_us: u64,
    ok: bool,
}

async fn browser_action(body: String) -> StatusCode {
    // The phone sends JSON as text/plain, including across gateways. Accept only a
    // small object, never Serde's positional array form for structs.
    if body.len() > 512 || !body.trim_start().starts_with('{') {
        return StatusCode::BAD_REQUEST;
    }
    let Ok(Json(report)) = Json::<BrowserAction>::from_bytes(body.as_bytes()) else {
        return StatusCode::BAD_REQUEST;
    };
    if !matches!(
        report.action.as_str(),
        "review"
            | "select_session"
            | "group_sessions"
            | "toggle_tools"
            | "select_text"
            | "close_selection"
            | "copy_selection"
            | "back"
            | "attach_files"
            | "download_file"
            | "save_file"
    ) || report.duration_us > 86_400_000_000
    {
        return StatusCode::BAD_REQUEST;
    }
    vilicus_helper::action_log::Action::measured(
        vilicus_protocol::ActionSource::Web,
        &format!("browser.{}", report.action),
        Duration::from_micros(report.duration_us),
        if report.ok { "ok" } else { "error" },
    );
    StatusCode::NO_CONTENT
}

async fn challenge(
    State(g): State<Shared>,
    axum::Extension(Destination(destination)): axum::Extension<Destination>,
    headers: HeaderMap,
) -> Response {
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .unwrap_or(&destination);
    let roaming = g.roaming.lock().unwrap();
    if !roaming.allows(origin) {
        return StatusCode::FORBIDDEN.into_response();
    }
    Json(roaming.challenge()).into_response()
}

#[derive(Deserialize)]
struct Enrollment {
    code: String,
    key: String,
}

async fn enroll(
    State(g): State<Shared>,
    axum::Extension(destination): axum::Extension<Destination>,
    headers: HeaderMap,
    Json(body): Json<Enrollment>,
) -> Response {
    let mut roaming = g.roaming.lock().unwrap();
    if !same_origin(&headers, &destination) || !roaming.accepts_card(&body.code) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match roaming.enroll(&body.key) {
        Ok(()) => (
            StatusCode::NO_CONTENT,
            [(
                header::SET_COOKIE,
                "__Host-vilicus=; Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age=0",
            )],
        )
            .into_response(),
        Err(_) => StatusCode::BAD_REQUEST.into_response(),
    }
}

async fn fleet_view(State(g): State<Shared>) -> Response {
    let machines = g.fleet.sessions();
    if !machines.iter().any(|m| m["status"] == "online") {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let (gateways, offline) = {
        let roaming = g.roaming.lock().unwrap();
        (roaming.endpoints(), roaming.offline_endpoints())
    };
    Json(serde_json::json!({
        "machines": machines,
        "gateways": gateways,
        "offlineGateways": offline,
    }))
    .into_response()
}

fn same_origin(headers: &HeaderMap, destination: &Destination) -> bool {
    headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) == Some(destination.0.as_str())
}

#[derive(Deserialize)]
struct Login {
    code: String,
}

async fn login(
    State(g): State<Shared>,
    axum::Extension(destination): axum::Extension<Destination>,
    headers: HeaderMap,
    Json(body): Json<Login>,
) -> Response {
    if !same_origin(&headers, &destination) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !g.roaming.lock().unwrap().accepts_card(&body.code) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    (
        StatusCode::NO_CONTENT,
        [(
            header::SET_COOKIE,
            format!(
                "__Host-vilicus={}; Path=/; Secure; HttpOnly; SameSite=Strict",
                g.cookie
            ),
        )],
    )
        .into_response()
}

async fn sessions(State(g): State<Shared>) -> impl IntoResponse {
    Json(g.fleet.sessions())
}

async fn session(
    State(g): State<Shared>,
    RoutePath(id): RoutePath<Uuid>,
    axum::Extension(destination): axum::Extension<Destination>,
    headers: HeaderMap,
    phone: Option<axum::Extension<Phone>>,
    ws: WebSocketUpgrade,
) -> Response {
    if phone.is_none() && !same_origin(&headers, &destination) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some((machine, info)) = g.fleet.find(id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    ws.protocols(["vilicus.v1"])
        .max_message_size(64 * 1024)
        .max_frame_size(64 * 1024)
        .on_upgrade(move |socket| terminal::view(socket, machine, info, still_paired(g, phone)))
}

/// Whether the phone that opened a connection may still use it. A cookie lasts as long as the
/// gateway runs.
fn still_paired(g: Shared, phone: Option<axum::Extension<Phone>>) -> impl Fn() -> bool {
    move || {
        phone
            .as_ref()
            .is_none_or(|axum::Extension(Phone(origin, key))| {
                g.roaming.lock().unwrap().paired(origin, key)
            })
    }
}

async fn session_files(
    State(g): State<Shared>,
    RoutePath(id): RoutePath<Uuid>,
    axum::Extension(destination): axum::Extension<Destination>,
    headers: HeaderMap,
    phone: Option<axum::Extension<Phone>>,
    ws: WebSocketUpgrade,
) -> Response {
    if phone.is_none() && !same_origin(&headers, &destination) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some((route, info)) = g.fleet.files(id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    ws.protocols(["vilicus.v1"])
        .max_message_size(files::MAX_MESSAGE)
        .max_frame_size(files::MAX_MESSAGE)
        .on_upgrade(move |socket| files::transfer(socket, route, info, still_paired(g, phone)))
}

#[cfg(test)]
mod embedded_tests {
    use super::*;

    #[tokio::test]
    async fn pairing_and_cookie_login_follow_the_actual_https_authority() {
        use axum::body::Body;
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let helper = TcpListener::bind("127.0.0.1:0").unwrap();
        fs::write(
            dir.path().join("helper.toml"),
            format!(
                "token = 'test'\nlisten = '{}'",
                helper.local_addr().unwrap()
            ),
        )
        .unwrap();
        let addr = "127.0.0.1:7780".parse().unwrap();
        let named = "https://desk.example";
        let code = "0123456789abcdef0123456789abcdef";
        let app = routes(Arc::new(Gateway {
            origins: Origins {
                direct: origin::direct(addr),
                named: Some(named.into()),
            },
            roaming: Mutex::new(
                roaming::Roaming::load(dir.path(), dir.path(), addr, code, Some(named.into()))
                    .unwrap(),
            ),
            fleet: Fleet::start(dir.path()).unwrap(),
            cookie: "test".into(),
        }));
        let post = |path: &str, host: &str, origin: &str| {
            let key = base64::Engine::encode(
                &base64::engine::general_purpose::URL_SAFE_NO_PAD,
                [4u8; 65],
            );
            let req = Request::post(path)
                .header("host", host)
                .header("origin", origin)
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({"code":code,"key":key}).to_string(),
                ))
                .unwrap();
            app.clone().oneshot(req)
        };
        for path in ["/api/login", "/api/enroll"] {
            for (host, source) in [
                ("desk.example", named),
                ("127.0.0.1:7780", "https://127.0.0.1:7780"),
            ] {
                assert_eq!(
                    post(path, host, source).await.unwrap().status(),
                    StatusCode::NO_CONTENT
                );
            }
            assert!(
                post(path, "127.0.0.1:7780", named)
                    .await
                    .unwrap()
                    .status()
                    .is_client_error()
            );
            assert!(
                post(path, "desk.example", "https://other.example")
                    .await
                    .unwrap()
                    .status()
                    .is_client_error()
            );
            assert_eq!(
                post(path, "other.example", named).await.unwrap().status(),
                StatusCode::MISDIRECTED_REQUEST
            );
        }
        let req = Request::get("/api/ready")
            .header("host", "desk.example:443")
            .header("cookie", "__Host-vilicus=test")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::NO_CONTENT
        );
        let req = Request::get("/api/challenge")
            .header("host", "desk.example")
            .header("origin", "https://other.example")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(
            !response
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        );
    }

    #[tokio::test]
    async fn browser_and_home_screen_icons_are_served_and_cached() {
        use axum::body::{Body, to_bytes};
        use tower::ServiceExt;

        let routes = icon_routes::<()>();
        let html = include_str!("../static/index.html");
        let manifest: serde_json::Value =
            serde_json::from_str(include_str!("../static/manifest.webmanifest")).unwrap();
        let shell = include_str!("../static/sw.js");
        for &(path, mime, bytes) in ICONS {
            let request = Request::get(path).body(Body::empty()).unwrap();
            let response = routes.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CONTENT_TYPE], mime);
            assert_eq!(
                to_bytes(response.into_body(), bytes.len()).await.unwrap(),
                bytes
            );
            assert!(shell.contains(&format!("\"{path}\"")), "{path}");
            let entry = manifest["icons"]
                .as_array()
                .unwrap()
                .iter()
                .find(|icon| icon["src"] == path);
            if let Some(icon) = entry {
                assert_eq!(icon["type"], mime);
            } else {
                assert!(html.contains(&format!("href=\"{path}\"")), "{path}");
            }
            if mime == "image/png" {
                assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
                let width = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
                let height = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
                if path == "/apple-touch-icon.png" {
                    assert_eq!((width, height), (180, 180));
                } else {
                    assert_eq!(entry.unwrap()["sizes"], format!("{width}x{height}"));
                }
            }
        }
    }

    #[tokio::test]
    async fn browser_timings_accept_only_known_actions_and_bounded_durations() {
        assert_eq!(
            browser_action(r#"{"action":"copy_selection","duration_us":25,"ok":true}"#.into())
                .await,
            StatusCode::NO_CONTENT
        );
        for invalid in [
            r#"["copy_selection",25,true]"#,
            r#"{"action":"review","action":"back","duration_us":25,"ok":true}"#,
            r#"{"action":"review","duration_us":25,"ok":true} trailing"#,
            r#"{"action":"user supplied text","duration_us":25,"ok":false}"#,
            r#"{"action":"copy_selection","duration_us":86400000001,"ok":true}"#,
            r#"{"action":"copy_selection","duration_us":25,"ok":true,"text":"private"}"#,
        ] {
            assert_eq!(
                browser_action(invalid.into()).await,
                StatusCode::BAD_REQUEST
            );
        }
        let padded = format!(
            r#"{}{{"action":"review","duration_us":1,"ok":true}}"#,
            " ".repeat(512)
        );
        assert_eq!(browser_action(padded).await, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn listener_reports_ready_only_after_binding_and_releases_port_on_disable() {
        let dir = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let occupied = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = occupied.local_addr().unwrap();
        let config = dir.path().join("web-listen");
        fs::write(&config, addr.to_string()).unwrap();
        let delay = Duration::from_millis(20);
        assert!(
            run_configured(dir.path(), state.path(), addr, delay, |_| panic!(
                "busy port"
            ))
            .is_err()
        );
        drop(occupied);

        let helper = TcpListener::bind("127.0.0.1:0").unwrap();
        fs::write(
            dir.path().join("helper.toml"),
            format!(
                "token = 'test'\nlisten = '{}'",
                helper.local_addr().unwrap()
            ),
        )
        .unwrap();
        let origin_path = dir.path().join("web-origin");
        run_configured(dir.path(), state.path(), addr, delay, |origin| {
            assert!(origin.is_none());
            save_setting(&origin_path, Some("https://desk.example".into())).unwrap();
        })
        .unwrap();
        let mut ready = false;
        run_configured(dir.path(), state.path(), addr, delay, |origin| {
            assert_eq!(origin.as_deref(), Some("https://desk.example"));
            assert!(state.path().join(card_name(addr)).exists());
            assert!(TcpListener::bind(addr).is_err());
            ready = true;
            save_setting(&origin_path, None).unwrap();
            fs::remove_file(&config).unwrap();
        })
        .unwrap();
        assert!(ready);
        assert_eq!(read_origin(dir.path()).unwrap(), None);
        TcpListener::bind(addr).expect("disable releases the listener");
    }

    #[test]
    fn a_gone_address_moves_with_its_pairing_after_the_grace_period() {
        let dir = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let new = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        // A documentation address: never on this computer, so binding it fails.
        let old = SocketAddr::new("192.0.2.10".parse().unwrap(), new.port());
        let config = dir.path().join("web-listen");
        save_listen(&config, Some(old)).unwrap();
        let code = pairing::load_or_create_card(
            &state.path().join(card_name(old)),
            &Origins {
                direct: origin::direct(old),
                named: None,
            },
            "fingerprint",
        )
        .unwrap();
        let phone =
            base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, [4u8; 65]);
        roaming::Roaming::load(dir.path(), state.path(), old, &code, None)
            .unwrap()
            .enroll(&phone)
            .unwrap();
        let delay = Duration::from_millis(20);
        assert!(run_configured(dir.path(), state.path(), old, delay, |_| panic!("gone")).is_err());

        let mut follow = follow::Follow::default();
        let moved = follow::Located::Moved(new);
        let start = Instant::now();
        let step = |follow: &mut follow::Follow, located, at| {
            follow_address(&config, state.path(), old, located, follow, at).unwrap()
        };
        assert_eq!(step(&mut follow, &moved, start), None);
        assert_eq!(configured(&config).unwrap(), Some(old));
        assert_eq!(step(&mut follow, &moved, start + follow::GRACE), Some(new));
        assert_eq!(configured(&config).unwrap(), Some(new));

        let helper = TcpListener::bind("127.0.0.1:0").unwrap();
        fs::write(
            dir.path().join("helper.toml"),
            format!(
                "token = 'test'\nlisten = '{}'",
                helper.local_addr().unwrap()
            ),
        )
        .unwrap();
        let mut ready = false;
        run_configured(dir.path(), state.path(), new, delay, |_| {
            let card = fs::read_to_string(state.path().join(card_name(new))).unwrap();
            assert!(card.contains(&code), "the pairing code is kept");
            assert!(
                card.contains(&format!("https://{new}")),
                "the card names the new address"
            );
            assert_eq!(
                roaming::Roaming::list_devices(state.path(), new)
                    .unwrap()
                    .len(),
                1,
                "the paired phone is kept"
            );
            ready = true;
            fs::remove_file(&config).unwrap();
        })
        .unwrap();
        assert!(ready);
    }

    #[test]
    fn a_move_never_overrides_an_address_chosen_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let old: SocketAddr = "192.0.2.10:7780".parse().unwrap();
        let chosen: SocketAddr = "192.0.2.20:7780".parse().unwrap();
        let config = dir.path().join("web-listen");
        save_listen(&config, Some(chosen)).unwrap();
        let moved = follow::Located::Moved("192.0.2.30:7780".parse().unwrap());
        let mut follow = follow::Follow::default();
        let start = Instant::now();
        for at in [start, start + follow::GRACE] {
            assert_eq!(
                follow_address(&config, state.path(), old, &moved, &mut follow, at).unwrap(),
                None
            );
        }
        assert_eq!(configured(&config).unwrap(), Some(chosen));
    }
}
