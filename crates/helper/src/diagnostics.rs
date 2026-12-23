//! Bounded per-session traces shared by the hook, helper and controller MCP processes.
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};
use vilicus_protocol::{ClaudeState, DiagnosticEvent, Uuid};

use crate::hook::HookFrame;

const FILE_BYTES: u64 = 64 * 1024;
const RETURN_EVENTS: usize = 100;

fn path(dir: &Path, id: Uuid) -> PathBuf {
    dir.join(format!("{id}.jsonl"))
}

// Hook application, status publication and the reporter can touch the same file within
// milliseconds. Give a concurrent writer a chance to finish without waiting indefinitely.
fn brief_lock(mut acquire: impl FnMut() -> Result<(), TryLockError>) -> io::Result<()> {
    for _ in 0..3 {
        match acquire() {
            Err(TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(1))
            }
            result => return result.map_err(Into::into),
        }
    }
    acquire().map_err(Into::into)
}

/// Avoid echoing provider-controlled payloads, even for an unknown hook name.
fn hook_name(frame: &HookFrame) -> &str {
    match frame.event["hook_event_name"].as_str() {
        Some(
            name @ ("SessionStart" | "SessionEnd" | "Stop" | "Interrupt" | "UserPromptSubmit"
            | "Notification" | "PostToolBatch" | "PostToolUse" | "PermissionRequest"),
        ) => name,
        _ => "unknown",
    }
}

/// Diagnostics are best effort. A busy or unavailable file must never hold up a hook
/// waiting for its acknowledgement or change the result of a controller action.
pub fn record(
    dir: &Path,
    id: Uuid,
    stage: &'static str,
    frame: Option<&HookFrame>,
    state: Option<ClaudeState>,
) {
    let event = DiagnosticEvent {
        at: crate::claude::now_ms(),
        stage: stage.to_owned(),
        message_id: None,
        frame: frame.map(|f| f.frame),
        related_session: None,
        hook: frame.map(|f| hook_name(f).to_owned()),
        state,
    };
    let _ = append(dir, id, &event);
}

/// Correlate terminal write requests with the eventual submit, without recording draft text.
pub(crate) fn delivery(
    dir: &Path,
    id: Uuid,
    message: Uuid,
    stage: &'static str,
    frame: Option<&HookFrame>,
) {
    let _ = append(
        dir,
        id,
        &DiagnosticEvent {
            at: crate::claude::now_ms(),
            stage: stage.into(),
            message_id: Some(message),
            hook: frame.map(|f| hook_name(f).to_owned()),
            frame: frame.map(|f| f.frame),
            related_session: None,
            state: None,
        },
    );
}

/// Link a controller's observation to the worker without logging the report text.
pub fn report_observed(dir: &Path, controller: Uuid, worker: Uuid) {
    let _ = append(
        dir,
        controller,
        &DiagnosticEvent {
            at: crate::claude::now_ms(),
            stage: "worker_report_observed".into(),
            message_id: None,
            hook: None,
            frame: None,
            related_session: Some(worker),
            state: None,
        },
    );
}

fn append(dir: &Path, id: Uuid, event: &DiagnosticEvent) -> io::Result<()> {
    crate::telemetry::Operation::Diagnostic(id, event).run(|| write_event(dir, id, event))
}

fn write_event(dir: &Path, id: Uuid, event: &DiagnosticEvent) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path(dir, id))?;
    brief_lock(|| file.try_lock())?;
    let mut line = serde_json::to_vec(event)?;
    line.push(b'\n');
    let len = file.seek(SeekFrom::End(0))?;
    if len + line.len() as u64 > FILE_BYTES {
        file.seek(SeekFrom::Start(len.saturating_sub(FILE_BYTES / 2)))?;
        let mut tail = Vec::new();
        file.read_to_end(&mut tail)?;
        file.rewind()?;
        file.set_len(0)?;
        if let Some(first) = tail.iter().position(|b| *b == b'\n') {
            file.write_all(&tail[first + 1..])?;
        }
    }
    file.write_all(&line)
}

pub(crate) fn read(dir: &Path, id: Uuid) -> io::Result<Vec<DiagnosticEvent>> {
    let mut file = match File::open(path(dir, id)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        result => result?,
    };
    brief_lock(|| file.try_lock_shared())?;
    let len = file.metadata()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(FILE_BYTES)))?;
    let mut bytes = Vec::new();
    file.take(FILE_BYTES).read_to_end(&mut bytes)?;
    let mut events: Vec<_> = bytes
        .rsplit(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
        .take(RETURN_EVENTS)
        .collect();
    events.reverse();
    Ok(events)
}

pub(crate) fn remove(dir: &Path, id: Uuid) {
    let _ = fs::remove_file(path(dir, id));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_keeps_a_bounded_tail_and_only_known_hook_names() {
        let dir = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        let frame = HookFrame {
            version: 1,
            frame: Uuid::new_v4(),
            session: id,
            pid: 0,
            created: 0,
            event: serde_json::json!({"hook_event_name":"private value", "prompt":"private prompt"}),
        };
        record(
            dir.path(),
            id,
            "test",
            Some(&frame),
            Some(ClaudeState::Idle),
        );
        let events = read(dir.path(), id).unwrap();
        assert_eq!(events[0].hook.as_deref(), Some("unknown"));
        assert_eq!(events[0].frame, Some(frame.frame));
        assert!(
            !fs::read_to_string(path(dir.path(), id))
                .unwrap()
                .contains("private")
        );
        let mut event = events[0].clone();
        for at in 0..650 {
            event.at = at;
            append(dir.path(), id, &event).unwrap();
        }
        assert!(fs::metadata(path(dir.path(), id)).unwrap().len() <= FILE_BYTES);
        let events = read(dir.path(), id).unwrap();
        assert_eq!(events.len(), RETURN_EVENTS);
        assert_eq!((events[0].at, events.last().unwrap().at), (550, 649));
        remove(dir.path(), id);
        assert!(read(dir.path(), id).unwrap().is_empty());
    }
}
