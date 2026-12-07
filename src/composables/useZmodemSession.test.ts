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

import { sshSendZmodemAbort } from "@/api";
import { useZmodemSession } from "./useZmodemSession";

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
