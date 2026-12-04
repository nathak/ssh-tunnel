use std::{
    collections::HashMap,
    sync::{Arc, Mutex as StdMutex},
};

use russh::{client::Handle, Disconnect};
use tokio::sync::Mutex;

use crate::{
    model::SessionTarget,
    ssh::connect::{
        connect_authenticated, connect_via_bastion, ClientHandler, ConnectError, HostKeyPolicy,
    },
    storage::{get_secret, tunnel_secret_owner, ConfigStore},
};

pub type SshHandle = Arc<Handle<ClientHandler>>;

/// (프로젝트, 대상)마다 SSH 연결을 하나씩 들고, 터미널과 SFTP 채널이 이를 공유한다.
///
/// 터널의 연결과는 수명을 분리했다. 터널을 멈추거나 재연결해도 열려 있는 터미널은
/// 영향을 받지 않는다. 연결은 처음 필요할 때 만들고, 끊어졌으면 다음 `acquire`가 다시 만든다.
#[derive(Default)]
pub struct SessionPool {
    // 프로젝트별 슬롯을 따로 잠가서, 한 프로젝트의 느린 연결이 다른 프로젝트를 막지 않게 한다.
    slots: StdMutex<HashMap<SlotKey, Arc<Mutex<Option<SshHandle>>>>>,
}

type SlotKey = (String, SessionTarget);

impl SessionPool {
    pub fn new() -> Self {
        Self::default()
    }

    fn slot(&self, project_id: &str, target: &SessionTarget) -> Arc<Mutex<Option<SshHandle>>> {
        let mut slots = self.slots.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(slots.entry((project_id.to_owned(), target.clone())).or_default())
    }

    /// 살아 있는 연결을 돌려주고, 없거나 끊어졌으면 새로 연다.
    /// 호스트 키가 확인되지 않았으면 `HostKeyUnknown`으로 실패한다.
    pub async fn acquire(
        &self,
        store: &Arc<StdMutex<ConfigStore>>,
        project_id: &str,
    ) -> Result<SshHandle, ConnectError> {
        self.acquire_target(store, project_id, &SessionTarget::Bastion, None)
            .await
    }

    /// Bastion이면 직접, 터널 대상이면 Bastion 연결 위의 `direct-tcpip`로 연결한다.
    /// `secret`은 화면에서 막 입력한 값이며, 없으면 키체인의 저장값을 쓴다.
    pub async fn acquire_target(
        &self,
        store: &Arc<StdMutex<ConfigStore>>,
        project_id: &str,
        target: &SessionTarget,
        secret: Option<&str>,
    ) -> Result<SshHandle, ConnectError> {
        // 대상 서버 연결은 Bastion 연결을 타고 가므로, 자기 슬롯을 잠그기 전에 먼저 얻는다.
        let bastion = match target {
            SessionTarget::Bastion => None,
            SessionTarget::Tunnel { .. } => Some(Box::pin(self.acquire(store, project_id)).await?),
        };
        let slot = self.slot(project_id, target);
        let mut guard = slot.lock().await;
        if let Some(handle) = guard.as_ref() {
            if !handle.is_closed() {
                return Ok(Arc::clone(handle));
            }
        }

        let project = store
            .lock()
            .map_err(|_| anyhow::anyhow!("설정 잠금이 손상되었습니다"))?
            .project(project_id)
            .ok_or_else(|| anyhow::anyhow!("프로젝트를 찾을 수 없습니다"))?;
        let handle = match (target, bastion) {
            (SessionTarget::Tunnel { tunnel_id }, Some(bastion)) => {
                let ssh = project
                    .tunnels
                    .iter()
                    .find(|tunnel| &tunnel.id == tunnel_id)
                    .and_then(|tunnel| tunnel.ssh.as_ref())
                    .ok_or_else(|| anyhow::anyhow!("대상 서버 접속 정보가 없습니다"))?;
                let stored;
                let secret = match secret {
                    Some(value) => Some(value),
                    None => {
                        stored = get_secret(&tunnel_secret_owner(project_id, tunnel_id), ssh.auth_type)?;
                        stored.as_deref()
                    }
                };
                Arc::new(connect_via_bastion(&bastion, store, project_id, tunnel_id, secret).await?)
            }
            _ => {
                let secret = get_secret(project_id, project.bastion.auth_type)?;
                Arc::new(
                    connect_authenticated(
                        store,
                        project_id,
                        secret.as_deref(),
                        HostKeyPolicy::RequireConfirm,
                    )
                    .await?,
                )
            }
        };
        // 연결하는 동안 `close_*`가 이 슬롯을 맵에서 뺐다면 이 연결은 이전 설정의 것이고 이후로는
        // 닫을 방법이 없다. `close_*`는 맵에서 뺀 뒤 슬롯 잠금을 기다리므로, 잠금을 쥔 채 확인하면 된다.
        let still_registered = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&(project_id.to_owned(), target.clone()))
            .is_some_and(|registered| Arc::ptr_eq(registered, &slot));
        if !still_registered {
            disconnect(Some(handle)).await;
            return Err(anyhow::anyhow!("연결하는 동안 설정이 변경되어 연결을 닫았습니다. 다시 시도하세요").into());
        }
        *guard = Some(Arc::clone(&handle));
        Ok(handle)
    }

    /// 프로젝트의 연결을 끊고 풀에서 뺀다. 이 연결 위의 터미널과 SFTP 채널도 함께 끊어진다.
    pub async fn close_project(&self, project_id: &str) {
        let removed: Vec<_> = {
            let mut slots = self.slots.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let keys: Vec<_> = slots.keys().filter(|key| key.0 == project_id).cloned().collect();
            keys.into_iter().filter_map(|key| slots.remove(&key)).collect()
        };
        // 대상 서버 연결이 Bastion 위에 있으므로 슬롯 순서와 상관없이 모두 끊는다.
        for slot in removed {
            disconnect(slot.lock().await.take()).await;
        }
    }

    /// 한 대상의 연결만 끊는다. Bastion 연결과 다른 대상의 세션은 그대로 둔다.
    pub async fn close_target(&self, project_id: &str, target: &SessionTarget) {
        let slot = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&(project_id.to_owned(), target.clone()));
        if let Some(slot) = slot {
            disconnect(slot.lock().await.take()).await;
        }
    }

    pub async fn close_all(&self) {
        let slots = std::mem::take(
            &mut *self.slots.lock().unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        for slot in slots.into_values() {
            disconnect(slot.lock().await.take()).await;
        }
    }
}

async fn disconnect(handle: Option<SshHandle>) {
    if let Some(handle) = handle {
        let _ = handle
            .disconnect(Disconnect::ByApplication, "session closed", "en")
            .await;
    }
}
