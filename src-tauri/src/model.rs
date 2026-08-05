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
