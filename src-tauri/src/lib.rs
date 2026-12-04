mod model;
mod ssh;
mod storage;
mod tunnel;

use std::{path::PathBuf, sync::{Arc, Mutex}};

use model::{AppConfig, ConfigEnvelope, ProjectConfig, ProjectInput, ProjectStatus};
use storage::ConfigStore;
use tauri::{AppHandle, Manager, State};
use tunnel::TunnelManager;

struct AppState {
    store: Arc<Mutex<ConfigStore>>,
    manager: Arc<TunnelManager>,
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
    }
    state
        .store
        .lock()
        .map_err(|_| state_error())?
        .import_from(PathBuf::from(path))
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
            import_config
        ])
        .run(tauri::generate_context!())
        .expect("error while running Tauri application");
}
