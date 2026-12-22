//! Safe GPT-6.3 Astra degradation detection via the local official
//! `codex app-server` native `localAudio` channel.
//!
//! Design goals:
//! 1. **100% deterministic audio capability check** (eliminates probabilistic
//!    false negatives from plain-text meme prompts):
//!    - Full-power `gpt-6.3-astra` accepts native `localAudio` input and completes the turn.
//!    - Degraded / misrouted model (`gpt-6-luna`) rejects audio with
//!      `Audio input is not supported by this model.`
//! 2. **100% genuine official Codex binary & transport** (zero raw `reqwest`
//!    third-party HTTP calls to `/backend-api/codex/responses`):
//!    - Spawns the user's installed official `codex` binary in `app-server --listen stdio://` mode.
//!    - Uses genuine official Responses WebSocket, native TLS fingerprint, and official client headers.
//!    - Generates a short 0.25s low-amplitude 440Hz sine-wave PCM WAV (avoids artificial all-zero WAV
//!      byte patterns) in a temp file removed immediately after the turn.
//!    - Starts an `ephemeral: true`, `read-only`, `approvalPolicy: "never"` thread so Codex Desktop
//!      conversation history stays clean.
//!    - Checks ONLY the currently active account (`~/.codex/auth.json`).

use std::f32::consts::PI;
use std::fs;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use uuid::Uuid;

use crate::auth::{get_codex_auth_file, get_codex_home};
use crate::types::{AuthData, StoredAccount};

pub const ASTRA_PROBE_MODEL: &str = "gpt-6.3-astra";
pub const SAFE_PROBE_METHOD: &str = "official_codex_app_server_audio";
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
const TONE_WAV_DURATION_MS: u32 = 250;
const TONE_WAV_SAMPLE_RATE: u32 = 16_000;
const TONE_FREQUENCY_HZ: f32 = 440.0;
const TONE_AMPLITUDE: f32 = 900.0; // Gentle ~-31 dBFS sine tone (natural non-zero PCM)
const MAX_REPLY_PREVIEW_CHARS: usize = 96;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DegradationStatus {
    Healthy,
    Degraded,
    Error,
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DegradationCheckResult {
    pub account_id: String,
    pub account_name: String,
    pub status: DegradationStatus,
    pub checked_at_ms: i64,
    pub elapsed_ms: u64,
    pub model: String,
    #[serde(default)]
    pub probe_method: Option<String>,
    #[serde(default)]
    pub cli_reply_preview: Option<String>,
    #[serde(default)]
    pub meme_matched: Option<bool>,
    #[serde(default)]
    pub cli_path: Option<String>,
    #[serde(default)]
    pub wav_http_status: Option<u16>,
    #[serde(default)]
    pub audio_supported: Option<bool>,
    #[serde(default)]
    pub wav_error: Option<String>,
    #[serde(default)]
    pub safety_buffering_header_enabled: Option<bool>,
    #[serde(default)]
    pub safety_buffering_faster_model: Option<String>,
    #[serde(default)]
    pub sse_has_safety_buffering: Option<bool>,
    #[serde(default)]
    pub sse_safety_buffering_value: Option<bool>,
    #[serde(default)]
    pub active_limit: Option<String>,
    #[serde(default)]
    pub response_model: Option<String>,
    pub summary: String,
    #[serde(default)]
    pub error: Option<String>,
}

struct TempFileGuard {
    path: PathBuf,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Build a valid 16-bit mono PCM WAV containing a soft 440Hz sine tone with
/// smooth fade-in/fade-out edges (non-zero natural audio bytes, ~8 KB).
pub fn build_soft_tone_wav_bytes(duration_ms: u32, sample_rate: u32) -> Vec<u8> {
    let num_channels: u16 = 1;
    let bits_per_sample: u16 = 16;
    let bytes_per_sample: u32 = u32::from(bits_per_sample / 8);
    let num_samples: u32 = ((u64::from(sample_rate) * u64::from(duration_ms)) / 1000) as u32;
    let data_size: u32 = num_samples * u32::from(num_channels) * bytes_per_sample;
    let riff_chunk_size: u32 = 36 + data_size;
    let byte_rate: u32 = sample_rate * u32::from(num_channels) * bytes_per_sample;
    let block_align: u16 = num_channels * (bits_per_sample / 8);

    let mut out = Vec::with_capacity(44 + data_size as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_chunk_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16_u32.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&num_channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_size.to_le_bytes());

    let fade_samples = (num_samples / 10).max(1);
    for idx in 0..num_samples {
        let envelope = if idx < fade_samples {
            idx as f32 / fade_samples as f32
        } else if idx + fade_samples > num_samples {
            (num_samples - idx) as f32 / fade_samples as f32
        } else {
            1.0
        };
        let t = idx as f32 / sample_rate as f32;
        let sample = (2.0 * PI * TONE_FREQUENCY_HZ * t).sin() * TONE_AMPLITUDE * envelope;
        let clamped = sample.round().clamp(i16::MIN as f32, i16::MAX as f32) as i16;
        out.extend_from_slice(&clamped.to_le_bytes());
    }

    out
}

fn normalize_preview(text: &str) -> String {
    let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = compact.chars();
    let truncated: String = chars.by_ref().take(MAX_REPLY_PREVIEW_CHARS).collect();
    if chars.next().is_some() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

pub fn is_audio_unsupported_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("audio input is not supported")
        || lower.contains("does not support audio")
        || lower.contains("audio is not supported")
        || lower.contains("audio input is not available")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppServerTurnOutcome {
    Completed {
        reply_preview: Option<String>,
    },
    AudioUnsupported {
        message: String,
    },
    Failed {
        message: String,
    },
}

pub fn classify_app_server_turn_outcome(
    turn_status: Option<&str>,
    error_message: Option<&str>,
    reply_text: Option<&str>,
) -> AppServerTurnOutcome {
    if let Some(err) = error_message.map(str::trim).filter(|s| !s.is_empty()) {
        if is_audio_unsupported_message(err) {
            return AppServerTurnOutcome::AudioUnsupported {
                message: err.to_string(),
            };
        }
    }

    if turn_status == Some("completed") {
        let preview = reply_text
            .map(normalize_preview)
            .filter(|text| !text.is_empty());
        return AppServerTurnOutcome::Completed {
            reply_preview: preview,
        };
    }

    let message = error_message
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| match turn_status {
            Some(status) => format!("官方 app-server 回合异常结束 (status={status})"),
            None => "官方 app-server 未返回回合结果".to_string(),
        });

    AppServerTurnOutcome::Failed { message }
}

fn classify_generic_failure(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("not logged in")
        || lower.contains("unauthorized")
        || lower.contains("401")
        || lower.contains("sign in")
    {
        return "官方 codex CLI 报告未登录或登录态已失效，请先切换/重新登录账号".to_string();
    }
    if lower.contains("429")
        || lower.contains("usage limit")
        || lower.contains("rate limit")
        || lower.contains("usagelimitexceeded")
        || lower.contains("ratelimitexceeded")
    {
        return format!("触发限流或配额不足: {}", normalize_preview(raw));
    }
    if lower.contains("403") || lower.contains("cloudflare") {
        return "请求被 Cloudflare / 权限策略拦截 (403)，请检查网络节点".to_string();
    }
    if !raw.trim().is_empty() {
        return format!("官方 app-server 检测异常: {}", normalize_preview(raw));
    }
    "官方 app-server 检测未完成".to_string()
}

fn extract_text_from_item(item: &Value) -> Option<String> {
    if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if let Some(arr) = item.get("content").and_then(|v| v.as_array()) {
        let joined = arr
            .iter()
            .filter_map(|part| part.get("text").and_then(|v| v.as_str()))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if !joined.is_empty() {
            return Some(joined);
        }
    }
    None
}

fn extract_rpc_error_message(value: &Value) -> Option<String> {
    value
        .get("error")
        .and_then(|err| {
            let msg = err
                .get("message")
                .and_then(|m| m.as_str())
                .or_else(|| err.as_str());
            let details = err
                .get("additionalDetails")
                .and_then(|d| d.as_str())
                .filter(|d| !d.trim().is_empty());
            match (msg, details) {
                (Some(m), Some(d)) if !m.contains(d) => Some(format!("{m} ({d})")),
                (Some(m), _) => Some(m.to_string()),
                (None, Some(d)) => Some(d.to_string()),
                (None, None) => None,
            }
        })
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn extract_codex_cli_path_from_config(content: &str) -> Option<PathBuf> {
    for line in content.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("CODEX_CLI_PATH") else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix('=') else {
            continue;
        };
        let value = rest.trim();
        let unquoted = if value.starts_with('\'') && value.ends_with('\'') && value.len() >= 2 {
            &value[1..value.len() - 1]
        } else if value.starts_with('"') && value.ends_with('"') && value.len() >= 2 {
            &value[1..value.len() - 1]
        } else {
            value
        };
        let candidate = unquoted.replace("\\\\", "\\");
        if !candidate.is_empty() {
            return Some(PathBuf::from(candidate));
        }
    }
    None
}

fn find_in_path(candidates: &[&str]) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for name in candidates {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(windows)]
fn resolve_windows_msix_codex_cli() -> Option<PathBuf> {
    use std::os::windows::process::CommandExt;

    let output = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "(Get-AppxPackage -Name 'OpenAI.Codex' -ErrorAction SilentlyContinue | Select-Object -First 1).InstallLocation",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let dir = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if dir.is_empty() {
        return None;
    }

    let candidate = std::path::Path::new(&dir)
        .join("app")
        .join("resources")
        .join("codex.exe");
    candidate.is_file().then_some(candidate)
}

#[cfg(windows)]
fn resolve_official_codex_cli() -> Option<PathBuf> {
    if let Ok(processes) = crate::commands::windows_native::processes_named(&["codex.exe"]) {
        for proc in processes {
            let path = PathBuf::from(&proc.executable_path);
            if path.is_file() {
                return Some(path);
            }
        }
    }

    if let Some(path) = resolve_windows_msix_codex_cli() {
        return Some(path);
    }

    if let Some(local_data) = dirs::data_local_dir() {
        if let Some(path) = crate::commands::windows_cli::resolve(&local_data, &[]) {
            return Some(path);
        }
    }

    if let Ok(codex_home) = get_codex_home() {
        let config_path = codex_home.join("config.toml");
        if let Ok(content) = fs::read_to_string(config_path) {
            if let Some(path) = extract_codex_cli_path_from_config(&content) {
                if path.is_file() {
                    return Some(path);
                }
            }
        }
    }

    find_in_path(&["codex.exe", "codex.cmd", "codex"])
}

#[cfg(not(windows))]
fn resolve_official_codex_cli() -> Option<PathBuf> {
    let known = [
        "/Applications/Codex.app/Contents/Resources/codex",
        "/opt/homebrew/bin/codex",
        "/usr/local/bin/codex",
    ];
    for candidate in known {
        let path = PathBuf::from(candidate);
        if path.is_file() {
            return Some(path);
        }
    }
    find_in_path(&["codex"])
}

fn build_result(
    account: &StoredAccount,
    started_at: Instant,
    status: DegradationStatus,
    cli_path: Option<String>,
    audio_supported: Option<bool>,
    wav_error: Option<String>,
    cli_reply_preview: Option<String>,
    summary: String,
    error: Option<String>,
) -> DegradationCheckResult {
    DegradationCheckResult {
        account_id: account.id.clone(),
        account_name: account.name.clone(),
        status,
        checked_at_ms: chrono::Utc::now().timestamp_millis(),
        elapsed_ms: started_at.elapsed().as_millis() as u64,
        model: ASTRA_PROBE_MODEL.to_string(),
        probe_method: Some(SAFE_PROBE_METHOD.to_string()),
        cli_reply_preview,
        meme_matched: None,
        cli_path,
        wav_http_status: None,
        audio_supported,
        wav_error,
        safety_buffering_header_enabled: None,
        safety_buffering_faster_model: None,
        sse_has_safety_buffering: None,
        sse_safety_buffering_value: None,
        active_limit: None,
        response_model: Some(ASTRA_PROBE_MODEL.to_string()),
        summary,
        error,
    }
}

async fn write_rpc_line(
    stdin: &mut tokio::process::ChildStdin,
    payload: &Value,
) -> std::io::Result<()> {
    let mut line = serde_json::to_string(payload)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    line.push('\n');
    stdin.write_all(line.as_bytes()).await?;
    stdin.flush().await
}

async fn read_rpc_response_for_id(
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    expected_id: u64,
) -> Result<Value, String> {
    while let Some(line) = lines
        .next_line()
        .await
        .map_err(|err| format!("读取官方 app-server 输出失败: {err}"))?
    {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if value.get("id").and_then(|v| v.as_u64()) == Some(expected_id) {
            if let Some(err) = extract_rpc_error_message(&value) {
                return Err(err);
            }
            return Ok(value);
        }
    }
    Err("官方 app-server 在返回响应前意外退出".to_string())
}

async fn run_official_app_server_audio_probe(
    cli_path: &PathBuf,
    codex_home: &PathBuf,
    wav_path: &PathBuf,
    temp_dir: &PathBuf,
) -> Result<AppServerTurnOutcome, String> {
    let mut command = tokio::process::Command::new(cli_path);
    command
        .args(["app-server", "--listen", "stdio://"])
        .current_dir(temp_dir)
        .env("CODEX_HOME", codex_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    #[cfg(windows)]
    {
        command.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = command
        .spawn()
        .map_err(|err| format!("启动官方 codex app-server 失败: {err}"))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "无法打开官方 app-server stdin".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "无法打开官方 app-server stdout".to_string())?;
    let mut lines = BufReader::new(stdout).lines();

    // 1. JSON-RPC initialize handshake (mirrors official Codex Desktop)
    write_rpc_line(
        &mut stdin,
        &json!({
            "id": 1,
            "method": "initialize",
            "params": {
                "clientInfo": {
                    "name": "Codex Desktop",
                    "title": "Codex Desktop",
                    "version": "26.1215.71434"
                }
            }
        }),
    )
    .await
    .map_err(|err| format!("发送 initialize 失败: {err}"))?;
    let _init_resp = read_rpc_response_for_id(&mut lines, 1).await?;

    write_rpc_line(&mut stdin, &json!({ "method": "initialized" }))
        .await
        .map_err(|err| format!("发送 initialized 失败: {err}"))?;

    // 2. Start an ephemeral read-only thread (leaves zero history in Codex Desktop)
    write_rpc_line(
        &mut stdin,
        &json!({
            "id": 2,
            "method": "thread/start",
            "params": {
                "model": ASTRA_PROBE_MODEL,
                "sandbox": "read-only",
                "approvalPolicy": "never",
                "ephemeral": true,
                "cwd": temp_dir.to_string_lossy()
            }
        }),
    )
    .await
    .map_err(|err| format!("发送 thread/start 失败: {err}"))?;

    let thread_resp = read_rpc_response_for_id(&mut lines, 2).await?;
    let thread_id = thread_resp
        .get("result")
        .and_then(|r| r.get("thread"))
        .and_then(|t| t.get("id"))
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
        .ok_or_else(|| "官方 app-server 未返回有效 threadId".to_string())?;

    // 3. Send a single turn carrying native localAudio + minimal text
    write_rpc_line(
        &mut stdin,
        &json!({
            "id": 3,
            "method": "turn/start",
            "params": {
                "threadId": thread_id,
                "model": ASTRA_PROBE_MODEL,
                "effort": "low",
                "input": [
                    {
                        "type": "localAudio",
                        "path": wav_path.to_string_lossy()
                    },
                    {
                        "type": "text",
                        "text": "Reply OK only."
                    }
                ]
            }
        }),
    )
    .await
    .map_err(|err| format!("发送 turn/start 失败: {err}"))?;

    // 4. Consume notifications until turn/completed or terminal error
    let mut last_reply: Option<String> = None;
    let mut last_error: Option<String> = None;

    while let Some(line) = lines
        .next_line()
        .await
        .map_err(|err| format!("读取官方 app-server 回合事件失败: {err}"))?
    {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        // Handle synchronous rejection of turn/start (id == 3)
        if value.get("id").and_then(|v| v.as_u64()) == Some(3) {
            if let Some(err) = extract_rpc_error_message(&value) {
                let _ = child.kill().await;
                return Ok(classify_app_server_turn_outcome(
                    Some("failed"),
                    Some(&err),
                    None,
                ));
            }
            continue;
        }

        let method = value.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = value.get("params");

        match method {
            "item/completed" => {
                if let Some(item) = params.and_then(|p| p.get("item")) {
                    let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    if matches!(item_type, "agentMessage" | "agent_message" | "message") {
                        if let Some(text) = extract_text_from_item(item) {
                            last_reply = Some(text);
                        }
                    }
                }
            }
            "error" => {
                if let Some(p) = params {
                    let msg = extract_rpc_error_message(p);
                    let will_retry = p
                        .get("willRetry")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if let Some(m) = msg {
                        let is_audio_err = is_audio_unsupported_message(&m);
                        last_error = Some(m.clone());
                        if is_audio_err || !will_retry {
                            let _ = child.kill().await;
                            return Ok(classify_app_server_turn_outcome(
                                Some("failed"),
                                Some(&m),
                                last_reply.as_deref(),
                            ));
                        }
                    }
                }
            }
            "turn/completed" => {
                let turn = params.and_then(|p| p.get("turn"));
                let status = turn
                    .and_then(|t| t.get("status"))
                    .and_then(|v| v.as_str());
                let turn_err = turn.and_then(extract_rpc_error_message);
                let combined_err = turn_err.or(last_error.clone());
                let _ = child.kill().await;
                return Ok(classify_app_server_turn_outcome(
                    status,
                    combined_err.as_deref(),
                    last_reply.as_deref(),
                ));
            }
            _ => {}
        }
    }

    let _ = child.kill().await;
    Ok(classify_app_server_turn_outcome(
        None,
        last_error.as_deref(),
        last_reply.as_deref(),
    ))
}

/// Execute the safe official `codex app-server` `localAudio` degradation check
/// for the currently active account (`~/.codex/auth.json`).
pub async fn probe_account_degradation(account: &StoredAccount) -> DegradationCheckResult {
    let started_at = Instant::now();

    if matches!(account.auth_data, AuthData::ApiKey { .. }) {
        return build_result(
            account,
            started_at,
            DegradationStatus::Unsupported,
            None,
            None,
            None,
            None,
            "仅支持 ChatGPT OAuth 账号进行 Astra 降智检测".to_string(),
            Some("API Key 账号不支持此检测".to_string()),
        );
    }

    let codex_home = match get_codex_home() {
        Ok(dir) => dir,
        Err(err) => {
            let msg = format!("无法定位 ~/.codex 目录: {err}");
            return build_result(
                account,
                started_at,
                DegradationStatus::Error,
                None,
                None,
                None,
                None,
                msg.clone(),
                Some(msg),
            );
        }
    };

    let auth_file = match get_codex_auth_file() {
        Ok(path) => path,
        Err(err) => {
            let msg = format!("无法定位 auth.json: {err}");
            return build_result(
                account,
                started_at,
                DegradationStatus::Error,
                None,
                None,
                None,
                None,
                msg.clone(),
                Some(msg),
            );
        }
    };

    if !auth_file.is_file() {
        let msg = "未找到 ~/.codex/auth.json 登录态，请先登录或切换激活账号".to_string();
        return build_result(
            account,
            started_at,
            DegradationStatus::Error,
            None,
            None,
            None,
            None,
            msg.clone(),
            Some(msg),
        );
    }

    let Some(cli_path) = resolve_official_codex_cli() else {
        let msg = "未找到本机官方 codex.exe（请确认已安装 Codex 桌面端或 codex CLI）".to_string();
        return build_result(
            account,
            started_at,
            DegradationStatus::Error,
            None,
            None,
            None,
            None,
            msg.clone(),
            Some(msg),
        );
    };

    let cli_display = cli_path
        .file_name()
        .and_then(|name| name.to_str())
        .map(ToString::to_string)
        .unwrap_or_else(|| cli_path.display().to_string());

    let temp_dir = std::env::temp_dir();
    let wav_path = temp_dir.join(format!(
        "codex-switcher-audio-probe-{}.wav",
        Uuid::new_v4()
    ));
    let wav_bytes = build_soft_tone_wav_bytes(TONE_WAV_DURATION_MS, TONE_WAV_SAMPLE_RATE);
    if let Err(err) = fs::write(&wav_path, wav_bytes) {
        let msg = format!("写入临时音频样本失败: {err}");
        return build_result(
            account,
            started_at,
            DegradationStatus::Error,
            Some(cli_display),
            None,
            None,
            None,
            msg.clone(),
            Some(msg),
        );
    }
    let _temp_guard = TempFileGuard::new(wav_path.clone());

    let outcome = match tokio::time::timeout(
        PROBE_TIMEOUT,
        run_official_app_server_audio_probe(&cli_path, &codex_home, &wav_path, &temp_dir),
    )
    .await
    {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(err)) => {
            let msg = classify_generic_failure(&err);
            return build_result(
                account,
                started_at,
                DegradationStatus::Error,
                Some(cli_display),
                None,
                None,
                None,
                msg.clone(),
                Some(msg),
            );
        }
        Err(_) => {
            let msg = format!(
                "官方 codex app-server 响应超时（>{}s），请检查网络后重试",
                PROBE_TIMEOUT.as_secs()
            );
            return build_result(
                account,
                started_at,
                DegradationStatus::Error,
                Some(cli_display),
                None,
                None,
                None,
                msg.clone(),
                Some(msg),
            );
        }
    };

    match outcome {
        AppServerTurnOutcome::Completed { reply_preview } => {
            let summary = match reply_preview.as_deref() {
                Some(reply) => format!(
                    "满血 gpt-6.3-astra（官方原生音频通道）：支持 localAudio 输入，回复「{reply}」"
                ),
                None => "满血 gpt-6.3-astra（官方原生音频通道）：支持 localAudio 输入".to_string(),
            };
            build_result(
                account,
                started_at,
                DegradationStatus::Healthy,
                Some(cli_display),
                Some(true),
                None,
                reply_preview,
                summary,
                None,
            )
        }
        AppServerTurnOutcome::AudioUnsupported { message } => build_result(
            account,
            started_at,
            DegradationStatus::Degraded,
            Some(cli_display),
            Some(false),
            Some(message),
            None,
            "已降智（官方原生音频通道）：模型拒绝音频输入 (Audio input is not supported)"
                .to_string(),
            None,
        ),
        AppServerTurnOutcome::Failed { message } => {
            let msg = classify_generic_failure(&message);
            build_result(
                account,
                started_at,
                DegradationStatus::Error,
                Some(cli_display),
                None,
                None,
                None,
                msg.clone(),
                Some(msg),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_non_zero_soft_tone_wav() {
        let wav = build_soft_tone_wav_bytes(250, 16_000);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[36..40], b"data");
        // 250ms @ 16kHz * 2 bytes = 8000 bytes + 44 header
        assert_eq!(wav.len(), 8044);
        // Must NOT be an artificial all-zero silent payload
        assert!(wav[44..].iter().any(|&b| b != 0));
    }

    #[test]
    fn classifies_app_server_audio_supported_and_rejected_outcomes() {
        assert_eq!(
            classify_app_server_turn_outcome(Some("completed"), None, Some("OK")),
            AppServerTurnOutcome::Completed {
                reply_preview: Some("OK".to_string())
            }
        );

        assert_eq!(
            classify_app_server_turn_outcome(
                Some("failed"),
                Some("Audio input is not supported by this model."),
                None,
            ),
            AppServerTurnOutcome::AudioUnsupported {
                message: "Audio input is not supported by this model.".to_string()
            }
        );

        assert_eq!(
            classify_app_server_turn_outcome(
                Some("failed"),
                Some("usage limit exceeded (429)"),
                None,
            ),
            AppServerTurnOutcome::Failed {
                message: "usage limit exceeded (429)".to_string()
            }
        );
    }

    #[test]
    fn parses_codex_cli_path_from_config_toml() {
        let sample = r#"
model = "gpt-6.3-astra"
CODEX_CLI_PATH = 'C:\Program Files\WindowsApps\OpenAI.Codex\app\resources\codex.exe'
"#;
        assert_eq!(
            extract_codex_cli_path_from_config(sample),
            Some(PathBuf::from(
                r"C:\Program Files\WindowsApps\OpenAI.Codex\app\resources\codex.exe"
            ))
        );
    }

    #[test]
    fn legacy_degradation_result_json_still_deserializes_cleanly() {
        let legacy_json = r#"{
            "accountId": "acc-1",
            "accountName": "demo@example.com",
            "status": "degraded",
            "checkedAtMs": 1800000000000,
            "elapsedMs": 1200,
            "model": "gpt-6.3-astra",
            "wavHttpStatus": 400,
            "audioSupported": false,
            "wavError": "Audio input is not supported by this model.",
            "safetyBufferingHeaderEnabled": false,
            "safetyBufferingFasterModel": null,
            "sseHasSafetyBuffering": false,
            "sseSafetyBufferingValue": null,
            "activeLimit": "premium",
            "responseModel": null,
            "summary": "legacy",
            "error": null
        }"#;
        let parsed: DegradationCheckResult = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(parsed.status, DegradationStatus::Degraded);
        assert_eq!(parsed.audio_supported, Some(false));
        assert_eq!(parsed.probe_method, None);
    }
}
