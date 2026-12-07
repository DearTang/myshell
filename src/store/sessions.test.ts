// 会话状态机测试：标签生命周期、重连不变量（tab.id 稳定 / sessionId 轮换）、
// 广播目标筛选与活动页回退。后端 IPC 全部 mock，不建真实连接。
import { beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../api", () => ({
  sshConnect: vi.fn(),
  sshDisconnect: vi.fn(),
  localConnect: vi.fn(),
  localDisconnect: vi.fn(),
  ftpConnect: vi.fn(),
  ftpDisconnect: vi.fn(),
  resetKnownHost: vi.fn(),
  getConnections: vi.fn(),
  listFolders: vi.fn(),
}));

import {
  closeDisconnected,
  closeTab,
  connect,
  exitAllBroadcast,
  getBroadcastTargets,
  reconnectOne,
  sessions,
  setActiveTab,
  toggleBroadcast,
} from "./sessions";
import { connectionsStore } from "./connections";
import { sshConnect, sshDisconnect, type ConnectionConfig } from "../api";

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
  vi.clearAllMocks();
  sessions.tabs = [];
  sessions.activeTabId = null;
  sessions.broadcastIds.clear();
  sessions.taskBadges = {};
  connectionsStore.connections = [];
  vi.mocked(sshDisconnect).mockResolvedValue(undefined);
});

describe("connect", () => {
  it("打开标签并记录 sessionId，同时设为活动页", async () => {
    vi.mocked(sshConnect).mockResolvedValue("sess-1");
    await connect(cfg());

    expect(sessions.tabs).toHaveLength(1);
    expect(sessions.tabs[0]).toMatchObject({
      status: "connected",
      sessionId: "sess-1",
      connectionId: "c1",
      type: "terminal",
    });
    expect(sessions.activeTabId).toBe(sessions.tabs[0].id);
  });

  it("失败进入 error，主机密钥变更时带上可自助恢复标记", async () => {
    vi.mocked(sshConnect).mockRejectedValue(new Error("主机密钥已变更：old → new"));
    await connect(cfg());

    const tab = sessions.tabs[0];
    expect(tab.status).toBe("error");
    expect(tab.hostKeyMismatch).toBe(true);
    expect(tab.errorMessage).toContain("主机密钥已变更");
    expect(tab.sessionId).toBeUndefined();
  });
});

describe("reconnectOne", () => {
  it("保留 tab.id，换新 sessionId，并优先使用连接列表里的最新配置", async () => {
    vi.mocked(sshConnect).mockResolvedValueOnce("sess-old").mockResolvedValueOnce("sess-new");
    await connect(cfg());
    const tabId = sessions.tabs[0].id;

    connectionsStore.connections = [cfg({ host: "10.0.0.2" })];
    const ok = await reconnectOne(tabId);

    expect(ok).toBe(true);
    expect(sessions.tabs[0].id).toBe(tabId);
    expect(sessions.tabs[0].sessionId).toBe("sess-new");
    expect(sshDisconnect).toHaveBeenCalledWith("sess-old");
    expect(sshConnect).toHaveBeenLastCalledWith(expect.objectContaining({ host: "10.0.0.2" }));
  });

  it("重连失败保留 tab 并回到 error", async () => {
    vi.mocked(sshConnect).mockResolvedValueOnce("sess-old").mockRejectedValueOnce(new Error("timeout"));
    await connect(cfg());
    const tabId = sessions.tabs[0].id;

    const ok = await reconnectOne(tabId);

    expect(ok).toBe(false);
    expect(sessions.tabs[0].id).toBe(tabId);
    expect(sessions.tabs[0].status).toBe("error");
    expect(sessions.tabs[0].errorMessage).toContain("timeout");
  });
});

describe("closeTab", () => {
  it("移除标签、断开连接，并把活动页回退到最后一个", async () => {
    vi.mocked(sshConnect).mockResolvedValueOnce("s1").mockResolvedValueOnce("s2");
    await connect(cfg({ id: "a", name: "a" }));
    await connect(cfg({ id: "b", name: "b" }));
    const [first, second] = sessions.tabs;
    setActiveTab(second.id);

    await closeTab(second.id);

    expect(sessions.tabs.map((t) => t.id)).toEqual([first.id]);
    expect(sessions.activeTabId).toBe(first.id);
    expect(sshDisconnect).toHaveBeenCalledWith("s2");
  });

  it("关闭最后一个标签后 activeTabId 归空", async () => {
    vi.mocked(sshConnect).mockResolvedValue("s1");
    await connect(cfg());
    const id = sessions.tabs[0].id;

    await closeTab(id);

    expect(sessions.tabs).toHaveLength(0);
    expect(sessions.activeTabId).toBeNull();
  });
});

describe("广播组", () => {
  it("只把已连接的 SSH 终端列进广播目标", async () => {
    vi.mocked(sshConnect).mockResolvedValueOnce("s1").mockResolvedValueOnce("s2");
    await connect(cfg({ id: "a" }));
    await connect(cfg({ id: "b" }));

    toggleBroadcast(sessions.tabs[0].id);
    toggleBroadcast(sessions.tabs[1].id);

    expect(new Set(getBroadcastTargets(sessions.tabs[0]))).toEqual(new Set(["s1", "s2"]));
  });

  it("掉线成员不在广播目标里", async () => {
    vi.mocked(sshConnect).mockResolvedValueOnce("s1").mockResolvedValueOnce("s2");
    await connect(cfg({ id: "a" }));
    await connect(cfg({ id: "b" }));
    toggleBroadcast(sessions.tabs[0].id);
    toggleBroadcast(sessions.tabs[1].id);

    sessions.tabs[1] = { ...sessions.tabs[1], status: "disconnected" };

    expect(getBroadcastTargets(sessions.tabs[0])).toEqual(["s1"]);
  });

  it("exitAllBroadcast 清空成员资格", async () => {
    vi.mocked(sshConnect).mockResolvedValue("s1");
    await connect(cfg());
    toggleBroadcast(sessions.tabs[0].id);
    expect(sessions.broadcastIds.size).toBe(1);

    exitAllBroadcast();

    expect(sessions.broadcastIds.size).toBe(0);
    expect(getBroadcastTargets(sessions.tabs[0])).toEqual([]);
  });
});

describe("closeDisconnected", () => {
  it("只关闭 error / disconnected 的标签", async () => {
    vi.mocked(sshConnect)
      .mockResolvedValueOnce("s1")
      .mockRejectedValueOnce(new Error("boom"))
      .mockResolvedValueOnce("s3");
    await connect(cfg({ id: "a" }));
    await connect(cfg({ id: "b" }));
    await connect(cfg({ id: "c" }));

    await closeDisconnected();

    expect(sessions.tabs.map((t) => t.connectionId)).toEqual(["a", "c"]);
  });
});
