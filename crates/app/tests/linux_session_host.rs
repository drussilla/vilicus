#![cfg(target_os = "linux")]

use std::{sync::Arc, time::Duration};

use vilicus_helper::{
    Hub, HubConfig,
    hosts::{HostLauncher, HostsConfig},
    hub::SpawnRequest,
};
use vilicus_protocol::SessionStatus;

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

#[test]
fn command_session_survives_helper_restart_and_accepts_input() {
    let dir = tempfile::tempdir().unwrap();
    let config = || HubConfig {
        shell: "/bin/sh".into(),
        hosts: HostsConfig {
            pipe: dir
                .path()
                .join("hosts.sock")
                .into_os_string()
                .into_string()
                .unwrap(),
            markers: Some(dir.path().join("markers")),
            launcher: HostLauncher::Process {
                exe: env!("CARGO_BIN_EXE_vilicus").into(),
            },
        },
        ..HubConfig::default()
    };
    let mut first = RunningHub(Some(Hub::new(config())));
    let session = first
        .0
        .as_ref()
        .unwrap()
        .spawn(SpawnRequest {
            command: "IFS= read -r line && printf '%s' \"$line\" > received.txt".into(),
            cwd: Some(dir.path().to_str().unwrap().into()),
            cols: 80,
            rows: 24,
            ..Default::default()
        })
        .unwrap();
    first.0.take().unwrap().shutdown();

    let second = RunningHub(Some(Hub::new(config())));
    let hub = second.0.as_ref().unwrap();
    assert_eq!(hub.wait_for_hosts(Duration::from_secs(8)), (1, 1));
    assert_eq!(hub.list()[0].id, session.id);
    assert!(matches!(hub.list()[0].status, SessionStatus::Running));
    assert!(hub.write(session.id, b"linux pty\n".to_vec()));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while matches!(hub.list()[0].status, SessionStatus::Running) {
        assert!(std::time::Instant::now() < deadline, "session did not exit");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        std::fs::read_to_string(dir.path().join("received.txt")).unwrap(),
        "linux pty"
    );
}
