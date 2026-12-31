#![cfg(windows)]

#[allow(dead_code)] // each test file uses only part of it
mod common;

use std::time::Duration;

use common::*;
use vilicus_protocol::{
    ClientMsg, DesktopState, FEATURE_SESSION_UPDATES, ServerMsg, SessionStatus,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrong_token_is_rejected() {
    let (addr, _hub) = start(TOKEN).await;
    let mut ws = open(addr).await;
    send(&mut ws, auth("wrong-token", 1)).await;
    match next(&mut ws, TIMEOUT).await {
        Next::Msg(ServerMsg::AuthFailed { reason }) => assert_eq!(reason, "invalid token"),
        other => panic!("expected auth_failed, got {other:?}"),
    }
    let after = next(&mut ws, TIMEOUT).await;
    assert!(
        matches!(after, Next::Ended),
        "expected the end, got {after:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrong_protocol_is_rejected() {
    let (addr, _hub) = start(TOKEN).await;
    let mut ws = open(addr).await;
    send(&mut ws, auth(TOKEN, 2)).await;
    match next(&mut ws, TIMEOUT).await {
        Next::Msg(ServerMsg::AuthFailed { reason }) => {
            assert!(
                reason.contains('2') && reason.contains('1'),
                "reason names both versions: {reason}"
            );
        }
        other => panic!("expected auth_failed, got {other:?}"),
    }
    let after = next(&mut ws, TIMEOUT).await;
    assert!(
        matches!(after, Next::Ended),
        "expected the end, got {after:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawning_replies_to_the_requester_and_broadcasts_the_session() {
    let (addr, _hub) = start(TOKEN).await;
    let mut a = connect(addr, TOKEN).await;
    let mut b = connect(addr, TOKEN).await;
    // B's first message after auth_ok is the (empty) list.
    match next(&mut b, TIMEOUT).await {
        Next::Msg(ServerMsg::Sessions { sessions }) => assert!(sessions.is_empty()),
        other => panic!("expected sessions, got {other:?}"),
    }
    let session = spawn(&mut a, "Write-Output vilicus-hello").await;
    assert_eq!(session.command, "Write-Output vilicus-hello");
    assert_eq!(session.status, SessionStatus::Running);
    assert_eq!((session.cols, session.rows), (100, 30));
    let id = session.id;
    let check_b = |msg: &ServerMsg| {
        assert!(
            !matches!(msg, ServerMsg::Spawned { .. }),
            "B received A's spawned reply"
        );
    };
    let seen = recv_until(
        &mut b,
        |msg| {
            check_b(msg);
            matches!(msg, ServerMsg::Sessions { sessions } if sessions.iter().any(|s| s.id == id))
        },
        TIMEOUT,
    )
    .await;
    assert!(seen.is_some(), "B never saw the new session");
    attach_until(&mut a, id, 100, 30, |row| row == "vilicus-hello").await;

    // B's own snapshot marks the end of the earlier messages on its stream.
    send(
        &mut b,
        ClientMsg::Attach {
            id,
            cols: 100,
            rows: 30,
        },
    )
    .await;
    let snapshot = recv_until(
        &mut b,
        |msg| {
            check_b(msg);
            matches!(msg, ServerMsg::Snapshot { id: got, .. } if *got == id)
        },
        TIMEOUT,
    )
    .await;
    assert!(snapshot.is_some(), "B never received its snapshot");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resize_from_viewer_is_streamed_to_others() {
    let (addr, _hub) = start(TOKEN).await;
    let mut a = connect(addr, TOKEN).await;
    let id = spawn(&mut a, "").await.id;
    attach_until(&mut a, id, 100, 30, is_prompt).await;

    let mut b = connect(addr, TOKEN).await;
    send(
        &mut b,
        ClientMsg::Attach {
            id,
            cols: 80,
            rows: 24,
        },
    )
    .await;
    // Another viewer is attached, so B's attach doesn't resize the session.
    match recv_until(&mut b, |m| matches!(m, ServerMsg::Snapshot { .. }), TIMEOUT).await {
        Some(ServerMsg::Snapshot { cols, rows, .. }) => assert_eq!((cols, rows), (100, 30)),
        other => panic!("expected snapshot, got {other:?}"),
    }
    send(&mut b, ClientMsg::List).await;
    let sessions = sessions_until(&mut b, |s| s.iter().any(|s| s.id == id), TIMEOUT)
        .await
        .unwrap();
    assert_eq!((sessions[0].cols, sessions[0].rows), (100, 30));

    send(
        &mut b,
        ClientMsg::Resize {
            id,
            cols: 80,
            rows: 24,
        },
    )
    .await;
    let resized = recv_until(&mut a, |m| matches!(m, ServerMsg::Resized { .. }), TIMEOUT).await;
    match resized {
        Some(ServerMsg::Resized { id: i, cols, rows }) => {
            assert_eq!(i, id);
            assert_eq!((cols, rows), (80, 24));
        }
        other => panic!("expected resized, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn close_removes_session() {
    let (addr, hub) = start(TOKEN).await;
    let mut ws = connect(addr, TOKEN).await;
    let id = spawn(&mut ws, "").await.id;
    attach_until(&mut ws, id, 100, 30, is_prompt).await;
    assert_eq!(hub.list().len(), 1);

    send(&mut ws, ClientMsg::Close { id }).await;
    let sessions = sessions_until(&mut ws, |s| s.iter().all(|s| s.id != id), TIMEOUT).await;
    assert_eq!(sessions, Some(vec![]));
    assert!(hub.list().is_empty());
    // The id is gone for good.
    send(
        &mut ws,
        ClientMsg::Input {
            id,
            data: b"x".to_vec(),
        },
    )
    .await;
    let reply = recv_until(&mut ws, |m| matches!(m, ServerMsg::Error { .. }), TIMEOUT).await;
    match reply {
        Some(ServerMsg::Error { message, .. }) => assert!(message.contains("unknown session")),
        other => panic!("expected error, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exit_code_is_reported_and_session_kept() {
    let (addr, _hub) = start(TOKEN).await;
    let mut ws = connect(addr, TOKEN).await;
    let id = spawn(&mut ws, "exit 3").await.id;
    let exited = |s: &[vilicus_protocol::SessionInfo]| {
        s.iter()
            .any(|s| s.id == id && s.status == SessionStatus::Exited { code: 3 })
    };
    assert!(sessions_until(&mut ws, exited, TIMEOUT).await.is_some());

    send(
        &mut ws,
        ClientMsg::Input {
            id,
            data: b"echo hi\r".to_vec(),
        },
    )
    .await;
    send(&mut ws, ClientMsg::List).await;
    // Requests are handled in order, so the attach's snapshot (a reply to this client only)
    // arrives after any reply to the input and after the list.
    send(
        &mut ws,
        ClientMsg::Attach {
            id,
            cols: 100,
            rows: 30,
        },
    )
    .await;
    let mut errors = vec![];
    let mut last_list = None;
    let snapshot = recv_until(
        &mut ws,
        |m| match m {
            ServerMsg::Error { message, .. } => {
                errors.push(message.clone());
                false
            }
            ServerMsg::Sessions { sessions } => {
                last_list = Some(sessions.clone());
                false
            }
            ServerMsg::Snapshot { id: i, .. } => *i == id,
            _ => false,
        },
        TIMEOUT,
    )
    .await;
    assert!(
        snapshot.is_some(),
        "the exited session's screen can't be attached"
    );
    assert!(errors.is_empty(), "input to an exited session: {errors:?}");
    let listed = last_list.expect("list not answered");
    assert!(exited(&listed), "exited session not kept: {listed:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_with_missing_folder_fails() {
    let (addr, hub) = start(TOKEN).await;
    let mut ws = connect(addr, TOKEN).await;
    send(
        &mut ws,
        ClientMsg::Spawn {
            command: "claude".into(),
            cwd: Some(r"C:\no\such\dir".into()),
            cols: 100,
            rows: 30,
            project: None,
            task: None,
            claude: None,
            without_direnv: false,
            request: None,
        },
    )
    .await;
    let reply = recv_until(
        &mut ws,
        |m| matches!(m, ServerMsg::Error { .. } | ServerMsg::Spawned { .. }),
        TIMEOUT,
    )
    .await;
    match reply {
        Some(ServerMsg::Error { message, .. }) => {
            assert!(message.contains("folder not found"), "{message}")
        }
        other => panic!("expected error, got {other:?}"),
    }
    send(&mut ws, ClientMsg::List).await;
    let sessions = sessions_until(&mut ws, |_| true, TIMEOUT).await;
    assert_eq!(sessions, Some(vec![]));
    assert!(hub.list().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn viewers_can_read_the_same_terminal_at_different_times() {
    let (addr, _hub) = start(TOKEN).await;
    let mut b = connect(addr, TOKEN).await;
    let session = spawn(&mut b, "").await;
    assert!(session.command.is_empty());
    let id = session.id;
    let mut b_view = attach_until(&mut b, id, 100, 30, is_prompt).await;
    let mut a = connect(addr, TOKEN).await;
    let mut a_view = attach_until(&mut a, id, 100, 30, is_prompt).await;

    // Leave A unread until B receives the command's output.
    send(
        &mut b,
        ClientMsg::Input {
            id,
            data: b"Write-Output vilicus-done\r".to_vec(),
        },
    )
    .await;
    let done = |row: &str| row == "vilicus-done";
    assert!(watch_until(&mut b, &mut b_view, id, done, TIMEOUT).await);
    assert!(watch_until(&mut a, &mut a_view, id, done, TIMEOUT).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_all_closes_connections() {
    let (addr, hub) = start(TOKEN).await;
    let mut authed = connect(addr, TOKEN).await;
    let mut pending = open(addr).await;
    // The connections are registered once the helper has answered on them.
    assert!(
        sessions_until(&mut authed, |_| true, TIMEOUT)
            .await
            .is_some()
    );
    hub.disconnect_all();
    assert!(ends_within(&mut authed, Duration::from_secs(2)).await);
    assert!(ends_within(&mut pending, Duration::from_secs(2)).await);
}

/// Whether the far end closes `idle` within `wait` (it sends nothing before that).
async fn closed_within(idle: &mut tokio::net::TcpStream, wait: Duration) -> bool {
    use tokio::io::AsyncReadExt;
    tokio::time::timeout(wait, idle.read(&mut [0; 1]))
        .await
        .is_ok()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connections_that_do_not_log_in_are_capped_and_a_login_frees_its_place() {
    use tokio::net::TcpStream;
    // This computer's allowance (`LOCAL_LOGINS`).
    const PLACES: usize = 256;
    let (addr, _hub) = start(TOKEN).await;
    let mut idle = Vec::new();
    for _ in 1..PLACES {
        idle.push(TcpStream::connect(addr).await.unwrap());
    }
    // The last place, given back by each login.
    let mut windows = Vec::new();
    for _ in 0..3 {
        windows.push(connect(addr, TOKEN).await);
    }
    let mut last = TcpStream::connect(addr).await.unwrap();
    assert!(!closed_within(&mut last, Duration::from_millis(300)).await);
    let mut over = TcpStream::connect(addr).await.unwrap();
    assert!(
        closed_within(&mut over, Duration::from_secs(3)).await,
        "one more than the allowance is served"
    );
    // One that goes gives its place back, and the windows logged in are untouched.
    drop(idle.pop());
    tokio::time::sleep(Duration::from_millis(300)).await;
    windows.push(connect(addr, TOKEN).await);
    for ws in &mut windows {
        send(ws, ClientMsg::List).await;
        assert!(sessions_until(ws, |_| true, TIMEOUT).await.is_some());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn messages_over_4_mib_are_refused() {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;
    const MIB: usize = 1024 * 1024;
    let (addr, _hub) = start(TOKEN).await;
    let mut ws = connect(addr, TOKEN).await;
    let id = vilicus_protocol::Uuid::nil();
    // Just under 3 MiB of input is just under 4 MiB of base64: read and answered.
    let input = |len| ClientMsg::Input {
        id,
        data: vec![b'x'; len],
    };
    let fits = input(3 * MIB - 1024);
    assert!(fits.to_json().len() < 4 * MIB);
    send(&mut ws, fits).await;
    let reply = recv_until(&mut ws, |m| matches!(m, ServerMsg::Error { .. }), TIMEOUT).await;
    assert!(
        matches!(&reply, Some(ServerMsg::Error { message, .. }) if message.contains("unknown session")),
        "{reply:?}"
    );
    // 4 MiB of input: refused, and the connection ends. (Sending may already fail.)
    let _ = ws.send(Message::text(input(4 * MIB).to_json())).await;
    assert!(ends_within(&mut ws, TIMEOUT).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_change_is_pushed() {
    let (addr, hub) = start(TOKEN).await;
    let mut ws = connect(addr, TOKEN).await;
    // Registered once the helper has answered on the connection.
    assert!(sessions_until(&mut ws, |_| true, TIMEOUT).await.is_some());
    hub.set_desktop(DesktopState::Locked);
    let msg = recv_until(&mut ws, |m| matches!(m, ServerMsg::Desktop { .. }), TIMEOUT).await;
    assert!(matches!(
        msg,
        Some(ServerMsg::Desktop {
            state: DesktopState::Locked
        })
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_controllers_feature_comes_with_a_claude_config_and_read_turns_answers() {
    use vilicus_helper::{HubConfig, channel, claude::ClaudeConfig, shell::default_shell};
    use vilicus_protocol::{
        AgentProvider, ClaudeSpawn, ClaudeState, CodexSpawn, FEATURE_CODEX_CONTROLLERS,
        FEATURE_CODEX_SESSIONS, FEATURE_CONTROLLERS, ProjectInfo,
    };

    let (addr, _plain) = start(TOKEN).await;
    let (_ws, features) = connect_with_features(addr, TOKEN, &[FEATURE_CONTROLLERS]).await;
    assert!(!features.iter().any(|f| f == FEATURE_CODEX_SESSIONS));
    assert!(
        !features.iter().any(|f| f == FEATURE_CONTROLLERS),
        "{features:?}"
    );

    let dir = tempfile::tempdir().unwrap();
    let claude = ClaudeConfig {
        command_override: Some("Start-Sleep 600".into()),
        ..ClaudeConfig::new(
            dir.path().join("claude"),
            channel::scratch_pipe_name("hooks"),
            "vilicus-not-run.exe".into(),
        )
    };
    let (addr, hub) = start_with(HubConfig {
        token: TOKEN.into(),
        hostname: "test-host".into(),
        shell: default_shell(),
        claude: Some(claude),
        ..Default::default()
    })
    .await;
    let (mut ws, features) =
        connect_with_features(addr, TOKEN, &[FEATURE_CONTROLLERS, FEATURE_CODEX_SESSIONS]).await;
    assert!(features.iter().any(|f| f == FEATURE_CODEX_SESSIONS));
    assert!(features.iter().any(|f| f == FEATURE_CODEX_CONTROLLERS));
    assert!(
        features.iter().any(|f| f == FEATURE_CONTROLLERS),
        "{features:?}"
    );

    send(
        &mut ws,
        ClientMsg::Spawn {
            command: String::new(),
            cwd: None,
            cols: 100,
            rows: 30,
            project: None,
            task: None,
            claude: Some(ClaudeSpawn {
                skip_permissions: true,
                prompt: None,
                args: String::new(),
                from: None,
            }),
            without_direnv: false,
            request: Some(1),
        },
    )
    .await;
    let session = match recv_until(
        &mut ws,
        |m| matches!(m, ServerMsg::Spawned { .. } | ServerMsg::Error { .. }),
        TIMEOUT,
    )
    .await
    {
        Some(ServerMsg::Spawned {
            session,
            request: Some(1),
        }) => session,
        other => panic!("expected spawned, got {other:?}"),
    };
    assert_eq!(session.claude.map(|c| c.state), Some(ClaudeState::Starting));
    hub.test_hook_event(
        session.id,
        serde_json::json!({"hook_event_name": "UserPromptSubmit", "prompt": "hi"}),
    );
    hub.test_hook_event(
        session.id,
        serde_json::json!({"hook_event_name": "Stop", "last_assistant_message": "hello"}),
    );

    send(
        &mut ws,
        ClientMsg::ReadTurns {
            project: None,
            id: Some(session.id),
            since: None,
            request: 7,
        },
    )
    .await;
    match recv_until(&mut ws, |m| matches!(m, ServerMsg::Turns { .. }), TIMEOUT).await {
        Some(ServerMsg::Turns {
            request: 7,
            sessions,
        }) => {
            assert_eq!(sessions.len(), 1, "{sessions:?}");
            assert_eq!(sessions[0].id, session.id);
            let turns = &sessions[0].turns;
            assert_eq!(turns.len(), 1, "{turns:?}");
            assert_eq!(
                (turns[0].prompt.as_str(), turns[0].reply.as_deref()),
                ("hi", Some("hello"))
            );
        }
        other => panic!("expected turns, got {other:?}"),
    }

    hub.set_project(
        ProjectInfo {
            description: String::new(),
            name: "Acme".into(),
            color: "#558855".into(),
            folder: dir.path().display().to_string(),
            // It can't load: the folder has no `.envrc`, or direnv isn't installed.
            direnv: true,
        },
        None,
    )
    .unwrap();
    send(
        &mut ws,
        ClientMsg::SpawnCodex {
            project: "Acme".into(),
            task: "Review".into(),
            cols: 80,
            rows: 24,
            spawn: CodexSpawn {
                prompt: Some("Review this".into()),
                ..Default::default()
            },
            without_direnv: true,
            request: 8,
        },
    )
    .await;
    match recv_until(
        &mut ws,
        |m| matches!(m, ServerMsg::Spawned { .. } | ServerMsg::Error { .. }),
        TIMEOUT,
    )
    .await
    {
        Some(ServerMsg::Spawned {
            session,
            request: Some(8),
        }) => {
            assert!(session.claude.is_none());
            assert_eq!(session.provider(), Some(AgentProvider::Codex));
            let managed = session.managed().unwrap();
            assert_eq!(managed.state, ClaudeState::Starting);
            assert_eq!(managed.queued[0].preview, "Review this");
        }
        other => panic!("expected a Codex session, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queue_message_over_the_wire() {
    use vilicus_helper::{
        HubConfig, channel, claude::ClaudeConfig, hub::SpawnRequest, network::NetworkConfig, serve,
        shell::default_shell,
    };
    use vilicus_protocol::{
        ClaudeRole, ClaudeSpawn, FEATURE_CONTROLLERS, MessageFrom, ProjectInfo,
    };

    let dir = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    // A network (for a secure login) and Claude sessions that never start (nothing is typed).
    let hub = TestHub::new(HubConfig {
        token: TOKEN.into(),
        hostname: "test-host".into(),
        shell: default_shell(),
        network: Some(NetworkConfig {
            discovery: None,
            addresses: Some(vec![addr.to_string()]),
            ..NetworkConfig::new(dir.path().join("network.toml"), addr.port())
        }),
        claude: Some(ClaudeConfig {
            command_override: Some("Start-Sleep 600".into()),
            ..ClaudeConfig::new(
                dir.path().join("claude"),
                channel::scratch_pipe_name("hooks"),
                "vilicus-not-run.exe".into(),
            )
        }),
        ..Default::default()
    });
    tokio::spawn(serve(listener, std::sync::Arc::clone(&hub)));
    let project = ProjectInfo {
        description: String::new(),
        name: "Acme".into(),
        color: "#7C6CF2".into(),
        folder: dir.path().to_string_lossy().into_owned(),
        direnv: false,
    };
    hub.set_project(project, None).unwrap();
    let in_acme = |task: &str, role: ClaudeRole| SpawnRequest {
        cols: 100,
        rows: 30,
        project: Some("Acme".into()),
        task: Some(task.into()),
        role,
        claude: Some(ClaudeSpawn {
            skip_permissions: true,
            prompt: None,
            args: String::new(),
            from: None,
        }),
        ..Default::default()
    };
    let controller = hub
        .spawn(in_acme("Controller", ClaudeRole::Controller))
        .unwrap()
        .id;
    let worker = hub
        .spawn(in_acme("Login bug", ClaudeRole::Worker))
        .unwrap()
        .id;
    let report = |request| ClientMsg::QueueMessage {
        id: controller,
        from: MessageFrom::Vilicus,
        text: "a report".into(),
        request,
    };
    let answer = |m: &ServerMsg| matches!(m, ServerMsg::Ok { .. } | ServerMsg::Error { .. });
    let claude_of = |id| {
        hub.list()
            .into_iter()
            .find(|s| s.id == id)
            .and_then(|s| s.claude)
            .unwrap()
    };

    // A token login from this computer may send as Vilicus.
    let (mut ws, features) = connect_with_features(
        addr,
        TOKEN,
        &[
            FEATURE_CONTROLLERS,
            vilicus_protocol::FEATURE_PERFORMANCE_REPORT,
        ],
    )
    .await;
    assert!(
        features
            .iter()
            .any(|f| f == vilicus_protocol::FEATURE_PERFORMANCE_REPORT)
    );
    send(&mut ws, report(1)).await;
    match recv_until(&mut ws, answer, TIMEOUT).await {
        Some(ServerMsg::Ok { request: 1 }) => {}
        other => panic!("expected ok, got {other:?}"),
    }
    let queued = claude_of(controller).queued;
    assert_eq!(queued.len(), 1, "{queued:?}");

    // A secure login may not: it isn't this computer's own.
    let mut secure = connect_secure(addr, &hub_key(&hub), &[FEATURE_CONTROLLERS]).await;
    secure.send(report(2)).await;
    match secure.recv_until(answer, TIMEOUT).await {
        Some(ServerMsg::Error {
            request: Some(2), ..
        }) => {}
        other => panic!("expected an error for request 2, got {other:?}"),
    }
    assert_eq!(claude_of(controller).queued.len(), 1);

    // A window without the feature is told to update, whatever it asks.
    let (mut old, _) = connect_with_features(addr, TOKEN, &[]).await;
    let update = "This app doesn't support controllers; update it";
    for msg in [
        report(3),
        ClientMsg::DropMessage {
            id: controller,
            message: queued[0].id,
            request: 4,
        },
    ] {
        send(&mut old, msg).await;
        match recv_until(&mut old, answer, TIMEOUT).await {
            Some(ServerMsg::Error {
                message,
                request: Some(3 | 4),
                ..
            }) => assert_eq!(message, update),
            other => panic!("expected the refusal, got {other:?}"),
        }
    }
    send(&mut old, ClientMsg::ResetCarryOn { id: worker }).await;
    match recv_until(&mut old, answer, TIMEOUT).await {
        Some(ServerMsg::Error {
            message,
            request: None,
            ..
        }) => assert_eq!(message, update),
        other => panic!("expected the refusal, got {other:?}"),
    }

    // Drop and reset over the wire.
    send(
        &mut ws,
        ClientMsg::DropMessage {
            id: controller,
            message: queued[0].id,
            request: 5,
        },
    )
    .await;
    match recv_until(&mut ws, answer, TIMEOUT).await {
        Some(ServerMsg::Ok { request: 5 }) => {}
        other => panic!("expected ok, got {other:?}"),
    }
    assert!(claude_of(controller).queued.is_empty());
    send(
        &mut ws,
        ClientMsg::QueueMessage {
            id: worker,
            from: MessageFrom::Controller {
                project: "Acme".into(),
            },
            text: "carry on".into(),
            request: 6,
        },
    )
    .await;
    match recv_until(&mut ws, answer, TIMEOUT).await {
        Some(ServerMsg::Ok { request: 6 }) => {}
        other => panic!("expected ok, got {other:?}"),
    }
    assert_eq!(claude_of(worker).carry_ons, 1);
    // No answer: the list shows it.
    send(&mut ws, ClientMsg::ResetCarryOn { id: worker }).await;
    let reset = sessions_until(
        &mut ws,
        |list| {
            list.iter()
                .any(|s| s.id == worker && s.claude.as_ref().is_some_and(|c| c.carry_ons == 0))
        },
        TIMEOUT,
    )
    .await;
    assert!(reset.is_some(), "carry_ons never went back to 0");

    let payload = vilicus_protocol::performance::Report::summarize(&[], "test-PC", "dev", false);
    let preview = payload.text().chars().take(79).collect::<String>() + "…";
    let analysis = |request| ClientMsg::AnalyzePerformance {
        id: worker,
        report: Box::new(payload.clone()),
        request,
    };
    // The older secure connection did not request performance reports.
    secure.send(analysis(7)).await;
    assert!(matches!(
        secure.recv_until(answer, TIMEOUT).await,
        Some(ServerMsg::Error {
            request: Some(7),
            ..
        })
    ));
    send(&mut ws, analysis(8)).await;
    assert!(matches!(
        recv_until(&mut ws, answer, TIMEOUT).await,
        Some(ServerMsg::Ok { request: 8 })
    ));
    let info = claude_of(worker);
    let queued = info.queued.last().unwrap();
    assert_eq!(queued.from, MessageFrom::You { about: None });
    assert_eq!(queued.preview, preview);
}

/// The `SessionUpdates` that lists `id` in `changed`; panics if a full list comes first.
async fn update_showing(ws: &mut Ws, id: vilicus_protocol::Uuid) -> bool {
    recv_until(
        ws,
        |m| {
            assert!(
                !matches!(m, ServerMsg::Sessions { .. }),
                "a full list to a client that asked for updates: {m:?}"
            );
            matches!(m, ServerMsg::SessionUpdates { changed, gone }
                if gone.is_empty() && changed.iter().any(|s| s.id == id))
        },
        TIMEOUT,
    )
    .await
    .is_some()
}

/// The `SessionUpdates` whose `gone` is exactly `[id]`.
async fn update_ending(ws: &mut Ws, id: vilicus_protocol::Uuid) -> bool {
    recv_until(
        ws,
        |m| matches!(m, ServerMsg::SessionUpdates { gone, .. } if gone[..] == [id]),
        TIMEOUT,
    )
    .await
    .is_some()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_updates_go_only_to_clients_that_ask() {
    let (addr, _hub) = start(TOKEN).await;
    let (mut featured, features) =
        connect_with_features(addr, TOKEN, &[FEATURE_SESSION_UPDATES]).await;
    assert!(features.iter().any(|f| f == FEATURE_SESSION_UPDATES));
    let (mut plain, features) = connect_with_features(addr, TOKEN, &[]).await;
    assert!(!features.iter().any(|f| f == FEATURE_SESSION_UPDATES));
    // Both start with the full (empty) list.
    for ws in [&mut featured, &mut plain] {
        match next(ws, TIMEOUT).await {
            Next::Msg(ServerMsg::Sessions { sessions }) => assert!(sessions.is_empty()),
            other => panic!("expected sessions, got {other:?}"),
        }
    }

    let mut a = connect(addr, TOKEN).await;
    let id = spawn(&mut a, "").await.id;
    assert!(
        update_showing(&mut featured, id).await,
        "no update with the new session"
    );
    assert!(
        sessions_until(&mut plain, |l| l.iter().any(|s| s.id == id), TIMEOUT)
            .await
            .is_some(),
        "the plain client never got a full list with the session"
    );

    send(&mut a, ClientMsg::Close { id }).await;
    assert!(
        update_ending(&mut featured, id).await,
        "no update ending the session"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_answers_a_featured_client_in_full_and_updates_follow_it() {
    let (addr, _hub) = start(TOKEN).await;
    let (mut featured, _) = connect_with_features(addr, TOKEN, &[FEATURE_SESSION_UPDATES]).await;
    // The full list after auth_ok.
    assert!(matches!(
        next(&mut featured, TIMEOUT).await,
        Next::Msg(ServerMsg::Sessions { .. })
    ));
    send(
        &mut featured,
        ClientMsg::Spawn {
            command: String::new(),
            cwd: None,
            cols: 100,
            rows: 30,
            project: None,
            task: None,
            claude: None,
            without_direnv: false,
            request: Some(12),
        },
    )
    .await;
    let id = match next(&mut featured, TIMEOUT).await {
        Next::Msg(ServerMsg::SessionUpdates { changed, gone })
            if changed.len() == 1 && gone.is_empty() =>
        {
            changed[0].id
        }
        other => panic!("expected a list update before the spawn reply, got {other:?}"),
    };
    let reply = recv_until(
        &mut featured,
        |m| matches!(m, ServerMsg::Spawned { .. }),
        TIMEOUT,
    )
    .await;
    assert!(
        matches!(reply, Some(ServerMsg::Spawned { session, request: Some(12) }) if session.id == id)
    );

    send(&mut featured, ClientMsg::List).await;
    assert!(
        sessions_until(&mut featured, |l| l.iter().any(|s| s.id == id), TIMEOUT)
            .await
            .is_some(),
        "list wasn't answered in full"
    );
    send(&mut featured, ClientMsg::Close { id }).await;
    assert!(
        update_ending(&mut featured, id).await,
        "no update ending the session"
    );
}
