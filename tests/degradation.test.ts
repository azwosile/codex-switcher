import assert from "node:assert/strict";
import test from "node:test";
import {
  describeSafetyBufferingProbe,
  describeWavProbe,
  formatDegradationRelativeTime,
  formatDegradationTooltip,
  getDegradationBadgeMeta,
} from "../src/lib/degradation.ts";
import type { DegradationCheckResult } from "../src/types/index.ts";

function makeResult(overrides: Partial<DegradationCheckResult> = {}): DegradationCheckResult {
  return {
    accountId: "acc-1",
    accountName: "test@example.com",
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
    summary: "满血 gpt-6.3-astra：WAV 音频支持正常，安全缓冲头与 SSE 首帧完整",
    error: null,
    ...overrides,
  };
}

test("describes healthy two-probe evidence cleanly", () => {
  const res = makeResult();
  assert.equal(describeWavProbe(res), "HTTP 200 支持音频");
  assert.equal(
    describeSafetyBufferingProbe(res),
    "Header=true (gpt-6-luna) · SSE=false"
  );
  assert.equal(getDegradationBadgeMeta(res, false).label, "Astra 满血");
  const tooltip = formatDegradationTooltip(res);
  assert.match(tooltip, /HTTP 200 支持音频/);
  assert.match(tooltip, /gpt-6-luna/);
});

test("describes degraded evidence and badge state accurately", () => {
  const res = makeResult({
    status: "degraded",
    wavHttpStatus: 400,
    audioSupported: false,
    wavError: "Audio input is not supported by this model.",
    safetyBufferingHeaderEnabled: false,
    safetyBufferingFasterModel: null,
    sseHasSafetyBuffering: false,
    sseSafetyBufferingValue: null,
    summary: "已降智：WAV 音频被拒，且安全缓冲响应头与 SSE safety_buffering 字段均缺失",
  });
  assert.equal(describeWavProbe(res), "HTTP 400 不支持音频");
  assert.equal(describeSafetyBufferingProbe(res), "Header 缺失 · SSE 缺失");
  assert.equal(getDegradationBadgeMeta(res, false).label, "疑似降智");
  assert.equal(getDegradationBadgeMeta(res, true).label, "检测中…");
});

test("formats relative check timestamps in Chinese", () => {
  const now = 1_800_000_000_000;
  assert.equal(formatDegradationRelativeTime(now - 3_000, now), "刚刚");
  assert.equal(formatDegradationRelativeTime(now - 35_000, now), "35秒前");
  assert.equal(formatDegradationRelativeTime(now - 12 * 60_000, now), "12分钟前");
  assert.equal(formatDegradationRelativeTime(now - 2 * 3600_000, now), "2小时前");
});
