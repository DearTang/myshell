// 全局快捷键：动作表 + 可编辑绑定 + 捕获阶段监听。
// 绑定的组合键统一由 formatComboFromEvent 生成（修饰键顺序固定），
// 因此「录制出来的字符串」与「匹配时的字符串」永远同构。
import { reactive } from "vue";

export interface ShortcutAction {
  id: string;
  label: string;
  defaultKey: string;
}

export const SHORTCUT_ACTIONS: readonly ShortcutAction[] = [
  { id: "command-palette", label: "命令面板", defaultKey: "Ctrl+Shift+P" },
  { id: "new-connection", label: "新建连接", defaultKey: "Ctrl+Shift+N" },
  { id: "settings", label: "打开设置", defaultKey: "Ctrl+," },
  { id: "toggle-ai", label: "显示 / 隐藏 AI 助手", defaultKey: "Ctrl+Shift+A" },
  { id: "toggle-monitor", label: "显示 / 隐藏监控面板", defaultKey: "Ctrl+Shift+M" },
  { id: "toggle-sidebar", label: "显示 / 隐藏侧栏", defaultKey: "Ctrl+Shift+B" },
  { id: "next-tab", label: "下一个标签", defaultKey: "Ctrl+Tab" },
  { id: "prev-tab", label: "上一个标签", defaultKey: "Ctrl+Shift+Tab" },
  { id: "close-tab", label: "关闭当前标签", defaultKey: "Ctrl+Shift+W" },
  { id: "reconnect-tab", label: "重连当前标签", defaultKey: "Ctrl+Shift+R" },
  { id: "split-vertical", label: "左右分屏", defaultKey: "Ctrl+Shift+D" },
  { id: "split-horizontal", label: "上下分屏", defaultKey: "Ctrl+Shift+E" },
  { id: "close-pane", label: "收起分屏", defaultKey: "Ctrl+Shift+X" },
] as const;

type Bindings = Record<string, string>;

const STORAGE_KEY = "myshell.shortcuts";

function defaults(): Bindings {
  const out: Bindings = {};
  for (const action of SHORTCUT_ACTIONS) out[action.id] = action.defaultKey;
  return out;
}

function read(): Bindings {
  const out = defaults();
  try {
    const parsed = JSON.parse(localStorage.getItem(STORAGE_KEY) ?? "{}") as unknown;
    if (!parsed || typeof parsed !== "object") return out;
    for (const action of SHORTCUT_ACTIONS) {
      const value = (parsed as Record<string, unknown>)[action.id];
      if (typeof value === "string") out[action.id] = value;
    }
  } catch {
    /* 损坏的快照按默认处理 */
  }
  return out;
}

export const shortcutBindings = reactive<Bindings>(read());

function persist(): void {
  try {
    localStorage.setItem(STORAGE_KEY, JSON.stringify({ ...shortcutBindings }));
  } catch {
    /* best-effort */
  }
}

/** 一把钥匙只开一扇门：同一组合从其他动作上摘掉，避免「按了没反应」。 */
export function setShortcut(id: string, combo: string): void {
  for (const action of SHORTCUT_ACTIONS) {
    if (action.id !== id && shortcutBindings[action.id] === combo) shortcutBindings[action.id] = "";
  }
  shortcutBindings[id] = combo;
  persist();
}

export function resetShortcut(id: string): void {
  const action = SHORTCUT_ACTIONS.find((a) => a.id === id);
  setShortcut(id, action?.defaultKey ?? "");
}

export function resetAllShortcuts(): void {
  Object.assign(shortcutBindings, defaults());
  persist();
}

const MODIFIER_KEYS = new Set(["Control", "Shift", "Alt", "Meta"]);

function normalizeKey(key: string): string {
  if (MODIFIER_KEYS.has(key)) return "";
  if (key === " ") return "Space";
  if (key.length === 1) return key.toUpperCase();
  return key;
}

/** 把 KeyboardEvent 转成稳定的组合键字符串（如 "Ctrl+Shift+P"）。
 *  只按修饰键时返回空串（录制界面据此继续等待）。 */
export function formatComboFromEvent(event: KeyboardEvent): string {
  const key = normalizeKey(event.key);
  if (!key) return "";
  const mods: string[] = [];
  if (event.ctrlKey) mods.push("Ctrl");
  if (event.altKey) mods.push("Alt");
  if (event.shiftKey) mods.push("Shift");
  if (event.metaKey) mods.push("Meta");
  return [...mods, key].join("+");
}

let recording = false;

/** 设置页录制组合键期间挂起全局监听，否则按下的新组合会先触发旧动作。 */
export function setShortcutRecording(on: boolean): void {
  recording = on;
}

export type ShortcutHandlers = Partial<Record<string, () => void>>;

export function installGlobalShortcuts(handlers: ShortcutHandlers): () => void {
  const onKeyDown = (event: KeyboardEvent): void => {
    if (event.repeat || event.isComposing || recording) return;
    const combo = formatComboFromEvent(event);
    if (!combo) return;
    const action = SHORTCUT_ACTIONS.find((a) => shortcutBindings[a.id] === combo);
    if (!action) return;
    const handler = handlers[action.id];
    if (!handler) return;
    // 捕获阶段先于终端 textarea：默认组合键不会同时漏进 PTY。
    event.preventDefault();
    event.stopPropagation();
    handler();
  };
  window.addEventListener("keydown", onKeyDown, true);
  return () => window.removeEventListener("keydown", onKeyDown, true);
}
