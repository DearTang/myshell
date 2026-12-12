// MCP 桥接纯函数回归测试：严格按 MCP 客户端实例隔离终端回显目标，
// 避免多客户端操作同一台服务器时劫持并篡改其他实例的专属终端标签。
import { describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn() }));
vi.mock("../api", () => ({
  checkCommandConfirmation: vi.fn(),
  checkCommandDangerReasons: vi.fn(),
  addCommandHistory: vi.fn(),
  auditRecordCommand: vi.fn(),
  focusMainWindow: vi.fn(),
  mcpConfirmResult: vi.fn(),
  mcpExecResult: vi.fn(),
  mcpCheckSessionAllowed: vi.fn(),
  mcpSetSessionAllowed: vi.fn(),
  mcpTaskUpdate: vi.fn(),
  onSshOutput: vi.fn(),
  readFileBase64: vi.fn(),
  saveScreenshot: vi.fn(),
  showInFolder: vi.fn(),
  sshSend: vi.fn(),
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
  aiChat: vi.fn(),
  aiInspectHealthSsh: vi.fn(),
  aiInspectHealthLocal: vi.fn(),
  onAiToken: vi.fn(),
  onAiDone: vi.fn(),
  onAiError: vi.fn(),
}));

import { selectMcpTerminalTab } from "./useMcpBridge";
import type { Tab } from "../api";

function terminalTab(over: Partial<Tab> & { id: string }): Tab {
  return {
    name: "prod · AI",
    type: "terminal",
    connType: "ssh",
    connectionId: "c1",
    sessionId: "sess-1",
    status: "connected",
    ...over,
  };
}

describe("selectMcpTerminalTab 实例隔离回归", () => {
  it("同连接已有实例 A 的已连接终端标签时，实例 B 的后台调用绝不命中也不劫持 A 的标签", () => {
    const tabA = terminalTab({
      id: "tab-a",
      mcpOwner: { pid: 101, instanceId: "inst-a" },
    });
    const manualTab = terminalTab({
      id: "tab-user",
      name: "prod",
      sessionId: "sess-user",
    });

    // 实例 A 命中自己
    expect(selectMcpTerminalTab([manualTab, tabA], "c1", 101, "inst-a")?.id).toBe("tab-a");
    // 实例 B 绝不能命中实例 A 或用户手工标签
    expect(selectMcpTerminalTab([manualTab, tabA], "c1", 202, "inst-b")).toBeUndefined();
    expect(tabA.mcpOwner).toEqual({ pid: 101, instanceId: "inst-a" });
  });

  it("仅当存在唯一无 owner 的历史孤儿 AI 终端标签时允许回退匹配", () => {
    const orphan = terminalTab({ id: "tab-orphan" });
    expect(selectMcpTerminalTab([orphan], "c1", 202, "inst-b")?.id).toBe("tab-orphan");
  });
});
