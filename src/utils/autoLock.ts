// 空闲自动锁的判定纯函数：把「用户刚有活动」与「MCP 客户端在线」两个豁免
// 条件从定时器/网络查询里拆出来，便于单测。
//
// MCP 心跳每 30 秒一次；90 秒窗口容忍两次丢包/调度延迟。窗口过期即视为
// 客户端已退出，恢复正常的空闲锁定。

/** MCP 心跳的信任窗口（毫秒）。 */
export const MCP_PRESENCE_GRACE_MS = 90_000;

export interface AutoLockDecisionInput {
  /** 最近一次用户活动（墙钟毫秒）。 */
  lastActivityAt: number;
  /** 最近一次 MCP 心跳（epoch 毫秒）；0 = 从未收到。 */
  presenceMs: number;
  /** 当前时刻（毫秒）。 */
  now: number;
  /** 自动锁定阈值（毫秒）。 */
  timeoutMs: number;
  /** 心跳信任窗口，默认 90 秒。 */
  graceMs?: number;
}

/** true = 本轮锁定时点应推迟（用户刚活动过，或 MCP 在线）；false = 可以锁。 */
export function shouldDeferAutoLock(input: AutoLockDecisionInput): boolean {
  const { lastActivityAt, presenceMs, now, timeoutMs } = input;
  const graceMs = input.graceMs ?? MCP_PRESENCE_GRACE_MS;
  if (now - lastActivityAt < timeoutMs) return true;
  return presenceMs > 0 && now - presenceMs < graceMs;
}
