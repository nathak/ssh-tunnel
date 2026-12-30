#[cfg(test)]
mod e2e_test;
mod model;
mod remote_ops;
mod sftp;
mod ssh;
mod storage;
mod terminal;
mod tree;
mod tunnel;

use std::{path::PathBuf, sync::{Arc, Mutex}};

use model::{
    AppConfig, AuthType, ConfigEnvelope, ProjectConfig, ProjectInput, ProjectStatus, SessionTarget,
};
use storage::ConfigStore;
use tauri::{ipc::Channel, AppHandle, Manager, State};
use sftp::{RemoteEntry, SftpManager, SftpOpened, TransferEvent};
use ssh::{connect::ConnectErrorPayload, pool::SessionPool};
use terminal::{TerminalEvent, TerminalManager};
use tunnel::TunnelManager;

struct AppState {
    store: Arc<Mutex<ConfigStore>>,
    manager: Arc<TunnelManager>,
    pool: Arc<SessionPool>,
    terminals: Arc<TerminalManager>,
    sftp: Arc<SftpManager>,
}

fn state_error() -> String {
    "설정 저장소 잠금이 손상되었습니다".into()
}

#[tauri::command]
fn load_config(state: State<'_, AppState>) -> Result<ConfigEnvelope, String> {
    let store = state.store.lock().map_err(|_| state_error())?;
    Ok(ConfigEnvelope {
        config: store.config(),
        data_dir: store.data_dir_string(),
    })
}

#[tauri::command]
async fn save_project(
    state: State<'_, AppState>,
    project: ProjectInput,
) -> Result<ProjectConfig, String> {
    let before = if project.id.trim().is_empty() {
        None
    } else {
        state
            .store
            .lock()
            .map_err(|_| state_error())?
            .project(&project.id)
    };
    let new_secret = project.password.as_deref().is_some_and(|value| !value.is_empty())
        || project.pem_passphrase.as_deref().is_some_and(|value| !value.is_empty());
    let saved = state
        .store
        .lock()
        .map_err(|_| state_error())?
        .save_project(project)
        .map_err(|error| error.to_string())?;
    // 접속 대상이나 인증 정보가 바뀌었다면 풀에 남은 연결은 이전 설정의 것이다.
    // 그대로 두면 화면의 설정과 실제로 접속한 서버가 달라진다.
    if let Some(before) = before {
        let (old, new) = (&before.bastion, &saved.bastion);
        let changed = old.host != new.host
            || old.port != new.port
            || old.username != new.username
            || old.auth_type != new.auth_type
            || old.pem_path != new.pem_path
            || new_secret;
        if changed {
            state.pool.close_project(&saved.id).await;
        } else {
            // 대상 주소가 바뀌었거나 삭제된 터널의 연결은 이전 서버의 것이다.
            for old in &before.tunnels {
                let gone = saved.tunnels.iter().find(|new| new.id == old.id).is_none_or(|new| {
                    new.remote_host != old.remote_host || new.remote_port != old.remote_port
                });
                if gone {
                    let target = SessionTarget::Tunnel { tunnel_id: old.id.clone() };
                    state.pool.close_target(&saved.id, &target).await;
                }
            }
        }
    }
    Ok(saved)
}

/// 포트포워딩 대상 서버의 접속 정보를 저장한다. 접속 대상이나 인증이 바뀌면 열려 있는 연결을 끊는다.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn save_tunnel_ssh(
    state: State<'_, AppState>,
    project_id: String,
    tunnel_id: String,
    username: String,
    auth_type: AuthType,
    pem_path: String,
    secret: Option<String>,
    save_secret: bool,
) -> Result<ProjectConfig, String> {
    let saved = state
        .store
        .lock()
        .map_err(|_| state_error())?
        .update_tunnel_ssh(
            &project_id,
            &tunnel_id,
            username,
            auth_type,
            pem_path,
            secret.as_deref(),
            save_secret,
        )
        .map_err(|error| error.to_string())?;
    // 이 대상의 열린 세션만 끊는다. Bastion과 다른 대상의 터미널은 유지된다.
    state
        .pool
        .close_target(&project_id, &SessionTarget::Tunnel { tunnel_id })
        .await;
    Ok(saved)
}

#[tauri::command]
async fn delete_project(
    app: AppHandle,
    state: State<'_, AppState>,
    project_id: String,
) -> Result<(), String> {
    state.manager.stop(&app, &project_id).await;
    state.pool.close_project(&project_id).await;
    state
        .store
        .lock()
        .map_err(|_| state_error())?
        .delete_project(&project_id)
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn start_project(
    app: AppHandle,
    state: State<'_, AppState>,
    project_id: String,
) -> Result<(), String> {
    let project = state
        .store
        .lock()
        .map_err(|_| state_error())?
        .project(&project_id)
        .ok_or_else(|| "프로젝트를 찾을 수 없습니다".to_string())?;
    state
        .manager
        .start(app, Arc::clone(&state.store), project)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn stop_project(
    app: AppHandle,
    state: State<'_, AppState>,
    project_id: String,
) -> Result<(), String> {
    state.manager.stop(&app, &project_id).await;
    Ok(())
}

#[tauri::command]
fn tunnel_stats(state: State<'_, AppState>, project_id: String) -> Vec<model::TunnelStatsSnapshot> {
    state.manager.stats(&project_id)
}

#[tauri::command]
async fn probe_tunnels(
    state: State<'_, AppState>,
    project_id: String,
) -> Result<Vec<model::TunnelStatsSnapshot>, String> {
    state.manager.probe(&project_id).await
}

#[tauri::command]
async fn get_statuses(state: State<'_, AppState>) -> Result<Vec<ProjectStatus>, String> {
    let ids = state
        .store
        .lock()
        .map_err(|_| state_error())?
        .config()
        .projects
        .into_iter()
        .map(|project| project.id)
        .collect::<Vec<_>>();
    Ok(state.manager.statuses(&ids).await)
}

#[tauri::command]
fn export_config(state: State<'_, AppState>, path: String) -> Result<(), String> {
    state
        .store
        .lock()
        .map_err(|_| state_error())?
        .export_to(PathBuf::from(path))
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn import_config(
    app: AppHandle,
    state: State<'_, AppState>,
    path: String,
) -> Result<AppConfig, String> {
    let project_ids = state
        .store
        .lock()
        .map_err(|_| state_error())?
        .config()
        .projects
        .into_iter()
        .map(|project| project.id)
        .collect::<Vec<_>>();
    for project_id in project_ids {
        state.manager.stop(&app, &project_id).await;
        state.pool.close_project(&project_id).await;
    }
    state
        .store
        .lock()
        .map_err(|_| state_error())?
        .import_from(PathBuf::from(path))
        .map_err(|error| error.to_string())
}

/// 사용자가 화면에서 확인한 지문을 저장한다. 이미 다른 지문이 고정돼 있으면 거부하며,
/// 바꾸려면 먼저 `reset_host_key`로 초기화해야 한다.
#[tauri::command]
fn trust_host_key(
    state: State<'_, AppState>,
    project_id: String,
    fingerprint: String,
    target: Option<SessionTarget>,
) -> Result<(), String> {
    if !fingerprint.starts_with("SHA256:") {
        return Err("지문 형식이 올바르지 않습니다".into());
    }
    state
        .store
        .lock()
        .map_err(|_| state_error())?
        .trust_target_fingerprint(&project_id, &target.unwrap_or(SessionTarget::Bastion), fingerprint)
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn reset_host_key(
    app: AppHandle,
    state: State<'_, AppState>,
    project_id: String,
    target: Option<SessionTarget>,
) -> Result<(), String> {
    let target = target.unwrap_or(SessionTarget::Bastion);
    // 고정 해제 후 실행 중인 터널이 자동으로 새 지문을 받아들이지 않도록 먼저 멈춘다.
    // 대상 서버 지문만 초기화할 때는 Bastion과 포트포워딩에 영향이 없으므로 그 연결만 끊는다.
    if matches!(target, SessionTarget::Tunnel { .. }) {
        state.pool.close_target(&project_id, &target).await;
    } else {
        state.manager.stop(&app, &project_id).await;
        state.pool.close_project(&project_id).await;
    }
    state
        .store
        .lock()
        .map_err(|_| state_error())?
        .clear_target_fingerprint(&project_id, &target)
        .map_err(|error| error.to_string())
}

fn other_error(error: impl std::fmt::Display) -> ConnectErrorPayload {
    ConnectErrorPayload::Other {
        message: format!("{error:#}"),
    }
}

/// 프로젝트 Bastion에 셸을 연다. 호스트 키가 확인되지 않았으면 `hostKeyUnknown` 오류가 나며,
/// 사용자가 지문을 확인해 `trust_host_key`를 호출한 뒤 다시 호출하면 된다.
#[tauri::command]
async fn terminal_open(
    state: State<'_, AppState>,
    project_id: String,
    cols: u32,
    rows: u32,
    on_event: Channel<TerminalEvent>,
    target: Option<SessionTarget>,
    secret: Option<String>,
) -> Result<String, ConnectErrorPayload> {
    let handle = state
        .pool
        .acquire_target(
            &state.store,
            &project_id,
            &target.unwrap_or(SessionTarget::Bastion),
            secret.as_deref(),
        )
        .await
        .map_err(ConnectErrorPayload::from)?;
    state
        .terminals
        .open(handle, cols, rows, on_event)
        .await
        .map_err(other_error)
}

#[tauri::command]
async fn terminal_write(
    state: State<'_, AppState>,
    session_id: String,
    data: String,
) -> Result<(), String> {
    state
        .terminals
        .write(&session_id, data.into_bytes())
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn terminal_resize(
    state: State<'_, AppState>,
    session_id: String,
    cols: u32,
    rows: u32,
) -> Result<(), String> {
    state
        .terminals
        .resize(&session_id, cols, rows)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn terminal_close(state: State<'_, AppState>, session_id: String) -> Result<(), String> {
    state.terminals.close(&session_id).await;
    Ok(())
}

/// 프로젝트 Bastion에 SFTP 세션을 연다. 호스트 키 처리는 `terminal_open`과 같다.
#[tauri::command]
async fn sftp_open(
    state: State<'_, AppState>,
    project_id: String,
    target: Option<SessionTarget>,
    secret: Option<String>,
) -> Result<SftpOpened, ConnectErrorPayload> {
    let handle = state
        .pool
        .acquire_target(
            &state.store,
            &project_id,
            &target.unwrap_or(SessionTarget::Bastion),
            secret.as_deref(),
        )
        .await
        .map_err(ConnectErrorPayload::from)?;
    state.sftp.open(handle).await.map_err(other_error)
}

#[tauri::command]
async fn sftp_list(
    state: State<'_, AppState>,
    session_id: String,
    path: String,
) -> Result<Vec<RemoteEntry>, String> {
    state
        .sftp
        .list(&session_id, &path)
        .await
        .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
async fn sftp_mkdir(
    state: State<'_, AppState>,
    session_id: String,
    path: String,
) -> Result<(), String> {
    state
        .sftp
        .mkdir(&session_id, &path)
        .await
        .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
async fn sftp_rename(
    state: State<'_, AppState>,
    session_id: String,
    from: String,
    to: String,
    overwrite: bool,
) -> Result<(), String> {
    state
        .sftp
        .rename(&session_id, &from, &to, overwrite)
        .await
        .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
async fn sftp_copy(
    state: State<'_, AppState>,
    session_id: String,
    from: String,
    to: String,
    overwrite: bool,
    on_event: Channel<TransferEvent>,
) -> Result<String, String> {
    state
        .sftp
        .copy(&session_id, from, to, overwrite, on_event)
        .await
        .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
async fn sftp_stat(state: State<'_, AppState>, session_id: String, path: String) -> Result<remote_ops::RemoteStat, String> {
    state.sftp.stat(&session_id, &path).await.map_err(|error| format!("{error:#}"))
}

#[tauri::command]
async fn sftp_delete_scan(state: State<'_, AppState>, session_id: String, paths: Vec<String>) -> Result<remote_ops::DeleteSummary, String> {
    state.sftp.delete_scan(&session_id, paths).await.map_err(|error| format!("{error:#}"))
}

#[tauri::command]
async fn sftp_delete(state: State<'_, AppState>, session_id: String, paths: Vec<String>, expected: u64, on_event: Channel<TransferEvent>) -> Result<String, String> {
    state.sftp.delete(&session_id, paths, expected, on_event).await.map_err(|error| format!("{error:#}"))
}

#[tauri::command]
async fn sftp_chmod(state: State<'_, AppState>, session_id: String, path: String, mode: u32, recursive: bool, on_event: Channel<TransferEvent>) -> Result<String, String> {
    state.sftp.chmod(&session_id, path, mode, recursive, on_event).await.map_err(|error| format!("{error:#}"))
}

#[tauri::command]
async fn sftp_read_text(state: State<'_, AppState>, session_id: String, path: String) -> Result<remote_ops::TextFile, String> {
    state.sftp.read_text(&session_id, &path).await.map_err(|error| format!("{error:#}"))
}

#[tauri::command]
async fn sftp_write_text(state: State<'_, AppState>, session_id: String, path: String, text: String, eol: remote_ops::Eol, expected: remote_ops::Stamp, force: bool) -> Result<remote_ops::SaveResult, String> {
    state.sftp.write_text(&session_id, &path, &text, eol, expected, force).await.map_err(|error| format!("{error:#}"))
}

#[tauri::command]
async fn sftp_download(
    state: State<'_, AppState>,
    session_id: String,
    remote_path: String,
    local_path: String,
    overwrite: bool,
    on_event: Channel<TransferEvent>,
) -> Result<String, String> {
    state
        .sftp
        .download(&session_id, remote_path, local_path, overwrite, on_event)
        .await
        .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
async fn sftp_upload(
    state: State<'_, AppState>,
    session_id: String,
    local_path: String,
    remote_path: String,
    overwrite: bool,
    merge: Option<Vec<String>>,
    on_event: Channel<TransferEvent>,
) -> Result<String, String> {
    state
        .sftp
        .upload(&session_id, local_path, remote_path, overwrite, merge, on_event)
        .await
        .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
async fn sftp_upload_check(
    state: State<'_, AppState>,
    session_id: String,
    local_path: String,
    remote_path: String,
) -> Result<tree::UploadCheck, String> {
    state
        .sftp
        .upload_check(&session_id, local_path, remote_path)
        .await
        .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
async fn sftp_cancel(state: State<'_, AppState>, transfer_id: String) -> Result<(), String> {
    state.sftp.cancel(&transfer_id).await;
    Ok(())
}

#[tauri::command]
async fn sftp_close(state: State<'_, AppState>, session_id: String) -> Result<(), String> {
    state.sftp.close(&session_id).await;
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let store = ConfigStore::load(app.handle())
                .map_err(|error| std::io::Error::other(error.to_string()))?;
            app.manage(AppState {
                store: Arc::new(Mutex::new(store)),
                manager: Arc::new(TunnelManager::new()),
                pool: Arc::new(SessionPool::new()),
                terminals: Arc::new(TerminalManager::new()),
                sftp: Arc::new(SftpManager::new()),
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            tunnel_stats,
            probe_tunnels,
            load_config,
            save_project,
            delete_project,
            start_project,
            stop_project,
            get_statuses,
            export_config,
            import_config,
            save_tunnel_ssh,
            trust_host_key,
            reset_host_key,
            terminal_open,
            terminal_write,
            terminal_resize,
            terminal_close,
            sftp_open,
            sftp_list,
            sftp_mkdir,
            sftp_rename,
            sftp_copy,
            sftp_stat,
            sftp_delete_scan,
            sftp_delete,
            sftp_chmod,
            sftp_read_text,
            sftp_write_text,
            sftp_download,
            sftp_upload,
            sftp_upload_check,
            sftp_cancel,
            sftp_close
        ])
        .build(tauri::generate_context!())
        .expect("error while building Tauri application")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                if let Some(state) = app.try_state::<AppState>() {
                    let pool = Arc::clone(&state.pool);
                    tauri::async_runtime::block_on(async move {
                        // 응답 없는 서버 때문에 앱 종료가 멈추지 않도록 시간을 제한한다.
                        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), pool.close_all()).await;
                    });
                }
            }
        });
}
