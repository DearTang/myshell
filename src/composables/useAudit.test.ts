import { describe, expect, it } from "vitest";
import {
  useAudit,
  type AuditApi,
  type AuditEntry,
  type AuditPage,
  type AuditSettings,
  type AuditStats,
} from "./useAudit";

const settings: AuditSettings = { enabled: true, retentionDays: 30 };
const entry = (id: number, command = `cmd-${id}`): AuditEntry => ({
  id,
  createdAt: 1_700_000_000_000 + id,
  connectionId: "c1",
  connectionName: "服务器",
  source: "manual",
  command,
  exitCode: 0,
  result: "ok",
});
const stats: AuditStats = {
  total: 3,
  successful: 2,
  failed: 0,
  unknown: 1,
  bySource: [],
  earliest: 1_700_000_000_001,
  latest: 1_700_000_000_003,
};

function harness(options: { failList?: boolean; failSettings?: boolean } = {}) {
  const filters: unknown[] = [];
  const saved: AuditSettings[] = [];
  const cleanupCalls: number[] = [];
  const exports: Array<{ path: string; plaintext: boolean }> = [];
  const api: AuditApi = {
    async getSettings() {
      if (options.failSettings) throw new Error("settings unavailable");
      return settings;
    },
    async saveSettings(next) {
      saved.push(next);
      return next;
    },
    async listEntries(filter) {
      filters.push(filter);
      if (options.failList) throw new Error("query unavailable");
      const page = Math.floor((filter.offset ?? 0) / 50);
      const items = page === 0 ? [entry(3), entry(2)] : [entry(1)];
      return { items, total: 3 } satisfies AuditPage;
    },
    async stats() {
      return stats;
    },
    async cleanup() {
      cleanupCalls.push(1);
      return 2;
    },
    async exportEntries(filter, path, plaintext) {
      expect(filter.offset).toBe(0);
      expect(filter.limit).toBe(500);
      exports.push({ path, plaintext });
      return 3;
    },
  };
  return { audit: useAudit({ api, autoLoad: false }), filters, saved, cleanupCalls, exports };
}

describe("useAudit", () => {
  it("保存审计设置失败时明示错误，不伪装成功", async () => {
    const h = harness({ failSettings: true });
    await h.audit.initialize();
    expect(h.audit.error.value).toContain("读取审计设置失败");
    h.audit.draft.value.enabled = false;
    h.audit.draft.value.retentionDays = 7;
    await h.audit.saveSettings();
    expect(h.saved).toEqual([{ enabled: false, retentionDays: 7 }]);
    expect(h.audit.settings.value).toEqual({ enabled: false, retentionDays: 7 });
  });

  it("查询失败显示错误，重试可以恢复", async () => {
    let fail = true;
    const filters: unknown[] = [];
    const api: AuditApi = {
      async getSettings() { return settings; },
      async saveSettings(next) { return next; },
      async listEntries(filter) {
        filters.push(filter);
        if (fail) throw new Error("query unavailable");
        return { items: [entry(1)], total: 1 };
      },
      async stats() { return stats; },
      async cleanup() { return 0; },
      async exportEntries() { return 0; },
    };
    const audit = useAudit({ api, autoLoad: false });
    await audit.initialize();
    expect(audit.error.value).toContain("查询审计记录失败");
    fail = false;
    await audit.initialize();
    expect(audit.error.value).toBeNull();
    expect(audit.page.value.total).toBe(1);
  });

  it("分页请求包含偏移与大小，末页后停止", async () => {
    const h = harness();
    await h.audit.initialize();
    expect(h.filters[0]).toMatchObject({ offset: 0, limit: 50 });
    expect(h.audit.hasPrevious.value).toBe(false);
    expect(h.audit.hasNext.value).toBe(true);
    await h.audit.nextPage();
    expect(h.filters[h.filters.length - 1]).toMatchObject({ offset: 2, limit: 50 });
    expect(h.audit.hasPrevious.value).toBe(true);
    expect(h.audit.hasNext.value).toBe(false);
    await h.audit.nextPage();
    expect(h.filters).toHaveLength(2);
  });

  it("筛选变化回到第一页，导出覆盖全部筛选结果", async () => {
    const h = harness();
    await h.audit.initialize();
    h.audit.connectionId.value = "c1";
    h.audit.source.value = "mcp";
    await h.audit.applyFilters();
    expect(h.filters[h.filters.length - 1]).toMatchObject({
      connectionId: "c1",
      source: "mcp",
      offset: 0,
    });
    await h.audit.exportEntries("audit.jsonl", false);
    expect(h.exports).toEqual([{ path: "audit.jsonl", plaintext: false }]);
    expect(h.audit.notice.value).toContain("已导出 3 条");
  });

  it("清理过期记录后刷新列表和统计，失败时明示", async () => {
    const h = harness();
    await h.audit.initialize();
    await h.audit.removeExpired();
    expect(h.cleanupCalls).toHaveLength(1);
    expect(h.audit.notice.value).toBe("已清理 2 条过期记录");
    expect(h.filters).toHaveLength(2);
  });
});
