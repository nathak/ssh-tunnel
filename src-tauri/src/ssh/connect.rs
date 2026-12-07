use std::{
    fmt,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use anyhow::Context;
use russh::{
    client::{self, Handle, Handler},
    keys::{load_secret_key, PrivateKeyWithHashAlg, PublicKey},
};
use serde::Serialize;

use crate::{
    model::{AuthType, ProjectConfig, SessionTarget},
    storage::ConfigStore,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
const KEEPALIVE_MAX: usize = 3;

/// 저장된 호스트 키 지문이 없을 때 어떻게 처리할지 정한다.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HostKeyPolicy {
    /// 인증에 성공하면 처음 본 지문을 저장한다(터널의 기존 TOFU 동작).
    AutoAccept,
    /// 사용자가 지문을 확인해 `trust_host_key`로 저장하기 전에는 연결을 거부한다.
    RequireConfirm,
}

#[derive(Debug)]
pub enum ConnectError {
    /// 저장된 지문이 없고 확인이 필요하다. `target`은 어느 서버의 지문인지 알려 준다.
    HostKeyUnknown {
        fingerprint: String,
        target: SessionTarget,
    },
    /// 저장된 지문과 서버가 보낸 지문이 다르다.
    HostKeyMismatch {
        expected: String,
        got: String,
        target: SessionTarget,
    },
    /// Wrong credentials or an unreadable key. Retrying cannot help and risks locking the account.
    Auth(anyhow::Error),
    Other(anyhow::Error),
}

impl ConnectError {
    /// 호스트 키 문제는 재시도해도 해결되지 않고, 의심스러운 서버에 계속 접속하게 된다.
    pub fn is_host_key(&self) -> bool {
        matches!(
            self,
            Self::HostKeyUnknown { .. } | Self::HostKeyMismatch { .. }
        )
    }

    /// Network-level failures are worth retrying; host key and credential problems are not.
    pub fn is_retryable(&self) -> bool {
        !self.is_host_key() && !matches!(self, Self::Auth(_))
    }
}

/// 프론트로 보내는 연결 오류. `kind`로 지문 확인 창을 띄울지 가린다.
#[derive(Serialize, Debug)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ConnectErrorPayload {
    #[serde(rename_all = "camelCase")]
    HostKeyUnknown {
        fingerprint: String,
        target: SessionTarget,
        message: String,
    },
    #[serde(rename_all = "camelCase")]
    HostKeyMismatch {
        expected: String,
        got: String,
        target: SessionTarget,
        message: String,
    },
    #[serde(rename_all = "camelCase")]
    Other { message: String },
}

impl From<ConnectError> for ConnectErrorPayload {
    fn from(error: ConnectError) -> Self {
        let message = error.to_string();
        match error {
            ConnectError::HostKeyUnknown { fingerprint, target } => Self::HostKeyUnknown {
                fingerprint,
                target,
                message,
            },
            ConnectError::HostKeyMismatch {
                expected,
                got,
                target,
            } => Self::HostKeyMismatch {
                expected,
                got,
                target,
                message,
            },
            ConnectError::Auth(_) | ConnectError::Other(_) => Self::Other { message },
        }
    }
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HostKeyUnknown { fingerprint, .. } => {
                write!(f, "확인되지 않은 호스트 키입니다 ({fingerprint})")
            }
            Self::HostKeyMismatch { expected, got, .. } => write!(
                f,
                "호스트 키가 저장된 값과 다릅니다. 중간자 공격일 수 있습니다 (저장됨 {expected}, 수신 {got})"
            ),
            Self::Auth(error) | Self::Other(error) => write!(f, "{error:#}"),
        }
    }
}

impl std::error::Error for ConnectError {}

impl From<anyhow::Error> for ConnectError {
    fn from(error: anyhow::Error) -> Self {
        Self::Other(error)
    }
}

impl From<russh::Error> for ConnectError {
    fn from(error: russh::Error) -> Self {
        Self::Other(error.into())
    }
}

#[derive(Clone)]
pub struct ClientHandler {
    expected_fingerprint: Option<String>,
    policy: HostKeyPolicy,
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
        Ok(host_key_accepted(
            self.expected_fingerprint.as_deref(),
            &fingerprint,
            self.policy,
        ))
    }
}

fn host_key_accepted(expected: Option<&str>, observed: &str, policy: HostKeyPolicy) -> bool {
    match expected {
        Some(expected) => expected == observed,
        None => policy == HostKeyPolicy::AutoAccept,
    }
}

/// 연결이 거부된 뒤, 관측한 지문으로 호스트 키 문제인지 가려낸다.
fn classify_rejection(
    expected: Option<&str>,
    observed: Option<&str>,
    policy: HostKeyPolicy,
    target: &SessionTarget,
) -> Option<ConnectError> {
    let observed = observed?;
    if host_key_accepted(expected, observed, policy) {
        return None;
    }
    Some(match expected {
        Some(expected) => ConnectError::HostKeyMismatch {
            expected: expected.to_owned(),
            got: observed.to_owned(),
            target: target.clone(),
        },
        None => ConnectError::HostKeyUnknown {
            fingerprint: observed.to_owned(),
            target: target.clone(),
        },
    })
}

/// 접속할 서버의 인증 정보. Bastion과 포트포워딩 대상이 같은 인증 코드를 쓰게 한다.
struct Endpoint<'a> {
    username: &'a str,
    auth_type: AuthType,
    pem_path: &'a str,
}

fn client_config() -> Arc<client::Config> {
    // 기본 설정에는 keepalive가 없어서 절전이나 NAT 만료로 반쯤 끊긴 연결이 `is_closed()`에
    // 잡히지 않고 풀이 죽은 핸들을 계속 돌려준다. 45초 안에 응답이 없으면 연결을 닫는다.
    Arc::new(client::Config {
        keepalive_interval: Some(KEEPALIVE_INTERVAL),
        keepalive_max: KEEPALIVE_MAX,
        ..Default::default()
    })
}

async fn authenticate(
    session: &mut Handle<ClientHandler>,
    endpoint: &Endpoint<'_>,
    secret: Option<&str>,
) -> Result<(), ConnectError> {
    let authenticated = match endpoint.auth_type {
        AuthType::Password => session
            .authenticate_password(
                endpoint.username.to_owned(),
                secret
                    .context("SSH 비밀번호가 없습니다")
                    .map_err(ConnectError::Auth)?
                    .to_owned(),
            )
            .await?
            .success(),
        AuthType::Pem => {
            let key = load_secret_key(endpoint.pem_path, secret.filter(|value| !value.is_empty()))
                .with_context(|| format!("PEM 키를 읽지 못했습니다: {}", endpoint.pem_path))
                .map_err(ConnectError::Auth)?;
            let hash = session.best_supported_rsa_hash().await?.flatten();
            session
                .authenticate_publickey(
                    endpoint.username.to_owned(),
                    PrivateKeyWithHashAlg::new(Arc::new(key), hash),
                )
                .await?
                .success()
        }
    };
    if authenticated {
        Ok(())
    } else {
        Err(ConnectError::Auth(anyhow::anyhow!("SSH 인증에 실패했습니다")))
    }
}

/// 프로젝트의 Bastion 호스트에 연결하고 인증한다.
///
/// 연결할 때마다 저장소에서 프로젝트와 호스트 키 지문을 다시 읽는다.
/// 호출자가 들고 있는 오래된 스냅샷의 지문(None)을 믿으면, 첫 TOFU 이후의
/// 재연결에서도 모든 호스트 키를 수락하게 되기 때문이다.
/// 저장된 지문이 있으면 반드시 일치해야 하고, 절대 덮어쓰지 않는다.
/// 지문이 없을 때는 `policy`를 따른다. `AutoAccept`는 인증에 성공한 뒤에만 저장한다.
pub async fn connect_authenticated(
    store: &Arc<StdMutex<ConfigStore>>,
    project_id: &str,
    secret: Option<&str>,
    policy: HostKeyPolicy,
) -> Result<Handle<ClientHandler>, ConnectError> {
    let project = read_project(store, project_id)?;
    let bastion = &project.bastion;
    let target = SessionTarget::Bastion;

    let observed = Arc::new(StdMutex::new(None));
    let handler = ClientHandler {
        expected_fingerprint: bastion.host_key_fingerprint.clone(),
        policy,
        observed_fingerprint: Arc::clone(&observed),
    };
    let address = (bastion.host.as_str(), bastion.port);
    let connected =
        tokio::time::timeout(CONNECT_TIMEOUT, client::connect(client_config(), address, handler)).await;
    let mut session = match connected {
        Err(_) => {
            return Err(anyhow::anyhow!(
                "Bastion SSH 연결이 시간 초과되었습니다: {}:{}",
                address.0,
                address.1
            )
            .into())
        }
        Ok(Ok(session)) => session,
        Ok(Err(error)) => {
            return Err(rejection_or(
                error,
                &observed,
                bastion.host_key_fingerprint.as_deref(),
                policy,
                &target,
                format!("Bastion SSH 연결 실패: {}:{}", address.0, address.1),
            ))
        }
    };

    authenticate(
        &mut session,
        &Endpoint {
            username: &bastion.username,
            auth_type: bastion.auth_type,
            pem_path: &bastion.pem_path,
        },
        secret,
    )
    .await?;

    let fingerprint = observed_fingerprint(&observed)?;
    pin_fingerprint(store, project_id, &target, &project, fingerprint)?;
    Ok(session)
}

/// Bastion 연결 위에 `direct-tcpip` 채널을 열어, 포트포워딩 대상 서버에 SSH로 접속한다.
///
/// 터널이 켜져 있지 않아도 되고, 로컬 포트를 거치지 않는다. 대상 서버의 호스트 키는
/// Bastion이 위조할 수 없다(종단 간 암호화). 지문이 확인되지 않았으면 항상 거부한다.
pub async fn connect_via_bastion(
    bastion: &Handle<ClientHandler>,
    store: &Arc<StdMutex<ConfigStore>>,
    project_id: &str,
    tunnel_id: &str,
    secret: Option<&str>,
) -> Result<Handle<ClientHandler>, ConnectError> {
    let target = SessionTarget::Tunnel {
        tunnel_id: tunnel_id.to_owned(),
    };
    let project = read_project(store, project_id)?;
    let tunnel = project
        .tunnels
        .iter()
        .find(|tunnel| tunnel.id == tunnel_id)
        .context("터널을 찾을 수 없습니다")?;
    let ssh = tunnel
        .ssh
        .as_ref()
        .context("대상 서버 접속 정보가 없습니다")?;
    let label = format!("{}:{}", tunnel.remote_host, tunnel.remote_port);

    let observed = Arc::new(StdMutex::new(None));
    let handler = ClientHandler {
        expected_fingerprint: ssh.host_key_fingerprint.clone(),
        policy: HostKeyPolicy::RequireConfirm,
        observed_fingerprint: Arc::clone(&observed),
    };
    let channel = tokio::time::timeout(
        CONNECT_TIMEOUT,
        bastion.channel_open_direct_tcpip(
            tunnel.remote_host.clone(),
            tunnel.remote_port.into(),
            "127.0.0.1",
            0u32,
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("Bastion에서 {label}로 가는 연결이 시간 초과되었습니다"))?
    .with_context(|| format!("Bastion에서 {label}에 연결하지 못했습니다. 대상 주소와 포트를 확인하세요"))?;

    let connected = tokio::time::timeout(
        CONNECT_TIMEOUT,
        client::connect_stream(client_config(), channel.into_stream(), handler),
    )
    .await;
    let mut session = match connected {
        Err(_) => {
            return Err(anyhow::anyhow!(
                "{label}의 SSH 응답이 없습니다. 대상 포트가 SSH인지 확인하세요"
            )
            .into())
        }
        Ok(Ok(session)) => session,
        Ok(Err(error)) => {
            return Err(rejection_or(
                error,
                &observed,
                ssh.host_key_fingerprint.as_deref(),
                HostKeyPolicy::RequireConfirm,
                &target,
                format!("{label}에 SSH로 연결하지 못했습니다. 대상 포트가 SSH인지 확인하세요"),
            ))
        }
    };

    authenticate(
        &mut session,
        &Endpoint {
            username: &ssh.username,
            auth_type: ssh.auth_type,
            pem_path: &ssh.pem_path,
        },
        secret,
    )
    .await?;

    let fingerprint = observed_fingerprint(&observed)?;
    pin_fingerprint(store, project_id, &target, &project, fingerprint)?;
    Ok(session)
}

fn read_project(
    store: &Arc<StdMutex<ConfigStore>>,
    project_id: &str,
) -> Result<ProjectConfig, ConnectError> {
    Ok(store
        .lock()
        .map_err(|_| anyhow::anyhow!("설정 잠금이 손상되었습니다"))?
        .project(project_id)
        .context("프로젝트를 찾을 수 없습니다")?)
}

fn observed_fingerprint(observed: &Arc<StdMutex<Option<String>>>) -> Result<String, ConnectError> {
    Ok(observed
        .lock()
        .ok()
        .and_then(|value| value.clone())
        .context("서버 호스트 키를 확인하지 못했습니다")?)
}

/// 연결 실패를 호스트 키 문제로 분류하고, 아니면 `context`를 붙인 일반 오류로 만든다.
fn rejection_or(
    error: russh::Error,
    observed: &Arc<StdMutex<Option<String>>>,
    expected: Option<&str>,
    policy: HostKeyPolicy,
    target: &SessionTarget,
    context: String,
) -> ConnectError {
    let seen = observed.lock().ok().and_then(|value| value.clone());
    classify_rejection(expected, seen.as_deref(), policy, target)
        .unwrap_or_else(|| anyhow::Error::new(error).context(context).into())
}

fn stored_fingerprint(project: &ProjectConfig, target: &SessionTarget) -> Option<String> {
    match target {
        SessionTarget::Bastion => project.bastion.host_key_fingerprint.clone(),
        SessionTarget::Tunnel { tunnel_id } => project
            .tunnels
            .iter()
            .find(|tunnel| &tunnel.id == tunnel_id)?
            .ssh
            .as_ref()?
            .host_key_fingerprint
            .clone(),
    }
}

/// 연결하는 동안 접속 대상의 주소가 바뀌었는지. 바뀌었다면 관측한 지문은 이전 서버의 것이다.
fn address_changed(a: &ProjectConfig, b: &ProjectConfig, target: &SessionTarget) -> bool {
    match target {
        SessionTarget::Bastion => a.bastion.host != b.bastion.host || a.bastion.port != b.bastion.port,
        SessionTarget::Tunnel { tunnel_id } => {
            let find = |project: &ProjectConfig| {
                project
                    .tunnels
                    .iter()
                    .find(|tunnel| &tunnel.id == tunnel_id)
                    .map(|tunnel| (tunnel.remote_host.clone(), tunnel.remote_port))
            };
            find(a) != find(b)
        }
    }
}

/// 인증이 끝난 뒤, 저장소의 현재 상태와 관측한 지문을 대조하고 필요하면 저장한다.
fn pin_fingerprint(
    store: &Arc<StdMutex<ConfigStore>>,
    project_id: &str,
    target: &SessionTarget,
    connected: &ProjectConfig,
    fingerprint: String,
) -> Result<(), ConnectError> {
    let mut store = store
        .lock()
        .map_err(|_| anyhow::anyhow!("설정 잠금이 손상되었습니다"))?;
    let current = store
        .project(project_id)
        .context("연결하는 동안 프로젝트가 삭제되었습니다")?;
    if address_changed(connected, &current, target) {
        return Err(anyhow::anyhow!("연결하는 동안 접속 주소가 변경되었습니다").into());
    }
    match stored_fingerprint(&current, target) {
        Some(stored) if stored == fingerprint => Ok(()),
        // 동시에 다른 연결이 먼저 지문을 고정했고, 이 연결이 본 키는 그것과 다르다.
        Some(stored) => Err(ConnectError::HostKeyMismatch {
            expected: stored,
            got: fingerprint,
            target: target.clone(),
        }),
        None => {
            // RequireConfirm은 지문이 없으면 핸들러에서 이미 거부하므로 AutoAccept만 여기에 온다.
            store.trust_target_fingerprint(project_id, target, fingerprint)?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_fingerprint_must_match_under_any_policy() {
        for policy in [HostKeyPolicy::AutoAccept, HostKeyPolicy::RequireConfirm] {
            assert!(host_key_accepted(Some("SHA256:a"), "SHA256:a", policy));
            assert!(!host_key_accepted(Some("SHA256:a"), "SHA256:b", policy));
        }
    }

    #[test]
    fn unpinned_fingerprint_depends_on_policy() {
        assert!(host_key_accepted(None, "SHA256:a", HostKeyPolicy::AutoAccept));
        assert!(!host_key_accepted(None, "SHA256:a", HostKeyPolicy::RequireConfirm));
    }

    #[test]
    fn rejection_is_classified_from_observed_fingerprint() {
        let bastion = SessionTarget::Bastion;
        let mismatch =
            classify_rejection(Some("SHA256:a"), Some("SHA256:b"), HostKeyPolicy::AutoAccept, &bastion);
        assert!(matches!(mismatch, Some(ConnectError::HostKeyMismatch { .. })));

        let tunnel = SessionTarget::Tunnel { tunnel_id: "t1".into() };
        let unknown = classify_rejection(None, Some("SHA256:b"), HostKeyPolicy::RequireConfirm, &tunnel);
        match unknown {
            Some(ConnectError::HostKeyUnknown { target, .. }) => assert_eq!(target, tunnel),
            other => panic!("HostKeyUnknown을 기대했지만 {other:?}"),
        }

        // 수락된 키이거나 키를 보기도 전에 실패했다면 호스트 키 문제가 아니다.
        assert!(classify_rejection(None, Some("SHA256:b"), HostKeyPolicy::AutoAccept, &bastion).is_none());
        assert!(classify_rejection(Some("SHA256:a"), None, HostKeyPolicy::AutoAccept, &bastion).is_none());
    }

    #[test]
    fn session_target_uses_the_shape_the_frontend_sends() {
        let bastion: SessionTarget = serde_json::from_str(r#"{"type":"bastion"}"#).unwrap();
        assert_eq!(bastion, SessionTarget::Bastion);
        let tunnel: SessionTarget =
            serde_json::from_str(r#"{"type":"tunnel","tunnelId":"t1"}"#).unwrap();
        assert_eq!(tunnel, SessionTarget::Tunnel { tunnel_id: "t1".into() });
        assert_eq!(
            serde_json::to_string(&tunnel).unwrap(),
            r#"{"type":"tunnel","tunnelId":"t1"}"#
        );
    }
}
