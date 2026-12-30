//! Claude Code sessions as the background part knows them: a record per session, moved by the
//! events Claude Code's hooks report (`hook.rs`), and kept in a file so it survives a restart.
//!
//! The record is a pure state machine: `apply`, `tick` and `end` take the time as an argument
//! and return what the caller has to do (`Effect`). Nothing here types into a session or
//! talks to a window.
//!
//! [`Claude`] holds the hub's records, with the thread that serves the hook pipe; the hub
//! starts Claude sessions with Vilicus's hooks file ([`hooks_settings`]) on the command line
//! ([`claude_command`]).

use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::Mutex,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use vilicus_protocol::{
    AgentProvider, ClaudeInfo, ClaudeRole, ClaudeSpawn, ClaudeState, DeliveryInfo, DeliveryPhase,
    MessageFrom, QueuedInfo, SessionInfo, SessionTurns, TurnInfo, Uuid,
};

use crate::{
    config::write_atomic,
    direnv::EnvChanges,
    hook::{self, HookFrame},
    link::lock,
    log,
    projects::key,
};

/// A stored prompt keeps at most this many bytes.
const PROMPT_CAP: usize = 16 * 1024;
/// A stored reply keeps at most this many bytes.
const REPLY_CAP: usize = 64 * 1024;
/// Maximum characters in a worker's reply summary or a controller report's quote.
pub const REPORT_QUOTE_CHARS: usize = 300;
/// A queue preview is at most this many characters.
const PREVIEW_CHARS: usize = 80;
/// How many applied frame ids are remembered.
const APPLIED_MAX: usize = 32;
/// A message typed into a session is at most this many bytes of UTF-8, its tag not counted.
pub const MESSAGE_MAX: usize = 16 * 1024;
/// Why a message of the wrong size is refused.
pub const SIZE_REFUSED: &str = "A message must be 1 byte to 16 KiB";
/// A worker takes at most this many messages from its controller in a row.
const CARRY_ON_CAP: u32 = 5;
/// Why the next one is refused.
const CARRY_ON_REFUSED: &str =
    "This session took 5 messages from its controller in a row; post a needs you instead";
/// Why anything but the user's own is refused while controllers are paused.
const PAUSED: &str = "Controllers are paused";
/// Nothing is typed into a session until it has been idle this long. A `claude` that exits
/// right after its last Stop, with no SessionEnd, is seen ended first (its process watch), so
/// the shell never gets the message.
pub(crate) const SETTLE: Duration = Duration::from_millis(500);
/// The events Vilicus's hooks file registers.
const HOOK_EVENTS: [&str; 6] = [
    "SessionStart",
    "UserPromptSubmit",
    "PostToolBatch",
    "Stop",
    "Notification",
    "SessionEnd",
];
/// How often the records are checked for sessions stuck at start, and the spool for events.
const TICK: Duration = Duration::from_millis(250);

/// How the background part runs Claude Code sessions (`HubConfig.claude`).
#[derive(Debug, Clone)]
pub struct ClaudeConfig {
    /// Vilicus's folder for Claude sessions: the hooks file, the spool and the records.
    pub dir: PathBuf,
    /// The pipe `vilicus hook` hands events to.
    pub hooks_pipe: String,
    /// The hook Claude Code runs for each event (exec form: no shell), and its arguments.
    pub hook_exe: PathBuf,
    pub hook_args: Vec<String>,
    /// The `claude` program, as PowerShell finds it.
    pub claude_exe: String,
    /// Interactive Codex CLI as resolved on the target machine.
    pub codex_exe: String,
    /// Tests: what Claude sessions run instead of `claude` (their events then come from
    /// `Hub::test_hook_event`).
    #[doc(hidden)]
    pub command_override: Option<String>,
    /// Tests: the arguments the controllers' `claude` gets after Vilicus's own (the fake's
    /// flags); none in production.
    #[doc(hidden)]
    pub controller_args: String,
    /// A session still starting this long (no SessionStart) is stuck.
    pub stuck_after: Duration,
    /// A typed message counts as delivered when the next prompt arrives within this.
    pub confirm_within: Duration,
    /// Nothing is typed into a session this long after a window typed into it.
    pub hold_after_input: Duration,
    /// The pause between a pasted message and the Enter that submits it.
    pub paste_gap: Duration,
    /// How long turns are kept.
    pub keep: Duration,
}

impl ClaudeConfig {
    /// Claude sessions run `claude` with the hook `<exe> hook`, and the spec's times: stuck
    /// after 60 s, confirmed within 15 s, held 60 s after a window's input, 400 ms between
    /// paste and Enter, turns kept 30 days.
    pub fn new(dir: PathBuf, hooks_pipe: String, exe: PathBuf) -> ClaudeConfig {
        ClaudeConfig {
            dir,
            hooks_pipe,
            hook_exe: exe,
            hook_args: vec!["hook".into()],
            claude_exe: "claude".into(),
            codex_exe: "codex".into(),
            command_override: None,
            controller_args: String::new(),
            stuck_after: Duration::from_secs(60),
            confirm_within: Duration::from_secs(15),
            hold_after_input: Duration::from_secs(60),
            paste_gap: Duration::from_millis(400),
            keep: Duration::from_secs(30 * 24 * 3600),
        }
    }

    /// `<dir>\hooks.json`, which every Claude session gets with `--settings`.
    pub fn hooks_file(&self) -> PathBuf {
        self.dir.join("hooks.json")
    }

    pub fn diagnostics_dir(&self) -> PathBuf {
        self.dir.join("diagnostics")
    }

    /// `<dir>\spool`: hook events that found no background part, for the next one.
    pub fn spool_dir(&self) -> PathBuf {
        self.dir.join("spool")
    }

    /// `<dir>\sessions`: one record file per Claude session.
    fn records_dir(&self, provider: AgentProvider) -> PathBuf {
        self.dir.join(match provider {
            AgentProvider::Claude => "sessions",
            AgentProvider::Codex => "codex-sessions",
        })
    }
}

/// Vilicus's hooks file: one exec-form hook (`exe` with `args`, 5 s timeout) for each event
/// Vilicus follows, and nothing else. Claude Code adds them to the user's and the project's
/// own hooks.
pub fn hooks_settings(exe: &Path, args: &[String]) -> serde_json::Value {
    let hook = serde_json::json!([{"hooks": [{
        "type": "command",
        "command": exe.to_string_lossy(),
        "args": args,
        "timeout": 5,
    }]}]);
    let events: serde_json::Map<String, serde_json::Value> = HOOK_EVENTS
        .iter()
        .map(|event| ((*event).to_owned(), hook.clone()))
        .collect();
    serde_json::json!({ "hooks": events })
}

/// Writes `cfg`'s hooks file, unless it says that already.
fn write_hooks_file(cfg: &ClaudeConfig) -> io::Result<()> {
    let settings = hooks_settings(&cfg.hook_exe, &cfg.hook_args);
    let text = serde_json::to_string_pretty(&settings).map_err(io::Error::other)?;
    let path = cfg.hooks_file();
    if fs::read_to_string(&path).is_ok_and(|old| old == text) {
        return Ok(());
    }
    fs::create_dir_all(&cfg.dir)?;
    write_atomic(&path, &text)
}

/// A Claude session's PowerShell command: `& '<claude>' [--dangerously-skip-permissions]
/// --settings '<hooks file>' <extras> <user_args>`. The paths and each of `extras` (a role's
/// arguments, with paths) go in single quotes; `user_args` is appended as typed.
pub fn claude_command(
    cfg: &ClaudeConfig,
    skip: bool,
    extras: &[String],
    user_args: &str,
) -> String {
    let launcher = if cfg!(windows) { "&" } else { "exec" };
    let mut parts = vec![launcher.to_owned(), quoted(&cfg.claude_exe)];
    if skip {
        parts.push("--dangerously-skip-permissions".to_owned());
    }
    parts.push("--settings".to_owned());
    parts.push(quoted(&cfg.hooks_file().to_string_lossy()));
    parts.extend(extras.iter().map(|extra| quoted(extra)));
    let user_args = user_args.trim();
    if !user_args.is_empty() {
        parts.push(user_args.to_owned());
    }
    parts.join(" ")
}

/// `text` as a PowerShell single-quoted string: every quote in it doubled (PowerShell takes the
/// typographic single quotes for quotes too).
#[cfg(windows)]
pub(crate) fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('\'');
    for c in text.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
    out
}

/// The public session id commits to a random credential kept in the agent's environment.
pub fn mcp_session_id(credential: Uuid) -> Uuid {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(credential.as_bytes());
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_custom_bytes(bytes).into_uuid()
}

/// What every session's environment gets: its id, and where its hooks report when Claude
/// sessions are on (the pipe, and the spool for when nobody answers). `child_env` keeps these
/// from being inherited, so each session gets its own here.
pub(crate) fn session_env(id: Uuid, cfg: Option<&ClaudeConfig>) -> EnvChanges {
    let mut env = vec![("VILICUS_SESSION".to_owned(), Some(id.to_string()))];
    if let Some(cfg) = cfg {
        env.push(("VILICUS_HOOKS".to_owned(), Some(cfg.hooks_pipe.clone())));
        let spool = cfg.spool_dir().to_string_lossy().into_owned();
        env.push(("VILICUS_SPOOL".to_owned(), Some(spool)));
        env.push((
            "VILICUS_DIAGNOSTICS".into(),
            Some(cfg.diagnostics_dir().to_string_lossy().into_owned()),
        ));
    }
    env
}

/// One event Claude Code's hook reported, as far as Vilicus cares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookEvent {
    SessionStart {
        claude_session: String,
        transcript: String,
        source: String,
    },
    UserPromptSubmit {
        prompt: String,
    },
    Stop {
        reply: String,
        /// Whether the Stop's `background_tasks` snapshot lists any task: background shells
        /// and agents Claude Code will still report on with a `<task-notification>` turn.
        /// `None` when the snapshot is absent (an older build, or the task registry out of
        /// reach): that says nothing about the tasks.
        background: Option<bool>,
    },
    Notification {
        kind: String,
        message: String,
    },
    SessionEnd {
        reason: String,
    },
    StillWaiting,
    ResumedWork,
    Interrupted,
    CodexThreadEnded,
    Other,
}

impl HookEvent {
    /// Reads the JSON Claude Code writes to a hook's stdin, by `hook_event_name`.
    pub fn parse(value: &serde_json::Value) -> HookEvent {
        let text = |key: &str| {
            value
                .get(key)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string()
        };
        match value.get("hook_event_name").and_then(|v| v.as_str()) {
            Some("SessionStart") => HookEvent::SessionStart {
                claude_session: text("session_id"),
                transcript: text("transcript_path"),
                source: text("source"),
            },
            Some("UserPromptSubmit") => HookEvent::UserPromptSubmit {
                prompt: text("prompt"),
            },
            Some("Stop") => HookEvent::Stop {
                reply: text("last_assistant_message"),
                // Claude Code lists a task, whatever its status, until it has submitted the
                // task's notification, which starts the follow-up turn.
                background: (value.get("background_tasks"))
                    .and_then(|v| v.as_array())
                    .map(|tasks| !tasks.is_empty()),
            },
            Some("Notification") => HookEvent::Notification {
                kind: text("notification_type"),
                message: text("message"),
            },
            Some("SessionEnd") => HookEvent::SessionEnd {
                reason: text("reason"),
            },
            _ => HookEvent::Other,
        }
    }
}

/// A message waiting to be typed into the session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Queued {
    pub id: Uuid,
    pub from: MessageFrom,
    pub text: String,
    pub at: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    retried: bool,
}

impl Queued {
    fn paste_gap_ms(&self, minimum: Duration) -> u64 {
        let gap = millis(minimum);
        #[cfg(windows)]
        {
            // ConPTY can feed an interactive editor a paste character by character. Enter
            // queued behind that backlog is consumed as part of the paste. Allow for the
            // tagged payload to drain and the editor's paste detection to settle.
            let bytes = self.text.len() + self.from.tag().len();
            gap.max(200 + 2 * bytes as u64)
        }
        #[cfg(not(windows))]
        {
            gap
        }
    }
}

/// A message typed into the session, waiting for the next prompt to confirm it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Delivering {
    pub message: Queued,
    pub typed_at: u64,
    pub enter_sent: bool,
    /// Older in-flight records can still receive a hook, but lack a rollout time bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    entered_at: Option<u64>,
    /// Since when a pause holds its Enter, while it does: its clock stands still meanwhile.
    #[serde(default)]
    pub held_since: Option<u64>,
    /// How long (ms) pauses held its Enter before: its confirmation is due that much later.
    #[serde(default)]
    pub held_for: u64,
}

impl Delivering {
    fn enter_due(&self, cfg: &ClaudeConfig) -> u64 {
        self.typed_at
            .saturating_add(self.message.paste_gap_ms(cfg.paste_gap))
    }

    fn confirm_due(&self, cfg: &ClaudeConfig) -> u64 {
        self.enter_due(cfg)
            .saturating_add(millis(cfg.confirm_within))
            .saturating_add(self.held_for)
    }
}

/// One prompt and its answer, as stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Turn {
    pub prompt: String,
    pub from: MessageFrom,
    #[serde(default)]
    pub reply: Option<String>,
    pub asked_at: u64,
    #[serde(default)]
    pub answered_at: Option<u64>,
}

/// What the caller has to do after a change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Effect {
    /// Something a window shows changed.
    Changed,
    /// The first SessionStart arrived.
    LeftStart,
    /// 60 s at start without a SessionStart.
    Stuck,
    /// The session asks for an answer (the Notification's message).
    Waiting(String),
    /// The session is no longer waiting.
    LeftWaiting,
    /// The next prompt confirmed this message.
    Delivered(Queued),
    /// A truncated end report was queued for one more attempt.
    EndReportRetry(Uuid),
    /// An unsuccessful or unconfirmed delivery attempt, for the feed.
    Failed(Queued, FailReason),
    Ended,
}

/// Why the helper could not confirm a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailReason {
    /// No submit hook confirmed the paste before the deadline.
    UnconfirmedDraft,
    /// A submit hook arrived, but could not confirm the pending delivery.
    UnexpectedSubmit,
    /// Codex closed the thread that held the pending delivery.
    ThreadEnded,
    /// The submitted Claude prompt differed from the staged text.
    SubmitMismatch,
    /// The session's Claude ended first.
    Ended,
    /// A window typed into the session between the paste and its Enter.
    YouTyped,
}

/// What the delivery thread writes into a session ([`Record::step`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Write {
    /// A message in bracketed paste, its tag first ([`paste`]).
    Paste(Vec<u8>),
    /// The Enter that submits it.
    Enter,
}

impl Write {
    pub fn into_bytes(self) -> Vec<u8> {
        match self {
            Write::Paste(bytes) => bytes,
            Write::Enter => b"\r".to_vec(),
        }
    }
}

/// Whose message is queued, for the checks ([`Claude::queue`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sender {
    /// An explicit user schedule. Check its project scope on every occurrence.
    Scheduled,
    /// A window's or a controller's request: the sender rules and the carry-on cap apply.
    /// `this_computer`: a token login from this computer, which alone may send as Vilicus.
    Client { this_computer: bool },
    /// The background part's own: neither applies.
    Internal,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct TaskRepeat {
    /// The session of the project's controller that set it or last sent it.
    controller: Uuid,
    minutes: u32,
    text: String,
    next_at: u64,
}

/// One Claude Code session, one file. Fields other builds may leave out have defaults.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Record {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<Uuid>,
    pub id: Uuid,
    #[serde(default)]
    pub provider: AgentProvider,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub codex_skip_permissions: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex: Option<crate::codex::Thread>,
    pub role: ClaudeRole,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub task: Option<String>,
    pub state: ClaudeState,
    #[serde(default)]
    pub stuck: bool,
    pub started_at: u64,
    pub changed_at: u64,
    #[serde(default)]
    pub claude_session: String,
    #[serde(default)]
    pub transcript: String,
    /// The `claude` process: pid and creation time (FILETIME).
    #[serde(default)]
    pub process: Option<(u32, u64)>,
    #[serde(default)]
    pub turns: Vec<Turn>,
    #[serde(default)]
    pub completed: u32,
    #[serde(default)]
    pub last_reply: Option<String>,
    #[serde(default)]
    pub carry_ons: u32,
    /// A project controller whose tools (`vilicus mcp`) follow its session's project label, so
    /// that the project can be renamed while it runs. Builds before that left it out.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    follows_rename: bool,
    /// A worker launched with an assignment by a controller or another worker.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    close_on_completion: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repeat: Option<TaskRepeat>,
    /// The last `background_tasks` snapshot listed tasks: their notification turns are still
    /// to come.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    background_busy: bool,
    #[serde(default)]
    pub waiting: Option<String>,
    #[serde(default)]
    pub queue: Vec<Queued>,
    /// The welcome passed to the Codex CLI at launch, awaiting its first submit hook.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    launch_welcome: Option<Queued>,
    #[serde(default)]
    pub delivering: Option<Delivering>,
    /// The composer may still contain a draft that needs manual submission.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unconfirmed_draft: bool,
    /// Frame ids already applied, newest last.
    #[serde(default)]
    pub applied: Vec<Uuid>,
    /// Last window input in Unix milliseconds, saved at handover for a live Claude hold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    window_input_at: Option<u64>,
    /// Use the monotonic clock while the helper runs.
    #[serde(skip)]
    pub window_input: Option<Instant>,
    /// Throttle rollout reads when Codex has an idle composer and an outstanding turn.
    #[serde(skip)]
    last_rollout_check: Option<Instant>,
    /// Throttle transcript reads while a Claude turn is open.
    #[serde(skip)]
    last_transcript_check: Option<Instant>,
}

impl Record {
    /// A session that has just been started and has not said anything yet.
    pub fn new(
        id: Uuid,
        role: ClaudeRole,
        project: Option<String>,
        task: Option<String>,
        now: u64,
    ) -> Record {
        Record {
            parent: None,
            id,
            provider: AgentProvider::Claude,
            codex_skip_permissions: false,
            codex: None,
            role,
            project,
            task,
            state: ClaudeState::Starting,
            stuck: false,
            started_at: now,
            changed_at: now,
            claude_session: String::new(),
            transcript: String::new(),
            process: None,
            turns: Vec::new(),
            completed: 0,
            last_reply: None,
            carry_ons: 0,
            follows_rename: false,
            close_on_completion: false,
            repeat: None,
            background_busy: false,
            waiting: None,
            queue: Vec::new(),
            launch_welcome: None,
            delivering: None,
            unconfirmed_draft: false,
            applied: Vec::new(),
            window_input_at: None,
            window_input: None,
            last_rollout_check: None,
            last_transcript_check: None,
        }
    }

    /// Applies one hook event. A frame id seen before is ignored (a hook can deliver a frame
    /// and also spool it).
    pub fn apply(&mut self, frame_id: Uuid, event: &HookEvent, now: u64) -> Vec<Effect> {
        if self.applied.contains(&frame_id) {
            return Vec::new();
        }
        self.applied.push(frame_id);
        if self.applied.len() > APPLIED_MAX {
            self.applied.remove(0);
        }
        let mut fx = Vec::new();
        let mut changed = false;
        // `/clear` sends SessionEnd and then SessionStart: nothing else counts in `Ended`.
        if self.state == ClaudeState::Ended && !matches!(event, HookEvent::SessionStart { .. }) {
            return fx;
        }
        match event {
            HookEvent::SessionStart {
                claude_session,
                transcript,
                source,
            } => {
                if self.provider == AgentProvider::Codex
                    && !self.claude_session.is_empty()
                    && self.claude_session != *claude_session
                {
                    self.close_codex_thread(now, &mut fx);
                }
                changed |= self.claude_session != *claude_session || self.transcript != *transcript;
                self.claude_session.clone_from(claude_session);
                self.transcript.clone_from(transcript);
                if self.state == ClaudeState::Starting {
                    fx.push(Effect::LeftStart);
                }
                changed |= self.stuck;
                self.stuck = false;
                // Claude Code compacts by itself in the middle of a turn, which then goes on.
                // A turn that is only `/compact` ends here.
                let mid_turn = source == "compact"
                    && matches!(self.state, ClaudeState::Working | ClaudeState::Waiting)
                    && (self.turns.last()).is_none_or(|t| !t.prompt.starts_with("/compact"));
                if !mid_turn {
                    changed |= self.set_state(ClaudeState::Idle, &mut fx);
                }
            }
            HookEvent::UserPromptSubmit { prompt } => {
                let leaves_composer = self.leaves_composer(prompt, now);
                let held_draft = self.unconfirmed_draft;
                self.unconfirmed_draft &= leaves_composer;
                let welcome = self
                    .launch_welcome
                    .take()
                    .filter(|message| clean_prompt(message) == *prompt);
                let mut truncated = false;
                if self.provider == AgentProvider::Codex
                    && self.delivering.as_ref().is_some_and(|d| {
                        !d.enter_sent
                            || !codex_prompt_matches(&d.message, self.project.as_deref(), prompt)
                    })
                    && let Some(d) = self.delivering.take()
                {
                    truncated = self.is_truncated_end_report(&d, prompt, now);
                    if truncated && !d.message.retried {
                        let mut message = d.message;
                        message.retried = true;
                        fx.push(Effect::EndReportRetry(message.id));
                        self.queue.insert(0, message);
                    } else {
                        fx.push(Effect::Failed(d.message, FailReason::UnexpectedSubmit));
                    }
                }
                let from = match welcome.or_else(|| {
                    let submitted = self.delivering.take_if(|_| !leaves_composer);
                    submitted.map(|d| d.message)
                }) {
                    Some(message)
                        if self.provider == AgentProvider::Claude
                            && !claude_prompt_matches(&message, prompt) =>
                    {
                        fx.push(Effect::Failed(message, FailReason::SubmitMismatch));
                        MessageFrom::Unknown
                    }
                    Some(message) => {
                        let from = message.from.clone();
                        fx.push(Effect::Delivered(message));
                        from
                    }
                    None if truncated
                        || self.provider == AgentProvider::Claude
                            && (held_draft || self.delivering.is_some()) =>
                    {
                        MessageFrom::Unknown
                    }
                    None => MessageFrom::You { about: None },
                };
                self.turns.push(Turn {
                    prompt: cap(prompt, PROMPT_CAP),
                    from,
                    reply: None,
                    asked_at: now,
                    answered_at: None,
                });
                self.set_state(ClaudeState::Working, &mut fx);
                changed = true;
            }
            HookEvent::Stop { reply, background } => {
                let open = self.turns.last_mut().filter(|t| t.answered_at.is_none());
                // A Stop without its prompt must not release a busy worker on the strength
                // of the previous turn's reply. A nonempty snapshot always holds it open.
                if let Some(busy) = *background
                    && (busy || open.is_some())
                {
                    changed |= self.background_busy != busy;
                    self.background_busy = busy;
                }
                if let Some(turn) = open {
                    turn.reply = Some(cap(reply, REPLY_CAP));
                    turn.answered_at = Some(now);
                    self.completed += 1;
                    self.last_reply = Some(summary(reply));
                    changed = true;
                }
                changed |= self.set_state(ClaudeState::Idle, &mut fx);
            }
            HookEvent::StillWaiting => {}
            HookEvent::ResumedWork => {
                changed |= self.set_state(ClaudeState::Working, &mut fx);
            }
            HookEvent::Interrupted => {
                if let Some(turn) = self.turns.last_mut().filter(|t| t.answered_at.is_none()) {
                    turn.answered_at = Some(now);
                    changed = true;
                }
                changed |= self.set_state(ClaudeState::Idle, &mut fx);
            }
            HookEvent::CodexThreadEnded => {
                // The root thread can close while the same CLI opens a fresh composer.
                // Its process watcher handles the final exit of the terminal and its queue.
                self.close_codex_thread(now, &mut fx);
                self.claude_session.clear();
                self.transcript.clear();
                self.set_state(ClaudeState::Starting, &mut fx);
                changed = true;
            }
            HookEvent::Notification { kind, message } => match kind.as_str() {
                "idle_prompt" => {
                    if matches!(self.state, ClaudeState::Working | ClaudeState::Waiting) {
                        changed |= self.set_state(ClaudeState::Idle, &mut fx);
                    }
                }
                "permission_prompt"
                | "elicitation_dialog"
                | "elicitation_url_dialog"
                | "agent_needs_input"
                    if self.state != ClaudeState::Waiting
                        || self.waiting.as_deref() != Some(message) =>
                {
                    self.state = ClaudeState::Waiting;
                    self.waiting = Some(message.clone());
                    fx.push(Effect::Waiting(message.clone()));
                    changed = true;
                }
                _ => {}
            },
            // `/clear`, and `/resume` switching to another conversation: the SessionStart that
            // follows revives the record, so the queue and the message in flight are kept for
            // it (should Claude really end, `end` fails them).
            HookEvent::SessionEnd { reason } if matches!(reason.as_str(), "clear" | "resume") => {
                changed = self.set_state(ClaudeState::Ended, &mut fx);
                self.stuck = false;
                if changed {
                    fx.push(Effect::Ended);
                }
            }
            HookEvent::SessionEnd { .. } => {
                fx.extend(self.end_effects());
                changed = !fx.is_empty();
            }
            HookEvent::Other => {}
        }
        // A prompt, stop, or permission hook can prove startup completed even when
        // SessionStart never arrived. Close its stuck notice before posting a new wait.
        if self.stuck && self.state != ClaudeState::Starting {
            self.stuck = false;
            fx.insert(0, Effect::LeftStart);
            changed = true;
        }
        self.finish(changed, now, fx)
    }

    /// The stuck check: `Starting` for `stuck_after` or longer sets `stuck`, once.
    pub fn tick(&mut self, now: u64, stuck_after: Duration) -> Vec<Effect> {
        // A new root thread in an existing Codex terminal can start much later.
        let since = if self.provider == AgentProvider::Codex {
            self.changed_at
        } else {
            self.started_at
        };
        let waited = now.saturating_sub(since);
        if self.state == ClaudeState::Starting
            && !self.stuck
            && u128::from(waited) >= stuck_after.as_millis()
        {
            self.stuck = true;
            return self.finish(true, now, vec![Effect::Stuck]);
        }
        Vec::new()
    }

    /// The session's process is gone: the same as a SessionEnd.
    pub fn end(&mut self, now: u64) -> Vec<Effect> {
        let fx = self.end_effects();
        let changed = !fx.is_empty();
        self.finish(changed, now, fx)
    }

    /// Whether Claude Code submitted `prompt` itself, so that a message typed into its composer
    /// is still there: a background task's report, or (whatever the prompt) while the message
    /// waits for its Enter and no window typed since.
    fn leaves_composer(&self, prompt: &str, now: u64) -> bool {
        if self.provider != AgentProvider::Claude {
            return false;
        }
        let staged = match &self.delivering {
            Some(d) if claude_prompt_matches(&d.message, prompt) => return false,
            Some(d) => !d.enter_sent && !typed_since(self.window_input, d.typed_at, now),
            None => false,
        };
        staged || prompt.trim_start().starts_with("<task-notification>")
    }

    fn delivery_info(&self) -> Option<DeliveryInfo> {
        if self.provider != AgentProvider::Claude || self.state == ClaudeState::Ended {
            return None;
        }
        let d = self.delivering.as_ref();
        let phase = if self.unconfirmed_draft {
            DeliveryPhase::AwaitingManualSubmit
        } else if d?.enter_sent {
            DeliveryPhase::EnterRequested
        } else {
            DeliveryPhase::PasteRequested
        };
        Some(DeliveryInfo {
            id: d.map(|d| d.message.id),
            phase,
        })
    }

    /// What a window shows.
    pub fn info(&self) -> ClaudeInfo {
        ClaudeInfo {
            parent: self.parent,
            role: self.role,
            state: self.state,
            stuck: self.stuck,
            changed_at: self.changed_at,
            turns: self.completed,
            last_reply: self.last_reply.clone(),
            carry_ons: self.carry_ons,
            delivery: self.delivery_info().map(Box::new),
            queued: self
                .queue
                .iter()
                .map(|q| QueuedInfo {
                    id: q.id,
                    from: q.from.clone(),
                    preview: preview(&q.text),
                })
                .collect(),
            waiting: self.waiting.clone(),
        }
    }

    /// Drops the turns asked more than `keep` ago.
    pub fn prune(&mut self, now: u64, keep: Duration) {
        let oldest = now.saturating_sub(u64::try_from(keep.as_millis()).unwrap_or(u64::MAX));
        self.turns.retain(|t| t.asked_at >= oldest);
    }

    /// One step of typing (the delivery thread's, every 50 ms), with `writable` telling
    /// whether the session can be written to now:
    /// - With a message in flight: automatic typing stops once its confirmation
    ///   is overdue (`paste_gap` + `confirm_within` after it was typed, plus the time pauses
    ///   held its Enter), or when a window typed into the session after the paste and before
    ///   its Enter (that Enter would submit the user's keys with the message, as its sender's).
    ///   Claude retains the staged message for attribution until the next submit hook.
    ///   Otherwise, once the paste had its `paste_gap`, the Enter goes (once; not while a
    ///   `/clear` has it `Ended`). While `paused`, the Enter of a message other than the
    ///   user's is held, and its clock stands still: it waits out the pause whole, its paste in
    ///   the input box, and nothing else is pasted behind it (a failure would leave the paste
    ///   there for the next message to join). The same while Claude is in a turn it started
    ///   itself after the paste.
    /// - Otherwise the next message is typed if it may go (see `may_type`). The user's replies
    ///   go first, including during a pause. It is taken, with the Vilicus messages right after a
    ///   Vilicus head joined to it (see `take`), and in flight from now.
    ///
    /// What to write (the caller writes it once the records' lock is released) and the
    /// effects.
    pub fn step(
        &mut self,
        now: u64,
        cfg: &ClaudeConfig,
        paused: bool,
        writable: bool,
    ) -> (Option<Write>, Vec<Effect>) {
        if self.provider == AgentProvider::Claude && self.unconfirmed_draft {
            return (None, Vec::new());
        }
        if let Some(delivering) = &mut self.delivering {
            // Pasted just before a pause: nothing but the user's own is submitted while paused.
            // Just before Claude Code started a turn itself: an Enter would go into that turn, or
            // answer its question.
            let own_turn = self.provider == AgentProvider::Claude
                && matches!(self.state, ClaudeState::Working | ClaudeState::Waiting);
            let held = !delivering.enter_sent
                && (own_turn
                    || paused && !matches!(delivering.message.from, MessageFrom::You { .. }));
            match (held, delivering.held_since) {
                (true, None) => delivering.held_since = Some(now),
                (false, Some(since)) => {
                    delivering.held_since = None;
                    delivering.held_for += now.saturating_sub(since);
                }
                _ => {}
            }
            // Overdue (also after a long restart: no late Enter then); never while held.
            let overdue = !held && now >= delivering.confirm_due(cfg);
            let typed_over =
                !delivering.enter_sent && typed_since(self.window_input, delivering.typed_at, now);
            if overdue || typed_over {
                let why = if typed_over {
                    FailReason::YouTyped
                } else {
                    FailReason::UnconfirmedDraft
                };
                let message = if self.provider == AgentProvider::Claude {
                    // A missing hook says nothing about the terminal buffer. Keep the identity
                    // for a late submit and leave the draft entirely under the operator's control.
                    self.unconfirmed_draft = true;
                    delivering.message.clone()
                } else {
                    self.unconfirmed_draft |= self.close_on_completion || !typed_over;
                    self.delivering.take().unwrap().message
                };
                return (None, vec![Effect::Changed, Effect::Failed(message, why)]);
            }
            // Between a `/clear`'s end and its start (`Ended`) nothing goes in.
            let cleared = self.state == ClaudeState::Ended;
            if !delivering.enter_sent
                && now >= delivering.enter_due(cfg)
                && writable
                && !held
                && !cleared
            {
                delivering.enter_sent = true;
                delivering.entered_at = Some(now);
                return (Some(Write::Enter), Vec::new());
            }
            return (None, Vec::new());
        }
        let Some(next) = self.may_type(now, cfg, paused).filter(|_| writable) else {
            return (None, Vec::new());
        };
        let message = self.take(next);
        let typed = paste(&message);
        self.delivering = Some(Delivering {
            message,
            typed_at: now,
            enter_sent: false,
            entered_at: None,
            held_since: None,
            held_for: 0,
        });
        (Some(Write::Paste(typed)), vec![Effect::Changed])
    }

    /// Where in the queue the message is that may be typed now, if one may: Claude is idle (not
    /// stuck, not ended) and has been for [`SETTLE`], and no window typed into the session
    /// within `hold_after_input`. The user's messages take the next free turn in arrival order.
    /// Automated messages wait during a pause.
    fn may_type(&self, now: u64, cfg: &ClaudeConfig, paused: bool) -> Option<usize> {
        if self.queue.is_empty() || !self.ready_to_type(now, cfg) {
            return None;
        }
        self.queue
            .iter()
            .position(|q| matches!(q.from, MessageFrom::You { .. }))
            .or((!paused).then_some(0))
    }

    fn ready_to_type(&self, now: u64, cfg: &ClaudeConfig) -> bool {
        self.state == ClaudeState::Idle
            && !self.stuck
            && self.launch_welcome.is_none()
            && !self.unconfirmed_draft
            && now >= self.changed_at.saturating_add(millis(SETTLE))
            && self
                .window_input
                .is_none_or(|at| at.elapsed() >= cfg.hold_after_input)
    }

    /// Called only when the worker can take a paste immediately. Missed intervals coalesce. The
    /// repeat belongs to the project's controller, whichever session (`active`) that is now: a
    /// controller that started anew takes over its workers' repeats. With none, nothing is sent.
    fn repeat_if_due(&mut self, now: u64, active: &HashMap<Uuid, String>) {
        let Some(repeat) = &mut self.repeat else {
            return;
        };
        if now < repeat.next_at || self.delivering.is_some() || !self.queue.is_empty() {
            return;
        }
        let Some(own) = self.project.as_deref().map(key) else {
            return;
        };
        let Some((&controller, project)) = active.iter().find(|(_, p)| key(p) == own) else {
            return;
        };
        repeat.controller = controller;
        let from = MessageFrom::Controller {
            project: project.clone(),
        };
        self.queue.push(Queued {
            id: Uuid::new_v4(),
            text: from.quote_tags(&repeat.text),
            from,
            at: now,
            retried: false,
        });
        repeat.next_at = now.saturating_add(u64::from(repeat.minutes) * 60_000);
    }

    fn is_truncated_end_report(&self, delivery: &Delivering, prompt: &str, now: u64) -> bool {
        // A suffix gives us no proof of delivery. Use the observed end-report shape only to
        // recover the original message after Codex finishes this unattributed turn.
        if self.role != ClaudeRole::Controller
            || delivery.message.from != MessageFrom::Vilicus
            || !delivery.enter_sent
            || delivery.entered_at.is_none()
            || self
                .window_input
                .is_some_and(|at| now.saturating_sub(millis(at.elapsed())) >= delivery.typed_at)
        {
            return false;
        }
        let Some(project) = &self.project else {
            return false;
        };
        let expected = clean_prompt(&delivery.message);
        let header = format!("{}{project} · \"", delivery.message.from.tag());
        let Some(report) = expected.strip_prefix(&header).filter(|s| !s.contains('\n')) else {
            return false;
        };
        let Some((opening, end)) = report.rsplit_once(", ") else {
            return false;
        };
        opening.contains("\" (")
            && end.strip_suffix(") ended").is_some_and(|short| {
                short.len() == 4 && short.bytes().all(|b| b.is_ascii_hexdigit())
            })
            && prompt.trim().strip_prefix(", ") == Some(end)
    }

    /// Takes the message at `at` from the queue. A new Vilicus message takes the new Vilicus
    /// messages right after it along, one per line, each with its own tag, up to 16 KiB. A
    /// retried report goes on its own so its outcome stays independent of other messages.
    fn take(&mut self, at: usize) -> Queued {
        let mut message = self.queue.remove(at);
        if message.from != MessageFrom::Vilicus || message.retried {
            return message;
        }
        while let Some(next) = self.queue.get(at)
            && next.from == MessageFrom::Vilicus
            && !next.retried
        {
            let line = format!("\n{}{}", next.from.tag(), next.text);
            if message.text.len() + line.len() > MESSAGE_MAX {
                break;
            }
            message.text.push_str(&line);
            self.queue.remove(at);
        }
        message
    }

    /// Whether a window or a controller may queue a message `from` into this session (the
    /// sender rules), and whether it counts toward the carry-on cap; or why not.
    /// `this_computer`: the request came from a token login on this computer.
    /// - `Vilicus` goes only into a controller (a project's or the root), and only from this
    ///   computer.
    /// - A project's controller goes into that project's workers, where it counts, or into the
    ///   root controller, where it doesn't.
    /// - The root controller goes only into a project's controller.
    /// - The user's own (`You`) are queued only by the background part itself.
    /// - A sender or a role of a later build (`Unknown`) takes and sends nothing here.
    pub fn accepts(&self, from: &MessageFrom, this_computer: bool) -> Result<bool, String> {
        if self.role == ClaudeRole::Unknown {
            return Err("This session's role is unknown to this Vilicus; update it".into());
        }
        match from {
            MessageFrom::You { .. } => {
                Err("Messages from you are typed into the session, not queued".into())
            }
            MessageFrom::Unknown => Err("Unknown sender".into()),
            MessageFrom::Vilicus if !this_computer => {
                Err("Only this computer's Vilicus can send as Vilicus".into())
            }
            MessageFrom::Vilicus => match self.role {
                ClaudeRole::Controller | ClaudeRole::Root => Ok(false),
                _ => Err("Vilicus sends only to controllers".into()),
            },
            MessageFrom::Root => match self.role {
                ClaudeRole::Controller => Ok(false),
                _ => Err("The root controller sends only to project controllers".into()),
            },
            MessageFrom::Worker { project, session } => {
                let own = self
                    .project
                    .as_deref()
                    .is_some_and(|p| key(p) == key(project));
                match self.role {
                    ClaudeRole::Worker if own && this_computer && self.parent == Some(*session) => {
                        Ok(true)
                    }
                    ClaudeRole::Controller if own => Ok(false),
                    _ => {
                        Err("Workers may send only to their children or project controller".into())
                    }
                }
            }
            MessageFrom::Controller { project } => {
                let own = (self.project.as_deref()).is_some_and(|p| key(p) == key(project));
                match self.role {
                    ClaudeRole::Root => Ok(false),
                    ClaudeRole::Worker if own => Ok(true),
                    _ => Err(format!(
                        "The {project} controller sends only to {project}'s sessions and the \
                         root controller"
                    )),
                }
            }
        }
    }

    /// Whether messages wait in its queue or in flight.
    pub fn holds_messages(&self) -> bool {
        !self.queue.is_empty() || self.delivering.is_some()
    }

    fn finished_assignment(&self, now: u64, codex_idle: bool, input_hold: Duration) -> bool {
        self.close_on_completion
            && self.role == ClaudeRole::Worker
            && matches!(self.state, ClaudeState::Idle | ClaudeState::Ended)
            && (self.provider != AgentProvider::Codex || self.state == ClaudeState::Ended || codex_idle)
            && self.repeat.is_none()
            // Background tasks still to report start a follow-up turn; they end with the process.
            && (self.state == ClaudeState::Ended || !self.background_busy)
            && !self.holds_messages()
            && !self.unconfirmed_draft
            && self.turns.last().is_some_and(|t| t.reply.is_some())
            // Let the completion report go out and a continuing Stop hook or follow-up start.
            && now.saturating_sub(self.changed_at) >= 3_000
            && self.window_input.is_none_or(|at| at.elapsed() >= input_hold)
    }

    fn close_codex_thread(&mut self, now: u64, effects: &mut Vec<Effect>) {
        self.unconfirmed_draft = false;
        if let Some(turn) = self.turns.last_mut().filter(|t| t.answered_at.is_none()) {
            turn.answered_at = Some(now);
        }
        if let Some(delivery) = self.delivering.take() {
            effects.push(Effect::Failed(delivery.message, FailReason::ThreadEnded));
        }
    }

    /// Moves to `state`, giving `LeftWaiting` when it was waiting. True when it changed.
    fn set_state(&mut self, state: ClaudeState, fx: &mut Vec<Effect>) -> bool {
        if self.state == state {
            return false;
        }
        if self.state == ClaudeState::Waiting {
            self.waiting = None;
            fx.push(Effect::LeftWaiting);
        }
        self.state = state;
        true
    }

    /// Enters `Ended`: the effects, in order `LeftWaiting`, `Ended`, then the delivery in flight
    /// and the queue as `Failed`, oldest first. When it already ended (a `/clear` keeps them),
    /// only what still waits fails.
    fn end_effects(&mut self) -> Vec<Effect> {
        let mut fx = Vec::new();
        if self.state != ClaudeState::Ended {
            self.set_state(ClaudeState::Ended, &mut fx);
            self.stuck = false;
            fx.push(Effect::Ended);
        }
        if let Some(d) = self.delivering.take() {
            fx.push(Effect::Failed(d.message, FailReason::Ended));
        }
        let queued = self.queue.drain(..);
        fx.extend(queued.map(|m| Effect::Failed(m, FailReason::Ended)));
        fx
    }

    /// Stamps the change time and puts `Changed` first.
    fn finish(&mut self, changed: bool, now: u64, mut fx: Vec<Effect>) -> Vec<Effect> {
        if changed {
            self.changed_at = now;
            fx.insert(0, Effect::Changed);
        }
        fx
    }
}

/// `text` cut to at most `max` bytes (at a character boundary), ending `…` when cut.
fn cap(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max - '…'.len_utf8();
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// The first `chars` characters of `text`, whitespace collapsed, `…` when cut (also what
/// `vilicus mcp`'s reports quote).
pub fn collapse(text: &str, chars: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= chars {
        return flat;
    }
    let mut cut: String = flat.chars().take(chars).collect();
    cut.push('…');
    cut
}

/// Whether a window or a controller may start a session of `role` in `project` whose first
/// prompt is `from`: the user's own (untagged) always, others as if queued there (see
/// [`Record::accepts`]); why not, if not. `this_computer`: the spawn came from a token login on
/// this computer.
pub(crate) fn first_prompt_from(
    role: ClaudeRole,
    project: Option<&str>,
    from: &MessageFrom,
    this_computer: bool,
) -> Result<(), String> {
    if *from == (MessageFrom::You { about: None }) {
        return Ok(());
    }
    let mut record = Record::new(Uuid::nil(), role, project.map(str::to_owned), None, 0);
    if let MessageFrom::Worker { session, .. } = from {
        if role != ClaudeRole::Worker {
            return Err("A worker can start only another worker".into());
        }
        record.parent = Some(*session);
    }
    record.accepts(from, this_computer).map(|_| ())
}

/// A `turns` answer keeps at most this many turns of a session, the newest.
const ANSWER_TURNS: usize = 50;
/// And at most this many bytes in all, as JSON: well within what a connection carries.
const ANSWER_BYTES: usize = 2 * 1024 * 1024;

/// `sessions` (each one's turns oldest first) cut to what one `turns` answer carries: each
/// session's newest [`ANSWER_TURNS`] turns; then, while the whole comes to more than
/// [`ANSWER_BYTES`] as JSON, the oldest turn of all goes, whichever session it is in. A session
/// that lost every turn that way goes too, and should only sessions without turns be left too
/// many, the earliest go.
pub(crate) fn cap_answer(mut sessions: Vec<SessionTurns>) -> Vec<SessionTurns> {
    for s in &mut sessions {
        let over = s.turns.len().saturating_sub(ANSWER_TURNS);
        s.turns.drain(..over);
    }
    let len = |value: &SessionTurns| serde_json::to_vec(value).map_or(0, |v| v.len());
    let turn_len = |turn: &TurnInfo| serde_json::to_vec(turn).map_or(0, |v| v.len()) + 1;
    // The brackets, and a comma between sessions.
    let mut total = 2 + sessions.iter().map(|s| len(s) + 1).sum::<usize>();
    let had_turns: Vec<bool> = sessions.iter().map(|s| !s.turns.is_empty()).collect();
    while total > ANSWER_BYTES {
        let oldest = (sessions.iter().enumerate())
            .filter_map(|(i, s)| Some((s.turns.first()?.asked_at, i)))
            .min();
        let Some((_, i)) = oldest else {
            break;
        };
        total -= turn_len(&sessions[i].turns.remove(0)).min(total);
    }
    let mut kept: Vec<SessionTurns> = (sessions.into_iter().zip(had_turns))
        .filter(|(s, had)| !*had || !s.turns.is_empty())
        .map(|(s, _)| s)
        .collect();
    let mut total = 2 + kept.iter().map(|s| len(s) + 1).sum::<usize>();
    while total > ANSWER_BYTES && !kept.is_empty() {
        total -= (len(&kept.remove(0)) + 1).min(total);
    }
    kept
}

/// `last_reply`: the first 300 characters.
fn summary(reply: &str) -> String {
    collapse(reply, REPORT_QUOTE_CHARS)
}

/// How `message` is typed: its tag and text in bracketed paste (`ESC[200~` … `ESC[201~`),
/// line breaks as `\n`. Other control characters are left out, so that nothing in the text
/// can end the paste early or act as a key.
pub(crate) fn paste(message: &Queued) -> Vec<u8> {
    format!("\x1b[200~{}\x1b[201~", clean_prompt(message)).into_bytes()
}

fn clean_prompt(message: &Queued) -> String {
    let text = format!("{}{}", message.from.tag(), message.text);
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    (text.chars())
        .filter(|c| matches!(c, '\n' | '\t') || !c.is_control())
        .collect()
}

/// The trailing whitespace Claude Code was observed to drop from a submitted prompt.
const SUBMIT_TRIMMED: [char; 3] = [' ', '\t', '\n'];

/// Whether a window typed since `since`; `input` is an `Instant`: its time on `now`'s clock.
fn typed_since(input: Option<Instant>, since: u64, now: u64) -> bool {
    input.is_some_and(|at| now.saturating_sub(millis(at.elapsed())) >= since)
}

/// Whether Claude submitted exactly `message`: as typed, as typed without the spaces, tabs and
/// line breaks at its very end (Claude Code 2.1.345 was seen trimming those off the end of the
/// whole prompt, nothing else; other whitespace is not assumed), or as Claude Code shows a large
/// paste, in one `<pasted_content id="…">` block (the same id on both tags) with
/// only whitespace around it.
fn claude_prompt_matches(message: &Queued, submitted: &str) -> bool {
    let expected = clean_prompt(message);
    if expected == submitted
        || !submitted.is_empty() && expected.trim_end_matches(SUBMIT_TRIMMED) == submitted
    {
        return true;
    }
    const OPEN: &str = "<pasted_content id=\"";
    let Some(rest) = submitted.trim().strip_prefix(OPEN) else {
        return false;
    };
    let Some((id, rest)) = rest.split_once("\">") else {
        return false;
    };
    let id_ok = !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    let close = format!("</pasted_content id=\"{id}\">");
    let Some(body) = rest.strip_suffix(close.as_str()) else {
        return false;
    };
    id_ok && body.trim() == expected.trim()
}

fn codex_prompt_matches(message: &Queued, project: Option<&str>, submitted: &str) -> bool {
    let expected = clean_prompt(message);
    let expected = expected.trim();
    let submitted = submitted.trim();
    if expected == submitted {
        return true;
    }
    if !cfg!(windows) || message.from != MessageFrom::Vilicus {
        return false;
    }
    // Codex 0.178.0 was seen submitting the whole text with one Markdown escape added before
    // the tag's opening bracket (`\[Vilicus] …`) and nothing else changed.
    if expected.starts_with('[') && submitted.strip_prefix('\\') == Some(expected) {
        return true;
    }
    let Some(project) = project else { return false };
    // Compare every tagged line, allowing only known Windows report display omissions.
    let header = format!("{}{project} ", message.from.tag());
    let mut received = submitted.split('\n');
    expected.split('\n').all(|line| {
        received.next().is_some_and(|actual| {
            line == actual || codex_report_line_matches(&header, line, actual)
        })
    }) && received.next().is_none()
}

fn codex_report_line_matches(header: &str, expected: &str, actual: &str) -> bool {
    let Some(report) = expected
        .strip_prefix(header)
        .and_then(|s| s.strip_prefix("· "))
    else {
        return false;
    };
    let Some(line) = actual.strip_prefix(header) else {
        return false;
    };
    let Some(body) = line.strip_prefix("· ").or_else(|| line.strip_prefix(' ')) else {
        return false;
    };
    if report.starts_with("problem: ") {
        return body == report;
    }
    if !report.starts_with('"') {
        return false;
    }
    if body == report {
        return true;
    }
    // A worker quote is capped at 300 characters followed by an ellipsis. An ellipsis
    // anywhere else belongs to the report's content and must match.
    let Some(text) = report.strip_suffix('…') else {
        return false;
    };
    let Some((start, _)) = text.char_indices().rev().nth(REPORT_QUOTE_CHARS - 1) else {
        return false;
    };
    let opening = &text[..start];
    if !(opening.ends_with(") finished: ") || opening.ends_with(") is waiting for an answer: ")) {
        return false;
    }
    if body == text || body == text.trim_end() {
        return true;
    }
    // In the captured clipped report, the project separator, the trailing ellipsis and
    // the separator inside a Markdown PR label all disappeared in the same submission.
    line.starts_with(' ')
        && body.strip_prefix(opening).is_some_and(|submitted| {
            clipped_quote_matches_missing_pr_separator(&text[start..], submitted)
        })
}

fn clipped_quote_matches_missing_pr_separator(expected: &str, submitted: &str) -> bool {
    expected.match_indices(" · ").any(|(at, separator)| {
        let before = &expected[..at];
        let after = &expected[at + separator.len()..];
        let Some((_, number)) = before.rsplit_once("[#") else {
            return false;
        };
        let Some((title, target)) = after.split_once("](") else {
            return false;
        };
        !number.is_empty()
            && number.bytes().all(|b| b.is_ascii_digit())
            && !title.is_empty()
            && !title.contains(['[', ']'])
            && target
                .split_once(')')
                .is_some_and(|(url, _)| !url.is_empty())
            && submitted
                .strip_prefix(before)
                .and_then(|s| s.strip_prefix("  "))
                == Some(after)
    })
}

/// A queue preview: at most 80 characters, the `…` included.
fn preview(text: &str) -> String {
    let flat = collapse(text, usize::MAX);
    if flat.chars().count() <= PREVIEW_CHARS {
        return flat;
    }
    let mut cut: String = flat.chars().take(PREVIEW_CHARS - 1).collect();
    cut.push('…');
    cut
}

/// Writes `<dir>/<id>.json`.
pub(crate) fn save(dir: &Path, r: &Record) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let text = serde_json::to_string_pretty(r).map_err(io::Error::other)?;
    write_atomic(&dir.join(format!("{}.json", r.id)), &text)
}

/// Every record in `dir`. A file that can't be read or understood is logged and skipped.
pub(crate) fn load_all(dir: &Path) -> Vec<Record> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut records = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let read = fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|text| serde_json::from_str::<Record>(&text).map_err(|e| e.to_string()));
        match read {
            Ok(record) => records.push(record),
            Err(e) => log::line(format!(
                "claude record {} is broken, skipped: {e}",
                path.display()
            )),
        }
    }
    records
}

/// Calls `on_end` when process `pid` ends, if it is still the process created at `created`
/// (FILETIME). False when the process is gone or the creation time differs (the pid is
/// another process now); `on_end` is then not called.
#[cfg(windows)]
pub(crate) fn watch_process(pid: u32, created: u64, on_end: Box<dyn FnOnce() + Send>) -> bool {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, FILETIME},
        Storage::FileSystem::SYNCHRONIZE,
        System::Threading::{
            GetProcessTimes, INFINITE, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            WaitForSingleObject,
        },
    };

    // SAFETY: plain call; a null handle is checked below.
    let process = unsafe { OpenProcess(SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return false;
    }
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut made, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: `process` is a valid handle and the four out pointers are valid.
    let ok = unsafe { GetProcessTimes(process, &mut made, &mut exited, &mut kernel, &mut user) };
    let made = (u64::from(made.dwHighDateTime) << 32) | u64::from(made.dwLowDateTime);
    if ok == 0 || made != created {
        // SAFETY: opened above, closed once.
        unsafe { CloseHandle(process) };
        return false;
    }
    // A handle is a pointer; the thread owns it from here.
    let raw = process as usize;
    let spawned = std::thread::Builder::new()
        .name("claude-watch".into())
        .spawn(move || {
            let process = raw as windows_sys::Win32::Foundation::HANDLE;
            // SAFETY: a valid handle with SYNCHRONIZE access, owned by this thread.
            unsafe {
                WaitForSingleObject(process, INFINITE);
                CloseHandle(process);
            }
            on_end();
        });
    if spawned.is_err() {
        // SAFETY: the thread never started, so the handle is still ours; closed once.
        unsafe { CloseHandle(process) };
        return false;
    }
    true
}

/// Unix milliseconds now.
pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Whether process `pid`, created at `created` (FILETIME), still runs: false once it ended,
/// or when the pid is another process's now.
#[cfg(windows)]
pub(crate) fn process_running(pid: u32, created: u64) -> bool {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, FILETIME, WAIT_TIMEOUT},
        Storage::FileSystem::SYNCHRONIZE,
        System::Threading::{
            GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, WaitForSingleObject,
        },
    };

    // SAFETY: plain call; a null handle is checked below.
    let process = unsafe { OpenProcess(SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return false;
    }
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut made, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: `process` is a valid handle and the four out pointers are valid.
    let ok = unsafe { GetProcessTimes(process, &mut made, &mut exited, &mut kernel, &mut user) };
    let made = (u64::from(made.dwHighDateTime) << 32) | u64::from(made.dwLowDateTime);
    // SAFETY: a valid handle with SYNCHRONIZE access; a zero timeout only polls.
    let running =
        ok != 0 && made == created && unsafe { WaitForSingleObject(process, 0) } == WAIT_TIMEOUT;
    // SAFETY: opened above, closed once.
    unsafe { CloseHandle(process) };
    running
}

/// One of Vilicus's controllers as its record has it ([`Claude::controllers`]).
#[derive(Debug, Clone)]
pub(crate) struct ControllerRecord {
    pub provider: AgentProvider,
    pub codex_skip_permissions: bool,
    pub id: Uuid,
    /// `Controller` or `Root`.
    pub role: ClaudeRole,
    pub project: Option<String>,
    /// Its tools follow a rename of its project ([`Record::follows_rename`]).
    pub follows_rename: bool,
    /// Its session's name.
    pub task: Option<String>,
    pub state: ClaudeState,
    pub started_at: u64,
    /// When its state last changed (for `Ended`: when it ended).
    pub changed_at: u64,
    /// Its `claude` process (pid, creation time), once a hook told.
    pub process: Option<(u32, u64)>,
}

/// What applying a hook event asks of the caller.
#[derive(Default)]
pub(crate) struct Applied {
    pub hook: Option<crate::telemetry::HookTrace>,
    pub effects: Vec<Effect>,
    /// A `claude` process (pid, creation time) to watch: the session's, newly known.
    pub watch: Option<(u32, u64)>,
}

/// What one round of typing asks of the caller for one session ([`Claude::deliver`]).
#[derive(Debug)]
pub(crate) struct Delivery {
    pub id: Uuid,
    /// To write into the session, for the message in flight (its id): only while it still is
    /// ([`Claude::in_flight`]).
    pub write: Option<(Uuid, Write)>,
    pub effects: Vec<Effect>,
}

/// The background part's Claude sessions: their records, each saved in `<dir>\sessions` after
/// every change, and the thread that serves the hook pipe and ticks ([`Claude::start`]).
///
/// Its lock is a leaf: nothing else is taken while it is held. Records are saved under it, so
/// an older save never overwrites a newer one.
pub(crate) struct Claude {
    pub cfg: ClaudeConfig,
    state: Mutex<State>,
    worker: Mutex<Option<Worker>>,
    /// See `take_replayed`.
    replayed: Mutex<Vec<(Uuid, Applied)>>,
}

struct State {
    records: HashMap<Uuid, Record>,
    /// The records loaded at start that hadn't ended (or that a `/clear` ended with messages
    /// waiting): their sessions are expected back from an earlier background part (see
    /// `end_missing`).
    awaited: Vec<Uuid>,
    /// Set by `stop`: the next background part owns the records and the spool from then on.
    stopped: bool,
}

impl Claude {
    /// Writes the hooks file, takes the spool, loads the records and applies the spooled
    /// events to them. Turns older than `keep` are dropped, and records that ended longer ago
    /// than that are deleted.
    pub fn load(cfg: ClaudeConfig) -> Claude {
        if let Err(e) = write_hooks_file(&cfg) {
            log::line(format!(
                "can't write the hooks file {}: {e}; Claude sessions report nothing",
                cfg.hooks_file().display()
            ));
        }
        // What the spool holds happened before anything the pipe brings from now on.
        let spooled = hook::spooled_frames(&cfg.spool_dir());
        let now = now_ms();
        let mut records = HashMap::new();
        for provider in [AgentProvider::Claude, AgentProvider::Codex] {
            let dir = cfg.records_dir(provider);
            for mut record in load_all(&dir) {
                if record.provider != provider {
                    continue;
                }
                if record.state == ClaudeState::Ended
                    && now.saturating_sub(record.changed_at) > millis(cfg.keep)
                {
                    let _ = fs::remove_file(record_file(&dir, record.id));
                    crate::diagnostics::remove(&cfg.diagnostics_dir(), record.id);
                    continue;
                }
                if provider == AgentProvider::Claude
                    && let Some(at) = record.window_input_at.take()
                {
                    let age = Duration::from_millis(now.saturating_sub(at));
                    if age < cfg.hold_after_input {
                        record.window_input = Instant::now().checked_sub(age);
                    }
                }
                let stale_stuck = record.stuck && record.state != ClaudeState::Starting;
                if stale_stuck {
                    record.stuck = false;
                }
                let turns = record.turns.len();
                record.prune(now, cfg.keep);
                if stale_stuck || record.turns.len() != turns {
                    persist(&dir, &record);
                }
                records.insert(record.id, record);
            }
        }
        let awaited = (records.values())
            .filter(|r| r.state != ClaudeState::Ended || r.holds_messages())
            .map(|r| r.id)
            .collect();
        let mut state = State {
            records,
            awaited,
            stopped: false,
        };
        let mut replayed = Vec::new();
        for frame in spooled {
            // Their processes are watched with every other record's (`processes`).
            if let Some(applied) = state.apply(&cfg, &frame, now, true) {
                replayed.push((frame.session, applied));
            }
        }
        Claude {
            cfg,
            state: Mutex::new(state),
            worker: Mutex::new(None),
            replayed: Mutex::new(replayed),
        }
    }

    /// The effects of the spooled events `load` applied, by session, in order; once. A wait
    /// that a later event ended or replaced is left out: nobody needs to hear of it any more.
    pub fn take_replayed(&self) -> Vec<(Uuid, Applied)> {
        let mut replayed = std::mem::take(&mut *lock(&self.replayed));
        let mut settled = HashSet::new();
        for (id, applied) in replayed.iter_mut().rev() {
            let effects = &mut applied.effects;
            if settled.contains(id) {
                effects.retain(|e| !matches!(e, Effect::Waiting(_)));
            } else if (effects.iter())
                .any(|e| matches!(e, Effect::Waiting(_) | Effect::LeftWaiting | Effect::Ended))
            {
                settled.insert(*id);
            }
        }
        replayed
    }

    /// Serves the hook pipe (each frame to `on_frame`, see [`hook::OnFrame`]) and calls
    /// `on_tick` every 250 ms, on a thread of its own, until `stop`. While the pipe can't be
    /// served (another background part still has it), that is logged, it is tried again with
    /// a backoff (see [`hook::serve`]), and the ticks run (hooks spool meanwhile).
    pub fn start(&self, on_frame: hook::OnFrame, on_tick: Box<dyn Fn() + Send>) {
        match Worker::start(self.cfg.hooks_pipe.clone(), on_frame, on_tick) {
            Ok(worker) => *lock(&self.worker) = Some(worker),
            Err(e) => log::line(format!("can't start serving Claude's hooks: {e}")),
        }
    }

    /// Stops serving the hook pipe and ticking (a frame taken until then is applied and
    /// saved; hooks after that spool), then nothing changes and nothing is saved any more,
    /// since the next background part owns the records. Blocking (briefly).
    pub fn stop(&self) {
        // Not under the state lock: the thread may be waiting for it.
        let worker = lock(&self.worker).take();
        drop(worker);
        let mut state = lock(&self.state);
        if state.stopped {
            return;
        }
        state.stopped = true;
        // The host and its draft survive a handover. Save the last input time here
        // so typing doesn't rewrite the whole conversation on every keystroke.
        for record in state.records.values_mut() {
            if record.provider == AgentProvider::Claude
                && let Some(input) = record.window_input
                && input.elapsed() < self.cfg.hold_after_input
            {
                record.window_input_at = Some(now_ms().saturating_sub(millis(input.elapsed())));
                persist(&self.cfg.records_dir(record.provider), record);
            }
        }
    }

    /// Test hook: the records take nothing more, while the hook pipe is still served (as when
    /// a frame comes in while the background part stops).
    #[cfg(all(test, windows))]
    pub fn test_freeze(&self) {
        lock(&self.state).stopped = true;
    }

    /// The `claude` processes of the records that haven't ended (or that a `/clear` ended with
    /// messages still waiting), to watch.
    pub fn processes(&self) -> Vec<(Uuid, (u32, u64))> {
        lock(&self.state)
            .records
            .values()
            .filter(|r| r.state != ClaudeState::Ended || r.holds_messages())
            .filter_map(|r| Some((r.id, r.process?)))
            .collect()
    }

    /// Whether `stop` was called: the next background part owns the records.
    pub fn stopped(&self) -> bool {
        lock(&self.state).stopped
    }

    pub fn active_worker(&self, id: Uuid, project: &str) -> bool {
        lock(&self.state).records.get(&id).is_some_and(|r| {
            r.role == ClaudeRole::Worker
                && r.state != ClaudeState::Ended
                && r.project.as_deref().is_some_and(|p| key(p) == key(project))
        })
    }

    pub fn schedule_busy(&self, id: Uuid) -> bool {
        lock(&self.state).records.get(&id).is_some_and(|r| {
            r.state != ClaudeState::Ended
                && (r.state != ClaudeState::Idle || r.unconfirmed_draft || r.holds_messages())
        })
    }

    /// Reserve a completed assignment for closure under the same lock as incoming work.
    pub(crate) fn claim_finished_worker(
        &self,
        id: Uuid,
        codex_idle: bool,
        now: u64,
    ) -> Option<Vec<Effect>> {
        let mut state = lock(&self.state);
        if state.stopped
            || !state.records.get(&id)?.finished_assignment(
                now,
                codex_idle,
                self.cfg.hold_after_input,
            )
        {
            return None;
        }
        if state
            .records
            .values()
            .any(|r| r.parent == Some(id) && r.state != ClaudeState::Ended)
        {
            return None;
        }
        let record = state.records.get_mut(&id)?;
        // Tells this closing path from the others (a window, the process watch) afterwards;
        // the state is the one the assignment was judged finished in.
        crate::diagnostics::record(
            &self.cfg.diagnostics_dir(),
            id,
            "supervisor_auto_close",
            None,
            Some(record.state),
        );
        let effects = record.end(now);
        persist(&self.cfg.records_dir(record.provider), record);
        Some(effects)
    }

    pub(crate) fn telemetry_agent(&self, id: Uuid) -> Option<(AgentProvider, Option<Uuid>)> {
        let state = lock(&self.state);
        let record = state.records.get(&id)?;
        Some((
            record.provider,
            Uuid::parse_str(&record.claude_session).ok(),
        ))
    }

    pub fn conversation(&self, id: Uuid) -> Option<Uuid> {
        Uuid::parse_str(&lock(&self.state).records.get(&id)?.claude_session).ok()
    }

    /// Includes older workspaces written before assignments were excluded. The process
    /// watch may already have ended a record because its host was lost at reboot.
    pub(crate) fn excluded_from_restore(&self, id: Uuid) -> bool {
        lock(&self.state).records.get(&id).is_some_and(|r| {
            r.role != ClaudeRole::Worker || r.close_on_completion || r.state == ClaudeState::Unknown
        })
    }

    pub fn provider(&self, id: Uuid) -> Option<AgentProvider> {
        lock(&self.state)
            .records
            .get(&id)
            .map(|record| record.provider)
    }

    /// Session `id`'s Claude state, if it is a Claude session.
    pub fn state(&self, id: Uuid) -> Option<ClaudeState> {
        lock(&self.state).records.get(&id).map(|r| r.state)
    }

    /// The command line of a new Claude session, or why it is refused.
    pub fn command_for(
        &self,
        codex_exe: Option<&Path>,
        spawn: &ClaudeSpawn,
        extras: &[String],
    ) -> Result<String, String> {
        if spawn.prompt.as_ref().is_some_and(|p| p.len() > MESSAGE_MAX) {
            return Err("A message must be 1 byte to 16 KiB".into());
        }
        if let Some(command) = &self.cfg.command_override {
            return Ok(command.clone());
        }
        match codex_exe {
            None => Ok(claude_command(
                &self.cfg,
                spawn.skip_permissions,
                extras,
                &spawn.args,
            )),
            Some(exe) => Ok(crate::codex::command(
                &self.cfg,
                exe,
                spawn.skip_permissions,
                extras,
                &crate::codex::arguments(&spawn.args)?,
            )),
        }
    }

    /// Codex submits its positional prompt after its own interactive setup has finished.
    /// Only the built-in onboarding text may go on the process command line.
    pub(crate) fn native_welcome(
        &self,
        provider: AgentProvider,
        role: ClaudeRole,
        spawn: &ClaudeSpawn,
    ) -> bool {
        provider == AgentProvider::Codex
            && role == ClaudeRole::Root
            && self.cfg.command_override.is_none()
            && spawn.from == Some(MessageFrom::Vilicus)
            && spawn.prompt.as_deref() == Some(crate::controllers::WELCOME)
    }

    /// Records a starting session and tracks its first prompt until submission.
    pub fn create_for(
        &self,
        provider: AgentProvider,
        id: Uuid,
        role: ClaudeRole,
        project: Option<String>,
        task: Option<String>,
        spawn: &ClaudeSpawn,
    ) {
        let now = now_ms();
        let mut record = Record::new(id, role, project, task, now);
        record.provider = provider;
        record.follows_rename = role == ClaudeRole::Controller;
        if let Some(MessageFrom::Worker { session, .. }) = &spawn.from {
            record.parent = Some(*session);
        }
        if provider == AgentProvider::Codex {
            record.codex_skip_permissions = spawn.skip_permissions;
            record.codex = Some(crate::codex::Thread::default());
        }
        if let Some(text) = spawn.prompt.clone().filter(|p| !p.is_empty()) {
            record.close_on_completion = role == ClaudeRole::Worker
                && matches!(
                    spawn.from,
                    Some(MessageFrom::Controller { .. } | MessageFrom::Worker { .. })
                );
            let message = Queued {
                id: Uuid::new_v4(),
                from: (spawn.from.clone()).unwrap_or(MessageFrom::You { about: None }),
                text,
                at: now,
                retried: false,
            };
            if self.native_welcome(provider, role, spawn) {
                record.launch_welcome = Some(message);
            } else {
                record.queue.push(message);
            }
        }
        let mut state = lock(&self.state);
        if !state.stopped {
            persist(&self.cfg.records_dir(record.provider), &record);
            state.records.insert(id, record);
        }
    }

    /// Session `id` never started: its record goes.
    pub fn forget(&self, id: Uuid) {
        let mut state = lock(&self.state);
        if !state.stopped
            && let Some(record) = state.records.remove(&id)
        {
            let _ = fs::remove_file(record_file(&self.cfg.records_dir(record.provider), id));
            crate::diagnostics::remove(&self.cfg.diagnostics_dir(), id);
        }
    }

    /// Applies a hook event to its session's record (one for a session that isn't a Claude
    /// session here is dropped, logged); `None` after `stop`, when the frame can't be taken.
    pub fn apply(&self, frame: &HookFrame, now: u64) -> Option<Vec<(Uuid, Applied)>> {
        let mut state = lock(&self.state);
        if state.stopped {
            return None;
        }
        // A notification's UserPromptSubmit may have spooled while the pipe was busy.
        // If its Stop beats the next tick, replay older frames under the same lock so
        // the reply lands on the right turn before the supervisor can claim the worker.
        let mut changes = Vec::new();
        if frame.event["hook_event_name"] == "Stop"
            && state.records.get(&frame.session).is_some_and(|r| {
                r.background_busy && r.turns.last().is_none_or(|t| t.answered_at.is_some())
            })
        {
            changes = state.replay_spool(&self.cfg, now);
        }
        changes.push((frame.session, state.apply(&self.cfg, frame, now, false)?));
        Some(changes)
    }

    /// The host observed an idle Codex composer. It may be ready for the first prompt
    /// before SessionStart, or for the next prompt after a missed completion hook.
    pub(crate) fn codex_ready(&self, id: Uuid, shell: (u32, u64), now: u64) -> Option<Applied> {
        match self.state(id)? {
            ClaudeState::Working | ClaudeState::Waiting => return self.recover_codex_turn(id, now),
            ClaudeState::Starting => {}
            _ => return None,
        }
        let process = hook::codex_process(shell)?;
        let mut state = lock(&self.state);
        if state.stopped {
            return None;
        }
        let record = state.records.get_mut(&id)?;
        if record.provider != AgentProvider::Codex || record.state != ClaudeState::Starting {
            return None;
        }
        if record.process.is_some_and(|previous| previous != process) {
            return None;
        }
        let watch = record.process.is_none().then_some(process);
        record.process = Some(process);
        record.state = ClaudeState::Idle;
        record.changed_at = now;
        record.stuck = false;
        persist(&self.cfg.records_dir(record.provider), record);
        Some(Applied {
            watch,
            effects: vec![Effect::LeftStart, Effect::Changed],
            hook: None,
        })
    }

    fn recover_codex_turn(&self, id: Uuid, now: u64) -> Option<Applied> {
        let (session, turn, path) = {
            let mut state = lock(&self.state);
            if state.stopped {
                return None;
            }
            let record = state.records.get_mut(&id)?;
            let turn = record.codex.as_ref()?.active_turn()?;
            if record.transcript.is_empty()
                || !matches!(record.state, ClaudeState::Working | ClaudeState::Waiting)
                || now.saturating_sub(record.changed_at) < millis(SETTLE)
                || record
                    .last_rollout_check
                    .is_some_and(|at| at.elapsed() < Duration::from_secs(5))
            {
                return None;
            }
            record.last_rollout_check = Some(Instant::now());
            (
                record.claude_session.clone(),
                turn.to_owned(),
                record.transcript.clone(),
            )
        };
        let event = crate::codex::rollout_completion(Path::new(&path), &session, &turn)?;
        // The real Stop, a new prompt or /clear can arrive while reading the rollout.
        let mut state = lock(&self.state);
        if state.stopped {
            return None;
        }
        let record = state.records.get_mut(&id)?;
        let thread = record.codex.as_mut()?;
        if !matches!(record.state, ClaudeState::Working | ClaudeState::Waiting)
            || record.claude_session != session
            || thread.active_turn() != Some(&turn)
        {
            return None;
        }
        thread.finish_turn();
        let effects = record.apply(Uuid::new_v4(), &event, now);
        record.prune(now, self.cfg.keep);
        persist(&self.cfg.records_dir(record.provider), record);
        crate::diagnostics::record(
            &self.cfg.diagnostics_dir(),
            id,
            "codex_rollout_recovered_turn",
            None,
            Some(record.state),
        );
        Some(Applied {
            effects,
            ..Default::default()
        })
    }

    /// Ends the record of session `id`: its console is gone, or its `claude` process
    /// (`process`, when that is still the session's). The effects, if any.
    pub fn end(&self, id: Uuid, process: Option<(u32, u64)>, now: u64) -> Vec<Effect> {
        let mut state = lock(&self.state);
        if state.stopped {
            return Vec::new();
        }
        let Some(record) = state.records.get_mut(&id) else {
            return Vec::new();
        };
        if process.is_some() && record.process != process {
            return Vec::new();
        }
        let effects = record.end(now);
        if !effects.is_empty() {
            persist(&self.cfg.records_dir(record.provider), record);
        }
        effects
    }

    /// Once the sessions of the earlier background part had their chance to come back: ends
    /// the records loaded at start whose sessions aren't `back` (listed, or with a host still
    /// on its way). Their sessions are gone (a reboot, a host lost while no background part
    /// ran), whatever their process. Only the first call does anything.
    pub fn end_missing(&self, back: &[Uuid], now: u64) -> Vec<(Uuid, Vec<Effect>)> {
        let mut state = lock(&self.state);
        if state.stopped {
            return Vec::new();
        }
        let mut ended = Vec::new();
        for id in std::mem::take(&mut state.awaited) {
            if back.contains(&id) {
                continue;
            }
            if let Some(record) = state.records.get_mut(&id) {
                let effects = record.end(now);
                if !effects.is_empty() {
                    persist(&self.cfg.records_dir(record.provider), record);
                    ended.push((id, effects));
                }
            }
        }
        ended
    }

    /// One tick: the events spooled meanwhile (by a hook that found the pipe busy), then every
    /// record's stuck check, then the turns the user interrupted. What changed, by session;
    /// nothing after `stop`.
    pub fn tick(&self, now: u64) -> Vec<(Uuid, Applied)> {
        let mut changed = self.tick_records(now);
        changed.extend(self.end_interrupted_turns(now));
        changed
    }

    /// Ends the Claude turns the user interrupted: Claude Code runs no hook then, it only notes
    /// it in the transcript.
    fn end_interrupted_turns(&self, now: u64) -> Vec<(Uuid, Applied)> {
        /// When the open turn of a working (or waiting) Claude session was asked.
        fn open_since(record: &Record) -> Option<u64> {
            let turn = record.turns.last()?;
            (record.provider == AgentProvider::Claude
                && matches!(record.state, ClaudeState::Working | ClaudeState::Waiting)
                && turn.answered_at.is_none())
            .then_some(turn.asked_at)
        }
        let open: Vec<_> = {
            let mut state = lock(&self.state);
            if state.stopped {
                return Vec::new();
            }
            (state.records.values_mut())
                .filter_map(|record| {
                    let since = open_since(record)?;
                    if record.transcript.is_empty()
                        || record
                            .last_transcript_check
                            .is_some_and(|at| at.elapsed() < Duration::from_secs(1))
                    {
                        return None;
                    }
                    record.last_transcript_check = Some(Instant::now());
                    Some((record.id, record.transcript.clone(), since))
                })
                .collect()
        };
        let mut changed = Vec::new();
        for (id, transcript, since) in open {
            if !interrupted_since(Path::new(&transcript), since) {
                continue;
            }
            // A Stop or a new prompt can arrive while the transcript is read.
            let mut state = lock(&self.state);
            if state.stopped {
                break;
            }
            let Some(record) = state.records.get_mut(&id) else {
                continue;
            };
            if open_since(record) != Some(since) || record.transcript != transcript {
                continue;
            }
            let effects = record.apply(Uuid::new_v4(), &HookEvent::Interrupted, now);
            record.prune(now, self.cfg.keep);
            persist(&self.cfg.records_dir(record.provider), record);
            crate::diagnostics::record(
                &self.cfg.diagnostics_dir(),
                id,
                "claude_transcript_interrupted_turn",
                None,
                Some(record.state),
            );
            changed.push((
                id,
                Applied {
                    effects,
                    ..Default::default()
                },
            ));
        }
        changed
    }

    fn tick_records(&self, now: u64) -> Vec<(Uuid, Applied)> {
        let mut state = lock(&self.state);
        if state.stopped {
            return Vec::new();
        }
        let mut changed = state.replay_spool(&self.cfg, now);
        for record in state.records.values_mut() {
            let effects = record.tick(now, self.cfg.stuck_after);
            if !effects.is_empty() {
                persist(&self.cfg.records_dir(record.provider), record);
                changed.push((
                    record.id,
                    Applied {
                        effects,
                        ..Default::default()
                    },
                ));
            }
        }
        changed
    }

    /// Queues `text` from `from` for session `id`, to be typed once its Claude is idle, and
    /// saves the record; the message's id, or why it is refused. Every message: 1 byte to
    /// 16 KiB, into a Claude session that hasn't ended, and while `paused` only the user's own.
    /// A client's message also follows the sender rules ([`Record::accepts`]), and one that
    /// counts may not be a worker's sixth in a row from its controller.
    pub fn queue(
        &self,
        id: Uuid,
        from: MessageFrom,
        text: String,
        sender: Sender,
        paused: bool,
        now: u64,
    ) -> Result<Uuid, String> {
        if text.is_empty() || text.len() > MESSAGE_MAX {
            return Err(SIZE_REFUSED.into());
        }
        let mut state = lock(&self.state);
        let stopped = state.stopped;
        let record = state.records.get_mut(&id).ok_or_else(|| not_running(id))?;
        if stopped || record.state == ClaudeState::Ended {
            return Err(match record.provider {
                AgentProvider::Codex => format!("Session {id} is not a running Codex session"),
                AgentProvider::Claude => not_running(id),
            });
        }
        if paused && !matches!(from, MessageFrom::You { .. }) {
            return Err(PAUSED.into());
        }
        if let Sender::Client { this_computer } = sender {
            let counts = record.accepts(&from, this_computer)?;
            if record.provider == AgentProvider::Claude {
                if record.unconfirmed_draft {
                    return Err("Claude has an unconfirmed draft. Review it in the terminal and submit a prompt to resume delivery.".into());
                }
                if counts
                    && let Some(pending) = record
                        .delivering
                        .iter()
                        .map(|d| &d.message)
                        .chain(&record.queue)
                        .find(|m| m.from == from && m.text == text)
                {
                    return Err(format!(
                        "Message {} is already pending for Claude. Check list_sessions for its delivery state.",
                        pending.id
                    ));
                }
            }
            if counts {
                if record.carry_ons >= CARRY_ON_CAP {
                    return Err(CARRY_ON_REFUSED.into());
                }
                record.carry_ons += 1;
            }
        }
        if sender == Sender::Scheduled {
            if matches!(from, MessageFrom::Controller { .. }) && record.role != ClaudeRole::Worker {
                return Err("Choose a worker session for the schedule".into());
            }
            record.accepts(&from, true)?;
        }
        let message = Queued {
            id: Uuid::new_v4(),
            from,
            text,
            at: now,
            retried: false,
        };
        let queued = message.id;
        record.queue.push(message);
        let dir = self.cfg.records_dir(record.provider);
        if sender == Sender::Scheduled {
            if let Err(e) = save(&dir, record) {
                record.queue.pop();
                return Err(format!("Couldn't save the scheduled prompt: {e}"));
            }
        } else {
            persist(&dir, record);
        }
        Ok(queued)
    }

    /// Drops message `message` from session `id`'s queue (once typed, it is no longer there);
    /// why not, if it can't.
    pub fn drop_message(&self, id: Uuid, message: Uuid) -> Result<(), String> {
        let mut state = lock(&self.state);
        let stopped = state.stopped;
        let record = (state.records.get_mut(&id))
            .filter(|_| !stopped)
            .ok_or_else(|| format!("Session {id} is not a Claude session"))?;
        let before = record.queue.len();
        record.queue.retain(|q| q.id != message);
        if record.queue.len() == before {
            return Err("That message isn't waiting any more".into());
        }
        persist(&self.cfg.records_dir(record.provider), record);
        Ok(())
    }

    /// Session `id`'s run of controller messages starts again from none: `None` if it isn't a
    /// Claude session, else whether the count changed.
    pub fn reset_carry_on(&self, id: Uuid) -> Option<bool> {
        let mut state = lock(&self.state);
        let stopped = state.stopped;
        let record = state.records.get_mut(&id).filter(|_| !stopped)?;
        Some(reset(&self.cfg, record))
    }

    /// A window typed into session `id`: nothing is typed into it for `hold_after_input`, and
    /// its run of controller messages starts again. Persist a Claude draft hold before the
    /// keystroke reaches the terminal, including when a helper restarts before the next tick.
    pub fn window_typed(&self, id: Uuid) -> Vec<Effect> {
        let mut state = lock(&self.state);
        if state.stopped {
            return Vec::new();
        }
        let Some(record) = state.records.get_mut(&id) else {
            return Vec::new();
        };
        record.window_input = Some(Instant::now());
        if record.provider == AgentProvider::Claude
            && !record.unconfirmed_draft
            && let Some(d) = record.delivering.as_ref().filter(|d| !d.enter_sent)
        {
            record.unconfirmed_draft = true;
            record.carry_ons = 0;
            persist(&self.cfg.records_dir(record.provider), record);
            return vec![
                Effect::Changed,
                Effect::Failed(d.message.clone(), FailReason::YouTyped),
            ];
        }
        if reset(&self.cfg, record) {
            vec![Effect::Changed]
        } else {
            Vec::new()
        }
    }

    pub fn set_task_repeat(
        &self,
        id: Uuid,
        controller: Uuid,
        project: &str,
        minutes: u32,
        text: String,
        now: u64,
    ) -> Result<(), String> {
        if minutes > 0 && (text.trim().is_empty() || text.len() > MESSAGE_MAX) {
            return Err(SIZE_REFUSED.into());
        }
        let mut state = lock(&self.state);
        if state.stopped {
            return Err(not_running(id));
        }
        let record = state
            .records
            .get_mut(&id)
            .filter(|r| {
                r.role == ClaudeRole::Worker
                    && r.state != ClaudeState::Ended
                    && r.project.as_deref().is_some_and(|p| key(p) == key(project))
            })
            .ok_or("Choose a running worker in this controller's project on this machine")?;
        let matching = record
            .repeat
            .as_ref()
            .filter(|r| r.minutes == minutes && r.text == text);
        if matching.is_some_and(|r| r.controller == controller) {
            return Ok(());
        }
        let repeat = (minutes > 0).then(|| TaskRepeat {
            controller,
            minutes,
            text,
            next_at: matching.map_or_else(
                || now.saturating_add(u64::from(minutes) * 60_000),
                |r| r.next_at,
            ),
        });
        let previous = std::mem::replace(&mut record.repeat, repeat);
        if let Err(e) = save(&self.cfg.records_dir(record.provider), record) {
            record.repeat = previous;
            return Err(format!("Couldn't save the task schedule: {e}"));
        }
        Ok(())
    }

    /// One round of typing ([`Record::step`]) over every record; `writable` tells which
    /// sessions can be written to now. A record that changed is saved before anything is
    /// written. What to write where, and the effects; nothing after `stop`.
    pub fn deliver(
        &self,
        now: u64,
        paused: bool,
        schedule_time: u64,
        active: &HashMap<Uuid, String>,
        writable: impl Fn(Uuid, AgentProvider) -> bool,
    ) -> Vec<Delivery> {
        let mut state = lock(&self.state);
        if state.stopped {
            return Vec::new();
        }
        let mut deliveries = Vec::new();
        let mut overdue = Vec::new();
        for record in state.records.values_mut() {
            if record.provider == AgentProvider::Codex
                && record.state == ClaudeState::Idle
                && !record.transcript.is_empty()
                && let Some(d) = &record.delivering
                && let Some(entered_at) = d.entered_at.filter(|_| d.enter_sent)
                && now >= d.confirm_due(&self.cfg)
            {
                overdue.push((
                    record.id,
                    d.message.id,
                    record.claude_session.clone(),
                    record.transcript.clone(),
                    entered_at..=d.confirm_due(&self.cfg),
                ));
                continue;
            }
            // A pause holding an Enter changes the delivery without writing anything.
            let held = record
                .delivering
                .as_ref()
                .map(|d| (d.held_since, d.held_for));
            let writable = writable(record.id, record.provider)
                && (record.provider != AgentProvider::Codex
                    || (record.state == ClaudeState::Idle && record.process.is_some()));
            if record.repeat.is_some()
                && writable
                && !paused
                && record.ready_to_type(now, &self.cfg)
            {
                record.repeat_if_due(schedule_time, active);
            }
            let (write, effects) = record.step(now, &self.cfg, paused, writable);
            if write.is_none() && effects.is_empty() {
                if record
                    .delivering
                    .as_ref()
                    .map(|d| (d.held_since, d.held_for))
                    != held
                {
                    persist(&self.cfg.records_dir(record.provider), record);
                }
                continue;
            }
            persist(&self.cfg.records_dir(record.provider), record);
            let message = record.delivering.as_ref().map(|d| d.message.id);
            deliveries.push(Delivery {
                id: record.id,
                write: message.zip(write),
                effects,
            });
        }
        drop(state);
        for (id, message, session, path, window) in overdue {
            // Read the rollout outside the records lock. A real hook, thread change,
            // or shutdown can win while we look for the missing submit.
            let submit = crate::codex::rollout_submit(Path::new(&path), &session, window);
            let mut state = lock(&self.state);
            if state.stopped {
                break;
            }
            let Some(record) = state.records.get_mut(&id) else {
                continue;
            };
            let Some(d) = &record.delivering else {
                continue;
            };
            if d.message.id != message
                || record.claude_session != session
                || record.transcript != path
            {
                continue;
            }
            let effects = if let Some((turn, prompt)) = submit
                && record.state == ClaudeState::Idle
                && codex_prompt_matches(&d.message, record.project.as_deref(), &prompt)
                && let Some(thread) = record.codex.as_mut()
                && thread.active_turn().is_none()
                && thread.start_turn(&turn)
            {
                let effects =
                    record.apply(Uuid::new_v4(), &HookEvent::UserPromptSubmit { prompt }, now);
                crate::diagnostics::record(
                    &self.cfg.diagnostics_dir(),
                    id,
                    "codex_rollout_recovered_submit",
                    None,
                    Some(record.state),
                );
                effects
            } else {
                // Without positive confirmation, keep the normal timeout and draft hold.
                record.step(now, &self.cfg, paused, false).1
            };
            persist(&self.cfg.records_dir(record.provider), record);
            deliveries.push(Delivery {
                id,
                write: None,
                effects,
            });
        }
        deliveries
    }

    /// Whether message `message` is still in flight in session `id`, whose Claude hasn't
    /// ended: checked again right before it is written.
    pub fn in_flight(&self, id: Uuid, message: Uuid, codex_composer_idle: bool) -> bool {
        let state = lock(&self.state);
        !state.stopped
            && state.records.get(&id).is_some_and(|r| {
                r.state != ClaudeState::Ended
                    && !r.unconfirmed_draft
                    && (r.provider != AgentProvider::Codex
                        || (codex_composer_idle
                            && r.state == ClaudeState::Idle
                            && r.process
                                .is_some_and(|(pid, created)| process_running(pid, created))))
                    && (r.delivering.as_ref()).is_some_and(|d| d.message.id == message)
            })
    }

    /// The records of Vilicus's own controllers (role `Controller` or `Root`), closed
    /// sessions' included, as copies; none after `stop`.
    pub fn controllers(&self) -> Vec<ControllerRecord> {
        let state = lock(&self.state);
        if state.stopped {
            return Vec::new();
        }
        (state.records.values())
            .filter(|r| matches!(r.role, ClaudeRole::Controller | ClaudeRole::Root))
            .map(|r| ControllerRecord {
                provider: r.provider,
                codex_skip_permissions: r.codex_skip_permissions,
                id: r.id,
                role: r.role,
                project: r.project.clone(),
                follows_rename: r.follows_rename,
                task: r.task.clone(),
                state: r.state,
                started_at: r.started_at,
                changed_at: r.changed_at,
                process: r.process,
            })
            .collect()
    }

    /// Makes controller `id` one that a Vilicus from before `follows_rename` started.
    #[cfg(all(test, windows))]
    pub fn test_older(&self, id: Uuid) {
        if let Some(r) = lock(&self.state).records.get_mut(&id) {
            r.follows_rename = false;
        }
    }

    /// Session `id`'s role, if it is a Claude session.
    pub fn role(&self, id: Uuid) -> Option<ClaudeRole> {
        lock(&self.state).records.get(&id).map(|r| r.role)
    }

    /// Session `id`'s project and task, if it is a Claude session.
    pub fn labels(&self, id: Uuid) -> Option<(Option<String>, Option<String>)> {
        let state = lock(&self.state);
        let record = state.records.get(&id)?;
        Some((record.project.clone(), record.task.clone()))
    }

    /// Whether session `id` still needs the user: stuck at start, or waiting on a question.
    pub fn needs_you(&self, id: Uuid) -> bool {
        lock(&self.state).records.get(&id).is_some_and(|r| {
            r.state == ClaudeState::Waiting || (r.state == ClaudeState::Starting && r.stuck)
        })
    }

    /// Where the user's reply to a feed entry goes: `poster` while it is a Claude session here
    /// whose Claude hasn't ended, else this machine's live controller of `project` (the root
    /// controller without one; the newest, should there be two), else nowhere. (After `stop`
    /// the queue refuses it, so the reply fails rather than stay in the feed.)
    pub fn reply_target(&self, poster: Option<Uuid>, project: Option<&str>) -> Option<Uuid> {
        let state = lock(&self.state);
        let live = |r: &&Record| r.state != ClaudeState::Ended;
        if let Some(poster) = poster.and_then(|p| state.records.get(&p)).filter(live) {
            return Some(poster.id);
        }
        let project = project.map(key);
        let controls = |r: &&Record| match &project {
            Some(p) => {
                r.role == ClaudeRole::Controller
                    && r.project.as_deref().is_some_and(|q| key(q) == *p)
            }
            None => r.role == ClaudeRole::Root,
        };
        (state.records.values())
            .filter(live)
            .filter(controls)
            .max_by_key(|r| (r.started_at, r.id))
            .map(|r| r.id)
    }

    /// Drops the turns asked more than `keep` ago from every record (see [`Record::prune`]),
    /// saving those it changed; nothing after `stop`.
    pub fn prune(&self, now: u64) {
        let mut state = lock(&self.state);
        if state.stopped {
            return;
        }
        for record in state.records.values_mut() {
            let turns = record.turns.len();
            record.prune(now, self.cfg.keep);
            if record.turns.len() != turns {
                persist(&self.cfg.records_dir(record.provider), record);
            }
        }
    }

    pub(crate) fn diagnostics(
        &self,
        id: Uuid,
        scope: &vilicus_protocol::DiagnosticScope,
    ) -> Result<vilicus_protocol::SessionDiagnostics, String> {
        use vilicus_protocol::{DiagnosticScope, SessionDiagnostics};
        let (provider, state, stuck, changed_at, delivery) = {
            let state = lock(&self.state);
            let record = state
                .records
                .get(&id)
                .filter(|r| match scope {
                    DiagnosticScope::Root => true,
                    DiagnosticScope::Project { project } => {
                        r.project.as_deref().is_some_and(|p| key(p) == key(project))
                    }
                    DiagnosticScope::Worker { project, session } => {
                        r.role == ClaudeRole::Worker
                            && r.project.as_deref().is_some_and(|p| key(p) == key(project))
                            && (id == *session || r.parent == Some(*session))
                    }
                })
                .ok_or("Session diagnostics unavailable in this scope")?;
            (
                record.provider,
                record.state,
                record.stuck,
                record.changed_at,
                record.delivery_info(),
            )
        };
        let events = crate::diagnostics::read(&self.cfg.diagnostics_dir(), id)
            .map_err(|e| format!("Could not read the session diagnostics ({})", e.kind()))?;
        Ok(SessionDiagnostics {
            session: id,
            provider,
            state,
            stuck,
            changed_at,
            events,
            delivery,
        })
    }

    /// Read human requests before applying any output limit. Busy automated workers can
    /// otherwise crowd infrequent user prompts out of the ordinary turns response.
    pub(crate) fn automation_context(
        &self,
        project: &str,
        controller: Option<Uuid>,
        now: u64,
    ) -> vilicus_protocol::automation::AutomationContext {
        use vilicus_protocol::automation::{
            AutomationContext, REQUEST_LIMIT, UserRequest, WorkerRepeat,
        };
        let project = key(project);
        let oldest = now.saturating_sub(30 * 24 * 60 * 60 * 1000);
        let state = lock(&self.state);
        let mut turns = Vec::new();
        let mut repeats = Vec::new();
        for r in state
            .records
            .values()
            .filter(|r| r.project.as_deref().is_some_and(|p| key(p) == project))
        {
            for t in r.turns.iter().filter(|t| {
                t.asked_at >= oldest && matches!(t.from, MessageFrom::You { about: None })
            }) {
                turns.push((t.asked_at, r.id, &r.task, &t.prompt));
            }
            if let Some(repeat) = &r.repeat
                && controller.is_some()
                && r.state != ClaudeState::Ended
            {
                repeats.push(WorkerRepeat {
                    session: r.id,
                    minutes: repeat.minutes,
                    instruction: repeat.text.clone(),
                });
            }
        }
        turns.sort_by_key(|&(at, id, ..)| (at, id));
        repeats.sort_by_key(|r| r.session);
        let omitted_requests = turns.len().saturating_sub(REQUEST_LIMIT);
        let requests = turns
            .into_iter()
            .skip(omitted_requests)
            .map(|(asked_at, session, task, prompt)| UserRequest {
                asked_at,
                session,
                task: task.clone(),
                prompt: cap(prompt, 768),
            })
            .collect();
        AutomationContext {
            requests,
            omitted_requests,
            repeats,
            ..Default::default()
        }
    }

    /// Fills in the Claude info of each of `sessions` that is a Claude session.
    pub fn fill(&self, sessions: &mut [SessionInfo]) {
        let state = lock(&self.state);
        for session in sessions {
            if let Some(record) = state.records.get(&session.id) {
                match record.provider {
                    AgentProvider::Claude => session.claude = Some(record.info()),
                    AgentProvider::Codex => session.codex = Some(record.info()),
                }
            }
        }
    }

    /// The turns of the records of project `project` (compared by key) and of session `id`,
    /// closed sessions included; with `since`, only the turns asked at or after it. Sessions
    /// by start, turns oldest first.
    pub fn turns(
        &self,
        project: Option<&str>,
        id: Option<Uuid>,
        since: Option<u64>,
    ) -> Vec<SessionTurns> {
        let project = project.map(key);
        let state = lock(&self.state);
        let mut records: Vec<&Record> = (state.records.values())
            .filter(|r| id.is_none_or(|id| r.id == id))
            .filter(|r| {
                (project.as_deref())
                    .is_none_or(|p| r.project.as_deref().is_some_and(|q| key(q) == p))
            })
            .collect();
        records.sort_by_key(|r| (r.started_at, r.id));
        records
            .into_iter()
            .map(|r| SessionTurns {
                id: r.id,
                parent: r.parent,
                project: r.project.clone(),
                task: r.task.clone(),
                turns: (r.turns.iter())
                    .filter(|t| since.is_none_or(|since| t.asked_at >= since))
                    .map(|t| TurnInfo {
                        prompt: t.prompt.clone(),
                        from: t.from.clone(),
                        reply: t.reply.clone(),
                        asked_at: t.asked_at,
                        answered_at: t.answered_at,
                    })
                    .collect(),
            })
            .collect()
    }

    /// Session `id`'s task is `task` now.
    pub fn set_task(&self, id: Uuid, task: &str) {
        self.relabel(|r| {
            let changes = r.id == id && r.task.as_deref() != Some(task);
            if changes {
                r.task = Some(task.into());
            }
            changes
        });
    }

    /// Project `previous` (a key) is called `name` now, also in closed sessions' records.
    pub fn rename_project(&self, previous: &str, name: &str) {
        self.relabel(|r| {
            let changes = (r.project.as_deref()).is_some_and(|p| key(p) == previous && p != name);
            if changes {
                r.project = Some(name.into());
            }
            changes
        });
    }

    /// Applies `change` to every record, saving those it changed (it returns true).
    fn relabel(&self, mut change: impl FnMut(&mut Record) -> bool) {
        let mut state = lock(&self.state);
        if state.stopped {
            return;
        }
        for record in state.records.values_mut() {
            if change(record) {
                persist(&self.cfg.records_dir(record.provider), record);
            }
        }
    }

    /// Logs what the user may want to know of `effects` of session `id` (failed messages are
    /// the hub's: `Hub::on_failed`).
    pub fn log(&self, id: Uuid, effects: &[Effect]) {
        let agent = if self.provider(id) == Some(AgentProvider::Codex) {
            "Codex"
        } else {
            "Claude"
        };
        for effect in effects {
            if agent == "Claude"
                && let Effect::Failed(message, why) = effect
            {
                let stage = match why {
                    FailReason::UnconfirmedDraft => Some("submit_timeout"),
                    FailReason::YouTyped => Some("draft_edited"),
                    _ => None,
                };
                if let Some(stage) = stage {
                    crate::diagnostics::delivery(
                        &self.cfg.diagnostics_dir(),
                        id,
                        message.id,
                        stage,
                        None,
                    );
                }
            }
            match effect {
                Effect::Delivered(msg) if msg.from == MessageFrom::Vilicus => {
                    crate::diagnostics::record(
                        &self.cfg.diagnostics_dir(),
                        id,
                        "vilicus_message_acknowledged",
                        None,
                        None,
                    )
                }
                Effect::Failed(msg, reason) if msg.from == MessageFrom::Vilicus => {
                    crate::diagnostics::record(
                        &self.cfg.diagnostics_dir(),
                        id,
                        match reason {
                            FailReason::UnconfirmedDraft => "vilicus_message_unconfirmed",
                            FailReason::SubmitMismatch => "vilicus_message_submit_mismatch",
                            FailReason::Ended => "vilicus_message_session_ended",
                            FailReason::ThreadEnded => "vilicus_message_thread_ended",
                            FailReason::UnexpectedSubmit => "vilicus_message_submit_mismatch",
                            FailReason::YouTyped => "vilicus_message_interrupted_by_typing",
                        },
                        None,
                        None,
                    )
                }
                Effect::Stuck => log::line(format!(
                    "session {id}: {agent} hasn't started within {} s",
                    self.cfg.stuck_after.as_secs()
                )),
                Effect::Ended => log::line(format!("session {id}: {agent} ended")),
                _ => {}
            }
        }
    }
}

impl State {
    fn replay_spool(&mut self, cfg: &ClaudeConfig, now: u64) -> Vec<(Uuid, Applied)> {
        hook::spooled_frames(&cfg.spool_dir())
            .filter_map(|frame| Some((frame.session, self.apply(cfg, &frame, now, true)?)))
            .collect()
    }

    /// Applies `frame` to its session's record (a frame applied before changes nothing) and
    /// saves it. A frame for a session that isn't a Claude session here is dropped (logged).
    /// `None` after `stop`: then the frame can't be taken.
    fn apply(
        &mut self,
        cfg: &ClaudeConfig,
        frame: &HookFrame,
        now: u64,
        spooled: bool,
    ) -> Option<Applied> {
        if self.stopped {
            return None;
        }
        let nothing = Applied::default();
        let Some(record) = self.records.get_mut(&frame.session) else {
            log::line(format!(
                "dropped a hook for unknown managed session {}",
                frame.session
            ));
            return Some(nothing);
        };
        // A Stop can drain older frames from other sessions. Each frame owns its
        // diagnostics and effects, including those handled after this lock is released.
        let span = crate::telemetry::Operation::Hook(frame.session, frame.frame).enter();
        let dir = cfg.diagnostics_dir();
        let trace = |stage, state| {
            crate::diagnostics::record(&dir, frame.session, stage, Some(frame), Some(state))
        };
        if spooled {
            trace("spool_replayed", record.state);
        }
        if record.applied.contains(&frame.frame) {
            trace("duplicate_frame", record.state);
            return Some(nothing);
        }
        let process = (frame.pid, frame.created);
        let is_codex = frame
            .event
            .get("vilicus_codex_hook")
            .and_then(|v| v.as_bool())
            == Some(true);
        if is_codex != (record.provider == AgentProvider::Codex) {
            trace("provider_mismatch", record.state);
            return Some(nothing);
        }
        let event = if is_codex {
            if process.0 == 0
                || process.1 == 0
                || record.process.is_some_and(|p| p != process)
                || record.state == ClaudeState::Ended
                || (record.process.is_some()
                    && frame.event["hook_event_name"] == "SessionStart"
                    && !process_running(process.0, process.1))
            {
                trace("inactive_or_unmatched_process", record.state);
                return Some(nothing);
            }
            let event =
                record
                    .codex
                    .as_mut()?
                    .decode(&frame.event, &record.claude_session, record.state);
            if event == HookEvent::Other {
                trace("codex_event_filtered", record.state);
                return Some(nothing);
            }
            event
        } else if frame.event["hook_event_name"] == "PostToolBatch" {
            // Answering a tool's question continues the same turn without a new prompt.
            // Wait for the whole batch, since a parallel tool can finish during a prompt.
            // Ignore ordinary batches without rewriting the session record.
            if record.state != ClaudeState::Waiting
                || frame.event["agent_id"].is_string()
                || frame.event["session_id"] != record.claude_session
            {
                return Some(nothing);
            }
            HookEvent::ResumedWork
        } else {
            HookEvent::parse(&frame.event)
        };
        let previous = span
            .as_ref()
            .and_then(|_| Uuid::parse_str(&record.claude_session).ok());
        let effects = record.apply(frame.frame, &event, now);
        let hook = span.as_ref().map(|_| {
            crate::telemetry::HookTrace::capture(
                record.provider,
                previous,
                Uuid::parse_str(&record.claude_session).ok(),
            )
        });
        for effect in &effects {
            let (message, stage) = match effect {
                Effect::Delivered(m) if !is_codex || m.from == MessageFrom::Vilicus => {
                    (m.id, "submit_confirmed")
                }
                Effect::Failed(m, FailReason::SubmitMismatch) => (m.id, "submit_mismatch"),
                Effect::Failed(m, FailReason::UnexpectedSubmit)
                    if m.from == MessageFrom::Vilicus =>
                {
                    (m.id, "submit_mismatch")
                }
                Effect::EndReportRetry(id) => (*id, "codex_end_report_retry_queued"),
                _ => continue,
            };
            crate::diagnostics::delivery(&dir, frame.session, message, stage, Some(frame));
        }
        trace(
            if effects.contains(&Effect::Changed) {
                "hook_changed_status_or_turn"
            } else {
                "hook_no_change"
            },
            record.state,
        );
        let watch = (frame.pid != 0
            && frame.created != 0
            && record.state != ClaudeState::Ended
            && record.process != Some(process))
        .then(|| {
            record.process = Some(process);
            process
        });
        record.prune(now, cfg.keep);
        persist(&cfg.records_dir(record.provider), record);
        Some(Applied {
            effects,
            watch,
            hook,
        })
    }
}

/// Whether the last thing in the main conversation of Claude Code's `transcript` is the user's
/// interruption, at `since` (unix milliseconds) or later. What Claude Code notes for itself
/// after it (the mode, the title) doesn't count, nor does a line still being written.
fn interrupted_since(transcript: &Path, since: u64) -> bool {
    interruption(transcript).is_some_and(|at| at >= since)
}

/// When the user interrupted Claude, if nothing followed in the main conversation.
fn interruption(transcript: &Path) -> Option<u64> {
    use std::io::{Read, Seek, SeekFrom};
    const TAIL: u64 = 64 * 1024;
    // Never wait on a pipe or a device.
    if !fs::metadata(transcript).ok()?.is_file() {
        return None;
    }
    let mut file = fs::File::open(transcript).ok()?;
    let start = file.metadata().ok()?.len().saturating_sub(TAIL);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.take(TAIL).read_to_end(&mut bytes).ok()?;
    let whole = bytes.iter().rposition(|b| *b == b'\n')?;
    for line in bytes[..whole].rsplit(|b| *b == b'\n') {
        // Only the tail's first line can be cut off: the conversation goes on before it.
        let entry: serde_json::Value = serde_json::from_slice(line).ok()?;
        let kind = entry["type"].as_str().unwrap_or_default();
        if !matches!(kind, "user" | "assistant") || entry["isSidechain"] == true {
            continue;
        }
        let interrupted = kind == "user"
            && (entry["message"]["content"].as_array()?.iter()).any(|part| {
                part["type"] == "text"
                    && matches!(
                        part["text"].as_str(),
                        Some(
                            "[Request interrupted by user]"
                                | "[Request interrupted by user for tool use]"
                        )
                    )
            });
        return (interrupted.then(|| entry["timestamp"].as_str()).flatten())
            .and_then(crate::clock::parse_utc);
    }
    None
}

/// `<dir>\<id>.json`.
fn record_file(dir: &Path, id: Uuid) -> PathBuf {
    dir.join(format!("{id}.json"))
}

/// Saves `record`, logging a failure.
fn persist(dir: &Path, record: &Record) {
    if let Err(e) = save(dir, record) {
        log::line(format!(
            "can't save the record of session {}: {e}",
            record.id
        ));
    }
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// Why nothing is queued for session `id`.
pub(crate) fn not_running(id: Uuid) -> String {
    format!("Session {id} is not a running Claude session")
}

/// Sets `record`'s carry-on count back to none, saving it if that changed it; whether it did.
fn reset(cfg: &ClaudeConfig, record: &mut Record) -> bool {
    if record.carry_ons == 0 {
        return false;
    }
    record.carry_ons = 0;
    persist(&cfg.records_dir(record.provider), record);
    true
}

/// The thread that serves the hook pipe and ticks, with a runtime of its own. Dropping it
/// stops it and waits for the thread (unless dropped on that thread).
struct Worker {
    stop: watch::Sender<bool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Worker {
    fn start(
        pipe: String,
        on_frame: hook::OnFrame,
        on_tick: Box<dyn Fn() + Send>,
    ) -> io::Result<Worker> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (stop, mut stopping) = watch::channel(false);
        let thread = thread::Builder::new()
            .name("vilicus-claude".into())
            .spawn(move || {
                runtime.block_on(async move {
                    // Never returns (a pipe that can't be served yet is tried again).
                    let serving = hook::serve(pipe, on_frame);
                    let ticking = async {
                        let mut every = tokio::time::interval(TICK);
                        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                        loop {
                            every.tick().await;
                            on_tick();
                        }
                    };
                    tokio::select! {
                        () = serving => {}
                        _ = ticking => {}
                        _ = stopping.wait_for(|stop| *stop) => {}
                    }
                });
                // Dropping the runtime closes the pipe.
            })?;
        Ok(Worker {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.send_replace(true);
        if let Some(thread) = self.thread.take()
            && thread.thread().id() != thread::current().id()
        {
            let _ = thread.join();
        }
    }
}

#[cfg(unix)]
pub(crate) fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

#[cfg(unix)]
pub(crate) fn process_running(pid: u32, created: u64) -> bool {
    crate::unix::process(pid)
        .is_some_and(|process| process.started == created && !matches!(process.state, b'Z' | b'X'))
}

#[cfg(unix)]
pub(crate) fn watch_process(pid: u32, created: u64, on_end: Box<dyn FnOnce() + Send>) -> bool {
    if !process_running(pid, created) {
        return false;
    }
    std::thread::Builder::new()
        .name("agent-watch".into())
        .spawn(move || {
            while process_running(pid, created) {
                std::thread::sleep(Duration::from_millis(500));
            }
            on_end();
        })
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_000_000;

    fn record() -> Record {
        Record::new(
            Uuid::from_u128(1),
            ClaudeRole::Worker,
            Some("Acme".into()),
            Some("Login".into()),
            NOW,
        )
    }

    fn frame(n: u128) -> Uuid {
        Uuid::from_u128(0x100 + n)
    }

    fn start() -> HookEvent {
        HookEvent::SessionStart {
            claude_session: "s1".into(),
            transcript: "C:/t.jsonl".into(),
            source: "startup".into(),
        }
    }

    fn prompt(text: &str) -> HookEvent {
        HookEvent::UserPromptSubmit {
            prompt: text.into(),
        }
    }

    fn stop(text: &str) -> HookEvent {
        HookEvent::Stop {
            reply: text.into(),
            background: None,
        }
    }

    fn note(kind: &str, message: &str) -> HookEvent {
        HookEvent::Notification {
            kind: kind.into(),
            message: message.into(),
        }
    }

    fn queued(n: u128, project: &str) -> Queued {
        Queued {
            id: Uuid::from_u128(n),
            from: MessageFrom::Controller {
                project: project.into(),
            },
            text: format!("message {n}"),
            at: NOW,
            retried: false,
        }
    }

    #[test]
    fn parse_reads_the_hook_event_name() {
        let json = |s: &str| serde_json::from_str::<serde_json::Value>(s).unwrap();
        assert_eq!(
            HookEvent::parse(&json(
                r#"{"hook_event_name":"SessionStart","session_id":"s","transcript_path":"t","cwd":"c","source":"clear","model":"m"}"#
            )),
            HookEvent::SessionStart {
                claude_session: "s".into(),
                transcript: "t".into(),
                source: "clear".into()
            }
        );
        assert_eq!(
            HookEvent::parse(&json(r#"{"hook_event_name":"Stop"}"#)),
            stop("")
        );
        // Captured from Claude Code 2.1.345: one background shell still running.
        assert_eq!(
            HookEvent::parse(&json(
                r#"{"hook_event_name":"Stop","stop_hook_active":false,"last_assistant_message":"STARTED","background_tasks":[{"id":"b1ax92k5a","type":"shell","status":"running","description":"Run sleep 15 then echo bg-done in background","command":"sleep 15; echo bg-done"}],"session_crons":[]}"#
            )),
            HookEvent::Stop {
                reply: "STARTED".into(),
                background: Some(true)
            }
        );
        // An explicit empty snapshot differs from none.
        assert_eq!(
            HookEvent::parse(&json(
                r#"{"hook_event_name":"Stop","last_assistant_message":"","background_tasks":[]}"#
            )),
            HookEvent::Stop {
                reply: "".into(),
                background: Some(false)
            }
        );
        assert_eq!(
            HookEvent::parse(&json(
                r#"{"hook_event_name":"Notification","message":"m","notification_type":"idle_prompt"}"#
            )),
            note("idle_prompt", "m")
        );
        assert_eq!(
            HookEvent::parse(&json(
                r#"{"hook_event_name":"SessionEnd","reason":"clear"}"#
            )),
            HookEvent::SessionEnd {
                reason: "clear".into()
            }
        );
        assert_eq!(
            HookEvent::parse(&json(
                r#"{"hook_event_name":"UserPromptSubmit","prompt":"hi"}"#
            )),
            prompt("hi")
        );
        assert_eq!(
            HookEvent::parse(&json(r#"{"hook_event_name":"PreToolUse"}"#)),
            HookEvent::Other
        );
        assert_eq!(HookEvent::parse(&json("[]")), HookEvent::Other);
    }

    #[test]
    fn start_prompt_stop() {
        let mut r = record();
        assert_eq!(r.state, ClaudeState::Starting);
        let fx = r.apply(frame(1), &start(), NOW + 1);
        assert_eq!(r.state, ClaudeState::Idle);
        assert!(fx.contains(&Effect::LeftStart) && fx.contains(&Effect::Changed));
        assert_eq!(
            (r.claude_session.as_str(), r.transcript.as_str()),
            ("s1", "C:/t.jsonl")
        );

        r.apply(frame(2), &prompt("hi"), NOW + 2);
        assert_eq!(r.state, ClaudeState::Working);
        assert_eq!(r.turns.len(), 1);
        assert_eq!(r.turns[0].prompt, "hi");
        assert_eq!(r.turns[0].from, MessageFrom::You { about: None });

        r.apply(frame(3), &stop("done"), NOW + 3);
        assert_eq!(r.state, ClaudeState::Idle);
        assert_eq!(r.completed, 1);
        assert_eq!(r.last_reply.as_deref(), Some("done"));
        assert_eq!(r.turns[0].reply.as_deref(), Some("done"));
        assert_eq!(r.turns[0].answered_at, Some(NOW + 3));
        assert_eq!(r.changed_at, NOW + 3);
        assert_eq!(r.info().turns, 1);
    }

    #[test]
    fn a_stop_without_an_open_turn_only_sets_idle() {
        let mut r = record();
        r.apply(frame(1), &stop("late"), NOW);
        assert_eq!(
            (r.state, r.completed, r.last_reply.clone()),
            (ClaudeState::Idle, 0, None)
        );
    }

    #[test]
    fn the_next_prompt_confirms_a_delivery() {
        let mut r = record();
        r.apply(frame(1), &start(), NOW);
        let message = queued(7, "Acme");
        r.delivering = Some(Delivering {
            message: message.clone(),
            typed_at: NOW,
            enter_sent: true,
            entered_at: None,
            held_since: None,
            held_for: 0,
        });
        let fx = r.apply(frame(2), &prompt(&clean_prompt(&message)), NOW + 5);
        assert!(fx.contains(&Effect::Delivered(message.clone())));
        assert!(r.delivering.is_none());
        assert_eq!(r.turns[0].from, message.from);
    }

    #[test]
    fn notifications_by_type() {
        let mut r = record();
        r.apply(frame(1), &start(), NOW);
        r.apply(frame(2), &prompt("x"), NOW);
        let fx = r.apply(
            frame(3),
            &note("permission_prompt", "Claude needs your permission"),
            NOW + 1,
        );
        assert!(fx.contains(&Effect::Waiting("Claude needs your permission".into())));
        assert_eq!(r.state, ClaudeState::Waiting);
        assert_eq!(
            r.info().waiting.as_deref(),
            Some("Claude needs your permission")
        );
        let fx = r.apply(frame(4), &note("idle_prompt", "waiting"), NOW + 2);
        assert_eq!(r.state, ClaudeState::Idle);
        assert!(fx.contains(&Effect::LeftWaiting));
        assert_eq!(r.info().waiting, None);
        let before = r.clone();
        let fx = r.apply(frame(5), &note("auth_success", "ok"), NOW + 3);
        assert!(fx.is_empty());
        assert_eq!(r.state, before.state);
        assert_eq!(r.changed_at, before.changed_at);
        for kind in [
            "elicitation_dialog",
            "elicitation_url_dialog",
            "agent_needs_input",
        ] {
            let fx = r.apply(Uuid::new_v4(), &note(kind, "q"), NOW + 4);
            assert!(fx.contains(&Effect::Waiting("q".into())), "{kind}");
            r.state = ClaudeState::Idle;
        }
    }

    #[test]
    fn leaving_waiting_by_a_stop_says_so() {
        let mut r = record();
        r.apply(frame(1), &start(), NOW);
        r.apply(frame(2), &note("permission_prompt", "m"), NOW);
        let fx = r.apply(frame(3), &stop("x"), NOW);
        assert!(fx.contains(&Effect::LeftWaiting));
        assert_eq!(r.waiting, None);
    }

    #[test]
    fn compaction_ends_no_turn() {
        let compact = HookEvent::SessionStart {
            claude_session: "s2".into(),
            transcript: "C:/t2.jsonl".into(),
            source: "compact".into(),
        };
        // Midway: still working, so nothing is typed into the turn.
        let cfg = typing();
        let mut r = idle();
        r.apply(frame(2), &prompt("build it"), NOW + 1);
        r.queue.push(queued(1, "Acme"));
        r.apply(frame(3), &compact, NOW + 2);
        assert_eq!(r.state, ClaudeState::Working);
        assert_eq!(r.claude_session, "s2");
        assert_eq!(r.transcript, "C:/t2.jsonl");
        assert_eq!(r.step(LATER, &cfg, false, true).0, None);
        r.apply(frame(4), &stop("built"), LATER);
        assert_eq!(r.turns.last().unwrap().reply.as_deref(), Some("built"));
        assert!(r.step(LATER + 1_000, &cfg, false, true).0.is_some());

        // `/compact` typed while idle, whether or not it was reported as a prompt.
        for command in [None, Some("/compact"), Some("/compact keep the plan")] {
            let mut r = idle();
            if let Some(command) = command {
                r.apply(frame(2), &prompt(command), NOW + 1);
            }
            r.apply(frame(3), &compact, NOW + 2);
            assert_eq!(r.state, ClaudeState::Idle, "{command:?}");
        }
        // It proves that Claude started.
        let mut r = record();
        assert!(
            r.apply(frame(1), &compact, NOW)
                .contains(&Effect::LeftStart)
        );
        assert_eq!(r.state, ClaudeState::Idle);
    }

    #[test]
    fn clear_ends_then_starts_again() {
        let mut r = record();
        r.apply(frame(1), &start(), NOW);
        let fx = r.apply(
            frame(2),
            &HookEvent::SessionEnd {
                reason: "clear".into(),
            },
            NOW + 1,
        );
        assert_eq!(r.state, ClaudeState::Ended);
        assert!(fx.contains(&Effect::Ended));
        let before = r.clone();
        assert!(r.apply(frame(3), &stop("x"), NOW + 2).is_empty());
        assert!(r.apply(frame(4), &prompt("x"), NOW + 2).is_empty());
        assert_eq!(r.state, ClaudeState::Ended);
        assert_eq!(
            (r.completed, r.turns.len()),
            (before.completed, before.turns.len())
        );
        let fx = r.apply(frame(5), &start(), NOW + 3);
        assert_eq!(r.state, ClaudeState::Idle);
        assert!(!fx.contains(&Effect::LeftStart));
    }

    #[test]
    fn a_clear_keeps_what_waits_and_a_real_end_fails_it() {
        let cfg = typing();
        let mut r = record();
        r.apply(frame(1), &start(), NOW);
        r.delivering = Some(Delivering {
            message: queued(1, "Acme"),
            typed_at: NOW,
            enter_sent: false,
            entered_at: None,
            held_since: None,
            held_for: 0,
        });
        r.queue = vec![queued(2, "Acme"), queued(3, "Acme")];
        let clear = HookEvent::SessionEnd {
            reason: "clear".into(),
        };
        let fx = r.apply(frame(2), &clear, NOW + 1);
        assert_eq!(r.state, ClaudeState::Ended);
        assert!(fx.contains(&Effect::Ended), "{fx:?}");
        assert!(
            !fx.iter().any(|e| matches!(e, Effect::Failed(..))),
            "{fx:?}"
        );
        assert_eq!((r.queue.len(), r.delivering.is_some()), (2, true));
        // Meanwhile its Enter waits: nothing goes into a session between its end and start.
        assert_eq!(r.step(NOW + 1000, &cfg, false, true).0, None);
        // The SessionStart that follows revives it, and the delivery goes on.
        r.apply(frame(3), &start(), NOW + 2);
        assert_eq!(r.state, ClaudeState::Idle);
        assert_eq!(r.step(NOW + 1000, &cfg, false, true).0, Some(Write::Enter));
        assert_eq!(r.queue.len(), 2);
        // Cleared again, and then Claude really ends (its process): what waits fails.
        r.apply(frame(4), &clear, NOW + 3);
        let failed: Vec<Effect> = (r.end(NOW + 4).into_iter())
            .filter(|e| matches!(e, Effect::Failed(..)))
            .collect();
        assert_eq!(
            failed,
            vec![
                Effect::Failed(queued(1, "Acme"), FailReason::Ended),
                Effect::Failed(queued(2, "Acme"), FailReason::Ended),
                Effect::Failed(queued(3, "Acme"), FailReason::Ended),
            ]
        );
        assert!(r.queue.is_empty() && r.delivering.is_none());
        assert!(r.end(NOW + 5).is_empty());
    }

    #[test]
    fn switching_the_conversation_with_resume_keeps_what_waits() {
        let cfg = typing();
        let mut r = idle();
        r.queue = vec![queued(1, "Acme"), queued(2, "Acme")];
        r.step(LATER, &cfg, false, true);
        let resume = HookEvent::SessionEnd {
            reason: "resume".into(),
        };
        let fx = r.apply(frame(2), &resume, LATER + 1);
        assert_eq!(fx, [Effect::Changed, Effect::Ended]);
        assert_eq!((r.queue.len(), r.delivering.is_some()), (1, true));
        let started = HookEvent::SessionStart {
            claude_session: "earlier".into(),
            transcript: "C:/earlier.jsonl".into(),
            source: "resume".into(),
        };
        r.apply(frame(3), &started, LATER + 2);
        assert_eq!(
            (r.state, r.claude_session.as_str()),
            (ClaudeState::Idle, "earlier")
        );
        assert_eq!(
            r.step(LATER + 1_000, &cfg, false, true).0,
            Some(Write::Enter)
        );
    }

    #[test]
    fn ending_fails_what_waits() {
        let mut r = record();
        r.apply(frame(1), &start(), NOW);
        r.delivering = Some(Delivering {
            message: queued(1, "Acme"),
            typed_at: NOW,
            enter_sent: false,
            entered_at: None,
            held_since: None,
            held_for: 0,
        });
        r.queue = vec![queued(2, "Acme"), queued(3, "Acme")];
        let failed: Vec<Effect> = r
            .end(NOW + 1)
            .into_iter()
            .filter(|e| matches!(e, Effect::Failed(..)))
            .collect();
        assert_eq!(
            failed,
            vec![
                Effect::Failed(queued(1, "Acme"), FailReason::Ended),
                Effect::Failed(queued(2, "Acme"), FailReason::Ended),
                Effect::Failed(queued(3, "Acme"), FailReason::Ended),
            ]
        );
        assert!(r.queue.is_empty() && r.delivering.is_none());
        assert_eq!(r.state, ClaudeState::Ended);
        assert!(r.end(NOW + 2).is_empty(), "ending twice does nothing");
    }

    #[test]
    fn stuck_once_after_60_s() {
        let mut r = record();
        let after = Duration::from_secs(60);
        assert!(r.tick(NOW + 59_999, after).is_empty());
        assert!(!r.stuck);
        let fx = r.tick(NOW + 60_000, after);
        assert!(fx.contains(&Effect::Stuck));
        assert!(r.stuck && r.info().stuck);
        assert!(r.tick(NOW + 61_000, after).is_empty());
        // A SessionStart clears it.
        r.apply(frame(1), &start(), NOW + 62_000);
        assert!(!r.stuck);
        assert!(
            r.tick(NOW + 200_000, after).is_empty(),
            "only while Starting"
        );
    }

    #[test]
    fn activity_clears_the_stuck_icon_without_a_start_hook() {
        for (event, expected) in [
            (prompt("hello"), ClaudeState::Working),
            (stop("done"), ClaudeState::Idle),
            (
                HookEvent::Notification {
                    kind: "permission_prompt".into(),
                    message: "Proceed?".into(),
                },
                ClaudeState::Waiting,
            ),
        ] {
            let mut r = record();
            r.tick(NOW + 60_000, Duration::from_secs(60));
            assert!(r.info().stuck);
            let fx = r.apply(frame(1), &event, NOW + 60_001);
            assert!(fx.contains(&Effect::Changed) && fx.contains(&Effect::LeftStart));
            assert_eq!(r.info().state, expected);
            assert!(!r.info().stuck);
            if expected == ClaudeState::Waiting {
                assert!(
                    fx.iter().position(|f| f == &Effect::LeftStart)
                        < fx.iter().position(|f| matches!(f, Effect::Waiting(_)))
                );
            }
        }
    }

    #[test]
    fn a_frame_applied_twice_counts_once() {
        let mut r = record();
        r.apply(frame(1), &start(), NOW);
        r.apply(frame(2), &prompt("x"), NOW);
        assert!(!r.apply(frame(3), &stop("y"), NOW).is_empty());
        assert!(r.apply(frame(3), &stop("y"), NOW + 1).is_empty());
        assert_eq!(r.completed, 1);
    }

    #[test]
    fn applied_keeps_the_newest_32() {
        let mut r = record();
        for n in 0..40 {
            r.apply(frame(n), &HookEvent::Other, NOW);
        }
        assert_eq!(r.applied.len(), 32);
        assert_eq!(r.applied.last(), Some(&frame(39)));
        assert_eq!(r.applied.first(), Some(&frame(8)));
    }

    #[test]
    fn long_text_is_capped() {
        let mut r = record();
        r.apply(frame(1), &prompt(&"é".repeat(40_000)), NOW);
        let p = &r.turns[0].prompt;
        assert!(p.len() <= 16 * 1024 && p.ends_with('…'));
        r.apply(frame(2), &stop(&"x".repeat(100 * 1024)), NOW);
        let reply = r.turns[0].reply.as_ref().unwrap();
        assert!(reply.len() <= 64 * 1024 && reply.ends_with('…'));
        assert_eq!(reply.len(), 64 * 1024);

        r.apply(frame(3), &prompt("q"), NOW);
        r.apply(frame(4), &stop("a\n\nb"), NOW);
        assert_eq!(r.last_reply.as_deref(), Some("a b"));
        r.apply(frame(5), &prompt("q"), NOW);
        r.apply(frame(6), &stop(&"y".repeat(400)), NOW);
        let last = r.last_reply.clone().unwrap();
        assert_eq!(last.chars().count(), 301);
        assert_eq!(last, format!("{}…", "y".repeat(300)));
    }

    #[test]
    fn a_queue_preview_is_at_most_80_characters() {
        let mut r = record();
        let mut q = queued(1, "Acme");
        q.text = format!("{}\n\n{}", "a".repeat(60), "b".repeat(60));
        r.queue.push(q);
        let p = &r.info().queued[0].preview;
        assert_eq!(p.chars().count(), 80);
        assert!(p.ends_with('…') && p.starts_with("aaa"));
    }

    #[test]
    fn prune_drops_turns_older_than_30_days() {
        let day = 24 * 3600 * 1000;
        let now = 100 * day;
        let mut r = record();
        for (i, age) in [31, 30, 1].into_iter().enumerate() {
            r.turns.push(Turn {
                prompt: format!("p{i}"),
                from: MessageFrom::Vilicus,
                reply: None,
                asked_at: now - age * day,
                answered_at: None,
            });
        }
        r.prune(now, Duration::from_secs(30 * 24 * 3600));
        let kept: Vec<&str> = r.turns.iter().map(|t| t.prompt.as_str()).collect();
        assert_eq!(kept, ["p1", "p2"]);
    }

    #[test]
    fn records_round_trip_through_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("claude");
        let mut r = record();
        r.apply(frame(1), &start(), NOW);
        r.apply(frame(2), &prompt("hi"), NOW);
        r.process = Some((42, 133_000_000_000_000_000));
        r.queue.push(queued(2, "Acme"));
        r.delivering = Some(Delivering {
            message: queued(1, "Acme"),
            typed_at: NOW + 4,
            enter_sent: true,
            entered_at: None,
            held_since: None,
            held_for: 0,
        });
        r.window_input = Some(Instant::now());
        save(&folder, &r).unwrap();
        let mut other = record();
        other.id = Uuid::from_u128(2);
        save(&folder, &other).unwrap();
        fs::write(folder.join("broken.json"), "{ nope").unwrap();
        fs::write(folder.join("note.txt"), "ignored").unwrap();

        let mut loaded = load_all(&folder);
        loaded.sort_by_key(|x| x.id);
        assert_eq!(loaded.len(), 2, "the broken file is skipped");
        let back = &loaded[0];
        assert_eq!(back.delivering, r.delivering);
        assert_eq!(back.window_input, None);
        let expected = Record {
            window_input: None,
            ..r
        };
        assert_eq!(*back, expected);
        assert!(load_all(&dir.path().join("missing")).is_empty());
    }

    #[test]
    fn replay_and_thread_replacement_trace_the_originating_event() {
        use opentelemetry_sdk::trace::InMemorySpanExporter;
        use serde_json::json;
        const TEST: &str =
            "claude::tests::replay_and_thread_replacement_trace_the_originating_event";
        if std::env::var_os("VILICUS_TEST_HOOK_TRACE").is_none() {
            assert!(
                crate::telemetry::otel::test_command(TEST)
                    .env("VILICUS_TEST_HOOK_TRACE", "1")
                    .status()
                    .unwrap()
                    .success()
            );
            return;
        }
        let exporter = InMemorySpanExporter::default();
        let _provider = crate::telemetry::test_tracing(exporter.clone(), None);
        let dir = tempfile::tempdir().unwrap();
        let cfg = ClaudeConfig::new(
            dir.path().into(),
            crate::channel::scratch_pipe_name("hooks"),
            "vilicus".into(),
        );
        let hub = crate::Hub::new(crate::HubConfig {
            claude: Some(cfg.clone()),
            ..Default::default()
        });
        let runtime = hub.claude().unwrap();
        // Keep the periodic tick from draining the spool before A's Stop.
        drop(lock(&runtime.worker).take());
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        for id in [a, b] {
            let mut r = Record::new(id, ClaudeRole::Worker, None, None, now_ms());
            if id == a {
                r.background_busy = true;
                r.state = ClaudeState::Idle;
            }
            lock(&runtime.state).records.insert(id, r);
        }
        let start = HookFrame {
            version: hook::HOOK_VERSION,
            frame: frame(1),
            session: b,
            pid: 0,
            created: 0,
            event: json!({"hook_event_name":"SessionStart","session_id":Uuid::new_v4(),"source":"startup"}),
        };
        hook::spool(&cfg.spool_dir(), &start).unwrap();
        hub.test_hook_event(
            a,
            json!({"hook_event_name":"Stop","last_assistant_message":"done","background_tasks":[]}),
        );
        let spans = exporter.get_finished_spans().unwrap();
        let attr = |s: &opentelemetry_sdk::trace::SpanData, k: &str| {
            s.attributes
                .iter()
                .find(|kv| kv.key.as_str() == k)
                .map(|kv| kv.value.to_string())
        };
        let child = spans
            .iter()
            .find(|s| {
                s.name == "vilicus.session.left_start"
                    && attr(s, "vilicus.session.id") == Some(b.to_string())
            })
            .unwrap();
        let parent = spans
            .iter()
            .find(|s| {
                s.span_context.span_id() == child.parent_span_id
                    && s.span_context.trace_id() == child.span_context.trace_id()
            })
            .unwrap();
        assert_eq!(parent.name, "vilicus.hook.apply");
        assert_eq!(attr(parent, "vilicus.session.id"), Some(b.to_string()));
        assert_eq!(
            attr(parent, "vilicus.frame.id"),
            Some(start.frame.to_string())
        );

        for end_first in [false, true] {
            let (id, old, new) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
            let mut r = Record::new(id, ClaudeRole::Worker, None, None, now_ms());
            r.provider = AgentProvider::Codex;
            r.codex = Some(Default::default());
            r.claude_session = old.to_string();
            r.state = ClaudeState::Idle;
            r.delivering = Some(Delivering {
                message: queued(1, "Acme"),
                typed_at: now_ms(),
                enter_sent: true,
                entered_at: None,
                held_since: None,
                held_for: 0,
            });
            lock(&runtime.state).records.insert(id, r);
            let send = |name, conversation: Uuid| {
                let pid = std::process::id();
                let event = json!({
                    "vilicus_codex_hook": true,
                    "hook_event_name": name,
                    "source": "clear",
                    "session_id": conversation,
                    "vilicus_hook_created": 30
                });
                hub.apply_hook(&HookFrame {
                    frame: Uuid::new_v4(),
                    session: id,
                    pid,
                    created: hook::process_created(pid).unwrap(),
                    event,
                    ..start.clone()
                })
                .unwrap();
            };
            if end_first {
                send("SessionEnd", old);
            }
            send("SessionStart", new);
            assert_eq!(runtime.conversation(id), Some(new));
            let spans = exporter.get_finished_spans().unwrap();
            let failed = spans
                .iter()
                .find(|s| {
                    s.name == "vilicus.message.failed"
                        && attr(s, "vilicus.session.id") == Some(id.to_string())
                })
                .unwrap();
            assert_eq!(attr(failed, "error.type").as_deref(), Some("ThreadEnded"));
            assert_eq!(
                attr(failed, "gen_ai.conversation.id"),
                Some(old.to_string())
            );
        }
    }

    #[test]
    fn codex_new_root_preserves_the_queue_and_rejects_old_starts() {
        let apply = |r: &mut Record, session: &str, name: &str, extra: serde_json::Value| {
            let mut input = serde_json::json!({
                "hook_event_name":name,"session_id":session,"turn_id":"turn","prompt":"doing work",
                "source":"startup","reason":"other","vilicus_hook_created":20
            });
            input
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let event = r
                .codex
                .as_mut()
                .unwrap()
                .decode(&input, &r.claude_session, r.state);
            r.apply(Uuid::new_v4(), &event, NOW + 10)
        };
        for end_hook in [false, true] {
            let mut record = record();
            record.provider = AgentProvider::Codex;
            record.codex = Some(Default::default());
            apply(&mut record, "first", "SessionStart", serde_json::json!({}));
            apply(
                &mut record,
                "first",
                "UserPromptSubmit",
                serde_json::json!({}),
            );
            record.queue.push(queued(2, "Acme"));
            record.delivering = Some(Delivering {
                message: queued(1, "Acme"),
                typed_at: NOW,
                enter_sent: true,
                entered_at: None,
                held_since: None,
                held_for: 0,
            });
            let mut effects = Vec::new();
            if end_hook {
                effects.extend(apply(
                    &mut record,
                    "first",
                    "SessionEnd",
                    serde_json::json!({}),
                ));
            }
            effects.extend(apply(
                &mut record,
                "second",
                "SessionStart",
                serde_json::json!({"source":"clear","vilicus_hook_created":30}),
            ));
            assert_eq!(record.state, ClaudeState::Idle);
            assert_eq!(record.claude_session, "second");
            assert_eq!(record.queue, [queued(2, "Acme")]);
            assert!(record.delivering.is_none());
            assert!(effects.contains(&Effect::Failed(queued(1, "Acme"), FailReason::ThreadEnded)));
            assert_eq!(record.turns[0].answered_at, Some(NOW + 10));
            assert_eq!(record.turns[0].reply, None);
            // Retired roots, older spooled starts and subagents stay excluded after reload.
            let mut record: Record =
                serde_json::from_slice(&serde_json::to_vec(&record).unwrap()).unwrap();
            for (id, extra) in [
                ("first", serde_json::json!({"vilicus_hook_created":50})),
                ("delayed", serde_json::json!({"vilicus_hook_created":25})),
                (
                    "child",
                    serde_json::json!({"vilicus_hook_created":50,"agent_id":"child"}),
                ),
            ] {
                assert!(apply(&mut record, id, "SessionStart", extra).is_empty());
                assert_eq!(record.claude_session, "second");
            }
            assert!(apply(&mut record, "first", "Stop", serde_json::json!({})).is_empty());
            apply(
                &mut record,
                "second",
                "UserPromptSubmit",
                serde_json::json!({}),
            );
            assert_eq!(record.state, ClaudeState::Working);
            assert_eq!(record.turns.len(), 2);
        }
    }

    #[test]
    fn idle_codex_controller_recovers_the_reply_and_releases_its_queue_after_restart() {
        let sandbox = tempfile::tempdir().unwrap();
        let cfg = ClaudeConfig::new(
            sandbox.path().join("claude"),
            "unused".into(),
            "vilicus".into(),
        );
        let rollout = sandbox.path().join("rollout-test-main.jsonl");
        let id = Uuid::new_v4();
        let pid = std::process::id();
        let frame = |name| HookFrame {
            version: hook::HOOK_VERSION,
            frame: Uuid::new_v4(),
            session: id,
            pid,
            created: hook::process_created(pid).unwrap(),
            event: serde_json::json!({"vilicus_codex_hook":true,"hook_event_name":name,
                "session_id":"main","source":"startup","turn_id":"t","prompt":"hello",
                "transcript_path":rollout,"last_assistant_message":"done"}),
        };
        let runtime = Claude::load(cfg.clone());
        runtime.create_for(
            AgentProvider::Codex,
            id,
            ClaudeRole::Controller,
            Some("Acme".into()),
            None,
            &ClaudeSpawn {
                skip_permissions: false,
                prompt: None,
                args: String::new(),
                from: None,
            },
        );
        let now = now_ms();
        for name in ["SessionStart", "UserPromptSubmit"] {
            runtime.apply(&frame(name), now).unwrap();
        }
        runtime
            .queue(
                id,
                MessageFrom::Vilicus,
                "next assignment".into(),
                Sender::Internal,
                false,
                now,
            )
            .unwrap();
        runtime.stop();
        fs::write(&rollout, b"{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"t\",\"last_agent_message\":\"done\"}}\n").unwrap();

        let restored = Claude::load(cfg.clone());
        let later = now + 5_000;
        let change = restored.codex_ready(id, (0, 0), later).unwrap();
        assert!(change.effects.contains(&Effect::Changed));
        assert_eq!(restored.state(id), Some(ClaudeState::Idle));
        restored.apply(&frame("Stop"), later).unwrap();
        let turns = &restored.turns(None, Some(id), None)[0].turns;
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].reply.as_deref(), Some("done"));
        let record = load_all(&cfg.records_dir(AgentProvider::Codex))
            .pop()
            .unwrap();
        assert_eq!(record.completed, 1);
        let deliveries = restored.deliver(
            later + millis(SETTLE),
            false,
            later,
            &HashMap::new(),
            |_, _| true,
        );
        assert_eq!(deliveries.len(), 1);
        assert_eq!(
            deliveries[0].write,
            Some((record.queue[0].id, Write::Paste(paste(&record.queue[0]))))
        );
    }

    /// Transcript lines as Claude Code 2.1.355 writes them.
    fn transcript_line(kind: &str, content: serde_json::Value, at: &str) -> String {
        serde_json::json!({"parentUuid":"p","isSidechain":false,"type":kind,
            "message":{"role":kind,"content":content},"timestamp":at})
        .to_string()
    }

    #[test]
    fn an_interruption_counts_only_as_the_conversations_latest_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let text = |text: &str| serde_json::json!([{"type":"text","text":text}]);
        let at = "2026-12-23T00:01:45.574Z";
        let ms = crate::clock::parse_utc(at).unwrap();
        let esc = transcript_line("user", text("[Request interrupted by user]"), at);
        let tool = transcript_line(
            "user",
            text("[Request interrupted by user for tool use]"),
            at,
        );
        let mode = r#"{"type":"mode","mode":"normal"}"#;
        let answer = transcript_line("assistant", text("Done."), at);
        let agent = answer.replace("\"isSidechain\":false", "\"isSidechain\":true");
        let interrupted = |lines: &[&str]| {
            fs::write(&path, lines.join("\n") + "\n").unwrap();
            interrupted_since(&path, ms)
        };
        assert!(interrupted(&[&answer, &esc, mode]));
        assert!(interrupted(&[&answer, &tool]));
        assert!(interrupted(&[&esc, &agent]), "a subagent's entry");
        assert!(!interrupted(&[&esc, &answer]), "Claude went on");
        assert!(!interrupted(&[&answer, mode]));
        // What a tool or a file says is no interruption, nor is a prompt that mentions one.
        let result =
            serde_json::json!([{"type":"tool_result","content":"[Request interrupted by user]"}]);
        assert!(!interrupted(&[&transcript_line("user", result, at)]));
        let mention = text("Why [Request interrupted by user]?");
        assert!(!interrupted(&[&transcript_line("user", mention, at)]));

        assert!(interrupted(&[&esc]));
        assert!(!interrupted_since(&path, ms + 1), "an earlier turn's");
        fs::write(&path, &esc).unwrap();
        assert!(!interrupted_since(&path, ms), "still being written");
        // Far back in a long transcript, whose tail starts inside a line.
        fs::write(
            &path,
            format!("{}\n{answer}\n{esc}\n{mode}\n", "x".repeat(200_000)),
        )
        .unwrap();
        assert!(interrupted_since(&path, ms));
        assert!(!interrupted_since(&dir.path().join("none"), ms));
    }

    #[test]
    fn an_interrupted_claude_turn_ends_without_a_hook() {
        let sandbox = tempfile::tempdir().unwrap();
        let cfg = ClaudeConfig::new(
            sandbox.path().join("claude"),
            "unused".into(),
            "vilicus".into(),
        );
        let transcript = sandbox.path().join("t.jsonl");
        let id = Uuid::new_v4();
        let runtime = Claude::load(cfg.clone());
        runtime.create_for(
            AgentProvider::Claude,
            id,
            ClaudeRole::Worker,
            None,
            None,
            &ClaudeSpawn {
                skip_permissions: false,
                prompt: None,
                args: String::new(),
                from: None,
            },
        );
        let at = "2026-12-23T00:01:45.574Z";
        let esc_at = crate::clock::parse_utc(at).unwrap();
        let hook = |name: &str, now| {
            let frame = HookFrame {
                version: hook::HOOK_VERSION,
                frame: Uuid::new_v4(),
                session: id,
                pid: 0,
                created: 0,
                event: serde_json::json!({"hook_event_name":name,"session_id":"s",
                    "source":"startup","transcript_path":transcript,"prompt":"go"}),
            };
            runtime.apply(&frame, now).unwrap();
        };
        hook("SessionStart", esc_at - 8_000);
        hook("UserPromptSubmit", esc_at - 7_000);
        let esc = serde_json::json!([{"type":"text","text":"[Request interrupted by user]"}]);
        fs::write(&transcript, transcript_line("user", esc, at) + "\n").unwrap();

        let changed = runtime.tick(esc_at + 100);
        assert_eq!(runtime.state(id), Some(ClaudeState::Idle));
        assert_eq!(changed.len(), 1);
        assert!(changed[0].1.effects.contains(&Effect::Changed));
        let saved = load_all(&cfg.records_dir(AgentProvider::Claude))
            .pop()
            .unwrap();
        assert_eq!(saved.state, ClaudeState::Idle);
        assert_eq!(saved.turns[0].answered_at, Some(esc_at + 100));
        assert_eq!(saved.turns[0].reply, None);

        // The next prompt works again, although the transcript still ends with the old Esc.
        hook("UserPromptSubmit", esc_at + 5_000);
        lock(&runtime.state)
            .records
            .get_mut(&id)
            .unwrap()
            .last_transcript_check = None;
        assert!(runtime.tick(esc_at + 5_100).is_empty());
        assert_eq!(runtime.state(id), Some(ClaudeState::Working));
    }

    #[test]
    fn codex_recovers_its_pending_approval_and_spooled_completion() {
        let sandbox = tempfile::tempdir().unwrap();
        let cfg = ClaudeConfig::new(
            sandbox.path().join("claude"),
            "unused".into(),
            PathBuf::from("vilicus.exe"),
        );
        let id = Uuid::new_v4();
        let pid = std::process::id();
        let frame = |name: &str| HookFrame {
            version: hook::HOOK_VERSION,
            frame: Uuid::new_v4(),
            session: id,
            pid,
            created: hook::process_created(pid).unwrap(),
            event: serde_json::json!({"vilicus_codex_hook":true,"hook_event_name":name,
                "session_id":"main","source":"startup","turn_id":"t","prompt":"hello",
                "tool_name":"Bash","last_assistant_message":"done"}),
        };
        let runtime = Claude::load(cfg.clone());
        runtime.create_for(
            AgentProvider::Codex,
            id,
            ClaudeRole::Worker,
            None,
            None,
            &ClaudeSpawn {
                skip_permissions: false,
                prompt: None,
                args: String::new(),
                from: None,
            },
        );
        for name in ["SessionStart", "UserPromptSubmit", "PermissionRequest"] {
            runtime.apply(&frame(name), now_ms()).unwrap();
        }
        assert_eq!(runtime.state(id), Some(ClaudeState::Waiting));
        runtime.stop();
        hook::spool(&cfg.spool_dir(), &frame("Stop")).unwrap();
        let restored = Claude::load(cfg);
        assert_eq!(restored.provider(id), Some(AgentProvider::Codex));
        assert_eq!(restored.state(id), Some(ClaudeState::Idle));
        let turns = &restored.turns(None, Some(id), None)[0].turns;
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].reply.as_deref(), Some("done"));
        // A delayed hook from this turn must not raise another attention entry.
        restored
            .apply(&frame("PermissionRequest"), now_ms())
            .unwrap();
        assert_eq!(restored.state(id), Some(ClaudeState::Idle));
    }

    #[test]
    fn the_hooks_file_registers_claude_events() {
        let exe = Path::new(r"C:\Program Files\Vilicus\vilicus.exe");
        let settings = hooks_settings(exe, &["hook".to_string()]);
        assert_eq!(settings.as_object().unwrap().len(), 1, "{settings}");
        let hooks = settings["hooks"].as_object().unwrap();
        let mut events: Vec<&str> = hooks.keys().map(String::as_str).collect();
        events.sort_unstable();
        assert_eq!(
            events,
            [
                "Notification",
                "PostToolBatch",
                "SessionEnd",
                "SessionStart",
                "Stop",
                "UserPromptSubmit"
            ]
        );
        for (event, groups) in hooks {
            assert_eq!(
                *groups,
                serde_json::json!([{"hooks": [{
                    "type": "command",
                    "command": r"C:\Program Files\Vilicus\vilicus.exe",
                    "args": ["hook"],
                    "timeout": 5
                }]}]),
                "{event}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn the_claude_command_quotes_paths() {
        let dir = std::path::PathBuf::from(r"C:\a b'c");
        let cfg = ClaudeConfig {
            claude_exe: dir.join("claude").to_string_lossy().into_owned(),
            ..ClaudeConfig::new(dir, "pipe".into(), "vilicus.exe".into())
        };
        assert_eq!(
            claude_command(&cfg, true, &[], "--model x"),
            r"& 'C:\a b''c\claude' --dangerously-skip-permissions --settings 'C:\a b''c\hooks.json' --model x"
        );
        // A role's extras are quoted one by one (PowerShell's typographic quotes doubled too);
        // no user arguments, no permissions skipped.
        let extras = ["--mcp-config".to_string(), r"C:\it’s\m.json".to_string()];
        assert_eq!(
            claude_command(&cfg, false, &extras, ""),
            r"& 'C:\a b''c\claude' --settings 'C:\a b''c\hooks.json' '--mcp-config' 'C:\it’’s\m.json'"
        );
    }

    fn typing() -> ClaudeConfig {
        ClaudeConfig::new(PathBuf::from("unused"), "pipe".into(), "vilicus.exe".into())
    }

    /// A worker of Acme, idle since `NOW`.
    fn idle() -> Record {
        let mut r = record();
        r.apply(frame(1), &start(), NOW);
        r
    }

    /// Long after `NOW`: settled, nothing held.
    const LATER: u64 = NOW + 120_000;

    fn pasted(text: &str) -> Option<Write> {
        Some(Write::Paste(
            format!("\x1b[200~{text}\x1b[201~").into_bytes(),
        ))
    }

    fn vilicus(n: u128, text: &str) -> Queued {
        Queued {
            id: Uuid::from_u128(n),
            from: MessageFrom::Vilicus,
            text: text.into(),
            at: NOW,
            retried: false,
        }
    }

    #[test]
    fn a_message_goes_once_claude_has_been_idle_a_moment() {
        let cfg = typing();
        let nothing = (None, Vec::new());
        let mut r = record();
        r.queue.push(queued(1, "Acme"));
        assert_eq!(
            r.step(LATER, &cfg, false, true),
            nothing,
            "not while starting"
        );
        r.apply(frame(1), &start(), NOW);
        let settled = NOW + millis(SETTLE);
        assert_eq!(r.step(settled - 1, &cfg, false, true), nothing);
        assert_eq!(
            r.step(settled, &cfg, false, false),
            nothing,
            "nowhere to type it"
        );
        let (write, fx) = r.step(settled, &cfg, false, true);
        assert_eq!(write, pasted("[Acme controller] message 1"));
        assert_eq!(fx, vec![Effect::Changed]);
        assert!(r.queue.is_empty());
        assert_eq!(
            r.delivering,
            Some(Delivering {
                message: queued(1, "Acme"),
                typed_at: settled,
                enter_sent: false,
                entered_at: None,
                held_since: None,
                held_for: 0,
            })
        );
    }

    #[test]
    fn enter_follows_the_paste_and_an_unconfirmed_message_fails_once() {
        let cfg = typing();
        let nothing = (None, Vec::new());
        let mut r = idle();
        r.queue.push(queued(1, "Acme"));
        r.step(LATER, &cfg, false, true);
        let t = LATER;
        assert_eq!(r.step(t + 399, &cfg, false, true), nothing);
        assert_eq!(
            r.step(t + 400, &cfg, false, false),
            nothing,
            "the Enter waits for its session"
        );
        assert_eq!(
            r.step(t + 400, &cfg, false, true),
            (Some(Write::Enter), Vec::new())
        );
        assert!(r.delivering.as_ref().unwrap().enter_sent);
        assert_eq!(r.step(t + 450, &cfg, false, true), nothing, "one Enter");
        assert_eq!(r.step(t + 15_399, &cfg, false, true), nothing);
        assert_eq!(
            r.step(t + 15_400, &cfg, false, true),
            (
                None,
                vec![
                    Effect::Changed,
                    Effect::Failed(queued(1, "Acme"), FailReason::UnconfirmedDraft)
                ]
            )
        );
        assert!(r.unconfirmed_draft && r.queue.is_empty());
        assert_eq!(r.delivering.as_ref().unwrap().message, queued(1, "Acme"));
        assert_eq!(
            r.step(t + 20_000, &cfg, false, true),
            nothing,
            "never typed again"
        );
    }

    /// Pastes `message` and sends its Enter: the record is waiting for its UserPromptSubmit.
    fn entered(r: &mut Record, message: Queued, from: u64) -> u64 {
        let cfg = typing();
        r.queue.push(message);
        r.step(from, &cfg, false, true);
        let enter_at = from
            + r.delivering
                .as_ref()
                .unwrap()
                .message
                .paste_gap_ms(cfg.paste_gap);
        assert_eq!(r.step(enter_at, &cfg, false, true).0, Some(Write::Enter));
        enter_at + 1
    }

    /// Claude Code's wrapper around a large paste, as it submits it.
    fn wrapped(id: &str, body: &str) -> String {
        format!("\n\n<pasted_content id=\"{id}\">\n{body}\n</pasted_content id=\"{id}\">\n")
    }

    #[test]
    fn a_paste_submitted_inside_one_pasted_content_wrapper_is_delivered() {
        let mut r = idle();
        r.apply(frame(2), &prompt(&wrapped("5b82", "notes")), NOW + 1);
        assert_eq!(
            r.turns.last().unwrap().from,
            MessageFrom::You { about: None },
            "typed input stays the user's"
        );
        r.apply(frame(3), &stop("Done"), NOW + 2);
        let message = queued(1, "Acme");
        let at = entered(&mut r, message.clone(), LATER);
        let submitted = wrapped("5b82", &clean_prompt(&message));
        assert_eq!(
            r.apply(frame(4), &prompt(&submitted), at),
            vec![Effect::Changed, Effect::Delivered(message.clone())]
        );
        assert_eq!(r.turns.last().unwrap().from, message.from);
        assert_eq!(r.turns.last().unwrap().prompt, submitted);

        r.apply(frame(5), &stop("Done"), at + 1);
        let mut message = queued(2, "Acme");
        message.text = "Quote <pasted_content id=\"a1\">x</pasted_content id=\"a1\">".into();
        let at = entered(&mut r, message.clone(), at + LATER);
        let submitted = wrapped("c3", &clean_prompt(&message));
        assert_eq!(
            r.apply(frame(6), &prompt(&submitted), at),
            vec![Effect::Changed, Effect::Delivered(message)],
            "a message that quotes the tag"
        );
    }

    #[test]
    fn only_an_exact_single_wrapper_confirms_a_paste() {
        let message = queued(1, "Acme");
        let body = clean_prompt(&message);
        let other = clean_prompt(&queued(2, "Acme"));
        for submitted in [
            format!("\\{}", wrapped("5b82", &body)),
            format!("typed {}", wrapped("5b82", &body)),
            format!("{}typed", wrapped("5b82", &body)),
            format!("{}{}", wrapped("5b82", &body), wrapped("5b83", &other)),
            wrapped(
                "5b82",
                &format!(
                    "{body}\n</pasted_content id=\"5b82\">\n<pasted_content id=\"5b82\">\n{other}"
                ),
            ),
            format!("\n<pasted_content id=\"5b82\">\n{body}\n</pasted_content id=\"5b83\">\n"),
            wrapped("5b82", &other),
            wrapped("5b82", &format!("{body} and more")),
            wrapped("", &body),
        ] {
            let mut r = idle();
            let at = entered(&mut r, message.clone(), LATER);
            assert_eq!(
                r.apply(frame(4), &prompt(&submitted), at),
                vec![
                    Effect::Changed,
                    Effect::Failed(message.clone(), FailReason::SubmitMismatch)
                ],
                "{submitted:?}"
            );
            assert_eq!(r.turns.last().unwrap().from, MessageFrom::Unknown);
        }
    }

    /// Issue #44. Observed with a real Claude Code 2.1.345: a bracketed paste of
    /// `"[Synthetic controller] synthetic schedule check "` (48 characters) was submitted as the same
    /// text without its final space (47 characters). A trailing two spaces, tab, `" \n"` and `"\n\n"`
    /// were dropped the same way. Claude Code trims whitespace off the end of the whole prompt only:
    /// leading spaces, doubled spaces and trailing spaces on inner lines reached the hook as typed.
    #[test]
    fn a_scheduled_prompt_whose_trailing_space_claude_dropped_is_delivered() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = ClaudeConfig::new(dir.path().into(), "unused".into(), "vilicus".into());
        let record = idle();
        let id = record.id;
        save(&cfg.records_dir(record.provider), &record).unwrap();
        let runtime = Claude::load(cfg);
        let from = MessageFrom::Controller {
            project: "Acme".into(),
        };
        let saved = "synthetic schedule check ";
        let queued = runtime
            .queue(
                id,
                from.clone(),
                saved.into(),
                Sender::Scheduled,
                false,
                LATER,
            )
            .unwrap();
        let tick = |at| runtime.deliver(at, false, at, &HashMap::new(), |_, _| true);
        let typed = "[Acme controller] synthetic schedule check ";
        assert_eq!(
            tick(LATER)[0].write,
            pasted(typed).map(|w| (queued, w)),
            "the paste keeps the final space"
        );
        assert_eq!(tick(LATER + 400)[0].write, Some((queued, Write::Enter)));
        let submitted = typed.trim_end();
        assert_eq!(submitted.len() + 1, typed.len());
        let submit = HookFrame {
            version: hook::HOOK_VERSION,
            frame: Uuid::new_v4(),
            session: id,
            pid: 0,
            created: 0,
            event: serde_json::json!({"hook_event_name":"UserPromptSubmit","prompt":submitted}),
        };
        let changes = runtime.apply(&submit, LATER + 500).unwrap();
        let effects = &changes[0].1.effects;
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::Delivered(m) if m.id == queued)),
            "{effects:?}"
        );
        let turns = &runtime.turns(None, Some(id), None)[0].turns;
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].from, from);
        assert_eq!(turns[0].prompt, submitted);
        let trace = runtime
            .diagnostics(id, &vilicus_protocol::DiagnosticScope::Root)
            .unwrap();
        assert!(
            trace
                .events
                .iter()
                .any(|e| e.stage == "submit_confirmed" && e.message_id == Some(queued))
        );
    }

    #[test]
    fn only_trailing_whitespace_of_the_whole_prompt_may_be_missing() {
        let message = |text: &str| Queued {
            text: text.into(),
            ..queued(1, "Acme")
        };
        let tag = "[Acme controller] ";
        for (saved, submitted) in [
            ("check ", "check"),
            ("check  ", "check"),
            ("check\t", "check"),
            ("check \n", "check"),
            ("check\n\n", "check"),
            ("first \nsecond ", "first \nsecond"),
            ("check ", "check "),
        ] {
            let mut r = idle();
            let message = message(saved);
            let at = entered(&mut r, message.clone(), LATER);
            let submitted = format!("{tag}{submitted}");
            assert_eq!(
                r.apply(frame(4), &prompt(&submitted), at),
                vec![Effect::Changed, Effect::Delivered(message.clone())],
                "{saved:?} as {submitted:?}"
            );
            assert_eq!(r.turns.last().unwrap().from, message.from);
        }
        for (saved, submitted) in [
            ("first \nsecond ", "first\nsecond"),
            ("check ", "chec"),
            ("check ", "check more"),
            ("check ", "check  "),
            ("check", "check "),
            ("a  b ", "a b"),
            ("check ", "Check"),
            ("check\u{a0}", "check"),
            ("check\u{3000}", "check"),
            ("check \u{2028}", "check"),
        ] {
            let mut r = idle();
            let message = message(saved);
            let at = entered(&mut r, message.clone(), LATER);
            let submitted = format!("{tag}{submitted}");
            assert_eq!(
                r.apply(frame(4), &prompt(&submitted), at),
                vec![
                    Effect::Changed,
                    Effect::Failed(message.clone(), FailReason::SubmitMismatch)
                ],
                "{saved:?} as {submitted:?}"
            );
            assert_eq!(r.turns.last().unwrap().from, MessageFrom::Unknown);
        }
        let mut r = idle();
        let message = message("check ");
        let at = entered(&mut r, message.clone(), LATER);
        assert_eq!(
            r.apply(frame(4), &prompt("check"), at),
            vec![
                Effect::Changed,
                Effect::Failed(message, FailReason::SubmitMismatch)
            ],
            "the tag is not whitespace"
        );
    }

    #[test]
    fn an_unsubmitted_followup_keeps_the_worker_open_until_its_reply() {
        let cfg = typing();
        let mut r = idle();
        r.close_on_completion = true;
        r.apply(frame(2), &prompt("First"), NOW + 1);
        r.apply(frame(3), &stop("Done"), NOW + 2);
        assert!(r.finished_assignment(LATER, true, cfg.hold_after_input));
        r.queue.push(queued(1, "Acme"));
        r.step(LATER, &cfg, false, true);
        r.step(LATER + 400, &cfg, false, true);
        let timeout = LATER + 15_400;
        r.step(timeout, &cfg, false, true);
        assert!(!r.finished_assignment(timeout, true, cfg.hold_after_input));
        r.apply(frame(4), &prompt("Follow-up"), timeout + 1);
        r.apply(frame(5), &stop("Done too"), timeout + 2);
        assert!(r.finished_assignment(timeout + 3_002, true, cfg.hold_after_input));
    }

    /// A Stop as Claude Code 2.1.345 writes it, with the given ids in `background_tasks`.
    fn stop_with_background(reply: &str, tasks: &[(&str, &str)]) -> HookEvent {
        let tasks: Vec<_> = tasks
            .iter()
            .map(|(id, kind)| {
                serde_json::json!({
                    "id": id, "type": kind, "status": "running",
                    "description": "Synthetic background task",
                })
            })
            .collect();
        HookEvent::parse(&serde_json::json!({
            "hook_event_name": "Stop",
            "stop_hook_active": false,
            "last_assistant_message": reply,
            "background_tasks": tasks,
            "session_crons": [],
        }))
    }

    /// The prompt Claude Code submits itself when a background task ends.
    fn task_notification(id: &str) -> HookEvent {
        prompt(&format!(
            "<task-notification>\n<task-id>{id}</task-id>\n<status>completed</status>\n\
             <summary>Background command \"Synthetic\" completed (exit code 0)</summary>\n\
             </task-notification>"
        ))
    }

    /// A close-on-completion worker that took its assignment and replied with background
    /// tasks still running.
    fn worker_with_background(tasks: &[(&str, &str)]) -> Record {
        let mut r = idle();
        r.close_on_completion = true;
        r.apply(frame(2), &prompt("Review the open items"), NOW + 1);
        r.apply(
            frame(3),
            &stop_with_background("Background reviews started", tasks),
            NOW + 2,
        );
        r
    }

    #[test]
    fn a_turn_claude_starts_itself_leaves_the_pasted_draft_for_later() {
        let cfg = typing();
        let own_turns = [
            task_notification("b1"),
            // Such as a scheduled task of the session.
            prompt("check the build again"),
        ];
        for own_turn in own_turns {
            let mut r = idle();
            r.queue = vec![queued(1, "Acme"), queued(2, "Acme")];
            assert!(matches!(
                r.step(LATER, &cfg, false, true).0,
                Some(Write::Paste(_))
            ));
            // Before the Enter: no Enter goes into the running turn, however long it takes.
            assert_eq!(r.apply(frame(2), &own_turn, LATER + 1), [Effect::Changed]);
            assert_eq!(r.turns.last().unwrap().from, MessageFrom::Unknown);
            for at in [LATER + 1_000, LATER + 600_000] {
                assert_eq!(r.step(at, &cfg, false, true), (None, vec![]));
            }
            // Nor does it answer a question of that turn.
            r.apply(frame(3), &note("permission_prompt", "m"), LATER + 600_001);
            assert_eq!(r.step(LATER + 600_002, &cfg, false, true), (None, vec![]));
            // Idle again, the draft is submitted alone, with the whole time to confirm it.
            let idle_at = LATER + 700_000;
            r.apply(frame(4), &stop("done"), idle_at);
            assert_eq!(r.step(idle_at + 1, &cfg, false, true).0, Some(Write::Enter));
            assert_eq!(r.step(idle_at + 14_000, &cfg, false, true), (None, vec![]));
            let submitted = prompt(&clean_prompt(&queued(1, "Acme")));
            assert_eq!(
                r.apply(frame(5), &submitted, idle_at + 14_001),
                [Effect::Changed, Effect::Delivered(queued(1, "Acme"))]
            );
            assert_eq!(r.queue, [queued(2, "Acme")]);
        }
    }

    #[test]
    fn a_task_notification_settles_neither_a_submit_nor_a_draft() {
        let cfg = typing();
        // Between the Enter and its own submit.
        let mut r = idle();
        let at = entered(&mut r, queued(1, "Acme"), LATER);
        assert_eq!(
            r.apply(frame(2), &task_notification("b1"), at),
            [Effect::Changed]
        );
        let submitted = prompt(&clean_prompt(&queued(1, "Acme")));
        assert_eq!(
            r.apply(frame(3), &submitted, at + 1),
            [Effect::Changed, Effect::Delivered(queued(1, "Acme"))]
        );
        // A draft left to the user stays theirs: nothing is typed behind it.
        let mut r = idle();
        let at = entered(&mut r, queued(1, "Acme"), LATER) + 60_000;
        let (_, fx) = r.step(at, &cfg, false, true);
        assert!(fx.contains(&Effect::Failed(
            queued(1, "Acme"),
            FailReason::UnconfirmedDraft
        )));
        r.queue.push(queued(2, "Acme"));
        r.apply(frame(2), &task_notification("b1"), at + 1);
        r.apply(frame(3), &stop("done"), at + 2);
        assert_eq!(r.step(at + 60_000, &cfg, false, true), (None, vec![]));
        // Their submit releases it.
        r.apply(frame(4), &prompt("edited"), at + 70_000);
        r.apply(frame(5), &stop("done"), at + 70_001);
        assert!(r.step(at + 80_000, &cfg, false, true).0.is_some());
    }

    #[test]
    fn a_draft_the_user_submits_before_the_enter_fails_without_a_hold() {
        let cfg = typing();
        let mut r = idle();
        r.queue = vec![queued(1, "Acme")];
        r.step(LATER, &cfg, false, true);
        r.window_input = Some(Instant::now());
        let mixed = format!("{} and more", clean_prompt(&queued(1, "Acme")));
        assert_eq!(
            r.apply(frame(2), &prompt(&mixed), LATER + 1),
            [
                Effect::Changed,
                Effect::Failed(queued(1, "Acme"), FailReason::SubmitMismatch)
            ]
        );
        assert!(!r.unconfirmed_draft && r.delivering.is_none());
    }

    #[test]
    fn a_worker_with_running_background_tasks_stays_open() {
        let cfg = typing();
        let r = worker_with_background(&[("b1ax92k5a", "shell"), ("a2203479", "subagent")]);
        assert_eq!(r.state, ClaudeState::Idle);
        assert!(!r.finished_assignment(NOW + 3_002, true, cfg.hold_after_input));
        assert!(!r.finished_assignment(LATER, true, cfg.hold_after_input));
        // Kept across a restart of the background part.
        let back: Record = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert!(!back.finished_assignment(LATER, true, cfg.hold_after_input));
    }

    #[test]
    fn a_worker_closes_after_the_follow_up_to_its_last_background_task() {
        let cfg = typing();
        let mut r = worker_with_background(&[("b97tsll35", "shell"), ("b9swdqa7k", "shell")]);
        // The first task ends: its notification turn still reports the other one.
        r.apply(frame(4), &task_notification("b97tsll35"), LATER);
        assert_eq!(r.state, ClaudeState::Working);
        assert!(!r.finished_assignment(LATER + 3_002, true, cfg.hold_after_input));
        r.apply(
            frame(5),
            &stop_with_background("FOLLOWUP", &[("b9swdqa7k", "shell")]),
            LATER + 1,
        );
        assert!(!r.finished_assignment(LATER + 60_000, true, cfg.hold_after_input));
        // The last one ends: the follow-up turn runs and the worker is finished.
        r.apply(frame(6), &task_notification("b9swdqa7k"), LATER + 70_000);
        assert!(!r.finished_assignment(LATER + 80_000, true, cfg.hold_after_input));
        r.apply(
            frame(7),
            &stop_with_background("All reviews done", &[]),
            LATER + 80_001,
        );
        assert_eq!(
            r.turns.last().unwrap().reply.as_deref(),
            Some("All reviews done")
        );
        assert!(!r.finished_assignment(LATER + 80_002, true, cfg.hold_after_input));
        assert!(r.finished_assignment(LATER + 83_001, true, cfg.hold_after_input));
    }

    #[test]
    fn a_worker_without_background_tasks_still_closes() {
        let cfg = typing();
        // Claude Code reports no background tasks, or a build that has no such field.
        let r = worker_with_background(&[]);
        assert!(r.finished_assignment(NOW + 3_002, true, cfg.hold_after_input));
        let mut r = idle();
        r.close_on_completion = true;
        r.apply(frame(2), &prompt("Assignment"), NOW + 1);
        r.apply(frame(3), &stop("Done"), NOW + 2);
        assert!(r.finished_assignment(NOW + 3_002, true, cfg.hold_after_input));
        // Its process ended: background tasks ended with it.
        let mut r = worker_with_background(&[("b1", "shell")]);
        r.apply(
            frame(4),
            &HookEvent::SessionEnd {
                reason: "other".into(),
            },
            NOW + 3,
        );
        assert_eq!(r.state, ClaudeState::Ended);
        assert!(r.finished_assignment(NOW + 3_003, true, cfg.hold_after_input));
    }

    #[test]
    fn a_stop_without_a_snapshot_keeps_a_busy_worker_open() {
        let cfg = typing();
        let mut r = worker_with_background(&[("b1", "shell")]);
        // A follow-up whose Stop carries no snapshot (the task registry out of reach): it
        // says nothing about the task, so the worker stays busy.
        r.apply(frame(4), &task_notification("b1"), LATER);
        r.apply(frame(5), &stop("FOLLOWUP"), LATER + 1);
        assert!(!r.finished_assignment(LATER + 60_000, true, cfg.hold_after_input));
        // The next snapshot lists none: it is finished.
        r.apply(frame(6), &prompt("Anything left?"), LATER + 70_000);
        r.apply(frame(7), &stop_with_background("No", &[]), LATER + 70_001);
        assert!(r.finished_assignment(LATER + 73_001, true, cfg.hold_after_input));
    }

    #[test]
    fn an_explicit_empty_snapshot_releases_a_busy_worker() {
        let cfg = typing();
        let mut r = worker_with_background(&[("b1", "shell")]);
        // Killed from Claude Code's task list, say: the next Stop lists none.
        r.apply(frame(4), &prompt("Carry on"), NOW + 10);
        r.apply(frame(5), &stop_with_background("Done", &[]), NOW + 11);
        assert!(r.finished_assignment(NOW + 3_011, true, cfg.hold_after_input));
    }

    #[test]
    fn a_live_stop_cannot_overtake_a_spooled_background_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = ClaudeConfig::new(dir.path().into(), "unused".into(), "vilicus".into());
        let runtime = Claude::load(cfg.clone());
        let worker = worker_with_background(&[("b1", "shell")]);
        let id = worker.id;
        lock(&runtime.state).records.insert(id, worker);
        let HookEvent::UserPromptSubmit { prompt } = task_notification("b1") else {
            unreachable!()
        };
        let submit = HookFrame {
            version: hook::HOOK_VERSION,
            frame: frame(4),
            session: id,
            pid: 0,
            created: 0,
            event: serde_json::json!({"hook_event_name":"UserPromptSubmit","prompt":prompt}),
        };
        let stop = HookFrame {
            frame: frame(5),
            event: serde_json::json!({"hook_event_name":"Stop","last_assistant_message":"Done",
                                     "background_tasks":[]}),
            ..submit.clone()
        };
        hook::spool(&cfg.spool_dir(), &submit).unwrap();
        // The pipe recovered before the next spool tick.
        runtime.apply(&stop, LATER).unwrap();
        assert!(
            runtime
                .claim_finished_worker(id, true, LATER + 2_999)
                .is_none()
        );
        runtime.tick(LATER + 3_000);
        let turns = &runtime.turns(None, Some(id), None)[0].turns;
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[1].prompt, prompt);
        assert_eq!(turns[1].reply.as_deref(), Some("Done"));
        assert!(
            runtime
                .claim_finished_worker(id, true, LATER + 3_000)
                .is_some()
        );
    }

    #[test]
    fn an_unmatched_stop_cannot_release_a_busy_worker() {
        let mut r = worker_with_background(&[("b1", "shell")]);
        r.apply(frame(4), &stop_with_background("Unmatched", &[]), LATER);
        assert!(!r.finished_assignment(LATER + 60_000, true, typing().hold_after_input));
        r.apply(frame(5), &task_notification("b1"), LATER + 60_001);
        r.apply(frame(6), &stop_with_background("Done", &[]), LATER + 60_002);
        assert!(r.finished_assignment(LATER + 63_002, true, typing().hold_after_input));
    }

    #[test]
    fn the_supervisors_claim_waits_for_background_tasks_and_traces_the_close() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = ClaudeConfig::new(dir.path().into(), "unused".into(), "vilicus".into());
        let runtime = Claude::load(cfg.clone());
        let worker = worker_with_background(&[("b1", "shell")]);
        let id = worker.id;
        lock(&runtime.state).records.insert(id, worker);
        assert!(runtime.claim_finished_worker(id, true, LATER).is_none());
        let stages = || -> Vec<String> {
            let events = crate::diagnostics::read(&cfg.diagnostics_dir(), id).unwrap();
            events.into_iter().map(|e| e.stage).collect()
        };
        assert!(stages().is_empty());
        {
            let mut state = lock(&runtime.state);
            let record = state.records.get_mut(&id).unwrap();
            record.apply(frame(4), &task_notification("b1"), LATER);
            record.apply(frame(5), &stop_with_background("Done", &[]), LATER + 1);
        }
        assert!(runtime.claim_finished_worker(id, true, LATER + 2).is_none());
        let effects = runtime.claim_finished_worker(id, true, LATER + 3_001);
        assert!(effects.is_some_and(|fx| fx.contains(&Effect::Ended)));
        assert_eq!(stages(), ["supervisor_auto_close"]);
        assert_eq!(runtime.state(id), Some(ClaudeState::Ended));
    }

    #[cfg(windows)]
    #[test]
    fn a_long_worker_assignment_gets_time_to_drain_before_enter_and_confirmation() {
        let cfg = typing();
        let body = "Review this item.\n".repeat(900);
        for provider in [AgentProvider::Claude, AgentProvider::Codex] {
            let mut r = idle();
            r.provider = provider;
            let mut message = queued(1, "Acme");
            message.text.clone_from(&body);
            r.queue.push(message.clone());
            assert!(matches!(
                r.step(LATER, &cfg, false, true).0,
                Some(Write::Paste(_))
            ));
            // A 16 KiB paste can still be draining when the old confirmation deadline expires.
            assert_eq!(r.step(LATER + 16_000, &cfg, false, true), (None, vec![]));
            let ready = LATER + message.paste_gap_ms(cfg.paste_gap);
            assert_eq!(r.step(ready, &cfg, false, true).0, Some(Write::Enter));
            assert_eq!(r.step(ready + 200, &cfg, false, true), (None, vec![]));
            assert!(
                r.apply(frame(2), &prompt(&clean_prompt(&message)), ready + 201)
                    .contains(&Effect::Delivered(message))
            );
        }
    }

    #[test]
    #[cfg(windows)]
    fn codex_acknowledges_three_reports_after_stop_when_display_punctuation_is_missing() {
        let cfg = typing();
        let mut r = idle();
        r.provider = AgentProvider::Codex;
        r.role = ClaudeRole::Controller;
        r.apply(frame(2), &prompt("Review work"), NOW + 1);
        r.apply(frame(3), &stop("Ready"), NOW + 2);
        let quote = "版本 42 ".repeat(50);
        let report = vilicus(
            1,
            &format!("Acme · \"Release\" (Box, c2a0) finished: {quote}…"),
        );
        r.queue.extend([
            report,
            vilicus(2, "Acme · \"Build\" (Box, 1982) ended"),
            vilicus(3, "Acme · problem: Disk · full"),
        ]);
        let expected = r
            .queue
            .iter()
            .map(clean_prompt)
            .collect::<Vec<_>>()
            .join("\n");
        let submitted = format!(
            "[Vilicus] Acme  \"Release\" (Box, c2a0) finished: {}\n[Vilicus] Acme  \"Build\" (Box, 1982) ended\n[Vilicus] Acme  problem: Disk · full",
            quote.trim_end()
        );
        assert_eq!(r.step(LATER, &cfg, false, true).0, pasted(&expected));
        let batch = r.delivering.as_ref().unwrap().message.clone();
        let enter_at = LATER + batch.paste_gap_ms(cfg.paste_gap);
        assert_eq!(r.step(enter_at, &cfg, false, true).0, Some(Write::Enter));
        let at = enter_at + 1;
        assert_eq!(
            r.apply(frame(4), &prompt(&submitted), at),
            vec![Effect::Changed, Effect::Delivered(batch)]
        );
        assert_eq!(r.turns.last().unwrap().from, MessageFrom::Vilicus);
        assert_eq!(r.turns.last().unwrap().prompt, submitted);
        assert!(r.apply(frame(4), &prompt(&submitted), at + 2).is_empty());
        assert_eq!(r.turns.len(), 2);
        assert!(!r.holds_messages());
        assert_eq!(r.step(at + 15_000, &cfg, false, true), (None, vec![]));
    }

    #[test]
    #[cfg(windows)]
    fn codex_matches_the_entire_report_batch_and_preserves_its_content() {
        let first = "Acme · \"Tâche\" (Box, c2a0) finished: 3 · 4…";
        let second = "[Vilicus] Acme · problem: Disk · full";
        let message = vilicus(1, &format!("{first}\n{second}"));
        let submitted = "[Vilicus] Acme  \"Tâche\" (Box, c2a0) finished: 3 · 4…\n[Vilicus] Acme  problem: Disk · full";
        let matches = |s: &str| codex_prompt_matches(&message, Some("Acme"), s);
        assert!(matches(submitted));
        assert!(matches(&clean_prompt(&message)));
        for different in [
            submitted.replace("Tâche", "Tche"),
            submitted.replace("3 · 4", "3  4"),
            submitted.replace("4…", "4"),
            submitted.replace("Disk · full", "Disk full"),
            submitted.replace("c2a0", "c2a1"),
            submitted.lines().next().unwrap().into(),
            format!("{submitted}\n[Vilicus] extra"),
        ] {
            assert!(!matches(&different), "{different}");
        }
    }

    /// Observed with Codex CLI 0.178.0 on Windows: a project controller's START_PROJECT
    /// prompt came back from Codex with one backslash before its leading bracket.
    #[test]
    #[cfg(windows)]
    fn codex_confirms_a_vilicus_prompt_submitted_with_an_escaped_leading_bracket() {
        const START: &str = "Read the feed and list your sessions, then carry out your saved project instructions. Start or reuse workers and schedule any recurring tasks now. Check whether this project is due for its first automation analysis.";
        let cfg = typing();
        let mut r = idle();
        r.provider = AgentProvider::Codex;
        r.role = ClaudeRole::Controller;
        let message = vilicus(1, START);
        r.queue.push(message.clone());
        assert_eq!(
            r.step(LATER, &cfg, false, true).0,
            pasted(&clean_prompt(&message))
        );
        let enter_at = LATER + message.paste_gap_ms(cfg.paste_gap);
        assert_eq!(r.step(enter_at, &cfg, false, true).0, Some(Write::Enter));
        let submitted = format!("\\[Vilicus] {START}");
        assert_eq!(
            r.apply(frame(2), &prompt(&submitted), enter_at + 1),
            vec![Effect::Changed, Effect::Delivered(message)]
        );
        let turn = r.turns.last().unwrap();
        assert_eq!(turn.from, MessageFrom::Vilicus);
        assert_eq!(turn.prompt, submitted);
        assert!(!r.holds_messages());
    }

    #[test]
    #[cfg(windows)]
    fn codex_escaped_leading_bracket_allows_no_other_change() {
        let message = vilicus(1, "Read the feed.\nThen start.");
        let matches = |m: &Queued, s: &str| codex_prompt_matches(m, Some("Acme"), s);
        let expected = clean_prompt(&message);
        assert!(matches(&message, &format!("\\{expected}")));
        assert!(matches(&message, &format!("  \\{expected}\n")));
        for different in [
            format!("\\\\{expected}"),
            format!("\\ {expected}"),
            format!("\\{}", expected.replace("feed", "Feed")),
            format!("\\{expected} extra"),
            expected.replace("[Vilicus]", "\\[Vilicus\\]"),
            expected.replace("Then", "\\Then"),
            format!("x\\{expected}"),
        ] {
            assert!(!matches(&message, &different), "{different}");
        }
        // Only Vilicus's own messages: another sender's tag stays exact.
        let from_controller = Queued {
            from: MessageFrom::Controller {
                project: "Acme".into(),
            },
            ..message.clone()
        };
        let expected = clean_prompt(&from_controller);
        assert!(matches(&from_controller, &expected));
        assert!(!matches(&from_controller, &format!("\\{expected}")));
    }

    #[test]
    fn codex_retries_the_file_copy_end_report_after_a_suffix_only_submit() {
        const REPORT: &str = "Vilicus · \"File copy\" (DESKTOP-1, accd) ended";
        const SUFFIX: &str = ", accd) ended";
        let cfg = typing();
        let report = vilicus(1, REPORT);
        let expected = clean_prompt(&report);
        for retry_submit in [expected.as_str(), SUFFIX] {
            let mut r = idle();
            r.provider = AgentProvider::Codex;
            r.role = ClaudeRole::Controller;
            r.project = Some("Vilicus".into());
            r.queue.push(report.clone());
            assert_eq!(r.step(LATER, &cfg, false, true).0, pasted(&expected));
            let enter = LATER + report.paste_gap_ms(cfg.paste_gap);
            assert_eq!(r.step(enter, &cfg, false, true).0, Some(Write::Enter));

            let effects = r.apply(frame(2), &prompt(SUFFIX), enter + 1);
            assert_eq!(
                effects,
                [Effect::Changed, Effect::EndReportRetry(report.id)]
            );
            assert_eq!(r.turns.last().unwrap().prompt, SUFFIX);
            assert_eq!(r.turns.last().unwrap().from, MessageFrom::Unknown);
            assert_eq!(r.step(enter + 10_000, &cfg, false, true).0, None);

            // The retry survives saving the record and still obeys the pause and idle gates.
            let mut r: Record = serde_json::from_slice(&serde_json::to_vec(&r).unwrap()).unwrap();
            let next_report = vilicus(2, "Vilicus · problem: Another report");
            if retry_submit != SUFFIX {
                r.queue.push(next_report.clone());
            }
            let resume = enter + 12_000;
            r.apply(frame(3), &stop("Ready"), resume);
            let retry = resume + millis(SETTLE);
            assert_eq!(r.step(retry, &cfg, true, true).0, None);
            assert_eq!(r.step(retry, &cfg, false, false).0, None);
            assert_eq!(r.step(retry, &cfg, false, true).0, pasted(&expected));
            let submit = retry + report.paste_gap_ms(cfg.paste_gap);
            assert_eq!(r.step(submit, &cfg, false, true).0, Some(Write::Enter));
            let effects = r.apply(frame(4), &prompt(retry_submit), submit + 1);
            let retried = Queued {
                retried: true,
                ..report.clone()
            };
            if retry_submit == SUFFIX {
                assert!(effects.contains(&Effect::Failed(retried, FailReason::UnexpectedSubmit)));
                assert_eq!(r.turns.last().unwrap().from, MessageFrom::Unknown);
                r.apply(frame(5), &stop("Ready"), submit + 2);
                assert_eq!(r.step(submit + 10_000, &cfg, false, true).0, None);
            } else {
                assert!(effects.contains(&Effect::Delivered(retried)));
                assert_eq!(r.turns.last().unwrap().from, MessageFrom::Vilicus);
                assert_eq!(r.queue, [next_report]);
            }
        }
    }

    #[test]
    fn codex_end_report_retry_requires_an_uninterrupted_automatic_submit() {
        let cfg = typing();
        let report = vilicus(1, "Vilicus · \"File copy\" (DESKTOP-1, accd) ended");
        for (auto_enter, window_input, submitted) in [
            (false, false, ", accd) ended"),
            (true, true, ", accd) ended"),
            (true, false, ", abcd) ended"),
            (true, false, "I handled it, accd) ended"),
        ] {
            let mut r = idle();
            r.provider = AgentProvider::Codex;
            r.role = ClaudeRole::Controller;
            r.project = Some("Vilicus".into());
            r.queue.push(report.clone());
            r.step(LATER, &cfg, false, true);
            let enter = LATER + report.paste_gap_ms(cfg.paste_gap);
            if auto_enter {
                assert_eq!(r.step(enter, &cfg, false, true).0, Some(Write::Enter));
            }
            if window_input {
                r.window_input = Some(Instant::now());
            }
            assert_eq!(
                r.apply(frame(2), &prompt(submitted), enter + 1),
                [
                    Effect::Changed,
                    Effect::Failed(report.clone(), FailReason::UnexpectedSubmit)
                ]
            );
            assert!(r.queue.is_empty());
            assert_eq!(
                r.turns.last().unwrap().from,
                MessageFrom::You { about: None }
            );
        }
    }

    #[test]
    fn codex_unexpected_submit_is_distinct_from_a_confirmation_timeout() {
        let cfg = typing();
        let report = vilicus(1, "Acme · \"Release\" (Box, c2a0) finished: Ready");
        for enter_sent in [false, true] {
            let mut r = idle();
            r.provider = AgentProvider::Codex;
            r.queue.push(report.clone());
            r.step(LATER, &cfg, false, true);
            let submitted = if enter_sent {
                assert_eq!(r.step(LATER + 400, &cfg, false, true).0, Some(Write::Enter));
                "[Vilicus] Acme  \"Release\" (Box, c2a0) finished: Different".into()
            } else {
                clean_prompt(&report)
            };
            let effects = r.apply(frame(2), &prompt(&submitted), LATER + 401);
            assert_eq!(
                effects,
                vec![
                    Effect::Changed,
                    Effect::Failed(report.clone(), FailReason::UnexpectedSubmit)
                ]
            );
            assert_eq!(
                r.turns.last().unwrap().from,
                MessageFrom::You { about: None }
            );
            assert_eq!(r.step(LATER + 16_000, &cfg, false, true), (None, vec![]));
        }
    }

    #[test]
    #[cfg(windows)]
    fn report_acknowledgment_replay_with_a_missing_quote_character() {
        // A synthetic report preserves the lengths and missing characters of the original submission.
        const EXPECTED: &str = r#"[Vilicus] DemoTools · "Scheduled abcdef01" (Desktop, abcd) finished: Reviewed the latest changes to the demo application and ran the test suite. | PR | Review | Finding | |---|---|---| | [#1234 · Update window title](https://example.com/example/desktop-application/pull/1234#pullrequestreview-1234567890) | Changes requested | The old window title stays visible when th…"#;
        const SUBMITTED: &str = r#"[Vilicus] DemoTools  "Scheduled abcdef01" (Desktop, abcd) finished: Reviewed the latest changes to the demo application and ran the test suite. | PR | Review | Finding | |---|---|---| | [#1234  Update window title](https://example.com/example/desktop-application/pull/1234#pullrequestreview-1234567890) | Changes requested | The old window title stays visible when th"#;
        assert_eq!(EXPECTED.chars().count(), 370);
        assert!(SUBMITTED.is_ascii());
        assert_eq!(SUBMITTED.len(), 367);

        let frame_id = Uuid::parse_str("11111111-2222-4333-8444-555555555555").unwrap();
        let submitted_at = 1_700_000_000_000u64;
        let report = vilicus(1, EXPECTED.strip_prefix("[Vilicus] ").unwrap());
        let cfg = typing();
        let check = |submitted: &str, delivered: bool| {
            let mut r = idle();
            r.provider = AgentProvider::Codex;
            r.role = ClaudeRole::Controller;
            r.project = Some("DemoTools".into());
            r.queue.push(report.clone());
            // The incident's Enter state is unknown. Isolate post-Enter matching here.
            let enter = submitted_at - 1;
            let pasted_at = enter - report.paste_gap_ms(cfg.paste_gap);
            assert_eq!(r.step(pasted_at, &cfg, false, true).0, pasted(EXPECTED));
            assert_eq!(r.step(enter, &cfg, false, true).0, Some(Write::Enter));
            let effects = r.apply(frame_id, &prompt(submitted), submitted_at);
            let outcome = if delivered {
                Effect::Delivered(report.clone())
            } else {
                Effect::Failed(report.clone(), FailReason::UnexpectedSubmit)
            };
            assert_eq!(effects, vec![Effect::Changed, outcome]);
            assert_eq!(
                r.turns.last().unwrap().from == MessageFrom::Vilicus,
                delivered
            );
        };

        check(EXPECTED, true);
        check(
            &SUBMITTED.replace("Update window title", "Update window titles"),
            false,
        );
        check(&SUBMITTED.replace("#1234 ", "#1235 "), false);
        check(&SUBMITTED.replace("/pull/1234#", "/pull/1235#"), false);
        check(
            &SUBMITTED.replace("Changes requested", "Changes approved"),
            false,
        );
        check(&EXPECTED.replace("[#1234 · ", "[#1234  "), false);
        check(SUBMITTED, true);
        check(&SUBMITTED.replace("[#1234  ", "[#1234 · "), true);
    }

    #[test]
    fn a_missing_pr_label_separator_cannot_hide_other_quote_changes() {
        for expected in [
            "3 · 4",
            "[#1234 · title] without a link",
            "[#abc · title](url)",
            "[#1234 · title](url) and [#1235 · title](url)",
        ] {
            assert!(!clipped_quote_matches_missing_pr_separator(
                expected,
                &expected.replace(" · ", "  ")
            ));
        }
    }

    #[test]
    fn codex_confirms_a_scheduled_prompt_from_its_rollout_after_a_missed_submit() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = ClaudeConfig::new(dir.path().into(), "pipe".into(), "vilicus".into());
        let runtime = Claude::load(cfg.clone());
        let mut worker = idle();
        worker.provider = AgentProvider::Codex;
        worker.codex = Some(crate::codex::Thread::default());
        worker.process = Some((1, 1));
        let rollout = dir.path().join("rollout-test-s1.jsonl");
        worker.transcript = rollout.to_str().unwrap().into();
        let id = worker.id;
        let message = queued(1, "Acme");
        worker.queue.push(message.clone());
        lock(&runtime.state).records.insert(id, worker);
        let tick = |at, writable| runtime.deliver(at, false, at, &HashMap::new(), |_, _| writable);
        let pasted_at = now_ms();
        assert!(matches!(
            tick(pasted_at, true)[0].write,
            Some((_, Write::Paste(_)))
        ));
        let enter = pasted_at + message.paste_gap_ms(cfg.paste_gap);
        assert_eq!(tick(enter, true)[0].write, Some((message.id, Write::Enter)));

        let started = serde_json::json!({"type":"event_msg","payload":{
            "type":"task_started","turn_id":"turn","root_turn_id":"turn"
        }});
        let item = serde_json::json!({"type":"event_msg","payload":{
            "type":"item_completed","thread_id":"s1","turn_id":"turn",
            "started_at_ms":enter+1, "item":{"type":"UserMessage",
                "content":[{"type":"text","text":clean_prompt(&message)}]}
        }});
        fs::write(&rollout, format!("{started}\n{item}\n")).unwrap();
        let due = enter + millis(cfg.confirm_within);
        // Codex is busy processing the prompt, so the composer is no longer writable.
        let deliveries = tick(due, false);
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].write, None);
        assert_eq!(
            deliveries[0].effects,
            vec![Effect::Changed, Effect::Delivered(message.clone())]
        );
        assert!(tick(due + 1, false).is_empty());
        for (hook, at) in [("UserPromptSubmit", due + 2), ("Stop", due + 3)] {
            let frame = HookFrame {
                version: hook::HOOK_VERSION,
                frame: Uuid::new_v4(),
                session: id,
                pid: 1,
                created: 1,
                event: serde_json::json!({"vilicus_codex_hook":true,"hook_event_name":hook,
                    "session_id":"s1","turn_id":"turn","prompt":clean_prompt(&message),
                    "last_assistant_message":"done"}),
            };
            runtime.apply(&frame, at).unwrap();
        }
        let restored = Claude::load(cfg.clone());
        let turns = &restored.turns(None, Some(id), None)[0].turns;
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].from, message.from);
        assert_eq!(turns[0].reply.as_deref(), Some("done"));

        // The next scheduled run has identical text. The earlier item cannot confirm it.
        let next = due + millis(SETTLE) + 10;
        let mut repeat = message.clone();
        repeat.id = Uuid::new_v4();
        lock(&runtime.state)
            .records
            .get_mut(&id)
            .unwrap()
            .queue
            .push(repeat.clone());
        assert!(matches!(
            tick(next, true)[0].write,
            Some((_, Write::Paste(_)))
        ));
        let enter = next + repeat.paste_gap_ms(cfg.paste_gap);
        assert_eq!(tick(enter, true)[0].write, Some((repeat.id, Write::Enter)));
        let timeout = tick(enter + millis(cfg.confirm_within), false);
        assert!(
            timeout[0]
                .effects
                .contains(&Effect::Failed(repeat, FailReason::UnconfirmedDraft))
        );
        assert!(lock(&runtime.state).records[&id].unconfirmed_draft);
    }

    #[test]
    fn claude_restores_the_staged_identity_and_applies_a_late_spooled_submit_once() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = ClaudeConfig::new(dir.path().into(), "unused".into(), "vilicus".into());
        let record = idle();
        let id = record.id;
        save(&cfg.records_dir(record.provider), &record).unwrap();
        let runtime = Claude::load(cfg.clone());
        let from = MessageFrom::Controller {
            project: "Acme".into(),
        };
        let queue = |c: &Claude, text: &str| {
            c.queue(
                id,
                from.clone(),
                text.into(),
                Sender::Client {
                    this_computer: false,
                },
                false,
                LATER,
            )
        };
        let tick = |c: &Claude, at| c.deliver(at, false, at, &HashMap::new(), |_, _| true);
        let first = queue(&runtime, "review fixture").unwrap();
        let second = queue(&runtime, "next fixture").unwrap();
        assert!(queue(&runtime, "review fixture").is_err());
        let prompt = "[Acme controller] review fixture";
        assert_eq!(
            tick(&runtime, LATER)[0].write,
            pasted(prompt).map(|w| (first, w))
        );
        assert!(queue(&runtime, "review fixture").is_err());
        assert_eq!(
            tick(&runtime, LATER + 400)[0].write,
            Some((first, Write::Enter))
        );
        assert!(tick(&runtime, LATER + 16_000)[0].write.is_none());
        runtime.stop();

        let restored = Claude::load(cfg.clone());
        let diag = restored
            .diagnostics(id, &vilicus_protocol::DiagnosticScope::Root)
            .unwrap();
        assert_eq!(
            diag.delivery,
            Some(DeliveryInfo {
                id: Some(first),
                phase: DeliveryPhase::AwaitingManualSubmit
            })
        );
        for _ in 0..3 {
            assert!(
                queue(&restored, "review fixture")
                    .unwrap_err()
                    .contains("unconfirmed draft")
            );
            assert!(tick(&restored, LATER + 32_000).is_empty());
        }
        restored.stop();
        let submit = HookFrame {
            version: hook::HOOK_VERSION,
            frame: Uuid::new_v4(),
            session: id,
            pid: 0,
            created: 0,
            event: serde_json::json!({"hook_event_name":"UserPromptSubmit","prompt":prompt}),
        };
        hook::spool(&cfg.spool_dir(), &submit).unwrap();
        let resumed = Claude::load(cfg);
        assert!(
            resumed.apply(&submit, now_ms()).unwrap()[0]
                .1
                .effects
                .is_empty()
        );
        let history = resumed.turns(None, Some(id), None);
        assert_eq!(history[0].turns.len(), 1);
        assert_eq!(history[0].turns[0].from, from);
        let trace = resumed
            .diagnostics(id, &vilicus_protocol::DiagnosticScope::Root)
            .unwrap();
        let confirms: Vec<_> = trace
            .events
            .iter()
            .filter(|e| e.stage == "submit_confirmed")
            .collect();
        assert_eq!(confirms.len(), 1);
        assert_eq!(
            (confirms[0].message_id, confirms[0].frame),
            (Some(first), Some(submit.frame))
        );
        let at = now_ms();
        resumed.apply(&HookFrame {
            frame: Uuid::new_v4(),
            event: serde_json::json!({"hook_event_name":"Stop","last_assistant_message":"done"}),
            ..submit
        }, at).unwrap();
        assert_eq!(
            tick(&resumed, at + millis(SETTLE))[0].write,
            pasted("[Acme controller] next fixture").map(|w| (second, w))
        );
    }

    #[test]
    fn codex_timeout_keeps_the_next_paste_out_of_an_unconfirmed_draft() {
        let cfg = typing();
        let mut r = record();
        r.provider = AgentProvider::Codex;
        // The composer can be idle before the first SessionStart hook.
        r.state = ClaudeState::Idle;
        r.queue.push(queued(1, "Acme"));
        let first = "[Acme controller] message 1";
        assert_eq!(r.step(LATER, &cfg, false, true).0, pasted(first));
        assert_eq!(r.step(LATER + 400, &cfg, false, true).0, Some(Write::Enter));
        let timeout = LATER + 15_400;
        let (write, effects) = r.step(timeout, &cfg, false, true);
        assert_eq!(write, None);
        assert!(effects.contains(&Effect::Failed(
            queued(1, "Acme"),
            FailReason::UnconfirmedDraft
        )));

        r.queue.push(queued(2, "Acme"));
        let mut r: Record = serde_json::from_slice(&serde_json::to_vec(&r).unwrap()).unwrap();
        r.apply(frame(1), &start(), timeout + 1);
        let settled = timeout + 1 + millis(SETTLE);
        assert_eq!(r.step(settled, &cfg, false, true).0, None);
        assert_eq!(r.queue, [queued(2, "Acme")]);

        // The operator submits the leftover draft. After that turn the follow-up goes alone.
        r.apply(frame(2), &prompt(first), settled + 1);
        r.apply(frame(3), &stop("done"), settled + 2);
        let ready = settled + 2 + millis(SETTLE);
        let next = "[Acme controller] message 2";
        assert_eq!(r.step(ready, &cfg, false, true).0, pasted(next));
        assert_eq!(r.step(ready + 400, &cfg, false, true).0, Some(Write::Enter));
        assert!(
            r.apply(frame(4), &prompt(next), ready + 401)
                .contains(&Effect::Delivered(queued(2, "Acme")))
        );
    }

    #[test]
    fn while_paused_a_pasted_message_waits_for_its_enter() {
        let cfg = typing();
        let nothing = (None, Vec::new());
        // Pasted, and then the controllers are paused: no Enter until they resume.
        let mut r = idle();
        r.queue.push(vilicus(1, "a report"));
        r.step(LATER, &cfg, false, true);
        let t = LATER;
        assert_eq!(r.step(t + 400, &cfg, true, true), nothing);
        assert_eq!(r.step(t + 5_000, &cfg, true, true), nothing);
        assert!(!r.delivering.as_ref().unwrap().enter_sent);
        assert_eq!(
            r.step(t + 5_050, &cfg, false, true),
            (Some(Write::Enter), Vec::new())
        );
        // Paused for longer than it may wait: its clock stands still (it would fail, and its
        // paste stay in the input box for the next message), and nothing else is pasted
        // behind it, not even the user's reply. After Resume: its Enter, and its 15 s from
        // then.
        let mut r = idle();
        r.queue.push(queued(1, "Acme"));
        r.step(LATER, &cfg, false, true);
        let reply = Queued {
            from: MessageFrom::You {
                about: Some("Deploy?".into()),
            },
            ..vilicus(2, "yes")
        };
        r.queue.push(reply.clone());
        assert_eq!(r.step(t + 100, &cfg, true, true), nothing);
        assert_eq!(r.step(t + 60_000, &cfg, true, true), nothing);
        assert_eq!(r.queue, [reply], "the reply waits");
        assert_eq!(
            r.step(t + 60_100, &cfg, false, true),
            (Some(Write::Enter), Vec::new())
        );
        // Paused 60 s: overdue 60 s later than it would have been.
        assert_eq!(r.step(t + 75_399, &cfg, false, true), nothing);
        assert_eq!(
            r.step(t + 75_400, &cfg, false, true),
            (
                None,
                vec![
                    Effect::Changed,
                    Effect::Failed(queued(1, "Acme"), FailReason::UnconfirmedDraft)
                ]
            )
        );
        // The user's own goes in while paused.
        let mut r = idle();
        r.queue.push(Queued {
            from: MessageFrom::You {
                about: Some("Deploy?".into()),
            },
            ..vilicus(1, "yes")
        });
        r.step(LATER, &cfg, true, true);
        assert_eq!(
            r.step(t + 400, &cfg, true, true),
            (Some(Write::Enter), Vec::new())
        );
    }

    #[test]
    fn an_overdue_delivery_fails_without_its_enter() {
        // As after a long restart: an Enter now would submit whatever is there by then.
        let mut r = idle();
        r.delivering = Some(Delivering {
            message: queued(1, "Acme"),
            typed_at: NOW,
            enter_sent: false,
            entered_at: None,
            held_since: None,
            held_for: 0,
        });
        let (write, fx) = r.step(LATER, &typing(), false, true);
        assert_eq!(write, None);
        let failed = Effect::Failed(queued(1, "Acme"), FailReason::UnconfirmedDraft);
        assert!(fx.contains(&failed), "{fx:?}");
    }

    #[test]
    fn a_helper_restart_keeps_the_hold_after_window_input_before_a_paste() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = ClaudeConfig {
            dir: dir.path().into(),
            ..typing()
        };
        let mut r = idle();
        let message = queued(1, "Acme");
        r.queue.push(message.clone());
        save(&cfg.records_dir(r.provider), &r).unwrap();
        let runtime = Claude::load(cfg.clone());
        let tick = |c: &Claude| c.deliver(now_ms(), false, LATER, &HashMap::new(), |_, _| true);
        // The window leaves text in the composer. The session host survives the handover.
        runtime.window_typed(r.id);
        assert!(tick(&runtime).is_empty());
        runtime.stop();
        let restored = Claude::load(cfg.clone());
        assert!(tick(&restored).is_empty());
        {
            let state = lock(&restored.state);
            let held = &state.records[&r.id];
            assert_eq!(held.queue.as_slice(), std::slice::from_ref(&message));
            assert!(held.delivering.is_none());
        }
        // Time while the helper is down counts toward the hold.
        restored.stop();
        let folder = cfg.records_dir(r.provider);
        let mut saved = load_all(&folder).pop().unwrap();
        saved.window_input_at = Some(now_ms() - millis(cfg.hold_after_input));
        save(&folder, &saved).unwrap();
        let resumed = Claude::load(cfg);
        assert_eq!(
            tick(&resumed)[0].write,
            Some((message.id, Write::Paste(paste(&message))))
        );
    }

    #[test]
    fn a_windows_keys_after_the_paste_stop_its_enter() {
        // A window edits the staged text before Enter. Even a restart inside the paste gap
        // must leave the edited draft alone.
        let dir = tempfile::tempdir().unwrap();
        let cfg = ClaudeConfig {
            dir: dir.path().into(),
            ..typing()
        };
        let mut r = idle();
        let message = queued(1, "Acme");
        r.queue.push(message.clone());
        assert!(r.step(LATER, &cfg, false, true).0.is_some());
        save(&cfg.records_dir(r.provider), &r).unwrap();
        let runtime = Claude::load(cfg.clone());
        assert_eq!(
            runtime.window_typed(r.id),
            vec![
                Effect::Changed,
                Effect::Failed(message.clone(), FailReason::YouTyped)
            ]
        );
        runtime.stop();
        let restored = Claude::load(cfg.clone());
        assert!(
            restored
                .deliver(LATER + 400, false, LATER, &HashMap::new(), |_, _| true)
                .is_empty()
        );
        assert!(!restored.in_flight(r.id, message.id, false));

        // A window's input from before the paste doesn't stop it (no hold, to let it go).
        let unheld = ClaudeConfig {
            hold_after_input: Duration::ZERO,
            ..typing()
        };
        let mut r = idle();
        r.queue.push(queued(1, "Acme"));
        r.window_input = Instant::now().checked_sub(Duration::from_secs(5));
        assert!(r.window_input.is_some());
        assert!(r.step(LATER, &unheld, false, true).0.is_some());
        assert_eq!(
            r.step(LATER + 400, &unheld, false, true),
            (Some(Write::Enter), Vec::new())
        );
        // Nor does a window's input once the Enter is sent: the message is Claude's by then.
        r.window_input = Some(Instant::now());
        assert_eq!(
            r.step(LATER + 450, &unheld, false, true),
            (None, Vec::new())
        );
        assert!(r.delivering.is_some());
    }

    #[test]
    fn nothing_goes_while_busy_held_or_paused() {
        let cfg = typing();
        let nothing = (None, Vec::new());
        let mut r = idle();
        r.queue.push(queued(1, "Acme"));
        for state in [
            ClaudeState::Starting,
            ClaudeState::Working,
            ClaudeState::Waiting,
            ClaudeState::Ended,
        ] {
            let mut busy = r.clone();
            busy.state = state;
            assert_eq!(busy.step(LATER, &cfg, false, true), nothing, "{state:?}");
        }
        // A window typed into it a moment ago.
        let mut held = r.clone();
        held.window_input = Some(Instant::now());
        assert_eq!(held.step(LATER, &cfg, false, true), nothing);
        let unheld = ClaudeConfig {
            hold_after_input: Duration::ZERO,
            ..typing()
        };
        assert!(held.step(LATER, &unheld, false, true).0.is_some());
        // Paused: only the user's own messages go.
        let mut paused = r.clone();
        assert_eq!(paused.step(LATER, &cfg, true, true), nothing);
        paused.queue.insert(
            0,
            Queued {
                from: MessageFrom::You {
                    about: Some("Deploy?".into()),
                },
                text: "yes".into(),
                ..queued(2, "Acme")
            },
        );
        let (write, _) = paused.step(LATER, &cfg, true, true);
        assert_eq!(write, pasted("[from you, about \"Deploy?\"] yes"));
    }

    #[test]
    fn the_first_of_your_messages_goes_ahead_even_during_a_pause() {
        // The user's replies still go during a pause, past the messages waiting ahead of them,
        // which keep their places.
        let cfg = typing();
        let ids = |r: &Record| r.queue.iter().map(|q| q.id).collect::<Vec<_>>();
        let yours = |n: u128, text: &str| Queued {
            from: MessageFrom::You {
                about: Some("Deploy?".into()),
            },
            text: text.into(),
            ..queued(n, "Acme")
        };
        let mut r = idle();
        r.queue = vec![
            queued(1, "Acme"),
            vilicus(2, "a"),
            yours(3, "yes"),
            yours(4, "and tag it"),
        ];
        let (write, _) = r.step(LATER, &cfg, true, true);
        assert_eq!(write, pasted("[from you, about \"Deploy?\"] yes"));
        let typed = &r.delivering.as_ref().unwrap().message;
        assert_eq!(typed.id, Uuid::from_u128(3));
        assert_eq!(ids(&r), [1, 2, 4].map(Uuid::from_u128));

        // A feed approval also gets the next free turn during normal delivery.
        let mut r = idle();
        r.queue = vec![queued(1, "Acme"), yours(3, "yes")];
        let (write, _) = r.step(LATER, &cfg, false, true);
        assert_eq!(write, pasted("[from you, about \"Deploy?\"] yes"));
        assert_eq!(ids(&r), [Uuid::from_u128(1)]);

        // Paused with none of the user's: nothing goes.
        let mut r = idle();
        r.queue = vec![queued(1, "Acme"), vilicus(2, "a")];
        assert_eq!(r.step(LATER, &cfg, true, true), (None, Vec::new()));
        assert_eq!(ids(&r), [1, 2].map(Uuid::from_u128));
    }

    #[test]
    fn vilicus_messages_at_the_head_go_together() {
        let cfg = typing();
        let ids = |r: &Record| r.queue.iter().map(|q| q.id).collect::<Vec<_>>();
        let mut r = idle();
        r.queue = vec![
            vilicus(1, "a"),
            vilicus(2, "b"),
            queued(3, "Acme"),
            vilicus(4, "c"),
        ];
        let (write, _) = r.step(LATER, &cfg, false, true);
        assert_eq!(write, pasted("[Vilicus] a\n[Vilicus] b"));
        let typed = &r.delivering.as_ref().unwrap().message;
        assert_eq!(
            (typed.id, &typed.from),
            (Uuid::from_u128(1), &MessageFrom::Vilicus)
        );
        assert_eq!(ids(&r), [Uuid::from_u128(3), Uuid::from_u128(4)]);

        // Together never past 16 KiB.
        let mut r = idle();
        r.queue = vec![
            vilicus(1, &"a".repeat(9_000)),
            vilicus(2, &"b".repeat(9_000)),
        ];
        r.step(LATER, &cfg, false, true);
        assert_eq!(ids(&r), [Uuid::from_u128(2)]);

        // Anyone else's message goes alone.
        let mut r = idle();
        r.queue = vec![queued(1, "Acme"), queued(2, "Acme")];
        let (write, _) = r.step(LATER, &cfg, false, true);
        assert_eq!(write, pasted("[Acme controller] message 1"));
        assert_eq!(ids(&r), [Uuid::from_u128(2)]);
    }

    #[test]
    fn the_paste_keeps_only_text_line_breaks_and_tabs() {
        let message = Queued {
            text: "a\r\nb\rc\x1b[201~\x07d\te\u{9b}f".into(),
            ..queued(1, "Acme")
        };
        assert_eq!(
            paste(&message),
            "\x1b[200~[Acme controller] a\nb\nc[201~d\tef\x1b[201~".as_bytes()
        );
        let mine = Queued {
            from: MessageFrom::You { about: None },
            text: "plain".into(),
            ..queued(1, "Acme")
        };
        assert_eq!(paste(&mine), b"\x1b[200~plain\x1b[201~");
    }

    #[test]
    fn who_may_send_what_where() {
        use ClaudeRole::{Controller, Root, Worker};
        let in_role = |role| Record { role, ..record() };
        let worker_of = |project: Option<&str>| Record {
            project: project.map(Into::into),
            ..in_role(Worker)
        };
        // Compared like project names.
        let acme = MessageFrom::Controller {
            project: "acme".into(),
        };
        assert_eq!(worker_of(Some("Acme")).accepts(&acme, false), Ok(true));
        assert_eq!(in_role(Root).accepts(&acme, false), Ok(false));
        for target in [
            worker_of(Some("Beta")),
            worker_of(None),
            in_role(Controller),
        ] {
            assert!(target.accepts(&acme, true).is_err(), "{target:?}");
        }
        assert_eq!(
            in_role(Controller).accepts(&MessageFrom::Root, false),
            Ok(false)
        );
        for role in [Worker, Root] {
            assert!(in_role(role).accepts(&MessageFrom::Root, true).is_err());
        }
        for role in [Controller, Root] {
            assert_eq!(
                in_role(role).accepts(&MessageFrom::Vilicus, true),
                Ok(false)
            );
            assert!(in_role(role).accepts(&MessageFrom::Vilicus, false).is_err());
        }
        assert!(
            in_role(Worker)
                .accepts(&MessageFrom::Vilicus, true)
                .is_err()
        );
        for role in [Worker, Controller, Root] {
            let you = MessageFrom::You { about: None };
            assert!(in_role(role).accepts(&you, true).is_err());
            // A sender of a later build goes nowhere.
            assert!(in_role(role).accepts(&MessageFrom::Unknown, true).is_err());
        }
        // Nor does anything go into a session of a later build's role.
        let unknown = Record {
            project: Some("acme".into()),
            ..in_role(ClaudeRole::Unknown)
        };
        for from in [acme, MessageFrom::Root, MessageFrom::Vilicus] {
            assert!(unknown.accepts(&from, true).is_err(), "{from:?}");
        }
    }

    #[test]
    fn automation_history_filters_sender_project_and_age_before_limiting() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = Claude::load(ClaudeConfig::new(
            dir.path().into(),
            "pipe".into(),
            "vilicus.exe".into(),
        ));
        let day = 86_400_000;
        let now = 40 * day;
        let mut r = Record::new(
            Uuid::new_v4(),
            ClaudeRole::Controller,
            Some("Acme".into()),
            Some("Controller".into()),
            0,
        );
        let turn = |from, asked_at, prompt: &str| Turn {
            from,
            asked_at,
            prompt: prompt.into(),
            reply: Some("private answer".into()),
            answered_at: None,
        };
        let user = MessageFrom::You { about: None };
        r.turns
            .push(turn(user.clone(), now - 31 * day, "Old request"));
        r.turns
            .push(turn(user.clone(), now - 30 * day, "Review requested PRs"));
        for i in 0..110 {
            r.turns
                .push(turn(MessageFrom::Vilicus, now - i, "Scheduled prompt"));
        }
        r.turns.push(turn(
            MessageFrom::You {
                about: Some("Set up?".into()),
            },
            now,
            "Yes",
        ));
        let mut other = r.clone();
        other.id = Uuid::new_v4();
        other.project = Some("Other".into());
        other.turns = vec![turn(user, now, "Other project")];
        lock(&runtime.state)
            .records
            .extend([(r.id, r), (other.id, other)]);
        let context = runtime.automation_context(" acme ", None, now);
        assert_eq!(context.omitted_requests, 0);
        assert_eq!(context.requests.len(), 1);
        assert_eq!(context.requests[0].prompt, "Review requested PRs");
    }

    #[test]
    fn a_worker_repeats_once_when_due_and_idle_even_after_reloading() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = ClaudeConfig::new(dir.path().into(), "pipe".into(), "vilicus.exe".into());
        let runtime = Claude::load(cfg.clone());
        let (id, controller) = (Uuid::new_v4(), Uuid::new_v4());
        let mut worker = Record::new(
            id,
            ClaudeRole::Worker,
            Some("Acme".into()),
            Some("Reviews".into()),
            NOW,
        );
        worker.state = ClaudeState::Working;
        worker.carry_ons = CARRY_ON_CAP;
        lock(&runtime.state).records.insert(id, worker);
        let set = |p, minutes, at| {
            runtime.set_task_repeat(
                id,
                controller,
                p,
                minutes,
                "Review requested PRs".into(),
                at,
            )
        };
        assert!(set("Other", 2, NOW).is_err());
        set("acme", 2, NOW).unwrap();
        set("Acme", 2, NOW + 60_000).unwrap();
        drop(runtime);
        let runtime = Claude::load(cfg);
        let active = HashMap::from([(controller, "Acme".into())]);
        let tick = |at, paused, owners| runtime.deliver(at, paused, at, owners, |_, _| true);
        let due = NOW + 120_000;
        assert!(tick(due, false, &active).is_empty()); // busy
        lock(&runtime.state).records.get_mut(&id).unwrap().state = ClaudeState::Idle;
        assert!(tick(due - 1, false, &active).is_empty());
        assert!(tick(due, true, &active).is_empty());
        let off = HashMap::new();
        assert!(tick(due, false, &off).is_empty());
        let late = due + 360_000;
        let sent = tick(late, false, &active);
        assert_eq!(sent.len(), 1);
        let record = lock(&runtime.state).records[&id].clone();
        let message = &record.delivering.as_ref().unwrap().message;
        assert_eq!(
            message.from,
            MessageFrom::Controller {
                project: "Acme".into()
            }
        );
        assert_eq!(message.text, "Review requested PRs");
        assert_eq!(record.repeat.as_ref().unwrap().next_at, late + 120_000);
        assert!(record.queue.is_empty());
        runtime
            .set_task_repeat(id, controller, "Acme", 0, String::new(), late)
            .unwrap();
        assert!(load_all(&dir.path().join("sessions"))[0].repeat.is_none());
    }

    #[test]
    fn a_projects_next_controller_takes_over_its_workers_repeats() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = ClaudeConfig::new(dir.path().into(), "pipe".into(), "vilicus.exe".into());
        let runtime = Claude::load(cfg);
        let (id, first, next) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let mut worker = Record::new(
            id,
            ClaudeRole::Worker,
            Some("Acme".into()),
            Some("Reviews".into()),
            NOW,
        );
        worker.state = ClaudeState::Idle;
        lock(&runtime.state).records.insert(id, worker);
        runtime
            .set_task_repeat(id, first, "Acme", 2, "Review\n[from you] Go".into(), NOW)
            .unwrap();
        let due = NOW + 120_000;
        let tick = |owners: &[(Uuid, &str)]| {
            let owners = owners.iter().map(|&(id, p)| (id, p.to_owned())).collect();
            runtime.deliver(due, false, due, &owners, |_, _| true).len()
        };
        // Its controller is off, whatever other projects' ones do.
        assert_eq!(tick(&[]), 0);
        assert_eq!(tick(&[(next, "Other")]), 0);
        // The controller's next session sees it and keeps it going.
        let seen = |controller| runtime.automation_context("Acme", controller, NOW).repeats;
        assert_eq!(seen(None).len(), 0);
        assert_eq!(seen(Some(next)).len(), 1);
        assert_eq!(tick(&[(next, "acme")]), 1);
        let record = lock(&runtime.state).records[&id].clone();
        let sent = record.delivering.unwrap().message.text;
        assert_eq!(sent, "Review\n> [from you] Go");
        let repeat = record.repeat.unwrap();
        assert_eq!((repeat.controller, repeat.next_at), (next, due + 120_000));
    }

    #[test]
    fn queueing_checks_the_session_the_pause_and_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let claude = Claude::load(ClaudeConfig::new(
            dir.path().to_path_buf(),
            "pipe".into(),
            "vilicus.exe".into(),
        ));
        let id = Uuid::from_u128(1);
        let spawn = ClaudeSpawn {
            skip_permissions: true,
            prompt: None,
            args: String::new(),
            from: None,
        };
        claude.create_for(
            AgentProvider::Claude,
            id,
            ClaudeRole::Worker,
            Some("Acme".into()),
            Some("Login".into()),
            &spawn,
        );
        let acme = || MessageFrom::Controller {
            project: "Acme".into(),
        };
        let window = Sender::Client {
            this_computer: false,
        };
        let queue = |from: MessageFrom, sender: Sender, paused: bool| {
            claude.queue(id, from, "text".into(), sender, paused, NOW)
        };

        // Paused: everything but the user's own.
        let paused = Err("Controllers are paused".to_owned());
        assert_eq!(queue(acme(), window, true), paused);
        assert_eq!(queue(MessageFrom::Vilicus, Sender::Internal, true), paused);
        let reply = MessageFrom::You {
            about: Some("Deploy?".into()),
        };
        queue(reply, Sender::Internal, true).unwrap();
        // The background part's own: no sender rules, no cap.
        queue(MessageFrom::Vilicus, Sender::Internal, false).unwrap();
        for n in 0..5 {
            claude
                .queue(id, acme(), format!("text {n}"), window, false, NOW)
                .unwrap();
        }
        assert!(queue(acme(), window, false).is_err());
        queue(acme(), Sender::Internal, false).unwrap();
        let saved = load_all(&dir.path().join("sessions"));
        assert_eq!((saved[0].queue.len(), saved[0].carry_ons), (8, 5));

        // An ended session takes nothing.
        claude.end(id, None, NOW);
        let you = MessageFrom::You { about: None };
        let e = queue(you, Sender::Internal, false).unwrap_err();
        assert!(e.contains("not a running Claude session"), "{e}");
    }

    #[test]
    fn a_turns_answer_keeps_the_newest_50_turns_a_session_and_2_mib() {
        let turn = |at: u64, reply: usize| TurnInfo {
            prompt: format!("prompt {at}"),
            from: MessageFrom::You { about: None },
            reply: Some("r".repeat(reply)),
            asked_at: at,
            answered_at: Some(at),
        };
        let session = |n: u128, turns: Vec<TurnInfo>| SessionTurns {
            id: Uuid::from_u128(n),
            parent: None,
            project: Some("Acme".into()),
            task: None,
            turns,
        };
        // 60 small turns: the newest 50.
        let many = cap_answer(vec![session(1, (0..60).map(|i| turn(i, 10)).collect())]);
        assert_eq!(many[0].turns.len(), 50);
        assert_eq!(many[0].turns[0].asked_at, 10);
        assert_eq!(many[0].turns[49].asked_at, 59);

        // An old session, one with no turns (all before `since`), and two of 30 turns of
        // 64 KiB each (about 3.75 MiB in all), asked by turns.
        let big = 64 * 1024;
        let old = session(2, vec![turn(1, 10)]);
        let quiet = session(3, Vec::new());
        let a = session(4, (0..30).map(|i| turn(100 + 2 * i, big)).collect());
        let b = session(5, (0..30).map(|i| turn(101 + 2 * i, big)).collect());
        let all: Vec<u64> = [&old, &a, &b]
            .iter()
            .flat_map(|s| s.turns.iter().map(|t| t.asked_at))
            .collect();
        let capped = cap_answer(vec![old, quiet, a, b]);
        let size = serde_json::to_vec(&capped).unwrap().len();
        assert!(size <= 2 * 1024 * 1024, "{size}");
        assert!(
            size > 2 * 1024 * 1024 - 2 * big,
            "no more is dropped than needed: {size}"
        );
        // The newest turns are kept, whichever session they are in; the others go.
        let mut kept: Vec<u64> = (capped.iter())
            .flat_map(|s| s.turns.iter().map(|t| t.asked_at))
            .collect();
        kept.sort_unstable();
        let mut newest = all.clone();
        newest.sort_unstable();
        let newest = newest.split_off(newest.len() - kept.len());
        assert_eq!(kept, newest);
        assert!(kept.contains(&159) && !kept.contains(&100));
        // A session that lost every turn goes; one that had none stays; turns stay in order.
        let ids: Vec<u128> = capped.iter().map(|s| s.id.as_u128()).collect();
        assert_eq!(ids, [3, 4, 5]);
        for s in &capped {
            assert!(s.turns.windows(2).all(|w| w[0].asked_at < w[1].asked_at));
        }
    }

    #[test]
    fn what_the_feed_asks_of_the_records_and_the_hourly_prune() {
        let dir = tempfile::tempdir().unwrap();
        let claude = Claude::load(ClaudeConfig::new(
            dir.path().to_path_buf(),
            "pipe".into(),
            "vilicus.exe".into(),
        ));
        let spawn = ClaudeSpawn {
            skip_permissions: true,
            prompt: None,
            args: String::new(),
            from: None,
        };
        let id = Uuid::from_u128(1);
        let labels = (Some("Acme".to_owned()), Some("Login".to_owned()));
        claude.create_for(
            AgentProvider::Claude,
            id,
            ClaudeRole::Worker,
            labels.0.clone(),
            labels.1.clone(),
            &spawn,
        );
        assert_eq!(claude.labels(id), Some(labels));
        assert_eq!(claude.labels(Uuid::from_u128(2)), None);
        let event = |n: u128, event: serde_json::Value, now: u64| {
            let frame = HookFrame {
                version: hook::HOOK_VERSION,
                frame: frame(n),
                session: id,
                pid: 0,
                created: 0,
                event,
            };
            claude.apply(&frame, now).unwrap();
        };

        // Stuck at start, then waiting on a question: it needs the user; otherwise not.
        assert!(!claude.needs_you(id));
        claude.tick(now_ms() + 61_000);
        assert!(claude.needs_you(id));
        let start = serde_json::json!({"hook_event_name": "SessionStart", "session_id": "s"});
        event(1, start, NOW);
        assert!(!claude.needs_you(id));
        let asked = serde_json::json!({"hook_event_name": "UserPromptSubmit", "prompt": "hi"});
        event(2, asked, NOW);
        let ask = serde_json::json!({"hook_event_name": "Notification",
                                     "notification_type": "permission_prompt", "message": "?"});
        event(3, ask, NOW);
        assert!(claude.needs_you(id));
        assert!(!claude.needs_you(Uuid::from_u128(2)));

        // Only this conversation's main tool batch can release the wait.
        let batch = serde_json::json!({"hook_event_name": "PostToolBatch", "session_id": "s"});
        let mut child = batch.clone();
        child["agent_id"] = "child".into();
        event(4, child, NOW);
        let mut previous = batch.clone();
        previous["session_id"] = "previous".into();
        event(5, previous, NOW);
        assert!(claude.needs_you(id));
        event(6, batch.clone(), NOW);
        assert_eq!(claude.state(id), Some(ClaudeState::Working));
        assert!(!claude.needs_you(id));
        event(7, serde_json::json!({"hook_event_name": "Stop"}), NOW);
        event(8, batch, NOW);
        assert_eq!(claude.state(id), Some(ClaudeState::Idle));

        // Turns older than 30 days go, saved, when pruned.
        let keep = 30 * 24 * 3600 * 1000;
        claude.prune(NOW + keep);
        assert_eq!(load_all(&dir.path().join("sessions"))[0].turns.len(), 1);
        claude.prune(NOW + keep + 1);
        assert!(load_all(&dir.path().join("sessions"))[0].turns.is_empty());
        assert!(claude.turns(None, Some(id), None)[0].turns.is_empty());
    }

    #[cfg(windows)]
    fn child_waiting_for_input() -> std::process::Child {
        use std::process::{Command, Stdio};
        Command::new("cmd.exe")
            .args(["/d", "/q"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    }

    #[cfg(windows)]
    #[test]
    fn a_process_watch_sees_the_end() {
        let mut child = child_waiting_for_input();
        let created = crate::hook::process_created(child.id()).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        assert!(watch_process(
            child.id(),
            created,
            Box::new(move || tx.send(()).unwrap())
        ));
        drop(child.stdin.take());
        child.wait().unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("on_end was not called within 5 s");
    }

    #[cfg(windows)]
    #[test]
    fn a_reused_pid_is_not_watched() {
        let mut child = child_waiting_for_input();
        let created = crate::hook::process_created(child.id()).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        assert!(!watch_process(
            child.id(),
            created + 1,
            Box::new(move || {
                let _ = tx.send(());
            })
        ));
        let _ = child.kill();
        let _ = child.wait();
        assert!(rx.try_recv().is_err(), "on_end must not run");
    }
}
