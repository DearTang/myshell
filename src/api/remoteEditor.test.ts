import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { loadRemoteText, saveRemoteText, type RemoteEditorTarget } from "./remoteEditor";

const { invokeMock, listenMock, unlistenMock } = vi.hoisted(() => ({
  invokeMock: vi.fn(),
  listenMock: vi.fn(),
  unlistenMock: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke: invokeMock }));
vi.mock("@tauri-apps/api/event", () => ({ listen: listenMock }));

const target: RemoteEditorTarget = { sessionId: "session-1", source: "ssh", path: "/etc/app.conf" };
const workspace = "C:\\Temp\\transfer-myshell-test";
const localPath = `${workspace}\\app.conf`;
let doneHandler: ((event: { payload: { requestId: string; errors: string[] } }) => void) | undefined;

function commandCalls(command: string): unknown[][] {
  return invokeMock.mock.calls.filter(([name]) => name === command);
}

beforeEach(() => {
  invokeMock.mockReset();
  listenMock.mockReset();
  unlistenMock.mockReset();
  doneHandler = undefined;
  invokeMock.mockImplementation(async (command: string) => {
    if (command === "create_transfer_workspace") return workspace;
  });
  listenMock.mockImplementation(async (_event: string, handler: typeof doneHandler) => {
    doneHandler = handler;
    return unlistenMock;
  });
  vi.stubGlobal("crypto", { randomUUID: () => "request-1" });
});

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("remoteEditor", () => {
  it.each(["ssh", "ftp"] as const)("%s 读取先下载再读取，并在完成后清理工作目录", async (source) => {
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "create_transfer_workspace") return workspace;
      if (command === "sftp_download") doneHandler?.({ payload: { requestId: "request-1", errors: [] } });
      if (command === "read_transfer_text") return "file text";
    });

    await expect(loadRemoteText({ ...target, source })).resolves.toBe("file text");

    expect(commandCalls("sftp_download")).toEqual([[
      "sftp_download",
      { sessionId: "session-1", remotePaths: ["/etc/app.conf"], localDestDir: workspace, requestId: "request-1", concurrency: 1 },
    ]]);
    expect(commandCalls("read_transfer_text")).toEqual([["read_transfer_text", { path: localPath }]]);
    expect(commandCalls("cleanup_transfer_workspace")).toEqual([["cleanup_transfer_workspace", { path: workspace }]]);
    expect(invokeMock.mock.calls.map(([name]) => name)).toEqual([
      "create_transfer_workspace", "sftp_download", "read_transfer_text", "cleanup_transfer_workspace",
    ]);
    expect(unlistenMock).toHaveBeenCalledOnce();
  });

  it.each(["ssh", "ftp"] as const)("%s 保存先写临时文件再上传，成功后清理", async (source) => {
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "create_transfer_workspace") return workspace;
      if (command === "sftp_upload") doneHandler?.({ payload: { requestId: "request-1", errors: [] } });
    });

    await saveRemoteText({ ...target, source }, "new text");

    expect(commandCalls("write_transfer_text")).toEqual([["write_transfer_text", { path: localPath, content: "new text" }]]);
    expect(commandCalls("sftp_upload")).toEqual([[
      "sftp_upload",
      { sessionId: "session-1", localPaths: [localPath], remoteDestDir: "/etc", requestId: "request-1" },
    ]]);
    expect(invokeMock.mock.calls.map(([name]) => name)).toEqual([
      "create_transfer_workspace", "write_transfer_text", "sftp_upload", "cleanup_transfer_workspace",
    ]);
  });

  it("上传传输错误时拒绝并清理，不误报成功", async () => {
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "create_transfer_workspace") return workspace;
      if (command === "sftp_upload") doneHandler?.({ payload: { requestId: "request-1", errors: ["permission denied"] } });
    });

    await expect(saveRemoteText(target, "new text")).rejects.toThrow("permission denied");
    expect(commandCalls("cleanup_transfer_workspace")).toEqual([["cleanup_transfer_workspace", { path: workspace }]]);
  });

  it("下载致命错误时清理，且不读取文件", async () => {
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "create_transfer_workspace") return workspace;
      if (command === "sftp_download") throw new Error("session closed");
    });

    await expect(loadRemoteText(target)).rejects.toThrow("session closed");
    expect(commandCalls("read_transfer_text")).toEqual([]);
    expect(commandCalls("cleanup_transfer_workspace")).toEqual([["cleanup_transfer_workspace", { path: workspace }]]);
  });

  it("读取失败仍清理工作目录", async () => {
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "create_transfer_workspace") return workspace;
      if (command === "sftp_download") doneHandler?.({ payload: { requestId: "request-1", errors: [] } });
      if (command === "read_transfer_text") throw new Error("文件编码无效");
    });

    await expect(loadRemoteText(target)).rejects.toThrow("文件编码无效");
    expect(commandCalls("cleanup_transfer_workspace")).toEqual([["cleanup_transfer_workspace", { path: workspace }]]);
  });

  it("保存内容超过 2 MiB 时不创建工作目录或上传", async () => {
    await expect(saveRemoteText(target, "汉".repeat(700_000))).rejects.toThrow("2097152 字节上限");
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it("无效路径在创建临时工作目录前失败", async () => {
    await expect(loadRemoteText({ ...target, path: "" })).rejects.toThrow("文件路径无效");
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it("临时文件写入失败不上传并清理", async () => {
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "create_transfer_workspace") return workspace;
      if (command === "write_transfer_text") throw new Error("磁盘已满");
    });

    await expect(saveRemoteText(target, "text")).rejects.toThrow("磁盘已满");
    expect(commandCalls("sftp_upload")).toEqual([]);
    expect(commandCalls("cleanup_transfer_workspace")).toEqual([["cleanup_transfer_workspace", { path: workspace }]]);
  });
});
