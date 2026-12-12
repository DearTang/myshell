// MCP ↔ GUI 桥：监听 MCP 服务器的 open_connection / exec_in_tab /
// screenshot_terminal 命令。
// 从旧 App.tsx 的 mcp-gui-command useEffect 原样移植（sentinel 三层完成策略、
// 每连接执行互斥锁 + 陈旧锁自愈、GUI 确认对话框），语义零改动。
import { watch } from "vue";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { toast } from "myui";
import {
  checkCommandConfirmation,
  checkCommandDangerReasons,
  addCommandHistory,
  auditRecordCommand,
  focusMainWindow,
  mcpConfirmResult,
  mcpExecResult,
  mcpCheckSessionAllowed,
  mcpSetSessionAllowed,
  mcpTaskUpdate,
  onSshClosed,
  onSshOutput,
  readFileBase64,
  saveScreenshot,
  showInFolder,
  sshSend,
} from "../api";
import { connectionsStore } from "../store/connections";
import {
  sessions,
  connect,
  reconnectOne,
  getTab,
  getTerminal,
  setActiveTab,
  closeTab,
  isMcpTab,
  mcpTaskBadgeKey,
  openMcpSessionTab,
  setTabSidePanel,
  upgradeMcpTabToTerminal,
} from "../store/sessions";
import { showMcpConfirm, setMcpSessionAllowed, mcpSessionAllowed, ui } from "../store/ui";
import { captureTerminalToDataUrl } from "../utils/screenshot";
import { execHardTimeoutOutcome, execWatchdogOutcome } from "./mcpExecTimeout";
import {
  matchesMcpSession,
  resolveActivityConnection,
  upsertMcpActivity,
  type McpActivityEntry,
} from "./mcpActivity";
import {
  cleanCommandOutput,
  createMarkerScanner,
  promptReturned,
  visibleTerminalText,
} from "./terminalMarker";
import type { ConnectionConfig, Tab } from "../api";

interface McpGuiCommand {
  action: string;
  connection_id: string;
  tab_type?: string;
  focus_existing?: boolean;
  request_id?: string;
  command?: string;
  timeout?: number;
  max_runtime_secs?: number;
  idle_timeout_secs?: number;
  hard_timeout_secs?: number;
  /** GUI-owned task identity; present for asynchronous ssh_exec requests. */
  task_id?: string;
  session_id?: string;
  tab_id?: string;
  /** screenshot_terminal: include the saved PNG as base64 in the result. */
  return_image?: boolean;
  /** MCP 侧已获会话授权（用户此前选过「本轮会话均允许」）→ 跳过确认弹窗 */
  session_allowed?: boolean;
  /** 调用方进程标识（myshell-mcp 的 pid）：exec 通道按 (连接, pid) 隔离终端
   *  标签 —— 每个 MCP 客户端进程一条独立持久 shell，多进程不串台。 */
  client_pid?: number;
  client_instance_id?: string;
  /** `mcp_presence`：MCP 二进制版本（旧版不发 → 空串）。 */
  mcp_version?: string;
  /** `mcp_confirm`（不可逆文件操作确认）：被请求的操作名称，如「上传文件（可能覆盖）」 */
  operation?: string;
  /** `mcp_confirm`：目标连接名，用于弹窗标题 */
  connection_name?: string;
  /** `mcp_confirm`：完整详情（路径、目标对象），展示给用户判断影响面。
   *  `mcp_activity`：输入摘要（命令已解 base64 并脱敏，截断预览）。 */
  detail?: string;
  /** `exec_task_progress`：MCP 后台任务（ssh_run）的阶段文案。null = 清除角标 */
  label?: string | null;
  /** `mcp_activity`：工具、通道与状态。detail/result 是截断预览，
   *  只用于 GUI 内存面板；文件内容类工具不会携带正文。 */
  tool?: string;
  channel?: string;
  operation_id?: string;
  status?: McpActivityEntry["status"];
  /** `mcp_activity`：结果摘要（stdout 开头或错误文本）。 */
  result?: string;
  /** stdout / stderr 分块预览（失败时与 error 分开显示）。 */
  stdout?: string;
  stderr?: string;
  error?: string;
  /** `mcp_activity`：完整输出文件（面板展开时给出可复制的路径）。 */
  output_file?: string;
  exit_code?: number | null;
  duration_ms?: number;
  error_kind?: string;
  hint?: string;
  started_at?: number;
  /** `mcp_confirm`：实际授权范围（连接名）。 */
  scopes?: string[];
  /** `mcp_activity`：调用方给出的连接名或 ID。 */
  connection?: string;
}

// 每连接执行锁：连接 id → 加锁时刻。交互式 PTY 串行执行，上一条没跑完时
// 拒绝注入下一条（避免命令字节交错 / sentinel 串台）。
//
// 陈旧锁自愈阈值不是固定值：MCP 侧允许 AI 传 timeout（默认 60s，最大 3600s），
// 固定 60s 会在长命令仍在跑时把锁强释，第二条命令随即注入同一条 PTY —— 正是
// 锁要防的 sentinel 串台。阈值 = max(MCP_LOCK_STALE_MS, 本请求 timeout + 10s)。
const mcpExecLocks = new Map<string, number>();
const MCP_LOCK_STALE_MS = 60_000;

/**
 * 面板「解除占用」：释放某连接（可限定某个 MCP 进程）上残留的执行锁。
 *
 * 只在锁陈旧或用户明确要求时用 —— 释放后下一条命令会注入可能仍在执行的
 * PTY，效果不同于按 Ctrl+C（后者会真的中断远端进程）。返回释放的数量。
 */
export function releaseMcpExecLock(connectionId: string, clientPid?: number): number {
  let removed = 0;
  for (const key of Array.from(mcpExecLocks.keys())) {
    const sep = key.lastIndexOf(":");
    if (sep < 0) continue;
    if (key.slice(0, sep) !== connectionId) continue;
    if (clientPid !== undefined && Number(key.slice(sep + 1)) !== clientPid) continue;
    if (mcpExecLocks.delete(key)) removed += 1;
  }
  return removed;
}

/**
 * 已确认 TERM 齐备的会话集合（sessionId）。
 *
 * 为什么需要缓存：探针是一次远端往返（发 `echo $TERM` 等回显）。gui 通道的
 * 每个 MCP 客户端进程复用同一条持久 shell，所以「这个会话的 TERM 已经对了」
 * 在整条会话里都成立 —— 不缓存就等于给每次 ssh_exec 都加一次往返，而那正是
 * 反馈里「一次调用约 6 秒就被切断」最不该花的预算。
 */
const termDeclaredSessions = new Set<string>();

/** 探针标记：只认这一串，避免把用户自己 echo 的内容误判成探针结果。 */
const TERM_PROBE_MARK = "__MYSHLL_TERM__";

/**
 * 确保远端 shell 的 TERM 已显式声明为 xterm-256color。
 *
 * 背景：gui 通道的 PTY 由 ssh.rs 以 `xterm-256color` 申请（ssh.rs request_pty），
 * 但 TERM 变量是否真的出现在远端环境里取决于 sshd 的 `AcceptEnv` 配置 —— 多数
 * 默认配置不收。结果是「有 PTY 但没有 TERM」的中间态：提示符正常，而依赖
 * terminfo 的 `clear` 行为不确定，采集输出里还带着
 * `TERM environment variable not set.`。
 *
 * 判据（刻意保守）：探针读到非空值就认为齐备，一律不覆盖用户自己设的 TERM
 * （可能是 dumb、screen-256color 等有意选择）。只在缺失/为空时才导出。
 */
async function ensureTermDeclared(sessionId: string): Promise<void> {
  if (termDeclaredSessions.has(sessionId)) return;
  try {
    const current = await probeTerm(sessionId);
    if (current) {
      termDeclaredSessions.add(sessionId);
      return;
    }
    // 只在缺失时导出。export 对当前 shell 生效，且该 shell 被同一 MCP 客户端
    // 进程复用，所以后续命令都看得到。
    await sshSend(sessionId, "export TERM=xterm-256color\n");
    termDeclaredSessions.add(sessionId);
  } catch {
    // 探针失败不阻断执行：TERM 缺失只是让部分命令行为不确定，不是致命错误。
    // 标记为已处理，避免每条命令都重试一次注定失败的探针。
    termDeclaredSessions.add(sessionId);
  }
}

/** 发一次 `echo <mark>:$TERM` 并用一次性监听取回该行的值。 */
//
// 刻意用 new Promise 而非 Promise.withResolvers：本项目 tsconfig 的 lib 是
// ES2021（见 tsconfig.json），没有 withResolvers 类型；为它抬 lib 会波及其
// 其他文件的类型解析，不值的当。
//
// 取值的两个坑（探针脚本 F:/tmp/term-probe-check.mjs 实测抓到）：
//   1. 命令**回显行**（`echo __MYSHLL_TERM__:$TERM`）也含标记，且排在结果行
//      之前。只按「标记:」匹配会先命中回显、把字面量 `$TERM` 当成已设值，
//      于是永远跳过导出 —— TERM 缺失恰恰静默延续。判据加一条：值不得以 `$`
//      开头（那是未展开的变量名，不是值）。
//   2. 结果行尾常带 readline 的 ANSI（`\x1b[m\x1b[K`），原样返回会把
//      `xterm-256color` 判成非空但脏的值。先剥 ANSI 再取。
function probeTerm(sessionId: string): Promise<string> {
  return new Promise<string>((resolve) => {
    let settled = false;
    let stop: UnlistenFn | null = null;
    const finish = (v: string) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      stop?.();
      resolve(v);
    };
    // 探针有自己的预算：3 秒拿不到就当作「读不到」，与命令超时无关。
    const timer = setTimeout(() => finish(""), 3000);
    void (async () => {
      try {
        stop = await onSshOutput(sessionId, (data) => {
          const chunk = new TextDecoder("utf-8", { fatal: false }).decode(data, {
            stream: true,
          });
          const value = parseTermProbeValue(chunk);
          if (value !== null) finish(value);
        });
        await sshSend(sessionId, `echo ${TERM_PROBE_MARK}:$TERM\n`);
      } catch {
        finish("");
      }
    })();
  });
}

/**
 * 从一段 PTY 输出里解析 TERM 探针的值。
 *
 * 返回 null = 还没看到结果行（调用方继续等）；返回空串 = 结果行在、TERM 未
 * 设置（需要导出）；返回非空 = 远端已有 TERM（一律不覆盖）。
 */
function parseTermProbeValue(chunk: string): string | null {
  const re = new RegExp(`${TERM_PROBE_MARK}:([^\\r\\n]*)`);
  let m: RegExpExecArray | null;
  let rest = chunk;
  // 逐个候选扫过去：第一个可能是命令回显（值是 `$TERM`），结果行排在它后面。
  while ((m = re.exec(rest)) !== null) {
    const raw = stripAnsiTail(m[1]);
    // 未展开的变量名不是值 —— 那是回显行，继续找结果行
    if (!raw.startsWith("$")) return raw;
    rest = rest.slice(m.index + m[0].length);
  }
  return null;
}

/// 剥掉行尾的 CSI 序列（readline 重绘留下的 `\x1b[m` / `\x1b[K` 等）。
/// 只处理行尾：值本身不可能含合法 ANSI，这样不必引入完整的状态机。
function stripAnsiTail(s: string): string {
  return s.replace(/(?:\x1b\[[0-9;]*[a-zA-Z])+$/, "");
}

// 进程级终端标签注册表："连接id:客户端pid" → tabId。exec_in_tab 据此复用
// 本进程自己的标签；标签被用户关掉后从这里清除（startMcpBridge 内 watch）。
// MCP 进程重启换 pid → 自然落新键、开新标签，旧标签留作孤儿由用户手关
//（断开≠退出，不自动关）。
const mcpProcessTabs = new Map<string, string>();

// 截图新建标签轮询的活动句柄。三条正常出口（连上 / 连接失败 / 轮询超时）
// 各自 clearInterval 并 delete；桥卸载（MCP 客户端断开）这条路径只有这里
// 能覆盖 —— 不清的话 interval 会带着 sessions.tabs 引用转到应用结束。
// 本项目 tsconfig 走 DOM lib，setInterval 返回 number（NodeJS.Timeout 不在
// 这个工程的环境里），直接用具名类型，不用 ReturnType<typeof setInterval>。
const activeScreenshotPolls = new Set<number>();

// GUI-owned asynchronous exec tasks. Scoped to the bridge lifetime so a
// cancel request can only reach the session created by that exact task_id.
interface McpExecTask {
  connectionId: string;
  sessionId?: string;
  cancel: () => void;
}
const mcpExecTasks = new Map<string, McpExecTask>();

/**
 * 把 MCP 正在使用的标签带到前台——但只在用户没有别的活动标签时。
 *
 * 早期实现无条件写 `sessions.activeTabId = tab.id`，本意是「让用户看见 AI
 * 在哪个终端跑命令」。实际后果是每次 MCP 调用（含 5s 一次的探活）都把用户
 * 正在看的标签切走：底栏 ServerInfoPanel 跟着 activeTab 跳，于是两台机器的
 * CPU/内存/磁盘数据来回闪，用户看到的就是「系统信息不停切换会话」。
 *
 * MCP 执行本身不依赖活动态——输出采集走 `onSshOutput(sessionId, …)` 事件，
 * runExec 拿的也是 sessionId。所以切页只是可见性提示，不该抢用户的操作焦点。
 *
 * 规则：当前没有活动标签（首帧、刚关完标签）时才聚焦；用户已经在看某个
 * 标签时不打扰。若将来需要「AI 操作提示」，应做标签条上的角标而不是抢焦点。
 */
function focusTabIfIdle(tabId: string): void {
  if (sessions.activeTabId === null) sessions.activeTabId = tabId;
}

/** 给 MCP 专用标签加可识别后缀 + 归属标记。用户手工打开的标签永远不会走
 *  这里 —— 标签名是「哪些输出属于 AI」最直观的线索，归属标记则是 MCP 进程
 *  退出后自动关闭标签（并断开 SSH）的唯一依据。 */
function markMcpTab(tabId: string, owner?: { pid: number; instanceId: string }): void {
  const tab = getTab(tabId);
  if (!tab) return;
  if (owner && owner.pid > 0 && owner.instanceId) tab.mcpOwner = owner;
  if (!tab.name.endsWith(" · AI")) tab.name = `${tab.name} · AI`;
}

// ── MCP 客户端实例生命周期（presence 心跳 + 退出通知）──
//
// 每个 MCP 服务器进程每 30s 发一次 `mcp_presence`，退出前发 `mcp_client_exit`。
// 心跳断了（客户端崩溃 / kill -9）由 30s 巡检判定死亡。旧版 MCP 的心跳不带
// pid / instance_id：不登记，也就永不自动关标签（安全默认）。
interface McpClientState {
  pid: number;
  version: string;
  lastSeen: number;
  lastActivityAt: number;
}

const mcpClients = new Map<string, McpClientState>();
/** 2.5 个心跳周期没新心跳 = 进程已死。 */
const MCP_CLIENT_STALE_MS = 75_000;
/** 进程存活但长时间无任何工具调用：关掉它打开的标签，释放 SSH 会话。 */
const MCP_CLIENT_IDLE_CLOSE_MS = 15 * 60_000;

/** 按 (connectionId, owner) 查找当前已存活的归属本 MCP 实例的专属标签（含轻量 mcp 与 terminal）。 */
function findExistingMcpTab(
  connectionId: string,
  owner: { pid: number; instanceId: string },
): Tab | undefined {
  const processKey = `${connectionId}:${owner.pid}`;
  const registeredId = mcpProcessTabs.get(processKey);
  const byRegistry = registeredId
    ? sessions.tabs.find(
        (t) =>
          t.id === registeredId &&
          t.connectionId === connectionId &&
          (t.type === "terminal" || t.type === "mcp"),
      )
    : undefined;
  if (byRegistry) return byRegistry;

  return sessions.tabs.find((t) => {
    if (t.connectionId !== connectionId || !isMcpTab(t)) return false;
    if (t.type !== "terminal" && t.type !== "mcp") return false;
    if (owner.instanceId && t.mcpOwner?.instanceId) {
      return t.mcpOwner.instanceId === owner.instanceId;
    }
    if (owner.pid > 0 && t.mcpOwner?.pid) {
      return t.mcpOwner.pid === owner.pid;
    }
    return !owner.instanceId && owner.pid === 0 && !t.mcpOwner;
  });
}

/** 查找或创建归属指定 MCP 实例的专属会话标签（不抢占用户当前活动标签）。
 *  若设置了「调用时展开记录栏」且用户尚未手动切换过该会话侧栏，仅把该标签
 *  自身的 sidePanelOpen 置为 true，绝不影响其他会话。 */
function findOrCreateMcpTab(
  config: ConnectionConfig,
  owner: { pid: number; instanceId: string },
): Tab {
  const processKey = `${config.id}:${owner.pid}`;
  let tab = findExistingMcpTab(config.id, owner);

  if (!tab) {
    tab = openMcpSessionTab(config, owner, { openPanel: ui.showMcpActivity });
  } else {
    if (owner.pid > 0 && owner.instanceId && !tab.mcpOwner) {
      markMcpTab(tab.id, owner);
    }
    if (!tab.sidePanelUserToggled && ui.showMcpActivity && !tab.sidePanelOpen) {
      setTabSidePanel(tab.id, true, false);
    }
  }
  mcpProcessTabs.set(processKey, tab.id);
  return tab;
}

/** 该标签是否仍被 MCP 工作占用（按实例精确判定运行中的调用与执行锁）。 */
function tabBusy(tab: Tab): boolean {
  const running = ui.mcpActivityLog.some(
    (entry) =>
      entry.status === "running" &&
      matchesMcpSession(entry, {
        connectionId: tab.connectionId,
        clientInstanceId: tab.mcpOwner?.instanceId,
        clientPid: tab.mcpOwner?.pid,
      }),
  );
  if (running) return true;
  const pid = tab.mcpOwner?.pid ?? 0;
  if (!pid || !tab.connectionId) return false;
  const lockAt = mcpExecLocks.get(`${tab.connectionId}:${pid}`);
  return lockAt !== undefined && Date.now() - lockAt < MCP_LOCK_STALE_MS;
}

/** 关闭某个 MCP 实例拥有的标签并断开连接。force = 进程已死，不必再等任务
 *  （结果已无人接收，继续跑只会占资源）。 */
function closeMcpOwnedTabs(instanceId: string, force: boolean): void {
  const owned = sessions.tabs.filter((t) => t.mcpOwner?.instanceId === instanceId);
  for (const [key, tabId] of mcpProcessTabs) {
    if (owned.some((t) => t.id === tabId)) mcpProcessTabs.delete(key);
  }
  for (const tab of owned) {
    if (!force && tabBusy(tab)) continue;
    void closeTab(tab.id).catch((e) => console.warn("[mcp-gui] 关闭 MCP 标签失败:", e));
  }
}

/** 忘记一个 MCP 实例：存活表 + 会话授权 + 该实例残留的后台任务角标。 */
function forgetMcpClient(instanceId: string): void {
  const state = mcpClients.get(instanceId);
  mcpClients.delete(instanceId);
  for (const key of Object.keys(ui.mcpSessionAllowedScopes)) {
    if (key.startsWith(`${instanceId}:`)) delete ui.mcpSessionAllowedScopes[key];
  }
  for (const key of Object.keys(sessions.taskBadges)) {
    if (
      key.endsWith(`:inst:${instanceId}`) ||
      (state?.pid && key.endsWith(`:pid:${state.pid}`))
    ) {
      delete sessions.taskBadges[key];
    }
  }
  syncAlivePids();
}

/** 把存活表同步到 UI：面板据此把历史记录标成「已退出」，设置页据此展示当前
 *  存活进程的版本（旧版进程退出后告警自动消失）。 */
function syncAlivePids(): void {
  ui.mcpAlivePids = Array.from(new Set(Array.from(mcpClients.values(), (c) => c.pid)));
  ui.mcpClientVersions = Array.from(
    new Set(Array.from(mcpClients.values(), (c) => c.version).filter((v) => v.length > 0)),
  );
}

/** 终端回显的单次输出行数上限；右栏保留完整记录。 */
const MCP_RECORD_LINES = 60;

/** 剥掉控制序列：回显走 xterm.write、不经 PTY，仍不能让远端输出伪造控制字符。 */
function sanitizeTerminalText(text: string): string {
  return text
    .replace(/\x1b\][\s\S]*?(?:\x07|\x1b\\)/g, "")
    .replace(/\x1b\[[0-9;?]*[a-zA-Z]/g, "")
    .replace(/[\x00-\x08\x0b\x0c\x0e-\x1f]/g, "");
}

/**
 * 把后台 MCP 调用（pipe / ssh_run / 文件类 / 降级）回显到该实例自己的
 * MCP 专属终端标签（`连接 · AI`），格式与真实终端一致：`$ 命令` + 输出。
 * 绝不写入用户手工标签；没有专属标签时不新开（右栏仍有完整记录）。
 * gui 通道跳过 —— 终端里已有真实回显。
 */
/** 挑选接收某 MCP 实例后台调用终端回显的目标终端标签（纯函数，便于单测）。
 *  严格按 MCP 实例隔离：绝不接管或篡改已归属其他 MCP 实例的终端标签；
 *  仅当存在唯一无 owner 的历史孤儿 `· AI` 终端标签时允许回退复用。 */
export function selectMcpTerminalTab(
  tabs: readonly Tab[],
  connectionId: string,
  clientPid: number,
  instanceId: string,
): Tab | undefined {
  const candidates = tabs.filter(
    (t) =>
      t.type === "terminal" &&
      t.connectionId === connectionId &&
      t.status === "connected" &&
      !!t.sessionId &&
      isMcpTab(t),
  );
  if (instanceId) {
    const byInstance = candidates.find((t) => t.mcpOwner?.instanceId === instanceId);
    if (byInstance) return byInstance;
  }
  if (clientPid > 0) {
    const byPid = candidates.find(
      (t) => !t.mcpOwner?.instanceId && t.mcpOwner?.pid === clientPid,
    );
    if (byPid) return byPid;
  }
  const orphans = candidates.filter((t) => !t.mcpOwner);
  return orphans.length === 1 ? orphans[0] : undefined;
}

function writeMcpTerminalRecord(
  entry: McpActivityEntry,
  connectionId: string,
  instanceId: string,
): void {
  if (entry.channel === "gui" || entry.clientPid <= 0) return;
  // 该标签正被 gui 通道命令占用时不插写，避免与真实输出交错。
  if (mcpExecLocks.has(`${connectionId}:${entry.clientPid}`)) return;
  const tab = selectMcpTerminalTab(sessions.tabs, connectionId, entry.clientPid, instanceId);
  if (!tab?.sessionId) return;
  if (!tab.mcpOwner && instanceId) {
    tab.mcpOwner = { pid: entry.clientPid, instanceId };
  }
  const term = getTerminal(tab.sessionId);
  if (!term) return;
  // 命令可能多行（脚本）：首行带提示符，其余原样缩进。
  const cmdLines = (entry.detail || entry.tool).split(/\r?\n/).slice(0, 10);
  const lines: string[] = [];
  cmdLines.forEach((line, idx) => {
    const text = sanitizeTerminalText(line);
    if (idx === 0) lines.push(`\r\n\x1b[32m$\x1b[0m \x1b[1m${text}\x1b[0m`);
    else lines.push(`  ${text}`);
  });
  // result 里已包含真实 stdout/stderr 与失败原因（MCP 侧合并），terminal 原样展示。
  const body = entry.result || entry.error;
  if (body) {
    for (const line of body.split(/\r?\n/).slice(0, MCP_RECORD_LINES)) {
      lines.push(sanitizeTerminalText(line));
    }
  }
  if (entry.status === "failed" && !body) lines.push("\x1b[31m[失败]\x1b[0m");
  term.write(lines.join("\r\n") + "\r\n");
}

/**
 * 人工确认必须出现在用户眼前：聚焦窗口并切到对应连接标签。
 *
 * 只有确认路径调用 —— 普通 MCP 执行（exec / ssh_run / 截图 / 后台任务更新）
 * 一律不聚焦、不切标签。一个用户看不见的确认框会把 AI 卡到超时并按拒绝处理。
 */
function revealForConfirmation(
  connectionId?: string,
  connectionName?: string,
  clientInstanceId?: string,
  clientPid?: number,
): void {
  void focusMainWindow().catch(() => {});
  const id =
    connectionId ||
    connectionsStore.connections.find((c) => c.name === connectionName)?.id;
  if (!id) return;
  const mcpTab = sessions.tabs.find(
    (t) =>
      t.connectionId === id &&
      isMcpTab(t) &&
      ((clientInstanceId && t.mcpOwner?.instanceId === clientInstanceId) ||
        (clientPid && clientPid > 0 && t.mcpOwner?.pid === clientPid)),
  );
  const tab =
    mcpTab ??
    sessions.tabs.find((t) => t.connectionId === id && (isMcpTab(t) || t.type === "terminal"));
  if (tab) sessions.activeTabId = tab.id;
}

export async function startMcpBridge(): Promise<UnlistenFn> {
  const unlisten = await listen<McpGuiCommand>("mcp-gui-command", async (event) => {
    const { action, connection_id } = event.payload;

    // ── mcp_confirm：不可逆文件操作的人工确认（GUI 内渲染）──
    //
    // 必须在 connection_id 守卫之前：文件类操作的 payload 不带 connection_id
    // （main.rs 的 mcp_confirm 分支只发 action/request_id/operation/
    // connection_name/detail），守卫先返回会让弹窗永不渲染，MCP 侧空等 180s
    // 后按 deny 收场 —— 用户看到的就是「任务卡在等待确认，但没弹框」。
    if (action === "mcp_confirm" && event.payload.request_id) {
      const { request_id, operation, connection_name, detail } = event.payload as {
        request_id: string;
        operation: string;
        connection_name: string;
        detail: string;
      };
      // The listener callback is synchronous (Tauri events), so the dialog
      // promise is chained rather than awaited: `showMcpConfirm` parks its
      // resolver until the user clicks, and the decision goes back over IPC.
      // dialog 的 command 字段渲染全文并做危险片段高亮；detail 一并传入，
      // 用户能看到完整对象与目标路径。
      // 不可逆文件操作的确认必须可见：聚焦窗口并切到对应 MCP 会话标签。
      revealForConfirmation(
        connection_id,
        connection_name,
        event.payload.client_instance_id,
        event.payload.client_pid,
      );
      void showMcpConfirm(
        `${operation}\n\n${detail}`,
        connection_name || "MyShell",
        [],
        event.payload.scopes?.[0] || connection_name || "MyShell",
        event.payload.client_instance_id || "",
      ).then(async (decision) => {
        const clientInstanceId = event.payload.client_instance_id || "";
        if (decision === "session") {
          for (const scope of event.payload.scopes?.length ? event.payload.scopes : [connection_name || "MyShell"]) {
            const connectionId = connectionsStore.connections.find((c) => c.id === scope || c.name === scope)?.id || scope;
            const grantKey = `${clientInstanceId}:${connectionId}`;
            setMcpSessionAllowed(grantKey, true);
            await mcpSetSessionAllowed(connectionId, clientInstanceId, true).catch(() => {});
          }
        }
        await mcpConfirmResult(request_id, decision);
      });
      return;
    }

    // ── cancel_task：只中断该 task_id 本次 exec 绑定的会话 ──
    if (action === "cancel_task" && event.payload.task_id) {
      const task = mcpExecTasks.get(event.payload.task_id);
      if (task && task.connectionId === connection_id) {
        task.cancel();
        return;
      }
      // 任务表里已经没有它（超时后标签被关、GUI 重启过、或已正常收尾），但锁
      // 可能还在。旧实现在这里静默 return，MCP 那头却已经回「取消已请求」——
      // 锁永远不释放，后续调用一直 busy，直到连接自己断开重连。
      // 按连接 + MCP 客户端进程释放，不误伤同连接上其他客户端的锁。
      releaseMcpExecLock(connection_id, event.payload.client_pid);
      return;
    }

    // ── mcp_presence / mcp_client_exit：MCP 客户端进程生命周期 ──
    //
    // presence 心跳原样转发到前端（此前只更新 Rust 侧时间戳）。带 pid /
    // instance_id 但不带连接名、主机或凭据 —— 维持「心跳不含用户数据」约束。
    // 旧版 MCP 的载荷没有这两个字段：不登记，也就永不自动关标签。
    if (action === "mcp_presence") {
      const instanceId = event.payload.client_instance_id || "";
      const pid = event.payload.client_pid ?? 0;
      if (!instanceId || pid <= 0) return;
      const prev = mcpClients.get(instanceId);
      const version = event.payload.mcp_version || prev?.version || "";
      mcpClients.set(instanceId, {
        pid,
        version,
        lastSeen: Date.now(),
        lastActivityAt: prev?.lastActivityAt ?? Date.now(),
      });
      syncAlivePids();
      return;
    }
    if (action === "mcp_client_exit") {
      const instanceId = event.payload.client_instance_id || "";
      if (instanceId) {
        forgetMcpClient(instanceId);
        closeMcpOwnedTabs(instanceId, true);
      }
      return;
    }

    if (action === "mcp_activity") {
      const connection = (event.payload.connection || connection_id || "").trim();
      const instanceId = event.payload.client_instance_id || "";
      const client = instanceId ? mcpClients.get(instanceId) : undefined;
      if (client) client.lastActivityAt = Date.now();
      // 不绑定具体服务器的元工具（list_connections / mcp_health / vault_status /
      // ssh_status 等）不属于任何会话，直接忽略：不建空白标签，也不写入任何会话。
      if (!connection) return;

      const tool = event.payload.tool || "MCP";
      const status = event.payload.status || "running";
      const channel = event.payload.channel || "headless";
      const operationId = event.payload.operation_id || `${tool}-${Date.now()}`;
      // MCP 上报的是调用方传入的原文（连接名 / 分组路径 / IP）：按工具实际执行时
      // 的同一套规则解析，记录才会落到对应 MCP 会话下。
      const config = resolveActivityConnection(connectionsStore.connections, connection, tool);
      const connectionId = config?.id || connection;
      const connectionName = config?.name || connection;
      ui.mcpActivity = {
        operationId,
        connectionId,
        connectionName,
        tool,
        channel,
        status,
      };
      // 记录全部通道（gui / pipe / ssh_run / ssh_read_text / headless 降级），
      // 只存内存、不会持久化。同一个 operation_id 的完成事件原地合并。
      const entry: McpActivityEntry = {
        operationId,
        connectionId,
        connectionName,
        tool,
        channel,
        status,
        clientPid: event.payload.client_pid ?? 0,
        clientInstanceId: instanceId || undefined,
        detail: event.payload.detail,
        result: event.payload.result,
        stdout: event.payload.stdout,
        stderr: event.payload.stderr,
        outputFile: event.payload.output_file,
        error: event.payload.error,
        errorKind: event.payload.error_kind,
        hint: event.payload.hint,
        exitCode: event.payload.exit_code,
        durationMs: event.payload.duration_ms,
        startedAt: event.payload.started_at,
        updatedAt: Date.now(),
      };
      ui.mcpActivityLog = upsertMcpActivity(ui.mcpActivityLog, entry);
      // 归属到该 MCP 进程的专属标签页（无标签时创建轻量 mcp 会话页，不拨号、
      // 不抢焦点；首次调用且设置开启时仅展开该 MCP 会话自己的右侧记录栏）。
      if (config) {
        findOrCreateMcpTab(config, { pid: entry.clientPid, instanceId });
        if (status !== "running") {
          writeMcpTerminalRecord(entry, config.id, instanceId);
        }
      }
      // 降级是唯一「命令执行了但终端里什么都没有」的路径：用户以为没执行，
      // 实际已在后台跑完。只在完成事件提示一次，不反复打扰。
      if (status !== "running" && channel === "headless_fallback") {
        toast("这条 MCP 命令未出现在终端：GUI 路径失败，已改为后台执行", {
          type: "warning",
          duration: 8000,
        });
      }
      return;
    }

    if (!connection_id) return;

    // ── exec_task_progress：MCP 后台任务（ssh_run）的阶段角标 ──
    //
    // 按 (connection_id, client_instance_id / client_pid) 隔离，只显示在对应
    // MCP 专属标签页上，绝不出现在用户手工打开的普通标签。
    if (action === "exec_task_progress") {
      const label = event.payload.label;
      const text = typeof label === "string" ? label.trim() : "";
      const key = mcpTaskBadgeKey(
        connection_id,
        event.payload.client_instance_id,
        event.payload.client_pid,
      );
      if (text) {
        sessions.taskBadges[key] = text;
      } else {
        delete sessions.taskBadges[key];
      }
      return;
    }

    const config = connectionsStore.connections.find((c) => c.id === connection_id);
    if (!config) {
      console.warn(`[mcp-gui] connection not found: ${connection_id}`);
      if (action === "exec_in_tab" && event.payload.task_id) {
        mcpTaskUpdate({
          task_id: event.payload.task_id,
          status: "failed",
          phase: "connection",
          error: "未找到连接",
          connection: connection_id,
          connection_id,
          session_id: event.payload.session_id,
          tab_id: event.payload.tab_id,
        }).catch((e) => console.warn("[mcp-gui] task update failed:", e));
      }
      if (action === "exec_in_tab" && event.payload.request_id) {
        mcpExecResult(event.payload.request_id, { ok: false, error: "未找到连接" });
      }
      if (action === "screenshot_terminal" && event.payload.request_id) {
        mcpExecResult(event.payload.request_id, { ok: false, error: "未找到连接" });
      }
      return;
    }

    // ── screenshot_terminal：截取该连接终端标签页的当前画面并保存 ──
    //
    // 与 exec_in_tab 的分工：exec 要往 PTY 写命令，screenshot 只读画面，
    // 所以它没有每连接执行锁，也没有确认门（截图不是危险操作）。捕获直接
    // 走 terminalRegistry 里的 xterm 实例（getTerminal(sessionId)），复用
    // 📷 按钮同一条 captureTerminalToDataUrl + saveScreenshot 管线，产出
    // 与手动截图逐字节一致 —— 不绕 sessionActions 是因为那条注册表是
    // fire-and-forget 的，拿不到保存路径，而路径是这次改动的核心交付。
    //
    // 不抢焦点：截的是该连接标签页的缓冲区内容，与用户当前在看哪个标签
    // 无关；exec_in_tab 曾因无条件 set_focus 被用户投诉，截图这条路径
    // 更不该重蹈。已有标签时直接复用，没有才开新标签（新标签会置为活动
    // 态，这是「打开标签」语义自带的，无法避免也不需要避免）。
    if (action === "screenshot_terminal" && event.payload.request_id) {
      const requestId = event.payload.request_id;
      // 调用方可选的文件名标签（P1：跳转采集时表达「这是哪台目标机的画面」）。
      // 连接身份仍会进入文件名 —— 丢了它就答不出「这张图本来是在哪台上截的」。
      const shotLabel = typeof event.payload.label === "string" ? event.payload.label : undefined;
      const fail = (error: string) => mcpExecResult(requestId, { ok: false, error });

      const captureTab = (tabId: string) => {
        const tab = getTab(tabId);
        if (!tab?.sessionId || tab.status !== "connected") {
          fail("该连接的终端标签页尚未连接，无法截图。请先在 GUI 中打开并连上该连接。");
          return;
        }
        const term = getTerminal(tab.sessionId);
        if (!term) {
          fail("终端实例未就绪（面板可能仍在挂载中），请稍候重试。");
          return;
        }
        // 与 TerminalPanel.handleScreenshot 同管线；保存路径在这里回传给
        // MCP 调用方，toast 也照旧给用户一个可「打开」的成功反馈。
        void (async () => {
          try {
            const dataUrl = await captureTerminalToDataUrl(term);
            if (!dataUrl) {
              fail("截图失败：无法捕获终端画面");
              return;
            }
            const path = await saveScreenshot(
              dataUrl,
              tab.name || tab.sessionId!,
              shotLabel
            );
            toast(`已保存：${path}`, {
              type: "success",
              duration: 8000,
              action: { label: "打开", onClick: () => showInFolder(path) },
            });
            const result: Record<string, unknown> = {
              ok: true,
              path,
              tab_id: tab.id,
              connection: tab.name || connection_id,
              captured_at: new Date().toISOString(),
            };
            if (event.payload.return_image === true) {
              const dataUrl = await readFileBase64(path);
              const comma = dataUrl.indexOf(",");
              result.image_base64 = dataUrl.slice(comma + 1);
              result.mime_type = dataUrl.slice(5, comma).split(";")[0];

            }
            await mcpExecResult(requestId, result);
          } catch (e: unknown) {
            const msg = e instanceof Error && e.message ? String(e.message) : String(e);
            fail(msg.includes("附件目录") ? msg : `保存失败: ${msg}`);
          }
        })();
      };

      const existing = sessions.tabs.find(
        (t) => t.connectionId === connection_id && t.type === "terminal" && t.status === "connected",
      );
      if (existing?.sessionId) {
        captureTab(existing.id);
        return;
      }

      // 没有已连接的终端标签页：开一个新标签并等它连上后截图。
      // 复用 exec_in_tab 的新建 tab 路径语义（快照 id 识别本次新建的那个）。
      // 同样不抢前台：截图是后台请求，连上后只在用户原本没有活动标签时占位。
      const activeBefore = sessions.activeTabId;
      const idsBefore = new Set(sessions.tabs.map((t) => t.id));
      connect(config);
      sessions.activeTabId = activeBefore;
      let attempts = 0;
      // 30s 轮询上限（60 × 500ms），与三端超时预算对齐：GUI 侧 IPC 等 45s、
      // MCP 侧读 50s，都比这里大 —— 宁可 GUI 先超时回一条结构化错误，
      // 也不要前端还没连上 GUI 就已经答完了（那会变成假成功）。
      const maxAttempts = 60;
      const checkInterval = setInterval(() => {
        attempts++;
        const tab = sessions.tabs.find(
          (t) => !idsBefore.has(t.id) && t.connectionId === connection_id && t.type === "terminal",
        );
        if (tab?.status === "error") {
          clearInterval(checkInterval);
          activeScreenshotPolls.delete(checkInterval);
          fail(`连接失败：${tab.errorMessage || "请检查保险库是否已解锁"}`);
          return;
        }
        if (tab?.sessionId && tab.status === "connected") {
          clearInterval(checkInterval);
          activeScreenshotPolls.delete(checkInterval);
          markMcpTab(tab.id, {
            pid: event.payload.client_pid ?? 0,
            instanceId: event.payload.client_instance_id ?? "",
          });
          if (activeBefore === null) focusTabIfIdle(tab.id);
          captureTab(tab.id);
        } else if (attempts >= maxAttempts) {
          clearInterval(checkInterval);
          activeScreenshotPolls.delete(checkInterval);
          fail("连接超时，无法建立终端会话，截图未发起。");
        }
      }, 500);
      activeScreenshotPolls.add(checkInterval);
      return;
    }

    // ── exec_in_tab：在可见终端 tab 里执行命令并回传输出 ──
    if (action === "exec_in_tab" && event.payload.request_id && event.payload.command) {
      const requestId = event.payload.request_id;
      const command = event.payload.command;
      const taskId = event.payload.task_id || undefined;
      const timeoutMs = (event.payload.hard_timeout_secs || event.payload.timeout || 30) * 1000;
      const maxRuntimeMs = (event.payload.max_runtime_secs || 86400) * 1000;
      const idleTimeoutMs = (event.payload.idle_timeout_secs || 0) * 1000;
      let taskSessionId: string | undefined;
      let taskTabId = event.payload.tab_id || undefined;
      let taskUpdateTail = Promise.resolve();
      const updateTask = (eventUpdate: Record<string, unknown>) => {
        if (!taskId) return;
        const update = {
          task_id: taskId,
          connection: config.name || connection_id,
          connection_id,
          session_id: taskSessionId,
          tab_id: taskTabId,
          ...eventUpdate,
        };
        // Tauri commands are asynchronous: serialize this task's updates so a
        // slow output append cannot let a terminal state be overwritten by a
        // later running phase.
        taskUpdateTail = taskUpdateTail.then(() => mcpTaskUpdate(update)).catch((e) => {
          console.warn("[mcp-gui] task update failed:", e);
        });
      };
      // 进程级隔离键：连接 × MCP 客户端进程。pid 缺失（旧版 MCP 二进制）时
      // 落到 ":0"，与历史“共享单标签”行为兼容 —— 新版 MCP 一起升级即隔离。
      const processKey = `${connection_id}:${event.payload.client_pid ?? 0}`;

      // 互斥锁检查 + 陈旧锁自愈（阈值随本请求 timeout 放大）
      const lockStaleMs = Math.max(MCP_LOCK_STALE_MS, timeoutMs + 10_000);
      const existingLockAt = mcpExecLocks.get(processKey);
      if (existingLockAt !== undefined) {
        const lockAge = Date.now() - existingLockAt;
        if (lockAge > lockStaleMs) {
          console.warn(`[mcp-exec] stale lock on ${processKey} (${lockAge}ms old), force-releasing`);
          mcpExecLocks.delete(processKey);
        } else {
          const remainSec = Math.ceil((lockStaleMs - lockAge) / 1000);
          updateTask({
            status: "failed",
            phase: "waiting_for_lock",
            error: "上一条命令仍在本进程该服务器的终端中执行，命令未发送",
          });
          mcpExecResult(requestId, {
            ok: false,
            error:
              `上一条命令仍在本进程该服务器的终端中执行（已运行约 ${Math.round(lockAge / 1000)} 秒）。` +
              "交互式终端一次只能跑一条命令，请等待上一条结束后重试" +
              (remainSec > 0 ? `（预计最多再等 ${remainSec} 秒）` : "") +
              "。命令未发送到远端，可以安全重试；若确认旧命令已结束，" +
              "可在「MCP 记录」面板点该条目的「解除占用」立即释放。" +
              "后续如需运行耗时命令，请改用 `ssh_run`（异步，不受此锁限制，可用 `ssh_cancel` 取消），" +
              "或用 nohup 后台执行（如 `nohup pip install -e . > /tmp/log 2>&1 &`）后轮询日志文件。",
          });
          return;
        }
      }
      mcpExecLocks.set(processKey, Date.now());
      const sessionAllowedGranted = false;
      const clientInstanceId = event.payload.client_instance_id || "";
      const grantScope = `${clientInstanceId}:${connection_id}`;
      let sessionAllowedByMcp = false;
      if (clientInstanceId) {
        try {
          sessionAllowedByMcp = await mcpCheckSessionAllowed(connection_id, clientInstanceId);
        } catch (e) {
          console.warn("[mcp-gui] 授权查询失败，按未授权处理:", e);
        }
      }
      // 撤销信号：MCP 声称已授权但 GUI 已撤销 → 让 MCP 清除自己的标志
      const sessionRevoked = event.payload.session_allowed === true && !sessionAllowedByMcp;

      // 所有完成路径都要释放锁 + 回传结果。
      // command_sent 必须如实反映「命令是否已经写进 PTY」——MCP 侧据此决定
      // 能不能无头重跑：已经发出去的命令再跑一次，会在用户看不见的地方执行两遍。
      let commandSent = false;
      let settled = false;
      let cancelRequested = false;
      let cancelSent = false;
      // 超时后的晚到收敛开关：命令确实发出去了（command_sent）才保活。
      // 声明在外层，因为 finishExec 的取消闭包要能把它关掉。
      let lateWatch = false;
      let stopLateWatch: (() => void) | null = null;
      let commandSentAt = 0;
      // 兜底看门狗句柄：在 finishExec 之前声明，任何完成路径都能取消它。
      let watchdog: number | undefined;
      // 输出订阅的解绑钩子，由 runExec 在挂好监听后装入。finishExec 统一调用它，
      // 保证「看门狗超时」「硬超时」「正常收尾」三条路径都不会漏掉 IPC 监听。
      let stopOutput: (() => void) | null = null;
      let stopCommandTimer: (() => void) | undefined;
      // exit_code 允许 null：空闲回退时命令「是否跑完」未确认，如实上报 null
      // 而不是默认 0。completed 缺省视为 true（快命令的正常路径不带该字段）。
      const finishExec = (
        result: {
          ok: boolean;
          stdout?: string;
          exit_code?: number | null;
          completed?: boolean;
          error?: string;
          status?: "succeeded" | "failed" | "cancelled" | "timed_out" | "unknown";
          phase?: string;
          possible_remote_still_running?: boolean;
          output_truncated?: boolean;
          stdout_raw?: boolean;
        },
        opts?: { keepWatching?: boolean },
      ) => {
        if (settled) return;
        clearTimeout(watchdog);
        stopCommandTimer?.();
        settled = true;
        // keepWatching：硬超时后继续收输出，等本任务的 sentinel 结果行迟到。
        // 输出订阅与 capture 都不结束，否则晚到的结果行永远读不到。
        const keep = opts?.keepWatching === true;
        if (!keep) stopOutput?.();
        if (!keep && taskSessionId && taskId) {
          void mcpTaskUpdate({ task_id: taskId, session_id: taskSessionId, capture_end: true });
        }
        // 超时不是结束：命令可能仍占着这个终端。锁和取消句柄都留着，下一条
        // ssh_exec 会被明确拒绝（busy），而不是把第二条命令送进仍在跑第一条
        // 的 shell；之后由用户或调用方 `ssh_cancel` 发 Ctrl+C 才解锁。
        const execStatus = result.status ?? (result.ok ? "succeeded" : "failed");
        const stillOwnsTerminal =
          commandSent &&
          (execStatus === "timed_out" ||
            result.completed === false ||
            (execStatus === "failed" && result.possible_remote_still_running === true));
        if (!stillOwnsTerminal) {
          mcpExecLocks.delete(processKey);
          if (taskId) mcpExecTasks.delete(taskId);
        } else if (taskId) {
          mcpExecTasks.set(taskId, {
            connectionId: connection_id,
            cancel: () => {
              const sessionId = taskSessionId;
              mcpExecTasks.delete(taskId);
              mcpExecLocks.delete(processKey);
              // 用户明确取消：同时停掉硬超时后的晚到收敛，否则迟到的 sentinel
              // 结果行会把刚写入的 cancelled 覆盖成 succeeded / failed。
              lateWatch = false;
              stopLateWatch?.();
              if (!sessionId) return;
              void sshSend(sessionId, "\x03")
                .then(() => {
                  updateTask({
                    status: "cancelled",
                    phase: "cancelled",
                    error: "命令超时后已发送 Ctrl+C（ssh_cancel）",
                  });
                })
                .catch((e) => {
                  updateTask({
                    status: "failed",
                    phase: "failed",
                    error: `取消发送失败，远端进程可能仍在运行: ${e}`,
                    possible_remote_still_running: true,
                  });
                });
            },
          });
        }
        const payload: Record<string, unknown> = {
          ...result,
          command_sent: commandSent,
          executed_in: "gui",
        };
        if (mcpSessionAllowed(grantScope)) payload.session_allowed = true;
        if (sessionRevoked) payload.session_revoked = true;
        if (taskId) {
          const {
            status = result.ok ? "succeeded" : "failed",
            phase = result.ok ? "completed" : "failed",
            possible_remote_still_running = false,
            ...taskResult
          } = result;
          // Snapshot the final result before any delayed output timer can add
          // another running phase; the serialized tail preserves this order.
          const finalTaskResult: Record<string, unknown> = {
            ...taskResult,
            command_sent: commandSent,
            executed_in: "gui",
          };
          updateTask({
            status,
            phase,
            result: finalTaskResult,
            error: result.error,
            possible_remote_still_running,
            session_id: taskSessionId,
            tab_id: taskTabId,
          });
        }
        if (commandSent) {
          void auditRecordCommand({
            createdAt: Date.now(),
            connectionId: connection_id,
            connectionName: config.name || connection_id,
            source: "mcp",
            command,
            exitCode: typeof result.exit_code === "number" ? result.exit_code : null,
            result: result.ok ? "执行成功" : result.error || execStatus,
          }).catch(() => {});
        }
        mcpExecResult(requestId, payload);
      };

      const cancelExec = () => {
        if (settled || cancelSent) return;
        cancelRequested = true;
        cancelSent = true;
        const sessionId = taskSessionId;
        updateTask({ status: "cancelled", phase: "cancelling", error: "取消请求已接收", session_id: sessionId });
        if (!sessionId) {
          finishExec({ ok: false, status: "cancelled", phase: "cancelled", error: "任务已取消（尚未建立终端会话）" });
          return;
        }
        if (!commandSent) return; // runExec performs the deferred cancel before sending the command.
        void sshSend(sessionId, "\x03").then(() => {
          finishExec({ ok: false, status: "cancelled", phase: "cancelled", error: "任务已取消，已发送 Ctrl+C" });
        }).catch((e) => {
          finishExec({
            ok: false,
            status: "failed",
            phase: "failed",
            possible_remote_still_running: true,
            error: `取消失败，远端进程可能仍在运行: ${e}`,
          });
        });
      };
      if (taskId) {
        updateTask({
          status: "confirming",
          phase: "connecting",
          session_id: taskSessionId,
          tab_id: taskTabId,
        });
        mcpExecTasks.set(taskId, { connectionId: connection_id, cancel: cancelExec });
      }

      // 兜底看门狗：从拿到锁的这一刻起计时，覆盖确认弹窗、重连/建连、命令执行
      // 全链路。Rust 侧从 IPC 发出后就等待 timeout+10s，超时只会回一个信息量
      // 很低的 `exec timeout (Xs)`；这里把预算设在它之前（timeout+9s），保证 AI
      // 拿到的是一条可行动的中文原因。同时任何未预见的挂起（对话框无人点击、
      // sshSend 抛错、sentinel 丢失）都必然经由 finishExec 释放锁 —— 旧实现里
      // 这类挂起会让该连接一直锁到前端下一次超时，期间所有命令都被拒绝。
      watchdog = setTimeout(() => {
        finishExec({
          ok: false,
          ...execWatchdogOutcome(Math.round((timeoutMs + 9_000) / 1000), commandSent),
        });
      }, timeoutMs + 9_000);

      // 进程级标签解析：只复用本进程自己的专属标签（含轻量 mcp 标签与已升级的
      // terminal 标签，包括 open_in_gui 先打开的同实例终端），绝不落入用户手工会话。
      const owner = { pid: event.payload.client_pid ?? 0, instanceId: clientInstanceId };
      const existingTab = findExistingMcpTab(connection_id, owner);
      if (existingTab) mcpProcessTabs.set(processKey, existingTab.id);
      if (
        existingTab?.type === "terminal" &&
        (existingTab.status === "disconnected" || existingTab.status === "error")
      ) {
        updateTask({
          status: cancelRequested ? "cancelled" : "running",
          phase: cancelRequested ? "cancelling" : "reconnecting",
          tab_id: existingTab.id,
        });
      }

      const runExec = async (sessionId: string, tabId: string) => {
        if (settled) return;
        taskSessionId = sessionId;
        taskTabId = tabId;
        updateTask({
          status: cancelRequested ? "cancelled" : "running",
          phase: cancelRequested ? "cancelling" : "confirming",
          session_id: sessionId,
          tab_id: tabId,
        });
        if (cancelRequested) {
          await sshSend(sessionId, "\x03").catch(() => {});
          finishExec({ ok: false, status: "cancelled", phase: "cancelled", error: "任务已取消，已发送 Ctrl+C" });
          return;
        }
        // ── GUI 侧命令确认（黑名单命中时）──
        // fail-closed：show_in_gui 模式下这个对话框是唯一的确认门（服务端的
        // command_rules 分类在这条路径上根本不会被求值），因此规则加载或解析
        // 失败时必须照常弹窗，绝不能因为一次 IPC/IO 错误就放行。
        if (!sessionAllowedGranted && !sessionAllowedByMcp) {
          let needsConfirm = true;
          let policyError: string | null = null;
          try {
            needsConfirm = await checkCommandConfirmation(command);
          } catch (e) {
            policyError = e instanceof Error ? e.message : String(e);
            console.warn("[mcp-gui] 命令规则校验失败，按需确认处理:", e);
          }

          if (needsConfirm) {
            updateTask({ status: "confirming", phase: "awaiting_confirmation", session_id: taskSessionId });
            // 唯一允许抢前台的 exec 路径：确认框必须可见。普通执行不聚焦。
            void focusMainWindow().catch(() => {});
            setActiveTab(tabId);
            const connectionName = config.name || connection_id;
            const scope = connection_id;
            const reasons = await checkCommandDangerReasons(command).catch(() => [] as string[]);
            if (policyError) {
              reasons.unshift(`⚠ 无法校验命令规则（${policyError}），已按需确认处理`);
            }
            const decision = await showMcpConfirm(command, connectionName, reasons, scope, clientInstanceId);
            if (decision === "session") {
              const grantKey = `${clientInstanceId}:${connection_id}`;
              setMcpSessionAllowed(grantKey, true);
              await mcpSetSessionAllowed(connection_id, clientInstanceId, true).catch(() => {});
            } else if (decision === "deny") {
              finishExec({
                ok: false,
                status: "failed",
                phase: "denied",
                // 与 myshell-mcp.rs 的 denied_by_user_text() 保持同步——
                // 拒绝即硬性停止：AI 必须停下全部操作等待用户决定。
                error:
                  `⛔ 用户已拒绝高危操作：ssh_exec（在服务器 [${connectionName}] 执行命令: ${command}）。\n\n` +
                  "【硬性停止】请立即停止当前任务的所有后续操作：不要重试该命令，" +
                  "不要改用其他工具、路径或连接绕过，也不要继续任务中的下一步。\n" +
                  "请立即做两件事：\n" +
                  "1. 向用户输出当前任务说明：你正在执行什么任务、已完成哪些步骤、" +
                  "被拒绝的是哪一步、剩余计划是什么；\n" +
                  "2. 停止并等待用户明确答复。只有用户明确表示继续后才可以恢复操作，" +
                  "用户答复前不要发起任何 MCP 调用。",
              });
              return;
            }
          }
        }

        // sentinel 机制：命令后跟 `echo __MCP_DONE_<uuid>__:$?`，
        // 从输出流里截取命令回显与 sentinel 结果行之间的部分作为 stdout。
        const sentinel = `__MCP_DONE_${Math.random().toString(36).slice(2, 14)}__`;

        let outputBuf = "";
        let done = false;
        let timedOut = false;
        let lastDataAt = Date.now();
        let sawSentinelEcho = false;
        // 命令回显是否已出现：用来决定「可以发 sentinel 了」以及空闲兜底
        // 是否有意义（连命令都没送到时不该按空闲收场）。
        let sawCommandEcho = false;
        // 流式解码器：PTY 输出按 16ms/16KiB 批量 flush，一个多字节 UTF-8 字符
        // （中文）恰好被切成两片时，无状态 decode 会把前半段变成不可恢复的
        // U+FFFD。带 stream:true 的单实例解码器跨 chunk 保留那半个字符。
        const decoder = new TextDecoder("utf-8", { fatal: false });

        // 完成标记扫描抽到 terminalMarker.ts（面板控制台共用同一套规则）。
        // 去掉 ANSI/OSC 与 \r 的可见文本，仅用于提示符形态判断。
        // 续行（PS2）检测：shell 因上一条命令引号/heredoc 未闭合而停在 `>`
        // 时，我们注入的命令与 sentinel 都会被当作续行文本回显，每行带 `> `
        // 前缀且永不执行。正常执行时该行前缀是 PS1（`user@host:~$ `），`>`
        // 不在行首 —— 这就是判别式。命中即补 Ctrl+C 清场并快速失败，而不是
        // 让后续每条命令都静默失效（反馈 P0-2）。
        // 先截尾部再剥转义：只关心最后 4KB，却对整个缓冲做三次替换的话，远端
        // 每行触发一次回调时两万行输出要多花 8 秒。
        const detectContinuation = (buf: string): boolean =>
          /(?:^|\n)>\s*echo __MCP_DONE_/.test(
            buf
              .slice(-4096)
              .replace(/\x1b\][\s\S]*?(?:\x07|\x1b\\)/g, "")
              .replace(/\x1b\[[0-9;]*[a-zA-Z]/g, "")
              .replace(/\r/g, ""),
          );

        // 「提示符是否已回归」的判定在 terminalMarker.promptReturned：zsh +
        // wezterm 集成、折行、慢插件都会让 sentinel 结果行迟到或缺失，但提示符
        // 回归是可信的「命令已结束」信号（退出码未知，不是 0）。

        // 输出收尾：截 sentinel、归一化换行、剥命令回显与 helper 行（保留 ANSI 颜色）
        // completed=false 表示「没能确认命令跑完」（空闲回退/超时兜底），此时
        // exit_code 必须原样上报 null，不能默认成 0 —— 那会把未完成当成成功。
        // 但「提示符已回归」是强证据：命令确实结束了，只是 sentinel 没采到，
        // 此时升级为 completed=true（exit_code 仍是 null，不假装是 0）。
        const finalizeOutput = (exitCode: number | null, completed: boolean) => {
          done = true;
          // 截 sentinel、剥命令回显与 helper 行回显统一在 terminalMarker：
          // helper 行必须取最后一次出现，取第一次会把整段输出切掉（阶段 303）。
          // 刻意不清 ANSI：AI 看到的颜色与终端一致。
          const stdout = cleanCommandOutput(outputBuf, command, sentinel);

          // 兜底走到这里（sentinel 未采到）时再给一次诚实判定：提示符已回归
          // 就说明命令跑完了。exit_code 仍按 null 上报（未知，不是 0）。
          if (!completed && commandSent && promptReturned(outputBuf)) completed = true;

          // 非零退出码就是失败，与 pipe 通道、与下面的 settleLate 同一个口径。
          // 以前只看「跑完了没」，exit 1 也报 succeeded / ok: true，只看 status 的
          // 调用方会把失败当成功。
          const failed = completed && exitCode !== null && exitCode !== 0;
          // 提示符回归能确认命令已结束，但拿不到退出码：源头上报 unknown 而非
          // succeeded，与 Rust 侧 mcp_tasks 的任务状态口径保持一致。
          let resolvedStatus: "succeeded" | "failed" | "timed_out" | "unknown" = "succeeded";
          if (!completed) resolvedStatus = "timed_out";
          else if (exitCode === null) resolvedStatus = "unknown";
          else if (failed) resolvedStatus = "failed";
          // 没确认完成、命令又发出去了：它多半还在跑，保留监听等它的 sentinel
          // 结果行迟到（规则见 startLateWatch）。默认超时 30s、空闲回退 12s，
          // 长命令几乎总是先走到这里，而不是硬超时。
          const keep = !completed && commandSent;
          if (keep) startLateWatch();
          finishExec(
            {
              ok: completed && !failed,
              status: resolvedStatus,
              phase: completed ? "completed" : "timed_out",
              possible_remote_still_running: !completed,
              stdout,
              // 退出码永远是「已知就上报，未知就 null」：未确认完成 → null；
              // 确认完成但 sentinel 没采到退出码（提示符回归兜底）→ 仍是 null。
              // 默认成 0 会把「没等到结果」伪装成干净成功。
              exit_code: completed ? exitCode : null,
              completed,
              ...(failed ? { error: `远端命令退出码 ${exitCode}` } : {}),
              ...(!completed ? { error: "未能确认命令完成，远端进程可能仍在运行" } : {}),
              // 保活期间按输出文件原文给（带 cursor 可增量读命令后续的进度），
              // 与硬超时同一种呈现；收敛时 settleLate 会整体替换成裁剪版。
              ...(keep ? { stdout_raw: true } : {}),
            },
            keep ? { keepWatching: true } : undefined,
          );
        };

        // 硬超时后的晚到收敛：只认「本任务的 sentinel 结果行」，提示符回归不算。
        // 提示符在命令还在跑时也可能出现（PS2、慢插件重绘），据此放锁会让下一条
        // 命令插进同一个 PTY —— 那正是这次要修的锁死问题的反面。
        const stopLateCapture = () => {
          if (taskSessionId && taskId) {
            void mcpTaskUpdate({ task_id: taskId, session_id: taskSessionId, capture_end: true });
          }
        };
        const settleLate = (exitCode: number) => {
          if (!lateWatch) return;
          lateWatch = false;
          stopLateWatch?.();
          stopOutput?.();
          stopLateCapture();
          mcpExecLocks.delete(processKey);
          if (taskId) mcpExecTasks.delete(taskId);
          const ok = exitCode === 0;
          const stdout = cleanCommandOutput(outputBuf, command, sentinel);
          updateTask({
            status: ok ? "succeeded" : "failed",
            phase: "completed",
            possible_remote_still_running: false,
            result: {
              ok,
              status: ok ? "succeeded" : "failed",
              phase: "completed",
              completed: true,
              exit_code: exitCode,
              stdout,
              command_sent: true,
              executed_in: "gui",
              late_settled: true,
              ...(ok ? {} : { error: `命令在超时后才结束，退出码 ${exitCode}` }),
            },
          });
        };
        // 保活到期：只收尾监听与 capture，任务状态保持 timed_out（远端确实没在
        // 这段时间内给出结果行），锁继续留给 ssh_cancel。
        const endLateWatch = () => {
          if (!lateWatch) return;
          lateWatch = false;
          stopOutput?.();
          stopLateCapture();
        };
        // 开始晚到收敛：保留输出订阅，最多等到命令跑满 max_runtime_secs。硬超时、
        // 12 秒空闲回退、调用方的 idle_timeout 三条超时路径共用 —— 漏掉任何一条，
        // 那条路径上的任务就会永远停在 timed_out（阶段 303 第一版只接了硬超时）。
        const startLateWatch = () => {
          lateWatch = true;
          const lateTimer = window.setTimeout(
            () => endLateWatch(),
            Math.max(1000, maxRuntimeMs - (Date.now() - commandSentAt)),
          );
          stopLateWatch = () => clearTimeout(lateTimer);
        };
        // 会话断了（标签被关、网络断开、MCP 客户端退出）：远端命令的结果再也采
        // 不到。不收尾的话，运行中的任务会走空闲回退再进 24 小时保活，一直停在
        // 「可能在跑」，调用方只能等自己的超时。收成 unknown：跑没跑完不知道，
        // 远端进程可能还在，不能让调用方按「已结束」处理。
        const settleDisconnected = () => {
          if (settled) return;
          done = true;
          lateWatch = false;
          stopLateWatch?.();
          const stdout = cleanCommandOutput(outputBuf, command, sentinel);
          finishExec({
            ok: false,
            status: "unknown",
            phase: "unknown",
            possible_remote_still_running: commandSent,
            completed: false,
            exit_code: null,
            stdout,
            // 命令没跑完就断了，原文比裁剪版更完整。
            stdout_raw: true,
            error: commandSent
              ? "连接已断开，无法确认命令结果（远端进程可能仍在运行）"
              : "连接在命令发送前就断开了，命令未执行",
          });
          // 会话已经没了，锁没有意义：不放掉的话同连接的下一条命令要等它过期。
          mcpExecLocks.delete(processKey);
          if (taskId) mcpExecTasks.delete(taskId);
        };

        const scanForMarker = createMarkerScanner(sentinel);
        // 逐片检测只看最近 8KB，不碰 outputBuf：索引一条不断追加的长字符串，每片
        // 都会触发一次整串拷贝，远端每行触发一次回调时输出越长越卡（实测六万行
        // 光拷贝就要 10 秒）。outputBuf 只在收尾时整体读一次。
        let tailText = "";
        const unlistenClosed = await onSshClosed(sessionId, () => settleDisconnected());
        const unlistenOutput = await onSshOutput(sessionId, (data) => {
          if (done && !lateWatch) return;
          lastDataAt = Date.now();
          if (idleTimeoutMs > 0) idleDeadline = Date.now() + idleTimeoutMs;
          const chunk = decoder.decode(data, { stream: true });
          outputBuf += chunk;
          tailText = (tailText + chunk).slice(-8192);

          const MAX_OUTPUT = 4 * 1024 * 1024;
          if (outputBuf.length > MAX_OUTPUT) {
            outputBuf = outputBuf.slice(-MAX_OUTPUT);
            scanForMarker.reset(outputBuf.length);
          }
          const found = scanForMarker.scan(chunk);

          // 晚到收敛：只认本任务的 sentinel 结果行。
          if (done) {
            if (found) settleLate(found[1]);
            return;
          }

          if (!sawSentinelEcho && tailText.includes(`echo ${sentinel}`)) {
            sawSentinelEcho = true;
          }
          if (!sawCommandEcho) {
            // 回显一旦出现就停。
            const probe = command.split(/\r?\n/)[0].trim().slice(0, 120);
            const visible = visibleTerminalText(tailText);
            if (probe && visible.includes(probe)) sawCommandEcho = true;
          }

          // 续行自愈：一旦看到 sentinel 回显带 `> ` 前缀，说明 shell 仍停在
          // PS2（上一条命令引号未闭合）。此时发 Ctrl+C 清场并直接失败——
          // 继续等只会让每条命令都静默失效（反馈 P0-2：连续 7 次全部进 `>`）。
          if (!done && detectContinuation(tailText)) {
            // This is the pre-existing PS2 recovery path, not timeout handling.
            sshSend(sessionId, "\x03").catch(() => {});
            finishExec({
              ok: false,
              status: "failed",
              phase: "failed",
              error:
                "上一命令的引号/heredoc 未闭合，shell 仍处于续行（>）状态，本条命令未被执行。" +
                "已自动发送 Ctrl+C 恢复提示符；请重试，并检查前一条命令是否缺少闭合引号。",
            });
            return;
          }

          // 折行容错匹配：回显被 readline 折行时会插入光标移动转义，
          // 直接在原始串上匹配结果行会脱靶（terminalMarker 负责剥离）。
          if (!found) return;
          const [matchIndex, exitCode] = found;
          outputBuf = outputBuf.slice(0, matchIndex);
          finalizeOutput(exitCode, true);
        });
        // 监听已挂好 —— 交给 finishExec 统一解绑（看门狗/硬超时/正常收尾都走它）。
        stopOutput = () => {
          unlistenOutput();
          unlistenClosed();
        };

        // 硬超时计时器必须先于「发命令」注册：sshSend 自身失败时旧代码会直接
        // 抛出，两条 setInterval 与硬超时全都还没挂上——前端从此对这条请求永久
        // 沉默，Rust 只能干等到 timeout+10s 回一个 `exec timeout`。现在无论
        // sshSend 成功还是抛错，都有计时器兜住并回结果。
        //
        // 三层完成策略：sentinel 结果行 → 空闲回退 → 硬超时。
        // 空闲阈值 12s：带 shell integration 钩子/慢插件的远端 shell 在提示符
        // 重绘期间可能 5s 没有新字节，旧阈值把已跑完的命令判成 timed_out，
        // 随后锁死该连接。12s 仍低于默认调用预算（60s），不会拖垮调用方。
        const IDLE_TIMEOUT_MS = 12_000;
        let idleCheck: number | undefined;
        let idleDeadline = idleTimeoutMs > 0 ? Date.now() + idleTimeoutMs : 0;
        const runtimeTimeout = window.setTimeout(() => {
          if (!done && !timedOut) {
            timedOut = true;
            clearInterval(idleCheck);
            done = true;
            finishExec({ ok: false, status: "timed_out", phase: "timed_out", possible_remote_still_running: true, completed: false, exit_code: null, error: `任务达到最大运行时长 ${event.payload.max_runtime_secs || 86400} 秒，未自动终止远端进程` });
          }
        }, maxRuntimeMs);
        const hardTimeout = window.setTimeout(() => {
          if (!done && !timedOut) {
            timedOut = true;
            clearInterval(idleCheck);
            done = true;
            // Timeout is not termination: leave the remote process alone so a
            // later cancel_task can target it without racing an automatic Ctrl-C.
            //
            // 但超时也不是终点：命令还在跑，它的 sentinel 结果行可能几分钟后才
            // 到。此时保留输出订阅（keepWatching），晚到收敛由 settleLate 把任务
            // 从 timed_out 升级成真实终态并释放锁 —— 否则任务永远停在 timed_out，
            // 调用方只能靠翻日志和时间戳自己判断（阶段 303 的第二个缺陷）。
            const keep = commandSent;
            if (keep) startLateWatch();
            finishExec(
              {
                ok: false,
                ...execHardTimeoutOutcome(Math.round(timeoutMs / 1000), commandSent),
                completed: false,
                exit_code: null,
                // 这是原始缓冲，不是裁剪版：带上 stdout_raw，Rust 侧才按输出文件
                // 原文给，调用方也能用 ssh_status 的 cursor 增量读后续输出。
                stdout: outputBuf,
                stdout_raw: true,
              },
              keep ? { keepWatching: true } : undefined,
            );
          }
        }, timeoutMs);
        stopCommandTimer = () => { clearTimeout(hardTimeout); clearTimeout(runtimeTimeout); };

        try {
          // TERM 显式声明（P0-3）：gui 通道的 PTY 由 ssh.rs 以
          // `xterm-256color` 申请，但 TERM 变量是否真的到远端取决于 sshd 的
          // AcceptEnv —— 没声明时远端 shell 报
          // `TERM environment variable not set.`，`clear` 之类依赖 terminfo
          // 的命令行为不确定（这正是「像终端又不是终端」的中间态）。
          //
          // 每会话只探针一次：探针本身是一次往返，且它的输出会进入
          // outputBuf —— 必须先于 sentinel 订阅之前发完并等待其回显归位，
          // 否则探针输出会被算进命令 stdout。做法：探针在订阅输出前发送，
          // 用一个独立的一次性监听只吞这一行。
          await ensureTermDeclared(sessionId);
          if (settled) return;
          if (cancelRequested) {
            await sshSend(sessionId, "\x03");
            finishExec({ ok: false, status: "cancelled", phase: "cancelled", error: "任务已取消，已发送 Ctrl+C" });
            return;
          }
          updateTask({ status: "running", phase: "sending_command", session_id: sessionId, tab_id: taskTabId });
          if (taskId) {
            await mcpTaskUpdate({ task_id: taskId, session_id: sessionId, capture_start: true });
          }
          // 监听挂好后再发命令（先订阅后发送，避免快命令输出丢失）
          await sshSend(sessionId, command + "\n");
          // 从这一刻起命令已经在远端跑了——后续任何失败（硬超时、sentinel 丢失、
          // IPC 断开）都必须在结果里如实标记，MCP 才知道不能无头重跑。
          commandSent = true;
          commandSentAt = Date.now();
          void addCommandHistory(connection_id, command).catch(() => {});
          // 发 sentinel 前等到首字节（命令回显或任何输出），而不是固定 80ms：
          // 带 shell integration 钩子的 shell 在 preexec/precmd 重绘期间收到第二行，
          // 回显会和提示符绘制交错，增大结果行被转义拆开的概率。注意 PTY 输入
          // 是字节流、顺序由缓冲保证 —— 完成判定的根因修复在 findMarkerResult，
          // 这里只是减少干扰。300ms 上限：无回显环境不比原来慢多少。
          {
            const firstByteDeadline = Date.now() + 300;
            while (!settled && !done && Date.now() < firstByteDeadline) {
              if (outputBuf.length > 0) break;
              await new Promise<void>((resolve) => setTimeout(resolve, 10));
            }
          }
          if (done || timedOut) clearInterval(idleCheck);
          if (settled) return;
          if (cancelRequested) {
            await sshSend(sessionId, "\x03");
            finishExec({ ok: false, status: "cancelled", phase: "cancelled", error: "任务已取消，已发送 Ctrl+C" });
            return;
          }
          if (cancelSent && !settled) return;
          updateTask({ status: "running", phase: "executing", session_id: sessionId, tab_id: taskTabId });
          await sshSend(sessionId, `echo ${sentinel}:$?\n`);
        } catch (e) {
          finishExec({
            ok: false,
            status: cancelRequested ? "cancelled" : commandSent ? "timed_out" : "failed",
            phase: cancelRequested ? "cancelled" : commandSent ? "timed_out" : "failed",
            possible_remote_still_running: commandSent && !cancelRequested,
            error: cancelRequested ? `任务已取消，但发送 Ctrl+C 失败: ${e}` : `命令发送失败: ${e}`,
          });
          return;
        }

        idleCheck = setInterval(() => {
          if (done || timedOut) {
            clearInterval(idleCheck);
            return;
          }
          if (idleTimeoutMs > 0 && idleDeadline > 0 && Date.now() >= idleDeadline) {
            clearInterval(idleCheck);
            timedOut = true;
            done = true;
            // 提示符没回来就还在跑：同样保留监听等 sentinel 结果行（见 startLateWatch）。
            const keep = commandSent && !promptReturned(outputBuf);
            if (keep) startLateWatch();
            finishExec(
              { ok: false, status: "timed_out", phase: "timed_out", possible_remote_still_running: true, completed: false, exit_code: null, error: `任务空闲超过 ${event.payload.idle_timeout_secs} 秒，未自动终止远端进程` },
              keep ? { keepWatching: true } : undefined,
            );
            return;
          }
          // 只要命令回显出现过就允许按空闲收场：shell 已接收命令，长时间
          // 无字节说明它结束了（promptReturned 会据此升级为 completed=true）。
          if ((sawSentinelEcho || sawCommandEcho) && Date.now() - lastDataAt >= IDLE_TIMEOUT_MS) {
            clearInterval(idleCheck);
            // 兜底收场：先按未确认提交，finalizeOutput 再依据提示符回归
            // 决定是否升级为「已完成，退出码未知」。
            finalizeOutput(null, false);
          }
        }, 1000);

      };

      if (
        existingTab &&
        existingTab.type === "terminal" &&
        existingTab.status === "connected" &&
        existingTab.sessionId
      ) {
        // 快路径：终端标签已连接，直接执行
        taskTabId = existingTab.id;
        updateTask({ tab_id: taskTabId });
        focusTabIfIdle(existingTab.id);
        runExec(existingTab.sessionId, existingTab.id).catch((e) => {
          finishExec({ ok: false, error: `执行失败: ${e}` });
        });
      } else if (
        existingTab &&
        existingTab.type === "terminal" &&
        (existingTab.status === "disconnected" || existingTab.status === "error")
      ) {
        // 重连路径：原地重连（保留 scrollback）后执行
        focusTabIfIdle(existingTab.id);
        reconnectOne(existingTab.id).then(async (ok) => {
          if (!ok) {
            const latest = getTab(existingTab.id);
            finishExec({
              ok: false,
              error: `会话已断开且重连失败：${latest?.errorMessage || existingTab.errorMessage || "请检查网络和保险库是否解锁"}`,
            });
            return;
          }
          const reconnected = getTab(existingTab.id);
          if (reconnected?.sessionId && reconnected.status === "connected") {
            taskSessionId = reconnected.sessionId;
            taskTabId = reconnected.id;
            updateTask({ session_id: taskSessionId, tab_id: taskTabId });
            runExec(reconnected.sessionId, reconnected.id).catch((e) => {
              finishExec({ ok: false, error: `执行失败: ${e}` });
            });
          } else {
            finishExec({ ok: false, error: "重连后未找到会话" });
          }
        }).catch((e) => {
          finishExec({ ok: false, error: `重连失败: ${e}` });
        });
      } else {
        // 原地升级或新建 MCP 专属标签：已有轻量 mcp 标签（先由 mcp_activity 建立）
        // 时直接原地升级为 terminal 并建连，保留 tab.id、记录与侧栏状态；全程不抢
        // 占用户当前活动标签焦点。
        const targetTab = existingTab ?? findOrCreateMcpTab(config, owner);
        taskTabId = targetTab.id;
        updateTask({
          status: cancelRequested ? "cancelled" : "running",
          phase: cancelRequested ? "cancelling" : "connecting",
          tab_id: taskTabId,
        });
        upgradeMcpTabToTerminal(targetTab.id, config)
          .then((ok) => {
            if (settled) return;
            const latest = getTab(targetTab.id);
            if (!ok || !latest?.sessionId || latest.status !== "connected") {
              finishExec({
                ok: false,
                error: `连接失败：${latest?.errorMessage || "请检查保险库是否已解锁"}`,
              });
              return;
            }
            markMcpTab(latest.id, owner);
            mcpProcessTabs.set(processKey, latest.id);
            taskSessionId = latest.sessionId;
            taskTabId = latest.id;
            updateTask({ session_id: taskSessionId, tab_id: taskTabId });
            focusTabIfIdle(latest.id);
            runExec(latest.sessionId, latest.id).catch((e) => {
              finishExec({ ok: false, error: `执行失败: ${e}` });
            });
          })
          .catch((e) => {
            finishExec({ ok: false, error: `连接失败: ${e}` });
          });
      }
      return;
    }

    // ── open_connection：打开/聚焦 tab（fire-and-forget）──
    if (action !== "open_connection") return;

    const tab_type = event.payload.tab_type || "auto";
    const focus_existing = event.payload.focus_existing ?? true;

    const wantType: "terminal" | "sftp" | "auto" = tab_type === "sftp" ? "sftp" : tab_type === "terminal" ? "terminal" : "auto";

    if (focus_existing) {
      const existing = sessions.tabs.find((t) => {
        if (t.connectionId !== connection_id || t.type === "mcp") return false;
        if (wantType === "sftp") return t.type === "sftp";
        if (wantType === "terminal") return t.type === "terminal";
        return true;
      });
      if (existing) {
        // open_connection 的语义就是「打开并聚焦」——这里保留切页，它是
        // MCP 客户端显式请求的（如 open_in_gui 工具），不是每次 exec 的副作用。
        sessions.activeTabId = existing.id;
        if (event.payload.request_id) {
          const connected = existing.status === "connected" && !!existing.sessionId;
          void mcpExecResult(event.payload.request_id, {
            ok: connected,
            connection_id,
            tab_id: existing.id,
            status: existing.status,
            ...(connected ? {} : { error: existing.errorMessage || "标签尚未连接" }),
          });
        }
        return;
      }
    }

    const idsBefore = new Set(sessions.tabs.map((t) => t.id));
    void connect(wantType === "sftp" && (config.conn_type === "ssh" || config.conn_type === "sftp" || !config.conn_type)
      ? { ...config, conn_type: "sftp" }
      : config);
    const requestId = event.payload.request_id;
    if (!requestId) return;
    let attempts = 0;
    const timer = window.setInterval(() => {
      attempts += 1;
      const tab = sessions.tabs.find((t) => !idsBefore.has(t.id) && t.connectionId === connection_id);
      if (tab?.status === "error") {
        window.clearInterval(timer);
        void mcpExecResult(requestId, { ok: false, connection_id, tab_id: tab.id, error: tab.errorMessage || "连接失败" });
      } else if (tab?.status === "connected" && tab.sessionId) {
        window.clearInterval(timer);
        // 新建的标签归发起 open_in_gui 的 MCP 实例所有：进程退出/空闲时自动
        // 关闭并断开（已存在的标签不打标 —— 那可能是用户自己打开的）。
        const pid = event.payload.client_pid ?? 0;
        markMcpTab(tab.id, {
          pid,
          instanceId: event.payload.client_instance_id ?? "",
        });
        if (tab.type === "terminal") {
          mcpProcessTabs.set(`${connection_id}:${pid}`, tab.id);
        }
        void mcpExecResult(requestId, { ok: true, connection_id, tab_id: tab.id, status: tab.status });
      } else if (attempts >= 60) {
        window.clearInterval(timer);
        void mcpExecResult(requestId, { ok: false, connection_id, error: "连接超时" });
      }
    }, 500);
  });
  // 注册表清理：用户关掉某进程的终端标签后，其注册项随之失效，下次 exec
  // 会为该进程开新标签（而不是复用已死的 tabId）。
  const stopWatch = watch(
    () => sessions.tabs.map((t) => t.id).join(","),
    () => {
      const live = new Set(sessions.tabs.map((t) => t.id));
      for (const [key, tabId] of mcpProcessTabs) {
        if (!live.has(tabId)) mcpProcessTabs.delete(key);
      }
    },
  );

  // 30s 巡检：心跳超时（进程已死，覆盖崩溃与 kill -9）→ 回收标签、断开连接、
  // 清授权；进程存活但长时间无调用 → 关标签释放 SSH（运行中的任务跳过）。
  const mcpSweep = window.setInterval(() => {
    const now = Date.now();
    for (const [instanceId, state] of mcpClients) {
      if (now - state.lastSeen > MCP_CLIENT_STALE_MS) {
        forgetMcpClient(instanceId);
        closeMcpOwnedTabs(instanceId, true);
      } else if (now - state.lastActivityAt > MCP_CLIENT_IDLE_CLOSE_MS) {
        // 重置计时：仍被占用的标签本周期跳过，下个周期再试，避免每 30s 重复扫描。
        state.lastActivityAt = now;
        closeMcpOwnedTabs(instanceId, false);
      }
    }
  }, 30_000);

  return () => {
    unlisten();
    stopWatch();
    clearInterval(mcpSweep);
    mcpClients.clear();
    syncAlivePids();
    // 截图轮询的卸载清理：桥断开时还有轮询在跑（前端正在等新标签连上），
    // 这里必须停 —— 否则 interval 会带着 sessions.tabs 引用转到应用结束。
    for (const handle of activeScreenshotPolls) clearInterval(handle);
    activeScreenshotPolls.clear();
    mcpExecTasks.clear();
  };
}
