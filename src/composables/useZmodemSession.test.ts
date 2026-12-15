// useZmodemSession 的会话归属与生命周期回归。
// 重点锁住：重连后旧生命周期的 dispose / cancel 不得把 abort 发给新会话。
import { beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@/api", () => ({
  nudgeMouseCursor: vi.fn().mockResolvedValue(undefined),
  onZmodemStart: vi.fn().mockResolvedValue(() => {}),
  onZmodemEnd: vi.fn().mockResolvedValue(() => {}),
  onZmodemError: vi.fn().mockResolvedValue(() => {}),
  onZmodemFileComplete: vi.fn().mockResolvedValue(() => {}),
  onZmodemFileSkipped: vi.fn().mockResolvedValue(() => {}),
  onZmodemOffer: vi.fn().mockResolvedValue(() => {}),
  onZmodemProgress: vi.fn().mockResolvedValue(() => {}),
  onZmodemRaw: vi.fn().mockResolvedValue(() => {}),
  sshSendZmodemAbort: vi.fn().mockResolvedValue(undefined),
  zmodemAcceptOffer: vi.fn().mockResolvedValue(undefined),
  zmodemStartUpload: vi.fn().mockResolvedValue(undefined),
}));

vi.mock("@/zmodem-bridge", () => ({
  ZmodemBridge: class {
    onStatus(): () => void { return () => {}; }
    abort(): void {}
    reset(): void {}
  },
}));

import { onZmodemFileSkipped, sshSendZmodemAbort } from "@/api";
import type { ZmodemFileSkippedPayload } from "@/api";
import { rzOverwrites, useZmodemSession } from "./useZmodemSession";

beforeEach(() => {
  vi.clearAllMocks();
});

function makeSession() {
  let currentSessionId = "old-session";
  let dragActive = false;
  const writes: string[] = [];
  const controller = useZmodemSession({
    getSessionId: () => currentSessionId,
    write: (message) => writes.push(message),
    isClosed: () => false,
    takeAutoUploadPaths: () => null,
    isDragZmodemActive: () => dragActive,
    clearDragZmodem: () => { dragActive = false; },
  });
  return {
    controller,
    writes,
    setSessionId: (id: string) => { currentSessionId = id; },
    setDragActive: (v: boolean) => { dragActive = v; },
  };
}

describe("useZmodemSession 生命周期", () => {
  it("取消时 abort 发给绑定的 sid，而不是已切换的 props.sessionId", () => {
    const ctx = makeSession();
    const dispose = ctx.controller.setup("bound-session");
    ctx.setSessionId("new-session");

    ctx.controller.cancel();

    expect(sshSendZmodemAbort).toHaveBeenCalledTimes(1);
    expect(sshSendZmodemAbort).toHaveBeenCalledWith("bound-session");
    dispose();
  });

  it("dispose 只退订与复位，不向已切换的新会话发送 abort", () => {
    const ctx = makeSession();
    const dispose = ctx.controller.setup("bound-session");
    ctx.setSessionId("new-session");

    dispose();

    expect(sshSendZmodemAbort).not.toHaveBeenCalled();
    expect(ctx.controller.isActive()).toBe(false);
  });

  it("dispose 后取消不持有旧 sid，回退到当前会话", () => {
    const ctx = makeSession();
    const dispose = ctx.controller.setup("bound-session");
    dispose();
    ctx.setSessionId("new-session");

    ctx.controller.cancel();

    expect(sshSendZmodemAbort).toHaveBeenCalledWith("new-session");
  });
});

describe("rzOverwrites", () => {
  it("识别覆盖开关并排除非 rz 命令", () => {
    expect(rzOverwrites("rz -y")).toBe(true);
    expect(rzOverwrites("rz -bey")).toBe(true);
    expect(rzOverwrites("rz --overwrite")).toBe(true);
    expect(rzOverwrites("rz")).toBe(false);
    expect(rzOverwrites("rz -be")).toBe(false);
    expect(rzOverwrites("rz -- -y")).toBe(false);
    expect(rzOverwrites("sudo rz -y")).toBe(false);
    expect(rzOverwrites("sz -y")).toBe(false);
  });
});

describe("useZmodemSession ZSKIP 提示", () => {
  async function setupSkipped(command: string) {
    let skipped: ((p: ZmodemFileSkippedPayload) => void) | null = null;
    vi.mocked(onZmodemFileSkipped).mockImplementation(async (_sid, cb) => {
      skipped = cb;
      return () => {};
    });
    const ctx = makeSession();
    const dispose = ctx.controller.setup("sid-1");
    ctx.controller.noteIntent(command);
    // setup 内逐个 .then 注册监听，等两轮微任务让回调就位。
    await Promise.resolve();
    await Promise.resolve();
    expect(skipped).not.toBeNull();
    skipped!({ sessionId: "sid-1", fileName: "a.tar.gz" });
    dispose();
    return ctx.writes.join("");
  }

  it.each(["rz -y", "rz -bey", "rz --overwrite"])(
    "%s 明确提示目录写入权限，不再提同名",
    async (command) => {
      const out = await setupSkipped(command);
      expect(out).toContain("远端无法写入该文件");
      expect(out).toContain("对目标目录没有写入权限");
      expect(out).not.toContain("同名文件已存在");
    },
  );

  it("裸 rz 并列提示同名未覆盖与无写入权限", async () => {
    const out = await setupSkipped("rz");
    expect(out).toContain("同名文件已存在且未加 rz -y 覆盖");
    expect(out).toContain("对目标目录无写入权限");
  });
});
