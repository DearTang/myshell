<script setup lang="ts">
import { computed, ref } from "vue";
import { open, save } from "@tauri-apps/plugin-dialog";
import { MyButton, MyCheckbox, MyDialog } from "myui";
import {
  planKnownHostsImport,
  applyKnownHostsImport,
  listKnownHostsForExport,
  exportKnownHosts,
  type PlannedKnownHost,
  type KnownHostImportResult,
} from "@/api";

defineOptions({ name: "KnownHostsSection" });

type ImportStatus = "new" | "duplicate" | "conflict";
interface ImportRow {
  host: string;
  port: number;
  keyType: string;
  fingerprint: string;
  status: ImportStatus;
  lineNumbers: number[];
  checked: boolean;
}

const busy = ref(false);
const error = ref<string | null>(null);
const message = ref<string | null>(null);
const rows = ref<ImportRow[]>([]);
const parseErrors = ref<{ lineNumber: number; reason: string }[]>([]);
const sourceName = ref("");
const showPreview = ref(false);
const showExport = ref(false);
const exportPath = ref<string | null>(null);
const exportRecords = ref<{ host: string; port: number; keyType: string; publicKey: string; fingerprint: string; firstSeen: string }[]>([]);
const skippedWithoutKey = ref(0);
const checkedRows = computed(() => rows.value.filter((row) => row.checked));
const importableCount = computed(() => checkedRows.value.filter((row) => row.status === "new").length);

async function chooseImportFile(): Promise<void> {
  error.value = null;
  message.value = null;
  const selected = await open({
    multiple: false,
    filters: [{ name: "OpenSSH known_hosts", extensions: ["txt", "known_hosts", ""] }],
  });
  if (!selected || Array.isArray(selected)) return;
  busy.value = true;
  try {
    const plan = await planKnownHostsImport(selected);
    sourceName.value = selected.split(/[\\/]/).pop() ?? selected;
    parseErrors.value = plan.errors;
    const grouped = new Map<string, ImportRow>();
    for (const item of plan.items as PlannedKnownHost[]) {
      const status = item.status === "imported" ? "new" : item.status;
      // Every host+port occupies one plan slot. Keep the exact source-line
      // identity, including separate algorithms that cannot both be imported.
      const key = `${item.entry.host}:${item.entry.port}:${item.entry.lineNumber}`;
      const existing = grouped.get(key);
      if (existing) {
        existing.status = status === "conflict" ? "conflict" : existing.status;
        existing.checked = existing.status === "new";
      } else {
        grouped.set(key, {
          host: item.entry.host,
          port: item.entry.port,
          keyType: item.entry.keyType,
          fingerprint: item.entry.fingerprint,
          status,
          lineNumbers: [item.entry.lineNumber],
          checked: status === "new",
        });
      }
    }
    rows.value = [...grouped.values()];
    showPreview.value = true;
  } catch (e) {
    error.value = String(e);
  } finally {
    busy.value = false;
  }
}

async function commitImport(): Promise<void> {
  const selected = checkedRows.value.flatMap((row) => row.lineNumbers);
  if (selected.length === 0) {
    error.value = "请先勾选要导入的主机密钥";
    return;
  }
  busy.value = true;
  error.value = null;
  try {
    const result: KnownHostImportResult = await applyKnownHostsImport(selected);
    message.value = `已导入 ${result.imported} 项，跳过重复 ${result.duplicates} 项，冲突未覆盖 ${result.conflicts} 项。`;
    showPreview.value = false;
  } catch (e) {
    error.value = String(e);
  } finally {
    busy.value = false;
  }
}

async function chooseExportFile(): Promise<void> {
  error.value = null;
  message.value = null;
  const selected = await save({
    defaultPath: "myshell-known-hosts.txt",
    filters: [{ name: "OpenSSH known_hosts", extensions: ["txt", "known_hosts"] }],
  });
  if (!selected) return;
  busy.value = true;
  try {
    const records = await listKnownHostsForExport();
    const exportable = records.filter((record) => record.publicKey.trim().length > 0);
    skippedWithoutKey.value = records.length - exportable.length;
    if (exportable.length === 0) {
      message.value = "没有可导出的记录：旧版信任记录未保存公钥，无法从指纹还原。请重新连接以保存公钥，或先从真实 known_hosts 文件导入。";
      return;
    }
    exportPath.value = selected;
    exportRecords.value = exportable;
    showExport.value = true;
  } catch (e) {
    error.value = String(e);
  } finally {
    busy.value = false;
  }
}

async function commitExport(): Promise<void> {
  if (!exportPath.value) return;
  busy.value = true;
  error.value = null;
  try {
    const count = await exportKnownHosts(exportRecords.value, exportPath.value);
    message.value = `已导出 ${count} 项到新文件。`;
    showExport.value = false;
  } catch (e) {
    error.value = String(e);
  } finally {
    busy.value = false;
  }
}
</script>

<template>
  <section class="settings-block known-hosts-section">
    <h2 class="block-title">主机密钥</h2>
    <p class="block-hint">
      导入 OpenSSH known_hosts，或把当前信任记录导出为真实 known_hosts 文件。只读写你选择的文件，不会访问或改写
      <code>~/.ssh/known_hosts</code>。已有指纹相同的记录跳过，指纹不同的记录标记为冲突且绝不覆盖。
    </p>
    <div v-if="error" class="msg-box error" role="alert">{{ error }}</div>
    <div v-if="message" class="msg-box success" role="status">{{ message }}</div>
    <div class="field-row">
      <span class="field-label">导入 / 导出</span>
      <div class="field-control io-row">
        <MyButton :loading="busy" @click="chooseImportFile">导入 known_hosts</MyButton>
        <MyButton variant="secondary" :loading="busy" @click="chooseExportFile">导出到新文件</MyButton>
      </div>
    </div>
  </section>

  <MyDialog v-model="showPreview" title="导入主机密钥预览" :width="720" dismissable draggable fullscreenable>
    <p class="dialog-intro">
      来源：{{ sourceName }}。只有「新增」项会写入；重复项自动跳过，冲突项保持现有信任不变。
    </p>
    <div v-if="parseErrors.length" class="parse-errors" role="alert">
      {{ parseErrors.length }} 行无法解析：
      <span v-for="(item, index) in parseErrors" :key="index">第 {{ item.lineNumber }} 行 {{ item.reason }}；</span>
    </div>
    <div class="entry-list">
      <label v-for="(row, index) in rows" :key="`${row.host}:${row.port}:${row.lineNumbers[0]}:${index}`" class="entry-row">
        <MyCheckbox v-model="row.checked" bare :disabled="row.status !== 'new'" @click.stop />
        <span class="entry-host">{{ row.host }}:{{ row.port }}</span>
        <span class="entry-type">{{ row.keyType }}</span>
        <span class="entry-status" :class="row.status">{{ row.status === "new" ? "新增" : row.status === "duplicate" ? "重复（跳过）" : "冲突（不覆盖）" }}</span>
      </label>
    </div>
    <p v-if="rows.length === 0" class="block-hint">没有可导入的主机密钥。</p>
    <div class="dialog-actions">
      <MyButton variant="secondary" @click="showPreview = false">取消</MyButton>
      <MyButton variant="primary" :loading="busy" :disabled="importableCount === 0" @click="commitImport">
        导入 {{ importableCount }} 项
      </MyButton>
    </div>
  </MyDialog>

  <MyDialog v-model="showExport" title="确认导出主机密钥" size="sm" dismissable>
    <p class="dialog-intro">
      将写出 {{ exportRecords.length }} 项真实 OpenSSH 格式记录。旧版信任记录若未保存公钥，无法还原，已排除
      {{ skippedWithoutKey }} 项。导出目标是新文件，不会覆盖任何已有信任。
    </p>
    <div class="dialog-actions">
      <MyButton variant="secondary" @click="showExport = false">取消</MyButton>
      <MyButton variant="primary" :loading="busy" @click="commitExport">导出到新文件</MyButton>
    </div>
  </MyDialog>
</template>

<style scoped>
.io-row { display: flex; flex-wrap: wrap; gap: 8px; }
.msg-box { margin-bottom: 12px; padding: 10px 14px; border-radius: var(--radius-md); font-size: var(--fs-xs); }
.msg-box.error { background: var(--error-muted); border: 1px solid var(--error); color: var(--error); }
.msg-box.success { background: var(--success-muted); border: 1px solid var(--success); color: var(--success); }
.dialog-intro { font-size: var(--fs-xs); line-height: 1.6; color: var(--text-secondary); margin-bottom: 12px; }
.parse-errors { margin-bottom: 12px; padding: 8px 10px; border-radius: var(--radius-md); background: var(--error-muted); color: var(--error); font-size: var(--fs-2xs); }
.entry-list { max-height: 360px; overflow: auto; border: 1px solid var(--border-subtle); border-radius: var(--radius-md); }
.entry-row { display: flex; align-items: center; flex-wrap: wrap; gap: 8px; padding: 10px 12px; border-bottom: 1px solid var(--border-subtle); font-size: var(--fs-xs); }
.entry-row:last-child { border-bottom: 0; }
.entry-host { overflow-wrap: anywhere; color: var(--text-primary); }
.entry-type { color: var(--text-tertiary); }
.entry-status { margin-left: auto; }
.entry-status.new { color: var(--success); }
.entry-status.duplicate { color: var(--text-tertiary); }
.entry-status.conflict { color: var(--warning); }
.dialog-actions { display: flex; justify-content: flex-end; flex-wrap: wrap; gap: 10px; margin-top: 20px; }
</style>
