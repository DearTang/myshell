// MCP 活动记录：running→完成必须合并成一条（否则面板每次调用留两行），
// 同一连接必须是一条时间线（按进程分段会把一次任务拆散），运行中置顶。
import { describe, expect, it } from "vitest";

import {
  MCP_ACTIVITY_LIMIT,
  channelLabel,
  clientProcessLabel,
  matchesMcpSession,
  sortMcpActivity,
  upsertMcpActivity,
  type McpActivityEntry,
} from "./mcpActivity";

function entry(patch: Partial<McpActivityEntry> & { operationId: string }): McpActivityEntry {
  return {
    connectionId: "c1",
    connectionName: "prod",
    tool: "ssh_exec",
    channel: "gui",
    status: "running",
    clientPid: 100,
    updatedAt: 1,
    ...patch,
  };
}

describe("upsertMcpActivity", () => {
  it("同一 operationId 的运行中记录被完成事件原地合并", () => {
    const running = entry({
      operationId: "op-1",
      detail: "command=docker ps",
      startedAt: 1000,
      updatedAt: 1,
    });
    const done = entry({
      operationId: "op-1",
      status: "succeeded",
      channel: "pipe",
      result: "container-a",
      exitCode: 0,
      durationMs: 1200,
      updatedAt: 2,
    });
    const log = upsertMcpActivity(upsertMcpActivity([], running), done);
    expect(log).toHaveLength(1);
    expect(log[0].status).toBe("succeeded");
    expect(log[0].channel).toBe("pipe");
    // 完成事件没带的字段不能把先到的输入摘要/开始时间抹掉。
    expect(log[0].detail).toBe("command=docker ps");
    expect(log[0].startedAt).toBe(1000);
    expect(log[0].result).toBe("container-a");
  });

  it("新调用排在最前，超过上限时裁掉最旧的", () => {
    let log: McpActivityEntry[] = [];
    for (let i = 0; i < MCP_ACTIVITY_LIMIT + 5; i += 1) {
      log = upsertMcpActivity(log, entry({ operationId: `op-${i}`, updatedAt: i }));
    }
    expect(log).toHaveLength(MCP_ACTIVITY_LIMIT);
    expect(log[0].operationId).toBe(`op-${MCP_ACTIVITY_LIMIT + 4}`);
    expect(log.some((item) => item.operationId === "op-4")).toBe(false);
  });
});

describe("sortMcpActivity", () => {
  it("同一连接一条时间线：运行中置顶，其余按更新时间降序", () => {
    const log = [
      entry({ operationId: "a", clientPid: 11, status: "succeeded", updatedAt: 10 }),
      entry({ operationId: "b", clientPid: 22, status: "running", updatedAt: 5 }),
      entry({ operationId: "c", clientPid: 11, status: "succeeded", updatedAt: 20 }),
    ];
    expect(sortMcpActivity(log).map((e) => e.operationId)).toEqual(["b", "c", "a"]);
    expect(clientProcessLabel(22)).toBe("MCP 会话 #22");
  });
});

describe("channel labels", () => {
  it("后台通道必须明说用户看不到", () => {
    expect(channelLabel("gui")).toBe("终端可见");
    expect(channelLabel("pipe")).toBe("后台执行");
    expect(channelLabel("headless_fallback")).toBe("降级后台");
    expect(channelLabel("background")).toBe("后台执行");
    expect(channelLabel("foreground")).toBe("前台展示");
  });
});

describe("matchesMcpSession", () => {
  it("同一连接下按 clientInstanceId 严格区分不同 MCP 客户端会话", () => {
    const a = entry({ operationId: "a", connectionId: "c1", clientPid: 11, clientInstanceId: "inst-a" });
    const b = entry({ operationId: "b", connectionId: "c1", clientPid: 22, clientInstanceId: "inst-b" });
    const otherConn = entry({ operationId: "c", connectionId: "c2", clientPid: 11, clientInstanceId: "inst-a" });

    expect(matchesMcpSession(a, { connectionId: "c1", clientInstanceId: "inst-a", clientPid: 11 })).toBe(true);
    expect(matchesMcpSession(b, { connectionId: "c1", clientInstanceId: "inst-a", clientPid: 11 })).toBe(false);
    expect(matchesMcpSession(otherConn, { connectionId: "c1", clientInstanceId: "inst-a", clientPid: 11 })).toBe(false);
  });

  it("旧版条目缺少 clientInstanceId 时按 clientPid 兜底，孤儿标签回退同连接", () => {
    const legacyPid = entry({ operationId: "p", connectionId: "c1", clientPid: 33 });
    expect(matchesMcpSession(legacyPid, { connectionId: "c1", clientInstanceId: "inst-x", clientPid: 33 })).toBe(true);
    expect(matchesMcpSession(legacyPid, { connectionId: "c1", clientInstanceId: "inst-x", clientPid: 44 })).toBe(false);
    expect(matchesMcpSession(legacyPid, { connectionId: "c1" })).toBe(true);
  });
});
