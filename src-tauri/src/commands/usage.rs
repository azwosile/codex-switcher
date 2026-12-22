//! Usage query Tauri commands

use crate::api::usage::{
    fetch_chatgpt_account_metadata, get_account_usage, refresh_all_usage,
    warmup_account as send_warmup, ChatGptAccountMetadata,
};
use crate::auth::{
    ensure_chatgpt_tokens_fresh, get_account, load_accounts, update_account_metadata,
};
use crate::types::{AccountInfo, AuthData, UsageInfo, WarmupSummary};
use futures::{stream, StreamExt};
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
};

static ACCOUNT_METADATA_CACHE: LazyLock<Mutex<HashMap<String, ChatGptAccountMetadata>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn apply_cached_account_metadata(account: &mut AccountInfo) {
    let Ok(cache) = ACCOUNT_METADATA_CACHE.lock() else {
        return;
    };
    let Some(metadata) = cache.get(&account.id) else {
        return;
    };

    if metadata.plan_type.is_some() {
        account.plan_type = metadata.plan_type.clone();
    }
    account.subscription_expires_at = metadata.subscription_expires_at;
}

/// Fetch usage info for a specific account (shared by the Tauri command and web mode).
pub async fn fetch_usage(account_id: &str) -> Result<UsageInfo, String> {
    let account = get_account(account_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Account not found: {account_id}"))?;

    get_account_usage(&account).await.map_err(|e| e.to_string())
}

/// Get usage info for a specific account
#[tauri::command]
pub async fn get_usage(app: tauri::AppHandle, account_id: String) -> Result<UsageInfo, String> {
    let usage = fetch_usage(&account_id).await?;

    // Keep the tray menu/title in sync with whichever UI fetched fresh usage.
    #[cfg(desktop)]
    crate::tray::ingest_usage(&app, vec![usage.clone()]);
    #[cfg(not(desktop))]
    let _ = app;

    Ok(usage)
}

/// Refresh account metadata for a specific account.
/// For ChatGPT accounts this ensures OAuth tokens are valid and pulls live subscription metadata.
/// For API key accounts this is a no-op.
#[tauri::command]
pub async fn refresh_account_metadata(account_id: String) -> Result<AccountInfo, String> {
    let account = get_account(&account_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Account not found: {account_id}"))?;

    let (updated, live_metadata) = match &account.auth_data {
        AuthData::ApiKey { .. } => (account, None),
        AuthData::ChatGPT { .. } => {
            let refreshed = ensure_chatgpt_tokens_fresh(&account)
                .await
                .map_err(|e| e.to_string())?;
            let live_metadata = fetch_chatgpt_account_metadata(&refreshed)
                .await
                .map_err(|e| e.to_string())?;

            update_account_metadata(
                &account_id,
                None,
                None,
                live_metadata.plan_type.clone(),
                None,
            )
            .map_err(|e| e.to_string())?;

            ACCOUNT_METADATA_CACHE
                .lock()
                .map_err(|_| "Account metadata cache is unavailable".to_string())?
                .insert(account_id.clone(), live_metadata.clone());

            (refreshed, Some(live_metadata))
        }
    };

    let store = load_accounts().map_err(|e| e.to_string())?;
    let active_id = store.active_account_id.as_deref();
    let mut info = AccountInfo::from_stored(&updated, active_id);
    if let Some(metadata) = live_metadata {
        if metadata.plan_type.is_some() {
            info.plan_type = metadata.plan_type;
        }
        info.subscription_expires_at = metadata.subscription_expires_at;
    }
    Ok(info)
}

/// Refresh usage info for all accounts (or active-only when quiet polling mode is enabled)
#[tauri::command]
pub async fn refresh_all_accounts_usage() -> Result<Vec<UsageInfo>, String> {
    let store = load_accounts().map_err(|e| e.to_string())?;
    let quiet_only = crate::auth::load_app_settings()
        .unwrap_or_default()
        .quiet_active_only_polling;
    if quiet_only {
        let active_accounts: Vec<_> = store
            .accounts
            .into_iter()
            .filter(|account| store.active_account_id.as_deref() == Some(account.id.as_str()))
            .collect();
        return Ok(refresh_all_usage(&active_accounts).await);
    }
    Ok(refresh_all_usage(&store.accounts).await)
}

/// Send a minimal warm-up request for one account
#[tauri::command]
pub async fn warmup_account(account_id: String) -> Result<(), String> {
    if crate::auth::load_app_settings()
        .unwrap_or_default()
        .quiet_active_only_polling
    {
        return Err(
            "防风控静默模式已禁用预热（该功能会用三方 HTTP 直连 /codex/responses，存在触发降智风险；如需使用请先在 Settings 关闭静默模式）"
                .to_string(),
        );
    }

    let account = get_account(&account_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Account not found: {account_id}"))?;

    send_warmup(&account).await.map_err(|e| e.to_string())?;
    record_manual_warmup(&account_id);
    Ok(())
}

/// Keep the native auto warm-up ledger aware of manual and timed warm-ups.
fn record_manual_warmup(account_id: &str) {
    if let Err(error) =
        crate::auto_warmup::record_warmup(account_id, crate::auto_warmup::now_ms(), None)
    {
        eprintln!("[AutoWarmup] Failed to record warm-up for {account_id}: {error}");
    }
}

/// Mirror the UI auto warm-up toggles into the native scheduler.
#[tauri::command]
pub fn set_auto_warmup_config(
    enabled_all: Option<bool>,
    account_ids: Option<Vec<String>>,
    ledger: Option<std::collections::HashMap<String, crate::auto_warmup::LedgerEntry>>,
) -> Result<(), String> {
    crate::auto_warmup::set_config(enabled_all, account_ids, ledger).map_err(|e| e.to_string())
}

/// Send minimal warm-up requests for all accounts
#[tauri::command]
pub async fn warmup_all_accounts() -> Result<WarmupSummary, String> {
    if crate::auth::load_app_settings()
        .unwrap_or_default()
        .quiet_active_only_polling
    {
        return Err(
            "防风控静默模式已禁止一键预热全部账号（避免三方 HTTP 并发打 /codex/responses 触发降智）"
                .to_string(),
        );
    }

    let store = load_accounts().map_err(|e| e.to_string())?;
    let total_accounts = store.accounts.len();
    let concurrency = total_accounts.min(10).max(1);

    let results: Vec<(String, bool)> = stream::iter(store.accounts.into_iter())
        .map(|account| async move {
            let account_id = account.id.clone();
            let failed = send_warmup(&account).await.is_err();
            if !failed {
                record_manual_warmup(&account_id);
            }
            (account_id, failed)
        })
        .buffer_unordered(concurrency)
        .collect()
        .await;

    let failed_account_ids = results
        .into_iter()
        .filter_map(|(account_id, failed)| failed.then_some(account_id))
        .collect::<Vec<_>>();

    let warmed_accounts = total_accounts.saturating_sub(failed_account_ids.len());
    Ok(WarmupSummary {
        total_accounts,
        warmed_accounts,
        failed_account_ids,
    })
}
