// 会话标签持久化：重启后恢复上次打开的标签（壳），不恢复连接本身。
// 恢复出来的标签处于 disconnected 状态，由用户点一次「重新连接」才建立
// SSH/PTY —— 启动时批量拨号会在用户还没解锁完时堆出一串失败弹窗。
import { watch } from "vue";
import { sessions } from "./sessions";
import { connectionsStore } from "./connections";
import type { ConnType, Tab } from "../api";

const TABS_KEY = "myshell-session-tabs";
const RESTORE_KEY = "myshell-restore-session";
/** 只保留最近 N 个标签，避免快照无限膨胀。 */
const MAX_PERSISTED = 20;

interface PersistedTab {
  connectionId: string;
  type: Tab["type"];
  connType?: ConnType;
  /** 会话级自定义标签名（双击标签重命名）；旧数据没有该字段，回退连接名。 */
  name?: string;
}

interface PersistedSession {
  tabs: PersistedTab[];
  activeIndex: number;
}

/** 默认关闭：启动应进入欢迎页，恢复标签必须是用户主动开启的行为。 */
export function isRestoreEnabled(): boolean {
  return localStorage.getItem(RESTORE_KEY) === "1";
}

export function setRestoreEnabled(enabled: boolean): void {
  try {
    localStorage.setItem(RESTORE_KEY, enabled ? "1" : "0");
    // 关闭即丢掉旧快照：下次重新开启时不该恢复一份早已过期的标签列表。
    if (!enabled) localStorage.removeItem(TABS_KEY);
  } catch {
    /* best-effort */
  }
}

function read(): PersistedSession | null {
  try {
    const raw = localStorage.getItem(TABS_KEY);
    if (!raw) return null;
    const parsed = JSON.parse(raw) as PersistedSession;
    if (!Array.isArray(parsed.tabs)) return null;
    return parsed;
  } catch {
    return null;
  }
}

export function persistSessionTabs(): void {
  if (!isRestoreEnabled()) return;
  // 排除 MCP 专属标签：它们跟随 MCP 进程生命周期，重启后原进程已退出。
  const tabs = sessions.tabs
    .filter((t) => t.connectionId && t.type !== "mcp" && !t.mcpOwner && !t.name.endsWith(" · AI"))
    .slice(0, MAX_PERSISTED);
  const activeIndex = tabs.findIndex((t) => t.id === sessions.activeTabId);
  const snapshot: PersistedSession = {
    tabs: tabs.map((t) => ({
      connectionId: t.connectionId!,
      type: t.type,
      connType: t.connType,
      name: t.name,
    })),
    activeIndex: Math.max(0, activeIndex),
  };
  const json = JSON.stringify(snapshot);
  // 深层 watch 会在每次 status/sessionId 变化时触发；内容没变就不写盘。
  // 比较对象是**存储里的真实值**而不是模块内缓存：缓存会在外部清空
  // localStorage（隐私模式、配额回收）后与实际内容脱节，导致此后永远不写。
  try {
    if (localStorage.getItem(TABS_KEY) === json) return;
    localStorage.setItem(TABS_KEY, json);
  } catch {
    /* best-effort */
  }
}

let installed = false;

/** 在 App 壳层 setup 里调用一次：标签增删 / 顺序 / 活动页变化都落盘。 */
export function installSessionPersistence(): void {
  if (installed) return;
  installed = true;
  watch(() => sessions.tabs, persistSessionTabs, { deep: true });
  watch(() => sessions.activeTabId, persistSessionTabs);
}

/** 保险库就绪、连接列表加载完之后调用。返回恢复的标签数。 */
export function restoreSessionTabs(): number {
  if (!isRestoreEnabled()) return 0;
  // 用户已经手动开了标签（或上一次恢复已执行）就不覆盖。
  if (sessions.tabs.length > 0) return 0;
  const saved = read();
  if (!saved || saved.tabs.length === 0) return 0;

  const restored: Tab[] = [];
  for (const p of saved.tabs) {
    // 旧版本写下的快照里可能还留着 MCP 标签，这里同样不恢复。
    if (p.type === "mcp" || p.name?.endsWith(" · AI")) continue;
    const config = connectionsStore.connections.find((c) => c.id === p.connectionId);
    if (!config) continue; // 连接已被删除，静默跳过
    const connType = (p.connType ?? config.conn_type ?? "ssh") as ConnType;
    const type: Tab["type"] =
      p.type ?? (connType === "ftp" ? "ftp" : connType === "sftp" ? "sftp" : "terminal");
    restored.push({
      id: `tab-restored-${restored.length}-${Date.now()}`,
      name:
        p.name ??
        (connType === "local" ? config.name : `${config.username}@${config.host}`),
      type,
      connType,
      connectionId: config.id,
      status: "disconnected",
      config,
    });
  }
  if (restored.length === 0) return 0;

  sessions.tabs = restored;
  const idx = Math.min(Math.max(0, saved.activeIndex), restored.length - 1);
  sessions.activeTabId = restored[idx].id;
  return restored.length;
}
