//! The left panel: the project → task → session tree with the "+" (new task) and
//! "+ Session" form, "+ Project", each project's "⋯" (Edit, Remove) and each project session's
//! menu ("Rename task…", "Move to task…"), then the machines section with "+ Shell". It draws
//! from copies (`Tree`, `MachineView`) and never takes the client's lock; what the user asks
//! for comes back as a `SidebarAction`. The project form and its logic live in
//! `project_form`.

mod toolbar;

use std::collections::{BTreeSet, HashMap};
use toolbar::Icon;

use eframe::egui::{
    self, Align, Align2, Button, Color32, ComboBox, CursorIcon, FontId, Frame, Id, Label, Layout,
    Margin, Rect, RichText, Sense, Stroke, TextEdit, Ui, pos2,
    text::{LayoutJob, TextFormat, TextWrapping},
    vec2,
};
use vilicus_client::{
    ClaudeSpawn, CodexSpawn, ConnState, DesktopState, Outcome, RequestId, SessionInfo,
    SessionStatus, Uuid,
};

use crate::{
    attention,
    controller_form::{self, ControllerAction, ControllerForm, ControllerRequest},
    header::DANGER,
    privacy,
    project_form::{self, LabelEdit, LabelReply, ProjectAction, SessionAction},
    theme::{self, color},
    tree::{self, MachineView, ProjectNode, SessionRef, TaskNode, Tree},
};

/// The command a project's form proposes until another one is started there.
const DEFAULT_COMMAND: &str = "claude";
/// The hint of a group whose project no connected machine defines.
const NOT_SET_UP: &str = "not set up on any connected machine";
/// Errors under a form or a machine.
pub const ERROR: Color32 = Color32::from_rgb(240, 100, 100);
/// Left offsets of task rows and session rows inside a project.
const TASK_INDENT: f32 = 14.0;
const SESSION_INDENT: f32 = 26.0;

/// The "+ Shell" form of one machine: a plain session (no project, no direnv).
pub struct ShellForm {
    pub open: bool,
    pub command: String,
    pub cwd: String,
}

impl Default for ShellForm {
    fn default() -> Self {
        ShellForm {
            open: false,
            command: DEFAULT_COMMAND.into(),
            cwd: String::new(),
        }
    }
}

/// Which "+ Task" or "+ Session" form is open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FormId {
    /// "+ Task" of a project (its key).
    NewTask(String),
    /// "+ Session" of a project's task (project key, task name).
    NewSession(String, String),
}

impl FormId {
    pub fn project_key(&self) -> &str {
        match self {
            FormId::NewTask(key) | FormId::NewSession(key, _) => key,
        }
    }
}

/// The one task form ("+ Task" or "+ Session") of the sidebar.
/// What the task form starts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TaskKind {
    /// A Claude session, started by the background part with Vilicus's hooks.
    #[default]
    Claude,
    Codex,
    /// Any command.
    Command,
}

/// Older helpers use the command form by default. Keep an explicit Codex selection so the
/// user can choose another machine or launch option if the capability disappears.
pub fn effective_kind(form: &TaskForm, machines: &[MachineView]) -> TaskKind {
    if form.kind == TaskKind::Codex
        || machines
            .get(form.machine)
            .is_some_and(|v| v.controllers_feature)
    {
        form.kind
    } else {
        TaskKind::Command
    }
}

#[derive(Debug)]
pub struct TaskForm {
    pub open: Option<FormId>,
    /// The task's name; fixed for "+ Session".
    pub task: String,
    /// The machine the session starts on.
    pub machine: usize,
    /// The selected launch option. A stale Codex selection requires a new choice.
    pub kind: TaskKind,
    /// Claude: start with `--dangerously-skip-permissions`.
    pub skip_permissions: bool,
    /// Codex: start with `--dangerously-bypass-approvals-and-sandbox` (on by default, like
    /// Claude's); kept apart because it also turns the sandbox off.
    pub codex_skip_permissions: bool,
    /// The first prompt for a managed session.
    pub prompt: String,
    /// Additional arguments for the chosen CLI.
    pub args: String,
    pub command: String,
    /// The request the form waits for (machine, id); it shows "Starting…" meanwhile.
    pub pending: Option<(usize, RequestId)>,
    /// The selected session when Start was pressed (see [`select_started`]).
    pub selection: Option<(usize, Uuid)>,
    /// Why the last Start failed: the helper's answer or the form's own check.
    pub error: Option<String>,
    /// The project's name when the form opened, shown if the project leaves the tree.
    pub project: String,
}

impl Default for TaskForm {
    fn default() -> Self {
        TaskForm {
            open: None,
            task: String::new(),
            machine: 0,
            command: String::new(),
            kind: TaskKind::Claude,
            skip_permissions: true,
            codex_skip_permissions: true,
            prompt: String::new(),
            args: String::new(),
            pending: None,
            selection: None,
            error: None,
            project: String::new(),
        }
    }
}

#[derive(Debug)]
pub enum SidebarAction {
    Select(usize, Uuid),
    Close(usize, Uuid),
    /// The "Feed" row: show the feed pane.
    SelectFeed,
    /// "+ Shell": a plain session, no project and no direnv.
    Shell {
        machine: usize,
        command: String,
        cwd: Option<String>,
    },
    /// Start in a task form: a session of `task` in `project` (that machine's own name for
    /// it). The app sends it and tells the sidebar the request (`SidebarState::started`).
    StartTask {
        machine: usize,
        project: String,
        task: String,
        launch: TaskLaunch,
        form: FormId,
    },
    /// Read `machines.toml` again and reconnect.
    Reload,
    Performance,
    /// "Restart" in the "Vilicus was updated" note: close this window and open the new build.
    Restart,
    /// "+ Project", or a project's "⋯" → Edit / Remove.
    Project(ProjectAction),
    /// From a project session's menu: rename its task, or move it to another task.
    Session(SessionAction),
    /// Find machines: look for machines on the local network (this computer's own helper).
    Discover,
    /// Ask the machine at this address to let this computer join its network.
    AskToJoin(String),
    /// The codes match: join once a member approves.
    ConfirmJoin,
    /// Give up the request to join.
    CancelJoin,
    /// Machine `.0` shows join request `.1`: let it in.
    Approve(usize, Uuid),
    /// Machine `.0` shows join request `.1`: turn it down.
    Deny(usize, Uuid),
    /// Rename the member (machine, its id, the new name).
    Rename(usize, Uuid, String),
    /// Reset network… was confirmed: this computer leaves for a network of one.
    ResetNetwork,
    /// From the root row or a controller row's menu.
    Controller(ControllerAction),
}

#[derive(Debug)]
pub enum TaskLaunch {
    Command(String),
    Claude(ClaudeSpawn),
    Codex(CodexSpawn),
}

/// What the sidebar keeps between frames.
#[derive(Default)]
pub struct SidebarState {
    pub hide_project_names: bool,
    pub task_form: TaskForm,
    /// One "+ Shell" form per machine, in `machines.toml` order.
    pub shell_forms: Vec<ShellForm>,
    /// Keys of the folded projects (and grey groups).
    pub collapsed: BTreeSet<String>,
    /// The command last started per project key.
    pub commands: HashMap<String, String>,
    /// Requests of task forms closed while they waited: their answers are still taken (and
    /// dropped), so nothing piles up in the client.
    pub abandoned: Vec<(usize, RequestId)>,
    /// The open "Rename task…" or "New task…" field of the session menu.
    pub label_edit: Option<LabelEdit>,
    /// The panel is folded to the rail (kept per computer).
    pub rail_folded: bool,
    /// Only the Computers header is shown at the bottom of the expanded sidebar.
    pub computers_collapsed: bool,
    /// The "Join by address" field.
    pub join_address: String,
    /// The open Rename form.
    pub rename: Option<RenameForm>,
    /// Reset network… waits for its answer.
    pub confirm_reset: bool,
    /// The feed is the shown pane (the app sets it): its row is selected.
    pub feed_selected: bool,
}

impl SidebarState {
    /// Opens the task form as `id` for `project` (its name), with `task` filled in and
    /// `machine` chosen, closing the form open before.
    pub fn open_task_form(&mut self, id: FormId, project: &str, task: &str, machine: usize) {
        self.close_task_form();
        let command = self
            .commands
            .get(id.project_key())
            .cloned()
            .unwrap_or_else(|| DEFAULT_COMMAND.to_owned());
        self.task_form = TaskForm {
            open: Some(id),
            task: task.to_owned(),
            machine,
            command,
            skip_permissions: true,
            codex_skip_permissions: true,
            kind: TaskKind::Claude,
            prompt: String::new(),
            args: String::new(),
            pending: None,
            selection: None,
            error: None,
            project: project.to_owned(),
        };
    }

    /// Closes the task form. A request it still waits for goes to `abandoned`: its answer is
    /// taken all the same, and the session it may start is not selected.
    pub fn close_task_form(&mut self) {
        if let Some(request) = self.task_form.pending.take() {
            self.abandoned.push(request);
        }
        self.task_form = TaskForm::default();
    }

    /// The app sent `form`'s Start to `machine` as `request`, while `selection` was the
    /// selected session. The form waits for the answer; if that form is no longer the open
    /// one, the answer is dropped when it comes.
    pub fn started(
        &mut self,
        form: FormId,
        machine: usize,
        request: RequestId,
        selection: Option<(usize, Uuid)>,
    ) {
        let f = &mut self.task_form;
        if f.open.as_ref() == Some(&form) && f.pending.is_none() {
            f.pending = Some((machine, request));
            f.selection = selection;
            f.error = None;
        } else {
            self.abandoned.push((machine, request));
        }
    }

    /// Takes machine `m`'s answers to this sidebar's requests out of its `outcomes`, each
    /// `Spawned` with the machine's `spawned` notice of the same session, so that notice
    /// doesn't select it again later. `Spawned` closes the waiting form and returns the
    /// session to select, unless the user selected another session since Start (`selected`
    /// is the selection now; see [`select_started`]); `Failed` keeps the form open with the
    /// message. Answers to forms closed meanwhile are dropped.
    pub fn take_answers(
        &mut self,
        m: usize,
        outcomes: &mut HashMap<RequestId, Outcome>,
        spawned: &mut Option<Uuid>,
        selected: Option<(usize, Uuid)>,
    ) -> Option<Uuid> {
        let mut take = |request: RequestId| {
            let outcome = outcomes.remove(&request);
            if let Some(Outcome::Spawned(id)) = outcome
                && *spawned == Some(id)
            {
                *spawned = None;
            }
            outcome
        };
        self.abandoned
            .retain(|&(machine, request)| machine != m || take(request).is_none());
        let (machine, request) = self.task_form.pending?;
        if machine != m {
            return None;
        }
        let outcome = take(request)?;
        self.task_form.pending = None;
        match outcome {
            Outcome::Spawned(id) => {
                let then = std::mem::take(&mut self.task_form).selection;
                select_started(selected, then).then_some(id)
            }
            Outcome::Failed(message) => {
                self.task_form.error = Some(message);
                None
            }
            // Not an answer to a spawn.
            Outcome::Done
            | Outcome::FolderMissing(_)
            | Outcome::Turns(_)
            | Outcome::Diagnostics(_)
            | Outcome::Folders(_)
            | Outcome::MachineLogs(_)
            | Outcome::AutomationContext(_) => None,
        }
    }

    /// Forgets the task form, the session menu's field and every request: the client they
    /// went to is gone, and the machines may be numbered differently (Reload).
    pub fn forget_requests(&mut self) {
        self.task_form = TaskForm::default();
        self.abandoned.clear();
        self.label_edit = None;
        self.rename = None;
        self.confirm_reset = false;
    }
}

/// The Rename form of a machine (a member of the network).
#[derive(Debug)]
pub struct RenameForm {
    pub machine: usize,
    /// The member's id in the network.
    pub id: Uuid,
    pub text: String,
    pub error: Option<String>,
    focus: bool,
}

impl RenameForm {
    fn new(machine: usize, id: Uuid, name: &str) -> RenameForm {
        RenameForm {
            machine,
            id,
            text: name.to_owned(),
            error: None,
            focus: true,
        }
    }
}

/// Whether a session the task form started is selected when it is answered: only while the
/// selection (`now`) is still the one when Start was pressed (`at_start`), or there is none,
/// so a late answer never takes the view away from a session the user chose meanwhile.
pub fn select_started(now: Option<(usize, Uuid)>, at_start: Option<(usize, Uuid)>) -> bool {
    now.is_none() || now == at_start
}

/// The machines a project's sessions can start on: those defining it with a folder that are
/// connected and know projects, in machine order.
pub fn task_machines(project: &ProjectNode, machines: &[MachineView]) -> Vec<usize> {
    project
        .defined_on
        .iter()
        .filter(|(m, info)| {
            !info.folder.trim().is_empty()
                && machines
                    .get(*m)
                    .is_some_and(|v| v.online && v.projects_feature)
        })
        .map(|(m, _)| *m)
        .collect()
}

/// The machine of a task's most recently started session: where "+ Session" starts.
pub fn default_machine(task: &TaskNode) -> usize {
    task.sessions
        .iter()
        .max_by_key(|s| (s.info.started_at, s.info.id))
        .map_or(0, |s| s.machine)
}

/// What a task started without a name is called.
const DEFAULT_TASK: &str = ".";

/// The task name Start uses: the one typed, trimmed, else [`DEFAULT_TASK`].
fn task_name(form: &TaskForm) -> &str {
    match form.task.trim() {
        "" => DEFAULT_TASK,
        name => name,
    }
}

/// The task name (`task_name`) has at most 40 characters, and the machine is one of `choices`.
pub fn check_task_form(form: &TaskForm, choices: &[usize]) -> Result<(), String> {
    project_form::check_name("task", task_name(form))?;
    if choices.is_empty() {
        return Err(format!("This project is {NOT_SET_UP}"));
    }
    if !choices.contains(&form.machine) {
        return Err("Choose a machine".into());
    }
    Ok(())
}

/// What a session is called in the list: its title, unless the shell set it to its own exe
/// path (or nothing), else its command, else "shell".
pub fn display_name(s: &SessionInfo) -> String {
    let title = s.title.trim();
    if !title.is_empty() && !title.to_ascii_lowercase().ends_with(".exe") {
        title.to_owned()
    } else if s.codex.is_some() {
        "Codex".into()
    } else if !s.command.trim().is_empty() {
        s.command.trim().to_owned()
    } else {
        "shell".to_owned()
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_owned()
    } else {
        format!("{}…", s.chars().take(max - 1).collect::<String>())
    }
}

/// The warning a connected machine shows when its desktop can't be seen by agents.
fn desktop_warning(desktop: &DesktopState) -> Option<&'static str> {
    match desktop {
        DesktopState::Locked => Some("Desktop locked — agents can't see the screen"),
        DesktopState::Disconnected => {
            Some("Remote desktop disconnected — agents can't see the screen")
        }
        _ => None,
    }
}

/// The hover text of a session's dot on the rail: "Acme › Login bug › title · Remote PC"
/// (`project` = its name and task), or "title · Remote PC" without a project.
pub fn rail_tooltip(
    ctx: &egui::Context,
    project: Option<(&str, &str)>,
    title: &str,
    machine: &str,
) -> String {
    let title = match project {
        Some(_) => crate::header::header_title(ctx, project, machine, title).into(),
        None => privacy::text(ctx, title),
    };
    if title.is_empty() {
        machine.to_owned()
    } else {
        format!("{title} · {machine}")
    }
}

/// One line per machine that is offline or has a desktop warning (the rail's ⚠ shows them on
/// hover); `None` when every machine is fine.
pub fn rail_warning(machines: &[MachineView]) -> Option<String> {
    let lines: Vec<String> = machines
        .iter()
        .filter_map(|v| match &v.conn {
            ConnState::Offline { reason } => Some(format!("{}: offline ({reason})", v.name)),
            ConnState::Connected { desktop, .. } => {
                desktop_warning(desktop).map(|w| format!("{}: {w}", v.name))
            }
            ConnState::Connecting => None,
        })
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// Height of a session's dot on the rail, and the colour bar's room at its left.
const RAIL_ROW: f32 = 22.0;
const RAIL_BAR: f32 = 4.0;

fn project_names_button(ui: &mut Ui, state: &mut SidebarState) {
    let icon = Icon::ProjectNames {
        hidden: state.hide_project_names,
    };
    if icon.button(ui).clicked() {
        state.hide_project_names = !state.hide_project_names;
    }
}

fn prepare_project_names(ui: &Ui, tree: &Tree, machines: &[MachineView], state: &SidebarState) {
    let groups = tree
        .projects
        .iter()
        .chain(&tree.unknown)
        .map(|p| p.name.as_str());
    let feeds = machines
        .iter()
        .flat_map(|m| &m.feed)
        .filter_map(|e| e.project.as_deref());
    let definitions = machines
        .iter()
        .flat_map(|m| &m.projects)
        .map(|p| p.name.as_str());
    privacy::sync(
        ui.ctx(),
        state.hide_project_names,
        groups
            .chain(feeds)
            .chain(definitions)
            .chain([state.task_form.project.as_str()]),
    );
}

/// Keep the folded rail's size separate from the user's expanded panel width.
pub fn panel(folded: bool, available_width: f32) -> egui::Panel {
    let panel = if folded {
        egui::Panel::left("sidebar rail")
            .exact_size(theme::RAIL_WIDTH)
            .resizable(false)
    } else {
        egui::Panel::left("expanded sidebar")
            .default_size(theme::SIDEBAR_WIDTH)
            .size_range(
                theme::SIDEBAR_MIN_WIDTH..=(available_width / 2.0).max(theme::SIDEBAR_MIN_WIDTH),
            )
    };
    panel.show_separator_line(false).frame(
        Frame::new()
            .fill(color(theme::SIDEBAR_BG))
            .inner_margin(Margin::same(if folded { 6 } else { 12 })),
    )
}

/// The folded panel: » at the top, then per project a colour bar with one status
/// dot per session (a click selects it, hovering shows `rail_tooltip`), then the other
/// sessions, and ⚠ at the bottom when `rail_warning` has something to say.
pub fn show_rail(
    ui: &mut Ui,
    tree: &Tree,
    machines: &[MachineView],
    state: &mut SidebarState,
    selected: Option<(usize, Uuid)>,
) -> Option<SidebarAction> {
    let mut action = None;
    ui.add_space(6.0);
    ui.vertical_centered(|ui| {
        if ui
            .add(Button::new("»").small())
            .on_hover_text("Unfold the panel")
            .clicked()
        {
            state.rail_folded = false;
        }
        project_names_button(ui, state);
        if Icon::Performance.button(ui).clicked() {
            action = Some(SidebarAction::Performance);
        }
    });
    prepare_project_names(ui, tree, machines, state);
    ui.add_space(8.0);
    if let Some(warning) = rail_warning(machines) {
        egui::Panel::bottom("rail warning")
            .resizable(false)
            .show_separator_line(false)
            .frame(Frame::new())
            .show(ui, |ui| {
                ui.add_space(4.0);
                ui.vertical_centered(|ui| {
                    ui.label(RichText::new("⚠").size(18.0).color(color(theme::WARNING)))
                        .on_hover_text(warning);
                });
            });
    }
    rail_feed(ui, machines, state, &mut action);
    egui::ScrollArea::vertical()
        .id_salt("rail")
        .auto_shrink([false; 2])
        .show(ui, |ui| {
            for p in tree.projects.iter().chain(&tree.unknown) {
                let sessions: Vec<(&TaskNode, &SessionRef)> = p
                    .tasks
                    .iter()
                    .flat_map(|t| t.sessions.iter().map(move |s| (t, s)))
                    .collect();
                if sessions.is_empty() {
                    continue;
                }
                let height = RAIL_ROW * sessions.len() as f32;
                let (rect, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
                // A grey bar for a group no machine defines.
                let bar = Rect::from_min_size(
                    rect.left_top() + vec2(0.0, 2.0),
                    vec2(RAIL_BAR, height - 4.0),
                );
                let bar_color = p.color.unwrap_or(theme::EXITED);
                ui.painter().rect_filled(bar, 2.0, color(bar_color));
                for (i, (t, s)) in sessions.into_iter().enumerate() {
                    let row = Rect::from_min_size(
                        rect.left_top() + vec2(RAIL_BAR + 2.0, RAIL_ROW * i as f32),
                        vec2(rect.width() - RAIL_BAR - 2.0, RAIL_ROW),
                    );
                    let project = Some((p.name.as_str(), t.name.as_str()));
                    rail_dot(ui, row, s, project, machines, selected, &mut action);
                }
                ui.add_space(8.0);
            }
            for s in &tree.other {
                let (row, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), RAIL_ROW), Sense::hover());
                let row = Rect::from_min_max(
                    row.left_top() + vec2(RAIL_BAR + 2.0, 0.0),
                    row.right_bottom(),
                );
                rail_dot(ui, row, s, None, machines, selected, &mut action);
            }
        });
    action
}

/// A session's status dot on the rail, centred in `row`; a click selects the session.
fn rail_dot(
    ui: &mut Ui,
    row: Rect,
    s: &SessionRef,
    project: Option<(&str, &str)>,
    machines: &[MachineView],
    selected: Option<(usize, Uuid)>,
    action: &mut Option<SidebarAction>,
) {
    let resp = ui
        .interact(
            row,
            ui.scope_id().with(("rail", s.machine, s.info.id)),
            Sense::click(),
        )
        .on_hover_cursor(CursorIcon::PointingHand);
    let centre = row.center();
    let p = ui.painter();
    if selected == Some((s.machine, s.info.id)) {
        p.rect_filled(row, theme::CORNER_RADIUS, color(theme::ITEM_SELECTED));
    } else if resp.hovered() {
        p.rect_filled(row, theme::CORNER_RADIUS, color(theme::ITEM_HOVER));
    }
    let dot = tree::session_dot(&s.info);
    paint_dot(p, centre, dot, 4.5);
    let machine = machines.get(s.machine).map_or("", |v| v.name.as_str());
    let title = rail_tooltip(ui.ctx(), project, &display_name(&s.info), machine);
    let resp = resp.on_hover_text(format!("{} — {title}", dot.label));
    session_click(&resp, s.machine, s.info.id, action);
}

fn session_click(
    resp: &egui::Response,
    machine: usize,
    id: Uuid,
    action: &mut Option<SidebarAction>,
) {
    if resp.clicked() {
        *action = Some(SidebarAction::Select(machine, id));
    } else if resp.middle_clicked() {
        *action = Some(SidebarAction::Close(machine, id));
    }
}

/// Draws the sidebar: title, notes, the tree (scrolling) and the machines (always in view at
/// the bottom).
pub fn show(
    ui: &mut Ui,
    tree: &Tree,
    machines: &[MachineView],
    state: &mut SidebarState,
    selected: Option<(usize, Uuid)>,
    notes: &[String],
    restart: bool,
) -> Option<SidebarAction> {
    let mut action = None;
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        ui.label(RichText::new("Vilicus").size(20.0).strong());
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui
                .add(Button::new("«").small())
                .on_hover_text("Fold the panel to a thin rail")
                .clicked()
            {
                state.rail_folded = true;
            }
            if Icon::Reload.button(ui).clicked() {
                action = Some(SidebarAction::Reload);
            }
            project_names_button(ui, state);
            if Icon::Performance.button(ui).clicked() {
                action = Some(SidebarAction::Performance);
            }
        });
    });
    prepare_project_names(ui, tree, machines, state);
    ui.add_space(8.0);
    for n in notes {
        note(ui, n, color(theme::WARNING), 0);
        ui.add_space(2.0);
    }
    if restart {
        ui.horizontal(|ui| {
            note(ui, "Vilicus was updated", color(theme::WARNING), 0);
            if ui
                .small_button("Restart")
                .on_hover_text("Close this window and open the updated Vilicus")
                .clicked()
            {
                action = Some(SidebarAction::Restart);
            }
        });
        ui.add_space(2.0);
    }
    ui.add_space(4.0);

    let room = ui.available_height();
    // Keep the header above the scroll area so the list can be folded at any scroll position.
    let measured = Id::unique("vilicus machines panel");
    let (above, previous_list): (f32, f32) = ui
        .data(|d| d.get_temp(measured))
        .unwrap_or((ui.spacing().interact_size.y + 4.0, room * 0.4));
    let list_height = if state.computers_collapsed {
        0.0
    } else {
        previous_list.min(room * 0.4)
    };
    egui::Panel::bottom("machines")
        .resizable(false)
        .show_separator_line(false)
        .frame(Frame::new())
        .exact_size(above + list_height)
        .show(ui, |ui| {
            let top = ui.max_rect().min.y;
            ui.add_space(4.0);
            let (caption, hint) = if state.computers_collapsed {
                ("▴  Computers", "Expand computer list")
            } else {
                ("▾  Computers", "Collapse computer list")
            };
            if ui
                .add(Button::new(caption).frame(false))
                .accessible_name(hint)
                .on_hover_text(hint)
                .clicked()
            {
                state.computers_collapsed = !state.computers_collapsed;
                ui.ctx().request_repaint();
            }
            let header_height = ui.cursor().top() - top;
            let list = if state.computers_collapsed {
                previous_list
            } else {
                egui::ScrollArea::vertical()
                    .id_salt("machines")
                    .max_height(room * 0.4)
                    .show(ui, |ui| {
                        machines_section(ui, machines, state, &mut action);
                        ui.add_space(2.0);
                        note(
                            ui,
                            &version_text(vilicus_build::current().as_ref()),
                            color(theme::TEXT_DIM),
                            0,
                        );
                    })
                    .content_size
                    .y
            };
            let now = (header_height, list);
            if now != (above, previous_list) {
                ui.data_mut(|d| d.insert_temp(measured, now));
                // The new height applies from the next frame.
                ui.ctx().request_repaint();
            }
        });
    egui::ScrollArea::vertical()
        .id_salt("tree")
        .auto_shrink([false; 2])
        .show(ui, |ui| {
            tree_section(ui, tree, machines, state, selected, &mut action);
        });
    reset_dialog(ui.ctx(), state, &mut action);
    action
}

/// The open `needs_you` count over every machine's feed, each entry once.
pub fn waiting(machines: &[MachineView]) -> usize {
    let mut waiting = attention::WaitingEntries::default();
    for machine in machines {
        waiting.include(&machine.feed);
    }
    waiting.count()
}

/// The "Feed (n)" row at the top of the list: only when some machine's helper has a feed.
/// Selected like a session; a click asks to show the feed.
fn feed_row(
    ui: &mut Ui,
    machines: &[MachineView],
    state: &SidebarState,
    action: &mut Option<SidebarAction>,
) {
    if !machines.iter().any(|m| m.controllers_feature) {
        return;
    }
    let n = waiting(machines);
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::hover());
    let resp = ui
        .interact(rect, ui.scope_id().with("feed row"), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    let p = ui.painter();
    if state.feed_selected {
        p.rect_filled(rect, theme::CORNER_RADIUS, color(theme::ITEM_SELECTED));
        let bar = Rect::from_min_size(
            rect.left_top() + vec2(0.0, 7.0),
            vec2(3.0, rect.height() - 14.0),
        );
        p.rect_filled(bar, 2.0, color(theme::ACCENT));
    } else if resp.hovered() {
        p.rect_filled(rect, theme::CORNER_RADIUS, color(theme::ITEM_HOVER));
    }
    let (label, rgb) = match n {
        0 => ("Feed".to_owned(), theme::TEXT_DIM),
        n => (format!("Feed ({n})"), theme::WARNING),
    };
    let rgb = if state.feed_selected {
        theme::TEXT
    } else {
        rgb
    };
    let mut job = LayoutJob::default();
    job.append(&label, 0.0, format(13.5, rgb));
    paint_line(
        ui,
        Rect::from_min_max(
            pos2(rect.left() + 12.0, rect.top()),
            pos2(rect.right() - 6.0, rect.bottom()),
        ),
        job,
    );
    if resp.clicked() {
        *action = Some(SidebarAction::SelectFeed);
    }
    ui.add_space(6.0);
}

/// The feed's button on the rail: the badge text while something waits.
fn rail_feed(
    ui: &mut Ui,
    machines: &[MachineView],
    state: &SidebarState,
    action: &mut Option<SidebarAction>,
) {
    if !machines.iter().any(|m| m.controllers_feature) {
        return;
    }
    let n = waiting(machines);
    let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::hover());
    let resp = ui
        .interact(row, ui.scope_id().with("rail feed"), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(match n {
            0 => "Feed".to_owned(),
            n => format!("Feed ({n})"),
        });
    let p = ui.painter();
    if state.feed_selected {
        p.rect_filled(row, theme::CORNER_RADIUS, color(theme::ITEM_SELECTED));
    } else if resp.hovered() {
        p.rect_filled(row, theme::CORNER_RADIUS, color(theme::ITEM_HOVER));
    }
    let (text, rgb) = match attention::badge_text(n) {
        Some(badge) => (badge, theme::WARNING),
        None => ("≡".to_owned(), theme::TEXT_DIM),
    };
    p.text(
        row.center(),
        Align2::CENTER_CENTER,
        text,
        FontId::proportional(13.0),
        color(rgb),
    );
    if resp.clicked() {
        *action = Some(SidebarAction::SelectFeed);
    }
    ui.add_space(4.0);
}

fn controller_mark(session: Option<&SessionInfo>) -> (&'static str, theme::Rgb) {
    session
        .and_then(SessionInfo::managed)
        .map_or(("○", theme::TEXT_DIM), tree::state_mark)
}

fn controller_session_details(
    ui: &Ui,
    job: &mut LayoutJob,
    resp: egui::Response,
    session: Option<(&SessionInfo, &MachineView)>,
) -> egui::Response {
    let Some((info, machine)) = session else {
        return resp;
    };
    let details = rail_tooltip(ui.ctx(), None, &display_name(info), &machine.name);
    let exited = if matches!(info.status, SessionStatus::Exited { .. }) {
        " · exited"
    } else {
        ""
    };
    job.append(
        &format!(" · {details}{exited}"),
        0.0,
        format(12.0, theme::TEXT_DIM),
    );
    resp.on_hover_text(format!("{} — {details}", tree::session_dot(info).label))
}

/// The notes under a controller's row: `gave up` and `no summary today`.
fn controller_notes(ui: &mut Ui, info: &vilicus_client::ControllerInfo, indent: i8) {
    if let Some(board) = &info.factory {
        let pending = board
            .items
            .iter()
            .filter(|i| {
                matches!(
                    i.phase,
                    vilicus_client::factory::Phase::Approval
                        | vilicus_client::factory::Phase::Failed
                )
            })
            .count();
        if pending > 0 {
            note(
                ui,
                &format!("Automations · {pending} pending"),
                color(theme::WARNING),
                indent,
            );
        }
    }
    if info.gave_up {
        note(ui, "gave up", color(theme::WARNING), indent);
    }
    if info.missed_summary {
        note(ui, "no summary today", color(theme::WARNING), indent);
    }
}

/// A controller row's menu: Edit… (the project form, or the root's dialog) and Turn off.
fn controller_menu(
    ui: &mut Ui,
    machines: &[MachineView],
    project_key: Option<&str>,
    current: Option<&(usize, vilicus_client::ControllerInfo)>,
    action: &mut Option<SidebarAction>,
) {
    if let Some((machine, info)) = current
        && let Some(project) = &info.settings.project
        && info.factory.is_some()
        && ui.button("Automations…").clicked()
    {
        *action = Some(SidebarAction::Controller(ControllerAction::Factory {
            machine: *machine,
            project: project.clone(),
        }));
    }
    if current.is_some_and(|(m, _)| machines[*m].online && machines[*m].scheduler)
        && ui.button("Scheduler…").clicked()
    {
        *action = Some(SidebarAction::Controller(ControllerAction::OpenScheduler(
            project_key.map(str::to_owned),
        )));
    }
    if let Some((machine, info)) = current
        && let Some(project) = &info.settings.project
        && machines[*machine].automation_advice
        && ui
            .add_enabled(
                machines[*machine].online && !machines[*machine].paused && info.session.is_some(),
                egui::Button::new("Suggest automations"),
            )
            .clicked()
    {
        *action = Some(SidebarAction::Controller(
            ControllerAction::SuggestAutomations {
                machine: *machine,
                project: project.clone(),
            },
        ));
    }
    if ui.button("Edit…").clicked() {
        *action = Some(match project_key {
            Some(key) => SidebarAction::Project(ProjectAction::Open(Some(key.to_owned()))),
            None => SidebarAction::Controller(ControllerAction::OpenRoot),
        });
    }
    // Its machine away, another machine records the turn-off (`turn_off_request`).
    if let Some((machine, info)) = current {
        let request = controller_form::turn_off_request(
            *machine,
            info.settings.project.as_deref(),
            controller_form::turned_off(info),
            machines,
        );
        let button = ui.add_enabled(request.is_ok(), egui::Button::new("Turn off"));
        let button = match &request {
            Err(why) => button.on_disabled_hover_text(why),
            Ok(ControllerRequest::TurnOffAway { .. }) => button.on_hover_text(format!(
                "{} is offline: it turns its controller off when it is back",
                machines[*machine].name
            )),
            Ok(ControllerRequest::Set(..)) => button,
        };
        if button.clicked()
            && let Ok(request) = request
        {
            *action = Some(SidebarAction::Controller(ControllerAction::TurnOff(
                request,
            )));
        }
    }
}

/// The root controller's row, under Feed: `◆ Root controller`, its state mark while it runs,
/// else `Set up…`. A click shows its session; its menu has Edit… and Turn off.
fn root_row(
    ui: &mut Ui,
    machines: &[MachineView],
    selected: Option<(usize, Uuid)>,
    action: &mut Option<SidebarAction>,
) {
    if !machines.iter().any(|m| m.controllers_feature) {
        return;
    }
    let current = ControllerForm::current(None, machines).filter(|(_, c)| c.settings.on);
    let session = current.as_ref().and_then(|(m, c)| Some((*m, c.session?)));
    let listed = session.and_then(|(m, id)| {
        let machine = &machines[m];
        Some((machine.sessions.iter().find(|s| s.id == id)?, machine))
    });
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::hover());
    let resp = ui
        .interact(rect, ui.scope_id().with("root row"), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    let is_selected = session.is_some() && selected == session;
    let p = ui.painter();
    if is_selected {
        p.rect_filled(rect, theme::CORNER_RADIUS, color(theme::ITEM_SELECTED));
    } else if resp.hovered() {
        p.rect_filled(rect, theme::CORNER_RADIUS, color(theme::ITEM_HOVER));
    }
    let mut right = rect.right() - 6.0;
    match &current {
        Some(_) => {
            let (mark, rgb) = controller_mark(listed.map(|(info, _)| info));
            p.text(
                pos2(right - 6.0, rect.center().y),
                Align2::CENTER_CENTER,
                mark,
                FontId::proportional(13.0),
                color(rgb),
            );
            right -= 20.0;
        }
        None => {
            let r = button_rect(rect, right, 66.0);
            let set_up = ui
                .place(r, row_button("Set up…"))
                .on_hover_text("Set up the controller that watches every project's controller");
            if set_up.clicked() {
                *action = Some(SidebarAction::Controller(ControllerAction::OpenRoot));
            }
            right = r.left() - 4.0;
        }
    }
    let text = if is_selected {
        theme::TEXT
    } else {
        theme::TEXT_DIM
    };
    let mut job = LayoutJob::default();
    job.append("◆ Root controller", 0.0, format(13.5, text));
    let resp = controller_session_details(ui, &mut job, resp, listed);
    paint_line(
        ui,
        Rect::from_min_max(
            pos2(rect.left() + 12.0, rect.top()),
            pos2(right, rect.bottom()),
        ),
        job,
    );
    if let Some((m, id)) = session {
        session_click(&resp, m, id, action);
    }
    resp.context_menu(|ui| controller_menu(ui, machines, None, current.as_ref(), action));
    if let Some((_, info)) = &current {
        controller_notes(ui, info, 12);
    }
    ui.add_space(6.0);
}

/// A project controller and its session share a selectable row and the controller menu.
fn controller_row(
    ui: &mut Ui,
    p: &ProjectNode,
    current: Option<&(usize, vilicus_client::ControllerInfo)>,
    session: Option<&SessionRef>,
    machines: &[MachineView],
    selected: Option<(usize, Uuid)>,
    action: &mut Option<SidebarAction>,
) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 24.0), Sense::hover());
    let resp = ui
        .interact(rect, ui.scope_id().with("controller row"), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    let target = session.map(|s| (s.machine, s.info.id));
    let is_selected = target.is_some() && selected == target;
    let painter = ui.painter();
    if is_selected {
        painter.rect_filled(rect, theme::CORNER_RADIUS, color(theme::ITEM_SELECTED));
    } else if resp.hovered() {
        painter.rect_filled(rect, theme::CORNER_RADIUS, color(theme::ITEM_HOVER));
    }
    let (mark, rgb) = controller_mark(session.map(|s| &s.info));
    painter.text(
        pos2(rect.right() - 12.0, rect.center().y),
        Align2::CENTER_CENTER,
        mark,
        FontId::proportional(13.0),
        color(rgb),
    );
    let mut job = LayoutJob::default();
    job.append("Controller", 0.0, format(13.5, theme::TEXT));
    let resp = controller_session_details(
        ui,
        &mut job,
        resp,
        session.map(|s| (&s.info, &machines[s.machine])),
    );
    paint_line(
        ui,
        Rect::from_min_max(
            pos2(rect.left() + TASK_INDENT, rect.top()),
            pos2(rect.right() - 24.0, rect.bottom()),
        ),
        job,
    );
    if let Some((m, id)) = target {
        session_click(&resp, m, id, action);
    }
    resp.context_menu(|ui| controller_menu(ui, machines, Some(&p.key), current, action));
    if let Some((_, info)) = current {
        controller_notes(ui, info, TASK_INDENT as i8);
    }
}

/// Whether `name` is the project controller's reserved task name.
fn is_controller_task(name: &str) -> bool {
    name.trim().eq_ignore_ascii_case("Controller")
}

fn tree_section(
    ui: &mut Ui,
    tree: &Tree,
    machines: &[MachineView],
    state: &mut SidebarState,
    selected: Option<(usize, Uuid)>,
    action: &mut Option<SidebarAction>,
) {
    // Its task or session was renamed, moved or closed elsewhere meanwhile.
    if state.label_edit.as_ref().is_some_and(|e| !e.is_in(tree)) {
        state.label_edit = None;
    }
    feed_row(ui, machines, state, action);
    root_row(ui, machines, selected, action);
    for p in &tree.projects {
        ui.push_id(("project", &p.key), |ui| {
            project_block(ui, tree, p, true, machines, state, selected, action);
        });
    }
    for p in &tree.unknown {
        ui.push_id(("unknown", &p.key), |ui| {
            project_block(ui, tree, p, false, machines, state, selected, action);
        });
    }
    // A form whose project left the tree (removed elsewhere meanwhile) stays, with its answer.
    if let Some(id) = &state.task_form.open {
        let key = id.project_key();
        if !tree
            .projects
            .iter()
            .chain(&tree.unknown)
            .any(|p| p.key == key)
        {
            ui.push_id("orphan form", |ui| {
                let name = state.task_form.project.clone();
                group_header(ui, &name, None, Fold::Fixed, false, false, None);
                note(ui, NOT_SET_UP, color(theme::TEXT_DIM), 12);
                task_form(ui, None, &[], machines, state, 12, action);
            });
        }
    }

    ui.add_space(8.0);
    let plus = ui
        .add(row_button("+ Project"))
        .on_hover_text("Set up a project: its colour and its folder on each machine");
    if plus.clicked() {
        *action = Some(SidebarAction::Project(ProjectAction::Open(None)));
    }

    // The root controller's session has its own row, under Feed.
    let is_root = |s: &&SessionRef| {
        s.info
            .managed()
            .is_some_and(|c| c.role == vilicus_client::ClaudeRole::Root)
    };
    let other: Vec<&SessionRef> = tree.other.iter().filter(|s| !is_root(s)).collect();
    if !other.is_empty() {
        ui.add_space(12.0);
        ui.label(
            RichText::new("Other sessions")
                .size(12.5)
                .color(color(theme::TEXT_DIM)),
        );
        ui.add_space(2.0);
        for s in other {
            // Plain sessions have no task, so no menu.
            let _ = session_row(ui, s, 4.0, machines, selected, action);
        }
    }
    ui.add_space(8.0);
}

/// A project (`defined`) or a grey group: its header, the task form when it belongs here,
/// then its tasks and their sessions unless folded.
#[expect(clippy::too_many_arguments, reason = "the sidebar's drawing context")]
fn project_block(
    ui: &mut Ui,
    tree: &Tree,
    p: &ProjectNode,
    defined: bool,
    machines: &[MachineView],
    state: &mut SidebarState,
    selected: Option<(usize, Uuid)>,
    action: &mut Option<SidebarAction>,
) {
    let choices = task_machines(p, machines);
    let first = choices.first().copied();
    let folded = state.collapsed.contains(&p.key);
    let new_task = FormId::NewTask(p.key.clone());
    // The project's controller (on): its `Controller` task row comes first, also while it has
    // no session (starting, or given up).
    let controller = defined
        .then(|| ControllerForm::current(Some(&p.name), machines))
        .flatten()
        .filter(|(_, c)| c.settings.on);
    let single = single_row(p, controller.as_ref(), state);
    let fold = if single.is_some() {
        Fold::Single
    } else if folded {
        Fold::Folded(p.tasks.iter().map(|t| t.sessions.len()).sum())
    } else {
        Fold::Open
    };
    let local_folder = p.defined_on.iter().find_map(|(machine, project)| {
        machines.get(*machine).filter(|machine| machine.local)?;
        (!project.folder.is_empty()).then_some(project.folder.as_str())
    });
    let clicks = group_header(
        ui,
        &p.name,
        p.color.filter(|_| defined),
        fold,
        defined,
        first.is_some(),
        local_folder,
    );
    // A project with one row: the rest of its header line is that row.
    let rest = clicks.rest.unwrap_or(Rect::NOTHING);
    match single {
        Some(SingleRow::Task(t)) => {
            let id = FormId::NewSession(p.key.clone(), t.name.clone());
            let open_here = state.task_form.open.as_ref() == Some(&id);
            let s = &t.sessions[0];
            let (content, button) = task_row_rects(ui, rest, first.is_some(), open_here);
            let row = single_row_content(
                ui,
                content,
                (&p.name, p.color.filter(|_| defined)),
                &t.name,
                Some(s),
                tree::session_dot(&s.info),
                machines,
                selected,
            );
            session_click(&row, s.machine, s.info.id, action);
            row.context_menu(|ui| {
                session_menu(ui, tree, p, t, s, machines, state, action);
            });
            if add_session_button(ui, button)
                && let Some(first) = first
            {
                toggle_session_form(state, id, p, t, &choices, first);
            }
        }
        Some(SingleRow::Controller(session)) => {
            let row = single_row_content(
                ui,
                rest,
                (&p.name, p.color.filter(|_| defined)),
                "Controller",
                session,
                controller_dot(session.map(|s| &s.info)),
                machines,
                selected,
            );
            if let Some(s) = session {
                session_click(&row, s.machine, s.info.id, action);
            }
            row.context_menu(|ui| {
                controller_menu(ui, machines, Some(&p.key), controller.as_ref(), action);
            });
        }
        None => {}
    }
    if clicks.fold && !state.collapsed.remove(&p.key) {
        state.collapsed.insert(p.key.clone());
    }
    if clicks.edit {
        *action = Some(SidebarAction::Project(ProjectAction::Open(Some(
            p.key.clone(),
        ))));
    }
    if clicks.remove {
        *action = Some(SidebarAction::Project(ProjectAction::Remove(p.key.clone())));
    }
    if clicks.new_task
        && let Some(first) = first
    {
        if state.task_form.open.as_ref() == Some(&new_task) {
            state.close_task_form();
        } else {
            state.open_task_form(new_task.clone(), &p.name, "", first);
        }
    }
    if !defined {
        note(ui, NOT_SET_UP, color(theme::TEXT_DIM), 12);
    }
    if let (Some(SingleRow::Controller(_)), Some((_, info))) = (&single, &controller) {
        controller_notes(ui, info, TASK_INDENT as i8);
    }
    // "+ Task", or a "+ Session" whose task row isn't drawn (one-row project, folded, or no
    // sessions left): under the header.
    let under_header = match &state.task_form.open {
        Some(FormId::NewTask(key)) => *key == p.key,
        Some(FormId::NewSession(key, task)) => {
            *key == p.key
                && (single.is_some() || folded || !p.tasks.iter().any(|t| t.name == *task))
        }
        None => false,
    };
    if under_header {
        task_form(ui, Some(p), &choices, machines, state, 12, action);
    }
    if let Some(SingleRow::Task(t)) = single {
        let s = &t.sessions[0];
        let moving = state
            .label_edit
            .as_ref()
            .is_some_and(|e| e.moves(s.machine, s.info.id));
        if moving {
            // "Move to task…" → "New task…": the name field under the row.
            label_field(ui, state, TASK_INDENT as i8, action);
        }
    }
    if !folded && single.is_none() {
        let mut tasks: Vec<&TaskNode> = p.tasks.iter().collect();
        tasks.sort_by_key(|t| !is_controller_task(&t.name));
        if controller.is_some() && !tasks.first().is_some_and(|t| is_controller_task(&t.name)) {
            ui.push_id("controller row", |ui| {
                controller_row(ui, p, controller.as_ref(), None, machines, selected, action);
            });
        }
        for t in tasks {
            if is_controller_task(&t.name) {
                ui.push_id(("task", &t.name), |ui| {
                    let active = controller_session(t, controller.as_ref());
                    controller_row(
                        ui,
                        p,
                        controller.as_ref(),
                        active,
                        machines,
                        selected,
                        action,
                    );
                    for s in &t.sessions {
                        if active.is_some_and(|a| (a.machine, a.info.id) == (s.machine, s.info.id))
                        {
                            continue;
                        }
                        let row = session_row(ui, s, SESSION_INDENT, machines, selected, action);
                        row.context_menu(|ui| {
                            controller_menu(
                                ui,
                                machines,
                                Some(&p.key),
                                controller.as_ref(),
                                action,
                            );
                        });
                    }
                });
                continue;
            }
            ui.push_id(("task", &t.name), |ui| {
                let id = FormId::NewSession(p.key.clone(), t.name.clone());
                let open_here = state.task_form.open.as_ref() == Some(&id);
                let renaming = state
                    .label_edit
                    .as_ref()
                    .is_some_and(|e| e.renames(&p.key, &t.name));
                let single = t.sessions.len() == 1;
                let mut compact_row = None;
                let add_session = if renaming {
                    // "Rename task…": the name field in place of the row.
                    label_field(ui, state, TASK_INDENT as i8, action);
                    false
                } else if single {
                    let (row, add) = one_session_task_row(
                        ui,
                        t,
                        first.is_some(),
                        open_here,
                        machines,
                        selected,
                        action,
                    );
                    compact_row = Some(row);
                    add
                } else {
                    task_row(ui, t, first.is_some(), open_here)
                };
                if add_session && let Some(first) = first {
                    toggle_session_form(state, id.clone(), p, t, &choices, first);
                }
                if state.task_form.open.as_ref() == Some(&id) {
                    task_form(ui, Some(p), &choices, machines, state, 26, action);
                }
                for s in &t.sessions {
                    let (row, indent) = if single {
                        let Some(row) = compact_row.take() else { break }; // replaced by the rename field
                        (row, TASK_INDENT)
                    } else {
                        (
                            session_row(ui, s, SESSION_INDENT, machines, selected, action),
                            SESSION_INDENT,
                        )
                    };
                    row.context_menu(|ui| {
                        session_menu(ui, tree, p, t, s, machines, state, action);
                    });
                    let moving = state
                        .label_edit
                        .as_ref()
                        .is_some_and(|e| e.moves(s.machine, s.info.id));
                    if moving {
                        // "Move to task…" → "New task…": the name field under the row.
                        label_field(ui, state, indent as i8, action);
                    }
                }
            });
        }
    }
    ui.add_space(6.0);
}

/// The one row of a project drawn on its header line.
#[derive(Clone, Copy)]
enum SingleRow<'a> {
    /// Its only task, with its only session.
    Task(&'a TaskNode),
    /// Its controller, the only task, with its session (none while starting or given up).
    Controller(Option<&'a SessionRef>),
}

/// Whether the project has exactly one row under its header: one task with one session, or
/// only its controller. A task being renamed keeps its own row (the name field).
fn single_row<'a>(
    p: &'a ProjectNode,
    controller: Option<&(usize, vilicus_client::ControllerInfo)>,
    state: &SidebarState,
) -> Option<SingleRow<'a>> {
    match &p.tasks[..] {
        [] => controller.map(|_| SingleRow::Controller(None)),
        [t] if is_controller_task(&t.name) => {
            let active = controller_session(t, controller);
            let others = t.sessions.len() - usize::from(active.is_some());
            (others == 0).then_some(SingleRow::Controller(active))
        }
        [t] if controller.is_none() && t.sessions.len() == 1 => {
            let renaming = state
                .label_edit
                .as_ref()
                .is_some_and(|e| e.renames(&p.key, &t.name));
            (!renaming).then_some(SingleRow::Task(t))
        }
        _ => None,
    }
}

/// The session of a `Controller` task the controller row stands for: the running controller's,
/// else (controller off) the first.
fn controller_session<'a>(
    t: &'a TaskNode,
    controller: Option<&(usize, vilicus_client::ControllerInfo)>,
) -> Option<&'a SessionRef> {
    match controller {
        Some((machine, info)) => t
            .sessions
            .iter()
            .find(|s| s.machine == *machine && Some(s.info.id) == info.session),
        None => t.sessions.first(),
    }
}

/// The controller's state mark as a status dot.
fn controller_dot(session: Option<&SessionInfo>) -> tree::Dot {
    let (mark, rgb) = controller_mark(session);
    tree::Dot {
        shape: tree::DotShape::Mark(mark),
        color: rgb,
        label: session.map_or("Starting", |info| tree::session_dot(info).label),
    }
}

/// Opens the task's "+ Session" form (on its latest machine when it can start there), or closes
/// it when open.
fn toggle_session_form(
    state: &mut SidebarState,
    id: FormId,
    p: &ProjectNode,
    t: &TaskNode,
    choices: &[usize],
    first: usize,
) {
    if state.task_form.open.as_ref() == Some(&id) {
        state.close_task_form();
    } else {
        let latest = default_machine(t);
        let machine = if choices.contains(&latest) {
            latest
        } else {
            first
        };
        state.open_task_form(id, &p.name, &t.name, machine);
    }
}

/// A one-row project's header line after its colour bar (`rect`): `‹project› · ‹task› ·
/// ‹machine›` and the session's status at the right end. Its response, for a click and a menu.
#[expect(clippy::too_many_arguments, reason = "the sidebar's drawing context")]
fn single_row_content(
    ui: &mut Ui,
    rect: Rect,
    project: (&str, Option<theme::Rgb>),
    task: &str,
    session: Option<&SessionRef>,
    dot: tree::Dot,
    machines: &[MachineView],
    selected: Option<(usize, Uuid)>,
) -> egui::Response {
    let resp = ui
        .interact(rect, ui.scope_id().with("single row"), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    let is_selected = session.is_some_and(|s| selected == Some((s.machine, s.info.id)));
    let painter = ui.painter();
    if is_selected {
        painter.rect_filled(rect, theme::CORNER_RADIUS, color(theme::ITEM_SELECTED));
    } else if resp.hovered() {
        painter.rect_filled(rect, theme::CORNER_RADIUS, color(theme::ITEM_HOVER));
    }
    paint_dot(
        painter,
        pos2(rect.right() - 10.0, rect.center().y),
        dot,
        4.0,
    );
    let mut job = LayoutJob::default();
    if !privacy::hidden(ui.ctx()) {
        let text = if project.1.is_some() {
            theme::TEXT
        } else {
            theme::TEXT_DIM
        };
        job.append(project.0.trim(), 0.0, format(14.5, text));
    }
    let task = privacy::text(ui.ctx(), task);
    if !task.is_empty() {
        let task = if job.text.is_empty() {
            task.into_owned()
        } else {
            format!(" · {task}")
        };
        job.append(&task, 0.0, format(13.5, theme::TEXT));
    }
    let Some(s) = session else {
        paint_line(ui, rect.with_max_x(rect.right() - 20.0), job);
        return resp;
    };
    let name = display_name(&s.info);
    let machine = machines.get(s.machine).map_or("", |v| v.name.as_str());
    let mut rest = format!(" · {machine}");
    if matches!(s.info.status, SessionStatus::Exited { .. }) {
        rest.push_str(" · exited");
    }
    job.append(&rest, 0.0, format(12.0, theme::TEXT_DIM));
    paint_line(ui, rect.with_max_x(rect.right() - 20.0), job);
    resp.on_hover_text(format!(
        "{} — {}",
        dot.label,
        rail_tooltip(ui.ctx(), None, &name, machine)
    ))
}

/// The menu of a project session's row: "Rename task…" (every session of its task, on the
/// machines that can take it) and "Move to task…" (this session, to another or a new task).
#[expect(clippy::too_many_arguments, reason = "the sidebar's drawing context")]
fn session_menu(
    ui: &mut Ui,
    tree: &Tree,
    p: &ProjectNode,
    t: &TaskNode,
    s: &SessionRef,
    machines: &[MachineView],
    state: &mut SidebarState,
    action: &mut Option<SidebarAction>,
) {
    let can_rename = !project_form::rename_ops(t, machines).is_empty();
    let rename = ui
        .add_enabled(can_rename, Button::new("Rename task…"))
        .on_disabled_hover_text("None of this task's machines can take it now");
    if rename.clicked() {
        state.label_edit = Some(LabelEdit::rename(&p.key, &t.name));
    }
    let name = machines.get(s.machine).map_or("?", |v| v.name.as_str());
    let reason = match machines.get(s.machine).map(project_form::disabled_reason) {
        Some(None) => None,
        Some(Some(project_form::OLD_HELPER)) => Some(project_form::OLD_HELPER.to_owned()),
        _ => Some(format!("{name} is offline")),
    };
    ui.add_enabled_ui(reason.is_none(), |ui| {
        let menu = ui.menu_button("Move to task…", |ui| {
            let targets = tree::move_targets(tree, &p.key, &t.name);
            for target in &targets {
                if ui
                    .button(truncate(&privacy::text(ui.ctx(), target), 40))
                    .clicked()
                {
                    *action = Some(SidebarAction::Session(SessionAction::MoveTo {
                        machine: s.machine,
                        id: s.info.id,
                        task: target.clone(),
                    }));
                }
            }
            if !targets.is_empty() {
                ui.separator();
            }
            if ui.button("New task…").clicked() {
                state.label_edit = Some(LabelEdit::new_task(&p.key, s.machine, s.info.id));
            }
        });
        if let Some(reason) = &reason {
            menu.response.on_disabled_hover_text(reason);
        }
    });
}

/// The session menu's open name field; closing it may ask for its change.
fn label_field(
    ui: &mut Ui,
    state: &mut SidebarState,
    indent: i8,
    action: &mut Option<SidebarAction>,
) {
    let Some(edit) = &mut state.label_edit else {
        return;
    };
    if let LabelReply::Close(change) = project_form::label_field(ui, edit, indent) {
        state.label_edit = None;
        if let Some(change) = change {
            *action = Some(SidebarAction::Session(change));
        }
    }
}

/// Whether a header folds, and how.
enum Fold {
    /// Shown; a click on the name folds it.
    Open,
    /// Folded, hiding this many sessions (shown after the name); a click unfolds it.
    Folded(usize),
    /// Not foldable (a form whose project left the tree).
    Fixed,
    /// Not foldable: its one row goes on the header line, after the name (`HeaderClicks::rest`).
    Single,
}

#[derive(Default)]
struct HeaderClicks {
    /// The header line after the colour bar, for a `Fold::Single` project's row.
    rest: Option<Rect>,
    fold: bool,
    new_task: bool,
    /// "⋯" → Edit.
    edit: bool,
    /// "⋯" → Remove.
    remove: bool,
}

/// A project's header row: colour bar (grey without `rgb`), name (a click folds it), and for a
/// `defined` project `⋯` and, when it can start somewhere, `+` (a new task).
fn group_header(
    ui: &mut Ui,
    name: &str,
    rgb: Option<theme::Rgb>,
    fold: Fold,
    defined: bool,
    can_start: bool,
    _local_folder: Option<&str>,
) -> HeaderClicks {
    let mut clicks = HeaderClicks::default();
    #[cfg(unix)]
    let terminal_error = ui.scope_id().with("external terminal error");
    #[cfg(unix)]
    if let Some(error) = ui
        .ctx()
        .data(|data| data.get_temp::<String>(terminal_error))
    {
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(ERROR, error);
            if ui.button("Dismiss").clicked() {
                ui.ctx()
                    .data_mut(|data| data.remove::<String>(terminal_error));
            }
        });
    }
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 28.0), Sense::hover());
    let bar = Rect::from_min_size(
        rect.left_top() + vec2(0.0, 6.0),
        vec2(4.0, rect.height() - 12.0),
    );
    ui.painter()
        .rect_filled(bar, 2.0, color(rgb.unwrap_or(theme::EXITED)));

    let mut right = rect.right();
    if defined {
        let r = button_rect(rect, right, 24.0);
        let more = ui.place(r, row_button("⋯"));
        let open = egui::Popup::menu(&more).show(|ui| {
            #[cfg(unix)]
            if let Some(folder) = _local_folder
                && ui.button("Open in terminal").clicked()
            {
                let result = crate::external_terminal::open(std::path::Path::new(folder));
                ui.ctx().data_mut(|data| {
                    data.remove::<String>(terminal_error);
                    if let Err(error) = result {
                        data.insert_temp(
                            terminal_error,
                            format!("Could not open terminal. {error}"),
                        );
                    }
                });
            }
            clicks.edit = ui.button("Edit").clicked();
            clicks.remove = ui.button("Remove").clicked();
        });
        if open.is_none() {
            more.on_hover_text("Edit or remove this project");
        }
        right = r.left() - 4.0;
    }
    if can_start {
        let r = button_rect(rect, right, 24.0);
        clicks.new_task = ui
            .place(r, row_button("+"))
            .on_hover_text("Start a session for a new task")
            .clicked();
        right = r.left() - 4.0;
    }

    let name_rect = Rect::from_min_max(
        pos2(rect.left() + 12.0, rect.top()),
        pos2(right - 4.0, rect.bottom()),
    );
    let hint = match fold {
        Fold::Open => Some("Hide its tasks"),
        Fold::Folded(_) => Some("Show its tasks"),
        Fold::Fixed => None,
        Fold::Single => {
            // The caller draws the whole line: the name, then the row.
            clicks.rest = Some(name_rect);
            return clicks;
        }
    };
    if let Some(hint) = hint {
        clicks.fold = ui
            .interact(name_rect, ui.scope_id().with("fold"), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(hint)
            .clicked();
    }
    let mut job = LayoutJob::default();
    let text = if rgb.is_some() {
        theme::TEXT
    } else {
        theme::TEXT_DIM
    };
    if !privacy::hidden(ui.ctx()) {
        job.append(name.trim(), 0.0, format(14.5, text));
    }
    if let Fold::Folded(hidden @ 1..) = fold {
        job.append(&hidden.to_string(), 8.0, format(12.0, theme::TEXT_DIM));
    }
    if !job.text.is_empty() {
        paint_line(ui, name_rect, job);
    }
    clicks
}

/// A task's row; `+ Session` shows on hover (and while its form is open). True when it was
/// clicked.
fn task_row(ui: &mut Ui, task: &TaskNode, can_start: bool, form_open: bool) -> bool {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 24.0), Sense::hover());
    let (content, button) = task_row_rects(ui, rect, can_start, form_open);
    let mut job = LayoutJob::default();
    job.append(
        &privacy::text(ui.ctx(), &task.name),
        0.0,
        format(13.5, theme::TEXT),
    );
    paint_line(
        ui,
        Rect::from_min_max(
            pos2(rect.left() + TASK_INDENT, rect.top()),
            pos2(content.right() - 4.0, rect.bottom()),
        ),
        job,
    );
    add_session_button(ui, button)
}

/// Keep the session hit area and its adjacent button disjoint.
fn task_row_rects(ui: &Ui, rect: Rect, can_start: bool, form_open: bool) -> (Rect, Option<Rect>) {
    if can_start && (form_open || ui.rect_contains_pointer(rect)) {
        let button = button_rect(rect, rect.right(), 70.0);
        (
            Rect::from_min_max(rect.min, pos2(button.left() - 4.0, rect.bottom())),
            Some(button),
        )
    } else {
        (rect, None)
    }
}

fn add_session_button(ui: &mut Ui, button: Option<Rect>) -> bool {
    button.is_some_and(|rect| {
        ui.place(rect, row_button("+ Session"))
            .on_hover_text("Start another session for this task")
            .clicked()
    })
}

fn one_session_task_row(
    ui: &mut Ui,
    task: &TaskNode,
    can_start: bool,
    form_open: bool,
    machines: &[MachineView],
    selected: Option<(usize, Uuid)>,
    action: &mut Option<SidebarAction>,
) -> (egui::Response, bool) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::hover());
    let (content, button) = task_row_rects(ui, rect, can_start, form_open);
    let row = session_row_in(
        ui,
        content,
        &task.sessions[0],
        TASK_INDENT,
        Some(&task.name),
        machines,
        selected,
        action,
    );
    (row, add_session_button(ui, button))
}

fn paint_dot(p: &egui::Painter, centre: egui::Pos2, dot: tree::Dot, radius: f32) {
    let color = color(dot.color);
    match dot.shape {
        tree::DotShape::Filled => {
            p.circle_filled(centre, radius, color);
        }
        tree::DotShape::Ring => {
            p.circle_stroke(centre, 3.5, Stroke::new(1.2, color));
        }
        tree::DotShape::Mark(mark) => {
            p.text(
                centre,
                Align2::CENTER_CENTER,
                mark,
                FontId::proportional(13.0),
                color,
            );
        }
    }
}

/// A session's row: status dot, name and ` · ‹machine›` (and ` · exited`); a click selects it.
/// Its response, for a menu.
fn session_row(
    ui: &mut Ui,
    s: &SessionRef,
    indent: f32,
    machines: &[MachineView],
    selected: Option<(usize, Uuid)>,
    action: &mut Option<SidebarAction>,
) -> egui::Response {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::hover());
    session_row_in(ui, rect, s, indent, None, machines, selected, action)
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared drawing context for session and task rows"
)]
fn session_row_in(
    ui: &mut Ui,
    rect: Rect,
    s: &SessionRef,
    indent: f32,
    task: Option<&str>,
    machines: &[MachineView],
    selected: Option<(usize, Uuid)>,
    action: &mut Option<SidebarAction>,
) -> egui::Response {
    let is_selected = selected == Some((s.machine, s.info.id));
    let resp = ui.interact(
        rect,
        ui.scope_id().with(("session", s.machine, s.info.id)),
        Sense::click(),
    );
    let p = ui.painter();
    if is_selected {
        p.rect_filled(rect, theme::CORNER_RADIUS, color(theme::ITEM_SELECTED));
        let bar = Rect::from_min_size(
            rect.left_top() + vec2(0.0, 7.0),
            vec2(3.0, rect.height() - 14.0),
        );
        p.rect_filled(bar, 2.0, color(theme::ACCENT));
    } else if resp.hovered() {
        p.rect_filled(rect, theme::CORNER_RADIUS, color(theme::ITEM_HOVER));
    }
    let centre = pos2(rect.left() + indent + 6.0, rect.center().y);
    let dot = tree::session_dot(&s.info);
    paint_dot(p, centre, dot, 4.0);
    let exited = matches!(s.info.status, SessionStatus::Exited { .. });

    let name = display_name(&s.info);
    let machine = machines.get(s.machine).map_or("", |v| v.name.as_str());
    let mut job = LayoutJob::default();
    let text = if is_selected || task.is_some() {
        theme::TEXT
    } else {
        theme::TEXT_DIM
    };
    let label = privacy::text(ui.ctx(), task.unwrap_or(&name));
    job.append(&label, 0.0, format(13.5, text));
    let mut rest = if label.is_empty() {
        machine.to_owned()
    } else {
        format!(" · {machine}")
    };
    if exited {
        rest.push_str(" · exited");
    }
    job.append(&rest, 0.0, format(12.0, theme::TEXT_DIM));
    paint_line(
        ui,
        Rect::from_min_max(
            pos2(centre.x + 10.0, rect.top()),
            pos2(rect.right() - 6.0, rect.bottom()),
        ),
        job,
    );
    let resp = resp.on_hover_text(format!(
        "{} — {}",
        dot.label,
        rail_tooltip(ui.ctx(), None, &name, machine)
    ));
    session_click(&resp, s.machine, s.info.id, action);
    resp
}

/// The open task form, `indent` from the left: task name (or the fixed task), machine (a
/// choice only with several), command, Start and Cancel, and the error. Start checks the form
/// and asks the app to send it.
fn task_form(
    ui: &mut Ui,
    project: Option<&ProjectNode>,
    choices: &[usize],
    machines: &[MachineView],
    state: &mut SidebarState,
    indent: i8,
    action: &mut Option<SidebarAction>,
) {
    let Some(id) = state.task_form.open.clone() else {
        return;
    };
    let form = &mut state.task_form;
    let waiting = form.pending.is_some();
    let (mut submit, mut cancel) = (false, false);
    ui.add_space(2.0);
    Frame::new()
        .fill(color(theme::ITEM_HOVER))
        .corner_radius(theme::CORNER_RADIUS)
        .outer_margin(Margin {
            left: indent,
            right: 0,
            top: 0,
            bottom: 4,
        })
        .inner_margin(Margin::same(8))
        .show(ui, |ui| {
            ui.add_enabled_ui(!waiting, |ui| {
                match &id {
                    FormId::NewTask(_) => {
                        let r = privacy::edit(ui, &mut form.task, |value| {
                            TextEdit::singleline(value)
                                .id(Id::unique("task form: name"))
                                .hint_text(format!("Task name (default: {DEFAULT_TASK})"))
                                .desired_width(f32::INFINITY)
                        });
                        submit |= entered(ui, &r);
                    }
                    FormId::NewSession(_, task) => {
                        ui.label(
                            RichText::new(format!(
                                "Task: {}",
                                truncate(&privacy::text(ui.ctx(), task), 34)
                            ))
                            .size(12.5)
                            .color(color(theme::TEXT_DIM)),
                        );
                    }
                }
                machine_choice(ui, form, choices, machines);
                if let Some(machine) = machines.get(form.machine)
                    && (machine.controllers_feature
                        || machine.codex_sessions
                        || form.kind == TaskKind::Codex)
                {
                    ui.horizontal(|ui| {
                        if machine.controllers_feature {
                            ui.selectable_value(&mut form.kind, TaskKind::Claude, "Claude");
                        }
                        if machine.codex_sessions {
                            ui.selectable_value(&mut form.kind, TaskKind::Codex, "Codex");
                        }
                        ui.selectable_value(&mut form.kind, TaskKind::Command, "Command");
                    });
                }
                if effective_kind(form, machines) != TaskKind::Command {
                    agent_fields(ui, form, &mut submit);
                } else {
                    let r = privacy::edit(ui, &mut form.command, |value| {
                        TextEdit::singleline(value)
                            .id(Id::unique("task form: command"))
                            .hint_text("Command (empty: a plain shell)")
                            .desired_width(f32::INFINITY)
                    });
                    submit |= entered(ui, &r);
                }
            });
            ui.horizontal(|ui| {
                let start = if waiting { "Starting…" } else { "Start" };
                submit |= ui.add_enabled(!waiting, Button::new(start)).clicked();
                let close = ui.button("Cancel");
                let close = if waiting {
                    close.on_hover_text("Closes the form; the session may still start")
                } else {
                    close
                };
                cancel = close.clicked();
            });
            if let Some(e) = &form.error {
                ui.add(
                    Label::new(
                        RichText::new(privacy::text(ui.ctx(), e))
                            .size(12.0)
                            .color(ERROR),
                    )
                    .wrap(),
                );
            }
        });

    if submit && !waiting {
        match check_task_form(form, choices) {
            Err(e) => form.error = Some(e),
            Ok(())
                if form.kind == TaskKind::Codex
                    && !machines.get(form.machine).is_some_and(|m| m.codex_sessions) =>
            {
                form.error = Some("This machine does not support Codex sessions. Choose another machine or launch option.".into());
            }
            Ok(()) => {
                form.error = None;
                let key = id.project_key().to_owned();
                // The helper labels the session with its own name for the project.
                let project = project
                    .and_then(|p| p.defined_on.iter().find(|(m, _)| *m == form.machine))
                    .map_or_else(
                        || form.project.clone(),
                        |(_, info)| info.name.trim().to_owned(),
                    );
                let prompt = form.prompt.trim();
                let prompt = (!prompt.is_empty()).then(|| prompt.to_owned());
                let args = form.args.trim().to_owned();
                let launch = match effective_kind(form, machines) {
                    TaskKind::Claude => TaskLaunch::Claude(ClaudeSpawn {
                        skip_permissions: form.skip_permissions,
                        prompt,
                        args,
                        from: None,
                    }),
                    TaskKind::Codex => TaskLaunch::Codex(CodexSpawn {
                        skip_permissions: form.codex_skip_permissions,
                        prompt,
                        args,
                        from: None,
                    }),
                    TaskKind::Command => {
                        let command = form.command.trim().to_owned();
                        state.commands.insert(key, command.clone());
                        TaskLaunch::Command(command)
                    }
                };
                *action = Some(SidebarAction::StartTask {
                    machine: form.machine,
                    project,
                    task: task_name(form).to_owned(),
                    launch,
                    form: id,
                });
            }
        }
    }
    if cancel {
        state.close_task_form();
    }
}

fn agent_fields(ui: &mut Ui, form: &mut TaskForm, submit: &mut bool) {
    if form.kind == TaskKind::Claude {
        ui.checkbox(&mut form.skip_permissions, "Skip permissions");
    } else {
        ui.checkbox(&mut form.codex_skip_permissions, "Skip permissions")
            .on_hover_text("Run Codex with --dangerously-bypass-approvals-and-sandbox. This disables approval prompts and sandboxing.");
    }
    let r = privacy::edit(ui, &mut form.prompt, |value| {
        TextEdit::singleline(value)
            .id(Id::unique("task form: prompt"))
            .hint_text("First prompt")
            .desired_width(f32::INFINITY)
    });
    *submit |= entered(ui, &r);
    let r = privacy::edit(ui, &mut form.args, |value| {
        TextEdit::singleline(value)
            .id(Id::unique("task form: arguments"))
            .hint_text(if form.kind == TaskKind::Codex {
                "Extra arguments for codex"
            } else {
                "Extra arguments for claude"
            })
            .desired_width(f32::INFINITY)
    });
    *submit |= entered(ui, &r);
}

/// The machine line of the task form: a choice when there are several (or the chosen one
/// can't start it any more), else where it starts.
fn machine_choice(ui: &mut Ui, form: &mut TaskForm, choices: &[usize], machines: &[MachineView]) {
    let name = |m: usize| machines.get(m).map_or("?", |v| v.name.as_str());
    let dim = |text: String| RichText::new(text).size(12.5).color(color(theme::TEXT_DIM));
    match choices {
        [] => {
            ui.label(dim(format!("This project is {NOT_SET_UP}")));
        }
        [only] if *only == form.machine => {
            ui.label(dim(format!("on {}", truncate(name(*only), 32))));
        }
        _ => {
            let shown = if choices.contains(&form.machine) {
                truncate(name(form.machine), 28)
            } else {
                "Choose a machine".to_owned()
            };
            ComboBox::from_id_salt("task form: machine")
                .selected_text(shown)
                .width(ui.available_width())
                .show_ui(ui, |ui| {
                    for &m in choices {
                        ui.selectable_value(&mut form.machine, m, name(m));
                    }
                });
        }
    }
}

fn machines_section(
    ui: &mut Ui,
    machines: &[MachineView],
    state: &mut SidebarState,
    action: &mut Option<SidebarAction>,
) {
    requests_section(ui, machines, action);
    for (m, v) in machines.iter().enumerate() {
        ui.push_id(("machine", m), |ui| {
            machine_entry(ui, m, v, state, action);
        });
        ui.add_space(4.0);
    }
}

/// `123456` as people say it: `123 456`; anything else as it is.
fn spaced_code(code: &str) -> String {
    if code.len() == 6 && code.is_ascii() {
        format!("{} {}", &code[..3], &code[3..])
    } else {
        code.to_owned()
    }
}

/// The requests to join, on top of the machines: `<name> wants to join · code 123 456` with
/// Approve and Deny. A request that several machines report shows once, at the first.
fn requests_section(ui: &mut Ui, machines: &[MachineView], action: &mut Option<SidebarAction>) {
    let mut seen = Vec::new();
    for (m, v) in machines.iter().enumerate() {
        for r in &v.net.requests {
            if seen.contains(&r.id) {
                continue;
            }
            seen.push(r.id);
            let again = if r.rejoin { " again" } else { "" };
            let line = format!(
                "{} wants to join{again} · code {}",
                r.name,
                spaced_code(&r.code)
            );
            ui.push_id(("request", r.id), |ui| {
                note(ui, &line, color(theme::TEXT), 0);
                ui.horizontal(|ui| {
                    if ui
                        .add(row_button("Approve"))
                        .on_hover_text("Let it in, once its window also says the codes match")
                        .clicked()
                    {
                        *action = Some(SidebarAction::Approve(m, r.id));
                    }
                    if ui.add(row_button("Deny")).clicked() {
                        *action = Some(SidebarAction::Deny(m, r.id));
                    }
                });
            });
            ui.add_space(4.0);
        }
    }
}

/// One machine: status dot, name, `+ Shell` and (for a member of the network) `⋯`, then its
/// desktop warning, the old-helper note, its last error, the open "+ Shell" form
/// and the open Rename form. For this computer (the first machine) also what the network
/// offers: finding and joining while it is alone, and how a join stands.
fn machine_entry(
    ui: &mut Ui,
    m: usize,
    v: &MachineView,
    state: &mut SidebarState,
    action: &mut Option<SidebarAction>,
) {
    let scope = ui.scope_id();
    let (dot, status, warning) = match &v.conn {
        ConnState::Connecting => (theme::WARNING, "Connecting…".to_owned(), None),
        ConnState::Connected { hostname, desktop } => (
            theme::RUNNING,
            format!("Connected to {hostname}"),
            desktop_warning(desktop),
        ),
        ConnState::Offline { reason } => (theme::EXITED, format!("Offline: {reason}"), None),
    };

    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::hover());
    let mut right = rect.right();
    // Only members can be renamed (an extra in a network of its own refuses it); only this
    // computer leaves its network, and only when it has other members.
    let rename = v.net.member;
    let reset = m == 0 && v.net.members > 1;
    if let (true, Some(id), true) = (v.online, v.net.id, rename || reset) {
        let r = button_rect(rect, right, 24.0);
        let more = ui.place(r, row_button("⋯"));
        let open = egui::Popup::menu(&more).show(|ui| {
            if rename && ui.button("Rename…").clicked() {
                state.rename = Some(RenameForm::new(m, id, &v.name));
            }
            if reset && ui.button("Reset network…").clicked() {
                state.confirm_reset = true;
            }
        });
        if open.is_none() {
            more.on_hover_text("Rename this machine, or leave the network");
        }
        right = r.left() - 4.0;
    }
    let mut form = state.shell_forms.get_mut(m);
    if let Some(form) = form.as_deref_mut() {
        let r = button_rect(rect, right, 60.0);
        let shell = ui
            .place(r, row_button("+ Shell"))
            .on_hover_text("Start a plain session: no project, no direnv");
        if shell.clicked() {
            form.open = !form.open;
        }
        right = r.left() - 4.0;
    }
    let details = machine_hover(&status, v);
    let details = privacy::text(ui.ctx(), &details);
    let dot_rect = Rect::from_min_max(rect.min, pos2(rect.left() + 18.0, rect.bottom()));
    let icon = ui
        .interact(dot_rect, scope.with("connection status"), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    ui.painter()
        .circle_filled(dot_rect.center(), 5.0, color(dot));
    if icon.has_focus() {
        ui.painter()
            .circle_stroke(dot_rect.center(), 8.0, ui.visuals().selection.stroke);
    }
    icon.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::Role::Button,
            ui.is_enabled(),
            format!("Connection status for {}", v.name),
        )
    });
    if egui::Popup::from_toggle_button_response(&icon)
        .show(|ui| {
            ui.set_max_width(320.0);
            ui.add(Label::new(details.as_ref()).wrap());
        })
        .is_none()
    {
        icon.on_hover_text(details.as_ref());
    }
    let name_rect = Rect::from_min_max(
        pos2(rect.left() + 18.0, rect.top()),
        pos2(right - 4.0, rect.bottom()),
    );
    let mut job = LayoutJob::default();
    job.append(&v.name, 0.0, format(14.0, theme::TEXT));
    paint_line(ui, name_rect, job);
    ui.interact(name_rect, scope.with("status"), Sense::hover())
        .on_hover_text(details);
    if let Some(w) = warning {
        note(ui, &format!("⚠ {w}"), color(theme::WARNING), 18);
    }
    if v.online && !v.projects_feature {
        note(ui, project_form::OLD_HELPER, color(theme::TEXT_DIM), 18);
    }
    if let Some(text) = &v.update_note {
        note(ui, text, color(theme::WARNING), 18);
    }
    if let Some(form) = form.filter(|f| f.open) {
        shell_form(ui, m, scope, form, action);
    }
    if state.rename.as_ref().is_some_and(|r| r.machine == m) {
        rename_form(ui, m, v, state, action);
    }
    if m == 0 {
        network_block(ui, v, &mut state.join_address, action);
    }
    if let Some(e) = &v.last_error {
        note(ui, e, ERROR, 18);
    }
}

/// Connection details shared by the status dot and name hover: its status, build, and the
/// background part that relays the connection when it is relayed.
fn machine_hover(status: &str, v: &MachineView) -> String {
    let mut hover = status.to_owned();
    if let Some(b) = &v.build {
        hover.push_str(&format!("\nBuild {}", build_text(b)));
    }
    if let Some(via) = &v.via {
        hover.push_str(&format!("\nvia {via}"));
    }
    hover
}

/// The Rename form under a machine: the name, checked like a task's, then sent to the machine
/// network (every member shows it).
fn rename_form(
    ui: &mut Ui,
    m: usize,
    v: &MachineView,
    state: &mut SidebarState,
    action: &mut Option<SidebarAction>,
) {
    let Some(form) = &mut state.rename else {
        return;
    };
    let (mut submit, mut cancel) = (false, false);
    Frame::new()
        .fill(color(theme::ITEM_HOVER))
        .corner_radius(theme::CORNER_RADIUS)
        .outer_margin(Margin {
            left: 18,
            right: 0,
            top: 2,
            bottom: 4,
        })
        .inner_margin(Margin::same(6))
        .show(ui, |ui| {
            let r = ui.add(
                TextEdit::singleline(&mut form.text)
                    .id(Id::unique("rename machine"))
                    .hint_text("Machine name")
                    .desired_width(f32::INFINITY),
            );
            if std::mem::take(&mut form.focus) {
                r.request_focus();
            }
            submit |= entered(ui, &r);
            cancel |= r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape));
            ui.horizontal(|ui| {
                submit |= ui.button("Rename").clicked();
                cancel |= ui.button("Cancel").clicked();
            });
            if let Some(e) = &form.error {
                note(ui, e, ERROR, 0);
            }
        });
    if cancel {
        state.rename = None;
    } else if submit {
        match project_form::check_name("machine", &form.text) {
            Ok(name) if name == v.name => state.rename = None,
            Ok(name) => {
                *action = Some(SidebarAction::Rename(m, form.id, name.to_owned()));
                state.rename = None;
            }
            Err(e) => form.error = Some(e),
        }
    }
}

/// This computer's part of the network: how its own request to join stands, and, while it is
/// alone and not asking, Find machines with what it found (Nearby) and Join by address.
fn network_block(
    ui: &mut Ui,
    v: &MachineView,
    join_address: &mut String,
    action: &mut Option<SidebarAction>,
) {
    use vilicus_client::JoinProgress as P;
    let net = &v.net;
    let asking = matches!(
        net.join,
        Some(P::Connecting { .. } | P::Code { .. } | P::Confirmed { .. })
    );
    match &net.join {
        Some(P::Connecting { to }) => {
            note(ui, &format!("Connecting to {to}…"), color(theme::TEXT), 18);
        }
        Some(P::Code { code, to }) => {
            let line = format!("Code {} — compare with {to}", spaced_code(code));
            note(ui, &line, color(theme::TEXT), 18);
            ui.horizontal(|ui| {
                ui.add_space(18.0);
                if ui
                    .add(row_button("Codes match — join"))
                    .on_hover_text("Only if the same code shows on the other machine")
                    .clicked()
                {
                    *action = Some(SidebarAction::ConfirmJoin);
                }
            });
        }
        Some(P::Confirmed { to, .. }) => {
            let line = format!("Waiting for {to} to approve…");
            note(ui, &line, color(theme::TEXT), 18);
        }
        Some(P::Joined { members }) => {
            note(
                ui,
                &format!("Joined: {members} machines"),
                color(theme::TEXT),
                18,
            );
        }
        Some(P::Ended { reason }) => {
            note(ui, &format!("Ended: {reason}"), color(theme::WARNING), 18);
        }
        None => {}
    }
    if asking {
        ui.horizontal(|ui| {
            ui.add_space(18.0);
            if ui.add(row_button("Cancel")).clicked() {
                *action = Some(SidebarAction::CancelJoin);
            }
        });
    }
    if net.members != 1 || asking {
        return;
    }
    ui.horizontal(|ui| {
        ui.add_space(18.0);
        if ui
            .add(row_button("Find machines"))
            .on_hover_text(
                "Look for Vilicus on the LAN. Use Join by address for VPN peers or other subnets.",
            )
            .clicked()
        {
            *action = Some(SidebarAction::Discover);
        }
    });
    if let Some(found) = &net.nearby {
        note(ui, "Nearby", color(theme::TEXT_DIM), 18);
        if found.is_empty() {
            note(ui, "No machines found", color(theme::TEXT_DIM), 18);
        }
        // One group per tag: the machines of one network.
        let mut tags: Vec<&str> = Vec::new();
        for n in found {
            if !tags.contains(&n.tag.as_str()) {
                tags.push(&n.tag);
            }
        }
        for (g, tag) in tags.iter().enumerate() {
            if g > 0 {
                ui.add_space(4.0);
            }
            for n in found.iter().filter(|n| n.tag == *tag) {
                ui.push_id(("nearby", &n.address), |ui| {
                    ui.horizontal(|ui| {
                        ui.add_space(18.0);
                        let ask = ui
                            .add(row_button("Ask to join"))
                            .on_hover_text("Ask this machine to let this one into its network");
                        if ask.clicked() {
                            *action = Some(SidebarAction::AskToJoin(n.address.clone()));
                        }
                        ui.add(Label::new(RichText::new(&n.name).size(12.5)).truncate())
                            .on_hover_text(&n.address);
                    });
                });
            }
        }
    }
    note(ui, "Join by address", color(theme::TEXT_DIM), 18);
    let mut submit = false;
    ui.horizontal(|ui| {
        ui.add_space(18.0);
        let r = ui.add(
            TextEdit::singleline(join_address)
                .id(Id::unique("join address"))
                .hint_text("10.0.0.5:7777")
                .desired_width(ui.available_width() - 50.0),
        );
        submit |= entered(ui, &r);
        submit |= ui.add(row_button("Ask")).clicked();
    });
    let address = join_address.trim();
    if submit && !address.is_empty() {
        *action = Some(SidebarAction::AskToJoin(address.to_owned()));
    }
}

/// Reset network… asks first, with the question the tray asks.
fn reset_dialog(ctx: &egui::Context, state: &mut SidebarState, action: &mut Option<SidebarAction>) {
    if !state.confirm_reset {
        return;
    }
    let resp = egui::Modal::new(Id::unique("confirm-reset")).show(ctx, |ui| {
        // Never wider than the window.
        ui.set_max_width(380.0_f32.min(ctx.content_rect().width() - 48.0));
        ui.label(RichText::new(vilicus_helper::network::reset_question()).size(14.0));
        ui.add_space(14.0);
        ui.horizontal(|ui| {
            let confirmed = ui
                .add(Button::new(RichText::new("Reset").color(Color32::WHITE)).fill(DANGER))
                .clicked();
            let cancel = ui.button("Cancel").clicked();
            (confirmed, cancel)
        })
        .inner
    });
    let (confirmed, cancel) = resp.inner;
    if confirmed {
        *action = Some(SidebarAction::ResetNetwork);
    }
    if confirmed || cancel || resp.should_close() {
        state.confirm_reset = false;
    }
}

/// A machine's build as the hover shows it.
fn build_text(b: &vilicus_build::Build) -> String {
    let mut text = b.id.short();
    if !b.published {
        text.push_str(" (not published)");
    }
    text
}

/// The plain-session form: command and folder; Start sends it and closes the form.
fn shell_form(
    ui: &mut Ui,
    m: usize,
    scope: Id,
    form: &mut ShellForm,
    action: &mut Option<SidebarAction>,
) {
    let mut submit = false;
    Frame::new()
        .fill(color(theme::ITEM_HOVER))
        .corner_radius(theme::CORNER_RADIUS)
        .outer_margin(Margin {
            left: 18,
            right: 0,
            top: 2,
            bottom: 4,
        })
        .inner_margin(Margin::same(8))
        .show(ui, |ui| {
            let r = privacy::edit(ui, &mut form.command, |value| {
                TextEdit::singleline(value)
                    .id(scope.with("shell command"))
                    .hint_text("Command (empty: a plain shell)")
                    .desired_width(f32::INFINITY)
            });
            submit |= entered(ui, &r);
            let r = privacy::edit(ui, &mut form.cwd, |value| {
                TextEdit::singleline(value)
                    .id(scope.with("shell folder"))
                    .hint_text("Folder (default: home)")
                    .desired_width(f32::INFINITY)
            });
            submit |= entered(ui, &r);
            submit |= ui.button("Start").clicked();
        });
    if submit {
        let cwd = form.cwd.trim();
        *action = Some(SidebarAction::Shell {
            machine: m,
            command: form.command.trim().to_owned(),
            cwd: (!cwd.is_empty()).then(|| cwd.to_owned()),
        });
        form.open = false;
    }
}

/// Enter pressed in this text field.
pub fn entered(ui: &Ui, r: &egui::Response) -> bool {
    r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))
}

/// A small button for a row.
fn row_button(text: &str) -> Button<'static> {
    Button::new(RichText::new(text).size(12.0).color(color(theme::TEXT)))
        .fill(color(theme::ITEM_SELECTED))
        .corner_radius(6.0)
}

/// Where a `width`-wide button sits at the right end (`right`) of a row.
fn button_rect(row: Rect, right: f32, width: f32) -> Rect {
    Rect::from_min_max(
        pos2(right - width, row.top() + 3.0),
        pos2(right, row.bottom() - 3.0),
    )
}

fn format(size: f32, rgb: theme::Rgb) -> TextFormat {
    TextFormat::simple(FontId::proportional(size), color(rgb))
}

/// Paints `job` on one line, centred vertically, ending in "…" where it doesn't fit. Its width.
fn paint_line(ui: &Ui, rect: Rect, mut job: LayoutJob) -> f32 {
    job.wrap = TextWrapping::truncate_at_width(rect.width().max(0.0));
    let galley = ui.painter().layout_job(job);
    let pos = pos2(rect.left(), rect.center().y - galley.size().y / 2.0);
    let width = galley.size().x;
    ui.painter().galley(pos, galley, color(theme::TEXT));
    width
}

/// Small wrapped text, `indent` from the left.
/// The window's own build, shown at the bottom of the sidebar: `Version 2026-11-26 08:32 705e5cf`,
/// with ` (not published)` for a plain build, or `Development build` without a build id.
fn version_text(build: Option<&vilicus_build::Build>) -> String {
    match build {
        Some(b) if b.published => format!("Version {}", b.id.short()),
        Some(b) => format!("Version {} (not published)", b.id.short()),
        None => "Development build".to_owned(),
    }
}

fn note(ui: &mut Ui, text: &str, rgb: Color32, indent: i8) {
    Frame::new()
        .inner_margin(Margin {
            left: indent,
            right: 0,
            top: 0,
            bottom: 2,
        })
        .show(ui, |ui| {
            ui.add(
                Label::new(
                    RichText::new(privacy::text(ui.ctx(), text))
                        .size(12.0)
                        .color(rgb),
                )
                .wrap(),
            );
        });
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use eframe::egui::{Pos2, Rect, vec2};
    use vilicus_client::{ConnState, DesktopState, Outcome, ProjectInfo};

    use super::*;
    use crate::tree::{MachineView, ProjectNode, SessionRef, TaskNode, Tree};

    fn info(title: &str, command: &str) -> SessionInfo {
        SessionInfo {
            busy: None,
            id: Uuid::nil(),
            command: command.into(),
            cwd: String::new(),
            title: title.into(),
            started_at: 0,
            status: SessionStatus::Running,
            cols: 80,
            rows: 24,
            project: None,
            task: None,
            codex: None,
            claude: None,
        }
    }

    #[test]
    fn names() {
        assert_eq!(display_name(&info("fix bug", "claude")), "fix bug");
        assert_eq!(display_name(&info(r"C:\x\pwsh.EXE", "claude")), "claude");
        assert_eq!(display_name(&info("", "")), "shell");
        assert_eq!(display_name(&info("", "codex")), "codex");
    }

    fn session(started_at: u64, project: Option<&str>, task: Option<&str>) -> SessionInfo {
        SessionInfo {
            id: Uuid::from_u128(u128::from(started_at) + 1),
            started_at,
            project: project.map(Into::into),
            task: task.map(Into::into),
            ..info("", "claude")
        }
    }

    fn at(machine: usize, started_at: u64) -> SessionRef {
        SessionRef {
            machine,
            info: session(started_at, Some("Acme"), Some("Login bug")),
        }
    }

    fn pinfo(name: &str, folder: &str) -> ProjectInfo {
        ProjectInfo {
            description: String::new(),
            name: name.into(),
            color: "#7C6CF2".into(),
            folder: folder.into(),
            direnv: true,
        }
    }

    fn machine(name: &str, online: bool, feature: bool) -> MachineView {
        MachineView {
            name: name.into(),
            online,
            folder_browser: feature,
            projects_feature: feature,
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
            conn: if online {
                ConnState::Connected {
                    hostname: name.into(),
                    desktop: DesktopState::Locked,
                }
            } else {
                ConnState::Offline {
                    reason: "connection refused".into(),
                }
            },
            last_error: None,
            build: None,
            update_note: None,
            local: false,
            exe: None,
            via: None,
            net: Default::default(),
        }
    }

    fn project(
        name: &str,
        defined_on: Vec<(usize, ProjectInfo)>,
        tasks: Vec<TaskNode>,
    ) -> ProjectNode {
        ProjectNode {
            key: name.trim().to_lowercase(),
            name: name.into(),
            color: (!defined_on.is_empty()).then_some([124, 108, 242]),
            defined_on,
            tasks,
        }
    }

    #[test]
    fn task_machines_are_online_feature_machines_with_a_folder() {
        let machines = [
            machine("a", true, true),
            machine("offline", false, true),
            machine("old helper", true, false),
            machine("no folder", true, true),
            machine("e", true, true),
        ];
        let p = project(
            "Acme",
            vec![
                (0, pinfo("Acme", r"C:\Work\Acme")),
                (1, pinfo("Acme", r"C:\Work\Acme")),
                (2, pinfo("Acme", r"C:\Work\Acme")),
                (3, pinfo("Acme", "  ")),
                (4, pinfo("acme", r"C:\Work\Café Ltd")),
                // A machine the list no longer has (machines.toml was reloaded).
                (9, pinfo("Acme", r"C:\Work\Acme")),
            ],
            vec![],
        );
        assert_eq!(task_machines(&p, &machines), [0, 4]);
        assert!(task_machines(&project("old-client", vec![], vec![]), &machines).is_empty());
    }

    #[test]
    fn default_machine_is_the_latest_sessions() {
        let task = TaskNode {
            name: "Login bug".into(),
            sessions: vec![at(1, 10), at(2, 30), at(0, 20)],
        };
        assert_eq!(default_machine(&task), 2);
        let one = TaskNode {
            name: "x".into(),
            sessions: vec![at(3, 5)],
        };
        assert_eq!(default_machine(&one), 3);
    }

    #[test]
    fn check_task_form_rules() {
        let form = |task: &str, machine: usize| TaskForm {
            open: Some(FormId::NewTask("acme".into())),
            task: task.into(),
            machine,
            ..TaskForm::default()
        };
        assert_eq!(check_task_form(&form("Login bug", 1), &[0, 1]), Ok(()));
        assert_eq!(check_task_form(&form(&"x".repeat(40), 0), &[0]), Ok(()));
        // Characters, not bytes, and counted after trimming.
        assert_eq!(check_task_form(&form(&"é".repeat(40), 0), &[0]), Ok(()));
        assert_eq!(check_task_form(&form(" Login bug  ", 0), &[0]), Ok(()));

        // No name: the default one.
        assert_eq!(check_task_form(&form("", 0), &[0]), Ok(()));
        assert_eq!(check_task_form(&form("   ", 0), &[0]), Ok(()));
        assert!(check_task_form(&form(&"x".repeat(41), 0), &[0]).is_err());
        assert!(check_task_form(&form("ok", 2), &[0, 1]).is_err());
        assert!(check_task_form(&form("ok", 0), &[]).is_err());
    }

    /// The session selected when the form in `waiting` pressed Start.
    const SHOWN: Option<(usize, Uuid)> = Some((0, Uuid::from_u128(5)));

    /// A form waiting for request 7 on machine 1, started while `SHOWN` was selected.
    fn waiting(state: &mut SidebarState) {
        state.open_task_form(FormId::NewTask("acme".into()), "Acme", "", 1);
        state.task_form.task = "Login bug".into();
        state.started(FormId::NewTask("acme".into()), 1, 7, SHOWN);
        assert_eq!(state.task_form.pending, Some((1, 7)));
    }

    #[test]
    fn a_started_session_closes_the_form_and_is_selected_once() {
        let mut state = SidebarState::default();
        waiting(&mut state);
        let id = Uuid::from_u128(42);
        // Another machine's answers are not this form's.
        let mut outcomes = HashMap::from([(7, Outcome::Spawned(id))]);
        let mut spawned = Some(id);
        assert_eq!(
            state.take_answers(0, &mut outcomes, &mut spawned, SHOWN),
            None
        );
        assert_eq!(state.task_form.pending, Some((1, 7)));

        assert_eq!(
            state.take_answers(1, &mut outcomes, &mut spawned, SHOWN),
            Some(id)
        );
        assert!(state.task_form.open.is_none(), "closed");
        assert!(outcomes.is_empty(), "taken");
        assert_eq!(
            spawned, None,
            "taken with it, so it isn't selected again later"
        );
    }

    #[test]
    fn a_late_start_keeps_a_session_selected_meanwhile() {
        let mut state = SidebarState::default();
        waiting(&mut state);
        let id = Uuid::from_u128(42);
        let mut outcomes = HashMap::from([(7, Outcome::Spawned(id))]);
        let mut spawned = Some(id);
        // The user chose another session while the start was pending.
        let chosen = Some((1, Uuid::from_u128(6)));
        assert_eq!(
            state.take_answers(1, &mut outcomes, &mut spawned, chosen),
            None
        );
        assert!(state.task_form.open.is_none(), "closed all the same");
        assert!(outcomes.is_empty(), "taken");
        assert_eq!(spawned, None, "nor selected later through `spawned`");
    }

    #[test]
    fn a_started_session_is_selected_only_if_the_selection_is_unchanged() {
        let a = Some((0, Uuid::from_u128(1)));
        let b = Some((0, Uuid::from_u128(2)));
        let b_elsewhere = Some((1, Uuid::from_u128(2)));
        // Unchanged since Start, or nothing selected now: select the new session.
        assert!(select_started(None, None));
        assert!(select_started(a, a));
        assert!(select_started(None, a), "the selection's session is gone");
        // Chosen meanwhile: keep it.
        assert!(!select_started(b, a));
        assert!(!select_started(a, None));
        assert!(!select_started(b_elsewhere, b), "same id, other machine");
    }

    #[test]
    fn a_refusal_keeps_the_form_open_with_the_message() {
        let mut state = SidebarState::default();
        waiting(&mut state);
        // Review Focus 4: the helper went away before answering.
        let message = "Remote PC went offline before answering";
        let mut outcomes = HashMap::from([(7, Outcome::Failed(message.into()))]);
        let mut spawned = None;
        assert_eq!(
            state.take_answers(1, &mut outcomes, &mut spawned, SHOWN),
            None
        );
        assert_eq!(state.task_form.open, Some(FormId::NewTask("acme".into())));
        assert_eq!(state.task_form.pending, None, "no longer Starting…");
        assert_eq!(state.task_form.error.as_deref(), Some(message));
        assert_eq!(state.task_form.task, "Login bug", "kept for another try");
        assert!(outcomes.is_empty());
    }

    #[test]
    fn a_form_closed_while_waiting_still_has_its_answer_taken() {
        for reopen in [false, true] {
            let mut state = SidebarState::default();
            waiting(&mut state);
            if reopen {
                state.open_task_form(
                    FormId::NewSession("acme".into(), "Login bug".into()),
                    "Acme",
                    "Login bug",
                    0,
                );
            } else {
                state.close_task_form();
            }
            assert_eq!(state.task_form.pending, None);
            let id = Uuid::from_u128(42);
            let mut outcomes = HashMap::from([(7, Outcome::Spawned(id)), (8, Outcome::Done)]);
            let mut spawned = Some(id);
            assert_eq!(
                state.take_answers(1, &mut outcomes, &mut spawned, SHOWN),
                None
            );
            assert_eq!(spawned, None, "the abandoned form's session isn't selected");
            assert!(!outcomes.contains_key(&7), "taken, so the map doesn't grow");
            assert!(outcomes.contains_key(&8), "not this window's form's");
            assert!(state.abandoned.is_empty());
            assert_eq!(state.task_form.open.is_some(), reopen);
        }
    }

    #[test]
    fn a_start_for_a_form_no_longer_open_is_abandoned() {
        let mut state = SidebarState::default();
        state.started(FormId::NewTask("acme".into()), 0, 3, None);
        assert_eq!(state.task_form.pending, None);
        assert_eq!(state.abandoned, [(0, 3)]);
    }

    #[test]
    fn the_form_remembers_the_command_per_project() {
        let mut state = SidebarState::default();
        state.open_task_form(FormId::NewTask("acme".into()), "Acme", "", 0);
        assert_eq!(state.task_form.command, "claude");
        state.commands.insert("acme".into(), "codex".into());
        state.open_task_form(FormId::NewTask("acme".into()), "Acme", "", 0);
        assert_eq!(state.task_form.command, "codex");
        state.open_task_form(FormId::NewTask("globex".into()), "Globex", "", 0);
        assert_eq!(state.task_form.command, "claude");
    }

    fn sample() -> (Tree, Vec<MachineView>) {
        let machines = vec![
            machine("Remote PC", true, true),
            machine("This PC", false, false),
        ];
        let acme = project(
            "Acme",
            vec![(0, pinfo("Acme", r"C:\Work\Acme"))],
            vec![TaskNode {
                name: "Login bug".into(),
                sessions: vec![at(0, 1), at(0, 2)],
            }],
        );
        let old = project(
            "old-client",
            vec![],
            vec![TaskNode {
                name: "Untitled".into(),
                sessions: vec![SessionRef {
                    machine: 0,
                    info: session(3, Some("old-client"), None),
                }],
            }],
        );
        let mut exited = session(4, None, None);
        exited.status = SessionStatus::Exited { code: 0 };
        let tree = Tree {
            projects: vec![acme],
            unknown: vec![old],
            other: vec![
                SessionRef {
                    machine: 1,
                    info: exited,
                },
                SessionRef {
                    machine: 0,
                    info: session(5, None, None),
                },
            ],
        };
        (tree, machines)
    }

    /// One frame of the sidebar; the actions it returned.
    fn frame(
        ctx: &egui::Context,
        tree: &Tree,
        machines: &[MachineView],
        state: &mut SidebarState,
    ) -> Vec<SidebarAction> {
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(260.0, 700.0))),
            ..Default::default()
        };
        let notes = ["Couldn't set up start at logon: denied".to_owned()];
        let selected = tree
            .projects
            .first()
            .map(|p| (0, p.tasks[0].sessions[0].info.id));
        let mut actions = Vec::new();
        // egui may run more than one pass.
        ctx.run_ui(raw, |ui| {
            actions.extend(show(ui, tree, machines, state, selected, &notes, false));
        })
        .drop_without_applying_deltas();
        actions
    }

    /// Where `text` was painted in the frame's shapes.
    fn find_text(shapes: &[egui::epaint::ClippedShape], text: &str) -> Option<Rect> {
        fn walk(shape: &egui::Shape, text: &str) -> Option<Rect> {
            match shape {
                egui::Shape::Text(t) if t.galley.job.text == text => Some(t.visual_bounding_rect()),
                egui::Shape::Vec(v) => v.iter().find_map(|s| walk(s, text)),
                _ => None,
            }
        }
        shapes.iter().find_map(|c| walk(&c.shape, text))
    }

    fn button_bounds(
        ctx: &egui::Context,
        size: egui::Vec2,
        draw: impl FnMut(&mut Ui),
    ) -> HashMap<String, Rect> {
        ctx.enable_accesskit();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, draw);
        let tree = output.platform_output.accesskit_update.take().unwrap();
        output.drop_without_applying_deltas();
        tree.nodes
            .into_iter()
            .filter_map(|(_, node)| {
                let name = node.label().or_else(|| node.value())?;
                let bounds = node.bounds()?;
                let rect = Rect::from_min_max(
                    pos2(bounds.x0 as f32, bounds.y0 as f32),
                    pos2(bounds.x1 as f32, bounds.y1 as f32),
                );
                Some((name.to_owned(), rect))
            })
            .collect()
    }

    /// Frames with `events`, the last one's shapes, and every action returned.
    fn frames_with(
        ctx: &egui::Context,
        tree: &Tree,
        machines: &[MachineView],
        state: &mut SidebarState,
        events: Vec<Vec<egui::Event>>,
    ) -> (Vec<SidebarAction>, Vec<egui::epaint::ClippedShape>) {
        let (mut actions, mut shapes) = (Vec::new(), Vec::new());
        for events in events {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(260.0, 700.0))),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                actions.extend(show(ui, tree, machines, state, None, &[], false));
            });
            shapes = std::mem::take(&mut out.shapes);
            out.drop_without_applying_deltas();
        }
        (actions, shapes)
    }

    fn click_at(at: Pos2) -> Vec<Vec<egui::Event>> {
        click_with_button(at, egui::PointerButton::Primary)
    }

    fn click_with_button(at: Pos2, mouse_button: egui::PointerButton) -> Vec<Vec<egui::Event>> {
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: mouse_button,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        vec![
            vec![egui::Event::PointerMoved(at)],
            vec![button(true)],
            vec![button(false)],
            vec![],
        ]
    }

    /// Frames of the sidebar with `events`, `restart` as the Restart note's flag.
    fn frames_restart(
        ctx: &egui::Context,
        tree: &Tree,
        machines: &[MachineView],
        state: &mut SidebarState,
        restart: bool,
        events: Vec<Vec<egui::Event>>,
    ) -> (Vec<SidebarAction>, Vec<egui::epaint::ClippedShape>) {
        let (mut actions, mut shapes) = (Vec::new(), Vec::new());
        for events in events {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(260.0, 700.0))),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                actions.extend(show(ui, tree, machines, state, None, &[], restart));
            });
            shapes = std::mem::take(&mut out.shapes);
            out.drop_without_applying_deltas();
        }
        (actions, shapes)
    }

    #[test]
    fn version_text_names_the_build() {
        let id = vilicus_build::BuildId::parse("20261126T083246Z-705e5cf").unwrap();
        let published = vilicus_build::Build {
            id: id.clone(),
            published: true,
        };
        assert_eq!(
            version_text(Some(&published)),
            "Version 2026-11-26 08:32 705e5cf"
        );
        let plain = vilicus_build::Build {
            id,
            published: false,
        };
        assert_eq!(
            version_text(Some(&plain)),
            "Version 2026-11-26 08:32 705e5cf (not published)"
        );
        assert_eq!(version_text(None), "Development build");
    }

    #[test]
    fn the_version_shows_at_the_bottom_under_the_machines() {
        let ctx = egui::Context::default();
        let (tree, machines) = sample();
        let mut state = state_for(&machines);
        let (_, shapes) = frames_restart(
            &ctx,
            &tree,
            &machines,
            &mut state,
            false,
            vec![vec![], vec![]],
        );
        // Tests have no build stamp.
        let machine = find_text(&shapes, "This PC").expect("a machine row");
        let version = find_text(&shapes, "Development build").expect("the version line");
        assert!(version.min.y > machine.max.y, "under the last machine");
        assert!(version.max.y <= 700.0, "on the screen (260 × 700)");
    }

    #[test]
    fn a_failed_update_shows_under_its_machine() {
        let ctx = egui::Context::default();
        let (tree, mut machines) = sample();
        let failed = vilicus_client::FailedUpdate {
            build: "20261125T120000Z-abc1234".into(),
            reason: "didn't come up within 30 s".into(),
        };
        machines[0].update_note = crate::tree::update_note(Some(&failed));
        let mut state = state_for(&machines);
        let (_, shapes) = frames_restart(
            &ctx,
            &tree,
            &machines,
            &mut state,
            false,
            vec![vec![], vec![]],
        );
        assert!(
            find_text(
                &shapes,
                "update to 2026-11-25 12:00 abc1234 failed: didn't come up within 30 s"
            )
            .is_some()
        );
        assert!(find_text(&shapes, "Vilicus was updated").is_none());
        assert!(find_text(&shapes, "Restart").is_none());
    }

    #[test]
    fn the_restart_note_shows_and_its_button_asks_to_restart() {
        let ctx = egui::Context::default();
        let (tree, machines) = sample();
        let mut state = state_for(&machines);
        let (_, shapes) = frames_restart(
            &ctx,
            &tree,
            &machines,
            &mut state,
            true,
            vec![vec![], vec![]],
        );
        assert!(find_text(&shapes, "Vilicus was updated").is_some());
        let button = find_text(&shapes, "Restart").expect("Restart is drawn");
        let (actions, _) = frames_restart(
            &ctx,
            &tree,
            &machines,
            &mut state,
            true,
            click_at(button.center()),
        );
        assert!(matches!(actions.as_slice(), [SidebarAction::Restart]));
    }

    #[test]
    fn the_feed_row_shows_the_open_count() {
        use vilicus_client::{FeedAuthor, FeedEntry, FeedKind, NeedsYouState};
        let open = |n: u128| FeedEntry {
            id: Uuid::from_u128(n),
            at: n as u64,
            project: None,
            author: FeedAuthor::Root,
            kind: FeedKind::NeedsYou,
            text: "q".into(),
            task: None,
            links: vec![],
            session: None,
            needs_you: Some(NeedsYouState::Open),
        };
        let ctx = egui::Context::default();
        let (tree, mut machines) = sample();
        // A helper without controllers has no feed: no row.
        let mut state = state_for(&machines);
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![], vec![]]);
        assert!(find_text(&shapes, "Feed").is_none());
        machines[0].controllers_feature = true;
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![], vec![]]);
        assert!(
            find_text(&shapes, "Feed").is_some(),
            "no entries: plain row"
        );
        // The same entry on two machines counts once.
        machines[0].feed = vec![open(1), open(2)];
        machines[1].controllers_feature = true;
        machines[1].feed = vec![open(2)];
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![], vec![]]);
        let row = find_text(&shapes, "Feed (2)").expect("the row shows the open count");
        let (actions, _) = frames_with(&ctx, &tree, &machines, &mut state, click_at(row.center()));
        assert!(
            matches!(actions.as_slice(), [SidebarAction::SelectFeed]),
            "{actions:?}"
        );
    }

    #[test]
    fn plus_task_opens_the_form_and_start_asks_for_the_session() {
        let ctx = egui::Context::default();
        let (tree, machines) = sample();
        let mut state = SidebarState {
            shell_forms: machines.iter().map(|_| ShellForm::default()).collect(),
            ..SidebarState::default()
        };
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![]]);
        let plus = find_text(&shapes, "+").expect("+ is drawn");
        let (actions, shapes) =
            frames_with(&ctx, &tree, &machines, &mut state, click_at(plus.center()));
        assert!(actions.is_empty());
        assert_eq!(state.task_form.open, Some(FormId::NewTask("acme".into())));
        assert_eq!(state.task_form.machine, 0);

        // Start without a name: the task is called ".".
        let start = find_text(&shapes, "Start").expect("Start is drawn");
        let (actions, _) =
            frames_with(&ctx, &tree, &machines, &mut state, click_at(start.center()));
        assert!(
            matches!(
                actions.as_slice(),
                [SidebarAction::StartTask { machine: 0, project, task, .. }]
                    if project == "Acme" && task == "."
            ),
            "{actions:?}"
        );
        assert_eq!(state.task_form.error, None);

        let name = find_text(&shapes, "Task name (default: .)").expect("the name field's hint");
        let mut typing = click_at(name.center());
        typing.push(vec![egui::Event::Text("Login bug".into())]);
        typing.push(vec![]);
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, typing);
        assert_eq!(state.task_form.task, "Login bug");
        let start = find_text(&shapes, "Start").expect("Start is drawn");
        let (actions, _) =
            frames_with(&ctx, &tree, &machines, &mut state, click_at(start.center()));
        match actions.as_slice() {
            [
                SidebarAction::StartTask {
                    machine: 0,
                    project,
                    task,
                    launch: TaskLaunch::Command(command),
                    form: FormId::NewTask(key),
                },
            ] => {
                assert_eq!(
                    (
                        project.as_str(),
                        task.as_str(),
                        command.as_str(),
                        key.as_str()
                    ),
                    ("Acme", "Login bug", "claude", "acme")
                );
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(state.task_form.error, None);
        assert_eq!(
            state.commands.get("acme").map(String::as_str),
            Some("claude")
        );
    }

    fn claude_info(state: vilicus_client::ClaudeState) -> vilicus_client::ClaudeInfo {
        vilicus_client::ClaudeInfo {
            parent: None,
            role: vilicus_client::ClaudeRole::Worker,
            state,
            stuck: false,
            changed_at: 0,
            turns: 0,
            last_reply: None,
            carry_ons: 0,
            delivery: None,
            queued: vec![],
            waiting: None,
        }
    }

    /// Opens "+ Task" of Acme, types the task name `Login bug`, and returns the shapes of the
    /// frame after, with the form open.
    fn open_form_with_name(
        ctx: &egui::Context,
        tree: &Tree,
        machines: &[MachineView],
        state: &mut SidebarState,
    ) -> Vec<egui::epaint::ClippedShape> {
        let (_, shapes) = frames_with(ctx, tree, machines, state, vec![vec![]]);
        let plus = find_text(&shapes, "+").expect("+ is drawn");
        let (_, shapes) = frames_with(ctx, tree, machines, state, click_at(plus.center()));
        let name = find_text(&shapes, "Task name (default: .)").expect("the name field's hint");
        let mut typing = click_at(name.center());
        typing.push(vec![egui::Event::Text("Login bug".into())]);
        typing.push(vec![]);
        frames_with(ctx, tree, machines, state, typing).1
    }

    #[test]
    fn the_task_form_starts_claude_by_default_with_skip_permissions() {
        let ctx = egui::Context::default();
        let (tree, mut machines) = sample();
        machines[0].controllers_feature = true;
        let mut state = state_for(&machines);
        let shapes = open_form_with_name(&ctx, &tree, &machines, &mut state);
        assert!(find_text(&shapes, "Claude").is_some(), "the Claude option");
        assert!(
            find_text(&shapes, "Command").is_some(),
            "the Command option"
        );
        assert!(find_text(&shapes, "Skip permissions").is_some());
        assert!(find_text(&shapes, "First prompt").is_some());
        assert!(find_text(&shapes, "claude").is_none(), "no command field");
        let start = find_text(&shapes, "Start").expect("Start is drawn");
        let (actions, _) =
            frames_with(&ctx, &tree, &machines, &mut state, click_at(start.center()));
        match actions.as_slice() {
            [
                SidebarAction::StartTask {
                    task,
                    launch: TaskLaunch::Claude(claude),
                    ..
                },
            ] => {
                assert_eq!(task, "Login bug");
                assert_eq!(
                    claude,
                    &vilicus_client::ClaudeSpawn {
                        skip_permissions: true,
                        prompt: None,
                        args: String::new(),
                        from: None,
                    }
                );
            }
            other => panic!("{other:?}"),
        }
        // Claude's start is not the project's remembered command.
        assert_eq!(state.commands.get("acme"), None);
    }

    #[test]
    fn codex_tasks_skip_permissions_by_default() {
        let ctx = egui::Context::default();
        let (tree, mut machines) = sample();
        machines[0].controllers_feature = true;
        machines[0].codex_sessions = true;
        let mut state = state_for(&machines);
        let shapes = open_form_with_name(&ctx, &tree, &machines, &mut state);
        let codex = find_text(&shapes, "Codex").unwrap();
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, click_at(codex.center()));
        assert!(state.task_form.skip_permissions);
        assert!(state.task_form.codex_skip_permissions);
        let start = find_text(&shapes, "Start").unwrap();
        let skip = find_text(&shapes, "Skip permissions").unwrap();
        let started = |actions: &[SidebarAction]| match actions {
            [
                SidebarAction::StartTask {
                    launch:
                        TaskLaunch::Codex(CodexSpawn {
                            skip_permissions, ..
                        }),
                    ..
                },
            ] => Some(*skip_permissions),
            _ => None,
        };
        let (actions, _) =
            frames_with(&ctx, &tree, &machines, &mut state, click_at(start.center()));
        assert_eq!(started(&actions), Some(true), "{actions:?}");
        // Unticked, Codex uses its own approvals and sandbox.
        frames_with(&ctx, &tree, &machines, &mut state, click_at(skip.center()));
        let (actions, _) =
            frames_with(&ctx, &tree, &machines, &mut state, click_at(start.center()));
        assert_eq!(started(&actions), Some(false), "{actions:?}");
        assert!(!state.commands.contains_key("acme"));
        machines[0].codex_sessions = false;
        let (actions, _) =
            frames_with(&ctx, &tree, &machines, &mut state, click_at(start.center()));
        assert!(actions.is_empty());
        assert!(state.task_form.error.as_deref().unwrap().contains("Codex"));
    }

    #[test]
    fn the_task_form_offers_only_a_command_without_controllers() {
        let ctx = egui::Context::default();
        let (tree, machines) = sample();
        assert!(!machines[0].controllers_feature);
        let mut state = state_for(&machines);
        let shapes = open_form_with_name(&ctx, &tree, &machines, &mut state);
        assert!(find_text(&shapes, "Claude").is_none(), "no Claude option");
        assert!(find_text(&shapes, "Skip permissions").is_none());
        assert!(find_text(&shapes, "claude").is_some(), "the command field");
        let start = find_text(&shapes, "Start").expect("Start is drawn");
        let (actions, _) =
            frames_with(&ctx, &tree, &machines, &mut state, click_at(start.center()));
        match actions.as_slice() {
            [
                SidebarAction::StartTask {
                    launch: TaskLaunch::Command(command),
                    ..
                },
            ] => {
                assert_eq!(command, "claude");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_claude_session_row_shows_its_state() {
        use vilicus_client::ClaudeState as S;
        let ctx = egui::Context::default();
        let (mut tree, mut machines) = sample();
        machines[0].controllers_feature = true;
        let sessions = &mut tree.projects[0].tasks[0].sessions;
        sessions[0].info.claude = Some(claude_info(S::Working));
        sessions[1].info.claude = Some(claude_info(S::Waiting));
        let mut state = state_for(&machines);
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![]]);
        assert!(circle_fills(&shapes, 4.0).contains(&color(theme::ACCENT)));
        assert!(find_text(&shapes, "⚠").is_some(), "Waiting's mark");
        assert!(find_text(&shapes, "○").is_none());
    }

    fn circle_fills(shapes: &[egui::epaint::ClippedShape], radius: f32) -> Vec<Color32> {
        fn collect(shape: &egui::Shape, radius: f32, fills: &mut Vec<Color32>) {
            match shape {
                egui::Shape::Circle(c) if c.radius == radius => fills.push(c.fill),
                egui::Shape::Vec(v) => v.iter().for_each(|s| collect(s, radius, fills)),
                _ => {}
            }
        }
        let mut fills = Vec::new();
        for s in shapes {
            collect(&s.shape, radius, &mut fills);
        }
        fills
    }

    #[test]
    fn the_sidebar_and_rail_dots_follow_shell_activity() {
        let (mut tree, machines) = sample();
        let sessions = &mut tree.projects[0].tasks[0].sessions;
        sessions[0].info.busy = Some(true);
        sessions[1].info.busy = Some(false);
        let mut state = state_for(&machines);
        let ctx = egui::Context::default();
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![]]);
        let sidebar = circle_fills(&shapes, 4.0);
        let out = ctx.run_ui(Default::default(), |ui| {
            show_rail(ui, &tree, &machines, &mut state, None);
        });
        let rail = circle_fills(&out.shapes, 4.5);
        out.drop_without_applying_deltas();
        for rgb in [theme::ACCENT, theme::RUNNING, theme::TEXT_DIM] {
            assert!(sidebar.contains(&color(rgb)));
            assert!(rail.contains(&color(rgb)));
        }
    }

    fn right_click_at(at: Pos2) -> Vec<Vec<egui::Event>> {
        click_with_button(at, egui::PointerButton::Secondary)
    }

    fn state_for(machines: &[MachineView]) -> SidebarState {
        SidebarState {
            shell_forms: machines.iter().map(|_| ShellForm::default()).collect(),
            ..SidebarState::default()
        }
    }

    #[test]
    fn dragging_the_sidebar_edge_resizes_it_and_unfolding_restores_its_width() {
        let ctx = egui::Context::default();
        let (tree, machines) = sample();
        let mut state = state_for(&machines);
        let mut frame = |folded, events| {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 700.0))),
                events,
                ..Default::default()
            };
            let mut width = 0.0;
            ctx.run_ui(raw, |ui| {
                let response = panel(folded, ui.available_width()).show(ui, |ui| {
                    if folded {
                        show_rail(ui, &tree, &machines, &mut state, None);
                    } else {
                        show(ui, &tree, &machines, &mut state, None, &[], false);
                    }
                });
                width = response.response.rect.width();
            })
            .drop_without_applying_deltas();
            width
        };
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let initial = frame(false, vec![]);
        assert_eq!(initial, theme::SIDEBAR_WIDTH);
        let edge = pos2(initial, 300.0);
        frame(
            false,
            vec![egui::Event::PointerMoved(edge), button(edge, true)],
        );
        for x in [400.0, 240.0] {
            assert_eq!(
                frame(false, vec![egui::Event::PointerMoved(pos2(x, edge.y))]),
                x
            );
        }
        frame(false, vec![button(pos2(240.0, edge.y), false)]);
        assert_eq!(frame(true, vec![]), theme::RAIL_WIDTH);
        assert_eq!(frame(false, vec![]), 240.0);
    }

    #[test]
    fn title_and_toolbar_fit_side_by_side_within_the_panel_margins() {
        let ctx = egui::Context::default();
        let (tree, machines) = sample();
        let mut state = state_for(&machines);
        let mut content = Rect::NOTHING;
        let bounds = button_bounds(&ctx, vec2(theme::SIDEBAR_MIN_WIDTH, 700.0), |ui| {
            Frame::new().inner_margin(12).show(ui, |ui| {
                content = ui.available_rect_before_wrap();
                show(ui, &tree, &machines, &mut state, None, &[], false);
            });
        });
        let row = [
            "Vilicus",
            "Performance",
            "Hide project names",
            "Reload",
            "«",
        ]
        .map(|name| bounds[name]);
        let middle = row[0].center().y;
        for rect in row {
            assert!(content.contains_rect(rect));
            assert!(rect.top() <= middle && middle <= rect.bottom());
        }
        assert!(row.windows(2).all(|pair| pair[0].right() <= pair[1].left()));
    }

    #[test]
    fn hide_names_button_masks_projects_and_preserves_task_targets() {
        let ctx = egui::Context::default();
        let (mut tree, machines) = sample();
        tree.projects[0].tasks[0].sessions[0].info.title = "ACME build".into();
        let mut state = state_for(&machines);
        let buttons = button_bounds(&ctx, vec2(260.0, 700.0), |ui| {
            show(ui, &tree, &machines, &mut state, None, &[], false);
        });
        let eye = buttons["Hide project names"].center();
        let mut draw = |events| frames_with(&ctx, &tree, &machines, &mut state, events).1;
        let shapes = draw(vec![vec![]]);
        assert!(find_text(&shapes, "Acme").is_some());
        let shapes = draw(click_at(eye));
        for raw in [
            "Acme",
            "old-client",
            "ACME build · Remote PC",
            "Project 1",
            "Project 2",
        ] {
            assert!(find_text(&shapes, raw).is_none());
        }
        assert!(find_text(&shapes, "build · Remote PC").is_some());
        assert_eq!(
            rail_tooltip(&ctx, Some(("Acme", "Login bug")), "fix Acme", "Remote PC"),
            "Login bug › fix · Remote PC"
        );
        let task = find_text(&shapes, "+").unwrap();
        draw(click_at(task.center()));
        let shapes = draw(click_at(eye));
        assert!(find_text(&shapes, "Acme").is_some());
        assert_eq!(state.task_form.project, "Acme");
        assert!(!state.hide_project_names);
    }

    #[test]
    fn plus_project_and_the_project_menu_ask_the_app() {
        let ctx = egui::Context::default();
        let (tree, machines) = sample();
        let mut state = state_for(&machines);
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![]]);
        let plus = find_text(&shapes, "+ Project").expect("+ Project is drawn");
        let (actions, _) = frames_with(&ctx, &tree, &machines, &mut state, click_at(plus.center()));
        assert!(
            matches!(
                actions.as_slice(),
                [SidebarAction::Project(ProjectAction::Open(None))]
            ),
            "{actions:?}"
        );

        // "⋯" (only on the defined project) opens Edit and Remove.
        let more = find_text(&shapes, "⋯").expect("⋯ is drawn");
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, click_at(more.center()));
        let edit = find_text(&shapes, "Edit").expect("Edit is offered");
        assert!(find_text(&shapes, "Remove").is_some());
        let (actions, _) = frames_with(&ctx, &tree, &machines, &mut state, click_at(edit.center()));
        match actions.as_slice() {
            [SidebarAction::Project(ProjectAction::Open(Some(key)))] => assert_eq!(key, "acme"),
            other => panic!("{other:?}"),
        }

        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, click_at(more.center()));
        let remove = find_text(&shapes, "Remove").expect("Remove is offered");
        let (actions, _) = frames_with(
            &ctx,
            &tree,
            &machines,
            &mut state,
            click_at(remove.center()),
        );
        match actions.as_slice() {
            [SidebarAction::Project(ProjectAction::Remove(key))] => assert_eq!(key, "acme"),
            other => panic!("{other:?}"),
        }
    }

    fn with_invoices() -> (Tree, Vec<MachineView>) {
        let (mut tree, machines) = sample();
        tree.projects[0].tasks.push(TaskNode {
            name: "Invoices".into(),
            sessions: vec![at(0, 9)],
        });
        (tree, machines)
    }

    #[test]
    fn a_task_with_one_session_is_one_row() {
        let ctx = egui::Context::default();
        let (tree, machines) = with_invoices();
        let mut state = state_for(&machines);
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![]]);
        let row = find_text(&shapes, "Invoices · Remote PC").expect("combined task and session");
        assert!(find_text(&shapes, "Invoices").is_none());
        assert!(find_text(&shapes, "Login bug").is_some());
        // The two Login bug sessions and the plain shell still have their own rows.
        assert_eq!(shapes_text_count(&shapes, "claude · Remote PC"), 3);
        let id = tree.projects[0].tasks[1].sessions[0].info.id;
        let (actions, _) = frames_with(&ctx, &tree, &machines, &mut state, click_at(row.center()));
        assert!(
            matches!(actions.as_slice(), [SidebarAction::Select(0, selected)] if *selected == id)
        );
    }

    #[test]
    fn middle_click_requests_close_for_the_clicked_session_even_when_offline() {
        let ctx = egui::Context::default();
        let (tree, mut machines) = with_invoices();
        let mut state = state_for(&machines);
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![]]);
        let row = find_text(&shapes, "Invoices · Remote PC").unwrap();
        let click = || click_with_button(row.center(), egui::PointerButton::Middle);
        let id = tree.projects[0].tasks[1].sessions[0].info.id;
        let (actions, _) = frames_with(&ctx, &tree, &machines, &mut state, click());
        assert!(matches!(actions.as_slice(), [SidebarAction::Close(0, target)] if *target == id));

        machines[0].online = false;
        let (actions, _) = frames_with(&ctx, &tree, &machines, &mut state, click());
        assert!(matches!(actions.as_slice(), [SidebarAction::Close(0, target)] if *target == id));
    }

    #[test]
    fn plus_session_on_a_one_session_row_opens_its_form() {
        let ctx = egui::Context::default();
        let (tree, machines) = with_invoices();
        let mut state = state_for(&machines);
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![]]);
        let row = find_text(&shapes, "Invoices · Remote PC").unwrap();
        assert!(find_text(&shapes, "+ Session").is_none());
        let (_, shapes) = frames_with(
            &ctx,
            &tree,
            &machines,
            &mut state,
            vec![vec![egui::Event::PointerMoved(row.center())], vec![]],
        );
        let add = find_text(&shapes, "+ Session").unwrap();
        let (actions, _) = frames_with(&ctx, &tree, &machines, &mut state, click_at(add.center()));
        assert!(actions.is_empty());
        assert_eq!(
            state.task_form.open,
            Some(FormId::NewSession("acme".into(), "Invoices".into()))
        );
        let (_, shapes) = frames_with(
            &ctx,
            &tree,
            &machines,
            &mut state,
            vec![vec![egui::Event::PointerMoved(Pos2::ZERO)], vec![]],
        );
        assert!(find_text(&shapes, "+ Session").is_some());
    }

    #[test]
    fn a_one_session_rows_menu_offers_rename_and_move() {
        let ctx = egui::Context::default();
        let (tree, machines) = with_invoices();
        let mut state = state_for(&machines);
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![]]);
        let row = find_text(&shapes, "Invoices · Remote PC").unwrap();
        let (_, shapes) = frames_with(
            &ctx,
            &tree,
            &machines,
            &mut state,
            right_click_at(row.center()),
        );
        assert!(find_text(&shapes, "Move to task…").is_some());
        let rename = find_text(&shapes, "Rename task…").unwrap();
        let (_, shapes) = frames_with(
            &ctx,
            &tree,
            &machines,
            &mut state,
            click_at(rename.center()),
        );
        assert!(
            state
                .label_edit
                .as_ref()
                .unwrap()
                .renames("acme", "Invoices")
        );
        assert!(find_text(&shapes, "Invoices · Remote PC").is_none());
    }

    #[test]
    fn a_one_session_task_that_exited_shows_so() {
        let ctx = egui::Context::default();
        let (mut tree, machines) = with_invoices();
        tree.projects[0].tasks[1].sessions[0].info.status = SessionStatus::Exited { code: 0 };
        let (_, shapes) = frames_with(
            &ctx,
            &tree,
            &machines,
            &mut state_for(&machines),
            vec![vec![]],
        );
        assert!(find_text(&shapes, "Invoices · Remote PC · exited").is_some());
    }

    #[test]
    fn a_project_sessions_menu_renames_its_task_and_moves_the_session() {
        let ctx = egui::Context::default();
        let (tree, machines) = with_invoices();
        let mut state = state_for(&machines);
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![]]);
        // The first row is Acme › Login bug's first session.
        let row = find_text(&shapes, "claude · Remote PC").expect("the session row");
        let (actions, shapes) = frames_with(
            &ctx,
            &tree,
            &machines,
            &mut state,
            right_click_at(row.center()),
        );
        assert!(actions.is_empty());
        let rename = find_text(&shapes, "Rename task…").expect("Rename task… is offered");
        assert!(find_text(&shapes, "Move to task…").is_some());

        frames_with(
            &ctx,
            &tree,
            &machines,
            &mut state,
            click_at(rename.center()),
        );
        let edit = state.label_edit.as_mut().expect("the name field is open");
        assert!(edit.renames("acme", "Login bug"));
        assert_eq!(edit.text, "Login bug");
        edit.text = "Sign-in bug".into();
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![]]);
        let button = find_text(&shapes, "Rename").expect("the field's Rename");
        let (actions, _) = frames_with(
            &ctx,
            &tree,
            &machines,
            &mut state,
            click_at(button.center()),
        );
        match actions.as_slice() {
            [SidebarAction::Session(SessionAction::RenameTask { project, task, to })] => {
                assert_eq!(
                    (project.as_str(), task.as_str(), to.as_str()),
                    ("acme", "Login bug", "Sign-in bug")
                );
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(state.label_edit, None);

        // Move to another task of the project...
        let (_, shapes) = frames_with(
            &ctx,
            &tree,
            &machines,
            &mut state,
            right_click_at(row.center()),
        );
        let menu = find_text(&shapes, "Move to task…").unwrap();
        let mut hover = vec![vec![egui::Event::PointerMoved(menu.center())], vec![]];
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, hover.clone());
        let target = find_text(&shapes, "Invoices").expect("the other task is offered");
        assert!(find_text(&shapes, "New task…").is_some());
        // Reach the submenu without leaving the menu: along the "Move to task…" row.
        hover = vec![
            vec![egui::Event::PointerMoved(egui::pos2(
                target.center().x,
                menu.center().y,
            ))],
            vec![],
        ];
        frames_with(&ctx, &tree, &machines, &mut state, hover);
        let (actions, _) = frames_with(
            &ctx,
            &tree,
            &machines,
            &mut state,
            click_at(target.center()),
        );
        let first = tree.projects[0].tasks[0].sessions[0].info.id;
        match actions.as_slice() {
            [
                SidebarAction::Session(SessionAction::MoveTo {
                    machine: 0,
                    id,
                    task,
                }),
            ] => {
                assert_eq!((*id, task.as_str()), (first, "Invoices"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_new_task_from_the_menu_moves_the_session() {
        let ctx = egui::Context::default();
        let (tree, machines) = sample();
        let mut state = state_for(&machines);
        let first = tree.projects[0].tasks[0].sessions[0].info.id;
        state.label_edit = Some(LabelEdit::new_task("acme", 0, first));
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![], vec![]]);
        assert!(
            find_text(&shapes, "New task name").is_some(),
            "the field's hint"
        );
        // An empty name says why and sends nothing.
        let button = find_text(&shapes, "Move").expect("the field's Move");
        let (actions, _) = frames_with(
            &ctx,
            &tree,
            &machines,
            &mut state,
            click_at(button.center()),
        );
        assert!(actions.is_empty());
        let edit = state.label_edit.as_mut().unwrap();
        assert_eq!(edit.error.as_deref(), Some("Name the task"));
        edit.text = "Invoices".into();
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![]]);
        let button = find_text(&shapes, "Move").unwrap();
        let (actions, _) = frames_with(
            &ctx,
            &tree,
            &machines,
            &mut state,
            click_at(button.center()),
        );
        assert!(
            matches!(
                actions.as_slice(),
                [SidebarAction::Session(SessionAction::MoveTo { machine: 0, id, task })]
                    if *id == first && task == "Invoices"
            ),
            "{actions:?}"
        );
        assert_eq!(state.label_edit, None);

        // A field whose session left the tree closes.
        state.label_edit = Some(LabelEdit::new_task("acme", 0, Uuid::from_u128(999)));
        frames_with(&ctx, &tree, &machines, &mut state, vec![vec![]]);
        assert_eq!(state.label_edit, None);
    }

    #[test]
    fn the_name_field_keeps_the_keyboard_while_plus_session_shows_above_it() {
        let ctx = egui::Context::default();
        let (tree, machines) = sample();
        let mut state = state_for(&machines);
        let first = tree.projects[0].tasks[0].sessions[0].info.id;
        state.label_edit = Some(LabelEdit::new_task("acme", 0, first));
        let typing = |text: &str| vec![vec![egui::Event::Text(text.into())], vec![]];
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![], vec![]]);
        frames_with(&ctx, &tree, &machines, &mut state, typing("Inv"));
        assert_eq!(state.label_edit.as_ref().unwrap().text, "Inv");

        // Hovering the task row shows its "+ Session" above the field.
        let task = find_text(&shapes, "Login bug").expect("the task row");
        let hover = vec![vec![egui::Event::PointerMoved(task.center())], vec![]];
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, hover);
        assert!(find_text(&shapes, "+ Session").is_some());
        frames_with(&ctx, &tree, &machines, &mut state, typing("oices"));
        assert_eq!(state.label_edit.as_ref().unwrap().text, "Invoices");
    }

    #[test]
    fn plain_sessions_have_no_menu() {
        let ctx = egui::Context::default();
        let (tree, machines) = sample();
        let mut state = state_for(&machines);
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![]]);
        let row = find_text(&shapes, "claude · This PC · exited").expect("an other session");
        let (_, shapes) = frames_with(
            &ctx,
            &tree,
            &machines,
            &mut state,
            right_click_at(row.center()),
        );
        assert!(find_text(&shapes, "Rename task…").is_none());
        assert!(find_text(&shapes, "Move to task…").is_none());
    }

    #[test]
    fn the_sidebar_draws_a_tree_without_panicking() {
        let ctx = egui::Context::default();
        let (tree, machines) = sample();
        let mut state = SidebarState {
            shell_forms: machines.iter().map(|_| ShellForm::default()).collect(),
            ..SidebarState::default()
        };
        assert!(frame(&ctx, &tree, &machines, &mut state).is_empty());
        assert!(frame(&ctx, &tree, &machines, &mut state).is_empty());

        // With the forms open, folded projects, and a form whose project left the tree.
        state.shell_forms[1].open = true;
        state.collapsed.insert("old-client".into());
        state.open_task_form(FormId::NewTask("acme".into()), "Acme", "", 0);
        state.task_form.error =
            Some("direnv isn't installed on Remote PC (project Acme uses it)".into());
        assert!(frame(&ctx, &tree, &machines, &mut state).is_empty());
        state.open_task_form(
            FormId::NewSession("acme".into(), "Login bug".into()),
            "Acme",
            "Login bug",
            0,
        );
        state.started(
            FormId::NewSession("acme".into(), "Login bug".into()),
            0,
            1,
            None,
        );
        assert!(frame(&ctx, &tree, &machines, &mut state).is_empty());
        // Folded, the "+ Session" form moves under the project's header.
        state.collapsed.insert("acme".into());
        assert!(frame(&ctx, &tree, &machines, &mut state).is_empty());
        state.open_task_form(FormId::NewTask("gone".into()), "Gone", "", 0);
        assert!(frame(&ctx, &tree, &machines, &mut state).is_empty());
        assert!(frame(&ctx, &Tree::default(), &[], &mut SidebarState::default()).is_empty());
    }

    #[test]
    fn rail_tooltips() {
        assert_eq!(
            rail_tooltip(
                &egui::Context::default(),
                Some(("Acme", "Login bug")),
                "fix",
                "Remote PC"
            ),
            "Acme › Login bug › fix · Remote PC"
        );
        assert_eq!(
            rail_tooltip(&egui::Context::default(), None, "fix", "Remote PC"),
            "fix · Remote PC"
        );
    }

    #[test]
    fn rail_warning_lists_offline_and_locked_machines() {
        let mut active = machine("Laptop", true, true);
        active.conn = ConnState::Connected {
            hostname: "laptop".into(),
            desktop: DesktopState::Active,
        };
        let locked = machine("Remote PC", true, true);
        let offline = machine("Build box", false, true);
        assert_eq!(rail_warning(&[]), None);
        assert_eq!(rail_warning(std::slice::from_ref(&active)), None);
        let warning = rail_warning(&[active, locked, offline]).expect("two problems");
        assert_eq!(
            warning,
            "Remote PC: Desktop locked — agents can't see the screen\n\
             Build box: offline (connection refused)"
        );
    }

    #[test]
    fn the_rail_unfolds_and_shows_the_warning() {
        let ctx = egui::Context::default();
        let (tree, machines) = sample();
        let mut state = state_for(&machines);
        state.rail_folded = true;
        let draw = |state: &mut SidebarState, frames: Vec<Vec<egui::Event>>| {
            let (mut actions, mut shapes) = (Vec::new(), Vec::new());
            for events in frames {
                let raw = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(
                        Pos2::ZERO,
                        vec2(theme::RAIL_WIDTH, 500.0),
                    )),
                    events,
                    ..Default::default()
                };
                let mut out = ctx.run_ui(raw, |ui| {
                    actions.extend(show_rail(ui, &tree, &machines, state, None));
                });
                shapes = std::mem::take(&mut out.shapes);
                out.drop_without_applying_deltas();
            }
            (actions, shapes)
        };
        let (_, shapes) = draw(&mut state, vec![vec![]]);
        assert!(find_text(&shapes, "⚠").is_some(), "This PC is offline");
        let rail_buttons = |state: &mut SidebarState| {
            button_bounds(&ctx, vec2(theme::RAIL_WIDTH, 500.0), |ui| {
                show_rail(ui, &tree, &machines, state, None);
            })
        };
        let buttons = rail_buttons(&mut state);
        let (actions, _) = draw(&mut state, click_at(buttons["Performance"].center()));
        assert!(matches!(actions.as_slice(), [SidebarAction::Performance]));
        let (_, shapes) = draw(&mut state, click_at(buttons["Hide project names"].center()));
        assert!(state.hide_project_names);
        assert!(rail_buttons(&mut state).contains_key("Show project names"));
        let unfold = find_text(&shapes, "»").expect("» is drawn");
        let (actions, _) = draw(&mut state, click_at(unfold.center()));
        assert!(actions.is_empty());
        assert!(!state.rail_folded, "» unfolds");
    }
    // The machine network.

    fn member_pc(members: usize) -> MachineView {
        let mut v = machine("This PC", true, true);
        v.net.id = Some(Uuid::from_u128(1));
        v.net.members = members;
        v.net.member = true;
        v
    }

    fn request(n: u128, name: &str, code: &str) -> vilicus_client::JoinRequestInfo {
        vilicus_client::JoinRequestInfo {
            id: Uuid::from_u128(n),
            name: name.into(),
            code: code.into(),
            rejoin: false,
        }
    }

    /// Two drawn frames of the machines, then a click on `text`.
    fn click_text(
        ctx: &egui::Context,
        machines: &[MachineView],
        state: &mut SidebarState,
        text: &str,
    ) -> (Vec<SidebarAction>, Vec<egui::epaint::ClippedShape>) {
        let tree = Tree::default();
        let (_, shapes) = frames_with(ctx, &tree, machines, state, vec![vec![], vec![]]);
        let at = find_text(&shapes, text).unwrap_or_else(|| panic!("{text:?} is not drawn"));
        frames_with(ctx, &tree, machines, state, click_at(at.center()))
    }

    fn drawn(
        ctx: &egui::Context,
        machines: &[MachineView],
        state: &mut SidebarState,
    ) -> Vec<egui::epaint::ClippedShape> {
        frames_with(ctx, &Tree::default(), machines, state, vec![vec![], vec![]]).1
    }

    #[test]
    fn offline_reason_opens_from_the_status_dot() {
        let ctx = egui::Context::default();
        let machines = vec![machine("Office", false, true)];
        let mut state = state_for(&machines);
        let shapes = drawn(&ctx, &machines, &mut state);
        let reason = "Offline: connection refused";
        assert!(find_text(&shapes, "Office").is_some());
        assert!(find_text(&shapes, reason).is_none());
        let buttons = button_bounds(&ctx, vec2(260.0, 700.0), |ui| {
            show(
                ui,
                &Tree::default(),
                &machines,
                &mut state,
                None,
                &[],
                false,
            );
        });
        let dot = buttons["Connection status for Office"].center();
        let (_, shapes) = frames_with(&ctx, &Tree::default(), &machines, &mut state, click_at(dot));
        assert!(find_text(&shapes, reason).is_some());
    }

    #[test]
    fn collapsing_computers_reclaims_the_list_height_and_expands_again() {
        let ctx = egui::Context::default();
        let machines = vec![
            machine("Office", false, true),
            machine("Laptop", false, true),
        ];
        let mut state = state_for(&machines);
        let shapes = drawn(&ctx, &machines, &mut state);
        let header = find_text(&shapes, "▾  Computers").unwrap();
        click_text(&ctx, &machines, &mut state, "▾  Computers");
        let shapes = drawn(&ctx, &machines, &mut state);
        assert!(state.computers_collapsed);
        assert!(find_text(&shapes, "Office").is_none());
        assert!(find_text(&shapes, "▴  Computers").unwrap().top() > header.bottom());
        click_text(&ctx, &machines, &mut state, "▴  Computers");
        let shapes = drawn(&ctx, &machines, &mut state);
        assert!(!state.computers_collapsed);
        assert!(find_text(&shapes, "Office").is_some());
        assert!(find_text(&shapes, "Laptop").is_some());
    }

    #[test]
    fn a_join_request_shows_with_its_code_and_buttons() {
        let ctx = egui::Context::default();
        let mut machines = vec![member_pc(1)];
        machines[0].net.requests = vec![request(9, "Laptop", "123456")];
        let mut state = state_for(&machines);
        let shapes = drawn(&ctx, &machines, &mut state);
        assert!(
            find_text(&shapes, "Laptop wants to join · code 123 456").is_some(),
            "the request line"
        );
        assert!(find_text(&shapes, "Deny").is_some());
        let (actions, _) = click_text(&ctx, &machines, &mut state, "Approve");
        match actions.as_slice() {
            [SidebarAction::Approve(0, id)] => assert_eq!(*id, Uuid::from_u128(9)),
            other => panic!("{other:?}"),
        }
        let (actions, _) = click_text(&ctx, &machines, &mut state, "Deny");
        match actions.as_slice() {
            [SidebarAction::Deny(0, id)] => assert_eq!(*id, Uuid::from_u128(9)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_request_from_a_machine_that_is_back_says_again_and_shows_once() {
        let ctx = egui::Context::default();
        let mut machines = vec![member_pc(2), machine("Remote", true, true)];
        let mut asked = request(9, "Laptop", "123456");
        asked.rejoin = true;
        // Two machines report the same request: one line.
        machines[0].net.requests = vec![asked.clone()];
        machines[1].net.requests = vec![asked];
        let mut state = state_for(&machines);
        let shapes = drawn(&ctx, &machines, &mut state);
        assert!(find_text(&shapes, "Laptop wants to join again · code 123 456").is_some());
        let (actions, _) = click_text(&ctx, &machines, &mut state, "Approve");
        assert!(matches!(actions.as_slice(), [SidebarAction::Approve(0, _)]));
    }

    #[test]
    fn a_lone_machine_shows_find_and_join_by_address() {
        let ctx = egui::Context::default();
        let mut machines = vec![member_pc(1)];
        let mut state = state_for(&machines);
        let shapes = drawn(&ctx, &machines, &mut state);
        assert!(find_text(&shapes, "Find machines").is_some());
        assert!(find_text(&shapes, "Join by address").is_some());
        assert!(find_text(&shapes, "Ask").is_some());
        assert!(find_text(&shapes, "Nearby").is_none(), "nothing asked yet");
        let (actions, _) = click_text(&ctx, &machines, &mut state, "Find machines");
        assert!(matches!(actions.as_slice(), [SidebarAction::Discover]));

        // Join by address asks for what was typed (trimmed), and nothing for an empty field.
        let (actions, _) = click_text(&ctx, &machines, &mut state, "Ask");
        assert!(actions.is_empty(), "{actions:?}");
        state.join_address = " 10.0.0.5:7777 ".into();
        let (actions, _) = click_text(&ctx, &machines, &mut state, "Ask");
        match actions.as_slice() {
            [SidebarAction::AskToJoin(address)] => assert_eq!(address, "10.0.0.5:7777"),
            other => panic!("{other:?}"),
        }

        // The answers, grouped by tag, each with Ask to join.
        let found = |name: &str, address: &str, tag: &str| vilicus_client::NearbyMachine {
            name: name.into(),
            address: address.into(),
            tag: tag.into(),
        };
        machines[0].net.nearby = Some(vec![
            found("Office", "10.0.0.3:7777", "t1"),
            found("Desk", "10.0.0.4:7777", "t1"),
            found("Stranger", "10.0.0.8:7777", "t2"),
        ]);
        let shapes = drawn(&ctx, &machines, &mut state);
        assert!(find_text(&shapes, "Nearby").is_some());
        for name in ["Office", "Desk", "Stranger"] {
            assert!(find_text(&shapes, name).is_some(), "{name}");
        }
        let (actions, _) = click_text(&ctx, &machines, &mut state, "Ask to join");
        match actions.as_slice() {
            [SidebarAction::AskToJoin(address)] => assert_eq!(address, "10.0.0.3:7777"),
            other => panic!("{other:?}"),
        }
        machines[0].net.nearby = Some(Vec::new());
        let shapes = drawn(&ctx, &machines, &mut state);
        assert!(find_text(&shapes, "No machines found").is_some());

        // With other members it is no lone machine: no finding, no joining.
        machines[0].net.members = 2;
        let shapes = drawn(&ctx, &machines, &mut state);
        for text in ["Find machines", "Join by address", "Nearby"] {
            assert!(find_text(&shapes, text).is_none(), "{text}");
        }
    }

    #[test]
    fn the_code_step_shows_codes_match() {
        use vilicus_client::JoinProgress as P;
        let ctx = egui::Context::default();
        let mut machines = vec![member_pc(1)];
        let mut state = state_for(&machines);
        machines[0].net.join = Some(P::Code {
            code: "123456".into(),
            to: "Office".into(),
        });
        let shapes = drawn(&ctx, &machines, &mut state);
        assert!(find_text(&shapes, "Code 123 456 — compare with Office").is_some());
        assert!(
            find_text(&shapes, "Find machines").is_none(),
            "not while asking"
        );
        let (actions, _) = click_text(&ctx, &machines, &mut state, "Codes match — join");
        assert!(matches!(actions.as_slice(), [SidebarAction::ConfirmJoin]));
        let (actions, _) = click_text(&ctx, &machines, &mut state, "Cancel");
        assert!(matches!(actions.as_slice(), [SidebarAction::CancelJoin]));

        let steps = [
            (
                P::Connecting {
                    to: "10.0.0.5:7777".into(),
                },
                "Connecting to 10.0.0.5:7777…",
            ),
            (
                P::Confirmed {
                    code: "123456".into(),
                    to: "Office".into(),
                },
                "Waiting for Office to approve…",
            ),
            (P::Joined { members: 3 }, "Joined: 3 machines"),
            (
                P::Ended {
                    reason: "Denied".into(),
                },
                "Ended: Denied",
            ),
        ];
        for (progress, text) in steps {
            machines[0].net.join = Some(progress.clone());
            let shapes = drawn(&ctx, &machines, &mut state);
            assert!(find_text(&shapes, text).is_some(), "{text}");
            let asking = matches!(progress, P::Connecting { .. } | P::Confirmed { .. });
            assert_eq!(find_text(&shapes, "Cancel").is_some(), asking, "{text}");
            assert!(find_text(&shapes, "Codes match — join").is_none(), "{text}");
        }
        // Over without joining (still alone): the controls are back.
        let shapes = drawn(&ctx, &machines, &mut state);
        assert!(find_text(&shapes, "Find machines").is_some());
    }

    #[test]
    fn reset_shows_only_for_a_member() {
        for (members, reset) in [(1, false), (2, true)] {
            // A menu left open would close at the click.
            let ctx = egui::Context::default();
            let machines = vec![member_pc(members)];
            let mut state = state_for(&machines);
            let (_, shapes) = click_text(&ctx, &machines, &mut state, "⋯");
            assert!(find_text(&shapes, "Rename…").is_some(), "{members}");
            assert_eq!(
                find_text(&shapes, "Reset network…").is_some(),
                reset,
                "{members}"
            );
        }
        let ctx = egui::Context::default();
        // A machine without a network has no menu.
        let machines = vec![machine("Old", true, true)];
        let mut state = state_for(&machines);
        let shapes = drawn(&ctx, &machines, &mut state);
        assert!(find_text(&shapes, "⋯").is_none());
    }

    #[test]
    fn rename_is_offered_only_for_members() {
        // An extra (machines.toml) running a new build reports a machine id, but it is in a
        // network of its own: a rename would fail, so no menu.
        let ctx = egui::Context::default();
        let mut extra = machine("Box", true, true);
        extra.net.id = Some(Uuid::from_u128(7));
        extra.net.members = 1;
        let machines = vec![machine("This PC", true, true), extra];
        let mut state = state_for(&machines);
        let shapes = drawn(&ctx, &machines, &mut state);
        assert!(find_text(&shapes, "⋯").is_none(), "a menu for an extra");
        // A member of this computer's network has it.
        let mut machines = machines;
        machines[1].net.member = true;
        let ctx = egui::Context::default();
        let mut state = state_for(&machines);
        let (_, shapes) = click_text(&ctx, &machines, &mut state, "⋯");
        assert!(find_text(&shapes, "Rename…").is_some());
        assert!(find_text(&shapes, "Reset network…").is_none());
    }

    #[test]
    fn reset_asks_first_with_the_tray_question() {
        let ctx = egui::Context::default();
        let machines = vec![member_pc(2)];
        let mut state = state_for(&machines);
        let (_, shapes) = click_text(&ctx, &machines, &mut state, "⋯");
        let reset = find_text(&shapes, "Reset network…").expect("offered");
        let (actions, shapes) = frames_with(
            &ctx,
            &Tree::default(),
            &machines,
            &mut state,
            click_at(reset.center()),
        );
        assert!(actions.is_empty(), "not before the question is answered");
        assert!(
            find_text(&shapes, vilicus_helper::network::reset_question()).is_some(),
            "the question"
        );
        let (actions, _) = click_text(&ctx, &machines, &mut state, "Reset");
        assert!(matches!(actions.as_slice(), [SidebarAction::ResetNetwork]));
        assert!(!state.confirm_reset);
        // Cancel asks nothing.
        state.confirm_reset = true;
        let (actions, _) = click_text(&ctx, &machines, &mut state, "Cancel");
        assert!(actions.is_empty() && !state.confirm_reset);
    }

    #[test]
    fn rename_opens_a_form_that_checks_the_name() {
        let ctx = egui::Context::default();
        let machines = vec![member_pc(1)];
        let mut state = state_for(&machines);
        let (_, shapes) = click_text(&ctx, &machines, &mut state, "⋯");
        let rename = find_text(&shapes, "Rename…").expect("offered");
        frames_with(
            &ctx,
            &Tree::default(),
            &machines,
            &mut state,
            click_at(rename.center()),
        );
        let form = state.rename.as_ref().expect("the form is open");
        assert_eq!(form.text, "This PC", "starts with the current name");
        // An empty name is refused with the reason, and sends nothing.
        state.rename.as_mut().unwrap().text = "  ".into();
        let (actions, shapes) = click_text(&ctx, &machines, &mut state, "Rename");
        assert!(actions.is_empty());
        assert!(find_text(&shapes, "Name the machine").is_some());
        // A name sends the rename for this machine and closes the form.
        state.rename.as_mut().unwrap().text = " Desk ".into();
        let (actions, _) = click_text(&ctx, &machines, &mut state, "Rename");
        match actions.as_slice() {
            [SidebarAction::Rename(0, id, name)] => {
                assert_eq!(*id, Uuid::from_u128(1));
                assert_eq!(name, "Desk");
            }
            other => panic!("{other:?}"),
        }
        assert!(state.rename.is_none());
    }

    #[test]
    fn the_hover_names_the_relay_of_a_relayed_machine() {
        let mut v = machine("Office", true, true);
        assert_eq!(
            machine_hover("Connected to OFFICE", &v),
            "Connected to OFFICE"
        );
        v.via = Some("Laptop".into());
        assert_eq!(
            machine_hover("Connected to OFFICE", &v),
            "Connected to OFFICE\nvia Laptop"
        );
    }

    fn controller_info(
        project: Option<&str>,
        on: bool,
        session: Option<Uuid>,
    ) -> vilicus_client::ControllerInfo {
        vilicus_client::ControllerInfo {
            settings: vilicus_client::ControllerSettings {
                project: project.map(Into::into),
                on,
                folder: project.is_none().then(|| r"C:\Work".to_owned()),
                instructions: String::new(),
                codex_skip_permissions: false,
                provider: Default::default(),
                schedules: None,
                summary_time: "09:00".into(),
            },
            rev: 1,
            session,
            gave_up: false,
            missed_summary: false,
            factory: None,
            schedule_status: Default::default(),
            last_summary: None,
        }
    }

    /// How many painted texts are exactly `text`.
    fn shapes_text_count(shapes: &[egui::epaint::ClippedShape], text: &str) -> usize {
        fn walk(shape: &egui::Shape, text: &str) -> usize {
            match shape {
                egui::Shape::Text(t) if t.galley.job.text == text => 1,
                egui::Shape::Vec(v) => v.iter().map(|s| walk(s, text)).sum(),
                _ => 0,
            }
        }
        shapes.iter().map(|c| walk(&c.shape, text)).sum()
    }

    #[test]
    fn the_root_row_sits_under_the_feed_and_offers_set_up() {
        let ctx = egui::Context::default();
        let (tree, mut machines) = sample();
        // A helper without controllers has neither a feed nor a root controller.
        let mut state = state_for(&machines);
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![], vec![]]);
        assert!(find_text(&shapes, "◆ Root controller").is_none());
        machines[0].controllers_feature = true;
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![], vec![]]);
        let feed = find_text(&shapes, "Feed").expect("the feed row");
        let root = find_text(&shapes, "◆ Root controller").expect("the root row");
        let acme = find_text(&shapes, "Acme").expect("the first project");
        assert!(feed.bottom() <= root.top() + 1.0, "under the Feed row");
        assert!(root.bottom() <= acme.top() + 1.0, "above the projects");
        // Not running: Set up… opens the root form.
        let set_up = find_text(&shapes, "Set up…").expect("Set up…");
        let (actions, _) = frames_with(
            &ctx,
            &tree,
            &machines,
            &mut state,
            click_at(set_up.center()),
        );
        assert!(
            matches!(
                actions.as_slice(),
                [SidebarAction::Controller(
                    crate::controller_form::ControllerAction::OpenRoot
                )]
            ),
            "{actions:?}"
        );
        // Running: its state mark replaces Set up…, and a click shows its session.
        let id = Uuid::from_u128(77);
        let mut root_session = session(9, None, Some("Root controller"));
        root_session.id = id;
        root_session.claude = Some(vilicus_client::ClaudeInfo {
            role: vilicus_client::ClaudeRole::Root,
            ..claude_info(vilicus_client::ClaudeState::Working)
        });
        machines[0].sessions = vec![root_session.clone()];
        machines[0].controllers = vec![controller_info(None, true, Some(id))];
        let mut tree = tree;
        tree.other.push(SessionRef {
            machine: 0,
            info: root_session,
        });
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![], vec![]]);
        assert!(find_text(&shapes, "Set up…").is_none());
        assert!(find_text(&shapes, "◐").is_some(), "the root's mark");
        // Two Login bug sessions and one plain shell use the session title. The other
        // project session uses its task name, and the root appears only on its own row.
        assert!(find_text(&shapes, "old-client · Untitled · Remote PC").is_some());
        assert_eq!(
            shapes_text_count(&shapes, "claude · Remote PC"),
            3,
            "no plain row for the root"
        );
        let row = find_text(&shapes, "◆ Root controller · claude · Remote PC").unwrap();
        let (actions, _) = frames_with(&ctx, &tree, &machines, &mut state, click_at(row.center()));
        assert!(
            matches!(actions.as_slice(), [SidebarAction::Select(0, got)] if *got == id),
            "{actions:?}"
        );
    }

    /// Acme's tree with a `Controller` task whose session started after the other task's.
    fn tree_with_controller_task() -> (Tree, Vec<MachineView>) {
        let (mut tree, mut machines) = sample();
        machines[0].controllers_feature = true;
        let mut s = session(50, Some("Acme"), Some("Controller"));
        s.claude = Some(vilicus_client::ClaudeInfo {
            role: vilicus_client::ClaudeRole::Controller,
            ..claude_info(vilicus_client::ClaudeState::Idle)
        });
        let id = s.id;
        tree.projects[0].tasks.push(TaskNode {
            name: "Controller".into(),
            sessions: vec![SessionRef {
                machine: 0,
                info: s,
            }],
        });
        machines[0].controllers = vec![controller_info(Some("Acme"), true, Some(id))];
        (tree, machines)
    }

    #[test]
    fn project_controller_shares_its_row_with_the_current_session() {
        let ctx = egui::Context::default();
        let (mut tree, machines) = tree_with_controller_task();
        let sessions = &mut tree.projects[0].tasks.last_mut().unwrap().sessions;
        sessions[0].info.title = "Current".into();
        let current_id = sessions[0].info.id;
        let mut previous = sessions[0].clone();
        previous.info.id = Uuid::from_u128(99);
        previous.info.title = "Earlier".into();
        sessions.insert(0, previous);
        let mut state = state_for(&machines);
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![], vec![]]);
        let controller = find_text(&shapes, "Controller · Current · Remote PC")
            .expect("combined controller and session");
        assert!(find_text(&shapes, "Current · Remote PC").is_none());
        assert!(find_text(&shapes, "Earlier · Remote PC").is_some());
        let other = find_text(&shapes, "Login bug").expect("the other task");
        assert!(controller.top() < other.top(), "Controller is first");
        let (actions, _) = frames_with(
            &ctx,
            &tree,
            &machines,
            &mut state,
            click_at(controller.center()),
        );
        assert!(matches!(actions.as_slice(), [SidebarAction::Select(0, id)] if *id == current_id));
    }

    #[test]
    fn a_project_with_one_task_is_one_line() {
        let ctx = egui::Context::default();
        let (tree, machines) = sample();
        let mut state = state_for(&machines);
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![], vec![]]);
        let row = find_text(&shapes, "old-client · Untitled · Remote PC")
            .expect("project, task and session on one line");
        assert!(
            find_text(&shapes, "old-client").is_none(),
            "no header of its own"
        );
        assert!(
            find_text(&shapes, "Untitled · Remote PC").is_none(),
            "no task row"
        );
        assert!(
            find_text(&shapes, "Acme").is_some(),
            "two sessions keep the header"
        );
        let id = tree.unknown[0].tasks[0].sessions[0].info.id;
        let (actions, _) = frames_with(&ctx, &tree, &machines, &mut state, click_at(row.center()));
        assert!(matches!(actions.as_slice(), [SidebarAction::Select(0, s)] if *s == id));
        assert!(state.collapsed.is_empty(), "a click selects, never folds");
    }

    #[test]
    fn a_project_with_only_its_controller_is_one_line() {
        let ctx = egui::Context::default();
        let (mut tree, machines) = tree_with_controller_task();
        tree.projects[0].tasks.remove(0);
        let id = tree.projects[0].tasks[0].sessions[0].info.id;
        let mut state = state_for(&machines);
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![], vec![]]);
        let row = find_text(&shapes, "Acme · Controller · Remote PC")
            .expect("project and controller on one line");
        assert!(find_text(&shapes, "Acme").is_none(), "no header of its own");
        let (actions, _) = frames_with(&ctx, &tree, &machines, &mut state, click_at(row.center()));
        assert!(matches!(actions.as_slice(), [SidebarAction::Select(0, s)] if *s == id));
        // A second task brings the header and the rows back.
        let (tree, machines) = tree_with_controller_task();
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![], vec![]]);
        assert!(find_text(&shapes, "Acme").is_some());
        assert!(find_text(&shapes, "Acme · Controller · Remote PC").is_none());
    }

    #[test]
    fn no_summary_today_shows() {
        let ctx = egui::Context::default();
        let (tree, mut machines) = tree_with_controller_task();
        let mut state = state_for(&machines);
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![], vec![]]);
        assert!(find_text(&shapes, "no summary today").is_none());
        assert!(find_text(&shapes, "gave up").is_none());
        machines[0].controllers[0].missed_summary = true;
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![], vec![]]);
        assert!(find_text(&shapes, "no summary today").is_some());
        machines[0].controllers[0].gave_up = true;
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![], vec![]]);
        assert!(find_text(&shapes, "gave up").is_some());
    }

    #[test]
    fn a_controller_that_gave_up_still_has_its_row_and_turn_off() {
        let ctx = egui::Context::default();
        let (tree, mut machines) = sample();
        machines[0].controllers_feature = true;
        let mut gave_up = controller_info(Some("Acme"), true, None);
        gave_up.gave_up = true;
        machines[0].controllers = vec![gave_up];
        let mut state = state_for(&machines);
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![], vec![]]);
        assert!(find_text(&shapes, "gave up").is_some());
        let row = find_text(&shapes, "Controller").expect("a row without a session");
        // Turn off, from the row's menu, goes to its machine with on: false.
        let (_, shapes) = frames_with(
            &ctx,
            &tree,
            &machines,
            &mut state,
            right_click_at(row.center()),
        );
        let off = find_text(&shapes, "Turn off").expect("Turn off in the menu");
        let (actions, _) = frames_with(&ctx, &tree, &machines, &mut state, click_at(off.center()));
        match actions.as_slice() {
            [
                SidebarAction::Controller(crate::controller_form::ControllerAction::TurnOff(
                    ControllerRequest::Set(0, settings),
                )),
            ] => {
                assert!(!settings.on);
                assert_eq!(settings.project.as_deref(), Some("Acme"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn turn_off_of_a_controller_whose_machine_is_away_goes_through_a_connected_one() {
        // The reported case: Acme has no tasks, and its controller's machine is offline.
        let ctx = egui::Context::default();
        let mut machines = vec![
            machine("Remote PC", false, true),
            machine("This PC", true, true),
        ];
        machines[0].controllers_feature = true;
        machines[0].controllers = vec![controller_info(Some("Acme"), true, None)];
        machines[0].net.id = Some(Uuid::from_u128(10));
        machines[1].local = true;
        machines[1].net.member_ids = vec![Uuid::from_u128(10)];
        let tree = Tree {
            projects: vec![project(
                "Acme",
                vec![(0, pinfo("Acme", r"C:\Work\Acme"))],
                vec![],
            )],
            unknown: vec![],
            other: vec![],
        };
        let mut state = state_for(&machines);
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![], vec![]]);
        let row = find_text(&shapes, "Acme · Controller").expect("the controller's row");
        let (_, shapes) = frames_with(
            &ctx,
            &tree,
            &machines,
            &mut state,
            right_click_at(row.center()),
        );
        let off = find_text(&shapes, "Turn off").expect("Turn off in the menu");
        let (actions, _) = frames_with(&ctx, &tree, &machines, &mut state, click_at(off.center()));
        match actions.as_slice() {
            [
                SidebarAction::Controller(crate::controller_form::ControllerAction::TurnOff(
                    request,
                )),
            ] => assert_eq!(
                *request,
                ControllerRequest::TurnOffAway {
                    via: 1,
                    project: Some("Acme".into()),
                    machine: Uuid::from_u128(10),
                }
            ),
            other => panic!("{other:?}"),
        }

        // Once recorded, a connected machine lists the newer claim: the row shows it off.
        machines[1].claims = vec![vilicus_client::ControllerClaim {
            project: Some("acme".into()),
            machine: Uuid::from_u128(10),
            on: false,
            rev: machines[0].controllers[0].rev + 1,
        }];
        let (_, shapes) = frames_with(&ctx, &tree, &machines, &mut state, vec![vec![], vec![]]);
        assert!(
            find_text(&shapes, "Acme · Controller").is_none(),
            "shown off"
        );
        assert!(find_text(&shapes, "Acme").is_some(), "the project stays");
    }
}
