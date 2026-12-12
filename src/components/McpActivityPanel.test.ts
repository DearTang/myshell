// MCP 会话记录副屏测试：按（连接 + MCP 实例）严格隔离，无底部控制台、
// 无跨进程混排，展开显示诊断/stdout/stderr/失败原因/解除占用。
import { createApp, h, nextTick, ref, type App } from "vue";
import { afterEach, describe, expect, it } from "vitest";
import { ui } from "@/store/ui";
import type { McpActivityEntry } from "@/composables/mcpActivity";
import McpActivityPanel from "./McpActivityPanel.vue";

let app: App | null = null;

afterEach(() => {
  app?.unmount();
  app = null;
  document.body.innerHTML = "";
  ui.mcpActivityLog = [];
  ui.mcpAlivePids = [];
});

function mount(
  props: {
    connectionId?: string;
    connectionName?: string;
    clientInstanceId?: string;
    clientPid?: number;
    width?: number;
  } = {},
): HTMLElement {
  const host = document.createElement("div");
  document.body.appendChild(host);
  app = createApp(McpActivityPanel, {
    connectionId: "c1",
    connectionName: "prod",
    clientInstanceId: "inst-1",
    clientPid: 11,
    width: 380,
    ...props,
  });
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
    clientInstanceId: "inst-1",
    updatedAt: 1,
    ...patch,
  };
}

describe("McpActivityPanel", () => {
  it("没有归属记录时给出空态，且不渲染底部直接执行控制台", () => {
    const host = mount();
    expect(host.textContent).toContain("暂无 MCP 调用");
    expect(host.querySelector(".console-input")).toBeNull();
    expect(host.querySelector(".act-filter")).toBeNull();
  });

  it("按 MCP 客户端实例严格隔离，同一连接的其他 MCP 进程记录不可见", () => {
    ui.mcpAlivePids = [11, 22];
    ui.mcpActivityLog = [
      entry({
        operationId: "op-a",
        clientPid: 11,
        clientInstanceId: "inst-1",
        detail: "command=docker ps",
        result: "container-a",
      }),
      entry({
        operationId: "op-b",
        clientPid: 22,
        clientInstanceId: "inst-2",
        detail: "command=uname -a",
        tool: "ssh_read_text",
        channel: "headless",
      }),
    ];
    const host = mount({ clientInstanceId: "inst-1", clientPid: 11 });
    expect(host.querySelectorAll(".act-item")).toHaveLength(1);
    expect(host.textContent).toContain("docker ps");
    expect(host.textContent).not.toContain("uname -a");
    expect(host.textContent).toContain("MCP 会话 #11");
    expect(host.textContent).not.toContain("MCP 会话 #11 · 已退出");
  });

  it("进程退出后在副标题和条目徽标标注已退出", () => {
    ui.mcpAlivePids = [];
    ui.mcpActivityLog = [
      entry({ operationId: "op-old", clientPid: 11, clientInstanceId: "inst-1", detail: "old" }),
    ];
    const host = mount({ clientInstanceId: "inst-1", clientPid: 11 });
    expect(host.textContent).toContain("MCP 会话 #11 · 已退出");
  });

  it("展开记录后分块显示 stdout、退出码、耗时与诊断信息", async () => {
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
    host.querySelector<HTMLButtonElement>(".act-row")?.click();
    await nextTick();
    expect(host.textContent).toContain("stdout");
    expect(host.textContent).toContain("uid=1000");
    expect(host.textContent).toContain("退出码 0");
    expect(host.textContent).toContain("1.2s");
  });

  it("失败条目把失败原因与 stdout 分开显示，busy 时提供解除占用并展示 error_kind/hint", async () => {
    ui.mcpActivityLog = [
      entry({
        operationId: "op-busy",
        status: "failed",
        error: "上一条命令仍在本进程该服务器的终端中执行（已运行约 3 秒）",
        stdout: "partial out",
        errorKind: "busy",
        hint: "等占用它的任务结束后再试",
      }),
    ];
    const host = mount();
    host.querySelector<HTMLButtonElement>(".act-row")?.click();
    await nextTick();
    expect(host.textContent).toContain("失败原因");
    expect(host.textContent).toContain("stdout");
    expect(host.textContent).toContain("error_kind: busy");
    expect(host.textContent).toContain("等占用它的任务结束后再试");
    expect(host.querySelector<HTMLButtonElement>(".act-action")?.textContent).toContain("解除占用");
  });

  it("切换到另一个 MCP 会话时自动重置展开状态", async () => {
    ui.mcpActivityLog = [
      entry({ operationId: "op-1", clientInstanceId: "inst-1", clientPid: 11, stdout: "one" }),
      entry({ operationId: "op-2", clientInstanceId: "inst-2", clientPid: 22, stdout: "two" }),
    ];
    const inst = ref("inst-1");
    const pid = ref(11);
    const host = document.createElement("div");
    document.body.appendChild(host);
    app = createApp({
      render: () =>
        h(McpActivityPanel, {
          connectionId: "c1",
          connectionName: "prod",
          clientInstanceId: inst.value,
          clientPid: pid.value,
          width: 380,
        }),
    });
    app.mount(host);
    host.querySelector<HTMLButtonElement>(".act-row")?.click();
    await nextTick();
    expect(host.querySelector(".act-expand")).not.toBeNull();

    inst.value = "inst-2";
    pid.value = 22;
    await nextTick();
    expect(host.querySelector(".act-expand")).toBeNull();
    expect(host.querySelectorAll(".act-item")).toHaveLength(1);
  });
});
