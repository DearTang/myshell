<script setup lang="ts">
import { computed, ref, shallowRef } from "vue";
import { save } from "@tauri-apps/plugin-dialog";
import { MyButton, MyInput, MySelect, MyToggle, confirmDialog } from "myui";
import {
  AUDIT_SOURCES,
  formatAuditTime,
  useAudit,
  type AuditApi,
} from "@/composables/useAudit";

defineOptions({ name: "AuditSection" });

const props = withDefaults(defineProps<{ api?: AuditApi }>(), {});
const audit = useAudit({ api: props.api });
const exporting = ref(false);
const exportError = shallowRef<string | null>(null);

const sourceOptions = [
  { label: "全部来源", value: "" },
  { label: "手动命令", value: "manual" },
  { label: "MCP 调用", value: "mcp" },
  { label: "CLI 调用", value: "cli" },
];

const connectionOptions = computed(() => {
  const names = new Map<string, string>();
  for (const item of audit.page.value.items) {
    if (!names.has(item.connectionId)) names.set(item.connectionId, item.connectionName || item.connectionId);
  }
  return [
    { label: "全部连接", value: "" },
    ...Array.from(names, ([value, label]) => ({ label, value })),
  ];
});

async function onEnabledChange(value: unknown): Promise<void> {
  audit.draft.value.enabled = Boolean(value);
  await audit.saveSettings();
}

function onRetentionChange(value: unknown): void {
  const days = Number(value);
  audit.draft.value.retentionDays = Number.isFinite(days) ? Math.max(1, Math.min(3650, Math.trunc(days))) : 30;
}

async function handleExport(plaintext: boolean): Promise<void> {
  if (plaintext) {
    const confirmed = await confirmDialog({
      title: "导出明文审计记录",
      type: "warning",
      message:
        "导出文件将包含可读的命令与执行结果，可能含有密码、令牌或敏感文件内容。请仅保存在可信本地位置，不要上传或分享。是否继续？",
    });
    if (!confirmed) return;
  }
  exporting.value = true;
  exportError.value = null;
  try {
    const path = await save({
      defaultPath: `myshell-audit-${new Date().toISOString().slice(0, 10)}.jsonl`,
      filters: [{ name: "JSONL 审计记录", extensions: ["jsonl"] }],
    });
    if (path) await audit.exportEntries(path, plaintext);
  } catch (e) {
    exportError.value = String(e);
  } finally {
    exporting.value = false;
  }
}
</script>

<template>
  <div class="audit-section">
    <section class="settings-block" aria-labelledby="audit-settings-title">
      <h2 id="audit-settings-title" class="block-title">命令审计</h2>
      <p class="audit-hint">
        审计保存在独立的 audit.db 中，命令与结果使用 AES-256-GCM 加密。关闭后停止记录，已有记录保留至过期清理。
      </p>
      <div class="field-row">
        <span class="field-label">启用命令审计</span>
        <div class="field-control">
          <MyToggle
            :model-value="audit.draft.value.enabled"
            :disabled="audit.saving.value || audit.settings.value === null"
            aria-label="启用命令审计"
            @update:model-value="onEnabledChange"
          />
        </div>
      </div>
      <div class="field-row">
        <label class="field-label" for="audit-retention">保留天数</label>
        <div class="field-control retention-control">
          <MyInput
            id="audit-retention"
            :model-value="String(audit.draft.value.retentionDays)"
            type="number"
            :min="1"
            :max="3650"
            :disabled="audit.saving.value || audit.settings.value === null"
            @update:model-value="onRetentionChange"
          />
          <MyButton
            size="small"
            :disabled="audit.saving.value || audit.settings.value === null"
            @click="audit.saveSettings()"
          >
            保存
          </MyButton>
        </div>
      </div>
      <p v-if="audit.error.value && !audit.loading.value" class="audit-error" role="alert">
        {{ audit.error.value }}
        <MyButton size="small" variant="secondary" @click="audit.initialize()">重试</MyButton>
      </p>
      <p v-if="audit.notice.value" class="audit-notice" role="status">{{ audit.notice.value }}</p>
    </section>

    <section class="settings-block" aria-labelledby="audit-records-title">
      <div class="audit-heading">
        <h2 id="audit-records-title" class="block-title">审计记录</h2>
        <div class="audit-actions">
          <MyButton size="small" :disabled="audit.loading.value || exporting" @click="audit.reload()">
            刷新
          </MyButton>
          <MyButton size="small" :disabled="audit.loading.value || exporting" @click="audit.removeExpired()">
            清理过期
          </MyButton>
          <MyButton size="small" :disabled="audit.loading.value || exporting" @click="handleExport(false)">
            导出密文 JSONL
          </MyButton>
          <MyButton size="small" :disabled="audit.loading.value || exporting" @click="handleExport(true)">
            导出明文…
          </MyButton>
        </div>
      </div>

      <div class="audit-filters" aria-label="审计筛选">
        <MySelect
          :model-value="audit.connectionId.value"
          :options="connectionOptions"
          aria-label="按连接筛选"
          @update:model-value="audit.connectionId.value = String($event); audit.applyFilters()"
        />
        <MySelect
          :model-value="audit.source.value"
          :options="sourceOptions"
          aria-label="按来源筛选"
          @update:model-value="audit.source.value = String($event); audit.applyFilters()"
        />
        <MyInput
          :model-value="audit.from.value"
          type="datetime-local"
          aria-label="开始时间"
          @update:model-value="audit.from.value = String($event); audit.applyFilters()"
        />
        <MyInput
          :model-value="audit.to.value"
          type="datetime-local"
          aria-label="结束时间"
          @update:model-value="audit.to.value = String($event); audit.applyFilters()"
        />
      </div>
      <p v-if="exportError" class="audit-error" role="alert">{{ exportError }}</p>

      <p v-if="audit.stats.value" class="audit-stats">
        共 {{ audit.stats.value.total }} 条 · 成功 {{ audit.stats.value.successful }} · 失败
        {{ audit.stats.value.failed }} · 未知退出码 {{ audit.stats.value.unknown }}
        <span v-if="audit.stats.value.bySource.length">
          ·
          <span v-for="item in audit.stats.value.bySource" :key="item.source">
            {{ AUDIT_SOURCES.find((source) => source === item.source) }} {{ item.count }}
          </span>
        </span>
      </p>

      <p v-if="audit.loading.value" class="audit-empty">正在加载审计记录…</p>
      <div v-else-if="audit.error.value" class="audit-empty audit-error" role="alert">
        <p>{{ audit.error.value }}</p>
        <MyButton size="small" variant="secondary" @click="audit.initialize()">重试</MyButton>
      </div>
      <div v-else-if="audit.page.value.items.length === 0" class="audit-empty">
        暂无符合条件的审计记录。启用审计后执行命令，记录会显示在这里。
      </div>
      <div v-else class="audit-table-wrap" tabindex="0" aria-label="审计记录表格，可横向滚动">
        <table class="audit-table">
          <thead>
            <tr>
              <th scope="col">时间</th>
              <th scope="col">连接</th>
              <th scope="col">来源</th>
              <th scope="col">命令</th>
              <th scope="col">退出码</th>
              <th scope="col">结果</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="item in audit.page.value.items" :key="item.id">
              <td class="audit-time">{{ formatAuditTime(item.createdAt) }}</td>
              <td>{{ item.connectionName || item.connectionId }}</td>
              <td>{{ item.source }}</td>
              <td><pre class="audit-command">{{ item.command }}</pre></td>
              <td>{{ item.exitCode ?? "未知" }}</td>
              <td><pre class="audit-result">{{ item.result }}</pre></td>
            </tr>
          </tbody>
        </table>
      </div>
      <div class="audit-pagination">
        <MyButton size="small" :disabled="!audit.hasPrevious.value || audit.loading.value" @click="audit.previousPage()">
          上一页
        </MyButton>
        <span>本页 {{ audit.page.value.items.length }} 条</span>
        <MyButton size="small" :disabled="!audit.hasNext.value || audit.loading.value" @click="audit.nextPage()">
          下一页
        </MyButton>
      </div>
    </section>
  </div>
</template>

<style scoped lang="scss">
.audit-section {
  display: flex;
  flex-direction: column;
  gap: 16px;
}

.audit-hint,
.audit-stats,
.audit-empty {
  color: var(--text-secondary);
  font-size: var(--fs-xs);
}

.audit-heading,
.audit-actions,
.audit-filters,
.audit-pagination,
.retention-control {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
}

.audit-heading {
  justify-content: space-between;
}

.retention-control {
  max-width: 240px;
}

.audit-filters > * {
  flex: 1 1 150px;
  min-width: 0;
}

.audit-error {
  color: var(--error);
  font-size: var(--fs-xs);
  overflow-wrap: anywhere;
}

.audit-notice {
  color: var(--success);
  font-size: var(--fs-xs);
}

.audit-table-wrap {
  overflow-x: auto;
  border: 1px solid var(--border-subtle);
  border-radius: var(--radius-md);
}

.audit-table {
  width: 100%;
  min-width: 760px;
  border-collapse: collapse;
  font-size: var(--fs-xs);

  th,
  td {
    padding: 8px 10px;
    border-bottom: 1px solid var(--border-subtle);
    text-align: left;
    vertical-align: top;
  }

  th {
    color: var(--text-secondary);
    background: var(--bg-elevated);
  }
}

.audit-time {
  white-space: nowrap;
}

.audit-command,
.audit-result {
  max-width: 320px;
  max-height: 120px;
  margin: 0;
  overflow: auto;
  white-space: pre-wrap;
  overflow-wrap: anywhere;
  font-family: inherit;
}

.audit-pagination {
  justify-content: flex-end;
}

.audit-pagination span {
  color: var(--text-secondary);
  font-size: var(--fs-xs);
}
</style>
