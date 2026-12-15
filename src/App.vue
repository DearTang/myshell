<!-- App Shell：布局 + 保险库门禁 + 全局浮层装配。
     壳层网格见 styles/app.css 的「App Shell 布局」：顶栏 / (侧栏 · 工作区 · AI
     栏) / 底栏三行。底栏（命令栏 + 服务器状态栏）贯穿整个窗口宽度，2026-10-10
     从工作区内部提升而来 —— 此前二者只占工作区那一列，AI 栏自带底部两行与之
     并排、互不对齐。
     面板挂载关系与旧 App.tsx 一致：所有 tab 的面板绝对定位堆叠（visibility
     切换），保住 xterm 容器真实尺寸。 -->
<script setup lang="ts">
import { computed, defineAsyncComponent, defineComponent, h, onMounted, onUnmounted, ref, watch } from "vue";
import { MyButton, MyIcon, MyIconButton } from "myui";
import { ackWhatsnew, getAppVersion, getWhatsnewAck, openExternalUrl } from "./api";
import {
  checkReportNeeded,
  markVersionHandled,
  reportVersion,
  setStatsConsent,
} from "./lib/usageStats";
import { ui, closeConnectionDialog, connectionDialog, applyUiAppearance, openConnectionDialog, persistUi } from "@/store/ui";
import { reloadConnections, connectionsStore } from "@/store/connections";
import {
  sessions,
  setActiveTab,
  reconnect as reconnectTab,
  resetHostKeyAndReconnect,
  closeTab as closeTabAction,
  enterMultiWindow,
  clearReconnectSnapshot,
  registerTerminal,
  unregisterTerminal,
  getBroadcastTargets,
  callSessionAction,
  scheduleAutoReconnect,
  captureAllScrollback,
  splitTab,
  closePane,
  setActivePane,
  setSplitRatio,
  markSplitDisconnected,
  reconnectSplit,
  clearSplitReconnectSnapshot,
  isMcpTab,
  setTabSidePanel,
  toggleTabSidePanel,
} from "@/store/sessions";
import { clientProcessLabel, matchesMcpSession } from "@/composables/mcpActivity";
import { installSessionPersistence, restoreSessionTabs } from "@/store/sessionRestore";
import { refreshVaultStatus, vault, useVault } from "@/composables/useVault";
import { startMcpBridge } from "@/composables/useMcpBridge";
import {
  autoCheckUpdates,
  checkNow,
  updateChecking,
  updateInfo,
} from "@/composables/useUpdateCheck";
import { rendererBackend } from "@/composables/useRendererPref";
import AppTopBar from "@/components/AppTopBar.vue";
import ConnIcon from "@/components/ConnIcon.vue";
import AppSidebar from "@/components/AppSidebar.vue";
import WindowControls from "@/components/WindowControls.vue";
import MonitorPanel from "@/components/MonitorPanel.vue";
import ServerInfoPanel from "@/components/ServerInfoPanel.vue";
import CommandBar from "@/components/CommandBar.vue";
import MasterPasswordGate from "@/components/MasterPasswordGate.vue";
import BroadcastDupDialog from "@/components/BroadcastDupDialog.vue";
import McpConfirmDialog from "@/components/McpConfirmDialog.vue";
import UpdateNotification from "@/components/UpdateNotification.vue";
import CommandPalette from "@/components/CommandPalette.vue";

import { appearance, applySolidity } from "@/store/appearance";
import { installFontSizeShortcuts } from "@/composables/useFontSizeShortcuts";
import { installGlobalShortcuts, shortcutBindings } from "@/store/shortcuts";
import type { Tab } from "./api";

// 非首屏重组件按需加载；安全确认仍同步挂载，避免分包请求延迟确认门。
const PanelLoading = defineComponent({
  setup() {
    return () => h(
      "div",
      {
        class: "panel-loading",
        role: "status",
        "aria-live": "polite",
        style: {
          display: "flex",
          alignItems: "center",
          justifyContent: "center",
          height: "100%",
          minHeight: "120px",
          padding: "24px",
          color: "var(--text-muted)",
          fontSize: "var(--fs-sm)",
        },
      },
      "正在加载…",
    );
  },
});

const TerminalPanel = defineAsyncComponent({
  loader: () => import("@/components/TerminalPanel.vue"),
  loadingComponent: PanelLoading,
  delay: 200,
  timeout: 30_000,
});
const SftpPanel = defineAsyncComponent({
  loader: () => import("@/components/SftpPanel.vue"),
  loadingComponent: PanelLoading,
  delay: 200,
  timeout: 30_000,
});
const MultiWindowGrid = defineAsyncComponent({
  loader: () => import("@/components/MultiWindowGrid.vue"),
  loadingComponent: PanelLoading,
  delay: 200,
  timeout: 30_000,
});
const AiPanel = defineAsyncComponent({
  loader: () => import("@/components/AiPanel.vue"),
  delay: 200,
  timeout: 30_000,
});
const McpActivityPanel = defineAsyncComponent({
  loader: () => import("@/components/McpActivityPanel.vue"),
  delay: 200,
  timeout: 30_000,
});
const ConnectionDialog = defineAsyncComponent(() => import("@/components/ConnectionDialog.vue"));
const SettingsDrawer = defineAsyncComponent({
  loader: () => import("@/components/SettingsDrawer.vue"),
  loadingComponent: PanelLoading,
  delay: 200,
  timeout: 30_000,
});
const QuickCommandsPanel = defineAsyncComponent(() => import("@/components/QuickCommandsPanel.vue"));
const AboutDialog = defineAsyncComponent(() => import("@/components/AboutDialog.vue"));
const FeedbackDialog = defineAsyncComponent(() => import("@/components/FeedbackDialog.vue"));
const RecycleDialog = defineAsyncComponent(() => import("@/components/RecycleDialog.vue"));
const StatsConsentDialog = defineAsyncComponent(() => import("@/components/StatsConsentDialog.vue"));
const MultiWindowPicker = defineAsyncComponent(() => import("@/components/MultiWindowPicker.vue"));

defineOptions({ name: "AppShell" });

let stopMcpBridge: (() => void) | null = null;
let uninstallFontShortcuts: (() => void) | null = null;
let uninstallGlobalShortcuts: (() => void) | null = null;

/** 命令面板开关（Ctrl+Shift+P）。 */
const paletteOpen = ref(false);

interface PaletteCommand {
  id: string;
  label: string;
  hint?: string;
  run: () => void;
}

const activeTab = computed<Tab | undefined>(() => sessions.tabs.find((t) => t.id === sessions.activeTabId));
const hasTabs = computed(() => sessions.tabs.length > 0);

/** 当前右侧副屏渲染模式：完全由当前活动会话决定。
 *  欢迎页（无会话）与多窗口网格模式下强制隐藏；普通手工会话只展示 AI 助手，
 *  MCP 专属会话只展示 MCP 记录。 */
const sidePanelMode = computed<"none" | "ai" | "mcp">(() => {
  if (ui.multiWindowMode) return "none";
  const t = activeTab.value;
  if (!t || !t.sidePanelOpen) return "none";
  return isMcpTab(t) ? "mcp" : "ai";
});

function toggleActiveSidePanel(): void {
  if (ui.multiWindowMode || !activeTab.value) return;
  toggleTabSidePanel(activeTab.value.id);
}

interface McpTabStats {
  total: number;
  running: number;
  ownerLabel: string;
}

const EMPTY_MCP_STATS: McpTabStats = { total: 0, running: 0, ownerLabel: "MCP 会话" };

function formatMcpOwnerLabel(pid: number): string {
  if (pid <= 0) return "MCP 会话";
  const base = clientProcessLabel(pid);
  return ui.mcpAlivePids.includes(pid) ? base : `${base} · 已退出`;
}

function activeSidePanelCommandLabel(tab: Tab): string {
  if (isMcpTab(tab)) {
    return tab.sidePanelOpen ? "隐藏 MCP 记录" : "显示 MCP 记录";
  }
  return tab.sidePanelOpen ? "隐藏 AI 助手" : "显示 AI 助手";
}

/** 轻量 MCP 会话页的调用统计缓存（按 tab.id 汇总，避免模板单帧重复过滤日志）。 */
const mcpStatsByTabId = computed<Record<string, McpTabStats>>(() => {
  const out: Record<string, McpTabStats> = {};
  for (const tab of sessions.tabs) {
    if (tab.type !== "mcp") continue;
    let total = 0;
    let running = 0;
    for (const entry of ui.mcpActivityLog) {
      if (
        !matchesMcpSession(entry, {
          connectionId: tab.connectionId,
          connectionName: tab.config?.name ?? tab.name,
          clientInstanceId: tab.mcpOwner?.instanceId,
          clientPid: tab.mcpOwner?.pid,
        })
      ) {
        continue;
      }
      total += 1;
      if (entry.status === "running") running += 1;
    }
    out[tab.id] = {
      total,
      running,
      ownerLabel: formatMcpOwnerLabel(tab.mcpOwner?.pid ?? 0),
    };
  }
  return out;
});

/** 监控面板开关。顶栏一枚按钮切换，打开时面板吸附右缘（AI 栏下方）。
    面板自身在 open=false 时不渲染内容也不轮询。 */
const monitorOpen = ref(false);

function toggleMonitor(): void {
  monitorOpen.value = !monitorOpen.value;
}

function activateRelativeTab(delta: number): void {
  const tabs = sessions.tabs;
  if (tabs.length < 2) return;
  const idx = tabs.findIndex((t) => t.id === sessions.activeTabId);
  const next = (idx + delta + tabs.length) % tabs.length;
  setActiveTab(tabs[next].id);
}

/** 命令面板条目：壳层能做的、不带参数的常规动作。业务动作（连接编辑等）
 *  仍由各自组件负责，这里只调它们已经暴露的入口。 */
const paletteCommands = computed<PaletteCommand[]>(() => {
  const hint = (id: string): string | undefined => shortcutBindings[id] || undefined;
  return [
    { id: "new-connection", label: "新建连接", hint: hint("new-connection"), run: () => openConnectionDialog() },
    { id: "settings", label: "打开设置", hint: hint("settings"), run: () => { ui.showSettings = true; } },
    ...(activeTab.value && !ui.multiWindowMode
      ? [
          {
            id: "toggle-ai",
            label: activeSidePanelCommandLabel(activeTab.value),
            hint: hint("toggle-ai"),
            run: () => toggleActiveSidePanel(),
          },
        ]
      : []),
    {
      id: "toggle-monitor",
      label: monitorOpen.value ? "隐藏监控面板" : "显示监控面板",
      hint: hint("toggle-monitor"),
      run: () => toggleMonitor(),
    },
    {
      id: "toggle-sidebar",
      label: ui.sidebarCollapsed ? "显示侧栏" : "隐藏侧栏",
      hint: hint("toggle-sidebar"),
      run: () => { ui.sidebarCollapsed = !ui.sidebarCollapsed; persistUi(); },
    },
    { id: "next-tab", label: "下一个标签", hint: hint("next-tab"), run: () => activateRelativeTab(1) },
    { id: "prev-tab", label: "上一个标签", hint: hint("prev-tab"), run: () => activateRelativeTab(-1) },
    {
      id: "close-tab",
      label: "关闭当前标签",
      hint: hint("close-tab"),
      run: () => { if (sessions.activeTabId) void closeTabAction(sessions.activeTabId); },
    },
    {
      id: "reconnect-tab",
      label: "重连当前标签",
      hint: hint("reconnect-tab"),
      run: () => { if (sessions.activeTabId) void reconnectTab(sessions.activeTabId); },
    },
    {
      id: "split-vertical",
      label: "左右分屏",
      hint: hint("split-vertical"),
      run: () => splitActive("row"),
    },
    {
      id: "split-horizontal",
      label: "上下分屏",
      hint: hint("split-horizontal"),
      run: () => splitActive("column"),
    },
    {
      id: "close-pane",
      label: "收起分屏",
      hint: hint("close-pane"),
      run: () => closeActivePane(),
    },
    { id: "quick-commands", label: "快捷命令", run: () => { ui.showQuickCommands = true; } },
    { id: "multi-window", label: "多窗口模式", run: () => { ui.showMultiWindowPicker = true; } },
    { id: "feedback", label: "反馈与建议", run: () => { ui.showFeedback = true; } },
    { id: "about", label: "关于 / 更新日志", run: () => { ui.about = { open: true, mode: "about" }; } },
  ];
});

// ── 保险库就绪后的启动序列（版本/更新/统计/MCP 桥/连接列表） ──
async function onVaultReady(): Promise<void> {
  vault.value = "checking";
  await refreshVaultStatus();
}

// 把保险库状态机挂到应用作用域：watch(vault) 是自动锁定 watcher 的唯一挂载点，
// 没有这次调用，设置里的「空闲自动锁定」永远不会生效。
useVault();

// 多窗口模式的 v-if 会卸载另一套 TerminalPanel（含 xterm），切换前先把
// 每个已连接终端的 scrollback 存进 reconnectSnapshot，否则缓冲直接丢。
watch(
  () => ui.multiWindowMode,
  () => captureAllScrollback(),
);

// 标签增删 / 顺序 / 活动页变化落盘，供下次启动恢复标签壳。
installSessionPersistence();

onMounted(async () => {
  uninstallFontShortcuts = installFontSizeShortcuts();
  uninstallGlobalShortcuts = installGlobalShortcuts({
    "command-palette": () => { paletteOpen.value = true; },
    "new-connection": () => openConnectionDialog(),
    settings: () => { ui.showSettings = true; },
    "toggle-ai": () => toggleActiveSidePanel(),
    "toggle-monitor": () => toggleMonitor(),
    "toggle-sidebar": () => { ui.sidebarCollapsed = !ui.sidebarCollapsed; persistUi(); },
    "next-tab": () => activateRelativeTab(1),
    "prev-tab": () => activateRelativeTab(-1),
    "close-tab": () => { if (sessions.activeTabId) void closeTabAction(sessions.activeTabId); },
    "reconnect-tab": () => { if (sessions.activeTabId) void reconnectTab(sessions.activeTabId); },
    "split-vertical": () => splitActive("row"),
    "split-horizontal": () => splitActive("column"),
    "close-pane": () => closeActivePane(),
  });
  await refreshVaultStatus();
});

onUnmounted(() => {
  endSplitDrag();
  uninstallGlobalShortcuts?.();
  uninstallGlobalShortcuts = null;
  uninstallFontShortcuts?.();
  uninstallFontShortcuts = null;
  stopMcpBridge?.();
  stopMcpBridge = null;
});

// ── 外观偏好的增量应用 ──
// 初始值由各 store 模块在 import 时写入（store/ui.ts 的 applyUiAppearance、
// store/appearance.ts 的 applySolidity），这里只处理运行期改动。
// 必须写 html 内联样式而非 :root 规则：内联优先级高于任何选择器，
// 才能压过 myui 在 `:root, html.dark` 的声明（ompDesktop 升级 myui 时踩过）。
watch(
  () => [ui.uiFontPx, ui.motionEnabled],
  () => applyUiAppearance(),
);
watch(
  () => [appearance.uiSolidity, appearance.popupSolidity],
  () => applySolidity(),
);

// vault 翻到 ready 时执行一次性启动任务
watch(
  vault,
  (state) => {
    if (state !== "ready") return;
    // 连接列表是恢复标签的前提：恢复只拿得到 connectionId，config 必须从
    // 最新列表里取（连接被删就跳过）。
    void reloadConnections().then(() => restoreSessionTabs());
    void getAppVersion()
      .then(async (v) => {
        ui.appVersion = v;
        // 升级后首次启动弹更新日志。确认状态存 Rust 侧文件（whatsnew-ack），
        // 不用 localStorage：WebView2 的 localStorage LevelDB 日志被非正常退出
        // 写坏后，其后所有写入永远读不回（曾导致每次启动都弹，见 阶段 149）。
        let known: string | null = null;
        try {
          known = await getWhatsnewAck();
        } catch {
          known = null;
        }
        if (known === null) {
          // 全新安装（或状态文件丢失）：静默记录，不打扰新用户
          try {
            await ackWhatsnew(v);
          } catch {
            /* best-effort */
          }
        } else if (known !== v) {
          ui.about = { open: true, mode: "whatsnew" };
        }
        const { shouldReport, hasConsent } = checkReportNeeded(v);
        if (shouldReport) {
          if (hasConsent) {
            void reportVersion(v, navigator.platform);
          } else {
            ui.statsPrompt = { version: v };
          }
        }
      })
      .catch(() => {
        /* getVersion 不应失败；失败则跳过该特性 */
      });
    autoCheckUpdates();
    if (!stopMcpBridge) {
      void startMcpBridge().then((off) => {
        stopMcpBridge = off;
      });
    }
  },
  { immediate: true },
);

function closeAbout(): void {
  // whatsnew 关闭即确认版本，下次启动不再弹（Rust 侧文件持久化）
  if (ui.about.mode === "whatsnew" && ui.appVersion) {
    void ackWhatsnew(ui.appVersion).catch(() => {
      /* best-effort */
    });
  }
  ui.about = { open: false, mode: "about" };
}

function onStatsAgree(): void {
  if (ui.statsPrompt) {
    setStatsConsent(true);
    void reportVersion(ui.statsPrompt.version, navigator.platform);
    markVersionHandled(ui.statsPrompt.version);
  }
  ui.statsPrompt = null;
}

function onStatsDecline(): void {
  if (ui.statsPrompt) {
    setStatsConsent(false);
    markVersionHandled(ui.statsPrompt.version);
  }
  ui.statsPrompt = null;
}

function onAiWidthChange(w: number): void {
  ui.aiPanelWidth = w;
  localStorage.setItem("myshell.aiPanelWidth", String(w));
}

/** 掉线：先把标签翻成 disconnected（错误页 / 断连浮层据此渲染），
 *  再交给自动重连调度（2s / 5s / 10s，最多三次；手动关闭的标签不排）。 */
function onTabDisconnected(tabId: string): void {
  const tab = sessions.tabs.find((t) => t.id === tabId);
  if (tab) tab.status = "disconnected";
  scheduleAutoReconnect(tabId);
}

// ── 壳层底部行（命令栏 + 服务器状态栏）──
// 2026-10-10：命令栏从 TerminalPanel 内部提升到这里，与状态栏一起贯穿整个窗口
// 宽度；AI 栏（grid-area: ai）因此自动停在底栏上沿。
//
// 出现条件沿用迁移前的语义：此前命令栏是 TerminalPanel 的子节点，而 TerminalPanel
// 只在「已建连的终端 tab」时渲染（连接中 / 连接失败 / SFTP / FTP / 欢迎页都不
// 渲染），故这里要求 activeTab 同时具备 sessionId 与 connectionId。多窗口模式是
// 例外 —— 那种布局每个格子自带终端与命令栏，由 MultiWindowGrid 内的
// TerminalPanel 自己渲染（commandBar 默认开启），壳层这条不出现。
//
// 返回类型把 sessionId / connectionId 收窄成 string：Tab 上这两个字段是可选的，
// 而 CommandBar 的 props 要求 string。判空已经在 computed 里做掉了，模板不必
// 再写 `?? ''`。
interface BottomTarget {
  tab: Tab;
  sessionId: string;
  connectionId: string;
  /** 活动 pane 的连接类型与状态。分屏后不能读 Tab 上主 pane 的字段 ——
   *  底栏命令栏必须跟着当前 pane 走（发送、重连、状态标签都依赖它）。 */
  connType?: Tab["connType"];
  status?: Tab["status"];
}

/** 底栏服务器信息条的目标：命令栏目标之上带主机标识（IP 段与详情浮窗用）。 */
interface ServerInfoTarget extends BottomTarget {
  host: string;
  port: number;
  username: string;
}

/** 当前活动的终端 pane：分屏时跟随 tab.activePane，否则就是主 pane。 */
function activePane(tab: Tab): {
  sessionId: string;
  connectionId: string;
  connType?: Tab["connType"];
  status?: Tab["status"];
  config?: Tab["config"];
} {
  if (tab.type === "terminal" && tab.split && tab.activePane === "split") {
    const s = tab.split;
    return {
      sessionId: s.sessionId ?? "",
      connectionId: s.connectionId ?? "",
      connType: s.connType,
      status: s.status,
      config: s.config,
    };
  }
  return {
    sessionId: tab.sessionId ?? "",
    connectionId: tab.connectionId ?? "",
    connType: tab.connType,
    status: tab.status,
    config: tab.config,
  };
}

const bottomCommandTab = computed<BottomTarget | null>(() => {
  if (ui.multiWindowMode) return null;
  const t = activeTab.value;
  if (!t || t.type !== "terminal") return null;
  const pane = activePane(t);
  if (!pane.sessionId || !pane.connectionId) return null;
  return { tab: t, ...pane };
});

/** 右侧副屏的上下文目标：跟随当前活动 pane（分屏时不是 tab 主 pane）。
 *  AI 对话历史与 MCP 记录都按 connectionId 分桶，所以这里必须给出当前 pane
 *  的真实连接，否则分屏两边会共用一份上下文/记录。 */
const aiPanelTarget = computed<{
  connType?: Tab["connType"];
  connectionId: string;
  connectionName: string;
  sessionId?: string;
} | null>(() => {
  const t = activeTab.value;
  if (!t) return null;
  const pane = activePane(t);
  if (!pane.connectionId) return null;
  const cfg = connectionsStore.connections.find((c) => c.id === pane.connectionId) ?? pane.config;
  return {
    connType: pane.connType,
    connectionId: pane.connectionId,
    connectionName: cfg?.name ?? pane.connectionId,
    sessionId: pane.sessionId || undefined,
  };
});

const bottomServerInfoTab = computed<ServerInfoTarget | null>(() => {
  if (ui.multiWindowMode) return null;
  const t = activeTab.value;
  if (!t || t.type !== "terminal") return null;
  const pane = activePane(t);
  if (pane.connType !== "ssh" || !pane.sessionId || !pane.connectionId) return null;
  if (pane.status !== "connected") return null;
  // 连接列表里的配置优先：用户改了 IP/端口后，tab.config 仍是连接时的
  // 快照，而 IP 段是「这是哪台机器」的标识，必须跟着当前保存的配置走。
  const cfg =
    connectionsStore.connections.find((c) => c.id === pane.connectionId) ?? pane.config;
  return {
    tab: t,
    sessionId: pane.sessionId,
    connectionId: pane.connectionId,
    connType: pane.connType,
    status: pane.status,
    host: cfg?.host ?? "",
    port: cfg?.port ?? 22,
    username: cfg?.username ?? "",
  };
});

/** 底栏「重连」：分屏 pane 掉线时重连它自己，不能把整个标签重置。 */
function reconnectBottom(): void {
  const target = bottomCommandTab.value;
  if (!target) return;
  if (target.tab.split && target.tab.activePane === "split") void reconnectSplit(target.tab.id);
  else void reconnectTab(target.tab.id);
}

/** 快捷键 / 命令面板入口：对当前活动标签分屏。非 SSH 或已分屏时 store 忽略。 */
function splitActive(direction: "row" | "column"): void {
  if (sessions.activeTabId) void splitTab(sessions.activeTabId, direction);
}

function closeActivePane(): void {
  if (sessions.activeTabId) void closePane(sessions.activeTabId);
}

// ── 分屏分隔条拖拽 ──
// 只调 flex 占比：布局方向在分屏创建时固定（row/column），拖拽期间不改结构，
// 两个 xterm 因此只在结束时由各自的尺寸监听做一次最终 fit。
interface SplitDrag {
  tabId: string;
  layout: "row" | "column";
  /** 拖拽开始时容器在分割轴上的起点与总长；移动过程中不重算容器尺寸，
   *  避免分隔条自身位移带来的 oscillation。 */
  origin: number;
  total: number;
}
let splitDrag: SplitDrag | null = null;

/** 主/分屏 pane 在分割轴上的 flex 占比（已夹到 0.2–0.8）。 */
function paneFlex(tab: Tab, pane: "main" | "split"): string {
  const ratio = Math.min(0.8, Math.max(0.2, tab.splitRatio ?? 0.5));
  return String(pane === "main" ? ratio : 1 - ratio);
}

function startSplitDrag(e: PointerEvent, tab: Tab): void {
  const shell = (e.currentTarget as HTMLElement | null)?.parentElement;
  if (!shell || !tab.split) return;
  e.preventDefault();
  const rect = shell.getBoundingClientRect();
  const layout = tab.splitLayout ?? "row";
  const total = layout === "column" ? rect.height : rect.width;
  if (total <= 0) return;
  splitDrag = {
    tabId: tab.id,
    layout,
    origin: layout === "column" ? rect.top : rect.left,
    total,
  };
  window.addEventListener("pointermove", onSplitDragMove);
  window.addEventListener("pointerup", endSplitDrag, { once: true });
  window.addEventListener("pointercancel", endSplitDrag, { once: true });
}

function onSplitDragMove(e: PointerEvent): void {
  if (!splitDrag) return;
  const pos = splitDrag.layout === "column" ? e.clientY : e.clientX;
  setSplitRatio(splitDrag.tabId, (pos - splitDrag.origin) / splitDrag.total);
}

function endSplitDrag(): void {
  splitDrag = null;
  window.removeEventListener("pointermove", onSplitDragMove);
  window.removeEventListener("pointerup", endSplitDrag);
  window.removeEventListener("pointercancel", endSplitDrag);
}

/** 底部命令栏的「📷 截图」：动作本身由拥有那个 xterm 实例的 TerminalPanel 执行
 *  （闭包里的 term + 「正在截取」提示都在那边），这里只按 sessionId 转发。 */
function onBottomScreenshot(): void {
  callSessionAction(bottomCommandTab.value?.sessionId, "screenshot");
}

/** 底部命令栏的「🔧 修复」：终端被远端程序改坏（不回显、退格/方向键失灵）
 *  时发 Ctrl-C + stty sane。实现同样在 TerminalPanel（要用它的 sendTo）。 */
function onBottomRepairTerminal(): void {
  callSessionAction(bottomCommandTab.value?.sessionId, "repair-terminal");
}

/** 两个调用方的载荷不同：TerminalPanel 转发的是 connectionId；壳层底部那条
 *  CommandBar 自己的 emit 不带参数，回落到活动标签的连接。 */
function onOpenQuickCommandsManage(cid?: string): void {
  ui.qcInitialConnectionId = cid ?? activeTab.value?.connectionId ?? null;
  ui.showQuickCommands = true;
}
</script>

<template>
  <!-- 保险库门禁：checking 全屏加载；setup/unlock 走门禁组件。
       顶栏尚未渲染，两层都带 drag-region 保证无边框窗口在门禁阶段可拖动；
       窗口控制按钮也需在此阶段可见（否则无法最小化/关闭） -->
  <div v-if="vault === 'checking'" class="vault-splash" data-tauri-drag-region>
    <WindowControls tone="overlay" />
    <div class="vault-splash-card" role="status" aria-live="polite">
      <span class="vault-splash-mark" aria-hidden="true">
        <MyIcon :size="28" name="Terminal" spin />
      </span>
      <span class="vault-splash-brand">MyShell</span>
      <span class="vault-splash-text">正在准备安全会话…</span>
    </div>
  </div>
  <MasterPasswordGate v-else-if="vault !== 'ready'" :mode="vault === 'setup' ? 'setup' : 'unlock'" @success="onVaultReady" />

  <div
    v-else
    class="app-shell"
    :inert="ui.showSettings"
    :class="{
      'sidebar-collapsed': ui.sidebarCollapsed,
      'no-ai': sidePanelMode === 'none',
      'settings-open': ui.showSettings,
      'tabs-left': ui.tabSide === 'left',
      'tab-rail-collapsed': ui.tabSide === 'left' && ui.tabRailAutoCollapse && ui.tabRailCollapsed,
    }"
  >
    <AppTopBar
      class="shell-topbar"
      :monitor-open="monitorOpen"
      @toggle-monitor="toggleMonitor"
    />
    <AppSidebar
      class="shell-side"
      :collapsed="ui.sidebarCollapsed"
      @toggle-collapse="ui.sidebarCollapsed = !ui.sidebarCollapsed; persistUi()"
    />

    <main class="shell-work">
      <!-- 左侧垂直标签栏（仅在 设置 → 外观 → 标签方向 = 左侧 时出现） -->
      <nav
        v-if="ui.tabSide === 'left' && hasTabs"
        class="shell-tab-rail"
        aria-label="会话标签"
      >
        <div v-if="!ui.tabRailAutoCollapse || !ui.tabRailCollapsed" class="rail-head">
          <span class="rail-title">会话</span>
          <span class="rail-count">{{ sessions.tabs.length }}</span>
        </div>
        <div class="rail-list">
          <div
            v-for="tab in sessions.tabs"
            :key="tab.id"
            class="rail-tab"
            :class="{ 'is-active': tab.id === sessions.activeTabId }"
            :title="tab.name"
            role="tab"
            :aria-selected="tab.id === sessions.activeTabId"
            @click="setActiveTab(tab.id)"
          >
            <ConnIcon
              class="rail-icon"
              :class="`is-${tab.status || 'connected'}`"
              :type="tab.connType || 'ssh'"
              :name="tab.name"
            />
            <span
              v-if="!ui.tabRailAutoCollapse || !ui.tabRailCollapsed"
              class="rail-name"
            >{{ tab.name }}</span>
            <MyIconButton
              v-if="!ui.tabRailAutoCollapse || !ui.tabRailCollapsed"
              class="rail-close"
              name="Close"
              size="small"
              :label="`关闭 ${tab.name}`"
              :title="`关闭 ${tab.name}`"
              :aria-label="`关闭 ${tab.name}`"
              @click.stop="closeTabAction(tab.id)"
            />
          </div>
        </div>
        <div v-if="ui.tabRailAutoCollapse" class="rail-foot">
          <MyIconButton
            :name="ui.tabRailCollapsed ? 'ArrowRight' : 'ArrowLeft'"
            size="small"
            :label="ui.tabRailCollapsed ? '展开标签栏' : '收起标签栏'"
            :title="ui.tabRailCollapsed ? '展开标签栏' : '收起标签栏'"
            :aria-label="ui.tabRailCollapsed ? '展开标签栏' : '收起标签栏'"
            @click="ui.tabRailCollapsed = !ui.tabRailCollapsed; persistUi()"
          />
        </div>
      </nav>

      <!-- 多窗口网格 -->
      <MultiWindowGrid v-if="ui.multiWindowMode" />

      <!-- 欢迎页 -->
      <div v-else-if="!hasTabs" class="welcome-screen">
        <div class="welcome-card">
          <div class="welcome-eyebrow">安全终端工作区</div>
          <svg class="welcome-mark" viewBox="0 0 64 64" fill="none" role="img" aria-label="MyShell">
            <defs>
              <linearGradient id="welcome-mark-grad" x1="0" y1="0" x2="1" y2="1">
                <stop offset="0" style="stop-color: var(--accent-primary-hover)" />
                <stop offset="0.5" style="stop-color: var(--accent-primary)" />
                <stop offset="1" style="stop-color: var(--accent-secondary)" />
              </linearGradient>
            </defs>
            <path
              d="M35 19 L16 32 L35 45"
              stroke="url(#welcome-mark-grad)"
              stroke-width="6.5"
              stroke-linecap="round"
              stroke-linejoin="round"
            />
            <rect x="37" y="42" width="13" height="5" rx="2.5" style="fill: var(--accent-secondary)" />
          </svg>
          <div class="welcome-title">MyShell</div>
          <div class="welcome-hint">点击左侧连接列表开始新会话</div>
          <div class="welcome-keys">
            <span class="welcome-key"><kbd>Ctrl</kbd><kbd>=</kbd> 放大字号</span>
            <span class="welcome-key"><kbd>Ctrl</kbd><kbd>0</kbd> 复位</span>
          </div>
        </div>
      </div>

      <!-- 标签页堆叠：保持所有 tab 面板挂载（xterm 尺寸不变量）。
           work-panes 就是工作区的全部高度；命令栏与服务器状态栏已移出，
           现在统一待在壳层底栏 .shell-bottom（侧栏右侧的两列）。 -->
      <template v-else>
        <div class="work-panes">
          <div
            v-for="tab in sessions.tabs"
            :key="tab.id"
            class="tab-stack"
            :class="{ 'is-hidden': tab.id !== sessions.activeTabId }"
          >
            <!-- 连接失败态 -->
            <div v-if="tab.status === 'error'" class="error-state">
              <div class="error-icon" aria-hidden="true">
                <MyIcon :size="30" name="Warning" />
              </div>
              <div class="error-title">连接失败</div>
              <div class="error-message" role="alert">
                请检查主机地址、端口和凭据后重试。
                <br />
                {{ tab.errorMessage }}
              </div>
              <div class="error-actions">
                <MyButton variant="secondary" @click="closeTabAction(tab.id)">关闭</MyButton>
                <MyButton variant="primary" @click="tab.hostKeyMismatch ? resetHostKeyAndReconnect(tab.id) : reconnectTab(tab.id)">
                  {{ tab.hostKeyMismatch ? "重置密钥并重连" : "重新连接" }}
                </MyButton>
              </div>
            </div>

            <!-- 恢复的标签：只恢复了壳，连接尚未建立（启动时不批量拨号） -->
            <div v-else-if="tab.status === 'disconnected' && !tab.sessionId" class="error-state">
              <div class="restored-icon" aria-hidden="true">
                <MyIcon :size="30" name="Connection" />
              </div>
              <div class="error-title">会话已恢复</div>
              <div class="error-message">
                标签来自上次退出时的会话快照，连接尚未建立。
              </div>
              <div class="error-actions">
                <MyButton variant="secondary" @click="closeTabAction(tab.id)">关闭</MyButton>
                <MyButton variant="primary" @click="reconnectTab(tab.id)">重新连接</MyButton>
              </div>
            </div>

            <!-- 轻量 MCP 专属会话：纯后台 / 文件类 MCP 调用承载页，不额外拨号占 SSH PTY；
                 后续若该实例发起 gui 通道终端命令，将原地升级为 terminal。 -->
            <div v-else-if="tab.type === 'mcp'" class="error-state">
              <div class="restored-icon" aria-hidden="true">
                <MyIcon :size="28" name="Tools" />
              </div>
              <div class="error-title">{{ tab.config?.name || tab.name }} · MCP 后台会话</div>
              <div class="error-message">
                {{ (mcpStatsByTabId[tab.id] ?? EMPTY_MCP_STATS).ownerLabel }} · 共 {{ (mcpStatsByTabId[tab.id] ?? EMPTY_MCP_STATS).total }} 条调用<template v-if="(mcpStatsByTabId[tab.id] ?? EMPTY_MCP_STATS).running">（{{ (mcpStatsByTabId[tab.id] ?? EMPTY_MCP_STATS).running }} 条执行中）</template>
                <br />
                当前会话仅处理后台与文件类 MCP 调用，未额外占用 SSH 终端连接；若后续执行交互式终端命令，将在此原地挂载终端。
              </div>
              <div class="error-actions">
                <MyButton variant="secondary" @click="closeTabAction(tab.id)">关闭会话</MyButton>
                <MyButton variant="primary" @click="toggleTabSidePanel(tab.id)">
                  {{ tab.sidePanelOpen ? "隐藏 MCP 记录" : "查看 MCP 记录" }}
                </MyButton>
              </div>
            </div>

            <!-- 连接中态 -->
            <div v-else-if="!tab.sessionId" class="connecting-state" role="status" aria-live="polite">
              <div class="connecting-icon" aria-hidden="true">
                <MyIcon :size="28" name="Loading" spin />
              </div>
              <div class="connecting-title">正在连接</div>
              <div class="connecting-detail">正在建立安全通道，请稍候…</div>
            </div>

            <!-- SFTP/FTP 面板 -->
            <template v-else-if="tab.type !== 'terminal'">
              <SftpPanel
                :session-id="tab.sessionId"
                :source="tab.type === 'ftp' ? 'ftp' : 'ssh'"
                full-height
                :status="tab.status"
                :connection-id="tab.connectionId ?? ''"
                @reconnect="reconnectTab(tab.id)"
                @disconnected="onTabDisconnected(tab.id)"
              />
            </template>

            <!-- 终端：主 pane 始终留在同一 vnode 位置，分屏只在它后面插入
                 第二个 pane。若按 tab.split 切换容器结构，创建/收起分屏会
                 卸载主 TerminalPanel —— xterm 实例与回滚缓冲一起丢。 -->
            <div
              v-else-if="tab.type === 'terminal'"
              class="split-shell"
              :class="tab.split && tab.splitLayout === 'column' ? 'is-column' : 'is-row'"
            >
              <div
                class="split-pane"
                :style="{ flex: tab.split ? paneFlex(tab, 'main') : '1' }"
                @pointerdown="setActivePane(tab.id, 'main')"
              >
                <TerminalPanel
                  :tab-id="tab.id"
                  :session-id="tab.sessionId!"
                  :connection-id="tab.connectionId ?? ''"
                  :conn-type="tab.connType"
                  :font-override="tab.config?.terminal_font"
                  :renderer-backend="rendererBackend"
                  :active="tab.id === sessions.activeTabId && (!tab.split || (tab.activePane ?? 'main') === 'main')"
                  :status="tab.status"
                  :connection-name="tab.name"
                  :reconnect-snapshot="tab.reconnectSnapshot"
                  :broadcast-targets="getBroadcastTargets(tab)"
                  :command-bar="false"
                  @terminal-ready="registerTerminal"
                  @terminal-gone="unregisterTerminal"
                  @reconnect="reconnectTab(tab.id)"
                  @snapshot-consumed="clearReconnectSnapshot(tab.id)"
                  @disconnected="onTabDisconnected(tab.id)"
                  @open-quick-commands-manage="onOpenQuickCommandsManage"
                />
              </div>
              <template v-if="tab.split">
              <div
                class="split-divider"
                role="separator"
                :aria-orientation="tab.splitLayout === 'column' ? 'horizontal' : 'vertical'"
                aria-label="拖动调整分屏比例"
                @pointerdown="startSplitDrag($event, tab)"
              ></div>
              <div
                class="split-pane"
                :style="{ flex: paneFlex(tab, 'split') }"
                @pointerdown="setActivePane(tab.id, 'split')"
              >
                <div
                  v-if="!tab.split.sessionId && tab.split.status === 'connecting'"
                  class="connecting-state"
                  role="status"
                  aria-live="polite"
                >
                  <div class="connecting-icon" aria-hidden="true">
                    <MyIcon :size="24" name="Loading" spin />
                  </div>
                  <div class="connecting-title">正在连接</div>
                  <div class="connecting-detail">正在为分屏建立通道…</div>
                </div>
                <div v-else-if="tab.split.status === 'error'" class="error-state">
                  <div class="error-icon" aria-hidden="true">
                    <MyIcon :size="24" name="Warning" />
                  </div>
                  <div class="error-title">分屏连接失败</div>
                  <div class="error-message" role="alert">{{ tab.split.errorMessage }}</div>
                  <div class="error-actions">
                    <MyButton variant="primary" @click="reconnectSplit(tab.id)">重新连接</MyButton>
                    <MyButton variant="secondary" @click="closePane(tab.id)">收起分屏</MyButton>
                  </div>
                </div>
                <TerminalPanel
                  v-else-if="tab.split.sessionId"
                  :tab-id="tab.id"
                  :session-id="tab.split.sessionId!"
                  :connection-id="tab.split.connectionId ?? ''"
                  :conn-type="tab.split.connType"
                  :font-override="tab.config?.terminal_font"
                  :renderer-backend="rendererBackend"
                  :active="tab.id === sessions.activeTabId && tab.activePane === 'split'"
                  :status="tab.split.status"
                  :connection-name="tab.name"
                  :reconnect-snapshot="tab.split.reconnectSnapshot"
                  :broadcast-targets="[]"
                  :command-bar="false"
                  @terminal-ready="registerTerminal"
                  @terminal-gone="unregisterTerminal"
                  @reconnect="reconnectSplit(tab.id)"
                  @snapshot-consumed="clearSplitReconnectSnapshot(tab.id)"
                  @disconnected="markSplitDisconnected(tab.id)"
                  @open-quick-commands-manage="onOpenQuickCommandsManage"
                />
              </div>
              </template>
            </div>
          </div>
        </div>
      </template>
    </main>

    <!-- ── 底栏：占侧栏右侧的两列（第 2~3 列），不压到侧栏底下。
         2026-10-10 从 .shell-work 内部提升到这里。此前命令栏嵌在 TerminalPanel
         里、状态栏是 work 区的最后一个子元素，两者都只占工作区那一列，右侧 AI
         栏自带的底部两行与之并排、互不对齐。提升为壳层第三行后，AI 栏的底边
         自动停在底栏上沿。
         同日再调：第三行原是 "bottom bottom bottom" 贯穿整个窗口宽度，把侧栏压
         成了只到第二行、页脚悬在底栏上沿。现第三行左侧留空、侧栏贯通 2~3 行。
         多窗口模式下两者都不渲染（该模式由每个格子自带）。 -->
    <div class="shell-bottom">
      <CommandBar
        v-if="bottomCommandTab"
        :key="bottomCommandTab.sessionId"
        :session-id="bottomCommandTab.sessionId"
        :connection-id="bottomCommandTab.connectionId"
        :conn-type="bottomCommandTab.connType"
        :broadcast-targets="getBroadcastTargets(bottomCommandTab.tab)"
        :status="bottomCommandTab.status"
        :tab-id="bottomCommandTab.tab.id"
        @reconnect="reconnectBottom"
        @open-quick-commands-manage="onOpenQuickCommandsManage"
        @screenshot="onBottomScreenshot"
        @repair-terminal="onBottomRepairTerminal"
      />

      <ServerInfoPanel
        v-if="bottomServerInfoTab"
        :session-id="bottomServerInfoTab.sessionId"
        :host="bottomServerInfoTab.host"
        :port="bottomServerInfoTab.port"
        :username="bottomServerInfoTab.username"
        :active="true"
      />
    </div>

    <!-- 监控面板：多主机资源一览，吸附工作区右缘（与 AI 栏同一侧但不重叠时
         并排；AI 栏开着时监控面板盖在它外面，关面板即恢复）。
         只在非多窗口模式下出现 —— 多窗口网格每格自带终端，面板没有锚点。 -->
    <MonitorPanel
      v-if="!ui.multiWindowMode"
      class="shell-monitor"
      :open="monitorOpen"
      @close="monitorOpen = false"
    />

    <!-- 右侧副屏：普通会话专职 AI 助手，MCP 专属会话专职 MCP 记录；
         两者按当前活动标签严格隔离，欢迎页与多窗口模式不渲染。 -->
    <AiPanel
      v-if="sidePanelMode === 'ai' && activeTab"
      class="shell-ai"
      :tab-id="activeTab.id"
      :active-conn-type="aiPanelTarget?.connType ?? activeTab.connType"
      :active-connection-name="aiPanelTarget?.connectionName ?? activeTab.name"
      :active-session-id="aiPanelTarget?.sessionId ?? activeTab.sessionId"
      :width="ui.aiPanelWidth"
      @close="setTabSidePanel(activeTab.id, false)"
      @width-change="onAiWidthChange"
    />
    <McpActivityPanel
      v-else-if="sidePanelMode === 'mcp' && activeTab"
      class="shell-ai"
      :connection-id="aiPanelTarget?.connectionId ?? activeTab.connectionId"
      :connection-name="aiPanelTarget?.connectionName ?? activeTab.config?.name ?? activeTab.name"
      :client-pid="activeTab.mcpOwner?.pid"
      :client-instance-id="activeTab.mcpOwner?.instanceId"
      :width="ui.aiPanelWidth"
      @close="setTabSidePanel(activeTab.id, false)"
      @width-change="onAiWidthChange"
    />

    <!-- ── 浮层群 ── -->
    <ConnectionDialog
      v-if="connectionDialog.open"
      :config="connectionDialog.editConfig"
      :initial-conn-type="connectionDialog.initialConnType"
      :initial-folder-path="connectionDialog.initialFolderPath"
      :folders="connectionsStore.folders"
      @close="closeConnectionDialog()"
      @save="reloadConnections()"
    />
    <QuickCommandsPanel
      v-if="ui.showQuickCommands"
      :initial-connection-id="ui.qcInitialConnectionId"
      :active-connection-id="activeTab?.connectionId ?? null"
      @close="ui.showQuickCommands = false"
    />
    <AboutDialog
      v-if="ui.about.open"
      :mode="ui.about.mode"
      :version="ui.appVersion"
      :update-info="updateInfo"
      :checking="updateChecking"
      @close="closeAbout"
      @check-updates="checkNow()"
      @download="(url: string) => void openExternalUrl(url)"
    />
    <FeedbackDialog v-if="ui.showFeedback" :version="ui.appVersion" @close="ui.showFeedback = false" />
    <RecycleDialog v-if="ui.showRecycle" @close="ui.showRecycle = false" />
    <StatsConsentDialog v-if="ui.statsPrompt" :version="ui.statsPrompt.version" @agree="onStatsAgree" @decline="onStatsDecline" />
    <BroadcastDupDialog />
    <McpConfirmDialog />
    <MultiWindowPicker v-if="ui.showMultiWindowPicker" @close="ui.showMultiWindowPicker = false" @confirm="enterMultiWindow($event)" />
    <UpdateNotification />
  </div>

  <!-- 设置是整页：放在壳层外，壳层才能单独隐藏而不牵连设置。 -->
  <SettingsDrawer
    v-if="ui.showSettings"
    :connection-count="connectionsStore.connections.length"
    @close="ui.showSettings = false"
    @refresh="reloadConnections()"
    @open-quick-commands="
      () => {
        ui.showSettings = false;
        ui.qcInitialConnectionId = null;
        ui.showQuickCommands = true;
      }
    "
  />

  <CommandPalette :open="paletteOpen" :commands="paletteCommands" @close="paletteOpen = false" />
</template>

<style scoped>
.vault-splash {
  position: fixed;
  inset: 0;
  display: flex;
  align-items: center;
  justify-content: center;
  background: var(--surface-translucent);
  color: var(--text-secondary);
  font-size: var(--fs-sm);
}

.vault-splash-card {
  display: flex;
  flex-direction: column;
  align-items: center;
  gap: 10px;
  min-width: 240px;
  padding: 32px 40px;
  border: 1px solid var(--glass-border);
  border-radius: var(--radius-xl);
  background: var(--glass-bg-popup);
  box-shadow: var(--glass-highlight), var(--shadow-lg);
  backdrop-filter: blur(var(--glass-blur)) saturate(var(--glass-saturation));
  -webkit-backdrop-filter: blur(var(--glass-blur)) saturate(var(--glass-saturation));
}

.vault-splash-mark {
  display: flex;
  color: var(--accent);
  margin-bottom: 4px;
}

.vault-splash-brand {
  color: var(--text-primary);
  font-size: var(--fs-xl);
  font-weight: 650;
  letter-spacing: -0.02em;
}

.vault-splash-text {
  color: var(--text-secondary);
}

.welcome-screen {
  position: absolute;
  inset: 0;
  display: flex;
  align-items: center;
  justify-content: center;
  padding: 24px;
  color: var(--text-muted);
}

/* 欢迎卡：轻玻璃 + 圆角 + 极淡描边，与工作区其他面板同一套玻璃语言。
   旧版是两行裸文字浮在空工作区里，层级完全立不住。 */
.welcome-card {
  position: relative;
  display: flex;
  flex-direction: column;
  align-items: center;
  gap: 10px;
  width: min(440px, 100%);
  padding: 44px 48px 36px;
  overflow: hidden;
  border: 1px solid var(--glass-border);
  border-radius: var(--radius-xl);
  background: var(--glass-bg);
  box-shadow: var(--glass-highlight), var(--shadow-lg);
  text-align: center;
}

.welcome-card::before {
  content: "";
  position: absolute;
  inset: 0 0 auto;
  height: 1px;
  background: linear-gradient(90deg, transparent, var(--accent), transparent);
  opacity: 0.55;
}

.welcome-eyebrow {
  margin-bottom: 6px;
  color: var(--accent);
  font-size: var(--fs-2xs);
  font-weight: 600;
  letter-spacing: 0.14em;
  text-transform: uppercase;
}

.welcome-mark {
  width: 52px;
  height: 52px;
  padding: 10px;
  margin-bottom: 8px;
  border: 1px solid var(--border-accent);
  border-radius: var(--radius-lg);
  background: var(--accent-primary-muted);
  box-sizing: content-box;
}

.welcome-title {
  font-size: var(--fs-2xl);
  font-weight: 650;
  color: var(--text-primary);
  letter-spacing: -0.03em;
}

.welcome-hint {
  max-width: 280px;
  color: var(--text-secondary);
  font-size: var(--fs-sm);
  line-height: 1.6;
}

.welcome-keys {
  display: flex;
  flex-wrap: wrap;
  justify-content: center;
  gap: 8px 16px;
  width: 100%;
  margin-top: 14px;
  padding-top: 16px;
  border-top: 1px solid var(--border-subtle);
  color: var(--text-secondary);
  font-size: var(--fs-xs);
}

.welcome-key {
  display: inline-flex;
  align-items: center;
  gap: 4px;
}

.welcome-key kbd {
  min-width: 20px;
  padding: 2px 5px;
  border: 1px solid var(--border-default);
  border-radius: var(--radius-sm);
  background: var(--bg-surface);
  color: var(--text-secondary);
  font-family: var(--font-mono, monospace);
  font-size: var(--fs-2xs);
  line-height: 1.4;
  text-align: center;
}

.connecting-state {
  position: absolute;
  inset: 0;
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: 12px;
  color: var(--text-secondary);
  font-size: var(--fs-md);
  /* 必须高于终端面板（z-index:1）：遮罩与 TerminalPanel 是同层兄弟，
     缺层会被 xterm 的 canvas（.xterm-link-layer）吃掉点击 ——
     「连接失败」页的按钮点不动（实测命中的是 CANVAS）。 */
  z-index: 20;
}

.connecting-icon {
  display: flex;
  color: var(--accent);
}

.connecting-title {
  color: var(--text-primary);
  font-size: var(--fs-lg);
  font-weight: 600;
}

.connecting-detail {
  color: var(--text-secondary);
  font-size: var(--fs-sm);
}

.error-state {
  position: absolute;
  inset: 0;
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  padding: 32px;
  /* 同上：必须压过终端面板，否则 xterm canvas 挡住「关闭 / 重新连接」。
     底色用半透明玻璃而非 --bg-overlay（0.7 的遮罩色会把壁纸整片压暗，
     与刚做的「工作区透出壁纸」相悖）；错误态本就不该透出终端内容，
     故用近不透明的深色底 + 轻微模糊。 */
  z-index: 20;
  background: var(--glass-bg);
  backdrop-filter: blur(var(--glass-blur, 12px));
  -webkit-backdrop-filter: blur(var(--glass-blur, 12px));
}

.error-icon,
.restored-icon {
  width: 64px;
  height: 64px;
  display: flex;
  align-items: center;
  justify-content: center;
  border-radius: var(--radius-xl);
  margin-bottom: 20px;
}

.error-icon {
  color: var(--error);
  background: var(--error-muted);
  border: 1px solid var(--error);
}

/* 恢复的标签不是错误：走主题强调色，与连接失败的红色警报区分。 */
.restored-icon {
  color: var(--accent-primary);
  background: var(--accent-primary-muted);
  border: 1px solid var(--border-accent);
}

.error-title {
  font-size: var(--fs-lg);
  font-weight: 600;
  color: var(--text-primary);
  margin-bottom: 8px;
}

.error-message {
  font-size: var(--fs-sm);
  color: var(--text-tertiary);
  text-align: center;
  max-width: 400px;
  margin-bottom: 24px;
  line-height: 1.6;
}

.error-actions {
  display: flex;
  gap: 12px;
}

@media (max-width: 640px) {
  .welcome-card {
    padding: 32px 24px 28px;
  }

  .error-state {
    padding: 24px;
  }
}

/* ── 终端分屏 ──
   容器占满 .tab-stack 的可用高度；两个 pane 都是 flex 列，内部 TerminalPanel
   自己撑满。分隔条只负责改 flex 占比，不参与布局计算。 */
.split-shell {
  display: flex;
  flex: 1;
  min-width: 0;
  min-height: 0;
  overflow: hidden;
}

.split-shell.is-row {
  flex-direction: row;
}

.split-shell.is-column {
  flex-direction: column;
}

.split-pane {
  display: flex;
  flex-direction: column;
  min-width: 0;
  min-height: 0;
  overflow: hidden;
}

.split-divider {
  flex: 0 0 4px;
  background: var(--border-subtle, var(--glass-border));
  cursor: col-resize;
  transition: background var(--duration-fast);
}

.split-shell.is-column > .split-divider {
  cursor: row-resize;
}

.split-divider:hover,
.split-divider:active {
  background: var(--accent-primary);
}

/* 分隔条 4px 在触屏/高 DPI 下不好抓，用伪元素把可点击区扩到 10px。 */
.split-divider {
  position: relative;
}

.split-divider::after {
  content: "";
  position: absolute;
  inset: -3px;
}
</style>
