// 顶栏与会话隔离的 DOM 行为测试：
// - 欢迎页（无会话）与多窗口网格模式下，右侧副屏按钮禁用；
// - 普通会话切换时各自维护 sidePanelOpen 与激活态，不串台；
// - MCP 专属会话按钮切换为 MCP 记录语义，标签页角标只亮在匹配的 MCP 专属标签上。
import { createApp, nextTick, type App } from "vue";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({
    isMaximized: () => Promise.resolve(false),
    onResized: () => Promise.resolve(() => {}),
    minimize: () => Promise.resolve(),
    toggleMaximize: () => Promise.resolve(),
    close: () => Promise.resolve(),
  }),
}));

vi.mock("@/api", () => ({
  sshConnect: vi.fn(),
  sshDisconnect: vi.fn(),
  localConnect: vi.fn(),
  localDisconnect: vi.fn(),
  ftpConnect: vi.fn(),
  ftpDisconnect: vi.fn(),
  telnetConnect: vi.fn(),
  telnetDisconnect: vi.fn(),
  serialConnect: vi.fn(),
  serialDisconnect: vi.fn(),
  resetKnownHost: vi.fn(),
  getConnections: vi.fn(),
  listFolders: vi.fn(),
  aiChat: vi.fn(() => Promise.resolve()),
  aiInspectHealthSsh: vi.fn(() => Promise.resolve()),
  aiInspectHealthLocal: vi.fn(() => Promise.resolve()),
  onAiToken: vi.fn(() => Promise.resolve(() => {})),
  onAiDone: vi.fn(() => Promise.resolve(() => {})),
  onAiError: vi.fn(() => Promise.resolve(() => {})),
}));

import AppTopBar from "./AppTopBar.vue";
import { i18n } from "@/i18n";
import { mcpTaskBadgeKey, sessions, setActiveTab } from "@/store/sessions";
import { ui } from "@/store/ui";

// jsdom 无原生 ResizeObserver，补最小空实现供标签条溢出监听使用。
class FakeResizeObserver {
  observe(): void {}
  disconnect(): void {}
}

let app: App | null = null;

beforeEach(() => {
  vi.stubGlobal("ResizeObserver", FakeResizeObserver);
  sessions.tabs = [];
  sessions.activeTabId = null;
  sessions.broadcastIds.clear();
  sessions.taskBadges = {};
  ui.multiWindowMode = false;
  ui.mcpActivityLog = [];
});

afterEach(() => {
  app?.unmount();
  app = null;
  document.body.innerHTML = "";
  vi.unstubAllGlobals();
});

function mountTopBar(): HTMLElement {
  const host = document.createElement("div");
  document.body.appendChild(host);
  app = createApp(AppTopBar, { monitorOpen: false });
  app.use(i18n);
  app.mount(host);
  return host;
}

describe("AppTopBar 会话级 AI/MCP 入口与角标隔离", () => {
  it("无会话（欢迎页）与多窗口模式下禁用副屏按钮；普通会话与 MCP 会话各自独立切换", async () => {
    const host = mountTopBar();
    await nextTick();

    const findSideBtn = () =>
      host.querySelector<HTMLButtonElement>(
        'button[aria-label*="AI 助手"], button[aria-label*="MCP 记录"]',
      );

    // 欢迎页：禁用
    expect(findSideBtn()?.disabled).toBe(true);

    // 挂入三个标签：普通会话 A、普通会话 B、MCP 专属会话 M1（同连 c1）
    sessions.tabs = [
      { id: "a", name: "prod", type: "terminal", connType: "ssh", connectionId: "c1", status: "connected" },
      { id: "b", name: "staging", type: "terminal", connType: "ssh", connectionId: "c2", status: "connected" },
      {
        id: "m1",
        name: "prod · AI",
        type: "mcp",
        connType: "ssh",
        connectionId: "c1",
        status: "connected",
        mcpOwner: { pid: 101, instanceId: "inst-1" },
        sidePanelOpen: true,
      },
    ];
    setActiveTab("a");
    await nextTick();

    // 在 A 会话点击打开 AI 助手
    const btnA = findSideBtn();
    expect(btnA?.disabled).toBe(false);
    expect(btnA?.getAttribute("aria-label")).toContain("AI 助手");
    expect(btnA?.getAttribute("aria-pressed")).toBe("false");
    btnA?.click();
    await nextTick();
    expect(sessions.tabs[0].sidePanelOpen).toBe(true);
    expect(findSideBtn()?.getAttribute("aria-pressed")).toBe("true");

    // 切到 B 会话：B 未打开，按钮回落为未按下，不继承 A 的状态
    setActiveTab("b");
    await nextTick();
    expect(sessions.tabs[1].sidePanelOpen).toBeFalsy();
    expect(findSideBtn()?.getAttribute("aria-pressed")).toBe("false");

    // 切到 MCP 会话 m1：按钮文案切为 MCP 记录且处于展开态
    setActiveTab("m1");
    await nextTick();
    expect(findSideBtn()?.getAttribute("aria-label")).toContain("MCP 记录");
    expect(findSideBtn()?.getAttribute("aria-pressed")).toBe("true");

    // 多窗口模式：强制禁用
    ui.multiWindowMode = true;
    await nextTick();
    expect(findSideBtn()?.disabled).toBe(true);
  });

  it("MCP 运行中与后台任务角标仅出现在匹配的 MCP 专属标签，不污染同连接的普通标签", async () => {
    sessions.tabs = [
      { id: "u1", name: "prod", type: "terminal", connType: "ssh", connectionId: "c1", status: "connected" },
      {
        id: "m1",
        name: "prod · AI",
        type: "mcp",
        connType: "ssh",
        connectionId: "c1",
        status: "connected",
        mcpOwner: { pid: 101, instanceId: "inst-1" },
      },
      {
        id: "m2",
        name: "prod · AI",
        type: "mcp",
        connType: "ssh",
        connectionId: "c1",
        status: "connected",
        mcpOwner: { pid: 202, instanceId: "inst-2" },
      },
    ];
    sessions.activeTabId = "u1";
    sessions.taskBadges[mcpTaskBadgeKey("c1", "inst-1", 101)] = "执行中";
    ui.mcpActivityLog = [
      {
        operationId: "op-1",
        connectionId: "c1",
        connectionName: "prod",
        tool: "ssh_exec",
        channel: "pipe",
        status: "running",
        clientPid: 101,
        clientInstanceId: "inst-1",
        updatedAt: Date.now(),
      },
    ];

    const host = mountTopBar();
    await nextTick();

    const items = Array.from(host.querySelectorAll<HTMLElement>(".tab-item"));
    expect(items).toHaveLength(3);
    // 普通手工标签无任何 MCP 角标
    expect(items[0].querySelectorAll(".tab-task-badge")).toHaveLength(0);
    // MCP 实例 1 展示自己的任务角标与操作中角标
    expect(items[1].textContent).toContain("执行中");
    expect(items[1].textContent).toContain("AI 后台操作中");
    // 同连接的 MCP 实例 2 不被实例 1 污染
    expect(items[2].querySelectorAll(".tab-task-badge")).toHaveLength(0);
  });
});
