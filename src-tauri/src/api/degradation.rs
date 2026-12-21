//! GPT-6.3 Astra degradation detection probes.
//!
//! Runs two lightweight upstream checks against `/backend-api/codex/responses`:
//! 1. Silent WAV audio probe (0.2s 16kHz 16-bit mono PCM WAV via `input_audio`):
//!    - Healthy Astra accepts audio input (`HTTP 200`).
//!    - Degraded / misrouted model rejects audio with `HTTP 400: Audio input is not supported by this model.`
//! 2. Safety-buffering headers & SSE `response.created` first frame:
//!    - Healthy Astra returns `x-codex-safety-buffering-enabled: true`,
//!      `x-codex-safety-buffering-faster-model`, and a `safety_buffering` field
//!      in the SSE `response.created` event.
//!    - Degraded / misrouted model omits both headers and the SSE field.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use reqwest::{
    header::{HeaderMap, HeaderName, HeaderValue, ACCEPT},
    StatusCode,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::api::usage::{
    build_chatgpt_headers, extract_chatgpt_auth, CHATGPT_CODEX_RESPONSES_API,
};
use crate::auth::{ensure_chatgpt_tokens_fresh, refresh_chatgpt_tokens};
use crate::types::{AuthData, StoredAccount};

pub const ASTRA_PROBE_MODEL: &str = "gpt-6.3-astra";
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const SILENT_WAV_DURATION_MS: u32 = 200;
const SILENT_WAV_SAMPLE_RATE: u32 = 16_000;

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
    pub wav_http_status: Option<u16>,
    pub audio_supported: Option<bool>,
    pub wav_error: Option<String>,
    pub safety_buffering_header_enabled: Option<bool>,
    pub safety_buffering_faster_model: Option<String>,
    pub sse_has_safety_buffering: Option<bool>,
    pub sse_safety_buffering_value: Option<bool>,
    pub active_limit: Option<String>,
    pub response_model: Option<String>,
    pub summary: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct HeaderSignals {
    safety_buffering_enabled: Option<bool>,
    safety_buffering_faster_model: Option<String>,
    active_limit: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SseCreatedInspection {
    saw_response_created: bool,
    has_safety_buffering: bool,
    safety_buffering_value: Option<bool>,
    response_model: Option<String>,
    error_message: Option<String>,
}

/// Build a valid 16-bit mono PCM silent WAV buffer in memory.
pub fn build_silent_wav_bytes(duration_ms: u32, sample_rate: u32) -> Vec<u8> {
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
    out.extend_from_slice(&16_u32.to_le_bytes()); // PCM fmt chunk size
    out.extend_from_slice(&1_u16.to_le_bytes()); // PCM audio format
    out.extend_from_slice(&num_channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_size.to_le_bytes());
    out.resize(44 + data_size as usize, 0);
    out
}

pub fn build_silent_wav_data_url() -> String {
    let wav = build_silent_wav_bytes(SILENT_WAV_DURATION_MS, SILENT_WAV_SAMPLE_RATE);
    format!("data:audio/wav;base64,{}", STANDARD.encode(wav))
}

fn build_wav_probe_payload(audio_data_url: &str) -> Value {
    json!({
        "model": ASTRA_PROBE_MODEL,
        "instructions": "You are a helpful assistant.",
        "input": [
            {
                "type": "message",
                "role": "user",
                "content": [
                    {
                        "type": "input_audio",
                        "audio_url": audio_data_url
                    },
                    {
                        "type": "input_text",
                        "text": "Reply OK if you can process this audio."
                    }
                ]
            }
        ],
        "reasoning": {
            "effort": "low"
        },
        "store": false,
        "stream": true
    })
}

fn build_header_probe_payload() -> Value {
    json!({
        "model": ASTRA_PROBE_MODEL,
        "instructions": "You are a helpful assistant.",
        "input": [
            {
                "type": "message",
                "role": "user",
                "content": [
                    {
                        "type": "input_text",
                        "text": "Reply OK."
                    }
                ]
            }
        ],
        "reasoning": {
            "effort": "low"
        },
        "store": false,
        "stream": true
    })
}

fn build_probe_headers(access_token: &str, chatgpt_account_id: Option<&str>) -> Result<HeaderMap> {
    let mut headers = build_chatgpt_headers(access_token, chatgpt_account_id)?;
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("text/event-stream, application/json"),
    );
    if let Ok(name) = HeaderName::from_bytes(b"originator") {
        headers.insert(name, HeaderValue::from_static("codex_cli_rs"));
    }
    Ok(headers)
}

fn extract_header_signals(headers: &HeaderMap) -> HeaderSignals {
    let get_str = |name: &str| -> Option<String> {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
    };

    let safety_buffering_enabled =
        get_str("x-codex-safety-buffering-enabled").map(|v| v.eq_ignore_ascii_case("true"));
    let safety_buffering_faster_model = get_str("x-codex-safety-buffering-faster-model");
    let active_limit = get_str("x-codex-active-limit");

    HeaderSignals {
        safety_buffering_enabled,
        safety_buffering_faster_model,
        active_limit,
    }
}

fn parse_sse_response_created(body: &str) -> SseCreatedInspection {
    let mut inspection = SseCreatedInspection::default();

    for line in body.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with("data:") {
            continue;
        }
        let data = trimmed.trim_start_matches("data:").trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        let event_type = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if event_type == "response.created" {
            inspection.saw_response_created = true;
            if let Some(sb) = value.get("safety_buffering") {
                inspection.has_safety_buffering = true;
                inspection.safety_buffering_value = sb.as_bool();
            }
            if let Some(response_obj) = value.get("response").and_then(|v| v.as_object()) {
                if !inspection.has_safety_buffering {
                    if let Some(sb) = response_obj.get("safety_buffering") {
                        inspection.has_safety_buffering = true;
                        inspection.safety_buffering_value = sb.as_bool();
                    }
                }
                if inspection.response_model.is_none() {
                    inspection.response_model = response_obj
                        .get("model")
                        .and_then(|v| v.as_str())
                        .map(ToString::to_string);
                }
            }
        } else if event_type == "error" || event_type == "response.failed" {
            if inspection.error_message.is_none() {
                inspection.error_message = extract_error_message_from_value(&value);
            }
        }
    }

    inspection
}

fn extract_error_message_from_value(value: &Value) -> Option<String> {
    value
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(|m| m.as_str())
        .or_else(|| {
            value
                .get("response")
                .and_then(|r| r.get("error"))
                .and_then(|e| e.get("message"))
                .and_then(|m| m.as_str())
        })
        .or_else(|| value.get("message").and_then(|m| m.as_str()))
        .map(ToString::to_string)
}

fn extract_error_message(body: &str) -> Option<String> {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| extract_error_message_from_value(&value))
        .or_else(|| {
            let trimmed = body.trim();
            (!trimmed.is_empty()).then(|| trimmed.chars().take(240).collect())
        })
}

fn is_audio_unsupported_error(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("audio input is not supported")
        || lower.contains("does not support audio")
        || lower.contains("audio is not supported")
}

fn classify_http_error(status: StatusCode, body: &str) -> String {
    let detail = extract_error_message(body);
    match status {
        StatusCode::UNAUTHORIZED => match detail {
            Some(msg) => format!("登录态已失效 (401): {msg}"),
            None => "登录态已失效 (401)，请重新登录账号".to_string(),
        },
        StatusCode::FORBIDDEN => {
            "请求被 Cloudflare / 权限策略拦截 (403)，请稍后重试或检查网络节点".to_string()
        }
        StatusCode::TOO_MANY_REQUESTS => match detail {
            Some(msg) => format!("触发限流或配额已用尽 (429): {msg}"),
            None => "触发限流或配额已用尽 (429)".to_string(),
        },
        _ => match detail {
            Some(msg) => format!("上游返回 HTTP {}: {msg}", status.as_u16()),
            None => format!("上游返回 HTTP {}", status.as_u16()),
        },
    }
}

fn classify_verdict(
    audio_supported: Option<bool>,
    headers: &HeaderSignals,
    sse: &SseCreatedInspection,
) -> (DegradationStatus, String) {
    let header_ok = headers.safety_buffering_enabled == Some(true);
    let faster_model_ok = headers.safety_buffering_faster_model.is_some();
    let sse_ok = sse.saw_response_created && sse.has_safety_buffering;

    match audio_supported {
        Some(false) => {
            if !header_ok && !sse_ok {
                (
                    DegradationStatus::Degraded,
                    "已降智：WAV 音频被拒，且安全缓冲响应头与 SSE safety_buffering 字段均缺失"
                        .to_string(),
                )
            } else {
                (
                    DegradationStatus::Degraded,
                    "已降智：静音 WAV 音频输入被拒 (Audio input is not supported)".to_string(),
                )
            }
        }
        Some(true) => {
            if header_ok && sse_ok {
                let suffix = if faster_model_ok {
                    "安全缓冲头与 SSE 首帧完整"
                } else {
                    "安全缓冲启用且 SSE 首帧含 safety_buffering"
                };
                (
                    DegradationStatus::Healthy,
                    format!("满血 gpt-6.3-astra：WAV 音频支持正常，{suffix}"),
                )
            } else if header_ok || sse_ok {
                (
                    DegradationStatus::Healthy,
                    "基本正常：WAV 音频支持正常，部分安全缓冲标识存在".to_string(),
                )
            } else {
                (
                    DegradationStatus::Degraded,
                    "疑似降智：WAV 返回 200，但安全缓冲响应头与 SSE safety_buffering 字段均缺失"
                        .to_string(),
                )
            }
        }
        None => (
            DegradationStatus::Error,
            "未能完成音频支持判定".to_string(),
        ),
    }
}

async fn post_codex_responses(
    client: &reqwest::Client,
    account: &StoredAccount,
    payload: &Value,
) -> Result<(StoredAccount, reqwest::Response)> {
    let fresh_account = ensure_chatgpt_tokens_fresh(account).await?;
    let (access_token, chatgpt_account_id) = extract_chatgpt_auth(&fresh_account)?;
    let headers = build_probe_headers(access_token, chatgpt_account_id)?;

    let response = client
        .post(CHATGPT_CODEX_RESPONSES_API)
        .headers(headers)
        .json(payload)
        .send()
        .await
        .context("请求 Codex responses 接口失败")?;

    // Refresh tokens only on 401; never refresh on 403 Cloudflare challenges.
    if response.status() == StatusCode::UNAUTHORIZED {
        let refreshed_account = refresh_chatgpt_tokens(&fresh_account).await?;
        let (retry_token, retry_account_id) = extract_chatgpt_auth(&refreshed_account)?;
        let retry_headers = build_probe_headers(retry_token, retry_account_id)?;
        let retry_response = client
            .post(CHATGPT_CODEX_RESPONSES_API)
            .headers(retry_headers)
            .json(payload)
            .send()
            .await
            .context("刷新令牌后重试请求失败")?;
        return Ok((refreshed_account, retry_response));
    }

    Ok((fresh_account, response))
}

fn error_result(
    account: &StoredAccount,
    started_at: Instant,
    wav_http_status: Option<u16>,
    headers: HeaderSignals,
    message: String,
) -> DegradationCheckResult {
    DegradationCheckResult {
        account_id: account.id.clone(),
        account_name: account.name.clone(),
        status: DegradationStatus::Error,
        checked_at_ms: chrono::Utc::now().timestamp_millis(),
        elapsed_ms: started_at.elapsed().as_millis() as u64,
        model: ASTRA_PROBE_MODEL.to_string(),
        wav_http_status,
        audio_supported: None,
        wav_error: None,
        safety_buffering_header_enabled: headers.safety_buffering_enabled,
        safety_buffering_faster_model: headers.safety_buffering_faster_model,
        sse_has_safety_buffering: None,
        sse_safety_buffering_value: None,
        active_limit: headers.active_limit,
        response_model: None,
        summary: message.clone(),
        error: Some(message),
    }
}

/// Execute the two-method Astra degradation check for a single stored account.
pub async fn probe_account_degradation(account: &StoredAccount) -> DegradationCheckResult {
    let started_at = Instant::now();

    if matches!(account.auth_data, AuthData::ApiKey { .. }) {
        return DegradationCheckResult {
            account_id: account.id.clone(),
            account_name: account.name.clone(),
            status: DegradationStatus::Unsupported,
            checked_at_ms: chrono::Utc::now().timestamp_millis(),
            elapsed_ms: started_at.elapsed().as_millis() as u64,
            model: ASTRA_PROBE_MODEL.to_string(),
            wav_http_status: None,
            audio_supported: None,
            wav_error: None,
            safety_buffering_header_enabled: None,
            safety_buffering_faster_model: None,
            sse_has_safety_buffering: None,
            sse_safety_buffering_value: None,
            active_limit: None,
            response_model: None,
            summary: "仅支持 ChatGPT OAuth 账号进行 Astra 降智检测".to_string(),
            error: Some("API Key 账号不支持此检测".to_string()),
        };
    }

    let client = match reqwest::Client::builder().timeout(PROBE_TIMEOUT).build() {
        Ok(client) => client,
        Err(err) => {
            return error_result(
                account,
                started_at,
                None,
                HeaderSignals::default(),
                format!("创建 HTTP 客户端失败: {err}"),
            );
        }
    };

    // Method 1: 0.2s Silent WAV audio probe
    let wav_payload = build_wav_probe_payload(&build_silent_wav_data_url());
    let (active_account, wav_response) =
        match post_codex_responses(&client, account, &wav_payload).await {
            Ok(pair) => pair,
            Err(err) => {
                return error_result(
                    account,
                    started_at,
                    None,
                    HeaderSignals::default(),
                    format!("检测请求失败: {err}"),
                );
            }
        };

    let wav_status = wav_response.status();
    let wav_headers = extract_header_signals(wav_response.headers());
    let wav_body = match wav_response.text().await {
        Ok(body) => body,
        Err(err) => {
            return error_result(
                &active_account,
                started_at,
                Some(wav_status.as_u16()),
                wav_headers,
                format!("读取响应失败: {err}"),
            );
        }
    };

    // Happy path: WAV accepted -> extract Method 2 from the exact same HTTP 200 SSE stream.
    if wav_status.is_success() {
        let sse = parse_sse_response_created(&wav_body);
        if !sse.saw_response_created {
            let detail = sse
                .error_message
                .map(|msg| format!("SSE 响应异常: {msg}"))
                .unwrap_or_else(|| {
                    "上游返回 HTTP 200 但未解析到有效的 SSE response.created 首帧（可能被网关或代理拦截）"
                        .to_string()
                });
            return error_result(
                &active_account,
                started_at,
                Some(wav_status.as_u16()),
                wav_headers,
                detail,
            );
        }

        let (status, summary) = classify_verdict(Some(true), &wav_headers, &sse);
        return DegradationCheckResult {
            account_id: active_account.id.clone(),
            account_name: active_account.name.clone(),
            status,
            checked_at_ms: chrono::Utc::now().timestamp_millis(),
            elapsed_ms: started_at.elapsed().as_millis() as u64,
            model: ASTRA_PROBE_MODEL.to_string(),
            wav_http_status: Some(wav_status.as_u16()),
            audio_supported: Some(true),
            wav_error: None,
            safety_buffering_header_enabled: Some(
                wav_headers.safety_buffering_enabled.unwrap_or(false),
            ),
            safety_buffering_faster_model: wav_headers.safety_buffering_faster_model,
            sse_has_safety_buffering: Some(sse.has_safety_buffering),
            sse_safety_buffering_value: sse.safety_buffering_value,
            active_limit: wav_headers.active_limit,
            response_model: sse.response_model,
            summary,
            error: None,
        };
    }

    // Degraded path: HTTP 400 rejecting audio input -> run lightweight Method 2 text probe
    // to independently confirm headers + SSE response.created `safety_buffering`.
    if wav_status == StatusCode::BAD_REQUEST && is_audio_unsupported_error(&wav_body) {
        let wav_err_msg = extract_error_message(&wav_body)
            .unwrap_or_else(|| "Audio input is not supported by this model.".to_string());

        let mut final_headers = wav_headers;
        let mut final_sse = SseCreatedInspection::default();
        let mut method2_checked = false;

        let text_payload = build_header_probe_payload();
        if let Ok((_, text_resp)) =
            post_codex_responses(&client, &active_account, &text_payload).await
        {
            if text_resp.status().is_success() {
                final_headers = extract_header_signals(text_resp.headers());
                if let Ok(text_body) = text_resp.text().await {
                    final_sse = parse_sse_response_created(&text_body);
                    method2_checked = true;
                }
            }
        }

        let (status, summary) = classify_verdict(Some(false), &final_headers, &final_sse);
        return DegradationCheckResult {
            account_id: active_account.id.clone(),
            account_name: active_account.name.clone(),
            status,
            checked_at_ms: chrono::Utc::now().timestamp_millis(),
            elapsed_ms: started_at.elapsed().as_millis() as u64,
            model: ASTRA_PROBE_MODEL.to_string(),
            wav_http_status: Some(wav_status.as_u16()),
            audio_supported: Some(false),
            wav_error: Some(wav_err_msg),
            safety_buffering_header_enabled: if method2_checked {
                Some(final_headers.safety_buffering_enabled.unwrap_or(false))
            } else {
                final_headers.safety_buffering_enabled
            },
            safety_buffering_faster_model: final_headers.safety_buffering_faster_model,
            sse_has_safety_buffering: method2_checked.then_some(final_sse.has_safety_buffering),
            sse_safety_buffering_value: final_sse.safety_buffering_value,
            active_limit: final_headers.active_limit,
            response_model: final_sse.response_model,
            summary,
            error: None,
        };
    }

    // Any other HTTP status (401, 403, 429, 5xx, unexpected 400): report Error, never fake Degraded.
    let err_message = classify_http_error(wav_status, &wav_body);
    error_result(
        &active_account,
        started_at,
        Some(wav_status.as_u16()),
        wav_headers,
        err_message,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silent_wav_has_valid_header_and_expected_length() {
        let wav = build_silent_wav_bytes(200, 16_000);
        assert_eq!(wav.len(), 6_444);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(u32::from_le_bytes([wav[40], wav[41], wav[42], wav[43]]), 6_400);
        assert!(wav[44..].iter().all(|&b| b == 0));
    }

    #[test]
    fn parses_sse_response_created_with_top_level_safety_buffering() {
        let sse = "event: response.created\ndata: {\"type\":\"response.created\",\"safety_buffering\":false,\"response\":{\"model\":\"gpt-6.3-astra\"}}\n\n";
        let parsed = parse_sse_response_created(sse);
        assert!(parsed.saw_response_created);
        assert!(parsed.has_safety_buffering);
        assert_eq!(parsed.safety_buffering_value, Some(false));
        assert_eq!(parsed.response_model.as_deref(), Some("gpt-6.3-astra"));
    }

    #[test]
    fn parses_sse_response_created_without_safety_buffering() {
        let sse = "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"model\":\"gpt-6.3-astra\"}}\n\n";
        let parsed = parse_sse_response_created(sse);
        assert!(parsed.saw_response_created);
        assert!(!parsed.has_safety_buffering);
        assert_eq!(parsed.safety_buffering_value, None);
    }

    #[test]
    fn classifies_healthy_and_degraded_verdicts_accurately() {
        let healthy_headers = HeaderSignals {
            safety_buffering_enabled: Some(true),
            safety_buffering_faster_model: Some("gpt-6-luna".into()),
            active_limit: Some("premium".into()),
        };
        let healthy_sse = SseCreatedInspection {
            saw_response_created: true,
            has_safety_buffering: true,
            safety_buffering_value: Some(false),
            response_model: Some("gpt-6.3-astra".into()),
            error_message: None,
        };
        let (status, _) = classify_verdict(Some(true), &healthy_headers, &healthy_sse);
        assert_eq!(status, DegradationStatus::Healthy);

        let missing_headers = HeaderSignals::default();
        let missing_sse = SseCreatedInspection {
            saw_response_created: true,
            has_safety_buffering: false,
            safety_buffering_value: None,
            response_model: Some("gpt-6.3-astra".into()),
            error_message: None,
        };
        let (status, _) = classify_verdict(Some(false), &missing_headers, &missing_sse);
        assert_eq!(status, DegradationStatus::Degraded);

        let (status, _) = classify_verdict(Some(true), &missing_headers, &missing_sse);
        assert_eq!(status, DegradationStatus::Degraded);
    }

    #[test]
    fn recognizes_audio_unsupported_body() {
        let body = r#"{"error":{"code":"invalid_value","message":"Audio input is not supported by this model.","param":"input","type":"invalid_request_error"}}"#;
        assert!(is_audio_unsupported_error(body));
        assert!(!is_audio_unsupported_error(r#"{"error":{"message":"rate limit exceeded"}}"#));
    }
}
