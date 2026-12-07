import { computed, onUnmounted, shallowReadonly, shallowRef, type ComputedRef, type Ref } from "vue";
import { recordKeystroke } from "@/utils/cmd-buffer";

export const TERMINAL_MACRO_STORAGE_KEY = "myshell.terminal-macros.v1";
export const TERMINAL_MACRO_LIMIT = 20;
export const TERMINAL_MACRO_STEP_LIMIT = 100;

export interface TerminalMacro {
  id: string;
  name: string;
  steps: string[];
}

interface StoredMacro {
  version: 1;
  macros: TerminalMacro[];
}

export interface TerminalMacroOptions {
  send?: (command: string) => Promise<void>;
  storage?: Storage;
  createId?: () => string;
}

export interface TerminalMacroState {
  readonly macros: Readonly<Ref<TerminalMacro[]>>;
  readonly recording: Readonly<Ref<boolean>>;
  readonly playing: Readonly<Ref<boolean>>;
  readonly notice: Readonly<Ref<string>>;
  readonly draftSteps: Readonly<Ref<string[]>>;
  readonly count: ComputedRef<number>;
  readonly atLimit: ComputedRef<boolean>;
  readonly canPlay: ComputedRef<boolean>;
  start(): boolean;
  stop(): void;
  save(name: string): TerminalMacro | null;
  remove(id: string): void;
  input(data: string): void;
  observeOutput(data: Uint8Array): void;
  play(id: string): Promise<boolean>;
  cancelPlayback(): void;
  dispose(): void;
}

const PASSWORD_PROMPT = /(?:password|passphrase|passcode|pin|验证码|密码|口令)[^\r\n]{0,80}(?::|：|>|\?|$)/i;
const COMMAND_SECRET = /\b(?:passwd|su)\b|(?:^|\s)-p\S*|--(?:password|passphrase)(?:[=\s]|$)|password\s*=|token\s*=|secret\s*=|api[_-]?key\s*=|authorization\s*:/i;
const SENSITIVE_COMMAND = /(?:^|[\s/])(?:sudo|doas|login|ssh|scp|sftp|ftp|su|passwd)(?:\s|$)/i;

/** Only complete commands typed into the terminal are replayed, never output. */
export function parseTerminalMacroCommand(command: string): string {
  return command.trim();
}

function validMacro(value: unknown): value is TerminalMacro {
  if (!value || typeof value !== "object") return false;
  const macro = value as Partial<TerminalMacro>;
  return typeof macro.id === "string" && macro.id.length > 0
    && typeof macro.name === "string" && macro.name.trim().length > 0
    && Array.isArray(macro.steps) && macro.steps.length <= TERMINAL_MACRO_STEP_LIMIT
    && macro.steps.every((step) => typeof step === "string"
      && step === parseTerminalMacroCommand(step)
      && step.length > 0 && !step.includes("\n") && !step.includes("\r")
      && !COMMAND_SECRET.test(step) && !SENSITIVE_COMMAND.test(step));
}

export function parseTerminalMacros(raw: string | null): TerminalMacro[] {
  if (!raw) return [];
  try {
    const parsed = JSON.parse(raw) as Partial<StoredMacro>;
    if (parsed.version !== 1 || !Array.isArray(parsed.macros)) return [];
    return parsed.macros.filter(validMacro).slice(0, TERMINAL_MACRO_LIMIT)
      .map((macro) => ({ ...macro, steps: [...macro.steps] }));
  } catch {
    return [];
  }
}

export function useTerminalMacro(options: TerminalMacroOptions = {}): TerminalMacroState {
  const storage = options.storage ?? (typeof localStorage === "undefined" ? undefined : localStorage);
  const macros = shallowRef<TerminalMacro[]>(parseTerminalMacros(storage?.getItem(TERMINAL_MACRO_STORAGE_KEY) ?? null));
  const recording = shallowRef(false);
  const playing = shallowRef(false);
  const notice = shallowRef("");
  const draftSteps = shallowRef<string[]>([]);
  let commands: string[] = [];
  let outputTail = "";
  let generation = 0;
  let disposed = false;

  const count = computed(() => draftSteps.value.length);
  const atLimit = computed(() => macros.value.length >= TERMINAL_MACRO_LIMIT);
  const canPlay = computed(() => !recording.value && !playing.value);
  const buffer = { current: "" };
  const escape = { current: false };

  function persist(next: TerminalMacro[]): void {
    macros.value = next;
    if (!storage) return;
    try {
      storage.setItem(TERMINAL_MACRO_STORAGE_KEY, JSON.stringify({ version: 1, macros: next } satisfies StoredMacro));
    } catch {
      notice.value = "宏保存失败，请检查浏览器存储空间";
    }
  }

  function start(): boolean {
    if (disposed || recording.value || playing.value) return false;
    if (atLimit.value) {
      notice.value = `最多保存 ${TERMINAL_MACRO_LIMIT} 个宏，请先删除一个`;
      return false;
    }
    commands = [];
    outputTail = "";
    buffer.current = "";
    escape.current = false;
    recording.value = true;
    notice.value = "";
    return true;
  }

  function save(name: string): TerminalMacro | null {
    if (!recording.value) return null;
    const steps = [...commands];
    const trimmedName = name.trim();
    if (steps.length === 0 || steps.length > TERMINAL_MACRO_STEP_LIMIT || !trimmedName) {
      stop();
      notice.value = "没有可保存的命令";
      return null;
    }
    stop();
    if (atLimit.value) {
      notice.value = `最多保存 ${TERMINAL_MACRO_LIMIT} 个宏，请先删除一个`;
      return null;
    }
    const macro: TerminalMacro = {
      id: options.createId?.() ?? crypto.randomUUID(),
      name: trimmedName,
      steps,
    };
    persist([...macros.value, macro]);
    notice.value = `已保存宏「${macro.name}」（${steps.length} 步）`;
    return macro;
  }

  function stop(): void {
    recording.value = false;
    commands = [];
    buffer.current = "";
    escape.current = false;
    draftSteps.value = [];
  }

  function remove(id: string): void {
    if (recording.value || playing.value) return;
    persist(macros.value.filter((macro) => macro.id !== id));
  }

  function stopForSafety(reason: string): void {
    if (!recording.value) return;
    stop();
    notice.value = reason;
  }

  function input(data: string): void {
    if (!recording.value) return;
    // 未经确认的多行内容不进入宏；单个回车命令照常录制。
    if (data.split(/\r?\n/).filter((line) => line.trim()).length > 1) return;
    recordKeystroke(data, buffer, escape, (command) => {
      const step = parseTerminalMacroCommand(command);
      if (!step) return;
      if (COMMAND_SECRET.test(step) || SENSITIVE_COMMAND.test(step)) {
        stopForSafety("检测到可能包含密码的命令，录制已停止且不保存");
        return;
      }
      if (commands.length >= TERMINAL_MACRO_STEP_LIMIT) {
        stopForSafety(`单个宏最多 ${TERMINAL_MACRO_STEP_LIMIT} 步，录制已停止`);
        return;
      }
      commands.push(step);
      draftSteps.value = [...commands];
    });
  }

  function observeOutput(data: Uint8Array): void {
    if (!recording.value) return;
    const text = outputTail + new TextDecoder().decode(data);
    const plain = text.replace(/\x1b\[[0-?]*[ -/]*[@-~]/g, "");
    if (PASSWORD_PROMPT.test(plain)) {
      stopForSafety("检测到密码或隐藏输入，录制已停止且不保存");
      return;
    }
    outputTail = plain.slice(-160);
  }

  async function play(id: string): Promise<boolean> {
    if (!canPlay.value) return false;
    const macro = macros.value.find((item) => item.id === id);
    if (!macro) return false;
    const send = options.send;
    if (!send) {
      notice.value = "当前终端尚未就绪";
      return false;
    }
    const run = ++generation;
    playing.value = true;
    notice.value = "";
    let played = 0;
    try {
      for (const step of macro.steps) {
        if (disposed || run !== generation) return false;
        await send(step + "\r");
        played += 1;
      }
      notice.value = `已回放「${macro.name}」（${played} 步）`;
      return true;
    } catch {
      notice.value = `回放中断：已执行 ${played} 步，请检查终端状态`;
      return false;
    } finally {
      if (run === generation) playing.value = false;
    }
  }

  function cancelPlayback(): void {
    if (!playing.value) return;
    generation += 1;
    playing.value = false;
    notice.value = "已停止回放";
  }

  function dispose(): void {
    disposed = true;
    generation += 1;
    stop();
    playing.value = false;
  }

  onUnmounted(dispose);

  return {
    macros: shallowReadonly(macros),
    recording: shallowReadonly(recording),
    playing: shallowReadonly(playing),
    notice: shallowReadonly(notice),
    draftSteps: shallowReadonly(draftSteps),
    count,
    atLimit,
    canPlay,
    start,
    stop,
    save,
    remove,
    input,
    observeOutput,
    play,
    cancelPlayback,
    dispose,
  };
}
