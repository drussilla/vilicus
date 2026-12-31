//! Projects from the sidebar: the "+ Project" / Edit form, the Remove
//! confirmation, and the session menu's "Rename session…".
//!
//! What goes to which machine is worked out by pure functions (`save_ops`,
//! `remove_ops`). The app sends the requests and hands their answers back through
//! `Dialogs::take_answers`, under the machine lock it already takes each frame. The dialogs
//! draw from the `MachineView` copies and never lock a machine.

mod folder_browser;
use folder_browser::FolderBrowser;

use std::collections::HashMap;

use eframe::egui::{
    self, Button, Color32, CursorIcon, Frame, Id, Key, Label, Margin, Modal, Modifiers, RichText,
    Sense, Stroke, StrokeKind, TextEdit, Ui, vec2,
};
use vilicus_client::{Client, Outcome, ProjectInfo, RequestId, SessionInfo, UNNAMED_SESSION, Uuid};

use crate::{
    controller_form::{self, ControllerRequest, Marks, Place, Problem, RootDialog, Section, Tab},
    dialog, header,
    sidebar::entered,
    theme::{self, color},
    tree::{self, MachineView, PALETTE, ProjectNode, Rgb, Tree},
};

/// Longest project or session name, in characters after trimming (the helper's rule).
const MAX_NAME: usize = 40;
/// Why a machine can't take project changes: its helper predates projects.
pub const OLD_HELPER: &str = "Update the helper to use projects here";
/// Why a machine can't take project changes: not connected.
const OFFLINE: &str = "offline";
/// Why Save sent nothing: no machine that can take the project has a folder.
const NO_FOLDER: &str = "Fill in a folder on a connected machine";
/// Lines kept in a machine's error line when failures pile up.
const MAX_ERROR_LINES: usize = 4;

/// `name` trimmed, if it has 1–40 characters; else why not. `what` is "project" or "session".
pub fn check_name<'a>(what: &str, name: &'a str) -> Result<&'a str, String> {
    let name = name.trim();
    match name.chars().count() {
        0 => Err(format!("Name the {what}")),
        n if n > MAX_NAME => Err(format!("A {what} name has at most {MAX_NAME} characters")),
        _ => Ok(name),
    }
}

/// The last part of `folder`, a path on any machine (`\` and `/` both separate), as a project
/// name: at most 40 characters. Empty for a file system root like `/`.
fn folder_name(folder: &str) -> String {
    let separators = ['/', '\\'];
    let path = folder.trim().trim_end_matches(separators);
    let last = path.rsplit(separators).next().unwrap_or_default().trim();
    let name: String = last.chars().take(MAX_NAME).collect();
    name.trim_end().to_owned()
}

/// Why project changes can't go to this machine (`None`: they can): it is not connected, or
/// its helper doesn't know projects.
pub fn disabled_reason(v: &MachineView) -> Option<&'static str> {
    if !v.online {
        Some(OFFLINE)
    } else if !v.projects_feature {
        Some(OLD_HELPER)
    } else {
        None
    }
}

/// `#RRGGBB`, as a colour goes on the wire.
pub fn hex([r, g, b]: Rgb) -> String {
    format!("#{r:02X}{g:02X}{b:02X}")
}

/// What the sidebar's project buttons ask for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProjectAction {
    /// Open the project form: for a new project (`None`), or to edit the one with this key.
    Open(Option<String>),
    /// Ask before removing the project with this key.
    Remove(String),
}

/// What a project session's menu asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionAction {
    /// Name session `id` on `machine`; no other session changes. `name` is
    /// [`UNNAMED_SESSION`] to show its program's title again.
    Rename {
        machine: usize,
        id: Uuid,
        name: String,
    },
}

/// The "+ Project" or Edit form.
#[derive(Clone, Debug)]
pub struct ProjectForm {
    /// The project's name when Edit opened it; `None` for a new project.
    pub editing: Option<String>,
    pub name: String,
    pub description: String,
    pub color: Rgb,
    pub direnv: bool,
    /// The folder per machine index; empty: not on that machine.
    pub folders: Vec<String>,
    browser: Option<FolderBrowser>,
    /// The requests of the last Save without an answer yet (machine, id). The form is
    /// disabled meanwhile.
    pub pending: Vec<(usize, RequestId)>,
    /// What a machine answered to the last Save when it failed, shown under its field.
    pub errors: HashMap<usize, String>,
    /// Why Save sent nothing (the form's own check).
    pub error: Option<String>,
    /// Per machine, the folder it answered `FolderMissing` for (as it names it). While its
    /// field still says that (`confirms`), the form says it will be created there and Save
    /// asks that machine to create it.
    pub missing: HashMap<usize, String>,
    /// Per machine, the name it stores the project under as far as this form knows: from the
    /// definitions when Edit opened it, then from each save it answered `Done`. A Save renames
    /// from it, so a Save repeated after a partial failure doesn't trip over what the first
    /// one already changed (a machine renamed already, or created already).
    pub stored: HashMap<usize, String>,
    /// The name field takes the keyboard when the form first shows.
    focus: bool,
    /// The Controller section: only while editing a project some machine with controllers
    /// has (`load_controller`).
    pub controller: Option<Section>,
    /// Name, description, colour and Load direnv as Edit opened them (`unchanged`).
    opened: Option<(String, String, Rgb, bool)>,
    /// The folders as Edit opened them (`edited`).
    opened_folders: Vec<String>,
    pub tab: Tab,
    /// Save was refused: its problems show until they are fixed.
    checked: bool,
    /// The field to scroll to and focus, once.
    jump: Option<Place>,
}

impl ProjectForm {
    /// A form for a new project: Load direnv off, and the first palette colour none of
    /// `projects` uses (the palette starts over when all are taken).
    pub fn new(projects: &[ProjectNode], machine_count: usize) -> ProjectForm {
        let color = PALETTE
            .iter()
            .copied()
            .find(|c| !projects.iter().any(|p| p.color == Some(*c)))
            .unwrap_or(PALETTE[0]);
        ProjectForm {
            editing: None,
            description: String::new(),
            name: String::new(),
            color,
            direnv: false,
            browser: None,
            folders: vec![String::new(); machine_count],
            pending: Vec::new(),
            errors: HashMap::new(),
            error: None,
            missing: HashMap::new(),
            stored: HashMap::new(),
            focus: true,
            controller: None,
            opened: None,
            opened_folders: Vec::new(),
            tab: Tab::General,
            checked: false,
            jump: None,
        }
    }

    /// The form for an existing project, with the folders of the machines that define it.
    /// Colour and Load direnv come from the first of them, as the tree takes them.
    pub fn edit(node: &ProjectNode, machine_count: usize) -> ProjectForm {
        let mut form = ProjectForm::new(&[], machine_count);
        form.editing = Some(node.name.clone());
        form.name.clone_from(&node.name);
        form.color = node
            .color
            .or_else(|| {
                let mut colors = node.defined_on.iter();
                colors.find_map(|(_, info)| tree::parse_color(&info.color))
            })
            .unwrap_or(PALETTE[0]);
        if let Some((_, first)) = node.defined_on.first() {
            form.description.clone_from(&first.description);
            form.direnv = first.direnv;
        }
        for (m, info) in &node.defined_on {
            // A machine beyond the list (machines.toml reloaded) has no field.
            if let Some(folder) = form.folders.get_mut(*m) {
                folder.clone_from(&info.folder);
                form.stored.insert(*m, info.name.clone());
            }
        }
        form.opened_folders.clone_from(&form.folders);
        form.opened = Some((
            form.name.clone(),
            form.description.clone(),
            form.color,
            form.direnv,
        ));
        form
    }

    /// The name Save uses: the one typed, or for a new project without one, the name of the
    /// first folder filled in. An existing project's cleared name stays empty: it isn't renamed
    /// unasked.
    fn save_name(&self) -> String {
        let typed = self.name.trim();
        if !typed.is_empty() || self.editing.is_some() {
            return typed.to_owned();
        }
        let mut folders = self.folders.iter().map(|f| f.trim());
        folders
            .find(|f| !f.is_empty())
            .map(folder_name)
            .unwrap_or_default()
    }

    /// The name field's hint: with the name an empty field gives a new project, unless names
    /// are `hidden`.
    fn name_hint(&self, hidden: bool) -> String {
        if self.editing.is_some() {
            return "Project name".into();
        }
        match self.save_name() {
            name if !hidden && !name.is_empty() => format!("Project name (default: {name})"),
            _ => "Project name (default: the folder's name)".into(),
        }
    }

    /// Adds the Controller section to an Edit form: the controller as the machines have it,
    /// when some connected machine with `controllers` has the project. A new project has none
    /// (it can't take a controller before it exists).
    pub fn load_controller(&mut self, machines: &[MachineView]) {
        if let Some(name) = &self.editing {
            self.controller = Section::open(name, machines);
        }
    }

    pub fn browse(
        &mut self,
        client: &Client,
        machine: usize,
        path: Option<String>,
        after: Option<String>,
    ) {
        let browser = self
            .browser
            .get_or_insert_with(|| FolderBrowser::new(machine));
        browser.append = after.is_some();
        browser.error = None;
        browser.pending = Some(client.list_folders(machine, path, after));
    }

    /// Whether the project's own fields (name, description, colour, Load direnv) are as Edit
    /// opened them.
    fn unchanged(&self) -> bool {
        self.opened
            .as_ref()
            .is_some_and(|(name, description, color, direnv)| {
                self.name.trim() == name.trim()
                    && self.description == *description
                    && self.color == *color
                    && self.direnv == *direnv
            })
    }

    /// Whether an Edit form differs from what it opened with (or last saved, for the
    /// controller): it then says so beside its buttons.
    fn edited(&self) -> bool {
        // Machines that joined the list meanwhile have an empty folder.
        let opened = self.opened_folders.iter().map(String::as_str);
        let folders = self.folders.iter().zip(opened.chain(std::iter::repeat("")));
        self.editing.is_some()
            && (!self.unchanged()
                || folders
                    .into_iter()
                    .any(|(now, then)| now.trim() != then.trim())
                || (self.controller.as_ref()).is_some_and(|c| c.form != c.initial))
    }

    /// The machines that store the project now, in order: `had` for `save_ops`.
    pub fn had(&self) -> Vec<usize> {
        let mut had: Vec<usize> = self.stored.keys().copied().collect();
        had.sort_unstable();
        had
    }

    /// Machine `m` answered this form's Save. The fields were disabled while it waited, so
    /// they still say what was sent. Any answer replaces the machine's earlier note about a
    /// missing folder.
    fn answered(&mut self, m: usize, outcome: Outcome) {
        self.missing.remove(&m);
        match outcome {
            Outcome::Failed(message) | Outcome::DirenvFailed(message) => {
                self.errors.insert(m, message);
            }
            // Nothing stored: the next Save confirms (`confirms`).
            Outcome::FolderMissing(folder) => {
                self.missing.insert(m, folder);
            }
            Outcome::Done
            | Outcome::Spawned(_)
            | Outcome::Turns(_)
            | Outcome::Diagnostics(_)
            | Outcome::Folders(_)
            | Outcome::MachineLogs(_)
            | Outcome::AutomationContext(_) => {
                if self.folders.get(m).is_some_and(|f| !f.trim().is_empty()) {
                    self.stored.insert(m, self.save_name());
                } else {
                    self.stored.remove(&m);
                }
            }
        }
    }
}

/// One change to one machine's project definitions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProjectOp {
    /// `set_project`: create, update or (with `previous_name`) rename it there; with
    /// `create_folder`, the machine creates the folder it reported missing.
    Set {
        machine: usize,
        project: ProjectInfo,
        previous_name: Option<String>,
        create_folder: bool,
    },
    /// `remove_project`: its folder was cleared.
    Remove { machine: usize, name: String },
}

/// What Save sends. `had`: the machines that defined the project before (`ProjectForm::had`).
///
/// - The name must have 1–40 characters (a new project's may be empty: `save_name`), and an
///   enabled machine (connected, with a helper that knows projects) a folder; else nothing is
///   sent.
/// - Nothing is sent either when an enabled machine no longer lists the project under the
///   name the form knows (`stored`): another Vilicus renamed or removed it meanwhile.
/// - An enabled machine with a folder gets `Set`, renaming from the name it stores the
///   project under (`stored`, else `editing`). Every such machine gets the form's colour, which
///   heals colours that differ between machines.
/// - An enabled machine in `had` whose folder is now empty gets `Remove`.
/// - Disabled machines are left as they are.
pub fn save_ops(
    form: &ProjectForm,
    machines: &[MachineView],
    had: &[usize],
) -> Result<Vec<ProjectOp>, String> {
    let name = form.save_name();
    // A new project with neither a name nor a folder to take one from needs only the folder.
    if name.is_empty() && form.editing.is_none() && form.folders.iter().all(|f| f.trim().is_empty())
    {
        return Err(NO_FOLDER.into());
    }
    let name = check_name("project", &name)?;
    // Another Vilicus may have renamed or removed it there since the form opened. Renaming
    // from a name the machine no longer has would create a second project, so nothing is sent;
    // a form opened again starts from the machines' current names.
    for m in form.had() {
        let Some(v) = machines.get(m).filter(|v| disabled_reason(v).is_none()) else {
            continue;
        };
        let known = form.stored[&m].trim();
        let key = tree::key_of(known);
        if !v.projects.iter().any(|p| tree::key_of(&p.name) == key) {
            return Err(format!(
                "{known} was renamed or removed on {} in another Vilicus; close this form and \
                 open it again",
                v.name
            ));
        }
    }
    let mut ops = Vec::new();
    for (m, v) in machines.iter().enumerate() {
        if disabled_reason(v).is_some() {
            continue;
        }
        let known_as = form.stored.get(&m).or(form.editing.as_ref()).cloned();
        let folder = form.folders.get(m).map_or("", |f| f.trim());
        if !folder.is_empty() {
            ops.push(ProjectOp::Set {
                machine: m,
                project: ProjectInfo {
                    name: name.to_owned(),
                    color: hex(form.color),
                    folder: folder.to_owned(),
                    description: form.description.clone(),
                    direnv: form.direnv,
                },
                previous_name: known_as,
                create_folder: confirms(form, m),
            });
        } else if had.contains(&m)
            && let Some(name) = known_as
        {
            ops.push(ProjectOp::Remove { machine: m, name });
        }
    }
    if !ops.iter().any(|op| matches!(op, ProjectOp::Set { .. })) {
        return Err(NO_FOLDER.into());
    }
    Ok(ops)
}

/// Whether the project being edited is defined on no machine that can take project changes now,
/// and no such machine has a folder filled in: everything of it is on offline machines.
fn only_offline(form: &ProjectForm, machines: &[MachineView]) -> bool {
    let had = form.had();
    form.editing.is_some()
        && (machines.iter().enumerate())
            .filter(|(_, v)| disabled_reason(v).is_none())
            .all(|(m, _)| {
                !had.contains(&m) && form.folders.get(m).is_none_or(|f| f.trim().is_empty())
            })
}

/// Whether machine `m` reported its folder missing and the field (trimmed, as sent) still
/// names that folder: Save then asks it to create the folder.
pub fn confirms(form: &ProjectForm, m: usize) -> bool {
    match (form.missing.get(&m), form.folders.get(m)) {
        (Some(missing), Some(field)) => field.trim() == missing,
        _ => false,
    }
}

/// The line under a machine's field once it reported `folder` missing.
fn missing_note(folder: &str, machine: &str, hidden: bool) -> String {
    if hidden {
        format!("This folder doesn't exist on {machine}: it will be created")
    } else {
        format!("{folder} doesn't exist on {machine}: it will be created")
    }
}

/// Remove: one `remove_project` per machine that defines the project, with its own name for
/// it.
pub fn remove_ops(node: &ProjectNode) -> Vec<(usize, String)> {
    node.defined_on
        .iter()
        .map(|(m, info)| (*m, info.name.clone()))
        .collect()
}

/// Sends `op`; the request to wait for, with its machine.
pub fn send(client: &Client, op: ProjectOp) -> (usize, RequestId) {
    match op {
        ProjectOp::Set {
            machine,
            project,
            previous_name,
            create_folder,
        } => (
            machine,
            client.set_project(machine, project, previous_name, create_folder),
        ),
        ProjectOp::Remove { machine, name } => (machine, client.remove_project(machine, &name)),
    }
}

/// A request nobody waits for (rename, remove, or the Save of a form closed while it
/// waited): its answer is still taken, and a failure shows at its machine.
#[derive(Clone, Debug)]
pub struct Background {
    pub machine: usize,
    pub request: RequestId,
    /// What failed, for the message: e.g. "Couldn't rename the session".
    pub what: String,
}

/// Adds `message` to a machine's error, newest last, keeping what was there (a connection
/// error, an earlier failure) and the last `MAX_ERROR_LINES` lines; a message already shown
/// isn't repeated. The client clears it as it clears `last_error`: on connecting, and on the
/// next spawn.
pub fn add_error(last_error: &mut Option<String>, message: &str) {
    if last_error.as_deref().is_some_and(|e| e.contains(message)) {
        return;
    }
    let mut lines: Vec<&str> = last_error
        .as_deref()
        .map_or(Vec::new(), |e| e.lines().collect());
    lines.extend(message.lines());
    let skip = lines.len().saturating_sub(MAX_ERROR_LINES);
    *last_error = Some(lines[skip..].join("\n"));
}

/// The project form, the Remove question, and the requests answered at their machine.
#[derive(Default)]
pub struct Dialogs {
    pub form: Option<ProjectForm>,
    /// The key of the project whose Remove waits for confirmation.
    pub remove: Option<String>,
    pub background: Vec<Background>,
    discarded_listings: Vec<(usize, RequestId)>,
    /// The root controller's dialog.
    pub root: Option<RootDialog>,
    pub factory: Option<crate::factory::Dialog>,
}

impl Dialogs {
    pub fn open_with_controller(
        &mut self,
        key: Option<&str>,
        tree: &Tree,
        machines: &[MachineView],
        tab: Tab,
    ) {
        self.open(key, tree, machines.len());
        if let Some(form) = &mut self.form {
            form.load_controller(machines);
            form.tab = tab;
        }
    }

    /// Whether a dialog is over the window (keys then don't reach the session).
    pub fn is_open(&self) -> bool {
        self.form.is_some()
            || self.remove.is_some()
            || self.root.is_some()
            || self.factory.is_some()
    }

    /// Opens the form for a new project (`None`) or for the project with key `key` (nothing
    /// if it left the tree meanwhile).
    pub fn open(&mut self, key: Option<&str>, tree: &Tree, machine_count: usize) {
        let form = match key {
            None => ProjectForm::new(&tree.projects, machine_count),
            Some(key) => match tree.projects.iter().find(|p| p.key == key) {
                Some(node) => ProjectForm::edit(node, machine_count),
                None => return,
            },
        };
        self.close_form();
        self.form = Some(form);
    }

    /// Closes the form. Requests it still waits for are kept: their failures show at the
    /// machine.
    pub fn close_form(&mut self) {
        self.finish_browsing(None);
        if let Some(form) = self.form.take() {
            let what = format!("Couldn't save project {}", form.save_name());
            for (machine, request) in form.pending {
                self.track(machine, request, what.clone());
            }
            if let Some(section) = form.controller {
                let what = format!("Couldn't save the controller of {}", form.name.trim());
                for (machine, request) in section.pending {
                    self.track(machine, request, what.clone());
                }
            }
        }
    }

    pub fn finish_browsing(&mut self, selected: Option<String>) {
        if let Some(form) = &mut self.form
            && let Some(browser) = form.browser.take()
        {
            if let Some(request) = browser.pending {
                self.discarded_listings.push((browser.machine, request));
            }
            if let Some(path) = selected {
                form.folders[browser.machine] = path;
                form.errors.remove(&browser.machine);
            }
        }
    }

    /// Keeps `request` to `machine` until it is answered; a failure shows at the machine as
    /// "‹what›: ‹message›".
    pub fn track(&mut self, machine: usize, request: RequestId, what: String) {
        self.background.push(Background {
            machine,
            request,
            what,
        });
    }

    /// Takes machine `m`'s answers to these requests out of its `outcomes`. A form's answers
    /// go under their machine's field; a failure of any other request is added to the
    /// machine's `last_error` (`add_error`). True when the form closed because every machine
    /// saved it.
    pub fn take_answers(
        &mut self,
        m: usize,
        outcomes: &mut HashMap<RequestId, Outcome>,
        last_error: &mut Option<String>,
    ) -> bool {
        self.discarded_listings
            .retain(|&(machine, id)| machine != m || outcomes.remove(&id).is_none());
        if let Some(browser) = self.form.as_mut().and_then(|form| form.browser.as_mut()) {
            browser.take_answer(m, outcomes);
        }
        self.background.retain(|b| {
            if b.machine != m {
                return true;
            }
            match outcomes.remove(&b.request) {
                None => true,
                Some(Outcome::Failed(message)) => {
                    add_error(last_error, &format!("{}: {message}", b.what));
                    false
                }
                // Nobody is left to confirm: it stays a failure, as before.
                Some(Outcome::FolderMissing(folder)) => {
                    add_error(
                        last_error,
                        &format!("{}: Folder not found: {folder}", b.what),
                    );
                    false
                }
                Some(_) => false,
            }
        });
        if let Some(root) = &mut self.root
            && root.take_answers(m, outcomes)
        {
            self.root = None;
            return true;
        }
        let Some(form) = &mut self.form else {
            return false;
        };
        let mut answers = Vec::new();
        form.pending.retain(|&(machine, request)| {
            if machine != m {
                return true;
            }
            match outcomes.remove(&request) {
                None => true,
                Some(outcome) => {
                    answers.push(outcome);
                    false
                }
            }
        });
        let mut controller_answers = Vec::new();
        if let Some(section) = &mut form.controller {
            section.pending.retain(|&(machine, request)| {
                if machine != m {
                    return true;
                }
                match outcomes.remove(&request) {
                    None => true,
                    Some(outcome) => {
                        controller_answers.push(outcome);
                        false
                    }
                }
            });
        }
        if answers.is_empty() && controller_answers.is_empty() {
            return false;
        }
        for outcome in answers {
            form.answered(m, outcome);
        }
        if let Some(section) = &mut form.controller {
            for outcome in controller_answers {
                section.answered(outcome);
            }
        }
        // Under its folder field: also what "Create folder and save" would create.
        if form.errors.contains_key(&m) || form.missing.contains_key(&m) {
            form.tab = Tab::General;
            form.jump = Some(Place::Folder(m));
        }
        let saved = form.pending.is_empty()
            && form.errors.is_empty()
            && form.missing.is_empty()
            && form
                .controller
                .as_ref()
                .is_none_or(|c| c.pending.is_empty() && c.error.is_none());
        if saved {
            self.form = None;
        }
        saved
    }
}

/// What the user did in the project form.
#[derive(Debug)]
pub enum FormReply {
    Browse {
        machine: usize,
        path: Option<String>,
        after: Option<String>,
    },
    FinishBrowse(Option<String>),
    RunSchedule {
        machine: usize,
        project: String,
        id: vilicus_client::Uuid,
    },
    /// Save: send these (already checked): the project changes, then the controller's
    /// settings when the Controller section changed.
    Save(Vec<ProjectOp>, Vec<ControllerRequest>),
    /// "Summary now": ask the controller of `project` on `machine` for its summary at once.
    SummaryNow {
        machine: usize,
        project: String,
    },
    /// Cancel or Esc.
    Close,
}

fn dim(text: impl Into<String>) -> RichText {
    RichText::new(text).size(13.0).color(color(theme::TEXT_DIM))
}

const FORM: &str = "project form";

/// The project form over the window. General: name, colour, description, Load direnv, and one
/// folder per machine; a machine that can't take it shows its field disabled with the reason,
/// and each machine's answer to the last Save under its field. Controller and Schedules, while
/// editing a project with a `Section`. One Save checks and sends all of it (`plan`); refused,
/// it opens the tab with the problem and marks every tab and field that has one until it is
/// fixed.
pub fn show_form(
    ctx: &egui::Context,
    form: &mut ProjectForm,
    machines: &[MachineView],
) -> Option<FormReply> {
    if let Some(browser) = &form.browser {
        return browser.show(ctx, machines);
    }
    if form.folders.len() < machines.len() {
        form.folders.resize(machines.len(), String::new());
    }
    // A field edited away from the folder its machine reported missing, or a machine that can't
    // take the save any more (offline): no promise to create.
    let stale: Vec<usize> = (form.missing.keys().copied())
        .filter(|&m| {
            !confirms(form, m) || machines.get(m).is_none_or(|v| disabled_reason(v).is_some())
        })
        .collect();
    for m in stale {
        form.missing.remove(&m);
    }
    if let (Some(section), Some(project)) = (&mut form.controller, &form.editing) {
        section.refresh(project, machines);
    }
    let waiting = !form.pending.is_empty()
        || form
            .controller
            .as_ref()
            .is_some_and(|c| !c.pending.is_empty());
    let mut problems = Vec::new();
    if form.checked {
        problems = plan(form, machines).err().unwrap_or_default();
        form.checked = !problems.is_empty();
        form.error = Problem::first(&problems, form.tab).map(|p| p.text.clone());
    }
    let mut marks = Marks {
        problems: &problems,
        jump: form.jump.take(),
    };
    let refused = !form.errors.is_empty() || !form.missing.is_empty();
    let general = marks.in_tab(Tab::General) || refused;
    let mut tabs = vec![(Tab::General, "General".to_owned(), general)];
    if let Some(section) = &form.controller {
        let failed = section.error.is_some();
        tabs.extend(controller_form::tab_labels(
            &section.form,
            machines,
            &marks,
            failed,
        ));
    }
    if !tabs.iter().any(|t| t.0 == form.tab) {
        form.tab = if form.tab == Tab::Schedules && form.controller.is_some() {
            Tab::Controller
        } else {
            Tab::General
        };
    }
    let resp = dialog::modal(ctx, FORM).show(ctx, |ui| {
        dialog::begin(ui);
        let title = match &form.editing {
            Some(_) if crate::privacy::hidden(ctx) => "Edit project".to_owned(),
            Some(name) => format!("Edit {}", name.trim()),
            None => "New project".to_owned(),
        };
        let close = dialog::title(ui, &title, Some(form.color));
        if tabs.len() > 1 {
            dialog::tabs(ui, &mut form.tab, &tabs);
        }
        ui.add_space(4.0);
        let mut action = None;
        let mut submit = false;
        let shows = (form.tab, form.controller.as_ref().and_then(|s| s.schedule));
        dialog::body(ui, FORM, shows, tabs.len() > 1, |ui| {
            let section = form.controller.as_mut().zip(form.editing.as_ref());
            match section.filter(|_| form.tab != Tab::General) {
                Some((section, project)) => {
                    ui.add_enabled_ui(!waiting, |ui| {
                        (submit, action) = controller_form::section_ui(
                            ui, section, form.tab, project, machines, waiting, &mut marks,
                        );
                    });
                }
                None => (submit, action) = general_tab(ui, form, machines, waiting, &mut marks),
            }
        });
        // A field asked for that isn't there any more; a new schedule's prompt is next frame's.
        form.jump = marks.jump.filter(|p| p.schedule().is_some());
        let (save, cancel) = dialog::footer(ui, FORM, |ui| {
            let refused = form.controller.as_ref().and_then(|s| s.error.as_ref());
            let own = form.error.as_ref().filter(|_| !marks.at_fields());
            for e in own.into_iter().chain(refused) {
                dialog::error(ui, e);
            }
            let text = match form.missing.len() {
                _ if waiting => "Saving…",
                0 => "Save",
                1 => "Create folder and save",
                _ => "Create folders and save",
            };
            let note = controller_form::footer_note(&marks, form.edited());
            let hint = waiting.then_some("Closes the form; the machines may still save it");
            dialog::save_or_cancel(ui, text, !waiting, note, hint)
        });
        (submit || save, cancel || close, action)
    });
    let (submit, cancel, action) = resp.inner;
    // Not on a click outside: that would lose what was typed.
    let escape = resp.is_top_modal
        && !resp.any_popup_open
        && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
    if cancel || escape {
        return Some(FormReply::Close);
    }
    if action.is_some() {
        return action;
    }
    if submit && !waiting {
        match plan(form, machines) {
            Ok((ops, controllers)) => {
                form.error = None;
                form.checked = false;
                form.errors.clear();
                if let Some(section) = &mut form.controller {
                    section.error = None;
                }
                return Some(FormReply::Save(ops, controllers));
            }
            Err(problems) => {
                if let Some(p) = Problem::first(&problems, form.tab) {
                    form.checked = true;
                    form.error = Some(p.text.clone());
                    form.jump = Some(p.place);
                    form.tab = p.place.tab();
                    if let (Some(section), Some(id)) = (&mut form.controller, p.place.schedule()) {
                        section.schedule = Some(id);
                    }
                }
            }
        }
    }
    None
}

/// What Save sends: the project's changes (`save_ops`) and its controller's (`Section::save`);
/// else everything that is wrong, and nothing is sent.
fn plan(
    form: &ProjectForm,
    machines: &[MachineView],
) -> Result<(Vec<ProjectOp>, Vec<ControllerRequest>), Vec<Problem>> {
    let controllers = match (&form.controller, &form.editing) {
        (Some(section), Some(project)) => section.save(form.name.trim(), project, machines),
        _ => Ok(Vec::new()),
    };
    let ops = match save_ops(form, machines, &form.had()) {
        // Defined only on machines that are offline: nothing of the project itself can be
        // saved now, but its controller's change can.
        Err(_)
            if controllers.as_ref().is_ok_and(|c| !c.is_empty())
                && only_offline(form, machines)
                && form.unchanged() =>
        {
            Ok(Vec::new())
        }
        ops => ops,
    };
    let mut problems = Vec::new();
    let ops = ops.unwrap_or_else(|text| {
        let place = if text == NO_FOLDER {
            Place::Folders
        } else if check_name("project", &form.save_name()).is_err() {
            Place::Name
        } else {
            Place::Project
        };
        problems.push(Problem::new(place, text));
        Vec::new()
    });
    let controllers = controllers.unwrap_or_else(|more| {
        problems.extend(more);
        Vec::new()
    });
    if problems.is_empty() {
        Ok((ops, controllers))
    } else {
        Err(problems)
    }
}

/// The General tab. Returns whether Enter was pressed in a field, and a Browse… to do.
fn general_tab(
    ui: &mut Ui,
    form: &mut ProjectForm,
    machines: &[MachineView],
    waiting: bool,
    marks: &mut Marks,
) -> (bool, Option<FormReply>) {
    let hidden = crate::privacy::hidden(ui.ctx());
    let (mut submit, mut action) = (false, None);
    dialog::card(ui, |ui| {
        ui.add_enabled_ui(!waiting, |ui| {
            let hint = form.name_hint(hidden);
            let r = dialog::field(ui, "Name", marks.at(Place::Name), |ui| {
                ui.add(
                    dialog::line(TextEdit::singleline(&mut form.name))
                        .password(hidden)
                        .id(Id::unique("project form: name"))
                        .hint_text(hint),
                )
            });
            if std::mem::take(&mut form.focus) {
                r.request_focus();
            }
            marks.reveal(Place::Name, &r);
            submit |= entered(ui, &r);
            ui.add_space(4.0);
            dialog::field(ui, "Colour", None, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    for rgb in PALETTE {
                        swatch(ui, rgb, &mut form.color);
                    }
                })
                .response
            });
            ui.add_space(4.0);
            dialog::field(ui, "Description", None, |ui| {
                dialog::long_text(ui, "description", 140.0, |ui| {
                    ui.add(
                        dialog::multiline(TextEdit::multiline(&mut form.description))
                            .password(hidden)
                            .hint_text("Shared context for project sessions")
                            .desired_rows(3),
                    )
                })
            });
            ui.add_space(4.0);
            let detail = "Sessions start with the environment direnv loads in the project folder.";
            if dialog::toggle(ui, "Load direnv", detail, form.direnv) {
                form.direnv = !form.direnv;
            }
        });
    });
    dialog::card(ui, |ui| {
        ui.label(RichText::new("Folders").size(14.5));
        dialog::hint(
            ui,
            "Where the project is on each machine. Leave a folder empty if it isn't there.",
        );
        if let Some(text) = marks.at(Place::Folders) {
            dialog::error(ui, text);
        }
        for (m, v) in machines.iter().enumerate() {
            ui.add_space(4.0);
            ui.push_id(("folder", m), |ui| {
                let (enter, browse) = folder_field(ui, m, v, form, waiting, marks);
                submit |= enter;
                if browse {
                    let field = form.folders[m].trim();
                    action = Some(FormReply::Browse {
                        machine: m,
                        path: (!field.is_empty()).then(|| field.to_owned()),
                        after: None,
                    });
                }
            });
        }
    });
    (submit, action)
}

/// Machine `m`'s folder field: its name, the field (disabled with the reason when it can't
/// take projects) with Browse…, "Saving…" while it answers, and its answer's error. Returns
/// whether Enter was pressed, and Browse… clicked.
fn folder_field(
    ui: &mut Ui,
    m: usize,
    v: &MachineView,
    form: &mut ProjectForm,
    waiting: bool,
    marks: &mut Marks,
) -> (bool, bool) {
    let hidden = crate::privacy::hidden(ui.ctx());
    let reason = disabled_reason(v);
    let enabled = reason.is_none() && !waiting;
    let mut browse = false;
    let folder = &mut form.folders[m];
    let problem = form.errors.get(&m).map(String::as_str);
    let r = dialog::field(ui, &v.name, problem, |ui| {
        ui.horizontal(|ui| {
            let browses = v.folder_browser && !hidden;
            let button = if browses { 100.0 } else { 0.0 };
            let width = (ui.available_width() - button).max(80.0);
            let r = ui.add_enabled(
                enabled,
                dialog::line(TextEdit::singleline(folder))
                    .password(hidden)
                    .id(ui.scope_id().with("folder"))
                    .hint_text(r"e.g. C:\Work\Project")
                    .desired_width(width),
            );
            if browses {
                let button = dialog::button("Browse…", false).min_size(vec2(88.0, dialog::CONTROL));
                browse = ui.add_enabled(enabled, button).clicked();
            }
            r
        })
        .inner
    });
    if enabled {
        marks.reveal(Place::Folders, &r);
    }
    marks.reveal(Place::Folder(m), &r);
    if let Some(reason) = reason {
        ui.label(dim(reason));
    } else if form.pending.iter().any(|&(pm, _)| pm == m) {
        ui.label(dim("Saving…"));
    } else if let Some(folder) = form.missing.get(&m) {
        let note = missing_note(folder, &v.name, hidden);
        let note = RichText::new(note).size(13.0).color(color(theme::WARNING));
        ui.add(Label::new(note).wrap());
    }
    (entered(ui, &r), browse)
}

/// One palette colour; a click chooses it.
fn swatch(ui: &mut Ui, rgb: Rgb, chosen: &mut Rgb) {
    let (rect, resp) = ui.allocate_exact_size(vec2(32.0, 32.0), Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    let p = ui.painter();
    p.rect_filled(rect.shrink(5.0), 6.0, color(rgb));
    let ring = if *chosen == rgb {
        Some(Stroke::new(2.0, color(theme::TEXT)))
    } else if resp.hovered() || resp.has_focus() {
        Some(Stroke::new(1.0, color(theme::TEXT_DIM)))
    } else {
        None
    };
    if let Some(ring) = ring {
        p.rect_stroke(rect.shrink(1.0), 9.0, ring, StrokeKind::Inside);
    }
    if resp.clicked() {
        *chosen = rgb;
    }
}

/// The offline machines whose last known list has the project: Remove can't reach them.
fn kept_offline<'a>(node: &ProjectNode, machines: &'a [MachineView]) -> Vec<&'a str> {
    machines
        .iter()
        .filter(|v| {
            !v.online
                && v.projects_feature
                && v.projects.iter().any(|p| tree::key_of(&p.name) == node.key)
        })
        .map(|v| v.name.as_str())
        .collect()
}

/// Asks before removing `node` from every machine that defines it: `Some(true)` to remove,
/// `Some(false)` to keep it (Cancel, Esc or a click outside), `None` while it asks.
pub fn show_remove(
    ctx: &egui::Context,
    node: &ProjectNode,
    machines: &[MachineView],
) -> Option<bool> {
    let kept = kept_offline(node, machines);
    let subject = if crate::privacy::hidden(ctx) {
        "this project"
    } else {
        node.name.trim()
    };
    let resp =
        Modal::new(Id::unique("confirm-remove-project")).show(ctx, |ui| {
            ui.set_max_width(380.0);
            ui.label(
            RichText::new(format!(
                "Remove {subject}? Its folders are forgotten on every machine; its sessions keep running."
            ))
            .size(14.0),
        );
            let note = match kept.as_slice() {
                [] => None,
                [one] => Some(format!("{one} is offline and keeps its folder for now.")),
                several => Some(format!(
                    "{} are offline and keep their folders for now.",
                    several.join(", ")
                )),
            };
            if let Some(note) = note {
                ui.add_space(6.0);
                ui.add(Label::new(dim(note)).wrap());
            }
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                let remove = ui
                    .add(
                        Button::new(RichText::new("Remove").color(Color32::WHITE))
                            .fill(header::DANGER),
                    )
                    .clicked();
                let cancel = ui.button("Cancel").clicked();
                (remove, cancel)
            })
            .inner
        });
    let (remove, cancel) = resp.inner;
    if remove {
        Some(true)
    } else if cancel || resp.should_close() {
        Some(false)
    } else {
        None
    }
}

/// The inline name field "Rename session…" opens, for one session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LabelEdit {
    pub machine: usize,
    pub id: Uuid,
    /// Its name when the field opened; empty for a session without one.
    before: String,
    pub text: String,
    /// Why the last submit sent nothing.
    pub error: Option<String>,
    /// The field takes the keyboard when it first shows.
    pub focus: bool,
}

impl LabelEdit {
    /// "Rename session…" of `info` on `machine`; starts with its name.
    pub fn rename(machine: usize, info: &SessionInfo) -> LabelEdit {
        let name = info.name().unwrap_or_default();
        LabelEdit {
            machine,
            id: info.id,
            before: name.to_owned(),
            text: name.to_owned(),
            error: None,
            focus: true,
        }
    }

    /// Whether this renames session `id` on `machine`.
    pub fn renames(&self, machine: usize, id: Uuid) -> bool {
        (self.machine, self.id) == (machine, id)
    }

    /// What submitting the text asks for (`None`: nothing changes), or why it can't.
    pub fn submit(&self) -> Result<Option<SessionAction>, String> {
        let name = match self.text.trim() {
            "" => "",
            name => check_name("session", name)?,
        };
        Ok((name != self.before).then(|| SessionAction::Rename {
            machine: self.machine,
            id: self.id,
            name: match name {
                "" => UNNAMED_SESSION,
                name => name,
            }
            .to_owned(),
        }))
    }

    /// Whether its session is still in the tree.
    pub fn is_in(&self, tree: &Tree) -> bool {
        (tree.projects.iter().chain(&tree.unknown))
            .flat_map(|p| &p.sessions)
            .chain(&tree.other)
            .any(|s| self.renames(s.machine, s.info.id))
    }
}

/// What the inline name field did this frame.
#[derive(Debug, PartialEq, Eq)]
pub enum LabelReply {
    Editing,
    /// Closed: with the change to send, if any (Cancel, Esc or an unchanged name send none).
    Close(Option<SessionAction>),
}

/// The inline name field, `indent` from the left: the name, Rename and Cancel, and
/// why the name can't be used.
pub fn label_field(ui: &mut Ui, edit: &mut LabelEdit, indent: i8) -> LabelReply {
    let (mut submit, mut cancel) = (false, false);
    Frame::new()
        .fill(color(theme::ITEM_HOVER))
        .corner_radius(theme::CORNER_RADIUS)
        .outer_margin(Margin {
            left: indent,
            right: 0,
            top: 2,
            bottom: 4,
        })
        .inner_margin(Margin::same(6))
        .show(ui, |ui| {
            // From what it edits, so it stays the same whatever is drawn around it.
            let id = Id::unique(("label field", edit.machine, edit.id));
            let r = crate::privacy::edit(ui, &mut edit.text, |value| {
                TextEdit::singleline(value)
                    .id(id)
                    .hint_text("Session name (empty: its title)")
                    .desired_width(f32::INFINITY)
            });
            if std::mem::take(&mut edit.focus) {
                r.request_focus();
            }
            submit |= entered(ui, &r);
            cancel |= r.lost_focus() && ui.input(|i| i.key_pressed(Key::Escape));
            ui.horizontal(|ui| {
                submit |= ui.button("Rename").clicked();
                cancel |= ui.button("Cancel").clicked();
            });
            if let Some(e) = &edit.error {
                dialog::error(ui, e);
            }
        });
    if cancel {
        return LabelReply::Close(None);
    }
    if submit {
        match edit.submit() {
            Ok(change) => return LabelReply::Close(change),
            Err(e) => edit.error = Some(e),
        }
    }
    LabelReply::Editing
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use vilicus_client::{
        ConnState, DesktopState, Outcome, ProjectInfo, SessionInfo, SessionStatus, Uuid,
    };

    use super::*;
    use crate::tree::{MachineView, ProjectNode, SessionRef, Tree};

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
                    desktop: DesktopState::Unknown,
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

    fn pinfo(name: &str, folder: &str) -> ProjectInfo {
        ProjectInfo {
            description: String::new(),
            name: name.into(),
            color: "#40C4BE".into(),
            folder: folder.into(),
            direnv: false,
        }
    }

    fn node(name: &str, defined_on: Vec<(usize, ProjectInfo)>) -> ProjectNode {
        ProjectNode {
            key: name.trim().to_lowercase(),
            name: name.into(),
            color: Some([64, 196, 190]),
            defined_on,
            sessions: Vec::new(),
        }
    }

    fn session(machine: usize, n: u128) -> SessionRef {
        SessionRef {
            machine,
            info: SessionInfo {
                busy: None,
                id: Uuid::from_u128(n),
                command: "claude".into(),
                cwd: String::new(),
                title: String::new(),
                started_at: n as u64,
                status: SessionStatus::Running,
                cols: 80,
                rows: 24,
                project: Some("Acme".into()),
                task: Some("Login bug".into()),
                codex: None,
                claude: None,
            },
        }
    }

    /// `v`, whose helper lists projects named `names`.
    fn listing(mut v: MachineView, names: &[&str]) -> MachineView {
        v.projects = names.iter().map(|n| pinfo(n, r"C:\x")).collect();
        v
    }

    fn set(machine: usize, name: &str, folder: &str, previous: Option<&str>) -> ProjectOp {
        ProjectOp::Set {
            machine,
            project: ProjectInfo {
                description: String::new(),
                name: name.into(),
                color: "#7C6CF2".into(),
                folder: folder.into(),
                direnv: false,
            },
            previous_name: previous.map(Into::into),
            create_folder: false,
        }
    }

    /// Each `Set`'s machine and `create_folder`.
    fn create_flags(ops: &[ProjectOp]) -> Vec<(usize, bool)> {
        ops.iter()
            .map(|op| match op {
                ProjectOp::Set {
                    machine,
                    create_folder,
                    ..
                } => (*machine, *create_folder),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn a_missing_folder_keeps_the_form_open_and_the_next_save_creates_it() {
        let mut d = saving();
        let mut error = None;
        let mut outcomes = HashMap::from([
            (10, Outcome::Done),
            (11, Outcome::FolderMissing(r"D:\Acme".into())),
        ]);
        assert!(!d.take_answers(0, &mut outcomes, &mut error));
        assert!(!d.take_answers(1, &mut outcomes, &mut error), "kept open");
        assert_eq!(error, None);
        let form = d.form.as_mut().unwrap();
        assert_eq!(form.missing, HashMap::from([(1, r"D:\Acme".to_owned())]));
        assert!(form.errors.is_empty());
        assert!(form.pending.is_empty());
        // Machine 0 saved the rename; machine 1 still has the old name.
        let machines = [
            listing(machine("a", true, true), &["Acme Corp"]),
            listing(machine("b", true, true), &["Acme"]),
        ];
        let ops = save_ops(form, &machines, &form.had()).unwrap();
        assert_eq!(create_flags(&ops), [(0, false), (1, true)]);
        // The confirmed save is answered Done: the note goes and the form closes.
        form.pending = vec![(0, 12), (1, 13)];
        let mut outcomes = HashMap::from([(12, Outcome::Done), (13, Outcome::Done)]);
        assert!(!d.take_answers(0, &mut outcomes, &mut error));
        assert!(d.take_answers(1, &mut outcomes, &mut error), "closed");
    }

    #[test]
    fn editing_the_folder_drops_the_note() {
        let ctx = egui::Context::default();
        let machines = [machine("Remote PC", true, true)];
        let mut form = ProjectForm::new(&[], 1);
        form.name = "Acme".into();
        form.folders[0] = r"C:\Work\Neww".into();
        form.missing.insert(0, r"C:\Work\New".into());
        assert!(!confirms(&form, 0));
        frames(&ctx, vec![vec![]], |ctx| {
            show_form(ctx, &mut form, &machines);
        });
        assert!(form.missing.is_empty());
        // Typed back: the machine is asked again, nothing is created unseen.
        form.folders[0] = r"C:\Work\New".into();
        let ops = save_ops(&form, &machines, &[]).unwrap();
        assert_eq!(create_flags(&ops), [(0, false)]);
    }

    #[test]
    fn trailing_spaces_still_confirm() {
        let machines = [machine("Remote PC", true, true)];
        let mut form = ProjectForm::new(&[], 1);
        form.name = "Acme".into();
        form.folders[0] = r"C:\Work\New ".into();
        form.missing.insert(0, r"C:\Work\New".into());
        assert!(confirms(&form, 0));
        let ops = save_ops(&form, &machines, &[]).unwrap();
        assert_eq!(create_flags(&ops), [(0, true)]);
    }

    #[test]
    fn the_form_shows_the_note_and_the_confirm_button() {
        let ctx = egui::Context::default();
        let machines = [
            machine("Remote PC", true, true),
            machine("Laptop", true, true),
        ];
        let mut form = ProjectForm::new(&[], 2);
        form.name = "Acme".into();
        form.folders = vec![r"C:\Work\New".into(), r"D:\New".into()];
        form.missing.insert(0, r"C:\Work\New".into());
        let mut replies = Vec::new();
        let shapes = frames(&ctx, vec![vec![], vec![]], |ctx| {
            replies.extend(show_form(ctx, &mut form, &machines));
        });
        let note = r"C:\Work\New doesn't exist on Remote PC: it will be created";
        assert!(find_text(&shapes, note).is_some());
        assert!(find_text(&shapes, "Create folder and save").is_some());
        assert!(find_text(&shapes, "Save").is_none());

        form.missing.insert(1, r"D:\New".into());
        let shapes = frames(&ctx, vec![vec![]], |ctx| {
            replies.extend(show_form(ctx, &mut form, &machines));
        });
        let button = find_text(&shapes, "Create folders and save").unwrap();
        frames(&ctx, click_at(button.center()), |ctx| {
            replies.extend(show_form(ctx, &mut form, &machines));
        });
        match replies.as_slice() {
            [FormReply::Save(ops, _)] => assert_eq!(create_flags(ops), [(0, true), (1, true)]),
            other => panic!("{other:?}"),
        }

        crate::privacy::sync(&ctx, true, ["Acme"].into_iter());
        let shapes = frames(&ctx, vec![vec![]], |ctx| {
            show_form(ctx, &mut form, &machines);
        });
        assert!(
            find_text(
                &shapes,
                "This folder doesn't exist on Remote PC: it will be created"
            )
            .is_some()
        );
        assert!(find_text(&shapes, note).is_none());
    }

    #[test]
    fn save_ops_create() {
        let machines = [machine("a", true, true), machine("b", true, true)];
        let mut form = ProjectForm::new(&[], 2);
        form.name = " Acme ".into();
        form.folders[1] = r"C:\Work\Café Ltd ".into();
        assert_eq!(
            save_ops(&form, &machines, &[]),
            Ok(vec![set(1, "Acme", r"C:\Work\Café Ltd", None)])
        );
    }

    #[test]
    fn save_ops_rename_and_clear() {
        let machines = [
            listing(machine("a", true, true), &["Acme"]),
            listing(machine("b", true, true), &["Acme"]),
        ];
        let acme = node(
            "Acme",
            vec![
                (0, pinfo("Acme", r"C:\Work\Acme")),
                (1, pinfo("Acme", r"D:\Acme")),
            ],
        );
        let mut form = ProjectForm::edit(&acme, 2);
        form.name = "Acme Corp".into();
        form.color = [124, 108, 242];
        form.direnv = true;
        form.folders[1].clear();
        // Load direnv, turned on here, is saved with the rest.
        let mut renamed = set(0, "Acme Corp", r"C:\Work\Acme", Some("Acme"));
        if let ProjectOp::Set { project, .. } = &mut renamed {
            project.direnv = true;
        }
        assert_eq!(
            save_ops(&form, &machines, &[0, 1]),
            Ok(vec![
                renamed,
                ProjectOp::Remove {
                    machine: 1,
                    name: "Acme".into()
                },
            ])
        );
    }

    #[test]
    fn save_ops_skip_disabled_machines() {
        let machines = [
            listing(machine("on", true, true), &["Acme"]),
            machine("offline", false, true),
            machine("old helper", true, false),
        ];
        let mut form = ProjectForm::new(&[], 3);
        form.name = "Acme".into();
        form.folders = vec![r"C:\A".into(), r"C:\B".into(), r"C:\C".into()];
        assert_eq!(
            save_ops(&form, &machines, &[]),
            Ok(vec![set(0, "Acme", r"C:\A", None)])
        );

        // Only disabled machines have a folder.
        form.folders[0].clear();
        assert_eq!(
            save_ops(&form, &machines, &[]),
            Err("Fill in a folder on a connected machine".into())
        );

        // A machine that went offline after the form opened keeps its definition, even with
        // its folder cleared: it is untouched, not removed.
        let acme = node(
            "Acme",
            vec![(0, pinfo("Acme", r"C:\A")), (1, pinfo("Acme", r"C:\B"))],
        );
        let mut form = ProjectForm::edit(&acme, 3);
        form.folders[1].clear();
        let ops = save_ops(&form, &machines, &[0, 1]).unwrap();
        assert_eq!(ops.len(), 1);
        assert!(matches!(ops[0], ProjectOp::Set { machine: 0, .. }));
    }

    #[test]
    fn save_ops_validate_name() {
        let machines = [machine("a", true, true)];
        let mut form = ProjectForm::new(&[], 1);
        form.folders[0] = r"C:\A".into();
        form.name = "x".repeat(41);
        assert_eq!(
            save_ops(&form, &machines, &[]),
            Err("A project name has at most 40 characters".into())
        );
        // Characters, not bytes, counted after trimming.
        form.name = format!("  {}  ", "é".repeat(40));
        let ops = save_ops(&form, &machines, &[]).unwrap();
        assert!(
            matches!(&ops[0], ProjectOp::Set { project, .. } if project.name == "é".repeat(40))
        );
        // Neither a name nor a folder to take it from.
        form.name.clear();
        form.folders[0].clear();
        assert_eq!(
            save_ops(&form, &machines, &[]),
            Err("Fill in a folder on a connected machine".into())
        );
        // A folder without a name of its own.
        form.folders[0] = "/".into();
        assert_eq!(
            save_ops(&form, &machines, &[]),
            Err("Name the project".into())
        );
    }

    #[test]
    fn a_new_project_without_a_name_takes_its_folders() {
        let machines = [machine("a", true, true), machine("b", true, true)];
        let long = format!(r"C:\{}", "é".repeat(50));
        for (folder, name) in [
            (r"C:\Work\Acme", "Acme"),
            (r" C:\Work\Acme Corp\ ", "Acme Corp"),
            ("/home/me/acme/", "acme"),
            (r"\\server\share", "share"),
            (long.as_str(), &*"é".repeat(40)),
        ] {
            let mut form = ProjectForm::new(&[], 2);
            form.name = "  ".into();
            form.folders[1] = folder.into();
            assert_eq!(
                save_ops(&form, &machines, &[]),
                Ok(vec![set(1, name, folder.trim(), None)]),
                "{folder:?}"
            );
        }
        // Folders with different names: one project, called after the first.
        let mut form = ProjectForm::new(&[], 2);
        form.folders = vec![r"C:\Acme".into(), "/srv/acme-web".into()];
        assert_eq!(
            save_ops(&form, &machines, &[]),
            Ok(vec![
                set(0, "Acme", r"C:\Acme", None),
                set(1, "Acme", "/srv/acme-web", None),
            ])
        );
        // A typed name wins.
        form.name = "Shop".into();
        assert_eq!(
            save_ops(&form, &machines, &[]),
            Ok(vec![
                set(0, "Shop", r"C:\Acme", None),
                set(1, "Shop", "/srv/acme-web", None),
            ])
        );
    }

    #[test]
    fn clearing_the_name_of_an_existing_project_never_renames_it() {
        let machines = [listing(machine("a", true, true), &["Shop"])];
        let mut form = ProjectForm::edit(&node("Shop", vec![(0, pinfo("Shop", r"C:\Acme"))]), 1);
        form.name.clear();
        assert_eq!(
            save_ops(&form, &machines, &form.had()),
            Err("Name the project".into())
        );
    }

    #[test]
    fn a_save_without_a_name_can_be_repeated_after_a_partial_failure() {
        let mut form = ProjectForm::new(&[], 2);
        form.folders = vec![r"C:\Acme".into(), r"D:\Acme".into()];
        form.pending = vec![(0, 1), (1, 2)];
        let mut d = Dialogs {
            form: Some(form),
            ..Dialogs::default()
        };
        let mut error = None;
        let mut outcomes = HashMap::from([(1, Outcome::Done), (2, Outcome::Failed("no".into()))]);
        d.take_answers(0, &mut outcomes, &mut error);
        d.take_answers(1, &mut outcomes, &mut error);
        let form = d.form.as_ref().unwrap();
        assert_eq!(form.stored, HashMap::from([(0, "Acme".to_owned())]));
        let machines = [
            listing(machine("a", true, true), &["Acme"]),
            machine("b", true, true),
        ];
        assert_eq!(
            save_ops(form, &machines, &form.had()),
            Ok(vec![
                set(0, "Acme", r"C:\Acme", Some("Acme")),
                set(1, "Acme", r"D:\Acme", None),
            ])
        );
    }

    #[test]
    fn the_name_field_shows_the_default_but_not_while_names_are_hidden() {
        let ctx = egui::Context::default();
        let machines = [machine("a", true, true)];
        let mut form = ProjectForm::new(&[], 1);
        let draw = |form: &mut ProjectForm| {
            frames(&ctx, vec![vec![], vec![]], |ctx| {
                show_form(ctx, form, &machines);
            })
        };
        let general = "Project name (default: the folder's name)";
        assert!(find_text(&draw(&mut form), general).is_some());
        form.folders[0] = r"C:\Work\Acme".into();
        let shown = "Project name (default: Acme)";
        assert!(find_text(&draw(&mut form), shown).is_some());
        crate::privacy::sync(&ctx, true, std::iter::empty());
        let shapes = draw(&mut form);
        assert!(find_text(&shapes, shown).is_none());
        assert!(find_text(&shapes, general).is_some());
    }

    #[test]
    fn edit_fills_folders_from_definitions() {
        let acme = node(
            "Acme",
            vec![
                (0, pinfo("Acme", r"C:\Work\Acme")),
                (2, pinfo("acme", r"D:\Café Ltd")),
                // A machine the list no longer has (machines.toml was reloaded).
                (5, pinfo("Acme", r"E:\Gone")),
            ],
        );
        let form = ProjectForm::edit(&acme, 3);
        assert_eq!(form.editing.as_deref(), Some("Acme"));
        assert_eq!(form.name, "Acme");
        assert_eq!(form.folders, [r"C:\Work\Acme", "", r"D:\Café Ltd"]);
        assert_eq!(form.color, [64, 196, 190]);
        assert!(!form.direnv, "from the first machine's definition");
        assert!(form.pending.is_empty() && form.errors.is_empty() && form.error.is_none());
        assert_eq!(form.had(), [0, 2]);
    }

    #[test]
    fn remove_ops_one_per_defining_machine() {
        let acme = node(
            "Acme",
            vec![(0, pinfo("Acme", r"C:\A")), (2, pinfo("acme ", r"C:\B"))],
        );
        assert_eq!(
            remove_ops(&acme),
            [(0, "Acme".to_owned()), (2, "acme ".to_owned())]
        );
    }

    #[test]
    fn saving_writes_one_colour_to_every_machine_that_has_it() {
        // Spec §6.1: machines disagree on the colour; the first one's wins in the tree, and a
        // Save writes it everywhere, which heals the mismatch.
        let machines = [
            listing(machine("a", true, true), &["Acme"]),
            listing(machine("b", true, true), &["acme"]),
        ];
        let mut other = pinfo("acme", r"D:\Acme");
        other.color = "#ec6c84".into();
        other.direnv = true;
        let acme = node("Acme", vec![(0, pinfo("Acme", r"C:\A")), (1, other)]);
        let form = ProjectForm::edit(&acme, 2);
        let ops = save_ops(&form, &machines, &form.had()).unwrap();
        let sent: Vec<(&str, bool, Option<&str>)> = ops
            .iter()
            .map(|op| match op {
                ProjectOp::Set {
                    project,
                    previous_name,
                    ..
                } => (
                    project.color.as_str(),
                    project.direnv,
                    previous_name.as_deref(),
                ),
                ProjectOp::Remove { .. } => panic!("{op:?}"),
            })
            .collect();
        assert_eq!(
            sent,
            [
                ("#40C4BE", false, Some("Acme")),
                ("#40C4BE", false, Some("acme"))
            ]
        );
    }

    #[test]
    fn new_forms_leave_direnv_off_and_take_the_first_unused_colour() {
        let form = ProjectForm::new(&[], 2);
        assert!(!form.direnv);
        assert_eq!(form.color, PALETTE[0]);
        assert_eq!(form.folders, ["", ""]);
        assert_eq!(form.editing, None);

        let mut used = node("Acme", vec![(0, pinfo("Acme", r"C:\A"))]);
        used.color = Some(PALETTE[0]);
        let mut other = node("Globex", vec![(0, pinfo("Globex", r"C:\G"))]);
        other.color = Some(PALETTE[2]);
        assert_eq!(
            ProjectForm::new(&[used.clone(), other], 1).color,
            PALETTE[1]
        );

        // All used: the palette starts over.
        let all: Vec<ProjectNode> = PALETTE
            .iter()
            .map(|&c| ProjectNode {
                color: Some(c),
                ..used.clone()
            })
            .collect();
        assert_eq!(ProjectForm::new(&all, 1).color, PALETTE[0]);
    }

    #[test]
    fn colours_go_on_the_wire_as_hex() {
        assert_eq!(hex([124, 108, 242]), "#7C6CF2");
        assert_eq!(hex([0, 10, 255]), "#000AFF");
    }

    /// An edit of Acme (on machines 0 and 1) to "Acme Corp", saved as requests 10 and 11.
    fn saving() -> Dialogs {
        let acme = node(
            "Acme",
            vec![
                (0, pinfo("Acme", r"C:\Work\Acme")),
                (1, pinfo("Acme", r"D:\Acme")),
            ],
        );
        let mut form = ProjectForm::edit(&acme, 2);
        form.name = "Acme Corp".into();
        form.pending = vec![(0, 10), (1, 11)];
        Dialogs {
            form: Some(form),
            ..Dialogs::default()
        }
    }

    #[test]
    fn the_form_closes_when_every_request_is_done() {
        let mut d = saving();
        let mut error = None;
        let mut outcomes = HashMap::from([(10, Outcome::Done), (99, Outcome::Done)]);
        assert!(!d.take_answers(0, &mut outcomes, &mut error));
        assert_eq!(d.form.as_ref().unwrap().pending, [(1, 11)], "still waits");
        assert_eq!(outcomes.len(), 1, "only its own answers are taken");

        let mut outcomes = HashMap::from([(11, Outcome::Done)]);
        assert!(d.take_answers(1, &mut outcomes, &mut error), "closed");
        assert!(d.form.is_none());
        assert!(outcomes.is_empty());
        assert_eq!(error, None);
    }

    #[test]
    fn a_failure_shows_under_its_machine_and_the_form_stops_waiting() {
        let mut d = saving();
        let mut error = None;
        // Review Focus 4: machine 1 went away before answering.
        let message = "Remote PC went offline before answering";
        let mut outcomes = HashMap::from([(11, Outcome::Failed(message.into()))]);
        assert!(!d.take_answers(1, &mut outcomes, &mut error));
        let mut outcomes = HashMap::from([(10, Outcome::Done)]);
        assert!(!d.take_answers(0, &mut outcomes, &mut error), "kept open");
        let form = d.form.as_ref().unwrap();
        assert!(form.pending.is_empty(), "no longer saving");
        assert_eq!(form.errors, HashMap::from([(1, message.to_owned())]));
        assert_eq!(error, None, "under the field, not at the machine");
    }

    #[test]
    fn a_second_save_after_a_partial_one_uses_each_machines_current_name() {
        // As the helpers list it after the first save: renamed on a, not on b.
        let machines = [
            listing(machine("a", true, true), &["Acme Corp"]),
            listing(machine("b", true, true), &["Acme"]),
        ];
        let mut d = saving();
        let mut error = None;
        let mut outcomes = HashMap::from([(10, Outcome::Done)]);
        d.take_answers(0, &mut outcomes, &mut error);
        let mut outcomes =
            HashMap::from([(11, Outcome::Failed("Folder not found: D:\\Acme".into()))]);
        d.take_answers(1, &mut outcomes, &mut error);

        // Machine 0 stores "Acme Corp" now, machine 1 still "Acme".
        let form = d.form.as_mut().unwrap();
        form.folders[1] = r"D:\Work\Acme".into();
        let ops = save_ops(form, &machines, &form.had()).unwrap();
        let previous: Vec<Option<&str>> = ops
            .iter()
            .map(|op| match op {
                ProjectOp::Set { previous_name, .. } => previous_name.as_deref(),
                ProjectOp::Remove { .. } => panic!("{op:?}"),
            })
            .collect();
        assert_eq!(previous, [Some("Acme Corp"), Some("Acme")]);

        // A new project saved on machine 0 only: the second save updates it there.
        let mut form = ProjectForm::new(&[], 2);
        form.name = "Globex".into();
        form.folders = vec![r"C:\G".into(), r"C:\Missing".into()];
        form.pending = vec![(0, 20), (1, 21)];
        let mut d = Dialogs {
            form: Some(form),
            ..Dialogs::default()
        };
        let mut outcomes = HashMap::from([(20, Outcome::Done)]);
        d.take_answers(0, &mut outcomes, &mut error);
        let mut outcomes = HashMap::from([(21, Outcome::Failed("Folder not found".into()))]);
        d.take_answers(1, &mut outcomes, &mut error);
        let form = d.form.as_ref().unwrap();
        assert_eq!(form.had(), [0]);
        let machines = [
            listing(machine("a", true, true), &["Globex"]),
            machine("b", true, true),
        ];
        let ops = save_ops(form, &machines, &form.had()).unwrap();
        assert!(
            matches!(&ops[0], ProjectOp::Set { machine: 0, previous_name: Some(p), .. } if p == "Globex")
        );
        assert!(matches!(
            &ops[1],
            ProjectOp::Set {
                machine: 1,
                previous_name: None,
                ..
            }
        ));
    }

    #[test]
    fn a_form_closed_while_waiting_still_has_its_answers_taken() {
        let mut d = saving();
        d.close_form();
        assert!(d.form.is_none());
        let mut error = None;
        let mut outcomes = HashMap::from([(10, Outcome::Done)]);
        d.take_answers(0, &mut outcomes, &mut error);
        assert!(outcomes.is_empty());
        assert_eq!(error, None);
        // Its failures show at the machine.
        let mut outcomes =
            HashMap::from([(11, Outcome::Failed("Folder not found: D:\\Acme".into()))]);
        d.take_answers(1, &mut outcomes, &mut error);
        assert!(outcomes.is_empty());
        assert_eq!(
            error.as_deref(),
            Some(r"Couldn't save project Acme Corp: Folder not found: D:\Acme")
        );
        assert!(d.background.is_empty());
    }

    #[test]
    fn a_form_closed_while_waiting_shows_a_missing_folder_at_the_machine() {
        let mut d = saving();
        d.close_form();
        let mut error = None;
        let mut outcomes = HashMap::from([(11, Outcome::FolderMissing(r"D:\Acme".into()))]);
        d.take_answers(1, &mut outcomes, &mut error);
        assert!(outcomes.is_empty());
        assert_eq!(
            error.as_deref(),
            Some(r"Couldn't save project Acme Corp: Folder not found: D:\Acme")
        );
    }

    #[test]
    fn a_noted_machine_that_goes_offline_drops_its_note() {
        let ctx = egui::Context::default();
        let machines = [
            machine("Remote PC", true, true),
            machine("Laptop", false, true),
        ];
        let mut form = ProjectForm::new(&[], 2);
        form.name = "Acme".into();
        form.folders = vec![r"C:\Work\Acme".into(), r"D:\New".into()];
        form.missing.insert(1, r"D:\New".into());
        let shapes = frames(&ctx, vec![vec![], vec![]], |ctx| {
            show_form(ctx, &mut form, &machines);
        });
        assert!(form.missing.is_empty(), "nothing left to confirm there");
        assert!(find_text(&shapes, "Save").is_some());
        assert!(find_text(&shapes, "Create folder and save").is_none());
    }

    #[test]
    fn rename_and_remove_failures_show_at_the_machine() {
        let mut d = Dialogs::default();
        d.track(1, 5, "Couldn't rename the session".into());
        d.track(1, 6, "Couldn't rename the session".into());
        let mut error = None;
        // Another machine's answers are not these.
        let mut outcomes = HashMap::from([(5, Outcome::Done)]);
        d.take_answers(0, &mut outcomes, &mut error);
        assert_eq!(outcomes.len(), 1);

        let mut outcomes = HashMap::from([
            (5, Outcome::Done),
            (6, Outcome::Failed("Studio is offline".into())),
        ]);
        d.take_answers(1, &mut outcomes, &mut error);
        assert!(outcomes.is_empty());
        assert!(d.background.is_empty());
        assert_eq!(
            error.as_deref(),
            Some("Couldn't rename the session: Studio is offline")
        );
    }

    #[test]
    fn failures_in_one_frame_are_all_shown_at_the_machine() {
        let mut d = Dialogs::default();
        // Two renamed sessions of one machine, and a removal there.
        d.track(1, 5, "Couldn't rename the session".into());
        d.track(1, 6, "Couldn't rename the session".into());
        d.track(1, 7, "Couldn't remove project Acme".into());
        // What the machine showed already stays.
        let mut error = Some("Couldn't connect: timed out".to_owned());
        let mut outcomes = HashMap::from([
            (5, Outcome::Failed("unknown session 1".into())),
            (6, Outcome::Failed("unknown session 2".into())),
            (7, Outcome::Failed("No project named Acme".into())),
        ]);
        d.take_answers(1, &mut outcomes, &mut error);
        assert!(outcomes.is_empty());
        assert_eq!(
            error.as_deref(),
            Some(
                "Couldn't connect: timed out\n\
                 Couldn't rename the session: unknown session 1\n\
                 Couldn't rename the session: unknown session 2\n\
                 Couldn't remove project Acme: No project named Acme"
            )
        );

        // The same failure twice shows once; past four lines the oldest go.
        let mut error = None;
        add_error(&mut error, "Studio is offline");
        add_error(&mut error, "Studio is offline");
        assert_eq!(error.as_deref(), Some("Studio is offline"));
        for n in 1..=4 {
            add_error(&mut error, &format!("failure {n}"));
        }
        assert_eq!(
            error.as_deref(),
            Some("failure 1\nfailure 2\nfailure 3\nfailure 4")
        );
    }

    #[test]
    fn a_project_renamed_elsewhere_while_the_form_is_open_sends_nothing() {
        let acme = node(
            "Acme",
            vec![(0, pinfo("Acme", r"C:\A")), (1, pinfo("Acme", r"D:\A"))],
        );
        let mut form = ProjectForm::edit(&acme, 3);
        form.color = PALETTE[3];
        // Meanwhile another Vilicus renamed it to Globex on b (b renamed its sessions too).
        let machines = [
            listing(machine("a", true, true), &["Acme"]),
            listing(machine("b", true, true), &["Globex"]),
            machine("c", true, true),
        ];
        assert_eq!(
            save_ops(&form, &machines, &form.had()),
            Err(
                "Acme was renamed or removed on b in another Vilicus; close this form and open \
                 it again"
                    .into()
            )
        );
        // Removed there instead: the same.
        let machines = [
            listing(machine("a", true, true), &["Acme"]),
            listing(machine("b", true, true), &[]),
        ];
        assert!(save_ops(&form, &machines, &form.had()).is_err());
        // A machine that went offline isn't sent anything, so its old list doesn't matter.
        let machines = [
            listing(machine("a", true, true), &[" acme "]),
            listing(machine("b", false, true), &[]),
        ];
        let ops = save_ops(&form, &machines, &form.had()).unwrap();
        assert!(matches!(
            ops.as_slice(),
            [ProjectOp::Set { machine: 0, .. }]
        ));

        // A form opened again starts from the machines' current names.
        let globex = node("Globex", vec![(1, pinfo("Globex", r"D:\A"))]);
        let form = ProjectForm::edit(&globex, 2);
        let machines = [
            machine("a", true, true),
            listing(machine("b", true, true), &["Globex"]),
        ];
        assert!(save_ops(&form, &machines, &form.had()).is_ok());
    }

    #[test]
    fn the_form_shows_a_stale_edit_under_itself() {
        let ctx = egui::Context::default();
        let acme = node("Acme", vec![(0, pinfo("Acme", r"C:\A"))]);
        let mut form = ProjectForm::edit(&acme, 1);
        let machines = [listing(machine("Remote PC", true, true), &["Globex"])];
        let mut replies = Vec::new();
        let shapes = frames(&ctx, vec![vec![], vec![]], |ctx| {
            replies.extend(show_form(ctx, &mut form, &machines));
        });
        let save = find_text(&shapes, "Save").unwrap();
        frames(&ctx, click_at(save.center()), |ctx| {
            replies.extend(show_form(ctx, &mut form, &machines));
        });
        assert!(replies.is_empty(), "nothing is sent");
        let error = form.error.as_deref().unwrap_or_default();
        assert!(
            error.starts_with("Acme was renamed or removed on Remote PC"),
            "{error}"
        );
    }

    #[test]
    fn a_rename_checks_the_name_and_asks_for_that_session_only() {
        let s = session(1, 2);
        let mut edit = LabelEdit::rename(s.machine, &s.info);
        assert_eq!(edit.text, "Login bug");
        assert_eq!(edit.submit(), Ok(None), "unchanged: nothing to send");
        let renamed = |name: &str| {
            Ok(Some(SessionAction::Rename {
                machine: 1,
                id: Uuid::from_u128(2),
                name: name.into(),
            }))
        };
        edit.text = " Sign-in bug ".into();
        assert_eq!(edit.submit(), renamed("Sign-in bug"));
        edit.text = "  ".into();
        assert_eq!(edit.submit(), renamed("."), "back to its title");
        edit.text = "x".repeat(41);
        assert_eq!(
            edit.submit(),
            Err("A session name has at most 40 characters".into())
        );

        // Without a name the field starts empty, and stays without one.
        for unnamed in [None, Some(".".to_owned())] {
            let mut s = session(1, 2);
            s.info.task = unnamed;
            let edit = LabelEdit::rename(s.machine, &s.info);
            assert_eq!(edit.text, "");
            assert_eq!(edit.submit(), Ok(None));
        }
    }

    #[test]
    fn a_rename_ends_when_its_session_leaves_the_tree() {
        let mut acme = node("Acme", vec![(0, pinfo("Acme", r"C:\A"))]);
        acme.sessions = vec![session(0, 1), session(1, 2)];
        let tree = Tree {
            projects: vec![acme],
            other: vec![session(0, 3)],
            ..Tree::default()
        };
        let open = |machine, id| LabelEdit::rename(machine, &session(machine, id).info);
        assert!(open(0, 1).is_in(&tree));
        assert!(open(1, 2).is_in(&tree));
        assert!(open(0, 3).is_in(&tree), "the root controller's");
        assert!(!open(0, 2).is_in(&tree), "another machine's");
        assert!(!open(0, 4).is_in(&tree));
    }

    /// Runs `draw` in headless frames with `events`; the last frame's shapes.
    fn frames(
        ctx: &egui::Context,
        events: Vec<Vec<egui::Event>>,
        mut draw: impl FnMut(&egui::Context),
    ) -> Vec<egui::epaint::ClippedShape> {
        let mut shapes = Vec::new();
        for events in events {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 700.0),
                )),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| draw(ui.ctx()));
            shapes = std::mem::take(&mut out.shapes);
            out.drop_without_applying_deltas();
        }
        shapes
    }

    #[test]
    fn browse_on_a_remote_machine_fills_only_its_folder_and_cancel_discards_late_replies() {
        let ctx = egui::Context::default();
        let mut old = machine("Local", true, true);
        old.folder_browser = false;
        let machines = [old, machine("Remote", true, true)];
        let mut form = ProjectForm::new(&[], 2);
        form.folders[0] = "/local/project".into();
        let mut dialogs = Dialogs {
            form: Some(form),
            ..Default::default()
        };
        let mut replies = Vec::new();
        let shapes = frames(&ctx, vec![vec![], vec![]], |ctx| {
            replies.extend(show_form(ctx, dialogs.form.as_mut().unwrap(), &machines));
        });
        let browse = find_text(&shapes, "Browse…").unwrap().center();
        frames(&ctx, click_at(browse), |ctx| {
            replies.extend(show_form(ctx, dialogs.form.as_mut().unwrap(), &machines));
        });
        assert!(matches!(
            replies.pop(),
            Some(FormReply::Browse {
                machine: 1,
                path: None,
                after: None
            })
        ));

        let mut browser = FolderBrowser::new(1);
        browser.pending = Some(42);
        dialogs.form.as_mut().unwrap().browser = Some(browser);
        let remote = "/srv/remote project";
        let listing = Outcome::Folders(vilicus_protocol::FolderListing {
            path: Some(remote.into()),
            parent: Some("/srv".into()),
            folders: vec![],
            has_more: false,
        });
        let mut answers = HashMap::from([(42, listing.clone())]);
        dialogs.take_answers(0, &mut answers, &mut None);
        assert!(answers.contains_key(&42));
        dialogs.take_answers(1, &mut answers, &mut None);
        let shapes = frames(&ctx, vec![vec![], vec![]], |ctx| {
            replies.extend(show_form(ctx, dialogs.form.as_mut().unwrap(), &machines));
        });
        assert!(find_text(&shapes, remote).is_some());
        let select = find_text(&shapes, "Use this folder").unwrap().center();
        frames(&ctx, click_at(select), |ctx| {
            replies.extend(show_form(ctx, dialogs.form.as_mut().unwrap(), &machines));
        });
        let Some(FormReply::FinishBrowse(Some(path))) = replies.pop() else {
            panic!("no selection")
        };
        dialogs.finish_browsing(Some(path));
        assert_eq!(
            dialogs.form.as_ref().unwrap().folders,
            ["/local/project", remote]
        );

        let mut browser = FolderBrowser::new(1);
        browser.pending = Some(43);
        dialogs.form.as_mut().unwrap().browser = Some(browser);
        dialogs.finish_browsing(None);
        answers.insert(43, listing);
        dialogs.take_answers(1, &mut answers, &mut None);
        assert!(answers.is_empty());
        assert_eq!(
            dialogs.form.as_ref().unwrap().folders,
            ["/local/project", remote]
        );
    }

    fn find_text(shapes: &[egui::epaint::ClippedShape], text: &str) -> Option<egui::Rect> {
        fn walk(shape: &egui::Shape, text: &str) -> Option<egui::Rect> {
            match shape {
                egui::Shape::Text(t) if t.galley.job.text == text => Some(t.visual_bounding_rect()),
                egui::Shape::Vec(v) => v.iter().find_map(|s| walk(s, text)),
                _ => None,
            }
        }
        shapes.iter().find_map(|c| walk(&c.shape, text))
    }

    fn click_at(at: egui::Pos2) -> Vec<Vec<egui::Event>> {
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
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

    #[test]
    fn the_form_shows_why_a_field_is_disabled_and_save_asks_for_the_ops() {
        let ctx = egui::Context::default();
        let machines = [
            machine("Remote PC", true, true),
            machine("Laptop", false, true),
            machine("Old box", true, false),
        ];
        let mut form = ProjectForm::new(&[], 3);
        let mut replies = Vec::new();
        let shapes = frames(&ctx, vec![vec![], vec![]], |ctx| {
            replies.extend(show_form(ctx, &mut form, &machines));
        });
        assert!(replies.is_empty());
        for text in ["New project", "Load direnv", "offline", "Remote PC", "Save"] {
            assert!(find_text(&shapes, text).is_some(), "{text} is drawn");
        }
        // The last machine is below what fits: the body scrolls to it.
        let wheel = egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -2000.0),
            source: egui::MouseWheelSource::Unknown,
            phase: egui::TouchPhase::Move,
            modifiers: egui::Modifiers::NONE,
        };
        let at = egui::Event::PointerMoved(egui::pos2(450.0, 560.0));
        let mut events = vec![vec![at], vec![wheel]];
        events.resize(40, Vec::new());
        let scrolled = frames(&ctx, events, |ctx| {
            replies.extend(show_form(ctx, &mut form, &machines));
        });
        let why = "Update the helper to use projects here";
        assert!(find_text(&scrolled, why).is_some());

        // Save without a folder: the form says why and asks nothing.
        let save = find_text(&shapes, "Save").unwrap();
        frames(&ctx, click_at(save.center()), |ctx| {
            replies.extend(show_form(ctx, &mut form, &machines));
        });
        assert!(replies.is_empty());
        assert_eq!(
            form.error.as_deref(),
            Some("Fill in a folder on a connected machine")
        );

        form.name = "Acme".into();
        form.folders[0] = r"C:\Work\Acme".into();
        crate::privacy::sync(&ctx, true, ["Acme"].into_iter());
        let shapes = frames(&ctx, vec![vec![]], |ctx| {
            replies.extend(show_form(ctx, &mut form, &machines));
        });
        assert!(find_text(&shapes, "Acme").is_none());
        assert!(find_text(&shapes, r"C:\Work\Acme").is_none());
        let save = find_text(&shapes, "Save").unwrap();
        frames(&ctx, click_at(save.center()), |ctx| {
            replies.extend(show_form(ctx, &mut form, &machines));
        });
        match replies.as_slice() {
            [FormReply::Save(ops, controllers)] => {
                assert!(controllers.is_empty());
                assert_eq!(ops.as_slice(), [set(0, "Acme", r"C:\Work\Acme", None)]);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(form.error, None);

        // Waiting, with a machine's answer under its field.
        form.pending = vec![(0, 1)];
        form.errors
            .insert(1, "Laptop went offline before answering".into());
        let shapes = frames(&ctx, vec![vec![]], |ctx| {
            replies.extend(show_form(ctx, &mut form, &machines));
        });
        assert!(find_text(&shapes, "Saving…").is_some());
        assert!(find_text(&shapes, "Laptop went offline before answering").is_some());
    }

    #[test]
    fn the_controller_section_is_for_an_existing_project_on_a_machine_with_controllers() {
        let ctx = egui::Context::default();
        let mut with = listing(machine("Remote PC", true, true), &["Acme"]);
        with.controllers_feature = true;
        let acme = node("Acme", vec![(0, pinfo("Acme", r"C:\A"))]);
        // A new project has none; neither has one on a machine without controllers.
        let mut new = ProjectForm::new(&[], 1);
        new.load_controller(std::slice::from_ref(&with));
        assert!(new.controller.is_none());
        let mut plain = ProjectForm::edit(&acme, 1);
        plain.load_controller(&[listing(machine("Remote PC", true, true), &["Acme"])]);
        assert!(plain.controller.is_none());

        let machines = [with];
        let mut form = ProjectForm::edit(&acme, 1);
        form.load_controller(&machines);
        let mut replies = Vec::new();
        form.tab = Tab::Controller;
        let shapes = frames(&ctx, vec![vec![], vec![]], |ctx| {
            replies.extend(show_form(ctx, &mut form, &machines));
        });
        for text in [
            "General",
            "Controller",
            "Run the controller",
            "Instructions",
            "Summary now",
        ] {
            assert!(find_text(&shapes, text).is_some(), "{text} is drawn");
        }
        // Untouched, Save sends no controller settings.
        let save = find_text(&shapes, "Save").unwrap();
        frames(&ctx, click_at(save.center()), |ctx| {
            replies.extend(show_form(ctx, &mut form, &machines));
        });
        match replies.as_slice() {
            [FormReply::Save(_, controllers)] => assert!(controllers.is_empty()),
            other => panic!("{other:?}"),
        }
        replies.clear();
        // Turned on with a bad time: the form says why and sends nothing.
        {
            let section = form.controller.as_mut().unwrap();
            section.form.on = true;
            section.form.summary_time = "9".into();
        }
        let shapes = frames(&ctx, vec![vec![]], |ctx| {
            replies.extend(show_form(ctx, &mut form, &machines));
        });
        let save = find_text(&shapes, "Save").unwrap();
        frames(&ctx, click_at(save.center()), |ctx| {
            replies.extend(show_form(ctx, &mut form, &machines));
        });
        assert!(replies.is_empty());
        assert_eq!(
            form.error.as_deref(),
            Some("Summary time must look like 09:00")
        );
        // Fixed, it goes to the chosen machine with the project's name.
        form.controller.as_mut().unwrap().form.summary_time = "08:30".into();
        let shapes = frames(&ctx, vec![vec![]], |ctx| {
            replies.extend(show_form(ctx, &mut form, &machines));
        });
        let save = find_text(&shapes, "Save").unwrap();
        frames(&ctx, click_at(save.center()), |ctx| {
            replies.extend(show_form(ctx, &mut form, &machines));
        });
        match replies.as_slice() {
            [FormReply::Save(_, controllers)] => {
                assert_eq!(controllers.len(), 1);
                let ControllerRequest::Set(m, s) = &controllers[0] else {
                    panic!("{controllers:?}")
                };
                assert_eq!(*m, 0);
                assert_eq!(s.project.as_deref(), Some("Acme"));
                assert!(s.on);
                assert_eq!(s.summary_time, "08:30");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_untouched_section_never_moves_a_controller_whose_machine_is_offline() {
        let ctx = egui::Context::default();
        let mut here = listing(machine("Remote PC", true, true), &["Acme"]);
        here.controllers_feature = true;
        // The controller is on machine 1, which is offline now.
        let mut away = listing(machine("Laptop", false, true), &["Acme"]);
        away.controllers_feature = true;
        away.controllers = vec![vilicus_client::ControllerInfo {
            settings: vilicus_client::ControllerSettings {
                project: Some("Acme".into()),
                on: true,
                folder: None,
                instructions: "Staging: yes".into(),
                codex_skip_permissions: false,
                provider: Default::default(),
                schedules: None,
                summary_time: "09:00".into(),
            },
            rev: 5,
            session: None,
            gave_up: false,
            missed_summary: false,
            factory: None,
            schedule_status: Default::default(),
            last_summary: None,
        }];
        let machines = [here, away];
        let acme = node("Acme", vec![(0, pinfo("Acme", r"C:\A"))]);
        let mut form = ProjectForm::edit(&acme, 2);
        form.load_controller(&machines);
        assert_eq!(form.controller.as_ref().unwrap().form.machine, 1);
        // Only the colour changes.
        form.color = PALETTE[5];
        form.tab = Tab::Controller;
        let mut replies = Vec::new();
        let shapes = frames(&ctx, vec![vec![], vec![]], |ctx| {
            replies.extend(show_form(ctx, &mut form, &machines));
        });
        assert!(find_text(&shapes, "Laptop (offline)").is_some());
        let save = find_text(&shapes, "Save").unwrap();
        frames(&ctx, click_at(save.center()), |ctx| {
            replies.extend(show_form(ctx, &mut form, &machines));
        });
        match replies.as_slice() {
            [FormReply::Save(ops, controllers)] => {
                assert!(!ops.is_empty());
                assert!(controllers.is_empty(), "{controllers:?}");
            }
            other => panic!("{other:?}"),
        }
        let section = form.controller.as_ref().unwrap();
        assert_eq!(section.form, section.initial);
        assert_eq!(section.form.machine, 1);
    }

    #[test]
    fn a_project_only_on_an_offline_machine_can_still_turn_its_controller_off() {
        // The reported case: Acme lives only on Laptop (offline, no tasks), whose controller
        // is on; Remote PC is connected but has no folder for it.
        let ctx = egui::Context::default();
        let mut here = machine("Remote PC", true, true);
        here.net.member_ids = vec![Uuid::from_u128(10)];
        here.controllers_feature = true;
        let mut away = listing(machine("Laptop", false, true), &["Acme"]);
        away.controllers_feature = true;
        away.net.id = Some(Uuid::from_u128(10));
        away.controllers = vec![vilicus_client::ControllerInfo {
            settings: vilicus_client::ControllerSettings {
                project: Some("Acme".into()),
                on: true,
                folder: None,
                instructions: "Staging: yes".into(),
                codex_skip_permissions: false,
                provider: Default::default(),
                schedules: None,
                summary_time: "09:00".into(),
            },
            rev: 5,
            session: None,
            gave_up: false,
            missed_summary: false,
            factory: None,
            schedule_status: Default::default(),
            last_summary: None,
        }];
        let machines = [here, away];
        let acme = node("Acme", vec![(1, pinfo("Acme", r"C:\A"))]);
        let save_with = |change: &dyn Fn(&mut ProjectForm)| {
            let mut form = ProjectForm::edit(&acme, 2);
            form.load_controller(&machines);
            let section = form.controller.as_mut().expect("the Controller section");
            assert!(section.form.on && section.form.machine == 1);
            section.form.on = false;
            change(&mut form);
            let mut replies = Vec::new();
            let shapes = frames(&ctx, vec![vec![], vec![]], |ctx| {
                replies.extend(show_form(ctx, &mut form, &machines));
            });
            let save = find_text(&shapes, "Save").unwrap();
            frames(&ctx, click_at(save.center()), |ctx| {
                replies.extend(show_form(ctx, &mut form, &machines));
            });
            (replies, form)
        };
        // Only On unticked: the turn-off goes through Remote PC, nothing else is sent.
        let (replies, _) = save_with(&|_| {});
        match replies.as_slice() {
            [FormReply::Save(ops, controllers)] => {
                assert!(ops.is_empty(), "{ops:?}");
                assert_eq!(
                    controllers[..],
                    [ControllerRequest::TurnOffAway {
                        via: 0,
                        project: Some("Acme".into()),
                        machine: Uuid::from_u128(10),
                    }]
                );
            }
            other => panic!("{other:?}"),
        }
        // A project change can't reach Laptop: nothing is sent, and the form says why.
        let (replies, form) = save_with(&|form| form.color = PALETTE[5]);
        assert!(replies.is_empty(), "{replies:?}");
        assert_eq!(
            form.error.as_deref(),
            Some("Fill in a folder on a connected machine")
        );
    }

    /// Acme on "Remote PC", whose controller has these schedules.
    fn with_schedules(prompts: &[&str]) -> (Vec<MachineView>, ProjectForm) {
        let mut desk = listing(machine("Remote PC", true, true), &["Acme"]);
        desk.controllers_feature = true;
        desk.scheduler = true;
        desk.direct_project_schedules = true;
        let schedules = (prompts.iter().enumerate())
            .map(|(i, prompt)| vilicus_client::PromptSchedule {
                id: Uuid::from_u128(i as u128 + 1),
                enabled: true,
                minutes: 30,
                target: vilicus_client::ScheduleTarget::Controller,
                prompt: (*prompt).into(),
                skip_permissions: None,
                cron: None,
            })
            .collect();
        desk.controllers = vec![vilicus_client::ControllerInfo {
            settings: vilicus_client::ControllerSettings {
                project: Some("Acme".into()),
                on: true,
                folder: None,
                instructions: "Staging: yes".into(),
                codex_skip_permissions: false,
                provider: Default::default(),
                schedules: Some(schedules),
                summary_time: "09:00".into(),
            },
            rev: 5,
            session: None,
            gave_up: false,
            missed_summary: false,
            factory: None,
            schedule_status: Default::default(),
            last_summary: None,
        }];
        let machines = vec![desk];
        let acme = node("Acme", vec![(0, pinfo("Acme", r"C:\A"))]);
        let mut form = ProjectForm::edit(&acme, 1);
        form.load_controller(&machines);
        (machines, form)
    }

    /// The form in a window of `size` points at `scale` pixels per point, after `events` and
    /// until it is still: every text drawn, where it is and what of it can be seen.
    struct Window {
        ctx: egui::Context,
        size: egui::Vec2,
        scale: f32,
    }

    impl Window {
        fn new(width: f32, height: f32, scale: f32) -> Window {
            Window {
                ctx: egui::Context::default(),
                size: egui::vec2(width, height),
                scale,
            }
        }

        fn draw(
            &self,
            form: &mut ProjectForm,
            machines: &[MachineView],
            events: Vec<Vec<egui::Event>>,
        ) -> (Vec<FormReply>, Vec<egui::epaint::ClippedShape>) {
            let (mut replies, mut shapes) = (Vec::new(), Vec::new());
            for events in events.into_iter().chain(vec![Vec::new(); 3]) {
                let mut raw = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)),
                    events,
                    ..Default::default()
                };
                let id = raw.viewport_id;
                raw.viewports.get_mut(&id).unwrap().native_pixels_per_point = Some(self.scale);
                let mut out = self.ctx.run_ui(raw, |ui| {
                    replies.extend(show_form(ui.ctx(), form, machines));
                });
                shapes = std::mem::take(&mut out.shapes);
                out.drop_without_applying_deltas();
            }
            (replies, shapes)
        }

        fn click(
            &self,
            form: &mut ProjectForm,
            machines: &[MachineView],
            text: &str,
        ) -> (Vec<FormReply>, Vec<egui::epaint::ClippedShape>) {
            let (_, shapes) = self.draw(form, machines, vec![]);
            let at = find_text(&shapes, text).unwrap_or_else(|| panic!("{text} is drawn"));
            self.draw(form, machines, click_at(at.center()))
        }
    }

    #[test]
    fn long_prompts_never_push_the_buttons_out_of_the_window() {
        let lines = "Review the open pull requests.\n".repeat(400);
        let unbroken = "x".repeat(15_000);
        let (machines, form) = with_schedules(&[&lines, &unbroken]);
        for (width, height, scale) in [
            (1280.0, 800.0, 1.0),
            (853.0, 533.0, 1.5),
            (640.0, 400.0, 2.0),
            (420.0, 340.0, 1.0),
        ] {
            let window = Window::new(width, height, scale);
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, window.size);
            let mut views = vec![(Tab::General, None), (Tab::Controller, None)];
            for schedule in [None, Some(Uuid::from_u128(1)), Some(Uuid::from_u128(2))] {
                views.push((Tab::Schedules, schedule));
            }
            let mut save_at = None;
            for (tab, schedule) in views {
                let mut form = form.clone();
                form.tab = tab;
                form.description.clone_from(&lines);
                let section = form.controller.as_mut().unwrap();
                section.schedule = schedule;
                section.form.instructions.clone_from(&unbroken);
                let (_, shapes) = window.draw(&mut form, &machines, vec![]);
                let what = format!("{tab:?} {schedule:?} at {width}x{height}");
                for text in [
                    "Edit Acme",
                    "×",
                    "General",
                    "Controller",
                    "Schedules (2)",
                    "Save",
                    "Cancel",
                ] {
                    let at = find_text(&shapes, text).unwrap_or_else(|| panic!("{text}: {what}"));
                    assert!(screen.contains_rect(at), "{text} at {at:?}: {what}");
                }
                // The dialog keeps its size, so nothing jumps from tab to tab.
                let save = find_text(&shapes, "Save").unwrap().center();
                assert_eq!(*save_at.get_or_insert(save), save, "{what}");
                // Nothing in the body is drawn over the buttons, or past the sides.
                for shape in &shapes {
                    let egui::Shape::Text(t) = &shape.shape else {
                        continue;
                    };
                    let seen = t.visual_bounding_rect().intersect(shape.clip_rect);
                    let long = t.galley.job.text.len() > 1_000;
                    assert!(
                        !long || !seen.is_positive() || seen.bottom() < save.y - 10.0,
                        "{seen:?}: {what}"
                    );
                    assert!(
                        !long || t.visual_bounding_rect().right() <= width,
                        "wraps: {what}"
                    );
                }
            }
        }
    }

    /// Two schedules' prompts are drawn at the same place: neither the scroll position nor what
    /// Ctrl+Z brings back may go from one to the other.
    #[test]
    fn each_schedules_prompt_keeps_its_own_scrolling_and_undo() {
        let first = "Review the open pull requests.\n".repeat(100);
        let second = "Read the overnight logs.\n".repeat(100);
        let (machines, mut form) = with_schedules(&[&first, &second]);
        let window = Window::new(900.0, 700.0, 1.0);
        form.tab = Tab::Schedules;
        let open = |form: &mut ProjectForm, n: u128, events| {
            form.controller.as_mut().unwrap().schedule = Some(Uuid::from_u128(n));
            window.draw(form, &machines, vec![]);
            window.draw(form, &machines, events).1
        };
        let prompt = |form: &ProjectForm, n: usize| {
            let schedules = &form.controller.as_ref().unwrap().form.schedules;
            schedules.as_ref().unwrap()[n - 1].prompt.clone()
        };

        let top = find_text(&open(&mut form, 1, vec![]), &first)
            .unwrap()
            .top();
        let over = egui::pos2(window.size.x / 2.0, top + 40.0);
        let mut wheel = vec![vec![egui::Event::PointerMoved(over)]];
        wheel.push(vec![egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -300.0),
            source: egui::MouseWheelSource::Unknown,
            phase: egui::TouchPhase::Move,
            modifiers: egui::Modifiers::NONE,
        }]);
        wheel.extend(vec![Vec::new(); 30]);
        let scrolled = find_text(&open(&mut form, 1, wheel), &first).unwrap().top();
        assert!(scrolled < top - 100.0, "scrolled: {top} to {scrolled}");
        let other = find_text(&open(&mut form, 2, vec![]), &second).unwrap();
        assert_eq!(other.top(), top, "the second starts at its top");
        let back = find_text(&open(&mut form, 1, vec![]), &first).unwrap();
        assert_eq!(back.top(), scrolled, "the first is where it was");

        let mut edit = click_at(over);
        edit.push(vec![egui::Event::Text("!".into())]);
        open(&mut form, 1, edit);
        assert_ne!(prompt(&form, 1), first, "typed into the first");
        let mut undo = click_at(over);
        undo.push(vec![egui::Event::Key {
            key: egui::Key::Z,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        }]);
        open(&mut form, 2, undo);
        assert_eq!(prompt(&form, 2), second, "nothing of the first came back");
    }

    #[test]
    fn one_save_takes_the_edits_of_every_tab() {
        let (machines, mut form) = with_schedules(&["Check PRs", "Inspect logs"]);
        let window = Window::new(900.0, 700.0, 1.0);
        let typed = |text: &str| vec![vec![egui::Event::Text(text.into())]];
        // General: the name has the keyboard.
        window.draw(&mut form, &machines, vec![]);
        window.draw(&mut form, &machines, typed(" Ltd"));
        assert_eq!(form.name, "Acme Ltd");
        window.click(&mut form, &machines, "Controller");
        window.click(&mut form, &machines, "Staging: yes");
        window.draw(&mut form, &machines, typed("!"));
        // Schedules: the list, one of them, back, and the other.
        let (_, shapes) = window.click(&mut form, &machines, "Schedules (2)");
        assert!(find_text(&shapes, "Check PRs").is_some());
        assert!(find_text(&shapes, "Every 30 min · New session").is_some());
        window.click(&mut form, &machines, "Check PRs");
        window.click(&mut form, &machines, "Check PRs");
        window.draw(&mut form, &machines, typed("!"));
        window.click(&mut form, &machines, "‹ All schedules");
        window.click(&mut form, &machines, "Inspect logs");
        window.click(&mut form, &machines, "Inspect logs");
        window.draw(&mut form, &machines, typed("!"));
        let (_, shapes) = window.click(&mut form, &machines, "General");
        assert!(find_text(&shapes, "Unsaved changes").is_some());
        assert_eq!(form.name, "Acme Ltd", "kept");
        let (replies, _) = window.click(&mut form, &machines, "Save");
        let [FormReply::Save(ops, controllers)] = replies.as_slice() else {
            panic!("{replies:?}")
        };
        let [
            ProjectOp::Set {
                project,
                previous_name,
                ..
            },
        ] = ops.as_slice()
        else {
            panic!("{ops:?}")
        };
        assert_eq!(project.name, "Acme Ltd");
        assert_eq!(previous_name.as_deref(), Some("Acme"));
        let [ControllerRequest::Set(0, settings)] = controllers.as_slice() else {
            panic!("{controllers:?}")
        };
        assert_eq!(settings.instructions.replace('!', ""), "Staging: yes");
        assert!(settings.instructions.contains('!'));
        let prompts = settings.schedules.as_ref().unwrap().iter();
        assert_eq!(prompts.filter(|s| s.prompt.contains('!')).count(), 2);
    }

    #[test]
    fn a_refused_save_opens_the_field_and_marks_it_until_it_is_fixed() {
        let (machines, mut form) = with_schedules(&["Check PRs", " "]);
        let window = Window::new(900.0, 700.0, 1.0);
        form.controller.as_mut().unwrap().form.summary_time = "9".into();
        let empty = "Enter a scheduled prompt of up to 16 KiB";
        // From General, the first problem's tab opens, with the schedule it is about.
        let (replies, shapes) = window.click(&mut form, &machines, "Save");
        assert!(replies.is_empty(), "{replies:?}");
        assert_eq!(form.tab, Tab::Schedules);
        let section = form.controller.as_ref().unwrap();
        assert_eq!(section.schedule, Some(Uuid::from_u128(2)));
        assert!(find_text(&shapes, empty).is_some());
        assert!(find_text(&shapes, "Fix the marked fields to save").is_some());
        // Its prompt has the keyboard. Fixed, its mark goes; the other problem stays marked.
        let events = vec![vec![egui::Event::Text("Inspect logs".into())]];
        let (_, shapes) = window.draw(&mut form, &machines, events);
        let section = form.controller.as_ref().unwrap();
        let prompt = &section.form.schedules.as_ref().unwrap()[1].prompt;
        assert_eq!(prompt.trim(), "Inspect logs");
        assert!(find_text(&shapes, empty).is_none());
        let time = "Summary time must look like 09:00";
        assert_eq!(form.error.as_deref(), Some(time));
        let (_, shapes) = window.click(&mut form, &machines, "Controller");
        assert!(find_text(&shapes, time).is_some());
        form.controller.as_mut().unwrap().form.summary_time = "09:30".into();
        let (_, shapes) = window.draw(&mut form, &machines, vec![]);
        assert_eq!(form.error, None);
        assert!(find_text(&shapes, "Unsaved changes").is_some());
        let (replies, _) = window.click(&mut form, &machines, "Save");
        assert!(matches!(replies.as_slice(), [FormReply::Save(..)]));
    }

    #[test]
    fn a_missing_folder_brings_its_note_into_view() {
        let (mut machines, mut form) = with_schedules(&["Check PRs"]);
        // The last of many machines: far below what fits.
        machines.extend((0..12).map(|i| machine(&format!("Machine {i}"), true, true)));
        machines.push(machine("Studio", true, true));
        let last = machines.len() - 1;
        form.tab = Tab::Schedules;
        form.folders.resize(machines.len(), String::new());
        form.folders[last] = r"C:\New".into();
        form.pending = vec![(last, 7)];
        let mut dialogs = Dialogs {
            form: Some(form),
            ..Default::default()
        };
        let mut outcomes = HashMap::from([(7, Outcome::FolderMissing(r"C:\New".into()))]);
        dialogs.take_answers(last, &mut outcomes, &mut None);
        let form = dialogs.form.as_mut().unwrap();
        let window = Window::new(900.0, 700.0, 1.0);
        let (_, shapes) = window.draw(form, &machines, vec![Vec::new(); 60]);
        let note = r"C:\New doesn't exist on Studio: it will be created";
        let note = find_text(&shapes, note).expect("the note");
        let save = find_text(&shapes, "Create folder and save").unwrap();
        assert!(note.bottom() < save.top(), "above the buttons");
    }

    #[test]
    fn an_agents_schedule_changes_arrive_whichever_tab_shows() {
        let (mut machines, mut form) = with_schedules(&["Check PRs"]);
        let window = Window::new(900.0, 700.0, 1.0);
        window.draw(&mut form, &machines, vec![]);
        let schedules = &mut machines[0].controllers[0].settings.schedules;
        schedules.as_mut().unwrap()[0].minutes = 45;
        let (_, shapes) = window.draw(&mut form, &machines, vec![]);
        let section = form.controller.as_ref().unwrap();
        assert_eq!(section.form.schedules.as_ref().unwrap()[0].minutes, 45);
        assert!(
            find_text(&shapes, "Unsaved changes").is_none(),
            "not the user's"
        );
        // Removed while it is open in the editor: the list shows again.
        form.tab = Tab::Schedules;
        form.controller.as_mut().unwrap().schedule = Some(Uuid::from_u128(1));
        machines[0].controllers[0].settings.schedules = Some(vec![]);
        let (_, shapes) = window.draw(&mut form, &machines, vec![]);
        assert!(find_text(&shapes, "No scheduled prompts").is_some());
    }

    #[test]
    fn the_remove_question_names_the_project() {
        let ctx = egui::Context::default();
        let acme = node("Acme", vec![(0, pinfo("Acme", r"C:\A"))]);
        let mut offline = machine("Laptop", false, true);
        offline.projects = vec![pinfo("acme", r"C:\L")];
        let machines = [machine("Remote PC", true, true), offline];
        let mut answers = Vec::new();
        let shapes = frames(&ctx, vec![vec![], vec![]], |ctx| {
            answers.extend(show_remove(ctx, &acme, &machines));
        });
        assert!(answers.is_empty());
        assert!(
            find_text(
                &shapes,
                "Remove Acme? Its folders are forgotten on every machine; its sessions keep running."
            )
            .is_some()
        );
        assert!(find_text(&shapes, "Laptop is offline and keeps its folder for now.").is_some());
        let remove = find_text(&shapes, "Remove").unwrap();
        frames(&ctx, click_at(remove.center()), |ctx| {
            answers.extend(show_remove(ctx, &acme, &machines));
        });
        assert_eq!(answers, [true]);
    }
}
