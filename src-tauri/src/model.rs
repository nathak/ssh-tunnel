use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    pub version: u32,
    pub projects: Vec<ProjectConfig>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: 1,
            projects: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectConfig {
    pub id: String,
    pub name: String,
    pub bastion: BastionConfig,
    pub tunnels: Vec<TunnelConfig>,
    pub auto_reconnect: bool,
    pub retry_interval_secs: u64,
    pub health_check_interval_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BastionConfig {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth_type: AuthType,
    #[serde(default)]
    pub pem_path: String,
    #[serde(default)]
    pub has_secret: bool,
    #[serde(default)]
    pub host_key_fingerprint: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum AuthType {
    Password,
    Pem,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelConfig {
    pub id: String,
    pub name: String,
    pub local_host: String,
    pub local_port: u16,
    pub remote_host: String,
    pub remote_port: u16,
    pub enabled: bool,
    /// 이 터널의 대상 서버에 터미널/SFTP로 접속할 때 쓰는 정보. 저장된 값만 신뢰하며
    /// `save_project`의 입력값은 무시하고 `save_tunnel_ssh`로만 바꾼다.
    #[serde(default)]
    pub ssh: Option<TargetSshConfig>,
}

/// 포트포워딩 대상 서버(Bastion 뒤)에 접속하기 위한 정보. 비밀번호와 키 암호는 키체인에 둔다.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TargetSshConfig {
    pub username: String,
    pub auth_type: AuthType,
    #[serde(default)]
    pub pem_path: String,
    #[serde(default)]
    pub has_secret: bool,
    #[serde(default)]
    pub host_key_fingerprint: Option<String>,
}

/// 터미널/SFTP가 접속하는 대상.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum SessionTarget {
    Bastion,
    #[serde(rename_all = "camelCase")]
    Tunnel { tunnel_id: String },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectInput {
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub bastion: BastionConfig,
    pub tunnels: Vec<TunnelConfig>,
    pub auto_reconnect: bool,
    pub retry_interval_secs: u64,
    pub health_check_interval_secs: u64,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub pem_passphrase: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigEnvelope {
    pub config: AppConfig,
    pub data_dir: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectStatus {
    pub project_id: String,
    pub state: ConnectionState,
    pub message: String,
    pub retry_count: u32,
    pub connected_since: Option<u64>,
}

impl ProjectStatus {
    pub fn stopped(project_id: impl Into<String>) -> Self {
        Self {
            project_id: project_id.into(),
            state: ConnectionState::Stopped,
            message: "연결 안 됨".into(),
            retry_count: 0,
            connected_since: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ConnectionState {
    Stopped,
    Connecting,
    Connected,
    Retrying,
    Error,
}

/// One listening local port of a running project, as shown in the port activity panel.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelStatsSnapshot {
    pub tunnel_id: String,
    pub name: String,
    pub local: String,
    pub remote: String,
    pub listening: bool,
    pub active: u32,
    pub total: u64,
    pub bytes_up: u64,
    pub bytes_down: u64,
    pub run_started_at: u64,
    pub sampled_at: u64,
    /// Whether the SSH session to the Bastion is up right now.
    pub session_up: bool,
    /// Millis of the last successful channel to the target (0 = never).
    pub last_ok_at: u64,
    /// Millis of the last failed attempt to reach the target (0 = never).
    pub last_error_at: u64,
    pub last_error: Option<String>,
}
