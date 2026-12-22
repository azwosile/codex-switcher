//! Persistent state and 20-minute native scheduler for Astra degradation checks.
//!
//! Mirrors `auto_warmup.rs` so scheduled checks keep running even when the
//! desktop window is minimized or hidden to the system tray.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Condvar, LazyLock, Mutex};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::api::degradation::{
    probe_account_degradation, DegradationCheckResult, DegradationStatus,
};
use crate::auth::{get_config_dir, load_accounts};

pub const DEFAULT_INTERVAL_MINUTES: u64 = 20;
pub const MIN_INTERVAL_MINUTES: u64 = 5;
pub const MAX_INTERVAL_MINUTES: u64 = 240;
const ERROR_RETRY_MINUTES: i64 = 5;

pub const CHECK_STARTED_EVENT: &str = "degradation-check-started";
pub const CHECK_FINISHED_EVENT: &str = "degradation-check-finished";
pub const ALERT_EVENT: &str = "degradation-alert";
pub const STATE_CHANGED_EVENT: &str = "degradation-state-changed";

/// Serializes read-modify-write cycles on `~/.codex-switcher/degradation-monitor.json`.
static STATE_LOCK: Mutex<()> = Mutex::new(());

/// Prevents duplicate concurrent probes for the same account.
static IN_FLIGHT: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// Signals the desktop scheduler thread to wake up early when config changes.
static SCHEDULER_WAKE: LazyLock<(Mutex<u64>, Condvar)> =
    LazyLock::new(|| (Mutex::new(0), Condvar::new()));

fn default_interval_minutes() -> u64 {
    DEFAULT_INTERVAL_MINUTES
}

pub fn clamp_interval_minutes(minutes: u64) -> u64 {
    minutes.clamp(MIN_INTERVAL_MINUTES, MAX_INTERVAL_MINUTES)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DegradationMonitorState {
    pub auto_check_enabled: bool,
    #[serde(default = "default_interval_minutes")]
    pub interval_minutes: u64,
    pub results: HashMap<String, DegradationCheckResult>,
}

impl Default for DegradationMonitorState {
    fn default() -> Self {
        Self {
            auto_check_enabled: false,
            interval_minutes: DEFAULT_INTERVAL_MINUTES,
            results: HashMap::new(),
        }
    }
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub fn should_run_auto_check(
    state: &DegradationMonitorState,
    active_account_id: &str,
    now_ms: i64,
) -> bool {
    if !state.auto_check_enabled {
        return false;
    }

    let Some(previous) = state.results.get(active_account_id) else {
        return true;
    };

    let elapsed_ms = now_ms.saturating_sub(previous.checked_at_ms);
    let interval_ms = clamp_interval_minutes(state.interval_minutes) as i64 * 60 * 1000;
    let required_ms = if previous.status == DegradationStatus::Error {
        interval_ms.min(ERROR_RETRY_MINUTES * 60 * 1000)
    } else {
        interval_ms
    };

    elapsed_ms >= required_ms
}

fn state_file() -> Result<PathBuf> {
    Ok(get_config_dir()?.join("degradation-monitor.json"))
}

fn read_state() -> Result<DegradationMonitorState> {
    let path = state_file()?;
    if !path.exists() {
        return Ok(DegradationMonitorState::default());
    }
    let content = fs::read(&path).with_context(|| format!("Failed to read {}", path.display()))?;
    match serde_json::from_slice::<DegradationMonitorState>(&content) {
        Ok(mut state) => {
            state.interval_minutes = clamp_interval_minutes(state.interval_minutes);
            Ok(state)
        }
        Err(error) => {
            let backup = path.with_extension("json.corrupt");
            eprintln!(
                "[DegradationMonitor] {} is unreadable ({error}); moved to {} and reset",
                path.display(),
                backup.display()
            );
            let _ = fs::rename(&path, &backup);
            Ok(DegradationMonitorState::default())
        }
    }
}

fn write_state(state: &DegradationMonitorState) -> Result<()> {
    let path = state_file()?;
    let parent = path
        .parent()
        .context("Degradation state path has no parent directory")?;
    fs::create_dir_all(parent).with_context(|| format!("Failed to create {}", parent.display()))?;
    let content =
        serde_json::to_vec_pretty(state).context("Failed to serialize degradation monitor state")?;

    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let result = (|| -> Result<()> {
        let mut file = fs::File::create(&tmp)
            .with_context(|| format!("Failed to create {}", tmp.display()))?;
        file.write_all(&content)
            .and_then(|()| file.sync_all())
            .with_context(|| format!("Failed to write {}", tmp.display()))?;
        fs::rename(&tmp, &path).with_context(|| format!("Failed to replace {}", path.display()))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn update_state<T>(change: impl FnOnce(&mut DegradationMonitorState) -> T) -> Result<T> {
    let _guard = STATE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut state = read_state()?;
    let result = change(&mut state);
    write_state(&state)?;
    Ok(result)
}

pub fn load_state() -> Result<DegradationMonitorState> {
    let _guard = STATE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    read_state()
}

pub fn set_auto_check(
    enabled: bool,
    interval_minutes: Option<u64>,
) -> Result<DegradationMonitorState> {
    let updated = update_state(|state| {
        state.auto_check_enabled = enabled;
        if let Some(mins) = interval_minutes {
            state.interval_minutes = clamp_interval_minutes(mins);
        }
        state.clone()
    })?;
    notify_scheduler();
    Ok(updated)
}

pub fn record_result(result: &DegradationCheckResult) -> Result<()> {
    update_state(|state| {
        state
            .results
            .insert(result.account_id.clone(), result.clone());
    })
}

pub fn notify_scheduler() {
    let (lock, cvar) = &*SCHEDULER_WAKE;
    if let Ok(mut generation) = lock.lock() {
        *generation = generation.wrapping_add(1);
        cvar.notify_all();
    }
}

struct InFlightGuard {
    account_id: String,
}

impl InFlightGuard {
    fn acquire(account_id: &str) -> Option<Self> {
        let mut set = IN_FLIGHT
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if set.insert(account_id.to_string()) {
            Some(Self {
                account_id: account_id.to_string(),
            })
        } else {
            None
        }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut set = IN_FLIGHT
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        set.remove(&self.account_id);
    }
}

/// Resolve the currently active account and run the safe official-CLI degradation check.
/// Non-active accounts are intentionally rejected so Switcher never sends third-party HTTP probes.
pub async fn check_account_now(account_id: Option<&str>) -> Result<DegradationCheckResult> {
    let store = load_accounts()?;
    let active_id = store
        .active_account_id
        .context("当前没有激活的账号")?;

    if let Some(requested_id) = account_id {
        if requested_id != active_id {
            anyhow::bail!(
                "为防风控，仅支持使用本机官方 codex.exe 检测当前激活账号，请先切到该账号再检测"
            );
        }
    }

    let account = store
        .accounts
        .into_iter()
        .find(|a| a.id == active_id)
        .context("当前激活账号不存在")?;

    let Some(_guard) = InFlightGuard::acquire(&account.id) else {
        anyhow::bail!("该账号正在执行降智检测，请稍候");
    };

    let result = probe_account_degradation(&account).await;
    if let Err(err) = record_result(&result) {
        eprintln!(
            "[DegradationMonitor] Failed to persist result for {}: {err}",
            account.name
        );
    }
    Ok(result)
}

#[cfg(desktop)]
pub use scheduler::{handle_manual_result, spawn_scheduler};

#[cfg(desktop)]
mod scheduler {
    use std::collections::HashSet;
    use std::sync::{LazyLock, Mutex};
    use std::time::Duration;

    use tauri::{AppHandle, Emitter, Manager, Runtime, UserAttentionType};

    use super::{
        load_state, now_ms, record_result, should_run_auto_check, InFlightGuard, ALERT_EVENT,
        CHECK_FINISHED_EVENT, CHECK_STARTED_EVENT, SCHEDULER_WAKE,
    };
    use crate::api::degradation::{
        probe_account_degradation, DegradationCheckResult, DegradationStatus,
    };
    use crate::auth::load_accounts;
    use crate::types::AuthData;

    const POLL_TICK: Duration = Duration::from_secs(15);

    /// Tracks account IDs that already popped a native desktop alert in their
    /// current degraded streak, so the 20m auto-check does not repeatedly spam dialogs.
    static ALERTED_DEGRADED: LazyLock<Mutex<HashSet<String>>> =
        LazyLock::new(|| Mutex::new(HashSet::new()));
    static LAST_ACTIVE_ID: LazyLock<Mutex<Option<String>>> = LazyLock::new(|| Mutex::new(None));

    #[derive(Clone, serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct CheckStartedPayload {
        account_id: String,
        trigger: &'static str,
    }

    #[derive(Clone, serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct CheckFinishedPayload {
        result: DegradationCheckResult,
        trigger: &'static str,
    }

    #[derive(Clone, serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct DegradationAlertPayload {
        result: DegradationCheckResult,
        trigger: &'static str,
    }

    /// Synchronize alert streak state and emit UI events after a manual check.
    pub fn handle_manual_result<R: Runtime>(app: &AppHandle<R>, result: &DegradationCheckResult) {
        update_alert_streak(result, false, app);
        let _ = app.emit(
            CHECK_FINISHED_EVENT,
            CheckFinishedPayload {
                result: result.clone(),
                trigger: "manual",
            },
        );
        if result.status == DegradationStatus::Degraded {
            let _ = app.emit(
                ALERT_EVENT,
                DegradationAlertPayload {
                    result: result.clone(),
                    trigger: "manual",
                },
            );
        }
    }

    pub fn spawn_scheduler<R: Runtime>(app: AppHandle<R>) {
        std::thread::spawn(move || {
            let mut last_seen_gen = 0_u64;
            loop {
                tauri::async_runtime::block_on(run_cycle(&app));
                let (lock, cvar) = &*SCHEDULER_WAKE;
                if let Ok(guard) = lock.lock() {
                    if *guard == last_seen_gen {
                        let (guard, _) = cvar.wait_timeout(guard, POLL_TICK).unwrap_or_else(|p| p.into_inner());
                        last_seen_gen = *guard;
                    } else {
                        last_seen_gen = *guard;
                    }
                } else {
                    std::thread::sleep(POLL_TICK);
                }
            }
        });
    }

    async fn run_cycle<R: Runtime>(app: &AppHandle<R>) {
        let state = match load_state() {
            Ok(state) => state,
            Err(err) => {
                eprintln!("[DegradationMonitor] Failed to load state: {err}");
                return;
            }
        };
        if !state.auto_check_enabled {
            return;
        }

        let Ok(store) = load_accounts() else {
            return;
        };
        let Some(active_id) = store.active_account_id else {
            return;
        };

        // Reset alert suppression when user switches to a different active account.
        if let Ok(mut last_active) = LAST_ACTIVE_ID.lock() {
            if last_active.as_deref() != Some(active_id.as_str()) {
                *last_active = Some(active_id.clone());
                if let Ok(mut alerted) = ALERTED_DEGRADED.lock() {
                    alerted.remove(&active_id);
                }
            }
        }

        let Some(active_account) = store.accounts.into_iter().find(|a| a.id == active_id) else {
            return;
        };
        if matches!(active_account.auth_data, AuthData::ApiKey { .. }) {
            return;
        }

        if !should_run_auto_check(&state, &active_account.id, now_ms()) {
            return;
        }

        let Some(_guard) = InFlightGuard::acquire(&active_account.id) else {
            return;
        };

        let _ = app.emit(
            CHECK_STARTED_EVENT,
            CheckStartedPayload {
                account_id: active_account.id.clone(),
                trigger: "auto",
            },
        );

        let result = probe_account_degradation(&active_account).await;
        if let Err(err) = record_result(&result) {
            eprintln!(
                "[DegradationMonitor] Failed to persist auto-check result for {}: {err}",
                active_account.name
            );
        }

        println!(
            "[DegradationMonitor] Auto check for {}: {:?} ({})",
            result.account_name, result.status, result.summary
        );

        let _ = app.emit(
            CHECK_FINISHED_EVENT,
            CheckFinishedPayload {
                result: result.clone(),
                trigger: "auto",
            },
        );

        update_alert_streak(&result, true, app);
    }

    fn update_alert_streak<R: Runtime>(
        result: &DegradationCheckResult,
        allow_native_popup: bool,
        app: &AppHandle<R>,
    ) {
        match result.status {
            DegradationStatus::Healthy => {
                if let Ok(mut alerted) = ALERTED_DEGRADED.lock() {
                    alerted.remove(&result.account_id);
                }
            }
            DegradationStatus::Degraded => {
                let first_alert = ALERTED_DEGRADED
                    .lock()
                    .map(|mut alerted| alerted.insert(result.account_id.clone()))
                    .unwrap_or(false);

                if allow_native_popup {
                    let _ = app.emit(
                        ALERT_EVENT,
                        DegradationAlertPayload {
                            result: result.clone(),
                            trigger: "auto",
                        },
                    );
                    if let Some(window) = app.get_webview_window("main") {
                        let _ = window.request_user_attention(Some(UserAttentionType::Critical));
                    }
                    if first_alert {
                        show_desktop_degraded_alert(&result.account_name, &result.summary);
                    }
                }
            }
            DegradationStatus::Error | DegradationStatus::Unsupported => {}
        }
    }

    #[cfg(target_os = "windows")]
    fn show_desktop_degraded_alert(account_name: &str, summary: &str) {
        let title: Vec<u16> = "Codex Switcher — 账号降智警告"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let text = format!(
            "检测到当前激活账号「{account_name}」疑似已降智！\n\n{summary}\n\n（本次仅告警提醒，未自动切号以免打断运行中的 Codex 任务。请回到 Codex Switcher 查看详情或手动切号。）"
        );
        let body: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();

        let _ = std::thread::Builder::new()
            .name("degradation-alert-dialog".into())
            .spawn(move || {
                use windows_sys::Win32::UI::WindowsAndMessaging::{
                    MessageBoxW, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND, MB_TOPMOST,
                };
                unsafe {
                    MessageBoxW(
                        std::ptr::null_mut(),
                        body.as_ptr(),
                        title.as_ptr(),
                        MB_OK | MB_ICONWARNING | MB_SETFOREGROUND | MB_TOPMOST,
                    );
                }
            });
    }

    #[cfg(not(target_os = "windows"))]
    fn show_desktop_degraded_alert(_account_name: &str, _summary: &str) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_result(account_id: &str, status: DegradationStatus, checked_at_ms: i64) -> DegradationCheckResult {
        DegradationCheckResult {
            account_id: account_id.to_string(),
            account_name: "demo@example.com".to_string(),
            status,
            checked_at_ms,
            elapsed_ms: 1200,
            model: "gpt-6.3-astra".to_string(),
            probe_method: Some("official_codex_app_server_audio".to_string()),
            cli_reply_preview: Some("OK".to_string()),
            meme_matched: None,
            cli_path: Some("codex.exe".to_string()),
            wav_http_status: None,
            audio_supported: Some(status == DegradationStatus::Healthy),
            wav_error: None,
            safety_buffering_header_enabled: None,
            safety_buffering_faster_model: None,
            sse_has_safety_buffering: None,
            sse_safety_buffering_value: None,
            active_limit: None,
            response_model: Some("gpt-6.3-astra".to_string()),
            summary: "ok".to_string(),
            error: None,
        }
    }

    #[test]
    fn respects_twenty_minute_interval_and_disabled_flag() {
        let now = 1_800_000_000_000_i64;
        let mut state = DegradationMonitorState::default();
        assert!(!should_run_auto_check(&state, "acc-1", now));

        state.auto_check_enabled = true;
        assert!(should_run_auto_check(&state, "acc-1", now));

        state.results.insert(
            "acc-1".into(),
            sample_result("acc-1", DegradationStatus::Healthy, now - 19 * 60 * 1000),
        );
        assert!(!should_run_auto_check(&state, "acc-1", now));

        state.results.insert(
            "acc-1".into(),
            sample_result("acc-1", DegradationStatus::Healthy, now - 20 * 60 * 1000),
        );
        assert!(should_run_auto_check(&state, "acc-1", now));
    }

    #[test]
    fn retries_error_results_after_five_minutes() {
        let now = 1_800_000_000_000_i64;
        let mut state = DegradationMonitorState {
            auto_check_enabled: true,
            interval_minutes: 20,
            results: HashMap::new(),
        };
        state.results.insert(
            "acc-1".into(),
            sample_result("acc-1", DegradationStatus::Error, now - 4 * 60 * 1000),
        );
        assert!(!should_run_auto_check(&state, "acc-1", now));

        state.results.insert(
            "acc-1".into(),
            sample_result("acc-1", DegradationStatus::Error, now - 5 * 60 * 1000),
        );
        assert!(should_run_auto_check(&state, "acc-1", now));
    }

    #[test]
    fn persists_toggle_and_results_cleanly() {
        let _home = crate::auth::test_support::TestHome::new();
        let state = set_auto_check(true, Some(20)).unwrap();
        assert!(state.auto_check_enabled);
        assert_eq!(state.interval_minutes, 20);

        let res = sample_result("acc-1", DegradationStatus::Degraded, 1_800_000_000_000);
        record_result(&res).unwrap();

        let loaded = load_state().unwrap();
        assert!(loaded.auto_check_enabled);
        assert_eq!(loaded.results["acc-1"].status, DegradationStatus::Degraded);
    }
}
