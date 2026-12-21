//! Tauri commands for Astra degradation checks and 20-minute auto-check monitoring.

use crate::api::degradation::DegradationCheckResult;
use crate::degradation_monitor::{
    check_account_now, load_state, set_auto_check, DegradationMonitorState, STATE_CHANGED_EVENT,
};

/// Run the two-method Astra degradation check (0.2s silent WAV + safety-buffering headers/SSE).
/// When `account_id` is omitted, checks the currently active account.
#[tauri::command]
pub async fn check_account_degradation(
    app: tauri::AppHandle,
    account_id: Option<String>,
) -> Result<DegradationCheckResult, String> {
    let result = check_account_now(account_id.as_deref())
        .await
        .map_err(|e| e.to_string())?;

    #[cfg(desktop)]
    crate::degradation_monitor::handle_manual_result(&app, &result);
    #[cfg(not(desktop))]
    let _ = app;

    Ok(result)
}

/// Shared non-Tauri entry point used by web mode.
pub async fn check_account_degradation_web(
    account_id: Option<String>,
) -> Result<DegradationCheckResult, String> {
    check_account_now(account_id.as_deref())
        .await
        .map_err(|e| e.to_string())
}

/// Return current auto-check toggle, interval, and cached per-account check results.
#[tauri::command]
pub fn get_degradation_monitor_state() -> Result<DegradationMonitorState, String> {
    load_state().map_err(|e| e.to_string())
}

/// Enable or disable periodic degradation checks (default 20 minutes, active account only).
#[tauri::command]
pub fn set_degradation_auto_check(
    app: tauri::AppHandle,
    enabled: bool,
    interval_minutes: Option<u64>,
) -> Result<DegradationMonitorState, String> {
    let state = set_auto_check(enabled, interval_minutes).map_err(|e| e.to_string())?;

    #[cfg(desktop)]
    {
        use tauri::Emitter;
        let _ = app.emit(STATE_CHANGED_EVENT, state.clone());
    }
    #[cfg(not(desktop))]
    let _ = app;

    Ok(state)
}

/// Web-mode helper without an AppHandle.
pub fn set_degradation_auto_check_web(
    enabled: bool,
    interval_minutes: Option<u64>,
) -> Result<DegradationMonitorState, String> {
    set_auto_check(enabled, interval_minutes).map_err(|e| e.to_string())
}
