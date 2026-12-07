// 快捷键表：组合键归一化、唯一绑定与默认值恢复。纯逻辑，不依赖 DOM 布局。
import { beforeEach, describe, expect, it } from "vitest";
import {
  SHORTCUT_ACTIONS,
  formatComboFromEvent,
  resetAllShortcuts,
  setShortcut,
  shortcutBindings,
} from "./shortcuts";

function keyEvent(init: KeyboardEventInit): KeyboardEvent {
  return new KeyboardEvent("keydown", init);
}

beforeEach(() => {
  localStorage.clear();
  resetAllShortcuts();
});

describe("formatComboFromEvent", () => {
  it("按固定顺序拼接修饰键并大写单字符", () => {
    expect(formatComboFromEvent(keyEvent({ key: "p", ctrlKey: true, shiftKey: true }))).toBe(
      "Ctrl+Shift+P",
    );
  });

  it("只按修饰键时返回空串（录制继续等待）", () => {
    expect(formatComboFromEvent(keyEvent({ key: "Control", ctrlKey: true }))).toBe("");
  });

  it("空格与 Tab 使用可读名称", () => {
    expect(formatComboFromEvent(keyEvent({ key: " ", ctrlKey: true }))).toBe("Ctrl+Space");
    expect(formatComboFromEvent(keyEvent({ key: "Tab", ctrlKey: true }))).toBe("Ctrl+Tab");
  });

  it("逗号保留原字符（设置页默认 Ctrl+,）", () => {
    expect(formatComboFromEvent(keyEvent({ key: ",", ctrlKey: true }))).toBe("Ctrl+,");
  });
});

describe("setShortcut", () => {
  it("同一组合只保留给一个动作，旧动作被清空", () => {
    expect(shortcutBindings["command-palette"]).toBe("Ctrl+Shift+P");

    setShortcut("settings", "Ctrl+Shift+P");

    expect(shortcutBindings.settings).toBe("Ctrl+Shift+P");
    expect(shortcutBindings["command-palette"]).toBe("");
  });

  it("写入 localStorage，供下次启动恢复", () => {
    setShortcut("close-tab", "Ctrl+Alt+X");
    const stored = JSON.parse(localStorage.getItem("myshell.shortcuts") ?? "{}") as Record<
      string,
      string
    >;
    expect(stored["close-tab"]).toBe("Ctrl+Alt+X");
  });
});

describe("resetAllShortcuts", () => {
  it("把全部动作恢复为默认绑定", () => {
    setShortcut("settings", "");
    resetAllShortcuts();

    for (const action of SHORTCUT_ACTIONS) {
      expect(shortcutBindings[action.id]).toBe(action.defaultKey);
    }
  });
});
