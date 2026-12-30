use std::{
    fs,
    path::Path,
    sync::{Arc, RwLock},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use vilicus_client::{
    Client, ConnState, MachineConfig, SessionInfo, Uuid,
    machines::{MachineList, is_loopback, local_machine},
    transfer::Route,
};

#[derive(Deserialize)]
struct Helper {
    listen: Option<String>,
    token: String,
}

#[derive(Default, Deserialize)]
struct Extras {
    #[serde(default)]
    machine: Vec<MachineConfig>,
}

pub struct Fleet(RwLock<Arc<Client>>);

impl Fleet {
    pub fn sync_gateways(&self, roaming: &mut crate::roaming::Roaming) -> Result<()> {
        let client = self.client();
        let net = {
            let local = client.lock(0);
            matches!(local.conn, ConnState::Connected { .. })
                .then(|| local.network.clone())
                .flatten()
        };
        let mut replies = Vec::new();
        for i in 1..client.machine_count() {
            let m = client.lock(i);
            if let Some(id) = m.config.id
                && m.machine_id == Some(id)
                && m.config.key.is_some()
                && matches!(m.conn, ConnState::Connected { .. })
                && m.features
                    .iter()
                    .any(|f| f == vilicus_protocol::FEATURE_WEB_GATEWAY)
            {
                if let Some(info) = m.web_gateway.clone() {
                    replies.push((id, info));
                }
                drop(m);
                client.request_web_gateway(i);
            }
        }
        roaming.sync(net.as_ref(), replies)
    }

    pub fn start(dir: &Path) -> Result<Arc<Self>> {
        let contents =
            fs::read_to_string(dir.join("helper.toml")).context("Open Vilicus on this PC first")?;
        // TOML parser errors can quote the token.
        let helper: Helper = toml::from_str(&contents)
            .ok()
            .context("Invalid helper.toml")?;
        ensure!(
            !helper.token.trim().is_empty(),
            "Missing Vilicus helper token"
        );
        let extras: Extras = match fs::read_to_string(dir.join("machines.toml")) {
            Ok(text) => toml::from_str(&text)
                .ok()
                .context("Invalid machines.toml")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Extras::default(),
            Err(e) => return Err(e.into()),
        };
        let local = local_machine(
            helper.listen.as_deref(),
            helper.token,
            vilicus_helper::hostname_or("This PC"),
        );
        let mut list = MachineList::new(
            local,
            extras
                .machine
                .into_iter()
                .filter(|m| !is_loopback(&m.address))
                .collect(),
        );
        let client = |configs| Arc::new(Client::new(configs, Arc::new(|| {})));
        let fleet = Arc::new(Self(RwLock::new(client(list.desired()))));
        let updating = fleet.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let current = updating.client();
                if let Some(configs) = list.sync(&current) {
                    *updating.0.write().unwrap() = client(configs);
                }
            }
        });
        Ok(fleet)
    }

    fn client(&self) -> Arc<Client> {
        self.0.read().unwrap().clone()
    }

    pub fn sessions(&self) -> Vec<Value> {
        let client = self.client();
        (0..client.machine_count())
            .map(|i| {
                let m = client.lock(i);
                let status = match m.conn {
                    ConnState::Connected { .. } => "online",
                    ConnState::Connecting => "connecting",
                    ConnState::Offline { .. } => "offline",
                };
                let items: Vec<_> = m
                    .sessions
                    .iter()
                    .rev()
                    .map(|s| {
                        json!({
                            "id": s.id, "title": s.title, "command": s.command, "task": s.task,
                            "project": s.project, "cwd": s.cwd, "status": s.status,
                            "activity": s.claude.as_ref().map(|c| json!({"state": c.state, "stuck": c.stuck}))
                        })
                    })
                    .collect();
                json!({"name": m.config.name, "status": status, "sessions": items})
            })
            .collect()
    }

    pub fn find(&self, id: Uuid) -> Option<(MachineConfig, SessionInfo)> {
        let (client, i, session) = self.locate(id)?;
        let config = client.lock(i).config.clone();
        Some((config, session))
    }

    /// For transferring files with the computer of session `id`.
    pub fn files(&self, id: Uuid) -> Option<(Route, SessionInfo)> {
        let (client, i, session) = self.locate(id)?;
        Some((client.file_route(i), session))
    }

    /// The connected machine that has session `id`.
    fn locate(&self, id: Uuid) -> Option<(Arc<Client>, usize, SessionInfo)> {
        let client = self.client();
        for i in 0..client.machine_count() {
            let m = client.lock(i);
            if matches!(m.conn, ConnState::Connected { .. })
                && let Some(s) = m.sessions.iter().find(|s| s.id == id).cloned()
            {
                drop(m);
                return Some((client, i, s));
            }
        }
        None
    }
}
