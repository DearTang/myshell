<!-- MCP 会话记录副屏（右侧栏位，仅属于当前活动的 MCP 专属会话标签）。
     记录只在前端内存（ui.mcpActivityLog，最近 200 条），不落盘。
     会话隔离：按「连接 + MCP 客户端实例」精确过滤（matchesMcpSession），
     不同 MCP 客户端进程互不可见，用户手工打开的普通会话永远不渲染本面板。 -->
<script setup lang="ts">
import { computed, onBeforeUnmount, ref, watch } from "vue";
import { MyIcon, MyIconButton, toast } from "myui";
import { ui } from "@/store/ui";
import {
  channelLabel,
  clientProcessLabel,
  formatActivityClock,
  matchesMcpSession,
  sortMcpActivity,
  type McpActivityEntry,
} from "@/composables/mcpActivity";
import { releaseMcpExecLock } from "@/composables/useMcpBridge";

defineOptions({ name: "McpActivityPanel" });

const props = defineProps<{
  connectionId?: string;
  connectionName?: string;
  clientInstanceId?: string;
  clientPid?: number;
  /** 面板宽度（px）；在主壳层右侧栏位传入时启用左缘拖拽调宽。 */
  width?: number;
}>();

const emit = defineEmits<{ close: []; "width-change": [w: number] }>();

const expanded = ref<Set<string>>(new Set());

const scopedLog = computed(() =>
  ui.mcpActivityLog.filter((entry) =>
    matchesMcpSession(entry, {
      connectionId: props.connectionId,
      connectionName: props.connectionName,
      clientInstanceId: props.clientInstanceId,
      clientPid: props.clientPid,
    }),
  ),
);
const ordered = computed(() => sortMcpActivity(scopedLog.value));
const runningCount = computed(
  () => scopedLog.value.filter((entry) => entry.status === "running").length,
);

const sessionSubtitle = computed(() => {
  const name = props.connectionName || props.connectionId || "未命名连接";
  if (props.clientPid && props.clientPid > 0) {
    const alive = ui.mcpAlivePids.includes(props.clientPid);
    const label = clientProcessLabel(props.clientPid);
    return `${name} · ${alive ? label : `${label} · 已退出`}`;
  }
  return name;
});

watch(
  () => [props.connectionId, props.clientInstanceId, props.clientPid],
  () => {
    expanded.value = new Set();
  },
);

function processBadge(entry: McpActivityEntry): string {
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

/** 只有真正的后台通道才置灰提示「用户看不到」；前台展示并不隐藏。 */
function isBackgroundChannel(channel: string): boolean {
  return (
    channel === "pipe" ||
    channel === "exec_channel" ||
    channel === "background" ||
    channel === "headless" ||
    channel === "headless_fallback"
  );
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

let stopResize: (() => void) | null = null;

function onResizeStart(e: MouseEvent): void {
  if (!props.width) return;
  e.preventDefault();
  const startX = e.clientX;
  const startW = props.width;
  const onMove = (ev: MouseEvent): void => {
    const w = Math.min(720, Math.max(300, startW - (ev.clientX - startX)));
    emit("width-change", w);
  };
  const onUp = (): void => {
    document.removeEventListener("mousemove", onMove);
    document.removeEventListener("mouseup", onUp);
    stopResize = null;
  };
  stopResize = onUp;
  document.addEventListener("mousemove", onMove);
  document.addEventListener("mouseup", onUp);
}

onBeforeUnmount(() => {
  stopResize?.();
});
</script>

<template>
  <div
    class="mcp-activity-panel"
    :style="width ? { width: `${width}px` } : undefined"
    role="complementary"
    aria-label="MCP 调用记录"
  >
    <div v-if="width" class="resize-handle" @mousedown="onResizeStart" />

    <header class="panel-header">
      <div class="header-titles">
        <span class="panel-title">
          <MyIcon class="title-icon" :size="14" name="Tools" />
          MCP 调用记录
          <span v-if="runningCount" class="running-count">{{ runningCount }} 个执行中</span>
        </span>
        <span class="ctx-label" :title="sessionSubtitle">{{ sessionSubtitle }}</span>
      </div>
      <div class="header-actions">
        <span class="panel-hint">仅本次运行</span>
        <MyIconButton
          title="关闭 MCP 调用记录"
          label="关闭 MCP 调用记录"
          size="14"
          name="Close"
          @click="emit('close')"
        />
      </div>
    </header>

    <div class="act-scroll">
      <div v-if="ordered.length === 0" class="empty">
        {{ props.connectionName ? `${props.connectionName} 暂无 MCP 调用` : "尚无 MCP 调用" }}
      </div>

      <ul v-else class="act-list">
        <li
          v-for="entry in ordered"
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
            <span class="act-channel" :class="{ 'is-invisible': isBackgroundChannel(entry.channel) }">
              {{ channelLabel(entry.channel) }}
            </span>
            <span class="act-pid" :title="clientProcessLabel(entry.clientPid)">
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
            <div
              v-if="!entry.error && !entry.stdout && !entry.stderr && !entry.result"
              class="act-block"
            >
              <div class="act-label">结果</div>
              <pre class="is-muted">（无输出）</pre>
            </div>
            <div class="act-meta">
              <span v-if="entry.exitCode !== undefined && entry.exitCode !== null">
                退出码 {{ entry.exitCode }}
              </span>
              <span v-if="entry.durationMs !== undefined">
                耗时 {{ formatDuration(entry.durationMs) }}
              </span>
              <span v-if="entry.outputFile" class="act-path" :title="entry.outputFile">
                输出文件 {{ entry.outputFile }}
              </span>
              <button v-if="isBusy(entry)" type="button" class="act-action" @click="release(entry)">
                解除占用
              </button>
            </div>
          </div>
        </li>
      </ul>
    </div>
  </div>
</template>

<style scoped>
.mcp-activity-panel {
  flex-shrink: 0;
  height: 100%;
  display: flex;
  flex-direction: column;
  min-height: 0;
  overflow: hidden;
  background: var(--surface-translucent);
  position: relative;
}

.resize-handle {
  position: absolute;
  left: -3px;
  top: 0;
  bottom: 0;
  width: 6px;
  cursor: col-resize;
  z-index: 5;
}

.panel-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  padding: 10px 14px;
  border-bottom: 1px solid var(--border-default);
  flex-shrink: 0;
}

.header-titles {
  display: flex;
  flex-direction: column;
  min-width: 0;
}

.panel-title {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  font-size: var(--fs-sm);
  font-weight: 600;
  color: var(--text-primary);
}

.title-icon {
  color: var(--accent-primary);
}

.ctx-label {
  font-size: var(--fs-2xs);
  color: var(--text-tertiary);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.running-count,
.panel-hint {
  font-size: var(--fs-2xs);
  font-weight: 400;
  color: var(--text-secondary);
}

.header-actions {
  display: flex;
  align-items: center;
  gap: 6px;
  flex-shrink: 0;
}

.empty {
  padding: 20px 12px;
  text-align: center;
  font-size: var(--fs-xs);
  color: var(--text-secondary);
}

.act-scroll {
  flex: 1;
  min-height: 0;
  overflow-y: auto;
  padding: 8px 10px 10px;
}

.act-list {
  margin: 0;
  padding: 0;
  list-style: none;
}

.act-item {
  border-radius: var(--radius-sm);
  padding: 5px 6px;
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

.act-action {
  padding: 1px 8px;
  border: 1px solid var(--border-default);
  border-radius: var(--radius-sm);
  background: transparent;
  color: var(--text-primary);
  font-size: var(--fs-2xs);
  cursor: pointer;
}

.act-action:hover {
  background: var(--surface-translucent-hover);
}
</style>
