<!-- MCP 危险命令确认对话框（GUI 对话框形态，自包含）。
     旧版在 src-legacy/App.tsx 中用 ConfirmDialog + highlightDangerous 内联实现；
     Vue 版数据改来自 store/ui 的 ui.mcpConfirm（{ command, connectionName, reasons }），
     点击确认/取消调 resolveMcpConfirm(true/false)——store 里的 Promise resolver 把异步
     exec 流程与用户的按钮点击连接起来（语义同旧版 mcpConfirmResolver ref）。
     安全文案（标题/危害说明/拒绝后果说明）逐字保留，不得改动。

     窗口置顶（旧版行为完整移植）：对话框打开期间窗口置顶、取消最小化、聚焦并任务栏
     闪烁——用户此刻通常在另一个应用（AI agent 的编辑器/终端）里工作，后台弹窗意味着
     人工审查会无限期静默等待。解决后恢复普通（非置顶）窗口行为。

     危险片段高亮：splitDangerSegments（黑名单正则 + $()、反引号、写重定向字面模式），
     规则经 getCommandRules 拉取一次缓存；拉取失败时不高亮、仅展示原文。 -->
<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, onUnmounted, ref, watch } from "vue";
import { getCurrentWindow, UserAttentionType } from "@tauri-apps/api/window";
import { MyButton, MyDialog, MyIcon } from "myui";
import { resolveMcpConfirm, ui } from "@/store/ui";
import { getCommandRules } from "@/api";
import type { CommandRules } from "@/api";
import { splitDangerSegments } from "@/utils/ansi";
import type { DangerSegment } from "@/utils/ansi";

defineOptions({ name: "McpConfirmDialog" });

// 命令确认规则（黑名单正则用于高亮）。
//
// This used to be fetched ONCE in onMounted. The component is mounted
// unconditionally at app start (App.vue), so a single failure — or a rule set
// edited later in 设置 → MCP 支持, which writes the same file — left the
// dialog rendering every command with NO red highlighting, silently, for the
// rest of the session while still claiming 危害说明 is rules-driven.
// Refetch whenever the dialog opens, and re-fetch on the same event the
// settings panel dispatches after a save.
const rules = ref<CommandRules | null>(null);
const rulesFailed = ref(false);

async function refreshRules(): Promise<void> {
  try {
    rules.value = await getCommandRules();
    rulesFailed.value = false;
  } catch (e) {
    rules.value = null;
    rulesFailed.value = true;
    console.warn("[mcp-confirm] 读取命令规则失败，本次不高亮:", e);
  }
}

watch(
  () => ui.mcpConfirm,
  (v) => {
    if (v) void refreshRules();
  },
  { immediate: true },
);

onMounted(() => {
  window.addEventListener("myshell-command-rules-changed", refreshRules);
});
onBeforeUnmount(() => {
  window.removeEventListener("myshell-command-rules-changed", refreshRules);
});

/** 把命令串按危险片段切分（匹配黑名单正则 + 危险字面模式）；
 *  规则不可用时退化为单段原文（danger=false，不渲染红色）。 */
const segments = computed<DangerSegment[]>(() => {
  const confirm = ui.mcpConfirm;
  if (!confirm) return [];
  if (!rules.value) return [{ text: confirm.command, danger: false }];
  return splitDangerSegments(confirm.command, rules.value.blacklist);
});

// ── 窗口置顶 / 拉回前台（旧版 showMcpConfirm / resolveMcpConfirm 的窗口操作） ──
const win = getCurrentWindow();

watch(
  () => ui.mcpConfirm,
  (cur) => {
    if (cur) {
      win.setAlwaysOnTop(true).catch(() => {});
      win.unminimize().catch(() => {});
      win.show().catch(() => {});
      win.setFocus().catch(() => {});
      win.requestUserAttention(UserAttentionType.Critical).catch(() => {});
    } else {
      win.setAlwaysOnTop(false).catch(() => {});
    }
  },
);

onUnmounted(() => {
  win.setAlwaysOnTop(false).catch(() => {});
});

function onConfirm(): void {
  resolveMcpConfirm("allow");
}

function onAllowSession(): void {
  resolveMcpConfirm("session");
}

function onCancel(): void {
  resolveMcpConfirm("deny");
}
</script>

<template>
  <MyDialog
    :model-value="ui.mcpConfirm !== null"
    title="AI 请求执行高危命令"
    :width="400"
    danger
    confirm-text="确认执行"
    cancel-text="取消"
    dismissable
    @confirm="onConfirm"
    @cancel="onCancel"
  >
    <div v-if="ui.mcpConfirm" class="mcp-body">
      <div class="intro">
        AI agent 通过 MCP 请求在服务器
        <strong class="conn-name">[{{ ui.mcpConfirm.connectionName }}]</strong>
        上执行以下命令：
      </div>
      <div class="cmd-box" role="region" :aria-label="`待执行命令：${ui.mcpConfirm.command}`" tabindex="0">
        <span
          v-for="(seg, i) in segments"
          :key="i"
          :class="{ 'seg-danger': seg.danger }"
        >{{ seg.text }}</span>
      </div>
      <div v-if="ui.mcpConfirm.reasons.length > 0" class="reasons-box">
        <div class="reasons-title">
          <MyIcon class="reasons-icon" :size="12" name="Warning" />
          危害说明（命中的危险规则）
        </div>
        <ul class="reasons-list">
          <li v-for="(reason, i) in ui.mcpConfirm.reasons" :key="i">{{ reason }}</li>
        </ul>
      </div>
      <div class="note">
        点击「确认执行」仅允许本次，点击「本连接均允许」后该连接后续高危命令
        在 30 分钟空闲期内不再弹窗、直接执行；点击「取消」拒绝。取消后 AI
        会立即停止当前任务、向你说明任务进度，并等待你的指示。
      </div>
    </div>

    <!-- 自定义 footer：三按钮（取消 / 本轮会话均允许 / 确认执行）。
         MyDialog 默认 footer 仅两按钮，故整体接管。 -->
    <template #footer>
      <div class="mcp-footer">
        <MyButton variant="secondary" @click="onCancel">取消</MyButton>
        <MyButton variant="ghost-warning" @click="onAllowSession">本连接均允许</MyButton>
        <MyButton variant="danger" @click="onConfirm">确认执行</MyButton>
      </div>
    </template>
  </MyDialog>
</template>

<style scoped>
.mcp-body {
  font-size: var(--fs-xs);
  color: var(--text-secondary);
  line-height: 1.7;
}

.intro {
  margin-bottom: 12px;
}

.conn-name {
  color: var(--text-primary);
}

.cmd-box {
  background: var(--surface-translucent);
  cursor: text;
  border: 1px solid var(--glass-border);
  border-radius: var(--radius-md);
  padding: 12px;
  font-family: monospace;
  font-size: var(--fs-xs);
  color: var(--text-primary);
  white-space: pre-wrap;
  word-break: break-all;
  max-height: 120px;
  overflow: auto;
}

.cmd-box:focus-visible {
  outline: 2px solid var(--accent);
  outline-offset: 2px;
}

.seg-danger {
  color: var(--error);
  font-weight: 700;
  background: var(--error-muted);
  border-radius: 3px;
  padding: 0 2px;
}

.reasons-box {
  margin-top: 12px;
  background: var(--error-muted);
  border: 1px solid var(--error);
  border-radius: var(--radius-md);
  padding: 12px;
}

.reasons-title {
  font-size: var(--fs-xs);
  font-weight: 700;
  color: var(--error);
  margin-bottom: 4px;
  display: flex;
  align-items: center;
  gap: 4px;
}

.reasons-list {
  margin: 0;
  padding-left: 18px;
  font-size: var(--fs-xs);
  color: var(--text-secondary);
  line-height: 1.7;
}

.note {
  margin-top: 12px;
  color: var(--text-secondary);
}

/* 三按钮 footer：窄面板下「本轮会话均允许」文案较长，允许换行不挤压 */
.mcp-footer {
  display: flex;
  justify-content: flex-end;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
}

.mcp-footer :deep(.my-button) {
  min-height: 36px;
}

@media (max-width: 480px) {
  .mcp-footer :deep(.my-button) {
    flex: 1 1 100%;
  }
}
</style>
