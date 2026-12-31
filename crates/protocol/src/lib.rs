//! Wire protocol between the Vilicus helper and its clients (JSON text frames).

mod action_log;
pub mod automation;
pub mod cron;
pub mod factory;
pub mod files;
pub use action_log::{ActionRecord, ActionSource, LogQuery};
pub mod performance;
mod session_updates;
pub use session_updates::{apply_session_changes, session_changes};

use serde::{Deserialize, Serialize};
pub use uuid::Uuid;

pub const PROTOCOL_VERSION: u32 = 1;
pub const DEFAULT_PORT: u16 = 7777;
pub const HISTORY_LINES: usize = 5_000;
pub const FEATURE_WORKSPACE_RESTORE: &str = "workspace_restore";
/// Feature name a client sends in `auth` (and a helper echoes in `auth_ok`) for projects.
pub const FEATURE_PROJECTS: &str = "projects";
/// Feature name a client sends in `auth` (and a helper echoes in `auth_ok`) when it understands
/// `folder_missing`: a `set_project` whose folder doesn't exist is answered with it, and may be
/// sent again with `create_folder`.
pub const FEATURE_PROJECT_FOLDERS: &str = "project_folders";
/// Feature name a client sends in `auth` (and a helper echoes in `auth_ok`) when it takes
/// `session_updates` after the first full `sessions` instead of a full list on every change.
pub const FEATURE_SESSION_UPDATES: &str = "session_updates";
/// Read-only directory listings from the authenticated project host.
pub const FEATURE_FOLDER_BROWSER: &str = "folder_browser";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderEntry {
    pub name: String,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderListing {
    /// None shows starting locations such as the home directory and drive roots.
    pub path: Option<String>,
    pub parent: Option<String>,
    pub folders: Vec<FolderEntry>,
    pub has_more: bool,
}

/// Legacy peer update feature (`update_begin`, `update_piece`). No longer advertised.
pub const FEATURE_UPDATE: &str = "update";
/// Feature name for the machine network (`network` messages, secure connections).
pub const FEATURE_NETWORK: &str = "network";
pub const FEATURE_WEB_GATEWAY: &str = "web_gateway";
pub const FEATURE_WEB_UI_STATUS: &str = "web_ui_status";

/// Live state of the embedded HTTPS listener, shared only with local clients.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum WebUiStatus {
    Disabled,
    Starting {
        listen: std::net::SocketAddr,
    },
    Running {
        listen: std::net::SocketAddr,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<String>,
    },
    Failed {
        listen: Option<std::net::SocketAddr>,
        message: String,
    },
}

/// Public information published by a member's optional HTTPS gateway.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebGatewayInfo {
    pub network_id: Uuid,
    pub machine_id: Uuid,
    pub listen: std::net::SocketAddr,
    /// Optional preferred HTTPS origin in addition to the direct listener.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// SEC1 P-256 public keys of phones enrolled at this origin.
    pub devices: Vec<String>,
    /// SHA-256 verifier for this member's pairing card, base64url without padding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing_verifier: Option<String>,
}
/// Claude Code sessions, controllers and the feed.
pub const FEATURE_CONTROLLERS: &str = "controllers";
pub const FEATURE_CODEX_SESSIONS: &str = "codex_sessions";
pub const FEATURE_CODEX_CONTROLLERS: &str = "codex_controllers";
pub const FEATURE_ROOT_ONBOARDING: &str = "root_onboarding";
pub const FEATURE_SESSION_DIAGNOSTICS: &str = "session_diagnostics";
pub const FEATURE_ACTION_LOG: &str = "action_log";
pub const FEATURE_FILE_DOWNLOADS: &str = "terminal_file_downloads";
pub const FILE_CHUNK_SIZE: usize = 32 * 1024;
/// The helper takes files for a session (`FileRequest::Create`). Like downloads only over an
/// encrypted member connection or from this computer's window.
pub const FEATURE_FILE_UPLOADS: &str = "terminal_file_uploads";
/// The most bytes in one `FileRequest::Write`. Each waits for its answer, so a small piece is
/// slow over a VPN; as base64 it stays well inside the helper's message limit.
pub const UPLOAD_PIECE: usize = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum FileRequest {
    Resolve {
        session: Uuid,
        path: String,
        base: Option<String>,
    },
    Read {
        offset: u64,
    },
    /// A file of `size` bytes comes for `session`, into its project's `upload` folder. Answered
    /// `Ready`. The rest are for helpers with `FEATURE_FILE_UPLOADS`.
    Create {
        session: Uuid,
        name: String,
        size: u64,
    },
    /// Its next bytes, at most `UPLOAD_PIECE`. Answered `Ready` with the offset after them.
    Write {
        offset: u64,
        #[serde(with = "b64")]
        data: Vec<u8>,
    },
    /// All of it was sent. Answered `Stored`; a file that isn't finished is discarded.
    Finish,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum FileReply {
    Location {
        path: String,
        name: String,
        size: u64,
        base: Option<String>,
        recorded: bool,
        error: Option<String>,
    },
    Chunk {
        offset: u64,
        #[serde(with = "b64")]
        data: Vec<u8>,
    },
    Complete,
    /// The helper takes the bytes from `offset` on.
    Ready {
        offset: u64,
    },
    /// The uploaded file's full path on the helper's computer.
    Stored {
        path: String,
    },
    Failed {
        reason: String,
    },
}
pub const FEATURE_REPEATING_TASKS: &str = "repeating_tasks";
pub const FEATURE_AUTOMATION_ADVICE: &str = "automation_advice";
pub const FEATURE_SCHEDULE_ACTIONS: &str = "schedule_actions";
/// A project schedule addressed to its controller starts a fresh worker directly.
pub const FEATURE_DIRECT_PROJECT_SCHEDULES: &str = "direct_project_schedules";
/// A schedule's own `skip_permissions` decides for the sessions it starts.
pub const FEATURE_SCHEDULE_PERMISSIONS: &str = "schedule_permissions";
/// Schedules may run on a cron expression (`PromptSchedule.cron`). A helper that announces it
/// keeps a stored expression when a client that didn't announce it saves the whole list.
pub const FEATURE_CRON_SCHEDULES: &str = "cron_schedules";
pub const FEATURE_CONTROLLER_SCHEDULER: &str = "controller_scheduler";
/// The helper takes `turn_off_controller`: it records that a controller running on another
/// member, which is away, is to be turned off, and that member turns it off when it is back.
pub const FEATURE_REMOTE_CONTROLLER_OFF: &str = "remote_controller_off";
/// A window may request analysis of a structured desktop performance report.
pub const FEATURE_PERFORMANCE_REPORT: &str = "performance_report";
/// The raw bytes in one legacy `update_piece` (the last piece of a file may be
/// shorter). 256 KiB is about 350 KB of base64, well inside the helper's message limit.
pub const UPDATE_PIECE: usize = 256 * 1024;
/// The size limit for release downloads, extracted executables and restart checks.
pub const UPDATE_MAX_SIZE: u64 = 200 * 1024 * 1024;

/// Correlates a client request with the helper's `spawned`, `error` or `ok` answer.
pub type RequestId = u64;

/// Serializes `Vec<u8>` as a base64 string.
pub mod b64 {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(data: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(data))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(d)?;
        STANDARD.decode(text).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopState {
    Active,
    Locked,
    Disconnected,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SessionStatus {
    Running,
    Exited { code: u32 },
}

/// One decision for this machine. A stale window cannot act on a later offer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreOffer {
    pub id: Uuid,
    pub sessions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionInfo {
    /// Whether the shell has a live direct child, when its host monitors activity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busy: Option<bool>,
    pub id: Uuid,
    pub command: String,
    pub cwd: String,
    pub title: String,
    pub started_at: u64,
    pub status: SessionStatus,
    pub cols: u16,
    pub rows: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude: Option<ClaudeInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex: Option<ClaudeInfo>,
}

/// The label of a session without a name. Every build takes it where a label is required, so
/// it is also how a name is cleared.
pub const UNNAMED_SESSION: &str = ".";

/// The session name that a `task` label holds. Sessions belong straight to a project; the
/// label keeps the name it has on the wire and in saved files, which other builds read.
pub fn session_name(label: Option<&str>) -> Option<&str> {
    label
        .map(str::trim)
        .filter(|name| !name.is_empty() && *name != UNNAMED_SESSION)
}

impl SessionInfo {
    /// The name of a session of a project (or of the root controller): its `task` label, unless
    /// it has none ([`session_name`]).
    pub fn name(&self) -> Option<&str> {
        session_name(self.task.as_deref())
    }

    pub fn managed(&self) -> Option<&ClaudeInfo> {
        self.claude.as_ref().or(self.codex.as_ref())
    }

    pub fn provider(&self) -> Option<AgentProvider> {
        if self.codex.is_some() {
            Some(AgentProvider::Codex)
        } else {
            self.claude.as_ref().map(|_| AgentProvider::Claude)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentProvider {
    #[default]
    Claude,
    Codex,
}

impl AgentProvider {
    fn is_claude(&self) -> bool {
        *self == Self::Claude
    }
}

/// Codex launch options. By default the CLI uses the user's sandbox and approval settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexSpawn {
    #[serde(default, skip_serializing_if = "is_false")]
    pub skip_permissions: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub args: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<MessageFrom>,
}

/// Where a Claude Code session is, from its hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeState {
    Starting,
    Working,
    Idle,
    Waiting,
    Ended,
    /// A state of a later build (see the frozen wire names in CLAUDE.md): shown as nothing,
    /// never typed into.
    #[serde(other)]
    Unknown,
}

/// Which records a managed MCP caller may inspect, including closed sessions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum DiagnosticScope {
    Root,
    Project { project: String },
    Worker { project: String, session: Uuid },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticEvent {
    pub at: u64,
    pub stage: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub related_session: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<ClaudeState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDiagnostics {
    pub session: Uuid,
    pub provider: AgentProvider,
    pub state: ClaudeState,
    pub stuck: bool,
    pub changed_at: u64,
    pub events: Vec<DiagnosticEvent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<DeliveryInfo>,
}

/// What a Claude Code session is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeRole {
    #[default]
    Worker,
    Controller,
    Root,
    /// A role of a later build: neither a worker nor a controller here, takes no message.
    #[serde(other)]
    Unknown,
}

/// Who a message typed into a session comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MessageFrom {
    You {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        about: Option<String>,
    },
    Controller {
        project: String,
    },
    Worker {
        project: String,
        session: Uuid,
    },
    Root,
    Vilicus,
    /// Mixed or unattributable input, or a sender from a later build. Invalid for queueing.
    #[serde(other)]
    Unknown,
}

impl MessageFrom {
    /// The tag typed before the text; empty for the user's own text.
    pub fn tag(&self) -> String {
        match self {
            MessageFrom::You { about: None } => String::new(),
            MessageFrom::You { about: Some(text) } => {
                let mut cut: String = text.chars().take(60).collect();
                if text.chars().count() > 60 {
                    cut.push('…');
                }
                format!("[from you, about \"{}\"] ", tag_field(&cut))
            }
            MessageFrom::Controller { project } => {
                format!("[{} controller] ", tag_project(project))
            }
            MessageFrom::Worker { project, session } => {
                format!("[{} worker {session}] ", tag_project(project))
            }
            MessageFrom::Root => "[Root controller] ".to_string(),
            MessageFrom::Vilicus => "[Vilicus] ".to_string(),
            MessageFrom::Unknown => "[Unknown sender] ".to_string(),
        }
    }

    /// `text` as it goes into a message from this sender. A line after the first that reads as a
    /// sender's tag gets `> ` before it, so that text quoted or written by an agent never passes
    /// for the user's or another sender's own words. Vilicus's own tag stays in its messages:
    /// reports waiting together go as one, each line tagged. Every kind of line break becomes
    /// `\n`; the text is otherwise unchanged.
    pub fn quote_tags(&self, text: &str) -> String {
        let text = text
            .replace("\r\n", "\n")
            .replace(['\r', '\u{2028}', '\u{2029}'], "\n");
        let own = (*self == MessageFrom::Vilicus).then(|| self.tag());
        let mut out = String::with_capacity(text.len());
        for (n, line) in text.split('\n').enumerate() {
            if n > 0 {
                out.push('\n');
                let is_own = own.as_deref().is_some_and(|tag| line.starts_with(tag));
                if !is_own && reads_as_tag(line) {
                    out.push_str("> ");
                }
            }
            out.push_str(line);
        }
        out
    }
}

/// Whether a reader could take the start of `line` for a sender's tag ([`MessageFrom::tag`]):
/// whatever its case, spacing, invisible characters and Markdown marks before it.
fn reads_as_tag(line: &str) -> bool {
    let shown: String = (line.chars())
        .filter(|c| {
            (!c.is_control() || *c == '\t')
                && !matches!(c, '\u{00ad}' | '\u{061c}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
        })
        .collect();
    let shown = shown.trim_start_matches(|c: char| {
        c.is_whitespace() || matches!(c, '\\' | '*' | '_' | '`' | '#')
    });
    let Some(inner) = shown.strip_prefix('[') else {
        return false;
    };
    let inner = inner.split(']').next().unwrap_or_default().to_lowercase();
    let words: Vec<&str> = inner.split_whitespace().collect();
    let inner = words.join(" ");
    inner.starts_with("from you")
        || inner == "vilicus"
        || inner == "unknown sender"
        || inner.ends_with(" controller")
        || inner.contains(" worker ")
}

// The role and tag delimiters belong to Vilicus. Project names and feed excerpts are data.
fn tag_field(text: &str) -> String {
    let mut field = String::new();
    for ch in text.chars() {
        if ch.is_control()
            || matches!(ch, '[' | ']' | '"' | '\\' | '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            field.extend(ch.escape_unicode());
        } else {
            field.push(ch);
        }
    }
    field
}

fn tag_project(name: &str) -> String {
    let field = tag_field(name.trim());
    if field.eq_ignore_ascii_case("root") || field.to_ascii_lowercase().starts_with("from you,") {
        format!("project \"{field}\"")
    } else {
        field
    }
}

/// A message waiting to be typed into a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedInfo {
    pub id: Uuid,
    pub from: MessageFrom,
    /// At most 80 characters.
    pub preview: String,
}

/// A Claude paste awaiting its submit hook. Requests to the terminal are not acknowledgements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryPhase {
    PasteRequested,
    EnterRequested,
    AwaitingManualSubmit,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryInfo {
    /// Older helpers could persist a draft hold without its message identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Uuid>,
    pub phase: DeliveryPhase,
}

/// The Claude Code side of a session. Every field but `state` has a default, so that an app
/// still reads it when a helper of another build leaves one out (else the whole session list
/// would fail to parse).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeInfo {
    /// The direct worker that started this session, when delegated through MCP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<Uuid>,
    #[serde(default)]
    pub role: ClaudeRole,
    pub state: ClaudeState,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stuck: bool,
    /// Unix milliseconds.
    #[serde(default)]
    pub changed_at: u64,
    /// Completed turns.
    #[serde(default)]
    pub turns: u32,
    /// At most 300 characters.
    #[serde(default)]
    pub last_reply: Option<String>,
    #[serde(default)]
    pub carry_ons: u32,
    #[serde(default)]
    pub queued: Vec<QueuedInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<Box<DeliveryInfo>>,
    /// The Notification message while `Waiting`.
    #[serde(default)]
    pub waiting: Option<String>,
}

/// A spawn's request for a Claude Code session: the background part builds the `claude`
/// command line itself, with its hooks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeSpawn {
    /// Starts Claude with `--dangerously-skip-permissions`.
    pub skip_permissions: bool,
    /// The first prompt, typed once Claude is ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// The user's extra arguments for `claude`, appended as typed.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub args: String,
    /// Who the first prompt is from; none for the user's own text (typed untagged).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<MessageFrom>,
}

/// One prompt and its answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnInfo {
    pub prompt: String,
    pub from: MessageFrom,
    pub reply: Option<String>,
    pub asked_at: u64,
    pub answered_at: Option<u64>,
}

/// A session's turns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTurns {
    pub id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<Uuid>,
    pub project: Option<String>,
    pub task: Option<String>,
    pub turns: Vec<TurnInfo>,
}

/// What a feed entry tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedKind {
    Done,
    Started,
    /// Waits for the user's answer or dismissal ([`NeedsYouState`]).
    NeedsYou,
    Problem,
    Summary,
    /// A kind of a later build: shown as a plain entry, never posted here.
    #[serde(other)]
    Unknown,
}

/// Who wrote a feed entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FeedAuthor {
    Controller {
        project: String,
    },
    Root,
    /// The background part itself (stuck starts, sessions waiting on a question, failed
    /// deliveries).
    Vilicus,
    /// An author of a later build: never posted here.
    #[serde(other)]
    Unknown,
}

/// The session a feed entry is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedSession {
    /// The network id of the machine the session runs on (nil without a network).
    pub machine: Uuid,
    pub id: Uuid,
}

/// Where a `needs_you` entry stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum NeedsYouState {
    Open,
    /// The user's reply, and when (unix ms).
    Answered {
        reply: String,
        at: u64,
    },
    /// Closed without a message (by the user, or by Vilicus once its session moved on).
    Dismissed {
        at: u64,
    },
    /// A state of a later build: not open (nothing waits for the user, no reply).
    #[serde(other)]
    Unknown,
}

/// One entry of a machine's feed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedEntry {
    pub id: Uuid,
    /// Unix milliseconds.
    pub at: u64,
    /// None for the root controller's entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub author: FeedAuthor,
    pub kind: FeedKind,
    /// 1–500 characters; a summary's up to 4,000.
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// At most 5, each `http://` or `https://`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<FeedSession>,
    /// Only for `needs_you` entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs_you: Option<NeedsYouState>,
}

/// An open `needs_you` entry as the members tell each other (`needs_you_open`): what the tray
/// of every member counts and notifies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NeedsYouNote {
    /// The entry's id.
    pub id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub text: String,
}

/// A feed entry to post: the background part adds its id, time and (for `needs_you`) state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub author: FeedAuthor,
    pub kind: FeedKind,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<FeedSession>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScheduleTarget {
    /// Project default (a fresh worker using the controller's settings), or the root controller.
    Controller,
    Worker {
        session: Uuid,
    },
    NewSession {
        task: String,
        provider: AgentProvider,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptSchedule {
    pub id: Uuid,
    pub enabled: bool,
    pub minutes: u32,
    pub target: ScheduleTarget,
    pub prompt: String,
    /// Whether a session this schedule starts skips permissions; `None`: saved before the
    /// choice existed (see [`PromptSchedule::skips_permissions`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_permissions: Option<bool>,
    /// Run at the times this cron expression names (see [`cron::Cron`], in the helper's local
    /// time) instead of every `minutes`. Helpers without `cron_schedules` ignore it and use
    /// `minutes`, so clients send it only to helpers that announce that feature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cron: Option<String>,
}

impl PromptSchedule {
    pub fn next_after(&self, now: u64) -> u64 {
        now.saturating_add(u64::from(self.minutes) * 60_000)
    }

    /// Whether a session this schedule starts skips permissions, given its controller's
    /// `provider` and `codex_skip_permissions`. Without a choice of its own, the rule from
    /// before the choice existed: a new session each run skips; the project default follows
    /// the controller (Claude skips, Codex as its controller does).
    pub fn skips_permissions(&self, provider: AgentProvider, codex_skip_permissions: bool) -> bool {
        self.skip_permissions.unwrap_or(match self.target {
            ScheduleTarget::NewSession { .. } => true,
            _ => provider == AgentProvider::Claude || codex_skip_permissions,
        })
    }

    pub fn validate(&self, root: bool) -> Result<(), String> {
        if self.minutes == 0 {
            return Err("Choose an interval of at least one minute".into());
        }
        if self.prompt.trim().is_empty() || self.prompt.len() > 16 * 1024 {
            return Err("Enter a scheduled prompt of up to 16 KiB".into());
        }
        if let Some(cron) = &self.cron {
            cron::Cron::parse(cron)?;
        }
        if root && self.target != ScheduleTarget::Controller {
            return Err("Choose the root controller as the destination".into());
        }
        match &self.target {
            ScheduleTarget::Worker { session } if session.is_nil() => {
                Err("Choose a worker session for the schedule".into())
            }
            ScheduleTarget::NewSession { task, .. } if task.trim().is_empty() => {
                Err("Enter a name for the scheduled sessions".into())
            }
            _ => Ok(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleStatus {
    #[serde(default)]
    pub run_requested: bool,
    pub next_at: u64,
    pub last_result: Option<String>,
}

/// A single-schedule edit, applied against current settings on the owning helper.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ScheduleAction {
    Create { schedule: PromptSchedule },
    Update { id: Uuid, patch: SchedulePatch },
    Remove { id: Uuid },
    Run { id: Uuid },
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulePatch {
    pub prompt: Option<String>,
    pub minutes: Option<u32>,
    pub enabled: Option<bool>,
    pub target: Option<ScheduleTarget>,
    #[serde(default)]
    pub skip_permissions: Option<bool>,
    /// A cron expression to run on; an empty one goes back to running every `minutes`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cron: Option<String>,
}

impl SchedulePatch {
    pub fn between(base: &PromptSchedule, edited: &PromptSchedule) -> Self {
        Self {
            prompt: (edited.prompt != base.prompt).then(|| edited.prompt.clone()),
            minutes: (edited.minutes != base.minutes).then_some(edited.minutes),
            enabled: (edited.enabled != base.enabled).then_some(edited.enabled),
            target: (edited.target != base.target).then(|| edited.target.clone()),
            skip_permissions: (edited.skip_permissions != base.skip_permissions)
                .then_some(edited.skip_permissions)
                .flatten(),
            cron: (edited.cron != base.cron).then(|| edited.cron.clone().unwrap_or_default()),
        }
    }

    pub fn apply(self, schedule: &mut PromptSchedule) {
        if let Some(prompt) = self.prompt {
            schedule.prompt = prompt;
        }
        if let Some(minutes) = self.minutes {
            schedule.minutes = minutes;
        }
        if let Some(enabled) = self.enabled {
            schedule.enabled = enabled;
        }
        if let Some(target) = self.target {
            schedule.target = target;
        }
        if let Some(skip) = self.skip_permissions {
            schedule.skip_permissions = Some(skip);
        }
        if let Some(cron) = self.cron {
            let cron = cron.trim();
            schedule.cron = (!cron.is_empty()).then(|| cron.to_owned());
        }
    }

    /// Whether this edit sets a cron expression (only helpers with `cron_schedules` take one).
    pub fn sets_cron(&self) -> bool {
        self.cron.as_deref().is_some_and(|c| !c.trim().is_empty())
    }
}

/// One controller's settings on one machine: a project's controller, or the root controller
/// (no `project`). Only the root has a `folder` (a project's controller starts in the
/// project's); only a project's controller has a `summary_time` (`HH:MM`, local time).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControllerSettings {
    /// Omitted by older clients. An omitted list preserves schedules on an existing controller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedules: Option<Vec<PromptSchedule>>,
    #[serde(default, skip_serializing_if = "AgentProvider::is_claude")]
    pub provider: AgentProvider,
    /// Launch a Codex controller with approvals and sandboxing disabled.
    #[serde(default, skip_serializing_if = "is_false")]
    pub codex_skip_permissions: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Whether this machine runs it.
    pub on: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// The user's part of its instructions, at most 20,000 characters.
    #[serde(default)]
    pub instructions: String,
    #[serde(default)]
    pub summary_time: String,
}

/// A controller as one machine has it: its settings there and how it is doing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControllerInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub factory: Option<Box<factory::Board>>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub schedule_status: std::collections::BTreeMap<Uuid, ScheduleStatus>,
    pub settings: ControllerSettings,
    /// When the settings were last set (unix ms, or just past the rev before).
    pub rev: u64,
    /// Its running session on this machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<Uuid>,
    /// It kept ending, and this machine stopped starting it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub gave_up: bool,
    /// Today's summary wasn't asked for: the controller wasn't running at the time.
    #[serde(default, skip_serializing_if = "is_false")]
    pub missed_summary: bool,
    /// When its latest summary was posted (unix ms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_summary: Option<u64>,
}

/// Which machine last turned a controller on or off, as the members tell each other: the claim
/// with the highest `rev` (then the higher machine id, then `on`) wins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControllerClaim {
    /// The project's key (its name trimmed and lowercased); none for the root controller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub machine: Uuid,
    pub on: bool,
    pub rev: u64,
}

/// What a controller asks leave for before it does it (`allow`): the caps on starts and tells,
/// counted by the background part of the controller's machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Allowance {
    /// A session for task `task` of project `project`, started by that project's controller:
    /// at most 3 per task name and 10 per project per day (local date).
    Start { project: String, task: String },
    /// A message from one controller to another (`from`, `to`: a project's controller; none:
    /// the root controller): at most 10 per hour for each pair.
    Tell {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<String>,
    },
}

/// A project as stored on one machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectInfo {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    pub name: String,
    pub color: String,
    pub folder: String,
    pub direnv: bool,
}

/// One machine of the network, as the members tell each other and as windows see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberInfo {
    pub id: Uuid,
    pub name: String,
    /// "arm64" or "x64".
    pub arch: Option<String>,
    /// `ip:port` strings, newest first.
    pub addresses: Vec<String>,
    /// Bumped by the machine itself whenever its name, arch or addresses change.
    pub rev: u64,
}

/// The network this machine belongs to (a network of one for a machine that never joined).
///
/// `Debug` never shows the key, only whether it is there.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkInfo {
    /// This machine's id.
    pub machine_id: Uuid,
    pub network_id: Uuid,
    /// The network key in hex: filled only for local windows, never sent anywhere else.
    pub key: Option<String>,
    /// Every member, this machine included.
    pub members: Vec<MemberInfo>,
    /// The members this background part is connected to now (this machine included).
    pub online: Vec<Uuid>,
}

impl std::fmt::Debug for NetworkInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetworkInfo")
            .field("machine_id", &self.machine_id)
            .field("network_id", &self.network_id)
            .field("key", &self.key.as_ref().map(|_| ".."))
            .field("members", &self.members)
            .field("online", &self.online)
            .finish()
    }
}

/// A machine that answered a discovery probe on the local network.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NearbyMachine {
    /// The machine's own name.
    pub name: String,
    /// `ip:port` the answer came from, where to ask to join.
    pub address: String,
    /// Equal for machines of one network within one probe; differs between probes.
    pub tag: String,
}

/// A machine asking to join this network, as every member's windows show it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JoinRequestInfo {
    /// The request (not the machine): what `approve_join` and `deny_join` name.
    pub id: Uuid,
    /// The asking machine's name.
    pub name: String,
    /// The six digits the asking machine's window shows too.
    pub code: String,
    /// The asking machine is still on the member list here (it left while this member was
    /// away, or lost its network), so approving lets it in again.
    #[serde(default, skip_serializing_if = "is_false")]
    pub rejoin: bool,
}

/// How this machine's own request to join another network stands (`join_progress`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum JoinProgress {
    /// Reaching the machine at `to` (the address asked for).
    Connecting { to: String },
    /// Connected to the member named `to`: compare `code` with the one it shows.
    Code { code: String, to: String },
    /// The codes match here; waiting for a member to approve.
    Confirmed { code: String, to: String },
    /// This machine is in the network now, with `members` machines in all.
    Joined { members: usize },
    /// The request is over without joining.
    Ended { reason: String },
}

/// An update the helper tried and rejected, reported in `auth_ok`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedUpdate {
    pub build: String,
    pub reason: String,
}

/// The helper's answer to `update_begin` and `update_piece`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UpdateStatus {
    /// Send the first piece.
    Go,
    /// The piece was written; send the one at offset `next`.
    Ack { next: u64 },
    /// Another transfer or install is in progress; try later.
    Busy,
    /// This update is not wanted (nothing was started).
    Refused { reason: String },
    /// The transfer failed and was discarded.
    Broken { reason: String },
    /// The file arrived complete and checked; the helper installs it.
    Installing,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    TerminalFile {
        transfer: Uuid,
        action: FileRequest,
    },
    DecideRestore {
        offer: Uuid,
        restore: bool,
        request: RequestId,
    },
    GetWebGateway,
    Auth {
        token: String,
        protocol: u32,
        client: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        features: Vec<String>,
    },
    List,
    Spawn {
        command: String,
        cwd: Option<String>,
        cols: u16,
        rows: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task: Option<String>,
        /// A Claude session (helpers with `controllers`): `command` is not used, the
        /// background part builds the `claude` command line.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        claude: Option<ClaudeSpawn>,
        /// Start without loading the project's direnv, whatever its setting (the user's answer
        /// to an `error` with `direnv`). Older helpers ignore it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        without_direnv: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<RequestId>,
    },
    SpawnCodex {
        project: String,
        task: String,
        cols: u16,
        rows: u16,
        spawn: CodexSpawn,
        /// As in `spawn`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        without_direnv: bool,
        request: RequestId,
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
        #[serde(with = "b64")]
        data: Vec<u8>,
    },
    Resize {
        id: Uuid,
        cols: u16,
        rows: u16,
    },
    Close {
        id: Uuid,
    },
    /// Looks for machines on the local network; only this machine's own window may ask, and
    /// only with `network` announced. Answered by `nearby`.
    Discover {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<RequestId>,
    },
    SetProject {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous_name: Option<String>,
        color: String,
        folder: String,
        direnv: bool,
        /// Create `folder` (and its missing parents) when it doesn't exist, after every other
        /// check has passed. Sent only after the helper answered `folder_missing`.
        #[serde(default, skip_serializing_if = "is_false")]
        create_folder: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<RequestId>,
    },
    RemoveProject {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<RequestId>,
    },
    SetTask {
        id: Uuid,
        task: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<RequestId>,
    },
    /// Offers the file of build `build` (`size` bytes, lowercase hex `sha256`); answered with
    /// `update` (`go`, `busy` or `refused`). Only for helpers that list `update`. `manifest` is
    /// the publisher-signed release manifest that names the file (the text of
    /// `vilicus-release.json`, see the `vilicus-release` crate): helpers that check signatures
    /// refuse an offer without one, and older helpers ignore the field.
    UpdateBegin {
        build: String,
        size: u64,
        sha256: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        manifest: Option<String>,
    },
    /// The next piece of the offered file; `offset` is the number of bytes sent before it. A
    /// piece at any other offset ends the transfer: the helper discards it and answers
    /// `broken`. With no cancel message, apps abort a transfer that way (offset `u64::MAX`), so
    /// this stays (a frozen contract across versions).
    UpdatePiece {
        offset: u64,
        #[serde(with = "b64")]
        data: Vec<u8>,
    },
    /// Asks the machine at `address` (`ip:port`, an IP or a host name) to let this machine
    /// join its network; only this machine's own window may ask, with `network` announced, and
    /// only while this machine has no other members. Answered with `ok` (the ask started) or
    /// `error`; then `join_progress`.
    AskToJoin {
        address: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<RequestId>,
    },
    /// The code shown matches the member's: join once a member approves.
    ConfirmJoin,
    /// Gives up this machine's request to join.
    CancelJoin,
    /// Lets the machine of join request `id` in (with its own confirmation).
    ApproveJoin {
        id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<RequestId>,
    },
    /// Turns join request `id` down.
    DenyJoin {
        id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<RequestId>,
    },
    /// Renames member `id` (1–40 characters, trimmed): this machine itself, or another member,
    /// which takes it over its link. From this machine's own window or a member's, with
    /// `network` announced. Answered with `ok` or `error`.
    RenameMachine {
        id: Uuid,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<RequestId>,
    },
    /// Leaves the network and starts a network of one (a new network id and key; the
    /// sessions stay). Only this machine's own window may ask. Answered with `ok` or `error`.
    ResetNetwork {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<RequestId>,
    },
    /// The first message of a connection that asks this machine's background part to relay it
    /// to member `to` over its links; only from this computer, with this machine's token.
    /// Answered with `relay_ok` once a route is open (then every Binary message is forwarded
    /// unchanged both ways, and a Text message ends it) or `relay_failed`.
    Relay {
        to: Uuid,
        token: String,
    },
    ProjectAutomation {
        project: String,
        action: automation::AutomationAction,
        request: RequestId,
    },
    ListFolders {
        path: Option<String>,
        after: Option<String>,
        request: RequestId,
    },
    ReadMachineLogs {
        query: LogQuery,
        request: RequestId,
    },
    ReadDiagnostics {
        id: Uuid,
        scope: DiagnosticScope,
        request: RequestId,
    },
    /// The turns (prompts and replies) of this machine's Claude sessions, closed ones
    /// included: of project `project`, of session `id`, or all; with `since` (unix ms), only
    /// the turns asked at or after it. Answered by `turns`. Helpers with `controllers`.
    ReadTurns {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        since: Option<u64>,
        request: RequestId,
    },
    /// Queues `text` (1 byte to 16 KiB) from `from` for Claude session `id`: typed, with the
    /// sender's tag, once that session's Claude is idle. Who may send what where is the
    /// background part's to check. Answered with `ok` or `error`. Helpers with `controllers`.
    QueueMessage {
        id: Uuid,
        from: MessageFrom,
        text: String,
        request: RequestId,
    },
    /// Repeat a prompt in a local project worker. Zero minutes cancels the schedule.
    SetTaskRepeat {
        controller: Uuid,
        id: Uuid,
        minutes: u32,
        text: String,
        request: RequestId,
    },
    /// Ask this managed session to analyze diagnostics. The helper renders the prompt.
    AnalyzePerformance {
        id: Uuid,
        report: Box<performance::Report>,
        request: RequestId,
    },
    /// Drops message `message` while it still waits in session `id`'s queue. Answered with
    /// `ok` or `error`. Helpers with `controllers`.
    DropMessage {
        id: Uuid,
        message: Uuid,
        request: RequestId,
    },
    /// Session `id`'s run of messages from its controller starts again from none (the user
    /// answered a "needs you" about it). No answer. Helpers with `controllers`.
    ResetCarryOn {
        id: Uuid,
    },
    /// Posts `entry` to this machine's feed; `poster` is the posting controller's own session
    /// on this machine (a reply goes there). Answered with `ok` or `error`. Helpers with
    /// `controllers`.
    Post {
        entry: NewEntry,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        poster: Option<Uuid>,
        request: RequestId,
    },
    /// Answers the open `needs_you` entry `id` of this machine's feed with `text`, which is
    /// typed into the controller that posted it. Answered with `ok` or `error`. Helpers with
    /// `controllers`.
    ReplyFeed {
        id: Uuid,
        text: String,
        request: RequestId,
    },
    /// Closes the open `needs_you` entry `id` of this machine's feed without a message.
    /// Answered with `ok` or `error`. Helpers with `controllers`.
    DismissFeed {
        id: Uuid,
        request: RequestId,
    },
    /// Stores one controller's settings on this machine (`on`: this machine runs it, and
    /// whichever ran it before turns it off). Answered with `ok` or `error`. Helpers with
    /// `controllers`.
    SetController {
        settings: ControllerSettings,
        request: RequestId,
    },
    /// Turns off the controller of `project` (none: the root) that runs on the member
    /// `machine` while that member is away: this machine records the turn-off as the newest
    /// claim for the controller, the members pass it on, and `machine` turns its setting off
    /// when the claim reaches it (unless it was turned on again later). Refused when the
    /// controller now runs on another machine. Answered with `ok` or `error`. Helpers with
    /// `remote_controller_off`.
    TurnOffController {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        machine: Uuid,
        request: RequestId,
    },
    /// Create the first local root controller with a one-time welcome prompt.
    StartFirstRoot {
        provider: AgentProvider,
        request: RequestId,
    },
    ScheduleAction {
        project: Option<String>,
        action: ScheduleAction,
        request: RequestId,
    },
    /// Pauses (or resumes) every controller of the network. Answered with `ok` or `error`.
    /// Helpers with `controllers`.
    SetPaused {
        paused: bool,
        request: RequestId,
    },
    /// Asks the controller of `project` running on this machine for its standup summary now
    /// (the daily prompt, at once). Answered with `ok` or `error` (it isn't running here).
    /// Helpers with `controllers`.
    SummaryNow {
        project: String,
        request: RequestId,
    },
    /// Asks leave for `what` within the caps; granted, it is counted. Answered with `ok`, or
    /// `error` saying which cap and to post a needs you instead. Helpers with `controllers`.
    Allow {
        what: Allowance,
        request: RequestId,
    },
}

/// `Debug` never shows a token (`auth` and `relay` carry one): the message as JSON, with
/// `".."` in its place.
impl std::fmt::Debug for ClientMsg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut json = serde_json::to_value(self).map_err(|_| std::fmt::Error)?;
        if let Some(token) = json.get_mut("token") {
            *token = serde_json::Value::from("..");
        }
        write!(f, "ClientMsg({json})")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg {
    TerminalFile {
        transfer: Uuid,
        reply: FileReply,
    },
    WorkspaceRestore {
        offer: Option<RestoreOffer>,
    },
    WebGateway {
        info: Option<WebGatewayInfo>,
    },
    WebUiStatus {
        status: WebUiStatus,
    },
    AuthOk {
        hostname: String,
        helper_version: String,
        protocol: u32,
        desktop: DesktopState,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        features: Vec<String>,
        /// The running build's id; none for a development build.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        build: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        published: bool,
        /// `arm64` or `x64`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        arch: Option<String>,
        /// Where the helper's exe is.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exe: Option<String>,
        /// The newest update this helper rejected that is newer than the running build.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failed_update: Option<FailedUpdate>,
        /// This machine's id in the machine network (helpers with `network`): a window checks
        /// that it reached the member it meant to.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        machine_id: Option<Uuid>,
    },
    AuthFailed {
        reason: String,
    },
    Sessions {
        sessions: Vec<SessionInfo>,
    },
    /// What changed in the session list since the last list or update on this connection:
    /// sessions that are new or differ (whole), and the ids no longer listed. Only for clients
    /// that announced `session_updates`; the first list after `auth_ok` is still `sessions`.
    SessionUpdates {
        changed: Vec<SessionInfo>,
        gone: Vec<Uuid>,
    },
    Spawned {
        session: SessionInfo,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<RequestId>,
    },
    Snapshot {
        id: Uuid,
        cols: u16,
        rows: u16,
        #[serde(with = "b64")]
        data: Vec<u8>,
    },
    Output {
        id: Uuid,
        #[serde(with = "b64")]
        data: Vec<u8>,
    },
    Resized {
        id: Uuid,
        cols: u16,
        rows: u16,
    },
    Desktop {
        state: DesktopState,
    },
    Error {
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<RequestId>,
        /// The answer to a spawn whose project environment direnv couldn't load: the same spawn
        /// with `without_direnv` starts it. Older clients ignore it and show the message.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        direnv: bool,
    },
    Projects {
        projects: Vec<ProjectInfo>,
    },
    Ok {
        request: RequestId,
    },
    /// The answer to a `set_project` with a `request` id and without `create_folder` whose
    /// folder is a full path that doesn't exist, when everything else about it was fine; only
    /// for clients that announced `project_folders` (others get `Folder not found: …`). Nothing
    /// was stored.
    FolderMissing {
        request: RequestId,
        folder: String,
    },
    /// The answer to `update_begin` and `update_piece`; only for clients that announced
    /// `update`. Flat on the wire: `{"type":"update","status":"ack","next":5}`.
    Update {
        #[serde(flatten)]
        status: UpdateStatus,
    },
    /// The machine network as this background part knows it, at login and after every change;
    /// only for clients that announced `network`. The key is filled only for this machine's
    /// own windows (token logins over loopback).
    Network {
        info: NetworkInfo,
    },
    /// The answer to `discover`; only for clients that announced `network`.
    Nearby {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<RequestId>,
        machines: Vec<NearbyMachine>,
    },
    /// How this machine's own request to join stands; only for this machine's own windows
    /// that announced `network`.
    JoinProgress {
        progress: JoinProgress,
    },
    /// Every open request to join this network that this member knows of (held here or
    /// told by another member), after every change; only for clients that announced
    /// `network`.
    JoinRequests {
        requests: Vec<JoinRequestInfo>,
    },
    /// The answer to `relay`: the route is open, and from now on every Binary message is
    /// forwarded unchanged both ways.
    RelayOk,
    /// The answer to `relay`: no route was opened, and why; the connection closes.
    RelayFailed {
        reason: String,
    },
    AutomationContext {
        request: RequestId,
        context: automation::AutomationContext,
    },
    Folders {
        request: RequestId,
        listing: FolderListing,
    },
    MachineLogs {
        request: RequestId,
        records: Vec<ActionRecord>,
    },
    Diagnostics {
        request: RequestId,
        snapshot: SessionDiagnostics,
    },
    /// The answer to `read_turns`: each session's turns, oldest first.
    Turns {
        request: RequestId,
        sessions: Vec<SessionTurns>,
    },
    /// This machine's feed, oldest first: after login (and again if the client fell behind),
    /// only for clients that announced `controllers`.
    Feed {
        entries: Vec<FeedEntry>,
    },
    /// A new or changed entry of this machine's feed; only for clients that announced
    /// `controllers`.
    FeedEntry {
        entry: FeedEntry,
    },
    /// This machine's controllers (the root's first, then by project) and whether the
    /// network's controllers are paused: after login and after every change, only for
    /// clients that announced `controllers`.
    Controllers {
        controllers: Vec<ControllerInfo>,
        paused: bool,
        /// The network's claims as this machine has them (helpers with
        /// `remote_controller_off`): which machine last turned each controller on or off. A
        /// window shows an away machine's controller as off once a newer claim beats it.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        claims: Vec<ControllerClaim>,
    },
}

/// What the background parts of one network tell each other over a link: a secure connection
/// (member handshake) between two members, every message sealed. The first message each way is
/// `hello`. A receiver ignores types it doesn't know (another build may know more).
///
/// A join connection (join handshake, no key) carries `join`, `join_confirm`, `join_cancel` and
/// `join_adopted` from the asking machine, and `members` (the member itself, first),
/// `admitted` and `refused` from the member. `Debug` never shows the key `admitted` carries.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PeerMsg {
    /// Who is speaking, its network, and every member it knows (itself included).
    Hello {
        machine_id: Uuid,
        network_id: Uuid,
        members: Vec<MemberInfo>,
    },
    /// The full member list, after a change.
    Members { members: Vec<MemberInfo> },
    /// Renames member `id`: only that member itself applies it.
    Rename { id: Uuid, name: String },
    /// Member `id` leaves the network; `rev` is its own record's `rev` as it left. Passed on
    /// once by every member that takes it; a member whose record of `id` is newer (it came
    /// back) ignores it.
    Leaving {
        id: Uuid,
        #[serde(default)]
        rev: u64,
    },
    /// The members `from` has live links to now (relay routes choose by them).
    Linked { from: Uuid, to: Vec<Uuid> },
    /// Join connection, first message of the asking machine: who it is and where it can be
    /// reached, and its own record's `rev` (once let in, its record there starts at that rev,
    /// above any it had before it left).
    Join {
        machine_id: Uuid,
        name: String,
        arch: Option<String>,
        addresses: Vec<String>,
        #[serde(default)]
        rev: u64,
    },
    /// Join connection: the code matches on the asking machine.
    JoinConfirm,
    /// Join connection: the asking machine gives up.
    JoinCancel,
    /// Join connection: the asking machine is in. The network key in hex, as in the membership
    /// file; never logged or shown.
    Admitted {
        network_id: Uuid,
        key: String,
        members: Vec<MemberInfo>,
    },
    /// Join connection: the request is over without joining, and why.
    Refused { reason: String },
    /// Join connection: the asking machine took the network `admitted` gave it (and saved it);
    /// only then does the member add it.
    JoinAdopted,
    /// A join request the sender holds the connection of, for the receiver's windows.
    JoinRequest { request: JoinRequestInfo },
    /// Approve or deny join request `id`, pressed on the sender, for the member holding it.
    JoinDecision { id: Uuid, approve: bool },
    /// Join request `id` the sender held is over.
    JoinEnded { id: Uuid },
    /// Opens relayed stream `id` to member `to`: the receiver serves it itself if `to` is the
    /// receiver, else splices it to its own stream over its direct link to `to` (never
    /// further). Ids are unique per link and direction: the machine with the lower id numbers
    /// its streams 2, 4, 6…, the other 1, 3, 5…
    StreamOpen { id: u64, to: Uuid },
    /// Stream `id` is open end to end.
    StreamOpened { id: u64 },
    /// One message of stream `id` (a Binary WebSocket message, unchanged). Each direction of a
    /// stream may have at most `STREAM_CREDIT` bytes of data unacknowledged.
    StreamData {
        id: u64,
        #[serde(with = "b64")]
        data: Vec<u8>,
    },
    /// The receiver of stream `id` took `bytes` more bytes of its data: the sender may send
    /// that much more.
    StreamAck { id: u64, bytes: u64 },
    /// Stream `id` is over (or was never opened), both ways, and why.
    StreamClose { id: u64, reason: String },
    /// Member `from`'s open `needs_you` entries, all of them, at its revision `rev` (unix ms of
    /// its latest change; each change has a higher one). A member sends its own on every link
    /// right after `hello` and after every change; a receiver keeps the newest per member and
    /// passes a newer one on once to its other links.
    NeedsYouOpen {
        from: Uuid,
        rev: u64,
        notes: Vec<NeedsYouNote>,
    },
    /// What the sender knows of the network's controllers: the pause at its revision
    /// `paused_rev` (the higher wins), and the claims (the highest per controller wins). Sent
    /// on every link right after `hello` and after every change; a receiver that learned
    /// something passes its own on.
    ControllerState {
        paused: bool,
        paused_rev: u64,
        claims: Vec<ControllerClaim>,
    },
}

/// The most data bytes of one direction of a relayed stream that may be on their way without
/// a `stream_ack`.
pub const STREAM_CREDIT: u64 = 256 * 1024;

impl std::fmt::Debug for PeerMsg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PeerMsg::Hello {
                machine_id,
                network_id,
                members,
            } => f
                .debug_struct("Hello")
                .field("machine_id", machine_id)
                .field("network_id", network_id)
                .field("members", members)
                .finish(),
            PeerMsg::Members { members } => {
                f.debug_struct("Members").field("members", members).finish()
            }
            PeerMsg::Rename { id, name } => f
                .debug_struct("Rename")
                .field("id", id)
                .field("name", name)
                .finish(),
            PeerMsg::Leaving { id, rev } => f
                .debug_struct("Leaving")
                .field("id", id)
                .field("rev", rev)
                .finish(),
            PeerMsg::Linked { from, to } => f
                .debug_struct("Linked")
                .field("from", from)
                .field("to", to)
                .finish(),
            PeerMsg::Join {
                machine_id,
                name,
                arch,
                addresses,
                rev,
            } => f
                .debug_struct("Join")
                .field("machine_id", machine_id)
                .field("name", name)
                .field("arch", arch)
                .field("addresses", addresses)
                .field("rev", rev)
                .finish(),
            PeerMsg::JoinConfirm => f.write_str("JoinConfirm"),
            PeerMsg::JoinCancel => f.write_str("JoinCancel"),
            PeerMsg::Admitted {
                network_id,
                key: _,
                members,
            } => f
                .debug_struct("Admitted")
                .field("network_id", network_id)
                .field("key", &"..")
                .field("members", members)
                .finish(),
            PeerMsg::Refused { reason } => {
                f.debug_struct("Refused").field("reason", reason).finish()
            }
            PeerMsg::JoinAdopted => f.write_str("JoinAdopted"),
            PeerMsg::JoinRequest { request } => f
                .debug_struct("JoinRequest")
                .field("request", request)
                .finish(),
            PeerMsg::JoinDecision { id, approve } => f
                .debug_struct("JoinDecision")
                .field("id", id)
                .field("approve", approve)
                .finish(),
            PeerMsg::JoinEnded { id } => f.debug_struct("JoinEnded").field("id", id).finish(),
            PeerMsg::StreamOpen { id, to } => f
                .debug_struct("StreamOpen")
                .field("id", id)
                .field("to", to)
                .finish(),
            PeerMsg::StreamOpened { id } => f.debug_struct("StreamOpened").field("id", id).finish(),
            // Only its size: relayed data is sealed end to end, and may be long.
            PeerMsg::StreamData { id, data } => f
                .debug_struct("StreamData")
                .field("id", id)
                .field("len", &data.len())
                .finish(),
            PeerMsg::StreamAck { id, bytes } => f
                .debug_struct("StreamAck")
                .field("id", id)
                .field("bytes", bytes)
                .finish(),
            PeerMsg::StreamClose { id, reason } => f
                .debug_struct("StreamClose")
                .field("id", id)
                .field("reason", reason)
                .finish(),
            PeerMsg::NeedsYouOpen { from, rev, notes } => f
                .debug_struct("NeedsYouOpen")
                .field("from", from)
                .field("rev", rev)
                .field("notes", notes)
                .finish(),
            PeerMsg::ControllerState {
                paused,
                paused_rev,
                claims,
            } => f
                .debug_struct("ControllerState")
                .field("paused", paused)
                .field("paused_rev", paused_rev)
                .field("claims", claims)
                .finish(),
        }
    }
}

impl PeerMsg {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("PeerMsg serializes")
    }

    pub fn from_json(s: &str) -> serde_json::Result<Self> {
        serde_json::from_str(s)
    }
}

impl ClientMsg {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("ClientMsg serializes")
    }

    pub fn from_json(s: &str) -> serde_json::Result<Self> {
        serde_json::from_str(s)
    }
}

impl ServerMsg {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("ServerMsg serializes")
    }

    pub fn from_json(s: &str) -> serde_json::Result<Self> {
        serde_json::from_str(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Other builds read these: only add to them.
    #[test]
    fn upload_messages_keep_their_shape() {
        let write = FileRequest::Write {
            offset: 3,
            data: b"abc".to_vec(),
        };
        let json = r#"{"action":"write","offset":3,"data":"YWJj"}"#;
        assert_eq!(serde_json::to_string(&write).unwrap(), json);
        assert_eq!(serde_json::from_str::<FileRequest>(json).unwrap(), write);
        let finish = serde_json::to_string(&FileRequest::Finish).unwrap();
        assert_eq!(finish, r#"{"action":"finish"}"#);
        let stored = FileReply::Stored { path: "/a".into() };
        let json = serde_json::to_string(&stored).unwrap();
        assert_eq!(json, r#"{"state":"stored","path":"/a"}"#);
    }

    #[test]
    fn schedules_without_a_permission_choice_keep_the_old_rule() {
        let old: PromptSchedule = serde_json::from_str(
            r#"{"id":"00000000-0000-0000-0000-000000000001","enabled":true,"minutes":5,
                "target":{"kind":"controller"},"prompt":"p"}"#,
        )
        .unwrap();
        assert_eq!(old.skip_permissions, None);
        assert!(
            !serde_json::to_string(&old)
                .unwrap()
                .contains("skip_permissions")
        );
        assert!(old.skips_permissions(AgentProvider::Claude, false));
        assert!(!old.skips_permissions(AgentProvider::Codex, false));
        assert!(old.skips_permissions(AgentProvider::Codex, true));
        let each_run = PromptSchedule {
            target: ScheduleTarget::NewSession {
                task: "t".into(),
                provider: AgentProvider::Codex,
            },
            ..old.clone()
        };
        assert!(each_run.skips_permissions(AgentProvider::Codex, false));
        for chosen in [true, false] {
            for s in [&old, &each_run] {
                let s = PromptSchedule {
                    skip_permissions: Some(chosen),
                    ..s.clone()
                };
                assert_eq!(s.skips_permissions(AgentProvider::Codex, !chosen), chosen);
                assert_eq!(s.skips_permissions(AgentProvider::Claude, !chosen), chosen);
            }
        }
    }

    #[test]
    fn a_schedule_permission_change_alone_is_a_patch() {
        let base = PromptSchedule {
            id: Uuid::from_u128(1),
            enabled: true,
            minutes: 5,
            target: ScheduleTarget::Controller,
            prompt: "p".into(),
            skip_permissions: Some(true),
            cron: None,
        };
        let edited = PromptSchedule {
            skip_permissions: Some(false),
            ..base.clone()
        };
        let patch = SchedulePatch::between(&base, &edited);
        assert_ne!(patch, SchedulePatch::default());
        let mut applied = base.clone();
        patch.apply(&mut applied);
        assert_eq!(applied, edited);
    }

    #[test]
    fn a_cron_expression_is_set_and_cleared_by_patches() {
        let base = PromptSchedule {
            id: Uuid::from_u128(1),
            enabled: true,
            minutes: 5,
            target: ScheduleTarget::Controller,
            prompt: "p".into(),
            skip_permissions: None,
            cron: None,
        };
        assert!(!serde_json::to_string(&base).unwrap().contains("cron"));
        let on_cron = PromptSchedule {
            cron: Some("0 9 * * 1-5".into()),
            ..base.clone()
        };
        let set = SchedulePatch::between(&base, &on_cron);
        assert!(set.sets_cron());
        let cleared = SchedulePatch::between(&on_cron, &base);
        assert_eq!(cleared.cron.as_deref(), Some(""));
        assert!(!cleared.sets_cron());
        let mut applied = base.clone();
        set.apply(&mut applied);
        assert_eq!(applied, on_cron);
        cleared.apply(&mut applied);
        assert_eq!(applied, base);
        // An old client's patch has no cron: the expression stays.
        let mut kept = on_cron.clone();
        SchedulePatch {
            prompt: Some("q".into()),
            ..Default::default()
        }
        .apply(&mut kept);
        assert_eq!(kept.cron, on_cron.cron);
        assert!(
            PromptSchedule {
                cron: Some("61 * * * *".into()),
                ..base
            }
            .validate(true)
            .is_err()
        );
    }

    #[test]
    fn session_info_busy_is_optional_on_the_wire() {
        let legacy = serde_json::json!({
            "id": Uuid::nil(), "command": "", "cwd": "", "title": "", "started_at": 1,
            "status": {"state": "running"}, "cols": 80, "rows": 24
        });
        let mut info: SessionInfo = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(info.busy, None);
        assert_eq!(serde_json::to_value(&info).unwrap(), legacy);
        for busy in [true, false] {
            info.busy = Some(busy);
            assert_eq!(serde_json::to_value(&info).unwrap()["busy"], busy);
        }
    }

    #[test]
    fn input_data_is_base64() {
        let id = Uuid::nil();
        let json = ClientMsg::Input {
            id,
            data: b"hi".to_vec(),
        }
        .to_json();
        assert_eq!(
            json,
            r#"{"type":"input","id":"00000000-0000-0000-0000-000000000000","data":"aGk="}"#
        );
    }

    #[test]
    fn exited_status_shape() {
        let v = serde_json::to_value(SessionStatus::Exited { code: 3 }).unwrap();
        assert_eq!(v, serde_json::json!({"state":"exited","code":3}));
    }

    #[test]
    fn list_is_bare_tag() {
        assert_eq!(ClientMsg::List.to_json(), r#"{"type":"list"}"#);
    }

    #[test]
    fn claude_types_round_trip() {
        let id = Uuid::from_u128(5);
        let claude = ClaudeInfo {
            parent: None,
            role: ClaudeRole::Controller,
            state: ClaudeState::Waiting,
            stuck: true,
            changed_at: 1_700_000_000_000,
            turns: 3,
            last_reply: Some("done".into()),
            carry_ons: 2,
            delivery: None,
            queued: vec![QueuedInfo {
                id,
                from: MessageFrom::Controller {
                    project: "Acme".into(),
                },
                preview: "hi".into(),
            }],
            waiting: Some("Claude needs your permission".into()),
        };
        let json = serde_json::to_string(&claude).unwrap();
        assert!(json.contains(r#""state":"waiting""#) && json.contains(r#""role":"controller""#));
        assert_eq!(serde_json::from_str::<ClaudeInfo>(&json).unwrap(), claude);
        for from in [
            MessageFrom::You { about: None },
            MessageFrom::You {
                about: Some("x".into()),
            },
            MessageFrom::Controller {
                project: "Acme".into(),
            },
            MessageFrom::Root,
            MessageFrom::Vilicus,
        ] {
            let json = serde_json::to_string(&from).unwrap();
            assert!(json.contains(r#""kind""#));
            assert_eq!(serde_json::from_str::<MessageFrom>(&json).unwrap(), from);
        }
        let turn = TurnInfo {
            prompt: "p".into(),
            from: MessageFrom::Root,
            reply: None,
            asked_at: 1,
            answered_at: None,
        };
        let json = serde_json::to_string(&turn).unwrap();
        assert_eq!(serde_json::from_str::<TurnInfo>(&json).unwrap(), turn);
        let mut info = SessionInfo {
            busy: None,
            id,
            command: "claude".into(),
            cwd: "C:/work".into(),
            title: "t".into(),
            started_at: 1,
            status: SessionStatus::Running,
            cols: 80,
            rows: 24,
            project: None,
            task: None,
            codex: None,
            claude: None,
        };
        let json = serde_json::to_string(&info).unwrap();
        assert!(!json.contains(r#""claude":"#), "{json}");
        assert_eq!(serde_json::from_str::<SessionInfo>(&json).unwrap(), info);
        info.claude = Some(claude);
        let json = serde_json::to_string(&info).unwrap();
        assert_eq!(serde_json::from_str::<SessionInfo>(&json).unwrap(), info);
        let turns = SessionTurns {
            id,
            parent: None,
            project: Some("Acme".into()),
            task: None,
            turns: vec![turn],
        };
        let json = serde_json::to_string(&turns).unwrap();
        assert_eq!(serde_json::from_str::<SessionTurns>(&json).unwrap(), turns);
        let read = ClientMsg::ReadTurns {
            project: None,
            id: None,
            since: None,
            request: 9,
        };
        assert_eq!(read.to_json(), r#"{"type":"read_turns","request":9}"#);
        let queue = ClientMsg::QueueMessage {
            id,
            from: MessageFrom::Root,
            text: "hi".into(),
            request: 3,
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&queue.to_json()).unwrap(),
            serde_json::json!({"type": "queue_message", "id": id, "from": {"kind": "root"},
                               "text": "hi", "request": 3})
        );
        assert_eq!(
            ClientMsg::ResetCarryOn { id }.to_json(),
            format!(r#"{{"type":"reset_carry_on","id":"{id}"}}"#)
        );
        let drop = ClientMsg::DropMessage {
            id,
            message: id,
            request: 4,
        };
        assert!(drop.to_json().starts_with(r#"{"type":"drop_message","#));
        let spawn = ClaudeSpawn {
            skip_permissions: true,
            prompt: None,
            args: String::new(),
            from: None,
        };
        assert_eq!(
            serde_json::to_string(&spawn).unwrap(),
            r#"{"skip_permissions":true}"#
        );
    }

    #[test]
    fn values_from_a_later_build_read_as_unknown() {
        assert_eq!(
            serde_json::from_value::<ClaudeState>(serde_json::json!("compacting")).unwrap(),
            ClaudeState::Unknown
        );
        assert_eq!(
            serde_json::from_value::<ClaudeRole>(serde_json::json!("reviewer")).unwrap(),
            ClaudeRole::Unknown
        );
        assert_eq!(
            serde_json::from_value::<FeedKind>(serde_json::json!("blocked")).unwrap(),
            FeedKind::Unknown
        );
        assert_eq!(
            serde_json::from_value::<MessageFrom>(
                serde_json::json!({"kind": "slack", "channel": "x"})
            )
            .unwrap(),
            MessageFrom::Unknown
        );
        assert_eq!(
            serde_json::from_value::<FeedAuthor>(serde_json::json!({"kind": "jira", "board": 3}))
                .unwrap(),
            FeedAuthor::Unknown
        );
        assert_eq!(
            serde_json::from_value::<NeedsYouState>(
                serde_json::json!({"state": "snoozed", "until": 5})
            )
            .unwrap(),
            NeedsYouState::Unknown
        );
        // One session in a new state never costs a machine's whole list.
        let sessions = serde_json::json!({"type": "sessions", "sessions": [{
            "id": Uuid::from_u128(1), "command": "claude", "cwd": "C:/w", "title": "t",
            "started_at": 1, "status": {"state": "running"}, "cols": 80, "rows": 24,
            "claude": {"role": "reviewer", "state": "compacting",
                       "queued": [{"id": Uuid::from_u128(2), "from": {"kind": "slack"},
                                   "preview": "p"}]}}]});
        let ServerMsg::Sessions { sessions } =
            serde_json::from_value::<ServerMsg>(sessions).unwrap()
        else {
            panic!("not a session list");
        };
        let claude = sessions[0].claude.as_ref().unwrap();
        assert_eq!(
            (claude.role, claude.state, &claude.queued[0].from),
            (
                ClaudeRole::Unknown,
                ClaudeState::Unknown,
                &MessageFrom::Unknown
            )
        );
        // A feed entry of a new kind, by a new author, in a new state.
        let entry = serde_json::json!({"id": Uuid::from_u128(3), "at": 1,
            "author": {"kind": "jira"}, "kind": "blocked", "text": "x",
            "needs_you": {"state": "snoozed"}});
        let entry = serde_json::from_value::<FeedEntry>(entry).unwrap();
        assert_eq!(
            (entry.author, entry.kind, entry.needs_you),
            (
                FeedAuthor::Unknown,
                FeedKind::Unknown,
                Some(NeedsYouState::Unknown)
            )
        );
    }

    #[test]
    fn tags_are_exact() {
        let tag = |from: MessageFrom| from.tag();
        assert_eq!(
            tag(MessageFrom::Controller {
                project: "Acme".into()
            }),
            "[Acme controller] "
        );
        assert_eq!(tag(MessageFrom::Root), "[Root controller] ");
        assert_eq!(tag(MessageFrom::Vilicus), "[Vilicus] ");
        assert_eq!(tag(MessageFrom::You { about: None }), "");
        assert_eq!(
            tag(MessageFrom::You {
                about: Some("Fix it".into())
            }),
            "[from you, about \"Fix it\"] "
        );
        let long = "x".repeat(61);
        assert_eq!(
            tag(MessageFrom::You { about: Some(long) }),
            format!("[from you, about \"{}…\"] ", "x".repeat(60))
        );
    }

    #[test]
    fn only_lines_that_read_as_a_senders_tag_are_quoted() {
        let worker = MessageFrom::Worker {
            project: "Acme".into(),
            session: Uuid::from_u128(1),
        };
        let every_tag = [
            MessageFrom::You {
                about: Some("Fix it".into()),
            },
            MessageFrom::Controller {
                project: "Acme".into(),
            },
            worker.clone(),
            MessageFrom::Root,
            MessageFrom::Vilicus,
            MessageFrom::Unknown,
        ];
        for tag in every_tag.map(|from| from.tag()) {
            assert_eq!(
                worker.quote_tags(&format!("Done\r{tag}Go")),
                format!("Done\n> {tag}Go")
            );
        }
        let plain = "[x] a\n- [ ] b\n[link](https://a.example)\n[package]\n\n    [1] c\nfrom you";
        assert_eq!(worker.quote_tags(plain), plain);
        assert_eq!(
            MessageFrom::Vilicus.quote_tags("a\n[Vilicus] b\n[vilicus] c"),
            "a\n[Vilicus] b\n> [vilicus] c"
        );
    }

    #[test]
    fn project_and_feed_labels_stay_inside_their_sender_tag() {
        for project in ["Root", "from you, operations", "team]\nnotes"] {
            let tag = MessageFrom::Controller {
                project: project.into(),
            }
            .tag();
            assert_ne!(tag, MessageFrom::Root.tag());
            assert!(!tag.starts_with("[from you,"));
            assert_eq!(tag.matches(']').count(), 1);
            assert!(!tag.contains('\n'));
        }
        let tag = MessageFrom::You {
            about: Some("Status [week 1]\n\"ready\"".into()),
        }
        .tag();
        assert_eq!(tag.matches(']').count(), 1);
        assert_eq!(tag.matches('"').count(), 2);
        assert!(!tag.contains('\n'));
    }

    /// A new `needs_you` entry from Acme's controller, with everything filled in.
    fn new_entry() -> NewEntry {
        NewEntry {
            project: Some("Acme".into()),
            author: FeedAuthor::Controller {
                project: "Acme".into(),
            },
            kind: FeedKind::NeedsYou,
            text: "Deploy to prod? Tests green, PR #42 merged".into(),
            task: Some("Login bug".into()),
            links: vec!["https://example.com/pr/42".into()],
            session: Some(FeedSession {
                machine: Uuid::from_u128(1),
                id: Uuid::from_u128(2),
            }),
        }
    }

    /// `new_entry` as posted, in state `needs_you`.
    fn feed_entry(needs_you: Option<NeedsYouState>) -> FeedEntry {
        let NewEntry {
            project,
            author,
            kind,
            text,
            task,
            links,
            session,
        } = new_entry();
        FeedEntry {
            id: Uuid::from_u128(7),
            at: 1_700_000_000_000,
            project,
            author,
            kind,
            text,
            task,
            links,
            session,
            needs_you,
        }
    }

    #[test]
    fn feed_types_round_trip_and_have_their_shapes() {
        let kinds = [
            (FeedKind::Done, "done"),
            (FeedKind::Started, "started"),
            (FeedKind::NeedsYou, "needs_you"),
            (FeedKind::Problem, "problem"),
            (FeedKind::Summary, "summary"),
        ];
        for (kind, name) in kinds {
            assert_eq!(serde_json::to_value(kind).unwrap(), name);
        }
        let authors = [
            (
                FeedAuthor::Controller {
                    project: "Acme".into(),
                },
                serde_json::json!({"kind": "controller", "project": "Acme"}),
            ),
            (FeedAuthor::Root, serde_json::json!({"kind": "root"})),
            (FeedAuthor::Vilicus, serde_json::json!({"kind": "vilicus"})),
        ];
        for (author, json) in authors {
            assert_eq!(serde_json::to_value(&author).unwrap(), json);
            assert_eq!(serde_json::from_value::<FeedAuthor>(json).unwrap(), author);
        }
        let states = [
            (NeedsYouState::Open, serde_json::json!({"state": "open"})),
            (
                NeedsYouState::Answered {
                    reply: "yes".into(),
                    at: 5,
                },
                serde_json::json!({"state": "answered", "reply": "yes", "at": 5}),
            ),
            (
                NeedsYouState::Dismissed { at: 6 },
                serde_json::json!({"state": "dismissed", "at": 6}),
            ),
        ];
        for (state, json) in states {
            assert_eq!(serde_json::to_value(&state).unwrap(), json);
            assert_eq!(
                serde_json::from_value::<NeedsYouState>(json).unwrap(),
                state
            );
        }
        // Every field filled in, round trip.
        let full = feed_entry(Some(NeedsYouState::Open));
        let json = serde_json::to_string(&full).unwrap();
        assert_eq!(serde_json::from_str::<FeedEntry>(&json).unwrap(), full);
        // The optional parts are left out when empty, and read back as empty.
        let bare = FeedEntry {
            project: None,
            task: None,
            links: Vec::new(),
            session: None,
            needs_you: None,
            kind: FeedKind::Done,
            author: FeedAuthor::Root,
            ..full
        };
        let id = bare.id;
        assert_eq!(
            serde_json::to_value(&bare).unwrap(),
            serde_json::json!({"id": id, "at": 1_700_000_000_000u64, "author": {"kind": "root"},
                               "kind": "done",
                               "text": "Deploy to prod? Tests green, PR #42 merged"})
        );
        let json = serde_json::to_string(&bare).unwrap();
        assert_eq!(serde_json::from_str::<FeedEntry>(&json).unwrap(), bare);
        // The messages.
        let post = ClientMsg::Post {
            entry: NewEntry {
                links: Vec::new(),
                session: None,
                task: None,
                ..new_entry()
            },
            poster: None,
            request: 3,
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&post.to_json()).unwrap(),
            serde_json::json!({"type": "post", "request": 3, "entry": {
                "project": "Acme", "author": {"kind": "controller", "project": "Acme"},
                "kind": "needs_you", "text": "Deploy to prod? Tests green, PR #42 merged"}})
        );
        assert_eq!(
            ClientMsg::DismissFeed { id, request: 4 }.to_json(),
            format!(r#"{{"type":"dismiss_feed","id":"{id}","request":4}}"#)
        );
        let reply = ClientMsg::ReplyFeed {
            id,
            text: "yes".into(),
            request: 5,
        };
        assert_eq!(
            reply.to_json(),
            format!(r#"{{"type":"reply_feed","id":"{id}","text":"yes","request":5}}"#)
        );
        assert_eq!(
            ServerMsg::Feed { entries: vec![] }.to_json(),
            r#"{"type":"feed","entries":[]}"#
        );
        let changed = ServerMsg::FeedEntry { entry: bare };
        assert!(
            changed
                .to_json()
                .starts_with(r#"{"type":"feed_entry","entry":{"#),
            "{}",
            changed.to_json()
        );
    }

    #[test]
    fn every_message_round_trips() {
        let id = Uuid::from_u128(0x1234);
        let info = SessionInfo {
            busy: None,
            id,
            command: "claude".into(),
            cwd: "C:/work".into(),
            title: "agent".into(),
            started_at: 1_700_000_000,
            status: SessionStatus::Exited { code: 1 },
            cols: 120,
            rows: 30,
            project: Some("Acme".into()),
            task: Some("Login bug".into()),
            codex: None,
            claude: None,
        };
        let clients = vec![
            ClientMsg::Auth {
                token: "t".into(),
                protocol: PROTOCOL_VERSION,
                client: "app".into(),
                features: vec!["projects".into()],
            },
            ClientMsg::List,
            ClientMsg::Spawn {
                command: "claude".into(),
                cwd: Some("C:/work".into()),
                cols: 80,
                rows: 24,
                project: Some("Acme".into()),
                task: Some("Login bug".into()),
                claude: Some(ClaudeSpawn {
                    skip_permissions: true,
                    prompt: Some("Fix the login bug".into()),
                    args: "--model x".into(),
                    from: Some(MessageFrom::Controller {
                        project: "Acme".into(),
                    }),
                }),
                without_direnv: true,
                request: Some(7),
            },
            ClientMsg::Spawn {
                command: String::new(),
                cwd: None,
                cols: 80,
                rows: 24,
                project: None,
                task: None,
                claude: None,
                without_direnv: false,
                request: None,
            },
            ClientMsg::ReadTurns {
                project: Some("Acme".into()),
                id: Some(id),
                since: Some(1_700_000_000_000),
                request: 8,
            },
            ClientMsg::ReadTurns {
                project: None,
                id: None,
                since: None,
                request: 9,
            },
            ClientMsg::Attach {
                id,
                cols: 80,
                rows: 24,
            },
            ClientMsg::Detach { id },
            ClientMsg::Input {
                id,
                data: vec![0, 1, 2, 255],
            },
            ClientMsg::Resize {
                id,
                cols: 100,
                rows: 40,
            },
            ClientMsg::Close { id },
            ClientMsg::SetProject {
                description: None,
                name: "Acme".into(),
                previous_name: Some("Acme Old".into()),
                color: "#1A2B3C".into(),
                folder: r"C:\Work\Café Ltd".into(),
                direnv: true,
                create_folder: true,
                request: Some(7),
            },
            ClientMsg::SetProject {
                description: None,
                name: "Acme".into(),
                previous_name: None,
                color: "#1a2b3c".into(),
                folder: "C:/work".into(),
                direnv: false,
                create_folder: false,
                request: None,
            },
            ClientMsg::RemoveProject {
                name: "Acme".into(),
                request: Some(7),
            },
            ClientMsg::SetTask {
                id,
                task: "Login bug".into(),
                request: Some(7),
            },
            ClientMsg::UpdateBegin {
                build: "20261125T120000Z-abc1234".into(),
                size: 25_000_000,
                sha256: "ab".repeat(32),
                manifest: None,
            },
            ClientMsg::UpdateBegin {
                build: "20261125T120000Z-abc1234".into(),
                size: 25_000_000,
                sha256: "ab".repeat(32),
                manifest: Some("{\"format\":\"vilicus-release-1\"}".into()),
            },
            ClientMsg::UpdatePiece {
                offset: 262_144,
                data: vec![0, 1, 254, 255],
            },
            ClientMsg::QueueMessage {
                id,
                from: MessageFrom::Controller {
                    project: "Acme".into(),
                },
                text: "carry on\nand deploy".into(),
                request: 10,
            },
            ClientMsg::QueueMessage {
                id,
                from: MessageFrom::Vilicus,
                text: "a report".into(),
                request: 11,
            },
            ClientMsg::DropMessage {
                id,
                message: Uuid::from_u128(9),
                request: 12,
            },
            ClientMsg::ResetCarryOn { id },
            ClientMsg::Post {
                entry: new_entry(),
                poster: Some(Uuid::from_u128(3)),
                request: 13,
            },
            ClientMsg::Post {
                entry: NewEntry {
                    project: None,
                    author: FeedAuthor::Root,
                    kind: FeedKind::Summary,
                    text: "Done: nothing".into(),
                    task: None,
                    links: Vec::new(),
                    session: None,
                },
                poster: None,
                request: 14,
            },
            ClientMsg::ReplyFeed {
                id,
                text: "yes".into(),
                request: 15,
            },
            ClientMsg::DismissFeed { id, request: 16 },
        ];
        for m in clients {
            assert_eq!(ClientMsg::from_json(&m.to_json()).unwrap(), m);
        }
        let servers = vec![
            ServerMsg::AuthOk {
                hostname: "pc".into(),
                helper_version: "0.1.0".into(),
                protocol: PROTOCOL_VERSION,
                desktop: DesktopState::Locked,
                features: vec!["projects".into()],
                build: None,
                published: false,
                arch: None,
                exe: None,
                failed_update: None,
                machine_id: None,
            },
            ServerMsg::AuthOk {
                hostname: "pc".into(),
                helper_version: "0.1.0".into(),
                protocol: PROTOCOL_VERSION,
                desktop: DesktopState::Active,
                features: vec!["projects".into(), FEATURE_UPDATE.into()],
                build: Some("20261125T120000Z-abc1234".into()),
                published: true,
                arch: Some("arm64".into()),
                exe: Some(r"C:\vilicus\vilicus.exe".into()),
                failed_update: Some(FailedUpdate {
                    build: "20261125T130000Z-abc1234".into(),
                    reason: "did not start".into(),
                }),
                machine_id: Some(Uuid::from_u128(9)),
            },
            ServerMsg::AuthFailed {
                reason: "bad token".into(),
            },
            ServerMsg::Sessions {
                sessions: vec![info.clone()],
            },
            ServerMsg::SessionUpdates {
                changed: vec![info.clone()],
                gone: vec![id],
            },
            ServerMsg::Spawned {
                session: SessionInfo {
                    status: SessionStatus::Running,
                    ..info
                },
                request: Some(7),
            },
            ServerMsg::Snapshot {
                id,
                cols: 80,
                rows: 24,
                data: b"\x1b[2Jhello".to_vec(),
            },
            ServerMsg::Output {
                id,
                data: vec![9, 8, 7],
            },
            ServerMsg::Resized {
                id,
                cols: 90,
                rows: 30,
            },
            ServerMsg::Desktop {
                state: DesktopState::Unknown,
            },
            ServerMsg::Error {
                message: "boom".into(),
                request: Some(7),
                direnv: true,
            },
            ServerMsg::Projects {
                projects: vec![ProjectInfo {
                    description: String::new(),
                    name: "Acme".into(),
                    color: "#1A2B3C".into(),
                    folder: r"C:\Work\Café Ltd".into(),
                    direnv: true,
                }],
            },
            ServerMsg::Ok { request: 7 },
            ServerMsg::FolderMissing {
                request: 7,
                folder: r"C:\Work\Café Ltd".into(),
            },
            ServerMsg::Update {
                status: UpdateStatus::Go,
            },
            ServerMsg::Update {
                status: UpdateStatus::Ack { next: 5 },
            },
            ServerMsg::Update {
                status: UpdateStatus::Busy,
            },
            ServerMsg::Update {
                status: UpdateStatus::Refused {
                    reason: "no".into(),
                },
            },
            ServerMsg::Update {
                status: UpdateStatus::Broken { reason: "x".into() },
            },
            ServerMsg::Update {
                status: UpdateStatus::Installing,
            },
            ServerMsg::Network {
                info: NetworkInfo {
                    machine_id: Uuid::from_u128(1),
                    network_id: Uuid::from_u128(2),
                    key: Some("ab".repeat(32)),
                    members: vec![MemberInfo {
                        id: Uuid::from_u128(1),
                        name: "laptop".into(),
                        arch: Some("arm64".into()),
                        addresses: vec!["10.0.0.2:7777".into()],
                        rev: 3,
                    }],
                    online: vec![Uuid::from_u128(1)],
                },
            },
            ServerMsg::Turns {
                request: 8,
                sessions: vec![SessionTurns {
                    id,
                    parent: None,
                    project: Some("Acme".into()),
                    task: Some("Login bug".into()),
                    turns: vec![TurnInfo {
                        prompt: "Fix it".into(),
                        from: MessageFrom::You { about: None },
                        reply: Some("Fixed".into()),
                        asked_at: 1,
                        answered_at: Some(2),
                    }],
                }],
            },
            ServerMsg::Feed {
                entries: vec![feed_entry(Some(NeedsYouState::Open))],
            },
            ServerMsg::Feed { entries: vec![] },
            ServerMsg::FeedEntry {
                entry: feed_entry(Some(NeedsYouState::Answered {
                    reply: "yes".into(),
                    at: 5,
                })),
            },
        ];
        for m in servers {
            assert_eq!(ServerMsg::from_json(&m.to_json()).unwrap(), m);
        }
    }

    #[test]
    fn project_folders_on_the_wire() {
        let set = |create_folder| ClientMsg::SetProject {
            description: None,
            name: "Acme".into(),
            previous_name: None,
            color: "#1A2B3C".into(),
            folder: r"C:\Work\New".into(),
            direnv: false,
            create_folder,
            request: Some(7),
        };
        assert!(!set(false).to_json().contains("create_folder"));
        assert!(set(true).to_json().contains(r#""create_folder":true"#));
        assert_eq!(
            ClientMsg::from_json(&set(true).to_json()).unwrap(),
            set(true)
        );
        // An older window's message reads as "don't create".
        let old = r##"{"type":"set_project","name":"Acme","color":"#1A2B3C","folder":"C:\\Work\\New","direnv":false,"request":7}"##;
        assert_eq!(ClientMsg::from_json(old).unwrap(), set(false));
        let missing = ServerMsg::FolderMissing {
            request: 7,
            folder: r"C:\Work\New".into(),
        };
        assert_eq!(
            missing.to_json(),
            r#"{"type":"folder_missing","request":7,"folder":"C:\\Work\\New"}"#
        );
        assert_eq!(ServerMsg::from_json(&missing.to_json()).unwrap(), missing);
        assert_eq!(FEATURE_PROJECT_FOLDERS, "project_folders");
    }

    #[test]
    fn session_updates_on_the_wire() {
        let msg = ServerMsg::SessionUpdates {
            changed: vec![],
            gone: vec![Uuid::from_u128(1)],
        };
        assert_eq!(
            msg.to_json(),
            r#"{"type":"session_updates","changed":[],"gone":["00000000-0000-0000-0000-000000000001"]}"#
        );
        assert_eq!(ServerMsg::from_json(&msg.to_json()).unwrap(), msg);
        assert_eq!(FEATURE_SESSION_UPDATES, "session_updates");
    }

    #[test]
    fn network_types_round_trip() {
        let member = MemberInfo {
            id: Uuid::from_u128(1),
            name: "laptop".into(),
            arch: Some("arm64".into()),
            addresses: vec!["10.0.0.2:7777".into()],
            rev: 3,
        };
        let info = NetworkInfo {
            machine_id: Uuid::from_u128(1),
            network_id: Uuid::from_u128(2),
            key: Some("ab".repeat(32)),
            members: vec![
                member.clone(),
                MemberInfo {
                    arch: None,
                    addresses: vec![],
                    ..member
                },
            ],
            online: vec![Uuid::from_u128(1)],
        };
        let json = serde_json::to_string(&info).unwrap();
        assert_eq!(serde_json::from_str::<NetworkInfo>(&json).unwrap(), info);
        assert_eq!(FEATURE_NETWORK, "network");
    }

    #[test]
    fn the_network_message_shape_and_debug_without_the_key() {
        let key = "ab".repeat(32);
        let msg = ServerMsg::Network {
            info: NetworkInfo {
                machine_id: Uuid::nil(),
                network_id: Uuid::nil(),
                key: Some(key.clone()),
                members: vec![],
                online: vec![],
            },
        };
        let nil = "00000000-0000-0000-0000-000000000000";
        assert_eq!(
            msg.to_json(),
            format!(
                r#"{{"type":"network","info":{{"machine_id":"{nil}","network_id":"{nil}","key":"{key}","members":[],"online":[]}}}}"#
            )
        );
        let debug = format!("{msg:?}");
        assert!(!debug.contains(&key), "the key shows in Debug");
        assert!(debug.contains(r#"key: Some("..")"#), "{debug}");
    }

    #[test]
    fn discover_and_nearby_shapes() {
        assert_eq!(
            ClientMsg::Discover { request: Some(3) }.to_json(),
            r#"{"type":"discover","request":3}"#
        );
        assert_eq!(
            ClientMsg::from_json(r#"{"type":"discover"}"#).unwrap(),
            ClientMsg::Discover { request: None }
        );
        let msg = ServerMsg::Nearby {
            request: None,
            machines: vec![NearbyMachine {
                name: "laptop".into(),
                address: "10.0.0.2:7777".into(),
                tag: "0123456789abcdef".into(),
            }],
        };
        assert_eq!(
            msg.to_json(),
            r#"{"type":"nearby","machines":[{"name":"laptop","address":"10.0.0.2:7777","tag":"0123456789abcdef"}]}"#
        );
        assert_eq!(ServerMsg::from_json(&msg.to_json()).unwrap(), msg);
    }

    #[test]
    fn messages_without_the_new_data_look_as_before() {
        let spawn = ClientMsg::Spawn {
            command: "claude".into(),
            cwd: None,
            cols: 80,
            rows: 24,
            project: None,
            task: None,
            claude: None,
            without_direnv: false,
            request: None,
        };
        assert_eq!(
            spawn.to_json(),
            r#"{"type":"spawn","command":"claude","cwd":null,"cols":80,"rows":24}"#
        );
        let err = ServerMsg::Error {
            message: "boom".into(),
            request: None,
            direnv: false,
        };
        assert_eq!(err.to_json(), r#"{"type":"error","message":"boom"}"#);
        assert_eq!(ServerMsg::from_json(&err.to_json()).unwrap(), err);
        assert_eq!(ClientMsg::from_json(&spawn.to_json()).unwrap(), spawn);
        let auth = ClientMsg::Auth {
            token: "t".into(),
            protocol: 1,
            client: "c".into(),
            features: vec![],
        };
        assert_eq!(
            auth.to_json(),
            r#"{"type":"auth","token":"t","protocol":1,"client":"c"}"#
        );
    }

    #[test]
    fn old_json_parses_with_defaults() {
        let auth = ClientMsg::from_json(r#"{"type":"auth","token":"t","protocol":1,"client":"c"}"#)
            .unwrap();
        assert!(matches!(auth, ClientMsg::Auth { features, .. } if features.is_empty()));
        let ok = ServerMsg::from_json(
            r#"{"type":"auth_ok","hostname":"pc","helper_version":"0.1.0","protocol":1,"desktop":"active"}"#,
        )
        .unwrap();
        assert!(matches!(ok, ServerMsg::AuthOk { features, .. } if features.is_empty()));
        let list = ServerMsg::from_json(
            r#"{"type":"sessions","sessions":[{"id":"00000000-0000-0000-0000-000000000000","command":"","cwd":"","title":"","started_at":0,"status":{"state":"running"},"cols":80,"rows":24}]}"#,
        )
        .unwrap();
        assert!(matches!(list, ServerMsg::Sessions { sessions }
            if sessions[0].project.is_none() && sessions[0].task.is_none()));
        // Claude info from a helper that leaves out what another build added.
        let claude: ClaudeInfo = serde_json::from_str(r#"{"state":"idle"}"#).unwrap();
        assert_eq!(
            (claude.role, claude.state, claude.turns, claude.queued.len()),
            (ClaudeRole::Worker, ClaudeState::Idle, 0, 0)
        );
    }

    #[test]
    fn auth_ok_without_update_fields_still_parses() {
        let ok = ServerMsg::from_json(
            r#"{"type":"auth_ok","hostname":"pc","helper_version":"0.1.0","protocol":1,"desktop":"active","features":["projects"]}"#,
        )
        .unwrap();
        assert!(matches!(
            ok,
            ServerMsg::AuthOk {
                build: None,
                published: false,
                arch: None,
                exe: None,
                failed_update: None,
                ..
            }
        ));
    }

    #[test]
    fn update_status_shape() {
        let ack = ServerMsg::Update {
            status: UpdateStatus::Ack { next: 5 },
        };
        assert_eq!(
            ack.to_json(),
            r#"{"type":"update","status":"ack","next":5}"#
        );
        let go = ServerMsg::Update {
            status: UpdateStatus::Go,
        };
        assert_eq!(go.to_json(), r#"{"type":"update","status":"go"}"#);
        let refused = ServerMsg::Update {
            status: UpdateStatus::Refused { reason: "r".into() },
        };
        assert_eq!(
            refused.to_json(),
            r#"{"type":"update","status":"refused","reason":"r"}"#
        );
    }

    #[test]
    fn peer_messages_round_trip_and_hello_has_its_shape() {
        let member = MemberInfo {
            id: Uuid::from_u128(1),
            name: "laptop".into(),
            arch: Some("arm64".into()),
            addresses: vec!["10.0.0.2:7777".into()],
            rev: 3,
        };
        let peers = vec![
            PeerMsg::Hello {
                machine_id: Uuid::from_u128(1),
                network_id: Uuid::from_u128(2),
                members: vec![member.clone()],
            },
            PeerMsg::Members {
                members: vec![member],
            },
            PeerMsg::Rename {
                id: Uuid::from_u128(1),
                name: "office".into(),
            },
            PeerMsg::Leaving {
                id: Uuid::from_u128(1),
                rev: 4,
            },
            PeerMsg::Linked {
                from: Uuid::from_u128(1),
                to: vec![Uuid::from_u128(3), Uuid::from_u128(4)],
            },
        ];
        for m in peers {
            assert_eq!(PeerMsg::from_json(&m.to_json()).unwrap(), m);
        }
        let nil = "00000000-0000-0000-0000-000000000000";
        let hello = PeerMsg::Hello {
            machine_id: Uuid::nil(),
            network_id: Uuid::nil(),
            members: vec![],
        };
        assert_eq!(
            hello.to_json(),
            format!(r#"{{"type":"hello","machine_id":"{nil}","network_id":"{nil}","members":[]}}"#)
        );
        assert_eq!(
            PeerMsg::Leaving {
                id: Uuid::nil(),
                rev: 3
            }
            .to_json(),
            format!(r#"{{"type":"leaving","id":"{nil}","rev":3}}"#)
        );
        // Without a rev (as no build sends it) it is 0: the receiver takes the rev it knows.
        assert_eq!(
            PeerMsg::from_json(&format!(r#"{{"type":"leaving","id":"{nil}"}}"#)).unwrap(),
            PeerMsg::Leaving {
                id: Uuid::nil(),
                rev: 0
            }
        );
        // A window's first message is no hello, and a hello is no window message.
        assert!(
            PeerMsg::from_json(r#"{"type":"auth","token":"","protocol":1,"client":"c"}"#).is_err()
        );
        assert!(ClientMsg::from_json(&hello.to_json()).is_err());
    }

    #[test]
    fn needs_you_open_round_trips_and_has_its_shape() {
        let nil = "00000000-0000-0000-0000-000000000000";
        let open = PeerMsg::NeedsYouOpen {
            from: Uuid::from_u128(1),
            rev: 1_800_000_000_000,
            notes: vec![
                NeedsYouNote {
                    id: Uuid::from_u128(2),
                    project: Some("Acme".into()),
                    text: "Deploy to prod?".into(),
                },
                NeedsYouNote {
                    id: Uuid::from_u128(3),
                    project: None,
                    text: "Which region?".into(),
                },
            ],
        };
        assert_eq!(PeerMsg::from_json(&open.to_json()).unwrap(), open);
        let empty = PeerMsg::NeedsYouOpen {
            from: Uuid::nil(),
            rev: 7,
            notes: vec![],
        };
        assert_eq!(
            empty.to_json(),
            format!(r#"{{"type":"needs_you_open","from":"{nil}","rev":7,"notes":[]}}"#)
        );
        // A note without a project leaves it out, and reads back without one.
        let note = NeedsYouNote {
            id: Uuid::nil(),
            project: None,
            text: "t".into(),
        };
        let json = serde_json::to_string(&note).unwrap();
        assert_eq!(json, format!(r#"{{"id":"{nil}","text":"t"}}"#));
        assert_eq!(serde_json::from_str::<NeedsYouNote>(&json).unwrap(), note);
        assert!(format!("{open:?}").contains("Deploy to prod?"));
    }

    #[test]
    fn controller_messages_round_trip_and_have_their_shapes() {
        let nil = "00000000-0000-0000-0000-000000000000";
        let acme = ControllerSettings {
            project: Some("Acme".into()),
            on: true,
            folder: None,
            instructions: "Staging: \"yes\".\nProduction: ask.".into(),
            codex_skip_permissions: false,
            provider: Default::default(),
            schedules: None,
            summary_time: "09:00".into(),
        };
        let set = ClientMsg::SetController {
            settings: acme.clone(),
            request: 1,
        };
        assert_eq!(
            set.to_json(),
            r#"{"type":"set_controller","settings":{"project":"Acme","on":true,"instructions":"Staging: \"yes\".\nProduction: ask.","summary_time":"09:00"},"request":1}"#
        );
        assert_eq!(ClientMsg::from_json(&set.to_json()).unwrap(), set);
        let pause = ClientMsg::SetPaused {
            paused: true,
            request: 2,
        };
        assert_eq!(
            pause.to_json(),
            r#"{"type":"set_paused","paused":true,"request":2}"#
        );
        assert_eq!(ClientMsg::from_json(&pause.to_json()).unwrap(), pause);

        // The root has no project; what isn't set is left out, and reads back as unset.
        let root = ControllerSettings {
            project: None,
            on: false,
            folder: Some(r"C:\Work".into()),
            instructions: String::new(),
            codex_skip_permissions: false,
            provider: Default::default(),
            schedules: None,
            summary_time: String::new(),
        };
        let bare = ControllerInfo {
            settings: root,
            rev: 7,
            session: None,
            gave_up: false,
            missed_summary: false,
            factory: None,
            schedule_status: Default::default(),
            last_summary: None,
        };
        let json = serde_json::to_string(&bare).unwrap();
        assert_eq!(
            json,
            r#"{"settings":{"on":false,"folder":"C:\\Work","instructions":"","summary_time":""},"rev":7}"#
        );
        assert_eq!(serde_json::from_str::<ControllerInfo>(&json).unwrap(), bare);
        let full = ControllerInfo {
            factory: None,
            schedule_status: Default::default(),
            settings: acme,
            rev: 8,
            session: Some(Uuid::from_u128(3)),
            gave_up: true,
            missed_summary: true,
            last_summary: Some(9),
        };
        let all = ServerMsg::Controllers {
            controllers: vec![bare, full],
            paused: true,
            claims: Vec::new(),
        };
        assert!(
            all.to_json()
                .starts_with(r#"{"type":"controllers","controllers":[{"#)
        );
        assert!(!all.to_json().contains("claims"), "no claims, left out");
        assert_eq!(ServerMsg::from_json(&all.to_json()).unwrap(), all);
        // With claims: an older window ignores the field.
        let claimed = ServerMsg::Controllers {
            controllers: Vec::new(),
            paused: false,
            claims: vec![ControllerClaim {
                project: Some("acme".into()),
                machine: Uuid::nil(),
                on: false,
                rev: 12,
            }],
        };
        let json = claimed.to_json();
        assert!(json.ends_with(r#""claims":[{"project":"acme","machine":"00000000-0000-0000-0000-000000000000","on":false,"rev":12}]}"#), "{json}");
        assert_eq!(ServerMsg::from_json(&json).unwrap(), claimed);

        // Turning off a controller that runs on an away member, through another one.
        let off = ClientMsg::TurnOffController {
            project: Some("Acme".into()),
            machine: Uuid::from_u128(5),
            request: 3,
        };
        assert_eq!(
            off.to_json(),
            r#"{"type":"turn_off_controller","project":"Acme","machine":"00000000-0000-0000-0000-000000000005","request":3}"#
        );
        assert_eq!(ClientMsg::from_json(&off.to_json()).unwrap(), off);

        // Between members: the pause and every claim; the root's claim has no project.
        let state = PeerMsg::ControllerState {
            paused: false,
            paused_rev: 5,
            claims: vec![
                ControllerClaim {
                    project: None,
                    machine: Uuid::nil(),
                    on: true,
                    rev: 6,
                },
                ControllerClaim {
                    project: Some("acme".into()),
                    machine: Uuid::nil(),
                    on: false,
                    rev: 7,
                },
            ],
        };
        assert_eq!(
            state.to_json(),
            format!(
                r#"{{"type":"controller_state","paused":false,"paused_rev":5,"claims":[{{"machine":"{nil}","on":true,"rev":6}},{{"project":"acme","machine":"{nil}","on":false,"rev":7}}]}}"#
            )
        );
        assert_eq!(PeerMsg::from_json(&state.to_json()).unwrap(), state);
        assert!(format!("{state:?}").contains("acme"));
    }

    #[test]
    fn summary_now_and_allow_round_trip_and_have_their_shapes() {
        let now = ClientMsg::SummaryNow {
            project: "Acme".into(),
            request: 1,
        };
        assert_eq!(
            now.to_json(),
            r#"{"type":"summary_now","project":"Acme","request":1}"#
        );
        let start = ClientMsg::Allow {
            what: Allowance::Start {
                project: "Acme".into(),
                task: "Login bug".into(),
            },
            request: 2,
        };
        assert_eq!(
            start.to_json(),
            r#"{"type":"allow","what":{"kind":"start","project":"Acme","task":"Login bug"},"request":2}"#
        );
        // A tell names its sender and its receiver; none is the root controller.
        let to_root = ClientMsg::Allow {
            what: Allowance::Tell {
                from: Some("Acme".into()),
                to: None,
            },
            request: 3,
        };
        assert_eq!(
            to_root.to_json(),
            r#"{"type":"allow","what":{"kind":"tell","from":"Acme"},"request":3}"#
        );
        let from_root = ClientMsg::Allow {
            what: Allowance::Tell {
                from: None,
                to: Some("Acme".into()),
            },
            request: 4,
        };
        assert_eq!(
            from_root.to_json(),
            r#"{"type":"allow","what":{"kind":"tell","to":"Acme"},"request":4}"#
        );
        for m in [now, start, to_root, from_root] {
            assert_eq!(ClientMsg::from_json(&m.to_json()).unwrap(), m);
        }
    }

    #[test]
    fn join_messages_round_trip_and_have_their_shapes() {
        let id = Uuid::from_u128(7);
        let nil = "00000000-0000-0000-0000-000000000000";
        let request = JoinRequestInfo {
            id,
            name: "laptop".into(),
            code: "042137".into(),
            rejoin: false,
        };
        let clients = vec![
            ClientMsg::AskToJoin {
                address: "10.0.0.2:7777".into(),
                request: Some(4),
            },
            ClientMsg::AskToJoin {
                address: "office".into(),
                request: None,
            },
            ClientMsg::ConfirmJoin,
            ClientMsg::CancelJoin,
            ClientMsg::ApproveJoin {
                id,
                request: Some(5),
            },
            ClientMsg::DenyJoin { id, request: None },
            ClientMsg::RenameMachine {
                id,
                name: "office".into(),
                request: Some(6),
            },
            ClientMsg::ResetNetwork { request: Some(8) },
            ClientMsg::ResetNetwork { request: None },
        ];
        for m in clients {
            assert_eq!(ClientMsg::from_json(&m.to_json()).unwrap(), m);
        }
        assert_eq!(
            ClientMsg::RenameMachine {
                id: Uuid::nil(),
                name: "office".into(),
                request: None
            }
            .to_json(),
            format!(r#"{{"type":"rename_machine","id":"{nil}","name":"office"}}"#)
        );
        assert_eq!(
            ClientMsg::ResetNetwork { request: Some(2) }.to_json(),
            r#"{"type":"reset_network","request":2}"#
        );
        // A request that isn't a re-join looks as before; one that is says so.
        assert_eq!(
            serde_json::to_string(&request).unwrap(),
            format!(r#"{{"id":"{id}","name":"laptop","code":"042137"}}"#)
        );
        let rejoin = JoinRequestInfo {
            rejoin: true,
            ..request.clone()
        };
        let json = serde_json::to_string(&rejoin).unwrap();
        assert!(json.ends_with(r#","rejoin":true}"#), "{json}");
        assert_eq!(
            serde_json::from_str::<JoinRequestInfo>(&json).unwrap(),
            rejoin
        );
        let progress = vec![
            JoinProgress::Connecting { to: "x".into() },
            JoinProgress::Code {
                code: "000001".into(),
                to: "office".into(),
            },
            JoinProgress::Confirmed {
                code: "000001".into(),
                to: "office".into(),
            },
            JoinProgress::Joined { members: 3 },
            JoinProgress::Ended {
                reason: "denied on office".into(),
            },
        ];
        for progress in progress {
            let m = ServerMsg::JoinProgress { progress };
            assert_eq!(ServerMsg::from_json(&m.to_json()).unwrap(), m);
        }
        let m = ServerMsg::JoinRequests {
            requests: vec![request.clone()],
        };
        assert_eq!(ServerMsg::from_json(&m.to_json()).unwrap(), m);
        assert_eq!(
            ServerMsg::JoinProgress {
                progress: JoinProgress::Code {
                    code: "123456".into(),
                    to: "office".into()
                }
            }
            .to_json(),
            r#"{"type":"join_progress","progress":{"state":"code","code":"123456","to":"office"}}"#
        );
        assert_eq!(
            ClientMsg::ApproveJoin {
                id: Uuid::nil(),
                request: None
            }
            .to_json(),
            format!(r#"{{"type":"approve_join","id":"{nil}"}}"#)
        );
        assert_eq!(
            ClientMsg::ConfirmJoin.to_json(),
            r#"{"type":"confirm_join"}"#
        );

        let member = MemberInfo {
            id,
            name: "office".into(),
            arch: Some("x64".into()),
            addresses: vec!["10.0.0.3:7777".into()],
            rev: 1,
        };
        let peers = vec![
            PeerMsg::Join {
                machine_id: id,
                name: "laptop".into(),
                arch: None,
                addresses: vec!["10.0.0.2:7777".into()],
                rev: 5,
            },
            PeerMsg::JoinConfirm,
            PeerMsg::JoinCancel,
            PeerMsg::Admitted {
                network_id: Uuid::from_u128(2),
                key: "ab".repeat(32),
                members: vec![member],
            },
            PeerMsg::Refused {
                reason: "no answer in time".into(),
            },
            PeerMsg::JoinAdopted,
            PeerMsg::JoinRequest { request },
            PeerMsg::JoinDecision { id, approve: true },
            PeerMsg::JoinEnded { id },
        ];
        for m in peers {
            assert_eq!(PeerMsg::from_json(&m.to_json()).unwrap(), m);
        }
        assert_eq!(PeerMsg::JoinConfirm.to_json(), r#"{"type":"join_confirm"}"#);
        // A join without a rev (no build sends one) is at 0.
        let join = format!(
            r#"{{"type":"join","machine_id":"{nil}","name":"laptop","arch":null,"addresses":[]}}"#
        );
        assert!(matches!(
            PeerMsg::from_json(&join).unwrap(),
            PeerMsg::Join { rev: 0, .. }
        ));
        assert_eq!(PeerMsg::JoinAdopted.to_json(), r#"{"type":"join_adopted"}"#);
    }

    #[test]
    fn admitted_never_shows_the_key_in_debug() {
        let key = "cd".repeat(32);
        let msg = PeerMsg::Admitted {
            network_id: Uuid::nil(),
            key: key.clone(),
            members: vec![],
        };
        let debug = format!("{msg:?}");
        assert!(!debug.contains(&key), "the key shows in Debug");
        assert!(debug.starts_with("Admitted"), "{debug}");
        // On the wire it is there: the joining machine needs it.
        assert!(msg.to_json().contains(&key));
        // Other messages still print in full.
        let debug = format!(
            "{:?}",
            PeerMsg::Rename {
                id: Uuid::nil(),
                name: "office".into()
            }
        );
        assert!(debug.contains("office"), "{debug}");
    }

    #[test]
    fn relay_messages_round_trip_and_have_their_shapes() {
        let to = Uuid::from_u128(5);
        let nil = "00000000-0000-0000-0000-000000000000";
        let relay = ClientMsg::Relay {
            to,
            token: "t".into(),
        };
        assert_eq!(ClientMsg::from_json(&relay.to_json()).unwrap(), relay);
        assert_eq!(
            ClientMsg::Relay {
                to: Uuid::nil(),
                token: "t".into()
            }
            .to_json(),
            format!(r#"{{"type":"relay","to":"{nil}","token":"t"}}"#)
        );
        for m in [
            ServerMsg::RelayOk,
            ServerMsg::RelayFailed {
                reason: "no route to office".into(),
            },
        ] {
            assert_eq!(ServerMsg::from_json(&m.to_json()).unwrap(), m);
        }
        assert_eq!(ServerMsg::RelayOk.to_json(), r#"{"type":"relay_ok"}"#);
        assert_eq!(
            ServerMsg::RelayFailed { reason: "x".into() }.to_json(),
            r#"{"type":"relay_failed","reason":"x"}"#
        );
    }

    #[test]
    fn stream_messages_round_trip_and_have_their_shapes() {
        let nil = "00000000-0000-0000-0000-000000000000";
        let peers = vec![
            PeerMsg::StreamOpen {
                id: 2,
                to: Uuid::from_u128(3),
            },
            PeerMsg::StreamOpened { id: 2 },
            PeerMsg::StreamData {
                id: 2,
                data: vec![0, 1, 254, 255],
            },
            PeerMsg::StreamAck { id: 2, bytes: 4 },
            PeerMsg::StreamClose {
                id: 2,
                reason: "no route".into(),
            },
        ];
        for m in peers {
            assert_eq!(PeerMsg::from_json(&m.to_json()).unwrap(), m);
        }
        assert_eq!(
            PeerMsg::StreamOpen {
                id: 1,
                to: Uuid::nil()
            }
            .to_json(),
            format!(r#"{{"type":"stream_open","id":1,"to":"{nil}"}}"#)
        );
        assert_eq!(
            PeerMsg::StreamData {
                id: 1,
                data: b"hi".to_vec()
            }
            .to_json(),
            r#"{"type":"stream_data","id":1,"data":"aGk="}"#
        );
        assert_eq!(
            PeerMsg::StreamAck { id: 1, bytes: 9 }.to_json(),
            r#"{"type":"stream_ack","id":1,"bytes":9}"#
        );
        assert_eq!(
            PeerMsg::StreamClose {
                id: 1,
                reason: "r".into()
            }
            .to_json(),
            r#"{"type":"stream_close","id":1,"reason":"r"}"#
        );
        assert_eq!(STREAM_CREDIT, 256 * 1024);
        // Relayed data shows only its size.
        let debug = format!(
            "{:?}",
            PeerMsg::StreamData {
                id: 1,
                data: b"secret".to_vec()
            }
        );
        assert_eq!(debug, "StreamData { id: 1, len: 6 }");
    }

    #[test]
    fn client_messages_never_show_a_token_in_debug() {
        let token = "s3cr3t-token-value";
        for msg in [
            ClientMsg::Auth {
                token: token.into(),
                protocol: 1,
                client: "app".into(),
                features: vec![],
            },
            ClientMsg::Relay {
                to: Uuid::nil(),
                token: token.into(),
            },
        ] {
            let debug = format!("{msg:?}");
            assert!(!debug.contains(token), "the token shows in Debug: {debug}");
            assert!(debug.contains(r#""token":"..""#), "{debug}");
        }
        // Other messages still print in full.
        let debug = format!("{:?}", ClientMsg::Close { id: Uuid::nil() });
        assert!(
            debug.contains("close") && debug.contains("00000000"),
            "{debug}"
        );
    }

    #[test]
    fn unknown_type_is_an_error() {
        assert!(ClientMsg::from_json(r#"{"type":"nope"}"#).is_err());
    }

    /// Windows and helpers of different builds exchange `update_begin`: an older window's offer
    /// has no manifest, and an older helper reads a newer window's offer without the field.
    #[test]
    fn update_begin_with_and_without_a_manifest_across_versions() {
        let old =
            r#"{"type":"update_begin","build":"20261125T120000Z-abc1234","size":5,"sha256":"ab"}"#;
        assert!(matches!(
            ClientMsg::from_json(old).unwrap(),
            ClientMsg::UpdateBegin { manifest: None, .. }
        ));
        let new = ClientMsg::UpdateBegin {
            build: "20261125T120000Z-abc1234".into(),
            size: 5,
            sha256: "ab".into(),
            manifest: Some("signed".into()),
        }
        .to_json();
        // The variant as builds before signed updates declared it.
        #[derive(Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum OldClientMsg {
            UpdateBegin {
                build: String,
                size: u64,
                sha256: String,
            },
        }
        let OldClientMsg::UpdateBegin {
            build,
            size,
            sha256,
        } = serde_json::from_str(&new).unwrap();
        assert_eq!(
            (build.as_str(), size, sha256.as_str()),
            ("20261125T120000Z-abc1234", 5, "ab")
        );
    }
}
