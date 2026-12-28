#![cfg(windows)]
//! What a session inherits from the helper's environment. In its own test binary: it changes
//! the process environment.

use std::{sync::Arc, time::Duration};

use tokio::time::{Instant, timeout_at};
use vilicus_helper::{
    session::{Session, SpawnSpec, StreamItem},
    shell::default_shell,
};
use vilicus_protocol::HISTORY_LINES;
use vilicus_term::Screen;

const TIMEOUT: Duration = Duration::from_secs(30);

#[tokio::test]
async fn sessions_do_not_inherit_claude_code_or_helper_variables() {
    let set = [
        ("CLAUDECODE", "1"),
        ("CLAUDE_PID", "4242"),
        ("CLAUDE_CODE_SESSION_ID", "s-1"),
        ("CLAUDE_CODE_CHILD_SESSION", "1"),
        ("CLAUDE_CODE_MESSAGING_TOKEN", "m-1"),
        // Windows variable names ignore case.
        ("Claude_Code_Session_Attended", "1"),
        ("VILICUS_TOKEN", "secret-token"),
        ("VILICUS_DETACHED", "1"),
        ("VILICUS_OTEL", "1"),
        ("OTEL_EXPORTER_OTLP_HEADERS", "x-test=private"),
        (
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            "http://localhost:4318/v1/traces",
        ),
        ("OTEL_SERVICE_NAME", "agent"),
        // An ordinary variable and a Claude Code setting still reach the session.
        ("VILICUS_TEST_KEPT", "kept"),
        ("CLAUDE_CODE_USE_BEDROCK", "bedrock"),
    ];
    for (name, value) in set {
        // SAFETY: Windows' environment block is synchronised; nothing else in this test
        // binary reads it concurrently.
        unsafe { std::env::set_var(name, value) };
    }
    let spec = SpawnSpec {
        shell: default_shell(),
        command: "Write-Output \"env:<$env:VILICUS_TEST_KEPT><$env:CLAUDE_CODE_USE_BEDROCK>\
                  [$env:CLAUDECODE][$env:CLAUDE_PID][$env:CLAUDE_CODE_SESSION_ID]\
                  [$env:CLAUDE_CODE_CHILD_SESSION][$env:CLAUDE_CODE_MESSAGING_TOKEN]\
                  [$env:CLAUDE_CODE_SESSION_ATTENDED][$env:VILICUS_TOKEN][$env:VILICUS_DETACHED]\
                  [$env:VILICUS_OTEL][$env:OTEL_EXPORTER_OTLP_HEADERS]\
                  [$env:OTEL_EXPORTER_OTLP_TRACES_ENDPOINT]<$env:OTEL_SERVICE_NAME>\""
            .into(),
        cols: 120,
        rows: 30,
        ..SpawnSpec::default()
    };
    let session = Session::spawn(spec, Arc::new(|| {})).expect("session starts");
    let a = session.attach(120, 30);
    let mut screen = Screen::from_snapshot(a.cols, a.rows, HISTORY_LINES, &a.snapshot);
    let mut rx = a.rx;
    let deadline = Instant::now() + TIMEOUT;
    let line = loop {
        let text = screen.vt().contents();
        // The output line, once the prompt after it shows it is complete.
        if let Some(line) = text.lines().find(|l| l.trim().starts_with("env:"))
            && text.lines().any(|l| l.starts_with("PS "))
        {
            break line.trim().to_owned();
        }
        match timeout_at(deadline, rx.recv()).await {
            Ok(Ok(StreamItem::Output(data))) => {
                screen.process(&data);
            }
            Ok(Ok(StreamItem::Resized { cols, rows })) => screen.resize(cols, rows),
            other => panic!("no output: {other:?}; screen: {text}"),
        }
    };
    assert_eq!(line, "env:<kept><bedrock>[][][][][][][][][][][]<agent>");
}
