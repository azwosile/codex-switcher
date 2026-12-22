import assert from "node:assert/strict";
import test from "node:test";
import {
  DEFAULT_QUIET_ACTIVE_ONLY_POLLING,
  FULL_USAGE_CONCURRENCY,
  FULL_USAGE_POLL_INTERVAL_MS,
  QUIET_USAGE_CONCURRENCY,
  QUIET_USAGE_POLL_INTERVAL_MS,
  getUsagePollingConcurrency,
  getUsagePollingIntervalMs,
  selectAccountsForPolling,
  shouldAutoPollBackground,
  shouldAutoPollResetCredits,
} from "../src/lib/quietPolling.ts";

test("quiet active-only polling defaults to enabled", () => {
  assert.equal(DEFAULT_QUIET_ACTIVE_ONLY_POLLING, true);
});

test("selectAccountsForPolling returns only the active account in quiet mode", () => {
  const accounts = [
    { id: "a", is_active: false },
    { id: "b", is_active: true },
    { id: "c", is_active: false },
  ];

  assert.deepEqual(
    selectAccountsForPolling(accounts, true).map((a) => a.id),
    ["b"]
  );
  assert.deepEqual(
    selectAccountsForPolling(accounts, false).map((a) => a.id),
    ["a", "b", "c"]
  );
});

test("selectAccountsForPolling returns empty array in quiet mode when no account is active", () => {
  const accounts = [
    { id: "a", is_active: false },
    { id: "b", is_active: false },
  ];

  assert.deepEqual(selectAccountsForPolling(accounts, true), []);
});

test("quiet mode disables all automatic background HTTP polling and reset-credit sweeps", () => {
  assert.equal(shouldAutoPollBackground(true), false);
  assert.equal(shouldAutoPollBackground(false), true);
  assert.equal(shouldAutoPollResetCredits(true, true), false);
  assert.equal(shouldAutoPollResetCredits(false, true), false);
  assert.equal(shouldAutoPollResetCredits(true, false), true);
  assert.equal(shouldAutoPollResetCredits(false, false), true);
});

test("quiet mode lowers polling concurrency to 1 and slows interval to 120s", () => {
  assert.equal(getUsagePollingConcurrency(true), QUIET_USAGE_CONCURRENCY);
  assert.equal(getUsagePollingConcurrency(false), FULL_USAGE_CONCURRENCY);
  assert.equal(getUsagePollingIntervalMs(true), QUIET_USAGE_POLL_INTERVAL_MS);
  assert.equal(getUsagePollingIntervalMs(false), FULL_USAGE_POLL_INTERVAL_MS);
});
