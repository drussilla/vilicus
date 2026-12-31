//! A project controller's tools: everything limited to its project. The reading tools and
//! `post` also serve the root controller, for a project it names (or for none).

use serde_json::{Value, json};
use tokio::time::{Duration, Instant};
use vilicus_client::{
    AgentProvider, Allowance, ClaudeRole, ClaudeSpawn, ClaudeState, Client, CodexSpawn, FeedAuthor,
    FeedEntry, FeedKind, FeedSession, MessageFrom, NewEntry, NewSession, Outcome, Screen,
    SessionInfo, SessionStatus, SessionTurns, UNNAMED_SESSION, Uuid, session_name,
};
use vilicus_helper::check_entry;
use vilicus_term::{Pos, text_between};

use super::{
    Machine, ToolResult, able, done, find, find_ours, id_arg, in_project, links_arg, links_schema,
    machine_named, machines, message_arg, not_ours, now_ms, offline, post_kind, post_kind_schema,
    required_id, required_text, session_id, session_name_arg, since, since_arg, since_turns,
    string, text_arg, tool, unexpected, unless_paused,
};
use crate::{ANSWER_WITHIN, Server, late};

/// What `tell_root` answers when no root controller runs.
const NO_ROOT: &str = "The root controller isn't running";
/// Queue, inherited and project environments, host launcher, hello and start,
/// plus time for pipe cleanup and the reply across the network.
const START_WITHIN: Duration = Duration::from_secs(210);
/// `read_session` gives at most this many turns, the newest.
const TURNS_MAX: usize = 50;
/// `read_session` gives at most this many bytes of text, the newest turns (or the screen's end).
const TEXT_MAX: usize = 200_000;
/// `read_session` without `since` reads the turns of this long ago and later (ms): 7 days.
const SINCE_DEFAULT: u64 = 7 * 24 * 3600 * 1000;
/// `read_feed` gives at most this many entries, the newest.
const FEED_MAX: usize = 100;
/// The size the sessions `start_session` starts begin at (cols, rows).
const START_SIZE: (u16, u16) = (120, 30);

/// The arguments `fields` with the session name (`description`).
pub(super) fn with_name(description: &str, mut fields: Value) -> Value {
    super::session_name_fields(&mut fields, description);
    fields
}

/// A project controller's tools.
pub(super) fn tools() -> Vec<Value> {
    let mut tools = vec![
        tool(
            "list_sessions",
            "Your project's sessions on every machine: id, machine, name (null for one without; \
             `task` is the same label under its old name), provider, role and state \
             (null for a plain session), stuck at start, when the state changed (unix ms), \
             completed turns, the start of the last reply, your messages it took in a row, and \
             the previews of the messages waiting to be typed into it.",
            json!({}),
            &[],
        ),
        tool(
            "read_session",
            "The turns of one of your project's sessions (each prompt with its sender, and the \
             reply), oldest first: at most the newest 50 turns and 200 KB, of the last 7 days \
             unless you give since. Without an id, every session of your project but your own. \
             A plain session gives its screen's text.",
            json!({
                "id": session_id("The session"),
                "since": since_turns(),
            }),
            &[],
        ),
        tool(
            "start_session",
            "Starts a managed session of your project on a machine (default: this \
             one). Claude and Codex skip permissions by default. The prompt is typed once \
             the worker is ready. Answers \
             the new session's id and machine. Counts toward the caps on starts (3 per session \
             name and 10 in all a day).",
            with_name(
                "What to call the session, at most 40 characters: a short, stable name for its work",
                json!({
                    "prompt": string("The first prompt"),
                    "machine": string("The machine's name; default: this one"),
                    "provider": {"type": "string", "enum": ["claude", "codex"], "default": "claude"},
                    "skip_permissions": {"type": "boolean", "default": true, "description": "Skip permission prompts. For Codex this also disables sandboxing. Set false to use the provider's configured permissions."},
                }),
            ),
            &["prompt"],
        ),
        tool(
            "send",
            "Queues a message for one of your project's sessions; it is typed, after your \
             tag, once the worker is idle. A session takes at most 5 of your messages in a \
             row: then post a needs_you instead.",
            json!({
                "id": session_id("The session"),
                "text": string("The message, at most 16 KiB"),
            }),
            &["id", "text"],
        ),
        tool(
            "set_task_repeat",
            "Schedule one pass of a recurring job in an existing worker on this computer. \
             Give the same instruction as its first pass. The first repeat is due after the \
             interval, then runs when idle. Setting the same schedule again keeps its due time. \
             Use zero minutes to stop repeating.",
            json!({
                "id": session_id("The local project worker"),
                "minutes": {"type": "integer", "minimum": 0, "maximum": u32::MAX},
                "text": string("Instruction for each pass, required for a positive interval"),
            }),
            &["id", "minutes"],
        ),
        super::rename_session_tool("Any session of your project, yours included."),
        super::rename_project_tool("your project", json!({}), &["name"]),
        tool(
            "end_session",
            "Ends one of your project's sessions.",
            json!({"id": session_id("The session")}),
            &["id"],
        ),
        tool(
            "post",
            "Posts an entry to the feed for your project. A needs_you entry waits for the \
             user's answer, which is typed into you.",
            with_name(
                "The name of the session or work it is about",
                json!({
                    "kind": post_kind_schema(),
                    "text": string("The entry, 1 to 500 characters"),
                    "links": links_schema(),
                    "session": session_id("The session it is about"),
                }),
            ),
            &["kind", "text"],
        ),
        tool(
            "read_feed",
            "Your project's feed entries from every machine, oldest first, at most the newest \
             100, each needs_you entry with its state and the user's reply.",
            json!({"since": since("the entries posted")}),
            &[],
        ),
        tool(
            "post_summary",
            "Posts your project's standup summary to the feed (at most 4,000 characters).",
            json!({"text": string("The summary: done; in progress; blocked or waiting for the user")}),
            &["text"],
        ),
        tool(
            "tell_root",
            "Queues a message for the root controller (at most 10 an hour).",
            json!({"text": string("The message, at most 16 KiB")}),
            &["text"],
        ),
        get_project_tool(),
        super::diagnostics_tool(false),
    ];
    tools.extend(super::automation::tools());
    tools
}

/// Carries out tool `name` for the controller of project `p`.
pub(super) async fn call(
    server: &Server,
    p: &str,
    name: &str,
    args: &Value,
) -> Result<ToolResult, String> {
    match name {
        "read_automation_context" => super::automation::read(server, p).await,
        "record_automation_analysis" => super::automation::record(server, p, args).await,
        "list_sessions" => list_sessions(server, Some(p)).await,
        "read_session" => read_session(server, p, args).await,
        "start_session" => start_session(server, p, args).await,
        "send" => send(server, p, args).await,
        "set_task_repeat" => set_task_repeat(server, p, args).await,
        "rename_session" => rename_session(server, Some(p), args).await,
        "rename_project" => {
            if text_arg(args, "project")?.is_some_and(|other| !in_project(Some(&other), p)) {
                return Err("You can only rename your own project".into());
            }
            super::rename_project(server, p, args).await
        }
        "end_session" => end_session(server, p, args).await,
        "post" => post(server, Some(p), args, None).await,
        "read_feed" => read_feed(server, Some(p), args).await,
        "post_summary" => post(server, Some(p), args, Some(FeedKind::Summary)).await,
        "tell_root" => tell_root(server, p, args).await,
        "read_diagnostics" => {
            super::read_diagnostics(
                server,
                vilicus_client::DiagnosticScope::Project {
                    project: p.to_owned(),
                },
                args,
            )
            .await
        }
        "get_project" => get_project(server, p).await,
        _ => Err(format!("Unknown tool: {name}")),
    }
}

pub(super) fn get_project_tool() -> Value {
    tool(
        "get_project",
        "Read your project's name, shared description and working folder on each connected machine.",
        json!({}),
        &[],
    )
}

pub(super) async fn get_project(server: &Server, p: &str) -> Result<ToolResult, String> {
    let client = server.view().await;
    let all = machines(&client);
    let mut definitions = all
        .iter()
        .filter(|m| m.connected)
        .filter_map(|m| {
            let project = m.projects.iter().find(|q| in_project(Some(&q.name), p))?;
            Some((&m.name, project))
        })
        .peekable();
    let (_, first) = definitions
        .peek()
        .copied()
        .ok_or("Project definition unavailable")?;
    let folders: Vec<_> = definitions
        .map(|(machine, project)| json!({"machine":machine, "folder":project.folder}))
        .collect();
    Ok(ToolResult::json(
        &json!({"name": first.name, "description":first.description, "folders":folders}),
    ))
}

/// The sender tag of project `p`'s controller.
fn controller(p: &str) -> MessageFrom {
    MessageFrom::Controller {
        project: p.to_owned(),
    }
}

fn worker_child(parent: Option<Uuid>, machine: usize, session: &SessionInfo) -> bool {
    // Worker-created children run on the parent's helper, which assigned their parent ID.
    machine == 0
        && parent.is_some_and(|id| {
            session
                .managed()
                .is_some_and(|c| c.role == ClaudeRole::Worker && c.parent == Some(id))
        })
}

pub(super) fn sender(server: &Server, p: &str) -> Result<MessageFrom, String> {
    match server.role {
        crate::Role::Worker => Ok(MessageFrom::Worker {
            project: p.to_owned(),
            session: server.own_session.ok_or("A running worker is required")?,
        }),
        crate::Role::Project(_) => Ok(controller(p)),
        crate::Role::Root => Ok(MessageFrom::Root),
    }
}

/// Every session labelled `p` on every connected machine; without `p` (the root's), every
/// session of every project, each row with its project.
pub(super) async fn list_sessions(server: &Server, p: Option<&str>) -> Result<ToolResult, String> {
    let client = server.view().await;
    let rows: Vec<Value> = machines(&client)
        .iter()
        .enumerate()
        .filter(|(_, machine)| machine.connected)
        .flat_map(|(m, machine)| {
            (machine.sessions.iter())
                .filter(|s| match p {
                    Some(p) => in_project(s.project.as_deref(), p),
                    None => s.project.is_some(),
                })
                .filter(move |s| {
                    server.role != crate::Role::Worker || worker_child(server.own_session, m, s)
                })
                .map(|s| {
                    let mut row = session_row(&machine.name, s);
                    if p.is_none()
                        && let Value::Object(fields) = &mut row
                    {
                        fields.insert("project".to_owned(), json!(s.project));
                    }
                    row
                })
        })
        .collect();
    Ok(ToolResult::json(&Value::Array(rows)))
}

/// One row of `list_sessions`; a plain session has no role or state.
fn session_row(machine: &str, s: &SessionInfo) -> Value {
    let c = s.managed();
    let queued: Vec<&str> = c.map_or_else(Vec::new, |c| {
        c.queued.iter().map(|q| q.preview.as_str()).collect()
    });
    json!({
        "id": s.id,
        "machine": machine,
        "name": s.name(),
        "task": s.task,
        "provider": s.provider(),
        "role": c.map(|c| c.role),
        "state": c.map(|c| c.state),
        "stuck": c.is_some_and(|c| c.stuck),
        "changed_at": c.map(|c| c.changed_at),
        "turns": c.map_or(0, |c| c.turns),
        "last_reply": c.and_then(|c| c.last_reply.as_deref()),
        "carry_ons": c.map_or(0, |c| c.carry_ons),
        "queued": queued,
        "delivery": c.and_then(|c| c.delivery.as_ref()),
    })
}

/// The turns of session `id` of `p` (from its machine, or from every machine when no machine
/// lists it any more), or of every session of `p` but the server's own; a plain session's
/// screen instead.
pub(super) async fn read_session(
    server: &Server,
    p: &str,
    args: &Value,
) -> Result<ToolResult, String> {
    let id = id_arg(args, "id")?;
    // Without one, the last 7 days: 30 days of every session may be more than one answer
    // carries (the helper keeps an answer to the newest 50 turns per session and 2 MiB).
    let since = Some(since_arg(args)?.unwrap_or_else(|| now_ms().saturating_sub(SINCE_DEFAULT)));
    let client = server.view().await;
    let all = machines(&client);
    if server.role == crate::Role::Worker {
        let target = id.and_then(|id| find(&all, id));
        if id.is_none()
            || server.own_session.is_none()
            || target.is_some_and(|(m, s)| {
                !worker_child(server.own_session, m, s) || !in_project(s.project.as_deref(), p)
            })
        {
            return Err("Choose one of your direct child sessions".into());
        }
    }
    let every = || {
        (0..all.len())
            .filter(|&m| all[m].controllers)
            .collect::<Vec<_>>()
    };
    let (targets, listed) = match id.map(|id| (id, find(&all, id))) {
        Some((id, Some((_, s)))) if !in_project(s.project.as_deref(), p) => {
            return Err(not_ours(id, p));
        }
        Some((_, Some((m, s)))) if s.managed().is_none() => {
            let s = s.clone();
            return screen(server, &client, &all[m], m, &s).await;
        }
        Some((_, Some((m, _)))) => (vec![m], true),
        Some((_, None)) if server.role == crate::Role::Worker => (vec![0], false),
        Some((_, None)) | None => (every(), false),
    };
    // Asked of every machine at once, then answered one by one.
    let requests: Vec<(usize, u64)> = (targets.iter())
        .map(|&m| (m, client.read_turns(m, Some(p), id, since)))
        .collect();
    let mut found = Vec::new();
    let mut failures = Vec::new();
    for (m, request) in requests {
        match server.outcome(&client, m, request).await {
            Ok(Outcome::Turns(sessions)) => {
                found.extend(
                    sessions
                        .into_iter()
                        .filter(|s| {
                            server.role != crate::Role::Worker
                                || listed
                                || s.parent == server.own_session
                        })
                        .map(|s| (all[m].name.clone(), s)),
                );
            }
            Ok(Outcome::Failed(why)) | Err(why) => failures.push(why),
            Ok(other) => failures.push(unexpected(&other)),
        }
    }
    found.retain(|(_, s)| match id {
        Some(id) => s.id == id,
        None => Some(s.id) != server.own_session,
    });
    if let Some(id) = id
        && found.is_empty()
    {
        let why = (listed.then(|| failures.into_iter().next())).flatten();
        return Err(why.unwrap_or_else(|| not_ours(id, p)));
    }
    Ok(ToolResult::json(&turns(&found)))
}

/// The turns of `sessions` (each with its machine's name), oldest first: the newest
/// [`TURNS_MAX`], fewer if they come to more than [`TEXT_MAX`].
fn turns(sessions: &[(String, SessionTurns)]) -> Value {
    let mut all: Vec<(u64, Value)> = (sessions.iter())
        .flat_map(|(machine, s)| {
            s.turns.iter().map(move |t| {
                let turn = json!({
                    "session": s.id,
                    "machine": machine,
                    "name": session_name(s.task.as_deref()),
                    "task": s.task,
                    "from": t.from,
                    "prompt": t.prompt,
                    "reply": t.reply,
                    "asked_at": t.asked_at,
                    "answered_at": t.answered_at,
                });
                (t.asked_at, turn)
            })
        })
        .collect();
    // Stable: turns asked at the same time stay in their sessions' order.
    all.sort_by_key(|(at, _)| *at);
    let mut list: Vec<Value> = all.into_iter().map(|(_, turn)| turn).collect();
    let over = list.len().saturating_sub(TURNS_MAX);
    list.drain(..over);
    while !list.is_empty() && pretty_len(&list) > TEXT_MAX {
        list.remove(0);
    }
    Value::Array(list)
}

fn pretty_len(list: &[Value]) -> usize {
    serde_json::to_string_pretty(list).map_or(0, |text| text.len())
}

/// The text of plain session `s` on machine `m` as its screen shows it: attached at its own
/// size (so it isn't resized), read once the snapshot is in, detached.
async fn screen(
    server: &Server,
    client: &Client,
    machine: &Machine,
    m: usize,
    s: &SessionInfo,
) -> Result<ToolResult, String> {
    offline(machine)?;
    let _one = server.screen_reads.lock().await;
    client.attach(m, s.id, s.cols, s.rows);
    let deadline = Instant::now() + ANSWER_WITHIN;
    let read = server.until(deadline, || {
        client.lock(m).screens.get(&s.id).map(screen_text)
    });
    let text = read.await;
    client.detach(m, s.id);
    let text = text.ok_or_else(|| late(&machine.name))?;
    Ok(ToolResult::json(&json!({
        "session": s.id,
        "machine": machine.name,
        "name": s.name(),
        "task": s.task,
        "screen": last_bytes(&text, TEXT_MAX),
    })))
}

/// Every row of `screen` as shown, wrapped rows joined.
fn screen_text(screen: &Screen) -> String {
    let vt = screen.vt();
    let (rows, cols) = vt.size();
    let end = Pos {
        row: rows.get() - 1,
        col: cols.get() - 1,
    };
    text_between(vt, Pos { row: 0, col: 0 }, end)
}

/// The end of `text`: at most `max` bytes, cut at a character boundary.
fn last_bytes(text: &str, max: usize) -> &str {
    let mut start = text.len().saturating_sub(max);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// A worker of `p` called `name` on the named machine (this one by default), within the
/// start caps, with `prompt` queued as the controller's. The allowance is asked for only once
/// that machine can take the start.
pub(super) async fn start_session(
    server: &Server,
    p: &str,
    args: &Value,
) -> Result<ToolResult, String> {
    let client = server.view().await;
    unless_paused(&client)?;
    // The caps count a session without a name like any other name.
    let task = session_name_arg(args)?.unwrap_or_else(|| UNNAMED_SESSION.to_owned());
    let prompt = message_arg(args, "prompt")?;
    let provider = match text_arg(args, "provider")?.as_deref() {
        None | Some("claude") => AgentProvider::Claude,
        Some("codex") => AgentProvider::Codex,
        Some(other) => return Err(format!("Unknown provider {other}; choose claude or codex")),
    };
    let skip_permissions = match args.get("skip_permissions") {
        Some(value) => value
            .as_bool()
            .ok_or("skip_permissions must be a boolean")?,
        None => matches!(server.role, crate::Role::Project(_)),
    };
    let all = machines(&client);
    let m = match text_arg(args, "machine")? {
        None => 0,
        Some(name) => machine_named(&all, &name)?,
    };
    able(&all[m])?;
    if provider == AgentProvider::Codex && !all[m].codex_sessions {
        return Err(format!(
            "Update the helper on {} to start Codex sessions",
            all[m].name
        ));
    }
    let start = Allowance::Start {
        project: p.to_owned(),
        task: task.clone(),
    };
    let allowed = client.allow(0, start);
    done(server.outcome(&client, 0, allowed).await?)?;
    let (cols, rows) = START_SIZE;
    let from = Some(sender(server, p)?);
    let prompt = Some(prompt);
    let args = String::new();
    let new = NewSession {
        project: p,
        task: &task,
        cols,
        rows,
        without_direnv: false,
    };
    let request = match provider {
        AgentProvider::Claude => client.spawn_claude(
            m,
            new,
            ClaudeSpawn {
                skip_permissions,
                prompt,
                args,
                from,
            },
        ),
        AgentProvider::Codex => client.spawn_codex(
            m,
            new,
            CodexSpawn {
                skip_permissions,
                prompt,
                args,
                from,
            },
        ),
    };
    // A cold start can queue, undo the inherited environment, load the
    // project's own environment and then launch a host. Only this request
    // needs the longer deadline. Never repeat a possibly successful start.
    let deadline = Instant::now() + START_WITHIN;
    let outcome = server
        .until(deadline, || client.take_outcome(m, request))
        .await
        .ok_or_else(|| {
            format!(
                "Still waiting for {} to start the session. Check list_sessions before retrying.",
                all[m].name
            )
        })?;
    match outcome {
        Outcome::Spawned(id) => Ok(ToolResult::json(&json!({"id": id, "machine": all[m].name}))),
        Outcome::Failed(why) | Outcome::DirenvFailed(why) => Err(why),
        other => Err(unexpected(&other)),
    }
}

/// Queues `text` from the controller for session `id` of `p`.
pub(super) async fn send(server: &Server, p: &str, args: &Value) -> Result<ToolResult, String> {
    let client = server.view().await;
    unless_paused(&client)?;
    let id = required_id(args, "id")?;
    let text = message_arg(args, "text")?;
    let (m, s) = find_ours(&machines(&client), id, p)?;
    if server.role == crate::Role::Worker && !worker_child(server.own_session, m, &s) {
        return Err("Choose one of your direct child sessions".into());
    }
    let request = client.queue_message(m, id, sender(server, p)?, &text);
    done(server.outcome(&client, m, request).await?)?;
    Ok(ToolResult::ok(
        "Queued. Check list_sessions for delivery progress and read_session for the submitted turn.",
    ))
}

async fn set_task_repeat(server: &Server, p: &str, args: &Value) -> Result<ToolResult, String> {
    let client = server.view().await;
    unless_paused(&client)?;
    let controller = server
        .own_session
        .ok_or("A running project controller is required")?;
    let id = required_id(args, "id")?;
    let minutes = args["minutes"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .ok_or("minutes must be a nonnegative whole number")?;
    let text = if minutes == 0 {
        String::new()
    } else {
        message_arg(args, "text")?
    };
    let (machine, _) = find_ours(&machines(&client), id, p)?;
    if machine != 0 {
        return Err("Choose a worker on the controller's machine".into());
    }
    let request = client.set_task_repeat(controller, id, minutes, text);
    done(server.outcome(&client, 0, request).await?)?;
    Ok(ToolResult::ok(if minutes == 0 {
        "Schedule removed".into()
    } else {
        format!("This worker will repeat the instruction every {minutes} minutes when idle")
    }))
}

/// Names one session, found by its id alone (the server's own by default): any session may
/// rename itself, a worker also its direct children, a project's controller any session of `p`,
/// the root controller (`p` none) any session of a project.
pub(super) async fn rename_session(
    server: &Server,
    p: Option<&str>,
    args: &Value,
) -> Result<ToolResult, String> {
    let client = server.view().await;
    unless_paused(&client)?;
    let name = text_arg(args, "name")?.ok_or("name is required")?;
    let label = match name.trim() {
        "" => UNNAMED_SESSION,
        name => name,
    };
    let id = id_arg(args, "id")?
        .or(server.own_session)
        .ok_or("id is required")?;
    let own = Some(id) == server.own_session;
    let all = machines(&client);
    let (m, s) = match p {
        Some(p) => find_ours(&all, id, p)?,
        None => find(&all, id)
            .filter(|(_, s)| own || s.project.is_some())
            .map(|(m, s)| (m, s.clone()))
            .ok_or_else(|| format!("{id} is not a session of a project"))?,
    };
    if server.role == crate::Role::Worker && !own && !worker_child(server.own_session, m, &s) {
        return Err("Choose your own session or one of your direct child sessions".into());
    }
    offline(&all[m])?;
    let request = client.set_task(m, id, label);
    done(server.outcome(&client, m, request).await?)?;
    Ok(ToolResult::ok(match session_name(Some(label)) {
        Some(name) => format!("{id} is now called {name}"),
        None => format!("{id} has no name now: it shows its program's title"),
    }))
}

/// Ends session `id` of `p` (never the server's own): done once its machine no longer lists
/// it.
async fn end_session(server: &Server, p: &str, args: &Value) -> Result<ToolResult, String> {
    let client = server.view().await;
    unless_paused(&client)?;
    let id = required_id(args, "id")?;
    let all = machines(&client);
    let (m, s) = find_ours(&all, id, p)?;
    if Some(id) == server.own_session {
        return Err("That is your own session".to_owned());
    }
    if s.managed().is_some_and(|c| c.role != ClaudeRole::Worker) {
        return Err("Only workers and plain project sessions can be ended".into());
    }
    offline(&all[m])?;
    client.close(m, id);
    let deadline = Instant::now() + ANSWER_WITHIN;
    let gone = server.until(deadline, || {
        let listed = client.lock(m).sessions.iter().any(|s| s.id == id);
        (!listed).then_some(())
    });
    gone.await.ok_or_else(|| late(&all[m].name))?;
    Ok(ToolResult::ok(format!("Ended {id}")))
}

/// Posts a feed entry on this computer, with the server's own session as the poster: of `p`,
/// as its controller; without a project (`p` none), as the root controller, about no session.
/// `kind`: given, for `post_summary`; else the argument.
pub(super) async fn post(
    server: &Server,
    p: Option<&str>,
    args: &Value,
    kind: Option<FeedKind>,
) -> Result<ToolResult, String> {
    let client = server.view().await;
    unless_paused(&client)?;
    let summary = kind == Some(FeedKind::Summary);
    let kind = match kind {
        Some(kind) => kind,
        None => post_kind(&required_text(args, "kind")?)?,
    };
    let text = required_text(args, "text")?;
    let (task, links, session) = if summary {
        (None, Vec::new(), None)
    } else {
        let task = session_name_arg(args)?;
        let session = match p {
            Some(_) => id_arg(args, "session")?,
            None => None,
        };
        (task, links_arg(args)?, session)
    };
    let session = match (p, session) {
        (Some(p), Some(id)) => {
            let all = machines(&client);
            let (m, _) = find_ours(&all, id, p)?;
            Some(FeedSession {
                machine: all[m].id,
                id,
            })
        }
        _ => None,
    };
    let author = match p {
        Some(p) => FeedAuthor::Controller {
            project: p.to_owned(),
        },
        None => FeedAuthor::Root,
    };
    let entry = NewEntry {
        project: p.map(str::to_owned),
        author,
        kind,
        text,
        task,
        links,
        session,
    };
    // The feed's own rules and sentences, before anything goes out.
    let entry = check_entry(entry)?;
    let request = client.post(0, entry, server.own_session);
    done(server.outcome(&client, 0, request).await?)?;
    Ok(ToolResult::ok(if summary {
        "Posted the summary"
    } else {
        "Posted"
    }))
}

/// The feed entries of `p` (of every project and none, without one) from every machine,
/// oldest first: the newest [`FEED_MAX`], each with its machine's name.
pub(super) async fn read_feed(
    server: &Server,
    p: Option<&str>,
    args: &Value,
) -> Result<ToolResult, String> {
    let since = since_arg(args)?;
    let client = server.view().await;
    let mut entries: Vec<(String, FeedEntry)> = (machines(&client).into_iter())
        .flat_map(|machine| {
            let name = machine.name;
            (machine.feed.into_iter())
                .filter(|e| p.is_none_or(|p| in_project(e.project.as_deref(), p)))
                .filter(|e| since.is_none_or(|since| e.at >= since))
                .map(move |e| (name.clone(), e))
        })
        .collect();
    entries.sort_by_key(|(_, e)| (e.at, e.id));
    let over = entries.len().saturating_sub(FEED_MAX);
    entries.drain(..over);
    let rows: Vec<Value> = (entries.into_iter())
        .map(|(machine, entry)| {
            let mut row = serde_json::to_value(entry).unwrap_or_default();
            if let Value::Object(fields) = &mut row {
                fields.insert("machine".to_owned(), Value::String(machine));
            }
            row
        })
        .collect();
    Ok(ToolResult::json(&Value::Array(rows)))
}

/// Queues `text` from the controller for the root controller, within the tell cap. The
/// allowance is asked for only once the root's machine can take the message.
async fn tell_root(server: &Server, p: &str, args: &Value) -> Result<ToolResult, String> {
    let client = server.view().await;
    unless_paused(&client)?;
    let text = message_arg(args, "text")?;
    let all = machines(&client);
    let (m, root) = running(&all, is_root).ok_or_else(|| NO_ROOT.to_owned())?;
    able(&all[m])?;
    let tell = Allowance::Tell {
        from: Some(p.to_owned()),
        to: None,
    };
    let allowed = client.allow(0, tell);
    done(server.outcome(&client, 0, allowed).await?)?;
    let request = client.queue_message(m, root, controller(p), &text);
    done(server.outcome(&client, m, request).await?)?;
    Ok(ToolResult::ok("Queued for the root controller"))
}

/// The session (and its machine) that `which` picks: one on a connected machine first, so one
/// that only an offline machine's kept list names says so.
pub(super) fn running(
    all: &[Machine],
    which: impl Fn(&SessionInfo) -> bool,
) -> Option<(usize, Uuid)> {
    let found: Vec<(usize, Uuid)> = (all.iter().enumerate())
        .flat_map(|(m, machine)| {
            let picked = machine.sessions.iter().filter(|s| which(s));
            picked.map(move |s| (m, s.id))
        })
        .collect();
    (found.iter().find(|(m, _)| all[*m].connected))
        .or(found.first())
        .copied()
}

/// Whether `s` is a running Claude session in `role`.
pub(super) fn is_running(s: &SessionInfo, role: ClaudeRole) -> bool {
    s.status == SessionStatus::Running
        && s.managed()
            .is_some_and(|c| c.role == role && c.state != ClaudeState::Ended)
}

/// Whether `s` is a running root controller.
fn is_root(s: &SessionInfo) -> bool {
    is_running(s, ClaudeRole::Root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vilicus_client::TurnInfo;

    #[test]
    fn only_the_local_helper_can_identify_a_workers_children() {
        let parent = Some(Uuid::new_v4());
        let child = serde_json::from_value(json!({
            "id": Uuid::new_v4(), "command": "", "cwd": "", "title": "", "started_at": 0,
            "status": {"state":"running"}, "cols": 80, "rows": 24,
            "claude": {"role":"worker", "state":"idle", "parent":parent}
        }))
        .unwrap();
        assert!(worker_child(parent, 0, &child));
        assert!(!worker_child(parent, 1, &child));
        assert!(!worker_child(None, 0, &child));
    }

    fn session_turns(id: u128, task: &str, asked: &[u64], text: &str) -> SessionTurns {
        SessionTurns {
            id: Uuid::from_u128(id),
            parent: None,
            project: Some("Acme".into()),
            task: Some(task.into()),
            turns: (asked.iter())
                .map(|&at| TurnInfo {
                    prompt: format!("prompt {at}"),
                    from: MessageFrom::You { about: None },
                    reply: Some(text.to_owned()),
                    asked_at: at,
                    answered_at: Some(at + 1),
                })
                .collect(),
        }
    }

    fn asked(list: &Value) -> Vec<u64> {
        (list.as_array().unwrap().iter())
            .map(|t| t["asked_at"].as_u64().unwrap())
            .collect()
    }

    #[test]
    fn turns_are_merged_oldest_first_and_cut_to_the_newest_50() {
        let a: Vec<u64> = (0..40).map(|n| n * 2).collect();
        let b: Vec<u64> = (0..40).map(|n| n * 2 + 1).collect();
        let list = turns(&[
            ("ROG".into(), session_turns(1, "a", &a, "x")),
            ("Box".into(), session_turns(2, "b", &b, "y")),
        ]);
        let want: Vec<u64> = (30..80).collect();
        assert_eq!(asked(&list), want);
        assert_eq!(list[0]["machine"], "ROG");
        assert_eq!(list[0]["task"], "a");
        assert_eq!(list[1]["machine"], "Box");
    }

    #[test]
    fn turns_are_cut_to_200_kb_keeping_the_newest() {
        let big = "z".repeat(30_000);
        let list = turns(&[(
            "ROG".into(),
            session_turns(1, "a", &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10], &big),
        )]);
        let kept = asked(&list);
        assert!(kept.len() < 10 && !kept.is_empty(), "{kept:?}");
        assert_eq!(kept.last(), Some(&10));
        assert!(serde_json::to_string_pretty(&list).unwrap().len() <= TEXT_MAX);
    }

    #[test]
    fn the_screens_end_is_kept_whole_characters() {
        assert_eq!(last_bytes("abcdef", 3), "def");
        assert_eq!(last_bytes("ab", 3), "ab");
        // "é" is two bytes: a cut inside it moves past it.
        assert_eq!(last_bytes("aéb", 2), "b");
    }
}
