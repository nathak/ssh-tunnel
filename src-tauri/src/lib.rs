mod model;
mod ssh;
mod storage;
mod tunnel;

use std::{path::PathBuf, sync::{Arc, Mutex}};

use model::{AppConfig, ConfigEnvelope, ProjectConfig, ProjectInput, ProjectStatus};
use storage::ConfigStore;
use tauri::{AppHandle, Manager, State};
use ssh::pool::SessionPool;
use tunnel::TunnelManager;

struct AppState {
    store: Arc<Mutex<ConfigStore>>,
    manager: Arc<TunnelManager>,
    pool: Arc<SessionPool>,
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
fn save_project(
    state: State<'_, AppState>,
    project: ProjectInput,
) -> Result<ProjectConfig, String> {
    state
        .store
        .lock()
        .map_err(|_| state_error())?
        .save_project(project)
        .map_err(|error| error.to_string())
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
) -> Result<(), String> {
    if !fingerprint.starts_with("SHA256:") {
        return Err("지문 형식이 올바르지 않습니다".into());
    }
    let mut store = state.store.lock().map_err(|_| state_error())?;
    let project = store
        .project(&project_id)
        .ok_or_else(|| "프로젝트를 찾을 수 없습니다".to_string())?;
    match project.bastion.host_key_fingerprint {
        Some(stored) if stored == fingerprint => Ok(()),
        Some(_) => Err("이미 다른 호스트 키가 고정되어 있습니다. 먼저 초기화하세요".into()),
        None => store
            .update_fingerprint(&project_id, fingerprint)
            .map_err(|error| error.to_string()),
    }
}

#[tauri::command]
async fn reset_host_key(
    app: AppHandle,
    state: State<'_, AppState>,
    project_id: String,
) -> Result<(), String> {
    // 고정 해제 후 실행 중인 터널이 자동으로 새 지문을 받아들이지 않도록 먼저 멈춘다.
    state.manager.stop(&app, &project_id).await;
    state.pool.close_project(&project_id).await;
    state
        .store
        .lock()
        .map_err(|_| state_error())?
        .clear_fingerprint(&project_id)
        .map_err(|error| error.to_string())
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
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            load_config,
            save_project,
            delete_project,
            start_project,
            stop_project,
            get_statuses,
            export_config,
            import_config,
            trust_host_key,
            reset_host_key
        ])
        .build(tauri::generate_context!())
        .expect("error while building Tauri application")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                if let Some(state) = app.try_state::<AppState>() {
                    let pool = Arc::clone(&state.pool);
                    tauri::async_runtime::block_on(async move { pool.close_all().await });
                }
            }
        });
}
