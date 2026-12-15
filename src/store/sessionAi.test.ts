// 单会话 AI 运行时测试：并发流式互不阻塞、草稿/选区/模型隔离、
// 单会话取消不影响其他会话、关闭会话时退订并彻底释放内存态。
import { beforeEach, describe, expect, it, vi, type Mock } from "vitest";

type TokenCb = (tok: string) => void;
type DoneCb = () => void;
type ErrorCb = (err: string) => void;

const tokenListeners = new Map<string, TokenCb>();
const doneListeners = new Map<string, DoneCb>();
const errorListeners = new Map<string, ErrorCb>();
const unlistenSpies = new Map<string, Mock>();

vi.mock("../api", () => ({
  aiChat: vi.fn(() => Promise.resolve()),
  aiInspectHealthSsh: vi.fn(() => Promise.resolve()),
  aiInspectHealthLocal: vi.fn(() => Promise.resolve()),
  onAiToken: vi.fn((reqId: string, cb: TokenCb) => {
    tokenListeners.set(reqId, cb);
    const unlisten = vi.fn(() => {
      tokenListeners.delete(reqId);
    });
    unlistenSpies.set(`${reqId}:token`, unlisten);
    return Promise.resolve(unlisten);
  }),
  onAiDone: vi.fn((reqId: string, cb: DoneCb) => {
    doneListeners.set(reqId, cb);
    const unlisten = vi.fn(() => {
      doneListeners.delete(reqId);
    });
    unlistenSpies.set(`${reqId}:done`, unlisten);
    return Promise.resolve(unlisten);
  }),
  onAiError: vi.fn((reqId: string, cb: ErrorCb) => {
    errorListeners.set(reqId, cb);
    const unlisten = vi.fn(() => {
      errorListeners.delete(reqId);
    });
    unlistenSpies.set(`${reqId}:error`, unlisten);
    return Promise.resolve(unlisten);
  }),
  onAiRedacted: vi.fn(() => Promise.resolve(() => {})),
}));

import {
  cancelSessionAi,
  disposeSessionAi,
  getSessionAi,
  peekSessionAi,
  resetAllSessionAi,
  runSessionAiInspection,
  sendSessionAiChat,
  setSessionAiModel,
} from "./sessionAi";
import { aiChat, aiInspectHealthSsh, onAiDone } from "../api";

async function flushMicrotasks(): Promise<void> {
  await Promise.resolve();
  await Promise.resolve();
}

beforeEach(() => {
  resetAllSessionAi();
  tokenListeners.clear();
  doneListeners.clear();
  errorListeners.clear();
  unlistenSpies.clear();
  vi.clearAllMocks();
});

describe("sessionAi 会话级隔离与并发流式", () => {
  it("两个会话可并发发起 AI 对话，流式输出与模型覆盖彼此独立", async () => {
    const a = getSessionAi("tab-a");
    const b = getSessionAi("tab-b");

    setSessionAiModel("tab-a", 7, "gpt-4o-mini");
    a.input = "排查 A 机 CPU";
    b.input = "查看 B 机磁盘";

    expect(sendSessionAiChat("tab-a", { context: { connType: "ssh", shellHint: "bash" } })).toBe(true);
    expect(sendSessionAiChat("tab-b", { context: { connType: "ssh", shellHint: "bash" } })).toBe(true);
    await flushMicrotasks();

    expect(a.streaming).toBe(true);
    expect(b.streaming).toBe(true);
    expect(aiChat).toHaveBeenCalledTimes(2);

    const [reqA, , , , supA, modelA] = vi.mocked(aiChat).mock.calls[0];
    const [reqB, , , , supB, modelB] = vi.mocked(aiChat).mock.calls[1];
    expect(supA).toBe(7);
    expect(modelA).toBe("gpt-4o-mini");
    // B 会话未覆盖模型：透传 null 沿用全局默认
    expect(supB).toBeNull();
    expect(modelB).toBeNull();

    tokenListeners.get(reqA)?.("A 回复片段");
    tokenListeners.get(reqB)?.("B 回复片段");
    doneListeners.get(reqA)?.();

    expect(a.streaming).toBe(false);
    expect(b.streaming).toBe(true);
    expect(a.messages[1].content).toBe("A 回复片段");
    expect(b.messages[1].content).toBe("B 回复片段");

    doneListeners.get(reqB)?.();
    expect(b.streaming).toBe(false);
  });

  it("取消会话 A 不影响会话 B 的流式生成", async () => {
    getSessionAi("tab-a").input = "问 A";
    getSessionAi("tab-b").input = "问 B";
    sendSessionAiChat("tab-a", { context: {} });
    sendSessionAiChat("tab-b", { context: {} });
    await flushMicrotasks();

    const reqA = vi.mocked(aiChat).mock.calls[0][0];
    const reqB = vi.mocked(aiChat).mock.calls[1][0];

    cancelSessionAi("tab-a");
    expect(getSessionAi("tab-a").streaming).toBe(false);
    expect(unlistenSpies.get(`${reqA}:token`)).toHaveBeenCalledTimes(1);
    expect(getSessionAi("tab-b").streaming).toBe(true);

    tokenListeners.get(reqB)?.("继续输出");
    expect(getSessionAi("tab-b").messages[1].content).toBe("继续输出");
  });

  it("销毁会话会退订流式监听并清空该会话状态，不残留内存", async () => {
    setSessionAiModel("tab-a", 3, "claude-sonnet");
    runSessionAiInspection("tab-a", { connType: "ssh", sessionId: "sess-1" });
    await flushMicrotasks();

    expect(aiInspectHealthSsh).toHaveBeenCalledWith(
      "sess-1",
      expect.any(String),
      3,
      "claude-sonnet",
    );
    const reqId = vi.mocked(aiInspectHealthSsh).mock.calls[0][1];

    disposeSessionAi("tab-a");
    expect(peekSessionAi("tab-a")).toBeUndefined();
    expect(unlistenSpies.get(`${reqId}:token`)).toHaveBeenCalledTimes(1);
    expect(unlistenSpies.get(`${reqId}:done`)).toHaveBeenCalledTimes(1);
    expect(unlistenSpies.get(`${reqId}:error`)).toHaveBeenCalledTimes(1);
  });

  it("事件订阅部分失败时必须退订已注册监听器并结束 streaming 状态（防监听泄漏）", async () => {
    vi.mocked(onAiDone).mockRejectedValueOnce(new Error("event bus error"));

    getSessionAi("tab-leak").input = "测试订阅失败";
    sendSessionAiChat("tab-leak", { context: {} });
    await flushMicrotasks();
    await flushMicrotasks();

    const s = getSessionAi("tab-leak");
    const reqId = s.messages[1].id;
    expect(s.streaming).toBe(false);
    expect(s.messages[1].error).toBe(true);
    expect(s.messages[1].content).toContain("event bus error");
    // 先成功注册的 token / error 监听必须已被退订，且绝不继续发 aiChat
    expect(unlistenSpies.get(`${reqId}:token`)).toHaveBeenCalledTimes(1);
    expect(unlistenSpies.get(`${reqId}:error`)).toHaveBeenCalledTimes(1);
    expect(aiChat).not.toHaveBeenCalled();
  });
});
