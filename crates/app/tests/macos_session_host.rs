#![cfg(target_os = "macos")]

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use vilicus_helper::{
    Hub, HubConfig,
    hook::{self, HookFrame, process_created, take_spool},
    hosts::{HostLauncher, HostsConfig},
    hub::SpawnRequest,
    session::StreamItem,
};
use vilicus_protocol::{HISTORY_LINES, SessionStatus, Uuid};
use vilicus_term::Screen;

const EXE: &str = env!("CARGO_BIN_EXE_vilicus");

struct RunningHub(Option<Arc<Hub>>);

impl Drop for RunningHub {
    fn drop(&mut self) {
        if let Some(hub) = self.0.take() {
            hub.wait_for_hosts(Duration::from_secs(5));
            hub.end_all();
            hub.shutdown();
        }
    }
}

fn short_tempdir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("vilicus-mac-")
        .tempdir_in("/tmp")
        .unwrap()
}

fn wait_for_screen(
    hub: &Hub,
    id: Uuid,
    cols: u16,
    rows: u16,
    predicate: impl Fn(&str) -> bool,
) -> String {
    let (_link, mut attachment) = hub.attach(id, cols, rows).expect("session attached");
    let mut screen = Screen::from_snapshot(
        attachment.cols,
        attachment.rows,
        HISTORY_LINES,
        &attachment.snapshot,
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let contents = screen.vt().contents();
        if predicate(&contents) {
            return contents;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for terminal output; current screen:\n{contents}"
        );
        match attachment.rx.try_recv() {
            Ok(StreamItem::Output(bytes)) => {
                screen.process(&bytes);
            }
            Ok(StreamItem::Resized { cols, rows }) => screen.resize(cols, rows),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(other) => panic!("unexpected stream error: {other:?}; screen:\n{contents}"),
        }
    }
}

#[test]
fn interactive_zsh_survives_helper_restart_supports_resize_and_ctrl_c() {
    let dir = short_tempdir();
    let zsh_home = dir.path().join("zdotdir");
    fs::create_dir(&zsh_home).unwrap();
    fs::write(zsh_home.join(".zshenv"), "PROMPT='ZPROMPT> '\n").unwrap();
    fs::write(zsh_home.join(".zshrc"), "PROMPT='ZPROMPT> '\n").unwrap();
    let wrapper = dir.path().join("zsh");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nexport ZDOTDIR='{}'\nexec /bin/zsh \"$@\"\n",
            zsh_home.display()
        ),
    )
    .unwrap();
    fs::set_permissions(
        &wrapper,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();

    let config = || HubConfig {
        shell: wrapper.to_str().unwrap().into(),
        hosts: HostsConfig {
            pipe: dir
                .path()
                .join("hosts.sock")
                .into_os_string()
                .into_string()
                .unwrap(),
            markers: Some(dir.path().join("markers")),
            launcher: HostLauncher::Process { exe: EXE.into() },
        },
        ..HubConfig::default()
    };

    let mut first = RunningHub(Some(Hub::new(config())));
    let session = first
        .0
        .as_ref()
        .unwrap()
        .spawn(SpawnRequest {
            command: String::new(),
            cwd: Some(dir.path().to_str().unwrap().into()),
            cols: 80,
            rows: 24,
            ..Default::default()
        })
        .unwrap();

    let first_hub = first.0.as_ref().unwrap();
    wait_for_screen(first_hub, session.id, 80, 24, |s| s.contains("ZPROMPT>"));

    // Interactive typing and output.
    assert!(first_hub.write(session.id, b"echo BEFORE_RESTART_OK\r".to_vec()));
    wait_for_screen(first_hub, session.id, 80, 24, |s| {
        s.contains("BEFORE_RESTART_OK")
    });

    // Resize updates the PTY dimensions seen by zsh.
    let (_viewer, _attachment) = first_hub.attach(session.id, 100, 32).unwrap();
    assert!(first_hub.write(session.id, b"stty size\r".to_vec()));
    wait_for_screen(first_hub, session.id, 100, 32, |s| s.contains("32 100"));

    // Ctrl+C (0x03) interrupts a foreground command without killing the interactive zsh session.
    assert!(first_hub.write(
        session.id,
        b"echo SLEEP_START; sleep 60; echo $((40+2))_UNREACHED\r".to_vec()
    ));
    wait_for_screen(first_hub, session.id, 100, 32, |s| {
        s.contains("SLEEP_START")
    });
    std::thread::sleep(Duration::from_millis(150));
    assert!(first_hub.write(session.id, vec![0x03]));
    assert!(first_hub.write(session.id, b"echo AFTER_CTRL_C_OK\r".to_vec()));
    let after_ctrl_c = wait_for_screen(first_hub, session.id, 100, 32, |s| {
        s.contains("AFTER_CTRL_C_OK")
    });
    assert!(!after_ctrl_c.contains("42_UNREACHED"));

    // Restart the background helper: the session host process survives and reconnects.
    first.0.take().unwrap().shutdown();

    let second = RunningHub(Some(Hub::new(config())));
    let hub = second.0.as_ref().unwrap();
    assert_eq!(hub.wait_for_hosts(Duration::from_secs(8)), (1, 1));
    assert_eq!(hub.list()[0].id, session.id);
    assert!(matches!(hub.list()[0].status, SessionStatus::Running));

    // Prior screen state is preserved across helper restart, and new input still reaches zsh.
    wait_for_screen(hub, session.id, 100, 32, |s| {
        s.contains("BEFORE_RESTART_OK") && s.contains("AFTER_CTRL_C_OK")
    });
    assert!(hub.write(
        session.id,
        b"printf 'SURVIVED_RESTART' > survived.txt\r".to_vec()
    ));
    let deadline = Instant::now() + Duration::from_secs(5);
    let survived = dir.path().join("survived.txt");
    while fs::read_to_string(&survived).ok().as_deref() != Some("SURVIVED_RESTART") {
        assert!(
            Instant::now() < deadline,
            "zsh did not write survived.txt after helper restart"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(hub.close(session.id));
    assert!(hub.list().is_empty());
}

#[test]
fn hook_cli_delivers_over_unix_socket_and_resolves_codex_child_on_macos() {
    let dir = short_tempdir();
    let pipe = dir
        .path()
        .join("hooks.sock")
        .into_os_string()
        .into_string()
        .unwrap();
    let spool = dir.path().join("spool");
    let frames: Arc<Mutex<Vec<HookFrame>>> = Arc::default();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let sink = frames.clone();
    runtime.spawn(hook::serve(
        pipe.clone(),
        Arc::new(move |frame| {
            sink.lock().unwrap().push(frame);
            true
        }),
    ));
    let start = Instant::now();
    while !Path::new(&pipe).exists() {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "hook socket never served"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // Claude hook delivery over Unix domain socket.
    let session = Uuid::new_v4();
    let mut child = Command::new(EXE)
        .arg("hook")
        .env("VILICUS_SESSION", session.to_string())
        .env("VILICUS_HOOKS", &pipe)
        .env("VILICUS_SPOOL", &spool)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"hook_event_name":"Stop","last_assistant_message":"done"}"#)
        .unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(frames.lock().unwrap().len(), 1);
    assert_eq!(frames.lock().unwrap()[0].session, session);
    assert_eq!(frames.lock().unwrap()[0].pid, std::process::id());

    // Codex hook resolution when the hook's subshell already exited (`cli_below` via libproc).
    // Compile a tiny sleeper binary rather than copying `/bin/sleep`, because Apple Silicon
    // kernels SIGKILL copied `arm64e` platform binaries outside system paths.
    let fake_codex = dir.path().join("codex");
    let src = dir.path().join("codex.c");
    fs::write(
        &src,
        "unsigned int sleep(unsigned int); int main(void) { sleep(30); return 0; }\n",
    )
    .unwrap();
    assert!(
        Command::new("/usr/bin/cc")
            .args([src.to_str().unwrap(), "-o", fake_codex.to_str().unwrap(),])
            .status()
            .unwrap()
            .success()
    );
    let mut codex_shell = Command::new("/bin/sh")
        .args([
            "-c",
            "\"$1\" & echo $!; wait",
            "sh",
            fake_codex.to_str().unwrap(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let shell_pid = codex_shell.id();
    let mut line = String::new();
    BufReader::new(codex_shell.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let codex_pid: u32 = line.trim().parse().expect("codex child pid");

    let event_file = dir.path().join("codex-event.json");
    fs::write(
        &event_file,
        br#"{"hook_event_name":"UserPromptSubmit","session_id":"s","prompt":"hi"}"#,
    )
    .unwrap();
    let codex_spool = dir.path().join("codex-spool");
    let status = Command::new("/bin/sh")
        .args([
            "-c",
            &format!(
                "'{EXE}' hook codex < '{}' >/dev/null &",
                event_file.display()
            ),
        ])
        .env("VILICUS_PROVIDER", "codex")
        .env("VILICUS_CODEX_SHELL", shell_pid.to_string())
        .env("VILICUS_SESSION", session.to_string())
        .env("VILICUS_SPOOL", &codex_spool)
        .env_remove("VILICUS_HOOKS")
        .status()
        .unwrap();
    assert!(status.success());

    let deadline = Instant::now() + Duration::from_secs(5);
    let spooled = loop {
        if let Some(frame) = take_spool(&codex_spool).pop() {
            break frame;
        }
        assert!(Instant::now() < deadline, "codex hook did not spool event");
        std::thread::sleep(Duration::from_millis(20));
    };
    let expected_created = process_created(codex_pid);
    let _ = Command::new("/bin/kill")
        .args(["-9", &codex_pid.to_string()])
        .status();
    let _ = codex_shell.kill();
    let _ = codex_shell.wait();
    assert_eq!(spooled.pid, codex_pid);
    assert_eq!(Some(spooled.created), expected_created);
}

#[test]
fn mcp_stdio_server_answers_in_isolated_dirs_without_touching_profile() {
    let dir = short_tempdir();
    let cfg_dir = dir.path().join("config");
    let state_dir = dir.path().join("state");
    let mut process = Command::new(EXE)
        .args(["mcp", "--project", "Acme"])
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .env("XDG_STATE_HOME", &state_dir)
        .env_remove("VILICUS_SESSION")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("vilicus mcp starts");
    let mut stdin = process.stdin.take().unwrap();
    let stdout = process.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if tx.send(line).is_err() {
                return;
            }
        }
    });
    for msg in [
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "macos-test", "version": "1"}
            }
        }),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    ] {
        writeln!(stdin, "{msg}").unwrap();
    }
    stdin.flush().unwrap();

    let first: Value =
        serde_json::from_str(&rx.recv_timeout(Duration::from_secs(10)).unwrap().unwrap()).unwrap();
    let second: Value =
        serde_json::from_str(&rx.recv_timeout(Duration::from_secs(10)).unwrap().unwrap()).unwrap();
    assert_eq!(first["id"], 1);
    assert_eq!(first["result"]["serverInfo"]["name"], "vilicus");
    assert_eq!(second["id"], 2);
    assert!(!second["result"]["tools"].as_array().unwrap().is_empty());

    drop(stdin);
    assert!(process.wait().unwrap().success());
    assert!(!cfg_dir.exists(), "vilicus mcp must not create helper.toml");
}
