import type { DegradationCheckResult, DegradationMonitorState } from "../types";

export const DEGRADATION_CHECK_STARTED_EVENT = "degradation-check-started";
export const DEGRADATION_CHECK_FINISHED_EVENT = "degradation-check-finished";
export const DEGRADATION_ALERT_EVENT = "degradation-alert";
export const DEGRADATION_STATE_CHANGED_EVENT = "degradation-state-changed";

export const DEFAULT_DEGRADATION_INTERVAL_MINUTES = 20;

export const INITIAL_DEGRADATION_MONITOR_STATE: DegradationMonitorState = {
  autoCheckEnabled: false,
  intervalMinutes: DEFAULT_DEGRADATION_INTERVAL_MINUTES,
  results: {},
};

export interface DegradationCheckStartedPayload {
  accountId: string;
  trigger: "manual" | "auto";
}

export interface DegradationCheckFinishedPayload {
  result: DegradationCheckResult;
  trigger: "manual" | "auto";
}

export interface DegradationAlertPayload {
  result: DegradationCheckResult;
  trigger: "manual" | "auto";
}

export function formatDegradationRelativeTime(
  checkedAtMs: number,
  nowMs: number = Date.now()
): string {
  const diffSec = Math.max(0, Math.floor((nowMs - checkedAtMs) / 1000));
  if (diffSec < 10) return "刚刚";
  if (diffSec < 60) return `${diffSec}秒前`;
  const diffMin = Math.floor(diffSec / 60);
  if (diffMin < 60) return `${diffMin}分钟前`;
  const diffHour = Math.floor(diffMin / 60);
  if (diffHour < 24) return `${diffHour}小时前`;
  return new Date(checkedAtMs).toLocaleDateString();
}

export function formatDegradationClockTime(checkedAtMs: number): string {
  return new Date(checkedAtMs).toLocaleTimeString([], {
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
  });
}

export function describeWavProbe(result: DegradationCheckResult): string {
  if (result.audioSupported === true) {
    return `HTTP ${result.wavHttpStatus ?? 200} 支持音频`;
  }
  if (result.audioSupported === false) {
    return `HTTP ${result.wavHttpStatus ?? 400} 不支持音频`;
  }
  if (result.wavHttpStatus !== null) {
    return `HTTP ${result.wavHttpStatus}`;
  }
  return "未完成";
}

export function describeSafetyBufferingProbe(result: DegradationCheckResult): string {
  const headerPart =
    result.safetyBufferingHeaderEnabled === true
      ? result.safetyBufferingFasterModel
        ? `Header=true (${result.safetyBufferingFasterModel})`
        : "Header=true"
      : result.safetyBufferingHeaderEnabled === false
        ? "Header 缺失"
        : "Header 未检";

  const ssePart =
    result.sseHasSafetyBuffering === true
      ? `SSE=${String(result.sseSafetyBufferingValue ?? "有")}`
      : result.sseHasSafetyBuffering === false
        ? "SSE 缺失"
        : "SSE 未检";

  return `${headerPart} · ${ssePart}`;
}

export function isOfficialAudioProbe(result: DegradationCheckResult): boolean {
  return result.probeMethod === "official_codex_app_server_audio";
}

export function isOfficialCliProbe(result: DegradationCheckResult): boolean {
  return (
    isOfficialAudioProbe(result) ||
    result.probeMethod === "official_codex_cli" ||
    (result.memeMatched !== undefined && result.memeMatched !== null) ||
    Boolean(result.cliReplyPreview)
  );
}

export function describeDegradationEvidence(result: DegradationCheckResult): string {
  if (result.status === "error" || result.status === "unsupported") {
    return result.summary;
  }

  if (isOfficialAudioProbe(result)) {
    if (result.audioSupported === true) {
      const replyPart = result.cliReplyPreview ? ` · 回复「${result.cliReplyPreview}」` : "";
      return `官方原生音频通道 · 支持 localAudio 输入${replyPart}`;
    }
    if (result.audioSupported === false) {
      return `官方原生音频通道 · 拒绝音频输入 (${result.wavError ?? "Audio input is not supported"})`;
    }
    return result.summary;
  }

  if (isOfficialCliProbe(result)) {
    const replyPart = result.cliReplyPreview ? `「${result.cliReplyPreview}」` : "";
    if (result.memeMatched === true) {
      return `官方 CLI 纯文本 · 接梗成功${replyPart}`;
    }
    if (result.memeMatched === false) {
      return `官方 CLI 纯文本 · 未接上「大狗叫」${replyPart ? ` · 回复${replyPart}` : ""}`;
    }
    return result.summary;
  }

  // Backward-compatible display for cached results written before safe CLI mode
  return `旧版记录 · WAV: ${describeWavProbe(result)} · 安全缓冲: ${describeSafetyBufferingProbe(result)}`;
}

export function formatDegradationTooltip(result: DegradationCheckResult): string {
  if (isOfficialAudioProbe(result)) {
    const audioLine =
      result.audioSupported === true
        ? "支持 localAudio 音频输入（满血）"
        : result.audioSupported === false
          ? `拒绝音频输入（${result.wavError ?? "Audio input is not supported"}）`
          : "未完成";
    const lines = [
      `方式: 官方 ${result.cliPath ?? "codex.exe"} app-server 原生音频（零三方 HTTP）`,
      `模型: ${result.model} (${(result.elapsedMs / 1000).toFixed(1)}s)`,
      `音频: ${audioLine}`,
    ];
    if (result.cliReplyPreview) {
      lines.push(`回复: ${result.cliReplyPreview}`);
    }
    lines.push(`结论: ${result.summary}`);
    lines.push(`时间: ${formatDegradationClockTime(result.checkedAtMs)}`);
    return lines.join("\n");
  }

  if (isOfficialCliProbe(result)) {
    const lines = [
      `方式: 官方 ${result.cliPath ?? "codex"} 纯文本（零 WAV 探针）`,
      `模型: ${result.model} (${(result.elapsedMs / 1000).toFixed(1)}s)`,
    ];
    if (result.cliReplyPreview) {
      lines.push(`回复: ${result.cliReplyPreview}`);
    }
    lines.push(`结论: ${result.summary}`);
    lines.push(`时间: ${formatDegradationClockTime(result.checkedAtMs)}`);
    return lines.join("\n");
  }

  const lines = [
    `模型: ${result.model} (${(result.elapsedMs / 1000).toFixed(1)}s)`,
    `① 静音 WAV: ${describeWavProbe(result)}`,
    `② 安全缓冲: ${describeSafetyBufferingProbe(result)}`,
    `结论: ${result.summary}`,
    `时间: ${formatDegradationClockTime(result.checkedAtMs)}`,
  ];
  if (result.activeLimit) {
    lines.splice(3, 0, `通道: ${result.activeLimit}`);
  }
  return lines.join("\n");
}

export interface DegradationBadgeMeta {
  label: string;
  badgeClassName: string;
  dotClassName: string;
}

export function getDegradationBadgeMeta(
  result: DegradationCheckResult | undefined,
  checking: boolean
): DegradationBadgeMeta {
  if (checking) {
    return {
      label: "检测中…",
      badgeClassName:
        "bg-sky-50 text-sky-700 border-sky-200 dark:bg-sky-900/30 dark:text-sky-300 dark:border-sky-700",
      dotClassName: "bg-sky-500 animate-pulse",
    };
  }
  if (!result) {
    return {
      label: "未检测",
      badgeClassName:
        "bg-gray-50 text-gray-500 border-gray-200 dark:bg-gray-800 dark:text-gray-400 dark:border-gray-700",
      dotClassName: "bg-gray-400",
    };
  }
  switch (result.status) {
    case "healthy":
      return {
        label: "Astra 满血",
        badgeClassName:
          "bg-emerald-50 text-emerald-700 border-emerald-200 dark:bg-emerald-900/30 dark:text-emerald-300 dark:border-emerald-700",
        dotClassName: "bg-emerald-500",
      };
    case "degraded":
      return {
        label: "疑似降智",
        badgeClassName:
          "bg-red-50 text-red-700 border-red-300 dark:bg-red-900/35 dark:text-red-300 dark:border-red-700",
        dotClassName: "bg-red-500 animate-pulse",
      };
    case "unsupported":
      return {
        label: "不支持检测",
        badgeClassName:
          "bg-gray-50 text-gray-500 border-gray-200 dark:bg-gray-800 dark:text-gray-400 dark:border-gray-700",
        dotClassName: "bg-gray-400",
      };
    case "error":
    default:
      return {
        label: "检测异常",
        badgeClassName:
          "bg-amber-50 text-amber-700 border-amber-200 dark:bg-amber-900/30 dark:text-amber-300 dark:border-amber-700",
        dotClassName: "bg-amber-500",
      };
  }
}
