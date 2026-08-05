use std::{
    collections::HashMap,
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use russh::{
    client::{self, Handler, Handle},
    keys::{load_secret_key, PrivateKeyWithHashAlg, PublicKey},
};
use tauri::{AppHandle, Emitter};
use tokio::{
    io::copy_bidirectional,
    net::{TcpListener, TcpStream},
    sync::{Mutex, RwLock},
};
use tokio_util::sync::CancellationToken;

use crate::{
    model::{AuthType, ConnectionState, ProjectConfig, ProjectStatus, TunnelConfig},
    storage::{get_secret, ConfigStore},
};

pub struct TunnelManager {
    runtimes: Mutex<HashMap<String, CancellationToken>>,
    statuses: RwLock<HashMap<String, ProjectStatus>>,
}

impl TunnelManager {
    pub fn new() -> Self {
        Self {
            runtimes: Mutex::new(HashMap::new()),
            statuses: RwLock::new(HashMap::new()),
        }
    }

    pub async fn start(
        self: &Arc<Self>,
        app: AppHandle,
        store: Arc<StdMutex<ConfigStore>>,
        project: ProjectConfig,
    ) -> Result<()> {
        let mut runtimes = self.runtimes.lock().await;
        if runtimes.contains_key(&project.id) {
            anyhow::bail!("이미 실행 중인 프로젝트입니다");
        }

        let secret = get_secret(&project.id, project.bastion.auth_type)?;
        if project.bastion.auth_type == AuthType::Password && secret.is_none() {
            anyhow::bail!("저장된 SSH 비밀번호가 없습니다. 프로젝트를 저장한 뒤 다시 연결하세요");
        }

        let cancel = CancellationToken::new();
        runtimes.insert(project.id.clone(), cancel.clone());
        drop(runtimes);

        let manager = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            run_project(
                Arc::clone(&manager),
                app.clone(),
                store,
                project.clone(),
                secret,
                cancel,
            )
            .await;
            manager.runtimes.lock().await.remove(&project.id);
        });
        Ok(())
    }

    pub async fn stop(&self, app: &AppHandle, project_id: &str) {
        if let Some(cancel) = self.runtimes.lock().await.get(project_id) {
            cancel.cancel();
        }
        self.set_status(
            app,
            ProjectStatus::stopped(project_id.to_owned()),
        )
        .await;
    }

    pub async fn statuses(&self, project_ids: &[String]) -> Vec<ProjectStatus> {
        let statuses = self.statuses.read().await;
        project_ids
            .iter()
            .map(|id| {
                statuses
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| ProjectStatus::stopped(id.clone()))
            })
            .collect()
    }

    async fn set_status(&self, app: &AppHandle, status: ProjectStatus) {
        self.statuses
            .write()
            .await
            .insert(status.project_id.clone(), status.clone());
        let _ = app.emit("tunnel-status", status);
    }
}

async fn run_project(
    manager: Arc<TunnelManager>,
    app: AppHandle,
    store: Arc<StdMutex<ConfigStore>>,
    project: ProjectConfig,
    secret: Option<String>,
    cancel: CancellationToken,
) {
    let mut retry_count = 0;
    loop {
        if cancel.is_cancelled() {
            break;
        }
        let state = if retry_count == 0 {
            ConnectionState::Connecting
        } else {
            ConnectionState::Retrying
        };
        manager
            .set_status(
                &app,
                ProjectStatus {
                    project_id: project.id.clone(),
                    state,
                    message: format!("{}:{}에 연결 중", project.bastion.host, project.bastion.port),
                    retry_count,
                    connected_since: None,
                },
            )
            .await;

        match connect_and_forward(
            &manager,
            &app,
            &project,
            secret.as_deref(),
            retry_count,
            &cancel,
            &store,
        )
        .await
        {
            Ok(()) if cancel.is_cancelled() => break,
            Ok(()) => {
                retry_count += 1;
                manager
                    .set_status(
                        &app,
                        ProjectStatus {
                            project_id: project.id.clone(),
                            state: ConnectionState::Retrying,
                            message: "SSH 연결이 종료되었습니다".into(),
                            retry_count,
                            connected_since: None,
                        },
                    )
                    .await;
            }
            Err(error) => {
                retry_count += 1;
                let retrying = project.auto_reconnect && !cancel.is_cancelled();
                manager
                    .set_status(
                        &app,
                        ProjectStatus {
                            project_id: project.id.clone(),
                            state: if retrying {
                                ConnectionState::Retrying
                            } else {
                                ConnectionState::Error
                            },
                            message: error.to_string(),
                            retry_count,
                            connected_since: None,
                        },
                    )
                    .await;
                if !retrying {
                    return;
                }
            }
        }

        if !project.auto_reconnect {
            return;
        }
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(Duration::from_secs(project.retry_interval_secs.max(1))) => {}
        }
    }

    manager
        .set_status(&app, ProjectStatus::stopped(project.id))
        .await;
}

async fn connect_and_forward(
    manager: &Arc<TunnelManager>,
    app: &AppHandle,
    project: &ProjectConfig,
    secret: Option<&str>,
    retry_count: u32,
    cancel: &CancellationToken,
    store: &Arc<StdMutex<ConfigStore>>,
) -> Result<()> {
    let enabled: Vec<_> = project
        .tunnels
        .iter()
        .filter(|tunnel| tunnel.enabled)
        .cloned()
        .collect();
    if enabled.is_empty() {
        anyhow::bail!("활성화된 터널이 없습니다");
    }

    let mut listeners = Vec::with_capacity(enabled.len());
    for tunnel in enabled {
        let address = format!("{}:{}", tunnel.local_host, tunnel.local_port);
        let listener = TcpListener::bind(&address)
            .await
            .with_context(|| format!("로컬 포트를 열 수 없습니다: {address}"))?;
        listeners.push((listener, tunnel));
    }

    let observed = Arc::new(StdMutex::new(None));
    let handler = ClientHandler {
        expected_fingerprint: project.bastion.host_key_fingerprint.clone(),
        observed_fingerprint: Arc::clone(&observed),
    };
    let config = Arc::new(client::Config::default());
    let address = (project.bastion.host.as_str(), project.bastion.port);
    let mut session = client::connect(config, address, handler)
        .await
        .with_context(|| format!("Bastion SSH 연결 실패: {}:{}", address.0, address.1))?;

    let authenticated = match project.bastion.auth_type {
        AuthType::Password => {
            session
                .authenticate_password(
                    project.bastion.username.clone(),
                    secret.context("SSH 비밀번호가 없습니다")?.to_owned(),
                )
                .await?
                .success()
        }
        AuthType::Pem => {
            let key = load_secret_key(
                &project.bastion.pem_path,
                secret.filter(|value| !value.is_empty()),
            )
            .with_context(|| format!("PEM 키를 읽지 못했습니다: {}", project.bastion.pem_path))?;
            let hash = session.best_supported_rsa_hash().await?.flatten();
            session
                .authenticate_publickey(
                    project.bastion.username.clone(),
                    PrivateKeyWithHashAlg::new(Arc::new(key), hash),
                )
                .await?
                .success()
        }
    };
    if !authenticated {
        anyhow::bail!("SSH 인증에 실패했습니다");
    }

    if project.bastion.host_key_fingerprint.is_none() {
        if let Some(fingerprint) = observed.lock().ok().and_then(|value| value.clone()) {
            store
                .lock()
                .map_err(|_| anyhow::anyhow!("설정 잠금이 손상되었습니다"))?
                .update_fingerprint(&project.id, fingerprint)?;
        }
    }

    manager
        .set_status(
            app,
            ProjectStatus {
                project_id: project.id.clone(),
                state: ConnectionState::Connected,
                message: format!(
                    "{}개 터널 연결됨 · {}@{}",
                    listeners.len(),
                    project.bastion.username,
                    project.bastion.host
                ),
                retry_count,
                connected_since: Some(now_millis()),
            },
        )
        .await;

    let session = Arc::new(session);
    let cycle_cancel = cancel.child_token();
    for (listener, tunnel) in listeners {
        let handle = Arc::clone(&session);
        let token = cycle_cancel.clone();
        tauri::async_runtime::spawn(async move {
            accept_connections(listener, tunnel, handle, token).await;
        });
    }

    let mut interval = tokio::time::interval(Duration::from_secs(
        project.health_check_interval_secs.max(3),
    ));
    interval.tick().await;
    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                cycle_cancel.cancel();
                return Ok(());
            }
            _ = interval.tick() => {
                if session.is_closed() {
                    cycle_cancel.cancel();
                    anyhow::bail!("SSH 연결이 끊어졌습니다");
                }
                if let Err(error) = session.send_ping().await {
                    cycle_cancel.cancel();
                    return Err(error).context("SSH 상태 확인에 실패했습니다");
                }
            }
        }
    }
}

async fn accept_connections(
    listener: TcpListener,
    tunnel: TunnelConfig,
    session: Arc<Handle<ClientHandler>>,
    cancel: CancellationToken,
) {
    loop {
        let accepted = tokio::select! {
            _ = cancel.cancelled() => return,
            result = listener.accept() => result,
        };
        let Ok((mut local, peer)) = accepted else {
            return;
        };
        let session = Arc::clone(&session);
        let tunnel = tunnel.clone();
        let connection_cancel = cancel.clone();
        tauri::async_runtime::spawn(async move {
            let opened = tokio::select! {
                _ = connection_cancel.cancelled() => return,
                result = session.channel_open_direct_tcpip(
                    tunnel.remote_host,
                    tunnel.remote_port.into(),
                    peer.ip().to_string(),
                    peer.port().into(),
                ) => result,
            };
            if let Ok(channel) = opened {
                let mut remote = channel.into_stream();
                tokio::select! {
                    _ = connection_cancel.cancelled() => {}
                    _ = copy_bidirectional(&mut local, &mut remote) => {}
                }
            }
        });
    }
}

#[derive(Clone)]
struct ClientHandler {
    expected_fingerprint: Option<String>,
    observed_fingerprint: Arc<StdMutex<Option<String>>>,
}

impl Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(&mut self, server_public_key: &PublicKey) -> Result<bool, Self::Error> {
        let fingerprint = server_public_key
            .fingerprint(russh::keys::ssh_key::HashAlg::Sha256)
            .to_string();
        if let Ok(mut observed) = self.observed_fingerprint.lock() {
            *observed = Some(fingerprint.clone());
        }
        Ok(self
            .expected_fingerprint
            .as_ref()
            .is_none_or(|expected| expected == &fingerprint))
    }
}

pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
