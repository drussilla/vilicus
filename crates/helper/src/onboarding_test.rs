//! A disposable desktop instance. The window owns the helper and its session hosts.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

use anyhow::{Context, Result, ensure};
use tokio::{net::TcpListener, runtime::Runtime, task::JoinHandle};

use crate::{Hub, HubConfig, channel, claude::ClaudeConfig, config, shell};

static DIRECTORY: OnceLock<PathBuf> = OnceLock::new();

pub fn directory() -> Option<&'static Path> {
    DIRECTORY.get().map(PathBuf::as_path)
}

pub struct Instance {
    hub: Arc<Hub>,
    server: JoinHandle<anyhow::Result<()>>,
    _runtime: Runtime,
}

impl Instance {
    /// The caller owns a fresh temporary directory for the lifetime of the instance.
    pub fn start(dir: &Path) -> Result<Self> {
        ensure!(
            dir.is_absolute() && dir.read_dir()?.next().is_none(),
            "Expected an empty, absolute test directory"
        );
        DIRECTORY
            .set(dir.to_owned())
            .map_err(|_| anyhow::anyhow!("Test instance already initialized"))?;
        #[cfg(unix)]
        crate::unix::private_state_dir(dir)?;
        let runtime = Runtime::new()?;
        let listener = runtime.block_on(TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)))?;
        let addr = listener.local_addr()?;
        let file = config::config_file();
        let (token, _) = config::load_or_create_token(&file)?;
        config::set_options(
            &file,
            &config::Options {
                listen: Some(addr.to_string()),
                ..Default::default()
            },
            config::Existing::Replace,
        )?;
        let hub = Hub::new(HubConfig {
            token,
            hostname: crate::hostname_or("This PC"),
            shell: shell::default_shell(),
            projects_file: Some(dir.join("projects.toml")),
            controllers_file: Some(dir.join("controllers.toml")),
            feed_file: Some(dir.join("feed.json")),
            claude: Some(ClaudeConfig::new(
                dir.join("claude"),
                channel::scratch_pipe_name("onboarding-hooks"),
                std::env::current_exe().context("finding the hook and MCP executable")?,
            )),
            // In-process session hosts on a fresh IPC channel, no markers or network.
            ..Default::default()
        });
        crate::desktop::spawn_monitor(hub.clone());
        let server = runtime.spawn(crate::serve(listener, hub.clone()));
        Ok(Self {
            hub,
            server,
            _runtime: runtime,
        })
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        self.server.abort();
        self.hub.controller_store().stop();
        self.hub.end_all();
        self.hub.shutdown();
    }
}
