use std::{
    collections::HashMap,
    sync::{Arc, Mutex as StdMutex},
};

use russh::{client::Handle, Disconnect};
use tokio::sync::Mutex;

use crate::{
    ssh::connect::{connect_authenticated, ClientHandler, ConnectError, HostKeyPolicy},
    storage::{get_secret, ConfigStore},
};

pub type SshHandle = Arc<Handle<ClientHandler>>;

/// 프로젝트마다 SSH 연결을 하나씩 들고, 터미널과 SFTP 채널이 이를 공유한다.
///
/// 터널의 연결과는 수명을 분리했다. 터널을 멈추거나 재연결해도 열려 있는 터미널은
/// 영향을 받지 않는다. 연결은 처음 필요할 때 만들고, 끊어졌으면 다음 `acquire`가 다시 만든다.
#[derive(Default)]
pub struct SessionPool {
    // 프로젝트별 슬롯을 따로 잠가서, 한 프로젝트의 느린 연결이 다른 프로젝트를 막지 않게 한다.
    slots: StdMutex<HashMap<String, Arc<Mutex<Option<SshHandle>>>>>,
}

impl SessionPool {
    pub fn new() -> Self {
        Self::default()
    }

    fn slot(&self, project_id: &str) -> Arc<Mutex<Option<SshHandle>>> {
        let mut slots = self.slots.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(slots.entry(project_id.to_owned()).or_default())
    }

    /// 살아 있는 연결을 돌려주고, 없거나 끊어졌으면 새로 연다.
    /// 호스트 키가 확인되지 않았으면 `HostKeyUnknown`으로 실패한다.
    pub async fn acquire(
        &self,
        store: &Arc<StdMutex<ConfigStore>>,
        project_id: &str,
    ) -> Result<SshHandle, ConnectError> {
        let slot = self.slot(project_id);
        let mut guard = slot.lock().await;
        if let Some(handle) = guard.as_ref() {
            if !handle.is_closed() {
                return Ok(Arc::clone(handle));
            }
        }

        let auth_type = store
            .lock()
            .map_err(|_| anyhow::anyhow!("설정 잠금이 손상되었습니다"))?
            .project(project_id)
            .ok_or_else(|| anyhow::anyhow!("프로젝트를 찾을 수 없습니다"))?
            .bastion
            .auth_type;
        let secret = get_secret(project_id, auth_type)?;
        let handle = Arc::new(
            connect_authenticated(store, project_id, secret.as_deref(), HostKeyPolicy::RequireConfirm)
                .await?,
        );
        *guard = Some(Arc::clone(&handle));
        Ok(handle)
    }

    /// 프로젝트의 연결을 끊고 풀에서 뺀다. 이 연결 위의 터미널과 SFTP 채널도 함께 끊어진다.
    pub async fn close_project(&self, project_id: &str) {
        let slot = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(project_id);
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
