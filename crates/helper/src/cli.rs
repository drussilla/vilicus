//! The command line of `vilicus.exe` (`vilicus background|token|install|uninstall`): the
//! background part that serves agent sessions, and its setup commands. The exe calls [`main`]
//! whenever it is given arguments; with none it opens the window instead. Hidden: the detached
//! starts (`spawn-background`, `spawn-host`), `build-info` and the session host itself (`session-host`).

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

#[cfg(any(windows, test))]
use std::ffi::OsString;

use anyhow::{Context, bail};
use clap::{Args, Parser, Subcommand};
use uuid::Uuid;
#[cfg(windows)]
use vilicus_build::{Arch, BuildId};
use vilicus_protocol::{DEFAULT_PORT, WebUiStatus};

type StartWeb = fn(tokio::sync::watch::Sender<WebUiStatus>);

use crate::{
    Hub, HubConfig, autostart, channel,
    claude::ClaudeConfig,
    config, desktop,
    direnv::Direnv,
    discovery, hook,
    host::{self, HostArgs},
    hosts::{self, HostLauncher, HostsConfig},
    hub::ControllerTiming,
    instance, links, log,
    network::NetworkConfig,
    serve,
    server::{self, LISTEN_REPORT_EVERY, LISTEN_RETRY},
    shell::default_shell,
    update,
    watch::{self, WatchArgs},
};
#[cfg(windows)]
use crate::{
    signal::{self, Signal},
    tray,
    update::{Placed, UpdateConfig},
};
#[cfg(windows)]
use std::{fs::File, io::Write, sync::Arc};

/// How long the background part waits at start for the sessions that ran before it.
const SESSIONS_BACK_WAIT: Duration = Duration::from_secs(5);

#[derive(Parser)]
#[command(
    name = "vilicus",
    version,
    about = "Vilicus: manage agent console sessions (no arguments opens the window)",
    after_help = "Use 'vilicus test-onboarding' for a fresh local test window. Use 'vilicus web --help' for the built-in HTTPS gateway."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the background process that serves sessions
    // `run` was the former helper's name for it: its logon entry still says `run`.
    #[command(alias = "run")]
    Background(RunArgs),
    /// Print the token clients need, creating it on first use
    Token,
    /// Start Vilicus in the background at every logon, and start it now
    Install(InstallArgs),
    /// Stop starting Vilicus at logon (a running background part keeps running)
    Uninstall,
    /// Starts `background` detached, outside the caller's process tree, and exits at once
    /// (how the window and `install` start it; see `autostart::start_background`).
    #[command(hide = true)]
    SpawnBackground,
    /// Prints the build id, whether it is published and the processor type of an exe
    /// (default: this one). For checking a build by hand; with a FILE it only reads that file.
    #[command(hide = true)]
    BuildInfo {
        /// The exe to describe [default: this exe]
        file: Option<PathBuf>,
    },
    /// Runs one session in a process of its own, for the background part (see `host`).
    #[command(hide = true)]
    SessionHost(HostCmdArgs),
    /// Starts `session-host` with the same arguments detached, outside the caller's process
    /// tree, prints `pid <n>` and holds the host until its standard input closes (at most 10 s) (how
    /// the background part starts a host; see `autostart::start_host`). Frozen like channel version 1:
    /// an old background part starts hosts from a newer exe, so the arguments, the `pid <n>` line and
    /// the stdin release must not change incompatibly.
    #[command(hide = true)]
    SpawnHost(HostCmdArgs),
    /// Starts the new background part after an install, waits for it, watches it through a
    /// trial and rolls back on failure (see `watch`). Always exits 0.
    #[command(hide = true)]
    UpdateWatch(WatchArgs),
    /// Hands one Claude Code hook event (JSON on stdin) to the background part, or spools it.
    /// Claude Code runs it; it always exits 0 within about 1 s (see `hook`).
    #[command(hide = true)]
    Hook {
        #[arg(value_parser = ["codex"])]
        provider: Option<String>,
    },
}

impl Command {
    /// A session host, its starter or a hook run: these join no console (a terminal's Ctrl+C
    /// would end them), never write `helper.log` (the background part owns it and its rotation;
    /// a host logs through the channel) and take no lock.
    fn is_quiet(&self) -> bool {
        matches!(
            self,
            Command::SessionHost(_) | Command::SpawnHost(_) | Command::Hook { .. }
        )
    }
}

/// Options of `session-host` and `spawn-host` (see `autostart::host_args`).
#[derive(Args, Clone)]
pub struct HostCmdArgs {
    /// The session's id, chosen by the background part
    #[arg(long)]
    id: Uuid,
    /// The host channel's pipe
    #[arg(long)]
    pipe: String,
    /// The folder of the hosts' markers
    #[arg(long)]
    markers: Option<PathBuf>,
}

impl HostCmdArgs {
    /// These options as arguments again.
    #[cfg(any(windows, test))]
    fn args(&self) -> Vec<OsString> {
        autostart::host_args(self.id, &self.pipe, self.markers.as_deref())
    }
}

/// Options of `background`.
#[derive(Args, Clone, Default)]
pub struct RunArgs {
    /// Address to listen on [default: `listen` in helper.toml, else 0.0.0.0:7777]
    #[arg(long)]
    pub listen: Option<String>,
    /// Token clients must present [default: $VILICUS_TOKEN, else helper.toml]
    #[arg(long)]
    pub token: Option<String>,
    /// Shell for command sessions [default: helper.toml, then the platform default]
    #[arg(long)]
    pub shell: Option<String>,
}

#[derive(Args)]
struct InstallArgs {
    /// Address to listen on, kept in helper.toml [default: 0.0.0.0:7777]
    #[arg(long)]
    listen: Option<String>,
    /// Shell that sessions run in, kept in helper.toml
    #[arg(long)]
    shell: Option<String>,
}

/// Runs the command line and returns the process exit code.
pub fn main(start_web: StartWeb) -> ExitCode {
    let parsed = Cli::try_parse();
    // A quiet command joins no console and starts no log (see `Command::is_quiet`).
    let quiet = parsed.as_ref().is_ok_and(|cli| cli.command.is_quiet());
    let console = !quiet && attach_console();
    // Usage errors and `--help` print to the console joined above.
    let cli = parsed.unwrap_or_else(|e| e.exit());
    // Only `background` logs to the terminal; the other commands print their results directly.
    let is_run = matches!(cli.command, Command::Background(_));
    let _actions = is_run.then(crate::action_log::init);
    // Nobody sees `spawn-background`'s output: its failure goes to the log too.
    let logs_errors = is_run || matches!(cli.command, Command::SpawnBackground);
    if !quiet {
        log::init(log::default_file(), console && is_run);
    }
    match execute(cli, console, start_web) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let msg = format!("error: {e:#}");
            if logs_errors {
                log::line(&msg);
            }
            if console && !is_run {
                eprintln!("{msg}");
            }
            ExitCode::FAILURE
        }
    }
}

/// `console`: a terminal shows this process's output.
fn execute(cli: Cli, console: bool, start_web: StartWeb) -> anyhow::Result<()> {
    match cli.command {
        Command::Background(args) => background(args, console, start_web),
        Command::Token => {
            let (token, _) = config::load_or_create_token(&config::config_file())
                .context("reading the token file")?;
            println!("{token}");
            Ok(())
        }
        Command::BuildInfo { file } => {
            let info = match file {
                Some(path) => vilicus_build::read_file(&path)
                    .with_context(|| format!("reading {}", path.display()))?,
                // This exe's own stamp, which also keeps the stamp linked into every exe.
                None => vilicus_build::FileInfo {
                    arch: Some(vilicus_build::Arch::current()),
                    build: vilicus_build::current(),
                },
            };
            println!("{}", describe(&info));
            Ok(())
        }
        Command::Install(args) => install(args),
        Command::Uninstall => {
            autostart::uninstall().context("removing the logon entry")?;
            #[cfg(unix)]
            println!("Removed desktop autostart.");
            #[cfg(windows)]
            println!(
                "Removed the logon entry. If Vilicus runs in the background, it keeps running until you quit it from its tray icon. Sessions keep running after Quit (each in its own host, which locks the exe): end them first with \"End all sessions…\" in the tray before removing Vilicus."
            );
            Ok(())
        }
        Command::SpawnBackground => {
            let exe = std::env::current_exe().context("finding this executable")?;
            autostart::spawn_background(&exe).context("starting vilicus background")
        }
        Command::SessionHost(args) => {
            // A host has no window; Windows would throttle it (see `power`).
            let _ = crate::power::full_speed_self();
            host::run(HostArgs {
                id: args.id,
                pipe: args.pipe,
                markers: args.markers,
                start_timeout: host::START_TIMEOUT,
            })
        }
        #[cfg(windows)]
        Command::SpawnHost(args) => spawn_host(&args),
        #[cfg(unix)]
        Command::SpawnHost(_) => bail!("Unix platforms start session hosts directly"),
        Command::UpdateWatch(args) => {
            watch::run_real(&args);
            Ok(())
        }
        Command::Hook { provider: Some(_) } => {
            let response = hook::run_codex_hook(std::io::stdin(), hook::HookEnv::from_env());
            let _ = serde_json::to_writer(std::io::stdout().lock(), &response);
            Ok(())
        }
        Command::Hook { provider: None } => {
            hook::run_hook(
                std::io::stdin(),
                hook::HookEnv::from_env(),
                Duration::from_secs(1),
            );
            Ok(())
        }
    }
}

/// The `build-info` line: `<id or "no build id"> <published|not published> <arm64|x64|unknown
/// processor>`.
fn describe(info: &vilicus_build::FileInfo) -> String {
    let (id, published) = match &info.build {
        Some(build) => (build.id.as_str(), build.published),
        None => ("no build id", false),
    };
    let published = if published {
        "published"
    } else {
        "not published"
    };
    let arch = info.arch.map_or("unknown processor", |a| a.as_str());
    format!("{id} {published} {arch}")
}

/// `spawn-host`: starts the session host and prints `pid <n>`, or `error: <why>`, for the
/// background part that reads this process's output (its exit status says which). After the
/// pid it holds the host until its standard input closes (at most 10 s): the background part
/// closes it once it holds the host itself (`autostart::start_host`).
#[cfg(windows)]
fn spawn_host(args: &HostCmdArgs) -> anyhow::Result<()> {
    let started = std::env::current_exe()
        .context("finding this executable")
        .and_then(|exe| {
            autostart::spawn_host(&exe, &args.args()).context("starting vilicus session-host")
        });
    let mut out = std::io::stdout().lock();
    match started {
        Ok(host) => {
            writeln!(out, "pid {}", host.id()).and_then(|()| out.flush())?;
            autostart::wait_for_release(std::io::stdin(), autostart::SPAWN_HOST_TIMEOUT);
            // Only now: its handle kept the pid the host's.
            drop(host);
            Ok(())
        }
        Err(e) => {
            let _ = writeln!(out, "error: {e:#}").and_then(|()| out.flush());
            Err(e)
        }
    }
}

fn parse_listen(listen: &str) -> anyhow::Result<SocketAddr> {
    listen.parse().with_context(|| {
        format!("the listen address (--listen or listen in helper.toml) must look like 100.64.0.5:7777, got {listen:?}")
    })
}

/// `background`'s listen address and shell: each from its flag, else from `helper.toml`, else
/// the default.
fn resolve_options(args: &RunArgs, file: config::Options) -> (String, String) {
    let listen = (args.listen.clone())
        .or(file.listen)
        .unwrap_or_else(|| format!("0.0.0.0:{DEFAULT_PORT}"));
    let shell = (args.shell.clone())
        .or(file.shell)
        .unwrap_or_else(default_shell);
    (listen, shell)
}

fn install(args: InstallArgs) -> anyhow::Result<()> {
    if let Some(listen) = &args.listen {
        parse_listen(listen)?;
    }
    let exe = std::env::current_exe().context("finding this executable")?;
    let helper_toml = config::config_file();
    // The background part reads the token file itself; creating it here lets us show the
    // token once.
    let (token, created) =
        config::load_or_create_token(&helper_toml).context("reading the token file")?;
    let options = config::Options {
        listen: args.listen,
        shell: args.shell,
    };
    // The logon entry is the plain `background`: the options go where it reads them.
    let written = config::set_options(&helper_toml, &options, config::Existing::Replace)
        .context("writing the options to helper.toml")?;
    let cmd = autostart::install(&exe).context("adding the logon entry")?;
    println!("Installed: {cmd}");
    if let Some(listen) = &written.listen {
        println!("Listen address in {}: {listen}", helper_toml.display());
    }
    if let Some(shell) = &written.shell {
        println!("Shell in {}: {shell}", helper_toml.display());
    }
    if instance::is_running().context("checking whether Vilicus runs in the background")? {
        #[cfg(unix)]
        println!("Restart the running background process to apply the new options.");
        #[cfg(windows)]
        println!(
            "Vilicus already runs in the background and keeps its current options; quit it from its tray icon and open Vilicus again to use the new ones."
        );
    } else {
        autostart::start_background(&exe).context("starting the background part")?;
        println!("Vilicus is starting in the background now and will start at every logon.");
    }
    if created {
        println!(
            "Token (also in {}): {token}",
            config::config_file().display()
        );
    } else {
        println!("Show the token with: vilicus token");
    }
    Ok(())
}

/// How project sessions run direnv: the `direnv` and `direnv_bash` of `helper.toml`. A file
/// that can't be read is logged (never its values) and the defaults apply.
fn direnv_settings(helper_toml: &Path) -> Direnv {
    let options = config::load_direnv(helper_toml).unwrap_or_else(|e| {
        log::line(format!(
            "can't read the direnv settings: {e}; using defaults"
        ));
        config::DirenvOptions::default()
    });
    Direnv {
        program: PathBuf::from(options.direnv.unwrap_or_else(|| "direnv".into())),
        bash: options.direnv_bash,
        ..Direnv::default()
    }
}

/// Serves sessions until Ctrl+C or Quit in the tray (which ends the process itself). The
/// sessions run in session hosts: Ctrl+C leaves them running, and the next background part
/// picks them up. `console`: a terminal shows this process's output.
fn background(args: RunArgs, console: bool, start_web: StartWeb) -> anyhow::Result<()> {
    #[cfg(unix)]
    crate::unix::private_state_dir(
        log::default_file()
            .parent()
            .context("missing helper state directory")?,
    )
    .context("protecting the helper state directory")?;
    let _instance = match instance::acquire().context("taking the single-instance lock")? {
        Some(guard) => guard,
        #[cfg(windows)]
        None => {
            let build = vilicus_build::current().map(|b| b.id);
            match watch::stand_by(signal::PREFIX, build.as_ref(), watch::STAND_BY)
                .context("waiting for the other background part")?
            {
                watch::StandBy::Serve(guard) => guard,
                watch::StandBy::HandedOver => {
                    log::line(
                        "update: this build already runs in the background; leaving it to that",
                    );
                    return Ok(());
                }
                watch::StandBy::Refuse => bail!("another vilicus background is already running"),
            }
        }
        #[cfg(unix)]
        None => bail!("another vilicus background is already running"),
    };
    // Every keystroke and every byte of output passes through here, and this process has no
    // window: Windows would throttle it (see `power`).
    if let Err(e) = crate::power::full_speed_self() {
        log::line(format!(
            "can't keep Windows from throttling this process: {e}"
        ));
    }
    // Held for the process lifetime: it tells the window this is a background part with a tray
    // icon, not an older helper. Not worth failing over.
    let _background = match instance::acquire_background() {
        Ok(guard) => guard,
        Err(e) => {
            log::line(format!("couldn't take the background lock: {e}"));
            None
        }
    };
    let helper_toml = config::config_file();
    // The sessions that run already matter more than the tray icon, the logon entry and new
    // sessions, which need it.
    let exe = std::env::current_exe().inspect_err(|e| {
        log::line(format!(
            "can't find this executable ({e}): no tray icon, no new sessions, old logon entry left alone"
        ))
    });
    // Before the options are read: an old helper's logon entry brings its options along.
    #[cfg(windows)]
    if let Ok(exe) = &exe {
        migrate_old_entry(exe);
    }
    // Without this exe's path nothing can be installed: skip automatic updates.
    // An update passes this part's own options on: they may be nowhere else.
    #[cfg(windows)]
    let update = {
        let given = RunArgs {
            token: (args.token.clone()).or_else(|| std::env::var("VILICUS_TOKEN").ok()),
            ..args.clone()
        };
        exe.as_ref().ok().map(|exe| update_config(exe, given))
    };
    #[cfg(target_os = "macos")]
    let update = exe.as_deref().ok().and_then(update::macos::configuration);
    #[cfg(all(unix, not(target_os = "macos")))]
    let update = None;
    let claude = exe.as_ref().ok().and_then(|exe| claude_config(exe));
    let hosts = HostsConfig {
        pipe: channel::pipe_name().context("naming the session hosts' pipe")?,
        markers: Some(hosts::markers_dir()),
        launcher: match &exe {
            Ok(exe) => HostLauncher::Process { exe: exe.clone() },
            // Never hosts in this process: their sessions would end with it.
            Err(e) => HostLauncher::Unavailable(format!("can't find this executable ({e})")),
        },
    };
    // Both options given: helper.toml has no say (and may be broken without stopping us).
    let file = if args.listen.is_some() && args.shell.is_some() {
        config::Options::default()
    } else {
        config::load_options(&helper_toml).context("reading the options in helper.toml")?
    };
    let (listen, shell) = resolve_options(&args, file);
    let addr = parse_listen(&listen)?;

    let token = args.token.clone();
    let (token, created) = match token.or_else(|| std::env::var("VILICUS_TOKEN").ok()) {
        Some(token) => (token, false),
        None => config::load_or_create_token(&helper_toml).context("reading the token file")?,
    };
    if token.is_empty() {
        bail!(
            "the token is empty; refusing to start. Set a non-empty --token or VILICUS_TOKEN, \
             or fix {}",
            helper_toml.display()
        );
    }
    if created {
        // The token itself only to the terminal (if any), never to the log.
        log::line(format!("created a new token in {}", helper_toml.display()));
        if console {
            println!("Token: {token}");
        }
    }
    let hostname = crate::hostname_or("unknown");
    log::line(format!(
        "vilicus {} starting on {addr} as {hostname}, shell {shell}",
        env!("CARGO_PKG_VERSION")
    ));

    let runtime = tokio::runtime::Runtime::new().context("starting the async runtime")?;
    let _tracing = crate::telemetry::init();
    runtime.block_on(async move {
        let hub = Hub::new(HubConfig {
            token: token.clone(),
            hostname,
            shell,
            projects_file: Some(config::config_dir().join("projects.toml")),
            direnv: direnv_settings(&helper_toml),
            hosts,
            update,
            // Discovery, links and joins use the rest of it as they arrive. A specific listen
            // IP is this machine's one advertised address.
            network: Some(NetworkConfig::for_listen(
                config::config_dir().join("network.toml"),
                addr,
            )),
            claude,
            // `%LOCALAPPDATA%\vilicus\feed.json`, beside the log.
            feed_file: Some(log::default_file().with_file_name("feed.json")),
            // `%APPDATA%\vilicus\controllers.toml`, beside `projects.toml`.
            controllers_file: Some(config::config_dir().join("controllers.toml")),
            controller_timing: ControllerTiming::default(),
            // The system's.
            clock: None,
        });
        // Apps drop an attachment or a restored selection whose session is missing from the
        // first list they get, so nobody is served (and no tray action runs) until the
        // sessions of an earlier background part are back, or for at most 5 s.
        let waiting = {
            let hub = hub.clone();
            tokio::task::spawn_blocking(move || hub.wait_for_hosts(SESSIONS_BACK_WAIT))
        };
        let (back, expected) = tokio::select! {
            waited = waiting => waited.context("waiting for the sessions to come back")?,
            _ = stop_signal() => {
                log_stopped(&hub);
                return Ok(());
            }
        };
        log::line(format!("{back} of {expected} session(s) back"));
        // Before the signal: a second start of this build must see that it is up.
        #[cfg(windows)]
        let _up = vilicus_build::current().and_then(|build| {
            watch::mark_up(signal::PREFIX, &build.id).unwrap_or_else(|e| {
                log::line(format!("couldn't mark this build as up: {e}"));
                None
            })
        });
        // The update watcher waits for this; never fail the start over it.
        #[cfg(windows)]
        if let Err(e) = signal::raise(Signal::Up) {
            log::line(format!("couldn't raise the up signal: {e}"));
        }
        // A cold restore may start many hosts and run direnv. The updater's deadline
        // covers reattachment only. Each machine claims its own workspace before serving.
        let _restore = hub.restore_on_startup(&helper_toml);
        // Remove leftovers before the first release check.
        if let Ok(exe) = &exe
            && let Some(dir) = exe.parent()
        {
            update::clean_dir(dir);
        }
        #[cfg(any(windows, target_os = "macos"))]
        update::start(hub.clone());
        desktop::spawn_monitor(hub.clone());
        // Blocks only until the icon is added.
        if let Ok(exe) = exe {
            start_tray(&hub, token, exe);
        }
        // A VPN address may not exist yet at logon: wait for it rather than exit.
        let report = |e: &std::io::Error| {
            log::line(format!(
                "cannot listen on {addr} yet ({e}); trying again every {} s",
                LISTEN_RETRY.as_secs()
            ))
        };
        let listener = tokio::select! {
            listener = server::listen(addr, LISTEN_RETRY, LISTEN_REPORT_EVERY, report) => {
                listener.with_context(|| format!("cannot listen on {addr}"))?
            }
            _ = stop_signal() => {
                log_stopped(&hub);
                return Ok(());
            }
        };
        log::line(format!("listening on {addr}"));
        start_web(hub.web_ui.clone());
        // Answers probes of other machines looking for this one, only when asked, on the
        // listen IP; a failure (the UDP port taken) costs only discovery.
        if let Some(cfg) = hub.discovery_config() {
            match discovery::spawn_responder(hub.clone(), &cfg, addr.ip()) {
                Ok(_) => log::line(format!(
                    "answering discovery probes on UDP port {}",
                    cfg.port
                )),
                Err(e) => log::line(format!("can't answer discovery probes ({e})")),
            }
        }
        // Links to the other members and the own-address poll, for as long as the process
        // runs (the handle only matters to tests, which stop them).
        let _links = links::spawn(hub.clone());
        let server = tokio::spawn(serve(listener, hub.clone()));
        tokio::select! {
            result = server => {
                result.context("the server task failed")??;
            }
            // The process ends right after: its hosts keep their sessions and connect to the
            // next background part.
            _ = stop_signal() => log_stopped(&hub),
        }
        Ok(())
    })
}

/// Claude sessions, with `exe hook` as their hook, in `%LOCALAPPDATA%\vilicus\claude`. None
/// (logged) when the hook pipe can't be named.
fn claude_config(exe: &Path) -> Option<ClaudeConfig> {
    match channel::hooks_pipe_name() {
        Ok(pipe) => {
            #[allow(unused_mut)]
            let mut config = ClaudeConfig::new(
                log::default_file().with_file_name("claude"),
                pipe,
                exe.to_owned(),
            );
            // Debug builds only, to try a background part against `fake_claude.exe` by hand;
            // a release build never reads it.
            #[cfg(debug_assertions)]
            if let Some(fake) = std::env::var_os("VILICUS_CLAUDE_EXE") {
                config.claude_exe = fake.to_string_lossy().into_owned();
            }
            Some(config)
        }
        Err(e) => {
            log::line(format!(
                "can't name the hook pipe ({e}): no Claude sessions"
            ));
            None
        }
    }
}

/// How the background part running from `exe` takes updates: its own build, a handle on its
/// image and the hand-over to the watcher (`hand_over`), with the options it was `given`.
#[cfg(windows)]
fn update_config(exe: &Path, given: RunArgs) -> UpdateConfig {
    // Also keeps this exe's build stamp linked in.
    let build = vilicus_build::current();
    let running = build.as_ref().map(|b| b.id.clone());
    let failed_file = config::config_dir().join("update-failed.toml");
    let mut cfg = UpdateConfig::new(exe.to_owned(), build, Arch::current(), failed_file.clone());
    cfg.settings = Some(config::config_file());
    // Rust opens files sharing delete, so this never blocks the renames of an install.
    cfg.own = File::open(exe)
        .inspect_err(|e| {
            log::line(format!(
                "update: no handle on {} ({e}); updates can't be installed",
                exe.display()
            ))
        })
        .ok();
    cfg.quiet = update::QUIET;
    cfg.on_placed = Some(Arc::new(
        move |hub: &Hub, placed: Placed, build: BuildId| {
            hand_over(hub, placed, build, &failed_file, running.as_ref(), &given)
        },
    ));
    cfg
}

/// After an install: starts the watcher from the last good exe, then ends this process as Quit
/// does (the sessions keep running in their hosts) but leaves an open window alone: it
/// reconnects to the new background part. If the watcher can't start, the files are put back
/// and this returns: the running build keeps running.
#[cfg(windows)]
fn hand_over(
    hub: &Hub,
    placed: Placed,
    build: BuildId,
    failed_file: &Path,
    running: Option<&BuildId>,
    given: &RunArgs,
) {
    let args = WatchArgs {
        exe: placed.exe.clone(),
        last_good: placed.last_good.clone(),
        build: build.clone(),
        failed_file: failed_file.to_owned(),
        listen: given.listen.clone(),
        shell: given.shell.clone(),
    };
    let token = given.token.as_deref();
    if let Err(e) = autostart::spawn_watcher(&placed.last_good, &args.to_args(), token) {
        if let Err(e) = update::put_back(&placed) {
            log::line(format!("update: couldn't put the previous exe back: {e}"));
        }
        let keeping = running.map_or_else(|| "?".to_owned(), BuildId::short);
        log::line(format!(
            "update: couldn't start the watcher: {e}; keeping build {keeping}"
        ));
        return;
    }
    log::line(format!(
        "update: the watcher runs from {}; handing over to build {}, {} session(s) keep running",
        placed.last_good.display(),
        build.short(),
        hub.list().len()
    ));
    // Not `Signal::Quit`: the window stays open.
    #[cfg(windows)]
    tray::forget_icon();
    // Flushes what is queued for the hosts (up to 2 s), as Quit does.
    hub.shutdown();
    std::process::exit(0);
}

async fn stop_signal() {
    #[cfg(unix)]
    if let Ok(mut terminate) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}

/// Logs a stop by Ctrl+C, which leaves every session running in its host.
fn log_stopped(hub: &Hub) {
    log::line(format!(
        "stopped; {} session(s) keep running",
        hub.list().len()
    ));
}

/// Moves the former helper's logon entry to this exe, its options into helper.toml (see
/// [`autostart::on_background_start`]), and logs what happened. Never adds an entry.
#[cfg(windows)]
fn migrate_old_entry(exe: &std::path::Path) {
    match autostart::on_background_start_default(exe) {
        Ok(autostart::FirstStart::Migrated { command, moved }) => {
            let options: Vec<String> = [("listen", moved.listen), ("shell", moved.shell)]
                .into_iter()
                .filter_map(|(key, value)| Some(format!("{key} {}", value?)))
                .collect();
            let options = match options.is_empty() {
                true => String::new(),
                false => format!("; into helper.toml: {}", options.join(", ")),
            };
            log::line(format!(
                "moved the logon entry of vilicus-helper.exe to {command}{options}"
            ));
        }
        Ok(autostart::FirstStart::OldRemoved) => {
            log::line("removed the old logon entry of vilicus-helper.exe")
        }
        Ok(_) => {}
        Err(e) => log::line(format!(
            "couldn't move the old logon entry of vilicus-helper.exe: {e}"
        )),
    }
}

/// Starts the tray icon. Sessions matter more than the icon, so a failure is only logged.
#[cfg(windows)]
fn start_tray(hub: &Arc<Hub>, token: String, exe: PathBuf) {
    // A window that closed before this part started must not get a notice now.
    if let Err(e) = signal::reset(Signal::WindowClosed) {
        log::line(format!("couldn't reset the window-closed signal: {e}"));
    }
    let hub = hub.clone();
    // `%LOCALAPPDATA%\vilicus\notified.json`, beside the log.
    let notified_file = log::default_file().with_file_name("notified.json");
    let tray = tray::Tray {
        hub,
        token,
        exe,
        notified_file,
    };
    if let Err(e) = tray::spawn(tray) {
        log::line(format!("no tray icon: {e}"));
    }
}

#[cfg(not(windows))]
fn start_tray(_hub: &std::sync::Arc<Hub>, _token: String, _exe: PathBuf) {}

/// Shows output when started from a terminal: the process has no console of its own, so it
/// joins its parent's. Returns whether one was attached.
#[cfg(windows)]
pub fn attach_console() -> bool {
    // `install` starts the helper detached and sets this: it must not join the installing
    // terminal's console, or that terminal's Ctrl+C would stop it. (A start from the Run key
    // has no parent console anyway.)
    if std::env::var_os("VILICUS_DETACHED").is_some() {
        return false;
    }
    use std::os::windows::io::IntoRawHandle;
    use windows_sys::Win32::{
        Foundation::INVALID_HANDLE_VALUE,
        System::Console::{
            ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE,
            STD_OUTPUT_HANDLE, SetStdHandle,
        },
    };
    // SAFETY: plain Win32 calls with valid arguments.
    unsafe {
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return false;
        }
        // A windowless process started from a terminal gets no standard handles (unless the
        // terminal redirected them), so point the missing ones at the console.
        for which in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            let h = GetStdHandle(which);
            if (h.is_null() || h == INVALID_HANDLE_VALUE)
                && let Ok(out) = std::fs::OpenOptions::new().write(true).open("CONOUT$")
            {
                SetStdHandle(which, out.into_raw_handle());
            }
        }
    }
    true
}

#[cfg(not(windows))]
pub fn attach_console() -> bool {
    std::env::var_os("VILICUS_DETACHED").is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn build_info_describes_a_file() {
        use vilicus_build::testing::fake_exe;
        let dir = tempfile::tempdir().unwrap();
        let cases = [
            (
                fake_exe(0xAA64, Some("20261125T120000Z-abc1234|1")),
                "20261125T120000Z-abc1234 published arm64",
            ),
            (
                fake_exe(0x8664, Some("20261125T120000Z-abc1234-dirty|0")),
                "20261125T120000Z-abc1234-dirty not published x64",
            ),
            (
                fake_exe(0x014C, None),
                "no build id not published unknown processor",
            ),
        ];
        for (i, (bytes, expected)) in cases.into_iter().enumerate() {
            let path = dir.path().join(format!("vilicus{i}.exe"));
            std::fs::write(&path, bytes).unwrap();
            let info = vilicus_build::read_file(&path).unwrap();
            assert_eq!(describe(&info), expected);
        }
        let cli = Cli::try_parse_from(["vilicus", "build-info", "x.exe"]).expect("parses");
        assert!(matches!(cli.command, Command::BuildInfo { file: Some(_) }));
    }

    #[test]
    fn parses_background_with_options() {
        let cli = Cli::try_parse_from(["vilicus", "background", "--listen", "1.2.3.4:7777"])
            .expect("parses");
        let Command::Background(args) = cli.command else {
            panic!("not background");
        };
        assert_eq!(args.listen.as_deref(), Some("1.2.3.4:7777"));
    }

    #[test]
    fn the_old_run_command_is_background() {
        // The old helper's logon entry (`"...\vilicus-helper.exe" run --listen ...`) keeps
        // working when the new exe is copied over the old file name.
        let cli =
            Cli::try_parse_from(["vilicus", "run", "--listen", "1.2.3.4:7777"]).expect("parses");
        let Command::Background(args) = cli.command else {
            panic!("not background");
        };
        assert_eq!(args.listen.as_deref(), Some("1.2.3.4:7777"));
        // Hidden: no `run` line, no "[aliases: run]".
        let help = Cli::command().render_help().to_string();
        assert!(
            !help.contains("aliases") && !help.lines().any(|l| l.trim_start().starts_with("run")),
            "{help}"
        );
    }

    #[test]
    fn spawn_background_parses_and_is_hidden() {
        let cli = Cli::try_parse_from(["vilicus", autostart::SPAWN_BACKGROUND]).expect("parses");
        assert!(matches!(cli.command, Command::SpawnBackground));
        assert!(Cli::try_parse_from(["vilicus", "spawn-background", "x"]).is_err());
        let help = Cli::command().render_help().to_string();
        assert!(!help.contains("spawn"), "{help}");
    }

    #[test]
    fn the_host_commands_parse_and_are_hidden() {
        let id = Uuid::new_v4();
        let markers = Path::new(r"C:\m");
        let with = autostart::host_args(id, r"\\.\pipe\p", Some(markers));
        let without = autostart::host_args(id, r"\\.\pipe\p", None);
        for name in [autostart::SESSION_HOST, autostart::SPAWN_HOST] {
            for args in [&with, &without] {
                let line = ["vilicus".into(), name.into()]
                    .into_iter()
                    .chain(args.clone());
                let cli = Cli::try_parse_from(line).expect("parses");
                let (Command::SessionHost(parsed) | Command::SpawnHost(parsed)) = &cli.command
                else {
                    panic!("not a host command");
                };
                assert_eq!(parsed.id, id);
                assert_eq!(parsed.pipe, r"\\.\pipe\p");
                // What `spawn-host` passes on to `session-host`.
                assert_eq!(&parsed.args(), args);
            }
        }
        assert!(Cli::try_parse_from(["vilicus", "session-host", "--pipe", "p"]).is_err());
        assert!(
            Cli::try_parse_from(["vilicus", "spawn-host", "--id", "nope", "--pipe", "p"]).is_err()
        );
        let help = Cli::command().render_help().to_string();
        assert!(!help.contains("host"), "{help}");
    }

    #[test]
    fn only_the_host_commands_and_hook_run_quiet() {
        // A host joins no console, writes no log and takes no lock (see `main`).
        let id = Uuid::new_v4().to_string();
        for name in [autostart::SESSION_HOST, autostart::SPAWN_HOST] {
            let cli = Cli::try_parse_from(["vilicus", name, "--id", &id, "--pipe", "p"]).unwrap();
            assert!(cli.command.is_quiet(), "{name}");
        }
        assert!(
            Cli::try_parse_from(["vilicus", "hook"])
                .unwrap()
                .command
                .is_quiet()
        );
        let help = Cli::command().render_help().to_string();
        assert!(!help.contains("hook"), "{help}");
        for line in [
            &["vilicus", "background"][..],
            &["vilicus", "token"],
            &["vilicus", "install"],
            &["vilicus", "uninstall"],
            &["vilicus", autostart::SPAWN_BACKGROUND],
        ] {
            assert!(
                !Cli::try_parse_from(line).unwrap().command.is_quiet(),
                "{line:?}"
            );
        }
    }

    #[test]
    fn options_come_from_the_flag_then_helper_toml_then_the_default() {
        let flags = |listen: Option<&str>, shell: Option<&str>| RunArgs {
            listen: listen.map(String::from),
            token: None,
            shell: shell.map(String::from),
        };
        let file = |listen: Option<&str>, shell: Option<&str>| config::Options {
            listen: listen.map(String::from),
            shell: shell.map(String::from),
        };
        let pair = |listen: &str, shell: &str| (listen.to_string(), shell.to_string());
        assert_eq!(
            resolve_options(
                &flags(Some("1.1.1.1:1"), Some("flag.exe")),
                file(Some("2.2.2.2:2"), Some("file.exe"))
            ),
            pair("1.1.1.1:1", "flag.exe")
        );
        assert_eq!(
            resolve_options(
                &flags(None, None),
                file(Some("2.2.2.2:2"), Some("file.exe"))
            ),
            pair("2.2.2.2:2", "file.exe")
        );
        assert_eq!(
            resolve_options(
                &flags(Some("1.1.1.1:1"), None),
                file(None, Some("file.exe"))
            ),
            pair("1.1.1.1:1", "file.exe")
        );
        assert_eq!(
            resolve_options(&flags(None, None), file(None, None)),
            pair("0.0.0.0:7777", &default_shell())
        );
    }

    #[test]
    fn unknown_or_missing_command_is_an_error() {
        // No arguments is `vilicus.exe`'s own case (it opens the window), never the CLI's.
        assert!(Cli::try_parse_from(["vilicus", "bogus"]).is_err());
        assert!(Cli::try_parse_from(["vilicus"]).is_err());
    }
}
