import { describe, expect, it } from "vitest";
import { MCP_PRESENCE_GRACE_MS, shouldDeferAutoLock } from "./autoLock";

const NOW = 1_700_000_000_000;
const TIMEOUT = 60_000;

describe("shouldDeferAutoLock", () => {
  it("用户活动未超时：推迟锁定", () => {
    expect(
      shouldDeferAutoLock({
        lastActivityAt: NOW - 1_000,
        presenceMs: 0,
        now: NOW,
        timeoutMs: TIMEOUT,
      }),
    ).toBe(true);
  });

  it("活动已超时但 MCP 心跳在窗口内：推迟锁定", () => {
    expect(
      shouldDeferAutoLock({
        lastActivityAt: NOW - TIMEOUT - 1,
        presenceMs: NOW - 30_000,
        now: NOW,
        timeoutMs: TIMEOUT,
      }),
    ).toBe(true);
  });

  it("心跳过期且活动超时：允许锁定", () => {
    expect(
      shouldDeferAutoLock({
        lastActivityAt: NOW - TIMEOUT - 1,
        presenceMs: NOW - MCP_PRESENCE_GRACE_MS - 1,
        now: NOW,
        timeoutMs: TIMEOUT,
      }),
    ).toBe(false);
  });

  it("从未收到心跳（0）：不豁免", () => {
    expect(
      shouldDeferAutoLock({
        lastActivityAt: NOW - TIMEOUT - 1,
        presenceMs: 0,
        now: NOW,
        timeoutMs: TIMEOUT,
      }),
    ).toBe(false);
  });
});
