<!-- 命令栏：命令输入 + 历史命令浮层 + 快捷命令浮层 + 截图/重连入口。
     从 src-legacy/components/CommandBar.tsx 逐行移植；
     悬浮面板绝对定位于本栏上方，互斥展开（与旧版点击置位逻辑一致）。
     2026-10-10 三处调整：
     ① 位置：从 TerminalPanel 内部提升到壳层底部行（App.vue 的 .shell-bottom），
        与服务器状态栏一起占侧栏右侧的两列。此前两者只在终端区那一列，
        右侧 AI 栏自带的底部两行与之并排、互不对齐。同日再把底栏从"贯穿整个
        窗口宽度"收回为"侧栏右侧"，不再压到侧栏底下。
        多窗口模式例外：那种布局里每个格子自带终端与命令栏，仍由 TerminalPanel
        内嵌渲染（`command-bar` prop，默认开启）。
     ② 删去「多窗口」「AI」两枚按钮 —— 二者在顶栏已有同名常驻入口。
     ③ 布局改为「输入框占左半 + 工具钮靠右」。
     历史列表的刷新回调改走 store 注册表（见 registerSelf）：本组件不再与
     TerminalPanel 构成父子关系，原来那条 emit 直连已失效。 -->
<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref, watch } from "vue";
import { MyButton, MyIcon, MyIconButton, MyInput, MyPopover, isImeKeyEvent } from "myui";
import McpActivityPanel from "@/components/McpActivityPanel.vue";
import {
  addCommandHistory,
  auditRecordCommand,
  clearCommandHistory,
  deleteCommandHistory,
  listCommandHistory,
  listQuickCommandsForConnection,
  localSend,
  onSshOutput,
  setCommandHistoryPinned,
  sshSend,
} from "@/api";
import type { CommandHistoryItem, ConnType, QuickCommandExecItem, Tab } from "@/api";
import { registerHistoryRefresher, unregisterHistoryRefresher, sessions, splitTab, closePane } from "@/store/sessions";
import { setMcpSessionAllowed, revokeMcpSessionAllowed, mcpSessionAllowed, ui } from "@/store/ui";
import { mcpSetSessionAllowed } from "@/api";

defineOptions({ name: "CommandBar" });

const props = withDefaults(
  defineProps<{
    sessionId: string;
    connectionId: string;
    /** Tab 连接类型 —— 决定走 ssh_send 还是 local_send。默认 ssh。 */
    connType?: ConnType;
    /** 广播目标 sessionId 列表。非空时输入框发出的命令发给所有目标
     * （含本会话）。 */
    broadcastTargets?: string[];
    /** 连接状态："connecting" | "connected" | "disconnected" | "error" */
    status?: Tab["status"];
    /** 所属标签 id。分屏菜单据此找 tab；缺省时菜单只读禁用。 */
    tabId?: string;
  }>(),
  { broadcastTargets: () => [] },
);

const emit = defineEmits<{
  (e: "reconnect"): void;
  (e: "open-quick-commands-manage"): void;
  /** 截取终端视口 PNG（不含底栏）。保存到设置的附件目录。 */
  (e: "screenshot"): void;
  /** 手动修复远端终端设置（Ctrl-C + stty sane）。终端被程序改坏时用。 */
  (e: "repair-terminal"): void;
}>();

// ============ Quick command parsing & inter-line delay ============

/** localStorage keys for inter-line delay between multi-line quick commands. */
const QUICK_CMD_LINE_DELAY_KEY = "myshell-quick-command-line-delay-ms";
const QUICK_CMD_MODE_KEY = "myshell-quick-command-mode";

/** How lines of a multi-line quick command are spaced when sent to the PTY.
 *  - `off`:   send all lines at once (legacy behaviour).
 *  - `fixed`: wait a fixed number of ms between consecutive lines.
 *  - `idle`:  wait until the previous line's output has gone quiet for `ms`
 *             before sending the next line. Handles interactive prompts
 *             (sudo/mysql password) that a fixed delay or shell sentinel
 *             cannot — when output stops, either the shell prompt is back or
 *             the program is waiting for input. */
type QuickCmdDelayMode = "off" | "fixed" | "idle";

/** Read the configured inter-line delay mode + duration. `ms` is the fixed
 *  delay (mode=`fixed`) or the output-quiescence window (mode=`idle`). */
function readQuickCmdDelayConfig(): { mode: QuickCmdDelayMode; ms: number } {
  const msRaw = Number(localStorage.getItem(QUICK_CMD_LINE_DELAY_KEY));
  const ms = Number.isFinite(msRaw) && msRaw > 0 ? Math.min(msRaw, 60_000) : 0;
  const stored = localStorage.getItem(QUICK_CMD_MODE_KEY) as QuickCmdDelayMode | null;
  const mode: QuickCmdDelayMode =
    stored === "off" || stored === "fixed" || stored === "idle"
      ? stored
      : // Migration: before the mode key existed, a non-zero delay-ms meant
        // fixed delay. Anything else (unset / 0) = off.
        ms > 0
        ? "fixed"
        : "off";
  return { mode, ms };
}

/** Promise-based sleep. */
function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

type QuickCmdStep =
  | { type: "cmd"; text: string }
  | { type: "delay"; ms: number };

/** Parse a quick command's raw text into an ordered list of steps.
 *
 *  - Empty lines and `#`-comment lines are dropped.
 *  - A line `##delay:<N>` / `##pause:<N>` inserts a delay of <N> ms. `<N>`
 *    may be suffixed with `s` for seconds (e.g. `##delay:1s`, `##delay:0.5s`).
 *    These directive lines are NOT sent to the shell — they only gate timing
 *    between the surrounding command lines (useful before a password prompt).
 *  - Everything else is a command line, sent verbatim with a trailing CR. */
function parseQuickCommand(command: string): QuickCmdStep[] {
  const steps: QuickCmdStep[] = [];
  for (const raw of command.split(/\r?\n/)) {
    const line = raw.trim();
    if (line.length === 0) continue;
    const m = line.match(/^##(?:delay|pause):\s*(\d+(?:\.\d+)?)\s*(ms|s)?\s*$/i);
    if (m) {
      const value = parseFloat(m[1]);
      const unit = (m[2] ?? "ms").toLowerCase();
      const ms = unit === "s" ? Math.round(value * 1000) : Math.round(value);
      steps.push({ type: "delay", ms: Math.max(0, ms) });
      continue;
    }
    if (line.startsWith("#")) continue; // comment
    steps.push({ type: "cmd", text: line });
  }
  return steps;
}

// ============ 组件状态 ============

// 按连接类型选发送后端 —— local tab 必须走 local_send 而非 ssh_send。
const sendFn = (sid: string, data: string): Promise<void> =>
  props.connType === "local" ? localSend(sid, data) : sshSend(sid, data);

const input = ref("");
const history = ref<CommandHistoryItem[]>([]);
const panelOpen = ref(false);
const loading = ref(false);

// 快捷命令浮层状态。列出全局 + 本连接专属命令的并集，在浮层里按作用域分组。
const quickPanelOpen = ref(false);
const quickCommands = ref<QuickCommandExecItem[]>([]);
const quickLoading = ref(false);

// AI 活动浮层：MCP 全通道调用历史（含终端不可见的 pipe/ssh_run/降级）。
const mcpPanelOpen = ref(false);
const runningMcpCount = computed(
  () => ui.mcpActivityLog.filter((entry) => entry.status === "running").length,
);

// 终端分屏菜单：同一标签内再拆一个 pane，或收起分屏。
const splitMenuOpen = ref(false);
const currentTab = computed(() =>
  props.tabId ? sessions.tabs.find((t) => t.id === props.tabId) : undefined,
);
const hasSplit = computed(() => !!currentTab.value?.split);
const canSplit = computed(
  () =>
    !!currentTab.value &&
    currentTab.value.type === "terminal" &&
    currentTab.value.connType === "ssh" &&
    !currentTab.value.split,
);
function doSplit(layout: "row" | "column"): void {
  const tab = currentTab.value;
  splitMenuOpen.value = false;
  if (tab) void splitTab(tab.id, layout);
}
function doClosePane(): void {
  const tab = currentTab.value;
  splitMenuOpen.value = false;
  if (tab) void closePane(tab.id);
}

// 根容器 ref：把 DOM 查询（如选中历史项后聚焦输入框）限定在本 CommandBar
// 内 —— 全局 querySelector 会命中第一个渲染的 tab 的输入栏，把焦点劫持到
// 错误的 tab。
const containerRef = ref<HTMLDivElement | null>(null);
/** 命令输入框实例（MyInput 暴露 focus()/blur()） */
const cmdInputRef = ref<InstanceType<typeof MyInput> | null>(null);
// 窄幅模式：栏太窄（多窗口格子、小窗口）时隐藏按钮文字，防止输入框被挤扁。
const showLabels = ref(true);
let labelResizeObserver: ResizeObserver | null = null;

onMounted(() => {
  const el = containerRef.value;
  if (!el) return;
  labelResizeObserver = new ResizeObserver(() => {
    showLabels.value = el.clientWidth > 520;
  });
  labelResizeObserver.observe(el);
  showLabels.value = el.clientWidth > 520;
});

onUnmounted(() => {
  labelResizeObserver?.disconnect();
  labelResizeObserver = null;
});

async function reload(): Promise<void> {
  if (!props.connectionId) return;
  loading.value = true;
  try {
    const items = await listCommandHistory(props.connectionId);
    history.value = items;
  } catch {
    // Silently ignore — not critical.
  } finally {
    loading.value = false;
  }
}

const activeGrantScopes = computed(() =>
  Object.entries(ui.mcpSessionAllowedScopes)
    .filter(([, deadline]) => deadline > Date.now())
    .map(([scope]) => scope),
);

function revokeActiveGrant(grantKey: string): void {
  revokeMcpSessionAllowed(grantKey);
  const separator = grantKey.indexOf(":");
  const clientInstanceId = separator >= 0 ? grantKey.slice(0, separator) : "";
  const connectionId = separator >= 0 ? grantKey.slice(separator + 1) : "";
  if (clientInstanceId && connectionId) {
    void mcpSetSessionAllowed(connectionId, clientInstanceId, false).catch(() => {});
  }
}

// 挂载 / connectionId 变化时加载一次，并把 reload 注册进 store 的历史刷新表。
//
// 旧版是 emit('register-refresh') 交给父组件存着、由 TerminalPanel 在录完命令后
// 调用。2026-10-10 本组件被提升到壳层底部行（不再是 TerminalPanel 的子组件），
// 这条 emit 直连断了，改走 store 的注册表。
//
// 注销要按"自己注册过的 key"来做：同一连接先挂 A 再挂 B 时，B 的注册会覆盖 A，
// A 卸载时若按自己的 connectionId 注销就会把 B 的那条一起清掉。
let registeredHistoryId = "";

function registerSelf(): void {
  if (registeredHistoryId) unregisterHistoryRefresher(registeredHistoryId);
  registeredHistoryId = props.connectionId;
  if (registeredHistoryId) registerHistoryRefresher(registeredHistoryId, reload);
  void reload();
}

onMounted(registerSelf);

onUnmounted(() => {
  if (registeredHistoryId) unregisterHistoryRefresher(registeredHistoryId);
});

// connectionId 变化时旧版会因 useCallback 重建而重跑；这里等价补齐。
watch(() => props.connectionId, registerSelf);

async function handleExecute(cmd: string): Promise<void> {
  if (!cmd.trim()) return;

  // Clear the input SYNCHRONOUSLY, before awaiting the send. Clearing after
  // the await meant a command typed while the send was in flight got wiped by
  // the trailing `input.value = ""`, leaving the box out of sync with history
  // (the first command was already recorded).

  // Determine broadcast destinations
  const destinations =
    props.broadcastTargets.length > 0 ? props.broadcastTargets : [props.sessionId];

  input.value = "";

  // Send to all destinations (broadcast or single)
  await Promise.allSettled(destinations.map((sid) => sendFn(sid, cmd + "\r")));

  // Record to history (only once, for this connection)
  if (props.connectionId) {
    addCommandHistory(props.connectionId, cmd)
      .then(() => reload())
      .catch(() => {});
    void auditRecordCommand({
      createdAt: Date.now(),
      connectionId: props.connectionId,
      connectionName: props.connectionId,
      source: "manual",
      command: cmd,
      exitCode: null,
      result: "命令已发送，退出码未知",
    }).catch(() => {});
  }
}

function onInputKeyDown(e: KeyboardEvent): void {
  // IME 组合态：中文/日文/韩文按 Enter 确认候选词时也会派发 keydown。
  // 当成提交会把原始拼音发给远端并清空输入框，用户刚组合的字全丢。
  // 判据收敛到库导出的 isImeKeyEvent（含 keyCode 229 兜底），不再手写。
  if (isImeKeyEvent(e)) return;
  if (e.key === "Enter" && input.value.trim()) {
    void handleExecute(input.value);
  }
}

async function handlePin(item: CommandHistoryItem): Promise<void> {
  await setCommandHistoryPinned(item.id, !item.pinned);
  await reload();
}

async function handleDelete(id: number): Promise<void> {
  await deleteCommandHistory(id);
  await reload();
}

async function handleClearUnpinned(): Promise<void> {
  if (!props.connectionId) return;
  await clearCommandHistory(props.connectionId, false);
  await reload();
}

// ============ Quick Commands ============

async function reloadQuickCommands(): Promise<void> {
  if (!props.connectionId) return;
  quickLoading.value = true;
  try {
    const items = await listQuickCommandsForConnection(props.connectionId);
    quickCommands.value = items;
  } catch {
    // Silently ignore — not critical.
  } finally {
    quickLoading.value = false;
  }
}

// Load on open (cheap; the panel is usually closed).
watch(quickPanelOpen, (open) => {
  if (open) void reloadQuickCommands();
});

/** Execute a quick command: parse into ordered steps (command lines + delay
 *  directives), send each command line with a trailing CR, fanning out to
 *  broadcast targets (or just this session).
 *
 *  Inter-line timing is controlled by the configured mode (see
 *  `readQuickCmdDelayConfig`) plus any `##delay:<N>` directives:
 *  - A `##delay:<N>` directive between two lines is always honoured as a
 *    minimum wait floor of <N> ms.
 *  - mode=`fixed` adds a fixed baseline between lines with no directive
 *    (combined with the floor by max).
 *  - mode=`idle` watches the session's output stream and only sends the next
 *    line once the previous line's output has gone quiet for `ms`. This
 *    reliably handles interactive prompts (sudo/mysql/ssh password) that
 *    neither a fixed delay nor a shell sentinel can detect — when output
 *    stops, either the shell prompt is back or the program is waiting for
 *    input. The floor (directive/fixed) AND the idle wait both apply.
 *  - mode=`off` sends immediately unless a directive provides a floor. */
async function handleExecuteQuickCommand(command: string): Promise<void> {
  if (props.status === "disconnected" || props.status === "error") return;
  const steps = parseQuickCommand(command);
  if (steps.length === 0) return;
  const { mode, ms: configMs } = readQuickCmdDelayConfig();
  const destinations =
    props.broadcastTargets.length > 0 ? props.broadcastTargets : [props.sessionId];
  const useIdle = mode === "idle";
  // Idle quiescence window — floor at 300 ms so a misconfigured 0 still waits
  // for output to actually settle.
  const quietMs = useIdle ? Math.max(configMs, 300) : 0;

  quickPanelOpen.value = false;

  // ── Idle-detection state (shared across the whole run) ──────────────
  // local.rs emits its PTY output on the same `ssh_output` event, so this
  // listener covers local tabs too.
  let lastDataAt = Date.now();
  let landed = false; // has ANY output arrived since the most recent send?
  let unlisten: (() => void) | null = null;

  /** Wait until the previous line's output has quiesced. Phase 1 waits for
   *  the line's PTY echo to land (so a stale lastDataAt isn't mistaken for
   *  "settled"); phase 2 waits for `quietMs` of silence. A hard cap stops a
   *  hung command (tail -f) from blocking the sequence forever. */
  const waitForQuiescence = async () => {
    const FIRST_OUTPUT_TIMEOUT_MS = 1500;
    const MAX_GAP_WAIT_MS = 30_000;
    const echoDeadline = Date.now() + FIRST_OUTPUT_TIMEOUT_MS;
    while (!landed && Date.now() < echoDeadline) await sleep(40);
    const start = Date.now();
    while (Date.now() - start < MAX_GAP_WAIT_MS) {
      if (Date.now() - lastDataAt >= quietMs) return;
      await sleep(40);
    }
  };

  try {
    if (useIdle) {
      unlisten = await onSshOutput(props.sessionId, () => {
        lastDataAt = Date.now();
        landed = true;
      });
    }

    let pendingDelay = 0; // ms accumulated from ##delay directives since last cmd
    let hadExplicitDelay = false; // any directive seen since last cmd?
    let firstCmd = true;
    for (const step of steps) {
      if (step.type === "delay") {
        pendingDelay += step.ms;
        hadExplicitDelay = true;
        continue;
      }
      if (!firstCmd) {
        // Floor: explicit directive OR fixed-mode baseline, combined by max.
        const floorMs = Math.max(
          hadExplicitDelay ? pendingDelay : 0,
          mode === "fixed" ? configMs : 0,
        );
        if (floorMs > 0) await sleep(floorMs);
        if (useIdle) await waitForQuiescence();
      }
      // Arm the landing flag BEFORE sending so this line's echo flips it
      // true and arms the next gap's quiescence check.
      if (useIdle) landed = false;
      await Promise.allSettled(destinations.map((sid) => sendFn(sid, step.text + "\r")));
      pendingDelay = 0;
      hadExplicitDelay = false;
      firstCmd = false;
    }
  } finally {
    unlisten?.();
  }
}

/** 点击历史项：填入输入框，不自动执行 */
function handleSelectItem(cmd: string): void {
  input.value = cmd;
  panelOpen.value = false;
  // 聚焦到输入框方便用户修改后回车执行。MyInput 暴露了 focus()，直接用组件
  // 实例方法，不必再靠 data-* 属性 + querySelector 去捞 DOM。
  cmdInputRef.value?.focus();
}

// ── 面板互斥（与旧版 toggle 置位逻辑一致） ──
// 开关本身由 MyPopover 的 click trigger 驱动（EP 受控 visible），
// 这里只负责"开一个必关另一个"这条互斥规则。
// 迁移前两个面板是手搓 absolute 浮层：既无 click-outside 也无 Esc，
// 只能靠这两个 toggle 互斥关闭——点面板外或按 Esc 都不关。
watch(panelOpen, (open) => {
  if (open) quickPanelOpen.value = false;
});

watch(quickPanelOpen, (open) => {
  if (open) panelOpen.value = false;
});

function onScreenshotClick(): void {
  panelOpen.value = false;
  quickPanelOpen.value = false;
  emit("screenshot");
}

function onManageClick(): void {
  quickPanelOpen.value = false;
  emit("open-quick-commands-manage");
}

const showReconnect = computed(
  () => props.status === "disconnected" || props.status === "error",
);

// 快捷命令按作用域分组（旧版 QuickCommandGroup 子组件，空组不渲染）
const globalQuickCommands = computed(() => quickCommands.value.filter((q) => q.isGlobal));
const serverQuickCommands = computed(() => quickCommands.value.filter((q) => !q.isGlobal));

function firstLine(cmd: string): string {
  return cmd.split(/\r?\n/)[0];
}
</script>

<template>
  <div ref="containerRef" class="command-bar">
    <!-- Command input.
         外层 div 不是多余的包装：MyInput 是 inheritAttrs:false 且把 $attrs
         **显式转给了内层 ElInput**，所以 class 落在 ElInput 的根上，而不是
         .command-bar 的直接 flex 子项（div.my-field.my-field--bare）。把
         flex:0 1 50% 直接挂在 MyInput 上，等于写在非 flex 子元素上 —— 完全不
         生效。
         宽度改由这层**块级**包裹 div 控制。myui v1.9.6 起 .my-field--bare 自身
         已强制 width:100%（:where 降权，消费方显式宽度仍可覆盖），所以内层
         不再需要逐级撑满的 hack；包裹层现在的唯一职责就是承接 flex 尺寸，
         让「占本栏左半」这条布局语义有落点。 -->
    <div class="cmd-slot">
      <MyInput
        ref="cmdInputRef"
        v-model="input"
        bare
        size="small"
        placeholder="$ 输入命令..."
        @keydown="onInputKeyDown"
      />
    </div>

    <!-- 输入框与工具钮之间的弹性留白：输入框固定占左半，工具钮整体靠右。
         没有它的话按钮会紧贴输入框右侧，栏的右半看起来是空的。 -->
    <div class="bar-spacer" />

    <!-- 会话放行指示器（2026-11-13 用户指定位置：输入框右侧、快捷按钮左侧）：
         MCP 高危命令「本轮会话均允许」授权期间常驻显示，点击撤销。文案带
         MCP 前缀 —— 放行作用于 MCP 工具发起的命令（进程级），与终端标签
         无关，靠近终端动作区时必须自我说明，消除「属于当前标签」的歧义。 -->
    <MyButton
      v-for="scope in activeGrantScopes"
      :key="scope"
      variant="ghost-success"
      size="small"
      class="session-allowed-chip"
      :title="`连接「${scope}」的 MCP 高危操作已放行，点击撤销（空闲 30 分钟后自动失效）`"
      :aria-label="`撤销连接 ${scope} 的 MCP 高危命令放行`"
      @click="revokeActiveGrant(scope)"
    >
      <MyIcon :size="13" name="Unlock" />
      <span>{{ scope }}：高危已放行</span>
    </MyButton>

    <!-- AI 活动：MCP 每次调用的输入与结果摘要，覆盖终端看不到的 pipe /
         ssh_run / headless_fallback 通道。只读展示，不抢终端焦点。 -->
    <MyPopover
      v-model="mcpPanelOpen"
      placement="top-end"
      trigger="click"
      popper-class="cb-popper cb-activity-popper"
      :popper-style="{ width: 'min(560px, calc(100vw - 32px))' }"
    >
      <MyButton
        class="bar-btn"
        :variant="mcpPanelOpen ? 'primary' : 'secondary'"
        size="small"
        title="AI 活动：查看 MCP 调用记录（含后台通道）"
        aria-label="AI 活动"
        aria-haspopup="dialog"
        :aria-expanded="mcpPanelOpen"
      >
        <MyIcon :size="14" name="Robot" />
        <span v-if="showLabels">AI 活动</span>
        <span v-if="runningMcpCount" class="mcp-running-badge">{{ runningMcpCount }}</span>
      </MyButton>
      <template #content>
        <McpActivityPanel />
      </template>
    </MyPopover>

    <!-- Quick commands button -->
    <!-- popper-style 承担面板宽度：宽度必须给到 popper 外壳，定位与视口碰撞
         检测使用的才是面板真实宽度；窄窗时收窄到 100vw - 32px。 -->
    <MyPopover
      v-model="quickPanelOpen"
      placement="top-end"
      trigger="click"
      popper-class="cb-popper cb-quick-popper"
      :popper-style="{ width: 'min(420px, calc(100vw - 32px))' }"
    >
      <!-- 激活态不再自绘 .active 底色，改由 :variant 切到 primary：两态的
           对比度、focus 环都由 myui 负责，工具栏不再维护第二套按钮配色。 -->
      <MyButton
        class="bar-btn"
        :variant="quickPanelOpen ? 'primary' : 'secondary'"
        size="small"
        title="快捷命令"
        aria-label="快捷命令"
        aria-haspopup="dialog"
        :aria-expanded="quickPanelOpen"
      >
        <MyIcon :size="14" name="Lightning" />
        <span v-if="showLabels">快捷</span>
      </MyButton>

      <template #content>
        <div class="float-panel quick-panel" role="dialog" aria-label="快捷命令">
          <!-- Header -->
          <div class="float-header">
            <span class="float-title">快捷命令 <span v-if="quickLoading">(加载中...)</span></span>
            <MyButton
              class="link-btn manage"
              variant="ghost-primary"
              size="small"
              title="管理快捷命令"
              @click="onManageClick"
            >管理</MyButton>
          </div>

          <!-- Grouped list -->
          <div class="float-list">
            <div v-if="quickCommands.length === 0" class="empty">暂无快捷命令</div>
            <template v-else>
              <div v-if="globalQuickCommands.length > 0" class="qc-group">
                <div class="qc-group-title">全局命令</div>
                <button
                  v-for="item in globalQuickCommands"
                  :key="item.id"
                  class="qc-item"
                  type="button"
                  :title="item.command"
                  :aria-label="`执行快捷命令：${item.label}`"
                  @click="handleExecuteQuickCommand(item.command)"
                >
                  <MyIcon :size="12" name="ArrowRight" class="qc-arrow" />
                  <div class="qc-text">
                    <div class="qc-label">{{ item.label }}</div>
                    <div class="qc-cmd">{{ firstLine(item.command) }}</div>
                  </div>
                </button>
              </div>
              <div v-if="serverQuickCommands.length > 0" class="qc-group">
                <div class="qc-group-title">本服务器专属</div>
                <button
                  v-for="item in serverQuickCommands"
                  :key="item.id"
                  class="qc-item"
                  type="button"
                  :title="item.command"
                  :aria-label="`执行快捷命令：${item.label}`"
                  @click="handleExecuteQuickCommand(item.command)"
                >
                  <MyIcon :size="12" name="ArrowRight" class="qc-arrow" />
                  <div class="qc-text">
                    <div class="qc-label">{{ item.label }}</div>
                    <div class="qc-cmd">{{ firstLine(item.command) }}</div>
                  </div>
                </button>
              </div>
            </template>
          </div>
        </div>
      </template>
    </MyPopover>

    <!-- Repair-terminal button — recovers a remote tty left in raw mode by a
         crashed program (rz killed mid-transfer, crashed vim, `cat` on a
         binary). Symptom: keystrokes don't echo and only Enter produces
         output. Sends Ctrl-C + `stty sane`. -->
    <MyButton
      class="bar-btn"
      size="small"
      title="修复终端：发送 Ctrl-C + stty sane（终端不回显/按键无效时用）"
      aria-label="修复终端"
      @click="emit('repair-terminal')"
    >
      <MyIcon :size="14" name="Tools" />
      <span v-if="showLabels">修复</span>
    </MyButton>

    <!-- Screenshot button — captures the terminal viewport only (this
         CommandBar is excluded by the capture util). Saves to the
         attachment dir configured in Settings → MCP 支持. -->
    <MyButton
      class="bar-btn"
      size="small"
      title="截取当前终端（不含输入栏/工具栏）"
      aria-label="截取当前终端"
      @click="onScreenshotClick"
    >
      <MyIcon :size="14" name="Camera" />
      <span v-if="showLabels">截图</span>
    </MyButton>

    <!-- History button -->
    <MyPopover
      v-model="panelOpen"
      placement="top-end"
      trigger="click"
      popper-class="cb-popper cb-history-popper"
      :popper-style="{ width: 'min(480px, calc(100vw - 32px))' }"
    >
      <MyButton
        class="bar-btn"
        :variant="panelOpen ? 'primary' : 'secondary'"
        size="small"
        title="历史命令"
        aria-label="历史命令"
        aria-haspopup="dialog"
        :aria-expanded="panelOpen"
      >
        <MyIcon :size="14" name="Clock" />
        <span v-if="showLabels">历史</span>
      </MyButton>

      <template #content>
        <div class="float-panel history-panel" role="dialog" aria-label="历史命令">
          <!-- Header -->
          <div class="float-header">
            <span class="float-title">历史命令 <span v-if="loading">(加载中...)</span></span>
            <MyButton class="link-btn" variant="ghost" size="small" title="清空未钉住的历史" @click="handleClearUnpinned">清空</MyButton>
          </div>

          <!-- List -->
          <div class="float-list">
            <div v-if="history.length === 0" class="empty">暂无历史记录</div>
            <template v-else>
              <div
                v-for="item in history"
                :key="item.id"
                class="history-item"
                role="button"
                tabindex="0"
                :aria-label="`填入历史命令：${item.command}`"
                @click="handleSelectItem(item.command)"
                @keydown.enter.self.prevent="handleSelectItem(item.command)"
                @keydown.space.self.prevent="handleSelectItem(item.command)"
              >
                <!-- 钉住开关：myui v0.29.0 起改用 MyIconButton 的 active 态。
                     此前是裸 button + opacity 0.4/1 区分两态——同图标仅靠深浅
                     区分对低对比用户不可辨，也没有 aria-pressed，屏幕阅读器读不出
                     状态；现由底色+前景色双通道表达。图标也从 Top（向上箭头，
                     语义是"向上移动"）换成 Star（星标；原计划的 Pushpin 在
                     myui 图标集里并不存在，会渲染成 Unknown 占位）。 -->
                <MyIconButton
                  :title="item.pinned ? '取消钉住' : '钉住'"
                  class="pin-btn"
                  :label="item.pinned ? '取消钉住' : '钉住'"
                  :active="item.pinned"
                  size="14"
                  name="Star"
                  @click.stop="handlePin(item)"
                />

                <!-- Command text -->
                <span class="cmd-text">{{ item.command }}</span>

                <!-- Delete button -->
                <MyIconButton
                  title="删除"
                  class="del-btn"
                  label="删除"
                  size="12"
                  name="Close"
                  @click.stop="handleDelete(item.id)"
                />
              </div>
            </template>
          </div>
        </div>
      </template>
    </MyPopover>

    <!-- Split menu: second terminal pane inside this tab. The trigger stays
         disabled on non-SSH / already-split tabs, so the menu never offers an
         action the tab cannot carry out. -->
    <MyPopover
      v-if="currentTab"
      v-model="splitMenuOpen"
      placement="top-end"
      trigger="click"
      popper-class="cb-popper cb-split-popper"
      :disabled="!canSplit && !hasSplit"
    >
      <MyButton
        class="bar-btn"
        :variant="splitMenuOpen ? 'primary' : 'secondary'"
        size="small"
        title="分屏：在同一标签内再开一个终端"
        aria-label="分屏"
        aria-haspopup="menu"
        :aria-expanded="splitMenuOpen"
        :disabled="!canSplit && !hasSplit"
      >
        <MyIcon :size="14" name="Grid" />
        <span v-if="showLabels">分屏</span>
      </MyButton>
      <template #content>
        <div class="split-menu" role="menu" aria-label="分屏">
          <MyButton variant="ghost" size="small" role="menuitem" :disabled="!canSplit" @click="doSplit('row')">
            左右分屏
          </MyButton>
          <MyButton variant="ghost" size="small" role="menuitem" :disabled="!canSplit" @click="doSplit('column')">
            上下分屏
          </MyButton>
          <MyButton v-if="hasSplit" variant="ghost" size="small" role="menuitem" @click="doClosePane">
            收起分屏
          </MyButton>
        </div>
      </template>
    </MyPopover>

    <!-- Reconnect button (only when disconnected/error) -->
    <MyButton
      v-if="showReconnect"
      class="bar-btn reconnect"
      variant="success"
      size="small"
      title="重新连接"
      aria-label="重新连接"
      @click="emit('reconnect')"
    >
      <MyIcon :size="14" name="RefreshRight" />
      <span v-if="showLabels">重连</span>
    </MyButton>
  </div>
</template>

<style scoped>
.command-bar {
  height: 36px;
  min-height: 36px;
  /* 底栏原来写死 --bg-elevated（实色）：界面实心度滑杆对整条底栏毫无作用
     —— 拉满时其它三块都变实，唯独这块本来就不透（在有壁纸时会「实得
     突然」，其它区域仍透出壁纸）。改成与侧栏/顶栏同一套插值。 */
  background: var(--glass-bg);
  backdrop-filter: blur(var(--glass-blur)) saturate(var(--glass-saturation, 180%));
  -webkit-backdrop-filter: blur(var(--glass-blur)) saturate(var(--glass-saturation, 180%));
  border-top: 1px solid var(--border-default);
  display: flex;
  align-items: center;
  padding: 0 12px;
  gap: 8px;
  position: relative;
}

/* 命令输入框：外观（边框/圆角/聚焦环/字号）由 MyInput 的 bare+small 承担，
   这里只定它的宽度策略 —— **固定占本栏左半**（可收缩，窄栏时优先让输入框
   变窄而不是把按钮挤出可视区）。此前是 flex:1 撑满剩余空间，工具钮全被顶到
   输入框右边贴着，栏的右半一片空白。

   必须挂在 .cmd-slot（包裹层）而不是 MyInput 上，理由见模板处注释：MyInput 的
   class 会被转给内层 ElInput，而 flex 属性只对 .command-bar 的直接子元素生效。
   .cmd-slot 保持块级即可（myui v1.9.6 起 .my-field--bare 自身 width:100%，
   块上下文里会自动撑满，不再依赖「逐级撑满」的隐式行为）。 */
.cmd-slot {
  flex: 0 1 50%;
  min-width: 0;
}

/* 输入框底色改透明：命令栏本身已是 var(--glass-bg)（颜色随主题色、alpha
   随界面实心度），输入框若再压一层 myui 的 --bg-elevated 实底，
   整条栏就只有左右两端透、中间那块是死色 —— 与侧栏/顶栏的观感割裂。
   只清背景，边框与聚焦环（myui 用 box-shadow 画的）原样保留。
   特异性 (0,2,0) 高于 myui 的 .my-input__wrapper (0,1,0)，无需 !important。 */
.cmd-slot :deep(.my-input__wrapper) {
  background-color: transparent;
}

/* 输入框与工具钮之间的弹性空档 */
.bar-spacer {
  flex: 1;
  min-width: 0;
}

/* 会话放行指示器：警示色胶囊，点击撤销（从 AppTopBar 迁入，用户指定
   落位在命令输入框右侧、快捷按钮左侧）。 */
.session-allowed-chip {
  display: flex;
  align-items: center;
  gap: 4px;
  height: 22px;
  margin-right: 4px;
  padding: 0 8px;
  background: var(--warning-muted);
  border: 1px solid var(--warning);
  border-radius: var(--radius-full, 999px);
  color: var(--warning);
  font-size: var(--fs-2xs);
  font-weight: 600;
  white-space: nowrap;
  cursor: pointer;
}

.session-allowed-chip:hover {
  background: var(--warning);
  color: var(--text-inverse);
}

/* 工具栏按钮改用 MyButton 后，这里只剩排版：不换行、不被 flex 压扁、
   图标与文字的间距（按钮本身不提供图标/文字 gap）。配色 / 描边 / 圆角 /
   hover / focus 环全部由 variant 承担。
   激活态也不再自绘 .active 底色，改由 :variant 在 secondary ⇄ primary 间切。 */
.bar-btn {
  flex-shrink: 0;
  white-space: nowrap;
  gap: 4px;
}

/* AI 活动计数：运行中的 MCP 调用条数，紧贴按钮文字。 */
.mcp-running-badge {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  min-width: 15px;
  height: 15px;
  padding: 0 4px;
  border-radius: var(--radius-full);
  background: var(--accent-primary);
  color: var(--text-inverse);
  font-size: var(--fs-2xs);
  line-height: 1;
}

/* 分屏菜单：虽然弹层 teleport 到 body，内容元素仍带本组件的 scope id，
   scoped 规则照常生效（需要穿透子组件的内部结构时才要 :deep）。 */
.split-menu {
  display: flex;
  flex-direction: column;
  gap: 2px;
  padding: 4px;
  min-width: 132px;
  background: var(--glass-bg-popup);
  border: 1px solid var(--glass-border);
  border-radius: var(--radius-lg);
  box-shadow: var(--shadow-lg);
}

/* 浮层面板（历史 / 快捷命令）
   定位已交给 MyPopover（Reka popper：teleport、视口碰撞翻转、点外关闭、Esc），
   这里只保留面板自身的盒子与内部布局。 */
.float-panel {
  max-height: min(60vh, calc(100dvh - 96px));
  background: var(--glass-bg-popup);
  border: 1px solid var(--glass-border);
  border-radius: var(--radius-lg);
  box-shadow: var(--glass-highlight), var(--shadow-lg);
  display: flex;
  flex-direction: column;
  overflow: hidden;
}

/* popper 外壳只负责定位与尺寸，玻璃表面由内部面板绘制，避免双层边框。 */
:global(html .cb-popper.my-popper) {
  padding: 0;
  border: none !important;
  background: transparent !important;
  box-shadow: none !important;
  backdrop-filter: none !important;
  -webkit-backdrop-filter: none !important;
  overflow: visible;
  max-width: none;
}

/* 面板宽度改由 MyPopover 的 :popper-style 给到 popper 外壳（见模板注释），
   面板自身只占满外壳。这里**不能**再写死 width —— 外壳 150px / 面板 480px
   的错配正是「浮层溢出窗口右缘」的根因。
   max-height 同理：top-end 是底对齐，面板过高时顶边会越过窗口上沿；
   限高后由 .float-list（已有 flex:1 + overflow-y:auto）内部滚动。 */
.history-panel {
  width: 100%;
}

.quick-panel {
  width: 100%;
}

.float-header {
  padding: 12px;
  border-bottom: 1px solid var(--border-default);
  display: flex;
  align-items: center;
  justify-content: space-between;
}

.float-title {
  font-size: var(--fs-sm);
  font-weight: 600;
  color: var(--text-primary);
}

/* 浮层标题栏里的文字链按钮。myui small 尺寸的左右内边距相对 11px 字号
   的标题行偏宽，收一档；「管理」那枚改用 ghost-primary 变体表达强调色，
   不再自写 .link-btn.manage 的 color。 */
.link-btn {
  padding: 0 4px;
}

.float-list {
  flex: 1;
  overflow-y: auto;
  padding: 4px 0;
}

.empty {
  padding: 16px;
  text-align: center;
  color: var(--text-secondary);
  font-size: var(--fs-xs);
}

.history-item {
  display: flex;
  align-items: center;
  min-height: 36px;
  padding: 6px 12px;
  gap: 8px;
  cursor: pointer;
  border-radius: var(--radius-sm);
  transition: background var(--duration-fast) var(--ease-in-out);
}

.history-item:hover {
  background: var(--surface-translucent-hover);
}

.history-item:focus-visible,
.qc-item:focus-visible {
  outline: 2px solid var(--accent);
  outline-offset: -2px;
}

/* 钉住钮只保留布局；选中/未选中的视觉差异交给 MyIconButton 的 active
   （底色+前景色双通道，并输出 aria-pressed）。 */
.pin-btn {
  flex: none;
}

.cmd-text {
  flex: 1;
  min-width: 0;
  font-size: var(--fs-xs);
  color: var(--text-primary);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

/* 删除钮：MyIconButton 提供按钮本体，这里只调尺寸感与默认色的弱化。 */
.del-btn {
  flex: none;
  opacity: 0.7;
}

.qc-group-title {
  padding: 8px 12px 4px;
  font-size: var(--fs-2xs);
  font-weight: 600;
  color: var(--text-secondary);
  letter-spacing: 0.04em;
}

.qc-item {
  display: flex;
  align-items: center;
  width: 100%;
  min-height: 40px;
  padding: 8px 12px;
  gap: 8px;
  cursor: pointer;
  border: none;
  border-radius: var(--radius-sm);
  background: transparent;
  color: inherit;
  font: inherit;
  text-align: left;
  transition: background var(--duration-fast) var(--ease-in-out);
}

.qc-item:hover {
  background: var(--surface-translucent-hover);
}

.qc-item:active {
  background: var(--bg-surface-active);
}

.qc-arrow {
  flex: none;
  color: var(--accent-primary);
}

.qc-text {
  flex: 1;
  min-width: 0;
}

.qc-label {
  font-size: var(--fs-xs);
  color: var(--text-primary);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.qc-cmd {
  font-size: var(--fs-2xs);
  color: var(--text-secondary);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
</style>
