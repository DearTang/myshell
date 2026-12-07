import { computed, onMounted, ref, shallowRef } from "vue";
import {
  cleanupAuditEntries,
  exportAuditEntries,
  getAuditSettings,
  getAuditStats,
  listAuditEntries,
  saveAuditSettings,
  type AuditEntry,
  type AuditFilter,
  type AuditPage,
  type AuditSettings,
  type AuditSource,
  type AuditStats,
} from "@/api";

export type {
  AuditEntry,
  AuditFilter,
  AuditPage,
  AuditSettings,
  AuditSource,
  AuditStats,
} from "@/api";

export interface AuditApi {
  getSettings(): Promise<AuditSettings>;
  saveSettings(settings: AuditSettings): Promise<AuditSettings>;
  listEntries(filter: AuditFilter): Promise<AuditPage>;
  stats(): Promise<AuditStats>;
  cleanup(): Promise<number>;
  exportEntries(filter: AuditFilter, path: string, plaintext: boolean): Promise<number>;
}

const auditApi: AuditApi = {
  getSettings: getAuditSettings,
  saveSettings: saveAuditSettings,
  listEntries: listAuditEntries,
  stats: getAuditStats,
  cleanup: cleanupAuditEntries,
  exportEntries: exportAuditEntries,
};

const PAGE_SIZE = 50;
const SOURCE_VALUES: AuditSource[] = ["manual", "mcp", "cli"];

export function useAudit(options: { api?: AuditApi; autoLoad?: boolean } = {}) {
  const api = options.api ?? auditApi;
  const settings = shallowRef<AuditSettings | null>(null);
  const draft = shallowRef<AuditSettings>({ enabled: true, retentionDays: 30 });
  const page = shallowRef<AuditPage>({ items: [], total: 0 });
  const stats = shallowRef<AuditStats | null>(null);
  const loading = shallowRef(false);
  const saving = shallowRef(false);
  const error = shallowRef<string | null>(null);
  const notice = shallowRef<string | null>(null);
  const connectionId = shallowRef("");
  const source = shallowRef("");
  const from = shallowRef("");
  const to = shallowRef("");
  const offset = shallowRef(0);

  const hasPrevious = computed(() => offset.value > 0);
  const hasNext = computed(() => offset.value + page.value.items.length < page.value.total);

  async function initialize(): Promise<void> {
    error.value = null;
    try {
      settings.value = await api.getSettings();
      draft.value = { ...settings.value };
    } catch (e) {
      error.value = `读取审计设置失败：${String(e)}`;
      return;
    }
    await Promise.all([reload(), reloadStats()]);
  }

  let queryVersion = 0;

  async function reload(): Promise<void> {
    const version = ++queryVersion;
    loading.value = true;
    error.value = null;
    try {
      const result = await api.listEntries(buildFilter());
      if (version === queryVersion) page.value = result;
    } catch (e) {
      if (version === queryVersion) error.value = `查询审计记录失败：${String(e)}`;
    } finally {
      if (version === queryVersion) loading.value = false;
    }
  }

  async function reloadStats(): Promise<void> {
    try {
      stats.value = await api.stats();
    } catch (e) {
      error.value = `读取审计统计失败：${String(e)}`;
    }
  }

  function buildFilter(): AuditFilter {
    return {
      connectionId: connectionId.value.trim() || undefined,
      source: source.value || undefined,
      from: localTimeToMs(from.value),
      to: localTimeToMs(to.value),
      limit: PAGE_SIZE,
      offset: offset.value,
    };
  }

  async function applyFilters(): Promise<void> {
    offset.value = 0;
    await Promise.all([reload(), reloadStats()]);
  }

  function previousPage(): Promise<void> {
    offset.value = Math.max(0, offset.value - PAGE_SIZE);
    return reload();
  }

  function nextPage(): Promise<void> {
    if (!hasNext.value) return Promise.resolve();
    offset.value += page.value.items.length;
    return reload();
  }

  async function saveSettings(): Promise<void> {
    if (saving.value) return;
    saving.value = true;
    error.value = null;
    notice.value = null;
    try {
      settings.value = await api.saveSettings(draft.value);
      draft.value = { ...settings.value };
      notice.value = "审计设置已保存";
    } catch (e) {
      error.value = `保存审计设置失败：${String(e)}`;
    } finally {
      saving.value = false;
    }
  }

  async function removeExpired(): Promise<void> {
    loading.value = true;
    error.value = null;
    notice.value = null;
    try {
      const removed = await api.cleanup();
      notice.value = `已清理 ${removed} 条过期记录`;
      await Promise.all([reload(), reloadStats()]);
    } catch (e) {
      error.value = `清理审计记录失败：${String(e)}`;
    } finally {
      loading.value = false;
    }
  }

  async function exportEntries(path: string, plaintext: boolean): Promise<void> {
    error.value = null;
    notice.value = null;
    try {
      // Empty filters export every retained row, not just this page.
      const count = await api.exportEntries(
        { ...buildFilter(), offset: 0, limit: 500 },
        path,
        plaintext,
      );
      notice.value = `已导出 ${count} 条${plaintext ? "明文" : "加密"}记录`;
    } catch (e) {
      error.value = `导出审计记录失败：${String(e)}`;
      throw e;
    }
  }

  if (options.autoLoad !== false) onMounted(initialize);

  return {
    settings,
    draft,
    page,
    stats,
    loading,
    saving,
    error,
    notice,
    connectionId,
    source,
    from,
    to,
    hasPrevious,
    hasNext,
    initialize,
    reload,
    reloadStats,
    saveSettings,
    removeExpired,
    applyFilters,
    previousPage,
    nextPage,
    exportEntries,
  };
}

export function localTimeToMs(value: string): number | undefined {
  if (!value) return undefined;
  const ms = new Date(value).getTime();
  return Number.isFinite(ms) ? ms : undefined;
}

export function formatAuditTime(ms: number): string {
  return new Date(ms).toLocaleString();
}

export const AUDIT_SOURCES = SOURCE_VALUES;
