#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod attention;
mod autofit;
mod config;
mod controller_form;
mod dialog;
mod downloads;
#[cfg(unix)]
mod external_terminal;
mod factory;
mod feed_view;
mod header;
mod idle_restart;
mod minimized;
mod onboarding;
mod path_copy;
mod performance;
mod privacy;
mod project_form;
mod settings;
mod sidebar;
mod switching;
mod terminal;
mod theme;
mod tree;
mod uploads;
mod web_ui;

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use idle_restart::Reopen;
use vilicus_helper::{
    autostart, config as helper_config, icon, instance,
    signal::{self, Signal},
};

const OLD_HELPER_NOTE: &str = "An older Vilicus helper is running on this PC. To switch to this version, quit vilicus-helper.exe in Task Manager (this stops the agents it runs), then open Vilicus again.";

/// What the window does at start, from what already runs on this computer.
#[derive(Debug, PartialEq, Eq)]
enum Startup {
    /// A window is open: bring it forward and exit.
    FocusOther,
    Open {
        /// No helper of either kind runs: start the background part.
        start_background: bool,
        /// The former `vilicus-helper.exe` runs (the helper lock is held, the new background
        /// part's is not): tell the user to quit it.
        old_helper: bool,
    },
}

fn startup(window_free: bool, helper_running: bool, background_running: bool) -> Startup {
    if !window_free {
        return Startup::FocusOther;
    }
    Startup::Open {
        start_background: !helper_running,
        old_helper: helper_running && !background_running,
    }
}

/// Any argument means the command line (`vilicus background`, `token`, ...); none opens the
/// window. Keeping it a function of the count makes the rule testable.
fn is_cli(arg_count: usize) -> bool {
    arg_count > 1
}

/// `vilicus mcp ...`: the controllers' tool server, which Claude Code runs over stdio. It goes
/// before the helper's command line: it joins no console and starts no log.
fn is_mcp(args: &[OsString]) -> bool {
    args.get(1).is_some_and(|a| a == "mcp")
}

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().collect();
    if args.len() == 2 && args[1] == "test-onboarding" {
        return match run_onboarding_test() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                vilicus_helper::cli::attach_console();
                eprintln!("Cannot run onboarding test: {e}");
                ExitCode::FAILURE
            }
        };
    }
    if is_mcp(&args) {
        return vilicus_mcp::main(args);
    }
    if is_cli(args.len()) {
        if args[1] == "web" {
            vilicus_helper::cli::attach_console();
            return match vilicus_web::cli(std::env::args().skip(2)) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("{e:#}");
                    ExitCode::FAILURE
                }
            };
        }
        return vilicus_helper::cli::main(vilicus_web::start_configured);
    }
    match run_window() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Lets the window we ask to show come to the front although we aren't the foreground
/// process (the tray's "Open Vilicus" does the same before it starts us).
fn allow_foreground() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};
        // SAFETY: a plain Win32 call without pointers.
        unsafe { AllowSetForegroundWindow(ASFW_ANY) };
    }
}

#[derive(Default)]
struct Launch {
    notes: Vec<String>,
    first_launch: bool,
    launcher: Option<std::thread::JoinHandle<std::io::Result<()>>>,
    /// How the window before this one was, when it restarted itself.
    reopen: Reopen,
}

/// Finish token creation and logon migration before either side reads the
/// configuration. The short-lived launcher can run alongside window creation.
fn prepare_background() -> Launch {
    let mut notes = Vec::new();
    let mut first_launch = !config::machines_file().exists();
    // Before the background part starts, so This PC in machines.toml gets the token on the
    // first frame. Created atomically: a background part starting meanwhile reads this one.
    if let Err(e) = helper_config::load_or_create_token(&helper_config::config_file()) {
        notes.push(format!("Couldn't read this PC's token: {e}"));
    }
    // Probe before starting the background part: it would make the probes answer "running".
    let helper_running = instance::is_running().unwrap_or(false);
    let background_running = instance::background_running().unwrap_or(false);
    let plan = startup(true, helper_running, background_running);
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            notes.push(format!("Couldn't find vilicus.exe: {e}"));
            return Launch {
                notes,
                first_launch,
                ..Default::default()
            };
        }
    };
    // Also moves an old helper's entry and its options, before the background part reads them.
    match autostart::on_window_start_default(&exe) {
        // A new PC can already have a roaming machines.toml.
        Ok(autostart::FirstStart::Installed(_)) => first_launch = true,
        Ok(_) => {}
        Err(e) => notes.push(format!("Couldn't set up start at logon: {e}")),
    }
    let mut launcher = None;
    if let Startup::Open {
        start_background,
        old_helper,
    } = plan
    {
        // Through `spawn-background`: outside this window's process tree, so ending the window
        // (or its process tree) leaves the agents running.
        if start_background {
            match std::thread::Builder::new()
                .name("background-launch".into())
                .spawn(move || autostart::start_background(&exe))
            {
                Ok(handle) => launcher = Some(handle),
                Err(e) => notes.push(format!("Couldn't start the background part: {e}")),
            }
        }
        if old_helper {
            notes.push(OLD_HELPER_NOTE.to_owned());
        }
    }
    Launch {
        notes,
        first_launch,
        launcher,
        reopen: Reopen::default(),
    }
}

/// What `run_window` does once the window has closed.
#[derive(Debug, PartialEq, Eq)]
enum AfterClose {
    /// Restart, pressed or automatic: start this exe (after letting go of the window lock).
    Restart(PathBuf, Reopen),
    /// Tell the background part the window closed (it shows its "still running" notice).
    RaiseClosed,
    /// The tray's Quit closed the window: nothing to tell, nothing to start.
    Nothing,
}

/// A Quit wins over a Restart, so quitting never opens a window.
fn after_close(quitting: bool, restart: Option<(PathBuf, Reopen)>) -> AfterClose {
    match (quitting, restart) {
        (true, _) => AfterClose::Nothing,
        (false, Some((exe, reopen))) => AfterClose::Restart(exe, reopen),
        (false, None) => AfterClose::RaiseClosed,
    }
}

/// A restart that couldn't start the new window ends like a normal close, so the background
/// part still shows its "still running" notice. (Not logged: the window never opens
/// `helper.log`, and the notice is what the user can see.)
fn after_failed_restart() -> AfterClose {
    AfterClose::RaiseClosed
}

/// Starts `exe` with no arguments (a window), detached from this process like the tray's
/// "Open Vilicus", to open as `reopen` says.
fn start_window(exe: &Path, reopen: Reopen) -> std::io::Result<()> {
    let mut cmd = Command::new(exe);
    // Not Claude Code's session markers nor this part's own settings, and no inherited pipe.
    for name in vilicus_helper::child_env::private_vars() {
        cmd.env_remove(name);
    }
    if reopen != Reopen::default() {
        cmd.env(idle_restart::ENV, reopen.to_env());
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Not waited for: dropping the `Child` leaves the new window running.
    cmd.spawn().map(drop)
}

fn run_onboarding_test() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(unix)]
    let dir = tempfile::Builder::new()
        .prefix("vilicus-onboarding-")
        .tempdir_in("/tmp")
        .or_else(|_| {
            tempfile::Builder::new()
                .prefix("vilicus-onboarding-")
                .tempdir()
        })?;
    #[cfg(not(unix))]
    let dir = tempfile::Builder::new()
        .prefix("vilicus-onboarding-")
        .tempdir()?;
    let _instance = vilicus_helper::onboarding_test::Instance::start(dir.path())?;
    open_window(
        Launch {
            first_launch: true,
            ..Default::default()
        },
        Arc::default(),
        Arc::default(),
    )?;
    Ok(())
}

fn window_title() -> &'static str {
    if vilicus_helper::onboarding_test::directory().is_some() {
        "Vilicus — Onboarding test"
    } else {
        "Vilicus"
    }
}

fn run_window() -> eframe::Result<()> {
    // Held for the whole run: it is what makes this the only window.
    let mut guard = match instance::acquire_window() {
        Ok(Some(g)) => Some(g),
        Ok(None) => {
            allow_foreground();
            let _ = signal::raise(Signal::ShowWindow);
            return Ok(());
        }
        // Can't tell: better a second window than none.
        Err(_) => None,
    };
    // Capture the original name before an update can replace the running image.
    #[cfg(target_os = "macos")]
    let _ = app::installed_path();
    let mut launch = prepare_background();
    launch.reopen = std::env::var(idle_restart::ENV)
        .map(|value| Reopen::from_env(&value))
        .unwrap_or_default();
    let quitting = Arc::new(AtomicBool::new(false));
    let restart = Arc::new(Mutex::new(None));
    let result = open_window(launch, quitting.clone(), restart.clone());
    let target = restart.lock().unwrap_or_else(|e| e.into_inner()).take();
    let mut next = after_close(quitting.load(Ordering::SeqCst), target);
    if let AfterClose::Restart(exe, reopen) = &next {
        // Let go of the window lock first: otherwise the new window finds this one and
        // only asks it to show itself.
        drop(guard.take());
        // This window is gone already, so don't give up at the first try: the file may be held
        // for a moment, by a virus scanner for one.
        let started = (0..5).any(|attempt| {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            start_window(exe, *reopen).is_ok()
        });
        if !started {
            next = after_failed_restart();
        }
    }
    if next == AfterClose::RaiseClosed {
        let _ = signal::raise(Signal::WindowClosed);
    }
    result
}

fn open_window(
    launch: Launch,
    quitting: Arc<AtomicBool>,
    restart: Arc<Mutex<Option<(PathBuf, Reopen)>>>,
) -> eframe::Result<()> {
    let takes_focus = !(launch.reopen.background || launch.reopen.minimized);
    let _logs = vilicus_helper::action_log::init();
    let options = eframe::NativeOptions {
        persistence_path: vilicus_helper::onboarding_test::directory()
            .map(|dir| dir.join("window")),
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title(window_title())
            .with_inner_size([1280.0, 800.0])
            .with_active(takes_focus)
            .with_icon(eframe::egui::IconData {
                rgba: icon::rgba(64),
                width: 64,
                height: 64,
            }),
        // Otherwise macOS brings the whole application forward at its start.
        #[cfg(target_os = "macos")]
        event_loop_builder: (!takes_focus).then(|| -> eframe::EventLoopBuilderHook {
            use winit::platform::macos::EventLoopBuilderExtMacOS;
            Box::new(|builder| {
                builder.with_activate_ignoring_other_apps(false);
            })
        }),
        ..Default::default()
    };
    eframe::run_native(
        if vilicus_helper::onboarding_test::directory().is_some() {
            "vilicus-onboarding-test"
        } else {
            "vilicus"
        },
        options,
        Box::new(move |cc| {
            // Let the Linux compositor place the window inside its work area on startup.
            // eframe has already applied saved fullscreen state by this point.
            #[cfg(target_os = "linux")]
            if let Some(window) = cc.winit_window() {
                window.set_fullscreen(None);
            }
            Ok(Box::new(app::App::new(cc, launch, quitting, restart)))
        }),
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{
        AfterClose, OsString, Reopen, Startup, after_close, after_failed_restart, is_cli, is_mcp,
        startup,
    };

    #[test]
    fn mcp_is_the_tool_server_before_the_cli() {
        let args = |line: &[&str]| -> Vec<OsString> { line.iter().map(OsString::from).collect() };
        assert!(is_mcp(&args(&["vilicus", "mcp", "--project", "Acme"])));
        assert!(is_mcp(&args(&["vilicus", "mcp"])));
        assert!(!is_mcp(&args(&["vilicus"])));
        assert!(!is_mcp(&args(&["vilicus", "background"])));
        assert!(!is_mcp(&args(&["vilicus", "token", "mcp"])));
    }

    #[test]
    fn any_argument_is_the_cli_and_none_is_the_window() {
        assert!(!is_cli(1), "the exe name alone opens the window");
        assert!(
            is_cli(2),
            "a subcommand, or a typo of one, never opens a window"
        );
    }

    #[test]
    fn startup_follows_what_runs() {
        assert_eq!(startup(false, true, true), Startup::FocusOther);
        let open = |start_background, old_helper| Startup::Open {
            start_background,
            old_helper,
        };
        assert_eq!(startup(true, false, false), open(true, false));
        assert_eq!(startup(true, true, false), open(false, true));
        assert_eq!(startup(true, true, true), open(false, false));
    }

    #[test]
    fn after_close_restarts_only_when_asked_and_never_after_a_quit() {
        let exe = PathBuf::from(r"C:\x\vilicus.exe");
        let reopen = Reopen {
            minimized: true,
            ..Default::default()
        };
        assert_eq!(
            after_close(false, Some((exe.clone(), reopen))),
            AfterClose::Restart(exe.clone(), reopen)
        );
        assert_eq!(after_close(false, None), AfterClose::RaiseClosed);
        assert_eq!(after_close(true, None), AfterClose::Nothing);
        assert_eq!(after_close(true, Some((exe, reopen))), AfterClose::Nothing);
        assert_eq!(
            after_failed_restart(),
            AfterClose::RaiseClosed,
            "a failed start still tells the background part the window closed"
        );
    }
}
