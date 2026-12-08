<!-- MCP 活动面板：把每个 AI 会话（MCP 服务器进程）的调用历史摊开给用户看。
     存在的理由：pipe / ssh_run / ssh_read_text 按设计不写终端，headless 降级更是
     完全静默 —— 没有这层记录，用户只知道「AI 调过 MCP」，不知道调了什么、结果如何。
     记录只在前端内存（ui.mcpActivityLog，最近 200 条），不落盘。 -->
<script setup lang="ts">
import { computed, ref } from "vue";
import { MyIconButton } from "myui";
import { ui } from "@/store/ui";
import {
  channelLabel,
  formatActivityClock,
  groupMcpActivity,
  type McpActivityEntry,
} from "@/composables/mcpActivity";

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
const groups = computed(() => groupMcpActivity(scopedLog.value));
const runningCount = computed(
  () => scopedLog.value.filter((entry) => entry.status === "running").length,
);

function toggle(operationId: string): void {
  const next = new Set(expanded.value);
  if (next.has(operationId)) next.delete(operationId);
  else next.add(operationId);
  expanded.value = next;
}

function statusLabel(status: McpActivityEntry["status"]): string {
  return status === "running" ? "执行中" : status === "succeeded" ? "成功" : "失败";
}

function formatDuration(ms: number): string {
  return ms >= 1000 ? `${(ms / 1000).toFixed(1)}s` : `${ms}ms`;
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

    <div v-if="groups.length === 0" class="empty">
      {{ props.connectionName ? `${props.connectionName} 暂无 MCP 调用` : "当前无活动连接" }}
    </div>

    <div v-else class="act-groups">
      <section v-for="group in groups" :key="group.clientPid" class="act-group">
        <header class="act-group-title">
          <span>{{ group.label }}</span>
          <span class="act-group-count">{{ group.entries.length }} 条</span>
        </header>
        <ul class="act-list">
          <li
            v-for="entry in group.entries"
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
              <span class="act-channel" :class="{ 'is-invisible': entry.channel !== 'gui' }">
                {{ channelLabel(entry.channel) }}
              </span>
              <span class="act-conn">{{ entry.connectionName }}</span>
              <span class="act-status">{{ statusLabel(entry.status) }}</span>
            </button>

            <div class="act-detail">{{ entry.detail || "—" }}</div>

            <div v-if="expanded.has(entry.operationId)" class="act-expand">
              <div v-if="entry.error" class="act-block is-error">
                <div class="act-label">错误</div>
                <pre>{{ entry.error }}</pre>
              </div>
              <div v-else-if="entry.result" class="act-block">
                <div class="act-label">结果</div>
                <pre>{{ entry.result }}</pre>
              </div>
              <div v-else class="act-block">
                <div class="act-label">结果</div>
                <pre class="is-muted">（无输出）</pre>
              </div>
              <div class="act-meta">
                <span v-if="entry.exitCode !== undefined && entry.exitCode !== null">
                  退出码 {{ entry.exitCode }}
                </span>
                <span v-if="entry.durationMs !== undefined">耗时 {{ formatDuration(entry.durationMs) }}</span>
                <span v-if="entry.channel !== 'gui'">该通道按设计不在终端显示</span>
              </div>
            </div>
          </li>
        </ul>
      </section>
    </div>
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

.act-groups {
  flex: 1;
  min-height: 0;
  overflow-y: auto;
  padding: 6px 8px 8px;
}

.act-group + .act-group {
  margin-top: 8px;
  padding-top: 6px;
  border-top: 1px solid var(--border-default);
}

.act-group-title {
  display: flex;
  justify-content: space-between;
  padding: 4px 2px;
  font-size: var(--fs-2xs);
  color: var(--text-secondary);
  letter-spacing: 0.02em;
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

.act-conn {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-size: var(--fs-2xs);
  color: var(--text-secondary);
}

.act-status {
  flex: none;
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
  gap: 10px;
  font-size: var(--fs-2xs);
  color: var(--text-secondary);
}
</style>
