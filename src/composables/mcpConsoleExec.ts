// MCP 记录面板的控制台执行器：用户自己输入的命令在普通终端标签里跑，
// 结果直接回面板。与 MCP 的 gui 通道共用 sentinel 完成规则，但**不**走
// AI 的确认门 —— 这是用户手打命令，等同底栏命令栏，不是 AI 发起的高危操作。
//
// 刻意只复用「非 AI 独占」的终端标签：MCP 的 gui 通道把命令注入它自己的
// 持久 shell（`· AI` 标签），两者共用一条 PTY 会互相打断 sentinel。

import { onSshOutput, sshSend } from "../api";
import { connectionsStore } from "../store/connections";
import { connect, sessions } from "../store/sessions";
import { findMarkerResult, visibleTerminalText } from "./terminalMarker";

/** 面板控制台对连续静默的容忍时长；与 MCP 桥的兜底阈值保持一致。 */
const CONSOLE_IDLE_MS = 12_000;

// 用 executor 形式而非 Promise.withResolvers：本项目 tsconfig 的 lib 是
// ES2021（见 tsconfig.json），没有 withResolvers 的类型。
const sleep = (ms: number): Promise<void> =>
  new Promise<void>((resolve) => {
    setTimeout(resolve, ms);
  });

export interface McpConsoleResult {
  /** 仅当确认完成且退出码为 0 时为 true。 */
  ok: boolean;
  /** 已剥掉命令回显与完成标记的输出（不含控制序列）。 */
  stdout: string;
  /** null = 未能确认完成或未取到退出码。 */
  exitCode: number | null;
  error?: string;
  cancelled: boolean;
}

/** 找出一个可安全注入命令的普通终端标签（排除 MCP 独占的 `· AI` 标签）。 */
function freeTerminal(connectionId: string): string | null {
  const tab = sessions.tabs.find(
    (t) =>
      t.connectionId === connectionId &&
      t.type === "terminal" &&
      t.status === "connected" &&
      !!t.sessionId &&
      !t.mcpOwner &&
      !t.name.endsWith(" · AI"),
  );
  return tab?.sessionId ?? null;
}

/** 没有可用标签时就地建一个，等它连上（上限 20s）。 */
async function openTerminal(connectionId: string): Promise<string> {
  const existing = freeTerminal(connectionId);
  if (existing) return existing;
  const config = connectionsStore.connections.find((c) => c.id === connectionId);
  if (!config) throw new Error("连接不存在");
  const before = new Set(sessions.tabs.map((t) => t.id));
  void connect(config);
  let createdTabId: string | undefined;
  for (let i = 0; i < 40; i += 1) {
    await sleep(500);
    const tab = createdTabId
      ? sessions.tabs.find((t) => t.id === createdTabId)
      : sessions.tabs.find(
          (t) => !before.has(t.id) && t.connectionId === connectionId && t.type === "terminal",
        );
    if (tab && !createdTabId) createdTabId = tab.id;
    if (createdTabId && !tab) throw new Error("终端标签已关闭");
    if (tab?.status === "error") throw new Error(tab.errorMessage || "连接失败");
    if (tab?.sessionId && tab.status === "connected") return tab.sessionId;
  }
  throw new Error("连接超时，无法建立终端会话");
}

/** 命令输出 = 标记行之前、命令回显之后的部分。 */
function commandOutput(buf: string, markerIndex: number, command: string): string {
  const beforeMarker = buf.slice(0, markerIndex);
  const start = beforeMarker.indexOf(command);
  let body = beforeMarker;
  if (start >= 0) {
    const lineEnd = beforeMarker.indexOf("\n", start + command.length);
    body = lineEnd >= 0 ? beforeMarker.slice(lineEnd + 1) : "";
  }
  return visibleTerminalText(body).replace(/^\n+/, "").replace(/\n+$/, "");
}

/**
 * 在指定连接上执行一条命令并收集输出。
 *
 * `isCancelled` 由面板的取消按钮驱动：命中即发 Ctrl+C 并按取消收场；
 * `onOutput` 逐块给出原始输出（含 ANSI），面板可增量渲染。
 */
export async function runConsoleCommand(
  connectionId: string,
  command: string,
  options: {
    timeoutMs?: number;
    onOutput?: (chunk: string) => void;
    isCancelled?: () => boolean;
  } = {},
): Promise<McpConsoleResult> {
  const timeoutMs = Math.max(5_000, options.timeoutMs ?? 120_000);
  let target: string;
  try {
    target = await openTerminal(connectionId);
  } catch (e) {
    return { ok: false, stdout: "", exitCode: null, cancelled: false, error: (e as Error).message };
  }

  const marker = `__MCONSOLE_DONE_${Math.random().toString(36).slice(2, 12)}__`;
  const startedAt = Date.now();
  let buf = "";
  let lastDataAt = startedAt;
  let done = false;
  let cancelled = false;
  let unlisten: (() => void) | null = null;
  const decoder = new TextDecoder("utf-8", { fatal: false });

  try {
    unlisten = await onSshOutput(target, (data) => {
      if (done) return;
      lastDataAt = Date.now();
      const chunk = decoder.decode(data, { stream: true });
      buf += chunk;
      options.onOutput?.(chunk);
    });
    await sshSend(target, `${command}\n`);
    // 等（最多 300ms）首字节再发标记行，避免与 shell integration 的重绘交错。
    const firstByteDeadline = Date.now() + 300;
    while (!done && Date.now() < firstByteDeadline) {
      if (buf.length > 0) break;
      await sleep(10);
    }
    await sshSend(target, `echo ${marker}:$?\n`);

    const deadline = Date.now() + timeoutMs;
    let found: [number, number] | null = null;
    while (Date.now() < deadline) {
      if (options.isCancelled?.()) {
        await sshSend(target, "\x03").catch(() => {});
        cancelled = true;
        break;
      }
      found = findMarkerResult(buf, Math.max(0, buf.length - 64 * 1024), marker);
      if (found) break;
      // 静默 12s 按未确认收场：命令可能还在跑（例如等输入），不假装成功。
      if (Date.now() - lastDataAt >= CONSOLE_IDLE_MS && buf.length > 0) break;
      await sleep(100);
    }
    if (!found) {
      return {
        ok: false,
        stdout: visibleTerminalText(buf).replace(/^\n+/, "").replace(/\n+$/, ""),
        exitCode: null,
        cancelled,
        error: cancelled ? "已取消（已发送 Ctrl+C）" : "未能确认命令完成，远端进程可能仍在运行",
      };
    }
    const exitCode = found[1];
    return {
      ok: exitCode === 0,
      stdout: commandOutput(buf, found[0], command),
      exitCode,
      cancelled: false,
      ...(exitCode === 0 ? {} : { error: `命令以非零退出码结束：${exitCode}` }),
    };
  } catch (e) {
    // sshSend / 订阅失败：命令可能已发出也可能没发，交给面板如实显示。
    return { ok: false, stdout: visibleTerminalText(buf), exitCode: null, cancelled, error: (e as Error).message };
  } finally {
    done = true;
    unlisten?.();
  }
}
