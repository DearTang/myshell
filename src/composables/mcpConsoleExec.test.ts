// MCP 记录面板控制台执行器：必须与 AI 独占标签（`· AI`）隔离，不能把用户
// 手打的命令注入到没有 mcpOwner 的旧版 AI 标签里。
import { beforeEach, describe, expect, it, vi } from "vitest";

const { mockSshSend, mockOnSshOutput, mockConnect } = vi.hoisted(() => ({
  mockSshSend: vi.fn(),
  mockOnSshOutput: vi.fn(),
  mockConnect: vi.fn(),
}));

vi.mock("../api", () => ({
  sshSend: mockSshSend,
  onSshOutput: mockOnSshOutput,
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

import type * as SessionsModule from "../store/sessions";

vi.mock("../store/sessions", async (importOriginal) => {
  const actual = await importOriginal<typeof SessionsModule>();
  return { ...actual, connect: mockConnect };
});

import { sessions } from "../store/sessions";
import { connectionsStore } from "../store/connections";
import { runConsoleCommand } from "./mcpConsoleExec";

beforeEach(() => {
  sessions.tabs = [];
  sessions.activeTabId = null;
  connectionsStore.connections = [];
  mockSshSend.mockReset();
  mockOnSshOutput.mockReset();
  mockConnect.mockReset();
});

describe("runConsoleCommand", () => {
  it("跳过名称以 · AI 结尾的旧版 MCP 标签，不向其注入用户命令", async () => {
    sessions.tabs = [
      {
        id: "t-ai",
        name: "argus@192.168.3.30 · AI",
        type: "terminal",
        connType: "ssh",
        connectionId: "c1",
        sessionId: "sid-ai",
        status: "connected",
      },
    ];
    // 不放连接配置：若误复用 AI 标签会走 sshSend；正确跳过则新建终端时报「连接不存在」。
    const res = await runConsoleCommand("c1", "echo hi");
    expect(res.ok).toBe(false);
    expect(res.error).toContain("连接不存在");
    expect(mockSshSend).not.toHaveBeenCalled();
  });
});
