// MCP 活动面板：同一连接一条时间线（进程用徽标标注），命令与输出必须可见，
// 失败原因与 stdout 分块展示，底部控制台可直接执行命令。
import { createApp, h, nextTick, ref, type App } from "vue";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ui } from "@/store/ui";
import type { McpActivityEntry } from "@/composables/mcpActivity";
import { runConsoleCommand, type McpConsoleResult } from "@/composables/mcpConsoleExec";
import McpActivityPanel from "./McpActivityPanel.vue";

vi.mock("@/composables/mcpConsoleExec", () => ({ runConsoleCommand: vi.fn() }));

let app: App | null = null;

afterEach(() => {
  vi.useRealTimers();
  app?.unmount();
  app = null;
  document.body.innerHTML = "";
  ui.mcpActivityLog = [];
  vi.mocked(runConsoleCommand).mockReset();
});

function mount(connectionId = "c1"): HTMLElement {
  const host = document.createElement("div");
  document.body.appendChild(host);
  app = createApp(McpActivityPanel, { connectionId, connectionName: "prod", embedded: true });
  app.mount(host);
  return host;
}

function entry(patch: Partial<McpActivityEntry> & { operationId: string }): McpActivityEntry {
  return {
    connectionId: "c1",
    connectionName: "prod",
    tool: "ssh_exec",
    channel: "pipe",
    status: "succeeded",
    clientPid: 11,
    updatedAt: 1,
    ...patch,
  };
}

describe("McpActivityPanel", () => {
  it("没有记录时给出空态", () => {
    const host = mount();
    expect(host.textContent).toContain("暂无 MCP 调用");
  });

  it("同一连接的时间线：不同 MCP 进程只作为徽标出现，不再分段", () => {
    ui.mcpActivityLog = [
      entry({
        operationId: "op-a",
        clientPid: 11,
        detail: "command=docker ps",
        result: "container-a",
      }),
      entry({
        operationId: "op-b",
        clientPid: 22,
        detail: "connection=prod remote_path=/etc/hosts",
        tool: "ssh_read_text",
        channel: "headless",
      }),
    ];
    const host = mount();
    expect(host.querySelectorAll(".act-item")).toHaveLength(2);
    expect(host.querySelectorAll(".act-group-title")).toHaveLength(0);
    expect(host.textContent).toContain("MCP 会话 #11");
    expect(host.textContent).toContain("MCP 会话 #22");
    expect(host.textContent).toContain("docker ps");
    expect(host.textContent).toContain("后台执行");
  });

  it("展开记录后分块显示 stdout、退出码与耗时", async () => {
    ui.mcpActivityLog = [
      entry({
        operationId: "op-a",
        detail: "command=id",
        result: "uid=1000\n",
        stdout: "uid=1000\n",
        exitCode: 0,
        durationMs: 1200,
      }),
    ];
    const host = mount();
    const row = host.querySelector<HTMLButtonElement>(".act-row");
    row?.click();
    await nextTick();
    expect(host.textContent).toContain("stdout");
    expect(host.textContent).toContain("uid=1000");
    expect(host.textContent).toContain("退出码 0");
    expect(host.textContent).toContain("1.2s");
  });

  it("失败条目把失败原因与 stdout 分开显示", async () => {
    ui.mcpActivityLog = [
      entry({
        operationId: "op-f",
        status: "failed",
        error: "远端未返回退出码，结果未知",
        stdout: "listing ok",
      }),
    ];
    const host = mount();
    host.querySelector<HTMLButtonElement>(".act-row")?.click();
    await nextTick();
    expect(host.textContent).toContain("失败原因");
    expect(host.textContent).toContain("远端未返回退出码");
    expect(host.textContent).toContain("stdout");
  });

  it("终端被占用的失败条目提供解除占用动作", async () => {
    ui.mcpActivityLog = [
      entry({
        operationId: "op-busy",
        status: "failed",
        error: "上一条命令仍在本进程该服务器的终端中执行（已运行约 3 秒）",
      }),
    ];
    const host = mount();
    host.querySelector<HTMLButtonElement>(".act-row")?.click();
    await nextTick();
    const action = host.querySelector<HTMLButtonElement>(".act-action");
    expect(action?.textContent).toContain("解除占用");
  });

  it("有连接时显示可直接执行的控制台", () => {
    const host = mount();
    expect(host.querySelector(".console-input")).not.toBeNull();
    expect(host.textContent).toContain("直接执行");
  });

  it("切换连接后，旧命令的尾随输出不落进新连接的控制台", async () => {
    vi.useFakeTimers();
    let emit: ((chunk: string) => void) | undefined;
    let finish: ((result: McpConsoleResult) => void) | undefined;
    vi.mocked(runConsoleCommand).mockImplementation(
      (_connectionId, _command, options) =>
        new Promise<McpConsoleResult>((resolve) => {
          emit = options?.onOutput;
          finish = resolve;
        }),
    );
    const connectionId = ref("c1");
    const host = document.createElement("div");
    document.body.appendChild(host);
    app = createApp({
      render: () =>
        h(McpActivityPanel, { connectionId: connectionId.value, connectionName: "prod", embedded: true }),
    });
    app.mount(host);
    const input = host.querySelector<HTMLInputElement>(".console-input");
    if (!input) throw new Error("缺少控制台输入框");
    input.value = "echo hi";
    input.dispatchEvent(new Event("input"));
    await nextTick();
    host.querySelector<HTMLFormElement>(".console-box")?.dispatchEvent(new Event("submit"));
    await nextTick();
    expect(runConsoleCommand).toHaveBeenCalledWith("c1", "echo hi", expect.anything());

    // 命令还在跑时切到另一台机器：旧命令被取消，但它的 Ctrl+C 回显会晚到。
    connectionId.value = "c2";
    await nextTick();
    emit?.("^C\r\nprod-b:~$ ");
    vi.advanceTimersByTime(150);
    await nextTick();

    expect(host.querySelector(".console-output")).toBeNull();
    finish?.({ ok: false, stdout: "", exitCode: null, cancelled: true, error: "已取消（已发送 Ctrl+C）" });
  });

  it("进程徽标标注已退出，并按进程过滤记录", async () => {
    ui.mcpAlivePids = [22];
    ui.mcpActivityLog = [
      entry({ operationId: "op-a", clientPid: 11, detail: "command=old" }),
      entry({ operationId: "op-b", clientPid: 22, detail: "command=new" }),
    ];
    const host = mount();
    expect(host.textContent).toContain("MCP 会话 #11 · 已退出");
    expect(host.textContent).toContain("MCP 会话 #22");
    expect(host.textContent).not.toContain("MCP 会话 #22 · 已退出");

    const select = host.querySelector<HTMLSelectElement>(".act-filter select");
    expect(select).not.toBeNull();
    if (select) {
      select.value = "11";
      select.dispatchEvent(new Event("change"));
      await nextTick();
    }
    expect(host.querySelectorAll(".act-item")).toHaveLength(1);
    expect(host.textContent).toContain("old");
    expect(host.textContent).not.toContain("command=new");
    ui.mcpAlivePids = [];
  });

  it("展开条目显示 error_kind 与 hint", async () => {
    ui.mcpActivityLog = [
      entry({
        operationId: "op-kind",
        status: "failed",
        error: "上一条命令仍在本进程该服务器的终端中执行",
        errorKind: "busy",
        hint: "等占用它的任务结束后再试",
      }),
    ];
    const host = mount();
    host.querySelector<HTMLButtonElement>(".act-row")?.click();
    await nextTick();
    expect(host.textContent).toContain("error_kind: busy");
    expect(host.textContent).toContain("等占用它的任务结束后再试");
  });
});
