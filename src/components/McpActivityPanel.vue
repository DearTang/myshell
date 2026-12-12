<!-- MCP 活动面板：把每个 AI 会话（MCP 服务器进程）的调用历史摊开给用户看。
     存在的理由：pipe / ssh_run / ssh_read_text 按设计不写终端，headless 降级更是
     完全静默 —— 没有这层记录，用户只知道「AI 调过 MCP」，不知道调了什么、结果如何。
     记录只在前端内存（ui.mcpActivityLog，最近 200 条），不落盘。

     单连接一条时间线：同一连接上的调用按时间连续排列，MCP 进程身份降级为每行
     徽标 —— 按进程分段会把一次任务拆成互不相邻的几块（看起来像多个对话）。
     底部控制台让用户不经 AI 直接在该连接执行命令并读回结果。 -->
<script setup lang="ts">
import { computed, onBeforeUnmount, reactive, ref, watch } from "vue";
import { toast, MyIconButton } from "myui";
import { ui } from "@/store/ui";
import {
  channelLabel,
  clientProcessLabel,
  formatActivityClock,
  sortMcpActivity,
  upsertMcpActivity,
  type McpActivityEntry,
} from "@/composables/mcpActivity";
import { releaseMcpExecLock } from "@/composables/useMcpBridge";
import { runConsoleCommand } from "@/composables/mcpConsoleExec";
import { visibleTerminalText } from "@/composables/terminalMarker";

defineOptions({ name: "McpActivityPanel" });

/** embedded = 作为右侧副屏的 tab 内容：标题与关闭由外层 tab 条承担。
 *  connectionId / connectionName = 只展示该连接的记录（副屏跟随当前活动连接）。 */
const props = withDefaults(
  defineProps<{ embedded?: boolean; connectionId?: string; connectionName?: string }>(),
  { embedded: false },
);

const emit = defineEmits<{ (e: "hide"): void }>();

const expanded = ref<Set<string>>(new Set());
// 每个连接只看自己的调用：MCP 日志是全局内存表，展示时按当前活动连接过滤，
// 避免两台服务器（或多台连接）的记录混在一起。
const scopedLog = computed(() => {
  if (props.connectionId) {
    return ui.mcpActivityLog.filter((entry) => entry.connectionId === props.connectionId);
  }
  if (props.connectionName) {
    return ui.mcpActivityLog.filter((entry) => entry.connectionName === props.connectionName);
  }
  return [];
});
const ordered = computed(() => sortMcpActivity(scopedLog.value));
const runningCount = computed(
  () => scopedLog.value.filter((entry) => entry.status === "running").length,
);

// 「只看某个 MCP 进程」过滤：同一连接可能先后被多个 AI 会话用过，排查时
// 需要把别人的调用排除掉。默认全部。
const pidFilter = ref<number | "all">("all");
const pidOptions = computed(() =>
  Array.from(
    new Set(scopedLog.value.map((entry) => entry.clientPid).filter((pid) => pid > 0)),
  ).sort((a, b) => a - b),
);
const visibleLog = computed(() =>
  pidFilter.value === "all"
    ? ordered.value
    : ordered.value.filter((entry) => entry.clientPid === pidFilter.value),
);
// 过滤目标进程退出后其记录仍可能被清空/裁剪：回落到「全部」而不是空白面板。
watch(pidOptions, (options) => {
  if (pidFilter.value !== "all" && !options.includes(pidFilter.value)) {
    pidFilter.value = "all";
  }
});

/** 进程徽标：存活的带心跳，已退出的明确标注（历史记录不会消失）。 */
function processBadge(entry: McpActivityEntry): string {
  if (entry.tool === "console") return "界面发起";
  const label = clientProcessLabel(entry.clientPid);
  if (entry.clientPid <= 0) return label;
  return ui.mcpAlivePids.includes(entry.clientPid) ? label : `${label} · 已退出`;
}

function toggle(operationId: string): void {
  const next = new Set(expanded.value);
  if (next.has(operationId)) next.delete(operationId);
  else next.add(operationId);
  expanded.value = next;
}

function statusLabel(status: McpActivityEntry["status"]): string {
  switch (status) {
    case "running":
      return "执行中";
    case "succeeded":
      return "成功";
    case "timed_out":
      return "超时";
    case "cancelled":
      return "已取消";
    case "unknown":
      return "结果未知";
    default:
      return "失败";
  }
}

function formatDuration(ms: number): string {
  return ms >= 1000 ? `${(ms / 1000).toFixed(1)}s` : `${ms}ms`;
}

/** 终端被占用时的记录：唯一允许手动释放锁的入口。 */
function isBusy(entry: McpActivityEntry): boolean {
  if (entry.status !== "failed") return false;
  return (
    entry.errorKind === "busy" ||
    (!!entry.error && entry.error.includes("仍在本进程该服务器的终端中执行"))
  );
}

function release(entry: McpActivityEntry): void {
  const released = releaseMcpExecLock(
    entry.connectionId,
    entry.clientPid > 0 ? entry.clientPid : undefined,
  );
  toast(released > 0 ? "已解除该连接的执行占用" : "没有找到可释放的占用", {
    type: released > 0 ? "success" : "warning",
  });
}

// ── 控制台：用户手打命令，不经 AI 的确认门（等同底栏命令栏）──
/** 命令草稿按连接保留：在 A 机面板里打到一半的命令不会跟着切到 B 机的输入框，
 *  回车打到另一台机器上。 */
const drafts = reactive<Record<string, string>>({});
const draft = computed({
  get: () => drafts[props.connectionId ?? ""] ?? "",
  set: (v) => {
    drafts[props.connectionId ?? ""] = v;
  },
});
const consoleText = ref("");
const consoleRunning = ref(false);
const consoleError = ref("");
const consoleExit = ref<number | null | undefined>(undefined);
let consoleCancelRequested = false;
let consoleRunSeq = 0;
// 原始输出不进响应式系统：`cat` 大日志时每帧对几十万字符做正则会卡界面，
// 所以节流 120ms 再清理一次，且只渲染尾部。
let consoleRaw = "";
let consoleRenderTimer: number | undefined;

function scheduleConsoleRender(): void {
  if (consoleRenderTimer !== undefined) return;
  consoleRenderTimer = window.setTimeout(() => {
    consoleRenderTimer = undefined;
    consoleText.value = visibleTerminalText(consoleRaw.slice(-200_000));
  }, 120);
}

onBeforeUnmount(() => {
  if (consoleRunning.value) consoleCancelRequested = true;
  if (consoleRenderTimer !== undefined) clearTimeout(consoleRenderTimer);
});

/** 清空输出区（不碰取消标志）。 */
function clearConsoleOutput(): void {
  if (consoleRenderTimer !== undefined) {
    clearTimeout(consoleRenderTimer);
    consoleRenderTimer = undefined;
  }
  consoleRaw = "";
  consoleText.value = "";
  consoleError.value = "";
  consoleExit.value = undefined;
}

// 切换连接时清空上一次的输出，避免把 A 服务器的结果看成 B 的；正在跑的
// 命令一并取消，它的输出不该落到新连接的面板下。进程筛选也归零：上一台
// 机器选中的进程不该成为这一台的过滤条件。
watch(
  () => props.connectionId,
  () => {
    if (consoleRunning.value) {
      consoleCancelRequested = true;
      consoleRunSeq += 1;
      consoleRunning.value = false;
    }
    clearConsoleOutput();
    pidFilter.value = "all";
  },
);

async function runConsole(): Promise<void> {
  const command = draft.value.trim();
  const connectionId = props.connectionId;
  if (!command || !connectionId || consoleRunning.value) return;
  const runSeq = ++consoleRunSeq;
  consoleCancelRequested = false;
  clearConsoleOutput();
  consoleRunning.value = true;
  const startedAt = Date.now();
  const base = {
    operationId: `console-${startedAt}`,
    connectionId,
    connectionName: props.connectionName || connectionId,
    tool: "console",
    channel: "console",
    clientPid: 0,
    detail: command,
    startedAt,
    updatedAt: startedAt,
    status: "running" as const,
  };
  ui.mcpActivityLog = upsertMcpActivity(ui.mcpActivityLog, base);
  const result = await runConsoleCommand(connectionId, command, {
    onOutput: (chunk) => {
      if (runSeq !== consoleRunSeq || props.connectionId !== connectionId) return;
      consoleRaw = (consoleRaw + chunk).slice(-400_000);
      scheduleConsoleRender();
    },
    isCancelled: () => consoleCancelRequested || runSeq !== consoleRunSeq,
  });
  // 落定后用剥离过回显与标记的最终输出覆盖流式预览。期间切了连接就不写
  // 控制台（那是另一台服务器的面板），记录仍按发起时的连接归档。
  const stillCurrent = runSeq === consoleRunSeq && props.connectionId === connectionId;
  if (stillCurrent) {
    if (consoleRenderTimer !== undefined) {
      clearTimeout(consoleRenderTimer);
      consoleRenderTimer = undefined;
    }
    consoleText.value = result.stdout.slice(-200_000);
    consoleError.value = result.error ?? "";
    consoleExit.value = result.exitCode;
  }
  if (runSeq === consoleRunSeq) consoleRunning.value = false;
  let finalStatus: McpActivityEntry["status"] = "failed";
  if (result.cancelled) finalStatus = "cancelled";
  else if (result.ok) finalStatus = "succeeded";
  ui.mcpActivityLog = upsertMcpActivity(ui.mcpActivityLog, {
    ...base,
    status: finalStatus,
    result: result.stdout.slice(-8192),
    stdout: result.stdout.slice(-4096),
    error: result.error,
    exitCode: result.exitCode,
    durationMs: Date.now() - startedAt,
    updatedAt: Date.now(),
  });
}

function cancelConsole(): void {
  consoleCancelRequested = true;
}
</script>

<template>
  <div class="float-panel mcp-activity-panel" role="complementary" aria-label="MCP 调用记录">
    <div v-if="!props.embedded" class="float-header">
      <span class="float-title">
        MCP 调用记录
        <span v-if="runningCount" class="running-count">{{ runningCount }} 个执行中</span>
      </span>
      <span class="header-actions">
        <span class="panel-hint">仅本次运行 · 不落盘</span>
        <MyIconButton
          title="关闭记录栏"
          label="关闭记录栏"
          size="12"
          name="Close"
          @click="emit('hide')"
        />
      </span>
    </div>

    <div class="act-scroll">
      <div v-if="ordered.length === 0" class="empty">
        {{ props.connectionName ? `${props.connectionName} 暂无 MCP 调用` : "尚无 MCP 调用" }}
      </div>

      <div v-if="pidOptions.length > 1" class="act-filter">
        <label>
          只看进程
          <select v-model="pidFilter">
            <option value="all">全部（{{ ordered.length }} 条）</option>
            <option v-for="pid in pidOptions" :key="pid" :value="pid">
              #{{ pid }}{{ ui.mcpAlivePids.includes(pid) ? "" : " · 已退出" }}
            </option>
          </select>
        </label>
      </div>

      <ul v-if="visibleLog.length" class="act-list">
        <li
          v-for="entry in visibleLog"
          :key="entry.operationId"
          class="act-item"
          :class="`is-${entry.status}`"
        >
          <button
            type="button"
            class="act-row"
            :aria-expanded="expanded.has(entry.operationId)"
            :title="entry.detail || entry.tool"
            @click="toggle(entry.operationId)"
          >
            <span class="act-dot" aria-hidden="true" />
            <span class="act-time">{{ formatActivityClock(entry.startedAt ?? entry.updatedAt) }}</span>
            <span class="act-tool">{{ entry.tool }}</span>
            <span class="act-channel" :class="{ 'is-invisible': entry.channel !== 'gui' && entry.channel !== 'console' }">
              {{ channelLabel(entry.channel) }}
            </span>
            <span
              class="act-pid"
              :title="entry.tool === 'console' ? '由面板控制台发起' : clientProcessLabel(entry.clientPid)"
            >
              {{ processBadge(entry) }}
            </span>
            <span class="act-status">{{ statusLabel(entry.status) }}</span>
          </button>

          <div class="act-detail">{{ entry.detail || "—" }}</div>

          <div v-if="expanded.has(entry.operationId)" class="act-expand">
            <div v-if="entry.errorKind || entry.hint" class="act-block">
              <div class="act-label">诊断</div>
              <pre v-if="entry.errorKind">error_kind: {{ entry.errorKind }}</pre>
              <pre v-if="entry.hint" class="is-muted">{{ entry.hint }}</pre>
            </div>
            <div v-if="entry.error" class="act-block is-error">
              <div class="act-label">失败原因</div>
              <pre>{{ entry.error }}</pre>
            </div>
            <div v-if="entry.stdout" class="act-block">
              <div class="act-label">stdout</div>
              <pre>{{ entry.stdout }}</pre>
            </div>
            <div v-if="entry.stderr" class="act-block">
              <div class="act-label">stderr</div>
              <pre>{{ entry.stderr }}</pre>
            </div>
            <div
              v-if="!entry.error && !entry.stdout && !entry.stderr && entry.result"
              class="act-block"
            >
              <div class="act-label">结果</div>
              <pre>{{ entry.result }}</pre>
            </div>
            <div v-if="!entry.error && !entry.stdout && !entry.stderr && !entry.result" class="act-block">
              <div class="act-label">结果</div>
              <pre class="is-muted">（无输出）</pre>
            </div>
            <div class="act-meta">
              <span v-if="entry.exitCode !== undefined && entry.exitCode !== null">
                退出码 {{ entry.exitCode }}
              </span>
              <span v-if="entry.durationMs !== undefined">耗时 {{ formatDuration(entry.durationMs) }}</span>
              <span
                v-if="entry.outputFile"
                class="act-path"
                :title="entry.outputFile"
              >输出文件 {{ entry.outputFile }}</span>
              <button v-if="isBusy(entry)" type="button" class="act-action" @click="release(entry)">
                解除占用
              </button>
            </div>
          </div>
        </li>
      </ul>
      <div v-else-if="ordered.length > 0" class="empty">该进程暂无记录</div>
    </div>

    <form v-if="props.connectionId" class="console-box" @submit.prevent="runConsole">
      <div class="console-title">
        <span>直接执行</span>
        <span class="panel-hint">{{ props.connectionName || props.connectionId }} · 与 AI 会话隔离</span>
      </div>
      <div class="console-input-row">
        <input
          v-model="draft"
          class="console-input"
          :disabled="consoleRunning"
          placeholder="输入命令，Enter 执行"
          aria-label="控制台命令"
        />
        <button
          v-if="!consoleRunning"
          type="submit"
          class="console-btn"
          :disabled="!draft.trim()"
        >执行</button>
        <button v-else type="button" class="console-btn is-danger" @click="cancelConsole">取消</button>
      </div>
      <pre v-if="consoleText" class="console-output">{{ consoleText }}</pre>
      <div v-if="consoleError" class="console-error">{{ consoleError }}</div>
      <div v-if="consoleExit !== undefined" class="console-meta">
        退出码 {{ consoleExit === null ? "未知" : consoleExit }}
      </div>
    </form>
  </div>
</template>

<style scoped>
.mcp-activity-panel {
  display: flex;
  flex-direction: column;
  flex: 1;
  min-height: 0;
  overflow: hidden;
}

.float-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  padding: 8px 10px;
  border-bottom: 1px solid var(--border-default);
}

.float-title {
  font-size: var(--fs-sm);
  font-weight: 600;
  color: var(--text-primary);
}

.running-count,
.panel-hint {
  margin-left: 6px;
  font-size: var(--fs-2xs);
  font-weight: 400;
  color: var(--text-secondary);
}

.empty {
  padding: 18px 10px;
  text-align: center;
  font-size: var(--fs-xs);
  color: var(--text-secondary);
}

.act-scroll {
  flex: 1;
  min-height: 0;
  overflow-y: auto;
  padding: 6px 8px 8px;
}

.act-filter {
  display: flex;
  justify-content: flex-end;
  padding: 2px 2px 6px;
  font-size: var(--fs-2xs);
  color: var(--text-secondary);
}

.act-filter select {
  margin-left: 4px;
  padding: 1px 4px;
  border: 1px solid var(--border-default);
  border-radius: var(--radius-sm);
  background: var(--bg-input, transparent);
  color: var(--text-primary);
  font-size: var(--fs-2xs);
}

.act-list {
  margin: 0;
  padding: 0;
  list-style: none;
}

.act-item {
  border-radius: var(--radius-sm);
  padding: 4px 6px;
}

.act-item + .act-item {
  margin-top: 2px;
}

.act-item:hover {
  background: var(--surface-translucent-hover);
}

.act-row {
  display: flex;
  align-items: center;
  gap: 6px;
  width: 100%;
  padding: 2px 0;
  border: 0;
  background: transparent;
  color: inherit;
  font: inherit;
  text-align: left;
  cursor: pointer;
}

.act-dot {
  width: 7px;
  height: 7px;
  flex: none;
  border-radius: var(--radius-full);
  background: var(--text-secondary);
}

.is-running .act-dot {
  background: var(--warning);
}

.is-succeeded .act-dot {
  background: var(--success);
}

.is-failed .act-dot {
  background: var(--danger);
}

.is-timed_out .act-dot,
.is-unknown .act-dot {
  background: var(--warning);
}

.is-cancelled .act-dot {
  background: var(--text-secondary);
}

.act-time {
  flex: none;
  font-variant-numeric: tabular-nums;
  font-size: var(--fs-2xs);
  color: var(--text-secondary);
}

.act-tool {
  flex: none;
  font-family: var(--font-mono, monospace);
  font-size: var(--fs-xs);
  color: var(--text-primary);
}

.act-channel {
  flex: none;
  padding: 0 5px;
  border-radius: var(--radius-full);
  border: 1px solid var(--border-default);
  font-size: var(--fs-2xs);
  color: var(--text-secondary);
}

.act-channel.is-invisible {
  border-color: var(--warning-muted);
  color: var(--warning);
}

.act-pid {
  flex: none;
  font-size: var(--fs-2xs);
  color: var(--text-secondary);
  opacity: 0.75;
}

.act-status {
  flex: none;
  margin-left: auto;
  font-size: var(--fs-2xs);
  color: var(--text-secondary);
}

.act-detail {
  margin-left: 13px;
  max-height: 72px;
  overflow: auto;
  white-space: pre-wrap;
  word-break: break-word;
  font-family: var(--font-mono, monospace);
  font-size: var(--fs-2xs);
  color: var(--text-primary);
  opacity: 0.85;
}

/* 顶栏右侧：提示文案 + 隐藏按钮 */
.header-actions {
  display: flex;
  align-items: center;
  gap: 4px;
}

.act-expand {
  margin: 4px 0 2px 13px;
  display: flex;
  flex-direction: column;
  gap: 4px;
}

.act-block {
  border-left: 2px solid var(--border-default);
  padding-left: 8px;
}

.act-block.is-error {
  border-left-color: var(--danger);
}

.act-label {
  font-size: var(--fs-2xs);
  color: var(--text-secondary);
}

.act-block pre {
  margin: 2px 0 0;
  max-height: 260px;
  overflow: auto;
  white-space: pre-wrap;
  word-break: break-word;
  font-family: var(--font-mono, monospace);
  font-size: var(--fs-2xs);
  color: var(--text-primary);
}

.act-block pre.is-muted {
  color: var(--text-secondary);
}

.act-meta {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 10px;
  font-size: var(--fs-2xs);
  color: var(--text-secondary);
}

.act-path {
  max-width: 100%;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.act-action,
.console-btn {
  padding: 1px 8px;
  border: 1px solid var(--border-default);
  border-radius: var(--radius-sm);
  background: transparent;
  color: var(--text-primary);
  font-size: var(--fs-2xs);
  cursor: pointer;
}

.act-action:hover,
.console-btn:hover:not(:disabled) {
  background: var(--surface-translucent-hover);
}

.console-btn:disabled {
  opacity: 0.5;
  cursor: default;
}

.console-btn.is-danger {
  border-color: var(--danger-subtle, var(--danger));
  color: var(--danger);
}

/* ── 底部控制台：固定不滚动，输出区独立滚动 ── */
.console-box {
  flex: none;
  border-top: 1px solid var(--border-default);
  padding: 8px;
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.console-title {
  display: flex;
  align-items: baseline;
  gap: 6px;
  font-size: var(--fs-2xs);
  color: var(--text-secondary);
}

.console-input-row {
  display: flex;
  gap: 6px;
}

.console-input {
  flex: 1;
  min-width: 0;
  padding: 3px 6px;
  border: 1px solid var(--border-default);
  border-radius: var(--radius-sm);
  background: var(--surface-translucent);
  color: var(--text-primary);
  font-family: var(--font-mono, monospace);
  font-size: var(--fs-xs);
}

.console-output {
  margin: 0;
  max-height: 240px;
  overflow: auto;
  padding: 4px 6px;
  border-radius: var(--radius-sm);
  background: var(--surface-translucent);
  white-space: pre-wrap;
  word-break: break-word;
  font-family: var(--font-mono, monospace);
  font-size: var(--fs-2xs);
  color: var(--text-primary);
}

.console-error {
  font-size: var(--fs-2xs);
  color: var(--danger);
}

.console-meta {
  font-size: var(--fs-2xs);
  color: var(--text-secondary);
}
</style>
