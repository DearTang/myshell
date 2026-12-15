// MCP 活动的纯数据层：合并 running→完成两条记录、环形裁剪、通道/分组文案。
//
// 为什么单独成模块：记录来自 MCP 服务器的 `mcp_activity` IPC，面板只负责
// 渲染；合并规则（同一 operation_id 的后一条不覆盖前一条的缺失字段）和
// 裁剪必须可单测，且测试不该把整个 Pinia store / localStorage 拉起来。

import type { ConnectionConfig } from "../api";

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
  /** timed_out / cancelled / unknown 来自任务终态，比笼统的 failed 更好分支。 */
  status: "running" | "succeeded" | "failed" | "timed_out" | "cancelled" | "unknown";
  /** MCP 服务器进程 id：不同 AI 会话各自独立，0 = 旧版未上报。 */
  clientPid: number;
  /** MCP 服务器实例唯一 id：同一连接下多 MCP 进程精确隔离的主键。 */
  clientInstanceId?: string;
  /** 输入摘要（命令解 base64 并脱敏后的预览）。 */
  detail?: string;
  /** 结果摘要（stdout 开头或错误文本）。 */
  result?: string;
  /** stdout / stderr 分块预览：失败时用户能分清输出与失败原因。 */
  stdout?: string;
  stderr?: string;
  /** 失败原因（不含 stdout/stderr）。 */
  error?: string;
  /** 完整输出文件路径（任务落盘位置，展开时可复制）。 */
  outputFile?: string;
  /** 机器可读的失败分类与建议动作（面板直接展示，便于用户判断）。 */
  errorKind?: string;
  hint?: string;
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

/** 通道的人类可读标签：只有上传/下载传输与显式 pipe 标「后台执行」。 */
export function channelLabel(channel: string): string {
  switch (channel) {
    case "gui":
      return "终端可见";
    case "console":
      return "界面控制台";
    case "background":
      return "后台执行";
    case "pipe":
    case "exec_channel":
      return "后台执行";
    case "headless_fallback":
      return "降级后台";
    case "foreground":
      return "前台展示";
    case "headless":
      // 旧版记录（仅内存，重启即清）；不再产生，兼容保留。
      return "前台展示";
    default:
      return channel || "未知通道";
  }
}

/** MCP 客户端进程的分组标签。0 表示旧版 MCP 没上报 pid。 */
export function clientProcessLabel(clientPid: number): string {
  return clientPid > 0 ? `MCP 会话 #${clientPid}` : "旧版 MCP 会话";
}

/**
 * 面板排序：运行中置顶，其余按最近更新降序。
 *
 * 不再按 MCP 进程分组：同一连接上的多次调用属于同一条工作流，按进程切开
 * 会把一次任务拆成几段互不相邻的记录（用户看到的就是「对话不连贯」）。
 * 进程身份降级为每行上的徽标，由 `clientProcessLabel` 渲染。
 */
export function sortMcpActivity(log: readonly McpActivityEntry[]): McpActivityEntry[] {
  return [...log].sort((a, b) => {
    if ((a.status === "running") !== (b.status === "running")) {
      return a.status === "running" ? -1 : 1;
    }
    return b.updatedAt - a.updatedAt;
  });
}

/** HH:MM:SS（本地时区）。无效/缺失时间返回空串。 */
export function formatActivityClock(ts?: number): string {
  if (!ts || !Number.isFinite(ts)) return "";
  const d = new Date(ts);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
}

/** 判定一条 MCP 调用记录是否归属于指定 MCP 专属会话（连接 + 实例精确隔离）。 */
export function matchesMcpSession(
  entry: Pick<McpActivityEntry, "connectionId" | "connectionName" | "clientPid" | "clientInstanceId">,
  target: {
    connectionId?: string;
    connectionName?: string;
    clientInstanceId?: string;
    clientPid?: number;
  },
): boolean {
  const connMatch = target.connectionId
    ? entry.connectionId === target.connectionId
    : !!target.connectionName && entry.connectionName === target.connectionName;
  if (!connMatch) return false;

  if (target.clientInstanceId) {
    if (entry.clientInstanceId) return entry.clientInstanceId === target.clientInstanceId;
    if (target.clientPid && target.clientPid > 0 && entry.clientPid > 0) {
      return entry.clientPid === target.clientPid;
    }
    return false;
  }
  if (target.clientPid && target.clientPid > 0) {
    return entry.clientPid === target.clientPid;
  }
  // 旧版无实例/无 PID 的孤儿 MCP 标签：回退展示该连接的全部旧版/无主记录。
  return true;
}

/** 归属解析用到的连接字段（结构化参数，纯逻辑层不依赖 store）。 */
export type ActivityConnection = Pick<
  ConnectionConfig,
  "id" | "name" | "host" | "group_path" | "conn_type"
>;

/** 同一台机器存了 ssh / sftp 两条时，这些工具实际执行的是 sftp 那条
 *  （与 myshell-mcp.rs 里各工具调用的 resolve_via_gui_sftp 对应）。 */
const SFTP_FIRST_TOOLS = new Set([
  "ssh_write_text",
  "transfer_preflight",
  "upload_project",
  "download_project",
]);

/**
 * 把 MCP 上报的原始连接参数解析成连接表里的那一条。
 *
 * MCP 的 mcp_activity 带的是调用方传入的原文（连接名 / 分组路径 / IP），而工具
 * 真正执行时走的是 main.rs `ipc_connection_metadata` 的三步匹配。顺序必须一致，
 * 否则按 IP 或分组路径调用的记录归不到任何连接，在所有连接的记录面板里都看不到。
 * 恰好一条才归属；有歧义时不猜。
 */
export function resolveActivityConnection<T extends ActivityConnection>(
  connections: readonly T[],
  query: string,
  tool = "",
): T | undefined {
  const q = query.trim();
  if (!q) return undefined;
  const pathOf = (c: ActivityConnection): string =>
    `${(c.group_path ?? "").replace(/\/+$/, "")}/${c.name}`;
  const passes = [
    connections.filter((c) => c.id === q || c.name === q),
    connections.filter((c) => pathOf(c) === q),
    connections.filter((c) => c.host.toLowerCase() === q.toLowerCase()),
  ];
  for (const hits of passes) {
    if (hits.length === 1) return hits[0];
    if (hits.length > 1) {
      const prefer = tool.startsWith("sftp_") || SFTP_FIRST_TOOLS.has(tool) ? "sftp" : "ssh";
      const typed = hits.filter((c) => (c.conn_type ?? "ssh") === prefer);
      return typed.length === 1 ? typed[0] : undefined;
    }
  }
  return undefined;
}
