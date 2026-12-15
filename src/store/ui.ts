// 界面壳层状态：主题、布局尺寸、多窗口、全局对话框开关。
// 与模板 unified-ui-vue 的 store/ui.ts 同构，但保留 MyShell 自己的状态域划分
// 与 localStorage key（用户无感升级）。
import { reactive } from "vue";
import { normalizeThemeMode, resolveThemeDark, type ThemeMode } from "@/utils/theme";
import type { McpActivityEntry } from "@/composables/mcpActivity";

export type ThemeChoice = ThemeMode;

interface UiState {
  themeChoice: ThemeChoice;
  isDark: boolean;
  /** 侧栏是否隐藏 + 宽度（宽度持久化 key 沿用旧版）。
   *  注意语义：早期版本是「折叠成 44px 窄条」，现改为**完全隐藏**
   *  （壳层第一列归零 + display:none），入口只有顶栏最左一枚 ☰。 */
  sidebarCollapsed: boolean;
  sidebarWidth: number;
  /** 右侧副屏宽度（普通会话 AI 助手与 MCP 会话记录栏共用的布局偏好；
   *  面板开合状态已下沉到每个会话标签的 tab.sidePanelOpen）。 */
  aiPanelWidth: number;
  /** 多窗口模式 */
  multiWindowMode: boolean;
  multiWindowIds: string[];
  showMultiWindowPicker: boolean;
  /** 应用信息 */
  appVersion: string;
  updateAvailable: boolean;
  /** 全局对话框开关（旧 App.tsx 的 useState 群收口于此） */
  showSettings: boolean;
  showQuickCommands: boolean;
  qcInitialConnectionId: string | null;
  showFeedback: boolean;
  showRecycle: boolean;
  about: { open: boolean; mode: "whatsnew" | "about" };
  statsPrompt: { version: string } | null;
  mwOverflowPrompt: { ids: string[]; cap: number } | null;
  /** MCP 危险命令确认（GUI 对话框形态；resolver 见 mcpConfirmResolver） */
  mcpConfirm: {
    command: string;
    connectionName: string;
    scope: string;
    clientInstanceId?: string;
    reasons: string[];
  } | null;
  /** 会话授权按 MCP 客户端实例与连接 ID 隔离，空闲 30 分钟失效。 */
  mcpSessionAllowedScopes: Record<string, number>;
  /** MCP 调用时是否自动展开被调用的 MCP 专属会话自己的右侧记录栏（设置 → MCP 支持）。
   *  关闭后不再自动展开；且绝不打扰用户当前正在看的其他会话。 */
  showMcpActivity: boolean;
  /** MCP 最近一次活动（SFTP 面板据此在 MCP 文件操作成功后自动刷新目录）。 */
  mcpActivity: {
    operationId: string;
    connectionId: string;
    connectionName: string;
    tool: string;
    channel: string;
    status: "running" | "succeeded" | "failed" | "timed_out" | "cancelled" | "unknown";
  } | null;
  /** 本次运行检测到的 MCP 服务版本（来自心跳，去重）。设置页用来显示
   *  与 GUI 的版本是否一致；空数组 = 还没有 MCP 进程连上过。 */
  mcpClientVersions: string[];
  /** 当前存活（有心跳）的 MCP 服务器 pid；面板据此标注「已退出」。 */
  mcpAlivePids: number[];
  /** MCP 调用历史（最近 200 条，仅内存）：覆盖 gui / pipe / ssh_run 等全部
   *  通道，面板按 MCP 服务器进程分组。不持久化、不写日志。 */
  mcpActivityLog: McpActivityEntry[];
  /** 界面字号基准（px，12-18）。写进 html 内联样式 --fs-scale = uiFontPx / 14。
   *  之所以存 px 而非倍率：滑杆刻度是 px，存倍率每次进出要来回换算，
   *  而 px 是用户真正想控制的东西。 */
  uiFontPx: number;
  /** 界面动效总开关。关掉时挂 html.motion-off，由 app.css 一次性掐断。 */
  motionEnabled: boolean;
  /** 终端回滚缓冲行数。xterm 默认只有 1000，查看长日志时不够用。 */
  terminalScrollback: number;
  /** 会话标签方向：顶部横条（默认）或左侧竖栏。 */
  tabSide: "top" | "left";
  /** 左侧竖栏是否启用「自动收起」（默认关闭）。 */
  tabRailAutoCollapse: boolean;
  /** 左侧竖栏当前是否已收起。 */
  tabRailCollapsed: boolean;
}

const PERSIST_KEY = "myshell.ui.prefs";

/** 界面字号滑杆边界（px）。基线 14px 与 app.css 的 --fs-* 阶梯一致。 */
export const UI_FONT_PX_MIN = 12;
export const UI_FONT_PX_MAX = 18;
export const UI_FONT_PX_DEFAULT = 14;

/** 终端回滚缓冲（行）。xterm 默认只有 1000，长日志一天的量都装不下；
 *  上限 50000 防止单个终端把内存吃到不可控（每行约 1-2 KB）。 */
export const TERMINAL_SCROLLBACK_MIN = 1000;
export const TERMINAL_SCROLLBACK_MAX = 50000;
export const TERMINAL_SCROLLBACK_DEFAULT = 10000;

function readPersisted(): Partial<UiState> {
  try {
    return JSON.parse(localStorage.getItem(PERSIST_KEY) ?? "{}") as Partial<UiState>;
  } catch {
    return {};
  }
}

const persisted = readPersisted();

/**
 * Only these keys may come back from localStorage.
 *
 * The blob was previously spread wholesale over the defaults, so ANY key it
 * contained won — including `mcpSessionAllowed`, a security flag that
 * `persistUi()` deliberately never writes. A stale blob from an older build,
 * or one written by any other code path on the machine, would therefore grant
 * "all dangerous MCP commands allowed for this session" at startup, silently
 * suppressing the confirmation dialog.
 *
 * (Note: JSON.parse + spread cannot pollute Object.prototype, so this is
 * untrusted-input acceptance rather than prototype pollution.)
 */
const PERSISTED_KEYS = [
  "themeChoice",
  "sidebarCollapsed",
  "showMcpActivity",
  "tabSide",
  "tabRailAutoCollapse",
  "tabRailCollapsed",
] as const;

/** 系统主题变化只在跟随模式下生效；手动选择不会被系统偏好盖回去。 */
function onSystemThemeChange(): void {
  if (ui.themeChoice === "system") applyTheme();
}

if (typeof window !== "undefined" && typeof window.matchMedia === "function") {
  window.matchMedia("(prefers-color-scheme: dark)").addEventListener("change", onSystemThemeChange);
}

function pickPersisted(): Partial<UiState> {
  const out: Record<string, unknown> = {};
  for (const k of PERSISTED_KEYS) {
    const v = (persisted as Record<string, unknown>)[k];
    if (v !== undefined) {
      if (k === "themeChoice") out[k] = normalizeThemeMode(v);
      else if (k === "tabSide") out[k] = v === "left" ? "left" : "top";
      else out[k] = v;
    }
  }
  return out as Partial<UiState>;
}

export const ui = reactive<UiState>({
  themeChoice: "dark",
  isDark: true,
  sidebarCollapsed: false,
  sidebarWidth: 240,
  aiPanelWidth: 380,
  multiWindowMode: false,
  multiWindowIds: [],
  showMultiWindowPicker: false,
  appVersion: "",
  updateAvailable: false,
  showSettings: false,
  showQuickCommands: false,
  qcInitialConnectionId: null,
  showFeedback: false,
  showRecycle: false,
  about: { open: false, mode: "about" },
  statsPrompt: null,
  mwOverflowPrompt: null,
  mcpConfirm: null,
  showMcpActivity: true,
  mcpSessionAllowedScopes: {},
  mcpActivity: null,
  mcpActivityLog: [],
  mcpClientVersions: [],
  mcpAlivePids: [],
  uiFontPx: 14,
  motionEnabled: true,
  terminalScrollback: TERMINAL_SCROLLBACK_DEFAULT,
  tabSide: "top",
  tabRailAutoCollapse: false,
  tabRailCollapsed: false,
  ...pickPersisted(),
});

// 初始化持久化的数值字段（带边界钳制，沿用旧版语义）。
// 注意 getItem 返回 null 时 Number(null)=0（不是 NaN），若直接 Number.isFinite(0)
// 为真会把空存储钳到下限——全新安装/存储失忆时会拿到 200px 而非默认宽度。
// 因此 null 一律按 NaN 处理（视作"未存储"，走默认值）。
{
  const rawSidebar = localStorage.getItem("myshell.sidebarWidth");
  const storedSidebar = rawSidebar === null ? NaN : Number(rawSidebar);
  if (Number.isFinite(storedSidebar)) ui.sidebarWidth = Math.min(560, Math.max(200, storedSidebar));
  const rawAi = localStorage.getItem("myshell.aiPanelWidth");
  const storedAi = rawAi === null ? NaN : Number(rawAi);
  if (Number.isFinite(storedAi)) ui.aiPanelWidth = Math.min(720, Math.max(300, storedAi));
  const storedTheme = localStorage.getItem("myshell-theme-choice");
  if (storedTheme !== null) ui.themeChoice = normalizeThemeMode(storedTheme);
  // 界面字号：null 视作未存储（Number(null)=0 会把空存储钳到下限）
  const rawFont = localStorage.getItem("myshell-ui-font-px");
  const storedFont = rawFont === null ? NaN : Number(rawFont);
  if (Number.isFinite(storedFont)) {
    ui.uiFontPx = Math.min(UI_FONT_PX_MAX, Math.max(UI_FONT_PX_MIN, Math.round(storedFont)));
  }
  ui.motionEnabled = localStorage.getItem("myshell-motion-enabled") !== "0";
  const rawScrollback = localStorage.getItem("myshell-terminal-scrollback");
  const storedScrollback = rawScrollback === null ? NaN : Number(rawScrollback);
  if (Number.isFinite(storedScrollback)) {
    ui.terminalScrollback = Math.min(
      TERMINAL_SCROLLBACK_MAX,
      Math.max(TERMINAL_SCROLLBACK_MIN, Math.round(storedScrollback)),
    );
  }
  // 字号与动效偏好必须在这一刻就落到 html 上：main.ts 里 applyTheme() 紧随
  // 本模块之后调用，首帧渲染前必须已有正确倍率，否则会先按 14px 画一帧再跳。
  applyUiAppearance();
}

export function persistUi(): void {
  const snapshot = {
    themeChoice: ui.themeChoice,
    sidebarCollapsed: ui.sidebarCollapsed,
    showMcpActivity: ui.showMcpActivity,
    tabSide: ui.tabSide,
    tabRailAutoCollapse: ui.tabRailAutoCollapse,
    tabRailCollapsed: ui.tabRailCollapsed,
  };
  localStorage.setItem(PERSIST_KEY, JSON.stringify(snapshot));
}

/** 把主题应用到文档根：html.dark/.light 供 myui / Element Plus 使用，
 *  html[data-theme] 供 MyShell 令牌层（themes.ts 预设覆盖其上）使用。
 *  配色预设的 UI 变量由 store/appearance.ts 响应 isDark 变化自行重应用。 */
export function applyTheme(): void {
  ui.themeChoice = normalizeThemeMode(ui.themeChoice);
  ui.isDark = resolveThemeDark(ui.themeChoice);
  const root = document.documentElement;
  root.classList.toggle("dark", ui.isDark);
  root.classList.toggle("light", !ui.isDark);
  // DOM 与主题预设只消费实际明暗；system 仅作为用户偏好保存在 store。
  root.setAttribute("data-theme", ui.isDark ? "dark" : "light");
  // 界面文案只有中文，没有语言切换入口：lang 固定，不再保留一个没有消费方
  // 的 locale 字段（此前它会被持久化却没有任何 UI 能改）。
  root.lang = "zh-CN";
}

/** MCP 确认框的 Promise resolver（非响应式，模块内持有）。
 *  结果为 "allow"（本次放行）/ "session"（本轮会话均允许）/ "deny"（拒绝）。 */
export type McpConfirmDecision = "allow" | "session" | "deny";

let mcpConfirmResolver: ((decision: McpConfirmDecision) => void) | null = null;

export function showMcpConfirm(
  command: string,
  connectionName: string,
  reasons: string[],
  scope = connectionName,
  clientInstanceId = "",
): Promise<McpConfirmDecision> {
  return new Promise((resolve) => {
    mcpConfirmResolver = resolve;
    ui.mcpConfirm = { command, connectionName, reasons, scope, clientInstanceId };
  });
}

export function resolveMcpConfirm(decision: McpConfirmDecision): void {
  const scope = ui.mcpConfirm?.scope;
  ui.mcpConfirm = null;
  if (decision === "session" && scope) setMcpSessionAllowed(scope, true);
  mcpConfirmResolver?.(decision);
  mcpConfirmResolver = null;
}

export const MCP_SESSION_GRANT_TTL_MS = 30 * 60 * 1000;

/** 会话授权在 MCP 服务器进程内生效；GUI 保留实例与连接范围用于展示和即时撤销。 */
export function setMcpSessionAllowed(scope: string, granted: boolean): void {
  if (granted) {
    ui.mcpSessionAllowedScopes[scope] = Date.now() + MCP_SESSION_GRANT_TTL_MS;
  } else {
    delete ui.mcpSessionAllowedScopes[scope];
  }
}

export function mcpSessionAllowed(scope: string): boolean {
  const deadline = ui.mcpSessionAllowedScopes[scope] ?? 0;
  if (deadline > Date.now()) return true;
  delete ui.mcpSessionAllowedScopes[scope];
  return false;
}

export function revokeMcpSessionAllowed(scope?: string): void {
  if (scope) delete ui.mcpSessionAllowedScopes[scope];
  else ui.mcpSessionAllowedScopes = {};
}

let grantExpiryTimer: number | null = null;
if (typeof window !== "undefined") {
  grantExpiryTimer = window.setInterval(() => {
    const now = Date.now();
    for (const [scope, deadline] of Object.entries(ui.mcpSessionAllowedScopes)) {
      if (deadline <= now) delete ui.mcpSessionAllowedScopes[scope];
    }
  }, 15_000);
}

export function setThemeChoice(choice: ThemeChoice): void {
  ui.themeChoice = normalizeThemeMode(choice);
  try {
    localStorage.setItem("myshell-theme-choice", ui.themeChoice);
  } catch {
    /* best-effort */
  }
  applyTheme();
  persistUi();
}

// ── 界面字号 / 动效 ──────────────────────────────────────────────────────────

/** 把界面字号与动效偏好写到 html（内联样式 / class）。
 *  字号必须走内联：--fs-scale 写进 :root 会被 myui 的 `:root, html.dark`
 *  在深色模式下压过（ompDesktop 升级 myui 时踩过这个坑）。 */
export function applyUiAppearance(): void {
  const root = document.documentElement;
  const px = Math.min(UI_FONT_PX_MAX, Math.max(UI_FONT_PX_MIN, ui.uiFontPx || UI_FONT_PX_DEFAULT));
  // 倍率 = 当前 px / 基线 14px —— 阶梯定义在 app.css 里都是「Npx × 倍率」
  root.style.setProperty("--fs-scale", String(px / UI_FONT_PX_DEFAULT));
  root.classList.toggle("motion-off", !ui.motionEnabled);
}

export function setUiFontPx(px: number): void {
  ui.uiFontPx = Math.min(UI_FONT_PX_MAX, Math.max(UI_FONT_PX_MIN, Math.round(px)));
  try {
    localStorage.setItem("myshell-ui-font-px", String(ui.uiFontPx));
  } catch {
    /* best-effort */
  }
  applyUiAppearance();
}

export function setMotionEnabled(enabled: boolean): void {
  ui.motionEnabled = enabled;
  try {
    localStorage.setItem("myshell-motion-enabled", enabled ? "1" : "0");
  } catch {
    /* best-effort */
  }
  applyUiAppearance();
}

export function setTerminalScrollback(lines: number): void {
  ui.terminalScrollback = Math.min(
    TERMINAL_SCROLLBACK_MAX,
    Math.max(TERMINAL_SCROLLBACK_MIN, Math.round(lines)),
  );
  try {
    localStorage.setItem("myshell-terminal-scrollback", String(ui.terminalScrollback));
  } catch {
    /* best-effort */
  }
}

// ── 连接编辑对话框状态 ──
export const connectionDialog = reactive<{
  open: boolean;
  editConfig: import("../api").ConnectionConfig | null;
  initialConnType: import("../api").ConnType | undefined;
  initialFolderPath: string | undefined;
}>({
  open: false,
  editConfig: null,
  initialConnType: undefined,
  initialFolderPath: undefined,
});

export function openConnectionDialog(options?: {
  editConfig?: import("../api").ConnectionConfig | null;
  initialConnType?: import("../api").ConnType;
  initialFolderPath?: string;
}): void {
  connectionDialog.editConfig = options?.editConfig ?? null;
  connectionDialog.initialConnType = options?.initialConnType;
  connectionDialog.initialFolderPath = options?.initialFolderPath;
  connectionDialog.open = true;
}

export function closeConnectionDialog(): void {
  connectionDialog.open = false;
  connectionDialog.editConfig = null;
  connectionDialog.initialConnType = undefined;
  connectionDialog.initialFolderPath = undefined;
}
