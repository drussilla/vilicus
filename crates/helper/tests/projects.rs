#![cfg(windows)]
//! Projects over the WebSocket: who gets them, request ids, and project sessions. The hub runs
//! a fake `.cmd` direnv and keeps its projects in memory; nothing here touches the real
//! `%APPDATA%\vilicus`.

#[allow(dead_code)] // each test file uses only part of it
mod common;

use std::{path::PathBuf, time::Duration};

use common::*;
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;
use vilicus_helper::{HubConfig, direnv::Direnv, shell::default_shell};
use vilicus_protocol::{
    ClientMsg, FEATURE_PROJECT_FOLDERS, FEATURE_PROJECTS, ProjectInfo, ServerMsg,
};

const WAIT: Duration = Duration::from_secs(2);

fn config(direnv: Option<PathBuf>) -> HubConfig {
    HubConfig {
        token: TOKEN.into(),
        hostname: "test-host".into(),
        shell: default_shell(),
        direnv: direnv.map_or_else(Direnv::default, |program| Direnv {
            program,
            ..Direnv::default()
        }),
        ..Default::default()
    }
}

fn folder(dir: &tempfile::TempDir) -> String {
    dir.path().to_string_lossy().into_owned()
}

async fn expect_projects(ws: &mut Ws) -> Vec<ProjectInfo> {
    match recv_until(ws, |m| matches!(m, ServerMsg::Projects { .. }), TIMEOUT).await {
        Some(ServerMsg::Projects { projects }) => projects,
        other => panic!("expected projects, got {other:?}"),
    }
}

async fn expect_ok(ws: &mut Ws, request: u64) {
    let ok = recv_until(
        ws,
        |m| matches!(m, ServerMsg::Ok { request: r } if *r == request),
        TIMEOUT,
    )
    .await;
    assert!(ok.is_some(), "no ok for request {request}");
}

async fn expect_error(ws: &mut Ws) -> (String, Option<u64>) {
    match recv_until(ws, |m| matches!(m, ServerMsg::Error { .. }), TIMEOUT).await {
        Some(ServerMsg::Error {
            message, request, ..
        }) => (message, request),
        other => panic!("expected error, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn projects_go_only_to_clients_that_ask() {
    let (addr, _hub) = start_with(config(None)).await;
    let dir = tempfile::tempdir().unwrap();
    let (mut a, a_features) = connect_with_features(addr, TOKEN, &[FEATURE_PROJECTS]).await;
    assert_eq!(a_features, [FEATURE_PROJECTS]);
    assert!(matches!(
        next(&mut a, TIMEOUT).await,
        Next::Msg(ServerMsg::Sessions { .. })
    ));
    match next(&mut a, TIMEOUT).await {
        Next::Msg(ServerMsg::Projects { projects }) => assert!(projects.is_empty()),
        other => panic!("expected projects, got {other:?}"),
    }
    let (mut b, _) = connect_with_features(addr, TOKEN, &[]).await;
    assert!(matches!(
        next(&mut b, TIMEOUT).await,
        Next::Msg(ServerMsg::Sessions { .. })
    ));

    send(&mut a, set_project("Acme", &folder(&dir), false, Some(1))).await;
    // `ok` and the new list come from different tasks, in either order.
    let (mut got_ok, mut projects) = (false, None);
    while !(got_ok && projects.is_some()) {
        match recv_until(
            &mut a,
            |m| matches!(m, ServerMsg::Ok { .. } | ServerMsg::Projects { .. }),
            TIMEOUT,
        )
        .await
        {
            Some(ServerMsg::Ok { request }) => {
                assert_eq!(request, 1);
                got_ok = true;
            }
            Some(ServerMsg::Projects { projects: list }) => projects = Some(list),
            other => panic!("expected ok and projects, got {other:?}"),
        }
    }
    let projects = projects.unwrap();
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0].name, "Acme");

    let seen = recv_until(
        &mut b,
        |m| matches!(m, ServerMsg::Projects { .. } | ServerMsg::Ok { .. }),
        WAIT,
    )
    .await;
    assert!(seen.is_none(), "a plain client received {seen:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn folder_browser_lists_directories_only_for_the_requesting_window() {
    use vilicus_protocol::FEATURE_FOLDER_BROWSER;
    let (addr, _hub) = start_with(config(None)).await;
    let dir = tempfile::tempdir().unwrap();
    let child = dir.path().join("remote project");
    std::fs::create_dir(&child).unwrap();
    std::fs::write(dir.path().join("file"), b"").unwrap();
    let (mut window, features) =
        connect_with_features(addr, TOKEN, &[FEATURE_PROJECTS, FEATURE_FOLDER_BROWSER]).await;
    assert!(features.iter().any(|f| f == FEATURE_FOLDER_BROWSER));
    let (mut older, _) = connect_with_features(addr, TOKEN, &[FEATURE_PROJECTS]).await;
    let request = || ClientMsg::ListFolders {
        path: Some(folder(&dir)),
        after: None,
        request: 17,
    };
    send(&mut window, request()).await;
    let reply = recv_until(
        &mut window,
        |m| matches!(m, ServerMsg::Folders { .. }),
        TIMEOUT,
    )
    .await;
    let Some(ServerMsg::Folders {
        request: 17,
        listing,
    }) = reply
    else {
        panic!("missing folder listing")
    };
    assert_eq!(listing.folders.len(), 1);
    assert_eq!(listing.folders[0].name, "remote project");
    assert_eq!(listing.folders[0].path, child.to_str().unwrap());
    send(&mut older, request()).await;
    assert_eq!(expect_error(&mut older).await.1, Some(17));
}

/// `set_project` asking the helper to create a missing folder.
fn creating(name: &str, folder: &str, request: u64) -> ClientMsg {
    match set_project(name, folder, false, Some(request)) {
        ClientMsg::SetProject {
            description,
            name,
            previous_name,
            color,
            folder,
            direnv,
            request,
            ..
        } => ClientMsg::SetProject {
            description,
            name,
            previous_name,
            color,
            folder,
            direnv,
            create_folder: true,
            request,
        },
        _ => unreachable!(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_folder_is_reported_and_then_created() {
    let (addr, _hub) = start_with(config(None)).await;
    let dir = tempfile::tempdir().unwrap();
    let new = dir.path().join("New").join("Deeper");
    let new_text = new.to_string_lossy().into_owned();
    let (mut a, features) =
        connect_with_features(addr, TOKEN, &[FEATURE_PROJECTS, FEATURE_PROJECT_FOLDERS]).await;
    assert!(features.iter().any(|f| f == FEATURE_PROJECT_FOLDERS));
    assert!(expect_projects(&mut a).await.is_empty());

    send(&mut a, set_project("Acme", &new_text, false, Some(1))).await;
    let answer = recv_until(
        &mut a,
        |m| {
            matches!(
                m,
                ServerMsg::FolderMissing { .. } | ServerMsg::Error { .. } | ServerMsg::Ok { .. }
            )
        },
        TIMEOUT,
    )
    .await;
    match answer {
        Some(ServerMsg::FolderMissing { request, folder }) => {
            assert_eq!(request, 1);
            assert_eq!(folder, new_text);
        }
        other => panic!("expected folder_missing, got {other:?}"),
    }
    assert!(!new.exists(), "nothing created before the confirm");
    let stray = recv_until(&mut a, |m| matches!(m, ServerMsg::Projects { .. }), WAIT).await;
    assert!(stray.is_none(), "nothing stored: {stray:?}");

    send(&mut a, creating("Acme", &new_text, 2)).await;
    // `ok` and the new list come from different tasks, in either order.
    let (mut got_ok, mut projects) = (false, None);
    while !(got_ok && projects.is_some()) {
        match recv_until(
            &mut a,
            |m| {
                matches!(
                    m,
                    ServerMsg::Ok { .. } | ServerMsg::Projects { .. } | ServerMsg::Error { .. }
                )
            },
            TIMEOUT,
        )
        .await
        {
            Some(ServerMsg::Ok { request }) => {
                assert_eq!(request, 2);
                got_ok = true;
            }
            Some(ServerMsg::Projects { projects: list }) => projects = Some(list),
            other => panic!("expected ok and projects, got {other:?}"),
        }
    }
    assert!(new.is_dir());
    let projects = projects.unwrap();
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0].folder, new_text);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_window_still_gets_folder_not_found() {
    let (addr, _hub) = start_with(config(None)).await;
    let dir = tempfile::tempdir().unwrap();
    let new = dir.path().join("New");
    let new_text = new.to_string_lossy().into_owned();
    let (mut a, features) = connect_with_features(addr, TOKEN, &[FEATURE_PROJECTS]).await;
    assert!(!features.iter().any(|f| f == FEATURE_PROJECT_FOLDERS));
    assert!(expect_projects(&mut a).await.is_empty());
    send(&mut a, set_project("Acme", &new_text, false, Some(1))).await;
    assert_eq!(
        expect_error(&mut a).await,
        (format!("Folder not found: {new_text}"), Some(1))
    );
    assert!(!new.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_project_reaches_every_featured_client() {
    let (addr, _hub) = start_with(config(None)).await;
    let dir = tempfile::tempdir().unwrap();
    let (mut a, _) = connect_with_features(addr, TOKEN, &[FEATURE_PROJECTS]).await;
    let (mut b, _) = connect_with_features(addr, TOKEN, &[FEATURE_PROJECTS]).await;
    // Both have their hello projects (empty) before the change.
    assert!(expect_projects(&mut a).await.is_empty());
    assert!(expect_projects(&mut b).await.is_empty());

    // No request id: no `ok`, but the list still goes out.
    send(&mut a, set_project("Acme", &folder(&dir), false, None)).await;
    assert_eq!(expect_projects(&mut a).await[0].name, "Acme");
    assert_eq!(expect_projects(&mut b).await[0].name, "Acme");
    let stray = recv_until(&mut a, |m| matches!(m, ServerMsg::Ok { .. }), WAIT).await;
    assert!(stray.is_none(), "ok without a request id: {stray:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_session_runs_with_its_environment() {
    let tools = tempfile::tempdir().unwrap();
    let fake = fake_direnv(tools.path(), r#"echo {"VILICUS_FROM":"from-direnv"}"#);
    let work = tempfile::tempdir().unwrap();
    let (addr, _hub) = start_with(config(Some(fake))).await;
    let (mut a, _) = connect_with_features(addr, TOKEN, &[FEATURE_PROJECTS]).await;
    let (mut b, _) = connect_with_features(addr, TOKEN, &[FEATURE_PROJECTS]).await;
    send(&mut a, set_project("Acme", &folder(&work), true, Some(1))).await;
    expect_ok(&mut a, 1).await;

    let command = "Write-Output \"v:<$env:VILICUS_FROM>\"";
    send(&mut a, spawn_in("Acme", Some("Fix bug"), command, 7)).await;
    let reply = recv_until(
        &mut a,
        |m| matches!(m, ServerMsg::Spawned { .. } | ServerMsg::Error { .. }),
        TIMEOUT,
    )
    .await;
    let session = match reply {
        Some(ServerMsg::Spawned { session, request }) => {
            assert_eq!(request, Some(7));
            session
        }
        other => panic!("expected spawned, got {other:?}"),
    };
    assert_eq!(session.project.as_deref(), Some("Acme"));
    assert_eq!(session.task.as_deref(), Some("Fix bug"));
    attach_until(&mut a, session.id, 100, 30, |row| row == "v:<from-direnv>").await;

    let seen = sessions_until(
        &mut b,
        |list| {
            list.iter().any(|s| {
                s.id == session.id
                    && s.project.as_deref() == Some("Acme")
                    && s.task.as_deref() == Some("Fix bug")
            })
        },
        TIMEOUT,
    )
    .await;
    assert!(seen.is_some(), "the second client never saw the labels");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_still_starting_follows_its_projects_new_name() {
    let tools = tempfile::tempdir().unwrap();
    // It says that it runs, then waits until the test lets it go on.
    let fake = fake_direnv(
        tools.path(),
        "type nul > \"%~dp0running\"\r\n:wait\r\nif exist \"%~dp0go\" goto done\r\n\
         ping -n 2 127.0.0.1 >nul\r\ngoto wait\r\n:done\r\necho {\"FROM\":\"direnv\"}\r\n",
    );
    let work = tempfile::tempdir().unwrap();
    let (addr, hub) = start_with(config(Some(fake))).await;
    let (mut a, _) = connect_with_features(addr, TOKEN, &[FEATURE_PROJECTS]).await;
    send(&mut a, set_project("Acme", &folder(&work), true, Some(1))).await;
    expect_ok(&mut a, 1).await;
    send(
        &mut a,
        spawn_in("Acme", Some("Fix bug"), "Write-Output x", 7),
    )
    .await;
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    while !tools.path().join("running").exists() {
        assert!(tokio::time::Instant::now() < deadline, "direnv never ran");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Renamed twice meanwhile; neither waits for the start.
    let mut acme = hub.projects().remove(0);
    for (from, to) in [("Acme", "Globex"), ("Globex", "Initech")] {
        acme.name = to.into();
        hub.set_project(acme.clone(), Some(from.into())).unwrap();
    }
    assert!(hub.list().is_empty(), "it started before direnv answered");
    std::fs::write(tools.path().join("go"), "").unwrap();
    let reply = recv_until(
        &mut a,
        |m| matches!(m, ServerMsg::Spawned { .. } | ServerMsg::Error { .. }),
        TIMEOUT,
    )
    .await;
    let Some(ServerMsg::Spawned { session, .. }) = reply else {
        panic!("expected spawned, got {reply:?}");
    };
    assert_eq!(session.project.as_deref(), Some("Initech"));
    assert_eq!(session.task.as_deref(), Some("Fix bug"));
    let listed = hub.list();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].project.as_deref(), Some("Initech"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_direnv_failure_echoes_its_request_and_can_be_passed_over() {
    let tools = tempfile::tempdir().unwrap();
    let fake = fake_direnv(
        tools.path(),
        "echo the .envrc is untrusted 1>&2\r\nexit /b 1\r\n",
    );
    let work = tempfile::tempdir().unwrap();
    let (addr, hub) = start_with(config(Some(fake))).await;
    let (mut a, _) = connect_with_features(addr, TOKEN, &[FEATURE_PROJECTS]).await;
    send(&mut a, set_project("Acme", &folder(&work), true, Some(1))).await;
    expect_ok(&mut a, 1).await;

    send(&mut a, spawn_in("Acme", None, "Write-Output x", 8)).await;
    match recv_until(&mut a, |m| matches!(m, ServerMsg::Error { .. }), TIMEOUT).await {
        Some(ServerMsg::Error {
            message,
            request: Some(8),
            direnv: true,
        }) => {
            assert!(message.contains("the .envrc is untrusted"), "{message}");
            assert!(!message.starts_with("spawn failed"), "{message}");
        }
        other => panic!("expected direnv's failure, got {other:?}"),
    }
    assert!(hub.list().is_empty(), "a refused spawn left a session");

    let mut again = spawn_in("Acme", Some("Fix bug"), "Write-Output 'v:<plain>'", 9);
    if let ClientMsg::Spawn { without_direnv, .. } = &mut again {
        *without_direnv = true;
    }
    send(&mut a, again).await;
    let reply = recv_until(
        &mut a,
        |m| matches!(m, ServerMsg::Spawned { .. } | ServerMsg::Error { .. }),
        TIMEOUT,
    )
    .await;
    let Some(ServerMsg::Spawned {
        session,
        request: Some(9),
    }) = reply
    else {
        panic!("expected spawned, got {reply:?}");
    };
    assert_eq!(session.project.as_deref(), Some("Acme"));
    assert_eq!(session.task.as_deref(), Some("Fix bug"));
    attach_until(&mut a, session.id, 100, 30, |row| row == "v:<plain>").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removed_project_is_refused_with_its_request() {
    let work = tempfile::tempdir().unwrap();
    let (addr, _hub) = start_with(config(None)).await;
    let (mut a, _) = connect_with_features(addr, TOKEN, &[FEATURE_PROJECTS]).await;
    send(&mut a, set_project("Acme", &folder(&work), false, Some(1))).await;
    expect_ok(&mut a, 1).await;
    let remove = ClientMsg::RemoveProject {
        name: "Acme".into(),
        request: Some(2),
    };
    send(&mut a, remove).await;
    expect_ok(&mut a, 2).await;

    send(&mut a, spawn_in("Acme", None, "Write-Output x", 9)).await;
    // Starting without direnv wouldn't help, so it isn't marked as direnv's failure.
    let reply = recv_until(&mut a, |m| matches!(m, ServerMsg::Error { .. }), TIMEOUT).await;
    assert_eq!(
        reply,
        Some(ServerMsg::Error {
            message: "Project Acme has no folder on test-host".into(),
            request: Some(9),
            direnv: false,
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_task_answers_with_ok_or_error() {
    let work = tempfile::tempdir().unwrap();
    let (addr, _hub) = start_with(config(None)).await;
    let (mut a, _) = connect_with_features(addr, TOKEN, &[FEATURE_PROJECTS]).await;
    send(&mut a, set_project("Acme", &folder(&work), false, Some(1))).await;
    expect_ok(&mut a, 1).await;
    send(&mut a, spawn_in("Acme", Some("One"), "Write-Output x", 2)).await;
    let spawned = recv_until(&mut a, |m| matches!(m, ServerMsg::Spawned { .. }), TIMEOUT).await;
    let id = match spawned {
        Some(ServerMsg::Spawned { session, .. }) => session.id,
        other => panic!("expected spawned, got {other:?}"),
    };
    let set = |task: &str, request| ClientMsg::SetTask {
        id,
        task: task.into(),
        request: Some(request),
    };
    send(&mut a, set("Two", 3)).await;
    expect_ok(&mut a, 3).await;
    send(&mut a, set("  ", 4)).await;
    let (_, request) = expect_error(&mut a).await;
    assert_eq!(request, Some(4));
}

/// The next frame within `within` that `pred` accepts, skipping others; panics if the spawn
/// with request `spawn` is answered first (it must still be pending).
async fn while_pending(
    ws: &mut Ws,
    spawn: u64,
    within: Duration,
    mut pred: impl FnMut(&Message) -> bool,
) -> Option<Message> {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        match tokio::time::timeout_at(deadline, ws.next()).await {
            Err(_) | Ok(None | Some(Err(_))) => return None,
            Ok(Some(Ok(frame))) => {
                if let Message::Text(text) = &frame
                    && let Ok(ServerMsg::Spawned { request, .. } | ServerMsg::Error { request, .. }) =
                        ServerMsg::from_json(text.as_str())
                {
                    assert_ne!(
                        request,
                        Some(spawn),
                        "the slow spawn was answered too early"
                    );
                }
                if pred(&frame) {
                    return Some(frame);
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_spawn_does_not_hold_up_the_connection() {
    // About 7 s of direnv: longer than the ~1 s a ping or a request may take meanwhile.
    let tools = tempfile::tempdir().unwrap();
    let fake = fake_direnv(
        tools.path(),
        "ping -n 8 127.0.0.1 >nul\r\necho {\"VILICUS_SLOW\":\"yes\"}\r\n",
    );
    let work = tempfile::tempdir().unwrap();
    let mut cfg = config(Some(fake));
    cfg.direnv.timeout = Duration::from_secs(20);
    let (addr, _hub) = start_with(cfg).await;
    let (mut a, _) = connect_with_features(addr, TOKEN, &[FEATURE_PROJECTS]).await;
    send(&mut a, set_project("Acme", &folder(&work), true, Some(1))).await;
    expect_ok(&mut a, 1).await;

    let started = tokio::time::Instant::now();
    send(&mut a, spawn_in("Acme", Some("Slow"), "Write-Output x", 11)).await;
    // The client's keep-alive: tungstenite answers a ping only while the helper reads.
    a.send(Message::Ping(b"alive".to_vec().into()))
        .await
        .unwrap();
    let pong = while_pending(&mut a, 11, Duration::from_secs(1), |f| {
        matches!(f, Message::Pong(_))
    })
    .await;
    assert!(pong.is_some(), "no pong while the spawn was pending");
    send(&mut a, ClientMsg::List).await;
    let listed = while_pending(&mut a, 11, Duration::from_secs(1), |f| {
        matches!(f, Message::Text(t)
            if matches!(ServerMsg::from_json(t.as_str()), Ok(ServerMsg::Sessions { .. })))
    })
    .await;
    assert!(
        listed.is_some(),
        "no answer to list while the spawn was pending"
    );

    let reply = recv_until(
        &mut a,
        |m| matches!(m, ServerMsg::Spawned { .. } | ServerMsg::Error { .. }),
        TIMEOUT,
    )
    .await;
    match reply {
        Some(ServerMsg::Spawned { session, request }) => {
            assert_eq!(request, Some(11));
            assert_eq!(session.task.as_deref(), Some("Slow"));
        }
        other => panic!("expected spawned, got {other:?}"),
    }
    assert!(
        started.elapsed() >= Duration::from_secs(5),
        "direnv wasn't slow: {:?}",
        started.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_did_not_ask_cannot_change_projects() {
    let work = tempfile::tempdir().unwrap();
    let (addr, hub) = start_with(config(None)).await;
    let mut plain = connect(addr, TOKEN).await;
    send(
        &mut plain,
        set_project("Acme", &folder(&work), false, Some(5)),
    )
    .await;
    let reply = recv_until(
        &mut plain,
        |m| matches!(m, ServerMsg::Ok { .. } | ServerMsg::Error { .. }),
        TIMEOUT,
    )
    .await;
    match reply {
        Some(ServerMsg::Error {
            message, request, ..
        }) => {
            assert_eq!(request, Some(5));
            assert!(message.contains("doesn't support projects"), "{message}");
        }
        other => panic!("expected error, got {other:?}"),
    }
    assert!(hub.projects().is_empty(), "the project was stored anyway");
}
