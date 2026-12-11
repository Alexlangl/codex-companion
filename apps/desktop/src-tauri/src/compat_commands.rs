use crate::daemon;
use codex_companion_core::{
    default_codex_dir, runtime_preferences::RuntimePreferences, CodexSettingsDocument,
};
use codex_companion_daemon::{codex_tools, ProxyExitProbe, SshSyncPreview};
use std::path::PathBuf;

#[tauri::command]
pub async fn get_codex_settings() -> Result<codex_companion_state::CodexSettingsSnapshot, String> {
    tauri::async_runtime::spawn_blocking(|| {
        let daemon = daemon()?;
        codex_companion_state::codex_settings_snapshot(
            daemon.store(),
            &default_codex_dir().map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
pub async fn save_codex_settings(
    expected_revision: u64,
    settings: CodexSettingsDocument,
) -> Result<CodexSettingsDocument, String> {
    tauri::async_runtime::spawn_blocking(move || {
        codex_companion_state::save_codex_settings(daemon()?.store(), expected_revision, settings)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
pub async fn apply_codex_settings(
) -> Result<codex_companion_state::CodexSettingsApplyReport, String> {
    tauri::async_runtime::spawn_blocking(|| {
        let daemon = daemon()?;
        let config = daemon.store().load().map_err(|e| e.to_string())?;
        codex_companion_state::apply_codex_settings(
            daemon.store(),
            &default_codex_dir().map_err(|e| e.to_string())?,
            config.app.last_codex_target_provider_id.as_deref(),
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
pub async fn codex_tools_snapshot(codex_dir: String) -> Result<codex_tools::ToolsSnapshot, String> {
    codex_tools::snapshot(daemon()?.store(), codex_dir.into())
        .await
        .map_err(|e| e.to_string())
}
#[tauri::command]
pub async fn codex_tools_start(
    request: codex_tools::ToolRequest,
) -> Result<codex_tools::ToolTask, String> {
    codex_tools::start(daemon()?.store(), request)
        .await
        .map_err(|e| e.to_string())
}
#[tauri::command]
pub fn codex_tools_task(task_id: String) -> Result<codex_tools::ToolTask, String> {
    codex_tools::task(&task_id).map_err(|e| e.to_string())
}
#[tauri::command]
pub fn codex_tools_cancel(task_id: String) -> Result<codex_tools::ToolTask, String> {
    codex_tools::cancel(&task_id).map_err(|e| e.to_string())
}
#[tauri::command]
pub fn runtime_preferences() -> Result<RuntimePreferences, String> {
    daemon()?.runtime_preferences().map_err(|e| e.to_string())
}
#[tauri::command]
pub fn save_runtime_preferences(
    preferences: RuntimePreferences,
) -> Result<RuntimePreferences, String> {
    daemon()?
        .save_runtime_preferences(preferences)
        .map_err(|e| e.to_string())
}
#[tauri::command]
pub async fn probe_account_proxy(provider_id: String) -> Result<ProxyExitProbe, String> {
    daemon()?
        .probe_account_proxy(&provider_id)
        .await
        .map_err(|e| e.to_string())
}
#[tauri::command]
pub async fn check_ssh_target(target_id: String) -> Result<serde_json::Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        daemon()?
            .check_ssh_target(&target_id)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
pub async fn preview_ssh_sync(
    target_id: String,
    provider_id: String,
) -> Result<SshSyncPreview, String> {
    tauri::async_runtime::spawn_blocking(move || {
        daemon()?
            .preview_ssh_sync(&target_id, &provider_id)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
pub async fn apply_ssh_sync(preview_id: String) -> Result<serde_json::Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        daemon()?
            .apply_ssh_sync(&preview_id)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
pub async fn rollback_ssh_sync(
    target_id: String,
    operation_id: String,
) -> Result<serde_json::Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        daemon()?
            .rollback_ssh_sync(&target_id, &operation_id)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
pub async fn ssh_sync_history() -> Result<Vec<codex_companion_daemon::SshSyncHistory>, String> {
    tauri::async_runtime::spawn_blocking(|| daemon()?.ssh_sync_history().map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())?
}
#[tauri::command]
pub async fn get_quota_history(
    provider_id: Option<String>,
    from: Option<String>,
    to: Option<String>,
) -> Result<Vec<codex_companion_core::quota_observation::QuotaHistoryPoint>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        codex_companion_core::quota_observation::history(
            daemon()?.store(),
            provider_id.as_deref(),
            from.as_deref(),
            to.as_deref(),
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
pub async fn get_session_content(
    codex_dir: String,
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
    request_id: String,
) -> Result<codex_companion_state::session_content::SessionContentPage, String> {
    tauri::async_runtime::spawn_blocking(move || {
        codex_companion_state::session_content::content(
            &PathBuf::from(codex_dir),
            &PathBuf::from(path),
            offset.unwrap_or(0),
            limit.unwrap_or(100),
            &request_id,
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
pub fn cancel_session_search(request_id: String) -> Result<(), String> {
    codex_companion_state::session_content::cancel_search(&request_id).map_err(|e| e.to_string())
}
