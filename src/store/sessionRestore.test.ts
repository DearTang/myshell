// 会话恢复：标签壳的写入 / 读取 / 恢复，以及恢复开关。
// 只恢复标签壳（连接 id + 类型），不自动拨号 —— 启动时批量连 10 台机器
// 会在用户还没解锁完时堆出一串失败弹窗。
import { beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../api", () => ({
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

import { sessions } from "./sessions";
import { connectionsStore } from "./connections";
import {
  isRestoreEnabled,
  persistSessionTabs,
  restoreSessionTabs,
  setRestoreEnabled,
} from "./sessionRestore";
import type { ConnectionConfig } from "../api";

function cfg(over: Partial<ConnectionConfig> = {}): ConnectionConfig {
  return {
    id: "c1",
    name: "web",
    host: "10.0.0.1",
    port: 22,
    username: "root",
    auth_method: "password",
    created_at: "",
    ...over,
  };
}

beforeEach(() => {
  localStorage.clear();
  sessions.tabs = [];
  sessions.activeTabId = null;
  sessions.broadcastIds.clear();
  connectionsStore.connections = [];
});

describe("persistSessionTabs", () => {
  it("默认关闭：不写快照，也不恢复旧快照", () => {
    connectionsStore.connections = [cfg({ id: "c1" })];
    sessions.tabs = [
      { id: "t1", name: "x", type: "terminal", connType: "ssh", connectionId: "c1" },
    ];

    persistSessionTabs();
    expect(isRestoreEnabled()).toBe(false);
    expect(localStorage.getItem("myshell-session-tabs")).toBeNull();

    // 即使存在旧版本遗留快照，默认关闭时启动也不恢复
    localStorage.setItem(
      "myshell-session-tabs",
      JSON.stringify({ tabs: [{ connectionId: "c1", type: "terminal" }], activeIndex: 0 }),
    );
    sessions.tabs = [];
    expect(restoreSessionTabs()).toBe(0);
    expect(sessions.tabs).toHaveLength(0);
  });

  it("开启后把标签的连接 id 与类型写入快照", () => {
    setRestoreEnabled(true);
    sessions.tabs = [
      { id: "t1", name: "root@10.0.0.1", type: "terminal", connType: "ssh", connectionId: "c1" },
      { id: "t2", name: "root@10.0.0.2", type: "terminal", connType: "ssh", connectionId: "c2" },
    ];
    sessions.activeTabId = "t2";

    persistSessionTabs();

    const raw = JSON.parse(localStorage.getItem("myshell-session-tabs") ?? "{}") as {
      tabs: Array<{ connectionId: string; type: string }>;
      activeIndex: number;
    };
    expect(raw.tabs).toHaveLength(2);
    expect(raw.tabs[0].connectionId).toBe("c1");
    expect(raw.activeIndex).toBe(1);
  });

  it("内容没变时不重复写盘", () => {
    setRestoreEnabled(true);
    sessions.tabs = [
      { id: "t1", name: "a", type: "terminal", connType: "ssh", connectionId: "c1" },
    ];
    persistSessionTabs();
    const first = localStorage.getItem("myshell-session-tabs");
    persistSessionTabs();
    expect(localStorage.getItem("myshell-session-tabs")).toBe(first);
  });

  it("不把 MCP 打开的 AI 标签写进快照", () => {
    setRestoreEnabled(true);
    sessions.tabs = [
      { id: "t0", name: "root@10.0.0.1 · AI", type: "terminal", connType: "ssh", connectionId: "c1" },
      { id: "t1", name: "root@10.0.0.1", type: "terminal", connType: "ssh", connectionId: "c1", sidePanelOpen: true },
      {
        id: "t2",
        name: "自定义名",
        type: "terminal",
        connType: "ssh",
        connectionId: "c2",
        mcpOwner: { pid: 123, instanceId: "inst-1" },
      },
      {
        id: "t3",
        name: "后台会话",
        type: "mcp",
        connType: "ssh",
        connectionId: "c2",
      },
    ];
    sessions.activeTabId = "t1";

    persistSessionTabs();

    const raw = JSON.parse(localStorage.getItem("myshell-session-tabs") ?? "{}") as {
      tabs: Array<{ connectionId: string; name: string }>;
      activeIndex: number;
    };
    expect(raw.tabs).toHaveLength(1);
    expect(raw.tabs[0].name).toBe("root@10.0.0.1");
    expect("sidePanelOpen" in raw.tabs[0]).toBe(false);
    expect(raw.activeIndex).toBe(0);
  });

  it("关闭恢复开关时清掉已有快照且不再写入", () => {
    setRestoreEnabled(true);
    sessions.tabs = [
      { id: "t1", name: "x", type: "terminal", connType: "ssh", connectionId: "c1" },
    ];
    persistSessionTabs();
    expect(localStorage.getItem("myshell-session-tabs")).not.toBeNull();

    setRestoreEnabled(false);
    expect(localStorage.getItem("myshell-session-tabs")).toBeNull();

    persistSessionTabs();
    expect(localStorage.getItem("myshell-session-tabs")).toBeNull();
    expect(isRestoreEnabled()).toBe(false);
  });
});

describe("restoreSessionTabs", () => {
  beforeEach(() => {
    setRestoreEnabled(true);
  });

  it("恢复出的标签处于未连接状态，连接由用户点「重新连接」建立", () => {
    connectionsStore.connections = [cfg({ id: "c1" })];
    sessions.tabs = [
      { id: "t1", name: "root@10.0.0.1", type: "terminal", connType: "ssh", connectionId: "c1" },
    ];
    persistSessionTabs();
    sessions.tabs = [];

    const restored = restoreSessionTabs();

    expect(restored).toBe(1);
    expect(sessions.tabs[0]).toMatchObject({
      connectionId: "c1",
      status: "disconnected",
      type: "terminal",
    });
    expect(sessions.tabs[0].sessionId).toBeUndefined();
  });

  it("恢复时保留双击重命名的会话级标签名", () => {
    connectionsStore.connections = [cfg({ id: "c1" })];
    sessions.tabs = [
      { id: "t1", name: "我的生产机", type: "terminal", connType: "ssh", connectionId: "c1" },
    ];
    persistSessionTabs();
    sessions.tabs = [];

    restoreSessionTabs();

    expect(sessions.tabs[0].name).toBe("我的生产机");
  });

  it("旧快照里残留的 MCP 标签不恢复", () => {
    connectionsStore.connections = [cfg({ id: "c1" })];
    localStorage.setItem(
      "myshell-session-tabs",
      JSON.stringify({
        tabs: [{ connectionId: "c1", type: "terminal", name: "root@10.0.0.1 · AI" }],
        activeIndex: 0,
      }),
    );

    expect(restoreSessionTabs()).toBe(0);
    expect(sessions.tabs).toHaveLength(0);
  });

  it("连接已被删除时跳过该标签", () => {
    connectionsStore.connections = [];
    sessions.tabs = [
      { id: "t1", name: "x", type: "terminal", connType: "ssh", connectionId: "gone" },
    ];
    persistSessionTabs();
    sessions.tabs = [];

    expect(restoreSessionTabs()).toBe(0);
    expect(sessions.tabs).toHaveLength(0);
  });

  it("已有标签时不覆盖", () => {
    connectionsStore.connections = [cfg({ id: "c1" })];
    sessions.tabs = [
      { id: "t1", name: "x", type: "terminal", connType: "ssh", connectionId: "c1" },
    ];
    persistSessionTabs();
    sessions.tabs = [
      { id: "t9", name: "manual", type: "terminal", connType: "ssh", connectionId: "c1" },
    ];

    expect(restoreSessionTabs()).toBe(0);
    expect(sessions.tabs).toHaveLength(1);
    expect(sessions.tabs[0].id).toBe("t9");
  });
});
