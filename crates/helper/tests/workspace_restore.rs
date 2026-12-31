//! Run a second helper against a copy of the durable state with no surviving hosts.
#[allow(dead_code)]
mod common;

use common::*;
use std::{fs, path::Path, time::Duration};
use vilicus_helper::{
    HubConfig, config::set_auto_restore, direnv::Direnv, hosts::HostsConfig, hub::SpawnRequest,
    shell::default_shell,
};
use vilicus_protocol::{
    ClientMsg, FEATURE_WORKSPACE_RESTORE, ProjectInfo, RestoreOffer, ServerMsg,
};

fn config(root: &Path, markers: &Path) -> HubConfig {
    HubConfig {
        token: TOKEN.into(),
        shell: default_shell(),
        projects_file: Some(root.join("projects.toml")),
        hosts: HostsConfig {
            markers: Some(markers.into()),
            ..Default::default()
        },
        ..Default::default()
    }
}

async fn get_offer(ws: &mut Ws) -> RestoreOffer {
    let Some(ServerMsg::WorkspaceRestore { offer: Some(offer) }) = recv_until(
        ws,
        |m| matches!(m, ServerMsg::WorkspaceRestore { offer: Some(_) }),
        TIMEOUT,
    )
    .await
    else {
        panic!("missing restore prompt")
    };
    offer
}

async fn decide(ws: &mut Ws, offer: &RestoreOffer, restore: bool, request: u64) -> ServerMsg {
    send(
        ws,
        ClientMsg::DecideRestore {
            offer: offer.id,
            restore,
            request,
        },
    )
    .await;
    recv_until(
        ws,
        |m| {
            matches!(m, ServerMsg::Ok { request: r } if *r == request)
                || matches!(m, ServerMsg::Error { request: Some(r), .. } if *r == request)
        },
        TIMEOUT,
    )
    .await
    .unwrap()
}

/// Boot from two saved agent recipes and one unavailable directory. The working agents
/// receive the native resume arguments, and only the failed entry is offered again.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resumes_the_exact_conversations_and_can_discard_only_the_failed_remainder() {
    use vilicus_helper::{channel, claude::ClaudeConfig};
    use vilicus_protocol::{AgentProvider, ClaudeSpawn};

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let markers = dir.join("cold");
    let original = dir.join("original");
    let saved = original.with_added_extension("workspace");
    let cold_files = markers.with_added_extension("workspace");
    fs::create_dir(&cold_files).unwrap();
    let fake = env!("CARGO_BIN_EXE_fake_claude");
    let codex = dir.join("codex.exe");
    fs::copy(fake, &codex).unwrap();
    let settings = |hosts: &Path| {
        let mut cfg = config(dir, hosts);
        cfg.claude = Some(ClaudeConfig {
            claude_exe: fake.into(),
            codex_exe: codex.display().to_string(),
            hook_args: vec!["--fake-hook".into()],
            ..ClaudeConfig::new(
                dir.join("agents"),
                channel::scratch_pipe_name("restore-hooks"),
                codex.clone(),
            )
        });
        cfg
    };

    let first = TestHub::new(settings(&original));
    let mut logs = Vec::new();
    for (provider, name) in [
        (AgentProvider::Claude, "claude"),
        (AgentProvider::Codex, "codex"),
    ] {
        let log = dir.join(format!("{name}.log"));
        let session = first
            .spawn(SpawnRequest {
                provider,
                cols: 100,
                rows: 25,
                cwd: Some(dir.display().to_string()),
                claude: Some(ClaudeSpawn {
                    skip_permissions: true,
                    prompt: Some("original prompt".into()),
                    from: None,
                    args: format!(r#"--model example --fake-log "{}""#, log.display()),
                }),
                ..Default::default()
            })
            .unwrap();
        let resume = tokio::time::timeout(TIMEOUT, async {
            loop {
                let snapshot: serde_json::Value =
                    serde_json::from_slice(&fs::read(saved.join("workspace.json")).unwrap())
                        .unwrap();
                if let Some(resume) = snapshot[session.id.to_string()]["agent"]["resume"].as_str() {
                    break resume.to_owned();
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("saved the provider's conversation from its hook");
        logs.push((name, log, resume));
    }

    let missing = dir.join("missing");
    fs::create_dir(&missing).unwrap();
    // A one-shot assignment belongs to its supervisor even during the interval
    // between completion and automatic close.
    let assignment = first
        .spawn(SpawnRequest {
            cwd: Some(dir.display().to_string()),
            cols: 80,
            rows: 24,
            claude: Some(ClaudeSpawn {
                args: String::new(),
                prompt: Some("one task".into()),
                from: Some(vilicus_protocol::MessageFrom::Controller {
                    project: "Work".into(),
                }),
                skip_permissions: false,
            }),
            ..Default::default()
        })
        .unwrap();
    first
        .spawn(SpawnRequest {
            cwd: Some(missing.display().to_string()),
            cols: 80,
            rows: 24,
            ..Default::default()
        })
        .unwrap();
    fs::copy(
        saved.join("workspace.json"),
        cold_files.join("workspace.json"),
    )
    .unwrap();
    first.end_all();
    first.shutdown();
    fs::remove_dir(&missing).unwrap();
    for (_, file, _) in &logs {
        fs::remove_file(file).unwrap();
    }
    // The automatic path must resume both conversations without replaying the original
    // options, permissions or prompt. A missing folder must not block other entries.
    let auto = dir.join("automatic");
    let files = auto.with_added_extension("workspace");
    fs::create_dir(&files).unwrap();
    let mut snapshot: serde_json::Value =
        serde_json::from_slice(&fs::read(cold_files.join("workspace.json")).unwrap()).unwrap();
    assert!(snapshot.get(assignment.id.to_string()).is_none());
    // Two old terminal ids pointing at one conversation still give a single resume.
    let duplicate = snapshot
        .as_object()
        .unwrap()
        .values()
        .find(|entry| entry["agent"]["resume"].is_string())
        .unwrap()
        .clone();
    snapshot[vilicus_protocol::Uuid::new_v4().to_string()] = duplicate;
    fs::write(
        files.join("workspace.json"),
        serde_json::to_vec(&snapshot).unwrap(),
    )
    .unwrap();
    let settings_file = dir.join("helper.toml");
    let automatic = TestHub::new(settings(&auto));
    automatic.wait_for_hosts(Duration::ZERO);
    automatic
        .restore_on_startup(&settings_file)
        .unwrap()
        .await
        .unwrap();
    assert!(automatic.restore_on_startup(&settings_file).is_none());
    let sessions = automatic.list();
    assert_eq!(sessions.len(), 2);
    for (name, file, resume) in &logs {
        let (provider, verb) = if *name == "codex" {
            (AgentProvider::Codex, "resume")
        } else {
            (AgentProvider::Claude, "--resume")
        };
        let session = sessions
            .iter()
            .find(|s| s.provider() == Some(provider))
            .unwrap();
        assert!(session.command.contains(verb) && session.command.contains(resume));
        assert!(!session.command.contains("dangerously"));
        assert!(!session.command.contains("--model"));
        assert!(!session.command.contains("--fake-log"));
        assert!(!file.exists());
        assert_eq!(session.cwd, dir.display().to_string());
        assert!(
            automatic.turns(None, Some(session.id), None)[0]
                .turns
                .is_empty()
        );
    }
    let (addr, server) = serve_on_any_port(&automatic).await;
    let (mut client, _) = connect_with_features(addr, TOKEN, &[FEATURE_WORKSPACE_RESTORE]).await;
    let failed = get_offer(&mut client).await;
    assert_eq!(failed.sessions.len(), 1);
    assert!(failed.error.unwrap().contains("missing"));
    server.abort();
    automatic.end_all();
    automatic.shutdown();

    // Turning the switch off keeps the existing explicit restore choice.
    set_auto_restore(&settings_file, false).unwrap();
    let hub = TestHub::new(settings(&markers));
    hub.wait_for_hosts(Duration::ZERO);
    assert!(hub.restore_on_startup(&settings_file).is_none());
    assert!(hub.list().is_empty());
    let (addr, _server) = serve_on_any_port(&hub).await;
    let (mut ws, _) = connect_with_features(addr, TOKEN, &[FEATURE_WORKSPACE_RESTORE]).await;
    let offer = get_offer(&mut ws).await;
    assert_eq!(offer.sessions.len(), 3);
    assert!(
        matches!(decide(&mut ws, &offer, true, 1).await, ServerMsg::Error { message, .. } if message.contains("missing"))
    );
    for (provider, file, resume) in logs {
        let output = tokio::time::timeout(TIMEOUT, async {
            loop {
                if let Ok(text) = fs::read_to_string(&file)
                    && text.contains(&resume)
                {
                    break text;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("fake provider logged the conversation id");
        let args: Vec<_> = output
            .lines()
            .filter_map(|s| s.strip_prefix("arg: "))
            .collect();
        let (flag, verb) = if provider == "codex" {
            ("--dangerously-bypass-approvals-and-sandbox", "resume")
        } else {
            ("--dangerously-skip-permissions", "--resume")
        };
        assert!(args.contains(&flag));
        assert!(!output.contains("prompt: original prompt"));
        assert!(args.windows(2).any(|w| w == ["--model", "example"]));
        assert!(args.windows(2).any(|w| w == [verb, resume.as_str()]));
    }
    let (mut second, _) = connect_with_features(addr, TOKEN, &[FEATURE_WORKSPACE_RESTORE]).await;
    let remainder = get_offer(&mut second).await;
    assert_eq!(remainder.sessions.len(), 1);
    assert!(
        remainder
            .error
            .as_deref()
            .is_some_and(|e| e.contains("missing"))
    );
    assert!(matches!(
        decide(&mut second, &remainder, false, 2).await,
        ServerMsg::Ok { .. }
    ));
    hub.end_all();
    assert_eq!(
        fs::read_to_string(cold_files.join("workspace.json")).unwrap(),
        "{}"
    );
}

/// The choice was for that one start: a restore follows the project's setting, also when it
/// changed meanwhile, and stops at direnv's failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restoring_a_session_started_without_direnv_follows_the_projects_setting() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let (first_dir, cold_dir) = (root.join("first"), root.join("cold"));
    let config = |markers: &Path| HubConfig {
        direnv: Direnv {
            program: root.join("no-direnv-here"),
            ..Default::default()
        },
        ..config(root, markers)
    };
    let first = TestHub::new(config(&first_dir));
    first
        .set_project(
            ProjectInfo {
                name: "Work".into(),
                description: String::new(),
                direnv: true,
                folder: root.display().to_string(),
                color: "#AABBCC".into(),
            },
            None,
        )
        .unwrap();
    let request = SpawnRequest {
        project: Some("Work".into()),
        cols: 80,
        rows: 24,
        ..Default::default()
    };
    let refused = first.spawn(request.clone()).unwrap_err().to_string();
    assert!(refused.contains("direnv isn't installed"), "{refused}");
    first
        .spawn(SpawnRequest {
            without_direnv: true,
            ..request
        })
        .unwrap();
    let cold_files = cold_dir.with_added_extension("workspace");
    fs::create_dir(&cold_files).unwrap();
    fs::copy(
        first_dir
            .with_added_extension("workspace")
            .join("workspace.json"),
        cold_files.join("workspace.json"),
    )
    .unwrap();
    first.end_all();

    let cold = TestHub::new(config(&cold_dir));
    cold.wait_for_hosts(Duration::ZERO);
    let job = cold.restore_on_startup(&root.join("helper.toml")).unwrap();
    job.await.unwrap();
    assert!(cold.list().is_empty(), "restored without direnv unasked");
    let (addr, _server) = serve_on_any_port(&cold).await;
    let (mut ws, _) = connect_with_features(addr, TOKEN, &[FEATURE_WORKSPACE_RESTORE]).await;
    let offer = get_offer(&mut ws).await;
    assert_eq!(offer.sessions.len(), 1, "still offered");
    let why = offer.error.clone().unwrap();
    assert!(why.contains("direnv isn't installed"), "{why}");
    match decide(&mut ws, &offer, true, 1).await {
        ServerMsg::Error { message, .. } => {
            assert!(message.contains("direnv isn't installed"), "{message}");
        }
        other => panic!("expected direnv's failure, got {other:?}"),
    }
    assert!(cold.list().is_empty());

    // With the project's direnv turned off, the same session comes back.
    let mut work = cold.projects().remove(0);
    work.direnv = false;
    cold.set_project(work, Some("Work".into())).unwrap();
    let (mut ws, _) = connect_with_features(addr, TOKEN, &[FEATURE_WORKSPACE_RESTORE]).await;
    let offer = get_offer(&mut ws).await;
    assert!(matches!(
        decide(&mut ws, &offer, true, 2).await,
        ServerMsg::Ok { .. }
    ));
    let restored = cold.list();
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].project.as_deref(), Some("Work"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_start_reopens_a_renamed_shell_or_asks_first_when_disabled() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let first_dir = root.join("first");
    let cold_dir = root.join("cold");
    let nested = root.join("shell folder's files");
    fs::create_dir(&nested).unwrap();
    let saved = first_dir.with_added_extension("workspace");
    let cold_files = cold_dir.with_added_extension("workspace");
    fs::create_dir(&cold_files).unwrap();
    let first = TestHub::new(config(root, &first_dir));
    first
        .set_project(
            ProjectInfo {
                name: "Work".into(),
                description: String::new(),
                direnv: false,
                folder: root.display().to_string(),
                color: "#AABBCC".into(),
            },
            None,
        )
        .unwrap();
    let shell = first
        .spawn(SpawnRequest {
            project: Some("Work".into()),
            task: Some("Original".into()),
            cols: 80,
            rows: 24,
            ..Default::default()
        })
        .unwrap();
    first.set_task(shell.id, "Renamed").unwrap();
    // A shell that changes directory by typing into it, rather than a launch-time cwd.
    #[cfg(windows)]
    let input = "Set-Location -LiteralPath \"shell folder's files\"\r";
    #[cfg(unix)]
    let input = "cd \"shell folder's files\"\n";
    first.write(shell.id, input.as_bytes().into());
    let cwd_file = format!("{}.cwd", shell.id);
    // PowerShell expands Windows short paths, including the runner's temp directory.
    let expected = fs::canonicalize(&nested).unwrap();
    let saved_cwd = saved.join(&cwd_file);
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let actual = fs::read_to_string(&saved_cwd).and_then(fs::canonicalize);
            if actual.as_deref().ok() == Some(expected.as_path()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "expected {nested:?}, last saved cwd: {:?}",
            fs::read_to_string(&saved_cwd)
        )
    });
    let auto = root.join("automatic");
    let files = auto.with_added_extension("workspace");
    fs::create_dir(&files).unwrap();
    for name in ["workspace.json", &cwd_file] {
        fs::copy(saved.join(name), cold_files.join(name)).unwrap();
        fs::copy(saved.join(name), files.join(name)).unwrap();
    }
    first.end_all();

    let settings = root.join("helper.toml");
    let automatic = TestHub::new(config(root, &auto));
    assert!(
        automatic.restore_on_startup(&settings).is_none(),
        "must wait for hosts"
    );
    automatic.wait_for_hosts(Duration::ZERO);
    let job = automatic.restore_on_startup(&settings).unwrap();
    assert!(automatic.restore_on_startup(&settings).is_none());
    job.await.unwrap();
    let restored = automatic.list();
    assert_eq!(restored.len(), 1);
    assert_ne!(restored[0].id, shell.id);
    assert_eq!(restored[0].project.as_deref(), Some("Work"));
    assert_eq!(restored[0].name(), Some("Renamed"));
    assert_eq!(fs::canonicalize(&restored[0].cwd).unwrap(), expected);
    assert!(restored[0].command.is_empty());
    assert!(automatic.close(restored[0].id));
    automatic.shutdown();
    let again = TestHub::new(config(root, &auto));
    again.wait_for_hosts(Duration::ZERO);
    assert!(again.restore_on_startup(&settings).is_none());
    assert!(again.list().is_empty(), "a closed session stays closed");

    let cold = TestHub::new(config(root, &cold_dir));
    assert_eq!(cold.wait_for_hosts(Duration::ZERO), (0, 0));
    set_auto_restore(&settings, false).unwrap();
    assert!(cold.restore_on_startup(&settings).is_none());
    let (addr, _server) = serve_on_any_port(&cold).await;
    let (mut ws, features) = connect_with_features(addr, TOKEN, &[FEATURE_WORKSPACE_RESTORE]).await;
    assert!(features.iter().any(|f| f == FEATURE_WORKSPACE_RESTORE));
    let offer = get_offer(&mut ws).await;
    assert_eq!(offer.sessions, ["Work / Renamed / Shell"]);
    assert!(cold.list().is_empty());
    assert_eq!(cold.projects()[0].name, "Work");
    assert!(matches!(
        decide(&mut ws, &offer, true, 1).await,
        ServerMsg::Ok { .. }
    ));
    // A second window can act on its old prompt without duplicating any work.
    assert!(matches!(
        decide(&mut ws, &offer, true, 2).await,
        ServerMsg::Ok { .. }
    ));
    let restored = cold.list();
    assert_eq!(restored.len(), 1);
    assert_eq!(fs::canonicalize(&restored[0].cwd).unwrap(), expected);
    assert_eq!(restored[0].task.as_deref(), Some("Renamed"));
    assert!(restored[0].command.is_empty());

    assert!(cold.close(restored[0].id));
    assert_eq!(
        fs::read_to_string(cold_files.join("workspace.json")).unwrap(),
        "{}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_host_keeps_its_session_even_after_the_marker_wait_times_out() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let markers = root.join("hosts");
    let files = markers.with_added_extension("workspace");
    fs::create_dir(&files).unwrap();
    fs::create_dir(&markers).unwrap();
    let id = vilicus_protocol::Uuid::new_v4().to_string();
    let saved = serde_json::json!({
        (id.clone()): {"shell": default_shell(), "cwd": root, "cols": 80, "rows": 24}
    });
    fs::write(
        files.join("workspace.json"),
        serde_json::to_vec(&saved).unwrap(),
    )
    .unwrap();
    let mut options = fs::File::options();
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 1);
    let marker = options
        .create_new(true)
        .write(true)
        .open(markers.join(id))
        .unwrap();
    #[cfg(unix)]
    marker.try_lock().unwrap();
    let hub = TestHub::new(config(root, &markers));
    assert_eq!(hub.wait_for_hosts(Duration::ZERO), (0, 1));
    assert!(hub.restore_on_startup(&root.join("helper.toml")).is_none());
    assert!(hub.list().is_empty());
    drop(marker);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_settings_and_missing_conversation_or_provider_never_start_a_fresh_agent() {
    use vilicus_helper::{channel, claude::ClaudeConfig};
    use vilicus_protocol::Uuid;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let markers = root.join("hosts");
    let files = markers.with_added_extension("workspace");
    fs::create_dir(&files).unwrap();
    let mut saved = serde_json::json!({});
    for resume in [None, Some(Uuid::new_v4())] {
        saved[Uuid::new_v4().to_string()] = serde_json::json!({
            "shell": "untrusted", "cwd": root, "cols": 80, "rows": 24,
            "agent": {"provider": "claude", "resume": resume, "args": "--print test", "skip_permissions": true}
        });
    }
    let file = files.join("workspace.json");
    fs::write(&file, serde_json::to_vec(&saved).unwrap()).unwrap();
    let settings = root.join("helper.toml");
    fs::write(&settings, "auto_restore = 'no'").unwrap();
    let invalid = TestHub::new(config(root, &markers));
    invalid.wait_for_hosts(Duration::ZERO);
    assert!(invalid.restore_on_startup(&settings).is_none());
    invalid.shutdown();

    fs::write(&settings, "auto_update = false").unwrap();
    let mut cfg = config(root, &markers);
    cfg.claude = Some(ClaudeConfig {
        claude_exe: root.join("absent.exe").display().to_string(),
        ..ClaudeConfig::new(
            root.join("agents"),
            channel::scratch_pipe_name("missing-cli"),
            root.join("unused"),
        )
    });
    let hub = TestHub::new(cfg);
    hub.wait_for_hosts(Duration::ZERO);
    hub.restore_on_startup(&settings).unwrap().await.unwrap();
    assert!(hub.list().is_empty());
    let (addr, _server) = serve_on_any_port(&hub).await;
    let (mut client, _) = connect_with_features(addr, TOKEN, &[FEATURE_WORKSPACE_RESTORE]).await;
    let offer = get_offer(&mut client).await;
    assert_eq!(offer.sessions.len(), 2);
    let error = offer.error.unwrap();
    assert!(error.contains("No saved conversation ID") && error.contains("Cannot start Claude"));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&fs::read(file).unwrap()).unwrap(),
        saved
    );
}
