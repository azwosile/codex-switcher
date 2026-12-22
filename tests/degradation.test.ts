import assert from "node:assert/strict";
import test from "node:test";
import {
  describeDegradationEvidence,
  describeSafetyBufferingProbe,
  describeWavProbe,
  formatDegradationRelativeTime,
  formatDegradationTooltip,
  getDegradationBadgeMeta,
} from "../src/lib/degradation.ts";
import type { DegradationCheckResult } from "../src/types/index.ts";

function makeAudioResult(overrides: Partial<DegradationCheckResult> = {}): DegradationCheckResult {
  return {
    accountId: "acc-1",
    accountName: "test@example.com",
    status: "healthy",
    checkedAtMs: 1_800_000_000_000,
    elapsedMs: 3200,
    model: "gpt-6.3-astra",
    probeMethod: "official_codex_app_server_audio",
    cliReplyPreview: "OK",
    memeMatched: null,
    cliPath: "codex.exe",
    wavHttpStatus: null,
    audioSupported: true,
    wavError: null,
    safetyBufferingHeaderEnabled: null,
    safetyBufferingFasterModel: null,
    sseHasSafetyBuffering: null,
    sseSafetyBufferingValue: null,
    activeLimit: null,
    responseModel: "gpt-6.3-astra",
    summary: "满血 gpt-6.3-astra（官方原生音频通道）：支持 localAudio 输入，回复「OK」",
    error: null,
    ...overrides,
  };
}

test("describes official app-server native audio healthy evidence cleanly", () => {
  const res = makeAudioResult();
  assert.equal(getDegradationBadgeMeta(res, false).label, "Astra 满血");
  assert.match(describeDegradationEvidence(res), /官方原生音频通道 · 支持 localAudio 输入/);
  const tooltip = formatDegradationTooltip(res);
  assert.match(tooltip, /app-server 原生音频（零三方 HTTP）/);
  assert.match(tooltip, /支持 localAudio 音频输入/);
});

test("describes official app-server native audio degraded evidence accurately", () => {
  const res = makeAudioResult({
    status: "degraded",
    audioSupported: false,
    cliReplyPreview: null,
    wavError: "Audio input is not supported by this model.",
    summary: "已降智（官方原生音频通道）：模型拒绝音频输入 (Audio input is not supported)",
  });
  assert.equal(getDegradationBadgeMeta(res, false).label, "疑似降智");
  assert.equal(getDegradationBadgeMeta(res, true).label, "检测中…");
  assert.match(describeDegradationEvidence(res), /拒绝音频输入/);
  assert.match(describeDegradationEvidence(res), /Audio input is not supported/);
});

test("remains backward-compatible with legacy cached WAV results", () => {
  const legacy: DegradationCheckResult = {
    accountId: "acc-legacy",
    accountName: "legacy@example.com",
    status: "healthy",
    checkedAtMs: 1_800_000_000_000,
    elapsedMs: 2450,
    model: "gpt-6.3-astra",
    wavHttpStatus: 200,
    audioSupported: true,
    wavError: null,
    safetyBufferingHeaderEnabled: true,
    safetyBufferingFasterModel: "gpt-6-luna",
    sseHasSafetyBuffering: true,
    sseSafetyBufferingValue: false,
    activeLimit: "premium",
    responseModel: "gpt-6.3-astra",
    summary: "legacy",
    error: null,
  };
  assert.equal(describeWavProbe(legacy), "HTTP 200 支持音频");
  assert.equal(describeSafetyBufferingProbe(legacy), "Header=true (gpt-6-luna) · SSE=false");
  assert.match(describeDegradationEvidence(legacy), /旧版记录/);
});

test("formats relative check timestamps in Chinese", () => {
  const now = 1_800_000_000_000;
  assert.equal(formatDegradationRelativeTime(now - 3_000, now), "刚刚");
  assert.equal(formatDegradationRelativeTime(now - 35_000, now), "35秒前");
  assert.equal(formatDegradationRelativeTime(now - 12 * 60_000, now), "12分钟前");
  assert.equal(formatDegradationRelativeTime(now - 2 * 3600_000, now), "2小时前");
});
