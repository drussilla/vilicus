//! Controller settings in the window: the form behind the project form's
//! Controller section and the root controller's own dialog, and what the sidebar asks for.
//!
//! What goes to which machine is worked out by pure functions (`check`, `current`,
//! `requests`). The app sends the requests; the dialogs draw from the `MachineView` copies and
//! never lock a machine. Only machines whose helper lists `controllers` are offered.

use std::collections::HashMap;

use crate::project_form::FormReply;
use eframe::egui::{
    self, Align, ComboBox, Key, Label, Modifiers, Response, RichText, TextEdit, Ui,
};
use vilicus_client::{
    AgentProvider, ControllerClaim, ControllerInfo, ControllerSettings, Outcome, RequestId,
};
use vilicus_client::{PromptSchedule, SchedulePatch, Uuid, cron::Cron};

mod scheduler;

use crate::{
    dialog,
    sidebar::entered,
    theme::{self, color},
    tree::{self, MachineView},
};

/// The helper's limit on the user's instructions, in characters.
const INSTRUCTIONS_MAX: usize = 20_000;
/// The helper's limit on a schedule's prompt, in bytes.
const PROMPT_MAX: usize = 16 * 1024;
/// A project controller's summary time until the user picks another.
const DEFAULT_SUMMARY_TIME: &str = "09:00";

/// What a controller row's menu and the root row ask the app for.
#[derive(Clone, Debug, PartialEq)]
pub enum ControllerAction {
    /// "Edit…" of the controller of the project with this key: its form, on the Controller tab.
    Edit(String),
    SuggestAutomations {
        machine: usize,
        project: String,
    },
    OpenScheduler(Option<String>),
    Factory {
        machine: usize,
        project: String,
    },
    /// "Set up…" or "Edit…" of the root controller.
    OpenRoot,
    /// "Turn off": what to send (`turn_off_request`).
    TurnOff(ControllerRequest),
}

/// One request a controller's Save or Turn off sends.
#[derive(Clone, Debug, PartialEq)]
pub enum ControllerRequest {
    /// These settings to this machine (`set_controller`).
    Set(usize, ControllerSettings),
    /// The machine that runs the controller is away: machine `via` records turning it off
    /// (`turn_off_controller`), and `machine` (that member's id) turns it off when it is back.
    TurnOffAway {
        via: usize,
        project: Option<String>,
        machine: Uuid,
    },
}

impl ControllerRequest {
    /// Sends it; the machine it went to and its request id.
    pub fn send(self, client: &vilicus_client::Client) -> (usize, RequestId) {
        match self {
            ControllerRequest::Set(m, settings) => (m, client.set_controller(m, settings)),
            ControllerRequest::TurnOffAway {
                via,
                project,
                machine,
            } => (via, client.turn_off_controller(via, project, machine)),
        }
    }
}

/// The helpers' order of claims (`controllers::beats`): the higher rev, then the higher
/// machine id, then on.
fn claim_order(c: &ControllerClaim) -> (u64, Uuid, bool) {
    (c.rev, c.machine, c.on)
}

/// Whether connected machine `o` is in a network with the member `id`: it lists `id` among its
/// network's members. Claims are per network: only such a machine's claims reach `id`, and only
/// a turn-off it records gets there.
fn in_network_of(o: &MachineView, id: Uuid) -> bool {
    o.online && o.net.member_ids.contains(&id)
}

/// Whether `info`, machine `m`'s setting, is out of date: it says on, `m` is offline, and the
/// claim that wins for the controller across the lists of the connected machines in `m`'s
/// network (`in_network_of`; in the helpers' order, `claim_order`) beats `m`'s own and turns
/// it off there, as `apply_claims` does when it reaches `m`: a turn-on on another machine, or
/// a turn-off of `m`. A turn-off of another machine changes nothing for `m`, nor does a peer's
/// older claim another peer has a newer one than, nor a claim of another network.
fn superseded(m: usize, info: &ControllerInfo, machines: &[MachineView]) -> bool {
    let Some(v) = machines.get(m) else {
        return false;
    };
    let Some(id) = v.net.id else {
        return false;
    };
    if v.online || !info.settings.on {
        return false;
    }
    let key = info.settings.project.as_deref().map(tree::key_of);
    let winner = (machines.iter().filter(|o| in_network_of(o, id)))
        .flat_map(|o| &o.claims)
        .filter(|c| c.project == key)
        .max_by_key(|c| claim_order(c));
    let Some(winner) = winner else {
        return false;
    };
    let ours = (info.rev, id, true);
    claim_order(winner) > ours && (winner.on != (winner.machine == id))
}

/// How to turn off the controller that runs on machine `holder` (`project`: its project, `None`
/// for the root's), with `off` its settings turned off: to `holder` itself while it is
/// connected; while it is away, through a connected machine that records turn-offs and lists
/// `holder` among its network's members (`in_network_of`: a machine of another network could
/// never deliver it), this computer's first. An error says why neither can take it.
pub fn turn_off_request(
    holder: usize,
    project: Option<&str>,
    off: ControllerSettings,
    machines: &[MachineView],
) -> Result<ControllerRequest, String> {
    let v = machines.get(holder).ok_or("That machine is gone")?;
    if v.online {
        return Ok(ControllerRequest::Set(holder, off));
    }
    let away = || {
        format!(
            "{} is offline, and no connected machine of its network can turn its controller \
             off for it",
            v.name
        )
    };
    let machine = v.net.id.ok_or_else(away)?;
    let usable = |(_, o): &(usize, &MachineView)| o.remote_off && in_network_of(o, machine);
    let mut via = machines.iter().enumerate().filter(usable);
    let via = (via.clone().find(|(_, o)| o.local))
        .or_else(|| via.next())
        .map(|(m, _)| m)
        .ok_or_else(away)?;
    Ok(ControllerRequest::TurnOffAway {
        via,
        project: project.map(|p| p.trim().to_owned()),
        machine,
    })
}

/// One controller's settings as the user edits them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControllerForm {
    saved_schedules: Option<Vec<PromptSchedule>>,
    pub schedules: Option<Vec<PromptSchedule>>,
    /// The machine that runs it.
    pub machine: usize,
    pub provider: AgentProvider,
    pub codex_skip_permissions: bool,
    pub on: bool,
    pub instructions: String,
    /// `HH:MM`; a project controller's (the root has none).
    pub summary_time: String,
    /// The root controller's folder (a project controller works in the project's folder).
    pub folder: String,
}

impl ControllerForm {
    /// A form for a controller nobody set up: off, on `machine`, with the default time.
    pub fn new(machine: usize) -> ControllerForm {
        ControllerForm {
            saved_schedules: None,
            schedules: None,
            machine,
            provider: AgentProvider::Claude,
            codex_skip_permissions: false,
            on: false,
            instructions: String::new(),
            summary_time: DEFAULT_SUMMARY_TIME.to_owned(),
            folder: String::new(),
        }
    }

    /// The form for the controller of `project` (`None`: the root) as `machines` have it now:
    /// its current setting, else a new one on the first of `offered`.
    pub fn open(project: Option<&str>, machines: &[MachineView], offered: &[usize]) -> Self {
        match ControllerForm::current(project, machines) {
            Some((machine, info)) => {
                let s = info.settings;
                ControllerForm {
                    saved_schedules: s.schedules.clone(),
                    schedules: s.schedules,
                    machine,
                    provider: s.provider,
                    codex_skip_permissions: s.codex_skip_permissions,
                    on: s.on,
                    instructions: s.instructions,
                    summary_time: if s.summary_time.trim().is_empty() {
                        DEFAULT_SUMMARY_TIME.to_owned()
                    } else {
                        s.summary_time
                    },
                    folder: s.folder.unwrap_or_default(),
                }
            }
            None => ControllerForm::new(offered.first().copied().unwrap_or(0)),
        }
    }

    // Incorporate agent edits into the open form while retaining its unsaved changes.
    fn refresh_schedules(&mut self, latest: &Option<Vec<PromptSchedule>>) {
        if latest == &self.saved_schedules {
            return;
        }
        let base = self.saved_schedules.as_deref().unwrap_or_default();
        let drafts = self.schedules.as_deref().unwrap_or_default();
        let mut merged = latest.clone().unwrap_or_default();
        merged
            .retain(|s| !base.iter().any(|b| b.id == s.id) || drafts.iter().any(|d| d.id == s.id));
        for draft in drafts.iter().filter(|d| !base.contains(d)) {
            if let Some(saved) = merged.iter_mut().find(|s| s.id == draft.id) {
                if let Some(original) = base.iter().find(|s| s.id == draft.id) {
                    SchedulePatch::between(original, draft).apply(saved);
                } else {
                    saved.clone_from(draft);
                }
            } else {
                merged.push(draft.clone());
            }
        }
        self.schedules = if merged.is_empty() && latest.is_none() {
            None
        } else {
            Some(merged)
        };
        self.saved_schedules.clone_from(latest);
    }

    /// Why these settings would be refused, with the helper's own sentences. `root`: the root
    /// controller (no summary time; a folder while it is on). Whether the project has a
    /// folder on the machine is the helper's to say.
    pub fn problems(&self, root: bool) -> Vec<Problem> {
        let mut problems: Vec<Problem> = (self.schedules.iter().flatten())
            .filter_map(|s| schedule_problem(s, root))
            .collect();
        if !root {
            let time = self.summary_time.trim();
            let two = |part: &str, below: u8| {
                part.len() == 2
                    && part.bytes().all(|b| b.is_ascii_digit())
                    && part.parse::<u8>().is_ok_and(|n| n < below)
            };
            if !(time.split_once(':')).is_some_and(|(h, m)| two(h, 24) && two(m, 60)) {
                problems.push(Problem::new(
                    Place::SummaryTime,
                    "Summary time must look like 09:00",
                ));
            }
        }
        if self.instructions.chars().count() > INSTRUCTIONS_MAX {
            problems.push(Problem::new(
                Place::Instructions,
                "Instructions must be at most 20,000 characters",
            ));
        }
        if root && self.on && self.folder.trim().is_empty() {
            problems.push(Problem::new(
                Place::RootFolder,
                "The root controller needs a folder",
            ));
        }
        problems
    }

    /// The machine that has `project`'s controller (`None`: the root's) and what it holds: the
    /// machine whose setting is on with the highest `rev`, else the newest setting. A setting
    /// of an offline machine that a newer claim beats (`superseded`) counts, and is given, as
    /// off: that machine turns it off when it is back.
    pub fn current(
        project: Option<&str>,
        machines: &[MachineView],
    ) -> Option<(usize, ControllerInfo)> {
        Self::current_ref(project, machines).map(|(m, c, on)| {
            let mut c = c.clone();
            c.settings.on = on;
            (m, c)
        })
    }

    /// As `current`, with whether it is on (its setting, unless `superseded`).
    fn current_ref<'a>(
        project: Option<&str>,
        machines: &'a [MachineView],
    ) -> Option<(usize, &'a ControllerInfo, bool)> {
        let key = project.map(tree::key_of);
        let mut best: Option<(usize, &ControllerInfo, bool)> = None;
        for (m, v) in machines.iter().enumerate() {
            for c in &v.controllers {
                if c.settings.project.as_deref().map(tree::key_of) != key {
                    continue;
                }
                let on = c.settings.on && !superseded(m, c, machines);
                let better = best.is_none_or(|(_, b, b_on)| (on, c.rev) > (b_on, b.rev));
                if better {
                    best = Some((m, c, on));
                }
            }
        }
        best
    }

    /// What Save sends. `current`: the machine that has the controller now.
    ///
    /// - On: the settings to the chosen machine only. Moving it needs nothing for the old
    ///   machine: the claim turns its setting off.
    /// - Off: the settings to the machine that has it now (else the chosen one).
    ///
    /// A project controller has no folder of its own; the root has no summary time.
    pub fn requests(
        &self,
        project: Option<&str>,
        current: Option<usize>,
    ) -> Vec<(usize, ControllerSettings)> {
        let root = project.is_none();
        let machine = if self.on {
            self.machine
        } else {
            current.unwrap_or(self.machine)
        };
        let settings = ControllerSettings {
            schedules: if self.on && current.is_some_and(|m| m != machine) {
                Some(self.schedules.clone().unwrap_or_default())
            } else if self.schedules != self.saved_schedules {
                self.schedules.clone()
            } else {
                None
            },
            project: project.map(|p| p.trim().to_owned()),
            provider: self.provider,
            codex_skip_permissions: self.provider == AgentProvider::Codex
                && self.codex_skip_permissions,
            on: self.on,
            folder: root.then(|| self.folder.trim().to_owned()),
            instructions: self.instructions.clone(),
            summary_time: if root {
                String::new()
            } else {
                self.summary_time.trim().to_owned()
            },
        };
        vec![(machine, settings)]
    }

    /// Whether Save turns off a controller whose machine is offline (`initial`: the form as it
    /// opened, on): only `On` changed. Its machine then; it goes through another machine
    /// (`turn_off_request`).
    fn away_turn_off(
        &self,
        initial: &ControllerForm,
        project: Option<&str>,
        machines: &[MachineView],
    ) -> Option<usize> {
        let (m, info) = ControllerForm::current(project, machines)?;
        let away = machines.get(m).is_some_and(|v| !v.online);
        (away && info.settings.on && initial.on && !self.on).then_some(m)
    }

    /// What Save sends (once `check`ed): the `requests`, but turning off a controller whose
    /// machine is offline goes through a connected machine (`turn_off_request`); nothing else
    /// can be saved for it until it is back (its settings are kept there).
    /// `project`: its name now (the settings carry it); `opened`: the name the form opened
    /// with, under which the machines have it.
    pub fn save_requests(
        &self,
        initial: &ControllerForm,
        project: Option<&str>,
        opened: Option<&str>,
        machines: &[MachineView],
    ) -> Result<Vec<ControllerRequest>, String> {
        if let Some(m) = self.away_turn_off(initial, opened, machines) {
            if (ControllerForm {
                on: true,
                ..self.clone()
            }) != *initial
            {
                return Err(format!(
                    "{} is offline: turn its controller off without other changes, or wait \
                     until it is back",
                    machines[m].name
                ));
            }
            let off = self.requests(opened, Some(m)).remove(0).1;
            return Ok(vec![turn_off_request(m, opened, off, machines)?]);
        }
        let current = ControllerForm::current(opened, machines).map(|(m, _)| m);
        Ok((self.requests(project, current).into_iter())
            .map(|(m, s)| ControllerRequest::Set(m, s))
            .collect())
    }
}

/// `info`'s settings with `on: false`: what "Turn off" sends.
pub fn turned_off(info: &ControllerInfo) -> ControllerSettings {
    ControllerSettings {
        on: false,
        ..info.settings.clone()
    }
}

/// Why `schedule` would be refused, in the helper's words, and which of its fields it is about:
/// the one `PromptSchedule::validate` checks first.
fn schedule_problem(schedule: &PromptSchedule, root: bool) -> Option<Problem> {
    let text = schedule.validate(root).err()?;
    let prompt = &schedule.prompt;
    let place = if schedule.minutes == 0 {
        Place::Timing(schedule.id)
    } else if prompt.trim().is_empty() || prompt.len() > PROMPT_MAX {
        Place::Prompt(schedule.id)
    } else if schedule
        .cron
        .as_deref()
        .is_some_and(|c| Cron::parse(c).is_err())
    {
        Place::Timing(schedule.id)
    } else {
        Place::Target(schedule.id)
    };
    Some(Problem::new(place, text))
}

/// The machines that can take `project`'s controller (the root's when `None`): connected, with
/// `controllers`, and for a project one that lists it.
pub fn choices(project: Option<&str>, machines: &[MachineView]) -> Vec<usize> {
    let key = project.map(tree::key_of);
    machines
        .iter()
        .enumerate()
        .filter(|(_, v)| v.online && v.controllers_feature)
        .filter(|(_, v)| {
            key.as_ref()
                .is_none_or(|k| v.projects.iter().any(|p| tree::key_of(&p.name) == *k))
        })
        .map(|(m, _)| m)
        .collect()
}

/// A tab of the project form; the root controller's dialog has all but `General`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Tab {
    #[default]
    General,
    Controller,
    Schedules,
}

/// What a problem is about: a field, or a tab as a whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    Name,
    /// Some folder, on any machine that can take the project.
    Folders,
    /// The folder on this machine.
    Folder(usize),
    /// The project, no field of it.
    Project,
    /// The controller, no field of it.
    Controller,
    RootFolder,
    Instructions,
    SummaryTime,
    Timing(Uuid),
    Prompt(Uuid),
    Target(Uuid),
}

impl Place {
    pub fn tab(self) -> Tab {
        match self {
            Place::Name | Place::Folders | Place::Folder(_) | Place::Project => Tab::General,
            Place::Controller | Place::RootFolder | Place::Instructions | Place::SummaryTime => {
                Tab::Controller
            }
            Place::Timing(_) | Place::Prompt(_) | Place::Target(_) => Tab::Schedules,
        }
    }

    /// Whether the text shows at a field (else under the tabs' contents).
    fn is_field(self) -> bool {
        !matches!(self, Place::Project | Place::Controller)
    }

    pub fn schedule(self) -> Option<Uuid> {
        match self {
            Place::Timing(id) | Place::Prompt(id) | Place::Target(id) => Some(id),
            _ => None,
        }
    }
}

/// Why Save would send nothing, and where to fix it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub place: Place,
    pub text: String,
}

impl Problem {
    pub fn new(place: Place, text: impl Into<String>) -> Problem {
        Problem {
            place,
            text: text.into(),
        }
    }

    /// The one to show: the first on `tab`, else the first.
    pub fn first(problems: &[Problem], tab: Tab) -> Option<&Problem> {
        (problems.iter().find(|p| p.place.tab() == tab)).or(problems.first())
    }
}

/// The problems as the fields draw them.
pub struct Marks<'a> {
    pub problems: &'a [Problem],
    /// The field to scroll to and focus, once it is drawn.
    pub jump: Option<Place>,
}

impl<'a> Marks<'a> {
    pub fn at(&self, place: Place) -> Option<&'a str> {
        let problem = self.problems.iter().find(|p| p.place == place)?;
        Some(&problem.text)
    }

    /// Whether every problem shows at its field; the footer then only points to them.
    pub fn at_fields(&self) -> bool {
        !self.problems.is_empty() && self.problems.iter().all(|p| p.place.is_field())
    }

    pub fn in_tab(&self, tab: Tab) -> bool {
        self.problems.iter().any(|p| p.place.tab() == tab)
    }

    fn in_schedule(&self, id: Uuid) -> bool {
        (self.problems.iter()).any(|p| p.place.schedule() == Some(id))
    }

    pub fn reveal(&mut self, place: Place, field: &Response) {
        if self.jump == Some(place) {
            self.jump = None;
            field.scroll_to_me(Some(Align::Center));
            field.request_focus();
        }
    }
}

/// What a dialog says beside its buttons.
pub fn footer_note(marks: &Marks, changed: bool) -> &'static str {
    if marks.at_fields() {
        "Fix the marked fields to save"
    } else if changed {
        "Unsaved changes"
    } else {
        ""
    }
}

/// The project form's controller settings: its Controller and Schedules tabs.
#[derive(Clone, Debug)]
pub struct Section {
    pub form: ControllerForm,
    /// The form as it opened (and as the machines last took it): nothing is sent while the
    /// form still equals it.
    pub initial: ControllerForm,
    /// Machines offered.
    pub choices: Vec<usize>,
    /// The schedule open in the Schedules tab; `None`: the list.
    pub schedule: Option<Uuid>,
    /// The requests of the last Save without an answer yet.
    pub pending: Vec<(usize, RequestId)>,
    /// What a machine answered to the last Save when it failed.
    pub error: Option<String>,
}

impl Section {
    /// The section for the existing project `project`; `None` when no machine can take it,
    /// unless its controller runs on a machine that is offline: then it can still be turned
    /// off (`save_requests`).
    pub fn open(project: &str, machines: &[MachineView]) -> Option<Section> {
        let choices = choices(Some(project), machines);
        let away_on = ControllerForm::current(Some(project), machines)
            .is_some_and(|(m, c)| c.settings.on && machines.get(m).is_some_and(|v| !v.online));
        if choices.is_empty() && !away_on {
            return None;
        }
        let form = ControllerForm::open(Some(project), machines, &choices);
        Some(Section {
            initial: form.clone(),
            form,
            choices,
            schedule: None,
            pending: Vec::new(),
            error: None,
        })
    }

    /// What Save sends for the project named `project` now: nothing while unchanged, else
    /// the checked requests (`ControllerForm::save_requests`).
    pub fn save(
        &self,
        project: &str,
        opened: &str,
        machines: &[MachineView],
    ) -> Result<Vec<ControllerRequest>, Vec<Problem>> {
        if self.form == self.initial {
            return Ok(Vec::new());
        }
        let problems = self.form.problems(false);
        if !problems.is_empty() {
            return Err(problems);
        }
        self.form
            .save_requests(&self.initial, Some(project), Some(opened), machines)
            .map_err(|e| vec![Problem::new(Place::Controller, e)])
    }

    /// Takes in the schedule changes agents made meanwhile. Every frame, whichever tab shows.
    pub fn refresh(&mut self, project: &str, machines: &[MachineView]) {
        refresh(&mut self.form, &mut self.initial, Some(project), machines);
    }

    /// A machine's answer to the last Save.
    pub fn answered(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Failed(message) | Outcome::DirenvFailed(message) => self.error = Some(message),
            // Not an answer to controller settings; read as the failure it would have been.
            Outcome::FolderMissing(folder) => {
                self.error = Some(format!("Folder not found: {folder}"));
            }
            Outcome::Done
            | Outcome::Spawned(_)
            | Outcome::Turns(_)
            | Outcome::Diagnostics(_)
            | Outcome::Folders(_)
            | Outcome::MachineLogs(_)
            | Outcome::AutomationContext(_) => {
                self.initial = self.form.clone();
            }
        }
    }
}

/// Merges the schedules `machines` have now into `form` (`refresh_schedules`), and into
/// `initial`, so that they don't count as the user's changes.
fn refresh(
    form: &mut ControllerForm,
    initial: &mut ControllerForm,
    project: Option<&str>,
    machines: &[MachineView],
) {
    if let Some((_, current, _)) = ControllerForm::current_ref(project, machines) {
        form.refresh_schedules(&current.settings.schedules);
    }
    if initial.saved_schedules != form.saved_schedules {
        initial.schedules.clone_from(&form.saved_schedules);
        initial.saved_schedules.clone_from(&form.saved_schedules);
    }
}

fn dim(text: impl Into<String>) -> RichText {
    RichText::new(text).size(13.0).color(color(theme::TEXT_DIM))
}

fn note(ui: &mut Ui, text: impl Into<String>) {
    ui.add(Label::new(dim(text)).wrap());
}

/// Whether the Schedules tab is there: the controller's machine runs schedules, or it has some.
pub fn has_schedules(form: &ControllerForm, machines: &[MachineView]) -> bool {
    machines
        .get(form.machine)
        .is_some_and(|v| v.scheduler || form.schedules.as_ref().is_some_and(|s| !s.is_empty()))
}

/// The Controller and Schedules tabs as the tab row shows them. `failed`: a machine refused the
/// last Save.
pub fn tab_labels(
    form: &ControllerForm,
    machines: &[MachineView],
    marks: &Marks,
    failed: bool,
) -> Vec<(Tab, String, bool)> {
    let controller = marks.in_tab(Tab::Controller) || failed;
    let mut tabs = vec![(Tab::Controller, "Controller".to_owned(), controller)];
    if has_schedules(form, machines) {
        let label = match form.schedules.as_ref().map_or(0, Vec::len) {
            0 => "Schedules".to_owned(),
            n => format!("Schedules ({n})"),
        };
        tabs.push((Tab::Schedules, label, marks.in_tab(Tab::Schedules)));
    }
    tabs
}

/// Where the controller runs and as what: On, Machine (a choice only with several), the
/// provider, and the root's Folder. True on Enter.
fn runs_card(
    ui: &mut Ui,
    form: &mut ControllerForm,
    project: Option<&str>,
    choices: &[usize],
    machines: &[MachineView],
    marks: &mut Marks,
) -> bool {
    let root = project.is_none();
    let detail = if root {
        "Watches every project's controller and answers to you."
    } else {
        "Supervises this project's sessions, runs its schedules and reports to you."
    };
    if dialog::toggle(ui, "Run the controller", detail, form.on) {
        form.on = !form.on;
    }
    let name = |m: usize| machines.get(m).map_or("?", |v| v.name.as_str());
    // The machine that has it now stays chosen, even when it is offline: only the user moves
    // the controller.
    let label = |m: usize| {
        if choices.contains(&m) {
            name(m).to_owned()
        } else {
            format!("{} (offline)", name(m))
        }
    };
    ui.add_space(4.0);
    dialog::field(ui, "Machine", None, |ui| {
        if choices.is_empty() || choices == [form.machine] {
            return ui.label(label(form.machine));
        }
        ComboBox::from_id_salt("controller machine")
            .width(ui.available_width().min(320.0))
            .truncate()
            .selected_text(label(form.machine))
            .show_ui(ui, |ui| {
                let current = form.machine;
                if !choices.contains(&current) {
                    ui.selectable_value(&mut form.machine, current, label(current));
                }
                for &m in choices {
                    ui.selectable_value(&mut form.machine, m, name(m));
                }
            })
            .response
    });
    let has_codex = machines
        .get(form.machine)
        .is_some_and(|v| v.codex_controllers);
    if has_codex || form.provider == AgentProvider::Codex {
        ui.add_space(4.0);
        dialog::field(ui, "Provider", None, |ui| {
            provider_choice(ui, &mut form.provider, has_codex)
        });
        if form.provider == AgentProvider::Codex && has_codex {
            ui.add_space(4.0);
            if dialog::toggle(
                ui,
                "Skip permissions",
                "Disable approvals and sandboxing for this Codex controller.",
                form.codex_skip_permissions,
            ) {
                form.codex_skip_permissions = !form.codex_skip_permissions;
            }
        }
        if form.provider == AgentProvider::Codex && !has_codex {
            note(
                ui,
                "Choose a machine that supports Codex controllers, or select Claude.",
            );
        }
    }
    if !root {
        return false;
    }
    ui.add_space(4.0);
    let id = ui.scope_id().with("controller folder");
    let problem = marks.at(Place::RootFolder);
    let r = dialog::field(ui, "Folder", problem, |ui| {
        crate::privacy::edit(ui, &mut form.folder, |value| {
            dialog::line(TextEdit::singleline(value).id(id)).hint_text(r"e.g. C:\Work")
        })
    });
    marks.reveal(Place::RootFolder, &r);
    entered(ui, &r)
}

/// Claude or Codex, side by side.
fn provider_choice(ui: &mut Ui, provider: &mut AgentProvider, codex: bool) -> Response {
    ui.horizontal(|ui| {
        if dialog::choice(ui, *provider == AgentProvider::Claude, "Claude") {
            *provider = AgentProvider::Claude;
        }
        ui.add_enabled_ui(codex, |ui| {
            if dialog::choice(ui, *provider == AgentProvider::Codex, "Codex") {
                *provider = AgentProvider::Codex;
            }
        });
    })
    .response
}

fn instructions_field(ui: &mut Ui, form: &mut ControllerForm, root: bool, marks: &mut Marks) {
    let id = ui.scope_id().with("controller instructions");
    let problem = marks.at(Place::Instructions);
    let r = dialog::field(ui, "Instructions", problem, |ui| {
        dialog::long_text(ui, "instructions", 240.0, |ui| {
            crate::privacy::edit(ui, &mut form.instructions, |value| {
                dialog::multiline(TextEdit::multiline(value))
                    .id(id)
                    .hint_text(if root {
                        "What the controller should know and do"
                    } else {
                        "Describe the project, tasks to start, and how often to repeat them. For example, every 30 minutes review teammates’ PRs. Approve if there are no must-fix issues, otherwise post review comments."
                    })
                    .desired_rows(6)
            })
        })
    });
    marks.reveal(Place::Instructions, &r);
}

/// The project form's `tab` (Controller or Schedules) for the existing project `project`.
/// Returns whether Enter was pressed in a field, and the requested one-off action.
pub fn section_ui(
    ui: &mut Ui,
    section: &mut Section,
    tab: Tab,
    project: &str,
    machines: &[MachineView],
    waiting: bool,
    marks: &mut Marks,
) -> (bool, Option<FormReply>) {
    if tab == Tab::Schedules {
        let form = &mut section.form;
        let run = machines.get(form.machine).and_then(|machine| {
            scheduler::show(
                ui,
                form,
                &mut section.schedule,
                machine,
                Some(project),
                marks,
            )
        });
        let action = run.map(|id| FormReply::RunSchedule {
            machine: section.form.machine,
            project: project.to_owned(),
            id,
        });
        return (false, action);
    }
    dialog::card(ui, |ui| {
        runs_card(
            ui,
            &mut section.form,
            Some(project),
            &section.choices,
            machines,
            marks,
        )
    });
    dialog::card(ui, |ui| {
        instructions_field(ui, &mut section.form, false, marks);
        if section.initial.on
            && section.form.on
            && section.form.instructions != section.initial.instructions
        {
            note(
                ui,
                "Saving these instructions restarts the project controller.",
            );
        }
    });
    // The summary comes from the controller that runs now, wherever it is.
    let running = ControllerForm::current(Some(project), machines)
        .filter(|(_, c)| c.settings.on && c.session.is_some());
    dialog::card(ui, |ui| {
        let problem = marks.at(Place::SummaryTime);
        let mut ask = false;
        let r = dialog::field(ui, "Summary time (Monday to Friday)", problem, |ui| {
            ui.horizontal(|ui| {
                let r = ui.add(
                    dialog::line(TextEdit::singleline(&mut section.form.summary_time))
                        .id(ui.scope_id().with("controller summary time"))
                        .hint_text(DEFAULT_SUMMARY_TIME)
                        .desired_width(80.0),
                );
                let button = ui.add_enabled(
                    running.is_some() && !waiting,
                    dialog::button("Summary now", false),
                );
                ask = if running.is_some() {
                    button.on_hover_text("Ask the controller for its standup summary now")
                } else {
                    button.on_disabled_hover_text("The controller isn't running")
                }
                .clicked();
                r
            })
            .inner
        });
        marks.reveal(Place::SummaryTime, &r);
        let action = running
            .filter(|_| ask)
            .map(|(machine, _)| FormReply::SummaryNow {
                machine,
                project: project.to_owned(),
            });
        (entered(ui, &r), action)
    })
}

/// The root controller's dialog: On, Machine, Folder and Instructions, and its schedules.
#[derive(Clone, Debug)]
pub struct RootDialog {
    pub tab: Tab,
    pub form: ControllerForm,
    /// The form as it opened: Save may turn off a root controller whose machine is away.
    pub initial: ControllerForm,
    pub choices: Vec<usize>,
    /// The schedule open in the Schedules tab; `None`: the list.
    pub schedule: Option<Uuid>,
    /// The requests of the last Save without an answer yet.
    pub pending: Vec<(usize, RequestId)>,
    /// Why Save sent nothing, or what a machine answered.
    pub error: Option<String>,
    /// Save was refused: its problems show until they are fixed.
    checked: bool,
    jump: Option<Place>,
}

/// What the user did in the root dialog.
#[derive(Debug, PartialEq)]
pub enum RootReply {
    RunSchedule {
        machine: usize,
        id: Uuid,
    },
    /// Save: send these (already checked).
    Save(Vec<ControllerRequest>),
    /// Cancel or Esc.
    Close,
}

impl RootDialog {
    pub fn open(machines: &[MachineView]) -> RootDialog {
        let choices = choices(None, machines);
        let form = ControllerForm::open(None, machines, &choices);
        RootDialog {
            tab: Tab::Controller,
            initial: form.clone(),
            form,
            choices,
            schedule: None,
            pending: Vec::new(),
            error: None,
            checked: false,
            jump: None,
        }
    }

    /// Takes machine `m`'s answers out of `outcomes`. True when every request was answered
    /// `Done`: the dialog closes.
    pub fn take_answers(&mut self, m: usize, outcomes: &mut HashMap<RequestId, Outcome>) -> bool {
        let mut failed = None;
        let mut answered = false;
        self.pending.retain(|&(machine, request)| {
            if machine != m {
                return true;
            }
            match outcomes.remove(&request) {
                None => true,
                Some(outcome) => {
                    answered = true;
                    if let Outcome::Failed(message) = outcome {
                        failed = Some(message);
                    }
                    false
                }
            }
        });
        if failed.is_some() {
            self.error = failed;
        }
        answered && self.pending.is_empty() && self.error.is_none()
    }

    fn plan(&self, machines: &[MachineView]) -> Result<Vec<ControllerRequest>, Vec<Problem>> {
        let problems = self.form.problems(true);
        if !problems.is_empty() {
            return Err(problems);
        }
        (self.form)
            .save_requests(&self.initial, None, None, machines)
            .map_err(|e| vec![Problem::new(Place::Controller, e)])
    }
}

const ROOT: &str = "root controller";

/// The root controller's dialog over the window. Save checks it (`ControllerForm::problems`).
pub fn show_root(
    ctx: &egui::Context,
    dialog: &mut RootDialog,
    machines: &[MachineView],
) -> Option<RootReply> {
    let waiting = !dialog.pending.is_empty();
    refresh(&mut dialog.form, &mut dialog.initial, None, machines);
    // Its machine away, a root controller that is on can still be turned off (`save_requests`).
    let usable = dialog.choices.contains(&dialog.form.machine)
        || (dialog.form)
            .away_turn_off(&dialog.initial, None, machines)
            .is_some();
    let mut problems = Vec::new();
    if dialog.checked {
        problems = dialog.plan(machines).err().unwrap_or_default();
        dialog.checked = !problems.is_empty();
        dialog.error = Problem::first(&problems, dialog.tab).map(|p| p.text.clone());
    }
    let mut marks = Marks {
        problems: &problems,
        jump: dialog.jump.take(),
    };
    let refused = dialog.error.is_some() && problems.is_empty();
    let tabs = tab_labels(&dialog.form, machines, &marks, refused);
    if !tabs.iter().any(|t| t.0 == dialog.tab) {
        dialog.tab = Tab::Controller;
    }
    let mut run = None;
    let resp = dialog::modal(ctx, ROOT).show(ctx, |ui| {
        dialog::begin(ui);
        let close = dialog::title(ui, "Root controller", None);
        if tabs.len() > 1 {
            dialog::tabs(ui, &mut dialog.tab, &tabs);
        }
        ui.add_space(4.0);
        let mut submit = false;
        let shows = (dialog.tab, dialog.schedule);
        dialog::body(ui, ROOT, shows, tabs.len() > 1, |ui| {
            if !waiting && !usable {
                // Saving would send it to a machine that is away or can't run it.
                note(
                    ui,
                    if dialog.choices.is_empty() {
                        "No connected machine can run it"
                    } else {
                        "Choose a connected machine"
                    },
                );
            }
            ui.add_enabled_ui(!waiting, |ui| {
                let form = &mut dialog.form;
                if dialog.tab == Tab::Schedules {
                    if let Some(machine) = machines.get(form.machine) {
                        let open = &mut dialog.schedule;
                        run = scheduler::show(ui, form, open, machine, None, &mut marks);
                    }
                    return;
                }
                submit = dialog::card(ui, |ui| {
                    runs_card(ui, form, None, &dialog.choices, machines, &mut marks)
                });
                dialog::card(ui, |ui| instructions_field(ui, form, true, &mut marks));
            });
        });
        // A new schedule's prompt is next frame's.
        dialog.jump = marks.jump.filter(|p| p.schedule().is_some());
        dialog::footer(ui, ROOT, |ui| {
            if let Some(e) = dialog.error.as_ref().filter(|_| !marks.at_fields()) {
                dialog::error(ui, e);
            }
            let text = if waiting { "Saving…" } else { "Save" };
            let changed = dialog.form != dialog.initial;
            let note = footer_note(&marks, changed);
            let (save, cancel) = dialog::save_or_cancel(ui, text, !waiting && usable, note, None);
            (submit || save, cancel || close)
        })
    });
    let (submit, cancel) = resp.inner;
    let escape = resp.is_top_modal
        && !resp.any_popup_open
        && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
    if cancel || escape {
        return Some(RootReply::Close);
    }
    if let Some(id) = run {
        return Some(RootReply::RunSchedule {
            machine: dialog.form.machine,
            id,
        });
    }
    if submit && !waiting && usable {
        match dialog.plan(machines) {
            Ok(requests) => {
                dialog.error = None;
                dialog.checked = false;
                return Some(RootReply::Save(requests));
            }
            Err(problems) => {
                if let Some(p) = Problem::first(&problems, dialog.tab) {
                    dialog.checked = true;
                    dialog.error = Some(p.text.clone());
                    dialog.jump = Some(p.place);
                    dialog.tab = p.place.tab();
                    dialog.schedule = p.place.schedule().or(dialog.schedule);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use vilicus_client::{ConnState, DesktopState};

    fn machine(name: &str, controllers: Vec<ControllerInfo>) -> MachineView {
        MachineView {
            name: name.into(),
            online: true,
            folder_browser: true,
            projects_feature: true,
            controllers_feature: true,
            codex_sessions: true,
            scheduler: true,
            schedule_actions: true,
            direct_project_schedules: true,
            schedule_permissions: true,
            cron_schedules: true,
            automation_advice: true,
            remote_off: true,
            claims: Vec::new(),
            codex_controllers: true,
            controllers,
            paused: false,
            feed: Vec::new(),
            projects: Vec::new(),
            sessions: Vec::new(),
            conn: ConnState::Connected {
                hostname: name.into(),
                desktop: DesktopState::Unknown,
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

    fn info(project: Option<&str>, on: bool, rev: u64) -> ControllerInfo {
        ControllerInfo {
            settings: ControllerSettings {
                project: project.map(Into::into),
                provider: AgentProvider::Claude,
                codex_skip_permissions: false,
                on,
                folder: None,
                instructions: format!("rev {rev}"),
                schedules: None,
                summary_time: "09:00".into(),
            },
            rev,
            session: None,
            gave_up: false,
            missed_summary: false,
            factory: None,
            schedule_status: Default::default(),
            last_summary: None,
        }
    }

    #[test]
    fn current_prefers_the_newest_on() {
        let machines = [
            machine("a", vec![info(Some("Acme"), true, 5)]),
            machine("b", vec![info(Some("acme"), true, 9), info(None, true, 1)]),
            // Newer, but off: the machine that runs it is the one that counts.
            machine("c", vec![info(Some("Acme"), false, 20)]),
        ];
        let (m, got) = ControllerForm::current(Some("Acme"), &machines).unwrap();
        assert_eq!((m, got.rev), (1, 9));
        // The root is its own controller.
        let (m, _) = ControllerForm::current(None, &machines).unwrap();
        assert_eq!(m, 1);
        // None on: the newest setting.
        let off = [
            machine("a", vec![info(Some("Acme"), false, 5)]),
            machine("b", vec![info(Some("Acme"), false, 7)]),
        ];
        let (m, got) = ControllerForm::current(Some("Acme"), &off).unwrap();
        assert_eq!((m, got.rev), (1, 7));
        assert!(ControllerForm::current(Some("Other"), &off).is_none());
    }

    #[test]
    fn opening_and_editing_a_codex_controller_preserves_its_provider() {
        let mut current = info(Some("Acme"), true, 1);
        current.settings.provider = AgentProvider::Codex;
        current.settings.codex_skip_permissions = true;
        let machines = [machine("office", vec![current])];
        let mut form = ControllerForm::open(Some("Acme"), &machines, &[0]);
        assert_eq!(form.provider, AgentProvider::Codex);
        assert!(form.codex_skip_permissions);
        form.summary_time = "11:30".into();
        assert!(
            form.requests(Some("Acme"), Some(0))[0]
                .1
                .codex_skip_permissions
        );
        assert_eq!(
            form.requests(Some("Acme"), Some(0))[0].1.provider,
            AgentProvider::Codex
        );
    }

    #[test]
    fn moving_sends_on_to_the_new_machine_only() {
        let mut form = ControllerForm::new(1);
        form.on = true;
        form.instructions = "Staging: yes".into();
        let sent = form.requests(Some(" Acme "), Some(0));
        assert_eq!(
            sent,
            [(
                1,
                ControllerSettings {
                    project: Some("Acme".into()),
                    provider: AgentProvider::Claude,
                    codex_skip_permissions: false,
                    on: true,
                    folder: None,
                    instructions: "Staging: yes".into(),
                    schedules: Some(vec![]),
                    summary_time: "09:00".into(),
                }
            )]
        );
        // Turning it off goes to the machine that runs it.
        form.on = false;
        let sent = form.requests(Some("Acme"), Some(0));
        assert_eq!(sent.len(), 1);
        assert_eq!((sent[0].0, sent[0].1.on), (0, false));
        // The root carries its folder and no summary time.
        form.on = true;
        form.folder = r" C:\Work ".into();
        let sent = form.requests(None, None);
        assert_eq!(sent[0].1.folder.as_deref(), Some(r"C:\Work"));
        assert_eq!(sent[0].1.summary_time, "");
        assert_eq!(sent[0].1.project, None);
    }

    #[test]
    fn check_uses_the_helpers_sentences() {
        let mut form = ControllerForm::new(0);
        assert_eq!(check(&form, false), Ok(()));
        for bad in ["9:00", "24:00", "12:60", "ab:cd", "", "09:00:00", "0900"] {
            form.summary_time = bad.into();
            assert_eq!(
                check(&form, false),
                Err("Summary time must look like 09:00".to_owned()),
                "{bad:?}"
            );
        }
        form.summary_time = " 07:30 ".into();
        assert_eq!(check(&form, false), Ok(()));
        // The root has no summary time.
        form.summary_time.clear();
        assert_eq!(check(&form, true), Ok(()));
        form.instructions = "é".repeat(20_001);
        assert_eq!(
            check(&form, true),
            Err("Instructions must be at most 20,000 characters".to_owned())
        );
        form.instructions = "é".repeat(20_000);
        assert_eq!(check(&form, true), Ok(()));
        // A folder, only while the root is on.
        form.on = true;
        assert_eq!(
            check(&form, true),
            Err("The root controller needs a folder".to_owned())
        );
        form.folder = r"C:\Work".into();
        assert_eq!(check(&form, true), Ok(()));
    }

    fn check(form: &ControllerForm, root: bool) -> Result<(), String> {
        let first = form.problems(root).into_iter().next();
        first.map_or(Ok(()), |p| Err(p.text))
    }

    /// Frames of the root dialog with `events`; its replies and the last frame's texts.
    fn root_frames(
        ctx: &egui::Context,
        dialog: &mut RootDialog,
        machines: &[MachineView],
        events: Vec<Vec<egui::Event>>,
    ) -> (Vec<RootReply>, Vec<egui::epaint::ClippedShape>) {
        let (mut replies, mut shapes) = (Vec::new(), Vec::new());
        for events in events {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 900.0),
                )),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                replies.extend(show_root(ui.ctx(), dialog, machines));
            });
            shapes = std::mem::take(&mut out.shapes);
            out.drop_without_applying_deltas();
        }
        (replies, shapes)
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

    fn click(at: egui::Pos2) -> Vec<Vec<egui::Event>> {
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
    fn agent_edits_and_unsaved_form_changes_survive_together() {
        let first = PromptSchedule {
            cron: None,
            id: Uuid::new_v4(),
            enabled: true,
            minutes: 30,
            prompt: "Check PRs".into(),
            target: vilicus_client::ScheduleTarget::Controller,
            skip_permissions: None,
        };
        let other = PromptSchedule {
            id: Uuid::new_v4(),
            prompt: "Inspect logs".into(),
            ..first.clone()
        };
        let mut form = ControllerForm::new(0);
        form.refresh_schedules(&Some(vec![first.clone()]));
        assert!(form.requests(None, Some(0))[0].1.schedules.is_none());
        form.schedules.as_mut().unwrap()[0].enabled = false;
        let first = PromptSchedule {
            minutes: 45,
            ..first
        };
        form.refresh_schedules(&Some(vec![first.clone(), other.clone()]));
        let expected = vec![
            PromptSchedule {
                enabled: false,
                ..first
            },
            other,
        ];
        assert_eq!(
            form.requests(None, Some(0))[0].1.schedules.as_ref(),
            Some(&expected)
        );
    }

    #[test]
    fn run_now_triggers_a_saved_disabled_schedule() {
        let ctx = egui::Context::default();
        let id = Uuid::new_v4();
        let mut controller = info(None, true, 1);
        controller.settings.schedules = Some(vec![PromptSchedule {
            cron: None,
            id,
            enabled: false,
            minutes: 30,
            prompt: "Check PRs".into(),
            target: vilicus_client::ScheduleTarget::Controller,
            skip_permissions: None,
        }]);
        controller.schedule_status.insert(
            id,
            vilicus_client::ScheduleStatus {
                next_at: 60_000,
                run_requested: false,
                last_result: None,
            },
        );
        let machines = [machine("Desk", vec![controller])];
        let mut dialog = RootDialog::open(&machines);
        dialog.tab = Tab::Schedules;
        dialog.schedule = Some(id);
        let (_, shapes) = root_frames(&ctx, &mut dialog, &machines, vec![vec![], vec![]]);
        let run = find_text(&shapes, "Run now").unwrap();
        let (replies, _) = root_frames(&ctx, &mut dialog, &machines, click(run.center()));
        assert_eq!(replies, [RootReply::RunSchedule { machine: 0, id }]);
        dialog.form.schedules.as_mut().unwrap()[0].prompt = "Unsaved change".into();
        let (replies, _) = root_frames(&ctx, &mut dialog, &machines, click(run.center()));
        assert!(replies.is_empty());
    }

    /// Frames of Acme's schedules with `events`, `open` in the editor; the last frame's texts.
    fn editor_frames(
        ctx: &egui::Context,
        form: &mut ControllerForm,
        open: &mut Option<Uuid>,
        machine: &MachineView,
        events: Vec<Vec<egui::Event>>,
    ) -> Vec<egui::epaint::ClippedShape> {
        let mut shapes = Vec::new();
        for events in events {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 900.0),
                )),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                let mut marks = Marks {
                    problems: &[],
                    jump: None,
                };
                dialog::controls(ui);
                scheduler::show(ui, form, open, machine, Some("Acme"), &mut marks);
            });
            shapes = std::mem::take(&mut out.shapes);
            out.drop_without_applying_deltas();
        }
        shapes
    }

    #[test]
    fn project_schedules_offer_skip_permissions_on_by_default() {
        let ctx = egui::Context::default();
        let mut open = None;
        let idle = || vec![vec![], vec![]];
        let skip = |form: &ControllerForm| form.schedules.as_ref().unwrap()[0].skip_permissions;
        let codex_form = || {
            let mut form = ControllerForm::new(0);
            form.on = true;
            form.provider = AgentProvider::Codex;
            form
        };
        let mut desk = machine("Desk", vec![]);
        let mut form = codex_form();
        let shapes = editor_frames(&ctx, &mut form, &mut open, &desk, idle());
        let add = find_text(&shapes, "+ Add schedule").unwrap();
        let shapes = editor_frames(&ctx, &mut form, &mut open, &desk, click(add.center()));
        assert_eq!(skip(&form), Some(true));
        let tick = find_text(&shapes, "Skip permissions").expect("the checkbox");
        editor_frames(&ctx, &mut form, &mut open, &desk, click(tick.center()));
        assert_eq!(skip(&form), Some(false));
        form.schedules.as_mut().unwrap()[0].target = vilicus_client::ScheduleTarget::NewSession {
            task: "Logs".into(),
            provider: AgentProvider::Claude,
        };
        let shapes = editor_frames(&ctx, &mut form, &mut open, &desk, idle());
        assert!(find_text(&shapes, "Skip permissions").is_some());
        assert_eq!(skip(&form), Some(false));

        // A helper without the choice: no checkbox, nothing stored, the old note.
        desk.schedule_permissions = false;
        let mut form = codex_form();
        let shapes = editor_frames(&ctx, &mut form, &mut open, &desk, idle());
        let add = find_text(&shapes, "+ Add schedule").unwrap();
        let shapes = editor_frames(&ctx, &mut form, &mut open, &desk, click(add.center()));
        assert_eq!(skip(&form), None);
        assert!(find_text(&shapes, "Skip permissions").is_none());
        form.schedules.as_mut().unwrap()[0].target = vilicus_client::ScheduleTarget::NewSession {
            task: "Logs".into(),
            provider: AgentProvider::Codex,
        };
        let shapes = editor_frames(&ctx, &mut form, &mut open, &desk, idle());
        assert!(find_text(&shapes, "Skip permissions").is_none());
        assert!(
            find_text(
                &shapes,
                "New Codex sessions bypass approvals and sandboxing."
            )
            .is_some()
        );
    }

    #[test]
    fn scheduler_tab_adds_a_prompt_to_the_root_save_request() {
        let ctx = egui::Context::default();
        let machines = [machine("Desk", vec![])];
        let mut dialog = RootDialog::open(&machines);
        let (_, shapes) = root_frames(&ctx, &mut dialog, &machines, vec![vec![], vec![]]);
        let tab = find_text(&shapes, "Schedules").unwrap();
        let (_, shapes) = root_frames(&ctx, &mut dialog, &machines, click(tab.center()));
        let add = find_text(&shapes, "+ Add schedule").unwrap();
        let (_, shapes) = root_frames(&ctx, &mut dialog, &machines, click(add.center()));
        assert!(find_text(&shapes, "Prompt").is_some());
        assert!(check(&dialog.form, true).is_err());
        dialog.form.schedules.as_mut().unwrap()[0].prompt = "Read the project reports".into();
        let save = find_text(&shapes, "Save").unwrap();
        let (replies, _) = root_frames(&ctx, &mut dialog, &machines, click(save.center()));
        let [RootReply::Save(requests)] = replies.as_slice() else {
            panic!("{replies:?}")
        };
        let [ControllerRequest::Set(_, settings)] = requests.as_slice() else {
            panic!("{requests:?}")
        };
        let schedule = &settings.schedules.as_ref().unwrap()[0];
        assert_eq!(schedule.minutes, 30);
        assert_eq!(schedule.prompt, "Read the project reports");
    }

    #[test]
    fn the_root_dialog_keeps_its_buttons_and_opens_a_refused_field() {
        let ctx = egui::Context::default();
        let mut root = info(None, true, 1);
        root.settings.folder = Some(r"C:\Work".into());
        root.settings.instructions = "Watch everything.\n".repeat(900);
        root.settings.schedules = Some(vec![PromptSchedule {
            cron: None,
            id: Uuid::from_u128(1),
            enabled: true,
            minutes: 30,
            prompt: "x".repeat(15_000),
            target: vilicus_client::ScheduleTarget::Controller,
            skip_permissions: None,
        }]);
        let machines = [machine("Desk", vec![root])];
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 900.0));
        let mut dialog = RootDialog::open(&machines);
        for (tab, schedule) in [
            (Tab::Controller, None),
            (Tab::Schedules, None),
            (Tab::Schedules, Some(Uuid::from_u128(1))),
        ] {
            (dialog.tab, dialog.schedule) = (tab, schedule);
            let (_, shapes) = root_frames(&ctx, &mut dialog, &machines, vec![vec![]; 3]);
            for text in ["Root controller", "Schedules (1)", "Save", "Cancel"] {
                let at = find_text(&shapes, text).unwrap_or_else(|| panic!("{text}: {tab:?}"));
                assert!(screen.contains_rect(at), "{text}: {tab:?}");
            }
        }
        // Its folder is on the other tab: Save opens that and says so there.
        dialog.form.folder.clear();
        let (_, shapes) = root_frames(&ctx, &mut dialog, &machines, vec![vec![]; 3]);
        let save = find_text(&shapes, "Save").unwrap();
        let (replies, _) = root_frames(&ctx, &mut dialog, &machines, click(save.center()));
        assert!(replies.is_empty(), "{replies:?}");
        assert_eq!(dialog.tab, Tab::Controller);
        let (_, shapes) = root_frames(&ctx, &mut dialog, &machines, vec![vec![]; 3]);
        assert!(find_text(&shapes, "The root controller needs a folder").is_some());
    }

    #[test]
    fn the_root_dialog_cannot_save_without_a_usable_machine() {
        let ctx = egui::Context::default();
        let mut away = machine("Laptop", vec![]);
        away.online = false;
        let mut plain = machine("Old box", vec![]);
        plain.controllers_feature = false;
        let machines = [away, plain];
        let mut dialog = RootDialog::open(&machines);
        assert!(dialog.choices.is_empty());
        dialog.form.on = true;
        dialog.form.folder = r"C:\Work".into();
        let (_, shapes) = root_frames(&ctx, &mut dialog, &machines, vec![vec![], vec![]]);
        assert!(find_text(&shapes, "No connected machine can run it").is_some());
        let save = find_text(&shapes, "Save").expect("Save is drawn");
        let (replies, _) = root_frames(&ctx, &mut dialog, &machines, click(save.center()));
        assert!(replies.is_empty(), "{replies:?}");
        assert!(dialog.pending.is_empty());
        // With a machine that can run it, Save sends to that machine.
        let machines = [machine("Desk", vec![])];
        let mut dialog = RootDialog::open(&machines);
        dialog.form.on = true;
        dialog.form.folder = r"C:\Work".into();
        let (_, shapes) = root_frames(&ctx, &mut dialog, &machines, vec![vec![], vec![]]);
        let save = find_text(&shapes, "Save").unwrap();
        let (replies, _) = root_frames(&ctx, &mut dialog, &machines, click(save.center()));
        match replies.as_slice() {
            [RootReply::Save(requests)] => {
                assert!(matches!(requests[..], [ControllerRequest::Set(0, _)]))
            }
            other => panic!("{other:?}"),
        }
    }

    /// Machine 0 ("Laptop", id 10) away with Acme's controller (and the root's) on since rev
    /// 5; machine 1 ("Desk", id 11) connected, with the project and `remote_off`.
    fn laptop_away() -> [MachineView; 2] {
        let mut away = machine(
            "Laptop",
            vec![info(None, true, 5), info(Some("Acme"), true, 5)],
        );
        away.online = false;
        away.net.id = Some(Uuid::from_u128(10));
        let mut desk = machine("Desk", vec![]);
        desk.net.id = Some(Uuid::from_u128(11));
        desk.net.member_ids = network();
        desk.projects = vec![vilicus_client::ProjectInfo {
            name: "Acme".into(),
            color: "#7C6CF2".into(),
            folder: r"C:\acme".into(),
            description: String::new(),
            direnv: false,
        }];
        [away, desk]
    }

    /// The members of Laptop's network (10), as Desk (11) and Spare (12) list them.
    fn network() -> Vec<Uuid> {
        vec![
            Uuid::from_u128(10),
            Uuid::from_u128(11),
            Uuid::from_u128(12),
        ]
    }

    fn claim(project: Option<&str>, machine: u128, on: bool, rev: u64) -> ControllerClaim {
        ControllerClaim {
            project: project.map(Into::into),
            machine: Uuid::from_u128(machine),
            on,
            rev,
        }
    }

    #[test]
    fn an_away_machines_controller_shows_off_once_a_newer_claim_beats_it() {
        let mut machines = laptop_away();
        // Its own turn-on, or an older claim: still on.
        machines[1].claims = vec![claim(Some("acme"), 10, true, 5), claim(None, 11, false, 4)];
        assert!(
            ControllerForm::current(Some("Acme"), &machines)
                .unwrap()
                .1
                .settings
                .on
        );
        assert!(
            ControllerForm::current(None, &machines)
                .unwrap()
                .1
                .settings
                .on
        );
        // A turn-off recorded for it later: off, still on its machine (where it comes back on).
        machines[1].claims = vec![claim(Some("acme"), 10, false, 6)];
        let (m, got) = ControllerForm::current(Some("Acme"), &machines).unwrap();
        assert_eq!(m, 0);
        assert!(!got.settings.on);
        assert!(
            ControllerForm::current(None, &machines)
                .unwrap()
                .1
                .settings
                .on
        );
        let form = ControllerForm::open(Some("Acme"), &machines, &[1]);
        assert!(!form.on);
        assert_eq!(form.machine, 0, "turning it on again goes to its machine");
        // Only the claims of connected machines count, and only while its machine is away.
        machines[1].online = false;
        assert!(
            ControllerForm::current(Some("Acme"), &machines)
                .unwrap()
                .1
                .settings
                .on
        );
        machines[1].online = true;
        machines[0].online = true;
        assert!(
            ControllerForm::current(Some("Acme"), &machines)
                .unwrap()
                .1
                .settings
                .on
        );
    }

    #[test]
    fn a_newer_turn_off_of_another_machine_doesnt_hide_an_away_controller() {
        let mut machines = laptop_away();
        // Newer than Laptop's turn-on, but of machine 12: apply_claims leaves Laptop's on.
        machines[1].claims = vec![claim(Some("acme"), 12, false, 9)];
        assert!(
            ControllerForm::current(Some("Acme"), &machines)
                .unwrap()
                .1
                .settings
                .on
        );
        // Of Laptop itself: off.
        machines[1].claims.push(claim(Some("acme"), 10, false, 8));
        assert!(
            ControllerForm::current(Some("Acme"), &machines)
                .unwrap()
                .1
                .settings
                .on,
            "the winner (rev 9) is another machine's turn-off"
        );
        machines[1].claims = vec![claim(Some("acme"), 10, false, 8)];
        assert!(
            !ControllerForm::current(Some("Acme"), &machines)
                .unwrap()
                .1
                .settings
                .on
        );
    }

    #[test]
    fn an_older_turn_off_from_one_peer_loses_to_a_newer_turn_on_another_peer_knows() {
        let mut machines = laptop_away();
        let mut other = machine("Spare", vec![]);
        other.net.id = Some(Uuid::from_u128(12));
        other.net.member_ids = network();
        // Desk still lists the turn-off of Laptop (rev 6); Spare already heard that Laptop
        // was turned on again later (rev 7).
        machines[1].claims = vec![claim(Some("acme"), 10, false, 6)];
        other.claims = vec![claim(Some("acme"), 10, true, 7)];
        // Laptop's own last snapshot (rev 5) predates both.
        let machines = [machines[0].clone(), machines[1].clone(), other];
        assert!(
            ControllerForm::current(Some("Acme"), &machines)
                .unwrap()
                .1
                .settings
                .on
        );
        // Whichever order the peers come in.
        let swapped = [
            machines[0].clone(),
            machines[2].clone(),
            machines[1].clone(),
        ];
        assert!(
            ControllerForm::current(Some("Acme"), &swapped)
                .unwrap()
                .1
                .settings
                .on
        );
        // Ties in rev go by machine id, then on: a turn-on of a higher machine id wins.
        let mut tie = machines.clone();
        tie[1].claims = vec![claim(Some("acme"), 13, true, 7)];
        assert!(
            !ControllerForm::current(Some("Acme"), &tie)
                .unwrap()
                .1
                .settings
                .on
        );
    }

    #[test]
    fn turning_off_goes_through_a_machine_that_lists_the_away_one_as_a_member() {
        let machines = laptop_away();
        // This computer is connected, but its network doesn't have Laptop: it can't deliver.
        let mut outsider = machine("Outsider", vec![]);
        outsider.local = true;
        outsider.net.id = Some(Uuid::from_u128(20));
        outsider.net.member_ids = vec![Uuid::from_u128(20), Uuid::from_u128(21)];
        let off = turned_off(&machines[0].controllers[1]);
        let mut desk_elsewhere = machines[1].clone();
        desk_elsewhere.net.member_ids = vec![Uuid::from_u128(11)];
        let none = [machines[0].clone(), desk_elsewhere, outsider.clone()];
        let why = turn_off_request(0, Some("Acme"), off.clone(), &none).unwrap_err();
        assert_eq!(
            why,
            "Laptop is offline, and no connected machine of its network can turn its \
             controller off for it"
        );
        // Desk lists Laptop: through Desk, though this computer comes first otherwise.
        let some = [machines[0].clone(), outsider, machines[1].clone()];
        assert_eq!(
            turn_off_request(0, Some("Acme"), off, &some),
            Ok(ControllerRequest::TurnOffAway {
                via: 2,
                project: Some("Acme".into()),
                machine: Uuid::from_u128(10),
            })
        );
    }

    #[test]
    fn another_networks_claims_for_the_same_project_name_dont_hide_an_away_controller() {
        let mut machines = laptop_away();
        let mut stranger = machine("Stranger", vec![]);
        stranger.net.id = Some(Uuid::from_u128(30));
        stranger.net.member_ids = vec![Uuid::from_u128(30), Uuid::from_u128(31)];
        // Its own Acme moved to its member 31 later, and even a claim naming Laptop's id there
        // never reaches Laptop.
        stranger.claims = vec![claim(Some("acme"), 31, true, 9)];
        let both = [machines[0].clone(), machines[1].clone(), stranger.clone()];
        assert!(
            ControllerForm::current(Some("Acme"), &both)
                .unwrap()
                .1
                .settings
                .on
        );
        stranger.claims = vec![claim(Some("acme"), 10, false, 9)];
        let both = [machines[0].clone(), machines[1].clone(), stranger];
        assert!(
            ControllerForm::current(Some("Acme"), &both)
                .unwrap()
                .1
                .settings
                .on
        );
        // The same turn-off from Laptop's own network: off.
        machines[1].claims = vec![claim(Some("acme"), 10, false, 9)];
        assert!(
            !ControllerForm::current(Some("Acme"), &machines)
                .unwrap()
                .1
                .settings
                .on
        );
    }
    #[test]
    fn turning_off_an_away_controller_goes_through_a_connected_machine() {
        let mut machines = laptop_away();
        let off = turned_off(&machines[0].controllers[1]);
        assert_eq!(
            turn_off_request(0, Some(" Acme "), off.clone(), &machines),
            Ok(ControllerRequest::TurnOffAway {
                via: 1,
                project: Some("Acme".into()),
                machine: Uuid::from_u128(10),
            })
        );
        // Connected: to it, as before.
        machines[0].online = true;
        assert_eq!(
            turn_off_request(0, Some("Acme"), off.clone(), &machines),
            Ok(ControllerRequest::Set(0, off.clone()))
        );
        // No connected machine can record it: says why.
        machines[0].online = false;
        machines[1].remote_off = false;
        let why = turn_off_request(0, Some("Acme"), off, &machines).unwrap_err();
        assert!(why.starts_with("Laptop is offline"), "{why}");
    }

    #[test]
    fn saving_off_for_an_away_controller_sends_only_the_turn_off() {
        let machines = laptop_away();
        let section = Section::open("Acme", &machines).expect("the section opens");
        assert!(section.form.on && section.form.machine == 0);
        // Turned off: through Desk.
        let mut off = section.clone();
        off.form.on = false;
        assert_eq!(
            off.save("Acme", "Acme", &machines),
            Ok(vec![ControllerRequest::TurnOffAway {
                via: 1,
                project: Some("Acme".into()),
                machine: Uuid::from_u128(10),
            }])
        );
        // Its settings live on the away machine: nothing else can be saved meanwhile.
        let mut edited = off.clone();
        edited.form.instructions = "new".into();
        let why = edited.save("Acme", "Acme", &machines).unwrap_err();
        assert!(why[0].text.starts_with("Laptop is offline"), "{why:?}");
        assert_eq!(why[0].place, Place::Controller);
        // Changed while still on: to its machine, which fails there as offline (as before).
        let mut on = section.clone();
        on.form.instructions = "new".into();
        assert!(matches!(
            on.save("Acme", "Acme", &machines).unwrap()[..],
            [ControllerRequest::Set(0, _)]
        ));
        // Moved to a connected machine: on there, as before.
        let mut moved = section;
        moved.form.machine = 1;
        assert!(matches!(
            moved.save("Acme", "Acme", &machines).unwrap()[..],
            [ControllerRequest::Set(1, ref s)] if s.on
        ));
    }

    #[test]
    fn the_section_opens_for_an_away_controller_without_a_connected_machine_for_it() {
        let mut machines = laptop_away();
        machines[1].projects.clear();
        assert!(choices(Some("Acme"), &machines).is_empty());
        let section = Section::open("Acme", &machines).expect("it can still be turned off");
        assert_eq!(section.form.machine, 0);
        // Not once it is off.
        machines[1].claims = vec![claim(Some("acme"), 10, false, 6)];
        assert!(Section::open("Acme", &machines).is_none());
    }

    #[test]
    fn the_root_dialog_turns_off_a_root_controller_whose_machine_is_away() {
        let ctx = egui::Context::default();
        let mut machines = laptop_away();
        machines[1].controllers_feature = false;
        let mut dialog = RootDialog::open(&machines);
        assert!(dialog.choices.is_empty());
        assert!(dialog.form.on && dialog.form.machine == 0);
        dialog.form.on = false;
        let (_, shapes) = root_frames(&ctx, &mut dialog, &machines, vec![vec![], vec![]]);
        let save = find_text(&shapes, "Save").unwrap();
        let (replies, _) = root_frames(&ctx, &mut dialog, &machines, click(save.center()));
        assert_eq!(
            replies,
            [RootReply::Save(vec![ControllerRequest::TurnOffAway {
                via: 1,
                project: None,
                machine: Uuid::from_u128(10),
            }])]
        );
    }

    #[test]
    fn choices_are_online_machines_with_controllers_and_the_project() {
        let mut with = machine("a", vec![]);
        with.projects = vec![vilicus_client::ProjectInfo {
            description: String::new(),
            name: "acme".into(),
            color: "#7C6CF2".into(),
            folder: r"C:\A".into(),
            direnv: false,
        }];
        let mut old = with.clone();
        old.controllers_feature = false;
        let mut away = with.clone();
        away.online = false;
        let none = machine("d", vec![]);
        let machines = [with, old, away, none];
        assert_eq!(choices(Some("Acme"), &machines), [0]);
        assert_eq!(choices(None, &machines), [0, 3]);
    }
}
