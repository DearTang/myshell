// AiPanel 组件测试：纯 AI 助手界面（不含 MCP 记录 tab）、按 tabId 严格隔离
// 对话历史/草稿/单会话模型覆盖，切标签不泄漏另一个会话的内容。
import { createApp, h, nextTick, ref, type App } from "vue";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@/api", () => ({
  listAiModels: vi.fn(() =>
    Promise.resolve([
      {
        id: 1,
        name: "Supplier A",
        provider: "openai",
        modelId: "gpt-4o",
        isEnabled: true,
        isPreset: false,
        hasKey: true,
        models: [
          { id: "m1", modelId: "gpt-4o", label: "GPT-4o" },
          { id: "m2", modelId: "gpt-4o-mini", label: "GPT-4o Mini" },
        ],
      },
    ]),
  ),
  getActiveAiSelection: vi.fn(() => Promise.resolve({ id: 1, modelString: "gpt-4o" })),
  aiChat: vi.fn(() => Promise.resolve()),
  aiInspectHealthSsh: vi.fn(() => Promise.resolve()),
  aiInspectHealthLocal: vi.fn(() => Promise.resolve()),
  onAiToken: vi.fn(() => Promise.resolve(() => {})),
  onAiDone: vi.fn(() => Promise.resolve(() => {})),
  onAiError: vi.fn(() => Promise.resolve(() => {})),
  onAiRedacted: vi.fn(() => Promise.resolve(() => {})),
}));

import AiPanel from "./AiPanel.vue";
import { getSessionAi, resetAllSessionAi, setSessionAiModel } from "@/store/sessionAi";

let app: App | null = null;

beforeEach(() => {
  resetAllSessionAi();
  vi.clearAllMocks();
});

afterEach(() => {
  app?.unmount();
  app = null;
  document.body.innerHTML = "";
});

describe("AiPanel 会话隔离", () => {
  it("纯 AI 助手界面不包含 MCP 记录页签，切换 tabId 只展示该会话自己的消息与草稿", async () => {
    const tabA = getSessionAi("tab-a");
    tabA.messages.push({ id: "u1", role: "user", content: "A 会话专属提问" });
    tabA.input = "A 会话草稿";
    setSessionAiModel("tab-a", 1, "gpt-4o-mini");

    const tabB = getSessionAi("tab-b");
    tabB.messages.push({ id: "u2", role: "user", content: "B 会话专属提问" });
    tabB.input = "B 会话草稿";

    const currentTab = ref("tab-a");
    const host = document.createElement("div");
    document.body.appendChild(host);
    app = createApp({
      render: () =>
        h(AiPanel, {
          tabId: currentTab.value,
          activeConnType: "ssh",
          activeConnectionName: currentTab.value === "tab-a" ? "server-A" : "server-B",
          width: 380,
        }),
    });
    app.mount(host);
    await nextTick();
    await Promise.resolve();
    await nextTick();

    // 不再有 MCP 记录页签
    expect(host.textContent).not.toContain("MCP 记录");
    expect(host.textContent).toContain("A 会话专属提问");
    expect(host.textContent).not.toContain("B 会话专属提问");
    expect(host.textContent).toContain("gpt-4o-mini");

    // 切到会话 B：A 的消息与模型覆盖完全不可见，B 继承全局默认 gpt-4o
    currentTab.value = "tab-b";
    await nextTick();
    expect(host.textContent).toContain("B 会话专属提问");
    expect(host.textContent).not.toContain("A 会话专属提问");
    expect(host.textContent).toContain("gpt-4o");
    expect(host.textContent).not.toContain("gpt-4o-mini");
  });

  it("单会话所选供应商被禁用或删除后自动清除失效覆盖，界面与发送参数保持一致", async () => {
    // 99 号供应商不在 enabledModels 列表中（已禁用或已删除）
    setSessionAiModel("tab-stale", 99, "deleted-model");

    const host = document.createElement("div");
    document.body.appendChild(host);
    app = createApp({
      render: () =>
        h(AiPanel, {
          tabId: "tab-stale",
          activeConnType: "ssh",
          activeConnectionName: "server-A",
          width: 380,
        }),
    });
    app.mount(host);
    await nextTick();
    await Promise.resolve();
    await nextTick();

    expect(getSessionAi("tab-stale").supplierId).toBeNull();
    expect(getSessionAi("tab-stale").modelString).toBeNull();
    expect(host.textContent).toContain("gpt-4o");
  });

  it("脱敏提示与助手回复正文同时渲染", async () => {
    const tab = getSessionAi("tab-redacted");
    tab.messages.push(
      { id: "u1", role: "user", content: "解释这段日志" },
      { id: "a1", role: "assistant", content: "REDACTED-REPLY-BODY", streaming: false, redactedCount: 2 },
    );

    const host = document.createElement("div");
    document.body.appendChild(host);
    app = createApp({
      render: () =>
        h(AiPanel, {
          tabId: "tab-redacted",
          activeConnType: "ssh",
          activeConnectionName: "server-A",
          width: 380,
        }),
    });
    app.mount(host);
    await nextTick();
    await Promise.resolve();
    await nextTick();

    expect(host.textContent).toContain("REDACTED-REPLY-BODY");
    expect(host.textContent).toContain("已脱敏 2 处敏感信息");
  });
});
