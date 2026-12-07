import { afterEach, describe, expect, it } from "vitest";
import { createApp, defineComponent, h } from "vue";
import type { App } from "vue";
import {
  TERMINAL_MACRO_LIMIT,
  TERMINAL_MACRO_STEP_LIMIT,
  TERMINAL_MACRO_STORAGE_KEY,
  parseTerminalMacroCommand,
  parseTerminalMacros,
  useTerminalMacro,
  type TerminalMacroOptions,
} from "./useTerminalMacro";

let app: App | undefined;
let sequence = 0;
let mountedHost: HTMLDivElement | undefined;
const storages: Storage[] = [];

function mount(options: TerminalMacroOptions = {}) {
  if (!options.storage) {
    const values = new Map<string, string>();
    const storage: Storage = {
      get length() { return values.size; },
      clear: () => values.clear(),
      getItem: (key) => values.get(key) ?? null,
      key: (index) => Array.from(values.keys())[index] ?? null,
      removeItem: (key) => { values.delete(key); },
      setItem: (key, value) => { values.set(key, value); },
    };
    options = { ...options, storage };
    storages.push(storage);
  }
  let state!: ReturnType<typeof useTerminalMacro>;
  app = createApp(defineComponent({
    setup() {
      state = useTerminalMacro({ createId: () => `macro-${++sequence}`, ...options });
      return () => h("div");
    },
  }));
  const host = mountedHost = document.createElement("div");
  document.body.append(host);
  app.mount(host);
  return state;
}

function command(state: ReturnType<typeof useTerminalMacro>, text: string): void {
  state.input(text + "\r");
}

afterEach(() => {
  app?.unmount();
  app = undefined;
  mountedHost?.remove();
  mountedHost = undefined;
  sequence = 0;
  storages.splice(0).forEach((storage) => storage.clear());
  localStorage.clear();
});

describe("terminal macro parsing", () => {
  it("只保留完整用户命令的首尾清理，不解析终端输出", () => {
    expect(parseTerminalMacroCommand("  systemctl status api  ")).toBe("systemctl status api");
    expect(parseTerminalMacroCommand("Password: ")).toBe("Password:");
    expect(parseTerminalMacroCommand("echo first\necho second")).toBe("echo first\necho second");
  });

  it("损坏、错误版本或非法结构的存储不会产生可回放宏", () => {
    expect(parseTerminalMacros("{")).toEqual([]);
    expect(parseTerminalMacros(JSON.stringify({ version: 2, macros: [] }))).toEqual([]);
    expect(parseTerminalMacros(JSON.stringify({ version: 1, macros: [
      { id: "a", name: "A", steps: ["ls"] },
      { id: "b", name: "B", steps: ["echo token=secret"] },
      { id: "c", name: "C", steps: [42] },
      { id: "d", name: " ", steps: ["pwd"] },
      { id: "e", name: "E", steps: ["sudo ls"] },
      { id: "f", name: "F", steps: ["echo first\necho second"] },
    ] }))).toEqual([{ id: "a", name: "A", steps: ["ls"] }]);
  });
});

describe("terminal macro recording", () => {
  it("只按回车提交用户输入，撤销与 Ctrl-C 不产生命令", () => {
    const state = mount();
    state.start();
    state.input("ec");
    state.input("ho hi");
    state.input("\x7f");
    expect(state.count.value).toBe(0);
    state.input("\x03");
    command(state, "echo hi");
    command(state, "pwd");
    state.input("rm -rf /tmp/x");
    state.input("\x03");
    expect(state.draftSteps.value).toEqual(["echo hi", "pwd"]);
    expect(state.save("  常用命令  ")?.steps).toEqual(["echo hi", "pwd"]);
    expect(JSON.parse(storages[0].getItem(TERMINAL_MACRO_STORAGE_KEY)!)).toEqual({
      version: 1,
      macros: [{ id: "macro-1", name: "常用命令", steps: ["echo hi", "pwd"] }],
    });
  });

  it("最多 20 个宏，达到上限后拒绝录制且删除后可继续", () => {
    const state = mount();
    for (let i = 0; i < TERMINAL_MACRO_LIMIT; i += 1) {
      expect(state.start()).toBe(true);
      command(state, `echo ${i}`);
      state.save(`宏 ${i}`);
    }
    expect(state.atLimit.value).toBe(true);
    const firstId = state.macros.value[0].id;
    expect(state.start()).toBe(false);
    expect(state.recording.value).toBe(false);
    state.remove(firstId);
    expect(state.macros.value).toHaveLength(19);
    expect(state.atLimit.value).toBe(false);
    expect(state.start()).toBe(true);
  });

  it("单宏 100 步，第 101 条命令停止且不保存", () => {
    const state = mount();
    state.start();
    for (let i = 0; i < TERMINAL_MACRO_STEP_LIMIT; i += 1) command(state, `echo ${i}`);
    expect(state.count.value).toBe(100);
    command(state, "echo overflow");
    expect(state.recording.value).toBe(false);
    expect(state.draftSteps.value).toEqual([]);
    expect(state.notice.value).toContain("100 步");
    expect(state.save("超限")).toBeNull();
    expect(state.macros.value).toEqual([]);
  });

  it("未确认的多行粘贴不会写入宏", () => {
    const state = mount();
    state.start();
    state.input("echo first\necho second\r");
    expect(state.count.value).toBe(0);
    command(state, "pwd");
    expect(state.save("单行")).not.toBeNull();
  });

  it("密码提示分片输出时保守停止，且不保存已录命令", () => {
    const state = mount();
    state.start();
    command(state, "echo public");
    state.observeOutput(new TextEncoder().encode("login: "));
    state.observeOutput(new TextEncoder().encode("user\r\nPass"));
    state.observeOutput(new TextEncoder().encode("word: "));
    expect(state.recording.value).toBe(false);
    expect(state.notice.value).toContain("密码");
    expect(state.macros.value).toEqual([]);
    expect(storages[0].getItem(TERMINAL_MACRO_STORAGE_KEY)).toBeNull();
  });

  it("交互式登录和带口令参数的命令不进入宏", () => {
    const state = mount();
    state.start();
    command(state, "sudo ls");
    expect(state.recording.value).toBe(false);
    expect(state.macros.value).toEqual([]);

    expect(state.start()).toBe(true);
    command(state, "mysql -h db -pSecret");
    expect(state.recording.value).toBe(false);
    expect(storages[0].getItem(TERMINAL_MACRO_STORAGE_KEY)).toBeNull();
  });
});

describe("terminal macro playback", () => {
  it("仅发送保存的用户命令，不重放输出，失败时报告已执行步数", async () => {
    const sent: string[] = [];
    const state = mount({
      send: async (data) => {
        sent.push(data);
        if (sent.length === 2) throw new Error("offline");
      },
    });
    state.start();
    command(state, "pwd");
    command(state, "ls -la");
    command(state, "uptime");
    const macro = state.save("巡检")!;
    state.observeOutput(new TextEncoder().encode("MCP output must never replay"));
    expect(await state.play(macro.id)).toBe(false);
    expect(sent).toEqual(["pwd\r", "ls -la\r"]);
    expect(state.notice.value).toContain("已执行 1 步");
    expect(state.playing.value).toBe(false);
  });

  it("停止回放后不会继续发送剩余命令", async () => {
    let release!: () => void;
    const gate = new Promise<void>((resolve) => { release = resolve; });
    const sent: string[] = [];
    const state = mount({ send: async (data) => { sent.push(data); await gate; } });
    state.start();
    command(state, "one");
    command(state, "two");
    const macro = state.save("取消")!;
    const playback = state.play(macro.id);
    state.cancelPlayback();
    release();
    expect(await playback).toBe(false);
    expect(sent).toEqual(["one\r"]);
  });
});
