// MCP 活动面板：两个 AI 会话（MCP 进程）必须分组显示，命令与结果摘要必须
// 可见 —— 这是 pipe / ssh_run / 降级通道唯一的 GUI 可见面。
import { createApp, nextTick, type App } from "vue";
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
});

function mount(): HTMLElement {
  const host = document.createElement("div");
  document.body.appendChild(host);
  app = createApp(McpActivityPanel);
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
    expect(host.textContent).toContain("尚无 MCP 调用");
  });

  it("按 MCP 进程分组并展示命令与结果", () => {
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
    expect(host.textContent).toContain("MCP 会话 #11");
    expect(host.textContent).toContain("MCP 会话 #22");
    expect(host.textContent).toContain("docker ps");
    expect(host.textContent).toContain("后台执行");
  });

  it("展开记录后显示结果摘要与退出码", async () => {
    ui.mcpActivityLog = [
      entry({
        operationId: "op-a",
        detail: "command=id",
        result: "uid=1000",
        exitCode: 0,
        durationMs: 1200,
      }),
    ];
    const host = mount();
    const row = host.querySelector<HTMLButtonElement>(".act-row");
    row?.click();
    await nextTick();
    expect(host.textContent).toContain("uid=1000");
    expect(host.textContent).toContain("退出码 0");
    expect(host.textContent).toContain("1.2s");
  });
});
