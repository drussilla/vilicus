#![cfg(windows)]
//! A helper started from a shell that had a direnv environment loaded. In its own test
//! binary: it changes the process environment.

#[allow(dead_code)] // each test file uses only part of it
mod common;

use common::*;
use vilicus_helper::{HubConfig, direnv::Direnv, shell::default_shell};
use vilicus_protocol::{FEATURE_PROJECTS, ServerMsg};

/// SAFETY of the `set_var` calls: Windows' environment block is synchronised, and both tests
/// set the same values, so it doesn't matter which runs first.
fn pretend_direnv_was_loaded() {
    unsafe {
        std::env::set_var("DIRENV_DIFF", "x");
        std::env::set_var("VILICUS_LEAK", "leaked");
    }
}

fn config(program: std::path::PathBuf) -> HubConfig {
    HubConfig {
        token: TOKEN.into(),
        hostname: "test-host".into(),
        shell: default_shell(),
        direnv: Direnv {
            program,
            ..Direnv::default()
        },
        ..Default::default()
    }
}

/// Undoes the inherited state at the drive root (where the helper looks for it) and loads a
/// variable in a project folder.
const FAKE: &str = r#"if /i "%CD%"=="%SystemDrive%\" (echo {"DIRENV_DIFF":null,"VILICUS_LEAK":null}) else (echo {"VILICUS_PROJECT_VAR":"p"})"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plain_session_does_not_inherit_the_direnv_environment() {
    pretend_direnv_was_loaded();
    let tools = tempfile::tempdir().unwrap();
    let (addr, _hub) = start_with(config(fake_direnv(tools.path(), FAKE))).await;
    let mut ws = connect(addr, TOKEN).await;
    let session = spawn(&mut ws, "Write-Output \"leak:<$env:VILICUS_LEAK>\"").await;
    attach_until(&mut ws, session.id, 100, 30, |row| row == "leak:<>").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_environment_that_cannot_be_undone_stops_project_sessions_only() {
    pretend_direnv_was_loaded();
    let tools = tempfile::tempdir().unwrap();
    let fake = fake_direnv(tools.path(), "echo it broke 1>&2\r\nexit /b 1\r\n");
    let work = tempfile::tempdir().unwrap();
    let (addr, _hub) = start_with(config(fake)).await;
    let (mut ws, _) = connect_with_features(addr, TOKEN, &[FEATURE_PROJECTS]).await;
    send(
        &mut ws,
        set_project("Acme", &work.path().to_string_lossy(), false, Some(1)),
    )
    .await;
    recv_until(&mut ws, |m| matches!(m, ServerMsg::Ok { .. }), TIMEOUT)
        .await
        .expect("ok");

    send(&mut ws, spawn_in("Acme", None, "Write-Output x", 2)).await;
    match recv_until(&mut ws, |m| matches!(m, ServerMsg::Error { .. }), TIMEOUT).await {
        Some(ServerMsg::Error {
            message, request, ..
        }) => {
            assert_eq!(request, Some(2));
            assert!(message.contains("can't undo it"), "{message}");
        }
        other => panic!("expected error, got {other:?}"),
    }
    // A plain session still starts.
    let session = spawn(&mut ws, "Write-Output plain-ok").await;
    attach_until(&mut ws, session.id, 100, 30, |row| row == "plain-ok").await;
}
