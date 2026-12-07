// MCP 活动的纯数据层：合并 running→完成两条记录、环形裁剪、通道/分组文案。
//
// 为什么单独成模块：记录来自 MCP 服务器的 `mcp_activity` IPC，面板只负责
// 渲染；合并规则（同一 operation_id 的后一条不覆盖前一条的缺失字段）和
// 裁剪必须可单测，且测试不该把整个 Pinia store / localStorage 拉起来。

/** 保留的最近记录条数。只存在内存里，GUI 进程结束即清空。 */
export const MCP_ACTIVITY_LIMIT = 200;

/** 一次 MCP 工具调用在 GUI 里的可见记录。 */
export interface McpActivityEntry {
  operationId: string;
  connectionId: string;
  connectionName: string;
  tool: string;
  /** gui = 可见终端；pipe/headless = 后台执行；headless_fallback = 降级后台。 */
  channel: string;
  status: "running" | "succeeded" | "failed";
  /** MCP 服务器进程 id：不同 AI 会话各自独立，面板按它分组；0 = 旧版未上报。 */
  clientPid: number;
  /** 输入摘要（命令解 base64 并脱敏后的预览）。 */
  detail?: string;
  /** 结果摘要（stdout 开头或错误文本）。 */
  result?: string;
  error?: string;
  exitCode?: number | null;
  durationMs?: number;
  /** MCP 侧开始执行的 epoch 毫秒。 */
  startedAt?: number;
  /** GUI 收到/更新这条记录的本地时刻。 */
  updatedAt: number;
}

/** 按 operationId 合并：运行中的入口在完成时原地更新，而不是留下两条。 */
export function upsertMcpActivity(
  log: readonly McpActivityEntry[],
  entry: McpActivityEntry,
): McpActivityEntry[] {
  const idx = log.findIndex((item) => item.operationId === entry.operationId);
  if (idx < 0) return [entry, ...log].slice(0, MCP_ACTIVITY_LIMIT);
  const merged: McpActivityEntry = { ...log[idx] };
  // 后到的记录里缺失（undefined）的字段不覆盖先到的值。
  const writable = merged as unknown as Record<string, unknown>;
  for (const key of Object.keys(entry) as (keyof McpActivityEntry)[]) {
    if (entry[key] !== undefined) writable[key] = entry[key];
  }
  const next = log.slice();
  next[idx] = merged;
  return next;
}

/** 通道的人类可读标签，明确回答「终端里为什么看不到」。 */
export function channelLabel(channel: string): string {
  switch (channel) {
    case "gui":
      return "终端可见";
    case "pipe":
    case "exec_channel":
      return "后台执行";
    case "headless_fallback":
      return "降级后台";
    case "headless":
      return "后台执行";
    default:
      return channel || "未知通道";
  }
}

/** MCP 客户端进程的分组标签。0 表示旧版 MCP 没上报 pid。 */
export function clientProcessLabel(clientPid: number): string {
  return clientPid > 0 ? `MCP 会话 #${clientPid}` : "旧版 MCP 会话";
}

/** 面板分组：同一 MCP 进程的调用放在一起，运行中的组排最前。 */
export interface McpActivityGroup {
  clientPid: number;
  label: string;
  entries: McpActivityEntry[];
}

export function groupMcpActivity(log: readonly McpActivityEntry[]): McpActivityGroup[] {
  const groups = new Map<number, McpActivityEntry[]>();
  for (const entry of log) {
    const list = groups.get(entry.clientPid);
    if (list) list.push(entry);
    else groups.set(entry.clientPid, [entry]);
  }
  const result: McpActivityGroup[] = Array.from(groups, ([clientPid, entries]) => ({
    clientPid,
    label: clientProcessLabel(clientPid),
    entries,
  }));
  const hasRunning = (g: McpActivityGroup) => g.entries.some((e) => e.status === "running");
  result.sort((a, b) => {
    const ar = hasRunning(a) ? 0 : 1;
    const br = hasRunning(b) ? 0 : 1;
    if (ar !== br) return ar - br;
    const at = Math.max(...a.entries.map((e) => e.updatedAt));
    const bt = Math.max(...b.entries.map((e) => e.updatedAt));
    return bt - at;
  });
  return result;
}

/** HH:MM:SS（本地时区）。无效/缺失时间返回空串。 */
export function formatActivityClock(ts?: number): string {
  if (!ts || !Number.isFinite(ts)) return "";
  const d = new Date(ts);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
}
