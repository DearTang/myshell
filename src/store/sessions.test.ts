// 会话状态机测试：标签生命周期、重连不变量（tab.id 稳定 / sessionId 轮换）、
// 广播目标筛选与活动页回退。后端 IPC 全部 mock，不建真实连接。
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { Terminal } from "@xterm/xterm";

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
  captureAllScrollback,
  closeDisconnected,
  closePane,
  closeTab,
  connect,
  exitAllBroadcast,
  getBroadcastTargets,
  markSplitDisconnected,
  moveTab,
  reconnectOne,
  reconnectSplit,
  registerTerminal,
  renameTab,
  sessions,
  setActivePane,
  setActiveTab,
  setSplitRatio,
  splitTab,
  toggleBroadcast,
  unregisterTerminal,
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

/** captureAllScrollback / reconnectSplit 只读这些 buffer 接口。 */
function fakeTerm(text: string): Terminal {
  return {
    buffer: {
      active: {
        length: 1,
        getLine: () => ({ translateToString: () => text }),
      },
    },
  } as unknown as Terminal;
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

describe("moveTab", () => {
  it("按目标下标重排，越界夹到两端，未知 id 不动", () => {
    sessions.tabs = [
      { id: "a", name: "a", type: "terminal" },
      { id: "b", name: "b", type: "terminal" },
      { id: "c", name: "c", type: "terminal" },
    ];

    moveTab("a", 2);
    expect(sessions.tabs.map((t) => t.id)).toEqual(["b", "c", "a"]);

    moveTab("a", -5);
    expect(sessions.tabs.map((t) => t.id)).toEqual(["a", "b", "c"]);

    moveTab("c", 99);
    expect(sessions.tabs.map((t) => t.id)).toEqual(["a", "b", "c"]);

    moveTab("missing", 0);
    expect(sessions.tabs.map((t) => t.id)).toEqual(["a", "b", "c"]);
  });
});

describe("renameTab", () => {
  it("重命名标签；空白名回退连接名；未知 id 不动", () => {
    sessions.tabs = [
      {
        id: "a",
        name: "root@10.0.0.1",
        type: "terminal",
        connType: "ssh",
        connectionId: "c1",
        config: cfg({ name: "生产机" }),
      },
    ];

    renameTab("a", "  新名字  ");
    expect(sessions.tabs[0].name).toBe("新名字");

    renameTab("a", "   ");
    expect(sessions.tabs[0].name).toBe("生产机");

    renameTab("missing", "x");
    expect(sessions.tabs[0].name).toBe("生产机");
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

describe("终端分屏", () => {
  it("拆出第二个 pane：独立会话、方向与活动 pane 落到 tab 上", async () => {
    vi.mocked(sshConnect).mockResolvedValueOnce("s-main").mockResolvedValueOnce("s-split");
    await connect(cfg());
    const tabId = sessions.tabs[0].id;

    await splitTab(tabId, "row");

    const tab = sessions.tabs[0];
    expect(tab.split).toMatchObject({
      sessionId: "s-split",
      connectionId: "c1",
      connType: "ssh",
      status: "connected",
    });
    expect(tab.splitLayout).toBe("row");
    expect(tab.activePane).toBe("split");
    // 主 pane 的 session 不变，两个 pane 各自独立。
    expect(tab.sessionId).toBe("s-main");
  });

  it("分屏连接失败只标记 split，不把主 pane 拖进 error", async () => {
    vi.mocked(sshConnect)
      .mockResolvedValueOnce("s-main")
      .mockRejectedValueOnce(new Error("denied"));
    await connect(cfg());
    const tabId = sessions.tabs[0].id;

    await splitTab(tabId, "column");

    const tab = sessions.tabs[0];
    expect(tab.status).toBe("connected");
    expect(tab.split?.status).toBe("error");
    expect(tab.split?.errorMessage).toContain("denied");
  });

  it("非 SSH、已分屏或未知标签时忽略分屏请求", async () => {
    vi.mocked(sshConnect).mockResolvedValue("s1");
    await connect(cfg({ conn_type: "local" }));
    const localId = sessions.tabs[0].id;

    await splitTab(localId, "row");
    expect(sessions.tabs[0].split).toBeUndefined();

    sessions.tabs = [{ id: "x", name: "x", type: "terminal", connType: "ssh", status: "connected" }];
    await splitTab("x", "row");
    expect(sessions.tabs[0].split).toBeUndefined();

    await splitTab("missing", "row");
    expect(sshConnect).not.toHaveBeenCalled();
  });

  it("收起分屏断开 split 会话并回落主 pane", async () => {
    vi.mocked(sshConnect).mockResolvedValueOnce("s-main").mockResolvedValueOnce("s-split");
    await connect(cfg());
    const tabId = sessions.tabs[0].id;
    await splitTab(tabId, "row");

    await closePane(tabId);

    expect(sessions.tabs[0].split).toBeUndefined();
    expect(sessions.tabs[0].activePane).toBe("main");
    expect(sshDisconnect).toHaveBeenCalledWith("s-split");
  });

  it("关闭标签时同时断开两个 pane 的会话", async () => {
    vi.mocked(sshConnect).mockResolvedValueOnce("s-main").mockResolvedValueOnce("s-split");
    await connect(cfg());
    const tabId = sessions.tabs[0].id;
    await splitTab(tabId, "row");

    await closeTab(tabId);

    expect(sshDisconnect).toHaveBeenCalledWith("s-split");
    expect(sshDisconnect).toHaveBeenCalledWith("s-main");
  });

  it("切换活动 pane、占比夹到 0.2–0.8，掉线只标记 split", async () => {
    vi.mocked(sshConnect).mockResolvedValueOnce("s-main").mockResolvedValueOnce("s-split");
    await connect(cfg());
    const tabId = sessions.tabs[0].id;
    await splitTab(tabId, "row");

    setActivePane(tabId, "main");
    expect(sessions.tabs[0].activePane).toBe("main");

    setSplitRatio(tabId, 0.05);
    expect(sessions.tabs[0].splitRatio).toBe(0.2);
    setSplitRatio(tabId, 0.95);
    expect(sessions.tabs[0].splitRatio).toBe(0.8);

    markSplitDisconnected(tabId);
    expect(sessions.tabs[0].status).toBe("connected");
    expect(sessions.tabs[0].split?.status).toBe("disconnected");
  });

  it("分屏重连断开旧会话并换新 sessionId", async () => {
    vi.mocked(sshConnect)
      .mockResolvedValueOnce("s-main")
      .mockResolvedValueOnce("s-split")
      .mockResolvedValueOnce("s-split-new");
    await connect(cfg());
    const tabId = sessions.tabs[0].id;
    await splitTab(tabId, "row");

    await reconnectSplit(tabId);

    expect(sshDisconnect).toHaveBeenCalledWith("s-split");
    expect(sessions.tabs[0].split?.sessionId).toBe("s-split-new");
    expect(sessions.tabs[0].sessionId).toBe("s-main");
    unregisterTerminal("s-split-new");
  });

  it("布局切换前为两个 pane 各存一份 scrollback", async () => {
    vi.mocked(sshConnect).mockResolvedValueOnce("s-main").mockResolvedValueOnce("s-split");
    await connect(cfg());
    const tabId = sessions.tabs[0].id;
    await splitTab(tabId, "row");

    registerTerminal("s-main", fakeTerm("main-history"));
    registerTerminal("s-split", fakeTerm("split-history"));

    captureAllScrollback();

    expect(sessions.tabs[0].reconnectSnapshot).toContain("main-history");
    expect(sessions.tabs[0].split?.reconnectSnapshot).toContain("split-history");
    unregisterTerminal("s-main");
    unregisterTerminal("s-split");
  });

  it("分屏重连前抓旧缓冲，新面板挂载后能消费", async () => {
    vi.mocked(sshConnect)
      .mockResolvedValueOnce("s-main")
      .mockResolvedValueOnce("s-split")
      .mockResolvedValueOnce("s-split-new");
    await connect(cfg());
    const tabId = sessions.tabs[0].id;
    await splitTab(tabId, "row");

    registerTerminal("s-split", fakeTerm("old-split-output"));

    await reconnectSplit(tabId);

    expect(sessions.tabs[0].split?.reconnectSnapshot).toContain("old-split-output");
    expect(sessions.tabs[0].split?.sessionId).toBe("s-split-new");
    unregisterTerminal("s-split-new");
  });
});
