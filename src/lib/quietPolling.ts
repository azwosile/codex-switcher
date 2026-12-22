export const QUIET_POLLING_STORAGE_KEY = "codex-switcher-quiet-active-only-polling";
export const DEFAULT_QUIET_ACTIVE_ONLY_POLLING = true;
export const QUIET_USAGE_POLL_INTERVAL_MS = 120_000;
export const FULL_USAGE_POLL_INTERVAL_MS = 60_000;
export const QUIET_USAGE_CONCURRENCY = 1;
export const FULL_USAGE_CONCURRENCY = 10;

export function readQuietPollingFallback(): boolean {
  if (typeof window === "undefined") return DEFAULT_QUIET_ACTIVE_ONLY_POLLING;
  try {
    const raw = window.localStorage.getItem(QUIET_POLLING_STORAGE_KEY);
    if (raw === "0" || raw === "false") return false;
    if (raw === "1" || raw === "true") return true;
  } catch {
    // Ignore storage access errors and stay on the safe default.
  }
  return DEFAULT_QUIET_ACTIVE_ONLY_POLLING;
}

export function writeQuietPollingFallback(enabled: boolean): void {
  if (typeof window === "undefined") return;
  try {
    window.localStorage.setItem(QUIET_POLLING_STORAGE_KEY, enabled ? "1" : "0");
  } catch {
    // Ignore storage access errors; backend persistence remains the source of truth.
  }
}

export function selectAccountsForPolling<T extends { is_active: boolean }>(
  accounts: readonly T[],
  quietActiveOnly: boolean
): T[] {
  if (!quietActiveOnly) {
    return [...accounts];
  }
  return accounts.filter((account) => account.is_active);
}

/**
 * In quiet anti-risk mode, zero automatic background HTTP polling runs
 * (no periodic wham/usage, accounts/check, profiles/me, reset-credits, or warmup).
 */
export function shouldAutoPollBackground(quietActiveOnly: boolean): boolean {
  return !quietActiveOnly;
}

export function shouldAutoPollResetCredits(
  _isActive: boolean,
  quietActiveOnly: boolean
): boolean {
  return !quietActiveOnly;
}

export function getUsagePollingConcurrency(quietActiveOnly: boolean): number {
  return quietActiveOnly ? QUIET_USAGE_CONCURRENCY : FULL_USAGE_CONCURRENCY;
}

export function getUsagePollingIntervalMs(quietActiveOnly: boolean): number {
  return quietActiveOnly ? QUIET_USAGE_POLL_INTERVAL_MS : FULL_USAGE_POLL_INTERVAL_MS;
}
