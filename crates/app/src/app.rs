//! The application: config, client, window layout.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use eframe::egui::{
    self, Button, Color32, FontData, FontDefinitions, FontFamily, Frame, Margin, RichText,
};
use serde::{Deserialize, Serialize};
use vilicus_build::{Build, BuildId};
use vilicus_client::{
    Client, ConnState, NewSession, SessionInfo, SessionStatus, Uuid, machines::MachineList,
};
#[cfg(not(target_os = "macos"))]
use vilicus_client::{UPDATE_MAX_SIZE, update::is_local_drive};
use vilicus_helper::signal::{Signal, Waiter};
use vilicus_term::Screen;

use crate::{
    attention::{self, Attention},
    autofit::{AutoFit, FitInput, FitStep},
    config,
    controller_form::{self, ControllerAction, ControllerRequest, RootDialog, RootReply, Tab},
    feed_view::{self, FeedAction, FeedView},
    header::{self, HeaderAction},
    idle_restart::{IdleRestart, Next, Reopen},
    minimized::{Minimized, SavedPlace},
    performance::{Counts, Performance},
    project_form::{self, Dialogs, FormReply, ProjectAction, SessionAction},
    sidebar::{self, ShellForm, SidebarAction, SidebarState},
    switching::History,
    terminal,
    theme::{self, color},
    tree::{self, MachineView, Tree},
};

/// Size a new session starts at before the pane's grid is known (no frame drawn yet).
const START_SIZE: (u16, u16) = (120, 32);

/// eframe storage keys.
const KEY_SELECTED: &str = "selected";
const KEY_PENDING_CLOSES: &str = "pending_closes";
const KEY_FORMS: &str = "forms";
/// This computer's name, as the helper reports it as `hostname`.
pub fn computer_name() -> String {
    vilicus_helper::hostname_or("")
}

#[cfg(target_os = "macos")]
pub(crate) fn installed_path() -> Option<&'static Path> {
    static INSTALLED: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    INSTALLED
        .get_or_init(|| std::env::current_exe().ok()?.canonicalize().ok())
        .as_deref()
}

#[cfg(target_os = "macos")]
fn is_local_drive(path: &Path) -> bool {
    installed_path() == Some(path)
}

/// The exe to restart into: the local machine's, when this window has a build and the local
/// background part runs a newer one from a local drive. A development window (no build) never
/// asks. Before it is started, [`restart_checked`] asks the file itself.
pub fn restart_target(window: Option<&Build>, machines: &[MachineView]) -> Option<PathBuf> {
    let window = window?;
    let local = machines.iter().find(|m| m.local)?;
    let running = local.build.as_ref()?;
    (running.id > window.id)
        .then(|| local.exe.as_ref().map(PathBuf::from))
        .flatten()
        .filter(|exe| is_local_drive(exe))
}

/// Whether Restart may start `exe`: a file on a local drive, of at most `UPDATE_MAX_SIZE`
/// bytes, whose stamp carries a build newer than the window's. "Local" and the path come from
/// whichever helper claims this computer's name, so the file is checked, not its word.
/// Blocking: reads the file.
pub fn restart_checked(window: &Build, exe: &Path) -> bool {
    if !is_local_drive(exe) {
        return false;
    }
    #[cfg(target_os = "macos")]
    return vilicus_helper::update::macos::restart_verified(exe, window);
    #[cfg(not(target_os = "macos"))]
    {
        let fits = std::fs::metadata(exe).is_ok_and(|m| m.is_file() && m.len() <= UPDATE_MAX_SIZE);
        fits && vilicus_build::read_file(exe)
            .is_ok_and(|info| info.build.is_some_and(|build| build.id > window.id))
    }
}

/// The task form's last command per project key.
const KEY_TASK_COMMANDS: &str = "task_commands";
/// Keys of the folded projects.
const KEY_COLLAPSED: &str = "collapsed_projects";
/// Whether the sidebar is folded to the rail.
const KEY_RAIL_FOLDED: &str = "rail_folded";
const KEY_COMPUTERS_COLLAPSED: &str = "computers_collapsed";

/// The sidebar's remembered state (folded rail, folded projects, last commands); everything
/// else in it starts empty.
fn load_sidebar(storage: Option<&dyn eframe::Storage>) -> SidebarState {
    SidebarState {
        rail_folded: storage
            .and_then(|st| eframe::get_value(st, KEY_RAIL_FOLDED))
            .unwrap_or_default(),
        computers_collapsed: storage
            .and_then(|st| eframe::get_value(st, KEY_COMPUTERS_COLLAPSED))
            .unwrap_or_default(),
        collapsed: storage
            .and_then(|st| eframe::get_value(st, KEY_COLLAPSED))
            .unwrap_or_default(),
        commands: storage
            .and_then(|st| eframe::get_value(st, KEY_TASK_COMMANDS))
            .unwrap_or_default(),
        ..SidebarState::default()
    }
}

fn save_sidebar(storage: &mut dyn eframe::Storage, state: &SidebarState) {
    eframe::set_value(storage, KEY_RAIL_FOLDED, &state.rail_folded);
    eframe::set_value(storage, KEY_COMPUTERS_COLLAPSED, &state.computers_collapsed);
    eframe::set_value(storage, KEY_TASK_COMMANDS, &state.commands);
    eframe::set_value(storage, KEY_COLLAPSED, &state.collapsed);
}

/// The remembered selection: machines are identified by name, as their order in
/// `machines.toml` may change.
#[derive(Clone, Serialize, Deserialize)]
struct SavedSelection {
    machine: String,
    id: Uuid,
}

/// Network members can change address and name while they are away. Older helpers
/// without a machine ID are identified by their configured address.
#[derive(Serialize, Deserialize)]
enum CloseTarget {
    Member(Uuid),
    Address(String),
}

#[derive(Serialize, Deserialize)]
struct PendingClose {
    machine: CloseTarget,
    #[serde(skip)]
    sent_on: Option<Uuid>,
}

impl PendingClose {
    fn for_machine(state: &vilicus_client::MachineState) -> Self {
        let machine = match state.machine_id.or(state.config.id) {
            Some(id) => CloseTarget::Member(id),
            None => CloseTarget::Address(state.config.address.clone()),
        };
        Self {
            machine,
            sent_on: None,
        }
    }

    /// Keep the request until this machine supplies a fresh list without the session.
    fn reconcile(
        &mut self,
        id: Uuid,
        state: &vilicus_client::MachineState,
        send: impl FnOnce(Uuid),
    ) -> bool {
        let Some(connection) = state.session_list_connection else {
            return true;
        };
        let matches = match &self.machine {
            CloseTarget::Member(id) => state.machine_id == Some(*id),
            CloseTarget::Address(address) => state.config.address == *address,
        };
        if !matches {
            return true;
        }
        if !state.sessions.iter().any(|session| session.id == id) {
            return false;
        }
        if self.sent_on != Some(connection) {
            send(connection);
            self.sent_on = Some(connection);
        }
        true
    }
}

/// Per machine name: (command, working folder) of the "+ Shell" form.
type SavedForms = HashMap<String, (String, String)>;

pub struct App {
    onboarding: Option<crate::onboarding::Onboarding>,
    performance: Performance,
    settings: crate::settings::Settings,
    downloads: crate::downloads::Downloads,
    uploads: crate::uploads::Uploads,
    path_copy: crate::path_copy::PathCopy,
    client: Option<Client>,
    config_error: Option<String>,
    selected: Option<(usize, Uuid)>,
    history: History,
    #[cfg(windows)]
    hwnd: Option<std::num::NonZeroIsize>,
    #[cfg(windows)]
    tabs: Option<crate::switching::windows_tabs::Tabs>,
    /// The session this window views (attached in the client); follows `selected`.
    attached: Option<(usize, Uuid)>,
    /// How long the window has been minimized; `may_view` is its answer for this tick.
    minimized: Minimized,
    /// False once the window has been minimized for `minimized::KEEP_VIEWING` seconds: it
    /// then views no session.
    may_view: bool,
    /// The steady clock `minimized` runs on (egui's frame time stops while minimized).
    clock: Instant,
    /// The sidebar's forms, folded projects and commands per project.
    sidebar: SidebarState,
    /// The project form, the Remove question, and the requests whose failures show at their
    /// machine (rename, move, remove).
    projects: Dialogs,
    /// The session whose Close is waiting for confirmation.
    confirm_close: Option<(usize, Uuid)>,
    pending_closes: HashMap<Uuid, PendingClose>,
    /// The selection from the last run, applied once its session shows up in the list.
    restore: Option<SavedSelection>,
    /// The form texts from the last run (or from before a reload), applied by `load`.
    saved_forms: SavedForms,
    /// The terminal pane's grid in the last frame: new sessions start at this size.
    pane: Option<(u16, u16)>,
    /// Resizes the shown session after local changes (grid, selection, focus).
    autofit: AutoFit,
    /// Problems from starting up (logon entry, background part), shown in the sidebar.
    notes: Vec<String>,
    launcher: Option<std::thread::JoinHandle<std::io::Result<()>>>,
    /// Set by the signal thread: bring the window forward.
    show: Arc<AtomicBool>,
    /// Set by the signal thread when a "needs you" notification was clicked: show the feed.
    show_feed: Arc<AtomicBool>,
    /// The feed pane: its chip, unsent replies and opened summary.
    feed: FeedView,
    /// Tells the window about the count of what waits for the user (title, icon, flash).
    attention: Attention,
    /// Set by the signal thread on the tray's Quit; main reads it after the window closed.
    quitting: Arc<AtomicBool>,
    /// The build this window runs (`None` for a development build).
    build: Option<Build>,
    /// Set by Restart: the exe `main` starts once the window has closed, and how it opens.
    restart: Arc<Mutex<Option<(PathBuf, Reopen)>>>,
    /// When the window may restart itself into a newer build.
    idle: IdleRestart,
    /// Set until the first frames after a restart are drawn: only a window already shown can be
    /// minimized, or sent behind the active one if it is maximized (showing it raises it).
    reopening: Option<Reopen>,
    saved_place: SavedPlace,
    /// The machine list: this computer's own machine (always machine 0, from `helper.toml`),
    /// the machines of `machines.toml` besides it, and the network that adds its members (kept
    /// across a new client, as the machine ids are).
    machine_list: MachineList,
}

/// The machine (index) a feed entry's session runs on: the one whose network id is `machine`,
/// else (a network of one has no id) the one that lists the session.
fn machine_of(machines: &[MachineView], machine: Uuid, session: Uuid) -> Option<usize> {
    machines
        .iter()
        .position(|v| v.net.id == Some(machine))
        .or_else(|| {
            machines
                .iter()
                .position(|v| v.sessions.iter().any(|s| s.id == session))
        })
}

/// What the signal flags ask the window to do (consumes `show`; `quit` stays set, as main
/// reads it afterwards).
fn viewport_commands(show: bool, quit: bool) -> Vec<egui::ViewportCommand> {
    let mut commands = Vec::new();
    if show {
        commands.extend([
            egui::ViewportCommand::Minimized(false),
            egui::ViewportCommand::Visible(true),
            egui::ViewportCommand::Focus,
        ]);
    }
    if quit {
        commands.push(egui::ViewportCommand::Close);
    }
    commands
}

/// Turns the signal thread's flags into viewport commands (consuming `show`).
fn apply_signals(ctx: &egui::Context, show: &AtomicBool, quitting: &AtomicBool) {
    let show = show.swap(false, Ordering::SeqCst);
    for command in viewport_commands(show, quitting.load(Ordering::SeqCst)) {
        ctx.send_viewport_cmd(command);
    }
}

/// Sets the flag `signal` asks for: `show` (bring the window forward), `show_feed` (a "needs
/// you" notification was clicked) or `quitting`. False once no more signals are waited for (a
/// quit).
fn note_signal(
    signal: Signal,
    show: &AtomicBool,
    show_feed: &AtomicBool,
    quitting: &AtomicBool,
) -> bool {
    match signal {
        Signal::ShowWindow => show.store(true, Ordering::SeqCst),
        Signal::ShowFeed => show_feed.store(true, Ordering::SeqCst),
        Signal::Quit => quitting.store(true, Ordering::SeqCst),
        Signal::WindowClosed | Signal::Up | Signal::CheckUpdates => {}
    }
    signal != Signal::Quit
}

/// Waits for the other part's signals; ends when waiting fails (an infinite wait never times
/// out, so `None` is a failure) or after a quit. The window is the only waiter of each of them
/// (named events are auto-reset: a second waiter could take one first).
fn spawn_signal_thread(
    ctx: egui::Context,
    show: Arc<AtomicBool>,
    show_feed: Arc<AtomicBool>,
    quitting: Arc<AtomicBool>,
) {
    // No reset of a pending Quit: a Quit raised while no window was open is already lost (the
    // event exists only while someone has it open), and a reset here could swallow a real one.
    // Nor of a pending ShowFeed: the tray holds one for a window that is only being opened.
    let signals = [Signal::ShowWindow, Signal::Quit, Signal::ShowFeed];
    let Ok(waiter) = Waiter::new(&signals) else {
        return;
    };
    std::thread::spawn(move || {
        while let Some(signal) = waiter.wait(None) {
            let more = note_signal(signal, &show, &show_feed, &quitting);
            ctx.request_repaint();
            if !more {
                break;
            }
        }
    });
}

/// Whether a request to join a network still runs (its codes are compared in this window).
fn joining(join: Option<&vilicus_protocol::JoinProgress>) -> bool {
    use vilicus_protocol::JoinProgress::*;
    matches!(
        join,
        Some(Connecting { .. } | Code { .. } | Confirmed { .. })
    )
}

/// What egui itself holds that a restart would lose or interrupt.
fn held_open(ctx: &egui::Context) -> Option<&'static str> {
    let labels = ctx.plugin::<egui::text_selection::LabelSelectionState>();
    let selected = labels.lock().has_selection();
    let reasons = [
        (terminal::covered(ctx), "a menu"),
        (ctx.input(|i| i.pointer.any_down()), "the mouse"),
        (selected, "selected text"),
    ];
    let open = reasons.into_iter().find(|(holds, _)| *holds);
    open.map(|(_, reason)| reason)
}

/// Puts a window that opens without the keyboard behind the one in use, instead of over it.
#[cfg(windows)]
fn place_behind_active_window(hwnd: std::num::NonZeroIsize) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GW_HWNDNEXT, GWL_EXSTYLE, GetForegroundWindow, GetWindow, GetWindowLongW, IsWindowVisible,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos, WS_EX_TOPMOST,
    };
    let own = hwnd.get() as windows_sys::Win32::Foundation::HWND;
    // SAFETY: plain calls; `own` is this process's window, and a window that is gone by now
    // only makes them fail.
    unsafe {
        let mut active = GetForegroundWindow();
        // Placed after an always-on-top window, ours would become one too: go on to the first
        // normal one below it. A bound, as the order can change meanwhile.
        for _ in 0..1000 {
            if active.is_null() {
                return;
            }
            let topmost = GetWindowLongW(active, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST != 0;
            if active != own && !topmost && IsWindowVisible(active) != 0 {
                let flags = SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE;
                SetWindowPos(own, active, 0, 0, 0, 0, flags);
                return;
            }
            active = GetWindow(active, GW_HWNDNEXT);
        }
    }
}

/// What the header and pane need to know about the selected session, copied under a brief
/// lock.
struct Selection {
    performance_reports: bool,
    machine: String,
    info: Option<SessionInfo>,
    offline: bool,
}

impl Selection {
    fn name(&self) -> String {
        self.info
            .as_ref()
            .map_or_else(|| "session".to_owned(), sidebar::display_name)
    }

    /// Typed keys reach the session only while it runs and its machine is connected.
    fn accepts_input(&self) -> bool {
        !self.offline
            && self
                .info
                .as_ref()
                .is_some_and(|i| i.status == SessionStatus::Running)
    }
}

/// Session `id` of machine `m` to drop files on, or why it can't take them.
fn upload_target(
    client: &Client,
    m: usize,
    id: Uuid,
    sel: &Selection,
) -> Result<crate::uploads::Target, String> {
    let machine = &sel.machine;
    if sel.offline {
        return Err(format!("{machine} is offline"));
    }
    if !sel.accepts_input() {
        return Err("This session has ended".into());
    }
    let s = client.lock(m);
    if m != 0 && s.config.key.is_none() {
        return Err("Join the machine network to upload files".into());
    }
    if m != 0 && !s.supports(vilicus_protocol::FEATURE_FILE_UPLOADS) {
        return Err(format!("Update Vilicus on {machine} to upload files"));
    }
    let project = sel.info.as_ref().and_then(|i| i.project.clone());
    Ok(crate::uploads::Target {
        session: id,
        machine: machine.clone(),
        member: s.config.id,
        local: m == 0,
        place: project.unwrap_or_else(|| sel.name()),
        bracketed: (s.screens.get(&id)).is_some_and(|screen| screen.vt().bracketed_paste()),
    })
}

impl App {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        launch: crate::Launch,
        quitting: Arc<AtomicBool>,
        restart: Arc<Mutex<Option<(PathBuf, Reopen)>>>,
    ) -> App {
        let crate::Launch {
            mut notes,
            first_launch,
            launcher,
            reopen,
        } = launch;
        install_fonts(&cc.egui_ctx);
        install_style(&cc.egui_ctx);
        let show = Arc::new(AtomicBool::new(false));
        let show_feed = Arc::new(AtomicBool::new(reopen.feed));
        if vilicus_helper::onboarding_test::directory().is_none() {
            spawn_signal_thread(
                cc.egui_ctx.clone(),
                show.clone(),
                show_feed.clone(),
                quitting.clone(),
            );
        }
        let onboarding = crate::onboarding::Onboarding::open(
            vilicus_helper::log::default_file().with_file_name("onboarding"),
            first_launch,
        )
        .unwrap_or_else(|e| {
            notes.push(format!("Couldn't open first-run setup: {e}"));
            None
        });
        let mut app = App {
            onboarding,
            performance: Performance::new(cc.egui_ctx.clone(), computer_name()),
            settings: Default::default(),
            downloads: Default::default(),
            uploads: Default::default(),
            path_copy: Default::default(),
            client: None,
            config_error: None,
            selected: None,
            history: History::default(),
            #[cfg(windows)]
            hwnd: {
                use raw_window_handle::{HasWindowHandle, RawWindowHandle};
                cc.window_handle().ok().and_then(|h| match h.as_raw() {
                    RawWindowHandle::Win32(window) => Some(window.hwnd),
                    _ => None,
                })
            },
            #[cfg(windows)]
            tabs: crate::switching::windows_tabs::Tabs::new(cc),
            attached: None,
            minimized: Minimized::default(),
            may_view: true,
            clock: Instant::now(),
            sidebar: SidebarState {
                hide_project_names: vilicus_helper::config::project_names_hidden(
                    &vilicus_helper::config::hidden_names_file(),
                ),
                ..load_sidebar(cc.storage)
            },
            projects: Dialogs::default(),
            confirm_close: None,
            pending_closes: cc
                .storage
                .and_then(|st| eframe::get_value(st, KEY_PENDING_CLOSES))
                .unwrap_or_default(),
            restore: cc
                .storage
                .and_then(|st| eframe::get_value(st, KEY_SELECTED)),
            saved_forms: cc
                .storage
                .and_then(|st| eframe::get_value(st, KEY_FORMS))
                .unwrap_or_default(),
            pane: None,
            autofit: AutoFit::default(),
            notes,
            launcher,
            show,
            show_feed,
            feed: FeedView::default(),
            attention: Attention::default(),
            quitting,
            build: vilicus_build::current(),
            restart,
            idle: IdleRestart::default(),
            reopening: (reopen.background || reopen.minimized).then_some(reopen),
            saved_place: SavedPlace::new(cc.storage),
            machine_list: MachineList::default(),
        };
        #[cfg(windows)]
        if let (Some(hwnd), Some(_)) = (app.hwnd, app.reopening) {
            place_behind_active_window(hwnd);
        }
        app.load(&cc.egui_ctx);
        app
    }

    /// (Re)reads `machines.toml` and connects to this computer, the members of its network and
    /// the extra machines. The selection and the "+ Shell" form texts carry over by machine
    /// name; the task form and the project dialogs close (their requests went to the client
    /// being replaced).
    fn load(&mut self, ctx: &egui::Context) {
        self.drop_client();
        if vilicus_helper::onboarding_test::directory().is_some() {
            self.machine_list.local = config::local_machine(&config::helper_file());
            self.connect(ctx);
            return;
        }
        match config::load_or_create(&config::machines_file(), &config::helper_file()) {
            Ok(extras) => {
                self.machine_list.local = config::local_machine(&config::helper_file());
                self.machine_list.extras = extras;
                self.connect(ctx);
            }
            Err(e) => self.config_error = Some(e),
        }
    }

    /// A new client for the machines the network and `machines.toml` ask for now (the same
    /// carrying over as `load`).
    fn rebuild(&mut self, ctx: &egui::Context) {
        self.drop_client();
        self.connect(ctx);
    }

    /// Ends the client, keeping what carries over to the next one.
    fn drop_client(&mut self) {
        if let Some(onboarding) = &mut self.onboarding {
            onboarding.client_reset();
        }
        self.performance.client_reset();
        self.downloads.client_reset();
        self.uploads.client_reset();
        self.path_copy.client_reset();
        self.feed.client_reset();
        self.restore = self.selection_to_save();
        self.saved_forms = self.forms_to_save();
        self.client = None;
        self.sidebar.forget_requests();
        self.projects = Dialogs::default();
        // A new client can assign the same machine index to a different computer.
        self.history = History::default();
        #[cfg(windows)]
        if let Some(tabs) = &mut self.tabs {
            tabs.clear();
        }
        self.selected = None;
        self.attached = None;
        self.confirm_close = None;
    }

    fn connect(&mut self, ctx: &egui::Context) {
        let machines = self.machine_list.desired();
        self.sidebar.shell_forms = machines
            .iter()
            .map(|m| {
                let mut form = ShellForm::default();
                if let Some((command, cwd)) = self.saved_forms.get(&m.name) {
                    form.command = command.clone();
                    form.cwd = cwd.clone();
                }
                form
            })
            .collect();
        let ctx = ctx.clone();
        let wake = self.performance.wake.clone();
        self.client = Some(Client::new(
            machines,
            Arc::new(move || {
                wake.notified();
                ctx.request_repaint();
            }),
        ));
        self.config_error = None;
    }

    /// Makes the client's list the one the network asks for (see [`MachineList::sync`]):
    /// renames and moved addresses are applied to the machines as they are, members that came
    /// or went get a new client.
    fn sync_machines(&mut self, ctx: &egui::Context) {
        let Some(client) = &self.client else { return };
        if self.machine_list.sync(client).is_some() {
            // `connect` asks the list again: the same machines.
            self.rebuild(ctx);
        }
    }

    /// The selection by machine name; the one from the last run while that isn't applied yet
    /// (e.g. its machine is offline).
    fn selection_to_save(&self) -> Option<SavedSelection> {
        self.selected
            .and_then(|(m, id)| {
                let machine = self.client.as_ref()?.lock(m).config.name.clone();
                Some(SavedSelection { machine, id })
            })
            .or_else(|| self.restore.clone())
    }

    /// The "+ Shell" forms by machine name, over the saved ones of machines not shown.
    fn forms_to_save(&self) -> SavedForms {
        let mut forms = self.saved_forms.clone();
        if let Some(client) = &self.client {
            let shown = self.sidebar.shell_forms.iter().enumerate();
            for (m, form) in shown.take(client.machine_count()) {
                let name = client.lock(m).config.name.clone();
                forms.insert(name, (form.command.clone(), form.cwd.clone()));
            }
        }
        forms
    }

    /// Takes what the machines answered, under one lock per machine: the task form's outcome
    /// (and those of forms closed while waiting), then the session a "+ Shell" started. Either
    /// selects the new session (a task's only if the selection is still the one at Start). A
    /// task session's `spawned` notice goes with its outcome, so it selects nothing later; a
    /// "+ Shell" one also clears that machine's earlier error. Then the answers to the project
    /// dialogs' requests: under the project form's fields, or as the machine's error.
    fn take_answers(&mut self, ctx: &egui::Context, frame: &mut Counts) {
        let Some(client) = &self.client else { return };
        let mut started_task = false;
        let mut saved_project = false;
        for m in 0..client.machine_count() {
            let start = Instant::now();
            let mut guard = client.lock(m);
            frame.max_lock_us = frame.max_lock_us.max(start.elapsed().as_micros() as u64);
            let s = &mut *guard;
            let activity = std::mem::take(&mut s.terminal_activity);
            frame.output_bytes += activity.bytes;
            frame.snapshots += activity.snapshots;
            frame.max_replay_us = frame.max_replay_us.max(activity.max_replay_us);
            frame.output_chunks += activity.chunks;
            frame.max_parse_us = frame.max_parse_us.max(activity.max_parse_us);
            if let Some(id) =
                self.sidebar
                    .take_answers(m, &mut s.outcomes, &mut s.spawned, self.selected)
                && s.sessions.iter().any(|session| session.id == id)
            {
                self.selected = Some((m, id));
                started_task = true;
            }
            if let Some(id) = s.spawned.take() {
                s.last_error = None;
                self.selected = Some((m, id));
            }
            self.feed.take_answers(m, &mut s.outcomes);
            // After the "+ Shell" answer, which clears the machine's error.
            saved_project |= self
                .projects
                .take_answers(m, &mut s.outcomes, &mut s.last_error);
        }
        if started_task || saved_project {
            // The form that had the keyboard is gone: keys go to the session.
            terminal::focus(ctx);
        }
    }

    /// Sends a session menu's change; a failure shows at its machine.
    fn session_action(&mut self, change: SessionAction) {
        let Some(client) = &self.client else { return };
        let SessionAction::Rename { machine, id, name } = change;
        let request = client.set_task(machine, id, &name);
        self.projects
            .track(machine, request, "Couldn't rename the session".into());
    }

    /// The project form and the Remove question, over the window; sends what they ask for.
    /// The form waits for its answers (`take_answers`); a removal's failures show at the
    /// machine.
    fn project_dialogs(&mut self, ctx: &egui::Context, tree: &Tree, machines: &[MachineView]) {
        let Some(client) = &self.client else { return };
        if let Some(dialog) = &mut self.projects.factory
            && dialog.show(ctx, machines, client, &mut self.selected)
        {
            self.projects.factory = None;
            terminal::focus(ctx);
        }
        if let Some(form) = &mut self.projects.form {
            match project_form::show_form(ctx, form, machines) {
                Some(FormReply::Browse {
                    machine,
                    path,
                    after,
                }) => form.browse(client, machine, path, after),
                Some(FormReply::FinishBrowse(path)) => self.projects.finish_browsing(path),
                Some(FormReply::Save(ops, controllers)) => {
                    for op in ops {
                        form.pending.push(project_form::send(client, op));
                    }
                    // After the project's own changes: they go in order over each connection.
                    if let Some(section) = &mut form.controller {
                        for request in controllers {
                            section.pending.push(request.send(client));
                        }
                    }
                }
                Some(FormReply::RunSchedule {
                    machine,
                    project,
                    id,
                }) => {
                    let request = client.schedule_action(
                        machine,
                        Some(project),
                        vilicus_client::ScheduleAction::Run { id },
                    );
                    self.projects
                        .track(machine, request, "Couldn't run schedule".into());
                }
                Some(FormReply::SummaryNow { machine, project }) => {
                    let request = client.summary_now(machine, &project);
                    let what = format!("Couldn't ask {project} for its summary");
                    self.projects.track(machine, request, what);
                }
                Some(FormReply::Close) => {
                    self.projects.close_form();
                    terminal::focus(ctx);
                }
                None => {}
            }
        }
        if let Some(root) = &mut self.projects.root {
            match controller_form::show_root(ctx, root, machines) {
                Some(RootReply::RunSchedule { machine, id }) => {
                    let request = client.schedule_action(
                        machine,
                        None,
                        vilicus_client::ScheduleAction::Run { id },
                    );
                    self.projects
                        .track(machine, request, "Couldn't run schedule".into());
                }
                Some(RootReply::Save(requests)) => {
                    for request in requests {
                        root.pending.push(request.send(client));
                    }
                }
                Some(RootReply::Close) => {
                    // What it still waits for fails at its machine.
                    if let Some(root) = self.projects.root.take() {
                        for (m, request) in root.pending {
                            let what = "Couldn't save the root controller".to_owned();
                            self.projects.track(m, request, what);
                        }
                    }
                    terminal::focus(ctx);
                }
                None => {}
            }
        }
        if let Some(key) = &self.projects.remove {
            let node = tree.projects.iter().find(|p| p.key == *key);
            let answer = match node {
                Some(node) => project_form::show_remove(ctx, node, machines),
                // Gone meanwhile: removed or renamed elsewhere, or its machines went away.
                None => Some(false),
            };
            if let Some(confirmed) = answer {
                if confirmed && let Some(node) = node {
                    for (m, name) in project_form::remove_ops(node) {
                        let request = client.remove_project(m, &name);
                        let what = format!("Couldn't remove project {}", node.name);
                        self.projects.track(m, request, what);
                    }
                }
                self.projects.remove = None;
                terminal::focus(ctx);
            }
        }
    }

    /// Selects the session remembered from the last run once its machine lists it; gives up
    /// when the machine is connected, lists sessions and the remembered one isn't among them
    /// (or the machine is no longer configured).
    fn apply_restore(&mut self) {
        let Some(client) = &self.client else { return };
        let Some(saved) = &self.restore else { return };
        let Some(m) =
            (0..client.machine_count()).find(|&m| client.lock(m).config.name == saved.machine)
        else {
            self.restore = None;
            return;
        };
        let s = client.lock(m);
        if s.sessions.iter().any(|i| i.id == saved.id) {
            let id = saved.id;
            drop(s);
            self.selected = Some((m, id));
            self.restore = None;
        } else if matches!(s.conn, ConnState::Connected { .. }) && !s.sessions.is_empty() {
            drop(s);
            self.restore = None;
        }
    }

    /// Forgets the selection and a pending Close when their session is gone (closed
    /// elsewhere, helper restarted).
    fn drop_vanished(&mut self) {
        let Some(client) = &self.client else { return };
        let exists = |(m, id): (usize, Uuid)| {
            !self.pending_closes.contains_key(&id)
                && client.lock(m).sessions.iter().any(|s| s.id == id)
        };
        if self.selected.is_some_and(|sel| !exists(sel)) {
            self.selected = None;
        }
        if self.confirm_close.is_some_and(|sel| !exists(sel)) {
            self.confirm_close = None;
        }
    }

    /// How many entries wait for the user, from the client's state (each machine's feed, kept
    /// while offline, without what is older than 30 days).
    fn waiting_now(&self) -> usize {
        let Some(client) = &self.client else {
            return 0;
        };
        let now = feed_view::now_ms();
        let mut waiting = attention::WaitingEntries::default();
        for m in 0..client.machine_count() {
            let s = client.lock(m);
            waiting.include(
                s.feed
                    .iter()
                    .filter(|e| e.at.saturating_add(feed_view::KEEP_MS) >= now),
            );
        }
        waiting.count()
    }

    /// Shows the feed in the main pane (no session is shown meanwhile).
    fn show_feed_pane(&mut self) {
        self.sidebar.feed_selected = true;
        self.selected = None;
    }

    /// Sends what the user did in the feed pane. A reply about a session also lets that
    /// session's run of controller messages start again.
    fn feed_action(&mut self, ctx: &egui::Context, action: FeedAction, machines: &[MachineView]) {
        let Some(client) = &self.client else { return };
        match action {
            FeedAction::Reply {
                machine,
                id,
                text,
                session,
            } => {
                let request = client.reply_feed(machine, id, &text);
                self.feed.track(machine, request, id);
                if let Some((on, session)) = session
                    && let Some(m) = machine_of(machines, on, session)
                {
                    client.reset_carry_on(m, session);
                }
            }
            FeedAction::Dismiss { machine, id } => {
                let request = client.dismiss_feed(machine, id);
                let what = "Couldn't dismiss the entry".to_owned();
                self.projects.track(machine, request, what);
            }
            FeedAction::OpenSession { machine, id } => {
                if let Some(m) = machine_of(machines, machine, id) {
                    self.selected = Some((m, id));
                    self.sidebar.feed_selected = false;
                    terminal::focus(ctx);
                }
            }
            FeedAction::Copy(text) => ctx.copy_text(text),
            FeedAction::SetPaused { machine, paused } => {
                let request = client.set_paused(machine, paused);
                let what = match paused {
                    true => "Couldn't pause the controllers",
                    false => "Couldn't resume the controllers",
                };
                self.projects.track(machine, request, what.to_owned());
            }
        }
    }

    fn selection(&self, (m, id): (usize, Uuid)) -> Option<Selection> {
        let s = self.client.as_ref()?.lock(m);
        Some(Selection {
            performance_reports: s.supports_performance_reports(),
            machine: s.config.name.clone(),
            info: s.sessions.iter().find(|i| i.id == id).cloned(),
            offline: !matches!(s.conn, ConnState::Connected { .. }),
        })
    }

    /// The session that files can be dropped on now, or why there is none. `dialog`: one of
    /// `draw`'s own is open.
    fn drop_target(
        &self,
        ctx: &egui::Context,
        sel: Option<&Selection>,
        dialog: bool,
    ) -> Result<crate::uploads::Target, String> {
        let shown = self.selected.filter(|_| !self.sidebar.feed_selected);
        let (Some((m, id)), Some(sel), Some(client)) = (shown, sel, &self.client) else {
            return Err("Open a session to drop files on it".into());
        };
        if dialog
            || self.onboarding.is_some()
            || self.confirm_close.is_some()
            || self.projects.is_open()
            || self.performance.open
            || terminal::covered(ctx)
        {
            return Err("Close the open dialog or menu to drop files".into());
        }
        upload_target(client, m, id, sel)
    }

    /// Files dragged over the window, or dropped on it.
    fn file_drop(
        &mut self,
        ctx: &egui::Context,
        pane: egui::Rect,
        sel: Option<&Selection>,
        dialog: bool,
    ) {
        if !crate::uploads::dragging(ctx) {
            return;
        }
        let dropped = ctx.input(|i| !i.raw.dropped_files.is_empty());
        let _timing = dropped.then(|| ui_action("terminal.drop_files"));
        let target = self.drop_target(ctx, sel, dialog);
        let client = self.client.as_ref();
        self.uploads.drag(ctx, client, pane, target);
    }

    /// Views the selected session and stops viewing the previous one. A new session takes the
    /// pane's grid if nobody else views it. A window minimized for `minimized::KEEP_VIEWING`
    /// seconds views nothing; restored, it views the selection again like a new one.
    fn follow_selection(&mut self, pane: Option<(u16, u16)>) {
        let wanted = self.selected.filter(|_| self.may_view);
        if self.attached == wanted {
            return;
        }
        let Some(client) = &self.client else { return };
        if let Some((m, id)) = self.attached.take() {
            client.detach(m, id);
        }
        if let (Some((m, id)), Some((cols, rows))) = (wanted, pane) {
            client.attach(m, id, cols, rows);
            self.attached = Some((m, id));
        }
    }

    /// Resizes the shown session to the pane once local changes settle (utofit).
    fn auto_fit(&mut self, ctx: &egui::Context, sel: Option<&Selection>) {
        let (Some(pane), Some(client)) = (self.pane, &self.client) else {
            return;
        };
        let (focused, minimized, now) = ctx.input(|i| {
            (
                i.viewport().focused.unwrap_or(false),
                i.viewport().minimized.unwrap_or(false),
                i.time,
            )
        });
        let step = self.autofit.frame(&FitInput {
            now,
            grid: pane,
            selected: self.selected,
            focused,
            minimized,
            session_size: sel.and_then(|s| s.info.as_ref()).map(|i| (i.cols, i.rows)),
            resizable: sel.is_some_and(Selection::accepts_input),
        });
        match step {
            FitStep::Idle => {}
            FitStep::Wait(s) => ctx.request_repaint_after(Duration::from_secs_f64(s)),
            FitStep::Resize(cols, rows) => {
                if let Some((m, id)) = self.selected {
                    client.fit(m, id, cols, rows);
                }
            }
        }
    }

    /// Asks before closing; Stop (Remove for an exited session) closes it, Cancel, Esc or a
    /// click outside don't.
    fn close_dialog(&mut self, ctx: &egui::Context) {
        let Some((m, id)) = self.confirm_close else {
            return;
        };
        let Some(sel) = self.selection((m, id)) else {
            return;
        };
        let (name, machine) = (sel.name(), &sel.machine);
        let (question, confirm) = match sel.info.as_ref().map(|i| &i.status) {
            _ if sel.offline => (
                format!(
                    "Close {name} on {machine}? It will disappear here now. When this window reconnects, it will stop and remove the session if it still exists."
                ),
                "Close",
            ),
            // Nothing left to kill.
            Some(SessionStatus::Exited { .. }) => (
                format!("Remove {name} on {machine}? Its last screen will be gone."),
                "Remove",
            ),
            _ => (
                format!("Stop {name} on {machine}? The agent will be killed."),
                "Stop",
            ),
        };
        let resp = egui::Modal::new(egui::Id::unique("confirm-close")).show(ctx, |ui| {
            ui.set_max_width(380.0);
            ui.label(RichText::new(crate::privacy::text(ctx, &question)).size(14.0));
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                let confirmed = ui
                    .add(
                        Button::new(RichText::new(confirm).color(Color32::WHITE))
                            .fill(header::DANGER),
                    )
                    .clicked();
                let cancel = ui.button("Cancel").clicked();
                (confirmed, cancel)
            })
            .inner
        });
        let (confirmed, cancel) = resp.inner;
        if confirmed && let Some(client) = &self.client {
            self.pending_closes
                .insert(id, PendingClose::for_machine(&client.lock(m)));
            ctx.request_repaint();
        }
        if confirmed || cancel || resp.should_close() {
            self.confirm_close = None;
            terminal::focus(ctx);
        }
    }

    fn config_screen(&mut self, ui: &mut egui::Ui) {
        let mut reload = false;
        egui::CentralPanel::default().show(ui, |ui| {
            ui.add_space(40.0);
            ui.heading("Can't read the machine list");
            ui.add_space(8.0);
            if let Some(e) = &self.config_error {
                ui.colored_label(Color32::from_rgb(240, 100, 100), e);
            }
            ui.add_space(8.0);
            ui.label(format!("File: {}", config::machines_file().display()));
            ui.add_space(12.0);
            reload = ui.button("Reload").clicked();
            if ui.button("Performance").clicked() {
                self.performance.show();
            }
        });
        if reload {
            let ctx = ui.ctx().clone();
            self.load(&ctx);
        }
    }
}

/// On Windows both winit's has_focus and the event flag are cached. Missing an
/// activation message can leave both false even while Windows delivers keys.
#[cfg(windows)]
fn keyboard_focus(hwnd: std::num::NonZeroIsize, input: &egui::RawInput) -> bool {
    use windows_sys::Win32::UI::{
        Input::KeyboardAndMouse::{GetActiveWindow, GetFocus, IsWindowEnabled, SetFocus},
        WindowsAndMessaging::{GetForegroundWindow, IsIconic},
    };
    let window = hwnd.get() as windows_sys::Win32::Foundation::HWND;
    // SAFETY: this runs on the window thread while eframe owns the root HWND.
    // Never activate a background window or redirect focus from another control.
    unsafe {
        if GetForegroundWindow() != window || IsIconic(window) != 0 {
            return false;
        }
        let target = GetFocus();
        if target.is_null()
            && GetActiveWindow() == window
            && IsWindowEnabled(window) != 0
            && input.events.iter().any(|e| {
                matches!(
                    e,
                    egui::Event::PointerButton {
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        ..
                    }
                )
            })
        {
            SetFocus(window);
            return GetFocus() == window;
        }
        target == window
    }
}

/// Whether Insert is down, as of the last message this thread handled.
#[cfg(windows)]
fn insert_down() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_INSERT};
    // SAFETY: takes no pointers.
    unsafe { GetKeyState(i32::from(VK_INSERT)) < 0 }
}

/// Keep egui's keyboard gate and the viewport used for auto-fit in agreement.
fn sync_window_focus(input: &mut egui::RawInput, native: Option<bool>) {
    if let Some(focused) = native.or(input.viewport().focused) {
        input.focused = focused;
        if let Some(viewport) = input.viewports.get_mut(&input.viewport_id) {
            viewport.focused = Some(focused);
        }
    }
}

fn ui_action(name: &'static str) -> vilicus_helper::action_log::Action {
    vilicus_helper::action_log::Action::start(vilicus_protocol::ActionSource::Ui, name)
}

impl SidebarAction {
    fn log_name(&self) -> &'static str {
        match self {
            Self::Select(..) => "sidebar.select",
            Self::Close(..) => "sidebar.close",
            Self::SelectFeed => "sidebar.select_feed",
            Self::Shell { .. } => "sidebar.shell",
            Self::StartSession { .. } => "sidebar.start_session",
            Self::Reload => "sidebar.reload",
            Self::Performance => "sidebar.performance",
            Self::Restart => "sidebar.restart",
            Self::Project(ProjectAction::Open(..)) => "project.open",
            Self::Project(ProjectAction::Remove(..)) => "project.remove",
            Self::Session(SessionAction::Rename { .. }) => "session.rename",
            Self::Discover => "sidebar.discover",
            Self::AskToJoin(..) => "sidebar.ask_to_join",
            Self::ConfirmJoin => "sidebar.confirm_join",
            Self::CancelJoin => "sidebar.cancel_join",
            Self::Approve(..) => "sidebar.approve",
            Self::Deny(..) => "sidebar.deny",
            Self::Rename(..) => "sidebar.rename",
            Self::ResetNetwork => "sidebar.reset_network",
            Self::Controller(ControllerAction::Edit(..)) => "controller.edit",
            Self::Controller(ControllerAction::Factory { .. }) => "controller.automations",
            Self::Controller(ControllerAction::OpenScheduler(..)) => "controller.open_scheduler",
            Self::Controller(ControllerAction::SuggestAutomations { .. }) => {
                "controller.suggest_automations"
            }
            Self::Controller(ControllerAction::OpenRoot) => "controller.open_root",
            Self::Controller(ControllerAction::TurnOff(..)) => "controller.turn_off",
        }
    }
}

impl HeaderAction {
    fn log_name(&self) -> &'static str {
        match self {
            Self::Send(..) => "header.send",
            Self::Close => "header.close",
            Self::Drop(..) => "header.drop",
        }
    }
}

impl FeedAction {
    fn log_name(&self) -> &'static str {
        match self {
            Self::Reply { .. } => "feed.reply",
            Self::Dismiss { .. } => "feed.dismiss",
            Self::OpenSession { .. } => "feed.open_session",
            Self::Copy(..) => "feed.copy",
            Self::SetPaused { .. } => "feed.set_paused",
        }
    }
}

impl eframe::App for App {
    fn raw_input_hook(&mut self, ctx: &egui::Context, input: &mut egui::RawInput) {
        let now = self.clock.elapsed().as_secs_f64();
        self.idle.events(&input.events, now);
        if !input.hovered_files.is_empty() || !input.dropped_files.is_empty() {
            self.idle.used(now);
        }
        #[cfg(windows)]
        let native = self.hwnd.map(|hwnd| keyboard_focus(hwnd, input));
        #[cfg(not(windows))]
        let native = None;
        sync_window_focus(input, native);
        #[cfg(windows)]
        terminal::mark_insert_copies(&mut input.events, insert_down());
        terminal::before_frame(ctx);
        if ctx.memory(|m| m.top_modal_layer().is_none())
            && let Some(target) = self.history.keyboard(input, self.selected)
        {
            self.select_session(ctx, target);
        }
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        match &self.selection_to_save() {
            Some(sel) => eframe::set_value(storage, KEY_SELECTED, sel),
            None => storage.set_string(KEY_SELECTED, String::new()),
        }
        eframe::set_value(storage, KEY_FORMS, &self.forms_to_save());
        eframe::set_value(storage, KEY_PENDING_CLOSES, &self.pending_closes);
        save_sidebar(storage, &self.sidebar);
        #[cfg(windows)]
        let minimized = self.hwnd.is_some_and(|hwnd| {
            // SAFETY: a plain call on this process's own window.
            unsafe { windows_sys::Win32::UI::WindowsAndMessaging::IsIconic(hwnd.get() as _) != 0 }
        });
        // Elsewhere a minimized window keeps its size.
        #[cfg(not(windows))]
        let minimized = false;
        self.saved_place.save(storage, minimized);
    }

    /// Runs every tick, also while the window is hidden, so signals are handled here.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let start = Instant::now();
        self.finish_reopening(ctx);
        // The launcher can wait up to ten seconds. Never block the first frame or typing.
        if let Some(launcher) = self.launcher.take() {
            if launcher.is_finished() {
                if let Err(e) = launcher
                    .join()
                    .unwrap_or_else(|_| Err(std::io::Error::other("launcher stopped unexpectedly")))
                {
                    self.notes
                        .push(format!("Couldn't start the background part: {e}"));
                }
            } else {
                self.launcher = Some(launcher);
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        }
        #[cfg(windows)]
        if let Some(request) = self.tabs.as_ref().and_then(|tabs| tabs.request()) {
            use crate::switching::windows_tabs::Request;
            self.show.store(true, Ordering::SeqCst);
            self.idle.used(self.clock.elapsed().as_secs_f64());
            match request {
                Request::Switch(target) => self.select_session(ctx, target),
                Request::Close(target) => {
                    self.confirm_close.get_or_insert(target);
                }
            }
        }
        if self.show.load(Ordering::SeqCst) {
            // Someone opened Vilicus from the tray or the Start menu.
            self.idle.used(self.clock.elapsed().as_secs_f64());
        }
        apply_signals(ctx, &self.show, &self.quitting);
        if !self.pending_closes.is_empty()
            && let Some(client) = &self.client
        {
            for m in 0..client.machine_count() {
                let state = client.lock(m);
                self.pending_closes.retain(|&id, close| {
                    close.reconcile(id, &state, |connection| {
                        client.close_if_listed(m, id, connection)
                    })
                });
            }
        }
        if self.show_feed.swap(false, Ordering::SeqCst) {
            self.show_feed_pane();
        }
        // What waits for the user: the title, the taskbar icon and its flash. Here, not in `ui`:
        // `logic` runs every tick, also while the window is minimized or hidden, which is when
        // the badge and the flash matter. Only a change sends anything.
        let focused = ctx.input(|i| i.viewport().focused.unwrap_or(i.focused));
        for command in self.attention.commands(self.waiting_now(), focused) {
            ctx.send_viewport_cmd(command);
        }
        // A window minimized for a while stops viewing its session, so its output stops
        // flowing here. Here, not in `ui`: only `logic` runs while the window is minimized.
        // Every output chunk wakes the window, so this runs soon after the wait is over. On
        // this window's own clock: egui's `i.time` stands still in logic-only passes.
        let now = self.clock.elapsed().as_secs_f64();
        self.may_view = self.minimized.check(ctx, now);
        if !self.may_view
            && let (Some((m, id)), Some(client)) = (self.attached, &self.client)
        {
            client.detach(m, id);
            self.attached = None;
        }
        // A session's copy, here too: a copy that comes while the window is hidden is dropped
        // now, not put on the clipboard when the window shows again.
        if let (Some((m, id)), Some(client)) = (self.attached, &self.client) {
            let shown = self.selected == self.attached && !self.sidebar.feed_selected;
            let copy = session_copy(client.lock(m).screens.get_mut(&id), shown, focused);
            if let Some(text) = copy {
                let timing = ui_action("terminal.session_copy");
                ctx.copy_text(text);
                timing.finish("dispatched");
            }
        }
        self.uploads.poll(ctx, self.client.as_ref());
        self.restart_when_idle(ctx, now, focused);
        self.performance.record_logic(start.elapsed());
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.idle.drawn();
        let cpu_start = crate::performance::thread_cpu_us();
        let start = Instant::now();
        let mut frame = Counts {
            max_wake_us: self.performance.wake.take_delay(),
            ..Default::default()
        };
        self.performance.poll(self.client.as_ref());
        let mut pane = None;
        self.draw(ui, &mut frame, &mut pane);
        let client = self.client.as_ref();
        self.downloads.show(ui.ctx(), client, &mut self.uploads);
        self.path_copy.show(ui.ctx());
        if self.performance.open {
            let recipient = self.selected.and_then(|(m, id)| {
                let sel = self.selection((m, id))?;
                let claude = sel.info.as_ref()?.claude.as_ref()?;
                (sel.accepts_input()
                    && sel.performance_reports
                    && !matches!(
                        claude.state,
                        vilicus_client::ClaudeState::Ended | vilicus_client::ClaudeState::Unknown
                    )
                    && claude.role != vilicus_client::ClaudeRole::Unknown)
                    .then(|| (m, id, format!("{} · {}", sel.name(), sel.machine)))
            });
            self.performance
                .dialog(ui.ctx(), self.client.as_ref(), recipient);
        }
        let elapsed = start.elapsed();
        let focused = ui.input(|i| {
            i.viewport().focused.unwrap_or(i.focused) && !i.viewport().minimized.unwrap_or(false)
        });
        self.performance
            .record(frame, elapsed, focused, pane, cpu_start);
        // Local dialog and widget interactions can complete without sending a helper request.
        // WidgetInfo also contains editable text and labels. Only the role is safe to log.
        ui.ctx().output(|output| {
            for event in &output.events {
                use egui::output::OutputEvent::*;
                let kind = match event {
                    Clicked(_) => "click",
                    DoubleClicked(_) => "double_click",
                    TripleClicked(_) => "triple_click",
                    ValueChanged(_) => "change",
                    FocusGained(_) => "focus",
                    TextSelectionChanged(_) => "selection",
                };
                let name = format!("widget.{kind}.{:?}", event.widget_info().role);
                vilicus_helper::action_log::Action::measured(
                    vilicus_protocol::ActionSource::Ui,
                    &name,
                    elapsed,
                    "frame",
                );
            }
        });
    }
}

impl App {
    /// Closes the window; `main` starts `exe` after that (eframe saves the window's state first).
    fn restart_into(&self, ctx: &egui::Context, exe: PathBuf, reopen: Reopen) {
        *self.restart.lock().unwrap_or_else(|e| e.into_inner()) = Some((exe, reopen));
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    /// After a restart: puts the window where the old one was, once it's shown. In `logic`, as a
    /// covered window may draw no second frame.
    fn finish_reopening(&mut self, ctx: &egui::Context) {
        let Some(reopen) = self.reopening else { return };
        // eframe shows the window after the first frame.
        if ctx.cumulative_frame_nr() == 0 {
            ctx.request_repaint_after(Duration::from_millis(10));
            return;
        }
        self.reopening = None;
        #[cfg(windows)]
        if let Some(hwnd) = self.hwnd {
            place_behind_active_window(hwnd);
        }
        if reopen.minimized {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        }
    }

    /// With automatic updates on, restarts the window into the newer build this computer's
    /// background part runs: once nobody has used the window for a while and nothing in it would
    /// be lost. In `logic`, so a minimized window does it too.
    fn restart_when_idle(&mut self, ctx: &egui::Context, now: f64, focused: bool) {
        let Some(window) = &self.build else { return };
        // Only this computer's own machine (0) is asked, and cheaply: this runs on every tick.
        let newer = (self.client.as_ref())
            .filter(|client| client.machine_count() > 0)
            .and_then(|client| BuildId::parse(client.lock(0).helper.build.as_deref()?))
            .filter(|running| *running > window.id);
        let mut idle = std::mem::take(&mut self.idle);
        let in_use = || self.quitting.load(Ordering::SeqCst) || self.in_use(ctx).is_some();
        let next = idle.decide(newer.as_ref(), now, in_use, &config::helper_file());
        self.idle = idle;
        let again = match next {
            Next::Nothing => return,
            Next::Wait(again) => Some(again),
            Next::Ready => None,
        };
        let target = match (&again, &self.client) {
            (None, Some(client)) => {
                let machines = tree::machine_views(client, &computer_name());
                restart_target(self.build.as_ref(), &machines)
            }
            _ => None,
        };
        let (Some(exe), Some(build)) = (target, newer) else {
            // Without a target: the background part is away right now.
            let again = again.unwrap_or_else(|| self.idle.postpone(now));
            ctx.request_repaint_after(again);
            return;
        };
        self.idle.tried(build);
        if restart_checked(window, &exe) {
            let reopen = Reopen {
                background: !focused,
                minimized: ctx.input(|i| i.viewport().minimized.unwrap_or(false)),
                feed: self.sidebar.feed_selected,
            };
            self.restart_into(ctx, exe, reopen);
        }
    }

    /// What a restart now would lose or interrupt, if anything.
    fn in_use(&self, ctx: &egui::Context) -> Option<&'static str> {
        let reasons = [
            (self.onboarding.is_some(), "first-run setup"),
            (self.launcher.is_some(), "the background part starts"),
            (
                self.settings.open || self.performance.open || self.confirm_close.is_some(),
                "a dialog",
            ),
            (
                self.projects.is_open() || !self.projects.background.is_empty(),
                "a project change",
            ),
            (self.sidebar.has_draft(), "a sidebar form"),
            (self.feed.has_draft(), "a reply"),
            (
                self.downloads.is_open() || self.uploads.is_busy() || self.path_copy.is_busy(),
                "a file",
            ),
        ];
        let open = reasons.into_iter().find(|(holds, _)| *holds);
        if let Some(reason) = open.map(|(_, reason)| reason).or_else(|| held_open(ctx)) {
            return Some(reason);
        }
        let client = self.client.as_ref()?;
        for m in 0..client.machine_count() {
            let state = client.lock(m);
            if joining(state.join.as_ref()) || !state.join_requests.is_empty() {
                return Some("a computer joining");
            }
        }
        // The place in the history and the selection are the shown session's.
        let (m, id) = self.attached?;
        let scrolled = (client.lock(m).screens.get(&id)).is_some_and(|s| s.scroll() > 0);
        (scrolled || terminal::has_selection(ctx)).then_some("the terminal's text")
    }

    fn select_session(&mut self, ctx: &egui::Context, target: (usize, Uuid)) {
        self.selected = Some(target);
        self.sidebar.feed_selected = false;
        terminal::focus(ctx);
    }

    fn draw(
        &mut self,
        ui: &mut egui::Ui,
        frame: &mut Counts,
        pane_timing: &mut Option<vilicus_protocol::performance::PaneTiming>,
    ) {
        if self.client.is_none() {
            self.config_screen(ui);
            return;
        }
        self.take_answers(ui.ctx(), frame);
        self.sync_machines(ui.ctx());
        let Some(client) = self.client.as_ref() else {
            return;
        };
        // Copies, so no machine is locked while the sidebar and the dialogs draw.
        let mut machines = tree::machine_views(client, &computer_name());
        if !self.pending_closes.is_empty() {
            for machine in &mut machines {
                machine
                    .sessions
                    .retain(|s| !self.pending_closes.contains_key(&s.id));
            }
        }
        let recovery = machines
            .iter()
            .enumerate()
            .filter(|(_, m)| m.online)
            .find_map(|(i, m)| Some((i, m.name.clone(), client.lock(i).restore_offer.clone()?)));
        let web_status = crate::web_ui::Status::local(client);
        let tree = tree::build(&machines);
        // Nothing offers the feed once every machine is in and none has one.
        if self.sidebar.feed_selected
            && machines.iter().all(|m| m.online)
            && !machines.iter().any(|m| m.controllers_feature)
        {
            self.sidebar.feed_selected = false;
        }
        let restart = restart_target(self.build.as_ref(), &machines);
        // The feed row is the selected one while the feed shows, not a session.
        let shown = self.selected.filter(|_| !self.sidebar.feed_selected);
        let mut action = None;
        // Folding changes the pane's grid; `auto_fit` then resizes the session.
        let folded = self.sidebar.rail_folded;
        let names_were_hidden = self.sidebar.hide_project_names;
        sidebar::panel(folded, ui.available_width()).show(ui, |ui| {
            if vilicus_helper::onboarding_test::directory().is_none() {
                egui::Panel::bottom("settings")
                    .resizable(false)
                    .frame(Frame::new())
                    .show(ui, |ui| self.settings.launcher(ui, folded, &web_status));
            }
            action = if folded {
                sidebar::show_rail(ui, &tree, &machines, &mut self.sidebar, shown)
            } else {
                sidebar::show(
                    ui,
                    &tree,
                    &machines,
                    &mut self.sidebar,
                    shown,
                    &self.notes,
                    restart.is_some(),
                )
            };
        });
        // Also block terminal input on the frame that dismisses the modal.
        let settings_open = self.settings.open;
        if self.settings.show(
            ui.ctx(),
            &web_status,
            &mut self.sidebar.hide_project_names,
            self.build.as_ref(),
            restart.is_some(),
        ) {
            action = Some(SidebarAction::Restart);
        }
        if self.sidebar.hide_project_names != names_were_hidden
            && let Err(e) = vilicus_helper::config::set_project_names_hidden(
                &vilicus_helper::config::hidden_names_file(),
                self.sidebar.hide_project_names,
            )
        {
            self.notes.push(format!(
                "Couldn't save project name visibility for restarts and tray notifications: {e}"
            ));
        }
        // At the size the pane will show it, so the agent's first screen fits.
        let (cols, rows) = self.pane.unwrap_or(START_SIZE);
        let sidebar_timing = action.as_ref().map(|a| ui_action(a.log_name()));
        match action {
            Some(SidebarAction::Performance) => self.performance.show(),
            Some(SidebarAction::Select(m, id)) => {
                self.select_session(ui.ctx(), (m, id));
            }
            Some(SidebarAction::Close(m, id)) => self.confirm_close = Some((m, id)),
            Some(SidebarAction::SelectFeed) => self.show_feed_pane(),
            Some(SidebarAction::Shell {
                machine,
                command,
                cwd,
            }) => {
                if let Some(client) = &self.client {
                    client.spawn(machine, &command, cwd.as_deref(), cols, rows);
                }
            }
            Some(SidebarAction::StartSession {
                machine,
                project,
                name,
                launch,
                without_direnv,
                form,
            }) => {
                if let Some(client) = &self.client {
                    let new = NewSession {
                        project: &project,
                        task: &name,
                        cols,
                        rows,
                        without_direnv,
                    };
                    let request = match launch {
                        crate::sidebar::Launch::Claude(spawn) => {
                            client.spawn_claude(machine, new, spawn)
                        }
                        crate::sidebar::Launch::Codex(spawn) => {
                            client.spawn_codex(machine, new, spawn)
                        }
                        crate::sidebar::Launch::Command(command) => {
                            client.spawn_task(machine, new, &command)
                        }
                    };
                    // The form shows "Starting…" until `take_answers` finds the outcome.
                    self.sidebar.started(form, machine, request, self.selected);
                }
            }
            Some(SidebarAction::Restart) => {
                // `main` starts the target after the window has closed (eframe saves first).
                // A file that isn't the newer build it should be keeps this window open.
                if let (Some(exe), Some(window)) = (restart, self.build.as_ref())
                    && restart_checked(window, &exe)
                {
                    self.restart_into(ui.ctx(), exe, Reopen::default());
                }
            }
            Some(SidebarAction::Reload) => {
                let ctx = ui.ctx().clone();
                // The ids seen at the extras' addresses may be stale by now.
                self.machine_list.ids.clear();
                self.load(&ctx);
                if self.client.is_none() {
                    // The file has an error now: shown from the next frame on.
                    ctx.request_repaint();
                    return;
                }
            }
            Some(SidebarAction::Project(ProjectAction::Open(key))) => {
                self.projects
                    .open_with_controller(key.as_deref(), &tree, &machines, Tab::General);
            }
            Some(SidebarAction::Controller(ControllerAction::Edit(key))) => {
                self.projects
                    .open_with_controller(Some(&key), &tree, &machines, Tab::Controller);
            }
            Some(SidebarAction::Controller(ControllerAction::Factory { machine, project })) => {
                self.projects.factory = Some(crate::factory::Dialog::new(machine, project));
            }
            Some(SidebarAction::Controller(ControllerAction::OpenScheduler(Some(key)))) => {
                self.projects
                    .open_with_controller(Some(&key), &tree, &machines, Tab::Schedules);
            }
            Some(SidebarAction::Controller(ControllerAction::SuggestAutomations {
                machine,
                project,
            })) => {
                if let Some(client) = &self.client {
                    let request = client.project_automation(
                        machine,
                        &project,
                        vilicus_client::automation::AutomationAction::Suggest,
                    );
                    self.projects.track(
                        machine,
                        request,
                        format!("Couldn't request automation suggestions for {project}"),
                    );
                }
            }
            Some(SidebarAction::Controller(
                action @ (ControllerAction::OpenRoot | ControllerAction::OpenScheduler(None)),
            )) => {
                let root = self
                    .projects
                    .root
                    .get_or_insert_with(|| RootDialog::open(&machines));
                root.tab = match action {
                    ControllerAction::OpenScheduler(_) => Tab::Schedules,
                    _ => Tab::Controller,
                };
            }
            Some(SidebarAction::Controller(ControllerAction::TurnOff(request))) => {
                if let Some(client) = &self.client {
                    let project = match &request {
                        ControllerRequest::Set(_, settings) => settings.project.clone(),
                        ControllerRequest::TurnOffAway { project, .. } => project.clone(),
                    };
                    let what = match project {
                        Some(project) => format!("Couldn't turn off the controller of {project}"),
                        None => "Couldn't turn off the root controller".to_owned(),
                    };
                    let (machine, request) = request.send(client);
                    self.projects.track(machine, request, what);
                }
            }
            Some(SidebarAction::Project(ProjectAction::Remove(key))) => {
                self.projects.remove = Some(key);
            }
            Some(SidebarAction::Session(change)) => self.session_action(change),
            Some(SidebarAction::Discover) => {
                if let Some(client) = &self.client {
                    let request = client.discover(0);
                    let what = "Couldn't look for machines".to_owned();
                    self.projects.track(0, request, what);
                }
            }
            Some(SidebarAction::AskToJoin(address)) => {
                if let Some(client) = &self.client {
                    let request = client.ask_to_join(0, &address);
                    self.projects
                        .track(0, request, "Couldn't ask to join".to_owned());
                }
            }
            Some(SidebarAction::ConfirmJoin) => {
                if let Some(client) = &self.client {
                    client.confirm_join(0);
                }
            }
            Some(SidebarAction::CancelJoin) => {
                if let Some(client) = &self.client {
                    client.cancel_join(0);
                }
            }
            Some(SidebarAction::Approve(m, id)) => {
                if let Some(client) = &self.client {
                    let request = client.approve_join(m, id);
                    self.projects
                        .track(m, request, "Couldn't approve".to_owned());
                }
            }
            Some(SidebarAction::Deny(m, id)) => {
                if let Some(client) = &self.client {
                    let request = client.deny_join(m, id);
                    self.projects.track(m, request, "Couldn't deny".to_owned());
                }
            }
            Some(SidebarAction::Rename(m, id, name)) => {
                if let Some(client) = &self.client {
                    let request = client.rename_machine(m, id, &name);
                    let what = "Couldn't rename the machine".to_owned();
                    self.projects.track(m, request, what);
                }
            }
            Some(SidebarAction::ResetNetwork) => {
                if let Some(client) = &self.client {
                    let request = client.reset_network(0);
                    let what = "Couldn't reset the network".to_owned();
                    self.projects.track(0, request, what);
                }
            }
            None => {}
        }
        drop(sidebar_timing);
        if self.selected.is_some() {
            // The user chose (or a spawn did): the old memory no longer applies, and the feed
            // gives way.
            self.restore = None;
            self.sidebar.feed_selected = false;
        } else if !self.sidebar.feed_selected {
            self.apply_restore();
        }
        self.drop_vanished();

        let selection = self.selected.and_then(|sel| self.selection(sel));
        let mut header_action = None;
        if let Some(sel) = &selection {
            egui::Panel::top("header")
                .exact_size(theme::HEADER_HEIGHT)
                .resizable(false)
                .show_separator_line(false)
                .frame(
                    Frame::new()
                        .fill(color(theme::WINDOW_BG))
                        .inner_margin(Margin::symmetric(header::MARGIN, 0)),
                )
                .show(ui, |ui| {
                    let project = sel.info.as_ref().and_then(|i| {
                        let name = i.project.as_deref()?;
                        Some((name, i.name().unwrap_or_default()))
                    });
                    // The colour comes from the merged tree: a grey group has none.
                    let stripe = project.and_then(|(name, _)| {
                        let key = tree::key_of(name);
                        tree.projects.iter().find(|p| p.key == key)?.color
                    });
                    let title = header::header_title(ui.ctx(), project, &sel.machine, &sel.name());
                    header_action = header::show(
                        ui,
                        &title,
                        sel.info.as_ref(),
                        sel.offline,
                        stripe.map(color),
                        &sel.machine,
                    );
                });
        }

        let mut placeholder_pane = None;
        let mut feed_action = None;
        let feed_colors: HashMap<String, tree::Rgb> = tree
            .projects
            .iter()
            .filter_map(|p| Some((p.name.clone(), p.color?)))
            .collect();
        self.feed.offset_ms = feed_view::local_offset_ms();
        // Pause goes through this computer's machine, when it is connected and has controllers.
        let pause = machines
            .first()
            .filter(|v| v.online && v.controllers_feature)
            .map(|v| v.paused);
        let central = egui::CentralPanel::no_frame().show(ui, |ui| {
            match (self.selected, &self.client, &selection) {
                // The feed: no terminal is drawn, so no key reaches a session.
                _ if self.sidebar.feed_selected => {
                    let feeds: Vec<_> = machines
                        .iter()
                        .enumerate()
                        .map(|(m, v)| (m, v.name.clone(), v.feed.as_slice()))
                        .collect();
                    Frame::new().inner_margin(Margin::same(16)).show(ui, |ui| {
                        let now = feed_view::now_ms();
                        feed_action =
                            feed_view::show(ui, &mut self.feed, &feeds, &feed_colors, now, pause);
                    });
                    None
                }
                (Some((m, id)), Some(client), Some(sel)) => {
                    let start = Instant::now();
                    let mut s = client.lock(m);
                    frame.max_lock_us = frame.max_lock_us.max(start.elapsed().as_micros() as u64);
                    let start = Instant::now();
                    let action;
                    let file_action = if sel.offline {
                        Err("Reconnect to this machine to open files")
                    } else if m != 0 && s.config.key.is_none() {
                        Err("Join the machine network to download files")
                    } else if !s.supports(vilicus_protocol::FEATURE_FILE_DOWNLOADS) {
                        Err("Update this machine’s helper to open terminal files")
                    } else {
                        action = if m == 0 {
                            "Open on this computer".to_owned()
                        } else {
                            format!("Download and open from {}", sel.machine)
                        };
                        Ok(action.as_str())
                    };
                    let mut term = terminal::show(
                        ui,
                        egui::Id::unique((m, id)),
                        s.screens.get_mut(&id),
                        sel.offline,
                        file_action,
                    );
                    frame.max_pane_us = start.elapsed().as_micros() as u64;
                    term.timing.receiver_waiting = s.terminal_receiver_waiting();
                    *pane_timing = Some(term.timing);
                    frame.copies = u64::from(term.copied_selection);
                    Some(term)
                }
                _ => {
                    // The pane's grid once a session is selected and the header shows.
                    let mut area = ui.available_rect_before_wrap();
                    area.min.y += theme::HEADER_HEIGHT;
                    placeholder_pane = Some(terminal::grid(ui, area));
                    ui.centered_and_justified(|ui| {
                        ui.label(
                            RichText::new("Select a session or start a new one")
                                .color(color(theme::TEXT_DIM)),
                        );
                    });
                    None
                }
            }
        });
        self.file_drop(
            ui.ctx(),
            central.response.rect,
            selection.as_ref(),
            settings_open || recovery.is_some(),
        );
        let term = central.inner;
        if let Some(pane) = term.as_ref().map(|t| t.pane).or(placeholder_pane) {
            self.pane = Some(pane);
        }
        let previous = self.attached;
        self.follow_selection(term.as_ref().map(|t| t.pane));
        frame.session_attaches = u64::from(self.attached.is_some() && self.attached != previous);
        if let Some(action) = feed_action {
            let _timing = ui_action(action.log_name());
            let ctx = ui.ctx().clone();
            self.feed_action(&ctx, action, &machines);
        }

        if let (Some((m, id)), Some(sel), Some(term), Some(client)) =
            (self.selected, &selection, term, &self.client)
        {
            // Nothing reaches the session while a dialog, menu or popup is open.
            let typing = recovery.is_none()
                && self.onboarding.is_none()
                && sel.accepts_input()
                && self.confirm_close.is_none()
                && !self.projects.is_open()
                && !self.performance.open
                && !settings_open
                && !terminal::covered(ui.ctx());
            if let Some(path) = term.open_file
                && let Some(info) = &sel.info
            {
                let target = vilicus_client::download::FileTarget {
                    session: id,
                    path,
                    project: info.project.clone(),
                    task: info.task.clone(),
                    local: m == 0,
                };
                self.downloads.start(client, m, &sel.machine, target);
            }
            if let Some((path, at)) = term.copy_path
                && let Some(info) = &sel.info
            {
                let _timing = ui_action("terminal.copy_path");
                let lookup = client.find_path(m, id, path, info.cwd.clone(), m == 0);
                let machine = (m != 0).then(|| sel.machine.clone());
                self.path_copy.start(lookup, machine, at);
            }
            let mut input = if typing { term.input } else { Vec::new() };
            let mut takes_size = term.takes_size;
            let _timing = header_action.as_ref().map(|a| ui_action(a.log_name()));
            match header_action {
                Some(HeaderAction::Send(bytes)) => {
                    if typing {
                        input.extend(bytes);
                        takes_size = true;
                        if let Some(screen) = client.lock(m).screens.get_mut(&id) {
                            screen.set_scroll(0);
                        }
                        terminal::input_sent(ui.ctx());
                    }
                    terminal::focus(ui.ctx());
                }
                Some(HeaderAction::Close) => self.confirm_close = Some((m, id)),
                Some(HeaderAction::Drop(message)) => {
                    let request = client.drop_message(m, id, message);
                    let what = "Couldn't drop the queued message".to_owned();
                    self.projects.track(m, request, what);
                }
                None => {}
            }
            if !input.is_empty() {
                let _timing = ui_action("terminal.input");
                frame.input_batches = 1;
                frame.input_bytes = input.len() as u64;
                if takes_size {
                    client.input(m, id, input, term.pane);
                } else {
                    client.input_without_resize(m, id, input);
                }
            }
            if term.fit && !sel.offline {
                let _timing = ui_action("terminal.fit");
                client.fit(m, id, term.pane.0, term.pane.1);
                terminal::focus(ui.ctx());
            }
        }
        self.auto_fit(ui.ctx(), selection.as_ref());
        let ctx = ui.ctx().clone();
        self.project_dialogs(&ctx, &tree, &machines);
        self.close_dialog(&ctx);
        if recovery.is_none()
            && let (Some(onboarding), Some(client)) = (&mut self.onboarding, &self.client)
            && let Some(done) = onboarding.show(&ctx, client, &machines)
        {
            self.onboarding = None;
            if let crate::onboarding::Finished::Open(id) = done {
                self.selected = Some((0, id));
                self.sidebar.feed_selected = false;
                terminal::focus(&ctx);
            }
            ctx.request_repaint();
        }
        if let Some((m, machine, offer)) = recovery {
            let choice = egui::Modal::new(egui::Id::unique("restore-workspace"))
                .show(&ctx, |ui| {
                    ui.set_max_width(440.0);
                    ui.heading("Restore previous work?");
                    ui.label(crate::privacy::text(
                        &ctx,
                        &format!("Reopen these sessions on {machine}?"),
                    ));
                    egui::ScrollArea::vertical()
                        .max_height(220.0)
                        .show(ui, |ui| {
                            for label in &offer.sessions {
                                ui.label(crate::privacy::text(&ctx, label));
                            }
                        });
                    if let Some(error) = &offer.error {
                        ui.colored_label(header::DANGER, crate::privacy::text(&ctx, error));
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Restore").clicked() {
                            Some(true)
                        } else if ui.button("Discard saved sessions").clicked() {
                            Some(false)
                        } else {
                            None
                        }
                    })
                    .inner
                })
                .inner;
            if let (Some(restore), Some(client)) = (choice, &self.client) {
                let request = client.decide_restore(m, offer.id, restore);
                self.projects.track(m, request, "Workspace recovery".into());
            }
        }
        self.history.sync(self.selected, |(m, id)| {
            machines
                .get(m)
                .is_some_and(|machine| machine.sessions.iter().any(|s| s.id == id))
        });
        #[cfg(windows)]
        if let Some(tabs) = &mut self.tabs
            && tabs
                .sync(&ctx, &machines, self.selected, &self.history)
                .is_err()
        {
            // A shell that stops accepting tabs must not interfere with the terminal.
            self.tabs = None;
        }
    }
}

/// Takes what the session on `screen` asked to put on the clipboard (OSC 52; Claude Code copies
/// a mouse selection this way) and returns it only while this window shows that session and
/// has focus. Otherwise it is dropped, never kept for later: several windows, on several
/// computers, may show one session, and the copy belongs on the clipboard of the one in use.
fn session_copy(screen: Option<&mut Screen>, shown: bool, focused: bool) -> Option<String> {
    let text = screen?.take_copy()?;
    (shown && focused).then_some(text)
}

/// Segoe UI for the interface, Cascadia Mono NF for the terminal, and Segoe UI Symbol as a
/// fallback for the symbols Claude Code draws.
fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    fonts.font_data.insert(
        "cascadia-nf".into(),
        Arc::new(FontData::from_static(include_bytes!(
            "../../../assets/fonts/CascadiaMonoNF-Regular.ttf"
        ))),
    );
    fonts
        .families
        .entry(FontFamily::Monospace)
        .or_default()
        .insert(0, "cascadia-nf".into());
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
    let mut add = |name: &str, path: PathBuf, family: FontFamily, first: bool| {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert(name.into(), Arc::new(FontData::from_owned(bytes)));
            let list = fonts.families.entry(family).or_default();
            if first {
                list.insert(0, name.into())
            } else {
                list.push(name.into())
            }
        }
    };
    add(
        "segoe-ui",
        format!(r"{windir}\Fonts\segoeui.ttf").into(),
        FontFamily::Proportional,
        true,
    );
    if let Some(path) = std::env::var_os("VILICUS_TERMINAL_FONT") {
        add("terminal-custom", path.into(), FontFamily::Monospace, true);
    }
    add(
        "symbols",
        format!(r"{windir}\Fonts\seguisym.ttf").into(),
        FontFamily::Monospace,
        false,
    );
    add(
        "symbols-ui",
        format!(r"{windir}\Fonts\seguisym.ttf").into(),
        FontFamily::Proportional,
        false,
    );
    #[cfg(target_os = "macos")]
    {
        let apple_symbols = PathBuf::from("/System/Library/Fonts/Apple Symbols.ttf");
        add(
            "apple-symbols",
            apple_symbols.clone(),
            FontFamily::Monospace,
            false,
        );
        add(
            "apple-symbols-ui",
            apple_symbols,
            FontFamily::Proportional,
            false,
        );
    }
    ctx.set_fonts(fonts);
}

fn install_style(ctx: &egui::Context) {
    // The window frame (title bar and its buttons) follows the Windows light/dark setting.
    // Otherwise egui forces it dark, which Windows draws white-on-white in light mode.
    ctx.options_mut(|o| o.sync_window_theme = false);
    ctx.set_theme(egui::Theme::Dark);
    let mut v = egui::Visuals::dark();
    v.panel_fill = color(theme::WINDOW_BG);
    v.window_fill = color(theme::WINDOW_BG);
    v.override_text_color = Some(color(theme::TEXT));
    v.selection.bg_fill = color(theme::ACCENT);
    ctx.set_visuals(v);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_typing_follows_the_native_window_when_a_focus_event_is_missing() {
        let ctx = egui::Context::default();
        let mut screen = Screen::new(80, 24, 0);
        let mut frame = |event_focus: bool, window_focus: bool, text: &str| {
            let mut raw = egui::RawInput {
                focused: event_focus,
                ..Default::default()
            };
            raw.viewports.get_mut(&raw.viewport_id).unwrap().focused = Some(window_focus);
            if !text.is_empty() {
                raw.events.push(egui::Event::Text(text.to_owned()));
            }
            sync_window_focus(&mut raw, None);
            let mut input = Vec::new();
            ctx.run_ui(raw, |ui| {
                let pane = terminal::show(
                    ui,
                    egui::Id::unique("session"),
                    Some(&mut screen),
                    false,
                    Ok("Open"),
                );
                input.extend(pane.input);
            })
            .drop_without_applying_deltas();
            input
        };
        frame(false, true, "");
        assert_eq!(frame(false, true, "x"), b"x");
        assert!(frame(true, false, "y").is_empty());
    }

    #[test]
    fn stale_focus_on_launch_does_not_block_restored_sessions() {
        let ctx = egui::Context::default();
        let mut screens = [Screen::new(80, 24, 0), Screen::new(80, 24, 0)];
        let mut frame = |session: usize, cached: bool, native: bool, text: &str| {
            let mut raw = egui::RawInput {
                focused: cached,
                ..Default::default()
            };
            raw.viewports.get_mut(&raw.viewport_id).unwrap().focused = Some(cached);
            if !text.is_empty() {
                raw.events.push(egui::Event::Text(text.into()));
            }
            sync_window_focus(&mut raw, Some(native));
            assert_eq!(raw.viewport().focused, Some(native));
            let mut typed = Vec::new();
            ctx.run_ui(raw, |ui| {
                typed.extend(
                    terminal::show(
                        ui,
                        egui::Id::unique(session),
                        Some(&mut screens[session]),
                        false,
                        Ok("Open"),
                    )
                    .input,
                );
            })
            .drop_without_applying_deltas();
            typed
        };
        // The pane is restored before the OS gives the window the keyboard.
        frame(0, false, false, "");
        assert_eq!(frame(0, false, true, "a"), b"a");
        terminal::focus(&ctx);
        assert_eq!(frame(1, false, true, "b"), b"b");
        assert!(frame(1, true, false, "c").is_empty());
        assert_eq!(frame(1, false, true, "d"), b"d");
    }

    #[test]
    fn a_session_copy_reaches_the_clipboard_only_while_shown_and_focused() {
        let copy = |s: &mut Screen| s.process(b"\x1b]52;c;dmlsaWN1cw==\x07");
        let mut s = Screen::new(80, 24, 0);
        copy(&mut s);
        assert_eq!(
            session_copy(Some(&mut s), true, true).as_deref(),
            Some("vilicus")
        );
        // Not focused, or the feed shows instead: dropped, never put on the clipboard later.
        copy(&mut s);
        assert_eq!(session_copy(Some(&mut s), true, false), None);
        assert_eq!(session_copy(Some(&mut s), true, true), None);
        copy(&mut s);
        assert_eq!(session_copy(Some(&mut s), false, true), None);
        assert_eq!(session_copy(Some(&mut s), true, true), None);
        assert_eq!(session_copy(None, true, true), None);
    }

    #[test]
    fn a_session_that_cant_take_files_says_why() {
        let machine = |key| vilicus_client::MachineConfig {
            name: "Office".into(),
            address: "127.0.0.1:0".into(),
            key,
            ..Default::default()
        };
        let key = vilicus_client::NetworkKey::from_hex(&"ab".repeat(32)).unwrap();
        let machines = vec![machine(None), machine(None), machine(Some(key))];
        let client = Client::new(machines, Arc::new(|| {}));
        let id = Uuid::new_v4();
        let sel = |status, offline| Selection {
            performance_reports: false,
            machine: "Office".into(),
            info: Some(SessionInfo {
                id,
                status,
                started_at: 0,
                cols: 80,
                rows: 24,
                command: "shell".into(),
                cwd: String::new(),
                title: String::new(),
                project: Some("Atlas".into()),
                task: None,
                claude: None,
                codex: None,
                busy: None,
            }),
            offline,
        };
        let running = sel(SessionStatus::Running, false);
        let why = |m, sel: &Selection| upload_target(&client, m, id, sel).unwrap_err();
        assert_eq!(
            why(2, &sel(SessionStatus::Running, true)),
            "Office is offline"
        );
        let ended = sel(SessionStatus::Exited { code: 0 }, false);
        assert_eq!(why(0, &ended), "This session has ended");
        assert_eq!(why(1, &running), "Join the machine network to upload files");
        // A helper from before uploads doesn't announce them.
        assert_eq!(why(2, &running), "Update Vilicus on Office to upload files");
        let here = upload_target(&client, 0, id, &running).unwrap();
        assert!(here.local && here.place == "Atlas");
    }

    /// An in-memory `eframe::Storage`.
    #[derive(Default)]
    struct MemStorage(HashMap<String, String>);

    impl eframe::Storage for MemStorage {
        fn get_string(&self, key: &str) -> Option<String> {
            self.0.get(key).cloned()
        }
        fn set_string(&mut self, key: &str, value: String) {
            self.0.insert(key.to_owned(), value);
        }
        fn remove_string(&mut self, key: &str) {
            self.0.remove(key);
        }
        fn flush(&mut self) {}
    }

    #[test]
    fn offline_close_survives_restart_and_waits_for_its_machines_fresh_list() {
        let client = Client::new(
            vec![vilicus_client::MachineConfig {
                address: "127.0.0.1:0".into(),
                ..Default::default()
            }],
            Arc::new(|| {}),
        );
        let mut state = client.lock(0);
        let machine = Uuid::new_v4();
        let id = Uuid::new_v4();
        state.machine_id = Some(machine);
        let mut close = PendingClose::for_machine(&state);
        let mut sent = Vec::new();
        assert!(close.reconcile(id, &state, |c| sent.push(c)));

        let connection = Uuid::new_v4();
        state.session_list_connection = Some(connection);
        state.machine_id = Some(Uuid::new_v4());
        assert!(close.reconcile(id, &state, |c| sent.push(c)));
        assert!(sent.is_empty());

        state.machine_id = Some(machine);
        state.sessions.push(SessionInfo {
            id,
            status: SessionStatus::Running,
            started_at: 0,
            cols: 80,
            rows: 24,
            command: "shell".into(),
            cwd: String::new(),
            title: String::new(),
            project: None,
            task: None,
            claude: None,
            codex: None,
            busy: None,
        });
        for _ in 0..2 {
            assert!(close.reconcile(id, &state, |c| sent.push(c)));
        }
        assert_eq!(sent, [connection]);

        let mut storage = MemStorage::default();
        eframe::set_value(
            &mut storage,
            KEY_PENDING_CLOSES,
            &HashMap::from([(id, close)]),
        );
        let mut restored: HashMap<Uuid, PendingClose> =
            eframe::get_value(&storage, KEY_PENDING_CLOSES).unwrap();
        let close = restored.get_mut(&id).unwrap();
        let next = Uuid::new_v4();
        state.session_list_connection = Some(next);
        assert!(close.reconcile(id, &state, |c| sent.push(c)));
        state.sessions.clear();
        assert!(!close.reconcile(id, &state, |c| sent.push(c)));
        assert_eq!(sent, [connection, next]);
    }

    #[test]
    fn fold_state_round_trips_through_storage() {
        let mut storage = MemStorage::default();
        assert!(
            !load_sidebar(Some(&storage)).rail_folded,
            "unfolded at first"
        );
        assert!(!load_sidebar(None).rail_folded);
        assert!(!load_sidebar(Some(&storage)).computers_collapsed);

        let mut state = SidebarState {
            rail_folded: true,
            computers_collapsed: true,
            ..SidebarState::default()
        };
        state.collapsed.insert("acme".into());
        state.commands.insert("acme".into(), "codex".into());
        save_sidebar(&mut storage, &state);
        assert!(storage.0.contains_key("rail_folded"));

        let back = load_sidebar(Some(&storage));
        assert!(back.rail_folded);
        assert!(back.computers_collapsed);
        assert!(back.collapsed.contains("acme"));
        assert_eq!(back.commands.get("acme").map(String::as_str), Some("codex"));

        state.rail_folded = false;
        state.computers_collapsed = false;
        save_sidebar(&mut storage, &state);
        assert!(!load_sidebar(Some(&storage)).rail_folded);
        assert!(!load_sidebar(Some(&storage)).computers_collapsed);
    }

    #[cfg(windows)]
    fn build(id: &str) -> Build {
        Build {
            id: vilicus_build::BuildId::parse(id).unwrap(),
            published: true,
        }
    }

    #[cfg(windows)]
    fn view(local: bool, id: Option<&str>) -> MachineView {
        MachineView {
            name: "m".into(),
            online: true,
            folder_browser: true,
            projects_feature: true,
            controllers_feature: false,
            codex_sessions: false,
            scheduler: true,
            schedule_actions: true,
            direct_project_schedules: true,
            schedule_permissions: true,
            cron_schedules: true,
            automation_advice: true,
            remote_off: true,
            claims: Vec::new(),
            codex_controllers: false,
            controllers: Vec::new(),
            paused: false,
            feed: Vec::new(),
            projects: Vec::new(),
            sessions: Vec::new(),
            conn: ConnState::Connecting,
            last_error: None,
            build: id.map(build),
            update_note: None,
            local,
            exe: Some(r"C:\v\vilicus.exe".into()),
            via: None,
            net: Default::default(),
        }
    }

    #[test]
    fn what_egui_holds_keeps_the_window_open() {
        let ctx = egui::Context::default();
        let frame = |events: Vec<egui::Event>, modal: bool| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(400.0, 300.0),
                )),
                events,
                ..Default::default()
            };
            let mut text = egui::Rect::NOTHING;
            ctx.run_ui(input, |ui| {
                text = ui.label("some text to select").rect;
                if modal {
                    egui::Modal::new(egui::Id::unique("modal")).show(ui.ctx(), |ui| ui.label("?"));
                }
            })
            .drop_without_applying_deltas();
            text
        };
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(vec![], false);
        let text = frame(vec![], false);
        assert_eq!(held_open(&ctx), None);
        frame(vec![], true);
        assert_eq!(held_open(&ctx), Some("a menu"));
        frame(vec![], false);
        frame(vec![], false);
        assert_eq!(held_open(&ctx), None);
        // Text dragged over in the feed or a note stays selected once the button is up.
        let (from, to) = (text.left_center(), text.right_center());
        frame(vec![egui::Event::PointerMoved(from)], false);
        frame(vec![button(from, true)], false);
        assert_eq!(held_open(&ctx), Some("the mouse"));
        frame(vec![egui::Event::PointerMoved(to)], false);
        frame(vec![button(to, false)], false);
        assert_eq!(held_open(&ctx), Some("selected text"));
    }

    #[test]
    fn a_join_in_progress_keeps_the_window_open() {
        use vilicus_protocol::JoinProgress::*;
        let (code, to) = ("123456".to_owned(), "Office".to_owned());
        for (progress, expected) in [
            (Some(Connecting { to: to.clone() }), true),
            (
                Some(Code {
                    code: code.clone(),
                    to: to.clone(),
                }),
                true,
            ),
            (Some(Confirmed { code, to }), true),
            (Some(Joined { members: 2 }), false),
            (
                Some(Ended {
                    reason: "declined".into(),
                }),
                false,
            ),
            (None, false),
        ] {
            assert_eq!(joining(progress.as_ref()), expected, "{progress:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn restart_target_only_for_a_newer_local_build() {
        const OLD: &str = "20261125T100000Z-abc1234";
        const NEW: &str = "20261125T120000Z-def5678";
        let exe = Some(PathBuf::from(r"C:\v\vilicus.exe"));
        let (old, new) = (build(OLD), build(NEW));
        assert_eq!(
            restart_target(Some(&old), &[view(true, Some(NEW))]),
            exe,
            "a newer local build"
        );
        assert_eq!(
            restart_target(Some(&new), &[view(true, Some(OLD))]),
            None,
            "the window is newer"
        );
        assert_eq!(restart_target(Some(&new), &[view(true, Some(NEW))]), None);
        assert_eq!(
            restart_target(None, &[view(true, Some(NEW))]),
            None,
            "a development window never asks"
        );
        assert_eq!(restart_target(Some(&old), &[]), None, "no local machine");
        assert_eq!(
            restart_target(Some(&old), &[view(false, Some(NEW))]),
            None,
            "a newer build on another machine"
        );
        assert_eq!(restart_target(Some(&old), &[view(true, None)]), None);
    }

    #[cfg(windows)]
    #[test]
    fn restart_target_only_on_a_local_drive() {
        const OLD: &str = "20261125T100000Z-abc1234";
        const NEW: &str = "20261125T120000Z-def5678";
        let at = |exe: &str| MachineView {
            exe: Some(exe.into()),
            ..view(true, Some(NEW))
        };
        for exe in [
            r"\\server\share\vilicus.exe",
            r"\\?\UNC\server\share\vilicus.exe",
            r"vilicus.exe",
        ] {
            assert_eq!(restart_target(Some(&build(OLD)), &[at(exe)]), None, "{exe}");
        }
        assert_eq!(
            restart_target(Some(&build(OLD)), &[at(r"\\?\D:\v\vilicus.exe")]),
            Some(PathBuf::from(r"\\?\D:\v\vilicus.exe"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn restart_checks_the_files_stamp_first() {
        const OLD: &str = "20261125T100000Z-abc1234";
        const NEW: &str = "20261125T120000Z-def5678";
        const NEWEST: &str = "20261125T130000Z-0123456";
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, stamp: Option<&str>| {
            let path = dir.path().join(name);
            let mut bytes = b"MZ not really an exe ".to_vec();
            if let Some(stamp) = stamp {
                bytes.extend_from_slice(format!("VILICUS-STAMP-v1|{stamp}|END").as_bytes());
            }
            std::fs::write(&path, bytes).unwrap();
            path
        };
        let window = build(NEW);
        // The helper said it runs a newer build, but the file says otherwise.
        let cases = [
            (file("newer.exe", Some(&format!("{NEWEST}|1"))), true),
            (file("unpublished.exe", Some(&format!("{NEWEST}|0"))), true),
            (file("same.exe", Some(&format!("{NEW}|1"))), false),
            (file("older.exe", Some(&format!("{OLD}|1"))), false),
            (file("development.exe", Some("|0")), false),
            (file("plain.exe", None), false),
            (dir.path().join("missing.exe"), false),
            (dir.path().to_owned(), false),
        ];
        for (exe, ok) in cases {
            assert_eq!(restart_checked(&window, &exe), ok, "{}", exe.display());
        }
        // Never read: too large.
        let big = file("big.exe", Some(&format!("{NEWEST}|1")));
        std::fs::OpenOptions::new()
            .write(true)
            .open(&big)
            .unwrap()
            .set_len(vilicus_client::UPDATE_MAX_SIZE + 1)
            .unwrap();
        assert!(!restart_checked(&window, &big));
    }

    #[cfg(windows)]
    #[test]
    fn restart_never_starts_a_file_off_a_local_drive() {
        let window = build("20261125T100000Z-abc1234");
        for exe in [
            r"\\server\share\vilicus.exe",
            r"\\?\UNC\server\share\vilicus.exe",
            r"vilicus.exe",
        ] {
            assert!(!restart_checked(&window, Path::new(exe)), "{exe}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_fonts_layout_interface_and_agent_symbols() {
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let mut laid_out = false;
        ctx.run_ui(egui::RawInput::default(), |ui| {
            let galley = ui.painter().layout_no_wrap(
                "Vilicus ◐ ⚠ ✻ ⏺".to_owned(),
                egui::FontId::monospace(14.0),
                egui::Color32::WHITE,
            );
            laid_out = galley.size().x > 0.0 && galley.size().y > 0.0;
        })
        .drop_without_applying_deltas();
        assert!(laid_out);
    }

    #[test]
    fn show_and_quit_become_viewport_commands() {
        use egui::ViewportCommand as C;
        assert!(viewport_commands(false, false).is_empty());
        let shown = viewport_commands(true, false);
        assert!(matches!(
            shown.as_slice(),
            [C::Minimized(false), C::Visible(true), C::Focus]
        ));
        let quit = viewport_commands(false, true);
        assert!(matches!(quit.as_slice(), [C::Close]));
    }

    fn commands_of(show: &AtomicBool, quitting: &AtomicBool) -> Vec<egui::ViewportCommand> {
        let ctx = egui::Context::default();
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            apply_signals(ui.ctx(), show, quitting);
        });
        let commands = out
            .viewport_output
            .remove(&egui::ViewportId::ROOT)
            .map(|v| v.commands)
            .unwrap_or_default();
        out.drop_without_applying_deltas();
        // egui adds commands of its own; only the ones the signals cause matter here.
        commands
            .into_iter()
            .filter(|c| {
                matches!(
                    c,
                    egui::ViewportCommand::Close
                        | egui::ViewportCommand::Minimized(_)
                        | egui::ViewportCommand::Visible(_)
                        | egui::ViewportCommand::Focus
                )
            })
            .collect()
    }

    #[test]
    fn each_signal_sets_its_own_flag() {
        let flags = || {
            (
                AtomicBool::new(false),
                AtomicBool::new(false),
                AtomicBool::new(false),
            )
        };
        let set = |f: &AtomicBool| f.load(Ordering::SeqCst);
        // The tray's notification click asks for the feed (the window comes up by itself).
        let (show, feed, quit) = flags();
        assert!(note_signal(Signal::ShowFeed, &show, &feed, &quit));
        assert!(set(&feed) && !set(&show) && !set(&quit));
        let (show, feed, quit) = flags();
        assert!(note_signal(Signal::ShowWindow, &show, &feed, &quit));
        assert!(set(&show) && !set(&feed) && !set(&quit));
        // A quit is the last signal waited for.
        let (show, feed, quit) = flags();
        assert!(!note_signal(Signal::Quit, &show, &feed, &quit));
        assert!(set(&quit) && !set(&show) && !set(&feed));
        // The background part's own signals set nothing.
        let (show, feed, quit) = flags();
        for signal in [Signal::WindowClosed, Signal::Up] {
            assert!(note_signal(signal, &show, &feed, &quit));
        }
        assert!(!set(&show) && !set(&feed) && !set(&quit));
    }

    #[test]
    fn a_quit_flag_makes_logic_close_the_window() {
        let (show, quitting) = (AtomicBool::new(false), AtomicBool::new(true));
        let commands = commands_of(&show, &quitting);
        assert!(matches!(
            commands.as_slice(),
            [egui::ViewportCommand::Close]
        ));
        assert!(
            quitting.load(Ordering::SeqCst),
            "main reads it after the window closed"
        );
    }

    #[test]
    fn a_show_flag_brings_the_window_forward_once() {
        use egui::ViewportCommand as C;
        let (show, quitting) = (AtomicBool::new(true), AtomicBool::new(false));
        let commands = commands_of(&show, &quitting);
        assert!(matches!(
            commands.as_slice(),
            [C::Minimized(false), C::Visible(true), C::Focus]
        ));
        assert!(!show.load(Ordering::SeqCst), "consumed");
    }

    #[test]
    fn the_title_bar_keeps_the_system_theme() {
        let ctx = egui::Context::default();
        install_style(&ctx);
        let mut out = ctx.run_ui(egui::RawInput::default(), |_| {});
        let commands = out
            .viewport_output
            .remove(&egui::ViewportId::ROOT)
            .map(|v| v.commands)
            .unwrap_or_default();
        out.drop_without_applying_deltas();
        // The app is dark inside; the window frame (title bar, buttons) is left to Windows.
        assert!(
            !commands
                .iter()
                .any(|c| matches!(c, egui::ViewportCommand::SetTheme(_))),
            "{commands:?}"
        );
        assert_eq!(ctx.theme(), egui::Theme::Dark);
    }
}
