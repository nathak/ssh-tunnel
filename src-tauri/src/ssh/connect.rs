use std::sync::{Arc, Mutex as StdMutex};

use anyhow::{Context, Result};
use russh::{
    client::{self, Handle, Handler},
    keys::{load_secret_key, PrivateKeyWithHashAlg, PublicKey},
};

use crate::{
    model::AuthType,
    storage::ConfigStore,
};

#[derive(Clone)]
pub struct ClientHandler {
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

/// 프로젝트의 Bastion 호스트에 연결하고 인증한다.
///
/// 연결할 때마다 저장소에서 프로젝트와 호스트 키 지문을 다시 읽는다.
/// 호출자가 들고 있는 오래된 스냅샷의 지문(None)을 믿으면, 첫 TOFU 이후의
/// 재연결에서도 모든 호스트 키를 수락하게 되기 때문이다.
/// 저장된 지문이 있으면 반드시 일치해야 하고, 절대 덮어쓰지 않는다.
/// 지문이 없을 때만 인증에 성공한 뒤 관측한 지문을 저장한다(TOFU).
pub async fn connect_authenticated(
    store: &Arc<StdMutex<ConfigStore>>,
    project_id: &str,
    secret: Option<&str>,
) -> Result<Handle<ClientHandler>> {
    let project = store
        .lock()
        .map_err(|_| anyhow::anyhow!("설정 잠금이 손상되었습니다"))?
        .project(project_id)
        .context("프로젝트를 찾을 수 없습니다")?;
    let bastion = &project.bastion;

    let observed = Arc::new(StdMutex::new(None));
    let handler = ClientHandler {
        expected_fingerprint: bastion.host_key_fingerprint.clone(),
        observed_fingerprint: Arc::clone(&observed),
    };
    let config = Arc::new(client::Config::default());
    let address = (bastion.host.as_str(), bastion.port);
    let mut session = client::connect(config, address, handler)
        .await
        .with_context(|| format!("Bastion SSH 연결 실패: {}:{}", address.0, address.1))?;

    let authenticated = match bastion.auth_type {
        AuthType::Password => session
            .authenticate_password(
                bastion.username.clone(),
                secret.context("SSH 비밀번호가 없습니다")?.to_owned(),
            )
            .await?
            .success(),
        AuthType::Pem => {
            let key = load_secret_key(&bastion.pem_path, secret.filter(|value| !value.is_empty()))
                .with_context(|| format!("PEM 키를 읽지 못했습니다: {}", bastion.pem_path))?;
            let hash = session.best_supported_rsa_hash().await?.flatten();
            session
                .authenticate_publickey(
                    bastion.username.clone(),
                    PrivateKeyWithHashAlg::new(Arc::new(key), hash),
                )
                .await?
                .success()
        }
    };
    if !authenticated {
        anyhow::bail!("SSH 인증에 실패했습니다");
    }

    if bastion.host_key_fingerprint.is_none() {
        if let Some(fingerprint) = observed.lock().ok().and_then(|value| value.clone()) {
            let mut store = store
                .lock()
                .map_err(|_| anyhow::anyhow!("설정 잠금이 손상되었습니다"))?;
            // 연결하는 사이에 다른 경로가 지문을 저장했다면 덮어쓰지 않는다.
            // 호스트나 포트가 바뀌었다면 관측한 지문은 이전 서버의 것이므로 저장하지 않는다.
            let still_unpinned = store.project(project_id).is_some_and(|current| {
                current.bastion.host_key_fingerprint.is_none()
                    && current.bastion.host == bastion.host
                    && current.bastion.port == bastion.port
            });
            if still_unpinned {
                store.update_fingerprint(project_id, fingerprint)?;
            }
        }
    }

    Ok(session)
}
