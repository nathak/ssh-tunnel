use std::{fs, path::PathBuf};

use anyhow::{Context, Result};
use keyring::Entry;
use tauri::{AppHandle, Manager};

use crate::model::{
    AppConfig, AuthType, ProjectConfig, ProjectInput, SessionTarget, TargetSshConfig, TunnelConfig,
};

const KEYRING_SERVICE: &str = "com.ssh-tunnel.desktop";

pub struct ConfigStore {
    data_dir: PathBuf,
    config: AppConfig,
}

impl ConfigStore {
    pub fn load(app: &AppHandle) -> Result<Self> {
        let data_dir = app
            .path()
            .app_data_dir()
            .context("운영체제의 앱 데이터 폴더를 확인하지 못했습니다")?
            .join("ssh-tunnel-data");
        fs::create_dir_all(&data_dir).with_context(|| {
            format!("설정 폴더를 만들 수 없습니다: {}", data_dir.display())
        })?;

        migrate_legacy_config(&data_dir)?;

        let config_path = data_dir.join("projects.json");
        let config = if config_path.exists() {
            let raw = fs::read_to_string(&config_path).context("설정 파일을 읽지 못했습니다")?;
            serde_json::from_str(&raw).context("설정 파일 형식이 올바르지 않습니다")?
        } else {
            AppConfig::default()
        };

        Ok(Self { data_dir, config })
    }

    /// 테스트에서 `AppHandle` 없이 임시 폴더로 저장소를 만든다.
    #[cfg(test)]
    pub fn in_dir(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            config: AppConfig::default(),
        }
    }

    pub fn data_dir_string(&self) -> String {
        self.data_dir.to_string_lossy().into_owned()
    }

    pub fn config(&self) -> AppConfig {
        self.config.clone()
    }

    pub fn project(&self, id: &str) -> Option<ProjectConfig> {
        self.config.projects.iter().find(|p| p.id == id).cloned()
    }

    pub fn save_project(&mut self, mut input: ProjectInput) -> Result<ProjectConfig> {
        validate_input(&input)?;
        if input.id.trim().is_empty() {
            input.id = uuid::Uuid::new_v4().to_string();
        }
        validate_ids(&input.id, input.tunnels.iter().map(|tunnel| tunnel.id.as_str()))?;
        let existing_tunnels: Vec<TunnelConfig> = self
            .config
            .projects
            .iter()
            .find(|project| project.id == input.id)
            .map(|project| project.tunnels.clone())
            .unwrap_or_default();
        for tunnel in &mut input.tunnels {
            if tunnel.id.trim().is_empty() {
                tunnel.id = uuid::Uuid::new_v4().to_string();
            }
            // 대상 서버 접속 정보는 입력값을 믿지 않고 저장된 값을 쓴다. 화면의 오래된 사본이
            // 고정된 지문이나 저장 여부를 덮어쓰지 못하게 하고, 변경은 save_tunnel_ssh로만 한다.
            tunnel.ssh = existing_tunnels
                .iter()
                .find(|stored| stored.id == tunnel.id)
                .and_then(|stored| {
                    let mut ssh = stored.ssh.clone()?;
                    // 대상 주소가 바뀌었다면 저장된 지문은 다른 서버의 것이다.
                    if stored.remote_host != tunnel.remote_host
                        || stored.remote_port != tunnel.remote_port
                    {
                        ssh.host_key_fingerprint = None;
                    }
                    Some(ssh)
                });
        }
        // 목록에서 빠진 터널의 키체인 비밀은 남기지 않는다.
        for stored in &existing_tunnels {
            if !input.tunnels.iter().any(|tunnel| tunnel.id == stored.id) {
                let owner = tunnel_secret_owner(&input.id, &stored.id);
                let _ = delete_secret(&owner, AuthType::Password);
                let _ = delete_secret(&owner, AuthType::Pem);
            }
        }

        let existing_bastion = self
            .config
            .projects
            .iter()
            .find(|project| project.id == input.id)
            .map(|project| project.bastion.clone());
        if let Some(existing) = &existing_bastion {
            if existing.auth_type != input.bastion.auth_type {
                let _ = delete_secret(&input.id, existing.auth_type);
            }
            if existing.host != input.bastion.host || existing.port != input.bastion.port {
                input.bastion.host_key_fingerprint = None;
            } else {
                // 프론트는 지문을 표시만 하고 되돌려 보낸다. 오래된 값(None)이 고정된 지문을
                // 지우지 않도록 저장된 값을 항상 우선한다. 변경은 trust/reset 명령으로만 한다.
                input.bastion.host_key_fingerprint = existing.host_key_fingerprint.clone();
            }
        }

        let secret = match input.bastion.auth_type {
            AuthType::Password => input.password.as_deref(),
            AuthType::Pem => input.pem_passphrase.as_deref(),
        };
        if let Some(value) = secret.filter(|value| !value.is_empty()) {
            set_secret(&input.id, input.bastion.auth_type, value)?;
            input.bastion.has_secret = true;
        } else if existing_bastion.is_some_and(|existing| {
            existing.auth_type == input.bastion.auth_type && existing.has_secret
        })
        {
            input.bastion.has_secret = true;
        }

        let project = ProjectConfig {
            id: input.id,
            name: input.name.trim().to_owned(),
            bastion: input.bastion,
            tunnels: input.tunnels,
            auto_reconnect: input.auto_reconnect,
            retry_interval_secs: input.retry_interval_secs,
            health_check_interval_secs: input.health_check_interval_secs,
        };

        if let Some(existing) = self
            .config
            .projects
            .iter_mut()
            .find(|item| item.id == project.id)
        {
            *existing = project.clone();
        } else {
            self.config.projects.push(project.clone());
        }
        self.persist()?;
        Ok(project)
    }

    pub fn delete_project(&mut self, id: &str) -> Result<()> {
        if let Some(project) = self.config.projects.iter().find(|project| project.id == id) {
            delete_tunnel_secrets(project);
        }
        self.config.projects.retain(|project| project.id != id);
        let _ = delete_secret(id, AuthType::Password);
        let _ = delete_secret(id, AuthType::Pem);
        self.persist()
    }

    /// 대상 서버 접속 정보를 저장한다. 같은 서버(사용자만 바뀐 경우 포함)면 지문은 유지한다.
    /// 비밀번호나 키 암호는 `save_secret`이 켜져 있을 때만 키체인에 저장한다.
    #[allow(clippy::too_many_arguments)]
    pub fn update_tunnel_ssh(
        &mut self,
        project_id: &str,
        tunnel_id: &str,
        username: String,
        auth_type: AuthType,
        pem_path: String,
        secret: Option<&str>,
        save_secret: bool,
    ) -> Result<ProjectConfig> {
        if username.trim().is_empty() {
            anyhow::bail!("사용자 ID를 입력하세요");
        }
        if auth_type == AuthType::Pem && pem_path.trim().is_empty() {
            anyhow::bail!("PEM 키 파일 경로를 입력하세요");
        }
        let owner = tunnel_secret_owner(project_id, tunnel_id);
        let project = self
            .config
            .projects
            .iter_mut()
            .find(|project| project.id == project_id)
            .context("프로젝트를 찾을 수 없습니다")?;
        let tunnel = project
            .tunnels
            .iter_mut()
            .find(|tunnel| tunnel.id == tunnel_id)
            .context("터널을 찾을 수 없습니다")?;
        let previous = tunnel.ssh.take();
        if let Some(previous) = &previous {
            if previous.auth_type != auth_type {
                let _ = delete_secret(&owner, previous.auth_type);
            }
        }
        let mut has_secret = previous
            .as_ref()
            .is_some_and(|previous| previous.auth_type == auth_type && previous.has_secret);
        match secret.filter(|value| !value.is_empty()) {
            Some(value) if save_secret => {
                set_secret(&owner, auth_type, value)?;
                has_secret = true;
            }
            // 저장하지 않기로 했다면 이전에 저장해 둔 비밀도 지운다.
            _ if !save_secret => {
                let _ = delete_secret(&owner, auth_type);
                has_secret = false;
            }
            _ => {}
        }
        tunnel.ssh = Some(TargetSshConfig {
            username: username.trim().to_owned(),
            auth_type,
            pem_path,
            has_secret,
            host_key_fingerprint: previous.and_then(|previous| previous.host_key_fingerprint),
        });
        let saved = project.clone();
        self.persist()?;
        Ok(saved)
    }

    /// 대상(Bastion 또는 터널)의 지문을 저장한다. 이미 있으면 덮어쓰지 않고 같은 값만 허용한다.
    pub fn trust_target_fingerprint(
        &mut self,
        project_id: &str,
        target: &SessionTarget,
        fingerprint: String,
    ) -> Result<()> {
        let project = self
            .config
            .projects
            .iter_mut()
            .find(|project| project.id == project_id)
            .context("프로젝트를 찾을 수 없습니다")?;
        let slot = match target {
            SessionTarget::Bastion => &mut project.bastion.host_key_fingerprint,
            SessionTarget::Tunnel { tunnel_id } => {
                &mut project
                    .tunnels
                    .iter_mut()
                    .find(|tunnel| &tunnel.id == tunnel_id)
                    .context("터널을 찾을 수 없습니다")?
                    .ssh
                    .as_mut()
                    .context("대상 서버 접속 정보가 없습니다")?
                    .host_key_fingerprint
            }
        };
        match slot {
            Some(stored) if *stored == fingerprint => return Ok(()),
            Some(_) => anyhow::bail!("이미 다른 호스트 키가 고정되어 있습니다. 먼저 초기화하세요"),
            None => *slot = Some(fingerprint),
        }
        self.persist()
    }

    pub fn clear_target_fingerprint(
        &mut self,
        project_id: &str,
        target: &SessionTarget,
    ) -> Result<()> {
        if let Some(project) = self
            .config
            .projects
            .iter_mut()
            .find(|project| project.id == project_id)
        {
            match target {
                SessionTarget::Bastion => project.bastion.host_key_fingerprint = None,
                SessionTarget::Tunnel { tunnel_id } => {
                    if let Some(ssh) = project
                        .tunnels
                        .iter_mut()
                        .find(|tunnel| &tunnel.id == tunnel_id)
                        .and_then(|tunnel| tunnel.ssh.as_mut())
                    {
                        ssh.host_key_fingerprint = None;
                    }
                }
            }
            self.persist()?;
        }
        Ok(())
    }

    pub fn export_to(&self, path: PathBuf) -> Result<()> {
        let raw = serde_json::to_string_pretty(&self.config)?;
        fs::write(&path, raw)
            .with_context(|| format!("내보내기 파일을 저장하지 못했습니다: {}", path.display()))
    }

    pub fn import_from(&mut self, path: PathBuf) -> Result<AppConfig> {
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("가져오기 파일을 읽지 못했습니다: {}", path.display()))?;
        let mut imported: AppConfig =
            serde_json::from_str(&raw).context("가져오기 파일 형식이 올바르지 않습니다")?;
        if imported.version != 1 {
            anyhow::bail!("지원하지 않는 설정 버전입니다: {}", imported.version);
        }
        // 기존 비밀을 지우기 전에 검증한다. ID는 키체인 이름에 들어가므로 형식이 틀린 파일은 거부한다.
        let mut seen = std::collections::HashSet::new();
        for project in &imported.projects {
            if !seen.insert(project.id.as_str()) {
                anyhow::bail!("가져오기 파일에 중복된 프로젝트 ID가 있습니다: {}", project.id);
            }
            validate_ids(&project.id, project.tunnels.iter().map(|tunnel| tunnel.id.as_str()))?;
        }
        for project in &self.config.projects {
            let _ = delete_secret(&project.id, AuthType::Password);
            let _ = delete_secret(&project.id, AuthType::Pem);
            delete_tunnel_secrets(project);
        }
        for project in &mut imported.projects {
            project.bastion.has_secret = false;
            for tunnel in &mut project.tunnels {
                if let Some(ssh) = tunnel.ssh.as_mut() {
                    ssh.has_secret = false;
                }
            }
        }
        self.config = imported;
        self.persist()?;
        Ok(self.config.clone())
    }

    fn persist(&self) -> Result<()> {
        let path = self.data_dir.join("projects.json");
        let raw = serde_json::to_string_pretty(&self.config)?;
        fs::write(&path, raw).context("설정 파일을 저장하지 못했습니다")
    }
}

fn migrate_legacy_config(data_dir: &std::path::Path) -> Result<()> {
    let target = data_dir.join("projects.json");
    if target.exists() {
        return Ok(());
    }

    let Some(legacy_dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|parent| parent.join("ssh-tunnel-data")))
    else {
        return Ok(());
    };
    let legacy = legacy_dir.join("projects.json");
    if legacy.exists() && legacy != target {
        fs::copy(&legacy, &target).with_context(|| {
            format!(
                "기존 설정을 앱 데이터 폴더로 옮기지 못했습니다: {} -> {}",
                legacy.display(),
                target.display()
            )
        })?;
    }
    Ok(())
}

pub fn get_secret(project_id: &str, auth_type: AuthType) -> Result<Option<String>> {
    let entry = match Entry::new(KEYRING_SERVICE, &secret_name(project_id, auth_type)) {
        Ok(entry) => entry,
        // 일부 Linux keyutils 환경에서는 항목을 만드는 단계에서 NoEntry가 나온다. 저장된 값이 없다는 뜻이다.
        Err(keyring::Error::NoEntry) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    match entry.get_password() {
        Ok(value) => Ok(Some(value)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub fn set_secret(project_id: &str, auth_type: AuthType, value: &str) -> Result<()> {
    Entry::new(KEYRING_SERVICE, &secret_name(project_id, auth_type))?
        .set_password(value)
        .context("Windows 자격 증명 관리자에 인증 정보를 저장하지 못했습니다")
}

pub fn delete_secret(project_id: &str, auth_type: AuthType) -> Result<()> {
    let entry = Entry::new(KEYRING_SERVICE, &secret_name(project_id, auth_type))?;
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// ID는 키체인 이름(`{프로젝트}:tunnel:{터널}`)에 들어가므로 구분자 `:`가 섞이지 않게 제한한다.
fn validate_id(id: &str) -> Result<()> {
    let valid = !id.is_empty()
        && id.len() <= 64
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if valid {
        Ok(())
    } else {
        anyhow::bail!("ID 형식이 올바르지 않습니다 (영문, 숫자, -, _ 최대 64자): {id}")
    }
}

/// 프로젝트 ID와 터널 ID를 검증한다. 비어 있는 터널 ID는 저장할 때 새로 만들므로 건너뛴다.
fn validate_ids<'a>(project_id: &str, tunnel_ids: impl Iterator<Item = &'a str>) -> Result<()> {
    validate_id(project_id)?;
    let mut seen = std::collections::HashSet::new();
    for id in tunnel_ids.filter(|id| !id.trim().is_empty()) {
        validate_id(id)?;
        if !seen.insert(id) {
            anyhow::bail!("터널 ID가 중복되었습니다: {id}");
        }
    }
    Ok(())
}

/// 터널 접속 비밀의 키체인 소유자 이름. `get_secret`/`set_secret`/`delete_secret`에 `project_id` 대신 넘긴다.
pub fn tunnel_secret_owner(project_id: &str, tunnel_id: &str) -> String {
    format!("{project_id}:tunnel:{tunnel_id}")
}

fn delete_tunnel_secrets(project: &ProjectConfig) {
    for tunnel in &project.tunnels {
        let owner = tunnel_secret_owner(&project.id, &tunnel.id);
        let _ = delete_secret(&owner, AuthType::Password);
        let _ = delete_secret(&owner, AuthType::Pem);
    }
}

fn secret_name(project_id: &str, auth_type: AuthType) -> String {
    let suffix = match auth_type {
        AuthType::Password => "password",
        AuthType::Pem => "pem-passphrase",
    };
    format!("{project_id}:{suffix}")
}

fn validate_input(input: &ProjectInput) -> Result<()> {
    if input.name.trim().is_empty() {
        anyhow::bail!("프로젝트 이름을 입력하세요");
    }
    if input.bastion.host.trim().is_empty() || input.bastion.username.trim().is_empty() {
        anyhow::bail!("Bastion 호스트와 사용자 ID를 입력하세요");
    }
    if input.bastion.auth_type == AuthType::Pem && input.bastion.pem_path.trim().is_empty() {
        anyhow::bail!("PEM 키 파일 경로를 입력하세요");
    }
    if input.tunnels.is_empty() {
        anyhow::bail!("터널을 하나 이상 추가하세요");
    }
    let mut bindings = std::collections::HashSet::new();
    for tunnel in &input.tunnels {
        if tunnel.name.trim().is_empty() || tunnel.remote_host.trim().is_empty() {
            anyhow::bail!("모든 터널의 이름과 대상 호스트를 입력하세요");
        }
        if tunnel.enabled && !bindings.insert((&tunnel.local_host, tunnel.local_port)) {
            anyhow::bail!("같은 로컬 주소와 포트를 중복 사용할 수 없습니다");
        }
    }
    Ok(())
}

#[cfg(test)]
mod id_tests {
    use super::*;

    #[test]
    fn ids_cannot_contain_keyring_separators() {
        assert!(validate_id("3f2c9a52-1b7e-4c0e-9a55-0d6f1c2b7a10").is_ok());
        assert!(validate_id("a:b").is_err());
        assert!(validate_id("").is_err());
        assert!(validate_id(&"x".repeat(65)).is_err());
        assert!(validate_ids("p", ["t1", "t1"].into_iter()).is_err());
        assert!(validate_ids("p", ["", ""].into_iter()).is_ok());
    }
}
