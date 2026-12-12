// 会话域：标签页编排 + 连接生命周期 + 广播组 + xterm 注册表。
// 逻辑从旧 App.tsx 原样移植（语义与注释要点保留），改为响应式单例。
// 关键不变量：tab.id 稳定（重连只换 sessionId，保留 scrollback）。
import { reactive, ref } from "vue";
import type { Terminal } from "@xterm/xterm";
import {
  type ConnectionConfig,
  type SplitPane,
  type Tab,
  sshConnect,
  sshDisconnect,
  localConnect,
  localDisconnect,
  ftpConnect,
  ftpDisconnect,
  telnetConnect,
  telnetDisconnect,
  serialConnect,
  serialDisconnect,
  resetKnownHost,
} from "../api";
import { connectionsStore } from "./connections";
import { ui } from "./ui";
import { disposeSessionAi } from "./sessionAi";

interface SessionsState {
  tabs: Tab[];
  activeTabId: string | null;
  /** 广播组：组内 SSH 终端 tab 的键击互相镜像 */
  broadcastIds: Set<string>;
  /** MCP 后台任务角标：由 mcpTaskBadgeKey(connectionId, instanceId, pid) 索引的
   *  阶段文案（"连接中"/"执行中"…）。只展示在对应 MCP 专属标签页上，绝不污染
   *  用户手工打开的普通标签。 */
  taskBadges: Record<string, string>;
}

export const sessions = reactive<SessionsState>({
  tabs: [],
  activeTabId: null,
  broadcastIds: new Set(),
  taskBadges: {},
});

// ── 广播重复连接提醒（会话级，不持久化） ──
export const broadcastDup = reactive({
  prompt: null as null | { tabId: string; connectionName: string; existingCount: number; initialDontRemind: boolean },
});
export const broadcastDupDismissed = ref(false);
export const broadcastDupDontRemindPref = ref(true);

// ── xterm 实例注册表（非响应式）：AI 面板读取输出/粘贴命令、重连快照用 ──
const terminalRegistry = new Map<string, Terminal>();

export function registerTerminal(sessionId: string, term: Terminal): void {
  terminalRegistry.set(sessionId, term);
}

export function unregisterTerminal(sessionId: string): void {
  terminalRegistry.delete(sessionId);
}

export function getTerminal(sessionId?: string): Terminal | undefined {
  return sessionId ? terminalRegistry.get(sessionId) : undefined;
}

// ── 命令历史刷新回调注册表（非响应式）──
// 2026-10-10：CommandBar 从 TerminalPanel 内部提升到壳层底部行之后，两者不再
// 是父子关系，原来那条 `@register-refresh` 的 emit 直连断了。改走与
// terminalRegistry 对称的注册表：CommandBar 按 connectionId 注册自己的 reload，
// TerminalPanel 录完一条命令后按 connectionId 触发。
// 注意 CommandBar 是**挂载时 + connectionId 变化时**加载历史的，不是开浮层时，
// 所以这条回调是历史列表能立刻出现刚跑过那条命令的唯一机制，不能省。
const historyRefreshers = new Map<string, () => void>();

export function registerHistoryRefresher(connectionId: string, fn: () => void): void {
  historyRefreshers.set(connectionId, fn);
}

export function unregisterHistoryRefresher(connectionId: string): void {
  historyRefreshers.delete(connectionId);
}

export function refreshCommandHistory(connectionId: string): void {
  historyRefreshers.get(connectionId)?.();
}

// ── 会话动作注册表（非响应式）──
// 壳层底部行的命令栏对所有 tab 都可见，但它要触发的动作（当前是「截图」）只有
// 拥有那个 xterm 实例的 TerminalPanel 能做 —— 截图要用它闭包里的 term 与
// 「正在截取」提示状态。TerminalPanel 挂载时注册，卸载时注销；壳层按 sessionId
// 调用。与 terminalRegistry 同一套「会话实例向壳层暴露能力」的思路。
const sessionActions = new Map<string, Map<string, () => void>>();

export function registerSessionAction(sessionId: string, action: string, fn: () => void): void {
  let m = sessionActions.get(sessionId);
  if (!m) {
    m = new Map();
    sessionActions.set(sessionId, m);
  }
  m.set(action, fn);
}

export function unregisterSessionAction(sessionId: string, action: string): void {
  const m = sessionActions.get(sessionId);
  if (!m) return;
  m.delete(action);
  if (m.size === 0) sessionActions.delete(sessionId);
}

export function callSessionAction(sessionId: string | undefined, action: string): void {
  if (!sessionId) return;
  sessionActions.get(sessionId)?.get(action)?.();
}

// ── 终端 cwd 探针注册表（非响应式）──
// SFTP 面板的「同步终端目录」按钮需要拿同一连接活动终端的远端 cwd。
// TerminalPanel 在 setup 时注册自己的 probeRemoteCwd；挂载/重连后旧 sid
// 注销、新 sid 注册，与 terminalRegistry 同一生命周期。
const cwdProbes = new Map<string, () => Promise<string | null>>();

export function registerCwdProbe(sessionId: string, fn: () => Promise<string | null>): void {
  cwdProbes.set(sessionId, fn);
}

export function unregisterCwdProbe(sessionId: string): void {
  cwdProbes.delete(sessionId);
}

export function requestTerminalCwd(sessionId: string | undefined): Promise<string | null> {
  if (!sessionId) return Promise.resolve(null);
  const fn = cwdProbes.get(sessionId);
  return fn ? fn() : Promise.resolve(null);
}

export function getTab(tabId: string): Tab | undefined {
  return sessions.tabs.find((t) => t.id === tabId);
}

export function setActiveTab(tabId: string | null): void {
  sessions.activeTabId = tabId;
}

/** 判定标签是否属于 MCP 专属会话（与普通手工会话严格隔离的唯一事实来源）。 */
export function isMcpTab(tab?: Pick<Tab, "type" | "mcpOwner" | "name"> | null): boolean {
  if (!tab) return false;
  return tab.type === "mcp" || !!tab.mcpOwner || tab.name.endsWith(" · AI");
}

/** 切换指定会话标签的右侧副屏开关（并标记为用户手动操作）。 */
export function toggleTabSidePanel(tabId: string): void {
  const tab = getTab(tabId);
  if (!tab) return;
  patchTab(tabId, {
    sidePanelOpen: !tab.sidePanelOpen,
    sidePanelUserToggled: true,
  });
}

/** 显式设置指定会话标签的右侧副屏开关。 */
export function setTabSidePanel(tabId: string, open: boolean, userAction = true): void {
  const tab = getTab(tabId);
  if (!tab) return;
  patchTab(tabId, {
    sidePanelOpen: open,
    ...(userAction ? { sidePanelUserToggled: true } : {}),
  });
}

/** 生成 MCP 后台任务角标的隔离键：优先按实例 ID，其次按进程 PID，旧版无标识走 legacy。 */
export function mcpTaskBadgeKey(
  connectionId: string,
  clientInstanceId?: string,
  clientPid?: number,
): string {
  if (clientInstanceId) return `${connectionId}:inst:${clientInstanceId}`;
  if (clientPid && clientPid > 0) return `${connectionId}:pid:${clientPid}`;
  return `${connectionId}:legacy`;
}

/** 读取某个标签应展示的 MCP 后台任务角标；普通手工标签永远返回空串。 */
export function getTabTaskBadge(tab: Tab): string {
  if (!isMcpTab(tab) || !tab.connectionId) return "";
  const owner = tab.mcpOwner;
  if (owner?.instanceId) {
    const byInst = sessions.taskBadges[mcpTaskBadgeKey(tab.connectionId, owner.instanceId)];
    if (byInst) return byInst;
  }
  if (owner?.pid && owner.pid > 0) {
    const byPid = sessions.taskBadges[mcpTaskBadgeKey(tab.connectionId, undefined, owner.pid)];
    if (byPid) return byPid;
  }
  return sessions.taskBadges[mcpTaskBadgeKey(tab.connectionId)] || "";
}

/** 把标签移到指定下标（拖拽排序）。越界会夹到有效范围；原地不动直接返回。
 *  顺序变化会被 installSessionPersistence 的 deep watch 捕获并落盘。 */
export function moveTab(tabId: string, toIndex: number): void {
  const from = sessions.tabs.findIndex((t) => t.id === tabId);
  if (from < 0) return;
  const to = Math.max(0, Math.min(sessions.tabs.length - 1, toIndex));
  if (from === to) return;
  const [tab] = sessions.tabs.splice(from, 1);
  sessions.tabs.splice(to, 0, tab);
}

/** 重命名标签（会话级覆盖，不改连接配置里的名称）。空名回退到连接名，
 *  避免出现一个无法辨认的空标签。 */
export function renameTab(tabId: string, name: string): void {
  const tab = sessions.tabs.find((t) => t.id === tabId);
  if (!tab) return;
  const fallback = tab.config?.name ?? tab.name;
  const trimmed = name.trim();
  patchTab(tabId, { name: trimmed || fallback });
}

// ── 终端分屏（同一标签内的第二个 pane） ──
// 主 pane 继续用 Tab 自身的 session 字段；第二个 pane 存在 tab.split 里。
// 广播、MCP 标签复用、命令历史都只认主 pane，分屏会话不参与，避免被当成
// 独立标签重复注册。

function patchSplit(tabId: string, patch: Partial<SplitPane>): void {
  const tab = sessions.tabs.find((t) => t.id === tabId);
  if (!tab?.split) return;
  patchTab(tabId, { split: { ...tab.split, ...patch } });
}

/** 拆出第二个终端 pane，复用当前标签的连接配置新建一个独立 SSH 会话。 */
export async function splitTab(tabId: string, layout: "row" | "column"): Promise<void> {
  const tab = sessions.tabs.find((t) => t.id === tabId);
  if (!tab || tab.type !== "terminal" || tab.connType !== "ssh" || tab.split) return;
  const base = tab.config;
  if (!base) return;
  const config = connectionsStore.connections.find((c) => c.id === base.id) ?? base;
  patchTab(tabId, {
    split: { connectionId: config.id, connType: "ssh", status: "connecting", config },
    splitLayout: layout,
    splitRatio: tab.splitRatio ?? 0.5,
    activePane: "split",
  });
  try {
    const sessionId = await sshConnect(config);
    patchSplit(tabId, { sessionId, status: "connected", errorMessage: undefined });
  } catch (e) {
    patchSplit(tabId, { status: "error", errorMessage: String(e) });
  }
}

/** 关闭分屏：断开会话并把标签恢复为单 pane。 */
export async function closePane(tabId: string): Promise<void> {
  const tab = sessions.tabs.find((t) => t.id === tabId);
  if (!tab?.split) return;
  const sessionId = tab.split.sessionId;
  patchTab(tabId, { split: undefined, splitRatio: undefined, activePane: "main" });
  if (sessionId) {
    try {
      await sshDisconnect(sessionId);
    } catch {
      /* 尽量而为：后端断开是幂等的 */
    }
  }
}

/** 切换活动 pane；底栏与服务器信息条跟随它。 */
export function setActivePane(tabId: string, pane: "main" | "split"): void {
  const tab = sessions.tabs.find((t) => t.id === tabId);
  if (!tab?.split) return;
  patchTab(tabId, { activePane: pane });
}

/** 设置主 pane 占比（0.2–0.8），供分隔条拖拽使用。 */
export function setSplitRatio(tabId: string, ratio: number): void {
  const tab = sessions.tabs.find((t) => t.id === tabId);
  if (!tab?.split) return;
  patchTab(tabId, { splitRatio: Math.min(0.8, Math.max(0.2, ratio)) });
}

/** 分屏 pane 掉线：只标记它自己，不影响主 pane 的自动重连策略。 */
export function markSplitDisconnected(tabId: string): void {
  patchSplit(tabId, { status: "disconnected" });
}

/** 清掉分屏 pane 已消费的重连快照。 */
export function clearSplitReconnectSnapshot(tabId: string): void {
  patchSplit(tabId, { reconnectSnapshot: undefined });
}

/** 重连分屏 pane（重新拨号并替换 sessionId）。 */
export async function reconnectSplit(tabId: string): Promise<void> {
  const tab = sessions.tabs.find((t) => t.id === tabId);
  if (!tab?.split) return;
  const config =
    connectionsStore.connections.find((c) => c.id === tab.split!.connectionId) ??
    tab.split!.config;
  if (!config) return;
  // 与 reconnectOne 对称：先用旧会话抓快照，新 xterm 挂载时消费。
  const snapshot = tab.split.sessionId
    ? scrollbackSnapshot(tab.split.sessionId)
    : undefined;
  if (tab.split.sessionId) {
    try {
      await sshDisconnect(tab.split.sessionId);
    } catch {
      /* 旧会话可能已死 */
    }
  }
  patchSplit(tabId, {
    sessionId: undefined,
    status: "connecting",
    errorMessage: undefined,
    reconnectSnapshot: snapshot,
  });
  try {
    const sessionId = await sshConnect(config);
    patchSplit(tabId, { sessionId, status: "connected" });
  } catch (e) {
    patchSplit(tabId, { status: "error", errorMessage: String(e) });
  }
}

/** 清掉已消费的重连快照，避免后续重挂载重复写入。 */
export function clearReconnectSnapshot(tabId: string): void {
  patchTab(tabId, { reconnectSnapshot: undefined });
}

function patchTab(tabId: string, patch: Partial<Tab>): void {
  const idx = sessions.tabs.findIndex((t) => t.id === tabId);
  if (idx >= 0) sessions.tabs[idx] = { ...sessions.tabs[idx], ...patch };
}

// ── 连接生命周期 ──

/** 为纯后台 MCP 调用创建轻量专属会话标签（不建立 SSH PTY 连接，也不抢占
 *  用户当前的活动标签；仅当窗口没有任何活动标签时占位）。 */
export function openMcpSessionTab(
  config: ConnectionConfig,
  owner?: { pid: number; instanceId: string },
  options?: { openPanel?: boolean },
): Tab {
  const baseName = config.name?.trim() || `${config.username}@${config.host}`;
  const name = baseName.endsWith(" · AI") ? baseName : `${baseName} · AI`;
  const newTabId = `tab-mcp-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
  const newTab: Tab = {
    id: newTabId,
    name,
    type: "mcp",
    connType: config.conn_type ?? "ssh",
    connectionId: config.id,
    status: "connected",
    config,
    ...(owner && owner.pid > 0 && owner.instanceId ? { mcpOwner: owner } : {}),
    sidePanelOpen: options?.openPanel === true,
  };
  sessions.tabs.push(newTab);
  if (sessions.activeTabId === null) sessions.activeTabId = newTabId;
  return newTab;
}

async function connectTerminalSession(
  connType: ConnectionConfig["conn_type"],
  config: ConnectionConfig,
): Promise<string> {
  switch (connType) {
    case "local":
      return await localConnect(config);
    case "telnet":
      return await telnetConnect(config);
    case "serial":
      return await serialConnect(config);
    default:
      return await sshConnect(config);
  }
}

async function disconnectTerminalSession(
  connType: ConnectionConfig["conn_type"],
  sessionId: string,
): Promise<void> {
  switch (connType) {
    case "local":
      await localDisconnect(sessionId);
      return;
    case "telnet":
      await telnetDisconnect(sessionId);
      return;
    case "serial":
      await serialDisconnect(sessionId);
      return;
    default:
      await sshDisconnect(sessionId);
  }
}

/** 将一个轻量 MCP 会话标签原地升级为可见终端标签并建立 SSH 连接。
 *  保持 tab.id / mcpOwner / sidePanelOpen 等会话态不变，避免记录与面板闪断。
 *  若标签已是已连接终端则幂等返回；若拨号期间标签被关闭则立刻断开新建会话防泄漏。 */
export async function upgradeMcpTabToTerminal(
  tabId: string,
  config: ConnectionConfig,
): Promise<boolean> {
  const tab = getTab(tabId);
  if (!tab) return false;
  if (tab.type === "terminal" && tab.status === "connected" && tab.sessionId) {
    return true;
  }
  const connType = config.conn_type ?? "ssh";
  patchTab(tabId, {
    type: "terminal",
    connType,
    config,
    status: "connecting",
    errorMessage: undefined,
    hostKeyMismatch: undefined,
  });
  try {
    const sessionId = await connectTerminalSession(connType, config);
    if (!getTab(tabId)) {
      await disconnectTerminalSession(connType, sessionId).catch(() => {});
      return false;
    }
    patchTab(tabId, { sessionId, status: "connected", errorMessage: undefined });
    return true;
  } catch (e) {
    if (!getTab(tabId)) return false;
    const errorMessage = String(e);
    patchTab(tabId, {
      status: "error",
      errorMessage,
      hostKeyMismatch: errorMessage.includes("主机密钥已变更"),
    });
    return false;
  }
}

/** 打开一个连接（terminal / sftp / ftp / local）。语义与旧 handleConnect 一致。 */
export async function connect(config: ConnectionConfig): Promise<void> {
  const connType = config.conn_type ?? "ssh";
  const display = connType === "local" || connType === "serial" ? config.name
    : connType === "telnet" ? `${config.host}:${config.port}` : `${config.username}@${config.host}`;

  const newTabId = `tab-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
  const newTab: Tab = {
    id: newTabId,
    name: display,
    type: connType === "ftp" ? "ftp" : connType === "sftp" ? "sftp" : "terminal",
    connType,
    connectionId: config.id,
    status: "connecting",
    config,
  };

  sessions.tabs.push(newTab);
  sessions.activeTabId = newTabId;

  try {
    if (connType === "ftp") {
      const ftpId = await ftpConnect(config);
      patchTab(newTabId, { sessionId: ftpId, ftpSessionId: ftpId, status: "connected", errorMessage: undefined });
    } else if (connType === "local") {
      const sessionId = await localConnect(config);
      patchTab(newTabId, { sessionId, status: "connected", errorMessage: undefined });
    } else if (connType === "telnet") {
      const sessionId = await telnetConnect(config);
      patchTab(newTabId, { sessionId, status: "connected", errorMessage: undefined });
    } else if (connType === "serial") {
      const sessionId = await serialConnect(config);
      patchTab(newTabId, { sessionId, status: "connected", errorMessage: undefined });
    } else {
      const sessionId = await sshConnect(config);
      patchTab(newTabId, { sessionId, status: "connected", errorMessage: undefined });
    }
  } catch (e) {
    const errorMessage = String(e);
    // 主机密钥变更（服务器重装/换 key）→ 错误页提供"重置密钥并重连"入口
    const hostKeyMismatch = errorMessage.includes("主机密钥已变更");
    patchTab(newTabId, { status: "error", errorMessage, hostKeyMismatch });
  }
}

/** 抓取 xterm 最近 5000 行；快照失败返回 undefined，不阻塞调用方。 */
function scrollbackSnapshot(sessionId: string): string | undefined {
  const term = terminalRegistry.get(sessionId);
  if (!term) return undefined;
  try {
    const buf = term.buffer.active;
    const lines: string[] = [];
    for (let i = 0; i < buf.length; i++) {
      const line = buf.getLine(i);
      if (line) lines.push(line.translateToString(true));
    }
    return lines.slice(-5000).join("\r\n");
  } catch {
    /* 快照失败不阻塞重连/布局切换 */
    return undefined;
  }
}

/** 布局切换（进入/退出多窗口）会卸载 TerminalPanel 并 dispose xterm，
 *  未参与切换布局的标签缓冲也一起丢。切换前为每个已连接终端写一份
 *  reconnectSnapshot，新面板挂载时消费。分屏 pane 与主 pane 各自保留。 */
export function captureAllScrollback(): void {
  for (const tab of sessions.tabs) {
    if (tab.type !== "terminal" || !tab.sessionId) continue;
    const snapshot = scrollbackSnapshot(tab.sessionId);
    if (snapshot) patchTab(tab.id, { reconnectSnapshot: snapshot });
    if (tab.split?.sessionId) {
      const splitSnapshot = scrollbackSnapshot(tab.split.sessionId);
      if (splitSnapshot) patchSplit(tab.id, { reconnectSnapshot: splitSnapshot });
    }
  }
}

/** 重连单个 tab。成功返回 true。优先用连接列表里的最新配置。 */
export async function reconnectOne(tabId: string): Promise<boolean> {
  const tab = getTab(tabId);
  if (!tab || !tab.config) return false;

  // 抓旧终端 scrollback 快照，重连后由新 xterm 恢复（上限 5000 行）
  const snapshot =
    tab.type === "terminal" && tab.sessionId
      ? scrollbackSnapshot(tab.sessionId)
      : undefined;

  if (tab.sessionId) {
    try {
      if (tab.connType === "ftp" && tab.ftpSessionId) {
        await ftpDisconnect(tab.ftpSessionId);
      } else if (tab.connType === "local") {
        await localDisconnect(tab.sessionId);
      } else if (tab.connType === "telnet") {
        await telnetDisconnect(tab.sessionId);
      } else if (tab.connType === "serial") {
        await serialDisconnect(tab.sessionId);
      } else {
        await sshDisconnect(tab.sessionId);
      }
    } catch {
      /* 旧会话可能已死，尽力而为 */
    }
  }

  if (snapshot) patchTab(tabId, { reconnectSnapshot: snapshot });
  patchTab(tabId, { status: "connecting", errorMessage: undefined });

  try {
    const tabConfig = tab.config;
    const config = connectionsStore.connections.find((c) => c.id === tabConfig.id) ?? tabConfig;
    const connType = config.conn_type ?? "ssh";
    if (connType === "ftp") {
      const ftpId = await ftpConnect(config);
      patchTab(tabId, { sessionId: ftpId, ftpSessionId: ftpId, status: "connected", errorMessage: undefined });
    } else if (connType === "local") {
      const sessionId = await localConnect(config);
      patchTab(tabId, { sessionId, status: "connected", errorMessage: undefined });
    } else if (connType === "telnet") {
      const sessionId = await telnetConnect(config);
      patchTab(tabId, { sessionId, status: "connected", errorMessage: undefined });
    } else if (connType === "serial") {
      const sessionId = await serialConnect(config);
      patchTab(tabId, { sessionId, status: "connected", errorMessage: undefined });
    } else {
      const sessionId = await sshConnect(config);
      patchTab(tabId, { sessionId, status: "connected", errorMessage: undefined });
    }
    return true;
  } catch (e) {
    const errorMessage = String(e);
    patchTab(tabId, {
      status: "error",
      errorMessage,
      hostKeyMismatch: errorMessage.includes("主机密钥已变更"),
    });
    return false;
  }
}

// ── 断线自动重连 ──
// 只针对本次运行中「曾经连上、随后掉线」的标签；启动恢复出来的 disconnected
// 标签不会触发（它从未建连，用户点重连才连）。用户手动关闭的标签永久豁免。
const autoReconnectTimers = new Map<string, ReturnType<typeof setTimeout>>();
const autoReconnectAttempts = new Map<string, number>();
const manuallyClosedTabs = new Set<string>();
const AUTO_RECONNECT_DELAYS = [2000, 5000, 10000];

export function scheduleAutoReconnect(tabId: string): void {
  const tab = getTab(tabId);
  if (!tab?.config || manuallyClosedTabs.has(tabId)) return;
  if (autoReconnectTimers.has(tabId)) return;
  const attempt = autoReconnectAttempts.get(tabId) ?? 0;
  if (attempt >= AUTO_RECONNECT_DELAYS.length) return;
  autoReconnectAttempts.set(tabId, attempt + 1);
  const timer = setTimeout(() => {
    autoReconnectTimers.delete(tabId);
    if (!getTab(tabId) || manuallyClosedTabs.has(tabId)) return;
    void reconnectOne(tabId).then((ok) => {
      if (ok) autoReconnectAttempts.delete(tabId);
      else scheduleAutoReconnect(tabId);
    });
  }, AUTO_RECONNECT_DELAYS[attempt]);
  autoReconnectTimers.set(tabId, timer);
}

export function cancelAutoReconnect(tabId: string): void {
  clearTimeout(autoReconnectTimers.get(tabId));
  autoReconnectTimers.delete(tabId);
  autoReconnectAttempts.delete(tabId);
}

/** 重连 + 广播级联：若该 tab 在广播组内，同组掉线成员一并重连。 */
export async function reconnect(tabId: string): Promise<void> {
  cancelAutoReconnect(tabId);
  await reconnectOne(tabId);
  if (sessions.broadcastIds.has(tabId)) {
    const downSiblings = sessions.tabs.filter(
      (t) => t.id !== tabId && sessions.broadcastIds.has(t.id) && t.config && (t.status === "disconnected" || t.status === "error"),
    );
    await Promise.all(downSiblings.map((t) => reconnectOne(t.id)));
  }
}

export async function reconnectAll(): Promise<void> {
  const down = sessions.tabs.filter((t) => t.status === "disconnected" || t.status === "error");
  down.forEach((t) => cancelAutoReconnect(t.id));
  await Promise.all(down.map((t) => reconnectOne(t.id)));
}

/** 主机密钥变更恢复：忘掉旧指纹后重连（重新走 TOFU）。 */
export async function resetHostKeyAndReconnect(tabId: string): Promise<void> {
  const tab = getTab(tabId);
  if (!tab?.config) return;
  try {
    await resetKnownHost(tab.config.host, tab.config.port);
  } catch (e) {
    window.alert(`重置主机密钥失败: ${e}`);
    return;
  }
  await reconnect(tabId);
}

/** 关闭 tab：断开会话（幂等）→ 移出广播组 → 移除 tab → 活动页回退。 */
export async function closeTab(tabId: string): Promise<void> {
  // 手动关闭 = 用户不想要这个会话了，自动重连必须永久豁免（先于断开注册，
  // 因为 sshDisconnect 可能同步触发 ssh_closed → disconnected）。
  manuallyClosedTabs.add(tabId);
  cancelAutoReconnect(tabId);
  const tab = getTab(tabId);
  if (tab?.split?.sessionId) {
    try {
      await sshDisconnect(tab.split.sessionId);
    } catch (e) {
      console.error("Split disconnect error:", e);
    }
  }
  if (tab?.sessionId) {
    try {
      if (tab.connType === "ftp" && tab.ftpSessionId) {
        if (tab.status === "connected") await ftpDisconnect(tab.ftpSessionId);
      } else if (tab.connType === "local") {
        if (tab.status === "connected") await localDisconnect(tab.sessionId);
      } else if (tab.connType === "telnet") {
        if (tab.status === "connected") await telnetDisconnect(tab.sessionId);
      } else if (tab.connType === "serial") {
        if (tab.status === "connected") await serialDisconnect(tab.sessionId);
      } else {
        // SSH/SFTP 关页一律断开：后端幂等；不断会泄漏后端会话与 TCP
        await sshDisconnect(tab.sessionId);
      }
    } catch (e) {
      console.error("Disconnect error:", e);
    }
  }
  disposeSessionAi(tabId);
  sessions.tabs = sessions.tabs.filter((t) => t.id !== tabId);
  sessions.broadcastIds.delete(tabId);
  if (sessions.activeTabId === tabId) {
    const remaining = sessions.tabs;
    sessions.activeTabId = remaining.length > 0 ? remaining[remaining.length - 1].id : null;
  }
}

/** 一键关闭所有掉线会话。 */
export async function closeDisconnected(): Promise<void> {
  const down = sessions.tabs.filter((t) => t.status === "disconnected" || t.status === "error");
  await Promise.all(down.map((t) => closeTab(t.id)));
}

// ── 广播组 ──

function setBroadcastMembership(tabId: string, inGroup: boolean): void {
  if (inGroup) sessions.broadcastIds.add(tabId);
  else sessions.broadcastIds.delete(tabId);
}

/** 切换某 tab 的广播组成员资格；同连接重复入组时弹确认（BroadcastDupDialog）。 */
export function toggleBroadcast(tabId: string): void {
  const tab = getTab(tabId);
  if (!tab) return;
  if (sessions.broadcastIds.has(tabId) || !tab.connectionId) {
    setBroadcastMembership(tabId, !sessions.broadcastIds.has(tabId));
    return;
  }
  const dupCount = sessions.tabs.filter((t) => sessions.broadcastIds.has(t.id) && t.connectionId === tab.connectionId).length;
  if (dupCount === 0) {
    setBroadcastMembership(tabId, true);
    return;
  }
  if (broadcastDupDismissed.value) {
    setBroadcastMembership(tabId, true);
    return;
  }
  const connName = connectionsStore.connections.find((c) => c.id === tab.connectionId)?.name || tab.name;
  broadcastDup.prompt = {
    tabId,
    connectionName: connName,
    existingCount: dupCount,
    initialDontRemind: broadcastDupDontRemindPref.value,
  };
}

/** 计算某 tab 的广播目标 sessionId 列表（TerminalPanel 的 onData 用）。 */
export function getBroadcastTargets(tab: Tab): string[] {
  if (!tab.sessionId || !sessions.broadcastIds.has(tab.id)) return [];
  const targets: string[] = [];
  for (const t of sessions.tabs) {
    if (!sessions.broadcastIds.has(t.id) || !t.sessionId || t.type !== "terminal" || t.connType !== "ssh" || t.status !== "connected") {
      continue;
    }
    targets.push(t.sessionId);
  }
  return targets;
}

/** 全部已连接 SSH 终端加入广播组 / 全部退出。 */
export function broadcastAll(): void {
  for (const t of sessions.tabs) {
    if (t.type === "terminal" && t.connType === "ssh" && t.status === "connected") sessions.broadcastIds.add(t.id);
  }
}

export function exitAllBroadcast(): void {
  sessions.broadcastIds.clear();
}

// ── 多窗口 ──

export async function enterMultiWindow(ids: string[]): Promise<void> {
  ui.multiWindowIds = ids;
  ui.multiWindowMode = ids.length > 0;
  ui.showMultiWindowPicker = false;
  if (ids.length > 0) {
    const { getCurrentWindow } = await import("@tauri-apps/api/window");
    const win = getCurrentWindow();
    setTimeout(async () => {
      try {
        if (!(await win.isMaximized())) await win.maximize();
      } catch (e) {
        console.warn("[multiwindow] maximize failed:", e);
      }
    }, 100);
  }
}

export async function exitMultiWindow(): Promise<void> {
  const { getCurrentWindow } = await import("@tauri-apps/api/window");
  const win = getCurrentWindow();
  ui.multiWindowMode = false;
  ui.multiWindowIds = [];
  try {
    if (await win.isMaximized()) await win.unmaximize();
  } catch {
    /* 尽力而为 */
  }
}
